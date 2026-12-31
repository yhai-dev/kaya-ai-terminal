// 回合身份 / 生命周期回归(2026-10-25,PR #131 Task 3 fix round 1)。
//
// 全部走**真实** registerLlmEventListener + 真实 store + 生产出口函数
// (setTurnContext / releaseTurnContext / setActiveConversationId),
// 不直接改 listener 内部登记表 —— 断言也只看用户可见状态(消息内容 /
// 工具状态 / llmStreaming),不看内部 Map。
//
// 覆盖两条 review Important:
//   1. host_turn_skipped 撤回(releaseTurnContext)不得让同会话在途 IM
//      回合的身份丢失(IM 余下 delta / tool / finish 仍可见并正确收尾);
//   2. streaming 归属要与「谁是最新回合」一致 —— 更新的回合收尾才关灯,
//      旧 finish 不误清新回合,且已识别回合的 finish 即使因切会话 /
//      ⏹ 而不该上屏,也必须完成自己的收尾。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { invokeMock, sendLlmEvent } from "../../test/setup";
import { useStore } from "../store";
import { runAgent, stopAgent } from "../llm";
import {
  getInlineTurnActivityAt,
  noteInlineTurnActivity,
  registerLlmEventListener,
  releaseTurnContext,
  setActiveConversationId,
  setTurnContext,
} from "../llmEventListener";

const listenerSideEffects = vi.hoisted(() => ({
  settleQueueTurn: vi.fn(),
  noteQueueToolCall: vi.fn(),
  noteQueueGrantRequested: vi.fn(),
}));
vi.mock("../codingMode", () => ({
  clearCodingModeForNewSession: vi.fn(),
}));
vi.mock("../handoffDispatch", () => ({
  settleQueueTurn: listenerSideEffects.settleQueueTurn,
  noteQueueToolCall: listenerSideEffects.noteQueueToolCall,
  noteQueueGrantRequested: listenerSideEffects.noteQueueGrantRequested,
}));

type Identity = {
  turn_id?: string;
  turn_origin?: "desktop" | "im";
  inline_optimize_attempt_id?: string;
};

let unlisten: (() => void) | null = null;

async function boot(): Promise<void> {
  unlisten = await registerLlmEventListener();
}

function send(identity: Identity | null, event: Record<string, unknown>): void {
  sendLlmEvent(identity ? { ...identity, ...event } : event);
}

/** 带身份的 IM user commit(建立活动外部回合登记)。 */
function imCommit(convId: string, turnId: string, ts: number): Identity {
  const identity: Identity = { turn_id: turnId, turn_origin: "im" };
  send(identity, {
    kind: "user_message_committed",
    conversation_id: convId,
    message_id: `${turnId}-user`,
    content: "IM 输入",
    ts,
  });
  return identity;
}

function desktopIdentity(turnId: string): Identity {
  return { turn_id: turnId, turn_origin: "desktop" };
}

function inlineIdentity(turnId: string, attemptId: string): Identity {
  return {
    turn_id: turnId,
    turn_origin: "desktop",
    inline_optimize_attempt_id: attemptId,
  };
}

function messages() {
  return useStore.getState().messages;
}

function assistants() {
  return messages().filter((message) => message.role === "assistant");
}

function cardOf(toolCallId: string) {
  return messages().find((message) =>
    message.toolCalls?.some((toolCall) => toolCall.id === toolCallId),
  );
}

beforeEach(() => {
  useStore.setState({
    messages: [],
    llmStreaming: false,
    currentConversationId: "",
    lastSentText: null,
  });
  for (const effect of Object.values(listenerSideEffects)) effect.mockClear();
});

afterEach(() => {
  unlisten?.();
  unlisten = null;
  vi.useRealTimers();
});

