import { beforeEach, describe, expect, it } from "vitest";
import { invokeMock } from "../../test/setup";
import { adoptCoordinationWork, approveCoordinationPlan, coordinationPlanGet, coordinationPlanList, coordinationPlanPropose } from "../coordinationPlans";
import type { CoordinationPlan } from "../coordinationPlanTypes";

describe("coordination plan wire", () => {
  beforeEach(() => { invokeMock.mockReset(); invokeMock.mockResolvedValue(null); });
  it("read and propose wrappers preserve snake_case and expected writer epoch", async () => {
    await coordinationPlanList(20);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_plan_list", { args: { limit: 20 } });
    await coordinationPlanGet("plan_a", 2);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_plan_get", { args: { plan_id: "plan_a", revision: 2 } });
    const draft = { plan_id: null, expected_revision: null, source_trigger_id: "trg_1", base_work_graph_revision: 9, policy_version: "p1", nodes: [], dependencies: [] };
    await coordinationPlanPropose(draft, 3);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_plan_propose", { args: { draft, expected_writer_epoch: 3 } });
  });
  it("approval sends content identity without a caller-provided approver", async () => {
    const plan = { plan_id: "plan_a", revision: 2, plan_hash: "a".repeat(64), base_work_graph_revision: 9, policy_version: "p1" } as CoordinationPlan;
    await approveCoordinationPlan(plan, 3);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_plan_approve", { args: { plan_id: "plan_a", revision: 2, plan_hash: "a".repeat(64), expected_work_graph_revision: 9, expected_writer_epoch: 3, policy_version: "p1" } });
  });
  it("adoption binds the displayed work, assignment, claim and instance revisions", async () => {
    const args = { work_item_id: "wi_1", expected_revision: 2, expected_writer_epoch: 3, assignment_id: "as_1", expected_assignment_revision: 4, expected_claim_revision: 5, target: { device_id: "d", pane_id: "p", agent_id: "claude-code", generation: "1:1", native_session_id: null }, goal_summary: "finish task", acceptance_criteria: [{ kind: "test", summary: "tests pass", hash: "" }], project_id: "prj_1", action_scope: ["read" as const, "dispatch" as const], resource_scope: [], policy_version: "p1" };
    await adoptCoordinationWork(args);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_adopt", { args });
  });
});
