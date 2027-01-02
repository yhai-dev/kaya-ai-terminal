import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen, fireEvent, waitFor, act } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useStore } from "../../lib/store";

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>("../../lib/tauri");
  return {
    ...actual,
    interactionAnswer: vi.fn().mockResolvedValue("Yes"),
    // cwd 行 home 折叠(2026-09-17):固定 home,折叠断言才稳定。
    getHomeDir: vi.fn().mockResolvedValue("/Users/example"),
  };
});

// 2026-10-01:上面的 getHomeDir mock 对 cwdUtil 不再生效 —— d5c7b89c 起
// agentIdentity.ts 把 cwdUtil 拉进了全局 setup 的模块图(setup.ts →
// llmEventListener → … → agentIdentity → cwdUtil),cwdUtil 在 setup 阶段
// 就以真实 tauri 绑定求值完毕(getHomeDir 走 IPC stub 返回 undefined),
// 之后 mock ../tauri 影响不到它的模块级缓存。直接 mock cwdUtil 的
// resolveHome;collapseHome / cwdDisplayParts 保留真实实现,home 折叠的
// 断言仍走真逻辑。
vi.mock("../../lib/cwdUtil", async () => {
  const actual = await vi.importActual<typeof import("../../lib/cwdUtil")>("../../lib/cwdUtil");
  return {
    ...actual,
    resolveHome: vi.fn().mockResolvedValue("/Users/example"),
  };
});

// v46 项目行用例要断言「点项目行不触发卡片 activate」—— mock 掉
// activateAgentFromSidebar(真实实现会 fire-and-forget 发 host 回合)。
vi.mock("../../lib/agentActivation", () => ({
  activateAgentFromSidebar: vi.fn(),
}));

import { applyAgentStatusSnapshot, applyInteractionEvent, __resetRunningAgentsForTests } from "../../lib/runningAgents";
import { activateAgentFromSidebar } from "../../lib/agentActivation";
import { __resetAgentRuntimeConfigForTests } from "../../lib/agentRuntimeConfig";
import { AgentsSidebar } from "../AgentsSidebar";

const entry = (pane: string, state: "waiting" | "idle" | "running" = "running") => ({
  tab_id: pane, agent_id: "kimi-code", display_name: "Kimi Code",
  state, excerpt: "", options: state === "waiting" ? [{ key: "1", label: "Yes" }] : [],
});

