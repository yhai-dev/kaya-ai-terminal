import { selectThreadWorkContext } from "../coordinationThreadContext";
// 验证 src/lib/llm.ts 的 thin shell —— runAgent / stopAgent /
// buildJudgeModel / judgeProviderOptions 行为正确。
//
// 重点:
//   - runAgent 走的是 store snapshot,不是 React 闭包
//   - stopAgent 在 abort 之外清 currentConversationId (commit c8d6464 fix)
//   - apiKey / shell session 检查是 Chat.tsx handleSend 的职责,不在 runAgent
//   - runAgent 把 chatSessionId 在 turn 开始时 snapshot 给 audit
//   - runAgent 错误路径: Error / string / unknown 三类都被 coerce 成可读
//     detail,且 setLLMStreaming(false) 一定被调
import { describe, it, expect, beforeEach, vi } from "vitest";
import { invokeMock, setTestLocale } from "../../test/setup";
import { useStore, type Message } from "../store";
import { useAuth } from "../auth";
import {
  runAgent,
  stopAgent,
  buildJudgeModel,
  judgeProviderOptions,
  normalizeBaseUrl,
  isLocalBaseUrl,
} from "../llm";
import { USER_INPUT_MAX_BYTES } from "../userInputGuard";
import { setAuditAppendFn } from "../audit";
import { stubHostPlatformEach } from "../../test/stubHostPlatform";
import { recordAgentActivity, __resetAgentActivityForTests } from "../agentActivity";
import { isSelfInducedStreamingReset } from "../streamingReset";
import { useChatModels } from "../chatModels";
import { getLastSentImages, setLastSentImages } from "../lastSentImages";
import { enforceImageBudget, setImageBudgetForTests, setPendingImageDraftForBudget } from "../imageBudget";

vi.mock("../llmEventListener", () => ({
  setActiveConversationId: vi.fn(),
  // 2026-10-24(review 轮 3 阻塞项 2):setTurnContext 现在**返回**本回合
  // 的唯一身份(turnId)—— 「启动失败」路径按它精确废弃那一条回合窗口
  // (旧口径靠 会话+起始时刻+attemptId,普通回合 attemptId 恒 null,会
  // 连带作废同毫秒里起的另一次 inline 回合的窗口)。mock 必须返回一个
  // 稳定值,否则调用方拿到 undefined。
  setTurnContext: vi.fn(() => "turn-mock-1"),
  createTurnId: vi.fn(() => "turn-mock-1"),
  getRecoveredDesktopTurn: vi.fn(() => null),
  clearTurnContext: vi.fn(),
  // review round-5 I-2:host_turn_skipped 撤回分支释放 turn 上下文
  // (回自然态,非 clearTurnContext 的 lockdown)。
  releaseTurnContext: vi.fn(),
  // Task 9b:runAgent 在 llmChat 前登记 pending user-commit 标记;
  // 本文件测 llm.ts 本体,标记机制在 llmEventListener.test.ts 覆盖。
  markPendingUserCommit: vi.fn(),
  // 2026-10-22(review S2-4):stopAgent 的「已取消」横幅按当前回合的
  // inline 优化 agent 决定要不要打 hiddenInChat(本文件打桩)。
  getCurrentInlineOptimizeAgent: vi.fn(),
  // 2026-10-22(review F4-3):inline 标记在**建会话之前**登记 —— stopAgent
  // 的 pre-conversation 分支(conv id 尚为空)此刻读不到 currentTurn,
  // 横幅会落进 Chat 面板,且中止通知发不出去。
  noteInlineOptimizeTurnStart: vi.fn(),
  // 2026-10-24:attemptId 的唯一工厂(llm.ts 在 inline 回合缺 id 时经它
  // 生成一个,再一路带给 noteInlineOptimizeTurnStart / setTurnContext)。
  createInlineAttemptId: vi.fn(() => "attempt-mock-id"),
  // 同上:pre-conversation 分支不调 clearTurnContext(没有会话上下文要清),
  // 中止通知由 stopAgent 直接分发。
  notifyInlineOptimizeTurnAborted: vi.fn(),
  // 2026-10-24(review 阻塞项):回合从未真正开始(llm_chat 被 Rust 注册点
  // 拒)→ 废弃它登记的回合窗口,否则同会话后续的 IM / 聊天提案会被误判成
  // 「那次 inline 回合的产物」→ 从 Chat 消失(违反 I2)。
  abandonFailedTurnWindow: vi.fn(),
  beginDesktopTurn: vi.fn(),
  releasePendingDesktopTurn: vi.fn(),
}));

vi.mock("../codingMode", () => ({
  clearCodingModeForNewSession: vi.fn(),
}));

import * as llmEventListenerMock from "../llmEventListener";

/** 轮询等待 captured audit 事件出现(替代固定 setTimeout)。 */
async function waitForAudit<T extends { kind: string }>(
  captured: T[],
  kind: string,
  timeoutMs = 2000,
): Promise<T | undefined> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const hit = captured.find((e) => e.kind === kind);
    if (hit) return hit;
    await new Promise((r) => setTimeout(r, 5));
  }
  return captured.find((e) => e.kind === kind);
}

/** 轮询等待最后一条消息出现匹配文案(替代固定 setTimeout,慢 CI 不 flaky)。 */
async function waitForMessage(
  pred: (m: Message) => boolean,
  timeoutMs = 2000,
): Promise<Message | undefined> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const last = useStore.getState().messages.at(-1);
    if (last && pred(last)) return last;
    await new Promise((r) => setTimeout(r, 5));
  }
  return useStore.getState().messages.at(-1);
}


beforeEach(() => {
  useStore.setState(useStore.getInitialState());
  useChatModels.setState({ status: "idle", models: [], fetchedAt: 0, failures: 0, nextRetryAt: 0 });
  invokeMock.mockReset();
  invokeMock.mockImplementation(async () => undefined);
  vi.mocked(llmEventListenerMock.setActiveConversationId).mockClear();
  vi.mocked(llmEventListenerMock.setTurnContext).mockClear();
  vi.mocked(llmEventListenerMock.clearTurnContext).mockClear();
  vi.mocked(llmEventListenerMock.releaseTurnContext).mockClear();
  // inline 回合标记:stopAgent 的中止横幅按它打 hiddenInChat(默认 = 普通
  // 回合,不带标记);用例内按需覆盖。
  vi.mocked(llmEventListenerMock.getCurrentInlineOptimizeAgent).mockReset();
  // 2026-10-22(review F4-3):建会话前的 inline 标记登记 / 中止通知分发。
  vi.mocked(llmEventListenerMock.noteInlineOptimizeTurnStart).mockClear();
  vi.mocked(llmEventListenerMock.notifyInlineOptimizeTurnAborted).mockClear();
  // 2026-10-24(review 阻塞项):失败回合的窗口废弃。
  vi.mocked(llmEventListenerMock.abandonFailedTurnWindow).mockClear();
  vi.mocked(llmEventListenerMock.beginDesktopTurn).mockClear();
  vi.mocked(llmEventListenerMock.releasePendingDesktopTurn).mockClear();
});

