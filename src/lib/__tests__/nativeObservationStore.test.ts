import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { invokeMock, listenMock } from "../../test/setup";
import type { AgentStateProjection, NativeObservation, ObservationInstance } from "../agentObservation";
import {
  localObservationFor,
  nativeObservationFor,
  nativeObservationVersion,
  stateProjectionFor,
  subscribeNativeObservation,
  usesObservationFeed,
} from "../nativeObservationStore";
import { applyInteractionEvent, getRunningAgent, __resetRunningAgentsForTests } from "../runningAgents";
import { answerCurrentInteraction } from "../interactionIdentity";
import { useStore } from "../store";

function projection(generation: string, effective: AgentStateProjection["activity"]["effective_value"] = "idle_candidate"): AgentStateProjection {
  return {
    identity: { agent_id: "codex", pane_id: "pane-1", generation },
    activity: {
      effective_value: effective, native_activity: null, screen_activity: "idle_candidate",
      source: "screen", confidence: "inferred", observed_at_ms: 1, health: "fresh", conflict: false,
    },
    turn: "unknown",
    pending: {
      permission: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      input: { count: 0, state: "unknown", health: "unknown", observed_at_ms: null },
      conflict: false,
    },
    background: { known_count: 0, completeness: "unknown", health: "unknown", observed_at_ms: null },
    runtime: {
      model: { state: "unknown", value: null, source: null, confidence: null, observed_at_ms: null, stale_after_ms: null, generation: null, health: "unknown" },
      thinking: { state: "unknown", value: null, source: null, confidence: null, observed_at_ms: null, stale_after_ms: null, generation: null, health: "unknown" },
      permission: { state: "unknown", value: null, source: null, confidence: null, observed_at_ms: null, stale_after_ms: null, generation: null, health: "unknown" },
      context: { state: "unknown", value: null, source: null, confidence: null, observed_at_ms: null, stale_after_ms: null, generation: null, health: "unknown" },
    },
    channel_health: { screen: "fresh", native_hook: "unknown" },
  };
}

const screenOnly = (generation: string, value = projection(generation)): ObservationInstance => ({
  tab_id: "pane-1", agent_id: "codex", generation,
  state_projection_schema: 1, state_projection: value,
});

const nativeOnly = (): NativeObservation => ({
  schema_version: 1, activity: "idle", last_turn_observation: "unknown", observation_health: "observed",
  observed_at_ms: 1, pending_requests: [], background_tasks: [], background_completeness: "snapshot",
  tool_failure_count: 0, source: "native_hook", confidence: "observed",
});

const snapshot = (value: unknown) => {
  invokeMock.mockImplementation(async (command) => command === "agents_observation_snapshot" ? value : undefined);
};
const legacyRequests = () => invokeMock.mock.calls.filter(([command]) => command === "agents_observation_snapshot");
const feedRequests = () => invokeMock.mock.calls.filter(([command]) => command === "agents_observation_feed_snapshot");

beforeEach(() => invokeMock.mockReset());
afterEach(() => vi.useRealTimers());

it("只在 schema=1 且 pane + agent + 可选 generation 完全匹配时返回投影", async () => {
  vi.useFakeTimers();
  snapshot([
    screenOnly("1:100", projection("1:100", "active")),
    { ...screenOnly("2:200"), state_projection_schema: 2 },
    { tab_id: "pane-1", agent_id: "codex", generation: "3:300", state_projection_schema: 1 },
    screenOnly("4:400", projection("4:400", "waiting_input")),
  ]);
  const unsubscribe = subscribeNativeObservation(() => {});
  await vi.advanceTimersByTimeAsync(0);
  expect(stateProjectionFor("pane-1", "codex", "1:100")?.activity.effective_value).toBe("active");
  expect(stateProjectionFor("pane-1", "codex", "2:200")).toBeUndefined();
  expect(stateProjectionFor("pane-1", "codex", "3:300")).toBeUndefined();
  // 省略 generation 时本地卡片（AgentsSidebar 常缺省）仍能取到当前 pane+agent 条目。
  expect(stateProjectionFor("pane-1", "codex")?.activity.effective_value).toBe("active");
  // 显式空串不是身份：绝不匹配任何实例。
  expect(stateProjectionFor("pane-1", "codex", "")).toBeUndefined();
  expect(nativeObservationFor("pane-1", "codex", "")).toBeUndefined();
  expect(stateProjectionFor("pane-1", "codex", "9:900")).toBeUndefined();
  expect(stateProjectionFor("pane-2", "codex", "1:100")).toBeUndefined();
  expect(stateProjectionFor("pane-1", "claude-code", "1:100")).toBeUndefined();
  unsubscribe();
});

