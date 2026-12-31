import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { agentsObservationCheck, agentsObservationGet, changeAgentObservation, resumeAutomaticContinuation, type ObservationInstance, type ObservationStatus } from "../lib/agentObservation";
import { mainStatusForInstance, capabilityEvidenceFor, outcomeForTurn } from "../lib/agentMainStatus";

const capabilityNames = ["start", "tools", "permission_request", "permission_resolution", "input_request", "interruption", "turn_failure", "turn_end", "stop_candidate", "background", "heartbeat"] as const;

type RuntimeCompatibility = "stable" | "checking" | "conflict" | "unknown";

/** 缺字段的旧后端保持 unknown，不猜 stable。 */
function runtimeOf(instance: ObservationInstance): RuntimeCompatibility {
  const value = instance.compatibility;
  return value === "stable" || value === "checking" || value === "conflict" ? value : "unknown";
}

/** 冲突 > 检查中 > 正常；未知只在没有任何证据时出现。 */
function summarize(values: RuntimeCompatibility[]): RuntimeCompatibility {
  if (values.includes("conflict")) return "conflict";
  if (values.includes("checking")) return "checking";
  if (values.includes("stable")) return "stable";
  return "unknown";
}

function errorCode(error: unknown): string {
  if (typeof error === "string") return error;
  if (error && typeof error === "object" && "message" in error) {
    const message = (error as { message: unknown }).message;
    if (typeof message === "string") return message;
  }
  return "";
}

