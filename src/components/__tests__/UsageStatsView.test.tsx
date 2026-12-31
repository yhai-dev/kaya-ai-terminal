// UsageStatsView 组件测试(2026-10-21,Token 用量统计 Task 8):
//   - agent 过滤 chip:选中 chat 后其它 agent 的行消失;
//   - 天/周/月切换在前端重分桶,不重发 IPC(usage_stats_query 仍只调一次);
//   - 统计口径脚注(spec §3.2f:辅助调用不计入)必须渲染;
//   - provider_id 经模型库翻成供应商名,builtin 走 i18n 特判。
// usageStatsQuery 用 vi.mock 预置(零 IPC);i18n 由 src/test/setup.ts
// 从 zh-CN JSON 目录直读。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import UsageStatsView from "../settings/models/UsageStatsView";
import { useStore } from "../../lib/store";
import { usageStatsQuery } from "../../lib/usageStats";
import type { ModelProvider } from "../../lib/modelLibrary";

vi.mock("../../lib/usageStats", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../lib/usageStats")>();
  return {
    ...mod,
    usageStatsQuery: vi.fn(async () => ({
      days: [
        {
          date: "2026-10-20",
          source: "chat",
          agent: "chat",
          provider_id: "builtin",
          model_id: "default",
          prompt_tokens: 10,
          completion_tokens: 5,
          total_tokens: 15,
          requests: 1,
        },
        {
          date: "2026-10-21",
          source: "gateway",
          agent: "claude-code",
          provider_id: "p_1",
          model_id: "m-x",
          prompt_tokens: 20,
          completion_tokens: 8,
          total_tokens: 28,
          requests: 2,
        },
      ],
    })),
  };
});

/** 库内 provider fixture:让 p_1 翻成中文供应商名。 */
const PROVIDER_P1: ModelProvider = {
  id: "p_1",
  name: "测试供应商",
  chat: {
    base_url: "https://example.com/v1",
    reasoning_model: null,
    thinking: "off",
    max_context_messages: 50,
  },
  anthropic: null,
  openai: null,
  models: [{ id: "m-x" }],
};

beforeEach(() => {
  // mock 跨用例累计调用数(setup 无全局 clearAllMocks)——每用例前清零,
  // 不依赖用例执行顺序(复审 Minor:放在某一条用例内清零,将来在它前面
  // 新增调用 usageStatsQuery 的用例会静默失真)。
  vi.mocked(usageStatsQuery).mockClear();
});

afterEach(() => {
  // 复位 store 时组件尚未卸载(全局 afterEach 的 cleanup 在本钩子之后跑),
  // 裸 setState 会触发一次组件外更新 → React `act(...)` 警告(2026-10-22
  // 复审 Minor:此前每条用例的 stderr 都有一条)。显式包 act。
  act(() => {
    useStore.setState({ modelLibraryProviders: [] });
  });
});

