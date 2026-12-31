// Token 用量统计(2026-10-21)—— Rust `usage_stats_query` 的 TS 包装 +
// 天/周/月分桶与 agent 过滤/分组纯函数。Rust 只出日粒度(UTC 日期),
// 周 = ISO 周(周一始,按 UTC 日期算,与落盘日期口径一致,不涉本地时区
// 偏移——日期串本身是 UTC 日),月 = 自然月。
// 纯函数模块,无 React / store 依赖,供用量统计视图(Task 8)消费。

import { invoke } from "@tauri-apps/api/core";

/** Rust `UsageDayRow` 的 snake_case 镜像。 */
export interface UsageDayRow {
  date: string; // YYYY-MM-DD
  source: string; // "chat" | "gateway" | "im"
  agent: string; // "chat" | "cli" | agent_id
  provider_id: string; // "p_xxx" | "builtin" | "cli" | "custom"
  model_id: string;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  requests: number;
}

/**
 * `usage_stats_query` 命令包装。from / to 为 YYYY-MM-DD,缺省(null)=
 * Rust 侧最近 90 天窗口。顶层参数走 camelCase 映射,from/to 同名,
 * null 对应 Rust 的 `Option<String>::None`。
 */
export function usageStatsQuery(
  from?: string,
  to?: string,
): Promise<{ days: UsageDayRow[] }> {
  return invoke("usage_stats_query", { from: from ?? null, to: to ?? null });
}

export type UsagePeriod = "day" | "week" | "month";

/** 分桶键:day = 原日期;week = 该 ISO 周周一的日期;month = YYYY-MM。 */
export function bucketKey(date: string, period: UsagePeriod): string {
  if (!/^\d{4}-\d{2}-\d{2}$/.test(date)) return "";
  const parsed = new Date(`${date}T00:00:00Z`);
  if (!Number.isFinite(parsed.getTime()) || parsed.toISOString().slice(0, 10) !== date) return "";
  if (period === "day") return date;
  const [y, m, d] = date.split("-").map(Number);
  if (period === "month") return `${y}-${String(m).padStart(2, "0")}`;
  // week:UTC 日期对齐到周一(getUTCDay: 周日=0 → 周一序 (dow+6)%7)
  const dt = new Date(Date.UTC(y, m - 1, d));
  const dow = (dt.getUTCDay() + 6) % 7;
  dt.setUTCDate(dt.getUTCDate() - dow);
  const wy = dt.getUTCFullYear();
  const wm = String(dt.getUTCMonth() + 1).padStart(2, "0");
  const wd = String(dt.getUTCDate()).padStart(2, "0");
  return `${wy}-${wm}-${wd}`;
}

export interface UsageBucket {
  bucket: string;
  agent: string;
  provider_id: string;
  model_id: string;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  requests: number;
}

// Map key 分段符:agent / provider / model 边界可变,无分隔符拼接会撞键
// (如 "chat"+"x"+"yz" 与 "chat"+"xy"+"z"),用不可打印字符分段。
const KEY_SEP = "\u0001";

/**
 * 聚合:bucket × agent × provider × model;agents = null 表示全部。
 * 排序:bucket 升序 → agent 字母序 → total_tokens 降序。
 */
export function aggregateUsage(
  rows: UsageDayRow[],
  period: UsagePeriod,
  agents: Set<string> | null,
): UsageBucket[] {
  const acc = new Map<string, UsageBucket>();
  for (const r of rows) {
    if (agents && !agents.has(r.agent)) continue;
    const bucket = bucketKey(r.date, period);
    if (!bucket) continue;
    const key = [bucket, r.agent, r.provider_id, r.model_id].join(KEY_SEP);
    const b = acc.get(key) ?? {
      bucket,
      agent: r.agent,
      provider_id: r.provider_id,
      model_id: r.model_id,
      prompt_tokens: 0,
      completion_tokens: 0,
      total_tokens: 0,
      requests: 0,
    };
    b.prompt_tokens += r.prompt_tokens;
    b.completion_tokens += r.completion_tokens;
    b.total_tokens += r.total_tokens;
    b.requests += r.requests;
    acc.set(key, b);
  }
  return [...acc.values()].sort(
    (a, b) =>
      a.bucket.localeCompare(b.bucket) ||
      a.agent.localeCompare(b.agent) ||
      b.total_tokens - a.total_tokens,
  );
}

/** agent 清单:chat / cli 固定在前,其余字母序去重。 */
export function listAgents(rows: UsageDayRow[]): string[] {
  const set = new Set(rows.map((r) => r.agent));
  const pinned = ["chat", "cli"].filter((a) => set.delete(a));
  return [...pinned, ...[...set].sort()];
}

/** 特殊 provider:builtin / cli / custom,展示名由调用方翻 i18n。 */
export function isSpecialProvider(providerId: string): boolean {
  return providerId === "builtin" || providerId === "cli" || providerId === "custom";
}

// ─── 窗口期总量聚合(2026-10-22)────────────────────────────────────
// 总量区「四件套」:Token 总量 / 请求总量由调用方对 buckets 求和(原有),
// 按模型合计与按 Agent 合计由下面两个纯函数出 —— 都直接聚合原始日行
// (与分桶周期无关),并尊重同一个 agent 过滤集。

export interface UsageModelTotal {
  provider_id: string;
  model_id: string;
  total_tokens: number;
  requests: number;
}

export interface UsageAgentTotal {
  agent: string;
  total_tokens: number;
  requests: number;
}

/** 按 (provider, model) 合计整个窗口期;排序:total_tokens 降序 →
 *  provider_id → model_id 字母序(稳定,不因数据顺序抖动)。 */
export function aggregateByModel(
  rows: UsageDayRow[],
  agents: Set<string> | null,
): UsageModelTotal[] {
  const acc = new Map<string, UsageModelTotal>();
  for (const r of rows) {
    if (agents && !agents.has(r.agent)) continue;
    const key = [r.provider_id, r.model_id].join(KEY_SEP);
    const t = acc.get(key) ?? {
      provider_id: r.provider_id,
      model_id: r.model_id,
      total_tokens: 0,
      requests: 0,
    };
    t.total_tokens += r.total_tokens;
    t.requests += r.requests;
    acc.set(key, t);
  }
  return [...acc.values()].sort(
    (a, b) =>
      b.total_tokens - a.total_tokens ||
      a.provider_id.localeCompare(b.provider_id) ||
      a.model_id.localeCompare(b.model_id),
  );
}

/** 按 agent 合计整个窗口期;排序:total_tokens 降序 → agent 字母序。 */
export function aggregateByAgent(
  rows: UsageDayRow[],
  agents: Set<string> | null,
): UsageAgentTotal[] {
  const acc = new Map<string, UsageAgentTotal>();
  for (const r of rows) {
    if (agents && !agents.has(r.agent)) continue;
    const t = acc.get(r.agent) ?? { agent: r.agent, total_tokens: 0, requests: 0 };
    t.total_tokens += r.total_tokens;
    t.requests += r.requests;
    acc.set(r.agent, t);
  }
  return [...acc.values()].sort(
    (a, b) => b.total_tokens - a.total_tokens || a.agent.localeCompare(b.agent),
  );
}
