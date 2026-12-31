// 更新通道与构建阶段 wire 类型唯一前端来源(2026-11-26 预发布更新通道)。
// 与 Rust `src-tauri/src/update_channels.rs` 闭集枚举逐字对齐:
// - UpdateChannel 是用户更新偏好(RC 通过 beta 通道交付,不新增第四条通道);
// - ReleaseStage 是构建版本号所属阶段,两者不得混用。

export type UpdateChannel = "stable" | "beta" | "alpha";
export type ReleaseStage = "stable" | "alpha" | "beta" | "rc";
export const UPDATE_CHANNELS = ["stable", "beta", "alpha"] as const;
