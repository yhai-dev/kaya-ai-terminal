import { useEffect, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { outcomeForTurn } from "../lib/agentMainStatus";
import { compoundProviderId } from "../lib/modelLibrary";
import { controlSupervisor, followAgent, useSupervision, type SupervisionDisplayFacts } from "../lib/supervision";
import { useStore } from "../lib/store";
import type { ObservationFeedInstance } from "../lib/agentObservation";
import "./AgentSupervision.css";

function amount(form: FormData, field: string, multiplier = 1) {
  const input = String(form.get(field) ?? "").trim();
  const result = Number(input) * multiplier;
  return /^\d+(\.\d{1,6})?$/.test(input) && Number.isSafeInteger(Math.round(result)) && result >= 1
    ? Math.round(result) : 0;
}

export function AgentSupervision({ instance }: { instance: ObservationFeedInstance }) {
  const { t, i18n } = useTranslation("chat");
  const { instances } = useSupervision();
  const profiles = useStore((state) => state.modelProfiles);
  const activeModelId = useStore((state) => state.activeModelId);
  const supported = useStore((state) =>
    state.codingMode);
  const [expanded, setExpanded] = useState(false);
  const [openedModelId, setOpenedModelId] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const relation = instances.find((relation) => relation.pane_id === instance.pane_id
    && relation.generation === instance.generation);
  const selected = profiles.find((profile) => profile.id === activeModelId && profile.kind === "byok");
  const provider = selected && compoundProviderId(selected.id);
  const scopeModel = selected
    ? selected.name && selected.name !== selected.model
      ? `${selected.name} (${selected.model})`
      : selected.model || selected.name
    : "";

  // 模型切换后必须收起未提交的预算表单并要求重新确认，防止沿用旧模型输入直接授权。
  useEffect(() => {
    if (expanded && openedModelId !== activeModelId) {
      setExpanded(false);
      setError("");
      setOpenedModelId(null);
    }
  }, [activeModelId, expanded, openedModelId]);

  if (!supported || !instance.session_id || !instance.generation || !instance.projection) return null;

  const failure = (value: unknown) => {
    const reason = value instanceof Error ? value.message : String(value);
    setError(reason === "supervision_budget_unavailable" ? "budgetUnavailable" : "failed");
  };
  const submit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!selected || !provider || !instance.generation || !instance.session_id) return;
    const form = new FormData(event.currentTarget);
    const max_tokens = amount(form, "tokens");
    const max_nanousd = amount(form, "cost", 1_000_000_000);
    const input_nanousd_per_token = amount(form, "input_rate", 1000);
    const output_nanousd_per_token = amount(form, "output_rate", 1000);
    if (!max_tokens || !max_nanousd || !input_nanousd_per_token || !output_nanousd_per_token) {
      setError("budgetUnavailable");
      return;
    }
    setBusy(true);
    setError("");
    void followAgent({
      pane_id: instance.pane_id,
      agent_id: instance.agent_id,
      pty_session_id: instance.session_id,
      generation: instance.generation,
      provider_id: provider,
      model_id: selected.model,
      task: String(form.get("task") ?? ""),
      max_tokens, max_nanousd, input_nanousd_per_token, output_nanousd_per_token,
      locale: i18n.language.startsWith("zh") ? "zh-CN" : "en",
    }).then(() => setExpanded(false)).catch(failure).finally(() => setBusy(false));
  };
  const control = (action: "request" | "stop") => {
    if (!relation) return;
    setBusy(true);
    setError("");
    void controlSupervisor(action, relation.id).catch(failure).finally(() => setBusy(false));
  };

  return <section className="agent-supervision" onClick={(event) => event.stopPropagation()}>
    {relation ? <>
      <p role="status">{t(`supervision.status.${relation.status}`)}</p>
      {relation.issue && <p role="status">{t(`supervision.issue.${relation.issue}`)}</p>}
      {relation.status === "active" &&
        <button type="button" disabled={busy} onClick={() => control("request")}>{t("supervision.request")}</button>}
      <button type="button" disabled={busy} onClick={() => control("stop")}>{t("supervision.stop")}</button>
    </> : <>
      <button
        type="button"
        aria-expanded={expanded}
        onClick={() => {
          const next = !expanded;
          setExpanded(next);
          setOpenedModelId(next ? activeModelId : null);
          setError("");
        }}
      >{t("supervision.follow")}</button>
      {expanded && (provider ? <form key={selected?.id ?? activeModelId} onSubmit={submit}>
        <p>{t("supervision.scope", { model: scopeModel })}</p>
        <label>{t("supervision.task")}<textarea name="task" maxLength={1300} rows={2} /></label>
        <label>{t("supervision.tokenLimit")}<input name="tokens" type="number" min="1" step="1" required /></label>
        <label>{t("supervision.costLimit")}<input name="cost" type="number" min="0.001" step="0.001" required /></label>
        <label>{t("supervision.inputRate")}<input name="input_rate" type="number" min="0.001" step="0.001" required /></label>
        <label>{t("supervision.outputRate")}<input name="output_rate" type="number" min="0.001" step="0.001" required /></label>
        <button type="submit" disabled={busy}>{t("supervision.start")}</button>
      </form> : <p>{t("supervision.modelRequired")}</p>)}
    </>}
    {error && <p role="alert">{t(`supervision.${error}`)}</p>}
  </section>;
}

