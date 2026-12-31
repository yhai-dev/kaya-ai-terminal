import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { invokeMock, listenMock } from "../../test/setup";
import { useStore } from "../../lib/store";
import { AgentNativeObservationRow } from "../AgentNativeObservationRow";
import type { AgentStateProjection, ObservationInstance } from "../../lib/agentObservation";
import { nativeObservationVersion } from "../../lib/nativeObservationStore";

const unknownFact = () => ({
  state: "unknown" as const, value: null, source: null, confidence: null,
  observed_at_ms: null, stale_after_ms: null, generation: null, health: "unknown" as const,
});

function projection(overrides: Partial<AgentStateProjection> = {}): AgentStateProjection {
  return {
    identity: { agent_id: "codex", pane_id: "pane-1", generation: "1:1" },
    activity: {
      effective_value: "unknown", native_activity: null, screen_activity: "unknown",
      source: null, confidence: null, observed_at_ms: null, health: "unknown", conflict: false,
    },
    turn: "unknown",
    pending: {
      permission: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      input: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      conflict: false,
    },
    background: { known_count: 0, completeness: "unknown", health: "unknown", observed_at_ms: null },
    runtime: { model: unknownFact(), thinking: unknownFact(), permission: unknownFact(), context: unknownFact() },
    channel_health: { screen: "unknown", native_hook: "unknown" },
    ...overrides,
  };
}

const screenOnly = (value: AgentStateProjection): ObservationInstance => ({
  tab_id: "pane-1", agent_id: "codex", generation: "1:1",
  state_projection_schema: 1, state_projection: value,
  compatibility: "stable", compatibility_epoch: "0",
});

const nativeOnly = (activity: "running" | "waiting_permission", extra: Record<string, unknown> = {}): ObservationInstance => ({
  tab_id: "pane-1", agent_id: "codex", generation: "1:1",
  native_observation: {
    schema_version: 1, activity, last_turn_observation: "unknown", observation_health: "observed",
    observed_at_ms: null, pending_requests: [], background_tasks: [], background_completeness: "unknown",
    tool_failure_count: 0, source: "native_hook", confidence: "observed",
    ...extra,
  },
});

const baseNative: ObservationInstance = nativeOnly("running");

const mockLegacySnapshot = (rows: unknown) => invokeMock.mockImplementation(async (command) =>
  command === "agents_observation_snapshot" ? rows : undefined);
const legacyReads = () => invokeMock.mock.calls.filter(([command]) => command === "agents_observation_snapshot");
beforeEach(() => mockLegacySnapshot([baseNative]));
afterEach(() => {
  listenMock.mockImplementation(async () => () => {});
  useStore.setState({
    codingMode: false,

    activeModelId: "",
    modelProfiles: [],
    terminal: { ...useStore.getState().terminal, tabs: [], activeTabId: "" },
  });
});

