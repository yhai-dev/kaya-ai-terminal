// src/components/ConfigOptimizeCard.tsx
//
// 通用 Agent 配置优化建议卡(2026-10-21 从 MessageItem 抽出)。
// 两个渲染面:
//   - Chat 消息流(聊天入口,本文件 `ConfigOptimizeCard`);
//   - 设置页「配置优化」清单内的 AI 区与终态报告卡 —— 清单本身在
//     `ConfigOptimizePanel.tsx`(2026-10-22 复审从本文件拆出,一文件两责
//     的命名与内容不符,改一侧易误伤另一侧)。
//
// 信任根 = 用户点卡片。LLM 永远不直接写配置 —— 它只能:
//   1. 调 `agent_config_analyze`(mode="inspect")读现状(只读);
//   2. 调 `agent_config_analyze`(mode="propose")提交提案(Rust 校验器逐条审核)。
// 用户逐条勾选 → 点「应用所选」→ grant(一次性授权,绑定 proposal
// 哈希 + 勾选子集哈希)→ apply(写盘 + 读回校验 + 失败自动回滚)。

import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import type { Message } from "../lib/store";
import {
  applyConfigOptimize,
  dismissConfigOptimize,
  undoConfigOptimize,
} from "../lib/configOptimize";
import { localizeConfigOptimizeError } from "../lib/agentErrors";
import { toast } from "../lib/toast";
import { runMessageDecision } from "../lib/pendingDecisions";

/**
 * 通用 Agent 配置优化建议卡(2026-10-21)—— assistant message 携带
 * `configOptimizeProposal` 时渲染。
 *
 * 与 ConfigEditCard 的结构性差异:ConfigEditCard 是「一次授权一批顶层键」,
 * 本卡是**值级 diff 逐条勾选** —— 用户看到每条建议的现值 → 建议值、
 * 分级徽标(修正 / 官方推荐 / kaya 建议)与出处,然后自己决定哪些要落盘。
 *
 * 三个分组:
 * - 可勾选(actionable)—— 进入一次性 patch 级授权;
 * - 需手动操作(manual)—— 拒写键 / 白名单外,只展示指引,不可勾选;
 * - 被安全闸拦下(rejected)—— 折叠展示,透明不静默。
 *
 * 写完由 Rust 侧读回校验,报告卡在这里翻转(✓ n/m / 已回滚)+ 撤销按钮。
 *
 * `testId`(2026-10-22,review F7):本卡被两处渲染 —— Chat 消息流与设置页
 * 「配置优化」统一清单内。Settings 是叠加在 App 上的弹窗,Chat 面板仍在
 * DOM 里,两处若共用同一组 data-testid,Playwright 严格模式会命中多元素。
 * 设置页侧传入自己的 testId 生成器(`config-optimize-panel-<what>-<agentId>`,
 * 形状见 ConfigOptimizePanel 内 tid),Chat 侧保持原名。
 */
