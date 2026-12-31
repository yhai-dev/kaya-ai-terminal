// toolErrorDisplay(2026-09-07,简单有效原则)—— 把 Rust policy/safety
// gate 的 deny reason 前缀映射成用户可读文案的 i18n key。
//
// 背景:run_shell 4-stage pipeline 的 deny reason 形如
//   `[policy:allowlist-miss] base command 'foo' is not in any allowlist table`
// 7 个 `[stage:subcategory]` 前缀是 PRIVACY.md 契约,给 LLM 把 deny 映射回
// 具体规则用的(system prompt / rules_prose 同源)。用户看到这串英文无法
// 行动 —— banner 上屏改为一句人话(本模块给出 key,MessageItem 渲染),
// 原始错误全文放进 title tooltip,排查面不丢。
//
// 注意:本表只负责「显示层」映射,不改任何 gate 行为;新增 deny 子类时
// Rust(policy.rs DenySubcategory)+ TS 镜像(runShellPolicy.ts)+ 本表
// 三处要同 PR 更新。
//
// 刻意不覆盖(2026-09-07 review round-2 D3,决策记录):v2.x 工具自造的
// `[safety:size]`(terminal_write 超 4KB)/ `[safety:control-chars]` /
// `[safety:config]`(agent_config 禁改键)三个前缀**不在**本表 —— 它们
// 不属于 PRIVACY.md 的 7 前缀 LLM 契约(F6 tripwire 把本表锁死在 7 条
// canonical 前缀上),且括号后已是中文可行动文案(「text 超过 4096 字节
// 上限」等),toast 原文上屏可读。若未来要收口,需同时:扩本表 + 加
// i18n key + 把 F6 tripwire 从「精确相等」改成「7 条 canonical 为子集」+
// 扩 localeCatalog 清单。

/** deny 前缀 → i18n key(chat 命名空间 message.tool.*)。
 *  导出供 toolErrorDisplay.test.ts 与 runShellPolicy 的 DENY_PREFIXES
 *  做跨表 tripwire(7 前缀表的唯一可信 TS 源是 audit-judge 镜像;
 *  本表漂移时 banner 静默退化英文,测试锁住)。 */
export const DENY_PREFIX_KEY: Readonly<Record<string, string>> = {
  "[safety:dangerous]": "message.tool.denyDangerous",
  "[safety:repl]": "message.tool.denyRepl",
  "[safety:operation]": "message.tool.denyOperation",
  "[policy:blacklist]": "message.tool.denyBlacklist",
  "[policy:allowlist-miss]": "message.tool.denyAllowlistMiss",
  "[policy:trusted-read-miss]": "message.tool.denyTrustedReadMiss",
  "[policy:trusted-download-miss]": "message.tool.denyTrustedDownloadMiss",
};

/** 错误串以 7 个 deny 前缀之一开头时返回对应 i18n key,否则返回 null
 *  (调用方回落原文上屏)。前缀必须在字符串开头 —— 正文里提到前缀的
 *  普通错误不误映射。 */
export function friendlyToolErrorKey(error: string): string | null {
  for (const prefix of Object.keys(DENY_PREFIX_KEY)) {
    if (error.startsWith(prefix)) return DENY_PREFIX_KEY[prefix]!;
  }
  return null;
}
