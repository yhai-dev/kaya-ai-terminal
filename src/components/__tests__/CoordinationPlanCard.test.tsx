import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { invokeMock } from "../../test/setup";
import type { CoordinationPlan } from "../../lib/coordinationPlanTypes";
import { CoordinationPlanCard } from "../CoordinationPlanCard";

const plan: CoordinationPlan = {
  plan_id: "plan_1", revision: 2, plan_hash: "a".repeat(64), source_trigger_id: "trg_1",
  base_work_graph_revision: 7, policy_version: "phase4-v1", status: "draft", approved_by: null,
  approved_at: null, created_at: "2026-11-03T00:00:00Z",
  nodes: [{ work_item_id: "wi_a", project_id: "prj_a", goal_summary: "更新接口", acceptance_criteria: [{ kind: "test", summary: "单测通过", hash: "b".repeat(64) }], target: null, required_capabilities: [], declared_write_scope: ["src/api"], required_resources: [], action_scope: ["dispatch"], target_reason: "先完成服务端" }], dependencies: [],
};

describe("CoordinationPlanCard", () => {
  beforeEach(() => { invokeMock.mockReset(); });
  it("approval sends the exact displayed hash, graph, policy, revision and writer epoch", async () => {
    invokeMock.mockResolvedValue({ plan: { ...plan, status: "approved" }, work_item_ids: ["wi_a"], work_revision: 8, duplicate: false });
    render(<CoordinationPlanCard plan={plan} currentRevision={2} writerEpoch={3} />);
    expect(screen.getByText("src/api")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "批准此版本" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("coordination_plan_approve", { args: { plan_id: "plan_1", revision: 2, plan_hash: "a".repeat(64), expected_work_graph_revision: 7, expected_writer_epoch: 3, policy_version: "phase4-v1" } }));
    expect(await screen.findByText("计划已批准")).toBeInTheDocument();
  });
  it("a superseded card cannot approve", () => {
    render(<CoordinationPlanCard plan={plan} currentRevision={3} writerEpoch={3} />);
    expect(screen.getByRole("button", { name: "批准此版本" })).toBeDisabled();
    expect(screen.getByText("已有更新版本")).toBeInTheDocument();
    expect(invokeMock).not.toHaveBeenCalled();
  });
  it("unresolved dependencies are visible in the card", () => {
    render(<CoordinationPlanCard plan={{ ...plan, dependencies: [{ dependency_id: "dep_1", plan_revision: 2, upstream_work_item_id: "wi_a", downstream_work_item_id: "wi_b", acceptance_criteria_hash: "b".repeat(64), artifact_selector: null, resolution_policy: "first_valid_only" }] }} currentRevision={2} writerEpoch={3} />);
    expect(screen.getByText("wi_a → wi_b")).toBeInTheDocument();
    expect(screen.getByText("依赖验收后启动")).toBeInTheDocument();
  });
  it("empty file scope does not disguise edit or configuration authority as read only", () => {
    render(<CoordinationPlanCard plan={{ ...plan, nodes: [{ ...plan.nodes[0], declared_write_scope: [], action_scope: ["read", "edit", "dispatch", "configure"] }] }} currentRevision={2} writerEpoch={3} />);
    expect(screen.queryByText("只读")).not.toBeInTheDocument();
    expect(screen.getByText("未声明写入范围")).toBeInTheDocument();
    for (const action of ["读取", "编辑", "派发", "修改实例配置"]) {
      expect(screen.getByText(action)).toBeInTheDocument();
    }
    expect(invokeMock).not.toHaveBeenCalled();
  });
  it("shows each exact target when the same agent runs on different devices", () => {
    const targets = [
      { device_id: "device-a", pane_id: "pane-a", agent_id: "claude-code", generation: "123:100", native_session_id: "native-a" },
      { device_id: "device-b", pane_id: "pane-b", agent_id: "claude-code", generation: "456:200", native_session_id: null },
    ];
    render(<CoordinationPlanCard plan={{ ...plan, nodes: targets.map((target, index) => ({ ...plan.nodes[0], work_item_id: `wi_${index}`, target })) }} currentRevision={2} writerEpoch={3} />);
    for (const identity of ["device-a", "pane-a", "123:100", "native-a", "device-b", "pane-b", "456:200"]) {
      expect(screen.getByText(identity)).toBeInTheDocument();
    }
  });
  it("shows the required artifact and readable upstream acceptance before approval", () => {
    render(<CoordinationPlanCard plan={{ ...plan, nodes: [...plan.nodes, { ...plan.nodes[0], work_item_id: "wi_b", goal_summary: "更新客户端" }], dependencies: [{ dependency_id: "dep_artifact", plan_revision: 2, upstream_work_item_id: "wi_a", downstream_work_item_id: "wi_b", acceptance_criteria_hash: "b".repeat(64), artifact_selector: { kind: "schema", logical_name: "api-schema" }, resolution_policy: "first_valid_only" }] }} currentRevision={2} writerEpoch={3} />);
    expect(screen.getByText("api-schema")).toBeInTheDocument();
    expect(screen.getByText("数据结构")).toBeInTheDocument();
    expect(screen.getByText("单测通过", { exact: true })).toBeInTheDocument();
  });
  it("labels an empty file scope read only only when no edit or configure action is authorized", () => {
    render(<CoordinationPlanCard plan={{ ...plan, nodes: [{ ...plan.nodes[0], declared_write_scope: [], action_scope: ["read", "dispatch"] }] }} currentRevision={2} writerEpoch={3} />);
    expect(screen.getByText("只读")).toBeInTheDocument();
  });
});
