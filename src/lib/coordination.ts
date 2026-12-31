// 项目能力接入的本机 IPC(阶段二,2026-11-02)。
// 形状:invoke("cmd", { args: { snake_case } }) —— 与 llm_* / agent_runtime_* 同款。
// 只有用户在本地界面点击时才调用;LLM 工具与 peer 永远不经过这里。

import { invoke } from "@tauri-apps/api/core";
import type { AgentCapabilitySnapshot } from "./coordinationTypes";

export interface CoordinationProject {
  project_id: string;
  device_id: string;
  canonical_root: string;
  kind: string;
  parent_id: string | null;
  aliases: string[];
  enrollment: "metadata_only" | "enrolled";
  revision: number;
}

export interface CoordinationAuthorizedRoot {
  root_id: string;
  path: string;
  kind: "directory" | "file";
}

export interface CoordinationProjectAccessGrant {
  project_id: string;
  agent_id: string;
  include_user_config: boolean;
  user_roots: CoordinationAuthorizedRoot[];
  extra_roots: CoordinationAuthorizedRoot[];
  granted_at: string;
  revision: number;
}

export interface CoordinationProjectAccessView {
  project: CoordinationProject;
  grant: CoordinationProjectAccessGrant | null;
  snapshot: AgentCapabilitySnapshot | null;
  standard_user_roots: CoordinationAuthorizedRoot[];
}

export interface ProjectInstanceRef {
  tab_id: string;
  agent_id: string;
  generation: string;
}

export interface SchedulingAuthoritySnapshot {
  authority: "legacy" | "migrating" | "coordination";
  writer_epoch: number;
  tombstone: boolean;
}

let authorityRequestOrder = 0;
const authorityListeners = new Set<(snapshot: SchedulingAuthoritySnapshot, order: number) => void>();

export function subscribeCoordinationAuthority(listener: (snapshot: SchedulingAuthoritySnapshot) => void): () => void {
  // 水位属于订阅生命周期，不缓存写许可。失败请求不推进成功水位。
  let current: SchedulingAuthoritySnapshot | undefined;
  let appliedOrder = 0;
  const receive = (snapshot: SchedulingAuthoritySnapshot, order: number) => {
    if (current) {
      if (snapshot.writer_epoch < current.writer_epoch) return;
      if (snapshot.writer_epoch === current.writer_epoch) {
        // complete 不增 epoch；再次 begin / reverse / abort 才进入新 epoch。
        if (current.authority === "coordination" && snapshot.authority === "migrating") return;
        const completesMigration = current.authority === "migrating" && snapshot.authority === "coordination";
        if (!completesMigration && order < appliedOrder) return;
      }
    }
    current = snapshot;
    appliedOrder = order;
    listener(snapshot);
  };
  authorityListeners.add(receive);
  return () => { authorityListeners.delete(receive); };
}

function publishAuthority(snapshot: SchedulingAuthoritySnapshot | undefined, order: number): void {
  if (!snapshot) return;
  for (const listener of authorityListeners) listener(snapshot, order);
}

async function cutoverStatusRequest(command: string, args?: unknown): Promise<CutoverStatus> {
  const order = ++authorityRequestOrder;
  const status = await invoke<CutoverStatus>(command, args === undefined ? undefined : { args });
  publishAuthority(status.snapshot, order);
  return status;
}

export interface CutoverStatus {
  snapshot: SchedulingAuthoritySnapshot;
  direction: "forward" | "reverse" | null;
  legacy_gate_version: string | null;
  coordination_writes: boolean;
  reverse_ready: boolean;
  reverse_checkpoint: string | null;
  reconciliation_required?: Array<{ work_item_id: string; work_revision: number; goal_summary: string }>;
}

export interface CoordinationAgentInstanceKey {
  device_id: string;
  pane_id: string;
  agent_id: string;
  generation: string;
  native_session_id: string | null;
}

export interface CoordinationEvidence {
  evidence_id: string;
  kind:
    | "git_commit"
    | "test_report"
    | "native_report"
    | "terminal_observation"
    | "manual_confirmation"
    | "external_ref"
    | "task_completion"
    | "task_failure"
    | "task_stop"
    | "process_exit"
    | "delivery_cancellation";
  source: string;
  agent_instance: CoordinationAgentInstanceKey | null;
  observed_at: string;
  acceptance_id: string | null;
  summary: string;
  content_hash: string | null;
  valid: boolean;
}

export interface LegacyMandateEvidence {
  original_request_hash: string;
  scope_evidence_hash: string;
  action_scope: Array<"read" | "edit" | "dispatch" | "configure">;
  resource_scope: string[];
  policy_version: string;
  matched_rules: string[];
}

export interface LegacyAcceptance {
  criteria: Array<{ kind: string; summary: string; hash: string }>;
  artifacts: Array<{
    artifact_id: string;
    kind:
      | "commit"
      | "worktree_diff"
      | "file_set"
      | "schema"
      | "test_report"
      | "native_report"
      | "external_ref";
    logical_name: string | null;
    revision: number;
    content_hash: string | null;
  }>;
  evidence: CoordinationEvidence[];
}

