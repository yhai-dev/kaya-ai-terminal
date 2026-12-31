import { captureQueueTurnIdentity } from "../queueTurnIdentity";
// 2026-09-21(跨 Agent ToDoList 重设计,Task 5):handoffDispatch 引擎重做的
// 测试 —— running 三态生命周期(phase 只在 activeTurn 运行时)+ Done 即删
// + watcher 时机询问(取代 auto 派发)。mock 范式照 queueMutations.test.ts
// (vi.mock factory 顶层声明,引擎内部对 llm / chatCommands /
// llmEventListener 的动态 import 被拦截)。两处沿用旧文件的实现注授权:
// 1) beforeEach 给 runAgent 默认 mockResolvedValue("started");
// 2) beforeEach 种子已登录 + 付费 auth 快照(引擎照 fireStatusReport 有
//    auth 闸,不种子则全部派发/询问被闸住)。
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useStore, type AgentTodo } from "../store";
import { useAuth } from "../auth";
import { toast } from "../toast";
import { toastErrorMock, toastWarningMock, invokeMock } from "../../test/setup";

// mock 范式照 agentActivation.test.ts:runAgent 在 factory 内创建并经
// 静态 import 取回断言 —— 静态 import 让 mock 模块在加载期就解析缓存,
// 引擎 fire-and-forget 链的动态 import 不会与 mock 解析竞态(闭包
// wrapper 形态实测会偶发拿到真实 llm.ts)。
vi.mock("../llm", () => ({
  runAgent: vi.fn().mockResolvedValue("started"),
  isLocalBaseUrl: vi.fn(() => false),
}));
vi.mock("../llmEventListener", () => ({ getCurrentTurnConversationId: vi.fn(() => "conv_1") }));
vi.mock("../chatCommands", () => ({ bindAgentTarget: vi.fn() }));
vi.mock("../controlGrants", () => ({
  isGranted: vi.fn(() => true),
  invalidateGrantMirror: vi.fn(),
  hasPendingGrantRequest: vi.fn(() => true),
  healGrantMirrorFromRust: vi.fn(async () => true),
}));
// 2026-09-22(Task 8):派发顺带授权走 ../tauri 的 controlGrantRequest。
// 部分 mock(importOriginal 展开):handoffDispatch 与 setup 链
// (llmEventListener → controlGrants → tauri)依赖该模块的其余导出,
// 只替换 controlGrantRequest 与 taskRepoDigest(2026-10-10 感知底座:
// git 摘要预采集;缺省 not_a_repo → prompt 走占位,用例按需覆写)。
const controlGrantRequestMock = vi.hoisted(() => vi.fn());
const taskRepoDigestMock = vi.hoisted(() => vi.fn());
// 2026-10-10(感知底座 Task 6):terminal_write 自报走 agentCommand(text+\r
// 拆分语义在 Rust agent_command 内),这里拦截调用断言。
const agentCommandMock = vi.hoisted(() => vi.fn());
vi.mock("../tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../tauri")>()),
  controlGrantRequest: controlGrantRequestMock,
  taskRepoDigest: taskRepoDigestMock,
  agentCommand: agentCommandMock,
}));
// 2026-10-15(跨机 Task 8):handoffDispatch 引入 parseRemotePaneId /
// remotePaneId 值依赖(handleQueueInteraction 防御 guard 等),全量替换
// mock 会让它们 undefined 崩溃 —— 改 importOriginal 展开,只覆盖两个
// 注册表读口。
vi.mock("../runningAgents", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../runningAgents")>()),
  getRunningAgent: vi.fn(() => undefined),
  listRunningAgents: vi.fn(() => []),
}));

import { runAgent } from "../llm";

const runAgentMock = vi.mocked(runAgent);

import {
  handleQueueInteraction, settleQueueTurn, noteQueueToolCall,
  noteQueueGrantRequested, getActiveQueueTurn, notifyPerceiveVerdict,
  dispatchAgentTodoNow, reconcileTodoList, normalizeTodoListOnAgentExit,
  sweepTimingAsks, __resetHandoffDispatchForTests, __resetTimingAskForTests,
  firePerceiveTurn, reobserveAgentTodo, sensingStuckCount, __setQueueClockForTests,
  __observedForTests,
  takePendingDispatch, clearPendingDispatch, notifyReflection,
  __pendingReflectForTests, __reportDeferredForTests,
  fireProgressReport, takePendingReport, maybeAdoptAgentTodo,
} from "../handoffDispatch";
import { isGranted, hasPendingGrantRequest, healGrantMirrorFromRust } from "../controlGrants";
import { ledgerEntries } from "../activityLedger";
import { getRunningAgent, listRunningAgents } from "../runningAgents";
import { MAX_ATTEMPTS, SENSING_STUCK_MAX, ENV_BLOCKED_WINDOW_MS, VERIFY_SETTLE_DELAY_MS, DISPATCHED_RECONCILE_MS, DISPATCH_COOLDOWN_MS } from "../handoffQueueCore";
import type { TuiInteractionPayload } from "../tauri";

// git 摘要缺省:not_a_repo → perceive prompt 走「无 git 证据」占位。
taskRepoDigestMock.mockResolvedValue({ kind: "not_a_repo" });

// 已登录 + 付费(trial 未过期)的 auth 快照:过引擎的 auth 闸
// (照 agentActivation.test.ts 的 PAID_SNAPSHOT 先例)。
const PAID_SNAPSHOT = {
  user_id: "usr_t",
  provider: "wechat",
  plan: "trial",
  status: "active",
  has_access: true,
  trial_expires_at: new Date(Date.now() + 5 * 86400000).toISOString(),
  subscription_expires_at: null,
} as never;

const idleAgent = (paneId: string, agentId = "kimi-code") => ({
  paneId, agentId, displayName: "Kimi Code", instanceId: "Kimi Code #1",
  instanceNumber: 1,
  state: "idle" as const, excerpt: "", excerptSticky: false, options: [], seq: 1,
});

const seedItem = async (over: Partial<AgentTodo> = {}) => {
  const id = (await useStore.getState().addAgentTodo({
    title: "联调", brief: "b", target: { agentId: "kimi-code", paneId: "pane_1" },
  }))!;
  if (Object.keys(over).length) {
    useStore.setState((s) => ({
      todoList: s.todoList.map((t) => (t.id === id ? { ...t, ...over } : t)),
    }));
  }
  return id;
};

// excerpt 缺省空串;观察用例用非空变体(空 excerpt 台账不记)。
const idleEvt = (paneId: string, excerpt = ""): TuiInteractionPayload =>
  ({ kind: "idle", tab_id: paneId, agent_id: "kimi-code", excerpt, options: [] });
const busyEvt = (paneId: string, excerpt = ""): TuiInteractionPayload =>
  ({ kind: "busy", tab_id: paneId, agent_id: "kimi-code", excerpt, options: [] });

