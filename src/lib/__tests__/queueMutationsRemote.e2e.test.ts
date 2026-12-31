// src/lib/__tests__/queueMutationsRemote.e2e.test.ts
// 真实端到端链路集成测试：
//   peerSync (initPeerSync + peer:frame hello/agent_event/bye/incompatible_version)
//   -> runningAgents (remote:<device>:<pane>)
//   -> llmEventListener (registerLlmEventListener + llm queue_mutation_requested)
//   -> queueMutations (resolveQueuePane + handleQueueMutation)
//   -> store.todoList
// 刻意不 mock llmEventListener / peerSync / runningAgents / handoffDispatch。
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invokeMock, listenMock } from "../../test/setup";
import { defaultLLM, useStore, type AgentTargetBinding } from "../store";
import { useAuth } from "../auth";
import { __resetPeerSyncForTests, initPeerSync } from "../peerSync";
import { applyInteractionEvent, __resetRunningAgentsForTests } from "../runningAgents";
import { __observedForTests, __resetHandoffDispatchForTests, getActiveQueueTurn, handleQueueInteraction } from "../handoffDispatch";
import type { SchedulingAuthoritySnapshot } from "../coordination";
import {
  __resetLlmListenerForTests,
  registerLlmEventListener,
  setTurnContext,
} from "../llmEventListener";
import type { QueueMutationEvt } from "../llmTypes";

type EventHandler = (e: { payload: unknown }) => void;

const CONV = "conv_remote_e2e";
const SESSION = "sess_remote_e2e";
let mutSeq = 0;
let stopPeerSync: (() => void) | null = null;
let unlistenLlm: (() => void) | null = null;
let authority: SchedulingAuthoritySnapshot;
const channelListeners = new Map<string, Set<EventHandler>>();

function emitChannel(event: string, payload: unknown): void {
  const listeners = channelListeners.get(event);
  if (!listeners || listeners.size === 0) {
    throw new Error(`no listener registered for channel "${event}"`);
  }
  for (const fn of Array.from(listeners)) {
    fn({ payload });
  }
}

function emitPeerFrame(
  fromDeviceId: string,
  frame: Record<string, unknown>,
  direction: "incoming" | "local_exec" = "incoming",
): void {
  emitChannel("peer:frame", { from_device_id: fromDeviceId, direction, frame });
}

function emitQueueMutation(partial: Partial<QueueMutationEvt>): void {
  emitChannel("llm", {
    kind: "queue_mutation_requested",
    mutation_id: `qm_e2e_${++mutSeq}`,
    conversation_id: CONV,
    action: "create",
    ...partial,
  });
}

function ignoredLogReasons(): string[] {
  const reasons: string[] = [];
  for (const [cmd, raw] of invokeMock.mock.calls) {
    if (cmd !== "app_log_append") continue;
    const payload = (raw as { args?: { payload?: { event?: string; reason?: string } } })?.args
      ?.payload;
    if (payload?.event === "mutation_ignored" && typeof payload.reason === "string") {
      reasons.push(payload.reason);
    }
  }
  return reasons;
}

function seedLocalTabs(...paneIds: string[]): void {
  useStore.setState({
    terminal: {
      tabs: paneIds.map((paneId) => ({
        id: `tab_${paneId}`,
        layout: { kind: "leaf" as const, paneId },
        panes: {
          [paneId]: {
            id: paneId,
            sessionId: "",
            title: "kimi",
            cwd: "~/.kaya",
            hasForeground: true,
            status: "alive" as const,
            createdAt: 1,
          },
        },
        activePaneId: paneId,
        createdAt: 1,
      })),
      activeTabId: paneIds[0] ? `tab_${paneIds[0]}` : "",
    },
  });
}

function enableReportSession(): void {
  useAuth.setState({
    settled: true,
    snapshot: {
      user_id: "fixture_user",
      provider: "wechat",
      nickname: null,
      email: null,
      plan: "trial",
      status: "active",
      has_access: true,
      trial_started_at: null,
      trial_expires_at: new Date(Date.now() + 86_400_000).toISOString(),
      subscription_expires_at: null,
      verified_at: new Date().toISOString(),
    },
  });
  useStore.setState({ llm: defaultLLM });
}

