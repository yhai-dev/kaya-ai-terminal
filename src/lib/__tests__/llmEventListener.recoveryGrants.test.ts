import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { invokeMock, sendLlmEvent } from "../../test/setup";
import { useStore } from "../store";
import { registerLlmEventListener } from "../llmEventListener";
import { ownerViewId, saveRecoveryTicket, clearRecoveryTicket, type TurnIdentity, type TurnSnapshot } from "../turnRecovery";
import { handleControlGrantRequest, respondGrantRequest, __resetGrantsForTests, __deferredResumeCountForTests } from "../controlGrants";
import { handleConfigEditRequest, respondConfigEditRequest, __resetConfigEditGrantsForTests, __deferredResumesForTests } from "../configEditGrants";
import * as handoff from "../handoffDispatch";
import * as tauri from "../tauri";

// 两授权模块及其store订阅、queue模块保持真实。只拦最终模型调用/本机IO边界。
const runAgentMock = vi.hoisted(() => vi.fn());
vi.mock("../llm", async (importOriginal) => ({ ...await importOriginal<typeof import("../llm")>(), runAgent: runAgentMock }));
let unlisten: (() => void) | undefined;
let identity: TurnIdentity;
let turn: TurnSnapshot;
function result(value: TurnSnapshot) { return { process_epoch: "epoch", watermark: value.watermark, turns: [value], messages: [], recovery_unavailable: false }; }
function deferredCount(kind: string) { return kind === "control" ? __deferredResumeCountForTests() : __deferredResumesForTests().length; }

beforeEach(async () => {
  await import("../llm");
  __resetGrantsForTests(); __resetConfigEditGrantsForTests(); handoff.__resetHandoffDispatchForTests();
  identity = { process_epoch: "epoch", runtime_turn_id: "runtime", conversation_id: "conv", turn_id: "turn", turn_origin: "desktop", owner_view_id: ownerViewId(), chat_session_id: "session", inline_optimize_attempt_id: null };
  turn = { identity, live: true, current_holder: true, ui_finished: false, watermark: 1, display_events: [] };
  useStore.setState({ chatSessionId: "session", currentConversationId: "conv", messages: [], llmStreaming: false, codingMode: true, shellAlive: true, terminal: { tabs: [], activeTabId: "" }, todoList: [], llm: { ...useStore.getState().llm, provider: "openai-compatible", apiKey: "fake-key", baseUrl: "https://fake.invalid/v1" } });
  saveRecoveryTicket({ ...identity, chat_session_id: "session", owner_view_id: identity.owner_view_id!, turn_id: "turn" });
  invokeMock.mockImplementation(async (command) => command === "llm_attach_current_turn" || command === "llm_turn_recover" ? result(turn) : command === "llm_turn_lifecycle_snapshot" ? { process_epoch: "epoch", watermark: turn.watermark, registry_revision: 1, turns: [turn] } : undefined);
  vi.spyOn(tauri, "controlGrantRespond").mockResolvedValue(undefined);
  vi.spyOn(tauri, "agentConfigEditRespond").mockResolvedValue(undefined);
  vi.spyOn(tauri, "writeToShell").mockResolvedValue(undefined);
  vi.spyOn(handoff, "settleQueueTurn");
  vi.spyOn(handoff, "dispatchAgentTodoNow");
  vi.spyOn(handoff, "fireProgressReport");
  runAgentMock.mockReset(); runAgentMock.mockResolvedValue("started");
  unlisten = await registerLlmEventListener();
  expect(useStore.getState().llmStreaming).toBe(true);
});
afterEach(() => {
  __resetGrantsForTests(); __resetConfigEditGrantsForTests(); handoff.__resetHandoffDispatchForTests();
  unlisten?.(); unlisten = undefined; clearRecoveryTicket(); vi.restoreAllMocks();
});

async function approveDeferred(kind: string) {
  if (kind === "control") {
    await handleControlGrantRequest({ tab_id: "pane", agent_id: "kimi-code", pid: 42, conversation_id: "conv" });
    await respondGrantRequest(useStore.getState().messages.find((message) => message.grantRequest)!.id, true);
    expect(tauri.controlGrantRespond).toHaveBeenCalledTimes(1);
  } else {
    await handleConfigEditRequest({ conversation_id: "conv", agent_id: "kimi-code", path: "/fake/config.json", keys: ["model"] });
    await respondConfigEditRequest(useStore.getState().messages.find((message) => message.configEditRequest)!.id, true);
    expect(tauri.agentConfigEditRespond).toHaveBeenCalledTimes(1);
  }
  expect(deferredCount(kind)).toBe(1);
  expect(runAgentMock).not.toHaveBeenCalled();
}

it.each(["control", "config"])("%s真实批准deferred遇终态恢复：无host resume/queue/写副作用", async (kind) => {
  await approveDeferred(kind);
  turn = { ...turn, live: false, ui_finished: true, watermark: 2, display_events: [{ kind: "chat_finished", finish_reason: "stop" }] };
  window.dispatchEvent(new Event("focus"));
  await vi.waitFor(() => expect(useStore.getState().llmStreaming).toBe(false));
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(runAgentMock).not.toHaveBeenCalled();
  expect(deferredCount(kind)).toBe(1);
  expect(handoff.settleQueueTurn).not.toHaveBeenCalled();
  expect(handoff.dispatchAgentTodoNow).not.toHaveBeenCalled();
  expect(handoff.fireProgressReport).not.toHaveBeenCalled();
  expect(tauri.writeToShell).not.toHaveBeenCalled();
  expect(kind === "control" ? tauri.controlGrantRespond : tauri.agentConfigEditRespond).toHaveBeenCalledTimes(1);
  expect(useStore.getState().todoList).toEqual([]);
});

it.each(["control", "config"])("%s真实批准deferred遇holder降级：无host resume/queue/写副作用", async (kind) => {
  await approveDeferred(kind);
  const b = { ...identity, runtime_turn_id: "b-runtime", turn_id: "b-turn", turn_origin: "im", owner_view_id: null, chat_session_id: null };
  sendLlmEvent({ kind: "user_message_committed", turn_identity: b, event_seq: 2, current_holder: true, conversation_id: "conv", turn_id: "b-turn", turn_origin: "im", message_id: "b-user", content: "B input", ts: 2 });
  expect(useStore.getState().llmStreaming).toBe(false);
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(runAgentMock).not.toHaveBeenCalled();
  expect(deferredCount(kind)).toBe(1);
  expect(handoff.settleQueueTurn).not.toHaveBeenCalled();
  expect(handoff.dispatchAgentTodoNow).not.toHaveBeenCalled();
  expect(handoff.fireProgressReport).not.toHaveBeenCalled();
  expect(tauri.writeToShell).not.toHaveBeenCalled();
  expect(kind === "control" ? tauri.controlGrantRespond : tauri.agentConfigEditRespond).toHaveBeenCalledTimes(1);
  expect(useStore.getState().todoList).toEqual([]);
});

it.each(["control", "config"])("%s真实finish仍驱动批准deferred补发，不吞正常沿", async (kind) => {
  await approveDeferred(kind);
  sendLlmEvent({ kind: "chat_finished", turn_identity: identity, event_seq: 2, current_holder: true, conversation_id: "conv", turn_id: "turn", turn_origin: "desktop", finish_reason: "stop", ts: 2 });
  await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
  expect(runAgentMock.mock.calls[0][0]).toMatchObject({ messageKind: "host" });
  expect(deferredCount(kind)).toBe(0);
});
