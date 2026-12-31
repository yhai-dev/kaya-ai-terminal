// handoffDispatch v2 跨机派发与 A 端感知验收单测:
// - 远程闸序: device_offline (含 incompatible_version) / device_no_agent /
//   observe-only (no_grant, 不调本机 controlGrantRequest);
// - 远程目标绕过 legacySchedulingGate;
// - peerAgentWrite({ queueOnGrant: true, origin: { kind: "todo_dock", todo_id } }):
//   - ok → running;
//   - need_grant → 留 pending + pendingGrantByTodoId 锁防重入 + 推跨机授权卡;
//   - handleTodoPeerGrantResolved(approved_and_executed) → running;
//   - handleTodoPeerGrantResolved(denied/expired/write_failed) / failPendingTodoGrantsForDevice → 释锁回 pending;
// - A 端完整感知验收闭环:
//   - handleQueueInteraction 消费 remote: busy/idle 边沿 → firePerceiveTurn;
//   - fireTurn 跳过本机 taskRepoDigest、绑定完整 remote target、prompt 携带 native tab_id + device_id;
//   - fireProgressReport 纳入远程 pane 并跳过 taskRepoDigest。
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  flushPersistedState,
  notifyPersistQuotaRecovered,
  useStore,
  type AgentTodo,
} from "../store";
import { useAuth } from "../auth";
import { invokeMock, toastWarningMock, toastErrorMock } from "../../test/setup";
import { buildLegacyMigrationBatch } from "../legacyMigration";

vi.mock("../llm", () => ({
  runAgent: vi.fn().mockResolvedValue("started"),
  isLocalBaseUrl: vi.fn(() => false),
}));
vi.mock("../llmEventListener", () => ({ getCurrentTurnConversationId: vi.fn(() => "conv_1") }));
const bindAgentTargetMock = vi.hoisted(() => vi.fn());
vi.mock("../chatCommands", () => ({ bindAgentTarget: bindAgentTargetMock }));

const handleControlGrantRequestMock = vi.hoisted(() => vi.fn(async () => {}));
vi.mock("../controlGrants", () => ({
  isGranted: vi.fn(() => true),
  invalidateGrantMirror: vi.fn(),
  hasPendingGrantRequest: vi.fn(() => false),
  healGrantMirrorFromRust: vi.fn(async () => false),
  handleControlGrantRequest: handleControlGrantRequestMock,
}));

const controlGrantRequestMock = vi.hoisted(() => vi.fn());
const agentCommandMock = vi.hoisted(() => vi.fn());
const taskRepoDigestMock = vi.hoisted(() => vi.fn());
vi.mock("../tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../tauri")>()),
  controlGrantRequest: controlGrantRequestMock,
  agentCommand: agentCommandMock,
  taskRepoDigest: taskRepoDigestMock,
}));

const peerAgentWriteMock = vi.hoisted(() => vi.fn());
vi.mock("../peer", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../peer")>()),
  peerAgentWrite: peerAgentWriteMock,
}));

const listPeerDevicesMock = vi.hoisted(() => vi.fn());
const liveAgentListeners = vi.hoisted(() => new Set<(evt: TuiInteractionPayload) => void>());
const remotePaneExitListeners = vi.hoisted(() => new Set<(paneId: string) => void>());
vi.mock("../peerSync", () => ({
  listPeerDevices: listPeerDevicesMock,
  peerDeviceLabel: (deviceId: string, fallback?: string) => {
    const found = (listPeerDevicesMock() as PeerInfoV2[]).find((d) => d.device_id === deviceId);
    return found?.device_name ?? fallback ?? deviceId;
  },
  onPeerLiveAgentEvent: vi.fn((cb: (evt: TuiInteractionPayload) => void) => {
    liveAgentListeners.add(cb);
    return () => {
      liveAgentListeners.delete(cb);
    };
  }),
  onPeerRemotePaneExit: vi.fn((cb: (paneId: string) => void) => {
    remotePaneExitListeners.add(cb);
    return () => {
      remotePaneExitListeners.delete(cb);
    };
  }),
}));

vi.mock("../runningAgents", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../runningAgents")>()),
  getRunningAgent: vi.fn(() => undefined),
  listRunningAgents: vi.fn(() => []),
}));

import { runAgent } from "../llm";
import { isGranted } from "../controlGrants";
import {
  dispatchAgentTodoNow,
  failPendingTodoGrantsForDevice,
  fireProgressReport,
  getActiveQueueTurn,
  handleQueueInteraction,
  handleTodoPeerGrantResolved,
  legacySchedulingBusy,
  notifyPerceiveVerdict,
  peekDispatchBlockReason,
  reconcileTodoList,
  settleQueueTurn,
  sweepTimingAsks,
  __resetHandoffDispatchForTests,
} from "../handoffDispatch";
import { recordActivity } from "../activityLedger";
import { DISPATCHED_RECONCILE_MS, PERCEIVE_MIN_INTERVAL_MS, SENSING_STUCK_MAX } from "../handoffQueueCore";
import { dispatchableNow, remoteDispatchBlockReason } from "../handoffQueueCore";
import { getRunningAgent, listRunningAgents, remotePaneId, type RunningAgentInfo } from "../runningAgents";
import type { PeerInfoV2 } from "../peer";
import type { TuiInteractionPayload } from "../tauri";

const runAgentMock = vi.mocked(runAgent);
taskRepoDigestMock.mockResolvedValue({ kind: "not_a_repo" });

const PAID_SNAPSHOT = {
  user_id: "usr_t",
  provider: "wechat",
  plan: "trial",
  status: "active",
  has_access: true,
  trial_expires_at: new Date(Date.now() + 5 * 86400000).toISOString(),
  subscription_expires_at: null,
} as never;

let peerDevices: PeerInfoV2[];

function seedPeerDevice(d: {
  deviceId: string;
  online: boolean;
  deviceName?: string;
  incompatible?: boolean;
}): void {
  peerDevices = peerDevices.filter((x) => x.device_id !== d.deviceId);
  peerDevices.push({
    device_id: d.deviceId,
    device_name: d.deviceName ?? "公司 PC",
    online: d.online,
    protocol_v: d.incompatible ? 1 : 2,
    incompatible_version: Boolean(d.incompatible),
    last_seen_ms: 1,
  });
}

function remoteInstance(
  deviceId: string,
  tabId: string,
  agentId = "kimi-code",
  state: RunningAgentInfo["state"] = "idle",
  accessMode: "observe" | "control" = "control",
  generation = "100:1",
): RunningAgentInfo {
  return {
    paneId: remotePaneId(deviceId, tabId),
    agentId,
    displayName: "Kimi Code",
    instanceId: "Kimi Code #7",
    instanceNumber: 7,
    state,
    excerpt: "",
    excerptSticky: false,
    options: [],
    seq: 1,
    origin: { deviceId, deviceName: "公司 PC" },
    generation,
    accessMode,
  };
}

async function seedTodo(
  target: { agentId: string; paneId?: string; deviceId?: string },
  over: Partial<AgentTodo> = {},
): Promise<string> {
  const id = (await useStore.getState().addAgentTodo({ title: "联调", brief: "修复单测", target }))!;
  if (Object.keys(over).length) {
    useStore.setState((s) => ({
      todoList: s.todoList.map((t) => (t.id === id ? { ...t, ...over } : t)),
    }));
  }
  return id;
}

const todoState = (id: string) => useStore.getState().todoList.find((t) => t.id === id);

beforeEach(() => {
  __resetHandoffDispatchForTests();
  runAgentMock.mockReset();
  runAgentMock.mockResolvedValue("started");
  peerAgentWriteMock.mockReset();
  peerAgentWriteMock.mockResolvedValue({ status: "ok" });
  handleControlGrantRequestMock.mockReset();
  controlGrantRequestMock.mockReset();
  vi.mocked(isGranted).mockReset().mockReturnValue(true);
  agentCommandMock.mockReset();
  taskRepoDigestMock.mockReset();
  taskRepoDigestMock.mockResolvedValue({ kind: "not_a_repo" });
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === "coordination_scheduling_authority") {
      return { authority: "legacy", writer_epoch: 0, tombstone: false };
    }
    return undefined;
  });
  bindAgentTargetMock.mockReset();
  toastWarningMock.mockClear();
  toastErrorMock.mockClear();
  peerDevices = [];
  listPeerDevicesMock.mockReset();
  listPeerDevicesMock.mockImplementation(() => peerDevices.map((d) => ({ ...d })));
  vi.mocked(getRunningAgent).mockReturnValue(undefined);
  vi.mocked(listRunningAgents).mockReturnValue([]);
  useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT });
  useStore.setState({
    todoList: [],
    codingMode: true,
    llmStreaming: false,
    llm: { ...useStore.getState().llm, apiKey: "k" },
    agentTarget: null,
    pendingAgentTargetNote: null,
    codexRuntimeStatus: {
      available: true,
      reason_code: "ok",
      platform_supported: true,
      sidecar_verified: true,
      gateway_running: true,
      active_domains: 0,
      max_domains: 4,
      pinned_version: "0.178.0",
      native_capabilities_enabled: false,
    },
  });
});

describe("本机待办的派发目标回退", () => {
  it("只有同类远程实例时保持待执行且不请求授权", async () => {
    const remote = remoteInstance("dev-b", "t1");
    const id = await seedTodo({ agentId: "kimi-code" });
    vi.mocked(listRunningAgents).mockReturnValue([remote]);
    vi.mocked(getRunningAgent).mockImplementation((paneId) => paneId === remote.paneId ? remote : undefined);
    vi.mocked(isGranted).mockReturnValueOnce(false);

    await dispatchAgentTodoNow(id);

    expect(controlGrantRequestMock).not.toHaveBeenCalled();
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(peekDispatchBlockReason(id)).toBe("no_instance");
    expect(todoState(id)).toMatchObject({ state: "pending", target: { agentId: "kimi-code" } });
    expect(todoState(id)?.target.paneId).toBeUndefined();
  });

  it("远程实例排在前面时仅请求本机实例的授权", async () => {
    const remote = remoteInstance("dev-b", "t1");
    const local: RunningAgentInfo = {
      paneId: "local-pane",
      agentId: "kimi-code",
      displayName: "Kimi Code",
      instanceId: "Kimi Code #8",
      instanceNumber: 8,
      state: "idle",
      excerpt: "",
      excerptSticky: false,
      options: [],
      seq: 2,
    };
    const id = await seedTodo({ agentId: "kimi-code" });
    const agents = [remote, local];
    vi.mocked(listRunningAgents).mockReturnValue(agents);
    vi.mocked(getRunningAgent).mockImplementation((paneId) => agents.find((agent) => agent.paneId === paneId));
    vi.mocked(isGranted).mockReturnValueOnce(false);
    controlGrantRequestMock.mockResolvedValue("emitted");

    await dispatchAgentTodoNow(id);

    expect(controlGrantRequestMock).toHaveBeenCalledExactlyOnceWith(local.paneId);
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
  });
});

describe("远程派发闸(resolveDispatchGate v2)", () => {
  it("device 离线或 incompatible_version → device_offline", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: false });
    const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b" });
    expect(peekDispatchBlockReason(id)).toBe("device_offline");

    seedPeerDevice({ deviceId: "dev-b", online: true, incompatible: true });
    expect(peekDispatchBlockReason(id)).toBe("device_offline");
    await dispatchAgentTodoNow(id);
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
  });

  it("设备在线但无运行实例 → device_no_agent；仅 observe → no_grant 且不调本机 controlGrantRequest", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b" });
    expect(peekDispatchBlockReason(id)).toBe("device_no_agent");

    const obs = remoteInstance("dev-b", "t1", "kimi-code", "idle", "observe");
    vi.mocked(listRunningAgents).mockReturnValue([obs]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === obs.paneId ? obs : undefined));
    expect(peekDispatchBlockReason(id)).toBe("no_grant");
    await dispatchAgentTodoNow(id);
    expect(controlGrantRequestMock).not.toHaveBeenCalled();
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
    expect(toastWarningMock).toHaveBeenCalledWith(expect.stringContaining("只读"));
  });

  it("真实 legacySchedulingGate: coordination 权威下允许远程派发(ok/ambiguous/need_grant→approved_and_executed)，migrating 下零写入阻断", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", "t1", "kimi-code", "idle", "control", "gen-77");
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));

    // 1. coordination 权威 (tombstone: true): 远程 ok -> running, ambiguous -> failed(sensing_failed), need_grant -> running
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === "coordination_scheduling_authority"
        ? { authority: "coordination", writer_epoch: 3, tombstone: true }
        : undefined,
    );
    const idOk = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    await dispatchAgentTodoNow(idOk);
    expect(peerAgentWriteMock).toHaveBeenCalledWith(
      expect.objectContaining({
        deviceId: "dev-b",
        paneId: "t1",
        agentId: "kimi-code",
        generation: "gen-77",
        submit: true,
        queueOnGrant: true,
        origin: { kind: "todo_dock", todo_id: idOk },
      }),
    );
    expect(todoState(idOk)?.state).toBe("running");
    expect(todoState(idOk)?.target.paneId).toBe(inst.paneId);
    expect(todoState(idOk)?.remoteAttempt).toBeUndefined();

    // 清除 running 占位与冷却时间以继续测试同 pane 的 ambiguous 与 need_grant 分支
    await useStore.getState().transitionAgentTodo(idOk, "done");
    __resetHandoffDispatchForTests();

    const idAmb = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    peerAgentWriteMock.mockResolvedValueOnce({ status: "err", code: "ambiguous" });
    await dispatchAgentTodoNow(idAmb);
    expect(todoState(idAmb)?.state).toBe("failed");
    expect(todoState(idAmb)?.failCause).toBe("sensing_failed");
    expect(todoState(idAmb)?.remoteAttempt).toBeUndefined();

    const idGrant = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    peerAgentWriteMock.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-coord-1",
      preview: "fix",
    });
    await dispatchAgentTodoNow(idGrant);
    expect(todoState(idGrant)?.state).toBe("pending");
    expect(todoState(idGrant)?.remoteAttempt?.status).toBe("pending_grant");
    await handleTodoPeerGrantResolved({
      grant_id: "g-coord-1",
      device_id: "dev-b",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-77",
      resolution: { status: "approved_and_executed" },
    });
    expect(todoState(idGrant)?.state).toBe("running");
    expect(todoState(idGrant)?.remoteAttempt).toBeUndefined();

    // 2. migrating 权威 (tombstone: true): 必须在 peerAgentWrite 前阻断
    await useStore.getState().transitionAgentTodo(idGrant, "done");
    __resetHandoffDispatchForTests();
    peerAgentWriteMock.mockClear();
    const idMigrating = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === "coordination_scheduling_authority"
        ? { authority: "migrating", writer_epoch: 4, tombstone: true }
        : undefined,
    );
    await dispatchAgentTodoNow(idMigrating);
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
    expect(todoState(idMigrating)?.state).toBe("pending");
    expect(todoState(idMigrating)?.remoteAttempt).toBeUndefined();
  });
});