describe("UsageStatsView", () => {
  it("渲染汇总与 agent 过滤,切换 agent 后表格行变化", async () => {
    render(<UsageStatsView />);
    // 注:agent 名同时出现在 chip 与行里,getByText 会多匹配,用 getAllByText。
    await waitFor(() =>
      expect(screen.getAllByText(/claude-code/).length).toBeGreaterThan(0),
    );
    // 两行都在:chat/default 与 claude-code/m-x(模型名同时出现在表格行
    // 与总量区「按模型」行,用 getAllByText)。
    expect(screen.getAllByText(/default/).length).toBeGreaterThan(0);
    expect(screen.getAllByText(/m-x/).length).toBeGreaterThan(0);

    fireEvent.click(screen.getByTestId("agent-chip-chat"));
    await waitFor(() => {
      expect(screen.queryByText(/m-x/)).toBeNull();
      expect(screen.getAllByText(/default/).length).toBeGreaterThan(0);
    });
  });

  it("总量区:按模型 / 按 Agent 合计整个窗口期(2026-10-22)", async () => {
    useStore.setState({ modelLibraryProviders: [PROVIDER_P1] });
    render(<UsageStatsView />);
    await waitFor(() =>
      expect(screen.getByTestId("usage-totals")).toBeTruthy(),
    );
    // 按模型:builtin·default = 15 tokens / 1 次;测试供应商·m-x = 28 / 2 次
    // (「按模型」与「按 Agent」两列会渲染出相同数值文本,用 getAllByText)。
    expect(screen.getAllByText("15 tokens · 1 次请求").length).toBeGreaterThan(0);
    expect(screen.getAllByText("28 tokens · 2 次请求").length).toBeGreaterThan(0);
    // 两个维度标题都在
    expect(screen.getByText("按模型")).toBeTruthy();
    expect(screen.getByText("按 Agent")).toBeTruthy();
    // 过滤到 chat 后,总量区同步收窄(m-x 的 28/2 消失)
    fireEvent.click(screen.getByTestId("agent-chip-chat"));
    await waitFor(() => {
      expect(screen.queryByText("28 tokens · 2 次请求")).toBeNull();
      expect(screen.getAllByText("15 tokens · 1 次请求").length).toBeGreaterThan(0);
    });
  });

  it("天/周/月切换不重发 IPC,前端重分桶", async () => {
    render(<UsageStatsView />);
    await waitFor(() => expect(usageStatsQuery).toHaveBeenCalledTimes(1));
    // 先等首拉落定再切桶:否则 setRows 会在用例结束后才落地,触发
    // React `act(...)` 警告(2026-10-22 复审 Minor).
    await waitFor(() =>
      expect(screen.getAllByText("2026-10-20").length).toBeGreaterThan(0),
    );

    fireEvent.click(screen.getByTestId("period-week"));
    // 2026-10-20 / 2026-10-21 同属以 2026-10-19(周一)起桶的 ISO 周
    // (两行各一个元素,用 getAllByText)。
    await waitFor(() =>
      expect(screen.getAllByText("2026-10-19").length).toBeGreaterThan(0),
    );

    fireEvent.click(screen.getByTestId("period-month"));
    await waitFor(() => expect(screen.getAllByText("2026-10").length).toBeGreaterThan(0));

    expect(usageStatsQuery).toHaveBeenCalledTimes(1);
  });

  it("展示统计口径脚注(spec §3.2f 辅助调用不计入)", async () => {
    render(<UsageStatsView />);
    await waitFor(() => expect(screen.getByText(/辅助调用/)).toBeTruthy());
    // 脚注首帧即渲染,但首次查询的 setRows 这时还没落定 —— 等它落定,避免
    // 用例结束后更新 state 触发 React `act(...)` 警告。
    await waitFor(() =>
      expect(screen.getAllByText(/claude-code/).length).toBeGreaterThan(0),
    );
  });

  it("usage_stats_query reject:不崩溃,渲染空态(零计数)", async () => {
    // 降级路径(2026-10-22 复审 Minor):查询失败只清空数据,页面照常
    // 渲染空态与脚注,不抛错。
    vi.mocked(usageStatsQuery).mockImplementationOnce(async () => {
      throw new Error("io");
    });
    render(<UsageStatsView />);
    await waitFor(() =>
      expect(document.querySelector(".usage-empty")?.textContent).toBe(
        "暂无用量数据",
      ),
    );
    // 零计数:不渲染总量区与表格行;汇总行仍在(0 tokens / 0 次请求)。
    expect(screen.queryByTestId("usage-totals")).toBeNull();
    expect(screen.getByText(/0 tokens · 0 次请求/)).toBeTruthy();
    expect(screen.getByText(/辅助调用/)).toBeTruthy();
  });

  it("provider_id 经模型库翻成供应商名,builtin / cli 特判", async () => {
    useStore.setState({ modelLibraryProviders: [PROVIDER_P1] });
    render(<UsageStatsView />);
    // 「供应商 · 模型」同时出现在表格行与总量区,用 getAllByText。
    await waitFor(() =>
      expect(screen.getAllByText(/测试供应商 · m-x/).length).toBeGreaterThan(0),
    );
    expect(screen.getAllByText(/内置 · default/).length).toBeGreaterThan(0);
  });

  it("勾选「按 Agent 分组」后出现分组头(复审 Minor:分组分支原无断言)", async () => {
    render(<UsageStatsView />);
    await waitFor(() =>
      expect(screen.getAllByText(/claude-code/).length).toBeGreaterThan(0),
    );
    // 未勾选时无 <h4> 分组头
    expect(document.querySelector("section h4")).toBeNull();

    fireEvent.click(screen.getByTestId("usage-group-by-agent"));
    await waitFor(() => {
      const headers = [...document.querySelectorAll("section h4")].map(
        (h) => h.textContent,
      );
      // 两个 agent 各一个分组头
      expect(headers).toContain("chat");
      expect(headers).toContain("claude-code");
    });
  });
});