describe("desktop ownership — 启动窗口与 legacy finish", () => {
  it("只接纳本会话、当前回合和当前 handoff_id 的模型回执", async () => {
    await boot();
    const state = useStore.getState();
    state.setCurrentConversationId("conv-handoff");
    useStore.setState({ pendingHandoffSummary: "same text", pendingHandoffId: "handoff-v2" });
    setActiveConversationId("conv-handoff");
    const host = setTurnContext("cs_handoff", "conv-handoff", 100);
    const user = setTurnContext("cs_handoff", "conv-handoff", 200);
    const receipt = { kind: "handoff_accepted", conversation_id: "conv-handoff" };
    sendLlmEvent({ ...receipt, turn_id: host, handoff_id: "handoff-v2" });
    sendLlmEvent({ ...receipt, turn_id: user, handoff_id: "handoff-v1" });
    expect(useStore.getState().pendingHandoffId).toBe("handoff-v2");
    sendLlmEvent({ ...receipt, turn_id: user, handoff_id: "handoff-v2" });
    expect(useStore.getState().pendingHandoffSummary).toBeNull();
    expect(useStore.getState().pendingHandoffId).toBeNull();
  });

  it("真实建会话 await 窗口内，external finish 不得提前关 desktop streaming", async () => {
    await boot();
    const im = imCommit("conv-im", "turn-im", 100);
    let resolveNewConversation!: (conversationId: string) => void;
    const newConversation = new Promise<string>((resolve) => {
      resolveNewConversation = resolve;
    });
    invokeMock.mockImplementation(async (command) => {
      if (command === "llm_new_conversation") return newConversation;
      if (command === "llm_chat") return "desktop-user";
      return undefined;
    });

    const running = runAgent({ userText: "请回答一个普通问题" });
    expect(useStore.getState().llmStreaming).toBe(true);
    send(im, {
      kind: "chat_finished",
      conversation_id: "conv-im",
      finish_reason: "stop",
      error: null,
      ts: 200,
    });

    try {
      expect(useStore.getState().llmStreaming).toBe(true);
    } finally {
      stopAgent();
      resolveNewConversation("conv-desktop");
      await expect(running).resolves.toBe("failed");
    }
  });

  it("desktop 已自识别后，同会话无 id finish 不得认领或提前收尾", async () => {
    await boot();
    setActiveConversationId("conv-1");
    const desktop = desktopIdentity(setTurnContext("cs_d", "conv-1", 100));
    send(desktop, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "desktop-assistant",
      delta: "桌面前半",
      ts: 110,
    });
    useStore.getState().setLLMStreaming(true);

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: 120,
    });
    expect(useStore.getState().llmStreaming).toBe(true);

    send(desktop, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "desktop-assistant",
      delta: "桌面后半",
      ts: 130,
    });
    expect(assistants()[0].content).toBe("桌面前半桌面后半");
    send(desktop, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: 140,
    });
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it("desktop A 在途时，另一会话的无 id finish 不得抢全局 ownership", async () => {
    await boot();
    setActiveConversationId("conv-a");
    const desktop = desktopIdentity(setTurnContext("cs_a", "conv-a", 100));
    send(desktop, {
      kind: "text_delta",
      conversation_id: "conv-a",
      message_id: "desktop-a",
      delta: "A 回答",
      ts: 110,
    });
    useStore.getState().setLLMStreaming(true);

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-b",
      finish_reason: "stop",
      error: null,
      ts: 120,
    });
    expect(useStore.getState().llmStreaming).toBe(true);

    send(desktop, {
      kind: "chat_finished",
      conversation_id: "conv-a",
      finish_reason: "stop",
      error: null,
      ts: 130,
    });
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it("纯旧 wire desktop 仍允许无 id finish 收尾", async () => {
    await boot();
    setActiveConversationId("conv-legacy");
    setTurnContext("cs_legacy", "conv-legacy", 100);
    useStore.getState().setLLMStreaming(true);

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-legacy",
      finish_reason: "stop",
      error: null,
      ts: 110,
    });
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it("没有任何 identified active turn 时，legacy finish 保持旧收尾语义", async () => {
    await boot();
    setActiveConversationId("conv-legacy");
    useStore.getState().setLLMStreaming(true);

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-legacy",
      finish_reason: "stop",
      error: null,
      ts: 110,
    });
    expect(useStore.getState().llmStreaming).toBe(false);
  });
});

