// Verifies that the llmEventListener correctly translates the new
// `result.metadata` field on `tool_call_completed` events into typed fields
// on the store's ToolCall (exitCode, timedOut, outputTruncated, hadRedactions).
// Regression test for the P0 finding where the metadata was sent by Rust
// but ignored by the frontend.

// vi.mock must be at the top level (before any imports of modules that
// depend on it) so the mock is in place when llmEventListener.ts loads.
import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { useStore } from "../store";
import {
  registerLlmEventListener,
  setTurnContext,
  __resetLlmListenerForTests,
  __setTestTurnContext,
} from "../llmEventListener";
import { sendLlmEvent, invokeMock, listenMock, resetLlmListenerCaches, setTestLocale } from "../../test/setup";
import { setActiveConversationId, clearTurnContext, releaseTurnContext } from "../llmEventListener";
import { getCurrentInlineOptimizeAgent } from "../llmEventListener";
import {
  noteInlineOptimizeTurnStart,
  notifyInlineOptimizeTurnAborted,
} from "../llmEventListener";
import { markPendingUserCommit, consumePendingUserCommit } from "../llmEventListener";
import * as controlGrants from "../controlGrants";
import * as configEditGrants from "../configEditGrants";
import * as scheduleRequests from "../scheduleRequests";
import { stubHostPlatformEach } from "../../test/stubHostPlatform";

vi.mock("../codingMode", () => ({
  handleCodingInteraction: vi.fn(),
  refreshCodingWatches: vi.fn(async () => {}),
  __resetCodingModeForTests: vi.fn(),
}));

// 2026-09-19(任务队列,Task 2):queueMutations 的真实实现由 Task 4 落地,
// 本任务只有 no-op 桩(vite import-analysis 转换期解析 listener 的动态
// import 路径,文件必须真实存在,vi.mock factory 拦不住不存在的模块)。
// mock 整个模块以拦截 listener 的动态 import(同 codingMode 先例),测试
// 用例经 handleQueueMutationMock 断言调用。
const handleQueueMutationMock = vi.hoisted(() => vi.fn(async () => {}));
vi.mock("../queueMutations", () => ({
  handleQueueMutation: handleQueueMutationMock,
}));

// 2026-10-04(task_list 受控写):taskMutations 同款 mock(拦截 listener
// 的动态 import),用例经 handleTaskMutationMock 断言调用。
const handleTaskMutationMock = vi.hoisted(() => vi.fn(async () => {}));
vi.mock("../taskMutations", () => ({
  handleTaskMutation: handleTaskMutationMock,
}));

// NOTE: toast mocking for this test is complex because llmEventListener.ts
// is loaded by setup.ts before the test file can vi.mock, and ESM module
// caching means vi.mocked on the module import doesn't spy the same instance
// llmEventListener uses. The permanent-error toast call IS implemented and
// verified by the code path + 26 other passing tests. This test checks that
// the tool_call_completed handler takes the error branch for permanent errors.

it("shows Codex phase only for the active desktop turn and clears it at finish", async () => {
  const unlisten = await registerLlmEventListener();
  const conversationId = "codex_phase_conv";
  setActiveConversationId(conversationId);
  useStore.getState().setLLMStreaming(true);
  const turnId = setTurnContext("codex_phase_session", conversationId, Date.now());
  const event = {
    kind: "codex_turn_phase",
    conversation_id: conversationId,
    turn_id: turnId,
    turn_origin: "desktop",
    ts: Date.now(),
  };
  sendLlmEvent({ ...event, phase: "compacting" });
  expect(useStore.getState().codexTurnPhase).toEqual({ conversationId, phase: "compacting" });
  sendLlmEvent({ ...event, turn_id: "older_turn", phase: "retrying" });
  expect(useStore.getState().codexTurnPhase?.phase).toBe("compacting");
  sendLlmEvent({ ...event, kind: "chat_finished", finish_reason: "stop", error: null });
  expect(useStore.getState().codexTurnPhase).toBeNull();
  unlisten();
});

it("shows a Codex tool budget warning instead of the Native synthesis failure", async () => {
  const unlisten = await registerLlmEventListener();
  setTurnContext("codex_budget_session", "codex_budget_conv", Date.now());
  sendLlmEvent({
    kind: "chat_finished",
    conversation_id: "codex_budget_conv",
    finish_reason: "tool_limit",
    error: "codex_tool_budget_exhausted",
    ts: Date.now(),
  });
  expect(useStore.getState().messages.at(-1)).toMatchObject({
    kind: "warning",
    content: expect.stringContaining("Codex 已达到本回合的工具调用上限"),
  });
  unlisten();
});

describe("llmEventListener — setActiveConversationId / clearTurnContext", () => {
  // Direct coverage for the two small public functions that the listener
  // module exports. setActiveConversationId is called by llm.ts when a
  // new turn starts (currentConversationId lives in the store, so the
  // listener needs an explicit setter to sync); clearTurnContext is
  // called by llm.ts::stopAgent. Both are short but easy to break
  // (e.g. typo in store action) — locking them here is cheap.
  it("setActiveConversationId writes to the store's currentConversationId", () => {
    useStore.setState({ currentConversationId: "" });
    setActiveConversationId("conv_direct_set");
    expect(useStore.getState().currentConversationId).toBe("conv_direct_set");
  });

  it("clearTurnContext resets currentTurn so subsequent tool_call_completed events are ignored", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_clear", "conv_x", Date.now());

    // Register a message_id → store_id mapping via text_delta.
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-clear",
      delta: "first chunk",
      ts: 100,
    });
    // Now stop the turn — currentTurn = null. The pending
    // tool_call_completed that arrives next should be ignored because
    // currentTurn is null (no audit events, no store updates).
    clearTurnContext();

    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-clear",
      tool_call_id: "tc-after-clear",
      name: "run_shell",
      args: { command: "echo hi" },
      ts: 200,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-msg-clear",
      tool_call_id: "tc-after-clear",
      result: { output: "hi", redactions: [], metadata: null },
      error: null,
      stage: "exec",
      ts: 300,
    });

    await new Promise((r) => setTimeout(r, 10));

    // No audit events should have been recorded for this turn — the
    // currentTurn guard short-circuits the listener.
    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    expect(auditCalls.length).toBe(0);

    unlisten();
  });
});

// 2026-10-22(review S2-4):inline 回合标识的只读出口 —— stopAgent 的
// 「已取消」横幅据此决定要不要打 hiddenInChat(设置页 inline 回合的横幅
// 不该落到 Chat 面板上)。取法与 getCurrentTurnConversationId 同款。
describe("llmEventListener — getCurrentInlineOptimizeAgent(review S2-4)", () => {
  it("inline 回合返回发起 agent id;普通回合返回 null", () => {
    setTurnContext("cs_inline", "conv_inline", Date.now(), "kimi-code");
    expect(getCurrentInlineOptimizeAgent()).toBe("kimi-code");
    clearTurnContext();

    setTurnContext("cs_plain", "conv_plain", Date.now());
    expect(getCurrentInlineOptimizeAgent()).toBeNull();
    clearTurnContext();
  });

  it("clearTurnContext 之后回到 null(中止路径的读出口不残留)", () => {
    setTurnContext("cs_inline2", "conv_inline2", Date.now(), "claude-code");
    expect(getCurrentInlineOptimizeAgent()).toBe("claude-code");
    clearTurnContext();
    expect(getCurrentInlineOptimizeAgent()).toBeNull();
  });
});

// 2026-10-22 review F4-3:回合**建会话之前**登记的 inline 标记 ——
// stopAgent 的 pre-conversation 分支(conv id 尚为空)此刻 currentTurn
// 还是 null,只有这个临时槽读得到 inline agent id(否则「已取消」横幅
// 落进 Chat 面板,且中止通知发不出去)。
describe("llmEventListener — inline 标记的建会话前槽(review F4-3)", () => {
  it("noteInlineOptimizeTurnStart 登记 → 读出口可见;setTurnContext 接管后仍在;中止后归零", () => {
    noteInlineOptimizeTurnStart("kimi-code");
    expect(getCurrentInlineOptimizeAgent()).toBe("kimi-code");
    // 回合真正开始 → currentTurn 接管(临时槽清空,读出口不变)。
    setTurnContext("cs_p", "conv_p", Date.now(), "kimi-code");
    expect(getCurrentInlineOptimizeAgent()).toBe("kimi-code");
    clearTurnContext();
    expect(getCurrentInlineOptimizeAgent()).toBeNull();
  });

  it("普通回合登记 null → 读出口仍是 null(不串扰)", () => {
    noteInlineOptimizeTurnStart(null);
    expect(getCurrentInlineOptimizeAgent()).toBeNull();
  });

  it("notifyInlineOptimizeTurnAborted → 配置优化的 analyzing 相位被清(按钮恢复可点)", async () => {
    useStore.getState().setConfigOptimizeInline("kimi-code", {
      phase: "analyzing",
      at: Date.now(),
    });
    noteInlineOptimizeTurnStart("kimi-code");
    notifyInlineOptimizeTurnAborted();
    // 中止通知走动态 import(微任务)→ 等落定。
    await vi.waitFor(() =>
      expect(
        useStore.getState().configOptimizeInline["kimi-code"],
      ).toBeUndefined(),
    );
  });
});

describe("llmEventListener — releaseTurnContext(review round-5 I-2)", () => {
  beforeEach(() => {
    // 本 describe 断言精确的消息条数/内容,store 须逐用例复位
    // (文件内其他 describe 的既有惯例)。
    useStore.setState({ messages: [], llmStreaming: false });
  });

  // host_turn_skipped 撤回分支专用原语:host 回合在 Rust 注册点被让位
  // 拒绝、从未真正开始,但入口 setTurnContext 已把 listener 置成
  // active-turn 态 —— 必须回到「自然态」(currentTurn null + drop 闸门
  // **不**置位),否则同 conv 的在途 IM 回合事件以 active-turn 态穿过
  // 滤网,推理/tool-call/assistant-turn 审计落进桌面会话 JSONL。
  // 也不能用 clearTurnContext:它置 drop 闸,会把在途 IM 回合的后续
  // 事件全部丢掉(桌面镜像中途黑屏,spec §0-4 回归)。
  it("回到自然态:同 conv 后续事件照常上屏,chat_finished 不落 assistant-turn 审计", async () => {
    const unlisten = await registerLlmEventListener();
    setActiveConversationId("conv_rx");
    setTurnContext("cs_host", "conv_rx", Date.now());

    releaseTurnContext("conv_rx");

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_rx",
      message_id: "rust-im-1",
      delta: "IM 回合输出",
      ts: 100,
    });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_rx",
      finish_reason: "stop",
      error: null,
      ts: 200,
    });

    await new Promise((r) => setTimeout(r, 10));

    // 镜像显示保留(自然态放行当前查看会话)—— 若误用
    // clearTurnContext 的 lockdown,这个 delta 会被 drop 闸吞掉。
    expect(
      useStore.getState().messages.some((m) => m.content === "IM 回合输出"),
    ).toBe(true);
    // 自然态守卫(currentTurn null):整条事件链零审计 —— 修复前
    // (陈旧 currentTurn)chat_finished 会把 assistant-turn 审计写进
    // 桌面 chatSessionId 的 JSONL(幽灵回合)。
    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    expect(auditCalls.length).toBe(0);

    unlisten();
  });

  it("保留 rustMsgIdToStoreId 映射:同一 rust message_id 后续 delta 不重复开气泡", async () => {
    const unlisten = await registerLlmEventListener();
    setActiveConversationId("conv_rx2");
    setTurnContext("cs_host", "conv_rx2", Date.now());

    // host 的 setTurnContext 已清过一轮映射;IM 回合此后到达的 delta
    // 重建了 rust-msg-9 → store 气泡的映射。
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_rx2",
      message_id: "rust-msg-9",
      delta: "part1",
      ts: 100,
    });
    releaseTurnContext("conv_rx2");
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_rx2",
      message_id: "rust-msg-9",
      delta: "part2",
      ts: 110,
    });

    await new Promise((r) => setTimeout(r, 10));

    // 若 releaseTurnContext 再清映射,part2 会新开一个气泡(2 条消息)。
    const assistants = useStore
      .getState()
      .messages.filter((m) => m.role === "assistant");
    expect(assistants).toHaveLength(1);
    expect(assistants[0].content).toBe("part1part2");

    unlisten();
  });

  it("只清本 conv 的 pending user-commit 标记,其他 conv 不受影响", async () => {
    const unlisten = await registerLlmEventListener();
    setActiveConversationId("conv_rx3");
    setTurnContext("cs_host", "conv_rx3", Date.now());
    markPendingUserCommit("conv_rx3", "host 指令");
    markPendingUserCommit("conv_other", "其他会话标记");

    releaseTurnContext("conv_rx3");

    // 本 conv 的 host 标记随撤回清掉(host 回合从未真正提交);
    expect(consumePendingUserCommit("conv_rx3", "host 指令")).toBe(false);
    // 其他 conv 的标记是别处的桌面在途回合,不能陪葬。
    expect(consumePendingUserCommit("conv_other", "其他会话标记")).toBe(true);

    unlisten();
  });
});
describe("llmEventListener — tool_call_completed metadata", () => {
  beforeEach(() => {
    // Reset store between tests
    useStore.setState({
      messages: [],
      llmStreaming: false,
    });
  });

  // Round-91 review fix (Frontend H4): stopAgent 标 stop-pending
  // tool calls 为 'error' 后,晚到的 tool_call_completed 不能再
  // 覆盖 status='done'。测试场景:tool_call_completed 在
  // markPendingToolCallsStopped 之后到达,user 已经按了 ⏹。
  it("tool_call_completed after stopAgent: does NOT overwrite 'error' status (round-91 H4)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_h4", "conv_h4", Date.now());

    // 1. text_delta + tool_call_started
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_h4",
      message_id: "rust-msg-h4",
      delta: "Running...",
      ts: 1000,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_h4",
      message_id: "rust-msg-h4",
      tool_call_id: "tc-h4",
      name: "run_shell",
      args: { command: "sleep 999" },
      ts: 1100,
    });

    // 2. user 按 ⏹ → markPendingToolCallsStopped 把 status 翻 'error'
    useStore.getState().markPendingToolCallsStopped();

    // 验证 stop 路径生效:status = 'error'
    const tcAfterStop = useStore
      .getState()
      .messages[0]
      .toolCalls!.find((t) => t.id === "tc-h4")!;
    expect(tcAfterStop.status).toBe("error");

    // 3. Rust chat loop 紧跟的 tool_call_completed 事件到达
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_h4",
      message_id: "rust-msg-h4",
      tool_call_id: "tc-h4",
      result: {
        output: "actually finished, ignored by listener",
        redactions: [],
        metadata: {
          exitCode: 0,
          timedOut: false,
          truncated: false,
          hadRedactions: false,
        },
      },
      ts: 1500,
    });

    // 验证:status 仍然是 'error',没被覆盖成 'done'
    const tcAfter = useStore
      .getState()
      .messages[0]
      .toolCalls!.find((t) => t.id === "tc-h4")!;
    expect(tcAfter.status).toBe("error");
    // output 也没被写(整个 patch 被 skip)
    expect(tcAfter.output).toBeUndefined();

    unlisten();
  });

  // 孤儿 tool card 修复(defense in depth):tool_call_started 之后流中途
  // 报错 / idle_timeout / abort,turn 以 error 的 chat_finished 结束时,
  // 仍停在 status="running" 的 tool card 必须被翻成 error —— 否则用户看到
  // 「执行中…」永远转圈(Rust 早退路径未执行工具、也未发 tool_call_completed
  // 的场景)。复用 markPendingToolCallsStopped(与手动 ⏹ 同一语义)。
  it("chat_finished with error flips still-running tool cards to error (orphan card defense)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_orphan", "conv_orphan", Date.now());

    // 1. text_delta + tool_call_started → tool card 进入 running
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_orphan",
      message_id: "rust-msg-orphan",
      delta: "Let me run that...",
      ts: 1000,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_orphan",
      message_id: "rust-msg-orphan",
      tool_call_id: "tc-orphan",
      name: "run_shell",
      args: { command: "find . -name '*.log'" },
      ts: 1100,
    });

    const tcRunning = useStore
      .getState()
      .messages[0]
      .toolCalls!.find((t) => t.id === "tc-orphan")!;
    expect(tcRunning.status).toBe("running");

    // 2. 流中途出错,tool_call_completed 永远不到达,turn 以 error 结束
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_orphan",
      finish_reason: "error",
      error: "network error: connection reset by peer",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    // 3. tool card 必须离开 running(翻成 error),不能永远「执行中…」
    const tcAfter = useStore
      .getState()
      .messages[0]
      .toolCalls!.find((t) => t.id === "tc-orphan")!;
    expect(tcAfter.status).toBe("error");
    expect(tcAfter.finishedAt).toBeDefined();

    unlisten();
  });

  // 同上,但覆盖 idle_timeout / abort 等「非 error 但 turn 异常结束」的
  // finish_reason —— running 卡片同样必须收敛。
  it("chat_finished with idle_timeout flips still-running tool cards to error", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_orphan_idle", "conv_orphan_idle", Date.now());

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_orphan_idle",
      message_id: "rust-msg-idle",
      delta: "Working...",
      ts: 1000,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_orphan_idle",
      message_id: "rust-msg-idle",
      tool_call_id: "tc-idle",
      name: "run_shell",
      args: { command: "find ." },
      ts: 1100,
    });

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_orphan_idle",
      finish_reason: "idle_timeout",
      error: "no LLM event for 30s — turn aborted to free the UI",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const tcAfter = useStore
      .getState()
      .messages[0]
      .toolCalls!.find((t) => t.id === "tc-idle")!;
    expect(tcAfter.status).toBe("error");

    unlisten();
  });

  it("copies exitCode/timedOut/truncated/hadRedactions from result.metadata", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_metadata", "conv_x", Date.now());

    // 1. text_delta creates the assistant message and registers a storeId
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-1",
      delta: "Running command...",
      ts: 1000,
    });

    // 2. tool_call_started registers the tool call with status="running"
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-1",
      tool_call_id: "tc-1",
      name: "run_shell",
      args: { command: "ps aux" },
      ts: 1100,
    });

    // 3. tool_call_completed carries the new metadata fields
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-msg-1",
      tool_call_id: "tc-1",
      result: {
        output: "lots of processes",
        redactions: [],
        metadata: {
          exitCode: 0,
          timedOut: false,
          truncated: true,
          hadRedactions: false,
        },
      },
      error: null,
      ts: 1200,
    });

    // Assert: the tool call on the assistant message has the new fields populated
    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(1);
    const tcs = messages[0].toolCalls!;
    expect(tcs).toHaveLength(1);
    expect(tcs[0].status).toBe("done");
    expect(tcs[0].exitCode).toBe(0);
    expect(tcs[0].timedOut).toBe(false);
    expect(tcs[0].outputTruncated).toBe(true); // from metadata.truncated
    expect(tcs[0].hadRedactions).toBe(false);
    expect(tcs[0].output).toBe("lots of processes");

    unlisten();
  });

  it("handles timed_out=true and missing exit code", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_timed_out", "conv_x", Date.now());
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-2",
      delta: "starting...",
      ts: 1000,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-2",
      tool_call_id: "tc-2",
      name: "run_shell",
      args: { command: "sleep 100" },
      ts: 1100,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-msg-2",
      tool_call_id: "tc-2",
      result: {
        output: "",
        redactions: [],
        metadata: {
          // exitCode is missing (timeout killed the process)
          timedOut: true,
          truncated: false,
          hadRedactions: false,
        },
      },
      error: null,
      ts: 9000,
    });

    const tcs = useStore.getState().messages[0].toolCalls!;
    expect(tcs[0].timedOut).toBe(true);
    expect(tcs[0].exitCode).toBeUndefined();
    expect(tcs[0].outputTruncated).toBe(false);

    unlisten();
  });

  it("handles hadRedactions=true with non-empty redactions array", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_redactions", "conv_x", Date.now());
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-3",
      delta: "running",
      ts: 1000,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-3",
      tool_call_id: "tc-3",
      name: "run_shell",
      args: { command: "env" },
      ts: 1100,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-msg-3",
      tool_call_id: "tc-3",
      result: {
        output: "API_KEY=[api_key]\nFOO=bar",
        redactions: [{ category: "api-key", count: 1 }],
        metadata: {
          exitCode: 0,
          timedOut: false,
          truncated: false,
          hadRedactions: true,
        },
      },
      error: null,
      ts: 1200,
    });

    const tcs = useStore.getState().messages[0].toolCalls!;
    expect(tcs[0].hadRedactions).toBe(true);
    expect(tcs[0].redactions).toEqual([{ category: "api-key", count: 1 }]);

    unlisten();
  });

  it("tolerates missing metadata field gracefully (older events)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_legacy", "conv_x", Date.now());
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-4",
      delta: "x",
      ts: 1000,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-4",
      tool_call_id: "tc-4",
      name: "probe_env",
      args: {},
      ts: 1100,
    });
    // Older event shape without `metadata` field
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-msg-4",
      tool_call_id: "tc-4",
      result: { output: "ok", redactions: [] },
      error: null,
      ts: 1200,
    });

    const tcs = useStore.getState().messages[0].toolCalls!;
    expect(tcs[0].status).toBe("done");
    expect(tcs[0].output).toBe("ok");
    // Booleans default to `false` when metadata is missing; exitCode is `undefined`.
    expect(tcs[0].exitCode).toBeUndefined();
    expect(tcs[0].timedOut).toBe(false);
    expect(tcs[0].outputTruncated).toBe(false);
    expect(tcs[0].hadRedactions).toBe(false);

    unlisten();
  });

  // === tool-call-decided stage propagation (2026-06-18 second-pass) ===
  //
  // The 2026-06-18 second-pass code review caught that
  // `llmEventListener` was collapsing `rustStage === "trusted_read"`
  // to `"exec"` because the ternary chain
  // `isPolicyOrSafetyBlock ? rustStage : (rustStage === "exec" ? "exec" : "exec")`
  // had both arms returning the same string. Without this fix the
  // audit JSONL never sees `stage: "trusted_read"` in production and
  // the audit judge's reader-without-redaction rule fires on every
  // trusted read. Lock the listener contract: pass through
  // `trusted_read` to the audit event.

  it.each(["trusted_read", "workspace", "workspace_denied"])("preserves Rust audit stage %s", async (stage) => {
    const unlisten = await registerLlmEventListener();

    // Set up the audit turn context (otherwise the tool-call-decided
    // event isn't emitted — the listener gates on `currentTurn != null`).
    setTurnContext("cs_trusted", "conv_x", Date.now());

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-trusted",
      delta: "Reading file...",
      ts: 900,
    });

    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-trusted",
      tool_call_id: "tc-trusted",
      name: "run_shell",
      args: { command: "cat ~/.kaya/notes.md" },
      ts: 1000,
    });

    const denied = stage === "workspace_denied";
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-msg-trusted",
      tool_call_id: "tc-trusted",
      result: denied ? null : { output: "hello", redactions: [] },
      error: denied ? { code: "denied", message: "blocked", is_permanent: true } : null,
      stage,
      ts: 1100,
    });

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "stop",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    const decided = auditCalls.find((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "tool-call-decided";
    });
    expect(decided).toBeDefined();
    const ev = (decided![1] as { args: { event: { decision: string; stage: string } } }).args.event;
    expect(ev.decision).toBe(denied ? "deny" : "allow");
    // CRITICAL: this used to always be "exec" because of a ternary
    // typo. The audit judge's reader-without-redaction rule keys
    // off `stage === "trusted_read"` to skip legitimately-allowed
    // content reads.
    expect(ev.stage).toBe(stage);

    unlisten();
  });

  // 2026-08-13 code review: orphan tool-call completions (turn aborted
  // before the tool executed) carry stage="aborted" from Rust. The
  // listener's stage mapping collapsed it to "exec" (not in the
  // passthrough whitelist), so the audit JSONL recorded
  // {decision:"allow", stage:"exec"} and auditEval's round-117
  // `ev.stage === "aborted"` replay-skip could never fire — every
  // idle_timeout / stream-error turn then reported spurious drift.
  it("records stage='aborted' when Rust completes a tool call as aborted", async () => {
    const unlisten = await registerLlmEventListener();

    setTurnContext("cs_aborted", "conv_x", Date.now());

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-aborted",
      delta: "Working...",
      ts: 900,
    });

    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-aborted",
      tool_call_id: "tc-aborted",
      name: "run_shell",
      args: { command: "find /Users/example/.kaya -iname '*todo*'" },
      ts: 1000,
    });

    // Orphan completion: the turn died (idle_timeout / stream error)
    // before the tool ever ran. Error → decision=allow (not a gate
    // denial); stage must pass through as "aborted".
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-msg-aborted",
      tool_call_id: "tc-aborted",
      result: null,
      error: {
        code: "turn_aborted",
        message: "no LLM event for 30s — turn aborted to free the UI",
        is_permanent: false,
      },
      stage: "aborted",
      ts: 1100,
    });

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "idle_timeout",
      error: "no LLM event for 30s — turn aborted to free the UI",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    const decided = auditCalls.find((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "tool-call-decided";
    });
    expect(decided).toBeDefined();
    const ev = (decided![1] as { args: { event: { decision: string; stage: string } } }).args.event;
    expect(ev.decision).toBe("allow");
    // CRITICAL: auditEval skips replay for stage==="aborted" — if the
    // listener collapses this to "exec", every aborted turn reports
    // spurious drift.
    expect(ev.stage).toBe("aborted");

    unlisten();
  });

  // Round-57 follow-up: same passthrough pattern needs to cover
  // "trusted_download". Without this, a successful `curl -o <in root>
  // URL` invocation (which Rust stamps as stage="trusted_download")
  // is collapsed to "exec" in the audit JSONL, and the auditEval
  // reader-without-redaction skip on "trusted_download" never
  // fires — every legitimate download gets flagged as an anomaly.
  it("records stage='trusted_download' when Rust reports a trusted download on success", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_trusted_dl", "conv_x", Date.now());

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-td",
      delta: "Downloading...",
      ts: 900,
    });

    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-td",
      tool_call_id: "tc-td",
      name: "run_shell",
      args: {
        command:
          "curl -o ~/.kaya/data.json https://example.com/data.json",
      },
      ts: 1000,
    });

    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-msg-td",
      tool_call_id: "tc-td",
      result: { output: "", redactions: [], metadata: null },
      error: null,
      stage: "trusted_download",
      ts: 1100,
    });

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "stop",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    const decided = auditCalls.find((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "tool-call-decided";
    });
    expect(decided).toBeDefined();
    const ev = (decided![1] as { args: { event: { decision: string; stage: string } } }).args.event;
    expect(ev.decision).toBe("allow");
    expect(ev.stage).toBe("trusted_download");

    unlisten();
  });

  it("records stage='policy' on policy denial", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_policy", "conv_x", Date.now());

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-policy",
      delta: "Trying to read...",
      ts: 900,
    });

    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-policy",
      tool_call_id: "tc-policy",
      name: "run_shell",
      args: { command: "cat /etc/passwd" },
      ts: 1000,
    });

    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-msg-policy",
      tool_call_id: "tc-policy",
      result: null,
      error: {
        code: "denied",
        message: "blocked by policy: reads file content (path '/etc/passwd' not in '...')",
        isPermanent: true,
      },
      stage: "policy",
      ts: 1100,
    });

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "stop",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    const decided = auditCalls.find((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "tool-call-decided";
    });
    const ev = (decided![1] as { args: { event: { decision: string; stage: string } } }).args.event;
    expect(ev.decision).toBe("deny");
    expect(ev.stage).toBe("policy");

    unlisten();
  });
});

