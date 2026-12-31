import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { invokeMock, sendLlmEvent } from "../../test/setup";
import { useStore } from "../../lib/store";
import { useAuth } from "../../lib/auth";
import { fetchCodexRuntimeStatus, type CodexRuntimeStatus } from "../../lib/codexRuntime";
import { runAgent } from "../../lib/llm";
import {
  __resetLlmListenerForTests,
  registerLlmEventListener,
  setActiveConversationId,
  setTurnContext,
} from "../../lib/llmEventListener";
import { CodexNativeControls } from "../CodexNativeControls";
import { MessageItem } from "../MessageItem";

const BASE_STATUS: CodexRuntimeStatus = {
  available: true,
  reason_code: "ready",
  platform_supported: true,
  sidecar_verified: true,
  gateway_running: true,
  active_domains: 0,
  max_domains: 2,
  pinned_version: "0.178.0",
  native_capabilities_enabled: false,
};

function resetNativeStore() {
  useStore.setState({
    codexRuntimeStatus: null,
    codexPermissionMode: "ask_workspace",
    codexCollaborationMode: "default",
    codexReasoningEffort: "auto",
    codexAllowExternalEcosystem: false,
    llmStreaming: false,
    messages: [],
    currentConversationId: "conv-native-test",
    chatSessionId: "sess-native-test",
    activeModelId: "prov-1:gpt-5",
    modelProfiles: [
      {
        id: "prov-1:gpt-5",
        name: "GPT-5",
        kind: "byok",
        model: "gpt-5",
        reasoningModel: "gpt-5",
        baseUrl: "https://api.example.test/v1",
        thinking: false,
        maxContextMessages: 50,
      },
    ],
    llm: {
      provider: "openai-compatible",
      model: "gpt-5",
      reasoningModel: "gpt-5",
      thinking: false,
      apiKey: "sk-test",
      baseUrl: "https://api.example.test/v1",
      maxContextMessages: 50,
      decisionEnabled: true,
    },
  });
  useAuth.setState({
    snapshot: {
      user_id: "u1",
      provider: "wechat",
      nickname: null,
      email: null,
      status: "active",
      plan: "monthly",
      has_access: true,
      subscription_expires_at: null,
      trial_started_at: null,
      trial_expires_at: null,
      verified_at: "2026-12-01T00:00:00Z",
    },
  });
}

