import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { usesObservationFeed, localObservationFor, nativeObservationFor, nativeObservationVersion, subscribeNativeObservation } from "../lib/nativeObservationStore";
import { capabilityEvidenceFor, mainStatusForInstance, outcomeForTurn } from "../lib/agentMainStatus";
import { resumeAutomaticContinuation, type ObservationInstance } from "../lib/agentObservation";
import { findPaneById, useStore } from "../lib/store";
import { AgentSupervision } from "./AgentSupervision";

const degraded = (evidence: Record<string, { state: string }> | undefined) =>
  !!evidence && Object.values(evidence).some((entry) => entry.state === "degraded");

export function AgentNativeObservationRow({ paneId, agentId, generation }: { paneId: string; agentId: string; generation?: string }) {
  const {t} = useTranslation("settings");
  useSyncExternalStore(subscribeNativeObservation, nativeObservationVersion);
  const [busy,setBusy]=useState(false);
  const [failed,setFailed]=useState(false);
  const session = useStore((s) => findPaneById(s.terminal.tabs, paneId)?.pane.sessionId);
  const feed = usesObservationFeed();
  const current = feed ? localObservationFor(paneId, session, agentId, generation) : undefined;
  const instance: ObservationInstance | undefined = current ? {
    tab_id: current.pane_id,
    agent_id: current.agent_id,
    generation: current.generation ?? "",
    state_projection_schema: 1,
    state_projection: current.projection ?? undefined,
    automation_scope: current.automation_scope,
    compatibility: current.projection?.compatibility?.state,
  } : nativeObservationFor(paneId,agentId,generation || undefined);
  const instanceKey = `${paneId}:${session ?? ""}:${instance?.generation ?? ""}`;
  const instanceRef = useRef(instanceKey);
  instanceRef.current = instanceKey;
  useEffect(() => {
    setBusy(false);
    setFailed(false);
  }, [instanceKey]);
  if (!instance) return null;
  // 单一主状态：schema=1 投影优先，缺投影才回退旧 native wire，绝不并列两个当前状态。
  const status=mainStatusForInstance(instance);
  if (!status) return null;
  // 缺字段的旧后端保持 unknown；checking 只新增否决，不掩盖既有暂停，也不是主状态。
  const compatibility=instance.compatibility==="stable"||instance.compatibility==="checking"||instance.compatibility==="conflict"?instance.compatibility:"unknown";
  const paused=instance.automation_scope && instance.automation_scope.state!=="open";
  const capabilityEvidence=capabilityEvidenceFor(instance);
  const native=instance.native_observation;
  // 回合结果只作详情（中断 / 失败在投影模式下也必须可见），绝不派生第二个主状态；
  // 投影模式与主状态同一语义时省略，旧 wire 回退沿用原有 outcome 行。
  const outcome = status.projection
    ? outcomeForTurn(status.projection.turn, status.state)
    : native && native.last_turn_observation !== "unknown" ? native.last_turn_observation : undefined;
  return <div className="agents-card-excerpt" data-testid={`native-observation-${paneId}`}>
    {!feed && <span data-testid={`agent-main-state-${paneId}`}>{t(`agents.observation.mainState.${status.state}`)}</span>}
    <p className="hint">{t(`agents.observation.runtimeShort.${compatibility}`)}</p>
    {/* 主状态行已是降级结论时不重复渲染同一文案。 */}
    {status.state!=="degraded" && degraded(capabilityEvidence) && <p className="hint">{t("agents.observation.degradedCapabilities")}</p>}
    {outcome && <p data-testid={`agent-outcome-${paneId}`}>{t(`agents.observation.outcome.${outcome}`)}</p>}
    {paused && <><p>{t(instance.automation_scope?.state==="paused"?"agents.observation.paused":"agents.observation.needsReconcile")}</p><button disabled={busy} onClick={event=>{
      event.stopPropagation();
      const activeKey = instanceKey;
      setBusy(true);setFailed(false);
      void resumeAutomaticContinuation(instance)
        .catch(()=>{if (instanceRef.current===activeKey) setFailed(true);})
        .finally(()=>{if (instanceRef.current===activeKey) setBusy(false);});
    }}>{t("agents.observation.resume")}</button></>}
    {failed && <p role="alert">{t("agents.observation.operationFailed")}</p>}
    {current && <AgentSupervision key={`${current.pane_id}:${current.session_id ?? ""}:${current.generation ?? ""}`} instance={current} />}
  </div>;
}
