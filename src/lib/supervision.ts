// 本机 Supervisor 操作与易失报告。会话切换立即清空显示并串行提交 owner 更新。
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useSyncExternalStore } from "react";
import { isTerminalOnlyAgent } from "./antigravity";
import { useAuth } from "./auth";
import { parseRemotePaneId } from "./runningAgents";
import { useStore } from "./store";
import type {
  BackgroundProjection, PendingSlotProjection, ProjectedActivity,
  ProjectedTurn, ProjectionEvidenceHealth,
} from "./agentObservation";

interface SupervisionRelation {
  id: string;
  pane_id: string | null;
  generation: string | null;
  status: "active" | "needs_reconcile" | "disabled";
  issue: string | null;
}

export interface SupervisionDisplayFacts {
  activity: ProjectedActivity;
  turn: ProjectedTurn;
  permission: [PendingSlotProjection["state"], number];
  input: [PendingSlotProjection["state"], number];
  background: [BackgroundProjection["completeness"], number];
  health: { screen: ProjectionEvidenceHealth; native_hook: ProjectionEvidenceHealth };
  conflict: boolean;
  source: "native_and_screen" | "screen_only";
}

interface Report {
  instance_ref: string;
  task_revision: string;
  observation_revision: string;
  expires_at_ms: number;
  facts: string[];
  display_facts?: SupervisionDisplayFacts;
  inference: string | null;
  blocker: string | null;
  next_step: string | null;
  user_action: string | null;
}

interface SupervisionSnapshot {
  instances: SupervisionRelation[];
  reports: Report[];
  display_revision?: string;
}

interface SupervisionUpdate {
  display_revision: string;
  invalidated_report_refs?: string[];
}

export interface FollowSpec {
  pane_id: string;
  agent_id: string;
  pty_session_id: string;
  generation: string;
  provider_id: string;
  model_id: string;
  task: string;
  max_tokens: number;
  max_nanousd: number;
  input_nanousd_per_token: number;
  output_nanousd_per_token: number;
  locale: "en" | "zh-CN";
}

type SnapshotAuthority = "idle" | "pending" | "confirmed" | "failed";

const SNAPSHOT_RETRY_DELAYS_MS = [300, 1_000, 3_000] as const;
const LISTEN_FALLBACK_POLL_INTERVAL_MS = 2_000;
const LISTEN_RECONNECT_BACKOFF_MS = [2_000, 4_000, 8_000, 16_000, 30_000] as const;

const empty: SupervisionSnapshot = { instances: [], reports: [] };
let snapshot = empty;
let currentSession: string | null = null;
let sync: Promise<void> = Promise.resolve();
let activeSync: { epoch: number; promise: Promise<void> } | null = null;
let syncedEpoch = 0;
let refreshing = false;
let dirty = false;
let ownerEpoch = 0;
let mutationSeq = 0;
let requiredDisplayRevision = 0n;
let appliedDisplayRevision = 0n;
let snapshotAuthority: SnapshotAuthority = "idle";
let hasConfirmedSnapshotForEpoch = false;
let retryCount = 0;
let retryTimer: ReturnType<typeof setTimeout> | null = null;
const optimisticActive = new Map<string, { paneId: string; generation: string; epoch: number; seq: number }>();
const optimisticStopped = new Map<string, { epoch: number; seq: number }>();
const observers = new Set<() => void>();

function subscribe(callback: () => void) {
  observers.add(callback);
  return () => { observers.delete(callback); };
}

function publish(value: SupervisionSnapshot) {
  if (snapshot === value) return;
  snapshot = value;
  for (const callback of observers) callback();
}

function parseDisplayRevision(value: unknown): bigint | undefined {
  if (typeof value === "string" && /^(0|[1-9]\d{0,19})$/.test(value)) return BigInt(value);
}