describe("handoffDispatch(running 生命周期 + Done 即删)", () => {
  beforeEach(() => {
    __resetHandoffDispatchForTests();
    __resetTimingAskForTests();
    runAgentMock.mockReset();
    runAgentMock.mockResolvedValue("started");
    controlGrantRequestMock.mockReset();
    controlGrantRequestMock.mockResolvedValue("emitted");
    toastErrorMock.mockClear();
    toastWarningMock.mockClear();
    vi.mocked(isGranted).mockReturnValue(true); // Task 8 用例会翻 false,逐用例复位
    vi.mocked(hasPendingGrantRequest).mockReturnValue(true); // M-1 用例会翻 false,逐用例复位
    vi.mocked(healGrantMirrorFromRust).mockReset();
    vi.mocked(healGrantMirrorFromRust).mockResolvedValue(true);
    vi.mocked(getRunningAgent).mockReturnValue(undefined);
    vi.mocked(listRunningAgents).mockReturnValue([]);
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT });
    useStore.setState({
      todoList: [], codingMode: true, llmStreaming: false,
      llm: { ...useStore.getState().llm, apiKey: "k" },
      agentTarget: null, pendingAgentTargetNote: null,
    });
  });

  it("no_grant:弹授权卡 + 登记待派发,不烧 attempts 不起回合(Task 8,spec §6.2)", async () => {
    vi.mocked(isGranted).mockReturnValue(false);
    const infoSpy = vi.spyOn(toast, "info");
    const id = await seedItem();
    try {
      await dispatchAgentTodoNow(id);
      expect(controlGrantRequestMock).toHaveBeenCalledWith("pane_1");
      expect(runAgentMock).not.toHaveBeenCalled();
      expect(useStore.getState().todoList[0]!.state).toBe("pending");
      expect(useStore.getState().todoList[0]!.attempts).toBe(0);
      expect(infoSpy).toHaveBeenCalledWith("已请求终端写入授权,授权后自动派发");
      // 登记待派发:批准后经 respondGrantRequest 分流重派发;取出即清。
      expect(takePendingDispatch("pane_1")).toBe(id);
      expect(takePendingDispatch("pane_1")).toBeUndefined();
    } finally {
      vi.mocked(isGranted).mockReturnValue(true);
      infoSpy.mockRestore();
    }
  });

  it("no_grant 但授权请求失败:不登记,toast 原阻断原因(Task 8)", async () => {
    vi.mocked(isGranted).mockReturnValue(false);
    controlGrantRequestMock.mockRejectedValueOnce(new Error("前台未运行受支持的 AI CLI"));
    const id = await seedItem();
    try {
      await dispatchAgentTodoNow(id);
      expect(controlGrantRequestMock).toHaveBeenCalledWith("pane_1");
      expect(runAgentMock).not.toHaveBeenCalled();
      expect(takePendingDispatch("pane_1")).toBeUndefined(); // 请求失败,登记从未落下
      expect(toastWarningMock).toHaveBeenCalledWith("该 tab 尚未授权终端写入,无法派发");
      expect(useStore.getState().todoList[0]!.state).toBe("pending");
      expect(useStore.getState().todoList[0]!.attempts).toBe(0);
    } finally {
      vi.mocked(isGranted).mockReturnValue(true);
    }
  });

  it("M-1′: Rust 已授权但镜像 stale(already_granted)→ 自愈镜像并重走派发,不登记(2026-09-23 发版 review)", async () => {
    // 模拟 IM/远程批准写 Rust 授权态不经过镜像:闸判 no_grant,
    // control_grant_request 回 already_granted,自愈后镜像翻 true。
    vi.mocked(isGranted).mockReturnValue(false);
    vi.mocked(healGrantMirrorFromRust).mockImplementation(async () => {
      vi.mocked(isGranted).mockReturnValue(true); // 自愈 = 生产里 grants.set
      return true;
    });
    controlGrantRequestMock.mockResolvedValue("already_granted");
    const infoSpy = vi.spyOn(toast, "info");
    const id = await seedItem();
    try {
      await dispatchAgentTodoNow(id);
      expect(controlGrantRequestMock).toHaveBeenCalledWith("pane_1");
      expect(healGrantMirrorFromRust).toHaveBeenCalledWith("pane_1");
      // 自愈后重走完整闸序:host 派发回合起火,条目落 running。
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalled());
      expect(useStore.getState().todoList[0]!.state).toBe("running");
      // 不登记(没有卡可等)、不发「已请求授权」toast。
      expect(takePendingDispatch("pane_1")).toBeUndefined();
      expect(infoSpy).not.toHaveBeenCalledWith("已请求终端写入授权,授权后自动派发");
    } finally {
      infoSpy.mockRestore();
    }
  });

  it("M-1′: already_granted 但镜像自愈失败 → 不重走派发(防 no_grant 循环),toast 阻断原因", async () => {
    vi.mocked(isGranted).mockReturnValue(false);
    vi.mocked(healGrantMirrorFromRust).mockResolvedValue(false);
    controlGrantRequestMock.mockResolvedValue("already_granted");
    const id = await seedItem();
    try {
      await dispatchAgentTodoNow(id);
      expect(healGrantMirrorFromRust).toHaveBeenCalledWith("pane_1");
      expect(runAgentMock).not.toHaveBeenCalled();
      expect(takePendingDispatch("pane_1")).toBeUndefined();
      expect(toastWarningMock).toHaveBeenCalledWith("该 tab 尚未授权终端写入,无法派发");
      expect(useStore.getState().todoList[0]!.state).toBe("pending");
    } finally {
      vi.mocked(isGranted).mockReturnValue(true);
    }
  });

  it("回合内授权未落定(B-8):settle 回 pending 并登记待派发(Task 8,断层 3)", async () => {
    const id = await seedItem();
    await dispatchAgentTodoNow(id);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalled());
    noteQueueGrantRequested("pane_1");
    await settleQueueTurn();
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    expect(useStore.getState().todoList[0]!.attempts).toBe(0);
    expect(takePendingDispatch("pane_1")).toBe(id);
  });

  it("M-1: 卡片在回合在飞期间已批准 + LLM 重试写入成功 → settle 按派发落定(保持 running、不登记)", async () => {
    vi.mocked(hasPendingGrantRequest).mockReturnValue(false); // 卡片已被决策
    const id = await seedItem();
    await dispatchAgentTodoNow(id);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalled());
    noteQueueGrantRequested("pane_1");
    noteQueueToolCall("terminal_write", true); // 批准后在途回合重试写入成功
    await settleQueueTurn();
    // 按派发落定处理:保持 running 等验收兜底,不回 pending、不留悬挂登记
    // (登记的消费点已过,留下会被后续无关卡的批准意外取出重派)。
    expect(useStore.getState().todoList[0]!.state).toBe("running");
    expect(takePendingDispatch("pane_1")).toBeUndefined();
  });

  it("M-1: 卡片在回合在飞期间已被决策(拒绝/批准未写入)→ settle 回 pending 不烧 attempts 但不登记", async () => {
    vi.mocked(hasPendingGrantRequest).mockReturnValue(false);
    const id = await seedItem();
    await dispatchAgentTodoNow(id);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalled());
    noteQueueGrantRequested("pane_1");
    await settleQueueTurn();
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    expect(useStore.getState().todoList[0]!.attempts).toBe(0);
    expect(takePendingDispatch("pane_1")).toBeUndefined();
  });

  it("m-1: 同 pane 再登记不同条目 → 覆盖并 toast 提示替换(spec §6.2)", async () => {
    vi.mocked(isGranted).mockReturnValue(false);
    const infoSpy = vi.spyOn(toast, "info");
    try {
      const idA = await seedItem();
      await dispatchAgentTodoNow(idA);
      infoSpy.mockClear();
      const idB = await seedItem();
      await dispatchAgentTodoNow(idB);
      expect(infoSpy).toHaveBeenCalledWith("该 tab 已有待派发任务,已替换为最新登记");
      expect(takePendingDispatch("pane_1")).toBe(idB);
    } finally {
      vi.mocked(isGranted).mockReturnValue(true);
      infoSpy.mockRestore();
    }
  });

  it("R4 Minor-2: 授权请求 IPC 窗口内条目离开 pending → 不登记不 toast(死账缝隙,2026-09-23 发版 review)", async () => {
    vi.mocked(isGranted).mockReturnValue(false);
    const infoSpy = vi.spyOn(toast, "info");
    const id = await seedItem();
    controlGrantRequestMock.mockImplementation(async () => {
      await useStore.getState().removeAgentTodo(id); // IPC 窗口内用户删除条目
      return "emitted";
    });
    try {
      await dispatchAgentTodoNow(id);
      // 登记前复查:条目已不在,不登记(订阅清理跑过时登记未落,
      // 此刻再登记即成死账,批准分流会取出死 id 空转)。
      expect(takePendingDispatch("pane_1")).toBeUndefined();
      expect(infoSpy).not.toHaveBeenCalledWith("已请求终端写入授权,授权后自动派发");
    } finally {
      vi.mocked(isGranted).mockReturnValue(true);
      infoSpy.mockRestore();
    }
  });

  it("clearPendingDispatch 清除登记(拒绝分流用)", async () => {
    vi.mocked(isGranted).mockReturnValue(false);
    const id = await seedItem();
    try {
      await dispatchAgentTodoNow(id);
      expect(takePendingDispatch("pane_1")).toBe(id);
      // 再登记一次验证 clear 语义。
      await dispatchAgentTodoNow(id);
      clearPendingDispatch("pane_1");
      expect(takePendingDispatch("pane_1")).toBeUndefined();
    } finally {
      vi.mocked(isGranted).mockReturnValue(true);
    }
  });

  it("登记后条目离开队列:订阅按值清登记,批准分流不拿死 id(2026-09-23 终审 I-1)", async () => {
    vi.mocked(isGranted).mockReturnValue(false);
    const id = await seedItem();
    try {
      await dispatchAgentTodoNow(id);
      // 用户手动删除(观察核销 done 殊途同归 —— 同一订阅出口按值清理)。
      await useStore.getState().removeAgentTodo(id);
      expect(takePendingDispatch("pane_1")).toBeUndefined();
      // 再登记后条目离开 pending(核销 / 失败的 state 迁移同口径),同样清。
      const id2 = await seedItem();
      await dispatchAgentTodoNow(id2);
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) => (t.id === id2 ? { ...t, state: "failed" as const } : t)),
      }));
      expect(takePendingDispatch("pane_1")).toBeUndefined();
    } finally {
      vi.mocked(isGranted).mockReturnValue(true);
    }
  });

  it("dispatchAgentTodoNow:pending → running(attempts+1 + paneId 落定 + dispatchedAt)并发 host 派发回合", async () => {
    const id = await seedItem();
    await dispatchAgentTodoNow(id);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("running");
    expect(item.attempts).toBe(1);
    expect(item.target.paneId).toBe("pane_1"); // T4 条款②:先定 paneId 再落 running
    expect(item.dispatchedAt).toBeGreaterThan(0);
    expect(runAgentMock.mock.calls[0]![0].messageKind).toBe("host");
    expect(runAgentMock.mock.calls[0]![0].queueItemIds).toBeUndefined();
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("联调");
    expect(getActiveQueueTurn()).toMatchObject({ paneId: "pane_1", itemId: id, phase: "dispatch" });
  });

  it("block reason 闸:coding_off / not_pending toast 原因,不派发不烧 attempts", async () => {
    useStore.setState({ codingMode: false });
    const id = await seedItem();
    await dispatchAgentTodoNow(id);
    expect(toastWarningMock).toHaveBeenCalledWith("Coding 模式未开启,无法派发");
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    expect(useStore.getState().todoList[0]!.attempts).toBe(0);
    expect(runAgentMock).not.toHaveBeenCalled();
    // not_pending:对 running 条目再点派发
    useStore.setState({ codingMode: true });
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await dispatchAgentTodoNow(id);
    expect(toastWarningMock).toHaveBeenCalledWith("任务不在待派发状态");
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("max_attempts 只闸不 fail(spec §5:达上限不再可派发,只能删除或重试)", async () => {
    const id = await seedItem({ attempts: MAX_ATTEMPTS });
    await dispatchAgentTodoNow(id);
    expect(toastWarningMock).toHaveBeenCalledWith("已达最大派发次数,请重试或删除该任务");
    expect(useStore.getState().todoList[0]!.state).toBe("pending"); // 不自动落 failed
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("paneId 缺省:经注册表解析同 agentId 非 running 实例;解析不到 toast no_instance(T4 条款②)", async () => {
    const orphan = (await useStore.getState().addAgentTodo({
      title: "无 pane", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    await dispatchAgentTodoNow(orphan); // 无实例 → blocked
    expect(toastWarningMock).toHaveBeenCalledWith("目标 agent 没有可派发的运行中实例");
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    vi.mocked(listRunningAgents).mockReturnValue([idleAgent("pane_9")]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_9" ? idleAgent("pane_9") : undefined));
    await dispatchAgentTodoNow(orphan);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("running");
    expect(item.target.paneId).toBe("pane_9"); // 派发同步段内回填
  });

  it("pane 的 agentId 与条目不符 fail-closed:防把 kimi-code 任务派给 codex 的 pane(T4 条款①)", async () => {
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent("pane_1", "codex") : undefined));
    const id = await seedItem();
    await dispatchAgentTodoNow(id);
    expect(toastWarningMock).toHaveBeenCalledWith("目标 agent 没有可派发的运行中实例");
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
  });

  it("busy 回合(runAgent 返回 busy):回 pending 且 attempts 退回 —— 回合从未起跑不烧计数(B-5)", async () => {
    runAgentMock.mockResolvedValue("busy");
    const id = await seedItem();
    await dispatchAgentTodoNow(id);
    await vi.waitFor(() => expect(useStore.getState().todoList[0]!.state).toBe("pending"));
    expect(useStore.getState().todoList[0]!.attempts).toBe(0);
    expect(getActiveQueueTurn()).toBeNull();
  });

  it("runAgent failed:回 pending,attempts 保留(真失败计数)", async () => {
    runAgentMock.mockResolvedValue("failed");
    await seedItem();
    await dispatchAgentTodoNow(useStore.getState().todoList[0]!.id);
    await vi.waitFor(() => expect(useStore.getState().todoList[0]!.state).toBe("pending"));
    expect(useStore.getState().todoList[0]!.attempts).toBe(1);
  });

  it("旧回合异步观察和settle不得修改后续真实派发回合", async () => {
    vi.useFakeTimers();
    try {
      const id = await seedItem();
      await dispatchAgentTodoNow(id);
      const oldTurn = captureQueueTurnIdentity();
      expect(oldTurn).not.toBeNull();
      await settleQueueTurn();
      vi.setSystemTime(Date.now() + DISPATCH_COOLDOWN_MS + 1);
      await dispatchAgentTodoNow(id);
      const newTurn = captureQueueTurnIdentity();
      expect(newTurn).not.toBeNull();
      expect(newTurn).not.toBe(oldTurn);
      noteQueueToolCall("terminal_write", true, oldTurn);
      await settleQueueTurn(oldTurn);
      expect(captureQueueTurnIdentity()).toBe(newTurn);
      await settleQueueTurn(newTurn);
      // 旧观察不能给新回合伪造wroteOk，否则会错误保持running。
      expect(useStore.getState().todoList.find((item) => item.id === id)?.state).toBe("pending");
    } finally { vi.useRealTimers(); }
  });

  it("授权卡出现(noteQueueGrantRequested)→ settle 回 pending 且 attempts 退回(B-8)", async () => {
    await seedItem();
    await dispatchAgentTodoNow(useStore.getState().todoList[0]!.id);
    await vi.waitFor(() => expect(getActiveQueueTurn()).not.toBeNull());
    noteQueueGrantRequested("pane_1");
    await settleQueueTurn();
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    expect(useStore.getState().todoList[0]!.attempts).toBe(0);
  });

  it("settle dispatch:有成功 terminal_write → 保持 running,pane idle 时 5s 后自动发感知回合(phase 只在 activeTurn)", async () => {
    vi.useFakeTimers();
    try {
      vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent("pane_1") : undefined));
      await seedItem();
      await dispatchAgentTodoNow(useStore.getState().todoList[0]!.id);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
      noteQueueToolCall("terminal_write", true);
      await settleQueueTurn();
      // 派发落定后条目保持 running,等统一感知回合(2026-10-10:verify/observe
      // 合并为 perceive,phase 只在运行时)。
      expect(useStore.getState().todoList[0]!.state).toBe("running");
      await vi.advanceTimersByTimeAsync(VERIFY_SETTLE_DELAY_MS + 100);
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
      expect(getActiveQueueTurn()?.phase).toBe("perceive");
      expect(runAgentMock.mock.calls[1]![0].userText).toContain("队列感知");
    } finally {
      vi.useRealTimers();
    }
  });

  it("settle dispatch:无成功写入 → 回 pending,attempts 保留(回合真实跑过)", async () => {
    await seedItem();
    await dispatchAgentTodoNow(useStore.getState().todoList[0]!.id);
    await vi.waitFor(() => expect(getActiveQueueTurn()).not.toBeNull());
    await settleQueueTurn();
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    expect(useStore.getState().todoList[0]!.attempts).toBe(1);
  });

  it("验收 completed(perceive 回合内 report)→ done 留痕(不删除,completedAt + evidence 落条目)+ done toast(2026-10-10 感知底座)", async () => {
    vi.useFakeTimers();
    try {
      const infoSpy = vi.spyOn(toast, "info");
      vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent("pane_1") : undefined));
      await seedItem();
      const id = useStore.getState().todoList[0]!.id;
      await dispatchAgentTodoNow(id);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
      noteQueueToolCall("terminal_write", true);
      await settleQueueTurn();
      // report 只在本条目 perceive 回合在途时受理 —— 先驱动到感知回合。
      await vi.advanceTimersByTimeAsync(VERIFY_SETTLE_DELAY_MS + 100);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "completed", "全部通过", "屏尾测试全绿");
      // done 是状态(2026-10-10 起,推翻「Done 即删」):留痕不删除。
      const item = useStore.getState().todoList.find((t) => t.id === id)!;
      expect(item.state).toBe("done");
      expect(item.completedAt).toBeGreaterThan(0);
      expect(item.verdictSummary).toBe("全部通过");
      expect(item.evidence).toBe("屏尾测试全绿");
      expect(infoSpy).toHaveBeenCalledWith("队列任务「联调」验收通过,已标记完成");
      // 随后的 settle(感知回合 chat_finished)安然 no-op。
      await settleQueueTurn();
      expect(useStore.getState().todoList.find((t) => t.id === id)!.state).toBe("done");
      infoSpy.mockRestore();
    } finally {
      vi.useRealTimers();
    }
  });

  it("perceive failed(回合内 report)→ failed(agent_failed)+ failReason + failed toast", async () => {
    vi.useFakeTimers();
    try {
      vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent("pane_1") : undefined));
      await seedItem();
      const id = useStore.getState().todoList[0]!.id;
      await dispatchAgentTodoNow(id);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
      noteQueueToolCall("terminal_write", true);
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(VERIFY_SETTLE_DELAY_MS + 100);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "failed", "测试没全过");
      const item = useStore.getState().todoList[0]!;
      expect(item.state).toBe("failed");
      expect(item.failReason).toBe("测试没全过");
      expect(item.failCause).toBe("agent_failed");
      expect(toastErrorMock).toHaveBeenCalledWith("队列任务「联调」失败");
      await settleQueueTurn(); // 收尾(reflect 起火),防在途回合泄漏
    } finally {
      vi.useRealTimers();
    }
  });

  it("R3 F1/F2:回合在飞时 dispatch 登记延迟派发(不动状态/askedAt),settle 后 drain 重过闸派发;不再「确认→回滚→重问」死循环", async () => {
    // 完整走一遍生产链路:时机询问(ask 回合)→ 回合在飞中 dispatch
    // (LLM 确认后调 task_queue dispatch 的确定性场景)→ 回合结束 drain。
    const id = await seedItem();
    // 时机询问需要注册表里有 pane_1 的 idle 实例(本 describe 缺省为空)。
    vi.mocked(listRunningAgents).mockReturnValue([idleAgent("pane_1")]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent("pane_1") : undefined));
    // 时机询问:askedAt 记账,ask 回合发出(call #1)。
    sweepTimingAsks();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("待执行确认");
    // 确认回合在飞:dispatch 被登记延迟,状态不动、不发回合、不烧 attempts。
    const { toast } = await import("../toast");
    const infoSpy = vi.spyOn(toast, "info");
    useStore.setState({ llmStreaming: true });
    await dispatchAgentTodoNow(id);
    const cur = useStore.getState().todoList[0]!;
    expect(cur.state).toBe("pending");
    expect(cur.attempts).toBe(0);
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    expect(infoSpy).toHaveBeenCalledWith("当前有对话回合在进行,将在回合结束后自动派发");
    await dispatchAgentTodoNow(id); // 重复登记幂等(Set)且不重复 toast(R4 Nit)
    expect(infoSpy).toHaveBeenCalledTimes(1);
    // 回合结束(llmStreaming 落 false → chat_finished → settle):
    // sweep 不重问(askedAt 保留),drain 重过闸发出派发回合(call #2)。
    useStore.setState({ llmStreaming: false });
    await settleQueueTurn();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    expect(runAgentMock.mock.calls[1]![0].userText).toContain("队列任务派发");
    expect(useStore.getState().todoList[0]!.state).toBe("running");
    expect(useStore.getState().todoList[0]!.attempts).toBe(1);
    infoSpy.mockRestore();
  });

  it("R4 Major:drain 先于 sweep —— 已确认的延迟派发不被别条目的时机询问抢锁(多条目残留死循环)", async () => {
    const x = await seedItem({ title: "X" }); // pane_1
    vi.mocked(listRunningAgents).mockReturnValue([idleAgent("pane_1"), idleAgent("pane_2")]);
    vi.mocked(getRunningAgent).mockImplementation((p) =>
      p === "pane_1" || p === "pane_2" ? idleAgent(p) : undefined);
    // X 先完成一次时机询问(call 1);Y 后种,尚未被问。
    sweepTimingAsks();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    const y = await seedItem({ title: "Y", target: { agentId: "kimi-code", paneId: "pane_2" } });
    // 回合在飞:X 登记延迟派发,状态不动。
    useStore.setState({ llmStreaming: true });
    await dispatchAgentTodoNow(x);
    expect(useStore.getState().todoList.find((t) => t.id === x)!.state).toBe("pending");
    // 回合结束:drain 先于 sweep —— fireTurn 同步占位 activeTurn(call 2
    // 是 X 的派发回合而不是 Y 的询问),sweep 见占位不标记不问 Y —— 旧顺序
    // (sweep 先)会让 Y 的询问抢先起跑、X 吃 busy 静默回滚并清 askedAt 重问。
    useStore.setState({ llmStreaming: false });
    await settleQueueTurn();
    expect(getActiveQueueTurn()).toMatchObject({ itemId: x, phase: "dispatch" });
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    expect(runAgentMock.mock.calls[1]![0].userText).toContain("队列任务派发");
    expect(
      runAgentMock.mock.calls.some((c) => (c[0].userText as string).includes("Y』")),
    ).toBe(false);
    expect(useStore.getState().todoList.find((t) => t.id === y)!.state).toBe("pending");
    expect(useStore.getState().todoList.find((t) => t.id === x)!.state).toBe("running");
  });

  it("R6 Minor-2:activeTurn 占位但 streaming 已落的窗口内,dispatch 同样登记延迟(不过闸不清 askedAt)", async () => {
    const x = await seedItem({ title: "X" }); // pane_1
    vi.mocked(listRunningAgents).mockReturnValue([idleAgent("pane_1"), idleAgent("pane_2")]);
    vi.mocked(getRunningAgent).mockImplementation((p) =>
      p === "pane_1" || p === "pane_2" ? idleAgent(p) : undefined);
    const y = await seedItem({ title: "Y", target: { agentId: "kimi-code", paneId: "pane_2" } });
    const { toast } = await import("../toast");
    const infoSpy = vi.spyOn(toast, "info");
    // X 经延迟派发起跑(call 1 = X 的派发回合,mock 不置 streaming)。
    useStore.setState({ llmStreaming: true });
    await dispatchAgentTodoNow(x);
    useStore.setState({ llmStreaming: false });
    await settleQueueTurn();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(getActiveQueueTurn()).toMatchObject({ itemId: x, phase: "dispatch" });
    // 窗口②:chat_finished 已置 streaming=false、settle 尚未清 activeTurn。
    // 旧行为:Y 过闸 markAgentTodoRunning(订阅清 askedAt)→ 撞占位回滚
    // → 下轮 sweep 把用户刚确认的任务重问。新行为:与 streaming 同口径
    // 登记延迟,状态不动、不发回合。
    await dispatchAgentTodoNow(y);
    expect(useStore.getState().todoList.find((t) => t.id === y)!.state).toBe("pending");
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    expect(infoSpy).toHaveBeenCalledWith("当前有对话回合在进行,将在回合结束后自动派发");
    // X settle(未写入 → 回 pending)后 drain 补发 Y(call 2)。
    await settleQueueTurn();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    expect(runAgentMock.mock.calls[1]![0].userText).toContain("队列任务派发");
    expect(useStore.getState().todoList.find((t) => t.id === y)!.state).toBe("running");
    infoSpy.mockRestore();
  });

  it("R2 M1:dispatch 回合内 / 无在途回合的 verdict 一律不受理(提前 completed 不落 done、failed 不误杀)", async () => {
    await seedItem();
    const id = useStore.getState().todoList[0]!.id;
    await dispatchAgentTodoNow(id);
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
    // dispatch 回合在途(phase 不是 perceive):verdict 全部拒收。
    await notifyPerceiveVerdict(id, "completed", "抢先通过");
    await notifyPerceiveVerdict(id, "failed", "抢先失败");
    expect(useStore.getState().todoList[0]!.state).toBe("running");
    expect(useStore.getState().todoList).toHaveLength(1);
    // 回合外(settle 后无 activeTurn):同样拒收。
    noteQueueToolCall("terminal_write", true);
    await settleQueueTurn();
    expect(getActiveQueueTurn()).toBeNull();
    await notifyPerceiveVerdict(id, "completed", "回合外通过");
    expect(useStore.getState().todoList[0]!.state).toBe("running");
    expect(useStore.getState().todoList).toHaveLength(1);
  });

  it("2026-09-25:reconcile 到点时 pane 忙(watcher=running)→ 不发感知不重判,重挂兜底;转 idle 边沿照常感知", async () => {
    vi.useFakeTimers();
    try {
      const busyAgent = (p: string) => ({ ...idleAgent(p), state: "running" as const });
      vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? busyAgent(p) : undefined));
      await seedItem();
      const id = useStore.getState().todoList[0]!.id;
      await dispatchAgentTodoNow(id);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
      noteQueueToolCall("terminal_write", true);
      await settleQueueTurn(); // wroteOk → 挂感知兜底(直验因 busy 不挂,只挂 reconcile)
      expect(runAgentMock).toHaveBeenCalledTimes(1);
      // 任务仍在执行:reconcile 连续两轮到点都不发感知回合(读屏必得
      // uncertain,白烧感知)。
      await vi.advanceTimersByTimeAsync(DISPATCHED_RECONCILE_MS + 100);
      expect(runAgentMock).toHaveBeenCalledTimes(1);
      expect(useStore.getState().todoList[0]!.state).toBe("running");
      await vi.advanceTimersByTimeAsync(DISPATCHED_RECONCILE_MS + 100);
      expect(runAgentMock).toHaveBeenCalledTimes(1);
      expect(useStore.getState().todoList[0]!.state).toBe("running");
      // 转 idle:busy→idle 边沿照常触发感知。
      vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent(p) : undefined));
      await handleQueueInteraction(busyEvt("pane_1"));
      await handleQueueInteraction(idleEvt("pane_1"));
      // 等 runAgent 真被调(占位在 import 解析前即落,只等 phase 会抢跑)。
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
      expect(getActiveQueueTurn()?.phase).toBe("perceive");
      expect(useStore.getState().todoList[0]!.state).toBe("running");
    } finally {
      vi.useRealTimers();
    }
  });

  it("reconcileTodoList({normalizeOnRestart:true}):running → pending 不烧 attempts;不带 flag 不动", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1"); // attempts 1
    await reconcileTodoList(); // 面板/定时器调用形态:不归一
    expect(useStore.getState().todoList[0]!.state).toBe("running");
    await reconcileTodoList({ normalizeOnRestart: true }); // boot:进程死时回合必然中断
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("pending");
    expect(item.attempts).toBe(1); // 重启不算失败,不 bump
  });

  it("agent_exited:该 pane running → requeue(pending,attempts+1);达 MAX_ATTEMPTS → failed;别的 pane 不动", async () => {
    const a = await seedItem({ title: "A" });
    const b = await seedItem({ title: "B", target: { agentId: "kimi-code", paneId: "pane_2" } });
    const c = await seedItem({ title: "C", attempts: MAX_ATTEMPTS - 1 });
    const st = useStore.getState();
    await st.markAgentTodoRunning(a, "pane_1");
    await st.markAgentTodoRunning(b, "pane_2");
    await st.markAgentTodoRunning(c, "pane_1"); // attempts 已达 MAX
    await handleQueueInteraction({ kind: "agent_exited", tab_id: "pane_1", agent_id: "kimi-code", excerpt: "", options: [] });
    const q = useStore.getState().todoList;
    expect(q.find((t) => t.id === a)).toMatchObject({ state: "pending", attempts: 2 });
    const fc = q.find((t) => t.id === c)!;
    expect(fc.state).toBe("failed");
    expect(fc.failReason).toBe("目标 agent 已退出");
    expect(toastErrorMock).toHaveBeenCalledWith("队列任务「C」失败");
    expect(q.find((t) => t.id === b)).toMatchObject({ state: "running", attempts: 1 }); // 不受影响
  });

  it("normalizeTodoListOnAgentExit 直调同口径;agent_exited 清授权镜像(invalidateGrantMirror)", async () => {
    // 2026-10-23 review round-6 阻塞 1:agent 重启只清镜像,不清 deferred
    // resume(后者是会话级锚定,与 pid 无关)。
    const { invalidateGrantMirror } = vi.mocked(await import("../controlGrants"));
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await normalizeTodoListOnAgentExit("pane_1");
    expect(useStore.getState().todoList[0]!).toMatchObject({ state: "pending", attempts: 2 });
    await handleQueueInteraction({ kind: "agent_exited", tab_id: "pane_1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(invalidateGrantMirror).toHaveBeenCalledWith("pane_1");
  });

  it("agent_exited 连实例指针一起清:归位条目/failed 钉子的 target.paneId 与 watchPaneId 失效(死 pane 修复),别 pane 不动", async () => {
    const running = await seedItem({ title: "在途" }); // pane_1
    const failed = await seedItem({ title: "失败" }); // pane_1
    const watch = await seedItem({ title: "观望", target: { agentId: "kimi-code" }, watchPaneId: "pane_1" });
    const other = await seedItem({ title: "别 pane", target: { agentId: "kimi-code", paneId: "pane_2" } });
    const st = useStore.getState();
    await st.markAgentTodoRunning(running, "pane_1");
    await st.transitionAgentTodo(failed, "failed", "验收未过");
    await handleQueueInteraction({ kind: "agent_exited", tab_id: "pane_1", agent_id: "kimi-code", excerpt: "", options: [] });
    const q = useStore.getState().todoList;
    // 归位(pending,attempts+1)后 target.paneId 一并清掉 —— 死 pane 不再
    // 短路「同 agentId 兜底」。
    expect(q.find((t) => t.id === running)!).toMatchObject({
      state: "pending", attempts: 2, target: { agentId: "kimi-code" },
    });
    // failed 的钉子同样清(用户重试场景的前提)。
    expect(q.find((t) => t.id === failed)!).toMatchObject({
      state: "failed", target: { agentId: "kimi-code" },
    });
    // watchPaneId 全态清。
    expect(q.find((t) => t.id === watch)!.watchPaneId).toBeUndefined();
    // 别的 pane 不受影响。
    expect(q.find((t) => t.id === other)!.target).toEqual({ agentId: "kimi-code", paneId: "pane_2" });
  });

  it("reconcileTodoList({normalizeOnRestart:true}):归位后清全部实例指针(重启后 agent 进程必死)", async () => {
    const a = await seedItem(); // pane_1
    const b = await seedItem({ title: "b", target: { agentId: "codex", paneId: "pane_9" }, watchPaneId: "pane_8" });
    await useStore.getState().markAgentTodoRunning(a, "pane_1");
    await reconcileTodoList({ normalizeOnRestart: true });
    const q = useStore.getState().todoList;
    expect(q.find((t) => t.id === a)!).toMatchObject({
      state: "pending", attempts: 1, target: { agentId: "kimi-code" },
    });
    expect(q.find((t) => t.id === b)!.target).toEqual({ agentId: "codex" });
    expect(q.find((t) => t.id === b)!.watchPaneId).toBeUndefined();
  });

  it("settle:绑定未被中途改动时还原 prevBinding", async () => {
    const { bindAgentTarget } = await import("../chatCommands");
    vi.mocked(bindAgentTarget).mockImplementation((b) => useStore.getState().setAgentTarget(b));
    const prev = { tabId: "pane_x", agentId: "claude-code", displayName: "Claude Code", label: "Claude Code #1" };
    useStore.setState({ agentTarget: prev });
    await seedItem();
    await dispatchAgentTodoNow(useStore.getState().todoList[0]!.id);
    await vi.waitFor(() => expect(useStore.getState().agentTarget?.tabId).toBe("pane_1"));
    await settleQueueTurn();
    expect(useStore.getState().agentTarget).toEqual(prev);
  });

  it("settle:用户中途改了绑定则不还原,保留新绑定", async () => {
    const { bindAgentTarget } = await import("../chatCommands");
    vi.mocked(bindAgentTarget).mockImplementation((b) => useStore.getState().setAgentTarget(b));
    const prev = { tabId: "pane_x", agentId: "claude-code", displayName: "Claude Code", label: "Claude Code #1" };
    useStore.setState({ agentTarget: prev });
    await seedItem();
    await dispatchAgentTodoNow(useStore.getState().todoList[0]!.id);
    await vi.waitFor(() => expect(useStore.getState().agentTarget?.tabId).toBe("pane_1"));
    const userNew = { tabId: "pane_y", agentId: "opencode", displayName: "OpenCode", label: "OpenCode #1" };
    useStore.getState().setAgentTarget(userNew);
    await settleQueueTurn();
    expect(useStore.getState().agentTarget).toEqual(userNew);
  });

  it("reconcile 兜底在 activeTurn 被他条目占用时不丢弃:拒收后补挂,占用解除后感知照常触发(T5 评审 Important)", async () => {
    // 旧版 reconcileQueue 本有补挂语义;修复前定时器回调的 !activeTurn
    // 守卫让兜底静默丢弃,pane 此后一直 idle 时条目永久滞留 running。
    // 2026-10-10 感知底座:perceive 无次数可退,但拒收补挂不变量保留。
    vi.useFakeTimers();
    try {
      const x = await seedItem({ title: "X" });
      const y = await seedItem({ title: "Y", target: { agentId: "kimi-code", paneId: "pane_2" } });
      // X 派发落定(wroteOk)→ 保持 running,挂 2 分钟 reconcile 兜底
      // (getRunningAgent 缺省 undefined,无 5s 直验,只剩长兜底)。
      await dispatchAgentTodoNow(x);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
      noteQueueToolCall("terminal_write", true);
      await settleQueueTurn();
      expect(useStore.getState().todoList.find((t) => t.id === x)!.state).toBe("running");
      // Y 占住 activeTurn(回合在飞)。
      await dispatchAgentTodoNow(y);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.itemId).toBe(y));
      // 第一次 reconcile:占位拒收 → rollbackTurn 补挂(skipDirectCheck)。
      await vi.advanceTimersByTimeAsync(DISPATCHED_RECONCILE_MS + 100);
      expect(useStore.getState().todoList.find((t) => t.id === x)!.state).toBe("running");
      expect(runAgentMock).toHaveBeenCalledTimes(2); // 只有 X/Y 两个 dispatch
      // 第二次 reconcile:仍被占用 → 再补挂,兜底链不断。
      await vi.advanceTimersByTimeAsync(DISPATCHED_RECONCILE_MS + 100);
      expect(useStore.getState().todoList.find((t) => t.id === x)!.state).toBe("running");
      expect(runAgentMock).toHaveBeenCalledTimes(2);
      // Y settle(无写入 → 回 pending),占用解除。
      await settleQueueTurn();
      // 第三次 reconcile:activeTurn 空出 → X 的感知回合照常触发。
      await vi.advanceTimersByTimeAsync(DISPATCHED_RECONCILE_MS + 100);
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(3));
      expect(getActiveQueueTurn()?.itemId).toBe(x);
      expect(getActiveQueueTurn()?.phase).toBe("perceive");
      expect(runAgentMock.mock.calls[2]![0].userText).toContain("队列感知");
    } finally {
      vi.useRealTimers();
    }
  });

  it("notifyPerceiveVerdict 按条目状态路由:agent 退出归位后迟到的 failed/completed 对 pending 条目不生效(无执行无从失败;completed 需回合在途)", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await normalizeTodoListOnAgentExit("pane_1"); // 归位 pending,attempts 2
    await notifyPerceiveVerdict(id, "failed", "迟到的失败");
    let item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("pending");
    expect(item.failReason).toBeUndefined();
    expect(toastErrorMock).not.toHaveBeenCalled();
    await notifyPerceiveVerdict(id, "completed", "迟到的通过");
    item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("pending"); // 无在途 perceive 回合:completed 不受理
    expect(useStore.getState().todoList).toHaveLength(1);
  });

  it("同 tick 两个 pane 并发派发:activeTurn 同步占位,输家立即回滚且不动胜出者绑定(v2.3.4 review2-1 回归)", async () => {
    // 胜出者 runAgent 挂住(回合在飞);同拍第二个 pane 的派发在 fireTurn
    // 入口被占位拒收:不发回合、不动绑定、回 pending 不计 attempts。
    const { bindAgentTarget } = await import("../chatCommands");
    vi.mocked(bindAgentTarget).mockImplementation((b) => useStore.getState().setAgentTarget(b));
    let releaseWinner: (() => void) | null = null;
    runAgentMock.mockImplementationOnce(
      () => new Promise((r) => { releaseWinner = () => r("started"); }),
    );
    const a = await seedItem({ title: "A" }); // pane_1
    const b = await seedItem({ title: "B", target: { agentId: "kimi-code", paneId: "pane_2" } });
    void dispatchAgentTodoNow(a);
    void dispatchAgentTodoNow(b);
    // 胜出者已 bind 到 pane_1 且回合在飞(占位同步生效)。
    await vi.waitFor(() => expect(useStore.getState().agentTarget?.tabId).toBe("pane_1"));
    expect(getActiveQueueTurn()!.itemId).toBe(a);
    await vi.waitFor(() =>
      expect(useStore.getState().todoList.find((t) => t.id === b)!.state).toBe("pending"));
    expect(useStore.getState().todoList.find((t) => t.id === b)!.attempts).toBe(0);
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    expect(useStore.getState().agentTarget?.tabId).toBe("pane_1");
    // 胜出者 settle(有写入 → 保持 running)后,输家可正常再派发。
    releaseWinner!();
    noteQueueToolCall("terminal_write", true);
    await settleQueueTurn();
    expect(useStore.getState().todoList.find((t) => t.id === a)!.state).toBe("running");
    await dispatchAgentTodoNow(b);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    expect(useStore.getState().todoList.find((t) => t.id === b)!.state).toBe("running");
  });

  it("apiKey 闸静默回滚不烧冷却:补齐 key 后同 pane 立即可派发(v2.3.4 review D 回归)", async () => {
    // 预检失败(缺 key)若记 lastDispatchAt,恢复配置后的下一次合法
    // 触发会白等 DISPATCH_COOLDOWN_MS。
    useStore.setState({
      llm: { ...useStore.getState().llm, apiKey: "", provider: "openai-compatible" },
    });
    const id = await seedItem();
    await dispatchAgentTodoNow(id);
    await vi.waitFor(() =>
      expect(useStore.getState().todoList[0]!.state).toBe("pending"));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(useStore.getState().todoList[0]!.attempts).toBe(0); // 环境闸退 attempts
    // 补齐 key 后立刻再触发:冷却未被烧掉,直接派发。
    useStore.setState({ llm: { ...useStore.getState().llm, apiKey: "k" } });
    await dispatchAgentTodoNow(id);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(useStore.getState().todoList[0]!.state).toBe("running");
  });
});

