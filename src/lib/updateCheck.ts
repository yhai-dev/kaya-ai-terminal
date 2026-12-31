// 版本更新检测 —— UpdateDialog(系统菜单「检查更新…」)+ App 启动自动检查
// (成功 24h 节流 / 失败 1h 短节流,review W3 2026-08-31)。
//
// 最小 Tauri `invoke` 包装:
//   - 显式传入 channel(不在 wrapper 内隐式读 store)
//   - wire 格式 snake_case(跟 Rust `UpdateCheckResult` 严格对齐)
//   - updateInfo 存 zustand 内存字段,updateChannel 与 lastUpdateCheckAt 进 persist
//
// Rust 端定义:`src-tauri/src/update_check.rs`
// spec: docs/superpowers/specs/2026-11-26-prerelease-channels-design.md

import { invoke } from "@tauri-apps/api/core";
import type { ReleaseStage, UpdateChannel } from "./updateChannel";

export type UpdateCheckResult = {
  current_version: string;
  latest_version: string;
  release_url: string;
  has_update: boolean;
  channel: UpdateChannel;
  current_stage: ReleaseStage;
  latest_stage: ReleaseStage;
  waiting_for_channel: boolean;
};

/** 自动检查节流间隔:24h。手动「检查更新」不受此限。 */
export const UPDATE_CHECK_INTERVAL_MS = 24 * 60 * 60 * 1000;

/**
 * 自动检查**失败**后的短节流:1h(review W3,2026-08-31)。
 * 此前失败也写满 24h 时间戳 —— 一次启动时的网络抖动就把下次自动
 * 检查推到 24h 之后。失败路径把时间戳回拨 (24h - 1h),等价于
 * 「1h 后放行」,无需新增持久化字段。
 */
export const UPDATE_CHECK_FAILED_INTERVAL_MS = 60 * 60 * 1000;

/**
 * 失败路径调:把节流时间戳回拨成「1h 后再次放行」。
 * 纯函数便于单测;调用方负责写回 store。
 */
export function failedCheckTimestamp(now: number): number {
  return now - (UPDATE_CHECK_INTERVAL_MS - UPDATE_CHECK_FAILED_INTERVAL_MS);
}

/** 距上次检查 ≥ 24h(或从未检查)才允许自动检查。纯函数,便于单测。 */
export function shouldAutoCheck(
  lastCheckAt: number | null,
  now: number,
): boolean {
  return lastCheckAt === null || now - lastCheckAt >= UPDATE_CHECK_INTERVAL_MS;
}

/**
 * 分通道更新检查 Tauri 命令。调用方显式传入通道,wrapper 不隐式读 store。
 * Rust 端失败(网络 / 限流 / 非 200 / 缺字段 / 阶段不被通道允许)以 reject 透传 ——
 * 自动检查路径(App.tsx)静默吞,手动路径(UpdateDialog)显示错误提示。
 */
export async function checkAppUpdate(
  channel: UpdateChannel,
): Promise<UpdateCheckResult> {
  return invoke<UpdateCheckResult>("check_app_update", { channel });
}
