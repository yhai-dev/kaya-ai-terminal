// v31 pane 数据模型测试:store pane 级 actions + 选择器纯函数 + v30→v31 迁移。
// Spec: docs/superpowers/2026-08-11-terminal-panes 设计 §5
import { describe, it, expect, beforeEach } from "vitest";
import {
  useStore,
  getActivePane,
  findPaneBySessionId,
  findPaneById,
  allPaneIds,
  type TerminalTab,
} from "../store";

function makeTab(paneId: string, over: Partial<TerminalTab> = {}): TerminalTab {
  return {
    id: "tab_" + paneId,
    layout: { kind: "leaf", paneId },
    panes: {
      [paneId]: {
        id: paneId,
        sessionId: "",
        title: "shell",
        cwd: "/tmp",
        hasForeground: false,
        status: "pending",
        createdAt: 1,
      },
    },
    activePaneId: paneId,
    createdAt: 1,
    ...over,
  };
}

describe("store pane model", () => {
  beforeEach(() => {
    useStore.getState().setTerminalTabs([]);
    useStore.getState().setActiveTabId("");
  });

  it("setPaneSessionId 翻 alive + shellAlive", () => {
    useStore.getState().setTerminalTabs([makeTab("p1")]);
    useStore.getState().setPaneSessionId("p1", "sess-1");
    const t = useStore.getState().terminal.tabs[0]!;
    expect(t.panes["p1"]!.sessionId).toBe("sess-1");
    expect(t.panes["p1"]!.status).toBe("alive");
    expect(useStore.getState().shellAlive).toBe(true);
  });

  it("setPaneCwdById 更新 pane cwd;active pane 时镜像 shell.cwd", () => {
    useStore.getState().setTerminalTabs([makeTab("p1")]);
    useStore.getState().setActiveTabId("tab_p1");
    useStore.getState().setPaneCwdById("p1", "/Users/x/proj");
    expect(useStore.getState().terminal.tabs[0]!.panes["p1"]!.cwd).toBe("/Users/x/proj");
    expect(useStore.getState().shell.cwd).toBe("/Users/x/proj");
  });

  it("setPaneCwdById:同 tab 非 active pane 不镜像 shell.cwd", () => {
    // 多 pane tab:p2 不是 activePaneId,cd 不能污染 shell.cwd
    // (round-112 镜像语义从「active tab」收紧到「active tab 的 active pane」)。
    const t = makeTab("p1");
    t.panes["p2"] = {
      id: "p2",
      sessionId: "",
      title: "shell",
      cwd: "/tmp",
      hasForeground: false,
      status: "alive",
      createdAt: 2,
    };
    useStore.getState().setTerminalTabs([t]);
    useStore.getState().setActiveTabId("tab_p1");
    useStore.setState({ shell: { ...useStore.getState().shell, cwd: "/orig" } });
    useStore.getState().setPaneCwdById("p2", "/bg");
    expect(useStore.getState().terminal.tabs[0]!.panes["p2"]!.cwd).toBe("/bg");
    expect(useStore.getState().shell.cwd).toBe("/orig");
  });

  it("findPaneBySessionId / findPaneById / allPaneIds / getActivePane", () => {
    const t = makeTab("p1");
    t.panes["p1"]!.sessionId = "s1";
    useStore.getState().setTerminalTabs([t]);
    expect(findPaneBySessionId(useStore.getState().terminal.tabs, "s1")?.pane.id).toBe("p1");
    expect(findPaneById(useStore.getState().terminal.tabs, "p1")?.tab.id).toBe("tab_p1");
    expect(allPaneIds(useStore.getState().terminal.tabs)).toEqual(["p1"]);
    expect(getActivePane(t)?.id).toBe("p1");
  });

  it("findPaneBySessionId / findPaneById 找不到时返回 undefined", () => {
    useStore.getState().setTerminalTabs([makeTab("p1")]);
    expect(findPaneBySessionId(useStore.getState().terminal.tabs, "nope")).toBeUndefined();
    expect(findPaneById(useStore.getState().terminal.tabs, "nope")).toBeUndefined();
  });

  it("setActivePaneId / setPaneTitle / setPaneHasForeground", () => {
    useStore.getState().setTerminalTabs([makeTab("p1")]);
    useStore.getState().setPaneTitle("p1", "vim");
    useStore.getState().setPaneHasForeground("p1", true);
    useStore.getState().setActivePaneId("tab_p1", "p1");
    const pane = useStore.getState().terminal.tabs[0]!.panes["p1"]!;
    expect(pane.title).toBe("vim");
    expect(pane.hasForeground).toBe(true);
    expect(useStore.getState().terminal.tabs[0]!.activePaneId).toBe("p1");
  });

  it("setSplitRatioAction 更新 split 节点 ratio(clamp 到 [0.1, 0.9])", () => {
    const t = makeTab("p1");
    t.layout = {
      kind: "split",
      id: "sp1",
      dir: "row",
      ratio: 0.5,
      first: { kind: "leaf", paneId: "p1" },
      second: { kind: "leaf", paneId: "p2" },
    };
    t.panes["p2"] = {
      id: "p2",
      sessionId: "",
      title: "shell",
      cwd: "/tmp",
      hasForeground: false,
      status: "alive",
      createdAt: 2,
    };
    useStore.getState().setTerminalTabs([t]);
    useStore.getState().setSplitRatioAction("tab_p1", "sp1", 0.7);
    const layout = useStore.getState().terminal.tabs[0]!.layout;
    expect(layout.kind === "split" && layout.ratio).toBe(0.7);
    useStore.getState().setSplitRatioAction("tab_p1", "sp1", 0.99);
    const clamped = useStore.getState().terminal.tabs[0]!.layout;
    expect(clamped.kind === "split" && clamped.ratio).toBe(0.9);
  });

  it("setActivePaneId:tab 或 pane 不存在时 no-op", () => {
    useStore.getState().setTerminalTabs([makeTab("p1")]);
    const before = useStore.getState();
    useStore.getState().setActivePaneId("tab_p1", "nope");
    useStore.getState().setActivePaneId("nope", "p1");
    expect(useStore.getState()).toBe(before);
  });
});