it("省略 generation 匹配当前 pane+agent 条目；显式空串不匹配任何实例", async () => {
  vi.useFakeTimers();
  snapshot([
    screenOnly("9:900", projection("9:900", "active")),
    { tab_id: "pane-1", agent_id: "codex", generation: "", state_projection_schema: 1, state_projection: projection("") },
  ]);
  const unsubscribe = subscribeNativeObservation(() => {});
  await vi.advanceTimersByTimeAsync(0);
  // 缺省 generation 的本地卡片可以观察到带代号的当前条目。
  expect(stateProjectionFor("pane-1", "codex")?.activity.effective_value).toBe("active");
  expect(nativeObservationFor("pane-1", "codex")?.generation).toBe("9:900");
  // 显式空串不是身份：即使存在无代号条目也绝不匹配。
  expect(stateProjectionFor("pane-1", "codex", "")).toBeUndefined();
  expect(nativeObservationFor("pane-1", "codex", "")).toBeUndefined();
  unsubscribe();
});

it("没有 state_projection 时不从旧 native_observation 伪造投影", async () => {
  vi.useFakeTimers();
  snapshot([{ tab_id: "pane-1", agent_id: "codex", generation: "1:100", native_observation: nativeOnly() }]);
  const unsubscribe = subscribeNativeObservation(() => {});
  await vi.advanceTimersByTimeAsync(0);
  expect(nativeObservationFor("pane-1", "codex", "1:100")?.native_observation?.activity).toBe("idle");
  expect(stateProjectionFor("pane-1", "codex", "1:100")).toBeUndefined();
  unsubscribe();
});

it("可见时每 2 秒刷新、单在途，卸载后迟到的响应不落入新会话", async () => {
  vi.useFakeTimers();
  let resolveFirst!: (value: unknown) => void;
  invokeMock.mockImplementation(async (command) => command === "agents_observation_snapshot"
    ? new Promise((resolve) => { resolveFirst = resolve; }) : undefined);
  const first = subscribeNativeObservation(() => {});
  await vi.advanceTimersByTimeAsync(0);
  expect(legacyRequests()).toHaveLength(1);
  // 首个请求未结算前推进 5 秒也绝不叠加第二个在途请求。
  await vi.advanceTimersByTimeAsync(5_000);
  expect(legacyRequests()).toHaveLength(1);
  resolveFirst([screenOnly("1:100")]);
  await vi.advanceTimersByTimeAsync(0);
  expect(stateProjectionFor("pane-1", "codex", "1:100")).toBeDefined();

  // 2 秒轮询取到新快照。
  snapshot([screenOnly("2:200")]);
  await vi.advanceTimersByTimeAsync(2_000);
  expect(stateProjectionFor("pane-1", "codex", "2:200")).toBeDefined();

  // 卸载时有在途请求：清空当前快照；迟到响应不得写回。
  let resolveStale!: (value: unknown) => void;
  invokeMock.mockImplementationOnce(() => new Promise((resolve) => { resolveStale = resolve; }));
  await vi.advanceTimersByTimeAsync(2_000);
  first();
  expect(stateProjectionFor("pane-1", "codex", "2:200")).toBeUndefined();

  // 在途期间重新订阅：新的 epoch 等旧请求结算后才真正取数。
  snapshot([screenOnly("4:400")]);
  const second = subscribeNativeObservation(() => {});
  resolveStale([screenOnly("3:300")]);
  await vi.advanceTimersByTimeAsync(0);
  expect(stateProjectionFor("pane-1", "codex", "3:300")).toBeUndefined();
  expect(stateProjectionFor("pane-1", "codex", "4:400")).toBeDefined();
  second();
});

