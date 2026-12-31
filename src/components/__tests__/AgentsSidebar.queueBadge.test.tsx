// AgentsSidebar 队列 pill 回归覆盖(2026-09-21 跨 Agent ToDoList 重设计,
// spec §9):PaneQueueBadge 数据源为 store.todoList —— 只认
// state === "running" 且 target.paneId 匹配本 pane 的条目,在对应 pane
// 卡片标题行显示队列徽章(testid agents-card-queue-<paneId>),文案
// chat:queue.state.running;pending / failed / 无 paneId / 非本 pane
// 条目一律不显示。
// 种子范式照既有 AgentsSidebar.test.tsx:panes 经 setTerminalTabs 入
// store(runningAgents 的 upsert 有 pane 存在性守卫 findPaneById),运行
// 中 agent 经 applyAgentStatusSnapshot 喂注册表;侧栏展开需
// codingMode=true + agentsSidebarOpen=true。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import { useStore, type AgentTodo } from "../../lib/store";

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>("../../lib/tauri");
  return {
    ...actual,
    interactionAnswer: vi.fn().mockResolvedValue("Yes"),
    // cwd 行 home 折叠(2026-09-17):固定 home,与既有侧栏测试同款。
    getHomeDir: vi.fn().mockResolvedValue("/Users/example"),
  };
});

import {
  applyAgentStatusSnapshot,
  __resetRunningAgentsForTests,
} from "../../lib/runningAgents";
import { AgentsSidebar } from "../AgentsSidebar";

const entry = (pane: string) => ({
  tab_id: pane,
  agent_id: "kimi-code",
  display_name: "Kimi Code",
  state: "running" as const,
  excerpt: "",
  options: [],
});

function seedPanes(ids: string[]) {
  useStore.getState().setTerminalTabs(
    ids.map((id) => ({
      id: `tab_${id}`,
      layout: { kind: "leaf" as const, paneId: id },
      panes: {
        [id]: {
          id, sessionId: "", title: id, cwd: "~",
          hasForeground: false, status: "alive" as const, createdAt: 1,
        },
      },
      activePaneId: id,
      createdAt: 1,
    })),
  );
}

function mkTodo(over: Partial<AgentTodo> & { id: string }): AgentTodo {
  return {
    title: over.id,
    brief: "b",
    target: { agentId: "kimi-code" },
    state: "running",
    attempts: 1,
    createdAt: 1,
    ...over,
  };
}

describe("AgentsSidebar 队列 pill(数据源 todoList,只认 running)", () => {
  beforeEach(() => {
    __resetRunningAgentsForTests();
    useStore.setState({ todoList: [], agentsSidebarOpen: true, codingMode: true });
    seedPanes(["p1", "p2"]);
    applyAgentStatusSnapshot([entry("p1"), entry("p2")]);
  });

  it("running 条目在本 pane 卡片显示徽章(文案 queue.state.running)", async () => {
    useStore.setState({
      todoList: [mkTodo({ id: "t1", target: { agentId: "kimi-code", paneId: "p1" } })],
    });
    render(<AgentsSidebar />);
    expect(screen.getByTestId("agents-card-queue-p1")).toHaveTextContent("执行中");
    // PaneCwdLine 的 home 折叠是异步的(getHomeDir promise),等它落定
    // 避免 act() 告警(与既有 cwd 行用例同款 findBy 模式)。
    await screen.findByTestId("agents-card-cwd-p1");
  });

  it("pending / failed 条目不显示徽章", async () => {
    useStore.setState({
      todoList: [
        mkTodo({ id: "t1", state: "pending", target: { agentId: "kimi-code", paneId: "p1" } }),
        mkTodo({ id: "t2", state: "failed", target: { agentId: "kimi-code", paneId: "p2" } }),
      ],
    });
    render(<AgentsSidebar />);
    expect(screen.queryByTestId("agents-card-queue-p1")).toBeNull();
    expect(screen.queryByTestId("agents-card-queue-p2")).toBeNull();
    await screen.findByTestId("agents-card-cwd-p1");
  });

  it("非本 pane 的 running 条目不在该 pane 卡片显示;无 paneId 不显示", async () => {
    useStore.setState({
      todoList: [
        mkTodo({ id: "t1", target: { agentId: "kimi-code", paneId: "p2" } }),
        mkTodo({ id: "t2" }),
      ],
    });
    render(<AgentsSidebar />);
    expect(screen.getByTestId("agents-card-queue-p2")).toBeInTheDocument();
    expect(screen.queryByTestId("agents-card-queue-p1")).toBeNull();
    await screen.findByTestId("agents-card-cwd-p1");
  });
});
