// 模型网关隐私保护统计—— Rust `gateway_privacy_*` / `gateway_request_*` 的 TS 包装。
// 内容(原文/令牌)只服务本机设置页展示,绝不出本机;请求事件结构上无内容字段。
import { invoke } from "@tauri-apps/api/core";

/**
 * 规则类型口径(2026-10-26 Task 5 扩词表):
 * - `named` = 具名规则总档(全部非高熵命中);`heuristic` = 高熵兜底;
 * - `named_secret` / `validated_pii` / `pattern_pii` 是 v2 细分,只匹配显式
 *   带该值的记录(旧记录不推断,spec §11)。
 */
export type PrivacyConfidence =
  | "named"
  | "named_secret"
  | "validated_pii"
  | "pattern_pii"
  | "heuristic";

/** 内容类型词表,与 Rust `privacy_log::content_kind_label` 单一来源对齐。 */
export const CONTENT_KINDS = [
  "prose",
  "code_or_tool_payload",
  "tool_result",
  "protocol_metadata",
  "signed_thinking",
  "inline_media",
  "unknown",
] as const;
export type PrivacyContentKind = (typeof CONTENT_KINDS)[number];

export interface PrivacyFilters {
  agent?: string;
  category?: string;
  action?: string;
  routeEntry?: string;
  confidence?: PrivacyConfidence;
  // 明细 v2 诊断维度(2026-10-26 Task 5/6):后端精确匹配,旧记录永不命中。
  contentKind?: string;
  decisionReason?: string;
  appVersion?: string;
  protocol?: string;
  query?: string;
  since?: string;
  until?: string;
}

export interface PrivacyRecord {
  record_type: string;
  id: string;
  ts: string;
  agent: string;
  route_entry: string;
  category: string;
  action: string;
  original: string;
  token?: string;
  restore_count: number;
  last_restore_ts?: string;
  occurrences: number;
  first_seen?: string;
  last_seen?: string;
  // ─── 明细 schema v2(2026-10-26):全部可选,旧 JSONL 记录缺键 ─────
  /** 明细 schema 版本;旧记录缺失 = 「未知版本」,不得当成新规则结果。 */
  schema_version?: number;
  request_id?: string;
  app_version?: string;
  rule_version?: string;
  protocol?: string;
  /** 命中字段的 JSON 路径:只进本机明细通道,不进请求事件。 */
  field_path?: string;
  content_kind?: string;
  confidence?: string;
  decision_reason?: string;
}

export interface PrivacyStats {
  by_category: { category: string; action: string; count: number }[];
  by_day: { date: string; category: string; action: string; count: number }[];
  by_agent: { agent: string; category: string; action: string; count: number }[];
  by_route: { route_entry: string; category: string; action: string; count: number }[];
  by_action: { action: string; count: number; unique: number }[];
  restored_records: number;
  restore_events: number;
  total: number;
}

export interface PrivacyRecordsResult {
  records: PrivacyRecord[];
  total: number;
  /** 视图原始记录数:只供摘要,不得用于清空确认 / 按钮禁用。 */
  raw_total: number;
  /** 可清除记录数:与 Rust `clear_filtered` 删除谓词同源(带时间窗时
   * 坏 ts 记录可见但不可删,因此可能小于 `raw_total`)。 */
  clearable_total: number;
}

type PrivacyTimeFilters = Pick<PrivacyFilters, "since" | "until">;

/** 文本维度归一:trim 后为空 = 无该筛选条件(与 Rust `normalized_query` /
 * 精确匹配维度同语义)。
 *
 * 空白串**不得**当成筛选条件下发:后端会把它归一成「无过滤」,而前端若
 * 把它算成活跃筛选,「清空当前视图」就会在没有任何筛选时出现,确认文案
 * 与实际删除范围不同源(2026-10-26 Task 7 硬化;2026-10-27 fix round 1
 * 扩到 decisionReason / appVersion)。 */
function normalizeText(raw?: string): string | null {
  const trimmed = raw?.trim();
  return trimmed ? trimmed : null;
}

function filterArgs(filters: PrivacyFilters) {
  return {
    agent: filters.agent ?? null,
    category: filters.category ?? null,
    action: filters.action ?? null,
    routeEntry: filters.routeEntry ?? null,
    confidence: filters.confidence ?? null,
    contentKind: filters.contentKind ?? null,
    decisionReason: normalizeText(filters.decisionReason),
    appVersion: normalizeText(filters.appVersion),
    protocol: filters.protocol ?? null,
    query: normalizeText(filters.query),
    since: filters.since ?? null,
    until: filters.until ?? null,
  };
}

export function gatewayPrivacyStats(filters: PrivacyTimeFilters = {}): Promise<PrivacyStats> {
  return invoke("gateway_privacy_stats", {
    since: filters.since ?? null,
    until: filters.until ?? null,
  });
}

export function gatewayPrivacyRecords(
  offset = 0,
  limit = 200,
  filters: PrivacyFilters = {},
): Promise<PrivacyRecordsResult> {
  return invoke("gateway_privacy_records", { offset, limit, ...filterArgs(filters) });
}

/** 清空:失败原样向上 reject(`privacy_request_log_clear_failed` /
 * `privacy_compatibility_log_clear_failed` = 部分失败,此前已清内容不回滚),
 * 调用方据哨兵决定文案与重查范围。 */
export function gatewayPrivacyClear(
  filters: PrivacyFilters = {},
): Promise<{ cleared: number }> {
  return invoke("gateway_privacy_clear", filterArgs(filters));
}