describe("时机询问(watcher 信号 → host 问用户,取代 auto 派发)", () => {
  beforeEach(() => {
    __resetHandoffDispatchForTests();
    __resetTimingAskForTests();
    runAgentMock.mockReset();
    runAgentMock.mockResolvedValue("started");
    toastErrorMock.mockClear();
    toastWarningMock.mockClear();
    vi.mocked(listRunningAgents).mockReturnValue([]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent("pane_1") : undefined));
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT });
    useStore.setState({
      todoList: [], codingMode: true, llmStreaming: false,
      llm: { ...useStore.getState().llm, apiKey: "k" },
      agentTarget: null, pendingAgentTargetNote: null,
    });
  });

  it("busy→idle 边沿:目标 pane 空闲 → host 询问回合一次;重复边沿不再问(内存 dedup)", async () => {
    await seedItem();
    await handleQueueInteraction(busyEvt("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    const prompt = runAgentMock.mock.calls[0]![0].userText as string;
    expect(prompt).toContain("待执行确认");
    expect(prompt).toContain("联调");
    expect(runAgentMock.mock.calls[0]![0].messageKind).toBe("host");
    // 2026-10-07(IM 镜像降噪 ②):时机询问由 busy→idle 边沿触发,携带
    // (pane, idle) 标记 —— Rust 扇出到镜像时消费同事件的延迟通知,
    // 不再「通知 + 询问卡」双发。
    expect(runAgentMock.mock.calls[0]![0].interactionNotice).toEqual({
      tab_id: "pane_1",
      kind: "idle",
    });
    // 条目仍是 pending(询问不改状态),同一时机不重复追问。
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    await handleQueueInteraction(busyEvt("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await Promise.resolve();
    expect(runAgentMock).toHaveBeenCalledTimes(1);
  });

  it("无 busy 前导的 idle 不构成边沿,不触发询问(busyLevel 电平语义保留)", async () => {
    await seedItem();
    await handleQueueInteraction(idleEvt("pane_1"));
    await Promise.resolve();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("busy 闸(llmStreaming)不标记 dedup:边沿被吞后 sweepTimingAsks 补发", async () => {
    useStore.setState({ llmStreaming: true });
    await seedItem();
    await handleQueueInteraction(busyEvt("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => Promise.resolve());
    expect(runAgentMock).not.toHaveBeenCalled();
    useStore.setState({ llmStreaming: false });
    sweepTimingAsks();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
  });

  it("sweepTimingAsks(chat_finished 后):pending 且目标 pane 当前 idle 的条目逐个询问", async () => {
    await seedItem({ title: "甲" });
    await seedItem({ title: "乙", target: { agentId: "kimi-code", paneId: "pane_2" } }); // pane_2 不在跑
    await settleQueueTurn(); // 无 activeTurn,纯 sweep
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("甲");
  });

  it("watchPaneId 优先于 target.paneId 作信号源:watch pane 边沿触发,target pane 边沿不触发", async () => {
    await seedItem({ watchPaneId: "p_watch" });
    vi.mocked(getRunningAgent).mockImplementation((p) =>
      p === "p_watch" || p === "pane_1" ? idleAgent(p) : undefined);
    // target pane 自己的边沿:信号源是 watch pane,不触发。
    await handleQueueInteraction(busyEvt("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => Promise.resolve());
    expect(runAgentMock).not.toHaveBeenCalled();
    // watch pane 的 busy→idle 边沿:触发。
    await handleQueueInteraction(busyEvt("p_watch"));
    await handleQueueInteraction(idleEvt("p_watch"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
  });

  it("用户重试场景(死 pane 修复):failed 条目目标退出 → unpin → retry 回 pending,sweep 命中同 agentId 的别的 idle 实例", async () => {
    const id = await seedItem(); // pane_1
    await useStore.getState().transitionAgentTodo(id, "failed", "验收未过");
    // 目标 agent 退出:pane_1 的钉子被 unpin 清掉。
    await handleQueueInteraction({ kind: "agent_exited", tab_id: "pane_1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(useStore.getState().todoList[0]!.target).toEqual({ agentId: "kimi-code" });
    // 用户点重试:纯状态翻转回 pending(不检查 agent 是否在跑)。
    await useStore.getState().retryAgentTodo(id);
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    // 同一 agent 在 pane_9 活着且 idle:sweep 兜底命中,照常发询问。
    vi.mocked(listRunningAgents).mockReturnValue([idleAgent("pane_9")]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_9" ? idleAgent("pane_9") : undefined));
    sweepTimingAsks();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("待执行确认");
  });

  it("无钉条目:同 agentId 的 busy→idle 边沿触发询问;别家 agent 的边沿不触发", async () => {
    await seedItem({ target: { agentId: "kimi-code" } }); // 无 paneId / watchPaneId
    vi.mocked(listRunningAgents).mockReturnValue([idleAgent("pane_1")]);
    // 别家 agent(codex)的边沿:edgeHit 按 agent_id 匹配,不触发。
    await handleQueueInteraction({ kind: "busy", tab_id: "pane_c", agent_id: "codex", excerpt: "", options: [] });
    await handleQueueInteraction({ kind: "idle", tab_id: "pane_c", agent_id: "codex", excerpt: "", options: [] });
    await Promise.resolve();
    expect(runAgentMock).not.toHaveBeenCalled();
    // 同 agentId 的边沿:触发,内部兜底解析到 pane_1。
    await handleQueueInteraction(busyEvt("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
  });

  it("prompt 注入 label/title/brief/id;precondition 非空带执行前置,为空不留残句", async () => {
    const id = await seedItem({ precondition: "发版完成" });
    sweepTimingAsks();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    const p1 = runAgentMock.mock.calls[0]![0].userText as string;
    expect(p1).toContain("Kimi Code #1"); // label = 实例 ID
    expect(p1).toContain("联调"); // title
    expect(p1).toContain("交接内容:b"); // brief
    expect(p1).toContain("执行前置:发版完成");
    expect(p1).toContain(`dispatch(item_id="${id}")`);
    // 第二条:无 precondition —— 「交接内容:b。」直接收句,不留残句。
    await seedItem({ title: "无前件" });
    sweepTimingAsks();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    const p2 = runAgentMock.mock.calls[1]![0].userText as string;
    expect(p2).toContain("交接内容:b。");
    expect(p2).not.toContain("执行前置");
  });

  it("retry 后重新获得一次询问(dedup 在条目离开 pending 时清除)", async () => {
    const id = await seedItem();
    await handleQueueInteraction(busyEvt("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    // 失败 → 用户点重试回 pending:离开过 pending,dedup 已清。
    await useStore.getState().transitionAgentTodo(id, "failed", "验收未过");
    await useStore.getState().retryAgentTodo(id);
    await handleQueueInteraction(busyEvt("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
  });

  it("apiKey 未配置:静默标记 dedup(对齐 fireStatusReport 闸序),不重复追问", async () => {
    useStore.setState({
      llm: { ...useStore.getState().llm, apiKey: "", provider: "openai-compatible" },
    });
    await seedItem();
    await handleQueueInteraction(busyEvt("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => Promise.resolve());
    expect(runAgentMock).not.toHaveBeenCalled();
    // 已静默标记:补齐 key 后边沿不再问(等下一时机 / 用户手动)。
    useStore.setState({ llm: { ...useStore.getState().llm, apiKey: "k" } });
    await handleQueueInteraction(busyEvt("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => Promise.resolve());
    expect(runAgentMock).not.toHaveBeenCalled();
  });
});

describe("感知回合(perceive phase,2026-10-10 感知底座 spec §4,Task 4)", () => {
  beforeEach(() => {
    __resetHandoffDispatchForTests(); // 连带清台账(__resetActivityLedgerForTests)
    __resetTimingAskForTests();
    runAgentMock.mockReset();
    runAgentMock.mockResolvedValue("started"); // perceive 回合同样起跑
    toastErrorMock.mockClear();
    toastWarningMock.mockClear();
    vi.mocked(listRunningAgents).mockReturnValue([]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent("pane_1") : undefined));
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT });
    useStore.setState({
      todoList: [], codingMode: true, llmStreaming: false,
      llm: { ...useStore.getState().llm, apiKey: "k" },
      agentTarget: null, pendingAgentTargetNote: null,
    });
  });

  it("busy/idle 事件记录台账(recordActivity 效果);firePerceiveTurn 起火感知回合覆盖 pending 条目", async () => {
    // 台账由 handleQueueInteraction 驱动:excerpt 非空才记(空串不占位)。
    // 先记台账再种子条目 —— 边沿→感知的接线(maybeObserveOrAsk)已在
    // Task 7 落地,若先种子,idle 边沿会直接起感知回合;本用例聚焦
    // firePerceiveTurn 本身,保持事件先行。
    await handleQueueInteraction(busyEvt("pane_1", "writing tests"));
    await handleQueueInteraction(idleEvt("pane_1", "all tests passed"));
    expect(ledgerEntries("pane_1").map((e) => e.excerpt)).toEqual([
      "writing tests", "all tests passed",
    ]);
    expect(runAgentMock).not.toHaveBeenCalled();
    await seedItem();
    firePerceiveTurn("pane_1");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    const prompt = runAgentMock.mock.calls[0]![0].userText as string;
    expect(prompt).toContain("队列感知");
    expect(prompt).toContain("all tests passed"); // 台账进 prompt
    expect(getActiveQueueTurn()).toMatchObject({ paneId: "pane_1", phase: "perceive" });
    expect(useStore.getState().todoList[0]!.state).toBe("pending"); // pending 条目感知不迁状态
  });

  it("notifyPerceiveVerdict:pending 条目 in_progress/unrelated 落账不迁状态;completed → done 留痕 + toast", async () => {
    const id = await seedItem();
    firePerceiveTurn("pane_1");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalled());
    const infoSpy = vi.spyOn(toast, "info");
    // in_progress 落账(原 doing 语义):状态不迁,运行时标记可查。
    await notifyPerceiveVerdict(id, "in_progress", "half");
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    expect(__observedForTests(id)).toBe("doing");
    // completed → done 留痕(2026-10-10 起不再核销删除)。
    await notifyPerceiveVerdict(id, "completed", "已完成", "屏尾全绿");
    const item = useStore.getState().todoList.find((t) => t.id === id)!;
    expect(item.state).toBe("done");
    expect(item.evidence).toBe("屏尾全绿");
    expect(infoSpy).toHaveBeenCalledWith("目标 agent 已完成「联调」,已标记完成");
    infoSpy.mockRestore();
  });

  it("感知闸:回合外 / 非覆盖条目一律忽略", async () => {
    const id = await seedItem();
    await notifyPerceiveVerdict(id, "completed"); // 无在途回合 → 忽略
    expect(useStore.getState().todoList).toHaveLength(1);
    firePerceiveTurn("pane_1");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalled());
    await notifyPerceiveVerdict("it_other", "completed"); // 非本回合覆盖条目 → 忽略
    expect(useStore.getState().todoList).toHaveLength(1);
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
  });

  it("settle 记「本轮已观察」:同轮不再感知;busy→idle 边沿清掉重判(30s 防抖仍生效)", async () => {
    vi.useFakeTimers();
    try {
      await seedItem();
      firePerceiveTurn("pane_1");
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
      // 感知收口:覆盖条目记 observeDoneAt;settle 的 sweep 经
      // maybeObserveOrAsk(Task 7)—— 本轮已观察 → 不再感知,直接发一次
      // 时机询问(call 2,dedup 记账后后续边沿不再问)。
      await settleQueueTurn();
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
      // 同轮已观察:不再起火(防连环感知)。
      firePerceiveTurn("pane_1");
      await Promise.resolve();
      expect(runAgentMock).toHaveBeenCalledTimes(2);
      // 下一个 busy→idle 边沿:清掉「已观察」标记允许重判,但 30s 防抖
      // 窗口内仍不起火。
      await handleQueueInteraction(busyEvt("pane_1", "doing B"));
      await handleQueueInteraction(idleEvt("pane_1", "B done"));
      firePerceiveTurn("pane_1");
      await Promise.resolve();
      expect(runAgentMock).toHaveBeenCalledTimes(2);
      await vi.advanceTimersByTimeAsync(31_000);
      firePerceiveTurn("pane_1");
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(3));
      expect(runAgentMock.mock.calls[2]![0].userText).toContain("队列感知");
    } finally {
      vi.useRealTimers();
    }
  });

  it("agent_exited 清该 pane 台账(normalizeTodoListOnAgentExit 共用出口)", async () => {
    await handleQueueInteraction(busyEvt("pane_1", "working"));
    expect(ledgerEntries("pane_1")).toHaveLength(1);
    await handleQueueInteraction({ kind: "agent_exited", tab_id: "pane_1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(ledgerEntries("pane_1")).toHaveLength(0);
  });
  it("cutover 在 runAgent 前最后一道门禁生效:零回合、零静默成功", async () => {
    const id = await seedItem();
    let authorityReads = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd !== "coordination_scheduling_authority") return undefined;
      authorityReads += 1;
      return authorityReads <= 2
        ? { authority: "legacy", writer_epoch: 4, tombstone: false }
        : { authority: "migrating", writer_epoch: 5, tombstone: true };
    });
    await dispatchAgentTodoNow(id);
    expect(authorityReads).toBeGreaterThanOrEqual(3);
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(useStore.getState().todoList[0]).toMatchObject({
      id, state: "running", attempts: 1, everDispatched: true,
    });
  });
});

describe("cutover 后旧调度器的自动副作用门禁", () => {
  beforeEach(() => {
    __resetHandoffDispatchForTests();
    __resetTimingAskForTests();
    runAgentMock.mockReset().mockResolvedValue("started");
    agentCommandMock.mockReset().mockResolvedValue(undefined);
    taskRepoDigestMock.mockReset().mockResolvedValue({ kind: "not_a_repo" });
    vi.mocked(isGranted).mockReturnValue(true);
    vi.mocked(listRunningAgents).mockReturnValue([idleAgent("pane_1")]);
    vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT });
    useStore.setState({
      todoList: [], codingMode: true, llmStreaming: false, commanderConfirmMode: "ask",
      llm: { ...useStore.getState().llm, apiKey: "k" },
    });
  });

  it("migrating 禁止时机询问起 Chat 回合", async () => {
    await seedItem();
    invokeMock.mockResolvedValue({ authority: "migrating", writer_epoch: 5, tombstone: true });
    sweepTimingAsks();
    // fireTimingAsk 是 fire-and-forget；排空其动态 import 与 IPC 微任务。
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("coordination 不再为旧自动派发弹出驾驶授权", async () => {
    const id = await seedItem();
    vi.mocked(isGranted).mockReturnValue(false);
    controlGrantRequestMock.mockClear();
    invokeMock.mockResolvedValue({ authority: "coordination", writer_epoch: 5, tombstone: true });
    await dispatchAgentTodoNow(id);
    expect(controlGrantRequestMock).not.toHaveBeenCalled();
    expect(useStore.getState().todoList[0]).toMatchObject({ state: "pending", attempts: 0 });
  });

  it("coordination 禁止旧汇报写自报指令或起 Chat 回合", async () => {
    await seedItem();
    invokeMock.mockResolvedValue({ authority: "coordination", writer_epoch: 5, tombstone: true });
    await fireProgressReport("manual");
    expect(agentCommandMock).not.toHaveBeenCalled();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("摘要采集期间 cutover 后，迟到汇报不能起 Chat", async () => {
    // coding 关闭且仅手动汇报，避免自报等待。
    useStore.setState({ codingMode: false });
    await seedItem();
    let releaseDigest!: (digest: { kind: "not_a_repo" }) => void;
    taskRepoDigestMock.mockImplementationOnce(() => new Promise((resolve) => { releaseDigest = resolve; }));
    const report = fireProgressReport("manual");
    await vi.waitFor(() => expect(taskRepoDigestMock).toHaveBeenCalled());
    invokeMock.mockResolvedValue({ authority: "migrating", writer_epoch: 5, tombstone: true });
    releaseDigest({ kind: "not_a_repo" });
    await report;
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(getActiveQueueTurn()).toBeNull();
  });

  it("PR #223 Round-4 #19-TS: legacy(epoch=4) → coordination(epoch=5) → legacy(epoch=6) ABA 切换在 dispatchAgentTodoNow / fireTurn / fireProgressReport 全链路阻断旧 epoch 写入与副作用", async () => {
    // 1. dispatchAgentTodoNow: 入口读到 legacy(4)，markAgentTodoRunning 读到经过 coordination(5) 回切后的 legacy(6) → 零 markAgentTodoRunning、零 runAgent
    const id1 = await seedItem();
    let reads = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd !== "coordination_scheduling_authority") return undefined;
      reads += 1;
      if (reads === 1) return { authority: "legacy", writer_epoch: 4, tombstone: false };
      return { authority: "legacy", writer_epoch: 6, tombstone: false };
    });
    await dispatchAgentTodoNow(id1);
    expect(useStore.getState().todoList.find((t) => t.id === id1)).toMatchObject({
      state: "pending",
      attempts: 0,
    });
    expect(runAgentMock).not.toHaveBeenCalled();

    // 1b. dispatchAgentTodoNow no_grant 分支: controlGrantRequest 期间发生 legacy(4) → coordination(5) → legacy(6) → 不登记 pendingDispatch
    vi.mocked(isGranted).mockReturnValue(false);
    let releaseGrant!: (v: string) => void;
    controlGrantRequestMock.mockImplementationOnce(
      () => new Promise<string>((resolve) => { releaseGrant = resolve; }),
    );
    let currentAuth = { authority: "legacy", writer_epoch: 4, tombstone: false };
    invokeMock.mockImplementation(async (cmd) =>
      cmd === "coordination_scheduling_authority" ? currentAuth : undefined,
    );
    const pNoGrant = dispatchAgentTodoNow(id1);
    await vi.waitFor(() => expect(releaseGrant).toBeTypeOf("function"));
    currentAuth = { authority: "coordination", writer_epoch: 5, tombstone: true };
    currentAuth = { authority: "legacy", writer_epoch: 6, tombstone: false };
    releaseGrant("requested");
    await pNoGrant;
    expect(takePendingDispatch("pane_1")).toBeUndefined();
    expect(runAgentMock).not.toHaveBeenCalled();
    vi.mocked(isGranted).mockReturnValue(true);

    // 2. fireTurn: dispatchAgentTodoNow 与 markAgentTodoRunning 均在 legacy(4) 完成，fireTurn 内部复核时已 ABA 切到 legacy(6) → 零 runAgent 且不跨 epoch 回滚
    useStore.setState({ todoList: [] });
    const id2 = await seedItem();
    let reads2 = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd !== "coordination_scheduling_authority") return undefined;
      reads2 += 1;
      if (reads2 <= 2) return { authority: "legacy", writer_epoch: 4, tombstone: false };
      return { authority: "legacy", writer_epoch: 6, tombstone: false };
    });
    await dispatchAgentTodoNow(id2);
    expect(reads2).toBeGreaterThanOrEqual(3);
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(getActiveQueueTurn()).toBeNull();
    // rollbackTurn 带 expectedWriterEpoch=4 同样被 epoch=6 拒写，不跨代改写 store
    expect(useStore.getState().todoList.find((t) => t.id === id2)).toMatchObject({
      state: "running",
      attempts: 1,
    });

    // 3. fireProgressReport: 入口捕获 legacy(4)，自报前 ABA 切到 legacy(6) → 零 agentCommand、零 runAgent
    let reads3 = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd !== "coordination_scheduling_authority") return undefined;
      reads3 += 1;
      if (reads3 === 1) return { authority: "legacy", writer_epoch: 4, tombstone: false };
      return { authority: "legacy", writer_epoch: 6, tombstone: false };
    });
    await fireProgressReport("manual");
    expect(agentCommandMock).not.toHaveBeenCalled();
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(getActiveQueueTurn()).toBeNull();
  });

  it("P1-FE-3 (#19-TS): legacy(4) → coordination(5) → legacy(6) ABA 切换在 settleTurnOutcome / tryFirePerceiveTurn / maybeFireReflectTurn / reobserveAgentTodo 全路径阻断跨代写入与副作用", async () => {
    try {
    let currentAuth: { authority: string; writer_epoch: number; tombstone: boolean } = {
      authority: "legacy",
      writer_epoch: 4,
      tombstone: false,
    };
    const bindAuthority = () => {
      invokeMock.mockImplementation(async (cmd) =>
        cmd === "coordination_scheduling_authority" ? currentAuth : undefined,
      );
    };
    const switchABA = () => {
      currentAuth = { authority: "coordination", writer_epoch: 5, tombstone: true };
      currentAuth = { authority: "legacy", writer_epoch: 6, tombstone: false };
    };

    // 1a. settleTurnOutcome(dispatch + grantRequested): ABA 在 settle 前发生 → 不退 pending、不退 attempts、不登记 pendingDispatch
    bindAuthority();
    const idDispatchA = await seedItem();
    await dispatchAgentTodoNow(idDispatchA);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    noteQueueGrantRequested("pane_1");
    switchABA();
    await settleQueueTurn();
    expect(useStore.getState().todoList.find((t) => t.id === idDispatchA)).toMatchObject({
      state: "running",
      attempts: 1,
    });
    expect(takePendingDispatch("pane_1")).toBeUndefined();

    // 1b. settleTurnOutcome(dispatch + grantRequested): transition/refund 在 legacy(4) 完成，registerPendingDispatch 前发生 ABA → 不登记 pendingDispatch
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [] });
    runAgentMock.mockClear();
    currentAuth = { authority: "legacy", writer_epoch: 4, tombstone: false };
    bindAuthority();
    const idDispatchB = await seedItem();
    await dispatchAgentTodoNow(idDispatchB);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    noteQueueGrantRequested("pane_1");
    let settleReads = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd !== "coordination_scheduling_authority") return undefined;
      settleReads += 1;
      // 1=transitionAgentTodo("pending"), 2=refundAttempt, 3=requireLegacySchedulingWriter before registerPendingDispatch
      if (settleReads <= 2) return { authority: "legacy", writer_epoch: 4, tombstone: false };
      return { authority: "legacy", writer_epoch: 6, tombstone: false };
    });
    await settleQueueTurn();
    expect(useStore.getState().todoList.find((t) => t.id === idDispatchB)).toMatchObject({
      state: "pending",
      attempts: 0,
    });
    expect(takePendingDispatch("pane_1")).toBeUndefined();

    // 1c. settleTurnOutcome(perceive 无结论达 SENSING_STUCK_MAX): ABA 阻断 noteSensingStuck → failItem
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [] });
    runAgentMock.mockClear();
    currentAuth = { authority: "legacy", writer_epoch: 4, tombstone: false };
    bindAuthority();
    const idStuck = await seedItem({ state: "running", attempts: 1 });
    let fakeNow = 1_000_000;
    __setQueueClockForTests(() => fakeNow);
    for (let i = 0; i < SENSING_STUCK_MAX - 1; i++) {
      fakeNow += 60_000;
      firePerceiveTurn("pane_1");
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(i + 1));
      await settleQueueTurn();
    }
    expect(sensingStuckCount(idStuck)).toBe(SENSING_STUCK_MAX - 1);
    fakeNow += 60_000;
    firePerceiveTurn("pane_1");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(SENSING_STUCK_MAX));
    switchABA();
    await settleQueueTurn();
    expect(useStore.getState().todoList.find((t) => t.id === idStuck)?.state).toBe("running");

    // 1d. notifyPerceiveVerdict: perceive 在 legacy(4) 起跑，verdict 前 ABA → completed 与 failed 均被拒写
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [] });
    runAgentMock.mockClear();
    currentAuth = { authority: "legacy", writer_epoch: 4, tombstone: false };
    bindAuthority();
    const idVerdict = await seedItem({ state: "running", attempts: 1 });
    fakeNow += 60_000;
    firePerceiveTurn("pane_1");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    switchABA();
    await notifyPerceiveVerdict(idVerdict, "completed", "done");
    expect(useStore.getState().todoList.find((t) => t.id === idVerdict)?.state).toBe("running");
    await notifyPerceiveVerdict(idVerdict, "failed", "err");
    expect(useStore.getState().todoList.find((t) => t.id === idVerdict)?.state).toBe("running");
    await settleQueueTurn();

    // 2a. tryFirePerceiveTurn 经 dispatchAgentTodoNow(:1031) 透传 legacyWriterEpoch=4：fireTurn 复核前 ABA → 零 runAgent
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [] });
    runAgentMock.mockClear();
    currentAuth = { authority: "legacy", writer_epoch: 4, tombstone: false };
    bindAuthority();
    const idPerceiveDispatch = await seedItem();
    await handleQueueInteraction(busyEvt("pane_1", "ledger evidence"));
    let releaseDigest!: (v: { kind: "not_a_repo" }) => void;
    taskRepoDigestMock.mockImplementationOnce(
      () => new Promise((resolve) => { releaseDigest = resolve; }),
    );
    await dispatchAgentTodoNow(idPerceiveDispatch);
    await vi.waitFor(() => expect(releaseDigest).toBeTypeOf("function"));
    switchABA();
    releaseDigest({ kind: "not_a_repo" });
    await vi.waitFor(() => expect(getActiveQueueTurn()).toBeNull());
    expect(runAgentMock).not.toHaveBeenCalled();

    // 2b. 独立 firePerceiveTurn: fireTurn 入口先捕获 legacy(4)，fetchRepoDigest 期间 ABA → 零 runAgent
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [] });
    runAgentMock.mockClear();
    currentAuth = { authority: "legacy", writer_epoch: 4, tombstone: false };
    bindAuthority();
    await seedItem({ state: "running", attempts: 1 });
    let releaseDigest2!: (v: { kind: "not_a_repo" }) => void;
    taskRepoDigestMock.mockImplementationOnce(
      () => new Promise((resolve) => { releaseDigest2 = resolve; }),
    );
    fakeNow += 60_000;
    firePerceiveTurn("pane_1");
    await vi.waitFor(() => expect(releaseDigest2).toBeTypeOf("function"));
    switchABA();
    releaseDigest2({ kind: "not_a_repo" });
    await vi.waitFor(() => expect(getActiveQueueTurn()).toBeNull());
    expect(runAgentMock).not.toHaveBeenCalled();

    // 2c. rollbackWithEnvNote → noteEnvBlocked → failItem: 缺 apiKey 超窗时，入口捕获 legacy(4) 后 ABA → 阻断 env_blocked 落库
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [], llm: { ...useStore.getState().llm, apiKey: "" } });
    runAgentMock.mockClear();
    currentAuth = { authority: "legacy", writer_epoch: 4, tombstone: false };
    bindAuthority();
    const idEnvBlocked = await seedItem({ state: "running", attempts: 1 });
    let envNow = 10_000_000;
    __setQueueClockForTests(() => envNow);
    // 第一次触发记下 envBlockedSinceByItem 起点
    firePerceiveTurn("pane_1");
    await vi.waitFor(() => expect(getActiveQueueTurn()).toBeNull());
    // 推进超过 ENV_BLOCKED_WINDOW_MS，第二次触发入口读到 legacy(4)，随后 noteEnvBlocked → failItem 时已 ABA 切到 legacy(6)
    envNow += ENV_BLOCKED_WINDOW_MS + 1;
    let envReads = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd !== "coordination_scheduling_authority") return undefined;
      envReads += 1;
      if (envReads === 1) return { authority: "legacy", writer_epoch: 4, tombstone: false };
      return { authority: "legacy", writer_epoch: 6, tombstone: false };
    });
    firePerceiveTurn("pane_1");
    await vi.waitFor(() => expect(envReads).toBeGreaterThanOrEqual(2));
    await vi.waitFor(() => expect(getActiveQueueTurn()).toBeNull());
    expect(useStore.getState().todoList.find((t) => t.id === idEnvBlocked)?.state).toBe("running");
    useStore.setState({ llm: { ...useStore.getState().llm, apiKey: "k" } });
    __setQueueClockForTests(() => fakeNow);

    // 3a. maybeFireReflectTurn: perceive 在 legacy(4) 判定 failed 并登记 reflect(epoch=4)，settle 前 ABA → reflect 零 runAgent
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [] });
    runAgentMock.mockClear();
    currentAuth = { authority: "legacy", writer_epoch: 4, tombstone: false };
    bindAuthority();
    const idReflect = await seedItem({ state: "running", attempts: 1 });
    fakeNow += 60_000;
    firePerceiveTurn("pane_1");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    await notifyPerceiveVerdict(idReflect, "failed", "compile error");
    expect(useStore.getState().todoList.find((t) => t.id === idReflect)?.state).toBe("failed");
    expect(__pendingReflectForTests()).toEqual([idReflect]);
    switchABA();
    await settleQueueTurn();
    await vi.waitFor(() => expect(getActiveQueueTurn()).toBeNull());
    // 只有最初那 1 次 perceive runAgent，reflect 回合被 epoch=4 vs 6 阻断
    expect(runAgentMock).toHaveBeenCalledTimes(1);

    // 3b. notifyReflection (auto 模式): reflect 回合在 legacy(4) 起跑，回调前 ABA → 阻断 retryAgentTodo 与 autoRetriedAfterReflect
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [], commanderConfirmMode: "auto" });
    runAgentMock.mockClear();
    currentAuth = { authority: "legacy", writer_epoch: 4, tombstone: false };
    bindAuthority();
    const idReflectAuto = await seedItem({ state: "running", attempts: 1 });
    fakeNow += 60_000;
    firePerceiveTurn("pane_1");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    await notifyPerceiveVerdict(idReflectAuto, "failed", "test failed");
    await settleQueueTurn();
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("reflect"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    switchABA();
    await notifyReflection(idReflectAuto, "env_issue");
    const afterReflectAuto = useStore.getState().todoList.find((t) => t.id === idReflectAuto);
    expect(afterReflectAuto?.state).toBe("failed");
    expect(afterReflectAuto?.autoRetriedAfterReflect).toBeUndefined();
    await settleQueueTurn();

    // 4a. reobserveAgentTodo(缺钉): 入口捕获 legacy(4)，repinAgentTodoPane 时 ABA → 零 repin、零迁移、零 runAgent
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [], commanderConfirmMode: "ask" });
    runAgentMock.mockClear();
    currentAuth = { authority: "legacy", writer_epoch: 4, tombstone: false };
    bindAuthority();
    const idReobsUnpinned = (await useStore.getState().addAgentTodo({
      title: "重新观察无钉",
      brief: "b",
      target: { agentId: "kimi-code" },
    }))!;
    useStore.setState((s) => ({
      todoList: s.todoList.map((t) =>
        t.id === idReobsUnpinned
          ? { ...t, state: "failed" as const, failCause: "sensing_failed" as const }
          : t,
      ),
    }));
    let reobsReads1 = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd !== "coordination_scheduling_authority") return undefined;
      reobsReads1 += 1;
      if (reobsReads1 === 1) return { authority: "legacy", writer_epoch: 4, tombstone: false };
      return { authority: "legacy", writer_epoch: 6, tombstone: false };
    });
    await reobserveAgentTodo(idReobsUnpinned);
    expect(useStore.getState().todoList.find((t) => t.id === idReobsUnpinned)).toMatchObject({
      state: "failed",
      failCause: "sensing_failed",
      target: { agentId: "kimi-code" },
    });
    expect(runAgentMock).not.toHaveBeenCalled();

    // 4b. reobserveAgentTodo(已钉): transition 在 legacy(4) 完成后，firePerceiveTurn 复核前 ABA → 零 runAgent
    __resetHandoffDispatchForTests();
    useStore.setState({ todoList: [] });
    runAgentMock.mockClear();
    currentAuth = { authority: "legacy", writer_epoch: 4, tombstone: false };
    bindAuthority();
    const idReobsPinned = await seedItem({ state: "failed", failCause: "sensing_failed" });
    let reobsReads2 = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd !== "coordination_scheduling_authority") return undefined;
      reobsReads2 += 1;
      // 1=reobserve entry, 2=transitionAgentTodo("running"), 3=fireTurn before runAgent
      if (reobsReads2 <= 2) return { authority: "legacy", writer_epoch: 4, tombstone: false };
      return { authority: "legacy", writer_epoch: 6, tombstone: false };
    });
    await reobserveAgentTodo(idReobsPinned);
    await vi.waitFor(() => expect(getActiveQueueTurn()).toBeNull());
    expect(runAgentMock).not.toHaveBeenCalled();
    } finally {
      __setQueueClockForTests(null);
      useStore.setState({
        commanderConfirmMode: "ask",
        llm: { ...useStore.getState().llm, apiKey: "k" },
      });
    }
  });
});

