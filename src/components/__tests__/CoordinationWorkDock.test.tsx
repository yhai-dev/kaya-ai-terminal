import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import { CoordinationWorkDock } from "../CoordinationWorkDock";
import type { WorkItemView, WorkListView } from "../../lib/coordinationTypes";
import { approveCoordinationPlan } from "../../lib/coordinationPlans";
import type { CoordinationPlan } from "../../lib/coordinationPlanTypes";
import { selectedThreadWorkContext, selectThreadWorkContext } from "../../lib/coordinationThreadContext";
import { useStore } from "../../lib/store";

function item(goal = "运行单测"): WorkItemView {
  return {
    work_item_id: "wi_1", owner_device_id: "device-a", coordinator_epoch: 1,
    project_id: "prj_1", mode: "managed", goal_summary: goal,
    lifecycle: "open", outcome: null, waiting_on: "evidence", attention: null,
    current_acceptance_id: null, revision: 2, created_at: "2026-11-03T00:00:00Z", updated_at: "2026-11-03T00:00:01Z",
    assignment: { assignment_id: "as_1", agent_instance: { device_id: "device-a", pane_id: "pane-1", agent_id: "claude-code", generation: "42:1", native_session_id: null }, mode: "dispatched", attempt: 1, state: "running", recovery_of: null, claim_id: "clm_1", latest_report: { kind: "progress", source: "inferred", observed_at: "2026-11-03T00:00:01Z" }, started_at: "2026-11-03T00:00:00Z", ended_at: null, end_reason: null, revision: 1 },
    claim: { claim_id: "clm_1", execution_device_id: "device-a", execution_epoch: 1, execution_state: "unknown", occupancy: "held", confirmed: true, release_reason: null, revision: 1 },
  };
}
function list(work_revision = 2, goal?: string): WorkListView {
  return { authority: { authority: "coordination", writer_epoch: 1, tombstone: true }, work_revision, items: [item(goal)] };
}