export function ConfigOptimizeCard({
  m,
  testId,
}: {
  m: Message;
  /** data-testid 生成器(按用途片段拼);缺省 = Chat 侧原名。 */
  testId?: (what: string) => string;
}) {
  const { t } = useTranslation("chat");
  const tid = testId ?? defaultTestId;
  const p = m.configOptimizeProposal!;
  const actionable = p.items.filter((it) => it.group === "actionable");
  const manual = p.items.filter((it) => it.group === "manual");
  const rejected = p.items.filter((it) => it.group === "rejected");
  // 默认**不勾选** —— 逐条勾选是用户对值级 diff 的显式决策(信任根 = 用户
  // 点卡片);「全选」只是省一次点击,不改变默认值。
  const [selected, setSelected] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [showRejected, setShowRejected] = useState(false);

  if (
    p.status === "expired" ||
    p.status === "dismissed" ||
    // apply_error(2026-10-24):apply 命令失败(授权失效 / 提案陈旧 / 写盘
    // 报错)—— 终态摘要,明确「配置未被改动」。不渲染可勾选清单(那份
    // 提案的授权是一次性的,重来应重新分析)。
    p.status === "apply_error"
  ) {
    return (
      <div
        className="grant-summary"
        data-testid={tid("summary")}
        data-status={p.status}
      >
        {t(`configOptimize.${p.status}`)}
      </div>
    );
  }

  if (
    p.status === "applied" ||
    p.status === "rolled_back" ||
    p.status === "apply_failed" ||
    p.status === "undone"
  ) {
    return <ConfigOptimizeReportCard m={m} testId={testId} />;
  }

  const toggle = (keyPath: string) => {
    setSelected((prev) =>
      prev.includes(keyPath)
        ? prev.filter((k) => k !== keyPath)
        : [...prev, keyPath],
    );
  };

  const apply = async () => {
    setBusy(true);
    try {
      await runMessageDecision(m, () => applyConfigOptimize(m.id, selected));
    } catch (e) {
      toast.error(
        `${t("configOptimize.applyFailed")}: ${localizeConfigOptimizeError(String(e), t)}`,
      );
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="grant-card" data-testid={tid("card")}>
      <div className="grant-card-text">
        <strong>{t("configOptimize.title", { agent: p.agentId })}</strong>
        <div className="hint">{t("configOptimize.path", { path: p.path })}</div>
        <div className="hint">{t("configOptimize.count", { count: actionable.length })}</div>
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
                <span className={`config-optimize-grade config-optimize-grade--${it.grade}`}>
                  {t(`configOptimize.grade.${it.grade}`)}
                </span>
                <code>{it.keyPath}</code>
              </label>
              <div className="config-optimize-diff">
                <span className="config-optimize-current">{renderValue(it.current)}</span>
                <span className="config-optimize-arrow">→</span>
                <span className="config-optimize-proposed">{renderValue(it.proposed)}</span>
              </div>
              {it.reason && <div className="hint">{it.reason}</div>}
              <div className="hint">
                {t("configOptimize.source", { ref: it.sourceRef })}
              </div>
            </li>
          ))}
        </ul>
      )}

      {manual.length > 0 && (
        <div className="config-optimize-manual" data-testid={tid("manual")}>
          <div className="hint">{t("configOptimize.groupManual")}</div>
          <ul>
            {manual.map((it) => (
              <li key={it.keyPath}>
                <code>{it.keyPath}</code> — {t("configOptimize.manualHint")}
              </li>
            ))}
          </ul>
        </div>
      )}

      {rejected.length > 0 && (
        <div className="config-optimize-rejected" data-testid={tid("rejected")}>
          <button
            className="ghost-btn"
            onClick={() => setShowRejected((v) => !v)}
            data-testid={tid("rejected-toggle")}
          >
            {t("configOptimize.groupRejected", { count: rejected.length })}
          </button>
          {showRejected && (
            <ul>
              {rejected.map((it) => (
                <li key={it.keyPath}>
                  <code>{it.keyPath}</code> — {t(`configOptimize.reject.${it.rejectReason ?? "unknown"}`, {
                    defaultValue: it.rejectReason ?? "unknown",
                  })}
                </li>
              ))}
            </ul>
          )}
        </div>
      )}

      <div className="grant-card-actions">
        <button
          className="primary-btn"
          disabled={busy || selected.length === 0}
          onClick={() => void apply()}
          data-testid={tid("apply")}
        >
          {busy ? t("configOptimize.applying") : t("configOptimize.apply", { count: selected.length })}
        </button>
        <button
          className="ghost-btn"
          disabled={busy}
          onClick={() => {
            setSelected(selected.length === actionable.length ? [] : actionable.map((i) => i.keyPath));
          }}
          data-testid={tid("select-all")}
        >
          {selected.length === actionable.length
            ? t("configOptimize.clearAll")
            : t("configOptimize.selectAll")}
        </button>
        <button
          className="ghost-btn"
          disabled={busy}
          onClick={() => void runMessageDecision(m, () => dismissConfigOptimize(m.id))}
          data-testid={tid("dismiss")}
        >
          {t("configOptimize.dismiss")}
        </button>
      </div>
    </div>
  );
}

/** Chat 侧(默认)testid 生成器。 */
function defaultTestId(what: string): string {
  return `config-optimize-${what}`;
}

