// IM 渠道 tab 标题快照同步(2026-09-06,任务 6):boot 时 + store 中
// tab/pane 标题变化时,把全量 (paneId, 展示标签) 推给 Rust 的
// channel_set_tab_titles —— IM 通知 / host 注入文本 / 授权卡片 detail
// 的 tab 展示名据此取(此前 Rust 只能用裸 paneId UUID 前 8 位,用户
// 无从辨认)。
//
// 2026-10-01(授权卡片可辨识标签):推送值从 pane 标题升级为
// agentTabLabel 的组合标签(实例 ID + 项目/cwd 尾段,如
// 「Kimi Code #3 · example(example-project)」),与桌面授权卡片
// (controlGrants)看到的标签同源同组合逻辑 —— 组合逻辑只有
// agentIdentity.ts 一份,两侧零漂移(传输侧有 debounce + 整段 60
// 字符截断,边界上允许短暂延迟/截断差异,非逐字节相同)。
// 实例 ID 是 runningAgents 的
// 内存态,标题/cwd 之外的登记变化(出现 / 退出 / 显示名纠正)也要
// 触发重推,故额外订阅 runningAgents。
//
// key 命名空间:watcher view.tab_id 自 v31 起实为 paneId(codingMode.ts /
// interactionNotices / controlGrants 同一约定),Rust 侧 tab_display 按
// paneId 查表,这里也必须按 paneId 推。
//
// 清洗:agentTabLabel 内部已清洗标题分量;推送前对整段组合标签再过一遍
// sanitizeTerminalTitle —— cwd 来自 OSC 7,与标题同为 agent 可控序列,
// 组合结果里的控制符 / 换行会破坏 IM 卡片 markdown,必须按不可信输入
// 处理(桌面卡片走 React 文本节点天然免疫,IM 是纯文本协议不免疫)。
// 空结果(理论不可达,agentTabLabel 至少回退 paneId)兜底裸 paneId。
//
// Rust 侧无条件写内存表(无付费门 / 无运行态要求,渠道未运行收下亦无妨),
// 推送失败静默:不更新签名,下次标题变化自然重试。
import { useStore } from "./store";
import { channelSetTabTitles } from "./tauri";
import { agentTabLabel } from "./agentIdentity";
import { subscribeRunningAgents } from "./runningAgents";
import { sanitizeTerminalTitle } from "./text";

const DEBOUNCE_MS = 500;

let started = false;
let unsubscribe: (() => void) | null = null;
let unsubscribeAgents: (() => void) | null = null;
let debounceTimer: ReturnType<typeof setTimeout> | null = null;
/** 上次推送成功的内容签名:非标题变化(sessionId / hasForeground
 *  漂移)也会换 tabs 引用,签名不变就不重复推,省无谓 IPC。 */
let lastPushedSignature: string | null = null;

/** store.terminal.tabs → [paneId, 组合展示标签] 全量投影(顺序稳定:
 *  先 tab 序、后 tab 内 map 序)。导出供单测直接断言投影逻辑。 */
export function collectTabTitles(): Array<[string, string]> {
  const out: Array<[string, string]> = [];
  for (const tab of useStore.getState().terminal.tabs) {
    for (const pane of Object.values(tab.panes)) {
      out.push([pane.id, sanitizeTerminalTitle(agentTabLabel(pane.id)) || pane.id]);
    }
  }
  return out;
}

function signatureOf(titles: Array<[string, string]>): string {
  return titles.map(([id, t]) => `${id} ${t}`).join("\n");
}

function push(): void {
  const titles = collectTabTitles();
  const sig = signatureOf(titles);
  if (sig === lastPushedSignature) return;
  void channelSetTabTitles(titles)
    .then(() => {
      lastPushedSignature = sig;
    })
    .catch((e) => console.warn("[channel-tab-titles] push failed", e));
}

function schedulePush(): void {
  if (debounceTimer) clearTimeout(debounceTimer);
  debounceTimer = setTimeout(() => {
    debounceTimer = null;
    push();
  }, DEBOUNCE_MS);
}

/** 安装推送(App boot 调用;幂等 —— StrictMode/HMR 双跑安全,同
 *  startTaskSnapshotSync 惯例,订阅生命周期 = app 生命周期)。boot 立即
 *  全量推一次,此后 tabs 引用变化 / runningAgents 登记变化经 500ms
 *  debounce 合并推送。 */
export function startChannelTabTitlesSync(): void {
  if (started) return;
  started = true;
  push();
  unsubscribe = useStore.subscribe((s, prev) => {
    if (s.terminal.tabs === prev.terminal.tabs) return;
    schedulePush();
  });
  // 实例 ID 是 runningAgents 的内存 Map(不进 zustand),tabs 引用不会因
  // 登记 / 退出 / 显示名纠正变化 —— 不订它,IM 侧标签会停在旧把手。
  unsubscribeAgents = subscribeRunningAgents(() => schedulePush());
}

/** 测试用:拆订阅、清定时器与签名缓存。 */
export function __resetChannelTabTitlesForTests(): void {
  if (debounceTimer) clearTimeout(debounceTimer);
  debounceTimer = null;
  unsubscribe?.();
  unsubscribe = null;
  unsubscribeAgents?.();
  unsubscribeAgents = null;
  started = false;
  lastPushedSignature = null;
}
