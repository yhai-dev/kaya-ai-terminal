import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invokeMock, listenMock, sendLlmEvent } from "../../test/setup";
import { useStore } from "../store";
import * as llmListenerModule from "../llmEventListener";
import { cancelPendingLlmListenerInstall, registerLlmEventListener } from "../llmEventListener";
import { stopAgent } from "../llm";
import { loadModelLibraryIntoStore } from "../modelProfiles";
import { ownerViewId, recoveryTicket, saveRecoveryTicket, clearRecoveryTicket, type TurnIdentity, type TurnSnapshot } from "../turnRecovery";
import { toast } from "../toast";
import i18n from "i18next";
import {
  __forgetModelRejectionFallbackMemoryForTests,
  restoreTurnDisplay,
} from "../turnRecoveryDisplay";
const effects = vi.hoisted(() => ({ settleQueueTurn: vi.fn(), noteQueueToolCall: vi.fn(), noteQueueGrantRequested: vi.fn() }));
vi.mock("../handoffDispatch", () => effects);
vi.mock("../codingMode", () => ({ clearCodingModeForNewSession: vi.fn() }));
let unlisten: (() => void) | undefined;
let identity: TurnIdentity;
const event = (seq: number, kind: string, fields = {}) => ({ kind, conversation_id: "conv", turn_id: "turn", turn_origin: "desktop", turn_identity: identity, event_seq: seq, message_id: "msg", ts: seq, ...fields });
function snapshot(text: string, seq: number, finished = false): TurnSnapshot {
  return { identity, live: !finished, current_holder: true, ui_finished: finished, watermark: seq, display_events: [{ kind: "text_delta", message_id: "msg", delta: text }, ...(finished ? [{ kind: "chat_finished" }] : [])] };
}
function recovery(turn: TurnSnapshot) { return { process_epoch: "epoch", watermark: turn.watermark, turns: [turn], messages: [], recovery_unavailable: false }; }
beforeEach(() => {
  identity = { process_epoch: "epoch", runtime_turn_id: "runtime", conversation_id: "conv", turn_id: "turn", turn_origin: "desktop", owner_view_id: ownerViewId(), chat_session_id: "session", inline_optimize_attempt_id: null };
  useStore.setState({ chatSessionId: "session", currentConversationId: "conv", messages: [], llmStreaming: false, pendingChatThread: null });
  useStore.getState().pushMessage({ role: "assistant", content: "你", turnIdentity: identity, rustMessageId: "msg", lastEventSeq: 1 });
  saveRecoveryTicket({ ...identity, chat_session_id: "session", owner_view_id: identity.owner_view_id!, turn_id: "turn" });
  for (const effect of Object.values(effects)) effect.mockClear();
  invokeMock.mockImplementation(async (command) => command === "llm_turn_lifecycle_snapshot" ? { process_epoch: "epoch", registry_revision: 1, watermark: 2, turns: [snapshot("你好", 2)] } : undefined);
});
afterEach(() => { unlisten?.(); unlisten = undefined; clearRecoveryTicket(); });

it.each(["turn", "stale"])("首发时重载只按精确提交事件清除恢复指纹 (%s)", async (turnId) => {
  useStore.setState({ pendingChatThread: {
    conversationId: "conv", chatSessionId: "session", resumeFingerprint: "a".repeat(64),
    attempt: { turnId, ownerViewId: ownerViewId() },
  } });
  const turn = snapshot("reply", 2);
  turn.display_events.unshift({ kind: "user_message_committed", message_id: "user", content: "continue" });
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? recovery(turn) : undefined);
  unlisten = await registerLlmEventListener();
  expect(useStore.getState().pendingChatThread === null).toBe(turnId === "turn");
  expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("llm_chat");
});

it("snapshot累计替换原气泡，监听空窗delta按水位恰好一次续写", async () => {
  let resolve!: (value: unknown) => void;
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? new Promise((done) => { resolve = done; }) : { process_epoch: "epoch", registry_revision: 1, watermark: 2, turns: [snapshot("你好", 2)] });
  const installing = registerLlmEventListener();
  await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
  sendLlmEvent(event(2, "text_delta", { delta: "好" }));
  sendLlmEvent(event(3, "text_delta", { delta: "！" }));
  resolve(recovery(snapshot("你好", 2)));
  unlisten = await installing;
  expect(useStore.getState().messages).toHaveLength(1);
  expect(useStore.getState().messages[0].content).toBe("你好！");
  expect(useStore.getState().llmStreaming).toBe(true);
  sendLlmEvent(event(3, "text_delta", { delta: "！" }));
  expect(useStore.getState().messages[0].content).toBe("你好！");
});

it.each(["attach 先完成", "模型库读取先完成"])("Codex 启动 %s 时按迁移前快照愈合并续写", async (order) => {
  const initial = useStore.getState();
  useStore.setState({
    activeModelId: "m_aaaa0001", legacyChatProfiles: [], modelLibrarySynced: true,

    llm: { ...initial.llm, model: "selected" },
  });
  let finishReading!: () => void;
  const turn = snapshot("你好", 2);
  invokeMock.mockImplementation(async (command) => {
    if (command === "model_library_list") return [{
      id: "p_aaaa0001", name: "fixture", legacy_entry_id: "m_aaaa0001",
      chat: { base_url: "https://fixture.invalid/v1" }, models: [{ id: "first" }, { id: "selected" }],
    }];
    if (command === "secret_get") {
      return new Promise((resolve) => { finishReading = () => resolve("fixture-key"); });
    }
    if (command === "llm_attach_current_turn") return recovery(turn);
    return undefined;
  });

  const loading = loadModelLibraryIntoStore({ preserveConversation: true });
  try {
    await vi.waitFor(() => expect(finishReading).toBeTypeOf("function"));
    expect(useStore.getState().llmStreaming).toBe(false);
    if (order === "attach 先完成") {
      unlisten = await registerLlmEventListener();
      expect(useStore.getState().llmStreaming).toBe(true);
      finishReading();
      await expect(loading).resolves.toBe("published");
    } else {
      finishReading();
      await expect(loading).resolves.toBe("published");
      unlisten = await registerLlmEventListener();
    }
    expect(useStore.getState()).toMatchObject({
      activeModelId: "p_aaaa0001:selected", currentConversationId: "conv", chatSessionId: "session",
      llmStreaming: true, llm: { model: "selected" },
    });
    sendLlmEvent(event(3, "text_delta", { delta: "！" }));
    expect(useStore.getState().messages[0].content).toBe("你好！");
    expect(invokeMock.mock.calls.filter(([command]) => command === "llm_chat" || command === "codex_runtime_prepare_switch")).toEqual([]);
  } finally {
    finishReading?.();
    await loading;
    useStore.setState(initial);
  }
});

it("attach空窗已完成只恢复显示，不重放queue收尾", async () => {
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? recovery(snapshot("最终文本", 4, true)) : undefined);
  unlisten = await registerLlmEventListener();
  expect(useStore.getState().messages[0].content).toBe("最终文本");
  expect(useStore.getState().llmStreaming).toBe(false);
  expect(effects.settleQueueTurn).not.toHaveBeenCalled();
  expect(effects.noteQueueToolCall).not.toHaveBeenCalled();
});

it.each(["stop", "session"])("%s抢先发生使旧attach结果失效", async (action) => {
  let resolve!: (value: unknown) => void;
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? new Promise((done) => { resolve = done; }) : undefined);
  const installing = registerLlmEventListener();
  await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
  if (action === "stop") stopAgent();
  else useStore.setState({ chatSessionId: "new-session", currentConversationId: "new-conv", messages: [] });
  resolve(recovery(snapshot("不应恢复", 2)));
  unlisten = await installing;
  expect(useStore.getState().messages.some((message) => message.content === "不应恢复")).toBe(false);
  expect(useStore.getState().llmStreaming).toBe(false);
});

it("无身份旧消息与无恢复票据不猜配、不启动模型请求", async () => {
  clearRecoveryTicket();
  useStore.setState({ messages: [{ id: "legacy", role: "assistant", content: "旧回答", createdAt: 1 }] });
  unlisten = await registerLlmEventListener();
  sendLlmEvent(event(2, "text_delta", { delta: "尾巴" }));
  expect(useStore.getState().messages[0].content).toBe("旧回答");
  expect(invokeMock.mock.calls.some(([command]) => command === "llm_attach_current_turn" || command === "llm_chat")).toBe(false);
});

