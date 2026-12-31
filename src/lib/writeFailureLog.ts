// 2026-10-11(v3.0.9):pty 写入结果的可观测性(失败节流 + DEV-only 结算)。
//
// 背景:Terminal.tsx 的 writeToPty 此前对 writeToShell 失败一律
// `.catch(() => {})` 静默吞掉 —— 「alive 但 PTY 实际已断」的 pane 上
// 用户敲键毫无反应且现场零痕迹(2026-10-11 Windows 用户实报卡死
// tab 的排查就卡在没有任何日志)。这里按 pane 节流写 warn 级
// app_log:每 pane 每 60s 至多一条,防止死 session 上连续敲键
// 刷爆日志文件。
//
// ⚠️ payload 契约同 writeToPty 的 input-diag(round-126 B-3):
// 只记 metadata(pane_id / chars / error),绝不记击键内容 ——
// app_log 在 trusted-read root 下,run_shell 可 cat,记内容会
// 旁路整条 scrub 链。
//
// 叶子模块(同 lastSentImages.ts 先例):
// 只依赖 tauri.ts 的 appendAppLog、零依赖 toast.ts 和写域忙错误码的
// 单一来源(writeDomainCodes.ts,不反向依赖本模块,不成环);不引入 store。

import { appendAppLog } from "./tauri";
import { showToast } from "./toast";
import {
  WRITE_DOMAIN_BUSY_CODE,
  WRITE_DOMAIN_BUSY_ISOLATED_CODE,
  WRITE_DOMAIN_BUSY_RETRY_CODE,
} from "./writeDomainCodes";

export const WRITE_FAILURE_LOG_INTERVAL_MS = 60_000;
export const WRITE_FAILED_TAG = "pty-write-failed";
export type WriteToShellSource = "direct_ui" | "xterm_reply" | "unknown";

/** 写域竞争的稳定错误码前缀(Rust 侧 `USER_WRITE_DOMAIN_BUSY_CODE`)。
 *
 * 前缀式匹配:错误串形如 `write_domain_busy:终端正忙(…)`。文案可随时
 * 改,码不许改。字面量只在 `writeDomainCodes.ts` 声明一次。 */
export { WRITE_DOMAIN_BUSY_CODE };

/** 写入**结算成功**的固定 tag(DEV-only 正向诊断)。
 *
 * 与 `input-diag` 的区别:`input-diag` 在调用 `writeToShell` **之前**落盘,
 * 只证明按键走到了发送路径;本 tag 只在 `writeToShell(...)` 的 promise
 * **resolve 之后**落盘 —— 才是「这次写真的完成了」的证据。验收工具的
 * 保存后输入检查只认它(见 `tests/live/scenarios/terminal-write-log.mjs`)。
 */
export const WRITE_SETTLED_TAG = "input-settled";

/** `writeToShell` 结算成功后的正向诊断(DEV-only,metadata only)。
 *
 * 与失败日志共用隐私契约:只记 `pane_id / chars / ok`(及可选的 `source` /
 * `input_diag_seq`),绝不记击键正文。不节流 —— 验收侧按「新的结算行」
 * 计数;Dev 构建之外的 release 零写入。
 */
export function noteWriteToShellSettled(
  paneId: string,
  chars: number,
  source?: WriteToShellSource,
  inputDiagSeq?: number,
): void {
  if (!import.meta.env.DEV) return;
  const payload: Record<string, unknown> = {
    pane_id: paneId,
    chars,
    ok: true,
  };
  if (source !== undefined) payload.source = source;
  if (typeof inputDiagSeq === "number" && Number.isSafeInteger(inputDiagSeq) && inputDiagSeq > 0) {
    payload.input_diag_seq = inputDiagSeq;
  }
  void appendAppLog(WRITE_SETTLED_TAG, "info", payload).catch(() => {});
}

/** 错误是不是「写域被占」—— 输入**未完整送达**。
 *
 * 与「PTY 真断了」是两种语义完全不同的失败:前者要提示用户重试,后者
 * 走断连处置。2026-10-30 review I2:此前两者都不给用户任何可见信号,
 * 终端里字符只有 PTY 回显才出现 → 用户看到的是「敲了键完全没反应」,
 * 与终端卡死无法区分。 */
export function isWriteDomainBusy(error: unknown): boolean {
  // Tauri 的 invoke 拒绝值是字符串;但调用方也可能包成 Error —— 取
  // `Error.message`(不带 "Error: " 前缀),两种形态都能识别。
  const text = error instanceof Error ? error.message : String(error);
  return text === WRITE_DOMAIN_BUSY_CODE || text.startsWith(`${WRITE_DOMAIN_BUSY_CODE}:`);
}

