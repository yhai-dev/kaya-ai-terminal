// v22 / round-100: Shell 重连 → D1 路径。
//
// Round-100 (2026-07-09): 之前的 reconnectShell 直接 createShellSession
// 不传 cols/rows,PTY 又是 200x50 fallback。Claude Code 之类在 reconnect 后
// 启动的 TUI 也会读错的 cols。现在 reconnect 翻 status="pending" +
// sessionId="" 走 Terminal.tsx::mount effect 的 D1 路径 —— 跟 boot / ⌘T
// 完全一致,PTY 永远是 measured cols。
//
// 这是 App.tsx / Terminal.tsx / Settings.tsx 都要调的逻辑,放一个公共 helper 避免重复。
//
// 错误处理哲学:
//   - 旧 session 关不掉是常见情况(master 已经被 PTY 释放了),swallow。
//   - reconnectShell 本身总是返回 ok:true(只标记 "reconnect initiated")。
//     实际 PTY 重建走 D1 effect —— 成功 → tab.status="alive",失败 →
//     tab.status="dead"(TabStrip 显示 dead 状态;重连入口:dead pane
//     内就地按钮(v3.0.9 起)+ Settings「立即重连」)。如果 reconnectShell
//     想等 D1 实际完成再返回,会卡死:Terminal.tsx 的 D1 effect deps 是
//     `[tab.id, tab.cwd]`,故意不包含 `tab.status`(否则 setTabSessionId
//     翻 status pending→alive 会触发 cleanup 杀掉 in-flight RAF + read
//     scrollback,见 round-100 注释)。reconnectShell 翻 status=pending
//     不会让 D1 重新跑 —— 所以 polling 永远等不到,会 timeout 10s。
//     结论:reconnectShell 只管"发起",实际结果由 D1 + tab.status 决定。

import i18n from "i18next";
import { useStore, getActivePane, findPaneById } from "./store";
import {
  detachSessionAndDropScanner,
  killSessionAndDropScanner,
  resetScrollbackState,
} from "./terminalTabs";
import {
  isHostedSession,
  isSurvivingHostedPane,
} from "./ptyHostState";
import { removeRunningAgent } from "./runningAgents";
import { hasDeferredResume, removeGrant, removePendingGrantRequest } from "./controlGrants";
import { removeInteractionNotice } from "./interactionNotices";
import { normalizeTodoListOnAgentExit } from "./handoffDispatch";
import { toast } from "./toast";

export interface ReconnectResult {
  ok: boolean;
  error?: string;
}

/**
 * v22 / round-100: reconnect a single pane's PTY session via D1.
 *
 * Returns `ok: true` after flipping the pane to status="pending" + clearing
 * sessionId. The Terminal.tsx::mount D1 effect takes over and creates the
 * new PTY at measured cols/rows. If D1 succeeds, pane.status flips to
 * "alive" automatically; if it fails, pane.status flips to "dead" — the
 * TabStrip shows the pane's dead state, and the pane itself renders an
 * in-place reconnect button (v3.0.9; Settings 「立即重连」 also works).
 *
 * v31 / Task 4: 参数语义从 tabId 切到 paneId(status/sessionId 已下沉
 * 到 pane)。
 *
 * @param paneId — which pane to reconnect. If omitted, falls back to the
 *                active tab's active pane (legacy v21 single-PTY callers).
 */
