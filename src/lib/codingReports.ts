// Coding 的低频只读汇报调度。runningAgents 保持事实权威；这里只保留
// 有界、会话内的待发身份，不轮询模型、不写 PTY、不修改用户绑定。
import i18n from "i18next";
import { isTerminalOnlyAgent } from "./antigravity";
import { findPaneById, useStore } from "./store";
import { useAuth } from "./auth";
import { checkAuthGate } from "./hostTurn";
import { hasUsableChatCredential } from "./modelStatus";
import {
  getRunningAgent,
  listRunningAgents,
  parseRemotePaneId,
  subscribeRunningAgents,
  type RunningAgentInfo,
} from "./runningAgents";
import { listPeerDevices, onPeerLiveAgentEvent } from "./peerSync";
import { appendAppLog, type TuiInteractionPayload } from "./tauri";
import { isSelfInducedStreamingReset } from "./streamingReset";
import { localObservationFor, nativeObservationFor } from "./nativeObservationStore";
import { paneHasSupervisor } from "./supervision";
import { scrubText } from "./scrubber";

const AGGREGATE_MS = 250;
const MIN_REPORT_INTERVAL_MS = 10_000;
const PENDING_TTL_MS = 5 * 60_000;
const MAX_TRACKED_PANES = 64;
const MAX_PROMPT_DATA_BYTES = 24_000;
/**
 * 「事实已变」重试预算(2026-11-04,#172)。
 *
 * 起跑前事实变化时报告必须重取整体事实,但**必须有界**:持续 churn 下
 * 旧实现每 250ms 新建/中止一次 Rust 会话并写一条日志,直到 5min TTL。
 * 预算用尽后按「归属校验」交付一次(见 flushReports),汇报不会永久丢失。
 */
const MAX_FACTS_CHANGED_ATTEMPTS = 3;
/** 事实失效后的重试间隔(第 n 次失效用第 n 个);首档沿用聚合窗口。 */
const FACTS_CHANGED_RETRY_DELAYS_MS = [250, 1_000, 2_000];
const encoder = new TextEncoder();

type ReportKind = "idle" | "waiting";
interface InstanceIdentity {
  agentId: string;
  paneSessionId: string;
  seq: number;
}
interface PendingReport {
  identity: InstanceIdentity;
  kind: ReportKind;
  fingerprint: string;
  at: number;
}
interface OverviewRequest { at: number }

const pendingByPane = new Map<string, PendingReport>();
const reportedByPane = new Map<string, PendingReport>();
let overview: OverviewRequest | null = null;
let overviewQueued = false;
let timer: ReturnType<typeof setTimeout> | null = null;
let owner: object | null = null;
let epoch = 0;
let lastStartedAt = -Infinity;
let finishedGeneration = 0;
/** 本轮汇报里连续「事实已变」的失败次数(有界重试预算的计数)。 */
let factsChangedAttempts = 0;
const deferredAgyPanes = new Set<string>();
let deferredAgyUnsub: (() => void) | null = null;

function unsubscribeDeferredAgyIfEmpty(): void {
  if (deferredAgyPanes.size === 0 && deferredAgyUnsub) {
    deferredAgyUnsub();
    deferredAgyUnsub = null;
  }
}

function clearDeferredAgyPanes(): void {
  deferredAgyPanes.clear();
  if (deferredAgyUnsub) {
    deferredAgyUnsub();
    deferredAgyUnsub = null;
  }
}

function deferAgyPaneUntilSnapshot(paneId: string): void {
  if (deferredAgyPanes.size >= MAX_TRACKED_PANES && !deferredAgyPanes.has(paneId)) {
    deferredAgyPanes.delete(deferredAgyPanes.values().next().value!);
  }
  deferredAgyPanes.add(paneId);
  if (deferredAgyUnsub) return;
  deferredAgyUnsub = subscribeRunningAgents(() => {
    if (!useStore.getState().codingMode) {
      clearDeferredAgyPanes();
      return;
    }
    const ready: string[] = [];
    for (const id of deferredAgyPanes) {
      if (getRunningAgent(id)) {
        deferredAgyPanes.delete(id);
        ready.push(id);
      }
    }
    unsubscribeDeferredAgyIfEmpty();
    for (const id of ready) {
      queueCodingAgyStatusReport(id);
    }
  });
}