// ─── 零内容请求事件(2026-10-26 Task 6 的两条只读命令)─────────────
// 结构上只有维度标识与计数:没有 original / token / field_path,面板可
// 安全展示。筛选维度与明细**不共用**:outcome 只作用请求事件,
// contentKind / decisionReason 只作用明细,两边不支持的维度不互相下发。

export interface RequestEventFilters {
  agent?: string;
  routeEntry?: string;
  appVersion?: string;
  /** 结局短码:`completed` / `upstream_error` / `client_aborted` /
   * `media_rejected` / `tokenize_rejected` / `no_credential` /
   * `internal_error`(Rust 单一来源)。 */
  outcome?: string;
  /** 媒体维度短码(spec §10.3「媒体保留 / 媒体拒绝」):
   * `preserved` = 有逐字节保真的内联媒体;`rejected` = 有媒体校验被拒的字段;
   * `none` = 两者都为 0。未知码后端 fail-closed(匹配不到任何事件)。 */
  media?: string;
  since?: string;
  until?: string;
}

export interface RequestStats {
  /** 窗口内事件条数(含无命中请求 —— 分母反映真实流量)。 */
  total: number;
  /** `transformed_fields > 0` 的请求数。 */
  transformed: number;
  upstream_4xx: number;
  restored_exact: number;
}

export interface RequestEvent {
  schema_version: number;
  request_id: string;
  ts: string;
  app_version: string;
  rule_version: string;
  agent: string;
  route_entry: string;
  protocol: string;
  stream: boolean;
  transformed_fields: number;
  category_counts: Record<string, number>;
  existing_placeholders: number;
  media_preserved: number;
  media_rejected: number;
  restored_exact: number;
  outcome: string;
  upstream_status: number | null;
  timing?: {
    request_bytes: number;
    adapter?: string;
    upstream_attempts: number;
    upstream_headers_ms: number;
    total_ms: number;
    auth_refresh_ms?: number;
    tokenizer_wait_ms?: number;
    first_attempt_ms?: number;
    first_upstream_body_ms?: number;
    first_downstream_body_ms?: number;
    input_tokens?: number;
    output_tokens?: number;
    cached_input_tokens?: number;
    reasoning_tokens?: number;
  };
}

export interface RequestEventsResult {
  events: RequestEvent[];
  /** 命中过滤条件的事件总数(分页分母)。 */
  total: number;
}

/** Tauri 2 平铺参数按 camelCase 取键:未提供的维度也要显式传 null ——
 * 缺键会被静默忽略(不报错),漏传一个维度就等于少一个筛选条件。 */
function requestFilterArgs(filters: RequestEventFilters) {
  return {
    agent: filters.agent ?? null,
    routeEntry: filters.routeEntry ?? null,
    appVersion: filters.appVersion ?? null,
    outcome: filters.outcome ?? null,
    media: filters.media ?? null,
    since: filters.since ?? null,
    until: filters.until ?? null,
  };
}

export function gatewayRequestStats(filters: RequestEventFilters = {}): Promise<RequestStats> {
  return invoke("gateway_request_stats", requestFilterArgs(filters));
}

export function gatewayRequestEvents(
  offset = 0,
  limit = 200,
  filters: RequestEventFilters = {},
): Promise<RequestEventsResult> {
  return invoke("gateway_request_events", { offset, limit, ...requestFilterArgs(filters) });
}

export type GatewayLogKind = "privacy" | "request" | "compatibility";

export function gatewayLogPath(kind: GatewayLogKind): Promise<string> {
  return invoke("gateway_log_path", { kind });
}

/** 打开本机原始 JSONL;Rust 按固定文件名解析并打开,不接受 WebView 路径。 */
export async function openGatewayLog(kind: GatewayLogKind): Promise<void> {
  await invoke("gateway_open_log", { kind });
}

/** `<provider_id>:<model_id>` → 模型名;形态不符返回 null(调用方自己兜底文案)。 */
export function modelOfRoute(routeEntry: string): string | null {
  const separator = routeEntry.indexOf(":");
  if (separator <= 0 || separator === routeEntry.length - 1) return null;
  return routeEntry.slice(separator + 1);
}

/** 明细遮罩:空串原样;≤8 字符全遮;否则留前 2 后 2,中段按长度补 •。
 *
 * 按 **code point** 切片(2026-10-22 台账 #123):`String.prototype.slice`
 * 数的是 UTF-16 code unit,切点落在 emoji 的代理对中间时会留下半个代理,
 * 渲染成替换符(不泄露内容,但遮罩本身被切坏)。`Array.from` 按 code
 * point 切,代理对不会再被劈开。
 *
 * 遮罩与原串**等长**(UTF-16 长度,版式稳定):中段点数扣掉前后实际占用
 * 的长度 —— 一个 emoji 占 2 个 code unit,前后共 4 个 code point 可能占
 * 超过 4 个单位,固定 `len - 4` 会让遮罩变长。 */
export function maskContent(s: string): string {
  if (s.length === 0) return s;
  // 全遮阈值按 **code point** 判(不能用 UTF-16 长度:5 个 emoji 是 10 个
  // code unit,会被误判成「长串」而露出 4/5 个字符)。
  const cps = Array.from(s);
  if (cps.length <= 8) return "•".repeat(s.length);
  const head = cps.slice(0, 2).join("");
  const tail = cps.slice(-2).join("");
  const dots = Math.max(0, s.length - head.length - tail.length);
  return head + "•".repeat(dots) + tail;
}
