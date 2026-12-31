import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { invokeMock } from "../../test/setup";
import { AgentObservationPanel } from "../AgentObservationPanel";
import type { AgentStateProjection, ObservationStatus } from "../../lib/agentObservation";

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

const state: ObservationStatus = {
  installation: { target_id: "target-1", agent_id: "codex", agent_version: "0.166.0", config_location: "/test/.codex/hooks.json", revision: "3", state: "installed", support: "experimental", compatibility: "experimental", known_good_versions: ["0.166.0"], can_enable: true, reason_code: null, helper_path: "/test/helper", capabilities: ["start", "interruption"] },
  instances: [], unbound_events: 0, compatibility_rejected_events: 0, capability_rejected_events: 0, channel_available: true,
};
beforeEach(() => invokeMock.mockImplementation(async (command) => command === "agents_observation_get" || command === "agents_observation_check" ? state : undefined));
afterEach(() => vi.useRealTimers());

it("新版本可启用：不再按精确版本隐藏操作或显示未验证文案", async () => {
  invokeMock.mockResolvedValue({ ...state, installation: {
    ...state.installation, agent_version: "99.0.0", state: "installed",
    support: "experimental", compatibility: "experimental", can_enable: true,
  } });
  render(<AgentObservationPanel agentId="codex" />);
  expect(await screen.findByTestId("agent-observation-repair-codex")).toBeEnabled();
  expect(screen.queryByText(/尚未验证.*仍可使用终端/)).toBeNull();
});

it("隐藏窗口不自动探测，状态未知时仍可显式检测", async () => {
  const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
  try {
    render(<AgentObservationPanel agentId="codex" />);
    expect(invokeMock).not.toHaveBeenCalledWith("agents_observation_check", expect.anything());
    fireEvent.click(screen.getByRole("button", { name: "检测" }));
    await screen.findByText("已安装");
    expect(invokeMock).toHaveBeenCalledTimes(1);
  } finally { visibility.mockRestore(); }
});

it("安装成功但没有真实回调时显示等待，不宣称已接入", async () => {
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  expect(screen.getByText("等待首次原生事件；如未生效，请检查 Agent 的 Hook 设置并重开会话。")).toBeTruthy();
  expect(invokeMock).not.toHaveBeenCalledWith("agents_observation_enable", expect.anything());
});

it("只有 Stable 实例才算已连接，旧 DTO 缺字段保持 unknown", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    tab_id: "pane-1", agent_id: "codex", generation: "1:1",
    native_observation: { schema_version: 1, activity: "idle", last_turn_observation: "unknown", observation_health: "observed", observed_at_ms: null, pending_requests: [], background_tasks: [], background_completeness: "snapshot", tool_failure_count: 0, source: "native_hook", confidence: "observed" },
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  expect(await screen.findByText(/运行兼容性未知/)).toBeTruthy();
  expect(screen.queryByText("已连接：收到当前实例的原生事件。")).toBeNull();
  expect(screen.getByText("等待首次原生事件；如未生效，请检查 Agent 的 Hook 设置并重开会话。")).toBeTruthy();
});

const instanceBase = {
  tab_id: "pane-1", agent_id: "codex", generation: "1:1",
  native_observation: { schema_version: 1, activity: "unknown" as const, last_turn_observation: "unknown" as const, observation_health: "awaiting_event" as const, observed_at_ms: null, pending_requests: [], background_tasks: [], background_completeness: "unknown" as const, tool_failure_count: 0, source: "native_hook", confidence: "observed" },
};

it.each(["paused", "needs_reconcile"] as const)("checking 不掩盖既有 %s：恢复入口仍在", async (scopeState) => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    ...instanceBase, compatibility: "checking", compatibility_epoch: "1",
    automation_scope: { scope_id: "scope-1", revision: "2", state: scopeState, reason: "native_interrupt" },
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  expect(await screen.findByText(/运行兼容性检查中/)).toBeTruthy();
  expect(screen.getByRole("button", { name: "继续自动操作" })).toBeTruthy();
  expect(screen.getByText(scopeState === "paused"
    ? "根据 Agent 的中断报告，已暂停此实例的自动操作。"
    : "已恢复此前的自动操作限制，请确认是否继续。")).toBeTruthy();
});

