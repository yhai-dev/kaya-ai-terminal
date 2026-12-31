// Agents 侧栏点击联动:切 tab(+ 激活 pane)→ 绑定 Chat → 聚焦输入框。
// 选择 Agent 是本地 UI 动作,不自动发起 LLM 状态汇报。
import { useStore, findPaneById } from "./store";
import { getRunningAgent } from "./runningAgents";
import { bindAgentTarget } from "./chatCommands";
import { isTerminalOnlyAgent } from "./antigravity";

export function activateAgentFromSidebar(paneId: string): void {
  const info = getRunningAgent(paneId);
  if (!info) return;
  const found = findPaneById(useStore.getState().terminal.tabs, paneId);
  if (!found && !info.origin) return;
  const st = useStore.getState();
  if (found && !info.origin) {
    st.setActiveTabId(found.tab.id);
    st.setActivePaneId(found.tab.id, paneId);
  }
  if (isTerminalOnlyAgent(info.agentId)) {
    if (found && !info.origin) {
      if (st.viewMode === "chat-focused") st.setViewMode("split");
      st.setLastActivePane("terminal");
      requestAnimationFrame(() => {
        const { terminal } = useStore.getState();
        if (terminal.activeTabId !== found.tab.id
          || findPaneById(terminal.tabs, paneId)?.tab.activePaneId !== paneId) return;
        document.querySelector<HTMLTextAreaElement>(
          `textarea.terminal-overlay[data-pane-id="${CSS.escape(paneId)}"]`,
        )?.focus({ preventScroll: true });
      });
    }
    return;
  }
  bindAgentTarget({
    tabId: paneId,
    agentId: info.agentId,
    displayName: info.displayName,
    label: info.instanceId,
    ...(info.origin ? { deviceId: info.origin.deviceId, deviceName: info.origin.deviceName, generation: info.generation } : {}),
  });
  requestAnimationFrame(() => {
    document.querySelector<HTMLTextAreaElement>('[data-testid="composer-input"]')?.focus();
  });
}
