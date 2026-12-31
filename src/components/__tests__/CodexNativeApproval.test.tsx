import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { invokeMock, listenMock } from "../../test/setup";
import { useStore } from "../../lib/store";
import { clearRecoveryTicket, ownerViewId, saveRecoveryTicket } from "../../lib/turnRecovery";
import { CodexNativeApproval } from "../CodexNativeApproval";

const currentId = () => ({
  process_epoch: "epoch-1",
  runtime_turn_id: "rt-1",
  turn_id: "turn-1",
  turn_origin: "desktop",
  chat_session_id: "sess-1",
  conversation_id: "conv-1",
  owner_view_id: ownerViewId(),
  inline_optimize_attempt_id: null,
});

function emit(payload: unknown, event = "codex-native-interaction-request") {
  const handler = listenMock.mock.calls.find(([key]) => key === event)?.[1];
  if (!handler) throw new Error(`missing listener ${event}`);
  act(() => handler({ payload }));
}

describe("CodexNativeApproval 全 5 类交互审批与归属保护", () => {
  beforeEach(async () => {
    Object.defineProperty(HTMLDialogElement.prototype, "showModal", { configurable: true, value() { this.open = true; } });
    Object.defineProperty(HTMLDialogElement.prototype, "close", { configurable: true, value() { this.open = false; } });
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(true);
    useStore.setState({ currentConversationId: "conv-1", chatSessionId: "sess-1", llmStreaming: true });
    saveRecoveryTicket(currentId());
    render(<CodexNativeApproval />);
    await waitFor(() =>
      expect(listenMock).toHaveBeenCalledWith("codex-native-interaction-request", expect.any(Function)),
    );
  });

  afterEach(() => {
    cleanup();
    clearRecoveryTicket();
    useStore.setState({ llmStreaming: false, currentConversationId: "" });
    Reflect.deleteProperty(HTMLDialogElement.prototype, "showModal");
    Reflect.deleteProperty(HTMLDialogElement.prototype, "close");
  });

  it("处理 command_execution_approval 且严格遵守 available_decisions（humanCommand 不展示 acceptForSession）", async () => {
    emit({
      ticket_id: "t-cmd",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "command_execution_approval",
      payload: {
        approval_kind: "humanCommand",
        command: "git push origin main",
        cwd: "/repo",
        reason: "needs review",
        available_decisions: ["accept", "decline", "cancel"],
      },
    });
    expect(screen.getByRole("dialog")).toHaveTextContent("git push origin main");
    expect(screen.queryByTestId("native-cmd-acceptForSession")).toBeNull();
    fireEvent.click(screen.getByTestId("native-cmd-accept"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-cmd",
        identity: currentId(),
        response: { kind: "command_execution", decision: "accept" },
      },
    });
  });

  it("B1: 空 available_decisions、仅允许 accept 及宿主返回 false 时绝不伪造决策或丢弃待决弹窗", async () => {
    // 1. 空集合仅提供安全取消按钮，不伪造 decline / accept
    emit({
      ticket_id: "t-empty",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "command_execution_approval",
      payload: { command: "echo empty", available_decisions: [] },
    });
    expect(screen.queryByTestId("native-cmd-accept")).toBeNull();
    expect(screen.queryByTestId("native-cmd-decline")).toBeNull();
    expect(screen.getByTestId("native-cmd-cancel")).toBeTruthy();
    fireEvent.click(screen.getByTestId("native-cmd-cancel"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: { ticket_id: "t-empty", identity: currentId(), response: { kind: "command_execution", decision: "cancel" } },
    });

    // 2. 仅允许 accept 时不展示 decline，Esc 发送 cancel 安全终结
    emit({
      ticket_id: "t-accept-only",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "command_execution_approval",
      payload: { command: "echo only", available_decisions: ["accept"] },
    });
    expect(screen.queryByTestId("native-cmd-decline")).toBeNull();
    expect(screen.getByTestId("native-cmd-accept")).toBeTruthy();
    fireEvent(screen.getByRole("dialog"), new Event("cancel", { cancelable: true }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: { ticket_id: "t-accept-only", identity: currentId(), response: { kind: "command_execution", decision: "cancel" } },
    });

    // 3. 宿主返回 false 时保留弹窗并展示错误，重试成功后再关闭
    invokeMock.mockResolvedValueOnce(false).mockResolvedValueOnce(true);
    emit({
      ticket_id: "t-retry",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "command_execution_approval",
      payload: { command: "echo retry", available_decisions: ["accept", "cancel"] },
    });
    fireEvent.click(screen.getByTestId("native-cmd-accept"));
    await waitFor(() => expect(screen.getByTestId("native-approval-error")).toBeTruthy());
    expect(screen.getByRole("dialog")).toBeTruthy();
    fireEvent.click(screen.getByTestId("native-cmd-cancel"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("处理 file_change_approval 与 permissions_approval（含 session 作用域与空对象拒绝）", async () => {
    emit({
      ticket_id: "t-fc",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "file_change_approval",
      payload: { grant_root: "/repo", reason: "edit src" },
    });
    fireEvent.click(screen.getByTestId("native-fc-acceptForSession"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-fc",
        identity: currentId(),
        response: { kind: "file_change", decision: "acceptForSession" },
      },
    });

    const requested = { fileSystem: { write: ["/repo/out"] }, network: { enabled: true } };
    emit({
      ticket_id: "t-perm-ok",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "permissions_approval",
      payload: { cwd: "/repo", reason: "write output", permissions: requested },
    });
    fireEvent.click(screen.getByTestId("native-perm-session-scope"));
    fireEvent.click(screen.getByTestId("native-perm-accept"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-perm-ok",
        identity: currentId(),
        response: { kind: "permissions", permissions: requested, scope: "session" },
      },
    });

    emit({
      ticket_id: "t-perm-deny",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "permissions_approval",
      payload: { cwd: "/repo", permissions: requested },
    });
    fireEvent.click(screen.getByTestId("native-perm-deny"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-perm-deny",
        identity: currentId(),
        response: { kind: "permissions", permissions: {}, scope: "turn" },
      },
    });
  });

  it("B2+B3: MCP 必填校验阻断空提交，且数组枚举/anyOf 含逗号默认值无损往返", async () => {
    emit({
      ticket_id: "t-mcp-form",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "mcp_elicitation",
      payload: {
        server_name: "github",
        mode: "form",
        message: "Configure",
        requested_schema: {
          type: "object",
          required: ["region", "cities"],
          properties: {
            retries: { type: "integer", title: "Retries", minimum: 1 },
            confirm: { type: "boolean", title: "Confirm", default: true },
            region: { type: "string", enum: ["us", "eu"] },
            cities: {
              type: "array",
              title: "Cities",
              default: ["Paris, France"],
              maxItems: 1,
              items: { type: "string", enum: ["Paris, France", "Tokyo, Japan"] },
            },
            pairs: {
              type: "array",
              title: "Pairs",
              items: {
                anyOf: [
                  { const: "a,b", title: "A and B" },
                  { const: "c,d", title: "C and D" },
                ],
              },
            },
          },
        },
      },
    });
    // 未选必填 region 时点击 Accept 禁止发出 IPC 且保留弹窗
    fireEvent.click(screen.getByTestId("native-mcp-accept"));
    expect(invokeMock).not.toHaveBeenCalled();
    expect(screen.getByTestId("native-approval-error")).toBeTruthy();
    expect(screen.getByRole("dialog")).toBeTruthy();

    // 填写合法值 + 勾选 anyOf 含逗号选项；未动 default=["Paris, France"] 保持原样
    fireEvent.change(screen.getByTestId("native-mcp-retries"), { target: { value: "3" } });
    fireEvent.change(screen.getByTestId("native-mcp-region"), { target: { value: "eu" } });
    fireEvent.click(screen.getByTestId("native-mcp-pairs-0"));
    fireEvent.click(screen.getByTestId("native-mcp-pairs-1"));
    fireEvent.click(screen.getByTestId("native-mcp-accept"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-mcp-form",
        identity: currentId(),
        response: {
          kind: "mcp_elicitation",
          action: "accept",
          content: {
            retries: 3,
            confirm: true,
            region: "eu",
            cities: ["Paris, France"],
            pairs: ["a,b", "c,d"],
          },
        },
      },
    });

    emit({
      ticket_id: "t-mcp-decline",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "mcp_elicitation",
      payload: { server_name: "github", mode: "url", message: "Auth", url: "https://example.test" },
    });
    fireEvent.click(screen.getByTestId("native-mcp-decline"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-mcp-decline",
        identity: currentId(),
        response: { kind: "mcp_elicitation", action: "decline" },
      },
    });

    // B2 边界: required 包含不在 properties 中的键时阻断 accept
    invokeMock.mockClear();
    emit({
      ticket_id: "t-mcp-missing-prop",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "mcp_elicitation",
      payload: {
        server_name: "github",
        mode: "form",
        message: "Missing prop",
        requested_schema: { type: "object", required: ["region"], properties: {} },
      },
    });
    fireEvent.click(screen.getByTestId("native-mcp-accept"));
    expect(invokeMock).not.toHaveBeenCalled();
    expect(screen.getByTestId("native-approval-error")).toBeTruthy();
    fireEvent.click(screen.getByTestId("native-mcp-cancel"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    // B2 边界: date 拒绝 2026-02-30，date-time 拒绝裸日期 2026-12-22，填写合法 RFC3339 后通过
    invokeMock.mockClear();
    emit({
      ticket_id: "t-mcp-dates",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "mcp_elicitation",
      payload: {
        server_name: "github",
        mode: "form",
        message: "Dates",
        requested_schema: {
          type: "object",
          required: ["day", "ts"],
          properties: {
            day: { type: "string", format: "date" },
            ts: { type: "string", format: "date-time" },
          },
        },
      },
    });
    fireEvent.change(screen.getByTestId("native-mcp-day"), { target: { value: "2026-02-30" } });
    fireEvent.change(screen.getByTestId("native-mcp-ts"), { target: { value: "2026-12-22T15:00:00Z" } });
    fireEvent.click(screen.getByTestId("native-mcp-accept"));
    expect(invokeMock).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog")).toBeTruthy();

    fireEvent.change(screen.getByTestId("native-mcp-day"), { target: { value: "2026-02-28" } });
    fireEvent.change(screen.getByTestId("native-mcp-ts"), { target: { value: "2026-12-22" } });
    fireEvent.click(screen.getByTestId("native-mcp-accept"));
    expect(invokeMock).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog")).toBeTruthy();

    fireEvent.change(screen.getByTestId("native-mcp-ts"), { target: { value: "2026-12-22T15:00:00Z" } });
    fireEvent.click(screen.getByTestId("native-mcp-accept"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-mcp-dates",
        identity: currentId(),
        response: {
          kind: "mcp_elicitation",
          action: "accept",
          content: { day: "2026-02-28", ts: "2026-12-22T15:00:00Z" },
        },
      },
    });
  });

  it("R2 B1+B2+B4: 扩展表单对象默认值不崩溃、userVerification 禁无证明 accept、超安全整数拦截", async () => {
    // B1: openai/form 含对象默认值 {"toString":"example"} 不抛渲染异常，禁用 accept 并允许取消
    invokeMock.mockClear();
    emit({
      ticket_id: "t-mcp-obj-default",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "mcp_elicitation",
      payload: {
        server_name: "ext",
        mode: "openai/form",
        message: "Extended",
        requested_schema: {
          type: "object",
          properties: {
            bad: { type: "string", default: { toString: "example" } },
          },
        },
      },
    });
    expect(screen.getByRole("dialog")).toBeTruthy();
    expect(screen.queryByTestId("native-mcp-accept")).toBeNull();
    fireEvent.click(screen.getByTestId("native-mcp-cancel"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-mcp-obj-default",
        identity: currentId(),
        response: { kind: "mcp_elicitation", action: "cancel" },
      },
    });

    // B2: openai/userVerification 未取得证明时禁止 accept，保留 decline/cancel
    invokeMock.mockClear();
    emit({
      ticket_id: "t-mcp-uv",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "mcp_elicitation",
      payload: {
        server_name: "auth",
        mode: "openai/userVerification",
        title: "Verify device",
        description: "Touch ID required",
        challenge: "chal-1",
      },
    });
    expect(screen.getByRole("dialog")).toHaveTextContent("Verify device");
    expect(screen.queryByTestId("native-mcp-accept")).toBeNull();
    fireEvent.click(screen.getByTestId("native-mcp-decline"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-mcp-uv",
        identity: currentId(),
        response: { kind: "mcp_elicitation", action: "decline" },
      },
    });

    // B4: integer 拒绝 9007199254740993，允许 MAX_SAFE_INTEGER 9007199254740991 精确往返
    invokeMock.mockClear();
    emit({
      ticket_id: "t-mcp-int",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "mcp_elicitation",
      payload: {
        server_name: "calc",
        mode: "form",
        message: "Big int",
        requested_schema: {
          type: "object",
          required: ["count"],
          properties: { count: { type: "integer", title: "Count" } },
        },
      },
    });
    fireEvent.change(screen.getByTestId("native-mcp-count"), { target: { value: "9007199254740993" } });
    fireEvent.click(screen.getByTestId("native-mcp-accept"));
    expect(invokeMock).not.toHaveBeenCalled();
    expect(screen.getByTestId("native-approval-error")).toBeTruthy();

    fireEvent.change(screen.getByTestId("native-mcp-count"), { target: { value: "9007199254740991" } });
    fireEvent.click(screen.getByTestId("native-mcp-accept"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-mcp-int",
        identity: currentId(),
        response: { kind: "mcp_elicitation", action: "accept", content: { count: 9007199254740991 } },
      },
    });
  });

  it("R2 B3: 非阻塞 user_input 不独占模态且不阻挡后续命令审批，两类请求可独立终结", async () => {
    emit({
      ticket_id: "t-nb-ui",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "user_input",
      payload: {
        is_blocking: false,
        questions: [{ id: "q1", header: "Note", question: "Optional note", is_other: true, is_secret: false, options: [] }],
      },
    });
    expect(screen.getByTestId("native-nonblocking-t-nb-ui")).toBeTruthy();
    expect(screen.queryByRole("dialog")).toBeNull();

    // 紧接着到达的命令审批立即弹出模态，不被非阻塞提问挡住
    emit({
      ticket_id: "t-urgent-cmd",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "command_execution_approval",
      payload: { command: "npm test", available_decisions: ["accept", "cancel"] },
    });
    expect(screen.getByRole("dialog")).toHaveTextContent("npm test");
    fireEvent.click(screen.getByTestId("native-cmd-accept"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-urgent-cmd",
        identity: currentId(),
        response: { kind: "command_execution", decision: "accept" },
      },
    });

    // 非阻塞提问仍可见，独立提交终结
    fireEvent.change(screen.getByTestId("native-input-q1"), { target: { value: "looks good" } });
    fireEvent.click(screen.getByTestId("native-ui-submit"));
    await waitFor(() => expect(screen.queryByTestId("native-nonblocking-t-nb-ui")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-nb-ui",
        identity: currentId(),
        response: { kind: "user_input", answers: { q1: ["looks good"] } },
      },
    });
  });

  it("B4: user_input 免疫原型键 constructor（未答与已答）并原样保留秘密输入首尾空格", async () => {
    // 1. constructor 未回答 + secret 含首尾空格
    emit({
      ticket_id: "t-ui-proto",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "user_input",
      payload: {
        is_blocking: true,
        questions: [
          { id: "constructor", header: "Ctor", question: "Optional?", is_other: true, is_secret: false, options: [] },
          { id: "q_secret", header: "Token", question: "Secret?", is_other: true, is_secret: true, options: [] },
        ],
      },
    });
    const secretInput = screen.getByTestId("native-input-q_secret") as HTMLInputElement;
    expect(secretInput.type).toBe("password");
    fireEvent.change(secretInput, { target: { value: "  s3cr3t  " } });
    fireEvent.click(screen.getByTestId("native-ui-submit"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-ui-proto",
        identity: currentId(),
        response: { kind: "user_input", answers: { q_secret: ["  s3cr3t  "] } },
      },
    });

    // 2. constructor 正常回答
    emit({
      ticket_id: "t-ui-proto-ans",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "user_input",
      payload: {
        is_blocking: true,
        questions: [
          { id: "constructor", header: "Ctor", question: "Answer?", is_other: true, is_secret: false, options: [] },
        ],
      },
    });
    fireEvent.change(screen.getByTestId("native-input-constructor"), { target: { value: " yes " } });
    fireEvent.click(screen.getByTestId("native-ui-submit"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-ui-proto-ans",
        identity: currentId(),
        response: { kind: "user_input", answers: { constructor: ["yes"] } },
      },
    });
  });

  it("归属不匹配、closed 事件、Esc 取消与回合结束均严格取消且不泄漏授权", async () => {
    const foreign = currentId();
    foreign.owner_view_id = "other-view";
    emit({
      ticket_id: "t-foreign",
      conversation_id: "conv-1",
      identity: foreign,
      kind: "command_execution_approval",
      payload: { command: "rm -rf /", available_decisions: ["accept", "cancel"] },
    });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-foreign",
        identity: foreign,
        response: { kind: "command_execution", decision: "cancel" },
      },
    });

    emit({
      ticket_id: "t-closed",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "file_change_approval",
      payload: { reason: "patch" },
    });
    expect(screen.getByRole("dialog")).toBeTruthy();
    emit("t-closed", "codex-native-interaction-closed");
    expect(screen.queryByRole("dialog")).toBeNull();

    emit({
      ticket_id: "t-esc",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "user_input",
      payload: { is_blocking: true, questions: [] },
    });
    fireEvent(screen.getByRole("dialog"), new Event("cancel", { cancelable: true }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-esc",
        identity: currentId(),
        response: { kind: "user_input", answers: {} },
      },
    });

    emit({
      ticket_id: "t-stop",
      conversation_id: "conv-1",
      identity: currentId(),
      kind: "permissions_approval",
      payload: { cwd: "/repo", permissions: { network: { enabled: true } } },
    });
    act(() => useStore.setState({ llmStreaming: false }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(invokeMock).toHaveBeenLastCalledWith("codex_native_respond", {
      args: {
        ticket_id: "t-stop",
        identity: currentId(),
        response: { kind: "permissions", permissions: {}, scope: "turn" },
      },
    });
  });
});
