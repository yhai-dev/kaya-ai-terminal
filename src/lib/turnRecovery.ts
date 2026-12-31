/** 本机精确恢复身份。owner仅用于归属判等，不是权限凭据。 */
export interface TurnIdentity {
  process_epoch: string;
  runtime_turn_id: string;
  conversation_id: string;
  turn_id: string | null;
  turn_origin: string;
  inline_optimize_attempt_id: string | null;
  chat_session_id: string | null;
  owner_view_id: string | null;
}
export interface RecoveryTicket {
  conversation_id: string;
  chat_session_id: string;
  owner_view_id: string;
  turn_id: string;
  process_epoch?: string;
  runtime_turn_id?: string;
  inline_optimize_attempt_id?: string | null;
}
export type LocalTurnIdentity = Omit<TurnIdentity, "process_epoch" | "runtime_turn_id" | "turn_origin" | "inline_optimize_attempt_id"> & Partial<Pick<TurnIdentity, "process_epoch" | "runtime_turn_id" | "turn_origin" | "inline_optimize_attempt_id">>;
export interface TurnSnapshot {
  identity: TurnIdentity;
  live: boolean;
  current_holder: boolean;
  ui_finished: boolean;
  ui_succeeded?: boolean;
  ui_failed?: boolean;
  watermark: number;
  display_events: Array<Record<string, any>>;
}
export interface LifecycleSnapshot {
  process_epoch: string;
  registry_revision: number;
  watermark: number;
  turns: TurnSnapshot[];
}
export interface TurnRecovery {
  process_epoch: string;
  watermark: number;
  turns: TurnSnapshot[];
  messages: Array<Record<string, any>>;
  messages_terminal?: "succeeded" | "failed" | "incomplete" | null;
  recovery_unavailable: boolean;
}
const OWNER_KEY = "kaya.turn.owner";
const TICKET_KEY = "kaya.turn.ticket";
let fallbackOwner: string | null = null;
export function ownerViewId(): string {
  try {
    const existing = sessionStorage.getItem(OWNER_KEY);
    if (existing) return existing;
    const owner = crypto.randomUUID();
    sessionStorage.setItem(OWNER_KEY, owner);
    return owner;
  } catch { return fallbackOwner ??= crypto.randomUUID(); }
}
export function recoveryTicket(): RecoveryTicket | null {
  try {
    const ticket = JSON.parse(sessionStorage.getItem(TICKET_KEY) ?? "null");
    return ticket && typeof ticket.turn_id === "string" && typeof ticket.conversation_id === "string" && typeof ticket.chat_session_id === "string" && ticket.owner_view_id === ownerViewId() ? ticket : null;
  } catch { return null; }
}
export function saveRecoveryTicket(ticket: RecoveryTicket): void {
  try { sessionStorage.setItem(TICKET_KEY, JSON.stringify(ticket)); } catch { /* 无可用sessionStorage时不猜恢复 */ }
}
export function clearRecoveryTicket(): void {
  const previous = recoveryTicket();
  if (previous?.process_epoch && previous.runtime_turn_id) {
    const args = { process_epoch: previous.process_epoch, runtime_turn_id: previous.runtime_turn_id, owner_view_id: previous.owner_view_id };
    void import("./tauri").then((module) => module.llmTurnDetach(args)).catch(() => {});
  }
  try { sessionStorage.removeItem(TICKET_KEY); } catch { /* no-op */ }
}