it("等待权限 · 屏幕确认：单一主状态，不与其它状态并列", async () => {
  mockLegacySnapshot([screenOnly(projection({
    activity: {
      effective_value: "waiting_permission", native_activity: "waiting_permission", screen_activity: "waiting",
      source: "native_hook", confidence: "observed", observed_at_ms: 1, health: "fresh", conflict: false,
    },
    pending: {
      permission: { count: 1, state: "confirmed_pending", health: "fresh", observed_at_ms: 1 },
      input: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      conflict: false,
    },
    channel_health: { screen: "fresh", native_hook: "fresh" },
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("等待权限 · 屏幕确认")).toBeTruthy();
  expect(screen.getAllByTestId("agent-main-state-pane-1")).toHaveLength(1);
  expect(screen.queryByText("运行中 · Agent 报告")).toBeNull();
  expect(screen.queryByText("状态冲突")).toBeNull();
});

it("权限请求 · Agent 报告，待确认（无屏幕确认）", async () => {
  mockLegacySnapshot([screenOnly(projection({
    activity: {
      effective_value: "waiting_permission", native_activity: "waiting_permission", screen_activity: "unknown",
      source: "native_hook", confidence: "observed", observed_at_ms: 1, health: "stale", conflict: false,
    },
    pending: {
      permission: { count: 1, state: "reported_pending", health: "stale", observed_at_ms: 1 },
      input: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      conflict: false,
    },
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("权限请求 · Agent 报告，待确认")).toBeTruthy();
  expect(screen.queryByText("等待权限 · 屏幕确认")).toBeNull();
});

it("WaitingInput 不冒充通用输入：权限槽未解决时按权限请求展示", async () => {
  mockLegacySnapshot([screenOnly(projection({
    activity: {
      effective_value: "waiting_input", native_activity: null, screen_activity: "waiting",
      source: "screen", confidence: "inferred", observed_at_ms: 1, health: "fresh", conflict: false,
    },
    pending: {
      permission: { count: 1, state: "reported_pending", health: "fresh", observed_at_ms: 1 },
      input: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      conflict: false,
    },
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("权限请求 · Agent 报告，待确认")).toBeTruthy();
  expect(screen.queryByText("等待输入 · Agent 报告或屏幕确认")).toBeNull();
});

it("运行中 · Agent 报告", async () => {
  mockLegacySnapshot([screenOnly(projection({
    activity: {
      effective_value: "running", native_activity: "running", screen_activity: "active",
      source: "native_hook", confidence: "observed", observed_at_ms: 1, health: "fresh", conflict: false,
    },
    turn: "running",
    channel_health: { screen: "fresh", native_hook: "fresh" },
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("运行中 · Agent 报告")).toBeTruthy();
  expect(screen.queryByText("画面活跃 · 终端推断")).toBeNull();
});

it("画面活跃 · 终端推断（screen-only 实例也渲染状态行）", async () => {
  mockLegacySnapshot([{
    tab_id: "pane-1", agent_id: "codex", generation: "",
    state_projection_schema: 1,
    state_projection: projection({
      identity: { agent_id: "codex", pane_id: "pane-1" },
      activity: {
        effective_value: "active", native_activity: null, screen_activity: "active",
        source: "screen", confidence: "inferred", observed_at_ms: 1, health: "fresh", conflict: false,
      },
      channel_health: { screen: "fresh", native_hook: "unknown" },
    }),
  }]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="" />);
  expect(await screen.findByText("画面活跃 · 终端推断")).toBeTruthy();
  expect(screen.queryByText("已收到原生事件")).toBeNull();
});

it("空闲候选 · Agent 报告或终端推断", async () => {
  mockLegacySnapshot([screenOnly(projection({
    activity: {
      effective_value: "idle_candidate", native_activity: "idle", screen_activity: "idle_candidate",
      source: "native_hook", confidence: "observed", observed_at_ms: 1, health: "fresh", conflict: false,
    },
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("空闲候选 · Agent 报告或终端推断")).toBeTruthy();
});

it("冲突优先于收尾：终局与活动并存时显示状态冲突", async () => {
  mockLegacySnapshot([screenOnly(projection({
    activity: {
      effective_value: "unknown", native_activity: null, screen_activity: "unknown",
      source: null, confidence: null, observed_at_ms: null, health: "degraded", conflict: true,
    },
    turn: "ended_reported",
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  // 终局与活动并存首先是冲突；无活动矛盾时收尾才是主状态。
  expect(await screen.findByText("状态冲突")).toBeTruthy();
});

it("已收尾 · Agent 报告（干净终局，无冲突）", async () => {
  mockLegacySnapshot([screenOnly(projection({
    activity: {
      effective_value: "unknown", native_activity: null, screen_activity: "unknown",
      source: null, confidence: null, observed_at_ms: null, health: "unknown", conflict: false,
    },
    turn: "ended_reported",
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("已收尾 · Agent 报告")).toBeTruthy();
});

it("状态冲突：activity.conflict 优先于其它主状态", async () => {
  mockLegacySnapshot([screenOnly(projection({
    activity: {
      effective_value: "running", native_activity: "running", screen_activity: "idle_candidate",
      source: "native_hook", confidence: "observed", observed_at_ms: 1, health: "degraded", conflict: true,
    },
    turn: "running",
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("状态冲突")).toBeTruthy();
  expect(screen.queryByText("运行中 · Agent 报告")).toBeNull();
  expect(screen.getAllByTestId("agent-main-state-pane-1")).toHaveLength(1);
});

it("pending.conflict 同样映射为状态冲突", async () => {
  mockLegacySnapshot([screenOnly(projection({
    pending: {
      permission: { count: 0, state: "unknown", health: "degraded", observed_at_ms: 1 },
      input: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      conflict: true,
    },
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("状态冲突")).toBeTruthy();
});

it("部分能力降级：能力证据降级映射为主状态", async () => {
  mockLegacySnapshot([{
    ...screenOnly(projection()),
    compatibility: "stable",
    state_projection: {
      ...projection(),
      compatibility: {
        state: "stable", compatibility_epoch: "0",
        capabilities: { turn_end: { state: "degraded", last_observed_at_ms: null } },
      },
    },
  }]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("部分能力降级")).toBeTruthy();
  // 主状态行即降级结论，不再重复第二行“部分能力降级”。
  expect(screen.getAllByText("部分能力降级")).toHaveLength(1);
});

it("旧 native 回退：无 state_projection 时从旧 wire 推导同一套主状态", async () => {
  mockLegacySnapshot([nativeOnly("running")]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("运行中 · Agent 报告")).toBeTruthy();
  // 回退模式不显示统一投影独有的屏幕证据文案。
  expect(screen.queryByText("屏幕活动 · 活跃")).toBeNull();
});

it("旧 native 回退：未解决权限请求显示为待确认", async () => {
  mockLegacySnapshot([nativeOnly("waiting_permission", {
    pending_requests: [{ kind: "permission", state: "reported_pending" }],
  })]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("权限请求 · Agent 报告，待确认")).toBeTruthy();
  // 旧 wire 没有屏幕确认语义，绝不显示“屏幕确认”。
  expect(screen.queryByText("等待权限 · 屏幕确认")).toBeNull();
});

it("本地卡片缺省 generation：原生绑定实例仍显示融合状态行与恢复按钮", async () => {
  // AgentsSidebar 的本地卡片常缺省 generation；快照条目带真实代号。
  mockLegacySnapshot([{
    tab_id: "pane-1", agent_id: "codex", generation: "7:700",
    native_observation: { schema_version: 1, activity: "running", last_turn_observation: "unknown", observation_health: "observed", observed_at_ms: null, pending_requests: [], background_tasks: [], background_completeness: "unknown", tool_failure_count: 0, source: "native_hook", confidence: "observed" },
    compatibility: "conflict", compatibility_epoch: "2",
    automation_scope: { scope_id: "scope-9", revision: "5", state: "paused", reason: "native_interrupt" },
  }]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" />);
  expect(await screen.findByText("运行中 · Agent 报告")).toBeTruthy();
  expect(screen.getByText("兼容性冲突")).toBeTruthy();
  expect(screen.getByRole("button", { name: "继续自动操作" })).toBeTruthy();
});

it.each(["confirmed_pending", "reported_pending"] as const)("权限主状态只看 pending state（count=0 的 %s 仍成立）", async (slotState) => {
  mockLegacySnapshot([screenOnly(projection({
    activity: {
      effective_value: "unknown", native_activity: null, screen_activity: "unknown",
      source: null, confidence: null, observed_at_ms: null, health: "unknown", conflict: false,
    },
    pending: {
      permission: { count: 0, state: slotState, health: "fresh", observed_at_ms: 1 },
      input: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      conflict: false,
    },
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText(slotState === "confirmed_pending"
    ? "等待权限 · 屏幕确认"
    : "权限请求 · Agent 报告，待确认")).toBeTruthy();
});

it.each(["paused", "needs_reconcile"] as const)("checking 不掩盖既有 %s：恢复入口仍在", async (scopeState) => {
  mockLegacySnapshot([{
    ...baseNative, compatibility: "checking", compatibility_epoch: "1",
    automation_scope: { scope_id: "scope-1", revision: "2", state: scopeState, reason: "native_interrupt" },
  }]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("兼容性检查中")).toBeTruthy();
  expect(screen.getByRole("button", { name: "继续自动操作" })).toBeTruthy();
  expect(screen.getByText(scopeState === "paused"
    ? "根据 Agent 的中断报告，已暂停此实例的自动操作。"
    : "已恢复此前的自动操作限制，请确认是否继续。")).toBeTruthy();
  // checking 只是辅助文本，不产生新的主状态或恢复入口。
  expect(screen.queryByText("等待当前 Agent 事件核验")).toBeNull();
});

it("真实暂停仍保留既有恢复入口，并携原 scope 身份", async () => {
  mockLegacySnapshot([{
    ...baseNative, compatibility: "conflict", compatibility_epoch: "2",
    automation_scope: { scope_id: "scope-1", revision: "2", state: "paused", reason: "native_interrupt" },
  }]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("兼容性冲突")).toBeTruthy();
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "继续自动操作" }));
  });
  expect(invokeMock).toHaveBeenCalledWith("agent_automatic_continuation_resume", {
    scopeId: "scope-1", expectedRevision: "2", tabId: "pane-1", expectedGeneration: "1:1",
  });
});

it("旧 DTO 缺字段时保持未知，不宣称正常", async () => {
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("兼容性未知")).toBeTruthy();
  expect(screen.queryByText("兼容性正常")).toBeNull();
});

it("单个能力降级在行内可见（回退 wire）", async () => {
  mockLegacySnapshot([{
    ...baseNative, compatibility: "stable",
    native_observation: {
      ...baseNative.native_observation,
      capability_evidence: { turn_end: { state: "degraded", last_observed_at_ms: null } },
    },
  }]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("部分能力降级")).toBeTruthy();
});

it("隐藏窗口不每 2 秒重新 notify（订阅者不重渲染）", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  try {
    mockLegacySnapshot([screenOnly(projection({
      activity: {
        effective_value: "idle_candidate", native_activity: null, screen_activity: "idle_candidate",
        source: "screen", confidence: "inferred", observed_at_ms: 1, health: "fresh", conflict: false,
      },
    }))]);
    render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
    await act(async () => { await vi.advanceTimersByTimeAsync(0); });
    expect(screen.getByText("空闲候选 · Agent 报告或终端推断")).toBeTruthy();
    expect(legacyReads()).toHaveLength(1);
    const versionAfterLoad = nativeObservationVersion();
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    await act(async () => { await vi.advanceTimersByTimeAsync(6_000); });
    // 隐藏期间不取数也不 notify；恢复可见后继续轮询。
    expect(legacyReads()).toHaveLength(1);
    expect(nativeObservationVersion()).toBe(versionAfterLoad);
    visibility.mockRestore();
    await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
    expect(legacyReads()).toHaveLength(2);
  } finally {
    vi.useRealTimers();
  }
});

it("既无投影也无旧 native 的实例不渲染状态行", async () => {
  mockLegacySnapshot([{ tab_id: "pane-1", agent_id: "codex", generation: "1:1" }]);
  const { container } = render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("agents_observation_snapshot", undefined));
  expect(container.firstChild).toBeNull();
});
it("纯输入等待（无权限）显示独立 waiting_input 主状态", async () => {
  mockLegacySnapshot([screenOnly(projection({
    activity: {
      effective_value: "waiting_input", native_activity: null, screen_activity: "waiting",
      source: "screen", confidence: "inferred", observed_at_ms: 1, health: "fresh", conflict: false,
    },
    pending: {
      permission: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      input: { count: 1, state: "confirmed_pending", health: "fresh", observed_at_ms: 1 },
      conflict: false,
    },
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("等待输入 · Agent 报告或屏幕确认")).toBeTruthy();
  expect(screen.queryByText("权限请求 · Agent 报告，待确认")).toBeNull();
});

it("收尾候选不是已收尾：独立 copy，不冒充完成", async () => {
  mockLegacySnapshot([screenOnly(projection({
    turn: "stop_candidate",
    activity: {
      effective_value: "unknown", native_activity: null, screen_activity: "unknown",
      source: null, confidence: null, observed_at_ms: null, health: "unknown", conflict: false,
    },
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("收尾信号 · Agent 报告")).toBeTruthy();
  expect(screen.queryByText("已收尾 · Agent 报告")).toBeNull();
  // 主状态已表达收尾信号，不再重复一条 outcome 详情。
  expect(screen.queryByTestId("agent-outcome-pane-1")).toBeNull();
});

it("收尾候选与空闲候选并存时仍保留收尾信号详情", async () => {
  mockLegacySnapshot([screenOnly(projection({
    turn: "stop_candidate",
    activity: {
      effective_value: "idle_candidate", native_activity: "idle", screen_activity: "idle_candidate",
      source: "native_hook", confidence: "observed", observed_at_ms: 1, health: "fresh", conflict: false,
    },
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("空闲候选 · Agent 报告或终端推断")).toBeTruthy();
  expect(screen.getByTestId("agent-outcome-pane-1").textContent).toBe("已观察到收尾信号");
  expect(screen.queryByText("已收尾 · Agent 报告")).toBeNull();
});

it.each([
  ["interrupted_reported", "Agent 报告回合中断"],
  ["failed_reported", "Agent 报告回合失败"],
] as const)("投影模式下 %s 仍可见（只作详情，不新增主状态）", async (turn, copy) => {
  mockLegacySnapshot([screenOnly(projection({
    turn,
    activity: {
      effective_value: "idle_candidate", native_activity: "idle", screen_activity: "idle_candidate",
      source: "native_hook", confidence: "observed", observed_at_ms: 1, health: "fresh", conflict: false,
    },
  }))]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("空闲候选 · Agent 报告或终端推断")).toBeTruthy();
  expect(screen.getByTestId("agent-outcome-pane-1").textContent).toBe(copy);
  expect(screen.getAllByTestId("agent-main-state-pane-1")).toHaveLength(1);
});

it("旧 wire 的已过期权限请求不再显示成活请求", async () => {
  mockLegacySnapshot([nativeOnly("waiting_permission", {
    observation_health: "stale",
    pending_requests: [{ kind: "permission", state: "reported_pending" }],
  })]);
  render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" generation="1:1" />);
  expect(await screen.findByText("状态未知")).toBeTruthy();
  expect(screen.queryByText("权限请求 · Agent 报告，待确认")).toBeNull();
});

it("同 pane 本机实例换代时重置 AgentSupervision 表单草稿及本地操作失败告警", async () => {
  let feedHandler: ((e: { payload: unknown }) => void) | undefined;
  listenMock.mockImplementation(async (event, handler) => {
    if (event === "agents:observation-feed") feedHandler = handler;
    return () => {};
  });
  let currentGeneration = "42:1";
  let currentRevision = "1";
  invokeMock.mockImplementation(async (command) => {
    if (command === "agents_observation_feed_snapshot") {
      return {
        epoch: "e1",
        revision: currentRevision,
        gap: false,
        value: {
          initialized: true,
          instances: [{
            pane_id: "pane-1",
            agent_id: "codex",
            generation: currentGeneration,
            session_id: "pty-1",
            automation_scope: { scope_id: "scope-1", revision: "1", state: "paused", reason: "native_interrupt" },
            projection: projection({ identity: { agent_id: "codex", pane_id: "pane-1", generation: currentGeneration } }),
          }],
        },
      };
    }
    if (command === "agent_automatic_continuation_resume") {
      throw new Error("resume_failed");
    }
    return undefined;
  });
  useStore.setState({
    codingMode: true,


    activeModelId: "p_agent:fixture",
    modelProfiles: [{
      id: "p_agent:fixture", kind: "byok", name: "Fixture model", baseUrl: "https://fixture.invalid",
      model: "fixture", reasoningModel: "", thinking: false, maxContextMessages: 8,
    }],
    terminal: {
      ...useStore.getState().terminal,
      tabs: [{
        id: "tab-1",
        layout: { kind: "leaf", paneId: "pane-1" },
        activePaneId: "pane-1",
        createdAt: 1,
        panes: {
          "pane-1": { id: "pane-1", sessionId: "pty-1", title: "pane-1", cwd: "/work", hasForeground: true, status: "alive", createdAt: 1 },
        },
      }],
      activeTabId: "tab-1",
    },
  });

  const { unmount } = render(<AgentNativeObservationRow paneId="pane-1" agentId="codex" />);
  await screen.findByRole("button", { name: "跟进此实例" });

  // 触发一次恢复失败告警，并展开跟进表单填写草稿
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "继续自动操作" }));
  });
  expect(await screen.findByRole("alert")).toBeTruthy();

  fireEvent.click(screen.getByRole("button", { name: "跟进此实例" }));
  fireEvent.change(screen.getByLabelText("任务摘要（可选）"), { target: { value: "排查旧实例" } });
  fireEvent.change(screen.getByLabelText("总 token 上限"), { target: { value: "250000" } });

  // 模拟同一 pane 内 CLI 重启换代（42:1 -> 42:2）
  currentGeneration = "42:2";
  currentRevision = "2";
  await act(async () => {
    feedHandler?.({ payload: { epoch: "e1", revision: "2", gap: false } });
  });

  await waitFor(() => expect(screen.queryByRole("alert")).toBeNull());
  expect(screen.queryByLabelText("任务摘要（可选）")).toBeNull();

  // 重新展开表单时草稿已清空，不会误携带上一代际的输入
  fireEvent.click(screen.getByRole("button", { name: "跟进此实例" }));
  expect(screen.getByLabelText("任务摘要（可选）")).toHaveValue("");
  expect(screen.getByLabelText("总 token 上限")).toHaveValue(null);
  unmount();
});
