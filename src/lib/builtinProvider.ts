// 内置 provider 判定(2026-08-22 从 llm.ts 拆出为叶子模块):渠道装配
// (channelClient)与桌面 runAgent(llm)都要用它 —— 放叶子层让两者
// 依赖它而不互依,消除 llm ↔ channelClient 静态环。
// 若将来新增第三种内置 provider,只需改这里(原 llm.ts 注释迁移至此)。

/** provider 类型,与 store.ts 的 LLMConfig["provider"] 逐字对齐(叶子模块不 import store)。 */
export type LlmProvider = "yunhou" | "openai-compatible";

/**
 * 是否为内置 yunhou 模式(无个人 API Key,走 yunhou /chat 代理)。
 * "内置模式"的判断唯一事实来源 —— 消费方必须保持一致:
 *   1. runAgent 的 wire 字段 useBuiltinChat(内置时不携带个人 key)
 *   2. runAgent 的 apiKey 三元(内置时不上发残留个人 key)
 *   3. buildJudgeModel(内置时无 key,LLM judge 不可用,返回 null)
 *   4. SettingsAudit 审计面板的前置提示横幅(judge 不可用提示)
 *   5. channel_start 渠道装配(api_key 同款三元,Rust 侧走 JWT refresher)
 */
export function isBuiltinProvider(provider: LlmProvider): boolean {
  return provider === "yunhou";
}
