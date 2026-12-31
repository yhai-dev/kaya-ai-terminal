// 一键更新(2026-10-01)—— UpdateDialog「下载并安装」的 Tauri 命令包装。
//
// 与 checkAppUpdate(src/lib/updateCheck.ts,官网清单只检测)分工:
// 检查 = 官网清单(region 分发 / 隐私口径不变);安装 = 这里,经
// tauri-plugin-updater 验签 → 下载 universal .app.tar.gz → 原地替换 .app,
// 不经 dmg 挂载。Rust 端定义:src-tauri/src/updater_install.rs。

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { UpdateChannel } from "./updateChannel";

/** Rust tagged enum wire(snake_case):按 status 判别。 */
export type InstallUpdateResult =
  | { status: "installed"; version: string }
  | { status: "no_update" }
  | { status: "update_changed"; latest_version: string };

export type UpdateDownloadProgress = {
  downloaded: number;
  /** null = 服务端未给 Content-Length,UI 只显示已下载量。 */
  total: number | null;
};

/**
 * check → 期望版本与通道复核 → 验签 → 下载 → 原地替换 .app。成功后新版本在下次启动生效。
 * 调用方显式传入通道与检查弹窗确认过的 expectedVersion,防止跨通道/跨版本竞态。
 * Err 以 reject 透传(网络 / 验签 / 写盘 / 通道不匹配),UI 显示错误 + 浏览器下载兜底。
 */
export async function installAppUpdate(
  channel: UpdateChannel,
  expectedVersion: string,
): Promise<InstallUpdateResult> {
  return invoke<InstallUpdateResult>("install_app_update", {
    channel,
    expectedVersion,
  });
}

/**
 * 重启进新版本。调用方必须先 `drainBeforeClose()`(合并 per-tab HISTFILE
 * + flush persist)—— app.restart() 直接退进程,绕过 ExitRequested 合并
 * 钩子。Rust 侧 restart 返回 `!`,本 invoke 永不 resolve,fire-and-forget。
 */
export function restartApp(): void {
  void invoke("restart_app");
}

/** 订阅下载进度(Rust 侧 150ms 节流)。返回 unlisten。 */
export function onUpdateDownloadProgress(
  cb: (p: UpdateDownloadProgress) => void,
): Promise<UnlistenFn> {
  return listen<UpdateDownloadProgress>(
    "update:download-progress",
    (e) => cb(e.payload),
  );
}
