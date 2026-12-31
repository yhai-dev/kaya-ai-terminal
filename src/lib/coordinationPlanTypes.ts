import type { CoordinationAgentInstanceKey } from "./coordination";

export interface CoordinationPlanNode {
  work_item_id: string;
  project_id: string;
  goal_summary: string;
  acceptance_criteria: Array<{ kind: string; summary: string; hash: string }>;
  target: CoordinationAgentInstanceKey | null;
  required_capabilities: string[];
  declared_write_scope: string[];
  required_resources: string[];
  action_scope: Array<"read" | "edit" | "dispatch" | "configure">;
  target_reason: string;
}
export interface DependencySpec {
  dependency_id: string;
  plan_revision: number;
  upstream_work_item_id: string;
  downstream_work_item_id: string;
  acceptance_criteria_hash: string;
  artifact_selector: { kind: import("./coordination").LegacyAcceptance["artifacts"][number]["kind"]; logical_name: string | null } | null;
  resolution_policy: "first_valid_only";
}
export interface CoordinationPlanDraft {
  plan_id: string | null;
  expected_revision: number | null;
  source_trigger_id: string;
  base_work_graph_revision: number;
  policy_version: string;
  nodes: CoordinationPlanNode[];
  dependencies: DependencySpec[];
}
export interface CoordinationPlan extends Omit<CoordinationPlanDraft, "plan_id" | "expected_revision"> {
  plan_id: string;
  revision: number;
  plan_hash: string;
  status: "draft" | "approved" | "superseded";
  approved_by: string | null;
  approved_at: string | null;
  created_at: string;
}
export interface PlanApprovalReceipt {
  plan: CoordinationPlan;
  work_item_ids: string[];
  work_revision: number;
  duplicate: boolean;
}