describe("回合身份 — host_turn_skipped 撤回后的在途外部回合", () => {
  it("releaseTurnContext 之后,同会话 IM 回合的余下 delta / tool / finish 仍按原身份可见并收尾", async () => {
    await boot();
    setActiveConversationId("conv-1");

    // 1) IM 回合先起(带身份 user commit 建立活动登记)。
    const im = imCommit("conv-1", "turn-im", 100);
    send(im, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "im-assistant",
      delta: "IM 前半",
      ts: 110,
    });
    send(im, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "im-assistant",
      tool_call_id: "im-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 120,
    });

    // 2) 生产链路:host 回合入口无条件 setTurnContext,随后 Rust 注册点
    //    拒绝(host_turn_skipped)→ llm.ts 调 releaseTurnContext 回自然态。
    useStore.getState().setLLMStreaming(true);
    setTurnContext("cs_host", "conv-1", 200);
    releaseTurnContext("conv-1");

    // 3) 撤回之后,在途 IM 回合的余下事件必须仍可见 / 正确收尾。
    send(im, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "im-assistant",
      delta: "IM 后半",
      ts: 300,
    });
    send(im, {
      kind: "tool_call_completed",
      conversation_id: "conv-1",
      message_id: "im-assistant",
      tool_call_id: "im-tool",
      result: { output: "/tmp", metadata: { exitCode: 0 }, redactions: [] },
      error: null,
      stage: "exec",
      ts: 310,
    });
    send(im, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: 400,
    });

    expect(assistants()).toHaveLength(1);
    expect(assistants()[0].content).toBe("IM 前半IM 后半");
    expect(assistants()[0].toolCalls).toMatchObject([
      { id: "im-tool", status: "done", output: "/tmp" },
    ]);
    // finish 被识别 ⇒ 自己的流式状态收尾(不再永远转圈 / 永远 streaming)。
    expect(useStore.getState().llmStreaming).toBe(false);
  });
});

describe("streaming 归属 — 最新回合关灯", () => {
  it("桌面回合先收尾(持有者关灯);切到其他会话后 IM finish 仍完成自己的收尾", async () => {
    await boot();
    setActiveConversationId("conv-1");

    const desktop = desktopIdentity(setTurnContext("cs_t", "conv-1", 100));
    send(desktop, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "desktop-assistant",
      delta: "桌面回答",
      ts: 110,
    });
    // 同会话更新的 IM 回合(登记晚于 desktop 回合)。
    const im = imCommit("conv-1", "turn-im", 200);
    send(im, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "im-assistant",
      tool_call_id: "im-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 210,
    });
    useStore.getState().setLLMStreaming(true);

    // llmStreaming 的持有者是桌面回合 ⇒ 它自己的 finish 一定关灯
    // (不会因为并存的 IM 回合而「永不收」,review Important #2)。
    send(desktop, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: 300,
    });
    expect(useStore.getState().llmStreaming).toBe(false);
    await vi.waitFor(() => {
      expect(listenerSideEffects.settleQueueTurn).toHaveBeenCalledTimes(1);
    });
    listenerSideEffects.settleQueueTurn.mockClear();

    // 覆盖「已识别回合的 finish 被展示闸拦住」这条路径:
    // 用户切到别的会话后,IM 的 finish 不该上屏,但必须完成自己回合的
    // 登记 / 工具收尾；已由桌面收过的全局代际不得重复settle。
    const messageCountBeforeFinish = messages().length;
    setActiveConversationId("conv-other");
    send(im, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      warnings: ["不该上屏的迟到警告"],
      ts: 400,
    });

    expect(useStore.getState().llmStreaming).toBe(false);
    expect(cardOf("im-tool")?.toolCalls).toMatchObject([
      { id: "im-tool", status: "error", error: "已停止" },
    ]);
    // 上屏面保持干净:没有把别的会话的横幅塞进当前视图。
    expect(messages()).toHaveLength(messageCountBeforeFinish);
    await vi.waitFor(() => {
      expect(listenerSideEffects.settleQueueTurn).not.toHaveBeenCalled();
    });
  });

  it("IM 先收尾时 streaming 仍归仍在跑的桌面回合,桌面收尾才落 false", async () => {
    await boot();
    setActiveConversationId("conv-1");

    const desktop = desktopIdentity(setTurnContext("cs_t", "conv-1", 100));
    send(desktop, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "desktop-assistant",
      delta: "桌面前半",
      ts: 110,
    });
    const im = imCommit("conv-1", "turn-im", 200);
    useStore.getState().setLLMStreaming(true);

    // 更新的 IM 回合先收尾。
    send(im, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: 300,
    });
    // 桌面回合仍在跑:不能提前关灯。
    expect(useStore.getState().llmStreaming).toBe(true);
    // 也不能清掉桌面回合的上下文:后续带身份 delta 仍合进原气泡
    // (external finish 不得动 currentTurn,Minor 5 的锁)。
    send(desktop, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "desktop-assistant",
      delta: "桌面后半",
      ts: 310,
    });
    const desktopReply = messages().find(
      (message) => message.content.startsWith("桌面前半"),
    );
    expect(desktopReply?.content).toBe("桌面前半桌面后半");

    send(desktop, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: 400,
    });
    expect(useStore.getState().llmStreaming).toBe(false);
  });
});

