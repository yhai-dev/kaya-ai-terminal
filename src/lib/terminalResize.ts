/** 终端尺寸的唯一提交者：先合并测量，再同尺寸修改显示端和 PTY。
 * 不向活会话注入清屏；IPC 成功前绝不把目标当作确认尺寸。
 */
export interface TerminalSize { cols: number; rows: number }
export function normalizeTerminalSize(size: TerminalSize): TerminalSize | null {
  if (!Number.isFinite(size.cols) || !Number.isFinite(size.rows) || size.cols <= 0 || size.rows <= 0) return null;
  return { cols: Math.min(65535, Math.max(10, Math.floor(size.cols))), rows: Math.min(65535, Math.max(5, Math.floor(size.rows))) };
}
interface Diagnostic {
  action: "queued" | "commit" | "confirmed" | "failed" | "exhausted";
  sessionId: string; generation: number; sequence: number;
  cols: number; rows: number; attempt: number; confirmedCols: number | null; confirmedRows: number | null;
}
interface Options {
  apply: (size: TerminalSize) => void;
  send: (sessionId: string, size: TerminalSize) => Promise<unknown>;
  canCommit: () => boolean;
  onDiagnostic?: (event: Diagnostic) => void;
}
const same = (a: TerminalSize | null, b: TerminalSize | null) => a?.cols === b?.cols && a?.rows === b?.rows;
const RETRIES = [100, 250, 750];
export function createTerminalResizeCoordinator(options: Options) {
  let sessionId: string | null = null;
  let generation = 0, sequence = 0, failures = 0;
  let desired: TerminalSize | null = null, confirmed: TerminalSize | null = null;
  // 失败后 PTY 和显示端都可能已改变，旧 ACK 只能用作历史，不能据此去重。
  let uncertain = false, inFlight = false, disposed = false;
  let lastCommitAt = -Infinity;
  let timer: ReturnType<typeof setTimeout> | null = null;
  const cancelTimer = () => { if (timer !== null) clearTimeout(timer); timer = null; };
  const diagnostic = (action: Diagnostic["action"], sid: string, epoch: number, size: TerminalSize) => {
    try { options.onDiagnostic?.({ action, sessionId: sid, generation: epoch, sequence, ...size, attempt: failures, confirmedCols: confirmed?.cols ?? null, confirmedRows: confirmed?.rows ?? null }); } catch { /* 日志不得阻止投递 */ }
  };
  const needsCommit = () => desired !== null && (uncertain || !same(desired, confirmed));
  function schedule(delay?: number) {
    cancelTimer();
    if (disposed || !sessionId || inFlight || !needsCommit() || !options.canCommit()) return;
    const wait = delay ?? (Date.now() - lastCommitAt < 250 ? 250 : 0);
    if (wait > 0) timer = setTimeout(() => { timer = null; void commit(); }, wait);
    else void commit();
  }
  async function commit() {
    if (disposed || !sessionId || inFlight || !desired || !needsCommit() || !options.canCommit()) return;
    const sid = sessionId, epoch = generation, size = desired;
    inFlight = true; lastCommitAt = Date.now(); sequence++;
    diagnostic("commit", sid, epoch, size);
    let failed = false;
    try {
      options.apply(size);
      await options.send(sid, size);
      if (disposed || epoch !== generation) return;
      confirmed = size; uncertain = false; failures = 0;
      diagnostic("confirmed", sid, epoch, size);
    } catch {
      if (disposed || epoch !== generation) return;
      failed = true; uncertain = true; failures++;
      diagnostic("failed", sid, epoch, size);
    } finally {
      if (!disposed && epoch === generation) {
        inFlight = false;
        if (!failed || !same(desired, size)) { if (failed) failures = 0; schedule(); }
        else if (failures <= RETRIES.length) schedule(RETRIES[failures - 1]);
        else diagnostic("exhausted", sid, epoch, size);
      }
    }
  }
  return {
    bindSession(next: string | null) {
      if (disposed || next === sessionId) return;
      cancelTimer(); generation++; sessionId = next;
      desired = confirmed = null; uncertain = inFlight = false; failures = 0; lastCommitAt = -Infinity;
    },
    request(raw: TerminalSize) {
      const size = normalizeTerminalSize(raw);
      if (disposed || !size || !sessionId) return;
      const changed = !same(desired, size);
      desired = size;
      if (changed && needsCommit()) diagnostic("queued", sessionId, generation, size);
      if (changed || failures > RETRIES.length) failures = 0;
      if (!needsCommit()) { cancelTimer(); return; }
      if (!changed && timer !== null) return;
      schedule();
    },
    dispose() { disposed = true; generation++; cancelTimer(); desired = null; },
  };
}
