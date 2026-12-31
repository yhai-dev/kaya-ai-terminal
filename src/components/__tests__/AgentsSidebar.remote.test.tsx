// AgentsSidebar 远程实例呈现(2026-10-16,跨机协同 Task 12):
// 远程卡片 = 本地卡片 + 设备名徽标;点击选择远程 Agent 并绑定 Chat,
// 不切本地 tab;独立入口按需读屏,不自动发起汇报回合。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useStore } from "../../lib/store";
import { invokeMock } from "../../test/setup";

vi.mock("../../lib/cwdUtil", async () => {
  const actual = await vi.importActual<typeof import("../../lib/cwdUtil")>("../../lib/cwdUtil");
  return { ...actual, resolveHome: vi.fn().mockResolvedValue("/Users/example") };
});

// activate 只负责选择远程 Agent 并绑定 Chat,不切换本地 PTY;mock 用于核验该边界。
vi.mock("../../lib/agentActivation", () => ({
  activateAgentFromSidebar: vi.fn(),
}));

import {
  applyInteractionEvent,
  removeRunningAgent,
  __resetRunningAgentsForTests,
} from "../../lib/runningAgents";
import { activateAgentFromSidebar } from "../../lib/agentActivation";
import { AgentsSidebar } from "../AgentsSidebar";
import { __resetPeerSyncForTests, __seedPeerDeviceForTest } from "../../lib/peerSync";

const ORIGIN = { deviceId: "dev-b", deviceName: "公司 PC" };
const REMOTE_PANE = "remote:dev-b:t1";

function seedRemote(meta?: { cwd?: string; project?: string }): void {
  applyInteractionEvent(
    { kind: "agent_appeared", tab_id: REMOTE_PANE, agent_id: "kimi-code", excerpt: "", options: [] },
    ORIGIN,
  );
  applyInteractionEvent(
    { kind: "busy", tab_id: REMOTE_PANE, agent_id: "kimi-code", excerpt: "对端正在写测试", options: [] },
    ORIGIN,
    meta,
  );
}

