import { describe, it, expect, beforeEach, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import { useStore } from "../store";
import {
  applyAgentStatusSnapshot,
  applyAgyStatus,
  applyInteractionEvent,
  beginAgentStatusSnapshot,
  getRunningAgent,
  listRunningAgents,
  refreshRunningAgentStatuses,
  removeRunningAgent,
  runningAgentsSummary,
  scheduleRunningAgentStatusRefresh,
  subscribeRunningAgents,
  __resetRunningAgentsForTests,
} from "../runningAgents";

const entry = (pane: string, agent = "kimi-code", state: "waiting" | "idle" | "running" = "running") => ({
  tab_id: pane, agent_id: agent, display_name: agent === "kimi-code" ? "Kimi Code" : agent,
  state, excerpt: "", options: [],
});

/** 复审 round-2 N1:upsertPresence 带 pane 存在性守卫(迟到事件不复活
 *  已关闭 pane),测试须先把 pane 种进 store。 */
const seedPanes = (...ids: string[]) =>
  useStore.getState().setTerminalTabs(
    ids.map((id) => ({
      id: `tab_${id}`,
      layout: { kind: "leaf" as const, paneId: id },
      panes: {
        [id]: { id, sessionId: "", title: id, cwd: "~", hasForeground: false, status: "alive" as const, createdAt: 1 },
      },
      activePaneId: id,
      createdAt: 1,
    })),
  );

beforeEach(() => {
  __resetRunningAgentsForTests();
  seedPanes("p1", "p2", "p3");
});

describe("runningAgents", () => {
  it("迟到的 AGY 退出仅刷新权威快照，不能擦掉同 pane 的新实例状态", async () => {
    const agy = entry("p1", "antigravity-cli");
    useStore.getState().setPaneSessionId("p1", "current");
    const current = { session_id: "current", generation: "new", revision: "3", state: "waiting" as const };
    applyAgentStatusSnapshot([{ ...agy, agy_status: current }]);
    invokeMock.mockResolvedValue([{ ...agy, agy_status: current }]);
    applyInteractionEvent({ kind: "agent_exited", tab_id: "p1", agent_id: agy.agent_id, excerpt: "", options: [] });
    expect(getRunningAgent("p1")?.agyState).toBe("waiting");
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledWith("agent_status_snapshot", undefined));
    expect(getRunningAgent("p1")?.agyState).toBe("waiting");
    invokeMock.mockResolvedValue([]);
    applyInteractionEvent({ kind: "agent_appeared", tab_id: "p1", agent_id: agy.agent_id, excerpt: "", options: [] });
    await vi.waitFor(() => expect(getRunningAgent("p1")).toBeUndefined());
  });

  it("AGY 退出后先收到清空状态，空快照仍移除卡片", async () => {
    useStore.getState().setPaneSessionId("p1", "session-a");
    const pane = entry("p1", "antigravity-cli");
    const status = { session_id: "session-a", generation: "42:1", revision: "1", state: "working" as const };
    applyAgentStatusSnapshot([{ ...pane, agy_status: status }]);
    invokeMock.mockResolvedValueOnce([]);

    applyInteractionEvent({ kind: "agent_exited", tab_id: pane.tab_id, agent_id: pane.agent_id, excerpt: "", options: [] });
    applyAgyStatus({ tab_id: pane.tab_id, session_id: status.session_id, generation: null, revision: "2", state: null });
    expect(getRunningAgent(pane.tab_id)?.agyState).toBeUndefined();
    await vi.waitFor(() => expect(getRunningAgent(pane.tab_id)).toBeUndefined());
  });

  it("折叠工作台提示 AGY 等待并将卡片靠前，协作状态仍为 running", () => {
    useStore.getState().setPaneSessionId("p2", "session-b");
    applyAgentStatusSnapshot([entry("p1"), entry("p2", "antigravity-cli")]);
    applyAgyStatus({ tab_id: "p2", session_id: "session-b", generation: "agy-b", revision: "1", state: "waiting" });
    expect(runningAgentsSummary()).toEqual({ count: 2, anyWaiting: true });
    expect(listRunningAgents().map((a) => a.paneId)).toEqual(["p2", "p1"]);
    expect(getRunningAgent("p2")?.state).toBe("running");
    useStore.getState().setPaneSessionId("p2", "replacement");
    expect(runningAgentsSummary().anyWaiting).toBe(false);
  });

  it("AGY 快照即使携带旧 waiting/idle 顶层 state 也归一化为 running，避免转入 idle/working 后残留等待警示", () => {
    useStore.getState().setPaneSessionId("p1", "session-a");
    applyAgentStatusSnapshot([
      {
        ...entry("p1", "antigravity-cli", "waiting"),
        agy_status: { session_id: "session-a", generation: "g-1", revision: "1", state: "waiting" },
      },
    ]);
    expect(getRunningAgent("p1")).toMatchObject({ state: "running", agyState: "waiting" });
    expect(runningAgentsSummary()).toEqual({ count: 1, anyWaiting: true });

    applyAgyStatus({ tab_id: "p1", session_id: "session-a", generation: "g-1", revision: "2", state: "idle" });
    expect(getRunningAgent("p1")).toMatchObject({ state: "running", agyState: "idle" });
    expect(runningAgentsSummary()).toEqual({ count: 1, anyWaiting: false });
  });

  it("scheduleRunningAgentStatusRefresh 在同微任务内合并多次调用，且 reset 会取消未触发的排队请求", async () => {
    useStore.getState().setPaneSessionId("p1", "hosted-gui-1");
    let resolveSnapshot!: (rows: unknown[]) => void;
    invokeMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveSnapshot = resolve;
        }),
    );

    // 同一同步批次内多分屏热接回连续调度 3 次，阻塞门释放前只应发出 1 次快照请求。
    scheduleRunningAgentStatusRefresh();
    scheduleRunningAgentStatusRefresh();
    scheduleRunningAgentStatusRefresh();
    await Promise.resolve();
    expect(
      invokeMock.mock.calls.filter((c) => c[0] === "agent_status_snapshot"),
    ).toHaveLength(1);

    resolveSnapshot([
      {
        ...entry("p1", "antigravity-cli"),
        agy_status: {
          session_id: "hosted-gui-1",
          generation: "88:1",
          revision: "1",
          state: "waiting",
        },
      },
    ]);
    await vi.waitFor(() => expect(getRunningAgent("p1")?.agyState).toBe("waiting"));

    // reset 之后未触发的微任务不会泄漏额外 IPC。
    invokeMock.mockClear();
    scheduleRunningAgentStatusRefresh();
    __resetRunningAgentsForTests();
    await Promise.resolve();
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("AGY 原生状态按 PTY 及修订归属，迟到帧和快照不能覆盖新进程或触发队列空闲", () => {
    useStore.getState().setPaneSessionId("p1", "session-a");
    const row = entry("p1", "antigravity-cli");
    const old = { tab_id: "p1", session_id: "session-a", generation: "first", revision: "1", state: "working" as const };
    applyAgyStatus(old);
    applyAgentStatusSnapshot([row]);
    expect(getRunningAgent("p1")).toMatchObject({ agyState: "working", state: "running" });
    const staleSnapshot = beginAgentStatusSnapshot();
    applyAgyStatus({ ...old, generation: "second", revision: "3", state: "done" });
    applyAgyStatus({ ...old, revision: "2", state: "waiting" });
    staleSnapshot.apply([{ ...row, agy_status: old }]);
    staleSnapshot.cancel();
    expect(getRunningAgent("p1")).toMatchObject({ agyState: "done", state: "running" });
    applyAgyStatus({ ...old, revision: "4", generation: null, state: null });
    applyAgyStatus({ ...old, revision: "3", state: "error" });
    expect(getRunningAgent("p1")?.agyState).toBeUndefined();
    useStore.getState().setPaneSessionId("p1", "session-b");
    applyAgyStatus({ ...old, revision: "5" });
    expect(getRunningAgent("p1")?.agyState).toBeUndefined();
    applyAgyStatus({ ...old, session_id: "session-b", revision: "1", state: "idle" });
    expect(getRunningAgent("p1")).toMatchObject({ agyState: "idle", state: "running" });
  });

  it("snapshot 分配实例 ID(全局递增、跨类型混编),列表 waiting 优先", () => {
    applyAgentStatusSnapshot([
      entry("p1", "kimi-code"),
      { ...entry("p2", "kimi-code"), state: "waiting" },
      entry("p3", "claude-code"),
    ]);
    const list = listRunningAgents();
    expect(list.map((a) => a.instanceId)).toEqual(["Kimi Code #2", "Kimi Code #1", "claude-code #3"]);
    expect(list[0].state).toBe("waiting");
    expect(runningAgentsSummary()).toEqual({ count: 3, anyWaiting: true });
  });

  it("事件先行的裸 id 前缀:snapshot 到达后纠正为正式显示名(序号不变)", () => {
    applyInteractionEvent({ kind: "agent_appeared", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(listRunningAgents()[0].instanceId).toBe("kimi-code #1");
    applyAgentStatusSnapshot([entry("p1")]);
    expect(listRunningAgents()[0].instanceId).toBe("Kimi Code #1");
  });

  it("实例 ID 会话内稳定:事件更新不换号,退出后序号不复用", () => {
    applyAgentStatusSnapshot([entry("p1")]);
    const id1 = listRunningAgents()[0].instanceId;
    applyInteractionEvent({ kind: "idle", tab_id: "p1", agent_id: "kimi-code", excerpt: "e", options: [] });
    expect(listRunningAgents()[0].instanceId).toBe(id1);
    applyInteractionEvent({ kind: "agent_exited", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(listRunningAgents()).toHaveLength(0);
    applyInteractionEvent({ kind: "agent_appeared", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(listRunningAgents()[0].instanceId).toBe("Kimi Code #2");
  });

  it("事件增量:waiting → resolved 回到 running;busy 清 options", () => {
    applyAgentStatusSnapshot([entry("p1")]);
    applyInteractionEvent({ kind: "waiting", tab_id: "p1", agent_id: "kimi-code", excerpt: "ex", options: [{ key: "1", label: "Yes" }] });
    expect(listRunningAgents()[0].state).toBe("waiting");
    expect(listRunningAgents()[0].options).toHaveLength(1);
    applyInteractionEvent({ kind: "resolved", tab_id: "p1", agent_id: "", excerpt: "", options: [] });
    expect(listRunningAgents()[0].state).toBe("running");
    expect(listRunningAgents()[0].options).toHaveLength(0);
  });

  it("snapshot 全量 reconcile:snapshot 里消失的条目被移除", () => {
    applyAgentStatusSnapshot([entry("p1"), entry("p2")]);
    applyAgentStatusSnapshot([entry("p2")]);
    expect(listRunningAgents().map((a) => a.paneId)).toEqual(["p2"]);
  });

  describe("异步快照票", () => {
    it.each(["busy", "idle"] as const)("等待期间的 %s 保留完整新事实,旧快照与通知回填均失权", (kind) => {
      applyAgentStatusSnapshot([{
        ...entry("p1", "kimi-code", "waiting"),
        excerpt: "旧菜单", options: [{ key: "1", label: "同意" }], status: { model: "K3" },
      }]);
      const snapshot = beginAgentStatusSnapshot();
      expect(snapshot.accepts("p1")).toBe(true);
      applyInteractionEvent({ kind, tab_id: "p1", agent_id: "kimi-code", excerpt: "最新进展", options: [] });
      const latest = getRunningAgent("p1");
      snapshot.apply([entry("p1", "kimi-code", "waiting")]);
      expect(getRunningAgent("p1")).toEqual(latest);
      expect(getRunningAgent("p1")?.state).toBe(kind === "busy" ? "running" : "idle");
      expect(snapshot.accepts("p1")).toBe(false);
      snapshot.cancel();
    });

    it("等待期间已退出的条目不会被旧快照复活", () => {
      applyAgentStatusSnapshot([entry("p1")]);
      const snapshot = beginAgentStatusSnapshot();
      applyInteractionEvent({ kind: "agent_exited", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
      snapshot.apply([entry("p1")]);
      expect(getRunningAgent("p1")).toBeUndefined();
      expect(snapshot.accepts("p1")).toBe(false);
      snapshot.cancel();
    });

    it("首次快照前无条目的退出仍阻止旧快照建卡", () => {
      const snapshot = beginAgentStatusSnapshot();
      applyInteractionEvent({ kind: "agent_exited", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
      snapshot.apply([entry("p1")]);
      expect(getRunningAgent("p1")).toBeUndefined();
      expect(snapshot.accepts("p1")).toBe(false);
      snapshot.cancel();
    });

    it("首次快照前已解除的等待不会由旧快照重建", () => {
      const snapshot = beginAgentStatusSnapshot();
      applyInteractionEvent({ kind: "resolved", tab_id: "p1", agent_id: "", excerpt: "", options: [] });
      snapshot.apply([entry("p1", "kimi-code", "waiting")]);
      expect(getRunningAgent("p1")).toBeUndefined();
      expect(snapshot.accepts("p1")).toBe(false);
      snapshot.cancel();
    });

    it("无条目时的显式删除也阻止同批旧快照建卡", () => {
      const snapshot = beginAgentStatusSnapshot();
      removeRunningAgent("p1");
      snapshot.apply([entry("p1")]);
      expect(getRunningAgent("p1")).toBeUndefined();
      expect(snapshot.accepts("p1")).toBe(false);
      snapshot.cancel();
    });

    it("只保护变化 pane,其它 pane 仍正常全量更新与摘除", () => {
      applyAgentStatusSnapshot([entry("p1"), entry("p2"), entry("p3")]);
      const snapshot = beginAgentStatusSnapshot();
      applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: "kimi-code", excerpt: "新任务", options: [] });
      snapshot.apply([entry("p1", "kimi-code", "waiting"), entry("p2", "kimi-code", "idle")]);
      expect(getRunningAgent("p1")?.state).toBe("running");
      expect(getRunningAgent("p2")?.state).toBe("idle");
      expect(getRunningAgent("p3")).toBeUndefined();
      expect(snapshot.accepts("p2")).toBe(true);
      snapshot.cancel();
      expect(snapshot.accepts("p2")).toBe(false);
    });

    it("同 pane 的 PTY 换代后旧查询不能覆盖或删除当前条目", () => {
      useStore.getState().setPaneSessionId("p1", "old-session");
      applyAgentStatusSnapshot([entry("p1")]);
      const snapshot = beginAgentStatusSnapshot();
      useStore.getState().setPaneSessionId("p1", "new-session");
      expect(snapshot.accepts("p1")).toBe(false);
      snapshot.apply([entry("p1", "kimi-code", "waiting")]);
      expect(getRunningAgent("p1")?.state).toBe("running");
      snapshot.cancel();
      const emptySnapshot = beginAgentStatusSnapshot();
      useStore.getState().setPaneSessionId("p1", "third-session");
      emptySnapshot.apply([]);
      expect(getRunningAgent("p1")?.state).toBe("running");
      emptySnapshot.cancel();
    });

    it("查询开始后新增的 pane 不被旧全量快照对账", () => {
      const snapshot = beginAgentStatusSnapshot();
      seedPanes("p1", "p2", "p3", "p4");
      applyInteractionEvent({ kind: "busy", tab_id: "p4", agent_id: "kimi-code", excerpt: "新 pane", options: [] });
      snapshot.apply([]);
      expect(getRunningAgent("p4")?.excerpt).toBe("新 pane");
      expect(snapshot.accepts("p4")).toBe(false);
      snapshot.cancel();
    });

    it("并发全量快照反序完成时，旧请求不得覆盖或删除较新事实", () => {
      const older = beginAgentStatusSnapshot();
      const newer = beginAgentStatusSnapshot();
      const newerApplied = newer.apply([entry("p2", "codex", "idle")]);
      const olderApplied = older.apply([]);
      expect(newerApplied).toBe(true);
      expect(olderApplied).toBe(false);
      expect(getRunningAgent("p2")).toMatchObject({ agentId: "codex", state: "idle" });
      older.cancel();
      newer.cancel();
    });

    it("deferred A/B IPC 反序 resolve 时，A 不得删除 B 新增的卡片", async () => {
      applyAgentStatusSnapshot([entry("p1")]);
      let resolveA!: (entries: ReturnType<typeof entry>[]) => void;
      let resolveB!: (entries: ReturnType<typeof entry>[]) => void;
      invokeMock.mockImplementationOnce(() => new Promise((resolve) => { resolveA = resolve; }));
      invokeMock.mockImplementationOnce(() => new Promise((resolve) => { resolveB = resolve; }));
      refreshRunningAgentStatuses();
      refreshRunningAgentStatuses();
      resolveB([entry("p1"), entry("p2", "codex", "idle")]);
      await vi.waitFor(() => expect(getRunningAgent("p2")?.agentId).toBe("codex"));
      resolveA([]);
      await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
      for (let i = 0; i < 5; i++) await Promise.resolve();
      expect(getRunningAgent("p2")).toMatchObject({ agentId: "codex", state: "idle" });
    });

    it("较新查询取消后，较旧查询仍可应用自己的有效快照", () => {
      const older = beginAgentStatusSnapshot();
      const newer = beginAgentStatusSnapshot();
      newer.cancel();
      const olderApplied = older.apply([entry("p1", "kimi-code", "idle")]);
      expect(olderApplied).toBe(true);
      expect(getRunningAgent("p1")?.state).toBe("idle");
      older.cancel();
    });

    it("取消与重复应用幂等,新查询不继承已结束票的变更标记", () => {
      applyAgentStatusSnapshot([entry("p1")]);
      const canceled = beginAgentStatusSnapshot();
      applyInteractionEvent({ kind: "idle", tab_id: "p1", agent_id: "kimi-code", excerpt: "刚完成", options: [] });
      canceled.cancel();
      canceled.cancel();
      canceled.apply([entry("p1", "kimi-code", "waiting")]);
      expect(getRunningAgent("p1")?.state).toBe("idle");
      expect(canceled.accepts("p1")).toBe(false);
      const next = beginAgentStatusSnapshot();
      expect(next.accepts("p1")).toBe(true);
      next.apply([entry("p1", "kimi-code", "waiting")]);
      expect(getRunningAgent("p1")?.state).toBe("waiting");
      next.apply([]);
      expect(getRunningAgent("p1")?.state).toBe("waiting");
      expect(next.accepts("p1")).toBe(true);
      next.cancel();
    });

    it("旧身份的迟到退出不使当前实例的有效快照失权", () => {
      applyAgentStatusSnapshot([entry("p1", "claude-code")]);
      const snapshot = beginAgentStatusSnapshot();
      applyInteractionEvent({ kind: "agent_exited", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
      expect(snapshot.accepts("p1")).toBe(true);
      snapshot.apply([entry("p1", "claude-code", "idle")]);
      expect(getRunningAgent("p1")?.agentId).toBe("claude-code");
      expect(getRunningAgent("p1")?.state).toBe("idle");
      snapshot.cancel();
    });

    it("测试重置使待决与已应用旧票均失权", () => {
      const pending = beginAgentStatusSnapshot();
      const applied = beginAgentStatusSnapshot();
      applied.apply([entry("p1")]);
      __resetRunningAgentsForTests();
      expect(pending.accepts("p1")).toBe(false);
      expect(applied.accepts("p1")).toBe(false);
      pending.apply([entry("p1")]);
      applied.apply([entry("p1")]);
      expect(listRunningAgents()).toHaveLength(0);
      pending.cancel();
      applied.cancel();
    });
  });

  it("snapshot reconcile 空摘要不抹掉此前保留的「最近」摘要(v2.3.3 review R1)", () => {
    // 与 busy/resolved 分支同口径:该轮画面为空(excerpt "")时保留
    // 旧摘要并标 excerptSticky,而不是覆写留白。
    applyAgentStatusSnapshot([{ ...entry("p1"), excerpt: "正在跑 cargo test" }]);
    applyAgentStatusSnapshot([{ ...entry("p1"), excerpt: "" }]);
    const a = listRunningAgents()[0];
    expect(a.excerpt).toBe("正在跑 cargo test");
    expect(a.excerptSticky).toBe(true);
    // 新摘要到达后恢复正常(非 sticky)。
    applyAgentStatusSnapshot([{ ...entry("p1"), excerpt: "新画面" }]);
    expect(listRunningAgents()[0].excerpt).toBe("新画面");
    expect(listRunningAgents()[0].excerptSticky).toBe(false);
  });

  it("出口浅拷贝:篡改返回条目不污染内部状态,两次调用引用不同", () => {
    applyAgentStatusSnapshot([{ ...entry("p1"), options: [{ key: "1", label: "Yes" }] }]);
    const first = listRunningAgents()[0];
    first.state = "waiting";
    first.options.push({ key: "2", label: "No" });
    expect(listRunningAgents()[0].state).toBe("running");
    expect(listRunningAgents()[0].options).toHaveLength(1);
    const g = getRunningAgent("p1")!;
    g.state = "idle";
    g.options.length = 0;
    expect(getRunningAgent("p1")!.state).toBe("running");
    expect(getRunningAgent("p1")!.options).toHaveLength(1);
    // 防回退到本体外泄:同一状态连续两次读取,条目与 options 数组引用都必须不同。
    const second = listRunningAgents()[0];
    expect(second).not.toBe(first);
    expect(second.options).not.toBe(first.options);
  });

  it("订阅器:每次状态变更通知一次", () => {
    let n = 0;
    const off = subscribeRunningAgents(() => n++);
    applyAgentStatusSnapshot([entry("p1")]);
    applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(n).toBe(2);
    off();
    applyAgentStatusSnapshot([]);
    expect(n).toBe(2);
  });

  // ─── 2026-09-14 复审 round-2:切换/关闭两路事件语义陷阱 ──────────

  it("A→B 切换(只发 Exited 不补 Appeared):B 的后续状态事件按在跑证据 upsert", () => {
    applyAgentStatusSnapshot([entry("p1", "kimi-code")]);
    applyInteractionEvent({ kind: "agent_exited", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(listRunningAgents()).toHaveLength(0);
    // watcher 的 FG_EXIT_DEBOUNCE 窗口内 quit A 起 B:没有 Appeared(B),
    // 第一个来的是 B 的 waiting —— 必须据此让 B 出现在侧栏。
    applyInteractionEvent({ kind: "waiting", tab_id: "p1", agent_id: "claude-code", excerpt: "Run?", options: [{ key: "1", label: "Yes" }] });
    const b = listRunningAgents()[0];
    expect(b.agentId).toBe("claude-code");
    expect(b.state).toBe("waiting");
    expect(b.options).toHaveLength(1);
    // 新实例拿新序号(全局递增,不复用 A 的 #1)。
    expect(b.instanceId).toBe("claude-code #2");
    // 首个带正式 display_name 的 snapshot 到达后纠正裸 id 前缀。
    applyAgentStatusSnapshot([{ ...entry("p1", "claude-code"), display_name: "Claude Code", state: "waiting" }]);
    expect(listRunningAgents()[0].instanceId).toBe("Claude Code #2");
  });

  it("身份不一致(条目还在但 agent 已换):旧条目作废按新身份重建", () => {
    applyAgentStatusSnapshot([entry("p1", "kimi-code")]);
    applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: "claude-code", excerpt: "", options: [] });
    const list = listRunningAgents();
    expect(list).toHaveLength(1);
    expect(list[0].agentId).toBe("claude-code");
    expect(list[0].instanceId).toBe("claude-code #2");
  });

  it("Exited 身份不匹配不误删:Exited(A) 到达时条目已是 B 则保留 B", () => {
    applyAgentStatusSnapshot([entry("p1", "kimi-code")]);
    applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: "claude-code", excerpt: "", options: [] });
    applyInteractionEvent({ kind: "agent_exited", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(listRunningAgents()).toHaveLength(1);
    expect(listRunningAgents()[0].agentId).toBe("claude-code");
  });

  it("resolved 对未注册 pane 不 upsert(tab-gone resolved 不复活幽灵卡片)", () => {
    applyAgentStatusSnapshot([entry("p1")]);
    removeRunningAgent("p1"); // closePane 清理路径先摘
    applyInteractionEvent({ kind: "resolved", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(listRunningAgents()).toHaveLength(0);
  });

  it("busy 携带摘要时更新 excerpt(2026-09-17 running 态「正在做什么」)", () => {
    applyAgentStatusSnapshot([entry("p1")]);
    applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: "kimi-code", excerpt: "修复 install 降级链", options: [] });
    const a = listRunningAgents()[0];
    expect(a.state).toBe("running");
    expect(a.excerpt).toBe("修复 install 降级链");
    expect(a.excerptSticky).toBe(false); // 新摘要 = 非陈旧
  });

  it("busy/resolved 无摘要时保留最近一条 excerpt(兜底,卡片不留白)", () => {
    applyAgentStatusSnapshot([entry("p1")]);
    applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: "kimi-code", excerpt: "上次在做的事", options: [] });
    // busy 无摘要(旧版 Rust / 空画面):不清空,保留最近摘要并标陈旧
    applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(listRunningAgents()[0].excerpt).toBe("上次在做的事");
    expect(listRunningAgents()[0].excerptSticky).toBe(true);
    // resolved(waiting 结束):同样保留
    applyInteractionEvent({ kind: "resolved", tab_id: "p1", agent_id: "", excerpt: "", options: [] });
    expect(listRunningAgents()[0].excerpt).toBe("上次在做的事");
    expect(listRunningAgents()[0].excerptSticky).toBe(true);
    // waiting/idle 带新摘要到达:sticky 复位
    applyInteractionEvent({ kind: "idle", tab_id: "p1", agent_id: "kimi-code", excerpt: "新完成的事", options: [] });
    expect(listRunningAgents()[0].excerptSticky).toBe(false);
  });

  it("removeRunningAgent:closePane 清理路径摘除条目并通知订阅器", () => {
    let n = 0;
    subscribeRunningAgents(() => n++);
    applyAgentStatusSnapshot([entry("p1"), entry("p2")]);
    removeRunningAgent("p1");
    expect(listRunningAgents().map((a) => a.paneId)).toEqual(["p2"]);
    expect(n).toBe(2); // snapshot 一次 + remove 一次
    removeRunningAgent("p1"); // 幂等:不存在的 key 不再通知
    expect(n).toBe(2);
  });

  it("N1 守卫:pane 已从 store 移除后,迟到的 waiting/busy 事件不复活条目", () => {
    applyAgentStatusSnapshot([entry("p1")]);
    // 模拟 closePane:先摘运行中条目,再把 pane 从 store 移除。
    removeRunningAgent("p1");
    useStore.getState().setTerminalTabs(useStore.getState().terminal.tabs.filter((t) => t.id !== "tab_p1"));
    applyInteractionEvent({ kind: "waiting", tab_id: "p1", agent_id: "kimi-code", excerpt: "late", options: [] });
    applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
    applyInteractionEvent({ kind: "agent_appeared", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(listRunningAgents()).toHaveLength(0);
  });

  it("round-3 对称性:snapshot 报告已关闭 pane 时不入库(与 upsert 同款过滤)", () => {
    applyAgentStatusSnapshot([entry("p1")]);
    useStore.getState().setTerminalTabs(useStore.getState().terminal.tabs.filter((t) => t.id !== "tab_p1"));
    // 前端已关 pane、Rust 尚未拆会话的窗口内拉到的 snapshot 仍报告 p1。
    applyAgentStatusSnapshot([entry("p1"), entry("p2")]);
    expect(listRunningAgents().map((a) => a.paneId)).toEqual(["p2"]);
  });

  // === 状态栏解析(2026-09-20,status_update / snapshot.status)===

  it("status_update 只更新 status 段,不动 state/excerpt/options", () => {
    applyInteractionEvent({
      kind: "waiting", tab_id: "p1", agent_id: "kimi-code",
      excerpt: "Run this command?", options: [{ key: "1", label: "Approve once" }],
    });
    applyInteractionEvent({
      kind: "status_update", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [],
      status: { model: "K3", thinking: "high", permission: "auto", context_pct: 13, context_detail: "132k/1M" },
    });
    const a = listRunningAgents()[0];
    expect(a.state).toBe("waiting"); // 状态不被 status_update 改动
    expect(a.excerpt).toBe("Run this command?");
    expect(a.options).toHaveLength(1);
    expect(a.status).toEqual({
      model: "K3", thinking: "high", permission: "auto", context_pct: 13, context_detail: "132k/1M",
    });
    // 再次 status_update 覆写(值变化 = 新事实,如 context% 增长)
    applyInteractionEvent({
      kind: "status_update", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [],
      status: { model: "K3", thinking: "high", permission: "auto", context_pct: 21, context_detail: "210k/1M" },
    });
    expect(listRunningAgents()[0].status?.context_pct).toBe(21);
  });

  it("status_update 对未注册 pane 按在跑证据 upsert;无 status 的 status_update 不重建", () => {
    applyInteractionEvent({
      kind: "status_update", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [],
      status: { model: "K3" },
    });
    expect(listRunningAgents()).toHaveLength(1);
    expect(listRunningAgents()[0].state).toBe("running");
    expect(listRunningAgents()[0].status?.model).toBe("K3");
    // 无 status 字段(等于没信息)不复活/不新建
    applyInteractionEvent({ kind: "status_update", tab_id: "p2", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(listRunningAgents().map((a) => a.paneId)).toEqual(["p1"]);
  });

  it("snapshot 携带 status;reconcile 缺 status 保留旧值;agent 换人不继承", () => {
    applyInteractionEvent({
      kind: "status_update", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [],
      status: { model: "K3", thinking: "high" },
    });
    // reconcile 带 status → 更新
    applyAgentStatusSnapshot([{ ...entry("p1"), status: { model: "K3", thinking: "high", context_pct: 5 } }]);
    expect(listRunningAgents()[0].status?.context_pct).toBe(5);
    // reconcile 缺 status(该轮画面解析不到)→ 保留旧值(与 Rust Some→None 保留口径一致)
    applyAgentStatusSnapshot([entry("p1")]);
    expect(listRunningAgents()[0].status?.model).toBe("K3");
    // snapshot 间窗内换了 agent → 旧 agent 的 status 不继承
    applyAgentStatusSnapshot([entry("p1", "claude-code")]);
    expect(listRunningAgents()[0].status).toBeUndefined();
  });

  it("出口浅拷贝覆盖 status:篡改返回的 status 不污染内部状态", () => {
    applyAgentStatusSnapshot([{ ...entry("p1"), status: { model: "K3" } }]);
    const first = listRunningAgents()[0];
    first.status!.model = "tampered";
    expect(listRunningAgents()[0].status?.model).toBe("K3");
    expect(listRunningAgents()[0].status).not.toBe(first.status);
  });

  it("status_update 缺 status 字段时不抹掉卡片已有状态(契约漂移防御,2026-09-20 review R1)", () => {
    applyInteractionEvent({
      kind: "status_update", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [],
      status: { model: "K3" },
    });
    applyInteractionEvent({ kind: "status_update", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
    expect(listRunningAgents()[0].status?.model).toBe("K3");
  });

  it("模型库变更后重拉快照刷新卡片(2026-09-20 review R1,绑定兜底模型段的刷新路径)", async () => {
    applyAgentStatusSnapshot([entry("p1")]);
    // 重新绑定后 snapshot 路径重解析 + finalize → 新兜底模型
    invokeMock.mockResolvedValueOnce([{ ...entry("p1"), status: { model: "K3.5" } }]);
    refreshRunningAgentStatuses();
    await vi.waitFor(() => {
      expect(getRunningAgent("p1")?.status?.model).toBe("K3.5");
    });
    expect(invokeMock).toHaveBeenCalledWith("agent_status_snapshot", undefined);
  });

  it("异步模型状态刷新不以旧 waiting 快照覆盖等待期间的新 busy 事实", async () => {
    applyAgentStatusSnapshot([entry("p1", "kimi-code", "waiting")]);
    let resolveSnapshot!: (entries: ReturnType<typeof entry>[]) => void;
    const response = new Promise<ReturnType<typeof entry>[]>((resolve) => { resolveSnapshot = resolve; });
    invokeMock.mockReturnValueOnce(response);
    refreshRunningAgentStatuses();
    applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: "kimi-code", excerpt: "正在运行测试", options: [] });
    const applied = new Promise<void>((resolve) => { subscribeRunningAgents(resolve); });
    resolveSnapshot([entry("p1", "kimi-code", "waiting")]);
    await applied;
    expect(getRunningAgent("p1")?.state).toBe("running");
    expect(getRunningAgent("p1")?.excerpt).toBe("正在运行测试");
  });

  it("无运行中条目时重拉是零成本 no-op(不发 invoke)", () => {
    refreshRunningAgentStatuses();
    expect(invokeMock).not.toHaveBeenCalled();
  });

  // === cwd / 项目标签(2026-10-17,跨机卡片字段对齐)===

  it("meta 的 cwd/project 随事件入库;后续帧缺省时保留旧值;空串 = 权威清除", () => {
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    const pane = "remote:dev-b:t1";
    applyInteractionEvent(
      { kind: "busy", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
      { cwd: "/Users/x/proj", project: "文档站" },
    );
    const first = listRunningAgents()[0];
    expect(first.cwd).toBe("/Users/x/proj");
    expect(first.project).toBe("文档站");
    // 旧版对端帧(不带 cwd/project)不清掉已有值(对齐 status 保留口径)。
    applyInteractionEvent(
      { kind: "idle", tab_id: pane, agent_id: "kimi-code", excerpt: "完成", options: [] },
      origin,
    );
    const second = listRunningAgents()[0];
    expect(second.cwd).toBe("/Users/x/proj");
    expect(second.project).toBe("文档站");
    // 新版对端帧显式空串 = 权威清除(项目标签清空传播),cwd 不受影响。
    applyInteractionEvent(
      { kind: "status_update", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
      { project: "" },
    );
    const third = listRunningAgents()[0];
    expect(third.project).toBe("");
    expect(third.cwd).toBe("/Users/x/proj");
  });

  it("仅带 cwd/project 的 status_update 只更新已存在卡片(不复活已摘卡 pane)", () => {
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    const pane = "remote:dev-b:t1";
    // 未注册 pane + 无 status:单纯 cwd/project 不是「在跑证据」,不建卡 ——
    // 对端 agent_exited 摘卡后,OSC 7 触发的迟到补推不得复活幽灵条目。
    applyInteractionEvent(
      { kind: "status_update", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
      { cwd: "/Users/x/proj" },
    );
    expect(listRunningAgents()).toHaveLength(0);
    // 已存在的卡片(hello 快照 / 状态事件建过):只更新 cwd/project 两段。
    applyInteractionEvent(
      { kind: "busy", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
    );
    applyInteractionEvent(
      { kind: "status_update", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
      { cwd: "/Users/x/proj", project: "文档站" },
    );
    const a = listRunningAgents()[0];
    expect(a.cwd).toBe("/Users/x/proj");
    expect(a.project).toBe("文档站");
    expect(a.state).toBe("running");
    // 无任何信息的 status_update 仍不重建(既有语义不变)。
    applyInteractionEvent(
      { kind: "status_update", tab_id: "remote:dev-b:t2", agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
    );
    expect(listRunningAgents()).toHaveLength(1);
  });

  it("远程 status_update 只更新已存在卡片:agent_exited 后迟到的补推不建卡、不复活旧值", () => {
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    const pane = "remote:dev-b:t1";
    applyInteractionEvent(
      { kind: "busy", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
      { cwd: "/Users/x/new", project: "新站" },
    );
    applyInteractionEvent(
      { kind: "agent_exited", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
    );
    expect(listRunningAgents()).toHaveLength(0);
    // 乱序回归(2026-10-17 review 阻塞 1):退出事件之后才到的补推帧
    // 仍带 status + 旧 cwd/project —— 远程 status_update 不得据此建卡,
    // 否则旧目录 / 项目标签会以幽灵卡片的形式「覆盖」退出后的状态。
    applyInteractionEvent(
      {
        kind: "status_update", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [],
        status: { model: "K3", context_pct: 13 },
      },
      origin,
      { cwd: "/Users/x/old", project: "旧站" },
    );
    expect(listRunningAgents()).toHaveLength(0);
  });

  it("旧端 tab-gone 空 agent_id 摘远程卡片,迟到 status_update 不复活", () => {
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    const pane = "remote:dev-b:t1";
    applyInteractionEvent(
      { kind: "busy", tab_id: pane, agent_id: "claude-code", excerpt: "", options: [] },
      origin,
      { cwd: "/Users/x/proj", project: "文档站" },
    );
    // 旧端空 id 的兼容路径;已知代际由 Rust/peerSync 先行复验。
    applyInteractionEvent(
      { kind: "agent_exited", tab_id: pane, agent_id: "", excerpt: "", options: [] },
      origin,
    );
    expect(listRunningAgents()).toHaveLength(0);
    applyInteractionEvent(
      {
        kind: "status_update", tab_id: pane, agent_id: "claude-code", excerpt: "", options: [],
        status: { model: "old" },
      },
      origin,
      { cwd: "/old", project: "旧站" },
    );
    expect(listRunningAgents()).toHaveLength(0);
  });

  it("tab-gone 精确退出不误删其他 agent;漏收换代的旧卡保留到设备对账", () => {
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    const pane = "remote:dev-b:t1";
    applyInteractionEvent(
      { kind: "agent_appeared", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
    );
    // 对端漏收 A→B 的 appeared 后只见到 B 的 tab-gone:没有 A 的退出
    // 证据,宁可等待设备对账,也不能让同样形状的迟到退出误删新卡。
    applyInteractionEvent(
      { kind: "agent_exited", tab_id: pane, agent_id: "claude-code", excerpt: "", options: [] },
      origin,
    );
    expect(getRunningAgent(pane)?.agentId).toBe("kimi-code");
    removeRunningAgent(pane);
    expect(listRunningAgents()).toHaveLength(0);
  });

  it("旧身份的迟到远程 status_update 不误删刚重建的新 agent 卡片", () => {
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    const pane = "remote:dev-b:t1";
    // A→B 切换后新卡片已由 B 的 busy 建成。
    applyInteractionEvent(
      { kind: "busy", tab_id: pane, agent_id: "claude-code", excerpt: "", options: [] },
      origin,
    );
    // A 的迟到 status_update:身份不一致时不得走「作废旧条目」把 B 删掉,
    // 也不能把 A 的旧 cwd/project 写进 B 的卡片。
    applyInteractionEvent(
      {
        kind: "status_update", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [],
        status: { model: "K3" },
      },
      origin,
      { cwd: "/Users/x/old", project: "旧站" },
    );
    const agents = listRunningAgents();
    expect(agents).toHaveLength(1);
    expect(agents[0].agentId).toBe("claude-code");
    expect(agents[0].cwd).toBeUndefined();
    expect(agents[0].project).toBeUndefined();
  });

  it("空 agent_id 的远程 status_update 与旧身份 resolved 都不动已有卡片", () => {
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    const pane = "remote:dev-b:t1";
    applyInteractionEvent(
      { kind: "busy", tab_id: pane, agent_id: "claude-code", excerpt: "", options: [] },
      origin,
    );
    applyInteractionEvent(
      {
        kind: "status_update", tab_id: pane, agent_id: "", excerpt: "", options: [],
        status: { model: "K3" },
      },
      origin,
      { cwd: "/old" },
    );
    applyInteractionEvent(
      { kind: "resolved", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
    );
    const agents = listRunningAgents();
    expect(agents).toHaveLength(1);
    expect(agents[0].agentId).toBe("claude-code");
    expect(agents[0].status).toBeUndefined();
    expect(agents[0].cwd).toBeUndefined();
  });

  it("空 agent_id 的远程 resolved 仍把卡片翻回 running(不误删)", () => {
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    const pane = "remote:dev-b:t1";
    applyInteractionEvent(
      { kind: "busy", tab_id: pane, agent_id: "claude-code", excerpt: "", options: [] },
      origin,
    );
    applyInteractionEvent(
      { kind: "waiting", tab_id: pane, agent_id: "claude-code", excerpt: "确认?", options: [] },
      origin,
    );
    // watcher 的 resolved 事件不带 agent_id(空串)—— 必须照常更新,
    // 不能被弱证据闸当成「旧身份」丢掉。
    applyInteractionEvent(
      { kind: "resolved", tab_id: pane, agent_id: "", excerpt: "", options: [] },
      origin,
    );
    const a = listRunningAgents();
    expect(a).toHaveLength(1);
    expect(a[0].agentId).toBe("claude-code");
    expect(a[0].state).toBe("running");
  });

  it("agent 身份变化时 snapshot 不继承旧 cwd/project(与 status 同口径)", () => {
    applyInteractionEvent(
      { kind: "busy", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] },
      undefined,
      { cwd: "/Users/x/old", project: "旧站" },
    );
    applyAgentStatusSnapshot([entry("p1", "claude-code")]);
    const a = getRunningAgent("p1");
    expect(a?.agentId).toBe("claude-code");
    expect(a?.cwd).toBeUndefined();
    expect(a?.project).toBeUndefined();
  });

  it("status_update 值全同不 notify(跨机补推幂等,不驱动二次同步)", () => {
    let n = 0;
    const off = subscribeRunningAgents(() => n++);
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    const pane = "remote:dev-b:t1";
    applyInteractionEvent(
      { kind: "busy", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
      { cwd: "/Users/x/proj", project: "文档站" },
    );
    applyInteractionEvent(
      {
        kind: "status_update", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [],
        status: { model: "K3", context_pct: 13 },
      },
      origin,
      { cwd: "/Users/x/proj", project: "文档站" },
    );
    const after = n;
    // 幂等补推:status 是新反序列化的对象但字段全同 + cwd/project 全同
    // → 不通知订阅方 —— 否则两端「收到补推 → 重发标签同步 → 再补推」
    // 会形成 1s 周期的跨机回环。
    applyInteractionEvent(
      {
        kind: "status_update", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [],
        status: { model: "K3", context_pct: 13 },
      },
      origin,
      { cwd: "/Users/x/proj", project: "文档站" },
    );
    expect(n).toBe(after);
    // 有实际变化才通知。
    applyInteractionEvent(
      {
        kind: "status_update", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [],
        status: { model: "K3", context_pct: 21 },
      },
      origin,
    );
    expect(n).toBe(after + 1);
    expect(listRunningAgents()[0].status?.context_pct).toBe(21);
    off();
  });

  describe("pane 最近 Agent 类型", () => {
    const lastAgentId = (paneId: string) =>
      useStore.getState().terminal.tabs.find((tab) => tab.panes[paneId])?.panes[paneId]?.lastAgentId;

    it("本机 agent_appeared 同步记录 pane 的 Agent 类型", () => {
      applyInteractionEvent({ kind: "agent_appeared", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
      expect(lastAgentId("p1")).toBe("kimi-code");
    });

    it("本机 snapshot 同步记录 pane 的 Agent 类型", () => {
      applyAgentStatusSnapshot([entry("p2", "codex")]);
      expect(lastAgentId("p2")).toBe("codex");
    });

    it("同 pane A→B 覆盖最近 Agent 类型", () => {
      applyAgentStatusSnapshot([entry("p1", "kimi-code")]);
      applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: "claude-code", excerpt: "", options: [] });
      expect(lastAgentId("p1")).toBe("claude-code");
    });

    it("同值事实不重写 store state", () => {
      applyAgentStatusSnapshot([entry("p1")]);
      const before = useStore.getState();
      applyAgentStatusSnapshot([entry("p1")]);
      expect(useStore.getState()).toBe(before);
    });

    it("退出、remove、重连与 PTY 死亡都保留最近 Agent 类型", () => {
      applyAgentStatusSnapshot([entry("p1")]);
      applyInteractionEvent({ kind: "agent_exited", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] });
      expect(lastAgentId("p1")).toBe("kimi-code");
      removeRunningAgent("p1");
      expect(lastAgentId("p1")).toBe("kimi-code");
      useStore.getState().setPaneSessionId("p1", "reconnected");
      expect(lastAgentId("p1")).toBe("kimi-code");
      useStore.getState().setTerminalTabs(
        useStore.getState().terminal.tabs.map((tab) => tab.panes.p1
          ? { ...tab, panes: { ...tab.panes, p1: { ...tab.panes.p1, status: "dead" as const, sessionId: "" } } }
          : tab),
      );
      expect(lastAgentId("p1")).toBe("kimi-code");
    });

    it("remote origin 不覆盖本机 pane 的最近 Agent 类型", () => {
      const paneId = "remote:dev-b:p1";
      seedPanes(paneId);
      useStore.getState().setTerminalTabs(
        useStore.getState().terminal.tabs.map((tab) => ({
          ...tab,
          panes: { ...tab.panes, [paneId]: { ...tab.panes[paneId]!, lastAgentId: "codex" } },
        })),
      );
      applyInteractionEvent(
        { kind: "agent_appeared", tab_id: paneId, agent_id: "kimi-code", excerpt: "", options: [] },
        { deviceId: "dev-b", deviceName: "Remote" },
      );
      expect(lastAgentId(paneId)).toBe("codex");
    });

    it("保留 remote origin 的不同 Agent 增量事件不写 lastAgentId", () => {
      const paneId = "remote:dev-b:p1";
      const origin = { deviceId: "dev-b", deviceName: "Remote" };
      seedPanes(paneId);
      useStore.getState().setTerminalTabs(
        useStore.getState().terminal.tabs.map((tab) => ({
          ...tab,
          panes: { ...tab.panes, [paneId]: { ...tab.panes[paneId]!, lastAgentId: "codex" } },
        })),
      );
      applyInteractionEvent(
        { kind: "busy", tab_id: paneId, agent_id: "kimi-code", excerpt: "", options: [] },
        origin,
      );
      applyInteractionEvent({ kind: "busy", tab_id: paneId, agent_id: "claude-code", excerpt: "", options: [] });
      expect(getRunningAgent(paneId)?.agentId).toBe("claude-code");
      expect(lastAgentId(paneId)).toBe("codex");
    });

    it("不存在的 pane 不创建或改写 terminal state", () => {
      const before = useStore.getState();
      applyInteractionEvent({ kind: "agent_appeared", tab_id: "missing", agent_id: "kimi-code", excerpt: "", options: [] });
      expect(useStore.getState()).toBe(before);
      expect(lastAgentId("missing")).toBeUndefined();
    });
  });

  it("sameStatus 逐字段比较:五个字段任一变化都 notify", () => {
    let n = 0;
    const off = subscribeRunningAgents(() => n++);
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    const base = {
      model: "K3",
      thinking: "on",
      permission: "auto",
      context_pct: 10,
      context_detail: "80k",
    };
    const variants = [
      { ...base, model: "K4" },
      { ...base, thinking: "off" },
      { ...base, permission: "manual" },
      { ...base, context_pct: 11 },
      { ...base, context_detail: "90k" },
    ];
    // 每个字段用独立 pane:变体相对 base 只差一个字段,任何字段被
    // 漏出 sameStatus 都会让该轮 notify 缺失而变红。
    for (const [i, status] of variants.entries()) {
      const pane = `remote:dev-b:t${i}`;
      applyInteractionEvent(
        { kind: "busy", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [] },
        origin,
      );
      applyInteractionEvent(
        {
          kind: "status_update", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [],
          status: base,
        },
        origin,
      );
      const before = n;
      applyInteractionEvent(
        {
          kind: "status_update", tab_id: pane, agent_id: "kimi-code", excerpt: "", options: [],
          status,
        },
        origin,
      );
      expect(n).toBe(before + 1);
    }
    off();
  });

  // 2026-11-16(远端实例序号同源):远端已知序号直接沿用,不消耗本机
  // nextInstanceNumber —— 本机此后出现的实例仍从 #1 起。序号只是展示
  // 元数据,不参与路由 / 授权 / 换代。
  it("远端已知序号不消耗本机号段,迟到序号原地纠正", () => {
    const origin = { deviceId: "dev-b", deviceName: "公司 PC" };
    applyInteractionEvent(
      { kind: "busy", tab_id: "remote:dev-b:t4", agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
      { generation: "42:4", instanceNumber: 4 },
    );
    expect(getRunningAgent("remote:dev-b:t4")).toMatchObject({
      instanceId: "kimi-code #4",
      instanceNumber: 4,
      generation: "42:4",
    });
    // 本机号段未被占用。
    applyAgentStatusSnapshot([entry("p1")]);
    expect(getRunningAgent("p1")?.instanceId).toBe("Kimi Code #1");
    // 迟到的权威序号在同一 pane 原地纠正,身份不动。
    applyInteractionEvent(
      { kind: "status_update", tab_id: "remote:dev-b:t4", agent_id: "kimi-code", excerpt: "", options: [] },
      origin,
      { generation: "42:4", instanceNumber: 7 },
    );
    expect(getRunningAgent("remote:dev-b:t4")).toMatchObject({
      instanceId: "kimi-code #7",
      instanceNumber: 7,
      agentId: "kimi-code",
      origin: { deviceId: "dev-b", deviceName: "公司 PC" },
    });
    expect(getRunningAgent("p1")?.instanceId).toBe("Kimi Code #1");
  });
});
