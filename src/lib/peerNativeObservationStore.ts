import type {
  CapabilityEvidence,
  NativeObservation,
  ProjectionConfidence,
  ProjectionEvidenceHealth,
  ProjectionSource,
  ProjectedActivity,
  ProjectedTurn,
} from "./agentObservation";

/** 来源设备与代际绑定的只读摘要；不进入任务、权限或自动续接状态。 */
export interface PeerNativeObservation {
  activity: NativeObservation["activity"];
  last_turn_observation: NativeObservation["last_turn_observation"];
  observation_health: NativeObservation["observation_health"];
  pending_permission_count: number;
  pending_input_count: number;
  background_count: number;
  background_completeness: NativeObservation["background_completeness"];
  observed_at_ms: number | null;
}
/** 统一投影最小摘要（Task 6）：只含枚举、有界计数、来源 / 置信度 /
 *  健康与逐能力证据；不含 runtime 值、identity / writer_epoch / 正文。 */
export interface PeerStateProjection {
  activity: ProjectedActivity;
  turn: ProjectedTurn;
  pending_permission_count: number;
  pending_input_count: number;
  pending_permission_state: "reported_pending" | "confirmed_pending" | "resolved" | "unknown";
  pending_input_state: "reported_pending" | "confirmed_pending" | "resolved" | "unknown";
  pending_conflict: boolean;
  background_count: number;
  background_completeness: "unknown" | "partial" | "snapshot";
  background_health: ProjectionEvidenceHealth;
  compatibility_state?: "stable" | "checking" | "conflict";
  /** 十进制字符串（u64 epoch 不经 JS Number 往返）。 */
  compatibility_epoch?: string;
  capability_evidence?: Record<string, CapabilityEvidence>;
  channel_screen: ProjectionEvidenceHealth;
  channel_native_hook: ProjectionEvidenceHealth;
  activity_source: ProjectionSource | null;
  activity_confidence: ProjectionConfidence | null;
  activity_health: ProjectionEvidenceHealth;
  activity_conflict: boolean;
  activity_observed_at_ms: number | null;
}
interface Entry {
  device: string;
  pane: string;
  agent: string;
  generation: string;
  native?: PeerNativeObservation;
  state?: PeerStateProjection;
  nativeReceivedAt: number;
  stateReceivedAt: number;
}
const entries = new Map<string, Entry>();
const subscribers = new Set<() => void>();
let revision = 0;
let timer: ReturnType<typeof setInterval> | undefined;
const keyFor = (device: string, pane: string) => JSON.stringify([device, pane]);
const emit = () => { revision += 1; subscribers.forEach(fn => fn()); };
const member = <T extends string>(value: unknown, choices: readonly T[]): value is T => typeof value === "string" && choices.includes(value as T);
function narrow(value: unknown): PeerNativeObservation | undefined {
  if (!value || typeof value !== "object") return undefined;
  const v = value as Record<string, unknown>;
  if (!member(v.activity, ["unknown", "running", "waiting_permission", "waiting_input", "retrying", "idle"] as const)
    || !member(v.last_turn_observation, ["unknown", "stop_candidate", "ended_reported", "interrupted_reported", "failed_reported"] as const)
    || !member(v.observation_health, ["awaiting_event", "observed", "stale", "degraded", "unbound"] as const)
    || !member(v.background_completeness, ["unknown", "partial", "snapshot"] as const)) return undefined;
  const count = (n: unknown): n is number => typeof n === "number" && Number.isInteger(n) && n >= 0 && n <= 128;
  if (!count(v.pending_permission_count) || !count(v.pending_input_count) || !count(v.background_count)) return undefined;
  if (v.observed_at_ms !== null && (typeof v.observed_at_ms !== "number" || !Number.isSafeInteger(v.observed_at_ms) || v.observed_at_ms < 0)) return undefined;
  return {
    activity: v.activity, last_turn_observation: v.last_turn_observation, observation_health: v.observation_health,
    pending_permission_count: v.pending_permission_count, pending_input_count: v.pending_input_count, background_count: v.background_count,
    background_completeness: v.background_completeness, observed_at_ms: v.observed_at_ms as number | null,
  };
}
const CAPABILITY_KEYS = ["start", "tools", "permission_request", "permission_resolution", "input_request", "interruption", "turn_failure", "turn_end", "stop_candidate", "background", "heartbeat"] as const;
const CAPABILITY_REASONS = ["unsupported", "invalid_identifier", "invalid_payload", "too_large", "rejected"] as const;
/** 逐能力证据窄化：11 键闭集 + 行状态闭集 + 安全整数时间戳 + 固定短码
 *  reason_code。未知键 / 畸形行只被丢弃，不毒化其余合法行。 */