describe("远程 NeedGrant 锁定与 GrantSync::Resolved 推进", () => {
  function setupControlRemote() {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", "t1", "kimi-code", "idle", "control", "gen-88");
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));
    return inst;
  }

  it("收到 NeedGrant 时留在 pending、加锁防重入并推送授权卡；approved_and_executed 转 running", async () => {
    const inst = setupControlRemote();
    peerAgentWriteMock.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-todo-1",
      preview: "联调\n\n修复单测",
    });
    const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });

    await dispatchAgentTodoNow(id);
    expect(todoState(id)?.state).toBe("pending");
    expect(todoState(id)?.attempts).toBe(0);
    expect(peekDispatchBlockReason(id)).toBe("in_flight");
    expect(handleControlGrantRequestMock).toHaveBeenCalledWith(
      expect.objectContaining({
        tab_id: "t1",
        grant_id: "g-todo-1",
        device_id: "dev-b",
        generation: "gen-88",
        direction: "incoming",
      }),
    );

    // 锁生效期间不可重复派发
    await dispatchAgentTodoNow(id);
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(1);

    await handleTodoPeerGrantResolved({
      grant_id: "g-todo-1",
      device_id: "dev-b",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-88",
      resolution: { status: "approved_and_executed" },
    });
    expect(todoState(id)?.state).toBe("running");
    expect(todoState(id)?.attempts).toBe(1);
    expect(peekDispatchBlockReason(id)).toBe("not_pending");
  });

  it("NeedGrant 收到 denied 时释锁回 pending 允许重派；设备离线收敛为 failed(sensing_failed)", async () => {
    const inst = setupControlRemote();
    peerAgentWriteMock.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-todo-2",
      preview: "x",
    });
    const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    await dispatchAgentTodoNow(id);
    expect(peekDispatchBlockReason(id)).toBe("in_flight");

    await handleTodoPeerGrantResolved({
      grant_id: "g-todo-2",
      device_id: "dev-b",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-88",
      resolution: { status: "denied" },
    });
    expect(todoState(id)?.state).toBe("pending");
    expect(peekDispatchBlockReason(id)).toBeNull();

    // 再次 NeedGrant 后设备离线应收敛为 failed(sensing_failed)，阻断重复派发
    peerAgentWriteMock.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-todo-3",
      preview: "y",
    });
    await dispatchAgentTodoNow(id);
    expect(peekDispatchBlockReason(id)).toBe("in_flight");
    expect(todoState(id)?.remoteAttempt).toMatchObject({
      status: "pending_grant",
      grantId: "g-todo-3",
    });
    await failPendingTodoGrantsForDevice("dev-b");
    expect(todoState(id)?.state).toBe("failed");
    expect(todoState(id)?.failCause).toBe("sensing_failed");
    expect(todoState(id)?.remoteAttempt).toBeUndefined();
    expect(peekDispatchBlockReason(id)).toBe("not_pending");
    await dispatchAgentTodoNow(id);
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(2);
  });

  it("Round-2 #2/#3/#9/#14: 持久化 remoteAttempt、早到终态即时对账、五元组校验、4 KiB 拒发与重启/断线收敛", async () => {
    const inst = setupControlRemote();

    // 1. > 4 KiB Todo 文本在写 remoteAttempt 与调用 peerAgentWrite 前即 fail-closed 拒发（不静默截断）
    const idTooLong = (await useStore.getState().addAgentTodo({
      title: "超长跨机任务",
      brief: "a".repeat(4100),
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId },
    }))!;
    await dispatchAgentTodoNow(idTooLong);
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
    expect(todoState(idTooLong)?.remoteAttempt).toBeUndefined();
    expect(toastWarningMock).toHaveBeenCalledWith(expect.stringContaining("4 KiB"));

    // 2. peerAgentWrite 发出前即持久记录 remoteAttempt(status="sending")，期间阻断重派与 migration 误判
    let resolveInFlight!: (v: unknown) => void;
    peerAgentWriteMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveInFlight = resolve;
        }),
    );
    const idSending = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b" });
    const dispatchPromise = dispatchAgentTodoNow(idSending);
    await vi.waitFor(() => expect(peerAgentWriteMock).toHaveBeenCalledTimes(1));

    const mid = todoState(idSending)!;
    expect(mid.state).toBe("pending");
    expect(mid.remoteAttempt).toMatchObject({
      status: "sending",
      deviceId: "dev-b",
      paneId: inst.paneId,
      tabId: "t1",
      agentId: "kimi-code",
      generation: "gen-88",
    });
    expect(legacySchedulingBusy()).toBe(true);
    expect(peekDispatchBlockReason(idSending)).toBe("in_flight");
    expect(remoteDispatchBlockReason(mid, [inst], peerDevices)).toBe("in_flight");
    expect(dispatchableNow(mid, [inst], peerDevices)).toBe(false);
    const migBatch = await buildLegacyMigrationBatch([mid]);
    expect(migBatch.records[0]?.delivery).toBe("maybe_delivered");

    // 断线时 sending 状态也收敛为 failed(sensing_failed) 且保留未钉条目的目标 paneId
    await failPendingTodoGrantsForDevice("dev-b");
    resolveInFlight({ status: "need_grant", grant_id: "g-after-offline", preview: "x" });
    await dispatchPromise;
    expect(todoState(idSending)?.state).toBe("failed");
    expect(todoState(idSending)?.failCause).toBe("sensing_failed");
    expect(todoState(idSending)?.remoteAttempt).toBeUndefined();
    expect(todoState(idSending)?.target.paneId).toBe(inst.paneId);
    expect(legacySchedulingBusy()).toBe(false);

    // 3. 重启恢复(reconcileTodoList): pending + remoteAttempt(sending/pending_grant) 收敛为 failed(sensing_failed) 并阻断重派
    const idRestartAttempt = await seedTodo(
      { agentId: "kimi-code", deviceId: "dev-b" },
      {
        remoteAttempt: {
          status: "pending_grant",
          deviceId: "dev-b",
          paneId: inst.paneId,
          tabId: "t1",
          agentId: "kimi-code",
          generation: "gen-88",
          grantId: "g-restart",
          startedAt: 100,
        },
      },
    );
    await reconcileTodoList({ normalizeOnRestart: true });
    expect(todoState(idRestartAttempt)?.state).toBe("failed");
    expect(todoState(idRestartAttempt)?.failCause).toBe("sensing_failed");
    expect(todoState(idRestartAttempt)?.remoteAttempt).toBeUndefined();
    expect(todoState(idRestartAttempt)?.target.paneId).toBe(inst.paneId);
    expect(peekDispatchBlockReason(idRestartAttempt)).toBe("not_pending");

    // 4. 早到 handleTodoPeerGrantResolved 先于 peerAgentWrite need_grant 返回到达 → 立即收敛不卡死
    peerAgentWriteMock.mockImplementationOnce(async () => {
      await handleTodoPeerGrantResolved({
        grant_id: "g-early-todo",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-88",
        resolution: { status: "approved_and_executed" },
      });
      return { status: "need_grant", grant_id: "g-early-todo", preview: "early" };
    });
    const idEarly = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    await dispatchAgentTodoNow(idEarly);
    expect(todoState(idEarly)?.state).toBe("running");
    expect(todoState(idEarly)?.remoteAttempt).toBeUndefined();
    expect(handleControlGrantRequestMock).toHaveBeenCalledWith(
      expect.objectContaining({ grant_id: "g-early-todo", grant_source: "todo_dock" }),
    );
    await useStore.getState().transitionAgentTodo(idEarly, "done");
    __resetHandoffDispatchForTests();

    // 4b. need_grant 返回时设备已离线（且无早到权威终态）→ 收敛 failed(sensing_failed) 且不推送悬挂 pending 授权卡
    handleControlGrantRequestMock.mockClear();
    useStore.setState({ messages: [] });
    peerAgentWriteMock.mockImplementationOnce(async () => {
      seedPeerDevice({ deviceId: "dev-b", online: false });
      return { status: "need_grant", grant_id: "g-offline-after-write", preview: "offline" };
    });
    const idOfflineAfterWrite = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    await dispatchAgentTodoNow(idOfflineAfterWrite);
    expect(todoState(idOfflineAfterWrite)?.state).toBe("failed");
    expect(todoState(idOfflineAfterWrite)?.failCause).toBe("sensing_failed");
    expect(todoState(idOfflineAfterWrite)?.remoteAttempt).toBeUndefined();
    expect(handleControlGrantRequestMock).not.toHaveBeenCalled();
    expect(useStore.getState().messages.filter((m) => m.grantRequest)).toHaveLength(0);
    seedPeerDevice({ deviceId: "dev-b", online: true });

    // 5. 五元组任一字段失配不得清锁或推进 Todo；完全匹配后才推进
    const idTuple = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    peerAgentWriteMock.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-5t",
      preview: "check",
    });
    await dispatchAgentTodoNow(idTuple);
    const badTuples = [
      { device_id: "dev-other", pane_id: "t1", agent_id: "kimi-code", generation: "gen-88" },
      { device_id: "dev-b", pane_id: "t-other", agent_id: "kimi-code", generation: "gen-88" },
      { device_id: "dev-b", pane_id: "t1", agent_id: "codex", generation: "gen-88" },
      { device_id: "dev-b", pane_id: "t1", agent_id: "kimi-code", generation: "gen-wrong" },
    ];
    for (const bad of badTuples) {
      await handleTodoPeerGrantResolved({
        grant_id: "g-5t",
        ...bad,
        resolution: { status: "approved_and_executed" },
      });
      expect(todoState(idTuple)?.state).toBe("pending");
      expect(todoState(idTuple)?.remoteAttempt?.grantId).toBe("g-5t");
    }
    await handleTodoPeerGrantResolved({
      grant_id: "g-5t",
      device_id: "dev-b",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-88",
      resolution: { status: "approved_and_executed" },
    });
    expect(todoState(idTuple)?.state).toBe("running");
    expect(todoState(idTuple)?.remoteAttempt).toBeUndefined();
    await useStore.getState().transitionAgentTodo(idTuple, "done");
    __resetHandoffDispatchForTests();

    // 6. unexpected approved(无 executed) / err(internal) / 未知异常 均不伪造 running，而是锁定 failed(sensing_failed)
    const idUnexpectedApproved = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    peerAgentWriteMock.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-unexec",
      preview: "x",
    });
    await dispatchAgentTodoNow(idUnexpectedApproved);
    await handleTodoPeerGrantResolved({
      grant_id: "g-unexec",
      device_id: "dev-b",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-88",
      resolution: { status: "approved" },
    });
    expect(todoState(idUnexpectedApproved)?.state).toBe("failed");
    expect(todoState(idUnexpectedApproved)?.failCause).toBe("sensing_failed");

    const idInternal = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    peerAgentWriteMock.mockResolvedValueOnce({ status: "err", code: "internal" });
    await dispatchAgentTodoNow(idInternal);
    expect(todoState(idInternal)?.state).toBe("failed");
    expect(todoState(idInternal)?.failCause).toBe("sensing_failed");

    const idIpcErr = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    peerAgentWriteMock.mockRejectedValueOnce(new Error("transport reset"));
    await dispatchAgentTodoNow(idIpcErr);
    expect(todoState(idIpcErr)?.state).toBe("failed");
    expect(todoState(idIpcErr)?.failCause).toBe("sensing_failed");

    // 7. entitlement 抛错属于发送前权威拒收：清 remoteAttempt 保持 pending
    const idEnt = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    peerAgentWriteMock.mockRejectedValueOnce(new Error("entitlement: subscription required"));
    await dispatchAgentTodoNow(idEnt);
    expect(todoState(idEnt)?.state).toBe("pending");
    expect(todoState(idEnt)?.remoteAttempt).toBeUndefined();
  });
});

