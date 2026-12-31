import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { useTranslation } from "react-i18next";
import { toast } from "../lib/toast";
import { openExternalUrl } from "../lib/tauri";
import { useProviderCatalog } from "../lib/providerCatalog";
import { useOptionalAppNavigation } from "./AppNavigation";
import {
  GATEWAY_ALIAS_DOC_URL,
  gatewayGetStatus,
  gatewaySetEnabled,
  gatewaySetFlags,
  type GatewayStatus,
} from "../lib/gateway";
import { formatContextWindow, modelLibraryList, type ModelProvider } from "../lib/modelLibrary";
import {
  groupCatalogRows,
  mergeGatewayCatalog,
  mergedRowReasonGlobal,
  rowHasResponsesUpstreamAdapter,
  servableAgentIds,
  type MergedGatewayRow,
} from "../lib/modelStatus";

/** Rust 侧 owner 互斥错误的 sentinel 前缀(gateway_tauri.rs ensure_not_blocked)。 */
const OWNER_BLOCKED_PREFIX = "gateway_owner_blocked:";

const PRIVACY_DOC_URL =
  "https://github.com/yhai-dev/kaya-ai-terminal/blob/main/docs/PRIVACY.md";

/** 从错误串里提取 owner-blocked 的占用方 variant;非该错误返回 null。 */
function ownerBlockedVariant(e: unknown): string | null {
  const s = String(e);
  const i = s.indexOf(OWNER_BLOCKED_PREFIX);
  if (i < 0) return null;
  return s.slice(i + OWNER_BLOCKED_PREFIX.length).trim() || "unknown";
}

