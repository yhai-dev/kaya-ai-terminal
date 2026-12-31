// 跨机协同(device↔device peer v2)前端同步层。
//
// 消费 Rust 侧 `peer:frame` 事件桥(src-tauri/src/peer_tauri/，payload 镜像见
// src/lib/peer.ts 的 PeerFrameEvent)，按 frame.type 分派：
//
//   - hello / bye / incompatible_version → 设备列表缓存(模块级 Map + 订阅器)。
//     device 改名时同步更新 runningAgents 的 origin.deviceName 与 store.agentTarget。
//     bye / 播种即离线 / incompatible_version → 立即清理远程实例、原生观察、
//     失效绑定与待决跨机授权卡。
//   - agent_event → 映射为 TuiInteractionPayload(paneId 为 remote:<deviceId>:<paneId>)
//     调用 runningAgents.applyInteractionEvent，同步 access_mode / instance_number /
//     native_observation / state_projection。
//   - remote_grant_requested (direction === "local_exec") → B 端本地授权弹卡槽。
//   - grant_sync → A/B 双端授权决议与终态同步槽(由 peerGrants.ts 接线)。
//
// 未知 type / 形状不合法的帧一律 fail-closed 忽略不抛。

import {
  onPeerFrame,
  peerList,
  peerAgentSnapshot,
  type PeerAccessMode,
  type PeerErrorCode,
  type PeerFrameEvent,
  type PeerInfoV2,
} from "./peer";
import {
  AGENT_STATUS_FIELDS,
  applyInteractionEvent,
  getRunningAgent,
  listRunningAgents,
  narrowInstanceNumber,
  parseRemotePaneId,
  remotePaneId,
  removeRunningAgent,
  updateRemoteOriginDeviceName,
  type RemoteAgentOrigin,
} from "./runningAgents";
import { useStore } from "./store";
import type { AgentUiStatus, TuiInteractionPayload } from "./tauri";
import { isTerminalOnlyAgent } from "./antigravity";
import { peerDeviceDisplayName } from "./peerDeviceName";
import { handleInteractionEvent } from "./interactionNotices";
import {
  clearPeerNativeObservationDevice,
  clearPeerNativeObservationInstance,
  clearPeerNativeObservations,
  updatePeerNativeObservation,
  updatePeerStateProjection,
} from "./peerNativeObservationStore";

// ─── peer v2 帧的 TS 镜像(消费侧窄化;wire snake_case,字段见
//     crates/kaya-core/src/remote/peer_protocol.rs)─────────────────────────

export interface PeerHelloFrame {
  type: "hello";
  device_name: string;
  protocol_v: number;
  challenge_nonce?: string;
  ack_nonce?: string;
}

export interface PeerByeFrame {
  type: "bye";
  reason?: string;
}

export interface PeerIncompatibleVersionFrame {
  type: "incompatible_version";
  protocol_v: number;
  device_name?: string;
}

export interface PeerAgentEventFrame {
  type: "agent_event";
  pane_id: string;
  agent_id: string;
  generation: string;
  event_kind: string;
  access_mode: PeerAccessMode;
  instance_number?: number;
  excerpt?: string;
  cwd?: string;
  project?: string;
  repo_key?: string;
  git_branch?: string;
  options?: { key: string; label: string }[];
  waiting_token?: string;
  status?: AgentUiStatus;
  native_observation_schema?: number;
  native_observation?: unknown;
  state_projection_schema?: number;
  state_projection?: unknown;
}

export interface PeerRemoteGrantRequestedFrame {
  type: "remote_grant_requested";
  grant_id: string;
  device_id: string;
  device_name: string;
  pane_id: string;
  agent_id: string;
  generation: string;
  preview: string;
}

export interface PeerGrantSyncFrame {
  type: "grant_sync";
  grant_id: string;
  pane_id: string;
  agent_id: string;
  generation: string;
  action: "decision" | "resolved";
  approved?: boolean;
  status?: "approved" | "approved_and_executed" | "denied" | "expired" | "write_failed";
  code?: PeerErrorCode;
}

// ─── 单槽钩子(由 peerGrants.ts 注册，避免 setup 链静态依赖环)────────────────

type RemoteGrantRequestHandler = (
  frame: PeerRemoteGrantRequestedFrame,
  event: PeerFrameEvent,
) => void;
type GrantSyncHandler = (frame: PeerGrantSyncFrame, event: PeerFrameEvent) => void;
type DeviceOfflineHandler = (deviceId: string) => void;

let remoteGrantRequestHandler: RemoteGrantRequestHandler | null = null;
let grantSyncHandler: GrantSyncHandler | null = null;
let deviceOfflineHandler: DeviceOfflineHandler | null = null;
const liveAgentEventListeners = new Set<(evt: TuiInteractionPayload) => void>();
const remotePaneExitListeners = new Set<(paneId: string) => void>();

/** 注册 B 端本地执行授权弹卡回调。返回注销函数。 */
export function onPeerGrantRequest(cb: RemoteGrantRequestHandler): () => void {
  remoteGrantRequestHandler = cb;
  return () => {
    if (remoteGrantRequestHandler === cb) remoteGrantRequestHandler = null;
  };
}

/** 注册 peer grant_sync 回调。返回注销函数。 */
export function onPeerGrantSync(cb: GrantSyncHandler): () => void {
  grantSyncHandler = cb;
  return () => {
    if (grantSyncHandler === cb) grantSyncHandler = null;
  };
}

/** 注册设备离线回调(清理待决跨机授权卡)。返回注销函数。 */
export function onPeerDeviceOffline(cb: DeviceOfflineHandler): () => void {
  deviceOfflineHandler = cb;
  return () => {
    if (deviceOfflineHandler === cb) deviceOfflineHandler = null;
  };
}

/** 注册实时远程 Agent 交互事件监听(供 codingReports / handoffDispatch 消费)。 */
export function onPeerLiveAgentEvent(cb: (evt: TuiInteractionPayload) => void): () => void {
  liveAgentEventListeners.add(cb);
  return () => {
    liveAgentEventListeners.delete(cb);
  };
}

function emitLiveAgentEvent(evt: TuiInteractionPayload): void {
  for (const listener of liveAgentEventListeners) {
    try {
      listener(evt);
    } catch (err) {
      console.error("[peerSync] live agent listener error:", err);
    }
  }
}

/** 注册远程 pane 退出/换代清理回调（供 handoffDispatch 消费，不触发 codingReports）。 */
export function onPeerRemotePaneExit(cb: (paneId: string) => void): () => void {
  remotePaneExitListeners.add(cb);
  return () => {
    remotePaneExitListeners.delete(cb);
  };
}

