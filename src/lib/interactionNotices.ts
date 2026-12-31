// B 工作流(2026-08-16):tab 内 AI CLI「等待交互确认」的前端镜像 + 通知卡片流。
// Rust watcher(interaction_watch_tauri.rs)经 tui:interaction 事件驱动;
// 卡片是 UI-only 消息(结构性不进 LLM context,同 grantRequest 卡片)。
// 角标镜像:pane_id → { msgId, badge }(Rust wire 的 tab_id 实为 paneId,
// 2026-08-20 失配修复)—— badge=false(dismissed)时保留 msgId 映射,
// 后续内容变化能翻回 pending,resolved 能翻终态。
// 消息历史与待处理抽屉共用卡片；应答必须复验捕获的原实例和菜单身份。
import { useStore, paneLabel, type InteractionNotice } from "./store";
import { getRunningAgent } from "./runningAgents";
import { showToast } from "./toast";
import { answerCurrentInteraction, captureInteractionSource, interactionSource, interactionSessionCurrent, sameWaitingDecision } from "./interactionIdentity";
import { agentInteractionUnavailableReason, canAnswerAgentInteraction } from "./agentAccess";

// 2026-09-14 三处统一把手(spec §3):通知卡片 tab_label 优先用运行中
// agent 的结构化实例 ID(`<display_name> #序号`,与侧栏卡片 / Chat 绑定
// 标识同把手);agent 未登记进 runningAgents(boot 盲窗等)时回退
// paneLabel,行为对旧路径零回归。
function noticeTabLabel(paneId: string): string {
  return getRunningAgent(paneId)?.instanceId ?? paneLabel(paneId);
}

interface WaitEntry {
  msgId: string;
  badge: boolean;
  /** 重发卡片所需的事件数据(卡片被会话清空/消息上限淘汰后孤儿对账用)。 */
  agentId: string;
  excerpt: string;
  options: { key: string; label: string }[];
  notice?: InteractionNotice;
}

const waiting = new Map<string, WaitEntry>(); // pane_id → entry
const subscribers = new Set<() => void>();

export function subscribeInteractions(fn: () => void): () => void {
  subscribers.add(fn);
  return () => {
    subscribers.delete(fn);
  };
}

export function isInteractionWaiting(tabId: string): boolean {
  return waiting.get(tabId)?.badge === true;
}

// 卡片里的 {{tab}} 用 store.paneLabel 解析 pane 标题(2026-08-20 起
// 单一实现,chatCommands 重导出同一份;此前本模块按 tab.id 查,split
// pane 下落空成裸 paneId)。

/** tui:interaction 事件入口。"idle"/"busy"(coding 模式扩 union)对本模块是
 *  no-op —— 通知卡片流只关心 waiting/resolved,idle/busy 由 codingMode.ts 消费。
 *  "agent_appeared" 同样 no-op(2026-08-21);"agent_exited" 按 resolved 处理:
 *  agent 进程退出后,挂着的审批卡是 stale(菜单随进程死了,永远等不到
 *  resolved 配对),直接翻终态清角标。"status_update"(2026-09-20)是
 *  状态栏字段变化,只由 runningAgents 侧栏消费,这里 no-op。 */
