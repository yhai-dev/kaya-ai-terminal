// 零内容请求指标:请求数 / 被改写请求数 / 上游 4xx / 精确恢复;
// 逐条请求事件收进默认折叠的审计区,并提供本机原始日志核验入口。
//
// 数据源只有 `gateway_request_stats` / `gateway_request_events` —— 请求事件
// 结构上就没有 original / token / field_path(spec §10.2),面板因此**不可能**
// 把内容上屏。父组件共享时间窗 / Agent / 模型 / 应用版本,`outcome` 由本面板
// 自管:它是请求侧独有维度,明细查询不支持它,两边不得互相串。
import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  gatewayRequestEvents,
  gatewayRequestStats,
  modelOfRoute,
  type RequestEvent,
  type RequestEventFilters,
  type RequestStats,
} from "../../../lib/gatewayPrivacy";
import GatewayLogLink from "./GatewayLogLink";

const PAGE = 50;

/** 结局短码词表(Rust `request_outcome` 单一来源);未知码回退原样显示。 */
const OUTCOMES = [
  "completed",
  "upstream_error",
  "client_aborted",
  "media_rejected",
  "tokenize_rejected",
  // 2026-10-28:路由缺可用凭据(ChatGPT 订阅缺账号身份)→ 请求零上游。
  "no_credential",
  "internal_error",
] as const;

/// 媒体维度短码(spec §10.3「媒体保留 / 媒体拒绝」;Rust
/// `RequestEventFilter::media` 单一来源)。`none` = 两者计数都为 0。
const MEDIA_FILTERS = ["preserved", "rejected", "none"] as const;

// 数值列按语义 class 对齐,与列序无关。
const COLS = [
  "time",
  "agent",
  "model",
  "protocol",
  "transformed",
  "restored",
  "outcome",
  "mediaPreserved",
  "mediaRejected",
  "status",
  "duration",
] as const;

export interface RequestStatsPanelProps {
  /** 与明细共享的时间窗(父组件的 range/clock 派生)。 */
  timeFilters: { since?: string; until?: string };
  agent: string | null;
  routeEntry: string | null;
  appVersion: string | null;
  /** 清空(成功或部分失败)后由父组件递增:请求事件是独立数据源,
   * 明细重查不代表请求事件也重查过。 */
  reloadToken: number;
}