async function expectIgnoredReason(reason: string, action: () => void): Promise<void> {
  const beforeLogs = ignoredLogReasons().length;
  const beforeTodos = useStore.getState().todoList.length;
  action();
  await vi.waitFor(() => {
    const reasons = ignoredLogReasons();
    expect(reasons.length).toBeGreaterThan(beforeLogs);
    expect(reasons[reasons.length - 1]).toBe(reason);
  });
  expect(useStore.getState().todoList).toHaveLength(beforeTodos);
}

beforeEach(async () => {
  channelListeners.clear();
  __resetHandoffDispatchForTests();
  __resetRunningAgentsForTests();
  __resetPeerSyncForTests();
  __resetLlmListenerForTests();

  useStore.setState({
    todoList: [],
    agentTarget: null,
    codingMode: false,
    llmStreaming: false,
    shellAlive: true,
    chatSessionId: SESSION,
    currentConversationId: CONV,
    terminal: { tabs: [], activeTabId: "" },
    commanderConfirmMode: "ask",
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

  authority = { authority: "legacy", writer_epoch: 0, tombstone: false };
  invokeMock.mockImplementation(async (cmd) => {
    if (cmd === "coordination_scheduling_authority") {
      return authority;
    }
    if (cmd === "peer_list" || cmd === "peer_agent_snapshot") {
      return [];
    }
    return undefined;
  });

  listenMock.mockImplementation(async (event: string, handler: EventHandler) => {
    let set = channelListeners.get(event);
    if (!set) {
      set = new Set();
      channelListeners.set(event, set);
    }
    set.add(handler);
    return () => {
      set?.delete(handler);
    };
  });

  stopPeerSync = initPeerSync();
  unlistenLlm = await registerLlmEventListener();
  await vi.waitFor(() => {
    expect(invokeMock).toHaveBeenCalledWith("peer_agent_snapshot", undefined);
  });
  await Promise.resolve();
  await Promise.resolve();

  setTurnContext(SESSION, CONV, Date.now());
});

afterEach(() => {
  unlistenLlm?.();
  unlistenLlm = null;
  stopPeerSync?.();
  stopPeerSync = null;
  __resetHandoffDispatchForTests();
  __resetRunningAgentsForTests();
  __resetPeerSyncForTests();
  __resetLlmListenerForTests();
  useAuth.setState({ snapshot: null, settled: false });
});

describe("queueMutations 端到端跨机与防碰撞解析 (real peerSync + llmEventListener)", () => {
  it("原生远程 target_pane_id（省略与显式 target_device_id）均落为 remote:<dev>:<pane> + deviceId", async () => {
    emitPeerFrame("dev-b", { type: "hello", device_name: "公司 PC", protocol_v: 2 });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "p1",
      agent_id: "kimi-code",
      generation: "10:1",
      event_kind: "idle",
      access_mode: "control",
    });

    emitQueueMutation({
      title: "唯一原生远程",
      brief: "跑回归",
      target_agent_id: "kimi-code",
      target_pane_id: "p1",
    });
    await vi.waitFor(() => {
      expect(useStore.getState().todoList).toHaveLength(1);
    });
    expect(useStore.getState().todoList[0]!.target).toEqual({
      agentId: "kimi-code",
      paneId: "remote:dev-b:p1",
      deviceId: "dev-b",
    });

    emitQueueMutation({
      title: "显式设备原生远程",
      brief: "再跑一遍",
      target_agent_id: "kimi-code",
      target_pane_id: "p1",
      target_device_id: "dev-b",
    });
    await vi.waitFor(() => {
      expect(useStore.getState().todoList).toHaveLength(2);
    });
    expect(useStore.getState().todoList[1]!.target).toEqual({
      agentId: "kimi-code",
      paneId: "remote:dev-b:p1",
      deviceId: "dev-b",
    });
  });

  it("跨机观察：dev-b 目标观察 dev-c Observe-only 异种 agent（唯一与显式 watch_device_id）", async () => {
    emitPeerFrame("dev-b", { type: "hello", device_name: "公司 PC", protocol_v: 2 });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "p1",
      agent_id: "kimi-code",
      generation: "10:1",
      event_kind: "idle",
      access_mode: "control",
    });
    emitPeerFrame("dev-c", { type: "hello", device_name: "家里 Mac", protocol_v: 2 });
    emitPeerFrame("dev-c", {
      type: "agent_event",
      pane_id: "p_watch",
      agent_id: "claude-code",
      generation: "20:2",
      event_kind: "busy",
      access_mode: "observe",
    });

    emitQueueMutation({
      title: "跨机观察唯一",
      brief: "等 dev-c 构建完",
      target_agent_id: "kimi-code",
      target_pane_id: "p1",
      watch_pane_id: "p_watch",
    });
    await vi.waitFor(() => {
      expect(useStore.getState().todoList).toHaveLength(1);
    });
    expect(useStore.getState().todoList[0]).toMatchObject({
      target: { agentId: "kimi-code", paneId: "remote:dev-b:p1", deviceId: "dev-b" },
      watchPaneId: "remote:dev-c:p_watch",
    });

    emitQueueMutation({
      title: "跨机观察显式",
      brief: "显式指定 watch_device_id",
      target_agent_id: "kimi-code",
      target_pane_id: "p1",
      target_device_id: "dev-b",
      watch_pane_id: "p_watch",
      watch_device_id: "dev-c",
    });
    await vi.waitFor(() => {
      expect(useStore.getState().todoList).toHaveLength(2);
    });
    expect(useStore.getState().todoList[1]).toMatchObject({
      target: { agentId: "kimi-code", paneId: "remote:dev-b:p1", deviceId: "dev-b" },
      watchPaneId: "remote:dev-c:p_watch",
    });
  });

  it("远程观察窗格空闲后用其自身 Agent 身份开启感知回合，Coordination 下只覆盖远程任务", async () => {
    enableReportSession();
    seedLocalTabs("a-pane");
    const chatBinding: AgentTargetBinding = {
      tabId: "a-pane",
      agentId: "codex",
      displayName: "Codex",
      label: "Codex #1",
    };
    useStore.setState({ agentTarget: chatBinding });
    emitPeerFrame("dev-b", { type: "hello", device_name: "执行设备", protocol_v: 2, stream_id: "stream-b", stream_seq: "1" });
    emitPeerFrame("dev-b", {
      type: "agent_event", pane_id: "p1", agent_id: "kimi-code", generation: "10:1",
      event_kind: "idle", access_mode: "control", stream_id: "stream-b", stream_seq: "2",
    });
    emitPeerFrame("dev-c", { type: "hello", device_name: "观察设备", protocol_v: 2, stream_id: "stream-c", stream_seq: "1" });
    emitPeerFrame("dev-c", {
      type: "agent_event", pane_id: "watch-pane", agent_id: "claude-code", generation: "20:2",
      event_kind: "busy", access_mode: "observe", excerpt: "正在构建", stream_id: "stream-c", stream_seq: "2",
    });
    emitQueueMutation({
      title: "本机待办", brief: "同一观察窗格", target_agent_id: "codex", target_pane_id: "a-pane",
      watch_pane_id: "watch-pane", watch_device_id: "dev-c",
    });
    await vi.waitFor(() => expect(useStore.getState().todoList).toHaveLength(1));
    emitQueueMutation({
      title: "等待异机检查", brief: "构建后派发", target_agent_id: "kimi-code",
      target_pane_id: "p1", target_device_id: "dev-b", watch_pane_id: "watch-pane", watch_device_id: "dev-c",
    });
    await vi.waitFor(() => expect(useStore.getState().todoList).toHaveLength(2));
    const [local, remote] = useStore.getState().todoList;
    expect(local?.title).toBe("本机待办");
    expect(remote?.title).toBe("等待异机检查");
    authority = { authority: "coordination", writer_epoch: 1, tombstone: true };

    emitPeerFrame("dev-c", {
      type: "agent_event", pane_id: "watch-pane", agent_id: "claude-code", generation: "20:2",
      event_kind: "idle", access_mode: "observe", excerpt: "构建完成", stream_id: "stream-c", stream_seq: "3",
    });

    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({
        host_turn: true,
        agent_target: expect.objectContaining({
          tab_id: "watch-pane", device_id: "dev-c", agent_id: "claude-code", generation: "20:2",
        }),
        queue_item_ids: [remote!.id],
      }),
    }));
    expect(useStore.getState().agentTarget).toEqual(chatBinding);
    expect(useStore.getState().todoList.find((item) => item.id === remote!.id)?.target).toEqual({
      agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:p1",
    });
    await vi.waitFor(() => expect(getActiveQueueTurn()?.conversationId).toBe(CONV));
    emitQueueMutation({ action: "report", item_id: local!.id, verdict: "in_progress" });
    emitQueueMutation({ action: "report", item_id: remote!.id, verdict: "in_progress" });
    await vi.waitFor(() => expect(__observedForTests(remote!.id)).toBe("doing"));
    expect(__observedForTests(local!.id)).toBeUndefined();
  });

  it("Coordination 下本机观察窗格仍能感知远程待办", async () => {
    enableReportSession();
    seedLocalTabs("local-watch");
    authority = { authority: "coordination", writer_epoch: 1, tombstone: true };
    const watcher = { tab_id: "local-watch", agent_id: "claude-code", excerpt: "本机构建证据", options: [] };
    const busy = { ...watcher, kind: "busy" as const };
    applyInteractionEvent(busy);
    await handleQueueInteraction(busy);
    emitPeerFrame("dev-b", { type: "hello", device_name: "执行设备", protocol_v: 2, stream_id: "stream-b", stream_seq: "1" });
    emitPeerFrame("dev-b", {
      type: "agent_event", pane_id: "p1", agent_id: "kimi-code", generation: "10:1",
      event_kind: "idle", access_mode: "control", stream_id: "stream-b", stream_seq: "2",
    });
    emitQueueMutation({
      title: "远程任务", brief: "等待本机检查", target_agent_id: "kimi-code", target_pane_id: "p1",
      target_device_id: "dev-b", watch_pane_id: "local-watch", watch_device_id: "local",
    });
    await vi.waitFor(() => expect(useStore.getState().todoList).toHaveLength(1));
    const [remote] = useStore.getState().todoList;
    const idle = { ...watcher, kind: "idle" as const, excerpt: "本机构建完成" };
    applyInteractionEvent(idle);
    await handleQueueInteraction(idle);

    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({
        agent_target: expect.objectContaining({ tab_id: "local-watch", agent_id: "claude-code" }),
        queue_item_ids: [remote!.id],
      }),
    }));
  });

  it("双远程共享原生 paneId（dev-b:shared-pane 与 dev-c:shared-pane）：无 device_id 拒绝，显式消歧精确落库", async () => {
    emitPeerFrame("dev-b", { type: "hello", device_name: "B", protocol_v: 2 });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "shared-pane",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "idle",
      access_mode: "control",
    });
    emitPeerFrame("dev-c", { type: "hello", device_name: "C", protocol_v: 2 });
    emitPeerFrame("dev-c", {
      type: "agent_event",
      pane_id: "shared-pane",
      agent_id: "claude-code",
      generation: "2:2",
      event_kind: "idle",
      access_mode: "observe",
    });

    await expectIgnoredReason("create_ambiguous_pane", () => {
      emitQueueMutation({
        title: "目标歧义",
        brief: "未传 target_device_id",
        target_agent_id: "kimi-code",
        target_pane_id: "shared-pane",
      });
    });

    await expectIgnoredReason("create_ambiguous_pane", () => {
      emitQueueMutation({
        title: "观察歧义",
        brief: "未传 watch_device_id",
        target_agent_id: "kimi-code",
        target_pane_id: "shared-pane",
        target_device_id: "dev-b",
        watch_pane_id: "shared-pane",
      });
    });

    emitQueueMutation({
      title: "双远程显式消歧",
      brief: "dev-b 目标观察 dev-c",
      target_agent_id: "kimi-code",
      target_pane_id: "shared-pane",
      target_device_id: "dev-b",
      watch_pane_id: "shared-pane",
      watch_device_id: "dev-c",
    });
    await vi.waitFor(() => {
      expect(useStore.getState().todoList).toHaveLength(1);
    });
    expect(useStore.getState().todoList[0]).toMatchObject({
      target: { agentId: "kimi-code", paneId: "remote:dev-b:shared-pane", deviceId: "dev-b" },
      watchPaneId: "remote:dev-c:shared-pane",
    });
  });

  it("本机↔远程共享原生 paneId 'shared-local'：无 device_id 绝不回退本机；'local' / 'dev-b' 精确消歧", async () => {
    seedLocalTabs("shared-local");
    emitPeerFrame("dev-b", { type: "hello", device_name: "B", protocol_v: 2 });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "shared-local",
      agent_id: "kimi-code",
      generation: "5:5",
      event_kind: "idle",
      access_mode: "control",
    });

    // target collision without target_device_id -> fail-closed
    await expectIgnoredReason("create_ambiguous_pane", () => {
      emitQueueMutation({
        title: "本机远程碰撞目标",
        brief: "绝不静默选本机",
        target_agent_id: "kimi-code",
        target_pane_id: "shared-local",
      });
    });

    // watch collision without watch_device_id -> fail-closed
    await expectIgnoredReason("create_ambiguous_pane", () => {
      emitQueueMutation({
        title: "本机远程碰撞观察",
        brief: "绝不静默选本机",
        target_agent_id: "kimi-code",
        watch_pane_id: "shared-local",
      });
    });

    // target_device_id: "local" + watch_device_id: "dev-b"
    emitQueueMutation({
      title: "显式本机目标 + 显式远程观察",
      brief: "本地接管前先看 dev-b",
      target_agent_id: "kimi-code",
      target_pane_id: "shared-local",
      target_device_id: "local",
      watch_pane_id: "shared-local",
      watch_device_id: "dev-b",
    });
    await vi.waitFor(() => {
      expect(useStore.getState().todoList).toHaveLength(1);
    });
    expect(useStore.getState().todoList[0]!.target).toEqual({
      agentId: "kimi-code",
      paneId: "shared-local",
    });
    expect("deviceId" in useStore.getState().todoList[0]!.target).toBe(false);
    expect(useStore.getState().todoList[0]!.watchPaneId).toBe("remote:dev-b:shared-local");

    // target_device_id: "dev-b" + watch_device_id: "local"
    emitQueueMutation({
      title: "显式远程目标 + 显式本机观察",
      brief: "远程执行观察本机",
      target_agent_id: "kimi-code",
      target_pane_id: "shared-local",
      target_device_id: "dev-b",
      watch_pane_id: "shared-local",
      watch_device_id: "local",
    });
    await vi.waitFor(() => {
      expect(useStore.getState().todoList).toHaveLength(2);
    });
    expect(useStore.getState().todoList[1]!.target).toEqual({
      agentId: "kimi-code",
      paneId: "remote:dev-b:shared-local",
      deviceId: "dev-b",
    });
    expect(useStore.getState().todoList[1]!.watchPaneId).toBe("shared-local");
  });

  it.each(["exit", "generation"])("远端观察窗格 %s 后清理本机待办的观察引用", async (edge) => {
    seedLocalTabs("local-target");
    emitPeerFrame("dev-b", { type: "hello", device_name: "B", protocol_v: 2, stream_id: "stream-b", stream_seq: "1" });
    emitPeerFrame("dev-b", {
      type: "agent_event", pane_id: "watch-pane", agent_id: "claude-code", generation: "5:5",
      event_kind: "idle", access_mode: "observe", stream_id: "stream-b", stream_seq: "2",
    });
    emitQueueMutation({
      title: "本机任务", brief: "观察异机", target_agent_id: "kimi-code", target_pane_id: "local-target",
      watch_pane_id: "watch-pane", watch_device_id: "dev-b",
    });
    await vi.waitFor(() => expect(useStore.getState().todoList[0]?.watchPaneId).toBe("remote:dev-b:watch-pane"));

    emitPeerFrame("dev-b", {
      type: "agent_event", pane_id: "watch-pane", agent_id: "claude-code",
      generation: edge === "exit" ? "5:5" : "6:6", event_kind: edge === "exit" ? "exited" : "appeared",
      access_mode: "observe", stream_id: "stream-b", stream_seq: "3",
    });

    await vi.waitFor(() => expect(useStore.getState().todoList[0]?.watchPaneId).toBeUndefined());
    expect(useStore.getState().todoList[0]?.target).toEqual({ agentId: "kimi-code", paneId: "local-target" });
  });

  it("离线(bye)、不兼容版本、access_mode=off、agent 失配、孤立 watch_device_id、冲突/未知 remote:... 一律 fail-closed", async () => {
    emitPeerFrame("dev-b", { type: "hello", device_name: "B", protocol_v: 2 });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "p1",
      agent_id: "kimi-code",
      generation: "10:1",
      event_kind: "idle",
      access_mode: "control",
    });

    // agent mismatch on live remote target
    await expectIgnoredReason("create_agent_mismatch", () => {
      emitQueueMutation({
        title: "agent 失配",
        brief: "b",
        target_agent_id: "claude-code",
        target_pane_id: "p1",
      });
    });

    // watch_device_id without watch_pane_id
    await expectIgnoredReason("create_invalid_watch_device", () => {
      emitQueueMutation({
        title: "缺 watch_pane_id",
        brief: "b",
        target_agent_id: "kimi-code",
        watch_device_id: "dev-b",
      });
    });

    // conflicting remote:dev-b:p1 + target_device_id: dev-c
    await expectIgnoredReason("create_device_mismatch", () => {
      emitQueueMutation({
        title: "设备冲突",
        brief: "b",
        target_agent_id: "kimi-code",
        target_pane_id: "remote:dev-b:p1",
        target_device_id: "dev-c",
      });
    });

    // unknown remote:dev-x:p9
    await expectIgnoredReason("create_unknown_pane", () => {
      emitQueueMutation({
        title: "未知 remote pane",
        brief: "b",
        target_agent_id: "kimi-code",
        target_pane_id: "remote:dev-x:p9",
      });
    });

    // access_mode: "off" is rejected by peerSync and never authorized
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "p_off",
      agent_id: "kimi-code",
      generation: "10:2",
      event_kind: "idle",
      access_mode: "off",
    });
    await expectIgnoredReason("create_unknown_pane", () => {
      emitQueueMutation({
        title: "off 模式不可达",
        brief: "b",
        target_agent_id: "kimi-code",
        target_pane_id: "p_off",
      });
    });

    // bye offline -> previously live dev-b:p1 is removed and rejected
    emitPeerFrame("dev-b", { type: "bye", reason: "disconnect" });
    await expectIgnoredReason("create_unknown_pane", () => {
      emitQueueMutation({
        title: "离线后不可用",
        brief: "b",
        target_agent_id: "kimi-code",
        target_pane_id: "p1",
      });
    });

    // incompatible version -> rejected
    emitPeerFrame("dev-old", { type: "hello", device_name: "旧版本机", protocol_v: 1 });
    emitPeerFrame("dev-old", {
      type: "agent_event",
      pane_id: "p_old",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "idle",
      access_mode: "control",
    });
    await expectIgnoredReason("create_unknown_pane", () => {
      emitQueueMutation({
        title: "不兼容版本不可用",
        brief: "b",
        target_agent_id: "kimi-code",
        target_pane_id: "p_old",
      });
    });

    expect(useStore.getState().todoList).toHaveLength(0);
  });
});
