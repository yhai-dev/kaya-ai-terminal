// v22 multi-tab terminal migration tests
// v31: tab 新 shape —— title/cwd/sessionId/hasForeground/status 下沉到
// pane;tab = { id, layout, panes, activePaneId, createdAt }。旧测试的
// 断言路径从 tabs[0].<field> 平移到 tabs[0].panes[<id>].<field>,语义不变。
import { describe, it, expect, beforeEach } from "vitest";
import { useStore, tabEffectiveTitle, type TerminalTab } from "../store";

type StorePersist = {
  persist: {
    getOptions: () => {
      migrate: (s: unknown, v: number) => unknown;
      partialize: (s: unknown) => Record<string, unknown>;
    };
  };
};

describe("store v21→v22 migration — terminal tabs", () => {
  // Get the real migrate and partialize functions from the store
  const migrate = (state: unknown) =>
    (useStore as unknown as StorePersist).persist.getOptions().migrate(state, 21);
  const partialize = (state: unknown) =>
    (useStore as unknown as StorePersist).persist.getOptions().partialize(state);

  const baseState = {
    llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m", reasoningModel: "r", thinking: false, maxContextMessages: 50 },
    shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
  };

  describe("migrate", () => {
    it("v21 sessionId wraps as first tab with status=pending (round-100 D1)", () => {
      // round-100 (2026-07-09): fresh-install and v21→v22 wrap paths
      // both produce status="pending" so Terminal.tsx::mount effect's
      // D1 path creates the PTY at MEASURED cols/rows. Pre-round-100
      // these produced status="alive" and App.tsx::boot called
      // createShellSession WITHOUT cols/rows, leaving Claude Code /
      // htop / btop with the 200×50 fallback for the first ~200ms of
      // PTY life — visible as wrap on the welcome banner.
      //
      // v31: 包装产物是单 pane tab,tab.id === pane.id。
      const v21State = { ...baseState, shell: { ...baseState.shell, sessionId: "s_abc123", cwd: "~/proj" } };
      const result = migrate(v21State) as any;
      expect(result.terminal.tabs).toHaveLength(1);
      expect(result.terminal.tabs[0].id).toBe("s_abc123");
      expect(result.terminal.activeTabId).toBe("s_abc123");
      expect(result.terminal.tabs[0].layout).toEqual({ kind: "leaf", paneId: "s_abc123" });
      expect(result.terminal.tabs[0].activePaneId).toBe("s_abc123");
      const pane = result.terminal.tabs[0].panes["s_abc123"];
      expect(pane.sessionId).toBe(""); // runtime-only
      expect(pane.cwd).toBe("~/proj");
      // round-100: pending so D1 takes over on first mount
      expect(pane.status).toBe("pending");
      expect(pane.hasForeground).toBe(false);
    });

    it("empty sessionId creates one fresh tab with status=pending", () => {
      const v21State = { ...baseState, shell: { ...baseState.shell, sessionId: "", cwd: "~/.kaya" } };
      const result = migrate(v21State) as any;
      expect(result.terminal.tabs).toHaveLength(1);
      expect(result.terminal.activeTabId).toBeTruthy();
      const tab = result.terminal.tabs[0];
      // v31: fresh install 也是单 pane tab,tab.id === pane.id
      expect(tab.layout).toEqual({ kind: "leaf", paneId: tab.id });
      expect(tab.activePaneId).toBe(tab.id);
      expect(tab.panes[tab.id].sessionId).toBe("");
      expect(tab.panes[tab.id].status).toBe("pending");
    });

    it("v31 split-pane tab payload (upgrading to v32) preserves layout + both panes", () => {
      // 2026-08-14 回归:04b9aac 升 persist v32 后,v31 shape 的 payload
      // 第一次走 migrate。此前的 wrap 逻辑把 v31 split tab 错包成单
      // pane tab(layout/其余 pane 全丢)—— e2e panes.spec.ts
      // "boot 还原持久化双 pane tab(v31 shape)" 捕获。
      const v31Tab = {
        id: "tab_seed_1",
        layout: {
          kind: "split", id: "split_seed_1", dir: "row", ratio: 0.5,
          first: { kind: "leaf", paneId: "tab_seed_1" },
          second: { kind: "leaf", paneId: "pane_seed_b" },
        },
        panes: {
          tab_seed_1: { id: "tab_seed_1", title: "shell", createdAt: 1, cwd: "~/.kaya", status: "alive" },
          pane_seed_b: { id: "pane_seed_b", title: "build", createdAt: 2, cwd: "~/proj/app", status: "dead" },
        },
        activePaneId: "tab_seed_1",
        createdAt: 1,
      };
      const v31State = { ...baseState, terminal: { tabs: [v31Tab], activeTabId: "tab_seed_1" } };
      const result = migrate(v31State) as any;
      const tab = result.terminal.tabs[0];
      expect(result.terminal.activeTabId).toBe("tab_seed_1");
      // split layout 原样保留(修复前被 wrap 成单 leaf)
      expect(tab.layout).toEqual(v31Tab.layout);
      expect(tab.activePaneId).toBe("tab_seed_1");
      expect(Object.keys(tab.panes).sort()).toEqual(["pane_seed_b", "tab_seed_1"]);
      // alive → pending(D1 boot 重建 PTY);dead 原样保留;
      // runtime 字段清空;各 pane 自己的 cwd 保留
      expect(tab.panes.tab_seed_1.status).toBe("pending");
      expect(tab.panes.tab_seed_1.sessionId).toBe("");
      expect(tab.panes.tab_seed_1.hasForeground).toBe(false);
      expect(tab.panes.tab_seed_1.cwd).toBe("~/.kaya");
      expect(tab.panes.pane_seed_b.status).toBe("dead");
      expect(tab.panes.pane_seed_b.cwd).toBe("~/proj/app");
    });

    it("preserves llm config through migration", () => {
      const v21State = { ...baseState, llm: { ...baseState.llm, model: "deepseek-chat" } };
      const result = migrate(v21State) as any;
      expect(result.llm.model).toBe("deepseek-chat");
    });
  });

  describe("partialize", () => {
    it("strips runtime-only fields per pane — sessionId not persisted", () => {
      const state = {
        llm: { provider: "openai-compatible", baseUrl: "", apiKey: "", model: "", reasoningModel: "", thinking: false, maxContextMessages: 50 },
        shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
        messages: [],
        searchProviders: [],
        terminal: {
          tabs: [{
            id: "t1",
            layout: { kind: "leaf", paneId: "p1" },
            panes: {
              p1: {
                id: "p1",
                sessionId: "s_xyz",
                title: "build",
                cwd: "/tmp",
                hasForeground: true,
                status: "alive",
                createdAt: 1234567890,
              },
            },
            activePaneId: "p1",
            createdAt: 1234567890,
          }],
          activeTabId: "t1",
        },
      };
      const partial = partialize(state) as any;
      const pane = partial.terminal.tabs[0].panes["p1"];
      expect(pane.sessionId).toBeUndefined();
      // round-89: cwd is now persisted (was runtime-only pre-v23) so
      // a tab opened in ~/projects/myapp reopens in the same dir
      // after Cmd+Q.
      expect(pane.cwd).toBe("/tmp");
      expect(pane.hasForeground).toBeUndefined();
      expect(pane.id).toBe("p1");
      expect(pane.title).toBe("build");
      expect(pane.createdAt).toBe(1234567890);
      // v31: tab 级字段
      expect(partial.terminal.tabs[0].id).toBe("t1");
      expect(partial.terminal.tabs[0].layout).toEqual({ kind: "leaf", paneId: "p1" });
      expect(partial.terminal.tabs[0].activePaneId).toBe("p1");
      expect(partial.terminal.activeTabId).toBe("t1");
    });

    it("drops shell.sessionId from persisted shape (v22)", () => {
      const state = {
        llm: { provider: "openai-compatible", baseUrl: "", apiKey: "", model: "", reasoningModel: "", thinking: false, maxContextMessages: 50 },
        shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
        messages: [],
        searchProviders: [],
        terminal: { tabs: [], activeTabId: "" },
      };
      const partial = partialize(state);
      expect((partial as any).shell).toBeTruthy();
      expect((partial as any).shell.sessionId).toBeUndefined();
      expect((partial as any).shell.shell).toBe("/bin/zsh");
      expect((partial as any).shell.cwd).toBe("~/.kaya");
    });
  });
});