const projectionActivityKeys: Partial<Record<SupervisionDisplayFacts["activity"], string>> = {
  active: "screenActivityState.active",
  idle_candidate: "screenActivityState.idle_candidate",
  conflict: "mainState.conflict",
};

function reportFactsText(facts: SupervisionDisplayFacts, t: TFunction<"chat">): string {
  const activity = facts.conflict ? "conflict" : facts.activity;
  const activityKey = projectionActivityKeys[activity] ?? `activity.${activity}`;
  const labels = [t(`settings:agents.observation.${activityKey}`)];
  const outcome = outcomeForTurn(facts.turn, "unknown");
  if (outcome) labels.push(t(`settings:agents.observation.outcome.${outcome}`));
  const sources = [t("settings:agents.observation.source.screen")];
  if (facts.source === "native_and_screen") {
    sources.unshift(t("settings:agents.observation.source.native_hook"));
  }
  labels.push(t("settings:agents.observation.sourceLabel") + " " + sources.join(" / "));
  const pending = facts.permission[1] + facts.input[1];
  if (pending > 0) labels.push(t("settings:agents.observation.pending", { count: pending }));
  if (facts.background[1] > 0) labels.push(t("supervision.backgroundCount", { count: facts.background[1] }));
  if (facts.background[0] === "partial") labels.push(t("settings:agents.observation.backgroundPartial"));
  labels.push(t("settings:agents.observation.channelHealth", {
    screen: t(`settings:agents.observation.evidenceHealth.${facts.health.screen}`),
    native: t(`settings:agents.observation.evidenceHealth.${facts.health.native_hook}`),
  }));
  return labels.join(" · ");
}

export function SupervisorReports() {
  const { t } = useTranslation("chat");
  const { reports, instances } = useSupervision();
  const detached = instances.filter((relation) => !relation.pane_id && relation.status === "needs_reconcile");
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  if (!reports.length && !detached.length) return null;
  const stopRelation = (id: string) => {
    setBusy(true);
    setFailed(false);
    void controlSupervisor("stop", id).catch(() => setFailed(true)).finally(() => setBusy(false));
  };
  return <section className="supervisor-reports" aria-label={t("supervision.reports")}>
    {detached.map((relation) => <p key={relation.id}>
      {t("supervision.status.needs_reconcile")}{" "}
      <button type="button" disabled={busy} onClick={() => stopRelation(relation.id)}>{t("supervision.stop")}</button>
    </p>)}
    {failed && <p role="alert">{t("supervision.failed")}</p>}
    {reports.map((report, index) => <details key={`${report.instance_ref}:${report.observation_revision}:${report.expires_at_ms}:${index}`}>
      <summary>{t("supervision.reports")}</summary>
      <dl>
        <dt>{t("supervision.facts")}</dt>
        <dd>{report.display_facts ? reportFactsText(report.display_facts, t) : report.facts.join(" · ")}</dd>
        {(["inference", "blocker", "next_step", "user_action"] as const).map((field) =>
          report[field] && <div key={field}><dt>{t(`supervision.${field}`)}</dt><dd>{report[field]}</dd></div>)}
      </dl>
    </details>)}
  </section>;
}
