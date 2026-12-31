import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useTranslation } from "react-i18next";
import { useStore } from "../lib/store";
import { recoveryTicket, type TurnIdentity } from "../lib/turnRecovery";
import "./CodexGitApproval.css";

interface Prompt {
  id: string;
  request: {
    identity: TurnIdentity;
    directory: string;
    endpoint: string;
    write: boolean;
    operation: { action: string } & Record<string, string | number>;
    source_oid?: string | null;
    tracking_oid?: string | null;
    checkout?: { reference: string; oid: string | null };
  };
}

function owns({ request: { identity: id } }: Prompt) {
  const ticket = recoveryTicket();
  const state = useStore.getState();
  return !!ticket && state.llmStreaming && id.turn_origin === "desktop" && !id.inline_optimize_attempt_id
    && state.currentConversationId === id.conversation_id && state.chatSessionId === id.chat_session_id
    && ticket.chat_session_id === id.chat_session_id && ticket.conversation_id === id.conversation_id
    && ticket.owner_view_id === id.owner_view_id && ticket.turn_id === id.turn_id
    && (!ticket.process_epoch || ticket.process_epoch === id.process_epoch)
    && (!ticket.runtime_turn_id || ticket.runtime_turn_id === id.runtime_turn_id);
}

/** 决定只携带票号和回合身份。操作参数始终取宿主保留的原件。 */
function decide(prompt: Prompt, allow: boolean) {
  void invoke("codex_git_decide", {
    id: prompt.id, identity: prompt.request.identity, allow: allow && owns(prompt),
  }).catch(() => { /* 未送达时宿主按期拒绝，禁止重发授权。 */ });
}

export function CodexGitApproval() {
  const [prompt, setPrompt] = useState<Prompt | null>(null);
  const active = useRef<Prompt | null>(null);
  function finish(target: Prompt, allow: boolean) {
    if (active.current !== target) return;
    active.current = null;
    setPrompt(null);
    decide(target, allow);
  }
  useEffect(() => {
    let mounted = true;
    const cleanup: Array<() => void> = [];
    function track(stop: () => void) {
      if (mounted) cleanup.push(stop);
      else stop();
    }
    function expire() {
      if (active.current) finish(active.current, false);
    }
    async function subscribe() {
      track(await listen<string>("codex-git-closed", ({ payload }) => {
        if (mounted && active.current?.id === payload) {
          active.current = null;
          setPrompt(null);
        }
      }));
      if (!mounted) return;
      track(await listen<Prompt>("codex-git-request", ({ payload }) => {
        if (!mounted || !payload?.id || !payload.request?.identity || active.current?.id === payload.id) return;
        if (active.current || !owns(payload)) {
          decide(payload, false);
          return;
        }
        active.current = payload;
        setPrompt(payload);
      }));
    }
    void subscribe().catch(expire);
    track(useStore.subscribe(() => {
      if (active.current && !owns(active.current)) expire();
    }));
    window.addEventListener("pagehide", expire);
    return () => {
      mounted = false;
      window.removeEventListener("pagehide", expire);
      cleanup.forEach((stop) => stop());
      expire();
    };
  }, []);
  return prompt ? <RemoteDialog key={prompt.id} request={prompt.request} onDecision={(allow) => finish(prompt, allow)} /> : null;
}

function RemoteDialog({ request, onDecision }: { request: Prompt["request"]; onDecision: (allow: boolean) => void }) {
  const { t } = useTranslation("chat");
  const dialog = useRef<HTMLDialogElement>(null);
  const { operation: op, source_oid, tracking_oid, write } = request;
  const dangerous = !!op.force_with_lease || op.action.startsWith("delete_");
  useEffect(() => {
    const el = dialog.current!;
    el.showModal();
    return () => el.close();
  }, []);
  const rows: Array<[string, string | number]> = [
    ["endpoint", request.endpoint], ["directory", request.directory],
    ...Object.entries(op).filter(([key]) => key !== "url" && key !== "action"),
  ];
  if (request.checkout) {
    rows.push(["checkout", request.checkout.reference], ["checkoutOid", request.checkout.oid ?? t("gitApproval.unborn")]);
  }
  if (source_oid) {
    rows.push(["range", tracking_oid ? `${tracking_oid}..${source_oid}` : source_oid]);
  } else if (tracking_oid) rows.push(["tracking", tracking_oid]);
  return (
    <dialog ref={dialog} className="git-approval" aria-labelledby="git-approval-title"
      onCancel={(event) => { event.preventDefault(); onDecision(false); }}>
      <div className={write ? "git-direction write" : "git-direction"}>{t(write ? "gitApproval.write" : "gitApproval.read")}</div>
      <h2 id="git-approval-title">{t(`gitApproval.actions.${op.action}`)}</h2>
      {dangerous && <strong role="alert">{t(op.force_with_lease ? "gitApproval.force" : "gitApproval.deletion")}</strong>}
      <dl>
        {rows.map(([key, value]) => <div key={key}><dt>{t(`gitApproval.fields.${key}`)}</dt><dd dir="ltr">{value}</dd></div>)}
      </dl>
      {source_oid && <p>{t(tracking_oid ? "gitApproval.rangeNote" : "gitApproval.unknownRange")}</p>}
      <p>{t("gitApproval.once")}</p>
      <div className="confirm-dialog-actions">
        <button className="confirm-dialog-btn confirm-dialog-btn--cancel" onClick={() => onDecision(false)}>
          {t("gitApproval.deny")}
        </button>
        <button className="confirm-dialog-btn confirm-dialog-btn--ok" onClick={() => onDecision(true)}>
          {t(write ? "gitApproval.approveWrite" : "gitApproval.approveRead")}
        </button>
      </div>
    </dialog>
  );
}