it("silent的assistant_finished不凭message_id创造空回复气泡", async () => {
  useStore.setState({ messages: [] });
  const turn = snapshot("", 3, true);
  turn.display_events = [{ kind: "assistant_finished", message_id: "silent-message" }, { kind: "chat_finished" }];
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? recovery(turn) : undefined);
  unlisten = await registerLlmEventListener();
  expect(useStore.getState().messages).toHaveLength(0);
  expect(useStore.getState().llmStreaming).toBe(false);
});


it("旧desktop仍live但current_holder=false只能恢复历史显示，不能重新streaming", async () => {
  const old = { ...snapshot("旧工具仍在运行", 3), current_holder: false };
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? recovery(old) : command === "llm_turn_lifecycle_snapshot" ? { process_epoch: "epoch", turns: [old] } : undefined);
  unlisten = await registerLlmEventListener();
  expect(useStore.getState().llmStreaming).toBe(false);
  sendLlmEvent(event(4, "text_delta", { delta: "，结束" }));
  expect(useStore.getState().messages[0].content).toBe("旧工具仍在运行，结束");
  sendLlmEvent(event(5, "chat_finished", { finish_reason: "stop" }));
  await Promise.resolve();
  expect(effects.settleQueueTurn).not.toHaveBeenCalled();
});

it("chat_finished后lease为fallback仍live，恢复UI仍为完成且不重放副作用", async () => {
  const turn = { ...snapshot("已完成", 5, true), live: true };
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? recovery(turn) : undefined);
  unlisten = await registerLlmEventListener();
  expect(useStore.getState().llmStreaming).toBe(false);
  expect(useStore.getState().messages[0].content).toBe("已完成");
  expect(effects.settleQueueTurn).not.toHaveBeenCalled();
});

it("恢复终态横幅按精确事件身份去重，不伪造Rust message关联", async () => {
  const turn = snapshot("已完成", 5, true);
  turn.display_events.push({ kind: "chat_finished", finish_reason: "error", error: "fake failure", warnings: ["实际未搜索"] });
  useStore.getState().pushMessage({ role: "system", kind: "warning", content: "旧横幅", turnIdentity: identity, turnEventKey: "finish-warning:0" });
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? recovery(turn) : undefined);
  unlisten = await registerLlmEventListener();
  const banners = useStore.getState().messages.filter((message) => message.role === "system");
  expect(banners).toHaveLength(2);
  expect(banners.find((message) => message.kind === "error")?.content).toContain("fake failure");
  expect(banners.find((message) => message.kind === "warning")?.content).toBe("⚠️ 实际未搜索");
  expect(banners.every((message) => !message.rustMessageId)).toBe(true);
  expect(effects.settleQueueTurn).not.toHaveBeenCalled();
});

it("恢复终态 400 内置模型拒绝:回退default并强刷目录(G1)", async () => {
  useStore.getState().setBuiltinChatModel("retired-model");
  const turn = snapshot("部分输出", 5, true);
  turn.display_events = [
    { kind: "text_delta", message_id: "msg", delta: "部分输出" },
    { kind: "chat_finished", finish_reason: "error", error: "API error: builtin_model_rejected:unknown_model" },
  ];
  invokeMock.mockImplementation(async (command) => {
    if (command === "llm_attach_current_turn") return recovery(turn);
    if (command === "chat_models_list") return { status: "ok", models: [] };
    return undefined;
  });
  unlisten = await registerLlmEventListener();
  expect(useStore.getState().builtinChatModel).toBe("");
  await vi.waitFor(() => {
    expect(invokeMock.mock.calls.some(([command]) => command === "chat_models_list")).toBe(true);
  });
  const banner = useStore.getState().messages.find((message) => message.kind === "warning");
  expect(banner?.content).toContain("已自动回退");
});

it("历史显示快照的 builtin_model_rejected 不修改当前选择(G1)", () => {
  useStore.getState().setBuiltinChatModel("user-choice");
  const turn = snapshot("历史输出", 5, true);
  turn.display_events = [
    { kind: "text_delta", message_id: "msg", delta: "历史输出" },
    { kind: "chat_finished", finish_reason: "error", error: "API error: builtin_model_rejected:unknown_model" },
  ];
  restoreTurnDisplay(turn);
  expect(useStore.getState().builtinChatModel).toBe("user-choice");
  expect(invokeMock.mock.calls.some(([command]) => command === "chat_models_list")).toBe(false);
});

it("终态事件未被消费经 reconcile 恢复也回退内置模型(G1)", async () => {
  useStore.getState().setBuiltinChatModel("retired-model");
  const live = snapshot("进行中", 2);
  const finished = snapshot("部分输出", 5, true);
  finished.display_events = [
    { kind: "text_delta", message_id: "msg", delta: "部分输出" },
    { kind: "chat_finished", finish_reason: "error", error: "API error: builtin_model_rejected:model_not_allowed" },
  ];
  invokeMock.mockImplementation(async (command) => {
    if (command === "llm_attach_current_turn") return recovery(live);
    if (command === "llm_turn_lifecycle_snapshot") return { process_epoch: "epoch", registry_revision: 2, watermark: 5, turns: [finished] };
    if (command === "llm_turn_recover") return recovery(finished);
    if (command === "chat_models_list") return { status: "ok", models: [] };
    return undefined;
  });
  unlisten = await registerLlmEventListener();
  await vi.waitFor(() => expect(useStore.getState().builtinChatModel).toBe(""));
  await vi.waitFor(() => {
    expect(invokeMock.mock.calls.some(([command]) => command === "chat_models_list")).toBe(true);
  });
  const banner = useStore.getState().messages.find((message) => message.kind === "warning");
  expect(banner?.content).toContain("当前套餐不包含所选内置模型");
});

it("同一内置模型拒绝终态的多次恢复只消费一次目录强刷 (H3)", async () => {
  useStore.getState().setBuiltinChatModel("retired-model");
  const turn = snapshot("部分输出", 5, true);
  turn.display_events = [
    { kind: "text_delta", message_id: "msg", delta: "部分输出" },
    { kind: "chat_finished", finish_reason: "error", error: "API error: builtin_model_rejected:unknown_model" },
  ];
  invokeMock.mockImplementation(async (command) => {
    if (command === "llm_attach_current_turn") return recovery(turn);
    if (command === "chat_models_list") return { status: "ok", models: [] };
    return undefined;
  });
  unlisten = await registerLlmEventListener();
  await vi.waitFor(() =>
    expect(invokeMock.mock.calls.filter(([command]) => command === "chat_models_list")).toHaveLength(1),
  );
  expect(useStore.getState().builtinChatModel).toBe("");
  useStore.getState().setBuiltinChatModel("user-choice");
  unlisten();
  unlisten = await registerLlmEventListener();
  await vi.waitFor(() =>
    expect(invokeMock.mock.calls.filter(([command]) => command === "llm_attach_current_turn")).toHaveLength(2),
  );
  await new Promise((resolve) => setTimeout(resolve, 10));
  expect(invokeMock.mock.calls.filter(([command]) => command === "chat_models_list")).toHaveLength(1);
  expect(useStore.getState().builtinChatModel).toBe("user-choice");
});

