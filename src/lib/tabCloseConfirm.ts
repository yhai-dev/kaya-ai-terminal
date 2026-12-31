import { askConfirm } from "./confirmDialog";
import { resetKeyboardClosePending } from "./tauri";
import i18n from "i18next";
import {
  tabEffectiveTitle,
  type TerminalPane,
  type TerminalTab,
} from "./store";

/**
 * Round-90c: pop the in-app confirmation modal asking the user to
 * confirm closing a terminal tab / pane. Wording depends on
 * hasForeground (idle / running process) — pane 级取该 pane 的值,
 * 整 tab 级取 ANY pane(见 confirmCloseTab)。Shared by TabStrip's
 * × button + App.tsx's ⌘W hotkey so both paths call exactly the
 * same confirm + i18n logic.
 *
 * Why custom modal (round-90c) instead of plugin-dialog / window.confirm:
 *   - plugin-dialog NSAlert shows a system folder / generic icon instead
 *     of kaya's logo, and centers on the whole app window (we want the
 *     tab-close dialog centered on the SHELL PANE on the right side).
 *   - window.confirm is silently suppressed by Tauri 2 WKWebView on
 *     macOS (round-90b finding).
 *   - Custom React modal: kaya logo, shell-pane-center position, full
 *     control over Cancel behavior. The Promise resolves ONLY via the
 *     modal's OK/Cancel buttons or Esc/backdrop — no native translation
 *     layer to misinterpret the user's choice.
 *
 * `useTerminalTabs.closeTab` stays pure business logic (no confirm);
 * confirm is a UI concern and lives here.
 *
 * Async-by-design: both callers fire-and-forget the returned promise —
 * TabStrip's onClick `void`s it (closeTab is already async); App.tsx's
 * ⌘W handler uses `void confirmClosePane(tab, pane).then(...)` (Task 6)。
 *
 * v31: title/hasForeground 下沉到 TerminalPane。`confirmCloseTab(tab)`
 * 保留给整 tab 关闭路径(TabStrip × —— closeTab kill 所有 pane,
 * hasForeground 取 ANY pane;App.tsx ⌘W 是 pane 级,Task 6),pane 级
 * 路径(EOF hook / ⌘W)用 `confirmClosePane(tab, pane)`。
 *
 * R4-J1(2026-09-02 review):pane 级路径的标题从 pane.title 改为
 * `tabEffectiveTitle(tab)` —— 单 pane tab 经 ⌘W 关闭时 tree-empty 分支
 * 移除整 tab,弹窗文案本就是「关闭 Tab "{{title}}"」,此前显示 OSC
 * 标题(如 "zsh")而 TabStrip 显示 customTitle,同一 tab 的两条关闭
 * 路径(× vs ⌘W)名字不一致。hasForeground 仍按 pane 粒度(关的是这
 * 一格,警告应反映这一格的前台进程)。
 *
 * 2026-09-18(E03):多 pane(split)场景的对象错位修补 —— ⌘W/EOF 关的
 * 是当前窗格而非整 tab,复用 tab 级文案会弹「确定要关闭 Tab "zsh" 吗?」
 * 而确认后实际只关一格,文案与行为不符。pane 数 > 1 时改用窗格级文案
 * (tabs.confirmClosePane[WithProcess],明示「当前 Tab 还有其他窗格,
 * 不会被关闭」),标题取被关 pane 自己的标题(用户据此对号入座;
 * pane.title 为空时回落 tabEffectiveTitle)。单 pane 退化场景维持
 * R4-J1 的 tab 级文案与标题(关唯一 pane = 关整 tab)。
 */
export async function confirmClosePane(
  tab: TerminalTab,
  pane: TerminalPane,
): Promise<boolean> {
  if (Object.keys(tab.panes).length > 1) {
    return askCloseConfirm(
      pane.title || tabEffectiveTitle(tab),
      pane.hasForeground,
      "pane",
    );
  }
  return askCloseConfirm(tabEffectiveTitle(tab), pane.hasForeground);
}

/** 共享的 modal 调用:message key 由 hasForeground + scope(tab 级 /
 *  pane 级,2026-09-18 E03)决定,finally 里统一 reset
 *  keyboard-close-pending flag(round-91 review fix,见下)。 */
async function askCloseConfirm(
  title: string,
  hasForeground: boolean,
  scope: "tab" | "pane" = "tab",
): Promise<boolean> {
  const key =
    scope === "pane"
      ? hasForeground
        ? "tabs.confirmClosePaneWithProcess"
        : "tabs.confirmClosePane"
      : hasForeground
        ? "tabs.confirmCloseWithProcess"
        : "tabs.confirmClose";
  try {
    return await askConfirm({
      message: i18n.t(key, { title }),
      title,
      position: "shell-pane-center",
    });
  } finally {
    // Round-91 review fix: 不管用户 resolve(true/false),都立刻
    // reset isKeyboardClosePending flag。理由:flag 的 200ms auto-reset
    // 窗口内,用户可能从 ⌘W confirm 切换到点 X 按钮(改主意了,
    // 想用 X 关整个 app 而不是 confirm 关 tab)。如果 flag 还
    // 留在,X 触发的 close-requested 会被错误地按 ⌘W 拦截语义
    // 处理("intercept"),窗口不会响应 X。reset 后 X 走正常
    // confirm 路径,UX 更直接。
    //
    // 副作用:trailing close-requested (macOS native ⌘W 触发的
    // performClose)如果用户已经 resolve cancel 之后再到达,会
    // 走 X-button confirm 路径(不是 ⌘W 拦截)。这是更友好的
    // 行为 —— 用户已经处理完 ⌘W intent,后续 close-requested
    // 视为新的 X-button 事件,弹独立 confirm。
    resetKeyboardClosePending();
  }
}

/**
 * 整 tab 关闭确认(TabStrip × 用;App.tsx ⌘W 走 pane 级
 * `confirmClosePane`)。closeTab 会 kill 掉 tab 内所有 pane,所以
 * hasForeground 取 ANY pane(round-2 review fix:split tab 下非
 * active pane 跑着 vim、active pane idle 时,旧实现只看 active pane
 * 会漏报 "process running" 警告);title 取 `tabEffectiveTitle(tab)` ——
 * 与 TabStrip 显示完全一致(v40:tab 重命名后 customTitle 优先,
 * 终审 I-2 修复:此前用 active pane.title,重命名的 tab 确认弹窗
 * 还显示旧 pane 标题),corrupt state(activePaneId 悬空 / 零 pane)
 * 时回落中性 "shell" —— confirm 绝不能因为 store 形状异常而跳过。
 */
export function confirmCloseTab(tab: TerminalTab): Promise<boolean> {
  const anyForeground = Object.values(tab.panes).some(
    (p) => p.hasForeground,
  );
  return askCloseConfirm(tabEffectiveTitle(tab), anyForeground);
}
