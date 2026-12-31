import { beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, fireEvent, act } from "@testing-library/react";
import { MessageItem } from "../MessageItem";
import { useStore } from "../../lib/store";
import { respondGrantRequest } from "../../lib/controlGrants";
import type { GrantRequest } from "../../lib/store";

// GrantCard 的点击只关心 respondGrantRequest 被正确调用;整模块 mock,
// 不走真实 controlGrantRespond / store 写(controlGrants 自身的行为由
// src/lib/__tests__/controlGrants.test.ts 覆盖)。
vi.mock("../../lib/controlGrants", () => ({
  respondGrantRequest: vi.fn().mockResolvedValue(undefined),
}));

function pendingMessage() {
  return {
    id: "m1",
    role: "assistant" as const,
    content: "",
    createdAt: 1,
    taskDraft: { tasks: [{ title: "a" }, { title: "b" }], status: "pending" as const },
  };
}

describe("MessageItem taskDraft", () => {
  it("renders pending tasks with confirm/cancel", () => {
    render(<MessageItem m={pendingMessage()} />);
    expect(screen.getByTestId("task-draft-card")).toBeTruthy();
    expect(screen.getByText("a")).toBeTruthy();
    expect(screen.getByTestId("task-draft-confirm")).toBeTruthy();
  });

  it("confirm adds tasks and flips status", () => {
    const message = pendingMessage();
    useStore.setState({ tasks: [], messages: [message] });
    render(<MessageItem m={message} />);
    fireEvent.click(screen.getByTestId("task-draft-confirm"));
    expect(useStore.getState().tasks.map((t) => t.title)).toEqual(["a", "b"]);
  });

  it("does not add tasks from a stale card or a second simultaneous surface", () => {
    const message = pendingMessage();
    useStore.setState({ tasks: [], messages: [message] });
    render(<><MessageItem m={message} /><MessageItem m={message} /></>);
    fireEvent.click(screen.getAllByTestId("task-draft-confirm")[0]);
    fireEvent.click(screen.getAllByTestId("task-draft-confirm")[1]);
    expect(useStore.getState().tasks.map((t) => t.title)).toEqual(["a", "b"]);
  });
});

function grantMsg(status: GrantRequest["status"]) {
  return {
    id: "m1",
    role: "assistant" as const,
    content: "",
    createdAt: 1,
    grantRequest: {
      tab_id: "t1",
      tab_label: "测试tab",
      agent_id: "kimi-code",
      pid: 9200,
      status,
    },
  };
}

describe("MessageItem grantRequest (GrantCard)", () => {
  beforeEach(() => {
    vi.mocked(respondGrantRequest).mockClear();
  });

  it("pending 卡片渲染文案与两个按钮", () => {
    render(<MessageItem m={grantMsg("pending")} />);
    expect(screen.getByTestId("grant-card")).toHaveTextContent("kimi-code");
    expect(screen.getByTestId("grant-allow")).toBeEnabled();
    expect(screen.getByTestId("grant-deny")).toBeEnabled();
  });

  it("点允许 → respondGrantRequest(id, true)", async () => {
    const message = grantMsg("pending");
    useStore.setState({ messages: [message] });
    render(<MessageItem m={message} />);
    fireEvent.click(screen.getByTestId("grant-allow"));
    expect(respondGrantRequest).toHaveBeenCalledWith("m1", true);
    // respond() 的 setBusy(false) 在 await 之后异步落盘 —— flush 一次
    // 让该状态更新落在 act 内,消除 "not wrapped in act(...)" 警告。
    await act(async () => {});
  });

  it("终态渲染摘要行(granted / denied / superseded / expired)", () => {
    for (const status of ["granted", "denied", "superseded", "expired"] as const) {
      const { unmount } = render(<MessageItem m={grantMsg(status)} />);
      expect(screen.getByTestId("grant-summary")).toHaveAttribute("data-status", status);
      unmount();
    }
  });
});
