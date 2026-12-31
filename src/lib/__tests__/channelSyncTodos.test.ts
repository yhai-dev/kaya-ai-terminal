// src/lib/__tests__/channelSyncTodos.test.ts
// v2.4.0(2026-09-23,Task 9):前端 todoList 快照推送 channel_sync_todos。
// 包装与 channelSyncTasks 同构({ args: { todos } } 双包装,字段名
// `todos` 与 Rust SyncTodosArgs 逐字对齐);startTaskSnapshotSync 的订阅
// 扩展为同时监听 store.todoList,1s debounce 后与 task 快照一起推送
// (投影复用 queueSnapshotItems,与 task_queue 快照同口径)。
import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));

import { channelSyncTodos } from "../channelClient";
import { startTaskSnapshotSync } from "../llm";
import { useStore, type AgentTodo } from "../store";

const todo = (over: Partial<AgentTodo>): AgentTodo => ({
  id: "t_1",
  title: "写报告",
  brief: "task-9",
  target: { agentId: "kimi-code" },
  state: "pending",
  attempts: 0,
  createdAt: Date.now(),
  ...over,
});

describe("channelSyncTodos", () => {
  beforeEach(() => invokeMock.mockReset());

  it("invoke channel_sync_todos,todos 包在 args 里(snake_case)", async () => {
    await channelSyncTodos([
      {
        seq: 1,
        id: "t_1",
        title: "写报告",
        brief: "task-9",
        state: "pending",
        target_agent_id: "kimi-code",
      },
    ]);
    expect(invokeMock).toHaveBeenCalledWith("channel_sync_todos", {
      args: {
        todos: [
          {
            seq: 1,
            id: "t_1",
            title: "写报告",
            brief: "task-9",
            state: "pending",
            target_agent_id: "kimi-code",
          },
        ],
      },
    });
  });
});

describe("startTaskSnapshotSync todoList 订阅", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
    useStore.setState({ todoList: [] });
  });

  it("todoList 变化 1s debounce 后推送 channel_sync_todos(queueSnapshotItems 投影)", () => {
    startTaskSnapshotSync();
    useStore.setState({ todoList: [todo({})] });
    // debounce 窗口内不推
    expect(invokeMock).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1100);
    expect(invokeMock).toHaveBeenCalledWith("channel_sync_todos", {
      args: {
        todos: [
          {
            seq: 1,
            id: "t_1",
            title: "写报告",
            brief: "task-9",
            state: "pending",
            target_agent_id: "kimi-code",
          },
        ],
      },
    });
  });

  it("tasks/todoList 引用都不变的无关写入不触发推送", () => {
    startTaskSnapshotSync();
    const s = useStore.getState();
    useStore.setState({
      tasks: s.tasks,
      taskFolders: s.taskFolders,
      todoList: s.todoList,
    });
    vi.advanceTimersByTime(1100);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("done 条目不进推送 payload(2026-10-10,spec §7;与 queue_snapshot 同口径)", () => {
    startTaskSnapshotSync();
    useStore.setState({
      todoList: [
        todo({ id: "t_done", state: "done", completedAt: 1, verdictSummary: "已验收" }),
        todo({ id: "t_1" }),
      ],
    });
    vi.advanceTimersByTime(1100);
    expect(invokeMock).toHaveBeenCalledWith("channel_sync_todos", {
      args: {
        todos: [
          {
            seq: 1,
            id: "t_1",
            title: "写报告",
            brief: "task-9",
            state: "pending",
            target_agent_id: "kimi-code",
          },
        ],
      },
    });
  });
});
