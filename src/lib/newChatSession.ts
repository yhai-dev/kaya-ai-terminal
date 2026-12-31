// 新对话动作(2026-08-14):stopAgent(清 in-flight turn 的 currentTurn +
// currentConversationId)再 startNewChatSession(新 audit session id +
// 清 messages + 重置 currentConversationId)。顺序很重要,与 NewSessionButton
// 原内联逻辑一致。顶栏 NewSessionButton 与 AppMenu「新对话」菜单项共用,
// 防逻辑漂移。菜单侧点击即关,不需要按钮的 200ms debounce。
import { stopAgent } from "./llm";
import { flushPersistedState, useStore } from "./store";
import { clearAllAgentActivity } from "./agentActivity";
import { clearCodingModeForNewSession } from "./codingMode";
import { imageAttachmentsCleanup } from "./tauri";

/** 新建和恢复历史共用。只在确认即将离开原会话时调用。 */
export function clearPreviousChatSession(oldChatSessionId: string): void {
  // 2026-10-02 粘贴图片 P2(Task 9):旧会话的临时图片目录
  // (~/.kaya/tmp-images/<chatSessionId>)随会话删除 —— R6「会话结束即
  // 消失」。fire-and-forget,失败只落 console,绝不阻断新会话;
  // boot 的 imageAttachmentsSweep 兜底进程崩溃/直接退出的残留。
  // 必须在 startNewChatSession() 换 id 之前取旧 id。
  if (oldChatSessionId) {
    void imageAttachmentsCleanup(oldChatSessionId).catch((e) =>
      console.warn("[clearPreviousChatSession] image_attachments_cleanup failed", e),
    );
  }
  // Coding 的绑定恢复快照是会话语义,不得带入新会话。
  clearCodingModeForNewSession();
  // 2026-08-28(Minor-3):「最近状态」锚点是会话语义,新会话全清 —— 否则
  // 跨会话残留(旧会话的 agent_exited 等记录会被新会话的绑定前缀引用)。
  // 绑定是全局单目标,全清粒度足够(agentActivity.ts 有注释)。
  clearAllAgentActivity();
}

export function newChatSession(): void {
  stopAgent();
  clearPreviousChatSession(useStore.getState().chatSessionId);
  useStore.getState().startNewChatSession();
  // 新会话 id 立即落盘，避免 500ms 持久化防抖窗口内发消息并 reload 时读到旧 chatSessionId。
  flushPersistedState();
  // Codex 的长期记忆独立于新会话。
}
