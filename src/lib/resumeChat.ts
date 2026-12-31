import { invoke } from "@tauri-apps/api/core";
import i18n from "i18next";
import { boundChatSessionId, isResumeFingerprint, useStore, flushPersistedState, type Message } from "./store";
import { selectedThreadWorkContext, selectThreadWorkContext } from "./coordinationThreadContext";
import { activeProfileProviderId } from "./modelLibrary";
import { isBuiltinProvider } from "./builtinProvider";
import { clearRecoveryTicket } from "./turnRecovery";
import { clearPreviousChatSession } from "./newChatSession";
import { subscribeLoginChange } from "./auth";
import { setLastSentImages } from "./lastSentImages";
import { codexModelConfigurationChanged, invalidateChatRuntimeSwitch } from "./codexRuntime";
import { applyUserInputGuard } from "./userInputGuard";
import { showToast } from "./toast";

type SavedChat = {
  conversation_id: string;
  resume_fingerprint: string;
  messages: Array<{id: string; role: "user" | "assistant"; content: string; created_at: number}>;
};

let loading = false;

/** 恢复时只显示宿主核验的正文。原生线程由下一条真实用户输入触发恢复。 */
export async function resumeChat(sessionId: string, startedAt: number): Promise<void> {
  const original = useStore.getState();
  const sameSession = sessionId === original.chatSessionId;
  if (loading || !sessionId || sessionId === boundChatSessionId(original)) return;
  if (original.llmStreaming || original.compactInProgress) {
    showToast("warning", i18n.t("chat:commands.compactBusy"));
    return;
  }
  const builtin = isBuiltinProvider(original.llm.provider);
  const providerId = builtin ? "builtin" : activeProfileProviderId(original);
  const modelId = builtin ? original.builtinChatModel : original.llm.model;
  if (!providerId || original.removedChatModelId === original.activeModelId) {
    showToast("warning", i18n.t("chat:commands.resumeUnavailable"));
    return;
  }
  loading = true;
  let stale = false;
  const unsubscribeLogin = subscribeLoginChange(() => { stale = true; });
  const unsubscribe = useStore.subscribe((next) => {
    if (next.llmStreaming || next.compactInProgress ||
        next.currentConversationId !== original.currentConversationId ||
        next.chatSessionId !== original.chatSessionId || next.chatWorkspace !== original.chatWorkspace ||
        codexModelConfigurationChanged(original, next)) stale = true;
  });
  try {
    const result = await invoke<SavedChat>("codex_open_session", {
      sessionId, providerId, modelId, workspace: original.chatWorkspace,
    });
    if (stale) return;
    if (typeof result?.conversation_id !== "string" || !result.conversation_id.trim() ||
        !isResumeFingerprint(result.resume_fingerprint) || !Array.isArray(result.messages)) throw new Error("session_unavailable");
    const messages: Message[] = result.messages.map((row) => {
      if (!row.id || (row.role !== "user" && row.role !== "assistant") ||
          typeof row.content !== "string" || !Number.isSafeInteger(row.created_at)) throw new Error("invalid_session");
      const text = applyUserInputGuard(row.content, "aggressive");
      return { id: row.id, rustMessageId: row.id, role: row.role, content: text.text, createdAt: row.created_at };
    });
    unsubscribe();
    clearRecoveryTicket();
    if (!sameSession) clearPreviousChatSession(original.chatSessionId);
    else if (selectedThreadWorkContext(sessionId)) selectThreadWorkContext(sessionId, null);
    setLastSentImages(null);
    invalidateChatRuntimeSwitch();
    useStore.setState({
      currentConversationId: result.conversation_id, chatSessionId: sessionId,
      pendingChatThread: {
        chatSessionId: sessionId, conversationId: result.conversation_id, resumeFingerprint: result.resume_fingerprint,
      },
      chatSessionStartedAt: startedAt, messages, agentTarget: null, pendingAgentTargetNote: null,
      pendingHandoffId: null, pendingHandoffSummary: null, lastSentText: null, codexTurnPhase: null,
    });
    flushPersistedState();
    showToast("info", i18n.t("chat:commands.resumeReady"));
  } catch {
    if (!stale) showToast("warning", i18n.t("chat:commands.resumeUnavailable"));
  } finally {
    unsubscribe();
    unsubscribeLogin();
    loading = false;
  }
}
