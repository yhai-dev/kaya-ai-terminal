import { beforeEach, expect, it } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { invokeMock, setTestLocale } from "../../test/setup";
import { useStore, type TerminalPane, type TerminalTab, type WorkspaceProject } from "../../lib/store";
import { __resetRunningAgentsForTests, applyAgentStatusSnapshot, applyInteractionEvent } from "../../lib/runningAgents";
import { __resetInteractionsForTests, dismissInteraction, handleInteractionEvent } from "../../lib/interactionNotices";
import { __resetGitProjectCacheForTests } from "../../lib/gitProjectCache";
import { useOverviewView, useTabOverviewStatus } from "../TabOverviewStatus";

function pane(id: string, patch: Partial<TerminalPane> = {}): TerminalPane {
  return { id, cwd: "/" + id, title: "zsh", status: "alive", sessionId: "s" + id, createdAt: 1, hasForeground: false, ...patch };
}
function tab(a: TerminalPane, b?: TerminalPane): TerminalTab {
  const first = { kind: "leaf", paneId: a.id } as const;
  return { id: "tab-" + a.id, activePaneId: a.id, createdAt: 1, panes: b ? { [a.id]: a, [b.id]: b } : { [a.id]: a },
    layout: b ? { id: "split", kind: "split", dir: "row", ratio: .5, first, second: { kind: "leaf", paneId: b.id } } : first };
}
const project = (id: string, name: string): WorkspaceProject => ({
  id, name, kind: "directory", directoryPath: "/" + id, createdAt: 1, collapsed: false,
});
const agent = (id: string, state: "idle" | "running" | "waiting" = "running") => ({
  tab_id: id, agent_id: "codex", display_name: "Codex", state, excerpt: "testing", options: [],
});
const opt = (name: RegExp) => screen.getByText(name, { selector: "button" });
const choose = (name: string) => fireEvent.change(screen.getByRole("combobox"), {
  target: { value: (screen.getByRole("option", { name }) as HTMLOptionElement).value },
});
function Harness({ open = true }) {
  const tabs = useStore(s => s.terminal.tabs);
  const { cards, filtered, filters, clearFilters } = useTabOverviewStatus(open ? tabs : [], useOverviewView());
  return <>{filters}{filtered && <button onClick={clearFilters}>reset</button>}
    {cards.map(c => <article key={c.tab.id} data-testid={c.tab.id} data-pending={c.waitingPaneId}>
      <header>{c.heading}</header>{c.project}{Object.entries(c.panes).map(([id, label]) => <div key={id} data-testid={id}>{label}</div>)}
      <footer>{c.footer}</footer>
    </article>)}</>;
}
beforeEach(() => {
  __resetRunningAgentsForTests();
  __resetInteractionsForTests();
  __resetGitProjectCacheForTests();
  useStore.setState({ codingMode: true, workspaceProjects: [project("a", "Alpha"), project("b", "Beta")], messages: [] });
  useStore.getState().setTerminalTabs([tab(pane("a"), pane("b")), tab(pane("c"))]);
});

it("按同一分屏组合项目和状态，两个 Agent 的 Tab 只计一次", async () => {
  applyAgentStatusSnapshot([agent("a"), agent("b", "waiting")]);
  render(<Harness />);
  await waitFor(() => expect(screen.getByTestId("a")).toHaveTextContent("运行中"));
  expect(screen.getByTestId("tab-a")).toHaveAttribute("data-pending", "b");
  expect(screen.getByTestId("tab-a").querySelector("header")).toHaveTextContent(/1.*等待.*1.*运行中/);
  expect(screen.getByTestId("tab-a")).toHaveTextContent("2/2 已连接");
  expect(opt(/^全部/)).toHaveTextContent("2");
  expect(opt(/^纯终端/)).toHaveTextContent("1");
  expect(opt(/^等我处理/)).toHaveTextContent("1");
  choose("Alpha");
  expect(opt(/^等我处理/)).toHaveTextContent("0");
  fireEvent.click(opt(/^等我处理/));
  expect(screen.queryAllByRole("article")).toHaveLength(0);
  choose("Beta");
  expect(screen.getByTestId("tab-a").querySelector("footer")).toHaveTextContent("/b");
  expect(opt(/^运行中/)).toHaveTextContent("0");
});