it("隐藏窗口不发起快照请求，恢复可见后继续轮询", async () => {
  vi.useFakeTimers();
  const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
  try {
    snapshot([screenOnly("1:100")]);
    const unsubscribe = subscribeNativeObservation(() => {});
    await vi.advanceTimersByTimeAsync(2_000);
    expect(invokeMock).not.toHaveBeenCalled();
    visibility.mockReturnValue("visible");
    await vi.advanceTimersByTimeAsync(2_000);
    expect(stateProjectionFor("pane-1", "codex", "1:100")).toBeDefined();
    unsubscribe();
  } finally {
    visibility.mockRestore();
  }
});

it("隐藏窗口不重新 notify：订阅者不会每 2 秒被唤醒重渲染", async () => {
  vi.useFakeTimers();
  let notifications = 0;
  snapshot([screenOnly("1:100")]);
  const unsubscribe = subscribeNativeObservation(() => { notifications += 1; });
  await vi.advanceTimersByTimeAsync(0);
  expect(legacyRequests()).toHaveLength(1);
  const afterLoad = notifications;
  const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
  try {
    await vi.advanceTimersByTimeAsync(6_000);
    // 隐藏期间不取数也不 notify；可见后恢复轮询。
    expect(legacyRequests()).toHaveLength(1);
    expect(notifications).toBe(afterLoad);
    visibility.mockReturnValue("visible");
    await vi.advanceTimersByTimeAsync(2_000);
    expect(legacyRequests()).toHaveLength(2);
    expect(notifications).toBeGreaterThan(afterLoad);
  } finally {
    visibility.mockRestore();
    unsubscribe();
  }
});

const liveFrame = (revision: string, session = "session-a", activity: AgentStateProjection["activity"]["effective_value"] = "active") => ({
  epoch: "feed-epoch", revision, gap: false,
  value: { initialized: true, instances: [{
    pane_id: "pane-1", agent_id: "codex", session_id: session, generation: "1:100",
    projection: projection("1:100", activity),
  }] },
});

it("统一订阅先监听，再取快照，按精确 session 与十进制水位消费", async () => {
  vi.useFakeTimers();
  invokeMock.mockResolvedValue(liveFrame("9007199254740993"));
  const unsubscribe = subscribeNativeObservation(() => {});
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(listenMock.mock.calls[0]?.[0]).toBe("agents:observation-feed");
    expect(listenMock.mock.invocationCallOrder[0]).toBeLessThan(invokeMock.mock.invocationCallOrder[0]!);
    expect(localObservationFor("pane-1", "session-a", "codex", "1:100")?.projection?.activity.effective_value).toBe("active");
    expect(localObservationFor("pane-1", "session-b", "codex", "1:100")).toBeUndefined();
    expect(localObservationFor("pane-1", "session-a", "codex", "2:200")).toBeUndefined();
    listenMock.mock.calls[0]![1]({payload: { epoch: "feed-epoch", revision: "9007199254740992", gap: false }});
    await vi.advanceTimersByTimeAsync(0);
    expect(invokeMock).toHaveBeenCalledTimes(1);
  } finally {
    unsubscribe();
  }
});

it("gap 清除旧状态，拒绝低于通知水位的在途回包", async () => {
  vi.useFakeTimers();
  invokeMock.mockResolvedValueOnce(liveFrame("1"));
  let completeStale!: (value: unknown) => void;
  invokeMock.mockImplementationOnce(() => new Promise((resolve) => { completeStale = resolve; }));
  invokeMock.mockResolvedValue(liveFrame("3", "session-b", "waiting_input"));
  const unsubscribe = subscribeNativeObservation(() => {});
  try {
    await vi.advanceTimersByTimeAsync(0);
    const emit = listenMock.mock.calls[0]![1];
    expect(localObservationFor("pane-1", "session-a")).toBeDefined();
    emit({payload: { epoch: "feed-epoch", revision: "2", gap: false }});
    emit({payload: { epoch: "feed-epoch", revision: "3", gap: true }});
    expect(localObservationFor("pane-1", "session-a")).toBeUndefined();
    completeStale(liveFrame("2"));
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-a")).toBeUndefined();
    expect(localObservationFor("pane-1", "session-b")?.projection?.activity.effective_value).toBe("waiting_input");
  } finally {
    unsubscribe();
  }
});