function applyDisplayInvalidation(update: SupervisionUpdate | null | undefined) {
  const revision = parseDisplayRevision(update?.display_revision);
  if (revision === undefined || revision <= appliedDisplayRevision) return;
  if (revision > requiredDisplayRevision) requiredDisplayRevision = revision;
  if (!Array.isArray(update?.invalidated_report_refs)) return;
  const invalidated = new Set(update.invalidated_report_refs);
  const reports = snapshot.reports.filter((report) => !invalidated.has(report.instance_ref));
  if (reports.length !== snapshot.reports.length) publish({ ...snapshot, reports });
}

function clearRetryTimer() {
  if (retryTimer !== null) {
    clearTimeout(retryTimer);
    retryTimer = null;
  }
}

function resetRetry() {
  clearRetryTimer();
  retryCount = 0;
}

function selectedSession() {
  const state = useStore.getState();
  return state.codingMode
    && useAuth.getState().snapshot ? state.chatSessionId || null : null;
}

function pruneOptimistic(epoch: number, upToSeq: number) {
  for (const [key, entry] of optimisticActive) {
    if (entry.epoch !== epoch || entry.seq <= upToSeq) optimisticActive.delete(key);
  }
  for (const [id, entry] of optimisticStopped) {
    if (entry.epoch !== epoch || entry.seq <= upToSeq) optimisticStopped.delete(id);
  }
}

function runSessionSync(epoch: number, session: string | null): Promise<void> {
  let promise!: Promise<void>;
  promise = sync.then(async () => {
    try {
      if (epoch !== ownerEpoch) return;
      if (session !== null && syncedEpoch === epoch) return;
      await invoke("supervision_session_set", { sessionId: session });
      if (epoch === ownerEpoch) {
        syncedEpoch = epoch;
      }
    } finally {
      if (activeSync?.promise === promise) {
        activeSync = null;
      }
    }
  });
  // `sync` 链本身恒以 fulfilled 收敛：单次 `supervision_session_set` 瞬态失败
  // 不得把当前 epoch 永久锁死在 rejected；后续刷新见 `syncedEpoch !== epoch` 会重试。
  sync = promise.catch(() => {});
  if (session !== null) {
    activeSync = { epoch, promise };
  }
  return promise;
}

async function ensureSessionSynced(epoch: number, session: string): Promise<void> {
  if (activeSync && activeSync.epoch === epoch) {
    await activeSync.promise;
    return;
  }
  await sync;
  if (epoch !== ownerEpoch) return;
  if (syncedEpoch !== epoch) {
    await runSessionSync(epoch, session);
  }
}

function handleTransientSnapshotFailure(epoch: number) {
  if (epoch !== ownerEpoch || !currentSession) return;
  snapshotAuthority = "failed";
  // 瞬态读失败不是权威「无监督」回执：绝不清理乐观态，也不抹掉已确认的 instances，
  // 仅清空未经证实的易失 reports，并按有界退避重试恢复权威视图。
  if (snapshot.reports.length > 0) {
    publish({ instances: snapshot.instances, reports: [] });
  }
  if (!dirty && retryCount < SNAPSHOT_RETRY_DELAYS_MS.length && retryTimer === null) {
    const delay = SNAPSHOT_RETRY_DELAYS_MS[retryCount]!;
    retryCount += 1;
    retryTimer = setTimeout(() => {
      retryTimer = null;
      if (epoch === ownerEpoch && currentSession) {
        refresh();
      }
    }, delay);
  }
}

