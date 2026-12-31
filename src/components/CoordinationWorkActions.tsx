import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { coordinationWorkArtifactRegister, coordinationWorkReferences, coordinationWorkConfirmComplete, coordinationWorkEvidenceConfirm, coordinationWorkStop, type LegacyAcceptance } from "../lib/coordination";
import type { WorkItemView } from "../lib/coordinationTypes";
import { isWindowsHost } from "../lib/platform";
import { AgentControlRequestButton } from "./AgentControlRequestButton";

export function CoordinationWorkActions({ item, onChanged }: { item: WorkItemView; onChanged: () => Promise<void> }) {
  const { t } = useTranslation("chat");
  const [summary, setSummary] = useState("");
  const [artifactName, setArtifactName] = useState("");
  const [artifactHash, setArtifactHash] = useState("");
  const [artifactKind, setArtifactKind] = useState<LegacyAcceptance["artifacts"][number]["kind"]>("file_set");
  const [artifacts, setArtifacts] = useState<LegacyAcceptance["artifacts"]>([]);
  const [evidenceIds, setEvidenceIds] = useState<string[]>([]);
  const [verified, setVerified] = useState(false);
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const [refsReady, setRefsReady] = useState(false);
  const request = useRef(0);
  const loadRefs = useCallback(async () => {
    const ticket = ++request.current;
    setRefsReady(false);
    const refs = await coordinationWorkReferences(item.work_item_id);
    if (ticket !== request.current) return;
    if (!Array.isArray(refs?.artifacts) || !Array.isArray(refs?.evidence_refs)) throw new Error("invalid_work_refs");
    setArtifacts(refs.artifacts);
    setEvidenceIds(refs.evidence_refs);
    setRefsReady(true);
  }, [item.work_item_id]);
  useEffect(() => {
    let cancelled = false;
    if (item.mode === "managed" && item.lifecycle === "open" && item.mandate) {
      void loadRefs().catch(() => { if (!cancelled) setFailed(true); });
    }
    return () => { cancelled = true; request.current += 1; };
  }, [item.mode, item.lifecycle, item.mandate, item.revision, loadRefs]);
  if (item.mode !== "managed" || item.lifecycle !== "open" || !item.mandate) return null;
  const completionUnverified = Boolean(item.assignment && item.assignment.state !== "ended");
  const revisions = { work_item_id: item.work_item_id, expected_work_revision: item.revision, expected_mandate_revision: item.mandate.revision };
  const run = async (operation: () => Promise<void>) => {
    if (busy) return;
    setBusy(true); setFailed(false);
    try { await operation(); await onChanged(); await loadRefs(); }
    catch { setFailed(true); }
    finally { setBusy(false); }
  };
  return <section className="task-draft-card" data-testid="coordination-work-actions">
    <strong>{t("workActions.title")}</strong>
    {item.scheduler_block && <div role="status">
      <p>{t(`workControl.blocked.${item.scheduler_block.reason_code}`, { defaultValue: t("workControl.blocked.generic") })}</p>
      {item.scheduler_block.reason_code === "authorization_required" && item.scheduler_block.target && (
        item.scheduler_block.target.device_id === item.owner_device_id
          ? <AgentControlRequestButton paneId={item.scheduler_block.target.pane_id} />
          : <p>{t("workControl.remote")}</p>
      )}
    </div>}
    <label>{t("workActions.artifactKind")}<select value={artifactKind} onChange={(event) => setArtifactKind(event.target.value as typeof artifactKind)}>
      {(["commit", "worktree_diff", "file_set", "schema", "test_report", "native_report", "external_ref"] as const).map((kind) => <option key={kind} value={kind}>{kind}</option>)}
    </select></label>
    <label>{t("workActions.artifactName")}<input value={artifactName} maxLength={256} onChange={(event) => setArtifactName(event.target.value)} /></label>
    <label>{t("workActions.artifactHash")}<input value={artifactHash} maxLength={64} onChange={(event) => setArtifactHash(event.target.value)} /></label>
    <button className="ghost-btn" disabled={busy || !artifactName.trim() || !/^[a-f0-9]{64}$/.test(artifactHash)} onClick={() => void run(async () => {
      await coordinationWorkArtifactRegister({ work_item_id: item.work_item_id, expected_work_revision: item.revision, kind: artifactKind, logical_name: artifactName, content_hash: artifactHash, source_assignment: item.assignment?.assignment_id ?? null });
    })}>{t("workActions.registerArtifact")}</button>
    {artifacts.length > 0 && <ul>{artifacts.map((artifact) => <li key={artifact.artifact_id}>{artifact.logical_name} · {artifact.artifact_id}</li>)}</ul>}
    <label>{t("workActions.evidenceSummary")}<textarea value={summary} maxLength={512} onChange={(event) => setSummary(event.target.value)} /></label>
    <button className="ghost-btn" disabled={busy || !summary.trim()} onClick={() => void run(async () => {
      await coordinationWorkEvidenceConfirm({ work_item_id: item.work_item_id, expected_work_revision: item.revision, summary });
    })}>{t("workActions.registerEvidence")}</button>
    {evidenceIds.length > 0 && <p>{evidenceIds.join(", ")}</p>}
    {item.assignment && <p className="hint">{t(isWindowsHost() ? "workActions.exitEvidenceWindows" : "workActions.exitEvidenceRequired")}</p>}
    <label><input type="checkbox" checked={verified} onChange={(event) => setVerified(event.target.checked)} />{t("workActions.verifiedEnd")}</label>
    <button className="primary-btn" disabled={busy || completionUnverified || !refsReady || !verified || !summary.trim()} onClick={() => void run(async () => {
      await coordinationWorkConfirmComplete({ ...revisions, evidence_summary: summary, artifact_refs: artifacts, evidence_refs: evidenceIds });
    })}>{t("workActions.complete")}</button>
    <button className="ghost-btn" disabled={busy} onClick={() => void run(async () => { await coordinationWorkStop(revisions); })}>{t("workActions.stop")}</button>
    {failed && <p role="status">{t("workActions.failed")}</p>}
  </section>;
}
