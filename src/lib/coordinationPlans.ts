// 计划提议不等于批准。用户批准始终发送卡片展示的精确内容身份。
import { invoke } from "@tauri-apps/api/core";
import type { CoordinationPlan, CoordinationPlanDraft, PlanApprovalReceipt } from "./coordinationPlanTypes";

const latestPlans = new Map<string, CoordinationPlan>();
let planVersion = 0;
const planListeners = new Set<() => void>();
function publishPlans(plans: CoordinationPlan[]): void {
  let changed = false;
  for (const plan of plans) {
    if (!plan || typeof plan.plan_id !== "string" || !Number.isSafeInteger(plan.revision)) continue;
    const current = latestPlans.get(plan.plan_id);
    if (!current || current.revision < plan.revision || (current.revision === plan.revision && current.status !== plan.status)) {
      latestPlans.set(plan.plan_id, plan); changed = true;
    }
  }
  if (changed) { planVersion += 1; for (const listener of planListeners) listener(); }
}
export function subscribeCoordinationPlans(listener: () => void): () => void { planListeners.add(listener); return () => { planListeners.delete(listener); }; }
export function coordinationPlansVersion(): number { return planVersion; }
export function latestCoordinationPlan(plan_id: string): CoordinationPlan | undefined { return latestPlans.get(plan_id); }

export async function coordinationPlanList(limit = 100): Promise<CoordinationPlan[]> {
  const plans = await invoke<CoordinationPlan[]>("coordination_plan_list", { args: { limit } });
  if (Array.isArray(plans)) publishPlans(plans);
  return plans;
}
export async function coordinationPlanGet(plan_id: string, revision: number): Promise<CoordinationPlan | null> {
  const plan = await invoke<CoordinationPlan | null>("coordination_plan_get", { args: { plan_id, revision } });
  if (plan) publishPlans([plan]);
  return plan;
}
export async function coordinationPlanPropose(draft: CoordinationPlanDraft, expected_writer_epoch: number): Promise<CoordinationPlan> {
  const plan = await invoke<CoordinationPlan>("coordination_plan_propose", { args: { draft, expected_writer_epoch } });
  if (plan) publishPlans([plan]);
  return plan;
}
export async function approveCoordinationPlan(plan: CoordinationPlan, expected_writer_epoch: number): Promise<PlanApprovalReceipt> {
  const receipt = await invoke<PlanApprovalReceipt>("coordination_plan_approve", { args: {
    plan_id: plan.plan_id,
    revision: plan.revision,
    plan_hash: plan.plan_hash,
    expected_work_graph_revision: plan.base_work_graph_revision,
    expected_writer_epoch,
    policy_version: plan.policy_version,
  } });
  if (receipt?.plan) publishPlans([receipt.plan]);
  return receipt;
}

export function adoptCoordinationWork(args: {
  work_item_id: string;
  expected_revision: number;
  expected_writer_epoch: number;
  assignment_id: string;
  expected_assignment_revision: number;
  expected_claim_revision: number | null;
  target: import("./coordination").CoordinationAgentInstanceKey;
  goal_summary: string;
  acceptance_criteria: Array<{ kind: string; summary: string; hash: string }>;
  project_id: string;
  action_scope: Array<"read" | "edit" | "dispatch" | "configure">;
  resource_scope: string[];
  policy_version: string;
} | {
  work_item_id: string;
  expected_revision: number;
  expected_writer_epoch: number;
  expected_owner_device_id: string;
  confirm_device_review: true;
}): Promise<import("./coordinationTypes").WorkItemView> {
  return invoke("coordination_work_adopt", { args });
}