function emitRemotePaneExit(paneId: string): void {
  for (const listener of remotePaneExitListeners) {
    try {
      listener(paneId);
    } catch (err) {
      console.error("[peerSync] remote pane exit listener error:", err);
    }
  }
}

// ─── 设备列表缓存(模块级 Map + 订阅器)──────────────────────────────────────

const devices = new Map<string, PeerInfoV2>();
const offlineDevices = new Set<string>();

interface AgentStreamState {
  id: string;
  seq: bigint;
  open: boolean;
  retired: string[]; // FIFO LRU，最多保留 RETIRED_LIMIT 个已退休 stream_id
}

const agentStreams = new Map<string, AgentStreamState>();
const STREAM_LIMIT = 256;
const RETIRED_LIMIT = 64;

interface ProjectionClock {
  epoch: string;
  revision: bigint;
}
let projectionClock: ProjectionClock | undefined;
let lastProjectionReset: ProjectionClock | undefined;
const deviceProjectionStamps = new Map<string, ProjectionClock>();
let epochChangedHandler: (() => void) | null = null;
let helloRecoveryHandler: (() => void) | null = null;
let postExhaustionRecoveryHandler: (() => void) | null = null;
let suppressRecoveryTriggers = false;

function rememberStream(deviceId: string, state: AgentStreamState): void {
  agentStreams.delete(deviceId);
  agentStreams.set(deviceId, state);
  while (agentStreams.size > STREAM_LIMIT) {
    const oldest = agentStreams.keys().next().value;
    if (oldest === undefined) break;
    agentStreams.delete(oldest);
  }
}

function pushRetired(retired: string[], streamId: string): string[] {
  const next = retired.filter((id) => id !== streamId);
  next.push(streamId);
  while (next.length > RETIRED_LIMIT) {
    next.shift();
  }
  return next;
}

function projectionStamp(frame: Record<string, unknown>): ProjectionClock | undefined {
  const epoch = frame.projection_epoch;
  const raw = frame.projection_revision;
  if (
    typeof epoch !== "string" ||
    !/^[A-Za-z0-9_-]{1,64}$/.test(epoch) ||
    typeof raw !== "string" ||
    !/^(0|[1-9][0-9]{0,19})$/.test(raw)
  ) {
    return undefined;
  }
  const revision = BigInt(raw);
  return revision <= 18446744073709551615n ? { epoch, revision } : undefined;
}

function isStreamLifecycleFrame(frame: Record<string, unknown>): boolean {
  const t = String(frame.type);
  return t === "hello" || t === "bye" || t === "agent_event";
}

function isProjectionFrame(frame: Record<string, unknown>): boolean {
  return isStreamLifecycleFrame(frame) || String(frame.type) === "incompatible_version";
}

function isCriticalLifecycleFrame(frame: Record<string, unknown>): boolean {
  const t = String(frame.type);
  if (t === "bye" || t === "incompatible_version") return true;
  if (t === "agent_event") {
    return frame.event_kind === "exited" || frame.event_kind === "agent_exited";
  }
  return false;
}

function compactDisplayBuffer(buffer: PeerFrameEvent[]): PeerFrameEvent[] {
  const latestHelloByDevice = new Map<string, number>();
  const criticalIndices: number[] = [];
  for (let i = 0; i < buffer.length; i++) {
    const ev = buffer[i]!;
    if (isCriticalLifecycleFrame(ev.frame)) {
      criticalIndices.push(i);
    } else if (ev.frame?.type === "hello" && typeof ev.from_device_id === "string") {
      const prevIdx = latestHelloByDevice.get(ev.from_device_id);
      if (prevIdx === undefined) {
        latestHelloByDevice.set(ev.from_device_id, i);
      } else {
        const prevStamp = projectionStamp(buffer[prevIdx]!.frame);
        const curStamp = projectionStamp(ev.frame);
        if (
          !prevStamp ||
          !curStamp ||
          prevStamp.epoch !== curStamp.epoch ||
          curStamp.revision >= prevStamp.revision
        ) {
          latestHelloByDevice.set(ev.from_device_id, i);
        }
      }
    }
  }
  const kept = new Set<number>();
  // 从新到旧保留关键生命周期帧；若同设备在缓冲中存在最新 hello，
  // 在有界上限内成对保留，确保换流后的 agent_exited / bye 在 retry_needed 排空时不被 acceptAgentStream 拒收。
  for (let k = criticalIndices.length - 1; k >= 0; k--) {
    if (kept.size >= DISPLAY_BUFFER_CRITICAL_LIMIT) break;
    const idx = criticalIndices[k]!;
    const devId = buffer[idx]!.from_device_id;
    const helloIdx = typeof devId === "string" ? latestHelloByDevice.get(devId) : undefined;
    if (helloIdx !== undefined && !kept.has(helloIdx)) {
      if (kept.size + 2 > DISPLAY_BUFFER_CRITICAL_LIMIT) continue;
      kept.add(helloIdx);
    }
    kept.add(idx);
  }
  if (kept.size < DISPLAY_BUFFER_CRITICAL_LIMIT) {
    const remainingHellos = Array.from(latestHelloByDevice.values())
      .filter((idx) => !kept.has(idx))
      .sort((a, b) => b - a);
    for (const helloIdx of remainingHellos) {
      if (kept.size >= DISPLAY_BUFFER_CRITICAL_LIMIT) break;
      kept.add(helloIdx);
    }
  }
  return Array.from(kept)
    .sort((a, b) => a - b)
    .map((idx) => buffer[idx]!);
}

function validateProjectionFrame(frame: Record<string, unknown>): boolean {
  if (!isProjectionFrame(frame)) return true;
  const stamp = projectionStamp(frame);
  if (!stamp) {
    return (
      !projectionClock &&
      frame.projection_epoch === undefined &&
      frame.projection_revision === undefined
    );
  }
  if (projectionClock) {
    if (stamp.epoch !== projectionClock.epoch) {
      // projection_epoch 变更时触发受控重拉自愈，由权威快照重新建立新纪元。
      if (!suppressRecoveryTriggers) epochChangedHandler?.();
      return false;
    }
    if (stamp.revision <= projectionClock.revision) return false;
  }
  return true;
}

function commitProjectionFrame(deviceId: string, frame: Record<string, unknown>): void {
  if (!isProjectionFrame(frame)) return;
  const stamp = projectionStamp(frame);
  if (stamp) {
    projectionClock = stamp;
    deviceProjectionStamps.set(deviceId, stamp);
  }
}

function isUnseededStreamForAgentEvent(
  deviceId: string,
  frame: Record<string, unknown>,
): boolean {
  const id = frame.stream_id;
  if (typeof id !== "string") return false;
  const current = agentStreams.get(deviceId);
  if (!current) return true;
  return current.id !== id && !current.retired.includes(id);
}

