import { afterEach, expect, it, vi } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";
import { invokeMock, listenMock } from "../../test/setup";
import { useAuth, type EntitlementSnapshot } from "../auth";
import { useStore } from "../store";
import {
  controlSupervisor,
  followAgent,
  paneHasSupervisor,
  startSupervision,
  useSupervision,
} from "../supervision";

const target = {
  pane_id: "pane",
  agent_id: "codex",
  pty_session_id: "pty",
  generation: "2:3",
  provider_id: "p_example",
  model_id: "model",
  task: "",
  max_tokens: 1024,
  max_nanousd: 10_000,
  input_nanousd_per_token: 2,
  output_nanousd_per_token: 3,
  locale: "zh-CN" as const,
};

afterEach(() => {
  vi.useRealTimers();
  useStore.setState({ codingMode: false, chatSessionId: "" });
  useAuth.setState({ snapshot: null });
});

it("uses the current session and exact instance and hides an earlier reply after session switch", async () => {
  const first = {
    instances: [{ id: "relation", pane_id: "pane", generation: "2:3", status: "active" }],
    reports: [],
  };
  let resolveOld!: (value: unknown) => void;
  const pending = new Promise((resolve) => { resolveOld = resolve; });
  const snapshotSessions: Array<string | null> = [];
  let session: string | null = null;
  invokeMock.mockImplementation(async (command, args) => {
    if (command === "supervision_session_set") {
      session = (args as { sessionId: string | null }).sessionId;
      return;
    }
    if (command === "supervision_snapshot") {
      snapshotSessions.push(session);
      return session === "session_a" ? pending : { instances: [], reports: [] };
    }
  });
  const unmount = startSupervision();
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_a",
  });
  await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("supervision_snapshot", undefined));
  await followAgent(target);
  expect(invokeMock).toHaveBeenCalledWith("supervision_follow", {
    args: { ...target, session_id: "session_a" },
  });
  expect(paneHasSupervisor("pane", "2:3")).toBe(true);
  useStore.setState({ chatSessionId: "session_b" });
  resolveOld(first);
  await waitFor(() => expect(session).toBe("session_b"));
  await waitFor(() => expect(snapshotSessions).toContain("session_b"));
  expect(paneHasSupervisor("pane", "2:3")).toBe(false);
  useStore.setState({ codingMode: false });
  await waitFor(() => expect(session).toBeNull());
  await expect(followAgent(target)).rejects.toThrow("supervision_stale");
  unmount();
});

it("unmount resets session state, ignores stale in-flight snapshots, and remount re-syncs", async () => {
  let resolveStale!: (value: unknown) => void;
  const stale = new Promise((resolve) => { resolveStale = resolve; });
  let snapshotCount = 0;
  const setSessions: Array<string | null> = [];
  invokeMock.mockImplementation(async (command, args) => {
    if (command === "supervision_session_set") {
      setSessions.push((args as { sessionId: string | null }).sessionId);
      return;
    }
    if (command === "supervision_snapshot") {
      snapshotCount += 1;
      if (snapshotCount === 1) return stale;
      return {
        instances: [{ id: "rel-2", pane_id: "pane", generation: "2:3", status: "active", issue: null }],
        reports: [],
      };
    }
  });

  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_a",
  });
  const unmountFirst = startSupervision();
  await waitFor(() => expect(snapshotCount).toBe(1));
  unmountFirst();
  resolveStale({
    instances: [{ id: "rel-old", pane_id: "pane", generation: "2:3", status: "active", issue: null }],
    reports: [],
  });
  await Promise.resolve();
  expect(paneHasSupervisor("pane", "2:3")).toBe(false);
  await waitFor(() => expect(setSessions).toContain(null));

  const unmountSecond = startSupervision();
  await waitFor(() => expect(paneHasSupervisor("pane", "2:3")).toBe(true));
  expect(setSessions).toEqual(["session_a", null, "session_a"]);
  unmountSecond();
});

