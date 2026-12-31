// Chat To Do List 区(2026-09-21 跨 Agent ToDoList 重设计,spec §7):
// 数据源只认 store.todoList(AgentTodo 三态 pending/running/failed,
// 绝不出现 tasks 记录条目);todoDockOpen 缺省 false —— 默认收起,收起
// 态单行 summary bar(计数为 0 的段省略,failed 非零也显示),点击展开;
// 展开态头部(标题 + 收起钮)+ 条目行(标题 + 目标 label + 状态 badge)。
// 行操作:pending「派发」(dispatchableNow 前置禁用,点击 void
// dispatchAgentTodoNow)/ failed「重试」(retryAgentTodo)与 failReason
// 展示 / 全态「删除」(removeAgentTodo)。无输入框 / 筛选 / 编辑 / 归档。
import { beforeEach, afterEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { TodoDock } from "../TodoDock";
import { useStore, type AgentTodo } from "../../lib/store";
import { applyInteractionEvent, __resetRunningAgentsForTests } from "../../lib/runningAgents";
import { formatMonthDayTime } from "../../lib/text";
import { invokeMock } from "../../test/setup";

vi.mock("../../lib/handoffDispatch", () => ({
  dispatchAgentTodoNow: vi.fn(async () => {}),
  reobserveAgentTodo: vi.fn(),
  fireProgressReport: vi.fn(async () => {}),
  sensingStuckCount: vi.fn(() => 0),
  subscribeQueueSensing: vi.fn(() => () => {}),
  queueSensingVersion: vi.fn(() => 0),
}));
import { dispatchAgentTodoNow, fireProgressReport, sensingStuckCount } from "../../lib/handoffDispatch";

const peerDevicesState = vi.hoisted(() => ({
  list: [] as {
    device_id: string;
    device_name: string;
    online: boolean;
    protocol_v: number | null;
    incompatible_version: boolean;
    last_seen_ms: number;
  }[],
}));
vi.mock("../../lib/peerSync", () => ({
  listPeerDevices: () => peerDevicesState.list,
  subscribePeerDevices: vi.fn(() => () => {}),
}));

function mkTodo(over: Partial<AgentTodo> & { id: string }): AgentTodo {
  return {
    title: `任务${over.id}`,
    brief: "b",
    target: { agentId: "kimi-code" },
    state: "pending",
    attempts: 0,
    createdAt: 1,
    ...over,
  };
}

describe("TodoDock(跨 Agent ToDoList 专区)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    __resetRunningAgentsForTests();
    peerDevicesState.list = [];
    useStore.setState({ todoList: [], todoDockOpen: false, tasks: [] });
    useStore.getState().setTerminalTabs([]);
  });

  it("todoList 为空时不渲染", () => {
    const { container } = render(<TodoDock />);
    expect(container.querySelector("[data-testid=todo-dock-summary]")).toBeNull();
    expect(container.querySelector("[data-testid=todo-dock]")).toBeNull();
  });

  it("数据源隔离:tasks 记录条目非空但 todoList 为空时 dock 不渲染", () => {
    useStore.setState({
      tasks: [{ id: "t1", title: "记录条目", completed: false, createdAt: 1, updatedAt: 1 }],
      todoList: [],
    });
    const { container } = render(<TodoDock />);
    expect(container.querySelector("[data-testid=todo-dock-summary]")).toBeNull();
    expect(container.querySelector("[data-testid=todo-dock]")).toBeNull();
  });

  it("默认收起:单行 summary bar;点击展开(todoDockOpen 置 true)", () => {
    useStore.setState({ todoList: [mkTodo({ id: "a" })] });
    render(<TodoDock />);
    const bar = screen.getByTestId("todo-dock-summary");
    expect(bar).toHaveTextContent("To Do");
    expect(screen.queryByTestId("todo-row-a")).toBeNull();
    fireEvent.click(bar);
    expect(useStore.getState().todoDockOpen).toBe(true);
    expect(screen.getByTestId("todo-row-a")).toBeInTheDocument();
  });

  it("summary 计数:为 0 的段省略;failed 数非零也显示", () => {
    useStore.setState({
      todoList: [
        mkTodo({ id: "p1" }),
        mkTodo({ id: "p2" }),
        mkTodo({ id: "r1", state: "running", target: { agentId: "kimi-code", paneId: "pane_1" } }),
        mkTodo({ id: "f1", state: "failed", failReason: "验收没过" }),
      ],
    });
    render(<TodoDock />);
    const text = screen.getByTestId("todo-dock-summary").textContent ?? "";
    expect(text).toContain("2 排队中");
    expect(text).toContain("1 执行中");
    expect(text).toContain("1 失败");
    // 只剩 pending 时 running/failed 段省略(render 后的同步 store
    // 更新包 act(),同既有侧栏用例先例)。
    act(() => {
      useStore.setState({ todoList: [mkTodo({ id: "p1" })] });
    });
    const text2 = screen.getByTestId("todo-dock-summary").textContent ?? "";
    expect(text2).toContain("1 排队中");
    expect(text2).not.toContain("执行中");
    expect(text2).not.toContain("失败");
  });

  it("展开态:头部标题 + 收起钮;行渲染 标题 + 目标 label + 状态 badge", () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({ id: "p1" }),
        mkTodo({ id: "r1", state: "running", target: { agentId: "kimi-code", paneId: "pane_1" } }),
      ],
    });
    render(<TodoDock />);
    expect(screen.getByTestId("todo-dock")).toBeInTheDocument();
    expect(screen.getByText("任务p1")).toBeInTheDocument();
    // 无运行中实例时目标 label 回落 agentId。
    expect(screen.getByTestId("todo-target-p1")).toHaveTextContent("kimi-code");
    expect(screen.getByTestId("todo-badge-p1")).toHaveTextContent("排队中");
    expect(screen.getByTestId("todo-badge-r1")).toHaveTextContent("执行中");
    fireEvent.click(screen.getByTestId("todo-dock-collapse"));
    expect(useStore.getState().todoDockOpen).toBe(false);
    expect(screen.getByTestId("todo-dock-summary")).toBeInTheDocument();
  });

  it("远程条目 link down 显示「重连中」徽标(2026-10-16,Task 9);本机条目不显示", () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({
          id: "r1",
          state: "running",
          target: { agentId: "kimi-code", deviceId: "dev-b" },
          remoteLink: { deviceId: "dev-b", linkState: "down", downSince: 1 },
        }),
        mkTodo({ id: "r2", state: "running", target: { agentId: "kimi-code", paneId: "pane_1" } }),
      ],
    });
    render(<TodoDock />);
    expect(screen.getByTestId("todo-linkdown-r1")).toHaveTextContent("重连中");
    expect(screen.queryByTestId("todo-linkdown-r2")).toBeNull();
  });

  it("远程条目显示设备标签(2026-10-16,Task 12):命中设备清单用设备名,未命中回落 deviceId;本机条目不显示", () => {
    peerDevicesState.list = [
      {
        device_id: "dev-b",
        device_name: "公司 PC",
        online: true,
        protocol_v: 2,
        incompatible_version: false,
        last_seen_ms: 1,
      },
    ];
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({ id: "r1", state: "running", target: { agentId: "kimi-code", deviceId: "dev-b" } }),
        mkTodo({ id: "r2", state: "running", target: { agentId: "kimi-code", deviceId: "dev-x" } }),
        mkTodo({ id: "l1", state: "running", target: { agentId: "kimi-code", paneId: "pane_1" } }),
      ],
    });
    render(<TodoDock />);
    expect(screen.getByTestId("todo-device-r1")).toHaveTextContent("公司 PC");
    expect(screen.getByTestId("todo-device-r2")).toHaveTextContent("dev-x");
    expect(screen.queryByTestId("todo-device-l1")).toBeNull();
  });

  it("link down 的行操作只剩「标记失败」+ 删除(spec §4:长期连不上不做自动判死);点击标记失败翻 failed", async () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({
          id: "r1",
          state: "running",
          target: { agentId: "kimi-code", deviceId: "dev-b" },
          remoteLink: { deviceId: "dev-b", linkState: "down", downSince: 1 },
        }),
      ],
    });
    render(<TodoDock />);
    expect(screen.queryByTestId("todo-dispatch-r1")).toBeNull();
    expect(screen.queryByTestId("todo-retry-r1")).toBeNull();
    const btn = screen.getByTestId("todo-markfailed-r1");
    expect(btn).toHaveAccessibleName("标记失败");
    expect(screen.getByTestId("todo-delete-r1")).toBeInTheDocument();
    await act(async () => fireEvent.click(btn));
    const cur = useStore.getState().todoList[0]!;
    expect(cur.state).toBe("failed");
    expect(cur.failReason).toContain("标记失败");
  });

  it("I1(2026-10-18 发版 review):终态行残留 remoteLink down 仍出重试/完成,不挂「重连中」徽标(旧持久化数据双保险)", async () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({
          id: "f1",
          state: "failed",
          failCause: "target_gone",
          failReason: "目标 agent 已退出",
          target: { agentId: "kimi-code", deviceId: "dev-b" },
          remoteLink: { deviceId: "dev-b", linkState: "down", downSince: 1 },
        }),
      ],
    });
    render(<TodoDock />);
    // 修复前:linkDown 闸(裸看 remoteLink)把终态行操作藏死 ——
    // 「重试/标记完成」不可见,只剩 no-op 的「标记失败」。
    expect(screen.queryByTestId("todo-linkdown-f1")).toBeNull();
    expect(screen.queryByTestId("todo-markfailed-f1")).toBeNull();
    expect(screen.getByTestId("todo-retry-f1")).toBeInTheDocument();
    expect(screen.getByTestId("todo-markdone-f1")).toBeInTheDocument();
    // 行操作真的可用:重试翻回 pending 并连旧链路标记一起清。
    await act(async () => fireEvent.click(screen.getByTestId("todo-retry-f1")));
    const cur = useStore.getState().todoList[0]!;
    expect(cur.state).toBe("pending");
    expect(cur.remoteLink).toBeUndefined();
  });

  it("link up 的远程运行行不显示「标记失败」(正常生命周期不动行操作)", () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({
          id: "r1",
          state: "running",
          target: { agentId: "kimi-code", deviceId: "dev-b" },
          remoteLink: { deviceId: "dev-b", linkState: "up" },
        }),
      ],
    });
    render(<TodoDock />);
    expect(screen.queryByTestId("todo-markfailed-r1")).toBeNull();
  });

  it("pending 行「派发」:无 paneId 且无可用实例时禁用 + tooltip;有 paneId 时点击调 dispatchAgentTodoNow", () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({ id: "noPane" }),
        mkTodo({ id: "withPane", target: { agentId: "kimi-code", paneId: "pane_1" } }),
      ],
    });
    render(<TodoDock />);
    const blocked = screen.getByTestId("todo-dispatch-noPane");
    expect(blocked).toBeDisabled();
    expect(blocked.getAttribute("title")).toBeTruthy();
    const ok = screen.getByTestId("todo-dispatch-withPane");
    expect(ok).not.toBeDisabled();
    fireEvent.click(ok);
    expect(dispatchAgentTodoNow).toHaveBeenCalledWith("withPane");
  });

  it("本机 Coordination 生效后仍可从 TodoDock 派发远程任务", async () => {
    const authority = { authority: "coordination", writer_epoch: 4, tombstone: true } as const;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "coordination_scheduling_authority") return authority;
      if (cmd === "coordination_work_items_list") return { authority, work_revision: 1, items: [] };
    });
    peerDevicesState.list = [
      { device_id: "dev-b", device_name: "远程设备", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
    ];
    applyInteractionEvent(
      { kind: "idle", tab_id: "remote:dev-b:remote-pane", agent_id: "kimi-code", excerpt: "", options: [] },
      { deviceId: "dev-b", deviceName: "远程设备" },
      { generation: "22:1", accessMode: "control" },
    );
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({ id: "remote", target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:remote-pane" } }),
        mkTodo({ id: "local", target: { agentId: "kimi-code", paneId: "local-pane" } }),
      ],
    });
    render(<TodoDock />);

    expect(await screen.findByTestId("coordination-work-dock")).toBeInTheDocument();
    expect(screen.queryByTestId("todo-row-local")).toBeNull();
    const dispatch = screen.getByTestId("todo-dispatch-remote");
    expect(dispatch).toBeEnabled();
    fireEvent.click(dispatch);
    expect(dispatchAgentTodoNow).toHaveBeenCalledWith("remote");
  });

  it("远程 pending 条目禁用 tooltip 按真实闸因出文案(v2):设备离线 / 无此 agent / 只读 observe / 可派发;本地条目维持本地语义", () => {
    peerDevicesState.list = [
      { device_id: "dev-off", device_name: "离线机", online: false, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
      { device_id: "dev-noagent", device_name: "无机", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
      { device_id: "dev-obs", device_name: "只读机", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
      { device_id: "dev-ok", device_name: "正常机", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
    ];
    applyInteractionEvent(
      { kind: "idle", tab_id: "remote:dev-noagent:p1", agent_id: "codex", excerpt: "", options: [] },
      { deviceId: "dev-noagent", deviceName: "无机" },
      { generation: "g1", accessMode: "control" },
    );
    applyInteractionEvent(
      { kind: "idle", tab_id: "remote:dev-obs:p1", agent_id: "kimi-code", excerpt: "", options: [] },
      { deviceId: "dev-obs", deviceName: "只读机" },
      { generation: "g2", accessMode: "observe" },
    );
    applyInteractionEvent(
      { kind: "idle", tab_id: "remote:dev-ok:p1", agent_id: "kimi-code", excerpt: "", options: [] },
      { deviceId: "dev-ok", deviceName: "正常机" },
      { generation: "g3", accessMode: "control" },
    );
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({ id: "off", target: { agentId: "kimi-code", deviceId: "dev-off" } }),
        mkTodo({ id: "noagent", target: { agentId: "kimi-code", deviceId: "dev-noagent" } }),
        mkTodo({ id: "obs", target: { agentId: "kimi-code", deviceId: "dev-obs" } }),
        mkTodo({ id: "ok", target: { agentId: "kimi-code", deviceId: "dev-ok" } }),
        mkTodo({ id: "local", target: { agentId: "opencode" } }),
      ],
    });
    render(<TodoDock />);
    const off = screen.getByTestId("todo-dispatch-off");
    expect(off).toBeDisabled();
    expect(off.getAttribute("title")).toBe("目标设备不在线,无法派发");
    const noagent = screen.getByTestId("todo-dispatch-noagent");
    expect(noagent).toBeDisabled();
    expect(noagent.getAttribute("title")).toBe("目标设备上没有该 agent(或指定的远程实例不属于该设备),无法派发");
    const obs = screen.getByTestId("todo-dispatch-obs");
    expect(obs).toBeDisabled();
    expect(obs.getAttribute("title")).toBe("该 tab 尚未授权终端写入,无法派发");
    // 可派发的远程行:不禁用,tooltip 是动作名。
    const ok = screen.getByTestId("todo-dispatch-ok");
    expect(ok).not.toBeDisabled();
    expect(ok.getAttribute("title")).toBe("派发");
    // 本地条目行为不变:沿用 dispatchNowNoPane。
    const local = screen.getByTestId("todo-dispatch-local");
    expect(local).toBeDisabled();
    expect(local.getAttribute("title")).toBe("目标 agent 没有可派发的运行中实例(需处于空闲或等待状态)");
  });

  it("failed 行:展示 failReason;「重试」翻回 pending 并清 attempts/failReason", async () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({ id: "f1", state: "failed", failReason: "验收没过", attempts: 2 }),
      ],
    });
    render(<TodoDock />);
    expect(screen.getByTestId("todo-failreason-f1")).toHaveTextContent("失败原因");
    expect(screen.getByTestId("todo-failreason-f1")).toHaveTextContent("验收没过");
    await act(async () => fireEvent.click(screen.getByTestId("todo-retry-f1")));
    const cur = useStore.getState().todoList[0]!;
    expect(cur.state).toBe("pending");
    expect(cur.attempts).toBe(0);
    expect(cur.failReason).toBeUndefined();
  });

  it("failed 条目带 reflection 时展示反思归因行(2026-09-25 总指挥角色 spec §6.3)", () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({
          id: "f1",
          state: "failed",
          failReason: "验收没过",
          reflection: { cause: "task_unclear", suggestion: "补充上下文再派", ts: 1 },
        }),
      ],
    });
    render(<TodoDock />);
    const row = screen.getByTestId("todo-reflection-f1");
    // 归因 label + 白名单 cause 的 i18n 文案 + 自由文本 suggestion
    expect(row).toHaveTextContent("反思归因");
    expect(row).toHaveTextContent("任务描述不清");
    expect(row).toHaveTextContent("补充上下文再派");
  });

  it("无 reflection 或非 failed 态不渲染反思行", () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({ id: "f2", state: "failed", failReason: "x" }),
        mkTodo({ id: "p1" }),
      ],
    });
    render(<TodoDock />);
    expect(screen.queryByTestId("todo-reflection-f2")).toBeNull();
    expect(screen.queryByTestId("todo-reflection-p1")).toBeNull();
  });

  it("所有行「删除」:removeAgentTodo;删空后整个 dock 不再渲染", async () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({ id: "p1" }),
        mkTodo({ id: "r1", state: "running", target: { agentId: "kimi-code", paneId: "pane_1" } }),
      ],
    });
    const { container } = render(<TodoDock />);
    await act(async () => fireEvent.click(screen.getByTestId("todo-delete-p1")));
    expect(useStore.getState().todoList.map((t) => t.id)).toEqual(["r1"]);
    await act(async () => fireEvent.click(screen.getByTestId("todo-delete-r1")));
    expect(useStore.getState().todoList).toEqual([]);
    expect(container.querySelector("[data-testid=todo-dock]")).toBeNull();
    expect(container.querySelector("[data-testid=todo-dock-summary]")).toBeNull();
  });

  it("无新增输入框 / 筛选 chips / 归档 / 清理已完成", () => {
    useStore.setState({ todoDockOpen: true, todoList: [mkTodo({ id: "p1" })] });
    const { container } = render(<TodoDock />);
    expect(container.querySelector("input")).toBeNull();
    expect(screen.queryByTestId("todo-cleanup-done")).toBeNull();
    expect(screen.queryByTestId("todo-archive-p1")).toBeNull();
  });
});