describe("runAgent", () => {
  it("建会话前同步持有 desktop ownership，启动失败后释放", async () => {
    let rejectNewConversation!: (error: Error) => void;
    invokeMock.mockImplementation(async (command) => {
      if (command === "llm_new_conversation") {
        return new Promise<string>((_resolve, reject) => {
          rejectNewConversation = reject;
        });
      }
      return undefined;
    });
    useStore.setState({ currentConversationId: "" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    const running = runAgent({ userText: "等待建会话" });
    void running.catch(() => {});
    try {
      expect(llmEventListenerMock.beginDesktopTurn).toHaveBeenCalledTimes(1);
      expect(llmEventListenerMock.releasePendingDesktopTurn).not.toHaveBeenCalled();
    } finally {
      rejectNewConversation(new Error("建会话 IPC 失败"));
    }
    await expect(running).rejects.toThrow("建会话 IPC 失败");
    expect(llmEventListenerMock.releasePendingDesktopTurn).toHaveBeenCalledTimes(1);
  });

  it("pre-conversation 中止释放 desktop ownership", () => {
    useStore.setState({ currentConversationId: "", llmStreaming: true });

    stopAgent();

    expect(llmEventListenerMock.releasePendingDesktopTurn).toHaveBeenCalledTimes(1);
  });

  it("creates a new conversation when currentConversationId is empty", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_new_conversation") return "conv_new_1";
      return undefined;
    });

    useStore.setState({ currentConversationId: "" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "hi" });

    expect(invokeMock).toHaveBeenCalledWith("llm_new_conversation", undefined);
    expect(useStore.getState().currentConversationId).toBe("conv_new_1");
    expect(llmEventListenerMock.setActiveConversationId).toHaveBeenCalledWith(
      "conv_new_1",
    );
  });

  it("reuses existing conversation when currentConversationId is set", async () => {
    useStore.setState({ currentConversationId: "conv_existing" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "hi again" });

    const calledCmds = invokeMock.mock.calls.map((c) => c[0]);
    expect(calledCmds).not.toContain("llm_new_conversation");
    expect(calledCmds).toContain("llm_chat");
  });

  it("optimistically pushes user message before llm_chat resolves", async () => {
    useStore.setState({ currentConversationId: "conv_x" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    invokeMock.mockImplementation(async () => new Promise(() => {}));

    void runAgent({ userText: "pending user msg" });

    const msgs = useStore.getState().messages;
    expect(
      msgs.some(
        (m) => m.role === "user" && m.content === "pending user msg",
      ),
    ).toBe(true);
  });

  // 2026-09-07(简单有效):host 回合可传 displayText —— banner 给用户看
  // 的一句事实;content 仍保留完整 LLM 指令(模型上下文契约不变)。
  it("displayText 经 aggressive guard 后写入消息的 displayContent", async () => {
    useStore.setState({ currentConversationId: "conv_x" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({
      userText: "[host] 完整指令:请用 terminal_read 查看该 tab 画面",
      messageKind: "host",
      displayText: "tab「2」的 kimi-code 正在等待你的确认",
    });

    const m = useStore.getState().messages.find((x) => x.kind === "host");
    expect(m).toBeDefined();
    // content 保留完整指令(给 LLM / audit),不被 displayText 影响
    expect(m!.content).toContain("terminal_read");
    expect(m!.displayContent).toBe("tab「2」的 kimi-code 正在等待你的确认");
  });

  it("未传 displayText 时消息无 displayContent 字段", async () => {
    useStore.setState({ currentConversationId: "conv_x" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "plain" });

    const m = useStore.getState().messages.find((x) => x.role === "user");
    expect(m!.displayContent).toBeUndefined();
  });

  it("records user-input audit event with frozen chatSessionId snapshot", async () => {
    useStore.setState({ currentConversationId: "conv_x", chatSessionId: "cs_snapshot" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "audit me" });

    const auditCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "audit_append_event",
    );
    expect(auditCalls.length).toBeGreaterThanOrEqual(1);
    const auditArgs = auditCalls[0][1] as {
      args: { event: { kind: string; sessionId: string; text: string } };
    };
    expect(auditArgs.args.event.kind).toBe("user-input");
    expect(auditArgs.args.event.sessionId).toBe("cs_snapshot");
    expect(auditArgs.args.event.text).toBe("audit me");
  });

  it("passes turn context (chatSessionId, conversationId, startMs) to setTurnContext", async () => {
    useStore.setState({
      currentConversationId: "conv_x",
      chatSessionId: "cs_turn",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "turn ctx" });

    // 第 4 / 5 参(inline agent id / attempt id)普通回合恒为 undefined；
    // 第 6 参只读汇报标记普通回合恒 false；第 8 参 desktopOnlyLocalAgy 普通回合恒 false。
    expect(llmEventListenerMock.setTurnContext).toHaveBeenCalledWith(
      "cs_turn",
      "conv_x",
      expect.any(Number),
      undefined,
      undefined,
      false,
      "turn-mock-1",
      false,
    );
  });

  it("coerces Error rejections to readable detail + sets streaming false", async () => {
    useStore.setState({ currentConversationId: "conv_x" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") throw new Error("upstream 500");
      return undefined;
    });

    await runAgent({ userText: "will fail" });
    const last = await waitForMessage((m) => m.content?.includes("upstream 500"));

    expect(useStore.getState().llmStreaming).toBe(false);
    expect(last?.role).toBe("assistant");
    expect(last?.content).toContain("upstream 500");
    expect(last?.content.startsWith("启动失败:")).toBe(true);
    expect(useStore.getState().messages.some((message) => message.role === "user")).toBe(false);
    expect(llmEventListenerMock.releaseTurnContext).toHaveBeenCalledExactlyOnceWith("conv_x");
  });

  it.each(["work", "agent"])("建会话期间更换 %s 不得改投新任务", async (kind) => {
    useStore.setState({ currentConversationId: "" });
    let finish!: () => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_new_conversation") {
        await new Promise<void>((resolve) => { finish = resolve; });
        return "new-conv";
      }
    });
    const waiting = runAgent({ userText: "保持原任务" });
    if (kind === "work") {
      const id = useStore.getState().chatSessionId;
      selectThreadWorkContext(id, { work_item_id: "another", expected_work_revision: 1, project_scope: [], action_scope: ["edit"] });
      selectThreadWorkContext(id, null);
    } else {
      useStore.setState({ agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" } });
      useStore.setState({ agentTarget: null });
    }
    finish();
    expect(await waiting).toBe("failed");
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "llm_chat")).toBe(false);
  });

  it.each([false, true])("建会话或暂存图片期间更改模型端点后再改回也停止原派发（暂存图片=%s）", async (stage) => {
    useStore.setState({ currentConversationId: stage ? "conv_codex" : "" });
    let finish!: () => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === (stage ? "image_attachments_stage" : "llm_new_conversation")) {
        await new Promise<void>((resolve) => { finish = resolve; });
        return stage ? [] : "conv-other";
      }
    });
    const waiting = runAgent({ userText: "保持原目标", images: stage
      ? [{ mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 }] : undefined });
    const initial = useStore.getState().llm;
    useStore.setState({ llm: { ...initial, baseUrl: "https://other.example.test" } });
    useStore.setState({ llm: initial });
    finish();
    expect(await waiting).toBe("failed");
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(useStore.getState().messages).toHaveLength(0);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "llm_chat")).toBe(false);
  });

  it.each([false, true])("退出再登录时撤销普通回合的派发前等待（暂存图片=%s）", async (stage) => {
    const snapshot = {
      user_id: "user-a", provider: "wechat", nickname: null, email: null,
      status: "active", plan: "monthly", has_access: true, subscription_expires_at: null,
      trial_started_at: null, trial_expires_at: null, verified_at: "2026-12-01T00:00:00Z",
    } as const;
    useAuth.setState({ snapshot });
    useStore.setState({ currentConversationId: stage ? "conv_codex" : "" });
    let finish!: () => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === (stage ? "image_attachments_stage" : "llm_new_conversation")) {
        await new Promise<void>((resolve) => { finish = resolve; });
        return stage ? [] : "conv-other";
      }
    });
    const waiting = runAgent({ userText: "不可跨登录发送", images: stage
      ? [{ mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 }] : undefined });
    useAuth.setState({ snapshot: null });
    useAuth.setState({ snapshot });
    finish();
    expect(await waiting).toBe("failed");
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(useStore.getState().currentConversationId).toBe(stage ? "conv_codex" : "");
    expect(useStore.getState().messages).toHaveLength(0);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "llm_chat")).toBe(false);
  });

  it.each([false, true])("同账号权益失效代际在派发前等待内变化也取消旧回合（暂存图片=%s）", async (stage) => {
    useAuth.setState({ paidAccessLossEpoch: 0 });
    useStore.setState({ currentConversationId: stage ? "conv_codex" : "" });
    let finish!: () => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === (stage ? "image_attachments_stage" : "llm_new_conversation")) {
        await new Promise<void>((resolve) => { finish = resolve; });
        return stage ? [] : "conv-other";
      }
    });
    const waiting = runAgent({ userText: "不可越过权益失权边界", images: stage
      ? [{ mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 }] : undefined });
    useAuth.setState((s) => ({ paidAccessLossEpoch: s.paidAccessLossEpoch + 1 }));
    finish();
    expect(await waiting).toBe("failed");
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(useStore.getState().messages).toHaveLength(0);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "llm_chat")).toBe(false);
  });

  it("host 自动回合在 llm_conv_busy 等待期间切到同付费账号 B → 取消派发", async () => {
    const snapshot = {
      user_id: "user-a", provider: "wechat", nickname: null, email: null,
      status: "active", plan: "monthly", has_access: true, subscription_expires_at: null,
      trial_started_at: null, trial_expires_at: null, verified_at: "2026-12-01T00:00:00Z",
    } as const;
    useAuth.setState({ snapshot });
    useStore.setState({ currentConversationId: "conv_host_login" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    let release!: (value: boolean) => void;
    invokeMock.mockImplementation(async (command) => {
      if (command === "llm_conv_busy") {
        return new Promise<boolean>((resolve) => { release = resolve; });
      }
      return undefined;
    });
    const waiting = runAgent({ userText: "[host] 定时任务", messageKind: "host" });
    await vi.waitFor(() => expect(release).toBeTypeOf("function"));
    useAuth.setState({ snapshot: { ...snapshot, user_id: "user-b" } });
    release(false);
    expect(await waiting).toBe("failed");
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(useStore.getState().messages).toHaveLength(0);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "llm_chat")).toBe(false);
  });

  it("host 自动回合在 llm_conv_busy 等待期间同账号失权代际变化 → 取消派发", async () => {
    useAuth.setState({ paidAccessLossEpoch: 0 });
    useStore.setState({ currentConversationId: "conv_host_epoch" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    let release!: (value: boolean) => void;
    invokeMock.mockImplementation(async (command) => {
      if (command === "llm_conv_busy") {
        return new Promise<boolean>((resolve) => { release = resolve; });
      }
      return undefined;
    });
    const waiting = runAgent({ userText: "[host] 定时任务", messageKind: "host" });
    await vi.waitFor(() => expect(release).toBeTypeOf("function"));
    useAuth.setState((s) => ({ paidAccessLossEpoch: s.paidAccessLossEpoch + 1 }));
    release(false);
    expect(await waiting).toBe("failed");
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(useStore.getState().messages).toHaveLength(0);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "llm_chat")).toBe(false);
  });

  it("目录在 llmNewConversation 等待期间变为不支持看图 → 派发前统一复核拦下(A3)", async () => {
    useStore.setState({
      currentConversationId: "",
      llm: { ...useStore.getState().llm, provider: "yunhou" },
      builtinChatModel: "kimi-k2",
    });
    useChatModels.setState({ status: "idle", models: [] });
    let release!: (id: string) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_new_conversation") {
        return new Promise<string>((resolve) => { release = resolve; });
      }
      return undefined;
    });
    const waiting = runAgent({
      userText: "看看这张图",
      images: [{ mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 }],
    });
    // 等待期间目录从 unknown 落定:服务端明确 supports_vision=false。
    useChatModels.setState({
      status: "ok",
      models: [{
        id: "kimi-k2", display_name: "Kimi K2", provider: "yunhou",
        default: true, supports_vision: false,
      }],
    });
    release("conv_vision_blocked");
    expect(await waiting).toBe("failed");
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "llm_chat")).toBe(false);
    expect(useStore.getState().messages).toHaveLength(0);
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it.each([
    { committed: false, remote: false }, { committed: true, remote: false },
    { committed: false, remote: true }, { committed: true, remote: true },
  ])("uses the Codex user commit receipt to settle a rejected invoke ($committed, remote=$remote)", async ({ committed, remote }) => {
    const { applyInteractionEvent, __resetRunningAgentsForTests } = await import("../runningAgents");
    useStore.setState({ currentConversationId: "conv_codex" });
    if (remote) {
      const origin = { deviceId: "dev-b", deviceName: "PC" };
      const target = { tabId: "remote:dev-b:t1", agentId: "kimi-code", displayName: "Kimi Code",
        label: "Kimi Code #1", ...origin, generation: "gen-1" };
      applyInteractionEvent(
        { kind: "idle", tab_id: target.tabId, agent_id: target.agentId, excerpt: "", options: [] },
        origin, { generation: target.generation, accessMode: "control" },
      );
      useStore.setState({ agentTarget: target });
    }
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") {
        if (committed) {
          const user = useStore.getState().messages.find((message) => message.role === "user")!;
          useStore.getState().updateMessage(user.id, { rustMessageId: "confirmed-codex-message" });
        }
        throw new Error("codex_runtime:system_config_unverified");
      }
      return undefined;
    });
    const outcome = await runAgent({ userText: "retain this draft" });
    __resetRunningAgentsForTests();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "llm_chat")).toBe(true);
    expect(outcome).toBe(committed ? "started" : "failed");
    const messages = useStore.getState().messages;
    expect(messages.filter((message) => message.role === "user")).toHaveLength(committed ? 1 : 0);
    const persisted: Message[] = JSON.parse(localStorage.getItem("kaya")!).state.messages;
    expect(persisted.filter((message) => message.role === "user")).toHaveLength(committed ? 1 : 0);
    expect(messages.filter((message) => message.kind === "warning")).toHaveLength(committed ? 0 : 1);
    expect(useStore.getState().llmStreaming).toBe(committed);
  });

  // 2026-10-22(配置优化内联进设置页,review F3):inline 回合(设置页
  // 「分析配置」)的启动失败横幅**不进 Chat 可见消息流** —— 用户正站在
  // Settings 弹窗里,横幅落在 Chat 面板上等于把错误说给一个看不到它的人
  // 听。CHANGELOG 声称该回合的错误横幅也打 hiddenInChat,此前漏了
  // runAgent 侧这一条。
  it("inline 回合的启动失败横幅打 hiddenInChat(不进 Chat 可见流)", async () => {
    useStore.setState({ currentConversationId: "conv_inline", messages: [] });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") throw new Error("upstream 500");
      return undefined;
    });

    await runAgent({ userText: "分析配置", inlineOptimizeAgent: "kimi-code" });
    const last = await waitForMessage((m) => m.content?.includes("upstream 500"));

    expect(last?.content.startsWith("启动失败:")).toBe(true);
    expect(last?.hiddenInChat).toBe(true);
    const chatCall = invokeMock.mock.calls.find((call) => call[0] === "llm_chat");
    expect(chatCall?.[1]).toMatchObject({
      args: { inline_optimize_attempt_id: "attempt-mock-id" },
    });
    // 普通回合的同类横幅不受影响(不进 Chat 屏 = 用户就看不到错误)。
    useStore.setState({ messages: [] });
    await runAgent({ userText: "普通回合" });
    const plain = await waitForMessage((m) => m.content?.includes("upstream 500"));
    expect(plain?.hiddenInChat).toBeUndefined();
  });

  // 2026-08-18 review 缺陷 #6:llm_chat invoke 挂起(reject 未到)期间用户
  // 切了会话,错误文案无条件 pushMessage 会落入【新】会话 —— 旧 turn 的
  // 失败横幅不该出现在新会话里。契约:会话已切走时跳过 pushMessage,
  // 但 llmStreaming 仍须复位(全局标记,否则 Composer 永久禁掉)。
  it("llm_chat invoke 挂起期间切会话:错误 banner 不落入新会话", async () => {
    let rejectChat: (e: Error) => void = () => {};
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") {
        return new Promise((_r, rej) => {
          rejectChat = rej;
        });
      }
      return undefined;
    });
    useStore.setState({
      currentConversationId: "conv_pend",
      chatSessionId: "s_old",
      messages: [],
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    // fire-and-forget:此测试刻意不 await turn(见下方 catch 时序注释),
    // void 显式标记丢弃(noUnusedLocals 下不能留未用变量)。
    void runAgent({ userText: "挂起中" });
    // 等 runAgent 进入 await llm_chat 的挂起窗口
    await vi.waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("llm_chat", expect.anything()),
    );

    // 窗口内切会话
    useStore.getState().startNewChatSession();

    rejectChat(new Error("entitlement: session expired, please log in again"));
    // runAgent 会 await llmChat 链(2026-08-28 起返回可区分结局),但本
    // 测试刻意不 await turn —— 等 catch 实际跑完(setLLMStreaming(false)
    // 是 catch 内最先的同步动作),才能断言 banner 落点。等 streaming
    // 复位即代表 catch 已执行。
    await vi.waitFor(() => expect(useStore.getState().llmStreaming).toBe(false));

    const msgs = useStore.getState().messages;
    // 错误 banner 不得写入新会话
    expect(msgs.some((m) => m.content?.includes("登录已过期"))).toBe(false);
    // 但全局 streaming 标记必须复位
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it("Round-138: yunhou 模式下 use_builtin_chat 正面透传 true", async () => {
    // 与 snake_case 测试互补:内置模式必须发 use_builtin_chat: true,
    // Rust 侧才走 YunhouChatProvider(而不是空 key 打 deepseek 401)。
    useStore.setState({
      currentConversationId: "conv_y",
      chatSessionId: "s_y",
      llm: {
        ...useStore.getInitialState().llm,
        provider: "yunhou",
        // 残留自备 key 时代的旧值 —— 内置模式必须置空不上发
        // (wire 干净;若未来有人去掉三目,此断言会红)。
        apiKey: "sk-residual-legacy",
      },
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "builtin" });

    const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(chatCall).toBeDefined();
    const opts = (chatCall![1] as { args: { options: Record<string, unknown> } })
      .args.options;
    expect(opts.use_builtin_chat).toBe(true);
    // 残留 key 被置空不上发。
    expect(opts).not.toHaveProperty("api_key");
  });

  // Round-138 review round-1:原「/chat 401(普通错误路径)触发
  // auth_clear_chat_token_cache」测试已删除 —— 它 mock llm_chat invoke
  // throw「登录已过期…」,但生产上 provider 错误走 chat_finished 事件
  // 而非 invoke rejection,该路径不可达(测试锁的是死代码)。活路径
  // 由 llmEventListener.test.ts 的同名测试锁定。

  // Rust chat_access_token 新增三条 entitlement: 文本 —— 前端映射
  // 不得落入「请联系客服」兜底。跑 runAgent 注入 llm_chat 拒绝,
  // 断言 pushMessage 的文案。
  it("Round-138: entitlement 前缀错误映射 friendly 文案(3 条新路径)", async () => {
    // 不得落入「请联系客服」兜底。跑 runAgent 注入 llm_chat 拒绝,
    // 断言 pushMessage 的文案。
    const cases = [
      // 2026-08-04 review minor #7:NoEntry 走「entitlement: not logged in」
      // (auth_tauri.rs chat_access_token NoEntry 分支),不是死形状
      // 「keychain get refresh」(transient 才带 keychain 文本且无前缀)。
      {
        err: "entitlement: not logged in",
        want: "请先登录",
      },
      {
        err: "entitlement: session expired, please log in again",
        want: "登录已过期",
      },
      {
        err: "entitlement: session rotated, please retry",
        want: "会话已更新",
      },
    ];
    for (const { err, want } of cases) {
      useStore.setState({ messages: [], currentConversationId: "conv_x" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "llm_chat") throw new Error(err);
        return undefined;
      });

      await runAgent({ userText: "hi" });
      const last = await waitForMessage((m) => m.content?.includes(want));

      expect(last?.role).toBe("assistant");
      expect(last?.content).toContain(want);
      // 不应落入「请联系客服」兜底。
      expect(last?.content).not.toContain("联系客服");
    }
  });

  it("Round-138: entitlement 'subscription expired' → 订阅过期文案(不落入兜底)", async () => {
    useStore.setState({ messages: [], currentConversationId: "conv_sub" });
    useStore.getState().setShellConfig({ sessionId: "sid_sub" });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "llm_chat") throw new Error("entitlement: subscription expired, please renew");
      return undefined;
    });

    await runAgent({ userText: "hi" });
    const last = await waitForMessage((m) => m.content?.includes("订阅已过期"));

    expect(last?.role).toBe("assistant");
    expect(last?.content).toContain("订阅已过期");
    expect(last?.content).not.toContain("联系客服");
  });

  it("桌面 Chat 统一付费门: entitlement 'subscription required' 均引导续费并打开 Settings", async () => {
    const { useAuth } = await import("../auth");
    const cases = [
      {
        err: "entitlement: subscription required (feature=builtin_chat, plan=Trial, status=Expired)",
        want: "内置模型需要有效订阅",
        opensSettings: true,
      },
      {
        err: "entitlement: subscription required (feature=chat, plan=Trial, status=Expired)",
        want: "该功能需要有效订阅",
        opensSettings: true,
      },
      {
        err: "entitlement: subscription required",
        want: "该功能需要有效订阅",
        opensSettings: true,
      },
    ];
    for (const { err, want, opensSettings } of cases) {
      useStore.setState({ messages: [], currentConversationId: "conv_req" });
      useStore.getState().setShellConfig({ sessionId: "sid_req" });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "llm_chat") throw new Error(err);
        return undefined;
      });
      useAuth.setState({ requestSettingsOpen: false });

      await runAgent({ userText: "hi" });
      const last = await waitForMessage((m) => m.content?.includes(want));

      expect(last?.role).toBe("assistant");
      expect(last?.content).toContain(want);
      expect(last?.content).not.toContain("自有模型");
      expect(last?.content).not.toContain("联系客服");
      if (opensSettings) {
        await vi.waitFor(() =>
          expect(useAuth.getState().requestSettingsOpen).toBe(true),
        );
      } else {
        await new Promise((r) => setTimeout(r, 50));
        expect(useAuth.getState().requestSettingsOpen).toBe(false);
      }
    }
  });

  it("Round-138: 未知 entitlement reason → 兜底「未授权，请联系客服」", async () => {
    // 覆盖 ternary chain 的最终默认分支(不是 not logged in / subscription
    // expired / session expired / session rotated 任一)。
    useStore.setState({ messages: [], currentConversationId: "conv_unk" });
    useStore.getState().setShellConfig({ sessionId: "sid_unk" });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "llm_chat") throw new Error("entitlement: quota exceeded");
      return undefined;
    });

    await runAgent({ userText: "hi" });
    const last = await waitForMessage((m) => m.content?.includes("未授权"));

    expect(last?.role).toBe("assistant");
    expect(last?.content).toContain("未授权，请联系客服");
  });

  it("2026-08-04: keychain transient 错误 → 友好文案(非裸 OSStatus,不引导登录)", async () => {
    // Rust chat_access_token 对 Deny/锁定(keychain 临时故障,非 NoEntry)
    // 返回不带 entitlement: 前缀的 "keychain get refresh (transient): …"
    // (auth_tauri.rs)。此前落入 generic 分支渲染 "启动失败: …OSStatus…",
    // 对用户无意义。断言:友好文案 + 不引导打开 Settings(这不是登录问题)。
    useStore.setState({
      currentConversationId: "conv_kc",
      messages: [],
    });
    useStore.getState().setShellConfig({ sessionId: "sid_kc" });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "llm_chat")
        throw new Error(
          "keychain get refresh (transient): Platform secure storage failure: ...",
        );
      return undefined;
    });

    // 前置 reset:其他 entitlement 用例会把它翻 true,这里必须从 false 起
    // 断言「不引导打开 Settings」。
    const { useAuth } = await import("../auth");
    useAuth.setState({ requestSettingsOpen: false });

    await runAgent({ userText: "hi" });
    const last = await waitForMessage((m) => m.content?.includes("无法访问钥匙串"));

    expect(last?.role).toBe("assistant");
    expect(last?.content).toContain("无法访问钥匙串");
    expect(last?.content).not.toContain("启动失败:");
    // 不是登录问题:不引导打开 Settings(requestSettingsOpen 在 useAuth)。
    expect(useAuth.getState().requestSettingsOpen).toBe(false);
  });

  // W5(2026-08-25):keychain transient 文案平台化 —— Windows 的
  // Credential Manager 无「系统弹窗允许」概念,文案不能照抄 macOS 语义。
  describe("keychain transient 文案平台化(W5)", () => {
    describe("Windows 宿主", () => {
      stubHostPlatformEach("win32");

      it("文案指向凭据管理器,不提钥匙串弹窗", async () => {
        useStore.setState({
          currentConversationId: "conv_kc_win",
          messages: [],
        });
        useStore.getState().setShellConfig({ sessionId: "sid_kc_win" });
        invokeMock.mockImplementation(async (cmd: string) => {
          if (cmd === "llm_chat")
            throw new Error(
              "keychain get refresh (transient): Platform secure storage failure: ...",
            );
          return undefined;
        });

        await runAgent({ userText: "hi" });
        const last = await waitForMessage((m) => m.content?.includes("凭据管理器"));

        expect(last?.role).toBe("assistant");
        expect(last?.content).toContain("凭据管理器");
        expect(last?.content).not.toContain("钥匙串");
      });
    });

    describe("macOS 宿主", () => {
      stubHostPlatformEach("darwin");

      it("文案保持「无法访问钥匙串，请在系统弹窗中允许访问后再试」", async () => {
        useStore.setState({
          currentConversationId: "conv_kc_mac",
          messages: [],
        });
        useStore.getState().setShellConfig({ sessionId: "sid_kc_mac" });
        invokeMock.mockImplementation(async (cmd: string) => {
          if (cmd === "llm_chat")
            throw new Error(
              "keychain get refresh (transient): Platform secure storage failure: ...",
            );
          return undefined;
        });

        await runAgent({ userText: "hi" });
        const last = await waitForMessage((m) => m.content?.includes("无法访问钥匙串"));

        expect(last?.role).toBe("assistant");
        expect(last?.content).toBe("无法访问钥匙串，请在系统弹窗中允许访问后再试");
      });
    });
  });

  it("coerces string rejections", async () => {
    useStore.setState({ currentConversationId: "conv_x" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") throw "bare string error";
      return undefined;
    });

    await runAgent({ userText: "x" });
    const last = await waitForMessage((m) => m.content?.includes("bare string error"));
    expect(last?.content).toContain("bare string error");
  });

  it("coerces unknown rejections via JSON.stringify fallback", async () => {
    useStore.setState({ currentConversationId: "conv_x" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") throw { kind: "WireFormatError", line: 7 };
      return undefined;
    });

    await runAgent({ userText: "x" });
    const last = await waitForMessage((m) => m.content?.includes("WireFormatError"));
    expect(last?.content).toContain("WireFormatError");
  });

  it("coerces circular-reference rejections via String() fallback (llm.ts:162-167)", async () => {
    // JSON.stringify 对循环引用抛 TypeError → 走 `String(err)` 兜底。
    // 只断言"不崩 + 有诊断文本",不依赖具体格式。
    useStore.setState({ currentConversationId: "conv_x" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    const circular: Record<string, unknown> = {};
    circular.self = circular;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") throw circular;
      return undefined;
    });

    await runAgent({ userText: "x" });
    const last = await waitForMessage((m) => m.content?.startsWith("启动失败:"));
    expect(last?.content).toBeTruthy();
    // String(circular) === "[object Object]"
    expect(last?.content).toContain("[object Object]");
  });

  it("coerces empty-string rejection to the (unknown error) placeholder", async () => {
    // detail 为空字符串时,generic 分支的 `detail || "(unknown error)"`
    // 兜底(而不是渲染一个空白的「启动失败: 」)。
    useStore.setState({ currentConversationId: "conv_empty" });
    useStore.getState().setShellConfig({ sessionId: "sid_empty" });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "llm_chat") throw "";
      return undefined;
    });

    await runAgent({ userText: "x" });
    const last = await waitForMessage((m) => m.content?.startsWith("启动失败:"));
    expect(last?.content).toBe("启动失败: (unknown error)");
  });

  // 2026-09-07(review round-2 E2):「启动失败」banner 迁
  // chat:finishBanner.startFailed 前是硬编码中文,en 用户也看到中文。
  it("en locale:invoke rejection banner 走 finishBanner.startFailed", async () => {
    setTestLocale("en");
    useStore.setState({ currentConversationId: "conv_en" });
    useStore.getState().setShellConfig({ sessionId: "sid_en" });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "llm_chat") throw new Error("boom");
      return undefined;
    });

    await runAgent({ userText: "x" });
    const last = await waitForMessage((m) => m.content?.startsWith("Failed to start:"));
    expect(last?.content).toContain("boom");
    expect(last?.content).not.toContain("启动失败");
  });

  it("sets llmStreaming=true while a turn is in flight", async () => {
    useStore.setState({ currentConversationId: "conv_x" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    invokeMock.mockImplementation(async () => new Promise(() => {}));

    void runAgent({ userText: "stream" });

    expect(useStore.getState().llmStreaming).toBe(true);
  });

  it("sends llm_chat with snake_case payload (including chat_session_id + debug_capture)", async () => {
    useStore.setState({
      currentConversationId: "conv_x",
      chatSessionId: "s_a1b2c3d4",
      debugCapture: true,
      llm: {
        ...useStore.getInitialState().llm,
        // 自备 key 用户:显式切回 openai-compatible(v28 默认是 yunhou)
        provider: "openai-compatible",
        model: "deepseek-v4-flash",
        reasoningModel: "deepseek-v4-flash",
        thinking: true,
        apiKey: "sk-x",
        baseUrl: "https://api.deepseek.com/v1",
        maxContextMessages: 50,
      },
      scrubLevel: "balanced",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "payload shape" });

    const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(chatCall).toBeDefined();
    expect(chatCall![1]).toEqual({
      args: {
        conversation_id: "conv_x",
        user_text: "payload shape",
        visible_user_text: "payload shape",
        options: {
          model: "deepseek-v4-flash",
          reasoning_model: "deepseek-v4-flash",
          thinking_enabled: true,
          scrub_level: "balanced",
          // Round-60 (Phase 4): locale passes through to Rust ChatOptions
          // so the system prompt can match the user's UI language.
          locale: "zh-CN",
          // Round-138: use_builtin_chat 随 provider 透传(测试用
          // openai-compatible 配置 → false)
          use_builtin_chat: false,
          // 2026-08-05 Task 1: max_context_messages 随 useStore.llm
          // .maxContextMessages 透传(provider 无关的上下文窗口裁剪)。
          max_context_messages: 50,
          // 2026-09-22(Phase 1-d 快速决策层):decision_enabled 随
          // store.llm.decisionEnabled 透传(默认 true;Settings 开关)。
          decision_enabled: true,
          runtime: "codex",
        },
        // Round-3 新增两个字段 —— Rust agent loop 用 chat_session_id
        // 定位 debug 目录,debug_capture 决定要不要写盘。snake_case
        // 跟 `chat_args_rejects_camel_case_payload` cargo 测试是同一道
        // tripwire 的两端。
        chat_session_id: "s_a1b2c3d4",
        owner_view_id: expect.any(String),
        debug_capture: true,
        // 任务清单快照(task_list 只读工具的数据源)。本用例 store 里
        // tasks 为空 → 空数组透传。
        tasks: [],
        // v41(2026-09-02):定时任务快照(schedule_manage 工具的数据源)。
        // 本用例 store.schedules 为空 → 空数组透传。
        schedules: [],
        // 任务队列快照(task_queue 工具的数据源)。本用例 store.todoList
        // 为空(v50 起全量投影 AgentTodo)→ 空数组透传。
        queue_snapshot: [],
        // 2026-08-17: coding 模式总闸随 store.codingMode 透传(本用例
        // 默认 false → Rust 不注册 terminal_write)。
        coding_mode: false,
        // 2026-09-06(H1):host 自动回合标记 —— 普通用户回合恒 false。
        host_turn: false,
        // 2026-09-29(复审 #3):must_reply —— 普通用户回合恒 false。
        must_reply: false,
        // 2026-10-24(review 轮 4 阻塞项):本回合身份上行(Rust 原样挂到
        // 提案事件上回传)—— 前端据此把提案精确归位到产出它的回合。
        // 值 = setTurnContext 铸造的回合 id(本用例 mock 返回固定值)。
        turn_id: "turn-mock-1",
        source_event: {
          event_id: expect.any(String),
          observed_at: expect.any(String),
        },
      },
    });
    const userMessage = useStore.getState().messages.find(
      (message) => message.role === "user" && message.content === "payload shape",
    )!;
    const sourceEvent = (chatCall![1] as { args: { source_event: { event_id: string; observed_at: string } } }).args.source_event;
    expect(sourceEvent.event_id).toBe(userMessage.id);
    expect(sourceEvent.observed_at).toBe(new Date(userMessage.createdAt).toISOString());
  });

  it.each([true, false])("停止后收到的工作项入队回执只跟随原消息（已换会话=%s）", async (switched) => {
    useStore.setState({ currentConversationId: "conv_queued", chatSessionId: "original-session" });
    let reply!: () => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") {
        await new Promise<void>((resolve) => { reply = resolve; });
        return "coordination:queued_without_chat";
      }
    });
    const pending = runAgent({ userText: "追加到当前任务" });
    stopAgent();
    if (switched) useStore.getState().startNewChatSession();
    expect(useStore.getState().currentConversationId).toBe("");
    reply();
    expect(await pending).toBe("started");
    const latest = useStore.getState();
    expect(latest.messages.some((m) => m.content.includes("已排队"))).toBe(!switched);
    expect(latest.llmStreaming).toBe(false);
    expect(llmEventListenerMock.releaseTurnContext).not.toHaveBeenCalled();
  });

  it("工作项已入队而 Codex 未启动时保留单份消息并提示核对，禁止原稿重复派发", async () => {
    useStore.setState({ currentConversationId: "conv_queued" });
    invokeMock.mockImplementation(async (cmd) => cmd === "llm_chat" ? "coordination:queued_without_chat" : undefined);
    expect(await runAgent({ userText: "追加到当前任务" })).toBe("started");
    const state = useStore.getState();
    expect(state.llmStreaming).toBe(false);
    expect(state.messages.filter((message) => message.role === "user")).toHaveLength(1);
    expect(state.messages.at(-1)?.content).toContain("已排队");
    expect(state.messages.at(-1)?.action).toBeUndefined();
    expect(llmEventListenerMock.releaseTurnContext).toHaveBeenCalledWith("conv_queued");
  });

  it("duplicate source event settles the retry without waiting for chat_finished", async () => {
    useStore.setState({ currentConversationId: "conv_duplicate" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    invokeMock.mockImplementation(async (command) => {
      if (command === "llm_chat") return "coordination:duplicate";
      return undefined;
    });

    const outcome = await runAgent({ userText: "retry same event" });

    expect(outcome).toBe("started");
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(llmEventListenerMock.releaseTurnContext).toHaveBeenCalledWith(
      "conv_duplicate",
    );
    expect(llmEventListenerMock.abandonFailedTurnWindow).toHaveBeenCalledWith(
      "turn-mock-1",
    );
    expect(useStore.getState().messages.filter((message) => message.role === "system")).toEqual([]);
  });

  it("passes tasks snapshot (title/completed/in_progress/folder) from store to llm_chat", async () => {
    useStore.setState({
      currentConversationId: "conv_tasks",
      chatSessionId: "s_tasks",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_t" });
    // 2026-09-21 跨 Agent ToDoList(v50):folder 投影还原 —— 文件夹只
    // 投影名字(不传 id),未分组条目**不带 folder 键**。
    useStore.getState().addTasks(["买牛奶", "写报告"]);
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["交周报"], folderId);
    const first = useStore.getState().tasks[0]!;
    useStore.getState().toggleTask(first.id);
    // v36: in_progress 三态上 wire(snake_case)。
    const second = useStore.getState().tasks[1]!;
    useStore.getState().toggleTaskInProgress(second.id);

    await runAgent({ userText: "有哪些待办" });

    const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(chatCall).toBeDefined();
    const args = chatCall![1] as {
      args: { tasks: Array<Record<string, unknown>> };
    };
    // 快照只带 title/completed/in_progress(/folder)—— id / createdAt /
    // updatedAt / folderId 对 LLM 无意义,不上 wire;未分组条目不带
    // folder 键(toStrictEqual 锁死「键不存在」而非值为 undefined)。
    expect(args.args.tasks).toStrictEqual([
      { title: "买牛奶", completed: true, in_progress: false },
      { title: "写报告", completed: false, in_progress: true },
      { title: "交周报", completed: false, in_progress: false, folder: "工作" },
    ]);
  });

  it("passes schedules snapshot (id/prompt/kind/interval_minutes/daily_time/enabled/last_run_at/run_count/max_runs) from store to llm_chat", async () => {
    // v41(2026-09-02 schedule_manage):与 tasks 投影(:586 同款)不同,
    // schedules 必须带 id —— LLM 的 remove / set_enabled 按 id 引用。
    // 可选字段缺省 = undefined,wire 序列化时丢弃(对齐 Rust None)。
    useStore.setState({
      currentConversationId: "conv_sched",
      chatSessionId: "s_sched",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_sch" });
    useStore.getState().addSchedule({
      prompt: "每 5 分钟巡检终端",
      kind: "interval",
      intervalMinutes: 5,
      enabled: true,
      maxRuns: 10,
    });
    useStore.getState().addSchedule({
      prompt: "日报",
      kind: "daily",
      dailyTime: "09:00",
      enabled: false,
    });
    const [a, b] = useStore.getState().schedules;

    await runAgent({ userText: "有哪些定时任务" });

    const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(chatCall).toBeDefined();
    const args = chatCall![1] as {
      args: { schedules: Array<Record<string, unknown>> };
    };
    expect(args.args.schedules).toEqual([
      {
        id: a.id,
        prompt: "每 5 分钟巡检终端",
        kind: "interval",
        interval_minutes: 5,
        daily_time: undefined,
        enabled: true,
        last_run_at: undefined,
        run_count: undefined,
        max_runs: 10,
      },
      {
        id: b.id,
        prompt: "日报",
        kind: "daily",
        interval_minutes: undefined,
        daily_time: "09:00",
        enabled: false,
        // daily 任务 addSchedule 初始化 lastRunAt=createdAt(「从明天起
        // 生效」),投影原样透传。
        last_run_at: b.createdAt,
        run_count: undefined,
        max_runs: undefined,
      },
    ]);
  });

  it("pendingAgentTargetNote 存在时 prepend 到 llm_chat user_text 并消费清空;可见消息不含便签", async () => {
    const note = "[上下文提示] 用户已将目标 agent 从「old」(A)切换到「new」(B);…";
    useStore.setState({
      currentConversationId: "conv_note",
      pendingAgentTargetNote: note,
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "继续" });

    const call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const userText = (call![1] as { args: { user_text: string } }).args.user_text;
    // 精确拼接形状:便签原文 + "\n\n" 分隔 + 用户原文(照 llm.ts 的
    // outboundText 拼接,userText 是跑过 guard 的原文,此处无改写)。
    expect(userText).toBe(`${note}\n\n继续`);
    // 消费即清空
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();
    // 用户可见消息保持原文,不含便签
    const userMsg = useStore.getState().messages.find((m) => m.role === "user");
    expect(userMsg?.content).toBe("继续");
  });

  it("pendingAgentTargetNote 为 null 时 user_text 原样", async () => {
    useStore.setState({ currentConversationId: "conv_plain" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "plain" });

    const call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const userText = (call![1] as { args: { user_text: string } }).args.user_text;
    expect(userText).toBe("plain");
  });

  // 2026-09-15(远程访问 Phase 0-C 下沉):绑定前缀组装已下沉 kaya-core
  // (agent_binding.rs)—— agentTarget 存在时每回合传结构化 agent_target,
  // Rust 在 scrub 后拼前缀;user_text 不再含前缀文本。前缀输出由
  // agentBindingPrefix.test.ts ↔ Rust 单测的 golden 镜像锁定。
  it("agentTarget 存在时每回合传结构化 agent_target(snake_case 投影,user_text 不含前缀)", async () => {
    useStore.setState({
      currentConversationId: "conv_bound",
      agentTarget: {
        tabId: "p1",
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "kimi pane",
      },
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "把模式切成 auto" });

    const call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const args = (call![1] as { args: { user_text: string; agent_target?: unknown } }).args;
    // user_text 是跑过 guard 的原文,不含前缀(前缀由 Rust 拼)。
    expect(args.user_text).toBe("把模式切成 auto");
    // 绑定快照的 snake_case 投影(store camelCase → wire snake_case)。
    expect(args.agent_target).toEqual({
      tab_id: "p1",
      agent_id: "kimi-code",
      display_name: "Kimi Code",
      label: "kimi pane",
      recent_activity: undefined,
    });
    // 常驻(不消费):传 agent_target 后 store 绑定仍在。
    expect(useStore.getState().agentTarget?.agentId).toBe("kimi-code");
    // 用户可见消息保持原文,不含前缀
    const userMsg = useStore.getState().messages.find((m) => m.role === "user");
    expect(userMsg?.content).toBe("把模式切成 auto");
  });

  it("agent_target 与一次性切换便签并存:便签 prepend 进 user_text 并消费,agent_target 常驻", async () => {
    const note = "[上下文提示] 切换便签内容";
    useStore.setState({
      currentConversationId: "conv_both",
      pendingAgentTargetNote: note,
      agentTarget: {
        tabId: "p2",
        agentId: "claude-code",
        displayName: "Claude Code",
        label: "claude pane",
      },
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "继续" });

    const call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const args = (call![1] as { args: { user_text: string; agent_target?: { agent_id: string } } }).args;
    // 便签 prepend 形状不变(便签是前端一次性上下文,不随前缀下沉)。
    expect(args.user_text).toBe(`${note}\n\n继续`);
    expect(args.agent_target?.agent_id).toBe("claude-code");
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();
    expect(useStore.getState().agentTarget?.agentId).toBe("claude-code");
  });

  it("messageKind=host 的自动回合同样传 agent_target", async () => {
    useStore.setState({
      currentConversationId: "conv_host",
      agentTarget: {
        tabId: "p1",
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "kimi pane",
      },
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "[host] coding 模式:等待确认", messageKind: "host" });

    const call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const args = (call![1] as { args: { agent_target?: { agent_id: string } } }).args;
    expect(args.agent_target?.agent_id).toBe("kimi-code");
  });

  it("只读 Coding 汇报关闭 PTY 写工具且不消费当前 Agent 的绑定便签", async () => {
    const note = "[上下文提示] 用户刚切换到 Kimi";
    useStore.setState({
      currentConversationId: "conv_report",
      codingMode: true,
      scrubLevel: "balanced",
      pendingAgentTargetNote: note,
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "[host] 汇报所有 Agent 的当前状态", messageKind: "host", readOnlyReport: true });

    const call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const args = (call![1] as { args: { coding_mode: boolean; read_only_report?: boolean; user_text: string; agent_target?: unknown; options: { scrub_level: string } } }).args;
    expect(args.coding_mode).toBe(false);
    expect(args.read_only_report).toBe(true);
    expect(args.agent_target).toBeUndefined();
    expect(args.user_text).toBe("[host] 汇报所有 Agent 的当前状态");
    expect(useStore.getState().pendingAgentTargetNote).toBe(note);
    expect(useStore.getState().agentTarget?.agentId).toBe("kimi-code");
    expect(useStore.getState().codingMode).toBe(true);
    expect(args.options.scrub_level).toBe("aggressive");
    expect(useStore.getState().scrubLevel).toBe("balanced");
  });

  it.each(["llm_new_conversation", "llm_conv_busy"])("只读报告在 %s 预检期间失效后不再发 llm_chat", async (blockedCommand) => {
    let valid = true;
    let release!: (value: unknown) => void;
    let entered!: () => void;
    const started = new Promise<void>((resolve) => { entered = resolve; });
    useStore.setState({ currentConversationId: blockedCommand === "llm_conv_busy" ? "conv_report" : "" });
    invokeMock.mockImplementation(async (command) => {
      if (command === blockedCommand) {
        entered();
        return new Promise((resolve) => { release = resolve; });
      }
      return undefined;
    });
    const report = runAgent({ userText: "[host] 输出跟进", messageKind: "host", readOnlyReport: true, isReportCurrent: () => valid });
    await started;
    valid = false;
    release(blockedCommand === "llm_conv_busy" ? false : "conv_orphan");
    expect(await report).toBe("failed");
    expect(invokeMock.mock.calls.some((call) => call[0] === "llm_chat")).toBe(false);
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(useStore.getState().messages).toEqual([]);
  });

  // 2026-09-06(H1 修复):host 自动回合 ↔ IM 在途回合互斥。
  it("E51:用户回合把原文暂存进 lastSentText(未 scrub,重试时重新过 guard)", async () => {
    useStore.setState({ currentConversationId: "conv_stash" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "my key is AKIAIOSFODNN7EXAMPLE" });

    // 暂存的是**原文**(重试重新走 guard 管线);上屏/上 wire 的仍是
    // scrub 后文本(由既有 PII 用例锁定)。
    expect(useStore.getState().lastSentText).toBe(
      "my key is AKIAIOSFODNN7EXAMPLE",
    );
  });

  it("E51:host 自动回合清掉暂存(自动指令不是用户文本,不可重试)", async () => {
    useStore.setState({
      currentConversationId: "conv_stash_host",
      lastSentText: "用户上一条原文",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({
      userText: "[host] coding 模式:等待确认",
      messageKind: "host",
    });

    expect(useStore.getState().lastSentText).toBeNull();
  });

  it("E51:busy 早退不覆盖暂存(在途回合期间的重试点击是 no-op)", async () => {
    useStore.setState({
      currentConversationId: "conv_stash_busy",
      llmStreaming: true,
      lastSentText: "保留我",
    });

    const outcome = await runAgent({ userText: "不该覆盖" });

    expect(outcome).toBe("busy");
    expect(useStore.getState().lastSentText).toBe("保留我");
    useStore.getState().setLLMStreaming(false);
  });

  it("messageKind=host → args.host_turn=true;普通用户回合 → false", async () => {
    useStore.setState({ currentConversationId: "conv_ht" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "普通回合" });
    let call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect((call![1] as { args: { host_turn: boolean } }).args.host_turn).toBe(false);

    useStore.getState().setLLMStreaming(false);
    invokeMock.mockClear();
    await runAgent({ userText: "[host] 自动回合", messageKind: "host" });
    call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect((call![1] as { args: { host_turn: boolean } }).args.host_turn).toBe(true);
  });

  it("host 感知映射在首个 await 前快照，不随调用方数组改序", async () => {
    useStore.setState({ currentConversationId: "conv-perceive-map" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    let releaseBusy!: (value: boolean) => void;
    invokeMock.mockImplementation(async (command) => command === "llm_conv_busy"
      ? new Promise<boolean>((resolve) => { releaseBusy = resolve; }) : undefined);
    const ids = ["z-task", "0733ef50-8261-4723-8829-22c3f8321637"];
    const running = runAgent({ userText: "[host] 感知 task_ref_1", messageKind: "host", queueItemIds: ids });
    await vi.waitFor(() => expect(releaseBusy).toBeTypeOf("function"));
    ids.reverse(); ids.push("late-task"); releaseBusy(false);
    expect(await running).toBe("started");
    const payload = invokeMock.mock.calls.find((call) => call[0] === "llm_chat")![1] as {args: {queue_item_ids?: string[]}};
    expect(payload.args.queue_item_ids).toEqual(["z-task", "0733ef50-8261-4723-8829-22c3f8321637"]);
  });

  it("普通 runAgent 回合不会透传误带的感知映射", async () => {
    useStore.setState({ currentConversationId: "conv-perceive-map-user" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    await runAgent({ userText: "普通问题", queueItemIds: ["q_1"] });
    const payload = invokeMock.mock.calls.find((call) => call[0] === "llm_chat")![1] as {args: {queue_item_ids?: string[]}};
    expect(payload.args.queue_item_ids).toBeUndefined();
  });

  it("仅传入 Chat 明确选择的项目，活动终端不得改变目录", async () => {
    useStore.setState({ currentConversationId: "conv_mc" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    useStore.setState({
      terminal: {
        activeTabId: "t1",
        tabs: [
          {
            id: "t1",
            layout: { kind: "leaf", paneId: "p1" },
            panes: {
              p1: {
                id: "p1",
                sessionId: "",
                title: "zsh",
                cwd: "/repo/app",
                hasForeground: false,
                status: "alive",
                createdAt: 1,
              },
            },
            activePaneId: "p1",
            createdAt: 1,
          },
        ],
      },
    });

    const project = {project_id:"explicit",revision:"2",grant_revision:"3",canonical_root:"/repo/chat"};
    useStore.setState({chatWorkspace:project});
    await runAgent({ userText: "普通回合" });
    let call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(call?.[1]).toMatchObject({args:{chat_workspace:project}});
    useStore.setState({chatWorkspace:null});
    // 无活动 pane:undefined 不上 wire(序列化丢弃 → Rust None →
    // 回退 run_shell_cwd)。
    useStore.getState().setLLMStreaming(false);
    invokeMock.mockClear();
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
    await runAgent({ userText: "无 pane 回合" });
    call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(
      (call![1] as { args: { memory_cwd?: string } }).args.memory_cwd,
    ).toBeUndefined();
  });

  it("IM 镜像降噪 ①/②:host 回合 displayText→display_content、interactionNotice→interaction_notice;普通回合都不上 wire", async () => {
    useStore.setState({ currentConversationId: "conv_denoise" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    // host 回合:摘要与事件标记透传(display_content 是 guard 后文本)。
    await runAgent({
      userText: "[host] 完整机器指令",
      messageKind: "host",
      displayText: "kimi-code #1 在等待输入",
      interactionNotice: { tab_id: "tab-9", kind: "waiting" },
    });
    let call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const hostArgs = call![1] as {
      args: {
        display_content?: string;
        interaction_notice?: { tab_id: string; kind: string };
      };
    };
    expect(hostArgs.args.display_content).toBe("kimi-code #1 在等待输入");
    expect(hostArgs.args.interaction_notice).toEqual({ tab_id: "tab-9", kind: "waiting" });

    // 普通用户回合:两者都不上 wire(undefined,序列化丢弃 → Rust None)。
    useStore.getState().setLLMStreaming(false);
    invokeMock.mockClear();
    await runAgent({ userText: "普通回合" });
    call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const normalArgs = call![1] as {
      args: { display_content?: string; interaction_notice?: unknown };
    };
    expect(normalArgs.args.display_content).toBeUndefined();
    expect(normalArgs.args.interaction_notice).toBeUndefined();
  });

  it("llm_chat 返回 host_turn_skipped: → 静默跳过 + 撤回乐观 banner(resolve busy,复位 streaming,不进 chat 不 toast)", async () => {
    const { toastErrorMock, toastWarningMock } = await import("../../test/setup");
    toastErrorMock.mockClear();
    toastWarningMock.mockClear();
    // 前面 entitlement 用例会把 requestSettingsOpen 翻 true,显式复位再断言。
    useAuth.setState({ requestSettingsOpen: false });
    useStore.setState({ currentConversationId: "conv_skip" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });
    // Rust 侧 Err 是裸字符串(Result<T, String>),与 entitlement 契约同形。
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") {
        throw "host_turn_skipped: conversation conv_skip has an in-flight IM turn";
      }
      return undefined;
    });

    const selfInducedEdges: boolean[] = [];
    const unsubSelfInduced = useStore.subscribe((s, prev) => {
      if (prev.llmStreaming && !s.llmStreaming) {
        selfInducedEdges.push(isSelfInducedStreamingReset());
      }
    });
    const outcome = await runAgent({
      userText: "[host] coding 模式:等待确认",
      messageKind: "host",
    });
    unsubSelfInduced();

    expect(outcome).toBe("busy");
    // 入口置位的 llmStreaming 必须复位,否则 Composer 永久禁用。
    expect(useStore.getState().llmStreaming).toBe(false);
    // 2026-10-23 review round-8 阻塞 1:起跑失败的自检复位必须**打标**
    // (见 src/lib/streamingReset.ts)—— 否则 controlGrants 的 deferred
    // resume 会把这条自造沿当成回合结束,多条待办互相点火烧光重试预算。
    expect(selfInducedEdges).toEqual([true]);
    // review round-4 I-1:乐观上屏的 user banner 一并撤回 —— 留着就是
    // 「正在让 AI 继续…」的假承诺;错误 banner 本就不进 chat。
    expect(useStore.getState().messages).toHaveLength(0);
    // 不 toast、不引导打开 Settings。
    expect(toastErrorMock).not.toHaveBeenCalled();
    expect(toastWarningMock).not.toHaveBeenCalled();
    expect(useAuth.getState().requestSettingsOpen).toBe(false);
  });

  // 2026-08-28(最近状态锚点)+ 2026-09-15(Phase 0-C):agentTarget 非空
  // 且该 tab 有 watcher 最近状态记录时,agent_target 携带
  // recent_activity { kind, at_ms } 原始快照,状态句由 Rust 渲染。
  it("agent_target 附最近状态锚点(有 activity 记录时透传 kind + at_ms)", async () => {
    __resetAgentActivityForTests();
    recordAgentActivity("p1", "waiting");
    useStore.setState({
      currentConversationId: "conv_act",
      agentTarget: {
        tabId: "p1",
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "kimi pane",
      },
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "继续" });

    const call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const args = (call![1] as {
      args: { agent_target?: { recent_activity?: { kind: string; at_ms: number } } };
    }).args;
    // kind 原样透传;at_ms 是记录时的时间戳(刚记录,≈ Date.now())。
    expect(args.agent_target?.recent_activity?.kind).toBe("waiting");
    expect(typeof args.agent_target?.recent_activity?.at_ms).toBe("number");
    // 用户可见消息保持原文,不含状态句
    const userMsg = useStore.getState().messages.find((m) => m.role === "user");
    expect(userMsg?.content).toBe("继续");
    __resetAgentActivityForTests();
  });

  it("agent_target 无 activity 记录时不带 recent_activity", async () => {
    __resetAgentActivityForTests();
    useStore.setState({
      currentConversationId: "conv_noact",
      agentTarget: {
        tabId: "p-noact",
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "kimi pane",
      },
    });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "继续" });

    const call = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const args = (call![1] as {
      args: { agent_target?: { recent_activity?: unknown } };
    }).args;
    expect(args.agent_target?.recent_activity).toBeUndefined();
  });

  // ─── review round-4 I-1:host 回合 IM 在途预检 + TOCTOU 撤回 ─────────
  // 修复前:Rust host_turn 互斥拦在 llm_chat invoke 时,而乐观 banner 与
  // audit user-input 在 invoke 前已落 —— schedules 每 60s tick 重试,IM
  // 长回合期间用户看到一屏「定时任务触发」假 banner + audit 幽灵。
  // 预检(llm_conv_busy,fail-open)把常见路径压成零副作用;毫秒级
  // TOCTOU 窗口由 host_turn_skipped catch 里的撤回兜底。
  describe("host 回合 IM 在途预检(review round-4 I-1)", () => {
    it("llm_conv_busy = true → 静默 busy:不 push banner / 不记 audit / 不发 llm_chat", async () => {
      useStore.setState({ currentConversationId: "conv_busy1" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      const captured: { kind: string }[] = [];
      setAuditAppendFn(async (_sid, event) => {
        captured.push(event as { kind: string });
      });
      invokeMock.mockImplementation(async (cmd) =>
        cmd === "llm_conv_busy" ? true : undefined,
      );

      const outcome = await runAgent({
        userText: "[host] 定时任务触发",
        messageKind: "host",
      });

      expect(outcome).toBe("busy");
      expect(useStore.getState().llmStreaming).toBe(false);
      expect(useStore.getState().messages).toHaveLength(0);
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(false);
      // recordEvent 走 queueMicrotask —— flush 后仍无 user-input。
      await new Promise((r) => setTimeout(r, 20));
      expect(captured.some((e) => e.kind === "user-input")).toBe(false);
      setAuditAppendFn(null);
    });

    it("llm_conv_busy 查询失败 → fail-open 照常开火(与 codingMode 预检同一契约)", async () => {
      useStore.setState({ currentConversationId: "conv_busy2" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_conv_busy") throw new Error("ipc down");
        return undefined;
      });

      const outcome = await runAgent({ userText: "[host] x", messageKind: "host" });

      expect(outcome).toBe("started");
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(true);
      expect(useStore.getState().messages.some((m) => m.role === "user")).toBe(true);
    });

    it("新会话(无预存 conversationId)不预检 —— 新 conv 不可能有在途 IM 回合", async () => {
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      invokeMock.mockImplementation(async (cmd) =>
        cmd === "llm_new_conversation" ? "conv_fresh1" : undefined,
      );

      const outcome = await runAgent({ userText: "[host] x", messageKind: "host" });

      expect(outcome).toBe("started");
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_conv_busy")).toBe(false);
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(true);
    });

    it("普通用户回合(messageKind 缺省)不预检", async () => {
      useStore.setState({ currentConversationId: "conv_u1" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });

      const outcome = await runAgent({ userText: "hello" });

      expect(outcome).toBe("started");
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_conv_busy")).toBe(false);
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(true);
    });

    it("预检 await 窗口内被 stopAgent 废弃 → failed,不写消息不发 llm_chat(代际闸)", async () => {
      useStore.setState({ currentConversationId: "conv_g1" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      let resolveBusy!: (v: boolean) => void;
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_conv_busy") {
          return new Promise<boolean>((r) => {
            resolveBusy = r;
          });
        }
        return undefined;
      });

      const p = runAgent({ userText: "[host] x", messageKind: "host" });
      stopAgent();
      stopAgent();
      expect(useStore.getState().currentConversationId).toBe("conv_g1");
      expect(useStore.getState().messages.filter((message) => message.kind === "info")).toHaveLength(1);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "llm_abort")).toEqual([]);
      resolveBusy(false);
      const outcome = await p;

      expect(outcome).toBe("failed");
      // E23(2026-09-18):stopAgent 会推一条 kind=info 的「已停止本次回复」
      // 取消反馈 banner —— 这是唯一允许的新消息;被废弃 turn 自身不得
      // 写入任何内容(无用户消息、无乐观 banner)。
      const leftover = useStore
        .getState()
        .messages.filter((m) => m.kind !== "info");
      expect(leftover).toHaveLength(0);
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(false);
    });

    it("host_turn_skipped 撤回连带截断提示(超长 host 文本先截断再被跳过)", async () => {
      useStore.setState({ currentConversationId: "conv_skip_long" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_conv_busy") return false;
        if (cmd === "llm_chat") {
          throw "host_turn_skipped: conversation conv_skip_long has an in-flight IM turn";
        }
        return undefined;
      });

      const outcome = await runAgent({
        userText: `[host] ${"长".repeat(40_000)}`, // 120KB → 触发 32KiB 截断 + 提示条
        messageKind: "host",
      });

      expect(outcome).toBe("busy");
      // 乐观 banner 与截断提示一并撤回,消息流不留痕。
      expect(useStore.getState().messages).toHaveLength(0);
    }, 15_000);

    // 2026-10-24(review 阻塞项):回合从未真正开始 → 废弃它登记的回合窗口。
    //
    // 否则同会话后续的 IM / 聊天提案会被误判成「那次 inline 回合的产物」
    // → 归位设置页 + hiddenInChat → 提案从 Chat 消失(违反 I2:聊天入口的
    // 提案必须可见)。
    it("host_turn_skipped(回合从未开始)→ 废弃该回合窗口(按回合身份精确作废)", async () => {
      useStore.setState({ currentConversationId: "conv_abandon" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_conv_busy") return false;
        if (cmd === "llm_chat") {
          throw "host_turn_skipped: conversation conv_abandon has an in-flight IM turn";
        }
        return undefined;
      });

      const outcome = await runAgent({
        userText: "分析配置",
        inlineOptimizeAgent: "kimi-code",
      });
      expect(outcome).toBe("busy");

      // 废弃的定位键 = 该回合自己的身份(setTurnContext 返回的 turnId)
      // —— 精确作废,绝不误伤同会话 / 同毫秒的其它回合窗口。
      const turnCtx = vi.mocked(llmEventListenerMock.setTurnContext).mock
        .calls[0];
      expect(turnCtx).toBeDefined();
      expect(
        llmEventListenerMock.abandonFailedTurnWindow,
      ).toHaveBeenCalledTimes(1);
      expect(llmEventListenerMock.abandonFailedTurnWindow).toHaveBeenCalledWith(
        "turn-mock-1",
      );
    });
  });

  // ─── review round-5 I-1/I-2:代际闸的所有权纪律 ─────────────────────
  // I-1:预检/invoke 的 await 窗口内 stopAgent 会自行复位 streaming
  // (本分支要求 conv 非空,stopAgent 的 if (conversationId) 守卫必过),
  // 此后新回合(如 其他收尾回调 的 microtask,快于旧回合的
  // IPC 返回)重新置位;旧回合若在代际闸里再复位一次,就把新回合的
  // 流式标记抹掉(回合在途但 Composer 解锁 / ⏹ 隐藏)。复位必须由
  // streamingTicket 票据门控:票据易手 = 标记已归新回合,旧回合不得碰。
  // I-2:host_turn_skipped 撤回还要释放 listener 的 turn 上下文
  // (releaseTurnContext,回自然态),否则同 conv 的在途 IM 回合事件
  // 以 active-turn 态穿滤网,审计落进桌面会话;但代际已变时上下文
  // 归新回合,绝不能动。
  describe("代际闸的流式标记/上下文所有权(review round-5 I-1/I-2)", () => {
    it("预检窗口内 stopAgent + 新回合已领票 → 旧回合代际闸不误杀新回合的流式标记", async () => {
      useStore.setState({ currentConversationId: "conv_tk1" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      let resolveBusy!: (v: boolean) => void;
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_conv_busy") {
          return new Promise<boolean>((r) => {
            resolveBusy = r;
          });
        }
        if (cmd === "llm_new_conversation") return "conv_tk1_new";
        return undefined;
      });

      const p1 = runAgent({ userText: "[host] x", messageKind: "host" });
      // conv 非空路径无前置 await,llm_conv_busy 同步发出。
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_conv_busy")).toBe(true);
      stopAgent(); // conv 非空 → 复位 streaming + 递增代际 + 清空 conv id

      // 新回合(现实中 stopAgent 的 其他收尾回调 microtask
      // 可比旧回合的 IPC 返回先跑;测试显式串行同一时序)。
      const o2 = await runAgent({ userText: "用户新消息" });
      expect(o2).toBe("started");
      expect(useStore.getState().llmStreaming).toBe(true);

      resolveBusy(false);
      const o1 = await p1;
      expect(o1).toBe("failed");
      // 修复前:旧回合的「幂等保险」把新回合的标记抹掉。
      expect(useStore.getState().llmStreaming).toBe(true);
    });

    it("预检 busy 分支:await 窗口内标记被外部复位且新回合已领票 → 不误杀(I-1 补齐)", async () => {
      useStore.setState({ currentConversationId: "conv_tk3" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      let resolveBusy!: (v: boolean) => void;
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_conv_busy") {
          return new Promise<boolean>((r) => {
            resolveBusy = r;
          });
        }
        return undefined;
      });

      const p1 = runAgent({ userText: "[host] x", messageKind: "host" });
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_conv_busy")).toBe(true);
      // 窗口内 streaming 被外部复位(现实来源:同 conv IM 回合的
      // chat_finished 在自然态无条件 setLLMStreaming(false),
      // llmEventListener.ts:876),新回合随即领票置位。
      useStore.getState().setLLMStreaming(false);
      const o2 = await runAgent({ userText: "用户新消息" });
      expect(o2).toBe("started");
      expect(useStore.getState().llmStreaming).toBe(true);

      resolveBusy(true);
      const o1 = await p1;
      expect(o1).toBe("busy");
      // 预检 busy 出口的复位同样必须票据门控。
      expect(useStore.getState().llmStreaming).toBe(true);
    });

    it("代际闸兜底:stopAgent 因 conv id 已空跳过复位时,旧回合(票据未易手)自行复位 streaming", async () => {
      useStore.setState({ currentConversationId: "conv_tk2" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      let resolveBusy!: (v: boolean) => void;
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_conv_busy") {
          return new Promise<boolean>((r) => {
            resolveBusy = r;
          });
        }
        return undefined;
      });

      const p = runAgent({ userText: "[host] x", messageKind: "host" });
      // 奇异时序:先直接清会话(未经 stopAgent,代际不变),再 stopAgent
      // —— 后者看到空 conv 跳过 streaming 复位,但代际已递增。
      useStore.getState().startNewChatSession();
      stopAgent();
      resolveBusy(false);
      const outcome = await p;

      expect(outcome).toBe("failed");
      // 票据未易手(无新回合),旧回合的兜底复位必须生效,否则
      // streaming 永久卡 true(Composer 死)。
      expect(useStore.getState().llmStreaming).toBe(false);
    });

    it("host_turn_skipped 撤回释放 turn 上下文(releaseTurnContext 带本 conv id)", async () => {
      useStore.setState({ currentConversationId: "conv_rel1" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_conv_busy") return false;
        if (cmd === "llm_chat") {
          throw "host_turn_skipped: conversation conv_rel1 has an in-flight IM turn";
        }
        return undefined;
      });

      const outcome = await runAgent({ userText: "[host] x", messageKind: "host" });

      expect(outcome).toBe("busy");
      expect(llmEventListenerMock.releaseTurnContext).toHaveBeenCalledWith(
        "conv_rel1",
      );
    });

    it("invoke 窗口内被 stopAgent 废弃 → 撤回不释放上下文(归新回合)且不误杀其流式标记", async () => {
      useStore.setState({ currentConversationId: "conv_rel2" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      let rejectOldChat!: (e: unknown) => void;
      invokeMock.mockImplementation(async (cmd, payload) => {
        if (cmd === "llm_conv_busy") return false;
        if (cmd === "llm_chat") {
          const conv = (payload as { args: { conversation_id: string } }).args
            .conversation_id;
          if (conv === "conv_rel2") {
            return new Promise((_res, rej) => {
              rejectOldChat = rej;
            });
          }
          return undefined; // 新回合即刻 resolve("started")
        }
        if (cmd === "llm_new_conversation") return "conv_rel2_new";
        return undefined;
      });

      const p1 = runAgent({ userText: "[host] x", messageKind: "host" });
      // 等旧回合的 llm_chat 真的在途(pre-check 的 busy=false 即刻
      // resolve,llm_chat 在微任务后发出)。
      await vi.waitFor(() =>
        expect(
          invokeMock.mock.calls.some((c) => c[0] === "llm_chat"),
        ).toBe(true),
      );
      stopAgent();
      const o2 = await runAgent({ userText: "用户新消息" });
      expect(o2).toBe("started");
      expect(useStore.getState().llmStreaming).toBe(true);

      rejectOldChat(
        "host_turn_skipped: conversation conv_rel2 has an in-flight IM turn",
      );
      const o1 = await p1;
      expect(o1).toBe("busy");
      // 代际已变:turn 上下文归新回合,撤回绝不能碰;
      expect(llmEventListenerMock.releaseTurnContext).not.toHaveBeenCalled();
      // 流式标记同理(票据已易手)。
      expect(useStore.getState().llmStreaming).toBe(true);
    });
  });

  // ─── v2.3.3 review R2:llmNewConversation(pre-conv)窗口的票据门控 ──────
  // stopAgent(R1 起)在 conv id 为空(runAgent 卡在 await
  // llmNewConversation 窗口)时走 pre-conv 分支:同步复位 streaming +
  // 递增代际(不 abort)。此后用户立刻再发 → 新回合领票置位;旧回合的
  // deferred 才 resolve 命中代际闸 —— 无票据守卫的兜底复位会误杀新回合
  // 的流式标记(回合在途但 Composer 解锁 / ⏹ 隐藏)。票据未易手时兜底
  // 复位必须保留(stopAgent 已复位过的奇异时序不留卡死)。
  describe("pre-conversation 窗口的票据门控(v2.3.3 review R2)", () => {
    it("stopAgent(pre-conv 分支)后新回合已领票 → 旧 turn 代际闸不得复位新回合的流式标记", async () => {
      useStore.setState({ currentConversationId: "" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      let newConvCalls = 0;
      let resolveOrphan!: (v: string) => void;
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_new_conversation") {
          newConvCalls += 1;
          // 首次(turn#1)挂起;再发(turn#2)即时 resolve,正常走完前置。
          if (newConvCalls === 1) {
            return new Promise<string>((r) => {
              resolveOrphan = r;
            });
          }
          return "conv_second";
        }
        return undefined;
      });

      const p1 = runAgent({ userText: "第一条" });
      // 等 turn#1 进入 await llmNewConversation 窗口(streaming=true,票 1)。
      await vi.waitFor(() =>
        expect(invokeMock).toHaveBeenCalledWith("llm_new_conversation", undefined),
      );

      // conv id 为空 → pre-conv 分支:复位 streaming + 递增代际(不 abort)。
      stopAgent();
      expect(useStore.getState().llmStreaming).toBe(false);

      // 用户立刻再发:turn#2 领票 2 并置位 streaming。
      const o2 = await runAgent({ userText: "第二条" });
      expect(o2).toBe("started");
      expect(useStore.getState().llmStreaming).toBe(true);

      // turn#1 的 deferred 此刻才 resolve → 命中代际闸。
      resolveOrphan("conv_orphan_1");
      const o1 = await p1;
      expect(o1).toBe("failed");
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "llm_abort")).toEqual([]);
      // 修复前:旧 turn 的兜底复位把 turn#2 的流式标记抹掉。
      expect(useStore.getState().llmStreaming).toBe(true);
    });

    it("pre-conv 窗口 stopAgent 后无新回合(票据未易手)→ 代际闸兜底复位 streaming 必须保留", async () => {
      useStore.setState({ currentConversationId: "" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      let resolveOrphan!: (v: string) => void;
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_new_conversation") {
          return new Promise<string>((r) => {
            resolveOrphan = r;
          });
        }
        return undefined;
      });

      const p1 = runAgent({ userText: "唯一一条" });
      await vi.waitFor(() =>
        expect(invokeMock).toHaveBeenCalledWith("llm_new_conversation", undefined),
      );
      stopAgent(); // pre-conv 分支:已复位 streaming + 递增代际。
      resolveOrphan("conv_orphan_2");
      const o1 = await p1;

      expect(o1).toBe("failed");
      // 票据未易手(无新回合):stopAgent 虽已复位过,旧 turn 的兜底复位
      // 仍是唯一保险 —— 不得测丢,否则奇异时序 streaming 永久卡 true。
      expect(useStore.getState().llmStreaming).toBe(false);
      expect(
        invokeMock.mock.calls.some(
          (c) =>
            c[0] === "llm_abort" &&
            (c[1] as { args: { conversation_id: string } }).args
              .conversation_id === "conv_orphan_2",
        ),
      ).toBe(false);
    });
  });

  // ─── v2.3.3 review R3:llmChat invoke reject 路径的票据门控 ────────────
  // invoke 挂起窗口内 stopAgent(conv 非空)复位 streaming + 递增代际 +
  // 清 conv id;用户立刻再发 → 新回合领票置位。旧 turn 迟到的
  // entitlement/keychain/generic rejection 若裸复位 streaming,会把在跑
  // 的新回合标记抹掉(Composer 解锁 / ⏹ 隐藏)。复位全部票据门控
  // (llm.ts R3,同 R2-4 的 resolve 路径一族)。
  describe("invoke reject 路径的票据门控(v2.3.3 review R3)", () => {
    it("invoke 挂起窗口内 stopAgent + 新回合已领票 → 旧 turn 的 entitlement reject 不得复位新回合的流式标记", async () => {
      useStore.setState({ currentConversationId: "conv_rej1" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      let rejectOldChat!: (e: unknown) => void;
      invokeMock.mockImplementation(async (cmd, payload) => {
        if (cmd === "llm_chat") {
          const conv = (payload as { args: { conversation_id: string } }).args
            .conversation_id;
          if (conv === "conv_rej1") {
            return new Promise((_res, rej) => {
              rejectOldChat = rej;
            });
          }
          return undefined; // 新回合(conv_rej2)的 invoke 即刻 resolve
        }
        if (cmd === "llm_new_conversation") return "conv_rej2";
        return undefined;
      });

      const p1 = runAgent({ userText: "第一条" });
      // 等 turn#1 的 llm_chat 真的挂在途(conv 非空路径无前置 await)。
      await vi.waitFor(() =>
        expect(
          invokeMock.mock.calls.some(
            (c) =>
              c[0] === "llm_chat" &&
              (c[1] as { args: { conversation_id: string } }).args
                .conversation_id === "conv_rej1",
          ),
        ).toBe(true),
      );
      stopAgent(); // conv 非空 → abort + 复位 streaming + 递增代际 + 清 conv id
      expect(useStore.getState().llmStreaming).toBe(false);

      // 用户立刻再发:turn#2 新建会话、领票 2、streaming 置位,正常 "started"。
      const o2 = await runAgent({ userText: "第二条" });
      expect(o2).toBe("started");
      expect(useStore.getState().currentConversationId).toBe("conv_rej2");
      expect(useStore.getState().llmStreaming).toBe(true);

      // turn#1 的 invoke 迟到拒绝(entitlement: session rotated = 临时错误,
      // 重试即可):复位必须被票据门挡下。
      rejectOldChat(new Error("entitlement: session rotated, please retry"));
      const o1 = await p1;
      expect(o1).toBe("failed");
      // 修复前:旧 turn 的裸复位把 turn#2 的流式标记抹掉。
      expect(useStore.getState().llmStreaming).toBe(true);
      // banner 仍落在本会话(session rotated 不重拉 Settings,文案非兜底)。
      const last = useStore.getState().messages.at(-1);
      expect(last?.role).toBe("assistant");
      expect(last?.content).toContain("会话已更新");
      expect(last?.content).not.toContain("联系客服");
      expect(useAuth.getState().requestSettingsOpen).toBe(false);
    });
  });

  // review round-6 M-1(meta-review 实证):releaseTurnContext 在 round-5 只挂
  // 代际门,与同行的 streaming 票据门不对称 —— 票据易手而代际不变(全程无
  // stopAgent)的路径存在:H1 的 llm_chat invoke 在途期间,同 conv IM 回合的
  // chat_finished 无条件复位 streaming(llmEventListener.ts:876)并清
  // currentTurn,其他收尾回调 microtask / 用户秒发即可让 H2 同
  // conv 领票起步(setTurnContext 覆盖 currentTurn);H1 的 host_turn_skipped
  // 迟到拒绝此刻才到,代际未变 → releaseTurnContext 会把 H2 的
  // currentTurn 置 null,H2 整轮 assistant-turn / tool-call / reasoning
  // 审计因 if (currentTurn) 守卫静默缺失。修:release 与 streaming 复位
  // 同享票据门(票据易手 ⟹ 新回合已 setTurnContext 覆盖,跳过恒安全)。
  describe("票据门控的撤回上下文(review round-6 M-1)", () => {
    it("票据易手(无 stopAgent,代际不变)→ 旧回合迟到撤回不释放新回合的 turn 上下文", async () => {
      useStore.setState({ currentConversationId: "conv_rel3" });
      useStore.getState().setShellConfig({ sessionId: "sid_1" });
      let rejectOldChat!: (e: unknown) => void;
      invokeMock.mockImplementation(async (cmd, payload) => {
        if (cmd === "llm_conv_busy") return false;
        if (cmd === "llm_chat") {
          const args = (
            payload as { args: { conversation_id: string; user_text: string } }
          ).args;
          if (args.user_text === "[host] x") {
            return new Promise((_res, rej) => {
              rejectOldChat = rej;
            });
          }
          return undefined; // H2 即刻 resolve("started")
        }
        return undefined;
      });

      const p1 = runAgent({ userText: "[host] x", messageKind: "host" });
      // 等 H1 的 llm_chat 真的在途(pre-check busy=false 即刻 resolve)。
      await vi.waitFor(() =>
        expect(
          invokeMock.mock.calls.some((c) => c[0] === "llm_chat"),
        ).toBe(true),
      );
      // 同 conv IM 回合的 chat_finished 先到(invoke 响应与 event 是两条
      // 通道,乱序可能):无条件复位 streaming;H2 随即同 conv 起步(现实
      // 触发:chat_finished 收尾的 其他收尾回调 microtask,或
      // 用户秒发)—— 入口闸已通过,领票 N+1。
      useStore.getState().setLLMStreaming(false);
      const o2 = await runAgent({ userText: "用户新消息" });
      expect(o2).toBe("started");
      expect(useStore.getState().llmStreaming).toBe(true);

      // H1 的拒绝此刻才到:代际未变(全程无 stopAgent)但票据已易手。
      rejectOldChat(
        "host_turn_skipped: conversation conv_rel3 has an in-flight IM turn",
      );
      const o1 = await p1;
      expect(o1).toBe("busy");
      // 修复前:releaseTurnContext 只挂代际门 → 误释 H2 的 currentTurn。
      expect(llmEventListenerMock.releaseTurnContext).not.toHaveBeenCalled();
      // 流式标记同理(round-5 已票据门控,双断言防回归)。
      expect(useStore.getState().llmStreaming).toBe(true);
    });
  });
});

describe("登录变化撤销历史重试快照 (G4)", () => {
  const image = { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 };
  const account = (userId: string) => ({
    user_id: userId,
    provider: "wechat" as const,
    nickname: null,
    email: null,
    status: "active" as const,
    plan: "monthly" as const,
    has_access: true,
    subscription_expires_at: null,
    trial_started_at: null,
    trial_expires_at: null,
    verified_at: "2026-12-01T00:00:00Z",
  });
  const seedRetry = () => {
    useStore.setState({
      messages: [{
        id: "m-retry",
        role: "system",
        kind: "error",
        content: "失败",
        action: "retry",
        retryText: "A 的原文",
        retryImages: [image],
        retryHadImages: true,
        createdAt: 1,
      }],
      lastSentText: "A 的原文",
    });
    setLastSentImages([image]);
  };
  const expectCleared = async () => {
    const { getLastSentImages } = await import("../llm");
    const message = useStore.getState().messages[0];
    expect(message.action).toBeUndefined();
    expect(message.retryText).toBeUndefined();
    expect(message.retryImages).toBeUndefined();
    expect(message.retryHadImages).toBeUndefined();
    expect(useStore.getState().lastSentText).toBeNull();
    expect(getLastSentImages()).toBeNull();
  };

  beforeEach(() => {
    useAuth.setState({ snapshot: account("user-a") });
    seedRetry();
  });

  it("A→B 换号后旧错误横幅的重试动作与图片快照全部撤销", async () => {
    useAuth.setState({ snapshot: account("user-b") });
    await expectCleared();
  });

  it("A→登出→A 重新登录同样撤销旧重试动作与图片快照", async () => {
    useAuth.setState({ snapshot: null });
    await expectCleared();
    seedRetry();
    useAuth.setState({ snapshot: account("user-a") });
    await expectCleared();
  });
});

describe("stopAgent", () => {
  it("派发后只停止精确回合，即使恢复票无法读取", async () => {
    useStore.setState({ currentConversationId: "conv_to_abort" });
    let resolveChat!: () => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") {
        await new Promise<void>((resolve) => { resolveChat = resolve; });
      }
    });

    const running = runAgent({ userText: "已派发" });
    const chat = invokeMock.mock.calls.find(([cmd]) => cmd === "llm_chat")?.[1] as {
      args: { conversation_id: string; turn_id: string };
    };
    expect(chat.args.turn_id).toEqual(expect.any(String));
    sessionStorage.removeItem("kaya.turn.ticket");
    stopAgent();
    resolveChat();
    await running;

    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "llm_abort")).toEqual([
      ["llm_abort", { args: { conversation_id: "conv_to_abort", turn_id: chat.args.turn_id } }],
    ]);
  });

  it("悬空 Codex 模型选择零建会话、零 Chat IPC", async () => {
    useStore.setState({ activeModelId: "p_deleted0:gone", });
    invokeMock.mockImplementation(async (cmd) => cmd === "llm_new_conversation" ? "never-allocated" : undefined);

    await expect(runAgent({ userText: "hello" })).resolves.toBe("failed");
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "llm_new_conversation" || cmd === "llm_chat")).toEqual([]);
  });

  it("sets llmStreaming=false", () => {
    useStore.setState({
      currentConversationId: "conv_to_abort",
      llmStreaming: true,
    });

    stopAgent();

    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it("clears currentConversationId so next runAgent creates a new conversation after stopping a dispatched turn", async () => {
    useStore.setState({ currentConversationId: "conv_aborted" });
    await runAgent({ userText: "dispatched" });

    stopAgent();

    // 关键不变量:下一个 runAgent 应该走 !conversationId 分支,创建新 conv。
    // 不清的话,Rust 后端接受 turn 在已 abort 的 conversation 上,
    // 用户新消息会静默复用被 abort 的会话。
    expect(useStore.getState().currentConversationId).toBe("");
  });

  it("no-op when currentConversationId is empty", () => {
    useStore.setState({ currentConversationId: "" });

    stopAgent();

    expect(
      invokeMock.mock.calls.some((c) => c[0] === "llm_abort"),
    ).toBe(false);
  });

  // E23(2026-09-18):取消反馈 —— abort 成功路径直接上屏 info banner
  // (Rust 的 chat_finished("aborted") 被 drop 闸门吞掉,此前全链路
  // 无「已取消」确认)。
  it("E23:abort 后推一条 kind=info 的「已停止本次回复」banner", () => {
    useStore.setState({
      currentConversationId: "conv_abort_banner",
      llmStreaming: true,
      messages: [],
    });

    stopAgent();

    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "info");
    expect(banner).toBeDefined();
    expect(banner!.role).toBe("system");
    expect(banner!.content).toBe("已停止本次回复");
  });

  it("E23:同一回合二次 stop(conv 已清)不重复推 banner", () => {
    useStore.setState({
      currentConversationId: "conv_abort_twice",
      llmStreaming: true,
      messages: [],
    });

    stopAgent();
    stopAgent();

    const banners = useStore
      .getState()
      .messages.filter((m) => m.kind === "info");
    expect(banners).toHaveLength(1);
  });

  it("E23:pre-conversation 窗口(conv 空 + 流式中)也推取消反馈", () => {
    // 「发送后秒按 Esc」:runAgent 卡在 await llmNewConversation(),
    // conv id 仍为空,turn 由代际闸废弃 —— 同样要有「已停止」提示。
    useStore.setState({
      currentConversationId: "",
      llmStreaming: true,
      messages: [],
    });

    stopAgent();

    const banner = useStore
      .getState()
      .messages.find((m) => m.kind === "info");
    expect(banner).toBeDefined();
    expect(banner!.content).toBe("已停止本次回复");
    // v2.3.3 review R1:该分支同步清 llmStreaming —— 窗口内二次 stop
    // 不再重复推 banner(与 conv 非空路径幂等语义对齐)。
    expect(useStore.getState().llmStreaming).toBe(false);
    // 但不发 llm_abort(还没有 conversation 可 abort)。
    expect(
      invokeMock.mock.calls.some((c) => c[0] === "llm_abort"),
    ).toBe(false);
  });

  it("E23:pre-conversation 窗口二次 stop 不重复推 banner", () => {
    // v2.3.3 review R1 回归:conv 空 + 流式中的 else-if 分支原本不清
    // llmStreaming,窗口内按两次 Esc 会推两条相同的「已停止」banner。
    useStore.setState({
      currentConversationId: "",
      llmStreaming: true,
      messages: [],
    });

    stopAgent();
    stopAgent();

    const banners = useStore
      .getState()
      .messages.filter((m) => m.kind === "info");
    expect(banners).toHaveLength(1);
  });

  it("E23:空闲态(conv 空且未流式)完全不动作,不推 banner", () => {
    useStore.setState({
      currentConversationId: "",
      llmStreaming: false,
      messages: [],
    });

    stopAgent();

    expect(useStore.getState().messages).toHaveLength(0);
  });

  // 2026-10-22 review F4-3:pre-conversation 窗口的「已取消」横幅也必须打
  // hiddenInChat —— inline 回合(设置页「优化配置」)的横幅不该落到 Chat
  // 面板(用户正站在 Settings 弹窗里,横幅落在 Chat 面板等于把消息说给一个
  // 看不到它的人听)。此前这一分支读的是 currentTurn(此刻还是 null)⇒
  // 横幅裸奔进 Chat 面板。
  it("F4-3:pre-conversation 窗口的 inline 回合取消横幅打 hiddenInChat + 分发中止通知", () => {
    vi.mocked(llmEventListenerMock.getCurrentInlineOptimizeAgent).mockReturnValue(
      "kimi-code",
    );
    useStore.setState({
      currentConversationId: "",
      llmStreaming: true,
      messages: [],
    });

    stopAgent();

    const banner = useStore.getState().messages.find((m) => m.kind === "info");
    expect(banner).toBeDefined();
    expect(banner!.hiddenInChat).toBe(true);
    // 中止通知必须发出去 —— 这一分支不调 clearTurnContext(没有会话
    // 上下文要清),不通知的话 inline 回合的 analyzing 相位永远挂着
    // (设置页按钮永久禁用),且 outcome="failed" 被说成「端点不可用」。
    expect(
      llmEventListenerMock.notifyInlineOptimizeTurnAborted,
    ).toHaveBeenCalled();
  });

  // 2026-10-22 review F4-3:inline 标记必须在**建会话之前**登记 ——
  // stopAgent 的 pre-conversation 分支此刻 currentTurn 还是 null,只有
  // 建会话前的临时槽读得到 inline agent id。
  it("F4-3:inline 回合在建会话之前登记 inline 标记", async () => {
    let resolveNewConv: (v: string) => void = () => {};
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_new_conversation") {
        return new Promise<string>((r) => {
          resolveNewConv = r;
        });
      }
      return undefined;
    });
    useStore.setState({ currentConversationId: "", chatSessionId: "s_old" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    const turn = runAgent({ userText: "分析配置", inlineOptimizeAgent: "kimi-code" });
    await vi.waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("llm_new_conversation", undefined),
    );
    expect(
      llmEventListenerMock.noteInlineOptimizeTurnStart,
    ).toHaveBeenCalledWith("kimi-code", expect.any(String));

    resolveNewConv("conv_inline_new");
    await turn;
  });

  // 2026-08-18 review 缺陷 #1:首条消息发出后、llm_new_conversation 的
  // await 尚未返回时(currentConversationId 仍为空)点「新会话」,stopAgent
  // 整个 if 块被跳过 —— await 返回后旧 turn 继续跑,把旧会话的用户消息
  // push 进新会话、把旧 conversationId 写进新会话 store,UI/audit 双向串档。
  // 契约:窗口内被 stop/新会话的 turn 必须在 await 返回后自检退出。
  it("pre-conversation 窗口内新会话:旧 turn 自检退出,不写入新会话", async () => {
    const { newChatSession } = await import("../newChatSession");
    let resolveNewConv: (v: string) => void = () => {};
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_new_conversation") {
        return new Promise<string>((r) => {
          resolveNewConv = r;
        });
      }
      return undefined;
    });
    useStore.setState({ currentConversationId: "", chatSessionId: "s_old" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    const turn = runAgent({ userText: "旧会话的消息" });
    // 等 runAgent 进入 await llm_new_conversation 窗口
    await vi.waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("llm_new_conversation", undefined),
    );

    // 窗口内触发「新会话」
    newChatSession();

    resolveNewConv("conv_orphan");
    await turn;

    const st = useStore.getState();
    // 旧 turn 的用户消息不得落入新会话
    expect(st.messages.some((m) => m.content === "旧会话的消息")).toBe(false);
    // 孤儿 conversation 不得成为当前会话
    expect(st.currentConversationId).toBe("");
    // 不得对被废弃的 conversation 发起 llm_chat
    expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(false);
    // 迟到的新会话没有派发，保持零 abort
    expect(
      invokeMock.mock.calls.some(
        (c) =>
          c[0] === "llm_abort" &&
          (c[1] as { args: { conversation_id: string } }).args
            .conversation_id === "conv_orphan",
      ),
    ).toBe(false);
    // streaming 标记必须复位(否则 Composer 永久禁掉)
    expect(st.llmStreaming).toBe(false);
  });

  it("pre-conversation 窗口内未被 stop:turn 正常继续(回归保护)", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_new_conversation") return "conv_normal";
      return undefined;
    });
    useStore.setState({ currentConversationId: "" });
    useStore.getState().setShellConfig({ sessionId: "sid_1" });

    await runAgent({ userText: "正常消息" });

    expect(useStore.getState().currentConversationId).toBe("conv_normal");
    expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(true);
    expect(
      useStore.getState().messages.some((m) => m.content === "正常消息"),
    ).toBe(true);
  });

  // 2026-10-22(review S2-4):inline 回合(设置页「优化配置」)的中止横幅
  // **不进 Chat 可见消息流** —— 用户正站在 Settings 弹窗里,横幅落在
  // Chat 面板上等于把消息说给一个看不到它的人听。runAgent 侧 5 类错误 /
  // 警告横幅都按 inlineOptimizeAgent 打了标,唯独这两处中止横幅漏了。
  it("inline 回合的中止横幅打 hiddenInChat(不进 Chat 可见流)", () => {
    vi.mocked(
      llmEventListenerMock.getCurrentInlineOptimizeAgent,
    ).mockReturnValue("kimi-code");
    useStore.setState({
      currentConversationId: "conv_to_abort",
      llmStreaming: true,
    });

    stopAgent();

    const last = useStore.getState().messages.at(-1);
    expect(last?.content).toContain("已停止本次回复");
    expect(last?.hiddenInChat).toBe(true);
    // Chat 可见消息流(Chat.tsx 的 `filter(m => !m.hiddenInChat)`)里没有
    // 这条横幅。
    const visible = useStore
      .getState()
      .messages.filter((m) => !m.hiddenInChat);
    expect(visible.some((m) => m.content.includes("已停止本次回复"))).toBe(false);
  });

  it("普通回合的中止横幅照旧上屏(不带 hiddenInChat)", () => {
    vi.mocked(
      llmEventListenerMock.getCurrentInlineOptimizeAgent,
    ).mockReturnValue(null);
    useStore.setState({
      currentConversationId: "conv_to_abort",
      llmStreaming: true,
    });

    stopAgent();

    const last = useStore.getState().messages.at(-1);
    expect(last?.content).toContain("已停止本次回复");
    expect(last?.hiddenInChat).toBeUndefined();
  });

  // pre-conv 窗口(conv id 还没建出来就按 ⏹)走的是另一条 pushMessage ——
  // 同样要按当前回合的 inline 标记打 hiddenInChat(取法统一走
  // getCurrentInlineOptimizeAgent 只读出口)。
  it("inline 回合 pre-conv 窗口的中止横幅也打 hiddenInChat", () => {
    vi.mocked(
      llmEventListenerMock.getCurrentInlineOptimizeAgent,
    ).mockReturnValue("kimi-code");
    useStore.setState({ currentConversationId: "", llmStreaming: true });

    stopAgent();

    const last = useStore.getState().messages.at(-1);
    expect(last?.content).toContain("已停止本次回复");
    expect(last?.hiddenInChat).toBe(true);
  });
});