function refresh() {
  if (!currentSession) return;
  dirty = true;
  if (refreshing) return;
  refreshing = true;
  void (async () => {
    try {
      while (dirty && currentSession) {
        dirty = false;
        const epoch = ownerEpoch;
        const session = currentSession;
        let startSeq = mutationSeq;
        try {
          await ensureSessionSynced(epoch, session);
          if (epoch !== ownerEpoch || !currentSession) continue;
          // 仅清理在本次 snapshot IPC 发出前已完成的乐观变更，防止旧回包抹掉刚提交的跟进态。
          startSeq = mutationSeq;
          const requestedDisplayRevision = requiredDisplayRevision;
          const next = await invoke<SupervisionSnapshot>("supervision_snapshot");
          if (epoch !== ownerEpoch || !currentSession) continue;
          if (Array.isArray(next?.instances) && Array.isArray(next?.reports)) {
            const revision = parseDisplayRevision(next.display_revision) ?? requestedDisplayRevision;
            if (revision < requiredDisplayRevision) continue;
            appliedDisplayRevision = requiredDisplayRevision = revision;
            resetRetry();
            snapshotAuthority = "confirmed";
            hasConfirmedSnapshotForEpoch = true;
            pruneOptimistic(epoch, startSeq);
            publish(next);
          } else {
            handleTransientSnapshotFailure(epoch);
          }
        } catch {
          handleTransientSnapshotFailure(epoch);
        }
      }
    } finally {
      refreshing = false;
    }
  })();
}

function updateSession(): boolean {
  const session = selectedSession();
  if (currentSession === session) return false;
  currentSession = session;
  const epoch = ++ownerEpoch;
  resetRetry();
  hasConfirmedSnapshotForEpoch = false;
  snapshotAuthority = session ? "pending" : "idle";
  optimisticActive.clear();
  optimisticStopped.clear();
  publish(empty);
  if (session === null) {
    void runSessionSync(epoch, null).catch(() => {});
    return true;
  }
  void runSessionSync(epoch, session).catch(() => {});
  refresh();
  return true;
}

export function startSupervision() {
  let stopped = false;
  let unsubscribeEvent: UnlistenFn | undefined;
  let pollTimer: ReturnType<typeof setTimeout> | null = null;
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let reconnectAttempts = 0;
  let listenInFlight = false;
  let listenAttemptEpoch = 0;
  const clearPollTimer = () => {
    if (pollTimer !== null) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
  };
  const clearReconnectTimer = () => {
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
  };
  const stopListenFallback = () => {
    clearPollTimer();
    clearReconnectTimer();
    reconnectAttempts = 0;
    listenAttemptEpoch += 1;
  };
  const initialize = () => {
    if (stopped) return;
    if (!updateSession()) {
      refresh();
    }
  };
  const onUpdated = (event: { payload: SupervisionUpdate | null }) => {
    if (stopped) return;
    applyDisplayInvalidation(event?.payload);
    resetRetry();
    refresh();
  };
  const schedulePoll = () => {
    if (stopped || unsubscribeEvent || pollTimer !== null) return;
    pollTimer = setTimeout(() => {
      pollTimer = null;
      if (stopped || unsubscribeEvent) return;
      if (
        currentSession &&
        (typeof document === "undefined" || document.visibilityState !== "hidden")
      ) {
        refresh();
      }
      schedulePoll();
    }, LISTEN_FALLBACK_POLL_INTERVAL_MS);
  };
  const scheduleReconnect = () => {
    if (stopped || unsubscribeEvent || reconnectTimer !== null) return;
    const delay =
      LISTEN_RECONNECT_BACKOFF_MS[
        Math.min(reconnectAttempts, LISTEN_RECONNECT_BACKOFF_MS.length - 1)
      ]!;
    reconnectAttempts += 1;
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      if (stopped || unsubscribeEvent) return;
      attemptListen(false);
    }, delay);
  };
  const attemptListen = (isInitial: boolean) => {
    if (stopped || unsubscribeEvent || listenInFlight) return;
    listenInFlight = true;
    const attemptEpoch = listenAttemptEpoch;
    const reconnectEpoch = ownerEpoch;
    void listen<SupervisionUpdate | null>("supervision:updated", onUpdated).then(
      (unlisten) => {
        listenInFlight = false;
        if (stopped || unsubscribeEvent) {
          unlisten();
          return;
        }
        unsubscribeEvent = unlisten;
        stopListenFallback();
        if (isInitial) {
          initialize();
        } else if (currentSession && reconnectEpoch === ownerEpoch) {
          refresh();
        }
      },
      () => {
        listenInFlight = false;
        if (stopped || unsubscribeEvent) return;
        if (isInitial) {
          initialize();
        }
        if (attemptEpoch !== listenAttemptEpoch) {
          reconnectAttempts = 0;
        }
        schedulePoll();
        scheduleReconnect();
      },
    );
  };
  const onSessionSourceChange = () => {
    const transitioned = updateSession();
    if (transitioned && currentSession !== null && !stopped && !unsubscribeEvent) {
      listenAttemptEpoch += 1;
      reconnectAttempts = 0;
      clearReconnectTimer();
      schedulePoll();
      if (!listenInFlight) {
        attemptListen(false);
      }
    }
  };
  const unsubStore = useStore.subscribe(onSessionSourceChange);
  const unsubAuth = useAuth.subscribe(onSessionSourceChange);
  attemptListen(true);
  return () => {
    stopped = true;
    stopListenFallback();
    unsubStore();
    unsubAuth();
    unsubscribeEvent?.();
    const hadSession = currentSession !== null;
    const epoch = ++ownerEpoch;
    currentSession = null;
    appliedDisplayRevision = requiredDisplayRevision = 0n;
    dirty = false;
    resetRetry();
    snapshotAuthority = "idle";
    hasConfirmedSnapshotForEpoch = false;
    optimisticActive.clear();
    optimisticStopped.clear();
    publish(empty);
    if (hadSession) {
      void runSessionSync(epoch, null).catch(() => {});
    }
  };
}

