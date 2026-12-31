// src/components/ConfigOptimizePanel.tsx
//
// 设置页「配置优化」统一清单(2026-10-22;2026-10-22 复审从
// ConfigOptimizeCard.tsx 拆出 —— 一文件两责的命名与内容不符,改一侧易
// 误伤另一侧)。
//
// 背景:配置优化卡里曾经有两套入口 —— 「分析配置」(AI 建议)与
// 「推荐配置」子块(tune 内置推荐,独立「应用推荐配置 / 还原」按钮)。
// 对用户这是一件事,合并成一张清单:
//   - 「内置推荐」组:tune 条目(状态栏 / 自动压缩等),逐行显示状态;
//     有待配置项时给一个组级勾选(默认勾上)。tune 的 apply 是**整体**
//     应用缺失项(Rust agents::tune 无逐条接口),所以组级而非逐条勾选;
//     已配置项显示 ✓ 置灰,组头的「还原」保留 unapply 出口。
//   - 「AI 建议」组:分析回合产出的提案条目,逐条勾选(与聊天里的
//     ConfigOptimizeCard 同一套 markup;data-testid 带设置页前缀,
//     见 review F7 —— 两处不能共用同一组 testid)。
//   - 底部**一个**「应用所选(N)」:先应用内置推荐,再走 AI 一次性授权 + 写入 +
//     读回校验(先内置推荐、后 AI,保留 AI 撤销备份);两路各自 try/catch ——
//     失败的一路各自 toast + 卡上留痕,互不吞错 / 互不中断(AI 路失败
//     也不影响已经完成的内置路)。
// AI 提案进入终态(applied / expired / …)后,AI 区改渲染
// ConfigOptimizeCard 的报告卡(撤销按钮在那上面),内置组保持可操作。
//
// 安全边界不变:AI 项的写入仍以用户勾选 + 一次性授权为信任根;
// 内置推荐只补状态行或已有的自动压缩开关，不补写触发阈值。

import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import type { Message } from "../lib/store";
import type { TuneStatus } from "../lib/agents";
import {
  applyConfigOptimize,
  dismissConfigOptimize,
} from "../lib/configOptimize";
import { tuneRevertableItems } from "../lib/tuneRevert";
import { toast } from "../lib/toast";
import {
  ConfigOptimizeCard,
  renderValue,
} from "./ConfigOptimizeCard";
import { localizeConfigOptimizeError, localizeAgentError, isAgentDriftConflict } from "../lib/agentErrors";

/** tune overall 徽标的 chip class(从 SettingsAgents 移入,2026-10-22)。 */
function tuneOverallChipClass(overall: string): string {
  switch (overall) {
    case "partial":
      return "agent-chip--warn";
    case "conflict":
      return "agent-chip--conflict";
    case "none":
      return "agent-chip--muted";
    default:
      return "";
  }
}

/** tune 条目状态图标:✓ applied / ○ missing / ⚠ conflict / — unsupported。 */
function tuneStatusIcon(status: string): string {
  switch (status) {
    case "applied":
      return "✓";
    case "conflict":
      return "⚠";
    case "unsupported":
      return "—";
    default:
      return "○";
  }
}

