import { describe, it, expect, beforeEach, vi } from "vitest";
import { useLayoutEffect, useState } from "react";
import { render, screen, fireEvent, act } from "@testing-library/react";
import { AppMenu } from "../AppMenu";
import { useStore } from "../../lib/store";
import { useAuth } from "../../lib/auth";
import type { AppLocation } from "../../lib/appNavigation";
import { AppNavigationContext, useAppNavigationController, type AppNavigationController } from "../AppNavigation";
const stopAgentMock = vi.fn();
vi.mock("../../lib/llm", () => ({ stopAgent: () => stopAgentMock() }));

const refreshCodingWatchesMock = vi.fn();
vi.mock("../../lib/codingMode", () => ({
  refreshCodingWatches: () => refreshCodingWatchesMock(),
  // 2026-08-22 渠道侧总闸同步:AppMenu.tsx 新 import,mock 工厂需一并导出
  syncChannelCodingMode: vi.fn(),
  // 2026-09-17(E35):newChatSession 调 codingMode 的会话级清理,mock 需补导出
  clearCodingModeForNewSession: vi.fn(),
}));

describe("AppMenu", () => {
  const onAction = vi.fn();
  const onToggleFocus = vi.fn();

  beforeEach(() => {
    onAction.mockClear();
    onToggleFocus.mockClear();
    stopAgentMock.mockClear();
    refreshCodingWatchesMock.mockClear();
    useStore.setState({
      tasks: [],
      todoList: [],
      taskPanelOpen: false,
      viewMode: "split",
      codingMode: false,
    });
    // 2026-11-09 起 coding 不再看付费:默认给已登录快照即可
    // (trial active;trial 未过期)。
    useAuth.setState({
      settled: true,
      requestSettingsOpen: false,
      snapshot: {
        user_id: "usr_test",
        provider: "wechat",
        nickname: "test",
        email: null,
        plan: "trial",
        status: "active",
        has_access: true,
        trial_started_at: "2026-07-29T00:00:00Z",
        trial_expires_at: new Date(Date.now() + 86400000 * 5).toISOString(),
        subscription_expires_at: null,
        verified_at: "2026-07-29T12:00:00Z",
      },
    });
  });

  const openMenu = () => {
    render(<AppMenu onAction={onAction} onToggleFocus={onToggleFocus} />);
    fireEvent.click(screen.getByTestId("app-menu-toggle"));
  };

  it("toggle opens and closes the menu", () => {
    render(<AppMenu onAction={onAction} onToggleFocus={onToggleFocus} />);
    expect(screen.queryByTestId("app-menu")).toBeNull();
    fireEvent.click(screen.getByTestId("app-menu-toggle"));
    expect(screen.getByTestId("app-menu")).toBeTruthy();
    fireEvent.click(screen.getByTestId("app-menu-toggle"));
    expect(screen.queryByTestId("app-menu")).toBeNull();
  });

  it("失权后菜单初始聚焦与键盘导航都跳过禁用的新对话项 (D2)", () => {
    useAuth.setState({ snapshot: null, settled: true });
    openMenu();
    const newSession = screen.getByTestId("app-menu-new-session") as HTMLButtonElement;
    expect(newSession).toBeDisabled();
    const enabled = () =>
      screen.getAllByRole("menuitem").filter(
        (item): item is HTMLButtonElement => !(item as HTMLButtonElement).disabled,
      );
    expect(document.activeElement).toBe(enabled()[0]);
    expect(enabled()[0]).toBe(screen.getByTestId("app-menu-focus"));

    fireEvent.keyDown(window, { key: "ArrowDown" });
    expect(document.activeElement).toBe(enabled()[1]);
    fireEvent.keyDown(window, { key: "ArrowUp" });
    expect(document.activeElement).toBe(enabled()[0]);
    fireEvent.keyDown(window, { key: "Home" });
    expect(document.activeElement).toBe(enabled()[0]);
    fireEvent.keyDown(window, { key: "End" });
    expect(document.activeElement).toBe(enabled().at(-1));
    fireEvent.keyDown(window, { key: "Tab" });
    expect(document.activeElement).toBe(enabled()[0]);
    fireEvent.keyDown(window, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(enabled().at(-1));
  });

  it("groups management and records into the app menu without a second tasks entry", () => {
    openMenu();
    const items = screen.getAllByRole("menuitem");
    expect(items).toHaveLength(17);
    expect(screen.getAllByRole("group")).toHaveLength(2);
    expect(screen.getAllByTestId("app-menu-tasks")).toHaveLength(1);
    for (const item of items) {
      expect(item.querySelector(".app-menu-item-icon")).not.toBeNull();
    }
    expect(screen.getByTestId("app-menu-new-session").textContent).toBe("+新对话");
    expect(screen.getByTestId("app-menu-docs").textContent).toBe("📖产品文档");
    expect(screen.getByTestId("app-menu-check-update").textContent).toBe("↻检查更新");
    expect(screen.getByTestId("app-menu-about").textContent).toBe("ⓘ关于");
  });

  it("新对话 item runs newChatSession and closes menu", () => {
    const before = useStore.getState().chatSessionId;
    openMenu();
    fireEvent.click(screen.getByTestId("app-menu-new-session"));
    expect(stopAgentMock).toHaveBeenCalledTimes(1);
    expect(useStore.getState().chatSessionId).not.toBe(before);
    expect(screen.queryByTestId("app-menu")).toBeNull();
  });

  it("任务清单 item toggles taskPanelOpen and closes menu", () => {
    openMenu();
    fireEvent.click(screen.getByTestId("app-menu-tasks"));
    expect(useStore.getState().taskPanelOpen).toBe(true);
    expect(screen.queryByTestId("app-menu")).toBeNull();
  });

  it("任务清单 meta shows task count, hidden when 0", () => {
    openMenu();
    expect(
      screen.getByTestId("app-menu-tasks").querySelector(".app-menu-item-meta"),
    ).toBeNull();
    fireEvent.click(screen.getByTestId("app-menu-backdrop"));
    act(() => {
      useStore.getState().addTasks(["a", "b"]);
    });
    fireEvent.click(screen.getByTestId("app-menu-toggle"));
    expect(
      screen.getByTestId("app-menu-tasks").querySelector(".app-menu-item-meta")
        ?.textContent,
    ).toContain("2");
  });

  it("计数口径:只算 tasks 未归档(todoList 不计入)", async () => {
    await act(async () => {
      useStore.getState().addTasks(["a", "b", "c"]);
      useStore.getState().toggleTaskArchived(useStore.getState().tasks[2]!.id);
      await useStore.getState().addAgentTodo({
        title: "联调", brief: "b", target: { agentId: "kimi-code" },
      });
    });
    openMenu();
    expect(
      screen.getByTestId("app-menu-tasks").querySelector(".app-menu-item-meta")
        ?.textContent,
    ).toContain("2");
  });

  it("聚焦 item label follows viewMode and calls onToggleFocus", () => {
    openMenu();
    expect(screen.getByTestId("app-menu-focus").textContent).toBe("⛶聚焦");
    fireEvent.click(screen.getByTestId("app-menu-focus"));
    expect(onToggleFocus).toHaveBeenCalledTimes(1);

    act(() => {
      useStore.setState({ viewMode: "chat-focused" });
    });
    fireEvent.click(screen.getByTestId("app-menu-toggle"));
    expect(screen.getByTestId("app-menu-focus").textContent).toBe("⛶退出聚焦");
  });

  it("settings/shortcuts/agents/check_update/about/docs route to onAction", () => {
    openMenu();
    const cases = [
      ["app-menu-settings", "settings"],
      ["app-menu-shortcuts", "shortcuts"],
      ["app-menu-agents", "agents"],
      ["app-menu-check-update", "check_update"],
      ["app-menu-about", "about"],
      ["app-menu-docs", "docs"],
    ] as const;
    for (const [testid, id] of cases) {
      fireEvent.click(screen.getByTestId(testid));
      expect(onAction).toHaveBeenLastCalledWith(id);
      // 每项点击后菜单关闭,重新打开再点下一项
      fireEvent.click(screen.getByTestId("app-menu-toggle"));
    }
    expect(onAction).toHaveBeenCalledTimes(6);
  });

  it("coding 模式 item 翻转 store.codingMode,开启时触发 waiting_now 回填", () => {
    openMenu();
    // 默认关:无 ✓ meta
    expect(
      screen.getByTestId("app-menu-coding-mode").querySelector(".app-menu-item-meta"),
    ).toBeNull();
    fireEvent.click(screen.getByTestId("app-menu-coding-mode"));
    expect(useStore.getState().codingMode).toBe(true);
    expect(refreshCodingWatchesMock).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("app-menu")).toBeNull();

    // 开启态再点:关闭,不再回填
    fireEvent.click(screen.getByTestId("app-menu-toggle"));
    expect(
      screen.getByTestId("app-menu-coding-mode").querySelector(".app-menu-item-meta")
        ?.textContent,
    ).toBe("✓");
    fireEvent.click(screen.getByTestId("app-menu-coding-mode"));
    expect(useStore.getState().codingMode).toBe(false);
    expect(refreshCodingWatchesMock).toHaveBeenCalledTimes(1);
  });

  // 2026-11-09(BYOK 全功能):coding 不再是付费功能 —— 已登录但订阅
  // 过期(expired)点击开启同样置位,无 🔒 meta、不弹订阅 toast。
  it("coding 模式 item:已登录非付费(expired)点击开启也置位", () => {
    useAuth.setState({
      snapshot: {
        user_id: "usr_test",
        provider: "wechat",
        nickname: "test",
        email: null,
        plan: "monthly",
        status: "expired",
        has_access: true,
        trial_started_at: null,
        trial_expires_at: null,
        subscription_expires_at: new Date(Date.now() - 86400000).toISOString(),
        verified_at: new Date().toISOString(),
      } as never,
    });
    openMenu();
    expect(
      screen.getByTestId("app-menu-coding-mode").querySelector(".app-menu-item-meta"),
    ).toBeNull();
    fireEvent.click(screen.getByTestId("app-menu-coding-mode"));
    expect(useStore.getState().codingMode).toBe(true);
    expect(refreshCodingWatchesMock).toHaveBeenCalledTimes(1);
  });

  it("Escape closes the menu", () => {
    openMenu();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByTestId("app-menu")).toBeNull();
  });

  it("backdrop click closes the menu", () => {
    openMenu();
    fireEvent.click(screen.getByTestId("app-menu-backdrop"));
    expect(screen.queryByTestId("app-menu")).toBeNull();
  });

  it("clicking another topbar control dismisses the menu without stealing its focus", () => {
    render(<>
      <AppMenu onAction={onAction} onToggleFocus={onToggleFocus} />
      <button data-testid="other-topbar-control">Tasks</button>
    </>);
    fireEvent.click(screen.getByTestId("app-menu-toggle"));
    const target = screen.getByTestId("other-topbar-control");
    fireEvent.pointerDown(target);
    target.focus();
    fireEvent.click(target);
    expect(screen.queryByTestId("app-menu")).toBeNull();
    expect(target).toHaveFocus();
  });

  it("opening the menu closes the task panel (mutual exclusion)", () => {
    useStore.setState({ taskPanelOpen: true });
    render(<AppMenu onAction={onAction} onToggleFocus={onToggleFocus} />);
    fireEvent.click(screen.getByTestId("app-menu-toggle"));
    expect(screen.getByTestId("app-menu")).toBeTruthy();
    expect(useStore.getState().taskPanelOpen).toBe(false);
  });

  it("opening the task panel closes the menu (reverse mutual exclusion)", () => {
    openMenu();
    act(() => {
      useStore.setState({ taskPanelOpen: true });
    });
    expect(screen.queryByTestId("app-menu")).toBeNull();
  });

  it("programmatic navigation closes the menu without restoring the old toggle focus", async () => {
    let navigation!: AppNavigationController;
    function Harness() {
      navigation = useAppNavigationController();
      return <AppNavigationContext.Provider value={navigation}>
        <AppMenu onAction={onAction} onToggleFocus={onToggleFocus} />
        <input aria-label="Destination editor" />
      </AppNavigationContext.Provider>;
    }
    render(<Harness />);
    fireEvent.click(screen.getByTestId("app-menu-toggle"));
    await act(async () => { await navigation.navigate({ kind: "settings", page: "models" }); });
    expect(screen.queryByTestId("app-menu")).toBeNull();
    const editor = screen.getByLabelText("Destination editor");
    editor.focus();
    expect(fireEvent.keyDown(editor, { key: "Tab" })).toBe(true);
    expect(editor).toHaveFocus();
  });

  // 2026-11-17 #196 CI 阻塞:菜单项 run() 先关菜单、再异步提交导航,location
  // 的被动 effect 可能一直挂到「下一轮打开菜单之后」才执行。旧实现无条件
  // setOpen(false),会把刚打开的新菜单误关 —— CI 上稳定复现为
  // aria-expanded="false" + Unable to find role "menu"(实测时序:toggleClick
  // open=false 之后 0.1ms 才执行 locEffect,而闭包里的 open 仍是 false)。
  //
  // 2026-11-21 #245:Opener 从 useEffect 移到 useLayoutEffect —— passive
  // flush 之前、layout 阶段就点开菜单。这样 location effect 执行时菜单
  // 一定已打开:若实现退回到「无条件 setOpen(false)」,第一个用例会立刻
  // 红(菜单被关),证明用例确实走到了 location effect,而不是 effect
  // 没执行碰巧通过。
  //
  // 复现不依赖调度器抖动:用受控 navigation 让「location 提交」和「打开菜单」
  // 落在同一批里。React 按树序执行 effect —— Opener 渲染在 AppMenu 之前。
  function controlledMenuHarness(initial: AppLocation) {
    const navigate = vi.fn(async () => true);
    let setLocation!: (next: AppLocation) => void;
    let setArmed!: (value: boolean) => void;
    function Opener() {
      const [armed, setArmedState] = useState(false);
      setArmed = setArmedState;
      useLayoutEffect(() => {
        if (armed) screen.getByTestId("app-menu-toggle").click();
      }, [armed]);
      return null;
    }
    function Harness() {
      const [location, setLoc] = useState<AppLocation>(initial);
      setLocation = setLoc;
      const navigation = { location, navigate } as unknown as AppNavigationController;
      return <AppNavigationContext.Provider value={navigation}>
        <Opener />
        <AppMenu onAction={onAction} onToggleFocus={onToggleFocus} />
      </AppNavigationContext.Provider>;
    }
    render(<Harness />);
    return { navigate, setLocation, setArmed };
  }

  it("上一轮导航迟到的 location effect 不得关闭随后新打开的菜单", () => {
    const menu = controlledMenuHarness({ kind: "workspace" });
    act(() => {
      // 同一次提交:location 变成 tool(此渲染里菜单仍是关着的),
      // Opener 同时被武装。
      menu.setLocation({ kind: "tool", page: "usage" });
      menu.setArmed(true);
    });
    // 同批 passive effect:Opener 先打开菜单,AppMenu 的 location effect 后跑。
    // 旧实现会在这里把新菜单关掉(CI 上 1 failed 的同一路径)。
    expect(screen.getByRole("menu")).toBeInTheDocument();
  });

  it("菜单已打开时提交的导航仍必须关闭它", () => {
    const menu = controlledMenuHarness({ kind: "workspace" });
    fireEvent.click(screen.getByTestId("app-menu-toggle"));
    expect(screen.getByRole("menu")).toBeInTheDocument();
    // 原生菜单 / 快捷键 / 认证入口都不经过 pointerdown,只靠 location effect
    // 关闭;导航提交那一刻菜单确实开着,must-close 语义不能退化。
    act(() => {
      menu.setLocation({ kind: "tool", page: "logs" });
    });
    expect(screen.queryByRole("menu")).toBeNull();
  });

  // 2026-11-21 #244:boolean 快照只能区分「调度 effect 的那帧开没开」,
  // 分不出 A/B 实例 —— 导航提交帧菜单开着(A),effect 极端延迟到
  // 「手动关 A 再重开 B」之后才落地时,旧实现闭包 open=true 会误关 B。
  // 确定性复现:同一 commit 里 location 提交 + 渲染在 AppMenu 之前的
  // armed useLayoutEffect 探针在 passive flush 之前完成「关 A → 开 B」
  // (被动 effect 按调度器任务排队,layout 阶段的交错天然先于它落地)。
  // 探针内的两次 toggle 点击依赖
  // 生产 toggle 的函数式 updater 在更新队列里按序组合(关 A 落 null、
  // 开 B 拿新实例号);不能在 act 回调里 fireEvent 交错 —— 作用域内
  // 更新被批处理合并成一个 commit,交失真(会变成 captured=B 的退化
  // 情形,guard 与旧实现判不出差别)。
  it("导航提交帧开着 A,迟到 effect 落地前重开 B:B 不被误关", () => {
    const navigate = vi.fn(async () => true);
    let setLocation!: (next: AppLocation) => void;
    let setArm!: (value: boolean) => void;
    function Interleaver() {
      const [arm, setArmState] = useState(false);
      setArm = setArmState;
      useLayoutEffect(() => {
        if (!arm) return;
        const toggle = screen.getByTestId("app-menu-toggle");
        toggle.click(); // 手动关 A
        toggle.click(); // 重开 B
      }, [arm]);
      return null;
    }
    function Harness() {
      const [location, setLoc] = useState<AppLocation>({ kind: "workspace" });
      setLocation = setLoc;
      const navigation = { location, navigate } as unknown as AppNavigationController;
      return <AppNavigationContext.Provider value={navigation}>
        <Interleaver />
        <AppMenu onAction={onAction} onToggleFocus={onToggleFocus} />
      </AppNavigationContext.Provider>;
    }
    render(<Harness />);
    fireEvent.click(screen.getByTestId("app-menu-toggle")); // 打开实例 A(committed)
    expect(screen.getByRole("menu")).toBeInTheDocument();
    act(() => {
      setLocation({ kind: "tool", page: "usage" }); // 提交帧:菜单仍开着(A)
      setArm(true);                                  // layout 阶段:关 A → 开 B
    });
    expect(screen.getByRole("menu")).toBeInTheDocument();
    // 后续 committed navigation 仍按 must-close 关闭当前实例(与「菜单已
    // 打开时提交的导航仍必须关闭它」用例互补:Guard 不能把「正常同次打开
    // 不做关闭」当成修好)。
    act(() => {
      setLocation({ kind: "tool", page: "logs" });
    });
    expect(screen.queryByRole("menu")).toBeNull();
  });
});
