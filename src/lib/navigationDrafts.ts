export type ScopedDraft = {
  id: string;
  label: string;
  isDirty(): boolean;
  isSaving(): boolean;
  discard(): void;
  save?: () => Promise<boolean>;
};

export type DraftLeaveChoice = "continue" | "discard" | "save";
export type DraftLeaveState = { id: number; label: string; canSave: boolean };

let current: DraftLeaveState | null = null;
let resolvePending: ((choice: DraftLeaveChoice) => void) | null = null;
let sequence = 0;
const subscribers = new Set<() => void>();
const notify = () => { for (const subscriber of [...subscribers]) subscriber(); };

export const getDraftLeave = () => current;
export function subscribeDraftLeave(subscriber: () => void) {
  subscribers.add(subscriber);
  return () => { subscribers.delete(subscriber); };
}

export function resolveDraftLeave(choice: DraftLeaveChoice) {
  const resolve = resolvePending;
  resolvePending = null;
  current = null;
  resolve?.(choice);
  notify();
}

export async function confirmDraftLeave(
  draft: ScopedDraft,
  isCurrent: () => boolean = () => true,
): Promise<boolean> {
  if (!isCurrent() || draft.isSaving()) return false;
  if (!draft.isDirty()) return true;
  // 导航和对象切换共用一个确认面，不能用后来请求覆盖当前选择。
  if (resolvePending) return false;
  const choice = await new Promise<DraftLeaveChoice>((resolve) => {
    resolvePending = resolve;
    current = { id: ++sequence, label: draft.label, canSave: !!draft.save };
    notify();
  });
  if (!isCurrent() || draft.isSaving() || choice === "continue") return false;
  if (choice === "discard") {
    draft.discard();
    return true;
  }
  if (!draft.save) return false;
  try {
    return await draft.save() && isCurrent();
  } catch {
    // 错误由所属编辑器显示；壳层不得输出可能含凭据的异常正文。
    return false;
  }
}
