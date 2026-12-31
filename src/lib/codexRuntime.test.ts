// P1a Task 8: Codex Chat 前端状态、回合边界切换、
// 兼容性查询与 wire 集成单测。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { invokeMock } from "../test/setup";
import { useStore } from "./store";
import {
  fetchCodexRuntimeStatus,
  fetchCodexModelCompatibility,
  shutdownIdleCodexRuntime,
  switchChatModel,
  lookupModelCompat,
  parseCodexRuntimeErrorCode,
  formatCodexRuntimeError,
  type CodexModelCompatEntry,
  type CodexRuntimeStatus,
  type PrepareSwitchResult,
} from "./codexRuntime";
import { buildChatOptions, llmChat } from "./llmClient";
import { runAgent, stopAgent } from "./llm";
import { newChatSession } from "./newChatSession";
import * as llmEventListenerMock from "./llmEventListener";

vi.mock("./llmEventListener", () => ({
  setActiveConversationId: vi.fn(),
  setTurnContext: vi.fn(() => "turn-codex-1"),
  createTurnId: vi.fn(() => "turn-codex-1"),
  getRecoveredDesktopTurn: vi.fn(() => null),
  clearTurnContext: vi.fn(),
  releaseTurnContext: vi.fn(),
  markPendingUserCommit: vi.fn(),
  getCurrentInlineOptimizeAgent: vi.fn(),
  noteInlineOptimizeTurnStart: vi.fn(),
  createInlineAttemptId: vi.fn(() => "attempt-codex-1"),
  notifyInlineOptimizeTurnAborted: vi.fn(),
  abandonFailedTurnWindow: vi.fn(),
  beginDesktopTurn: vi.fn(),
  releasePendingDesktopTurn: vi.fn(),
}));

vi.mock("./codingMode", () => ({
  clearCodingModeForNewSession: vi.fn(),
}));

beforeEach(() => {
  localStorage.clear();
  useStore.setState(useStore.getInitialState());
  invokeMock.mockReset();
  invokeMock.mockImplementation(async () => undefined);
  vi.mocked(llmEventListenerMock.releaseTurnContext).mockClear();
  vi.mocked(llmEventListenerMock.abandonFailedTurnWindow).mockClear();
});

