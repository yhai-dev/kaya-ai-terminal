import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useAuth } from "../lib/auth";
import {
  readSharedMemory,
  clearSharedMemory,
  sharedMemoryErrorKey,
  sharedMemoryLabel,
  type SharedMemoryStatus,
} from "../lib/codexMemory";
import { SettingsDetailPage } from "./SettingsDetailPage";

export function CodexMemory({ preferencesOnly = false }: { preferencesOnly?: boolean }) {
  const account = useAuth((s) => JSON.stringify([s.snapshot?.provider, s.snapshot?.user_id]));
  return <MemoryControls key={account} preferencesOnly={preferencesOnly} />;
}

function MemoryControls({ preferencesOnly }: { preferencesOnly: boolean }) {
  const { t } = useTranslation("settings");
  const [status, setStatus] = useState<SharedMemoryStatus>();
  const [pending, setPending] = useState(false);
  const [confirm, setConfirm] = useState(false);
  const [errorKey, setErrorKey] = useState<ReturnType<typeof sharedMemoryErrorKey>>();
  const ticket = useRef(0);
  const writing = useRef(false);
  const refresh = useCallback(async (change?: () => Promise<void>) => {
    if (writing.current) return;
    const current = ++ticket.current;
    writing.current = true;
    setPending(true);
    setErrorKey(undefined);
    try {
      if (change) await change();
      if (current !== ticket.current) return;
      setConfirm(false);
      const next = await readSharedMemory(!preferencesOnly);
      if (current === ticket.current) setStatus(next);
    } catch (error) {
      if (current === ticket.current) {
        setStatus(undefined);
        setConfirm(false);
        setErrorKey(sharedMemoryErrorKey(error));
      }
    } finally {
      if (current === ticket.current) {
        writing.current = false;
        setPending(false);
      }
    }
  }, [preferencesOnly]);

  useEffect(() => {
    void refresh();
    return () => { ticket.current++; writing.current = false; };
  }, [refresh]);

  const summary = !pending && status && !status.cleanup_pending && !status.read_error
    ? status.live?.summary : null;
  return (
    <SettingsDetailPage title={t("sharedMemory.title")}>
      <div className="form-row" data-testid={preferencesOnly ? "shared-memory-preferences" : "settings-memory-panel"}>
        {status && <strong data-testid="codex-memory-automatic">{t("sharedMemory.automatic")}</strong>}
        <p className="hint">{t("sharedMemory.scope")}</p>
        <p className="hint">{t("sharedMemory.privacy")}</p>
        <p className="hint">{t("sharedMemory.contribution")}</p>
        <p className="hint">{t("sharedMemory.browser")}</p>
        <p className="hint">{t("sharedMemory.files")}</p>
      </div>
      <div className="form-row">
        <div className="codex-memory-actions">
          {!preferencesOnly && <strong>{t("sharedMemory.summary")}</strong>}
          <button data-testid="codex-memory-refresh" className="ghost-btn" disabled={pending || confirm}
            onClick={() => void refresh()}>{t("sharedMemory.refresh")}</button>
        </div>
        <p data-testid="codex-memory-status" className="hint" role={errorKey ? "alert" : "status"}
          data-has-thread={Boolean(!preferencesOnly && !pending && status?.live && !status.cleanup_pending && !status.read_error)}>
          {errorKey ? t(errorKey) : pending ? t("sharedMemory.loading")
            : status && (!preferencesOnly || status.cleanup_pending) && sharedMemoryLabel(status)}
        </p>
        {!preferencesOnly && summary?.trim() && <pre data-testid="codex-memory-summary" className="codex-memory-summary">{summary}</pre>}
      </div>
      {status && <div className="form-row">
        {confirm ? (
          <div role="group" aria-label={t("sharedMemory.clear")}>
            <p>{t("sharedMemory.confirm")}</p>
            <div className="codex-memory-actions">
              <button data-testid="codex-memory-cancel" type="button" disabled={pending} className="ghost-btn"
                onClick={() => setConfirm(false)}>{t("common:cancel")}</button>
              <button data-testid="codex-memory-confirm" type="button" disabled={pending} className="ghost-btn ghost-btn--danger"
                onClick={() => void refresh(clearSharedMemory)}>{t("sharedMemory.confirmAction")}</button>
            </div>
          </div>
        ) : (
          <button data-testid="codex-memory-clear" className="ghost-btn ghost-btn--danger" disabled={pending}
            onClick={() => setConfirm(true)}>{t(status.cleanup_pending ? "sharedMemory.retry" : "sharedMemory.clear")}</button>
        )}
      </div>}
    </SettingsDetailPage>
  );
}
