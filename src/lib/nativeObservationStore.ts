import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import {
  agentsObservationFeedSnapshot,
  agentsObservationSnapshot,
  type ObservationFeedCursor,
  type ObservationFeedSnapshot,
  type ObservationInstance,
} from "./agentObservation";

type Cursor = { epoch: string; revision: bigint; gap?: boolean };
const eventName = "agents:observation-feed";
const subscribers = new Set<() => void>();
let revision = 0;
let epoch = 0;
let inFlight = false;
let listenerEpoch: number | undefined;
let unlisten: UnlistenFn | undefined;
let timer: ReturnType<typeof setTimeout> | undefined;
let mode: "detect" | "feed" | "legacy" = "detect";
let legacy: readonly ObservationInstance[] = [];
let live: ObservationFeedSnapshot | undefined;
const RETIRED_EPOCHS_CAP = 64;
let applied: Cursor | undefined;
let requested: Cursor | undefined;
const retiredEpochs = new Set<string>();
const invalidatedPanes = new Map<string, Cursor>();

function retireFeedEpoch(feedEpoch: string) {
  if (retiredEpochs.has(feedEpoch)) return;
  if (retiredEpochs.size >= RETIRED_EPOCHS_CAP) {
    const oldest = retiredEpochs.values().next().value;
    if (oldest !== undefined) retiredEpochs.delete(oldest);
  }
  retiredEpochs.add(feedEpoch);
}

function notify() {
  revision++;
  for (const callback of subscribers) callback();
}

function parseCursor(wire: ObservationFeedCursor | null | undefined): Cursor | undefined {
  if (typeof wire?.epoch !== "string" || wire.epoch.length === 0 || wire.epoch.length > 128
      || typeof wire.revision !== "string" || !/^(0|[1-9]\d{0,19})$/.test(wire.revision)) return;
  const revision = BigInt(wire.revision);
  return revision <= 18446744073709551615n ? { epoch: wire.epoch, revision } : undefined;
}

function schedule(generation: number, delay = 2_000) {
  clearTimeout(timer);
  if (epoch === generation && subscribers.size > 0) {
    timer = setTimeout(() => void refresh(generation), delay);
  }
}

function clearLive() {
  if (!live) return;
  live = undefined;
  notify();
}

function observeCursor(generation: number, wire: ObservationFeedCursor) {
  const next = parseCursor(wire);
  if (generation !== epoch || !next || retiredEpochs.has(next.epoch)) return;
  if (Array.isArray(wire.invalidated_panes) && wire.invalidated_panes.length <= 128) {
    let changed = false;
    for (const pane of wire.invalidated_panes) {
      if (typeof pane !== "string" || !pane || pane.length > 256) continue;
      if (applied?.epoch === next.epoch && applied.revision > next.revision) continue;
      const old = invalidatedPanes.get(pane);
      if (!old || old.epoch !== next.epoch || old.revision < next.revision) {
        invalidatedPanes.set(pane, next);
        changed = true;
      }
    }
    if (changed) notify();
  }
  const previous = requested ?? applied;
  if (previous?.epoch === next.epoch &&
      (next.revision < previous.revision || (next.revision === previous.revision && !wire.gap))) return;
  if (previous && previous.epoch !== next.epoch) retireFeedEpoch(previous.epoch);
  mode = "feed";
  legacy = [];
  requested = wire.gap ? { ...next, gap: true } : next;
  if (wire.gap || (previous && (previous.epoch !== next.epoch || next.revision > previous.revision + 1n))) {
    clearLive();
  }
  void refresh(generation);
}

const commandMissing = (error: unknown) => {
  const message = typeof error === "string" ? error : error instanceof Error ? error.message : "";
  return /^Command agents_observation_feed_snapshot not found\.?$/.test(message);
};

