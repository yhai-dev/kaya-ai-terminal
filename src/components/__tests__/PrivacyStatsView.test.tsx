// PrivacyStatsView:组合筛选、搜索、聚合明细、遮罩与选择性清空。
import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import PrivacyStatsView from "../settings/gateway/PrivacyStatsView";
import {
  gatewayPrivacyClear,
  gatewayPrivacyRecords,
  gatewayPrivacyStats,
  gatewayRequestEvents,
  gatewayRequestStats,
} from "../../lib/gatewayPrivacy";
import { askConfirm } from "../../lib/confirmDialog";
import { toast } from "../../lib/toast";
import { invokeMock } from "../../test/setup";
import type {
  PrivacyRecord,
  PrivacyStats,
  RequestEvent,
  RequestStats,
} from "../../lib/gatewayPrivacy";

const STATS: PrivacyStats = {
  by_category: [
    { category: "email", action: "tokenized", count: 2 },
    { category: "entropy-string", action: "warned", count: 20 },
  ],
  by_day: [
    { date: "2026-10-21", category: "email", action: "tokenized", count: 2 },
  ],
  by_agent: [
    { agent: "claude-code", category: "email", action: "tokenized", count: 2 },
  ],
  by_route: [
    { route_entry: "p_1:m-x", category: "email", action: "tokenized", count: 2 },
  ],
  by_action: [
    { action: "tokenized", count: 2, unique: 1 },
    { action: "warned", count: 20, unique: 4 },
  ],
  restored_records: 1,
  restore_events: 1,
  total: 22,
};

const RECORD_R1: PrivacyRecord = {
  record_type: "tokenize",
  id: "r1",
  ts: "2026-10-21T10:00:00.000Z",
  agent: "claude-code",
  route_entry: "p_1:m-x",
  category: "email",
  action: "tokenized",
  original: "user-2xBl68hk@example.com",
  token: "kaytok_email_AAA",
  restore_count: 1,
  last_restore_ts: "2026-10-21T11:00:00.000Z",
  occurrences: 3,
  first_seen: "2026-10-20T10:00:00.000Z",
  last_seen: "2026-10-21T10:00:00.000Z",
};

const RECORD_R2: PrivacyRecord = {
  record_type: "tokenize",
  id: "r2",
  ts: "2026-10-21T12:00:00.000Z",
  agent: "claude-code",
  route_entry: "p_1:m-x",
  category: "phone",
  action: "warned",
  original: "13857305224",
  restore_count: 0,
  last_restore_ts: "2026-10-21T12:30:00.000Z",
  occurrences: 1,
  first_seen: "2026-10-21T12:00:00.000Z",
  last_seen: "2026-10-21T12:00:00.000Z",
};

/** v2 明细(带九个可选诊断维度)。 */
const RECORD_V2: PrivacyRecord = {
  ...RECORD_R1,
  id: "r3",
  category: "deepseek-key",
  action: "tokenized",
  // Minor 10(fix round 1):夹具用「明显假的」形态,避开 secret 扫描器 ——
  // `sk-` + 高熵尾部会被误判成真凭据。
  original: "sk-test-fixture-not-a-real-key",
  token: "kaytok_secret_QQQ",
  schema_version: 2,
  request_id: "req-fixture-0001",
  app_version: "3.2.1",
  rule_version: "gateway-privacy-actions-v2",
  protocol: "chat",
  field_path: "messages[0].content",
  content_kind: "prose",
  confidence: "named_secret",
  decision_reason: "named_secret_tokenized",
};

/** 旧明细(升级前写入):九个 v2 维度全部缺失,不得当成新规则结果。 */
const RECORD_LEGACY: PrivacyRecord = {
  record_type: "tokenize",
  id: "r-led",
  ts: "2026-10-20T09:00:00.000Z",
  agent: "codex",
  route_entry: "p_2:m-y",
  category: "email",
  action: "tokenized",
  original: "user-fX5L9ifw@example.com",
  restore_count: 0,
  occurrences: 1,
};

/** 零内容请求统计(wire snake_case)。 */
const REQUEST_STATS: RequestStats = {
  total: 10,
  transformed: 2,
  upstream_4xx: 1,
  restored_exact: 3,
};

/** 零内容请求事件:结构上只有维度与计数,没有任何内容字段。 */
const REQUEST_EVENT: RequestEvent = {
  schema_version: 1,
  request_id: "req-fixture-0001",
  ts: "2026-10-21T10:00:00.000Z",
  app_version: "3.2.1",
  rule_version: "gateway-privacy-actions-v2",
  agent: "claude-code",
  route_entry: "p_1:m-x",
  protocol: "chat",
  stream: true,
  transformed_fields: 2,
  category_counts: { email: 1, "deepseek-key": 1 },
  existing_placeholders: 1,
  media_preserved: 1,
  media_rejected: 2,
  restored_exact: 3,
  outcome: "completed",
  upstream_status: 200,
};

vi.mock("../../lib/gatewayPrivacy", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../lib/gatewayPrivacy")>();
  return {
    ...mod,
    gatewayPrivacyStats: vi.fn(async () => STATS),
    gatewayPrivacyRecords: vi.fn(async () => ({
      records: [RECORD_R1, RECORD_R2],
      total: 2,
      raw_total: 5,
      clearable_total: 5,
    })),
    gatewayPrivacyClear: vi.fn(async () => ({ cleared: 5 })),
    gatewayRequestStats: vi.fn(async () => REQUEST_STATS),
    gatewayRequestEvents: vi.fn(async () => ({
      events: [REQUEST_EVENT],
      total: 1,
    })),
  };
});

vi.mock("../../lib/confirmDialog", () => ({ askConfirm: vi.fn() }));
vi.mock("../../lib/toast", () => ({
  toast: { info: vi.fn(), error: vi.fn(), warning: vi.fn() },
}));

beforeEach(() => {
  // mockReset 而不是 mockClear:清掉上一个用例残留的 `mockImplementationOnce`
  // 队列。清空成功后现在会按当前筛选重查,某个用例若在消费完队列前失败,
  // 残留的「第二次空响应」会漏进下一个用例,造成与真实行为无关的假失败。
  vi.mocked(gatewayPrivacyStats).mockReset().mockResolvedValue(STATS);
  vi.mocked(gatewayPrivacyRecords).mockReset().mockResolvedValue({
    records: [RECORD_R1, RECORD_R2],
    total: 2,
    raw_total: 5,
    clearable_total: 5,
  });
  vi.mocked(gatewayPrivacyClear).mockReset().mockResolvedValue({ cleared: 5 });
  vi.mocked(gatewayRequestStats).mockReset().mockResolvedValue(REQUEST_STATS);
  vi.mocked(gatewayRequestEvents).mockReset().mockResolvedValue({
    events: [REQUEST_EVENT],
    total: 1,
  });
  vi.mocked(askConfirm).mockReset().mockResolvedValue(true);
  vi.mocked(toast.info).mockClear();
  vi.mocked(toast.error).mockClear();
  invokeMock.mockReset().mockImplementation(async (cmd, args) => cmd === "gateway_log_path" ? `/tmp/kaya-fixture/.kaya/gateway/${(args as {kind: string}).kind === "privacy" ? "privacy-events.jsonl" : "request-events.jsonl"}` : undefined);
});

function lastRecordFilters() {
  const calls = vi.mocked(gatewayPrivacyRecords).mock.calls;
  return calls.at(-1)?.[2];
}

function lastRequestStatsFilters() {
  const calls = vi.mocked(gatewayRequestStats).mock.calls;
  return calls.at(-1)?.[0];
}

function lastRequestEventsFilters() {
  const calls = vi.mocked(gatewayRequestEvents).mock.calls;
  return calls.at(-1)?.[2];
}

