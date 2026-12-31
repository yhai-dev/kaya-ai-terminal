import { useState, useCallback, useEffect, useRef, useMemo } from "react";
import { useTranslation } from "react-i18next";
import { askConfirm } from "../lib/confirmDialog";
import { showToast } from "../lib/toast";
import { useScopedDraft } from "./AppNavigation";
import {
  USAGE_UPLOAD_CONSENT_VERSION,
  subscribeUsageUploadStatus,
  usageUploadBackfillHistory,
  usageUploadGetStatus,
  usageUploadSetEnabled,
  usageUploadSyncNow,
  type UsageUploadStatus,
} from "../lib/usageUpload";
/**
 * RFC3339 时间 → **本机时区**的可读本地时间。
 *
 * Rust 侧给的是 UTC RFC3339(wire 口径不变:上传桶 / 游标 / 事件时间戳
 * 仍是 UTC);裸 UTC 串对用户没有意义 ⇒ 展示层换算成本机时间(与
 * `chatCommands` 的时间展示同款口径)。
 *
 * - 合法值:`new Date(iso).toLocaleString()`(本机时区 / 本机 locale);
 * - **非法值保留原文**(不得显示 `Invalid Date`);
 * - 空值返回 `null` —— 由调用方给兜底文案(如「尚未同步」)。
 */
function formatLocalTime(iso: string | null | undefined): string | null {
  if (!iso) return null;
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString();
}

/**
 * 从错误对象里提取**干净的固定哨兵码**。
 *
 * 只认 `usage_upload_[a-z0-9_]+` 这一族固定码(Rust 侧 `UploadError::code`
 * 与 `Permanent(...)` 的固定串);提取不到 ⇒ 归 `usage_upload_unknown`。
 *
 * ⚠ **绝不**把原始错误串 / 响应体 / 任意用户内容显示给用户:`String(e)`
 * 会带上 `Error:` 前缀,服务端错误体可能夹带路径或令牌。展示层只拿本函数
 * 的返回值(data-error-code 也用它)。
 */
const USAGE_UPLOAD_ERROR_CODE_RE = /usage_upload_[a-z0-9_]+/;

/** 通用兜底码(前端自造,不是后端码)。 */
const USAGE_UPLOAD_ERROR_UNKNOWN = "usage_upload_unknown";

function usageUploadErrorCode(err: unknown): string {
  const raw = err instanceof Error ? err.message : String(err);
  const matched = raw.match(USAGE_UPLOAD_ERROR_CODE_RE);
  return matched ? matched[0] : USAGE_UPLOAD_ERROR_UNKNOWN;
}

/**
 * 云端 Token 用量上传卡(Task 5)。
 *
 * 隐私口径(与 Rust 侧 `usage_upload_tauri` 对齐):
 * - **默认关闭**:上传需要用户显式同意(consent 版本 = 当前版本);
 *   未同意 / 已撤销 ⇒ 零网络。
 * - **确认前零调用**:勾选开关只展开「上传 / 不上传」清单,**不**发任何
 *   IPC;用户点「确认并开启」才调 `usage_upload_set_enabled`。
 * - **关闭与开启一样容易**:关开关是一次点击立即生效(无二次确认),
 *   且**只停本机上传**,不删云端数据(删除 / 撤销在 website 操作)。
 * - **状态事件驱动**:`usage-upload:status` 推送更新视图;**无前端轮询**
 *   (只在挂载时查一次 + 事件推送)。
 * - 本卡与「使用情况统计」(heartbeat)卡**完全独立**:上传的是本机聚合
 *   后的用量桶,不改本地统计口径,也不影响 Models → 用量统计。
 */