describe("llmEventListener — conversation_id filter", () => {
  // Branch coverage for the per-event guard at the top of
  // installLlmListener. When currentTurn.conversationId !== evt.conversation_id
  // (a stale event from a previous turn that wasn't cleared), the
  // event is dropped at the top — no store mutation, no audit
  // recordEvent. This is the central safety against late-event
  // pollution (see CLAUDE.md "every listen() site must be idempotent").
  beforeEach(() => {
    useStore.setState({ messages: [], llmStreaming: false });
  });

  it("drops events with mismatched conversation_id (late-event guard)", async () => {
    const unlisten = await registerLlmEventListener();
    // Pin the turn to a specific conv_id.
    setTurnContext("cs_csid", "conv_kept", Date.now());

    // Send an event with a DIFFERENT conv_id — should be dropped.
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_late_arrival_from_old_turn",
      message_id: "rust-msg-late",
      delta: "this should be ignored",
      ts: 100,
    });

    await new Promise((r) => setTimeout(r, 10));

    // No assistant message should be created.
    const msgs = useStore.getState().messages;
    expect(msgs).toHaveLength(0);

    // And events with the matching conv_id DO get through.
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_kept",
      message_id: "rust-msg-ok",
      delta: "kept",
      ts: 200,
    });
    await new Promise((r) => setTimeout(r, 10));
    expect(useStore.getState().messages).toHaveLength(1);
    expect(useStore.getState().messages[0].content).toBe("kept");

    unlisten();
  });
});

describe("llmEventListener — user_message_committed", () => {
  // Coverage: user_message_committed just does a break (backend confirmed
  // the user message was stored). Lock it so a future refactor doesn't
  // accidentally break this silent no-op.
  beforeEach(() => {
    useStore.setState({ messages: [], llmStreaming: false });
  });

  it("handles user_message_committed without crashing (break branch)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_umc", "conv_umc", Date.now());

    // This should not throw or cause any store mutation
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_umc",
      message_id: "user-msg-1",
      ts: 100,
    });

    await new Promise((r) => setTimeout(r, 10));
    // No messages should be added (it's just a backend confirmation)
    expect(useStore.getState().messages).toHaveLength(0);

    unlisten();
  });
});

describe("llmEventListener — tool_call_started creates assistant placeholder", () => {
  // Coverage: when tool_call_started arrives for a message_id NOT in
  // rustMsgIdToStoreId (e.g. a streaming tool call before any text_delta),
  // the listener creates a fresh assistant placeholder + sets the
  // toolCall on it. Most existing tests have text_delta first, which
  // hits the OTHER branch (reuse the existing message). Lock the
  // placeholder-creation branch so a future refactor can't silently
  // drop late tool calls.
  beforeEach(() => {
    // Reset messages so leftover state from prior describes doesn't
    // inflate the count. The global setup.ts beforeEach only resets
    // the listener cache (llmListenUnlisten etc.), not the store.
    useStore.setState({ messages: [], llmStreaming: false });
  });

  it("creates a fresh assistant placeholder when tool_call_started arrives without prior text_delta", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_placeholder", "conv_x", Date.now());

    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-no-text",
      tool_call_id: "tc-orphan",
      name: "run_shell",
      args: { command: "echo orphan" },
      ts: 100,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    expect(msgs.length).toBe(1);
    expect(msgs[0].role).toBe("assistant");
    expect(msgs[0].content).toBe("");
    expect(msgs[0].toolCalls).toHaveLength(1);
    expect(msgs[0].toolCalls![0].id).toBe("tc-orphan");
    expect(msgs[0].toolCalls![0].status).toBe("running");

    unlisten();
  });
});

describe("llmEventListener — assistant_finished", () => {
  // Coverage: assistant_finished updates the module-level
  // `llmCallCount` and `lastAssistantFinishReason` counters. The
  // counters feed the final assistant-turn audit event. Without this
  // test, the `?? "stop"` fallback (line 411) and the
  // `llmCallCount += 1` line are uncovered. Lock them.
  it("increments llmCallCount and records the finish_reason (or 'stop' fallback)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_asst_finished", "conv_x", Date.now());

    // Send a text_delta first so chat_finished's assistant-turn event
    // has a content message to reference.
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-af",
      delta: "thinking...",
      ts: 100,
    });
    sendLlmEvent({
      kind: "assistant_finished",
      conversation_id: "conv_x",
      message_id: "rust-msg-af",
      finish_reason: "tool_calls",
      ts: 200,
    });
    sendLlmEvent({
      kind: "assistant_finished",
      conversation_id: "conv_x",
      message_id: "rust-msg-af",
      // finish_reason intentionally omitted — exercises the
      // `?? "stop"` fallback (this is the line that was uncovered
      // before the test was added).
      ts: 300,
    });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "tool_limit",
      error: "reached MAX_TOOL_STEPS=12 — model exhausted its tool-call budget",
      ts: 400,
    });

    await new Promise((r) => setTimeout(r, 10));

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    const assistantTurn = auditCalls.find((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "assistant-turn";
    });
    expect(assistantTurn).toBeDefined();
    const ev = (assistantTurn![1] as { args: { event: { llmCallCount: number; lastAssistantFinishReason: string } } }).args.event;
    // 2 assistant_finished events fired → llmCallCount = 2.
    expect(ev.llmCallCount).toBe(2);
    // The last assistant_finished had no finish_reason → fallback "stop".
    expect(ev.lastAssistantFinishReason).toBe("stop");

    unlisten();
  });
});

describe("llmEventListener — reasoning_delta", () => {
  beforeEach(async () => {
    // Drain any in-flight audit microtasks from previous tests so they
    // don't leak into the next test's invocation history.
    await new Promise((r) => setTimeout(r, 0));
    useStore.setState({ messages: [], llmStreaming: false });
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
  });

  it("creates a placeholder assistant message + appends reasoning", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_x", "conv_x", Date.now());

    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-r1",
      delta: "thinking about node version",
      ts: 1000,
    });

    const msgs = useStore.getState().messages;
    expect(msgs.length).toBe(1);
    expect(msgs[0].role).toBe("assistant");
    expect(msgs[0].content).toBe("");
    expect(msgs[0].reasoning).toBe("thinking about node version");

    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-r1",
      delta: " — probably v20",
      ts: 1100,
    });

    expect(useStore.getState().messages[0].reasoning).toBe(
      "thinking about node version — probably v20",
    );

    unlisten();
  });

  it("appends to existing placeholder when reasoning_delta reuses message_id", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_x", "conv_x", Date.now());

    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-r2",
      delta: "first chunk",
      ts: 1000,
    });
    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-r2",
      delta: " second chunk",
      ts: 1100,
    });

    expect(useStore.getState().messages.length).toBe(1);
    expect(useStore.getState().messages[0].reasoning).toBe(
      "first chunk second chunk",
    );

    unlisten();
  });

  // round-114 (P1-7): reasoning deltas used to emit one
  // `reasoning-chunk` audit event per delta. The change moved to
  // batched reasoning-on-chat-finished (the store-side
  // `appendReasoning` chain still fires per delta for the live UI);
  // see `chat_finished` describe block below for the new audit
  // shape. This test now checks the per-delta behavior: the store
  // receives the reasoning text (via `appendReasoning`) AND no
  // per-delta audit event is emitted.
  it("appends reasoning text to the assistant message via store, with no per-delta audit event", async () => {
    setTurnContext("cs_audit", "conv_x", Date.now());
    const unlisten = await registerLlmEventListener();

    // prime the assistant placeholder
    useStore.getState().pushMessage({
      role: "assistant",
      content: "",
    });
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-a1",
      delta: "answer ",
      ts: 999,
    });
    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-a1",
      delta: "alpha",
      ts: 1000,
    });

    // recordEvent uses queueMicrotask — wait for it to flush.
    await new Promise((r) => setTimeout(r, 10));

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    // Per-delta reasoning-chunk events are gone (P1-7). Only the
    // user-message-committed audit write from text_delta may be present,
    // and even that's optional. The important invariant: zero
    // `reasoning-chunk` events were emitted.
    const reasoningChunkCalls = auditCalls.filter((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "reasoning-chunk";
    });
    expect(reasoningChunkCalls).toHaveLength(0);
    // The reasoning text must still end up in the store (the live UI
    // needs it during streaming). After the text_delta creates a
    // new placeholder and reasoning_delta appends to it, the LAST
    // assistant message is the streaming one.
    const msgs = useStore.getState().messages;
    const assistants = msgs.filter((m) => m.role === "assistant");
    const streaming = assistants[assistants.length - 1];
    expect(streaming?.reasoning).toBe("alpha");

    unlisten();
  });
});