// 2026-11-16 用户截图:顶栏目录(shell.cwd)原本只随 OSC 7 更新,切 tab /
// 切 pane 都停在旧目录。三个写 active 目标的 action 必须同源。
describe("store pane model — active tab / pane 与 shell.cwd 同源", () => {
  /** 建一个带两 pane 的 split tab(左 leaf 在布局序首,右 leaf 次之)。 */
  function makeSplitTab(
    tabId: string,
    left: { id: string; cwd: string },
    right: { id: string; cwd: string },
    activePaneId: string,
  ): TerminalTab {
    const pane = (id: string, cwd: string, createdAt: number) => ({
      id,
      sessionId: "",
      title: "shell",
      cwd,
      hasForeground: false,
      status: "alive" as const,
      createdAt,
    });
    return {
      id: tabId,
      layout: {
        kind: "split",
        id: "sp1",
        dir: "row",
        ratio: 0.5,
        first: { kind: "leaf", paneId: left.id },
        second: { kind: "leaf", paneId: right.id },
      },
      panes: {
        [left.id]: pane(left.id, left.cwd, 1),
        [right.id]: pane(right.id, right.cwd, 2),
      },
      activePaneId,
      createdAt: 1,
    };
  }

  it("同 tab 内切 pane 同步 shell.cwd(来回都跟随)", () => {
    useStore.setState({
      terminal: {
        tabs: [
          makeSplitTab(
            "tab_split",
            { id: "p1", cwd: "/a" },
            { id: "p2", cwd: "/b" },
            "p1",
          ),
        ],
        activeTabId: "tab_split",
      },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/a" },
    });
    useStore.getState().setActivePaneId("tab_split", "p2");
    expect(useStore.getState().shell.cwd).toBe("/b");
    useStore.getState().setActivePaneId("tab_split", "p1");
    expect(useStore.getState().shell.cwd).toBe("/a");
  });

  it("非 active tab 内切 pane 不改 shell.cwd", () => {
    // 后台 tab 自己内部的 activePaneId 变化属于该 tab 的私有状态,
    // 不能污染顶栏(顶栏展示的是当前 active tab 的 active pane)。
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("fg"),
          makeSplitTab(
            "tab_bg",
            { id: "b1", cwd: "/bg1" },
            { id: "b2", cwd: "/bg2" },
            "b1",
          ),
        ],
        activeTabId: "tab_fg",
      },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/fg" },
    });
    useStore.getState().setActivePaneId("tab_bg", "b2");
    expect(useStore.getState().terminal.tabs[1]!.activePaneId).toBe("b2");
    expect(useStore.getState().shell.cwd).toBe("/fg");
  });

  it("setActivePaneId 目标 pane 不存在时不改 shell.cwd", () => {
    useStore.setState({
      terminal: {
        tabs: [
          makeSplitTab(
            "tab_split",
            { id: "p1", cwd: "/a" },
            { id: "p2", cwd: "/b" },
            "p1",
          ),
        ],
        activeTabId: "tab_split",
      },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/a" },
    });
    useStore.getState().setActivePaneId("tab_split", "nope");
    useStore.getState().setActivePaneId("tab_ghost", "p2");
    expect(useStore.getState().shell.cwd).toBe("/a");
  });

  it("setTerminalTabs 改写 active tab 的 activePaneId 时 shell.cwd 跟随", () => {
    // closePaneCore(关 active pane)与 splitPane 都直接经 setTerminalTabs
    // 写 activePaneId,绕过 setActivePaneId;同一不变量必须在
    // setTerminalTabs 也成立。
    const tab = makeSplitTab(
      "tab_split",
      { id: "p1", cwd: "/a" },
      { id: "p2", cwd: "/b" },
      "p1",
    );
    useStore.setState({
      terminal: { tabs: [tab], activeTabId: "tab_split" },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/a" },
    });
    useStore.getState().setTerminalTabs([{ ...tab, activePaneId: "p2" }]);
    expect(useStore.getState().terminal.tabs[0]!.activePaneId).toBe("p2");
    expect(useStore.getState().shell.cwd).toBe("/b");
  });

  it("setTerminalTabs 只改后台 tab 的 activePaneId 不改 shell.cwd", () => {
    const fg = makeTab("fg");
    fg.panes["fg"]!.cwd = "/fg";
    useStore.setState({
      terminal: {
        tabs: [
          fg,
          makeSplitTab(
            "tab_bg",
            { id: "b1", cwd: "/bg1" },
            { id: "b2", cwd: "/bg2" },
            "b1",
          ),
        ],
        activeTabId: "tab_fg",
      },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/fg" },
    });
    const tabs = useStore.getState().terminal.tabs;
    useStore.getState().setTerminalTabs([
      tabs[0]!,
      { ...tabs[1]!, activePaneId: "b2" },
    ]);
    expect(useStore.getState().terminal.tabs[1]!.activePaneId).toBe("b2");
    expect(useStore.getState().shell.cwd).toBe("/fg");
  });

  it("setActivePaneId 同一 activePaneId + 陈旧 shell.cwd:只补 shell,tabs 不动", () => {
    const tab = makeSplitTab(
      "tab_split",
      { id: "p1", cwd: "/a" },
      { id: "p2", cwd: "/b" },
      "p1",
    );
    useStore.setState({
      terminal: { tabs: [tab], activeTabId: "tab_split" },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/stale" },
    });
    const tabsBefore = useStore.getState().terminal.tabs;
    useStore.getState().setActivePaneId("tab_split", "p1");
    expect(useStore.getState().shell.cwd).toBe("/a");
    expect(useStore.getState().terminal.tabs).toBe(tabsBefore);
  });

  it("setTerminalTabs activePaneId 未变但 shell.cwd 陈旧时自愈", () => {
    const tab = makeSplitTab(
      "tab_split",
      { id: "p1", cwd: "/a" },
      { id: "p2", cwd: "/b" },
      "p1",
    );
    useStore.setState({
      terminal: { tabs: [tab], activeTabId: "tab_split" },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/stale" },
    });
    useStore.getState().setTerminalTabs([tab]);
    expect(useStore.getState().shell.cwd).toBe("/a");
  });

  it("空串 cwd 也精确镜像(与 setPaneCwdById 同语义,无特殊分支)", () => {
    const tab = makeSplitTab(
      "tab_split",
      { id: "p1", cwd: "/a" },
      { id: "p2", cwd: "" },
      "p1",
    );
    useStore.setState({
      terminal: { tabs: [tab], activeTabId: "tab_split" },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/a" },
    });
    useStore.getState().setActivePaneId("tab_split", "p2");
    expect(useStore.getState().shell.cwd).toBe("");
  });

  it("setTerminalTabs 无匹配 active tab(空表 / 悬空 activeTabId)时不改 shell.cwd", () => {
    useStore.setState({
      terminal: {
        tabs: [makeTab("fg")],
        activeTabId: "tab_ghost",
      },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/keep" },
    });
    useStore.getState().setTerminalTabs([makeTab("other")]);
    expect(useStore.getState().shell.cwd).toBe("/keep");
    useStore.getState().setTerminalTabs([]);
    expect(useStore.getState().shell.cwd).toBe("/keep");
  });
});