describe("AgentsSidebar 远程卡片(跨机协同 Task 12)", () => {
  beforeEach(() => {
    __resetRunningAgentsForTests();
    __resetPeerSyncForTests();
    vi.mocked(activateAgentFromSidebar).mockClear();
    useStore.setState({ agentsSidebarOpen: true, codingMode: true, agentTarget: null });
    useStore.getState().setTerminalTabs([]);
  });

  it("远程卡片带设备名徽标;本地卡片不带", () => {
    seedRemote();
    render(<AgentsSidebar />);
    const card = screen.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`);
    // 实例 ID 前缀:agent_appeared 不带 display_name,首个 snapshot 到达前
    // 用裸 agentId 兜底(runningAgents.upgradedInstanceId 语义)。
    expect(card).toHaveTextContent("kimi-code #1");
    expect(screen.getByTestId(`agents-card-device-${REMOTE_PANE}`)).toHaveTextContent("公司 PC");
    // 远程 pane 的行只认 peer 帧字段(2026-10-17):帧未携带时整行不渲染,
    // 不回落到本地 store 寻址(远程 pane 不在本地 tabs)。
    expect(screen.queryByTestId(`agents-card-cwd-${REMOTE_PANE}`)).toBeNull();
    expect(screen.queryByTestId(`agents-card-project-${REMOTE_PANE}`)).toBeNull();
  });

  it("peer 帧带 cwd/project 时远程卡片渲染目录行与只读项目标签(2026-10-17)", () => {
    seedRemote({ cwd: "/Users/example/projects/demo-app", project: "文档站" });
    render(<AgentsSidebar />);
    const project = screen.getByTestId(`agents-card-project-${REMOTE_PANE}`);
    expect(project).toHaveTextContent("文档站");
    // 只读:不渲染本地的 ✎ 编辑按钮 / 输入态。
    expect(
      screen.queryByTestId(`agents-card-project-edit-${REMOTE_PANE}`),
    ).toBeNull();
    const cwd = screen.getByTestId(`agents-card-cwd-${REMOTE_PANE}`);
    // home 折叠 + 目录基名加粗(与本地 cwd 行同一渲染管线)。
    expect(cwd).toHaveTextContent("demo-app");
  });

  it("点击远程卡片与本机共用选择入口，独立输出按钮展示远端详情", async () => {
    seedRemote({ cwd: "/Users/x/proj", project: "文档站" });
    applyInteractionEvent(
      {
        kind: "status_update", tab_id: REMOTE_PANE, agent_id: "kimi-code", excerpt: "", options: [],
        status: { model: "K3", context_pct: 42 },
      },
      ORIGIN,
    );
    render(<AgentsSidebar />);
    await userEvent.click(screen.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`));
    expect(activateAgentFromSidebar).toHaveBeenCalledWith(REMOTE_PANE);
    expect(screen.queryByTestId("agents-remote-view")).toBeNull();
    await userEvent.click(screen.getByTestId(`agents-remote-output-open-${REMOTE_PANE}`));
    const view = screen.getByTestId("agents-remote-view");
    expect(view).toHaveTextContent("公司 PC");
    expect(view).toHaveTextContent("kimi-code #1");
    expect(view).toHaveTextContent("对端正在写测试");
    // 状态行:模型 + context 段。
    expect(view).toHaveTextContent("K3");
    expect(view).toHaveTextContent("42%");
    // 项目标签 / cwd 行(2026-10-17):与卡片列表同源字段。
    expect(screen.getByTestId(`agents-card-project-${REMOTE_PANE}`)).toHaveTextContent("文档站");
    expect(screen.getByTestId(`agents-card-cwd-${REMOTE_PANE}`)).toHaveTextContent("proj");
    // 不切本地 tab、不写绑定。
    expect(useStore.getState().agentTarget).toBeNull();
    // 返回列表。
    await userEvent.click(screen.getByTestId("agents-remote-back"));
    expect(screen.queryByTestId("agents-remote-view")).toBeNull();
    expect(screen.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`)).toBeInTheDocument();
  });

  it("远程实例消失(设备 bye 摘除):远程视图显示「已退出/离线」占位", async () => {
    seedRemote();
    render(<AgentsSidebar />);
    await userEvent.click(screen.getByTestId(`agents-remote-output-open-${REMOTE_PANE}`));
    expect(screen.getByTestId("agents-remote-view")).toBeInTheDocument();
    act(() => removeRunningAgent(REMOTE_PANE));
    expect(screen.getByTestId("agents-remote-view")).toHaveTextContent(/已退出|离线/);
    await userEvent.click(screen.getByTestId("agents-remote-back"));
    expect(screen.getByText(/暂无运行中/)).toBeInTheDocument();
  });

  it("本地和远程 waiting 只打开统一待处理入口，远程未就绪仍显示说明", async () => {
    // 直接经 applyInteractionEvent 注入带 options 的远程 waiting(绕过
    // peerSync 的 options: [] 兜底 —— 组件守卫不能再只依赖上游恒传空)。
    applyInteractionEvent(
      {
        kind: "waiting", tab_id: REMOTE_PANE, agent_id: "kimi-code",
        excerpt: "等你确认", options: [{ key: "1", label: "是" }],
      },
      ORIGIN,
    );
    // 本地对照组:同形态 waiting + options,按钮必须渲染。
    // 本地事件有 pane 存在性守卫(runningAgents 复审 round-3 N1),先把
    // pane 种进 store(照 AgentsSidebar.test.tsx 的 seed 形态)。
    useStore.getState().setTerminalTabs([
      {
        id: "tab_p1",
        layout: { kind: "leaf" as const, paneId: "p1" },
        panes: {
          p1: { id: "p1", sessionId: "", title: "p1", cwd: "~", hasForeground: false, status: "alive" as const, createdAt: 1 },
        },
        activePaneId: "p1",
        createdAt: 1,
      },
    ]);
    applyInteractionEvent({
      kind: "waiting", tab_id: "p1", agent_id: "kimi-code",
      excerpt: "等你确认", options: [{ key: "1", label: "是" }],
    });
    const onOpenPending = vi.fn();
    render(<AgentsSidebar onOpenPending={onOpenPending} />);
    invokeMock.mockClear();
    expect(
      screen.queryByTestId(`agents-sidebar-answer-${REMOTE_PANE}-1`),
    ).toBeNull();
    expect(screen.queryByTestId("agents-sidebar-answer-p1-1")).toBeNull();
    expect(screen.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`)).toHaveTextContent(/离线|升级|未就绪/);
    await userEvent.click(screen.getByTestId("agents-sidebar-pending-p1"));
    expect(onOpenPending).toHaveBeenCalledWith("p1");
    await userEvent.click(screen.getByTestId(`agents-sidebar-pending-${REMOTE_PANE}`));
    expect(onOpenPending).toHaveBeenLastCalledWith(REMOTE_PANE);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "interaction_answer" || cmd === "peer_agent_answer")).toBe(false);
  });

  it("hello 晚于等待帧到达时去掉未就绪说明，但不另造应答入口", () => {
    applyInteractionEvent({ kind: "waiting", tab_id: REMOTE_PANE, agent_id: "kimi-code", excerpt: "允许？", options: [{ key: "1", label: "允许" }] }, ORIGIN,
      { generation: "123:456", waitingToken: "ticket", accessMode: "control" });
    render(<AgentsSidebar onOpenPending={vi.fn()} />);
    const card = screen.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`);
    expect(card).toHaveTextContent(/离线|升级|未就绪/);
    expect(screen.queryByTestId(`agents-sidebar-answer-${REMOTE_PANE}-1`)).toBeNull();
    act(() => __seedPeerDeviceForTest({
      device_id: "dev-b",
      device_name: "公司 PC",
      online: true,
      protocol_v: 2,
      incompatible_version: false,
      last_seen_ms: 1,
    }));
    expect(card).not.toHaveTextContent(/离线|升级|未就绪/);
    expect(screen.getByTestId(`agents-sidebar-pending-${REMOTE_PANE}`)).toBeInTheDocument();
    expect(screen.queryByTestId(`agents-sidebar-answer-${REMOTE_PANE}-1`)).toBeNull();
  });

  it("查看输出后同 pane 换代不把旧正文显示在新实例下，且支持 screen 与 report", async () => {
    __seedPeerDeviceForTest({
      device_id: "dev-b",
      device_name: "公司 PC",
      online: true,
      protocol_v: 2,
      incompatible_version: false,
      last_seen_ms: 1,
    });
    seedRemote();
    const update = (generation: string) => applyInteractionEvent({ kind: "busy", tab_id: REMOTE_PANE, agent_id: "kimi-code", excerpt: "工作中", options: [] }, ORIGIN, { generation });
    update("123:456");
    invokeMock.mockResolvedValue({ text: "old instance output", truncated: false });
    render(<AgentsSidebar />);
    await userEvent.click(screen.getByTestId(`agents-remote-output-open-${REMOTE_PANE}`));
    await userEvent.click(screen.getByTestId("agents-remote-read-output"));
    expect(await screen.findByTestId("agents-remote-output")).toHaveTextContent("old instance output");
    await userEvent.click(screen.getByTestId("agents-remote-read-report"));
    expect(invokeMock).toHaveBeenLastCalledWith("peer_agent_read", {
      deviceId: "dev-b",
      paneId: "t1",
      agentId: "kimi-code",
      generation: "123:456",
      mode: "report",
    });
    act(() => update("124:789"));
    expect(screen.queryByTestId("agents-remote-output")).toBeNull();
  });

  it("codingMode=false 时依然显示远程卡片，且 observe 模式显示只读标记", () => {
    useStore.setState({ codingMode: false });
    applyInteractionEvent(
      { kind: "busy", tab_id: REMOTE_PANE, agent_id: "kimi-code", excerpt: "只读观察中", options: [] },
      ORIGIN,
      { generation: "g1", accessMode: "observe" },
    );
    render(<AgentsSidebar />);
    const card = screen.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`);
    expect(card).toBeInTheDocument();
    expect(screen.getByTestId(`agents-card-observe-${REMOTE_PANE}`)).toBeInTheDocument();
  });
});