it("still initializes when listen rejects and reflects follow/stop synchronously", async () => {
  listenMock.mockRejectedValueOnce(new Error("listen_unavailable"));
  let active = false;
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      return active ? {
        instances: [{ id: "rel-1", pane_id: "pane", generation: "2:3", status: "active", issue: null }],
        reports: [],
      } : { instances: [], reports: [] };
    }
  });
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_a",
  });
  const unmount = startSupervision();
  await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("supervision_snapshot", undefined));

  await followAgent(target);
  expect(paneHasSupervisor("pane", "2:3")).toBe(true);

  active = true;
  await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("supervision_snapshot", undefined));
  await controlSupervisor("stop", "rel-1");
  expect(paneHasSupervisor("pane", "2:3")).toBe(false);
  unmount();
});

it("preserves optimistic follow state across transient snapshot failure, runs bounded retry, and reconciles on authoritative response", async () => {
  vi.useFakeTimers();
  let mode: "empty" | "reject" | "active" = "empty";
  let snapshotCalls = 0;
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      snapshotCalls += 1;
      if (mode === "reject") throw new Error("snapshot_failed");
      if (mode === "active") {
        return {
          instances: [{ id: "rel-active", pane_id: "pane", generation: "2:3", status: "active", issue: null }],
          reports: [],
        };
      }
      return { instances: [], reports: [] };
    }
  });
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_a",
  });
  const unmount = startSupervision();
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(snapshotCalls).toBe(1);
    expect(paneHasSupervisor("pane", "2:3")).toBe(false);

    // 1. followAgent 后 snapshot 瞬态失败：保持 true，不清理 optimisticActive，走有界重试并在权威 active 回包后收敛
    mode = "reject";
    await followAgent(target);
    await vi.advanceTimersByTimeAsync(0);
    expect(snapshotCalls).toBe(2);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);
    expect(paneHasSupervisor("pane", "2:4")).toBe(false);

    mode = "active";
    await vi.advanceTimersByTimeAsync(300);
    expect(snapshotCalls).toBe(3);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);
    // 已收敛，后续无额外重试
    await vi.advanceTimersByTimeAsync(10_000);
    expect(snapshotCalls).toBe(3);

    // 2. 切新会话再 follow + 瞬态失败，权威 empty 回包后翻转回 false
    mode = "empty";
    useStore.setState({ chatSessionId: "session_b" });
    await vi.advanceTimersByTimeAsync(0);
    const beforeSecondFollow = snapshotCalls;
    mode = "reject";
    await followAgent(target);
    await vi.advanceTimersByTimeAsync(0);
    expect(snapshotCalls).toBe(beforeSecondFollow + 1);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);

    mode = "empty";
    await vi.advanceTimersByTimeAsync(300);
    expect(snapshotCalls).toBe(beforeSecondFollow + 2);
    expect(paneHasSupervisor("pane", "2:3")).toBe(false);

    // 3. 持续失败时最多重试 3 次（300ms / 1000ms / 3000ms），达到上限后停止重试
    mode = "reject";
    const beforeBurst = snapshotCalls;
    await followAgent(target);
    await vi.advanceTimersByTimeAsync(0);
    expect(snapshotCalls).toBe(beforeBurst + 1);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);

    await vi.advanceTimersByTimeAsync(300);
    expect(snapshotCalls).toBe(beforeBurst + 2);
    await vi.advanceTimersByTimeAsync(1_000);
    expect(snapshotCalls).toBe(beforeBurst + 3);
    await vi.advanceTimersByTimeAsync(3_000);
    expect(snapshotCalls).toBe(beforeBurst + 4);
    await vi.advanceTimersByTimeAsync(30_000);
    expect(snapshotCalls).toBe(beforeBurst + 4);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);
  } finally {
    unmount();
  }
});