function logGate(decision: string): void {
  void appendAppLog("coding_reports", "info", {
    event: "gate", decision, pending_count: pendingByPane.size, overview: overview !== null,
  }).catch(() => {});
}

function boundedText(value: string, maxBytes: number): string {
  if (encoder.encode(value).length <= maxBytes) return value;
  let out = "";
  let bytes = 0;
  for (const char of value) {
    bytes += encoder.encode(char).length;
    if (bytes > maxBytes) break;
    out += char;
  }
  return out;
}

function boundedReportText(value: string, maxBytes: number): string {
  // 先按只读汇报的 Strict 档清洗，避免字段裁剪切断脱敏匹配。
  return boundedText(scrubText(value, { level: "aggressive" }).text, maxBytes);
}

function agyReportKind(info: RunningAgentInfo): ReportKind | null {
  const s = info.agyState;
  if (s === "waiting") return "waiting";
  if (s === "done" || s === "error") return "idle";
  return null;
}

function fingerprint(kind: RunningAgentInfo["state"] | NonNullable<RunningAgentInfo["agyState"]>, excerpt: string, options: TuiInteractionPayload["options"]): string {
  // 只用于调度比较，汇报正文统一经 boundedReportText 脱敏。
  return JSON.stringify([kind, boundedText(excerpt, 1_024), options.slice(0, 9).map((o) => [o.key, boundedText(o.label, 128)])]);
}

function agentFingerprint(info: RunningAgentInfo): string {
  return fingerprint(
    isTerminalOnlyAgent(info.agentId) ? (info.agyState ?? info.state) : info.state,
    info.excerpt,
    info.options,
  );
}

function agentIdentity(paneId: string, info = getRunningAgent(paneId)): InstanceIdentity | null {
  if (!info || (info.origin && isTerminalOnlyAgent(info.agentId))) return null;
  if (!info.origin) {
    const found = findPaneById(useStore.getState().terminal.tabs, paneId);
    if (!found?.pane.sessionId || found.pane.status !== "alive") return null;
    return { agentId: info.agentId, paneSessionId: found.pane.sessionId, seq: info.seq };
  }
  if (info.accessMode && info.accessMode !== "observe" && info.accessMode !== "control") return null;
  const peer = listPeerDevices().find((d) => d.device_id === info.origin!.deviceId);
  if (!peer?.online || peer.incompatible_version) return null;
  return {
    agentId: info.agentId,
    paneSessionId: `remote:${info.origin.deviceId}:${info.generation ?? "unknown"}`,
    seq: info.seq,
  };
}

function paneGeneration(paneId: string, info = getRunningAgent(paneId)): string | undefined {
  if (info?.generation) return info.generation;
  if (!info || info.origin) return undefined;
  const sessionId = findPaneById(useStore.getState().terminal.tabs, paneId)?.pane.sessionId;
  return localObservationFor(paneId, sessionId, info.agentId)?.generation
    || nativeObservationFor(paneId, info.agentId)?.generation
    || undefined;
}

function sameIdentity(a: InstanceIdentity, b: InstanceIdentity): boolean {
  return a.agentId === b.agentId && a.paneSessionId === b.paneSessionId && a.seq === b.seq;
}

function sameReport(a: PendingReport | undefined, b: PendingReport): boolean {
  return !!a && sameIdentity(a.identity, b.identity) && a.fingerprint === b.fingerprint;
}

function remember(map: Map<string, PendingReport>, paneId: string, value: PendingReport): void {
  map.delete(paneId);
  map.set(paneId, value);
  if (map.size > MAX_TRACKED_PANES) map.delete(map.keys().next().value!);
}

const excludeRemoteInReports = (): boolean => useStore.getState().codexRuntimeStatus?.native_capabilities_enabled === true;
function validPending(paneId: string, request: PendingReport): boolean {
  if (Date.now() - request.at > PENDING_TTL_MS) return false;
  const info = getRunningAgent(paneId);
  if (excludeRemoteInReports() && (parseRemotePaneId(paneId) || info?.origin)) return false;
  if (paneHasSupervisor(paneId, paneGeneration(paneId, info), info?.agentId)) return false;
  const identity = agentIdentity(paneId, info);
  const expectedKind = info && isTerminalOnlyAgent(info.agentId) ? agyReportKind(info) : info?.state;
  return !!identity && sameIdentity(request.identity, identity) && expectedKind === request.kind;
}