describe("A 端完整感知验收与汇报闭环", () => {
  it("远程 busy→idle 触发 A 端 perceive 回合，跳过 taskRepoDigest，传递 native tab_id + device_id 并可验收完成", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", "t1", "kimi-code", "running", "control", "gen-99");
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));

    const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    await dispatchAgentTodoNow(id);
    expect(todoState(id)?.state).toBe("running");
    const unpinnedLocal = await seedTodo({ agentId: "kimi-code" });

    await handleQueueInteraction({
      kind: "busy",
      tab_id: inst.paneId,
      agent_id: "kimi-code",
      excerpt: "running",
      options: [],
    });
    const idleInst = { ...inst, state: "idle" as const };
    vi.mocked(listRunningAgents).mockReturnValue([idleInst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === idleInst.paneId ? idleInst : undefined));

    await handleQueueInteraction({
      kind: "idle",
      tab_id: inst.paneId,
      agent_id: "kimi-code",
      excerpt: "all tests passed",
      options: [],
    });

    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(taskRepoDigestMock).not.toHaveBeenCalled();
    expect(bindAgentTargetMock).not.toHaveBeenCalled();
    expect(runAgentMock.mock.calls[0]![0].agentTargetOverride).toMatchObject({
      tabId: inst.paneId,
      agentId: "kimi-code",
      deviceId: "dev-b",
      deviceName: "公司 PC",
      generation: "gen-99",
    });
    expect(runAgentMock.mock.calls[0]![0].queueItemIds).toEqual([id]);
    const prompt = runAgentMock.mock.calls[0]![0].userText;
    expect(prompt).toContain("t1 (device_id=dev-b)");

    await notifyPerceiveVerdict(id, "completed", "远程单测通过", "screen passed");
    expect(todoState(id)?.state).toBe("done");
    expect(todoState(unpinnedLocal)?.state).toBe("pending");
    await settleQueueTurn();
  });

  it("无实例钉的远程待办只从选中设备实例的空闲边沿感知后询问", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    seedPeerDevice({ deviceId: "dev-c", online: true });
    useStore.setState({ commanderConfirmMode: "ask" });
    const selected = remoteInstance("dev-b", "selected");
    const sibling = remoteInstance("dev-b", "sibling");
    const otherDevice = remoteInstance("dev-c", "other");
    const local = { ...selected, paneId: "local", origin: undefined };
    const registry = new Map([selected, sibling, otherDevice, local].map((a) => [a.paneId, a]));
    vi.mocked(listRunningAgents).mockImplementation(() => [...registry.values()]);
    vi.mocked(getRunningAgent).mockImplementation((paneId) => registry.get(paneId));
    const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b" });

    async function idleEdge(agent: RunningAgentInfo): Promise<void> {
      const evt = { tab_id: agent.paneId, agent_id: agent.agentId, excerpt: "活动证据", options: [] };
      registry.set(agent.paneId, { ...agent, state: "running" });
      await handleQueueInteraction({ ...evt, kind: "busy" });
      registry.set(agent.paneId, { ...agent, state: "idle" });
      await handleQueueInteraction({ ...evt, kind: "idle" });
    }

    for (const agent of [sibling, otherDevice, local]) {
      await idleEdge(agent);
      expect(getActiveQueueTurn()).toBeNull();
    }
    await idleEdge(selected);

    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledOnce());
    expect(runAgentMock.mock.calls[0]![0]).toMatchObject({
      queueItemIds: [id],
      agentTargetOverride: { tabId: "remote:dev-b:selected", deviceId: "dev-b" },
    });
    await notifyPerceiveVerdict(id, "unrelated");
    await settleQueueTurn();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    expect(runAgentMock.mock.calls[1]![0]).toMatchObject({ mustReply: true, displayText: "联调" });
  });

  it("fireProgressReport 纳入远程 pane（写自报走 peerAgentWrite，跳过本机 taskRepoDigest）", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", "t1", "kimi-code", "idle", "control", "gen-55");
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));

    const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    await dispatchAgentTodoNow(id);
    await fireProgressReport("manual");

    expect(peerAgentWriteMock).toHaveBeenCalledTimes(2);
    expect(taskRepoDigestMock).not.toHaveBeenCalled();
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("t1 (device_id=dev-b)");
  });

  it("本机切入 Coordination 后旧本机条目不拦住远程进展汇总", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const remote = remoteInstance("dev-b", "remote-pane");
    vi.mocked(getRunningAgent).mockImplementation((paneId) => paneId === remote.paneId ? remote : undefined);
    await seedTodo({ agentId: "kimi-code", paneId: "old-local-pane" });
    await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "coordination_scheduling_authority") {
        return { authority: "coordination", writer_epoch: 4, tombstone: true };
      }
    });
    peerAgentWriteMock.mockResolvedValueOnce({ status: "err", code: "access_denied" });
    await fireProgressReport("manual");

    expect(runAgentMock).toHaveBeenCalledWith(expect.objectContaining({
      userText: expect.stringContaining("remote-pane (device_id=dev-b)"),
    }));

    expect(runAgentMock.mock.calls[0]![0].userText).not.toContain("old-local-pane");
    expect(taskRepoDigestMock).not.toHaveBeenCalled();
    expect(agentCommandMock).not.toHaveBeenCalled();
  });

  it("PR #223 #8: 派发返回 err(ambiguous)、抛 ambiguous 异常或 grant write_failed(ambiguous) 时均转为 failed(sensing_failed) 且保留归属阻断自动重派", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", "t1", "kimi-code", "idle", "control", "gen-amb");
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));

    // 分支 1：peerAgentWrite 返回 { status: "err", code: "ambiguous" }（含初始未钉 paneId）
    const idErr = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b" });
    peerAgentWriteMock.mockResolvedValueOnce({ status: "err", code: "ambiguous" });
    await dispatchAgentTodoNow(idErr);
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(1);
    const errTodo = todoState(idErr)!;
    expect(errTodo.state).toBe("failed");
    expect(errTodo.failCause).toBe("sensing_failed");
    expect(errTodo.failReason).toMatch(/未确认|uncertain/i);
    expect(errTodo.target).toEqual({
      agentId: "kimi-code",
      deviceId: "dev-b",
      paneId: inst.paneId,
    });
    expect(toastWarningMock).toHaveBeenCalledWith(expect.stringMatching(/未确认.*不要盲目重发/));
    expect(peekDispatchBlockReason(idErr)).toBe("not_pending");
    await dispatchAgentTodoNow(idErr);
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(1);

    // 分支 2：peerAgentWrite 抛出 ambiguous 异常
    toastWarningMock.mockClear();
    const idThrow = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    peerAgentWriteMock.mockRejectedValueOnce(new Error("ambiguous"));
    await dispatchAgentTodoNow(idThrow);
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(2);
    const throwTodo = todoState(idThrow)!;
    expect(throwTodo.state).toBe("failed");
    expect(throwTodo.failCause).toBe("sensing_failed");
    expect(throwTodo.failReason).toMatch(/未确认|uncertain/i);
    expect(throwTodo.target).toEqual({
      agentId: "kimi-code",
      deviceId: "dev-b",
      paneId: inst.paneId,
    });
    expect(toastWarningMock).toHaveBeenCalledWith(expect.stringMatching(/未确认.*不要盲目重发/));
    expect(peekDispatchBlockReason(idThrow)).toBe("not_pending");
    await dispatchAgentTodoNow(idThrow);
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(2);

    // 分支 3：need_grant 后 handleTodoPeerGrantResolved 收到 write_failed(ambiguous)
    toastWarningMock.mockClear();
    const idGrant = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b" });
    peerAgentWriteMock.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-amb",
      preview: "x",
    });
    await dispatchAgentTodoNow(idGrant);
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(3);
    await handleTodoPeerGrantResolved({
      grant_id: "g-amb",
      device_id: "dev-b",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-amb",
      resolution: { status: "write_failed", code: "ambiguous" },
    });
    const grantTodo = todoState(idGrant)!;
    expect(grantTodo.state).toBe("failed");
    expect(grantTodo.failCause).toBe("sensing_failed");
    expect(grantTodo.failReason).toMatch(/未确认|uncertain/i);
    expect(grantTodo.target).toEqual({
      agentId: "kimi-code",
      deviceId: "dev-b",
      paneId: inst.paneId,
    });
    expect(toastWarningMock).toHaveBeenCalledWith(expect.stringMatching(/未确认.*不要盲目重发/));
    expect(peekDispatchBlockReason(idGrant)).toBe("not_pending");
    await dispatchAgentTodoNow(idGrant);
    await handleQueueInteraction({
      kind: "idle",
      tab_id: inst.paneId,
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(3);
  });

  it("PR #223 #15: 重启恢复(reconcileTodoList)时远程 running 任务不回退 pending 且不自动重复派发，保留目标归属与明确原因", async () => {
    const { reconcileTodoList } = await import("../handoffDispatch");
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", "t1", "kimi-code", "idle", "control", "gen-r1");
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));

    const remoteRunningId = await seedTodo(
      { agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId },
      { state: "running", attempts: 1, everDispatched: true, dispatchedAt: 12345 },
    );
    const localRunningId = await seedTodo(
      { agentId: "codex", paneId: "local-p1" },
      { state: "running", attempts: 1, everDispatched: true, dispatchedAt: 12345 },
    );

    await reconcileTodoList({ normalizeOnRestart: true });

    const remoteAfter = todoState(remoteRunningId)!;
    expect(remoteAfter.state).toBe("failed");
    expect(remoteAfter.state).not.toBe("pending");
    expect(remoteAfter.failCause).toBe("sensing_failed");
    expect(remoteAfter.failReason).toMatch(/重启.*未知.*阻止自动重派/);
    expect(remoteAfter.target).toEqual({
      agentId: "kimi-code",
      deviceId: "dev-b",
      paneId: inst.paneId,
    });
    expect(remoteAfter.attempts).toBe(1);
    expect(remoteAfter.everDispatched).toBe(true);

    // 本机 running 任务仍按既有语义归一为 pending 且清钉。
    const localAfter = todoState(localRunningId)!;
    expect(localAfter.state).toBe("pending");
    expect(localAfter.target).toEqual({ agentId: "codex" });

    // 重启后设备在线且处于 control idle 边沿，也不得自动重派或手动误派。
    expect(peekDispatchBlockReason(remoteRunningId)).toBe("not_pending");
    await dispatchAgentTodoNow(remoteRunningId);
    await handleQueueInteraction({
      kind: "busy",
      tab_id: inst.paneId,
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    await handleQueueInteraction({
      kind: "idle",
      tab_id: inst.paneId,
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
  });
});