describe("buildJudgeModel", () => {
  it("uses reasoningModel when set", () => {
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        // 自备 key 用户:显式切回 openai-compatible(v28 默认是 yunhou)。
        // Phase 3 Task 4 起 judge 需要真实 apiKey(空 key 直连必然 401,
        // buildJudgeModel 返回 null)—— 本用例的意图是「有 key 的用户」。
        provider: "openai-compatible",
        apiKey: "sk-test",
        model: "deepseek-v4-flash",
        reasoningModel: "deepseek-reasoner",
        baseUrl: "https://api.deepseek.com/v1",
      },
    });
    const r = buildJudgeModel();
    // The provider wraps the model id; @ai-sdk/openai-compatible exposes
    // `modelId` on the LanguageModelV2 instance. We assert the model id
    // matches what we expect (reasoningModel wins over model), not the
    // full object identity, so a SDK version bump doesn't break the test.
    expect((r as { modelId: string }).modelId).toBe("deepseek-reasoner");
  });

  it("falls back reasoningModel to model when empty (and warns)", () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        // 自备 key 用户(同上一用例:judge 需要真实 apiKey)
        provider: "openai-compatible",
        apiKey: "sk-test",
        model: "deepseek-v4-flash",
        reasoningModel: "",
      },
    });
    const r = buildJudgeModel();
    expect((r as { modelId: string }).modelId).toBe("deepseek-v4-flash");
    expect(warnSpy).toHaveBeenCalled();
    warnSpy.mockRestore();
  });

  it("buildJudgeModel returns null in builtin yunhou mode (round-138)", () => {
    // 内置模式无个人 key,judge 直连 OpenAI 兼容端点必然 401 ——
    // 返回 null 让 SettingsAudit 提示,不静默失败。
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "yunhou",
        apiKey: "",
      },
    });
    expect(buildJudgeModel()).toBeNull();
  });

  // Phase 3 Task 4(裁决 8):OAuth 激活 / 空 key 的 BYOK —— judge 经 OpenAI
  // 兼容端点直连上游,需要真实 apiKey;oauth token 只在 Rust 侧,前端拿不到
  // → 返回 null(SettingsAudit 显示「不可用」提示,不静默 401)。
  it("buildJudgeModel returns null when the active provider is OAuth (no apiKey)", () => {
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        apiKey: "",
        baseUrl: "https://api.kimi.com/coding/v1",
      },
      modelLibraryProviders: [
        {
          id: "p_oauth001",
          name: "Kimi 套餐",
          auth_kind: "oauth",
          chat: {
            base_url: "https://api.kimi.com/coding/v1",
            reasoning_model: null,
            thinking: "off",
            max_context_messages: 50,
          },
          anthropic: null,
          openai: null,
          models: [{ id: "kimi-k2.5" }],
        },
      ],
      activeModelId: "p_oauth001:kimi-k2.5",
    });
    expect(buildJudgeModel()).toBeNull();
  });

  it("buildJudgeModel returns null for an OAuth active provider even with a stale apiKey", () => {
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        apiKey: "sk-stale",
        baseUrl: "https://api.kimi.com/coding/v1",
      },
      modelLibraryProviders: [
        {
          id: "p_oauth001",
          name: "Kimi 套餐",
          auth_kind: "oauth",
          chat: {
            base_url: "https://api.kimi.com/coding/v1",
            reasoning_model: null,
            thinking: "off",
            max_context_messages: 50,
          },
          anthropic: null,
          openai: null,
          models: [{ id: "kimi-k2.5" }],
        },
      ],
      activeModelId: "p_oauth001:kimi-k2.5",
    });
    expect(buildJudgeModel()).toBeNull();
  });

  it("buildJudgeModel returns null for a keyless non-local BYOK endpoint", () => {
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        apiKey: "",
        baseUrl: "https://api.deepseek.com/v1",
      },
      modelLibraryProviders: [],
      activeModelId: "builtin",
    });
    expect(buildJudgeModel()).toBeNull();
  });

  it("buildJudgeModel stays available for a keyless local endpoint (Ollama)", () => {
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        apiKey: "",
        model: "llama3",
        // reasoningModel 清空:judge 走 model 字段(断言才锁得住 llama3)。
        reasoningModel: "",
        baseUrl: "http://localhost:11434/v1",
      },
    });
    const r = buildJudgeModel();
    expect((r as { modelId: string }).modelId).toBe("llama3");
  });
});

