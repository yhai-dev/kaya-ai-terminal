import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useTranslation } from "react-i18next";
import { useStore } from "../lib/store";
import { recoveryTicket, type TurnIdentity } from "../lib/turnRecovery";
import "./CodexGitApproval.css";
import "./CodexNativeApproval.css";

type Decision = "accept" | "acceptForSession" | "decline" | "cancel";
type NativeKind = "command_execution_approval" | "file_change_approval" | "permissions_approval" | "user_input" | "mcp_elicitation";
interface NativePrompt { ticket_id: string; conversation_id: string; identity: TurnIdentity; kind: NativeKind; payload: Record<string, unknown>; }
type NativeResponse = { kind: "command_execution" | "file_change"; decision: Decision } | { kind: "permissions"; permissions: Record<string, unknown>; scope: "turn" | "session" } | { kind: "user_input"; answers: Record<string, string[]> } | { kind: "mcp_elicitation"; action: "accept" | "decline" | "cancel"; content?: Record<string, unknown> };
const KNOWN_DECISIONS: readonly Decision[] = ["accept", "acceptForSession", "decline", "cancel"];
const KNOWN_KINDS: readonly NativeKind[] = ["command_execution_approval", "file_change_approval", "permissions_approval", "user_input", "mcp_elicitation"];
const isRecord = (v: unknown): v is Record<string, unknown> => Boolean(v && typeof v === "object" && !Array.isArray(v));
const asStr = (v: unknown): string => (typeof v === "string" ? v : "");
const safePrim = (v: unknown): string => (typeof v === "string" || typeof v === "number" || typeof v === "boolean" ? String(v) : "");
const setOwn = (o: Record<string, unknown>, k: string, v: unknown) => Object.defineProperty(o, k, { value: v, enumerable: true, configurable: true, writable: true });
const isNonBlocking = (p: NativePrompt): boolean => p.kind === "user_input" && p.payload.is_blocking === false;
const CANCEL_BY_KIND: Record<NativeKind, NativeResponse> = { command_execution_approval: { kind: "command_execution", decision: "cancel" }, file_change_approval: { kind: "file_change", decision: "cancel" }, permissions_approval: { kind: "permissions", permissions: {}, scope: "turn" }, user_input: { kind: "user_input", answers: {} }, mcp_elicitation: { kind: "mcp_elicitation", action: "cancel" } };
function owns(prompt: NativePrompt): boolean {
  const id = prompt.identity, ticket = recoveryTicket(), state = useStore.getState();
  return !!ticket && state.llmStreaming && id.turn_origin === "desktop" && !id.inline_optimize_attempt_id
    && state.currentConversationId === id.conversation_id && state.chatSessionId === id.chat_session_id
    && ticket.chat_session_id === id.chat_session_id && ticket.conversation_id === id.conversation_id
    && ticket.owner_view_id === id.owner_view_id && ticket.turn_id === id.turn_id
    && (!ticket.process_epoch || ticket.process_epoch === id.process_epoch)
    && (!ticket.runtime_turn_id || ticket.runtime_turn_id === id.runtime_turn_id);
}
async function sendResponse(prompt: NativePrompt, response: NativeResponse): Promise<boolean> {
  const safe = owns(prompt) ? response : CANCEL_BY_KIND[prompt.kind];
  try { return (await invoke<boolean>("codex_native_respond", { args: { ticket_id: prompt.ticket_id, identity: prompt.identity, response: safe } })) === true; }
  catch { return false; }
}
function arrayItemOptions(spec: Record<string, unknown>): Array<{ value: string; label: string }> {
  const items = isRecord(spec.items) ? spec.items : null;
  if (!items) return [];
  if (Array.isArray(items.enum)) return items.enum.filter((v): v is string => typeof v === "string").map((v) => ({ value: v, label: v }));
  if (Array.isArray(items.anyOf)) return items.anyOf.filter(isRecord).filter((o) => typeof o.const === "string").map((o) => ({ value: o.const as string, label: asStr(o.title) || (o.const as string) }));
  return [];
}
const isSupportedMcpSpec = (spec: Record<string, unknown>): boolean =>
  spec.type === "boolean" || spec.type === "number" || spec.type === "integer" || spec.type === "string"
  || (spec.type === "array" && arrayItemOptions(spec).length > 0);
