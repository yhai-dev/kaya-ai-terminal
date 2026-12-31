export type ToastKind = "error" | "warning" | "info";

export interface ToastAction {
  /** 按钮文案(已本地化)。 */
  label: string;
  /** 点击回调(抛错不阻断 toast 关闭)。 */
  onClick: () => void;
}

export interface Toast {
  id: string;
  kind: ToastKind;
  text: string;
  /** 可选行动按钮(2026-10-21 通用 Agent 配置优化的安装引导用:
   *  「要分析一下配置吗?」需要一个能点的出口)。 */
  actions?: ToastAction[];
}

type Listener = (toasts: Toast[]) => void;

const toasts: Toast[] = [];
const listeners = new Set<Listener>();
let counter = 0;
const AUTO_DISMISS_MS = 5000;
/** toast id → 自动消失定时器句柄(去重重置 / dismissToast / clearAllToasts
 *  时清理,防悬空定时器)。 */
const dismissTimers = new Map<string, ReturnType<typeof setTimeout>>();

/** 给指定 toast 挂/重挂 5s 自动消失定时器(去重命中时重置用)。 */
function armDismissTimer(id: string, durationMs: number = AUTO_DISMISS_MS): void {
  const prev = dismissTimers.get(id);
  if (prev) clearTimeout(prev);
  dismissTimers.set(
    id,
    setTimeout(() => dismissToast(id), durationMs),
  );
}

export function showToast(kind: ToastKind, text: string): void {
  pushToast(kind, text, undefined, AUTO_DISMISS_MS);
}

/** 带行动按钮的 toast(自动消失时长可覆盖)。 */
export function showToastWithAction(
  kind: ToastKind,
  text: string,
  actions: ToastAction[],
  durationMs: number = AUTO_DISMISS_MS,
): void {
  pushToast(kind, text, actions, durationMs);
}

function pushToast(
  kind: ToastKind,
  text: string,
  actions: ToastAction[] | undefined,
  durationMs: number,
): void {
  // 2026-08-29 事故修复(v2.1.7 coding watcher toast 循环刷屏):相同
  // kind + text 的 toast 仍存活时不重复推入,只把它的自动消失计时器
  // 重置(从最近一次调用起重新计 5s)。去重是纵深防御 —— 入口闸 / 冷却
  // 之外,任何未来的循环故障都不会再刷屏。
  const existing = toasts.find((t) => t.kind === kind && t.text === text);
  if (existing) {
    armDismissTimer(existing.id, durationMs);
    return;
  }
  const id = `t${++counter}`;
  toasts.push({ id, kind, text, ...(actions ? { actions } : {}) });
  listeners.forEach((l) => l([...toasts]));
  armDismissTimer(id, durationMs);
}

export function dismissToast(id: string): void {
  const timer = dismissTimers.get(id);
  if (timer) {
    clearTimeout(timer);
    dismissTimers.delete(id);
  }
  const idx = toasts.findIndex((t) => t.id === id);
  if (idx >= 0) toasts.splice(idx, 1);
  listeners.forEach((l) => l([...toasts]));
}

export function subscribeToasts(l: Listener): () => void {
  listeners.add(l);
  l([...toasts]);
  return () => { listeners.delete(l); };
}

export function clearAllToasts(): void {
  for (const t of dismissTimers.values()) clearTimeout(t);
  dismissTimers.clear();
  toasts.length = 0;
  listeners.forEach((l) => l([...toasts]));
}

export const toast = {
  error: (text: string) => showToast("error", text),
  warning: (text: string) => showToast("warning", text),
  info: (text: string) => showToast("info", text),
  /** 带行动按钮的提示(2026-10-21 配置优化安装引导)。 */
  action: (
    text: string,
    actions: ToastAction[],
    durationMs?: number,
  ) => showToastWithAction("info", text, actions, durationMs),
};
