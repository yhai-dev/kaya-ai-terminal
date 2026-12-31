// 仅本会话内存中的用户选择；不持久化、不让LLM设置或扩展范围。
export interface ThreadWorkContext {
  work_item_id: string;
  expected_work_revision: number;
  project_scope: string[];
  action_scope: Array<"read" | "edit" | "dispatch" | "configure">;
}
let selection: { session: string; value: ThreadWorkContext } | null = null;
let version = 0;
const listeners = new Set<() => void>();
export function selectThreadWorkContext(session: string, value: ThreadWorkContext | null): void {
  selection = value ? { session, value } : null;
  version += 1;
  for (const listener of listeners) listener();
}
export function selectedThreadWorkContext(session: string): ThreadWorkContext | undefined {
  return selection?.session === session ? selection.value : undefined;
}
export function subscribeThreadWorkContext(listener: () => void): () => void { listeners.add(listener); return () => { listeners.delete(listener); }; }
export function threadWorkContextVersion(): number { return version; }