it("重开保留项目与状态，清空筛选恢复 Tab 顺序，状态事件刷新无需重开", async () => {
  applyAgentStatusSnapshot([agent("a"), agent("b", "waiting")]);
  const view = render(<Harness />);
  await waitFor(() => expect(screen.getByTestId("a")).toHaveTextContent("运行中"));
  choose("Beta");
  fireEvent.click(opt(/^等我处理/));
  view.rerender(<Harness open={false} />);
  view.rerender(<Harness />);
  expect(opt(/^等我处理/)).toHaveAttribute("aria-pressed", "true");
  expect(screen.getAllByRole("article")).toHaveLength(1);
  fireEvent.change(screen.getByRole("searchbox"), { target: { value: "CODEX #1" } });
  expect(screen.queryAllByRole("article")).toHaveLength(0);
  fireEvent.click(opt(/^reset/));
  expect(screen.getAllByRole("article").map(el => el.dataset.testid)).toEqual(["tab-a", "tab-c"]);
  expect(screen.getByRole("searchbox")).toHaveValue("");
  expect(screen.queryByText("reset")).toBeNull();
  act(() => applyInteractionEvent({ kind: "idle", tab_id: "b", agent_id: "codex", excerpt: "", options: [] }));
  expect(screen.getByTestId("tab-a")).not.toHaveAttribute("data-pending");
  expect(opt(/^等我处理/)).toHaveTextContent("0");
});

it("普通终端不靠历史 Agent 或标题推断执行，目录备注与项目独立，Git 优先且同名项目可区分", async () => {
  useStore.getState().setTerminalTabs([
    tab(pane("a", { cwd: "/a/sub", lastAgentId: "codex", project: "note", hasForeground: true })),
    tab(pane("b")), tab(pane("c")),
  ]);
  invokeMock.mockImplementation(async cmd => cmd === "git_project_resolve" ? {
    "/a/sub": { kind: "git_repo", repo_key: "github.com/kaya/beta", repo_name: "Beta", branch: "feat/live", top_level: "/a/sub" },
  } : undefined);
  render(<Harness />);
  await waitFor(() => expect(screen.getByTestId("tab-a")).toHaveTextContent("feat/live"));
  expect(screen.getByTestId("a")).toHaveTextContent("疑似前台活动");
  expect(screen.getByTestId("c")).toHaveTextContent("已连接");
  expect(opt(/^纯终端/)).toHaveTextContent("3");
  expect(opt(/^运行中/)).toHaveTextContent("0");
  expect(screen.queryByRole("option", { name: "Alpha" })).toBeNull();
  expect(screen.queryByRole("option", { name: "note" })).toBeNull();
  const options = screen.getAllByRole("option", { name: /Beta/ });
  expect(options).toHaveLength(2);
  expect(options[0].textContent).not.toBe(options[1].textContent);
  choose("未关联项目");
  expect(screen.getAllByRole("article")).toEqual([screen.getByTestId("tab-c")]);
  fireEvent.click(opt(/^reset/));
  fireEvent.change(screen.getByRole("searchbox"), { target: { value: " FEAT/LIVE " } });
  expect(screen.getAllByRole("article")).toEqual([screen.getByTestId("tab-a")]);
  expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "git_project_resolve")).toEqual([
    ["git_project_resolve", { paths: ["/a/sub", "/b", "/c"] }],
  ]);
});

it("混合断开、启动中和活跃的分屏只采信当前会话，筛选不丢其他分屏", async () => {
  useStore.getState().setTerminalTabs([
    tab(pane("a", { status: "dead", sessionId: "" }), pane("b")),
    tab(pane("c", { status: "pending", sessionId: "" })),
  ]);
  applyAgentStatusSnapshot([agent("a", "waiting"), agent("b"), agent("c")]);
  render(<Harness />);
  await waitFor(() => expect(screen.getByTestId("b")).toHaveTextContent("运行中"));
  expect(screen.getByTestId("a")).toHaveTextContent("已断开");
  expect(screen.getByTestId("c")).toHaveTextContent("启动中");
  expect(screen.getByTestId("tab-a")).toHaveTextContent("1/2 已连接");
  expect(screen.getByTestId("tab-a")).not.toHaveAttribute("data-pending");
  expect(opt(/^运行中/)).toHaveTextContent("1");
  expect(opt(/^等我处理/)).toHaveTextContent("0");
  fireEvent.click(opt(/^已断开/));
  expect(screen.getAllByRole("article")).toHaveLength(1);
  expect(screen.getByTestId("b")).toHaveTextContent("Codex");
});

