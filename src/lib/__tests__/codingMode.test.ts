import { beforeEach, describe, expect, it, vi } from "vitest";

const runAgentMock = vi.hoisted(() => vi.fn());
const llmDecideMock = vi.hoisted(() => vi.fn());
const waitingNowMock = vi.hoisted(() => vi.fn());
const idleNowMock = vi.hoisted(() => vi.fn());
const channelSetCodingModeMock = vi.hoisted(() => vi.fn().mockResolvedValue(undefined));
const coordinationCodingModeSetMock = vi.hoisted(() => vi.fn().mockResolvedValue(undefined));
const showToastMock = vi.hoisted(() => vi.fn());
const snapshotMock = vi.hoisted(() => vi.fn());
const overviewMock = vi.hoisted(() => vi.fn());
const reportInteractionMock = vi.hoisted(() => vi.fn());
const reportEpoch = vi.hoisted(() => ({ value: 0 }));
vi.mock("../codingReports", () => ({
  queueCodingOverviewReport: overviewMock,
  queueCodingInteractionReport: reportInteractionMock,
  clearCodingReports: vi.fn(() => { reportEpoch.value++; }),
  codingReportsGeneration: () => reportEpoch.value,
}));

vi.mock("../llm", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../llm")>();
  return { ...orig, runAgent: runAgentMock };
});
vi.mock("../llmClient", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../llmClient")>();
  return { ...orig, llmDecide: llmDecideMock };
});
vi.mock("../tauri", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../tauri")>();
  return { ...orig, interactionWaitingNow: waitingNowMock, interactionIdleNow: idleNowMock, agentStatusSnapshot: snapshotMock };
});
vi.mock("../channelClient", () => ({ channelSetCodingMode: channelSetCodingModeMock }));
vi.mock("../coordination", () => ({ coordinationCodingModeSet: coordinationCodingModeSetMock }));
vi.mock("../toast", () => ({ showToast: showToastMock }));

import { useStore, type AgentTargetBinding } from "../store";
import { useAuth } from "../auth";
import {
  handleCodingInteraction,
  refreshCodingWatches,
  syncChannelCodingMode,
  clearCodingModeForNewSession,
  __resetCodingModeForTests,
} from "../codingMode";
import { __resetInteractionsForTests } from "../interactionNotices";
import { getAgentActivity } from "../agentActivity";
import { getRunningAgent, applyAgentStatusSnapshot, applyInteractionEvent, __resetRunningAgentsForTests } from "../runningAgents";
import { stopAgent } from "../llm";
import type { TuiInteractionPayload } from "../tauri";

function waitingEvt(tab = "tab-1"): TuiInteractionPayload {
  return { kind: "waiting", tab_id: tab, agent_id: "kimi-code", excerpt: "Run this command?", options: [] };
}
function idleEvt(tab = "tab-1"): TuiInteractionPayload {
  return { kind: "idle", tab_id: tab, agent_id: "kimi-code", excerpt: "done", options: [] };
}
function binding(agentId = "kimi-code"): AgentTargetBinding {
  return { tabId: "tab-1", agentId, displayName: agentId, label: `${agentId} #1` };
}
function seedTab(id = "tab-1"): void {
  useStore.setState((s) => ({
    terminal: {
      ...s.terminal,
      tabs: [
        ...s.terminal.tabs,
        {
          id,
          layout: { kind: "leaf", paneId: id },
          panes: {
            [id]: {
              id,
              sessionId: `s-${id}`,
              title: id,
              cwd: "~",
              hasForeground: false,
              status: "alive" as const,
              createdAt: 1,
            },
          },
          activePaneId: id,
          createdAt: 1,
        },
      ],
    },
  }));
}

async function flushAsync(): Promise<void> {
  for (let i = 0; i < 10; i++) await Promise.resolve();
}