describe("CoordinationWorkDock", () => {
  beforeEach(() => { invokeMock.mockReset(); selectThreadWorkContext(useStore.getState().chatSessionId, null); });
  afterEach(() => { vi.useRealTimers(); vi.restoreAllMocks(); });

  it.each([
    ["pending", "原队列中有未发送的指令。"],
    ["ambiguous", "原指令可能已发送，请核对原 Agent 的执行情况。"],
  ] as const)("设备换代后 %s 只允许逐项确认认领记录，不复用目标或授权", async (delivery, message) => {
    const work: WorkItemView = {
      ...item(), mode: "observed", waiting_on: "person", attention: "review",
      device_review: { delivery, claimed: false },
    };
    const claimed: WorkItemView = {
      ...work, revision: 3, owner_device_id: "device-b", waiting_on: "evidence", attention: null,
      device_review: { delivery, claimed: true },
    };
    let current = work;
    invokeMock.mockImplementation(async (command) => {
      if (command === "coordination_work_items_list") return { ...list(current.revision), items: [current] };
      if (command === "coordination_work_adopt") {
        current = claimed;
        return current;
      }
      if (command === "coordination_work_stop") {
        current = { ...claimed, revision: 4, lifecycle: "ended", outcome: "stopped", device_review: undefined };
        return current;
      }
      throw new Error(`unexpected command ${command}`);
    });
    render(<CoordinationWorkDock />);
    expect(await screen.findByText("设备身份已变更 · 待核对")).toBeInTheDocument();
    fireEvent.click(screen.getAllByText("运行单测")[0]!);
    expect(screen.getByText(message)).toBeInTheDocument();
    expect(screen.queryByText("明确目标和授权")).toBeNull();
    const confirm = screen.getByRole("button", { name: "认领到本机" });
    expect(confirm).toBeDisabled();
    fireEvent.click(screen.getByRole("checkbox", { name: "我已核对并确认这是本机的工作" }));
    expect(invokeMock.mock.calls.every(([command]) => command === "coordination_work_items_list")).toBe(true);
    fireEvent.click(confirm);
    expect(await screen.findByText("已认领 · 仅观察")).toBeInTheDocument();
    expect(invokeMock).toHaveBeenCalledWith("coordination_work_adopt", { args: {
      work_item_id: "wi_1", expected_revision: 2, expected_writer_epoch: 1,
      expected_owner_device_id: "device-a", confirm_device_review: true,
    } });
    expect(screen.queryByText("在聊天中继续此工作")).toBeNull();
    expect(screen.queryByText("明确目标和授权")).toBeNull();
    expect(invokeMock.mock.calls.filter(([command]) => command !== "coordination_work_items_list")).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "停止跟踪" }));
    await waitFor(() => expect(screen.queryByText("停止跟踪")).toBeNull());
    expect(invokeMock).toHaveBeenCalledWith("coordination_work_stop", { args: {
      work_item_id: "wi_1", expected_work_revision: 3, expected_mandate_revision: null,
    } });
    expect(screen.getByText("占用中 · 状态不明")).toBeInTheDocument();
    expect(screen.queryByText("明确目标和授权")).toBeNull();
  });

  it("版本更新和认领冲突后均须重新核对，未派发工作无需关联实例", async () => {
    const work: WorkItemView = {
      ...item(), mode: "observed", waiting_on: "person", attention: "review",
      claim: null, assignment: null, device_review: { delivery: "unknown", claimed: false },
    };
    invokeMock.mockImplementation(async (command) => {
      if (command === "coordination_work_items_list") return { ...list(work.revision), items: [{ ...work }] };
      throw new Error("work_revision_conflict");
    });
    render(<CoordinationWorkDock />);
    fireEvent.click((await screen.findAllByText("运行单测"))[0]!);
    fireEvent.click(screen.getByRole("checkbox"));
    expect(screen.getByRole("button", { name: "认领到本机" })).toBeEnabled();
    work.revision += 1;
    fireEvent.click(screen.getByRole("button", { name: "刷新工作状态" }));
    await waitFor(() => expect(screen.getByRole("checkbox")).not.toBeChecked());
    fireEvent.click(screen.getByRole("checkbox"));
    fireEvent.click(screen.getByRole("button", { name: "认领到本机" }));
    expect(await screen.findByText("无法更新这条记录，请刷新后重新核对。")).toBeInTheDocument();
    expect(screen.getByRole("checkbox")).not.toBeChecked();
    expect(screen.getByRole("button", { name: "认领到本机" })).toBeDisabled();
  });

  it("shows newly approved work without a manual refresh or automatic chat", async () => {
    let current: WorkListView = { ...list(), items: [] };
    const plan: CoordinationPlan = {
      plan_id: "dock_approval_refresh", revision: 1, plan_hash: "a".repeat(64),
      source_trigger_id: "trigger_refresh", base_work_graph_revision: 2,
      policy_version: "policy", status: "draft", nodes: [], dependencies: [],
      approved_by: null, approved_at: null, created_at: "2026-11-04T00:00:00Z",
    };
    invokeMock.mockImplementation(async (command) => {
      if (command === "coordination_work_items_list") return current;
      if (command === "coordination_plan_approve") {
        current = list(3, "刚批准的工作");
        return { plan: { ...plan, status: "approved" }, work_item_ids: ["wi_1"], work_revision: 3, duplicate: false };
      }
      throw new Error(`unexpected command ${command}`);
    });
    render(<CoordinationWorkDock />);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    await act(async () => { await approveCoordinationPlan(plan, 1); });
    expect(await screen.findByText("刚批准的工作")).toBeInTheDocument();
    expect(invokeMock.mock.calls.some(([command]) => command === "llm_chat")).toBe(false);
  });

  it("refreshes background attention while visible without overlapping slow reads", async () => {
    vi.useFakeTimers();
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    let current = list();
    let resolvePending: ((value: WorkListView) => void) | undefined;
    invokeMock.mockImplementation(() => resolvePending === undefined ? Promise.resolve(current) : new Promise<WorkListView>((resolve) => { resolvePending = resolve; }));
    render(<CoordinationWorkDock />);
    await act(async () => {});
    current = { ...list(4), items: [{ ...item("后台需要人工处理"), waiting_on: "person", attention: "review" }] };
    await act(async () => { await vi.advanceTimersByTimeAsync(2500); });
    expect(screen.getByTestId("work-attention-dock")).toHaveTextContent("后台需要人工处理");
    resolvePending = () => {};
    await act(async () => { await vi.advanceTimersByTimeAsync(2500); });
    const calls = invokeMock.mock.calls.length;
    await act(async () => { await vi.advanceTimersByTimeAsync(10000); });
    expect(invokeMock.mock.calls).toHaveLength(calls);
    await act(async () => { resolvePending?.(current); });
  });

  it("pauses hidden polling, refreshes on visibility, and removes subscriptions on unmount", async () => {
    vi.useFakeTimers();
    let visibility: DocumentVisibilityState = "hidden";
    vi.spyOn(document, "visibilityState", "get").mockImplementation(() => visibility);
    invokeMock.mockResolvedValue(list());
    const mounted = render(<CoordinationWorkDock />);
    await act(async () => {});
    const initial = invokeMock.mock.calls.length;
    await act(async () => { await vi.advanceTimersByTimeAsync(10000); });
    expect(invokeMock.mock.calls).toHaveLength(initial);
    invokeMock.mockResolvedValue(list(5, "恢复可见后的状态"));
    visibility = "visible";
    await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
    expect(screen.getByText("恢复可见后的状态")).toBeInTheDocument();
    mounted.unmount();
    const stopped = invokeMock.mock.calls.length;
    await act(async () => {
      document.dispatchEvent(new Event("visibilitychange"));
      await vi.advanceTimersByTimeAsync(10000);
    });
    expect(invokeMock.mock.calls).toHaveLength(stopped);
  });

  it("renders lifecycle, occupancy and provenance as read-only metadata without automatic chat", async () => {
    invokeMock.mockResolvedValue(list());
    render(<CoordinationWorkDock />);
    await screen.findByText("运行单测");
    expect(screen.getByText("等待证据")).toBeInTheDocument();
    expect(screen.getByText("占用中 · 状态不明")).toBeInTheDocument();
    expect(screen.getByText("推断报告")).toBeInTheDocument();
    fireEvent.click(screen.getAllByText("运行单测")[0]!);
    expect(screen.getByText("as_1")).toBeInTheDocument();
    expect(screen.getByText("42:1")).toBeInTheDocument();
    expect(invokeMock.mock.calls.every(([command]) => command === "coordination_work_items_list")).toBe(true);
    expect(screen.queryByRole("button", { name: "派发" })).toBeNull();
  });

  it("ignores an older response after a newer revision has been displayed", async () => {
    let resolveOld!: (value: WorkListView) => void;
    invokeMock.mockImplementationOnce(() => new Promise<WorkListView>((resolve) => { resolveOld = resolve; }));
    invokeMock.mockResolvedValueOnce(list(5, "更新的状态"));
    render(<CoordinationWorkDock />);
    fireEvent.click(screen.getByRole("button", { name: "刷新工作状态" }));
    await screen.findByText("更新的状态");
    await act(async () => { resolveOld(list(2, "旧状态")); });
    expect(screen.getByText("更新的状态")).toBeInTheDocument();
    expect(screen.queryByText("旧状态")).toBeNull();
  });

  it("does not replace current state with a lower durable revision on refresh", async () => {
    invokeMock.mockResolvedValueOnce(list(5, "当前状态"));
    render(<CoordinationWorkDock />);
    await screen.findByText("当前状态");
    invokeMock.mockResolvedValueOnce(list(2, "旧状态"));
    fireEvent.click(screen.getByRole("button", { name: "刷新工作状态" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
    expect(screen.getByText("当前状态")).toBeInTheDocument();
    expect(screen.queryByText("旧状态")).toBeNull();
  });

  it("healthy work is excluded from the attention dock", async () => {
    const healthy = { ...item("正常执行"), work_item_id: "wi_healthy", waiting_on: "none" as const, attention: null };
    invokeMock.mockResolvedValue({ ...list(), items: [{ ...item("需要确认"), attention: "review" }, healthy] });
    render(<CoordinationWorkDock />);
    const attention = await screen.findByTestId("work-attention-dock");
    expect(attention).toHaveTextContent("需要确认");
    expect(attention).not.toHaveTextContent("正常执行");
  });
  it("展开详情呈现持久依赖失效原因", async () => {
    invokeMock.mockResolvedValue({ ...list(), items: [{ ...item(), scheduler_block: { reason_code: "dependency_invalidated", target: null } }] });
    render(<CoordinationWorkDock />);
    fireEvent.click(await screen.findByRole("button", { name: "运行单测" }));
    expect(screen.getByText("上游验收或产物已失效，等待重新核验。")).toBeInTheDocument();
  });

  it.each(["completed", "dropped"] as const)("已%s且授权有效的工作可选择原范围继续，不直接派发", async (outcome) => {
    const work: WorkItemView = { ...item(), lifecycle: "ended", outcome, revision: 8,
      mandate: { revision: 3, status: "active", project_scope: ["prj_1"], action_scope: ["read", "dispatch"] } };
    invokeMock.mockResolvedValue({ ...list(8), items: [work] });
    render(<CoordinationWorkDock />);
    fireEvent.click(await screen.findByRole("button", { name: "运行单测" }));
    fireEvent.click(screen.getByRole("button", { name: "在聊天中继续此工作" }));
    expect(selectedThreadWorkContext(useStore.getState().chatSessionId)).toEqual({
      work_item_id: "wi_1", expected_work_revision: 8, project_scope: ["prj_1"], action_scope: ["read", "dispatch"],
    });
    expect(invokeMock.mock.calls.every(([command]) => command === "coordination_work_items_list")).toBe(true);
  });

  it.each([
    ["stopped", "active"], ["completed", "withdrawn"], ["dropped", "revoked"],
  ] as const)("已%s且授权%s时不提供恢复入口", async (outcome, status) => {
    const work: WorkItemView = { ...item(), lifecycle: "ended", outcome,
      mandate: { revision: 3, status, project_scope: ["prj_1"], action_scope: ["read", "dispatch"] } };
    invokeMock.mockResolvedValue({ ...list(), items: [work] });
    render(<CoordinationWorkDock />);
    fireEvent.click(await screen.findByRole("button", { name: "运行单测" }));
    expect(screen.queryByRole("button", { name: "在聊天中继续此工作" })).toBeNull();
    expect(selectedThreadWorkContext(useStore.getState().chatSessionId)).toBeUndefined();
  });

  it.each([
    ["queued", "后续指令待送达", false], ["delivered", "后续指令已发送", false],
    ["failed", "后续指令未发送。", true],
    ["ambiguous", "后续指令投递结果不明，请核对原 Agent；不会自动重发。", true],
  ] as const)("单独展示后续指令%s，不改原任务和占用状态", async (owner_input_state, label, needsAttention) => {
    invokeMock.mockResolvedValue({ ...list(), items: [{ ...item("原任务仍在运行"), waiting_on: "none", attention: null,
      claim: { ...item().claim, execution_state: "running" }, owner_input_state }] });
    render(<CoordinationWorkDock />);
    expect(await screen.findByText(label)).toBeInTheDocument();
    expect(screen.getByTestId("work-row-wi_1")).toHaveTextContent("原任务仍在运行");
    expect(screen.getByTestId("work-row-wi_1")).toHaveTextContent("占用中");
    if (needsAttention) expect(screen.getByTestId("work-attention-dock")).toHaveTextContent("原任务仍在运行");
    else expect(screen.queryByTestId("work-attention-dock")).toBeNull();
    expect(invokeMock.mock.calls.every(([command]) => command === "coordination_work_items_list")).toBe(true);
  });

});
