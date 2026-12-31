// 跨 Agent ToDoList + 任务清单拆实体(2026-09-21 重设计,
// spec: docs/superpowers/specs/2026-09-21-cross-agent-todolist-design.md)
// —— todoList(AgentTodo 四态,2026-10-10 感知底座)与 tasks/taskFolders(记录型,还原自
// a262807a^)的 store 层测试。persist v50 迁移的测试在 Task 2 覆盖,
// 本文件只测运行时 actions。
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useStore, canAgentTodoTransition, remoteAttemptsEqual } from "../store";
import { invokeMock } from "../../test/setup";
import {
  freezeLegacySchedulingWriter,
  LEGACY_WRITE_DENIED,
  REMOTE_WRITE_DENIED,
  requireLegacySchedulingWriter,
  requireRemoteTodoWriter,
} from "../legacySchedulingGate";

describe("todoList store(跨 Agent ToDoList)", () => {
  beforeEach(() => {
    useStore.setState({ todoList: [], todoDockOpen: false });
  });

  it("addAgentTodo 追加规范化条目并返回 id", async () => {
    const id = await useStore.getState().addAgentTodo({
      title: "  把登录页接上 API ",
      brief: "claude 已完成 UI,接手联调",
      target: { agentId: "kimi-code" },
    });
    expect(id).toBeTruthy();
    const q = useStore.getState().todoList;
    expect(q).toHaveLength(1);
    expect(q[0]!.id).toBe(id);
    expect(q[0]!.title).toBe("把登录页接上 API");
    expect(q[0]!.brief).toBe("claude 已完成 UI,接手联调");
    expect(q[0]!.state).toBe("pending");
    expect(q[0]!.attempts).toBe(0);
    expect(q[0]!.everDispatched).toBe(false);
    expect(q[0]!.createdAt).toBeGreaterThan(0);
  });

  it("addAgentTodo 空 title / 空 brief 拒绝:返回 null + console.warn 不入列", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      const st = useStore.getState();
      expect(
        await st.addAgentTodo({ title: "  ", brief: "x", target: { agentId: "kimi-code" } }),
      ).toBeNull();
      expect(
        await st.addAgentTodo({ title: "x", brief: "   ", target: { agentId: "kimi-code" } }),
      ).toBeNull();
      expect(useStore.getState().todoList).toHaveLength(0);
      expect(warn).toHaveBeenCalledTimes(2);
    } finally {
      warn.mockRestore();
    }
  });

  it("canAgentTodoTransition 锁定合法迁移表(2026-10-10 四态:done 是状态)", () => {
    expect(canAgentTodoTransition("pending", "running")).toBe(true);
    expect(canAgentTodoTransition("pending", "failed")).toBe(true);
    expect(canAgentTodoTransition("pending", "done")).toBe(true); // 观察核销
    expect(canAgentTodoTransition("running", "pending")).toBe(true); // 归位(开机归一 / agent 退出)
    expect(canAgentTodoTransition("running", "failed")).toBe(true);
    expect(canAgentTodoTransition("running", "done")).toBe(true); // 验收通过
    expect(canAgentTodoTransition("failed", "pending")).toBe(true); // 重试
    expect(canAgentTodoTransition("failed", "running")).toBe(true); // sensing_failed 重新观察
    expect(canAgentTodoTransition("failed", "done")).toBe(true); // 标记完成
    // done 是终态:四向全拒,只能删除。
    expect(canAgentTodoTransition("done", "pending")).toBe(false);
    expect(canAgentTodoTransition("done", "running")).toBe(false);
    expect(canAgentTodoTransition("done", "failed")).toBe(false);
    expect(canAgentTodoTransition("done", "done")).toBe(false);
    expect(canAgentTodoTransition("pending", "pending")).toBe(false);
    expect(canAgentTodoTransition("running", "running")).toBe(false);
    expect(canAgentTodoTransition("failed", "failed")).toBe(false);
  });

  it("transitionAgentTodo 拒绝非法迁移(不变更,返回 false)", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    expect(await useStore.getState().transitionAgentTodo(id, "failed")).toBe(true); // pending → failed 合法
    expect(await useStore.getState().transitionAgentTodo("nope", "pending")).toBe(false);
    expect(await useStore.getState().transitionAgentTodo(id, "running")).toBe(true); // failed → running 合法(2026-10-10 四态)
    expect(useStore.getState().todoList[0]!.state).toBe("running");
  });

  it("transitionAgentTodo:→failed 记 failReason,翻离 failed 清掉", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    const st = useStore.getState();
    expect(await st.transitionAgentTodo(id, "running")).toBe(true);
    expect(await useStore.getState().transitionAgentTodo(id, "failed", "验收没过:测试红")).toBe(true);
    expect(useStore.getState().todoList[0]!.failReason).toBe("验收没过:测试红");
    // failed → pending 翻离时清掉旧原因。
    expect(await useStore.getState().transitionAgentTodo(id, "pending")).toBe(true);
    expect(useStore.getState().todoList[0]!.failReason).toBeUndefined();
  });

  it("transitionAgentTodo:pending → running 打 dispatchedAt", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    expect(useStore.getState().todoList[0]!.dispatchedAt).toBeUndefined();
    expect(await useStore.getState().transitionAgentTodo(id, "running")).toBe(true);
    expect(useStore.getState().todoList[0]!.dispatchedAt).toBeGreaterThan(0);
  });

  it("retryAgentTodo:failed → pending,attempts 清零,清 failReason/dispatchedAt/remoteLink", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    const st = useStore.getState();
    await st.transitionAgentTodo(id, "running");
    await useStore.getState().transitionAgentTodo(id, "failed", "测试没全过");
    // 模拟引擎烧过 attempts + 跨机断线标记(2026-10-16,Task 9 fix round 1:
    // 重试 = 重头来过,旧 link down 会让 reconciling 闸误伤新一轮)。
    // 2026-10-18 发版 review C1:wire id 同清(下一轮派发新铸)。
    useStore.setState((s) => ({
      todoList: s.todoList.map((t) =>
        t.id === id
          ? {
              ...t,
              attempts: 3,
              remoteLink: { deviceId: "dev-b", linkState: "down" as const, downSince: 1 },
              remoteTaskId: "wire-1",
            }
          : t,
      ),
    }));
    await useStore.getState().retryAgentTodo(id);
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("pending");
    expect(item.attempts).toBe(0);
    expect(item.everDispatched).toBe(true);
    expect(item.failReason).toBeUndefined();
    expect(item.dispatchedAt).toBeUndefined();
    expect(item.remoteLink).toBeUndefined();
    expect(item.remoteTaskId).toBeUndefined();
  });

  it("retryAgentTodo 对非 failed 条目是 no-op", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    await useStore.getState().retryAgentTodo(id);
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    await useStore.getState().transitionAgentTodo(id, "running");
    await useStore.getState().retryAgentTodo(id);
    expect(useStore.getState().todoList[0]!.state).toBe("running");
  });

  it("requeueAgentTodo:running → pending,attempts+1,清 dispatchedAt(引擎 agent 退出归位,ledger Ruling)", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code", paneId: "pane_1" },
    }))!;
    await useStore.getState().transitionAgentTodo(id, "running");
    expect(useStore.getState().todoList[0]!.dispatchedAt).toBeGreaterThan(0);
    await useStore.getState().requeueAgentTodo(id);
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("pending");
    expect(item.attempts).toBe(1);
    expect(item.dispatchedAt).toBeUndefined();
    // 非 running 条目是 no-op(不重复烧 attempts)。
    await useStore.getState().requeueAgentTodo(id);
    expect(useStore.getState().todoList[0]!.attempts).toBe(1);
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
  });

  it("markAgentTodoRunning:pending → running + attempts+1 + 回填 paneId + 打 dispatchedAt;非 pending 拒绝", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code" }, // 无 paneId
    }))!;
    expect(await useStore.getState().markAgentTodoRunning(id, "pane_9")).toBe(true);
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("running");
    expect(item.attempts).toBe(1);
    expect(item.target).toEqual({ agentId: "kimi-code", paneId: "pane_9" });
    expect(item.dispatchedAt).toBeGreaterThan(0);
    // 已 running:拒绝(引擎回滚不经过这里)。
    expect(await useStore.getState().markAgentTodoRunning(id, "pane_1")).toBe(false);
    expect(useStore.getState().todoList[0]!.attempts).toBe(1);
  });

  it("removeAgentTodo 删除条目(done 终态与显式删除的归宿)", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    await useStore.getState().removeAgentTodo(id);
    expect(useStore.getState().todoList).toHaveLength(0);
  });

  // ---- adopt 接管(2026-09-26,spec 2026-09-26-todo-adopt-realtime-design.md §3)----
  // pending → running 的第二条路径:kaya 没派发,但观测到目标 pane 在忙,
  // 认领它并接管验收生命周期。与 markAgentTodoRunning 的本质区别:不烧
  // attempts(refundAttempt 的成对记账只配 dispatch 回合)。
  it("adoptAgentTodo:pending → running,不加 attempts,回填 paneId,记 adopted/adoptedFrom/adoptedAt", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code" }, // 无 paneId
    }))!;
    expect(await useStore.getState().adoptAgentTodo(id, "pane_9", "agent_fallback")).toBe(true);
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("running");
    // 没派发就不烧次数 —— 与 markAgentTodoRunning 的分水岭。
    expect(item.attempts).toBe(0);
    expect(item.target).toEqual({ agentId: "kimi-code", paneId: "pane_9" });
    expect(item.adopted).toBe(true);
    expect(item.adoptedFrom).toBe("agent_fallback");
    expect(item.adoptedAt).toBeGreaterThan(0);
    // 接管不打 dispatchedAt(那是派发时间戳,语义不混)。
    expect(item.dispatchedAt).toBeUndefined();
  });

  it("adoptAgentTodo 对 running/failed 幂等拒绝(返回 false,不变更)", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    expect(await useStore.getState().adoptAgentTodo(id, "pane_1", "pane")).toBe(true);
    // 已 running(busy 事件重复到达):拒绝,attempts/来源不被覆写。
    expect(await useStore.getState().adoptAgentTodo(id, "pane_2", "agent_fallback")).toBe(false);
    const running = useStore.getState().todoList[0]!;
    expect(running.target.paneId).toBe("pane_1");
    expect(running.adoptedFrom).toBe("pane");
    // failed 同样拒绝。
    await useStore.getState().transitionAgentTodo(id, "failed", "x");
    expect(await useStore.getState().adoptAgentTodo(id, "pane_1", "pane")).toBe(false);
    expect(useStore.getState().todoList[0]!.state).toBe("failed");
  });

  it("markAgentTodoRunning 清 adopted 标记(真实派发把「接管」升级为「派发」)", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    await useStore.getState().adoptAgentTodo(id, "pane_1", "pane");
    // 归位(不烧 attempts,引擎对 adopted 条目的退出路径)后再真实派发。
    await useStore.getState().transitionAgentTodo(id, "pending");
    expect(await useStore.getState().markAgentTodoRunning(id, "pane_1")).toBe(true);
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("running");
    expect(item.attempts).toBe(1); // 这次是派发,正常 +1
    expect(item.adopted).toBeUndefined();
    expect(item.adoptedFrom).toBeUndefined();
    expect(item.adoptedAt).toBeUndefined();
  });

  it("unpinAgentTodoPane:清该 pane 的 target.paneId(非 running)与 watchPaneId(全态);running 的 target 不动", async () => {
    const st = useStore.getState();
    const a = (await st.addAgentTodo({
      title: "失败钉", brief: "b", target: { agentId: "kimi-code", paneId: "pane_1" },
    }))!;
    const b = (await st.addAgentTodo({
      title: "观望", brief: "b", target: { agentId: "kimi-code" }, watchPaneId: "pane_1",
    }))!;
    const c = (await st.addAgentTodo({
      title: "在途", brief: "b", target: { agentId: "kimi-code", paneId: "pane_1" },
    }))!;
    const d = (await st.addAgentTodo({
      title: "别 pane", brief: "b", target: { agentId: "kimi-code", paneId: "pane_2" },
    }))!;
    await useStore.getState().transitionAgentTodo(a, "failed", "x");
    await useStore.getState().markAgentTodoRunning(c, "pane_1");
    await useStore.getState().unpinAgentTodoPane("pane_1");
    const q = useStore.getState().todoList;
    // failed 的 target 指针清掉(watchPaneId 不涉及)。
    expect(q.find((t) => t.id === a)!.target).toEqual({ agentId: "kimi-code" });
    // watchPaneId 全态清(pending 的 b)。
    expect(q.find((t) => t.id === b)!.watchPaneId).toBeUndefined();
    // running 的 target 是在途回合指针,不动(归位由引擎先做)。
    expect(q.find((t) => t.id === c)!.target).toEqual({ agentId: "kimi-code", paneId: "pane_1" });
    // 别的 pane 不受影响。
    expect(q.find((t) => t.id === d)!.target).toEqual({ agentId: "kimi-code", paneId: "pane_2" });
  });

  it("旧退出清钉等待authority期间的新绑定和新任务不被迟到清理", async () => {
    const id = (await useStore.getState().addAgentTodo({title:"旧任务",brief:"b",target:{agentId:"kimi-code",paneId:"pane_1"}}))!;
    let complete!: (value: unknown) => void;
    invokeMock.mockImplementationOnce(() => new Promise((resolve) => { complete=resolve; }));
    const cleanup=useStore.getState().unpinAgentTodoPane("pane_1");
    await useStore.getState().repinAgentTodoPane(id,"pane_1");
    const next=(await useStore.getState().addAgentTodo({title:"新实例任务",brief:"b",target:{agentId:"kimi-code",paneId:"pane_1"}}))!;
    complete({authority:"legacy",writer_epoch:0,tombstone:false});
    await cleanup;
    expect(useStore.getState().todoList.find((item)=>item.id===id)?.target.paneId).toBe("pane_1");
    expect(useStore.getState().todoList.find((item)=>item.id===next)?.target.paneId).toBe("pane_1");
  });

  it("远端观察窗格退出时各条目沿用自身的写权威", async () => {
    const st = useStore.getState();
    const watchPaneId = "remote:dev-b:watch-pane";
    const local = (await st.addAgentTodo({
      title: "本机待办", brief: "b", target: { agentId: "kimi-code", paneId: "local-target" }, watchPaneId,
    }))!;
    const remote = (await st.addAgentTodo({
      title: "远程待办", brief: "b",
      target: { agentId: "kimi-code", deviceId: "dev-c", paneId: "remote:dev-c:remote-target" }, watchPaneId,
    }))!;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "coordination_scheduling_authority") {
        return { authority: "coordination", writer_epoch: 4, tombstone: true };
      }
    });

    await st.unpinAgentTodoPane(watchPaneId);

    const current = useStore.getState().todoList;
    expect(current.find((todo) => todo.id === local)).toMatchObject({
      target: { agentId: "kimi-code", paneId: "local-target" }, watchPaneId,
    });
    expect(current.find((todo) => todo.id === remote)?.watchPaneId).toBeUndefined();
    expect(current.find((todo) => todo.id === remote)?.target).toEqual({
      agentId: "kimi-code", deviceId: "dev-c", paneId: "remote:dev-c:remote-target",
    });
  });

  it("unpinAllAgentTodoPanes:清全部实例指针(running 只清 watchPaneId)", async () => {
    const st = useStore.getState();
    const a = (await st.addAgentTodo({
      title: "a", brief: "b", target: { agentId: "kimi-code", paneId: "pane_1" },
    }))!;
    const b = (await st.addAgentTodo({
      title: "b", brief: "b", target: { agentId: "codex", paneId: "pane_2" },
    }))!;
    await useStore.getState().markAgentTodoRunning(b, "pane_2");
    await useStore.getState().unpinAllAgentTodoPanes();
    const q = useStore.getState().todoList;
    expect(q.find((t) => t.id === a)!.target).toEqual({ agentId: "kimi-code" });
    // running 的 target 保留(在途指针),watchPaneId 清掉。
    expect(q.find((t) => t.id === b)!.target).toEqual({ agentId: "codex", paneId: "pane_2" });
    expect(q.find((t) => t.id === b)!.watchPaneId).toBeUndefined();
  });

  it("todoDockOpen 缺省 false(默认收起),setTodoDockOpen 开合", () => {
    // 缺省断言走 getInitialState()(zustand 5)—— 读 create 的真初始值,
    // 不受本文件 beforeEach 的 setState 重置影响(此前直接断言 getState()
    // 是自欺:beforeEach 已把 todoDockOpen 写成 false,实现缺省成真也照过)。
    expect(useStore.getInitialState().todoDockOpen).toBe(false);
    useStore.getState().setTodoDockOpen(true);
    expect(useStore.getState().todoDockOpen).toBe(true);
    useStore.getState().setTodoDockOpen(false);
    expect(useStore.getState().todoDockOpen).toBe(false);
  });

  describe("四态迁移 + done 留痕(2026-10-10 感知底座)", () => {
    it("pending → done(观察核销)与 running → done(验收通过)合法", async () => {
      const id = (await useStore.getState().addAgentTodo({
        title: "联调", brief: "b", target: { agentId: "kimi-code" },
      }))!;
      expect(await useStore.getState().completeAgentTodo(id, { verdictSummary: "屏尾显示测试全绿" })).toBe(true);
      const item = useStore.getState().todoList.find((t) => t.id === id)!;
      expect(item.state).toBe("done");
      expect(item.completedAt).toBeGreaterThan(0);
      expect(item.verdictSummary).toBe("屏尾显示测试全绿");
    });

    it("failed → running(sensing_failed 重新观察)与 failed → done(标记完成)合法", async () => {
      const id = (await useStore.getState().addAgentTodo({
        title: "联调", brief: "b", target: { agentId: "kimi-code", paneId: "p1" },
      }))!;
      await useStore.getState().markAgentTodoRunning(id, "p1");
      expect(await useStore.getState().transitionAgentTodo(id, "failed", "感知不明", "sensing_failed")).toBe(true);
      expect(useStore.getState().todoList[0]!.failCause).toBe("sensing_failed");
      // failed → running(重新观察):failReason/failCause 翻离即清。
      expect(await useStore.getState().transitionAgentTodo(id, "running")).toBe(true);
      expect(useStore.getState().todoList[0]!.failCause).toBeUndefined();
      expect(useStore.getState().todoList[0]!.failReason).toBeUndefined();
      // 回 failed 后 → done(用户人工确认)。
      await useStore.getState().transitionAgentTodo(id, "failed", "仍不明", "sensing_failed");
      expect(await useStore.getState().completeAgentTodo(id, { verdictSummary: "用户人工确认" })).toBe(true);
      const done = useStore.getState().todoList.find((t) => t.id === id)!;
      expect(done.state).toBe("done");
      expect(done.failCause).toBeUndefined();
    });

    it("done 不可迁移(四向全拒);failed 非法组合仍拒", async () => {
      const id = (await useStore.getState().addAgentTodo({
        title: "联调", brief: "b", target: { agentId: "kimi-code" },
      }))!;
      await useStore.getState().completeAgentTodo(id);
      for (const to of ["pending", "running", "failed"] as const) {
        expect(await useStore.getState().transitionAgentTodo(id, to)).toBe(false);
      }
      expect(useStore.getState().todoList[0]!.state).toBe("done");
      // done 条目只能删除。
      await useStore.getState().removeAgentTodo(id);
      expect(useStore.getState().todoList).toHaveLength(0);
    });

    it("I1(2026-10-18 发版 review):转 failed/done 清 remoteLink+remoteTaskId;pending/running 保留", async () => {
      const id = (await useStore.getState().addAgentTodo({
        title: "t", brief: "b", target: { agentId: "kimi-code", deviceId: "dev-b" },
      }))!;
      await useStore.getState().markAgentTodoRunning(id, "remote:dev-b:t1");
      const seedLink = () =>
        useStore.setState((s) => ({
          todoList: s.todoList.map((t) =>
            t.id === id
              ? {
                  ...t,
                  remoteLink: { deviceId: "dev-b", linkState: "down" as const, downSince: 1 },
                  remoteTaskId: "wire-1",
                }
              : t,
          ),
        }));
      seedLink();
      // pending/running 非终态:保留(对账窗口 / 断线语义依赖)。
      await useStore.getState().transitionAgentTodo(id, "pending");
      expect(useStore.getState().todoList[0]!.remoteLink?.linkState).toBe("down");
      expect(useStore.getState().todoList[0]!.remoteTaskId).toBe("wire-1");
      await useStore.getState().transitionAgentTodo(id, "running");
      expect(useStore.getState().todoList[0]!.remoteTaskId).toBe("wire-1");
      // failed(终态):清 —— 否则 failed 行永远挂「重连中」且行操作被
      // linkDown 闸藏死。
      await useStore.getState().transitionAgentTodo(id, "failed", "对端失败", "agent_failed");
      expect(useStore.getState().todoList[0]!.remoteLink).toBeUndefined();
      expect(useStore.getState().todoList[0]!.remoteTaskId).toBeUndefined();
      // done(completeAgentTodo):同清(failed → done 人工确认)。
      seedLink();
      expect(await useStore.getState().completeAgentTodo(id, { verdictSummary: "人工确认" })).toBe(true);
      expect(useStore.getState().todoList[0]!.remoteLink).toBeUndefined();
      expect(useStore.getState().todoList[0]!.remoteTaskId).toBeUndefined();
    });

    it("completeAgentTodo 对不存在的条目返回 false,不落 FIFO", async () => {
      expect(await useStore.getState().completeAgentTodo("ghost")).toBe(false);
    });

    it("done 容量 DONE_MAX_ITEMS=50 FIFO:超限移除最旧 completedAt", async () => {
      const ids: string[] = [];
      for (let i = 0; i < 51; i++) {
        const id = (await useStore.getState().addAgentTodo({
          title: `t${i}`, brief: "b", target: { agentId: "kimi-code" },
        }))!;
        // 手工造递增 completedAt,避开墙钟同毫秒并列(时序反模式 §1)。
        useStore.setState((s) => ({
          todoList: s.todoList.map((t) => (t.id === id ? { ...t } : t)),
        }));
        await useStore.getState().completeAgentTodo(id);
        useStore.setState((s) => ({
          todoList: s.todoList.map((t) =>
            t.id === id ? { ...t, completedAt: i + 1 } : t,
          ),
        }));
        ids.push(id);
      }
      const list = useStore.getState().todoList;
      expect(list.filter((t) => t.state === "done")).toHaveLength(50);
      expect(list.some((t) => t.id === ids[0])).toBe(false); // 最旧的被 FIFO 淘汰
      expect(list.some((t) => t.id === ids[50])).toBe(true);
    });

    it("clearDoneAgentTodos 只清 done,pending/running/failed 不动", async () => {
      const a = (await useStore.getState().addAgentTodo({ title: "a", brief: "b", target: { agentId: "kimi-code" } }))!;
      const b = (await useStore.getState().addAgentTodo({ title: "b", brief: "b", target: { agentId: "kimi-code" } }))!;
      await useStore.getState().completeAgentTodo(a);
      await useStore.getState().clearDoneAgentTodos();
      const list = useStore.getState().todoList;
      expect(list).toHaveLength(1);
      expect(list[0]!.id).toBe(b);
    });
  });
});