it("同水位 gap 撤销旧投影并重读当前快照", async () => {
  vi.useFakeTimers();
  invokeMock.mockResolvedValueOnce(liveFrame("1"));
  invokeMock.mockResolvedValueOnce(liveFrame("1", "session-b", "waiting_input"));
  const unsubscribe = subscribeNativeObservation(() => {});
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-a")).toBeDefined();
    listenMock.mock.calls[0]![1]({ payload: { epoch: "feed-epoch", revision: "1", gap: true } });
    expect(localObservationFor("pane-1", "session-a")).toBeUndefined();
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-b")?.projection?.activity.effective_value).toBe("waiting_input");
  } finally {
    unsubscribe();
  }
});

it("换代失效水位只遮住旧帧，迟到通知不会遮住已收到的新帧", async () => {
  vi.useFakeTimers();
  invokeMock.mockResolvedValue(liveFrame("1"));
  const unsubscribe = subscribeNativeObservation(() => {});
  try {
    await vi.advanceTimersByTimeAsync(0);
    const emit = listenMock.mock.calls[0]![1];
    emit({ payload: { epoch: "feed-epoch", revision: "1", gap: false, invalidated_panes: ["pane-1"] } });
    expect(localObservationFor("pane-1", "session-a")).toBeUndefined();
    invokeMock.mockResolvedValue(liveFrame("2", "session-a", "waiting_input"));
    emit({ payload: { epoch: "feed-epoch", revision: "2", gap: false } });
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-a")?.projection?.activity.effective_value).toBe("waiting_input");
    emit({ payload: { epoch: "feed-epoch", revision: "1", gap: false, invalidated_panes: ["pane-1"] } });
    expect(localObservationFor("pane-1", "session-a")?.projection?.activity.effective_value).toBe("waiting_input");
  } finally {
    unsubscribe();
  }
});

it("新实例的等待投影不能让旧实例的操作票重新生效", async () => {
  vi.useFakeTimers();
  __resetRunningAgentsForTests();
  useStore.setState(useStore.getInitialState());
  useStore.getState().setTerminalTabs([{
    id: "tab", activePaneId: "pane-1", layout: { kind: "leaf", paneId: "pane-1" }, createdAt: 1,
    panes: { "pane-1": { id: "pane-1", sessionId: "session-a", title: "shell", cwd: "/tmp", status: "alive", hasForeground: true, createdAt: 1 } },
  }]);
  const waiting = { kind: "waiting" as const, tab_id: "pane-1", agent_id: "codex", excerpt: "Continue?", options: [{ key: "1", label: "Allow" }] };
  applyInteractionEvent(waiting);
  const old = getRunningAgent("pane-1")!;
  invokeMock.mockResolvedValue(liveFrame("1", "session-a", "waiting_input"));
  const unsubscribe = subscribeNativeObservation(() => {});
  try {
    await vi.advanceTimersByTimeAsync(0);
    applyInteractionEvent({ ...waiting, kind: "agent_exited" });
    applyInteractionEvent(waiting);
    const next = liveFrame("2", "session-a", "waiting_input");
    next.value.instances[0]!.generation = "2:200";
    next.value.instances[0]!.projection.identity.generation = "2:200";
    invokeMock.mockResolvedValue(next);
    listenMock.mock.calls[0]![1]({ payload: { epoch: "feed-epoch", revision: "2", gap: false } });
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-a")?.projection?.activity.effective_value).toBe("waiting_input");
    expect(await answerCurrentInteraction({ agent: old, sessionId: "session-a" }, "1")).toBeUndefined();
    expect(invokeMock.mock.calls.filter(([command]) => command === "interaction_answer")).toHaveLength(0);
  } finally {
    unsubscribe();
    __resetRunningAgentsForTests();
    useStore.setState(useStore.getInitialState());
  }
});