describe("codexRuntime IPC 包装与回合边界切换", () => {
  it("fetchCodexRuntimeStatus 与 fetchCodexModelCompatibility 走无参 singleton IPC", async () => {
    const mockStatus: CodexRuntimeStatus = {
      available: true,
      reason_code: "ready",
      platform_supported: true,
      sidecar_verified: true,
      gateway_running: true,
      active_domains: 1,
      max_domains: 4,
      pinned_version: "codex-cli 0.169.0+kaya.p0.1",
    };
    const mockCompat: CodexModelCompatEntry[] = [
      {
        provider_id: "builtin",
        model_id: "",
        is_builtin: true,
        status: "unsupported",
        reason_code: "builtin_chat_unsupported",
        usable_in_codex: false,
      },
    ];
    invokeMock.mockResolvedValueOnce(mockStatus);
    invokeMock.mockResolvedValueOnce(mockCompat);

    const status = await fetchCodexRuntimeStatus();
    const compat = await fetchCodexModelCompatibility();
    expect(status).toEqual(mockStatus);
    expect(compat).toEqual(mockCompat);
    expect(invokeMock).toHaveBeenNthCalledWith(1, "codex_runtime_status", undefined);
    expect(invokeMock).toHaveBeenNthCalledWith(
      2,
      "codex_runtime_model_compatibility",
      undefined,
    );
  });

  it("R1-13: shutdownIdleCodexRuntime 触发 codex_runtime_shutdown_idle 且吞掉同步与异步异常", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    expect(() => shutdownIdleCodexRuntime()).not.toThrow();
    expect(invokeMock).toHaveBeenCalledWith("codex_runtime_shutdown_idle", undefined);

    invokeMock.mockRejectedValueOnce(new Error("shutdown failed"));
    expect(() => shutdownIdleCodexRuntime()).not.toThrow();

    invokeMock.mockImplementationOnce(() => {
      throw new Error("sync failure");
    });
    expect(() => shutdownIdleCodexRuntime()).not.toThrow();

    invokeMock.mockReturnValueOnce(undefined as never);
    expect(() => shutdownIdleCodexRuntime()).not.toThrow();
  });

  it("switchChatModel 的 preserveConversation 只校验并保留原会话", async () => {
    const model = {
      ...useStore.getState().modelProfiles[0]!,
      id: "p_aaaa0001:gpt-test",
      kind: "byok" as const,
      model: "gpt-test",
      reasoningModel: "gpt-test",
    };
    useStore.setState({
      modelProfiles: [model],
      activeModelId: "m_legacy",
      currentConversationId: "c_keep",


      llmStreaming: false,
    });
    invokeMock.mockResolvedValueOnce({
      conversation_id: "c_rotated",
      handoff_summary: "must-not-be-carried",
      handoff_id: "handoff-rotated",
      summary_redactions: 0,
    });

    const result = await switchChatModel(model, "sk-1", () => true, {
      preserveConversation: true,
    });

    expect(result).toEqual({ ok: true, summaryRedactions: 0 });
    expect(invokeMock).toHaveBeenCalledWith("codex_runtime_prepare_switch", {
      args: {
        old_conversation_id: "c_keep",
        target_runtime: "codex",
        target_model: {
          builtin: false,
          provider_id: "p_aaaa0001",
          model_id: "gpt-test",
        },
        carry_summary: false,
        validate_only: true,
      },
    });
    expect(useStore.getState().activeModelId).toBe(model.id);
    expect(useStore.getState().currentConversationId).toBe("c_keep");
    expect(useStore.getState().pendingHandoffSummary).toBeNull();
    expect(useStore.getState().pendingHandoffId).toBeNull();
  });

  it.each(["success", "compatibility failure"])("ignores a stale switch reply after the same model's route changes (%s)", async (reply) => {
    const profile = {
      ...useStore.getState().modelProfiles[0]!,
      id: "p_aaaa0001:gpt-test", kind: "byok" as const, model: "gpt-test",
    };
    useStore.setState({ modelProfiles: [profile], activeModelId: profile.id, currentConversationId: "c_keep" });
    let finish!: () => void;
    invokeMock.mockImplementationOnce(() => new Promise<PrepareSwitchResult>((resolve, reject) => {
      finish = () => {
        if (reply === "success") resolve({ conversation_id: "c_new", handoff_summary: "late summary", summary_redactions: 0 });
        else reject("codex_runtime:sidecar_missing");
      };
    }));
    const switching = switchChatModel(profile, "", () => true);
    useStore.setState({ modelProfiles: [{ ...profile, baseUrl: "https://new.example.test/v1" }] });
    useStore.setState({ modelProfiles: [profile] });
    finish();
    expect(await switching).toEqual({ ok: false, reasonCode: "turn_in_progress" });
    expect(useStore.getState()).toMatchObject({ currentConversationId: "c_keep", pendingHandoffSummary: null });
  });


  it.each(["turn", "compact", "workspace", "stop"])("模型切换期间的 %s 变动使旧回执失效", async (event) => {
    const model = { ...useStore.getState().modelProfiles[0]!, id: "p_provider:sample", kind: "byok" as const, model: "sample" };
    useStore.setState({ modelProfiles: [model], activeModelId: "builtin", currentConversationId: "old" });
    let finish!: () => void;
    invokeMock.mockImplementationOnce(() => new Promise<PrepareSwitchResult>((resolve) => {
      finish = () => resolve({ conversation_id: "late", handoff_summary: "stale", summary_redactions: 0 });
    }));
    const pending = switchChatModel(model, "", () => true);
    expect(await switchChatModel(model, "", () => true)).toMatchObject({ok:false, reasonCode:"switch_in_progress"});
    if (event === "turn") {
      useStore.getState().setLLMStreaming(true);
      useStore.getState().setLLMStreaming(false);
    } else if (event === "compact") {
      useStore.getState().setCompactInProgress(true);
      useStore.getState().setCompactInProgress(false);
    } else if (event === "workspace") {
      useStore.getState().setChatWorkspace({project_id:"p", revision:"1", grant_revision:"1", canonical_root:"/tmp/a"});
    } else stopAgent();
    finish();
    expect(await pending).toEqual({ok:false, reasonCode:"turn_in_progress"});
    expect(useStore.getState().activeModelId).toBe("builtin");
    expect(useStore.getState().pendingHandoffSummary).toBeNull();
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd.startsWith("memory_"))).toHaveLength(0);
  });
});

