// Coding 模式维护本地事实与绑定卫生;开启后汇报整体状态,
// waiting / idle 交给只读低频汇报调度。busy / 状态栏变化仍只更新工作台。
import i18n from "i18next";
import { findPaneById, useStore, type AgentTargetBinding } from "./store";
import {
  interactionWaitingNow,
  interactionIdleNow,
  agentStatusSnapshot,
  appendAppLog,
  type TuiInteractionPayload,
} from "./tauri";
import { handleInteractionEvent } from "./interactionNotices";
import { unbindAgentTarget } from "./chatCommands";
import { channelSetCodingMode } from "./channelClient";
import { coordinationCodingModeSet } from "./coordination";
import { showToast } from "./toast";
import { useAuth, entitlementFriendlyText } from "./auth";
import { beginAgentStatusSnapshot } from "./runningAgents";
import { queueCodingOverviewReport, queueCodingInteractionReport, clearCodingReports, codingReportsGeneration } from "./codingReports";
import {
  recordAgentActivity,
  clearAgentActivity,
  __resetAgentActivityForTests,
} from "./agentActivity";

function logGate(decision: string, evt: TuiInteractionPayload): void {
  void appendAppLog("coding_mode", "info", {
    event: "gate",
    decision,
    kind: evt.kind,
    tab_id: evt.tab_id,
    agent_id: evt.agent_id,
  }).catch(() => {});
}

const EXITED_RESTORE_WINDOW_MS = 60_000;
interface ExitedRestoreSnap {
  binding: AgentTargetBinding;
  at: number;
  sessionId: string;
}

const exitedForRestore = new Map<string, ExitedRestoreSnap>();
let refreshGeneration = 0;
useStore.subscribe((state, previous) => {
  if (state.codingMode !== previous.codingMode || state.chatSessionId !== previous.chatSessionId) {
    refreshGeneration++;
  }
});

function handleExitedAtEntry(evt: TuiInteractionPayload): void {
  const target = useStore.getState().agentTarget;
  if (!target || target.tabId !== evt.tab_id || target.agentId !== evt.agent_id) return;
  exitedForRestore.set(evt.tab_id, {
    binding: { ...target },
    at: Date.now(),
    sessionId: useStore.getState().chatSessionId,
  });
  unbindAgentTarget();
}

function restoreBindingIfPossible(evt: TuiInteractionPayload): void {
  const snap = exitedForRestore.get(evt.tab_id);
  const st = useStore.getState();
  if (
    snap &&
    Date.now() - snap.at <= EXITED_RESTORE_WINDOW_MS &&
    snap.binding.agentId === evt.agent_id &&
    snap.sessionId === st.chatSessionId &&
    st.agentTarget === null &&
    findPaneById(st.terminal.tabs, evt.tab_id)
  ) {
    st.setAgentTarget(snap.binding);
    logGate("restored_binding", evt);
  }
  exitedForRestore.delete(evt.tab_id);
}

export function handleCodingInteraction(evt: TuiInteractionPayload, report = true): void {
  if (report) queueCodingInteractionReport(evt);
  if (evt.kind === "resolved") {
    clearAgentActivity(evt.tab_id);
    return;
  }
  if (evt.kind === "status_update") return;
  recordAgentActivity(evt.tab_id, evt.kind);

  if (evt.kind === "agent_appeared") {
    restoreBindingIfPossible(evt);
    logGate("noticed_agent_appeared", evt);
    return;
  }
  if (evt.kind === "agent_exited") handleExitedAtEntry(evt);
}

/** 开启时并行回填当前事实,就绪后只汇报一次全局状态。
 *  不逐条重放模型通知;关闭/重开或换会话期间的迟到查询全部失效。 */
