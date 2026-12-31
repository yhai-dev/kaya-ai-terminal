import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { MessageItem } from "../MessageItem";
import { useStore, type ConfigOptimizeProposal } from "../../lib/store";

const applyMock = vi.hoisted(() => vi.fn());
const undoMock = vi.hoisted(() => vi.fn());
const dismissMock = vi.hoisted(() => vi.fn());

vi.mock("../../lib/configOptimize", () => ({
  applyConfigOptimize: applyMock,
  undoConfigOptimize: undoMock,
  dismissConfigOptimize: dismissMock,
}));

function proposal(
  status: ConfigOptimizeProposal["status"] = "pending",
): ConfigOptimizeProposal {
  return {
    proposalId: "p_ab12cd34",
    conversationId: "conv-1",
    agentId: "kimi-code",
    path: "/home/u/.kimi-code/config.toml",
    status,
    items: [
      {
        keyPath: "loop_control.reserved_context_size",
        current: 50000,
        proposed: 80000,
        grade: "doc",
        reason: "官方文档推荐",
        sourceKind: "doc",
        sourceRef: "docs/agents/kimi-code/config-files.md",
        group: "actionable",
        rejectReason: null,
      },
      {
        keyPath: "hooks",
        current: null,
        proposed: [],
        grade: "kaya",
        reason: "内置项",
        sourceKind: "kaya_default",
        sourceRef: "hooks",
        group: "manual",
        rejectReason: "denied_key",
      },
      {
        keyPath: "telemetry",
        current: true,
        proposed: false,
        grade: "doc",
        reason: "主观",
        sourceKind: "doc",
        sourceRef: "docs/agents/kimi-code/config-files.md",
        group: "rejected",
        rejectReason: "not_writable",
      },
    ],
  };
}

function msg(status: ConfigOptimizeProposal["status"] = "pending") {
  return {
    id: "m1",
    role: "assistant" as const,
    content: "",
    createdAt: 1,
    configOptimizeProposal: proposal(status),
  };
}

