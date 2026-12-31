// 「保存后终端输入仍可写」的**写结算**判据(Node 侧,零页面注入、零正文)。
//
// 为什么不能用 `input-diag`(review C1):它在 `Terminal.tsx` 里写在
// **调用 `writeToShell` 之前**,只证明「按键走到了发送路径」,不证明写完成。
// 判据只用两类**结算之后**的生产诊断(零正文元数据,见
// `src/lib/writeFailureLog.ts`):
//   - `input-settled`:`writeToShell(...)` 的 promise **resolve 之后**才写,
//     payload `{pane_id, chars, ok:true}`(DEV-only)—— 正向证据;
//   - `pty-write-failed`:同一 promise 的 reject 路径,payload
//     `{pane_id, chars, error}` —— 负向证据。
// 两者都按 `pane_id` 精确归属;读不到正向证据 = fail-closed。
//
// 读取方式(独立审查 I2):**增量字节偏移**,先用 `primeWriteLogCursor`
// 把游标定位到当前 EOF(不解析历史),之后每次只消费自上次以来新增的
// 字节(同一日文件可追加,单次读取有上限),并把没有换行结尾的半行留到
// 下一轮。实际失效集合不止截断 / 同名重建,还包括:**已跟踪文件从目录
// 消失**(之后同名重建也不能延续计数)、**整个日志目录消失**(已有游标后)、
// **身份变化 / 身份缺失**(仅限已跟踪文件已持身份的语境:此前读到过
// identity 后,自定义 `readFrom` 未再提供 identity 视同替换;文件首次读取
// 本无身份,不适用该项)。以上任一发生即整轮标记 invalidated —— 计数不再
// 可信,调用方按「未观察到」失败,绝不把重写出来的行当成新的写结算。
//
// 平台前提(独立审查,2026-11-21):文件身份取 `dev:ino`,当前桌面验收仅
// 声明 **macOS**;inode 退化或超出 JS 安全整数的平台可能无法识别同大小
// 替换,扩展其它平台前先取身份证据,不宣称跨平台保证。
//
// 只读**最近两个日文件**:本次窗口的新行一定在当天文件里;保留前一天的
// 最后一个文件覆盖跨午夜轮转。
import { closeSync, fstatSync, openSync, readSync, readdirSync, statSync } from "node:fs";
import { join } from "node:path";

export const APP_LOG_NAME_RE = /^app-\d{4}-\d{2}-\d{2}\.jsonl$/;
export const TERMINAL_INPUT_REJECTED = "verify_terminal_input_rejected";
export const TERMINAL_INPUT_UNOBSERVED = "verify_terminal_input_unobserved";
export const TERMINAL_INPUT_UNOBSERVED_THROTTLED = "verify_terminal_input_unobserved_throttled";
export const WRITE_SETTLED_TAG = "input-settled";
export const WRITE_FAILED_TAG = "pty-write-failed";
export const INPUT_DIAG_TAG = "input-diag";
export const WRITE_FAILURE_THROTTLE_WINDOW_MS = 60_000;

const WINDOW_FILES = 2;
const PRE_WINDOW_TAIL_BYTES = 256 * 1024;

/** 一次检查的增量读取状态(纯内存;调用方每次检查新建一个)。 */
export function createWriteLogCursor() {
  return {
    files: new Map(),
    settled: 0,
    failed: 0,
    invalidated: false,
    postPrimeDiagSeqs: new Set(),
    pendingSettledSeqs: new Set(),
    preWindowLastFailureAtByPane: new Map(),
  };
}

/** 单次读取上限(有界内存):超出部分留到下一轮继续,不一次性分配整个文件。 */
const MAX_READ_BYTES = 4 * 1024 * 1024;

// 文件身份:`dev:ino`,只记平台前提——macOS 本机验收中实测可用,不承诺任何
// 平台形态下恒可用。其它平台的 inode 退化 / 超 JS 安全整数形态不承诺可识别
// 同大小替换(见文件头平台前提)。
function fileIdentity(stat) {
  return `${stat.dev}:${stat.ino}`;
}