describe("isLocalBaseUrl", () => {
  // TS mirror of openai_compatible.rs::is_local_base_url —— 桌面端发送
  // gate 用它放行 keyless 本地端点(与 CLI 对齐)。
  it("localhost / 环回地址 / Docker ollama 主机名 → 本地", () => {
    expect(isLocalBaseUrl("http://localhost:11434")).toBe(true);
    expect(isLocalBaseUrl("http://localhost:11434/v1")).toBe(true);
    expect(isLocalBaseUrl("http://127.0.0.1:8000")).toBe(true);
    expect(isLocalBaseUrl("http://127.0.0.2:8000/v1")).toBe(true);
    expect(isLocalBaseUrl("http://[::1]:11434")).toBe(true);
    expect(isLocalBaseUrl("http://ollama-box:11434")).toBe(true);
    expect(isLocalBaseUrl("http://my.ollama.localhost:8080")).toBe(true);
  });

  it("远端主机 → 非本地", () => {
    expect(isLocalBaseUrl("https://api.deepseek.com/v1")).toBe(false);
    expect(isLocalBaseUrl("http://192.168.1.10:11434")).toBe(false);
    expect(isLocalBaseUrl("")).toBe(false);
  });

  it("远端主机名含 ollama → 判为本地(与 Rust contains 语义一致,documented quirk)", () => {
    // Rust is_local_base_url 用 host.contains("ollama"),远端 ollama.example.com
    // 也会被判本地(免 key 发请求,失败而已,无泄漏)—— TS mirror 必须镜像
    // 同一行为,否则桌面 gate 与 Rust 判定漂移。锁住 quirk 防"修复"。
    expect(isLocalBaseUrl("https://ollama.example.com/v1")).toBe(true);
  });
});