describe("store v30→v31 migration — 旧 tab 包成单 pane tab", () => {
  const migrate = (state: unknown, version = 30) =>
    (
      useStore as unknown as {
        persist: { getOptions: () => { migrate: (s: unknown, v: number) => unknown } };
      }
    ).persist.getOptions().migrate(state, version);

  it("v30→v31:旧 tab 包成单 pane tab;id 不变;dead 保持 dead", () => {
    const v30State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [{ id: "tab_abc", title: "zsh", cwd: "/x", status: "dead", createdAt: 5 }],
        activeTabId: "tab_abc",
      },
    };
    const migrated = migrate(v30State) as any;
    const m = migrated.terminal.tabs[0];
    expect(m.id).toBe("tab_abc");
    expect(m.layout).toEqual({ kind: "leaf", paneId: "tab_abc" });
    expect(m.activePaneId).toBe("tab_abc");
    expect(m.createdAt).toBe(5);
    expect(m.panes["tab_abc"]).toMatchObject({
      id: "tab_abc",
      title: "zsh",
      cwd: "/x",
      status: "dead",
      createdAt: 5,
      sessionId: "",
      hasForeground: false,
    });
    expect(migrated.terminal.activeTabId).toBe("tab_abc");
  });

  it("v30→v31:alive tab → pending(D1 语义沿用)", () => {
    const v30State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [{ id: "t1", title: "shell", cwd: "~/projects", status: "alive", createdAt: 1 }],
        activeTabId: "t1",
      },
    };
    const migrated = migrate(v30State) as any;
    expect(migrated.terminal.tabs[0].panes["t1"].status).toBe("pending");
  });

  it("v30→v31:缺 cwd 的 tab 回落到旧 shell.cwd", () => {
    const v30State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kube" },
      terminal: {
        tabs: [{ id: "t1", title: "shell", status: "alive", createdAt: 1 }],
        activeTabId: "t1",
      },
    };
    const migrated = migrate(v30State) as any;
    expect(migrated.terminal.tabs[0].panes["t1"].cwd).toBe("~/.kube");
  });

  it("v30→v31:pre-v22 shell.sessionId 包装路径生成单 pane tab(tab.id===pane.id)", () => {
    const v21State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/proj", sessionId: "s_abc123" },
    };
    const migrated = migrate(v21State, 21) as any;
    const m = migrated.terminal.tabs[0];
    expect(m.id).toBe("s_abc123");
    expect(m.layout).toEqual({ kind: "leaf", paneId: "s_abc123" });
    expect(m.activePaneId).toBe("s_abc123");
    expect(m.panes["s_abc123"]).toMatchObject({
      id: "s_abc123",
      sessionId: "",
      title: "shell",
      cwd: "~/proj",
      status: "pending",
      hasForeground: false,
    });
    expect(migrated.terminal.activeTabId).toBe("s_abc123");
  });

  it("v30→v31:fresh install 生成单 pane tab", () => {
    const freshState = { llm: {}, shell: { shell: "/bin/zsh", cwd: "~/.kaya", sessionId: "" } };
    const migrated = migrate(freshState, 21) as any;
    expect(migrated.terminal.tabs).toHaveLength(1);
    const m = migrated.terminal.tabs[0];
    expect(m.id).toBeTruthy();
    expect(m.layout).toEqual({ kind: "leaf", paneId: m.id });
    expect(m.activePaneId).toBe(m.id);
    expect(m.panes[m.id].status).toBe("pending");
    expect(m.panes[m.id].sessionId).toBe("");
  });
});

