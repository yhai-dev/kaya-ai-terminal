import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, fireEvent, act } from "@testing-library/react";
import { Chat } from "../Chat";
import { useStore } from "../../lib/store";

vi.mock("../MessageItem", () => ({ MessageItem: () => null }));
vi.mock("../ChatAuthGate", () => ({
  ChatAuthGate: ({ children }: { children: React.ReactNode }) => children,
  useChatAccessLocked: () => false,
}));

const handleTaskIntentMock = vi.fn(async (..._a: unknown[]) => true);
vi.mock("../../lib/taskChat", () => ({
  handleTaskIntent: (...a: unknown[]) => handleTaskIntentMock(...a),
}));

const runAgentMock = vi.fn();
vi.mock("../../lib/llm", () => ({
  runAgent: (...a: unknown[]) => runAgentMock(...a),
  stopAgent: () => {},
  isLocalBaseUrl: () => false,
}));

const ComposerMock = vi.fn(
  (props: { onSend: (t: string) => void; onStop: () => void; disabled: boolean }) => {
    (globalThis as { __composerProps?: unknown }).__composerProps = props;
    return (
      <div>
        <button data-testid="send-task" onClick={() => props.onSend("查看任务")}>
          send task
        </button>
      </div>
    );
  },
);
vi.mock("../Composer", () => ({ Composer: (p: unknown) => ComposerMock(p as never) }));

beforeEach(() => {
  runAgentMock.mockClear();
  handleTaskIntentMock.mockClear();
  ComposerMock.mockClear();
  if (typeof HTMLElement !== "undefined" && !HTMLElement.prototype.scrollTo) {
    HTMLElement.prototype.scrollTo = function () {};
  }
  useStore.setState({
    llm: { ...useStore.getInitialState().llm, provider: "yunhou", apiKey: "" },
    shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
    shellAlive: true,
    messages: [],
    tasks: [],
    taskFolders: [],
    todoList: [],
  });
});

describe("Chat — task intent routing", () => {
  it("routes task intent to handleTaskIntent and skips runAgent", () => {
    render(<Chat />);
    act(() => {
      fireEvent.click(document.querySelector('[data-testid="send-task"]')!);
    });
    expect(handleTaskIntentMock).toHaveBeenCalledWith({ kind: "list" });
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(
      useStore.getState().messages.some(
        (m) => m.role === "user" && m.content === "查看任务",
      ),
    ).toBe(true);
  });

  // I1 (2026-08-20 review):任务意图识别提前到 shellAlive gate 之前 ——
  // add/list/delete/clear/update 是纯本地操作,shell 未就绪时不应被拦下。
  it("shell 离线时本地任务操作(list)仍放行,不走 shellNotReady gate", () => {
    useStore.setState({ shellAlive: false });
    render(<Chat />);
    act(() => {
      fireEvent.click(document.querySelector('[data-testid="send-task"]')!);
    });
    expect(handleTaskIntentMock).toHaveBeenCalledWith({ kind: "list" });
    expect(runAgentMock).not.toHaveBeenCalled();
    // 没有 push shellNotReady 的拦截消息
    expect(
      useStore.getState().messages.some((m) => m.role === "assistant"),
    ).toBe(false);
  });

  it("shell 离线时 extract(需要 LLM)保留 shellAlive 校验,被拦截", () => {
    useStore.setState({ shellAlive: false });
    render(<Chat />);
    act(() => {
      // 直接经 Composer onSend 触发 extract 意图
      (globalThis as { __composerProps?: { onSend: (t: string) => void } })
        .__composerProps!.onSend("提炼任务 这篇文档");
    });
    expect(handleTaskIntentMock).not.toHaveBeenCalled();
    expect(runAgentMock).not.toHaveBeenCalled();
    // 拦截消息 = shellNotReady(角色 assistant)
    expect(
      useStore.getState().messages.some(
        (m) => m.role === "assistant" && m.content.includes("Shell"),
      ),
    ).toBe(true);
  });

  it("shell 在线时 extract 正常走 handleTaskIntent", () => {
    useStore.setState({ shellAlive: true });
    render(<Chat />);
    act(() => {
      (globalThis as { __composerProps?: { onSend: (t: string) => void } })
        .__composerProps!.onSend("提炼任务 这篇文档");
    });
    expect(handleTaskIntentMock).toHaveBeenCalledWith({
      kind: "extract",
      source: "这篇文档",
    });
    expect(runAgentMock).not.toHaveBeenCalled();
  });
});