export function ConfigOptimizePanel({
  agentId,
  proposalMsg,
  tune,
  tuneBusy,
  onApplyTune,
  onSyncModels,
  onRevertTune,
}: {
  agentId: string;
  /** origin="settings" 的最新提案消息(无 = 尚未分析 / 无建议)。 */
  proposalMsg: Message | null;
  /** 内置推荐(tune)现状;null = 不支持或读取失败(静默降级)。 */
  tune: TuneStatus | null;
  tuneBusy: "apply" | "revert" | null;
  /** 内置推荐整体应用;返回 false = 失败(壳层已 toast,面板据此留痕)。 */
  onApplyTune: () => Promise<boolean>;
  /** 经模型库唯一同步入口刷新 Agent 配置投影。 */
  onSyncModels: () => Promise<unknown>;
  onRevertTune: () => Promise<void>;
}) {
  const { t } = useTranslation(["chat", "settings"]);
  const settingsT = useTranslation("settings").t;
  const p = proposalMsg?.configOptimizeProposal ?? null;
  const pending = p?.status === "pending";
  const actionable = pending && p ? p.items.filter((it) => it.group === "actionable") : [];
  const manual = pending && p ? p.items.filter((it) => it.group === "manual") : [];
  const rejected = pending && p ? p.items.filter((it) => it.group === "rejected") : [];
  // 默认**不勾选**(与聊天卡同口径:逐条勾选是显式决策);内置推荐默认
  // 勾上 —— 它是 kaya 托管的确定性条目,性质更接近「修复缺失」。
  const [selected, setSelected] = useState<string[]>([]);
  const [builtinChecked, setBuiltinChecked] = useState(true);
  const [busy, setBusy] = useState(false);
  const [showRejected, setShowRejected] = useState(false);
  // 两路各自的失败留痕(2026-10-22 review F1):失败的一路不能只靠一次
  // toast —— toast 会消失,卡上要留下「这一路没应用上」的痕迹,否则用
  // 户以为按钮上的计数(N 项)全都处理了。
  const [aiApplyFailed, setAiApplyFailed] = useState(false);
  const [builtinApplyFailed, setBuiltinApplyFailed] = useState(false);
  const [modelSyncFailed, setModelSyncFailed] = useState(false);
  const [modelSyncConflict, setModelSyncConflict] = useState(false);
  // 换一批提案时清空勾选(旧勾选子集对新提案哈希无意义)。
  //
  // 2026-10-22 review F4-1:切 agent 时**除展示开关 `showRejected` 外**的
  // 组件态必须复位 —— 本面板的宿主(AgentDetail)是「同实例换 prop」渲染
  // (无 key),面板实例跨 agent 复用。`showRejected` 只是「被拦下项是否
  // 展开」的纯展示开关,换提案时保留无副作用。宿主侧同时给面板加了
  // `key={agent.id}`(换 agent 整棵重挂),这里是第二道闸。
  //
  // 2026-10-24 review:**换提案不解除 busy**。旧 apply 仍在写盘时,新提案
  // 的按钮必须继续禁用;操作 id 同时把旧操作的成败回写挡在新卡片外。
  // 切 agent 才允许新面板独立操作(旧操作卸载后自行结束)。
  const proposalId = p?.proposalId;
  const previousAgentRef = useRef(agentId);
  const mountedRef = useRef(true);
  const viewRef = useRef({ agentId, proposalId });
  const inFlightRef = useRef<number | null>(null);
  const nextOperationRef = useRef(0);
  viewRef.current = { agentId, proposalId };
  useEffect(() => () => {
    mountedRef.current = false;
  }, []);
  useEffect(() => {
    if (previousAgentRef.current !== agentId) {
      previousAgentRef.current = agentId;
      inFlightRef.current = null;
      setBusy(false);
    }
    setSelected([]);
    setAiApplyFailed(false);
    setBuiltinChecked(true);
    setBuiltinApplyFailed(false);
    setModelSyncFailed(false); setModelSyncConflict(false);
  }, [proposalId, agentId]);

  // 设置页侧的 data-testid 与 Chat 侧分开(2026-10-22 review F7):
  // Settings 是叠加在 App 上的弹窗,Chat 面板仍在 DOM 里 —— 两处共用
  // 同一组 testid 时 Playwright 严格模式会命中多元素。
  //
  // 形状统一为 `config-optimize-panel-<what>-<agentId>`(AGENTS.md 约定):
  // agentId 段恒在末尾,`<what>` 段承载用途 —— 勾选框的 what 是
  // `check-<keyPath>`(逐条勾选要按 keyPath 定位)。
  const tid = (what: string) =>
    what.startsWith("check-")
      ? `config-optimize-panel-check-${what.slice("check-".length)}-${agentId}`
      : `config-optimize-panel-${what}-${agentId}`;

  const missing = tune?.items.filter((it) => it.status === "missing") ?? [];
  // 「还原」出口:**常显**。可见性不挂在「有没有 Applied 项」上 ——
  // unapply 的语义覆盖 Conflict / 部分应用等状态(见 tuneRevertableItems),
  // 挂在 Applied 上会把「只摘了一半」的用户挡在出口外:用户手里还留着
  // kaya 的 hook 脚本,却没有任何 UI 能清掉。不可撤时置灰 + 说明原因。
  const canRevert = tuneRevertableItems(tune).length > 0;
  const tuneActionable = missing.length > 0;
  // 计数只算**仍处于 pending 的 AI 勾选**(2026-10-22 review S2-3):
  // AI 提案进终态(status → applied)后 AI 勾选框不再渲染,旧 keyPath
  // 若仍计入,按钮上的 N 会虚高 —— 再点一次实际只跑内置路。
  const applyCount =
    (pending ? selected.length : 0) +
    (tuneActionable && builtinChecked ? missing.length : 0);
  const retrySyncOnly =
    modelSyncFailed &&
    (!pending || selected.length === 0) &&
    (!tuneActionable || !builtinChecked);

  const toggle = (keyPath: string) => {
    setSelected((prev) =>
      prev.includes(keyPath)
        ? prev.filter((k) => k !== keyPath)
        : [...prev, keyPath],
    );
  };

  const applyAll = async () => {
    if (inFlightRef.current !== null) return;
    const operationId = ++nextOperationRef.current;
    inFlightRef.current = operationId;
    const operationView = { agentId, proposalId };
    const selectedKeys = [...selected];
    const messageId = proposalMsg?.id;
    const applyBuiltin = tuneActionable && builtinChecked;
    const applyAi = pending && !!messageId && selectedKeys.length > 0;
    const isCurrentView = () =>
      mountedRef.current &&
      viewRef.current.agentId === operationView.agentId &&
      viewRef.current.proposalId === operationView.proposalId;
    setBusy(true);
    try {
      // 先应用内置推荐,再为 AI 建议创建备份并读回校验;否则 tune 会
      // 覆盖 AI 撤销依赖的 .bak 与当前文件哈希。两路独立反馈失败。
      if (applyBuiltin) {
        try {
          const ok = await onApplyTune();
          if (isCurrentView()) setBuiltinApplyFailed(!ok);
        } catch (e) {
          if (isCurrentView()) setBuiltinApplyFailed(true);
          // toast 不受视图闸约束(2026-10-24 review R3):内置路只有
          // toast 这一个出口,被视图闸挡掉 = 内置推荐的失败彻底静默。
          toast.error(`${t("settings:agents.tune.applyFailed")}: ${localizeAgentError(String(e), settingsT)}`);
        }
      }
      let modelsSynced = true;
      if (applyBuiltin || applyAi || modelSyncFailed) {
        try {
          await onSyncModels();
          if (isCurrentView()) { setModelSyncFailed(false); setModelSyncConflict(false); }
        } catch (e) {
          modelsSynced = false;
          if (isCurrentView()) { setModelSyncFailed(true); setModelSyncConflict(isAgentDriftConflict(String(e))); }
          toast.error(`${t("chat:configOptimize.syncApplyFailed")}: ${localizeAgentError(String(e), settingsT)}`);
        }
      }
      // Rust 会基于内置推荐写入后的文件重新校验 AI 提案。
      if (applyAi && messageId && modelsSynced) {
        try {
          await applyConfigOptimize(messageId, selectedKeys);
          if (isCurrentView()) setAiApplyFailed(false);
        } catch (e) {
          // 2026-10-24 review R3:失败**不能**只留在面板局部状态里 ——
          // 视图已经换到别的提案 / 别的 agent 时,面板状态与 toast 都被
          // 视图闸挡掉,「应用失败」在 UI 上彻底消失。applyConfigOptimize
          // 已把失败状态写回**那条提案消息**(旧提案也看得见);这里再补
          // 一条 toast,并带上配置路径指明是哪一份提案。
          if (isCurrentView()) setAiApplyFailed(true);
          toast.error(
            `${t("chat:configOptimize.applyFailed")} (${t("chat:configOptimize.path", {
              path: p?.path ?? "",
            })}): ${localizeConfigOptimizeError(String(e), t)}`,
          );
        }
      }
    } finally {
      if (inFlightRef.current === operationId) {
        inFlightRef.current = null;
        if (mountedRef.current) setBusy(false);
      }
    }
  };

  return (
    <div
      className="grant-card config-optimize-panel"
      data-testid={`config-optimize-panel-${agentId}`}
    >
      {tune && tune.items.length > 0 && (
        <div className="config-optimize-builtin" data-testid={`agent-tune-${agentId}`}>
          <div className="config-optimize-group-head">
            <strong>{t("settings:agents.configOptimize.builtinGroup")}</strong>
            <span
              className={`agent-chip ${tuneOverallChipClass(tune.overall)}`}
              data-testid={`agent-tune-overall-${agentId}`}
            >
              {t(`settings:agents.tune.overall.${tune.overall}`, {
                defaultValue: tune.overall,
              })}
            </span>
            {/* 「还原」常显(2026-10-22 review S2-2):不可撤时置灰并
                说明原因,不再整条消失 —— 出口是用户清理 kaya 残留的
                唯一入口,藏起来等于没有。 */}
            <button
              className="ghost-btn"
              disabled={tuneBusy !== null || busy || !canRevert}
              title={
                canRevert
                  ? undefined
                  : t("settings:agents.tune.revertUnavailable")
              }
              onClick={() => void onRevertTune()}
              data-testid={`agent-tune-revert-${agentId}`}
            >
              {tuneBusy === "revert"
                ? t("settings:agents.tune.reverting")
                : t("settings:agents.tune.revert")}
            </button>
          </div>
          {!canRevert && (
            <div
              className="hint"
              data-testid={`agent-tune-revert-unavailable-${agentId}`}
            >
              {t("settings:agents.tune.revertUnavailable")}
            </div>
          )}
          <span className="hint">{t("settings:agents.tune.sectionDesc")}</span>
          {tuneActionable && (
            <label className="config-optimize-check config-optimize-builtin-check">
              <input
                type="checkbox"
                checked={builtinChecked}
                onChange={() => setBuiltinChecked((v) => !v)}
                data-testid={`agent-tune-builtin-check-${agentId}`}
              />
              <span>
                {t("settings:agents.configOptimize.builtinApply", {
                  count: missing.length,
                })}
              </span>
            </label>
          )}
          <ul className="agent-tune-items">
            {tune.items.map((it) => (
              <li
                key={it.key}
                className="agent-tune-item"
                data-testid={`agent-tune-item-${agentId}-${it.key}`}
              >
                <span className={`agent-tune-item-icon agent-tune-icon--${it.status}`}>
                  {tuneStatusIcon(it.status)}
                </span>
                <span>
                  {t(`settings:agents.tune.item.${it.key}`, { defaultValue: it.key })}
                </span>
                {it.detail !== null && (
                  <span className="agent-tune-item-detail">
                    {t(`settings:agents.tune.detail.${it.detail}`, {
                      defaultValue: it.detail,
                    })}
                  </span>
                )}
              </li>
            ))}
          </ul>
          {builtinApplyFailed && (
            <div
              className="hint agent-config-optimize-apply-failed"
              data-testid={tid("builtin-failed")}
            >
              {t("chat:configOptimize.builtinApplyFailed")}
            </div>
          )}
        </div>
      )}

      <p className="hint">
        {t("settings:agents.observation.separateTune")}
        <button type="button" className="ghost-btn" onClick={() => {
          document.getElementById(`agent-observation-${agentId}`)?.scrollIntoView?.({ block: "center" });
        }}>{t("settings:agents.observation.title")}</button>
      </p>

      {modelSyncFailed && (
        <div
          className="hint agent-config-optimize-apply-failed"
          data-testid={tid("sync-failed")}
        >
          {t("chat:configOptimize.syncApplyFailed")}
          {modelSyncConflict && <button type="button" className="ghost-btn"
            data-testid={`config-optimize-go-gateway-${agentId}`}
            onClick={() => {
              const target = document.querySelector<HTMLElement>(`[data-testid="agent-gateway-reattach-${agentId}"]`)
                ?? document.querySelector<HTMLElement>(`[data-testid="agent-gateway-card-${agentId}"]`);
              target?.scrollIntoView?.({ block: "center" }); target?.focus();
            }}>
            {t("settings:agents.configOptimize.goGateway")}
          </button>}
        </div>
      )}

      {pending && p && (
        <div className="config-optimize-ai" data-testid={tid("card")}>
          <div className="config-optimize-group-head">
            <strong>{t("settings:agents.configOptimize.aiGroup")}</strong>
          </div>
          <div className="hint">{t("chat:configOptimize.path", { path: p.path })}</div>
          <div className="hint">
            {t("chat:configOptimize.count", { count: actionable.length })}
          </div>
          {actionable.length > 0 && (
            <ul className="config-optimize-items" data-testid={tid("actionable")}>
              {actionable.map((it) => (
                <li key={it.keyPath} className="config-optimize-item">
                  <label className="config-optimize-check">
                    <input
                      type="checkbox"
                      checked={selected.includes(it.keyPath)}
                      onChange={() => toggle(it.keyPath)}
                      data-testid={tid(`check-${it.keyPath}`)}
                    />
                    <span
                      className={`config-optimize-grade config-optimize-grade--${it.grade}`}
                    >
                      {t(`chat:configOptimize.grade.${it.grade}`)}
                    </span>
                    <code>{it.keyPath}</code>
                  </label>
                  <div className="config-optimize-diff">
                    <span className="config-optimize-current">
                      {renderValue(it.current)}
                    </span>
                    <span className="config-optimize-arrow">→</span>
                    <span className="config-optimize-proposed">
                      {renderValue(it.proposed)}
                    </span>
                  </div>
                  {it.reason && <div className="hint">{it.reason}</div>}
                  <div className="hint">
                    {t("chat:configOptimize.source", { ref: it.sourceRef })}
                  </div>
                </li>
              ))}
            </ul>
          )}
          {manual.length > 0 && (
            <div className="config-optimize-manual" data-testid={tid("manual")}>
              <div className="hint">{t("chat:configOptimize.groupManual")}</div>
              <ul>
                {manual.map((it) => (
                  <li key={it.keyPath}>
                    <code>{it.keyPath}</code> — {t("chat:configOptimize.manualHint")}
                  </li>
                ))}
              </ul>
            </div>
          )}
          {rejected.length > 0 && (
            <div
              className="config-optimize-rejected"
              data-testid={tid("rejected")}
            >
              <button
                className="ghost-btn"
                onClick={() => setShowRejected((v) => !v)}
                data-testid={tid("rejected-toggle")}
              >
                {t("chat:configOptimize.groupRejected", { count: rejected.length })}
              </button>
              {showRejected && (
                <ul>
                  {rejected.map((it) => (
                    <li key={it.keyPath}>
                      <code>{it.keyPath}</code> —{" "}
                      {t(`chat:configOptimize.reject.${it.rejectReason ?? "unknown"}`, {
                        defaultValue: it.rejectReason ?? "unknown",
                      })}
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}
        </div>
      )}

      {/* AI 路失败痕迹(2026-10-24 review R3):**pending 与终态都渲染** ——
          失败状态写在提案消息上(卡片翻终态后 AI 组不再渲染),痕迹若只
          挂在 AI 组里会跟着消失,用户看到的就是「什么都没发生」。 */}
      {aiApplyFailed && (
        <div
          className="hint agent-config-optimize-apply-failed"
          data-testid={tid("ai-failed")}
        >
          {t("chat:configOptimize.aiApplyFailed")}
        </div>
      )}

      {/* 终态提案(已应用 / 已过期 / 已忽略…):AI 区渲染报告卡(撤销在卡上) */}
      {!pending && p && proposalMsg && (
        <ConfigOptimizeCard m={proposalMsg} testId={tid} />
      )}

      {(pending || tuneActionable || modelSyncFailed) && (
        <div className="grant-card-actions">
          <button
            className="primary-btn"
            disabled={busy || tuneBusy !== null || (applyCount === 0 && !modelSyncFailed)}
            onClick={() => void applyAll()}
            data-testid={tid("apply")}
          >
            {busy
              ? t("chat:configOptimize.applying")
              : retrySyncOnly
                ? t("chat:configOptimize.retrySync")
                : t("chat:configOptimize.apply", { count: applyCount })}
          </button>
          {pending && actionable.length > 0 && (
            <button
              className="ghost-btn"
              disabled={busy}
              onClick={() => {
                setSelected(
                  selected.length === actionable.length
                    ? []
                    : actionable.map((i) => i.keyPath),
                );
              }}
              data-testid={tid("select-all")}
            >
              {selected.length === actionable.length
                ? t("chat:configOptimize.clearAll")
                : t("chat:configOptimize.selectAll")}
            </button>
          )}
          {pending && proposalMsg && (
            <button
              className="ghost-btn"
              disabled={busy}
              onClick={() => dismissConfigOptimize(proposalMsg.id)}
              data-testid={tid("dismiss")}
            >
              {t("chat:configOptimize.dismiss")}
            </button>
          )}
        </div>
      )}
    </div>
  );
}