export function handleInteractionEvent(evt: {
  kind: "waiting" | "resolved" | "idle" | "busy" | "agent_appeared" | "agent_exited" | "status_update";
  tab_id: string;
  agent_id: string;
  excerpt: string;
  options?: { key: string; label: string }[];
}): void {
  const st = useStore.getState();
  if (
    evt.kind === "idle" ||
    evt.kind === "busy" ||
    evt.kind === "agent_appeared" ||
    evt.kind === "status_update"
  )
    return;
  if (evt.kind === "resolved" || evt.kind === "agent_exited") {
    const entry = waiting.get(evt.tab_id);
    if (entry) {
      const m = st.messages.find((x) => x.id === entry.msgId);
      if (m?.interactionNotice && m.interactionNotice.status !== "resolved") {
        st.updateMessage(entry.msgId, {
          interactionNotice: { ...m.interactionNotice, status: "resolved" },
        });
      }
      waiting.delete(evt.tab_id);
      notify();
    }
    return;
  }
  // waiting
  const options = evt.options ?? [];
  const entry = waiting.get(evt.tab_id);
  if (entry) {
    // 同 tab 新内容:更新原卡片 excerpt;dismissed/focused 翻回 pending
    // (新内容 = 新决策点),角标恢复。answered 的卡片也翻回 pending —
    // 菜单没关闭反而变了内容,说明上一个选择没生效或来了新菜单。
    const m = st.messages.find((x) => x.id === entry.msgId);
    const agent = getRunningAgent(evt.tab_id);
    const unavailableReason = agent ? agentInteractionUnavailableReason(agent) : undefined;
    const deviceName = agent?.origin?.deviceName;
    if (m?.interactionNotice) {
      const notice = captureInteractionSource({
          ...m.interactionNotice,
          agent_id: evt.agent_id,
          excerpt: evt.excerpt,
          options,
          status: "pending",
          ...(deviceName ? { deviceName } : {}),
          ...(unavailableReason ? { unavailableReason } : { unavailableReason: undefined }),
        }, agent);
      st.updateMessage(entry.msgId, { interactionNotice: notice });
      waiting.set(evt.tab_id, { ...entry, badge: true, agentId: evt.agent_id, excerpt: evt.excerpt, options, notice });
    } else {
      waiting.set(evt.tab_id, { ...entry, badge: true, agentId: evt.agent_id, excerpt: evt.excerpt, options });
    }
    notify();
    return;
  }
  const agent = getRunningAgent(evt.tab_id);
  const unavailableReason = agent ? agentInteractionUnavailableReason(agent) : undefined;
  const deviceName = agent?.origin?.deviceName;
  const notice = captureInteractionSource({
      tab_id: evt.tab_id,
      tab_label: noticeTabLabel(evt.tab_id),
      agent_id: evt.agent_id,
      excerpt: evt.excerpt,
      options,
      status: "pending",
      ...(deviceName ? { deviceName } : {}),
      ...(unavailableReason ? { unavailableReason } : {}),
    }, agent);
  const msgId = st.pushMessage({ role: "assistant", content: "", interactionNotice: notice });
  waiting.set(evt.tab_id, { msgId, badge: true, agentId: evt.agent_id, excerpt: evt.excerpt, options, notice });
  notify();
}

/** 卡片 [忽略]:卡片翻 dismissed,角标清除;新内容到来会翻回 pending。 */
export function dismissInteraction(messageId: string): void {
  const st = useStore.getState();
  const notice = st.messages.find((m) => m.id === messageId)?.interactionNotice;
  if (!notice || notice.status !== "pending") return;
  st.updateMessage(messageId, { interactionNotice: { ...notice, status: "dismissed" } });
  const entry = waiting.get(notice.tab_id);
  if (entry) {
    waiting.set(notice.tab_id, { ...entry, badge: false });
    notify();
  }
}

/** 卡片选项点击(2026-08-17):把所选菜单键写回 TUI —— chat 里直接
 *  完成确认,不必切 tab。成功:卡片翻 answered(resolved 事件随后翻
 *  终态),角标清除;失败(Rust 复验拒绝:菜单已关闭/选项失效等)
 *  toast 原话,卡片保持 pending 让用户重新决策。
 *  重读守卫:await 期间卡片可能已被 resolved/新 waiting 翻过,只在
 *  仍是 pending 时回写 answered。 */
export function canAnswerInteraction(notice: InteractionNotice): boolean {
  const source = interactionSource(notice);
  const current = getRunningAgent(notice.tab_id);
  return notice.status === "pending" && !!source && interactionSessionCurrent(source)
    && sameWaitingDecision(source.agent, current) && canAnswerAgentInteraction(current!);
}

/** 交互卡当前不可应答的原因（实时实例状态优先，回退卡片快照原因）。 */
export function interactionUnavailableReason(notice: InteractionNotice): string | undefined {
  const current = getRunningAgent(notice.tab_id);
  if (current) return agentInteractionUnavailableReason(current);
  return notice.unavailableReason;
}