describe("external replacement — 旧回合工具由替换边界收尾", () => {
  it("A running → B commit/running → A finish → B finish，A/B 各自正确", async () => {
    await boot();
    setActiveConversationId("conv-1");
    const turnA = imCommit("conv-1", "turn-a", 100);
    send(turnA, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "assistant-a",
      delta: "A 回答",
      ts: 110,
    });
    send(turnA, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "assistant-a",
      tool_call_id: "tool-a",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 120,
    });

    const turnB = imCommit("conv-1", "turn-b", 200);
    expect(cardOf("tool-a")?.toolCalls).toMatchObject([
      { id: "tool-a", status: "running" },
    ]);
    send(turnB, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "assistant-b",
      delta: "B 前半",
      ts: 210,
    });
    send(turnB, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "assistant-b",
      tool_call_id: "tool-b",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 220,
    });
    useStore.getState().setLLMStreaming(true);

    send(turnA, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      ts: 300,
    });
    expect(cardOf("tool-a")?.toolCalls).toMatchObject([
      { id: "tool-a", status: "error", error: "已停止" },
    ]);
    expect(cardOf("tool-b")?.toolCalls).toMatchObject([
      { id: "tool-b", status: "running" },
    ]);
    expect(useStore.getState().llmStreaming).toBe(true);

    send(turnB, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "assistant-b",
      delta: "B 后半",
      ts: 310,
    });
    send(turnB, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      ts: 400,
    });
    expect(cardOf("tool-b")?.toolCalls).toMatchObject([
      { id: "tool-b", status: "error", error: "已停止" },
    ]);
    expect(
      messages().find((message) => message.content.startsWith("B 前半"))?.content,
    ).toBe("B 前半B 后半");
    expect(useStore.getState().llmStreaming).toBe(false);
  });
});