function initialMcpValues(payload: Record<string, unknown>): { values: Map<string, unknown>; unsupported: boolean } {
  const out = new Map<string, unknown>(), schema = isRecord(payload.requested_schema) ? payload.requested_schema : null;
  const props = schema && isRecord(schema.properties) ? schema.properties : null;
  if (!schema) return { values: out, unsupported: false };
  if (schema.type !== "object" || !props) return { values: out, unsupported: true };
  let unsupported = false;
  for (const [k, raw] of Object.entries(props)) {
    if (!isRecord(raw) || !isSupportedMcpSpec(raw)) { unsupported = true; continue; }
    const d = raw.default;
    if (d === undefined || d === null) continue;
    if (raw.type === "boolean" && typeof d === "boolean") out.set(k, d);
    else if (raw.type === "integer" && typeof d === "number" && Number.isSafeInteger(d)) out.set(k, String(d));
    else if (raw.type === "number" && typeof d === "number" && Number.isFinite(d)) out.set(k, String(d));
    else if (raw.type === "string" && typeof d === "string") out.set(k, d);
    else if (raw.type === "array" && Array.isArray(d) && d.every((v) => typeof v === "string")) out.set(k, [...d]);
    else unsupported = true;
  }
  return { values: out, unsupported };
}
function parseExactSafeInt(raw: unknown): number | null {
  if (typeof raw === "number") return Number.isSafeInteger(raw) ? raw : null;
  if (typeof raw !== "string" || !/^[+-]?\d+$/.test(raw.trim())) return null;
  try { const bi = BigInt(raw.trim()); return bi >= BigInt(Number.MIN_SAFE_INTEGER) && bi <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(bi) : null; }
  catch { return null; }
}
function isValidDate(s: string): boolean {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(s);
  if (!m) return false;
  const y = Number(m[1]), mo = Number(m[2]), d = Number(m[3]), dt = new Date(Date.UTC(y, mo - 1, d));
  return dt.getUTCFullYear() === y && dt.getUTCMonth() === mo - 1 && dt.getUTCDate() === d;
}
function isValidDateTime(s: string): boolean {
  const m = /^(\d{4}-\d{2}-\d{2})[Tt](\d{2}):(\d{2}):(\d{2})(?:\.\d+)?(?:[Zz]|([+-])(\d{2}):(\d{2}))$/.exec(s);
  return !!m && isValidDate(m[1]!) && Number(m[2]) <= 23 && Number(m[3]) <= 59 && Number(m[4]) <= 60 && (!m[6] || (Number(m[6]) <= 23 && Number(m[7]) <= 59));
}
function isValidUri(s: string): boolean { if (/\s/.test(s)) return false; try { return Boolean(new URL(s)); } catch { return false; } }

function buildMcpContent(entries: Array<[string, Record<string, unknown>]>, required: Set<string>, values: Map<string, unknown>): Record<string, unknown> | null {
  const content: Record<string, unknown> = {};
  for (const [key, spec] of entries) {
    if (!isSupportedMcpSpec(spec)) return null;
    const req = required.has(key), raw = values.get(key);
    if (spec.type === "boolean") {
      if (raw === undefined) { if (req) return null; continue; }
      setOwn(content, key, raw === true);
    } else if (spec.type === "number" || spec.type === "integer") {
      if (raw === undefined || raw === "") { if (req) return null; continue; }
      const n = spec.type === "integer" ? parseExactSafeInt(raw) : (typeof raw === "number" || typeof raw === "string" ? Number(raw) : NaN);
      if (n === null || !Number.isFinite(n) || (typeof spec.minimum === "number" && n < spec.minimum) || (typeof spec.maximum === "number" && n > spec.maximum)) return null;
      setOwn(content, key, n);
    } else if (spec.type === "array") {
      const arr = Array.isArray(raw) ? raw.filter((v): v is string => typeof v === "string") : [];
      if (arr.length === 0 && !req && raw === undefined) continue;
      const allowed = new Set(arrayItemOptions(spec).map((o) => o.value));
      if (arr.some((v) => !allowed.has(v)) || (typeof spec.minItems === "number" && arr.length < spec.minItems)
        || (typeof spec.maxItems === "number" && arr.length > spec.maxItems) || (req && arr.length === 0 && typeof spec.minItems !== "number")) return null;
      setOwn(content, key, arr);
    } else {
      const s = safePrim(raw);
      if (!s) { if (req) return null; continue; }
      const enums = Array.isArray(spec.enum) ? spec.enum.filter((v): v is string => typeof v === "string") : null;
      const oneOf = Array.isArray(spec.oneOf) ? spec.oneOf.filter(isRecord).map((o) => asStr(o.const)).filter(Boolean) : null;
      if ((enums && !enums.includes(s)) || (oneOf && !oneOf.includes(s))
        || (typeof spec.minLength === "number" && s.length < spec.minLength) || (typeof spec.maxLength === "number" && s.length > spec.maxLength)
        || (spec.format === "email" && !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(s)) || (spec.format === "uri" && !isValidUri(s))
        || (spec.format === "date" && !isValidDate(s)) || (spec.format === "date-time" && !isValidDateTime(s))) return null;
      setOwn(content, key, s);
    }
  }
  for (const r of required) if (!Object.prototype.hasOwnProperty.call(content, r)) return null;
  return content;
}

