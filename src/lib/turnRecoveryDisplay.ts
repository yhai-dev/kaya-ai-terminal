import i18n from "i18next";
import { localizeChatError } from "./agentErrors";
import {
  CODEX_TOOL_BUDGET_EXHAUSTED,
  parseCodexRuntimeErrorCode,
  formatCodexRuntimeError,
} from "./codexRuntime";
import { keychainTransientText } from "./platform";
import { entitlementFriendlyText } from "./entitlementText";
import { confirmChatThread, useStore, type Message, type ToolCall } from "./store";
import type { TurnIdentity, TurnSnapshot } from "./turnRecovery";

// 同一内置模型拒绝终态的回退副作用按 process_epoch + runtime_turn_id 记录。
// 正常事件与多次恢复共用这张表。除身份外还保存被拒绝模型选择的稳定指纹:
// 真实 WebView reload 会重建 JS 模块,内存表会丢,而 sessionStorage 的恢复
// 元数据随该标签页保留;localStorage 写失败又可能让原选择在 reload 后复活,
// 只有当前选择与当时被拒的指纹一致才允许再次清掉它,不误删用户后来选的
// 新模型。记录只存身份 key 与指纹,绝不存凭据、错误正文或原始模型名。
export type ModelRejectionFallbackClaim = "fresh" | "restore-matching-selection" | "none";

const modelRejectionFallbackHandled = new Map<string, string>();
const MODEL_REJECTION_FALLBACK_HANDLED_LIMIT = 128;
const MODEL_REJECTION_FALLBACK_STORAGE_KEY = "kaya.turn.model-rejection-fallback.v1";

interface ModelRejectionFallbackRecord {
  identity: string;
  selection: string;
}

function modelSelectionFingerprint(selection: string): string {
  let hash = 0xcbf29ce484222325n;
  for (let index = 0; index < selection.length; index += 1) {
    hash ^= BigInt(selection.charCodeAt(index));
    hash = BigInt.asUintN(64, hash * 0x100000001b3n);
  }
  return hash.toString(16).padStart(16, "0");
}

function storedModelRejectionFallbacks(): ModelRejectionFallbackRecord[] {
  try {
    const parsed = JSON.parse(sessionStorage.getItem(MODEL_REJECTION_FALLBACK_STORAGE_KEY) ?? "[]");
    if (!Array.isArray(parsed)) return [];
    return parsed.flatMap((value): ModelRejectionFallbackRecord[] => {
      // 迁移旧版只含身份的 string 记录:没有指纹就永不自动清选择。
      if (typeof value === "string") return [{ identity: value, selection: "" }];
      if (value && typeof value.identity === "string" && typeof value.selection === "string") {
        return [{ identity: value.identity, selection: value.selection }];
      }
      return [];
    });
  } catch {
    return [];
  }
}

export function claimModelRejectionFallback(
  identity: TurnIdentity | undefined,
  selectedModel: string,
): ModelRejectionFallbackClaim {
  if (!identity) return "fresh";
  const key = `${identity.process_epoch}\u0000${identity.runtime_turn_id}`;
  const fingerprint = modelSelectionFingerprint(selectedModel);
  const prior = modelRejectionFallbackHandled.get(key) ??
    storedModelRejectionFallbacks().find((record) => record.identity === key)?.selection;
  if (prior !== undefined) {
    return prior === fingerprint ? "restore-matching-selection" : "none";
  }
  modelRejectionFallbackHandled.set(key, fingerprint);
  if (modelRejectionFallbackHandled.size > MODEL_REJECTION_FALLBACK_HANDLED_LIMIT) {
    const oldest = modelRejectionFallbackHandled.keys().next().value;
    if (oldest !== undefined) modelRejectionFallbackHandled.delete(oldest);
  }
  try {
    const stored = storedModelRejectionFallbacks().filter((record) => record.identity !== key);
    stored.push({ identity: key, selection: fingerprint });
    sessionStorage.setItem(
      MODEL_REJECTION_FALLBACK_STORAGE_KEY,
      JSON.stringify(stored.slice(-MODEL_REJECTION_FALLBACK_HANDLED_LIMIT)),
    );
  } catch {
    /* sessionStorage 不可用时仍保留本模块内存去重 */
  }
  return "fresh";
}

export function __resetModelRejectionFallbackForTests(): void {
  modelRejectionFallbackHandled.clear();
  try {
    sessionStorage.removeItem(MODEL_REJECTION_FALLBACK_STORAGE_KEY);
  } catch {
    /* no-op */
  }
}