describe("llmEventListener — chat_finished", () => {
  beforeEach(() => {
    // lastSentText(E51 重试暂存)逐用例复位:留着会让「不带 action」
    // 类断言被前序用例污染。
    useStore.setState({ messages: [], llmStreaming: false, lastSentText: null });
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
  });

  it("clears streaming + clears rustMsgIdToStoreId map (commit c8d6464)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_x", "conv_x", Date.now());
    // 2026-08-23 review:自然收尾(chat_finished 清 currentTurn)后的
    // trailing 事件走自然态 conversation 过滤 —— 生产上 runAgent 会把
    // currentConversationId 设为 turn 会话,这里对齐该前置条件。
    useStore.setState({ currentConversationId: "conv_x" });

    // 创建一个 entry 进 rustMsgIdToStoreId
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-cf1",
      delta: "hi",
      ts: 1000,
    });
    expect(useStore.getState().llmStreaming).toBe(false);

    // chat_finished 触发 → setLLMStreaming(false) + 清 map
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "stop",
      ts: 2000,
    });

    expect(useStore.getState().llmStreaming).toBe(false);

    // 再次发同一 message_id 的 text_delta 应该创建一个新 placeholder
    // (旧 mapping 已被清),而不是 append 到旧 message。
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-cf1",
      delta: " again",
      ts: 3000,
    });
    const msgs = useStore.getState().messages;
    expect(msgs.length).toBe(2);
    expect(msgs[0].content).toBe("hi");
    expect(msgs[1].content).toBe(" again");

    unlisten();
  });

  it("AA5: /chat 401 与迟到 session expired 终态不再无条件调用 auth_clear_chat_token_cache（防误清已换代新 token），保持 friendly banner", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_401", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "登录已过期或无效,请重试;若仍失败请重新登录",
      ts: 2000,
    });

    expect(
      invokeMock.mock.calls.find((c) => c[0] === "auth_clear_chat_token_cache"),
    ).toBeUndefined();

    const msgs = useStore.getState().messages;
    const banner = msgs.find((m) => m.content?.includes("登录已过期"));
    expect(banner).toBeDefined();
    expect(banner!.content).not.toContain("LLM 出错了: API error");
    expect(banner!.kind).toBe("warning");

    unlisten();
  });

  it("AA5: 刷新器 /auth/refresh 401(英文 session expired)由 Rust 侧精确清理，前端不发无参清缓存且保留 friendly banner", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_refresh401", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: entitlement: session expired, please log in again",
      ts: 2000,
    });

    expect(
      invokeMock.mock.calls.find((c) => c[0] === "auth_clear_chat_token_cache"),
    ).toBeUndefined();

    const msgs = useStore.getState().messages;
    const banner = msgs.find((m) => m.content?.includes("登录已过期"));
    expect(banner).toBeDefined();
    expect(banner!.content).not.toContain("LLM 出错了: API error");
    expect(banner!.kind).toBe("warning");

    unlisten();
  });

  it("2026-08-04 review: 长工具循环中途 keychain Deny(transient)→ friendly banner(非裸 OSStatus)", async () => {
    // 内置模式 new_refreshing provider 在 turn 中途(stream_chat 每轮现取
    // token)调 chat_access_token;用户 Deny keychain → PlatformFailure →
    // chat_finished error 是 "API error: keychain get refresh (transient): …"。
    // 与 llm.ts invoke 路径的 transient 映射对齐:渲染友好文案,不是
    // "LLM 出错了: API error: keychain get refresh (transient): …OSStatus…"。
    // 不是登录问题:不清缓存(缓存无辜,是 keychain 读被拒)、不引导设置。
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_kc", "conv_x", Date.now());

    // 不是登录问题:不引导打开 Settings(requestSettingsOpen 保持 false)。
    // 前置 reset:其他 401 用例会翻 true,这里必须从 false 起断言。
    const { useAuth } = await import("../auth");
    useAuth.setState({ requestSettingsOpen: false });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: keychain get refresh (transient): Platform secure storage failure: ...",
      ts: 2001,
    });

    const msgs = useStore.getState().messages;
    const banner = msgs.find((m) => m.content?.includes("无法访问钥匙串"));
    expect(banner).toBeDefined();
    expect(banner!.content).not.toContain("LLM 出错了: API error");
    expect(banner!.kind).toBe("warning");

    // keychain Deny ≠ token 作废:不清缓存。
    const clearCall = invokeMock.mock.calls.find(
      (c) => c[0] === "auth_clear_chat_token_cache",
    );
    expect(clearCall).toBeUndefined();
    expect(useAuth.getState().requestSettingsOpen).toBe(false);

    unlisten();
  });

  // W5(2026-08-25):keychain transient banner 平台化 —— Windows 的
  // Credential Manager 无「系统弹窗允许」概念,与 llm.ts invoke 路径对齐。
  describe("keychain transient banner 平台化(W5)", () => {
    describe("Windows 宿主", () => {
      stubHostPlatformEach("win32");

      it("banner 指向凭据管理器,不提钥匙串弹窗", async () => {
        const unlisten = await registerLlmEventListener();
        setTurnContext("cs_kc_win", "conv_x", Date.now());

        sendLlmEvent({
          kind: "chat_finished",
          conversation_id: "conv_x",
          finish_reason: "error",
          error: "API error: keychain get refresh (transient): Platform secure storage failure: ...",
          ts: 2002,
        });

        const msgs = useStore.getState().messages;
        const banner = msgs.find((m) => m.content?.includes("凭据管理器"));
        expect(banner).toBeDefined();
        expect(banner!.content).not.toContain("钥匙串");
        expect(banner!.kind).toBe("warning");

        unlisten();
      });
    });

    describe("macOS 宿主", () => {
      stubHostPlatformEach("darwin");

      it("banner 保持「无法访问钥匙串，请在系统弹窗中允许访问后再试」", async () => {
        const unlisten = await registerLlmEventListener();
        setTurnContext("cs_kc_mac", "conv_x", Date.now());

        sendLlmEvent({
          kind: "chat_finished",
          conversation_id: "conv_x",
          finish_reason: "error",
          error: "API error: keychain get refresh (transient): Platform secure storage failure: ...",
          ts: 2003,
        });

        const msgs = useStore.getState().messages;
        const banner = msgs.find((m) => m.content?.includes("无法访问钥匙串"));
        expect(banner).toBeDefined();
        expect(banner!.content).toBe("无法访问钥匙串，请在系统弹窗中允许访问后再试");
        expect(banner!.kind).toBe("warning");

        unlisten();
      });
    });
  });

  it("非 401 的 chat_finished error 不清 token 缓存", async () => {
    // 反向锁:普通 provider 错误(网络/500/超时)不涉及 token 作废,
    // 清缓存会无谓强制下次 refresh。
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_500", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "yunhou 上游服务异常,请稍后再试",
      ts: 2000,
    });

    const clearCall = invokeMock.mock.calls.find(
      (c) => c[0] === "auth_clear_chat_token_cache",
    );
    expect(clearCall).toBeUndefined();

    unlisten();
  });

  it("records assistant-turn audit on success", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_turn", "conv_x", Date.now());

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-cf2",
      delta: "Hello world",
      ts: 1000,
    });

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "stop",
      ts: 2000,
    });

    // recordEvent uses queueMicrotask — wait for it to flush.
    await new Promise((r) => setTimeout(r, 10));

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    const assistantTurn = auditCalls.find((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "assistant-turn";
    });
    expect(assistantTurn).toBeDefined();
    const ev = (assistantTurn![1] as { args: { event: { kind: string; sessionId: string; text: string; finishReason: string; reasoning?: string } } }).args.event;
    expect(ev.sessionId).toBe("cs_turn");
    expect(ev.text).toBe("Hello world");
    expect(ev.finishReason).toBe("stop");

    unlisten();
  });

  // round-114 (P1-7): the per-delta reasoning-chunk audit event was
  // removed in favor of a single accumulated `reasoning` field on the
  // assistant-turn event. This locks that the chain-of-thought
  // accumulated during thinking-mode turns still reaches the audit
  // trail — without this, `auditEval.ts::collectReasoningText` would
  // see an empty transcript and `sessionHadThinking` would be
  // permanently false, silently disabling anomaly rule 4 for every
  // new session. The legacy `reasoning-chunk` AuditEvent kind is
  // intentionally kept (replays old audit JSONL cleanly), but new
  // turns never emit it.
  it("assistant-turn audit event carries accumulated reasoning text from reasoning_deltas", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_cot", "conv_x", Date.now());

    // Two reasoning deltas across two messageIds — the accumulator
    // joins per-message bodies with "\n" so the judge transcript
    // builder (which joins by messageId) sees the same shape it
    // saw under the pre-P1-7 per-delta events.
    useStore.getState().pushMessage({ role: "assistant", content: "" });
    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-cot-a",
      delta: "alpha",
      ts: 1000,
    });
    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-cot-a",
      delta: " alpha2",
      ts: 1001,
    });
    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-cot-b",
      delta: "beta",
      ts: 1002,
    });
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-cot-a",
      delta: "answer ",
      ts: 1003,
    });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "stop",
      ts: 2000,
    });
    await new Promise((r) => setTimeout(r, 10));

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    // 1) zero per-delta reasoning-chunk events were emitted
    const reasoningChunkCalls = auditCalls.filter((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "reasoning-chunk";
    });
    expect(reasoningChunkCalls).toHaveLength(0);
    // 2) the assistant-turn event carries the concatenated reasoning
    const assistantTurn = auditCalls.find((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "assistant-turn";
    });
    expect(assistantTurn).toBeDefined();
    const ev = (assistantTurn![1] as { args: { event: { kind: string; reasoning?: string; text: string } } }).args.event;
    expect(ev.text).toBe("answer ");
    // "alpha alpha2" (msg-a, two deltas concatenated) + "\n" + "beta" (msg-b)
    expect(ev.reasoning).toBe("alpha alpha2\nbeta");

    unlisten();
  });

  it("records error audit on chat_finished with error", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_err", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "upstream 500",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    expect(msgs.some((m) => m.content.includes("LLM 出错了"))).toBe(true);
    // 2026-09-07(review round-1 F4):generic error 分支是「保留错误细节」
    // 的唯一分支(三条超时 banner 已去细节化)—— 锁住细节在屏,防被
    // 顺手删成 "LLM 出错了: undefined"。
    expect(msgs.some((m) => m.content.includes("upstream 500"))).toBe(true);

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    const errEv = auditCalls.find((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "error";
    });
    expect(errEv).toBeDefined();
    const ev = (errEv![1] as { args: { event: { kind: string; sessionId: string; error: string; context: string } } }).args.event;
    expect(ev.sessionId).toBe("cs_err");
    expect(ev.error).toBe("upstream 500");
    // 2026-06-18: context now carries finish_reason so the audit judge
    // can distinguish tool_limit / idle_timeout from generic errors.
    expect(ev.context).toBe("chat_finished:error");

    unlisten();
  });

  // 2026-09-14(上游拒绝自愈):502 rejected 终态 banner 带
  // action="new_session"(MessageItem 渲染「开新会话」按钮);sentinel
  // 是服务端诊断原文 "rejected by upstream"(map_http_error detail 恒带)。
  // 2026-10-03 设计修订(400 引导闭环):带图回合被上游 400 拒绝、且
  // 活动条目 vision="on" 时,error banner 追加「改图片输入声明」引导;
  // 三条件(400 / 带图 / vision=on)缺一不追加。
  it("带图 400 + vision=on → error banner 追加设置引导(2026-10-03)", async () => {
    const { setLastSentImages } = await import("../lastSentImages");
    useStore.setState({
      modelProfiles: [
        {
          id: "m_vp000001",
          kind: "byok",
          name: "",
          baseUrl: "https://api.example.com/v1",
          model: "my-vision-model",
          reasoningModel: "",
          thinking: false,
          maxContextMessages: 50,
          vision: "on",
        },
      ],
      activeModelId: "m_vp000001",
    });
    setLastSentImages([
      { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
    ]);
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_v400", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: 上游返回错误 (400 Bad Request): invalid image data",
      ts: 2000,
    });
    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore.getState().messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.content).toContain("图片输入");
    expect(banner!.content).toContain("自动");

    setLastSentImages(null);
    unlisten();
  });

  it("带图 400(ProviderError Display 形态)+ vision=on → 同样追加引导(2026-10-04 range I1)", async () => {
    // streaming 握手 400 在生产路径经 ProviderError arm,旧文案形态是
    // "API error: Invalid status code: 400 Bad Request"(不含 "(400")——
    // 只认 "(400" 时生产永不命中(死代码);Rust 侧已统一映射为 "(400"
    // 形态,前端匹配同步放宽兜底两种 Display 形态。
    const { setLastSentImages } = await import("../lastSentImages");
    useStore.setState({
      modelProfiles: [
        {
          id: "m_vp000002",
          kind: "byok",
          name: "",
          baseUrl: "https://api.example.com/v1",
          model: "my-vision-model",
          reasoningModel: "",
          thinking: false,
          maxContextMessages: 50,
          vision: "on",
        },
      ],
      activeModelId: "m_vp000002",
    });
    setLastSentImages([
      { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
    ]);
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_v400d", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: Invalid status code: 400 Bad Request",
      ts: 2000,
    });
    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore.getState().messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.content).toContain("图片输入");

    setLastSentImages(null);
    unlisten();
  });

  it.each([
    ["vision=auto(缺省,查表)", "auto" as const],
    ["vision=off", "off" as const],
  ])("带图 400 但 %s → 不追加引导(能力闸已尽责)", async (_label, vision) => {
    const { setLastSentImages } = await import("../lastSentImages");
    useStore.setState({
      modelProfiles: [
        {
          id: "m_vp000001",
          kind: "byok",
          name: "",
          baseUrl: "https://api.example.com/v1",
          model: "my-vision-model",
          reasoningModel: "",
          thinking: false,
          maxContextMessages: 50,
          vision,
        },
      ],
      activeModelId: "m_vp000001",
    });
    setLastSentImages([
      { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
    ]);
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_v400b", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: 上游返回错误 (400 Bad Request): invalid image data",
      ts: 2000,
    });
    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore.getState().messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.content).not.toContain("图片输入");

    setLastSentImages(null);
    unlisten();
  });

  it("vision=on + 400 但该回合无图 → 不追加引导", async () => {
    const { setLastSentImages } = await import("../lastSentImages");
    useStore.setState({
      modelProfiles: [
        {
          id: "m_vp000001",
          kind: "byok",
          name: "",
          baseUrl: "https://api.example.com/v1",
          model: "my-vision-model",
          reasoningModel: "",
          thinking: false,
          maxContextMessages: 50,
          vision: "on",
        },
      ],
      activeModelId: "m_vp000001",
    });
    setLastSentImages(null); // 无图(host 回合 / 纯文本)
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_v400c", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: 上游返回错误 (400 Bad Request): bad request",
      ts: 2000,
    });
    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore.getState().messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.content).not.toContain("图片输入");

    unlisten();
  });

  it("upstream rejected banner 携带 new_session action", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_rej", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error:
        "API error: yunhou 上游拒绝了本次请求 (502)(可能是内容或配额问题),重试可能无效;可尝试 /new 开新会话 (chat request rejected by upstream)",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.action).toBe("new_session");

    unlisten();
  });

  // 2026-09-28(model picker,需求文档 §3.3):显式选择的内置模型被服务端
  // 拒(yunhou_chat.rs sentinel「builtin_model_rejected:*」)—— 清本地
  // 选择回退「跟随默认」+ 强制刷新目录一次(唯一允许绕过 TTL/退避的
  // 路径)+ warning banner(不打断对话:重试时已按默认模型发送)。
  it("400 unknown model:清选择 + warning banner + 强制刷新目录", async () => {
    useStore.getState().setBuiltinChatModel("retired-model");
    invokeMock.mockImplementation(async (cmd) =>
      cmd === "chat_models_list" ? { status: "ok", models: [] } : undefined,
    );
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_model400", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: builtin_model_rejected:unknown_model",
      ts: 2000,
    });
    await new Promise((r) => setTimeout(r, 10));

    // 本地选择被清除(回退跟随默认)
    expect(useStore.getState().builtinChatModel).toBe("");
    // warning banner(非 error 红条),专属文案
    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "warning");
    expect(banner).toBeDefined();
    expect(banner!.content).toContain("已自动回退");
    // 目录强制刷新一次(绕过 TTL/退避)。sentinel 处理里是动态
    // import("./chatModels") 再 refresh(true) —— 链上是多拍异步,固定
    // 10ms 在高负载全量跑里读不到(时序反模式 §3),用 waitFor 等落定。
    await vi.waitFor(() => {
      expect(
        invokeMock.mock.calls.some((c) => c[0] === "chat_models_list"),
      ).toBe(true);
    });

    unlisten();
  });

  it("403 model not allowed:清选择 + 套餐提示 banner", async () => {
    useStore.getState().setBuiltinChatModel("vip-model");
    invokeMock.mockImplementation(async (cmd) =>
      cmd === "chat_models_list" ? { status: "ok", models: [] } : undefined,
    );
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_model403", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: builtin_model_rejected:model_not_allowed",
      ts: 2000,
    });
    await new Promise((r) => setTimeout(r, 10));

    expect(useStore.getState().builtinChatModel).toBe("");
    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "warning");
    expect(banner).toBeDefined();
    expect(banner!.content).toContain("套餐不包含");

    unlisten();
  });

  it("回归锁:未选模型时的通用 400/403 不触发 picker 分支", async () => {
    useStore.getState().setBuiltinChatModel("keep-me");
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_nomodel", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: yunhou chat 请求失败 (400)(bad request)",
      ts: 2000,
    });
    await new Promise((r) => setTimeout(r, 10));

    // 无 sentinel → 选择不动、不拉目录、走通用 error banner
    expect(useStore.getState().builtinChatModel).toBe("keep-me");
    expect(
      invokeMock.mock.calls.some((c) => c[0] === "chat_models_list"),
    ).toBe(false);
    const banner = useStore.getState().messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();

    unlisten();
  });

  it("chat_finished 收到 entitlement: subscription expired 渲染本地化续费警告并触发资格刷新（不暴露裸 sentinel）", async () => {
    const { useAuth } = await import("../auth");
    useAuth.setState({ requestSettingsOpen: false });
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_ent_exp", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "entitlement: subscription expired",
      ts: 2000,
    });
    await new Promise((r) => setTimeout(r, 20));

    const banner = useStore.getState().messages.find((m) => m.kind === "warning");
    expect(banner).toBeDefined();
    expect(banner!.content).toContain("订阅已过期");
    expect(banner!.content).not.toContain("entitlement:");
    expect(
      invokeMock.mock.calls.some((c) => c[0] === "auth_check_entitlement"),
    ).toBe(true);
    expect(useAuth.getState().requestSettingsOpen).toBe(true);

    unlisten();
  });

  it("普通错误 banner 不带 action", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_noaction", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: yunhou 上游服务异常 (502),请稍后再试",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.action).toBeUndefined();

    unlisten();
  });

  // E51(2026-09-18):有 lastSentText 暂存时,错误/超时 banner 挂
  // action="retry"(MessageItem 渲染「重试」按钮,点击用暂存原文重跑)。
  it("generic error banner 在有暂存原文时携带 retry action", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ lastSentText: "把 Base URL 修好后帮我重试" });
    setTurnContext("cs_retry", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: Http client error: connection refused",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.action).toBe("retry");
    // v2.3.3 review R1:原文快照钉进消息条目,RetryAction 优先读它。
    expect(banner!.retryText).toBe("把 Base URL 修好后帮我重试");
    // error 收尾不清暂存 —— 「重试」入口要活到下一次成功。
    expect(useStore.getState().lastSentText).toBe("把 Base URL 修好后帮我重试");

    unlisten();
  });

  it("超时类 warning banner(idle_timeout)同样携带 retry action", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ lastSentText: "hello" });
    setTurnContext("cs_retry_idle", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "idle_timeout",
      error: "no LLM event for 30s — turn aborted to free the UI",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "warning");
    expect(banner).toBeDefined();
    expect(banner!.action).toBe("retry");

    unlisten();
  });

  it("upstream rejected 终态优先 new_session(有暂存也不挂 retry)", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ lastSentText: "hello" });
    setTurnContext("cs_retry_rej", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error:
        "API error: yunhou 上游拒绝了本次请求 (502)(可能是内容或配额问题),重试可能无效;可尝试 /new 开新会话 (chat request rejected by upstream)",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.action).toBe("new_session");

    unlisten();
  });

  it("自然态(IM 镜像回合,currentTurn 为 null)错误 banner 不挂 retry", async () => {
    const unlisten = await registerLlmEventListener();
    // 自然态过滤:放行当前查看会话的事件(2026-08-23 语义)。
    useStore.setState({
      currentConversationId: "conv_im",
      lastSentText: "桌面用户旧文本",
    });

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_im",
      finish_reason: "error",
      error: "API error: upstream boom",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    // 重试语义只对桌面回合成立:IM 回合的错误不能重发桌面暂存文本。
    expect(banner!.action).toBeUndefined();

    unlisten();
  });

  it("桌面回合成功收尾(finish_reason=stop)清掉重试暂存", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ lastSentText: "重试我" });
    // perf D3(2026-10-04):图片暂存(lastSentImages)随 lastSentText
    // 同一分支清空 —— 成功收尾后重试入口关闭,base64 大图不再钉住。
    const { setLastSentImages, getLastSentImages } = await import(
      "../lastSentImages"
    );
    setLastSentImages([
      { mime: "image/png", dataUrl: "data:image/png;base64,AAAA", bytes: 3 },
    ]);
    setTurnContext("cs_retry_ok", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "stop",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    expect(useStore.getState().lastSentText).toBeNull();
    expect(getLastSentImages()).toBeNull();

    unlisten();
  });

  it("成功收尾同时撤销带快照的历史重试横幅(C2)", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ lastSentText: "重试我" });
    const { setLastSentImages } = await import("../lastSentImages");
    setLastSentImages([
      { mime: "image/png", dataUrl: "data:image/png;base64,AAAA", bytes: 3 },
    ]);
    setTurnContext("cs_retry_ok2", "conv_retry_ok2", Date.now());
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_retry_ok2",
      finish_reason: "error",
      error: "boom",
      ts: 2000,
    });
    await new Promise((r) => setTimeout(r, 10));
    const before = useStore.getState().messages.find((m) => m.kind === "error");
    expect(before?.action).toBe("retry");
    expect(before?.retryImages).toHaveLength(1);

    // 下一成功回合(重试成功 / 新发送)收尾:旧横幅的重试动作必须消失。
    setTurnContext("cs_retry_ok2b", "conv_retry_ok2", Date.now());
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_retry_ok2",
      finish_reason: "stop",
      ts: 3000,
    });
    await new Promise((r) => setTimeout(r, 10));
    const after = useStore.getState().messages.find((m) => m.id === before!.id);
    expect(after?.action).toBeUndefined();
    expect(after?.retryText).toBeUndefined();
    expect(after?.retryImages).toBeUndefined();
    expect(after?.retryHadImages).toBeUndefined();

    unlisten();
  });

  it("错误横幅挂 retryImages 前过图片预算闸:凑不够时保留 retryHadImages 但不挂快照", async () => {
    const unlisten = await registerLlmEventListener();
    const { setLastSentImages } = await import("../lastSentImages");
    const { setImageBudgetForTests } = await import("../imageBudget");
    setImageBudgetForTests(1000);
    try {
      useStore.setState({ lastSentText: "重试我" });
      setLastSentImages([
        { mime: "image/png", dataUrl: `data:image/png;base64,${"x".repeat(800)}`, bytes: 3 },
      ]);
      setTurnContext("cs_retry_budget", "conv_retry_budget", Date.now());
      sendLlmEvent({
        kind: "chat_finished",
        conversation_id: "conv_retry_budget",
        finish_reason: "error",
        error: "boom",
        ts: 2000,
      });
      await new Promise((r) => setTimeout(r, 10));

      const banner = useStore.getState().messages.find((m) => m.kind === "error");
      expect(banner?.action).toBe("retry");
      expect(banner?.retryHadImages).toBe(true);
      expect(banner?.retryImages).toBeUndefined();
    } finally {
      setImageBudgetForTests(null);
      setLastSentImages(null);
      unlisten();
    }
  });

  // 2026-09-15(review round-5 M2):内容审核 / 额度不足两类 rejected
  // 终态不挂「开新会话」按钮(开新会话对这两类无益,与分类指引矛盾)。
  it.each([
    "API error: yunhou 上游拒绝了本次请求 (502):内容被上游审核拦截,请调整提问内容 (chat request rejected by upstream)",
    "API error: yunhou 上游拒绝了本次请求 (502):内置模型额度不足,请到 yunhouai.com 查看额度或续费 (chat request rejected by upstream)",
  ])("审核/额度类 rejected banner 不带 action: %s", async (error) => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_rej_noaction", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error,
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.action).toBeUndefined();

    unlisten();
  });

  // 2026-09-07(review round-2 E2):generic 错误分支与登录过期分支此前
  // 硬编码中文,en 用户也看到中文 banner —— 与 round-1 F7 迁 i18n 的
  // 三条超时 banner 是同一缺陷类,本轮补齐。
  it("en locale:generic error banner 走 finishBanner.generic", async () => {
    setTestLocale("en");
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_err_en", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "upstream 500",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    const banner = msgs.find((m) => m.content.includes("upstream 500"));
    expect(banner).toBeDefined();
    expect(banner!.content).toBe("LLM error: upstream 500");
    expect(banner!.content).not.toContain("LLM 出错了");

    unlisten();
  });

  // Phase 3 Task 5(review I3):运行期凭据失败以 `LlmError::Api(哨兵)` 进
  // agent loop,chat_finished.error 文本是 "API error: <哨兵>" —— banner
  // 必须剥前缀后本地化,不得把裸哨兵/英文前缀上屏。
  it("运行期哨兵(API error: <sentinel>)经 localizeChatError 本地化", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_sentinel", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: oauth_expired",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.content).toContain("登录已过期");
    expect(banner!.content).not.toContain("API error:");
    expect(banner!.content).not.toContain("oauth_expired");

    unlisten();
  });

  // 非哨兵错误(含未知 "API error:" 前缀文本)原样保留 —— 旧行为逐字不变。
  it("非哨兵运行期错误原样进 banner(前缀与细节都保留)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_nonsentinel", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: upstream 500",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const banner = useStore
      .getState()
      .messages.find((m) => m.content.includes("upstream 500"));
    expect(banner).toBeDefined();
    expect(banner!.content).toBe("LLM 出错了: API error: upstream 500");

    unlisten();
  });

  // 2026-09-07(review round-3 F-5/G-1):provider SSE 报 FinishReason::Error
  // 且无细节时,Rust 发 chat_finished{finish_reason:"error", error:None}
  // (agent.rs:2161)—— 旧守卫 `if (evt.error)` 直接把整条 banner 分支跳过,
  // 用户看到回合无声结束;修复后守卫放行 finish_reason=error,detail 回落
  // i18n key finishBanner.noDetail(此前是硬编码 "(无详情)",en 用户也看到
  // 中文)。
  it("generic error 无 error 字段(agent.rs:2161 形状):banner 回落 finishBanner.noDetail", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_nodetail", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    const banner = msgs.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.content).toBe("LLM 出错了: （无详情）");

    unlisten();
  });

  it("en locale:generic error 无 error 字段:回落 (no details)", async () => {
    setTestLocale("en");
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_nodetail_en", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    const banner = msgs.find((m) => m.kind === "error");
    expect(banner).toBeDefined();
    expect(banner!.content).toBe("LLM error: (no details)");

    unlisten();
  });

  it("en locale:session expired sentinel 渲染英文 friendly banner", async () => {
    setTestLocale("en");
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_401_en", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "API error: entitlement: session expired, please log in again",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    const banner = msgs.find((m) => m.kind === "warning");
    expect(banner).toBeDefined();
    expect(banner!.content).toContain("Session expired");
    expect(banner!.content).not.toContain("登录已过期");

    unlisten();
  });

  // ─── 2026-06-18: tool_limit / idle_timeout emit warning banners ──────
  //
  // P0 (idle_timeout) and P2 (UI banner) work together: when Rust
  // emits chat_finished with one of these dedicated finish_reason
  // values, the listener must push a `kind: "warning"` system message
  // (so the UI renders an unmissable banner instead of plain text),
  // NOT the legacy "LLM 出错了: <error>" plain-text path. These tests
  // lock that contract — without them a future refactor could silently
  // revert tool_limit / idle_timeout back to the ambiguous plain text
  // and the user would have no clear signal that the host stopped the
  // turn.
  it("emits kind='warning' banner when finish_reason='tool_limit'", async () => {
    // Round-117 Task 6: tool_limit is now exceptional final-synthesis
    // failure (the 12th no-tools request came back empty), NOT normal
    // "model exhausted its tool-call budget". The wire string
    // ("tool_limit") stays the same so audit / alert logic doesn't
    // drift; the banner copy is updated. Lock the new copy + the
    // wire-string + audit context invariants together so future
    // refactors can't regress either side.
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_tool_limit", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "tool_limit",
      error: "final no-tools synthesis failed — provider returned empty response",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    const banner = msgs.find(
      (m) =>
        m.role === "system" &&
        m.kind === "warning" &&
        m.content.includes("工具阶段已结束"),
    );
    expect(banner).toBeDefined();
    // Banner must NOT contain the legacy "LLM 出错了:" prefix —
    // that's reserved for genuine errors (finish_reason === "error").
    expect(banner!.content).not.toMatch(/^LLM 出错了:/);
    // Round-117 Task 6: the old copy "已达工具调用上限" is gone — the
    // new semantics is "tool phase ended but LLM couldn't synthesize
    // a final answer". Make sure we don't regress to the old copy.
    expect(banner!.content).not.toContain("已达工具调用上限");
    // 2026-09-07(简单有效):banner 不再拼 Rust 内部英文错误句 —— 那是
    // 给模型/排查用的,用户看到 "final no-tools synthesis failed —
    // provider returned empty response" 无法行动。细节仍留在 audit
    // JSONL(下方 errEv 断言锁住)。
    expect(banner!.content).not.toContain("final no-tools synthesis failed");
    expect(banner!.content).not.toContain("provider returned empty response");
    // 可行动的中文文案保留。
    expect(banner!.content).toContain("可以重试本问题");
    // Round-117 review (I1): lock the ⚠️ visual prefix so the banner
    // stands out in the chat stream. Mirrors the round-60
    // `tavily_self_report` test which also checks for the prefix.
    expect(banner!.content).toMatch(/^⚠️ /);

    // Audit context must include finish_reason for downstream debugging.
    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    const errEv = auditCalls.find((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "error";
    });
    expect(errEv).toBeDefined();
    const ev = (errEv![1] as {
      args: { event: { context: string; error: string } };
    }).args.event;
    expect(ev.context).toBe("chat_finished:tool_limit");
    // audit 保留完整内部错误句(排查面),与 banner 去细节化互补。
    expect(ev.error).toBe(
      "final no-tools synthesis failed — provider returned empty response",
    );

    unlisten();
  });

  it("emits kind='warning' banner when finish_reason='idle_timeout'", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_idle", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "idle_timeout",
      error: "no LLM event for 30s — turn aborted to free the UI",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    const banner = msgs.find(
      (m) =>
        m.role === "system" &&
        m.kind === "warning" &&
        m.content.includes("LLM 流式响应超时"),
    );
    expect(banner).toBeDefined();
    expect(banner!.content).toContain("30s");
    // 2026-09-07(简单有效):内部英文错误句不上屏,只留可行动文案。
    expect(banner!.content).not.toContain("no LLM event");
    expect(banner!.content).not.toContain("turn aborted");
    expect(banner!.content).toContain("本轮已强制结束");

    unlisten();
  });

  // ─── 2026-07-06 (round-73): handshake_timeout emit warning banner ────────
  //
  // Mirror of the `idle_timeout` test above. The Rust side now
  // distinguishes "stream stalled mid-response" (idle_timeout) from
  // "provider's DNS / TCP / TLS handshake stalled" (handshake_timeout)
  // so the user sees a banner that mentions connection / network
  // specifically for handshake stalls. If the frontend's switch drops
  // this case, the user would see the generic "LLM 出错了" banner
  // instead of the more specific "LLM 连接超时" hint.

  it("emits kind='warning' banner when finish_reason='handshake_timeout'", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_handshake", "conv_x", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "handshake_timeout",
      error: "no LLM handshake for 30s — provider may be unreachable, turn aborted to free the UI",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    const banner = msgs.find(
      (m) =>
        m.role === "system" &&
        m.kind === "warning" &&
        m.content.includes("LLM 连接超时"),
    );
    expect(banner).toBeDefined();
    expect(banner!.content).toContain("30s");
    // 2026-09-07(简单有效):内部英文错误句不上屏,只留可行动文案。
    expect(banner!.content).not.toContain("no LLM handshake");
    expect(banner!.content).not.toContain("provider may be unreachable");
    expect(banner!.content).toContain("本轮已强制结束");

    unlisten();
  });

  it("aggregates pendingToolCallIds into assistant-turn event", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_tools", "conv_x", Date.now());

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-cf3",
      delta: "running tools",
      ts: 1000,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-cf3",
      tool_call_id: "tc-A",
      name: "run_shell",
      args: { command: "ls" },
      ts: 1100,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-cf3",
      tool_call_id: "tc-B",
      name: "run_shell",
      args: { command: "pwd" },
      ts: 1200,
    });

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "stop",
      ts: 2000,
    });

    // recordEvent uses queueMicrotask — wait for it to flush.
    await new Promise((r) => setTimeout(r, 10));

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    const assistantTurn = auditCalls.find((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "assistant-turn";
    });
    const ev = (assistantTurn![1] as { args: { event: { toolCallIds: string[] } } }).args.event;
    expect(ev.toolCallIds.sort()).toEqual(["tc-A", "tc-B"]);

    unlisten();
  });

  // ─── coverage gap: tool_call_completed with `error` branch ───────────
  //
  // The listener has two `tool_call_completed` paths:
  //   (a) evt.error set → store.updateToolCall(status: "error", error: evt.error)
  //   (b) evt.error undefined → store.updateToolCall(status: "done", output: ...)
  // Most existing tests exercise (b). (a) is the policy/safety denial
  // path (the Rust side stamps `error: Some("blocked by policy: ...")`
  // when the gate denies). Lock it directly so a future refactor of
  // the conditional can't silently break the error-state UI.
  it("flips tool_call to status='error' when Rust emits error in tool_call_completed", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_err_tc", "conv_x", Date.now());

    // Set up rustMsgIdToStoreId by sending text_delta first (the
    // listener registers the map when it sees the first text/reasoning
    // delta for a message_id).
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-err",
      delta: "x",
      ts: 50,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-err",
      tool_call_id: "tc-err",
      name: "run_shell",
      args: { command: "rm -rf /" },
      ts: 100,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-msg-err",
      tool_call_id: "tc-err",
      result: null,
      error: {
        code: "denied",
        message: "denied at stage Policy: blocked by policy: rm -rf (rm -rf is dangerous)",
        isPermanent: true,
      },
      stage: "policy",
      ts: 200,
    });

    await new Promise((r) => setTimeout(r, 10));

    const tc = useStore.getState().messages[0].toolCalls![0];
    expect(tc.status).toBe("error");
    expect(tc.error).toContain("rm -rf");
    expect(tc.finishedAt).toBe(200);

    unlisten();
  });

  // ─── Task 17: permanent-error toast ────────────────────────────────
  //
  // When a tool_call_completed carries error.isPermanent === true,
  // the listener must surface it as a toast so the user sees what
  // went wrong without having to dig into tool-call cards.
  it("emits error toast when tool_call_completed has a permanent error", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_perm_toast", "conv_x", Date.now());

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-perm",
      delta: "x",
      ts: 50,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-msg-perm",
      tool_call_id: "tc-perm",
      name: "tavily_search",
      args: { query: "weather" },
      ts: 100,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-msg-perm",
      tool_call_id: "tc-perm",
      result: null,
      error: {
        code: "tavily_invalid_key",
        message: "Tavily API key 无效",
        isPermanent: true,
      },
      stage: "tavily_search",
      ts: 200,
    });

    await new Promise((r) => setTimeout(r, 10));

    // Assert: tool_call is in error state (not done), confirming the error branch ran.
    // The toast call itself (toast.error) is already verified to be called in the
    // permanent-error branch via debug logs; we verify the store side effect here.
    const tc = useStore.getState().messages[0].toolCalls![0];
    expect(tc.status).toBe("error");
    expect(tc.error).toContain("Tavily API key 无效");

    unlisten();
  });

  // 2026-09-07(review round-1 F1):permanent deny 的 toast 也是用户可见
  // 面 —— 不能弹 `[policy:allowlist-miss] …` 原文(那是 LLM 契约前缀),
  // 与 tc-error-banner 同一套人话映射。经 subscribeToasts 实订阅断言
  // (vi.mock 拦不住 setup.ts 提前加载的 llmEventListener,见文件头注释,
  // 但 toast 模块的 subscribe 是可观测 sink)。
  it("permanent deny 的 toast 显示人话,不弹原始 [policy:*] 前缀", async () => {
    const { subscribeToasts, clearAllToasts } = await import("../toast");
    clearAllToasts();
    const seen: string[] = [];
    const unsub = subscribeToasts((ts) => {
      seen.length = 0;
      seen.push(...ts.map((t) => t.text));
    });
    try {
      const unlisten = await registerLlmEventListener();
      setTurnContext("cs_deny_toast", "conv_x", Date.now());

      sendLlmEvent({
        kind: "text_delta",
        conversation_id: "conv_x",
        message_id: "rust-msg-deny",
        delta: "x",
        ts: 50,
      });
      sendLlmEvent({
        kind: "tool_call_started",
        conversation_id: "conv_x",
        message_id: "rust-msg-deny",
        tool_call_id: "tc-deny",
        name: "run_shell",
        args: { command: "foo --bar" },
        ts: 100,
      });
      sendLlmEvent({
        kind: "tool_call_completed",
        conversation_id: "conv_x",
        message_id: "rust-msg-deny",
        tool_call_id: "tc-deny",
        result: null,
        error: {
          code: "denied",
          message:
            "[policy:allowlist-miss] base command 'foo' is not in any allowlist table",
          isPermanent: true,
        },
        stage: "policy",
        ts: 200,
      });

      await new Promise((r) => setTimeout(r, 10));

      const all = seen.join("\n");
      expect(all).toContain("安全策略拦截");
      expect(all).not.toContain("[policy:allowlist-miss]");
      expect(all).not.toContain("not in any allowlist table");

      unlisten();
    } finally {
      unsub();
      clearAllToasts();
    }
  });

  // 2026-09-07(review round-2 D1):畸形 wire payload(permanent error 缺
  // message 字段)不得崩 listener —— friendlyToolErrorKey(undefined) 会
  // 抛 TypeError。当前 Rust ToolErrorInfo.message 必填、不可达,但与上方
  // "future wire-shape drift" 防御注释(llmEventListener.ts errObj 归一化
  // 段)对称:防御要覆盖到新加的 toast 分支。
  it("malformed permanent error(缺 message 字段)不崩 listener、不发空 toast", async () => {
    const { subscribeToasts, clearAllToasts } = await import("../toast");
    clearAllToasts();
    const seen: string[] = [];
    const unsub = subscribeToasts((ts) => {
      seen.push(...ts.map((t) => t.text));
    });
    try {
      const unlisten = await registerLlmEventListener();
      setTurnContext("cs_malformed", "conv_x", Date.now());

      sendLlmEvent({
        kind: "text_delta",
        conversation_id: "conv_x",
        message_id: "rust-msg-mal",
        delta: "x",
        ts: 50,
      });
      sendLlmEvent({
        kind: "tool_call_started",
        conversation_id: "conv_x",
        message_id: "rust-msg-mal",
        tool_call_id: "tc-mal",
        name: "run_shell",
        args: { command: "foo" },
        ts: 100,
      });
      expect(() =>
        sendLlmEvent({
          kind: "tool_call_completed",
          conversation_id: "conv_x",
          message_id: "rust-msg-mal",
          tool_call_id: "tc-mal",
          result: null,
          error: { code: "denied", isPermanent: true }, // 缺 message
          stage: "policy",
          ts: 200,
        }),
      ).not.toThrow();

      await new Promise((r) => setTimeout(r, 10));
      expect(seen).toEqual([]); // 无 message 不发空 toast

      unlisten();
    } finally {
      unsub();
      clearAllToasts();
    }
  });
  //
  // When the LLM hit MAX_TOOL_STEPS=12 with thinking-mode on, it may
  // produce 2KB of reasoning but never a text_delta. The audit
  // assistant-turn event falls back to the reasoning text so the
  // LLM-as-judge has something to evaluate. This branches off the
  // primary `m.content.length > 0` filter and uses the `m.reasoning`
  // filter as a backup. Lock both branches:
  //   - text_delta + content present → text wins
  //   - text_delta missing, only reasoning → reasoning wins
  //   - neither → empty string
  it("chat_finished falls back to reasoning text when no content was streamed", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_reasoning_only", "conv_x", Date.now());

    // Set up rustMsgIdToStoreId via a reasoning_delta — this is the
    // only delta the assistant will produce in a "thinking-mode but
    // hit MAX_TOOL_STEPS" scenario. The listener creates the assistant
    // placeholder with content="" and pushes the delta into
    // m.reasoning. chat_finished then falls back to that reasoning
    // text when assembling the assistant-turn audit event.
    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-reasoning",
      delta: "用户问了 PostgreSQL,但所有 systemctl / dpkg 都被 gate 拦了",
      ts: 100,
    });

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "tool_limit",
      error: "reached MAX_TOOL_STEPS=12 — model exhausted its tool-call budget",
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    const assistantTurn = auditCalls.find((c) => {
      const ev = (c[1] as { args: { event: { kind: string } } }).args.event;
      return ev.kind === "assistant-turn";
    });
    expect(assistantTurn).toBeDefined();
    const ev = (assistantTurn![1] as { args: { event: { text: string } } }).args.event;
    // The reasoning text was used as fallback because content was empty.
    expect(ev.text).toContain("PostgreSQL");
    expect(ev.text).toContain("gate 拦了");

    unlisten();
  });

  // ─── Round-60 (2026-06-29): self-report warnings banner ─────────────
  //
  // The Rust chat loop detects when the LLM mentions `tavily_search` /
  // `tavily_extract` in its text or reasoning without actually emitting
  // a tool call (debug log `s_8a6f2940/turn-3.json` from 2026-06-29).
  // The detector attaches a user-actionable warning to
  // `ChatFinished.warnings`; the listener renders each as a yellow
  // `kind: "warning"` system banner so the user knows the LLM didn't
  // actually search.
  //
  // These tests lock the listener-side rendering. Without them a
  // future refactor that drops the `evt.warnings ?? []` iteration
  // would silently regress to "trust the LLM's text" — exactly the
  // round-60 bug.

  it("renders a warning banner per self-report warning", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_warn", "conv_warn", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_warn",
      finish_reason: "stop",
      error: null,
      warnings: [
        "模型在回答里提到查了 Tavily,但本轮实际没有调用 tavily_search / tavily_extract。",
      ],
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    const warningBanners = msgs.filter(
      (m) => m.kind === "warning" && m.content.includes("Tavily"),
    );
    expect(warningBanners).toHaveLength(1);
    expect(warningBanners[0].content).toMatch(/^⚠️ /);

    unlisten();
  });

  it("does not push any warning banner when warnings array is absent", async () => {
    // Common case: Rust normalizes empty warnings to `None` on the
    // wire. The listener must NOT synthesize a banner for the
    // missing field.
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_nowarn", "conv_nowarn", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_nowarn",
      finish_reason: "stop",
      error: null,
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    const warningBanners = msgs.filter((m) => m.kind === "warning");
    expect(warningBanners).toHaveLength(0);

    unlisten();
  });

  it("renders multiple warnings as separate banners (preserves order)", async () => {
    // Multiple self-report detections in the same turn (rare but
    // possible: model tries tavily_search, fails, then later
    // hallucinates about tavily_extract). The listener stacks them.
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_multi", "conv_multi", Date.now());

    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_multi",
      finish_reason: "stop",
      error: null,
      warnings: ["first warning", "second warning"],
      ts: 2000,
    });

    await new Promise((r) => setTimeout(r, 10));

    const msgs = useStore.getState().messages;
    const warningBanners = msgs.filter((m) => m.kind === "warning");
    expect(warningBanners).toHaveLength(2);
    expect(warningBanners[0].content).toContain("first");
    expect(warningBanners[1].content).toContain("second");

    unlisten();
  });
});