describe("CodexNativeControls 与原生能力门控", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "llm_chat") return "msg-1";
      if (cmd === "codex_runtime_status") return { ...BASE_STATUS, native_capabilities_enabled: true };
      return null;
    });
    resetNativeStore();
  });

  afterEach(() => {
    cleanup();
    __resetLlmListenerForTests();
    resetNativeStore();
  });

  it("native_capabilities_enabled 为 false/缺失时不渲染控件且 llm_chat 不透传原生字段", async () => {
    useStore.setState({
      codexRuntimeStatus: { ...BASE_STATUS, native_capabilities_enabled: false },
      codexPermissionMode: "full_access",
      codexCollaborationMode: "plan",
      codexReasoningEffort: "xhigh",
      codexAllowExternalEcosystem: true,
    });

    const { container } = render(<CodexNativeControls disabled={false} />);
    expect(screen.queryByTestId("codex-native-controls")).toBeNull();
    expect(container.firstChild).toBeNull();

    await runAgent({ userText: "hello world" });
    const chatCall = invokeMock.mock.calls.find(([cmd]) => cmd === "llm_chat");
    expect(chatCall).toBeDefined();
    const opts = (chatCall![1] as { args: { options: Record<string, unknown> } }).args.options;
    expect(opts.codex_permission_mode).toBeUndefined();
    expect(opts.codex_collaboration_mode).toBeUndefined();
    expect(opts.codex_reasoning_effort).toBeUndefined();
    expect(opts.codex_allow_external_ecosystem).toBeUndefined();
  });

  it("native_capabilities_enabled 为 true 时渲染全部控制项，ReadOnly 强制关闭外部生态，普通回合精确透传、host 回合不透传", async () => {
    await fetchCodexRuntimeStatus();
    expect(useStore.getState().codexRuntimeStatus?.native_capabilities_enabled).toBe(true);

    render(<CodexNativeControls disabled={false} />);
    expect(screen.getByTestId("codex-native-controls")).toBeTruthy();

    const permSelect = screen.getByTestId("codex-permission-select") as HTMLSelectElement;
    const ecoToggle = screen.getByTestId("codex-ecosystem-toggle") as HTMLButtonElement;
    const collabToggle = screen.getByTestId("codex-collab-toggle") as HTMLButtonElement;
    const effortSelect = screen.getByTestId("codex-reasoning-select") as HTMLSelectElement;

    expect(permSelect.value).toBe("ask_workspace");
    expect(ecoToggle.getAttribute("aria-checked")).toBe("false");
    expect(collabToggle.getAttribute("aria-pressed")).toBe("false");
    expect(effortSelect.value).toBe("auto");

    fireEvent.change(permSelect, { target: { value: "auto_workspace" } });
    fireEvent.click(ecoToggle);
    fireEvent.click(collabToggle);
    fireEvent.change(effortSelect, { target: { value: "xhigh" } });

    expect(useStore.getState().codexPermissionMode).toBe("auto_workspace");
    expect(useStore.getState().codexAllowExternalEcosystem).toBe(true);
    expect(useStore.getState().codexCollaborationMode).toBe("plan");
    expect(useStore.getState().codexReasoningEffort).toBe("xhigh");

    await runAgent({ userText: "run check" });
    const ordinaryCall = invokeMock.mock.calls.find(([cmd]) => cmd === "llm_chat");
    const ordinaryOpts = (ordinaryCall![1] as { args: { options: Record<string, unknown> } }).args.options;
    expect(ordinaryOpts.codex_permission_mode).toBe("auto_workspace");
    expect(ordinaryOpts.codex_collaboration_mode).toBe("plan");
    expect(ordinaryOpts.codex_reasoning_effort).toBe("xhigh");
    expect(ordinaryOpts.codex_allow_external_ecosystem).toBe(true);

    // 切到 read_only 时自动撤回外部生态授权并禁用开关
    fireEvent.change(permSelect, { target: { value: "read_only" } });
    expect(useStore.getState().codexAllowExternalEcosystem).toBe(false);
    expect(ecoToggle.disabled).toBe(true);
    expect(ecoToggle.getAttribute("aria-checked")).toBe("false");
    useStore.getState().setCodexAllowExternalEcosystem(true);
    expect(useStore.getState().codexAllowExternalEcosystem).toBe(false);

    // host / readOnlyReport 回合绝不透传原生权限档位
    invokeMock.mockClear();
    useStore.setState({ llmStreaming: false });
    await runAgent({ userText: "auto report", messageKind: "host", readOnlyReport: true });
    const hostCall = invokeMock.mock.calls.find(([cmd]) => cmd === "llm_chat");
    expect(hostCall).toBeDefined();
    const hostOpts = (hostCall![1] as { args: { options: Record<string, unknown> } }).args.options;
    expect(hostOpts.codex_permission_mode).toBeUndefined();
    expect(hostOpts.codex_allow_external_ecosystem).toBeUndefined();
  });

  it("tool_call_output_delta 流式追加输出、截断保底并在 MessageItem 渲染原生工具预览", async () => {
    const unlisten = await registerLlmEventListener();
    const convId = "conv-native-stream";
    setActiveConversationId(convId);
    useStore.setState({ currentConversationId: convId, llmStreaming: true });
    const turnId = setTurnContext("sess-native-stream", convId, Date.now());

    sendLlmEvent({
      kind: "tool_call_started",
      conversation_id: convId,
      message_id: "m-1",
      tool_call_id: "tc-cmd",
      name: "commandExecution",
      args: { command: "cargo test -p kaya-core" },
      turn_id: turnId,
      turn_origin: "desktop",
      ts: 1000,
    });
    sendLlmEvent({
      kind: "tool_call_output_delta",
      conversation_id: convId,
      message_id: "m-1",
      tool_call_id: "tc-cmd",
      delta: "running 1 test\n",
      turn_id: turnId,
      turn_origin: "desktop",
      ts: 1001,
    });
    sendLlmEvent({
      kind: "tool_call_output_delta",
      conversation_id: convId,
      message_id: "m-1",
      tool_call_id: "tc-cmd",
      delta: "test result: ok.\n",
      turn_id: turnId,
      turn_origin: "desktop",
      ts: 1002,
    });

    const runningMsg = useStore.getState().messages.find((m) => m.toolCalls?.some((t) => t.id === "tc-cmd"));
    expect(runningMsg?.toolCalls?.[0]?.output).toBe("running 1 test\ntest result: ok.\n");

    const { rerender } = render(<MessageItem m={runningMsg!} />);
    expect(screen.getByText("cargo test -p kaya-core")).toBeTruthy();
    expect(screen.getByText(/test result: ok\./)).toBeTruthy();

    // 若 completed 的 output 为空，保留已流式累积的输出
    sendLlmEvent({
      kind: "tool_call_completed",
      conversation_id: convId,
      message_id: "m-1",
      tool_call_id: "tc-cmd",
      result: { output: "", metadata: { exitCode: 0 } },
      error: null,
      stage: "exec",
      turn_id: turnId,
      turn_origin: "desktop",
      ts: 1010,
    });
    const doneMsg = useStore.getState().messages.find((m) => m.id === runningMsg!.id)!;
    expect(doneMsg.toolCalls?.[0]?.status).toBe("done");
    expect(doneMsg.toolCalls?.[0]?.output).toBe("running 1 test\ntest result: ok.\n");
    rerender(<MessageItem m={doneMsg} />);
    expect(screen.getByText(/test result: ok\./)).toBeTruthy();

    // 超过 50_000 字符上限时截断并置 outputTruncated
    useStore.getState().setToolCall(doneMsg.id, {
      id: "tc-big",
      name: "commandExecution",
      args: { command: "yes" },
      status: "running",
      startedAt: 2000,
    });
    useStore.getState().appendToolCallOutput(doneMsg.id, "tc-big", "a".repeat(60_000));
    const bigTc = useStore.getState().messages.find((m) => m.id === doneMsg.id)?.toolCalls?.find((t) => t.id === "tc-big");
    expect(bigTc?.output?.length).toBe(50_000);
    expect(bigTc?.outputTruncated).toBe(true);

    unlisten();
  });

  it("MessageItem 对 null / 非字符串工具参数安全渲染且保留合法命令预览", () => {
    const msg = {
      id: "m-malformed",
      role: "assistant" as const,
      content: "",
      createdAt: 1000,
      toolCalls: [
        {
          id: "tc-null-args",
          name: "run_shell",
          args: null as unknown as Record<string, unknown>,
          status: "done" as const,
          startedAt: 1000,
        },
        {
          id: "tc-num-query",
          name: "webSearch",
          args: { query: 123 } as unknown as Record<string, unknown>,
          status: "done" as const,
          startedAt: 1001,
        },
        {
          id: "tc-mixed-paths",
          name: "fileChange",
          args: { paths: [42, "src/app.ts", null] } as unknown as Record<string, unknown>,
          status: "done" as const,
          startedAt: 1002,
        },
        {
          id: "tc-valid-cmd",
          name: "commandExecution",
          args: { command: "git status" },
          status: "done" as const,
          startedAt: 1003,
        },
      ],
    };

    const { container } = render(<MessageItem m={msg} />);
    const previews = Array.from(container.querySelectorAll(".tc-cmd-preview")).map((el) => el.textContent);
    expect(previews).toEqual(["src/app.ts", "git status"]);
  });
});
