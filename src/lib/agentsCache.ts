// agents 目录的模块级缓存(2026-10-12 设置页重设计 Task 5,从
// SettingsAgents 抽出的公共叶子模块):`agents_list` 逐 agent `--version`
// 探测是秒级(并行化后仍需 ~2s),面板每次打开都白等不可接受 —— 重开时
// 先用上次结果即时渲染,后台 refresh 完成后覆盖。
//
// 消费方:SettingsAgents(卡片列表)与 SettingsModels(条目行的 agent
// 绑定标签,按 agent_id 反查 display_name)。

import { agentsList, type AgentsListResult, type AgentInfo } from "./agents";

let cachedAgents: AgentInfo[] | null = null;

/**
 * 缓存代际(2026-11-15 独立复审):reset 与**强制**新探测都会自增。
 * 探测只在发起时的代际仍是当前代际时回填缓存 —— 旧代际的迟到结果
 * 完全失去发布权(既不覆盖较新的快照,也不清掉新探测的单飞槽位)。
 * 这条闸门是「安装完成前发起的探测被安装后的调用复用」和「测试 reset
 * 之后旧用例的结果漏进下一用例」两个问题的共同解。
 */
let cacheGeneration = 0;

/**
 * 在途探测(2026-11-11):多个消费方(设置页、每个 pane 的恢复栏)可能
 * 同时要目录 —— 目录探测是逐 agent `--version` 的秒级操作,并发重复
 * 探测既慢又吵。单飞:**同代**在途时后来的调用复用同一个 Promise,
 * 不重复打 IPC(强制新快照见 {@link RefreshAgentsCacheOptions})。
 */
interface RefreshInFlight {
  generation: number;
  /**
   * 该探测是否由 `force` 发起(2026-11-15)。
   * 只有 **force 发起的**在途探测才能被后续 force 复用 —— 用于「多个
   * 恢复栏同一批同时发现缺同一个 agent」只打一次 IPC。普通发起的在途
   * 探测**永远不可**被 force 复用:它可能早于安装完成,复用它等于没刷新
   * (这是本字段存在的全部理由,不要用时间戳 / 代际大小去猜)。
   */
  forced: boolean;
  promise: Promise<AgentsListResult | null>;
}
let refreshInFlight: RefreshInFlight | null = null;

/** 当前缓存(未拉取过 → null,调用方自行降级)。 */
export function getCachedAgents(): AgentInfo[] | null {
  return cachedAgents;
}

/** 测试专用:重置模块级缓存(review 2026-08-21 —— 不重置则用例顺序耦合,
 *  loading 提示用例只因排在文件第一个才通过)。自增代际:reset 之后在途
 * 探测的结果不得再回填缓存(2026-11-15)。 */
export function __resetAgentsCacheForTests(): void {
  cachedAgents = null;
  cacheGeneration += 1;
  refreshInFlight = null;
}

export interface RefreshAgentsCacheOptions {
  /**
   * 强制发起**新**探测(2026-11-15):不复用任何**普通**在途结果 ——
   * 在途单飞可能是 agent 安装**之前**发起的探测,复用它只会拿回安装
   * 前快照。唯一例外是「已有 force 发起的在途探测」:同一批强制调用
   * (多个恢复栏同时缺同一个 agent)复用它,只打一次 IPC。
   * 用途:调用方已知自己的缓存缺当前要用的条目(如恢复栏缺当前
   * `lastAgentId`)。
   */
  force?: boolean;
}

/**
 * 拉取 agents 目录并覆写缓存,返回完整结果(agents + warnings,后者由
 * SettingsAgents 落 app_log)。
 * 响应形状异常(测试 mock resolve undefined 等)时不动缓存、返回 null ——
 * 与「读失败保持旧缓存」语义一致,不让一次坏响应清掉可用快照。
 *
 * 在途单飞:同代并发调用共享同一次探测(见 refreshInFlight 注释)。
 */
export function refreshAgentsCache(
  options?: RefreshAgentsCacheOptions,
): Promise<AgentsListResult | null> {
  const force = options?.force === true;
  // 复用条件(严格):
  // - 普通调用:同代在途即可(包括 force 发起的探测 —— 它比缓存新)。
  // - 强制调用:**只**复用 force 发起的在途探测。普通在途探测的发起
  //   时间无法证明晚于安装完成(cache=null 时更是无从判断),一律不复用。
  if (
    refreshInFlight
    && refreshInFlight.generation === cacheGeneration
    && (!force || refreshInFlight.forced)
  ) {
    return refreshInFlight.promise;
  }
  if (force) cacheGeneration += 1;
  const generation = cacheGeneration;
  const promise = probeAgents(generation);
  refreshInFlight = { generation, forced: force, promise };
  return promise;
}

async function probeAgents(generation: number): Promise<AgentsListResult | null> {
  try {
    const r = await agentsList();
    if (!r || !Array.isArray(r.agents)) return null;
    // 旧代际(被 reset / 被强制新探测超越)不发布:结果仍交给自己的
    // 调用方,但不碰缓存。
    if (generation === cacheGeneration) cachedAgents = r.agents;
    return r;
  } finally {
    // 探测结束即释放单飞槽位 —— 之后的新调用要能发起**新**探测,
    // 而不是复用一个已经落地的旧结果。只释放自己占的槽位:被强制探测
    // 取代的旧探测不得清掉新探测的在途标记。
    if (refreshInFlight?.generation === generation) refreshInFlight = null;
  }
}
