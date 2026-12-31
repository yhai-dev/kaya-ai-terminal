// 供应商详情「接入状态」区(2026-10-20 批次一 Task 5,spec §5.2):
// 按 providerId 过滤四个 agent 的投影诊断,逐 agent 列「已接入 / 未接入
// + 原因」。OAuth 未登录 / 过期时联动提示(读 oauthStates 缓存,与
// ProviderDetail OAuth 卡同数据源 —— ProviderDetail 在 mount 时跑
// refreshOAuthStatus 填缓存,本组件 useOAuthStates 直接订阅)。best-effort:
// 读不到 gateway status → 诊断段不渲染(与「未启用网关」同语义:网关未跑时
// sync 不算投影)。
//
// 投影数据来自 gateway_get_status.projection_diag(每次进入详情页时拉一
// 次,并在供应商落库配置或 OAuth 状态变化后刷新,无轮询)。
//
// 2026-10-21 review Minor #3:本组件是「接入状态」**卡**(标题 + 诊断明细 +
// 卡内附加内容)。卡不再整体自隐 —— 「测试连接」入口(2026-10-20 批次一
// Task 7)与本卡同卡(spec §9「与 §5 的『接入状态』区同卡」),若卡在
// 「全部已接入」时整体消失,按钮会变成没有标题的孤儿行。诊断**明细**仍在
// 无信息量时隐藏(只隐藏明细,标题与卡内附加内容恒在)。
//
// 2026-10-21 review Important I1 / I2:三态渲染 ——
//   1. **已评估且权威** → 「已接入」/「未接入 + 原因」(真相);
//   2. **已评估但凭据状态未知**(网关未运行 / 快照不可用,wire 上
//      `authoritative === false`)→ 中性态「接入状态未知」—— 此刻凭据
//      **从未被检查**,说「凭据未就绪」是事实性错误;
//   3. **从未评估**(该 agent 无绑定 → sync 跳过,projection_diag 里没有
//      该 agent 的条目)→ **整行省略** —— 既不是「已接入」也不是「未接入」
//      (review I2 给的两个选项里选噪声小的那个;「未评估」对用户没有
//      可行动含义)。
// 另:2026-10-21 review I2 —— 「无条目」与「0 条排除」必须分开判:后者
// 是「评估过、全部接入」,前者是「没评估过」;且「0 条排除」还要再看
// `included_by_provider[providerId] > 0`(`hasInclusion`)—— 该 agent 下没有任何候选时(该 provider
// 没有模型)说「已接入」同样是假的。

