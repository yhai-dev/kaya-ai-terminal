import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { approveCoordinationPlan, coordinationPlanGet, coordinationPlanList, subscribeCoordinationPlans, coordinationPlansVersion, latestCoordinationPlan } from "../lib/coordinationPlans";
import { coordinationSchedulingAuthority } from "../lib/coordination";
import type { CoordinationPlan, PlanApprovalReceipt } from "../lib/coordinationPlanTypes";

export function CoordinationPlanCard({ plan, currentRevision, writerEpoch, onApproved }: {
  plan: CoordinationPlan;
  currentRevision: number;
  writerEpoch: number;
  onApproved?: (receipt: PlanApprovalReceipt) => void;
}) {
  const { t } = useTranslation("chat");
  useSyncExternalStore(subscribeCoordinationPlans, coordinationPlansVersion);
  const latest = latestCoordinationPlan(plan.plan_id);
  const [busy, setBusy] = useState(false);
  const [approved, setApproved] = useState(plan.status === "approved");
  const [failed, setFailed] = useState(false);
  const ticket = useRef(0);
  useEffect(() => {
    ticket.current += 1;
    setApproved(plan.status === "approved");
    setBusy(false);
    setFailed(false);
    return () => { ticket.current += 1; };
  }, [plan.plan_id, plan.revision, plan.plan_hash, plan.status]);
  const stale = currentRevision !== plan.revision || plan.status === "superseded" || (latest?.revision ?? 0) > plan.revision;
  const approve = async () => {
    if (stale || approved || busy || plan.status !== "draft") return;
    const request = ++ticket.current;
    setBusy(true);
    try {
      const receipt = await approveCoordinationPlan(plan, writerEpoch);
      if (request !== ticket.current) return;
      setApproved(true);
      setFailed(false);
      onApproved?.(receipt);
    } catch {
      if (request === ticket.current) setFailed(true);
    } finally {
      if (request === ticket.current) setBusy(false);
    }
  };
  return (
    <section className="task-draft-card" data-testid={`coordination-plan-${plan.plan_id}-${plan.revision}`}>
      <strong>{t("coordinationPlan.title", { revision: plan.revision })}</strong>
      <ul className="task-draft-list">
        {plan.nodes.map((node) => <li key={node.work_item_id}>
          <strong>{node.goal_summary}</strong> · {node.project_id}
          <p>{node.target?.agent_id ?? t("coordinationPlan.targetPending")} · {node.target_reason}</p>
          {node.target && <p style={{ overflowWrap: "anywhere" }}>
            {t("coordinationPlan.device")}: <span>{node.target.device_id}</span> · {t("coordinationPlan.pane")}: <span>{node.target.pane_id}</span> · {t("coordinationPlan.generation")}: <span>{node.target.generation}</span>
            {node.target.native_session_id && <> · {t("coordinationPlan.nativeSession")}: <span>{node.target.native_session_id}</span></>}
          </p>}
          <p>{t("coordinationPlan.actionsLabel")}: {node.action_scope.map((action, index) => <span key={action}>{index > 0 && " · "}<span>{t(`coordinationPlan.actions.${action}`)}</span></span>)}</p>
          <p>{t("coordinationPlan.acceptance")}: {node.acceptance_criteria.map((criterion) => criterion.summary).join("; ")}</p>
          <p>{t("coordinationPlan.writeScope")}: <span>{node.declared_write_scope.join(", ") || t(node.action_scope.some((action) => action === "edit" || action === "configure") ? "coordinationPlan.scopeUndeclared" : "coordinationPlan.readOnly")}</span></p>
          {node.required_capabilities.length > 0 && <p>{t("coordinationPlan.capabilities")}: {node.required_capabilities.join(", ")}</p>}
          {node.required_resources.length > 0 && <p>{t("coordinationPlan.resources")}: {node.required_resources.join(", ")}</p>}
        </li>)}
      </ul>
      {plan.dependencies.length > 0 && <div>
        <p>{t("coordinationPlan.awaitDependency")}</p>
        <ul>{plan.dependencies.map((dependency) => <li key={dependency.dependency_id}>
          <p>{dependency.upstream_work_item_id} → {dependency.downstream_work_item_id}</p>
          <p>{plan.nodes.find((node) => node.work_item_id === dependency.upstream_work_item_id)?.goal_summary} → {plan.nodes.find((node) => node.work_item_id === dependency.downstream_work_item_id)?.goal_summary}</p>
          <p>{t("coordinationPlan.acceptance")}: <span>{plan.nodes.find((node) => node.work_item_id === dependency.upstream_work_item_id)?.acceptance_criteria.map((criterion) => criterion.summary).join("; ")}</span></p>
          <p>{t("coordinationPlan.artifact")}: {dependency.artifact_selector ? <>
            <span>{t(`coordinationPlan.artifactKinds.${dependency.artifact_selector.kind}`)}</span> · <span>{dependency.artifact_selector.logical_name ?? t("coordinationPlan.anyArtifactName")}</span>
          </> : t("coordinationPlan.noArtifact")}</p>
        </li>)}</ul>
      </div>}
      {stale && <p role="status">{t("coordinationPlan.superseded")}</p>}
      {failed && <p role="status">{t("coordinationPlan.failed")}</p>}
      {approved ? <p role="status">{t("coordinationPlan.approved")}</p> : <button className="primary-btn"
        disabled={stale || busy || plan.status !== "draft"} onClick={() => void approve()}>
        {t("coordinationPlan.approve")}
      </button>}
    </section>
  );
}

