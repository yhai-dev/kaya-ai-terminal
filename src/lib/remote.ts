// 远程控制与云中继底座(SPA + Peer 共享 RelayChannel)的 Tauri 命令包装。
// Rust 侧契约在 src-tauri/src/remote_tauri.rs:
//
//   - remote_enable / remote_disable: 仅控制 SPA 浏览器远程访问开关
//     (device.json spa_enabled); enable 挂付费门 require_paid_access("remote"),
//     disable 永远放行。跨机协同开关走 peer_access_set,两者独立持久化,
//     任意一方开启即自动协调底层 RelayChannel 连接。
//   - remote_status: 返回 spa_enabled / peer_enabled / connected / status /
//     incompatible_peers 等完整通道状态。
//   - remote_set_device_name: 顶层参数走 camelCase { deviceName }。

import { invoke } from "@tauri-apps/api/core";
import type { PeerInfoV2 } from "./peer";

/** transport 连接状态(remote_tauri.rs transport_status_str 的四态)。 */
export type RemoteTransportStatus =
  | "connecting"
  | "online"
  | "offline"
  | "auth_failed";

/** `remote_status` 出参 —— 与 Rust `RemoteStatusPayload` 逐字段对齐。 */
export interface RemoteStatus {
  /** 远程运行时是否在跑。 */
  running: boolean;
  /** Relay 是否已处于 online 已连接态。 */
  connected: boolean;
  /** transport 状态;未运行 → null。 */
  status: RemoteTransportStatus | null;
  /** 浏览器远程访问 (SPA) 开关(device.json spa_enabled)。 */
  spa_enabled: boolean;
  /** 跨机协同总开关(peers.json enabled)。 */
  peer_enabled: boolean;
  /** 兼容旧字段：SPA 持久化开关(等于 spa_enabled)。 */
  enabled: boolean;
  device_id: string | null;
  device_name: string | null;
  /** 兼容旧字段：transport 状态;未运行 → null。 */
  transport: RemoteTransportStatus | null;
  /** 版本不兼容(v != 2)的对端设备列表。 */
  incompatible_peers: PeerInfoV2[];
  last_error: string | null;
  /** liveness 时间戳(unix 秒;null = 尚无,不要显示 1970)。 */
  last_frame_at: number | null;
  last_inbound_at: number | null;
}

/** 启用浏览器远程访问(SPA;付费门在 Rust 侧)。 */
export async function remoteEnable(): Promise<void> {
  return invoke<void>("remote_enable");
}

/** 停用浏览器远程访问(SPA;永远放行,fail-safe;若 peer_enabled 仍开启则保持 Relay 运行)。 */
export async function remoteDisable(): Promise<void> {
  return invoke<void>("remote_disable");
}

/** 查询当前远程访问与跨机通道状态。 */
export async function remoteStatus(): Promise<RemoteStatus> {
  return invoke<RemoteStatus>("remote_status");
}

/** 设备改名。顶层参数 camelCase(Rust 无 rename_all,默认映射)。 */
export async function remoteSetDeviceName(deviceName: string): Promise<void> {
  return invoke<void>("remote_set_device_name", { deviceName });
}
