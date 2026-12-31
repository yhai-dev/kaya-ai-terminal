/**
 * 一次性剥除完整的 `<think>…</think>` 块(2026-09-06,纵深防御兜底)。
 *
 * 主防线在 Rust agent loop 的 TextDelta 入口
 * (crates/kaya-core/src/llm/think_strip.rs,流式状态机);这里是渲染前的
 * 兜底:防旧 localStorage 里已混入思考原文的消息,以及任何漏网路径。
 *
 * 语义与 Rust 侧 `strip_think_blocks` 严格一致(改动必须两侧同步):
 * - 完整 `<think>…</think>` 块(开头/中段/多块)剥除,think 内容丢弃,
 *   不还原 reasoning;
 * - 未闭合 `<think>` 到字符串结尾的尾巴丢弃;
 * - 孤立 `</think>`(无配对开始)原样保留,不误吃合法内容;
 * - 只认精确小写标签。
 */

// 先剥完整配对块(非贪婪),再剥未闭合尾巴。孤立 `</think>` 两步都不碰。
const THINK_BLOCK_RE = /<think>[\s\S]*?<\/think>/g;
const THINK_UNCLOSED_RE = /<think>[\s\S]*$/g;

export function stripThinkBlocks(input: string): string {
  // 廉价 fast-path:没有开标签时剥除恒为 no-op(孤立闭合按语义保留)。
  if (!input.includes("<think>")) return input;
  return input.replace(THINK_BLOCK_RE, "").replace(THINK_UNCLOSED_RE, "");
}