it("正常事件完成内置模型拒绝回退后 reload 同一终态不再强刷 (H3)", async () => {
  useStore.setState({ messages: [] });
  clearRecoveryTicket();
  useStore.getState().setBuiltinChatModel("retired-model");
  let attachTurn: TurnSnapshot | undefined;
  invokeMock.mockImplementation(async (command) => {
    if (command === "llm_attach_current_turn" && attachTurn) return recovery(attachTurn);
    if (command === "chat_models_list") return { status: "ok", models: [] };
    return undefined;
  });
  unlisten = await registerLlmEventListener();
  const turnId = llmListenerModule.setTurnContext("session", "conv", Date.now());
  const liveIdentity = { ...identity, turn_id: turnId };
  sendLlmEvent({
    kind: "chat_finished",
    conversation_id: "conv",
    turn_id: turnId,
    turn_origin: "desktop",
    turn_identity: liveIdentity,
    event_seq: 2,
    message_id: "msg",
    finish_reason: "error",
    error: "API error: builtin_model_rejected:unknown_model",
    ts: 2,
  });
  await vi.waitFor(() =>
    expect(invokeMock.mock.calls.filter(([command]) => command === "chat_models_list")).toHaveLength(1),
  );
  expect(useStore.getState().builtinChatModel).toBe("");
  useStore.getState().setBuiltinChatModel("user-choice");
  attachTurn = {
    identity: liveIdentity,
    live: false,
    current_holder: false,
    ui_finished: true,
    watermark: 2,
    display_events: [
      { kind: "text_delta", message_id: "msg", delta: "部分输出" },
      { kind: "chat_finished", finish_reason: "error", error: "API error: builtin_model_rejected:unknown_model" },
    ],
  };
  saveRecoveryTicket({
    ...liveIdentity,
    chat_session_id: "session",
    owner_view_id: liveIdentity.owner_view_id!,
    turn_id: turnId,
  });
  unlisten();
  unlisten = await registerLlmEventListener();
  await vi.waitFor(() =>
    expect(invokeMock.mock.calls.filter(([command]) => command === "llm_attach_current_turn")).toHaveLength(1),
  );
  await new Promise((resolve) => setTimeout(resolve, 10));
  expect(invokeMock.mock.calls.filter(([command]) => command === "chat_models_list")).toHaveLength(1);
  expect(useStore.getState().builtinChatModel).toBe("user-choice");
});

it("跨 WebView reload 的已消费身份留在 sessionStorage,模块内存清空后仍去重 (H3)", async () => {
  useStore.getState().setBuiltinChatModel("retired-model");
  const turn = snapshot("部分输出", 5, true);
  turn.display_events = [
    { kind: "text_delta", message_id: "msg", delta: "部分输出" },
    { kind: "chat_finished", finish_reason: "error", error: "API error: builtin_model_rejected:unknown_model" },
  ];
  invokeMock.mockImplementation(async (command) => {
    if (command === "llm_attach_current_turn") return recovery(turn);
    if (command === "chat_models_list") return { status: "ok", models: [] };
    return undefined;
  });
  unlisten = await registerLlmEventListener();
  await vi.waitFor(() =>
    expect(invokeMock.mock.calls.filter(([command]) => command === "chat_models_list")).toHaveLength(1),
  );
  const stored = sessionStorage.getItem("kaya.turn.model-rejection-fallback.v1") ?? "";
  expect(stored).toContain("epoch");
  expect(stored).not.toContain("retired-model");
  __forgetModelRejectionFallbackMemoryForTests();
  useStore.getState().setBuiltinChatModel("user-choice");
  unlisten();
  unlisten = await registerLlmEventListener();
  await vi.waitFor(() =>
    expect(invokeMock.mock.calls.filter(([command]) => command === "llm_attach_current_turn")).toHaveLength(2),
  );
  await new Promise((resolve) => setTimeout(resolve, 10));
  expect(invokeMock.mock.calls.filter(([command]) => command === "chat_models_list")).toHaveLength(1);
  expect(useStore.getState().builtinChatModel).toBe("user-choice");
});

it("跨 WebView reload 恢复出原拒绝模型时仍清掉选择且不重复强刷 (J2)", async () => {
  useStore.getState().setBuiltinChatModel("retired-model");
  const turn = snapshot("部分输出", 5, true);
  turn.display_events = [
    { kind: "text_delta", message_id: "msg", delta: "部分输出" },
    { kind: "chat_finished", finish_reason: "error", error: "API error: builtin_model_rejected:unknown_model" },
  ];
  invokeMock.mockImplementation(async (command) => {
    if (command === "llm_attach_current_turn") return recovery(turn);
    if (command === "chat_models_list") return { status: "ok", models: [] };
    return undefined;
  });
  unlisten = await registerLlmEventListener();
  await vi.waitFor(() =>
    expect(invokeMock.mock.calls.filter(([command]) => command === "chat_models_list")).toHaveLength(1),
  );
  expect(useStore.getState().builtinChatModel).toBe("");
  __forgetModelRejectionFallbackMemoryForTests();
  // 模拟 localStorage 写失败:reload 后恢复出来的仍是已被拒绝的旧选择。
  useStore.getState().setBuiltinChatModel("retired-model");
  unlisten();
  unlisten = await registerLlmEventListener();
  await vi.waitFor(() =>
    expect(invokeMock.mock.calls.filter(([command]) => command === "llm_attach_current_turn")).toHaveLength(2),
  );
  await vi.waitFor(() => expect(useStore.getState().builtinChatModel).toBe(""));
  await new Promise((resolve) => setTimeout(resolve, 10));
  expect(invokeMock.mock.calls.filter(([command]) => command === "chat_models_list")).toHaveLength(1);
  const stored = sessionStorage.getItem("kaya.turn.model-rejection-fallback.v1") ?? "";
  expect(stored).not.toContain("retired-model");
});

it("恢复终态横幅本地化 codex_runtime: 错误且保留 error 样式（不暴露原始前缀）", async () => {
  const turn = snapshot("部分输出", 6, true);
  turn.display_events = [
    { kind: "text_delta", message_id: "msg", delta: "部分输出" },
    {
      kind: "chat_finished",
      finish_reason: "error",
      error: "codex_runtime:transport_closed",
    },
  ];
  invokeMock.mockImplementation(async (command) =>
    command === "llm_attach_current_turn" ? recovery(turn) : undefined,
  );
  unlisten = await registerLlmEventListener();
  const errorBanner = useStore
    .getState()
    .messages.find((message) => message.role === "system" && message.turnEventKey === "finish-error");
  expect(errorBanner).toBeDefined();
  expect(errorBanner?.kind).toBe("error");
  expect(errorBanner?.content).toContain("连接");
  expect(errorBanner?.content).not.toContain("codex_runtime:");
  expect(effects.settleQueueTurn).not.toHaveBeenCalled();
});

it("查询失败保留live scope，随后权威完成快照仅收尾自己的卡", async () => {
  const turn = snapshot("运行中", 2);
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? recovery(turn) : Promise.reject(new Error("fake unavailable")));
  unlisten = await registerLlmEventListener();
  expect(useStore.getState().llmStreaming).toBe(true);
  window.dispatchEvent(new Event("focus"));
  await Promise.resolve();
  expect(useStore.getState().llmStreaming).toBe(true);
  const finished = snapshot("最终答案", 4, true);
  invokeMock.mockImplementation(async (command) => command === "llm_turn_lifecycle_snapshot" ? { process_epoch: "epoch", turns: [finished] } : recovery(finished));
  await vi.waitFor(() => { window.dispatchEvent(new Event("focus")); expect(useStore.getState().llmStreaming).toBe(false); });
  expect(useStore.getState().messages[0].content).toBe("最终答案");
  expect(effects.settleQueueTurn).not.toHaveBeenCalled();
});


it.each([63, 64, 65])("persist v%s迁移/merge保留精确锚，不持久reasoning/images/outputFull，不复活授权", async (version) => {
  const old = useStore.getState();
  const messageId = old.messages[0].id;
  old.updateMessage(messageId, { reasoning: "private-thought", grantRequest: { status: "pending", grantId: "fake" }, images: [{ dataUrl: "data:image/png;base64,FAKE", mime: "image/png" }], toolCalls: [{ id: "tc", name: "fake", args: {}, status: "done", output: "brief", outputFull: "private-full" }] } as any);
  const persisted = useStore.persist.getOptions().partialize!(useStore.getState()) as any;
  expect(JSON.stringify(persisted)).not.toContain("private-thought");
  expect(JSON.stringify(persisted)).not.toContain("private-full");
  expect(JSON.stringify(persisted)).not.toContain("data:image");
  localStorage.setItem("kaya", JSON.stringify({ version, state: persisted }));
  await useStore.persist.rehydrate();
  expect(useStore.getState().messages[0].turnIdentity).toEqual(identity);
  expect(useStore.getState().messages[0].rustMessageId).toBe("msg");
  expect(useStore.getState().messages[0].lastEventSeq).toBe(1);
  expect(useStore.getState().messages[0].reasoning).toBeUndefined();
  expect(useStore.getState().messages[0].grantRequest?.status).toBe("expired");
  useStore.setState(old);
});