async function selectTokenizedFilter() {
  fireEvent.click(await screen.findByTestId("privacy-action-tokenized"));
  await waitFor(() => expect(lastRecordFilters()).toMatchObject({ action: "tokenized" }));
}

/** 正向清空要等当前筛选结果落定，查询发出时按钮仍可能禁用。 */
async function clearCurrentFilter() {
  const clear = await screen.findByTestId("privacy-clear");
  await waitFor(() => expect(clear).toBeEnabled());
  fireEvent.click(clear);
}

async function selectNamedRuleFilter() {
  fireEvent.change(await screen.findByTestId("privacy-confidence"), {
    target: { value: "named" },
  });
  await waitFor(() => expect(lastRecordFilters()).toMatchObject({ confidence: "named" }));
}

describe("PrivacyStatsView", () => {
  it("默认查看全部风险;模型与聚合次数可见,展开后显示首次出现和恢复时间", async () => {
    render(<PrivacyStatsView />);
    await waitFor(() => expect(screen.getByTestId("privacy-record-r1")).toBeTruthy());
    expect(lastRecordFilters()).toMatchObject({ confidence: undefined });
    expect(screen.getByTestId("record-model-r1").textContent).toBe("m-x");
    expect(screen.getByTestId("record-occurrences-r1").textContent).toBe("3");
    const originalCell = screen.getByTestId("record-original-r1");
    expect(originalCell.textContent).not.toBe(RECORD_R1.original);
    expect(screen.queryByTestId("record-first-seen-r1")).toBeNull();
    fireEvent.click(screen.getByTestId("privacy-record-r1"));
    expect(screen.getByTestId("record-first-seen-r1").textContent).toContain("2026-10-20");
    expect(screen.getByTestId("record-last-restore-r1").textContent).not.toBe("—");
    expect(screen.getByTestId("record-protection-r1").textContent).toBe(
      "原文已替换为令牌，上游只收到令牌，没有收到原文。",
    );
    expect(screen.getByTestId("record-restore-explanation-r1").textContent).toBe(
      "响应已还原 1 次，令牌已在响应中还原为原文。",
    );
    expect(screen.getByTestId("privacy-action-tokenized").textContent).toContain("已替换");
    await waitFor(() =>
      expect(screen.getByTestId("record-original-r1").textContent).toBe(
        "user-2xBl68hk@example.com",
      ),
    );
    fireEvent.click(screen.getByTestId("privacy-record-r1"));
    await waitFor(() =>
      expect(screen.getByTestId("record-original-r1").textContent).not.toBe(RECORD_R1.original),
    );
  });

  it("类别标签按标签所示类别 + 动作过滤;再次点击完整撤销并复位置信度", async () => {
    render(<PrivacyStatsView />);
    const category = await screen.findByTestId("privacy-category-email-tokenized");
    fireEvent.click(category);
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        category: "email",
        action: "tokenized",
      }),
    );

    fireEvent.click(screen.getByTestId("privacy-category-entropy-string-warned"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        category: "entropy-string",
        action: "warned",
        confidence: "heuristic",
      }),
    );

    fireEvent.click(screen.getByTestId("privacy-category-entropy-string-warned"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        category: undefined,
        action: undefined,
        confidence: undefined,
      }),
    );
  });

  it("高熵类别 chip 撤销时恢复用户此前显式选择的规则类型", async () => {
    render(<PrivacyStatsView />);
    fireEvent.change(await screen.findByTestId("privacy-confidence"), {
      target: { value: "named_secret" },
    });
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({ confidence: "named_secret" }),
    );

    fireEvent.click(screen.getByTestId("privacy-category-entropy-string-warned"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({ confidence: "heuristic" }),
    );
    fireEvent.click(screen.getByTestId("privacy-category-entropy-string-warned"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({ confidence: "named_secret" }),
    );
  });

  it("动作、Agent 与模型筛选都传入完整维度;动作标签自动放宽规则类型避免空列表", async () => {
    render(<PrivacyStatsView />);
    fireEvent.click(await screen.findByTestId("privacy-action-tokenized"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        action: "tokenized",
        confidence: undefined,
      }),
    );

    fireEvent.click(screen.getByTestId("privacy-action-warned"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        action: "warned",
        confidence: undefined,
      }),
    );

    // 反向:先 warned 再 tokenized 不得停在 heuristic(否则恒空)。
    fireEvent.click(screen.getByTestId("privacy-action-tokenized"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        action: "tokenized",
        confidence: undefined,
      }),
    );

    fireEvent.click(screen.getByTestId("privacy-agent-chip-claude-code"));
    await waitFor(() => expect(lastRecordFilters()).toMatchObject({ agent: "claude-code" }));

    fireEvent.change(screen.getByTestId("privacy-model"), { target: { value: "p_1:m-x" } });
    await waitFor(() => expect(lastRecordFilters()).toMatchObject({ routeEntry: "p_1:m-x" }));
  }, 15_000);

  it("先点类别标签再点动作标签:清掉类别与规则类型,列表与动作计数同口径", async () => {
    render(<PrivacyStatsView />);
    fireEvent.click(await screen.findByTestId("privacy-category-entropy-string-warned"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        category: "entropy-string",
        action: "warned",
        confidence: "heuristic",
      }),
    );

    fireEvent.click(screen.getByTestId("privacy-action-tokenized"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        action: "tokenized",
        category: undefined,
        confidence: undefined,
      }),
    );

    // 关掉动作时类别也一起清:不留「chip 不高亮、列表仍按类别过滤」。
    fireEvent.click(screen.getByTestId("privacy-action-tokenized"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        action: undefined,
        category: undefined,
      }),
    );
  });

  it("下拉框显式选的规则类型不被类别标签取消覆盖", async () => {
    render(<PrivacyStatsView />);
    fireEvent.change(screen.getByTestId("privacy-confidence"), {
      target: { value: "heuristic" },
    });
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({ confidence: "heuristic" }),
    );

    fireEvent.click(await screen.findByTestId("privacy-category-entropy-string-warned"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        category: "entropy-string",
        confidence: "heuristic",
      }),
    );

    fireEvent.click(screen.getByTestId("privacy-category-entropy-string-warned"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        category: undefined,
        confidence: "heuristic",
      }),
    );
  });

  it("搜索 250ms 防抖后按原文/令牌查询", async () => {
    render(<PrivacyStatsView />);
    fireEvent.change(screen.getByTestId("privacy-search"), { target: { value: "Needle" } });
    expect(vi.mocked(gatewayPrivacyRecords).mock.calls.at(-1)?.[2]?.query).toBeUndefined();
    await waitFor(() => expect(lastRecordFilters()).toMatchObject({ query: "Needle" }), {
      timeout: 1500,
    });
  });

  it("显式选低置信度后点具名类别标签:规则类型归位,不留恒空组合", async () => {
    render(<PrivacyStatsView />);
    fireEvent.change(screen.getByTestId("privacy-confidence"), {
      target: { value: "heuristic" },
    });
    await waitFor(() => expect(lastRecordFilters()).toMatchObject({ confidence: "heuristic" }));

    fireEvent.click(await screen.findByTestId("privacy-category-email-tokenized"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({ category: "email", confidence: "named" }),
    );
  });

  it("撤销具名类别标签时恢复点击前的规则类型", async () => {
    render(<PrivacyStatsView />);
    fireEvent.change(screen.getByTestId("privacy-confidence"), {
      target: { value: "heuristic" },
    });
    await waitFor(() => expect(lastRecordFilters()).toMatchObject({ confidence: "heuristic" }));

    fireEvent.click(await screen.findByTestId("privacy-category-email-tokenized"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({ category: "email", confidence: "named" }),
    );
    fireEvent.click(screen.getByTestId("privacy-category-email-tokenized"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        category: undefined,
        action: undefined,
        confidence: "heuristic",
      }),
    );
  });

  it("撤销动作标签时恢复高熵类别标签带入前的规则类型", async () => {
    render(<PrivacyStatsView />);
    fireEvent.click(await screen.findByTestId("privacy-category-entropy-string-warned"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        category: "entropy-string",
        action: "warned",
        confidence: "heuristic",
      }),
    );

    fireEvent.click(screen.getByTestId("privacy-action-warned"));
    await waitFor(() =>
      expect(lastRecordFilters()).toMatchObject({
        category: undefined,
        action: undefined,
        confidence: undefined,
      }),
    );
  });

  it("时间范围同时作用于统计与明细;分桶切换不重发统计", async () => {
    render(<PrivacyStatsView />);
    await waitFor(() => expect(gatewayPrivacyStats).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByTestId("privacy-period-week"));
    await waitFor(() => expect(screen.getAllByText("2026-10-19").length).toBeGreaterThan(0));
    fireEvent.click(screen.getByTestId("privacy-period-month"));
    await waitFor(() => expect(screen.getAllByText("2026-10").length).toBeGreaterThan(0));
    expect(gatewayPrivacyStats).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByTestId("privacy-range-7d"));
    await waitFor(() => expect(gatewayPrivacyStats).toHaveBeenCalledTimes(2));
    expect(vi.mocked(gatewayPrivacyStats).mock.calls.at(-1)?.[0]?.since).toBeTruthy();
    expect(lastRecordFilters()?.since).toBeTruthy();
  });

  it("清空当前筛选使用同一组条件,确认文案使用可清除记录数,清空后重查", async () => {
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1, RECORD_R2],
        total: 2,
        raw_total: 5,
        clearable_total: 5,
      }))
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1, RECORD_R2],
        total: 2,
        raw_total: 5,
        clearable_total: 5,
      }))
      .mockImplementationOnce(async () => ({
        records: [],
        total: 0,
        raw_total: 0,
        clearable_total: 0,
      }));
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    await selectTokenizedFilter();
    await clearCurrentFilter();
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledTimes(1));
    expect(vi.mocked(gatewayPrivacyClear).mock.calls[0][0]).toMatchObject({ action: "tokenized" });
    expect(vi.mocked(askConfirm).mock.calls[0][0].message).toBe(
      "确定清空当前筛选下可清除的 5 条原始记录?其余记录会保留,该操作不可恢复。",
    );
    await waitFor(() => expect(screen.queryByTestId("privacy-record-r1")).toBeNull());
  });

  it("可读 2 条但仅可删 1 条:确认用可删数,清空后按当前筛选重查", async () => {
    const valid: PrivacyRecord = { ...RECORD_R1, id: "valid" };
    const bad: PrivacyRecord = { ...RECORD_R1, id: "bad", ts: "2026-10-21-broken" };
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(async () => ({
        records: [valid, bad],
        total: 2,
        raw_total: 2,
        clearable_total: 1,
      }))
      .mockImplementationOnce(async () => ({
        records: [valid, bad],
        total: 2,
        raw_total: 2,
        clearable_total: 1,
      }))
      .mockImplementationOnce(async () => ({
        records: [bad],
        total: 1,
        raw_total: 1,
        clearable_total: 0,
      }));
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-valid");
    expect(screen.getByTestId("privacy-record-bad")).toBeTruthy();

    await selectTokenizedFilter();
    await clearCurrentFilter();
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledTimes(1));
    // 确认文案用可删数(1),不是视图原始数(2);按完整模板断言,防 2→1 假绿。
    expect(vi.mocked(askConfirm).mock.calls[0][0].message).toBe(
      "确定清空当前筛选下可清除的 1 条原始记录?其余记录会保留,该操作不可恢复。",
    );

    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(3));
    // 清空后统计也按当前时间范围重新拉取(不是只刷新明细)。
    await waitFor(() => expect(gatewayPrivacyStats).toHaveBeenCalledTimes(2));
    expect(screen.queryByTestId("privacy-record-valid")).toBeNull();
    expect(screen.getByTestId("privacy-record-bad")).toBeTruthy();
    expect(screen.getByTestId("privacy-list-summary").textContent).toContain("1");
    expect((screen.getByTestId("privacy-clear") as HTMLButtonElement).disabled).toBe(true);
  });

  it("清空在途时改筛选:无条件作废旧快照并用最新筛选重查", async () => {
    type RecordsPage = {
      records: PrivacyRecord[];
      total: number;
      raw_total: number;
      clearable_total: number;
    };
    let resolveClear!: (value: { cleared: number }) => void;
    let resolveStale!: (value: RecordsPage) => void;
    vi.mocked(gatewayPrivacyClear).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveClear = resolve;
        }),
    );
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1, RECORD_R2],
        total: 2,
        raw_total: 5,
        clearable_total: 5,
      }))
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1, RECORD_R2],
        total: 2,
        raw_total: 5,
        clearable_total: 5,
      }))
      // 删除落定前发出的新筛选查询(清空 resolve 时仍在途):含已删的 r2,
      // 属于「读先于删除写入」的旧快照。
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveStale = resolve;
          }),
      )
      // 清空 resolve 之后的重查(删除已落定):只剩 r1。
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1],
        total: 1,
        raw_total: 1,
        clearable_total: 1,
      }));
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r2");
    await selectTokenizedFilter();
    await clearCurrentFilter();
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledTimes(1));

    // 清空命令在途时改 Agent 筛选,第三个查询发出但尚未返回。
    fireEvent.click(screen.getByTestId("privacy-agent-chip-claude-code"));
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(3));

    await act(async () => {
      resolveClear({ cleared: 5 });
    });
    // 清空落定后必须无条件重查:第四个请求在删除 resolve 之后发出,且用的是
    // 最新筛选(不是清空开始时捕获的旧闭包)。
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(4));
    expect(vi.mocked(gatewayPrivacyRecords).mock.calls[3][2]).toMatchObject({
      agent: "claude-code",
    });

    // 删除前读到的在途新筛选快照(含已删的 r2)不得成为最终视图:它被清空
    // 后的重查代际作废。
    await act(async () => {
      resolveStale({
        records: [RECORD_R1, RECORD_R2],
        total: 2,
        raw_total: 2,
        clearable_total: 2,
      });
    });
    await waitFor(() => expect(screen.queryByTestId("privacy-record-r2")).toBeNull());
    expect(screen.getByTestId("privacy-record-r1")).toBeTruthy();
    // 视图不会卡在未就绪态:重查结果已落地(摘要可见)。
    expect(screen.getByTestId("privacy-list-summary")).toBeTruthy();
  });

  it("删除落定前返回的新筛选快照:清空后的重查会替换旧视图", async () => {
    let resolveClear!: (value: { cleared: number }) => void;
    let resolveFiltered!: (value: RecordsPage) => void;
    vi.mocked(gatewayPrivacyClear).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveClear = resolve;
        }),
    );
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1, RECORD_R2],
        total: 2,
        raw_total: 5,
        clearable_total: 5,
      }))
      .mockImplementationOnce(
        () => new Promise<RecordsPage>((resolve) => { resolveFiltered = resolve; }),
      )
      // 清空在途时改筛选后的查询,在删除写入之前读回(仍是旧快照,含 r2)。
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1, RECORD_R2],
        total: 2,
        raw_total: 2,
        clearable_total: 2,
      }))
      // 清空 resolve 之后的重查(删除已落定):只剩 r1。
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1],
        total: 1,
        raw_total: 1,
        clearable_total: 1,
      }));
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r2");
    await selectTokenizedFilter();
    expect(screen.getByTestId("privacy-clear")).toBeDisabled();
    resolveFiltered({
      records: [RECORD_R1, RECORD_R2],
      total: 2,
      raw_total: 5,
      clearable_total: 5,
    });
    await clearCurrentFilter();
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledTimes(1));

    fireEvent.click(screen.getByTestId("privacy-agent-chip-claude-code"));
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(3));
    // raw_total 从 5 变 2，证明新筛选快照已提交，而不只是查询已发出。
    await waitFor(() => expect(screen.getByTestId("privacy-list-summary")).toHaveTextContent(
      "2 条聚合记录 · 2 条原始记录",
    ));
    // 删除落定前返回的旧快照短暂上屏,仍含已被删除的 r2。
    expect(screen.getByTestId("privacy-record-r2")).toBeTruthy();

    await act(async () => {
      resolveClear({ cleared: 5 });
    });
    // 清空成功后的无条件重查发生在删除之后,旧快照被替换。
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(4));
    await waitFor(() => expect(screen.getByTestId("privacy-list-summary")).toHaveTextContent(
      "1 条聚合记录 · 1 条原始记录",
    ));
    await waitFor(() => expect(screen.queryByTestId("privacy-record-r2")).toBeNull());
    expect(screen.getByTestId("privacy-record-r1")).toBeTruthy();
    expect(screen.getByTestId("privacy-list-summary")).toBeTruthy();
  });

  it("默认筛选下仍提供清空全部入口,且不携带过滤条件", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    fireEvent.click(screen.getByTestId("privacy-clear-all"));
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledTimes(1));
    expect(vi.mocked(gatewayPrivacyClear).mock.calls[0][0]).toEqual({});
    expect(vi.mocked(askConfirm).mock.calls[0][0].message).toContain("不可恢复");
  });

  it("取消确认则不调清空命令", async () => {
    vi.mocked(askConfirm).mockResolvedValue(false);
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    await selectTokenizedFilter();
    await clearCurrentFilter();
    await waitFor(() => expect(askConfirm).toHaveBeenCalledTimes(1));
    expect(gatewayPrivacyClear).not.toHaveBeenCalled();
  });

  it("筛选态空表显示「当前筛选下没有记录」,不说成一条都没有", async () => {
    vi.mocked(gatewayPrivacyRecords).mockReset().mockResolvedValue({
      records: [],
      total: 0,
      raw_total: 0,
      clearable_total: 0,
    });
    render(<PrivacyStatsView />);
    await selectTokenizedFilter();
    await waitFor(() => expect(screen.getByTestId("privacy-empty")).toBeTruthy());
    expect(screen.getByTestId("privacy-empty").textContent).toBe("当前筛选下没有记录");
  });

  it("明细未返回前禁用「清空当前视图」,避免确认文案显示 0 条", async () => {
    type RecordsPage = {
      records: PrivacyRecord[];
      total: number;
      raw_total: number;
      clearable_total: number;
    };
    let resolveRecords!: (value: RecordsPage) => void;
    const pending = new Promise<RecordsPage>((resolve) => {
      resolveRecords = resolve;
    });
    vi.mocked(gatewayPrivacyRecords).mockReset().mockImplementation(() => pending);
    render(<PrivacyStatsView />);
    await selectTokenizedFilter();
    const clear = screen.getByTestId("privacy-clear") as HTMLButtonElement;
    expect(clear.disabled).toBe(true);

    resolveRecords({
      records: [RECORD_R1, RECORD_R2],
      total: 2,
      raw_total: 5,
      clearable_total: 4,
    });
    await waitFor(() => expect(clear.disabled).toBe(false));
  });

  it("明细拉取失败后禁点按筛选清空:条数不可信时不得让文案说 0 却删 N", async () => {
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1],
        total: 1,
        raw_total: 2,
        clearable_total: 2,
      }))
      .mockImplementationOnce(async () => {
        throw new Error("io");
      });
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    fireEvent.click(screen.getByTestId("privacy-action-tokenized"));
    await waitFor(() => expect(screen.getByTestId("privacy-load-error")).toBeTruthy());
    const clear = screen.getByTestId("privacy-clear") as HTMLButtonElement;
    expect(clear.disabled).toBe(true);
    // 未就绪时零计数摘要也不上屏(不把「查询失败」说成「没有记录」)。
    expect(screen.queryByTestId("privacy-list-summary")).toBeNull();
    expect(screen.queryByTestId("privacy-empty")).toBeNull();
  });

  it("刷新只重发一次统计与一次明细(靠 clock 重建,不双发)", async () => {
    render(<PrivacyStatsView />);
    await waitFor(() => expect(gatewayPrivacyStats).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(1));

    fireEvent.click(screen.getByTestId("privacy-refresh"));
    await waitFor(() => expect(gatewayPrivacyStats).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(2));

    // 留一个窗口,确认没有第二批请求混进来。
    await new Promise((resolve) => window.setTimeout(resolve, 50));
    expect(gatewayPrivacyStats).toHaveBeenCalledTimes(2);
    expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(2);
  });

  it("清空成功后清掉上一次加载失败的提示", async () => {
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(async () => {
        throw new Error("io");
      })
      .mockImplementationOnce(async () => ({
        records: [],
        total: 0,
        raw_total: 0,
        clearable_total: 0,
      }));
    render(<PrivacyStatsView />);
    await waitFor(() => expect(screen.getByTestId("privacy-load-error")).toBeTruthy());

    fireEvent.click(screen.getByTestId("privacy-clear-all"));
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.queryByTestId("privacy-load-error")).toBeNull());
    expect(screen.getByTestId("privacy-empty")).toBeTruthy();
  });

  it("统计拉取失败保留上次已知维度,并显示加载失败提示", async () => {
    vi.mocked(gatewayPrivacyStats)
      .mockImplementationOnce(async () => STATS)
      .mockImplementationOnce(async () => {
        throw new Error("io");
      });
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-agent-chip-claude-code");
    fireEvent.click(screen.getByTestId("privacy-range-7d"));
    await waitFor(() => expect(screen.getByTestId("privacy-stats-error")).toBeTruthy());
    // 失败不清空上次统计:Agent 下拉没有塌成一项。
    expect(screen.getByTestId("privacy-agent-chip-claude-code")).toBeTruthy();
  });

  it("筛选变化会重置展开态", async () => {
    render(<PrivacyStatsView />);
    const row = await screen.findByTestId("privacy-record-r1");
    fireEvent.click(row);
    await waitFor(() =>
      expect(screen.getByTestId("record-original-r1").textContent).toBe(
        "user-2xBl68hk@example.com",
      ),
    );
    fireEvent.click(screen.getByTestId("privacy-action-tokenized"));
    await waitFor(() =>
      expect(screen.getByTestId("record-original-r1").textContent).not.toBe(RECORD_R1.original),
    );
  });

  it("清空成功后展开态重置", async () => {
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1, RECORD_R2],
        total: 2,
        raw_total: 5,
        clearable_total: 5,
      }))
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1, RECORD_R2],
        total: 2,
        raw_total: 5,
        clearable_total: 5,
      }))
      .mockImplementationOnce(async () => ({
        records: [],
        total: 0,
        raw_total: 0,
        clearable_total: 0,
      }))
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1, RECORD_R2],
        total: 2,
        raw_total: 5,
        clearable_total: 5,
      }));
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    await selectTokenizedFilter();
    const row = await screen.findByTestId("privacy-record-r1");
    fireEvent.click(row);
    await waitFor(() =>
      expect(screen.getByTestId("record-original-r1").textContent).toBe(RECORD_R1.original),
    );
    await clearCurrentFilter();
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.queryByTestId("privacy-record-r1")).toBeNull());

    fireEvent.click(screen.getByTestId("privacy-refresh"));
    await waitFor(() =>
      expect(screen.getByTestId("record-original-r1").textContent).not.toBe(RECORD_R1.original),
    );
  });

  it("无 token 的 warned 记录展开后渲染占位符", async () => {
    render(<PrivacyStatsView />);
    const row = await screen.findByTestId("privacy-record-r2");
    expect(screen.queryByTestId("record-token-r2")).toBeNull();
    fireEvent.click(row);
    await waitFor(() =>
      expect(screen.getByTestId("record-original-r2").textContent).toBe("13857305224"),
    );
    expect(screen.getByTestId("record-token-r2").textContent).toBe("—");
  });

  it("重拉失败同时清空 total,加载更多不残留", async () => {
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1],
        total: 5,
        raw_total: 8,
        clearable_total: 8,
      }))
      .mockImplementationOnce(async () => {
        throw new Error("io");
      });
    render(<PrivacyStatsView />);
    await waitFor(() => screen.getByText("加载更多"));
    fireEvent.click(screen.getByTestId("privacy-action-tokenized"));
    await waitFor(() => expect(screen.queryByTestId("privacy-record-r1")).toBeNull());
    expect(screen.queryByText("加载更多")).toBeNull();
  });

  // ── 2026-10-22 复审 Minor:降级路径与在途竞态 ──────────────────────

  it("gateway_privacy_stats reject:不崩溃,计数区空态渲染", async () => {
    // stats 拉取失败只置 null:分类计数区为空(不渲染任何 chip),页面其余
    // 部分照常(工具条 / 明细不依赖 stats)。
    vi.mocked(gatewayPrivacyStats).mockImplementationOnce(async () => {
      throw new Error("io");
    });
    render(<PrivacyStatsView />);
    await waitFor(() => expect(gatewayPrivacyStats).toHaveBeenCalledTimes(1));
    await selectNamedRuleFilter();
    await waitFor(() => expect(screen.getByTestId("privacy-clear")).toBeTruthy());

    expect(document.querySelector(".privacy-summary")?.textContent).toBe("");
    // 明细走另一条命令,不受 stats 失败影响。
    await waitFor(() => expect(screen.getByTestId("privacy-record-r1")).toBeTruthy());
  });

  type RecordsPage = {
    records: PrivacyRecord[];
    total: number;
    raw_total: number;
    clearable_total: number;
  };

  it("连切 agent 时迟到的旧响应不覆盖新结果(请求代际闸)", async () => {
    const stale: PrivacyRecord = { ...RECORD_R1, id: "stale" };
    let releaseFirst!: (v: RecordsPage) => void;
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(
        () => new Promise((resolve) => { releaseFirst = resolve; }),
      )
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1],
        total: 2,
        raw_total: 2,
        clearable_total: 2,
      }));
    render(<PrivacyStatsView />);
    // 首拉在途时切 agent(chip 列表来自 stats,不依赖明细)
    const chip = await waitFor(() =>
      screen.getByTestId("privacy-agent-chip-claude-code"),
    );
    fireEvent.click(chip);
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.getByTestId("privacy-record-r1")).toBeTruthy());

    // 旧请求的响应此时才到 —— 代际闸应整份丢弃,不得覆盖新结果。
    await act(async () => releaseFirst({
      records: [stale],
      total: 9,
      raw_total: 9,
      clearable_total: 9,
    }));
    expect(screen.queryByTestId("privacy-record-stale")).toBeNull();
    expect(screen.getByTestId("privacy-record-r1")).toBeTruthy();
  });

  it("迟到的旧请求 reject 不得清空新结果(失败路径同样过代际闸)", async () => {
    let rejectFirst!: (e: unknown) => void;
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(
        () => new Promise((_resolve, reject) => { rejectFirst = reject; }),
      )
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1],
        total: 2,
        raw_total: 2,
        clearable_total: 2,
      }));
    render(<PrivacyStatsView />);
    const chip = await waitFor(() =>
      screen.getByTestId("privacy-agent-chip-claude-code"),
    );
    fireEvent.click(chip);
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.getByTestId("privacy-record-r1")).toBeTruthy());

    // 旧请求失败晚到 —— 不得把新请求的结果清空成空态。
    await act(async () => rejectFirst(new Error("stale fetch failed")));
    expect(screen.getByTestId("privacy-record-r1")).toBeTruthy();
    expect(document.querySelector(".privacy-empty")).toBeNull();
  });

  it("agent 切换立即作废旧列表,初始重拉期间不能继续 append", async () => {
    let releaseFiltered!: (v: RecordsPage) => void;
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1],
        total: 5,
        raw_total: 5,
        clearable_total: 5,
      }))
      .mockImplementationOnce(
        () => new Promise((resolve) => { releaseFiltered = resolve; }),
      );
    render(<PrivacyStatsView />);
    await waitFor(() => screen.getByText("加载更多"));

    fireEvent.click(screen.getByTestId("privacy-agent-chip-claude-code"));
    expect(screen.queryByTestId("privacy-record-r1")).toBeNull();
    expect(screen.queryByText("加载更多")).toBeNull();

    await act(async () => releaseFiltered({
      records: [RECORD_R2],
      total: 1,
      raw_total: 1,
      clearable_total: 1,
    }));
    expect(screen.getByTestId("privacy-record-r2")).toBeTruthy();
    expect(screen.queryByTestId("privacy-record-r1")).toBeNull();
  });

  it("清空后迟到的在途响应不得复活明细", async () => {
    let releaseFiltered!: (v: RecordsPage) => void;
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1],
        total: 1,
        raw_total: 1,
        clearable_total: 1,
      }))
      .mockImplementationOnce(
        () => new Promise((resolve) => { releaseFiltered = resolve; }),
      )
      .mockImplementationOnce(async () => ({
        records: [],
        total: 0,
        raw_total: 0,
        clearable_total: 0,
      }));
    render(<PrivacyStatsView />);
    await waitFor(() => screen.getByTestId("privacy-record-r1"));
    fireEvent.click(screen.getByTestId("privacy-agent-chip-claude-code"));
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(2));

    fireEvent.click(screen.getByTestId("privacy-clear-all"));
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledTimes(1));
    // 清空后的强制重查与 stats 第二次请求落定后,再放行清空前发出的旧响应。
    await screen.findByTestId("privacy-empty");
    await waitFor(() => expect(gatewayPrivacyStats).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(3));
    await act(async () => releaseFiltered({
      records: [RECORD_R1],
      total: 1,
      raw_total: 1,
      clearable_total: 1,
    }));

    expect(screen.queryByTestId("privacy-record-r1")).toBeNull();
    expect(screen.queryByText("加载更多")).toBeNull();
  });

  // ── 2026-10-27 Task 7:零内容请求指标 / 明细 v2 维度 / 清空部分失败 ──

  it("请求指标面板显示请求数 / 改写请求数 / 4xx / 精确恢复", async () => {
    render(<PrivacyStatsView />);
    await waitFor(() =>
      expect(screen.getByTestId("request-stat-total").textContent).toBe("10"),
    );
    expect(screen.getByTestId("request-stat-transformed").textContent).toBe("2");
    expect(screen.getByTestId("request-stat-upstream-4xx").textContent).toBe("1");
    expect(screen.getByTestId("request-stat-restored").textContent).toBe("3");
    // 面板只查零内容请求事件:首次查询不带任何维度(全 undefined)。
    expect(vi.mocked(gatewayRequestStats)).toHaveBeenCalledTimes(1);
    expect(lastRequestStatsFilters()).toMatchObject({
      agent: undefined,
      routeEntry: undefined,
      appVersion: undefined,
      outcome: undefined,
    });
  });

  it("请求事件行只展示零内容维度,明细专属字段路径不进请求面板", async () => {
    vi.mocked(gatewayPrivacyRecords).mockReset().mockResolvedValue({
      records: [RECORD_V2],
      total: 1,
      raw_total: 1,
      clearable_total: 1,
    });
    render(<PrivacyStatsView />);
    const row = await screen.findByTestId("request-event-req-fixture-0001");
    expect(row.textContent).toContain("m-x");
    expect(row.textContent).toContain("成功");
    // field_path 只进本机明细通道:请求事件结构上无该字段,面板不得展示。
    const panel = screen.getByTestId("request-stats-panel");
    expect(within(panel).queryByText("messages[0].content")).toBeNull();
    // 明细里的原文仍走遮罩,且不因面板新增而变成明文。
    expect(
      screen.getByTestId("record-original-r3").textContent,
    ).not.toBe(RECORD_V2.original);
  });

  it("内容类型 / 决策原因 / 类别筛选只作用明细,不污染请求面板", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("request-stats-panel");
    const statsCallsBefore = vi.mocked(gatewayRequestStats).mock.calls.length;

    fireEvent.change(screen.getByTestId("privacy-content-kind"), {
      target: { value: "prose" },
    });
    await waitFor(() => expect(lastRecordFilters()).toMatchObject({ contentKind: "prose" }));

    fireEvent.change(screen.getByTestId("privacy-decision-reason"), {
      target: { value: "named_secret_tokenized" },
    });
    await waitFor(
      () =>
        expect(lastRecordFilters()).toMatchObject({
          decisionReason: "named_secret_tokenized",
        }),
      // 文本输入走 250ms 去抖:等待是「落定条件」而非墙钟阈值,给足余量。
      { timeout: 3000 },
    );

    fireEvent.click(await screen.findByTestId("privacy-category-email-tokenized"));
    await waitFor(() => expect(lastRecordFilters()).toMatchObject({ category: "email" }));

    // 明细维度不触发请求面板重查,请求侧历史参数里也从未出现它们。
    expect(vi.mocked(gatewayRequestStats).mock.calls.length).toBe(statsCallsBefore);
    for (const call of vi.mocked(gatewayRequestStats).mock.calls) {
      const args = (call[0] ?? {}) as Record<string, unknown>;
      expect(args.contentKind).toBeUndefined();
      expect(args.decisionReason).toBeUndefined();
      expect(args.category).toBeUndefined();
      expect(args.confidence).toBeUndefined();
      expect(args.query).toBeUndefined();
    }
    const eventCall = vi.mocked(gatewayRequestEvents).mock.calls.at(-1);
    expect((eventCall?.[2] ?? {}) as Record<string, unknown>).not.toHaveProperty(
      "contentKind",
    );
  });

  it("上游结果只作用请求面板,不进入明细查询", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("request-stats-panel");
    fireEvent.change(screen.getByTestId("request-outcome"), {
      target: { value: "upstream_error" },
    });
    await waitFor(() =>
      expect(lastRequestStatsFilters()).toMatchObject({ outcome: "upstream_error" }),
    );
    for (const call of vi.mocked(gatewayPrivacyRecords).mock.calls) {
      expect((call[2] ?? {}) as Record<string, unknown>).not.toHaveProperty("outcome");
    }
  });

  it("应用版本筛选 trim 后同时作用于明细与请求指标", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    fireEvent.change(screen.getByTestId("privacy-app-version"), {
      target: { value: " 3.2.1 " },
    });
    await waitFor(
      () => expect(lastRecordFilters()).toMatchObject({ appVersion: "3.2.1" }),
      { timeout: 3000 },
    );
    await waitFor(
      () => expect(lastRequestStatsFilters()).toMatchObject({ appVersion: "3.2.1" }),
      { timeout: 3000 },
    );
  });

  it("v2 明细展示内容类型 / 决策原因 / 字段路径 / 请求 id / 版本与规则版本", async () => {
    vi.mocked(gatewayPrivacyRecords).mockReset().mockResolvedValue({
      records: [RECORD_V2],
      total: 1,
      raw_total: 1,
      clearable_total: 1,
    });
    render(<PrivacyStatsView />);
    fireEvent.click(await screen.findByTestId("privacy-record-r3"));
    expect(screen.getByTestId("record-content-kind-r3").textContent).toBe("正文");
    expect(screen.getByTestId("record-decision-reason-r3").textContent).toBe(
      "named_secret_tokenized",
    );
    expect(screen.getByTestId("record-field-path-r3").textContent).toBe(
      "messages[0].content",
    );
    expect(screen.getByTestId("record-request-id-r3").textContent).toBe(
      "req-fixture-0001",
    );
    expect(screen.getByTestId("record-version-r3").textContent).toContain("3.2.1");
    expect(screen.getByTestId("record-version-r3").textContent).toContain(
      "gateway-privacy-actions-v2",
    );
  });

  it("旧明细缺版本显示「未知版本」,新维度不假装有值", async () => {
    vi.mocked(gatewayPrivacyRecords).mockReset().mockResolvedValue({
      records: [RECORD_LEGACY],
      total: 1,
      raw_total: 1,
      clearable_total: 1,
    });
    render(<PrivacyStatsView />);
    fireEvent.click(await screen.findByTestId("privacy-record-r-led"));
    expect(screen.getByTestId("record-version-r-led").textContent).toBe("未知版本");
    expect(screen.getByTestId("record-content-kind-r-led").textContent).toBe(
      "未知内容类型",
    );
    expect(screen.getByTestId("record-decision-reason-r-led").textContent).toBe("未知");
    expect(screen.getByTestId("record-protection-r-led").textContent).toBe(
      "原文已替换为令牌，上游只收到令牌，没有收到原文。",
    );
    expect(screen.getByTestId("record-restore-explanation-r-led").textContent).toBe(
      "未记录到响应还原；这不代表上游从未返回过令牌。",
    );
    // 结构型标识缺失时用占位符,不编造 id / 路径。
    expect(screen.getByTestId("record-field-path-r-led").textContent).toBe("—");
    expect(screen.getByTestId("record-request-id-r-led").textContent).toBe("—");
  });

  it.each([
    "privacy_request_log_clear_failed",
    "privacy_compatibility_log_clear_failed",
  ])("清空部分失败(%s)有专门文案并重查两个数据源", async (sentinel) => {
    // Rust 命令 reject 固定哨兵(字符串,不是 Error 实例)。
    vi.mocked(gatewayPrivacyClear).mockRejectedValueOnce(sentinel);
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    const recordsBefore = vi.mocked(gatewayPrivacyRecords).mock.calls.length;
    const statsBefore = vi.mocked(gatewayPrivacyStats).mock.calls.length;
    const requestStatsBefore = vi.mocked(gatewayRequestStats).mock.calls.length;

    fireEvent.click(screen.getByTestId("privacy-clear-all"));

    await waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(
        "隐私明细已清除,但部分关联事件未能清除;请重试清空。",
      ),
    );
    // 不假定 UI 已空:三个数据源全部重查(明细可能已清、关联事件仍在)。
    await waitFor(() =>
      expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(recordsBefore + 1),
    );
    await waitFor(() =>
      expect(gatewayPrivacyStats).toHaveBeenCalledTimes(statsBefore + 1),
    );
    await waitFor(() =>
      expect(gatewayRequestStats).toHaveBeenCalledTimes(requestStatsBefore + 1),
    );
    expect(screen.getByTestId("privacy-clear-partial").textContent).toContain(
      "部分关联事件未能清除",
    );
  });

  it("搜索词 trim 后才进查询:空白词永远不上 wire", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    const search = screen.getByTestId("privacy-search");
    fireEvent.change(search, { target: { value: "   " } });
    // 紧接着补一个真词:同一个去抖 timer 被重置,所以「纯空白那次从不下发」
    // 与「真词 trim 后下发」在同一条时间线上被锁住(不靠墙钟阈值)。
    fireEvent.change(search, { target: { value: "  needle  " } });
    await waitFor(() => expect(lastRecordFilters()).toMatchObject({ query: "needle" }), {
      timeout: 3000,
    });
    for (const call of vi.mocked(gatewayPrivacyRecords).mock.calls) {
      const value = call[2]?.query;
      // 要么没有搜索条件,要么是 trim 过的非空词。
      if (value !== undefined) expect(value).toBe(value.trim());
      expect(value ?? "").not.toMatch(/^\s+$/);
    }
  });

  it("只有空白搜索词时不把「清空当前视图」升级为全量清空", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    await selectTokenizedFilter();
    // 只敲空格:query 状态不变(去抖产出空串),因此不需要等定时器。
    fireEvent.change(screen.getByTestId("privacy-search"), { target: { value: "   " } });
    await clearCurrentFilter();
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledTimes(1));
    const payload = vi.mocked(gatewayPrivacyClear).mock.calls[0][0];
    // 显式动作筛选必须原样保留,绝不能因为「空白 query 不算筛选」而退化成全量清空。
    expect(payload).not.toEqual({});
    expect(payload).toMatchObject({ action: "tokenized" });
    expect(payload?.query ?? null).toBeNull();
    expect(vi.mocked(askConfirm).mock.calls[0][0].message).toContain(
      "当前筛选下可清除的",
    );
  });

  it.each([
    ["privacy-search", "query"],
    ["privacy-decision-reason", "decisionReason"],
    ["privacy-app-version", "appVersion"],
  ])("%s 正在等待更新时禁用按筛选清除", async (input, filter) => {
    render(<PrivacyStatsView />);
    await selectTokenizedFilter();
    const clear = screen.getByTestId("privacy-clear");
    await waitFor(() => expect(clear).toBeEnabled());

    fireEvent.change(screen.getByTestId(input), { target: { value: " new-filter " } });
    expect(clear).toBeDisabled();
    fireEvent.click(clear);
    expect(askConfirm).not.toHaveBeenCalled();

    await waitFor(() => expect(lastRecordFilters()).toMatchObject({ [filter]: "new-filter" }));
    await clearCurrentFilter();
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledWith(
      expect.objectContaining({ action: "tokenized", [filter]: "new-filter" }),
    ));
  });

  it("清空成功后请求面板跟着重查(全量清空也清请求事件)", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    const before = vi.mocked(gatewayRequestStats).mock.calls.length;
    fireEvent.click(screen.getByTestId("privacy-clear-all"));
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledTimes(1));
    await waitFor(() =>
      expect(gatewayRequestStats).toHaveBeenCalledTimes(before + 1),
    );
  });

  it("切换请求筛选后查询失败不会显示上一筛选的指标和事件", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("request-stat-total");
    await screen.findByTestId("request-event-req-fixture-0001");
    vi.mocked(gatewayRequestStats).mockRejectedValue(new Error("io"));
    vi.mocked(gatewayRequestEvents).mockRejectedValue(new Error("io"));

    fireEvent.change(screen.getByTestId("request-outcome"), {
      target: { value: "upstream_error" },
    });
    await screen.findByTestId("request-stats-error");
    expect(screen.queryByTestId("request-stat-total")).toBeNull();
    expect(screen.queryByTestId("request-event-req-fixture-0001")).toBeNull();
  });

  it("切回旧请求筛选后失败也不会重新显示旧结果", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("request-stat-total");
    await screen.findByTestId("request-event-req-fixture-0001");
    vi.mocked(gatewayRequestStats).mockRejectedValue(new Error("io"));
    vi.mocked(gatewayRequestEvents).mockRejectedValue(new Error("io"));

    fireEvent.change(screen.getByTestId("request-outcome"), {
      target: { value: "upstream_error" },
    });
    await screen.findByTestId("request-stats-error");
    fireEvent.change(screen.getByTestId("request-outcome"), { target: { value: "" } });
    await waitFor(() => expect(gatewayRequestEvents).toHaveBeenCalledTimes(3));
    expect(screen.queryByTestId("request-stat-total")).toBeNull();
    expect(screen.queryByTestId("request-event-req-fixture-0001")).toBeNull();
  });

  it("全量清空后显示本次重查的请求事件", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("request-event-req-fixture-0001");
    vi.mocked(gatewayRequestEvents).mockResolvedValue({ events: [], total: 0 });

    fireEvent.click(screen.getByTestId("privacy-clear-all"));
    await screen.findByTestId("request-events-empty");
    expect(screen.queryByTestId("request-event-req-fixture-0001")).toBeNull();
  });

  it("全量清空后请求查询失败不会复活清空前的指标和事件", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("request-stat-total");
    await screen.findByTestId("request-event-req-fixture-0001");
    vi.mocked(gatewayRequestStats).mockRejectedValue(new Error("io"));
    vi.mocked(gatewayRequestEvents).mockRejectedValue(new Error("io"));

    fireEvent.click(screen.getByTestId("privacy-clear-all"));
    await screen.findByTestId("request-stats-error");
    expect(screen.queryByTestId("request-stat-total")).toBeNull();
    expect(screen.queryByTestId("request-event-req-fixture-0001")).toBeNull();
  });

  it("请求指标失败只影响本面板,明细照常", async () => {
    vi.mocked(gatewayRequestStats).mockRejectedValue(new Error("io"));
    vi.mocked(gatewayRequestEvents).mockRejectedValue(new Error("io"));
    render(<PrivacyStatsView />);
    await waitFor(() => expect(screen.getByTestId("request-stats-error")).toBeTruthy());
    expect(screen.getByTestId("privacy-record-r1")).toBeTruthy();
    // 失败不把指标说成 0(那是「真的没有请求」的语义)。
    expect(screen.queryByTestId("request-stat-total")).toBeNull();
  });

  // ── 2026-10-27 fix round 1 ────────────────────────────────────────

  it("媒体维度筛选只作用请求面板,事件行显示保留 / 拒绝计数", async () => {
    render(<PrivacyStatsView />);
    await screen.findByTestId("request-event-req-fixture-0001");
    // 两条媒体计数列直接显示事件里的数(0 也是有效值,不隐藏)。
    expect(
      screen.getByTestId("request-event-preserved-req-fixture-0001").textContent,
    ).toBe("1");
    expect(
      screen.getByTestId("request-event-rejected-req-fixture-0001").textContent,
    ).toBe("2");

    fireEvent.change(screen.getByTestId("request-media"), {
      target: { value: "rejected" },
    });
    await waitFor(() =>
      expect(lastRequestStatsFilters()).toMatchObject({ media: "rejected" }),
    );
    await waitFor(() =>
      expect(lastRequestEventsFilters()).toMatchObject({ media: "rejected" }),
    );

    // 明细没有媒体维度:不得把请求侧维度塞进明细查询。
    for (const call of vi.mocked(gatewayPrivacyRecords).mock.calls) {
      expect((call[2] ?? {}) as Record<string, unknown>).not.toHaveProperty("media");
    }
  });

  it("清空部分失败也作废旧明细:磁盘已清时 UI 不残留已删行、迟到查询不复活", async () => {
    let rejectClear!: (e: unknown) => void;
    let releaseStale!: (v: RecordsPage) => void;
    let releaseRequery!: (v: RecordsPage) => void;
    vi.mocked(gatewayPrivacyClear).mockImplementationOnce(
      () =>
        new Promise((_resolve, reject) => {
          rejectClear = reject;
        }),
    );
    vi.mocked(gatewayPrivacyRecords)
      .mockImplementationOnce(async () => ({
        records: [RECORD_R1],
        total: 1,
        raw_total: 1,
        clearable_total: 1,
      }))
      // 清空在途时改筛选发出的查询(返回时删除早已落定,含已删行)。
      .mockImplementationOnce(
        () => new Promise((resolve) => { releaseStale = resolve; }),
      )
      // 部分失败后的重查。
      .mockImplementationOnce(
        () => new Promise((resolve) => { releaseRequery = resolve; }),
      );

    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    fireEvent.click(screen.getByTestId("privacy-clear-all"));
    await waitFor(() => expect(gatewayPrivacyClear).toHaveBeenCalledTimes(1));

    // 用动作 chip 触发在途查询(它只改筛选,不清空当前列表;切 agent 会
    // 立即作废旧列表,拿不到「旧行仍上屏」的现场)。
    fireEvent.click(screen.getByTestId("privacy-action-tokenized"));
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(2));
    expect(screen.getByTestId("privacy-record-r1")).toBeTruthy();

    await act(async () => rejectClear("privacy_request_log_clear_failed"));
    // 明细在磁盘上已清:本地视图立即作废,不等重查返回。
    await waitFor(() => expect(screen.queryByTestId("privacy-record-r1")).toBeNull());
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(3));

    await act(async () =>
      releaseRequery({
        records: [],
        total: 0,
        raw_total: 0,
        clearable_total: 0,
      }),
    );
    expect(screen.queryByTestId("privacy-record-r1")).toBeNull();

    // 清空前发出的旧查询此刻才回来 —— 代际闸必须整份丢弃。
    await act(async () =>
      releaseStale({
        records: [RECORD_R1],
        total: 1,
        raw_total: 1,
        clearable_total: 1,
      }),
    );
    expect(screen.queryByTestId("privacy-record-r1")).toBeNull();
  });

  it("部分失败横幅在筛选变化时复位(不粘着过期提示)", async () => {
    vi.mocked(gatewayPrivacyClear).mockRejectedValueOnce(
      "privacy_request_log_clear_failed",
    );
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    fireEvent.click(screen.getByTestId("privacy-clear-all"));
    await waitFor(() =>
      expect(screen.getByTestId("privacy-clear-partial")).toBeTruthy(),
    );

    fireEvent.click(screen.getByTestId("privacy-agent-chip-claude-code"));
    await waitFor(() =>
      expect(screen.queryByTestId("privacy-clear-partial")).toBeNull(),
    );
  });

  it("展开记录后可用原始时间戳与请求 ID 溯源并打开本机原始日志", async () => {
    vi.mocked(gatewayPrivacyRecords).mockResolvedValue({
      records: [RECORD_V2],
      total: 1,
      raw_total: 1,
      clearable_total: 1,
    });
    render(<PrivacyStatsView />);
    fireEvent.click(await screen.findByTestId("privacy-record-r3"));

    expect(screen.getByTestId("record-raw-time-r3").textContent).toBe(RECORD_V2.ts);
    expect(screen.getByTestId("record-request-id-r3").textContent).toBe(
      "req-fixture-0001",
    );
    expect(screen.getByTestId("record-field-path-r3").textContent).toBe(
      "messages[0].content",
    );
    await waitFor(() => expect(screen.getByTestId("privacy-log-path").textContent).toContain(
      "/tmp/kaya-fixture/.kaya/gateway/privacy-events.jsonl",
    ));
    fireEvent.click(screen.getByTestId("record-open-log-r3"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_open_log", { kind: "privacy" }),
    );
  });

  it("请求审计默认折叠,展开后可打开零内容请求日志", async () => {
    render(<PrivacyStatsView />);
    const audit = (await screen.findByTestId("request-audit")) as HTMLDetailsElement;
    expect(audit.open).toBe(false);
    fireEvent.click(screen.getByTestId("request-audit-toggle"));
    expect(audit.open).toBe(true);

    fireEvent.click(screen.getByTestId("open-request-log"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_open_log", { kind: "request" }),
    );
  });
});


