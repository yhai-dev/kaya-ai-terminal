import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { invokeMock, sendLlmEvent } from "../../test/setup";
import { useStore } from "../store";
import { useAuth } from "../auth";
import {
  registerLlmEventListener, setActiveConversationId, setTurnContext,
} from "../llmEventListener";
import {
  __resetHandoffDispatchForTests, dispatchAgentTodoNow, fireProgressReport,
  getActiveQueueTurn, settleQueueTurn,
} from "../handoffDispatch";
import { __resetRunningAgentsForTests, applyAgentStatusSnapshot } from "../runningAgents";
import { captureQueueTurnIdentity } from "../queueTurnIdentity";
import * as handoff from "../handoffDispatch";

// listener / 队列 / store 保持真实,只拦模型出口与调度器的显式唤醒边界。
const runAgentMock = vi.hoisted(() => vi.fn());
const resumeReportsMock = vi.hoisted(() => vi.fn());
vi.mock("../llm", async (importOriginal) => ({
  ...await importOriginal<typeof import("../llm")>(), runAgent: runAgentMock,
}));
vi.mock("../codingReports", async (importOriginal) => ({
  ...await importOriginal<typeof import("../codingReports")>(),
  resumeCodingReportsAfterTurn: resumeReportsMock,
}));
vi.mock("../controlGrants", async (importOriginal) => ({
  ...await importOriginal<typeof import("../controlGrants")>(),
  isGranted: () => true,
}));

let unlisten: (() => void) | undefined;
const im = { turn_id: "im-turn", turn_origin: "im" };

function commitIm(): void {
  sendLlmEvent({ ...im, kind: "user_message_committed", conversation_id: "conv",
    message_id: "im-user", content: "合成 IM 输入", ts: Date.now() });
}

function finish(identity: Record<string, unknown>): void {
  sendLlmEvent({ ...identity, kind: "chat_finished", conversation_id: "conv",
    finish_reason: "stop", ts: Date.now() });
}

async function seedItem(paneId = "pane-1"): Promise<string> {
  return (await useStore.getState().addAgentTodo({ title: "合成任务", brief: "b",
    target: { agentId: "codex", paneId } }))!;
}

async function flushImports(): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, 0));
}

beforeEach(async () => {
  __resetHandoffDispatchForTests();
  __resetRunningAgentsForTests();
  useStore.setState({
    todoList: [], messages: [], codingMode: true, llmStreaming: false,
    currentConversationId: "conv", chatSessionId: "session",
    agentTarget: null, pendingAgentTargetNote: null,
    llm: { ...useStore.getState().llm, provider: "openai-compatible",
      apiKey: "synthetic-key", baseUrl: "https://fake.invalid/v1" },
    terminal: { tabs: [{ id: "tab", layout: { kind: "leaf", paneId: "pane-1" },
      panes: { "pane-1": { id: "pane-1", sessionId: "pty", title: "codex",
        cwd: "/tmp/probe", status: "alive", hasForeground: true, createdAt: 1 } },
      activePaneId: "pane-1", createdAt: 1 }], activeTabId: "tab" },
  });
  useAuth.setState({ settled: true, snapshot: { user_id: "synthetic-user",
    provider: "wechat", plan: "monthly", status: "active", has_access: true,
    trial_expires_at: null, subscription_expires_at: new Date(Date.now() + 86_400_000).toISOString(),
  } as never });
  applyAgentStatusSnapshot([{ tab_id: "pane-1", agent_id: "codex", display_name: "Codex",
    state: "running", excerpt: "", options: [] }]);
  runAgentMock.mockReset().mockResolvedValue("started");
  resumeReportsMock.mockReset();
  invokeMock.mockImplementation(async (command) => {
    if (command === "coordination_scheduling_authority") {
      return { authority: "legacy", writer_epoch: 0, tombstone: false };
    }
    return command === "task_repo_digest" ? { kind: "not_a_repo" } : undefined;
  });
  unlisten = await registerLlmEventListener();
  setActiveConversationId("conv");
});