describe("normalizeBaseUrl", () => {
  it("appends /v1 when the URL has no path (Ollama native root)", () => {
    expect(normalizeBaseUrl("http://localhost:11434")).toBe(
      "http://localhost:11434/v1",
    );
    expect(normalizeBaseUrl("http://127.0.0.1:8000")).toBe(
      "http://127.0.0.1:8000/v1",
    );
    expect(normalizeBaseUrl("https://api.deepseek.com")).toBe(
      "https://api.deepseek.com/v1",
    );
  });

  it("treats a trailing slash as no path and trims whitespace", () => {
    expect(normalizeBaseUrl("  http://localhost:11434/  ")).toBe(
      "http://localhost:11434/v1",
    );
  });

  it("keeps explicit paths verbatim (custom mounts included)", () => {
    expect(normalizeBaseUrl("https://api.deepseek.com/v1")).toBe(
      "https://api.deepseek.com/v1",
    );
    expect(normalizeBaseUrl("http://localhost:11434/v1/")).toBe(
      "http://localhost:11434/v1",
    );
    expect(normalizeBaseUrl("https://proxy.example.com/api/v1")).toBe(
      "https://proxy.example.com/api/v1",
    );
    expect(normalizeBaseUrl("http://localhost:3000/openai")).toBe(
      "http://localhost:3000/openai",
    );
  });

  it("returns empty string for empty input", () => {
    expect(normalizeBaseUrl("")).toBe("");
    expect(normalizeBaseUrl("   ")).toBe("");
  });

  it("treats a scheme-less host as no path and appends /v1", () => {
    // 无 `://` 时 line 316 走 `: trimmed`(不剥 scheme),再按「无路径」
    // 追加 /v1。覆盖 scheme-less 输入(此前所有用例都带 scheme)。
    expect(normalizeBaseUrl("localhost:11434")).toBe("localhost:11434/v1");
    expect(normalizeBaseUrl("127.0.0.1:8000")).toBe("127.0.0.1:8000/v1");
  });
});

