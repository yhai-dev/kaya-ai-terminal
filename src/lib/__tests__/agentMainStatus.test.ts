import { expect, it } from "vitest";
import type { AgentStateProjection, NativeObservation } from "../agentObservation";
import type { PeerNativeObservation, PeerStateProjection } from "../peerNativeObservationStore";
import {
  mainStateForNative,
  mainStateForPeerNative,
  mainStateForPeerProjection,
  mainStateForProjection,
  outcomeForTurn,
} from "../agentMainStatus";

const unknownFact = () => ({
  state: "unknown" as const, value: null, source: null, confidence: null,
  observed_at_ms: null, stale_after_ms: null, generation: null, health: "unknown" as const,
});

const projection = (overrides: Partial<AgentStateProjection> = {}): AgentStateProjection => ({
  identity: { agent_id: "codex", pane_id: "pane-1", generation: "1:1" },
  activity: {
    effective_value: "unknown", native_activity: null, screen_activity: "unknown",
    source: null, confidence: null, observed_at_ms: null, health: "unknown", conflict: false,
  },
  turn: "unknown",
  pending: {
    permission: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
    input: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
    conflict: false,
  },
  background: { known_count: 0, completeness: "unknown", health: "unknown", observed_at_ms: null },
  runtime: { model: unknownFact(), thinking: unknownFact(), permission: unknownFact(), context: unknownFact() },
  channel_health: { screen: "unknown", native_hook: "unknown" },
  ...overrides,
});

const native = (overrides: Partial<NativeObservation> = {}): NativeObservation => ({
  schema_version: 1, activity: "unknown", last_turn_observation: "unknown",
  observation_health: "observed", observed_at_ms: null, pending_requests: [],
  background_tasks: [], background_completeness: "unknown", tool_failure_count: 0,
  source: "native_hook", confidence: "observed", ...overrides,
});

const peerState = (overrides: Partial<PeerStateProjection> = {}): PeerStateProjection => ({
  activity: "unknown", turn: "unknown",
  pending_permission_count: 0, pending_input_count: 0,
  pending_permission_state: "unknown", pending_input_state: "unknown",
  pending_conflict: false,
  background_count: 0, background_completeness: "unknown", background_health: "unknown",
  channel_screen: "unknown", channel_native_hook: "unknown",
  activity_source: null, activity_confidence: null, activity_health: "unknown",
  activity_conflict: false, activity_observed_at_ms: null,
  ...overrides,
});

const peerNative = (overrides: Partial<PeerNativeObservation> = {}): PeerNativeObservation => ({
  activity: "unknown", last_turn_observation: "unknown", observation_health: "observed",
  pending_permission_count: 0, pending_input_count: 0, background_count: 0,
  background_completeness: "unknown", observed_at_ms: 1,
  ...overrides,
});

it("input-only wait (no permission) is a distinct waiting_input state locally", () => {
  expect(mainStateForProjection(projection({
    pending: {
      permission: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      input: { count: 1, state: "confirmed_pending", health: "fresh", observed_at_ms: 1 },
      conflict: false,
    },
  }))).toBe("waiting_input");
  expect(mainStateForProjection(projection({
    pending: {
      permission: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      input: { count: 1, state: "reported_pending", health: "stale", observed_at_ms: 1 },
      conflict: false,
    },
  }))).toBe("waiting_input");
  // 原生上报 waiting_input 也能建立主状态（旧 wire）。
  expect(mainStateForNative(native({ activity: "waiting_input" }))).toBe("waiting_input");
  expect(mainStateForNative(native({
    pending_requests: [{ kind: "input", state: "reported_pending" }],
  }))).toBe("waiting_input");
});

it("permission keeps priority over an input-only wait locally", () => {
  expect(mainStateForProjection(projection({
    activity: {
      effective_value: "waiting_input", native_activity: "waiting_input", screen_activity: "waiting",
      source: "native_hook", confidence: "observed", observed_at_ms: 1, health: "fresh", conflict: false,
    },
    pending: {
      permission: { count: 1, state: "reported_pending", health: "fresh", observed_at_ms: 1 },
      input: { count: 1, state: "reported_pending", health: "fresh", observed_at_ms: 1 },
      conflict: false,
    },
  }))).toBe("permission_reported");
  expect(mainStateForNative(native({
    activity: "waiting_permission",
    pending_requests: [
      { kind: "permission", state: "reported_pending" },
      { kind: "input", state: "reported_pending" },
    ],
  }))).toBe("permission_reported");
});

it("input-only wait is a distinct waiting_input state for peer projection and legacy native", () => {
  expect(mainStateForPeerProjection(peerState({
    pending_input_state: "confirmed_pending", pending_input_count: 1,
  }))).toBe("waiting_input");
  expect(mainStateForPeerProjection(peerState({
    activity: "waiting_input", pending_input_state: "reported_pending",
  }))).toBe("waiting_input");
  expect(mainStateForPeerNative(peerNative({ pending_input_count: 1 }))).toBe("waiting_input");
  expect(mainStateForPeerNative(peerNative({ activity: "waiting_input" }))).toBe("waiting_input");
  // 权限优先于输入。
  expect(mainStateForPeerProjection(peerState({
    pending_permission_state: "reported_pending", pending_input_state: "reported_pending",
  }))).toBe("permission_reported");
  expect(mainStateForPeerNative(peerNative({ pending_permission_count: 1, pending_input_count: 1 }))).toBe("permission_reported");
});

