// src/lib/__tests__/taskMutations.test.ts
// 2026-10-04 task_list 受控写:task_mutation_requested 事件处理器测试。
// 口径照 queueMutations.test.ts:mutation_id 去重 / 当前桌面会话 /
// action 白名单 / title 校验 / folder 按名字解析(未知 fail-closed)/
// 同名未完成去重;成功 → addTasks + toast。
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useStore } from "../store";
import { handleTaskMutation } from "../taskMutations";
import { getCurrentTurnConversationId } from "../llmEventListener";
import { subscribeToasts, clearAllToasts, type Toast } from "../toast";
import type { TaskMutationEvt } from "../llmTypes";

vi.mock("../llmEventListener", () => ({
  getCurrentTurnConversationId: vi.fn(() => "conv_1"),
}));

const CONV = "conv_1";

// mutation_id 去重落地后,跨用例复用同一 id 会被当重放丢弃 —— 每个用例取唯一 id。
let mutSeq = 0;
function evt(partial: Partial<TaskMutationEvt>): TaskMutationEvt {
  return {
    kind: "task_mutation_requested",
    mutation_id: `tm_${++mutSeq}`,
    conversation_id: CONV,
    action: "create",
    ...partial,
  } as TaskMutationEvt;
}

let toasts: Toast[] = [];

beforeEach(() => {
  vi.mocked(getCurrentTurnConversationId).mockReturnValue(CONV);
  clearAllToasts();
  toasts = [];
  subscribeToasts((list) => {
    toasts = list;
  });
  useStore.setState({ tasks: [], taskFolders: [] });
});

describe("handleTaskMutation(create)", () => {
  it("成功落库(无 folder)+ info toast", async () => {
    await handleTaskMutation(evt({ title: "买牛奶" }));
    const tasks = useStore.getState().tasks;
    expect(tasks).toHaveLength(1);
    expect(tasks[0]).toMatchObject({ title: "买牛奶", completed: false, folderId: null });
    expect(toasts.some((t) => t.kind === "info" && t.text.includes("买牛奶"))).toBe(true);
  });

  it("folder 按名字解析 → 落库带 folderId;title/folder 均 trim", async () => {
    useStore.getState().addFolder("生活");
    const folderId = useStore.getState().taskFolders[0]!.id;
    await handleTaskMutation(evt({ title: "  买牛奶  ", folder: " 生活 " }));
    const tasks = useStore.getState().tasks;
    expect(tasks).toHaveLength(1);
    expect(tasks[0]!.title).toBe("买牛奶");
    expect(tasks[0]!.folderId).toBe(folderId);
  });

  it("未知 folder 名字 → fail-closed 忽略,不落库不 toast", async () => {
    useStore.getState().addFolder("生活");
    await handleTaskMutation(evt({ title: "买牛奶", folder: "不存在" }));
    expect(useStore.getState().tasks).toHaveLength(0);
    expect(toasts).toHaveLength(0);
  });

  it("空 title / 缺 title → 忽略", async () => {
    await handleTaskMutation(evt({ title: "   " }));
    await handleTaskMutation(evt({}));
    expect(useStore.getState().tasks).toHaveLength(0);
  });

  it("title 超长(>200 字符)→ 忽略", async () => {
    await handleTaskMutation(evt({ title: "很".repeat(201) }));
    expect(useStore.getState().tasks).toHaveLength(0);
    // 边界:恰好 200 放行。
    await handleTaskMutation(evt({ title: "很".repeat(200) }));
    expect(useStore.getState().tasks).toHaveLength(1);
  });

  it("重名守卫:同名(trim 后)且未完成的条目已存在 → 忽略", async () => {
    useStore.getState().addTasks(["买牛奶"]);
    await handleTaskMutation(evt({ title: "买牛奶" }));
    await handleTaskMutation(evt({ title: " 买牛奶 " }));
    expect(useStore.getState().tasks).toHaveLength(1);
  });

  it("同名但已完成 → 允许再建(历史记录不挡新条目)", async () => {
    useStore.getState().addTasks(["买牛奶"]);
    const id = useStore.getState().tasks[0]!.id;
    useStore.getState().updateTask(id, { completed: true });
    await handleTaskMutation(evt({ title: "买牛奶" }));
    const tasks = useStore.getState().tasks;
    expect(tasks).toHaveLength(2);
    expect(tasks[1]).toMatchObject({ title: "买牛奶", completed: false });
  });

  it("同名但已归档 → 允许再建(归档条目不在视野内)", async () => {
    useStore.getState().addTasks(["买牛奶"]);
    const id = useStore.getState().tasks[0]!.id;
    useStore.getState().toggleTaskArchived(id);
    await handleTaskMutation(evt({ title: "买牛奶" }));
    expect(useStore.getState().tasks).toHaveLength(2);
  });
});

describe("handleTaskMutation(通用闸门)", () => {
  it("未知 action → fail-closed 忽略", async () => {
    await handleTaskMutation(evt({ action: "delete", title: "买牛奶" }));
    expect(useStore.getState().tasks).toHaveLength(0);
  });

  it("非当前桌面会话(IM/remote)的事件被忽略", async () => {
    await handleTaskMutation({
      kind: "task_mutation_requested",
      mutation_id: `tm_${++mutSeq}`,
      conversation_id: "conv_im",
      action: "create",
      title: "买牛奶",
    });
    expect(useStore.getState().tasks).toHaveLength(0);
  });

  it("mutation_id 去重:同一 id 重放只落一次", async () => {
    const e = evt({ title: "买牛奶" });
    await handleTaskMutation(e);
    await handleTaskMutation(e);
    expect(useStore.getState().tasks).toHaveLength(1);
  });
});