it("attach空窗新IM holder抢先：旧快照不能把A留作当前streaming", async () => {
  let resolve!: (value: unknown) => void;
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? new Promise((done) => { resolve = done; }) : undefined);
  const installing = registerLlmEventListener();
  await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
  const next = { ...identity, runtime_turn_id: "im-runtime", turn_id: "im-turn", turn_origin: "im", owner_view_id: null, chat_session_id: null };
  sendLlmEvent({ kind: "user_message_committed", turn_identity: next, current_holder: true, event_seq: 3, conversation_id: "conv", turn_id: "im-turn", turn_origin: "im", message_id: "im-user", content: "IM新输入", ts: 3 });
  resolve(recovery(snapshot("A快照", 2)));
  unlisten = await installing;
  expect(useStore.getState().llmStreaming).toBe(false);
  sendLlmEvent({ kind: "chat_finished", turn_identity: next, current_holder: true, event_seq: 4, conversation_id: "conv", turn_id: "im-turn", turn_origin: "im", finish_reason: "stop", ts: 4 });
  sendLlmEvent(event(5, "text_delta", { current_holder: false, delta: "，旧工具尾巴" }));
  expect(useStore.getState().messages[0].content).toBe("A快照，旧工具尾巴");
  expect(useStore.getState().llmStreaming).toBe(false);
});


it("B快照后迟到A的旧holder=true不倒退归属", async () => {
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? recovery(snapshot("B当前答案", 8)) : undefined);
  unlisten = await registerLlmEventListener();
  const old = { ...identity, runtime_turn_id: "old-runtime", turn_id: "old-turn", turn_origin: "im", owner_view_id: null, chat_session_id: null };
  sendLlmEvent({ kind: "user_message_committed", turn_identity: old, current_holder: true, event_seq: 2, conversation_id: "conv", turn_id: "old-turn", turn_origin: "im", message_id: "old-user", content: "迟到旧输入", ts: 2 });
  expect(useStore.getState().llmStreaming).toBe(true);
  sendLlmEvent(event(9, "text_delta", { current_holder: true, delta: "继续" }));
  expect(useStore.getState().messages[0].content).toBe("B当前答案继续");
});


it("漏收finish后按权威lease终态回收IM工具scope，不靠超时猜死", async () => {
  clearRecoveryTicket();
  useStore.setState({ messages: [] });
  invokeMock.mockImplementation(async () => undefined);
  unlisten = await registerLlmEventListener();
  const im = { ...identity, runtime_turn_id: "im-runtime", turn_id: "im-turn", turn_origin: "im", owner_view_id: null, chat_session_id: null };
  sendLlmEvent({ kind: "user_message_committed", turn_identity: im, event_seq: 1, conversation_id: "conv", turn_id: "im-turn", turn_origin: "im", message_id: "user", content: "fake input", ts: 1 });
  sendLlmEvent({ kind: "tool_call_started", turn_identity: im, event_seq: 2, conversation_id: "conv", turn_id: "im-turn", turn_origin: "im", message_id: "tool-msg", tool_call_id: "tc", name: "fake_tool", args: {}, ts: 2 });
  expect(useStore.getState().messages.flatMap((message) => message.toolCalls ?? [])[0].status).toBe("running");
  const turn = { identity: im, live: false, current_holder: true, ui_finished: true, watermark: 4, display_events: [
    { kind: "tool_call_started", message_id: "tool-msg", tool_call_id: "tc", name: "fake_tool", args: {}, ts: 2 },
    { kind: "tool_call_completed", message_id: "tool-msg", tool_call_id: "tc", result: { output: "done" }, error: null, ts: 3 },
    { kind: "chat_finished", finish_reason: "stop", ts: 4 },
  ] };
  invokeMock.mockImplementation(async (command) => command === "llm_turn_lifecycle_snapshot" ? { process_epoch: "epoch", watermark: 4, registry_revision: 2, turns: [turn] } : recovery(turn));
  window.dispatchEvent(new Event("focus"));
  await vi.waitFor(() => expect(useStore.getState().messages.flatMap((message) => message.toolCalls ?? [])[0].status).toBe("done"));
  expect(effects.settleQueueTurn).not.toHaveBeenCalled();
  sendLlmEvent({ kind: "text_delta", turn_identity: im, event_seq: 3, conversation_id: "conv", turn_id: "im-turn", turn_origin: "im", message_id: "tool-msg", delta: "stale", ts: 3 });
  expect(useStore.getState().messages.some((message) => message.content.includes("stale"))).toBe(false);
});


it("当前process快照后错epoch的holder与delta均不认领", async () => {
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? recovery(snapshot("当前进程", 4)) : undefined);
  unlisten = await registerLlmEventListener();
  sendLlmEvent(event(99, "text_delta", { turn_identity: { ...identity, process_epoch: "old-process" }, current_holder: false, delta: "错误尾巴" }));
  expect(useStore.getState().messages[0].content).toBe("当前进程");
  expect(useStore.getState().llmStreaming).toBe(true);
});


it.each([3, 5])("部分快照只有非holder A(global watermark=%s)不能抹掉buffer中的B holder", async (watermark) => {
  let resolve!: (value: unknown) => void;
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? new Promise((done) => { resolve = done; }) : undefined);
  const installing = registerLlmEventListener();
  await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
  const b = { ...identity, runtime_turn_id: "b-runtime", turn_id: "b-turn", turn_origin: "im", owner_view_id: null, chat_session_id: null };
  sendLlmEvent({ kind: "user_message_committed", turn_identity: b, event_seq: 3, current_holder: true, conversation_id: "conv", turn_id: "b-turn", turn_origin: "im", message_id: "b-user", content: "B输入", ts: 3 });
  const a = { ...snapshot("A旧文本", 1), current_holder: false };
  resolve({ ...recovery(a), watermark });
  unlisten = await installing;
  expect(useStore.getState().llmStreaming).toBe(false);
  sendLlmEvent({ kind: "chat_finished", turn_identity: b, event_seq: watermark + 1, current_holder: true, conversation_id: "conv", turn_id: "b-turn", turn_origin: "im", finish_reason: "stop", ts: 6 });
  await vi.waitFor(() => expect(effects.settleQueueTurn).toHaveBeenCalledTimes(1));
  sendLlmEvent(event(watermark + 2, "chat_finished", { current_holder: false, finish_reason: "stop" }));
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(effects.settleQueueTurn).toHaveBeenCalledTimes(1);
});


it("部分A否定快照先返回，较早但尚未收到的B commit仍可确立holder并正常finish", async () => {
  const a = { ...snapshot("A旧文本", 1), current_holder: false };
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" ? { ...recovery(a), watermark: 5 } : undefined);
  unlisten = await registerLlmEventListener();
  const b = { ...identity, runtime_turn_id: "b-runtime", turn_id: "b-turn", turn_origin: "im", owner_view_id: null, chat_session_id: null };
  sendLlmEvent({ kind: "user_message_committed", turn_identity: b, event_seq: 3, current_holder: true, conversation_id: "conv", turn_id: "b-turn", turn_origin: "im", message_id: "b-user", content: "B迟到输入", ts: 3 });
  sendLlmEvent(event(4, "text_delta", { current_holder: true, delta: "A更早的尾巴" }));
  expect(useStore.getState().llmStreaming).toBe(false);
  sendLlmEvent({ kind: "chat_finished", turn_identity: b, event_seq: 6, current_holder: true, conversation_id: "conv", turn_id: "b-turn", turn_origin: "im", finish_reason: "stop", ts: 6 });
  await vi.waitFor(() => expect(effects.settleQueueTurn).toHaveBeenCalledTimes(1));
});