async function refresh(generation: number) {
  if (generation !== epoch || listenerEpoch !== generation || inFlight) return;
  if (document.visibilityState === "hidden") {
    schedule(generation);
    return;
  }
  clearTimeout(timer);
  inFlight = true;
  const wantedAtStart = requested;
  try {
    if (mode !== "legacy") {
      const response = await agentsObservationFeedSnapshot().catch((error: unknown) => {
        if (mode === "detect" && commandMissing(error)) return null;
        throw error;
      });
      if (generation !== epoch) return;
      if (response == null && mode === "detect") {
        mode = "legacy";
      } else {
        const cursor = parseCursor(response);
        if (!cursor || !Array.isArray(response?.value?.instances)) throw new Error("invalid observation frame");
        const wanted = requested;
        if (retiredEpochs.has(cursor.epoch)
          || (wanted && (cursor.epoch !== wanted.epoch || cursor.revision < wanted.revision))
          || (wanted?.gap && wanted !== wantedAtStart && cursor.revision === wanted.revision)
          || (applied?.epoch === cursor.epoch && cursor.revision < applied.revision)) {
          schedule(generation, 250);
          return;
        }
        mode = "feed";
        if (applied && applied.epoch !== cursor.epoch) retireFeedEpoch(applied.epoch);
        requested = undefined;
        if (!live || applied?.epoch !== cursor.epoch || applied.revision !== cursor.revision) {
          live = response;
          applied = cursor;
          for (const [pane, floor] of invalidatedPanes) {
            if (floor.epoch !== cursor.epoch || cursor.revision > floor.revision) invalidatedPanes.delete(pane);
          }
          notify();
        }
        if (!unlisten) schedule(generation);
        return;
      }
    }
    const response = await agentsObservationSnapshot();
    if (generation !== epoch || mode !== "legacy") return;
    legacy = Array.isArray(response) ? response : [];
    notify();
    schedule(generation);
  } catch {
    if (generation !== epoch) return;
    if (mode === "feed") clearLive();
    if (mode === "legacy") {
      legacy = [];
      notify();
    }
    schedule(generation);
  } finally {
    inFlight = false;
    if (generation !== epoch || (requested && requested !== wantedAtStart)) void refresh(epoch);
  }
}

async function start(generation: number) {
  try {
    const stop = await listen<ObservationFeedCursor>(eventName, ({ payload }) => observeCursor(generation, payload));
    if (epoch !== generation) {
      stop();
      return;
    }
    unlisten = stop;
  } catch {
    if (epoch !== generation) return;
    // 监听不可用的旧 WebView 仍能读取本机快照。
  }
  listenerEpoch = generation;
  void refresh(generation);
}

export function subscribeNativeObservation(callback: () => void) {
  subscribers.add(callback);
  if (subscribers.size === 1) void start(++epoch);
  return () => {
    subscribers.delete(callback);
    if (subscribers.size > 0) return;
    ++epoch;
    unlisten?.();
    unlisten = undefined;
    clearTimeout(timer);
    mode = "detect";
    legacy = [];
    live = undefined;
    applied = requested = undefined;
    retiredEpochs.clear();
    invalidatedPanes.clear();
  };
}

export const nativeObservationVersion = () => revision;
export const usesObservationFeed = () => mode !== "legacy";

/** 本机新版投影必须匹配当前 PTY；已持有 Agent 代际的调用方同时比对该代际。 */
export function localObservationFor(pane: string, session: string | null | undefined, agent?: string, generation?: string) {
  if (!session || generation === "") return;
  const floor = invalidatedPanes.get(pane);
  if (floor && (!applied || (floor.epoch === applied.epoch && applied.revision <= floor.revision))) return;
  return live?.value.instances.find((entry) => entry.pane_id === pane && entry.session_id === session
    && (agent === undefined || entry.agent_id === agent)
    && (generation === undefined || entry.generation === generation));
}

/** 旧后端快照的兼容查询。 */
export const nativeObservationFor = (pane: string, agent: string, generation?: string) => {
  if (mode !== "legacy" || generation === "") return undefined;
  return legacy.find((entry) => entry.tab_id === pane && entry.agent_id === agent
    && (generation === undefined || entry.generation === generation));
};

export function stateProjectionFor(pane: string, agent: string, generation?: string) {
  const entry = nativeObservationFor(pane, agent, generation);
  return entry?.state_projection_schema === 1 ? entry.state_projection : undefined;
}
