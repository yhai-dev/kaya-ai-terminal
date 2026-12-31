import { act, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { type TerminalPane, type TerminalTab, useStore } from "../../lib/store";
import { applyAgentStatusSnapshot, __resetRunningAgentsForTests } from "../../lib/runningAgents";
import { invokeMock, listenMock, setTestLocale } from "../../test/setup";
import { __testResetShellOutputRouterForTests, installShellOutputRouter, useTerminalTabs } from "../../lib/terminalTabs";
import { __resetShellOutputListenerForTests } from "../../lib/tauri";
import { getCurrentConfirm, resolveConfirm } from "../../lib/confirmDialog";
import { isMacPlatform } from "../../lib/platform";
import { TabOverview } from "../TabOverview";
import { keepTaskDraft } from "../../lib/overviewTaskDraft";
import { OverviewTaskDraft } from "../OverviewTaskDraft";

vi.mock("../TerminalThumbnail", () => ({
  TerminalThumbnail: ({ pane }: { pane: TerminalPane }) => <canvas data-testid={pane.id} />,
}));

const pane = (id: string): TerminalPane => ({
  id, title: id, sessionId: id + "-pty", cwd: "/tmp/" + id, hasForeground: false, status: "alive", createdAt: 1,
});
const single: TerminalTab = {
  id: "one", layout: { kind: "leaf", paneId: "a" }, activePaneId: "a",
  panes: { a: pane("a") }, createdAt: 1,
};
const split: TerminalTab = {
  id: "two", layout: { kind: "split", id: "x", dir: "row", ratio: 0.4,
    first: { kind: "leaf", paneId: "b" }, second: { kind: "leaf", paneId: "c" } },
  panes: { b: pane("b"), c: pane("c") }, activePaneId: "b", customTitle: "Task", createdAt: 2,
};
const heading = () => document.querySelectorAll<HTMLElement>(".overview-heading")[1]!;
const grid = () => document.querySelector<HTMLElement>(".overview-grid")!;
async function confirmCreate() {
  const dialog = screen.getByRole("dialog");
  await act(async () => { fireEvent.click(dialog.querySelector('button[type="submit"]')!); });
  expect(screen.queryByRole("dialog")).toBeNull();
}
const open = (close = vi.fn()) => render(<TabOverview open onClose={close} blocked={false} />);

describe("Tab 总览", () => {
  beforeEach(() => {
    __resetRunningAgentsForTests();
    useStore.setState({ codingMode: true, terminal: { tabs: [single, split], activeTabId: "one" }, viewMode: "terminal-focused" });
  });

  it("按 Tab 顺序、真实分屏比例和标题绘制；隐藏时释放画面，返回仍保留遮挡", () => {
    const view = open();
    expect(document.querySelectorAll(".overview-card")).toHaveLength(2);
    expect(heading()).toHaveTextContent("Task");
    expect(screen.getByTestId("b").closest("button")).toHaveStyle({ width: "40%" });
    expect(screen.getByTestId("c").closest("button")).toHaveStyle({ left: "40%", width: "60%" });
    fireEvent.click(screen.getByRole("button", { name: "隐藏画面" }));
    expect(document.querySelector("canvas")).toBeNull();
    view.rerender(<TabOverview open={false} onClose={vi.fn()} blocked={false} />);
    expect(grid()).toBeNull();
    view.rerender(<TabOverview open onClose={vi.fn()} blocked={false} />);
    expect(document.querySelector("canvas")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "显示画面" }));
    expect(screen.getByTestId("c")).toBeVisible();
  });

  it.each(["标题", "分屏", "项目", "目录"])("点%s 切换后按正确 pane 聚焦，不改变聊天绑定", async (via) => {
    useStore.setState({ viewMode: "chat-focused" });
    const close = vi.fn(), { agentTarget } = useStore.getState();
    open(close);
    const id = via === "分屏" ? "c" : "b";
    render(<textarea className="terminal-overlay" data-pane-id={id} />);
    const changes: string[] = [];
    const unsubscribe = useStore.subscribe(({ terminal: t, viewMode }) => {
      changes.push([viewMode, t.tabs[1].activePaneId, t.activeTabId].join("/"));
    });
    const tile = heading().closest(".overview-card")!;
    fireEvent.click(via === "项目" ? tile.querySelector(".overview-project")!
      : via === "目录" ? tile.querySelector("footer code")!
      : via === "标题" ? heading() : screen.getByTestId(id));
    unsubscribe();
    expect(changes[0]).toBe("split/b/one");
    if (id === "c") expect(changes[1]).toBe("split/c/one");
    expect(changes.at(-1)).toBe("split/" + id + "/two");
    expect(useStore.getState().agentTarget).toBe(agentTarget);
    expect(close).toHaveBeenCalledOnce();
    await act(async () => { await new Promise(requestAnimationFrame); });
    expect(document.querySelector(".terminal-overlay")).toHaveFocus();
  });

  it.each([".overview-project", "footer code"])("筛选后的 %s 进入所示分屏，拒绝失效目标", selector => {
    useStore.setState({ workspaceProjects: [
      { id: "chosen", name: "对应项目", kind: "directory", directoryPath: "/tmp/c", createdAt: 1, collapsed: false },
    ] });
    const close = vi.fn();
    open(close);
    fireEvent.change(screen.getByRole("combobox"), { target: { value: "saved:chosen" } });
    const target = () => grid().querySelector<HTMLElement>(selector)!;
    expect(target()).toHaveTextContent(selector === "footer code" ? "/tmp/c" : "对应项目");
    const replacements: TerminalTab[] = [
      { ...split, panes: { ...split.panes, c: { ...pane("c"), sessionId: "new-c" } } },
      { ...split, panes: { b: pane("b") }, layout: { kind: "leaf", paneId: "b" } },
    ];
    for (const stale of replacements) {
      const original = useStore.getState().terminal;
      const old = target();
      act(() => {
        useStore.setState({ terminal: { ...original, tabs: [single, stale] } });
        old.click();
        expect(useStore.getState().terminal.activeTabId).toBe("one");
        useStore.setState({ terminal: original });
      });
      expect(close).not.toHaveBeenCalled();
    }
    fireEvent.click(target());
    expect(useStore.getState().terminal.activeTabId).toBe("two");
    expect(useStore.getState().terminal.tabs[1].activePaneId).toBe("c");
    expect(close).toHaveBeenCalledOnce();
  });

  it.each(["已关闭", "已删除分屏", "会话换代", "原活动分屏已变", "标题对应会话换代"])("%s 后拒绝旧事件", (reason) => {
    const close = vi.fn();
    open(close);
    const button = reason.includes("标题") || reason.includes("活动") ? heading() : screen.getByTestId("c");
    const replacement = { ...split, panes: { ...split.panes } };
    if (reason.includes("换代")) {
      const id = reason.includes("标题") ? "b" : "c";
      replacement.panes[id] = { ...pane(id), sessionId: "replacement" };
    }
    if (reason === "原活动分屏已变") replacement.activePaneId = "c";
    if (reason === "已删除分屏") {
      delete replacement.panes.c;
      replacement.layout = { kind: "leaf", paneId: "b" };
    }
    const terminal = { tabs: reason === "已关闭" ? [single] : [single, replacement], activeTabId: "one" };
    act(() => {
      useStore.setState({ terminal, viewMode: "chat-focused" });
      button.click();
    });
    expect(useStore.getState().terminal).toBe(terminal);
    expect(useStore.getState().viewMode).toBe("chat-focused");
    expect(close).not.toHaveBeenCalled();
  });

  it("抽屉打开期间切换活动 Tab 后仍可恢复横向滚轮", () => {
    const view = open();
    fireEvent.click(screen.getByRole("button", { name: "横向" }));
    const board = grid();
    view.rerender(<TabOverview open blocked onClose={vi.fn()} />);
    act(() => useStore.setState({ terminal: { tabs: [single, split], activeTabId: "two" } }));
    fireEvent.wheel(board, { deltaY: 90 });
    expect(board.scrollLeft).toBe(0);
    view.rerender(<TabOverview open blocked={false} onClose={vi.fn()} />);
    fireEvent.wheel(board, { deltaY: 90 });
    expect(board.scrollLeft).toBe(90);
  });

  it("切换横向后保留滚动位置，缩放不触发滚轮转换，退出停止订阅", () => {
    const view = open();
    fireEvent.click(screen.getByRole("button", { name: "横向" }));
    const board = grid();
    expect(board).toHaveClass("across");
    fireEvent.wheel(board, { deltaY: 120, ctrlKey: true });
    expect(board.scrollLeft).toBe(0);
    fireEvent.wheel(board, { deltaY: 120 });
    expect(board.scrollLeft).toBe(120);
    fireEvent.scroll(board);
    view.rerender(<TabOverview open={false} blocked={false} onClose={vi.fn()} />);
    fireEvent.wheel(board, { deltaY: 120 });
    expect(board.scrollLeft).toBe(120);
    view.rerender(<TabOverview open blocked={false} onClose={vi.fn()} />);
    expect(grid().scrollLeft).toBe(120);
  });

  it("方向键仅导航视觉相邻格，不换行也不切换 Tab", () => {
    open();
    const [a, b] = [...document.querySelectorAll<HTMLElement>(".overview-card")];
    const first = a.querySelector("button")!;
    Object.defineProperty(b, "offsetLeft", { value: 400 });
    expect(first).toHaveFocus();
    fireEvent.keyDown(first, { key: "ArrowRight" });
    expect(heading()).toHaveFocus();
    fireEvent.keyDown(heading(), { key: "ArrowRight" });
    expect(heading()).toHaveFocus();
    fireEvent.keyDown(heading(), { key: "ArrowLeft" });
    expect(first).toHaveFocus();
    expect(useStore.getState().terminal.activeTabId).toBe("one");
  });

  it("切换滚动方向时保留视野内首格，横向箭头一次移动一列", () => {
    open();
    const [a, b] = [...document.querySelectorAll<HTMLElement>(".overview-card")];
    const rect = (top: number, bottom: number) => ({ top, bottom, left: 10, right: 312 } as DOMRect);
    vi.spyOn(grid(), "getBoundingClientRect").mockReturnValue(rect(0, 600));
    vi.spyOn(a, "getBoundingClientRect").mockReturnValue(rect(-256, -4));
    vi.spyOn(b, "getBoundingClientRect").mockReturnValue(rect(8, 260));
    Object.defineProperty(a, "offsetWidth", { value: 366 });
    fireEvent.click(screen.getByRole("button", { name: "横向" }));
    expect(heading()).toHaveFocus();
    fireEvent.click(screen.getByRole("button", { name: "下一列" }));
    expect(grid().scrollLeft).toBe(378);
    fireEvent.click(screen.getByRole("button", { name: "上一列" }));
    expect(grid().scrollLeft).toBe(0);
  });

  it("从聚焦聊天确认创建时才切为分屏，取消保持视图和 Tab", async () => {
    useStore.setState({ viewMode: "chat-focused" });
    open();
    const start = document.querySelector(".overview-new")!;
    fireEvent.click(start);
    expect(useStore.getState().viewMode).toBe("chat-focused");
    fireEvent.keyDown(screen.getByRole("dialog"), { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(useStore.getState().terminal.tabs).toHaveLength(2);
    expect(useStore.getState().viewMode).toBe("chat-focused");
    fireEvent.click(start);
    await confirmCreate();
    expect(useStore.getState().viewMode).toBe("split");
    expect(useStore.getState().terminal.tabs).toHaveLength(3);
  });

  it("总览快捷键直接创建独立终端，表单打开时不接管快捷键", async () => {
    await act(async () => { open(); });
    const key = { key: "t", ...(isMacPlatform() ? { metaKey: true } : { ctrlKey: true, shiftKey: true }) };
    fireEvent.click(document.querySelector(".overview-add")!);
    fireEvent.keyDown(window, key);
    expect(useStore.getState().terminal.tabs).toHaveLength(2);
    fireEvent.click(screen.getByText("取消"));
    fireEvent.keyDown(window, key);
    expect(screen.queryByRole("dialog")).toBeNull();
    const { tabs } = useStore.getState().terminal;
    expect(tabs).toHaveLength(3);
    expect(tabs[1].panes[tabs[1].activePaneId].cwd).toBe("/tmp/a");
    expect(tabs[1].initialAgentLaunch).toBeUndefined();
    expect(heading()).toHaveFocus();
  });

  it.each(["取消", "创建"])("新建框%s卸载后，原终端 EOF 仍经过确认弹窗", async action => {
    __resetShellOutputListenerForTests();
    __testResetShellOutputRouterForTests();
    try {
      await installShellOutputRouter();
      await act(async () => { open(); });
      fireEvent.click(document.querySelector(".overview-new")!);
      if (action === "创建") await confirmCreate();
      else fireEvent.click(screen.getByText("取消"));
      const listener = listenMock.mock.calls.find(([name]) => name === "shell:output")![1];
      await act(async () => listener({ payload: { session_id: "a-pty", kind: "eof", data: "" } }));
      expect(getCurrentConfirm()).not.toBeNull();
      expect(useStore.getState().terminal.tabs.some(tab => tab.id === single.id)).toBe(true);
    } finally {
      if (getCurrentConfirm()) await act(async () => resolveConfirm(false));
      __resetShellOutputListenerForTests();
      __testResetShellOutputRouterForTests();
    }
  });

  it("收到 EOF 就清除对应草稿，取消关闭、其他分屏与旧会话回包不会误清新草稿", async () => {
    __resetShellOutputListenerForTests();
    __testResetShellOutputRouterForTests();
    try {
      await installShellOutputRouter();
      renderHook(() => useTerminalTabs());
      const listener = listenMock.mock.calls.find(([name]) => name === "shell:output")![1];
      const eof = () => listener({ payload: { session_id: "a-pty", kind: "eof", data: "" } });
      keepTaskDraft(single, "old draft");
      keepTaskDraft(split, "other draft");
      render(<><OverviewTaskDraft paneId="a" /><OverviewTaskDraft paneId="b" /></>);
      expect(screen.getByDisplayValue("old draft")).toBeVisible();
      await act(async () => eof());
      expect(getCurrentConfirm()).not.toBeNull();
      expect(screen.queryByDisplayValue("old draft")).toBeNull();
      await act(async () => resolveConfirm(false));
      expect(useStore.getState().terminal.tabs[0].panes.a.status).toBe("alive");
      expect(screen.queryByDisplayValue("old draft")).toBeNull();
      const next = { ...single, panes: { a: { ...pane("a"), sessionId: "new-pty" } } };
      act(() => {
        useStore.getState().setTerminalTabs([next, split]);
        keepTaskDraft(next, "new draft");
      });
      await act(async () => eof());
      expect(screen.getByDisplayValue("new draft")).toBeVisible();
      expect(screen.getByDisplayValue("other draft")).toBeVisible();
    } finally {
      if (getCurrentConfirm()) await act(async () => resolveConfirm(false));
      act(() => useStore.getState().setTerminalTabs([]));
      __resetShellOutputListenerForTests();
      __testResetShellOutputRouterForTests();
    }
  });

  it("英文切换及两处独立创建入口", async () => {
    setTestLocale("en");
    try {
      open();
      expect(screen.getByText("Tab overview")).toBeVisible();
      const buttons = screen.getAllByRole("button", { name: /New Tab/ });
      expect(buttons).toHaveLength(2);
      fireEvent.click(buttons[1]);
      await confirmCreate();
      const { tabs, activeTabId } = useStore.getState().terminal;
      expect(tabs).toHaveLength(3);
      expect(tabs[1].id).toBe(activeTabId);
      expect(tabs[1].panes[tabs[1].activePaneId].cwd).toBe("/tmp/a");
      expect(heading()).toHaveFocus();
      expect(grid()).toBeVisible();
    } finally { setTestLocale("zh-CN"); }
  });

  it("空结果可恢复，Esc 先清筛选并聚焦当前卡，IME 或对话框期间不接管", () => {
    const close = vi.fn();
    open(close);
    const search = screen.getByRole("searchbox");
    search.focus();
    fireEvent.change(search, { target: { value: "no-tab" } });
    expect(screen.getByText("没有匹配的 Tab")).toBeVisible();
    expect(search).toHaveFocus();
    fireEvent.keyDown(search, { key: "Escape", isComposing: true });
    const modal = document.createElement("dialog");
    modal.open = true;
    document.body.append(modal);
    try {
      fireEvent.keyDown(window, { key: "Escape" });
      expect(search).toHaveValue("no-tab");
    } finally { modal.remove(); }
    fireEvent.click(screen.getByText("清除筛选"));
    expect(search).toHaveValue("");
    expect(grid().querySelector(".overview-heading")).toHaveFocus();
    fireEvent.change(search, { target: { value: "Task" } });
    expect(grid().querySelector(".overview-heading")).toHaveTextContent("02");
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.getAllByRole("article")).toHaveLength(2);
    expect(grid().querySelector(".overview-heading")).toHaveFocus();
    expect(close).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(close).toHaveBeenCalledOnce();
  });

  it("多次打开并关闭总览后，末个 PTY 的 EOF 仍走原有退出确认", async () => {
    useStore.setState({ terminal: { tabs: [single], activeTabId: "one" } });
    __resetShellOutputListenerForTests();
    __testResetShellOutputRouterForTests();
    await installShellOutputRouter();
    const listener = listenMock.mock.calls.find(([name]) => name === "shell:output")![1];
    // 模拟 TabStrip 常驻 hook。临时挂载的 hook 卸载会把全局单例清空。
    renderHook(() => useTerminalTabs());
    const component = (open: boolean) => <TabOverview open={open} blocked={false} onClose={vi.fn()} />;
    const overview = render(component(false));
    try {
      for (let i = 0; i < 2; i++) {
        await act(async () => overview.rerender(component(true)));
        overview.rerender(component(false));
        act(() => listener({ payload: { session_id: "a-pty", kind: "eof", data: "" } }));
        expect(getCurrentConfirm()).toMatchObject({ message: expect.stringContaining("退出 kaya") });
        await act(async () => resolveConfirm(false));
        expect(useStore.getState().terminal.tabs[0].panes.a.status).toBe("alive");
      }
    } finally {
      resolveConfirm(false);
      __resetShellOutputListenerForTests();
      __testResetShellOutputRouterForTests();
    }
  });

  it("关闭总览释放订阅并保留搜索，创建被过滤掉的 Tab 后直接定位", async () => {
    const unlisten = vi.fn();
    listenMock.mockImplementation(async event => event === "agents:observation-feed" ? unlisten : () => {});
    const view = render(<TabOverview open={false} blocked={false} onClose={vi.fn()} />);
    await act(async () => {});
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "git_project_resolve")).toBe(false);
    await act(async () => view.rerender(<TabOverview open blocked={false} onClose={vi.fn()} />));
    fireEvent.change(screen.getByRole("searchbox"), { target: { value: "Task" } });
    view.rerender(<TabOverview open={false} blocked={false} onClose={vi.fn()} />);
    expect(unlisten).toHaveBeenCalledTimes(1);
    invokeMock.mockClear();
    act(() => useStore.getState().setPaneCwdById("a", "/changed-while-closed"));
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "git_project_resolve")).toBe(false);
    view.rerender(<TabOverview open blocked={false} onClose={vi.fn()} />);
    expect(screen.getByRole("searchbox")).toHaveValue("Task");
    expect(screen.getAllByRole("article")).toHaveLength(1);
    fireEvent.click(document.querySelector(".overview-new")!);
    await confirmCreate();
    expect(screen.getAllByRole("article")).toHaveLength(3);
    expect(heading()).toHaveFocus();
  });

  it("创建后原筛选仍匹配时保留筛选", async () => {
    await act(async () => { open(); });
    const filter = screen.getByText("纯终端", { selector: "button" });
    fireEvent.click(filter);
    fireEvent.click(document.querySelector(".overview-new")!);
    await confirmCreate();
    expect(filter).toHaveAttribute("aria-pressed", "true");
    expect(heading()).toHaveFocus();
  });

  it("状态变化导致当前格消失时，焦点留在相邻卡片或清除按钮", async () => {
    const agent = (tab_id: string) => ({ tab_id, agent_id: "codex", display_name: "Codex",
      state: "running" as const, excerpt: "", options: [] });
    applyAgentStatusSnapshot([agent("a"), agent("b")]);
    await act(async () => { open(); });
    fireEvent.click(screen.getByText("运行中", { selector: "button" }));
    grid().querySelector<HTMLElement>(".overview-heading")!.focus();
    act(() => applyAgentStatusSnapshot([agent("b")]));
    expect(grid().querySelector(".overview-heading")).toHaveFocus();
    act(() => applyAgentStatusSnapshot([]));
    expect(screen.getByText("清除筛选")).toHaveFocus();
  });

  it("待处理点击复验原分屏会话和 Agent，旧事件不能打开抽屉", async () => {
    const onOpenPending = vi.fn();
    const entry = { tab_id: "c", agent_id: "codex", display_name: "Codex", state: "waiting" as const, excerpt: "prompt", options: [] };
    applyAgentStatusSnapshot([entry]);
    await act(async () => { render(<TabOverview open blocked={false} onClose={vi.fn()} onOpenPending={onOpenPending} />); });
    expect(screen.getByTitle(/prompt/)).toBeVisible();
    fireEvent.click(screen.getByText("隐藏画面"));
    expect(screen.queryByTitle(/prompt/)).toBeNull();
    const pending = screen.getByText("待处理");
    act(() => {
      useStore.getState().setPaneSessionId("c", "new");
      pending.click();
    });
    expect(onOpenPending).not.toHaveBeenCalled();
    act(() => {
      applyAgentStatusSnapshot([{ ...entry, excerpt: "other" }]);
      pending.click();
    });
    expect(onOpenPending).not.toHaveBeenCalled();
  });
});
