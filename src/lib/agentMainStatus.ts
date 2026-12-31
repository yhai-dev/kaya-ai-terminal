import type {
  AgentStateProjection,
  CapabilityEvidence,
  NativeObservation,
  ObservationInstance,
} from "./agentObservation";
import type { PeerNativeObservation, PeerStateProjection } from "./peerNativeObservationStore";

/** 单一 UI 主状态闭集；同一张卡只渲染其中一个。 */
export type AgentMainState =
  | "conflict"
  | "permission_confirmed"
  | "permission_reported"
  | "waiting_input"
  | "running"
  | "screen_active"
  | "idle_candidate"
  | "stop_candidate"
  | "ended"
  | "degraded"
  | "unknown";

export interface AgentMainStatus {
  state: AgentMainState;
  /** 统一投影；旧 wire 回退时为 undefined（详情不显示投影专属证据行）。 */
  projection: AgentStateProjection | undefined;
}

export function mainStateIsWaiting(state: AgentMainState | undefined): boolean {
  return state === "permission_confirmed" || state === "permission_reported" || state === "waiting_input";
}

/** 明确回合终局 / 收尾候选；只作详情，绝不派生第二个主状态。 */
export type AgentTurnOutcome = "stop_candidate" | "ended_reported" | "interrupted_reported" | "failed_reported";

const hasDegradedCapability = (evidence: Record<string, CapabilityEvidence> | undefined) =>
  !!evidence && Object.values(evidence).some((entry) => entry.state === "degraded");

/** 旧 wire 里只有 `observed` / `degraded` 算当前事实；stale / unbound / awaiting
 *  不得继续显示成「正在等待权限」。 */
const legacyHealthCurrent = (health: NativeObservation["observation_health"]) =>
  health === "observed" || health === "degraded";

const livePermission = (requests: NativeObservation["pending_requests"] | undefined) =>
  (requests ?? []).some(
    (request) =>
      request.kind === "permission" &&
      (request.state === "reported_pending" || request.state === "confirmed_pending"),
  );

const liveInput = (requests: NativeObservation["pending_requests"] | undefined) =>
  (requests ?? []).some(
    (request) =>
      request.kind === "input" &&
      (request.state === "reported_pending" || request.state === "confirmed_pending"),
  );

/**
 * 降级证据的统一次序：实例级证据 > 投影 compatibility 证据 > 旧 native 证据。
 * 主状态与设置页能力矩阵必须同源，不能一处看投影、一处看旧 wire。
 */
export const capabilityEvidenceFor = (instance: ObservationInstance): Record<string, CapabilityEvidence> | undefined =>
  instance.capability_evidence ?? instance.state_projection?.compatibility?.capabilities ?? instance.native_observation?.capability_evidence;

function projectedMainActivity(
  value: AgentStateProjection["activity"]["effective_value"],
  source: AgentStateProjection["activity"]["source"],
  health: AgentStateProjection["activity"]["health"],
): AgentMainState | undefined {
  if (source === "screen" && health !== "fresh") return;
  if (value === "running" || value === "retrying") return "running";
  if (value === "waiting_input") return "waiting_input";
  if (value === "active" && health === "fresh") return "screen_active";
  if (value === "idle_candidate") return "idle_candidate";
}

/**
 * 统一投影 → 单一主状态。优先级：
 * 冲突 > 权限确认（屏幕确认）> 权限上报（待确认）> 输入等待 >
 * 原生运行 > 屏幕活跃 > 空闲候选 > 收尾信号 > 收尾上报 >
 * 能力降级 > 未知。
 * `waiting_input` 可能是权限对话框：权限槽未解决时按权限请求展示，
 * 不冒出一个「通用输入等待」主状态。权限 / 输入主状态只看 pending
 * state：count 与 state 由同一仲裁写入，state 才是语义字段。
 * `stop_candidate` 只是收尾候选，绝不显示成「已收尾 / 完成」。
 */
export function mainStateForProjection(
  projection: AgentStateProjection,
  evidence?: Record<string, CapabilityEvidence>,
): AgentMainState {
  const { activity, pending, turn } = projection;
  if (activity.conflict || pending.conflict) return "conflict";
  if (pending.permission.state === "confirmed_pending") return "permission_confirmed";
  if (pending.permission.state === "reported_pending") return "permission_reported";
  if (pending.input.state === "confirmed_pending" || pending.input.state === "reported_pending") return "waiting_input";
  const currentActivity = projectedMainActivity(activity.effective_value, activity.source, activity.health);
  if (currentActivity) return currentActivity;
  if (turn === "stop_candidate") return "stop_candidate";
  if (turn === "ended_reported") return "ended";
  if (activity.health === "degraded" || hasDegradedCapability(evidence ?? projection.compatibility?.capabilities)) return "degraded";
  return "unknown";
}

/** 旧 `native_observation` 回退：旧 wire 没有屏幕 / 冲突语义，绝不伪造。
 *  stale / 未知健康度的旧请求不是「当前等待」，不得显示成活的权限请求。 */