describe("下游消费台账(2026-09-22 spec §5,Task 7):询问抑制 + 派发读账", () => {
  beforeEach(() => {
    __resetHandoffDispatchForTests(); // 连带清台账
    __resetTimingAskForTests();
    runAgentMock.mockReset();
    runAgentMock.mockResolvedValue("started");
    toastErrorMock.mockClear();
    toastWarningMock.mockClear();
    vi.mocked(listRunningAgents).mockReturnValue([]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent("pane_1") : undefined));
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT });
    useStore.setState({
      todoList: [], codingMode: true, llmStreaming: false,
      llm: { ...useStore.getState().llm, apiKey: "k" },
      agentTarget: null, pendingAgentTargetNote: null,
    });
  });

  it("doing 抑制:感知判定 in_progress 后,sweep 不再发起时机询问", async () => {
    const id = await seedItem();
    // 非空 excerpt 喂台账(空串不记)—— 边沿 → maybeObserveOrAsk → 感知回合。
    await handleQueueInteraction(busyEvt("pane_1", "drafting the change"));
    await handleQueueInteraction(idleEvt("pane_1", "edit applied"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1)); // 感知回合
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("队列感知");
    await notifyPerceiveVerdict(id, "in_progress");
    await settleQueueTurn(); // 感知 settle → sweep:doing 抑制,不再起询问回合
    await Promise.resolve();
    expect(runAgentMock).toHaveBeenCalledTimes(1);
  });

  it("doing 抑制在下一个 busy→idle 边沿解除:清账后感知回合重判(fix round 1,spec §5.1/§5.3)", async () => {
    // 回归:边沿清理块此前只清 observeDoneAt 不清 observedByItem,而 doing
    // 抑制排在感知分支之前 —— TTL(10min)内新边沿永不重判,一次误判
    // doing 会把询问与手动派发同时压住 10 分钟。
    vi.useFakeTimers();
    try {
      const id = await seedItem();
      await handleQueueInteraction(busyEvt("pane_1", "drafting the change"));
      await handleQueueInteraction(idleEvt("pane_1", "edit applied"));
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1)); // 感知回合
      await notifyPerceiveVerdict(id, "in_progress");
      await settleQueueTurn(); // doing 抑制:sweep 不问
      expect(runAgentMock).toHaveBeenCalledTimes(1);
      // 新一轮忙碌+空闲:边沿清掉 doing 结论与已观察标记;30s 感知防抖
      // 窗口内不起火(PERCEIVE_MIN_INTERVAL_MS)。
      await handleQueueInteraction(busyEvt("pane_1", "continuing edits"));
      await handleQueueInteraction(idleEvt("pane_1", "more edits applied"));
      expect(runAgentMock).toHaveBeenCalledTimes(1);
      // 越过防抖后下一个边沿:doing 已清 → 感知回合重判起火。
      await vi.advanceTimersByTimeAsync(31_000);
      await handleQueueInteraction(busyEvt("pane_1", "final pass"));
      await handleQueueInteraction(idleEvt("pane_1", "wrapped up"));
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
      expect(runAgentMock.mock.calls[1]![0].userText).toContain("队列感知");
    } finally {
      vi.useRealTimers();
    }
  });

  it("感知后 unrelated:sweep 照常发起时机询问(做的是别的事,任务确实还等着)", async () => {
    const id = await seedItem();
    await handleQueueInteraction(busyEvt("pane_1", "drafting the change"));
    await handleQueueInteraction(idleEvt("pane_1", "edit applied"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    await notifyPerceiveVerdict(id, "unrelated");
    await settleQueueTurn();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    expect(runAgentMock.mock.calls[1]![0].userText).toContain("待执行确认");
  });

  it("派发读账:感知判定 in_progress → 派发被拦 toast,条目保持 pending 不发回合", async () => {
    const id = await seedItem();
    // 先做一轮感知并判定 in_progress(原 doing 语义)。
    await handleQueueInteraction(busyEvt("pane_1", "drafting the change"));
    await handleQueueInteraction(idleEvt("pane_1", "edit applied"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    await notifyPerceiveVerdict(id, "in_progress");
    await settleQueueTurn();
    await dispatchAgentTodoNow(id);
    expect(toastWarningMock).toHaveBeenCalledWith("目标 agent 正在执行该任务,无需重复派发");
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    expect(runAgentMock).toHaveBeenCalledTimes(1); // 没有派发回合
  });

  it("派发兜底:未观察 + 台账有证据 → 先感知(挂延迟队列),settle 后 drain 自动派发", async () => {
    // 台账经 busy/idle 事件喂入;条目在边沿之后才 add(observeDoneAt 未落,
    // 边沿时还没有 pending 条目,不会触发感知)。
    await handleQueueInteraction(busyEvt("pane_1", "refactoring module"));
    await handleQueueInteraction(idleEvt("pane_1", "refactor done"));
    const id = await seedItem();
    await dispatchAgentTodoNow(id);
    // 不起 dispatch 回合而是 perceive 回合;条目不动、attempts 不烧。
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("队列感知");
    expect(getActiveQueueTurn()?.phase).toBe("perceive");
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    expect(useStore.getState().todoList[0]!.attempts).toBe(0);
    // 感知 settle:drain 重走完整闸序 → 自动起 dispatch 回合。
    await settleQueueTurn();
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    expect(runAgentMock.mock.calls[1]![0].userText).toContain("队列任务派发");
    expect(useStore.getState().todoList[0]!.state).toBe("running");
  });

  it("settle drain 撞占位重登记 deferred:同一 settle 内不重复 toast(2026-10-10 round 2 review Minor #4)", async () => {
    const infoSpy = vi.spyOn(toast, "info");
    try {
      const id = await seedItem();
      useStore.setState({ llmStreaming: true });
      await dispatchAgentTodoNow(id); // busy → 登记 deferred + toast 一次
      expect(infoSpy).toHaveBeenCalledTimes(1);
      expect(infoSpy).toHaveBeenLastCalledWith("当前有对话回合在进行,将在回合结束后自动派发");
      // settle drain 撞 streaming 重登记:理由相同,不再重复 toast。
      await settleQueueTurn();
      expect(infoSpy).toHaveBeenCalledTimes(1);
      useStore.setState({ llmStreaming: false });
      await settleQueueTurn(); // drain 真正派发
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
      expect(infoSpy).toHaveBeenCalledTimes(1); // 全程只有首次登记那一次
    } finally {
      infoSpy.mockRestore();
    }
  });
});

describe("commander:auto 直派 + reflect phase(2026-09-25,spec §4/§6,Task 7)", () => {
  beforeEach(() => {
    __resetHandoffDispatchForTests(); // 连带清台账与 reflect 登记队列
    __resetTimingAskForTests();
    runAgentMock.mockReset();
    runAgentMock.mockResolvedValue("started");
    controlGrantRequestMock.mockReset();
    controlGrantRequestMock.mockResolvedValue("emitted");
    toastErrorMock.mockClear();
    toastWarningMock.mockClear();
    vi.mocked(isGranted).mockReturnValue(true);
    vi.mocked(listRunningAgents).mockReturnValue([]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent("pane_1") : undefined));
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT });
    useStore.setState({
      todoList: [], codingMode: true, llmStreaming: false,
      llm: { ...useStore.getState().llm, apiKey: "k" },
      agentTarget: null, pendingAgentTargetNote: null,
      // 消费判定一律 === "auto"(migrate 无 union clamp),逐用例复位默认 ask。
      commanderConfirmMode: "ask",
    });
  });

  /** 驱动条目走到 reflect 回合在途(需 fake timers):dispatch(wroteOk)
   *  → settle → 5s 直验 perceive → failed(登记反思)→ settle 起火 reflect。
   *  expectedCalls:reflect 回合起跑后的 runAgent 总调用数 —— 占位
   *  (activeTurn)先于 runAgent 调用若干微任务落定,计数断言必须等
   *  runAgent 真被调,只等 phase 会抢跑。 */
  const driveToReflectTurn = async (id: string, expectedCalls: number) => {
    await dispatchAgentTodoNow(id);
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
    noteQueueToolCall("terminal_write", true);
    await settleQueueTurn();
    await vi.advanceTimersByTimeAsync(VERIFY_SETTLE_DELAY_MS + 100);
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    await notifyPerceiveVerdict(id, "failed", "测试红");
    await settleQueueTurn();
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("reflect"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(expectedCalls));
  };

  it("auto 模式:busy→idle 边沿直派(不发时机询问),闸序不变", async () => {
    useStore.setState({ commanderConfirmMode: "auto" });
    const id = await seedItem();
    await handleQueueInteraction(busyEvt("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalled());
    // 直派:userText 是派发 prompt 而非「现在执行吗」询问。
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("队列任务派发");
    expect(runAgentMock.mock.calls[0]![0].userText).not.toContain("待执行确认");
    expect(useStore.getState().todoList[0]!.state).toBe("running");
    expect(getActiveQueueTurn()).toMatchObject({ itemId: id, phase: "dispatch" });
  });

  it("ask 模式回归:边沿仍发时机询问(默认值不漂移),不直派", async () => {
    // beforeEach 已复位 commanderConfirmMode: "ask";同上边沿 → 询问。
    await seedItem();
    await handleQueueInteraction(busyEvt("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("待执行确认");
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
  });

  it("perceive failed → settle 后起 reflect 回合;reflect 落账;ask 模式不自动重试", async () => {
    vi.useFakeTimers();
    try {
      const id = await seedItem();
      await dispatchAgentTodoNow(id);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
      noteQueueToolCall("terminal_write", true);
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(VERIFY_SETTLE_DELAY_MS + 100);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "failed", "测试红");
      // failed 结论到达时 perceive 回合仍占 activeTurn —— 不当场起火,只登记。
      expect(runAgentMock).toHaveBeenCalledTimes(2);
      expect(getActiveQueueTurn()?.phase).toBe("perceive");
      // settle 收尾(drain 之前)取出登记起火 reflect。
      await settleQueueTurn();
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("reflect"));
      // 占位先于 runAgent 调用落定(微任务窗口),等真调用再断言。
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(3));
      const prompt = runAgentMock.mock.calls[2]![0].userText as string;
      expect(prompt).toContain("队列任务反思");
      expect(prompt).toContain('item_id: "task_ref_1"');
      expect(runAgentMock.mock.calls[2]![0].queueItemIds).toEqual([id]);
      expect(prompt).toContain("测试红"); // failReason 进归因 prompt
      expect(useStore.getState().todoList[0]!.state).toBe("failed");
      // reflect 落库是 queueMutations(Task 5)的职责,这里手动模拟落库。
      expect(useStore.getState().todoList[0]!.reflection).toBeUndefined();
      await useStore.getState().setAgentTodoReflection(id, {
        cause: "agent_blocked", suggestion: "补充上下文再派", ts: Date.now(),
      });
      expect(useStore.getState().todoList[0]!.reflection?.cause).toBe("agent_blocked");
      // ask 模式:引擎钩子受理(回合在途)但不自动重试,条目保持 failed。
      await notifyReflection(id, "agent_blocked");
      expect(useStore.getState().todoList[0]!.state).toBe("failed");
      await settleQueueTurn(); // 收尾
      await vi.advanceTimersByTimeAsync(1000);
      expect(runAgentMock).toHaveBeenCalledTimes(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it("同一 perceive 回合两个 running 条目均报 failed:settle 逐个起火 reflect(FIFO,2026-10-10 review Minor #1)", async () => {
    vi.useFakeTimers();
    try {
      const id1 = await seedItem({ title: "任务一" });
      const id2 = await seedItem({ title: "任务二" });
      await useStore.getState().markAgentTodoRunning(id1, "pane_1");
      await useStore.getState().markAgentTodoRunning(id2, "pane_1");
      firePerceiveTurn("pane_1");
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
      await notifyPerceiveVerdict(id1, "failed", "红一");
      await notifyPerceiveVerdict(id2, "failed", "红二");
      // 后到的 verdict 不再覆盖先到的登记:两条都入队(FIFO 去重)。
      expect(__pendingReflectForTests()).toEqual([id1, id2]);
      // settle:activeTurn 互斥 → 先入队的先起火,另一条挂回队列尾。
      await settleQueueTurn();
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("reflect"));
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
      expect(getActiveQueueTurn()?.itemId).toBe(id1);
      expect(runAgentMock.mock.calls[1]![0].userText).toContain("任务一");
      expect(__pendingReflectForTests()).toEqual([id2]);
      // 第一个 reflect 回合 settle 后,第二个条目照常起火(不丢)。
      await settleQueueTurn();
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(3));
      expect(getActiveQueueTurn()?.phase).toBe("reflect");
      expect(getActiveQueueTurn()?.itemId).toBe(id2);
      expect(runAgentMock.mock.calls[2]![0].userText).toContain("任务二");
      expect(__pendingReflectForTests()).toEqual([]);
      await settleQueueTurn(); // 收尾
    } finally {
      vi.useRealTimers();
    }
  });

  it("settle 时 llmStreaming 仍 true:reflect 登记拒收挂回,下个 settle 重评起火(2026-09-25 发版 review Minor-1)", async () => {
    vi.useFakeTimers();
    try {
      const id = await seedItem();
      await dispatchAgentTodoNow(id);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
      noteQueueToolCall("terminal_write", true);
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(VERIFY_SETTLE_DELAY_MS + 100);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "failed", "测试红");
      // settle 超时路径的模拟:chat_finished 未达,挂起回合仍在 streaming。
      useStore.setState({ llmStreaming: true });
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(1000);
      // 闸拒 → 不起火,但登记挂回(不丢)。
      expect(runAgentMock).toHaveBeenCalledTimes(2);
      expect(getActiveQueueTurn()).toBeNull();
      expect(__pendingReflectForTests()).toEqual([id]);
      // 流式结束后的下个 settle:登记重评,reflect 照常起火。
      useStore.setState({ llmStreaming: false });
      await settleQueueTurn();
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("reflect"));
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(3));
      expect(runAgentMock.mock.calls[2]![0].userText).toContain("队列任务反思");
      expect(__pendingReflectForTests()).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("永久不适格(条目已删除):reflect 登记丢弃不挂回,不留死登记(2026-09-25 发版 review R2)", async () => {
    vi.useFakeTimers();
    try {
      const id = await seedItem();
      await dispatchAgentTodoNow(id);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
      noteQueueToolCall("terminal_write", true);
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(VERIFY_SETTLE_DELAY_MS + 100);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "failed", "测试红");
      // 瞬态占用下登记挂回,然后用户在下一 settle 前删掉条目。
      useStore.setState({ llmStreaming: true });
      await settleQueueTurn();
      expect(__pendingReflectForTests()).toEqual([id]);
      useStore.setState({ llmStreaming: false });
      await useStore.getState().removeAgentTodo(id);
      // 永久不适格(ineligible)→ 登记丢弃,不挂回、不起火。
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(1000);
      expect(runAgentMock).toHaveBeenCalledTimes(2);
      expect(__pendingReflectForTests()).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("auto 模式:reflect 落账(agent_blocked)→ 自动重试一次,重派 prompt 带「上次失败归因」", async () => {
    vi.useFakeTimers();
    try {
      useStore.setState({ commanderConfirmMode: "auto" });
      const id = await seedItem();
      await driveToReflectTurn(id, 3); // dispatch + perceive + reflect
      // 落账(手动模拟 Task 5 落库)→ 引擎钩子:retry 回 pending + 单发标记,
      // reflect 回合自己占着 activeTurn → 登记延迟派发,不当场起火。
      await useStore.getState().setAgentTodoReflection(id, {
        cause: "agent_blocked", suggestion: "补充上下文再派", ts: Date.now(),
      });
      await notifyReflection(id, "agent_blocked");
      const it1 = useStore.getState().todoList[0]!;
      expect(it1.state).toBe("pending");
      expect(it1.attempts).toBe(0); // retry 清零
      expect(it1.autoRetriedAfterReflect).toBe(true); // 单发上限标记
      expect(it1.reflection?.cause).toBe("agent_blocked"); // retry 保留归因
      expect(runAgentMock).toHaveBeenCalledTimes(3);
      // 越过派发冷却窗(perceive 起燃点记过账),settle 后 drain 起 dispatch 回合。
      await vi.advanceTimersByTimeAsync(DISPATCH_COOLDOWN_MS + 100);
      await settleQueueTurn();
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(4));
      const prompt = runAgentMock.mock.calls[3]![0].userText as string;
      expect(prompt).toContain("队列任务派发");
      expect(prompt).toContain("上次失败归因");
      expect(prompt).toContain("agent_blocked");
      expect(useStore.getState().todoList[0]!.state).toBe("running");
      await settleQueueTurn(); // 收尾
    } finally {
      vi.useRealTimers();
    }
  });

  it("auto 模式:二次失败不再自动重试(单发上限);task_unclear 不自动重试", async () => {
    vi.useFakeTimers();
    try {
      useStore.setState({ commanderConfirmMode: "auto" });
      vi.mocked(getRunningAgent).mockImplementation((p) =>
        p === "pane_1" || p === "pane_2" ? idleAgent(p) : undefined);
      const id = await seedItem();
      // 第一次失败 → 反思 → 自动重试(dispatch #2)。
      await driveToReflectTurn(id, 3);
      await useStore.getState().setAgentTodoReflection(id, {
        cause: "agent_blocked", suggestion: "s1", ts: Date.now(),
      });
      await notifyReflection(id, "agent_blocked");
      await vi.advanceTimersByTimeAsync(DISPATCH_COOLDOWN_MS + 100);
      await settleQueueTurn();
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(4));
      // 第二次失败链路:再走到 reflect 回合在途。
      // 2026-10-10 感知底座:perceive 有 30s 防抖(PERCEIVE_MIN_INTERVAL_MS,
      // 原 observe 口径)—— 距上一轮感知仅 ~15s,5s 直验被防抖吞掉(一次性
      // 定时器),等 2 分钟 reconcile 兜底到点起火。
      noteQueueToolCall("terminal_write", true);
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(DISPATCHED_RECONCILE_MS + 100);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "failed", "又红");
      await settleQueueTurn();
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("reflect"));
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(6)); // dispatch*2 + perceive*2 + reflect*2
      // 单发标记已在(autoRetriedAfterReflect 跨 failed 保留):不再自动重试。
      await useStore.getState().setAgentTodoReflection(id, {
        cause: "agent_blocked", suggestion: "s2", ts: Date.now(),
      });
      await notifyReflection(id, "agent_blocked");
      expect(useStore.getState().todoList.find((t) => t.id === id)!.state).toBe("failed");
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(1000);
      expect(runAgentMock).toHaveBeenCalledTimes(6); // 无新派发回合
      // task_unclear:缺信息,自动重试只会再失败 —— 不置标记不 retry。
      const id2 = await seedItem({ title: "乙", target: { agentId: "kimi-code", paneId: "pane_2" } });
      await driveToReflectTurn(id2, 9);
      await useStore.getState().setAgentTodoReflection(id2, {
        cause: "task_unclear", suggestion: "缺验收口径", ts: Date.now(),
      });
      await notifyReflection(id2, "task_unclear");
      const it2 = useStore.getState().todoList.find((t) => t.id === id2)!;
      expect(it2.state).toBe("failed");
      expect(it2.autoRetriedAfterReflect).toBeUndefined();
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(1000);
      // id2 没有自动重派的 dispatch 回合(它的首次派发是 drive 进去的,
      // 此后「乙」标题的派发 prompt 不得再出现)。
      const id2DispatchCalls = runAgentMock.mock.calls.filter(
        (c) =>
          (c[0].userText as string).includes("队列任务派发") &&
          (c[0].userText as string).includes("乙"),
      );
      expect(id2DispatchCalls).toHaveLength(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("agent_exited 归位/failed 不触发 reflect;paneId 缺失(unpin)不起 reflect", async () => {
    vi.useFakeTimers();
    try {
      // (a) agent_exited 路径的 failItem(达上限):目标已死,无可归因 ——
      // 不登记不起火。
      const id = await seedItem({ attempts: MAX_ATTEMPTS - 1 });
      await useStore.getState().markAgentTodoRunning(id, "pane_1");
      await handleQueueInteraction({ kind: "agent_exited", tab_id: "pane_1", agent_id: "kimi-code", excerpt: "", options: [] });
      expect(useStore.getState().todoList[0]!.state).toBe("failed");
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(1000);
      expect(runAgentMock).not.toHaveBeenCalled();
      // (b) perceive failed 登记了反思,但 settle 前实例指针已被 unpin(死 pane
      // 修复不变量)—— 无屏可读,归因必成空转,起火闸拒。
      await useStore.getState().removeAgentTodo(id);
      const id2 = await seedItem({ title: "乙" });
      await dispatchAgentTodoNow(id2);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("dispatch"));
      noteQueueToolCall("terminal_write", true);
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(VERIFY_SETTLE_DELAY_MS + 100);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id2, "failed", "测试红");
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) =>
          t.id === id2 ? { ...t, target: { agentId: t.target.agentId } } : t),
      }));
      await settleQueueTurn();
      await vi.advanceTimersByTimeAsync(1000);
      expect(runAgentMock).toHaveBeenCalledTimes(2); // 只有 dispatch + perceive
      expect(getActiveQueueTurn()).toBeNull();
      expect(useStore.getState().todoList[0]!.state).toBe("failed");
    } finally {
      vi.useRealTimers();
    }
  });
});


