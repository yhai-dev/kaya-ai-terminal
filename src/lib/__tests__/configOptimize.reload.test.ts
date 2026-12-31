import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { sendLlmEvent } from "../../test/setup";

const fireHostTurnGuardedMock = vi.hoisted(() => vi.fn());
vi.mock("../hostTurn", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../hostTurn")>();
  return { ...orig, fireHostTurnGuarded: fireHostTurnGuardedMock };
});
vi.mock("../codingMode", () => ({
  clearCodingModeForNewSession: vi.fn(),
}));
vi.mock("../handoffDispatch", () => ({
  settleQueueTurn: vi.fn(),
  noteQueueToolCall: vi.fn(),
  noteQueueGrantRequested: vi.fn(),
}));

const PROPOSAL = {
  kind: "agent_config_optimize_proposed",
  conversation_id: "conv-1",
  proposal_id: "p_reload",
  agent_id: "kimi-code",
  path: "/home/u/.kimi-code/config.toml",
  items: [
    {
      key_path: "loop_control.reserved_context_size",
      current: 50000,
      proposed: 80000,
      grade: "doc",
      reason: "官方推荐",
      source_kind: "doc",
      source_ref: "docs/agents/kimi-code/config-files.md",
      group: "actionable",
    },
  ],
};

type TestModules = {
  store: typeof import("../store");
  listener: typeof import("../llmEventListener");
  config: typeof import("../configOptimize");
  unlisten: () => void;
};

let attemptIds: string[] = [];
let current: TestModules | null = null;

async function boot(): Promise<TestModules> {
  const [store, listener, config] = await Promise.all([
    import("../store"),
    import("../llmEventListener"),
    import("../configOptimize"),
  ]);
  config.__resetConfigOptimizeForTests();
  store.useStore.setState({
    messages: [],
    currentConversationId: "conv-1",
    configOptimizeInline: {},
  });
  const unlisten = await listener.registerLlmEventListener();
  current = { store, listener, config, unlisten };
  return current;
}

async function reload(previous: TestModules): Promise<TestModules> {
  await vi.dynamicImportSettled();
  previous.unlisten();
  previous.config.__resetConfigOptimizeForTests();
  vi.resetModules();
  return boot();
}

async function abortInlineTurn(modules: TestModules, startMs: number) {
  await modules.config.analyzeAgentConfig("kimi-code", "settings");
  const attemptId = attemptIds[0];
  const turnId = modules.listener.setTurnContext(
    "cs_inline",
    "conv-1",
    startMs,
    "kimi-code",
    attemptId,
  );
  modules.listener.clearTurnContext();
  return { attemptId, turnId };
}

type TurnIdentity = {
  turn_id: string;
  turn_origin: "desktop" | "im";
  inline_optimize_attempt_id?: string;
};

function sendTurnEvent(identity: TurnIdentity, event: Record<string, unknown>) {
  sendLlmEvent({ ...identity, ...event });
}

function inlineIdentity(turn: { attemptId: string; turnId: string }): TurnIdentity {
  return {
    turn_id: turn.turnId,
    turn_origin: "desktop",
    inline_optimize_attempt_id: turn.attemptId,
  };
}

function sendInlineEventChain(turn: { attemptId: string; turnId: string }, ts: number) {
  const identity = inlineIdentity(turn);
  sendTurnEvent(identity, {
    kind: "user_message_committed",
    conversation_id: "conv-1",
    message_id: "inline-user",
    content: "旧 inline 输入",
    ts: ts + 10,
  });
  sendTurnEvent(identity, {
    kind: "text_delta",
    conversation_id: "conv-1",
    message_id: "inline-assistant",
    delta: "旧 inline 回答",
    ts: ts + 20,
  });
  sendTurnEvent(identity, {
    kind: "reasoning_delta",
    conversation_id: "conv-1",
    message_id: "inline-assistant",
    delta: "旧 inline 推理",
    ts: ts + 30,
  });
  sendTurnEvent(identity, {
    kind: "tool_call_started",
    conversation_id: "conv-1",
    message_id: "inline-assistant",
    tool_call_id: "inline-tool",
    name: "run_shell",
    args: { command: "pwd" },
    ts: ts + 40,
  });
  sendTurnEvent(identity, {
    kind: "tool_call_completed",
    conversation_id: "conv-1",
    message_id: "inline-assistant",
    tool_call_id: "inline-tool",
    result: { output: "/tmp", metadata: { exitCode: 0 }, redactions: [] },
    ts: ts + 50,
  });
  sendTurnEvent(identity, {
    kind: "chat_finished",
    conversation_id: "conv-1",
    finish_reason: "stop",
    warnings: ["旧 inline 警告"],
    ts: ts + 60,
  });
}