describe("judgeProviderOptions", () => {
  it("returns undefined for non-OpenAI baseUrl", () => {
    expect(
      judgeProviderOptions({ baseUrl: "https://api.deepseek.com/v1" }),
    ).toBeUndefined();
  });

  it("returns reasoning_effort medium for OpenAI baseUrl", () => {
    expect(
      judgeProviderOptions({ baseUrl: "https://api.openai.com/v1" }),
    ).toEqual({ openai: { reasoning_effort: "medium" } });
  });

  it("matches api.openai.com case-insensitively", () => {
    expect(
      judgeProviderOptions({ baseUrl: "HTTPS://API.OPENAI.COM/v1" }),
    ).toEqual({ openai: { reasoning_effort: "medium" } });
  });
});

describe("runAgent - user input guard", () => {
  it("stores the SCRUBBED text in the user message, not the raw input", async () => {
    useStore.setState({
      currentConversationId: "conv_guard",
      chatSessionId: "cs_guard",
      scrubLevel: "strict",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_g" });

    await runAgent({ userText: "my key is AKIAIOSFODNN7EXAMPLE" });

    const userMsgs = useStore.getState().messages.filter((m) => m.role === "user");
    expect(userMsgs).toHaveLength(1);
    expect(userMsgs[0].content).toBe("my key is [REDACTED:aws-access-key]");
    expect(userMsgs[0].content).not.toContain("AKIA");
    expect(userMsgs[0].redactions).toEqual([
      { category: "aws-access-key", count: 1 },
    ]);
  });

  it("inserts a system truncation notice when input exceeds 32 KiB", async () => {
    useStore.setState({
      currentConversationId: "conv_trunc",
      chatSessionId: "cs_trunc",
      scrubLevel: "aggressive",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_t" });

    // v1.2.3: fixture bumped from 5000 → ~66 KiB to clear the new 32 KiB
    // cap. Natural-language padding keeps the scrubber fast.
    const big = "the quick brown fox jumps over the lazy dog. ".repeat(1500);
    await runAgent({ userText: big });

    const sysMsgs = useStore.getState().messages.filter((m) => m.role === "system");
    expect(sysMsgs).toHaveLength(1);
    expect(sysMsgs[0].content).toContain("已截断");

    const userMsgs = useStore.getState().messages.filter((m) => m.role === "user");
    expect(new TextEncoder().encode(userMsgs[0].content).length).toBeLessThanOrEqual(USER_INPUT_MAX_BYTES);
    // For ASCII filler, 1 byte per char, so 32768 bytes == 32768 chars exactly
    // (the algorithm walks code-point-wise; on ASCII, byte count == char count).
    expect(new TextEncoder().encode(userMsgs[0].content).length).toBe(USER_INPUT_MAX_BYTES);
  });

  it("audit user-input event carries SCRUBBED text + redactions", async () => {
    const captured: Array<{ kind: string; text?: string; redactions?: unknown }> = [];
    setAuditAppendFn(async (_sid, event) => {
      captured.push({
        kind: event.kind,
        text: (event as { text?: string }).text,
        redactions: (event as { redactions?: unknown }).redactions,
      });
    });

    useStore.setState({
      currentConversationId: "conv_audit",
      chatSessionId: "cs_audit",
      scrubLevel: "strict",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_a" });

    await runAgent({ userText: "my key is AKIAIOSFODNN7EXAMPLE" });

    // recordEvent is queued via queueMicrotask — poll instead of fixed delay.
    const ui = await waitForAudit(captured, "user-input");
    expect(ui).toBeDefined();
    expect(ui!.text).toBe("my key is [REDACTED:aws-access-key]");
    expect(ui!.text).not.toContain("AKIA");
    expect(ui!.redactions).toEqual([{ category: "aws-access-key", count: 1 }]);

    setAuditAppendFn(null);
  });

  it("llm_chat invoke receives the SCRUBBED + TRUNCATED user_text", async () => {
    useStore.setState({
      currentConversationId: "conv_inv",
      chatSessionId: "cs_inv",
      scrubLevel: "strict",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_i" });

    await runAgent({ userText: "my key is AKIAIOSFODNN7EXAMPLE" });

    const llmCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(llmCall).toBeDefined();
    const args = llmCall![1] as { args: { user_text: string } };
    expect(args.args.user_text).toBe("my key is [REDACTED:aws-access-key]");
    expect(args.args.user_text).not.toContain("AKIA");
  });

  it("clean short text produces no system notice and no redactions", async () => {
    useStore.setState({
      currentConversationId: "conv_clean",
      chatSessionId: "cs_clean",
      scrubLevel: "aggressive",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_c" });

    await runAgent({ userText: "你好,帮我看看 node 版本" });

    const sysMsgs = useStore.getState().messages.filter((m) => m.role === "system");
    expect(sysMsgs).toHaveLength(0);

    const userMsgs = useStore.getState().messages.filter((m) => m.role === "user");
    expect(userMsgs[0].content).toBe("你好,帮我看看 node 版本");
    expect(userMsgs[0].redactions).toBeUndefined();
  });

  // ─── Round-71: Tier 2 PII HARD GUARANTEE ───────────────────────────
  //
  // User report 2026-07-06: persisted scrubLevel was "aggressive"
  // in Settings but a pasted CN id appeared unscrubbed. Even though
  // store.ts v18 hard-overwrites to "aggressive" and llm.ts:53 had
  // `?? "aggressive"` fallback, the live behavior was wrong. The
  // round-71 fix removes the dependency on `state.scrubLevel` for
  // INPUT entirely — `runAgent` ALWAYS scrubs at hardcoded
  // "aggressive". The user's scrubLevel choice still controls
  // run_shell output scrubbing (a separate threat model — tool
  // returns are local-command output the user trusts), but the
  // INPUT scrubber has no opt-out.
  //
  // These tests pin the new contract: regardless of what
  // `useStore.getState().scrubLevel` is set to, Tier 2 PII MUST
  // be redacted from the user message pushed to the store, the
  // audit JSONL event, and the llm_chat invoke payload. If a
  // future refactor reintroduces `state.scrubLevel` as a runtime
  // input for the guard, every assertion in this block fires.
  describe("Tier 2 PII hard guarantee (round-71) — independent of state.scrubLevel", () => {
    const cases: Array<{ name: string; raw: string; category: string; placeholder: string }> = [
      { name: "CN id", raw: "130678198001180117", category: "id-cn", placeholder: "[REDACTED:id-cn]" },
      { name: "email", raw: "lili@example.com", category: "email", placeholder: "[REDACTED:email]" },
      { name: "phone CN", raw: "13800138000", category: "phone-cn", placeholder: "[REDACTED:phone-cn]" },
      { name: "SSN US", raw: "123-45-6789", category: "ssn-us", placeholder: "[REDACTED:ssn-us]" },
    ];

    for (const c of cases) {
      for (const lvl of ["strict", "balanced", "aggressive", undefined] as const) {
        it(`redacts ${c.name} at scrubLevel=${String(lvl)} (store + audit + llm_chat)`, async () => {
          const captured: Array<{ kind: string; text?: string }> = [];
          setAuditAppendFn(async (_sid, event) => {
            captured.push({ kind: event.kind, text: (event as { text?: string }).text });
          });

          useStore.setState({
            currentConversationId: `conv_pii_${c.name}_${String(lvl)}`,
            chatSessionId: `cs_pii_${String(lvl)}`,
            // Explicit cast — vitest lets us pass undefined here, the
            // store default would kick in for the OTHER tests. We
            // want to assert behavior under each possible level
            // including the "field absent" case.
            scrubLevel: lvl as never,
          });
          useStore.getState().setShellConfig({ sessionId: "sid_pii" });

          await runAgent({ userText: `test ${c.raw} end` });
          await waitForMessage((m) => m.role === "user");

          // 1. Store: user message MUST NOT contain raw PII
          const userMsgs = useStore.getState().messages.filter((m) => m.role === "user");
          expect(userMsgs, `${c.name}@${String(lvl)}: store push`).toHaveLength(1);
          expect(userMsgs[0].content, `${c.name}@${String(lvl)}: store raw leak`).not.toContain(c.raw);
          expect(userMsgs[0].content, `${c.name}@${String(lvl)}: placeholder present`).toContain(c.placeholder);

          // 2. Audit: user-input event MUST carry scrubbed text
          const ui = await waitForAudit(captured, "user-input");
          expect(ui, `${c.name}@${String(lvl)}: audit event`).toBeDefined();
          expect(ui!.text, `${c.name}@${String(lvl)}: audit raw leak`).not.toContain(c.raw);

          // 3. llm_chat invoke: user_text field MUST be scrubbed
          const llmCall = invokeMock.mock.calls.find((c2) => c2[0] === "llm_chat");
          expect(llmCall, `${c.name}@${String(lvl)}: llm_chat invoke`).toBeDefined();
          const args = llmCall![1] as { args: { user_text: string } };
          expect(args.args.user_text, `${c.name}@${String(lvl)}: wire raw leak`).not.toContain(c.raw);

          setAuditAppendFn(null);
        });
      }
    }
  });
});
describe("Codex 负责记忆指令", () => {
  it.each(["记住:我喜欢 vim", "记住:规则:提交前测试", "记住我喜欢 vim,然后帮我改设置", "服务器周五维护的事你记住,到时候按流程走"])("把 %s 当作普通回合提交一次", async (userText) => {
    useStore.setState({currentConversationId:"conv", chatSessionId:"session"});
    invokeMock.mockResolvedValue("user-message");
    expect(await runAgent({userText})).toBe("started");
    const calls = invokeMock.mock.calls.filter(([cmd])=>cmd === "llm_chat");
    expect(calls).toHaveLength(1);
    expect(calls[0][1]).toMatchObject({args:{options:{runtime:"codex"}, user_text:userText}});
    expect(invokeMock.mock.calls.map(([cmd])=>cmd)).not.toContain("memory_capture_direct");
    expect(useStore.getState().messages.map(m=>m.content).join("")).not.toContain("已记住");
  });
  it("普通消息不携带记忆写入意图", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_new_conversation") return "conv_plain_1";
      if (cmd === "llm_chat") return "m_user_1";
      return undefined;
    });
    await runAgent({ userText: "帮我看看这个函数" });
    const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(chatCall?.[1]).toHaveProperty("args");
    expect(chatCall?.[1]).not.toHaveProperty("args.memory_write_intent");
    expect(chatCall?.[1]).not.toHaveProperty("args.memory_write_review_only");
  });

  it("host 回合不检测记住意图(机器生成文本不是用户意图)", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_new_conversation") return "conv_host_1";
      if (cmd === "llm_chat") return "m_user_1";
      return undefined;
    });
    await runAgent({ userText: "记住:这是 host 合成文本", messageKind: "host" });
    const cmds = invokeMock.mock.calls.map((c) => c[0]);
    expect(cmds).not.toContain("memory_capture_direct");
    const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(chatCall?.[1]).toHaveProperty("args");
    expect(chatCall?.[1]).not.toHaveProperty("args.memory_write_intent");
    expect(chatCall?.[1]).not.toHaveProperty("args.memory_write_review_only");
  });

  it.each([
    { readOnlyReport: true },
    { inlineOptimizeAgent: "kimi-code", inlineOptimizeAttemptId: "machine-attempt" },
  ])("机器回合 %j 不将纯指令形状解释为记忆授权", async (turn) => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_new_conversation") return "conv_machine";
      if (cmd === "llm_chat") return "m_machine";
      return undefined;
    });
    await runAgent({ ...turn, userText: "记住:全局:机器提示内容" });

    expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("memory_capture_direct");
    const chatCall = invokeMock.mock.calls.find(([cmd]) => cmd === "llm_chat");
    expect(chatCall?.[1]).toHaveProperty("args");
    expect(chatCall?.[1]).not.toHaveProperty("args.memory_write_intent");
  });

});

describe("runAgent 粘贴图片(2026-10-02,Task 4)", () => {
  const imgs = [
    { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
    { mime: "image/jpeg", dataUrl: "data:image/jpeg;base64,REVG", bytes: 3 },
  ];

  it("发送入口过图片预算闸:凑不够缺口时零用户消息、零 llm_chat、流式复位", async () => {
    setImageBudgetForTests(100);
    setLastSentImages(null);
    try {
      useStore.setState({
        currentConversationId: "conv_img_budget",
        chatSessionId: "cs_img_budget",
        lastSentText: "保持原样",
      });
      useStore.getState().setShellConfig({ sessionId: "sid_img_budget" });
      const big = {
        mime: "image/png",
        dataUrl: `data:image/png;base64,${"x".repeat(1000)}`,
        bytes: 3,
      };
      const outcome = await runAgent({ userText: "看图", images: [big] });
      expect(outcome).toBe("failed");
      expect(useStore.getState().messages).toHaveLength(0);
      expect(useStore.getState().llmStreaming).toBe(false);
      expect(getLastSentImages()).toBeNull();
      expect(useStore.getState().lastSentText).toBe("保持原样");
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === "llm_chat")).toBe(false);
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === "image_attachments_stage")).toBe(false);
    } finally {
      setImageBudgetForTests(null);
      setLastSentImages(null);
    }
  });

  it("发送预检后的异步等待期间已预留消息图片额度,粘贴入口不能占用", async () => {
    const big = {
      mime: "image/png",
      dataUrl: `data:image/png;base64,${"x".repeat(500)}`,
      bytes: 3,
    };
    const images = [big];
    setImageBudgetForTests(3 * big.dataUrl.length);
    setLastSentImages(null);
    setPendingImageDraftForBudget(images);
    let releaseStage!: (paths: string[]) => void;
    invokeMock.mockImplementation(async (command) => {
      if (command === "image_attachments_stage") {
        return new Promise<string[]>((resolve) => { releaseStage = resolve; });
      }
      return undefined;
    });
    useStore.setState({
      currentConversationId: "conv_img_reserve",
      chatSessionId: "cs_img_reserve",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_img_reserve" });
    try {
      const waiting = runAgent({ userText: "看图", images });
      await vi.waitFor(() => expect(releaseStage).toBeTypeOf("function"));
      // 没有预留时这里 2L+100 < 3L 会放行;有预留时已占满 3L,必须拒绝。
      expect(enforceImageBudget(
        { dataUrl: `data:image/png;base64,${"y".repeat(50)}` },
        images,
      ).ok).toBe(false);
      releaseStage([]);
      expect(await waiting).toBe("started");
      expect(useStore.getState().messages.some((m) => m.role === "user" && m.images?.length === 1)).toBe(true);
    } finally {
      setImageBudgetForTests(null);
      setLastSentImages(null);
      setPendingImageDraftForBudget([]);
      useStore.setState({ llmStreaming: false });
    }
  });

  it("带图用户回合:pushMessage 的消息带 images;llm_chat args.images 为 [{ mime, data_base64 }];audit user-input 只记元信息", async () => {
    const captured: Array<{ kind: string; images?: unknown }> = [];
    setAuditAppendFn(async (_sid, event) => {
      captured.push({
        kind: event.kind,
        images: (event as { images?: unknown }).images,
      });
    });
    useStore.setState({
      currentConversationId: "conv_img",
      chatSessionId: "cs_img",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_img" });

    await runAgent({ userText: "看看这张图", images: imgs });

    // 1. 消息上屏带 images(id 供 UI 列表 key;dataUrl 原样进内存态)。
    const userMsg = useStore.getState().messages.find((m) => m.role === "user");
    expect(userMsg?.images).toHaveLength(2);
    expect(userMsg?.images?.[0]).toMatchObject({
      mime: "image/png",
      dataUrl: "data:image/png;base64,QUJD",
      bytes: 3,
    });
    expect(typeof userMsg?.images?.[0].id).toBe("string");
    expect(userMsg?.images?.[1]?.mime).toBe("image/jpeg");

    // 2. llm_chat wire:args.images 独立顶层字段(snake_case,前缀已剥)。
    const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(chatCall).toBeDefined();
    const args = (chatCall![1] as {
      args: { images?: Array<Record<string, unknown>> };
    }).args;
    expect(args.images).toEqual([
      { mime: "image/png", data_base64: "QUJD" },
      { mime: "image/jpeg", data_base64: "REVG" },
    ]);

    // 3. audit user-input:只记元信息(N1),不含 dataUrl / 内容。
    const ui = await waitForAudit(captured, "user-input");
    expect(ui).toBeDefined();
    expect(ui!.images).toEqual([
      { mime: "image/png", bytes: 3 },
      { mime: "image/jpeg", bytes: 3 },
    ]);
    expect(JSON.stringify(ui)).not.toContain("data:image");

    setAuditAppendFn(null);
  });

  it("host 回合(messageKind=host)强制忽略 images:消息 / wire / audit 均无图", async () => {
    const captured: Array<{ kind: string; images?: unknown }> = [];
    setAuditAppendFn(async (_sid, event) => {
      captured.push({
        kind: event.kind,
        images: (event as { images?: unknown }).images,
      });
    });
    useStore.setState({
      currentConversationId: "conv_img_host",
      chatSessionId: "cs_img_host",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_img_host" });

    await runAgent({
      userText: "[host] coding 模式:等待确认",
      messageKind: "host",
      images: imgs,
    });

    const userMsg = useStore.getState().messages.find((m) => m.role === "user");
    expect(userMsg?.images).toBeUndefined();
    const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const args = (chatCall![1] as { args: { images?: unknown } }).args;
    expect(args.images).toBeUndefined();
    const ui = await waitForAudit(captured, "user-input");
    expect(ui?.images).toBeUndefined();
    setAuditAppendFn(null);
  });

  it("无图用户回合:消息无 images 键,wire args.images 为 undefined", async () => {
    useStore.setState({ currentConversationId: "conv_img_none" });
    useStore.getState().setShellConfig({ sessionId: "sid_img_none" });

    await runAgent({ userText: "纯文本" });

    const userMsg = useStore.getState().messages.find((m) => m.role === "user");
    expect(userMsg?.images).toBeUndefined();
    const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const args = (chatCall![1] as { args: { images?: unknown } }).args;
    expect(args.images).toBeUndefined();
  });

  it("E51 retry:带图回合暂存图片(getLastSentImages),host 回合清空(同 lastSentText 口径)", async () => {
    const { getLastSentImages } = await import("../llm");
    useStore.setState({ currentConversationId: "conv_img_stash" });
    useStore.getState().setShellConfig({ sessionId: "sid_img_stash" });

    await runAgent({ userText: "带图", images: imgs });
    expect(getLastSentImages()).toEqual(imgs);

    // host 自动回合入 runAgent 清空暂存(自动指令不是用户文本,
    // 重试语义不通 —— 同 lastSentText 的清空口径)。
    useStore.getState().setLLMStreaming(false);
    await runAgent({ userText: "[host] x", messageKind: "host" });
    expect(getLastSentImages()).toBeNull();
  });

  it("E51 retry:busy 早退不覆盖图片暂存(在途回合期间的重试点击是 no-op)", async () => {
    const { getLastSentImages } = await import("../llm");
    useStore.setState({ currentConversationId: "conv_img_busy" });
    useStore.getState().setShellConfig({ sessionId: "sid_img_busy" });

    await runAgent({ userText: "带图", images: imgs });
    expect(getLastSentImages()).toEqual(imgs);
    // llmStreaming 仍为 true(mock 不发 chat_finished)→ 下一回合 busy 早退。
    const outcome = await runAgent({ userText: "另一条", images: [imgs[0]!] });
    expect(outcome).toBe("busy");
    expect(getLastSentImages()).toEqual(imgs);
    useStore.getState().setLLMStreaming(false);
  });
});

// 2026-10-02 粘贴图片 P2(Task 9):runAgent 的图片落盘 stage ——
// pushMessage **之前**调 image_attachments_stage(本地 IO 毫秒级),
// 返回的绝对路径直接进初版消息的图片条目(供「发送给 agent」交接);
// stage 失败 catch 落 console、不带 path 继续发送,绝不阻断 LLM 回合。
describe("runAgent 图片落盘 stage(2026-10-02,Task 9)", () => {
  const imgs = [
    { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
    { mime: "image/jpeg", dataUrl: "data:image/jpeg;base64,REVG", bytes: 3 },
  ];

  it("stage 成功:先于 llm_chat 调用,path 按下标对齐进消息图片条目", async () => {
    const paths = [
      "/home/u/.kaya/tmp-images/cs_stage/img_a.png",
      "/home/u/.kaya/tmp-images/cs_stage/img_b.jpg",
    ];
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "image_attachments_stage") return paths;
      return undefined;
    });
    useStore.setState({
      currentConversationId: "conv_stage",
      chatSessionId: "cs_stage",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_stage" });

    const outcome = await runAgent({ userText: "看图", images: imgs });
    expect(outcome).toBe("started");

    // 1. stage 调用:chatSessionId 快照 + 剥前缀的 data_base64。
    const stageCall = invokeMock.mock.calls.find(
      (c) => c[0] === "image_attachments_stage",
    );
    expect(stageCall).toBeDefined();
    expect(stageCall![1]).toEqual({
      chatSessionId: "cs_stage",
      images: [
        { mime: "image/png", data_base64: "QUJD" },
        { mime: "image/jpeg", data_base64: "REVG" },
      ],
    });
    // 2. stage 先于 llm_chat(path 必须进初版消息)。
    const orderOf = (cmd: string) =>
      invokeMock.mock.calls.findIndex((c) => c[0] === cmd);
    expect(orderOf("image_attachments_stage")).toBeLessThan(
      orderOf("llm_chat"),
    );
    // 3. 消息图片条目带 path(按下标对齐)。
    const userMsg = useStore.getState().messages.find((m) => m.role === "user");
    expect(userMsg?.images?.map((i) => i.path)).toEqual(paths);
  });

  it("stage 失败(reject):catch 降级,消息不带 path,LLM 回合照常 started", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "image_attachments_stage") throw new Error("disk full");
      return undefined;
    });
    useStore.setState({
      currentConversationId: "conv_stage_fail",
      chatSessionId: "cs_stage_fail",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_stage_fail" });

    const outcome = await runAgent({ userText: "看图", images: imgs });

    expect(outcome).toBe("started");
    const userMsg = useStore.getState().messages.find((m) => m.role === "user");
    expect(userMsg?.images).toHaveLength(2);
    expect(userMsg?.images?.[0]?.path).toBeUndefined();
    // llm_chat 照常发起(落盘是交接增强,不是发送前置条件)。
    expect(
      invokeMock.mock.calls.some((c) => c[0] === "llm_chat"),
    ).toBe(true);
  });

  it("host 回合强制忽略图片 → 不调 stage(与 wire/audit 同口径)", async () => {
    useStore.setState({
      currentConversationId: "conv_stage_host",
      chatSessionId: "cs_stage_host",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_stage_host" });

    await runAgent({
      userText: "[host] x",
      messageKind: "host",
      images: imgs,
    });

    expect(
      invokeMock.mock.calls.some((c) => c[0] === "image_attachments_stage"),
    ).toBe(false);
  });

  // 2026-10-03 复审修复:stage 的 await 是 guard 之后、pushMessage 之前
  // 唯一的无守卫 IPC 窗口 —— 期间「新会话」(stopAgent)bump 代际 + 清
  // 消息,不重查会把带图用户消息写进新会话(幽灵消息),回合还对着旧
  // conversation id 跑。
  it("stage await 窗口内被 stopAgent 废弃 → failed,不写消息不发 llm_chat(代际闸)", async () => {
    let resolveStage!: (v: string[]) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "image_attachments_stage") {
        return new Promise<string[]>((r) => {
          resolveStage = r;
        });
      }
      return undefined;
    });
    useStore.setState({
      currentConversationId: "conv_stage_gen",
      chatSessionId: "cs_stage_gen",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_stage_gen" });

    const p = runAgent({ userText: "看图", images: imgs });
    stopAgent(); // 递增 turnGeneration + abort conv + 复位 streaming
    resolveStage(["/home/u/.kaya/tmp-images/cs_stage_gen/img_a.png"]);
    const outcome = await p;

    expect(outcome).toBe("failed");
    // stopAgent 的「已停止」info banner 是唯一允许的新消息;被废弃 turn
    // 不得写入任何内容(无带图用户消息)。
    const leftover = useStore
      .getState()
      .messages.filter((m) => m.kind !== "info");
    expect(leftover).toHaveLength(0);
    expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(false);
  });

  // stage 失败的 catch 不 return(继续发送),代际闸放在 try/catch 之后
  // 统一覆盖 —— 失败 + 窗口内废弃同样不得落幽灵消息。
  it("stage 失败 + await 窗口内被废弃 → 同样 failed 不落消息(代际闸覆盖 catch 路径)", async () => {
    let rejectStage!: (e: Error) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "image_attachments_stage") {
        return new Promise<string[]>((_r, rej) => {
          rejectStage = rej;
        });
      }
      return undefined;
    });
    useStore.setState({
      currentConversationId: "conv_stage_gen_fail",
      chatSessionId: "cs_stage_gen_fail",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_stage_gen_fail" });

    const p = runAgent({ userText: "看图", images: imgs });
    stopAgent();
    rejectStage(new Error("disk full"));
    const outcome = await p;

    expect(outcome).toBe("failed");
    const leftover = useStore
      .getState()
      .messages.filter((m) => m.kind !== "info");
    expect(leftover).toHaveLength(0);
    expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(false);
  });
});

// 2026-10-02 粘贴图片(Task 6,承接 Task 4 审查移交 M1/M2):
// - M1:llm_chat 前置拒绝的 images_* sentinel 前缀按 `entitlement:` /
//   `host_turn_skipped:` 同款模式映射为友好 warning banner(防御纵深 —
//   正常流程已被 Composer 能力闸挡死,这里兜「闸被绕过」的残余路径);
describe("runAgent 图片错误映射与图片透传", () => {
  const imgs = [
    { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
  ];

  it("M1:images_unsupported_builtin: → warning banner「内置模型暂不支持看图」,outcome failed", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") throw "images_unsupported_builtin:";
      return undefined;
    });
    useStore.setState({
      currentConversationId: "conv_img_err1",
      chatSessionId: "cs_img_err1",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_img_err1" });

    const outcome = await runAgent({ userText: "看图", images: imgs });

    expect(outcome).toBe("failed");
    expect(useStore.getState().llmStreaming).toBe(false);
    const banner = await waitForMessage(
      (m) => m.role === "system" && m.kind === "warning",
    );
    expect(banner).toBeDefined();
    expect(banner!.content).toContain("内置模型暂不支持看图");
    // 不落入通用「启动失败」分支。
    expect(banner!.content).not.toContain("启动失败");
  });

  it("M1:images_invalid:<原因> → warning banner「图片未通过校验」+ 原因", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") throw "images_invalid:too many images (max 4)";
      return undefined;
    });
    useStore.setState({
      currentConversationId: "conv_img_err2",
      chatSessionId: "cs_img_err2",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_img_err2" });

    const outcome = await runAgent({ userText: "看图", images: imgs });

    expect(outcome).toBe("failed");
    expect(useStore.getState().llmStreaming).toBe(false);
    const banner = await waitForMessage(
      (m) => m.role === "system" && m.kind === "warning",
    );
    expect(banner).toBeDefined();
    expect(banner!.content).toContain("图片未通过校验");
    expect(banner!.content).toContain("too many images (max 4)");
  });

  it("带图的「记住」请求与图片一起交给 Codex", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") return "m_user_img_remember";
      return undefined;
    });
    useStore.setState({
      currentConversationId: "conv_img_remember",
      chatSessionId: "cs_img_remember",
    });
    useStore.getState().setShellConfig({ sessionId: "sid_img_remember" });

    const outcome = await runAgent({ userText: "记住:我喜欢 vim", images: imgs });

    expect(outcome).toBe("started");
    const cmds = invokeMock.mock.calls.map((c) => c[0]);
    expect(cmds).not.toContain("memory_capture_direct");
    const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(chatCall).toBeDefined();
    const args = (chatCall![1] as { args: { images?: unknown } }).args;
    expect(args.images).toEqual([{ mime: "image/png", data_base64: "QUJD" }]);
    // 2026-10-09 双闸拆分(连带修复,review MINOR-3):带图 pure 按 strict
  });
});

