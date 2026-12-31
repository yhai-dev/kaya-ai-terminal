// 工作投影在可见时有界刷新；计划批准即时失效本地视图，不启动 Chat。
import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { coordinationWorkItemsList } from "../lib/coordination";
import type { WorkItemView, WorkListView } from "../lib/coordinationTypes";
import { CoordinationPlansPanel } from "./CoordinationPlanCard";
import { CoordinationAdoptCard, DeviceWorkReview } from "./CoordinationAdoptCard";
import { CoordinationWorkActions } from "./CoordinationWorkActions";
import { selectThreadWorkContext, selectedThreadWorkContext, subscribeThreadWorkContext, threadWorkContextVersion } from "../lib/coordinationThreadContext";
import { useStore } from "../lib/store";
import { subscribeCoordinationPlans } from "../lib/coordinationPlans";

export function CoordinationWorkDock() {
  const { t } = useTranslation("chat");
  const session = useStore((state) => state.chatSessionId);
  useSyncExternalStore(subscribeThreadWorkContext, threadWorkContextVersion);
  const context = selectedThreadWorkContext(session);
  const [view, setView] = useState<WorkListView | null>(null);
  const [failed, setFailed] = useState(false);
  const [expanded, setExpanded] = useState<string | null>(null);
  const [plansOpen, setPlansOpen] = useState(false);
  const [adopting, setAdopting] = useState<string | null>(null);
  const request = useRef(0);
  const pendingReads = useRef(0);

  const refresh = useCallback(async () => {
    const ticket = ++request.current;
    pendingReads.current += 1;
    try {
      const next = await coordinationWorkItemsList(100);
      if (ticket !== request.current) return;
      setView((current) => {
        if (current && (
          next.authority.writer_epoch < current.authority.writer_epoch ||
          (next.authority.writer_epoch === current.authority.writer_epoch && next.work_revision < current.work_revision)
        )) return current;
        return next;
      });
      setFailed(false);
    } catch {
      if (ticket === request.current) setFailed(true);
    } finally {
      pendingReads.current -= 1;
    }
  }, []);

  useEffect(() => {
    void refresh();
    // 后台调度只更新 Rust/SQLite；只读轮询补齐后台状态，不产生自动对话。
    // 自动刷新最多一个在途请求，手动刷新仍可取代旧请求的展示权。
    const refreshVisible = () => {
      if (document.visibilityState === "visible" && pendingReads.current === 0) void refresh();
    };
    const timer = window.setInterval(refreshVisible, 2000);
    const unsubscribe = subscribeCoordinationPlans(refreshVisible);
    document.addEventListener("visibilitychange", refreshVisible);
    return () => {
      request.current += 1;
      window.clearInterval(timer);
      unsubscribe();
      document.removeEventListener("visibilitychange", refreshVisible);
    };
  }, [refresh]);

  const stateLabel = (item: WorkItemView) => item.lifecycle === "ended"
    ? t(`work.outcome.${item.outcome ?? "dropped"}`)
    : item.device_review
      ? t(item.device_review.claimed ? "work.deviceReview.claimed" : "work.deviceReview.title")
      : t(`work.waiting.${item.waiting_on}`);
  const attentionItems = view?.items.filter((item) => item.waiting_on === "person" || item.attention !== null
    || item.owner_input_state === "failed" || item.owner_input_state === "ambiguous") ?? [];

  return (
    <section className="todo-dock" data-testid="coordination-work-dock" aria-label={t("work.title")}>
      <div className="todo-dock-header">
        <span className="todo-dock-heading">{t("work.title")} · {view?.items.length ?? 0}</span>
        <button className="ghost-btn" onClick={() => setPlansOpen(!plansOpen)} aria-expanded={plansOpen}>{t("coordinationPlan.show")}</button>
        <button className="ghost-btn" onClick={() => void refresh()} aria-label={t("work.refresh")}>
          {t("work.refresh")}
        </button>
      </div>
      {plansOpen && <CoordinationPlansPanel />}
      {context && <p role="status">{t("work.threadScope", { id: context.work_item_id, actions: context.action_scope.join(", ") })}<button className="ghost-btn" onClick={() => selectThreadWorkContext(session, null)}>{t("work.clearThreadScope")}</button></p>}
      {attentionItems.length > 0 && <aside data-testid="work-attention-dock" aria-label={t("work.attentionTitle")}>
        <strong>{t("work.attentionTitle")}</strong>
        {attentionItems.map((item) => <button className="ghost-btn" key={item.work_item_id}
          onClick={() => setExpanded(item.work_item_id)}>{item.goal_summary}</button>)}
      </aside>}
      {failed && <p role="status">{t("work.unavailable")}</p>}
      {view?.items.length === 0 && <p>{t("work.empty")}</p>}
      {view?.items.map((item) => (
        <div className="todo-dock-row" key={item.work_item_id} data-testid={`work-row-${item.work_item_id}`}>
          <div className="todo-dock-main">
            <button className="ghost-btn todo-dock-title" aria-expanded={expanded === item.work_item_id}
              onClick={() => setExpanded(expanded === item.work_item_id ? null : item.work_item_id)}>
              {item.goal_summary}
            </button>
            {!item.device_review && <span className="todo-dock-badge">{stateLabel(item)}</span>}
            {!item.device_review && item.attention && <span className="todo-dock-badge">{t(`work.attention.${item.attention}`)}</span>}
            {item.claim && <span className="todo-dock-badge">{item.claim.occupancy === "held"
              ? t(item.claim.execution_state === "unknown" ? "work.heldUnknown" : "work.held")
              : t("work.released")}</span>}
            {item.assignment?.latest_report && <span className="todo-dock-badge">
              {t(`work.report.${item.assignment.latest_report.source}`)}
            </span>}
          </div>
          {item.device_review && <div role="status" className="todo-dock-badge">{stateLabel(item)}</div>}
          {item.owner_input_state && <div role="status" className="todo-dock-badge">
            {t(`work.ownerInput.${item.owner_input_state}`)}
          </div>}
          {expanded === item.work_item_id && (
            <dl className="work-details">
              <dt>{t("work.identity")}</dt><dd>{item.work_item_id}</dd>
              <dt>{t("work.project")}</dt><dd>{item.project_id ?? t("work.unknown")}</dd>
              <dt>{t("work.mode")}</dt><dd>{t(`work.modes.${item.mode}`)}</dd>
              <dt>{t("work.assignment")}</dt><dd>{item.assignment?.assignment_id ?? t("work.none")}</dd>
              {item.assignment && <>
                <dt>{t("work.agent")}</dt><dd>{item.assignment.agent_instance.agent_id}</dd>
                <dt>{t("work.generation")}</dt><dd>{item.assignment.agent_instance.generation}</dd>
                <dt>{t("work.assignmentState")}</dt><dd>{t(`work.assignmentStates.${item.assignment.state}`)}</dd>
              </>}
              <dt>{t("work.claim")}</dt><dd>{item.claim?.claim_id ?? t("work.none")}</dd>
              <dt>{t("work.revision")}</dt><dd>{item.revision}</dd>
              {item.scheduler_block && <><dt>{t("work.blockedReason")}</dt><dd>{t(`workControl.blocked.${item.scheduler_block.reason_code}`, { defaultValue: t("workControl.blocked.generic") })}</dd></>}
              {item.device_review && <><dt>{t("work.deviceReview.owner")}</dt><dd>{item.owner_device_id}</dd></>}
              {!item.device_review && item.mode === "managed" && item.mandate?.status === "active" && item.outcome !== "stopped"
                && (item.lifecycle === "open" || item.outcome === "completed" || item.outcome === "dropped") && <>
                <dt>{t("work.continueThread")}</dt><dd><button className="ghost-btn" onClick={() => selectThreadWorkContext(session, {
                  work_item_id: item.work_item_id, expected_work_revision: item.revision,
                  project_scope: item.mandate!.project_scope, action_scope: item.mandate!.action_scope,
                })}>{t("work.continueThread")}</button></dd>
              </>}
              {!item.device_review && item.lifecycle === "open" && item.mode === "observed" && item.assignment && item.project_id && <>
                <dt>{t("coordinationAdopt.title")}</dt><dd><button className="ghost-btn" onClick={() => setAdopting(item.work_item_id)}>{t("coordinationAdopt.open")}</button></dd>
              </>}
            </dl>
          )}
          {item.device_review ? expanded === item.work_item_id && (
            <DeviceWorkReview key={`${item.owner_device_id}:${item.revision}:${view.authority.writer_epoch}`}
              item={item} writerEpoch={view.authority.writer_epoch} onChanged={refresh} />
          ) : <>
            {item.lifecycle === "open" && adopting === item.work_item_id && <CoordinationAdoptCard key={`${item.work_item_id}:${item.revision}`} item={item} writerEpoch={view.authority.writer_epoch} onAdopted={() => void refresh()} />}
            {expanded === item.work_item_id && <CoordinationWorkActions item={item} onChanged={refresh} />}
          </>}
        </div>
      ))}
    </section>
  );
}