it("安装替换后显示需要 repair 的可见原因，不自动重绑", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    ...instanceBase, compatibility: "checking", compatibility_epoch: "2",
    compatibility_reason: "observation_installation_replaced",
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  expect((await screen.findByTestId("agent-compatibility-reason-pane-1")).textContent).toContain("修复或更新");
  expect(screen.getByTestId("agent-observation-repair-codex")).toBeEnabled();
});

it("已解决的请求不计为当前等待", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    ...instanceBase,
    native_observation: {
      ...instanceBase.native_observation,
      pending_requests: [{ kind: "permission", state: "resolved" }],
    },
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  expect(screen.queryByText(/结果待确认/)).toBeNull();
});

it("安装层按 descriptor 导出区分不支持与未验证能力，不硬编码单一能力", async () => {
  invokeMock.mockResolvedValue({
    ...state,
    installation: {
      ...state.installation,
      capabilities: ["start", "tools", "permission_request", "interruption", "stop_candidate", "background"],
      unsupported_capabilities: ["permission_resolution", "input_request", "turn_failure", "turn_end", "heartbeat"],
    },
  });
  render(<AgentObservationPanel agentId="codex" />);
  const rows = await screen.findByTestId("agent-observation-install-capabilities-codex");
  expect(rows.textContent).toContain("执行活动 · 未验证");
  expect(rows.textContent).toContain("工具执行 · 未验证");
  expect(rows.textContent).toContain("权限处理结果 · 不支持");
  expect(rows.textContent).toContain("输入请求 · 不支持");
  expect(rows.textContent).toContain("回合失败 · 不支持");
  expect(rows.textContent).toContain("回合结束 · 不支持");
  expect(rows.textContent).toContain("活动心跳 · 不支持");
  expect(rows.textContent).not.toContain("未知");
});

it.each([
  { compatibility: "version_unknown" as const, historical_target: false },
  { compatibility: "experimental" as const, historical_target: true },
])("冷缓存 ($compatibility / historical=$historical_target) 下安装层能力保持未知，不标成不支持", async ({ compatibility, historical_target }) => {
  invokeMock.mockResolvedValue({
    ...state,
    installation: {
      ...state.installation,
      compatibility,
      historical_target,
      can_enable: false,
      capabilities: [],
      unsupported_capabilities: [],
    },
  });
  render(<AgentObservationPanel agentId="codex" />);
  const rows = await screen.findByTestId("agent-observation-install-capabilities-codex");
  expect(rows.textContent).toContain("回合结束 · 未知");
  expect(rows.textContent).toContain("回合失败 · 未知");
  expect(rows.textContent).toContain("执行活动 · 未知");
  expect(rows.textContent).toContain("工具执行 · 未知");
  expect(rows.textContent).not.toContain("不支持");
  expect(rows.textContent).not.toContain("未验证");
});

it("屏幕实例缺少 native_observation 时不显示原生事实，也不崩溃", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    tab_id: "pane-1", agent_id: "codex", generation: "",
    state_projection_schema: 1, state_projection: {} as never,
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  expect(await screen.findByText("已安装")).toBeTruthy();
  expect(screen.queryByText("已收到原生事件")).toBeNull();
  expect(screen.queryByText("部分能力降级")).toBeNull();
});