function prunePending(): void {
  if (overview && Date.now() - overview.at > PENDING_TTL_MS) overview = null;
  for (const [paneId, request] of pendingByPane) {
    if (!validPending(paneId, request)) pendingByPane.delete(paneId);
  }
}

function hasPending(): boolean {
  return overview !== null || pendingByPane.size > 0;
}

function schedule(minDelayMs = 0): void {
  if (timer || owner || !hasPending()) return;
  const state = useStore.getState();
  if (!state.codingMode || state.llmStreaming) return;
  const delay = Math.max(AGGREGATE_MS, minDelayMs, lastStartedAt + MIN_REPORT_INTERVAL_MS - Date.now());
  timer = setTimeout(() => {
    timer = null;
    void flushReports();
  }, delay);
}

/** 开启回填完成后调用；相同聚合窗口里的回填事件由这次全局报告覆盖。 */
export function queueCodingOverviewReport(): void {
  if (!useStore.getState().codingMode || overviewQueued) return;
  overviewQueued = true;
  overview = { at: Date.now() };
  schedule();
}

/** 必须接在 runningAgents 的增量事实更新之后；从不受左侧选中项过滤。 */
export function queueCodingInteractionReport(evt: TuiInteractionPayload): void {
  if (evt.kind === "busy" || evt.kind === "resolved" || evt.kind === "agent_exited") {
    if (evt.kind === "agent_exited" && deferredAgyPanes.delete(evt.tab_id)) {
      unsubscribeDeferredAgyIfEmpty();
    }
    for (const map of [pendingByPane, reportedByPane]) {
      const previous = map.get(evt.tab_id);
      if (!evt.agent_id || previous?.identity.agentId === evt.agent_id) map.delete(evt.tab_id);
    }
    return;
  }
  if (!useStore.getState().codingMode || (evt.kind !== "idle" && evt.kind !== "waiting")) return;
  if (excludeRemoteInReports() && (parseRemotePaneId(evt.tab_id) || getRunningAgent(evt.tab_id)?.origin)) return;
  if (paneHasSupervisor(evt.tab_id, paneGeneration(evt.tab_id), evt.agent_id)) return;
  const identity = agentIdentity(evt.tab_id);
  if (!identity || identity.agentId !== evt.agent_id) return;
  const request: PendingReport = {
    identity, kind: evt.kind, at: Date.now(),
    fingerprint: fingerprint(evt.kind, evt.excerpt, evt.options),
  };
  if (evt.kind === "waiting" && reportedByPane.get(evt.tab_id)?.kind === "idle") {
    reportedByPane.delete(evt.tab_id);
  }
  if (sameReport(pendingByPane.get(evt.tab_id), request) || sameReport(reportedByPane.get(evt.tab_id), request)) return;
  remember(pendingByPane, evt.tab_id, request);
  schedule();
}

/** 本地 AGY 状态变化触发低频只读跟进汇报（不触发跨机 peer、无控制写能力）。 */
export function queueCodingAgyStatusReport(paneId: string): void {
  const info = getRunningAgent(paneId);
  if (!info) {
    if (useStore.getState().codingMode) deferAgyPaneUntilSnapshot(paneId);
    return;
  }
  if (deferredAgyPanes.delete(paneId)) unsubscribeDeferredAgyIfEmpty();
  if (info.origin || !isTerminalOnlyAgent(info.agentId)) return;
  if (info.agyState === "working" || !info.agyState) {
    for (const map of [pendingByPane, reportedByPane]) {
      const previous = map.get(paneId);
      if (previous?.identity.agentId === info.agentId) map.delete(paneId);
    }
    return;
  }
  const kind = agyReportKind(info);
  if (!useStore.getState().codingMode || !kind) return;
  if (paneHasSupervisor(paneId, paneGeneration(paneId, info), info.agentId)) return;
  const identity = agentIdentity(paneId, info);
  if (!identity) return;
  const request: PendingReport = {
    identity, kind, at: Date.now(),
    fingerprint: agentFingerprint(info),
  };
  if (kind === "waiting" && reportedByPane.get(paneId)?.kind === "idle") {
    reportedByPane.delete(paneId);
  }
  if (sameReport(pendingByPane.get(paneId), request) || sameReport(reportedByPane.get(paneId), request)) return;
  remember(pendingByPane, paneId, request);
  schedule();
}