describe("lookupModelCompat 与错误解析/格式化", () => {
  const entries: CodexModelCompatEntry[] = [
    {
      provider_id: "builtin",
      model_id: "",
      is_builtin: true,
      status: "unsupported",
      reason_code: "builtin_chat_unsupported",
      usable_in_codex: false,
    },
    {
      provider_id: "p_ds000001",
      model_id: "deepseek-v4.1-flash",
      is_builtin: false,
      status: "verified",
      reason_code: "verified_native_responses",
      usable_in_codex: true,
    },
    {
      provider_id: "ollama",
      model_id: "qwen2.5:7b",
      is_builtin: false,
      status: "limited",
      reason_code: "adapter_responses_to_chat",
      usable_in_codex: true,
    },
  ];

  it("匹配 builtin、v2 compound id、含冒号 model id 以及无冒号裸 id", () => {
    expect(lookupModelCompat(entries, "builtin", true)?.reason_code).toBe(
      "builtin_chat_unsupported",
    );
    expect(
      lookupModelCompat(entries, "p_ds000001:deepseek-v4.1-flash", false)?.status,
    ).toBe("verified");
    // 按首个冒号切分，模型 id 本身含冒号也能精准匹配
    expect(lookupModelCompat(entries, "ollama:qwen2.5:7b", false)?.status).toBe(
      "limited",
    );
    // 裸 id 兜底匹配 model_id
    expect(lookupModelCompat(entries, "deepseek-v4.1-flash", false)?.status).toBe(
      "verified",
    );
    expect(lookupModelCompat(entries, "p_missing:nope", false)).toBeNull();
  });

  it("parseCodexRuntimeErrorCode 解析各种包装形态，非 codex 错误返回 null", () => {
    expect(parseCodexRuntimeErrorCode("codex_runtime:gateway_unavailable")).toBe(
      "gateway_unavailable",
    );
    expect(
      parseCodexRuntimeErrorCode(new Error("Error: codex_runtime:turn_in_progress")),
    ).toBe("turn_in_progress");
    expect(parseCodexRuntimeErrorCode("entitlement: not logged in")).toBeNull();
    expect(parseCodexRuntimeErrorCode("upstream 500")).toBeNull();
    expect(parseCodexRuntimeErrorCode(null)).toBeNull();
  });

  it("formatCodexRuntimeError 优先使用 i18n，缺键时回落可读中文提示", () => {
    const missT = (key: string) => key;
    const msg = formatCodexRuntimeError("gateway_unavailable", missT);
    expect(msg).not.toContain("chat:codexRuntime");
    expect(msg).toContain("网关");

    const hitT = (key: string) =>
      key === "chat:codexRuntime.errors.gateway_unavailable"
        ? "Localized gateway error"
        : key;
    expect(formatCodexRuntimeError("gateway_unavailable", hitT)).toBe(
      "Localized gateway error",
    );
  });
});