/** 读 `[offset, EOF)` 的默认实现:按快照 size 读取(单次 ≤ MAX_READ_BYTES),
 * 截断时从 0 重读并置位,同时返回打开文件的身份。 */
function defaultReadFrom(path, offset) {
  const fd = openSync(path, "r");
  try {
    const stat = fstatSync(fd);
    const size = stat.size;
    const identity = fileIdentity(stat);
    const truncated = size < offset;
    const start = truncated ? 0 : offset;
    const length = Math.min(size - start, MAX_READ_BYTES);
    if (length <= 0) return { text: "", offset: start, truncated, identity };
    const buffer = Buffer.alloc(length);
    let read = 0;
    while (read < length) {
      const chunk = readSync(fd, buffer, read, length - read, start + read);
      if (chunk <= 0) break;
      read += chunk;
    }
    return { text: buffer.subarray(0, read).toString("utf8"), offset: start + read, truncated, identity };
  } finally {
    closeSync(fd);
  }
}

const emptyState = (cursor) => ({
  settled: cursor.settled,
  failed: cursor.failed,
  invalidated: cursor.invalidated,
});

function defaultReadTail(path, size) {
  if (!Number.isFinite(size) || size <= 0) return "";
  const fd = openSync(path, "r");
  try {
    const start = Math.max(0, size - PRE_WINDOW_TAIL_BYTES);
    const length = size - start;
    const buffer = Buffer.alloc(length);
    let read = 0;
    while (read < length) {
      const chunk = readSync(fd, buffer, read, length - read, start + read);
      if (chunk <= 0) break;
      read += chunk;
    }
    const text = buffer.subarray(0, read).toString("utf8");
    if (start === 0) return text;
    const firstBreak = text.indexOf("\n");
    return firstBreak >= 0 ? text.slice(firstBreak + 1) : "";
  } finally {
    closeSync(fd);
  }
}

function invalidateCursor(cursor) {
  cursor.files.clear();
  cursor.postPrimeDiagSeqs?.clear();
  cursor.pendingSettledSeqs?.clear();
  cursor.preWindowLastFailureAtByPane?.clear();
  cursor.settled = 0;
  cursor.failed = 0;
  cursor.invalidated = true;
}

function recordFailureTimestamp(cursor, pane, rawTs) {
  if (!cursor.preWindowLastFailureAtByPane) return;
  const tsMs = Date.parse(rawTs);
  if (!Number.isFinite(tsMs)) return;
  const prev = cursor.preWindowLastFailureAtByPane.get(pane);
  if (prev === undefined || tsMs > prev) {
    cursor.preWindowLastFailureAtByPane.set(pane, tsMs);
  }
}

function recordPreWindowFailures(cursor, tailText) {
  if (typeof tailText !== "string" || tailText.length === 0) return;
  for (const line of tailText.split("\n")) {
    if (line.length === 0) continue;
    let parsed;
    try { parsed = JSON.parse(line); } catch { continue; }
    if (parsed?.tag !== WRITE_FAILED_TAG) continue;
    const failedPane = parsed?.payload?.pane_id;
    if (typeof failedPane !== "string" || failedPane.length === 0) continue;
    recordFailureTimestamp(cursor, failedPane, parsed?.ts);
  }
}

/**
 * 把游标**定位到当前 EOF**(不解析历史)。
 *
 * 保存后输入检查只关心「从开始敲键之后新落的行」:基线因此不需要读完整
 * 历史(也就没有一次性 O(文件大小)的解析),每个被跟踪文件只做一次
 * `stat`(并在真实磁盘或注入 `io.readTail` 时只扫描有界尾部以识别
 * 60s 内的预窗口 `pty-write-failed` 节流状态)。轮转出现的新日文件
 * 没有条目 → 从 0 开始(新文件本来就是空的)。
 */