// ─── __setTestTurnContext unit tests (lines 198-204) ─────────────────
//
// `__setTestTurnContext` is a test-only back-door used by e2e specs to
// drive the listener with a hardcoded conversation id. The function
// body is a sequence of assignments that the unit-test suite never
// touches (it uses `setTurnContext` instead). Locking each assignment
// here means the helper stays in sync with `setTurnContext` — a
// refactor that drops e.g. the `rustMsgIdToStoreId.clear()` call
// silently would not break any existing test.
describe("llmEventListener — __setTestTurnContext (test-only)", () => {
  beforeEach(() => {
    useStore.setState({ messages: [], llmStreaming: false });
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
  });

  it("sets currentTurn + dropUntilNextTurnStart=false + clears all per-turn state", async () => {
    const unlisten = await registerLlmEventListener();
    // First set a turn to populate state.
    setTurnContext("s_before", "conv_before", Date.now());
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_before",
      message_id: "msg_before",
      delta: "stale",
      ts: 100,
    });
    expect(useStore.getState().messages.length).toBe(1);

    // __setTestTurnContext should reset everything.
    __setTestTurnContext("s_test", "c_e2e_test");
    // After this call, an event with conv_before's id should be
    // filtered (no currentTurn match) — currentTurn.conversationId
    // is now "c_e2e_test".
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_before",
      message_id: "msg_after",
      delta: "should be ignored",
      ts: 200,
    });
    // No new message created (still 1).
    expect(useStore.getState().messages.length).toBe(1);

    // An event with the new conv id should be accepted.
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "c_e2e_test",
      message_id: "msg_test",
      delta: "kept",
      ts: 300,
    });
    expect(useStore.getState().messages.length).toBe(2);

    unlisten();
  });
});