function startImTurn(turnId: string, ts: number): TurnIdentity {
  const identity: TurnIdentity = { turn_id: turnId, turn_origin: "im" };
  sendTurnEvent(identity, {
    kind: "user_message_committed",
    conversation_id: "conv-1",
    message_id: `${turnId}-user`,
    content: "IM 新输入",
    ts,
  });
  sendTurnEvent(identity, {
    kind: "text_delta",
    conversation_id: "conv-1",
    message_id: `${turnId}-assistant`,
    delta: "IM 前半",
    ts: ts + 10,
  });
  sendTurnEvent(identity, {
    kind: "tool_call_started",
    conversation_id: "conv-1",
    message_id: `${turnId}-assistant`,
    tool_call_id: `${turnId}-tool`,
    name: "run_shell",
    args: { command: "pwd" },
    ts: ts + 20,
  });
  return identity;
}

function appendImDelta(identity: TurnIdentity, ts: number) {
  sendTurnEvent(identity, {
    kind: "text_delta",
    conversation_id: "conv-1",
    message_id: `${identity.turn_id}-assistant`,
    delta: "IM 后半",
    ts,
  });
}

function finishTurn(identity: TurnIdentity, ts: number) {
  sendTurnEvent(identity, {
    kind: "chat_finished",
    conversation_id: "conv-1",
    finish_reason: "stop",
    ts,
  });
}

function cards(modules: TestModules) {
  return modules.store.useStore
    .getState()
    .messages.filter((message) => message.configOptimizeProposal);
}