// 记录型 actions 冒烟 —— 用例恢复自 a262807a^ 的 store.tasks.test.ts
// (剔除两条 migrate/rehydrate 用例:persist v50 迁移是 Task 2 的范围)。
describe("task store(记录型,还原自 a262807a^)", () => {
  beforeEach(() => {
    useStore.setState({ tasks: [], taskFolders: [], taskPanelOpen: false });
  });

  it("addTasks appends trimmed, non-empty tasks with ids", () => {
    const st = useStore.getState();
    st.addTasks(["  写周报 ", "", "  "]);
    const tasks = useStore.getState().tasks;
    expect(tasks).toHaveLength(1);
    expect(tasks[0]!.title).toBe("写周报");
    expect(tasks[0]!.id).toBeTruthy();
    expect(tasks[0]!.completed).toBe(false);
    expect(tasks[0]!.createdAt).toBeGreaterThan(0);
  });

  it("updateTask patches title and updates updatedAt", () => {
    useStore.getState().addTasks(["a"]);
    const id = useStore.getState().tasks[0]!.id;
    const createdAt = useStore.getState().tasks[0]!.createdAt;
    useStore.getState().updateTask(id, { title: "b" });
    const updated = useStore.getState().tasks[0]!;
    expect(updated.title).toBe("b");
    expect(updated.updatedAt).toBeGreaterThanOrEqual(createdAt);
  });

  it("updateTask 把 completed 置 true 时兜底清 inProgress(review round-2 加固)", () => {
    useStore.getState().addTasks(["a"]);
    const id = useStore.getState().tasks[0]!.id;
    useStore.getState().toggleTaskInProgress(id);
    expect(useStore.getState().tasks[0]!.inProgress).toBe(true);
    // 未来 LLM 若经 updateTask 标完成,互斥兜底必须生效。
    useStore.getState().updateTask(id, { completed: true });
    expect(useStore.getState().tasks[0]!.completed).toBe(true);
    expect(useStore.getState().tasks[0]!.inProgress).toBe(false);
    // 非 completed 的 patch(如改标题)不清 inProgress。
    useStore.getState().toggleTask(id); // 取消完成
    useStore.getState().toggleTaskInProgress(id); // 重新标记进行中
    useStore.getState().updateTask(id, { title: "b" });
    expect(useStore.getState().tasks[0]!.inProgress).toBe(true);
    expect(useStore.getState().tasks[0]!.title).toBe("b");
  });

  it("updateTask 的 inProgress patch 必须生效(review round-3 修复)", () => {
    useStore.getState().addTasks(["a"]);
    const id = useStore.getState().tasks[0]!.id;
    useStore.getState().updateTask(id, { inProgress: true });
    expect(useStore.getState().tasks[0]!.inProgress).toBe(true);
    useStore.getState().updateTask(id, { inProgress: false });
    expect(useStore.getState().tasks[0]!.inProgress).toBe(false);
    // completed 互斥兜底仍优先于 inProgress patch。
    useStore.getState().updateTask(id, { completed: true, inProgress: true });
    expect(useStore.getState().tasks[0]!.completed).toBe(true);
    expect(useStore.getState().tasks[0]!.inProgress).toBe(false);
  });

  it("deleteTask removes by id", () => {
    useStore.getState().addTasks(["a", "b"]);
    const id = useStore.getState().tasks[0]!.id;
    useStore.getState().deleteTask(id);
    expect(useStore.getState().tasks.map((t) => t.title)).toEqual(["b"]);
  });

  it("deleteAllTasks 清空任务清单", () => {
    useStore.getState().addTasks(["a", "b"]);
    useStore.getState().deleteAllTasks();
    expect(useStore.getState().tasks).toHaveLength(0);
  });

  it("toggleTask flips completed", () => {
    useStore.getState().addTasks(["a"]);
    const id = useStore.getState().tasks[0]!.id;
    useStore.getState().toggleTask(id);
    expect(useStore.getState().tasks[0]!.completed).toBe(true);
  });

  it("toggleTaskInProgress flips inProgress(v36)", () => {
    useStore.getState().addTasks(["a"]);
    const id = useStore.getState().tasks[0]!.id;
    // 新任务缺省非进行中(undefined)。
    expect(useStore.getState().tasks[0]!.inProgress).toBeFalsy();
    useStore.getState().toggleTaskInProgress(id);
    expect(useStore.getState().tasks[0]!.inProgress).toBe(true);
    useStore.getState().toggleTaskInProgress(id);
    expect(useStore.getState().tasks[0]!.inProgress).toBe(false);
  });

  it("进行中与完成互斥:标记进行中清 completed,勾选完成清 inProgress(v36)", () => {
    useStore.getState().addTasks(["a"]);
    const id = useStore.getState().tasks[0]!.id;
    // 完成 → 标记进行中:completed 被清掉。
    useStore.getState().toggleTask(id);
    expect(useStore.getState().tasks[0]!.completed).toBe(true);
    useStore.getState().toggleTaskInProgress(id);
    expect(useStore.getState().tasks[0]!.inProgress).toBe(true);
    expect(useStore.getState().tasks[0]!.completed).toBe(false);
    // 进行中 → 勾选完成:inProgress 被清掉。
    useStore.getState().toggleTask(id);
    expect(useStore.getState().tasks[0]!.completed).toBe(true);
    expect(useStore.getState().tasks[0]!.inProgress).toBe(false);
    // 取消完成不影响(已经 false 的)inProgress。
    useStore.getState().toggleTask(id);
    expect(useStore.getState().tasks[0]!.completed).toBe(false);
    expect(useStore.getState().tasks[0]!.inProgress).toBe(false);
  });

  it("addTasks with folderId lands tasks in that folder", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["写周报"], folderId);
    useStore.getState().addTasks(["买牛奶"]);
    const tasks = useStore.getState().tasks;
    expect(tasks[0]!.folderId).toBe(folderId);
    expect(tasks[1]!.folderId).toBeNull();
  });

  it("addFolder trims and ignores empty names", () => {
    useStore.getState().addFolder("  工作  ");
    useStore.getState().addFolder("   ");
    const folders = useStore.getState().taskFolders;
    expect(folders).toHaveLength(1);
    expect(folders[0]!.name).toBe("工作");
    expect(folders[0]!.collapsed).toBe(false);
  });

  it("renameFolder renames and ignores empty names", () => {
    useStore.getState().addFolder("工作");
    const id = useStore.getState().taskFolders[0]!.id;
    useStore.getState().renameFolder(id, "  生活 ");
    expect(useStore.getState().taskFolders[0]!.name).toBe("生活");
    useStore.getState().renameFolder(id, "   ");
    expect(useStore.getState().taskFolders[0]!.name).toBe("生活");
  });

  it("deleteFolder 不级联删除:组内任务移回未分组", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["写周报"], folderId);
    useStore.getState().deleteFolder(folderId);
    expect(useStore.getState().taskFolders).toHaveLength(0);
    const tasks = useStore.getState().tasks;
    expect(tasks).toHaveLength(1);
    expect(tasks[0]!.folderId).toBeNull();
  });

  it("toggleFolderCollapsed flips collapsed", () => {
    useStore.getState().addFolder("工作");
    const id = useStore.getState().taskFolders[0]!.id;
    useStore.getState().toggleFolderCollapsed(id);
    expect(useStore.getState().taskFolders[0]!.collapsed).toBe(true);
    useStore.getState().toggleFolderCollapsed(id);
    expect(useStore.getState().taskFolders[0]!.collapsed).toBe(false);
  });

  it("moveTaskToFolder moves between folder and ungrouped", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["a"]);
    const taskId = useStore.getState().tasks[0]!.id;
    useStore.getState().moveTaskToFolder(taskId, folderId);
    expect(useStore.getState().tasks[0]!.folderId).toBe(folderId);
    useStore.getState().moveTaskToFolder(taskId, null);
    expect(useStore.getState().tasks[0]!.folderId).toBeNull();
  });

  it("addTasks/moveTaskToFolder 把悬空 folderId 拦成 null(review 2026-08-19)", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().deleteFolder(folderId);
    useStore.getState().addTasks(["写周报"], folderId);
    expect(useStore.getState().tasks[0]!.folderId).toBeNull();
    useStore
      .getState()
      .moveTaskToFolder(useStore.getState().tasks[0]!.id, folderId);
    expect(useStore.getState().tasks[0]!.folderId).toBeNull();
  });

  it("toggleTaskArchived 翻 archived + updatedAt(v46)", () => {
    useStore.getState().addTasks(["a"]);
    const id = useStore.getState().tasks[0]!.id;
    const createdAt = useStore.getState().tasks[0]!.createdAt;
    // 新任务缺省非归档(undefined)。
    expect(useStore.getState().tasks[0]!.archived).toBeFalsy();
    useStore.getState().toggleTaskArchived(id);
    const archived = useStore.getState().tasks[0]!;
    expect(archived.archived).toBe(true);
    expect(archived.updatedAt).toBeGreaterThanOrEqual(createdAt);
    // 再翻一次恢复。
    useStore.getState().toggleTaskArchived(id);
    expect(useStore.getState().tasks[0]!.archived).toBe(false);
  });

  it("toggleTaskArchived 不动 completed/inProgress,保留 folderId(v46)", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["a"], folderId);
    const id = useStore.getState().tasks[0]!.id;
    // 进行中任务归档:两态与分组原样保留。
    useStore.getState().toggleTaskInProgress(id);
    useStore.getState().toggleTaskArchived(id);
    const t = useStore.getState().tasks[0]!;
    expect(t.archived).toBe(true);
    expect(t.inProgress).toBe(true);
    expect(t.completed).toBe(false);
    expect(t.folderId).toBe(folderId);
    // 恢复后 folderId 原样(回到原分组)。
    useStore.getState().toggleTaskArchived(id);
    expect(useStore.getState().tasks[0]!.folderId).toBe(folderId);
    // 已完成任务归档:completed 同样不动。
    useStore.getState().toggleTask(id);
    useStore.getState().toggleTaskArchived(id);
    const t2 = useStore.getState().tasks[0]!;
    expect(t2.archived).toBe(true);
    expect(t2.completed).toBe(true);
    expect(t2.inProgress).toBe(false);
  });

  it("toggleTaskArchived 不存在 id 是 no-op", () => {
    useStore.getState().addTasks(["a"]);
    const before = useStore.getState().tasks;
    useStore.getState().toggleTaskArchived("nope");
    expect(useStore.getState().tasks).toEqual(before);
  });
});

