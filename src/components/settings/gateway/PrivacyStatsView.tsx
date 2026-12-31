// 模型网关隐私保护统计:概览分流 + 组合筛选 + 内容聚合明细 + 零内容请求指标。
// 原文/令牌默认遮罩,只在用户显式展开的行内上屏;所有查询与清除均在本机。
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  CONTENT_KINDS,
  gatewayPrivacyClear,
  gatewayPrivacyRecords,
  gatewayPrivacyStats,
  maskContent,
  modelOfRoute,
  type PrivacyConfidence,
  type PrivacyFilters,
  type PrivacyRecord,
  type PrivacyStats,
} from "../../../lib/gatewayPrivacy";
import { bucketKey, type UsagePeriod } from "../../../lib/usageStats";
import { askConfirm } from "../../../lib/confirmDialog";
import { toast } from "../../../lib/toast";
import RequestStatsPanel from "./RequestStatsPanel";
import GatewayLogLink from "./GatewayLogLink";

const PAGE = 200;
const TIME_RANGES = ["all", "today", "7d", "30d"] as const;
type TimeRange = (typeof TIME_RANGES)[number];

const COLS = [
  "time",
  "agent",
  "model",
  "category",
  "action",
  "original",
  "occurrences",
] as const;

function formatTs(ts?: string): string {
  if (!ts) return "—";
  const date = new Date(ts);
  if (Number.isNaN(date.getTime())) return ts;
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

export default function PrivacyStatsView() {
  const { t } = useTranslation("settings");
  const [stats, setStats] = useState<PrivacyStats | null>(null);
  const [records, setRecords] = useState<PrivacyRecord[]>([]);
  const [total, setTotal] = useState(0);
  const [rawTotal, setRawTotal] = useState(0);
  // 可清除记录数(2026-10-24 review):与 Rust 删除谓词同源。带时间窗时
  // 坏 ts 记录可见但不可删,`rawTotal` 不能拿来写确认文案 / 判禁用。
  const [clearableTotal, setClearableTotal] = useState(0);
  const [period, setPeriod] = useState<UsagePeriod>("day");
  const [range, setRange] = useState<TimeRange>("all");
  const [agent, setAgent] = useState<string | null>(null);
  const [category, setCategory] = useState<string | null>(null);
  const [action, setAction] = useState<string | null>(null);
  const [routeEntry, setRouteEntry] = useState<string | null>(null);
  const [confidence, setConfidence] = useState<PrivacyConfidence | null>(null);
  // 明细 v2 诊断维度(2026-10-26 Task 7):内容类型 / 决策原因 / 应用版本。
  // 三者只作用于**明细**;应用版本同时共享给请求指标面板(它是两边都支持
  // 的唯一维度)。文本输入与搜索框同款去抖 + trim,空白 = 无筛选。
  const [contentKind, setContentKind] = useState<string | null>(null);
  const [decisionReasonInput, setDecisionReasonInput] = useState("");
  const [decisionReason, setDecisionReason] = useState("");
  const [appVersionInput, setAppVersionInput] = useState("");
  const [appVersion, setAppVersion] = useState("");
  const [queryInput, setQueryInput] = useState("");
  const [query, setQuery] = useState("");
  // 请求指标面板的「重查令牌」:清空(成功或部分失败)后递增。请求事件是
  // 独立数据源,明细重查不代表它也重查过。
  const [requestReloadToken, setRequestReloadToken] = useState(0);
  // 清空部分失败(请求或兼容事件清理哨兵):此前已清内容不回滚,必须显式
  // 留痕,不能只说「清空失败」(那会被读成一条都没删)。
  const [clearPartial, setClearPartial] = useState(false);
  const [expanded, setExpanded] = useState<string | null>(null);
  const [clock, setClock] = useState(() => Date.now());
  // 就绪态与**当前筛选**绑定:筛选一变、或本次拉取失败,都视为未就绪,
  // 「清空当前视图」随之禁用 —— 否则确认文案里的条数与实际删除范围不同源。
  const [readyFiltersKey, setReadyFiltersKey] = useState<string | null>(null);
  const [statsError, setStatsError] = useState(false);
  const [recordsError, setRecordsError] = useState(false);
  // 明细请求代际闸(2026-10-21 review):快速连切筛选 chip 时,旧请求的
  // 响应可能后到并覆盖新结果(窗口极短,仅展示层)。每次 loadRecords 开跑
  // 取单调代际,落地前核最新 —— 被取代的响应整份丢弃(reject 同理,弃掉的
  // 旧失败不得清空新结果)。
  const requestGeneration = useRef(0);
  const statsGeneration = useRef(0);
  const confidenceFromChip = useRef(false);
  const confidenceBeforeChip = useRef<PrivacyConfidence | null>(null);

  useEffect(() => {
    const timer = window.setTimeout(() => setQuery(queryInput.trim()), 250);
    return () => window.clearTimeout(timer);
  }, [queryInput]);

  useEffect(() => {
    const timer = window.setTimeout(
      () => setDecisionReason(decisionReasonInput.trim()),
      250,
    );
    return () => window.clearTimeout(timer);
  }, [decisionReasonInput]);

  useEffect(() => {
    const timer = window.setTimeout(() => setAppVersion(appVersionInput.trim()), 250);
    return () => window.clearTimeout(timer);
  }, [appVersionInput]);

  const timeFilters = useMemo(() => {
    if (range === "all") return {};
    const start = new Date(clock);
    if (range === "today") {
      start.setHours(0, 0, 0, 0);
    } else {
      start.setTime(start.getTime() - (range === "7d" ? 7 : 30) * 24 * 60 * 60 * 1000);
    }
    return { since: start.toISOString() };
  }, [range, clock]);

  const filters = useMemo<PrivacyFilters>(
    () => ({
      agent: agent ?? undefined,
      category: category ?? undefined,
      action: action ?? undefined,
      routeEntry: routeEntry ?? undefined,
      confidence: confidence ?? undefined,
      contentKind: contentKind ?? undefined,
      decisionReason: decisionReason || undefined,
      appVersion: appVersion || undefined,
      query: query || undefined,
      ...timeFilters,
    }),
    [
      agent,
      category,
      action,
      routeEntry,
      confidence,
      contentKind,
      decisionReason,
      appVersion,
      query,
      timeFilters,
    ],
  );
  const hasActiveFilters = Object.values(filters).some((value) => value !== undefined);
  const hasPendingTextFilters =
    queryInput.trim() !== query ||
    decisionReasonInput.trim() !== decisionReason ||
    appVersionInput.trim() !== appVersion;
  // 筛选指纹:就绪态按它对齐(JSON 键序由上面的字面量固定,稳定可比)。
  const filtersKey = useMemo(() => JSON.stringify(filters), [filters]);
  const loaded = readyFiltersKey === filtersKey;
  const loadError = recordsError;
  const timeKey = JSON.stringify(timeFilters);
  const [statsSource, setStatsSource] = useState<string | null>(null);
  const visibleStats = statsSource === timeKey ? stats : null;
  const loadedRef = useRef(loaded);
  loadedRef.current = loaded;
  const sourceRef = useRef(filtersKey);
  sourceRef.current = filtersKey;
  const appendFlight = useRef<number | null>(null);
  const [appending, setAppending] = useState(false);
  const clearingRef = useRef(false);
  const [clearing, setClearing] = useState(false);

  const loadStats = useCallback(async () => {
    const generation = ++statsGeneration.current;
    setStatsSource(null);
    setStatsError(false);
    try {
      const next = await gatewayPrivacyStats(timeFilters);
      if (generation === statsGeneration.current) {
        setStats(next);
        setStatsSource(JSON.stringify(timeFilters));
        setStatsError(false);
      }
    } catch {
      // 失败保留上次已知统计:清空会让 Agent / 模型下拉塌成一项,
      // 看起来像筛选条件自己消失了,而实际只是这次查询失败。
      if (generation === statsGeneration.current) setStatsError(true);
    }
  }, [timeFilters]);

  const loadRecords = useCallback(
    async (offset: number, append: boolean) => {
      if (append && (!loadedRef.current || sourceRef.current !== filtersKey || appendFlight.current !== null)) return;
      const generation = ++requestGeneration.current;
      if (append) {
        appendFlight.current = generation;
        setAppending(true);
      } else {
        appendFlight.current = null;
        setAppending(false);
      }
      // 非追加请求发起即视为「未就绪」:刷新同筛选(range=all 时指纹不变)
      // 期间确认文案不能拿旧条数。
      if (!append) {
        setReadyFiltersKey(null);
        setRecordsError(false);
      }
      try {
        const res = await gatewayPrivacyRecords(offset, PAGE, filters);
        if (generation !== requestGeneration.current || sourceRef.current !== filtersKey) return;
        setTotal(res.total);
        setRawTotal(res.raw_total);
        setClearableTotal(res.clearable_total);
        setRecords((prev) => (append ? [...prev, ...res.records] : res.records));
        setReadyFiltersKey(filtersKey);
        setRecordsError(false);
      } catch {
        if (generation !== requestGeneration.current || sourceRef.current !== filtersKey) return;
        // initial 失败同时清 total(2026-10-22 复审 Minor 5):只清 records
        // 会留陈旧 total,空列表下「加载更多」残留。
        if (!append) {
          setRecords([]);
          setTotal(0);
          setRawTotal(0);
          setClearableTotal(0);
          // 失败 = 本筛选没有可信的条数,禁掉「按筛选清空」。
          setReadyFiltersKey(null);
        }
        setRecordsError(true);
      } finally {
        if (appendFlight.current === generation) {
          appendFlight.current = null;
          setAppending(false);
        }
      }
    },
    [filters, filtersKey],
  );

  // 清空成功后的重查必须用「最新」loader:清空命令在途时用户可能改了筛选,
  // 旧闭包会拿旧筛选重查。ref 在每次 loader 重建后的 effect 里同步(ref-sync
  // effect 声明在两个 load effect 之前,筛选变化时先更新 ref 再发查询)。
  const loadRecordsRef = useRef(loadRecords);
  const loadStatsRef = useRef(loadStats);
  useEffect(() => {
    loadRecordsRef.current = loadRecords;
    loadStatsRef.current = loadStats;
  }, [loadRecords, loadStats]);

  // 部分失败横幅只描述「那一次清空」:筛选一变就复位,否则过期提示会一直
  // 挂在别的视图上(2026-10-27 fix round 1 Minor 3)。
  useEffect(() => {
    setClearPartial(false);
  }, [filtersKey]);

  useEffect(() => {
    void loadStats();
  }, [loadStats]);
  useEffect(() => {
    setExpanded(null);
    void loadRecords(0, false);
  }, [loadRecords]);

  const agents = useMemo(() => {
    const values = new Set((stats?.by_agent ?? []).map((row) => row.agent));
    if (agent) values.add(agent);
    return [...values].sort();
  }, [stats, agent]);
  const models = useMemo(() => {
    const routes = new Set((stats?.by_route ?? []).map((row) => row.route_entry));
    if (routeEntry) routes.add(routeEntry);
    return [...routes].sort();
  }, [stats, routeEntry]);
  const categoryRows: {category: string; action: string; count: number | null}[] = [
    ...(visibleStats?.by_category ?? []),
  ];
  if (category && action && !categoryRows.some(row => row.category === category && row.action === action)) {
    categoryRows.push({category, action, count: null});
  }
  const catBuckets = useMemo(() => {
    // 嵌套 Map 而非字符串拼键:category / action 是可变文本,拼键会撞
    // (`usageStats` 因同类问题引入过不可打印分隔符)。
    const acc = new Map<string, Map<string, Map<string, number>>>();
    for (const row of visibleStats?.by_day ?? []) {
      const bucket = bucketKey(row.date, period);
      if (!bucket) continue;
      const byCategory = acc.get(bucket) ?? new Map<string, Map<string, number>>();
      const byAction = byCategory.get(row.category) ?? new Map<string, number>();
      byAction.set(row.action, (byAction.get(row.action) ?? 0) + row.count);
      byCategory.set(row.category, byAction);
      acc.set(bucket, byCategory);
    }
    const rows: { bucket: string; category: string; action: string; count: number }[] = [];
    for (const [bucket, byCategory] of acc) {
      for (const [bucketCategory, byAction] of byCategory) {
        for (const [bucketAction, count] of byAction) {
          rows.push({ bucket, category: bucketCategory, action: bucketAction, count });
        }
      }
    }
    return rows.sort((a, b) => a.bucket.localeCompare(b.bucket));
  }, [visibleStats, period]);

  const restoreConfidenceFromChip = () => {
    if (!confidenceFromChip.current) return;
    setConfidence(confidenceBeforeChip.current);
    confidenceFromChip.current = false;
    confidenceBeforeChip.current = null;
  };

  const selectAction = (next: string) => {
    const value = action === next ? null : next;
    setAction(value);
    // 动作计数来自全窗口 stats(与 category / confidence 无关)。在限定
    // 规则类型后叠加动作、或先点过类别标签(会置 heuristic)再点动作,
    // 都会出现「标签有数、列表为空」。点动作 = 按全窗口该动作查看,
    // 因此把这两个干扰维度一并清掉;关掉动作时同样清类别 —— 否则会留下
    // 「类别 chip 不高亮、列表却仍按类别过滤」的隐形条件。
    setCategory(null);
    if (value !== null) {
      setConfidence(null);
      confidenceFromChip.current = false;
      confidenceBeforeChip.current = null;
    } else {
      restoreConfidenceFromChip();
    }
  };

  // agent 切换顺带重置行展开态(2026-10-22 复审 Minor 2):展开 id 不在
  // 新列表时无可见影响,切回时会残留展开态。
  const onSelectAgent = (a: string | null) => {
    if (a === agent) return;
    // 查询身份先失效,再清空旧视图:初始重拉期间不得展示旧 agent 的
    // 记录,也不能用旧 records.length 发起 append 混进新查询。
    requestGeneration.current += 1;
    setRecords([]);
    setTotal(0);
    setRawTotal(0);
    setClearableTotal(0);
    setReadyFiltersKey(null);
    setExpanded(null);
    setAgent(a);
  };

  const selectCategory = (nextCategory: string, nextAction: string) => {
    const selected = category === nextCategory && action === nextAction;
    setCategory(selected ? null : nextCategory);
    setAction(selected ? null : nextAction);
    if (selected) {
      // 只回退**标签自己**引入的规则类型,恢复点击前的值;用户在下拉框
      // 亲手选的规则类型不被标签撤销改写。
      restoreConfidenceFromChip();
      return;
    }
    if (nextCategory === "entropy-string") {
      // 已经是 heuristic(含用户显式选择)时不认领所有权。
      if (confidence !== "heuristic") {
        confidenceBeforeChip.current = confidence;
        setConfidence("heuristic");
        confidenceFromChip.current = true;
      }
    } else if (confidence === "heuristic") {
      // 具名类别 + heuristic 是互斥组合。若 heuristic 是高熵标签临时引入,
      // 恢复它之前的值;若来自用户显式选择,则归位到具名规则并记录撤销前的值。
      if (confidenceFromChip.current) {
        setConfidence(confidenceBeforeChip.current);
        confidenceFromChip.current = false;
        confidenceBeforeChip.current = null;
      } else {
        confidenceBeforeChip.current = confidence;
        setConfidence("named");
        confidenceFromChip.current = true;
      }
    }
  };

  /** 删除已落定(含部分失败)后作废旧明细视图。
   *
   * 明细在磁盘上**已经**被清:作废清空前发出的明细请求(其中可能有「删除
   * 写入之前」读到的快照,包括命令在途时改筛选后发出的查询),并立即清空
   * 旧行 —— 在途响应不得复活已删记录,UI 也不得残留已删行。成功与请求 /
   * 兼容事件清理的部分失败路径,明细侧后果相同,必须同样处理
   * (2026-10-27 fix round 1 I-2)。
   */
  const invalidateDetailView = () => {
    requestGeneration.current += 1;
    setRecords([]);
    setTotal(0);
    setRawTotal(0);
    setClearableTotal(0);
    setReadyFiltersKey(null);
    setExpanded(null);
  };

  const onClear = async (all: boolean) => {
    if (clearingRef.current || (!all && hasPendingTextFilters)) return;
    clearingRef.current = true;
    setClearing(true);
    try {
      const ok = await askConfirm({
        message: !all && hasActiveFilters
          ? t("gatewayPrivacy.clearFilteredConfirm", { count: clearableTotal })
          : t("gatewayPrivacy.clearConfirm"),
      });
      if (!ok) return;
      try {
        const res = await gatewayPrivacyClear(all ? {} : filters);
        toast.info(t("gatewayPrivacy.cleared", { count: res.cleared }));
        setClearPartial(false);
        invalidateDetailView();
        // 全量清空同时清掉请求事件,面板必须重查(不能假定它已空)。
        setRequestReloadToken((token) => token + 1);
        // 用**最新** loader 按当前筛选重查 —— 重查一定在删除之后发出;
        // 若筛选随后再变,由 effect 以更高代际接管。
        await Promise.all([loadRecordsRef.current(0, false), loadStatsRef.current()]);
      } catch (error) {
        // 两个固定哨兵都表示**部分失败**:此前已清内容不回滚,不得说成
        // 「清空失败」或成功;两个数据源都要重查,真实状态由后端说了算。
        if (
          [
            "privacy_request_log_clear_failed",
            "privacy_compatibility_log_clear_failed",
          ].some((sentinel) => String(error).includes(sentinel))
        ) {
          setClearPartial(true);
          toast.error(t("gatewayPrivacy.clearPartialFailed"));
          // 明细侧后果与成功分支完全相同(磁盘已清):同样作废旧视图,
          // 否则已删行会留在屏上、且迟到的旧快照还能复活它们。
          invalidateDetailView();
          setRequestReloadToken((token) => token + 1);
          await Promise.all([loadRecordsRef.current(0, false), loadStatsRef.current()]);
          return;
        }
        setClearPartial(false);
        toast.error(t("gatewayPrivacy.clearFailed"));
      }
    } finally {
      clearingRef.current = false;
      setClearing(false);
    }
  };

  return (
    <div className="privacy-stats-view" data-testid="privacy-stats-view">
      <div className="privacy-toolbar">
        <div
          className="usage-period-switch"
          role="group"
          aria-label={t("gatewayPrivacy.rangeLabel")}
        >
          {TIME_RANGES.map((value) => (
            <button
              type="button"
              key={value}
              data-testid={`privacy-range-${value}`}
              className={range === value ? "active" : ""}
              onClick={() => {
                setClock(Date.now());
                setRange(value);
              }}
            >
              {t(`gatewayPrivacy.range.${value}`)}
            </button>
          ))}
        </div>
        <div
          className="usage-period-switch"
          role="group"
          aria-label={t("gatewayPrivacy.bucketLabel")}
        >
          {(["day", "week", "month"] as const).map((value) => (
            <button
              type="button"
              key={value}
              data-testid={`privacy-period-${value}`}
              className={period === value ? "active" : ""}
              onClick={() => setPeriod(value)}
            >
              {t(`usage.period.${value}`)}
            </button>
          ))}
        </div>
        <button
          type="button"
          className="ghost-btn"
          data-testid="privacy-refresh"
          onClick={() => {
            // 只刷新 clock:timeFilters / filters / 两个 loader 会随之重建,
            // effect 自然重发查询。同时修掉隔夜后「今天 / 近 7 天」仍按
            // 旧窗口取数的问题。显式再调两个 loader 会各多发一次请求。
            setClock(Date.now());
          }}
        >
          {t("gatewayPrivacy.refresh")}
        </button>
        {hasActiveFilters && (
          <button
            type="button"
            data-testid="privacy-clear"
            // 等输入去抖和当前查询完成，让确认条数与待清除的筛选一致。
            disabled={clearing || hasPendingTextFilters || !loaded || clearableTotal === 0}
            onClick={() => void onClear(false)}
          >
            {t("gatewayPrivacy.clearFiltered")}
          </button>
        )}
        <button
          type="button"
          className="ghost-btn"
          data-testid="privacy-clear-all"
          disabled={clearing}
          onClick={() => void onClear(true)}
        >
          {t("gatewayPrivacy.clear")}
        </button>
      </div>

      {(statsError || recordsError) && <GatewayLogLink kind="privacy" testId="open-privacy-log" />}

      {clearPartial && (
        <p className="hint" data-testid="privacy-clear-partial">
          {t("gatewayPrivacy.clearPartialFailed")}
        </p>
      )}

      <section className="privacy-overview" aria-label={t("gatewayPrivacy.overviewTitle")}>
        <div className="privacy-overview-heading">
          <strong>{t("gatewayPrivacy.overviewTitle")}</strong>
          <span className="hint">{t("gatewayPrivacy.overviewHint")}</span>
        </div>
        <div className="privacy-summary" role="group" aria-label={t("gatewayPrivacy.actionSummary")}>
          {[...(visibleStats?.by_action ?? [])]
            .sort((a, b) => Number(a.action !== "warned") - Number(b.action !== "warned"))
            .map((row) => (
              <button
                type="button"
                key={row.action}
                className={`privacy-chip privacy-summary-card ${row.action}${action === row.action ? " active" : ""}`}
                data-testid={`privacy-action-${row.action}`}
                onClick={() => selectAction(row.action)}
              >
                <strong>{t(`gatewayPrivacy.action.${row.action}`)} × {row.count}</strong>
                <span>{t("gatewayPrivacy.unique", { count: row.unique })}</span>
              </button>
            ))}
          {visibleStats?.total === 0 && <span>{t("gatewayPrivacy.empty")}</span>}
        </div>
        <p className="hint">{t("gatewayPrivacy.riskOrderHint")}</p>
      </section>

      <p className="hint" data-testid="privacy-stats-scope">{t("gatewayPrivacy.statsScopeHint")}</p>
      <p className="hint">{t("gatewayPrivacy.countScopeHint")}</p>
      {statsError && <p className="hint" data-testid="privacy-stats-error">{t("gatewayPrivacy.statsFailed")}</p>}
      {visibleStats && (
        <p className="hint" data-testid="privacy-restore-summary">
          {t("gatewayPrivacy.restoreSummary", {
            records: visibleStats.restored_records,
            events: visibleStats.restore_events,
          })}
        </p>
      )}

      <div className="usage-agent-chips">
        <button
          type="button"
          data-testid="privacy-agent-chip-all"
          className={agent === null ? "active" : ""}
          onClick={() => onSelectAgent(null)}
        >
          {t("usage.allAgents")}
        </button>
        {agents.map((value) => (
          <button
            type="button"
            key={value}
            data-testid={`privacy-agent-chip-${value}`}
            className={agent === value ? "active" : ""}
            onClick={() => onSelectAgent(agent === value ? null : value)}
          >
            {value}
          </button>
        ))}
      </div>

      <div
        className="privacy-summary"
        role="group"
        aria-label={t("gatewayPrivacy.categorySummary")}
      >
        {categoryRows.map((row) => (
          <button
            type="button"
            key={`${row.category}|${row.action}`}
            className={`privacy-chip${
              category === row.category && action === row.action ? " active" : ""
            }`}
            data-testid={`privacy-category-${row.category}-${row.action}`}
            onClick={() => selectCategory(row.category, row.action)}
          >
            {row.category} · {t(`gatewayPrivacy.action.${row.action}`)} {row.count !== null ? `× ${row.count}` : ""}
          </button>
        ))}
      </div>

      {action && !visibleStats?.by_action.some(row => row.action === action) && (
        <button type="button" data-testid="privacy-selected-action" onClick={() => selectAction(action)}>{t(`gatewayPrivacy.action.${action}`)} ×</button>
      )}
      {/* 请求指标与明细共享时间窗 / Agent / 模型 / 应用版本;outcome 由面板
          自管(请求侧独有维度),内容类型 / 决策原因只作用于明细。 */}
      <RequestStatsPanel
        timeFilters={timeFilters}
        agent={agent}
        routeEntry={routeEntry}
        appVersion={appVersion || null}
        reloadToken={requestReloadToken}
      />

      <details className="privacy-advanced" data-testid="privacy-advanced">
        <summary data-testid="privacy-advanced-toggle">{t("gatewayPrivacy.advancedToggle")}</summary>
      <div className="privacy-filter-grid">
        <label className="privacy-search-field">
          {t("gatewayPrivacy.searchLabel")}
          <input
            type="search"
            value={queryInput}
            onChange={(event) => setQueryInput(event.target.value)}
            placeholder={t("gatewayPrivacy.searchPlaceholder")}
            autoComplete="off"
            spellCheck={false}
            data-testid="privacy-search"
          />
        </label>
        <label>
          {t("gatewayPrivacy.col.model")}
          <select
            value={routeEntry ?? ""}
            onChange={(event) => setRouteEntry(event.target.value || null)}
            data-testid="privacy-model"
          >
            <option value="">{t("gatewayPrivacy.allModels")}</option>
            {models.map((route) => (
              <option key={route} value={route}>
                {modelOfRoute(route) ?? t("gatewayPrivacy.unknownRoute")} · {route}
              </option>
            ))}
          </select>
        </label>
        <label>
          {t("gatewayPrivacy.confidenceLabel")}
          <select
            value={confidence ?? ""}
            onChange={(event) => {
              // 用户显式选择:此后类别标签的取消不再改动它。
              confidenceFromChip.current = false;
              setConfidence((event.target.value || null) as PrivacyConfidence | null);
            }}
            data-testid="privacy-confidence"
          >
            <option value="named">{t("gatewayPrivacy.confidence.named")}</option>
            <option value="named_secret">
              {t("gatewayPrivacy.confidence.named_secret")}
            </option>
            <option value="validated_pii">
              {t("gatewayPrivacy.confidence.validated_pii")}
            </option>
            <option value="pattern_pii">
              {t("gatewayPrivacy.confidence.pattern_pii")}
            </option>
            <option value="heuristic">{t("gatewayPrivacy.confidence.heuristic")}</option>
            <option value="">{t("gatewayPrivacy.confidence.all")}</option>
          </select>
        </label>
        <label>
          {t("gatewayPrivacy.contentKindLabel")}
          <select
            value={contentKind ?? ""}
            onChange={(event) => setContentKind(event.target.value || null)}
            data-testid="privacy-content-kind"
          >
            <option value="">{t("gatewayPrivacy.contentKind.all")}</option>
            {CONTENT_KINDS.map((value) => (
              <option key={value} value={value}>
                {t(`gatewayPrivacy.contentKind.${value}`)}
              </option>
            ))}
          </select>
        </label>
        <label>
          {t("gatewayPrivacy.decisionReasonLabel")}
          <input
            type="search"
            value={decisionReasonInput}
            onChange={(event) => setDecisionReasonInput(event.target.value)}
            placeholder={t("gatewayPrivacy.decisionReasonPlaceholder")}
            autoComplete="off"
            spellCheck={false}
            data-testid="privacy-decision-reason"
          />
        </label>
        <label>
          {t("gatewayPrivacy.appVersionLabel")}
          <input
            type="search"
            value={appVersionInput}
            onChange={(event) => setAppVersionInput(event.target.value)}
            placeholder={t("gatewayPrivacy.appVersionPlaceholder")}
            autoComplete="off"
            spellCheck={false}
            data-testid="privacy-app-version"
          />
        </label>
      </div>

      <div
        className="privacy-cat-table"
        role="group"
        aria-label={t("gatewayPrivacy.trendLabel")}
      >
        {catBuckets.map((row) => (
          <div
            key={`${row.bucket}\u0001${row.category}\u0001${row.action}`}
            className="usage-row"
          >
            <span className="usage-cell" data-testid="privacy-trend-bucket">
              {row.bucket}
            </span>
            <span className="usage-cell">{row.category}</span>
            <span className="usage-cell">{t(`gatewayPrivacy.action.${row.action}`)}</span>
            <span className="usage-cell">{row.count}</span>
          </div>
        ))}
      </div>
      </details>

      {loaded && (
        <p className="hint" data-testid="privacy-list-summary">
          {t("gatewayPrivacy.recordSummary", { rows: total, raw: rawTotal })}
        </p>
      )}
      {loadError && (
        <p className="hint" data-testid="privacy-load-error">
          {t("gatewayPrivacy.readRecovery")}
        </p>
      )}
      <div
        className="privacy-records-scroll"
        tabIndex={0}
        role="region"
        aria-label={t("gatewayPrivacy.recordsLabel")}
      >
        <table className="privacy-records">
          {/* table-layout: fixed 下靠 colgroup 定列宽;否则自动布局会忽略
              td 的 max-width,一条超长原文就能把整表撑到几千像素。 */}
          <colgroup>
            {COLS.map((key) => (
              <col key={key} className={`privacy-col-${key}`} />
            ))}
          </colgroup>
          <thead>
            <tr>
              {COLS.map((key) => (
                <th key={key} scope="col" className={`privacy-cell${key === "occurrences" ? " privacy-numeric" : ""}`}>
                  {t(`gatewayPrivacy.col.${key}`)}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {records.map((record) => {
              const open = expanded === record.id;
              const show = (value?: string) => {
                if (value === undefined) return "—";
                return open ? value : maskContent(value);
              };
              const toggle = () => setExpanded(open ? null : record.id);
              return [
                <tr
                  key={`${record.id}-main`}
                  data-testid={`privacy-record-${record.id}`}
                  className={`privacy-record privacy-risk-${record.action}${open ? " open" : ""}`}
                  onClick={toggle}
                >
                  <td className="privacy-cell" data-label={t("gatewayPrivacy.col.time")}>
                    <button
                      type="button"
                      className="privacy-time-toggle"
                      aria-expanded={open}
                      aria-label={t("gatewayPrivacy.toggleRow", {
                        category: record.category,
                        action: t(`gatewayPrivacy.action.${record.action}`),
                      })}
                      onClick={(event) => {
                        event.stopPropagation();
                        toggle();
                      }}
                    >
                      {formatTs(record.ts)}
                    </button>
                  </td>
                  <td className="privacy-cell" data-label={t("gatewayPrivacy.col.agent")}>
                    {record.agent}
                  </td>
                  <td
                    className="privacy-cell"
                    data-label={t("gatewayPrivacy.col.model")}
                    data-testid={`record-model-${record.id}`}
                  >
                    {modelOfRoute(record.route_entry) ?? t("gatewayPrivacy.unknownRoute")}
                  </td>
                  <td className="privacy-cell" data-label={t("gatewayPrivacy.col.category")}>
                    {record.category}
                  </td>
                  <td className="privacy-cell" data-label={t("gatewayPrivacy.col.action")}>
                    <span className={`privacy-action-badge ${record.action}`}>
                      {t(`gatewayPrivacy.action.${record.action}`)}
                    </span>
                  </td>
                  <td
                    className="privacy-cell"
                    data-label={t("gatewayPrivacy.col.original")}
                    data-testid={`record-original-${record.id}`}
                  >
                    {show(record.original)}
                  </td>
                  <td
                    className="privacy-cell privacy-numeric"
                    data-label={t("gatewayPrivacy.col.occurrences")}
                    data-testid={`record-occurrences-${record.id}`}
                  >
                    {record.occurrences ?? 1}
                  </td>
                </tr>,
                open ? (
                  <tr key={`${record.id}-details`} className="privacy-record-details">
                    <td colSpan={COLS.length}>
                      {record.action === "warned" ? (
                        <p
                          className="privacy-risk-explanation"
                          data-testid={`record-protection-${record.id}`}
                        >
                          {t("gatewayPrivacy.warnedExplanation")}
                        </p>
                      ) : (
                        <>
                          <p data-testid={`record-protection-${record.id}`}>
                            {t("gatewayPrivacy.tokenizedExplanation")}
                          </p>
                          <p
                            className="hint"
                            data-testid={`record-restore-explanation-${record.id}`}
                          >
                            {t(
                              record.restore_count > 0
                                ? "gatewayPrivacy.restoreCompleted"
                                : "gatewayPrivacy.restoreNone",
                              { count: record.restore_count },
                            )}
                          </p>
                        </>
                      )}
                      <dl className="privacy-detail-grid">
                        <div>
                          <dt>{t("gatewayPrivacy.col.token")}</dt>
                          <dd data-testid={`record-token-${record.id}`}>{show(record.token)}</dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.occurrences")}</dt>
                          <dd>{record.occurrences ?? 1}</dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.firstSeen")}</dt>
                          <dd data-testid={`record-first-seen-${record.id}`}>
                            {formatTs(record.first_seen)}
                          </dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.restoreCount")}</dt>
                          <dd>{record.restore_count}</dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.lastRestore")}</dt>
                          <dd data-testid={`record-last-restore-${record.id}`}>
                            {formatTs(record.last_restore_ts)}
                          </dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.contentKind")}</dt>
                          <dd data-testid={`record-content-kind-${record.id}`}>
                            {record.content_kind
                              ? t(`gatewayPrivacy.contentKind.${record.content_kind}`, {
                                  defaultValue: record.content_kind,
                                })
                              : t("gatewayPrivacy.unknownContentKind")}
                          </dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.decisionReason")}</dt>
                          <dd data-testid={`record-decision-reason-${record.id}`}>
                            {record.decision_reason ?? t("gatewayPrivacy.unknownValue")}
                          </dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.protocol")}</dt>
                          <dd>{record.protocol ?? "—"}</dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.fieldPath")}</dt>
                          <dd data-testid={`record-field-path-${record.id}`}>
                            <code>{record.field_path ?? "—"}</code>
                          </dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.requestId")}</dt>
                          <dd data-testid={`record-request-id-${record.id}`}>
                            <code>{record.request_id ?? "—"}</code>
                          </dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.rawTime")}</dt>
                          <dd data-testid={`record-raw-time-${record.id}`}>
                            <code>{record.ts}</code>
                          </dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.recordId")}</dt>
                          <dd><code>{record.id}</code></dd>
                        </div>
                        <div>
                          <dt>{t("gatewayPrivacy.col.version")}</dt>
                          <dd data-testid={`record-version-${record.id}`}>
                            <span>{record.app_version ?? t("gatewayPrivacy.unknownVersion")}</span>
                            {record.rule_version && (
                              <span className="privacy-sub"> · {record.rule_version}</span>
                            )}
                          </dd>
                        </div>
                      </dl>
                      <p className="hint">{t("gatewayPrivacy.logVerifyHint")}</p>
                      <GatewayLogLink kind="privacy" testId={`record-open-log-${record.id}`} />
                    </td>
                  </tr>
                ) : null,
              ];
            })}
          </tbody>
        </table>
        {loaded && records.length === 0 && !loadError && (
          <p className="hint" data-testid="privacy-empty">
            {hasActiveFilters
              ? t("gatewayPrivacy.emptyFiltered")
              : t("gatewayPrivacy.empty")}
          </p>
        )}
      </div>

      {loaded && records.length < total && (
        <button type="button" disabled={appending} onClick={() => void loadRecords(records.length, true)}>
          {t("gatewayPrivacy.loadMore")}
        </button>
      )}
    </div>
  );
}