it("retains confirmed active relation (clearing unverified reports) on transient failure while keeping other generations false", async () => {
  vi.useFakeTimers();
  let triggerUpdate: (() => void) | undefined;
  listenMock.mockImplementationOnce(async (_event, handler) => {
    triggerUpdate = () => handler({ payload: null } as never);
    return () => {};
  });
  let failNext = false;
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      if (failNext) throw new Error("transient_read_error");
      return {
        instances: [{ id: "rel-1", pane_id: "pane", generation: "2:3", status: "active", issue: null }],
        reports: [{
          instance_ref: "rel-1",
          task_revision: "1",
          observation_revision: "1",
          expires_at_ms: Date.now() + 60_000,
          facts: ["running"],
          inference: null,
          blocker: null,
          next_step: null,
          user_action: null,
        }],
      };
    }
  });
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_a",
  });
  const { result, unmount: unmountHook } = renderHook(() => useSupervision());
  const unmount = startSupervision();
  try {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(result.current.instances).toHaveLength(1);
    expect(result.current.reports).toHaveLength(1);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);
    expect(paneHasSupervisor("pane", "2:4")).toBe(false);

    failNext = true;
    await act(async () => {
      triggerUpdate?.();
      await vi.advanceTimersByTimeAsync(0);
    });
    // 瞬态失败保留已确认 instances、清空未证实 reports，同 pane 不同代际仍为 false
    expect(result.current.instances).toHaveLength(1);
    expect(result.current.reports).toHaveLength(0);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);
    expect(paneHasSupervisor("pane", "2:4")).toBe(false);
  } finally {
    act(() => {
      unmount();
    });
    unmountHook();
  }
});

it("fails closed on initial snapshot or session_set failure for a fresh session and reconciles once authoritative empty snapshot arrives", async () => {
  vi.useFakeTimers();
  let failSessionSetOnce = true;
  let failSnapshotOnce = true;
  let sessionSetCalls = 0;
  let snapshotCalls = 0;
  invokeMock.mockImplementation(async (command, args) => {
    if (command === "supervision_session_set") {
      const sid = (args as { sessionId: string | null }).sessionId;
      if (sid !== null) {
        sessionSetCalls += 1;
        if (failSessionSetOnce) {
          failSessionSetOnce = false;
          throw new Error("session_set_transient");
        }
      }
      return;
    }
    if (command === "supervision_snapshot") {
      snapshotCalls += 1;
      if (failSnapshotOnce) {
        failSnapshotOnce = false;
        throw new Error("initial_snapshot_failed");
      }
      return { instances: [], reports: [] };
    }
  });
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_fresh",
  });
  const unmount = startSupervision();
  try {
    // 首次 supervision_session_set 失败：未知初始态保守返回 true，不永久卡死 sync
    await vi.advanceTimersByTimeAsync(0);
    expect(sessionSetCalls).toBe(1);
    expect(snapshotCalls).toBe(0);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);

    // 第一次退避重试（300ms）：先重跑 supervision_session_set 成功，再跑 supervision_snapshot（本次仍失败）
    await vi.advanceTimersByTimeAsync(300);
    expect(sessionSetCalls).toBe(2);
    expect(snapshotCalls).toBe(1);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);

    // 第二次退避重试（1000ms）：session 已同步，直接拿到权威 empty snapshot → 翻转回 false
    await vi.advanceTimersByTimeAsync(1_000);
    expect(sessionSetCalls).toBe(2);
    expect(snapshotCalls).toBe(2);
    expect(paneHasSupervisor("pane", "2:3")).toBe(false);
  } finally {
    unmount();
  }
});

it("keeps optimisticStopped false across transient snapshot failure after controlSupervisor stop", async () => {
  vi.useFakeTimers();
  let failSnapshot = false;
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      if (failSnapshot) throw new Error("stop_refresh_failed");
      return {
        instances: [{ id: "rel-stop", pane_id: "pane", generation: "2:3", status: "active", issue: null }],
        reports: [],
      };
    }
  });
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_stop",
  });
  const unmount = startSupervision();
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);

    failSnapshot = true;
    await controlSupervisor("stop", "rel-stop");
    await vi.advanceTimersByTimeAsync(0);
    // 瞬态失败未清理 optimisticStopped，停用后的实例保持 false
    expect(paneHasSupervisor("pane", "2:3")).toBe(false);
  } finally {
    unmount();
  }
});

