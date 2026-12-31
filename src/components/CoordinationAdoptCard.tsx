import { useState } from "react";
import { useTranslation } from "react-i18next";
import { adoptCoordinationWork } from "../lib/coordinationPlans";
import { proactivityGet } from "../lib/coordinationProactivity";
import { coordinationWorkStop } from "../lib/coordination";
import type { WorkItemView } from "../lib/coordinationTypes";

export function DeviceWorkReview({ item, writerEpoch, onChanged }: {
  item: WorkItemView; writerEpoch: number; onChanged: () => Promise<void>;
}) {
  const { t } = useTranslation("chat");
  const [confirmed, setConfirmed] = useState(false);
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const review = item.device_review;
  if (!review || item.lifecycle !== "open") return null;
  const submit = async () => {
    if (busy || (!review.claimed && !confirmed)) return;
    setBusy(true);
    setFailed(false);
    try {
      if (review.claimed) {
        await coordinationWorkStop({
          work_item_id: item.work_item_id, expected_work_revision: item.revision, expected_mandate_revision: null,
        });
      } else {
        await adoptCoordinationWork({
          work_item_id: item.work_item_id, expected_revision: item.revision, expected_writer_epoch: writerEpoch,
          expected_owner_device_id: item.owner_device_id, confirm_device_review: true,
        });
      }
      await onChanged();
    } catch {
      setFailed(true);
    } finally {
      setBusy(false);
      setConfirmed(false);
    }
  };
  return <section className="task-draft-card">
    <p>{t(`work.deviceReview.${review.delivery}`)}</p>
    <p>{t(review.claimed ? "work.deviceReview.note" : "work.deviceReview.scope")}</p>
    {!review.claimed && <label>
      <input type="checkbox" checked={confirmed} disabled={busy} onChange={(event) => setConfirmed(event.target.checked)} />
      {t("work.deviceReview.check")}
    </label>}
    <button type="button" className={review.claimed ? "ghost-btn" : "primary-btn"}
      disabled={busy || (!review.claimed && !confirmed)} onClick={() => void submit()}>
      {t(review.claimed ? "work.deviceReview.stop" : "work.deviceReview.claim")}
    </button>
    {failed && <p role="status">{t("work.deviceReview.failed")}</p>}
  </section>;
}

export function CoordinationAdoptCard({ item, writerEpoch, onAdopted }: {
  item: WorkItemView; writerEpoch: number; onAdopted: () => void;
}) {
  const { t } = useTranslation("chat");
  const [goal, setGoal] = useState(item.goal_summary);
  const [criteria, setCriteria] = useState("");
  const [resources, setResources] = useState("");
  const [edit, setEdit] = useState(false);
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<"awaiting" | "adopted" | "failed" | null>(null);
  if (!item.assignment || !item.project_id) return null;
  const assignment = item.assignment;
  const adopt = async () => {
    if (busy || !goal.trim() || !criteria.trim()) return;
    setBusy(true);
    try {
      const policy = await proactivityGet();
      const value = await adoptCoordinationWork({
        work_item_id: item.work_item_id, expected_revision: item.revision, expected_writer_epoch: writerEpoch,
        assignment_id: assignment.assignment_id, expected_assignment_revision: assignment.revision,
        expected_claim_revision: item.claim?.revision ?? null, target: assignment.agent_instance,
        goal_summary: goal, acceptance_criteria: [{ kind: "manual", summary: criteria, hash: "" }],
        project_id: item.project_id!, action_scope: edit ? ["read", "edit", "dispatch"] : ["read", "dispatch"],
        resource_scope: resources.split(/[,\n]/).map((value) => value.trim()).filter(Boolean), policy_version: policy.policy_version,
      });
      setResult(value.mode === "observed" ? "awaiting" : "adopted");
      onAdopted();
    } catch { setResult("failed"); }
    finally { setBusy(false); }
  };
  return <form className="task-draft-card" data-testid="coordination-adopt-card" onSubmit={(event) => { event.preventDefault(); void adopt(); }}>
    <strong>{t("coordinationAdopt.title")}</strong>
    <p>{item.project_id} · {assignment.agent_instance.agent_id} · {assignment.agent_instance.generation}</p>
    <label>{t("coordinationAdopt.goal")}<input value={goal} maxLength={512} onChange={(event) => setGoal(event.target.value)} /></label>
    <label>{t("coordinationAdopt.criteria")}<textarea value={criteria} maxLength={512} onChange={(event) => setCriteria(event.target.value)} /></label>
    <label><input type="checkbox" checked={edit} onChange={(event) => setEdit(event.target.checked)} />{t("coordinationAdopt.allowEdit")}</label>
    <label>{t("coordinationAdopt.resources")}<input value={resources} onChange={(event) => setResources(event.target.value)} /></label>
    <button className="primary-btn" disabled={busy || !goal.trim() || !criteria.trim() || result === "awaiting" || result === "adopted"}>{t("coordinationAdopt.confirm")}</button>
    {result && <p role="status">{t(`coordinationAdopt.${result}`)}</p>}
  </form>;
}