export function CodexNativeApproval() {
  const [queue, setQueue] = useState<NativePrompt[]>([]);
  const queueRef = useRef<NativePrompt[]>([]);
  const syncQueue = (next: NativePrompt[]) => { queueRef.current = next; setQueue(next); };
  const finish = async (target: NativePrompt, response: NativeResponse): Promise<boolean> => {
    if (!queueRef.current.some((p) => p.ticket_id === target.ticket_id)) return true;
    const accepted = await sendResponse(target, response);
    if (accepted || !owns(target)) { syncQueue(queueRef.current.filter((p) => p.ticket_id !== target.ticket_id)); return true; }
    return false;
  };
  useEffect(() => {
    let mounted = true;
    const cleanup: Array<() => void> = [];
    const track = (stop: () => void) => { if (mounted) cleanup.push(stop); else stop(); };
    const cancelAll = (pred?: (p: NativePrompt) => boolean) => {
      const drop = pred ? queueRef.current.filter(pred) : [...queueRef.current];
      if (!drop.length) return;
      const ids = new Set(drop.map((p) => p.ticket_id));
      syncQueue(queueRef.current.filter((p) => !ids.has(p.ticket_id)));
      drop.forEach((p) => { void sendResponse(p, CANCEL_BY_KIND[p.kind]); });
    };
    async function subscribe() {
      track(await listen<string>("codex-native-interaction-closed", ({ payload }) => {
        if (mounted && typeof payload === "string" && queueRef.current.some((p) => p.ticket_id === payload))
          syncQueue(queueRef.current.filter((p) => p.ticket_id !== payload));
      }));
      if (!mounted) return;
      track(await listen<NativePrompt>("codex-native-interaction-request", ({ payload }) => {
        if (!mounted || !isRecord(payload) || typeof payload.ticket_id !== "string" || !isRecord(payload.identity)
          || typeof payload.kind !== "string" || !(KNOWN_KINDS as readonly string[]).includes(payload.kind) || !isRecord(payload.payload)) return;
        const p = payload as unknown as NativePrompt;
        if (queueRef.current.some((item) => item.ticket_id === p.ticket_id)) return;
        if (!owns(p)) { void sendResponse(p, CANCEL_BY_KIND[p.kind]); return; }
        syncQueue([...queueRef.current, p]);
      }));
    }
    void subscribe().catch(() => cancelAll());
    track(useStore.subscribe(() => cancelAll((p) => !owns(p))));
    const onPageHide = () => cancelAll();
    window.addEventListener("pagehide", onPageHide);
    return () => { mounted = false; window.removeEventListener("pagehide", onPageHide); cleanup.forEach((s) => s()); cancelAll(); };
  }, []);
  const blocking = queue.find((p) => !isNonBlocking(p)) ?? null, floating = queue.filter(isNonBlocking);
  return (<>
    {blocking && <NativePromptView key={blocking.ticket_id} prompt={blocking} modal onRespond={(r) => finish(blocking, r)} />}
    {floating.length > 0 && <div className="native-approval-tray" data-testid="native-nonblocking-tray">
      {floating.map((item) => <NativePromptView key={item.ticket_id} prompt={item} modal={false} onRespond={(r) => finish(item, r)} />)}
    </div>}
  </>);
}