function isValidLiveAgentEventFrame(
  deviceId: string,
  frame: Record<string, unknown>,
): boolean {
  if (frame.type !== "agent_event") return false;
  if (offlineDevices.has(deviceId)) return false;
  if (devices.get(deviceId)?.incompatible_version) return false;
  if (
    typeof frame.pane_id !== "string" ||
    frame.pane_id.length === 0 ||
    typeof frame.agent_id !== "string" ||
    frame.agent_id.length === 0 ||
    typeof frame.event_kind !== "string"
  ) {
    return false;
  }
  if (isTerminalOnlyAgent(frame.agent_id)) return false;
  const eventKind = mapPeerEventKind(frame.event_kind);
  if (!eventKind) return false;
  const accessMode = narrowAccessMode(frame.access_mode);
  if (eventKind !== "agent_exited" && accessMode !== "observe" && accessMode !== "control") {
    return false;
  }
  if (
    eventKind !== "agent_exited" &&
    (typeof frame.generation !== "string" || frame.generation.length === 0)
  ) {
    return false;
  }
  const id = frame.stream_id;
  const seq = frame.stream_seq;
  if (
    typeof id !== "string" ||
    !/^[A-Za-z0-9_-]{1,64}$/.test(id) ||
    typeof seq !== "string" ||
    !/^[1-9][0-9]{0,19}$/.test(seq)
  ) {
    return false;
  }
  return BigInt(seq) <= 18446744073709551615n;
}

function acceptAgentStream(deviceId: string, frame: Record<string, unknown>): boolean {
  if (!isStreamLifecycleFrame(frame)) return true;
  const frameType = String(frame.type);
  const current = agentStreams.get(deviceId);
  const id = frame.stream_id;
  const seq = frame.stream_seq;
  if (id === undefined && seq === undefined) {
    if (frame.synthetic_presence === true) {
      if (frameType === "bye" && current) current.open = false;
      return true;
    }
    if (
      frameType === "hello" &&
      (frame.incompatible_version === true ||
        (typeof frame.protocol_v === "number" && frame.protocol_v !== 2))
    ) {
      agentStreams.delete(deviceId);
      return true;
    }
    return current === undefined;
  }
  if (
    typeof id !== "string" ||
    !/^[A-Za-z0-9_-]{1,64}$/.test(id) ||
    typeof seq !== "string" ||
    !/^[1-9][0-9]{0,19}$/.test(seq)
  ) {
    return false;
  }
  const sequence = BigInt(seq);
  if (sequence > 18446744073709551615n) return false;
  if (!current) {
    if (frameType !== "hello") return false;
    rememberStream(deviceId, { id, seq: sequence, open: true, retired: [] });
    return true;
  }
  if (current.id !== id) {
    if (frameType !== "hello" || current.retired.includes(id)) return false;
    const retired = pushRetired(current.retired, current.id);
    rememberStream(deviceId, { id, seq: sequence, open: true, retired });
    dropRemoteInstances(deviceId);
    return true;
  }
  if (sequence <= current.seq || (frameType !== "hello" && !current.open)) return false;
  current.seq = sequence;
  if (frameType === "hello") current.open = true;
  if (frameType === "bye") current.open = false;
  rememberStream(deviceId, current);
  return true;
}

/** 本机只读 IPC 的权威基线；用退休证明与序号比较，而非真实帧到达先后。 */
function adoptSnapshotStream(
  deviceId: string,
  frame: Record<string, unknown>,
  touched: boolean,
): boolean {
  const frameType = String(frame.type);
  const current = agentStreams.get(deviceId);
  const id = frame.stream_id;
  const rawSeq = frame.stream_seq;
  if (id === undefined && rawSeq === undefined) return current === undefined && !touched;
  if (
    typeof id !== "string" ||
    !/^[A-Za-z0-9_-]{1,64}$/.test(id) ||
    typeof rawSeq !== "string" ||
    !/^[1-9][0-9]{0,19}$/.test(rawSeq)
  ) {
    return false;
  }
  const seq = BigInt(rawSeq);
  if (seq > 18446744073709551615n) return false;
  const retired = frame.retired_stream_ids ?? [];
  if (
    !Array.isArray(retired) ||
    retired.some(
      (old: unknown) =>
        typeof old !== "string" || !/^[A-Za-z0-9_-]{1,64}$/.test(old) || old === id,
    )
  ) {
    return false;
  }
  const open = frameType !== "bye";
  if (current) {
    if (current.id === id) {
      if (seq < current.seq || (touched && seq === current.seq && !current.open && open)) {
        return false;
      }
    } else if (current.retired.includes(id) || (touched && !retired.includes(current.id))) {
      return false;
    }
  }
  let merged = [...(current?.retired ?? [])];
  for (const r of retired) {
    if (typeof r === "string") merged = pushRetired(merged, r);
  }
  if (current && current.id !== id) merged = pushRetired(merged, current.id);
  if (current && current.id !== id) dropRemoteInstances(deviceId);
  rememberStream(deviceId, { id, seq, open, retired: merged });
  return true;
}

let deviceEpoch = 0;
let agentEventEpoch = 0;
const deviceSubscribers = new Set<() => void>();
let deviceVersion = 0;
export const peerDevicesVersion = (): number => deviceVersion;

export function subscribePeerDevices(fn: () => void): () => void {
  deviceSubscribers.add(fn);
  return () => {
    deviceSubscribers.delete(fn);
  };
}

function notifyDevices(): void {
  deviceVersion += 1;
  for (const fn of Array.from(deviceSubscribers)) fn();
}

export function listPeerDevices(): PeerInfoV2[] {
  return Array.from(devices.values()).map((d) => ({ ...d }));
}

export function peerDeviceLabel(deviceId: string, fallback?: string): string {
  return devices.get(deviceId)?.device_name ?? fallback ?? deviceId;
}

/** 仅测试用:直接播种设备缓存。 */
export function __seedPeerDeviceForTest(info: PeerInfoV2): void {
  upsertDevice(info);
}

function upsertDevice(info: PeerInfoV2): void {
  const displayName = peerDeviceDisplayName(info.device_name, info.device_id);
  devices.set(info.device_id, {
    ...info,
    device_name: displayName,
  });
  updateRemoteOriginDeviceName(info.device_id, displayName);
  const st = useStore.getState();
  if (st.agentTarget?.deviceId === info.device_id && st.agentTarget.deviceName !== displayName) {
    st.setAgentTarget({ ...st.agentTarget, deviceName: displayName });
  }
  if (info.online) {
    offlineDevices.delete(info.device_id);
    if (offlineDevices.size === 0 && deviceRefreshTimer) {
      clearTimeout(deviceRefreshTimer);
      deviceRefreshTimer = null;
    }
  } else {
    offlineDevices.add(info.device_id);
  }
  notifyDevices();
}