afterEach(async () => {
  await flushImports();
  __resetHandoffDispatchForTests();
  __resetRunningAgentsForTests();
  unlisten?.(); unlisten = undefined;
});

it("IM真实finish在streaming false→false且没有queue占位时仍唤醒待报", async () => {
  commitIm();
  expect(useStore.getState().llmStreaming).toBe(false);
  expect(getActiveQueueTurn()).toBeNull();
  finish(im);
  await vi.waitFor(() => expect(resumeReportsMock).toHaveBeenCalledTimes(1));
  expect(useStore.getState().llmStreaming).toBe(false);
});

it("host invoke后IM finish先达、Rust随后拒绝时仍唤醒，且不收desktop状态", async () => {
  commitIm();
  const actual = await vi.importActual<typeof import("../llm")>("../llm");
  let rejectChat!: (reason: string) => void;
  invokeMock.mockImplementation(async (command) => {
    if (command === "llm_conv_busy") return false;
    if (command === "llm_chat") {
      return new Promise((_resolve, reject) => { rejectChat = reject; });
    }
    return undefined;
  });
  const host = actual.runAgent({ userText: "合成只读汇报", messageKind: "host", readOnlyReport: true });
  await vi.waitFor(() => expect(invokeMock.mock.calls.some((call) => call[0] === "llm_chat")).toBe(true));
  expect(useStore.getState().llmStreaming).toBe(true);
  expect(getActiveQueueTurn()).toBeNull();

  // setTurnContext 已清 pendingDesktopTurn；finish 必须先登记唤醒事实。
  finish(im);
  await vi.waitFor(() => expect(resumeReportsMock).toHaveBeenCalledTimes(1));
  expect(useStore.getState().llmStreaming).toBe(true);
  expect(getActiveQueueTurn()).toBeNull();

  rejectChat("host_turn_skipped: conversation conv has an in-flight IM turn");
  await expect(host).resolves.toBe("busy");
  expect(useStore.getState().llmStreaming).toBe(false);
  expect(getActiveQueueTurn()).toBeNull();
  expect(resumeReportsMock).toHaveBeenCalledTimes(1);
});

it("IM真实finish先完成queue settle，再唤醒待报且重复finish不重放", async () => {
  commitIm();
  const itemId = await seedItem();
  await dispatchAgentTodoNow(itemId);
  expect(getActiveQueueTurn()).toMatchObject({ itemId });
  expect(useStore.getState().llmStreaming).toBe(false);
  resumeReportsMock.mockImplementation(() => ({
    queueTurn: getActiveQueueTurn(),
    itemState: useStore.getState().todoList.find((item) => item.id === itemId)?.state,
  }));

  finish(im);
  await vi.waitFor(() => expect(resumeReportsMock).toHaveBeenCalledTimes(1));
  expect(resumeReportsMock.mock.results[0]?.value).toEqual({ queueTurn: null, itemState: "pending" });
  expect(useStore.getState().llmStreaming).toBe(false);
  finish(im);
  await flushImports();
  expect(resumeReportsMock).toHaveBeenCalledTimes(1);
});

it("IM在host busy预检await内finish只发唤醒信号，不提前关灯或settle", async () => {
  commitIm();
  const actual = await vi.importActual<typeof import("../llm")>("../llm");
  const settleSpy = vi.spyOn(handoff, "settleQueueTurn");
  let queried = false;
  let resolveBusy!: (busy: boolean) => void;
  const busy = new Promise<boolean>((resolve) => { resolveBusy = resolve; });
  invokeMock.mockImplementation(async (command) => {
    if (command === "llm_conv_busy") { queried = true; return busy; }
    return undefined;
  });
  const preflight = actual.runAgent({ userText: "合成只读汇报", messageKind: "host", readOnlyReport: true });
  try {
    await vi.waitFor(() => expect(queried).toBe(true));
    expect(useStore.getState().llmStreaming).toBe(true);
    finish(im);
    await vi.waitFor(() => expect(resumeReportsMock).toHaveBeenCalledTimes(1));
    expect(useStore.getState().llmStreaming).toBe(true);
    expect(settleSpy).not.toHaveBeenCalled();
  } finally {
    // 模拟查询拿到finish之前采样的true；真实runAgent负责自行撤回占位。
    resolveBusy(true);
    await expect(preflight).resolves.toBe("busy");
    settleSpy.mockRestore();
  }
  expect(useStore.getState().llmStreaming).toBe(false);
});