/** 关闭、新会话、会话切换使所有 await 中的旧 owner 同步失效。 */
export function clearCodingReports(): void {
  epoch += 1;
  owner = null;
  if (timer) clearTimeout(timer);
  timer = null;
  clearDeferredAgyPanes();
  overview = null;
  overviewQueued = false;
  pendingByPane.clear();
  reportedByPane.clear();
  lastStartedAt = -Infinity;
  factsChangedAttempts = 0;
}

/** refresh 等起跑前异步工作使用同一取消代际，Stop 也能撤销其开启意图。 */
export function codingReportsGeneration(): number {
  return epoch;
}

/** 真实有效回合完成且队列已收尾后调用；IM 收尾不一定带 streaming 沿。 */
export function resumeCodingReportsAfterTurn(): void {
  finishedGeneration += 1;
  schedule();
}

function reportRows(agents: RunningAgentInfo[]): string {
  const rows: object[] = [];
  for (const agent of (excludeRemoteInReports() ? agents.filter((a) => !a.origin) : agents).slice(0, MAX_TRACKED_PANES)) {
    const pane = agent.origin ? undefined : findPaneById(useStore.getState().terminal.tabs, agent.paneId)?.pane;
    const parsedRemote = agent.origin ? parseRemotePaneId(agent.paneId) : null;
    const nativeTabId = parsedRemote?.tabId ?? agent.paneId;
    const project = agent.origin ? agent.project : pane?.project;
    const cwd = agent.origin ? (agent.cwd ?? "") : (pane?.cwd ?? "");
    const readOnlyAgy = !agent.origin && isTerminalOnlyAgent(agent.agentId);
    const row = {
      tab_id: nativeTabId,
      ...(agent.origin
        ? {
            device_id: agent.origin.deviceId,
            device_name: boundedReportText(agent.origin.deviceName, 96),
            ...(agent.accessMode ? { access_mode: agent.accessMode } : {}),
          }
        : {}),
      agent_id: boundedText(agent.agentId, 64),
      label: boundedText(agent.instanceId, 96), state: agent.state,
      ...(readOnlyAgy
        ? {
            read_only: true,
            writable: false,
            ...(agent.agyState ? { agy_status: agent.agyState } : {}),
          }
        : {}),
      cwd: boundedReportText(cwd, 256),
      ...(project ? { project: boundedReportText(project, 128) } : {}),
      excerpt: boundedReportText(agent.excerpt, 160),
      ...(agent.excerptSticky ? { excerptIsRecent: true } : {}),
    };
    // 始终保留完整 JSON；超大工作区只携带精确 pane / 状态，请模型按需读屏。
    const full = [...rows, row];
    rows.push(encoder.encode(JSON.stringify(full)).length <= MAX_PROMPT_DATA_BYTES
      ? row
      : {
          tab_id: nativeTabId,
          ...(agent.origin ? { device_id: agent.origin.deviceId } : {}),
          ...(readOnlyAgy
            ? {
                read_only: true,
                writable: false,
                ...(agent.agyState ? { agy_status: agent.agyState } : {}),
              }
            : {}),
          state: agent.state,
        });
  }
  return JSON.stringify(rows);
}

