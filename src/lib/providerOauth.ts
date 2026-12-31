// 供应商 OAuth(Phase 3 Task 3)—— Rust `provider_oauth_*` 四命令的 TS 包装。
//
// 隐私口径(硬约束):token 与 device_code **绝不出 IPC** —— start 的 DTO
// 只有上屏内容(user_code + verification_url)与节奏参数;status 的 DTO
// 只有状态与固定错误哨兵(oauth_poll_* / oauth_begin_failed /
// oauth_token_persist_failed 等),零上游 body 回显。
//
// 状态是**易失**的:Rust 侧 flow entry 是纯内存(进程终止即消失),登录态
// 按 keychain token 存在性重新派生 —— 调用方(settings UI)不要把 oauth
// 状态写进 zustand persist(2026-10-17 Phase 3 裁决;持久化层不归本任务)。

import { invoke } from "@tauri-apps/api/core";
import type { ModelLibraryUpsertResult } from "./modelLibrary";

/** `provider_oauth_start` 的返回(wire snake_case)。 */
export interface ProviderOAuthFlow {
  provider_id: string;
  /** 恒 "pending"(start 成功即 pending;后续状态走 `providerOauthStatus`)。 */
  state: "pending";
  /** 用户上屏对照码(非凭据)。 */
  user_code: string;
  /** 校验后的完整验证 URL(https + Kimi host allowlist)。 */
  verification_url: string;
  expires_in_secs: number;
  interval_secs: number;
}

/** `provider_oauth_status` 的返回(wire snake_case)。 */
export interface ProviderOAuthStatus {
  provider_id: string;
  /** 六态;`authorized` = keychain 有 token 且无 expired 标记。 */
  state: "idle" | "pending" | "authorized" | "denied" | "expired" | "error";
  user_code: string | null;
  verification_url: string | null;
  /** 固定哨兵(`oauth_poll_*` / `oauth_begin_failed` / `oauth_token_persist_failed` 等)。 */
  error: string | null;
}

/**
 * 开始设备授权 flow。前置校验(provider 存在 / auth_kind=oauth / 目录可
 * 启动)失败时命令 reject(固定哨兵,零网络);成功返回 pending flow,
 * Rust 侧已 spawn 轮询任务(随 cancel / logout / 新 start 终止)。
 */
export function providerOauthStart(providerId: string): Promise<ProviderOAuthFlow> {
  return invoke<ProviderOAuthFlow>("provider_oauth_start", { providerId });
}

/** 查询 flow / 登录状态(纯读:内存 entry → keychain 存在性)。 */
export function providerOauthStatus(providerId: string): Promise<ProviderOAuthStatus> {
  return invoke<ProviderOAuthStatus>("provider_oauth_status", { providerId });
}

/** 取消进行中的 flow(abort 轮询 + 清 entry;无 flow 是幂等 no-op)。 */
export function providerOauthCancel(providerId: string): Promise<void> {
  return invoke<void>("provider_oauth_cancel", { providerId });
}

/**
 * 退出登录:清 keychain token + 内存态(库文件不动 —— auth_kind 保留
 * oauth)。返回与 `model_library_upsert` 同形状(收敛后的全量 providers +
 * 非致命警告);keychain 删除失败 reject `oauth_logout_failed`。
 */
export function providerOauthLogout(providerId: string): Promise<ModelLibraryUpsertResult> {
  return invoke<ModelLibraryUpsertResult>("provider_oauth_logout", { providerId });
}