// ─── 恢复缓冲硬预算与 terminate-and-drain(2026-11-12,内存泄漏修复 Task 2)──
//
// installLlmListener 在恢复期间把 ALL 事件缓冲进闭包数组;旧实现既不清理
// 也不设上限。本组测试锁定:条数 + UTF-8 字节双硬预算、超限同 tick
// terminate-and-drain(当前事件 live 不丢)、所有终态路径(成功 / attach
// 拒绝 / handle 抛错 / 会话失效 / dispose)把缓冲与标量记账清零、挂起的
// attach/recover 异步结果被本地 recovery epoch 闸作废(不回滚水位、不复活
// currentTurn/streaming/knownTurnIdentities、不覆盖较新 holder 事实),
// 溢出后经既有 reconcile 机制仅恢复显示,通知零内容且每次安装至多一次。
describe("recovery buffer budget", () => {
  const stats = () => {
    const s = llmListenerModule.__getRecoveryBufferStatsForTests?.();
    if (!s) throw new Error("recovery buffer stats export missing");
    return s;
  };
  const setBudget = (budget: { count?: number; bytes?: number } | null) => {
    if (!llmListenerModule.__setRecoveryBufferBudgetForTests) {
      throw new Error("recovery buffer budget override export missing");
    }
    llmListenerModule.__setRecoveryBufferBudgetForTests(budget);
  };
  const wireBytesOf = (payload: unknown) =>
    new TextEncoder().encode(JSON.stringify(payload)).byteLength;
  const deltaEvent = (n: number, delta = "delta-" + n) => ({
    kind: "text_delta",
    conversation_id: "conv",
    delta,
    message_id: "m" + n,
    ts: n,
  });
  const receivedDeltas = () => useStore.getState().messages
    .filter((message) => message.content.startsWith("delta-"))
    .map((message) => message.content);
  let toastWarnSpy: ReturnType<typeof vi.spyOn>;
  let consoleWarnSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    toastWarnSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    consoleWarnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
  });
  afterEach(() => {
    setBudget(null);
    vi.restoreAllMocks();
  });

  const overflowWarnCalls = () =>
    consoleWarnSpy.mock.calls
      .map((call: unknown[]) => call.map(String).join(" "))
      .filter((text: string) => text.includes("recovery buffer overflow"));

  it("drain 后 count/bytes 归零,事件恰好一次按序消费,live 事件不再增长统计", async () => {
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve = done;
          })
        : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    const evt2 = event(2, "text_delta", { delta: "世" });
    const evt3 = event(3, "text_delta", { delta: "界" });
    sendLlmEvent(evt2);
    sendLlmEvent(evt3);
    expect(stats().count).toBe(2);
    expect(stats().bytes).toBe(wireBytesOf(evt2) + wireBytesOf(evt3));
    resolve(recovery(snapshot("你好", 1)));
    unlisten = await installing;
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 0 });
    expect(useStore.getState().messages[0].content).toBe("你好世界");
    sendLlmEvent(event(4, "text_delta", { delta: "!" }));
    expect(useStore.getState().messages[0].content).toBe("你好世界!");
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 0 });
  });

  it("attach 拒绝后缓冲与记账完全释放,无越权副作用", async () => {
    invokeMock.mockImplementation(async (command) => {
      if (command === "llm_attach_current_turn") throw new Error("attach unavailable");
    });
    const installing = registerLlmEventListener();
    sendLlmEvent(event(2, "text_delta", { delta: "尾巴" }));
    sendLlmEvent(deltaEvent(1));
    unlisten = await installing;
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 0 });
    expect(useStore.getState().messages[0].content).toBe("你");
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(effects.settleQueueTurn).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([command]) => command === "llm_chat")).toBe(false);
  });

  it("会话切换使挂起 attach 失效后缓冲仍完全释放", async () => {
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve = done;
          })
        : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    sendLlmEvent(event(2, "text_delta", { delta: "不应恢复" }));
    useStore.setState({ chatSessionId: "new-session", currentConversationId: "new-conv", messages: [] });
    resolve(recovery(snapshot("不应恢复", 2)));
    unlisten = await installing;
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 0 });
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it("dispose 挂起安装期间缓冲完全释放", async () => {
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve = done;
          })
        : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    sendLlmEvent(event(2, "text_delta", { delta: "迟到的尾巴" }));
    cancelPendingLlmListenerInstall();
    resolve(recovery(snapshot("不应恢复", 2)));
    unlisten = await installing;
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 0 });
    expect(useStore.getState().messages[0].content).toBe("你");
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it("handle 抛错不阻断 drain,其余事件仍按序处理且缓冲完全释放", async () => {
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve = done;
          })
        : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    sendLlmEvent(event(2, "text_delta", { delta: "好" }));
    const poison = {
      get turn_identity(): unknown {
        throw new Error("malformed payload");
      },
    };
    sendLlmEvent(poison);
    sendLlmEvent(event(3, "text_delta", { delta: "!" }));
    resolve(recovery(snapshot("你好", 1)));
    unlisten = await installing;
    expect(useStore.getState().messages[0].content).toBe("你好好!");
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 0 });
  });

  it("replay 期间到达的新事件 live 处理:不丢、不重、不进缓冲", async () => {
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve = done;
          })
        : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    sendLlmEvent(event(2, "text_delta", { delta: "A" }));
    resolve(recovery(snapshot("基础", 1)));
    const unsubscribe = useStore.subscribe((state, previous) => {
      if (state.messages[0]?.content === "基础A" && previous.messages[0]?.content !== "基础A") {
        unsubscribe();
        sendLlmEvent(event(3, "text_delta", { delta: "B" }));
      }
    });
    unlisten = await installing;
    expect(useStore.getState().messages[0].content).toBe("基础AB");
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 0 });
  });

  it("重复 event_seq 去重、未知 turn 身份丢弃,两种情况下缓冲都完全释放", async () => {
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve = done;
          })
        : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    sendLlmEvent(event(2, "text_delta", { delta: "X" }));
    sendLlmEvent(event(2, "text_delta", { delta: "X重复" }));
    const ghost = { ...identity, runtime_turn_id: "ghost-runtime", turn_id: "ghost-turn" };
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv",
      turn_id: "ghost-turn",
      turn_identity: ghost,
      event_seq: 1,
      message_id: "ghost-msg",
      delta: "幽灵",
      ts: 1,
    });
    resolve(recovery(snapshot("基础", 1)));
    unlisten = await installing;
    expect(useStore.getState().messages[0].content).toBe("基础X");
    expect(useStore.getState().llmStreaming).toBe(true);
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 0 });
  });

  it("条数预算边界:恰好 limit 不溢出,第 limit+1 条 terminate-and-drain 且当前事件不丢", async () => {
    setBudget({ count: 2, bytes: 1_000_000 });
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve = done;
          })
        : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    sendLlmEvent(deltaEvent(1));
    sendLlmEvent(deltaEvent(2));
    expect(stats().count).toBe(2);
    expect(stats().overflows).toBe(0);
    expect(stats().bytes).toBe(wireBytesOf(deltaEvent(1)) + wireBytesOf(deltaEvent(2)));
    sendLlmEvent(deltaEvent(3));
    // 已缓冲两条按序 live 处理,溢出的当前事件也 live 处理(不丢、不重复)。
    expect(receivedDeltas()).toEqual(["delta-1", "delta-2", "delta-3"]);
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
    sendLlmEvent(deltaEvent(4));
    expect(receivedDeltas()).toEqual(["delta-1", "delta-2", "delta-3", "delta-4"]);
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
    resolve(recovery(snapshot("你好", 2)));
    unlisten = await installing;
    // 溢出时已经 drain,收尾不二次重放。
    expect(receivedDeltas()).toEqual(["delta-1", "delta-2", "delta-3", "delta-4"]);
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
    expect(recoveryTicket()?.turn_id).toBe("turn");
    expect(invokeMock.mock.calls.some(([command]) => command === "llm_chat")).toBe(false);
  });

  it("缓冲期间 count/bytes 永不越过配置上限", async () => {
    setBudget({ count: 3, bytes: 1_000_000 });
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve = done;
          })
        : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    for (let n = 1; n <= 8; n += 1) {
      sendLlmEvent(deltaEvent(n));
      expect(stats().count).toBeLessThanOrEqual(3);
      expect(stats().bytes).toBeLessThanOrEqual(1_000_000);
    }
    expect(stats().overflows).toBe(1);
    resolve(recovery(snapshot("你好", 2)));
    unlisten = await installing;
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
  });

  it("字节预算:多字节 UTF-8 精确超限触发 overflow;单条超大事件直接 overflow", async () => {
    const cjk = deltaEvent(1);
    cjk.message_id = "多字节标记甲";
    const cjkBytes = wireBytesOf(cjk);
    setBudget({ count: 1000, bytes: cjkBytes });
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve = done;
          })
        : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    sendLlmEvent(cjk);
    expect(stats().bytes).toBe(cjkBytes);
    sendLlmEvent(deltaEvent(2));
    // 第二条任何大小都会超限 → terminate-and-drain,当前事件 live 不丢。
    expect(receivedDeltas()).toEqual(["delta-1", "delta-2"]);
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
    resolve(recovery(snapshot("你好", 2)));
    unlisten = await installing;
    unlisten();
    unlisten = undefined;

    // 单条即超预算:空缓冲直接 overflow,事件仍 live 处理。
    setBudget({ count: 1000, bytes: 10 });
    let resolve2!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve2 = done;
          })
        : undefined,
    );
    const installing2 = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve2).toBeTypeOf("function"));
    sendLlmEvent(deltaEvent(9));
    expect(receivedDeltas()).toEqual(["delta-1", "delta-2", "delta-9"]);
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
    resolve2(recovery(snapshot("你好", 2)));
    unlisten = await installing2;
  });

  it("overflow 通知每次安装至多一次且零内容,诊断只含计数", async () => {
    setBudget({ count: 1, bytes: 1_000_000 });
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve = done;
          })
        : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    sendLlmEvent(deltaEvent(1, "private delta"));
    sendLlmEvent(deltaEvent(2, "private delta"));
    sendLlmEvent(deltaEvent(3, "private delta"));
    expect(toastWarnSpy).toHaveBeenCalledTimes(1);
    const notice = toastWarnSpy.mock.calls[0][0] as string;
    expect(notice).toBe(i18n.t("chat:recoveryBuffer.overflow"));
    expect(notice).not.toContain("m1");
    expect(notice).not.toContain("conv");
    expect(notice).not.toContain("private delta");
    const warns = overflowWarnCalls();
    expect(warns).toHaveLength(1);
    expect(warns[0]).not.toContain("m1");
    expect(warns[0]).not.toContain("private delta");
    expect(warns[0]).not.toContain("conv");
    expect(warns[0]).toContain("1");
    resolve(recovery(snapshot("你好", 2)));
    unlisten = await installing;
    expect(toastWarnSpy).toHaveBeenCalledTimes(1);
  });

  it("overflow 后迟到的 attach 结果不回滚水位、不复活 streaming,reconcile 仅恢复显示", async () => {
    setBudget({ count: 1, bytes: 1_000_000 });
    const finished = snapshot("最终答案", 5, true);
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? new Promise((done) => {
            resolve = done;
          })
        : command === "llm_turn_lifecycle_snapshot"
          ? { process_epoch: "epoch", watermark: 5, registry_revision: 1, turns: [finished] }
          : command === "llm_turn_recover"
            ? { process_epoch: "epoch", watermark: 5, turns: [finished], messages: [], recovery_unavailable: false }
            : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    sendLlmEvent(event(2, "text_delta", { delta: "旧尾巴", current_holder: false }));
    expect(stats().count).toBe(1);
    sendLlmEvent(event(3, "text_delta", { delta: "触发溢出", current_holder: false }));
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
    expect(useStore.getState().messages[0].content).toBe("你");
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(recoveryTicket()?.turn_id).toBe("turn");
    resolve(recovery(snapshot("快照文本", 2)));
    unlisten = await installing;
    // 陈旧 attach 不得应用:reconcile 只把显示同步为权威终态。
    await vi.waitFor(() => expect(useStore.getState().messages[0].content).toBe("最终答案"));
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(effects.settleQueueTurn).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([command]) => command === "llm_chat")).toBe(false);
    // 水位未被回滚:迟到重复事件按水位去重,不重复投递。
    sendLlmEvent(event(4, "text_delta", { delta: "重复", current_holder: false }));
    expect(useStore.getState().messages[0].content).toBe("最终答案");
  });

  it("overflow 后迟到的 persisted recover 不复活已知回合、不回滚水位", async () => {
    clearRecoveryTicket();
    setBudget({ count: 1, bytes: 1_000_000 });
    // 桌面锚需要 ticket 才进 persisted 恢复;改用 IM 锚走外部 persisted 路径。
    const im = { ...identity, runtime_turn_id: "im-runtime", turn_id: "im-turn", turn_origin: "im", owner_view_id: null, chat_session_id: null };
    useStore.getState().updateMessage(useStore.getState().messages[0].id, { turnIdentity: im });
    const staleTurn: TurnSnapshot = {
      identity: im,
      live: true,
      current_holder: true,
      ui_finished: false,
      watermark: 2,
      display_events: [{ kind: "text_delta", message_id: "msg", delta: "迟到快照" }],
    };
    const imEvent = (seq: number, fields = {}) => ({
      kind: "text_delta",
      conversation_id: "conv",
      turn_id: "im-turn",
      turn_origin: "im",
      turn_identity: im,
      event_seq: seq,
      message_id: "msg",
      ts: seq,
      ...fields,
    });
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command) =>
      command === "llm_turn_recover"
        ? new Promise((done) => {
            resolve = done;
          })
        : undefined,
    );
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    sendLlmEvent(imEvent(2, { delta: "实时尾巴", current_holder: false }));
    sendLlmEvent(imEvent(3, { delta: "溢出", current_holder: false }));
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
    // 无在册回合,恢复空窗内的 turn-scoped 事件按 stale 丢弃,不回放。
    expect(useStore.getState().messages[0].content).toBe("你");
    expect(useStore.getState().llmStreaming).toBe(false);
    resolve({ process_epoch: "epoch", watermark: 2, turns: [staleTurn], messages: [], recovery_unavailable: false });
    unlisten = await installing;
    // 陈旧 recover 不得应用:不复活显示、不复活 streaming/已知回合。
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(useStore.getState().messages[0].content).toBe("你");
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
    // 若陈旧结果被应用,这里会重建外部回合登记并认领 seq4 → 内容被污染。
    sendLlmEvent(imEvent(4, { delta: "幽灵", current_holder: false }));
    expect(useStore.getState().messages[0].content).toBe("你");
  });

  it("overflow 窗口内确立的新 IM holder 不被迟到 attach 覆盖", async () => {
    setBudget({ count: 1, bytes: 1_000_000 });
    const im = { ...identity, runtime_turn_id: "im-runtime", turn_id: "im-turn", turn_origin: "im", owner_view_id: null, chat_session_id: null };
    const imLive: TurnSnapshot = { identity: im, live: true, current_holder: true, ui_finished: false, watermark: 3, display_events: [] };
    let resolve!: (value: unknown) => void;
    invokeMock.mockImplementation(async (command, payload) => {
      if (command === "llm_attach_current_turn") {
        return new Promise((done) => {
          resolve = done;
        });
      }
      if (command === "llm_turn_lifecycle_snapshot") {
        return { process_epoch: "epoch", watermark: 3, registry_revision: 1, turns: [imLive] };
      }
      if (command === "llm_turn_recover") {
        // 按请求的 identity 回 live turn:reconcile 只确认在途,不终结该回合。
        const requested = (payload as { args?: TurnIdentity })?.args ?? identity;
        return {
          process_epoch: "epoch",
          watermark: 3,
          turns: [{ identity: requested, live: true, current_holder: requested.runtime_turn_id === "im-runtime", ui_finished: false, watermark: 3, display_events: [] }],
          messages: [],
          recovery_unavailable: false,
        };
      }
      return undefined;
    });
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    sendLlmEvent({ kind: "user_message_committed", turn_identity: im, current_holder: true, event_seq: 3, conversation_id: "conv", turn_id: "im-turn", turn_origin: "im", message_id: "im-user", content: "IM新输入", ts: 3 });
    expect(stats().count).toBe(1);
    sendLlmEvent(event(4, "text_delta", { delta: "触发溢出", current_holder: false }));
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
    resolve(recovery(snapshot("A快照", 2)));
    unlisten = await installing;
    // 陈旧 attach 不得把桌面回合复活成当前 holder。
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(useStore.getState().messages[0].content).toBe("你");
    // 较新的 IM holder 事实未被覆盖:它的 finish 正常收尾。
    sendLlmEvent({ kind: "chat_finished", turn_identity: im, current_holder: true, event_seq: 4, conversation_id: "conv", turn_id: "im-turn", turn_origin: "im", finish_reason: "stop", ts: 4 });
    await vi.waitFor(() => expect(effects.settleQueueTurn).toHaveBeenCalledTimes(1));
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it("listen 注册同 tick 的 overflow 也作废 persisted recovery", async () => {
    clearRecoveryTicket();
    setBudget({ count: 1, bytes: 1_000_000 });
    const im = { ...identity, runtime_turn_id: "im-runtime", turn_id: "im-turn", turn_origin: "im", owner_view_id: null, chat_session_id: null };
    useStore.getState().updateMessage(useStore.getState().messages[0].id, { turnIdentity: im });
    listenMock.mockImplementationOnce(async (_eventName, handler) => {
      handler({ payload: deltaEvent(1) });
      handler({ payload: deltaEvent(2) });
      return () => {};
    });
    invokeMock.mockImplementation(async (command) =>
      command === "llm_turn_recover"
        ? { process_epoch: "epoch", watermark: 2, turns: [], messages: [], recovery_unavailable: false }
        : undefined,
    );

    unlisten = await registerLlmEventListener();

    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
    expect(invokeMock.mock.calls.filter(([command]) => command === "llm_turn_recover")).toHaveLength(0);
    expect(useStore.getState().messages[0].content).toBe("你");
  });

  it("overflow 后 persisted loop 不得发起新 recover:与 live 事件交错不回滚水位、不覆盖增量", async () => {
    setBudget({ count: 1, bytes: 1_000_000 });
    const im = { ...identity, runtime_turn_id: "im-runtime", turn_id: "im-turn", turn_origin: "im", owner_view_id: null, chat_session_id: null };
    useStore.getState().updateMessage(useStore.getState().messages[0].id, { turnIdentity: im });
    const imLive: TurnSnapshot = { identity: im, live: true, current_holder: true, ui_finished: false, watermark: 5, display_events: [] };
    let resolveAttach!: (value: unknown) => void;
    let resolveRecover: ((value: unknown) => void) | undefined;
    invokeMock.mockImplementation(async (command) => {
      if (command === "llm_attach_current_turn") {
        return new Promise((done) => {
          resolveAttach = done;
        });
      }
      if (command === "llm_turn_lifecycle_snapshot") {
        return { process_epoch: "epoch", watermark: 5, registry_revision: 1, turns: [imLive] };
      }
      if (command === "llm_turn_recover") {
        return new Promise((done) => {
          resolveRecover = done;
        });
      }
      return undefined;
    });
    const installing = registerLlmEventListener();
    await vi.waitFor(() => expect(resolveAttach).toBeTypeOf("function"));
    // attach 在途期间 overflow(无身份事件流逻辑上同样可以触发)。
    sendLlmEvent(deltaEvent(1));
    sendLlmEvent(deltaEvent(2));
    expect(stats()).toEqual({ count: 0, bytes: 0, overflows: 1 });
    resolveAttach(recovery(snapshot("attach快照", 2)));
    // 有界等待 persisted loop 走到 recover 决策点(修复后不应再发起)。
    for (let i = 0; i < 50 && !invokeMock.mock.calls.some(([command]) => command === "llm_turn_recover"); i += 1) {
      await Promise.resolve();
    }
    // 无论 recover 是否被发起,都在其潜在在途窗口内交错该身份的实时事件:
    // commit 建立外部回合,delta 追加内容并把水位推进到 6。
    sendLlmEvent({ kind: "user_message_committed", turn_identity: im, current_holder: true, event_seq: 5, conversation_id: "conv", turn_id: "im-turn", turn_origin: "im", message_id: "im-user", content: "IM输入", ts: 5 });
    sendLlmEvent({ kind: "text_delta", turn_identity: im, current_holder: true, event_seq: 6, conversation_id: "conv", turn_id: "im-turn", turn_origin: "im", message_id: "im-user", delta: "实时增量", ts: 6 });
    // 若 persisted recover 被发起,这是一个 watermark=4 的旧快照:应用它会
    // 把水位从 6 回滚到 4 并用投影整篇覆盖刚追加的增量。
    resolveRecover?.({
      process_epoch: "epoch",
      watermark: 4,
      turns: [{ identity: im, live: true, current_holder: true, ui_finished: false, watermark: 4, display_events: [{ kind: "text_delta", message_id: "im-user", delta: "旧快照文本" }] }],
      messages: [],
      recovery_unavailable: false,
    });
    unlisten = await installing;
    // overflow 已使整轮 persisted recovery 失效:不得发起新 recover。
    expect(invokeMock.mock.calls.filter(([command]) => command === "llm_turn_recover")).toHaveLength(0);
    const contents = () => useStore.getState().messages.map((message) => message.content).join("\n");
    expect(contents()).toContain("实时增量");
    expect(contents()).not.toContain("旧快照文本");
    expect(contents().match(/实时增量/g)).toHaveLength(1);
    // 水位未被回滚:seq6 重投按水位去重,不重复追加。
    sendLlmEvent({ kind: "text_delta", turn_identity: im, current_holder: true, event_seq: 6, conversation_id: "conv", turn_id: "im-turn", turn_origin: "im", message_id: "im-user", delta: "实时增量", ts: 6 });
    expect(contents().match(/实时增量/g)).toHaveLength(1);
  });

  it("非 overflow 时静默 persisted 回合仍正常恢复(交错防护不缩小正常路径)", async () => {
    clearRecoveryTicket();
    const im = { ...identity, runtime_turn_id: "im-runtime", turn_id: "im-turn", turn_origin: "im", owner_view_id: null, chat_session_id: null };
    useStore.getState().updateMessage(useStore.getState().messages[0].id, { turnIdentity: im });
    invokeMock.mockImplementation(async (command) =>
      command === "llm_turn_recover"
        ? {
            process_epoch: "epoch",
            watermark: 4,
            turns: [{ identity: im, live: false, current_holder: true, ui_finished: true, watermark: 4, display_events: [{ kind: "text_delta", message_id: "msg", delta: "终态文本" }] }],
            messages: [],
            recovery_unavailable: false,
          }
        : undefined,
    );
    unlisten = await registerLlmEventListener();
    expect(invokeMock.mock.calls.filter(([command]) => command === "llm_turn_recover")).toHaveLength(1);
    expect(useStore.getState().messages[0].content).toBe("终态文本");
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it("AA2: 桌面主回合经恢复路径交付成功终态时清除历史重试动作与图片快照，外部 IM 恢复不误清", async () => {
    const { setLastSentImages, getLastSentImages } = await import("../lastSentImages");
    const sampleImg = { dataUrl: "data:image/png;base64,iVBORw0KGgo=", mime: "image/png", bytes: 12 };

    useStore.getState().setLastSentText("retry-me");
    setLastSentImages([sampleImg]);
    useStore.getState().pushMessage({
      role: "system",
      kind: "error",
      content: "上次失败",
      action: "retry",
      retryText: "retry-me",
      retryImages: [sampleImg],
      retryHadImages: true,
    });
    const imIdentity = {
      ...identity,
      runtime_turn_id: "im-rt-aa2",
      turn_id: "im-turn-aa2",
      turn_origin: "im" as const,
      owner_view_id: null,
      chat_session_id: null,
    };
    const imDone: TurnSnapshot = {
      identity: imIdentity,
      live: false,
      current_holder: false,
      ui_finished: true,
      watermark: 3,
      display_events: [
        { kind: "text_delta", message_id: "im-msg", delta: "IM 正常完成" },
        { kind: "chat_finished", finish_reason: "stop" },
      ],
    };
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn" ? recovery(imDone) : undefined,
    );
    unlisten = await registerLlmEventListener();
    expect(useStore.getState().lastSentText).toBe("retry-me");
    expect(getLastSentImages()).toHaveLength(1);
    expect(useStore.getState().messages.some((m) => m.retryText === "retry-me")).toBe(true);
    unlisten();
    unlisten = undefined;

    saveRecoveryTicket({
      ...identity,
      chat_session_id: "session",
      owner_view_id: identity.owner_view_id!,
      turn_id: "turn",
    });
    const desktopDone = snapshot("重试成功正文", 5, true);
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn" ? recovery(desktopDone) : undefined,
    );
    unlisten = await registerLlmEventListener();
    expect(useStore.getState().lastSentText).toBeNull();
    expect(getLastSentImages()).toBeNull();
    expect(useStore.getState().messages.some((m) => Boolean(m.retryText || m.retryImages?.length))).toBe(false);
  });

  it("AA2: 32条环形缓存淘汰后的仅锚点消息恢复在确认成功终态时清理重试动作与图片快照，含中间工具助手消息但失败/未完成的回合绝不误清", async () => {
    const { setLastSentImages, getLastSentImages } = await import("../lastSentImages");
    const sampleImg = { dataUrl: "data:image/png;base64,iVBORw0KGgo=", mime: "image/png", bytes: 12 };

    // 1) 失败/未完成回合曾落盘带 tool_calls 的中间 assistant 消息：仅锚点恢复绝不得误清重试快照。
    useStore.getState().setLastSentText("retry-after-tool-fail");
    setLastSentImages([sampleImg]);
    useStore.getState().pushMessage({
      role: "system",
      kind: "error",
      content: "工具后续采样失败",
      action: "retry",
      retryText: "retry-after-tool-fail",
      retryImages: [sampleImg],
      retryHadImages: true,
    });
    const failedToolTurn = {
      ...identity,
      runtime_turn_id: "rt-tool-fail-evicted",
      turn_id: "turn-tool-fail",
    };
    saveRecoveryTicket({
      ...failedToolTurn,
      chat_session_id: "session",
      owner_view_id: identity.owner_view_id!,
      turn_id: "turn-tool-fail",
    });
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn"
        ? {
            process_epoch: failedToolTurn.process_epoch,
            watermark: 8,
            turns: [],
            messages: [
              { id: "u_tf", role: "user", content: "执行任务", created_at: 1, turn_identity: failedToolTurn },
              {
                id: "a_tf_step1",
                role: "assistant",
                content: "正在检查目录...",
                tool_calls: [{ id: "tc_1", name: "list_dir", arguments: "{}" }],
                created_at: 2,
                turn_identity: failedToolTurn,
              },
            ],
            messages_terminal: "failed",
            recovery_unavailable: false,
          }
        : undefined,
    );
    unlisten = await registerLlmEventListener();
    expect(useStore.getState().lastSentText).toBe("retry-after-tool-fail");
    expect(getLastSentImages()).toHaveLength(1);
    expect(useStore.getState().messages.some((m) => m.retryText === "retry-after-tool-fail")).toBe(true);
    unlisten();
    unlisten = undefined;

    // 2) 缓存淘汰但已确认成功完成的当前桌面主回合经仅 messages 锚点恢复（含 persistedIdentities / attach 两条分支）：必须清理重试文本、图片与旧错误横幅快照。
    const evictedOkTurn = {
      ...identity,
      runtime_turn_id: "rt-ok-evicted",
      turn_id: "turn-ok-evicted",
    };
    saveRecoveryTicket({
      ...evictedOkTurn,
      chat_session_id: "session",
      owner_view_id: identity.owner_view_id!,
      turn_id: "turn-ok-evicted",
    });
    useStore.getState().pushMessage({
      role: "assistant",
      content: "半截流式旧气泡",
      rustMessageId: "a_ok_final",
      turnIdentity: evictedOkTurn,
    });
    invokeMock.mockImplementation(async (command) => {
      if (command === "llm_attach_current_turn" || command === "llm_turn_recover") {
        return {
          process_epoch: evictedOkTurn.process_epoch,
          watermark: 12,
          turns: [],
          messages: [
            { id: "u_ok", role: "user", content: "重试成功问题", created_at: 3, turn_identity: evictedOkTurn },
            { id: "a_ok_final", role: "assistant", content: "淘汰后回补完整回答", created_at: 4, turn_identity: evictedOkTurn },
          ],
          messages_terminal: "succeeded",
          recovery_unavailable: false,
        };
      }
      return undefined;
    });
    unlisten = await registerLlmEventListener();
    expect(useStore.getState().lastSentText).toBeNull();
    expect(getLastSentImages()).toBeNull();
    expect(useStore.getState().messages.some((m) => Boolean(m.retryText || m.retryImages?.length))).toBe(false);
  });

  it("AA2: 恢复活跃回合后收到实时 aborted、直接快照 aborted、以及 messages_terminal 为 incomplete/无终态证明时均保留重试动作与图片快照", async () => {
    const { setLastSentImages, getLastSentImages } = await import("../lastSentImages");
    const sampleImg = { dataUrl: "data:image/png;base64,iVBORw0KGgo=", mime: "image/png", bytes: 12 };

    const seedRetryBanner = () => {
      useStore.getState().setLastSentText("keep-on-abort");
      setLastSentImages([sampleImg]);
      useStore.getState().pushMessage({
        role: "system",
        kind: "error",
        content: "先前失败可重试",
        action: "retry",
        retryText: "keep-on-abort",
        retryImages: [sampleImg],
        retryHadImages: true,
      });
    };

    // 1) 恢复仍在流式的活跃桌面回合 -> 随后收到实时 chat_finished(finish_reason="aborted", error=null)：绝不清理重试状态。
    seedRetryBanner();
    const liveTurn = snapshot("半截输出", 4, false);
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn" ? recovery(liveTurn) : undefined,
    );
    unlisten = await registerLlmEventListener();
    expect(useStore.getState().llmStreaming).toBe(true);
    sendLlmEvent(event(5, "chat_finished", { finish_reason: "aborted", error: null, current_holder: true }));
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(useStore.getState().lastSentText).toBe("keep-on-abort");
    expect(getLastSentImages()).toHaveLength(1);
    expect(useStore.getState().messages.some((m) => m.retryText === "keep-on-abort")).toBe(true);
    unlisten();
    unlisten = undefined;

    // 2) 直接恢复已处于 finish_reason="aborted" 的快照：同样保留重试状态。
    const abortedTurn: TurnSnapshot = {
      identity,
      live: false,
      current_holder: false,
      ui_finished: true,
      watermark: 6,
      display_events: [
        { kind: "text_delta", message_id: "msg", delta: "被取消输出" },
        { kind: "chat_finished", finish_reason: "aborted" },
      ],
    };
    saveRecoveryTicket({ ...identity, chat_session_id: "session", owner_view_id: identity.owner_view_id!, turn_id: "turn" });
    invokeMock.mockImplementation(async (command) =>
      command === "llm_attach_current_turn" ? recovery(abortedTurn) : undefined,
    );
    unlisten = await registerLlmEventListener();
    expect(useStore.getState().lastSentText).toBe("keep-on-abort");
    expect(getLastSentImages()).toHaveLength(1);
    unlisten();
    unlisten = undefined;

    // 3) messages-only 恢复：messages_terminal="incomplete" 或超出 1024 条终态环无证明（null）时，即使末尾为无工具 assistant 消息也不得猜测成功误清。
    for (const term of ["incomplete", null] as const) {
      const termId = { ...identity, runtime_turn_id: `rt-term-${String(term)}`, turn_id: `turn-term-${String(term)}` };
      saveRecoveryTicket({ ...termId, chat_session_id: "session", owner_view_id: identity.owner_view_id!, turn_id: termId.turn_id });
      invokeMock.mockImplementation(async (command) =>
        command === "llm_attach_current_turn"
          ? {
              process_epoch: termId.process_epoch,
              watermark: 15,
              turns: [],
              messages: [
                { id: "u_inc", role: "user", content: "测试", created_at: 1, turn_identity: termId },
                { id: "a_inc", role: "assistant", content: "看似完整的文本但无成功终态证明", created_at: 2, turn_identity: termId },
              ],
              messages_terminal: term,
              recovery_unavailable: false,
            }
          : undefined,
      );
      unlisten = await registerLlmEventListener();
      expect(useStore.getState().lastSentText).toBe("keep-on-abort");
      expect(getLastSentImages()).toHaveLength(1);
      unlisten();
      unlisten = undefined;
    }
  });
});