describe("身份隔离补充锁", () => {
  it("stale 回合的 reasoning / tool 事件不落新回合气泡", async () => {
    await boot();
    setActiveConversationId("conv-1");
    const current = desktopIdentity(setTurnContext("cs_new", "conv-1", 100));
    send(current, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "new-assistant",
      delta: "新回合回答",
      ts: 110,
    });

    const stale = desktopIdentity("turn-unknown-old");
    send(stale, {
      kind: "reasoning_delta",
      conversation_id: "conv-1",
      message_id: "new-assistant",
      delta: "旧推理",
      ts: 120,
    });
    send(stale, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "new-assistant",
      tool_call_id: "old-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 130,
    });

    expect(assistants()).toHaveLength(1);
    expect(assistants()[0].content).toBe("新回合回答");
    expect(assistants()[0].reasoning ?? "").toBe("");
    expect(assistants()[0].toolCalls ?? []).toHaveLength(0);
  });

  it("无身份旧事件(无 conversation_id)不被当前桌面回合的工具清扫误伤", async () => {
    await boot();
    setActiveConversationId("conv-1");
    const current = desktopIdentity(setTurnContext("cs_d", "conv-1", 100));
    send(current, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "desktop-assistant",
      tool_call_id: "desktop-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 110,
    });
    // 旧 wire 形态:完全没有 conversation_id / 回合身份 → 走共享映射。
    sendLlmEvent({
      kind: "tool_call_started",
      message_id: "legacy-assistant",
      tool_call_id: "legacy-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 120,
    });

    send(current, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: 200,
    });

    expect(cardOf("desktop-tool")?.toolCalls).toMatchObject([
      { id: "desktop-tool", status: "error", error: "已停止" },
    ]);
    // 不属于本回合的卡片不得被清扫(仅明确归属的作用域能收自己的卡片)。
    expect(cardOf("legacy-tool")?.toolCalls).toMatchObject([
      { id: "legacy-tool", status: "running" },
    ]);
  });

  it("超过旧上限的 live external 仍能 delta、收工具并 finish", async () => {
    await boot();
    const identities: Identity[] = [];
    for (let i = 0; i < 18; i += 1) {
      identities.push(imCommit(`conv-${i}`, `turn-${i}`, 100 + i));
    }
    setActiveConversationId("conv-0");
    send(identities[0], {
      kind: "text_delta",
      conversation_id: "conv-0",
      message_id: "oldest-assistant",
      delta: "最老回合仍可见",
      ts: 900,
    });
    send(identities[0], {
      kind: "tool_call_started",
      conversation_id: "conv-0",
      message_id: "oldest-assistant",
      tool_call_id: "oldest-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 910,
    });
    useStore.getState().setLLMStreaming(true);
    send(identities[0], {
      kind: "chat_finished",
      conversation_id: "conv-0",
      finish_reason: "stop",
      ts: 920,
    });

    expect(assistants()[0].content).toBe("最老回合仍可见");
    expect(cardOf("oldest-tool")?.toolCalls).toMatchObject([
      { id: "oldest-tool", status: "error", error: "已停止" },
    ]);
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it("超过旧 TTL 的 live external 仍能 delta、收工具并 finish", async () => {
    await boot();
    const oldest = imCommit("conv-1", "turn-long-lived", 100);
    vi.useFakeTimers();
    vi.setSystemTime(Date.now() + 24 * 60 * 60 * 1000);
    imCommit("conv-other", "turn-other", 200);
    setActiveConversationId("conv-1");
    send(oldest, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "long-lived-assistant",
      delta: "长龄回合仍可见",
      ts: 900,
    });
    send(oldest, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "long-lived-assistant",
      tool_call_id: "long-lived-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 910,
    });
    useStore.getState().setLLMStreaming(true);
    send(oldest, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      ts: 920,
    });

    expect(assistants()[0].content).toBe("长龄回合仍可见");
    expect(cardOf("long-lived-tool")?.toolCalls).toMatchObject([
      { id: "long-lived-tool", status: "error", error: "已停止" },
    ]);
    expect(useStore.getState().llmStreaming).toBe(false);
  });
});

