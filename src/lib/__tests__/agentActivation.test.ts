import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { useStore } from "../store";
import {
  applyAgentStatusSnapshot,
  applyInteractionEvent,
  __resetRunningAgentsForTests,
} from "../runningAgents";
import { activateAgentFromSidebar } from "../agentActivation";

vi.mock("../llm", () => ({
  runAgent: vi.fn().mockResolvedValue("started"),
  isLocalBaseUrl: vi.fn().mockReturnValue(false),
  stopAgent: vi.fn(),
}));
import { runAgent } from "../llm";

beforeEach(() => {
  vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
    cb(0);
    return 0;
  });
});
afterEach(() => vi.unstubAllGlobals());

describe("activateAgentFromSidebar", () => {
  beforeEach(() => {
    __resetRunningAgentsForTests();
    vi.clearAllMocks();
    document.body.innerHTML = "";
    useStore.setState({
      agentTarget: null,
      pendingAgentTargetNote: null,
      llmStreaming: false,
      terminal: {
        activeTabId: "t2",
        tabs: [
          { id: "t1", layout: { kind: "leaf", paneId: "p1" }, panes: { p1: { id: "p1", sessionId: null, title: "pwsh", cwd: "~/a", hasForeground: false, status: "alive", createdAt: 1 } }, activePaneId: "p1", createdAt: 1 },
          { id: "t2", layout: { kind: "leaf", paneId: "p2" }, panes: { p2: { id: "p2", sessionId: null, title: "pwsh", cwd: "~/b", hasForeground: false, status: "alive", createdAt: 2 } }, activePaneId: "p2", createdAt: 2 },
        ],
      },
    } as never);
  });

  it("点击完成选择、绑定和聚焦，但不自动发起状态汇报", () => {
    applyAgentStatusSnapshot([{ tab_id: "p1", agent_id: "kimi-code", display_name: "Kimi Code", state: "running", excerpt: "正在写测试", options: [] }]);
    document.body.innerHTML = '<textarea data-testid="composer-input"></textarea>';
    activateAgentFromSidebar("p1");
    const st = useStore.getState();
    expect(st.terminal.activeTabId).toBe("t1");
    expect(st.terminal.tabs[0].activePaneId).toBe("p1");
    expect(st.agentTarget).toMatchObject({ tabId: "p1", agentId: "kimi-code", label: "Kimi Code #1" });
    expect(document.activeElement).toBe(document.querySelector('[data-testid="composer-input"]'));
    expect(runAgent).not.toHaveBeenCalled();
  });

  it("点击 AGY 打开对应终端并聚焦原生输入，保留原 Chat 绑定", () => {
    applyAgentStatusSnapshot([
      { tab_id: "p1", agent_id: "antigravity-cli", display_name: "Antigravity CLI", state: "running", excerpt: "", options: [] },
      { tab_id: "p2", agent_id: "codex", display_name: "Codex", state: "running", excerpt: "", options: [] },
    ]);
    document.body.innerHTML = '<textarea data-testid="composer-input"></textarea><textarea class="terminal-overlay" data-pane-id="p1"></textarea>';
    activateAgentFromSidebar("p2");
    useStore.getState().setViewMode("chat-focused");
    activateAgentFromSidebar("p1");
    const st = useStore.getState();
    expect(st.terminal.activeTabId).toBe("t1");
    expect(st.viewMode).toBe("split");
    expect(st.agentTarget?.agentId).toBe("codex");
    expect(st.pendingAgentTargetNote).toBeNull();
    expect(document.activeElement).toBe(document.querySelector('[data-pane-id="p1"]'));
    expect(runAgent).not.toHaveBeenCalled();
  });

  it("跨 agent 换绑保留一次性切换便签", () => {
    applyAgentStatusSnapshot([
      { tab_id: "p1", agent_id: "kimi-code", display_name: "Kimi Code", state: "running", excerpt: "", options: [] },
      { tab_id: "p2", agent_id: "claude-code", display_name: "Claude Code", state: "running", excerpt: "", options: [] },
    ]);
    activateAgentFromSidebar("p1");
    activateAgentFromSidebar("p2");
    expect(useStore.getState().pendingAgentTargetNote).toBeTruthy();
    expect(useStore.getState().agentTarget?.label).toBe("Claude Code #2");
    expect(runAgent).not.toHaveBeenCalled();
  });

  it("paneId 不在运行清单时 no-op", () => {
    activateAgentFromSidebar("ghost");
    expect(useStore.getState().agentTarget).toBeNull();
    expect(runAgent).not.toHaveBeenCalled();
  });

  it("远程实例与本机一样绑定和聚焦，但不切换本地终端", () => {
    applyInteractionEvent(
      { kind: "agent_appeared", tab_id: "remote:dev-b:t1", agent_id: "kimi-code", excerpt: "", options: [] },
      { deviceId: "dev-b", deviceName: "公司 PC" },
      { generation: "42:opaque" },
    );
    activateAgentFromSidebar("remote:dev-b:t1");
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
    expect(useStore.getState().agentTarget).toMatchObject({
      tabId: "remote:dev-b:t1", agentId: "kimi-code", deviceId: "dev-b", deviceName: "公司 PC", generation: "42:opaque",
    });
    expect(runAgent).not.toHaveBeenCalled();
  });
});