it("新版观察 feed 在 listen 失败后持续 2 秒轮询恢复，并在隐藏窗口暂停、可见后恢复", async () => {
  vi.useFakeTimers();
  listenMock.mockRejectedValueOnce(new Error("listen unavailable"));
  let currentFrame: unknown = liveFrame("1", "session-a", "active");
  let nextError: Error | null = null;
  invokeMock.mockImplementation(async (command) => {
    if (command !== "agents_observation_feed_snapshot") return undefined;
    if (nextError) {
      const err = nextError;
      nextError = null;
      throw err;
    }
    return currentFrame;
  });

  const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
  const unsubscribe = subscribeNativeObservation(() => {});
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(usesObservationFeed()).toBe(true);
    expect(feedRequests()).toHaveLength(1);
    expect(legacyRequests()).toHaveLength(0);
    expect(localObservationFor("pane-1", "session-a", "codex", "1:100")?.projection?.activity.effective_value).toBe("active");

    // 无 event 监听时按 2s 周期持续轮询拉取新版本。
    const v1 = nativeObservationVersion();
    currentFrame = liveFrame("2", "session-a", "waiting_input");
    await vi.advanceTimersByTimeAsync(1_999);
    expect(feedRequests()).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(feedRequests()).toHaveLength(2);
    expect(localObservationFor("pane-1", "session-a", "codex", "1:100")?.projection?.activity.effective_value).toBe("waiting_input");
    expect(nativeObservationVersion()).toBeGreaterThan(v1);

    // 相同水位轮询不重复 notify，但继续安排下一次轮询。
    const v2 = nativeObservationVersion();
    await vi.advanceTimersByTimeAsync(2_000);
    expect(feedRequests()).toHaveLength(3);
    expect(nativeObservationVersion()).toBe(v2);

    // 轮询期间发生瞬时错误：清空 live 但不回退 legacy，随后即使返回同一水位也能恢复（!live 分支）。
    nextError = new Error("transient feed failure");
    await vi.advanceTimersByTimeAsync(2_000);
    expect(feedRequests()).toHaveLength(4);
    expect(localObservationFor("pane-1", "session-a")).toBeUndefined();
    expect(usesObservationFeed()).toBe(true);
    expect(legacyRequests()).toHaveLength(0);
    const vCleared = nativeObservationVersion();
    expect(vCleared).toBeGreaterThan(v2);

    await vi.advanceTimersByTimeAsync(2_000);
    expect(feedRequests()).toHaveLength(5);
    expect(localObservationFor("pane-1", "session-a", "codex", "1:100")?.projection?.activity.effective_value).toBe("waiting_input");
    expect(nativeObservationVersion()).toBeGreaterThan(vCleared);

    // 隐藏窗口期间暂停拉取，恢复可见后继续轮询并吸收新状态。
    visibility.mockReturnValue("hidden");
    const vBeforeHidden = nativeObservationVersion();
    await vi.advanceTimersByTimeAsync(4_000);
    expect(feedRequests()).toHaveLength(5);
    expect(nativeObservationVersion()).toBe(vBeforeHidden);

    visibility.mockReturnValue("visible");
    currentFrame = liveFrame("3", "session-a", "idle_candidate");
    await vi.advanceTimersByTimeAsync(2_000);
    expect(feedRequests()).toHaveLength(6);
    expect(localObservationFor("pane-1", "session-a", "codex", "1:100")?.projection?.activity.effective_value).toBe("idle_candidate");
  } finally {
    visibility.mockRestore();
    unsubscribe();
  }
  const afterUnsub = feedRequests().length;
  await vi.advanceTimersByTimeAsync(4_000);
  expect(feedRequests()).toHaveLength(afterUnsub);
});