export function primeWriteLogCursor(logsDir, { io = {} } = {}) {
  const listDir = io.listDir ?? ((dir) => readdirSync(dir));
  const fileStat = io.fileStat ?? ((path) => {
    const stat = statSync(path);
    return { size: stat.size, identity: fileIdentity(stat) };
  });
  const readTail = io.readTail ?? (io.readFrom ? null : defaultReadTail);
  const cursor = createWriteLogCursor();
  if (typeof logsDir !== "string" || logsDir.length === 0) throw new TypeError("invalid logsDir");
  let names;
  try {
    names = listDir(logsDir).filter((name) => APP_LOG_NAME_RE.test(name)).sort().slice(-WINDOW_FILES);
  } catch (error) {
    if (error?.code === "ENOENT") return cursor;
    throw error;
  }
  for (const name of names) {
    const filePath = join(logsDir, name);
    try {
      const stat = fileStat(filePath);
      cursor.files.set(name, { offset: stat.size, carry: "", identity: stat.identity });
      if (readTail && stat.size > 0) {
        try {
          recordPreWindowFailures(cursor, readTail(filePath, stat.size));
        } catch (error) {
          if (error?.code !== "ENOENT") throw error;
        }
      }
    } catch (error) {
      if (error?.code === "ENOENT") continue;
      throw error;
    }
  }
  return cursor;
}

/**
 * 读取自上次调用以来的新增诊断,返回**累计**的 pane 精确计数。
 *
 * - 返回 `{ settled, failed, invalidated }`;
 * - `invalidated=true` 表示文件被截断 / 同名重建 / 已跟踪文件消失 / 目录
 *   消失 / 身份变化(含自定义 `readFrom` 未提供 identity)—— 计数不可信
 *   (调用方必须 fail-closed);
 * - 只解析以换行结尾的完整行,半行留在 `files[].carry`。
 */
export function readTerminalWriteState(logsDir, paneId, { cursor = createWriteLogCursor(), io = {} } = {}) {
  const listDir = io.listDir ?? ((dir) => readdirSync(dir));
  const readFrom = io.readFrom ?? defaultReadFrom;
  if (typeof logsDir !== "string" || logsDir.length === 0) throw new TypeError("invalid logsDir");
  if (typeof paneId !== "string" || paneId.length === 0) throw new TypeError("invalid paneId");
  if (cursor.invalidated) return emptyState(cursor);
  let names;
  try {
    names = listDir(logsDir).filter((name) => APP_LOG_NAME_RE.test(name)).sort();
  } catch (error) {
    if (error?.code === "ENOENT") {
      // 尚无跟踪文件时,目录未建只是「还没有诊断」;已有游标后整个目录
      // 消失则必须作废,防止同名目录 / 文件重建后延续旧计数。
      if (cursor.files.size > 0) invalidateCursor(cursor);
      return emptyState(cursor);
    }
    throw error;
  }
  const window = names.slice(-WINDOW_FILES);
  for (const name of [...cursor.files.keys()]) {
    if (!names.includes(name)) {
      // 已跟踪文件从目录里消失:之后同名重建也不能延续本轮计数。
      invalidateCursor(cursor);
      return emptyState(cursor);
    }
    // 正常日轮转把旧文件挤出最近两天窗口时不算替换。
    if (!window.includes(name)) cursor.files.delete(name);
  }
  for (const name of window) {
    const tracked = cursor.files.has(name);
    const file = cursor.files.get(name) ?? { offset: 0, carry: "", identity: null };
    cursor.files.set(name, file);
    let chunk;
    try {
      chunk = readFrom(join(logsDir, name), file.offset);
    } catch (error) {
      if (error?.code === "ENOENT") {
        if (tracked) {
          invalidateCursor(cursor);
          return emptyState(cursor);
        }
        cursor.files.delete(name);
        continue;
      }
      throw error;
    }
    if (chunk?.truncated || (tracked && chunk?.identity !== file.identity)) {
      // 截断 / 同名替换:此前累计值与重写内容都不能作为本轮结算证据。
      invalidateCursor(cursor);
      return emptyState(cursor);
    }
    file.identity = chunk?.identity ?? file.identity;
    const text = file.carry + (chunk?.text ?? "");
    const lastBreak = text.lastIndexOf("\n");
    const complete = lastBreak >= 0 ? text.slice(0, lastBreak) : "";
    file.carry = lastBreak >= 0 ? text.slice(lastBreak + 1) : text;
    file.offset = chunk?.offset ?? file.offset;
    if (complete.length === 0) continue;
    for (const line of complete.split("\n")) {
      if (line.length === 0) continue;
      let parsed;
      try { parsed = JSON.parse(line); } catch { continue; }
      const payload = parsed?.payload ?? {};
      if (parsed?.tag === INPUT_DIAG_TAG) {
        if (typeof payload.seq === "number" && Number.isSafeInteger(payload.seq) && payload.seq > 0) {
          if (cursor.pendingSettledSeqs?.delete(payload.seq)) {
            cursor.settled += 1;
          } else {
            cursor.postPrimeDiagSeqs?.add(payload.seq);
          }
        }
        continue;
      }
      if (payload.pane_id !== paneId) continue;
      if (parsed?.tag === WRITE_SETTLED_TAG && payload.ok === true) {
        if (payload.source !== undefined && payload.source !== "direct_ui") continue;
        if (payload.input_diag_seq !== undefined) {
          if (
            typeof payload.input_diag_seq !== "number" ||
            !Number.isSafeInteger(payload.input_diag_seq) ||
            payload.input_diag_seq <= 0
          ) {
            continue;
          }
          if (cursor.postPrimeDiagSeqs?.delete(payload.input_diag_seq)) {
            cursor.settled += 1;
          } else {
            cursor.pendingSettledSeqs?.add(payload.input_diag_seq);
          }
        } else {
          cursor.settled += 1;
        }
      } else if (parsed?.tag === WRITE_FAILED_TAG) {
        cursor.failed += 1;
        recordFailureTimestamp(cursor, paneId, parsed?.ts);
      }
    }
  }
  return emptyState(cursor);
}