function markDeviceOffline(deviceId: string): void {
  deviceEpoch += 1;
  offlineDevices.add(deviceId);
  const cur = devices.get(deviceId);
  if (cur && cur.online) {
    devices.set(deviceId, { ...cur, online: false });
    notifyDevices();
  }
  scheduleDeviceRefresh();
}

const PEER_LIST_REFRESH_MS = 3000;
const PEER_LIST_REFRESH_MAX_MS = 30_000;
const PEER_LIST_REFRESH_MAX_ATTEMPTS = 5;
let deviceRefreshTimer: ReturnType<typeof setTimeout> | null = null;
let deviceRefreshDelay = PEER_LIST_REFRESH_MS;
let deviceRefreshAttempts = 0;
let deviceRefreshGeneration = 0;

function scheduleDeviceRefresh(): void {
  deviceRefreshDelay = PEER_LIST_REFRESH_MS;
  deviceRefreshAttempts = 0;
  if (deviceRefreshTimer) clearTimeout(deviceRefreshTimer);
  deviceRefreshTimer = null;
  armDeviceRefresh();
}

function armDeviceRefresh(): void {
  if (deviceRefreshTimer) return;
  const delay = deviceRefreshDelay;
  const generation = deviceRefreshGeneration;
  deviceRefreshTimer = setTimeout(() => {
    deviceRefreshTimer = null;
    const epoch = deviceEpoch;
    void peerList()
      .then((list) => {
        if (generation !== deviceRefreshGeneration) return false;
        if (epoch !== deviceEpoch) return false;
        if (!Array.isArray(list)) return true;
        for (const p of list) {
          if (!p.online) continue;
          upsertDevice(p);
        }
        return true;
      })
      .catch(() => true)
      .then((attempted) => {
        if (!attempted || generation !== deviceRefreshGeneration) return;
        if (offlineDevices.size === 0) return;
        deviceRefreshAttempts += 1;
        if (deviceRefreshAttempts >= PEER_LIST_REFRESH_MAX_ATTEMPTS) return;
        deviceRefreshDelay = Math.min(
          deviceRefreshDelay * 2,
          PEER_LIST_REFRESH_MAX_MS,
        );
        armDeviceRefresh();
      });
  }, delay);
}

function clearAgentTarget(): void {
  const st = useStore.getState();
  st.setAgentTarget(null);
  st.setPendingAgentTargetNote(null);
}

/** 摘除某台设备的全部远程运行中实例并通知关联清理(bye / 播种即离线 / 版本不兼容 / 换流 / 换纪元)。 */
function dropRemoteInstances(deviceId: string): void {
  clearPeerNativeObservationDevice(deviceId);
  const target = useStore.getState().agentTarget;
  if (
    target &&
    (target.deviceId === deviceId || parseRemotePaneId(target.tabId)?.deviceId === deviceId)
  ) {
    clearAgentTarget();
  }
  for (const a of listRunningAgents()) {
    if (a.origin?.deviceId !== deviceId) continue;
    handleInteractionEvent({
      kind: "agent_exited",
      tab_id: a.paneId,
      agent_id: a.agentId,
      excerpt: "",
    });
    emitRemotePaneExit(a.paneId);
    removeRunningAgent(a.paneId);
    void useStore.getState().unpinAgentTodoPane(a.paneId);
  }
  deviceOfflineHandler?.(deviceId);
}

// ─── agent_event → runningAgents ────────────────────────────────────────────

function mapPeerEventKind(raw: string): TuiInteractionPayload["kind"] | null {
  switch (raw) {
    case "appeared":
    case "agent_appeared":
      return "agent_appeared";
    case "exited":
    case "agent_exited":
      return "agent_exited";
    case "waiting":
    case "resolved":
    case "idle":
    case "busy":
    case "status_update":
      return raw;
    default:
      return null;
  }
}

function narrowAccessMode(value: unknown): PeerAccessMode | undefined {
  if (value === "observe" || value === "control" || value === "off") return value;
  return undefined;
}

function narrowStatus(value: unknown): AgentUiStatus | undefined {
  if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
  const raw = value as Record<string, unknown>;
  const status: AgentUiStatus = {};
  for (const key of AGENT_STATUS_FIELDS) {
    const field = raw[key];
    if (key === "context_pct") {
      if (typeof field === "number" && Number.isFinite(field)) status.context_pct = field;
    } else if (typeof field === "string") {
      status[key] = field;
    }
  }
  return AGENT_STATUS_FIELDS.some((key) => status[key] !== undefined) ? status : undefined;
}