describe("PR #223 Round-3 #2/#3: 持久化确认与跨 await 尝试身份 CAS 保护", () => {
  it("Round-3 #2a: QuotaExceededError 导致 remoteAttempt 未落盘时零调用 peerAgentWrite 并干净回滚", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", "t1", "kimi-code", "idle", "control", "gen-quota");
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));

    const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    flushPersistedState();

    const setItemSpy = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("quota exceeded", "QuotaExceededError");
    });
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      await dispatchAgentTodoNow(id);
      expect(peerAgentWriteMock).not.toHaveBeenCalled();
      expect(todoState(id)?.state).toBe("pending");
      expect(todoState(id)?.remoteAttempt).toBeUndefined();
      expect(toastWarningMock).toHaveBeenCalled();

      // 重启归一后仍保持干净 pending（不卡 sending 也不误判 failed）
      await reconcileTodoList({ normalizeOnRestart: true });
      expect(todoState(id)?.state).toBe("pending");
      expect(todoState(id)?.remoteAttempt).toBeUndefined();
    } finally {
      setItemSpy.mockRestore();
      warnSpy.mockRestore();
      notifyPersistQuotaRecovered();
      flushPersistedState();
    }
  });

  it("Round-3 #2b: peerAgentWrite 发出前 localStorage 已真实包含 sending remoteAttempt，崩溃重启锁定 failed(sensing_failed) 且不重派", async () => {
    localStorage.removeItem("kaya");
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", "t1", "kimi-code", "idle", "control", "gen-crash");
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));

    const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b" });
    flushPersistedState();

    let resolveWrite!: (v: { status: "ok" }) => void;
    peerAgentWriteMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveWrite = resolve;
        }),
    );
    const dispatchPromise = dispatchAgentTodoNow(id);
    await vi.waitFor(() => expect(peerAgentWriteMock).toHaveBeenCalledTimes(1));

    // peerAgentWrite 尚未返回前，localStorage 已真实落盘 sending + attemptId
    const persisted = JSON.parse(localStorage.getItem("kaya")!) as {
      state: { todoList: AgentTodo[] };
    };
    const diskTodo = persisted.state.todoList.find((t) => t.id === id);
    expect(diskTodo?.remoteAttempt?.status).toBe("sending");
    expect(diskTodo?.remoteAttempt?.attemptId).toBeTruthy();

    // 模拟崩溃重启并从 localStorage 恢复 todoList + 执行 boot reconcile
    __resetHandoffDispatchForTests();
    await useStore.persist.rehydrate();
    await reconcileTodoList({ normalizeOnRestart: true });

    expect(todoState(id)?.state).toBe("failed");
    expect(todoState(id)?.failCause).toBe("sensing_failed");
    expect(todoState(id)?.remoteAttempt).toBeUndefined();
    expect(todoState(id)?.target.paneId).toBe(inst.paneId);

    // 即使旧在途 promise 晚到落定为 ok，也不得覆盖已锁定的 failed(sensing_failed)
    resolveWrite({ status: "ok" });
    await dispatchPromise;
    expect(todoState(id)?.state).toBe("failed");
    expect(todoState(id)?.failCause).toBe("sensing_failed");
    expect(todoState(id)?.remoteAttempt).toBeUndefined();

    await dispatchAgentTodoNow(id);
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(1);
  });

  it("Round-3 #3a: setAgentTodoRemoteAttempt authority await 期间修改 Todo 内容/重绑目标/删除条目均零 RPC", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", "t1", "kimi-code", "idle", "control", "gen-snap");
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));

    const runMutationDuringAuthority = async (mutate: (id: string) => void) => {
      invokeMock.mockImplementation(async (cmd: string) =>
        cmd === "coordination_scheduling_authority"
          ? { authority: "coordination", writer_epoch: 1, tombstone: true }
          : undefined,
      );
      const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
      let resolveSecondAuth!: (v: unknown) => void;
      let authCalls = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd !== "coordination_scheduling_authority") return undefined;
        authCalls += 1;
        if (authCalls === 1) {
          return { authority: "coordination", writer_epoch: 1, tombstone: true };
        }
        return new Promise((resolve) => {
          resolveSecondAuth = resolve;
        });
      });

      const p = dispatchAgentTodoNow(id);
      await vi.waitFor(() => expect(resolveSecondAuth).toBeTypeOf("function"));
      mutate(id);
      resolveSecondAuth({ authority: "coordination", writer_epoch: 1, tombstone: true });
      await p;
      return id;
    };

    // 1. 内容被编辑
    const editedId = await runMutationDuringAuthority((id) => {
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) => (t.id === id ? { ...t, brief: "已被用户篡改" } : t)),
      }));
    });
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
    expect(todoState(editedId)?.remoteAttempt).toBeUndefined();

    // 2. 目标被重绑
    const reboundId = await runMutationDuringAuthority((id) => {
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) =>
          t.id === id ? { ...t, target: { agentId: "codex", deviceId: "dev-b", paneId: inst.paneId } } : t,
        ),
      }));
    });
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
    expect(todoState(reboundId)?.remoteAttempt).toBeUndefined();

    // 3. 条目被删除
    const deletedId = await runMutationDuringAuthority((id) => {
      useStore.setState((s) => ({
        todoList: s.todoList.filter((t) => t.id !== id),
      }));
    });
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
    expect(todoState(deletedId)).toBeUndefined();
  });

  it("Round-3 #3b: Attempt #1 的迟到 err(busy)/ambiguous 与 grant resolution 不得覆盖或破坏已登记的 Attempt #2", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", "t1", "kimi-code", "idle", "control", "gen-cas");
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));

    // 分支 1：Attempt #1 的 peerAgentWrite 挂起，期间替换为 Attempt #2；迟到 err(busy) 与 err(ambiguous) 均不得碰 Attempt #2
    for (const lateResult of [
      { status: "err" as const, code: "busy" as const },
      { status: "err" as const, code: "ambiguous" as const },
    ]) {
      const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
      let resolveRpc1!: (v: unknown) => void;
      peerAgentWriteMock.mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveRpc1 = resolve;
          }),
      );
      const p1 = dispatchAgentTodoNow(id);
      await vi.waitFor(() => expect(resolveRpc1).toBeTypeOf("function"));
      const attempt1 = todoState(id)!.remoteAttempt!;
      const attempt2 = {
        ...attempt1,
        attemptId: `${attempt1.attemptId}-newer`,
        status: "pending_grant" as const,
        grantId: "g-newer",
        startedAt: attempt1.startedAt + 100,
      };
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) => (t.id === id ? { ...t, remoteAttempt: attempt2 } : t)),
      }));

      resolveRpc1(lateResult);
      await p1;
      expect(todoState(id)?.state).toBe("pending");
      expect(todoState(id)?.remoteAttempt).toEqual(attempt2);
    }

    // 分支 2：grant resolution(denied / write_failed(ambiguous) / approved_and_executed) 在 authority await 期间被 Attempt #2 取代 → Attempt #2 完好无损
    for (const resolution of [
      { status: "denied" as const },
      { status: "write_failed" as const, code: "ambiguous" as const },
      { status: "approved_and_executed" as const },
    ]) {
      invokeMock.mockImplementation(async (cmd: string) =>
        cmd === "coordination_scheduling_authority"
          ? { authority: "coordination", writer_epoch: 1, tombstone: true }
          : undefined,
      );
      const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
      peerAgentWriteMock.mockResolvedValueOnce({
        status: "need_grant",
        grant_id: "g-stale-1",
        preview: "fix",
      });
      await dispatchAgentTodoNow(id);
      const attempt1 = todoState(id)!.remoteAttempt!;
      const attempt2 = {
        ...attempt1,
        attemptId: `${attempt1.attemptId}-attempt2`,
        grantId: "g-fresh-2",
        startedAt: attempt1.startedAt + 500,
      };

      let resolveResolutionAuth!: (v: unknown) => void;
      invokeMock.mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveResolutionAuth = resolve;
          }),
      );
      const pResolved = handleTodoPeerGrantResolved({
        grant_id: "g-stale-1",
        device_id: "dev-b",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-cas",
        resolution,
      });
      await vi.waitFor(() => expect(resolveResolutionAuth).toBeTypeOf("function"));

      useStore.setState((s) => ({
        todoList: s.todoList.map((t) => (t.id === id ? { ...t, remoteAttempt: attempt2 } : t)),
      }));
      resolveResolutionAuth({ authority: "coordination", writer_epoch: 1, tombstone: true });
      await pResolved;

      expect(todoState(id)?.state).toBe("pending");
      expect(todoState(id)?.remoteAttempt).toEqual(attempt2);
    }
  });
});