export function UsageUploadCard() {
  const { t } = useTranslation("settings");
  const [status, setStatus] = useState<UsageUploadStatus | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const [previewOpen, setPreviewOpen] = useState(false);
  const [previewScope, setPreviewScope] = useState<string | null>(null);
  const [pendingOp, setPendingOpState] = useState<
    "enable" | "disable" | "sync" | "backfill" | null
  >(null);
  const pendingOpRef = useRef<typeof pendingOp>(null);
  const setPendingOp = useCallback((operation: typeof pendingOp) => {
    pendingOpRef.current = operation;
    setPendingOpState(operation);
  }, []);
  useScopedDraft({
    id: "data-sharing:upload-preview",
    label: t("account.usageUpload.title"),
    isDirty: () => previewOpen,
    isSaving: () => pendingOpRef.current !== null,
    discard: () => { setPreviewOpen(false); setPreviewScope(null); },
  });
  const [opError, setOpError] = useState<string | null>(null);
  /** 加载失败的干净错误码(同样只留固定哨兵)。 */
  const [loadErrorCode, setLoadErrorCode] = useState<string | null>(null);
  /** 乐观覆盖:关开关后立即反映到 UI(命令失败时回滚)。 */
  const [optimisticEnabled, setOptimisticEnabled] = useState<boolean | null>(
    null,
  );
  /** 加载失败后手动重试的计数(不做前端轮询)。 */
  const [reloadNonce, setReloadNonce] = useState(0);

  // 异步代际闸:
  // - `opSeqRef`:用户操作代际(每次 set_enabled / sync_now +1)——
  //   **旧的操作响应不得覆盖更新的操作**;
  // - `eventRevRef`:状态事件代际(每次收到事件 +1)—— 事件比任何在途的
  //   `get_status` / 操作响应都新,故事件到达后旧响应被丢弃。
  const opSeqRef = useRef(0);
  const eventRevRef = useRef(0);

  // 订阅状态事件(组件卸载必须 unlisten —— 监听器不得泄漏)。
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    void subscribeUsageUploadStatus((next) => {
      if (disposed) return;
      eventRevRef.current += 1;
      setStatus(next);
      setLoadFailed(false);
      setLoadErrorCode(null);
    })
      .then((stop) => {
        // 卸载早于订阅落定 ⇒ 立刻退订,不留孤儿监听器。
        if (disposed) {
          stop();
          return;
        }
        unlisten = stop;
        // 订阅落定后补查一次状态:挂载时那次 get_status 与订阅注册之间
        // 存在漏事件窗口(状态在窗口内变化 ⇒ 事件没收到、旧状态长期停留),
        // 落定后再查一次把它收上(零网络;代际闸保证旧响应不覆盖新事件)。
        setReloadNonce((n) => n + 1);
      })
      .catch(() => {
        /* 订阅失败:退化成「只有一次 get_status」的静态视图,不轮询。 */
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  // 挂载时查一次状态(零网络);失败可手动重试。
  useEffect(() => {
    let disposed = false;
    const op0 = opSeqRef.current;
    const ev0 = eventRevRef.current;
    setLoadFailed(false);
    void usageUploadGetStatus()
      .then((next) => {
        if (disposed) return;
        // 旧响应不得覆盖更新的操作 / 更新的事件。
        if (opSeqRef.current !== op0 || eventRevRef.current !== ev0) return;
        setStatus(next);
        setLoadFailed(false);
        setLoadErrorCode(null);
      })
      .catch((e) => {
        if (disposed) return;
        if (opSeqRef.current !== op0 || eventRevRef.current !== ev0) return;
        setLoadErrorCode(usageUploadErrorCode(e));
        setLoadFailed(true);
      });
    return () => {
      disposed = true;
    };
  }, [reloadNonce]);

  const disableUpload = useCallback(async () => {
    const seq = ++opSeqRef.current;
    const ev0 = eventRevRef.current;
    setPendingOp("disable");
    setOpError(null);
    // 立即生效(不等命令返回);失败时回滚。
    setOptimisticEnabled(false);
    try {
      const next = await usageUploadSetEnabled(false);
      if (seq !== opSeqRef.current) return;
      if (eventRevRef.current === ev0) {
        setStatus(next);
        setLoadFailed(false);
        setLoadErrorCode(null);
      }
      setOptimisticEnabled(null);
    } catch (e) {
      if (seq !== opSeqRef.current) return;
      setOptimisticEnabled(null);
      setOpError(usageUploadErrorCode(e));
    } finally {
      if (seq === opSeqRef.current) setPendingOp(null);
    }
  }, []);

  const confirmUpload = useCallback(async () => {
    const seq = ++opSeqRef.current;
    const ev0 = eventRevRef.current;
    setPendingOp("enable");
    setOpError(null);
    try {
      const next = await usageUploadSetEnabled(
        true,
        USAGE_UPLOAD_CONSENT_VERSION,
        previewScope,
      );
      if (seq !== opSeqRef.current) return;
      if (eventRevRef.current === ev0) {
        setStatus(next);
        setLoadFailed(false);
        setLoadErrorCode(null);
      }
      setOptimisticEnabled(null);
      setPreviewOpen(false);
    } catch (e) {
      if (seq !== opSeqRef.current) return;
      // 失败:预览保持打开(可重试),错误码就地展示。
      setOpError(usageUploadErrorCode(e));
    } finally {
      if (seq === opSeqRef.current) setPendingOp(null);
    }
  }, [previewScope]);

  const syncNow = useCallback(async () => {
    const seq = ++opSeqRef.current;
    const ev0 = eventRevRef.current;
    setPendingOp("sync");
    setOpError(null);
    try {
      const next = await usageUploadSyncNow();
      if (seq !== opSeqRef.current) return;
      if (eventRevRef.current === ev0) {
        setStatus(next);
        setLoadFailed(false);
        setLoadErrorCode(null);
      }
    } catch (e) {
      if (seq !== opSeqRef.current) return;
      setOpError(usageUploadErrorCode(e));
    } finally {
      if (seq === opSeqRef.current) setPendingOp(null);
    }
  }, []);

  /**
   * 用户**显式要求**回填最近 30 天本机历史。
   *
   * 这是解除「换账号」身份隔离的**唯一**用户动作入口 —— 界面必须先
   * 明示后果(「这会上传本机记录的历史用量」),用户点了才走。
   * 撤销态没有这个入口(后端也会拒绝)。
   */
  const backfillHistory = useCallback(async () => {
    const expectedScope = status?.history_scope;
    if (!expectedScope) return;
    // ⚠ 这是**唯一**能把「另一个账号期间的用量」推上云的动作 ⇒ 先要
    // 用户确认一次(后果已在按钮上方的说明里写明,这里再确认一次)。
    const ok = await askConfirm({
      message: t(status?.backfill_suppression_reason === "legacy_unverified"
        ? "account.usageUpload.legacyHistoryConfirm"
        : "account.usageUpload.backfillHistoryConfirm"),
    });
    if (!ok) return;
    const seq = ++opSeqRef.current;
    const ev0 = eventRevRef.current;
    setPendingOp("backfill");
    setOpError(null);
    try {
      const next = await usageUploadBackfillHistory(expectedScope);
      if (seq !== opSeqRef.current) return;
      if (eventRevRef.current === ev0) {
        setStatus(next);
        setLoadFailed(false);
        setLoadErrorCode(null);
      }
      showToast("info", t("account.usageUpload.backfillHistoryStarted"));
    } catch (e) {
      if (seq !== opSeqRef.current) return;
      setOpError(usageUploadErrorCode(e));
    } finally {
      if (seq === opSeqRef.current) setPendingOp(null);
    }
  }, [t, status?.history_scope, status?.backfill_suppression_reason]);

  const busy = pendingOp !== null;

  /** 真实开启态(乐观覆盖优先)。 */
  const enabled = optimisticEnabled ?? status?.enabled ?? false;

  /**
   * 自动同步在途(Rust 侧 `status.syncing`)。
   *
   * ⚠ 只有**已开启或正在关闭**的卡片才算「同步中」:关闭命令完成前
   * (Rust 要等已在飞行中的请求发完才返回)`enabled` 已被乐观翻成
   * false,若在途同步徽标也随之消失,界面会宣称「已停止」而实际还有
   * 一个请求在发 —— 这是隐私开关的状态误报(2026-10-26 发版 review)。
   * 关闭命令落定后(`pendingOp` 清空、status 落盘关闭态)徽标才消失。
   */
  const disabling = pendingOp === "disable";
  const syncingActive = (enabled || disabling) && status?.syncing === true;

  const onToggle = useCallback(() => {
    // ⚠ 按**当前真实状态**分支,**不看** `event.target.checked`:
    // 预览展开期间复选框呈「待确认」选中态,此时 DOM 再点一次会让
    // `target.checked` 翻成 false —— 沿用 target.checked 会把「再点一次」
    // 误判成「关闭上传」,从而误调 `set_enabled(false)`。
    if (enabled) {
      // 已开启 → 用户意图是关闭:一次点击立即停传(与开启一样容易;
      // 只停本机上传,不删云端数据)。
      void disableUpload();
      return;
    }
    // 未开启 → 用户意图是开启:只展开数据范围预览 —— **确认前零调用**。
    setPreviewScope(status?.consent_scope ?? null);
    setPreviewOpen(true);
    setOpError(null);
  }, [enabled, disableUpload, status?.consent_scope]);

  // 关闭命令在途时显示独立的「关闭中」—— Rust 侧要等已在飞行中的请求
  // 发完才返回,这段时间**不得**宣称「未开启」(2026-10-26 发版 review)。
  const stateLabel = disabling
    ? t("account.usageUpload.stateDisabling")
    : enabled
      ? t("account.usageUpload.stateEnabled")
      : t("account.usageUpload.stateDisabled");

  /**
   * 错误码 → 双语文案。
   *
   * 只认 `account.usageUpload.errorCodes.<固定码>` 这族已知码;未知码
   * 走「通用失败 + 干净错误码」文案 —— **任何情况下都不显示原始错误串**。
   */
  const errorText = useCallback(
    (code: string): string => {
      const key = `account.usageUpload.errorCodes.${code}`;
      const localized = t(key);
      // t() 命中不到键时原样返回键名(i18next 缺省 + 测试 mock 同口径)。
      if (localized !== key) return localized;
      return t("account.usageUpload.operationFailedWithCode", { code });
    },
    [t],
  );

  /**
   * 上次失败的**状态展示**文案。
   *
   * 与 `errorText`(操作失败)的区别:未命中已知固定码时**不带码**——
   * 裸码对用户没有意义(而且不该让未知串直接上屏);诊断用的原始固定码
   * 仍然保留在 `data-error-code` 属性里。
   */
  const lastErrorText = useCallback(
    (code: string): string => {
      const key = `account.usageUpload.errorCodes.${code}`;
      const localized = t(key);
      if (localized !== key) return localized;
      return t("account.usageUpload.operationFailed");
    },
    [t],
  );

  const lastResultText = useMemo(() => {
    switch (status?.last_result) {
      case "synced":
        // ⚠ 回填被抑制时**不得**只说「已同步 N 个用量桶」—— 那会被读成
        // 「历史也传了」(2026-10-30:此前正是这个矛盾)。明说「不含历史」。
        return status?.backfill_suppression_reason
          ? t("account.usageUpload.results.syncedWithoutHistory", {
              count: status.last_result_buckets ?? 0,
            })
          : t("account.usageUpload.results.synced", {
              count: status.last_result_buckets ?? 0,
            });
      case "no_new_data":
        return t("account.usageUpload.results.noNewData");
      case "waiting_next_bucket":
        return status.waiting_until
          ? t("account.usageUpload.results.waitingNextBucket", {
              // 等待游标是 UTC RFC3339 ⇒ 展示成本机时区的可读时间
              // (非法值保留原文)。
              time: formatLocalTime(status.waiting_until) ?? "",
            })
          : t("account.usageUpload.results.waitingNextBucketNoTime");
      case "already_syncing":
        return t("account.usageUpload.results.alreadySyncing");
      case "skipped": {
        // 按跳过原因选文案(2026-10-27 PR #140 review):`cancelled` 之前
        // 可能已发出部分批次(「已发送的批次仍会保留在云端」只为它成立);
        // 其余原因都是**零发送**,必须明说「没有数据发送到云端」。
        // 未知 / 缺失原因回退到不声称任何发送结果的通用文案。
        const reasonKey = `account.usageUpload.results.skipped_${status?.last_result_reason ?? ""}`;
        const localized = t(reasonKey);
        if (localized !== reasonKey) return localized;
        return t("account.usageUpload.results.skipped");
      }
      case "error":
        return t("account.usageUpload.results.error");
      default:
        return null;
    }
  }, [
    status?.last_result,
    status?.last_result_buckets,
    status?.last_result_reason,
    status?.waiting_until,
    status?.backfill_suppression_reason,
    t,
  ]);

  /** 「最近 30 天历史**未**上传」的原因文案(按固定短码选;未知码回退通用文案)。
   *
   * 抑制期间每轮同步只传当前桶 —— 不明说就会让「已同步 N 个用量桶」
   * 被读成「历史也传了」(2026-10-30 修复的「与事实不符」)。 */
  const backfillSuppressedText = (() => {
    const reason = status?.backfill_suppression_reason;
    if (!reason) return null;
    const key = `account.usageUpload.backfillState.${reason}`;
    const localized = t(key);
    if (localized !== key) return localized;
    return t("account.usageUpload.backfillState.unknown");
  })();

  return (
    <div className="account-card" data-testid="usage-upload-card">
      <div className="account-card-title">
        <h3>{t("account.usageUpload.title")}</h3>
        <div className="account-card-badges">
          {/* 主 pill 只表达「上传开没开」——**不被同步态顶替**,
              否则用户在同步期间看不到自己到底开没开上传。
              `aria-hidden`:可访问信息由下方状态行承担(避免重复朗读)。 */}
          <span
            className={
              enabled ? "status-pill status-pill--ok" : "status-pill status-pill--idle"
            }
            data-testid="usage-upload-state"
            aria-hidden="true"
          >
            {stateLabel}
          </span>
          {/* 同步中另起一枚独立徽标(不占主 pill 的位置)。 */}
          {syncingActive && (
            <span
              className="status-pill status-pill--busy"
              data-testid="usage-upload-syncing"
              aria-hidden="true"
            >
              {t("account.usageUpload.syncing")}
            </span>
          )}
        </div>
      </div>

      <div className="form-row">
        <label className="form-row-checkbox">
          <input
            type="checkbox"
            // 视觉反馈:预览展开期间呈「待确认」选中态 —— 用户点了开关
            // 就有明确回应(否则受控 checkbox 会立刻弹回未选,像没点上)。
            // 真实开启态仍由 `enabled` 决定(确认前不会真的开启)。
            checked={enabled || previewOpen}
            onChange={onToggle}
            disabled={busy || !status}
            aria-expanded={previewOpen}
            aria-controls="usage-upload-preview"
            data-testid="usage-upload-enabled"
          />
          {t("account.usageUpload.toggleLabel")}
        </label>
      </div>
      {/* 目的与数据范围紧挨开关(不藏在弹窗里)。 */}
      <p className="hint" data-testid="usage-upload-purpose">
        {t("account.usageUpload.purpose")}
      </p>
      {/* 自动同步语义(不是硬实时承诺:「通常几秒内」+ 失败自动重试)。
          id 供同步按钮的 `aria-describedby` 引用。 */}
      <p
        className="hint"
        id="usage-upload-auto-sync-note"
        data-testid="usage-upload-auto-sync-note"
      >
        {t("account.usageUpload.autoSyncNote")}
      </p>
      {/* 展开反馈:预览开着时明确告知「尚未上传,待确认」。 */}
      {previewOpen && !enabled && (
        <p className="account-note" data-testid="usage-upload-toggle-feedback">
          {t("account.usageUpload.pendingConsent")}
        </p>
      )}

      {loadFailed && (
        <>
          <p
            className="account-warning"
            data-testid="usage-upload-load-error"
            data-error-code={loadErrorCode ?? undefined}
          >
            {t("account.usageUpload.loadFailed")}
          </p>
          <button
            className="ghost-btn"
            onClick={() => setReloadNonce((n) => n + 1)}
            data-testid="usage-upload-retry"
          >
            {t("account.usageUpload.retry")}
          </button>
        </>
      )}

      {status?.revoked && (
        <p className="account-warning" data-testid="usage-upload-revoked">
          {t("account.usageUpload.revoked")}
        </p>
      )}
      {/* 上传被**系统**暂停(账号切换 / 同意版本升级)—— 必须明说,否则
          用户只看到开关变灰却不知道为什么(2026-10-30:此前完全静默)。 */}
      {status?.paused_reason === "account_changed" && !status.revoked && (
        <p className="account-warning" data-testid="usage-upload-paused-account-changed">
          {t("account.usageUpload.pausedAccountChanged")}
        </p>
      )}
      {status?.paused_reason === "consent_version_changed" && !status.revoked && (
        <p className="account-warning" data-testid="usage-upload-paused-consent-changed">
          {t("account.usageUpload.pausedConsentChanged")}
        </p>
      )}
      {status?.paused_reason === "legacy_unverified" && !status.revoked && (
        <p className="account-warning" data-testid="usage-upload-paused-legacy">
          {t("account.usageUpload.pausedLegacyUnverified")}
        </p>
      )}
      {status?.history_not_before && (
        <p className="account-note" data-testid="usage-upload-history-floor">
          {t("account.usageUpload.historyLimitedSince", { time: formatLocalTime(status.history_not_before) })}
        </p>
      )}
      {/* 历史回填被抑制 ⇒ 明说「最近 30 天没传」,不让「已同步 N 个桶」
          被读成「历史也传了」。 */}
      {status?.backfill_suppression_reason && (
        <p className="account-note" data-testid="usage-upload-backfill-suppressed">
          {backfillSuppressedText}
        </p>
      )}
      {/* 显式回填入口:**先明示后果**,用户点了才解除「换账号」的身份
          隔离(那台机器上的本机历史会被上传到当前账号)。 */}
      {status?.backfill_history_available && (
        <>
          <p className="account-note" data-testid="usage-upload-backfill-history-note">
            {t("account.usageUpload.backfillHistoryNote")}
          </p>
          <button
            className="ghost-btn"
            onClick={() => void backfillHistory()}
            disabled={busy}
            data-testid="usage-upload-backfill-history"
          >
            {pendingOp === "backfill"
              ? t("account.usageUpload.backfillHistoryRunning")
              : t("account.usageUpload.backfillHistory")}
          </button>
        </>
      )}
      {status?.consent_required && !status.revoked && (
        <p className="account-note" data-testid="usage-upload-consent-required">
          {t("account.usageUpload.consentRequired")}
        </p>
      )}

      {/* 关闭语义:停止后续上传(在途请求可能仍会发完),**不删**已上传的数据。 */}
      <p className="account-note" data-testid="usage-upload-disable-note">
        {t("account.usageUpload.disableNote")}
      </p>

      {previewOpen && (
        <div
          className="usage-upload-preview"
          id="usage-upload-preview"
          data-testid="usage-upload-preview"
        >
          <h4>{t("account.usageUpload.previewTitle")}</h4>
          <p className="hint" data-testid="usage-upload-preview-intro">
            {t("account.usageUpload.previewIntro")}
          </p>
          <p className="account-note">
            <strong>{t("account.usageUpload.uploadedTitle")}</strong>
          </p>
          <ul className="usage-upload-list" data-testid="usage-upload-uploaded">
            <li>{t("account.usageUpload.uploaded1")}</li>
            <li>{t("account.usageUpload.uploaded2")}</li>
            <li>{t("account.usageUpload.uploaded3")}</li>
            <li>{t("account.usageUpload.uploaded4")}</li>
            <li>{t("account.usageUpload.uploaded5")}</li>
            <li>{t("account.usageUpload.uploaded6")}</li>
            <li>{t("account.usageUpload.uploaded7")}</li>
            <li>{t("account.usageUpload.uploaded8")}</li>
            {/* 同意版本号随设备注册一起发送(与 Rust 的
                `consent_version` 同值)——逐字列出,用户据此知道服务端
                记录的是「同意过哪一版数据说明」。 */}
            <li>
              {t("account.usageUpload.uploaded9", {
                version: USAGE_UPLOAD_CONSENT_VERSION,
              })}
            </li>
          </ul>
          {/* JWT 是**鉴权**而不是「上传内容」:独立安全说明,不混进上面
              的「会上传」清单(清单只列真正写进用量数据的字段)。 */}
          <p className="account-note" data-testid="usage-upload-auth-note">
            {t("account.usageUpload.authNote")}
          </p>
          <p className="account-note">
            <strong>{t("account.usageUpload.notUploadedTitle")}</strong>
          </p>
          <ul className="usage-upload-list" data-testid="usage-upload-not-uploaded">
            <li>{t("account.usageUpload.notUploaded1")}</li>
            <li>{t("account.usageUpload.notUploaded2")}</li>
            <li>{t("account.usageUpload.notUploaded3")}</li>
            <li>{t("account.usageUpload.notUploaded4")}</li>
            <li>{t("account.usageUpload.notUploaded5")}</li>
            <li>{t("account.usageUpload.notUploaded6")}</li>
            <li>{t("account.usageUpload.notUploaded7")}</li>
          </ul>
          <p className="account-note" data-testid="usage-upload-backfill-note">
            {t("account.usageUpload.backfillNote")}
          </p>
          <p className="account-note" data-testid="usage-upload-local-note">
            {t("account.usageUpload.localNote")}
          </p>
          {/* 关闭语义在预览里也完整说一遍(数据范围告知不得有缺口)。 */}
          <p className="account-note" data-testid="usage-upload-preview-disable-note">
            {t("account.usageUpload.disableNote")}
          </p>
          {status?.revoked && (
            <p className="account-note" data-testid="usage-upload-revoked-preview">
              {t("account.usageUpload.revokedPreviewNote")}
            </p>
          )}
          <div className="usage-upload-actions">
            <button
              className="primary-btn"
              onClick={() => void confirmUpload()}
              disabled={busy}
              data-testid="usage-upload-consent-confirm"
            >
              {t("account.usageUpload.confirm")}
            </button>
            <button
              className="ghost-btn"
              onClick={() => {
                setPreviewOpen(false);
                setOpError(null);
              }}
              disabled={busy}
              data-testid="usage-upload-consent-cancel"
            >
              {t("account.usageUpload.cancel")}
            </button>
          </div>
        </div>
      )}

      {/* aria-live=polite:状态变化(同步中 / 最近成功同步 / 上次失败)
          由辅助技术播报;`aria-atomic=false` 是**默认值**(非原子),显式
          写出只为表意 —— 只播报变化的节点,不整块重读。 */}
      <div data-testid="usage-upload-status" aria-live="polite" aria-atomic="false">
        <div className="account-rows">
          <span className="account-label">{t("account.usageUpload.stateLabel")}</span>
          <span className="account-value">{stateLabel}</span>
          {/* 同步态**另起一行**(不并进「状态」行)——顶部徽标对辅助技术
              是 aria-hidden 的,可访问信息必须在这里。 */}
          {syncingActive && (
            <>
              <span className="account-label">
                {t("account.usageUpload.syncStateLabel")}
              </span>
              <span
                className="account-value"
                data-testid="usage-upload-syncing-state"
              >
                {t("account.usageUpload.syncing")}
              </span>
            </>
          )}
          <span className="account-label">{t("account.usageUpload.lastSyncAt")}</span>
          <span className="account-value" data-testid="usage-upload-last-sync">
            {/* UTC RFC3339 ⇒ 本机时区的可读时间(非法值保留原文)。 */}
            {formatLocalTime(status?.last_sync_at) ??
              t("account.usageUpload.lastSyncNever")}
          </span>
          {lastResultText && (
            <>
              <span className="account-label">
                {t("account.usageUpload.lastResult")}
              </span>
              <span
                className="account-value"
                data-testid="usage-upload-last-result"
              >
                {lastResultText}
              </span>
            </>
          )}
          {status?.last_error && (
            <>
              <span className="account-label">{t("account.usageUpload.lastError")}</span>
              {/* 友好说明走 lastErrorText;原始固定码留在 data-error-code
                  供诊断。⚠ `last_error` 在 Rust 侧恒为
                  `UploadError::code()` 的固定哨兵(不是原始错误串),
                  且未命中已知码时**不带码**上屏。 */}
              <span
                className="account-value"
                data-testid="usage-upload-last-error"
                data-error-code={status.last_error}
              >
                {lastErrorText(status.last_error)}
              </span>
            </>
          )}
        </div>
        {status?.backfill_pending && (
          <p className="account-note" data-testid="usage-upload-backfill">
            {t("account.usageUpload.backfillPending")}
          </p>
        )}
      </div>
      {opError && (
        <p
          className="account-warning"
          data-testid="usage-upload-error"
          data-error-code={opError}
        >
          {errorText(opError)}
        </p>
      )}

      <div className="usage-upload-actions">
        {/* 「立即同步」是**兜底**入口(自动同步之外的第二条路)。
            自动同步在途时禁用并显示「同步中…」——点了也不会有额外
            反馈(同一时刻只跑一轮),不如明确告知;`title` /
            `aria-describedby` 说明自动同步完成后仍可手动同步。 */}
        <button
          className="ghost-btn"
          onClick={() => void syncNow()}
          disabled={!enabled || busy || syncingActive}
          // title 只在同步在途时给:空闲时「自动同步完成后可以再手动同步」
          // 是噪音(而且会让人以为现在不能点)。`aria-describedby`
          // 常驻 —— 自动同步说明任何时候都该读得到。
          title={
            pendingOp === "sync" || syncingActive
              ? t("account.usageUpload.syncBusyHint")
              : undefined
          }
          aria-describedby="usage-upload-auto-sync-note"
          data-testid="usage-upload-sync-now"
        >
          {pendingOp === "sync" || syncingActive
            ? t("account.usageUpload.syncing")
            : t("account.usageUpload.syncNow")}
        </button>
      </div>
    </div>
  );
}