describe("MessageItem configOptimizeProposal (ConfigOptimizeCard)", () => {
  beforeEach(() => {
    applyMock.mockClear();
    undoMock.mockClear();
    dismissMock.mockClear();
  });

  it("渲染分级徽标 + 值级 diff + 出处", () => {
    render(<MessageItem m={msg()} />);
    expect(screen.getByTestId("config-optimize-card")).toBeInTheDocument();
    expect(screen.getByTestId("config-optimize-card")).toHaveTextContent(
      "loop_control.reserved_context_size",
    );
    expect(screen.getByTestId("config-optimize-card")).toHaveTextContent("50000");
    expect(screen.getByTestId("config-optimize-card")).toHaveTextContent("80000");
    expect(screen.getByTestId("config-optimize-card")).toHaveTextContent(
      "docs/agents/kimi-code/config-files.md",
    );
  });

  it("手动指引分组不可勾选;被拒分组默认折叠", () => {
    render(<MessageItem m={msg()} />);
    expect(screen.getByTestId("config-optimize-manual")).toHaveTextContent("hooks");
    expect(screen.getByTestId("config-optimize-rejected")).toBeInTheDocument();
    // 折叠态:被拒条目不渲染
    expect(screen.queryByText("telemetry")).toBeNull();
    fireEvent.click(screen.getByTestId("config-optimize-rejected-toggle"));
    expect(screen.getByText("telemetry")).toBeInTheDocument();
  });

  it("默认不勾选;勾选后点「应用所选」→ 调 applyConfigOptimize", () => {
    const message = msg();
    useStore.setState({ messages: [message] });
    render(<MessageItem m={message} />);
    const applyBtn = screen.getByTestId("config-optimize-apply");
    expect(applyBtn).toBeDisabled();
    fireEvent.click(
      screen.getByTestId("config-optimize-check-loop_control.reserved_context_size"),
    );
    expect(applyBtn).toBeEnabled();
    fireEvent.click(applyBtn);
    expect(applyMock).toHaveBeenCalledWith("m1", [
      "loop_control.reserved_context_size",
    ]);
  });

  it("两个渲染面不能重复应用同一提案", async () => {
    const message = msg();
    useStore.setState({ messages: [message] });
    let finish!: () => void;
    applyMock.mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve; }));
    render(<><MessageItem m={message} /><MessageItem m={message} /></>);
    for (const check of screen.getAllByTestId("config-optimize-check-loop_control.reserved_context_size")) {
      fireEvent.click(check);
    }
    for (const button of screen.getAllByTestId("config-optimize-apply")) fireEvent.click(button);
    expect(applyMock).toHaveBeenCalledTimes(1);
    await act(async () => finish());
  });

  it("「全选」勾上全部可应用项", () => {
    render(<MessageItem m={msg()} />);
    fireEvent.click(screen.getByTestId("config-optimize-select-all"));
    expect(
      screen.getByTestId("config-optimize-check-loop_control.reserved_context_size"),
    ).toBeChecked();
  });

  it("applied 状态 → 渲染验证报告卡 + 撤销按钮", () => {
    const m = msg("applied");
    m.configOptimizeProposal!.report = {
      proposalId: "p_ab12cd34",
      agentId: "kimi-code",
      path: "/home/u/.kimi-code/config.toml",
      outcomes: [
        {
          keyPath: "loop_control.reserved_context_size",
          expected: 80000,
          actual: 80000,
          verdict: "verified",
        },
      ],
      verified: true,
      rolledBack: false,
      backupPath: "/home/u/.kimi-code/config.toml.bak",
      backupHash: "abc",
      undoAvailable: true,
      awaitingConfirmation: [],
    };
    render(<MessageItem m={m} />);
    expect(screen.getByTestId("config-optimize-report")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("config-optimize-undo"));
    expect(undoMock).toHaveBeenCalledWith("m1");
  });

  it("写前文件不存在(backupHash=null)时撤销按钮不被误禁", () => {
    // 回归锁:后端 PreWriteBackup::Absent 合法返回 backup_hash=null +
    // undo_available=true(撤销语义 = 删掉本次新建的文件,后端对空哈希
    // 跳过对照)。禁用条件若含 !backupHash 会把这一场景错误禁掉。
    const m = msg("applied");
    m.configOptimizeProposal!.report = {
      proposalId: "p_ab12cd34",
      agentId: "kimi-code",
      path: "/home/u/.kimi-code/config.toml",
      outcomes: [
        {
          keyPath: "loop_control.reserved_context_size",
          expected: 80000,
          actual: 80000,
          verdict: "verified",
        },
      ],
      verified: true,
      rolledBack: false,
      backupPath: null,
      backupHash: null,
      undoAvailable: true,
      awaitingConfirmation: [],
    };
    render(<MessageItem m={m} />);
    const undoBtn = screen.getByTestId("config-optimize-undo");
    expect(undoBtn).toBeEnabled();
    fireEvent.click(undoBtn);
    expect(undoMock).toHaveBeenCalledWith("m1");
  });

  it("待生效确认:未到期限显示「请重启」,过期后翻「未确认」", () => {
    // 回归锁:Phase 2 的超时翻态靠卡片内的定时器触发重渲染(没有它,
    // 「未确认」分支永远不可达)。用假时钟推进到期限之后。
    vi.useFakeTimers();
    try {
      const m = msg("applied");
      m.configOptimizeProposal!.report = {
        proposalId: "p_ab12cd34",
        agentId: "kimi-code",
        path: "/home/u/.kimi-code/config.toml",
        outcomes: [],
        verified: true,
        rolledBack: false,
        backupPath: "/home/u/.kimi-code/config.toml.bak",
        backupHash: "abc",
        undoAvailable: true,
        awaitingConfirmation: ["thinking.effort"],
      };
      m.configOptimizeProposal!.confirmDeadline = Date.now() + 1000;
      render(<MessageItem m={m} />);
      expect(screen.getByTestId("config-optimize-awaiting")).toBeInTheDocument();

      // 推进到期限之后 → 卡片应翻「未确认」(定时器回调里的 setState
      // 要在 act 内,否则 React 不刷新)
      act(() => {
        vi.advanceTimersByTime(2000);
      });
      expect(screen.getByTestId("config-optimize-unconfirmed")).toBeInTheDocument();
      expect(screen.queryByTestId("config-optimize-awaiting")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("expired 状态 → 只渲染一行摘要", () => {
    render(<MessageItem m={msg("expired")} />);
    expect(screen.getByTestId("config-optimize-summary")).toBeInTheDocument();
    expect(screen.queryByTestId("config-optimize-card")).toBeNull();
  });

  // 2026-10-24 review R3:apply 命令失败 → 卡片翻终态摘要,明确「配置
  // 未被改动」,不再渲染可勾选清单(那份提案的授权是一次性的)。
  it("apply_error 状态 → 只渲染一行终态摘要(配置未被改动)", () => {
    render(<MessageItem m={msg("apply_error")} />);
    const summary = screen.getByTestId("config-optimize-summary");
    expect(summary).toHaveAttribute("data-status", "apply_error");
    expect(summary).toHaveTextContent("配置未被改动");
    expect(screen.queryByTestId("config-optimize-card")).toBeNull();
    // 没有写入 → 不给撤销出口。
    expect(screen.queryByTestId("config-optimize-undo")).toBeNull();
  });
});
