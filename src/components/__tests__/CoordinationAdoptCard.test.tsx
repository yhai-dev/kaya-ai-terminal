import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { invokeMock } from "../../test/setup";
import { CoordinationAdoptCard } from "../CoordinationAdoptCard";
import type { WorkItemView } from "../../lib/coordinationTypes";

const item = {
  work_item_id: "wi_1", revision: 2, project_id: "prj_1", goal_summary: "继续原任务", mode: "observed",
  assignment: { assignment_id: "as_1", revision: 3, agent_instance: { device_id: "device-a", pane_id: "p1", agent_id: "claude-code", generation: "42:1", native_session_id: null } },
  claim: { claim_id: "clm_1", revision: 4, execution_state: "unknown", occupancy: "held" },
} as WorkItemView;

describe("CoordinationAdoptCard", () => {
  beforeEach(() => { invokeMock.mockReset(); });
  it("unknown execution requires explicit scope, preserves exact identity and sends no task body", async () => {
    invokeMock.mockImplementation((command) => {
      if (command === "coordination_proactivity_get") return Promise.resolve({ policy_version: "a".repeat(64) });
      if (command === "coordination_work_adopt") return Promise.resolve(item);
      return Promise.reject(new Error("unexpected command"));
    });
    render(<CoordinationAdoptCard item={item} writerEpoch={5} onAdopted={() => {}} />);
    expect(invokeMock).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "确认接管范围" })).toBeDisabled();
    fireEvent.change(screen.getByLabelText("验收标准"), { target: { value: "测试全部通过" } });
    fireEvent.click(screen.getByRole("button", { name: "确认接管范围" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("coordination_work_adopt", { args: {
      work_item_id: "wi_1", expected_revision: 2, expected_writer_epoch: 5, assignment_id: "as_1", expected_assignment_revision: 3,
      expected_claim_revision: 4, target: item.assignment!.agent_instance, goal_summary: "继续原任务",
      acceptance_criteria: [{ kind: "manual", summary: "测试全部通过", hash: "" }], project_id: "prj_1", action_scope: ["read", "dispatch"], resource_scope: [], policy_version: "a".repeat(64),
    } }));
    expect(await screen.findByText("已记录接管意图，等待原执行证据")).toBeInTheDocument();
    expect(invokeMock.mock.calls.map(([command]) => command)).toEqual(["coordination_proactivity_get", "coordination_work_adopt"]);
  });
});
