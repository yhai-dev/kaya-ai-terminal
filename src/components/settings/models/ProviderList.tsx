// 供应商分层 Task 12(2026-10-16)—— 设置页「模型」tab 的左栏供应商列表。
// 2026-10-19 行重构(C 变体):行 1 = 状态点 + 名称(ellipsis);行 2 = 模型数
// + 能力标记(--text-dim 纯文本,常态);行 3 = 绑定 agent / 用量(按需)。
// 状态点 / 绑定标签 / 用量行的数据源与判定沿用 Task 5/8 的 modelStatus /
// modelUsage 管线,口径不变;顶部「+ 添加供应商」打开目录选择器(PresetPicker)。
// 纯展示组件:选择 / 添加的动作回调由壳(SettingsModels)编排。

import { useTranslation } from "react-i18next";
import {
  endpointEnabled,
  profileProviderId,
  type ModelLibraryOverview,
  type ModelProvider,
} from "../../../lib/modelLibrary";
import {
  boundAgentIds,
  builtinAvailability,
  providerAvailability,
} from "../../../lib/modelStatus";
import { useOAuthStates } from "../../../lib/oauthStates";
import {
  formatAmount,
  relativeTime,
  useModelUsage,
  type UsageState,
} from "../../../lib/modelUsage";
import type { AgentInfo } from "../../../lib/agents";
import { SettingsItemRow } from "../../SettingsItemRow";