it("checking 中 resume 后横幅消失但仍显示检查中且未连接", async () => {
  const checking: ObservationStatus = { ...state, instances: [{
    ...instanceBase, compatibility: "checking", compatibility_epoch: "1",
    automation_scope: { scope_id: "scope-1", revision: "2", state: "needs_reconcile", reason: "native_interrupt" },
  }] };
  const resumed: ObservationStatus = { ...state, instances: [{
    ...instanceBase, compatibility: "checking", compatibility_epoch: "1",
    automation_scope: { scope_id: "scope-1", revision: "3", state: "open", reason: "native_interrupt" },
  }] };
  let reads = 0;
  invokeMock.mockImplementation((command) => {
    if (command === "agents_observation_get" || command === "agents_observation_check") {
      reads++;
      return Promise.resolve(reads === 1 ? checking : resumed);
    }
    return Promise.resolve(undefined);
  });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText(/运行兼容性检查中/);
  fireEvent.click(screen.getByRole("button", { name: "继续自动操作" }));
  await waitFor(() => expect(screen.queryByText("已恢复此前的自动操作限制，请确认是否继续。")).toBeNull());
  expect(invokeMock).toHaveBeenCalledWith("agent_automatic_continuation_resume", {
    scopeId: "scope-1", expectedRevision: "2", tabId: "pane-1", expectedGeneration: "1:1",
  });
  expect(screen.getByText(/运行兼容性检查中/)).toBeTruthy();
  expect(screen.queryByText("已连接：收到当前实例的原生事件。")).toBeNull();
});

it("checking 收到新鲜事件转 stable 后才显示已连接", async () => {
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
  const checking: ObservationStatus = { ...state, instances: [{ ...instanceBase, compatibility: "checking", compatibility_epoch: "1" }] };
  const stable: ObservationStatus = { ...state, instances: [{ ...instanceBase, compatibility: "stable", compatibility_epoch: "2" }] };
  let reads = 0;
  invokeMock.mockImplementation((command) => {
    if (command === "agents_observation_get" || command === "agents_observation_check") {
      reads++;
      return Promise.resolve(reads === 1 ? checking : stable);
    }
    return Promise.resolve(undefined);
  });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText(/运行兼容性检查中/);
  expect(screen.queryByText("已连接：收到当前实例的原生事件。")).toBeNull();
  await act(async () => { await vi.advanceTimersByTimeAsync(2000); });
  expect(await screen.findByText("已连接：收到当前实例的原生事件。")).toBeTruthy();
  expect(screen.getByText(/运行兼容性正常/)).toBeTruthy();
});

it("没有实例时详情仍展示安装版本、当前版本未知和能力矩阵", async () => {
  invokeMock.mockResolvedValue({ ...state, installed_version: "0.166.0", current_version: null, instances: [] });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  expect(screen.getByText("安装时版本：0.166.0")).toBeTruthy();
  expect(screen.getByText("当前 CLI 版本：未知")).toBeTruthy();
  expect(screen.getByText("执行活动 · 未验证")).toBeTruthy();
  expect(screen.getByText("中断报告 · 未验证")).toBeTruthy();
  expect(screen.getByText("回合结束 · 未知")).toBeTruthy();
  expect(screen.getByText("工具执行 · 未知")).toBeTruthy();
});

it("其它能力缺失仍不写不支持，真实 unsupported 与实例级证据原样保留", async () => {
  invokeMock.mockResolvedValue({
    ...state,
    installation: {
      ...state.installation,
      unsupported_capabilities: ["turn_end", "heartbeat"],
    },
    instances: [{
      ...instanceBase, compatibility: "stable", compatibility_epoch: "0",
      native_observation: { ...instanceBase.native_observation, capability_evidence: {
        start: { state: "observed", last_observed_at_ms: 1 },
        turn_end: { state: "unsupported", last_observed_at_ms: null },
        heartbeat: { state: "degraded", last_observed_at_ms: null, reason_code: "invalid_payload" },
      } },
    }],
  });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText(/运行兼容性正常/);
  expect(screen.getByText("执行活动 · 已观察")).toBeTruthy();
  expect(screen.getByText("中断报告 · 未验证")).toBeTruthy();
  expect(screen.getByText("回合结束 · 不支持")).toBeTruthy();
  expect(screen.getByText("活动心跳 · 降级")).toBeTruthy();
  expect(screen.getByText("工具执行 · 未知")).toBeTruthy();
  expect(screen.queryByText("工具执行 · 不支持")).toBeNull();
});