export async function answerInteraction(messageId: string, key: string, expected?: InteractionNotice): Promise<void> {
  const st = useStore.getState();
  const notice = st.messages.find((m) => m.id === messageId)?.interactionNotice;
  if (!notice || (expected && expected !== notice) || !canAnswerInteraction(notice)
    || !notice.options?.some((option) => option.key === key)) return;
  let label: string | undefined;
  try {
    label = await answerCurrentInteraction(interactionSource(notice)!, key);
  } catch (e) {
    showToast("error", e instanceof Error ? e.message : String(e));
    return;
  }
  if (label === undefined) return;
  const current = useStore.getState().messages.find((m) => m.id === messageId)?.interactionNotice;
  if (!current || current !== notice || current.status !== "pending") return;
  st.updateMessage(messageId, {
    interactionNotice: { ...current, status: "answered", answer_label: label },
  });
  const entry = waiting.get(notice.tab_id);
  if (entry) {
    waiting.set(notice.tab_id, { ...entry, badge: false });
    notify();
  }
}

/** pane 生命周期终点的清理(closePaneCore / closeTabCore 经
 *  dropPaneAgentMirrors 调用,2026-08-20 起按 paneId):只把角标
 *  翻 false,保留 msgId 映射 —— watcher 最长 2s 后才 emit tab-gone
 *  resolved,若此处直接 delete,迟到的 resolved 找不到 entry 变 no-op,
 *  卡片会永远卡 pending(review Important-1)。保留映射后 resolved 经
 *  entry 找到卡片翻终态并自然 delete。 */
export function removeInteractionNotice(tabId: string): void {
  const entry = waiting.get(tabId);
  if (entry?.badge) {
    waiting.set(tabId, { ...entry, badge: false });
    notify();
  }
}

/** 启用 ObservationFeed 时仍以「已忽略 / 已在卡片作答」抑制角标，直到新 waiting 到达或条目清理。 */
export function isInteractionBadgeSuppressed(tabId: string): boolean {
  const entry = waiting.get(tabId);
  return Boolean(entry && !entry.badge);
}

export function __resetInteractionsForTests(): void {
  waiting.clear();
  subscribers.clear();
}

function notify(): void {
  for (const fn of Array.from(subscribers)) fn();
}

// 孤儿对账(2026-08-17 修复):waiting entry 的 msgId 指向 messages 里的
// 通知卡片,但 startNewChatSession 会清空 messages、capMessages 会淘汰最旧
// 消息 —— 卡片消失后 entry 即成孤儿:waiting 事件走「entry 已存在」分支,
// messages.find 落空,永不补卡,角标永远无卡(事件是转移触发的,不自愈)。
// 这里把镜像当作「messages 里 pending 卡片」的派生态:messages 引用变化时
// 检查 tracked msgId 是否还在;badge=true(仍在等待)的孤儿直接补一张新
// pending 卡,badge=false(已忽略/聚焦/关 tab 途中)的孤儿清掉 entry ——
// 若 tab 仍在等待,下一个 waiting 事件会走「无 entry」分支重新发卡。
// 订阅而非改 store:startNewChatSession / App.tsx 幽灵 session / capMessages
// 三条路径自动全覆盖,且避免 store ↔ 镜像模块的循环依赖。
function reconcileWaitingCards(): void {
  if (waiting.size === 0) return;
  const st = useStore.getState();
  for (const [tabId, entry] of Array.from(waiting)) {
    if (st.messages.some((m) => m.id === entry.msgId)) continue;
    if (!entry.badge) {
      waiting.delete(tabId);
      continue;
    }
    // 先删再补:pushMessage 的 set 会同步触发本订阅(嵌套对账),
    // 若条目还在 map 里会被误判仍为孤儿 → 无限递归。
    waiting.delete(tabId);
    const msgId = st.pushMessage({
      role: "assistant",
      content: "",
      interactionNotice: entry.notice ?? {
        tab_id: tabId,
        tab_label: noticeTabLabel(tabId),
        agent_id: entry.agentId,
        excerpt: entry.excerpt,
        options: entry.options,
        status: "pending",
      },
    });
    waiting.set(tabId, { ...entry, msgId });
    // 每次调用只补一张卡就返回(round-2 review Important-1,同
    // controlGrants.ts):pushMessage 同步再触发本订阅,嵌套调用拿着最新
    // state 依次处理其余孤儿(含剩余的 badge=false 清理),自然终止。
    // 带 st 快照继续迭代会把嵌套已补卡的条目误判成孤儿 → 重复卡。
    return;
  }
}

useStore.subscribe((s, prev) => {
  if (s.messages !== prev.messages) reconcileWaitingCards();
});
