// usageStats.ts 的单元测试(2026-10-21,Token 用量统计 Task 7):
// 分桶 / 聚合 / 过滤 / 分组纯函数 + usage_stats_query 命令包装 wire shape。
import { beforeEach, describe, expect, it } from "vitest";
import { invokeMock } from "../../test/setup";
import {
  aggregateByAgent,
  aggregateByModel,
  aggregateUsage,
  bucketKey,
  isSpecialProvider,
  listAgents,
  usageStatsQuery,
  type UsageDayRow,
} from "../usageStats";

function row(partial: Partial<UsageDayRow>): UsageDayRow {
  return {
    date: "2026-10-21",
    source: "chat",
    agent: "chat",
    provider_id: "builtin",
    model_id: "default",
    prompt_tokens: 0,
    completion_tokens: 0,
    total_tokens: 0,
    requests: 1,
    ...partial,
  };
}

describe("usageStatsQuery", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    invokeMock.mockResolvedValue({ days: [] });
  });

  it("缺省 from/to 传 null(对应 Rust Option<String>::None)", async () => {
    await usageStatsQuery();
    expect(invokeMock).toHaveBeenCalledWith("usage_stats_query", {
      from: null,
      to: null,
    });
  });

  it("显式 from/to 原样透传(顶层参数,同名)", async () => {
    invokeMock.mockResolvedValueOnce({ days: [row({})] });
    const out = await usageStatsQuery("2026-10-01", "2026-10-21");
    expect(invokeMock).toHaveBeenCalledWith("usage_stats_query", {
      from: "2026-10-01",
      to: "2026-10-21",
    });
    expect(out.days).toHaveLength(1);
  });
});

describe("bucketKey", () => {
  it("day 原样返回", () => {
    expect(bucketKey("2026-10-21", "day")).toBe("2026-10-21");
  });
  it("week 归到 ISO 周周一(2026-10-21 是周三 → 10-19)", () => {
    expect(bucketKey("2026-10-21", "week")).toBe("2026-10-19");
    // 周日 2026-10-25 仍属于 10-19 这周
    expect(bucketKey("2026-10-25", "week")).toBe("2026-10-19");
    // 跨年周:2026-01-01 是周四,周一在 2025-12-29
    expect(bucketKey("2026-01-01", "week")).toBe("2025-12-29");
  });
  it("month 取 YYYY-MM", () => {
    expect(bucketKey("2026-10-21", "month")).toBe("2026-10");
  });
});

describe("aggregateUsage", () => {
  const rows = [
    row({ date: "2026-10-19", agent: "chat", total_tokens: 10, requests: 1 }),
    row({ date: "2026-10-20", agent: "chat", total_tokens: 20, requests: 2 }),
    row({ date: "2026-10-21", agent: "claude-code", total_tokens: 5, requests: 1 }),
  ];
  it("按周分桶聚合同 agent", () => {
    const out = aggregateUsage(rows, "week", null);
    expect(out).toHaveLength(2);
    const chat = out.find((b) => b.agent === "chat")!;
    expect(chat.bucket).toBe("2026-10-19");
    expect(chat.total_tokens).toBe(30);
    expect(chat.requests).toBe(3);
  });
  it("agent 过滤", () => {
    const out = aggregateUsage(rows, "day", new Set(["claude-code"]));
    expect(out).toHaveLength(1);
    expect(out[0].agent).toBe("claude-code");
  });
  it("prompt/completion 一并累加", () => {
    const out = aggregateUsage(
      [
        row({ prompt_tokens: 3, completion_tokens: 4, total_tokens: 7 }),
        row({ prompt_tokens: 1, completion_tokens: 2, total_tokens: 3 }),
      ],
      "day",
      null,
    );
    expect(out).toHaveLength(1);
    expect(out[0].prompt_tokens).toBe(4);
    expect(out[0].completion_tokens).toBe(6);
    expect(out[0].total_tokens).toBe(10);
  });
  it("排序:bucket 升序 → agent 字母序 → total_tokens 降序", () => {
    const out = aggregateUsage(
      [
        row({ date: "2026-10-20", agent: "codex", total_tokens: 1 }),
        row({ date: "2026-10-20", agent: "chat", total_tokens: 9 }),
        row({ date: "2026-10-19", agent: "zzz", total_tokens: 100 }),
      ],
      "day",
      null,
    );
    expect(out.map((b) => [b.bucket, b.agent])).toEqual([
      ["2026-10-19", "zzz"],
      ["2026-10-20", "chat"],
      ["2026-10-20", "codex"],
    ]);
  });
  it("同 bucket 同 agent 时按 total_tokens 降序(第三排序键)", () => {
    // 前两键打平时才走到 total 降序 —— 少这条用例,降序被写成升序测试也绿。
    const out = aggregateUsage(
      [
        row({ provider_id: "p_aaaa", total_tokens: 5 }),
        row({ provider_id: "p_bbbb", total_tokens: 50 }),
      ],
      "day",
      null,
    );
    expect(out.map((b) => b.provider_id)).toEqual(["p_bbbb", "p_aaaa"]);
  });
  it("分段边界不同的行不串桶(Map key 带分隔符)", () => {
    // 不带分隔符时 "chat"+"x"+"yz" 与 "chat"+"xy"+"z" 拼出同一字符串,
    // 两行会被错误合并;带分隔符后必须分成两桶。
    const out = aggregateUsage(
      [
        row({ agent: "chat", provider_id: "x", model_id: "yz", total_tokens: 10 }),
        row({ agent: "chat", provider_id: "xy", model_id: "z", total_tokens: 100 }),
      ],
      "day",
      null,
    );
    expect(out).toHaveLength(2);
    const a = out.find((b) => b.provider_id === "x")!;
    const b = out.find((b) => b.provider_id === "xy")!;
    expect(a.model_id).toBe("yz");
    expect(a.total_tokens).toBe(10);
    expect(b.model_id).toBe("z");
    expect(b.total_tokens).toBe(100);
  });
});