it("非实验 / 历史目标不假装等待首次事件或正在识别", async () => {
  invokeMock.mockResolvedValue({ ...state, installation: {
    ...state.installation, state: "unsupported", support: "unsupported",
    compatibility: "platform_unsupported", can_enable: false, capabilities: [],
  } });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("当前平台不支持");
  expect(screen.queryByText("等待首次原生事件；如未生效，请检查 Agent 的 Hook 设置并重开会话。")).toBeNull();
  expect(screen.queryByText("当前使用终端识别")).toBeNull();
});

it("connected 需要安装状态已安装，实例 stable 但未启用不算已连接", async () => {
  invokeMock.mockResolvedValue({ ...state, installation: { ...state.installation, state: "not_enabled" }, instances: [{
    ...instanceBase, compatibility: "stable", compatibility_epoch: "0",
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("未启用");
  expect(screen.getByText(/运行兼容性正常/)).toBeTruthy();
  expect(screen.queryByText("已连接：收到当前实例的原生事件。")).toBeNull();
  expect(screen.getByText("当前使用终端识别")).toBeTruthy();
});

it("真实 conflict 保留既有恢复入口", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    tab_id: "pane-1", agent_id: "codex", generation: "1:1", compatibility: "conflict", compatibility_epoch: "2",
    native_observation: { schema_version: 1, activity: "unknown", last_turn_observation: "unknown", observation_health: "degraded", observed_at_ms: null, pending_requests: [], background_tasks: [], background_completeness: "unknown", tool_failure_count: 0, source: "native_hook", confidence: "observed" },
    automation_scope: { scope_id: "scope-1", revision: "2", state: "needs_reconcile", reason: "observation_unknown" },
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  expect(await screen.findByText(/运行兼容性冲突/)).toBeTruthy();
  expect(screen.getByText("已恢复此前的自动操作限制，请确认是否继续。")).toBeTruthy();
  expect(screen.getByRole("button", { name: "继续自动操作" })).toBeTruthy();
});

it("详情展示安装层与当前版本、能力矩阵（含独立 turn_end）、后台部分边界和拒绝计数", async () => {
  invokeMock.mockResolvedValue({
    ...state,
    installed_version: "0.166.0", current_version: "99.0.0",
    compatibility_rejected_events: 2, capability_rejected_events: 3, unbound_events: 1,
    instances: [{
      tab_id: "pane-1", agent_id: "codex", generation: "1:1", compatibility: "stable", compatibility_epoch: "0",
      installed_version: "0.166.0", current_version: "99.0.0",
      native_observation: {
        schema_version: 1, activity: "running", last_turn_observation: "unknown", observation_health: "observed", observed_at_ms: null,
        pending_requests: [], background_tasks: [], background_completeness: "partial", tool_failure_count: 0, source: "native_hook", confidence: "observed",
        capability_evidence: {
          start: { state: "observed", last_observed_at_ms: 1 },
          turn_failure: { state: "degraded", last_observed_at_ms: null, reason_code: "invalid_payload" },
          turn_end: { state: "unsupported", last_observed_at_ms: null },
        },
      },
    }],
  } as unknown as ObservationStatus);
  render(<AgentObservationPanel agentId="codex" />);
  expect(await screen.findByText("当前 CLI 版本：99.0.0")).toBeTruthy();
  expect(screen.getByText("安装时版本：0.166.0")).toBeTruthy();
  expect(screen.getByText("历史已验证版本（仅诊断，不参与启用）：0.166.0")).toBeTruthy();
  expect(screen.getByText("执行活动 · 已观察")).toBeTruthy();
  expect(screen.getByText("回合失败 · 降级")).toBeTruthy();
  expect(screen.getByText("回合结束 · 不支持")).toBeTruthy();
  expect(screen.getByText("后台活动仅为部分快照，不能视为完整")).toBeTruthy();
  expect(screen.getByText("已拒绝事件：兼容性 2，能力字段 3（与未关联事件分开计数）")).toBeTruthy();
  expect(screen.getByText("收到 1 个未能关联的事件")).toBeTruthy();
  expect(screen.getByText("已连接：收到当前实例的原生事件。")).toBeTruthy();
});

it("操作失败时使用已有 reason 文案而不是泛化失败", async () => {
  invokeMock.mockImplementation((command) => {
    if (command === "agents_observation_get" || command === "agents_observation_check") return Promise.resolve(state);
    if (command === "agents_observation_repair") return Promise.reject("observation_config_validator_unavailable");
    return Promise.resolve(undefined);
  });
  render(<AgentObservationPanel agentId="codex" />);
  fireEvent.click(await screen.findByTestId("agent-observation-repair-codex"));
  expect(await screen.findByRole("alert")).toHaveTextContent("未检测到可用于官方配置校验的 CLI 入口");
});

it("卸载使用后端 target 与 revision，不传配置路径", async () => {
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  fireEvent.click(screen.getByRole("button", { name: "卸载状态感知" }));
  await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("agents_observation_disable", { agentId: "codex", targetId: "target-1", expectedRevision: "3" }));
});
it("切换 Agent 后忽略旧读取结果", async () => {
  let resolve!: (v: unknown) => void;
  invokeMock.mockImplementation((command, args) => {
    if (command === "agents_observation_check" && (args as {agentId:string}).agentId === "codex") return new Promise((r) => {resolve=r;});
    return Promise.resolve({ ...state, installation: { ...state.installation, agent_id: "kimi-code", config_location: "/test/kimi/config.toml" } });
  });
  const view=render(<AgentObservationPanel agentId="codex" />);
  view.rerender(<AgentObservationPanel agentId="kimi-code" />);
  await screen.findByText("/test/kimi/config.toml");
  await act(async () => resolve(state));
  expect(screen.queryByText("/test/.codex/hooks.json")).toBeNull();
});
it.each(["success", "failure"] as const)("后台第二次轮询挂起时可卸载，旧轮询%s不覆盖操作结果", async (outcome) => {
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
  let reads = 0;
  let resolvePoll!: (value: ObservationStatus) => void;
  let rejectPoll!: (reason: Error) => void;
  let finishAction!: (value: ObservationStatus) => void;
  const disabled: ObservationStatus = { ...state, installation: { ...state.installation, state: "not_enabled", revision: "4" } };
  invokeMock.mockImplementation((command) => {
    if (command === "agents_observation_get" || command === "agents_observation_check") {
      reads++;
      if (reads === 2) return new Promise<ObservationStatus>((resolve, reject) => { resolvePoll = resolve; rejectPoll = reject; });
      return Promise.resolve(reads === 1 ? state : { ...disabled, installation: { ...disabled.installation, config_location: "/test/refreshed.json" } });
    }
    if (command === "agents_observation_disable") return new Promise<ObservationStatus>((resolve) => { finishAction = resolve; });
    return Promise.resolve(undefined);
  });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  await act(async () => { await vi.advanceTimersByTimeAsync(2000); });
  expect(reads).toBe(2);
  const button = screen.getByRole("button", { name: "卸载状态感知" });
  expect(button).toBeEnabled();
  fireEvent.click(button);
  expect(invokeMock).toHaveBeenCalledWith("agents_observation_disable", { agentId: "codex", targetId: "target-1", expectedRevision: "3" });
  expect(button).toBeDisabled();
  fireEvent.click(button);
  expect(invokeMock.mock.calls.filter(([command]) => command === "agents_observation_disable")).toHaveLength(1);
  await act(async () => { finishAction(disabled); });
  expect(screen.getByText("未启用")).toBeInTheDocument();
  await act(async () => {
    if (outcome === "success") resolvePoll(state);
    else rejectPoll(new Error("stale_poll_failed"));
  });
  expect(screen.getByText("未启用")).toBeInTheDocument();
  expect(screen.queryByRole("alert")).toBeNull();
  expect(screen.getByRole("button", { name: "检测" })).toBeEnabled();
  await act(async () => { await vi.advanceTimersByTimeAsync(2000); });
  expect(screen.getByText("/test/refreshed.json")).toBeInTheDocument();
});

it("只有 screen-only 实例时仍显示安装层能力矩阵（不因无原生实例而隐藏）", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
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
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  // 安装层事实不依赖实例：无原生实例时详情仍展示安装版本与能力矩阵。
  expect(screen.getByTestId("agent-observation-install-capabilities-codex")).toBeTruthy();
  // 安装矩阵与 screen-only 实例矩阵各自成行，同一文案可出现多次。
  expect(screen.getAllByText("执行活动 · 未验证").length).toBeGreaterThan(0);
  // 实例块只显示一个主状态，不与旧原生行并列。
  expect(screen.getByText("画面活跃 · 终端推断")).toBeTruthy();
  expect(screen.getAllByTestId("agent-main-state-pane-1")).toHaveLength(1);
  expect(screen.queryByText("已收到原生事件")).toBeNull();
});

it("投影实例详情：原生活动、屏幕活动、来源、观察时间与通道健康", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    tab_id: "pane-1", agent_id: "codex", generation: "1:1",
    state_projection_schema: 1, compatibility: "stable", compatibility_epoch: "0",
    state_projection: projection({
      activity: {
        effective_value: "running", native_activity: "running", screen_activity: "active",
        source: "native_hook", confidence: "observed", observed_at_ms: 1_700_000_000_000, health: "fresh", conflict: false,
      },
      turn: "running",
      background: { known_count: 2, completeness: "partial", health: "fresh", observed_at_ms: 1 },
      channel_health: { screen: "fresh", native_hook: "fresh" },
    }),
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  expect(await screen.findByText("运行中 · Agent 报告")).toBeTruthy();
  expect(screen.getByText("原生活动 · 执行中")).toBeTruthy();
  expect(screen.getByText("屏幕活动 · 画面活跃")).toBeTruthy();
  expect(screen.getByText(/来源 · Agent 报告/)).toBeTruthy();
  expect(screen.getByText(/通道健康（屏幕 \/ 原生） · 新鲜 \/ 新鲜/)).toBeTruthy();
  // 后台 partial 明确显示不提供全部完成证明。
  expect(screen.getByText("后台活动仅为部分快照，不能视为完整")).toBeTruthy();
});

