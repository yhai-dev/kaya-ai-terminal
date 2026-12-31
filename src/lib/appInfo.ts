// AboutDialog(系统菜单  →「关于 kaya」)+ Chat 空状态副落点的数据来源。
//
// 这是 kaya 现有模式的最小 Tauri `invoke` 包装 —— 跟 `probe_env` /
// `llm_last_persist_error` / `get_home_dir` 一样:
//   - 单例无 `args`(singleton exception, 见 CLAUDE.md "Tauri command call shape")
//   - wire 格式 snake_case(跟 Rust `AppInfo` 严格对齐)
//   - 不持久化 —— AppInfo 启动时拉一次,存 zustand 内存字段,AboutDialog
//     和 empty state 都从 store 读,不重复调用
//
// Rust 端定义:`src-tauri/src/app_info.rs`
// 测试:`src/lib/__tests__/tauri-wrappers.test.ts::getAppInfo invokes with
// no args wrapper (singleton)` + `src/components/__tests__/AboutDialog.test.tsx`

import { invoke } from "@tauri-apps/api/core";

export type AppInfo = {
  version: string;
  product_name: string;
  bundle_id: string;
  git_commit: string;
  build_time: string;
  build_mode: "debug" | "release";
};

/**
 * 单例无 args Tauri 命令 —— 沿用 `probeEnv` / `llmLastPersistError` 模式。
 * 不返回 `Result` —— Rust 端不会失败。失败时由 App.tsx boot effect
 * 静默 swallow,store 留 `null`,AboutDialog 显示错误状态。
 */
export async function getAppInfo(): Promise<AppInfo> {
  return invoke<AppInfo>("get_app_info");
}