describe("llmClient 与 llm.ts Codex wire 集成", () => {
  it("llmChat 缺省与显式请求都发送 Codex，交接摘要仍按需提供", async () => {
    invokeMock.mockResolvedValueOnce("u_kaya");
    await llmChat("conv_k", "hi", {
      model: "deepseek-v4-flash",
      thinkingEnabled: false,
      apiKey: "sk-k",
      chatSessionId: "s_k",
      debugCapture: false,
      handoffSummary: "",
    });
    const kayaPayload = invokeMock.mock.calls[0][1] as {
      args: { options: Record<string, unknown>; handoff_summary?: unknown };
    };
    expect(kayaPayload.args.options.runtime).toBe("codex");
    expect("handoff_summary" in kayaPayload.args).toBe(false);

    invokeMock.mockResolvedValueOnce("u_codex");
    await llmChat("conv_c", "hi codex", {
      model: "deepseek-v4.1-flash",
      thinkingEnabled: false,
      apiKey: "",
      providerId: "p_ds000001",
      chatSessionId: "s_c",
      debugCapture: false,
      runtime: "codex",
      handoffSummary: "交接摘要文本",
    });
    const codexPayload = invokeMock.mock.calls[1][1] as {
      args: { options: Record<string, unknown>; handoff_summary?: unknown };
    };
    expect(codexPayload.args.options.runtime).toBe("codex");
    expect(codexPayload.args.handoff_summary).toBe("交接摘要文本");
  });


  it("新会话和旧偏好恢复后始终使用 Codex，历史交接不跨新会话", () => {
    useStore.setState({ pendingHandoffSummary: "old", currentConversationId: "old" });
    newChatSession();
    expect(useStore.getState().pendingHandoffSummary).toBeNull();
    expect(buildChatOptions().runtime).toBe("codex");
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd.startsWith("memory_"))).toHaveLength(0);
  });

  it("host 和用户回合均不回传摘要，IPC 受理不消费交接", async () => {
    useStore.setState({


      currentConversationId: "c_codex_run",
      chatSessionId: "s_codex_run",
      pendingHandoffSummary: "handoff-for-user-turn",
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        model: "deepseek-v4.1-flash",
      },
      modelProfiles: [
        {
          id: "p_ds000001:deepseek-v4.1-flash",
          kind: "byok",
          name: "DeepSeek",
          baseUrl: "https://api.deepseek.com/v1",
          model: "deepseek-v4.1-flash",
          reasoningModel: "",
          thinking: false,
          maxContextMessages: 50,
        },
      ],
      activeModelId: "p_ds000001:deepseek-v4.1-flash",
    });

    // 1. host 回合不发送也不消费 pendingHandoffSummary
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_conv_busy") return false;
      if (cmd === "llm_chat") return "u_host_1";
      return undefined;
    });
    await runAgent({ userText: "host check", messageKind: "host" });
    const hostCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const hostArgs = (hostCall![1] as { args: Record<string, unknown> }).args;
    expect("handoff_summary" in hostArgs).toBe(false);
    expect(useStore.getState().pendingHandoffSummary).toBe("handoff-for-user-turn");

    // 2. 用户回合提交 IPC 不代表模型已经接纳交接。
    useStore.setState({ llmStreaming: false });
    invokeMock.mockClear();
    let resolveChat!: (v: string) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") {
        return new Promise<string>((resolve) => {
          resolveChat = resolve;
        });
      }
      return undefined;
    });

    const pendingTurn = runAgent({ userText: "hello codex" });
    await vi.waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("llm_chat", expect.anything()),
    );
    // resolve 前尚未清空
    expect(useStore.getState().pendingHandoffSummary).toBe("handoff-for-user-turn");
    const userCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    const userArgs = (
      userCall![1] as {
        args: { options: Record<string, unknown>; handoff_summary?: string };
      }
    ).args;
    expect(userArgs.options.runtime).toBe("codex");
    expect(userArgs.handoff_summary).toBeUndefined();

    resolveChat("u_codex_1");
    expect(await pendingTurn).toBe("started");
    expect(useStore.getState().pendingHandoffSummary).toBe("handoff-for-user-turn");
  });

  it("runAgent 前置拒绝 codex_runtime: 时保留 pendingHandoffSummary、不改用户模型并推友好 warning", async () => {
    useStore.setState({


      currentConversationId: "c_codex_fail",
      chatSessionId: "s_codex_fail",
      pendingHandoffSummary: "preserve-on-preflight-reject",
      activeModelId: "builtin",
      llm: {
        ...useStore.getInitialState().llm,
        provider: "yunhou",
        model: "deepseek-v4-flash",
      },
      messages: [],
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") {
        throw new Error("codex_runtime:builtin_chat_unsupported");
      }
      return undefined;
    });

    const outcome = await runAgent({ userText: "test preflight reject" });
    expect(outcome).toBe("failed");
    expect(useStore.getState().llmStreaming).toBe(false);
    // 必须释放入口登记的 listener turn 上下文（连带清理 recovery ticket 与 pending user commit）
    expect(llmEventListenerMock.releaseTurnContext).toHaveBeenCalledWith(
      "c_codex_fail",
    );
    // 前置拒绝未消耗交接摘要，用户切完模型后仍可带入
    expect(useStore.getState().pendingHandoffSummary).toBe(
      "preserve-on-preflight-reject",
    );
    // 绝不静默切换用户选中的模型或运行时
    expect(useStore.getState().activeModelId).toBe("builtin");
    expect(useStore.getState().llm.model).toBe("deepseek-v4-flash");
    const warn = useStore.getState().messages.at(-1);
    expect(warn?.role).toBe("system");
    expect(warn?.kind).toBe("warning");
    expect(warn?.content).toContain("内置模型");
    expect(warn?.content).not.toContain("codex_runtime:");
  });

  it("runAgent 识别结构化 { message: 'codex_runtime:...' } 拒绝对象并释放 turn 上下文", async () => {
    useStore.setState({


      currentConversationId: "c_codex_obj_err",
      chatSessionId: "s_codex_obj_err",
      pendingHandoffSummary: "keep-on-obj-err",
      messages: [],
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_chat") {
        throw { kind: "InvokeError", message: "codex_runtime:gateway_unavailable" };
      }
      return undefined;
    });

    const outcome = await runAgent({ userText: "structured rejection" });
    expect(outcome).toBe("failed");
    expect(useStore.getState().llmStreaming).toBe(false);
    expect(llmEventListenerMock.releaseTurnContext).toHaveBeenCalledWith(
      "c_codex_obj_err",
    );
    expect(useStore.getState().pendingHandoffSummary).toBe("keep-on-obj-err");
    const warn = useStore.getState().messages.at(-1);
    expect(warn?.role).toBe("system");
    expect(warn?.kind).toBe("warning");
    expect(warn?.content).toContain("网关");
    expect(warn?.content).not.toContain("codex_runtime:");
  });

  it("stopAgent 清空 pendingHandoffSummary，避免陈旧状态泄漏到中止后的新对话", () => {
    useStore.setState({
      currentConversationId: "c_stopping",
      llmStreaming: true,
      pendingHandoffSummary: "stale-handoff-to-clear",

    });

    stopAgent();

    expect(useStore.getState().pendingHandoffSummary).toBeNull();
    expect(useStore.getState().currentConversationId).toBe("");
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it("runAgent 只读汇报不携带也不消耗 pendingHandoffSummary；inline 回合错误打 hiddenInChat；切会话后不落横幅", async () => {
    // 1. readOnlyReport 不发送也不清空 pendingHandoffSummary
    useStore.setState({


      currentConversationId: "c_ro",
      chatSessionId: "s_ro",
      pendingHandoffSummary: "keep-across-readonly-report",
    });
    invokeMock.mockResolvedValueOnce("u_ro");
    await runAgent({ userText: "status check", readOnlyReport: true });
    const roCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect("handoff_summary" in (roCall![1] as { args: Record<string, unknown> }).args).toBe(false);
    expect(useStore.getState().pendingHandoffSummary).toBe("keep-across-readonly-report");

    // 1b. inlineOptimizeAgent 隐藏分析回合即使成功也不携带、不消费 pendingHandoffSummary
    useStore.setState({
      llmStreaming: false,


      currentConversationId: "c_inline_ok",
      chatSessionId: "s_inline_ok",
      pendingHandoffSummary: "keep-across-inline-optimize",
    });
    invokeMock.mockClear();
    invokeMock.mockResolvedValueOnce("u_inline_ok");
    const inlineOkOutcome = await runAgent({
      userText: "optimize config",
      inlineOptimizeAgent: "claude-code",
    });
    expect(inlineOkOutcome).toBe("started");
    const inlineOkCall = invokeMock.mock.calls.find((c) => c[0] === "llm_chat");
    expect(
      "handoff_summary" in (inlineOkCall![1] as { args: Record<string, unknown> }).args,
    ).toBe(false);
    expect(useStore.getState().pendingHandoffSummary).toBe("keep-across-inline-optimize");

    // 2. inlineOptimizeAgent 的 codex_runtime: 错误横幅带 hiddenInChat: true
    useStore.setState({
      llmStreaming: false,
      messages: [],
      chatSessionId: "s_inline",
      currentConversationId: "c_inline",
    });
    invokeMock.mockRejectedValueOnce("codex_runtime:gateway_unavailable");
    const inlineOutcome = await runAgent({
      userText: "optimize",
      inlineOptimizeAgent: "codex",
    });
    expect(inlineOutcome).toBe("failed");
    const inlineWarn = useStore.getState().messages.at(-1);
    expect(inlineWarn?.kind).toBe("warning");
    expect(inlineWarn?.hiddenInChat).toBe(true);

    // 3. invoke 挂起期间切会话后，迟到的 codex_runtime: 拒绝不向新会话推送横幅
    let rejectStale!: (err: unknown) => void;
    invokeMock.mockImplementationOnce(
      () =>
        new Promise<string>((_res, rej) => {
          rejectStale = rej;
        }),
    );
    useStore.setState({
      llmStreaming: false,
      messages: [],
      chatSessionId: "s_before_switch",
      currentConversationId: "c_before_switch",
    });
    const staleTurn = runAgent({ userText: "in-flight" });
    await vi.waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("llm_chat", expect.anything()),
    );
    useStore.getState().startNewChatSession();
    rejectStale("codex_runtime:gateway_unavailable");
    expect(await staleTurn).toBe("failed");
    expect(useStore.getState().messages).toHaveLength(0);
    expect(useStore.getState().llmStreaming).toBe(false);
  });

  it.each(["interrupted", "system_config_unverified"])("同一会话 stopAgent 后迟到的 %s 保留投影，当前回合仍推送友好提示", async (code) => {
    let rejectInterrupted!: (err: unknown) => void;
    invokeMock.mockImplementationOnce(
      () =>
        new Promise<string>((_res, rej) => {
          rejectInterrupted = rej;
        }),
    );
    useStore.setState({
      llmStreaming: false,


      messages: [],
      chatSessionId: "s_same_session_stop",
      currentConversationId: "c_same_session_stop",
    });

    const stoppedTurn = runAgent({ userText: "in-flight stop" });
    await vi.waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("llm_chat", expect.anything()),
    );
    stopAgent();
    const msgsAfterStop = useStore.getState().messages.length;
    rejectInterrupted(`codex_runtime:${code}`);
    expect(await stoppedTurn).toBe("failed");
    expect(useStore.getState().messages).toHaveLength(msgsAfterStop);

    // 当前活跃回合仍会处理后端错误。
    useStore.setState({
      llmStreaming: false,
      messages: [],
      chatSessionId: "s_active_interrupt",
      currentConversationId: "c_active_interrupt",
    });
    invokeMock.mockRejectedValueOnce(`codex_runtime:${code}`);
    expect(await runAgent({ userText: "backend interrupted" })).toBe("failed");
    const warn = useStore.getState().messages.at(-1);
    expect(warn?.role).toBe("system");
    expect(warn?.kind).toBe("warning");
    expect(warn?.content).not.toContain("codex_runtime:");
  });

});