describe("legacy scheduling writer gate", () => {
  beforeEach(() => {
    useStore.setState({ todoList: [] });
  });

  it.each([
    { authority: "migrating", tombstone: true },
    { authority: "coordination", tombstone: false },
    { authority: "legacy", tombstone: true },
  ] as const)("拒绝 $authority/tombstone=$tombstone 的旧写", async ({ authority, tombstone }) => {
    const id = (await useStore.getState().addAgentTodo({
      title: "保留", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    invokeMock.mockImplementation(async (cmd) => cmd === "coordination_scheduling_authority"
      ? { authority, writer_epoch: 7, tombstone }
      : undefined);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      expect(await useStore.getState().addAgentTodo({
        title: "新任务", brief: "b", target: { agentId: "kimi-code" },
      })).toBeNull();
      expect(await useStore.getState().transitionAgentTodo(id, "running")).toBe(false);
      await useStore.getState().removeAgentTodo(id);
      expect(useStore.getState().todoList).toHaveLength(1);
      expect(useStore.getState().todoList[0]).toMatchObject({ id, state: "pending", attempts: 0 });
      await expect(requireLegacySchedulingWriter()).rejects.toThrow(LEGACY_WRITE_DENIED);
    } finally {
      warn.mockRestore();
    }
  });

  it("authority IPC 失败或形状异常也 fail-closed", async () => {
    invokeMock.mockRejectedValueOnce(new Error("ipc unavailable"));
    await expect(requireLegacySchedulingWriter()).rejects.toThrow(LEGACY_WRITE_DENIED);
    invokeMock.mockResolvedValueOnce(undefined);
    await expect(requireLegacySchedulingWriter()).rejects.toThrow(LEGACY_WRITE_DENIED);
  });

  it("cutover 本地冻结阻止已在途旧权限读取落回任务写入", async () => {
    let completeRead!: (snapshot: unknown) => void;
    invokeMock.mockImplementationOnce(() => new Promise((resolve) => { completeRead = resolve; }));
    const pending = useStore.getState().addAgentTodo({
      title: "迟到写入", brief: "b", target: { agentId: "kimi-code" },
    });
    const release = freezeLegacySchedulingWriter();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      completeRead({ authority: "legacy", writer_epoch: 0, tombstone: false });
      expect(await pending).toBeNull();
      expect(useStore.getState().todoList).toEqual([]);
    } finally {
      release();
      release(); // 幂等释放不得误解冻其他调用方。
      warn.mockRestore();
    }
    expect(await useStore.getState().addAgentTodo({
      title: "已解冻", brief: "b", target: { agentId: "kimi-code" },
    })).toBeTruthy();
  });

  it.each([
    { authority: "legacy", writer_epoch: 0 },
    { authority: "legacy", writer_epoch: 0, tombstone: 0 },
    { authority: "legacy", tombstone: false },
    { authority: "legacy", writer_epoch: -1, tombstone: false },
    { authority: "legacy", writer_epoch: 1.5, tombstone: false },
  ])("不完整的持久门禁快照禁止旧任务写入: %j", async (snapshot) => {
    invokeMock.mockResolvedValue(snapshot);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      expect(await useStore.getState().addAgentTodo({
        title: "拒绝入列", brief: "b", target: { agentId: "kimi-code" },
      })).toBeNull();
      expect(useStore.getState().todoList).toEqual([]);
    } finally {
      warn.mockRestore();
    }
  });

  it("PR #223 Round-2 #2/#4: coordination 权威下仍拒绝全部本机写、仅允许远程 Todo 写；migrating 与本地冻结拒绝远程 Todo 写", async () => {
    const localId = (await useStore.getState().addAgentTodo({
      title: "本机保留", brief: "b", target: { agentId: "kimi-code", paneId: "p-local" },
    }))!;
    const remoteExistingId = (await useStore.getState().addAgentTodo({
      title: "跨机保留", brief: "b", target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
    }))!;

    // 切到 coordination 权威（tombstone: true）
    invokeMock.mockImplementation(async (cmd) =>
      cmd === "coordination_scheduling_authority"
        ? { authority: "coordination", writer_epoch: 3, tombstone: true }
        : undefined,
    );
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      // 本机 Todo 一律拒绝
      await expect(requireLegacySchedulingWriter()).rejects.toThrow(LEGACY_WRITE_DENIED);
      expect(await useStore.getState().addAgentTodo({
        title: "本机新任务", brief: "b", target: { agentId: "kimi-code" },
      })).toBeNull();
      expect(await useStore.getState().markAgentTodoRunning(localId, "p-local")).toBe(false);
      expect(await useStore.getState().transitionAgentTodo(localId, "failed", "err")).toBe(false);
      expect(await useStore.getState().completeAgentTodo(localId)).toBe(false);
      await useStore.getState().repinAgentTodoPane(localId, "p-other");
      await useStore.getState().removeAgentTodo(localId);
      await useStore.getState().patchAgentTodoList((items) => items.map((t) => ({ ...t, title: "篡改" })));
      expect(useStore.getState().todoList.find((t) => t.id === localId)).toMatchObject({
        title: "本机保留",
        state: "pending",
      });

      // 远程 Todo 允许读写，且 patchAgentTodoList(..., "remote") 不得改写或删除本机条目
      await expect(requireRemoteTodoWriter()).resolves.toMatchObject({ authority: "coordination", writer_epoch: 3 });
      const remoteNewId = (await useStore.getState().addAgentTodo({
        title: "跨机新任务", brief: "b", target: { agentId: "kimi-code", deviceId: "dev-b" },
      }))!;
      expect(remoteNewId).toBeTruthy();

      expect(await useStore.getState().setAgentTodoRemoteAttempt(localId, {
        status: "sending",
        deviceId: "dev-b",
        paneId: "remote:dev-b:t1",
        tabId: "t1",
        agentId: "kimi-code",
        generation: "g1",
        startedAt: 1,
      })).toBe(false);

      expect(await useStore.getState().setAgentTodoRemoteAttempt(remoteNewId, {
        status: "sending",
        deviceId: "dev-b",
        paneId: "remote:dev-b:t1",
        tabId: "t1",
        agentId: "kimi-code",
        generation: "g1",
        startedAt: 1,
      })).toBe(true);
      expect(useStore.getState().todoList.find((t) => t.id === remoteNewId)?.remoteAttempt?.status).toBe("sending");

      // markAgentTodoRunning 清除 remoteAttempt
      expect(await useStore.getState().markAgentTodoRunning(remoteNewId, "remote:dev-b:t1")).toBe(true);
      const runningRemote = useStore.getState().todoList.find((t) => t.id === remoteNewId)!;
      expect(runningRemote.state).toBe("running");
      expect(runningRemote.remoteAttempt).toBeUndefined();
      // 非 pending 时 setAgentTodoRemoteAttempt 拒绝
      expect(await useStore.getState().setAgentTodoRemoteAttempt(remoteNewId, {
        status: "sending",
        deviceId: "dev-b",
        paneId: "remote:dev-b:t1",
        tabId: "t1",
        agentId: "kimi-code",
        generation: "g1",
        startedAt: 2,
      })).toBe(false);

      await useStore.getState().patchAgentTodoList(
        (items) => items.map((t) => ({ ...t, title: t.id === localId ? "越权本机" : "远端已归一化" })),
        undefined,
        "remote",
      );
      expect(useStore.getState().todoList.find((t) => t.id === localId)?.title).toBe("本机保留");
      expect(useStore.getState().todoList.find((t) => t.id === remoteExistingId)?.title).toBe("远端已归一化");

      await useStore.getState().removeAgentTodo(remoteNewId);
      expect(useStore.getState().todoList.some((t) => t.id === remoteNewId)).toBe(false);

      // migrating 与 freezeLegacySchedulingWriter 下远程写入同样 fail-closed
      invokeMock.mockImplementation(async (cmd) =>
        cmd === "coordination_scheduling_authority"
          ? { authority: "migrating", writer_epoch: 4, tombstone: true }
          : undefined,
      );
      await expect(requireRemoteTodoWriter()).rejects.toThrow(REMOTE_WRITE_DENIED);
      expect(await useStore.getState().addAgentTodo({
        title: "迁移中拒绝", brief: "b", target: { agentId: "kimi-code", deviceId: "dev-b" },
      })).toBeNull();
      expect(await useStore.getState().transitionAgentTodo(remoteExistingId, "failed", "x")).toBe(false);

      invokeMock.mockImplementation(async (cmd) =>
        cmd === "coordination_scheduling_authority"
          ? { authority: "coordination", writer_epoch: 5, tombstone: true }
          : undefined,
      );
      const release = freezeLegacySchedulingWriter();
      try {
        await expect(requireRemoteTodoWriter()).rejects.toThrow(REMOTE_WRITE_DENIED);
        expect(await useStore.getState().setAgentTodoRemoteAttempt(remoteExistingId, {
          status: "sending",
          deviceId: "dev-b",
          paneId: "remote:dev-b:t1",
          tabId: "t1",
          agentId: "kimi-code",
          generation: "g1",
          startedAt: 3,
        })).toBe(false);
      } finally {
        release();
      }
    } finally {
      warn.mockRestore();
    }
  });

  it("PR #223 Round-2 #5: coordination 权威下完成远程 Todo 触发 DONE_MAX_ITEMS FIFO 仅淘汰最旧远程 done，绝不误删本机 done", async () => {
    // 1. 在 legacy 下预置 50 条本机 done（最旧 completedAt=1..50）与 50 条远程 done（completedAt=100..149）及 1 条远程 running
    for (let i = 0; i < 50; i++) {
      const localId = (await useStore.getState().addAgentTodo({
        title: `local-${i}`, brief: "b", target: { agentId: "kimi-code" },
      }))!;
      await useStore.getState().completeAgentTodo(localId);
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) =>
          t.id === localId ? { ...t, completedAt: i + 1 } : t,
        ),
      }));
    }
    const remoteDoneIds: string[] = [];
    for (let i = 0; i < 50; i++) {
      const remoteId = (await useStore.getState().addAgentTodo({
        title: `remote-${i}`,
        brief: "b",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
      }))!;
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) =>
          t.id === remoteId ? { ...t, state: "done" as const, completedAt: 100 + i } : t,
        ),
      }));
      remoteDoneIds.push(remoteId);
    }
    const remoteTriggerId = (await useStore.getState().addAgentTodo({
      title: "remote-trigger",
      brief: "b",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
    }))!;
    await useStore.getState().markAgentTodoRunning(remoteTriggerId, "remote:dev-b:t1");

    // 2. 切到 coordination 权威并完成第 51 条远程 Todo
    invokeMock.mockImplementation(async (cmd) =>
      cmd === "coordination_scheduling_authority"
        ? { authority: "coordination", writer_epoch: 9, tombstone: true }
        : undefined,
    );
    expect(await useStore.getState().completeAgentTodo(remoteTriggerId, { verdictSummary: "ok" })).toBe(true);

    const list = useStore.getState().todoList;
    const localDone = list.filter((t) => t.state === "done" && !t.target.deviceId);
    const remoteDone = list.filter((t) => t.state === "done" && Boolean(t.target.deviceId));
    expect(localDone).toHaveLength(50);
    expect(remoteDone).toHaveLength(50);
    // 最旧远程 done（completedAt=100）被淘汰；最旧本机 done（completedAt=1..50）全部保留
    expect(list.some((t) => t.id === remoteDoneIds[0])).toBe(false);
    expect(list.some((t) => t.id === remoteDoneIds[1])).toBe(true);
    expect(list.some((t) => t.id === remoteTriggerId && t.state === "done")).toBe(true);
  });

  it("PR #223 Round-2 P2d: clearDoneAgentTodos 在 coordination 权威下仅清空远程 done 保留本机 done，migrating/冻结阻断，legacy 全清", async () => {
    const localDone = (await useStore.getState().addAgentTodo({
      title: "local-done", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    const localPending = (await useStore.getState().addAgentTodo({
      title: "local-pending", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    const remoteDone = (await useStore.getState().addAgentTodo({
      title: "remote-done", brief: "b", target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
    }))!;
    const remotePending = (await useStore.getState().addAgentTodo({
      title: "remote-pending", brief: "b", target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
    }))!;
    await useStore.getState().completeAgentTodo(localDone);
    await useStore.getState().completeAgentTodo(remoteDone);

    // 1. coordination 权威: 仅清除远程 done，保留本机 done 与双方 pending
    invokeMock.mockImplementation(async (cmd) =>
      cmd === "coordination_scheduling_authority"
        ? { authority: "coordination", writer_epoch: 10, tombstone: true }
        : undefined,
    );
    await useStore.getState().clearDoneAgentTodos();
    expect(useStore.getState().todoList.map((t) => t.id)).toEqual([
      localDone,
      localPending,
      remotePending,
    ]);

    // 再造一条远程 done 测 migrating / freeze 阻断
    const remoteDone2 = (await useStore.getState().addAgentTodo({
      title: "remote-done-2", brief: "b", target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
    }))!;
    await useStore.getState().completeAgentTodo(remoteDone2);

    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      invokeMock.mockImplementation(async (cmd) =>
        cmd === "coordination_scheduling_authority"
          ? { authority: "migrating", writer_epoch: 11, tombstone: true }
          : undefined,
      );
      await useStore.getState().clearDoneAgentTodos();
      expect(useStore.getState().todoList.some((t) => t.id === remoteDone2)).toBe(true);
      expect(useStore.getState().todoList.some((t) => t.id === localDone)).toBe(true);

      invokeMock.mockImplementation(async (cmd) =>
        cmd === "coordination_scheduling_authority"
          ? { authority: "coordination", writer_epoch: 12, tombstone: true }
          : undefined,
      );
      const release = freezeLegacySchedulingWriter();
      try {
        await useStore.getState().clearDoneAgentTodos();
        expect(useStore.getState().todoList.some((t) => t.id === remoteDone2)).toBe(true);
      } finally {
        release();
      }
    } finally {
      warn.mockRestore();
    }

    // 2. legacy 权威: 同时清空本机与远程 done，保留 pending
    invokeMock.mockImplementation(async (cmd) =>
      cmd === "coordination_scheduling_authority"
        ? { authority: "legacy", writer_epoch: 13, tombstone: false }
        : undefined,
    );
    await useStore.getState().clearDoneAgentTodos();
    expect(useStore.getState().todoList.map((t) => t.id)).toEqual([
      localPending,
      remotePending,
    ]);
  });
});

// ---- persist v50 迁移(2026-09-21 重设计,spec §4)----
// 三源:v48(tasks/taskFolders 原样 + taskQueue → todoList)、
// v49(todos 按 target 有无拆分)、v50+(passthrough)。
describe("persist v50 迁移(tasks/taskFolders 还原 + todoList 三源)", () => {
  // 直接驱动 migrate 函数(同 store.test.ts 各 persist 段的做法)。
  const migrate = useStore.persist.getOptions().migrate!;
  const baseState = {
    llm: {
      provider: "yunhou",
      baseUrl: "",
      apiKey: "",
      model: "",
      reasoningModel: "",
      thinking: false,
      maxContextMessages: 50,
    },
    shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
    scrubLevel: "aggressive",
    messages: [],
  } as Record<string, unknown>;
  type Migrated = {
    tasks: Array<Record<string, unknown>>;
    taskFolders: Array<Record<string, unknown>>;
    todoList: Array<Record<string, unknown>>;
  } & Record<string, unknown>;
  const migrateFrom = (payload: Record<string, unknown>, version: number) =>
    migrate(payload as never, version) as unknown as Migrated;

  it("v48 payload:tasks/taskFolders 原样带回;taskQueue → todoList(queued→pending、dispatching/verifying→running、failed→failed+failReason、done 丢弃);旧 key 不落回", () => {
    const tasks = [
      { id: "t1", title: "买牛奶", completed: false, inProgress: true, createdAt: 1, updatedAt: 2, folderId: "f1" },
      { id: "t2", title: "写报告", completed: true, createdAt: 3, updatedAt: 4, archived: true },
    ];
    const taskFolders = [{ id: "f1", name: "工作", createdAt: 1, collapsed: true }];
    const taskQueue = [
      { id: "q1", title: "排队", brief: "b", target: { agentId: "kimi-code", paneId: "p1" }, sourcePaneId: "p0", state: "queued", createdAt: 1, attempts: 1, verifyAttempts: 2 },
      { id: "q2", title: "派发中", brief: "b", target: { agentId: "kimi-code" }, state: "dispatching", createdAt: 1, attempts: 0, verifyAttempts: 0 },
      { id: "q3", title: "已派发", brief: "b", target: { agentId: "codex" }, state: "dispatched", createdAt: 1, attempts: 0, verifyAttempts: 0 },
      { id: "q4", title: "验收中", brief: "b", target: { agentId: "codex" }, state: "verifying", createdAt: 1, attempts: 0, verifyAttempts: 1 },
      { id: "q5", title: "已完成", brief: "b", target: { agentId: "codex" }, state: "done", createdAt: 1, completedAt: 2, attempts: 0, verifyAttempts: 1, verdict: "pass" },
      { id: "q6", title: "失败", brief: "b", target: { agentId: "codex" }, state: "failed", createdAt: 1, attempts: 3, verifyAttempts: 3, verdict: "fail", verdictSummary: "测试没全过" },
    ];
    const out = migrateFrom({ ...baseState, tasks, taskFolders, taskQueue }, 48);
    // tasks / taskFolders 原样带回(字段逐字相等)。
    expect(out.tasks).toEqual(tasks);
    expect(out.taskFolders).toEqual(taskFolders);
    // taskQueue → todoList:done 丢弃,顺序保留。
    expect(out.todoList.map((t) => [t.id, t.state])).toEqual([
      ["q1", "pending"],
      ["q2", "running"],
      ["q3", "running"],
      ["q4", "running"],
      ["q6", "failed"],
    ]);
    const [m1, , , , m6] = out.todoList;
    expect(m1).toMatchObject({
      title: "排队", brief: "b",
      target: { agentId: "kimi-code", paneId: "p1" },
      sourcePaneId: "p0", attempts: 1, createdAt: 1,
    });
    expect(m6).toMatchObject({ attempts: 3, failReason: "测试没全过" });
    // 旧字段不带入新实体(verdict/verifyAttempts/completedAt 丢弃)。
    expect("verifyAttempts" in m1!).toBe(false);
    expect("verdict" in m6!).toBe(false);
    // 旧 key 不落回新 payload。
    expect("taskQueue" in out).toBe(false);
    expect("todos" in out).toBe(false);
  });

  it("v48 空 payload → 三 key 均空数组", () => {
    const out = migrateFrom(baseState, 48);
    expect(out.tasks).toEqual([]);
    expect(out.taskFolders).toEqual([]);
    expect(out.todoList).toEqual([]);
  });

  it("v49 payload:todos 按 target 有无拆分 —— 无 target → tasks(done→completed,inProgress/archived 带回,updatedAt = completedAt ?? createdAt);有 target → todoList(九态映射,precondition/watchPaneId/context/attempts 带回,dispatchMode/preconditionState 丢弃)", () => {
    const todos = [
      // 记录条目(无 target)
      { id: "r1", title: "记录", state: "open", dispatchMode: "manual", createdAt: 10 },
      { id: "r2", title: "已完成记录", state: "done", dispatchMode: "manual", createdAt: 10, completedAt: 20, archived: true },
      { id: "r3", title: "进行中记录", state: "open", dispatchMode: "manual", createdAt: 5, inProgress: true },
      // 可执行条目(有 target):open/waiting_precondition/ready/queued → pending
      { id: "e1", title: "等前置", brief: "b", target: { agentId: "kimi-code" }, state: "waiting_precondition", dispatchMode: "auto", createdAt: 1, precondition: "构建绿", preconditionState: "pending", watchPaneId: "pane_1", context: "ctx", attempts: 2 },
      { id: "e2", title: "就绪", brief: "b", target: { agentId: "kimi-code", paneId: "p" }, state: "ready", dispatchMode: "manual", createdAt: 1 },
      { id: "e3", title: "排队", brief: "b", target: { agentId: "kimi-code" }, state: "queued", dispatchMode: "auto", createdAt: 1 },
      { id: "e4", title: "开记录", brief: "b", target: { agentId: "kimi-code" }, state: "open", dispatchMode: "manual", createdAt: 1 },
      // dispatching/dispatched/verifying → running
      { id: "e5", title: "派发中", brief: "b", target: { agentId: "kimi-code" }, state: "dispatching", dispatchMode: "auto", createdAt: 1, dispatchedAt: 2 },
      { id: "e6", title: "已派发", brief: "b", target: { agentId: "kimi-code" }, state: "dispatched", dispatchMode: "auto", createdAt: 1 },
      { id: "e7", title: "验收中", brief: "b", target: { agentId: "kimi-code" }, state: "verifying", dispatchMode: "auto", createdAt: 1 },
      // failed → failed(verdictSummary → failReason);done → 丢弃
      { id: "e8", title: "失败", brief: "b", target: { agentId: "kimi-code" }, state: "failed", dispatchMode: "auto", createdAt: 1, verdict: "fail", verdictSummary: "验收未过" },
      { id: "e9", title: "完成", brief: "b", target: { agentId: "kimi-code" }, state: "done", dispatchMode: "auto", createdAt: 1 },
    ];
    const out = migrateFrom({ ...baseState, todos }, 49);
    // 无 target → tasks(顺序保留)。
    expect(out.tasks.map((t) => t.id)).toEqual(["r1", "r2", "r3"]);
    expect(out.tasks[0]).toMatchObject({ completed: false, updatedAt: 10 });
    expect(out.tasks[1]).toMatchObject({ completed: true, archived: true, updatedAt: 20 });
    expect(out.tasks[2]).toMatchObject({ completed: false, inProgress: true, updatedAt: 5 });
    // v49 已丢 folderId/folders,不可恢复 → 空数组,不报错。
    expect(out.taskFolders).toEqual([]);
    // 有 target → todoList(done 丢弃,顺序保留)。
    expect(out.todoList.map((t) => [t.id, t.state])).toEqual([
      ["e1", "pending"],
      ["e2", "pending"],
      ["e3", "pending"],
      ["e4", "pending"],
      ["e5", "running"],
      ["e6", "running"],
      ["e7", "running"],
      ["e8", "failed"],
    ]);
    // precondition/watchPaneId/context/attempts/dispatchedAt 带回。
    expect(out.todoList[0]).toMatchObject({
      precondition: "构建绿", watchPaneId: "pane_1", context: "ctx", attempts: 2,
    });
    expect(out.todoList[4]).toMatchObject({ dispatchedAt: 2 });
    expect(out.todoList[7]).toMatchObject({ failReason: "验收未过" });
    // dispatchMode/preconditionState/archived/inProgress/verdict 丢弃。
    expect("dispatchMode" in out.todoList[0]!).toBe(false);
    expect("preconditionState" in out.todoList[0]!).toBe(false);
    expect("archived" in out.todoList[0]!).toBe(false);
    expect("verdict" in out.todoList[7]!).toBe(false);
    // 缺 attempts 的可执行条目兜底 0。
    expect(out.todoList[1]!.attempts).toBe(0);
    // 旧 key 不落回新 payload。
    expect("todos" in out).toBe(false);
    expect("taskQueue" in out).toBe(false);
  });

  it("v50 payload passthrough:tasks/taskFolders/todoList 原样;缺字段 ?? [] 兜底", () => {
    const tasks = [{ id: "t1", title: "x", completed: false, createdAt: 1, updatedAt: 1 }];
    const taskFolders = [{ id: "f1", name: "工作", createdAt: 1, collapsed: false }];
    const todoList = [
      { id: "a1", title: "t", brief: "b", target: { agentId: "kimi-code" }, state: "running", attempts: 1, createdAt: 1, dispatchedAt: 2 },
    ];
    const out = migrateFrom({ ...baseState, tasks, taskFolders, todoList }, 50);
    expect(out.tasks).toEqual(tasks);
    expect(out.taskFolders).toEqual(taskFolders);
    expect(out.todoList).toEqual(todoList);
    // 降版再升版残留:v50 payload 里不应出现旧 key,出现也不落回。
    expect("todos" in out).toBe(false);
    expect("taskQueue" in out).toBe(false);
    // 缺字段兜底(脏 payload / 手工清除)。
    const empty = migrateFrom(baseState, 50);
    expect(empty.tasks).toEqual([]);
    expect(empty.taskFolders).toEqual([]);
    expect(empty.todoList).toEqual([]);
  });
});

// ---- persist v53(2026-09-25 总指挥角色,spec §4/§6.3)----
// commanderConfirmMode 顶层新字段(指令确认模式开关)+ AgentTodo 反思字段
// (reflection / autoRetriedAfterReflect)的清理口径。
describe("persist v53(commanderConfirmMode + AgentTodo 反思字段)", () => {
  beforeEach(() => {
    useStore.setState({ todoList: [], todoDockOpen: false });
  });

  // 辅助:造一条 failed 条目并写入 reflection。
  const seedFailedItemWithReflection = async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "t", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    await useStore.getState().transitionAgentTodo(id, "failed", "验收未过");
    await useStore.getState().setAgentTodoReflection(id, {
      cause: "env_issue", suggestion: "先装依赖再跑", ts: 1,
    });
    return id;
  };

  it("v53:commanderConfirmMode 旧 payload 缺省迁移为 ask(已存 auto 保留)", () => {
    const migrate = useStore.persist.getOptions().migrate!;
    const baseState = {
      llm: {
        provider: "yunhou", baseUrl: "", apiKey: "", model: "",
        reasoningModel: "", thinking: false, maxContextMessages: 50,
      },
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      scrubLevel: "aggressive",
      messages: [],
    } as Record<string, unknown>;
    // v52 payload 无该字段 → 补默认 "ask"(默认询问)。
    const out = migrate(baseState as never, 52) as unknown as Record<string, unknown>;
    expect(out.commanderConfirmMode).toBe("ask");
    // 已存 "auto"(用户显式选过自动)→ 保留,不被升级冲掉。
    const kept = migrate({ ...baseState, commanderConfirmMode: "auto" } as never, 52) as unknown as Record<string, unknown>;
    expect(kept.commanderConfirmMode).toBe("auto");
  });

  it("transitionAgentTodo:→failed 清旧 reflection(等新 reflect 覆写);翻离 failed 也清", async () => {
    const id = await seedFailedItemWithReflection();
    expect(useStore.getState().todoList[0]!.reflection).toEqual({
      cause: "env_issue", suggestion: "先装依赖再跑", ts: 1,
    });
    // failed → pending(通用原语路径)清 reflection。
    expect(await useStore.getState().transitionAgentTodo(id, "pending")).toBe(true);
    expect(useStore.getState().todoList[0]!.reflection).toBeUndefined();
    // →failed 同样清掉上一轮旧归因(注入脏 reflection 验证)。
    useStore.setState((s) => ({
      todoList: s.todoList.map((t) =>
        t.id === id ? { ...t, reflection: { cause: "stale", suggestion: "x", ts: 0 } } : t,
      ),
    }));
    expect(await useStore.getState().transitionAgentTodo(id, "failed", "再次失败")).toBe(true);
    expect(useStore.getState().todoList[0]!.reflection).toBeUndefined();
  });

  it("retryAgentTodo:保留 reflection(重派 prompt 携带),清 autoRetriedAfterReflect", async () => {
    const id = await seedFailedItemWithReflection();
    // 模拟 auto 模式反思后已自动重试过一次。
    useStore.setState((s) => ({
      todoList: s.todoList.map((t) =>
        t.id === id ? { ...t, autoRetriedAfterReflect: true } : t,
      ),
    }));
    await useStore.getState().retryAgentTodo(id);
    const item = useStore.getState().todoList[0]!;
    expect(item.state).toBe("pending");
    // reflection 原样保留 —— 重派 prompt 要携带归因。
    expect(item.reflection).toEqual({
      cause: "env_issue", suggestion: "先装依赖再跑", ts: 1,
    });
    // 单发上限重置(允许再次自动重试)。
    expect(item.autoRetriedAfterReflect).toBeUndefined();
  });

  it("setAgentTodoReflection:仅 failed 条目可写(pending/running 没有可归因的失败)", async () => {
    const pendingId = (await useStore.getState().addAgentTodo({
      title: "p", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    // pending 条目写入被拒(不变更)。
    await useStore.getState().setAgentTodoReflection(pendingId, {
      cause: "env_issue", suggestion: "s", ts: 1,
    });
    expect(useStore.getState().todoList[0]!.reflection).toBeUndefined();
    // running 同样拒写。
    expect(await useStore.getState().transitionAgentTodo(pendingId, "running")).toBe(true);
    await useStore.getState().setAgentTodoReflection(pendingId, {
      cause: "env_issue", suggestion: "s", ts: 1,
    });
    expect(useStore.getState().todoList[0]!.reflection).toBeUndefined();
    // failed 条目写入成功,落库。
    const failedId = await seedFailedItemWithReflection();
    await useStore.getState().setAgentTodoReflection(failedId, {
      cause: "task_unclear", suggestion: "补充验收标准", ts: 2,
    });
    expect(useStore.getState().todoList.find((t) => t.id === failedId)!.reflection).toEqual({
      cause: "task_unclear", suggestion: "补充验收标准", ts: 2,
    });
  });

  it("PR #223 Round-3 #12: adoptAgentTodo 在 coordination 权威下仅允许远程 Todo 且校验本地/远端归属与 await 窗口目标一致", async () => {
    const localId = (await useStore.getState().addAgentTodo({
      title: "本机接管", brief: "b", target: { agentId: "kimi-code", paneId: "p-local" },
    }))!;
    const remoteId = (await useStore.getState().addAgentTodo({
      title: "远程接管", brief: "b", target: { agentId: "kimi-code", deviceId: "dev-b" },
    }))!;
    const remotePinnedId = (await useStore.getState().addAgentTodo({
      title: "远程竞态", brief: "b", target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
    }))!;

    invokeMock.mockImplementation(async (cmd) =>
      cmd === "coordination_scheduling_authority"
        ? { authority: "coordination", writer_epoch: 7, tombstone: true }
        : undefined,
    );
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      // 1. coordination 下本机 Todo 仍被拒绝
      expect(await useStore.getState().adoptAgentTodo(localId, "p-local", "pane")).toBe(false);
      expect(useStore.getState().todoList.find((t) => t.id === localId)?.state).toBe("pending");

      // 2. paneId 与 Todo 归属地不匹配时 fail-closed 拒绝
      expect(await useStore.getState().adoptAgentTodo(remoteId, "p-local", "pane")).toBe(false);
      expect(await useStore.getState().adoptAgentTodo(remoteId, "remote:dev-other:t1", "pane")).toBe(false);
      expect(await useStore.getState().adoptAgentTodo(localId, "remote:dev-b:t1", "pane")).toBe(false);

      // 3. coordination 下远程 Todo adoptAgentTodo 成功并保留 deviceId
      expect(await useStore.getState().adoptAgentTodo(remoteId, "remote:dev-b:t1", "pane")).toBe(true);
      const adoptedRemote = useStore.getState().todoList.find((t) => t.id === remoteId)!;
      expect(adoptedRemote.state).toBe("running");
      expect(adoptedRemote.adopted).toBe(true);
      expect(adoptedRemote.attempts).toBe(0);
      expect(adoptedRemote.target).toEqual({
        agentId: "kimi-code",
        deviceId: "dev-b",
        paneId: "remote:dev-b:t1",
      });

      // 4. authority await 期间目标被篡改时拒绝 adopt
      let resolveAuth!: (v: unknown) => void;
      invokeMock.mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveAuth = resolve;
          }),
      );
      const pendingAdopt = useStore.getState().adoptAgentTodo(remotePinnedId, "remote:dev-b:t1", "pane");
      await vi.waitFor(() => expect(resolveAuth).toBeTypeOf("function"));
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) =>
          t.id === remotePinnedId
            ? { ...t, target: { agentId: "codex", deviceId: "dev-b", paneId: "remote:dev-b:t1" } }
            : t,
        ),
      }));
      resolveAuth({ authority: "coordination", writer_epoch: 7, tombstone: true });
      expect(await pendingAdopt).toBe(false);
      expect(useStore.getState().todoList.find((t) => t.id === remotePinnedId)?.state).toBe("pending");

      // 5. 已有 active remoteAttempt 时拒绝 adopt（不破坏单飞锁且不把 remoteAttempt 遗留在 running 上）
      invokeMock.mockImplementation(async (cmd) =>
        cmd === "coordination_scheduling_authority"
          ? { authority: "coordination", writer_epoch: 7, tombstone: true }
          : undefined,
      );
      const remoteWithAttemptId = (await useStore.getState().addAgentTodo({
        title: "远程在途拒绝接管",
        brief: "b",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
      }))!;
      const activeAttempt = {
        attemptId: "att-active-1",
        status: "sending" as const,
        deviceId: "dev-b",
        paneId: "remote:dev-b:t1",
        tabId: "t1",
        agentId: "kimi-code",
        generation: "gen-1",
        startedAt: 100,
      };
      expect(
        await useStore.getState().setAgentTodoRemoteAttempt(remoteWithAttemptId, activeAttempt),
      ).toBe(true);
      expect(
        await useStore.getState().adoptAgentTodo(remoteWithAttemptId, "remote:dev-b:t1", "pane"),
      ).toBe(false);
      expect(useStore.getState().todoList.find((t) => t.id === remoteWithAttemptId)).toMatchObject({
        state: "pending",
        remoteAttempt: activeAttempt,
      });

      // 6. authority await 期间并发写入 remoteAttempt 时同样原子拒绝 adopt
      const remoteConcurrentAttemptId = (await useStore.getState().addAgentTodo({
        title: "远程并发在途拒绝接管",
        brief: "b",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
      }))!;
      let resolveConcurrentAuth!: (v: unknown) => void;
      invokeMock.mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveConcurrentAuth = resolve;
          }),
      );
      const pendingConcurrentAdopt = useStore
        .getState()
        .adoptAgentTodo(remoteConcurrentAttemptId, "remote:dev-b:t1", "pane");
      await vi.waitFor(() => expect(resolveConcurrentAuth).toBeTypeOf("function"));
      const concurrentAttempt = { ...activeAttempt, attemptId: "att-concurrent-2" };
      useStore.setState((s) => ({
        todoList: s.todoList.map((t) =>
          t.id === remoteConcurrentAttemptId ? { ...t, remoteAttempt: concurrentAttempt } : t,
        ),
      }));
      resolveConcurrentAuth({ authority: "coordination", writer_epoch: 7, tombstone: true });
      expect(await pendingConcurrentAdopt).toBe(false);
      expect(
        useStore.getState().todoList.find((t) => t.id === remoteConcurrentAttemptId),
      ).toMatchObject({
        state: "pending",
        remoteAttempt: concurrentAttempt,
      });
    } finally {
      warn.mockRestore();
    }
  });

  it("PR #223 Round-3 #3: remoteAttemptsEqual 与 setAgentTodoRemoteAttempt/markAgentTodoRunning/failAgentTodoRemoteAttempt CAS 守卫", async () => {
    const attempt1 = {
      attemptId: "att-1",
      status: "sending" as const,
      deviceId: "dev-b",
      paneId: "remote:dev-b:t1",
      tabId: "t1",
      agentId: "kimi-code",
      generation: "gen-1",
      startedAt: 100,
    };
    const attempt2 = { ...attempt1, attemptId: "att-2", startedAt: 200 };
    expect(remoteAttemptsEqual(attempt1, { ...attempt1 })).toBe(true);
    expect(remoteAttemptsEqual(attempt1, attempt2)).toBe(false);
    expect(remoteAttemptsEqual(undefined, null)).toBe(true);
    expect(remoteAttemptsEqual(attempt1, null)).toBe(false);

    const id = (await useStore.getState().addAgentTodo({
      title: "初始标题",
      brief: "初始内容",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
    }))!;
    const snapshot = {
      title: "初始标题",
      brief: "初始内容",
      context: undefined,
      precondition: undefined,
      reflection: undefined,
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
    };

    expect(
      await useStore.getState().setAgentTodoRemoteAttempt(id, attempt1, {
        expectedAttempt: null,
        expectedTodo: snapshot,
      }),
    ).toBe(true);
    // expectedAttempt: null 拒绝覆写已有 attempt
    expect(
      await useStore.getState().setAgentTodoRemoteAttempt(id, attempt2, {
        expectedAttempt: null,
      }),
    ).toBe(false);
    // 旧 attempt CAS 无法清理或替换新 attempt
    expect(
      await useStore.getState().setAgentTodoRemoteAttempt(id, undefined, {
        expectedAttempt: attempt2,
      }),
    ).toBe(false);
    expect(
      await useStore.getState().markAgentTodoRunning(id, "remote:dev-b:t1", undefined, attempt2),
    ).toBe(false);
    expect(
      await useStore.getState().failAgentTodoRemoteAttempt(id, attempt2, "remote:dev-b:t1", "late"),
    ).toBe(false);
    expect(useStore.getState().todoList[0]?.remoteAttempt).toEqual(attempt1);

    // 匹配 attempt1 时原子失败生效
    expect(
      await useStore.getState().failAgentTodoRemoteAttempt(id, attempt1, "remote:dev-b:t1", "ambiguous"),
    ).toBe(true);
    expect(useStore.getState().todoList[0]).toMatchObject({
      state: "failed",
      failCause: "sensing_failed",
      failReason: "ambiguous",
      remoteAttempt: undefined,
    });
  });
});