import { useEffect, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { gatewayGetStatus, type AgentProjectionDiag, type ProjectionExclusion } from "../../../lib/gateway";
import { useStore } from "../../../lib/store";
import { useOAuthStates } from "../../../lib/oauthStates";

const SUPPORTED_AGENTS = ["claude-code", "kimi-code", "opencode", "codex"] as const;
type SupportedAgent = (typeof SUPPORTED_AGENTS)[number];

const SUPPORTED_AGENT_LABELS: Record<SupportedAgent, string> = {
  "claude-code": "Claude Code",
  "kimi-code": "Kimi Code",
  opencode: "OpenCode",
  codex: "Codex",
};

interface ProviderAgentStatus {
  agentId: SupportedAgent;
  /** 该 agent 是否**被评估过**(projection_diag 里有它的条目)。false =
   *  从未评估(无绑定 → sync 跳过)—— 不得渲染成「已接入」。 */
  evaluated: boolean;
  /** 该 provider 在该 agent 下被排除的诊断(0 条 = 未被排除)。 */
  excluded: ProjectionExclusion[];
  /** 该 agent 投影下 included_by_provider[providerId] > 0(有该供应商的候选模型)。2026-10-21 review I2:
   *  「0 条排除」**不等于**「已接入」—— included 为 0 时该 agent 下根本
   *  没有候选(该 provider 没有模型),此时不能说「已接入」。 */
  hasInclusion: boolean;
  /** 本次诊断的凭据判定是否权威(false = 凭据状态未知,不得断言)。 */
  authoritative: boolean;
}

export function ProviderGatewayStatus({
  providerId,
  existsInLibrary,
  children,
}: {
  providerId: string;
  /** 条目已落库:只有已落库的 provider 在投影诊断里查得到 —— 未落库条目
   *  查不到会被算成「四个 agent 全部已接入」(假象),故诊断明细只在已落库
   *  时渲染。 */
  existsInLibrary: boolean;
  /** 卡内附加内容(2026-10-20 批次一 Task 7 的「测试连接」入口):与本卡
   *  同卡渲染(spec §9),状态由 ProviderDetail 持有。 */
  children?: ReactNode;
}) {
  const { t } = useTranslation(["settings", "errors"]);
  const [status, setStatus] = useState<{ providerId: string; diag: AgentProjectionDiag[] } | null>(null);
  const oauthStates = useOAuthStates();
  const oauthState = oauthStates[providerId] ?? null;

  const provider = useStore((s) => s.modelLibraryProviders.find((p) => p.id === providerId));

  useEffect(() => {
    let live = true;
    void gatewayGetStatus()
      .then((g) => {
        if (live) setStatus({ providerId, diag: g.projection_diag });
      })
      .catch(() => {
        if (live) setStatus(null); // best-effort:读不到时隐藏诊断明细
      });
    return () => {
      live = false;
    };
  }, [providerId, existsInLibrary, provider, oauthState?.state]);

  // 同一供应商刷新时保留明细,切换供应商则不展示上一家的状态。
  const perAgent = computePerAgent(status?.providerId === providerId ? status.diag : null, providerId);

  // 「未接入」的判定只在**评估过且权威**时成立(2026-10-21 review I1):
  // 权威判定下的排除是真的;凭据状态未知 / 从未评估都不构成「未接入」。
  const decided = perAgent.filter((s) => s.evaluated && s.authoritative);
  const anyExcluded = decided.some((s) => s.excluded.length > 0);
  // 评估过、权威、但该 agent 下没有任何候选(该 provider 没有模型)——
  // 也要有话说,否则卡片空着(2026-10-21 review I2)。
  const anyNoModels = decided.some((s) => s.excluded.length === 0 && !s.hasInclusion);
  // 全部评估过的 agent 都**不权威**(网关未运行)→ 单一中性提示即可,
  // 不重复渲染四行同样的「未知」。
  const evaluated = perAgent.filter((s) => s.evaluated);
  const allUnknown = evaluated.length > 0 && decided.length === 0;
  // 全部「已接入」+ 无 OAuth 告警 → 诊断明细无信息量(隐藏明细,避免噪声);
  // 卡本身(标题 + 卡内附加内容)恒在 —— 否则「测试连接」会变成无标题孤儿行
  // (2026-10-21 review Minor #3)。
  const oauthHint = oauthState?.state === "idle"
    ? t("llm.oauthLogin")
    : oauthState?.state === "pending"
      ? t("llm.oauthPendingHint")
      : oauthState?.state === "expired"
        ? t("llm.oauthExpired")
        : oauthState?.state === "denied"
          ? t("llm.oauthDenied")
          : null;
  const showDetail =
    existsInLibrary &&
    (anyExcluded || anyNoModels || allUnknown || !!oauthHint);

  return (
    <div data-testid="settings-provider-gateway-status">
      <h4 className="settings-models-section-title">
        {t("llm.gatewayStatusSection")}
      </h4>
      {showDetail && oauthHint && (
        <div className="hint hint--sub" data-testid="settings-provider-gateway-status-oauth">
          {oauthHint}
        </div>
      )}
      {showDetail && allUnknown && (
        <div
          className="hint hint--sub"
          data-testid="settings-provider-gateway-status-unknown"
        >
          {t("llm.gatewayStatusUnknown")}
        </div>
      )}
      {showDetail && !allUnknown && (
        <ul className="settings-provider-gateway-status-list">
          {/* 只列**评估过**的 agent(2026-10-21 review I2):从未评估的
              agent(无绑定 → sync 跳过)既不是「已接入」也不是「未接入」,
              整行省略,避免把「没查过」渲染成结论。 */}
          {evaluated.map((s) => (
            <li
              key={s.agentId}
              data-testid={`settings-provider-gateway-status-${s.agentId}`}
            >
              <span className="settings-provider-gateway-status-agent">
                {SUPPORTED_AGENT_LABELS[s.agentId]}
              </span>
              {!s.authoritative ? (
                // 凭据状态未知:中性态 —— 此刻说「凭据未就绪」是事实性错误。
                <span className="settings-provider-gateway-status-unknown">
                  {t("llm.gatewayStatusAgentUnknown")}
                </span>
              ) : s.excluded.length > 0 ? (
                <span className="settings-provider-gateway-status-off">
                  {t("llm.gatewayStatusAgentExcluded")}
                  {summarizeReasons(s.excluded, t)}
                </span>
              ) : s.hasInclusion ? (
                <span className="settings-provider-gateway-status-ok">
                  {t("llm.gatewayStatusAgentOk")}
                </span>
              ) : (
                // 评估过、没被排除、但该 agent 下**没有任何候选**(该 provider
                // 没有模型)—— 说「已接入」是假的(2026-10-21 review I2)。
                <span className="settings-provider-gateway-status-unknown">
                  {t("llm.gatewayStatusAgentNoModels")}
                </span>
              )}
            </li>
          ))}
        </ul>
      )}
      {children}
    </div>
  );
}

/// 按 providerId 过滤四个 agent 的诊断;每个 agent 给一组 (agentId,
/// 该 provider 的 excluded) + 是否**评估过** + 本次诊断是否权威。
/// 没读到的 status → 返回空数组(等价于全部「未启用网关」,由调用方渲染
/// 「best-effort 不展示」分支)。
function computePerAgent(
  status: AgentProjectionDiag[] | null,
  providerId: string,
): ProviderAgentStatus[] {
  if (!status) return [];
  return SUPPORTED_AGENTS.map((agentId) => {
    const diag = status.find((d) => d.agent_id === agentId);
    if (!diag) {
      // 无条目 = 从未评估(不是「评估过且 0 排除」—— 2026-10-21 review I2)。
      return {
        agentId,
        evaluated: false,
        excluded: [],
        hasInclusion: false,
        authoritative: false,
      };
    }
    const excluded = diag.excluded.filter((e) => e.provider_id === providerId);
    return {
      agentId,
      evaluated: true,
      excluded,
      hasInclusion: (diag.included_by_provider?.[providerId] ?? 0) > 0,
      authoritative: diag.authoritative !== false && (diag.included_by_provider !== undefined || excluded.length > 0),
    };
  });
}

/// 把一组 excluded reason 折叠成「名(reason) + ...」的短串,前 3 条
/// 截断防溢。供「未接入」行末展示。reason 是 snake_case wire 串,直
/// 达 i18n key 末段(2026-10-20 批次一 Task 5 review #1 / fix round
/// 2:snake_case 直达 JSON tails;`useTranslation(["settings","errors"])`
/// 默认 ns=settings,不要再叠 `settings.` 前缀 —— 那会让 react-i18next
/// 把 key 整串回退成字符串,UI 上看到 raw key)。
///
/// 括号与分隔符走 i18n 模板(2026-10-21 review:硬编码全角括号 / 「、」
/// 在 en locale 下串味)。`t` 用 i18next 的 `TFunction`(与 ProviderDetail
/// 同口径,不再手搓函数类型)。
function summarizeReasons(
  excluded: ProjectionExclusion[],
  t: TFunction,
): string {
  if (excluded.length === 0) return "";
  const reasons = Array.from(new Set(excluded.map((e) => e.reason))).slice(0, 3);
  const labels = reasons.map(
    (r) => t(`agents.gateway.projectionReason.${r}`),
  );
  return t("agents.gateway.projectionReasonWrap", {
    reasons: labels.join(t("agents.gateway.projectionListSeparator")),
  });
}
