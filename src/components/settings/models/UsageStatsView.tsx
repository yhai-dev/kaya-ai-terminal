// 用量统计子视图(2026-10-21,Token 用量统计 Task 8;Settings 模型 tab
// 「模型库 | 用量统计」分段)。数据:进入视图查一次(Rust 默认最近 90 天
// 窗口),天/周/月切换在前端重分桶,不重发 IPC;提供手动刷新。
// 条形图纯 CSS,零图表库依赖。provider 展示:builtin / cli / custom 特判
// 翻 i18n(isSpecialProvider),其余经模型库 provider_id → 供应商名,
// 查不到回退 id 本身。

import { useCallback, useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  aggregateByAgent,
  aggregateByModel,
  aggregateUsage,
  isSpecialProvider,
  listAgents,
  usageStatsQuery,
  type UsageBucket,
  type UsageDayRow,
  type UsagePeriod,
} from "../../../lib/usageStats";
import { useStore } from "../../../lib/store";

export default function UsageStatsView() {
  const { t } = useTranslation("settings");
  const providers = useStore((s) => s.modelLibraryProviders);
  const [rows, setRows] = useState<UsageDayRow[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [period, setPeriod] = useState<UsagePeriod>("day");
  const [selected, setSelected] = useState<Set<string>>(new Set()); // 空集 = 全部
  const [groupByAgent, setGroupByAgent] = useState(false);

  const load = useCallback(async () => {
    try {
      const res = await usageStatsQuery();
      setRows(Array.isArray(res?.days) ? res.days : []);
    } catch {
      setRows([]);
    } finally {
      setLoaded(true);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const agents = useMemo(() => listAgents(rows), [rows]);
  const effectiveFilter = selected.size === 0 ? null : selected;
  const buckets = useMemo(
    () => aggregateUsage(rows, period, effectiveFilter),
    [rows, period, effectiveFilter],
  );
  const maxTotal = buckets.reduce((m, b) => Math.max(m, b.total_tokens), 0);
  const totalTokens = buckets.reduce((s, b) => s + b.total_tokens, 0);
  const totalRequests = buckets.reduce((s, b) => s + b.requests, 0);
  // 总量区(2026-10-22):按模型 / 按 Agent 合计整个窗口期(不分桶),
  // 与表格同一个 agent 过滤集 —— 过滤后总量与可见行保持一致。
  const modelTotals = useMemo(
    () => aggregateByModel(rows, effectiveFilter),
    [rows, effectiveFilter],
  );
  const agentTotals = useMemo(
    () => aggregateByAgent(rows, effectiveFilter),
    [rows, effectiveFilter],
  );

  const providerName = (id: string) => {
    if (isSpecialProvider(id)) {
      if (id === "cli") return "CLI";
      return t(id === "builtin" ? "usage.builtin" : "usage.custom");
    }
    return providers.find((p) => p.id === id)?.name ?? id;
  };

  const toggleAgent = (a: string) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(a)) next.delete(a);
      else next.add(a);
      return next;
    });
  };

  const renderRows = (list: UsageBucket[]) =>
    list.map((b) => (
      <div
        key={`${b.bucket}|${b.agent}|${b.provider_id}|${b.model_id}`}
        className="usage-row"
      >
        <span className="usage-cell">{b.bucket}</span>
        <span className="usage-cell">{b.agent}</span>
        <span className="usage-cell">
          {providerName(b.provider_id)} · {b.model_id}
        </span>
        <span
          className="usage-cell usage-total"
          title={t("usage.promptCompletion", {
            prompt: b.prompt_tokens,
            completion: b.completion_tokens,
          })}
        >
          {b.total_tokens.toLocaleString()}
        </span>
        <span className="usage-cell">{b.requests}</span>
        <span className="usage-bar">
          <span
            className="usage-bar-fill"
            style={{
              width: maxTotal > 0 ? `${(b.total_tokens / maxTotal) * 100}%` : 0,
            }}
          />
        </span>
      </div>
    ));

  return (
    <div className="usage-stats-view">
      <div className="usage-toolbar">
        <div className="usage-period-switch">
          {(["day", "week", "month"] as const).map((p) => (
            <button
              key={p}
              data-testid={`period-${p}`}
              className={period === p ? "active" : ""}
              onClick={() => setPeriod(p)}
            >
              {t(`usage.period.${p}`)}
            </button>
          ))}
        </div>
        <label className="usage-group-toggle">
          <input
            type="checkbox"
            data-testid="usage-group-by-agent"
            checked={groupByAgent}
            onChange={(e) => setGroupByAgent(e.target.checked)}
          />
          {t("usage.groupByAgent")}
        </label>
        <button onClick={() => void load()}>{t("usage.refresh")}</button>
      </div>

      <div className="usage-agent-chips">
        <button
          data-testid="agent-chip-all"
          className={selected.size === 0 ? "active" : ""}
          onClick={() => setSelected(new Set())}
        >
          {t("usage.allAgents")}
        </button>
        {agents.map((a) => (
          <button
            key={a}
            data-testid={`agent-chip-${a}`}
            className={selected.has(a) ? "active" : ""}
            onClick={() => toggleAgent(a)}
          >
            {a}
          </button>
        ))}
      </div>

      <div className="usage-summary">
        {t("usage.summary", {
          tokens: totalTokens.toLocaleString(),
          requests: totalRequests,
        })}
      </div>

      {/* 总量区(2026-10-22):Token 总量 / 请求总量在上行;此处补
          按模型与按 Agent 两个合计维度(整个窗口期,不分桶)。 */}
      {(modelTotals.length > 0 || agentTotals.length > 0) && (
        <div className="usage-totals" data-testid="usage-totals">
          <div className="usage-totals-col">
            <div className="usage-totals-title">{t("usage.totalByModel")}</div>
            {modelTotals.map((m) => (
              <div
                key={`${m.provider_id}|${m.model_id}`}
                className="usage-totals-row"
              >
                <span className="usage-totals-name">
                  {providerName(m.provider_id)} · {m.model_id}
                </span>
                <span className="usage-totals-value">
                  {t("usage.totalRow", {
                    tokens: m.total_tokens.toLocaleString(),
                    requests: m.requests,
                  })}
                </span>
              </div>
            ))}
          </div>
          <div className="usage-totals-col">
            <div className="usage-totals-title">{t("usage.totalByAgent")}</div>
            {agentTotals.map((a) => (
              <div key={a.agent} className="usage-totals-row">
                <span className="usage-totals-name">{a.agent}</span>
                <span className="usage-totals-value">
                  {t("usage.totalRow", {
                    tokens: a.total_tokens.toLocaleString(),
                    requests: a.requests,
                  })}
                </span>
              </div>
            ))}
          </div>
        </div>
      )}

      {loaded && buckets.length === 0 && (
        <div className="usage-empty">{t("usage.empty")}</div>
      )}

      {/* 口径脚注(2026-10-21,spec §3.2f):辅助 LLM 调用(快速决策层 /
          任务提炼)不经过 agent loop、不计入本统计 ⇒ 数字低于
          供应商账单。脚注缺失会被用户判定为「统计不准」。 */}
      <div className="usage-scope-note">{t("usage.scopeFootnote")}</div>

      {groupByAgent
        ? [...new Set(buckets.map((b) => b.agent))].map((agent) => (
            <section key={agent}>
              <h4>{agent}</h4>
              {renderRows(buckets.filter((b) => b.agent === agent))}
            </section>
          ))
        : renderRows(buckets)}
    </div>
  );
}