it("新版观察 feed 在途快照时卸载再重订阅，拒绝旧代成功/失败回包及旧代事件并拉取新代快照", async () => {
  vi.useFakeTimers();
  const stop1 = vi.fn();
  const stop2 = vi.fn();
  const stop3 = vi.fn();
  let emit1!: (evt: { payload: unknown }) => void;
  listenMock
    .mockImplementationOnce(async (_event, cb) => {
      emit1 = cb;
      return stop1;
    })
    .mockImplementationOnce(async () => stop2)
    .mockImplementationOnce(async () => stop3);

  let resolveStale: ((value: unknown) => void) | undefined;
  let rejectStale: ((err: unknown) => void) | undefined;
  let callIndex = 0;
  invokeMock.mockImplementation((command) => {
    if (command !== "agents_observation_feed_snapshot") return Promise.resolve(undefined);
    callIndex += 1;
    if (callIndex === 1) return Promise.resolve(liveFrame("1", "session-a", "active"));
    if (callIndex === 2) {
      return new Promise((resolve) => {
        resolveStale = resolve;
      });
    }
    if (callIndex === 3) return Promise.resolve(liveFrame("1", "session-fresh", "waiting_input"));
    if (callIndex === 4) {
      return new Promise((_resolve, reject) => {
        rejectStale = reject;
      });
    }
    return Promise.resolve(liveFrame("1", "session-third", "idle_candidate"));
  });

  let sub1: (() => void) | undefined;
  let sub2: (() => void) | undefined;
  let sub3: (() => void) | undefined;
  try {
    sub1 = subscribeNativeObservation(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(feedRequests()).toHaveLength(1);
    expect(localObservationFor("pane-1", "session-a")?.projection?.activity.effective_value).toBe("active");

    // 触发第 1 代在途快照，期间卸载并立即重订阅（第 2 代）。
    emit1({ payload: { epoch: "feed-epoch", revision: "2", gap: false } });
    expect(feedRequests()).toHaveLength(2);
    sub1();
    sub1 = undefined;
    expect(stop1).toHaveBeenCalledTimes(1);
    expect(localObservationFor("pane-1", "session-a")).toBeUndefined();

    sub2 = subscribeNativeObservation(() => {});
    await vi.advanceTimersByTimeAsync(0);
    // 旧代仍在途时不得并发第 2 个请求。
    expect(feedRequests()).toHaveLength(2);

    // 旧代迟到成功回包被拒绝，finally 立即驱动第 2 代拉取较低水位的新帧。
    resolveStale?.(liveFrame("2", "session-stale", "active"));
    resolveStale = undefined;
    await vi.advanceTimersByTimeAsync(0);
    expect(feedRequests()).toHaveLength(3);
    expect(localObservationFor("pane-1", "session-stale")).toBeUndefined();
    expect(localObservationFor("pane-1", "session-fresh")?.projection?.activity.effective_value).toBe("waiting_input");

    // 旧代 listener 迟到事件同样按 generation 拒绝。
    emit1({ payload: { epoch: "feed-epoch", revision: "9", gap: true } });
    await vi.advanceTimersByTimeAsync(0);
    expect(feedRequests()).toHaveLength(3);
    expect(localObservationFor("pane-1", "session-fresh")?.projection?.activity.effective_value).toBe("waiting_input");

    // 再测旧代在途失败（甚至带 commandMissing 文本）也不得污染新代 mode 为 legacy。
    const emit2 = listenMock.mock.calls[1]![1];
    emit2({ payload: { epoch: "feed-epoch", revision: "2", gap: false } });
    expect(feedRequests()).toHaveLength(4);
    sub2();
    sub2 = undefined;
    expect(stop2).toHaveBeenCalledTimes(1);

    sub3 = subscribeNativeObservation(() => {});
    await vi.advanceTimersByTimeAsync(0);
    expect(feedRequests()).toHaveLength(4);
    rejectStale?.(new Error("Command agents_observation_feed_snapshot not found"));
    rejectStale = undefined;
    await vi.advanceTimersByTimeAsync(0);
    expect(usesObservationFeed()).toBe(true);
    expect(legacyRequests()).toHaveLength(0);
    expect(feedRequests()).toHaveLength(5);
    expect(localObservationFor("pane-1", "session-third")?.projection?.activity.effective_value).toBe("idle_candidate");
  } finally {
    resolveStale?.(liveFrame("2", "session-stale", "active"));
    rejectStale?.(new Error("cleanup"));
    sub1?.();
    sub2?.();
    sub3?.();
    await vi.advanceTimersByTimeAsync(0);
  }
});

it("新版观察 feed 卸载发生在 listen 未决阶段时立即清理迟到 listener 且零快照请求", async () => {
  vi.useFakeTimers();
  const lateStop = vi.fn();
  let resolveListen!: (stop: () => void) => void;
  listenMock.mockImplementationOnce(
    () =>
      new Promise((resolve) => {
        resolveListen = resolve;
      }),
  );
  const unsub = subscribeNativeObservation(() => {});
  unsub();
  resolveListen(lateStop);
  await vi.advanceTimersByTimeAsync(0);
  expect(lateStop).toHaveBeenCalledTimes(1);
  expect(feedRequests()).toHaveLength(0);
  expect(legacyRequests()).toHaveLength(0);
});

it("新版观察 feed 快照失败清空后按 2 秒重试恢复，低水位回包按 250ms 重试，恢复后停止轮询", async () => {
  vi.useFakeTimers();
  // 1. 首次 detect 阶段非 commandMissing 失败不退回 legacy，2 秒后恢复。
  invokeMock
    .mockRejectedValueOnce(new Error("backend warming up"))
    .mockResolvedValueOnce(liveFrame("1", "session-a", "active"))
    .mockRejectedValueOnce(new Error("snapshot_io_error"))
    .mockResolvedValueOnce(liveFrame("1", "session-a", "active")) // 低于 requested=2 的陈旧帧
    .mockResolvedValueOnce(liveFrame("2", "session-a", "waiting_input"))
    .mockResolvedValueOnce({ epoch: "feed-epoch", revision: "bad", value: null }) // 非法帧
    .mockResolvedValueOnce(liveFrame("3", "session-a", "idle_candidate"));

  const unsubscribe = subscribeNativeObservation(() => {});
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(usesObservationFeed()).toBe(true);
    expect(legacyRequests()).toHaveLength(0);
    expect(localObservationFor("pane-1", "session-a")).toBeUndefined();

    await vi.advanceTimersByTimeAsync(2_000);
    expect(localObservationFor("pane-1", "session-a")?.projection?.activity.effective_value).toBe("active");

    // 2. 稳态 feed 快照报错 → clearLive 清空 → 2 秒重试收到低于 requested 的旧帧 → 250ms 快重试恢复。
    const emit = listenMock.mock.calls[0]![1];
    const vLoaded = nativeObservationVersion();
    emit({ payload: { epoch: "feed-epoch", revision: "2", gap: false } });
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-a")).toBeUndefined();
    expect(nativeObservationVersion()).toBeGreaterThan(vLoaded);
    expect(usesObservationFeed()).toBe(true);
    expect(legacyRequests()).toHaveLength(0);

    await vi.advanceTimersByTimeAsync(1_999);
    expect(localObservationFor("pane-1", "session-a")).toBeUndefined();
    await vi.advanceTimersByTimeAsync(1);
    // 返回 revision=1 (< requested=2)，保持清空并排 250ms 重试。
    expect(localObservationFor("pane-1", "session-a")).toBeUndefined();

    await vi.advanceTimersByTimeAsync(250);
    expect(localObservationFor("pane-1", "session-a")?.projection?.activity.effective_value).toBe("waiting_input");

    // 3. 收到非法帧清空，2 秒后恢复；恢复且有有效 listener 时停止轮询。
    emit({ payload: { epoch: "feed-epoch", revision: "3", gap: false } });
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-a")).toBeUndefined();

    await vi.advanceTimersByTimeAsync(2_000);
    expect(localObservationFor("pane-1", "session-a")?.projection?.activity.effective_value).toBe("idle_candidate");
    const countAfterRecover = feedRequests().length;
    await vi.advanceTimersByTimeAsync(6_000);
    expect(feedRequests()).toHaveLength(countAfterRecover);
    expect(legacyRequests()).toHaveLength(0);
  } finally {
    unsubscribe();
  }
});