describe("historical inline 生命周期", () => {
  it("自己的 finish 只收自己的 running 工具，不动新 desktop 或全局状态", async () => {
    await boot();
    setActiveConversationId("conv-1");
    const desktop = desktopIdentity(setTurnContext("cs_desktop", "conv-1", 100));
    send(desktop, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "desktop-assistant",
      delta: "新桌面回答",
      ts: 110,
    });
    send(desktop, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "desktop-assistant",
      tool_call_id: "desktop-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 120,
    });
    useStore.getState().setLLMStreaming(true);

    const oldInline = inlineIdentity("turn-old-inline", "attempt-old-inline");
    send(oldInline, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "old-inline-assistant",
      delta: "旧 inline 回答",
      ts: 200,
    });
    send(oldInline, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "old-inline-assistant",
      tool_call_id: "old-inline-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 210,
    });
    send(oldInline, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      ts: 220,
    });

    expect(cardOf("old-inline-tool")?.toolCalls).toMatchObject([
      { id: "old-inline-tool", status: "error", error: "已停止" },
    ]);
    expect(cardOf("desktop-tool")?.toolCalls).toMatchObject([
      { id: "desktop-tool", status: "running" },
    ]);
    expect(useStore.getState().llmStreaming).toBe(true);
    await Promise.resolve();
    expect(listenerSideEffects.settleQueueTurn).not.toHaveBeenCalled();
  });

  it("finish 后的迟到 turn 事件不得重建 scope 或幽灵气泡", async () => {
    await boot();
    setActiveConversationId("conv-1");
    const oldInline = inlineIdentity("turn-finished-inline", "attempt-finished-inline");
    send(oldInline, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "finished-inline-assistant",
      delta: "已完成的旧回答",
      ts: 100,
    });
    send(oldInline, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      ts: 110,
    });
    const completedMessages = messages();

    send(oldInline, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "finished-inline-assistant",
      delta: "不应追加",
      ts: 120,
    });
    send(oldInline, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "finished-inline-phantom",
      tool_call_id: "finished-inline-phantom-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 130,
    });

    expect(messages()).toHaveLength(completedMessages.length);
    expect(assistants()[0].content).toBe("已完成的旧回答");
    expect(cardOf("finished-inline-phantom-tool")).toBeUndefined();
  });

  it("超过旧上限的 live inline 仍合并原气泡并由自己的 finish 收工具", async () => {
    await boot();
    setActiveConversationId("conv-1");
    for (let i = 0; i < 12; i += 1) {
      send(inlineIdentity(`turn-inline-${i}`, `attempt-inline-${i}`), {
        kind: "text_delta",
        conversation_id: "conv-1",
        message_id: `inline-assistant-${i}`,
        delta: `inline-${i}-a`,
        ts: 100 + i,
      });
    }
    const oldest = inlineIdentity("turn-inline-0", "attempt-inline-0");
    send(oldest, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "inline-assistant-0",
      delta: "-b",
      ts: 200,
    });
    send(oldest, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "inline-assistant-0",
      tool_call_id: "inline-0-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 210,
    });
    send(oldest, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      ts: 220,
    });

    expect(
      assistants().filter((message) => message.content.startsWith("inline-0-")),
    ).toHaveLength(1);
    expect(assistants()[0]).toMatchObject({
      content: "inline-0-a-b",
      hiddenInChat: true,
    });
    expect(cardOf("inline-0-tool")?.toolCalls).toMatchObject([
      { id: "inline-0-tool", status: "error", error: "已停止" },
    ]);
  });
});

describe("inlineTurnActivity LRU", () => {
  it("持续心跳会刷新保留顺序与最近活跃时刻，不被容量淘汰", () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000);
    noteInlineTurnActivity("attempt-active");
    vi.setSystemTime(2_000);
    for (let i = 0; i < 31; i += 1) {
      noteInlineTurnActivity(`attempt-other-${i}`);
    }
    vi.setSystemTime(3_000);
    noteInlineTurnActivity("attempt-active");
    noteInlineTurnActivity("attempt-other-31");

    expect(getInlineTurnActivityAt("attempt-active")).toBe(3_000);
    expect(getInlineTurnActivityAt("attempt-other-0")).toBeUndefined();
  });
});


describe("minor Task7 身份边界", () => {
  it("缺 turn_id 的显式 IM 文本不得认领桌面回合", async () => {
    await boot();
    setActiveConversationId("conv-1");
    setTurnContext("cs_d", "conv-1", 100);
    send({ turn_origin: "im" }, { kind: "text_delta", conversation_id: "conv-1", message_id: "bad", delta: "错误归属", ts: 101 });
    expect(assistants()).toHaveLength(0);
  });
  it("live 历史 inline 阻止 legacy finish 全局收尾", async () => {
    await boot();
    setActiveConversationId("conv-1");
    send(inlineIdentity("old", "attempt-old"), { kind: "text_delta", conversation_id: "conv-1", message_id: "old-msg", delta: "分析中", ts: 101 });
    useStore.getState().setLLMStreaming(true);
    send(null, { kind: "chat_finished", conversation_id: "conv-1", finish_reason: "stop", ts: 102 });
    expect(useStore.getState().llmStreaming).toBe(true);
    expect(listenerSideEffects.settleQueueTurn).not.toHaveBeenCalled();
  });
});


