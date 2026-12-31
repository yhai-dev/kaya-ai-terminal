import { describe, test, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, act } from "@testing-library/react";
import { NewSessionButton } from "../NewSessionButton";
import { useStore } from "../../lib/store";

const stopAgentMock = vi.fn();
vi.mock("../../lib/llm", () => ({
  stopAgent: () => stopAgentMock(),
}));

beforeEach(() => {
  stopAgentMock.mockClear();
  localStorage.clear();
  useStore.setState({
    messages: [],
    llmStreaming: false,
    currentConversationId: "",
  });
});

describe("NewSessionButton", () => {
  test("renders icon-only + with aria label", () => {
    render(<NewSessionButton />);
    const btn = screen.getByTestId("new-session-btn");
    expect(btn.textContent).toBe("+");
    expect(btn).toHaveAttribute("aria-label", "新对话");
    expect(btn).toHaveAttribute("title", "新对话");
  });

  test("click calls stopAgent then changes chatSessionId", () => {
    const before = useStore.getState().chatSessionId;
    render(<NewSessionButton />);
    fireEvent.click(screen.getByTestId("new-session-btn"));

    expect(stopAgentMock).toHaveBeenCalledTimes(1);
    // startNewChatSession 副作用:chatSessionId 变
    expect(useStore.getState().chatSessionId).not.toBe(before);
  });

  test("click clears messages", () => {
    useStore.setState({
      messages: [{ id: "m1", role: "user", content: "hi", createdAt: 0 }],
    });
    render(<NewSessionButton />);
    fireEvent.click(screen.getByTestId("new-session-btn"));
    expect(useStore.getState().messages).toEqual([]);
  });

  test("click resets currentConversationId", () => {
    useStore.getState().setCurrentConversationId("c_old");
    render(<NewSessionButton />);
    fireEvent.click(screen.getByTestId("new-session-btn"));
    expect(useStore.getState().currentConversationId).toBe("");
  });

  test("rapid double-click only fires once (debounce)", () => {
    vi.useFakeTimers();
    stopAgentMock.mockClear();
    const before = useStore.getState().chatSessionId;

    render(<NewSessionButton />);
    const btn = screen.getByTestId("new-session-btn");

    fireEvent.click(btn);
    fireEvent.click(btn);
    fireEvent.click(btn);

    act(() => {
      vi.advanceTimersByTime(250);
    });

    expect(stopAgentMock).toHaveBeenCalledTimes(1);
    expect(useStore.getState().chatSessionId).not.toBe(before);

    vi.useRealTimers();
  });

  test("disabled while busy (during 200ms debounce window)", () => {
    vi.useFakeTimers();
    render(<NewSessionButton />);
    const btn = screen.getByTestId("new-session-btn");
    fireEvent.click(btn);
    expect(btn).toBeDisabled();

    act(() => {
      vi.advanceTimersByTime(250);
    });
    expect(btn).not.toBeDisabled();
    vi.useRealTimers();
  });

  test("disabled prop 锁定(A5:付费门禁失权时新会话入口不可用)", () => {
    const before = useStore.getState().chatSessionId;
    render(<NewSessionButton disabled />);
    const btn = screen.getByTestId("new-session-btn");
    expect(btn).toBeDisabled();
    fireEvent.click(btn);
    expect(stopAgentMock).not.toHaveBeenCalled();
    expect(useStore.getState().chatSessionId).toBe(before);
  });
});