/** 配置完整性与运行兼容性分开展示；可见时只读刷新，陈旧响应不覆盖新目标。 */
export function AgentObservationPanel({ agentId }: { agentId: string }) {
  const { t, i18n } = useTranslation("settings");
  const [status, setStatus] = useState<ObservationStatus>();
  const [target, setTarget] = useState<{ agentId: string; targetId: string }>();
  const targetId = target?.agentId === agentId ? target?.targetId : undefined;
  const [busy, setBusy] = useState(false);
  /** null = 无失败；"" = 无固定短码的泛化失败。 */
  const [failed, setFailed] = useState<string | null>(null);
  const generation = useRef(0);
  const actionEpoch = useRef(0);
  const inFlight = useRef(false);
  const mutation = useRef(false);
  useEffect(() => {
    const current = ++generation.current;
    setStatus(undefined); setFailed(null); setBusy(false); inFlight.current = false; mutation.current = false;
    let needsDetection = true;
    const refresh = async () => {
      if (inFlight.current || mutation.current || document.visibilityState === "hidden") return;
      inFlight.current = true;
      const epoch = actionEpoch.current;
      try {
        const probe = needsDetection ? agentsObservationCheck : agentsObservationGet;
        needsDetection = false;
        const next = await probe(agentId, targetId);
        if (generation.current === current && actionEpoch.current === epoch && next?.installation?.agent_id === agentId
          && (!targetId || next.installation.target_id === targetId)) { setStatus(next); setFailed(null); }
      } catch (error) { if (generation.current === current && actionEpoch.current === epoch) setFailed(errorCode(error)); }
      finally { if (generation.current === current) inFlight.current = false; }
    };
    void refresh();
    const timer = setInterval(() => void refresh(), 2000);
    document.addEventListener("visibilitychange", refresh);
    return () => { ++generation.current; clearInterval(timer); document.removeEventListener("visibilitychange", refresh); };
  }, [agentId, targetId]);
  const reasonText = (code: string | null | undefined) => {
    if (!code) return undefined;
    const key = `agents.observation.reason.${code}`;
    return i18n.exists(key, { ns: "settings" }) ? t(key) : undefined;
  };
  /** pattern health 的固定原因短码;未收录的码原样显示(闭集、非敏感)。 */
  const patternReasonText = (code: string) => {
    const key = `agents.observation.patternHealth.reason.${code}`;
    return i18n.exists(key, { ns: "settings" }) ? t(key) : code;
  };
  const run = async (action: () => Promise<ObservationStatus | void>) => {
    if (mutation.current) return;
    // User actions supersede an outstanding poll without changing the target generation.
    ++actionEpoch.current;
    mutation.current = true; setBusy(true); setFailed(null);
    const current = generation.current;
    try {
      const next = await action();
      const updated = next ?? await agentsObservationGet(agentId, targetId);
      if (current === generation.current && updated?.installation?.agent_id === agentId
        && (!targetId || updated.installation.target_id === targetId)) setStatus(updated);
    } catch (error) { if (current === generation.current) setFailed(errorCode(error)); }
    finally { if (current === generation.current) { mutation.current = false; setBusy(false); } }
  };
  const installation = status?.installation;
  const compatibility = installation?.compatibility ?? "version_unknown";
  const hasInstallation = !!installation && ["installed", "needs_repair", "conflict"].includes(installation.state);
  const runtime = summarize((status?.instances ?? []).map(runtimeOf));
  // 只有实验接入且安装已完成、通道可用、实例 Stable 才算已连接；
  // 历史 / 非实验目标不能借 stable 实例或 health=observed 冒充已接入。
  const experimental = compatibility === "experimental" && !installation?.historical_target;
  const connected = experimental && installation?.state === "installed" && !!status?.channel_available && runtime === "stable";
  const reason = installation?.reason_code;
  const reasonCopy = experimental && !connected && reason && !["observation_waiting_new_session", "observation_waiting_trust_or_event"].includes(reason)
    ? reasonText(reason) ?? t("agents.observation.repairHint") : undefined;
  // 证据优先；声明支持但尚无证据是 unverified；descriptor 明确不支持是 unsupported；
  // 冷缓存 version_unknown / 非实验 / 历史目标 / 旧后端缺字段保持 unknown，绝不硬编码能力名。
  const capabilityState = (name: string, evidence: Record<string, { state: string }> | undefined) =>
    evidence?.[name]?.state ?? (installation?.capabilities.includes(name)
      ? "unverified"
      : installation?.unsupported_capabilities?.includes(name)
        ? "unsupported"
        : "unknown");
  const capabilityRows = (instance: ObservationInstance) => {
    // 与主状态降级证据同源：实例级证据 > 投影 compatibility > 旧 native。
    const evidence = capabilityEvidenceFor(instance) ?? {};
    return capabilityNames.map((name) => ({ name, state: capabilityState(name, evidence) }));
  };
  const installCapabilityRows = () => capabilityNames.map((name) => ({ name, state: capabilityState(name, undefined) }));
  const checkButton = <button className="ghost-btn" data-testid={`agent-observation-check-${agentId}`} disabled={busy}
    onClick={() => void run(() => agentsObservationCheck(agentId, targetId))}>{t("agents.observation.check")}</button>;
  return <section id={`agent-observation-${agentId}`} className="settings-section" data-testid={`agent-observation-${agentId}`}
    data-compatibility={installation ? (installation.historical_target ? "historical_target" : compatibility) : undefined}
    data-install-state={installation?.state} data-target-id={installation?.target_id}
    data-install-revision={installation?.revision} data-current-version={status?.current_version ?? undefined}
    data-channel-available={status ? String(status.channel_available) : undefined} data-busy={String(busy)}>
    <h3>{t("agents.observation.title")}</h3>
    {failed !== null && <p role="alert" className="hint">{reasonText(failed) ?? t("agents.observation.operationFailed")}</p>}
    {!status || !installation ? <>
      <p className="hint">{t("agents.observation.unknown")}</p>
      <div className="agent-card-actions">{checkButton}</div>
    </> : <>
      {status.post_install_result && <p className="hint">{t(status.post_install_result.success ? "agents.observation.afterInstallEnabled" : "agents.observation.afterInstallFailed")}</p>}
      <p>{t("agents.observation.configIntegrity")} · {installation.historical_target
        ? t("agents.observation.compatibility.historical_target")
        : compatibility !== "experimental" ? t(`agents.observation.compatibility.${compatibility}`) : t("agents.observation.experimental")}</p>
      <p><strong>{t(`agents.observation.install.${installation.state}`)}</strong></p>
      {reasonCopy && <p className="hint">{reasonCopy}</p>}
      {!status.channel_available && <p className="hint">{t("agents.observation.channelUnavailable")}</p>}
      <p className="hint" data-testid={`agent-observation-runtime-${agentId}`}>{t(`agents.observation.runtime.${runtime}`)}</p>
      {connected ? <p className="hint">{t("agents.observation.connected")}</p>
        : experimental && installation.state === "installed" && <p className="hint">{t("agents.observation.awaiting")}</p>}
      {experimental && installation.state !== "installed" && <p className="hint">{t("agents.observation.terminalSource")}</p>}
      {status.instances.map((instance) => instance.automation_scope && instance.automation_scope.state !== "open" &&
        <div className="agent-runtime-warning" key={`${instance.tab_id}:${instance.generation}`}>
          <p>{t(instance.automation_scope.state === "paused" ? "agents.observation.paused" : "agents.observation.needsReconcile")}</p>
          <button disabled={busy} onClick={() => void run(() => resumeAutomaticContinuation(instance))}>{t("agents.observation.resume")}</button>
        </div>)}
      <div className="agent-card-actions">
        {checkButton}
        {installation.state === "not_enabled" && <button data-testid={`agent-observation-enable-${agentId}`} disabled={busy || !installation.can_enable} onClick={() => void run(() => changeAgentObservation("enable", installation))}>{t("agents.observation.enable")}</button>}
        {hasInstallation && <button className="ghost-btn" data-testid={`agent-observation-repair-${agentId}`} disabled={busy || !installation.can_enable} onClick={() => void run(() => changeAgentObservation("repair", installation))}>{t("agents.observation.repair")}</button>}
        {hasInstallation && <button disabled={busy} className="ghost-btn" onClick={() => void run(() => changeAgentObservation("disable", installation))}>{t("agents.observation.disable")}</button>}
      </div>
      <details className="agent-detail-disclosure" data-testid={`agent-observation-details-${agentId}`}>
        <summary>{t("agents.observation.details")}</summary>
        <p className="hint">{t("agents.observation.description")}</p>
        {(status.targets?.length ?? 0) > 1 && <select aria-label={t("agents.observation.configTarget")} disabled={busy}
          value={installation.target_id} onChange={(event) => setTarget({ agentId, targetId: event.target.value })}>
          {status.targets?.map((target) => <option key={target.target_id} value={target.target_id}>{target.config_location}</option>)}
        </select>}
        <p className="hint" data-testid={`agent-observation-config-${agentId}`}>{installation.config_location}</p>
        {(installation.known_good_versions?.length ?? 0) > 0 && <p className="hint">{t("agents.observation.knownGoodVersions", { versions: installation.known_good_versions!.join(t("agents.observation.listSeparator")) })}</p>}
        {/* 安装层事实不依赖实例：没有实例也展示版本与能力矩阵。 */}
        <div data-testid={`agent-observation-install-facts-${agentId}`}>
          <p className="hint">{t("agents.observation.currentVersion", { version: status.current_version || t("agents.observation.versionUnknownShort") })}</p>
          <p className="hint">{t("agents.observation.installedVersion", { version: status.installed_version || t("agents.observation.versionUnknownShort") })}</p>
          {/* 安装层事实不依赖实例：没有任何原生实例（含只有 screen-only 实例）时都展示版本与能力矩阵。 */}
          {!status.instances.some((instance) => instance.native_observation) && <>
            <p className="hint">{t("agents.observation.capabilityMatrix")}</p>
            <ul className="hint" data-testid={`agent-observation-install-capabilities-${agentId}`}>
              {installCapabilityRows().map((row) => <li key={row.name} data-capability={row.name} data-capability-state={row.state}>{t(`agents.observation.capability.${row.name}`)} · {t(`agents.observation.capabilityState.${row.state}`)}</li>)}
            </ul>
          </>}
        </div>
        {status.instances.map((instance) => {
          const mainStatus = mainStatusForInstance(instance);
          const projection = mainStatus?.projection;
          const unresolved = projection
            ? projection.pending.permission.count + projection.pending.input.count
            : instance.native_observation?.pending_requests.filter((request) => request.state !== "resolved").length ?? 0;
          return <div key={`${instance.tab_id}:${instance.generation}`} data-testid={`agent-observation-instance-${instance.tab_id}`}
            data-agent={instance.agent_id} data-generation={instance.generation}
            data-native-health={instance.native_observation?.observation_health ?? "missing"}
            data-native-source={instance.native_observation?.source ?? "none"}
            data-runtime-compatibility={instance.compatibility ?? "unknown"}
            data-automation-scope={instance.automation_scope?.state ?? "none"}>
            <strong>{instance.tab_id}</strong>
            <p className="hint">{t("agents.observation.runtimeCompatibility")} · {t(`agents.observation.runtimeShort.${runtimeOf(instance)}`)}</p>
            {reasonText(instance.compatibility_reason) && <p className="hint" data-testid={`agent-compatibility-reason-${instance.tab_id}`}>{reasonText(instance.compatibility_reason)}</p>}
            {/* 单一主状态：投影优先，缺投影回退旧 wire；绝不并列两个当前状态。 */}
            {mainStatus && <p data-testid={`agent-main-state-${instance.tab_id}`}>{t(`agents.observation.mainState.${mainStatus.state}`)}</p>}
            {mainStatus && projection && (() => {
              // 回合结果详情：中断 / 失败在投影模式下也保持可见，但不另起主状态。
              const outcome = outcomeForTurn(projection.turn, mainStatus.state);
              return outcome ? <p data-testid={`agent-outcome-${instance.tab_id}`}>{t(`agents.observation.outcome.${outcome}`)}</p> : null;
            })()}
            {projection ? <>
              {/* 详情：分别展示原生活动 / 屏幕活动证据、来源、观察时间与通道健康。 */}
              <p className="hint">{t("agents.observation.nativeActivity")} · {projection.activity.native_activity
                ? t(`agents.observation.activity.${projection.activity.native_activity}`)
                : t("agents.observation.unknownShort")}</p>
              <p className="hint">{t("agents.observation.screenActivity")} · {t(`agents.observation.screenActivityState.${projection.activity.screen_activity}`)}</p>
              {projection.activity.source && <p className="hint">{t("agents.observation.sourceLabel")} · {t(`agents.observation.source.${projection.activity.source}`)}
                {projection.activity.confidence && ` · ${t(`agents.observation.confidence.${projection.activity.confidence}`)}`}</p>}
              {projection.activity.observed_at_ms != null && <small>{t("agents.observation.lastEvent")} {new Date(projection.activity.observed_at_ms).toLocaleTimeString()}</small>}
              <p className="hint">{t("agents.observation.channelHealth", {
                screen: t(`agents.observation.evidenceHealth.${projection.channel_health.screen}`),
                native: t(`agents.observation.evidenceHealth.${projection.channel_health.native_hook}`),
              })}</p>
              {/* 读屏正则健康(Task 5):只展示枚举 / 计数 / 尺寸 / 固定原因,
                  不展示屏幕正文,也不把失配写成「版本不支持」。 */}
              {(projection.pattern_health?.length ?? 0) > 0 && <>
                <p className="hint">{t("agents.observation.patternHealth.title")}</p>
                <ul className="hint" data-testid={`agent-pattern-health-${instance.tab_id}`}>
                  {projection.pattern_health!.map((row) => <li key={row.category}>
                    {t(`agents.observation.patternHealth.category.${row.category}`)}
                    {` · ${t(`agents.observation.patternHealth.state.${row.state}`)}`}
                    {` · ${t("agents.observation.patternHealth.size", { rows: row.rows, cols: row.cols })}`}
                    {row.reason_code && ` · ${patternReasonText(row.reason_code)}`}
                  </li>)}
                </ul>
                <p className="hint">{t("agents.observation.patternHealth.diagnosticOnly")}</p>
              </>}
              {unresolved > 0 && <p>{t("agents.observation.pending", { count: unresolved })}</p>}
              {projection.background.completeness === "partial" && <p className="hint">{t("agents.observation.backgroundPartial")}</p>}
              {projection.background.completeness === "unknown" && <p className="hint">{t("agents.observation.backgroundUnknown")}</p>}
            </> : instance.native_observation && <>
              {/* 旧 wire 回退：保留原有原生事实详情，不显示投影专属证据行。 */}
              <p>{t("agents.observation.received")} · {t(`agents.observation.activity.${instance.native_observation.activity}`)} · {t(`agents.observation.health.${instance.native_observation.observation_health}`)}</p>
              <p>{t(`agents.observation.outcome.${instance.native_observation.last_turn_observation}`)}</p>
              {instance.native_observation.observed_at_ms != null && <small>{t("agents.observation.lastEvent")} {new Date(instance.native_observation.observed_at_ms).toLocaleTimeString()}</small>}
              {unresolved > 0 && <p>{t("agents.observation.pending", { count: unresolved })}</p>}
              {instance.native_observation.background_completeness === "partial" && <p className="hint">{t("agents.observation.backgroundPartial")}</p>}
              {instance.native_observation.background_completeness === "unknown" && <p className="hint">{t("agents.observation.backgroundUnknown")}</p>}
            </>}
            <p className="hint">{t("agents.observation.capabilityMatrix")}</p>
            <ul className="hint" data-testid={`agent-observation-capabilities-${agentId}-${instance.generation}`}>
              {capabilityRows(instance).map((row) => <li key={row.name} data-capability={row.name} data-capability-state={row.state}>{t(`agents.observation.capability.${row.name}`)} · {t(`agents.observation.capabilityState.${row.state}`)}</li>)}
            </ul>
          </div>;
        })}
        {status.unbound_events > 0 && <p className="hint">{t("agents.observation.unbound", { count: status.unbound_events })}</p>}
        {((status.compatibility_rejected_events ?? 0) > 0 || (status.capability_rejected_events ?? 0) > 0) && <p className="hint">{t("agents.observation.rejectedEvents", { compatibility: status.compatibility_rejected_events ?? 0, capability: status.capability_rejected_events ?? 0 })}</p>}
      </details>
    </>}
  </section>;
}