function handleAgentEvent(
  fromDeviceId: string,
  frame: PeerAgentEventFrame,
  opts?: { isSeed?: boolean },
): void {
  if (
    typeof frame.pane_id !== "string" ||
    frame.pane_id.length === 0 ||
    typeof frame.agent_id !== "string" ||
    frame.agent_id.length === 0 ||
    typeof frame.event_kind !== "string"
  ) {
    return;
  }
  if (isTerminalOnlyAgent(frame.agent_id)) return;
  const eventKind = mapPeerEventKind(frame.event_kind);
  if (!eventKind) return;
  const accessMode = narrowAccessMode(frame.access_mode);
  if (eventKind !== "agent_exited" && accessMode !== "observe" && accessMode !== "control") {
    return;
  }
  if (offlineDevices.has(fromDeviceId)) return;
  if (devices.get(fromDeviceId)?.incompatible_version) return;

  const paneId = remotePaneId(fromDeviceId, frame.pane_id);
  const current = getRunningAgent(paneId);
  const generation =
    typeof frame.generation === "string" && frame.generation.length > 0
      ? frame.generation
      : undefined;
  if (eventKind !== "agent_exited" && !generation) return;

  if (current?.generation && generation !== current.generation) {
    if (eventKind !== "agent_appeared" && !opts?.isSeed) return;
    const prevExitedEvt: TuiInteractionPayload = {
      kind: "agent_exited",
      tab_id: paneId,
      agent_id: current.agentId,
      excerpt: "",
      options: [],
    };
    handleInteractionEvent(prevExitedEvt);
    if (!opts?.isSeed) emitLiveAgentEvent(prevExitedEvt);
    else emitRemotePaneExit(paneId);
    if (useStore.getState().agentTarget?.tabId === paneId) {
      clearAgentTarget();
    }
    clearPeerNativeObservationInstance(fromDeviceId, frame.pane_id);
    removeRunningAgent(paneId);
    void useStore.getState().unpinAgentTodoPane(paneId);
  }

  if (eventKind === "agent_exited") {
    clearPeerNativeObservationInstance(fromDeviceId, frame.pane_id);
  } else if (
    generation &&
    (opts?.isSeed || !current || current.generation === generation || eventKind === "agent_appeared")
  ) {
    // v2 帧直接承载 native_observation / state_projection（或显式 schema=1）；
    // reload 播种即使首帧非 appeared 且 current 为空也必须写入投影。
    updatePeerNativeObservation(
      fromDeviceId,
      frame.pane_id,
      frame.agent_id,
      generation,
      frame.native_observation_schema ?? 1,
      frame.native_observation,
    );
    updatePeerStateProjection(
      fromDeviceId,
      frame.pane_id,
      frame.agent_id,
      generation,
      frame.state_projection_schema ?? 1,
      frame.state_projection,
    );
  }

  const options =
    eventKind === "waiting" && Array.isArray(frame.options)
      ? frame.options
          .filter(
            (option) =>
              option &&
              /^[1-9]$/.test(option.key) &&
              typeof option.label === "string",
          )
          .slice(0, 9)
      : [];
  const origin: RemoteAgentOrigin = {
    deviceId: fromDeviceId,
    deviceName: devices.get(fromDeviceId)?.device_name ?? fromDeviceId,
  };
  applyInteractionEvent(
    {
      kind: eventKind,
      tab_id: paneId,
      agent_id: frame.agent_id,
      excerpt: typeof frame.excerpt === "string" ? frame.excerpt : "",
      options,
      status: narrowStatus(frame.status),
    },
    origin,
    {
      cwd: typeof frame.cwd === "string" ? frame.cwd : undefined,
      project: typeof frame.project === "string" ? frame.project : undefined,
      repoKey: typeof frame.repo_key === "string" ? frame.repo_key : undefined,
      gitBranch: typeof frame.git_branch === "string" ? frame.git_branch : undefined,
      generation,
      accessMode,
      instanceNumber: narrowInstanceNumber(frame.instance_number),
      ...(eventKind === "status_update"
        ? typeof frame.waiting_token === "string"
          ? { waitingToken: frame.waiting_token }
          : {}
        : eventKind === "waiting"
          ? {
              waitingToken:
                typeof frame.waiting_token === "string" ? frame.waiting_token : undefined,
            }
          : { waitingToken: undefined }),
    },
  );

  // 同步更新或清理绑定快照（改名 / instanceNumber 变更 / 换 Agent / 换代 / 退出 / 缺失 generation 或 deviceId）。
  const st = useStore.getState();
  const target = st.agentTarget;
  if (target?.tabId === paneId) {
    if (
      eventKind === "agent_exited" ||
      target.agentId !== frame.agent_id ||
      typeof target.generation !== "string" ||
      target.generation.length === 0 ||
      (generation && target.generation !== generation) ||
      target.deviceId !== fromDeviceId
    ) {
      clearAgentTarget();
    } else {
      const updated = getRunningAgent(paneId);
      if (
        updated &&
        (target.label !== updated.instanceId ||
          target.deviceName !== origin.deviceName)
      ) {
        st.setAgentTarget({
          ...target,
          label: updated.instanceId,
          deviceName: origin.deviceName,
        });
      }
    }
  }

  const interactionPayload: TuiInteractionPayload = {
    kind: eventKind,
    tab_id: paneId,
    agent_id: frame.agent_id,
    excerpt: typeof frame.excerpt === "string" ? frame.excerpt : "",
    options,
  };
  handleInteractionEvent(interactionPayload);
  if (!opts?.isSeed) {
    emitLiveAgentEvent(interactionPayload);
  } else if (eventKind === "agent_exited") {
    emitRemotePaneExit(paneId);
  }

  if (eventKind === "agent_exited") {
    void useStore.getState().unpinAgentTodoPane(paneId);
  }
}

// ─── 帧分派 ─────────────────────────────────────────────────────────────────

function handlePeerFrame(event: PeerFrameEvent): void {
  const frame = event.frame;
  if (!frame || typeof frame.type !== "string") return;
  if (frame.type === "projection_reset") {
    if (event.direction !== "local_exec" || event.from_device_id !== "") return;
    const stamp = projectionStamp(frame);
    if (!stamp || (lastProjectionReset?.epoch === stamp.epoch && lastProjectionReset.revision >= stamp.revision)) return;
    lastProjectionReset = stamp;
    // 清空后的新帧可能先抵达。保留更高水位的设备及绑定，避免把新实例当成退出处理。
    if (projectionClock?.epoch !== stamp.epoch || projectionClock.revision < stamp.revision) {
      projectionClock = stamp;
    }
    agentEventEpoch += 1;
    deviceEpoch += 1;
    deviceRefreshGeneration += 1;
    if (deviceRefreshTimer) clearTimeout(deviceRefreshTimer);
    deviceRefreshTimer = null;
    const discovered = new Set([
      ...devices.keys(), ...offlineDevices, ...agentStreams.keys(), ...deviceProjectionStamps.keys(),
    ]);
    for (const agent of listRunningAgents()) {
      if (agent.origin) discovered.add(agent.origin.deviceId);
    }
    for (const deviceId of discovered) {
      const current = deviceProjectionStamps.get(deviceId);
      if (current?.epoch === stamp.epoch && current.revision > stamp.revision) continue;
      dropRemoteInstances(deviceId);
      devices.delete(deviceId);
      offlineDevices.delete(deviceId);
      agentStreams.delete(deviceId);
      deviceProjectionStamps.delete(deviceId);
    }
    notifyDevices();
    epochChangedHandler?.();
    return;
  }
  if (!validateProjectionFrame(frame)) return;
  if (!acceptAgentStream(event.from_device_id, frame)) {
    if (
      !suppressRecoveryTriggers &&
      isUnseededStreamForAgentEvent(event.from_device_id, frame) &&
      isValidLiveAgentEventFrame(event.from_device_id, frame)
    ) {
      postExhaustionRecoveryHandler?.();
    }
    return;
  }
  commitProjectionFrame(event.from_device_id, frame);
  agentEventEpoch += 1;

  switch (frame.type) {
    case "hello": {
      const h = frame as unknown as PeerHelloFrame;
      if (typeof h.device_name !== "string" || typeof h.protocol_v !== "number") return;
      const incompatible =
        h.protocol_v !== 2 ||
        (frame as Record<string, unknown>).incompatible_version === true;
      upsertDevice({
        device_id: event.from_device_id,
        device_name: h.device_name,
        online: true,
        protocol_v: h.protocol_v,
        incompatible_version: incompatible,
        last_seen_ms: Date.now(),
      });
      if (incompatible) {
        deviceEpoch += 1;
        agentStreams.delete(event.from_device_id);
        dropRemoteInstances(event.from_device_id);
      } else if (!suppressRecoveryTriggers) {
        helloRecoveryHandler?.();
      }
      break;
    }
    case "incompatible_version": {
      const inc = frame as unknown as PeerIncompatibleVersionFrame;
      const existing = devices.get(event.from_device_id);
      deviceEpoch += 1;
      agentStreams.delete(event.from_device_id);
      upsertDevice({
        device_id: event.from_device_id,
        device_name:
          typeof inc.device_name === "string" && inc.device_name
            ? inc.device_name
            : existing?.device_name ?? event.from_device_id,
        online: true,
        protocol_v: typeof inc.protocol_v === "number" ? inc.protocol_v : null,
        incompatible_version: true,
        last_seen_ms: Date.now(),
      });
      dropRemoteInstances(event.from_device_id);
      break;
    }
    case "bye":
      markDeviceOffline(event.from_device_id);
      dropRemoteInstances(event.from_device_id);
      break;
    case "agent_event":
      handleAgentEvent(event.from_device_id, frame as unknown as PeerAgentEventFrame);
      break;
    case "remote_grant_requested":
      if (event.direction !== "local_exec" && offlineDevices.has(event.from_device_id)) {
        return;
      }
      remoteGrantRequestHandler?.(
        frame as unknown as PeerRemoteGrantRequestedFrame,
        event,
      );
      break;
    case "grant_sync":
      grantSyncHandler?.(frame as unknown as PeerGrantSyncFrame, event);
      break;
    default:
      break;
  }
}

