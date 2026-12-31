// gatewayPrivacy 遮罩与 IPC wire shape 测试(2026-10-21,网关隐私保护统计
// Task 13):maskContent 遮罩口径 —— 空串原样 / ≤8 字符全遮 / 否则留前 2
// 后 2,中段按原长度补 •。遮罩串与原串**等长**(版式稳定),因此**泄露长度**、
// 不泄露内容;切片按 code point 走,emoji 代理对不会被切坏。
import { beforeEach, describe, expect, it } from "vitest";
import { invokeMock } from "../../test/setup";
import {
  gatewayPrivacyClear,
  gatewayPrivacyRecords,
  gatewayPrivacyStats,
  gatewayRequestEvents,
  gatewayRequestStats,
  maskContent,
} from "../gatewayPrivacy";

/** 孤立的 UTF-16 代理(半个 emoji)—— 出现即说明按 code unit 切坏了。 */
const LONE_SURROGATE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;

describe("maskContent", () => {
  it("短内容全遮", () => {
    expect(maskContent("secret")).toBe("••••••");
    expect(maskContent("")).toBe("");
  });
  it("长内容留前2后2", () => {
    expect(maskContent("abcdefghij")).toBe("ab••••••ij");
  });
  it("边界:恰好 8 字符全遮,9 字符留前后", () => {
    expect(maskContent("12345678")).toBe("••••••••");
    expect(maskContent("123456789")).toBe("12•••••89");
  });
  it("按 code point 切片:emoji 代理对不被切坏", () => {
    const s = "🔑secretValue🔑";
    const masked = maskContent(s);
    // 等长口径不变(UTF-16 长度)
    expect(masked).toHaveLength(s.length);
    // 不留半个代理 / 替换符(按 code unit 的 slice(0, 2) 会切坏首尾 emoji)
    expect(masked).not.toMatch(LONE_SURROGATE);
    expect(masked).not.toContain("\uFFFD");
    // 首尾各留 2 个 code point(emoji 占 2 个 code unit,故 head/tail 各 3)
    expect(masked.startsWith("🔑s")).toBe(true);
    expect(masked.endsWith("e🔑")).toBe(true);
    // 中段内容不泄露
    expect(masked).not.toContain("ecretValu");
  });
  it("短 emoji 串按 code point 判长短:5 个 emoji(10 code unit)全遮", () => {
    const s = "🔑🔑🔑🔑🔑"; // 10 个 UTF-16 code unit,但只有 5 个 code point
    const masked = maskContent(s);
    expect(masked).toBe("•".repeat(s.length));
    expect(masked).not.toContain("🔑");
  });

  it("全 emoji 内容:≤8 code point 全遮,更长的串切片不被切坏", () => {
    // 6 个 emoji = 12 个 code unit,但只有 6 个 code point → 全遮。
    const short = "🔑🔑🔑🔑🔑🔑";
    expect(maskContent(short)).toBe("•".repeat(short.length));

    // 9 个 emoji > 8 code point → 留前 2 后 2,且不切坏代理对、等长。
    const long = "🔑🔑🔑🔑🔑🔑🔑🔑🔑";
    const masked = maskContent(long);
    expect(masked).toHaveLength(long.length);
    expect(masked.startsWith("🔑🔑")).toBe(true);
    expect(masked.endsWith("🔑🔑")).toBe(true);
    expect(masked).not.toMatch(LONE_SURROGATE);
    expect(masked).not.toContain("\uFFFD");
  });
});