describe("runAgent — Native Kaya 网关错误哨兵本地化 (P1b Task 5)", () => {
  it("Native Kaya 模式 llm_chat 拒绝 gateway_unavailable 时复位 streaming、推本地化横幅且不改模型/运行时", async () => {
    for (const locale of ["zh-CN", "en"] as const) {
      setTestLocale(locale);
      useStore.setState({
        currentConversationId: `conv_gw_unavail_${locale}`,
        chatSessionId: `cs_gw_unavail_${locale}`,
        activeModelId: "builtin",


        llm: {
          ...useStore.getInitialState().llm,
          provider: "yunhou",
          model: "deepseek-v4-flash",
        },
        messages: [],
      });
      useStore.getState().setShellConfig({ sessionId: "sid_gw_1" });
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_chat") throw "gateway_unavailable";
        return undefined;
      });

      const outcome = await runAgent({ userText: "hello gateway" });
      expect(outcome).toBe("failed");
      expect(useStore.getState().llmStreaming).toBe(false);
      // 不篡改所选模型与运行时
      expect(useStore.getState().activeModelId).toBe("builtin");
      expect(useStore.getState().llm.model).toBe("deepseek-v4-flash");

      const banner = await waitForMessage((m) => m.role === "assistant");
      expect(banner).toBeDefined();
      expect(banner!.content).not.toContain("gateway_unavailable");
      expect(banner!.content).not.toContain("agents.errors.");
      if (locale === "zh-CN") {
        expect(banner!.content).toContain("模型网关");
      } else {
        expect(banner!.content.toLowerCase()).toContain("model gateway");
      }
    }
    setTestLocale("zh-CN");
  });

  it("Native Kaya 模式 llm_chat 拒绝 gateway_owner_blocked:com.kaya.dev 时复位 streaming、推本地化横幅且不改模型/运行时", async () => {
    for (const locale of ["zh-CN", "en"] as const) {
      setTestLocale(locale);
      useStore.setState({
        currentConversationId: `conv_gw_owner_${locale}`,
        chatSessionId: `cs_gw_owner_${locale}`,
        activeModelId: "p_custom_1:gpt-4o",
        modelProfiles: [{
          id: "p_custom_1:gpt-4o", kind: "byok", name: "OpenAI",
          baseUrl: "https://example.invalid/v1", model: "gpt-4o", reasoningModel: "",
          thinking: false, maxContextMessages: 50,
        }],


        llm: {
          ...useStore.getInitialState().llm,
          provider: "openai-compatible",
          model: "gpt-4o",
        },
        messages: [],
      });
      useStore.getState().setShellConfig({ sessionId: "sid_gw_2" });
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_chat") throw "gateway_owner_blocked:com.kaya.dev";
        return undefined;
      });

      const outcome = await runAgent({ userText: "hello owner blocked" });
      expect(outcome).toBe("failed");
      expect(useStore.getState().llmStreaming).toBe(false);
      expect(useStore.getState().activeModelId).toBe("p_custom_1:gpt-4o");
      expect(useStore.getState().llm.model).toBe("gpt-4o");

      const banner = await waitForMessage((m) => m.role === "system" && m.kind === "warning");
      expect(banner).toBeDefined();
      expect(banner?.role).toBe("system");
      expect(banner?.kind).toBe("warning");
      expect(banner!.content).toContain("com.kaya.dev");
      expect(banner!.content).not.toContain("gateway_owner_blocked");
      expect(banner!.content).not.toContain("agents.errors.");
      if (locale === "zh-CN") {
        expect(banner!.content).toContain("模型网关");
      } else {
        expect(banner!.content.toLowerCase()).toContain("model gateway");
      }
    }
    setTestLocale("zh-CN");
  });
});

