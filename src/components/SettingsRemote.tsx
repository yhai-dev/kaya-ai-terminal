// Settings「远程访问」面板(2026-09-15,远程控制(云中继)Phase 1 任务 1-E;
// spec: docs/superpowers/specs/2026-09-15-remote-access-design.md §6.3)。
//
// 结构对齐 SettingsChannel 先例:开关 + 状态区 + 启停 busy 标记;状态
// 5s 轮询只在面板挂载期间跑(Settings 按 tab 条件渲染,切走/关窗即
// 卸载,无全局轮询)。开关态以 remote_status.enabled 为唯一事实来源
// (device.json 持久化开关),不做 store 镜像 —— 启用失败时回滚 =
// best-effort remote_disable(后端 enable 先落 enabled=true 再 fail-fast
// 取票,失败时持久化意图仍在,UI 层显式撤销)+ 刷新状态。
//
// 隐私明示(§6.3 硬性要求):开关旁的 privacyNotice 文案与 i18n 双份
// 是 opt-in 声明本体,改文案必须同步 docs/PRIVACY.md。

import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useAuth, isEntitlementError, entitlementFriendlyText } from "../lib/auth";
import { localizeChatError } from "../lib/agentErrors";
import {
  remoteEnable,
  remoteDisable,
  remoteStatus,
  remoteSetDeviceName,
  type RemoteStatus,
  type RemoteTransportStatus,
} from "../lib/remote";
import { showToast } from "../lib/toast";
import { useScopedDraft } from "./AppNavigation";

/** 状态轮询间隔(ms)。 */
const STATUS_POLL_INTERVAL_MS = 5000;

/** 设备名前端校验(与 Rust validate_device_name 同口径:trim 后非空、
 *  ≤64 字符、无控制字符)。返回 null = 合法。
 *  控制字符与 Rust char::is_control() 同口径:C0(U+0000–001F)+ DEL(U+007F)
 *  + C1(U+0080–009F)——漏掉 C1 会放行到 Rust 被拒,原始错误直接上 toast。 */
function validateDeviceName(raw: string): string | null {
  const name = raw.trim();
  if (name.length === 0) return "empty";
  if ([...name].length > 64) return "too_long";
  // eslint-disable-next-line no-control-regex
  if (/[\u0000-\u001F\u007F-\u009F]/.test(name)) return "control";
  return null;
}

/** unix 秒 → 相对时间文案(null = 尚无 → 「从未」)。 */
function relativeTimeText(
  t: (key: string, opts?: Record<string, unknown>) => string,
  ts: number | null,
): string {
  if (!ts) return t("remote.timeNever");
  const minutes = Math.floor((Date.now() - ts * 1000) / 60_000);
  if (minutes < 1) return t("remote.timeJustNow");
  if (minutes < 60) return t("remote.timeMinutesAgo", { count: minutes });
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return t("remote.timeHoursAgo", { count: hours });
  return t("remote.timeDaysAgo", { count: Math.floor(hours / 24) });
}

function transportText(
  t: (key: string, opts?: Record<string, unknown>) => string,
  transport: RemoteTransportStatus | null,
): string | null {
  switch (transport) {
    case "connecting":
      return t("remote.transportConnecting");
    case "online":
      return t("remote.transportOnline");
    case "offline":
      return t("remote.transportOffline");
    case "auth_failed":
      return t("remote.transportAuthFailed");
    default:
      return null;
  }
}