// Chat 只持久化工具回包中的计划引用。卡片重新向本机权威读取，不从模型正文恢复权限。
export function CoordinationPlanReference({ output }: { output: string }) {
  const [value, setValue] = useState<{ plan: CoordinationPlan; revision: number; epoch: number } | null>(null);
  useEffect(() => {
    let mounted = true;
    let reference: { plan_id?: unknown; revision?: unknown };
    try { reference = JSON.parse(output) as typeof reference; } catch { return; }
    if (!reference || typeof reference.plan_id !== "string" || reference.plan_id.length > 128 || !Number.isSafeInteger(reference.revision) || (reference.revision as number) <= 0) return;
    void Promise.all([coordinationPlanGet(reference.plan_id, reference.revision as number), coordinationPlanList(100), coordinationSchedulingAuthority()])
      .then(([plan, plans, authority]) => {
        if (!mounted || !plan || authority.authority !== "coordination" || !Array.isArray(plans)) return;
        const revision = Math.max(plan.revision, ...plans.filter((candidate) => candidate.plan_id === plan.plan_id).map((candidate) => candidate.revision));
        setValue({ plan, revision, epoch: authority.writer_epoch });
      }).catch(() => {});
    return () => { mounted = false; };
  }, [output]);
  if (!value) return null;
  return <CoordinationPlanCard plan={value.plan} currentRevision={value.revision} writerEpoch={value.epoch} />;
}

export function CoordinationPlansPanel() {
  const { t } = useTranslation("chat");
  const [value, setValue] = useState<{ plans: CoordinationPlan[]; epoch: number } | null>(null);
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    let mounted = true;
    void Promise.all([coordinationPlanList(100), coordinationSchedulingAuthority()]).then(([plans, authority]) => {
      if (!mounted || !Array.isArray(plans) || authority.authority !== "coordination") return;
      const latest = new Map<string, CoordinationPlan>();
      for (const plan of plans) {
        if ((latest.get(plan.plan_id)?.revision ?? 0) < plan.revision) latest.set(plan.plan_id, plan);
      }
      setValue({ plans: [...latest.values()], epoch: authority.writer_epoch });
    }).catch(() => { if (mounted) setFailed(true); });
    return () => { mounted = false; };
  }, []);
  return <div data-testid="coordination-plans-panel">
    {failed && <p role="status">{t("coordinationPlan.failed")}</p>}
    {value?.plans.length === 0 && <p>{t("coordinationPlan.empty")}</p>}
    {value?.plans.map((plan) => <CoordinationPlanCard key={`${plan.plan_id}:${plan.revision}`} plan={plan} currentRevision={plan.revision} writerEpoch={value.epoch} />)}
  </div>;
}