it("关闭 Coding 后隐藏普通 Agent 摘要和名称，不误计为纯终端，本机 AGY 保留原生等待提示", async () => {
  applyAgentStatusSnapshot([agent("a"), {
    ...agent("b"), agent_id: "antigravity-cli", display_name: "Antigravity CLI", excerpt: "",
    agy_status: { session_id: "sb", generation: "agb", revision: "1", state: "waiting" },
  }]);
  render(<Harness />);
  await waitFor(() => expect(screen.getByTestId("a")).toHaveTextContent("Codex #1"));
  act(() => applyInteractionEvent({ kind: "busy", tab_id: "a", agent_id: "codex", excerpt: "", options: [] }));
  expect(within(screen.getByTestId("a")).getByTitle(/最近.*testing/)).toBeInTheDocument();
  act(() => useStore.setState({ codingMode: false }));
  expect(screen.getByTestId("a")).not.toHaveTextContent("Codex");
  expect(screen.queryByTitle(/testing/)).toBeNull();
  expect(screen.getByTestId("b")).toHaveTextContent("等待输入或审批");
  expect(screen.getByTestId("tab-a")).not.toHaveAttribute("data-pending");
  expect(opt(/^纯终端/)).toHaveTextContent("1");
  expect(opt(/^等我处理/)).toHaveTextContent("1");
  fireEvent.change(screen.getByRole("searchbox"), { target: { value: "Codex" } });
  expect(screen.queryAllByRole("article")).toHaveLength(0);
});

it("Tab 总览对 AGY 本轮失败展示错误语义色（data-tone=error）", async () => {
  useStore.getState().setTerminalTabs([tab(pane("b"))]);
  applyAgentStatusSnapshot([{
    ...agent("b"), agent_id: "antigravity-cli", display_name: "Antigravity CLI", excerpt: "",
    agy_status: { session_id: "sb", generation: "agb", revision: "1", state: "error" },
  }]);
  render(<Harness />);
  await waitFor(() => expect(screen.getByTestId("b")).toHaveTextContent("本轮失败"));
  const paneTone = screen.getByTestId("b").querySelector("[data-tone]");
  expect(paneTone).toHaveAttribute("data-tone", "error");
  const headingTone = screen.getByTestId("tab-b").querySelector(".overview-state");
  expect(headingTone).toHaveAttribute("data-tone", "error");
});

it("原生确认、屏幕活跃与其他 PTY 不能混用，仅有等待信号没有抽屉入口", async () => {
  applyAgentStatusSnapshot([agent("a"), agent("b"), agent("c")]);
  invokeMock.mockImplementation(async cmd => cmd === "agents_observation_feed_snapshot" ? {
    epoch: "e", revision: "1", value: { initialized: true, instances: ["a", "b", "c"].map(id => ({
      pane_id: id, agent_id: "codex", session_id: id === "c" ? "old" : "s" + id,
      projection: {
        activity: { source: "screen", health: "fresh", effective_value: "active" },
        pending: { permission: { state: id === "b" ? "unknown" : "confirmed_pending" }, input: {} },
      },
    })) },
  } : undefined);
  render(<Harness />);
  await waitFor(() => expect(screen.getByTestId("a")).toHaveTextContent("等待权限"));
  expect(screen.getByTestId("b")).toHaveTextContent("画面活跃");
  expect(screen.getByTestId("c")).toHaveTextContent("状态未知");
  expect(opt(/^运行中/)).toHaveTextContent("0");
  expect(opt(/^等我处理/)).toHaveTextContent("1");
  expect(screen.getByTestId("tab-a")).not.toHaveAttribute("data-pending");
  const event = { ...agent("a"), kind: "waiting" as const };
  act(() => {
    applyInteractionEvent(event);
    handleInteractionEvent(event);
  });
  expect(screen.getByTestId("tab-a")).toHaveAttribute("data-pending", "a");
  act(() => dismissInteraction(useStore.getState().messages[0].id));
  expect(screen.getByTestId("tab-a")).not.toHaveAttribute("data-pending");
  expect(opt(/^等我处理/)).toHaveTextContent("0");
  expect(screen.getByTestId("a")).toHaveTextContent("等待权限");
});

