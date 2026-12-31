import { create } from "zustand";
import { useStore, type TerminalTab } from "./store";

// 启动票只允许 Agent 命令。用户任务暂存于内存，不能把正文接到 shell 命令上。
type Draft = { text: string; discard: () => void; getSession: () => string };
export const useDrafts = create<Record<string, Draft>>(() => ({}));

export function keepTaskDraft(tab: TerminalTab, text: string) {
  if (!text.trim()) return;
  const id = tab.activePaneId;
  const currentPane = () => useStore.getState().terminal.tabs.find(t => t.id === tab.id)?.panes[id];
  const pane = currentPane();
  if (!pane || pane.status === "dead") return;
  useDrafts.getState()[id]?.discard();
  let session = pane.sessionId;
  const unsubscribe = useStore.subscribe((state, prev) => {
    if (state.terminal.tabs === prev.terminal.tabs) return;
    const next = currentPane();
    if (!next || next.status === "dead" || (session && session !== next.sessionId)) {
      discard();
    } else if (!session) {
      session = next.sessionId;
    }
  });
  function discard() {
    unsubscribe();
    if (useDrafts.getState()[id]?.discard !== discard) return;
    const remaining = { ...useDrafts.getState() };
    delete remaining[id];
    useDrafts.setState(remaining, true);
  }
  useDrafts.setState({ [id]: { text, discard, getSession: () => session } });
}

// EOF precedes the close confirmation. Cancelling that dialog cannot revive the PTY.
export function discardTaskOnEof(paneId: string, sessionId: string) {
  const draft = useDrafts.getState()[paneId];
  if (sessionId && draft?.getSession() === sessionId) draft.discard();
}