/** Test-only: 模拟 WebView reload 后 JS 模块内存表重建（sessionStorage 不清）。 */
export function __forgetModelRejectionFallbackMemoryForTests(): void {
  modelRejectionFallbackHandled.clear();
}

/** 只还原显示：不调用listener、grant、queue或audit入口。 */
export function restoreTurnDisplay(
  turn: TurnSnapshot,
  options?: { modelRejectionFallback?: boolean },
): Map<string, string> {
  const finishes: Array<Record<string, any>> = [];
  const messages = new Map<string, Partial<Message> & { role: Message["role"]; content: string }>();
  for (const event of turn.display_events) {
    if (event.kind === "chat_finished") { finishes.push(event); continue; }
    if (event.kind === "assistant_finished") continue;
    const id = event.message_id;
    if (
      typeof id !== "string" ||
      ((event.kind === "tool_call_completed" || event.kind === "tool_call_output_delta") &&
        !messages.has(id))
    ) {
      continue;
    }
    const message = messages.get(id) ?? { role: event.kind === "user_message_committed" ? "user" : "assistant", content: "" };
    messages.set(id, message);
    switch (event.kind) {
      case "user_message_committed": message.content = event.content ?? ""; message.displayContent = event.display_content; message.kind = event.message_kind; break;
      case "text_delta": message.content = event.delta ?? ""; break;
      case "tool_call_started":
        message.toolCalls ??= [];
        message.toolCalls.push({ id: event.tool_call_id, name: event.name, args: event.args, status: "running", startedAt: event.ts });
        break;
      case "tool_call_output_delta": {
        const tool = message.toolCalls?.find((tool) => tool.id === event.tool_call_id);
        if (tool && typeof event.delta === "string" && event.delta.length > 0 && tool.status === "running") {
          const prev = tool.output ?? "";
          if (prev.length < 50_000) {
            const room = 50_000 - prev.length;
            tool.output = prev + (event.delta.length > room ? event.delta.slice(0, room) : event.delta);
            if (event.delta.length > room) tool.outputTruncated = true;
          } else {
            tool.outputTruncated = true;
          }
        }
        break;
      }
      case "tool_call_completed": {
        const tool = message.toolCalls?.find((tool) => tool.id === event.tool_call_id);
        if (tool) Object.assign(tool, { status: event.error ? "error" : "done", output: (event.result?.output || undefined) ?? tool.output ?? event.result?.output, error: typeof event.error === "string" ? event.error : event.error?.message, finishedAt: event.ts });
        break;
      }
    }
  }
  const mapping = new Map<string, string>();
  for (const [rustId, message] of messages) mapping.set(rustId, upsertExactMessage(turn.identity, rustId, turn.watermark, message));
  for (const finish of finishes) restoreFinishBanners(turn, finish, options);
  if (!turn.live || turn.ui_finished) useStore.getState().markPendingToolCallsStopped([...mapping.values()]);
  return mapping;
}

export function restoreAnchoredMessages(identity: TurnIdentity, messages: Array<Record<string, any>>, watermark: number): Map<string, string> {
  const mapping = new Map<string, string>();
  for (const message of messages) {
    if (message.turn_identity?.runtime_turn_id !== identity.runtime_turn_id || message.turn_identity?.process_epoch !== identity.process_epoch) continue;
    if (message.role !== "user" && message.role !== "assistant") continue;
    const toolCalls: ToolCall[] | undefined = message.tool_calls?.map((tool: any) => ({ id: tool.id, name: tool.name, args: tool.args, status: tool.status, output: tool.output, error: tool.error, startedAt: tool.started_at, finishedAt: tool.finished_at, outputTruncated: tool.output_truncated }));
    mapping.set(message.id, upsertExactMessage(identity, message.id, watermark, { role: message.role, content: message.content, toolCalls }));
  }
  useStore.getState().markPendingToolCallsStopped([...mapping.values()]);
  return mapping;
}

