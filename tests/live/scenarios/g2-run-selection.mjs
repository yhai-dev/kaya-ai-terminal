// 只缩小本次运行实际执行的品牌，完整冻结组、历史数据和每组 20+1 目标不变。
const AGENTS=new Set(['kimi-code','codex','claude-code','opencode']);
export function parseG2AgentSelection(env) {
  const value=env?.KAYA_G2_AGENT;
  if (value===undefined) return null;
  if (typeof value!=='string' || !AGENTS.has(value)) throw new Error('verify_g2_agent_invalid');
  return value;
}
export function scheduledForOtherAgent(selection,agent,scheduled) {
  if (selection===null || selection===agent) return null;
  if (!AGENTS.has(selection) || !AGENTS.has(agent) || !Number.isSafeInteger(scheduled) || scheduled<1) throw new Error('verify_g2_agent_invalid');
  return {agent_id:agent,reason:'not_scheduled_in_run',scheduled};
}