describe("store v31 partialize — pane 级 strip runtime 字段", () => {
  it("strip sessionId/hasForeground,保留 status/title/cwd/layout/activePaneId", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    const t = makeTab("p1");
    t.panes["p1"] = {
      id: "p1",
      sessionId: "s_live",
      title: "build",
      cwd: "/work",
      hasForeground: true,
      status: "dead",
      createdAt: 42,
    };
    useStore.getState().setTerminalTabs([t]);
    useStore.getState().setActiveTabId("tab_p1");
    const persisted = partialize(useStore.getState()) as any;
    const pt = persisted.terminal.tabs[0];
    expect(pt.id).toBe("tab_p1");
    expect(pt.layout).toEqual({ kind: "leaf", paneId: "p1" });
    expect(pt.activePaneId).toBe("p1");
    expect(pt.createdAt).toBe(1);
    expect(pt.panes["p1"].sessionId).toBeUndefined();
    expect(pt.panes["p1"].hasForeground).toBeUndefined();
    // round-91 语义:status 持久化,reload 后 dead pane 不复活
    expect(pt.panes["p1"].status).toBe("dead");
    expect(pt.panes["p1"].title).toBe("build");
    expect(pt.panes["p1"].cwd).toBe("/work");
    expect(persisted.terminal.activeTabId).toBe("tab_p1");
  });
});