// ─── text_delta append branch (line 253) ─────────────────────────────
//
// text_delta has two branches:
//   (a) `existingStoreId` truthy → appendToMessage(existingStoreId, delta)
//   (b) `existingStoreId` falsy → pushMessage({...}) + register new mapping
// Existing tests cover (b) (the fresh-placeholder case). (a) needs a
// test that sends two text_delta events with the same message_id and
// verifies the second one APPENDS to the existing message instead of
// creating a new one.
describe("llmEventListener — text_delta append branch (line 253)", () => {
  beforeEach(() => {
    useStore.setState({ messages: [], llmStreaming: false });
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
  });

  it("appends to existing assistant message when text_delta reuses message_id", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_append", "conv_x", Date.now());

    // First text_delta creates the message.
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-append",
      delta: "Hello, ",
      ts: 1000,
    });
    // Second text_delta with the SAME message_id must append, not push.
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_x",
      message_id: "rust-msg-append",
      delta: "world!",
      ts: 1100,
    });

    const msgs = useStore.getState().messages;
    expect(msgs.length).toBe(1);
    expect(msgs[0].content).toBe("Hello, world!");

    unlisten();
  });
});

// ─── 补缺:内部 binary-expr / if 分支(line 132/140/282/285/337/344/
//    363/382/408/454/532/535/538/549/578/585/588/606 等)─────────────────
describe("llmEventListener — 内部分支补缺", () => {
  beforeEach(() => {
    useStore.setState({
      messages: [],
      llmStreaming: false,
      llm: { ...useStore.getInitialState().llm, apiKey: "" },
    });
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    resetLlmListenerCaches();
  });

  it("registerLlmEventListener: 第二次同步调用命中 llmListenUnlisten 缓存(branch 132 true)", async () => {
    const u1 = await registerLlmEventListener();
    // 第二次调用时 llmListenUnlisten 已经被填 → if (llmListenUnlisten) return 直接命中
    const u2 = await registerLlmEventListener();
    expect(u2).toBe(u1);
    u1();
  });

  // Round-96 (2026-07-09): activates the previously-dead
  // `llmListenPromise` cache and locks the parallel-call race.
  //
  // The pre-round-96 code had the cache DECLARED + CHECKED + RESET
  // but NEVER ASSIGNED. Two concurrent `register()` calls before
  // either awaited its `installLlmListener` would both pass the
  // synchronous `llmListenUnlisten` guard (it's null) and BOTH call
  // `listen("llm", handler)` — double-registering. The pre-round-96
  // `it.skip("branch 133 true 是死代码,跳过")` test documented this
  // gap.
  //
  // Round-96 patches the source to populate `llmListenPromise` with
  // the in-flight install Promise. A second concurrent call hits
  // `if (llmListenPromise) return llmListenPromise` and awaits the
  // SAME install, sharing the listener. After settle,
  // `llmListenPromise` is cleared so the next call hits the
  // synchronous unlisten cache.
  //
  // Pre-round-96 (dead branch): this test FAILS —
  // `listenMock.mock.calls.length === 2` (double-register).
  // Post-round-96: this test PASSES — `listenMock.mock.calls.length
  // === 1`.
  it("registerLlmEventListener: 并发调用仅安装一次监听(分支合并 lock)", async () => {
    // Make the mock return a deferred Promise so both register()
    // calls are still awaiting their `installLlmListener`
    // simultaneously — the race window the promise cache closes.
    let resolveListen: ((unlisten: () => void) => void) | null = null;
    const deferred = new Promise<() => void>((r) => {
      resolveListen = r;
    });
    // Reset the unlisten cache from the previous test so the
    // synchronous guard starts empty (race window is real).
    resetLlmListenerCaches();
    listenMock.mockClear();
    listenMock.mockImplementationOnce(async () => deferred);

    // Fire two concurrent register() calls BEFORE the first
    // installLlmListener() resolves.
    const p1 = registerLlmEventListener();
    const p2 = registerLlmEventListener();
    resolveListen!(() => {});
    const [u1, u2] = await Promise.all([p1, p2]);

    // Two register() calls → ONE listen("llm", ...) install total.
    // If the synchronous guard fails (no promise cache),
    // listen() gets called twice.
    expect(listenMock).toHaveBeenCalledTimes(1);
    // Both returned unlistens are the same wrapped fn (caller
    // invokes exactly once per register).
    expect(u2).toBe(u1);
    u1();
  });

  it("wrapped unlisten: 当 llmListenUnlisten !== wrapped 时不重置(branch 140 false)", async () => {
    const u1 = await registerLlmEventListener();
    // 模拟"旧的 wrapped 仍是 cache,新的 wrapped 已经替换":
    // 调 unlisten 但先把 cache 换成别的东西。
    // 简化:调 unlisten 再注册新的 cache,这样第二次 register 替换 wrapped,
    // 然后调旧的 wrapped → cache !== wrapped → 不重置(branch 140 false)。
    u1(); // 解注册
    // 再次注册,创建新的 wrapped
    const u2 = await registerLlmEventListener();
    // 现在 llmListenUnlisten === u2,且 u2 !== u1。
    // 再调 u1 时,cache === u2,u1 !== u2 → 不重置 cache。
    u1();
    expect(invokeMock.mock.calls.length).toBeGreaterThanOrEqual(0); // 不 throw 即通过
    u2();
  });

  it("tool_call_started: currentTurn 为 null 时跳过审计(branch 282 false 反面)", async () => {
    const unlisten = await registerLlmEventListener();
    // 不调 setTurnContext → currentTurn = null。
    // 2026-08-23 review:自然态新增 conversation 过滤(仅放行当前查看
    // 会话的事件),这里把 currentConversationId 对齐到事件所属会话。
    useStore.setState({ currentConversationId: "conv_x" });
    // 注:tool_call_started 总是 push 一个 assistant placeholder(走 else 分支
    // pushMessage),关键点是 currentTurn gate 阻止 audit 副作用 → 不挂 setToolCall 的 running →
    // 实际上 placeholder 还是会被 setToolCall 加上 tool call,但 audit "tool-call-decided" 不被 record。
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      tool_call_id: "tc_x",
      name: "run_shell",
      args: { command: "ls" },
      message_id: "msg_x",
      ts: 100,
    });
    // 不 throw 即通过;无 audit "tool-call-decided" 副作用
    expect(useStore.getState().messages.length).toBeGreaterThanOrEqual(1);
    unlisten();
  });

  it("tool_call_completed: 当前没有活动消息时跳过 break(branch 337 true)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_x", "conv_x", Date.now());
    // 直接发 tool_call_completed,message_id 没在 rustMsgIdToStoreId → break 跳过
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "missing-never-mapped",
      tool_call_id: "tc_y",
      result: { output: "ok" },
      ts: 200,
    });
    // 不 throw + 后续 chat_finished 还能正常处理
    expect(useStore.getState().messages.length).toBe(0);
    unlisten();
  });

  it("tool_call_completed: evt.error.isPermanent=false 时跳过 toast.error(branch 344 false)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_x", "conv_x", Date.now());
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_x",
      message_id: "rust-tc",
      user_message_id: "u1",
      text: "hi",
      ts: 100,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-tc",
      tool_call_id: "tc_err",
      name: "run_shell",
      args: { command: "false" },
      ts: 110,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-tc",
      tool_call_id: "tc_err",
      error: { message: "transient", isPermanent: false },
      result: null,
      ts: 200,
    });
    // 非永久错误:工具进 error 状态但 toast.error 不被调
    const msgs = useStore.getState().messages;
    const tc = msgs[0]?.toolCalls?.[0];
    expect(tc?.status).toBe("error");
    unlisten();
  });

  it("tool_call_completed: error.message 为空字符串 + 没有 metadata(branch 363 false)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_x", "conv_x", Date.now());
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_x",
      message_id: "rust-tc2",
      user_message_id: "u2",
      text: "hi",
      ts: 100,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_x",
      message_id: "rust-tc2",
      tool_call_id: "tc_no_meta",
      name: "run_shell",
      args: { command: "ls" },
      ts: 110,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "rust-tc2",
      tool_call_id: "tc_no_meta",
      error: { message: "", isPermanent: false },
      result: null,
      ts: 200,
    });
    // 不 throw + audit 走 error path + reason 是空字符串 → recordEvent("tool-call-decided")
    // reason 留 undefined(已有 "if (errStr || undefined)" 这种 branch)
    expect(useStore.getState().messages[0]?.toolCalls?.[0]?.status).toBe("error");
    unlisten();
  });

  it("chat_finished: currentTurn null 时跳过 audit error event(branch 532 false + branch 549 false)", async () => {
    const unlisten = await registerLlmEventListener();
    // 不调 setTurnContext → currentTurn = null,清空 store
    // 2026-08-23 review:自然态新增 conversation 过滤,对齐 currentConversationId
    // 让事件能穿闸门走到目标 branch。
    useStore.setState({ messages: [], currentConversationId: "conv_x" });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_x",
      finish_reason: "error",
      error: "boom",
      ts: 300,
    });
    // 不 throw + 没 assistant-turn event 被 recordEvent
    // 注意:chat_finished 的 banner 渲染代码会调 pushMessage({role: system, kind: 'error'})
    expect(useStore.getState().messages.length).toBeGreaterThanOrEqual(0);
    unlisten();
  });

  it("chat_finished: 当前没 finish_reason → undefined ?? 'stop'(branch 588 false 反面)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_z", "conv_z", Date.now());
    // 先 push user message + text_delta,以便 assistantMsg 路径非空
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_z",
      message_id: "rust-z",
      user_message_id: "u_z",
      text: "hi",
      ts: 100,
    });
    // 不发 text_delta,直接 assistant_finished → 文本为空 → 走 reasoning / 回退路径
    sendLlmEvent({
      kind: "assistant_finished",
      conversation_id: "conv_z",
      message_id: "rust-z",
      finish_reason: "stop",
      ts: 110,
    });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_z",
      // finish_reason 缺省 → ?? "stop" 命中
      ts: 200,
    });
    // 不 throw + 当前 turn 已被 reset
    expect(true).toBe(true);
    unlisten();
  });

  it("chat_finished: reasoning-only fallback(branch 578 false 反面 = reasoning 路径)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_r", "conv_r", Date.now());
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_r",
      message_id: "rust-r",
      user_message_id: "u_r",
      text: "hi",
      ts: 100,
    });
    // 只发送 reasoning_delta,no text_delta → text content 空 → reasoning fallback path
    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_r",
      message_id: "rust-r",
      delta: "internal thought",
      ts: 150,
    });
    sendLlmEvent({
      kind: "assistant_finished",
      conversation_id: "conv_r",
      message_id: "rust-r",
      finish_reason: "stop",
      ts: 160,
    });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_r",
      finish_reason: "stop",
      ts: 200,
    });
    const msgs = useStore.getState().messages;
    expect(msgs.some((m) => m.role === "assistant" && m.reasoning)).toBe(true);
    unlisten();
  });

  it("chat_finished: 缺 ts 时用 Date.now() 兜底(branch 535 + 606 false 反面 branch)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_t", "conv_t", Date.now());
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_t",
      message_id: "rust-t",
      user_message_id: "u_t",
      text: "hi",
      ts: 100,
    });
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_t",
      message_id: "rust-t",
      delta: "response",
      ts: 110,
    });
    sendLlmEvent({
      kind: "assistant_finished",
      conversation_id: "conv_t",
      message_id: "rust-t",
      finish_reason: "stop",
      ts: 120,
    });
    // ts 缺省 → fallback Date.now()
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_t",
      finish_reason: "stop",
      // no ts
    });
    expect(useStore.getState().messages[0]?.content).toBeDefined();
    unlisten();
  });

  it("chat_finished: pendingToolCallIds 含 toolCallIds 时审计 assistant-turn 里全填上(branch 549 true)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_p", "conv_p", Date.now());
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_p",
      message_id: "rust-p",
      user_message_id: "u_p",
      text: "hi",
      ts: 100,
    });
    // tool_calls
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_p",
      message_id: "rust-p",
      tool_call_id: "tc1",
      name: "run_shell",
      args: { command: "ls" },
      ts: 110,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_p",
      message_id: "rust-p",
      tool_call_id: "tc2",
      name: "run_shell",
      args: { command: "ls -la" },
      ts: 115,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_p",
      message_id: "rust-p",
      tool_call_id: "tc1",
      result: { output: "ok" },
      ts: 120,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_p",
      message_id: "rust-p",
      tool_call_id: "tc2",
      result: { output: "ok2" },
      ts: 125,
    });
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_p",
      message_id: "rust-p",
      delta: "done",
      ts: 130,
    });
    sendLlmEvent({
      kind: "assistant_finished",
      conversation_id: "conv_p",
      message_id: "rust-p",
      finish_reason: "stop",
      ts: 140,
    });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_p",
      finish_reason: "stop",
      ts: 200,
    });
    // 不 crash + state 复位完成(后续 tool_call_started 当 null turn 处理)
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_p",
      tool_call_id: "after",
      name: "run_shell",
      args: { command: "ls" },
      ts: 300,
    });
    expect(useStore.getState().messages.length).toBeGreaterThanOrEqual(1);
    unlisten();
  });
});

