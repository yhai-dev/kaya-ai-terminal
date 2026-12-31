import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import * as api from "../lib/coordinationProactivity";
import type { ProactivityPolicy } from "../lib/coordinationProactivityTypes";
import { LegacyCutoverControls } from "./LegacyCutoverControls";
import { useOptionalAppNavigation, useScopedDraft } from "./AppNavigation";

export function CoordinationProactivitySettings() {
  const { t } = useTranslation("settings");
  const navigation = useOptionalAppNavigation();
  const [policy, setPolicy] = useState<ProactivityPolicy | null>(null);
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const mounted = useRef(false);
  const pending = useRef(false);
  const request = useRef(0);

  async function refresh() {
    const ticket = ++request.current;
    const next = await api.proactivityGet();
    if (mounted.current && ticket === request.current) setPolicy(next ?? null);
  }
  useEffect(() => {
    mounted.current = true;
    void refresh().catch(() => { if (mounted.current) setFailed(true); });
    return () => { mounted.current = false; request.current += 1; };
  }, []);
  async function act(operation: () => Promise<unknown>) {
    if (pending.current) return;
    pending.current = true;
    setBusy(true);
    setFailed(false);
    try { await operation(); }
    catch { if (mounted.current) setFailed(true); }
    finally { pending.current = false; if (mounted.current) setBusy(false); }
  }
  async function change(patch: Partial<ProactivityPolicy>) {
    if (!policy) return;
    request.current += 1;
    const next = await api.proactivitySet({
      expected_revision: policy.revision,
      mode: patch.mode ?? policy.mode,
      stall_after_ms: patch.stall_after_ms ?? policy.stall_after_ms,
      watchdog_enabled: patch.watchdog_enabled ?? policy.watchdog_enabled,
      watchdog_cooldown_ms: patch.watchdog_cooldown_ms ?? policy.watchdog_cooldown_ms,
    });
    if (mounted.current) setPolicy(next);
  }
  useScopedDraft({
    id: "coordination:policy",
    label: t("tab.coordination"),
    isDirty: () => false,
    isSaving: () => pending.current,
    discard: () => {},
  });
  return <section className="settings-section" aria-label={t("proactivity.title")}>
    <h3>{t("proactivity.title")}</h3>
    {failed && <p role="alert" className="hint">{t("proactivity.failed")}</p>}
    {!policy && <p className="hint">{t("proactivity.unavailable")}</p>}
    {policy && <>
      <p className="hint">{t("proactivity.explanation")}</p>
      <label className="form-row">{t("proactivity.mode")}
        <select value={policy.mode} disabled={busy} onChange={event => void act(() => change({ mode: event.target.value as ProactivityPolicy["mode"] }))}>
          {(["off", "observe", "auto"] as const).map(mode => <option value={mode} key={mode}>{t(`proactivity.modes.${mode}`)}</option>)}
        </select>
      </label>
      <label className="form-row">{t("proactivity.stallMinutes")}
        <input type="number" min={1} max={1440} value={policy.stall_after_ms / 60000} disabled={busy} onChange={event => void act(() => change({ stall_after_ms: Number(event.target.value) * 60000 }))} />
      </label>
    </>}
    <div className="form-row">
      <button type="button" className="ghost-btn" disabled={busy} onClick={() => void act(refresh)}>{t("proactivity.refresh")}</button>
      <button type="button" className="ghost-btn" onClick={() => void navigation?.navigate(
        { kind: "tool", page: "coordination-rules" }, { location: navigation.location },
      )}>{t("navigation.manageRules")}</button>
    </div>
    <LegacyCutoverControls />
  </section>;
}