describe("store v65 — pane 最近 Agent 类型", () => {
  it("partialize 保存 lastAgentId,但不保存 running registry", () => {
    const tab = makeTab("p1");
    tab.panes.p1!.lastAgentId = "kimi-code";
    useStore.getState().setTerminalTabs([tab]);
    const partialize = useStore.persist.getOptions().partialize!;
    const persisted = partialize({
      ...useStore.getState(),
      runningAgents: new Map([["p1", { agentId: "kimi-code", state: "running" }]]),
    } as never) as any;
    expect(persisted.terminal.tabs[0].panes.p1.lastAgentId).toBe("kimi-code");
    expect("runningAgents" in persisted).toBe(false);
  });

  it("新 tab 显式以未知 Agent 类型启动,不复制当前 pane", async () => {
    const { act, renderHook } = await import("@testing-library/react");
    const { useTerminalTabs } = await import("../terminalTabs");
    const current = makeTab("p1");
    current.panes.p1!.lastAgentId = "kimi-code";
    useStore.getState().setTerminalTabs([current]);
    useStore.getState().setActiveTabId(current.id);
    const { result } = renderHook(() => useTerminalTabs());
    let created!: TerminalTab;
    await act(async () => { created = await result.current.createTab(); });
    expect(created.panes[created.activePaneId]!.lastAgentId).toBe("");
    expect(current.panes.p1!.lastAgentId).toBe("kimi-code");
  });

  it("新 split 显式以未知 Agent 类型启动,不复制源 pane", async () => {
    const { act, renderHook } = await import("@testing-library/react");
    const { useTerminalTabs } = await import("../terminalTabs");
    const current = makeTab("p1");
    current.panes.p1!.lastAgentId = "kimi-code";
    useStore.getState().setTerminalTabs([current]);
    useStore.getState().setActiveTabId(current.id);
    const { result } = renderHook(() => useTerminalTabs());
    let newPaneId: string | null = null;
    await act(async () => { newPaneId = await result.current.splitPane("row"); });
    const tab = useStore.getState().terminal.tabs[0]!;
    expect(tab.panes[newPaneId!]!.lastAgentId).toBe("");
    expect(tab.panes.p1!.lastAgentId).toBe("kimi-code");
  });
});