export function SettingsGateway() {
  const { t } = useTranslation("settings");
  const navigation = useOptionalAppNavigation();
  const [status, setStatus] = useState<GatewayStatus | null>(null);
  // 启停 / flags 的在飞标记(同一把锁:都是写共享 config 的操作)。
  const [busy, setBusy] = useState(false);
  const writeLock = useRef(false);
  // 2026-10-19 全量目录 Task 16:模型目录只读区块的库侧输入(model_library_list)。
  // null = 加载中 / 未加载;读失败按空库降级(目录退化为网关快照行)。
  const [providers, setProviders] = useState<ModelProvider[] | null>(null);
  // 目录徽标的视觉能力来自共享目录缓存;订阅保证冷启动加载到达后重算。
  const providerCatalog = useProviderCatalog();
  // 目录读取可能触发网关自愈,晚发出的状态读也要能压过更早的旧快照。
  const statusEpoch = useRef(0);

  const refreshStatus = useCallback(async () => {
    const epoch = ++statusEpoch.current;
    try {
      const next = await gatewayGetStatus();
      if (epoch === statusEpoch.current) setStatus(next);
    } catch {
      // 状态查询失败不打扰用户,面板保留上次已知状态(同 SettingsRemote 口径)
    }
  }, []);

  useEffect(() => {
    void refreshStatus();
    modelLibraryList()
      .then((list) => setProviders(Array.isArray(list) ? list : []))
      .catch(() => setProviders([]))
      .finally(() => {
        // model_library_list 会为已授权外部访问按需拉起内部监听;目录读完后
        // 必须再读一次权威网关状态,否则页面会停在恢复前的 stopped 快照。
        void refreshStatus();
      });
  }, [refreshStatus]);

  // ─── 2026-10-19 全量目录 Task 16:模型目录只读区块(design §10.2)──────
  // 复用 Task 15 的 mergeGatewayCatalog(agentId = null = agent 无关排序:
  // 无绑定提升 / 无「该 agent 不可服务」桶),库 × 网关快照合并;只读,
  // 编辑入口在「设置 → 模型」。

  /** 目录合并行(库 × 网关快照)。providers 未载 / 读失败按空库降级。 */
  const catalogRows = useMemo<MergedGatewayRow[]>(
    () =>
      Array.isArray(providers)
        ? mergeGatewayCatalog({ providers, bindings: {}, agentId: null }, status)
        : [],
    [providers, status, providerCatalog],
  );

  /** 网关在跑 ⟺ 快照是路由事实(与 Agents 卡目录同口径:未启用 / 异
   *  variant 持有 → 目录按库展示,凭据就绪状态未知,不按缺凭据灰显)。 */
  const gatewayLive = status?.enabled === true && status?.running === true;

  /** 行展示态原因(agent 无关;未跑时缺少凭据不算原因)。 */
  const catalogRowReason = (row: MergedGatewayRow) =>
    mergedRowReasonGlobal(row, gatewayLive);

  const catalogStats = useMemo(() => {
    const providerCount = new Set(
      catalogRows.filter((r) => !r.foreign).map((r) => r.provider_id),
    ).size;
    const available = catalogRows.filter((r) => catalogRowReason(r) === null).length;
    return { providerCount, available, unavailable: catalogRows.length - available };
    // catalogRowReason 依赖 gatewayLive:一并进 deps(与 SettingsAgents 同写法)。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [catalogRows, gatewayLive]);

  /** 分组渲染:相邻同 provider 归一组(实现抽到 modelStatus.groupCatalogRows,
   *  与 SettingsAgents 网关卡共用)。 */
  const catalogGroups = useMemo(() => groupCatalogRows(catalogRows), [catalogRows]);

  const blocked = status?.blocked_by != null;

  /** 写操作共用的错误出口:owner 冲突 / 常驻禁止关闭 / 令牌表读取失败走本地化提示,
   *  其余裸错误上 toast;两种分支都重拉一次状态(占用事实可能刚发生 / 面板显示可能已过时)。 */
  const handleWriteError = useCallback(
    (e: unknown) => {
      const message = (e instanceof Error ? e.message : String(e))
        .trim()
        .replace(/^Error:\s*/, "");
      const variant = ownerBlockedVariant(e);
      if (variant !== null) {
        toast.error(t("gateway.ownerBlocked", { variant }));
      } else if (message === "gateway_always_on") {
        toast.error(t("gateway.alwaysOn"));
      } else if (message === "gateway_token_map_load_failed") {
        toast.error(t("gateway.tokenMapStartFailed"));
      } else {
        toast.error(t("gateway.toggleFailed", { error: String(e) }));
      }
      void refreshStatus();
    },
    [t, refreshStatus],
  );

  const runWrite = useCallback(
    async (op: () => Promise<GatewayStatus>) => {
      if (writeLock.current || status === null || blocked) return;
      writeLock.current = true;
      setBusy(true);
      try {
        const next = await op();
        // 写入成功回执也是新的权威状态:作废此前仍在途的状态读取,防止
        // 迟到的旧快照覆盖成功写入后的页面展示。
        statusEpoch.current += 1;
        setStatus(next);
      } catch (e) {
        handleWriteError(e);
      } finally {
        setBusy(false);
        writeLock.current = false;
      }
    },
    [status, blocked, handleWriteError],
  );

  const onRetryStart = useCallback(
    () => runWrite(() => gatewaySetEnabled(true)),
    [runWrite],
  );

  const onFlag = useCallback(
    (flag: "claude_direct" | "external_access", v: boolean) =>
      runWrite(() => gatewaySetFlags({ [flag]: v })),
    [runWrite],
  );

  const statusText =
    status === null
      ? ""
      : blocked
        ? t("gateway.statusBlocked", { variant: status.blocked_by })
        : status.running
          ? t("gateway.statusRunning", { port: status.port })
          : t("gateway.statusStopped");

  return (
    <div className="settings-section" data-testid="settings-gateway-panel">
      <h3>{t("gateway.title")}</h3>
      <div className="settings-context-links">
        <button className="ghost-btn" data-testid="settings-gateway-protection-link"
          onClick={() => void navigation?.navigate({ kind: "settings", page: "output-protection" },
            { location: { kind: "settings", page: "gateway" } })}>
          {t("tab.output-protection")}
          {status && ` · ${t(`scrubber.${status.scrub_level}`)}`}
        </button>
        <button className="ghost-btn" onClick={() => void navigation?.navigate(
          { kind: "tool", page: "gateway-privacy" }, { location: { kind: "settings", page: "gateway" } })}>
          {t("gatewayPrivacy.title")}
        </button>
      </div>
      {/* ② 说明文案:流量脱敏 + key 不落配置 + PRIVACY 链接 */}
      <p className="hint">{t("gateway.hint")}</p>
      <p className="hint">
        <button
          type="button"
          className="ghost-btn"
          onClick={() => void openExternalUrl(PRIVACY_DOC_URL)}
          data-testid="settings-gateway-privacy-link"
        >
          {t("gateway.privacyLink")}
        </button>
      </p>

      {/* ① 网关状态行（内部监听默认常驻，仅异常停止且未被占用时显示重试启动） */}
      <p className="hint" data-testid="settings-gateway-status">
        {statusText}
      </p>
      {status !== null && !status.running && !blocked && (
        <div className="form-row">
          <button
            type="button"
            className="ghost-btn"
            disabled={busy}
            onClick={() => void onRetryStart()}
            data-testid="settings-gateway-retry"
          >
            {t("gateway.retryStart")}
          </button>
        </div>
      )}
      {blocked && (
        <p className="hint" data-testid="settings-gateway-blocked-hint">
          {t("gateway.blockedHint", { variant: status.blocked_by })}
        </p>
      )}

      <div className="form-row">
        <label className="form-row-checkbox">
          <input
            type="checkbox"
            checked={status?.enabled ?? false}
            disabled={busy || status === null || blocked}
            onChange={(e) => void onFlag("external_access", e.target.checked)}
            data-testid="settings-gateway-external-access"
          />
          {t("gateway.externalAccess")}
        </label>
        <p className="hint">{t("gateway.externalAccessHint")}</p>
      </div>

      {/* ④ Claude 不由 kaya 托管开关(§16-E2;2026-10-14 严格边界改义:
          开启 = kaya 不为 Claude Code 写任何托管配置,已写入的撤除) */}
      <div className="form-row">
        <label className="form-row-checkbox">
          <input
            type="checkbox"
            checked={status?.claude_direct ?? false}
            disabled={busy || status === null || blocked}
            onChange={(e) => void onFlag("claude_direct", e.target.checked)}
            data-testid="settings-gateway-claude-direct"
          />
          {t("gateway.claudeDirect")}
        </label>
        <p className="hint">{t("gateway.claudeDirectHint")}</p>
      </div>

      {/* ⑥ 命中计数 */}
      {status !== null && (
        <div className="form-row">
          <label>{t("gateway.counters")}</label>
          <div data-testid="settings-gateway-counters">
            <span className="hint">
              {t("gateway.counterTokenized")}: {status.tokenized_requests}
            </span>{" "}
            <span className="hint">
              {t("gateway.counterWarned")}: {status.warned_events}
            </span>{" "}
            <span className="hint">
              {t("gateway.counterUnknown")}: {status.unknown_paths}
            </span>
          </div>
        </div>
      )}

      {/* ⑦ 模型目录只读区块(2026-10-19 全量目录 Task 16,design §10.2):
          库 × 网关快照合并,三协议徽标 + 适配徽标 + 「可服务 agent」标签;
          只读,编辑在「模型」tab。400 文案的 docs_url 同链接上屏。 */}
      <h3>{t("gateway.catalog.title")}</h3>
      <p className="hint">{t("gateway.catalog.hint")}</p>
      <p className="hint">
        <button
          type="button"
          className="ghost-btn"
          onClick={() => void openExternalUrl(GATEWAY_ALIAS_DOC_URL)}
          data-testid="settings-gateway-catalog-doc-link"
        >
          {t("gateway.catalog.docLink")}
        </button>
      </p>
      <div
        className="agent-gateway-catalog"
        data-testid="settings-gateway-catalog"
      >
        {status !== null && (
          <div className="agent-gateway-catalog-head">
            <span>
              {t("agents.gateway.catalog.stats", {
                providers: catalogStats.providerCount,
                available: catalogStats.available,
                unavailable: catalogStats.unavailable,
              })}
            </span>
          </div>
        )}
        {status !== null && !gatewayLive && (
          <span className="hint" data-testid="settings-gateway-catalog-off">
            {status.running
              ? t("agents.gateway.catalog.externalAccessOff")
              : t("agents.gateway.catalog.gatewayOff")}
          </span>
        )}
        {status !== null &&
          (catalogRows.length === 0 ? (
            <p className="hint" data-testid="settings-gateway-catalog-empty">
              {t("gateway.catalog.empty")}
            </p>
          ) : (
            <ul className="agent-catalog-list">
              {catalogGroups.map((g) => (
                <li key={g.providerId}>
                  <div
                    className="agent-catalog-provider"
                    data-testid={`settings-gateway-catalog-group-${g.providerId}`}
                  >
                    {g.providerName}
                  </div>
                  <ul className="agent-catalog-rows">
                    {g.rows.map((row) => {
                      const reason = catalogRowReason(row);
                      return (
                        <li
                          key={row.key}
                          className={
                            reason !== null
                              ? "agent-catalog-row agent-catalog-row--off"
                              : "agent-catalog-row"
                          }
                          data-testid={`settings-gateway-catalog-row-${row.key}`}
                        >
                          <span className="agent-catalog-row-name">
                            {row.display_name}
                          </span>
                          <code className="agent-catalog-alias">{row.alias}</code>
                          <span className="agent-catalog-badges">
                            {row.anthropic && (
                              <span className="agent-chip">
                                {t("agents.gateway.protocol.anthropic")}
                              </span>
                            )}
                            {row.openai_chat && (
                              <span className="agent-chip">
                                {t("agents.gateway.protocol.chat")}
                              </span>
                            )}
                            {row.openai_responses && (
                              <span className="agent-chip">
                                {t("agents.gateway.protocol.responses")}
                              </span>
                            )}
                            {row.adapter === "responses_to_chat" && (
                              <span className="agent-chip agent-chip--warn">
                                {t("agents.gateway.catalog.adapter")}
                              </span>
                            )}
                            {/* 2026-10-28(OpenAI ChatGPT 订阅固定契约):Chat /
                                Anthropic 入站 → Responses 上游的**反向**
                                适配 —— 中性徽标(一行多协议,逐协议标注会
                                在 Codex 行上误导)。 */}
                            {rowHasResponsesUpstreamAdapter(row) && (
                              <span
                                className="agent-chip agent-chip--warn"
                                data-testid={`settings-gateway-catalog-responses-upstream-adapter-${row.key}`}
                              >
                                {t("agents.gateway.catalog.responsesUpstreamAdapter")}
                              </span>
                            )}
                            {reason === null && row.openai_responses && row.responses_compact_passthrough === false && (
                              <span className="agent-chip agent-chip--warn">
                                {t("agents.gateway.catalog.compactUnavailable")}
                              </span>
                            )}
                            {reason === null && row.anthropic && row.anthropic_count_tokens_passthrough === false && (
                              <span className="agent-chip agent-chip--warn">
                                {t("agents.gateway.catalog.countTokensUnavailable")}
                              </span>
                            )}
                            {gatewayLive && row.credential_ready && (
                              <span className="agent-chip">
                                {t("agents.gateway.catalog.credential")}
                              </span>
                            )}
                            {row.vision && (
                              <span className="agent-chip">
                                {t("agents.gateway.catalog.vision")}
                              </span>
                            )}
                            {row.context_window != null && (
                              <span className="agent-chip">
                                {t("agents.gateway.catalog.context", {
                                  value: formatContextWindow(row.context_window),
                                })}
                              </span>
                            )}
                            {row.max_output_tokens != null && (
                              <span className="agent-chip">
                                {t("agents.gateway.catalog.output", {
                                  value: formatContextWindow(row.max_output_tokens),
                                })}
                              </span>
                            )}
                          </span>
                          {/* 「可服务 agent」标签(design §10.2):行协议切片 ×
                              四家内置 agent 的笛卡尔判定,与 Agents 卡「该
                              agent 不可服务」同口径的 agent 无关投影。 */}
                          <span
                            className="agent-catalog-agents"
                            data-testid={`settings-gateway-catalog-agents-${row.key}`}
                          >
                            {servableAgentIds(row).map((id) => (
                              <span key={id} className="agent-chip">
                                {id}
                              </span>
                            ))}
                          </span>
                          {reason !== null && (
                            <span className="hint">
                              ({t(`agents.gateway.catalog.reason.${reason}`)})
                            </span>
                          )}
                          {row.foreign && (
                            <span className="hint">
                              {t("agents.gateway.catalog.foreign")}
                            </span>
                          )}
                        </li>
                      );
                    })}
                  </ul>
                </li>
              ))}
            </ul>
          ))}
      </div>


    </div>
  );
}
