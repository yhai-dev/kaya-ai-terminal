// 最近 agent 活动锚点(2026-08-28,绑定前缀动态化):watcher 报来的事实
// 状态(waiting/idle/busy/agent_appeared/agent_exited)按 tab 记录,
// codingMode.ts 写、llm.ts 读(透传进 agent_target.recent_activity;
// 状态句渲染自 2026-09-15 Phase 0-C 起由 Rust agent_binding.rs 负责)。
// 独立成无依赖小模块 —— llm.ts 静态 import codingMode.ts 会成环
// (codingMode → llm),前缀组装是热路径也不适合动态 import。
export interface AgentActivity {
  /** 事件 kind(waiting / idle / busy / agent_appeared / agent_exited)。 */
  kind: string;
  /** 记录时间戳(Date.now())。 */
  at: number;
}

const lastAgentActivity = new Map<string, AgentActivity>(); // tab_id → 最近一条

export function recordAgentActivity(tabId: string, kind: string): void {
  lastAgentActivity.set(tabId, { kind, at: Date.now() });
}

export function clearAgentActivity(tabId: string): void {
  lastAgentActivity.delete(tabId);
}

/** 全量清理(2026-08-28,Minor-3):新会话入口用 —— 「最近状态」是会话语义
 *  的锚点,跨会话残留会让新会话的绑定前缀引用旧会话的 watcher 事实。
 *  绑定是全局单目标,全清粒度足够,不做按会话分区。 */
export function clearAllAgentActivity(): void {
  lastAgentActivity.clear();
}

export function getAgentActivity(tabId: string): AgentActivity | undefined {
  return lastAgentActivity.get(tabId);
}

export function __resetAgentActivityForTests(): void {
  lastAgentActivity.clear();
}
