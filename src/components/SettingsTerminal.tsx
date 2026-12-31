import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useStore } from "../lib/store";
import { SUPPORTED_LOCALES, type Locale } from "../lib/locale";
import {
  ptyHostRetryConnect,
  syncScrollbackPersistence,
  validateShellPath,
  type PtyHostStatusDto,
} from "../lib/tauri";
import {
  getPtyHostStatus,
  refreshPtyHostStatus,
  setPtyHostStatus,
  subscribePtyHostStatus,
} from "../lib/ptyHostState";
import { reconcileHostedTabsAtBoot } from "../lib/ptyHostBoot";
import { refreshRunningAgentStatuses } from "../lib/runningAgents";
import { reconnectShell } from "../lib/reconnect";
import { stopAllHostedTerminals } from "../lib/terminalTabs";
import { askConfirm } from "../lib/confirmDialog";
import { toast } from "../lib/toast";
import { useScopedDraft } from "./AppNavigation";
import { SettingsDetailPage } from "./SettingsDetailPage";

export function SettingsTerminal() {
  const { t } = useTranslation(["settings", "errors"]);
  const shell = useStore((s) => s.shell);
  const alive = useStore((s) => s.shellAlive);
  const locale = useStore((s) => s.locale);
  const scrollback = useStore((s) => s.scrollbackPersistence);
  const [path, setPath] = useState(shell.shell);
  const [savedPath, setSavedPath] = useState(shell.shell);
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  const [reconnecting, setReconnecting] = useState(false);
  const reconnectingRef = useRef(false);
  const [reconnectMsg, setReconnectMsg] = useState<string | null>(null);
  const [hostStatus, setHostStatus] = useState<PtyHostStatusDto>(() => getPtyHostStatus());
  const [retryingHost, setRetryingHost] = useState(false);
  const retryingHostRef = useRef(false);
  const [stoppingAll, setStoppingAll] = useState(false);
  const stoppingAllRef = useRef(false);

  useEffect(() => {
    const unsub = subscribePtyHostStatus(setHostStatus);
    void refreshPtyHostStatus();
    return unsub;
  }, []);

  const save = async (): Promise<boolean> => {
    if (savingRef.current) return false;
    savingRef.current = true;
    setSaving(true);
    try {
      const normalized = path.trim();
      if (normalized && normalized !== useStore.getState().shell.shell) {
        const result = await validateShellPath(normalized).catch(() => null);
        if (!result?.ok) {
          const kinds = { empty: "empty", not_absolute: "notAbsolute", not_found: "notFound",
            not_file: "notFile", not_executable: "notExecutable" } as const;
          const kind = result?.error ? kinds[result.error] ?? "unknown" : "unknown";
          toast.error(t(`shell.pathInvalid.${kind}`, { path: normalized }));
          return false;
        }
      }
      // 只提交路径；在途期间 PTY 更新的 session/cwd 不能被旧表单回写。
      const state = useStore.getState();
      state.setShellConfig({ ...state.shell, shell: normalized });
      setPath(normalized);
      setSavedPath(normalized);
      toast.info(t("navigation.saved"));
      return true;
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  };
  useScopedDraft({
    id: "settings:terminal", label: t("tab.appearance-terminal"),
    isDirty: () => path !== savedPath, isSaving: () => savingRef.current,
    save, discard: () => setPath(savedPath),
  });
  const reconnect = async () => {
    if (reconnectingRef.current || savingRef.current) return;
    reconnectingRef.current = true;
    setReconnecting(true);
    setReconnectMsg(null);
    try {
      const result = await reconnectShell();
      setReconnectMsg(result.ok ? t("errors:reconnect.initiated")
        : t("errors:reconnect.failed", { error: result.error ?? "" }));
    } catch {
      setReconnectMsg(t("errors:reconnect.failed", { error: "" }));
    } finally {
      reconnectingRef.current = false;
      setReconnecting(false);
    }
  };
  const retryHost = async () => {
    if (retryingHostRef.current || stoppingAllRef.current) return;
    retryingHostRef.current = true;
    setRetryingHost(true);
    try {
      const next = await ptyHostRetryConnect();
      setPtyHostStatus(next);
      reconcileHostedTabsAtBoot(next);
      refreshRunningAgentStatuses({ includeEmpty: true });
      if (next.mode === "hosted") {
        toast.info(t("shell.ptyHost.retrySuccess", { count: next.live_sessions }));
      } else {
        toast.error(t("shell.ptyHost.retryStillDegraded"));
      }
    } catch {
      toast.error(t("shell.ptyHost.retryFailed"));
    } finally {
      retryingHostRef.current = false;
      setRetryingHost(false);
    }
  };
  const stopAllBackground = async () => {
    if (stoppingAllRef.current || retryingHostRef.current) return;
    stoppingAllRef.current = true;
    setStoppingAll(true);
    try {
      const freshStatus = await refreshPtyHostStatus();
      const liveCount = freshStatus.mode !== "in_process" ? freshStatus.live_sessions : 0;
      if (liveCount === 0) {
        toast.info(t("shell.ptyHost.stopAllDone", { count: 0 }));
        return;
      }
      const ok = await askConfirm({
        message: t("shell.ptyHost.stopAllConfirm", { count: liveCount }),
        title: "kaya",
        position: "app-center",
      });
      if (!ok) return;
      const stopped = await stopAllHostedTerminals();
      toast.info(t("shell.ptyHost.stopAllDone", { count: stopped }));
    } catch {
      toast.error(t("shell.ptyHost.stopAllFailed"));
    } finally {
      stoppingAllRef.current = false;
      setStoppingAll(false);
    }
  };

  return <SettingsDetailPage title={t("tab.appearance-terminal")} actions={
    <button className="primary-btn" disabled={saving} onClick={() => void save()} data-testid="settings-save">{t("save")}</button>
  }>
    <div className="form-row">
      <label htmlFor="settings-locale">{t("language.title")}</label>
      <select id="settings-locale" data-testid="settings-locale" value={locale ?? "zh-CN"}
        onChange={(event) => useStore.getState().setLocale(event.target.value as Locale)}>
        {SUPPORTED_LOCALES.map((value) => <option key={value} value={value}>{value === "zh-CN" ? "中文 (简体)" : "English"}</option>)}
      </select>
      <span className="hint hint--sub" data-testid="settings-locale-instant">{t("instantEffect")}</span>
    </div>
    <h3>{t("shell.title")}</h3>
    <div className="form-row">
      <label htmlFor="settings-shell-path">{t("shell.path")}</label>
      <input id="settings-shell-path" data-testid="settings-shell-path" value={path} disabled={saving}
        onChange={(event) => setPath(event.target.value)} />
    </div>
    <div className="form-row">
      <label>{t("shell.status")}</label>
      <div className="settings-inline-actions">
        <span className={`status-pill ${alive ? "status-pill--idle" : "status-pill--err"}`} data-testid="settings-shell-status">
          {alive ? t("shell.connected") : t("shell.disconnected")}
        </span>
        <button className="ghost-btn" data-testid="settings-reconnect" onClick={() => void reconnect()} disabled={reconnecting || saving}>
          {reconnecting ? t("reconnect.reconnecting") : t("navigation.reconnectTerminal")}
        </button>
        {reconnectMsg && <span className="hint" role="status" data-testid="settings-reconnect-msg">{reconnectMsg}</span>}
      </div>
    </div>
    <div className="form-row">
      <label className="form-row-checkbox">
        <input type="checkbox" data-testid="settings-scrollback-persistence" checked={scrollback} onChange={(event) => {
          useStore.getState().setScrollbackPersistence(event.target.checked);
          void syncScrollbackPersistence(event.target.checked).catch(() => {});
        }} />
        {t("shell.scrollbackPersistence.label")}
      </label>
      <span className="hint hint--sub" data-testid="settings-scrollback-instant">{t("instantEffect")}</span>
      <p className="hint">{t("shell.scrollbackPersistence.hint")}</p>
    </div>
    {hostStatus.mode !== "in_process" && (
      <>
        <h3>{t("shell.ptyHost.title")}</h3>
        <div className="form-row" data-testid="settings-pty-host-section">
          <label>{t("shell.ptyHost.statusLabel")}</label>
          <div className="settings-inline-actions">
            <span
              className={`status-pill ${hostStatus.mode === "hosted" ? "status-pill--idle" : "status-pill--err"}`}
              data-testid="settings-pty-host-mode"
            >
              {hostStatus.mode === "hosted"
                ? t("shell.ptyHost.modeHosted")
                : t("shell.ptyHost.modeDegraded")}
            </span>
            <span className="hint" data-testid="settings-pty-host-count">
              {t("shell.ptyHost.liveCount", { count: hostStatus.live_sessions })}
            </span>
            {hostStatus.mode === "degraded" && (
              <button
                className="ghost-btn"
                data-testid="settings-pty-host-retry"
                onClick={() => void retryHost()}
                disabled={retryingHost || stoppingAll}
              >
                {retryingHost ? t("shell.ptyHost.retrying") : t("shell.ptyHost.retryConnect")}
              </button>
            )}
            <button
              className="ghost-btn"
              data-testid="settings-pty-host-stop-all"
              onClick={() => void stopAllBackground()}
              disabled={stoppingAll || retryingHost || hostStatus.live_sessions === 0}
            >
              {stoppingAll ? t("shell.ptyHost.stopping") : t("shell.ptyHost.stopAll")}
            </button>
          </div>
          {hostStatus.mode === "degraded" && hostStatus.degraded_reason && (
            <p className="hint" data-testid="settings-pty-host-reason">
              {t("shell.ptyHost.degradedReason", { reason: hostStatus.degraded_reason })}
            </p>
          )}
          {hostStatus.host_count > 1 && (
            <p className="hint" data-testid="settings-pty-host-draining">
              {t("shell.ptyHost.drainingHint", { hosts: hostStatus.host_count })}
            </p>
          )}
          <p className="hint">{t("shell.ptyHost.alwaysOnHint")}</p>
        </div>
      </>
    )}
  </SettingsDetailPage>;
}
