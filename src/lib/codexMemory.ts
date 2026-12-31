import { invoke } from "@tauri-apps/api/core";
import i18n from "i18next";

export interface SharedMemoryStatus {
  cleanup_pending: boolean;
  read_error: string | null;
  live: {
    summary: string | null;
    consolidated_threads: number;
    ready: boolean;
  } | null;
}

/** 只在主动打开记忆页或查询状态时读取。摘要不进入持久化 store 或聊天记录。 */
export async function readSharedMemory(includeSummary = false): Promise<SharedMemoryStatus> {
  const state = await invoke<SharedMemoryStatus>("codex_shared_memory", { includeSummary });
  if (typeof state?.cleanup_pending !== "boolean"
      || !(state.read_error === null || typeof state.read_error === "string")
      || !(state.live === null || (typeof state.live?.ready === "boolean"
        && Number.isSafeInteger(state.live.consolidated_threads) && state.live.consolidated_threads >= 0
        && (state.live.summary === null || typeof state.live.summary === "string")))) {
    throw new Error("invalid_memory_status");
  }
  return state;
}

/** 只映射固定错误码，避免把底层错误正文带入提示或聊天。 */
export function sharedMemoryErrorKey(error: unknown) {
  switch (error) {
    case "codex_runtime:platform_unsupported": return "llm.codexStatus.platform_unsupported";
    case "codex_runtime:turn_in_progress": return "sharedMemory.busy";
    case "scope_clear_incomplete": return "sharedMemory.pending";
    default: return "sharedMemory.failure";
  }
}

export function sharedMemoryLabel(status: SharedMemoryStatus): string {
  if (status.cleanup_pending) return i18n.t("settings:sharedMemory.pending");
  if (status.read_error === "turn_in_progress") return i18n.t("settings:sharedMemory.busy");
  if (status.read_error) return i18n.t("settings:sharedMemory.failure");
  if (!status.live) return i18n.t("settings:sharedMemory.idle");
  if (!status.live.summary?.trim()) return i18n.t("settings:sharedMemory.empty");
  return i18n.t("settings:sharedMemory.count", { total: status.live.consolidated_threads });
}

export function clearSharedMemory(): Promise<void> {
  return invoke<void>("codex_clear_shared_memory");
}
