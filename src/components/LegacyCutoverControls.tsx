import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  coordinationCutoverAbort,
  coordinationCutoverBegin,
  coordinationCutoverComplete,
  coordinationCutoverImport,
  coordinationCutoverReconcile,
  coordinationCutoverStatus,
  type CutoverStatus,
} from "../lib/coordination";
import { legacySchedulingBusy } from "../lib/handoffDispatch";
import { buildLegacyMigrationBatch, MAX_LEGACY_MIGRATION_RECORDS } from "../lib/legacyMigration";
import { freezeLegacySchedulingWriter, LEGACY_WRITER_GATE_VERSION } from "../lib/legacySchedulingGate";
import { useStore } from "../lib/store";
import { useScopedDraft } from "./AppNavigation";

/** 用户显式切换任务写权威；挂载、刷新与恢复页面均只读。 */
export function LegacyCutoverControls() {
  const { t } = useTranslation("settings");
  const [status, setStatus] = useState<CutoverStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const streaming = useStore((state) => state.llmStreaming);
  const mounted = useRef(false);
  const actionBusy = useRef(false);
  const request = useRef(0);
  useScopedDraft({
    id: "coordination:migration",
    label: t("coordinationQueue.title"),
    isDirty: () => false,
    isSaving: () => actionBusy.current,
    discard: () => {},
  });

  const readStatus = useCallback(async () => {
    const ticket = ++request.current;
    try {
      const value = await coordinationCutoverStatus();
      if (!value?.snapshot || !Number.isSafeInteger(value.snapshot.writer_epoch)) throw new Error("invalid_status");
      if (mounted.current && ticket === request.current) setStatus((current) => {
        if (current && current.snapshot.writer_epoch > value.snapshot.writer_epoch) return current;
        if (current?.snapshot.writer_epoch === value.snapshot.writer_epoch && current.snapshot.authority === "coordination" && value.snapshot.authority === "migrating") return current;
        return value;
      });
      return value;
    } catch (error) {
      if (mounted.current && ticket === request.current) { setFailed(true); }
      throw error;
    }
  }, []);

  useEffect(() => {
    mounted.current = true;
    void readStatus().catch(() => {});
    return () => { mounted.current = false; request.current += 1; };
  }, [readStatus]);

  async function changeAuthority(abort: boolean) {
    if (!status || actionBusy.current) return;
    if (useStore.getState().llmStreaming || legacySchedulingBusy()) {
      setFailed(true);
      return;
    }
    actionBusy.current = true;
    request.current += 1;
    setBusy(true);
    setFailed(false);
    // 先冻结本地旧写者，后 begin；迟到的旧 authority IPC 不得改变快照。
    const unfreeze = freezeLegacySchedulingWriter();
    try {
      if (abort) {
        const result = await coordinationCutoverAbort(status.snapshot.writer_epoch);
        if (mounted.current) setStatus(result);
      } else {
        let current = status;
        if (current.snapshot.authority === "legacy") {
          current = await coordinationCutoverBegin({
            expected_writer_epoch: current.snapshot.writer_epoch,
            legacy_gate_version: LEGACY_WRITER_GATE_VERSION,
          });
          if (mounted.current) setStatus(current);
        }
        if (current.snapshot.authority !== "migrating" || current.direction !== "forward") throw new Error("invalid_cutover");
        const todos = [...useStore.getState().todoList].sort((a, b) => a.id.localeCompare(b.id));
        for (let offset = 0; offset < todos.length || offset === 0; offset += MAX_LEGACY_MIGRATION_RECORDS) {
          const batch = await buildLegacyMigrationBatch(todos.slice(offset, offset + MAX_LEGACY_MIGRATION_RECORDS));
          const imported = await coordinationCutoverImport({ expected_writer_epoch: current.snapshot.writer_epoch, batch });
          current = imported.status;
          if (mounted.current) setStatus(current);
        }
        if ((current.reconciliation_required?.length ?? 0) > 0) return;
        const result = await coordinationCutoverComplete(current.snapshot.writer_epoch);
        if (mounted.current) setStatus(result);
      }
    } catch {
      // begin / import 回执丢失也只读重查；不自动 abort、不重派旧任务。
      await readStatus().catch(() => {});
      if (mounted.current) setFailed(true);
    } finally {
      unfreeze();
      actionBusy.current = false;
      if (mounted.current) setBusy(false);
    }
  }

  async function reconcileLegacy(work: { work_item_id: string; work_revision: number }, evidenceSummary: string) {
    if (!status || actionBusy.current || useStore.getState().llmStreaming || legacySchedulingBusy()) return;
    actionBusy.current = true;
    request.current += 1;
    setBusy(true);
    setFailed(false);
    try {
      const result = await coordinationCutoverReconcile({
        expected_writer_epoch: status.snapshot.writer_epoch,
        work_item_id: work.work_item_id,
        expected_work_revision: work.work_revision,
        evidence_summary: evidenceSummary,
        confirmed_execution_ended: true,
      });
      if (mounted.current) setStatus(result);
    } catch {
      await readStatus().catch(() => {});
      if (mounted.current) setFailed(true);
    } finally {
      actionBusy.current = false;
      if (mounted.current) setBusy(false);
    }
  }

  const authority = status?.snapshot.authority;
  const forward = authority === "migrating" && status?.direction === "forward";
  return (
    <section className="agent-tune" aria-label={t("coordinationQueue.title")}>
      <h3>{t("coordinationQueue.title")}</h3>
      <p className="hint">{t(`coordinationQueue.state.${authority ?? "loading"}`)}</p>
      {authority === "legacy" && <p className="hint">{t("coordinationQueue.explanation")}</p>}
      {streaming && <p className="hint">{t("coordinationQueue.waitForChat")}</p>}
      {failed && <p role="alert" className="hint">{t("coordinationQueue.failed")}</p>}
      {forward && status?.reconciliation_required?.map((work) => (
        <LegacyReconciliationCard key={`${work.work_item_id}:${work.work_revision}`} work={work}
          disabled={busy || streaming} onConfirm={(summary) => void reconcileLegacy(work, summary)} />
      ))}
      <div className="form-row">
        {(authority === "legacy" || forward) && (
          <button type="button" disabled={busy || streaming || (status?.reconciliation_required?.length ?? 0) > 0} onClick={() => void changeAuthority(false)}>
            {t(forward ? "coordinationQueue.resume" : "coordinationQueue.start")}
          </button>
        )}
        {forward && !status?.coordination_writes && (
          <button type="button" className="ghost-btn" disabled={busy || streaming} onClick={() => void changeAuthority(true)}>
            {t("coordinationQueue.abort")}
          </button>
        )}
        <button type="button" className="ghost-btn" disabled={busy} onClick={() => {
          setFailed(false);
          void readStatus().catch(() => {});
        }}>{t("coordinationQueue.refresh")}</button>
      </div>
    </section>
  );
}