// v40 (2026-09-02 tab 重命名 + 定时任务数据层):renameTab /
// tabEffectiveTitle / schedules 持久化 shape。
function makeTab(id: string, customTitle?: string): TerminalTab {
  return {
    id,
    layout: { kind: "leaf", paneId: id },
    panes: {
      [id]: { id, sessionId: "", title: "shell", cwd: "/tmp",
              hasForeground: false, status: "alive", createdAt: 1 },
    },
    activePaneId: id,
    createdAt: 1,
    ...(customTitle !== undefined ? { customTitle } : {}),
  };
}

// v46(2026-09-19)起有项目标签;v51(2026-09-21)从 tab 级下沉 pane 级 ——
// 同 tab 双窗格跑两个项目时必须能各自命名(v46-50 挂 tab 的缺陷:tab 内
// 所有 pane 共享一份,改一个等于改全部)。setPaneProject / project 持久化
// shape / migrate 摊分的测试都在此。与 renameTab/customTitle 同构
// (trim/64 截断/空串删字段),重名不预检。
/** 双窗格 tab 种子(paneId ≠ tabId,pane 级寻址的功能本体场景)。 */
function makeSplitTab(id: string, pa: string, pb: string): TerminalTab {
  const pane = (pid: string) => ({
    id: pid, sessionId: "", title: "shell", cwd: "/tmp",
    hasForeground: false, status: "alive" as const, createdAt: 1,
  });
  return {
    id,
    layout: {
      kind: "split", id: `${id}_sp`, dir: "row", ratio: 0.5,
      first: { kind: "leaf", paneId: pa }, second: { kind: "leaf", paneId: pb },
    },
    panes: { [pa]: pane(pa), [pb]: pane(pb) },
    activePaneId: pa,
    createdAt: 1,
  };
}

