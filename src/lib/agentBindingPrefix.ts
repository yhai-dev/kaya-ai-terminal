// ⚠️ 仅镜像测试使用(2026-09-15,远程访问 Phase 0-C)。
//
// /agents 绑定前缀的组装已下沉 kaya-core(crates/kaya-core/src/llm/
// agent_binding.rs),生产路径(src/lib/llm.ts::runAgent)只把结构化
// agent_target 传上 wire,**不调用本模块的任何函数**。本模块是 Rust
// `build_target_prefix` 的确定性镜像,存在的唯一理由:
// src/lib/__tests__/agentBindingPrefix.test.ts 用 golden 向量锁「TS 镜像
// 输出 == Rust 输出」逐字节一致(镜像先例:scrubber.ts ↔ scrub.rs、
// crates/kaya-core/tests/id_cn_entropy_mirror.rs)。前缀模板与状态短标签
// 的权威来源是 public/locales/{zh-CN,en}/chat.json(TS 经 i18n 运行时读、
// Rust 由 kaya-core/build.rs 构建期内嵌同一文件);改模板文案只需改
// locale JSON + 双侧 golden 常量。
import i18n from "i18next";
import type { AgentTargetArg } from "./llmClient";

/** agentActivity kind → 短标签 i18n key(与 Rust agent_binding.rs 的
 *  activity_state_label 同口径;resolved 不会入 map,未知 kind 不附
 *  状态句)。 */
const ACTIVITY_STATE_KEY: Record<string, string> = {
  waiting: "chat:codingMode.stateWaiting",
  idle: "chat:codingMode.stateIdle",
  busy: "chat:codingMode.stateBusy",
  agent_appeared: "chat:codingMode.stateAppeared",
  agent_exited: "chat:codingMode.stateExited",
};

/** Rust `build_target_prefix` 的 TS 镜像(nowMs 显式传入,与 Rust 单测
 *  同一基准时间戳,分钟数可预期)。 */
export function buildAgentTargetPrefix(binding: AgentTargetArg, nowMs: number): string {
  const base = i18n.t("chat:commands.targetBoundPrefix", {
    agent: binding.display_name,
    agentId: binding.agent_id,
    label: binding.label,
    tabId: binding.tab_id,
  });
  const activity = binding.recent_activity;
  const stateKey = activity ? ACTIVITY_STATE_KEY[activity.kind] : undefined;
  if (!activity || !stateKey) return base;
  const minutes = Math.max(0, Math.round((nowMs - activity.at_ms) / 60_000));
  return (
    base +
    " " +
    i18n.t("chat:commands.targetBoundState", {
      state: i18n.t(stateKey),
      minutes,
    })
  );
}