describe("codingMode 本地事实维护", () => {
  beforeEach(() => {
    __resetCodingModeForTests();
    __resetRunningAgentsForTests();
    __resetInteractionsForTests();
    runAgentMock.mockReset();
    llmDecideMock.mockReset();
    showToastMock.mockReset();
    overviewMock.mockReset();
    reportInteractionMock.mockReset();
    snapshotMock.mockReset().mockResolvedValue([]);
    waitingNowMock.mockReset().mockResolvedValue([]);
    idleNowMock.mockReset().mockResolvedValue([]);
    channelSetCodingModeMock.mockReset().mockResolvedValue(undefined);
    coordinationCodingModeSetMock.mockReset().mockResolvedValue(undefined);
    useStore.setState({ agentTarget: null, currentConversationId: "", messages: [] });
    useStore.getState().setTerminalTabs([]);
    useStore.getState().setCodingMode(true);
    useStore.getState().setLLMStreaming(false);
    useAuth.setState({ requestSettingsOpen: false });
    seedTab();
  });

  it("所有 watcher 事件只维护本地事实，绝不启动模型或快速决策回合", async () => {
    const events: TuiInteractionPayload[] = [
      waitingEvt(),
      idleEvt(),
      { kind: "busy", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "working", options: [] },
      { kind: "agent_appeared", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] },
      { kind: "agent_exited", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] },
      { kind: "status_update", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] },
    ];
    for (const evt of events) handleCodingInteraction(evt);
    await flushAsync();
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(llmDecideMock).not.toHaveBeenCalled();
  });

  it("活动锚点记录真实状态，status_update 不覆盖，resolved 清除", () => {
    handleCodingInteraction(waitingEvt());
    expect(getAgentActivity("tab-1")?.kind).toBe("waiting");
    handleCodingInteraction({ kind: "status_update", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(getAgentActivity("tab-1")?.kind).toBe("waiting");
    handleCodingInteraction({ kind: "resolved", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(getAgentActivity("tab-1")).toBeUndefined();
  });

  it("refresh 同 pane 同时返回 waiting 与旧 idle 时，当前 waiting 优先回填通知和活动", async () => {
    waitingNowMock.mockResolvedValue([waitingEvt()]);
    idleNowMock.mockResolvedValue([idleEvt()]);
    await refreshCodingWatches();
    expect(useStore.getState().messages.some((m) => m.interactionNotice?.status === "pending" && m.interactionNotice.excerpt === "Run this command?")).toBe(true);
    expect(getAgentActivity("tab-1")?.kind).toBe("waiting");
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(llmDecideMock).not.toHaveBeenCalled();
  });

  it("refresh 在模式关闭时零查询", async () => {
    useStore.getState().setCodingMode(false);
    await refreshCodingWatches();
    expect(waitingNowMock).not.toHaveBeenCalled();
    expect(idleNowMock).not.toHaveBeenCalled();
    expect(snapshotMock).not.toHaveBeenCalled();
    expect(overviewMock).not.toHaveBeenCalled();
  });

  it("开启回填权威全局状态后汇报一次，不为每条回填另起报告", async () => {
    snapshotMock.mockResolvedValue([{ tab_id: "tab-1", agent_id: "codex", display_name: "Codex", state: "idle", excerpt: "done", options: [] }]);
    idleNowMock.mockResolvedValue([{ ...idleEvt(), agent_id: "codex" }]);
    overviewMock.mockImplementationOnce(() => {
      expect(getRunningAgent("tab-1")).toMatchObject({ agentId: "codex", state: "idle" });
    });
    await refreshCodingWatches();
    expect(overviewMock).toHaveBeenCalledTimes(1);
    expect(reportInteractionMock).not.toHaveBeenCalled();
  });

  it("关闭再开启使旧回填失效，不向新模式代际补旧通知", async () => {
    let resolveWaits!: (events: TuiInteractionPayload[]) => void;
    waitingNowMock.mockImplementationOnce(() => new Promise((resolve) => { resolveWaits = resolve; }));
    const refresh = refreshCodingWatches();
    useStore.getState().setCodingMode(false);
    useStore.getState().setCodingMode(true);
    resolveWaits([waitingEvt()]);
    await refresh;
    expect(overviewMock).not.toHaveBeenCalled();
    expect(useStore.getState().messages.some((m) => m.interactionNotice?.status === "pending")).toBe(false);
  });

  it("实时事件交给汇报调度，事实回填不重复调度", () => {
    handleCodingInteraction(idleEvt());
    expect(reportInteractionMock).toHaveBeenCalledWith(idleEvt());
  });

  it.each([
    { before: "idle", kind: "busy", after: "running" },
    { before: "running", kind: "idle", after: "idle" },
    { before: "waiting", kind: "agent_exited", after: undefined },
  ] as const)("开启回填跨实时 $kind 时保留最新事实和退出墓碑", async ({ before, kind, after }) => {
    const stale = { tab_id: "tab-1", agent_id: "kimi-code", display_name: "Kimi Code", state: before, excerpt: "old-output", options: [] };
    applyAgentStatusSnapshot([stale]);
    snapshotMock.mockResolvedValue([stale]);
    idleNowMock.mockResolvedValue(before === "idle" ? [{ ...idleEvt(), excerpt: "old-output" }] : []);
    let releaseWaiting!: (events: TuiInteractionPayload[]) => void;
    waitingNowMock.mockImplementationOnce(() => new Promise((resolve) => { releaseWaiting = resolve; }));
    const refresh = refreshCodingWatches();
    const latest: TuiInteractionPayload = { kind, tab_id: "tab-1", agent_id: "kimi-code", excerpt: "new-output", options: [] };
    applyInteractionEvent(latest);
    handleCodingInteraction(latest);
    releaseWaiting(before === "waiting" ? [waitingEvt()] : []);
    await refresh;
    expect(getRunningAgent("tab-1")?.state).toBe(after);
    if (after) expect(getRunningAgent("tab-1")?.excerpt).toBe("new-output");
    expect(getAgentActivity("tab-1")?.kind).toBe(kind);
    expect(useStore.getState().messages.some((m) => m.interactionNotice?.status === "pending")).toBe(false);
    expect(overviewMock).toHaveBeenCalledTimes(1);
  });

  it("首次快照前等待已解除时，同批旧 waiting 不重挂通知", async () => {
    snapshotMock.mockResolvedValue([{ tab_id: "tab-1", agent_id: "kimi-code", display_name: "Kimi Code", state: "waiting", excerpt: "old-menu", options: [] }]);
    let releaseWaiting!: (events: TuiInteractionPayload[]) => void;
    waitingNowMock.mockImplementationOnce(() => new Promise((resolve) => { releaseWaiting = resolve; }));
    const refresh = refreshCodingWatches();
    const resolved: TuiInteractionPayload = { kind: "resolved", tab_id: "tab-1", agent_id: "", excerpt: "", options: [] };
    applyInteractionEvent(resolved);
    handleCodingInteraction(resolved);
    releaseWaiting([waitingEvt()]);
    await refresh;
    expect(getRunningAgent("tab-1")).toBeUndefined();
    expect(getAgentActivity("tab-1")).toBeUndefined();
    expect(useStore.getState().messages.some((m) => m.interactionNotice?.status === "pending")).toBe(false);
  });

  it("停止取消仍在回填中的开启报告，迟到结果只更新本地事实", async () => {
    let resolveWaits!: (events: TuiInteractionPayload[]) => void;
    waitingNowMock.mockImplementationOnce(() => new Promise((resolve) => { resolveWaits = resolve; }));
    const refresh = refreshCodingWatches();
    stopAgent();
    resolveWaits([waitingEvt()]);
    await refresh;
    expect(overviewMock).not.toHaveBeenCalled();
    expect(useStore.getState().messages.some((m) => m.interactionNotice?.status === "pending")).toBe(true);
  });

  it("waiting 查询失败不阻断 idle 回填，权威快照成功时仍可整体汇报", async () => {
    waitingNowMock.mockRejectedValue(new Error("down"));
    idleNowMock.mockResolvedValue([idleEvt()]);
    await refreshCodingWatches();
    expect(getAgentActivity("tab-1")?.kind).toBe("idle");
    expect(overviewMock).toHaveBeenCalledTimes(1);
  });

  it("idle 查询失败不阻断 waiting 回填，权威快照成功时仍可整体汇报", async () => {
    waitingNowMock.mockResolvedValue([waitingEvt()]);
    idleNowMock.mockRejectedValue(new Error("down"));
    await refreshCodingWatches();
    expect(getAgentActivity("tab-1")?.kind).toBe("waiting");
    expect(overviewMock).toHaveBeenCalledTimes(1);
  });

  it("权威快照失败时保留成功的增量事实，但不得把未知工作区汇报为空", async () => {
    snapshotMock.mockRejectedValue(new Error("snapshot down"));
    waitingNowMock.mockResolvedValue([waitingEvt()]);
    idleNowMock.mockResolvedValue([idleEvt("tab-2")]);
    seedTab("tab-2");
    await refreshCodingWatches();
    expect(getAgentActivity("tab-1")?.kind).toBe("waiting");
    expect(getAgentActivity("tab-2")?.kind).toBe("idle");
    expect(useStore.getState().messages.some((m) => m.interactionNotice?.status === "pending")).toBe(true);
    expect(overviewMock).not.toHaveBeenCalled();
  });

  it("较新快照已应用后，旧 refresh 不删除新卡片，开启汇报只读较新权威事实", async () => {
    let resolveSnapshot!: (entries: Parameters<typeof applyAgentStatusSnapshot>[0]) => void;
    snapshotMock.mockImplementationOnce(() => new Promise((resolve) => { resolveSnapshot = resolve; }));
    const refreshing = refreshCodingWatches();
    const { beginAgentStatusSnapshot } = await import("../runningAgents");
    const newer = beginAgentStatusSnapshot();
    expect(newer.apply([{ tab_id: "tab-1", agent_id: "codex", display_name: "Codex", state: "idle", excerpt: "new", options: [] }])).toBe(true);
    newer.cancel();
    overviewMock.mockImplementationOnce(() => {
      expect(getRunningAgent("tab-1")).toMatchObject({ agentId: "codex", state: "idle", excerpt: "new" });
    });
    resolveSnapshot([]);
    await refreshing;
    expect(getRunningAgent("tab-1")).toMatchObject({ agentId: "codex", state: "idle", excerpt: "new" });
    expect(overviewMock).toHaveBeenCalledTimes(1);
  });

  it("较新快照失败取消后，旧 refresh 可应用有效整体并汇报当前权威事实", async () => {
    let resolveSnapshot!: (entries: Parameters<typeof applyAgentStatusSnapshot>[0]) => void;
    snapshotMock.mockImplementationOnce(() => new Promise((resolve) => { resolveSnapshot = resolve; }));
    const refreshing = refreshCodingWatches();
    const { beginAgentStatusSnapshot } = await import("../runningAgents");
    const newer = beginAgentStatusSnapshot();
    newer.cancel();
    overviewMock.mockImplementationOnce(() => {
      expect(getRunningAgent("tab-1")).toMatchObject({ agentId: "codex", state: "idle" });
    });
    resolveSnapshot([{ tab_id: "tab-1", agent_id: "codex", display_name: "Codex", state: "idle", excerpt: "current", options: [] }]);
    await refreshing;
    expect(overviewMock).toHaveBeenCalledTimes(1);
  });

  it("匹配绑定的 agent 退出时解绑，但不通知模型", () => {
    useStore.getState().setAgentTarget(binding());
    handleCodingInteraction({ kind: "agent_exited", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(useStore.getState().agentTarget).toBeNull();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("pane 相同但 agent 不同的退出事件不误解当前绑定", () => {
    useStore.getState().setAgentTarget(binding("claude-code"));
    handleCodingInteraction({ kind: "agent_exited", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(useStore.getState().agentTarget?.agentId).toBe("claude-code");
  });

  it("退出后 60 秒内同 agent 复现恢复原绑定", () => {
    useStore.getState().setAgentTarget(binding());
    handleCodingInteraction({ kind: "agent_exited", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] });
    handleCodingInteraction({ kind: "agent_appeared", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(useStore.getState().agentTarget).toMatchObject(binding());
  });

  it("复现 agent 不同则不恢复", () => {
    useStore.getState().setAgentTarget(binding());
    handleCodingInteraction({ kind: "agent_exited", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] });
    handleCodingInteraction({ kind: "agent_appeared", tab_id: "tab-1", agent_id: "claude-code", excerpt: "", options: [] });
    expect(useStore.getState().agentTarget).toBeNull();
  });

  it("用户已手动重绑时复现事件不覆盖新绑定", () => {
    useStore.getState().setAgentTarget(binding());
    handleCodingInteraction({ kind: "agent_exited", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] });
    useStore.getState().setAgentTarget(binding("claude-code"));
    handleCodingInteraction({ kind: "agent_appeared", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(useStore.getState().agentTarget?.agentId).toBe("claude-code");
  });

  it("新会话清理后旧恢复快照不复活", () => {
    useStore.getState().setAgentTarget(binding());
    handleCodingInteraction({ kind: "agent_exited", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] });
    clearCodingModeForNewSession();
    handleCodingInteraction({ kind: "agent_appeared", tab_id: "tab-1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(useStore.getState().agentTarget).toBeNull();
  });
});

describe("syncChannelCodingMode", () => {
  beforeEach(() => {
    channelSetCodingModeMock.mockReset().mockResolvedValue(undefined);
    coordinationCodingModeSetMock.mockReset().mockResolvedValue(undefined);
    showToastMock.mockReset();
    useAuth.setState({ requestSettingsOpen: false });
  });

  it("成功同步两个后端，不改 store 不弹 toast", async () => {
    useStore.getState().setCodingMode(true);
    syncChannelCodingMode(true);
    await flushAsync();
    expect(channelSetCodingModeMock).toHaveBeenCalledWith(true);
    expect(coordinationCodingModeSetMock).toHaveBeenCalledWith(true);
    expect(useStore.getState().codingMode).toBe(true);
    expect(showToastMock).not.toHaveBeenCalled();
  });

  it("失败回滚开关并提示", async () => {
    channelSetCodingModeMock.mockRejectedValueOnce(new Error("boom"));
    useStore.getState().setCodingMode(true);
    syncChannelCodingMode(true);
    await flushAsync();
    expect(useStore.getState().codingMode).toBe(false);
    expect(channelSetCodingModeMock).toHaveBeenLastCalledWith(false);
    expect(coordinationCodingModeSetMock).toHaveBeenLastCalledWith(false);
    expect(showToastMock).toHaveBeenCalledWith("error", expect.stringContaining("boom"));
  });

  it.each(["channel", "coordination"])("%s 关闭同步失败仍保持关闭，绝不向任一后端发送开启", async (backend) => {
    (backend === "channel" ? channelSetCodingModeMock : coordinationCodingModeSetMock).mockRejectedValueOnce(new Error("offline"));
    useStore.getState().setCodingMode(false);
    syncChannelCodingMode(false);
    await flushAsync();
    expect(useStore.getState().codingMode).toBe(false);
    expect(channelSetCodingModeMock).not.toHaveBeenCalledWith(true);
    expect(coordinationCodingModeSetMock).not.toHaveBeenCalledWith(true);
  });

  it("entitlement(未登录)时提示登录(非订阅提示)并打开账户设置", async () => {
    // 2026-11-09:channel_set_coding_mode 只挂登录门,entitlement 只可能是
    // not logged in —— toast 给登录提示,不再给「Coding 需要订阅」。
    channelSetCodingModeMock.mockRejectedValueOnce(
      new Error("entitlement: not logged in"),
    );
    useStore.getState().setCodingMode(true);
    syncChannelCodingMode(true);
    await flushAsync();
    expect(useStore.getState().codingMode).toBe(false);
    expect(useAuth.getState().requestSettingsOpen).toBe(true);
    expect(showToastMock).toHaveBeenCalledWith(
      "warning",
      "请先登录 yunhou 账号再使用 AI 对话",
    );
    const texts = showToastMock.mock.calls.map((c) => String(c[1]));
    expect(texts.some((t) => t.includes("订阅"))).toBe(false);
  });

  it("失败回滚不覆盖用户之后的开关操作", async () => {
    let rejectSync!: (e: Error) => void;
    channelSetCodingModeMock.mockImplementationOnce(() => new Promise<void>((_resolve, reject) => { rejectSync = reject; }));
    useStore.getState().setCodingMode(true);
    syncChannelCodingMode(true);
    useStore.getState().setCodingMode(false);
    rejectSync(new Error("boom"));
    await flushAsync();
    expect(useStore.getState().codingMode).toBe(false);
  });
});
