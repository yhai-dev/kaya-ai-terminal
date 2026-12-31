// src/lib/__tests__/pane-labels-sync.test.ts
// 2026-09-24(分层上下文 v2,spec §3.3):pane 项目标签 → Rust 注册表
// (pane_labels_sync)。paneProjectLabels 投影 + startPaneLabelsSync
// 三触发路径(boot 直推 / tabs 变化 1s debounce / agent 出现重发)。
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

vi.mock("../agents", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../agents")>();
  return { ...mod, paneLabelsSync: vi.fn().mockResolvedValue(undefined) };
});

// 2026-11-21(非法序号防御):注册表写入路径都经 narrowInstanceNumber,但
// paneProjectLabels 直读存量的 instanceNumber —— 用真实投影函数验证
// 非法值(NaN / 0)被省去,合法项与同条项目标签仍在整批输出。包装
// getRunningAgent 只为植入「损坏的存量条目」这一种测试前置态,投影
// 函数本身保持生产实现。
vi.mock("../runningAgents", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../runningAgents")>();
  return {
    ...mod,
    getRunningAgent: (paneId: string) => {
      const real = mod.getRunningAgent(paneId);
      if (real && (paneId === "p-nan" || paneId === "p-zero")) {
        return {
          ...real,
          instanceNumber: paneId === "p-nan" ? Number.NaN : 0,
        };
      }
      return real;
    },
  };
});

import { paneProjectLabels, startPaneLabelsSync } from "../llm";
import { paneLabelsSync } from "../agents";
import { applyInteractionEvent, __resetRunningAgentsForTests } from "../runningAgents";
import { useStore } from "../store";
import type { TerminalTab } from "../store";

// fixture 字段以 store.ts 的真实 TerminalPane/TerminalTab 形状为准
// (sessionId/hasForeground 是 pane 必填 runtime 字段,tab 必填 createdAt)。
function tabWithProject(paneId: string, project?: string): TerminalTab {
  return {
    id: "tab-1",
    layout: { kind: "leaf", paneId },
    panes: {
      [paneId]: {
        id: paneId,
        sessionId: "",
        title: "zsh",
        cwd: "/tmp",
        hasForeground: false,
        status: "alive",
        createdAt: Date.now(),
        ...(project ? { project } : {}),
      },
    },
    activePaneId: paneId,
    createdAt: Date.now(),
  };
}

describe("paneProjectLabels", () => {
  it("拍平 tabs→panes,project 非空才进 wire,trim 后空串剔除", () => {
    const tabs = [
      tabWithProject("p1", "文档站"),
      tabWithProject("p2"),
      tabWithProject("p3", "   "),
    ];
    expect(paneProjectLabels(tabs)).toEqual([{ tab_id: "p1", project: "文档站" }]);
  });
});