async function flushReports(): Promise<void> {
  if (owner || !useStore.getState().codingMode) return;
  prunePending();
  if (!hasPending()) {
    // 没有待发事实:重试预算复位,下一轮汇报重新计数。
    factsChangedAttempts = 0;
    return;
  }
  if (useStore.getState().llmStreaming) return;
  const myOwner = {};
  owner = myOwner;
  const myEpoch = epoch;
  const sessionId = useStore.getState().chatSessionId;
  let authUnsettled = false;
  let waitForFinish = false;
  let retryDelayMs = 0;
  const initialFinishedGeneration = finishedGeneration;
  let attemptedOverview = overview;
  let attemptedRequests = [...pendingByPane.entries()];
  try {
    // 在最后一个 await 之后再读取全局状态与事实，防关模式/新会话/换实例。
    const [llm, queue] = await Promise.all([import("./llm"), import("./handoffDispatch")]);
    const state = useStore.getState();
    if (owner !== myOwner || epoch !== myEpoch || !state.codingMode || state.chatSessionId !== sessionId) return;
    prunePending();
    if (!hasPending() || state.llmStreaming) return;
    // 用户已确认的派发在 runAgent 置 streaming 前先占 activeTurn，自动汇报退让。
    if (queue.getActiveQueueTurn()) {
      logGate("queue_busy");
      waitForFinish = true;
      return;
    }
    const authGate = checkAuthGate();
    if (authGate === "auth_unsettled") {
      logGate(authGate);
      authUnsettled = true;
      return;
    }
    if (authGate || !hasUsableChatCredential(state.llm)) {
      logGate(authGate ?? "no_key");
      overview = null;
      pendingByPane.clear();
      return;
    }
    const overviewRequest = overview;
    const requests = [...pendingByPane.entries()];
    attemptedOverview = overviewRequest;
    attemptedRequests = requests;
    const legacyAgents = () => listRunningAgents().filter((agent) =>
      (!excludeRemoteInReports() || !agent.origin) && !paneHasSupervisor(agent.paneId, paneGeneration(agent.paneId, agent), agent.agentId) && agentIdentity(agent.paneId, agent) !== null);
    const agents = overviewRequest
      ? legacyAgents()
      : requests.map(([paneId]) => getRunningAgent(paneId)!).filter((a) => Boolean(a) && (!excludeRemoteInReports() || !a.origin)); if (!overviewRequest && agents.length === 0) { requests.forEach(([id, req]) => pendingByPane.get(id) === req && pendingByPane.delete(id)); return; }
    if (overviewRequest && agents.length === 0 &&
        listRunningAgents().some((agent) => !agent.origin && paneHasSupervisor(agent.paneId, paneGeneration(agent.paneId, agent), agent.agentId))) {
      overview = null;
      return;
    }
    const captured = agents.map((agent) => ({
      agent, identity: agentIdentity(agent.paneId, agent)!,
      fingerprint: agentFingerprint(agent),
    }));
    let factsInvalidated = false;
    // 归属校验:模式 / 会话 / 代次 / owner。事实是否仍新鲜不在这里判。
    const stillOwned = (): boolean => {
      const current = useStore.getState();
      return owner === myOwner && epoch === myEpoch && current.codingMode && current.chatSessionId === sessionId
        && captured.every(({ agent }) => !paneHasSupervisor(agent.paneId, paneGeneration(agent.paneId, agent), agent.agentId));
    };
    // 事实校验:捕获快照与当前事实必须逐字一致(2026-11-04 之前是同一个
    // 回调,事实失效会让整个报告被拒)。
    const factsStillCurrent = (): boolean => {
      const current = useStore.getState();
      if (owner !== myOwner || epoch !== myEpoch || !current.codingMode || current.chatSessionId !== sessionId) return false;
      // runAgent 自身还有建会话 / convBusy 等 await。必须一直核对本次
      // 输入快照，不让旧 idle 在 busy 后出门，也不能跨 pane/实例借尸复活。
      const matches = captured.every((snapshot) => {
        const agent = getRunningAgent(snapshot.agent.paneId);
        const identity = agentIdentity(snapshot.agent.paneId, agent);
        return !!agent && !!identity && sameIdentity(snapshot.identity, identity)
          && !paneHasSupervisor(agent.paneId, paneGeneration(agent.paneId, agent), agent.agentId)
          && snapshot.fingerprint === agentFingerprint(agent);
      }) && requests.every(([paneId, request]) => pendingByPane.get(paneId) === request && validPending(paneId, request))
        && (!overviewRequest || legacyAgents().length === captured.length);
      return matches;
    };
    // 重试预算用尽后按「归属校验」交付:事实可能已经变了,但汇报不能因
    // 持续 churn 永久丢失(内容是本轮刚取的整体快照)。
    const relaxed = factsChangedAttempts >= MAX_FACTS_CHANGED_ATTEMPTS;
    const isReportCurrent = relaxed
      ? stillOwned
      : (): boolean => {
        const matches = factsStillCurrent();
        if (!matches) factsInvalidated = true;
        return matches;
      };
    const promptKey = overviewRequest ? "hostWorkspaceReport" : "hostFollowupReport";
    const outcome = await llm.runAgent({
      userText: i18n.t(`chat:codingMode.${promptKey}`, { agents: reportRows(agents) }),
      displayText: i18n.t(`chat:codingMode.${promptKey}Display`),
      messageKind: "host", mustReply: true, readOnlyReport: true, isReportCurrent,
      ...(requests.length === 1 && !overviewRequest && !parseRemotePaneId(requests[0]![0])
        && !isTerminalOnlyAgent(captured[0]!.agent.agentId)
        ? { interactionNotice: { tab_id: requests[0]![0], kind: requests[0]![1].kind } } : {}),
    });
    if (owner !== myOwner || epoch !== myEpoch) return;
    if (outcome === "failed" && factsInvalidated) {
      // 只是起跑前事实变了：开启汇报仍须完成，下一批重新取最新整体态势。
      // 跟进只剔除已失效项；await 中到达的新请求保持自己的身份与内容。
      // 2026-11-04(#172)：重试必须有界 —— 持续 churn 下旧实现每 250ms
      // 新建/中止一次 Rust 会话并写一条日志，直到 TTL。预算用尽后下一次
      // 按归属校验交付，汇报不永久丢失，也不空转。
      factsChangedAttempts += 1;
      logGate("facts_changed");
      prunePending();
      retryDelayMs = FACTS_CHANGED_RETRY_DELAYS_MS[
        Math.min(factsChangedAttempts, FACTS_CHANGED_RETRY_DELAYS_MS.length) - 1
      ];
      return;
    }
    if (outcome === "busy") {
      logGate("busy");
      // runAgent 的 convBusy 失败会自行复位显示状态；等真正完成沿，
      // 不能把这条自造沿当收尾立即重试，反复占住用户输入。
      waitForFinish = true;
      return;
    }
    if (overview === overviewRequest) overview = null;
    for (const [paneId, request] of requests) {
      if (pendingByPane.get(paneId) === request) pendingByPane.delete(paneId);
    }
    if (outcome === "started") {
      logGate("started");
      lastStartedAt = Date.now();
      factsChangedAttempts = 0;
      for (const { agent, identity } of captured) {
        const kind = isTerminalOnlyAgent(agent.agentId)
          ? agyReportKind(agent)
          : (agent.state === "idle" || agent.state === "waiting" ? agent.state : null);
        if (!kind) continue;
        remember(reportedByPane, agent.paneId, {
          identity, kind, at: Date.now(),
          fingerprint: agentFingerprint(agent),
        });
      }
    }
  } catch (error) {
    // 起跑失败是终态，避免本机配置/网络问题触发自动无限重试。
    if (owner === myOwner) {
      if (overview === attemptedOverview) overview = null;
      for (const [paneId, request] of attemptedRequests) {
        if (pendingByPane.get(paneId) === request) pendingByPane.delete(paneId);
      }
    }
    console.error("[coding-reports] report failed", error);
  } finally {
    if (owner === myOwner) {
      owner = null;
      if (!authUnsettled && (!waitForFinish || initialFinishedGeneration !== finishedGeneration)) {
        schedule(retryDelayMs);
      }
    } else if (epoch !== myEpoch) {
      // 旧起跑可能仍占着 streaming，新模式/会话的请求因此没有 timer。
      // 旧回合自行复位后仅促评新代际；schedule 自验 owner 与待发事实。
      schedule();
    }
  }
}

useStore.subscribe((state, previous) => {
  if ((!state.codingMode && previous.codingMode) || state.chatSessionId !== previous.chatSessionId
    || (previous.currentConversationId !== "" && state.currentConversationId !== previous.currentConversationId)) {
    clearCodingReports();
    return;
  }
  if (previous.llmStreaming && !state.llmStreaming && !isSelfInducedStreamingReset()) {
    resumeCodingReportsAfterTurn();
  }
});

useAuth.subscribe((state, previous) => {
  if (state.settled && !previous.settled) schedule();
});

onPeerLiveAgentEvent((evt) => {
  queueCodingInteractionReport(evt);
});