export async function reconnectShell(paneId?: string): Promise<ReconnectResult> {
  const state = useStore.getState();
  const activeTab = state.terminal.tabs.find(
    (t) => t.id === state.terminal.activeTabId,
  );
  const targetPaneId = paneId ?? (activeTab ? getActivePane(activeTab)?.id : undefined);
  if (!targetPaneId) {
    return { ok: false, error: "no pane to reconnect" };
  }
  const targetPane = findPaneById(state.terminal.tabs, targetPaneId)?.pane;
  if (!targetPane) {
    return { ok: false, error: `pane ${targetPaneId} not found` };
  }

  // round-126 review R4-C: pending tab → early-return, 且必须置于
  // setShellAlive(false) 之前。原因: pending tab 的 sessionId 恒为 ''
  // (setTabSessionId 原子翻 sessionId + status:'alive'), 继续走流程虽
  // 不会杀任何 PTY (if(oldId) 跳过 close), 但 setShellAlive(false) 之后
  // pending→pending 不 retrigger D1 → 全局 shellAlive 永久卡 false
  // (Composer 发送禁用 / Chat 拒发 / overlay refocus 死, 影响所有 tab),
  // 直到 reload 或别的 tab reconnect 成功。对 stuck-pending (D1 的
  // fit-bail 等 silent-bail 路径留下, 无 in-flight D1) 而言, reconnect
  // 本来就无法恢复 (master 既有 UX, 切 tab 可恢复), early-return 至少
  // 不引入 shellAlive 泄漏; 对 D1 in-flight 的 pending, early-return 让
  // 在跑的 D1 自然完成 → alive。
  //
  // 已落地 PTY 的静态历史仍在交接时,Terminal 会记录这次 reconnect;
  // 旧 attempt 释放 in-flight 槽后,仅为仍为 pending 且无 session id 的
  // 同一代际 pane 启动一次替代 D1。
  if (targetPane.status === "pending") {
    return { ok: true };
  }

  const oldId = targetPane.sessionId;
  // 先翻 shellAlive=false —— 这一步很关键:
  //   1) (2026-08-20 C2 review)旧语义:让 Terminal.tsx 的 prevAliveRef
  //      false→true 转换在 D1 成功后触发 xterm.clear()+reset()。C2 起
  //      wipe 改由本 pane 的 sessionId 替换触发(setPaneSessionId 原子
  //      翻新 sessionId),shellAlive 翻转本身不再清 xterm —— 此条不再
  //      承担 wipe 职责,翻 false 保留 2)/3) 的语义与「重连窗口内 UI
  //      呈现 dead」的视觉一致性。
  //   2) 如果用户是在 shellAlive=true 状态下主动重连(预防性),没这一步
  //      Composer 在重连窗口内保持可用(handleSend 读 shellAlive 不拒),
  //      命令可能发到刚关掉的旧 session
  //   3) 防 race:重连过程中 handleSend 检查 shellAlive 直接拒,不会发命令
  //      到刚关掉的旧 session
  state.setShellAlive(false);
  // 清旧会话的 buffering / ready / deferred history 与 handoff generation,
  // 让 D1 在新 PTY 落地后重新准备静态历史;旧 attempt 的迟到读取不得写入、
  // 清理或解锁新会话的 live buffer。
  // R3-7: 显式传 oldId —— 不等 resetScrollbackState 内部回查 store
  // (调用方手里就有, 避免软 TOCTOU: 若未来有改动先翻了 sessionId 再调,
  // 回查会拿到新 id 而漏清旧 session 的 pending chunks)。oldId 类型是
  // string, '' 由 resetScrollbackState 内部的 if(sid) 守卫处理。
  resetScrollbackState(targetPaneId, oldId);
  const preserveHostedPane =
    isSurvivingHostedPane(targetPaneId) ||
    (Boolean(oldId) && isHostedSession(oldId));
  if (preserveHostedPane) {
    if (oldId) {
      await detachSessionAndDropScanner(oldId, targetPaneId);
    }
  } else if (oldId) {
    // round-126 review R2-B: 对称 closeTab —— 释放旧 session 的 OSC 7
    // scanner,否则每次 reconnect 在 osc7ScannersBySessionId 里孤儿
    // 一个旧 sessionId 的 scanner(residual 最高 64KiB),unbounded。
    // `killSessionAndDropScanner` 共享给 closeTabCore (terminalTabs.ts)
    // 用以收紧 round-126 review C9 / REV-9 顺序约束 (await closeShell
    // 再 drop scanner)。
    await killSessionAndDropScanner(oldId);
    // 2026-09-21 死 pane 修复(review F1):kill 旧 session = pane 上的
    // agent 进程死亡,但 watcher 对 close_shell_session 走 tab-gone
    // 分支刻意不发 agent_exited(interaction_watch.rs 有测试锁死)——
    // 这是 unpin 不变量的第四条实例死亡路径,清理与 dropPaneAgentMirrors
    // 同套:授权/未决请求/waiting 镜像/注册表条目摘除 + 队列条目归位
    // 并清实例指针(否则钉着幽灵实例的条目永远等不到时机,或拿到死
    // 实例 label 发询问)。绑定(agentTarget)保留:reconnect 后用户多半
    // 在同一 pane 重启同一 agent。
    // 2026-10-23 #129(item 111):重连走 removeGrant → 连 deferred resume 一起
    // 清(授权生命周期终点:旧 PTY 已 kill,agent 进程死亡,补发回合里那句
    // 「用户已授权,请重试写入」落到新起的进程上没有意义)。这与 round-8
    // 「无声作废承诺 = 骗人」的原则冲突,故有登记时给 info 提示 —— 只在
    // 确实有登记时打扰,普通重连不出噪音。
    const hadDeferredResume = hasDeferredResume(targetPaneId);
    removeGrant(targetPaneId);
    if (hadDeferredResume) toast.info(i18n.t("chat:grants.reconnectDropped"));
    removePendingGrantRequest(targetPaneId);
    removeInteractionNotice(targetPaneId);
    removeRunningAgent(targetPaneId);
    await normalizeTodoListOnAgentExit(targetPaneId);
  }
  // round-100: 翻 status="pending" + 清 sessionId,让 Terminal.tsx mount
  // effect 接管 D1 路径(createShellSession with measured cols/rows +
  // 静态历史 → early/buffered live 交接)。Tab 必须保持 mounted(否则
  // mount effect 不会跑)—— round-92 之后所有 tab 都是常驻
  // display:none / display:block,只在 activeTabId 切换时换 hidden。
  //
  // round-126 review R2-C: post-await 必须重新 getState() —— close IPC
  // 期间可能有并发 store mutation(另一个 tab EOF→dead / ⌘T 新 tab /
  // 其他 tab 的 D1 完成),用 entry 时的 stale 快照写回会把它们覆盖掉
  // (dead tab 被"复活"成 alive / 新 tab 被静默丢弃)。Terminal.tsx
  // 注释里的 fresh-state pattern 同款。
  const fresh = useStore.getState();
  fresh.setTerminalTabs(
    fresh.terminal.tabs.map((t) =>
      t.panes[targetPaneId]
        ? {
            ...t,
            panes: {
              ...t.panes,
              [targetPaneId]: {
                ...t.panes[targetPaneId]!,
                sessionId: "",
                status: "pending" as const,
              },
            },
          }
        : t,
    ),
  );
  // D1 effect 异步跑,callers 拿到的 ok:true 表示 "reconnect initiated"。
  // D1 实际成功/失败通过 pane.status("alive"/"dead")反应,UI 通过监听
  // pane.status 或直接观察 Terminal pane 颜色变化来反馈给用户。
  return { ok: true };
}