it("epoch A -> B -> C 切换后保留全部退役 epoch，拒绝迟到的 A 事件与 A/B 在途快照；容量 64 FIFO 淘汰并在完全退订后清空", async () => {
  vi.useFakeTimers();
  const makeEpochFrame = (feedEpoch: string, rev: string, session: string, activity: AgentStateProjection["activity"]["effective_value"] = "active") => ({
    epoch: feedEpoch,
    revision: rev,
    gap: false,
    value: {
      initialized: true,
      instances: [{
        pane_id: "pane-1",
        agent_id: "codex",
        session_id: session,
        generation: "1:100",
        projection: projection("1:100", activity),
      }],
    },
  });

  let emit!: (evt: { payload: unknown }) => void;
  listenMock.mockImplementationOnce(async (_event, cb) => {
    emit = cb;
    return () => {};
  });

  let resolveB!: (v: unknown) => void;
  let resolveC!: (v: unknown) => void;
  let callIndex = 0;
  invokeMock.mockImplementation((command) => {
    if (command !== "agents_observation_feed_snapshot") return Promise.resolve(undefined);
    callIndex += 1;
    if (callIndex === 1) return Promise.resolve(makeEpochFrame("epoch-A", "1", "session-A", "active"));
    if (callIndex === 2) return new Promise((resolve) => { resolveB = resolve; });
    if (callIndex === 3) return new Promise((resolve) => { resolveC = resolve; });
    return Promise.resolve(makeEpochFrame("epoch-C", "2", "session-C", "waiting_input"));
  });

  let unsubscribe = subscribeNativeObservation(() => {});
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-A")?.projection?.activity.effective_value).toBe("active");

    // A -> B：A 退役，B 快照保持在途
    emit({ payload: { epoch: "epoch-B", revision: "1", gap: false } });
    expect(feedRequests()).toHaveLength(2);

    // B 尚未返回时又切到 C：B 退役，epoch-A 和 epoch-B 均进入 retiredEpochs
    emit({ payload: { epoch: "epoch-C", revision: "1", gap: false } });
    // 交错场景：B 的在途快照先落定为 epoch-A / epoch-B 均应被拒绝，live 不被陈旧帧污染
    resolveB(makeEpochFrame("epoch-A", "9", "session-A-late", "idle_candidate"));
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-A-late")).toBeUndefined();
    expect(feedRequests()).toHaveLength(3);

    resolveC(makeEpochFrame("epoch-C", "1", "session-C", "waiting_input"));
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-C")?.projection?.activity.effective_value).toBe("waiting_input");

    // 迟到的 epoch-A 事件（含 gap=true）必须被拒绝，不能 clearLive 或触发新请求
    const reqsBeforeLateA = feedRequests().length;
    emit({ payload: { epoch: "epoch-A", revision: "99", gap: true } });
    await vi.advanceTimersByTimeAsync(0);
    expect(feedRequests()).toHaveLength(reqsBeforeLateA);
    expect(localObservationFor("pane-1", "session-C")?.projection?.activity.effective_value).toBe("waiting_input");

    // 验证 64 上限 FIFO 淘汰：连续推进 65 个新 epoch（epoch-0 .. epoch-64），最早的 epoch-A 被挤出
    invokeMock.mockImplementation(async (command) => {
      if (command !== "agents_observation_feed_snapshot") return undefined;
      return makeEpochFrame(currentTestEpoch, "1", `session-${currentTestEpoch}`, "active");
    });
    let currentTestEpoch = "epoch-C";
    for (let i = 0; i < 65; i += 1) {
      currentTestEpoch = `epoch-${i}`;
      emit({ payload: { epoch: currentTestEpoch, revision: "1", gap: false } });
      await vi.advanceTimersByTimeAsync(0);
    }
    // 此时 epoch-A 已在超过 64 次切换后被 FIFO 淘汰；而最近的 epoch-63 仍在 retiredEpochs 中被拒绝
    const reqsBefore63 = feedRequests().length;
    emit({ payload: { epoch: "epoch-63", revision: "2", gap: false } });
    await vi.advanceTimersByTimeAsync(0);
    expect(feedRequests()).toHaveLength(reqsBefore63);

    // 确认 epoch-A 被 FIFO 淘汰后可再次接纳（若在 64 内则仍被拒）
    currentTestEpoch = "epoch-A";
    emit({ payload: { epoch: "epoch-A", revision: "1", gap: false } });
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-epoch-A")).toBeDefined();
  } finally {
    unsubscribe();
  }

  // 完全退订后 retiredEpochs 清空：重订阅后连最近退役的 epoch-63 也能重新接纳
  listenMock.mockImplementationOnce(async () => () => {});
  invokeMock.mockResolvedValueOnce(makeEpochFrame("epoch-63", "1", "session-resub", "active"));
  unsubscribe = subscribeNativeObservation(() => {});
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(localObservationFor("pane-1", "session-resub")?.projection?.activity.effective_value).toBe("active");
  } finally {
    unsubscribe();
  }
});