// ---- 接管 adopt(2026-09-26,spec 2026-09-26-todo-adopt-realtime-design.md §4/§6)----
// pending → running 的第二条路径:kaya 没派发,但观测到目标 pane 在忙,
// 认领并接管验收生命周期。不烧 attempts;agentId 兜底只认「恰好一个运行
// 实例且在忙」;退出归位对 adopted 条目不 +1。
describe("handoffDispatch 接管 adopt(2026-09-26)", () => {
  const busyAgent = (paneId: string, agentId = "kimi-code") => ({
    paneId, agentId, displayName: "Kimi Code", instanceId: "Kimi Code #1",
    instanceNumber: 1,
    state: "running" as const, excerpt: "", excerptSticky: false, options: [], seq: 1,
  });
  const waitingEvt = (paneId: string): TuiInteractionPayload =>
    ({ kind: "waiting", tab_id: paneId, agent_id: "kimi-code", excerpt: "", options: [] });

  beforeEach(() => {
    __resetHandoffDispatchForTests();
    __resetTimingAskForTests();
    runAgentMock.mockReset();
    runAgentMock.mockResolvedValue("started");
    controlGrantRequestMock.mockReset();
    controlGrantRequestMock.mockResolvedValue("emitted");
    toastErrorMock.mockClear();
    toastWarningMock.mockClear();
    vi.mocked(isGranted).mockReturnValue(true);
    vi.mocked(getRunningAgent).mockReturnValue(undefined);
    vi.mocked(listRunningAgents).mockReturnValue([]);
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT });
    useStore.setState({
      todoList: [], codingMode: true, llmStreaming: false,
      llm: { ...useStore.getState().llm, apiKey: "k" },
      agentTarget: null, pendingAgentTargetNote: null,
      commanderConfirmMode: "ask",
    });
  });

  it("busy 边沿:钉 pane 的 pending 条目被接管(running,attempts 不变,adoptedFrom=pane),不发任何回合", async () => {
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? busyAgent(p) : undefined));
    vi.mocked(listRunningAgents).mockReturnValue([busyAgent("pane_1")]);
    const id = await seedItem(); // target pane_1
    await handleQueueInteraction(busyEvt("pane_1"));
    const item = useStore.getState().todoList[0]!;
    expect(item).toMatchObject({
      id, state: "running", attempts: 0,
      adopted: true, adoptedFrom: "pane",
      target: { agentId: "kimi-code", paneId: "pane_1" },
    });
    expect(item.adoptedAt).toBeGreaterThan(0);
    expect(runAgentMock).not.toHaveBeenCalled(); // 接管不起回合,验收等 idle
  });

  it("busy 边沿:无钉条目按 agentId 兜底接管(恰好一个运行实例且在忙),回填 paneId", async () => {
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? busyAgent(p) : undefined));
    vi.mocked(listRunningAgents).mockReturnValue([busyAgent("pane_1")]);
    await seedItem({ target: { agentId: "kimi-code" } }); // 不钉 pane
    await handleQueueInteraction(busyEvt("pane_1"));
    const item = useStore.getState().todoList[0]!;
    expect(item).toMatchObject({
      state: "running", attempts: 0,
      adopted: true, adoptedFrom: "agent_fallback",
      target: { agentId: "kimi-code", paneId: "pane_1" },
    });
  });

  it("busy 边沿:agentId 多实例 = 有歧义,不接管(留 pending)", async () => {
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? busyAgent(p) : undefined));
    vi.mocked(listRunningAgents).mockReturnValue([busyAgent("pane_1"), idleAgent("pane_2")]);
    await seedItem({ target: { agentId: "kimi-code" } }); // 不钉 pane,两个实例
    await handleQueueInteraction(busyEvt("pane_1"));
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
  });

  it("busy 边沿:钉 pane 但注册表显示是别家 agent(T4 同款核对)→ fail-closed 不接管", async () => {
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? busyAgent(p, "codex") : undefined));
    vi.mocked(listRunningAgents).mockReturnValue([busyAgent("pane_1", "codex")]);
    await seedItem(); // kimi-code @ pane_1
    await handleQueueInteraction(busyEvt("pane_1")); // 事件 agent_id 是 kimi-code,但注册表说 pane_1 是 codex
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
  });

  it("waiting 不接管(只认 busy);pane 不在注册表也不接管", async () => {
    // waiting:注册表 waiting 态 + waiting 事件,电平不动、状态不符。
    vi.mocked(getRunningAgent).mockImplementation((p) =>
      p === "pane_1" ? { ...busyAgent(p), state: "waiting" as const } : undefined);
    await seedItem();
    await handleQueueInteraction(waitingEvt("pane_1"));
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    // pane 无注册表记录(无白名单前台 agent):busy 事件也不接管。
    vi.mocked(getRunningAgent).mockReturnValue(undefined);
    await handleQueueInteraction(busyEvt("pane_1"));
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
  });

  it("闭环:接管后 agent 干完(busy→idle)自动触发验收回合,无需手动派发", async () => {
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? busyAgent(p) : undefined));
    vi.mocked(listRunningAgents).mockReturnValue([busyAgent("pane_1")]);
    await seedItem();
    await handleQueueInteraction(busyEvt("pane_1"));
    expect(useStore.getState().todoList[0]!.state).toBe("running");
    expect(runAgentMock).not.toHaveBeenCalled();
    // agent 完工转 idle:既有 running 验收路径自动起火。
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent(p) : undefined));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(getActiveQueueTurn()?.phase).toBe("perceive");
    await settleQueueTurn(); // 收尾,防在途回合泄漏
  });

  it("接管即挂验收兜底:pane 持续忙时 reconcile 不白烧,转 idle 后兜底收口验收", async () => {
    vi.useFakeTimers();
    try {
      vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? busyAgent(p) : undefined));
      vi.mocked(listRunningAgents).mockReturnValue([busyAgent("pane_1")]);
      await seedItem();
      await handleQueueInteraction(busyEvt("pane_1"));
      // 接管后 pane 一直忙、再无新事件:reconcile 到点复查仍忙 → 不发不烧、重挂。
      await vi.advanceTimersByTimeAsync(DISPATCHED_RECONCILE_MS + 100);
      expect(runAgentMock).not.toHaveBeenCalled();
      expect(useStore.getState().todoList[0]!.state).toBe("running");
      // 之后 pane 转 idle(事件流外):下一轮 reconcile 到点收口验收。
      vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent(p) : undefined));
      await vi.advanceTimersByTimeAsync(DISPATCHED_RECONCILE_MS + 100);
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
      expect(getActiveQueueTurn()?.phase).toBe("perceive");
      await settleQueueTurn();
    } finally {
      vi.useRealTimers();
    }
  });

  it("adopted 条目退出归位不烧 attempts(保留 adopted 可免费再接管);对照:派发条目归位 +1", async () => {
    vi.mocked(getRunningAgent).mockImplementation((p) =>
      p === "pane_1" || p === "pane_2" ? busyAgent(p) : undefined);
    vi.mocked(listRunningAgents).mockReturnValue([busyAgent("pane_1"), busyAgent("pane_2")]);
    const adopted = await seedItem({ title: "接管" }); // pane_1
    const dispatched = await seedItem({ title: "派发", target: { agentId: "codex", paneId: "pane_2" } });
    await handleQueueInteraction(busyEvt("pane_1")); // 接管第一条
    expect(useStore.getState().todoList.find((t) => t.id === adopted)!.state).toBe("running");
    await useStore.getState().markAgentTodoRunning(dispatched, "pane_2"); // 第二条真派发(attempts 1)
    await handleQueueInteraction({ kind: "agent_exited", tab_id: "pane_1", agent_id: "kimi-code", excerpt: "", options: [] });
    await normalizeTodoListOnAgentExit("pane_2");
    const q = useStore.getState().todoList;
    expect(q.find((t) => t.id === adopted)!).toMatchObject({
      state: "pending", attempts: 0, adopted: true,
    });
    expect(q.find((t) => t.id === dispatched)!).toMatchObject({ state: "pending", attempts: 2 });
  });
});

