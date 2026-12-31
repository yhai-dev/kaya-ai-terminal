import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { invokeMock, listenMock } from "../../test/setup";
import { useStore } from "../../lib/store";
import { clearRecoveryTicket, ownerViewId, saveRecoveryTicket } from "../../lib/turnRecovery";
import { CodexGitApproval } from "../CodexGitApproval";

const current = () => ({
  process_epoch: "epoch", runtime_turn_id: "runtime", turn_id: "turn", turn_origin: "desktop",
  chat_session_id: "session", conversation_id: "chat", owner_view_id: ownerViewId(), inline_optimize_attempt_id: null,
});
function prompt(id: string) {
  return { id, request: {
    identity: current(), write: true, directory: "/workspace", endpoint: "https://example.test/team/project.git",
    source_oid: "a".repeat(40), tracking_oid: "b".repeat(40),
    operation: { action: "push", source: "HEAD", branch: "main", force_with_lease: "b".repeat(40) },
  }};
}
function emit(payload: unknown, event = "codex-git-request") {
  const handler = listenMock.mock.calls.find(([key]) => key === event)?.[1];
  if (!handler) throw new Error(event);
  act(() => handler({ payload }));
}

describe("Codex Git 单次确认", () => {
  beforeEach(async () => {
    Object.defineProperty(HTMLDialogElement.prototype, "showModal", { configurable: true, value() { this.open = true; } });
    Object.defineProperty(HTMLDialogElement.prototype, "close", { configurable: true, value() { this.open = false; } });
    invokeMock.mockResolvedValue(true);
    useStore.setState({ currentConversationId: "chat", chatSessionId: "session", llmStreaming: true });
    saveRecoveryTicket(current());
    render(<CodexGitApproval />);
    await waitFor(() => expect(listenMock).toHaveBeenCalledWith("codex-git-request", expect.any(Function)));
  });
  afterEach(() => {
    cleanup();
    clearRecoveryTicket();
    useStore.setState({ llmStreaming: false, currentConversationId: "" });
    Reflect.deleteProperty(HTMLDialogElement.prototype, "showModal");
    Reflect.deleteProperty(HTMLDialogElement.prototype, "close");
  });
  it("展示实际目标、强推风险和完整范围，决定仅带当前票号和身份", () => {
    const first = prompt("first");
    emit(first);
    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveTextContent(first.request.endpoint);
    expect(dialog).toHaveTextContent("强制推送");
    expect(dialog).toHaveTextContent(`${first.request.tracking_oid}..${first.request.source_oid}`);
    fireEvent.click(screen.getByText("允许本次写入"));
    expect(invokeMock).toHaveBeenCalledWith("codex_git_decide", { id: "first", identity: current(), allow: true });
    expect(screen.queryByRole("dialog")).toBeNull();
    emit(prompt("second"));
    emit("first", "codex-git-closed");
    fireEvent.click(screen.getByText("拒绝"));
    expect(invokeMock).toHaveBeenCalledWith("codex_git_decide", { id: "second", identity: current(), allow: false });
  });
  it("拉取时展示被快进的本地引用及提交", () => {
    const { identity, directory, endpoint } = prompt("pull").request;
    emit({ id: "pull", request: {
      identity, directory, endpoint, write: false, operation: { action: "pull", branch: "main" },
      checkout: { reference: "refs/heads/release", oid: "a".repeat(40) },
    }});
    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveTextContent("refs/heads/release");
    expect(dialog).toHaveTextContent("a".repeat(40));
    expect(dialog).not.toHaveTextContent("待发送提交");
  });
  it("首次拉取明确显示本地分支还没有提交", () => {
    const { identity, directory, endpoint } = prompt("initial").request;
    emit({ id: "initial", request: {
      identity, directory, endpoint, write: false, operation: { action: "pull", branch: "main" },
      checkout: { reference: "refs/heads/new", oid: null },
    }});
    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveTextContent("refs/heads/new");
    expect(dialog).toHaveTextContent("尚无提交");
  });
  it("失去回合、用户取消、过期和视图不匹配均不能授权", () => {
    const other = prompt("other");
    other.request.identity.owner_view_id = "other-view";
    emit(other);
    expect(screen.queryByRole("dialog")).toBeNull();
    emit(prompt("expired"));
    emit("expired", "codex-git-closed");
    expect(screen.queryByRole("dialog")).toBeNull();
    emit(prompt("cancel"));
    fireEvent(screen.getByRole("dialog"), new Event("cancel", { cancelable: true }));
    expect(invokeMock).toHaveBeenCalledWith("codex_git_decide", { id: "cancel", identity: current(), allow: false });
    emit(prompt("stop"));
    act(() => useStore.setState({ llmStreaming: false }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith("codex_git_decide", { id: "stop", identity: current(), allow: false });
    expect(invokeMock.mock.calls.some(([, args]) => (args as { allow?: boolean })?.allow)).toBe(false);
  });
});
