import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { TerminalRecoveryBar } from "../TerminalRecoveryBar";
import { resumeLastAgent } from "../../lib/agentRecovery";
import type { AgentInfo } from "../../lib/agents";
import {
  __resetAgentsCacheForTests,
  getCachedAgents,
  refreshAgentsCache,
} from "../../lib/agentsCache";
import { invokeMock } from "../../test/setup";
import {
  applyAgentStatusSnapshot,
  applyInteractionEvent,
  __resetRunningAgentsForTests,
} from "../../lib/runningAgents";
import { useStore, type TerminalPane, type TerminalTab } from "../../lib/store";

vi.mock("../../lib/agentRecovery", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/agentRecovery")>();
  return { ...actual, resumeLastAgent: vi.fn() };
});

const resumeMock = vi.mocked(resumeLastAgent);

function makeTab(paneId: string, over: Partial<TerminalPane> = {}): TerminalTab {
  return {
    id: `tab-${paneId}`,
    layout: { kind: "leaf", paneId },
    panes: {
      [paneId]: {
        id: paneId,
        sessionId: `session-${paneId}`,
        title: "shell",
        cwd: "/work/project",
        hasForeground: false,
        status: "alive",
        createdAt: 1,
        lastAgentId: "kimi-code",
        ...over,
      },
    },
    activePaneId: paneId,
    createdAt: 1,
  };
}

function renderBar(historyState: "loading" | "ready" | "degraded" = "ready") {
  return render(
    <TerminalRecoveryBar paneId="pane-1" historyState={historyState} hasHistory />,
  );
}

function appear(paneId: string, agentId: string): void {
  act(() => {
    applyInteractionEvent({
      kind: "agent_appeared",
      tab_id: paneId,
      agent_id: agentId,
      excerpt: "",
      options: [],
    });
  });
}

function makeAgent(over: Partial<AgentInfo> = {}): AgentInfo {
  return {
    id: "kimi-code",
    display_name: "Kimi Code",
    homepage: null,
    installed: true,
    version: "1.0.0",
    install_methods: [],
    can_uninstall: true,
    can_update: true,
    detect_command: "kimi",
    extra_commands: [],
    aliases: [],
    launch_command: "kimi",
    resume_command: "kimi --continue",
    bin_path: "/bin/kimi",
    runtime_visible: true,
    repair_available: false,
    ...over,
  };
}

async function seedCatalog(over: Partial<AgentInfo> = {}): Promise<void> {
  const callsBefore = invokeMock.mock.calls.filter(([command]) => command === "agents_list").length;
  invokeMock.mockImplementation(async (command) => {
    if (command === "shell_input_idle") return true;
    return command === "agents_list" ? { agents: [makeAgent(over)], warnings: [] } : undefined;
  });
  const refreshed = await refreshAgentsCache();
  expect({
    refreshedId: refreshed?.agents[0]?.id ?? null,
    cachedId: getCachedAgents()?.[0]?.id ?? null,
    calls: invokeMock.mock.calls.filter(([command]) => command === "agents_list").length - callsBefore,
  }).toEqual({ refreshedId: "kimi-code", cachedId: "kimi-code", calls: 1 });
}