it("cancels pending retry timer cleanly on session change and unmount", async () => {
  vi.useFakeTimers();
  let snapshotCalls = 0;
  let shouldFail = true;
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      snapshotCalls += 1;
      if (shouldFail) throw new Error("transient");
      return { instances: [], reports: [] };
    }
  });
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_1",
  });
  const unmount = startSupervision();
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(snapshotCalls).toBe(1);

    // 切会话立即取消旧会话的 300ms 重试定时器
    shouldFail = false;
    useStore.setState({ chatSessionId: "session_2" });
    await vi.advanceTimersByTimeAsync(0);
    expect(snapshotCalls).toBe(2);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(snapshotCalls).toBe(2);

    // 再次制造失败并在重试前 unmount，定时器必须被取消
    shouldFail = true;
    useStore.setState({ chatSessionId: "session_3" });
    await vi.advanceTimersByTimeAsync(0);
    expect(snapshotCalls).toBe(3);
  } finally {
    unmount();
  }
  await vi.advanceTimersByTimeAsync(10_000);
  expect(snapshotCalls).toBe(3);
});

it("观察失效先于旧快照回包时立即撤下指定报告", async () => {
  let sendUpdate!: (payload: unknown) => void;
  listenMock.mockImplementationOnce(async (_event, handler) => {
    sendUpdate = (payload) => handler({ payload } as never);
    return () => {};
  });
  const report = {
    instance_ref: "first", task_revision: "1", observation_revision: "5",
    expires_at_ms: Date.now() + 60_000, facts: ["running"], inference: null,
    blocker: null, next_step: null, user_action: null,
  };
  const independent = { ...report, instance_ref: "second" };
  const initial = { instances: [], reports: [report, independent], display_revision: "1" };
  let resolveOld!: (snapshot: unknown) => void;
  let resolveFresh!: (snapshot: unknown) => void;
  const old = new Promise((resolve) => { resolveOld = resolve; });
  const fresh = new Promise((resolve) => { resolveFresh = resolve; });
  let requests = 0;
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      return [initial, old, fresh][requests++];
    }
  });
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_a",
  });
  const { result, unmount: unmountHook } = renderHook(() => useSupervision());
  const unmount = startSupervision();
  try {
    await waitFor(() => expect(result.current.reports).toEqual([report, independent]));
    act(() => sendUpdate({ display_revision: "1", invalidated_report_refs: [] }));
    await waitFor(() => expect(requests).toBe(2));
    act(() => sendUpdate({ display_revision: "2", invalidated_report_refs: ["first"] }));
    expect(result.current.reports).toEqual([independent]);

    await act(async () => { resolveOld(initial); });
    await waitFor(() => expect(requests).toBe(3));
    expect(result.current.reports).toEqual([independent]);

    const replacement = { ...report, observation_revision: "6" };
    await act(async () => {
      resolveFresh({ instances: [], reports: [replacement, independent], display_revision: "2" });
    });
    expect(result.current.reports).toEqual([replacement, independent]);
    act(() => sendUpdate({ display_revision: "2", invalidated_report_refs: ["first"] }));
    expect(result.current.reports).toEqual([replacement, independent]);
  } finally {
    unmountHook();
    unmount();
  }
});