// ---- perceive 统一感知回合(2026-10-10 感知底座 spec §3.2/§3.3/§4,Task 4)----
// verify/observe 合并为 perceive;受理闸按条目状态路由;uncertain 挂内存态
// sensingStuck(注入时钟,时序三反模式 §1:阈值由时钟推导,无绝对墙钟);
// 环境阻断超窗 → failed(env_blocked);旧的验收次数硬上限废止。
describe("perceive 统一感知回合(2026-10-10)", () => {
  beforeEach(() => {
    __resetHandoffDispatchForTests();
    __resetTimingAskForTests();
    runAgentMock.mockReset();
    runAgentMock.mockResolvedValue("started");
    controlGrantRequestMock.mockReset();
    controlGrantRequestMock.mockResolvedValue("emitted");
    toastErrorMock.mockClear();
    toastWarningMock.mockClear();
    vi.mocked(isGranted).mockReturnValue(true);
    vi.mocked(getRunningAgent).mockReturnValue(undefined);
    vi.mocked(listRunningAgents).mockReturnValue([]);
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT });
    useStore.setState({
      todoList: [], codingMode: true, llmStreaming: false,
      llm: { ...useStore.getState().llm, apiKey: "k" },
      agentTarget: null, pendingAgentTargetNote: null,
    });
  });

  it("running 条目 completed → done 留痕(不删除),evidence 落条目", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    await notifyPerceiveVerdict(id, "completed", "测试全绿", "git log 新增 2 个 commit");
    await settleQueueTurn();
    const item = useStore.getState().todoList.find((t) => t.id === id)!;
    expect(item.state).toBe("done");
    expect(item.evidence).toBe("git log 新增 2 个 commit");
    expect(item.completedAt).toBeGreaterThan(0);
  });

  it("git 摘要带 branch:perceive prompt 注入分支行(2026-10-10 round 2 review Minor #1)", async () => {
    taskRepoDigestMock.mockResolvedValueOnce({
      kind: "ok", branch: "main", digest: "$ git log --oneline -8\nabc1234 init",
    });
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    const prompt = runAgentMock.mock.calls[0]![0].userText as string;
    expect(prompt).toContain("分支:main"); // branch 行进 prompt(Rust 侧已 scrub)
    expect(prompt).toContain("$ git log --oneline -8");
    await settleQueueTurn();
  });

  it("感知短引用与原 ID 按同一批次顺序绑定，不随采集窗口内队列改序", async () => {
    const first = "z-task";
    const second = "0733ef50-8261-4723-8829-22c3f8321637";
    await seedItem({ id: first, title: "第一项" });
    await seedItem({ id: second, title: "第二项" });
    let releaseDigest!: (value: { kind: "not_a_repo" }) => void;
    taskRepoDigestMock.mockImplementationOnce(() => new Promise((resolve) => { releaseDigest = resolve; }));
    firePerceiveTurn("pane_1");
    await vi.waitFor(() => expect(releaseDigest).toBeTypeOf("function"));
    useStore.setState((s) => ({ todoList: [...s.todoList].reverse() }));
    releaseDigest({ kind: "not_a_repo" });
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    const turn = runAgentMock.mock.calls[0]![0];
    expect(turn.queueItemIds).toEqual([first, second]);
    expect(turn.userText).toMatch(/task_ref_1[^\n]*第一项/);
    expect(turn.userText).toMatch(/task_ref_2[^\n]*第二项/);
    expect(turn.userText).not.toContain(second);
    await settleQueueTurn();
  });

  it("running 条目 failed → failed(agent_failed),reflect 登记", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    await notifyPerceiveVerdict(id, "failed", "登录仍 404");
    expect(useStore.getState().todoList[0]!.state).toBe("failed");
    expect(useStore.getState().todoList[0]!.failCause).toBe("agent_failed");
    expect(__pendingReflectForTests()).toEqual([id]);
    await settleQueueTurn();
  });

  it("uncertain 累计 SENSING_STUCK_MAX 次 → failed(sensing_failed);注入时钟无墙钟", async () => {
    let now = 1_000_000;
    __setQueueClockForTests(() => now);
    try {
      const id = await seedItem();
      await useStore.getState().markAgentTodoRunning(id, "pane_1");
      for (let round = 0; round < SENSING_STUCK_MAX; round++) {
        now += 60_000; // 每轮 1 分钟,窗口内
        vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
        await handleQueueInteraction(idleEvt("pane_1"));
        await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
        await notifyPerceiveVerdict(id, "uncertain", "证据不足");
        await settleQueueTurn();
      }
      const item = useStore.getState().todoList[0]!;
      expect(item.state).toBe("failed");
      expect(item.failCause).toBe("sensing_failed");
      expect(item.failReason).toContain(String(SENSING_STUCK_MAX));
    } finally {
      __setQueueClockForTests(null);
    }
  });

  it("stuck 窗口超时(30min 首个 stuck 起)→ sensing_failed,即使不满 5 次", async () => {
    let now = 1_000_000;
    __setQueueClockForTests(() => now);
    try {
      const id = await seedItem();
      await useStore.getState().markAgentTodoRunning(id, "pane_1");
      vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
      await handleQueueInteraction(idleEvt("pane_1"));
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "uncertain", "证据不足");
      await settleQueueTurn();
      now += 31 * 60_000; // 超 SENSING_STUCK_WINDOW_MS
      await handleQueueInteraction(idleEvt("pane_1"));
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "uncertain", "仍不足");
      const item = useStore.getState().todoList[0]!;
      expect(item.failCause).toBe("sensing_failed");
    } finally {
      __setQueueClockForTests(null);
    }
  });

  it("busy→idle 新证据清 stuck 计数(新一轮感知)", async () => {
    let now = 1_000_000;
    __setQueueClockForTests(() => now);
    try {
      const id = await seedItem();
      await useStore.getState().markAgentTodoRunning(id, "pane_1");
      vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
      await handleQueueInteraction(idleEvt("pane_1"));
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "uncertain", "证据不足");
      await settleQueueTurn();
      expect(sensingStuckCount(id)).toBe(1);
      await handleQueueInteraction(busyEvt("pane_1", "编译中"));
      await handleQueueInteraction(idleEvt("pane_1", "编译完成"));
      expect(sensingStuckCount(id)).toBe(0); // 边沿清计数(回合照常起)
      await settleQueueTurn(); // 收尾(边沿起的感知回合),防泄漏到下一用例
    } finally {
      __setQueueClockForTests(null);
    }
  });

  it("pending 条目 completed → done(观察核销留痕);in_progress 落账抑制;unrelated 落账不抑制", async () => {
    const done = await seedItem();
    const doing = await seedItem();
    const unr = await seedItem();
    vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
    // 台账有证据才能起火(与旧观察口径一致)
    await handleQueueInteraction(busyEvt("pane_1", "改登录页"));
    await handleQueueInteraction(idleEvt("pane_1", "完成"));
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    await notifyPerceiveVerdict(done, "completed", "已完成", "屏尾全绿");
    await notifyPerceiveVerdict(doing, "in_progress", "正在做");
    await notifyPerceiveVerdict(unr, "unrelated", "在做别的");
    await settleQueueTurn();
    const list = useStore.getState().todoList;
    expect(list.find((t) => t.id === done)!.state).toBe("done");
    expect(list.find((t) => t.id === doing)!.state).toBe("pending");
    expect(__observedForTests(doing)).toBe("doing"); // in_progress → 原 doing 语义
    expect(__observedForTests(unr)).toBe("unrelated");
  });

  it("迟到/回合外 verdict 一律忽略;pending 条目 failed 忽略(无执行无从失败)", async () => {
    const id = await seedItem();
    await notifyPerceiveVerdict(id, "completed"); // 无回合在途
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
    await handleQueueInteraction(busyEvt("pane_1", "x"));
    await handleQueueInteraction(idleEvt("pane_1"));
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    await notifyPerceiveVerdict(id, "failed", "失败"); // pending 条目 failed 忽略
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    await settleQueueTurn();
  });

  it("reobserveAgentTodo:sensing_failed → running + 清 stuck + 立即 perceive", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await useStore.getState().transitionAgentTodo(id, "failed", "感知不明", "sensing_failed");
    vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
    await reobserveAgentTodo(id);
    expect(useStore.getState().todoList[0]!.state).toBe("running");
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    await settleQueueTurn();
  });

  it("reobserveAgentTodo:钉已失效 + 唯一运行实例 → 回填钉 + 迁移 running + perceive 起火(final review Finding 1)", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await useStore.getState().transitionAgentTodo(id, "failed", "感知不明", "sensing_failed");
    // 目标 pane 退出:unpinAgentTodoPane 清掉非 running 条目的钉 —— fix 前
    // 直接迁移 running 即成无钉僵尸(感知永不覆盖、无兜底)。
    await useStore.getState().unpinAgentTodoPane("pane_1");
    expect(useStore.getState().todoList[0]!.target.paneId).toBeUndefined();
    vi.mocked(listRunningAgents).mockReturnValue([idleAgent("pane_9")]);
    vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_9"));
    await reobserveAgentTodo(id);
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("running");
    expect(item.target.paneId).toBe("pane_9"); // 新实例钉已回填
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    await settleQueueTurn();
  });

  it("reobserveAgentTodo:钉已失效 + 无可用实例 → toast + 不迁移(条目仍 failed)", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await useStore.getState().transitionAgentTodo(id, "failed", "感知不明", "sensing_failed");
    await useStore.getState().unpinAgentTodoPane("pane_1");
    vi.mocked(listRunningAgents).mockReturnValue([]); // 无可用实例
    await reobserveAgentTodo(id);
    expect(toastWarningMock).toHaveBeenCalled();
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("failed");
    expect(item.target.paneId).toBeUndefined();
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(getActiveQueueTurn()).toBeNull();
  });

  it("env_blocked:perceive 回合连续被环境闸(无 apiKey)超 30min → failed(env_blocked)", async () => {
    let now = 1_000_000;
    __setQueueClockForTests(() => now);
    try {
      // 环境闸:无 key 且非内置 provider(默认 provider 可能是内置,
      // 必须显式非内置才进 apiKey 闸 —— 同「apiKey 闸静默回滚」用例)。
      useStore.setState((s) => ({ llm: { ...s.llm, apiKey: "", provider: "openai-compatible" } }));
      const id = await seedItem();
      await useStore.getState().markAgentTodoRunning(id, "pane_1");
      vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
      await handleQueueInteraction(idleEvt("pane_1")); // 第一次阻断:记起点,不 failed
      await vi.waitFor(() => expect(runAgentMock).not.toHaveBeenCalled());
      // 等第一次 fireTurn 链走完全部环境闸并释放占位 —— 否则第二次事件
      // 会被占位(activeTurn)吞掉,env_blocked 第二次记账永不发生。
      await vi.waitFor(() => expect(getActiveQueueTurn()).toBeNull());
      expect(useStore.getState().todoList[0]!.state).toBe("running");
      now += 31 * 60_000;
      await handleQueueInteraction(idleEvt("pane_1")); // 超窗 → failed(env_blocked)
      await vi.waitFor(() =>
        expect(useStore.getState().todoList[0]!.failCause).toBe("env_blocked"),
      );
    } finally {
      __setQueueClockForTests(null);
    }
  });

  it("stuck 清零对 running 条目生效:settle 后无关 store 变更清掉 observeDoneAt,busy→idle 边沿仍清 stuck(fix round 1,评审 Important #1)", async () => {
    let now = 1_000_000;
    __setQueueClockForTests(() => now);
    try {
      const id = await seedItem();
      await useStore.getState().markAgentTodoRunning(id, "pane_1");
      vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
      await handleQueueInteraction(idleEvt("pane_1"));
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "uncertain", "证据不足");
      await settleQueueTurn();
      expect(sensingStuckCount(id)).toBe(1);
      // 无关 store 变更:模块级订阅会把非 pending 条目的 observeDoneAt
      // 条目清掉 —— fix 前边沿块因此被门挡下,running 条目的 stuck 永不
      // 清零,推进中的任务会被 sensing_failed 误杀。
      useStore.setState({ llmStreaming: false });
      await handleQueueInteraction(busyEvt("pane_1", "编译中"));
      await handleQueueInteraction(idleEvt("pane_1", "编译完成"));
      expect(sensingStuckCount(id)).toBe(0);
      await settleQueueTurn(); // 收尾
    } finally {
      __setQueueClockForTests(null);
    }
  });

  it("env_blocked 计时在回合真发出后复位:阻断 → 成功回合 → 再阻断不复用旧起点(fix round 1,评审 Important #2)", async () => {
    let now = 1_000_000;
    __setQueueClockForTests(() => now);
    try {
      useStore.setState((s) => ({ llm: { ...s.llm, apiKey: "", provider: "openai-compatible" } }));
      const id = await seedItem();
      await useStore.getState().markAgentTodoRunning(id, "pane_1");
      vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
      // t0 阻断:记起点。
      await handleQueueInteraction(idleEvt("pane_1"));
      await vi.waitFor(() => expect(getActiveQueueTurn()).toBeNull());
      // t0+1min 补齐 key:感知回合真发出 → env 计时清零。
      useStore.setState((s) => ({ llm: { ...s.llm, apiKey: "k" } }));
      now += 60_000;
      await handleQueueInteraction(idleEvt("pane_1"));
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "in_progress", "仍在做");
      await settleQueueTurn();
      expect(useStore.getState().todoList[0]!.state).toBe("running");
      // t0+31min key 又被删掉:若复用 t0 旧起点会立即超窗误 failed ——
      // 本段阻断的连续时长是 0,必须只记新起点。
      useStore.setState((s) => ({ llm: { ...s.llm, apiKey: "" } }));
      now += 30 * 60_000;
      await handleQueueInteraction(idleEvt("pane_1"));
      await vi.waitFor(() => expect(getActiveQueueTurn()).toBeNull());
      expect(useStore.getState().todoList[0]!.state).toBe("running");
      expect(useStore.getState().todoList[0]!.failCause).toBeUndefined();
      // 新起点起算超窗后才 failed(env_blocked)。
      now += 31 * 60_000;
      await handleQueueInteraction(idleEvt("pane_1"));
      await vi.waitFor(() =>
        expect(useStore.getState().todoList[0]!.failCause).toBe("env_blocked"),
      );
    } finally {
      __setQueueClockForTests(null);
    }
  });

  it("reobserveAgentTodo:30s 防抖窗口内也立即起火(用户显式动作豁免防抖,fix round 1,评审 Minor #3)", async () => {
    let now = 1_000_000;
    __setQueueClockForTests(() => now);
    try {
      const id = await seedItem();
      await useStore.getState().markAgentTodoRunning(id, "pane_1");
      vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
      // 先起一轮 perceive(记下 lastPerceiveAt),uncertain 收尾。
      await handleQueueInteraction(idleEvt("pane_1"));
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await notifyPerceiveVerdict(id, "uncertain", "证据不足");
      await settleQueueTurn();
      // 同一时刻(防抖窗口内)判 sensing_failed 并立即「重新观察」:
      // 无防抖豁免时 firePerceiveTurn 被吞,条目回 running 后无触发点。
      await useStore.getState().transitionAgentTodo(id, "failed", "感知不明", "sensing_failed");
      await reobserveAgentTodo(id);
      expect(useStore.getState().todoList[0]!.state).toBe("running");
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
      await settleQueueTurn();
    } finally {
      __setQueueClockForTests(null);
    }
  });
});