describe("Task5 加载所有权", () => {
  it("确认框在途阻止重复清空", async () => {
    vi.mocked(askConfirm).mockImplementation(() => new Promise(() => {}));
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-record-r1");
    fireEvent.click(screen.getByTestId("privacy-clear-all"));
    fireEvent.click(screen.getByTestId("privacy-clear-all"));
    expect(askConfirm).toHaveBeenCalledTimes(1);
  });
  it("新时间窗统计失败隐藏旧数值,保留维度并独立提示", async () => {
    vi.mocked(gatewayPrivacyStats).mockResolvedValueOnce(STATS).mockRejectedValue(new Error("io"));
    render(<PrivacyStatsView />);
    await screen.findByTestId("privacy-action-tokenized");
    fireEvent.click(screen.getByTestId("privacy-range-7d"));
    await screen.findByTestId("privacy-stats-error");
    expect(screen.queryByTestId("privacy-action-tokenized")).toBeNull();
    expect(screen.getByTestId("privacy-agent-chip-claude-code")).toBeTruthy();
  });
});


describe("Task5 追加与恢复提示", () => {
  it("追加单飞且切筛选后不追加旧来源", async () => {
    let resolvePage!: (value: {records: PrivacyRecord[];total:number;raw_total:number;clearable_total:number}) => void;
    vi.mocked(gatewayPrivacyRecords).mockResolvedValueOnce({records:[RECORD_R1], total:3, raw_total:3, clearable_total:3})
      .mockImplementationOnce(() => new Promise(resolve => { resolvePage = resolve; }));
    render(<PrivacyStatsView />);
    const button = await screen.findByText("加载更多");
    fireEvent.click(button); fireEvent.click(button);
    expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(2);
    fireEvent.click(screen.getByTestId("privacy-action-warned"));
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(3));
    await act(async () => resolvePage({records:[{...RECORD_R1,id:"old-page"}],total:3,raw_total:3,clearable_total:3}));
    expect(screen.queryByTestId("privacy-record-old-page")).toBeNull();
  });
  it("筛选首屏在途不得使用旧条数加载更多", async () => {
    vi.mocked(gatewayPrivacyRecords).mockResolvedValueOnce({records:[RECORD_R1],total:4,raw_total:4,clearable_total:4})
      .mockImplementationOnce(() => new Promise(() => {}));
    render(<PrivacyStatsView />);
    await screen.findByText("加载更多");
    fireEvent.click(screen.getByTestId("privacy-range-7d"));
    await waitFor(() => expect(gatewayPrivacyRecords).toHaveBeenCalledTimes(2));
    expect(screen.queryByText("加载更多")).toBeNull();
  });
  it("坏日志有恢复指引,not_found 有专用提示", async () => {
    vi.mocked(gatewayPrivacyRecords).mockRejectedValue(new Error("privacy_read_failed"));
    invokeMock.mockImplementation(async cmd => {
      if (cmd === "gateway_open_log") throw "gateway_log_not_found";
      return "/tmp/kaya-fixture/privacy-events.jsonl";
    });
    render(<PrivacyStatsView />);
    expect((await screen.findByTestId("privacy-load-error")).textContent).toContain("日志损坏或无法读取");
    fireEvent.click(screen.getByTestId("open-request-log"));
    await waitFor(() => expect(toast.error).toHaveBeenCalledWith("日志尚未生成。"));
  });
});


it("换窗后缺少类别与动作选项仍可见并取消选中筛选", async () => {
  vi.mocked(gatewayPrivacyStats).mockResolvedValueOnce(STATS).mockResolvedValue({
    ...STATS, by_category: [], by_action: [], total: 0,
  });
  render(<PrivacyStatsView />);
  fireEvent.click(await screen.findByTestId("privacy-category-email-tokenized"));
  await waitFor(() => expect(lastRecordFilters()).toMatchObject({category:"email",action:"tokenized"}));
  fireEvent.click(screen.getByTestId("privacy-range-7d"));
  await screen.findByTestId("privacy-selected-action");
  expect(screen.getByTestId("privacy-category-email-tokenized")).toBeTruthy();
  expect(lastRecordFilters()).toMatchObject({category:"email", action:"tokenized"});
  fireEvent.click(screen.getByTestId("privacy-category-email-tokenized"));
  await waitFor(() => expect(lastRecordFilters()?.category).toBeUndefined());
});