it("旧 wire 实例回退到单一主状态，不显示投影专属详情", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    tab_id: "pane-1", agent_id: "codex", generation: "1:1",
    native_observation: { schema_version: 1, activity: "running", last_turn_observation: "unknown", observation_health: "observed", observed_at_ms: null, pending_requests: [], background_tasks: [], background_completeness: "unknown", tool_failure_count: 0, source: "native_hook", confidence: "observed" },
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  expect(screen.getByText("运行中 · Agent 报告")).toBeTruthy();
  expect(screen.getAllByTestId("agent-main-state-pane-1")).toHaveLength(1);
  expect(screen.queryByText(/^屏幕活动/)).toBeNull();
  expect(screen.queryByText(/通道健康/)).toBeNull();
  // 回退保留旧 outcome 与原生健康详情。
  expect(screen.getByText("回合结果未知")).toBeTruthy();
});

it("冲突投影实例在面板同样只显示状态冲突一个主状态", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    tab_id: "pane-1", agent_id: "codex", generation: "1:1",
    state_projection_schema: 1, compatibility: "conflict", compatibility_epoch: "2",
    state_projection: projection({
      activity: {
        effective_value: "running", native_activity: "running", screen_activity: "idle_candidate",
        source: "native_hook", confidence: "observed", observed_at_ms: 1, health: "degraded", conflict: true,
      },
      turn: "running",
      channel_health: { screen: "fresh", native_hook: "fresh" },
    }),
    automation_scope: { scope_id: "scope-1", revision: "2", state: "needs_reconcile", reason: "observation_unknown" },
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  expect(screen.getByText("状态冲突")).toBeTruthy();
  expect(screen.getAllByTestId("agent-main-state-pane-1")).toHaveLength(1);
  expect(screen.queryByText("运行中 · Agent 报告")).toBeNull();
  // 持久 needs_reconcile 恢复入口与 checking 无关地保留。
  expect(screen.getByRole("button", { name: "继续自动操作" })).toBeTruthy();
});