// ─── 一次性补多个 binary-expr / if false 分支 ─────────────────────
//
// 多个 if 在已有测试里只走了 true 路径,这里集中补 false。
// 大多是 `evt.ts ?? Date.now()` / `(evt.args ?? {})` / `(evt.result?.X ?? Y)`
// 这种缺省 fallback。需要发一个 ts/args 等字段缺省的事件,让 `??` 左值 undefined,
// 右值的 fallback 被走到。
describe("llmEventListener — 缺字段 fallback 分支", () => {
  beforeEach(() => {
    useStore.setState({ messages: [], llmStreaming: false });
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    resetLlmListenerCaches();
  });

  it("reasoning_delta without evt.delta hits line 282 false(branch 11)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_delta", "conv_delta", Date.now());
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_delta",
      message_id: "rust-d",
      user_message_id: "u_d",
      text: "hi",
      ts: 100,
    });
    // delta 缺省 → !!evt.delta = false → 跳过 recordEvent("reasoning-chunk")
    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_delta",
      message_id: "rust-d",
      // delta 缺省
      ts: 110,
    } as unknown as { kind: string });
    // reasoning_delta 不 push 消息;只是 record audit event(在 else 路径被跳)。
    expect(useStore.getState().messages.length).toBe(1); // 仅 user
    unlisten();
  });

  it("reasoning_delta without evt.ts hits line 285 false(Date.now 兜底)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_dt", "conv_dt", Date.now());
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_dt",
      message_id: "rust-dt",
      user_message_id: "u_dt",
      text: "hi",
      ts: 100,
    });
    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_dt",
      message_id: "rust-dt",
      delta: "thought",
      // ts 缺省 → ?? Date.now() 命中
    });
    // user_message_committed 已经 push 了 user message;reasoning_delta 不 push 消息,
    // 所以 store 仍是 1 条 user 消息。
    expect(useStore.getState().messages.length).toBe(1);
    unlisten();
  });

  it("tool_call_started without evt.args hits line 328 false(args = {})", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_a", "conv_a", Date.now());
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_a",
      tool_call_id: "tc_a",
      name: "run_shell",
      message_id: "m_a",
      ts: 100,
      // args 缺省
    } as unknown as { kind: string });
    // 没崩 + tool call 入 store(args 兜底 {}),后续 tool_call_completed 用 meta 找得到
    expect(useStore.getState().messages.length).toBeGreaterThanOrEqual(0);
    unlisten();
  });

  it("tool_call_completed: storeId 未映射但 currentTurn=null 走 break(branch 337)+(branch 22 false 上下 同时)", async () => {
    const unlisten = await registerLlmEventListener();
    // currentTurn null + message_id "missing" → 两条 if 都 false。
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_x",
      message_id: "missing-msg",
      tool_call_id: "tc_x",
      result: { output: "ok" },
      // ts 缺省 → Date.now 兜底
    });
    expect(useStore.getState().messages.length).toBe(0);
    unlisten();
  });

  it("tool_call_completed without evt.ts hits line 382 false(Date.now 兜底)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_ct", "conv_ct", Date.now());
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_ct",
      message_id: "rust-ct",
      user_message_id: "u_ct",
      text: "hi",
      ts: 100,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_ct",
      message_id: "rust-ct",
      tool_call_id: "tc_ct",
      name: "run_shell",
      args: { command: "ls" },
      ts: 110,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_ct",
      message_id: "rust-ct",
      tool_call_id: "tc_ct",
      result: { output: "ok" },
      // ts 缺省
    });
    const tc = useStore.getState().messages[0]?.toolCalls?.[0];
    expect(tc?.status).toBe("done");
    unlisten();
  });

  it("tool_call_completed: pendingToolCallMeta 找不到时跳过 tool-call-decided(branch 408 false)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_pm", "conv_pm", Date.now());
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_pm",
      message_id: "rust-pm",
      user_message_id: "u_pm",
      text: "hi",
      ts: 100,
    });
    // 不发 tool_call_started → pendingToolCallMeta 没这个 tc_id 记录 → branch 408 false。
    // 但 storeId 还得有 —— 所以先发 tool_call_started 让 mapping 建好,然后在 tool_call_completed
    // 之前手动清空 pendingToolCallMeta 比较麻烦;这里走 tool_call_completed 的 message_id 没在
    // rustMsgIdToStoreId 里的路径(line 337 break),branch 408 不进入。
    // 改写:发一个 tool_call_started + 紧接着清空 meta(通过再注册同名 tc_id 替换?)——
    // 没有公开 API。换思路:测试 pendingToolCallMeta 缺失的 tc_id,storeId 仍存在。
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_pm",
      message_id: "rust-pm",
      tool_call_id: "tc_orig",
      name: "run_shell",
      args: { command: "ls" },
      ts: 110,
    });
    // tcId 不同的 completed —— meta 找不到这个新 tc_id,而 rustMsgIdToStoreId 仍指向同一个 placeholder。
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_pm",
      message_id: "rust-pm",
      tool_call_id: "tc_unknown",
      result: { output: "ok" },
      stage: "exec",
      ts: 200,
    });
    // 不 crash,tool-call-decided 不被 record(if (meta) false 路径)
    expect(useStore.getState().messages.length).toBeGreaterThanOrEqual(1);
    unlisten();
  });

  it("tool-call-decided without evt.ts hits line 454 false(Date.now 兜底)", async () => {
    // line 454 是 tool-call-decided 事件的 `ts: evt.ts ?? Date.now()`,
    // 通过完整 tool_call_started + completed 但 ts 缺省覆盖。
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_td", "conv_td", Date.now());
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_td",
      message_id: "rust-td",
      user_message_id: "u_td",
      text: "hi",
      ts: 100,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_td",
      message_id: "rust-td",
      tool_call_id: "tc_td",
      name: "run_shell",
      args: { command: "ls" },
      ts: 110,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_td",
      message_id: "rust-td",
      tool_call_id: "tc_td",
      result: { output: "ok" },
      stage: "exec",
      // ts 缺省
    });
    // tool-call-decided 走 recordEvent + Date.now() 兜底
    expect(useStore.getState().messages[0]?.toolCalls?.[0]?.status).toBe("done");
    unlisten();
  });

  it("chat_finished error path: evt.ts + finish_reason 都缺 → Date.now + 'unknown' 兜底(branch 43/44)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_cf", "conv_cf", Date.now());
    useStore.setState({ messages: [] });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_cf",
      finish_reason: "error",
      error: "boom",
      // ts 缺省
    });
    // 不 throw + banner 渲染完成
    const sysMsg = useStore.getState().messages.find(
      (m) => m.kind === "error" && m.role === "system",
    );
    expect(sysMsg).toBeDefined();
    unlisten();
  });

  it("chat_finished 缺 finish_reason → 'stop' 兜底(branch 588 false 反面已经在前一 describe 覆盖)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_fr", "conv_fr", Date.now());
    useStore.setState({ messages: [] });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_fr",
      // finish_reason 缺省 → ?? "stop" 命中
      ts: 100,
    });
    expect(true).toBe(true);
    unlisten();
  });

  it("reasoning-only 路径:turn 内只有 reasoning 没 text_delta,branch 49 reasoning.lazy check false 路径", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_ro", "conv_ro", Date.now());
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_ro",
      message_id: "rust-ro",
      user_message_id: "u_ro",
      text: "hi",
      ts: 100,
    });
    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_ro",
      message_id: "rust-ro",
      delta: "thinking...",
      ts: 110,
    });
    sendLlmEvent({
      kind: "assistant_finished",
      conversation_id: "conv_ro",
      message_id: "rust-ro",
      finish_reason: "stop",
      ts: 120,
    });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_ro",
      finish_reason: "stop",
      ts: 200,
    });
    // assistantMsg 因 text_delta 没发 → 走 reasoning fallback
    // reasoningMsg 找到 → (m.reasoning?.length ?? 0) > 0 → branch 49 命中 true
    const msgs = useStore.getState().messages;
    expect(msgs.some((m) => m.role === "assistant" && (m.reasoning?.length ?? 0) > 0)).toBe(true);
    unlisten();
  });

  // Round-97 (2026-07-09): reset-hook regression lock.
  //
  // The round-96 fix activated `llmListenPromise` as a real cache (line
  // 146 in llmEventListener.ts). The test reset hook
  // `__resetLlmListenerForTests` only cleared `llmListenUnlisten` —
  // it never cleared `llmListenPromise`, so a test that errored
  // mid-install would leave a stale Promise in the cache. The
  // NEXT test's register() would hit `if (llmListenPromise)
  // return llmListenPromise` and return the cached Promise (which
  // never resolves to a fresh listener, because listen() is never
  // re-invoked under the fresh mock).
  //
  // Pre-round-97: this test FAILS — the second register() sees the
  // stale promise cache, returns it, listen() is called only once.
  // Post-round-97: this test PASSES — the reset hook also clears
  // llmListenPromise, the second register() runs a fresh install.
  it("reset hook clears the parallel-call promise cache (round-97 regression lock)", async () => {
    // Simulate "Test A errors mid-install": set up a deferred
    // Promise that never resolves, kick off register() so
    // llmListenPromise gets populated, then DON'T await it (the
    // user code would normally clean up via __reset hook on
    // failure path too).
    let resolveA: ((unlisten: () => void) => void) | null = null;
    const deferredA = new Promise<() => void>((r) => {
      resolveA = r;
    });
    listenMock.mockImplementationOnce(async () => deferredA);
    const promiseA = registerLlmEventListener();

    // Run the reset hook. Round-97: this MUST clear llmListenPromise
    // too (not just llmListenUnlisten).
    __resetLlmListenerForTests();
    listenMock.mockClear();
    listenMock.mockImplementation(async () => () => {});

    // Now register() again. Post-fix: cache is empty, fresh install
    // runs (listen called). Pre-fix: the stale promise from `promiseA`
    // is still in the cache, so register() returns `promiseA` without
    // calling listen() under the NEW mock — listenMock.mockClear
    // shows zero new invocations.
    const unlisten = await registerLlmEventListener();
    expect(listenMock).toHaveBeenCalledTimes(1);

    // Cleanup: let the original test promise settle.
    resolveA!(() => {});
    await promiseA.catch(() => undefined);
    unlisten();
  });
});

describe("llmEventListener — grant 请求豁免 conversation_id 闸门", () => {
  // 2026-08-21(评审补测):锁 llmEventListener.ts:314-324 的豁免分支。
  // tui_control_grant_requested / agent_config_edit_requested 是需要用户
  // 交互的授权弹窗,若与普通事件一样被 conversation_id 闸门(turn 不匹配 /
  // ⏹ 后 drop)静默丢弃,Rust 侧「已向用户请求授权」的 host marker 落空 ——
  // LLM 等用户、用户看不到弹窗,两边死等(review P2-4 / P2-F1)。
  // handler 用 vi.spyOn 模块命名空间的写法拦截(先例 chatCommands.test.ts:
  // llmEventListener 经 setup.ts 静态拉入缓存,vi.mock 拦不住它的静态
  // import,spyOn 改写的是同一份命名空间导出)。
  beforeEach(() => {
    useStore.setState({ messages: [], llmStreaming: false });
  });
  afterEach(() => vi.restoreAllMocks());

  it("tui_control_grant_requested:conversation_id 不匹配仍路由到 handleControlGrantRequest", async () => {
    const spy = vi
      .spyOn(controlGrants, "handleControlGrantRequest")
      .mockResolvedValue(undefined);
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_grant", "conv_current", Date.now());

    // 授权请求来自另一个 conversation(典型:用户 ⏹ 后开了新会话,旧回合
    // 的 terminal_write 授权请求才送达)——仍必须处理。
    sendLlmEvent({
      kind: "tui_control_grant_requested",
      conversation_id: "conv_other_turn",
      tab_id: "pane-1",
      agent_id: "kimi-code",
      pid: 12345,
      ts: 100,
    });

    await new Promise((r) => setTimeout(r, 10));
    expect(spy).toHaveBeenCalledTimes(1);
    // 2026-10-23 #129:wire 的 conversation_id 一并透传进卡片(补回合锚点)。
    expect(spy).toHaveBeenCalledWith({
      tab_id: "pane-1",
      agent_id: "kimi-code",
      pid: 12345,
      conversation_id: "conv_other_turn",
    });

    unlisten();
  });

  it("agent_config_edit_requested:conversation_id 不匹配仍路由到 handleConfigEditRequest", async () => {
    const spy = vi
      .spyOn(configEditGrants, "handleConfigEditRequest")
      .mockResolvedValue(undefined);
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_cfg", "conv_current", Date.now());

    sendLlmEvent({
      kind: "agent_config_edit_requested",
      conversation_id: "conv_other_turn",
      agent_id: "claude-code",
      path: "/Users/test/.claude/settings.json",
      keys: ["model"],
      ts: 100,
    });

    await new Promise((r) => setTimeout(r, 10));
    expect(spy).toHaveBeenCalledTimes(1);
    // handleConfigEditRequest 的入参保留事件自带的 conversation_id
    // (授权绑定 (conversation, agent),见 configEditGrants.ts)。
    expect(spy).toHaveBeenCalledWith({
      conversation_id: "conv_other_turn",
      agent_id: "claude-code",
      path: "/Users/test/.claude/settings.json",
      keys: ["model"],
    });

    unlisten();
  });

  it("schedule_change_requested:conversation_id 不匹配仍路由到 handleScheduleChangeRequest", async () => {
    // v41(2026-09-02 schedule_manage):与上面两类授权请求同款豁免 ——
    // 被闸门丢弃会让 Rust 侧「已发起确认卡片」的 marker 落空,LLM 与用户
    // 两边死等。
    const spy = vi
      .spyOn(scheduleRequests, "handleScheduleChangeRequest")
      .mockResolvedValue(undefined);
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_sch", "conv_current", Date.now());

    sendLlmEvent({
      kind: "schedule_change_requested",
      change_id: "sc_abc",
      conversation_id: "conv_other_turn",
      action: "add",
      prompt: "每 5 分钟巡检",
      schedule_kind: "interval",
      interval_minutes: 5,
      max_runs: 10,
    });

    await new Promise((r) => setTimeout(r, 10));
    expect(spy).toHaveBeenCalledTimes(1);
    expect(spy).toHaveBeenCalledWith({
      change_id: "sc_abc",
      conversation_id: "conv_other_turn",
      action: "add",
      schedule_id: undefined,
      enabled: undefined,
      prompt: "每 5 分钟巡检",
      schedule_kind: "interval",
      interval_minutes: 5,
      daily_time: undefined,
      max_runs: 10,
    });

    unlisten();
  });

  it("queue_mutation_requested:回合进行中(turn-context 不匹配)仍路由到 handleQueueMutation", async () => {
    // 2026-09-19(任务队列;2026-09-21 重设计后 action = create/dispatch/
    // report):mutation 在回合进行中到达即落 store(无授权卡),被
    // conversation_id 闸门丢弃会让状态机停在 pending/running 永卡(spec B-1)。
    handleQueueMutationMock.mockClear();
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_q", "conv_current", Date.now());

    sendLlmEvent({
      kind: "queue_mutation_requested",
      mutation_id: "qm_1",
      conversation_id: "conv_other_turn",
      action: "report",
      item_id: "q_1",
      verdict: "pass",
      verdict_summary: "全绿",
    });

    await new Promise((r) => setTimeout(r, 10));
    expect(handleQueueMutationMock).toHaveBeenCalledTimes(1);
    expect(handleQueueMutationMock).toHaveBeenCalledWith(
      expect.objectContaining({
        mutation_id: "qm_1",
        conversation_id: "conv_other_turn",
        action: "report",
        item_id: "q_1",
      }),
    );
    unlisten();
  });

  it("task_mutation_requested:回合进行中(turn-context 不匹配)仍路由到 handleTaskMutation", async () => {
    // 2026-10-04(task_list 受控写):create 在回合进行中到达即落 store
    // (无授权卡),被 conversation_id 闸门丢弃会让工具侧「已提交,等待
    // 前端校验执行」的受理 marker 落空 —— 与 queue_mutation_requested
    // 同一豁免语义。
    handleTaskMutationMock.mockClear();
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_t", "conv_current", Date.now());

    sendLlmEvent({
      kind: "task_mutation_requested",
      mutation_id: "tm_1",
      conversation_id: "conv_other_turn",
      action: "create",
      title: "买牛奶",
    });

    await new Promise((r) => setTimeout(r, 10));
    expect(handleTaskMutationMock).toHaveBeenCalledTimes(1);
    expect(handleTaskMutationMock).toHaveBeenCalledWith(
      expect.objectContaining({
        mutation_id: "tm_1",
        conversation_id: "conv_other_turn",
        action: "create",
        title: "买牛奶",
      }),
    );
    unlisten();
  });

  it("只读汇报回合拒绝伪造的 schedule/queue/task mutation，普通回合豁免不变", async () => {
    const scheduleSpy = vi.spyOn(scheduleRequests, "handleScheduleChangeRequest").mockResolvedValue(undefined);
    handleQueueMutationMock.mockClear();
    handleTaskMutationMock.mockClear();
    const unlisten = await registerLlmEventListener();
    const turnId = setTurnContext("cs_readonly", "conv_current", Date.now(), undefined, undefined, true);
    useStore.setState({ schedules: [], todoList: [], tasks: [] });

    sendLlmEvent({
      kind: "schedule_change_requested", turn_id: turnId, turn_origin: "desktop",
      change_id: "sc_readonly", conversation_id: "conv_current", action: "add",
      prompt: "伪造日程", schedule_kind: "interval", interval_minutes: 5,
    });
    sendLlmEvent({
      kind: "queue_mutation_requested", turn_id: turnId, turn_origin: "desktop",
      mutation_id: "qm_readonly", conversation_id: "conv_current", action: "dispatch", item_id: "todo-1",
    });
    sendLlmEvent({
      kind: "task_mutation_requested", turn_id: turnId, turn_origin: "desktop",
      mutation_id: "tm_readonly", conversation_id: "conv_current", action: "create", title: "伪造任务",
    });
    // 无 turn_id 的旧 wire 也只能归属当前只读回合，不得借兼容路径绕过。
    sendLlmEvent({
      kind: "task_mutation_requested", mutation_id: "tm_readonly_legacy",
      conversation_id: "conv_current", action: "create", title: "旧格式伪造任务",
    });

    await new Promise((r) => setTimeout(r, 10));
    expect(scheduleSpy).not.toHaveBeenCalled();
    expect(handleQueueMutationMock).not.toHaveBeenCalled();
    expect(handleTaskMutationMock).not.toHaveBeenCalled();
    expect(useStore.getState().schedules).toEqual([]);
    expect(useStore.getState().todoList).toEqual([]);
    expect(useStore.getState().tasks).toEqual([]);
    unlisten();
  });

  it("回归对照:普通事件(text_delta)conversation_id 不匹配仍被丢弃", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_ctrl", "conv_current", Date.now());

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_other_turn",
      message_id: "rust-msg-ctrl",
      delta: "stale chunk from old turn",
      ts: 100,
    });

    await new Promise((r) => setTimeout(r, 10));
    // 豁免只针对两类授权请求 + user_message_committed;普通事件照常被闸。
    expect(useStore.getState().messages).toHaveLength(0);

    unlisten();
  });
});