function NativePromptView({ prompt, modal, onRespond }: { prompt: NativePrompt; modal: boolean; onRespond: (r: NativeResponse) => Promise<boolean> }) {
  const { t } = useTranslation("chat");
  const dialog = useRef<HTMLDialogElement>(null);
  const [permScope, setPermScope] = useState<"turn" | "session">("turn");
  const [answers, setAnswers] = useState<Map<string, string>>(() => new Map());
  const [mcpInit] = useState(() => initialMcpValues(prompt.payload));
  const [formValues, setFormValues] = useState<Map<string, unknown>>(() => mcpInit.values);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => { if (!modal) return; const el = dialog.current!; if (!el.open) el.showModal(); return () => { if (el.open) el.close(); }; }, [modal]);
  const p = prompt.payload, titleId = `native-approval-title-${prompt.ticket_id}`;
  const submitResp = async (r: NativeResponse) => { if (busy) return; setBusy(true); setError(null); const ok = await onRespond(r); setBusy(false); if (!ok) setError(t("codexNative.approval.rejectedError")); };
  const cancel = () => { void submitResp(CANCEL_BY_KIND[prompt.kind]); };
  const row = (label: string, val: string, ltr = false) => val ? <div key={label}><dt>{label}</dt><dd dir={ltr ? "ltr" : undefined}>{val}</dd></div> : null;
  const btn = (testId: string, label: string, primary: boolean, onClick: () => void) =>
    <button key={testId} type="button" disabled={busy} data-testid={testId} className={`confirm-dialog-btn ${primary ? "confirm-dialog-btn--ok" : "confirm-dialog-btn--cancel"}`} onClick={onClick}>{label}</button>;

  const renderBody = () => {
    if (prompt.kind === "command_execution_approval") {
      const raw = Array.isArray(p.available_decisions) ? p.available_decisions : [];
      const allowed = Array.from(new Set(raw.filter((d): d is Decision => typeof d === "string" && (KNOWN_DECISIONS as readonly string[]).includes(d))));
      const buttons: Decision[] = allowed.includes("cancel") ? allowed : [...allowed, "cancel"];
      const net = isRecord(p.network_approval_context) && asStr(p.network_approval_context.host) ? `${asStr(p.network_approval_context.protocol) || "tcp"}://${asStr(p.network_approval_context.host)}` : "";
      return (<><h2 id={titleId}>{t("codexNative.approval.titles.command")}</h2><dl>
        {row(t("codexNative.approval.fields.command"), asStr(p.command), true)}{row(t("codexNative.approval.fields.cwd"), asStr(p.cwd), true)}
        {row(t("codexNative.approval.fields.reason"), asStr(p.reason))}{row(t("codexNative.approval.fields.network"), net, true)}
        {isRecord(p.additional_permissions) && row(t("codexNative.approval.fields.permissions"), JSON.stringify(p.additional_permissions, null, 2), true)}
      </dl><div className="confirm-dialog-actions">
        {buttons.map((dec) => btn(`native-cmd-${dec}`, t(`codexNative.approval.decisions.${dec}`), dec === "accept" || dec === "acceptForSession", () => void submitResp({ kind: "command_execution", decision: dec })))}
      </div></>);
    }
    if (prompt.kind === "file_change_approval") {
      return (<><h2 id={titleId}>{t("codexNative.approval.titles.fileChange")}</h2><dl>
        {row(t("codexNative.approval.fields.grantRoot"), asStr(p.grant_root), true)}{row(t("codexNative.approval.fields.reason"), asStr(p.reason))}
      </dl><div className="confirm-dialog-actions">
        {(["decline", "accept", "acceptForSession"] as const).map((dec) => btn(`native-fc-${dec}`, t(`codexNative.approval.decisions.${dec}`), dec !== "decline", () => void submitResp({ kind: "file_change", decision: dec })))}
      </div></>);
    }
    if (prompt.kind === "permissions_approval") {
      const reqPerms = isRecord(p.permissions) ? p.permissions : {};
      return (<><h2 id={titleId}>{t("codexNative.approval.titles.permissions")}</h2><dl>
        {row(t("codexNative.approval.fields.cwd"), asStr(p.cwd), true)}{row(t("codexNative.approval.fields.reason"), asStr(p.reason))}
        {row(t("codexNative.approval.fields.permissions"), JSON.stringify(reqPerms, null, 2), true)}
      </dl><label className="native-approval-scope">
        <input type="checkbox" disabled={busy} data-testid="native-perm-session-scope" checked={permScope === "session"} onChange={(e) => setPermScope(e.target.checked ? "session" : "turn")} />
        <span>{t("codexNative.approval.scopeSession")}</span>
      </label><div className="confirm-dialog-actions">
        {btn("native-perm-deny", t("codexNative.approval.decisions.decline"), false, () => void submitResp({ kind: "permissions", permissions: {}, scope: "turn" }))}
        {btn("native-perm-accept", t("codexNative.approval.decisions.accept"), true, () => void submitResp({ kind: "permissions", permissions: reqPerms, scope: permScope }))}
      </div></>);
    }
    if (prompt.kind === "user_input") {
      const questions = Array.isArray(p.questions) ? p.questions.filter(isRecord) : [];
      const setAnswer = (qid: string, val: string) => setAnswers((prev) => new Map(prev).set(qid, val));
      const submit = () => {
        const out: Record<string, string[]> = {};
        for (const q of questions) {
          const qid = asStr(q.id), raw = answers.get(qid);
          if (!qid || typeof raw !== "string") continue;
          const val = q.is_secret === true ? raw : raw.trim();
          if (val.length > 0) setOwn(out, qid, [val]);
        }
        void submitResp({ kind: "user_input", answers: out });
      };
      return (<><h2 id={titleId}>{t("codexNative.approval.titles.userInput")}</h2><div className="native-approval-questions">
        {questions.map((q) => {
          const qid = asStr(q.id), opts = Array.isArray(q.options) ? q.options.filter(isRecord) : [], val = answers.get(qid) ?? "";
          return (<div key={qid} className="native-approval-question">
            {asStr(q.header) && <div className="native-approval-qheader">{asStr(q.header)}</div>}<p>{asStr(q.question)}</p>
            {opts.map((opt) => { const label = asStr(opt.label); return (
              <label key={label} className="native-approval-option">
                <input type="radio" disabled={busy} name={`q-${prompt.ticket_id}-${qid}`} checked={val === label} onChange={() => setAnswer(qid, label)} />
                <span><strong>{label}</strong>{asStr(opt.description) ? ` — ${asStr(opt.description)}` : ""}</span>
              </label>); })}
            {(opts.length === 0 || q.is_other === true) && <input type={q.is_secret === true ? "password" : "text"} disabled={busy} className="native-approval-input"
              data-testid={`native-input-${qid}`} value={val} placeholder={t("codexNative.approval.inputPlaceholder")} onChange={(e) => setAnswer(qid, e.target.value)} />}
          </div>);
        })}
      </div><div className="confirm-dialog-actions">
        {btn("native-ui-cancel", t("codexNative.approval.decisions.cancel"), false, cancel)}{btn("native-ui-submit", t("codexNative.approval.submit"), true, submit)}
      </div></>);
    }
    const mode = asStr(p.mode), isFormMode = mode === "form" || mode === "openai/form" || mode === "openaiForm";
    const canAcceptMode = mode === "url" || (isFormMode && !mcpInit.unsupported);
    const schema = isRecord(p.requested_schema) ? p.requested_schema : null;
    const props = schema && isRecord(schema.properties) ? schema.properties : null;
    const entries = props ? Object.entries(props).filter((e): e is [string, Record<string, unknown>] => isRecord(e[1]) && isSupportedMcpSpec(e[1])) : [];
    const required = new Set(schema && Array.isArray(schema.required) ? schema.required.filter((r): r is string => typeof r === "string") : []);
    const setField = (k: string, v: unknown) => setFormValues((prev) => new Map(prev).set(k, v));
    const accept = () => {
      if (!canAcceptMode) { setError(t("codexNative.approval.validationError")); return; }
      if (mode === "url") { void submitResp({ kind: "mcp_elicitation", action: "accept" }); return; }
      const content = schema ? buildMcpContent(entries, required, formValues) : null;
      if (!content) { setError(t("codexNative.approval.validationError")); return; }
      void submitResp({ kind: "mcp_elicitation", action: "accept", content });
    };
    return (<><h2 id={titleId}>{asStr(p.title) || t("codexNative.approval.titles.mcp")}</h2><dl>
      {row(t("codexNative.approval.fields.server"), asStr(p.server_name), true)}{row(t("codexNative.approval.fields.message"), asStr(p.message))}
      {row(t("codexNative.approval.fields.description"), asStr(p.description))}{row("URL", asStr(p.url), true)}
    </dl>{isFormMode && !mcpInit.unsupported && entries.length > 0 && <div className="native-approval-questions">{entries.map(([key, spec]) => {
      const enums = Array.isArray(spec.enum) ? spec.enum.filter((v): v is string => typeof v === "string") : null;
      const oneOf = Array.isArray(spec.oneOf) ? spec.oneOf.filter(isRecord) : null;
      const arrOpts = spec.type === "array" ? arrayItemOptions(spec) : [];
      const cur = formValues.get(key), curArr = Array.isArray(cur) ? cur.filter((v): v is string => typeof v === "string") : [];
      return (<div key={key} className="native-approval-field">
        <span>{asStr(spec.title) || key}{required.has(key) ? " *" : ""}</span>
        {spec.type === "boolean" ? <input type="checkbox" disabled={busy} data-testid={`native-mcp-${key}`} checked={cur === true} onChange={(e) => setField(key, e.target.checked)} />
        : spec.type === "array" ? <div className="native-approval-questions">{arrOpts.map((opt, idx) => (
          <label key={opt.value} className="native-approval-option">
            <input type="checkbox" disabled={busy} data-testid={`native-mcp-${key}-${idx}`} checked={curArr.includes(opt.value)}
              onChange={(e) => setField(key, e.target.checked ? [...curArr, opt.value] : curArr.filter((v) => v !== opt.value))} />
            <span>{opt.label}</span>
          </label>))}</div>
        : enums || oneOf ? <select disabled={busy} className="native-approval-input" data-testid={`native-mcp-${key}`} value={asStr(cur)} onChange={(e) => setField(key, e.target.value)}>
          <option value="">—</option>
          {enums ? enums.map((v) => <option key={v} value={v}>{v}</option>)
            : oneOf!.map((o) => <option key={asStr(o.const)} value={asStr(o.const)}>{asStr(o.title) || asStr(o.const)}</option>)}
        </select>
        : <input type={spec.type === "number" || spec.type === "integer" ? "number" : "text"} disabled={busy} className="native-approval-input"
          data-testid={`native-mcp-${key}`} value={safePrim(cur)} onChange={(e) => setField(key, e.target.value)} />}
      </div>);
    })}</div>}<div className="confirm-dialog-actions">
      {btn("native-mcp-decline", t("codexNative.approval.decisions.decline"), false, () => void submitResp({ kind: "mcp_elicitation", action: "decline" }))}
      {btn("native-mcp-cancel", t("codexNative.approval.decisions.cancel"), false, cancel)}
      {canAcceptMode && btn("native-mcp-accept", t("codexNative.approval.decisions.accept"), true, accept)}
    </div></>);
  };

  const inner = (<><div className="git-direction">{t("codexNative.approval.badge")}</div>
    {error && <strong role="alert" data-testid="native-approval-error">{error}</strong>}{renderBody()}</>);
  return modal
    ? <dialog ref={dialog} className="git-approval native-approval" aria-labelledby={titleId} onCancel={(e) => { e.preventDefault(); cancel(); }}>{inner}</dialog>
    : <section role="region" aria-labelledby={titleId} data-testid={`native-nonblocking-${prompt.ticket_id}`} className="git-approval native-approval native-approval--floating">{inner}</section>;
}