/** 验证报告卡:写完读回的结果(✓ n/m、失败明细、撤销按钮)。 */
function ConfigOptimizeReportCard({
  m,
  testId,
}: {
  m: Message;
  testId?: (what: string) => string;
}) {
  const { t } = useTranslation("chat");
  const tid = testId ?? defaultTestId;
  const p = m.configOptimizeProposal!;
  const report = p.report;
  const [busy, setBusy] = useState(false);
  // 「待生效确认」到期要翻「未确认」—— 但报告对象不会因时钟变化,得自己
  // 排一个定时器触发重渲染(否则卡片永远停在「已写入,请重启」)。
  const [, setTick] = useState(0);
  useEffect(() => {
    if (p.confirmDeadline === undefined) return;
    const delay = p.confirmDeadline - Date.now();
    if (delay <= 0) return;
    const timer = setTimeout(() => setTick((n) => n + 1), delay + 50);
    return () => clearTimeout(timer);
  }, [p.confirmDeadline]);
  if (!report) {
    return (
      <div className="grant-summary" data-testid={tid("summary")} data-status={p.status}>
        {t(`configOptimize.${p.status}`)}
      </div>
    );
  }
  const verified = report.outcomes.filter((o) => o.verdict === "verified").length;
  const total = report.outcomes.length;
  const confirmed = p.status === "applied" && p.confirmed === true;
  const pendingConfirm =
    p.status === "applied" &&
    !confirmed &&
    report.awaitingConfirmation.length > 0 &&
    p.confirmDeadline !== undefined &&
    Date.now() < p.confirmDeadline;

  const undo = async () => {
    setBusy(true);
    try {
      await undoConfigOptimize(m.id);
    } catch (e) {
      toast.error(
        `${t("configOptimize.undoFailed")}: ${localizeConfigOptimizeError(String(e), t)}`,
      );
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="grant-card" data-testid={tid("report")} data-status={p.status}>
      <div className="grant-card-text">
        {p.status === "undone"
          ? t("configOptimize.undone")
          : report.verified
            ? t("configOptimize.verified", { verified, total })
            : report.rolledBack
              ? t("configOptimize.rolledBack")
              : // 验证未通过**且**自动回滚也失败 —— 配置此刻留着未经验证
                // 的新值,不能说成「已写入并验证」。
                t("configOptimize.applyFailedUnverified")}
      </div>
      {!report.verified && (
        <ul className="config-optimize-items" data-testid={tid("failures")}>
          {report.outcomes
            .filter((o) => o.verdict !== "verified")
            .map((o) => (
              <li key={o.keyPath} className="config-optimize-item">
                <code>{o.keyPath}</code>{" "}
                {t("configOptimize.mismatchDetail", {
                  expected: renderValue(o.expected),
                  actual: renderValue(o.actual),
                })}
              </li>
            ))}
        </ul>
      )}
      {confirmed && (
        <div className="hint" data-testid={tid("confirmed")}>
          {t("configOptimize.confirmed")}
        </div>
      )}
      {pendingConfirm && (
        <div className="hint" data-testid={tid("awaiting")}>
          {t("configOptimize.awaitingConfirmation")}
        </div>
      )}
      {p.status === "applied" &&
        !confirmed &&
        !pendingConfirm &&
        report.awaitingConfirmation.length > 0 && (
          <div className="hint" data-testid={tid("unconfirmed")}>
            {t("configOptimize.unconfirmed")}
          </div>
        )}
      {(p.status === "applied" || p.status === "apply_failed") && (
        <div className="grant-card-actions">
          <button
            className="ghost-btn"
            // 撤销可用性只认壳层裁决(undoAvailable):写前文件不存在时
            // backupHash 合法为 null,此时撤销 = 删掉本次新建的文件
            // (restore_from_backup 的 Absent 分支),不能被哈希判空误禁。
            disabled={busy || p.undoAvailable === false}
            onClick={() => void undo()}
            data-testid={tid("undo")}
          >
            {busy
              ? t("configOptimize.undoing")
              : p.undoAvailable === false
                ? t("configOptimize.undoUnavailable")
                : t("configOptimize.undo")}
          </button>
        </div>
      )}
    </div>
  );
}

/**
 * 错误文案:哨兵 → 可读文案的唯一实现在 `src/lib/agentErrors.ts`
 * (`localizeConfigOptimizeError`,2026-10-22 台账 #122 迁出)。本文件只
 * 调用,不再放映射逻辑。
 */

/** 建议值渲染:对象/数组给紧凑 JSON,标量直接给文本。设置页清单复用。 */
export function renderValue(v: unknown): string {
  if (v === null || v === undefined) return "—";
  if (typeof v === "string") return v;
  if (typeof v === "number" || typeof v === "boolean") return String(v);
  try {
    return JSON.stringify(v);
  } catch {
    return String(v);
  }
}