describe("setPaneProject / project(v46 起,v51 下沉 pane 级)", () => {
  beforeEach(() => {
    useStore.setState({
      terminal: { tabs: [makeTab("t1"), makeTab("t2")], activeTabId: "t1" },
    });
  });

  it("setPaneProject 写入归一化后的 project(trim);同 tab 另一 pane 不受影响", () => {
    useStore.setState({
      terminal: { tabs: [makeSplitTab("tS", "p1a", "p1b")], activeTabId: "tS" },
    });
    useStore.getState().setPaneProject("p1a", "  官网改版  ");
    const t = useStore.getState().terminal.tabs[0]!;
    expect(t.panes["p1a"]!.project).toBe("官网改版");
    // 同 tab 双窗格各自命名:p1b 不跟随(v51 的功能本体)。
    expect("project" in t.panes["p1b"]!).toBe(false);
  });

  it("setPaneProject 空串/空白/undefined → 删除 project 字段", () => {
    useStore.getState().setPaneProject("t1", "官网改版");
    useStore.getState().setPaneProject("t1", "   ");
    let t1 = useStore.getState().terminal.tabs.find((t) => t.id === "t1")!;
    expect("project" in t1.panes["t1"]!).toBe(false);
    // undefined 同样清除(不留 project: "")。
    useStore.getState().setPaneProject("t1", "官网改版");
    useStore.getState().setPaneProject("t1", undefined);
    t1 = useStore.getState().terminal.tabs.find((t) => t.id === "t1")!;
    expect("project" in t1.panes["t1"]!).toBe(false);
  });

  it("setPaneProject 超过 64 个 code point 截断,不切孤代理(emoji 边界)", () => {
    // 与 renameTab 同款边界:63 个 ASCII + 1 个 emoji + 溢出 ——
    // String.slice 会把 emoji 切成孤代理;normalizeProject 按 [...s] 切。
    useStore.getState().setPaneProject("t1", `${"a".repeat(63)}😀${"b".repeat(10)}`);
    const pane = () =>
      useStore.getState().terminal.tabs.find((t) => t.id === "t1")!.panes["t1"]!;
    expect(pane().project).toBe(`${"a".repeat(63)}😀`);
    expect([...pane().project!]).toHaveLength(64); // 64 个 code point
    expect(pane().project).not.toContain("b");
    // 纯 ASCII 超长按 64 截。
    useStore.getState().setPaneProject("t1", "x".repeat(100));
    expect(pane().project).toBe("x".repeat(64));
  });

  it("project 进 partialize(pane 级;tab 级不再持久化)", () => {
    // 照抄 customTitle 的 partialize 锁(R5-K6):删掉 partialize 里
    // pane 的 `project: p.project` 一行其余测试照绿,这里是唯一锁。
    const partialize = useStore.persist.getOptions().partialize!;
    useStore.setState({
      terminal: { tabs: [makeTab("t1")], activeTabId: "t1" },
    });
    try {
      useStore.getState().setPaneProject("t1", "官网改版");
      const p = partialize(useStore.getState() as never) as {
        terminal: {
          tabs: Array<{ project?: string; panes: Record<string, { project?: string }> }>;
        };
      };
      expect(p.terminal.tabs[0]!.panes["t1"]!.project).toBe("官网改版");
      // v51:tab 级 project 已从持久化 shape 移除。
      expect("project" in p.terminal.tabs[0]!).toBe(false);
    } finally {
      useStore.setState({
        terminal: { tabs: [makeTab("t1")], activeTabId: "t1" },
      });
    }
  });

  it("migrate v50→v51:tab 级 project 摊开写进每个尚无 project 的 pane,不覆写已有 pane 级;脏值过归一化;tab 级字段不回落", () => {
    // 锁 v31+ 重建分支(mappedTabs + revivePane)对 project 的摊分/透传 ——
    // 防下次 version bump 改写该分支时静默丢掉项目标签。
    const migrate = useStore.persist.getOptions().migrate!;
    const split = makeSplitTab("tS", "pa", "pb") as unknown as Record<string, unknown>;
    (split.panes as Record<string, Record<string, unknown>>)["pa"]!.project = "已有";
    const oldState = {
      terminal: {
        tabs: [
          // 单 pane tab:tab 级 project → 摊到唯一 pane(trim 后)。
          { ...makeTab("t1"), project: "  官网改版  " },
          // 超长 → 截断后摊。
          { ...makeTab("t2"), project: "y".repeat(10_000) },
          // 全空白 → 不摊。
          { ...makeTab("t3"), project: "   " },
          // 双 pane:已有 pane 级 project 不被覆写,缺省的补上。
          { ...split, project: "官网" },
        ],
        activeTabId: "t1",
      },
      tasks: [],
    };
    const migrated = migrate(oldState as never, 50) as {
      terminal: {
        tabs: Array<{ id: string; project?: string; panes: Record<string, { project?: string }> }>;
      };
    };
    const find = (id: string) =>
      migrated.terminal.tabs.find((t) => t.id === id)!;
    expect(find("t1").panes["t1"]!.project).toBe("官网改版"); // trim 后摊到唯一 pane
    expect(find("t2").panes["t2"]!.project).toBe("y".repeat(64)); // 超长截断
    expect("project" in find("t3").panes["t3"]!).toBe(false); // 全空白 → 不摊
    // tab 级字段不回落(v51 起 project 只在 pane 上)。
    expect("project" in find("t1")).toBe(false);
    // 双 pane:已有 pane 级 project 不被 tab 级覆写;缺省的补上。
    expect(find("tS").panes["pa"]!.project).toBe("已有");
    expect(find("tS").panes["pb"]!.project).toBe("官网");
  });
});

