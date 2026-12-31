// channelTabTitles.ts(2026-09-06,任务 6):pane 展示标签快照 → Rust
// channel_set_tab_titles 的推送逻辑测试。
// 覆盖:boot 全量推一次、标题变化 500ms debounce 合并、签名去重(非身份
// 变化不重复推)、失败静默且签名不更新(下次变化重试)、collectTabTitles
// 的 customTitle 优先 / sanitize 兜底 / 空标题回退 paneId。
// 2026-10-01(授权卡片可辨识标签):推送值 = agentTabLabel 组合标签
// (实例 ID + 项目/cwd 尾段),cwd 成为标签分量 —— cwd 变化合法触发
// 重推;runningAgents 登记变化(实例把手)也触发重推。
import { beforeEach, describe, expect, it, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import { useStore } from "../store";
import {
  collectTabTitles,
  startChannelTabTitlesSync,
  __resetChannelTabTitlesForTests,
} from "../channelTabTitles";
import {
  applyAgentStatusSnapshot,
  __resetRunningAgentsForTests,
} from "../runningAgents";

/** 塞一个最小 tab(单 pane;tabId/paneId/title 可分别指定,覆盖
 *  split pane(paneId ≠ tab.id)与重命名(customTitle)场景)。 */
function seedTab(
  tabId: string,
  paneId: string,
  paneTitle: string,
  customTitle?: string,
): void {
  useStore.setState((s) => ({
    terminal: {
      ...s.terminal,
      tabs: [
        ...s.terminal.tabs,
        {
          id: tabId,
          layout: { kind: "leaf", paneId },
          panes: {
            [paneId]: {
              id: paneId,
              sessionId: `s-${paneId}`,
              title: paneTitle,
              cwd: "~",
              hasForeground: false,
              status: "alive" as const,
              createdAt: 1,
            },
          },
          activePaneId: paneId,
          createdAt: 1,
          ...(customTitle !== undefined ? { customTitle } : {}),
        },
      ],
    },
  }));
}

function titlesCalls(): unknown[][] {
  return invokeMock.mock.calls.filter((c) => c[0] === "channel_set_tab_titles");
}

describe("channelTabTitles", () => {
  beforeEach(() => {
    __resetChannelTabTitlesForTests();
    __resetRunningAgentsForTests();
    useStore.setState(useStore.getInitialState());
  });

  it("collectTabTitles:按 paneId 投影,customTitle 优先,标题过 sanitize,空标题回退 paneId", () => {
    seedTab("tab-1", "pane-1", "kimi-code\x07 运行中"); // OSC 残渣兜底清洗
    seedTab("tab-2", "pane-2", "zsh", "  前端服务  "); // 重命名优先
    seedTab("tab-3", "pane-3", "   "); // 空标题回退 paneId(2026-10-01 起与桌面卡片同口径)
    expect(collectTabTitles()).toEqual([
      ["pane-1", "kimi-code 运行中"],
      ["pane-2", "前端服务"],
      ["pane-3", "pane-3"],
    ]);
  });

  it("start 即全量推一次(boot 快照)", () => {
    seedTab("tab-1", "pane-1", "kimi-code");
    startChannelTabTitlesSync();
    expect(titlesCalls()).toHaveLength(1);
    expect(titlesCalls()[0]![1]).toEqual({
      args: { titles: [["pane-1", "kimi-code"]] },
    });
  });

  it("幂等:重复 start 不重复订阅、不重复推", () => {
    seedTab("tab-1", "pane-1", "kimi-code");
    startChannelTabTitlesSync();
    startChannelTabTitlesSync();
    expect(titlesCalls()).toHaveLength(1);
  });

  it("标题变化经 500ms debounce 合并为一次推送", async () => {
    vi.useFakeTimers();
    try {
      seedTab("tab-1", "pane-1", "shell");
      startChannelTabTitlesSync();
      expect(titlesCalls()).toHaveLength(1);
      useStore.getState().setPaneTitle("pane-1", "kimi-code");
      useStore.getState().setPaneTitle("pane-1", "kimi-code: 修复测试");
      await vi.advanceTimersByTimeAsync(499);
      expect(titlesCalls()).toHaveLength(1); // 未到期不推
      await vi.advanceTimersByTimeAsync(1);
      expect(titlesCalls()).toHaveLength(2); // 两次变更合并为一次
      expect(titlesCalls()[1]![1]).toEqual({
        args: { titles: [["pane-1", "kimi-code: 修复测试"]] },
      });
    } finally {
      vi.useRealTimers();
    }
  });

  it("hasForeground 漂移签名不变不重复推;cwd 变化是标签分量,合法重推", async () => {
    vi.useFakeTimers();
    try {
      seedTab("tab-1", "pane-1", "kimi-code");
      startChannelTabTitlesSync();
      await vi.advanceTimersByTimeAsync(0); // 让 boot push 的 .then 落定签名
      expect(titlesCalls()).toHaveLength(1);
      useStore.getState().setPaneHasForeground("pane-1", true);
      await vi.advanceTimersByTimeAsync(1000);
      expect(titlesCalls()).toHaveLength(1); // 签名不变 → 不推
      // 2026-10-01:cwd 尾段是组合标签的分量,cwd 变化 = 身份变化 → 推。
      useStore.getState().setPaneCwdById("pane-1", "~/project");
      await vi.advanceTimersByTimeAsync(500);
      expect(titlesCalls()).toHaveLength(2);
      expect(titlesCalls()[1]![1]).toEqual({
        args: { titles: [["pane-1", "kimi-code · project"]] },
      });
    } finally {
      vi.useRealTimers();
    }
  });

  it("runningAgents 登记变化触发重推,标签带实例把手(2026-10-01)", async () => {
    vi.useFakeTimers();
    try {
      seedTab("tab-1", "pane-1", "kimi");
      startChannelTabTitlesSync();
      await vi.advanceTimersByTimeAsync(0);
      expect(titlesCalls()).toHaveLength(1);
      // 实例登记(tabs 引用不变,只有 runningAgents 内存态变)也要推:
      // 否则 IM 侧标签停在裸标题,与侧栏把手对不上。
      applyAgentStatusSnapshot([
        {
          tab_id: "pane-1",
          agent_id: "kimi-code",
          display_name: "Kimi Code",
          state: "idle",
          excerpt: "",
          options: [],
        },
      ]);
      await vi.advanceTimersByTimeAsync(500);
      expect(titlesCalls()).toHaveLength(2);
      expect(titlesCalls()[1]![1]).toEqual({
        args: { titles: [["pane-1", "Kimi Code #1"]] },
      });
    } finally {
      vi.useRealTimers();
    }
  });

  it("推送失败静默且签名不更新:下次标题变化重试", async () => {
    vi.useFakeTimers();
    try {
      seedTab("tab-1", "pane-1", "shell");
      invokeMock.mockRejectedValueOnce(new Error("ipc down")); // boot push 失败
      startChannelTabTitlesSync();
      await vi.advanceTimersByTimeAsync(0); // 落定 rejection(catch 吞掉)
      expect(titlesCalls()).toHaveLength(1);
      // 签名未更新:标题变化后重新推
      useStore.getState().setPaneTitle("pane-1", "kimi-code");
      await vi.advanceTimersByTimeAsync(500);
      expect(titlesCalls()).toHaveLength(2);
      expect(titlesCalls()[1]![1]).toEqual({
        args: { titles: [["pane-1", "kimi-code"]] },
      });
    } finally {
      vi.useRealTimers();
    }
  });

  it("tab 关闭后快照随之缩小(全量替换语义)", async () => {
    vi.useFakeTimers();
    try {
      seedTab("tab-1", "pane-1", "one");
      seedTab("tab-2", "pane-2", "two");
      startChannelTabTitlesSync();
      await vi.advanceTimersByTimeAsync(0);
      expect(titlesCalls()[0]![1]).toEqual({
        args: {
          titles: [
            ["pane-1", "one"],
            ["pane-2", "two"],
          ],
        },
      });
      useStore.setState((s) => ({
        terminal: {
          ...s.terminal,
          tabs: s.terminal.tabs.filter((t) => t.id !== "tab-2"),
        },
      }));
      await vi.advanceTimersByTimeAsync(500);
      expect(titlesCalls()).toHaveLength(2);
      expect(titlesCalls()[1]![1]).toEqual({
        args: { titles: [["pane-1", "one"]] },
      });
    } finally {
      vi.useRealTimers();
    }
  });
});
