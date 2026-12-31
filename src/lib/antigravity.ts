/** 首版 AGY 只由用户在原生终端操作。写权限的最终裁决在 Rust 的前台实例校验。 */
export const ANTIGRAVITY_CLI_ID = "antigravity-cli";

export function isTerminalOnlyAgent(agentId: string): boolean {
  return agentId === ANTIGRAVITY_CLI_ID;
}