function narrowCapabilityEvidence(value: unknown): Record<string, CapabilityEvidence> | undefined {
  if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
  const out: Record<string, CapabilityEvidence> = {};
  for (const [key, row] of Object.entries(value)) {
    if (!(CAPABILITY_KEYS as readonly string[]).includes(key)) continue;
    if (!row || typeof row !== "object" || Array.isArray(row)) continue;
    const r = row as Record<string, unknown>;
    if (!member(r.state, ["unverified", "observed", "degraded", "unsupported"] as const)) continue;
    if (r.last_observed_at_ms !== null
      && (typeof r.last_observed_at_ms !== "number" || !Number.isSafeInteger(r.last_observed_at_ms) || r.last_observed_at_ms < 0)) continue;
    if (r.reason_code !== undefined && !member(r.reason_code, CAPABILITY_REASONS)) continue;
    out[key] = {
      state: r.state,
      last_observed_at_ms: r.last_observed_at_ms as number | null,
      ...(r.reason_code !== undefined ? { reason_code: r.reason_code } : {}),
    };
  }
  return Object.keys(out).length ? out : undefined;
}
/** 统一投影窄摘要窄化：闭集枚举 + 0..=128 计数 + 安全整数时间戳；
 *  未知多余字段（runtime / identity / writer_epoch / 正文）一律丢弃。 */
function narrowState(value: unknown): PeerStateProjection | undefined {
  if (!value || typeof value !== "object") return undefined;
  const v = value as Record<string, unknown>;
  if (!member(v.activity, ["active", "idle_candidate", "waiting_permission", "waiting_input", "retrying", "running", "unknown", "conflict"] as const)
    || !member(v.turn, ["submitted", "running", "stop_candidate", "ended_reported", "interrupted_reported", "failed_reported", "unknown"] as const)
    || !member(v.background_completeness, ["unknown", "partial", "snapshot"] as const)
    || !member(v.background_health, ["fresh", "stale", "degraded", "unknown"] as const)
    || !member(v.channel_screen, ["fresh", "stale", "degraded", "unknown"] as const)
    || !member(v.channel_native_hook, ["fresh", "stale", "degraded", "unknown"] as const)
    || !member(v.activity_health, ["fresh", "stale", "degraded", "unknown"] as const)
    || !member(v.pending_permission_state, ["reported_pending", "confirmed_pending", "resolved", "unknown"] as const)
    || !member(v.pending_input_state, ["reported_pending", "confirmed_pending", "resolved", "unknown"] as const)
    || typeof v.pending_conflict !== "boolean" || typeof v.activity_conflict !== "boolean") return undefined;
  const count = (n: unknown): n is number => typeof n === "number" && Number.isInteger(n) && n >= 0 && n <= 128;
  if (!count(v.pending_permission_count) || !count(v.pending_input_count) || !count(v.background_count)) return undefined;
  const stamp = (n: unknown): n is number | null => n === null || (typeof n === "number" && Number.isSafeInteger(n) && n >= 0);
  if (!stamp(v.activity_observed_at_ms)) return undefined;
  const source: ProjectionSource | null = member(v.activity_source, ["os_process", "screen", "native_hook", "verified_runtime", "model_library"] as const) ? v.activity_source : null;
  const confidence: ProjectionConfidence | null = member(v.activity_confidence, ["observed", "inferred", "verified", "declared"] as const) ? v.activity_confidence : null;
  if (v.compatibility_state !== undefined && !member(v.compatibility_state, ["stable", "checking", "conflict"] as const)) return undefined;
  if (v.compatibility_epoch !== undefined
    && (typeof v.compatibility_epoch !== "string" || !/^[0-9]{1,20}$/.test(v.compatibility_epoch))) return undefined;
  const capabilityEvidence = narrowCapabilityEvidence(v.capability_evidence);
  return {
    activity: v.activity, turn: v.turn,
    pending_permission_count: v.pending_permission_count, pending_input_count: v.pending_input_count,
    pending_permission_state: v.pending_permission_state, pending_input_state: v.pending_input_state,
    pending_conflict: v.pending_conflict,
    background_count: v.background_count, background_completeness: v.background_completeness,
    background_health: v.background_health,
    ...(v.compatibility_state !== undefined ? { compatibility_state: v.compatibility_state } : {}),
    ...(v.compatibility_epoch !== undefined ? { compatibility_epoch: v.compatibility_epoch } : {}),
    channel_screen: v.channel_screen, channel_native_hook: v.channel_native_hook,
    activity_source: source, activity_confidence: confidence,
    activity_health: v.activity_health, activity_conflict: v.activity_conflict,
    activity_observed_at_ms: v.activity_observed_at_ms,
    ...(capabilityEvidence ? { capability_evidence: capabilityEvidence } : {}),
  };
}
/** 两个可选投影共享同一条目：native 缺席不得抹掉屏幕摘要（反之亦然）；
 *  两半都空了才真正摘除条目。 */