describe("configOptimize 提案归属 — 页面重载", () => {
  beforeEach(() => {
    attemptIds = [];
    current = null;
    fireHostTurnGuardedMock.mockReset().mockResolvedValue("started");
    vi.spyOn(crypto, "randomUUID").mockImplementation(() => {
      const id = `attempt-${attemptIds.length}`;
      attemptIds.push(id);
      return id as ReturnType<typeof crypto.randomUUID>;
    });
  });

  afterEach(async () => {
    await vi.dynamicImportSettled();
    current?.unlisten();
    current?.listener.__resetLlmListenerForTests();
    current?.config.__resetConfigOptimizeForTests();
    current = null;
    vi.restoreAllMocks();
  });

  it("旧 inline 提案在重载后的普通回合期间到达，仍只进设置页", async () => {
    let modules = await boot();
    const t0 = Date.now();
    const oldTurn = await abortInlineTurn(modules, t0);

    modules = await reload(modules);
    modules.listener.setTurnContext("cs_chat", "conv-1", t0 + 100);
    sendLlmEvent({
      ...PROPOSAL,
      turn_origin: "desktop",
      turn_id: oldTurn.turnId,
      inline_optimize_attempt_id: oldTurn.attemptId,
      ts: t0 + 200,
    });

    await vi.waitFor(() => expect(cards(modules)).toHaveLength(1));
    expect(cards(modules)[0].hiddenInChat).toBe(true);
    expect(cards(modules)[0].configOptimizeProposal?.origin).toBe("settings");
  });

  it("旧 inline finish 后的合法迟到提案仍进设置页", async () => {
    let modules = await boot();
    const t0 = Date.now();
    const oldTurn = await abortInlineTurn(modules, t0);

    modules = await reload(modules);
    finishTurn(inlineIdentity(oldTurn), t0 + 100);
    sendLlmEvent({
      ...PROPOSAL,
      turn_origin: "desktop",
      turn_id: oldTurn.turnId,
      inline_optimize_attempt_id: oldTurn.attemptId,
      ts: t0 + 200,
    });

    await vi.waitFor(() => expect(cards(modules)).toHaveLength(1));
    expect(cards(modules)[0].hiddenInChat).toBe(true);
    expect(cards(modules)[0].configOptimizeProposal?.origin).toBe("settings");
  });

  it("旧 inline 提案在重载后没有任何后续回合时到达，仍只进设置页", async () => {
    let modules = await boot();
    const t0 = Date.now();
    const oldTurn = await abortInlineTurn(modules, t0);

    modules = await reload(modules);
    sendLlmEvent({
      ...PROPOSAL,
      turn_origin: "desktop",
      turn_id: oldTurn.turnId,
      inline_optimize_attempt_id: oldTurn.attemptId,
      ts: t0 + 200,
    });

    await vi.waitFor(() => expect(cards(modules)).toHaveLength(1));
    expect(cards(modules)[0].hiddenInChat).toBe(true);
    expect(cards(modules)[0].configOptimizeProposal?.origin).toBe("settings");
  });

  it("重载后来路明确的普通提案不凭时间戳归入新 inline 回合", async () => {
    let modules = await boot();
    modules = await reload(modules);
    const t0 = Date.now();
    modules.listener.setTurnContext(
      "cs_inline_new",
      "conv-1",
      t0,
      "kimi-code",
      "attempt-new-inline",
    );

    sendLlmEvent({
      ...PROPOSAL,
      turn_origin: "desktop",
      turn_id: "turn-from-old-chat",
      ts: t0 + 200,
    });

    await vi.waitFor(() => expect(cards(modules)).toHaveLength(1));
    expect(cards(modules)[0].hiddenInChat).toBeUndefined();
    expect(cards(modules)[0].configOptimizeProposal?.origin).toBeUndefined();
  });

  it("重载后无新回合时旧 inline 全事件链仍隐藏并按原消息合并", async () => {
    let modules = await boot();
    const t0 = Date.now();
    const oldTurn = await abortInlineTurn(modules, t0);

    modules = await reload(modules);
    sendInlineEventChain(oldTurn, t0 + 100);

    const messages = modules.store.useStore.getState().messages;
    expect(messages).toHaveLength(3);
    expect(messages).toMatchObject([
      {
        role: "user",
        content: "旧 inline 输入",
        hiddenInChat: true,
      },
      {
        role: "assistant",
        content: "旧 inline 回答",
        reasoning: "旧 inline 推理",
        hiddenInChat: true,
        toolCalls: [
          {
            id: "inline-tool",
            name: "run_shell",
            status: "done",
            output: "/tmp",
          },
        ],
      },
      {
        role: "system",
        content: "⚠️ 旧 inline 警告",
        kind: "warning",
        hiddenInChat: true,
      },
    ]);
    expect(messages[1].toolCalls).toHaveLength(1);
  });

  it("重载后新 IM 在途时旧 inline 全事件链只隐藏落地且不污染 IM", async () => {
    let modules = await boot();
    const t0 = Date.now();
    const oldTurn = await abortInlineTurn(modules, t0);

    modules = await reload(modules);
    const imTurn = startImTurn("im-after-reload", t0 + 100);
    sendInlineEventChain(oldTurn, t0 + 200);
    appendImDelta(imTurn, t0 + 300);

    const messages = modules.store.useStore.getState().messages;
    const visible = messages.filter((message) => !message.hiddenInChat);
    expect(visible).toHaveLength(2);
    expect(visible).toMatchObject([
      { role: "user", content: "IM 新输入" },
      {
        role: "assistant",
        content: "IM 前半IM 后半",
        toolCalls: [
          {
            id: "im-after-reload-tool",
            status: "running",
          },
        ],
      },
    ]);
    expect(messages.filter((message) => message.hiddenInChat)).toHaveLength(3);
    expect(messages).toMatchObject([
      {},
      {},
      { role: "user", content: "旧 inline 输入", hiddenInChat: true },
      {
        role: "assistant",
        content: "旧 inline 回答",
        reasoning: "旧 inline 推理",
        hiddenInChat: true,
        toolCalls: [{ id: "inline-tool", status: "done", output: "/tmp" }],
      },
      {
        role: "system",
        content: "⚠️ 旧 inline 警告",
        kind: "warning",
        hiddenInChat: true,
      },
    ]);
  });

  it("inline A 中止后的迟到 finish 不收新 IM B，B 自己 finish 才收尾", async () => {
    const modules = await boot();
    const t0 = Date.now();
    const oldTurn = await abortInlineTurn(modules, t0);
    const imTurn = startImTurn("im-after-abort", t0 + 100);
    modules.store.useStore.getState().setLLMStreaming(true);

    sendTurnEvent(inlineIdentity(oldTurn), {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "aborted",
      ts: t0 + 200,
    });

    expect(modules.store.useStore.getState().llmStreaming).toBe(true);
    expect(modules.store.useStore.getState().messages).toMatchObject([
      { role: "user", content: "IM 新输入" },
      {
        role: "assistant",
        content: "IM 前半",
        toolCalls: [{ id: "im-after-abort-tool", status: "running" }],
      },
    ]);

    appendImDelta(imTurn, t0 + 300);
    const assistants = modules.store.useStore
      .getState()
      .messages.filter((message) => message.role === "assistant");
    expect(assistants).toHaveLength(1);
    expect(assistants[0].content).toBe("IM 前半IM 后半");

    finishTurn(imTurn, t0 + 400);
    const finishedAssistant = modules.store.useStore
      .getState()
      .messages.find((message) => message.role === "assistant");
    expect(modules.store.useStore.getState().llmStreaming).toBe(false);
    expect(finishedAssistant?.toolCalls).toMatchObject([
      { id: "im-after-abort-tool", status: "error", error: "已停止" },
    ]);
  });

  it("历史 inline 的 error finish 只落隐藏横幅，不收新 IM 回合", async () => {
    let modules = await boot();
    const t0 = Date.now();
    const oldTurn = await abortInlineTurn(modules, t0);

    modules = await reload(modules);
    const imTurn = startImTurn("im-error-peer", t0 + 100);
    modules.store.useStore.getState().setLLMStreaming(true);

    sendTurnEvent(inlineIdentity(oldTurn), {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "error",
      error: "network error: connection reset by peer",
      ts: t0 + 200,
    });

    // 旧 inline 的 error 只落**隐藏**横幅:streaming / 工具 / 气泡都不动。
    expect(modules.store.useStore.getState().llmStreaming).toBe(true);
    const banners = modules.store.useStore
      .getState()
      .messages.filter((message) => message.role === "system");
    expect(banners).toHaveLength(1);
    expect(banners[0]).toMatchObject({ kind: "error", hiddenInChat: true });
    expect(
      modules.store.useStore
        .getState()
        .messages.find((message) => message.role === "assistant"),
    ).toMatchObject({
      toolCalls: [{ id: "im-error-peer-tool", status: "running" }],
    });

    appendImDelta(imTurn, t0 + 300);
    const assistants = modules.store.useStore
      .getState()
      .messages.filter((message) => message.role === "assistant");
    expect(assistants).toHaveLength(1);
    expect(assistants[0].content).toBe("IM 前半IM 后半");
  });

  it("同会话新 IM 回合开始后，旧桌面回合的 finish 不碰新回合的工具与气泡", async () => {
    const modules = await boot();
    const t0 = Date.now();
    const desktopTurnId = modules.listener.setTurnContext(
      "cs_old_desktop",
      "conv-1",
      t0,
    );
    const oldDesktop = { turn_id: desktopTurnId, turn_origin: "desktop" as const };
    sendTurnEvent(oldDesktop, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "old-desktop-assistant",
      delta: "旧桌面回答",
      ts: t0 + 10,
    });
    const imTurn = startImTurn("im-supersedes", t0 + 100);
    modules.store.useStore.getState().setLLMStreaming(true);

    // 同步的新 IM 回合不改变 llmStreaming 的持有者(桌面回合在回合入口
    // 置位它)⇒ 桌面回合自己的 finish 仍然关灯;但它只收自己的卡片与
    // 映射,更新的 IM 回合工具 / 气泡原样不动。
    sendTurnEvent(oldDesktop, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "aborted",
      ts: t0 + 200,
    });
    expect(modules.store.useStore.getState().llmStreaming).toBe(false);
    const imAssistant = modules.store.useStore
      .getState()
      .messages.find((message) => message.content === "IM 前半");
    expect(imAssistant?.toolCalls).toMatchObject([
      { id: "im-supersedes-tool", status: "running" },
    ]);

    // 不匹配身份的普通旧事件同样不得串进新回合气泡(即使 message_id 撞上)。
    sendTurnEvent(
      { turn_id: "turn-unknown-old", turn_origin: "desktop" },
      {
        kind: "text_delta",
        conversation_id: "conv-1",
        message_id: "im-supersedes-assistant",
        delta: "旧回合尾巴",
        ts: t0 + 250,
      },
    );
    appendImDelta(imTurn, t0 + 300);
    const imReplies = modules.store.useStore
      .getState()
      .messages.filter((message) => message.content.startsWith("IM 前半"));
    expect(imReplies).toHaveLength(1);
    expect(imReplies[0].content).toBe("IM 前半IM 后半");
  });

  it("同会话外部回合并存：IM 先收尾不提前关灯，桌面收尾才落 false", async () => {
    const modules = await boot();
    const t0 = Date.now();
    const desktopTurnId = modules.listener.setTurnContext(
      "cs_old_desktop2",
      "conv-1",
      t0,
    );
    const oldDesktop = { turn_id: desktopTurnId, turn_origin: "desktop" as const };
    const imTurn = startImTurn("im-both", t0 + 100);
    modules.store.useStore.getState().setLLMStreaming(true);

    // 单一 llmStreaming 的所有权规则(2026-10-25 fix round 1):只有
    // 「最后收尾的回合」关灯 —— 桌面回合仍在跑,IM 先收尾不得提前关灯。
    finishTurn(imTurn, t0 + 200);
    expect(modules.store.useStore.getState().llmStreaming).toBe(true);
    // IM 自己的卡片照常收尾(它自己的 finish 收自己的工具)。
    expect(
      modules.store.useStore
        .getState()
        .messages.find((message) => message.content === "IM 前半"),
    ).toMatchObject({
      toolCalls: [{ id: "im-both-tool", status: "error", error: "已停止" }],
    });

    // 桌面回合收尾(最后一个)才落 false;IM 回合的落地消息不受影响。
    sendTurnEvent(oldDesktop, {
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "aborted",
      ts: t0 + 300,
    });
    expect(modules.store.useStore.getState().llmStreaming).toBe(false);
  });

  it("重载后普通桌面新回合保持可见，旧 inline 事件与新 finish 各自隔离", async () => {
    let modules = await boot();
    const t0 = Date.now();
    const oldTurn = await abortInlineTurn(modules, t0);

    modules = await reload(modules);
    const desktopTurn: TurnIdentity = {
      turn_id: modules.listener.setTurnContext("cs_desktop", "conv-1", t0 + 100),
      turn_origin: "desktop",
    };
    sendTurnEvent(desktopTurn, {
      kind: "user_message_committed",
      conversation_id: "conv-1",
      message_id: "desktop-user",
      content: "桌面新输入",
      ts: t0 + 110,
    });
    sendTurnEvent(desktopTurn, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "desktop-assistant",
      delta: "桌面前半",
      ts: t0 + 120,
    });
    sendTurnEvent(desktopTurn, {
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "desktop-assistant",
      tool_call_id: "desktop-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: t0 + 130,
    });
    modules.store.useStore.getState().setLLMStreaming(true);

    sendInlineEventChain(oldTurn, t0 + 200);
    expect(
      modules.store.useStore.getState().messages.filter((message) => message.hiddenInChat),
    ).toHaveLength(3);
    expect(modules.store.useStore.getState().llmStreaming).toBe(true);
    // Task 1 deferred gap:旧 inline finish 之后**立刻**断言新桌面回合的
    // 工具仍是 running —— 只靠末尾「桌面自己 finish → error」的断言会
    // 掩盖「旧 finish 提前把新回合工具标成已停止」的回归。
    const desktopAssistantAfterOldFinish = modules.store.useStore
      .getState()
      .messages.find((message) => message.content.startsWith("桌面前半"));
    expect(desktopAssistantAfterOldFinish?.toolCalls).toMatchObject([
      { id: "desktop-tool", status: "running" },
    ]);

    sendTurnEvent(desktopTurn, {
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "desktop-assistant",
      delta: "桌面后半",
      ts: t0 + 300,
    });
    finishTurn(desktopTurn, t0 + 400);

    const messages = modules.store.useStore.getState().messages;
    const visible = messages.filter((message) => !message.hiddenInChat);
    expect(visible).toHaveLength(2);
    expect(visible).toMatchObject([
      { role: "user", content: "桌面新输入" },
      {
        role: "assistant",
        content: "桌面前半桌面后半",
        toolCalls: [{ id: "desktop-tool", status: "error", error: "已停止" }],
      },
    ]);
    expect(messages.filter((message) => message.hiddenInChat)).toHaveLength(3);
    expect(modules.store.useStore.getState().llmStreaming).toBe(false);
  });

  it("重载并切换到另一会话后，旧 inline 全链仍隐藏且不污染新桌面", async () => {
    let modules = await boot();
    const t0 = Date.now();
    const oldTurn = await abortInlineTurn(modules, t0);

    modules = await reload(modules);
    modules.listener.setActiveConversationId("conv-2");
    const desktopTurn: TurnIdentity = {
      turn_id: modules.listener.setTurnContext("cs_desktop_2", "conv-2", t0 + 100),
      turn_origin: "desktop",
    };
    sendTurnEvent(desktopTurn, {
      kind: "user_message_committed",
      conversation_id: "conv-2",
      message_id: "desktop-2-user",
      content: "另一会话的新输入",
      ts: t0 + 110,
    });
    sendTurnEvent(desktopTurn, {
      kind: "text_delta",
      conversation_id: "conv-2",
      message_id: "desktop-2-assistant",
      delta: "另一会话的新回答",
      ts: t0 + 120,
    });
    sendTurnEvent(desktopTurn, {
      kind: "tool_call_started",
      conversation_id: "conv-2",
      message_id: "desktop-2-assistant",
      tool_call_id: "desktop-2-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: t0 + 130,
    });
    modules.store.useStore.getState().setLLMStreaming(true);

    sendInlineEventChain(oldTurn, t0 + 200);

    const messages = modules.store.useStore.getState().messages;
    expect(messages.filter((message) => message.hiddenInChat)).toHaveLength(0);
    expect(messages.filter((message) => !message.hiddenInChat)).toMatchObject([
      { role: "user", content: "另一会话的新输入" },
      {
        role: "assistant",
        content: "另一会话的新回答",
        toolCalls: [{ id: "desktop-2-tool", status: "running" }],
      },
    ]);
    expect(modules.store.useStore.getState().llmStreaming).toBe(true);
  });

  it("无身份 legacy finish 只在没有已识别活动回合时走旧收尾", async () => {
    const modules = await boot();
    const t0 = Date.now();
    const imTurn = startImTurn("im-identified", t0);
    modules.store.useStore.getState().setLLMStreaming(true);

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      warnings: ["legacy 迟到警告"],
      ts: t0 + 100,
    });

    expect(modules.store.useStore.getState().llmStreaming).toBe(true);
    expect(modules.store.useStore.getState().messages).toHaveLength(2);
    expect(modules.store.useStore.getState().messages[1].toolCalls).toMatchObject([
      { id: "im-identified-tool", status: "running" },
    ]);

    appendImDelta(imTurn, t0 + 200);
    expect(
      modules.store.useStore
        .getState()
        .messages.filter((message) => message.role === "assistant"),
    ).toHaveLength(1);
    finishTurn(imTurn, t0 + 300);

    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv-1",
      message_id: "legacy-user",
      content: "legacy 输入",
      ts: t0 + 400,
    });
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv-1",
      message_id: "legacy-assistant",
      delta: "legacy 回答",
      ts: t0 + 410,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv-1",
      message_id: "legacy-assistant",
      tool_call_id: "legacy-tool",
      name: "run_shell",
      args: { command: "pwd" },
      ts: t0 + 420,
    });
    modules.store.useStore.getState().setLLMStreaming(true);
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      warnings: ["legacy 自然警告"],
      ts: t0 + 500,
    });

    const messages = modules.store.useStore.getState().messages;
    const legacyAssistant = messages.find((message) => message.content === "legacy 回答");
    expect(modules.store.useStore.getState().llmStreaming).toBe(false);
    expect(legacyAssistant?.toolCalls).toMatchObject([
      { id: "legacy-tool", status: "error", error: "已停止" },
    ]);
    const legacyWarning = messages.find(
      (message) => message.content === "⚠️ legacy 自然警告",
    );
    expect(legacyWarning).toMatchObject({ role: "system", kind: "warning" });
    expect(legacyWarning?.hiddenInChat).toBeUndefined();
  });
});