export function SettingsRemote() {
  const { t } = useTranslation("settings");
  const [status, setStatus] = useState<RemoteStatus | null>(null);
  const [busy, setBusy] = useState<"enable" | "disable" | null>(null);
  // 设备名编辑:本地草稿态,保存成功 / 外部状态刷新后由 status 回声重置。
  const [nameDraft, setNameDraft] = useState<string | null>(null);
  const [nameError, setNameError] = useState(false);
  const [savingName, setSavingName] = useState(false);
  const savingNameRef = useRef(false);
  const nameEditVersion = useRef(0);
  const [copied, setCopied] = useState(false);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => () => {
    if (copyTimerRef.current !== null) {
      clearTimeout(copyTimerRef.current);
      copyTimerRef.current = null;
    }
  }, []);

  // 门禁(与 SettingsChannel 同口径):未登录 / 无付费时禁用开关并给引导;
  // Rust remote_enable 仍有付费硬门兜底,这里是 UI 前置提示。
  const loggedIn = useAuth((s) => s.snapshot !== null);
  const paidBlocked = useAuth((s) => !s.hasPaidAccess());

  // 单次查询失败静默(保留旧状态),下个周期重试 —— 与 channel 面板同款。
  const refreshStatus = useCallback(async () => {
    try {
      setStatus(await remoteStatus());
    } catch {
      // 状态查询失败不打扰用户,面板显示上次已知状态
    }
  }, []);

  // 挂载即拉一次,之后 5s 轮询;组件随 tab 切换卸载,轮询自然停止。
  useEffect(() => {
    void refreshStatus();
    const timer = setInterval(() => void refreshStatus(), STATUS_POLL_INTERVAL_MS);
    return () => clearInterval(timer);
  }, [refreshStatus]);

  // 设备名输入:nameDraft 为 null(未编辑 / 保存成功)时回声 status 的
  // device_name;编辑中以草稿为准,状态轮询不抢输入。

  const spaEnabled = status?.spa_enabled ?? status?.enabled ?? false;
  const peerEnabled = status?.peer_enabled ?? false;
  const relayRunning = status?.running ?? false;

  const onToggle = useCallback(
    async (v: boolean) => {
      if (busy !== null) return;
      if (v) {
        setBusy("enable");
        try {
          await remoteEnable();
        } catch (e) {
          // 启用失败回滚开关态:后端 enable 先落 enabled=true 再 fail-fast
          // 取票,失败时持久化意图仍在 —— UI 层显式 disable 撤销(best-effort,
          // disable 永远放行)。entitlement 门禁类错误走 i18n 友好文案,
          // 内部诊断格式("entitlement: not logged in")不上屏。
          const detail = e instanceof Error ? e.message : String(e);
          if (isEntitlementError(e)) {
            showToast("error", entitlementFriendlyText(detail));
          } else {
            showToast("error", t("remote.enableFailed", { error: localizeChatError(detail, t) }));
          }
          try {
            await remoteDisable();
          } catch {
            // 回滚失败不掩盖原始错误;状态区仍显示真实开关态
          }
        } finally {
          setBusy(null);
          void refreshStatus();
        }
      } else {
        setBusy("disable");
        try {
          await remoteDisable();
        } catch (e) {
          showToast("error", t("remote.disableFailed", { error: String(e) }));
        } finally {
          setBusy(null);
          void refreshStatus();
        }
      }
    },
    [busy, t, refreshStatus],
  );

  const onSaveName = useCallback(async (): Promise<boolean> => {
    if (savingNameRef.current) return false;
    const draft = nameDraft ?? "";
    if (validateDeviceName(draft) !== null) {
      setNameError(true);
      return false;
    }
    const name = draft.trim();
    const version = nameEditVersion.current;
    savingNameRef.current = true;
    setNameError(false);
    setSavingName(true);
    try {
      await remoteSetDeviceName(name);
      showToast("info", t("remote.deviceNameSaved"));
      // 旧请求只能收尾发起时的草稿，轮询不得抢走较新的输入。
      setStatus((current) => current ? { ...current, device_name: name } : current);
      if (version !== nameEditVersion.current) return false;
      setNameDraft(null);
      return true;
    } catch (e) {
      showToast("error", t("remote.deviceNameSaveFailed", { error: String(e) }));
      return false;
    } finally {
      savingNameRef.current = false;
      setSavingName(false);
      void refreshStatus();
    }
  }, [nameDraft, t, refreshStatus]);

  const onCopyDeviceId = useCallback(async () => {
    if (!status?.device_id) return;
    try {
      await navigator.clipboard.writeText(status.device_id);
      setCopied(true);
      if (copyTimerRef.current !== null) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => {
        copyTimerRef.current = null;
        setCopied(false);
      }, 1500);
    } catch {
      // 剪贴板不可用(权限 / 非安全上下文)静默 —— 值本身在界面上可读
    }
  }, [status]);

  const toggleDisabled =
    busy !== null || status === null || !loggedIn || paidBlocked;
  const nameValue = nameDraft ?? status?.device_name ?? "";
  const nameDirty =
    nameDraft !== null && nameDraft.trim() !== (status?.device_name ?? "");
  const activeTransport = status?.status ?? status?.transport ?? null;
  const transport = relayRunning ? transportText(t, activeTransport) : null;
  const spaStatusText =
    status === null
      ? ""
      : spaEnabled && relayRunning
        ? t("remote.spaStatusRunning")
        : spaEnabled
          ? t("remote.spaStatusEnabledStopped")
          : t("remote.spaStatusStopped");
  const relayStatusText =
    status === null
      ? null
      : !relayRunning
        ? t("remote.relayStatusStopped")
        : !spaEnabled && peerEnabled
          ? t("remote.relayStatusPeerOnly")
          : spaEnabled && peerEnabled
            ? t("remote.relayStatusShared")
            : t("remote.relayStatusRunning");
  useScopedDraft({
    id: "remote-device-name",
    label: t("remote.deviceName"),
    isDirty: () => nameDirty,
    isSaving: () => savingNameRef.current,
    discard: () => { nameEditVersion.current += 1; setNameDraft(null); setNameError(false); },
    save: onSaveName,
  });

  return (
    <div className="settings-section" data-testid="settings-remote-panel">
      <h3>{t("remote.title")}</h3>
      <p className="hint">{t("remote.hint")}</p>

      <div className="form-row">
        <label className="form-row-checkbox">
          <input
            type="checkbox"
            checked={spaEnabled}
            disabled={toggleDisabled}
            onChange={(e) => void onToggle(e.target.checked)}
            data-testid="settings-remote-enabled"
          />
          {t("remote.enabled")}
        </label>
        {/* §6.3 opt-in 隐私明示:中转声明是开关的一部分,必须始终可见 */}
        <p className="hint" data-testid="settings-remote-privacy-notice">
          {t("remote.privacyNotice")}
        </p>
      </div>

      {!loggedIn && (
        <p className="hint" data-testid="settings-remote-login-hint">
          {t("remote.requiresLogin")}
        </p>
      )}
      {loggedIn && paidBlocked && (
        <p className="hint" data-testid="settings-remote-paid-hint">
          {t("remote.requiresSubscription")}
        </p>
      )}

      <p className="hint" data-testid="settings-remote-web-hint">
        {t("remote.webHint")}
      </p>

      <div className="form-row">
        <label htmlFor="settings-remote-device-name">{t("remote.deviceName")}</label>
        <div className="input-with-btn">
          <input
            id="settings-remote-device-name"
            type="text"
            value={nameValue}
            onChange={(e) => {
              nameEditVersion.current += 1;
              setNameDraft(e.target.value);
              setNameError(false);
            }}
            spellCheck={false}
            autoComplete="off"
            data-testid="settings-remote-device-name"
          />
          <button
            type="button"
            className="ghost-btn"
            onClick={() => void onSaveName()}
            disabled={savingName || !nameDirty}
            data-testid="settings-remote-device-name-save"
          >
            {t("remote.deviceNameSave")}
          </button>
        </div>
        {nameError && (
          <p className="hint" data-testid="settings-remote-device-name-error">
            {t("remote.deviceNameInvalid")}
          </p>
        )}
      </div>

      <div className="form-row">
        <label>{t("remote.deviceId")}</label>
        <div>
          {status?.device_id ? (
            <>
              <code data-testid="settings-remote-device-id">{status.device_id}</code>
              <button
                type="button"
                className="ghost-btn ml-8"
                onClick={() => void onCopyDeviceId()}
                data-testid="settings-remote-device-id-copy"
              >
                {copied ? t("remote.deviceIdCopied") : t("remote.deviceIdCopy")}
              </button>
            </>
          ) : (
            <span className="hint" data-testid="settings-remote-device-id-empty">
              {t("remote.deviceIdEmpty")}
            </span>
          )}
        </div>
      </div>

      <p className="hint" data-testid="settings-remote-status">
        {spaStatusText}
      </p>
      {relayStatusText !== null && (
        <p className="hint" data-testid="settings-remote-relay-status">
          {relayStatusText}
        </p>
      )}
      {transport !== null && (
        <p className="hint" data-testid="settings-remote-transport">
          {t("remote.transportLabel", { state: transport })}
        </p>
      )}
      {status?.last_error && (
        <p className="hint" data-testid="settings-remote-last-error">
          {t("remote.lastError", { error: status.last_error })}
        </p>
      )}
      {status !== null && relayRunning && (
        <>
          <p className="hint" data-testid="settings-remote-last-frame">
            {t("remote.lastFrame", { time: relativeTimeText(t, status.last_frame_at) })}
          </p>
          <p className="hint" data-testid="settings-remote-last-inbound">
            {t("remote.lastInbound", { time: relativeTimeText(t, status.last_inbound_at) })}
          </p>
        </>
      )}
    </div>
  );
}