function upsertExactMessage(identity: TurnIdentity, rustId: string, seq: number, message: Partial<Message> & { role: Message["role"]; content: string }): string {
  const store = useStore.getState();
  const existing = store.messages.find((candidate) => {
    const anchor = candidate.turnIdentity;
    if (!anchor || anchor.turn_id !== identity.turn_id || anchor.conversation_id !== identity.conversation_id || anchor.chat_session_id !== identity.chat_session_id || anchor.owner_view_id !== identity.owner_view_id) return false;
    if (candidate.rustMessageId) return candidate.rustMessageId === rustId && anchor.process_epoch === identity.process_epoch && anchor.runtime_turn_id === identity.runtime_turn_id;
    // 尚未收到首个commit的乐观user已带本次turn_id，不按文本猜配。
    return candidate.role === "user" && message.role === "user" && !anchor.runtime_turn_id;
  });
  const payload = { ...message, turnIdentity: identity, rustMessageId: rustId, lastEventSeq: seq, ...(identity.inline_optimize_attempt_id ? { hiddenInChat: true } : {}) };
  const id = existing ? existing.id : store.pushMessage(payload);
  if (existing) store.updateMessage(id, payload);
  if (message.role === "user") confirmChatThread(identity);
  return id;
}


function restoreFinishBanners(
  turn: TurnSnapshot,
  event: Record<string, any>,
  options?: { modelRejectionFallback?: boolean },
): void {
  const put = (key: string, content: string, kind: "warning" | "error", action?: "new_session") => {
    const store = useStore.getState();
    const existing = store.messages.find((message) => message.turnEventKey === key && message.turnIdentity?.runtime_turn_id === turn.identity.runtime_turn_id && message.turnIdentity.process_epoch === turn.identity.process_epoch);
    const payload = { role: "system" as const, content, kind, action, turnEventKey: key, turnIdentity: turn.identity, lastEventSeq: turn.watermark, ...(turn.identity.inline_optimize_attempt_id ? { hiddenInChat: true } : {}) };
    if (existing) store.updateMessage(existing.id, payload); else store.pushMessage(payload);
  };
  if (event.error || event.finish_reason === "error") {
    const error = String(event.error ?? "");
    const cleaned = error.replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "").replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, "").replace(/[\r\n]+/g, " ").trim();
    const short = cleaned.length > 200 ? cleaned.slice(0, 199) + "…" : cleaned;
    const warningKeys: Record<string, string> = {
      tool_limit: error === CODEX_TOOL_BUDGET_EXHAUSTED ? "codexToolLimit" : "toolLimit",
      idle_timeout: "idleTimeout",
      handshake_timeout: "handshakeTimeout",
    };
    let kind: "warning" | "error" = warningKeys[event.finish_reason] ? "warning" : "error";
    let content = warningKeys[event.finish_reason] ? i18n.t(`chat:finishBanner.${warningKeys[event.finish_reason]}`) : i18n.t("chat:finishBanner.generic", { error: localizeChatError(short, i18n.t) || i18n.t("chat:finishBanner.noDetail") });
    if (error.includes("登录已过期") || error.includes("session expired")) { content = i18n.t("chat:finishBanner.loginExpired"); kind = "warning"; }
    else {
      const entitlementMatch = error.match(/entitlement:\s*.+$/);
      if (entitlementMatch) { content = entitlementFriendlyText(entitlementMatch[0]); kind = "warning"; }
    }
    if (error.includes("keychain get refresh (transient)")) { content = keychainTransientText(); kind = "warning"; }
    if (error.includes("builtin_model_rejected:")) {
      content = i18n.t(error.includes("model_not_allowed") ? "chat:finishBanner.modelNotAllowed" : "chat:finishBanner.modelUnknown");
      kind = "warning";
      // 正常事件路径会清掉被服务端拒绝的显式选择并强刷目录;恢复路径
      // 必须等价,否则只改横幅文案。只对当前 recovery ticket 的可见
      // 非 inline 回合生效,历史显示快照不得改当前选择。
      if (options?.modelRejectionFallback) {
        const selectedModel = useStore.getState().builtinChatModel;
        const claim = claimModelRejectionFallback(turn.identity, selectedModel);
        if (selectedModel !== "" && claim !== "none") {
          useStore.getState().setBuiltinChatModel("");
          if (claim === "fresh") {
            void import("./chatModels").then(({ useChatModels }) => {
              void useChatModels.getState().refresh(true);
            });
          }
        }
      }
    }
    const codexCode = parseCodexRuntimeErrorCode(error);
    if (codexCode) { content = formatCodexRuntimeError(codexCode, i18n.t); kind = "error"; }
    const action = kind === "error" && error.includes("rejected by upstream") && !error.includes("内容被上游审核拦截") && !error.includes("内置模型额度不足") ? "new_session" : undefined;
    put("finish-error", content, kind, action);
  }
  for (const [index, warning] of (event.warnings ?? []).entries()) put(`finish-warning:${index}`, `⚠️ ${warning}`, "warning");
}
