// pane 可辨识标签的单一组合实现(2026-10-01):桌面授权卡片
// (controlGrants)与 IM 渠道 tab 标题快照(channelTabTitles → Rust
// tab_titles → 飞书/企微/Slack 授权卡片 detail)共用,两侧同源同组合
// 逻辑(IM 侧另经 debounce 快照 + 整段 60 字符截断,边界上允许短暂
// 延迟/截断差异;授权指纹仍用裸 paneId,与展示标签解耦)。
//
// 背景:pane 默认标题是进程名(三个 tab 同叫「kimi」),裸标题在多
// 实例下无法区分「在给哪个 agent 授权」。组合:
//   handle  = 运行中 agent 实例 ID(`Kimi Code #3`,与侧栏卡片 / Chat
//             绑定同一把手;未登记回退 tab 重命名 / pane 标题 / 裸 paneId)
//   context = 项目标签 + cwd 尾段(路径基名),如 `example(example-project)`
// 结果示例:「Kimi Code #3 · example(example-project)」。
import { useStore, findPaneById } from "./store";
import { getRunningAgent } from "./runningAgents";
import { cwdDisplayParts } from "./cwdUtil";
import { sanitizeTerminalTitle } from "./text";

/** 分量清洗(所有分量统一走):剥控制字符 + 折叠空白
 *  (sanitizeTerminalTitle),再剥 markdown 元字符 `[ ] < >` —— 标签会
 *  进飞书 lark_md / Slack mrkdwn 渲染上下文(授权卡片 detail 是安全
 *  决策界面),而 cwd 与 OSC 标题是 agent 可控文本,`[t](https://…)` /
 *  `<url|t>` / `<!here>` 会在卡片里渲染成可点击链接 / 提及
 *  (2026-10-01 发版 review I-1)。模板自身的 `project(cwdTail)` 圆括号
 *  不受影响:分量里没有方括号就拼不出链接语法。桌面侧走 React 文本
 *  节点天然免疫,剥除只是极罕见合法字符的损失,可接受。
 *  分量层不做长度截断(project 在 store 有 64 cap;整段标签进 IM 前
 *  channelTabTitles 还有一道 60 截断),max 只是 sanitize 的兜底上限。 */
function cleanPart(s: string | undefined | null, max = 200): string {
  return sanitizeTerminalTitle(s, max).replace(/[\[\]<>]/g, "");
}

/** 组合标签的纯函数核(2026-10-01 晚场:@ mention 补全文本也用同一
 *  组合 —— 输入框里的 `@…` 与授权卡片标签一致;Composer 手里已有
 *  实例 ID / project / cwd,不需要也不该再回读注册表与 store)。
 *  cwdBase 取路径基名;home / 根目录尾段没有区分价值(「· ~」是纯
 *  噪音),视同无尾段。 */
export function formatAgentLabel(
  handle: string,
  project: string | undefined,
  cwdBase: string,
  /** 跨机协同(2026-10-15,Task 8):远程目标的来源设备名,追加为
   *  ` @ <设备名>` 尾段(同样过 cleanPart —— 设备名是对端可控文本)。 */
  originDeviceName?: string,
): string {
  // handle 防御性同洗:实例 ID 是注册表把手(可信),标题路径调用方
  // 已洗;`|| handle` 只在「整串全是元字符」的病态输入下兜底(剥空后
  // 残留的括号没有方括号配对,拼不出链接语法,IM 侧仍安全)。
  const h = cleanPart(handle) || handle;
  const proj = project ? cleanPart(project) || undefined : undefined;
  const base = cleanPart(cwdBase);
  const cwdTail = base && base !== "~" && base !== "/" ? base : "";
  const context =
    proj && cwdTail && cwdTail !== proj
      ? `${proj}(${cwdTail})`
      : (proj ?? (cwdTail && cwdTail !== h ? cwdTail : ""));
  const label = context ? `${h} · ${context}` : h;
  const device = originDeviceName ? cleanPart(originDeviceName) : "";
  return device ? `${label} @ ${device}` : label;
}

/** paneId → 组合可辨识标签。pane 已关闭(查不到)时回退裸 paneId
 *  (runningAgents 对 store 外的 pane 有 findPaneById 守卫,实例把手
 *  在该路径不可达)。
 *  标题分量过 cleanPart(OSC 标题是 agent 可控文本,进 IM 前按不可信
 *  输入处理,与 channelTabTitles 既有清洗同口径);清洗后为空(病态
 *  标题,如整串只有元字符)回退裸 paneId。 */
export function agentTabLabel(paneId: string): string {
  const found = findPaneById(useStore.getState().terminal.tabs, paneId);
  const custom = found?.tab.customTitle?.trim();
  const title = cleanPart(custom || found?.pane.title, 60);
  const handle = getRunningAgent(paneId)?.instanceId ?? (title || paneId);
  const cwdBase = found ? cwdDisplayParts(found.pane.cwd).base : "";
  return formatAgentLabel(handle, found?.pane.project, cwdBase);
}