describe("queue 工具归属", () => {
  it("IM完成与桌面同tool id不得给桌面queue计账", async () => {
    await boot();
    setActiveConversationId("conv-1");
    const desktop = desktopIdentity(setTurnContext("cs_d", "conv-1", 100));
    send(desktop, { kind: "tool_call_started", conversation_id: "conv-1", message_id: "desktop-msg", tool_call_id: "shared-tool", name: "terminal_write", args: {}, ts: 101 });
    const im = imCommit("conv-1", "im-1", 102);
    send(im, { kind: "tool_call_started", conversation_id: "conv-1", message_id: "im-msg", tool_call_id: "shared-tool", name: "terminal_write", args: {}, ts: 103 });
    send(im, { kind: "tool_call_completed", conversation_id: "conv-1", message_id: "im-msg", tool_call_id: "shared-tool", result: { output: "ok" }, error: null, ts: 104 });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(listenerSideEffects.noteQueueToolCall).not.toHaveBeenCalled();
    send(desktop, { kind: "tool_call_completed", conversation_id: "conv-1", message_id: "desktop-msg", tool_call_id: "shared-tool", result: { output: "ok" }, error: null, ts: 105 });
    await vi.waitFor(() => expect(listenerSideEffects.noteQueueToolCall).toHaveBeenCalledExactlyOnceWith("terminal_write", true, null));
  });
});


it("stop后旧identified commit不能解锁drop闸或重复上屏", async () => {
  await boot();
  setActiveConversationId("conv-old");
  const desktop = desktopIdentity(setTurnContext("cs-old", "conv-old", 100));
  useStore.getState().pushMessage({ role: "user", content: "原输入" });
  useStore.getState().setLLMStreaming(true);
  stopAgent();
  send(desktop, { kind: "user_message_committed", conversation_id: "conv-old", message_id: "old-user", content: "原输入", ts: 101 });
  send(null, { kind: "text_delta", conversation_id: "conv-old", message_id: "old-answer", delta: "迟到尾巴", ts: 102 });
  expect(messages().filter((m) => m.role === "user")).toHaveLength(1);
  expect(assistants()).toHaveLength(0);
  expect(useStore.getState().llmStreaming).toBe(false);
});


it("desktop finish后同代external finish只settle一次；后续external仍可收尾", async () => {
  await boot();
  setActiveConversationId("conv-1");
  const desktop = desktopIdentity(setTurnContext("cs", "conv-1", 100));
  const im = imCommit("conv-1", "im-overlap", 101);
  send(desktop, { kind: "chat_finished", conversation_id: "conv-1", finish_reason: "stop", ts: 102 });
  await new Promise((resolve) => setTimeout(resolve, 0));
  send(im, { kind: "chat_finished", conversation_id: "conv-1", finish_reason: "stop", ts: 103 });
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(listenerSideEffects.settleQueueTurn).toHaveBeenCalledTimes(1);
  const next = imCommit("conv-1", "im-next", 104);
  send(next, { kind: "chat_finished", conversation_id: "conv-1", finish_reason: "stop", ts: 105 });
  await vi.waitFor(() => expect(listenerSideEffects.settleQueueTurn).toHaveBeenCalledTimes(2));
});


it("其他会话历史inline的文本、工具、warnings不得写入当前messages", async () => {
  await boot();
  setActiveConversationId("conv-new");
  const old = inlineIdentity("old-turn", "old-attempt");
  send(old, { kind: "text_delta", conversation_id: "conv-old", message_id: "old-msg", delta: "旧会话文本", ts: 100 });
  send(old, { kind: "tool_call_started", conversation_id: "conv-old", message_id: "old-msg", tool_call_id: "old-tool", name: "probe_env", args: {}, ts: 101 });
  send(old, { kind: "chat_finished", conversation_id: "conv-old", finish_reason: "stop", warnings: ["旧会话提示"], ts: 102 });
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(messages()).toHaveLength(0);
  expect(listenerSideEffects.settleQueueTurn).not.toHaveBeenCalled();
});