describe("gatewayPrivacy IPC", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    invokeMock.mockResolvedValue({
      records: [],
      total: 0,
      raw_total: 0,
      clearable_total: 0,
    });
  });

  it("明细查询传完整过滤条件,route_entry 顶层映射为 routeEntry", async () => {
    await gatewayPrivacyRecords(20, 50, {
      agent: "claude-code",
      category: "id-cn",
      action: "tokenized",
      routeEntry: "p_1:m-x",
      confidence: "named",
      query: "needle",
      since: "2026-10-01T00:00:00.000Z",
      until: "2026-10-02T00:00:00.000Z",
    });
    expect(invokeMock).toHaveBeenCalledWith("gateway_privacy_records", {
      offset: 20,
      limit: 50,
      agent: "claude-code",
      category: "id-cn",
      action: "tokenized",
      routeEntry: "p_1:m-x",
      confidence: "named",
      contentKind: null,
      decisionReason: null,
      appVersion: null,
      protocol: null,
      query: "needle",
      since: "2026-10-01T00:00:00.000Z",
      until: "2026-10-02T00:00:00.000Z",
    });
  });

  it("统计与清空共用时间窗,清空保留 query/confidence 防误删全量", async () => {
    await gatewayPrivacyStats({ since: "2026-10-01T00:00:00.000Z" });
    expect(invokeMock).toHaveBeenCalledWith("gateway_privacy_stats", {
      since: "2026-10-01T00:00:00.000Z",
      until: null,
    });

    await gatewayPrivacyClear({ confidence: "heuristic", query: "call_" });
    expect(invokeMock).toHaveBeenCalledWith("gateway_privacy_clear", {
      agent: null,
      category: null,
      action: null,
      routeEntry: null,
      confidence: "heuristic",
      contentKind: null,
      decisionReason: null,
      appVersion: null,
      protocol: null,
      query: "call_",
      since: null,
      until: null,
    });
  });

  it("明细 v2 四维(contentKind / decisionReason / appVersion / protocol)平铺传递", async () => {
    await gatewayPrivacyRecords(0, 200, {
      contentKind: "tool_result",
      decisionReason: "tool_result_pattern_pii_observed",
      appVersion: "3.2.1",
      protocol: "chat",
    });
    expect(invokeMock.mock.calls.at(-1)?.[1]).toMatchObject({
      contentKind: "tool_result",
      decisionReason: "tool_result_pattern_pii_observed",
      appVersion: "3.2.1",
      protocol: "chat",
    });

    // 清空同样带四维:漏传会把「按内容类型清空」退化成全量清空。
    await gatewayPrivacyClear({ contentKind: "prose" });
    expect(invokeMock.mock.calls.at(-1)?.[1]).toMatchObject({ contentKind: "prose" });
  });

  it("空白搜索词按「无筛选」发送(null),不把空格当条件", async () => {
    // 与 Rust `PrivacyFilter::normalized_query` 同语义:trim 后为空 = 无搜索。
    // 否则前端会把「只敲了空格」当成有筛选,清空侧可能被误判成选择性清空。
    await gatewayPrivacyRecords(0, 200, { query: "   ", agent: "claude-code" });
    expect(invokeMock.mock.calls.at(-1)?.[1]).toMatchObject({
      query: null,
      agent: "claude-code",
    });

    await gatewayPrivacyClear({ query: "\t \n" });
    expect(invokeMock.mock.calls.at(-1)?.[1]).toMatchObject({ query: null });
  });

  it("搜索词 trim 后下发(前后空白不留进 wire)", async () => {
    await gatewayPrivacyRecords(0, 200, { query: "  needle  " });
    expect(invokeMock.mock.calls.at(-1)?.[1]).toMatchObject({ query: "needle" });
  });

  it("decisionReason / appVersion 同样 trim 归一(空白 = 无筛选)", async () => {
    await gatewayPrivacyRecords(0, 200, {
      decisionReason: "  named_secret_tokenized ",
      appVersion: " 3.2.1 ",
    });
    expect(invokeMock.mock.calls.at(-1)?.[1]).toMatchObject({
      decisionReason: "named_secret_tokenized",
      appVersion: "3.2.1",
    });

    // 空白串不得成为筛选条件(否则「清空当前视图」会因空格变成选择性清空,
    // 而后端 is_empty 视其为无过滤 —— 两侧语义必须一致)。
    await gatewayPrivacyClear({ decisionReason: "   ", appVersion: "\t " });
    expect(invokeMock.mock.calls.at(-1)?.[1]).toMatchObject({
      decisionReason: null,
      appVersion: null,
    });
  });
});

describe("gatewayRequest* IPC(零内容请求事件)", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    invokeMock.mockResolvedValue({
      total: 0,
      transformed: 0,
      upstream_4xx: 0,
      restored_exact: 0,
    });
  });

  it("请求统计:顶层键全量 camelCase,未提供的传 null", async () => {
    await gatewayRequestStats({ routeEntry: "p_1:m", outcome: "upstream_error" });
    expect(invokeMock).toHaveBeenCalledWith("gateway_request_stats", {
      agent: null,
      routeEntry: "p_1:m",
      appVersion: null,
      outcome: "upstream_error",
      media: null,
      since: null,
      until: null,
    });
  });

  it("请求统计:无参也发全量键(Tauri 平铺参数缺键 = 静默忽略)", async () => {
    await gatewayRequestStats();
    expect(invokeMock).toHaveBeenCalledWith("gateway_request_stats", {
      agent: null,
      routeEntry: null,
      appVersion: null,
      outcome: null,
      media: null,
      since: null,
      until: null,
    });
  });

  it("请求事件:offset / limit 与同一组筛选一起下发,默认 0 / 200", async () => {
    await gatewayRequestEvents(40, 100, {
      agent: "claude-code",
      routeEntry: "p_1:m-x",
      appVersion: "3.2.1",
      since: "2026-10-01T00:00:00.000Z",
    });
    expect(invokeMock).toHaveBeenCalledWith("gateway_request_events", {
      offset: 40,
      limit: 100,
      agent: "claude-code",
      routeEntry: "p_1:m-x",
      appVersion: "3.2.1",
      outcome: null,
      media: null,
      since: "2026-10-01T00:00:00.000Z",
      until: null,
    });

    await gatewayRequestEvents();
    expect(invokeMock).toHaveBeenCalledWith("gateway_request_events", {
      offset: 0,
      limit: 200,
      agent: null,
      routeEntry: null,
      appVersion: null,
      outcome: null,
      media: null,
      since: null,
      until: null,
    });
  });

  it("媒体维度(preserved / rejected / none)随两条命令一起下发", async () => {
    // spec §10.3「媒体保留 / 媒体拒绝」筛选:指标与列表必须吃同一维度。
    await gatewayRequestStats({ media: "preserved" });
    expect(invokeMock).toHaveBeenCalledWith("gateway_request_stats", {
      agent: null,
      routeEntry: null,
      appVersion: null,
      outcome: null,
      media: "preserved",
      since: null,
      until: null,
    });
    await gatewayRequestEvents(0, 50, { media: "rejected" });
    expect(invokeMock).toHaveBeenCalledWith("gateway_request_events", {
      offset: 0,
      limit: 50,
      agent: null,
      routeEntry: null,
      appVersion: null,
      outcome: null,
      media: "rejected",
      since: null,
      until: null,
    });
  });
});