describe("PR #223 Round-4 #8/#15: 远程退出/换代不重派与跨机派发强脱敏", () => {
  function setupControlRemote(tabId = "t1", generation = "gen-r4-1") {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", tabId, "kimi-code", "idle", "control", generation);
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));
    return inst;
  }

  it("#8a: 实时远程 agent_exited 将 running 远程任务收敛为 failed(sensing_failed)、保留 target.paneId 且后续 idle 零重派", async () => {
    const inst = setupControlRemote("t1", "gen-1");
    useStore.setState({ commanderConfirmMode: "auto" });
    const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    await dispatchAgentTodoNow(id);
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(1);
    expect(todoState(id)?.state).toBe("running");

    // 经 peerSync 实时事件链触发 agent_exited
    for (const listener of liveAgentListeners) {
      listener({
        kind: "agent_exited",
        tab_id: inst.paneId,
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
    }
    await vi.waitFor(() => expect(todoState(id)?.state).toBe("failed"));
    const after = todoState(id)!;
    expect(after.state).toBe("failed");
    expect(after.failCause).toBe("sensing_failed");
    expect(after.failCause).not.toBe("target_gone");
    expect(after.failReason).toMatch(/退出|切换|exited|rotated/i);
    expect(after.target).toEqual({
      agentId: "kimi-code",
      deviceId: "dev-b",
      paneId: inst.paneId,
    });
    expect(peekDispatchBlockReason(id)).toBe("not_pending");

    // 即使新实例随后在同一 pane 上线并产生 busy -> idle 边沿，也不得自动重派或手动误派
    const rotated = setupControlRemote("t1", "gen-2");
    await handleQueueInteraction({
      kind: "busy",
      tab_id: rotated.paneId,
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    await handleQueueInteraction({
      kind: "idle",
      tab_id: rotated.paneId,
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    await dispatchAgentTodoNow(id);
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(1);
    expect(todoState(id)?.state).toBe("failed");
    expect(todoState(id)?.target.paneId).toBe(inst.paneId);
  });

  it("#8b: 播种期退出/换代经 onPeerRemotePaneExit 将 running 远程任务收敛为 failed(sensing_failed) 且保留 target.paneId", async () => {
    const inst = setupControlRemote("t2", "gen-seed-1");
    const id = await seedTodo(
      { agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId },
      { state: "running", attempts: 1, everDispatched: true, dispatchedAt: 1000 },
    );

    expect(remotePaneExitListeners.size).toBeGreaterThan(0);
    for (const listener of remotePaneExitListeners) {
      listener(inst.paneId);
    }
    await vi.waitFor(() => expect(todoState(id)?.state).toBe("failed"));
    const after = todoState(id)!;
    expect(after.failCause).toBe("sensing_failed");
    expect(after.target.paneId).toBe(inst.paneId);
    expect(peekDispatchBlockReason(id)).toBe("not_pending");
    await dispatchAgentTodoNow(id);
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
  });

  it("#8c: 远程 pending + remoteAttempt(sending) 遭遇目标 pane 退出时立即锁定 failed(sensing_failed) 且保留 target.paneId", async () => {
    const inst = setupControlRemote("t3", "gen-send-1");
    let resolveInFlight!: (v: unknown) => void;
    peerAgentWriteMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveInFlight = resolve;
        }),
    );
    const id = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b" });
    const dispatchPromise = dispatchAgentTodoNow(id);
    await vi.waitFor(() => expect(peerAgentWriteMock).toHaveBeenCalledTimes(1));
    expect(todoState(id)?.remoteAttempt?.status).toBe("sending");

    for (const listener of remotePaneExitListeners) {
      listener(inst.paneId);
    }
    await vi.waitFor(() => expect(todoState(id)?.state).toBe("failed"));
    resolveInFlight({ status: "ok" });
    await dispatchPromise;

    const after = todoState(id)!;
    expect(after.state).toBe("failed");
    expect(after.failCause).toBe("sensing_failed");
    expect(after.remoteAttempt).toBeUndefined();
    expect(after.target.paneId).toBe(inst.paneId);
    expect(peekDispatchBlockReason(id)).toBe("not_pending");
  });

  it("#15-TS: 跨机派发前对 title / brief / context / precondition / reflection 全字段执行 aggressive 脱敏，零明文密钥与 PII 出网", async () => {
    const inst = setupControlRemote("t4", "gen-scrub");
    const anthropicKey = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz1234567890ABCDEFG";
    const githubToken = "ghp_1234567890abcdefghijklmnopqrstuvwxyz";
    const email = "ops-secret@example.com";
    const phone = "13800138000";

    const id = await seedTodo(
      { agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId },
      {
        title: `修复认证 ${anthropicKey}`,
        brief: `使用 token ${githubToken} 检查流水线`,
        context: `联系邮箱 ${email}`,
        precondition: `通知手机 ${phone} 确认窗口`,
        reflection: {
          cause: "env_issue",
          suggestion: `替换失效密钥 ${anthropicKey} 并联系 ${email}`,
          ts: 123,
        },
      },
    );

    await dispatchAgentTodoNow(id);
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(1);
    const sentText = (peerAgentWriteMock.mock.calls[0]![0] as { text: string }).text;
    expect(sentText).not.toContain(anthropicKey);
    expect(sentText).not.toContain(githubToken);
    expect(sentText).not.toContain(email);
    expect(sentText).not.toContain(phone);
    expect(sentText).toContain("[REDACTED:anthropic-key]");
    expect(sentText).toContain("[REDACTED:github-pat-classic]");
    expect(sentText).toContain("[REDACTED:email]");
    expect(sentText).toContain("[REDACTED:phone-cn]");
  });
});

describe("PR #223 #24: 实例退出/换代收敛 pending_grant Todo 与 CAS/并发回退保护", () => {
  function setupControlRemote(tabId = "t1", generation = "gen-24-1") {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const inst = remoteInstance("dev-b", tabId, "kimi-code", "idle", "control", generation);
    vi.mocked(listRunningAgents).mockReturnValue([inst]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === inst.paneId ? inst : undefined));
    return inst;
  }

  it("live agent_exited 与 onPeerRemotePaneExit 均将 pending_grant Todo 收敛为 failed(sensing_failed)、保留归属并阻断迟到 GrantSync::Resolved 与重派", async () => {
    const inst = setupControlRemote("t24-1", "gen-24-1");
    const inst2 = remoteInstance("dev-b", "t24-2", "kimi-code", "idle", "control", "gen-24-2");
    vi.mocked(listRunningAgents).mockReturnValue([inst, inst2]);
    vi.mocked(getRunningAgent).mockImplementation((p) => {
      if (p === inst.paneId) return inst;
      if (p === inst2.paneId) return inst2;
      return undefined;
    });

    // 1. 初始未钉 paneId 的 pending_grant 经 live agent_exited 收敛
    peerAgentWriteMock.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-24-live",
      preview: "live exit",
    });
    const idLive = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b" });
    await dispatchAgentTodoNow(idLive);
    expect(todoState(idLive)?.remoteAttempt).toMatchObject({
      status: "pending_grant",
      grantId: "g-24-live",
      paneId: inst.paneId,
    });

    for (const listener of liveAgentListeners) {
      listener({
        kind: "agent_exited",
        tab_id: inst.paneId,
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
    }
    await vi.waitFor(() => expect(todoState(idLive)?.state).toBe("failed"));
    const afterLive = todoState(idLive)!;
    expect(afterLive.failCause).toBe("sensing_failed");
    expect(afterLive.failReason).toMatch(/退出|切换|exited|rotated/i);
    expect(afterLive.remoteAttempt).toBeUndefined();
    expect(afterLive.target.paneId).toBe(inst.paneId);

    // 2. 已钉 paneId 的 pending_grant 经 onPeerRemotePaneExit（换代/播种退出）收敛
    peerAgentWriteMock.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-24-seed",
      preview: "seed exit",
    });
    const idSeed = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst2.paneId });
    await dispatchAgentTodoNow(idSeed);
    expect(todoState(idSeed)?.remoteAttempt).toMatchObject({
      status: "pending_grant",
      grantId: "g-24-seed",
      paneId: inst2.paneId,
    });

    for (const listener of remotePaneExitListeners) {
      listener(inst2.paneId);
    }
    await vi.waitFor(() => expect(todoState(idSeed)?.state).toBe("failed"));
    const afterSeed = todoState(idSeed)!;
    expect(afterSeed.failCause).toBe("sensing_failed");
    expect(afterSeed.failReason).toMatch(/退出|切换|exited|rotated/i);
    expect(afterSeed.remoteAttempt).toBeUndefined();
    expect(afterSeed.target.paneId).toBe(inst2.paneId);

    // unpinAgentTodoPane 不清除已锁定 failed(sensing_failed) 的 target.paneId
    await useStore.getState().unpinAgentTodoPane(inst.paneId);
    await useStore.getState().unpinAgentTodoPane(inst2.paneId);
    expect(todoState(idLive)?.target.paneId).toBe(inst.paneId);
    expect(todoState(idSeed)?.target.paneId).toBe(inst2.paneId);

    // 迟到的五种 GrantSync::Resolved 均不得覆写 failed(sensing_failed) 或清掉归属
    const resolutions = [
      { status: "approved_and_executed" as const },
      { status: "denied" as const },
      { status: "expired" as const },
      { status: "write_failed" as const, code: "stale_instance" as const },
      { status: "approved" as const },
    ];
    for (const resolution of resolutions) {
      await handleTodoPeerGrantResolved({
        grant_id: "g-24-live",
        device_id: "dev-b",
        pane_id: "t24-1",
        agent_id: "kimi-code",
        generation: "gen-24-1",
        resolution,
      });
      await handleTodoPeerGrantResolved({
        grant_id: "g-24-seed",
        device_id: "dev-b",
        pane_id: "t24-2",
        agent_id: "kimi-code",
        generation: "gen-24-2",
        resolution,
      });
    }

    for (const [id, paneId] of [
      [idLive, inst.paneId],
      [idSeed, inst2.paneId],
    ] as const) {
      expect(todoState(id)?.state).toBe("failed");
      expect(todoState(id)?.failCause).toBe("sensing_failed");
      expect(todoState(id)?.remoteAttempt).toBeUndefined();
      expect(todoState(id)?.target.paneId).toBe(paneId);
      expect(peekDispatchBlockReason(id)).toBe("not_pending");
      await dispatchAgentTodoNow(id);
    }
    expect(peerAgentWriteMock).toHaveBeenCalledTimes(2);
  });

  it("CAS 保护：退出 await 期间被新 attempt 取代时不覆盖新 attempt；并发 approved_and_executed 翻为 running 时兜底收敛死 pane 上的 running 为 failed(sensing_failed)", async () => {
    const inst = setupControlRemote("t24-cas", "gen-cas-1");

    // 分支 A：退出 await failAgentTodoRemoteAttempt 期间被更新的 attempt2 替换 → 不得破坏 attempt2
    peerAgentWriteMock.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-cas-old",
      preview: "old",
    });
    const idReplaced = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    await dispatchAgentTodoNow(idReplaced);
    const attemptOld = todoState(idReplaced)!.remoteAttempt!;
    const attemptNew = {
      ...attemptOld,
      attemptId: `${attemptOld.attemptId}-fresh`,
      grantId: "g-cas-new",
      startedAt: attemptOld.startedAt + 100,
    };

    let resolveExitAuth!: (v: unknown) => void;
    invokeMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveExitAuth = resolve;
        }),
    );
    const exitDone = handleQueueInteraction({
      kind: "agent_exited",
      tab_id: inst.paneId,
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    await vi.waitFor(() => expect(resolveExitAuth).toBeTypeOf("function"));

    // 模拟在退出 await 期间该条目已被新 attempt 取代
    useStore.setState((s) => ({
      todoList: s.todoList.map((t) =>
        t.id === idReplaced ? { ...t, remoteAttempt: attemptNew } : t,
      ),
    }));
    resolveExitAuth({ authority: "legacy", writer_epoch: 0, tombstone: false });
    await exitDone;

    expect(todoState(idReplaced)?.state).toBe("pending");
    expect(todoState(idReplaced)?.remoteAttempt).toEqual(attemptNew);

    // 清理 idReplaced，准备分支 B
    useStore.setState({ todoList: [] });

    // 分支 B：退出 await failAgentTodoRemoteAttempt 期间并发 approved_and_executed 把 pending_grant 翻为 running
    // → failAgentTodoRemoteAttempt CAS 返回 false，兜底复查 latest.state === "running" && target.paneId === paneId 收敛为 failed(sensing_failed)
    peerAgentWriteMock.mockResolvedValueOnce({
      status: "need_grant",
      grant_id: "g-cas-race",
      preview: "race",
    });
    const idRace = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: inst.paneId });
    await dispatchAgentTodoNow(idRace);
    expect(todoState(idRace)?.remoteAttempt?.status).toBe("pending_grant");

    let resolveRaceExitAuth!: (v: unknown) => void;
    invokeMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveRaceExitAuth = resolve;
        }),
    );
    const raceExitPromise = handleQueueInteraction({
      kind: "agent_exited",
      tab_id: inst.paneId,
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    await vi.waitFor(() => expect(resolveRaceExitAuth).toBeTypeOf("function"));

    // 并发到达 approved_and_executed，此时后续 authority 调用立即放行，使条目在退出 CAS 返回前先变成 running
    await handleTodoPeerGrantResolved({
      grant_id: "g-cas-race",
      device_id: "dev-b",
      pane_id: "t24-cas",
      agent_id: "kimi-code",
      generation: "gen-cas-1",
      resolution: { status: "approved_and_executed" },
    });
    expect(todoState(idRace)?.state).toBe("running");

    // 放行退出路径的 failAgentTodoRemoteAttempt（CAS 必返回 false），触发 running 兜底收敛
    resolveRaceExitAuth({ authority: "legacy", writer_epoch: 0, tombstone: false });
    await raceExitPromise;

    const afterRace = todoState(idRace)!;
    expect(afterRace.state).toBe("failed");
    expect(afterRace.failCause).toBe("sensing_failed");
    expect(afterRace.failReason).toMatch(/退出|切换|exited|rotated/i);
    expect(afterRace.remoteAttempt).toBeUndefined();
    expect(afterRace.target.paneId).toBe(inst.paneId);
  });

  it("fireRemoteDispatch need_grant 返回时目标实例已退出或换代（设备仍在线）立即收敛为 failed(sensing_failed) 且不推送悬挂 pending 授权卡", async () => {
    // 1. 实例退出（getRunningAgent 返回 undefined）
    handleControlGrantRequestMock.mockClear();
    useStore.setState({ messages: [] });
    const instGone = setupControlRemote("t24-gone", "gen-gone-1");
    peerAgentWriteMock.mockImplementationOnce(async () => {
      vi.mocked(getRunningAgent).mockReturnValue(undefined);
      vi.mocked(listRunningAgents).mockReturnValue([]);
      return { status: "need_grant", grant_id: "g-gone-after-write", preview: "gone" };
    });
    const idGone = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: instGone.paneId });
    await dispatchAgentTodoNow(idGone);
    expect(todoState(idGone)?.state).toBe("failed");
    expect(todoState(idGone)?.failCause).toBe("sensing_failed");
    expect(todoState(idGone)?.remoteAttempt).toBeUndefined();
    expect(todoState(idGone)?.target.paneId).toBe(instGone.paneId);
    expect(handleControlGrantRequestMock).not.toHaveBeenCalled();
    expect(useStore.getState().messages.filter((m) => m.grantRequest)).toHaveLength(0);

    // 2. 实例换代（同 paneId 变为 gen-rot-2）
    const instRot = setupControlRemote("t24-rot", "gen-rot-1");
    const instRotNew = remoteInstance("dev-b", "t24-rot", "kimi-code", "idle", "control", "gen-rot-2");
    peerAgentWriteMock.mockImplementationOnce(async () => {
      vi.mocked(getRunningAgent).mockImplementation((p) => (p === instRotNew.paneId ? instRotNew : undefined));
      vi.mocked(listRunningAgents).mockReturnValue([instRotNew]);
      return { status: "need_grant", grant_id: "g-rot-after-write", preview: "rot" };
    });
    const idRot = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: instRot.paneId });
    await dispatchAgentTodoNow(idRot);
    expect(todoState(idRot)?.state).toBe("failed");
    expect(todoState(idRot)?.failCause).toBe("sensing_failed");
    expect(todoState(idRot)?.remoteAttempt).toBeUndefined();
    expect(todoState(idRot)?.target.paneId).toBe(instRot.paneId);
    expect(handleControlGrantRequestMock).not.toHaveBeenCalled();
    expect(useStore.getState().messages.filter((m) => m.grantRequest)).toHaveLength(0);
  });

  it("L7c R1 [B1]: Coding 开启且隔离状态在异步写权威校验期间由 null 转为 true 时，远端零自报写入且正文无远端内容", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const remote = setupControlRemote("t-iso-race", "gen-iso-1");
    const localId = await seedTodo({ agentId: "claude-code", paneId: "pane-local-iso" }, { title: "本机汇报项" });
    const remoteId = await seedTodo({ agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId }, { title: "REMOTESECRET" });
    await useStore.getState().markAgentTodoRunning(localId, "pane-local-iso");
    await useStore.getState().markAgentTodoRunning(remoteId, remote.paneId);
    useStore.setState({ codingMode: true, codexRuntimeStatus: null });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "coordination_scheduling_authority") {
        useStore.setState({
          codexRuntimeStatus: {
            available: true,
            reason_code: "ok",
            platform_supported: true,
            sidecar_verified: true,
            gateway_running: true,
            active_domains: 1,
            max_domains: 4,
            pinned_version: "0.178.0",
            native_capabilities_enabled: true,
          },
        });
        return { authority: "legacy", writer_epoch: 0, tombstone: false };
      }
      return undefined;
    });
    peerAgentWriteMock.mockClear();
    runAgentMock.mockClear();
    await fireProgressReport("manual");
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    const prompt = runAgentMock.mock.calls[0]![0].userText as string;
    expect(prompt).toContain("本机汇报项");
    expect(prompt).not.toContain("REMOTESECRET");
    expect(prompt).not.toContain("dev-b");
    expect(prompt).not.toContain("t-iso-race");
    // 状态持续未加载（null）时同样禁止远端自报写入与远端正文进入 host 汇报。
    while (getActiveQueueTurn()) await settleQueueTurn();
    await new Promise((r) => setTimeout(r, 20));
    while (getActiveQueueTurn()) await settleQueueTurn();
    useStore.setState({ codingMode: true, codexRuntimeStatus: null });
    invokeMock.mockImplementation(async (cmd) =>
      cmd === "coordination_scheduling_authority"
        ? { authority: "legacy", writer_epoch: 0, tombstone: false }
        : undefined,
    );
    peerAgentWriteMock.mockClear();
    runAgentMock.mockClear();
    await fireProgressReport("manual");
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    expect(runAgentMock.mock.calls[0]![0].userText as string).not.toContain("REMOTESECRET");
  });

  it("L7c R1 [B2]: 原生隔离下本机观察窗格上的远端待办在自动模式无结论时不得标记已观察或自动派发", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const remote = setupControlRemote("t-auto-iso", "gen-auto-1");
    const localWatch: RunningAgentInfo = {
      paneId: "local-watch-pane",
      agentId: "claude-code",
      displayName: "Claude Code",
      instanceId: "claude-1",
      instanceNumber: 1,
      state: "idle",
      excerpt: "",
      excerptSticky: false,
      options: [],
      seq: 1,
    };
    vi.mocked(listRunningAgents).mockReturnValue([remote, localWatch]);
    vi.mocked(getRunningAgent).mockImplementation((p) =>
      p === remote.paneId ? remote : p === localWatch.paneId ? localWatch : undefined,
    );
    const id = await seedTodo(
      { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
      { title: "远端自动项", watchPaneId: localWatch.paneId },
    );
    useStore.setState({
      commanderConfirmMode: "auto",
      codexRuntimeStatus: {
        available: true,
        reason_code: "ok",
        platform_supported: true,
        sidecar_verified: true,
        gateway_running: true,
        active_domains: 1,
        max_domains: 4,
        pinned_version: "0.178.0",
        native_capabilities_enabled: false,
      },
    });
    recordActivity(localWatch.paneId, "busy", "check status");
    peerAgentWriteMock.mockClear();
    runAgentMock.mockClear();
    // 先在状态为 false 时发起感知回合，在结算前切为 null（未确认），结算后再切为 true，断言无结论零派发。
    await handleQueueInteraction({ tab_id: localWatch.paneId, agent_id: "claude-code", kind: "busy", excerpt: "working", options: [] });
    await handleQueueInteraction({ tab_id: localWatch.paneId, agent_id: "claude-code", kind: "idle", excerpt: "done", options: [] });
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    useStore.setState({ codexRuntimeStatus: null });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "coordination_scheduling_authority") {
        useStore.setState({
          codexRuntimeStatus: {
            available: true,
            reason_code: "ok",
            platform_supported: true,
            sidecar_verified: true,
            gateway_running: true,
            active_domains: 1,
            max_domains: 4,
            pinned_version: "0.178.0",
            native_capabilities_enabled: true,
          },
        });
        return { authority: "legacy", writer_epoch: 0, tombstone: false };
      }
      return undefined;
    });
    await settleQueueTurn();
    sweepTimingAsks();
    await new Promise((r) => setTimeout(r, 20));
    expect(todoState(id)?.state).toBe("pending");
    expect(peerAgentWriteMock).not.toHaveBeenCalled();
  });

  it("L7c R1 [B4]: 远端 pending 条目连续感知失败达到 SENSING_STUCK_MAX 后停止无限重试并保持 pending", async () => {
    vi.useFakeTimers();
    let now = 5_000_000;
    const { __setQueueClockForTests } = await import("../handoffDispatch");
    __setQueueClockForTests(() => now);
    try {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      const remote = setupControlRemote("t-pend-bound", "gen-pend-1");
      const id = await seedTodo(
        { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
        { title: "远端 pending 项" },
      );
      recordActivity(remote.paneId, "busy", "has activity");
      useStore.setState({
        codexRuntimeStatus: {
          available: true,
          reason_code: "ok",
          platform_supported: true,
          sidecar_verified: true,
          gateway_running: true,
          active_domains: 1,
          max_domains: 4,
          pinned_version: "0.178.0",
          native_capabilities_enabled: false,
        },
        commanderConfirmMode: "auto",
      });
      runAgentMock.mockResolvedValue("failed");
      peerAgentWriteMock.mockClear();
      runAgentMock.mockClear();
      for (let i = 0; i < SENSING_STUCK_MAX + 2; i++) {
        sweepTimingAsks();
        await vi.advanceTimersByTimeAsync(0);
        now += PERCEIVE_MIN_INTERVAL_MS + 100;
      }
      expect(runAgentMock).toHaveBeenCalledTimes(SENSING_STUCK_MAX);
      expect(todoState(id)?.state).toBe("pending");
      expect(peerAgentWriteMock).not.toHaveBeenCalled();
    } finally {
      __setQueueClockForTests(null);
      vi.useRealTimers();
    }
  });

  it("L7c R1 [B4]: 本机与远端 pending 共用远端观察窗格且开启原生隔离时，远端条目不被拉回感知批次", async () => {
    vi.useFakeTimers();
    let now = 8_000_000;
    const { __setQueueClockForTests } = await import("../handoffDispatch");
    __setQueueClockForTests(() => now);
    try {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      const remote = setupControlRemote("t-shared-obs", "gen-shared-1");
      const localId = await seedTodo(
        { agentId: "claude-code" },
        { title: "本机共用观察项", watchPaneId: remote.paneId },
      );
      const remoteId = await seedTodo(
        { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
        { title: "远端共用观察项", watchPaneId: remote.paneId },
      );
      recordActivity(remote.paneId, "busy", "shared activity");
      invokeMock.mockImplementation(async (cmd) =>
        cmd === "coordination_scheduling_authority"
          ? { authority: "coordination", writer_epoch: 2, tombstone: true }
          : undefined,
      );
      useStore.setState({
        commanderConfirmMode: "auto",
        codexRuntimeStatus: {
          available: true,
          reason_code: "ok",
          platform_supported: true,
          sidecar_verified: true,
          gateway_running: true,
          active_domains: 1,
          max_domains: 4,
          pinned_version: "0.178.0",
          native_capabilities_enabled: true,
        },
      });
      runAgentMock.mockResolvedValue("failed");
      peerAgentWriteMock.mockClear();
      runAgentMock.mockClear();
      for (let i = 0; i < SENSING_STUCK_MAX + 2; i++) {
        sweepTimingAsks();
        await vi.advanceTimersByTimeAsync(0);
        now += PERCEIVE_MIN_INTERVAL_MS + 100;
      }
      const remoteCalls = runAgentMock.mock.calls.filter((c) =>
        (c[0].queueItemIds as string[] | undefined)?.includes(remoteId),
      );
      expect(remoteCalls).toHaveLength(0);
      expect(todoState(localId)?.state).toBe("pending");
      expect(todoState(remoteId)?.state).toBe("pending");
      expect(peerAgentWriteMock).not.toHaveBeenCalled();
    } finally {
      __setQueueClockForTests(null);
      vi.useRealTimers();
    }
  });

  it("L7c [B1]: 自动模式下隔离生效或状态未确认时，即使观察窗格台账为空，远端待办仍保持 pending 且零派发", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const remote = setupControlRemote("t-empty-ledger", "gen-empty-1");
    const id = await seedTodo(
      { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
      { title: "空台账远端项" },
    );
    peerAgentWriteMock.mockClear();
    for (const status of [
      null,
      {
        available: true,
        reason_code: "ok",
        platform_supported: true,
        sidecar_verified: true,
        gateway_running: true,
        active_domains: 1,
        max_domains: 4,
        pinned_version: "0.178.0",
        native_capabilities_enabled: true,
      },
    ]) {
      useStore.setState({ commanderConfirmMode: "auto", codexRuntimeStatus: status });
      sweepTimingAsks();
      await new Promise((r) => setTimeout(r, 10));
      expect(todoState(id)?.state).toBe("pending");
      expect(peerAgentWriteMock).not.toHaveBeenCalled();
    }
  });

  it.each(["null", "false"] as const)(
    "L7c [B2]: 混合感知批次在写权威 await 期间从 %s 变为 true 时同步过滤提示词与 queueItemIds",
    async (initialMode) => {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      const remote = setupControlRemote("t-mix-race", "gen-mix-1");
      const localPane: RunningAgentInfo = {
        paneId: "local-mix-pane",
        agentId: "claude-code",
        displayName: "Claude Code",
        instanceId: "claude-mix",
        instanceNumber: 1,
        state: "idle",
        excerpt: "",
        excerptSticky: false,
        options: [],
        seq: 1,
      };
      vi.mocked(listRunningAgents).mockReturnValue([remote, localPane]);
      vi.mocked(getRunningAgent).mockImplementation((p) =>
        p === remote.paneId ? remote : p === localPane.paneId ? localPane : undefined,
      );
      const localId = await seedTodo(
        { agentId: "claude-code", paneId: localPane.paneId },
        { title: "本机混合项", brief: "local-brief" },
      );
      const remoteId = await seedTodo(
        { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
        { title: "REMOTESECRET_TITLE", brief: "REMOTESECRET_BRIEF", watchPaneId: localPane.paneId },
      );
      await useStore.getState().markAgentTodoRunning(localId, localPane.paneId);
      recordActivity(localPane.paneId, "busy", "local working");
      const legacyStatus = {
        available: true,
        reason_code: "ok",
        platform_supported: true,
        sidecar_verified: true,
        gateway_running: true,
        active_domains: 1,
        max_domains: 4,
        pinned_version: "0.178.0",
        native_capabilities_enabled: false,
      };
      const nativeStatus = { ...legacyStatus, native_capabilities_enabled: true };
      useStore.setState({ codexRuntimeStatus: initialMode === "null" ? null : legacyStatus });
      let authCalls = 0;
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "coordination_scheduling_authority") {
          authCalls += 1;
          if (authCalls >= 2) useStore.setState({ codexRuntimeStatus: nativeStatus });
          return { authority: "legacy", writer_epoch: 0, tombstone: false };
        }
        return undefined;
      });
      runAgentMock.mockClear();
      const { firePerceiveTurn } = await import("../handoffDispatch");
      firePerceiveTurn(localPane.paneId);
      await vi.waitFor(() => {
        expect(runAgentMock).toHaveBeenCalledTimes(1);
      }).catch(() => {});
      if (initialMode === "false") {
        expect(runAgentMock).toHaveBeenCalledTimes(1);
        const call = runAgentMock.mock.calls[0]![0];
        expect(call.queueItemIds).toEqual([localId]);
        expect(call.userText).toContain("本机混合项");
        expect(call.userText).not.toContain("REMOTESECRET_TITLE");
        expect(call.userText).not.toContain("REMOTESECRET_BRIEF");
        expect(call.userText).not.toContain(remoteId);
      } else {
        // null 在 tryFirePerceiveTurn 入口即 fail-closed 过滤远端 pending，仅感知本机条目。
        expect(runAgentMock).toHaveBeenCalledTimes(1);
        expect(runAgentMock.mock.calls[0]![0].queueItemIds).toEqual([localId]);
        expect(runAgentMock.mock.calls[0]![0].userText).not.toContain("REMOTESECRET_TITLE");
      }
      while (getActiveQueueTurn()) await settleQueueTurn();
    },
  );

  it("L7c [B3]: pending 感知失败累计达 SENSING_STUCK_MAX 后，直接派发或授权后进入 running 均重置计数", async () => {
    vi.useFakeTimers();
    let now = 9_000_000;
    const { __setQueueClockForTests, firePerceiveTurn } = await import("../handoffDispatch");
    __setQueueClockForTests(() => now);
    try {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      const remote1 = setupControlRemote("t-reset-1", "gen-reset-1");
      const remote2 = remoteInstance("dev-b", "t-reset-2", "kimi-code", "idle", "control", "gen-reset-2");
      vi.mocked(listRunningAgents).mockReturnValue([remote1, remote2]);
      vi.mocked(getRunningAgent).mockImplementation((p) =>
        p === remote1.paneId ? remote1 : p === remote2.paneId ? remote2 : undefined,
      );
      const idDirect = await seedTodo(
        { agentId: "kimi-code", deviceId: "dev-b", paneId: remote1.paneId },
        { title: "直接派发复位项" },
      );
      const idGrant = await seedTodo(
        { agentId: "kimi-code", deviceId: "dev-b", paneId: remote2.paneId },
        { title: "授权派发复位项" },
      );
      recordActivity(remote1.paneId, "busy", "act1");
      recordActivity(remote2.paneId, "busy", "act2");
      useStore.setState({
        commanderConfirmMode: "auto",
        codexRuntimeStatus: {
          available: true,
          reason_code: "ok",
          platform_supported: true,
          sidecar_verified: true,
          gateway_running: true,
          active_domains: 1,
          max_domains: 4,
          pinned_version: "0.178.0",
          native_capabilities_enabled: false,
        },
      });
      runAgentMock.mockResolvedValue("failed");
      for (let i = 0; i < SENSING_STUCK_MAX; i++) {
        sweepTimingAsks();
        await vi.advanceTimersByTimeAsync(0);
        now += PERCEIVE_MIN_INTERVAL_MS + 100;
      }
      // 直接派发成功 → running，首次执行后感知失败必须保持 running。
      peerAgentWriteMock.mockResolvedValueOnce({ status: "ok" });
      await dispatchAgentTodoNow(idDirect);
      expect(todoState(idDirect)?.state).toBe("running");
      firePerceiveTurn(remote1.paneId);
      await vi.advanceTimersByTimeAsync(0);
      expect(todoState(idDirect)?.state).toBe("running");

      // 授权后执行成功 → running，首次执行后感知失败同样必须保持 running。
      peerAgentWriteMock.mockResolvedValueOnce({
        status: "need_grant",
        grant_id: "g-reset-2",
        generation: "gen-reset-2",
      });
      await dispatchAgentTodoNow(idGrant);
      await handleTodoPeerGrantResolved({
        grant_id: "g-reset-2",
        device_id: "dev-b",
        pane_id: "t-reset-2",
        agent_id: "kimi-code",
        generation: "gen-reset-2",
        resolution: { status: "approved_and_executed" },
      } as never);
      expect(todoState(idGrant)?.state).toBe("running");
      now += PERCEIVE_MIN_INTERVAL_MS + 100;
      firePerceiveTurn(remote2.paneId);
      await vi.advanceTimersByTimeAsync(0);
      expect(todoState(idGrant)?.state).toBe("running");
    } finally {
      __setQueueClockForTests(null);
      vi.useRealTimers();
    }
  });

  it("L7c [B4]: 隔离期间本机任务观察远端窗格不会抢占感知或饿死后续本机任务", async () => {
    vi.useFakeTimers();
    let now = 10_000_000;
    const { __setQueueClockForTests } = await import("../handoffDispatch");
    __setQueueClockForTests(() => now);
    try {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      const remote = setupControlRemote("t-starve-rem", "gen-starve-1");
      const localPane: RunningAgentInfo = {
        paneId: "local-eligible-pane",
        agentId: "claude-code",
        displayName: "Claude Code",
        instanceId: "claude-elig",
        instanceNumber: 2,
        state: "idle",
        excerpt: "",
        excerptSticky: false,
        options: [],
        seq: 1,
      };
      vi.mocked(listRunningAgents).mockReturnValue([remote, localPane]);
      vi.mocked(getRunningAgent).mockImplementation((p) =>
        p === remote.paneId ? remote : p === localPane.paneId ? localPane : undefined,
      );
      const starved = await seedTodo(
        { agentId: "claude-code", paneId: localPane.paneId },
        { title: "本机观察远端项", watchPaneId: remote.paneId },
      );
      const eligible = await seedTodo(
        { agentId: "claude-code", paneId: localPane.paneId },
        { title: "合格本机项" },
      );
      recordActivity(remote.paneId, "busy", "remote busy");
      useStore.setState({
        commanderConfirmMode: "auto",
        codexRuntimeStatus: {
          available: true,
          reason_code: "ok",
          platform_supported: true,
          sidecar_verified: true,
          gateway_running: true,
          active_domains: 1,
          max_domains: 4,
          pinned_version: "0.178.0",
          native_capabilities_enabled: true,
        },
      });
      agentCommandMock.mockResolvedValue(undefined);
      runAgentMock.mockClear();
      for (let i = 0; i < SENSING_STUCK_MAX + 2; i++) {
        sweepTimingAsks();
        await vi.advanceTimersByTimeAsync(0);
        now += PERCEIVE_MIN_INTERVAL_MS + 100;
      }
      expect(runAgentMock.mock.calls.filter((c) => c[0].queueItemIds?.includes(starved))).toHaveLength(0);
      expect(runAgentMock).toHaveBeenCalledTimes(1);
      expect(runAgentMock.mock.calls[0]![0].displayText).toBe("合格本机项");
      expect(todoState(starved)?.state).toBe("pending");
      expect(todoState(eligible)?.state).toBe("running");
    } finally {
      __setQueueClockForTests(null);
      vi.useRealTimers();
    }
  });

  it.each(["true", "null"] as const)(
    "L7c [B1] 延迟自动派发：感知占用期间登记的空台账远端待办，在结算隔离态为 %s 时保持 pending 且零写入",
    async (settleMode) => {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      const remote = setupControlRemote(`t-def-${settleMode}`, `gen-def-${settleMode}`);
      const localPane: RunningAgentInfo = {
        paneId: `local-def-${settleMode}`,
        agentId: "claude-code",
        displayName: "Claude Code",
        instanceId: "claude-def",
        instanceNumber: 3,
        state: "idle",
        excerpt: "",
        excerptSticky: false,
        options: [],
        seq: 1,
      };
      vi.mocked(listRunningAgents).mockReturnValue([remote, localPane]);
      vi.mocked(getRunningAgent).mockImplementation((p) =>
        p === remote.paneId ? remote : p === localPane.paneId ? localPane : undefined,
      );
      const localId = await seedTodo(
        { agentId: "claude-code", paneId: localPane.paneId },
        { title: "占位本机项" },
      );
      await useStore.getState().markAgentTodoRunning(localId, localPane.paneId);
      const remoteId = await seedTodo(
        { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
        { title: "延迟自动远端项" },
      );
      useStore.setState({ commanderConfirmMode: "auto" });
      const { firePerceiveTurn } = await import("../handoffDispatch");
      // 1. 本机感知回合占用 activeTurn
      firePerceiveTurn(localPane.paneId);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      // 2. 在隔离仍为 false 时，空台账远端任务经自动模式进入 deferredDispatches
      sweepTimingAsks();
      await new Promise((r) => setTimeout(r, 20));
      // 3. 结算前切到隔离态 true 或未确认 null，随后结算 drain
      useStore.setState({
        codexRuntimeStatus:
          settleMode === "null"
            ? null
            : {
                available: true,
                reason_code: "ok",
                platform_supported: true,
                sidecar_verified: true,
                gateway_running: true,
                active_domains: 1,
                max_domains: 4,
                pinned_version: "0.178.0",
                native_capabilities_enabled: true,
              },
      });
      peerAgentWriteMock.mockClear();
      await settleQueueTurn();
      await new Promise((r) => setTimeout(r, 20));
      expect(peerAgentWriteMock).not.toHaveBeenCalled();
      expect(todoState(remoteId)?.state).toBe("pending");
    },
  );

  it("L7c [NEW-1]: 原生隔离开启时远端 running 任务零外发并在 SENSING_STUCK_MAX 轮有界收敛释放窗格", async () => {
    vi.useFakeTimers();
    let now = 11_000_000;
    const { __setQueueClockForTests, firePerceiveTurn } = await import("../handoffDispatch");
    __setQueueClockForTests(() => now);
    try {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      const remote = setupControlRemote("t-run-iso", "gen-run-iso");
      const id1 = await seedTodo(
        { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
        { title: "隔离中远端执行项" },
      );
      const id2 = await seedTodo(
        { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
        { title: "同窗格后续项" },
      );
      await useStore.getState().markAgentTodoRunning(id1, remote.paneId);
      useStore.setState({
        codexRuntimeStatus: {
          available: true,
          reason_code: "ok",
          platform_supported: true,
          sidecar_verified: true,
          gateway_running: true,
          active_domains: 1,
          max_domains: 4,
          pinned_version: "0.178.0",
          native_capabilities_enabled: true,
        },
      });
      runAgentMock.mockClear();
      expect(peekDispatchBlockReason(id2)).toBe("in_flight");

      firePerceiveTurn(remote.paneId);
      await vi.advanceTimersByTimeAsync(0);
      for (let round = 1; round < SENSING_STUCK_MAX; round++) {
        now += DISPATCHED_RECONCILE_MS + 100;
        await vi.advanceTimersByTimeAsync(DISPATCHED_RECONCILE_MS + 100);
      }
      expect(runAgentMock).not.toHaveBeenCalled();
      expect(todoState(id1)?.state).toBe("failed");
      expect(todoState(id1)?.failCause).toBe("sensing_failed");
      expect(peekDispatchBlockReason(id2)).not.toBe("in_flight");

      // 再推进 60 分钟：零重挂、零远端请求。
      now += 60 * 60_000;
      await vi.advanceTimersByTimeAsync(60 * 60_000);
      expect(runAgentMock).not.toHaveBeenCalled();
    } finally {
      __setQueueClockForTests(null);
      vi.useRealTimers();
    }
  });

  it.each(["true", "null"] as const)(
    "L7c R2 [B1]: 远端反思自动重试保留自动派发身份，结算前状态切为 %s 时零远端写入并保持 pending",
    async (settleMode) => {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      const remote = setupControlRemote(`t-refl-${settleMode}`, `gen-refl-${settleMode}`);
      const id = await seedTodo(
        { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
        { title: "反思重试远端项" },
      );
      await useStore.getState().markAgentTodoRunning(id, remote.paneId);
      useStore.setState({ commanderConfirmMode: "auto" });
      const { firePerceiveTurn, notifyReflection } = await import("../handoffDispatch");
      firePerceiveTurn(remote.paneId);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "failed", "test failed");
      await settleQueueTurn();
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("reflect"));
      await notifyReflection(id, "env_issue");
      expect(todoState(id)?.state).toBe("pending");
      useStore.setState({
        codexRuntimeStatus:
          settleMode === "null"
            ? null
            : {
                available: true,
                reason_code: "ok",
                platform_supported: true,
                sidecar_verified: true,
                gateway_running: true,
                active_domains: 1,
                max_domains: 4,
                pinned_version: "0.178.0",
                native_capabilities_enabled: true,
              },
      });
      peerAgentWriteMock.mockClear();
      await settleQueueTurn();
      await new Promise((r) => setTimeout(r, 20));
      expect(peerAgentWriteMock).not.toHaveBeenCalled();
      expect(todoState(id)?.state).toBe("pending");
    },
  );

  it.each(["true", "null"] as const)(
    "L7c R2 [B3]: 延迟自动派发统一检查远端 watchPaneId，延迟期间状态切为 %s 时本机任务保持 pending 不派发",
    async (settleMode) => {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      const remote = setupControlRemote(`t-wdef-${settleMode}`, `gen-wdef-${settleMode}`);
      const localPane: RunningAgentInfo = {
        paneId: `local-wdef-${settleMode}`,
        agentId: "claude-code",
        displayName: "Claude Code",
        instanceId: "claude-wdef",
        instanceNumber: 4,
        state: "idle",
        excerpt: "",
        excerptSticky: false,
        options: [],
        seq: 1,
      };
      vi.mocked(listRunningAgents).mockReturnValue([remote, localPane]);
      vi.mocked(getRunningAgent).mockImplementation((p) =>
        p === remote.paneId ? remote : p === localPane.paneId ? localPane : undefined,
      );
      const blockerId = await seedTodo(
        { agentId: "claude-code", paneId: localPane.paneId },
        { title: "占位项" },
      );
      await useStore.getState().markAgentTodoRunning(blockerId, localPane.paneId);
      const localWatchedId = await seedTodo(
        { agentId: "claude-code", paneId: localPane.paneId },
        { title: "远端观察本机执行项", watchPaneId: remote.paneId },
      );
      useStore.setState({ commanderConfirmMode: "auto" });
      const { firePerceiveTurn } = await import("../handoffDispatch");
      firePerceiveTurn(localPane.paneId);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      sweepTimingAsks();
      await new Promise((r) => setTimeout(r, 20));
      useStore.setState({
        codexRuntimeStatus:
          settleMode === "null"
            ? null
            : {
                available: true,
                reason_code: "ok",
                platform_supported: true,
                sidecar_verified: true,
                gateway_running: true,
                active_domains: 1,
                max_domains: 4,
                pinned_version: "0.178.0",
                native_capabilities_enabled: true,
              },
      });
      runAgentMock.mockClear();
      await settleQueueTurn();
      await new Promise((r) => setTimeout(r, 20));
      expect(todoState(localWatchedId)?.state).toBe("pending");
      expect(runAgentMock.mock.calls.filter((c) => c[0].displayText === "远端观察本机执行项")).toHaveLength(0);
    },
  );

  it("L7c R2 [B4]: 隔离感知被过滤为空释放占位时自动唤醒已登记的延迟本机派发（无需后续聊天）", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const remote = setupControlRemote("t-b4-rem", "gen-b4-rem");
    const localPane: RunningAgentInfo = {
      paneId: "local-b4-pane",
      agentId: "claude-code",
      displayName: "Claude Code",
      instanceId: "claude-b4",
      instanceNumber: 5,
      state: "idle",
      excerpt: "",
      excerptSticky: false,
      options: [],
      seq: 1,
    };
    vi.mocked(listRunningAgents).mockReturnValue([remote, localPane]);
    vi.mocked(getRunningAgent).mockImplementation((p) =>
      p === remote.paneId ? remote : p === localPane.paneId ? localPane : undefined,
    );
    const remId = await seedTodo(
      { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
      { title: "隔离远端 running 项" },
    );
    await useStore.getState().markAgentTodoRunning(remId, remote.paneId);
    const localId = await seedTodo(
      { agentId: "claude-code", paneId: localPane.paneId },
      { title: "等待唤醒的本机项" },
    );
    useStore.setState({
      codexRuntimeStatus: {
        available: true,
        reason_code: "ok",
        platform_supported: true,
        sidecar_verified: true,
        gateway_running: true,
        active_domains: 1,
        max_domains: 4,
        pinned_version: "0.178.0",
        native_capabilities_enabled: true,
      },
    });
    let releaseAuth!: () => void;
    let firstAuth = true;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "coordination_scheduling_authority") {
        if (firstAuth) {
          firstAuth = false;
          await new Promise<void>((r) => {
            releaseAuth = r;
          });
        }
        return { authority: "legacy", writer_epoch: 0, tombstone: false };
      }
      return undefined;
    });
    runAgentMock.mockClear();
    const { firePerceiveTurn } = await import("../handoffDispatch");
    // 1. 远端 running 感知先占 activeTurn 并阻塞在写权威查询
    firePerceiveTurn(remote.paneId);
    await vi.waitFor(() => expect(releaseAuth).toBeDefined());
    // 2. 用户此时手动派发本机任务 → 进入 deferredDispatches
    await dispatchAgentTodoNow(localId);
    expect(todoState(localId)?.state).toBe("pending");
    // 3. 放行权威查询 → 远端感知过滤为空释放占位 → 自动唤醒延迟派发，本机任务恰好派发一次
    releaseAuth();
    await vi.waitFor(() => expect(todoState(localId)?.state).toBe("running"));
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    expect(runAgentMock.mock.calls[0]![0].displayText).toBe("等待唤醒的本机项");
  });

  it("L7c R2 [B5]: pending 感知挂起先被停止结算再派发进入 running 后，旧 failed 迟到不污染新周期 5 次预算", async () => {
    vi.useFakeTimers();
    let now = 12_000_000;
    const { __setQueueClockForTests, firePerceiveTurn } = await import("../handoffDispatch");
    __setQueueClockForTests(() => now);
    try {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      useStore.setState({ commanderConfirmMode: "ask" });
      const remote = setupControlRemote("t-b5-late", "gen-b5-late");
      const id = await seedTodo(
        { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
        { title: "迟到回滚保护项" },
      );
      recordActivity(remote.paneId, "busy", "pre-dispatch activity");
      let resolvePendingRun!: (v: "failed") => void;
      runAgentMock.mockImplementationOnce(
        () => new Promise<"failed">((r) => { resolvePendingRun = r; }),
      );
      // 1. pending 感知挂起在 runAgent
      firePerceiveTurn(remote.paneId);
      await vi.waitFor(() => expect(resolvePendingRun).toBeDefined());
      // 2. 先被停止结算，再手动派发成功进入 running
      await settleQueueTurn();
      peerAgentWriteMock.mockResolvedValueOnce({ status: "ok" });
      await dispatchAgentTodoNow(id);
      expect(todoState(id)?.state).toBe("running");
      // 3. 旧 pending 感知的 failed 迟到返回：不得计入新 running 周期
      resolvePendingRun("failed");
      await vi.advanceTimersByTimeAsync(0);
      expect(todoState(id)?.state).toBe("running");
      // 4. 新 running 周期保有完整 SENSING_STUCK_MAX (5) 次预算：前 4 次仍为 running，第 5 次才转 failed
      runAgentMock.mockResolvedValue("failed");
      for (let i = 0; i < SENSING_STUCK_MAX - 1; i++) {
        now += DISPATCHED_RECONCILE_MS + 100;
        firePerceiveTurn(remote.paneId);
        await vi.advanceTimersByTimeAsync(0);
        expect(todoState(id)?.state).toBe("running");
      }
      now += DISPATCHED_RECONCILE_MS + 100;
      firePerceiveTurn(remote.paneId);
      await vi.advanceTimersByTimeAsync(0);
      expect(todoState(id)?.state).toBe("failed");
      expect(todoState(id)?.failCause).toBe("sensing_failed");
    } finally {
      __setQueueClockForTests(null);
      vi.useRealTimers();
    }
  });

  it.each(["true", "null"] as const)(
    "L7c R2 [B3-二次延迟]: 延迟自动派发经前置感知二次登记 deferredDispatches 仍保留自动身份，二次结算切为 %s 时保持 pending",
    async (settleMode) => {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      const remote = setupControlRemote(`t-wdef2-${settleMode}`, `gen-wdef2-${settleMode}`);
      const localPane: RunningAgentInfo = {
        paneId: `local-wdef2-${settleMode}`,
        agentId: "claude-code",
        displayName: "Claude Code",
        instanceId: "claude-wdef2",
        instanceNumber: 6,
        state: "idle",
        excerpt: "",
        excerptSticky: false,
        options: [],
        seq: 1,
      };
      const otherPane: RunningAgentInfo = {
        paneId: `other-wdef2-${settleMode}`,
        agentId: "claude-code",
        displayName: "Claude Code",
        instanceId: "claude-other2",
        instanceNumber: 8,
        state: "idle",
        excerpt: "",
        excerptSticky: false,
        options: [],
        seq: 1,
      };
      vi.mocked(listRunningAgents).mockReturnValue([remote, localPane, otherPane]);
      vi.mocked(getRunningAgent).mockImplementation((p) =>
        p === remote.paneId
          ? remote
          : p === localPane.paneId
            ? localPane
            : p === otherPane.paneId
              ? otherPane
              : undefined,
      );
      const otherRunning = await seedTodo(
        { agentId: "claude-code", paneId: otherPane.paneId },
        { title: "首次占位本机项" },
      );
      await useStore.getState().markAgentTodoRunning(otherRunning, otherPane.paneId);
      const localOtherPending = await seedTodo(
        { agentId: "claude-code", paneId: localPane.paneId },
        { title: "本机执行窗格待观察项" },
      );
      const localWatchedId = await seedTodo(
        { agentId: "claude-code", paneId: localPane.paneId },
        { title: "二次延迟远端观察本机项", watchPaneId: remote.paneId },
      );
      recordActivity(localPane.paneId, "busy", "local exec pane evidence");
      useStore.setState({ commanderConfirmMode: "auto" });
      const { firePerceiveTurn } = await import("../handoffDispatch");
      // 1. 首次占位（otherPane perceive）使 localWatchedId 第一次进入 deferredDispatches（未标记 observeDoneAt）
      firePerceiveTurn(otherPane.paneId);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.paneId).toBe(otherPane.paneId));
      sweepTimingAsks();
      await new Promise((r) => setTimeout(r, 20));
      // 2. 首次结算（状态仍为 false）：消费 deferredDispatches 时发现本机执行窗格有台账 → 触发 localPane 前置感知并二次登记 deferredDispatches
      await settleQueueTurn();
      await vi.waitFor(() => expect(getActiveQueueTurn()?.paneId).toBe(localPane.paneId));
      expect(todoState(localOtherPending)?.state).toBe("pending");
      // 3. 二次结算前切为隔离态 true 或未确认 null：二次延迟必须仍保留 auto 身份并拦截派发
      useStore.setState({
        codexRuntimeStatus:
          settleMode === "null"
            ? null
            : {
                available: true,
                reason_code: "ok",
                platform_supported: true,
                sidecar_verified: true,
                gateway_running: true,
                active_domains: 1,
                max_domains: 4,
                pinned_version: "0.178.0",
                native_capabilities_enabled: true,
              },
      });
      runAgentMock.mockClear();
      await settleQueueTurn();
      await new Promise((r) => setTimeout(r, 20));
      expect(todoState(localWatchedId)?.state).toBe("pending");
      expect(
        runAgentMock.mock.calls.filter((c) => c[0].displayText === "二次延迟远端观察本机项"),
      ).toHaveLength(0);
    },
  );

  it("L7c R2 [B4-预检取消]: 最终预检 isTargetCurrent 因隔离返回 failed 使纯远端批次取消后，自动唤醒延迟本机派发", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const remote = setupControlRemote("t-b4-iso-abort", "gen-b4-iso-abort");
    const localPane: RunningAgentInfo = {
      paneId: "local-b4-iso-pane",
      agentId: "claude-code",
      displayName: "Claude Code",
      instanceId: "claude-b4-iso",
      instanceNumber: 7,
      state: "idle",
      excerpt: "",
      excerptSticky: false,
      options: [],
      seq: 1,
    };
    vi.mocked(listRunningAgents).mockReturnValue([remote, localPane]);
    vi.mocked(getRunningAgent).mockImplementation((p) =>
      p === remote.paneId ? remote : p === localPane.paneId ? localPane : undefined,
    );
    const remId = await seedTodo(
      { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
      { title: "预检期开启隔离的远端项" },
    );
    await useStore.getState().markAgentTodoRunning(remId, remote.paneId);
    const localId = await seedTodo(
      { agentId: "claude-code", paneId: localPane.paneId },
      { title: "预检取消后应唤醒的本机项" },
    );
    let finishRemoteRun!: () => void;
    runAgentMock.mockImplementationOnce(
      (args) =>
        new Promise((resolve) => {
          finishRemoteRun = () => {
            useStore.setState({
              codexRuntimeStatus: {
                available: true,
                reason_code: "ok",
                platform_supported: true,
                sidecar_verified: true,
                gateway_running: true,
                active_domains: 1,
                max_domains: 4,
                pinned_version: "0.178.0",
                native_capabilities_enabled: true,
              },
            });
            expect(args.isTargetCurrent?.()).toBe(false);
            resolve("failed");
          };
        }),
    );
    const { firePerceiveTurn } = await import("../handoffDispatch");
    firePerceiveTurn(remote.paneId);
    await vi.waitFor(() => expect(finishRemoteRun).toBeDefined());
    // 远端感知在途，用户手动派发本机任务 → 进入 deferredDispatches
    await dispatchAgentTodoNow(localId);
    expect(todoState(localId)?.state).toBe("pending");
    // 预检期间开启隔离，isTargetCurrent 返回 false 且 runAgent 返回 failed → 无需额外结算即自动唤醒本机派发
    finishRemoteRun();
    await vi.waitFor(() => expect(todoState(localId)?.state).toBe("running"));
    expect(
      runAgentMock.mock.calls.filter((c) => c[0].displayText === "预检取消后应唤醒的本机项"),
    ).toHaveLength(1);
  });

  it.each(["true", "null"] as const)(
    "L7c R2 [B2]: 远端观察本机自动派发经授权卡续跑保留 auto 身份，状态切为 %s 时保持 pending，显式手动派发仍可正常执行",
    async (grantMode) => {
      seedPeerDevice({ deviceId: "dev-b", online: true });
      const remote = setupControlRemote(`t-b2g-${grantMode}`, `gen-b2g-${grantMode}`);
      const localPane: RunningAgentInfo = {
        paneId: `local-b2g-${grantMode}`,
        agentId: "claude-code",
        displayName: "Claude Code",
        instanceId: "claude-b2g",
        instanceNumber: 9,
        state: "idle",
        excerpt: "",
        excerptSticky: false,
        options: [],
        seq: 1,
      };
      vi.mocked(listRunningAgents).mockReturnValue([remote, localPane]);
      vi.mocked(getRunningAgent).mockImplementation((p) =>
        p === remote.paneId ? remote : p === localPane.paneId ? localPane : undefined,
      );
      const idAuto = await seedTodo(
        { agentId: "claude-code", paneId: localPane.paneId },
        { title: "授权卡续跑自动项", watchPaneId: remote.paneId },
      );
      vi.mocked(isGranted).mockReturnValue(false);
      controlGrantRequestMock.mockResolvedValueOnce("requested");
      useStore.setState({
        commanderConfirmMode: "auto",
        codexRuntimeStatus: {
          available: true,
          reason_code: "ok",
          platform_supported: true,
          sidecar_verified: true,
          gateway_running: true,
          active_domains: 0,
          max_domains: 4,
          pinned_version: "0.178.0",
          native_capabilities_enabled: false,
        },
      });
      sweepTimingAsks();
      await vi.waitFor(() => expect(controlGrantRequestMock).toHaveBeenCalledTimes(1));
      await new Promise((r) => setTimeout(r, 20));
      // 等待授权期间切为隔离态 true 或未确认 null，然后批准授权并分流 takePendingDispatch -> dispatchAgentTodoNow
      useStore.setState({
        codexRuntimeStatus:
          grantMode === "null"
            ? null
            : {
                available: true,
                reason_code: "ok",
                platform_supported: true,
                sidecar_verified: true,
                gateway_running: true,
                active_domains: 1,
                max_domains: 4,
                pinned_version: "0.178.0",
                native_capabilities_enabled: true,
              },
      });
      vi.mocked(isGranted).mockReturnValue(true);
      runAgentMock.mockClear();
      const { takePendingDispatch } = await import("../handoffDispatch");
      const taken = takePendingDispatch(localPane.paneId);
      expect(taken).toBe(idAuto);
      await dispatchAgentTodoNow(taken!);
      expect(todoState(idAuto)?.state).toBe("pending");
      expect(runAgentMock).not.toHaveBeenCalled();

      // 显式手动派发同一条目必须仍可正常执行
      await dispatchAgentTodoNow(idAuto);
      expect(todoState(idAuto)?.state).toBe("running");
      expect(runAgentMock).toHaveBeenCalledTimes(1);
    },
  );

  it("L7c R2 [B3]: 纯远端汇报过滤为空释放占位后自动唤醒延迟的本机派发（无需后续聊天或人工结算）", async () => {
    seedPeerDevice({ deviceId: "dev-b", online: true });
    const remote = setupControlRemote("t-b3-rep", "gen-b3-rep");
    const localPane: RunningAgentInfo = {
      paneId: "local-b3-rep-pane",
      agentId: "claude-code",
      displayName: "Claude Code",
      instanceId: "claude-b3-rep",
      instanceNumber: 10,
      state: "idle",
      excerpt: "",
      excerptSticky: false,
      options: [],
      seq: 1,
    };
    vi.mocked(listRunningAgents).mockReturnValue([remote, localPane]);
    vi.mocked(getRunningAgent).mockImplementation((p) =>
      p === remote.paneId ? remote : p === localPane.paneId ? localPane : undefined,
    );
    useStore.setState({
      codingMode: false,
      codexRuntimeStatus: {
        available: true,
        reason_code: "ok",
        platform_supported: true,
        sidecar_verified: true,
        gateway_running: true,
        active_domains: 0,
        max_domains: 4,
        pinned_version: "0.178.0",
        native_capabilities_enabled: false,
      },
    });
    const remId = await seedTodo(
      { agentId: "kimi-code", deviceId: "dev-b", paneId: remote.paneId },
      { title: "纯远端汇报项" },
    );
    await useStore.getState().markAgentTodoRunning(remId, remote.paneId);
    useStore.setState({
      codexRuntimeStatus: {
        available: true,
        reason_code: "ok",
        platform_supported: true,
        sidecar_verified: true,
        gateway_running: true,
        active_domains: 0,
        max_domains: 4,
        pinned_version: "0.178.0",
        native_capabilities_enabled: false,
      },
    });
    let releaseReportAuth!: () => void;
    let authCallCount = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "coordination_scheduling_authority") {
        authCallCount += 1;
        // 第 2 次是纯远端 fireReportTurn 内部的 requireRemoteTodoWriter（已占 activeTurn）
        if (authCallCount === 2) {
          await new Promise<void>((r) => {
            releaseReportAuth = r;
          });
        }
        return { authority: "legacy", writer_epoch: 0, tombstone: false };
      }
      return undefined;
    });
    runAgentMock.mockClear();
    const reportPromise = fireProgressReport("manual");
    await vi.waitFor(() => expect(releaseReportAuth).toBeDefined());
    // 此时 pure-remote fireReportTurn 占着 activeTurn；再加入并手动派发本机任务进入 deferredDispatches
    const localId = await seedTodo(
      { agentId: "claude-code", paneId: localPane.paneId },
      { title: "汇报后应自动唤醒的本机项" },
    );
    await dispatchAgentTodoNow(localId);
    expect(todoState(localId)?.state).toBe("pending");
    // 放行前开启原生隔离与 codingMode → dropRemRep() 过滤为空释放占位 → 自动唤醒延迟派发，本机任务恰好派发一次
    useStore.setState({
      codingMode: true,
      codexRuntimeStatus: {
        available: true,
        reason_code: "ok",
        platform_supported: true,
        sidecar_verified: true,
        gateway_running: true,
        active_domains: 1,
        max_domains: 4,
        pinned_version: "0.178.0",
        native_capabilities_enabled: true,
      },
    });
    releaseReportAuth();
    await reportPromise;
    await vi.waitFor(() => expect(todoState(localId)?.state).toBe("running"));
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    expect(runAgentMock.mock.calls[0]![0].displayText).toBe("汇报后应自动唤醒的本机项");
  });
});
