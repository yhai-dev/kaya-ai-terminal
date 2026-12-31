import { invoke } from "@tauri-apps/api/core";
import { cancelAgentRuntimeConfigForInstance } from "./agentRuntimeConfig";

/** 单能力证据；reason 只有固定短码，不含原生 ID 或正文。 */
export interface CapabilityEvidence {
  state: "unverified" | "observed" | "degraded" | "unsupported";
  last_observed_at_ms: number | null;
  reason_code?: string;
}

/** 仅原生观察，不能用于推导写入授权或任务验收。 */
export interface NativeObservation {
  schema_version: number;
  activity: "unknown" | "running" | "waiting_permission" | "waiting_input" | "retrying" | "idle";
  last_turn_observation: "unknown" | "stop_candidate" | "ended_reported" | "interrupted_reported" | "failed_reported";
  /** 当前原生回合阶段；缺省 = 没有可用当前回合事实。只读展示 / 仲裁用，
   *  不构成完成证明，也不进入验收或 Claim 判定。 */
  current_turn?: "submitted" | "running";
  observation_health: "awaiting_event" | "observed" | "stale" | "degraded" | "unbound";
  observed_at_ms: number | null;
  pending_requests: { kind: "permission" | "input"; state: string }[];
  background_tasks: string[];
  background_completeness: "unknown" | "partial" | "snapshot";
  tool_failure_count: number;
  source: string;
  confidence: string;
  /** 每能力独立证据；旧后端缺字段时为空。 */
  capability_evidence?: Record<string, CapabilityEvidence>;
}
/** 统一只读状态投影（wire schema=1）；枚举 / 计数 / 健康状态，不含正文或原生 ID。 */
export type ProjectionFieldState = "known" | "unknown" | "conflict";
export type ProjectionSource = "os_process" | "screen" | "native_hook" | "verified_runtime" | "model_library";
export type ProjectionConfidence = "observed" | "inferred" | "verified" | "declared";
export type ProjectionEvidenceHealth = "fresh" | "stale" | "degraded" | "unknown";
export type ProjectedTurn = "submitted" | "running" | "stop_candidate" | "ended_reported" | "interrupted_reported" | "failed_reported" | "unknown";
export type ScreenActivity = "active" | "idle_candidate" | "waiting" | "unknown";
export type ProjectedActivity = "active" | "idle_candidate" | "waiting_permission" | "waiting_input" | "retrying" | "running" | "unknown" | "conflict";
export interface FieldFact<T> {
  state: ProjectionFieldState;
  value: T | null;
  source: ProjectionSource | null;
  confidence: ProjectionConfidence | null;
  observed_at_ms: number | null;
  stale_after_ms: number | null;
  generation: string | null;
  health: ProjectionEvidenceHealth;
}
export interface AgentProjectionIdentity {
  agent_id: string;
  pane_id: string;
  /** 不透明实例代号；未完成身份对账时缺省。 */
  generation?: string;
  /** 当前写域的不透明注册身份，逐字比较；缺证据时缺省。 */
  writer_epoch?: string;
}
export interface ActivityProjection {
  effective_value: ProjectedActivity;
  native_activity: "unknown" | "running" | "waiting_permission" | "waiting_input" | "retrying" | "idle" | null;
  screen_activity: ScreenActivity;
  source: ProjectionSource | null;
  confidence: ProjectionConfidence | null;
  observed_at_ms: number | null;
  health: ProjectionEvidenceHealth;
  conflict: boolean;
}
export interface PendingSlotProjection {
  count: number;
  /** 闭集：reported_pending / confirmed_pending / resolved / unknown。 */
  state: "reported_pending" | "confirmed_pending" | "resolved" | "unknown";
  health: ProjectionEvidenceHealth;
  observed_at_ms: number | null;
}
export interface PendingProjection {
  permission: PendingSlotProjection;
  input: PendingSlotProjection;
  conflict: boolean;
}
export interface BackgroundProjection {
  known_count: number;
  completeness: "unknown" | "partial" | "snapshot";
  health: ProjectionEvidenceHealth;
  observed_at_ms: number | null;
}
export interface ContextUsage {
  pct: number;
  detail?: string | null;
}
export interface RuntimeProjection {
  model: FieldFact<string>;
  thinking: FieldFact<string>;
  permission: FieldFact<string>;
  context: FieldFact<ContextUsage>;
}
export interface CompatibilityProjection {
  state: InstanceCompatibility;
  /** 十进制字符串：epoch 可超过 JS Number 安全整数。 */
  compatibility_epoch: string;
  capabilities: Record<string, CapabilityEvidence>;
}
export interface ChannelHealth {
  screen: ProjectionEvidenceHealth;
  native_hook: ProjectionEvidenceHealth;
}
/** 读屏正则的近期健康(Task 5):只有枚举 / 计数 / 尺寸 / 固定短码。 */
export type PatternCategory = "waiting" | "idle" | "busy" | "status";
export type PatternHealthState = "unknown" | "healthy" | "suspected_drift" | "degraded";
/** 固定原因短码:失配只说明「可能漂移」,不表示版本不支持。 */
export type PatternHealthReason =
  | "static_unattributed"
  | "dialog_without_pattern"
  | "idle_input_unconfirmed"
  | "idle_input_not_empty";