export function mainStateForNative(native: NativeObservation): AgentMainState {
  const current = legacyHealthCurrent(native.observation_health);
  if (current && livePermission(native.pending_requests)) return "permission_reported";
  if (current && liveInput(native.pending_requests)) return "waiting_input";
  if (native.activity === "running" || native.activity === "retrying") return "running";
  if (native.activity === "waiting_input") return "waiting_input";
  if (native.activity === "idle") return "idle_candidate";
  if (native.last_turn_observation === "stop_candidate") return "stop_candidate";
  if (native.last_turn_observation === "ended_reported") return "ended";
  if (native.observation_health === "degraded" || hasDegradedCapability(native.capability_evidence)) return "degraded";
  return "unknown";
}

/**
 * 实例 → 单一主状态。schema=1 投影存在时只读投影（绝不与旧 native 并列两个
 * 「当前状态」）；缺投影时才回退旧 wire；两者都没有返回 undefined。
 */
export function mainStatusForInstance(instance: ObservationInstance): AgentMainStatus | undefined {
  const projection = instance.state_projection;
  const usable = instance.state_projection_schema === 1 && !!projection?.activity && !!projection?.pending;
  if (usable && projection) {
    return { state: mainStateForProjection(projection, capabilityEvidenceFor(instance)), projection };
  }
  if (instance.native_observation) {
    return { state: mainStateForNative(instance.native_observation), projection: undefined };
  }
  return undefined;
}

/**
 * 回合结果详情：终局 / 收尾候选仍要可见，但不得冒充第二个主状态。
 * 与主状态表达同一语义时省略（主状态已经说了「已收尾 / 收尾信号」）。
 * `interrupted_reported` / `failed_reported` 永不升级成主状态，因此始终返回。
 */
export function outcomeForTurn(
  turn: AgentStateProjection["turn"] | NativeObservation["last_turn_observation"] | undefined,
  state: AgentMainState,
): AgentTurnOutcome | undefined {
  if (turn === "interrupted_reported" || turn === "failed_reported") return turn;
  if (turn === "stop_candidate") return state === "stop_candidate" ? undefined : turn;
  if (turn === "ended_reported") return state === "ended" ? undefined : turn;
  return undefined;
}

// ─── 远端 peer 最小摘要 → 同一主状态闭集（Task 6）──────────────────────────
// 本机与远端 sidebar 渲染同一个主状态组件：peer 窄 DTO 走与
// mainStateForProjection / mainStateForNative 完全相同的优先级，绝不并列
// 两个「当前状态」，也不把 unknown 当空闲。

/** peer 统一投影窄摘要 → 单一主状态（优先级与本机投影逐条对齐）。 */
export function mainStateForPeerProjection(projection: PeerStateProjection): AgentMainState {
  if (projection.activity_conflict || projection.pending_conflict) return "conflict";
  if (projection.pending_permission_state === "confirmed_pending") return "permission_confirmed";
  if (projection.pending_permission_state === "reported_pending") return "permission_reported";
  if (projection.pending_input_state === "confirmed_pending" || projection.pending_input_state === "reported_pending") return "waiting_input";
  const currentActivity = projectedMainActivity(projection.activity, projection.activity_source, projection.activity_health);
  if (currentActivity) return currentActivity;
  if (projection.turn === "stop_candidate") return "stop_candidate";
  if (projection.turn === "ended_reported") return "ended";
  if (projection.activity_health === "degraded" || hasDegradedCapability(projection.capability_evidence)) return "degraded";
  return "unknown";
}

/** 旧 peer native 摘要回退：与 mainStateForNative 同优先级，不伪造屏幕语义。
 *  过期摘要里的计数不是当前等待。 */
export function mainStateForPeerNative(native: PeerNativeObservation): AgentMainState {
  const current = legacyHealthCurrent(native.observation_health);
  if (current && native.pending_permission_count > 0) return "permission_reported";
  if (current && native.pending_input_count > 0) return "waiting_input";
  if (native.activity === "running" || native.activity === "retrying") return "running";
  if (native.activity === "waiting_input") return "waiting_input";
  if (native.activity === "idle") return "idle_candidate";
  if (native.last_turn_observation === "stop_candidate") return "stop_candidate";
  if (native.last_turn_observation === "ended_reported") return "ended";
  if (native.observation_health === "degraded") return "degraded";
  return "unknown";
}

/**
 * 远端实例 → 单一主状态：schema=1 屏幕投影存在时只读它；缺投影才回退
 * 旧 native 摘要；两者都没有返回 undefined（不渲染，绝不当空闲）。
 */
export function mainStatusForPeer(
  state: PeerStateProjection | undefined,
  native: PeerNativeObservation | undefined,
): AgentMainStatus | undefined {
  if (state) return { state: mainStateForPeerProjection(state), projection: undefined };
  if (native) return { state: mainStateForPeerNative(native), projection: undefined };
  return undefined;
}