it("能力矩阵使用投影 compatibility 证据：实例级证据缺失时矩阵与主状态一致", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    tab_id: "pane-1", agent_id: "codex", generation: "1:1",
    state_projection_schema: 1, compatibility: "stable", compatibility_epoch: "0",
    state_projection: projection({
      compatibility: {
        state: "stable", compatibility_epoch: "0",
        capabilities: { turn_end: { state: "degraded", last_observed_at_ms: null } },
      },
    }),
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  // 矩阵降级行来自投影 compatibility 证据（实例级 / 旧 native 证据均缺失）。
  expect(screen.getByText("回合结束 · 降级")).toBeTruthy();
  // 主状态降级证据与矩阵同源。
  expect(screen.getByText("部分能力降级")).toBeTruthy();
});

it("pattern health 只展示枚举 / 计数 / 尺寸 / 固定原因，不宣称版本不支持", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    tab_id: "pane-1", agent_id: "codex", generation: "1:1",
    state_projection_schema: 1, compatibility: "stable", compatibility_epoch: "0",
    state_projection: projection({
      channel_health: { screen: "fresh", native_hook: "unknown" },
      pattern_health: [
        { agent_id: "codex", category: "waiting", state: "suspected_drift", last_match_ms: null, consecutive_misses: 30, rows: 40, cols: 120, reason_code: "static_unattributed" },
        { agent_id: "codex", category: "idle", state: "healthy", last_match_ms: 1, consecutive_misses: 0, rows: 40, cols: 120 },
      ],
    }),
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  const list = await screen.findByTestId("agent-pattern-health-pane-1");
  expect(list.textContent).toContain("等待 · 疑似漂移");
  expect(list.textContent).toContain("40×120");
  expect(list.textContent).toContain("静止画面零命中");
  expect(list.textContent).toContain("空闲 · 正常");
  // 失配不得被写成「版本不支持」，并保留「真实 CLI 未验收」的说明。
  expect(list.textContent).not.toContain("不支持");
  expect(screen.getByText(/不代表当前 CLI 版本不受支持/)).toBeTruthy();
});