/**
 * 写域忙的**恢复路径**(2026-11-16,#187)。
 *
 * 同一个 `write_domain_busy` 码背后是两种完全不同的状态,`quarantine` 位
 * 报的是**回包时该域的隔离态**:
 * - `retry`  :回包时域未隔离 —— 已确认前台换实例的干净拒绝(零写入),
 *             用户直接重试即可;
 * - `ctrl-c` :回包时域处于隔离态 —— 后续输入会被拒绝,必须**独立手动
 *             Ctrl+C** 才能解除(干净拒绝不清除既有隔离,所以这一档也
 *             覆盖「此前已隔离 + 本次零写入拒绝」);
 * - `unknown`:旧后端没给 `quarantine` 位、成功回包或无判决点,或调用方
 *             传的是人类可读文案 —— 保留既有保守文案(两种解释都写)。
 *
 * 只读拒绝值,不改变任何隔离 / 写入行为。
 */
export type WriteDomainBusyRecovery = "retry" | "ctrl-c" | "unknown";

export function writeDomainBusyRecovery(error: unknown): WriteDomainBusyRecovery {
  const text = error instanceof Error ? error.message : String(error);
  if (text === WRITE_DOMAIN_BUSY_RETRY_CODE) return "retry";
  if (text === WRITE_DOMAIN_BUSY_ISOLATED_CODE) return "ctrl-c";
  return "unknown";
}

/** 恢复路径 → `terminal` 命名空间的文案键(调用方只负责 `t(key)`)。 */
export function writeDomainBusyMessageKey(error: unknown): string {
  switch (writeDomainBusyRecovery(error)) {
    case "retry":
      return "writeDomainRetry";
    case "ctrl-c":
      return "writeDomainQuarantined";
    default:
      return "writeDomainBusy";
  }
}

/** 写域被占时的**可见提示**(2026-10-30 review I2)。
 *
 * 文案由调用方注入(本模块不引 i18n,保持叶子模块)。去重交给 toast 层
 * (同 kind + 同文案 → 同一条 toast,只重置自动消失计时器)—— 持续失败
 * 时提示一直留在屏上,停止敲键 5s 后自动消失,连续敲键不刷屏。 */
export function notifyWriteDomainBusy(text: string): void {
  showToast("warning", text);
}

let nowFn: () => number = () => Date.now();
const lastLogAtByPane = new Map<string, number>();

export function noteWriteToShellFailure(
  paneId: string,
  chars: number,
  error: unknown,
): void {
  const now = nowFn();
  const last = lastLogAtByPane.get(paneId);
  if (last !== undefined && now - last < WRITE_FAILURE_LOG_INTERVAL_MS) {
    return;
  }
  lastLogAtByPane.set(paneId, now);
  void appendAppLog(WRITE_FAILED_TAG, "warn", {
    pane_id: paneId,
    chars,
    error: String(error),
  }).catch(() => {});
}

export interface WriteFailureThrottleState {
  throttled: boolean;
  windowMs: number;
  remainingMs: number;
  lastLoggedAt: number | null;
}

/** 查询当前 pane 是否处于 60s `pty-write-failed` 节流窗口内(只读 metadata)。 */
export function getWriteFailureThrottleState(paneId: string): WriteFailureThrottleState {
  const last = lastLogAtByPane.get(paneId);
  if (last === undefined) {
    return {
      throttled: false,
      windowMs: WRITE_FAILURE_LOG_INTERVAL_MS,
      remainingMs: 0,
      lastLoggedAt: null,
    };
  }
  const elapsed = nowFn() - last;
  if (elapsed >= 0 && elapsed < WRITE_FAILURE_LOG_INTERVAL_MS) {
    return {
      throttled: true,
      windowMs: WRITE_FAILURE_LOG_INTERVAL_MS,
      remainingMs: WRITE_FAILURE_LOG_INTERVAL_MS - elapsed,
      lastLoggedAt: last,
    };
  }
  return {
    throttled: false,
    windowMs: WRITE_FAILURE_LOG_INTERVAL_MS,
    remainingMs: 0,
    lastLoggedAt: last,
  };
}

/** 测试专用:清节流表;可选注入时钟。 */
export function __resetWriteFailureLogForTests(clock?: () => number): void {
  lastLogAtByPane.clear();
  nowFn = clock ?? (() => Date.now());
}