describe("TerminalRecoveryBar", () => {
beforeEach(async () => {
  useStore.setState(useStore.getInitialState());
  useStore.getState().setTerminalTabs([
    makeTab("pane-1"),
    makeTab("pane-2", { lastAgentId: "codex" }),
  ]);
  __resetRunningAgentsForTests();
  __resetAgentsCacheForTests();
  await seedCatalog();
  resumeMock.mockReset();
  resumeMock.mockResolvedValue({ kind: "submitted", agentId: "kimi-code" });
});

describe("TerminalRecoveryBar history states", () => {
  it("shows static-history copy for an ordinary shell without a resume button", () => {
    useStore.getState().setTerminalTabs([makeTab("pane-1", { lastAgentId: "" })]);
    renderBar();
    expect(screen.getByText("以下为上次会话的只读历史，当前是新的 shell")).toBeInTheDocument();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();
  });

  it("shows non-blocking loading copy while history is being prepared", () => {
    renderBar("loading");
    expect(screen.getByText("正在整理上次会话历史…")).toBeInTheDocument();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();
  });

  it("keeps loading feedback when the recovered agent is already running", () => {
    appear("pane-1", "kimi-code");
    renderBar("loading");
    expect(screen.getByText("正在整理上次会话历史…")).toBeInTheDocument();
    expect(screen.queryByText(/已退出/)).toBeNull();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();
  });

  it("drops the degraded-history copy when the recovered agent is already running", () => {
    appear("pane-1", "kimi-code");
    const { container } = renderBar("degraded");
    expect(screen.queryByText("历史未能完整恢复，已进入新的 shell")).toBeNull();
    expect(screen.queryByText(/已退出/)).toBeNull();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();
    expect(container).toBeEmptyDOMElement();
  });

  it("drops the degraded-history copy but still offers native agent resume", async () => {
    renderBar("degraded");
    expect(screen.queryByText("历史未能完整恢复，已进入新的 shell")).toBeNull();
    expect(screen.getByText("上次使用的 Kimi Code 已退出；历史仅供参考")).toBeInTheDocument();
    expect(await screen.findByTestId("terminal-resume-agent")).toBeInTheDocument();
  });

  it("renders an empty bar when the degraded history produced no replay", () => {
    useStore.getState().setTerminalTabs([makeTab("pane-1", { lastAgentId: "" })]);
    const { container } = render(
      <TerminalRecoveryBar paneId="pane-1" historyState="degraded" hasHistory={false} />,
    );
    expect(screen.queryByText("历史未能完整恢复，已进入新的 shell")).toBeNull();
    expect(container).toBeEmptyDOMElement();
  });

  it("renders nothing when there is no history or previous agent", () => {
    useStore.getState().setTerminalTabs([makeTab("pane-1", { lastAgentId: "" })]);
    const { container } = render(
      <TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory={false} />,
    );
    expect(container).toBeEmptyDOMElement();
  });
});

describe("TerminalRecoveryBar resume availability", () => {
  it.each([
    { installed: false, runtime_visible: null },
    { runtime_visible: false },
    { resume_command: null },
    { resume_command: " \t" },
  ] as Partial<AgentInfo>[])("hides the resume entry for an unavailable catalog row: %o", async (over) => {
    await seedCatalog(over);
    renderBar();
    expect(screen.getByText("上次使用的 Kimi Code 已退出；历史仅供参考")).toBeInTheDocument();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();
    expect(resumeMock).not.toHaveBeenCalled();
  });

  it("hides the resume button until shellInputIdle confirms idle (no optimistic true flash)", async () => {
    let resolveIdle!: (idle: boolean) => void;
    invokeMock.mockImplementation((command) =>
      command === "shell_input_idle" ? new Promise<boolean>((r) => { resolveIdle = r; }) : Promise.resolve(undefined));
    renderBar();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();
    await act(async () => resolveIdle(true));
    expect(await screen.findByTestId("terminal-resume-agent")).toBeEnabled();
  });

  it("offers resume only for an installed, runtime-visible agent with a command", async () => {
    renderBar();
    expect(await screen.findByTestId("terminal-resume-agent")).toBeEnabled();
  });

  it("uses backend idle instead of a path-like foreground title", async () => {
    invokeMock.mockImplementation(async (command) => command === "shell_input_idle" ? false : undefined);
    useStore.getState().setTerminalTabs([
      makeTab("pane-1", { hasForeground: false, title: "/work/file.ts" }),
    ]);
    renderBar();
    await waitFor(() => expect(screen.queryByTestId("terminal-resume-agent")).toBeNull());
    expect(resumeMock).not.toHaveBeenCalled();
  });

  it("allows an idle pwsh despite the legacy title heuristic", async () => {
    invokeMock.mockImplementation(async (command) => command === "shell_input_idle" ? true : undefined);
    useStore.getState().setTerminalTabs([
      makeTab("pane-1", { hasForeground: true, title: "pwsh" }),
    ]);
    renderBar();
    expect(await screen.findByTestId("terminal-resume-agent")).toBeEnabled();
  });
});

describe("TerminalRecoveryBar running-agent watcher", () => {
  it("does not treat command submission as recovery and hides only after a matching appearance", async () => {
    renderBar();
    fireEvent.click(await screen.findByTestId("terminal-resume-agent"));
    await waitFor(() => {
      expect(screen.getByText("恢复命令已发送，等待 Kimi Code 启动…")).toBeInTheDocument();
    });
    expect(screen.queryByText(/已恢复/)).toBeNull();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();

    appear("pane-2", "kimi-code");
    expect(screen.getByText(/恢复命令已发送/)).toBeInTheDocument();
    appear("pane-1", "kimi-code");
    expect(screen.queryByText(/恢复命令已发送/)).toBeNull();
    expect(screen.queryByText(/已退出/)).toBeNull();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();
  });

  it("does not hide an existing exit prompt for another pane", async () => {
    renderBar();
    expect(await screen.findByTestId("terminal-resume-agent")).toBeInTheDocument();
    appear("pane-2", "kimi-code");
    expect(screen.getByTestId("terminal-resume-agent")).toBeInTheDocument();
  });

  it("does not offer resume for the previous agent after the watcher observes a different agent", async () => {
    renderBar();
    await screen.findByTestId("terminal-resume-agent");
    appear("pane-1", "codex");
    expect(screen.queryByText(/Kimi Code 已退出/)).toBeNull();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();
  });

  it("returns to a retryable exit state after the recovered agent exits", async () => {
    renderBar();
    fireEvent.click(await screen.findByTestId("terminal-resume-agent"));
    await waitFor(() => expect(screen.getByText(/恢复命令已发送/)).toBeInTheDocument());
    appear("pane-1", "kimi-code");
    expect(screen.queryByText(/恢复命令已发送/)).toBeNull();

    act(() => {
      applyInteractionEvent({
        kind: "agent_exited",
        tab_id: "pane-1",
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
    });

    expect(screen.getByText(/Kimi Code 已退出/)).toBeInTheDocument();
    expect(screen.queryByText(/恢复命令已发送/)).toBeNull();
    expect(await screen.findByTestId("terminal-resume-agent")).toBeEnabled();
  });
});

describe("TerminalRecoveryBar catalog refresh", () => {
  /** 目录快照:agent 已安装。 */
  function installedCatalog(): void {
    invokeMock.mockImplementation(async (command) => {
      if (command === "shell_input_idle") return true;
      if (command === "agents_list") return { agents: [makeAgent()], warnings: [] };
      return undefined;
    });
  }

  it("refreshes the catalog when the bar appears so a newly installed agent stays resumable", async () => {
    // 旧快照:agent 还没装 —— 只信缓存就没有续聊入口。
    invokeMock.mockImplementation(async (command) =>
      command === "agents_list" ? { agents: [], warnings: [] } : undefined);
    await refreshAgentsCache();
    expect(getCachedAgents()).toEqual([]);

    // 新快照:agent 已安装。恢复栏出现即刷新目录,入口才拿得到。
    installedCatalog();
    renderBar();
    await waitFor(() => expect(screen.getByTestId("terminal-resume-agent")).toBeInTheDocument());
  });

  it("forces a fresh probe when the cached catalog lacks the current agent", async () => {
    // 旧快照(安装前)不含当前 pane 的 agent;之后新探测若与它合并,
    // 就永远拿不到新装 agent 的续聊入口(2026-11-15 独立复审)。
    const pending: Array<(value: unknown) => void> = [];
    invokeMock.mockImplementation((command) => {
      if (command === "shell_input_idle") return Promise.resolve(true);
      if (command === "agents_list") {
        return new Promise((resolve) => pending.push(resolve));
      }
      return Promise.resolve(undefined);
    });
    const emptySnapshot = refreshAgentsCache();
    await Promise.resolve();
    pending[0]!({ agents: [], warnings: [] });
    await emptySnapshot;
    expect(getCachedAgents()).toEqual([]);
    // 一个旧代际探测在途(与安装前的探测同代):强制新探测不得复用它。
    void refreshAgentsCache();
    await Promise.resolve();
    expect(pending).toHaveLength(2);

    renderBar();
    await waitFor(() => expect(pending).toHaveLength(3));
    pending[2]!({ agents: [makeAgent()], warnings: [] });
    await waitFor(() => expect(screen.getByTestId("terminal-resume-agent")).toBeInTheDocument());
  });

  it("does not write to the shell while refreshing the catalog", async () => {
    installedCatalog();
    renderBar();
    await waitFor(() => expect(screen.getByTestId("terminal-resume-agent")).toBeInTheDocument());
    expect(invokeMock.mock.calls.some(([command]) => command === "write_to_shell")).toBe(false);
  });

  it("probes the catalog once when several panes mount", async () => {
    installedCatalog();
    useStore.getState().setTerminalTabs([
      makeTab("pane-1"),
      makeTab("pane-2"),
    ]);
    const before = invokeMock.mock.calls.filter(([command]) => command === "agents_list").length;
    render(
      <>
        <TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory />
        <TerminalRecoveryBar paneId="pane-2" historyState="ready" hasHistory />
      </>,
    );
    await waitFor(() => expect(screen.getAllByTestId("terminal-resume-agent")).toHaveLength(2));
    const after = invokeMock.mock.calls.filter(([command]) => command === "agents_list").length;
    expect(after - before).toBe(1);
  });

  it("keeps the resume button hidden and writes nothing while the shell is not idle", async () => {
    invokeMock.mockImplementation(async (command) =>
      command === "shell_input_idle" ? false : undefined);
    renderBar();
    await waitFor(() => expect(screen.queryByTestId("terminal-resume-agent")).toBeNull());
    expect(invokeMock.mock.calls.some(([command]) => command === "write_to_shell")).toBe(false);
  });
});

describe("TerminalRecoveryBar transient static-history notice", () => {
  beforeEach(() => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  const staticCopy = "以下为上次会话的只读历史，当前是新的 shell";

  it("shows the static-history copy once and drops the empty bar afterwards", async () => {
    useStore.getState().setTerminalTabs([makeTab("pane-1", { lastAgentId: "" })]);
    const { container } = render(
      <TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory />,
    );
    expect(screen.getByText(staticCopy)).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(6_000);
    });
    expect(screen.queryByText(staticCopy)).toBeNull();
    expect(container).toBeEmptyDOMElement();
  });

  it("does not re-light the notice on an ordinary re-render", async () => {
    useStore.getState().setTerminalTabs([makeTab("pane-1", { lastAgentId: "" })]);
    const { container, rerender } = render(
      <TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory />,
    );
    await act(async () => {
      vi.advanceTimersByTime(6_000);
    });
    rerender(<TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory />);
    expect(screen.queryByText(staticCopy)).toBeNull();
    expect(container).toBeEmptyDOMElement();
  });

  it("shows the notice again after a reconnect and dismisses it again", async () => {
    useStore.getState().setTerminalTabs([makeTab("pane-1", { lastAgentId: "" })]);
    const { rerender } = render(
      <TerminalRecoveryBar paneId="pane-1" historyState="loading" hasHistory={false} />,
    );
    rerender(<TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory />);
    expect(screen.getByText(staticCopy)).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(6_000);
    });
    expect(screen.queryByText(staticCopy)).toBeNull();
  });

  it("re-arms the notice after leaving ready/has-history even without a loading phase", async () => {
    // 新交接判定与 loading 解耦(2026-11-15):历史消失(degraded / 无历史)
    // 后再次交接完成时,提示必须能重新亮起 —— 旧实现只依赖 loading 复位。
    useStore.getState().setTerminalTabs([makeTab("pane-1", { lastAgentId: "" })]);
    const { rerender } = render(
      <TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory />,
    );
    expect(screen.getByText(staticCopy)).toBeInTheDocument();
    await act(async () => {
      vi.advanceTimersByTime(6_000);
    });
    expect(screen.queryByText(staticCopy)).toBeNull();

    rerender(<TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory={false} />);
    expect(screen.queryByText(staticCopy)).toBeNull();
    rerender(<TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory />);
    expect(screen.getByText(staticCopy)).toBeInTheDocument();
  });

  it("re-arms the notice after a degraded handoff", async () => {
    useStore.getState().setTerminalTabs([makeTab("pane-1", { lastAgentId: "" })]);
    const { rerender } = render(
      <TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory />,
    );
    await act(async () => {
      vi.advanceTimersByTime(6_000);
    });
    rerender(<TerminalRecoveryBar paneId="pane-1" historyState="degraded" hasHistory />);
    expect(screen.queryByText(staticCopy)).toBeNull();
    rerender(<TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory />);
    expect(screen.getByText(staticCopy)).toBeInTheDocument();
  });

  it("never shows the degraded-history copy after the notice window", async () => {
    render(<TerminalRecoveryBar paneId="pane-1" historyState="degraded" hasHistory />);
    await act(async () => {
      vi.advanceTimersByTime(6_000);
    });
    expect(screen.queryByText("历史未能完整恢复，已进入新的 shell")).toBeNull();
    expect(screen.getByText(/Kimi Code 已退出/)).toBeInTheDocument();
    expect(await screen.findByTestId("terminal-resume-agent")).toBeInTheDocument();
  });

  it("keeps the agent-exit copy and the resume action visible after the notice window", async () => {
    renderBar();
    await act(async () => {
      vi.advanceTimersByTime(6_000);
    });
    expect(screen.getByText(/Kimi Code 已退出/)).toBeInTheDocument();
    expect(await screen.findByTestId("terminal-resume-agent")).toBeInTheDocument();
  });
});

describe("TerminalRecoveryBar resume action", () => {
  it("keeps a failed submission manually retryable", async () => {
    resumeMock
      .mockResolvedValueOnce({ kind: "rejected", reason: "write-failed" })
      .mockResolvedValueOnce({ kind: "submitted", agentId: "kimi-code" });
    renderBar();
    fireEvent.click(await screen.findByTestId("terminal-resume-agent"));
    await waitFor(() => expect(screen.getByText(/恢复命令发送失败/)).toBeInTheDocument());
    expect(screen.getByTestId("terminal-resume-agent")).toBeEnabled();
    fireEvent.click(screen.getByTestId("terminal-resume-agent"));
    await waitFor(() => expect(screen.getByText(/恢复命令已发送/)).toBeInTheDocument());
    expect(resumeMock).toHaveBeenCalledTimes(2);
    expect(resumeMock).toHaveBeenNthCalledWith(1, "pane-1");
    expect(resumeMock).toHaveBeenNthCalledWith(2, "pane-1");
  });

  it("prevents re-entry while a click is still in flight", async () => {
    let finish!: () => void;
    resumeMock.mockReturnValue(new Promise((resolve) => {
      finish = () => resolve({ kind: "submitted", agentId: "kimi-code" });
    }));
    renderBar();
    const button = await screen.findByTestId("terminal-resume-agent");
    fireEvent.click(button);
    fireEvent.click(button);
    expect(resumeMock).toHaveBeenCalledTimes(1);
    expect(button).toBeDisabled();
    await act(async () => finish());
    await waitFor(() => expect(screen.getByText(/恢复命令已发送/)).toBeInTheDocument());
    expect(resumeMock).toHaveBeenCalledTimes(1);
  });

  it("returns to the idle prompt after cancellation without writing success copy", async () => {
    resumeMock.mockResolvedValue({ kind: "cancelled" });
    renderBar();
    fireEvent.click(await screen.findByTestId("terminal-resume-agent"));
    await waitFor(() => expect(screen.getByTestId("terminal-resume-agent")).toBeEnabled());
    expect(screen.queryByText(/恢复命令已发送/)).toBeNull();
    expect(screen.queryByText(/发送失败/)).toBeNull();
  });

  it("clears submitted waiting and permits a fresh retry after reconnect", async () => {
    const { rerender } = renderBar();
    fireEvent.click(await screen.findByTestId("terminal-resume-agent"));
    await waitFor(() => expect(screen.getByText(/恢复命令已发送/)).toBeInTheDocument());

    act(() => {
      useStore.getState().setTerminalTabs([
        makeTab("pane-1", { sessionId: "session-reconnected" }),
      ]);
    });
    rerender(<TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory />);

    fireEvent.click(await screen.findByTestId("terminal-resume-agent"));
    expect(screen.queryByText(/恢复命令已发送/)).toBeNull();
    await waitFor(() => expect(resumeMock).toHaveBeenCalledTimes(2));
  });

  it("does not apply a late submitted result to a replacement session", async () => {
    let finish!: () => void;
    resumeMock.mockReturnValue(new Promise((resolve) => {
      finish = () => resolve({ kind: "submitted", agentId: "kimi-code" });
    }));
    const { rerender } = renderBar();
    fireEvent.click(await screen.findByTestId("terminal-resume-agent"));

    act(() => {
      useStore.getState().setTerminalTabs([
        makeTab("pane-1", { sessionId: "session-reconnected" }),
      ]);
    });
    rerender(<TerminalRecoveryBar paneId="pane-1" historyState="ready" hasHistory />);
    await act(async () => finish());

    expect(screen.queryByText(/恢复命令已发送/)).toBeNull();
    expect(await screen.findByTestId("terminal-resume-agent")).toBeEnabled();
  });
});

describe("TerminalRecoveryBar AGY confirmation", () => {
  const agentId = "antigravity-cli";
  const waiting = /恢复命令已发送，等待 Antigravity CLI 启动/;
  const unconfirmed = /未确认 Antigravity CLI 启动/;

  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  async function beginResume(shellIdle = () => true) {
    const agent = makeAgent({ id: agentId, display_name: "Antigravity CLI", resume_command: "agy -c" });
    invokeMock.mockImplementation(async (command) => {
      if (command === "shell_input_idle") return shellIdle();
      return command === "agents_list" ? { agents: [agent], warnings: [] } : undefined;
    });
    __resetAgentsCacheForTests();
    await refreshAgentsCache();
    useStore.getState().setTerminalTabs([
      makeTab("pane-1", { lastAgentId: agentId }),
      makeTab("pane-2", { lastAgentId: agentId }),
    ]);
    resumeMock.mockResolvedValue({ kind: "submitted", agentId });
    const view = renderBar();
    await act(async () => {});
    await act(async () => {
      fireEvent.click(screen.getByTestId("terminal-resume-agent"));
    });
    expect(screen.getByText(waiting)).toBeInTheDocument();
    return view;
  }

  it("requires a fresh shell idle proof before offering a manual retry after 20 seconds", async () => {
    let idle = true;
    await beginResume(() => idle);
    idle = false;
    await act(async () => {
      vi.advanceTimersByTime(19_999);
    });
    expect(screen.getByText(waiting)).toBeInTheDocument();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();

    await act(async () => {
      vi.advanceTimersByTime(1);
    });
    expect(screen.getByText(unconfirmed)).toBeInTheDocument();
    expect(screen.queryByText(waiting)).toBeNull();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();
    expect(resumeMock).toHaveBeenCalledTimes(1);

    idle = true;
    await act(async () => {
      useStore.getState().setTerminalTabs([makeTab("pane-1", { lastAgentId: agentId, title: "zsh" })]);
      vi.advanceTimersByTime(200);
    });
    expect(screen.getByTestId("terminal-resume-agent")).toBeEnabled();
    expect(resumeMock).toHaveBeenCalledTimes(1);
    await act(async () => {
      fireEvent.click(screen.getByTestId("terminal-resume-agent"));
    });
    expect(resumeMock).toHaveBeenCalledTimes(2);
  });

  it.each([
    { cwd: "/work/other" },
    { sessionId: "replacement-session" },
    { lastAgentId: "kimi-code" },
  ])("discards a pending AGY confirmation when pane identity changes: %o", async (over) => {
    await beginResume();
    await act(async () => {
      useStore.getState().setTerminalTabs([makeTab("pane-1", { lastAgentId: agentId, ...over })]);
    });
    expect(screen.queryByText(waiting)).toBeNull();
    await act(async () => {
      vi.advanceTimersByTime(20_000);
    });
    expect(screen.queryByText(unconfirmed)).toBeNull();
    expect(resumeMock).toHaveBeenCalledTimes(1);
  });

  it("confirms AGY only when the matching pane is registered", async () => {
    await beginResume();
    const entry = (paneId: string) => ({
      tab_id: paneId,
      agent_id: agentId,
      display_name: "Antigravity CLI",
      state: "running" as const,
      excerpt: "",
      options: [],
    });
    act(() => applyAgentStatusSnapshot([entry("pane-2")]));
    expect(screen.getByText(waiting)).toBeInTheDocument();
    act(() => applyAgentStatusSnapshot([entry("pane-1"), entry("pane-2")]));
    expect(screen.queryByText(waiting)).toBeNull();
    await act(async () => {
      vi.advanceTimersByTime(20_000);
    });
    expect(screen.queryByText(unconfirmed)).toBeNull();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();
  });

  it("transitions standard catalog agents from waiting to unconfirmed and retryable after 20 seconds", async () => {
    let idle = true;
    invokeMock.mockImplementation(async (command) => {
      if (command === "shell_input_idle") return idle;
      if (command === "agents_list") return { agents: [makeAgent()], warnings: [] };
      return undefined;
    });
    renderBar();
    await act(async () => {});
    idle = false;
    await act(async () => {
      fireEvent.click(screen.getByTestId("terminal-resume-agent"));
    });
    expect(screen.getByText(/等待 Kimi Code 启动/)).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(19_999);
    });
    expect(screen.getByText(/等待 Kimi Code 启动/)).toBeInTheDocument();

    await act(async () => {
      vi.advanceTimersByTime(1);
    });
    expect(screen.getByText(/未确认 Kimi Code 启动/)).toBeInTheDocument();
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();

    idle = true;
    await act(async () => {
      useStore.getState().setTerminalTabs([makeTab("pane-1", { title: "zsh" })]);
      vi.advanceTimersByTime(200);
    });
    expect(screen.getByTestId("terminal-resume-agent")).toBeEnabled();
  });

  it("coalesces rapid title updates and retries with bounded backoff after transient false idle", async () => {
    let idle = false;
    let probeCount = 0;
    invokeMock.mockImplementation(async (command) => {
      if (command === "shell_input_idle") {
        probeCount += 1;
        return idle;
      }
      if (command === "agents_list") return { agents: [makeAgent()], warnings: [] };
      return undefined;
    });
    renderBar();
    await act(async () => {});
    expect(probeCount).toBe(1);
    expect(screen.queryByTestId("terminal-resume-agent")).toBeNull();

    // 快速连续标题变更在 200ms 防抖窗口内合并为一次探测
    await act(async () => {
      useStore.getState().setTerminalTabs([makeTab("pane-1", { title: "t1" })]);
    });
    await act(async () => {
      useStore.getState().setTerminalTabs([makeTab("pane-1", { title: "t2" })]);
    });
    await act(async () => {
      useStore.getState().setTerminalTabs([makeTab("pane-1", { title: "t3" })]);
    });
    expect(probeCount).toBe(1);

    await act(async () => {
      vi.advanceTimersByTime(200);
    });
    expect(probeCount).toBe(2);

    // 标题不再变化，precmd 退避重试在 500ms 后再次探测并恢复按钮
    idle = true;
    await act(async () => {
      vi.advanceTimersByTime(500);
    });
    expect(probeCount).toBe(3);
    expect(screen.getByTestId("terminal-resume-agent")).toBeEnabled();
  });
});
});