it("stop_candidate stays a stop signal, never completion", () => {
  const base = projection({ turn: "stop_candidate" });
  expect(mainStateForProjection(base)).toBe("stop_candidate");
  expect(mainStateForProjection(projection({ turn: "ended_reported" }))).toBe("ended");
  expect(mainStateForPeerProjection(peerState({ turn: "stop_candidate" }))).toBe("stop_candidate");
  expect(mainStateForPeerProjection(peerState({ turn: "ended_reported" }))).toBe("ended");
  expect(mainStateForNative(native({ last_turn_observation: "stop_candidate" }))).toBe("stop_candidate");
  expect(mainStateForPeerNative(peerNative({ last_turn_observation: "stop_candidate" }))).toBe("stop_candidate");
});

it("conflict outranks stop / ended / input", () => {
  expect(mainStateForProjection(projection({
    turn: "stop_candidate",
    activity: {
      effective_value: "idle_candidate", native_activity: "running", screen_activity: "idle_candidate",
      source: "native_hook", confidence: "observed", observed_at_ms: 1, health: "degraded", conflict: true,
    },
  }))).toBe("conflict");
  expect(mainStateForPeerProjection(peerState({
    turn: "ended_reported", pending_input_state: "reported_pending", activity_conflict: true,
  }))).toBe("conflict");
});

it("running outranks idle but not a live input wait", () => {
  const running = {
    effective_value: "running" as const, native_activity: "running" as const, screen_activity: "active" as const,
    source: "native_hook" as const, confidence: "observed" as const, observed_at_ms: 1, health: "fresh" as const, conflict: false,
  };
  expect(mainStateForProjection(projection({ activity: running }))).toBe("running");
  expect(mainStateForProjection(projection({
    activity: running,
    pending: {
      permission: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      input: { count: 1, state: "reported_pending", health: "fresh", observed_at_ms: 1 },
      conflict: false,
    },
  }))).toBe("waiting_input");
});

it.each(["active", "idle_candidate"] as const)("过期的屏幕 %s 只用于诊断", (screen) => {
  const activity = {
    effective_value: screen, native_activity: null, screen_activity: screen,
    source: "screen", confidence: "inferred", observed_at_ms: 1, health: "stale", conflict: false,
  } as const;
  expect(mainStateForProjection(projection({ activity }))).toBe("unknown");
  expect(mainStateForProjection(projection({
    activity: { ...activity, health: "fresh" },
  }))).toBe(screen === "active" ? "screen_active" : "idle_candidate");
  expect(mainStateForPeerProjection(peerState({
    activity: screen, activity_source: "screen", activity_health: "stale",
  }))).toBe("unknown");
});

it("过期屏幕仍可伴随独立的新鲜原生运行事实", () => {
  expect(mainStateForProjection(projection({
    activity: {
      effective_value: "running", native_activity: "running", screen_activity: "idle_candidate",
      source: "native_hook", confidence: "observed", observed_at_ms: 1, health: "fresh", conflict: false,
    },
    channel_health: { screen: "stale", native_hook: "fresh" },
  }))).toBe("running");
});

it("stale or unknown legacy permission evidence is not shown as a live request", () => {
  expect(mainStateForNative(native({
    observation_health: "stale",
    pending_requests: [{ kind: "permission", state: "reported_pending" }],
  }))).not.toBe("permission_reported");
  expect(mainStateForNative(native({
    pending_requests: [{ kind: "permission", state: "unknown" }],
  }))).not.toBe("permission_reported");
  expect(mainStateForPeerNative(peerNative({
    observation_health: "stale", pending_permission_count: 1,
  }))).not.toBe("permission_reported");
  // 仍然会保留降级 / 已知活动事实。
  expect(mainStateForNative(native({
    observation_health: "stale",
    pending_requests: [{ kind: "permission", state: "reported_pending" }],
    activity: "running",
  }))).toBe("running");
});

it("legacy current_turn does not change the main state mapping", () => {
  expect(mainStateForNative(native({ activity: "running", current_turn: "running" }))).toBe("running");
  expect(mainStateForNative(native({ current_turn: "submitted" }))).toBe("unknown");
});

it("outcome detail is omitted only when the main state already says the same thing", () => {
  expect(outcomeForTurn("stop_candidate", "stop_candidate")).toBeUndefined();
  expect(outcomeForTurn("ended_reported", "ended")).toBeUndefined();
  expect(outcomeForTurn("stop_candidate", "idle_candidate")).toBe("stop_candidate");
  expect(outcomeForTurn("ended_reported", "idle_candidate")).toBe("ended_reported");
  expect(outcomeForTurn("interrupted_reported", "unknown")).toBe("interrupted_reported");
  expect(outcomeForTurn("failed_reported", "unknown")).toBe("failed_reported");
  expect(outcomeForTurn("running", "running")).toBeUndefined();
  expect(outcomeForTurn("unknown", "unknown")).toBeUndefined();
});

it("falls back to projection.compatibility.capabilities when evidence argument is omitted", () => {
  expect(mainStateForProjection(projection({
    compatibility: {
      state: "stable",
      compatibility_epoch: "0",
      capabilities: {
        tools: { state: "degraded", last_observed_at_ms: null, reason_code: "scoped_rejected" },
      },
    },
  }))).toBe("degraded");
});