it("陈旧IM finish不唤醒；有效外部finish即使不拥有全局状态也唤醒", async () => {
  commitIm();
  const desktopId = setTurnContext("session", "conv", Date.now());
  useStore.getState().setLLMStreaming(true);
  finish({ turn_id: "unknown-turn", turn_origin: "im" });
  await flushImports();
  expect(resumeReportsMock).not.toHaveBeenCalled();
  expect(useStore.getState().llmStreaming).toBe(true);

  finish(im);
  await vi.waitFor(() => expect(resumeReportsMock).toHaveBeenCalledTimes(1));
  expect(useStore.getState().llmStreaming).toBe(true);

  finish({ turn_id: desktopId, turn_origin: "desktop" });
  await vi.waitFor(() => expect(resumeReportsMock).toHaveBeenCalledTimes(2));
});

it("无stream队列settle先drain已确认任务，再通知汇报调度器", async () => {
  const first = await seedItem();
  await dispatchAgentTodoNow(first);
  const second = await seedItem("pane-2");
  await dispatchAgentTodoNow(second);
  resumeReportsMock.mockImplementation(() => getActiveQueueTurn());

  settleQueueTurn(captureQueueTurnIdentity());
  await vi.waitFor(() => expect(resumeReportsMock).toHaveBeenCalledTimes(1));
  expect(resumeReportsMock.mock.results[0]?.value).toMatchObject({ itemId: second, phase: "dispatch" });
  expect(useStore.getState().todoList.find((item) => item.id === second)?.state).toBe("running");
});

it("错误queue身份的settle不得唤醒，真实无stream settle唤醒一次", async () => {
  await dispatchAgentTodoNow(await seedItem());
  const turn = captureQueueTurnIdentity();
  settleQueueTurn({});
  await flushImports();
  expect(resumeReportsMock).not.toHaveBeenCalled();
  expect(captureQueueTurnIdentity()).toBe(turn);

  settleQueueTurn(turn);
  await vi.waitFor(() => expect(resumeReportsMock).toHaveBeenCalledTimes(1));
  expect(getActiveQueueTurn()).toBeNull();
});

it.each(["busy", "failed"])("派发起跑%s且从未stream时释放占位后唤醒", async (outcome) => {
  runAgentMock.mockResolvedValue(outcome);
  const itemId = await seedItem();
  resumeReportsMock.mockImplementation(() => ({
    queueTurn: getActiveQueueTurn(),
    itemState: useStore.getState().todoList.find((item) => item.id === itemId)?.state,
  }));

  await dispatchAgentTodoNow(itemId);
  await vi.waitFor(() => expect(resumeReportsMock).toHaveBeenCalledTimes(1));
  expect(resumeReportsMock.mock.results[0]?.value).toEqual({ queueTurn: null, itemState: "pending" });
  expect(useStore.getState().llmStreaming).toBe(false);
});

it("旧汇报起跑失败且从未stream时释放report占位后唤醒", async () => {
  // 无任务时关闭coding,避免触发既有关闭边沿汇报；随后只跑显式只读汇总。
  useStore.setState({ codingMode: false });
  await seedItem();
  runAgentMock.mockResolvedValue("failed");
  await fireProgressReport("manual");
  await vi.waitFor(() => expect(resumeReportsMock).toHaveBeenCalledTimes(1));
  expect(getActiveQueueTurn()).toBeNull();
  expect(useStore.getState().llmStreaming).toBe(false);
});
