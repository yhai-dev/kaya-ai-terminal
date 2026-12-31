// Audit trail recorder — records events to per-session JSONL files.
// Recorder only writes; evaluator (auditEval.ts) only reads. No cross-import.

import { auditAppendEvent as tauriAuditAppendEvent } from "./tauri";
import type { AuditEvent, SystemPromptFingerprint } from "./auditTypes";
import { detectOsFlavor } from "./runShellPolicy";

/** System prompt version — bump when SYSTEM_PROMPT changes. */
export const SYSTEM_PROMPT_VERSION = "v5";

/**
 * Compute a fingerprint of the system prompt text.
 * Only the fingerprint is stored in audit events — the full text is never persisted.
 * To recover the full text, check git history for SYSTEM_PROMPT_VERSION.
 */
export function computeSystemPromptFingerprint(
  text: string,
): SystemPromptFingerprint {
  let hash = 0;
  for (let i = 0; i < text.length; i++) {
    hash = ((hash << 5) - hash + text.charCodeAt(i)) | 0;
  }
  return {
    version: SYSTEM_PROMPT_VERSION,
    lengthBytes: new TextEncoder().encode(text).length,
    hashShort: (hash >>> 0).toString(16).padStart(8, "0"),
    hasTerminalBlock: text.includes("<terminal_recent>"),
  };
}

/** Injectable append function — override for testing. Pass `null` to
 * reset back to the default `tauriAuditAppendEvent` (use this in test
 * `finally` blocks so mock state doesn't leak between tests). */
let _appendFn:
  | ((sessionId: string, event: AuditEvent) => Promise<void>)
  | null = null;

export function setAuditAppendFn(
  fn: ((sessionId: string, event: AuditEvent) => Promise<void>) | null,
) {
  _appendFn = fn;
}

/**
 * Record an audit event. Fire-and-forget via queueMicrotask.
 * Never throws — failures are logged to console.warn only.
 * Does nothing if no chatSessionId is set yet.
 *
 * Routing: 使用 event.sessionId 写入对应 session 的 JSONL 文件 —— 不能
 * 直接读 getState().chatSessionId,因为 runAgent 的 onFinish 是异步回调,
 * 期间用户可能点「新会话」,此时 live sessionId 已变。事件 payload 里的
 * sessionId 是 turn 启动时的 snapshot(由调用方提供),代表这个事件
 * 属于哪个 session。
 */
// Round-91 (Privacy M3): audit 写入失败的 counter。持续失败
// (disk full / permission denied) 时 drops 累积,Settings → Audit
// 可以查看到底掉了多少事件。跟 round-73 的 `persist_drops`
// 同思路:不阻塞前端,只是暴露 metrics。
let auditDropCount = 0;
let auditSkipNoSessionCount = 0;
let auditLastError: string | null = null;

export function getAuditDropStats(): {
  drops: number;
  skippedNoSession: number;
  lastError: string | null;
} {
  return {
    drops: auditDropCount,
    skippedNoSession: auditSkipNoSessionCount,
    lastError: auditLastError,
  };
}

/**
 * Test-only: 重置 audit drop stats。tests 之间不能共享 counter。
 */
export function __resetAuditDropStatsForTests(): void {
  auditDropCount = 0;
  auditSkipNoSessionCount = 0;
  auditLastError = null;
}

export function recordEvent(event: AuditEvent): void {
  // 2026-09-11(M7):给 session-start 打上**录制时**的 OS flavor,回放时
  // 用它而不是宿主 OS —— 否则把 macOS 录的会话拿到 Windows/Linux 回放会
  // 按错误的 allowlist 重判,产生假 decision-mismatch。旧日志无此字段,
  // 回放侧回落宿主(detectOsFlavor)。
  const ev: AuditEvent =
    event.kind === "session-start" && event.osFlavor === undefined
      ? { ...event, osFlavor: detectOsFlavor() }
      : event;
  const sid = ev.sessionId;
  if (!sid) {
    // Round-91 (Privacy M4): 之前 silently drop 缺 sessionId 的
    // 事件,bug 难调试。count + lastError 暴露,让 Settings → Audit
    // 能看到数据缺口。
    auditSkipNoSessionCount++;
    return;
  }
  // 走静态 import(不 dynamic import)—— tauri.ts 已被多处静态依赖,dynamic
  // import 不会把它切到独立 chunk 反而每次都付一个 microtask + 模块解析的开销。
  const fn = _appendFn ?? tauriAuditAppendEvent;
  queueMicrotask(async () => {
    try {
      await fn(sid, ev);
    } catch (e) {
      auditDropCount++;
      auditLastError = e instanceof Error ? e.message : String(e);
      console.warn("[audit] write failed:", auditLastError);
    }
  });
}
