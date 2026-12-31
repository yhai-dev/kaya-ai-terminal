// 跨机设备协同(device↔device peer v2)的 Tauri 命令包装。
// Rust 侧契约在 src-tauri/src/peer_tauri/ 与 crates/kaya-core/src/remote/:
//
//   - peer_access_get / peer_access_set:执行端准入配置(peers.json v2),
//     不挂付费门(关停/收紧准入任何登录态都必须可用)。
//   - peer_list:无参,返回对端设备清单(PeerRegistry 读出;含 protocol_v /
//     incompatible_version)。
//   - peer_agent_snapshot:无参,返回权威投影快照(首帧 projection_watermark +
//     hello/bye/agent_event)。
//   - peer_agent_read / peer_agent_write / peer_interaction_answer /
//     peer_grant_respond(approved=true):走 require_paid_access("remote")；
//     peer_grant_respond(approved=false) 放行。
//   - 顶层参数一律 camelCase(tauri-macros 默认映射);struct 字段层
//     (payload / 事件)snake_case。

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export { sanitizePeerDeviceName } from "./peerDeviceName";

/** 与 Rust peer_protocol.rs::PEER_WRITE_TEXT_MAX_BYTES (4 KiB) 对齐。 */
export const PEER_WRITE_TEXT_MAX_BYTES = 4 * 1024;

export type PeerAccessMode = "off" | "observe" | "control";

export interface PeerDevicePolicyV2 {
  device_name: string;
  mode: PeerAccessMode;
  /** 圈定本机允许被该设备访问的非 AGY 协作 Agent ID；空数组 = 全部非 AGY 协作 Agent。 */
  agents: string[];
}

export interface PeerAccessConfigV2 {
  version: 2;
  enabled: boolean;
  devices: Record<string, PeerDevicePolicyV2>;
}

export interface PeerInfoV2 {
  device_id: string;
  device_name: string;
  online: boolean;
  protocol_v: number | null;
  incompatible_version: boolean;
  last_seen_ms: number;
}

export type PeerInfo = PeerInfoV2;

export type PeerErrorCode =
  | "access_denied"
  | "out_of_scope"
  | "stale_instance"
  | "busy"
  | "bad_request"
  | "ambiguous"
  | "internal";

export type RemoteGrantOrigin =
  | { kind: "desktop"; conversation_id: string }
  | { kind: "feishu"; conversation_id: string; chat_id: string }
  | { kind: "todo_dock"; todo_id: string }
  | { kind: "direct_slash"; conversation_id?: string | null };

export type PeerWriteResult =
  | { status: "ok"; duplicate_warning?: string }
  | { status: "need_grant"; grant_id: string; preview: string }
  | { status: "err"; code: PeerErrorCode };

export interface PeerReadResult {
  text: string;
  truncated: boolean;
}

/** `peer:frame` 事件 payload（v2 帧以 `type` 为 serde tag）。 */
export interface PeerFrameEvent {
  from_device_id: string;
  /** `local_exec` 是本机授权弹卡或投影清空事件，`incoming` 是对端及本机合成的投影帧。 */
  direction: "incoming" | "local_exec";
  frame: { type: string } & Record<string, unknown>;
}

export type PeerSnapshotEvent = PeerFrameEvent;

/** 执行端准入配置读出(缺文件 = 默认关,fail-closed)。 */
export async function peerAccessGet(): Promise<PeerAccessConfigV2> {
  return invoke<PeerAccessConfigV2>("peer_access_get");
}

/** 执行端准入配置写入(0o600 原子写;立即协调 RelayChannel 与授权)。 */
export async function peerAccessSet(config: PeerAccessConfigV2): Promise<void> {
  return invoke<void>("peer_access_set", { config });
}

/** 对端设备清单(在线状态 + 协议版本兼容状态)。 */
export async function peerList(): Promise<PeerInfoV2[]> {
  return invoke<PeerInfoV2[]>("peer_list");
}

/** 获取当前权威远程 Agent 状态快照。 */
export async function peerAgentSnapshot(): Promise<PeerSnapshotEvent[]> {
  return invoke<PeerSnapshotEvent[]>("peer_agent_snapshot");
}

/** 受限读取远程 Agent 屏幕尾部或滚动日志报告。 */
export async function peerAgentRead(args: {
  deviceId: string;
  paneId: string;
  agentId: string;
  generation: string;
  mode: "screen" | "report";
  tailKb?: number;
}): Promise<PeerReadResult> {
  return invoke<PeerReadResult>("peer_agent_read", {
    deviceId: args.deviceId,
    paneId: args.paneId,
    agentId: args.agentId,
    generation: args.generation,
    mode: args.mode,
    ...(args.tailKb !== undefined ? { tailKb: args.tailKb } : {}),
  });
}

/** 向已获 control 授权的远程 Agent 写入输入。 */
export async function peerAgentWrite(args: {
  deviceId: string;
  paneId: string;
  agentId: string;
  generation: string;
  text?: string;
  key?: string;
  submit: boolean;
  queueOnGrant: boolean;
  origin: RemoteGrantOrigin;
}): Promise<PeerWriteResult> {
  return invoke<PeerWriteResult>("peer_agent_write", {
    deviceId: args.deviceId,
    paneId: args.paneId,
    agentId: args.agentId,
    generation: args.generation,
    ...(args.text !== undefined ? { text: args.text } : {}),
    ...(args.key !== undefined ? { key: args.key } : {}),
    submit: args.submit,
    queueOnGrant: args.queueOnGrant,
    origin: args.origin,
  });
}

/** 显式菜单确认应答(单数字键 + 一次性 waitingToken + generation)。 */
export async function peerInteractionAnswer(args: {
  deviceId: string;
  paneId: string;
  agentId: string;
  generation: string;
  waitingToken: string;
  key: string;
}): Promise<void> {
  return invoke<void>("peer_interaction_answer", {
    deviceId: args.deviceId,
    paneId: args.paneId,
    agentId: args.agentId,
    generation: args.generation,
    waitingToken: args.waitingToken,
    key: args.key,
  });
}

/** 跨机运行时授权卡批答(纯内存逐实例，无 rememberScope)。 */
export async function peerGrantRespond(args: {
  deviceId: string;
  grantId: string;
  paneId: string;
  agentId: string;
  generation: string;
  approved: boolean;
}): Promise<void> {
  return invoke<void>("peer_grant_respond", {
    deviceId: args.deviceId,
    grantId: args.grantId,
    paneId: args.paneId,
    agentId: args.agentId,
    generation: args.generation,
    approved: args.approved,
  });
}

/** 订阅 peer:frame 事件桥(所有入站 peer v2 帧 + 本机执行端授权弹卡)。 */
export async function onPeerFrame(
  cb: (e: PeerFrameEvent) => void,
): Promise<UnlistenFn> {
  return listen<PeerFrameEvent>("peer:frame", (e) => cb(e.payload));
}