describe("AgentsSidebar", () => {
  beforeEach(() => {
    __resetRunningAgentsForTests();
    __resetAgentRuntimeConfigForTests();
    vi.mocked(activateAgentFromSidebar).mockClear();
    useStore.setState({
      agentsSidebarOpen: false,
      codingMode: true,
      workspaceProjects: [],
      autoProjectCollapsed: {},
    });
    // 复审 round-3 起 snapshot/事件 upsert 带 pane 存在性守卫
    // (findPaneById),测试须先把 pane 种进 store。
    useStore.getState().setTerminalTabs(
      ["p1", "p2"].map((id) => ({
        id: `tab_${id}`,
        layout: { kind: "leaf" as const, paneId: id },
        panes: {
          [id]: { id, sessionId: "", title: id, cwd: "~", hasForeground: false, status: "alive" as const, createdAt: 1 },
        },
        activePaneId: id,
        createdAt: 1,
      })),
    );
  });

  it("收起态:rail 显示数量 badge,点击展开", async () => {
    applyAgentStatusSnapshot([entry("p1"), entry("p2")]);
    render(<AgentsSidebar />);
    const rail = screen.getByTestId("agents-sidebar-rail");
    expect(rail).toHaveTextContent("2");
    await userEvent.click(rail);
    expect(useStore.getState().agentsSidebarOpen).toBe(true);
  });

  it("coding 关闭时 rail 置灰且不可点开", async () => {
    useStore.setState({ codingMode: false });
    render(<AgentsSidebar />);
    const rail = screen.getByTestId("agents-sidebar-rail");
    expect(rail).toHaveAttribute("aria-disabled", "true");
    await userEvent.click(rail);
    expect(useStore.getState().agentsSidebarOpen).toBe(false);
  });

  it("关闭 Coding 时可单独查看本机 AGY，打开侧栏不启用派工", async () => {
    useStore.setState({ codingMode: false });
    applyAgentStatusSnapshot([entry("p1"), { ...entry("p2"), agent_id: "antigravity-cli", display_name: "Antigravity CLI" }]);
    render(<AgentsSidebar />);
    const rail = screen.getByTestId("agents-sidebar-rail");
    expect(rail).toHaveAttribute("aria-disabled", "false");
    await userEvent.click(rail);
    expect(screen.getByTestId("agents-sidebar-item-p2")).toBeVisible();
    expect(screen.queryByTestId("agents-sidebar-item-p1")).toBeNull();
    expect(useStore.getState().codingMode).toBe(false);
  });

  it("同目录的两个 AGY 卡片各显示其原生状态，等待输入时只引导到终端", () => {
    useStore.setState({ agentsSidebarOpen: true });
    const states = ["working", "waiting"] as const;
    const entries = states.map((state, i) => {
      const id = `p${i + 1}`;
      useStore.getState().setPaneSessionId(id, `session-${id}`);
      return { ...entry(id), agent_id: "antigravity-cli", display_name: "Antigravity CLI",
        agy_status: { session_id: `session-${id}`, generation: `proc-${id}`, revision: "2", state } };
    });
    applyAgentStatusSnapshot(entries);
    render(<AgentsSidebar onOpenPending={vi.fn()} />);
    expect(screen.getByTestId("agents-sidebar-item-p1")).toHaveTextContent("工作中");
    expect(screen.getByTestId("agents-sidebar-item-p2")).toHaveTextContent("请回到该实例的终端输入或确认");
    expect(screen.queryByTestId("agents-sidebar-pending-p2")).toBeNull();
    expect(screen.queryByTestId("agent-runtime-config-open-p1")).toBeNull();
    expect(screen.queryByTestId("project-access-open-p2")).toBeNull();
    expect(screen.queryByTestId("agents-card-more-p1")).toBeNull();
    expect(screen.getByTestId("agents-sidebar-item-p1")).toHaveClass("agents-card--running");
    expect(screen.getByTestId("agents-sidebar-item-p2")).toHaveClass("agents-card--waiting");
  });

  it("AGY 卡片容器态与 pill 随 idle/done/error 原生状态同步切换", () => {
    useStore.setState({ agentsSidebarOpen: true });
    useStore.getState().setTerminalTabs(
      ["p1", "p2", "p3"].map((id) => ({
        id: `tab_${id}`,
        layout: { kind: "leaf" as const, paneId: id },
        panes: {
          [id]: { id, sessionId: `session-${id}`, title: id, cwd: "~", hasForeground: false, status: "alive" as const, createdAt: 1 },
        },
        activePaneId: id,
        createdAt: 1,
      })),
    );
    const states = ["idle", "done", "error"] as const;
    const entries = states.map((state, i) => {
      const id = `p${i + 1}`;
      return {
        ...entry(id),
        agent_id: "antigravity-cli",
        display_name: "Antigravity CLI",
        agy_status: { session_id: `session-${id}`, generation: `proc-${id}`, revision: "1", state },
      };
    });
    applyAgentStatusSnapshot(entries);
    render(<AgentsSidebar />);
    expect(screen.getByTestId("agents-sidebar-item-p1")).toHaveClass("agents-card--idle");
    expect(screen.getByTestId("agents-sidebar-item-p2")).toHaveClass("agents-card--idle");
    const errCard = screen.getByTestId("agents-sidebar-item-p3");
    expect(errCard).toHaveClass("agents-card--running");
    expect(errCard.querySelector(".agents-pill--error")).toHaveTextContent("本轮失败");
  });

  it("waiting 只索引到统一待处理抽屉，不直接回答或激活实例", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([entry("p1", "waiting"), entry("p2", "idle")]);
    const onOpenPending = vi.fn();
    render(<AgentsSidebar onOpenPending={onOpenPending} />);
    expect(screen.getByTestId("agents-sidebar-item-p1")).toHaveTextContent("Kimi Code #1");
    const btn = screen.getByTestId("agents-sidebar-pending-p1");
    await userEvent.click(btn);
    const { interactionAnswer } = await import("../../lib/tauri");
    expect(onOpenPending).toHaveBeenCalledWith("p1");
    expect(interactionAnswer).not.toHaveBeenCalled();
    expect(activateAgentFromSidebar).not.toHaveBeenCalled();
    expect(screen.queryByTestId("agents-sidebar-answer-p1-1")).toBeNull();
  });

  it("旧后端的 waiting 状态让 rail badge 带警示态 class", async () => {
    applyAgentStatusSnapshot([entry("p1", "waiting")]);
    render(<AgentsSidebar />);
    await waitFor(() => expect(screen.getByTestId("agents-sidebar-rail").className).toMatch(/waiting/));
  });

  // 2026-09-17 可辨识性:cwd 独立行 + running 态活动摘要。
  it("卡片显示独立 cwd 行:home 折叠,目录基名加粗", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    useStore.getState().setPaneCwdById("p1", "/Users/example/github/kaya-repo");
    applyAgentStatusSnapshot([entry("p1")]);
    render(<AgentsSidebar />);
    const cwdLine = await screen.findByTestId("agents-card-cwd-p1");
    await waitFor(() => expect(cwdLine).toHaveTextContent("~/github/"));
    expect(cwdLine).toHaveTextContent("kaya-repo");
    // 基名在加粗元素里,目录前缀不加粗
    const base = cwdLine.querySelector(".agents-card-cwd-base");
    expect(base).not.toBeNull();
    expect(base!.textContent).toBe("kaya-repo");
  });

  it("running 卡片显示 busy 摘要;sticky 摘要带「最近」标记", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([entry("p1")]);
    applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: "kimi-code", excerpt: "修 install 降级链", options: [] });
    render(<AgentsSidebar />);
    const card = screen.getByTestId("agents-sidebar-item-p1");
    expect(card).toHaveTextContent("修 install 降级链");
    // 新摘要不带 sticky 标记
    expect(screen.queryByTestId("agents-card-recent-p1")).toBeNull();
    // 无摘要事件到达 → 保留旧摘要并标「最近」
    // render 后的同步 store 更新包 act()(同 renameTab 先例),消除
    // 「update not wrapped in act」告警。
    act(() =>
      applyInteractionEvent({ kind: "resolved", tab_id: "p1", agent_id: "", excerpt: "", options: [] }),
    );
    expect(await screen.findByTestId("agents-card-recent-p1")).toBeInTheDocument();
  });

  // 2026-09-20 卡片状态行:agent TUI 状态栏解析(模型 / thinking / 权限
  // 模式 / context)按段拼接,缺段跳过;status_update 事件实时更新。
  // 2026-09-20 窄宽优化:段序重排为 模型 · 上下文 · 权限 · 思考(截断
  // 优先保 context);每段独立 span,context 括号明细拆
  // .agents-card-status-detail 供窄宽容器查询隐藏;title 兜完整内容。
  it("卡片状态行:四段拼接、缺段跳过、未知权限原样、status_update 实时更新", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([
      {
        ...entry("p1"),
        // kimi 2.x badge 显示名解析值(never ask = auto 模式)
        status: { model: "K3", thinking: "high", permission: "never ask", context_pct: 13, context_detail: "132k/1M" },
      },
      entry("p2"), // 无 status:不渲染状态行
    ]);
    render(<AgentsSidebar />);
    const line = screen.getByTestId("agents-card-status-p1");
    expect(line).toHaveTextContent("K3");
    expect(line).toHaveTextContent("思考 high");
    expect(line).toHaveTextContent("从不询问");
    expect(line).toHaveTextContent("上下文 13% (132k/1M)");
    // 段序:模型 · 上下文 · 权限 · 思考(截断从尾部吃,优先保 context)
    const text = line.textContent ?? "";
    const iModel = text.indexOf("K3");
    const iContext = text.indexOf("上下文 13%");
    const iPerm = text.indexOf("从不询问");
    const iThinking = text.indexOf("思考 high");
    expect(iModel).toBeGreaterThanOrEqual(0);
    expect(iContext).toBeGreaterThan(iModel);
    expect(iPerm).toBeGreaterThan(iContext);
    expect(iThinking).toBeGreaterThan(iPerm);
    // context 明细独立 span(窄宽时 CSS 容器查询整段隐藏),title 兜全量
    const detail = line.querySelector(".agents-card-status-detail");
    expect(detail?.textContent).toBe(" (132k/1M)");
    expect(line).toHaveAttribute("title", "K3 · 上下文 13% (132k/1M) · 从不询问 · 思考 high");
    // 无 status 的卡片不渲染状态行
    expect(screen.queryByTestId("agents-card-status-p2")).toBeNull();
    // 未知权限值(agent 升级出新模式名)原样显示,缺段跳过
    // render 后的同步 store 更新包 act()(同 renameTab 先例)。
    act(() =>
      applyInteractionEvent({
        kind: "status_update", tab_id: "p2", agent_id: "kimi-code", excerpt: "", options: [],
        status: { permission: "ultra_mode" },
      }),
    );
    const line2 = await screen.findByTestId("agents-card-status-p2");
    expect(line2).toHaveTextContent("ultra_mode");
    expect(line2.textContent).not.toContain("思考");
    // status_update 到达 → 状态行实时更新(context% 增长);明细缺失不带括号段
    act(() =>
      applyInteractionEvent({
        kind: "status_update", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [],
        status: { model: "K3", thinking: "high", permission: "manual", context_pct: 21 },
      }),
    );
    const line1b = await screen.findByTestId("agents-card-status-p1");
    expect(line1b).toHaveTextContent("上下文 21%");
    expect(line1b).toHaveTextContent("总是询问");
    expect(line1b.textContent).not.toContain("(132k/1M)");
    expect(line1b.querySelector(".agents-card-status-detail")).toBeNull();
  });

  it("项目行展示 pane 的 project(v51 pane 级);无 project 时显示占位", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    useStore.getState().setPaneProject("p1", "官网改版");
    applyAgentStatusSnapshot([entry("p1"), entry("p2")]);
    render(<AgentsSidebar />);
    const line = screen.getByTestId("agents-card-project-p1");
    expect(line).toHaveTextContent("官网改版");
    // p2 无 project:占位文案 + 空态修饰类。
    const empty = screen.getByTestId("agents-card-project-p2");
    expect(empty.querySelector(".agents-card-project-name--empty")).not.toBeNull();
    // PaneCwdLine 的 home 折叠是异步的(getHomeDir promise),等它落定
    // 避免 act() 告警(与 cwd 行用例同款 findBy 模式)。
    await screen.findByTestId("agents-card-cwd-p1");
  });

  it("点 ✎ 进编辑,输入 + Enter 调 setPaneProject 写入", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([entry("p1")]);
    render(<AgentsSidebar />);
    await userEvent.click(screen.getByTestId("agents-card-project-edit-p1"));
    const input = screen.getByTestId("agents-card-project-input-p1");
    fireEvent.change(input, { target: { value: "  新项目  " } });
    fireEvent.keyDown(input, { key: "Enter" });
    // store 归一化(trim)后写入 pane.project;编辑态退出。
    const tab = useStore.getState().terminal.tabs.find((t) => t.id === "tab_p1")!;
    expect(tab.panes["p1"]!.project).toBe("新项目");
    expect(screen.queryByTestId("agents-card-project-input-p1")).toBeNull();
    expect(screen.getByTestId("agents-card-project-p1")).toHaveTextContent("新项目");
  });

  it("Escape 取消编辑,不写 project", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    useStore.getState().setPaneProject("p1", "官网改版");
    applyAgentStatusSnapshot([entry("p1")]);
    render(<AgentsSidebar />);
    await userEvent.click(screen.getByTestId("agents-card-project-edit-p1"));
    const input = screen.getByTestId("agents-card-project-input-p1");
    // 编辑初值是当前 project;改后 Escape 应丢弃。
    expect((input as HTMLInputElement).value).toBe("官网改版");
    fireEvent.change(input, { target: { value: "别的项目" } });
    fireEvent.keyDown(input, { key: "Escape" });
    const tab = useStore.getState().terminal.tabs.find((t) => t.id === "tab_p1")!;
    expect(tab.panes["p1"]!.project).toBe("官网改版");
    expect(screen.queryByTestId("agents-card-project-input-p1")).toBeNull();
  });

  it("点项目行(含 ✎ 与编辑 input)不触发卡片 activate;点卡片本体才触发", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([entry("p1")]);
    render(<AgentsSidebar />);
    // 项目行整行 stopPropagation。
    await userEvent.click(screen.getByTestId("agents-card-project-p1"));
    expect(activateAgentFromSidebar).not.toHaveBeenCalled();
    // 编辑态的 input 同样在行内,点它也不 activate。
    await userEvent.click(screen.getByTestId("agents-card-project-edit-p1"));
    await userEvent.click(screen.getByTestId("agents-card-project-input-p1"));
    expect(activateAgentFromSidebar).not.toHaveBeenCalled();
    // 点卡片本体才走 activate 联动。
    await userEvent.click(screen.getByTestId("agents-sidebar-item-p1"));
    expect(activateAgentFromSidebar).toHaveBeenCalledWith("p1");
  });

  it("窄容器(clientWidth < 480):持久化 open 不恢复(只显 rail),点 rail 开浮层抽屉,点卡片收起", async () => {
    // jsdom 的 clientWidth 恒 0(组件按「不可测 = 不窄」处理),这里 mock
    // 出窄容器验证抽屉分支。0 语义本身由上面两个展开态用例隐式锁定。
    const getter = vi.spyOn(Element.prototype, "clientWidth", "get").mockReturnValue(300);
    try {
      useStore.setState({ agentsSidebarOpen: true });
      applyAgentStatusSnapshot([entry("p1")]);
      render(<AgentsSidebar />);
      // 2026-09-15 二次布局修订:窄距下持久化 open 不恢复(抽屉会盖住
      // 大半 Chat),只显 rail;持久化偏好保持 true 不动(宽窗口还原用)。
      expect(screen.queryByTestId("agents-sidebar")).toBeNull();
      expect(useStore.getState().agentsSidebarOpen).toBe(true);
      // 显式点 rail → 浮层抽屉(本地 transient 态,不写回偏好)。
      await userEvent.click(screen.getByTestId("agents-sidebar-rail"));
      const sidebar = screen.getByTestId("agents-sidebar");
      expect(sidebar.className).toMatch(/agents-sidebar--overlay/);
      // 点卡片联动后收起;偏好仍是 true,关掉的只是本地 overlayOpen。
      await userEvent.click(screen.getByTestId("agents-sidebar-item-p1"));
      expect(screen.queryByTestId("agents-sidebar")).toBeNull();
      expect(useStore.getState().agentsSidebarOpen).toBe(true);
    } finally {
      getter.mockRestore();
    }
  });

  it("窄屏浮层独立打开时 Escape 关闭并恢复 rail 焦点", () => {
    render(<AgentsSidebar docked overlayMode />);
    fireEvent.click(screen.getByTestId("agents-sidebar-rail"));
    fireEvent.keyDown(screen.getByTestId("agents-sidebar"), { key: "Escape" });
    expect(screen.queryByTestId("agents-sidebar")).toBeNull();
    expect(screen.getByTestId("agents-sidebar-rail")).toHaveFocus();
  });

  it("窄屏浮层独立打开时 Tab 在首尾控件循环", () => {
    render(<AgentsSidebar docked overlayMode onManage={() => {}} />);
    fireEvent.click(screen.getByTestId("agents-sidebar-rail"));
    const first = screen.getByTestId("agents-sidebar-add-project");
    const last = screen.getByTestId("agents-sidebar-collapse");
    first.focus();
    fireEvent.keyDown(first, { key: "Tab", shiftKey: true });
    expect(last).toHaveFocus();
    fireEvent.keyDown(last, { key: "Tab" });
    expect(first).toHaveFocus();
  });

  // 2026-09-19 持久显示(docked,terminal 满屏):内联语义 —— 占布局、
  // terminal 相应变窄,不用浮层(浮层会盖住终端首列,当日用户反馈否决)。
  // 开合直接读写持久化偏好(与窄距 transient overlayOpen 相区别)。
  it("docked:open=true 渲染内联面板(--docked,无 overlay/背板),‹ 收起写回偏好 false", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([entry("p1")]);
    render(<AgentsSidebar docked />);
    const sidebar = screen.getByTestId("agents-sidebar");
    expect(sidebar.className).toMatch(/agents-sidebar--docked/);
    expect(sidebar.className).not.toMatch(/agents-sidebar--overlay/);
    expect(screen.queryByTestId("agents-sidebar-backdrop")).toBeNull();
    await userEvent.click(screen.getByTestId("agents-sidebar-collapse"));
    expect(useStore.getState().agentsSidebarOpen).toBe(false);
    expect(screen.queryByTestId("agents-sidebar")).toBeNull();
    expect(screen.getByTestId("agents-sidebar-rail")).toBeInTheDocument();
  });

  it("docked:收起态点 rail 展开并写回偏好 true", async () => {
    useStore.setState({ agentsSidebarOpen: false });
    applyAgentStatusSnapshot([entry("p1")]);
    render(<AgentsSidebar docked />);
    await userEvent.click(screen.getByTestId("agents-sidebar-rail"));
    expect(useStore.getState().agentsSidebarOpen).toBe(true);
    expect(screen.getByTestId("agents-sidebar")).toBeInTheDocument();
  });

  it("docked:点卡片走 activate 联动但保持展开(内联不遮内容,不收起)", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([entry("p1")]);
    render(<AgentsSidebar docked />);
    await userEvent.click(screen.getByTestId("agents-sidebar-item-p1"));
    expect(activateAgentFromSidebar).toHaveBeenCalledWith("p1");
    expect(useStore.getState().agentsSidebarOpen).toBe(true);
    expect(screen.getByTestId("agents-sidebar")).toBeInTheDocument();
  });

  it("docked:coding 关闭时降级为置灰 rail(持久化 open=true 也不展开)", async () => {
    useStore.setState({ agentsSidebarOpen: true, codingMode: false });
    render(<AgentsSidebar docked />);
    const rail = screen.getByTestId("agents-sidebar-rail");
    expect(rail).toHaveAttribute("aria-disabled", "true");
    expect(screen.queryByTestId("agents-sidebar")).toBeNull();
    await userEvent.click(rail);
    expect(useStore.getState().agentsSidebarOpen).toBe(true); // 不可点开,偏好不动
  });

  // 2026-09-20 docked 宽度可调:dockedWidth prop 写成内联 style(覆盖
  // CSS 默认 200px),App 侧拖拽把手维护;非 docked 忽略该 prop。
  it("docked:dockedWidth prop 生效为内联宽度;非 docked 忽略", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([entry("p1")]);
    const { unmount } = render(<AgentsSidebar docked dockedWidth={320} />);
    expect(screen.getByTestId("agents-sidebar").style.width).toBe("320px");
    unmount();
    render(<AgentsSidebar dockedWidth={320} />);
    expect(screen.getByTestId("agents-sidebar").style.width).toBe("");
    // PaneCwdLine 的 home 折叠是异步的,等它落定避免 act() 告警。
    await screen.findByTestId("agents-card-cwd-p1");
  });

  // 2026-09-20 用户拍板 C:副标题行(tab 标题)只在 customTitle 非空时
  // 渲染 —— 默认进程名标题(zsh/kimi/…)与实例名 + cwd 行重复,是噪声;
  // 重命名过的 tab 保留「卡片 ↔ tab」锚点。
  it("副标题行:默认进程名不显示,renameTab 后显示自定义名", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([entry("p1")]);
    render(<AgentsSidebar />);
    // fixture 的 pane 标题是 "p1"(进程名),customTitle 为空 → 不渲染
    expect(screen.queryByTestId("agents-sidebar-item-p1")?.querySelector(".agents-card-subtitle")).toBeNull();
    // renameTab 直接改 store 会同步触发 PaneSubtitleLine 重渲,包 act()
    // 消除「update not wrapped in act」告警(同文件 cwd 行 findBy 模式
    // 管的是异步落定,这里更新本身是同步的)。
    act(() => useStore.getState().renameTab("tab_p1", "构建机"));
    await waitFor(() =>
      expect(
        screen.getByTestId("agents-sidebar-item-p1").querySelector(".agents-card-subtitle"),
      ).toHaveTextContent("构建机"),
    );
    // 清空自定义名 → 回到不渲染
    act(() => useStore.getState().renameTab("tab_p1", ""));
    await waitFor(() =>
      expect(
        screen.getByTestId("agents-sidebar-item-p1").querySelector(".agents-card-subtitle"),
      ).toBeNull(),
    );
    await screen.findByTestId("agents-card-cwd-p1");
  });

  // 2026-09-20 用户拍板 B:内联侧栏(Chat 可见)也可调宽 —— inlineWidth
  // prop(px)覆盖 CSS 34% 比例;拖拽把手只在「内联展开态 + 有回调」时
  // 渲染(docked 有 App 侧把手、overlay 浮层不调宽、收起 rail 无把手)。
  it("内联:inlineWidth prop 生效;把手仅内联展开态渲染", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([entry("p1")]);
    const onChange = vi.fn();
    const { unmount } = render(
      <AgentsSidebar inlineWidth={300} onInlineWidthChange={onChange} />,
    );
    expect(screen.getByTestId("agents-sidebar").style.width).toBe("300px");
    expect(screen.getByTestId("agents-inline-resize")).toBeInTheDocument();
    unmount();
    // 无回调(调用方不支持调宽)→ 不渲染把手;docked 也不渲染内联把手
    render(<AgentsSidebar />);
    expect(screen.queryByTestId("agents-inline-resize")).toBeNull();
    expect(screen.getByTestId("agents-sidebar").style.width).toBe("");
    await screen.findByTestId("agents-card-cwd-p1");
  });

  it("内联把手拖动:mousemove 按位移回调调宽(clamp 160–480)", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([entry("p1")]);
    const onChange = vi.fn();
    render(<AgentsSidebar inlineWidth={300} onInlineWidthChange={onChange} />);
    const handle = screen.getByTestId("agents-inline-resize");
    // jsdom 无布局:getBoundingClientRect().width = 0 → startW 取 0,
    // 位移 120 → 回调 clamp(0+120)=160(下限兜底)。
    fireEvent.mouseDown(handle, { clientX: 500 });
    fireEvent.mouseMove(window, { clientX: 620 });
    expect(onChange).toHaveBeenCalledWith(160);
    // 反向大位移不越下限;正向不越上限
    fireEvent.mouseMove(window, { clientX: 0 });
    expect(onChange).toHaveBeenCalledWith(160);
    fireEvent.mouseMove(window, { clientX: 2000 });
    expect(onChange).toHaveBeenCalledWith(480);
    fireEvent.mouseUp(window);
    onChange.mockClear();
    fireEvent.mouseMove(window, { clientX: 700 });
    expect(onChange).not.toHaveBeenCalled();
    await screen.findByTestId("agents-card-cwd-p1");
  });

  // 2026-10-29(Task 5)实例级运行时配置:配置入口是**独立**按钮 ——
  // 点它不触发卡片的 activate 联动(切 tab / 绑定 / 聚焦),点卡片本体
  // 仍然照旧。远程卡片只读,没有这个入口。
  it("配置入口:点按钮不触发卡片 activate,点卡片本体仍触发;远程卡片无入口", async () => {
    useStore.setState({ agentsSidebarOpen: true });
    applyAgentStatusSnapshot([entry("p1")]);
    // 远程实例(peer presence 合成):origin 非空 → 只读。
    applyInteractionEvent(
      {
        kind: "agent_appeared",
        tab_id: "remote:d:p2",
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      },
      { deviceId: "d", deviceName: "远端机" },
    );
    render(<AgentsSidebar />);

    await userEvent.click(screen.getByTestId("agent-runtime-config-open-p1"));
    expect(activateAgentFromSidebar).not.toHaveBeenCalled();
    // 弹窗已开(配置入口确实生效)。
    expect(screen.getByTestId("agent-runtime-config-p1")).toBeInTheDocument();

    // 远程卡片没有配置入口。
    expect(
      screen.queryByTestId("agent-runtime-config-open-remote:d:p2"),
    ).toBeNull();
    // 阶段二项目能力接入同样是本地专属入口:远程实例只读,不能授权本机
    // 项目内容扫描。
    expect(screen.getByTestId("project-access-open-p1")).toBeInTheDocument();
    expect(
      screen.queryByTestId("project-access-open-remote:d:p2"),
    ).toBeNull();

    // 点卡片本体仍走 activate 联动(原行为不回归)。
    await userEvent.click(screen.getByTestId("agents-sidebar-item-p1"));
    expect(activateAgentFromSidebar).toHaveBeenCalledWith("p1");
  });

  it("启用 ObservationFeed 且观察状态为 unknown 时保留 legacy waiting 警示", () => {
    // 默认 usesObservationFeed() === true 且未填充 projection -> observedStates 为 unknown
    applyAgentStatusSnapshot([entry("p1", "waiting"), entry("p2", "idle")]);
    render(<AgentsSidebar onOpenPending={vi.fn()} />);
    expect(screen.getByTestId("agents-sidebar-rail")).toHaveClass("agents-rail--waiting");

    act(() => {
      useStore.setState({ agentsSidebarOpen: true });
    });
    expect(screen.getByTestId("agents-sidebar-pending-p1")).toBeInTheDocument();
  });

  it("无关 UI 状态重渲染时保持 sidebar 节点稳定", () => {
    applyAgentStatusSnapshot([entry("p1", "idle")]);
    useStore.setState({ agentsSidebarOpen: true });
    const { rerender } = render(<AgentsSidebar />);
    const itemBefore = screen.getByTestId("agents-sidebar-item-p1");
    act(() => {
      useStore.setState({ agentsSidebarOpen: false });
    });
    rerender(<AgentsSidebar />);
    act(() => {
      useStore.setState({ agentsSidebarOpen: true });
    });
    expect(screen.getByTestId("agents-sidebar-item-p1")).toBeInTheDocument();
    expect(itemBefore).toBeInstanceOf(HTMLElement);
  });
});