describe("起跑前失败释放desktop ownership", () => {
  it.each(["IPC disconnected", "entitlement:expired", "keychain:unavailable"])("建会话拒绝 %s 释放pending且不误清新回合", async (error) => {
    await boot();
    invokeMock.mockImplementation(async (command) => {
      if (command === "llm_new_conversation") throw new Error(error);
      return undefined;
    });
    await expect(runAgent({ userText: "测试问题" })).rejects.toThrow(error);
    expect(useStore.getState().llmStreaming).toBe(false);
    // 真正的legacy finish只有pending ownership已释放才能生效。
    useStore.getState().setLLMStreaming(true);
    send(null, { kind: "chat_finished", conversation_id: "conv-after-failure", finish_reason: "stop", ts: 102 });
    expect(useStore.getState().llmStreaming).toBe(false);

    let rejectOld!: (error: Error) => void;
    invokeMock.mockImplementation(async (command) => {
      if (command === "llm_new_conversation") return new Promise<string>((_, reject) => { rejectOld = reject; });
      return undefined;
    });
    const old = runAgent({ userText: "旧问题" });
    const rejected = expect(old).rejects.toThrow(error);
    stopAgent();
    setActiveConversationId("conv-new");
    await expect(runAgent({ userText: "新问题" })).resolves.toBe("started");
    rejectOld(new Error(error));
    await rejected;
    expect(useStore.getState().llmStreaming).toBe(true);
    send(null, { kind: "chat_finished", conversation_id: "conv-other", finish_reason: "stop", ts: 201 });
    expect(useStore.getState().llmStreaming).toBe(true);
  });
});


it.each(["conversation", "host", "image"] as const)("%s起跑await废弃仅释放自己的pending ownership", async (phase) => {
  await boot();
  if (phase !== "conversation") setActiveConversationId("conv-old");
  let complete!: () => void;
  invokeMock.mockImplementation(async (command) => {
    if (command === ({ conversation: "llm_new_conversation", host: "llm_conv_busy", image: "image_attachments_stage" }[phase])) {
      return new Promise((resolve) => { complete = () => resolve(phase === "conversation" ? "conv-old" : phase === "image" ? [] : false); });
    }
    if (command === "llm_chat") return "new-user";
    return undefined;
  });
  const old = runAgent({
    userText: "旧问题",
    ...(phase === "host" ? { messageKind: "host" as const } : {}),
    ...(phase === "image" ? { images: [{ mime: "image/png" as const, dataUrl: "data:image/png;base64,YQ==", bytes: 1 }] } : {}),
  });
  await vi.waitFor(() => expect(complete).toBeTypeOf("function"));
  stopAgent();
  setActiveConversationId("conv-new");
  await expect(runAgent({ userText: "新问题" })).resolves.toBe("started");
  complete();
  await expect(old).resolves.toBe("failed");
  expect(useStore.getState().currentConversationId).toBe("conv-new");
  expect(useStore.getState().llmStreaming).toBe(true);
});

it("host preflight busy释放pending ownership并允许原IM收尾", async () => {
  await boot();
  setActiveConversationId("conv-1");
  const im = imCommit("conv-1", "im-running", 100);
  invokeMock.mockImplementation(async (command) => command === "llm_conv_busy" ? true : undefined);
  await expect(runAgent({ userText: "host检查", messageKind: "host" })).resolves.toBe("busy");
  expect(useStore.getState().llmStreaming).toBe(false);
  useStore.getState().setLLMStreaming(true);
  send(im, { kind: "chat_finished", conversation_id: "conv-1", finish_reason: "stop", ts: 102 });
  expect(useStore.getState().llmStreaming).toBe(false);
});