describe("listAgents", () => {
  it("chat/cli 在前,其余字母序去重", () => {
    const agents = listAgents([
      row({ agent: "codex" }),
      row({ agent: "chat" }),
      row({ agent: "claude-code" }),
      row({ agent: "cli" }),
      row({ agent: "codex" }),
    ]);
    expect(agents).toEqual(["chat", "cli", "claude-code", "codex"]);
  });
  it("没有 chat/cli 时纯字母序", () => {
    expect(listAgents([row({ agent: "codex" }), row({ agent: "claude-code" })])).toEqual([
      "claude-code",
      "codex",
    ]);
  });
});

describe("provider 展示辅助", () => {
  it("isSpecialProvider:builtin / cli / custom 为特殊", () => {
    expect(isSpecialProvider("builtin")).toBe(true);
    expect(isSpecialProvider("cli")).toBe(true);
    expect(isSpecialProvider("custom")).toBe(true);
    expect(isSpecialProvider("p_1a2b3c4d")).toBe(false);
  });
});

describe("窗口期总量聚合(2026-10-22)", () => {
  const rows = [
    row({
      date: "2026-10-19",
      agent: "chat",
      provider_id: "builtin",
      model_id: "default",
      total_tokens: 10,
      requests: 1,
    }),
    row({
      date: "2026-10-20",
      agent: "claude-code",
      provider_id: "p_1",
      model_id: "m-x",
      total_tokens: 20,
      requests: 2,
    }),
    row({
      date: "2026-10-21",
      agent: "claude-code",
      provider_id: "p_1",
      model_id: "m-x",
      total_tokens: 8,
      requests: 1,
    }),
    row({
      date: "2026-10-21",
      agent: "claude-code",
      provider_id: "p_1",
      model_id: "m-y",
      total_tokens: 5,
      requests: 1,
    }),
  ];

  it("aggregateByModel:跨天合计同 (provider, model),total_tokens 降序", () => {
    const out = aggregateByModel(rows, null);
    expect(out).toEqual([
      { provider_id: "p_1", model_id: "m-x", total_tokens: 28, requests: 3 },
      { provider_id: "builtin", model_id: "default", total_tokens: 10, requests: 1 },
      { provider_id: "p_1", model_id: "m-y", total_tokens: 5, requests: 1 },
    ]);
  });

  it("aggregateByModel:尊重 agent 过滤集", () => {
    const out = aggregateByModel(rows, new Set(["chat"]));
    expect(out).toEqual([
      { provider_id: "builtin", model_id: "default", total_tokens: 10, requests: 1 },
    ]);
  });

  it("aggregateByAgent:跨模型合计同 agent,total_tokens 降序", () => {
    const out = aggregateByAgent(rows, null);
    expect(out).toEqual([
      { agent: "claude-code", total_tokens: 33, requests: 4 },
      { agent: "chat", total_tokens: 10, requests: 1 },
    ]);
  });

  it("aggregateByAgent:尊重 agent 过滤集", () => {
    const out = aggregateByAgent(rows, new Set(["claude-code"]));
    expect(out).toEqual([{ agent: "claude-code", total_tokens: 33, requests: 4 }]);
  });
});


it("非法日期不生成 NaN 或归一到另一个日历日", () => {
  for (const date of ["unknown", "garbage", "2026-02-31", "2026-13-01"]) {
    for (const period of ["day", "week", "month"] as const) expect(bucketKey(date, period)).toBe("");
  }
});