export interface LegacyMigrationRecord {
  source_record_id: string;
  goal_summary: string;
  project_id: string | null;
  agent_instance: CoordinationAgentInstanceKey | null;
  state: "pending" | "running" | "done" | "failed" | "sensing_failed" | "env_blocked";
  delivery: "never_dispatched" | "maybe_delivered";
  adopted: boolean;
  remote_link: "up" | "down" | null;
  remote_task_id: string | null;
  dispatched_at_ms: number | null;
  attempts: number;
  fail_cause: string | null;
  declared_write_scope: string[];
  required_resources: string[];
  mandate: LegacyMandateEvidence | null;
  terminal_evidence: CoordinationEvidence | null;
  acceptance: LegacyAcceptance | null;
}

export interface LegacyMigrationBatch {
  migration_batch_id: string;
  records: LegacyMigrationRecord[];
}

export interface MigrationImportOutcome {
  migration_batch_id: string;
  duplicate: boolean;
  records: Array<{
    source_record_hash: string;
    work_item_id: string;
    claim_id: string | null;
    state: string;
  }>;
  status: CutoverStatus;
}

export async function coordinationSchedulingAuthority(): Promise<SchedulingAuthoritySnapshot> {
  const order = ++authorityRequestOrder;
  const snapshot = await invoke<SchedulingAuthoritySnapshot>("coordination_scheduling_authority");
  publishAuthority(snapshot, order);
  return snapshot;
}

export async function coordinationCutoverStatus(): Promise<CutoverStatus> {
  return cutoverStatusRequest("coordination_cutover_status");
}

export async function coordinationCutoverReconcile(args: {
  expected_writer_epoch: number;
  work_item_id: string;
  expected_work_revision: number;
  evidence_summary: string;
  confirmed_execution_ended: boolean;
}): Promise<CutoverStatus> {
  return cutoverStatusRequest("coordination_cutover_reconcile", args);
}

export async function coordinationCutoverBegin(args: {
  expected_writer_epoch: number;
  legacy_gate_version: string;
}): Promise<CutoverStatus> {
  return cutoverStatusRequest("coordination_cutover_begin", args);
}

export async function coordinationCutoverImport(args: {
  expected_writer_epoch: number;
  batch: LegacyMigrationBatch;
}): Promise<MigrationImportOutcome> {
  const order = ++authorityRequestOrder;
  const outcome = await invoke<MigrationImportOutcome>("coordination_cutover_import", { args });
  publishAuthority(outcome.status?.snapshot, order);
  return outcome;
}

export async function coordinationCutoverComplete(
  expected_writer_epoch: number,
): Promise<CutoverStatus> {
  return cutoverStatusRequest("coordination_cutover_complete", { expected_writer_epoch });
}

export async function coordinationCutoverAbort(
  expected_writer_epoch: number,
): Promise<CutoverStatus> {
  return cutoverStatusRequest("coordination_cutover_abort", { expected_writer_epoch });
}

export async function coordinationCutoverReverseBegin(args: {
  expected_writer_epoch: number;
  expected_checkpoint: string;
}): Promise<CutoverStatus> {
  return cutoverStatusRequest("coordination_cutover_reverse_begin", args);
}

export async function coordinationCutoverReverseAbort(
  expected_writer_epoch: number,
): Promise<CutoverStatus> {
  return cutoverStatusRequest("coordination_cutover_reverse_abort", { expected_writer_epoch });
}

export async function coordinationCutoverRestoreLegacy(args: {
  expected_writer_epoch: number;
  expected_checkpoint: string;
}): Promise<CutoverStatus> {
  return cutoverStatusRequest("coordination_cutover_restore_legacy", args);
}

export async function coordinationCodingModeSet(enabled: boolean): Promise<void> {
  return invoke<void>("coordination_coding_mode_set", { args: { enabled } });
}

export async function coordinationProjectAccessGet(
  ref: ProjectInstanceRef,
): Promise<CoordinationProjectAccessView> {
  return invoke<CoordinationProjectAccessView>("coordination_project_access_get", {
    args: ref,
  });
}

export async function coordinationProjectEnroll(args: {
  tab_id: string;
  agent_id: string;
  generation: string;
  expected_project_revision: number;
  expected_grant_revision: number | null;
  include_user_config: boolean;
  extra_roots: string[];
}): Promise<CoordinationProjectAccessView> {
  const view = await invoke<CoordinationProjectAccessView>("coordination_project_enroll", { args });
  window.dispatchEvent(new Event("kaya:project-access-changed"));
  return view;
}

export async function coordinationProjectRefresh(args: {
  project_id: string;
  agent_id: string;
  expected_project_revision: number;
  expected_grant_revision: number;
}): Promise<CoordinationProjectAccessView> {
  const view = await invoke<CoordinationProjectAccessView>("coordination_project_refresh", { args });
  window.dispatchEvent(new Event("kaya:project-access-changed"));
  return view;
}