// 2026-11-16(远端实例序号同源投影):pane_labels_sync 同时承载本机展示
// 序号 —— 没有项目标签的本机 Agent 也必须产生条目(序号与标签相互独立),
// 远端合成 pane 的条目不得回写。
describe("paneProjectLabels 本机实例序号", () => {
  beforeEach(() => {
    __resetRunningAgentsForTests();
  });
  // 使用例自身不把运行中条目泄漏给后续 describe(后续用例假定 p1 首次出现)。
  afterEach(() => {
    __resetRunningAgentsForTests();
  });

  it("没有项目标签的本机 Agent 只携带本机序号", () => {
    useStore.setState((s) => ({ terminal: { ...s.terminal, tabs: [tabWithProject("p1")] } }));
    applyInteractionEvent({
      kind: "agent_appeared",
      tab_id: "p1",
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    expect(paneProjectLabels([tabWithProject("p1")])).toEqual([
      { tab_id: "p1", instance_number: 1 },
    ]);
  });

  it("项目标签与本机序号共存于同一条目", () => {
    useStore.setState((s) => ({ terminal: { ...s.terminal, tabs: [tabWithProject("p1", "文档站")] } }));
    applyInteractionEvent({
      kind: "agent_appeared",
      tab_id: "p1",
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    expect(paneProjectLabels([tabWithProject("p1", "文档站")])).toEqual([
      { tab_id: "p1", project: "文档站", instance_number: 1 },
    ]);
  });

  it("远端来源(origin 非空)的条目不同步成序号", () => {
    useStore.setState((s) => ({ terminal: { ...s.terminal, tabs: [tabWithProject("p1")] } }));
    applyInteractionEvent(
      { kind: "agent_appeared", tab_id: "p1", agent_id: "kimi-code", excerpt: "", options: [] },
      { deviceId: "dev-b", deviceName: "公司 PC" },
      { instanceNumber: 4 },
    );
    expect(paneProjectLabels([tabWithProject("p1")])).toEqual([]);
  });

  it("非法本机序号只省略编号:有标签的 pane 仍输出标签,无标签的整项省去", () => {
    useStore.setState((s) => ({
      terminal: {
        ...s.terminal,
        tabs: [
          tabWithProject("p1", "文档站"),
          tabWithProject("p-nan", "坏号项目"),
          tabWithProject("p-zero"),
        ],
      },
    }));
    for (const pane of ["p1", "p-nan", "p-zero"]) {
      applyInteractionEvent({
        kind: "agent_appeared",
        tab_id: pane,
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
    }
    // p-nan / p-zero 的存量序号被测试包装损坏:编号段被省去,但 p-nan
    // 的项目标签必须留在同一条目;p-zero 既无合法编号也无标签,整项
    // 省去;合法项 p1 的编号与标签都不受影响,整批一次输出。
    expect(
      paneProjectLabels([
        tabWithProject("p1", "文档站"),
        tabWithProject("p-nan", "坏号项目"),
        tabWithProject("p-zero"),
      ]),
    ).toEqual([
      { tab_id: "p1", project: "文档站", instance_number: 1 },
      { tab_id: "p-nan", project: "坏号项目" },
    ]);
  });
});

describe("startPaneLabelsSync", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    // fake timers 必须先于 setState:单例订阅在 test 1 已挂上且不可复位,
    // 此后每次 setState 都会 schedule() 一颗 1s debounce timer —— 真实定时器
    // 会泄漏到后续用例(CI 高负载 stall >1s 即假失败,时序三反模式 §1)。
    vi.useFakeTimers();
    useStore.setState((s) => ({
      terminal: { ...s.terminal, tabs: [tabWithProject("p1", "文档站")] },
    }));
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("启动立即推一帧", () => {
    startPaneLabelsSync();
    expect(paneLabelsSync).toHaveBeenCalledWith([{ tab_id: "p1", project: "文档站" }]);
  });

  // 以下两条依赖上面「启动立即推一帧」已完成的单例注册(startPaneLabelsSync
  // 内部去重,重复调用 no-op,订阅在首次启动时已挂上)。
  it("tabs 引用变化走 1s debounce 重推", () => {
    vi.useFakeTimers();
    startPaneLabelsSync();
    useStore.setState((s) => ({
      terminal: { ...s.terminal, tabs: [tabWithProject("p2", "新标签")] },
    }));
    // debounce 窗口内不推
    expect(paneLabelsSync).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1100);
    expect(paneLabelsSync).toHaveBeenCalledWith([{ tab_id: "p2", project: "新标签" }]);
  });

  it("agent 出现时重发(注册表只写已有条目,靠重发回填标签与序号)", () => {
    vi.useFakeTimers();
    startPaneLabelsSync();
    applyInteractionEvent({
      kind: "agent_appeared",
      tab_id: "p1",
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
    });
    expect(paneLabelsSync).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1100);
    // 本机序号在 agent 出现时才存在,同一次重发把它带进注册表。
    expect(paneLabelsSync).toHaveBeenCalledWith([
      { tab_id: "p1", project: "文档站", instance_number: 1 },
    ]);
  });
});