it("listen 失败后启动周期轮询与指数退避重连恢复：异步接收新 report、relation 过期并丢弃过期 epoch 回包，重连成功后停止降级轮询", async () => {
  vi.useFakeTimers();
  let snapshotPhase: "initial" | "report" | "expired" = "initial";
  let snapshotCount = 0;
  let listenCalls = 0;
  const unlistenSpy = vi.fn();

  listenMock.mockImplementation(async () => {
    listenCalls += 1;
    if (listenCalls <= 3) {
      throw new Error("listen_unavailable");
    }
    return unlistenSpy;
  });

  const reportPayload = {
    instance_ref: "rel-1",
    task_revision: "1",
    observation_revision: "2",
    expires_at_ms: Date.now() + 60_000,
    facts: ["finished checks"],
    inference: null,
    blocker: null,
    next_step: null,
    user_action: null,
  };

  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      snapshotCount += 1;
      if (snapshotPhase === "initial") {
        return {
          instances: [{ id: "rel-1", pane_id: "pane", generation: "2:3", status: "active", issue: null }],
          reports: [],
        };
      }
      if (snapshotPhase === "report") {
        return {
          instances: [{ id: "rel-1", pane_id: "pane", generation: "2:3", status: "active", issue: null }],
          reports: [reportPayload],
        };
      }
      return {
        instances: [{ id: "rel-1", pane_id: "pane", generation: "2:3", status: "disabled", issue: "expired" }],
        reports: [],
      };
    }
  });

  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_a",
  });

  const { result, unmount: unmountHook } = renderHook(() => useSupervision());
  const unmount = startSupervision();
  try {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(snapshotCount).toBe(1);
    expect(listenCalls).toBe(1);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);
    expect(result.current.reports).toEqual([]);

    // 周期轮询 #1 (t=2s): 异步生成了新 report，listen 指数退避第 1 次重连(2s)仍失败
    snapshotPhase = "report";
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(snapshotCount).toBe(2);
    expect(listenCalls).toBe(2);
    expect(result.current.reports).toEqual([reportPayload]);

    // 周期轮询 #2 (t=4s): relation 过期变为 disabled；重连处于 4s 退避等待中
    snapshotPhase = "expired";
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(snapshotCount).toBe(3);
    expect(listenCalls).toBe(2);
    expect(paneHasSupervisor("pane", "2:3")).toBe(false);
    expect(result.current.reports).toEqual([]);

    // t=6s (+2s): listen 第 2 次重连(4s)失败；t=14s (+8s): listen 第 3 次重连(8s)成功，停止后续降级轮询
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(listenCalls).toBe(3);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(8_000);
    });
    expect(listenCalls).toBe(4);
    const afterReconnect = snapshotCount;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(20_000);
    });
    expect(snapshotCount).toBe(afterReconnect);
  } finally {
    act(() => unmount());
    unmountHook();
  }
  expect(unlistenSpy).toHaveBeenCalledTimes(1);
});

it("listen 失败降级轮询期间切会话（ownerEpoch 变化）丢弃旧快照回包，并在 stop 时停止轮询", async () => {
  vi.useFakeTimers();
  listenMock.mockRejectedValue(new Error("listen_unavailable"));

  let resolveSlowPoll!: (v: unknown) => void;
  let callIndex = 0;
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      callIndex += 1;
      if (callIndex === 1) return { instances: [], reports: [] };
      if (callIndex === 2) {
        return new Promise((resolve) => {
          resolveSlowPoll = resolve;
        });
      }
      return { instances: [], reports: [] };
    }
  });

  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_a",
  });

  const unmount = startSupervision();
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(callIndex).toBe(1);

    // 2s 轮询发起第 2 次快照并挂起
    await vi.advanceTimersByTimeAsync(2_000);
    expect(callIndex).toBe(2);

    // 在途期间切会话（ownerEpoch 推进），再让旧回包返回 active → 必须被 ownerEpoch 丢弃
    useStore.setState({ chatSessionId: "session_b" });
    resolveSlowPoll({
      instances: [{ id: "rel-stale", pane_id: "pane", generation: "2:3", status: "active", issue: null }],
      reports: [],
    });
    await vi.advanceTimersByTimeAsync(0);
    expect(paneHasSupervisor("pane", "2:3")).toBe(false);
  } finally {
    unmount();
  }

  const countOnStop = callIndex;
  await vi.advanceTimersByTimeAsync(20_000);
  expect(callIndex).toBe(countOnStop);
});