/**
 * 有界等待一次按键的写结算。
 *
 * - 先等**正向**证据(该 pane 的 `input-settled` 计数增加);
 * - 同一窗口内该 pane 出现 `pty-write-failed` → `verify_terminal_input_rejected`;
 * - 超时 / 文件截断 / 同名重建 / 文件或目录消失 / 身份变化 / 读不到 →
 *   `verify_terminal_input_unobserved`(fail-closed)。
 *
 * 没有拖尾 drain,也没有 toast 判据:成功只由写结算本身决定。
 */
export async function waitTerminalWriteSettled({
  logsDir,
  paneId,
  before,
  signal,
  timeoutMs = 15_000,
  pollMs = 50,
  cursor = createWriteLogCursor(),
  io = {},
} = {}) {
  if (!before || typeof before !== "object") throw new TypeError("invalid write-state baseline");
  const nowFn = io.now ?? (() => Date.now());
  const sleep = io.sleep ?? ((ms) => new Promise((resolve) => setTimeout(resolve, ms)));
  const started = nowFn();
  const isThrottledAtStart = () => {
    const lastFailureAt = cursor.preWindowLastFailureAtByPane?.get(paneId);
    if (typeof lastFailureAt !== "number" || !Number.isFinite(lastFailureAt)) return false;
    return started >= lastFailureAt && started - lastFailureAt < WRITE_FAILURE_THROTTLE_WINDOW_MS;
  };
  for (;;) {
    if (signal?.aborted) throw new DOMException("aborted", "AbortError");
    const state = readTerminalWriteState(logsDir, paneId, { cursor, io });
    if (state.invalidated) throw new Error(TERMINAL_INPUT_UNOBSERVED);
    if (state.failed > before.failed) throw new Error(TERMINAL_INPUT_REJECTED);
    if (state.settled > before.settled) return state;
    if (nowFn() - started >= timeoutMs) {
      throw new Error(isThrottledAtStart() ? TERMINAL_INPUT_UNOBSERVED_THROTTLED : TERMINAL_INPUT_UNOBSERVED);
    }
    await sleep(pollMs);
  }
}