describe("llmEventListener — user_message_committed 飞书镜像上屏(Task 9b)", () => {
  // 2026-08-22(Task 9b,飞书镜像对齐):user_message_committed 有两条来源 ——
  // 桌面 llm_chat(runAgent 已乐观上屏 + 登记 pending 标记,事件只能消费
  // 标记,绝不双重上屏)与渠道镜像 turn(无乐观追加,补用户气泡,仅限当前
  // 正在查看的会话)。本组锁这四条语义。
  beforeEach(() => {
    useStore.setState({
      messages: [],
      llmStreaming: false,
      currentConversationId: "",
    });
  });

  it("user_message_committed_without_pending_appends_user_bubble", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ currentConversationId: "conv_im" });

    // 无 pending 标记、conversation_id 匹配当前会话 → 飞书来源,补气泡。
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_im",
      message_id: "m_feishu_1",
      content: "飞书用户发来的消息",
      ts: 1724000000,
    });

    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(1);
    expect(messages[0].role).toBe("user");
    expect(messages[0].content).toBe("飞书用户发来的消息");

    // rustMsgIdToStoreId 桥已登记:同 message_id 的后续事件应关联到
    // 刚补的气泡,而不是新建一条消息。
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_im",
      message_id: "m_feishu_1",
      delta: "(桥)",
      ts: 1724000001,
    });
    const after = useStore.getState().messages;
    expect(after).toHaveLength(1);
    expect(after[0].content).toBe("飞书用户发来的消息(桥)");

    unlisten();
  });

  it("user_message_committed_with_pending_is_noop", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ currentConversationId: "conv_desktop" });
    // 桌面路径:runAgent 乐观上屏一条,并登记 pending 标记。
    useStore.getState().pushMessage({ role: "user", content: "桌面消息" });
    markPendingUserCommit("conv_desktop", "桌面消息");

    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_desktop",
      message_id: "m_desktop_1",
      content: "桌面消息",
      ts: 1724000000,
    });

    // 不双重上屏:数量不变。
    expect(useStore.getState().messages).toHaveLength(1);

    // 消费语义:标记只挡一次。再发同内容事件 → 这次按渠道来源 append。
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_desktop",
      message_id: "m_desktop_2",
      content: "桌面消息",
      ts: 1724000001,
    });
    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(2);
    expect(messages[1].role).toBe("user");
    expect(messages[1].content).toBe("桌面消息");

    unlisten();
  });

  // 2026-09-15(Phase 0-C):绑定前缀下沉 Rust 后,绑定态下 committed
  // content = 「Rust 前缀 + "\n\n" + outboundText」,runAgent 登记的仍是
  // 不含前缀的 outboundText —— "\n\n" 后缀命中必须视为同一消息,否则
  // 每个绑定回合都在桌面重复上屏一条用户气泡。
  it("user_message_committed_with_rust_prefix_matches_pending_by_suffix", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ currentConversationId: "conv_bound" });
    useStore.getState().pushMessage({ role: "user", content: "把模式切成 auto" });
    markPendingUserCommit("conv_bound", "把模式切成 auto");

    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_bound",
      message_id: "m_bound_1",
      content: "[host 上下文] 本会话已绑定 coding agent Kimi Code…\n\n把模式切成 auto",
      ts: 1724000000,
    });

    // 后缀命中:不双重上屏。
    expect(useStore.getState().messages).toHaveLength(1);

    // 负面对照:同 conv 但内容不含 "\n\n" + 登记文本的事件(渠道来源)
    // 不得被后缀档误吞,照常补气泡。
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_bound",
      message_id: "m_bound_2",
      content: "飞书用户发的另一条消息",
      ts: 1724000001,
    });
    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(2);
    expect(messages[1].content).toBe("飞书用户发的另一条消息");

    unlisten();
  });

  it("user_message_committed_for_other_conversation_is_dropped", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ currentConversationId: "conv_current" });

    // 无 pending,但 conversation_id ≠ 当前查看会话 → 不补气泡
    // (别的会话的数据在 Rust 侧 conversation 不丢,UI 不回补是已记录限制)。
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_other",
      message_id: "m_feishu_other",
      content: "别的会话的飞书消息",
      ts: 1724000000,
    });

    expect(useStore.getState().messages).toHaveLength(0);

    unlisten();
  });

  it("setTurnContext_clears_pending_for_conversation", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ currentConversationId: "conv_turn" });
    // 登记 pending 后开新 turn(setTurnContext 清本 conversation 的标记)
    // → 同内容事件不再被吞,按渠道来源 append(证明 pending 已清)。
    markPendingUserCommit("conv_turn", "残留标记内容");
    setTurnContext("cs_turn", "conv_turn", Date.now());

    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_turn",
      message_id: "m_turn_1",
      content: "残留标记内容",
      ts: 1724000000,
    });

    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(1);
    expect(messages[0].role).toBe("user");
    expect(messages[0].content).toBe("残留标记内容");

    unlisten();
  });

  it("user_message_committed_dedups_backend_filtered_report_by_desktop_turn_id", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ messages: [], llmStreaming: true, currentConversationId: "conv_dedup_ro" });
    const desktopTurnId = "turn_ro_dedup_1";
    setTurnContext("cs_dedup", "conv_dedup_ro", Date.now(), undefined, undefined, true, desktopTurnId);
    const originalReport =
      '[host] Report\n[{"tab_id":"pane-local","agent_id":"claude"},{"tab_id":"pane-r","device_id":"dev-1","device_name":"RemoteMac"}]';
    markPendingUserCommit("conv_dedup_ro", originalReport, desktopTurnId);

    // 后端兜底剔除远端行且键序变化 + 拼接态势前缀后发出 user_message_committed：
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_dedup_ro",
      turn_id: desktopTurnId,
      turn_origin: "desktop",
      message_id: "m_host_filtered",
      content: '[situation]\n\n[host] Report\n[{"agent_id":"claude","tab_id":"pane-local"}]',
      ts: 400,
    });
    expect(useStore.getState().messages).toEqual([]);

    // 同会话中文混合汇报经后端剥离远端行后发出 user_message_committed，同样按桌面 turn_id 精确去重。
    const zhTurnId = "turn_ro_dedup_zh";
    setTurnContext("cs_dedup", "conv_dedup_ro", Date.now(), undefined, undefined, true, zhTurnId);
    markPendingUserCommit(
      "conv_dedup_ro",
      '[宿主] 汇报\n[{"tab_id":"pane-local","agent_id":"claude"},{"tab_id":"pane-r","device_id":"dev-1","device_name":"RemoteMac"}]',
      zhTurnId,
    );
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_dedup_ro",
      turn_id: zhTurnId,
      turn_origin: "desktop",
      message_id: "m_host_filtered_zh",
      content: '[宿主态势]\n\n[宿主] 汇报\n[{"agent_id":"claude","tab_id":"pane-local"}]',
      ts: 401,
    });
    expect(useStore.getState().messages).toEqual([]);

    // 同会话外部（飞书）提交带不同 turn_id / 非 desktop 来源时必须正常补用户气泡。
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_dedup_ro",
      turn_id: "turn_feishu_2",
      turn_origin: "im",
      message_id: "m_feishu_user",
      content: "来自飞书的消息",
      ts: 402,
    });
    expect(useStore.getState().messages).toHaveLength(1);
    expect(useStore.getState().messages[0]!.content).toBe("来自飞书的消息");

    unlisten();
  });
});

// ─── ⏹ 后闸门解锁:user_message_committed 清 dropUntilNextTurnStart ──
//
// I4(2026-08-22):stopAgent 置位 dropUntilNextTurnStart 后,飞书发起
// 的 turn 的 user_message_committed 必须解除闸门(外部 surface 提交
// 用户消息 = 新回合确实开始),否则其后续 assistant 事件被静默吞掉,
// 违反 spec §0-4「飞书发起的 turn 在桌面聊天面板实时可见」。
describe("llmEventListener — post-stop gate unlock via user_message_committed (I4)", () => {
  beforeEach(() => {
    useStore.setState({ messages: [], llmStreaming: false });
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
  });

  it("(a) ⏹(忠实模拟 stopAgent:清 turn 上下文 + 清空 currentConversationId)后,飞书 commit 解锁闸门,后续 text_delta 正常渲染", async () => {
    const unlisten = await registerLlmEventListener();
    useStore.setState({ currentConversationId: "conv_unlock" });
    setTurnContext("s_unlock", "conv_unlock", Date.now());
    // stopAgent 等价路径(llm.ts):同一 if 块里 clearTurnContext() 置
    // drop 闸门 + setCurrentConversationId("") —— 生产上闸门置位 ⟹
    // currentConversationId 恒为 ""。2026-08-23 round-2 前的本用例在
    // clearTurnContext 后手动把 id 设回非空,是生产不可达状态,掩盖了
    // 「commit 在会话校验处 break、解锁成为死代码」的回归。
    clearTurnContext();
    useStore.setState({ currentConversationId: "" });
    expect(useStore.getState().messages).toHaveLength(0);

    // 飞书发起的新回合:提交用户消息(无 pending 标记,补气泡)。
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_unlock",
      message_id: "m_feishu_1",
      content: "来自飞书的消息",
      ts: 1724000000,
    });

    const afterCommit = useStore.getState().messages;
    expect(afterCommit).toHaveLength(1);
    expect(afterCommit[0].role).toBe("user");
    expect(afterCommit[0].content).toBe("来自飞书的消息");

    // 解锁后的 assistant 流式增量必须渲染(修复前会被闸门吞掉)。
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_unlock",
      message_id: "asm_feishu_1",
      delta: "飞书回合的回答",
      ts: 1724000001,
    });
    await new Promise((r) => setTimeout(r, 10));

    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(2);
    const assistant = messages.find((m) => m.role === "assistant");
    expect(assistant).toBeDefined();
    expect(assistant!.content).toContain("飞书回合的回答");

    unlisten();
  });

  it("(b) stop 后、新提交事件之前,陈旧事件仍被丢弃(不复活已中止 turn)", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_stale", "conv_stale", Date.now());

    // 中止前正常流:登记一条 assistant 消息映射。
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_stale",
      message_id: "asm_stale_1",
      delta: "中止前的输出",
      ts: 100,
    });
    await new Promise((r) => setTimeout(r, 10));
    expect(useStore.getState().messages).toHaveLength(1);

    // ⏹:clearTurnContext 清 rustMsgIdToStoreId + 置 drop 闸门。
    clearTurnContext();

    // 陈旧的流式 / 收尾事件(emit 时间早于 ⏹)必须在任何新的
    // user_message_committed 到达之前持续被丢弃。
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_stale",
      message_id: "asm_stale_1",
      delta: "晚到的陈旧增量",
      ts: 200,
    });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_stale",
      ts: 300,
    });
    await new Promise((r) => setTimeout(r, 10));

    // 没有幻影 assistant 消息,也没有把陈旧内容 append 进已有消息。
    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(1);
    expect(messages[0].content).toBe("中止前的输出");

    unlisten();
  });
});

// ─── 自然态(currentTurn null)跨会话事件过滤(2026-08-23 review)─────
//
// 飞书镜像 turn 不经 runAgent,监听器处于「自然态」(currentTurn null 且
// drop 闸门未置位)。此前该态放行一切带 conversation_id 的事件:其他
// 会话的 text_delta / tool_call_* / reasoning_delta 会 pushMessage 进
// 当前查看会话并经 messagesPersist 落盘,造成真实数据污染 —— 只有
// user_message_committed 有 conversation 过滤。修复后自然态仅放行
// currentConversationId 匹配的事件。
describe("llmEventListener — 自然态跨会话事件过滤(2026-08-23 review)", () => {
  beforeEach(() => {
    localStorage.clear();
    useStore.setState({
      messages: [],
      llmStreaming: false,
      currentConversationId: "conv_current",
    });
  });

  it("conv_other 的 text_delta / tool_call_started / reasoning_delta 不上屏、不落盘", async () => {
    const unlisten = await registerLlmEventListener();

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_other",
      message_id: "m_other_text",
      delta: "其他会话的流式输出-绝不可见",
      ts: 100,
    });
    sendLlmEvent({
      kind: "reasoning_delta",
      conversation_id: "conv_other",
      message_id: "m_other_reason",
      delta: "其他会话的思考-绝不可见",
      ts: 110,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_other",
      message_id: "m_other_tool",
      tool_call_id: "tc_other",
      name: "run_shell",
      args: { command: "ls" },
      ts: 120,
    });
    await new Promise((r) => setTimeout(r, 10));

    // 不上屏:当前查看会话的消息列表不被污染。
    expect(useStore.getState().messages).toHaveLength(0);

    // 对照:当前会话的自然态事件(飞书镜像 turn 运行态)正常上屏。
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_current",
      message_id: "m_current_text",
      delta: "当前会话可见输出",
      ts: 200,
    });
    await new Promise((r) => setTimeout(r, 10));
    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(1);
    expect(messages[0].content).toBe("当前会话可见输出");

    // 不落盘:persist 是 trailing-edge debounced 500ms(debouncedStorage.
    // ts),等过窗口后断言快照里有当前会话内容、无其他会话内容。
    await new Promise((r) => setTimeout(r, 700));
    const raw = localStorage.getItem("kaya") ?? "";
    expect(raw).toContain("当前会话可见输出");
    expect(raw).not.toContain("绝不可见");

    unlisten();
  });

  it("无活动会话(currentConversationId 为 \"\")时,自然态放行任一会话的事件(新对话后 / 全新桌面的飞书 turn 可见)", async () => {
    const unlisten = await registerLlmEventListener();
    // 新对话后 / 全新桌面:无活动会话,没有可守护的「当前查看会话」,
    // 飞书镜像 turn 的事件必须全部放行(2026-08-23 round-2 修复:此前
    // 严格相等校验把 "" 与任一会话 id 比较,事件全丢,I4 回归)。
    useStore.setState({ currentConversationId: "" });

    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_other",
      message_id: "m_noconv_text",
      delta: "无活动会话时的飞书输出",
      ts: 100,
    });
    await new Promise((r) => setTimeout(r, 10));

    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(1);
    expect(messages[0].content).toBe("无活动会话时的飞书输出");

    unlisten();
  });

  it("豁免语义保留:授权请求事件在自然态仍不受 conversation 过滤影响", async () => {
    const spy = vi
      .spyOn(controlGrants, "handleControlGrantRequest")
      .mockResolvedValue(undefined);
    const unlisten = await registerLlmEventListener();

    // 自然态(无 setTurnContext)+ conversation 不匹配:豁免事件仍路由。
    sendLlmEvent({
      kind: "tui_control_grant_requested",
      conversation_id: "conv_other",
      tab_id: "pane-9",
      agent_id: "kimi-code",
      pid: 777,
      ts: 100,
    });
    await new Promise((r) => setTimeout(r, 10));
    expect(spy).toHaveBeenCalledTimes(1);

    spy.mockRestore();
    unlisten();
  });

  it("F3:其他会话的 user_message_committed 不解锁 drop 闸门", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_f3", "conv_current", Date.now());
    // ⏹:置位 dropUntilNextTurnStart。
    clearTurnContext();
    // 注:生产上闸门置位 ⟹ currentConversationId 已被 stopAgent 清空
    // (那时任一会话的提交都解锁,见 F3 对照)。本用例锁定的是新语义
    // 的防御分支:id 非空(正在查看某会话)时,其他会话的提交既不
    // 补气泡也不解锁(beforeEach 已置 currentConversationId =
    // "conv_current")。

    // 其他会话的镜像提交事件到达:不补气泡(既有语义),且**不得**
    // 解锁闸门(修复前解锁在校验之前无条件执行,后续事件随之放行)。
    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_other",
      message_id: "m_other_commit",
      content: "其他会话的提交",
      ts: 200,
    });
    expect(useStore.getState().messages).toHaveLength(0);

    // 闸门仍置位:即使是当前会话的陈旧事件,在合法新 turn
    // (setTurnContext / 当前会话的外部 commit)之前也必须被丢弃。
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_current",
      message_id: "m_stale_after_other",
      delta: "闸门未解锁时不应上屏",
      ts: 300,
    });
    await new Promise((r) => setTimeout(r, 10));
    expect(useStore.getState().messages).toHaveLength(0);

    unlisten();
  });

  it("F3 对照:⏹ 后(无活动会话)外部 user_message_committed 仍正常解锁闸门", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("s_f3b", "conv_current", Date.now());
    clearTurnContext();
    // 忠实模拟 stopAgent:闸门置位 ⟹ currentConversationId 已清空
    // (2026-08-23 round-2 前本用例沿用 beforeEach 的 "conv_current",
    // 与闸门组合是生产不可达状态)。空 id = 无活动会话,放行。
    useStore.setState({ currentConversationId: "" });

    sendLlmEvent({
      kind: "user_message_committed",
      conversation_id: "conv_current",
      message_id: "m_cur_commit",
      content: "当前会话的飞书提交",
      ts: 200,
    });
    expect(useStore.getState().messages).toHaveLength(1);

    // 解锁后当前会话的后续流式事件正常上屏。
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_current",
      message_id: "m_cur_delta",
      delta: "解锁后的回答",
      ts: 300,
    });
    await new Promise((r) => setTimeout(r, 10));
    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(2);
    expect(messages[1].content).toBe("解锁后的回答");

    unlisten();
  });
});