export function ProviderList({
  providers,
  overview,
  agents,
  usages,
  activeModelId,
  selectedId,
  isLoggedIn,
  paidAccess,
  onSelect,
  onAdd,
}: {
  providers: ModelProvider[];
  overview: ModelLibraryOverview | null;
  agents: AgentInfo[] | null;
  usages: Record<string, UsageState>;
  activeModelId: string;
  /** 当前详情页编辑目标(高亮选中行);"builtin" = 内置条目。 */
  selectedId: string | null;
  isLoggedIn: boolean;
  paidAccess: boolean;
  onSelect: (id: string) => void;
  onAdd: () => void;
}) {
  const { t, i18n } = useTranslation(["settings", "errors"]);
  const builtinAvail = builtinAvailability(isLoggedIn, paidAccess);
  // OAuth 条目的状态点数据源(Phase 3 Task 4 裁决 7):易失缓存 —— 壳
  // (SettingsModels)在 providers 变化时对 auth_kind === "oauth" 的条目
  // 各刷一次,这里只读。
  const oauthStates = useOAuthStates();

  return (
    <div className="settings-models-list-col">
      <button
        className="ghost-btn"
        data-testid="settings-profile-add"
        onClick={onAdd}
      >
        {t("llm.addProvider")}
      </button>
      <div className="settings-item-list" data-testid="settings-profile-list">
        <SettingsItemRow
          statusTone={builtinAvail.tone}
          statusTitle={t(`models.status.${builtinAvail.reasonKey}`)}
          statusTestId="settings-entry-status-builtin"
          title={t("llm.editingBuiltin")}
          trailing={
            activeModelId === "builtin" ? (
              <span className="model-profile-item-badge">{t("llm.activeBadge")}</span>
            ) : undefined
          }
          onClick={() => onSelect("builtin")}
          testId="settings-profile-item-builtin"
          selected={selectedId === "builtin"}
        />
        {providers.map((p) => {
          // 状态点(keychain key 存在性 + 端点启用 / OAuth 状态)+ 绑定标签
          // + 用量副行:与 Task 5/8 同口径;warn 覆盖只对「条目本身可用
          // (绿)」生效。auth_kind === "oauth" 的条目走 OAuth 三态判定。
          const availability = providerAvailability(
            p,
            overview?.key_present[p.id] ?? null,
            oauthStates[p.id] ?? null,
          );
          const boundIds = overview ? boundAgentIds(p.id, overview.bindings) : [];
          const usage = usages[p.id];
          const usageAuthFailed =
            availability.tone === "ok" &&
            usage?.status === "error" &&
            usage.data?.error_kind === "auth";
          const dotTone = usageAuthFailed ? "warn" : availability.tone;
          const statusTitle = usageAuthFailed
            ? t("models.usage.error.auth")
            : t(`models.status.${availability.reasonKey}`);
          const name = p.name || p.models[0]?.id || p.id;
          // 能力标记(2026-10-19 行重构):按实际存在且启用的切片逐个显示,
          // 从描边胶囊降级为 --text-dim 纯文本(对比度 6.9:1,AA 达标;
          // --text-faint 3.8:1 不达标,不可用)。
          const caps: { key: string; label: string }[] = [];
          if (endpointEnabled(p.chat)) caps.push({ key: "chat", label: t("llm.capability.chat") });
          if (endpointEnabled(p.anthropic))
            caps.push({ key: "anthropic", label: t("llm.capability.anthropic") });
          if (endpointEnabled(p.openai)) caps.push({ key: "openai", label: t("llm.capability.openai") });
          // 第三行(按需):绑定 agent / 余额 / 不支持 / 错误+重试,皆无则不占位。
          const bindingsText = boundIds
            .map((id) => agents?.find((a) => a.id === id)?.display_name ?? id)
            .join(" · ");
          const usageLine =
            usage?.status === "ok" && usage.data?.balance != null ? (
              <span className="model-usage-line" data-testid={`settings-entry-usage-${p.id}`}>
                {t("models.usage.balance", {
                  amount: formatAmount(usage.data.balance, usage.data.currency, i18n.language),
                  time: relativeTime(usage.probedAt, t),
                })}
              </span>
            ) : usage?.status === "unsupported" ? (
              <span data-testid={`settings-entry-usage-${p.id}`}>{t("models.usage.unsupported")}</span>
            ) : usage?.status === "error" ? (
              <span data-testid={`settings-entry-usage-${p.id}`}>
                {t(`models.usage.error.${usage.data?.error_kind ?? "network"}`)}
                <button
                  className="ghost-btn"
                  data-testid={`settings-entry-usage-retry-${p.id}`}
                  onClick={(ev) => {
                    ev.stopPropagation();
                    void useModelUsage.getState().refreshOne(p.id);
                  }}
                >
                  {t("models.usage.retry")}
                </button>
              </span>
            ) : null;
          return (
            <SettingsItemRow
              key={p.id}
              title={
                /* 行 1:状态点 + 名称(ellipsis + title 悬停全文)。
                   状态点移入 title 行内 —— 行重构后卡片多行,行级 statusTone
                   会把点顶到卡片垂直中点而非名称行。 */
                <span className="provider-row-title">
                  <span
                    className={`status-dot status-dot--${dotTone}`}
                    data-testid={`settings-entry-status-${p.id}`}
                    title={statusTitle}
                  />
                  <span className="provider-row-name" title={name}>
                    {name}
                  </span>
                </span>
              }
              subtitle={
                <>
                  {/* 行 2(常态):模型数 + 能力标记,一行分隔点连接,溢出省略 */}
                  <span className="provider-row-caps">
                    <span data-testid={`settings-entry-models-${p.id}`}>
                      {t("llm.modelCount", { count: p.models.length })}
                    </span>
                    {caps.map((c) => (
                      <span key={c.key}>
                        <span className="provider-row-sep"> · </span>
                        <span data-testid={`settings-entry-cap-${p.id}-${c.key}`}>{c.label}</span>
                      </span>
                    ))}
                  </span>
                  {/* 行 3(按需):绑定 agent · 用量,无内容不渲染 */}
                  {(boundIds.length > 0 || usageLine) && (
                    <span className="provider-row-meta">
                      {boundIds.length > 0 && (
                        <span data-testid={`settings-entry-bindings-${p.id}`}>{bindingsText}</span>
                      )}
                      {boundIds.length > 0 && usageLine && (
                        <span className="provider-row-sep"> · </span>
                      )}
                      {usageLine}
                    </span>
                  )}
                </>
              }
              trailing={
                /* activeModelId 是 compound `<p_id>:<model_id>`,行级徽标
                   按 provider 段判定 */
                profileProviderId(activeModelId) === p.id ? (
                  <span className="model-profile-item-badge">{t("llm.activeBadge")}</span>
                ) : undefined
              }
              onClick={() => onSelect(p.id)}
              testId={`settings-profile-item-${p.id}`}
              selected={selectedId === p.id}
            />
          );
        })}
      </div>
    </div>
  );
}
