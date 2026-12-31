// @ mention 菜单(2026-09-16):Composer 输入 @ 时唤出「当前运行中的
// agent」列表,选中即绑定(bindAgentTarget,与 /agents 卡片同入口),
// 之后消息经既有绑定路径转给该 agent,无需手动 /agents。
// 数据源是 runningAgents 注册表(watcher 实时增量,比 /agents 卡片的
// codingTargets IPC 更实时);本文件只有「@token 门禁 + 过滤」纯函数,
// 菜单状态与键盘交互在 Composer.tsx(照 slash 命令菜单模式)。

import type { RunningAgentInfo } from "./runningAgents";
import { isTerminalOnlyAgent } from "./antigravity";

export interface AgentMentionState {
  /** @token 的起始下标(@ 字符位置),选中后据此把 token 补全为
   *  完整的「@实例ID 」带入输入框(2026-09-16 起;初版是剥掉 token)。 */
  tokenStart: number;
  /** @ 之后的查询串(可能为空)。 */
  query: string;
  /** 过滤后的候选(顺序沿用 listRunningAgents:waiting 优先)。 */
  matches: RunningAgentInfo[];
}

/** 菜单弹出门禁 + 过滤:仅当文本末尾处于「@token」中(@ 前是行首或
 *  空白,token 内不含空白与第二个 @)时返回状态,否则 null(菜单不弹)。
 *  匹配对 displayName / instanceId / agentId 做大小写不敏感的子串匹配
 *  (中文名按子串比前缀更友好);空查询(裸 "@" 或 "@ "前的 "@")返回全部。
 *  2026-09-17:extraText 提供额外可搜文本(cwd / tab 标题)——菜单已经
 *  展示目录,过滤必须能按目录命中,否则「看得见搜不到」。
 *  2026-09-19 两级匹配:identityText(项目标签)并入身份字段。**身份
 *  字段(显示名/实例ID/agentId/项目)有命中时只显示身份命中项**——
 *  cwd 字母覆盖太广,短查询(@u)会被目录子串淹没、看起来就像「不过
 *  滤」(实测:@u 命中 ~/Downloads/yunhou 的 u);无身份命中
 *  才回落到身份 ∪ 上下文的宽匹配(目录过滤能力保留)。
 *  2026-10-16(跨机协同 Task 12):远程实例的 origin.deviceName 并入身份
 *  字段(对端可控文本,纯匹配用途)—— 菜单第二行标设备,「看得见搜得到」。 */
export function filterAgentMentions(
  text: string,
  agents: RunningAgentInfo[],
  extraText?: (a: RunningAgentInfo) => string,
  identityText?: (a: RunningAgentInfo) => string,
): AgentMentionState | null {
  const m = /(?:^|\s)@([^\s@]*)$/.exec(text);
  if (!m) return null;
  const query = m[1]!;
  const tokenStart = text.length - query.length - 1;
  const q = query.toLowerCase();
  const candidates = agents.filter((a) => !isTerminalOnlyAgent(a.agentId));
  if (!q) return { tokenStart, query, matches: candidates };
  const hit = (f: string) => f.toLowerCase().includes(q);
  const identityFields = (a: RunningAgentInfo) => [
    a.displayName,
    a.instanceId,
    a.agentId,
    // 远程实例(Task 12):设备名是身份字段(菜单第二行标设备,两级匹配
    // 复用 —— 设备名命中也压制他人 cwd 宽命中)。
    ...(a.origin ? [a.origin.deviceName] : []),
    ...(identityText ? [identityText(a)] : []),
  ];
  const identityHits = candidates.filter((a) => identityFields(a).some(hit));
  if (identityHits.length > 0) {
    return { tokenStart, query, matches: identityHits };
  }
  const matches = candidates.filter((a) =>
    [...identityFields(a), ...(extraText ? [extraText(a)] : [])].some(hit),
  );
  return { tokenStart, query, matches };
}