// ─── init(App.tsx boot 挂载)─────────────────────────────────────────────────

const PEER_RECONCILE_BACKOFF_BASE_MS = 1_000;
const PEER_RECONCILE_BACKOFF_MAX_MS = 30_000;
const PEER_RECONCILE_MAX_BACKOFF_ATTEMPTS = 8;
let reconcileRetryTimer: ReturnType<typeof setTimeout> | null = null;
let reconcileBackoffAttempts = 0;
let reconcileGeneration = 0;

function clearReconcileRetryTimer(): void {
  if (reconcileRetryTimer) {
    clearTimeout(reconcileRetryTimer);
    reconcileRetryTimer = null;
  }
}

const DISPLAY_BUFFER_LIMIT = 4096;
const DISPLAY_BUFFER_CRITICAL_LIMIT = 512;

type SeedAgentsOutcome = "applied" | "noop" | "retry_needed";

export interface PeerSyncController {
  stop: () => void;
  ready: Promise<void>;
}

export function startPeerSync(): PeerSyncController {
  reconcileGeneration += 1;
  clearReconcileRetryTimer();
  reconcileBackoffAttempts = 0;
  const myReconcileGeneration = reconcileGeneration;

  let cancelled = false;
  let unlisten: (() => void) | null = null;
  let bufferingDisplay = true;
  let displayBuffer: PeerFrameEvent[] = [];
  let bufferRevision = 0;
  let realtimeDuringSnapshot = new Set<string>();
  let reseedInFlight = false;

  const isStaleSync = () => cancelled || myReconcileGeneration !== reconcileGeneration;

  const seedDevices = (retriesLeft: number): Promise<void> => {
    const epoch = deviceEpoch;
    return peerList()
      .then((list) => {
        if (isStaleSync()) return;
        if (epoch !== deviceEpoch) {
          if (retriesLeft > 0) return seedDevices(retriesLeft - 1);
          return;
        }
        if (!Array.isArray(list)) return;
        for (const p of list) {
          if (devices.get(p.device_id)?.online && !p.online) continue;
          upsertDevice(p);
          if (!p.online || p.incompatible_version) {
            dropRemoteInstances(p.device_id);
            if (!p.online) scheduleDeviceRefresh();
          }
        }
      })
      .catch(() => {});
  };

  const seedAgents = async (retriesLeft: number): Promise<SeedAgentsOutcome> => {
    const epoch = agentEventEpoch;
    const revision = bufferRevision;
    const touched = (realtimeDuringSnapshot = new Set<string>());
    try {
      const snapshot = await peerAgentSnapshot();
      if (isStaleSync()) return "noop";
      if (revision !== bufferRevision) {
        if (retriesLeft > 0) return seedAgents(retriesLeft - 1);
        return "retry_needed";
      }
      if (epoch !== agentEventEpoch) {
        if (retriesLeft > 0) return seedAgents(retriesLeft - 1);
        return "retry_needed";
      }
      if (!Array.isArray(snapshot)) return "noop";
      const watermarkEntries = snapshot.filter(
        (entry) => entry.frame?.type === "projection_watermark",
      );
      const watermark =
        watermarkEntries.length === 1
          ? projectionStamp(watermarkEntries[0].frame)
          : undefined;
      if (watermarkEntries.length > 0 && !watermark) return "noop";
      if (
        watermark &&
        projectionClock &&
        watermark.epoch === projectionClock.epoch &&
        watermark.revision < projectionClock.revision
      ) {
        return "noop";
      }
      if (!watermark && projectionClock) return "noop";
      if (watermark && projectionClock && watermark.epoch !== projectionClock.epoch) {
        for (const device of devices.keys()) dropRemoteInstances(device);
        agentStreams.clear();
      }
      const seededStreams = new Map<string, boolean>();
      const authoritativeDevices = new Set<string>();
      const snapshotAgents = new Map<
        string,
        { agentId: string; generation?: string }
      >();
      for (const entry of snapshot) {
        const frameType = entry.frame?.type;
        if (
          typeof entry.from_device_id !== "string" ||
          (frameType !== "hello" &&
            frameType !== "bye" &&
            frameType !== "agent_event" &&
            frameType !== "incompatible_version")
        ) {
          continue;
        }
        const isIncompatibleBaseline =
          frameType === "incompatible_version" ||
          (frameType === "hello" &&
            (entry.frame.incompatible_version === true ||
              (typeof entry.frame.protocol_v === "number" &&
                entry.frame.protocol_v !== 2)));
        if (isIncompatibleBaseline) {
          const hasStreamFields =
            entry.frame.stream_id !== undefined ||
            entry.frame.stream_seq !== undefined;
          if (hasStreamFields) {
            const adopted = adoptSnapshotStream(
              entry.from_device_id,
              entry.frame,
              touched.has(entry.from_device_id),
            );
            if (!adopted) {
              seededStreams.set(entry.from_device_id, false);
              continue;
            }
          }
          agentStreams.delete(entry.from_device_id);
          seededStreams.set(entry.from_device_id, false);
          const existing = devices.get(entry.from_device_id);
          upsertDevice({
            device_id: entry.from_device_id,
            device_name:
              typeof entry.frame.device_name === "string" && entry.frame.device_name
                ? entry.frame.device_name
                : existing?.device_name ?? entry.from_device_id,
            online: true,
            protocol_v:
              typeof entry.frame.protocol_v === "number"
                ? entry.frame.protocol_v
                : null,
            incompatible_version: true,
            last_seen_ms: Date.now(),
          });
          authoritativeDevices.add(entry.from_device_id);
          dropRemoteInstances(entry.from_device_id);
          continue;
        }
        const isStreamlessBye =
          frameType === "bye" &&
          entry.frame.stream_id === undefined &&
          entry.frame.stream_seq === undefined;
        if (isStreamlessBye) {
          if (!watermark && touched.has(entry.from_device_id)) {
            seededStreams.set(entry.from_device_id, false);
            continue;
          }
          agentStreams.delete(entry.from_device_id);
          seededStreams.set(entry.from_device_id, false);
          authoritativeDevices.add(entry.from_device_id);
          markDeviceOffline(entry.from_device_id);
          dropRemoteInstances(entry.from_device_id);
          continue;
        }
        const isBaseline = frameType === "hello" || frameType === "bye";
        if (!isBaseline && !devices.get(entry.from_device_id)?.online) continue;
        if (!seededStreams.has(entry.from_device_id)) {
          seededStreams.set(
            entry.from_device_id,
            adoptSnapshotStream(
              entry.from_device_id,
              entry.frame,
              touched.has(entry.from_device_id),
            ),
          );
        }
        if (!seededStreams.get(entry.from_device_id)) continue;
        if (isBaseline) {
          if (frameType === "bye") {
            authoritativeDevices.add(entry.from_device_id);
            markDeviceOffline(entry.from_device_id);
            dropRemoteInstances(entry.from_device_id);
            continue;
          }
          if (
            typeof entry.frame.device_name !== "string" ||
            typeof entry.frame.protocol_v !== "number"
          ) {
            continue;
          }
          const incompatible =
            entry.frame.protocol_v !== 2 || entry.frame.incompatible_version === true;
          upsertDevice({
            device_id: entry.from_device_id,
            device_name: entry.frame.device_name,
            online: true,
            protocol_v: entry.frame.protocol_v,
            incompatible_version: incompatible,
            last_seen_ms: Date.now(),
          });
          authoritativeDevices.add(entry.from_device_id);
          if (incompatible) {
            agentStreams.delete(entry.from_device_id);
            dropRemoteInstances(entry.from_device_id);
          }
          continue;
        }
        if (
          typeof entry.frame.pane_id === "string" &&
          typeof entry.frame.agent_id === "string"
        ) {
          const paneId = remotePaneId(entry.from_device_id, entry.frame.pane_id);
          const generation =
            typeof entry.frame.generation === "string"
              ? entry.frame.generation
              : undefined;
          const previous = getRunningAgent(paneId);
          if (
            authoritativeDevices.has(entry.from_device_id) &&
            previous &&
            (previous.agentId !== entry.frame.agent_id ||
              previous.generation !== generation)
          ) {
            handleInteractionEvent({
              kind: "agent_exited",
              tab_id: paneId,
              agent_id: previous.agentId,
              excerpt: "",
            });
            emitRemotePaneExit(paneId);
            if (useStore.getState().agentTarget?.tabId === paneId) {
              clearAgentTarget();
            }
            clearPeerNativeObservationInstance(
              entry.from_device_id,
              entry.frame.pane_id,
            );
            removeRunningAgent(paneId);
            void useStore.getState().unpinAgentTodoPane(paneId);
          }
          snapshotAgents.set(paneId, {
            agentId: entry.frame.agent_id,
            generation,
          });
          if (entry.frame.event_kind !== "waiting") {
            handleInteractionEvent({
              kind: "resolved",
              tab_id: paneId,
              agent_id: entry.frame.agent_id,
              excerpt: "",
            });
          }
        }
        handleAgentEvent(
          entry.from_device_id,
          entry.frame as unknown as PeerAgentEventFrame,
          { isSeed: true },
        );
      }
      for (const agent of listRunningAgents()) {
        if (
          !agent.origin ||
          !authoritativeDevices.has(agent.origin.deviceId) ||
          snapshotAgents.has(agent.paneId)
        ) {
          continue;
        }
        handleInteractionEvent({
          kind: "agent_exited",
          tab_id: agent.paneId,
          agent_id: agent.agentId,
          excerpt: "",
        });
        emitRemotePaneExit(agent.paneId);
        removeRunningAgent(agent.paneId);
        void useStore.getState().unpinAgentTodoPane(agent.paneId);
      }
      const target = useStore.getState().agentTarget;
      const targetDeviceId =
        target?.deviceId ?? (target ? parseRemotePaneId(target.tabId)?.deviceId : undefined);
      if (target && targetDeviceId && authoritativeDevices.has(targetDeviceId)) {
        const live = snapshotAgents.get(target.tabId);
        if (
          !live ||
          target.deviceId !== targetDeviceId ||
          typeof target.generation !== "string" ||
          target.generation.length === 0 ||
          live.agentId !== target.agentId ||
          live.generation !== target.generation
        ) {
          if (!live) {
            handleInteractionEvent({
              kind: "agent_exited",
              tab_id: target.tabId,
              agent_id: target.agentId,
              excerpt: "",
            });
          }
          clearAgentTarget();
        }
      }
      if (watermark) {
        projectionClock = watermark;
        for (const deviceId of authoritativeDevices) deviceProjectionStamps.set(deviceId, watermark);
      }
      reconcileBackoffAttempts = 0;
      clearReconcileRetryTimer();
      return "applied";
    } catch {
      /* 未开启或不可用时静默，等待实时事件或退避重拉 */
      return isStaleSync() ? "noop" : "retry_needed";
    }
  };

  let pendingExternalReconcile = false;
  let triggerReconcile: () => void = () => {};

  const scheduleReconcileRetry = () => {
    if (isStaleSync()) return;
    if (reconcileRetryTimer) return;
    if (reconcileBackoffAttempts >= PEER_RECONCILE_MAX_BACKOFF_ATTEMPTS) return;
    const delay = Math.min(
      PEER_RECONCILE_BACKOFF_BASE_MS * 2 ** reconcileBackoffAttempts,
      PEER_RECONCILE_BACKOFF_MAX_MS,
    );
    reconcileBackoffAttempts += 1;
    reconcileRetryTimer = setTimeout(() => {
      reconcileRetryTimer = null;
      if (isStaleSync()) return;
      triggerReconcile();
    }, delay);
  };

  const finishSeedPass = (outcome: SeedAgentsOutcome) => {
    const buffered = displayBuffer;
    displayBuffer = [];
    realtimeDuringSnapshot.clear();
    bufferingDisplay = false;
    reseedInFlight = false;
    if (!isStaleSync() && buffered.length > 0) {
      const sorted = buffered
        .map((event, index) => ({ event, index, stamp: projectionStamp(event.frame) }))
        .sort((left, right) => {
          const a = left.stamp;
          const b = right.stamp;
          if (!a && !b) return left.index - right.index;
          if (!a) return -1;
          if (!b) return 1;
          if (a.epoch !== b.epoch) return a.epoch < b.epoch ? -1 : 1;
          if (a.revision !== b.revision) return a.revision < b.revision ? -1 : 1;
          return left.index - right.index;
        });
      if (outcome === "retry_needed") {
        suppressRecoveryTriggers = true;
        try {
          for (const { event: ev } of sorted) handlePeerFrame(ev);
        } finally {
          suppressRecoveryTriggers = false;
        }
      } else {
        for (const { event: ev } of sorted) handlePeerFrame(ev);
      }
    }
    if (isStaleSync()) return;
    if (pendingExternalReconcile) {
      pendingExternalReconcile = false;
      reconcileBackoffAttempts = 0;
      triggerReconcile();
      return;
    }
    if (outcome === "retry_needed") {
      scheduleReconcileRetry();
    }
  };

  triggerReconcile = () => {
    if (isStaleSync() || reseedInFlight || bufferingDisplay) return;
    clearReconcileRetryTimer();
    reseedInFlight = true;
    bufferingDisplay = true;
    displayBuffer = [];
    bufferRevision += 1;
    let outcome: SeedAgentsOutcome = "noop";
    void seedDevices(2)
      .then(() => seedAgents(2))
      .then((res) => {
        outcome = res;
      })
      .finally(() => {
        finishSeedPass(outcome);
      });
  };

  const triggerExternalReconcile = () => {
    if (isStaleSync()) return;
    reconcileBackoffAttempts = 0;
    clearReconcileRetryTimer();
    if (reseedInFlight || bufferingDisplay) {
      pendingExternalReconcile = true;
      return;
    }
    triggerReconcile();
  };

  const recoverOnHello = () => {
    if (isStaleSync()) return;
    if (
      reconcileBackoffAttempts < PEER_RECONCILE_MAX_BACKOFF_ATTEMPTS ||
      reconcileRetryTimer !== null ||
      reseedInFlight ||
      bufferingDisplay
    ) {
      return;
    }
    triggerExternalReconcile();
  };

  const recoverAfterExhaustion = () => {
    if (isStaleSync()) return;
    if (
      reconcileBackoffAttempts < PEER_RECONCILE_MAX_BACKOFF_ATTEMPTS ||
      reconcileRetryTimer !== null ||
      reseedInFlight ||
      bufferingDisplay
    ) {
      return;
    }
    reconcileBackoffAttempts = 0;
    triggerReconcile();
  };

  const clearOwnedRecoveryHandlers = () => {
    if (epochChangedHandler === triggerExternalReconcile) epochChangedHandler = null;
    if (helloRecoveryHandler === recoverOnHello) helloRecoveryHandler = null;
    if (postExhaustionRecoveryHandler === recoverAfterExhaustion) {
      postExhaustionRecoveryHandler = null;
    }
  };

  epochChangedHandler = triggerExternalReconcile;
  helloRecoveryHandler = recoverOnHello;
  postExhaustionRecoveryHandler = recoverAfterExhaustion;

  const resetOnListenFailure = () => {
    if (isStaleSync()) return;
    bufferingDisplay = false;
    reseedInFlight = false;
    displayBuffer = [];
    realtimeDuringSnapshot.clear();
    clearOwnedRecoveryHandlers();
  };

  let listenPromise: Promise<() => void>;
  try {
    listenPromise = onPeerFrame((event) => {
      if (isStaleSync()) return;
      const frame = event.frame;
      if (
        bufferingDisplay &&
        frame &&
        isProjectionFrame(frame) &&
        (frame.stream_id !== undefined ||
          frame.stream_seq !== undefined ||
          frame.synthetic_presence === true ||
          frame.projection_epoch !== undefined ||
          frame.projection_revision !== undefined)
      ) {
        if (displayBuffer.length >= DISPLAY_BUFFER_LIMIT) {
          displayBuffer = compactDisplayBuffer(displayBuffer);
          bufferRevision += 1;
        }
        displayBuffer.push(event);
        return;
      }
      if (bufferingDisplay) realtimeDuringSnapshot.add(event.from_device_id);
      handlePeerFrame(event);
    });
  } catch (err) {
    resetOnListenFailure();
    listenPromise = Promise.reject(err);
  }

  const ready: Promise<void> = listenPromise.then(
    (u) => {
      if (isStaleSync()) {
        u();
        return;
      }
      unlisten = u;
      let outcome: SeedAgentsOutcome = "noop";
      void seedDevices(2)
        .then(() => seedAgents(2))
        .then((res) => {
          outcome = res;
        })
        .finally(() => {
          finishSeedPass(outcome);
        });
    },
    (err) => {
      resetOnListenFailure();
      throw err;
    },
  );

  const stop = () => {
    cancelled = true;
    reconcileGeneration += 1;
    clearReconcileRetryTimer();
    reconcileBackoffAttempts = 0;
    clearOwnedRecoveryHandlers();
    unlisten?.();
    unlisten = null;
    deviceRefreshGeneration += 1;
    if (deviceRefreshTimer) {
      clearTimeout(deviceRefreshTimer);
      deviceRefreshTimer = null;
    }
  };

  return { stop, ready };
}

export function initPeerSync(): () => void {
  const { stop, ready } = startPeerSync();
  void ready.catch(() => {});
  return stop;
}

/** 测试专用:清设备缓存与钩子注册。 */
export function __resetPeerSyncForTests(): void {
  clearPeerNativeObservations();
  agentEventEpoch += 1;
  deviceEpoch += 1;
  deviceRefreshGeneration += 1;
  reconcileGeneration += 1;
  clearReconcileRetryTimer();
  reconcileBackoffAttempts = 0;
  devices.clear();
  offlineDevices.clear();
  agentStreams.clear();
  projectionClock = undefined;
  lastProjectionReset = undefined;
  deviceProjectionStamps.clear();
  epochChangedHandler = null;
  helloRecoveryHandler = null;
  postExhaustionRecoveryHandler = null;
  suppressRecoveryTriggers = false;
  if (deviceRefreshTimer) {
    clearTimeout(deviceRefreshTimer);
    deviceRefreshTimer = null;
  }
  deviceRefreshDelay = PEER_LIST_REFRESH_MS;
  deviceRefreshAttempts = 0;
  deviceSubscribers.clear();
  remoteGrantRequestHandler = null;
  grantSyncHandler = null;
  deviceOfflineHandler = null;
}