function cleanup(key: string): void {
  const entry = entries.get(key);
  if (entry && !entry.native && !entry.state) { entries.delete(key); emit(); }
}
export function updatePeerNativeObservation(device: string, pane: string, agent: string, generation: string | undefined, schema: unknown, value: unknown): void {
  if (schema !== 1 || !generation || generation.length > 128) return;
  const key = keyFor(device, pane);
  const previous = entries.get(key);
  const next = narrow(value);
  if (!next) {
    // 形状不合法 → 只清 native 一半;屏幕摘要（如有）保留。
    if (previous?.native) { delete previous.native; emit(); }
    cleanup(key);
    return;
  }
  const sameInstance = previous?.agent === agent && previous?.generation === generation;
  const receivedAt = sameInstance && previous?.native?.observed_at_ms === next.observed_at_ms ? previous.nativeReceivedAt : Date.now();
  if (Date.now() - receivedAt > 30_000 && next.observation_health === "observed") { next.activity = "unknown"; next.observation_health = "stale"; }
  if (sameInstance && JSON.stringify(previous.native) === JSON.stringify(next)) return;
  if (!previous && entries.size >= 256) entries.delete(entries.keys().next().value!);
  const entry = previous ?? { device, pane, agent, generation, nativeReceivedAt: receivedAt, stateReceivedAt: Date.now() };
  if (!sameInstance) {
    // 实例换代：另一半摘要属于旧身份，绝不跨代际复用。
    delete entry.state;
  }
  entry.agent = agent;
  entry.generation = generation;
  entry.native = next;
  entry.nativeReceivedAt = receivedAt;
  entries.set(key, entry); emit();
}
/** 统一投影窄摘要入站（Task 6）：schema=1 + pane/agent/generation 精确匹配；
 *  30s 无刷新即过期（getter 判定），绝不把 unknown 当空闲。 */
export function updatePeerStateProjection(device: string, pane: string, agent: string, generation: string | undefined, schema: unknown, value: unknown): void {
  if (schema !== 1 || !generation || generation.length > 128) return;
  const key = keyFor(device, pane);
  const previous = entries.get(key);
  const next = narrowState(value);
  if (!next) {
    // 旧端帧缺屏幕投影 / 形状不合法 → 只清 state 一半;native 摘要保留。
    if (previous?.state) { delete previous.state; emit(); }
    cleanup(key);
    return;
  }
  const sameInstance = previous?.agent === agent && previous?.generation === generation;
  if (sameInstance) {
    // 相同投影心跳早退前先续期 stateReceivedAt，避免 30s 定时清理把持续在线的稳态实例误判过期。
    previous.stateReceivedAt = Date.now();
    if (JSON.stringify(previous.state) === JSON.stringify(next)) return;
  }
  if (!previous && entries.size >= 256) entries.delete(entries.keys().next().value!);
  const entry = previous ?? { device, pane, agent, generation, nativeReceivedAt: Date.now(), stateReceivedAt: Date.now() };
  if (!sameInstance) {
    // 实例换代：旧 native 摘要属于旧身份，绝不跨代际复用。
    delete entry.native;
  }
  entry.agent = agent;
  entry.generation = generation;
  entry.state = next;
  entry.stateReceivedAt = Date.now();
  entries.set(key, entry); emit();
}
export function peerNativeObservationFor(device: string, pane: string, agent: string, generation?: string): PeerNativeObservation | undefined {
  const entry = entries.get(keyFor(device, pane));
  return generation && entry?.generation === generation && entry.agent === agent ? entry.native : undefined;
}
export function peerStateProjectionFor(device: string, pane: string, agent: string, generation?: string): PeerStateProjection | undefined {
  const entry = entries.get(keyFor(device, pane));
  if (!generation || entry?.generation !== generation || entry.agent !== agent || !entry.state) return undefined;
  // 过期即不再展示：陈旧画面没有「当前」摘要，也不伪造空闲。
  if (Date.now() - entry.stateReceivedAt > 30_000) return undefined;
  return entry.state;
}
export function clearPeerNativeObservationInstance(device: string, pane: string): void { if (entries.delete(keyFor(device, pane))) emit(); }
export function clearPeerNativeObservationDevice(device: string): void {
  let changed = false;
  for (const [key, entry] of entries) if (entry.device === device) { entries.delete(key); changed = true; }
  if (changed) emit();
}
export function clearPeerNativeObservations(): void { if (entries.size) { entries.clear(); emit(); } }
export const peerNativeObservationVersion = () => revision;
export function subscribePeerNativeObservation(callback: () => void): () => void {
  subscribers.add(callback);
  if (!timer) startExpiryTimer();
  return () => { subscribers.delete(callback); if (!subscribers.size && timer) { clearInterval(timer); timer = undefined; } };
}
function startExpiryTimer(): void {
  timer = setInterval(() => {
    let changed = false;
    for (const [key, entry] of entries) {
      if (Date.now() - entry.nativeReceivedAt > 30_000 && entry.native?.observation_health === "observed") {
        entry.native = { ...entry.native, activity: "unknown", observation_health: "stale" };
        changed = true;
      }
      // 屏幕摘要半区过期即摘除并 notify:沉默对端不能挂着等待卡渲染;
      // native 半区不受影响,两半都空才真正摘条目。
      if (entry.state && Date.now() - entry.stateReceivedAt > 30_000) {
        delete entry.state;
        changed = true;
      }
      if (!entry.native && !entry.state) entries.delete(key);
    }
    if (changed) emit();
  }, 1_000);
}
