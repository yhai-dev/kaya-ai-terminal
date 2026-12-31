import type { CoordinationAgentInstanceKey, CoordinationEvidence, LegacyAcceptance } from "./coordination";
export type ProactivityMode = "off" | "observe" | "auto";
export type TriggerClass = "agent_progress" | "task_ready" | "project_evidence" | "scheduled" | "external_pr" | "external_ci";
export interface ProactiveRule {
  rule_id:string; revision:number; enabled:boolean; summary:string; rule_hash:string;
  trigger_classes:TriggerClass[]; source_ids:string[]; project_scope:string[];
  action_scope:Array<"read"|"edit"|"dispatch"|"configure">; resource_scope:string[];
  speculation:"read_only"|"isolated_worktree"; max_active_work:number; cooldown_ms:number;
  acceptance_criteria:LegacyAcceptance["criteria"]; created_by:string; created_at:string;
}
export interface ProactivityPolicy {revision:number;mode:ProactivityMode;rules:ProactiveRule[];policy_version:string;stall_after_ms:number;watchdog_enabled:boolean;watchdog_cooldown_ms:number}
export interface ProactiveObservation {observation_id:string;trigger_id:string;rule_id:string;rule_revision:number;policy_version:string;decision:"would_accept"|"blocked"|"ignored";reason_code:string;proposed_goal_summary:string|null;created_at:string}
export interface StallSample {assignment_id:string;assignment_revision:number|null;instance:CoordinationAgentInstanceKey;last_progress_revision:number;last_progress_at:string;stall_epoch:number;state:"healthy"|"waiting"|"stalled"|"unknown";watchdog_requested_at:string|null;revision:number}
export interface ExternalSourceBinding {source_id:string;source_kind:"external_pr"|"external_ci";project_id:string;thread_namespace:string;source_identity_hash:string;enabled:boolean;revision:number;created_at:string}
export interface ExternalCoordinationEvent {version:1;source_id:string;source_event_id:string;external_thread_id:string;kind:"external_pr"|"external_ci";project_id:string;actor_kind:"bot"|"unknown";observed_at:string;summary:string|null;artifact_refs:LegacyAcceptance["artifacts"];external_status:"opened"|"updated"|"succeeded"|"failed"|"closed"}
export type ProactivityEvidence = CoordinationEvidence;
