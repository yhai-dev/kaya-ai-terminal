// 2026-09-22(spec 2026-09-22-todolist-decision-chain-design §3):
// 队列感知台账 —— 「目标 agent 在做什么」的连续记录。watcher Busy/Idle
// 事件的 excerpt 在证据新鲜的时刻按 pane 滚动落账;观察回合(Task 6)
// 拿它当判定输入。内存态:不落盘、不进 persist,重启后由观察兜底
// 重建(台账空时派发路径跳过观察直接派发,语义不退化)。

export interface ActivityLedgerEntry {
  ts: number;
  kind: "busy" | "idle";
  excerpt: string;
}

export const LEDGER_MAX_ENTRIES = 20;

const ledger = new Map<string, ActivityLedgerEntry[]>();

export function recordActivity(paneId: string, kind: "busy" | "idle", excerpt: string): void {
  const trimmed = excerpt.trim();
  if (!trimmed) return; // 无信息量不占位
  const arr = ledger.get(paneId) ?? [];
  arr.push({ ts: Date.now(), kind, excerpt: trimmed });
  if (arr.length > LEDGER_MAX_ENTRIES) arr.splice(0, arr.length - LEDGER_MAX_ENTRIES);
  ledger.set(paneId, arr);
}

export function ledgerEntries(paneId: string): readonly ActivityLedgerEntry[] {
  return ledger.get(paneId) ?? [];
}

export function clearPaneLedger(paneId: string): void {
  ledger.delete(paneId);
}

export function __resetActivityLedgerForTests(): void {
  ledger.clear();
}
