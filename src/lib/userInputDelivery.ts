import { Channel, invoke } from "@tauri-apps/api/core";
import type { AgentLaunchIdentity, AgyQueryIdentity, PasteChunk } from "./tauri";
import {
  WRITE_DOMAIN_BUSY_CODE,
  WRITE_DOMAIN_BUSY_ISOLATED_CODE,
  WRITE_DOMAIN_BUSY_RETRY_CODE,
} from "./writeDomainCodes";

const STORAGE = "kaya.pty.input-sequences.v1";
const LIMIT = 128;
const MAX = 18446744073709551615n;
const fallback = new Map<string, string>();
const recoveryHints = new Map<string, string>();
// 写域忙错误码的单一来源(零依赖叶子);此处只做别名与再导出,保持
// 既有调用方 API 不变。
const BUSY = WRITE_DOMAIN_BUSY_CODE;

/**
 * 写域忙的两种恢复路径(2026-11-16,#187)。
 *
 * Rust 的 `UserInputResult` 在既有 `write_domain_busy` 码之外给出**可选**
 * `quarantine` 位:**回包时该域的隔离态** —— `false` = 未隔离(已确认前台
 * 换实例的干净拒绝:零写入、可直接重试);`true` = 处于隔离态(后续输入
 * 会被拒绝,需要独立人工 Ctrl+C)。
 *
 * 拒绝值仍是**字符串**(错误码不变,`writeFailureLog.isWriteDomainBusy`
 * 的前缀识别不变),只为恢复路径追加固定机器后缀。回包缺这一位(旧后端 /
 * 成功回包 / 无判决点)时保留裸码,前端退守既有保守文案。输入隔离与写入
 * 行为不因这一位改变。
 */
export {
  WRITE_DOMAIN_BUSY_ISOLATED_CODE,
  WRITE_DOMAIN_BUSY_RETRY_CODE,
} from "./writeDomainCodes";

const decimal = (value: unknown): value is string => typeof value === "string" && /^(0|[1-9][0-9]{0,19})$/.test(value) && BigInt(value) <= MAX;
function boundedSet(map: Map<string, string>, id: string, value: string) {
  map.delete(id); map.set(id, value);
  while (map.size > LIMIT) map.delete(map.keys().next().value!);
}
function sequence(session: string, recovery: boolean): string {
  const values = new Map(fallback);
  try {
    const saved: unknown = JSON.parse(sessionStorage.getItem(STORAGE) ?? "[]");
    if (Array.isArray(saved) && saved.length <= LIMIT) {
      for (const row of saved) if (Array.isArray(row) && typeof row[0] === "string" && decimal(row[1])) {
        const previous = values.get(row[0]);
        if (!previous || BigInt(row[1]) > BigInt(previous)) boundedSet(values, row[0], row[1]);
      }
    }
  } catch { /* reload丢metadata时由后端拒绝+显式CtrlC恢复；不重放正文 */ }
  let previous = BigInt(values.get(session) ?? "-1");
  const hint = recoveryHints.get(session);
  if (recovery && hint && BigInt(hint) > previous) previous = BigInt(hint);
  if (previous >= MAX) throw BUSY;
  const next = String(previous + 1n);
  boundedSet(values, session, next);
  boundedSet(fallback, session, next);
  try { sessionStorage.setItem(STORAGE, JSON.stringify([...values])); } catch { /* 内存有界兜底 */ }
  return next;
}

type Delivery = { code: string; high_water: string | null; quarantine?: boolean };
interface DeliveryOptions {
  requireShellIdle?: boolean;
  launch?: AgentLaunchIdentity;
  terminalReport?: boolean;
  inputSource?: "direct_ui" | "xterm_reply";
  rawPaste?: boolean;
  pasteChunk?: PasteChunk;
  agyQuery?: AgyQueryIdentity;
  agyResumeCwd?: string;
}

/** 登记序号不跨await；IPC受理不是完成。只持有Promise/序号，不另存输入队列。 */
export function deliverUserInput(sessionId: string, data: string, manualCancel: boolean, options: DeliveryOptions): Promise<void> {
  const { requireShellIdle, launch, terminalReport, inputSource, agyQuery, agyResumeCwd } = options;
  let inputSequence: string;
  try { inputSequence = sequence(sessionId, manualCancel && data === "\x03"); }
  catch { return Promise.reject(BUSY); }
  return new Promise((resolve, reject) => {
    let settled = false;
    const finish = (code: string) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      completion.onmessage = () => {};
      // SDK Channel正常由end回收；拒收/超时可能没有end，按同一回调注册表收尾。
      (window as unknown as { __TAURI_INTERNALS__?: { unregisterCallback?: (id: number) => void } })
        .__TAURI_INTERNALS__?.unregisterCallback?.(completion.id);
      if (code === "written") resolve(); else reject(code);
    };
    const completion = new Channel<Delivery>((result) => {
      if (settled) return;
      if (decimal(result.high_water)) {
        const old = recoveryHints.get(sessionId);
        if (!old || BigInt(result.high_water) > BigInt(old)) boundedSet(recoveryHints, sessionId, result.high_water);
      }
      // 恢复路径只由 wire 的可选位决定:缺席 ⇒ 裸码(保守文案)。
      const busy = result.quarantine === true
        ? WRITE_DOMAIN_BUSY_ISOLATED_CODE
        : result.quarantine === false
          ? WRITE_DOMAIN_BUSY_RETRY_CODE
          : BUSY;
      finish(result.code === "written" ? "written" : result.code === "session_disconnected" || (launch && result.code === "agent_launch_not_sent") ? result.code : busy);
    });
    const timer = setTimeout(() => finish(BUSY), 50_000);
    try { void invoke("write_to_shell", { args: { session_id: sessionId, data,
      input_sequence: inputSequence,
      ...(manualCancel ? { manual_cancel: true } : {}),
      ...(options.rawPaste ? { raw_paste: true } : {}),
      ...(options.pasteChunk ? { paste_chunk: options.pasteChunk } : {}),
      ...(requireShellIdle ? { require_shell_idle: true } : {}),
      ...(launch ? { launch } : {}),
      ...(terminalReport ? { terminal_report: true } : {}),
      ...(agyQuery ? { agy_query: agyQuery } : {}),
      ...(agyResumeCwd !== undefined ? { agy_resume_cwd: agyResumeCwd } : {}),
      ...(inputSource ? { input_source: inputSource } : {}) }, completion })
      .catch((error: unknown) => finish(error === "session_disconnected" ? error : BUSY));
    } catch { finish(BUSY); }
  });
}