export async function refreshCodingWatches({ reportOverview = true }: { reportOverview?: boolean } = {}): Promise<void> {
  if (!useStore.getState().codingMode) return;
  const generation = ++refreshGeneration;
  const reportGeneration = codingReportsGeneration();
  const snapshotGuard = beginAgentStatusSnapshot();
  const results = await Promise.allSettled([
    agentStatusSnapshot(), interactionWaitingNow(), interactionIdleNow(),
  ]);
  if (generation !== refreshGeneration || !useStore.getState().codingMode) {
    snapshotGuard.cancel();
    return;
  }
  const [snapshot, waiting, idle] = results;
  if (snapshot.status === "fulfilled") snapshotGuard.apply(snapshot.value ?? []);
  else console.error("[coding-mode] snapshot failed", snapshot.reason);
  const waits = waiting.status === "fulfilled" ? waiting.value ?? [] : [];
  if (waiting.status === "rejected") console.error("[coding-mode] waiting_now failed", waiting.reason);
  const idles = idle.status === "fulfilled" ? idle.value ?? [] : [];
  if (idle.status === "rejected") console.error("[coding-mode] idle_now failed", idle.reason);
  // 两个 IPC 并行采样，同 pane 可能一边看到当前 waiting、另一边带回旧 idle。
  // 按 pane 合并并给当前屏幕 waiting 明确优先级，不能靠 waits/idles 的循环顺序。
  const backfill = new Map<string, TuiInteractionPayload>();
  for (const evt of waits) {
    if (snapshotGuard.accepts(evt.tab_id)) backfill.set(evt.tab_id, evt);
  }
  for (const evt of idles) {
    if (snapshotGuard.accepts(evt.tab_id) && !backfill.has(evt.tab_id)) backfill.set(evt.tab_id, evt);
  }
  for (const evt of backfill.values()) {
    if (evt.kind === "waiting") handleInteractionEvent(evt);
    handleCodingInteraction(evt, false);
  }
  snapshotGuard.cancel();
  // Stop 可以取消尚未完成回填的开启意图;本地事实回填仍可继续。
  // 只有权威 IPC 失败才取消 overview；旧请求被更新结果取代时，调度器
  // 在实际发送前读取的是最新权威事实，因此仍应完成本次开启汇报。
  if (reportOverview && snapshot.status === "fulfilled" && reportGeneration === codingReportsGeneration()) queueCodingOverviewReport();
}

export function syncChannelCodingMode(v: boolean): void {
  void (async () => {
    const results = await Promise.allSettled([
      channelSetCodingMode(v),
      coordinationCodingModeSet(v),
    ]);
    const failed = results.find(
      (result): result is PromiseRejectedResult => result.status === "rejected",
    );
    if (!failed) return;
    const e = failed.reason;
    console.error("[coding-mode] backend coding-mode sync failed", e);
    void appendAppLog("coding_mode", "error", {
      event: "backend_sync_failed",
      enabled: v,
      error: String(e),
    }).catch(() => {});
    const st = useStore.getState();
    // 关闭失败不能反向开启；只有开启失败才回到保守关闭态。
    if (v && st.codingMode === v) {
      st.setCodingMode(false);
      await Promise.allSettled([
        channelSetCodingMode(false),
        coordinationCodingModeSet(false),
      ]);
    }
    const msg = e instanceof Error ? e.message : String(e);
    if (v && msg.startsWith("entitlement:")) {
      // 2026-11-09:channel_set_coding_mode 只挂登录门,entitlement 只可能
      // 是 not logged in —— 复用 entitlementFriendlyText 给登录提示(不再
      // toast「Coding 需要订阅」,该付费门已移除)。
      showToast("warning", entitlementFriendlyText(msg));
      useAuth.getState().setRequestSettingsOpen(true);
    } else {
      showToast("error", i18n.t("chat:codingMode.channelSyncFailed", { error: msg }));
    }
  })();
}

export function clearCodingModeForNewSession(): void {
  exitedForRestore.clear();
  refreshGeneration++;
  clearCodingReports();
}

export function __resetCodingModeForTests(): void {
  clearCodingModeForNewSession();
  __resetAgentActivityForTests();
}