export function useSupervision() {
  return useSyncExternalStore(subscribe, () => snapshot);
}

export function paneHasSupervisor(paneId: string, generation?: string, agentId?: string) {
  if (parseRemotePaneId(paneId) !== null) return false;
  if (agentId !== undefined && isTerminalOnlyAgent(agentId)) return false;
  if (!currentSession) return false;
  const epoch = ownerEpoch;
  if (snapshot.instances.some((relation) => {
    const stopped = optimisticStopped.get(relation.id);
    if (stopped && stopped.epoch === epoch) return false;
    return relation.pane_id === paneId
      && (generation === undefined || generation === relation.generation)
      && relation.status === "active";
  })) {
    return true;
  }
  for (const entry of optimisticActive.values()) {
    if (entry.epoch === epoch && entry.paneId === paneId
      && (generation === undefined || generation === entry.generation)) {
      return true;
    }
  }
  if (snapshotAuthority === "failed" && !hasConfirmedSnapshotForEpoch) {
    return true;
  }
  return false;
}

export async function followAgent(spec: FollowSpec): Promise<void> {
  const session = currentSession;
  const epoch = ownerEpoch;
  if (!session) throw new Error("supervision_stale");
  await ensureSessionSynced(epoch, session);
  if (epoch !== ownerEpoch || session !== selectedSession()) throw new Error("supervision_stale");
  await invoke("supervision_follow", { args: { ...spec, session_id: session } });
  if (epoch === ownerEpoch && currentSession === session) {
    const seq = ++mutationSeq;
    optimisticActive.set(`${spec.pane_id}\0${spec.generation}`, {
      paneId: spec.pane_id, generation: spec.generation, epoch, seq,
    });
    resetRetry();
    refresh();
  }
}

export async function controlSupervisor(action: "stop" | "request", id: string): Promise<void> {
  const session = currentSession;
  const epoch = ownerEpoch;
  if (!session) throw new Error("supervision_stale");
  await ensureSessionSynced(epoch, session);
  if (!currentSession || epoch !== ownerEpoch) throw new Error("supervision_stale");
  await invoke(`supervision_${action}`, { id });
  if (epoch === ownerEpoch && currentSession) {
    const seq = ++mutationSeq;
    if (action === "stop") {
      optimisticStopped.set(id, { epoch, seq });
      const relation = snapshot.instances.find((entry) => entry.id === id);
      if (relation?.pane_id && relation.generation) {
        optimisticActive.delete(`${relation.pane_id}\0${relation.generation}`);
      }
    }
    resetRetry();
    refresh();
  }
}