// ---- persist v58→v59 与 v59→v60 历史迁移回归 (#26)----
describe("persist v58→v59 / v59→v60 跨机 Todo 迁移回归 (#26)", () => {
  const migrate = useStore.persist.getOptions().migrate!;
  const baseState = {
    llm: {
      provider: "yunhou",
      baseUrl: "",
      apiKey: "",
      model: "",
      reasoningModel: "",
      thinking: false,
      maxContextMessages: 50,
    },
    shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
    scrubLevel: "aggressive",
    messages: [],
  } as Record<string, unknown>;
  type MigratedTodo = Record<string, unknown>;
  const migrateFrom = (payload: Record<string, unknown>, version: number) =>
    migrate(payload as never, version) as unknown as { todoList: MigratedTodo[] };

  it("v58→当前版本:保留跨机 target 与五类状态字段(pending/running/failed/done/local)，不伪造 remoteLink 或 remoteTaskId", () => {
    const todoList = [
      {
        id: "r-pending",
        title: "远端待派",
        brief: "b1",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
        state: "pending",
        attempts: 0,
        createdAt: 10,
      },
      {
        id: "r-running",
        title: "远端运行中",
        brief: "b2",
        target: { agentId: "codex", deviceId: "dev-b", paneId: "remote:dev-b:t2" },
        state: "running",
        attempts: 1,
        everDispatched: true,
        dispatchedAt: 20,
        createdAt: 11,
      },
      {
        id: "r-failed",
        title: "远端失败",
        brief: "b3",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t3" },
        state: "failed",
        attempts: 2,
        failReason: "感知失败",
        failCause: "sensing_failed",
        createdAt: 12,
      },
      {
        id: "r-done",
        title: "远端完成",
        brief: "b4",
        target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t4" },
        state: "done",
        attempts: 1,
        completedAt: 30,
        verdictSummary: "测试全绿",
        createdAt: 13,
      },
      {
        id: "l-pending",
        title: "本机任务",
        brief: "b5",
        target: { agentId: "claude-code", paneId: "tab_1" },
        state: "pending",
        attempts: 0,
        createdAt: 14,
      },
    ];

    const out = migrateFrom({ ...baseState, todoList }, 58);
    expect(out.todoList).toHaveLength(5);

    const byId = new Map(out.todoList.map((t) => [t.id as string, t]));
    expect(byId.get("r-pending")).toMatchObject({
      state: "pending",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
      attempts: 0,
    });
    expect(byId.get("r-running")).toMatchObject({
      state: "running",
      target: { agentId: "codex", deviceId: "dev-b", paneId: "remote:dev-b:t2" },
      attempts: 1,
      everDispatched: true,
      dispatchedAt: 20,
    });
    expect(byId.get("r-failed")).toMatchObject({
      state: "failed",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t3" },
      failReason: "感知失败",
      failCause: "sensing_failed",
    });
    expect(byId.get("r-done")).toMatchObject({
      state: "done",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t4" },
      completedAt: 30,
      verdictSummary: "测试全绿",
    });
    expect(byId.get("l-pending")).toMatchObject({
      state: "pending",
      target: { agentId: "claude-code", paneId: "tab_1" },
    });

    for (const item of out.todoList) {
      expect(item.remoteLink).toBeUndefined();
      expect(item.remoteTaskId).toBeUndefined();
    }
  });

  it("v59→当前版本:保留 pending/running 的 remoteLink/remoteTaskId/remoteAttempt；清掉 failed(down/up) 与 done 的 remoteLink 且不原地修改输入，并兼容缺失或非数组 todoList", () => {
    const attemptPending = {
      attemptId: "att-v59-p",
      status: "pending_grant",
      deviceId: "dev-b",
      paneId: "remote:dev-b:t1",
      tabId: "t1",
      agentId: "kimi-code",
      generation: "gen-1",
      grantId: "g-v59",
      startedAt: 100,
    };
    const attemptRunning = {
      attemptId: "att-v59-r",
      status: "sending",
      deviceId: "dev-b",
      paneId: "remote:dev-b:t2",
      tabId: "t2",
      agentId: "codex",
      generation: "gen-2",
      startedAt: 101,
    };
    const linkDown = { deviceId: "dev-b", linkState: "down", downSince: 500 };
    const linkUp = { deviceId: "dev-b", linkState: "up" };

    const inputPending = {
      id: "v59-pending",
      title: "待派",
      brief: "b",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
      state: "pending",
      attempts: 0,
      createdAt: 1,
      remoteLink: { ...linkDown },
      remoteTaskId: "wire-p",
      remoteAttempt: { ...attemptPending },
    };
    const inputRunning = {
      id: "v59-running",
      title: "运行",
      brief: "b",
      target: { agentId: "codex", deviceId: "dev-b", paneId: "remote:dev-b:t2" },
      state: "running",
      attempts: 1,
      createdAt: 2,
      remoteLink: { ...linkUp },
      remoteTaskId: "wire-r",
      remoteAttempt: { ...attemptRunning },
    };
    const inputFailedDown = {
      id: "v59-failed-down",
      title: "失败断链",
      brief: "b",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t3" },
      state: "failed",
      attempts: 2,
      createdAt: 3,
      failReason: "对端失联",
      failCause: "sensing_failed",
      remoteLink: { ...linkDown },
      remoteTaskId: "wire-fd",
    };
    const inputFailedUp = {
      id: "v59-failed-up",
      title: "失败在线",
      brief: "b",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t4" },
      state: "failed",
      attempts: 3,
      createdAt: 4,
      failReason: "测试未通过",
      failCause: "agent_failed",
      remoteLink: { ...linkUp },
      remoteTaskId: "wire-fu",
    };
    const inputDone = {
      id: "v59-done",
      title: "完成残留链",
      brief: "b",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t5" },
      state: "done",
      attempts: 1,
      createdAt: 5,
      completedAt: 999,
      verdictSummary: "验收通过",
      remoteLink: { ...linkDown },
      remoteTaskId: "wire-d",
    };

    const todoList = [
      inputPending,
      inputRunning,
      inputFailedDown,
      inputFailedUp,
      inputDone,
    ];
    const out = migrateFrom({ ...baseState, todoList }, 59);
    const byId = new Map(out.todoList.map((t) => [t.id as string, t]));

    // pending / running 原样保留 remoteLink / remoteTaskId / remoteAttempt
    expect(byId.get("v59-pending")).toMatchObject({
      state: "pending",
      remoteLink: linkDown,
      remoteTaskId: "wire-p",
      remoteAttempt: attemptPending,
    });
    expect(byId.get("v59-running")).toMatchObject({
      state: "running",
      remoteLink: linkUp,
      remoteTaskId: "wire-r",
      remoteAttempt: attemptRunning,
    });

    // failed(down / up) 与 done 清掉 remoteLink，同时保留终态元信息与 target
    expect(byId.get("v59-failed-down")).toMatchObject({
      state: "failed",
      failReason: "对端失联",
      failCause: "sensing_failed",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t3" },
    });
    expect(byId.get("v59-failed-down")?.remoteLink).toBeUndefined();

    expect(byId.get("v59-failed-up")).toMatchObject({
      state: "failed",
      failReason: "测试未通过",
      failCause: "agent_failed",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t4" },
    });
    expect(byId.get("v59-failed-up")?.remoteLink).toBeUndefined();

    expect(byId.get("v59-done")).toMatchObject({
      state: "done",
      completedAt: 999,
      verdictSummary: "验收通过",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t5" },
    });
    expect(byId.get("v59-done")?.remoteLink).toBeUndefined();

    // 不得原地修改输入对象
    expect(inputFailedDown.remoteLink).toEqual(linkDown);
    expect(inputFailedUp.remoteLink).toEqual(linkUp);
    expect(inputDone.remoteLink).toEqual(linkDown);

    // 缺失或非数组 todoList 兜底为空数组
    expect(migrateFrom({ ...baseState }, 59).todoList).toEqual([]);
    expect(migrateFrom({ ...baseState, todoList: "corrupt" }, 59).todoList).toEqual([]);
    expect(migrateFrom({ ...baseState, todoList: null }, 59).todoList).toEqual([]);
  });
});