it("旧后端缺 pattern_health 时不渲染该段，也不崩溃", async () => {
  invokeMock.mockResolvedValue({ ...state, instances: [{
    tab_id: "pane-1", agent_id: "codex", generation: "1:1",
    state_projection_schema: 1, compatibility: "stable", compatibility_epoch: "0",
    state_projection: projection({ channel_health: { screen: "fresh", native_hook: "unknown" } }),
  }] });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  expect(screen.queryByTestId("agent-pattern-health-pane-1")).toBeNull();
  expect(screen.queryByText(/读屏正则健康/)).toBeNull();
});

it("验收属性区分屏幕行和真实原生证据，并展示安装目标状态", async () => {
  invokeMock.mockResolvedValue({ ...state, current_version:"0.172.0", instances:[{
    tab_id:"screen-pane", agent_id:"codex", generation:"1:1", state_projection_schema:1,
    state_projection:projection({activity:{effective_value:"active",native_activity:null,screen_activity:"active",source:"screen",confidence:"inferred",observed_at_ms:1,health:"fresh",conflict:false}}),
  }, {...instanceBase,tab_id:"native-pane",generation:"2:2",compatibility:"stable",native_observation:{...instanceBase.native_observation,observation_health:"observed"}}] });
  render(<AgentObservationPanel agentId="codex" />);
  await screen.findByText("已安装");
  const panel=await screen.findByTestId("agent-observation-codex");
  expect(panel).toHaveAttribute("data-install-state","installed");expect(panel).toHaveAttribute("data-current-version","0.172.0");expect(panel).toHaveAttribute("data-channel-available","true");
  expect(screen.getByTestId("agent-observation-instance-screen-pane")).toHaveAttribute("data-native-health","missing");
  expect(screen.getByTestId("agent-observation-instance-native-pane")).toHaveAttribute("data-native-health","observed");
  expect(screen.getByTestId("agent-observation-instance-native-pane")).toHaveAttribute("data-runtime-compatibility","stable");
});
