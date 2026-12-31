// 阶段二能力快照的 TS 形状(与 kaya_core::coordination::capabilities 的
// serde 输出同形)。只用于本机设置 / 对话框展示,不进入 persist。

export type CapabilityKind =
  | "skill"
  | "subagent"
  | "mcp"
  | "rule"
  | "tool"
  | "runtime_control"
  | "model_capability";

export type CapabilityScope = "builtin" | "user" | "project" | "extra";
export type CapabilityInvocation = "automatic" | "manual" | "disabled" | "unknown";
export type CapabilitySnapshotState = "ready" | "degraded";
export type CapabilityAvailability =
  | "available"
  | "manual_only"
  | "unavailable"
  | "unknown";

export interface CapabilityDefinition {
  definition_id: string;
  agent_id: string;
  project_id: string | null;
  kind: CapabilityKind;
  name: string;
  scope: CapabilityScope;
  invocation: CapabilityInvocation;
  enabled: boolean;
  restrictions: {
    actions: string[];
    model_capabilities: string[];
    unknown: boolean;
  };
  source: {
    root_id: string;
    relative_path: string;
    content_hash: string;
  };
  observed_at: string;
  conflict: string | null;
}

export interface ScanDiagnostic {
  code: string;
  source: {
    root_id: string;
    relative_path: string;
    content_hash: string;
  } | null;
}

export interface CapabilityFact {
  value: string;
  source: string;
  observed_at: string;
  generation: string | null;
  confidence: string;
  stale_after: string | null;
}

export interface AgentCapabilitySnapshot {
  project_id: string;
  agent_id: string;
  revision: number;
  content_hash: string;
  definitions: CapabilityDefinition[];
  declared: {
    fields: Record<string, CapabilityFact>;
    profiles: Record<string, Record<string, CapabilityFact>>;
    coverage: string[];
  };
  edges: unknown[];
  observed_at: string;
  stale_after: string;
  last_attempt_at: string;
  state: CapabilitySnapshotState;
  diagnostics: ScanDiagnostic[];
}

// 阶段三工作只读投影：无任务正文、终端输出、配置内容或证据本体。
export interface WorkReportView {
  kind: "progress" | "waiting" | "ready" | "blocked" | "failed" | "dropped";
  source: "native" | "inferred";
  observed_at: string;
}

export interface WorkAssignmentView {
  assignment_id: string;
  agent_instance: {
    device_id: string;
    pane_id: string;
    agent_id: string;
    generation: string;
    native_session_id: string | null;
  };
  mode: "dispatched" | "observed";
  attempt: number;
  state: "pending" | "running" | "ended";
  recovery_of: string | null;
  claim_id: string | null;
  latest_report: WorkReportView | null;
  started_at: string;
  ended_at: string | null;
  end_reason: "completed" | "failed" | "interrupted" | "superseded" | null;
  revision: number;
}

export interface WorkClaimView {
  claim_id: string;
  execution_device_id: string;
  execution_epoch: number;
  execution_state: "reserved" | "running" | "stop_requested" | "stopping" | "stopped" | "unknown";
  occupancy: "held" | "released";
  confirmed: boolean;
  release_reason: "cancelled_before_delivery" | "completed" | "failed" | "stopped" | "exited" | null;
  revision: number;
}

export interface WorkItemView {
  work_item_id: string;
  owner_device_id: string;
  coordinator_epoch: number;
  project_id: string | null;
  mode: "managed" | "observed";
  goal_summary: string;
  lifecycle: "open" | "ended";
  outcome: "completed" | "stopped" | "dropped" | null;
  waiting_on: "none" | "person" | "delivery" | "dependency" | "worker" | "trigger" | "evidence";
  attention: "answer" | "review" | "blocked" | "failed" | null;
  current_acceptance_id: string | null;
  revision: number;
  created_at: string;
  updated_at: string;
  assignment: WorkAssignmentView | null;
  claim: WorkClaimView | null;
  mandate?: { revision: number; status: "active" | "withdrawn" | "revoked"; project_scope: string[]; action_scope: Array<"read" | "edit" | "dispatch" | "configure"> } | null;
  scheduler_block?: { reason_code: string; target: WorkAssignmentView["agent_instance"] | null };
  owner_input_state?: "queued" | "delivered" | "failed" | "ambiguous" | null;
  device_review?: { delivery: "pending" | "ambiguous" | "unknown"; claimed: boolean };
}

export interface WorkListView {
  authority: import("./coordination").SchedulingAuthoritySnapshot;
  work_revision: number;
  items: WorkItemView[];
}

export interface WorkStateView {
  authority: import("./coordination").SchedulingAuthoritySnapshot;
  work_revision: number;
  counts: { total: number; open: number; ended: number; held: number };
}