export interface PatternHealthSnapshot {
  agent_id: string;
  category: PatternCategory;
  state: PatternHealthState;
  last_match_ms?: number | null;
  consecutive_misses: number;
  rows: number;
  cols: number;
  reason_code?: PatternHealthReason | null;
}
export interface AgentStateProjection {
  identity: AgentProjectionIdentity;
  activity: ActivityProjection;
  turn: ProjectedTurn;
  pending: PendingProjection;
  background: BackgroundProjection;
  runtime: RuntimeProjection;
  /** 没有该绑定兼容证据时缺省，绝不伪造 stable。 */
  compatibility?: CompatibilityProjection;
  channel_health: ChannelHealth;
  /** 空 / 缺省 = 没有健康证据，不得据此推断 healthy。 */
  pattern_health?: PatternHealthSnapshot[];
}

export type ObservationCompatibility = "experimental" | "platform_unsupported" | "version_unknown" | "agent_not_detected";

export interface ObservationInstallStatus {
  target_id: string;
  agent_id: string;
  agent_version: string;
  config_location: string;
  revision: string;
  state: "not_enabled" | "installed" | "conflict" | "needs_repair" | "unsupported";
  support: string;
  compatibility: ObservationCompatibility;
  /** 历史人工验证过的版本；只作诊断，不参与 enable。 */
  known_good_versions?: string[];
  historical_target?: boolean;
  can_enable: boolean;
  reason_code: string | null;
  helper_path: string | null;
  capabilities: string[];
  /** adapter descriptor 明确声明不支持的能力（冷缓存 / 非实验 / 历史目标缺省或为空）。 */
  unsupported_capabilities?: string[];
}
export interface AutomationScope {
  scope_id: string;
  revision: string;
  state: "open" | "paused" | "needs_reconcile";
  reason: string;
}
/** 每绑定的运行兼容性；缺字段的旧后端保持 unknown，不猜 stable。 */
export type InstanceCompatibility = "stable" | "checking" | "conflict";
export interface ObservationInstance {
  tab_id: string;
  agent_id: string;
  generation: string;
  /** 旧 native wire：只有真实 Hook 绑定时存在；屏幕实例缺省。 */
  native_observation?: NativeObservation;
  /** 统一投影 schema；旧后端 / 无投影时缺省。 */
  state_projection_schema?: number;
  /** 统一只读投影；缺省时不得从 native_observation 推导。 */
  state_projection?: AgentStateProjection;
  automation_scope?: AutomationScope | null;
  compatibility?: InstanceCompatibility;
  /** 固定闭集原因；例如 installation 被替换后需要显式 repair。 */
  compatibility_reason?: string;
  /** 十进制字符串：epoch 可超过 JS Number 安全整数。 */
  compatibility_epoch?: string;
  installed_version?: string;
  /** 当前探测版本；未知为 null，绝不用安装版本冒充。 */
  current_version?: string | null;
  capability_evidence?: Record<string, CapabilityEvidence>;
}

export interface ObservationFeedCursor {
  epoch: string;
  revision: string;
  gap: boolean;
  /** watcher 在该水位之后观察到实例换代；只约束显示，不授予任何操作权。 */
  invalidated_panes?: string[];
}

export interface ObservationFeedInstance {
  pane_id: string;
  agent_id: string;
  generation: string | null;
  session_id?: string;
  projection: AgentStateProjection | null;
  automation_scope?: AutomationScope;
}

export interface ObservationFeedSnapshot extends ObservationFeedCursor {
  value: { initialized: boolean; instances: ObservationFeedInstance[] };
}
export interface ObservationStatus {
  targets?: { target_id: string; config_location: string }[];
  installation: ObservationInstallStatus;
  instances: ObservationInstance[];
  /** 安装层事实：没有实例时详情仍可展示安装版本与能力矩阵。 */
  installed_version?: string;
  current_version?: string | null;
  unbound_events: number;
  /** 只读计数：兼容性 epoch / 局部能力拒绝，与未关联事件分开。 */
  compatibility_rejected_events?: number;
  capability_rejected_events?: number;
  /** 持久 needs_reconcile 重试耗尽 / 迟到作废的零正文诊断计数。 */
  reconcile_retry_exhausted_events?: number;
  reconcile_retry_stale_events?: number;
  channel_available: boolean;
  post_install_result?: { operation_id: string; target_id: string | null; success: boolean; reason_code: string | null } | null;
}
export const agentsObservationGet = (agentId: string, targetId?: string) => invoke<ObservationStatus>("agents_observation_get", { agentId, ...(targetId ? { targetId } : {}) });
export const agentsObservationCheck = (agentId: string, targetId?: string) => invoke<ObservationStatus>("agents_observation_check", { agentId, ...(targetId ? { targetId } : {}) });
export function changeAgentObservation(action: "enable" | "repair" | "disable", status: ObservationInstallStatus): Promise<ObservationStatus> {
  return invoke(`agents_observation_${action}`, { agentId: status.agent_id, targetId: status.target_id, expectedRevision: status.revision });
}
export function resumeAutomaticContinuation(instance: ObservationInstance): Promise<void> {
  const scope = instance.automation_scope;
  if (!scope) return Promise.reject(new Error("observation_scope_missing"));
  cancelAgentRuntimeConfigForInstance(instance.tab_id, instance.agent_id, instance.generation);
  return invoke("agent_automatic_continuation_resume", { scopeId: scope.scope_id, expectedRevision: scope.revision, tabId: instance.tab_id, expectedGeneration: instance.generation });
}

export const agentsObservationSnapshot = () => invoke<ObservationInstance[]>("agents_observation_snapshot");
export const agentsObservationFeedSnapshot = () => invoke<ObservationFeedSnapshot | null>("agents_observation_feed_snapshot");