export async function coordinationProjectRevoke(args: {
  project_id: string;
  agent_id: string;
  expected_project_revision: number;
  expected_grant_revision: number;
}): Promise<CoordinationProjectAccessView> {
  const view = await invoke<CoordinationProjectAccessView>("coordination_project_revoke", { args });
  window.dispatchEvent(new Event("kaya:project-access-changed"));
  return view;
}

export interface WorkRevisionArgs {
  work_item_id: string;
  expected_work_revision: number;
  expected_mandate_revision: number | null;
}

export interface WorkAcceptArgs {
  project_id: string;
  goal_summary: string;
  acceptance_criteria: Array<{ kind: string; summary: string }>;
  inputs: string[];
  declared_write_scope: string[];
  required_resources: string[];
  action_scope: Array<"read" | "edit" | "dispatch" | "configure">;
  resource_scope: string[];
  policy_version: string;
  expected_writer_epoch: number;
}

export interface WorkAcceptanceArgs extends WorkRevisionArgs {
  artifacts: LegacyAcceptance["artifacts"];
  evidence_refs: string[];
}

export async function coordinationWorkState(): Promise<import("./coordinationTypes").WorkStateView> {
  return invoke("coordination_work_state");
}

export async function coordinationWorkItemsList(limit = 100): Promise<import("./coordinationTypes").WorkListView> {
  return invoke("coordination_work_items_list", { args: { limit } });
}

export async function coordinationWorkItemGet(work_item_id: string): Promise<import("./coordinationTypes").WorkItemView | null> {
  return invoke("coordination_work_item_get", { args: { work_item_id } });
}

export async function coordinationWorkAccept(args: WorkAcceptArgs): Promise<{
  mandate: { mandate_id: string; revision: number };
  item: import("./coordinationTypes").WorkItemView;
}> {
  return invoke("coordination_work_accept", { args });
}

export async function coordinationWorkDispatch(args: WorkRevisionArgs & {
  expected_mandate_revision: number;
  target: CoordinationAgentInstanceKey;
}): Promise<import("./coordinationTypes").WorkItemView> {
  return invoke("coordination_work_dispatch", { args });
}

export async function coordinationWorkStop(args: WorkRevisionArgs): Promise<import("./coordinationTypes").WorkItemView> {
  return invoke("coordination_work_stop", { args });
}

export async function coordinationWorkRetry(args: WorkRevisionArgs & {
  expected_mandate_revision: number;
  previous_assignment_id: string;
}): Promise<import("./coordinationTypes").WorkItemView> {
  return invoke("coordination_work_retry", { args });
}

export async function coordinationWorkReassign(args: WorkRevisionArgs & {
  expected_mandate_revision: number;
  previous_assignment_id: string;
  target: CoordinationAgentInstanceKey;
}): Promise<import("./coordinationTypes").WorkItemView> {
  return invoke("coordination_work_reassign", { args });
}

export async function coordinationWorkComplete(args: WorkAcceptanceArgs): Promise<import("./coordinationTypes").WorkItemView> {
  return invoke("coordination_work_complete", { args });
}

export async function coordinationWorkAcceptanceCreate(args: WorkAcceptanceArgs): Promise<import("./coordinationTypes").WorkItemView> {
  return invoke("coordination_work_acceptance_create", { args });
}

export async function coordinationWorkAcceptanceWithdraw(args: {
  acceptance_id: string;
  reason: string;
  expected_acceptance_revision: number;
  expected_work_revision: number;
}): Promise<import("./coordinationTypes").WorkItemView> {
  return invoke("coordination_work_acceptance_withdraw", { args });
}

export async function coordinationWorkSubscribe(args: {
  work_item_id: string;
  thread_id: string;
  mode: "owner" | "context";
  expected_work_revision: number;
}): Promise<boolean> {
  return invoke("coordination_work_subscribe", { args });
}

export async function coordinationWorkArtifactRegister(args: {
  work_item_id: string;
  expected_work_revision: number;
  kind: LegacyAcceptance["artifacts"][number]["kind"];
  logical_name: string | null;
  content_hash: string | null;
  source_assignment: string | null;
}): Promise<LegacyAcceptance["artifacts"][number]> {
  return invoke("coordination_work_artifact_register", { args });
}

export function coordinationWorkEvidenceConfirm(args: { work_item_id: string; expected_work_revision: number; summary: string }): Promise<CoordinationEvidence> {
  return invoke("coordination_work_evidence_confirm", { args });
}

export interface WorkReferences {
  artifacts: LegacyAcceptance["artifacts"];
  evidence_refs: string[];
}

export function coordinationWorkReferences(work_item_id: string): Promise<WorkReferences> {
  return invoke("coordination_work_refs_get", { args: { work_item_id } });
}

export function coordinationWorkConfirmComplete(args: {
  work_item_id: string;
  expected_work_revision: number;
  expected_mandate_revision: number;
  evidence_summary: string;
  artifact_refs: LegacyAcceptance["artifacts"];
  evidence_refs: string[];
}): Promise<import("./coordinationTypes").WorkItemView> {
  return invoke("coordination_work_confirm_complete", { args });
}