it("启动期 currentSession 为 null 超过 30s 后再激活会话，周期轮询与 listen 指数退避重连仍可恢复，stop 时清理全部定时器", async () => {
  vi.useFakeTimers();
  let allowListen = false;
  let listenCalls = 0;
  let snapshotCalls = 0;
  const unlistenSpy = vi.fn();

  listenMock.mockImplementation(async () => {
    listenCalls += 1;
    if (!allowListen) {
      throw new Error("listen_unavailable");
    }
    return unlistenSpy;
  });

  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      snapshotCalls += 1;
      return {
        instances: [{ id: "rel-late", pane_id: "pane", generation: "2:3", status: "active", issue: null }],
        reports: [],
      };
    }
  });

  // 启动时无有效会话（codingMode=false）
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: false, chatSessionId: "session_late",
  });

  const unmount = startSupervision();
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(listenCalls).toBe(1);
    expect(snapshotCalls).toBe(0);

    // 超过 30s（推进 65s）：无会话期间不打 snapshot，listen 按 2s -> 4s -> 8s -> 16s -> 30s 退避重连（t=2,6,14,30,60 -> 共 6 次）
    await vi.advanceTimersByTimeAsync(65_000);
    expect(snapshotCalls).toBe(0);
    expect(listenCalls).toBe(6);

    // 激活会话（listen 仍先失败 1 次，确认立即刷新、重置重连退避为 2s，且 2s 轮询在可见态继续工作）
    useStore.setState({ codingMode: true });
    await vi.advanceTimersByTimeAsync(0);
    expect(snapshotCalls).toBe(1);
    expect(listenCalls).toBe(7);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);

    // 页面隐藏时跳过轮询 refresh
    Object.defineProperty(document, "visibilityState", { value: "hidden", configurable: true });
    await vi.advanceTimersByTimeAsync(1_999);
    expect(snapshotCalls).toBe(1);
    await vi.advanceTimersByTimeAsync(1); // t=2s: hidden 跳过 refresh，但重置后的 2s 重连应触发
    expect(snapshotCalls).toBe(1);
    expect(listenCalls).toBe(8);

    // 恢复可见并允许 listen 在下次重连（4s 退避）成功
    Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });
    await vi.advanceTimersByTimeAsync(2_000); // t=4s poll
    expect(snapshotCalls).toBe(2);

    allowListen = true;
    await vi.advanceTimersByTimeAsync(2_000); // t=6s (2s + 4s): poll + listen 重连成功并触发刷新
    expect(listenCalls).toBe(9);
    expect(snapshotCalls).toBe(4);

    // 重连成功后停止降级轮询
    await vi.advanceTimersByTimeAsync(20_000);
    expect(snapshotCalls).toBe(4);
    expect(listenCalls).toBe(9);
  } finally {
    Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });
    unmount();
  }

  // stop 后不再产生任何定时器调用
  const listenAtStop = listenCalls;
  const snapAtStop = snapshotCalls;
  await vi.advanceTimersByTimeAsync(60_000);
  expect(listenCalls).toBe(listenAtStop);
  expect(snapshotCalls).toBe(snapAtStop);
  expect(unlistenSpy).toHaveBeenCalledTimes(1);
});

it("does not treat remote panes or local read-only AGY as supervised during initial snapshot failure", async () => {
  vi.useFakeTimers();
  listenMock.mockResolvedValue(() => {});
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      throw new Error("initial_snapshot_failed");
    }
  });
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_fail",
  });

  const unmount = startSupervision();
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(paneHasSupervisor("pane", "2:3")).toBe(true);
    expect(paneHasSupervisor("pane", "2:3", "claude-code")).toBe(true);
    expect(paneHasSupervisor("remote:dev-1:pane-1", "2:3")).toBe(false);
    expect(paneHasSupervisor("remote:dev-1:pane-1", "2:3", "claude-code")).toBe(false);
    expect(paneHasSupervisor("pane", "2:3", "antigravity-cli")).toBe(false);
  } finally {
    unmount();
  }
});