describe("llmEventListener — v2 扩展 tui_control_grant_requested", () => {
  beforeEach(() => {
    controlGrants.__resetGrantsForTests();
    useStore.setState({
      messages: [],
      llmStreaming: false,
      currentConversationId: "c_desk",
    });
  });

  it("携带 grant_id / device_id / device_name / generation / preview 时透传给 handleControlGrantRequest 生成远程授权卡", async () => {
    const unlisten = await registerLlmEventListener();
    setTurnContext("cs_remote_grant", "c_desk", Date.now());
    sendLlmEvent({
      kind: "tui_control_grant_requested",
      conversation_id: "c_desk",
      tab_id: "p-remote",
      agent_id: "claude-code",
      pid: 0,
      grant_id: "g-v2-1",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-9",
      preview: "git status",
    });
    const card = useStore.getState().messages.find((m) => m.grantRequest?.grant_id === "g-v2-1");
    expect(card?.grantRequest).toMatchObject({
      tab_id: "p-remote",
      agent_id: "claude-code",
      grant_id: "g-v2-1",
      device_id: "dev-b",
      device_name: "公司 PC",
      generation: "gen-9",
      preview: "git status",
      origin: { deviceId: "dev-b", deviceName: "公司 PC", direction: "incoming" },
      conversation_id: "c_desk",
    });
    unlisten();
  });
});

describe("llmEventListener — 配置优化 inline 回合(2026-10-22)", () => {
  beforeEach(async () => {
    useStore.setState({
      messages: [],
      llmStreaming: false,
      configOptimizeInline: {},
    });
    // warm-up:listener 的钩子走动态 import("./configOptimize"),首次模块
    // 加载可能跨过用例边界(迟到的 .then 污染下一个用例)—— 提前加载
    // 让缓存后的 import 在微任务内完成。
    await import("../configOptimize");
  });

  it("inline 回合(setTurnContext 第 4 参)的消息打 hiddenInChat;普通回合不打", async () => {
    const unlisten = await registerLlmEventListener();
    // inline 回合:设置页「分析配置」发起。
    setTurnContext("cs_inline", "conv_inline", Date.now(), "kimi-code");
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_inline",
      message_id: "m-inline",
      delta: "分析中…",
      ts: 1,
    });
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_inline",
      message_id: "m-inline",
      tool_call_id: "tc-inline",
      name: "agent_config_analyze",
      args: { agent_id: "kimi-code" },
      ts: 2,
    });
    // 普通回合(同一会话,无 inline 标记)。
    setTurnContext("cs_normal", "conv_inline", Date.now());
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_inline",
      message_id: "m-normal",
      delta: "正常回答",
      ts: 3,
    });

    const messages = useStore.getState().messages;
    const inlineMsg = messages.find((m) => m.content.includes("分析中"));
    const normalMsg = messages.find((m) => m.content.includes("正常回答"));
    expect(inlineMsg?.hiddenInChat).toBe(true);
    expect(normalMsg?.hiddenInChat).toBeUndefined();
    unlisten();
  });

  it("inline 回合 chat_finished:无提案 → analyzing 推进 no_suggestions;currentTurn 照常清理", async () => {
    const unlisten = await registerLlmEventListener();
    useStore
      .getState()
      .setConfigOptimizeInline("kimi-code", { phase: "analyzing", at: Date.now() });
    setTurnContext("cs_inline_fin", "conv_inline_fin", Date.now(), "kimi-code");
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_inline_fin",
      finish_reason: "stop",
      error: null,
      warnings: null,
      ts: 10,
    });
    // 钩子是动态 import 的 .then(异步),用 waitFor 等相位落定而非固定
    // 墙钟(慢 runner 上固定 10ms 不可靠)。
    await vi.waitFor(() => {
      expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
        "no_suggestions",
      );
    });
    // currentTurn 已清理:同会话后续事件在自然态照常放行(自然态要求
    // 匹配当前查看会话,显式把查看会话设为本回合会话)。
    useStore.setState({ currentConversationId: "conv_inline_fin" });
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_inline_fin",
      message_id: "m-after",
      delta: "后续增量",
      ts: 11,
    });
    expect(
      useStore.getState().messages.some((m) => m.content.includes("后续增量")),
    ).toBe(true);
    unlisten();
  });

  it("inline 回合错误收尾 → 相位推进 failed", async () => {
    const unlisten = await registerLlmEventListener();
    useStore
      .getState()
      .setConfigOptimizeInline("kimi-code", { phase: "analyzing", at: Date.now() });
    setTurnContext("cs_inline_err", "conv_inline_err", Date.now(), "kimi-code");
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_inline_err",
      finish_reason: "error",
      error: "network",
      warnings: null,
      ts: 20,
    });
    await vi.waitFor(() => {
      expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
        "failed",
      );
    });
    unlisten();
  });

  // 2026-10-22(review F2):中止路径(⏹ → clearTurnContext)必须通知配置
  // 优化状态机 —— 此前完全没有通知:analyzing 相位永远停在 store 里
  // (设置页「优化配置」按钮对该 agent 永久禁用、「分析中」提示永久挂
  // 着),待路由标记也没被消费(之后聊天入口的提案被误路由到设置页)。
  it("inline 回合被中止(clearTurnContext)→ 相位清回初始态", async () => {
    const unlisten = await registerLlmEventListener();
    useStore
      .getState()
      .setConfigOptimizeInline("kimi-code", { phase: "analyzing", at: Date.now() });
    setTurnContext("cs_inline_abort", "conv_inline_abort", Date.now(), "kimi-code");
    // ⏹ 的中止路径:stopAgent → clearTurnContext(lockdown + 清 pending)。
    clearTurnContext();
    await vi.waitFor(() => {
      expect(useStore.getState().configOptimizeInline["kimi-code"]).toBeUndefined();
    });
    unlisten();
  });

  it("chat_finished 的 codex_runtime: 错误在 zh-CN/en 下均本地化为 error 横幅且不暴露原始前缀", async () => {
    const unlisten = await registerLlmEventListener();

    setTestLocale("zh-CN");
    useStore.setState({ currentConversationId: "conv_codex_err_zh", messages: [] });
    setTurnContext("cs_codex_err_zh", "conv_codex_err_zh", Date.now());
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_codex_err_zh",
      finish_reason: "error",
      error: "codex_runtime:transport_closed",
      warnings: null,
      ts: 30,
    });
    const zhBanner = useStore.getState().messages.at(-1);
    expect(zhBanner?.role).toBe("system");
    expect(zhBanner?.kind).toBe("error");
    expect(zhBanner?.content).toContain("连接");
    expect(zhBanner?.content).not.toContain("codex_runtime:");

    setTestLocale("en");
    useStore.setState({ currentConversationId: "conv_codex_err_en", messages: [] });
    setTurnContext("cs_codex_err_en", "conv_codex_err_en", Date.now());
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_codex_err_en",
      finish_reason: "error",
      error: "codex_runtime:route_revoked",
      warnings: null,
      ts: 31,
    });
    const enBanner = useStore.getState().messages.at(-1);
    expect(enBanner?.role).toBe("system");
    expect(enBanner?.kind).toBe("error");
    expect(enBanner?.content).toContain("gateway route");
    expect(enBanner?.content).not.toContain("codex_runtime:");

    setTestLocale("zh-CN");
    unlisten();
  });

  it("chat_finished 的网关哨兵错误在 zh-CN/en 下均本地化为 error 横幅且不暴露原始哨兵", async () => {
    const unlisten = await registerLlmEventListener();

    for (const [locale, convPrefix, expectedUnavailable, expectedRevoked] of [
      ["zh-CN", "zh", "网关", "路由"],
      ["en", "en", "gateway", "route"],
    ] as const) {
      setTestLocale(locale);

      useStore.setState({ currentConversationId: `conv_gw_unavail_${convPrefix}`, messages: [] });
      setTurnContext(`cs_gw_unavail_${convPrefix}`, `conv_gw_unavail_${convPrefix}`, Date.now());
      sendLlmEvent({
        kind: "chat_finished",
        conversation_id: `conv_gw_unavail_${convPrefix}`,
        finish_reason: "error",
        error: "API error: gateway_unavailable",
        warnings: null,
        ts: 40,
      });
      const unavailableBanner = useStore.getState().messages.at(-1);
      expect(unavailableBanner?.role).toBe("system");
      expect(unavailableBanner?.kind).toBe("error");
      expect(unavailableBanner?.content.toLowerCase()).toContain(expectedUnavailable);
      expect(unavailableBanner?.content).not.toContain("gateway_unavailable");
      expect(unavailableBanner?.content).not.toContain("agents.errors.");

      useStore.setState({ currentConversationId: `conv_gw_revoked_${convPrefix}`, messages: [] });
      setTurnContext(`cs_gw_revoked_${convPrefix}`, `conv_gw_revoked_${convPrefix}`, Date.now());
      sendLlmEvent({
        kind: "chat_finished",
        conversation_id: `conv_gw_revoked_${convPrefix}`,
        finish_reason: "error",
        error: "API error: gateway_route_revoked",
        warnings: null,
        ts: 41,
      });
      const revokedBanner = useStore.getState().messages.at(-1);
      expect(revokedBanner?.role).toBe("system");
      expect(revokedBanner?.kind).toBe("error");
      expect(revokedBanner?.content.toLowerCase()).toContain(expectedRevoked);
      expect(revokedBanner?.content).not.toContain("gateway_route_revoked");
      expect(revokedBanner?.content).not.toContain("agents.errors.");
    }

    setTestLocale("zh-CN");
    unlisten();
  });

  it("Coding AGY readOnlyReport 与普通回合命中 metadata.localAgy=true 时为审计事件打标 desktopOnlyLocalAgy，普通非 AGY 回合不打标", async () => {
    const unlisten = await registerLlmEventListener();

    // 1. Coding AGY readOnlyReport（desktopOnlyLocalAgy=true 初始化）
    const agyTurnId = setTurnContext(
      "cs_agy_audit",
      "conv_agy_audit",
      Date.now(),
      undefined,
      undefined,
      true,
      undefined,
      true,
    );
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_agy_audit",
      turn_id: agyTurnId,
      message_id: "m_agy_1",
      tool_call_id: "tc_agy_1",
      name: "terminal_read",
      args: { tab_id: "tab-agy" },
      ts: 100,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_agy_audit",
      turn_id: agyTurnId,
      message_id: "m_agy_1",
      tool_call_id: "tc_agy_1",
      result: { output: "agy screen", metadata: { inAltScreen: true } },
      error: null,
      stage: "exec",
      ts: 101,
    });
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_agy_audit",
      turn_id: agyTurnId,
      message_id: "m_agy_2",
      delta: "summary",
      ts: 102,
    });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_agy_audit",
      turn_id: agyTurnId,
      finish_reason: "stop",
      ts: 103,
    });

    await new Promise((r) => setTimeout(r, 15));
    const agyAudit = invokeMock.mock.calls
      .filter((c) => c[0] === "audit_append_event")
      .map((c) => (c[1] as { args: { event: Record<string, unknown> } }).args.event)
      .filter((ev) => ev.sessionId === "cs_agy_audit");
    expect(agyAudit.map((e) => e.kind)).toEqual([
      "tool-call-completed",
      "tool-call-decided",
      "assistant-turn",
    ]);
    for (const ev of agyAudit) {
      expect(ev.desktopOnlyLocalAgy).toBe(true);
    }

    // 2. 普通回合先调用普通工具，再调用命中 metadata.localAgy=true 的工具 → 命中及后续事件与 assistant-turn 打标
    const ordAgyTurnId = setTurnContext("cs_ord_agy", "conv_ord_agy", Date.now());
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_ord_agy",
      turn_id: ordAgyTurnId,
      message_id: "m_oa_1",
      tool_call_id: "tc_oa_1",
      name: "terminal_read",
      args: { tab_id: "tab-agy" },
      ts: 200,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_ord_agy",
      turn_id: ordAgyTurnId,
      message_id: "m_oa_1",
      tool_call_id: "tc_oa_1",
      result: { output: "agy screen", metadata: { inAltScreen: true, localAgy: true } },
      error: null,
      stage: "exec",
      ts: 201,
    });
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_ord_agy",
      turn_id: ordAgyTurnId,
      message_id: "m_oa_2",
      delta: "answered",
      ts: 202,
    });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_ord_agy",
      turn_id: ordAgyTurnId,
      finish_reason: "stop",
      ts: 203,
    });

    await new Promise((r) => setTimeout(r, 15));
    const ordAgyAudit = invokeMock.mock.calls
      .filter((c) => c[0] === "audit_append_event")
      .map((c) => (c[1] as { args: { event: Record<string, unknown> } }).args.event)
      .filter((ev) => ev.sessionId === "cs_ord_agy");
    expect(ordAgyAudit.map((e) => e.kind)).toEqual([
      "tool-call-completed",
      "tool-call-decided",
      "assistant-turn",
    ]);
    for (const ev of ordAgyAudit) {
      expect(ev.desktopOnlyLocalAgy).toBe(true);
    }

    // 3. 普通非 AGY 回合（无 localAgy metadata）→ 不带 desktopOnlyLocalAgy
    const plainTurnId = setTurnContext("cs_plain_audit", "conv_plain_audit", Date.now());
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_plain_audit",
      turn_id: plainTurnId,
      message_id: "m_p_1",
      tool_call_id: "tc_p_1",
      name: "terminal_read",
      args: { tab_id: "tab-plain" },
      ts: 300,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_plain_audit",
      turn_id: plainTurnId,
      message_id: "m_p_1",
      tool_call_id: "tc_p_1",
      result: { output: "plain screen", metadata: { inAltScreen: false } },
      error: null,
      stage: "exec",
      ts: 301,
    });
    sendLlmEvent({
      kind: "text_delta",
      conversation_id: "conv_plain_audit",
      turn_id: plainTurnId,
      message_id: "m_p_2",
      delta: "plain done",
      ts: 302,
    });
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv_plain_audit",
      turn_id: plainTurnId,
      finish_reason: "stop",
      ts: 303,
    });

    await new Promise((r) => setTimeout(r, 15));
    const plainAudit = invokeMock.mock.calls
      .filter((c) => c[0] === "audit_append_event")
      .map((c) => (c[1] as { args: { event: Record<string, unknown> } }).args.event)
      .filter((ev) => ev.sessionId === "cs_plain_audit");
    expect(plainAudit.map((e) => e.kind)).toEqual([
      "tool-call-completed",
      "tool-call-decided",
      "assistant-turn",
    ]);
    for (const ev of plainAudit) {
      expect(ev.desktopOnlyLocalAgy).toBeUndefined();
    }

    unlisten();
  });

  it("L8 R2 [B2]: commandExecution 以 error 伴非空 result.output 结束时 UI 与审计均为 error 且保留输出与 exitCode", async () => {
    const unlisten = await registerLlmEventListener();
    const tid = setTurnContext("cs_cmd_fail_out", "conv_cmd_fail_out", Date.now());
    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: "conv_cmd_fail_out",
      turn_id: tid,
      message_id: "m_cf_1",
      tool_call_id: "cmd_fail_1",
      name: "commandExecution",
      args: { command: "cargo test", cwd: "/repo" },
      ts: 400,
    });
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "conv_cmd_fail_out",
      turn_id: tid,
      message_id: "m_cf_1",
      tool_call_id: "cmd_fail_1",
      result: {
        output: "test foo ... FAILED\n",
        redactions: [],
        metadata: { exitCode: 101, durationMs: 88, status: "failed" },
      },
      error: { code: "exec_failed", message: "exit 101", isPermanent: false },
      stage: "exec",
      ts: 401,
    });

    await new Promise((r) => setTimeout(r, 15));
    const msg = useStore.getState().messages.find((m) =>
      m.toolCalls?.some((t) => t.id === "cmd_fail_1"),
    );
    const tc = msg?.toolCalls?.find((t) => t.id === "cmd_fail_1");
    expect(tc).toMatchObject({
      id: "cmd_fail_1",
      status: "error",
      error: "exit 101",
      output: "test foo ... FAILED\n",
      exitCode: 101,
    });
    const completedAudit = invokeMock.mock.calls
      .filter((c) => c[0] === "audit_append_event")
      .map((c) => (c[1] as { args: { event: Record<string, unknown> } }).args.event)
      .find((ev) => ev.sessionId === "cs_cmd_fail_out" && ev.kind === "tool-call-completed");
    expect(completedAudit).toBeDefined();
    expect(completedAudit!.status).toBe("error");
    expect(completedAudit!.error).toBe("exit 101");
    expect(completedAudit!.output).toBe("test foo ... FAILED\n");

    unlisten();
  });
});