describe("renameTab / tabEffectiveTitle(v40)", () => {
  beforeEach(() => {
    useStore.setState({
      terminal: { tabs: [makeTab("t1"), makeTab("t2")], activeTabId: "t1" },
    });
  });

  it("renameTab 写入 customTitle;tabEffectiveTitle 优先自定义名", () => {
    useStore.getState().renameTab("t1", "  构建机  ");
    const t1 = useStore.getState().terminal.tabs.find((t) => t.id === "t1")!;
    expect(t1.customTitle).toBe("构建机"); // trim 后写入
    expect(tabEffectiveTitle(t1)).toBe("构建机");
  });

  it("renameTab 空串 → 删除 customTitle 字段,有效名回落 pane 标题", () => {
    useStore.getState().renameTab("t1", "构建机");
    useStore.getState().renameTab("t1", "   ");
    const t1 = useStore.getState().terminal.tabs.find((t) => t.id === "t1")!;
    expect("customTitle" in t1).toBe(false);
    expect(tabEffectiveTitle(t1)).toBe("shell");
  });

  it("无自定义名时 tabEffectiveTitle 回落 active pane 标题", () => {
    const t2 = useStore.getState().terminal.tabs.find((t) => t.id === "t2")!;
    expect(tabEffectiveTitle(t2)).toBe("shell");
  });

  it("renameTab 超过 64 字符截断(F12 双保险;TabStrip input 另有 maxLength)", () => {
    useStore.getState().renameTab("t1", `  ${"x".repeat(100)}  `);
    const t1 = useStore.getState().terminal.tabs.find((t) => t.id === "t1")!;
    expect(t1.customTitle).toBe("x".repeat(64));
  });

  it("renameTab 截断按 code point 计,不切孤代理(R2-G3 emoji 边界)", () => {
    // 63 个 ASCII + 1 个 emoji(2 个 UTF-16 单元)+ 溢出:第 64 个
    // UTF-16 单元恰是 emoji 的高位代理 —— String.slice(0, 64) 会把它
    // 切成孤代理持久化;normalizeCustomTitle 按 [...s] 切,emoji 完整保留。
    useStore.getState().renameTab("t1", `${"a".repeat(63)}😀${"b".repeat(10)}`);
    const t1 = useStore.getState().terminal.tabs.find((t) => t.id === "t1")!;
    expect(t1.customTitle).toBe(`${"a".repeat(63)}😀`);
    expect([...t1.customTitle!]).toHaveLength(64); // 64 个 code point
    // 反向:第 64 个 code point 之后的内容被丢掉(10 个 b 不残留)
    expect(t1.customTitle).not.toContain("b");
  });

  it("migrate v39→v40:旧 payload 缺 schedules 补 [],已有值保留", () => {
    const migrate = useStore.persist.getOptions().migrate!;
    const oldState = { terminal: { tabs: [], activeTabId: "" }, tasks: [] };
    const migrated = migrate(oldState as never, 39) as {
      schedules: unknown[];
    };
    expect(migrated.schedules).toEqual([]);
  });

  it("migrate v39→v40:v31+ shape 的 tab 带 customTitle → 重建后保留", () => {
    // 锁 v31+ 重建分支(mappedTabs 的 layout/panes 路径)对 customTitle
    // 的透传 —— 防下次 version bump 改写该分支时静默丢掉用户的重命名。
    const migrate = useStore.persist.getOptions().migrate!;
    const oldState = {
      terminal: {
        tabs: [makeTab("t1", "构建机")],
        activeTabId: "t1",
      },
      tasks: [],
    };
    const migrated = migrate(oldState as never, 39) as {
      terminal: { tabs: Array<{ id: string; customTitle?: string }> };
    };
    const t1 = migrated.terminal.tabs.find((t) => t.id === "t1")!;
    expect(t1.customTitle).toBe("构建机");
  });

  it("migrate v39→v40:重建分支的脏 customTitle 同样过归一化(R2-G2)", () => {
    // 脏 payload 的 10k 字符 customTitle 不能原样复活 —— 重建是第三条
    // 写入路径,F12 的 64 上限在此也生效;空白串归一为删字段。
    const migrate = useStore.persist.getOptions().migrate!;
    const oldState = {
      terminal: {
        tabs: [
          makeTab("t1", "x".repeat(10_000)),
          makeTab("t2", "   "),
        ],
        activeTabId: "t1",
      },
      tasks: [],
    };
    const migrated = migrate(oldState as never, 39) as {
      terminal: { tabs: Array<{ id: string; customTitle?: string }> };
    };
    const t1 = migrated.terminal.tabs.find((t) => t.id === "t1")!;
    expect(t1.customTitle).toBe("x".repeat(64));
    const t2 = migrated.terminal.tabs.find((t) => t.id === "t2")!;
    expect("customTitle" in t2).toBe(false); // 空白串 → 删字段回落 pane 标题
  });

  it("migrate v39→v40:payload 已有 schedules → 原样保留(防覆盖方向)", () => {
    // 上面只断言了缺省补 [];这条锁「已有任务列表不被 migrate 清空」。
    const migrate = useStore.persist.getOptions().migrate!;
    const task = {
      id: "sch-1",
      kind: "interval",
      prompt: "跑测试",
      intervalMinutes: 30,
      enabled: true,
      createdAt: 1,
    };
    const oldState = {
      terminal: { tabs: [], activeTabId: "" },
      tasks: [],
      schedules: [task],
    };
    const migrated = migrate(oldState as never, 39) as {
      schedules: unknown[];
    };
    expect(migrated.schedules).toEqual([task]);
  });

  it("schedules 进 partialize(持久化 shape 含该字段)", () => {
    // R3-H10:不能只 toEqual([]) —— 那只锁了 key 存在;setState 一条
    // schedule 后断言透传,锁「partialize 不丢字段值」。
    const partialize = useStore.persist.getOptions().partialize!;
    const sched = {
      id: "sch-p1", prompt: "巡检", kind: "interval" as const,
      intervalMinutes: 10, enabled: true, createdAt: 1,
    };
    useStore.setState({ schedules: [sched] });
    try {
      const p = partialize(useStore.getState() as never) as {
        schedules: unknown[];
      };
      expect(p.schedules).toEqual([sched]);
    } finally {
      useStore.setState({ schedules: [] });
    }
  });

  it("customTitle 进 partialize(重命名跨重启保留的功能本体,R5-K6)", () => {
    // 删掉 partialize 里 `customTitle: t.customTitle` 一行此前全部测试
    // 照绿 —— 这是重命名持久化的唯一测试锁。
    const partialize = useStore.persist.getOptions().partialize!;
    useStore.setState({
      terminal: { tabs: [makeTab("t1")], activeTabId: "t1" },
    });
    try {
      useStore.getState().renameTab("t1", "构建机");
      const p = partialize(useStore.getState() as never) as {
        terminal: { tabs: Array<{ customTitle?: string }> };
      };
      expect(p.terminal.tabs[0]!.customTitle).toBe("构建机");
    } finally {
      useStore.setState({
        terminal: { tabs: [makeTab("t1")], activeTabId: "t1" },
      });
    }
  });

  it("migrate v39→v40:schedules 类型防御(F3)—— 非数组 → [];脏元素滤掉、好元素保留", () => {
    // 脏 payload(手工篡改的 localStorage):非数组 / 元素缺 id/prompt/
    // kind —— 修复前原样透传会让 SettingsSchedules .map 崩溃、调度器
    // 每 60s unhandled rejection。对齐 channelAllowlist 元素级过滤先例。
    const migrate = useStore.persist.getOptions().migrate!;
    const good = {
      id: "sch-1", kind: "interval", prompt: "跑测试",
      intervalMinutes: 30, enabled: true, createdAt: 1,
    };
    const goodDaily = {
      id: "sch-2", kind: "daily", prompt: "日报",
      dailyTime: "09:00", enabled: true, createdAt: 2,
    };
    const base = { terminal: { tabs: [], activeTabId: "" }, tasks: [] };
    // 非数组 → []
    const notArray = migrate(
      { ...base, schedules: "oops" } as never, 39,
    ) as { schedules: unknown[] };
    expect(notArray.schedules).toEqual([]);
    // 脏元素(非对象 / 缺 id / 缺 prompt / kind 非法)逐元素滤掉
    const mixed = migrate(
      {
        ...base,
        schedules: [
          good,
          42,
          null,
          { kind: "interval", prompt: "缺 id", enabled: true, createdAt: 3 },
          { id: "sch-3", kind: "interval", enabled: true, createdAt: 4 },
          { id: "sch-4", kind: "weekly", prompt: "坏 kind", enabled: true, createdAt: 5 },
          goodDaily,
        ],
      } as never,
      39,
    ) as { schedules: unknown[] };
    expect(mixed.schedules).toEqual([good, goodDaily]);
  });

  it("migrate v39→v40:schedules 空 prompt(含全空白)任务整条滤掉(R5-K5)", () => {
    // shape 滤器原先 `typeof "" === "string"` 放行空 prompt 任务 ——
    // 每个周期 fire 空 host 回合白白消耗配额。
    const migrate = useStore.persist.getOptions().migrate!;
    const good = {
      id: "sch-ok", kind: "interval", prompt: "跑测试",
      intervalMinutes: 30, enabled: true, createdAt: 1,
    };
    const base = { terminal: { tabs: [], activeTabId: "" }, tasks: [] };
    const migrated = migrate(
      {
        ...base,
        schedules: [
          good,
          { id: "sch-e1", kind: "interval", prompt: "",
            intervalMinutes: 30, enabled: true, createdAt: 2 },
          { id: "sch-e2", kind: "daily", prompt: "   ",
            dailyTime: "09:00", enabled: true, createdAt: 3 },
        ],
      } as never,
      39,
    ) as { schedules: unknown[] };
    expect(migrated.schedules).toEqual([good]);
  });

  it("migrate v39→v40:schedules 元素收口 enabled/createdAt(R2-G5)", () => {
    // 脏真值 enabled("yes" 等)fail-closed 归一 false(不 fire,UI
    // checkbox 拿到真 boolean);createdAt 缺失/非有限 number 补当前
    // 时间戳(isDue 的 interval 基准不能是脏值)。
    const migrate = useStore.persist.getOptions().migrate!;
    const base = { terminal: { tabs: [], activeTabId: "" }, tasks: [] };
    const before = Date.now();
    const migrated = migrate(
      {
        ...base,
        schedules: [
          { id: "sch-1", kind: "interval", prompt: "a",
            intervalMinutes: 30, enabled: "yes", createdAt: 1 },
          { id: "sch-2", kind: "daily", prompt: "b",
            dailyTime: "09:00", enabled: 1 }, // createdAt 缺失
          { id: "sch-3", kind: "interval", prompt: "c",
            intervalMinutes: 30, enabled: true, createdAt: "oops" },
        ],
      } as never,
      39,
    ) as { schedules: Array<{ id: string; enabled: unknown; createdAt: unknown }> };
    const after = Date.now();
    const [s1, s2, s3] = migrated.schedules;
    expect(s1!.enabled).toBe(false); // "yes" → false(fail-closed)
    expect(s1!.createdAt).toBe(1); // 合法值保留
    expect(s2!.enabled).toBe(false); // 1 → false(严格 === true)
    expect(typeof s2!.createdAt).toBe("number"); // 缺失 → 补当前时间
    expect(s2!.createdAt as number).toBeGreaterThanOrEqual(before);
    expect(s2!.createdAt as number).toBeLessThanOrEqual(after);
    expect(s3!.enabled).toBe(true);
    expect(typeof s3!.createdAt).toBe("number"); // 非 number → 补当前时间
    expect(s3!.createdAt as number).toBeGreaterThanOrEqual(before);
  });

  it("migrate v39→v40:schedules 元素收口 lastRunAt 删字段(R3-H7,关键字段删后转 R4-J2 整条滤除)", () => {
    // lastRunAt 非有限 number → 删字段后任务仍合法,条目保留;
    // intervalMinutes / dailyTime 被删的元素已升级为 R4-J2 僵尸任务
    // 整条滤除(见下一条用例),此处只锁「删字段但条目存活」的分支。
    const migrate = useStore.persist.getOptions().migrate!;
    const base = { terminal: { tabs: [], activeTabId: "" }, tasks: [] };
    const migrated = migrate(
      {
        ...base,
        schedules: [
          { id: "sch-2", kind: "interval", prompt: "b",
            intervalMinutes: 30, lastRunAt: Number.POSITIVE_INFINITY,
            enabled: true, createdAt: 2 },
          { id: "sch-4", kind: "daily", prompt: "d",
            dailyTime: "09:00", lastRunAt: 123, enabled: true, createdAt: 4 },
        ],
      } as never,
      39,
    ) as unknown as { schedules: Array<Record<string, unknown>> };
    const [s2, s4] = migrated.schedules;
    expect(migrated.schedules).toHaveLength(2);
    expect("lastRunAt" in s2!).toBe(false); // Infinity → 删,条目保留
    // 合法值原样保留
    expect(s4!.dailyTime).toBe("09:00");
    expect(s4!.lastRunAt).toBe(123);
  });

  it("migrate v39→v40:永不可 fire 的僵尸任务整条滤掉(R4-J2)", () => {
    // interval 缺/非法 intervalMinutes、daily 缺/非法 dailyTime 的元素
    // isDue 侧 fail-closed 永不 fire,留在列表里只会显示「每  分钟」/
    // 「每天  」残句 —— migrate 条目级收口整条滤掉;合法元素保留。
    const migrate = useStore.persist.getOptions().migrate!;
    const base = { terminal: { tabs: [], activeTabId: "" }, tasks: [] };
    const good = {
      id: "sch-ok-1", kind: "interval", prompt: "a",
      intervalMinutes: 30, enabled: true, createdAt: 1,
    };
    const goodDaily = {
      id: "sch-ok-2", kind: "daily", prompt: "b",
      dailyTime: "09:00", enabled: true, createdAt: 2,
    };
    const migrated = migrate(
      {
        ...base,
        schedules: [
          good,
          { id: "z1", kind: "interval", prompt: "缺 intervalMinutes",
            enabled: true, createdAt: 3 },
          { id: "z2", kind: "interval", prompt: "intervalMinutes=0",
            intervalMinutes: 0, enabled: true, createdAt: 4 },
          { id: "z3", kind: "interval", prompt: "intervalMinutes<1",
            intervalMinutes: 0.5, enabled: true, createdAt: 5 },
          { id: "z4", kind: "interval", prompt: "intervalMinutes 非 number",
            intervalMinutes: "30", enabled: true, createdAt: 6 },
          { id: "z5", kind: "interval", prompt: "intervalMinutes NaN",
            intervalMinutes: Number.NaN, enabled: true, createdAt: 7 },
          { id: "z6", kind: "daily", prompt: "缺 dailyTime",
            enabled: true, createdAt: 8 },
          { id: "z7", kind: "daily", prompt: "dailyTime 越界",
            dailyTime: "25:00", enabled: true, createdAt: 9 },
          { id: "z8", kind: "daily", prompt: "dailyTime 分钟越界",
            dailyTime: "9:99", enabled: true, createdAt: 10 },
          { id: "z9", kind: "daily", prompt: "dailyTime 非 string",
            dailyTime: 930, enabled: true, createdAt: 11 },
          goodDaily,
        ],
      } as never,
      39,
    ) as unknown as { schedules: Array<Record<string, unknown>> };
    expect(migrated.schedules).toEqual([good, goodDaily]);
  });
});