function LegacyReconciliationCard({ work, disabled, onConfirm }: {
  work: { work_item_id: string; goal_summary: string };
  disabled: boolean;
  onConfirm: (summary: string) => void;
}) {
  const { t } = useTranslation("settings");
  const [summary, setSummary] = useState("");
  const [confirmed, setConfirmed] = useState(false);
  useScopedDraft({
    id: `coordination:reconcile:${work.work_item_id}`,
    label: t("coordinationQueue.reconcileSummary"),
    isDirty: () => summary !== "" || confirmed,
    isSaving: () => false,
    discard: () => { setSummary(""); setConfirmed(false); },
  });
  return <section className="task-draft-card" data-testid="legacy-reconciliation">
    <strong>{work.goal_summary}</strong>
    <p>{t("coordinationQueue.reconcileHint")}</p>
    <label>{t("coordinationQueue.reconcileSummary")}<textarea value={summary} maxLength={512} disabled={disabled} onChange={(event) => setSummary(event.target.value)} /></label>
    <label><input type="checkbox" checked={confirmed} disabled={disabled} onChange={(event) => setConfirmed(event.target.checked)} />{t("coordinationQueue.reconcileEnded")}</label>
    <button type="button" disabled={disabled || !confirmed || !summary.trim()} onClick={() => onConfirm(summary)}>{t("coordinationQueue.reconcile")}</button>
  </section>;
}