describe("感知底座 UI(2026-10-10)", () => {
  beforeEach(() => {
    useStore.setState({ todoList: [], todoDockOpen: false, tasks: [] });
  });

  afterEach(() => {
    // sensingStuckCount 的 mockImplementation 跨用例残留还原
    // (clearAllMocks 只清调用记录,不清实现)。
    vi.mocked(sensingStuckCount).mockImplementation(() => 0);
  });

  it("done 折叠区:默认收起,展开显示 verdictSummary/evidence;清空按钮生效", async () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [mkTodo({ id: "d1", state: "done", completedAt: 1, verdictSummary: "测试全绿", evidence: "git log 新增 2 个 commit" })],
    });
    render(<TodoDock />);
    expect(screen.getByTestId("todo-done-section")).toBeInTheDocument();
    expect(screen.queryByTestId("todo-row-d1")).toBeNull(); // 默认收起
    fireEvent.click(screen.getByTestId("todo-done-toggle"));
    expect(screen.getByTestId("todo-row-d1")).toBeInTheDocument();
    expect(screen.getByTestId("todo-row-d1")).toHaveTextContent("测试全绿");
    // completedAt 经共享短格式 text.ts::formatMonthDayTime 展示(用同一
    // 函数计算期望值,避免硬编码时区敏感字符串)。
    expect(screen.getByTestId("todo-donereason-d1")).toHaveTextContent(formatMonthDayTime(1));
    expect(screen.getByTestId("todo-donereason-d1")).toHaveTextContent("git log 新增 2 个 commit");
    await act(async () => fireEvent.click(screen.getByTestId("todo-clear-done")));
    expect(useStore.getState().todoList).toHaveLength(0);
  });

  it("failed per-cause:sensing_failed → 重新观察/标记完成;agent_failed → 重试", async () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({ id: "s1", state: "failed", failCause: "sensing_failed", failReason: "感知不明" }),
        mkTodo({ id: "a1", state: "failed", failCause: "agent_failed", failReason: "404" }),
      ],
    });
    render(<TodoDock />);
    expect(screen.getByTestId("todo-reobserve-s1")).toBeInTheDocument();
    expect(screen.getByTestId("todo-markdone-s1")).toBeInTheDocument();
    expect(screen.queryByTestId("todo-reobserve-a1")).toBeNull();
    expect(screen.getByTestId("todo-retry-a1")).toBeInTheDocument();
    await act(async () => fireEvent.click(screen.getByTestId("todo-markdone-s1")));
    const item = useStore.getState().todoList.find((t) => t.id === "s1")!;
    expect(item.state).toBe("done");
    expect(item.verdictSummary).toBe("用户人工确认完成");
  });

  it("target_gone → 重派 + 标记完成;env_blocked → 重试(不重观察)", () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({ id: "g1", state: "failed", failCause: "target_gone", failReason: "已退出" }),
        mkTodo({ id: "e1", state: "failed", failCause: "env_blocked", failReason: "无付费" }),
      ],
    });
    render(<TodoDock />);
    expect(screen.getByTestId("todo-retry-g1")).toBeInTheDocument();
    expect(screen.getByTestId("todo-markdone-g1")).toBeInTheDocument();
    expect(screen.getByTestId("todo-retry-e1")).toBeInTheDocument();
    expect(screen.queryByTestId("todo-reobserve-e1")).toBeNull();
    expect(screen.queryByTestId("todo-markdone-e1")).toBeNull();
  });

  it("running 行感知不明徽标(sensingStuckCount > 0);汇总进展按钮调 fireProgressReport", () => {
    vi.mocked(sensingStuckCount).mockImplementation((id) => (id === "r1" ? 2 : 0));
    useStore.setState({
      todoDockOpen: true,
      todoList: [mkTodo({ id: "r1", state: "running", target: { agentId: "kimi-code", paneId: "p1" } })],
    });
    render(<TodoDock />);
    expect(screen.getByTestId("todo-stuck-r1")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("todo-report-progress"));
    expect(fireProgressReport).toHaveBeenCalledWith("manual");
  });

  it("summary 计数含 done 段", () => {
    useStore.setState({
      todoList: [mkTodo({ id: "d1", state: "done", completedAt: 1 })],
    });
    render(<TodoDock />);
    expect(screen.getByTestId("todo-dock-summary")).toHaveTextContent("1 已完成");
  });

  it("展开态头部计数只算 active,done 由折叠区自显(2026-10-10 round 3 review M-4)", () => {
    useStore.setState({
      todoDockOpen: true,
      todoList: [
        mkTodo({ id: "p1" }),
        mkTodo({ id: "d1", state: "done", completedAt: 1 }),
      ],
    });
    render(<TodoDock />);
    // 头部只计 1 条 active(p1);d1 不再并入头部计数。
    expect(screen.getByText("To Do · 1")).toBeInTheDocument();
    // done 折叠区仍在,自显计数。
    expect(screen.getByTestId("todo-done-section")).toBeInTheDocument();
  });
});