// ---- report 汇报回合(2026-10-10,spec §6,Task 6)----
// 三入口:TodoDock 手动按钮 / coding 关闭边沿 / 授权批准补跑;自报
// (terminal_write)只覆盖 coding 开且已授权的 pane,未授权弹卡登记退化
// 只读;mustReply: true;收尾对覆盖 pane 触发 perceive(§4.1 触发③)。
describe("report 汇报回合(2026-10-10,spec §6)", () => {
  beforeEach(() => {
    __resetHandoffDispatchForTests();
    __resetTimingAskForTests();
    runAgentMock.mockReset();
    runAgentMock.mockResolvedValue("started");
    agentCommandMock.mockReset();
    controlGrantRequestMock.mockReset();
    controlGrantRequestMock.mockResolvedValue("emitted");
    toastErrorMock.mockClear();
    toastWarningMock.mockClear();
    vi.mocked(isGranted).mockReturnValue(true);
    vi.mocked(listRunningAgents).mockReturnValue([]);
    vi.mocked(getRunningAgent).mockImplementation((p) => (p === "pane_1" ? idleAgent(p) : undefined));
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT });
    useStore.setState({
      todoList: [], codingMode: true, llmStreaming: false,
      llm: { ...useStore.getState().llm, apiKey: "k" },
      agentTarget: null, pendingAgentTargetNote: null,
    });
  });

  it("手动汇总:coding 开 + 已授权 → 先 agentCommand 自报,idle 后起来汇报回合(mustReply)", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
    const p = fireProgressReport("manual");
    await vi.waitFor(() => expect(agentCommandMock).toHaveBeenCalledWith(
      "pane_1", expect.stringContaining("汇报"), "kimi-code",
    ));
    // 自报落屏(idle)后汇报回合起跑(自报等待有 1s 引导,放宽等待窗口)。
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"), { timeout: 5000 });
    await p;
    expect(runAgentMock).toHaveBeenCalledWith(expect.objectContaining({ mustReply: true }));
    await settleQueueTurn();
    // 汇报回合收尾触发 perceive(spec §4.1 触发③)。
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    await settleQueueTurn();
  });

  it("未授权 → 弹授权卡登记 pendingReport,本轮退化只读汇总(不阻断)", async () => {
    vi.mocked(isGranted).mockReturnValue(false);
    controlGrantRequestMock.mockResolvedValue("emitted");
    await seedItem();
    const p = fireProgressReport("manual");
    await vi.waitFor(() => expect(controlGrantRequestMock).toHaveBeenCalledWith("pane_1"));
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"));
    expect(agentCommandMock).not.toHaveBeenCalled();
    await p;
    await settleQueueTurn();
    // 批准后分流:takePendingReport 取出并重跑汇总(这次已授权 → 自报)。
    expect(takePendingReport("pane_1")).toBe(true);
    expect(takePendingReport("pane_1")).toBe(false); // 取出即清
  });

  it("coding 关闭边沿(prev true → curr false)且有 pending/running 条目 → 触发一次汇报", async () => {
    await seedItem();
    useStore.setState({ codingMode: true });
    await vi.waitFor(() => expect(true).toBe(true)); // 让订阅见到 prev=true
    useStore.setState({ codingMode: false });
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"));
    expect(agentCommandMock).not.toHaveBeenCalled(); // coding 关:只读汇总
    await settleQueueTurn();
  });

  it("coding 边沿 + 回合在飞 → defer(入队等空),settle 后补发", async () => {
    await seedItem();
    useStore.setState({ codingMode: true, llmStreaming: true });
    useStore.setState({ codingMode: false });
    expect(runAgentMock).not.toHaveBeenCalled();
    useStore.setState({ llmStreaming: false });
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"));
    await settleQueueTurn();
  });

  it("无 pending/running 条目:手动触发 toast 提示,边沿触发静默", async () => {
    const infoSpy = vi.spyOn(toast, "info");
    await fireProgressReport("manual");
    expect(infoSpy).toHaveBeenCalledWith("当前没有待执行或执行中的队列任务");
    expect(runAgentMock).not.toHaveBeenCalled();
    infoSpy.mockRestore();
  });

  it("全部条目无钉(实例已退出被 unpin):manual 触发 toast 提示,自动触发保持静默(2026-10-10 review Minor #2)", async () => {
    const infoSpy = vi.spyOn(toast, "info");
    try {
      await seedItem({ target: { agentId: "kimi-code", paneId: undefined } });
      // manual:sections 为空但条目非空 → 给用户反馈,不起回合。
      await fireProgressReport("manual");
      expect(infoSpy).toHaveBeenCalledWith("没有可汇总的运行中实例(目标 agent 均已退出)");
      expect(runAgentMock).not.toHaveBeenCalled();
      expect(getActiveQueueTurn()).toBeNull();
      // 自动触发(coding-off 边沿同入口):同条件保持静默空转。
      infoSpy.mockClear();
      await fireProgressReport("coding_off");
      expect(infoSpy).not.toHaveBeenCalled();
      expect(runAgentMock).not.toHaveBeenCalled();
    } finally {
      infoSpy.mockRestore();
    }
  });

  it("授权卡未决策时 pane 退出:pendingReport 登记连带清(2026-10-10 round 2 review Important #1-b)", async () => {
    vi.mocked(isGranted).mockReturnValue(false);
    await seedItem();
    const p = fireProgressReport("manual");
    await vi.waitFor(() => expect(controlGrantRequestMock).toHaveBeenCalledWith("pane_1"));
    await p;
    // pane 退出(卡片仍未决策)→ 登记连带清;此后同 tab 无关授权卡被
    // 批准,takePendingReport 不再命中,不会误补跑汇总回合。
    await normalizeTodoListOnAgentExit("pane_1");
    expect(takePendingReport("pane_1")).toBe(false);
    await settleQueueTurn(); // 汇报回合收尾
  });

  it("授权卡未决策时条目全部离场:pendingReport 登记由订阅连带清(2026-10-10 round 2 review Important #1-c)", async () => {
    vi.mocked(isGranted).mockReturnValue(false);
    const id = await seedItem();
    const p = fireProgressReport("manual");
    await vi.waitFor(() => expect(controlGrantRequestMock).toHaveBeenCalledWith("pane_1"));
    await p;
    // 卡片未决策,用户删掉该 pane 最后的 pending/running 条目 → 模块级
    // 订阅连带清登记;后续无关批准不再误消费。
    await useStore.getState().removeAgentTodo(id);
    expect(takePendingReport("pane_1")).toBe(false);
    await settleQueueTurn(); // 汇报回合收尾
  });

  it("defer 期间 coding 重新打开:丢弃登记不起火(2026-10-10 round 2 review Minor #3)", async () => {
    await seedItem();
    useStore.setState({ codingMode: true, llmStreaming: true });
    await vi.waitFor(() => expect(true).toBe(true)); // 让边沿订阅见到 prev=true
    useStore.setState({ codingMode: false }); // 边沿触发,但 busy → 登记 defer
    expect(runAgentMock).not.toHaveBeenCalled();
    // defer 等待期间用户重新打开 coding → 「coding 关 → 只读汇总」语义
    // 已失效;安静时刻丢弃登记,不起火(否则会把自报写进 agent)。
    useStore.setState({ codingMode: true });
    useStore.setState({ llmStreaming: false });
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(getActiveQueueTurn()).toBeNull();
  });

  it("授权卡在 report 回合在飞期间批准:settle 尾部促评即补跑 grant_resume(coding 开也起火,自报写通)(2026-10-10 round 3 review I-1 + M-2)", async () => {
    useStore.setState({ commanderConfirmMode: "ask" }); // 防 sweep 询问干扰,显式钉住
    vi.mocked(isGranted).mockReturnValue(false);
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    // 第一次手动汇总:未授权 → 弹卡登记 pendingReport,本轮退化只读汇总。
    const p1 = fireProgressReport("manual");
    await vi.waitFor(() => expect(controlGrantRequestMock).toHaveBeenCalledWith("pane_1"));
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"));
    await p1;
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    // 卡片在 report 回合在飞期间被批准(controlGrants 批准分流的最常见
    // 时机):消费登记 → grant_resume 撞 activeTurn → defer(携带 trigger)。
    expect(takePendingReport("pane_1")).toBe(true);
    void fireProgressReport("grant_resume");
    // codingMode 开是 grant_resume 的正常语义 —— I-1 修复前会被 defer
    // 消费点的 codingMode 复查误杀(登记已消费,无补救)。
    expect(useStore.getState().codingMode).toBe(true);
    // 批准生效:refire 的自报走 terminal_write 直写路径。
    vi.mocked(isGranted).mockReturnValue(true);
    // report settle 触发 perceive;perceive settle 后【不再有任何 store
    // 变更】—— M-2 的 settle 尾部促评当场补跑 grant_resume。
    await settleQueueTurn();
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    await settleQueueTurn();
    await vi.waitFor(() => expect(agentCommandMock).toHaveBeenCalledWith(
      "pane_1", expect.stringContaining("汇报"), "kimi-code",
    ));
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"), { timeout: 5000 });
    // 调用序:#1 初次只读汇总、#2 report settle 触发的 perceive、#3 补跑的
    // grant_resume 汇报(mustReply)。
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(3));
    expect(runAgentMock.mock.calls[2]![0].mustReply).toBe(true);
    await settleQueueTurn(); // 收尾
  });

  it("deferred grant_resume 在「评估消费 → 占位」窗口被时机询问抢先:re-defer 后 quiet 补跑(2026-10-10 round 4 review I-1)", async () => {
    useStore.setState({ commanderConfirmMode: "ask" });
    vi.mocked(isGranted).mockReturnValue(false);
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    // 另一 pane 时机成熟的 pending 条目(ask 模式、台账空 → 直接询问)。
    await seedItem({ title: "待问", target: { agentId: "kimi-code", paneId: "pane_2" } });
    vi.mocked(getRunningAgent).mockImplementation((p) =>
      p === "pane_1" || p === "pane_2" ? idleAgent(p) : undefined);
    // 初次汇总:未授权 → 弹卡登记 + 只读 report 回合在飞。
    const p1 = fireProgressReport("manual");
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"));
    await p1;
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    // 回合在飞期间批准 → grant_resume 撞 activeTurn → defer。
    expect(takePendingReport("pane_1")).toBe(true);
    void fireProgressReport("grant_resume");
    vi.mocked(isGranted).mockReturnValue(true);
    // 自此 runAgent 模拟真实行为:入口同步置 llmStreaming —— 时机询问
    // 等普通 host 回合正是这样在「消费 → 占位」窗口里抢先的。
    runAgentMock.mockImplementation(async () => {
      useStore.setState({ llmStreaming: true });
      return "started";
    });
    // report settle → perceive(runAgent 置 streaming)。
    await settleQueueTurn();
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("perceive"));
    // 等 perceive 的 runAgent 真被调(占位先于调用若干微任务落定),
    // 否则下面的「止 streaming」会被迟到的 mock 置位盖掉。
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    // perceive 回合收口(chat_finished 等价:先止 streaming 再 settle)。
    useStore.setState({ llmStreaming: false });
    // 这个 settle 内:sweep 先起时机询问 —— 但其 runAgent 在动态 import
    // 微任务后才置 streaming,促评此刻看到 quiet → 消费登记 refire;
    // refire 的自报/采集 await 窗口内询问回合置 streaming →
    // fireReportTurn busy-abort。修前:已消费的 defer 静默丢失;修后:
    // re-defer,quiet 后补跑。
    await settleQueueTurn();
    await vi.waitFor(() =>
      expect(runAgentMock.mock.calls.some(
        (c) => (c[0].userText as string).includes("待执行确认"),
      )).toBe(true));
    // 询问回合未收口(streaming 仍 true):refire 链在自报落屏等待(~1s)
    // 后抵达 fireReportTurn,busy-abort 并把登记 re-defer 挂回 —— 等这个
    // 挂回发生(修前:登记静默丢失,此处永不到来)。
    await vi.waitFor(() => expect(agentCommandMock).toHaveBeenCalled());
    await vi.waitFor(() => expect(__reportDeferredForTests()).toBe("grant_resume"), { timeout: 5000 });
    expect(getActiveQueueTurn()?.phase).not.toBe("report");
    // 询问回合收口 → 订阅唤醒促评 → grant_resume 补跑成功。
    useStore.setState({ llmStreaming: false });
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"), { timeout: 5000 });
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(4));
    expect(runAgentMock.mock.calls[3]![0].mustReply).toBe(true);
    // 时序:时机询问(#3)先于补跑汇报(#4)。
    expect(runAgentMock.mock.calls[2]![0].userText).toContain("待执行确认");
    await settleQueueTurn(); // 收尾
  });

  it("defer 归并:grant_resume 覆盖 coding_off,coding 重开后照常起火(2026-10-10 round 4 review M-1)", async () => {
    await seedItem();
    useStore.setState({ codingMode: true, llmStreaming: true });
    await vi.waitFor(() => expect(true).toBe(true)); // 让边沿订阅见到 prev=true
    useStore.setState({ codingMode: false }); // 边沿 → coding_off defer
    expect(runAgentMock).not.toHaveBeenCalled();
    // 授权批准分流到来:grant_resume 撞 busy → 覆盖 coding_off 登记
    // (语义更强:用户刚批了卡;且免 codingMode 复查)。
    void fireProgressReport("grant_resume");
    useStore.setState({ codingMode: true }); // 用户重开 coding
    // quiet → grant_resume 照常起火(若登记仍是 coding_off 会被复查丢弃)。
    useStore.setState({ llmStreaming: false });
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"), { timeout: 5000 });
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(runAgentMock.mock.calls[0]![0].mustReply).toBe(true);
    await settleQueueTurn(); // 收尾
  });

  it("弹卡 IPC 窗口内条目全离场:不再登记 pendingReport(2026-10-10 round 4 review M-4)", async () => {
    vi.mocked(isGranted).mockReturnValue(false);
    const id = await seedItem();
    controlGrantRequestMock.mockImplementationOnce(async () => {
      await useStore.getState().removeAgentTodo(id); // IPC 窗口内用户删掉条目
      return "emitted";
    });
    await fireProgressReport("manual");
    // await 后复查:该 pane 已无 pending/running 条目 → 不登记,
    // 后续无关批准不会误消费。
    expect(takePendingReport("pane_1")).toBe(false);
    await settleQueueTurn(); // 汇报回合(items 快照仍在,回合照常)收尾
  });

  it("fireReportTurn:占位后 runAgent 返回 busy → 非 manual 重新登记并当场补跑,manual 不登记(2026-10-10 round 5 Minor #1)", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1"); // 防 settle 的 sweep 询问干扰
    // manual:占位后 busy → 不登记(静默放弃,用户自己会再点)。
    runAgentMock.mockResolvedValueOnce("busy");
    await fireProgressReport("manual");
    expect(__reportDeferredForTests()).toBeNull();
    expect(getActiveQueueTurn()).toBeNull(); // 占位已释放
    // 非 manual(grant_resume):重新登记;此处无真实竞争(streaming/
    // activeTurn 均空)→ releasePlaceholder 后的 microtask 自评
    // (round 6 M-1)当场消费登记补跑,无需后续 store 变更。
    runAgentMock.mockResolvedValueOnce("busy");
    await fireProgressReport("grant_resume");
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"), { timeout: 5000 });
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(3));
    expect(runAgentMock.mock.calls[2]![0].mustReply).toBe(true);
    await settleQueueTurn(); // 收尾
  });

  it("convBusy 变体:runAgent 内部复位 streaming 后返回 busy → microtask 自评当场补跑(2026-10-10 round 6 M-1)", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1"); // 防 settle 的 sweep 询问干扰
    // 模拟 llm.ts convBusy 分支(store streaming 本就为 false —— 竞争的
    // 是同 conv 的 Rust 侧回合,非 store 标记):runAgent 内部自行复位
    // streaming 再返回 "busy"。该 store 变更早于 defer 的订阅注册,且
    // 竞争回合已死、不会再有 chat_finished。
    runAgentMock.mockImplementationOnce(async () => {
      useStore.getState().setLLMStreaming(false);
      return "busy";
    });
    await fireProgressReport("grant_resume");
    // 无需任何后续 store 变更:releasePlaceholder 后的 microtask 自评
    // 当场补跑(修前:登记挂到下一次无关 store 变更,此处永不到来;
    // re-defer 登记可能已被自评当场消费,不断言中间态)。
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"), { timeout: 5000 });
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    expect(runAgentMock.mock.calls[1]![0].mustReply).toBe(true);
    await settleQueueTurn(); // 收尾
  });

  it("自报写入的 busy 边沿不误接管 pending 条目;idle 解除后下个 busy 正常 adopt(2026-10-10 round 7 review I-3)", async () => {
    await seedItem(); // pending @ pane_1
    const busyInfo = (p: string) => ({ ...idleAgent(p), state: "running" as const });
    // coding 开 + 已授权 → 自报直写(写入前登记 adopt 抑制)。
    const p = fireProgressReport("manual");
    await vi.waitFor(() => expect(agentCommandMock).toHaveBeenCalledWith(
      "pane_1", expect.stringContaining("汇报"), "kimi-code",
    ));
    // 自报让 agent 翻 busy:此边沿不得把 pending 条目 adopt 成 running
    // (修前:adopt → 退出时机询问池,后续 perceive stuck 累积误杀)。
    vi.mocked(getRunningAgent).mockImplementation((q) => (q === "pane_1" ? busyInfo(q) : undefined));
    await handleQueueInteraction(busyEvt("pane_1", "reporting progress"));
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    // idle 边沿(自报落屏)→ 抑制解除;再 busy → 正常 adopt 恢复。
    vi.mocked(getRunningAgent).mockImplementation((q) => (q === "pane_1" ? idleAgent(q) : undefined));
    await handleQueueInteraction(idleEvt("pane_1", "report done"));
    vi.mocked(getRunningAgent).mockImplementation((q) => (q === "pane_1" ? busyInfo(q) : undefined));
    await handleQueueInteraction(busyEvt("pane_1", "doing the task"));
    expect(useStore.getState().todoList[0]!.state).toBe("running");
    // 恢复 idle,让 waitSelfReportSettled 轮询收口(否则 await p 挂到 30s 超时)。
    vi.mocked(getRunningAgent).mockImplementation((q) => (q === "pane_1" ? idleAgent(q) : undefined));
    await p;
    await settleQueueTurn(); // 汇报回合收尾
  });

  it("自报窗口内 create 入口不 adopt(留 pending);idle 解除后正常 adopt(2026-10-10 round 8 review I-1)", async () => {
    await seedItem(); // pending @ pane_1,让汇总回合真正起跑
    const busyInfo = (p: string) => ({ ...idleAgent(p), state: "running" as const });
    // 自报直写 → 登记抑制。
    const p = fireProgressReport("manual");
    await vi.waitFor(() => expect(agentCommandMock).toHaveBeenCalledWith(
      "pane_1", expect.stringContaining("汇报"), "kimi-code",
    ));
    // agent 忙 + 抑制窗口内:create(queueMutations:124 直达的共享入口
    // maybeAdoptAgentTodo)不得 adopt —— 修前绕过了 busy 边沿循环的抑制。
    vi.mocked(getRunningAgent).mockImplementation((q) => (q === "pane_1" ? busyInfo(q) : undefined));
    const id1 = await seedItem({ title: "窗口内创建" });
    expect(await maybeAdoptAgentTodo(useStore.getState().todoList.find((t) => t.id === id1)!)).toBe(false);
    expect(useStore.getState().todoList.find((t) => t.id === id1)!.state).toBe("pending");
    // idle 解除抑制;同 pane 再尝试 → 正常 adopt。
    vi.mocked(getRunningAgent).mockImplementation((q) => (q === "pane_1" ? idleAgent(q) : undefined));
    await handleQueueInteraction(idleEvt("pane_1", "report done"));
    vi.mocked(getRunningAgent).mockImplementation((q) => (q === "pane_1" ? busyInfo(q) : undefined));
    const id2 = await seedItem({ title: "解除后创建" });
    expect(await maybeAdoptAgentTodo(useStore.getState().todoList.find((t) => t.id === id2)!)).toBe(true);
    expect(useStore.getState().todoList.find((t) => t.id === id2)!.state).toBe("running");
    // 恢复 idle 让 waitSelfReportSettled 收口。
    vi.mocked(getRunningAgent).mockImplementation((q) => (q === "pane_1" ? idleAgent(q) : undefined));
    await p;
    await settleQueueTurn(); // 汇报回合收尾
  });

  it("在飞守卫:自报 IPC 挂起期间第二次 manual 不重复写自报指令;结束后可再触发(2026-10-10 round 9 Minor #1)", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    const infoSpy = vi.spyOn(toast, "info");
    try {
      // 自报写入 IPC 挂起(第一次触发进入「占位之前」的在飞窗口)。
      let release!: () => void;
      agentCommandMock.mockImplementationOnce(
        () => new Promise<void>((r) => { release = r; }),
      );
      const p1 = fireProgressReport("manual");
      await vi.waitFor(() => expect(agentCommandMock).toHaveBeenCalledTimes(1));
      // 窗口内第二次 manual:不重复写自报指令,toast 与「手动 busy」同口径。
      await fireProgressReport("manual");
      expect(agentCommandMock).toHaveBeenCalledTimes(1);
      expect(infoSpy).toHaveBeenCalledWith("当前有对话回合在进行,稍后再点汇总进展");
      // 放行第一次:完整走完,汇报回合起跑。
      release();
      await p1;
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"));
      await settleQueueTurn(); // 汇报回合收尾(顺带起火 perceive)
      await settleQueueTurn(); // perceive 收尾
      // 第一次彻底结束后可再次触发(自报再次写入)。
      await fireProgressReport("manual");
      await vi.waitFor(() => expect(agentCommandMock).toHaveBeenCalledTimes(2));
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"), { timeout: 5000 });
      await settleQueueTurn(); // 收尾
    } finally {
      infoSpy.mockRestore();
    }
  });

  it("runAgent rethrow:占位释放不泄漏,引擎不停摆;终态口径不登记(2026-10-10 round 11 review I-1)", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    // llm.ts 成文契约:建会话失败 runAgent rethrow(非返回 "failed")。
    runAgentMock.mockRejectedValueOnce(new Error("llmNewConversation failed"));
    await fireProgressReport("grant_resume");
    // 占位已释放:引擎不停摆(修前 activeTurn 永久泄漏,所有入口停摆)。
    expect(getActiveQueueTurn()).toBeNull();
    // rethrow = 终态,与 outcome "failed" 同口径:不登记 defer。
    expect(__reportDeferredForTests()).toBeNull();
    // 后续触发照常起火(自报写入 + 汇报回合)。
    await fireProgressReport("manual");
    await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"), { timeout: 5000 });
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2));
    await settleQueueTurn(); // 收尾
    await settleQueueTurn(); // 顺带 perceive 收尾
  });

  it("busy-abort refire 的在飞窗口内 manual 仍被守卫挡回(2026-10-10 round 10 review Important #1)", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    const infoSpy = vi.spyOn(toast, "info");
    try {
      // #1:占位后 runAgent 返回 busy(convBusy 变体:内部复位 streaming)
      // → re-defer + microtask 自评 → refire(#2)当场起跑。
      runAgentMock.mockImplementationOnce(async () => {
        useStore.getState().setLLMStreaming(false);
        return "busy";
      });
      // #1 的自报立即完成;#2 的自报挂起,制造「refire 在飞窗口」。
      let release!: () => void;
      agentCommandMock
        .mockImplementationOnce(() => Promise.resolve(undefined))
        .mockImplementationOnce(() => new Promise<void>((r) => { release = r; }));
      await fireProgressReport("grant_resume");
      // microtask 自评已链式跑起 refire;等 #2 写自报。#1 的 finally 此刻
      // 已执行 —— 布尔版会把 #2 刚置的守卫清掉(本测试在布尔版下变红)。
      await vi.waitFor(() => expect(agentCommandMock).toHaveBeenCalledTimes(2));
      // #2 在飞窗口内第三次 manual:必须仍被 toast 挡回,不得第三次写自报。
      await fireProgressReport("manual");
      expect(agentCommandMock).toHaveBeenCalledTimes(2);
      expect(infoSpy).toHaveBeenCalledWith("当前有对话回合在进行,稍后再点汇总进展");
      // 放行 #2,汇报回合照常起跑。
      release();
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"), { timeout: 5000 });
      await settleQueueTurn(); // 收尾
      await settleQueueTurn(); // 顺带 perceive 收尾
    } finally {
      infoSpy.mockRestore();
    }
  });

  it("fireReportTurn busy 分支:采集窗口内 activeTurn 被 perceive 抢占时,manual 触发 busy toast 不再静默 dead-click(2026-10-11 发版 review)", async () => {
    const id = await seedItem();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    const infoSpy = vi.spyOn(toast, "info");
    try {
      // git 摘要采集 IPC 挂起:制造「入口闸已过、fireReportTurn 占位前」
      // 的 await 窗口。先 mockClear:本 describe 的 beforeEach 不重置
      // taskRepoDigestMock,历史调用记录会让 toHaveBeenCalled 立即通过。
      let releaseDigest!: (v: { kind: string }) => void;
      taskRepoDigestMock.mockClear();
      taskRepoDigestMock.mockImplementationOnce(
        () => new Promise((r) => { releaseDigest = r; }),
      );
      const p = fireProgressReport("manual");
      await vi.waitFor(() => expect(taskRepoDigestMock).toHaveBeenCalledTimes(1), { timeout: 5000 });
      // 窗口内 perceive 回合抢占 activeTurn(即汇报自报 settle 边沿起的
      // 感知回合 —— dead-click 的真实触发形态)。
      firePerceiveTurn("pane_1");
      expect(getActiveQueueTurn()?.phase).toBe("perceive");
      // 放行采集:fireReportTurn 撞 busy —— manual 必须 toast(修前静默放弃)。
      releaseDigest({ kind: "not_a_repo" });
      await p;
      expect(infoSpy).toHaveBeenCalledWith("当前有对话回合在进行,稍后再点汇总进展");
      // 汇报回合未抢占:activeTurn 不被偷;runAgent 只有 perceive 那一次
      // (report 链路已 await 完,它若起跑此刻必已调用)。
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
      expect(getActiveQueueTurn()?.phase).toBe("perceive");
      await settleQueueTurn(); // perceive 收尾
    } finally {
      infoSpy.mockRestore();
    }
  });

  it("远端感知回合连续被隔离策略拒绝（runAgent 返回 failed）时有界收敛至 sensing_failed，不再无限重试（[B2]）", async () => {
    vi.useFakeTimers();
    let now = 2_000_000;
    __setQueueClockForTests(() => now);
    try {
      const remotePane = "remote:dev-remote:tab-1";
      const id = await seedItem({
        title: "远端构建验收",
        target: { agentId: "claude-code", paneId: remotePane, deviceId: "dev-remote" },
      });
      await useStore.getState().markAgentTodoRunning(id, remotePane);
      vi.mocked(getRunningAgent).mockReturnValue({
        ...idleAgent(remotePane),
        origin: { deviceId: "dev-remote", deviceName: "RemoteMac" },
        generation: "10:1",
      });
      runAgentMock.mockResolvedValue("failed");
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

      // 首轮触发感知被隔离拒绝 -> rollbackTurn 记 stuck 并挂 2 分钟兜底，随后连续触发直至 SENSING_STUCK_MAX 收口。
      firePerceiveTurn(remotePane);
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
      for (let round = 1; round < SENSING_STUCK_MAX; round++) {
        now += DISPATCHED_RECONCILE_MS + 100;
        await vi.advanceTimersByTimeAsync(DISPATCHED_RECONCILE_MS + 100);
        await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(round + 1));
      }
      const item = useStore.getState().todoList.find((t) => t.id === id)!;
      expect(item.state).toBe("failed");
      expect(item.failCause).toBe("sensing_failed");

      // 再推进 60 分钟假时钟：不得再重挂定时器或发起任何重试。
      now += 60 * 60_000;
      await vi.advanceTimersByTimeAsync(60 * 60_000);
      expect(runAgentMock).toHaveBeenCalledTimes(SENSING_STUCK_MAX);
    } finally {
      __setQueueClockForTests(null);
      vi.useRealTimers();
    }
  });

  it("感知回合被停止先结算后再返回 failed，只记一次失败且不误罚后加入条目（[B1]/[B2]）", async () => {
    vi.useFakeTimers();
    let now = 3_000_000;
    __setQueueClockForTests(() => now);
    try {
      const a = await seedItem({ title: "A" });
      await useStore.getState().markAgentTodoRunning(a, "pane_1");
      vi.mocked(getRunningAgent).mockReturnValue(idleAgent("pane_1"));
      // 先积累 3 次失败（距 SENSING_STUCK_MAX=5 差 2 次）。
      runAgentMock.mockResolvedValue("failed");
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
      for (let i = 0; i < 3; i++) {
        firePerceiveTurn("pane_1");
        await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(i + 1));
        now += DISPATCHED_RECONCILE_MS + 100;
      }
      expect(useStore.getState().todoList.find((t) => t.id === a)!.state).toBe("running");

      // 第 4 轮挂起：等待期间加入 B，并模拟 stopAgent 触发 settleQueueTurn 后 runAgent 才返回 failed。
      let resolveRun!: (v: "failed") => void;
      runAgentMock.mockImplementationOnce(
        () => new Promise<"failed">((r) => { resolveRun = r; }),
      );
      firePerceiveTurn("pane_1");
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(4));
      const b = await seedItem({ title: "B" });
      await useStore.getState().markAgentTodoRunning(b, "pane_1");
      await settleQueueTurn();
      resolveRun("failed");
      await vi.advanceTimersByTimeAsync(0);
      // A 应为 4/5（仍 running），若重复记账会变 5/5 failed！
      expect(useStore.getState().todoList.find((t) => t.id === a)!.state).toBe("running");
      expect(useStore.getState().todoList.find((t) => t.id === b)!.state).toBe("running");

      // 再单独针对 A 失败 1 次 -> A 恰好第 5 次才转 failed；B 此刻仍应有完整预算（仅计 1 次）。
      now += DISPATCHED_RECONCILE_MS + 100;
      runAgentMock.mockResolvedValue("failed");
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
      firePerceiveTurn("pane_1");
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(5));
      expect(useStore.getState().todoList.find((t) => t.id === a)!.state).toBe("failed");
      expect(useStore.getState().todoList.find((t) => t.id === b)!.state).toBe("running");
      for (let i = 1; i < SENSING_STUCK_MAX - 1; i++) {
        now += DISPATCHED_RECONCILE_MS + 100;
        firePerceiveTurn("pane_1");
        await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(5 + i));
        expect(useStore.getState().todoList.find((t) => t.id === b)!.state).toBe("running");
      }
      now += DISPATCHED_RECONCILE_MS + 100;
      firePerceiveTurn("pane_1");
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(5 + SENSING_STUCK_MAX - 1));
      expect(useStore.getState().todoList.find((t) => t.id === b)!.state).toBe("failed");
      expect(useStore.getState().todoList.find((t) => t.id === b)!.failCause).toBe("sensing_failed");
    } finally {
      __setQueueClockForTests(null);
      vi.useRealTimers();
    }
  });

  it("原生隔离开启（含异步状态由 null 翻为 true）时手动与 coding_off 自动队列汇报均排除远端条目并保留本机内容（[B4]）", async () => {
    const nativeStatus = {
      available: true,
      reason_code: "ok",
      platform_supported: true,
      sidecar_verified: true,
      gateway_running: true,
      active_domains: 1,
      max_domains: 4,
      pinned_version: "0.178.0",
      native_capabilities_enabled: true,
    };
    const localId = await seedItem({
      title: "本机任务标题",
      target: { agentId: "claude-code", paneId: "pane-local-q" },
    });
    const remoteId = await seedItem({
      title: "REMOTEEVIDENCE",
      target: { agentId: "claude-code", paneId: "remote:dev-B:pane-on-B", deviceId: "dev-B" },
    });
    await useStore.getState().markAgentTodoRunning(localId, "pane-local-q");
    await useStore.getState().markAgentTodoRunning(remoteId, "remote:dev-B:pane-on-B");
    for (const trigger of ["manual", "coding_off"] as const) {
      // 入口时状态尚未加载（null），在异步写权威校验期间更新为 native_capabilities_enabled: true。
      useStore.setState({ codingMode: false, codexRuntimeStatus: null });
      let authCalls = 0;
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "coordination_scheduling_authority") {
          authCalls += 1;
          if (authCalls === 2) useStore.setState({ codexRuntimeStatus: nativeStatus });
          return { authority: "legacy", writer_epoch: 0, tombstone: false };
        }
        return undefined;
      });
      runAgentMock.mockClear();
      await fireProgressReport(trigger);
      await vi.waitFor(() => expect(getActiveQueueTurn()?.phase).toBe("report"));
      expect(runAgentMock).toHaveBeenCalledTimes(1);
      const args = runAgentMock.mock.calls[0]![0];
      expect(args.displayText).toBe("汇总各任务 pane 的进展");
      const prompt = args.userText as string;
      expect(prompt).toContain("本机任务标题");
      expect(prompt).toContain("pane-local-q");
      expect(prompt).not.toContain("REMOTEEVIDENCE");
      expect(prompt).not.toContain("dev-B");
      expect(prompt).not.toContain("pane-on-B");
      await settleQueueTurn();
      await new Promise((r) => setTimeout(r, 20));
      while (getActiveQueueTurn()) await settleQueueTurn();
      invokeMock.mockImplementation(async () => undefined);
    }
    // 纯远端队列：不发起任何汇报回合。
    useStore.setState({
      codexRuntimeStatus: nativeStatus,
      todoList: useStore.getState().todoList.filter((t) => t.id === remoteId),
    });
    runAgentMock.mockClear();
    await fireProgressReport("manual");
    expect(runAgentMock).not.toHaveBeenCalled();
  });
});
