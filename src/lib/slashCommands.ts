// slash 命令菜单注册表(2026-08-18):Composer 输入 / 时唤出的可选命令
// 清单 + 前缀过滤。只列 kaya 自身命令(/agents、/help);转发给绑定
// agent 的未知 /命令 动态不可枚举,不进菜单 —— filter 0 命中时菜单不弹,
// 输入照常走 tryChatCommand 的转发路径,两路径互不干扰。
// 同步点:新增 kaya 命令时,本表与 chatCommands.ts tryChatCommand 的
// 执行分支必须一起改(菜单只是入口,执行仍在 tryChatCommand)。
// spec: docs/superpowers/specs/2026-08-18-slash-command-menu-design.md

export interface SlashCommand {
  /** 命令名(不含 / 前缀),如 "agents"。 */
  name: string;
  /** i18n key(chat namespace),菜单项描述文案。 */
  descriptionKey: string;
}

export const SLASH_COMMANDS: readonly SlashCommand[] = [
  { name: "agents", descriptionKey: "commands.descAgents" },
  { name: "compact", descriptionKey: "commands.descCompact" },
  { name: "help", descriptionKey: "commands.descHelp" },
  { name: "new", descriptionKey: "commands.descNew" },
  { name: "sessions", descriptionKey: "commands.descSessions" },
  { name: "memory", descriptionKey: "commands.descMemory" },
];

/** 菜单弹出门禁 + 前缀过滤:仅当输入是「/ + 无空白命令名片段」时返回
 *  匹配结果(大小写不敏感);带参数(含空格)或非 / 开头返回空数组。
 *  空查询(裸 "/")返回全部命令。 */
export function filterSlashCommands(text: string): SlashCommand[] {
  if (!/^\/\S*$/.test(text)) return [];
  const q = text.slice(1).toLowerCase();
  return SLASH_COMMANDS.filter((c) => c.name.startsWith(q));
}