function formatTs(ts: string): string {
  const date = new Date(ts);
  if (Number.isNaN(date.getTime())) return ts;
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

export default function RequestStatsPanel({
  timeFilters,
  agent,
  routeEntry,
  appVersion,
  reloadToken,
}: RequestStatsPanelProps) {
  const { t } = useTranslation("settings");
  const [outcome, setOutcome] = useState<string | null>(null);
  // 媒体维度与 outcome 一样属请求侧独有维度(明细查询不支持),由本面板
  // 自管:spec §10.3 的「媒体保留 / 媒体拒绝」筛选。
  const [media, setMedia] = useState<string | null>(null);
  const [stats, setStats] = useState<RequestStats | null>(null);
  const [events, setEvents] = useState<RequestEvent[]>([]);
  const [total, setTotal] = useState(0);
  const [statsError, setStatsError] = useState<object | null>(null);
  const [eventsError, setEventsError] = useState<object | null>(null);
  const [statsSource, setStatsSource] = useState<object | null>(null);
  const [eventsSource, setEventsSource] = useState<object | null>(null);

  const filters = useMemo<RequestEventFilters>(
    () => ({
      agent: agent ?? undefined,
      routeEntry: routeEntry ?? undefined,
      appVersion: appVersion ?? undefined,
      outcome: outcome ?? undefined,
      media: media ?? undefined,
      ...timeFilters,
    }),
    [agent, routeEntry, appVersion, outcome, media, timeFilters],
  );

  // 每次筛选或清除代次变化都有独立身份，切回旧筛选也不复用旧结果。
  const source = useMemo(() => ({}), [filters, reloadToken]);
  const visibleStats = statsSource === source ? stats : null;
  const visibleEvents = eventsSource === source ? events : [];

  useEffect(() => {
    let active = true;
    void gatewayRequestStats(filters).then((next) => {
      if (!active) return;
      setStats(next);
      setStatsSource(source);
      setStatsError(null);
    }).catch(() => {
      if (active) setStatsError(source);
    });
    return () => { active = false; };
  }, [filters, source]);

  useEffect(() => {
    let active = true;
    void gatewayRequestEvents(0, PAGE, filters).then((res) => {
      if (!active) return;
      setEvents(res.events);
      setEventsSource(source);
      setTotal(res.total);
      setEventsError(null);
    }).catch(() => {
      if (active) setEventsError(source);
    });
    return () => { active = false; };
  }, [filters, source]);

  const failed = statsError === source || eventsError === source;

  return (
    <section className="privacy-request-stats" data-testid="request-stats-panel">
      <div className="privacy-toolbar">
        <strong className="privacy-request-stats-title">
          {t("gatewayPrivacy.requestStats.title")}
        </strong>
        <label>
          {t("gatewayPrivacy.requestStats.outcomeLabel")}
          <select
            value={outcome ?? ""}
            onChange={(event) => setOutcome(event.target.value || null)}
            data-testid="request-outcome"
          >
            <option value="">{t("gatewayPrivacy.requestStats.outcome.all")}</option>
            {OUTCOMES.map((value) => (
              <option key={value} value={value}>
                {t(`gatewayPrivacy.requestStats.outcome.${value}`)}
              </option>
            ))}
          </select>
        </label>
        <label>
          {t("gatewayPrivacy.requestStats.mediaLabel")}
          <select
            value={media ?? ""}
            onChange={(event) => setMedia(event.target.value || null)}
            data-testid="request-media"
          >
            <option value="">{t("gatewayPrivacy.requestStats.media.all")}</option>
            {MEDIA_FILTERS.map((value) => (
              <option key={value} value={value}>
                {t(`gatewayPrivacy.requestStats.media.${value}`)}
              </option>
            ))}
          </select>
        </label>
      </div>

      {failed && (
        <p className="hint" data-testid="request-stats-error">
          {t("gatewayPrivacy.requestStats.loadFailed")}
        </p>
      )}

      {visibleStats && (
        <div
          className="privacy-request-metrics"
          role="group"
          aria-label={t("gatewayPrivacy.requestStats.metricsLabel")}
        >
          <span className="privacy-stat">
            {t("gatewayPrivacy.requestStats.total")}{" "}
            <b data-testid="request-stat-total">{visibleStats.total}</b>
          </span>
          <span className="privacy-stat">
            {t("gatewayPrivacy.requestStats.transformed")}{" "}
            <b data-testid="request-stat-transformed">{visibleStats.transformed}</b>
          </span>
          <span className="privacy-stat">
            {t("gatewayPrivacy.requestStats.upstream4xx")}{" "}
            <b data-testid="request-stat-upstream-4xx">{visibleStats.upstream_4xx}</b>
          </span>
          <span className="privacy-stat">
            {t("gatewayPrivacy.requestStats.restoredExact")}{" "}
            <b data-testid="request-stat-restored">{visibleStats.restored_exact}</b>
          </span>
        </div>
      )}

      <details className="privacy-request-audit" data-testid="request-audit">
        <summary data-testid="request-audit-toggle">
          {t("gatewayPrivacy.requestStats.auditToggle")}
        </summary>
        <p className="hint">{t("gatewayPrivacy.requestStats.auditHint")}</p>
        <GatewayLogLink kind="request" testId="open-request-log" />
      <div
        className="privacy-records-scroll"
        tabIndex={0}
        role="region"
        aria-label={t("gatewayPrivacy.requestStats.eventsLabel")}
        data-testid="request-events"
      >
        <table className="privacy-records privacy-request-events">
          <colgroup>
            {COLS.map((key) => (
              <col key={key} className={`privacy-col-${key}`} />
            ))}
          </colgroup>
          <thead>
            <tr>
              {COLS.map((key) => (
                <th key={key} scope="col" className={`privacy-cell${["transformed", "restored", "mediaPreserved", "mediaRejected", "status", "duration"].includes(key) ? " privacy-numeric" : ""}`}>
                  {t(`gatewayPrivacy.requestStats.col.${key}`)}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {visibleEvents.map((event) => (
              <tr
                // request_id 由本机 random 生成,理论上唯一;仍带 ts 兜底,
                // 防历史文件里出现重复 id 时 React 复用错行。
                key={`${event.request_id}:${event.ts}`}
                data-testid={`request-event-${event.request_id}`}
              >
                <td className="privacy-cell">{formatTs(event.ts)}</td>
                <td className="privacy-cell">{event.agent}</td>
                <td className="privacy-cell">
                  {modelOfRoute(event.route_entry) ??
                    t("gatewayPrivacy.unknownRoute")}
                </td>
                <td className="privacy-cell">
                  {event.protocol}
                  {event.stream ? ` · ${t("gatewayPrivacy.requestStats.stream")}` : ""}
                </td>
                <td className="privacy-cell privacy-numeric">{event.transformed_fields}</td>
                <td className="privacy-cell privacy-numeric">{event.restored_exact}</td>
                <td className="privacy-cell">
                  {t(`gatewayPrivacy.requestStats.outcome.${event.outcome}`, {
                    defaultValue: event.outcome,
                  })}
                </td>
                <td
                  className="privacy-cell privacy-numeric"
                  data-testid={`request-event-preserved-${event.request_id}`}
                >
                  {event.media_preserved}
                </td>
                <td
                  className="privacy-cell privacy-numeric"
                  data-testid={`request-event-rejected-${event.request_id}`}
                >
                  {event.media_rejected}
                </td>
                <td className="privacy-cell privacy-numeric">{event.upstream_status ?? "—"}</td>
                <td className="privacy-cell privacy-numeric" title={event.timing && t("gatewayPrivacy.requestStats.durationDetail", {
                  prepare: event.timing.first_attempt_ms ?? "—",
                  headers: event.timing.upstream_headers_ms,
                  first: event.timing.first_downstream_body_ms ?? "—",
                  attempts: event.timing.upstream_attempts,
                })}>
                  {event.timing ? t("gatewayPrivacy.requestStats.durationMs", { ms: event.timing.total_ms }) : "—"}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
        {eventsError !== source && eventsSource === source && visibleEvents.length === 0 && (
          <p className="hint" data-testid="request-events-empty">
            {t("gatewayPrivacy.requestStats.empty")}
          </p>
        )}
      </div>

      {visibleEvents.length > 0 && (
        <p className="hint" data-testid="request-events-summary">
          {t("gatewayPrivacy.requestStats.summary", {
            rows: visibleEvents.length,
            total,
          })}
        </p>
      )}
      </details>
    </section>
  );
}