it("英文文案、状态和未关联项均可用", async () => {
  setTestLocale("en");
  render(<Harness />);
  await waitFor(() => expect(screen.getByTestId("tab-a")).toHaveTextContent("2/2 connected"));
  fireEvent.click(opt(/^Terminals/));
  expect(screen.getByRole("option", { name: "No project" })).toBeInTheDocument();
  expect(screen.getAllByRole("article")).toHaveLength(2);
});

it("同一 Git 仓库进入未缓存子目录时保留项目筛选", async () => {
  const repo = { kind: "git_repo", repo_key: "github.com/kaya/tools", repo_name: "Tools", top_level: "/tools" };
  const change = (cwd: string) => useStore.getState().setTerminalTabs([tab(pane("a", { cwd })), tab(pane("b"))]);
  change("/tools");
  let complete!: (value: unknown) => void;
  const delayed = new Promise(resolve => { complete = resolve; });
  invokeMock.mockImplementation(async (cmd, args) => cmd !== "git_project_resolve" ? undefined
    : (args as { paths: string[] }).paths.includes("/tools/sub") ? delayed : { "/tools": repo });
  render(<Harness />);
  await screen.findByRole("option", { name: "Tools" });
  choose("Tools");
  act(() => change("/tools/sub"));
  expect(screen.queryByTestId("tab-b")).toBeNull();
  await act(async () => complete({ "/tools/sub": repo }));
  expect(screen.getByRole("combobox")).toHaveValue("auto:git:github.com/kaya/tools");
  expect(screen.getAllByRole("article")).toHaveLength(1);
  expect(screen.getByTestId("tab-a")).toHaveTextContent("Tools");
});

it("已删除的当前项目不让控件显示全部而卡片仍为空", async () => {
  render(<Harness />);
  choose("Alpha");
  expect(screen.getAllByRole("article")).toHaveLength(1);
  act(() => useStore.setState({ workspaceProjects: [project("b", "Beta")] }));
  await waitFor(() => expect(screen.getAllByRole("article")).toHaveLength(2));
  expect(screen.getByRole("combobox")).toHaveValue("");
});

it("新观察流缺少本次会话或已过期时回退标签栏角标，而非历史 waiting 快照", async () => {
  applyAgentStatusSnapshot([agent("a", "waiting"), agent("b"), agent("c")]);
  invokeMock.mockImplementation(async cmd => cmd === "agents_observation_feed_snapshot" ? {
    epoch: "e", revision: "1", value: { initialized: true, instances: ["a", "b", "c"].map(id => ({
      pane_id: id, agent_id: "codex", session_id: id === "a" ? "old" : "s" + id,
      projection: {
        activity: { source: "screen", health: "stale", effective_value: "active", conflict: id === "b" },
        pending: { permission: {}, input: {} },
      },
    })) },
  } : undefined);
  render(<Harness />);
  await waitFor(() => expect(screen.getByTestId("b")).toHaveTextContent("状态冲突"));
  expect(screen.getByTestId("a")).toHaveTextContent("状态未知");
  expect(screen.getByTestId("c")).toHaveTextContent("状态未知");
  expect(opt(/^等我处理/)).toHaveTextContent("0");
  expect(screen.getByTestId("tab-a")).not.toHaveAttribute("data-pending");
  act(() => handleInteractionEvent({ ...agent("b"), kind: "waiting" }));
  expect(opt(/^等我处理/)).toHaveTextContent("1");
  expect(screen.getByTestId("tab-a")).not.toHaveAttribute("data-pending");
});