describe("PR #223 Round-4 #9-TS: runAgent 远程目标绑定与覆写校验", () => {
  it("agentTargetOverride 覆盖全局绑定、不消费 pendingAgentTargetNote，并在 isTargetCurrent 失效时于 pre-send await 后中止且零 llm_chat", async () => {
    const { applyInteractionEvent, __resetRunningAgentsForTests } = await import("../runningAgents");
    __resetRunningAgentsForTests();
    try {
      applyInteractionEvent(
        {
          kind: "waiting",
          tab_id: "remote:dev-b:t1",
          agent_id: "kimi-code",
          excerpt: "",
          options: [],
        },
        { deviceId: "dev-b", deviceName: "公司 PC" },
        { generation: "gen-orig", accessMode: "control" },
      );

      const globalTarget = {
        tabId: "local-p9",
        agentId: "claude-code",
        displayName: "Claude Code",
        label: "Claude Code #9",
      };
      const overrideTarget = {
        tabId: "remote:dev-b:t1",
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "Kimi Code #1",
        deviceId: "dev-b",
        deviceName: "公司 PC",
        generation: "gen-orig",
      };

      // 1. 有效 override：发送到 overrideTarget，全局绑定和 pendingAgentTargetNote 保持不变
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_conv_busy") return false;
        if (cmd === "llm_chat") return "m_override_ok";
        return undefined;
      });
      useStore.setState({
        currentConversationId: "conv_override_1",
        chatSessionId: "cs_override_1",
        agentTarget: globalTarget,
        pendingAgentTargetNote: "keep-my-switch-note",
      });
      useStore.getState().setShellConfig({ sessionId: "sid_ov_1" });

      const outcome1 = await runAgent({
        userText: "[host] 继续执行",
        messageKind: "host",
        agentTargetOverride: overrideTarget,
        isTargetCurrent: () => true,
      });
      expect(outcome1).toBe("started");
      const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
      expect(chatCall).toBeDefined();
      const args = (chatCall![1] as {
        args: { user_text: string; agent_target?: Record<string, unknown> };
      }).args;
      expect(args.user_text).toBe("[host] 继续执行");
      expect(args.agent_target).toMatchObject({
        tab_id: "t1",
        agent_id: "kimi-code",
        device_id: "dev-b",
        device_name: "公司 PC",
        generation: "gen-orig",
      });
      expect(useStore.getState().agentTarget).toEqual(globalTarget);
      expect(useStore.getState().pendingAgentTargetNote).toBe("keep-my-switch-note");

      // 2. 在 llm_conv_busy await 期间原目标失效（isTargetCurrent 变 false）→ 干净复位流式、零 llm_chat、保留全局绑定
      useStore.setState({ llmStreaming: false });
      invokeMock.mockClear();
      let stillCurrent = true;
      let releaseConvBusy!: (v: boolean) => void;
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_conv_busy") {
          return new Promise<boolean>((resolve) => {
            releaseConvBusy = resolve;
          });
        }
        if (cmd === "llm_chat") return "should_not_send";
        return undefined;
      });

      const pending = runAgent({
        userText: "[host] 续跑",
        messageKind: "host",
        agentTargetOverride: overrideTarget,
        isTargetCurrent: () => stillCurrent,
      });
      await vi.waitFor(() => expect(releaseConvBusy).toBeTypeOf("function"));
      stillCurrent = false;
      releaseConvBusy(false);

      const outcome2 = await pending;
      expect(outcome2).toBe("failed");
      expect(useStore.getState().llmStreaming).toBe(false);
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(false);
      expect(useStore.getState().agentTarget).toEqual(globalTarget);
    } finally {
      __resetRunningAgentsForTests();
    }
  });

  it("普通回合发送前发现远程绑定陈旧/换代时零 llm_chat 并清理匹配全局绑定；若后端拒绝 stale_remote_target 也仅清理匹配绑定", async () => {
    const { applyInteractionEvent, __resetRunningAgentsForTests } = await import("../runningAgents");
    const toastModule = await import("../toast");
    const toastSpy = vi.spyOn(toastModule, "showToast").mockImplementation(() => {});
    __resetRunningAgentsForTests();
    try {
      // 活体已换代为 gen-2，而全局绑定停留在 gen-1
      applyInteractionEvent(
        {
          kind: "idle",
          tab_id: "remote:dev-b:t1",
          agent_id: "kimi-code",
          excerpt: "",
          options: [],
        },
        { deviceId: "dev-b", deviceName: "公司 PC" },
        { generation: "gen-2", accessMode: "control" },
      );
      invokeMock.mockClear();
      useStore.setState({
        currentConversationId: "conv_stale_1",
        chatSessionId: "cs_stale_1",
        llmStreaming: false,
        agentTarget: {
          tabId: "remote:dev-b:t1",
          agentId: "kimi-code",
          displayName: "Kimi Code",
          label: "Kimi Code #1",
          deviceId: "dev-b",
          deviceName: "公司 PC",
          generation: "gen-1",
        },
        pendingAgentTargetNote: "stale-note",
      });
      useStore.getState().setShellConfig({ sessionId: "sid_stale_1" });

      const outcomeStale = await runAgent({ userText: "检查构建" });
      expect(outcomeStale).toBe("failed");
      expect(useStore.getState().llmStreaming).toBe(false);
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(false);
      expect(useStore.getState().agentTarget).toBeNull();
      expect(useStore.getState().pendingAgentTargetNote).toBeNull();
      expect(toastSpy).toHaveBeenCalledWith("error", expect.stringContaining("失效"));

      // 后端返回 stale_remote_target: 时：若期间未切换绑定则清绑定并 toast；若期间已切换到更新绑定则保留新绑定
      toastSpy.mockClear();
      const bindingGen2 = {
        tabId: "remote:dev-b:t1",
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "Kimi Code #1",
        deviceId: "dev-b",
        deviceName: "公司 PC",
        generation: "gen-2",
      };
      const newerBinding = {
        tabId: "local-new",
        agentId: "codex",
        displayName: "Codex",
        label: "Codex #2",
      };
      let rejectChat!: (err: unknown) => void;
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_chat") {
          return new Promise((_, reject) => {
            rejectChat = reject;
          });
        }
        return undefined;
      });
      useStore.setState({
        currentConversationId: "conv_stale_2",
        chatSessionId: "cs_stale_2",
        llmStreaming: false,
        agentTarget: bindingGen2,
      });

      const p1 = runAgent({ userText: "继续" });
      await vi.waitFor(() => expect(rejectChat).toBeTypeOf("function"));
      // 模拟期间用户已切到新绑定 → 迟到的 stale_remote_target 不得误清 newerBinding
      useStore.setState({ agentTarget: newerBinding });
      rejectChat("stale_remote_target: generation mismatch");
      expect(await p1).toBe("failed");
      expect(useStore.getState().llmStreaming).toBe(false);
      expect(useStore.getState().agentTarget).toEqual(newerBinding);
      expect(toastSpy).toHaveBeenCalledWith("error", expect.stringContaining("失效"));

      // 期间未切换绑定 → stale_remote_target 清理旧绑定
      toastSpy.mockClear();
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_chat") throw "stale_remote_target: exited";
        return undefined;
      });
      useStore.setState({
        currentConversationId: "conv_stale_3",
        chatSessionId: "cs_stale_3",
        llmStreaming: false,
        agentTarget: bindingGen2,
        pendingAgentTargetNote: "已切换到远程实例",
      });
      expect(await runAgent({ userText: "再次继续" })).toBe("failed");
      expect(useStore.getState().agentTarget).toBeNull();
      expect(useStore.getState().pendingAgentTargetNote).toBeNull();
      const persisted: Message[] = JSON.parse(localStorage.getItem("kaya")!).state.messages;
      expect(persisted.some((message) => message.role === "user")).toBe(false);
      expect(toastSpy).toHaveBeenCalledWith("error", expect.stringContaining("失效"));

      // [B4] 临时隔离拒绝（remote_target_isolated:）必须回滚未提交用户气泡并保留有效全局远端绑定与切换便签！
      toastSpy.mockClear();
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_chat") throw "remote_target_isolated:kimi-code@remote:dev-b:t1#dev-b";
        return undefined;
      });
      useStore.setState({
        currentConversationId: "conv_iso_preserve",
        chatSessionId: "cs_iso_preserve",
        llmStreaming: false,
        messages: [],
        agentTarget: bindingGen2,
        pendingAgentTargetNote: "保留切换便签",
      });
      expect(await runAgent({ userText: "附带图片的临时回合" })).toBe("failed");
      expect(useStore.getState().llmStreaming).toBe(false);
      expect(useStore.getState().agentTarget).toEqual(bindingGen2);
      expect(useStore.getState().pendingAgentTargetNote).toBe("保留切换便签");
      expect(useStore.getState().messages).toEqual([]);
      expect(toastSpy).toHaveBeenCalledWith("error", expect.any(String));
      expect(toastSpy).not.toHaveBeenCalledWith("error", expect.stringContaining("失效"));

      // [B3] 本机配置编辑续跑（host + agentTargetOverride: null）不继承有效全局远端绑定、不消费切换便签。
      invokeMock.mockClear();
      invokeMock.mockImplementation(async (cmd) => (cmd === "llm_chat" ? "m_host_resume" : undefined));
      useStore.setState({
        currentConversationId: "conv_cfg_resume_host",
        chatSessionId: "cs_cfg_resume_host",
        llmStreaming: false,
        agentTarget: bindingGen2,
        pendingAgentTargetNote: "保留切换便签",
      });
      expect(
        await runAgent({
          userText: "配置编辑已允许，请继续",
          messageKind: "host",
          agentTargetOverride: null,
        }),
      ).toBe("started");
      const chatCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
      expect(chatCall).toBeDefined();
      expect((chatCall![1] as { args: { agent_target?: unknown } }).args.agent_target).toBeUndefined();
      expect(useStore.getState().agentTarget).toEqual(bindingGen2);
      expect(useStore.getState().pendingAgentTargetNote).toBe("保留切换便签");

      // P2-FE-5 (#9-TS): tabId 为 remote:<dev>:<tab> 但缺 deviceId 时也必须 fail-closed 拦截并清理全局绑定与便签
      toastSpy.mockClear();
      invokeMock.mockClear();
      useStore.setState({
        currentConversationId: "conv_stale_4",
        chatSessionId: "cs_stale_4",
        llmStreaming: false,
        agentTarget: {
          tabId: "remote:dev-b:t1",
          agentId: "kimi-code",
          displayName: "Kimi Code",
          label: "Kimi Code #1",
          generation: "gen-2",
        },
        pendingAgentTargetNote: "corrupted-note",
      });
      const outcomeMissingDevice = await runAgent({ userText: "缺 deviceId 测试" });
      expect(outcomeMissingDevice).toBe("failed");
      expect(useStore.getState().llmStreaming).toBe(false);
      expect(invokeMock.mock.calls.some((c) => c[0] === "llm_chat")).toBe(false);
      expect(useStore.getState().agentTarget).toBeNull();
      expect(useStore.getState().pendingAgentTargetNote).toBeNull();
      expect(toastSpy).toHaveBeenCalledWith("error", expect.stringContaining("失效"));
    } finally {
      toastSpy.mockRestore();
      __resetRunningAgentsForTests();
    }
  });

  it("runAgent flushes chatSessionId and currentConversationId synchronously with recovery ticket", async () => {
    useStore.getState().startNewChatSession();
    const expectedSessionId = useStore.getState().chatSessionId;
    useStore.setState({ currentConversationId: "" });
    useStore.getState().setShellConfig({ sessionId: "sh_flush_1" });

    vi.useFakeTimers();
    try {
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "llm_new_conversation") return "conv_sync_flush";
        if (cmd === "llm_conv_busy") return false;
        if (cmd === "llm_chat") return undefined;
        return undefined;
      });
      const outcome = await runAgent({ userText: "同步落盘测试" });
      expect(outcome).toBe("started");
      const persisted = JSON.parse(localStorage.getItem("kaya") || "null");
      expect(persisted?.state?.chatSessionId).toBe(expectedSessionId);
      expect(persisted?.state?.currentConversationId).toBe("conv_sync_flush");
    } finally {
      vi.useRealTimers();
    }
  });

  it("Coding AGY readOnlyReport 给 user-input 审计打标 desktopOnlyLocalAgy 并传递 true 给 setTurnContext；普通回合与非 AGY 汇报不打标", async () => {
    const captured: Array<{ kind: string; desktopOnlyLocalAgy?: boolean }> = [];
    setAuditAppendFn(async (_sid, event) => {
      captured.push(event as { kind: string; desktopOnlyLocalAgy?: boolean });
    });
    const { applyAgentStatusSnapshot, __resetRunningAgentsForTests } = await import("../runningAgents");
    try {
      // 1. Coding AGY readOnlyReport（payload 提及 antigravity-cli）→ 审计 user-input 打标，setTurnContext 末参 true
      useStore.setState({
        currentConversationId: "conv_agy_rep_audit",
        chatSessionId: "cs_agy_rep_audit",
        llmStreaming: false,
      });
      useStore.getState().setShellConfig({ sessionId: "sid_agy" });
      await runAgent({
        userText: '[host] Coding read-only report: [{"tab_id":"tab-agy","agent_id":"antigravity-cli","read_only":true}]',
        messageKind: "host",
        readOnlyReport: true,
      });
      const agyUi = await waitForAudit(captured, "user-input");
      expect(agyUi?.desktopOnlyLocalAgy).toBe(true);
      expect(llmEventListenerMock.setTurnContext).toHaveBeenLastCalledWith(
        "cs_agy_rep_audit",
        "conv_agy_rep_audit",
        expect.any(Number),
        undefined,
        undefined,
        true,
        "turn-mock-1",
        true,
      );

      // 2. readOnlyReport=true 且仅内存 runningAgents 存在本机 AGY（文本未提 antigravity-cli）→ 同样打标
      captured.length = 0;
      useStore.setState({ llmStreaming: false });
      useStore.getState().setTerminalTabs([
        {
          id: "tab_agy_live",
          layout: { kind: "leaf", paneId: "tab-agy-live" },
          panes: {
            "tab-agy-live": {
              id: "tab-agy-live",
              sessionId: "",
              title: "tab-agy-live",
              cwd: "~",
              hasForeground: false,
              status: "alive",
              createdAt: 1,
            },
          },
          activePaneId: "tab-agy-live",
          createdAt: 1,
        },
      ]);
      applyAgentStatusSnapshot([
        {
          tab_id: "tab-agy-live",
          agent_id: "antigravity-cli",
          display_name: "Antigravity CLI",
          state: "running",
          excerpt: "",
          options: [],
        },
      ]);
      await runAgent({
        userText: '[host] Coding read-only report: [{"tab_id":"tab-claude","agent_id":"claude-code","state":"idle"}]',
        messageKind: "host",
        readOnlyReport: true,
      });
      const liveUi = await waitForAudit(captured, "user-input");
      expect(liveUi?.desktopOnlyLocalAgy).toBe(true);

      // 3. 普通非 AGY 回合（即便本机存在活跃 AGY）→ user-input 不打 desktopOnlyLocalAgy，由工具回执决定是否打标
      captured.length = 0;
      useStore.setState({ llmStreaming: false });
      await runAgent({ userText: "ordinary user turn" });
      const ordinaryUi = await waitForAudit(captured, "user-input");
      expect(ordinaryUi?.desktopOnlyLocalAgy).toBeUndefined();
      expect(llmEventListenerMock.setTurnContext).toHaveBeenLastCalledWith(
        "cs_agy_rep_audit",
        "conv_agy_rep_audit",
        expect.any(Number),
        undefined,
        undefined,
        false,
        "turn-mock-1",
        false,
      );
    } finally {
      useStore.getState().setTerminalTabs([]);
      __resetRunningAgentsForTests();
      setAuditAppendFn(null);
    }
  });
});
