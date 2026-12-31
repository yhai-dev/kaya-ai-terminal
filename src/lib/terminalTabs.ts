/**
 * useTerminalTabs — owns PTY lifecycle for N tabs.
 *
 * Architecture:
 * - `installShellOutputRouter()` is a module-level singleton called ONCE by App.tsx
 *   at boot. It installs the `shell:output` listener and routes chunks by session_id.
 *   The routing callback reads from `useStore.getState().terminal` at dispatch time
 *   (not at registration time), so it is never stale.
 * - `useTerminalTabs()` is a standard React hook: subscribes to the store, exposes
 *   tabs[], activeTabId/activePaneId-derived activePane, and CRUD actions
 *   (createTab/closeTab/closePane/splitPane/selectTab/reorderTabs).
 * - `TerminalPanel` (in Terminal.tsx) registers its xterm write function via
 *   `setActiveXtermRef(pane.id, { write })` so the router can deliver chunks.
 *   (v31: 所有 per-"tab" 模块态 map 的 key 语义均为 paneId;单 pane tab 下
 *   paneId 与旧 tabId 相同。)
 *
 * Spec: docs/superpowers/specs/2026-07-06-multi-tab-terminal-design.md
 */
import { useCallback, useEffect, useMemo } from "react";
import { discardTaskOnEof } from "./overviewTaskDraft";
import {
  useStore,
  flushPersistedState,
  getActivePane,
  findPaneBySessionId,
  findPaneById,
} from "./store";
import type { TerminalPane, TerminalTab } from "./store";
import {
  splitLeaf,
  removeLeaf,
  siblingLeafId,
  firstLeafId,
  leafIds,
} from "./paneLayout";
import {
  appExitAfterMerge,
  closeShellSession,
  detachShellUi,
  onShellOutput,
  appendAppLog,
  deleteScrollback,
  deleteHistory,
  setTabCwd,
  copyGlobalHistoryToTab,
  appendTabHistoryToGlobal,
  jsDebug,
  ptyHostShutdownAll,
  requestAppClose,
  resetKeyboardClosePending,
  shellOutputAck,
  shellOutputReset,
  writeTerminalReply,
  type ShellOutputAckRange,
  type ShellOutputPayload,
} from "./tauri";
import { confirmClosePane } from "./tabCloseConfirm";
import { removeGrant, removePendingGrantRequest } from "./controlGrants";
import { removeInteractionNotice } from "./interactionNotices";
import { removeRunningAgent } from "./runningAgents";
import { normalizeTodoListOnAgentExit } from "./handoffDispatch";
import { askConfirm } from "./confirmDialog";
import { flushAnalyticsOnExit } from "./analytics";
// 云端用量上传(2026-10-26,Task 4):退出补发走 drainBeforeClose 的
// Promise.allSettled(共享 10s 总上限,失败不阻退出)。
import { usageUploadSyncNow } from "./usageUpload";
import i18n from "i18next";
import { Osc7Scanner } from "./osc7Scanner";
import { isWindowsHost } from "./platform";
import {
  awaitPendingPaneDetaches,
  clearAllHostedSessions,
  clearHostedSession,
  getHostedPaneForSession,
  getPtyHostStatus,
  isHostedSession,
  isSurvivingHostedPane,
  refreshPtyHostStatus,
  removeLivePaneId,
  trackPaneDetach,
} from "./ptyHostState";
import { toast } from "./toast";

// ─── Public interface ──────────────────────────────────────────────────────────

export interface UseTerminalTabsReturn {
  tabs: TerminalTab[];
  activeTabId: string;
  activeTab: TerminalTab | undefined;
  /** v31: activeTab 的 active pane(memo 内 derive,无 active tab 时 undefined)。 */
  activePane: TerminalPane | undefined;
  createTab: (opts?: { cwd?: string; initialCommand?: string; initialAgentLaunch?: import("./agentLaunch").InitialAgentLaunch }) => Promise<TerminalTab>;
  closeTab: (id: string) => Promise<void>;
  /** v31: pane 级关闭(树删空时退化为整 tab 关闭,语义同 closeTab)。 */
  closePane: (paneId: string) => Promise<void>;
  /**
   * v31: 在 active tab 的 active pane 上按 dir 方向分屏,返回新 paneId。
   * 新 pane 以 status="pending" 插入(Terminal mount effect 负责 D1),
   * cwd 继承 active pane。无 active tab/pane 或布局异常时返回 null。
   */
  splitPane: (dir: "row" | "col") => Promise<string | null>;
  selectTab: (id: string) => void;
  reorderTabs: (fromIndex: number, toIndex: number) => void;
  setActiveXtermRef: (
    paneId: string,
    ref: {
      write: (data: Uint8Array, onParsed?: () => void) => void;
    } | null,
  ) => XtermRegistrationCleanup | undefined;
}

// ─── Module-level state ───────────────────────────────────────────────────────

/** Byte writes preserve split UTF-8 sequences for xterm's decoder. */
const xtermWriteMap = new Map<string, XtermWriter>();

// ─── round-139: output paint coalescing(修"光标左右闪烁")────────────
//
// 背景(2026-08-03 用户报告 + cursor-paint 探针实测定案):Reasonix /
// kimi-code 这类 TUI 的 spinner 帧**不含** 2026 同步包裹,且每帧多次
// 在瞬态位置 `?25h`(show cursor):典型帧 =
//   `^[[18;4H ?25h ?25l ^[[2A^H ⣿ ^H ?25h ?25l …`
// 这些瞬态 show 在字节流里只存在微秒级,iTerm2 一口气 parse 完整个
// burst,瞬态存活 <1ms,vsync paint 永远碰不到;kaya 的链路里同一
// burst 被 IPC 摊成多个 chunk、跨 10~30ms 到达(探针实测 paint 的
// 光标在 x=0 ↔ x=3 之间交替),瞬态在 xterm buffer 里存活几十 ms,
// 每次 vsync 都可能 paint 到它 —— 即"光标左右闪烁"。
//
// 修复:rAF 对齐合帧。chunk 进队后不立刻写 xterm,而是 schedule 一个
// requestAnimationFrame,在**下一个 paint 之前**把队列里所有 chunk 合并
// 成一次 term.write()。xterm 对单次 write 做同步原子 parse,然后才在
// 自己的 rAF 里 render —— 所以一个动画帧内到达的所有字节(包括一整个
// TUI 帧 + 它内部的 ?25h ?25l 瞬态对)在 render 前被完整解析,瞬态
// 不会留到 paint 里。
//
// 这比之前的 setTimeout quiet-debounce 更优:
//   - flush 时机对齐 vsync,不会在帧中间任意字节边界切开;
//   - 延迟 ≤16ms(一帧),比 24ms quiet 更低;
//   - 同一帧内 N 个 IPC chunk 恒定合并成 1 次 write。
// 兜底:
//   - rAF starvation cap 100ms:后台标签页 / GPU 丢帧时 rAF 被浏览器
//     降到 ~1Hz,cap 到期强制 flush,回显不会无限拖延;
//   - 队列超 64KB 立即 flush(cat 大文件时延迟有界)。
// 写入顺序严格 = 到达顺序(单队列 FIFO)。
const OUTPUT_COALESCE_RAF_CAP_MS = 100;
const OUTPUT_COALESCE_MAX_BYTES = 64 * 1024;

// round-141: sync 微帧链(?2026h…l)感知的静默窗合帧。
//
// 实测定案(2026-08-03,app_log sync-frame-split / cursor-paint 探针 +
// PTY 字节直读):Reasonix 把一次逻辑更新拆成**微帧链** —
//   `?2026l ?2026h \e[2A ⣿ \e[m  ?2026l ?2026h \e[46;6H… \e[48;4H ?2026l`
// 每个微帧 h…l 自成一体,但**有些微帧结束时不恢复光标**(spinner 字符
// 更新),光标恢复在链后面的微帧里。chunk 边界落在微帧之间时,sync 已
// 关闭、光标停在瞬态位置(实测 paint 在 (0,47)↔(3,47) 交替)——
// 即用户看到的"光标左右乱跳"。探针同时证实:h→l 从不跨 kaya 事件
// (微帧本身不被切),问题纯粹是事件边界没对齐**链**尾。
//
// 修复:chunk 或队列里出现 ?2026h/l marker 时,从 rAF 合帧切换为
// **60ms 静默窗**合帧(每个新 chunk 重置窗口,150ms 总预算兜底)——
// 微帧链的组成部分间隔几 ms~几十 ms 到达(实测 paint 对间隔
// 12~88ms),静默窗把整条链合并成一次原子 term.write,xterm parse
// 完只看到链尾恢复好的光标。无 marker 的普通输出(zsh 回显)不受影
// 响,仍走 rAF 快路径。
// 代价:marker 模式下回显最多多等 150ms(仅 TUI 高频重绘期间,与
// TUI 自身的重绘节奏同量级)。与 github/copilot-cli#1805 Layer 3
// (terminal-host 侧 sync 帧原子化)同一方向。
//
// 语义边界(review round-1 修正注释,代码行为不变):quiet timer
// **每个 chunk 重置**,所以合帧只覆盖间隔 ≤60ms 的链部件;间隔
// 61~150ms 时 quiet timer 必然先于 cap timer 到期,链在窗口处切断
// (150ms cap 只约束"部件密集到达但链无限长"的总延迟,救不了稀疏
// 间隔)。实测链内间隔 12~88ms —— 即 61~88ms 的那部分实测样本其实
// 也没被合并,靠 xterm 自身 parse 原子性兜底。若线上仍见 61ms+
// 间隔的链闪烁,正确的调参方向是加大 quiet 窗(回显延迟线性变
// 差),不是加 cap。
const OUTPUT_CHAIN_QUIET_MS = 60;
const OUTPUT_CHAIN_CAP_MS = 150;

// ─── Task 6 (2026-11-12): parser credit —— PTY 输出端到端背压 ─────────────
//
// Rust dispatcher 在每个 data 帧 emit 前于共享台账预留信用(per session
// 512KiB/1024 帧 + global 16MiB/16384 帧);帧 wire 携带单调 seq 与原始
// 字节数 raw_bytes(十进制字符串)。前端所有权:
//   - 入队即 lease:帧进入任何有界 sink(pendingOutput 合帧窗 /
//     scrollbackBuffer / unknown-session orphan buffer)前登记
//     outstanding,并发首帧 reset 认领 consumer;入队本身不 ACK。
//   - 消费才 ACK:xterm parser 完成(onParsed)后按 contiguous 范围
//     精确归还(Rust 整单原子校验)。duplicate onParsed 幂等。
//   - 丢弃即 finalize:既有有界淘汰(drop-oldest/orphan)真正丢弃的
//     帧为其发 ACK(实际丢弃 = 消费终点);EOF/close 由 Rust 清账,
//     前端直接丢本地状态。
//   - 无效帧(base64 解码失败 / raw_bytes 与实际字节不符):绝不发明
//     ACK 长度 —— 可见失败,精确关闭该 session,Rust close 清台账。
// ACK 货币恒为原始帧字节,不是过滤后 / base64 / UTF-16 长度。
//
// 每个 live buffer 的条目从裸 Uint8Array 升级为 ParserFrame,元数据
// (sessionId/seq/rawBytes)随字节一起流动,所有 sink 共享同一
// finalize 语义。

/** 一帧 live 输出及其 credit 元数据。seq/rawBytes 为 null 表示该帧 */
/** wire 无 credit 元数据(e2e shim 或旧事件形态):不参与背压。 */
interface ParserFrame {
  bytes: Uint8Array;
  sessionId: string;
  seq: number | null;
  rawBytes: number | null;
}

/** 本 WebView 的 consumer 身份:页面加载生成一次;reconnect 用新 */
/** sessionId + 新台账,WebView 重载后首帧 reset 使旧 consumer ACK 失配。 */
const PTY_CONSUMER_ID: string = (() => {
  try {
    if (typeof crypto !== "undefined" && "randomUUID" in crypto) {
      return `web-${crypto.randomUUID()}`;
    }
  } catch {
    /* fall through */
  }
  return `web-${Math.random().toString(36).slice(2)}${Date.now().toString(36)}`;
})();

/**
 * wire 上的计数字段(seq / raw_bytes / reset_watermark)在 Rust 侧都按
 * `str::parse::<u64>()` 解析(2026-11-15 用真实 rustc 校对):
 *   - 合法:`01`、`+1`、`+01`、`00`(可选**单个** `+`,前导零允许);
 *   - 非法:`-0`、`-1`、空白、下划线、`0x`、指数等。
 * 前端必须同口径:`Number()` 会把 `0x10` / `1e3` / 前后空白悄悄接受成
 * 数字,两端不一致时前端会为 Rust 拒收的帧凭空租出信用(或按错误水位
 * 清账);反过来把 Rust 合法的 `01` / `+1` 当非法又会误关正常会话。
 * 只接受 ASCII 数字(排除全角 / 其它数字脚本),并拒绝超出 JS 安全整数
 * 的形态(无法精确表示 ⇒ 不能用于精确 ACK 记账)。
 */
const WIRE_DECIMAL_RE = /^\+?[0-9]+$/;
/** Number.MAX_SAFE_INTEGER = 9007199254740991(16 位)。 */
const MAX_SAFE_DECIMAL = String(Number.MAX_SAFE_INTEGER);

function parseWireDecimal(value: unknown, opts: { allowZero: boolean }): number | null {
  if (typeof value !== "string" || !WIRE_DECIMAL_RE.test(value)) return null;
  // 去掉可选正号与前导零后按字面比较长度/字典序:16 位以内绝对精确,
  // 超过 16 位或 16 位但 > MAX_SAFE 一律拒绝(避免 Number 精度塌陷后的
  // 「看起来是安全整数」的假接受)。
  const digits = (value.startsWith("+") ? value.slice(1) : value).replace(/^0+(?=\d)/, "");
  if (digits.length > MAX_SAFE_DECIMAL.length) return null;
  if (digits.length === MAX_SAFE_DECIMAL.length && digits > MAX_SAFE_DECIMAL) return null;
  const n = Number(digits);
  if (!Number.isSafeInteger(n)) return null;
  if (!opts.allowZero && n < 1) return null;
  return n;
}

/** 单会话 credit 状态(JS 侧镜像;权威台账在 Rust)。 */
interface SessionCreditState {
  /** seq -> raw_bytes(Rust 已 emit、前端未消费完的帧)。 */
  outstanding: Map<number, number>;
  /** 首帧发出的 reset(单飞);resolve 前 ACK 发送被 gate。 */
  resetInFlight: Promise<void> | null;
  /** reset 已成功(consumer 已被 Rust 接受)。 */
  resetDone: boolean;
  /** Rust reset 持锁时已分配的最大 seq;水位内 lease 已由 reset 归还。 */
  resetWatermark: number;
  /** 会话已走失败关闭:不再 ACK、不再写 xterm。 */
  failed: boolean;
}

const parserCreditBySession = new Map<string, SessionCreditState>();

function getCreditState(sessionId: string): SessionCreditState {
  let st = parserCreditBySession.get(sessionId);
  if (!st) {
    st = {
      outstanding: new Map(),
      resetInFlight: null,
      resetDone: false,
      resetWatermark: 0,
      failed: false,
    };
    parserCreditBySession.set(sessionId, st);
  }
  return st;
}

/** ACK 失败/被拒绝只记零内容计数,绝不因发送失败伪造释放。 */
let parserCreditAckFailures = 0;
let parserCreditResetFailures = 0;

/**
 * 单 range / 整单 ACK 的帧上限:与 Rust `CreditBudgets::PRODUCTION` 的
 * `per_session_frames` 同值(生产 1024)。Rust 的整单预算把 range 条数与
 * 总帧数同以此值为上限,超限按结构性 malformed 整单零释放 —— 前端拆包
 * 必须同口径(跨端 tripwire 测试锁定,不放宽任何一侧预算)。
 */
export const PARSER_ACK_FRAME_LIMIT = 1024;

/**
 * Rust 结构性 ACK 拒绝的固定短码白名单(逐字拷贝;零内容诊断,不含任何
 * seq / 字节数)。两类来源都是 `Err` + 整单零释放:
 * - `parser_credit.rs` 的台账校验:start_seq==0 / end<start / span 溢出或
 *   超限 / 整单条数或总帧数超预算 / 字节和不符;
 * - `pty_tauri.rs` 的 `parse_ack_ranges_wire`:三个 `ack_malformed_*`
 *   (wire 上的十进制串解析失败,发生在台账之前)。
 *
 * 命中即「无法对账」:本地 lease 已删除、Rust 整单零释放 —— 该会话的信用
 * 再也对不上,必须按精确 session 失败关闭(`closeShellSession` 让 Rust
 * 清台账并唤醒等待者)。
 *
 * **不**按 `ack_*` 前缀通配,也不收 transient IPC / transport 失败(通道
 * 关闭、WebView 忙),后者只计数、绝不因此关闭健康会话。
 */
export const PARSER_ACK_STRUCTURAL_CODES: ReadonlySet<string> = new Set([
  "ack_range_start_zero",
  "ack_range_reversed",
  "ack_range_span_overflow",
  "ack_range_span_exceeds_limit",
  "ack_batch_too_many_ranges",
  "ack_batch_too_many_frames",
  "ack_range_byte_sum_mismatch",
  "ack_malformed_start_seq",
  "ack_malformed_end_seq",
  "ack_malformed_raw_bytes",
]);

/**
 * ACK 拒绝值是否属于结构性协议判决(Rust 固定短码,逐字匹配)。
 *
 * 接受三种形态,全部**逐字**、不 trim、不按前缀扩大:
 * - string 原值(Rust `Err(String)` 的 IPC 形态);
 * - `Error`(取 `error.message`);
 * - 普通对象**自身**的 string `message`(own data descriptor)——某些
 *   传输层会把固定短码包成 `{message: "ack_range_reversed"}` 对象,这是
 *   防御性 wire 兼容,只此一个键、只此一种值类型;accessor / 非 string /
 *   其它键 / 未知形状一律保持 transient(只计数),绝不误关健康会话。
 */
function isStructuralAckRejection(error: unknown): boolean {
  let text = "";
  if (typeof error === "string") {
    text = error;
  } else if (error instanceof Error) {
    text = error.message;
  } else if (error !== null && typeof error === "object") {
    const desc = Object.getOwnPropertyDescriptor(error, "message");
    if (desc && "value" in desc && typeof desc.value === "string") {
      text = desc.value;
    }
  }
  return PARSER_ACK_STRUCTURAL_CODES.has(text);
}

function sendParserAck(
  sessionId: string,
  consumerId: string,
  ranges: ShellOutputAckRange[],
): Promise<void> {
  // 会话已失败关闭(结构性拒绝 / 无效帧 / parser 抛错):Rust 台账由
  // closeShellSession 清账,这里绝不再发起一笔「无人认领」的 ACK。
  if (parserCreditBySession.get(sessionId)?.failed) return Promise.resolve();
  return shellOutputAck(sessionId, consumerId, ranges).then(
    () => {},
    (error: unknown) => {
      // 结构性 malformed = 协议判决(整单零释放):本地 lease 已删,继续
      // 计数只会让该会话的信用永久漏光并最终停住输出。按精确 session
      // 失败关闭(零内容 reason),其它会话不受影响。
      if (isStructuralAckRejection(error)) {
        failParserSession(sessionId, "parser credit ack rejected");
        return;
      }
      parserCreditAckFailures += 1;
      if (import.meta.env.DEV) {
        console.warn(
          `[YH-PTY] parser credit: shell_output_ack failed (count=${parserCreditAckFailures})`,
        );
      }
    },
  );
}

/**
 * **防御性**拆包:按 Rust 整单预算,把单次 ACK 的 range 条数与总帧数压在
 * `PARSER_ACK_FRAME_LIMIT` 以内(超限整单会被 Rust 判为结构性 malformed
 * 并零释放)。
 *
 * 生产预算下**不可达**:Rust 台账每会话最多 1024 个 outstanding 帧,一次
 * finalize 的 present 集合天然 ≤1024,任何单次 ACK 都不可能超限。只有两端
 * 预算漂移(前端租出的 lease 多于 Rust 帧预算)时才兜底,所以它不是信用
 * 正确性的常规路径,而是让漂移退化成「多次 ACK」而不是「永久丢信用」。
 *
 * 多批时**逐批串行**发出:首批若被判结构性 malformed,会话随即失败关闭,
 * 后续批次不再发起 IPC(见 `sendParserAck` 的失败闸)。
 */
function sendParserAckBatches(
  sessionId: string,
  ranges: ShellOutputAckRange[],
): void {
  let batch: ShellOutputAckRange[] = [];
  let frames = 0;
  // 逐批串行:首批若被判结构性 malformed,会话已在同一轮的失败关闭里标记
  // failed,后续批次由 `sendParserAck` 的失败闸直接跳过 —— 不会再并发发出
  // 一笔 Rust 已整单零释放的 ACK(本地也不伪造第二次归还)。
  let chain: Promise<void> = Promise.resolve();
  const flushBatch = (): void => {
    const pending = batch;
    batch = [];
    frames = 0;
    chain = chain.then(() => sendParserAck(sessionId, PTY_CONSUMER_ID, pending));
  };
  for (const range of ranges) {
    const span = Number(range.end_seq) - Number(range.start_seq) + 1;
    if (
      batch.length > 0 &&
      (batch.length + 1 > PARSER_ACK_FRAME_LIMIT ||
        frames + span > PARSER_ACK_FRAME_LIMIT)
    ) {
      flushBatch();
    }
    batch.push(range);
    frames += span;
  }
  if (batch.length > 0) flushBatch();
}

/** 单飞 reset:认领 consumer + 让 Rust 清掉本 consumer 到来前的全部 */
/** outstanding(恰好归还一次)。失败保留有界背压,下一帧重试。 */
function ensureParserReset(sessionId: string): void {
  const st = getCreditState(sessionId);
  if (st.resetDone || st.resetInFlight) return;
  st.resetInFlight = shellOutputReset(sessionId, PTY_CONSUMER_ID)
    .then((receipt) => {
      // UnknownSession 只会发生在 EOF/close 已移除台账后；重连使用新
      // session_id,本对象不会在同一 id 从 seq1 重新登记。
      const watermark = receipt.reset_watermark === null
        ? Number.MAX_SAFE_INTEGER
        : parseWireDecimal(receipt.reset_watermark, { allowZero: true });
      if (watermark === null || watermark < 0) {
        throw new Error("invalid shell_output_reset watermark");
      }
      st.resetWatermark = Math.max(st.resetWatermark, watermark);
      // 只清理本次 reset 实际释放的序号。reset 后 emit 的新帧可能先于
      // IPC 回执到达,其 lease 必须保留给后续 ACK。
      for (const seq of st.outstanding.keys()) {
        if (seq <= watermark) st.outstanding.delete(seq);
      }
      st.resetInFlight = null;
      st.resetDone = true;
    })
    .catch(() => {
      st.resetInFlight = null;
      parserCreditResetFailures += 1;
      if (import.meta.env.DEV) {
        console.warn(
          `[YH-PTY] parser credit: shell_output_reset failed (count=${parserCreditResetFailures})`,
        );
      }
    });
}

/**
 * parser 完成一轮消费:把给定 seq 按 contiguous 范围精确归还。
 * - 只 ACK 仍在本地 outstanding 的 seq(duplicate/迟到 onParsed
 *   天然幂等);
 * - 单 range 最多 `PARSER_ACK_FRAME_LIMIT` 帧、单次 ACK 的总帧数也以此
 *   为上限(Rust 整单预算),超出自动拆成多次 ACK;
 * - reset 未决时把整次 finalize 延后到回执后,按 watermark 重新过滤,
 *   不把 reset 已清理的旧 seq 与新 seq 混入同一原子 ACK。
 */
function finalizeParsedSeqs(sessionId: string, seqs: number[]): void {
  const st = parserCreditBySession.get(sessionId);
  if (!st || st.failed || seqs.length === 0) return;
  if (st.resetInFlight) {
    st.resetInFlight.then(() => {
      if (st.resetDone) finalizeParsedSeqs(sessionId, seqs);
    }).catch(() => {});
    return;
  }
  if (!st.resetDone) return;
  const present = seqs.filter((s) => st.outstanding.has(s));
  if (present.length === 0) return;
  present.sort((a, b) => a - b);
  // 组 range:连续 seq 合并,每 range ≤ PARSER_ACK_FRAME_LIMIT 帧。
  const ranges: ShellOutputAckRange[] = [];
  let i = 0;
  while (i < present.length) {
    let j = i;
    let bytes = 0;
    while (
      j < present.length &&
      j - i < PARSER_ACK_FRAME_LIMIT &&
      (j === i || present[j] === present[j - 1]! + 1)
    ) {
      bytes += st.outstanding.get(present[j]!)!;
      j += 1;
    }
    ranges.push({
      start_seq: String(present[i]!),
      end_seq: String(present[j - 1]!),
      raw_bytes: String(bytes),
    });
    i = j;
  }
  // 先移除本地 outstanding(单次消费语义),再发送。
  for (const s of present) st.outstanding.delete(s);
  sendParserAckBatches(sessionId, ranges);
}

/**
 * 有界 sink 真正丢弃一帧(drop-oldest/orphan 淘汰):实际丢弃即消费
 * 终点,为其发 ACK 归还信用(EOF/close 不在此列 —— 由 Rust 清账)。
 */
function finalizeDiscardedFrame(frame: ParserFrame): void {
  if (frame.seq === null || frame.rawBytes === null) return;
  const st = parserCreditBySession.get(frame.sessionId);
  if (!st || st.failed) return;
  if (st.resetInFlight) {
    st.resetInFlight.then(() => {
      if (st.resetDone) finalizeDiscardedFrame(frame);
    }).catch(() => {});
    return;
  }
  if (!st.resetDone || !st.outstanding.has(frame.seq)) return;
  st.outstanding.delete(frame.seq);
  sendParserAck(frame.sessionId, PTY_CONSUMER_ID, [
    {
      start_seq: String(frame.seq),
      end_seq: String(frame.seq),
      raw_bytes: String(frame.rawBytes),
    },
  ]);
}

/**
 * parser 失败后的**精确死亡落库**:把绑定该 session 的 pane 翻成
 * `status: "dead"` + 清 `sessionId`(既有「PTY 已死、可重连」语义,与 EOF
 * boot-race fallback 同构)。
 *
 * 顺序是**先翻库、再关 session**:随后到达的 `eof` 按 sessionId 找不到
 * pane,走 router 的 unknown-session 早退 —— 不会把这次真实死亡当成用户
 * 键入 `exit` 去弹 confirmClosePane / confirmAndCloseApp。反过来(先关、
 * 后翻)会让 EOF 先到,用户取消确认后 store 里留下「活 pane + 死 PTY」
 * 僵尸:既不可重连,也不会自愈。
 *
 * 只按 sessionId 精确匹配:pane 已换代(reconnect)或已关闭时什么都不做,
 * 其它 pane / 会话完全不受影响。
 */
function markParserFailedPaneDead(sessionId: string): void {
  const state = useStore.getState();
  const found = findPaneBySessionId(state.terminal.tabs, sessionId);
  if (!found) return;
  const paneId = found.pane.id;
  state.setTerminalTabs(
    state.terminal.tabs.map((tab) =>
      tab.panes[paneId]
        ? {
            ...tab,
            panes: {
              ...tab.panes,
              [paneId]: {
                ...tab.panes[paneId]!,
                status: "dead" as const,
                sessionId: "",
              },
            },
          }
        : tab,
    ),
  );
  // 没有任何 pane 还持有 session → 全局离线(与 boot 初值 / EOF boot-race
  // fallback 同语义);仍有活 pane 时保持,不能因后台 pane 死亡把整机
  // Composer 判成离线。
  const anyLiveSession = useStore
    .getState()
    .terminal.tabs.some((tab) =>
      Object.values(tab.panes).some((pane) => pane.sessionId !== ""),
    );
  if (!anyLiveSession) useStore.getState().setShellAlive(false);
}

/**
 * 失败关闭:无效内部帧(base64 损坏 / raw_bytes 不符)或 xterm
 * parser 抛错(wedged parser)。不 ACK、不继续写;精确关闭该
 * session —— Rust close 清台账并唤醒等待者,会话保持可重连。
 * 其它会话在全局预算内不受影响。
 */
function failParserSession(sessionId: string, reason: string): void {
  // 失败可能发生在首帧 lease 之前(元数据损坏)——状态可能尚不存在,
  // 仍需落 failed 标记,挡住该会话后续帧。
  const st = getCreditState(sessionId);
  if (st.failed) return;
  st.failed = true;
  st.outstanding.clear();
  if (import.meta.env.DEV) {
    console.warn(
      `[YH-PTY] parser credit: failing session ${sessionId.slice(0, 8)} (${reason}); closing`,
    );
  }
  // 先落 dead(可重连)再关 session,让随后的 EOF 变成 no-op(见
  // markParserFailedPaneDead 注释)。
  markParserFailedPaneDead(sessionId);
  // close 交给共享的有界回收 owner(与 EOF fallback 同一条链):按
  // session ID 去重、固定 1s/3s backoff、最多 3 次尝试,成功后或最终
  // 失败后按 close-then-drop 顺序摘除旧 session 的 OSC 7 scanner。
  scheduleSessionClose(sessionId, "parser");
}

/** Terminal.tsx 的 writer 同步抛错路径(term.write throw)。 */
export function reportParserWriteFailure(sessionId: string): void {
  failParserSession(sessionId, "xterm write threw");
}

/**
 * patch-xterm(T6)在 xterm async parse rejection 时调用
 * `__yhXtermParseFail(err, cb)`,cb 是失败帧的 onParsed(带
 * `__yhSessionIds` 标记,合帧可能跨多代 session)—— 据此逐个精确关闭
 * 涉及的会话;无身份标记只能记零内容计数(无法归因时不误关无辜会话)。
 */
function installParseFailHook(): void {
  const g = globalThis as Record<string, unknown>;
  if (typeof g.__yhXtermParseFail === "function") return;
  g.__yhXtermParseFail = (err: unknown, cb: unknown) => {
    const cbAny = cb && typeof cb === "function"
      ? (cb as { __yhSessionIds?: unknown; __yhSessionId?: unknown })
      : undefined;
    const rawIds = cbAny?.__yhSessionIds;
    const ids = Array.isArray(rawIds)
      ? rawIds.filter((id): id is string => typeof id === "string" && id.length > 0)
      : typeof cbAny?.__yhSessionId === "string" && cbAny.__yhSessionId.length > 0
        ? [cbAny.__yhSessionId]
        : [];
    if (ids.length > 0) {
      for (const sid of ids) failParserSession(sid, "xterm parse rejection");
    } else if (import.meta.env.DEV) {
      console.warn("[YH-PTY] parser credit: xterm parse failure without session attribution");
    }
    void err;
  };
}
installParseFailHook();

/** EOF/close:Rust 已清该会话台账,前端丢本地状态(不 ACK)。 */
function dropParserSession(sessionId: string): void {
  parserCreditBySession.delete(sessionId);
}

/** 测试/对账用:会话 credit 状态快照(仅计数)。 */
export function __parserCreditStateForTests(sessionId: string): {
  outstanding: number;
  resetDone: boolean;
  failed: boolean;
} {
  const st = parserCreditBySession.get(sessionId);
  return {
    outstanding: st ? st.outstanding.size : 0,
    resetDone: st ? st.resetDone : false,
    failed: st ? st.failed : false,
  };
}

/** 测试用:清掉全部 credit 状态与计数。 */
export function __resetParserCreditForTests(): void {
  parserCreditBySession.clear();
  parserCreditAckFailures = 0;
  parserCreditResetFailures = 0;
}

/** 测试用:可调小 live buffer 字节 cap(有界淘汰路径的确定性 RED)。 */
/** 测试用:可调小 live buffer 字节 cap(有界淘汰路径的确定性 RED)。
 * 生产默认见下方 BUFFER_BYTE_CAP 处的 liveBufferByteCap 声明。 */
export function __setLiveBufferByteCapForTests(bytes: number | undefined): void {
  liveBufferByteCap = bytes ?? BUFFER_BYTE_CAP;
}

/** 测试用:可调小 unknown-session orphan 会话数上限。
 * 生产默认见下方 PENDING_CHUNKS_MAX_ORPHAN_SESSIONS 处的声明。 */
export function __setPendingChunksMaxOrphanSessionsForTests(n: number | undefined): void {
  pendingChunksMaxOrphanSessions = n ?? PENDING_CHUNKS_MAX_ORPHAN_SESSIONS;
}

interface PendingOutput {
  chunks: ParserFrame[];
  bytes: number;
  rafId: number | null;
  capTimer: ReturnType<typeof setTimeout> | null;
  quietTimer: ReturnType<typeof setTimeout> | null;
  hasSyncMarker: boolean;
  chainModeLogged: boolean;
  lastFlushAt: number;
}
const pendingOutputByTab = new Map<string, PendingOutput>();

function getPendingOutput(tabId: string): PendingOutput {
  let p = pendingOutputByTab.get(tabId);
  if (!p) {
    p = {
      chunks: [],
      bytes: 0,
      rafId: null,
      capTimer: null,
      quietTimer: null,
      hasSyncMarker: false,
      chainModeLogged: false,
      lastFlushAt: 0,
    };
    pendingOutputByTab.set(tabId, p);
  }
  return p;
}

function flushPendingOutput(tabId: string): void {
  const p = pendingOutputByTab.get(tabId);
  if (!p) return;
  if (p.rafId !== null) {
    cancelAnimationFrame(p.rafId);
    p.rafId = null;
  }
  if (p.capTimer !== null) {
    clearTimeout(p.capTimer);
    p.capTimer = null;
  }
  if (p.quietTimer !== null) {
    clearTimeout(p.quietTimer);
    p.quietTimer = null;
  }
  p.hasSyncMarker = false;
  const frames = p.chunks;
  p.chunks = [];
  const total = p.bytes;
  p.bytes = 0;
  if (frames.length === 0) return;
  p.lastFlushAt = performance.now();
  const writer = disposedXtermTabs.has(tabId)
    ? undefined
    : xtermWriteMap.get(tabId);
  if (!writer) {
    // writer 已注销(unmount/remount 窗口期):退回 scrollbackBuffer,
    // 跟 router 的 no-writer fallback 同一语义,drain 时会补上。
    // Task 6:ParserFrame 元数据(seq/rawBytes)随帧保留,drain/淘汰
    // 时仍走统一 finalize 语义。
    const buf = scrollbackBuffer.get(tabId) ?? [];
    for (const frame of frames) {
      pushBoundedChunk(buf, frame, scrollbackBufferBytes, tabId, "scrollback");
    }
    scrollbackBuffer.set(tabId, buf);
    return;
  }
  // round-141 diagnostics (dev-only): 记录喂给 xterm 的**确切 flush
  // 边界**。线上 cursor-paint 出现"离线重放不可能存在"的光标态时,
  // 用同一 tMs 时间轴对齐 flush 边界,把 flush 序列离线重放即可区分
  // "交付流问题" vs "渲染触发问题"。
  // ⚠️ payload 契约(round-126 B-3 / review round-1):diagnostic metadata
  // ONLY —— 只记字节数/chunk 数/时间轴,绝不记 PTY 输出内容(初版的
  // head/tail hex 会把用户 shell 输出落盘进 trusted-read root 下的
  // app_log,run_shell 可 cat,旁路整条 scrub 链)。
  if (import.meta.env.DEV) {
    void appendAppLog("output-flush", "debug", {
      tabId: tabId.slice(0, 8),
      bytes: total,
      chunks: frames.length,
      tMs: Math.round(p.lastFlushAt),
    }).catch(() => {});
  }
  // Task 6:为这次 flush 构建 onParsed —— xterm 解析完本次写入后
  // 按 contiguous 范围 ACK 本批帧的原始字节。duplicate 回调由
  // outstanding 成员检查 + fired 标记双重幂等。无 credit 元数据的
  // 帧(e2e/旧 wire)不挂 ACK。
  let onParsed: (() => void) | undefined;
  const seqEntries = frames.filter(
    (f) => f.seq !== null && f.sessionId,
  );
  if (seqEntries.length > 0) {
    const bySession = new Map<string, number[]>();
    for (const f of seqEntries) {
      const list = bySession.get(f.sessionId) ?? [];
      list.push(f.seq!);
      bySession.set(f.sessionId, list);
    }
    let fired = false;
    const sessions = [...bySession.entries()];
    onParsed = () => {
      if (fired) return;
      fired = true;
      for (const [sid, seqs] of sessions) {
        finalizeParsedSeqs(sid, seqs);
      }
    };
    // patch-xterm(T6)的 parse-fail 钩子凭此标记定位会话。合帧窗口可能
    // 跨 reconnect 合并多代 session(2026-11-15):记录**全部**涉及会话,
    // 钩子逐个精确关闭 —— 只取 seqEntries[0] 会漏关另一代、让它的
    // credit 永远等不到 Rust 侧清账。
    (onParsed as { __yhSessionIds?: string[] }).__yhSessionIds =
      sessions.map(([sid]) => sid);
  }
  if (frames.length === 1) {
    writer(frames[0]!.bytes, onParsed);
    return;
  }
  const merged = new Uint8Array(total);
  let off = 0;
  for (const f of frames) {
    merged.set(f.bytes, off);
    off += f.bytes.byteLength;
  }
  writer(merged, onParsed);
}

function scheduleFlush(tabId: string, p: PendingOutput): void {
  if (p.rafId !== null) return; // 已排进下一帧
  p.rafId = requestAnimationFrame(() => {
    p.rafId = null;
    flushPendingOutput(tabId);
  });
  // rAF starvation 兜底:浏览器把后台标签 rAF 降到 ~1Hz 时,
  // 100ms 内 rAF 没回来就 timer 强制 flush(取消已排的 rAF)。
  if (p.capTimer === null) {
    p.capTimer = setTimeout(() => flushPendingOutput(tabId), OUTPUT_COALESCE_RAF_CAP_MS);
  }
}

/// round-141: chunk 是否含 sync-output 帧边界 marker(?2026h/l)。
/// indexOfSeq 定义在本文件 probe 段(function 声明,hoisted)。
function chunkHasSyncMarker(bytes: Uint8Array): boolean {
  return (
    indexOfSeq(bytes, SYNC_2026_H, 0) !== -1 || indexOfSeq(bytes, SYNC_2026_L, 0) !== -1
  );
}

function queueOrWriteOutput(tabId: string, frame: ParserFrame): void {
  const p = getPendingOutput(tabId);
  p.chunks.push(frame);
  p.bytes += frame.bytes.byteLength;
  if (chunkHasSyncMarker(frame.bytes)) {
    p.hasSyncMarker = true;
  }
  if (p.bytes >= OUTPUT_COALESCE_MAX_BYTES) {
    flushPendingOutput(tabId);
    return;
  }
  if (p.hasSyncMarker) {
    // round-141: sync 微帧链模式 — 60ms 静默窗 trailing 合帧,把整条
    // 链合并成一次原子 write(见 OUTPUT_CHAIN_QUIET_MS)。已排的 rAF
    // 取消,否则它会在链中间提前 flush。
    if (p.rafId !== null) {
      cancelAnimationFrame(p.rafId);
      p.rafId = null;
    }
    // round-141 diagnostics: 证明链模式真的在跑(HMR 不会重装 router
    // 单例 —— 没重启 webview 时旧闭包还在跑,这条日志能区分)。
    if (!p.chainModeLogged) {
      p.chainModeLogged = true;
      void appendAppLog("chain-coalesce", "info", {
        tabId: tabId.slice(0, 8),
        quietMs: OUTPUT_CHAIN_QUIET_MS,
        capMs: OUTPUT_CHAIN_CAP_MS,
      }).catch(() => {});
    }
    if (p.quietTimer !== null) {
      clearTimeout(p.quietTimer);
    }
    p.quietTimer = setTimeout(() => flushPendingOutput(tabId), OUTPUT_CHAIN_QUIET_MS);
    if (p.capTimer === null) {
      p.capTimer = setTimeout(() => flushPendingOutput(tabId), OUTPUT_CHAIN_CAP_MS);
    }
    return;
  }
  // rAF 对齐:下一个小节帧前合并 flush。
  scheduleFlush(tabId, p);
}

/**
 * Test-only: synchronously flush the coalescing window (one tab, or
 * all tabs when omitted). Tests that send multiple chunks to the same
 * tab within one 8ms window must call this before asserting on the
 * writer — production relies on the trailing-edge timer instead.
 * @internal
 */
export function __flushPendingOutputForTests(tabId?: string): void {
  if (tabId !== undefined) {
    flushPendingOutput(tabId);
    return;
  }
  for (const id of [...pendingOutputByTab.keys()]) {
    flushPendingOutput(id);
  }
}

/**
 * Test-only: drop ALL coalescing state (pending chunks + quiet/cap
 * timers). Module state would otherwise leak into the next test
 * (queued chunks flushing into a fresh writer mid-test).
 * @internal
 */
export function __resetPendingOutputForTests(): void {
  for (const p of pendingOutputByTab.values()) {
    if (p.rafId !== null) cancelAnimationFrame(p.rafId);
    if (p.capTimer !== null) clearTimeout(p.capTimer);
    if (p.quietTimer !== null) clearTimeout(p.quietTimer);
  }
  pendingOutputByTab.clear();
}

/** Singleton guard — prevent double-install of the shell:output router. */
let shellOutputRouterInstalled = false;

// ─── round-141 diagnostics: sync-frame 边界探针(dev-only)─────────────
// 见 router 里的调用点注释。per-tab 跟踪 ?2026h 打开时间;h 与 l 同
// chunk = atomic 帧(不记日志,只计数),跨 chunk 且 open 时长 >20ms
// 才写 app_log(低频,只有真拆帧才有条目)。tMs 用 performance.now()
// 与 cursor-paint 探针同一时间轴。
const SYNC_2026_H = [0x1b, 0x5b, 0x3f, 0x32, 0x30, 0x32, 0x36, 0x68]; // ESC[?2026h
const SYNC_2026_L = [0x1b, 0x5b, 0x3f, 0x32, 0x30, 0x32, 0x36, 0x6c]; // ESC[?2026l

interface SyncFrameProbeState {
  openAt: number | null;
  atomicFrames: number;
  splitFrames: number;
  longOpenLogged: boolean;
}
const syncFrameProbeByTab = new Map<string, SyncFrameProbeState>();

function indexOfSeq(hay: Uint8Array, needle: number[], from: number): number {
  outer: for (let i = from; i + needle.length <= hay.length; i++) {
    for (let j = 0; j < needle.length; j++) {
      if (hay[i + j] !== needle[j]) continue outer;
    }
    return i;
  }
  return -1;
}

function probeSyncFrameBoundaries(tabId: string, bytes: Uint8Array): void {
  let st = syncFrameProbeByTab.get(tabId);
  if (!st) {
    st = { openAt: null, atomicFrames: 0, splitFrames: 0, longOpenLogged: false };
    syncFrameProbeByTab.set(tabId, st);
  }
  const now = performance.now();
  // 帧长时间不关(可能等 xterm 1000ms sync timeout 被强制 flush):
  // 每个后续 chunk 检查一次,超过 200ms 报一次(每帧只报一次)。
  if (st.openAt !== null && !st.longOpenLogged && now - st.openAt > 200) {
    st.longOpenLogged = true;
    void appendAppLog("sync-frame-long-open", "warn", {
      tabId: tabId.slice(0, 8),
      openMs: Math.round(now - st.openAt),
      tMs: Math.round(now),
    }).catch(() => {});
  }
  let from = 0;
  // 按到达顺序遍历 chunk 内的 h/l 标记
  for (;;) {
    const ih = indexOfSeq(bytes, SYNC_2026_H, from);
    const il = indexOfSeq(bytes, SYNC_2026_L, from);
    if (ih === -1 && il === -1) break;
    if (ih !== -1 && (il === -1 || ih < il)) {
      if (st.openAt === null) {
        st.openAt = now;
        st.longOpenLogged = false;
      }
      from = ih + SYNC_2026_H.length;
    } else {
      if (st.openAt !== null) {
        const openMs = Math.round(now - st.openAt);
        st.openAt = null;
        // openMs≈0: h 与 l 同 chunk(原子帧,正常);>20ms: 帧被
        // 拆到多个事件、跨了至少一个事件循环轮次 —— 值得记录。
        if (openMs > 20) {
          st.splitFrames += 1;
          void appendAppLog("sync-frame-split", "info", {
            tabId: tabId.slice(0, 8),
            openMs,
            chunkBytes: bytes.byteLength,
            splitFrames: st.splitFrames,
            tMs: Math.round(now),
          }).catch(() => {});
        }
      }
      from = il + SYNC_2026_L.length;
    }
  }
}


/** Live output waiting for static history handoff or an xterm writer.
 * Task 6:条目为 ParserFrame,credit 元数据(seq/rawBytes)随字节保留。 */
const scrollbackBuffer = new Map<string, ParserFrame[]>();

/** Both live buffers have a 4 MiB hard cap and drop oldest bytes under pressure.
 * Task 6:cap 可调(测试),淘汰真实发生的瞬间为被淘汰帧 finalize(ACK)。 */
const BUFFER_BYTE_CAP = 4 * 1024 * 1024;
/** Task 6:实际生效的 cap(测试 hook 可调;生产恒为 BUFFER_BYTE_CAP)。 */
let liveBufferByteCap = BUFFER_BYTE_CAP;
const scrollbackBufferBytes = new Map<string, number>();
const pendingSessionBytes = new Map<string, number>();
const bufferCapWarned = new Set<string>();

function pushBoundedChunk(
  buf: ParserFrame[],
  frame: ParserFrame,
  tracker: Map<string, number>,
  key: string,
  label: string,
): void {
  buf.push(frame);
  let total = (tracker.get(key) ?? 0) + frame.bytes.length;
  if (total > liveBufferByteCap) {
    let droppedBytes = 0;
    const droppedFrames: ParserFrame[] = [];
    while (total > liveBufferByteCap && buf.length > 1) {
      const dropped = buf.shift();
      if (!dropped) break;
      total -= dropped.bytes.length;
      droppedBytes += dropped.bytes.length;
      droppedFrames.push(dropped);
    }
    // Task 6:淘汰是实际丢弃 —— 为被淘汰帧 finalize(精确 ACK 其
    // 原始字节),存活帧继续持有 lease。绝不为让数字变小而整批丢。
    for (const dropped of droppedFrames) {
      finalizeDiscardedFrame(dropped);
    }
    if (droppedBytes > 0 && !bufferCapWarned.has(`${label}:${key}`)) {
      bufferCapWarned.add(`${label}:${key}`);
      console.warn(
        `[YH-PTY] ${label} buffer for ${key.slice(0, 8)} exceeded ${liveBufferByteCap} bytes; ` +
          `dropped ${droppedBytes} oldest bytes (writer never attached?)`,
      );
    }
  }
  tracker.set(key, total);
}

/** Buffering ends only after static history and both live sources have drained. */
const bufferingTabs = new Set<string>();

/** One completed handoff per generation; reconnect reset permits the next one. */
const readyTabs = new Set<string>();

/** Bounded plain-text history waiting for a late writer registration. */
const pendingHistory = new Map<string, Uint8Array>();
const pendingHistoryAttempts = new Map<string, number>();
const pendingHistoryDrains = new Map<string, {
  attempt: number;
  completed: Promise<void>;
  resolve: () => void;
}>();

function settlePendingHistoryDrain(paneId: string, attempt?: number): void {
  const pending = pendingHistoryDrains.get(paneId);
  if (!pending || (attempt !== undefined && pending.attempt !== attempt)) return;
  pendingHistoryDrains.delete(paneId);
  pending.resolve();
}

/** Only command dispatch waits for a deferred drain; ordinary D1 completion does not. */
export async function waitForStaticHistoryDrain(
  paneId: string,
  sessionId: string,
): Promise<void> {
  const pending = pendingHistoryDrains.get(paneId);
  if (!pending || !isHistoryAttemptCurrent(paneId, pending.attempt)) return;
  if (findPaneById(useStore.getState().terminal.tabs, paneId)?.pane.sessionId !== sessionId) return;
  await pending.completed;
}

/**
 * Round-92 (user 报告 2026-07-08, follow-up): chunks arriving BEFORE
 * the tab is in the store (典型:createTab 路径,await
 * createShellSession 返回 → tab 加 store 之间的几 ms gap,Tauri
 * 事件循环可能先派发 chunks)被 router 当成 "unknown session" 静
 * 默 drop,user 看到空 tab。修:用 session_id 做 key buffer
 * 这种情况下的 chunks,setActiveXtermRef 注册 writer 时同时
 * drain 跟这个 session_id 绑定的 buffer。
 *
 * 跟 `scrollbackBuffer` (per-tabId) 不同 —— 这个是 per-sessionId,
 * 因为 chunks 到达时我们还不知道 tab.id(只知 session_id)。
 * setActiveXtermRef 通过 tabId 查 store 拿到 session_id,再
 * 来这里 drain。
 */
const pendingChunksBySessionId = new Map<string, ParserFrame[]>();

/**
 * round-126 R3-3 (review): pendingChunksBySessionId 的 orphan entry 上限。
 * router 的 !targetTab 分支本是为 createTab race (tab 还没进 store)
 * 设计的短期 buffer; 但 reconnect/close 拆 session 后, 旧 session 迟到
 * 的 chunk 会按旧 sessionId 重建 entry, 而 drain 按 tab 的"当前"
 * sessionId 查 —— 这些 orphan entry 永远不会被 drain, 每次 reconnect
 * 孤儿一个, unbounded (与 R2-B 的 scanner 泄漏同类)。封顶: entry 数
 * 超过此值时淘汰最老 (Map 保插入序)。32 远大于任何合理的在飞
 * createTab 数, 只裁真正的 orphan。
 */
const PENDING_CHUNKS_MAX_ORPHAN_SESSIONS = 32;
/** Task 6:实际生效的 orphan 上限(测试 hook 可调;生产恒为 32)。 */
let pendingChunksMaxOrphanSessions = PENDING_CHUNKS_MAX_ORPHAN_SESSIONS;

/**
 * Round-111 (revised round-111 review C9): per-session_id OSC 7
 * scanner. The pre-review module-level singleton cross-pollinated
 * interleaved PTY chunks from multiple tabs: tab A's sentinel in
 * chunk 1 (no terminator yet) could be combined with tab B's payload
 * in chunk 2 into a single OSC 7 attributed to the wrong tab. The
 * fix is per-session_id state — each PTY keeps its own `residual`
 * buffer so the scanner's cross-chunk carry is bounded to one PTY's
 * byte stream.
 *
 * Lookups happen both via the live `installShellOutputRouter`
 * callback (chunk has `payload.session_id`) and via the
 * `setActiveXtermRef` drain path (chunk has the tab's `sessionId`
 * from the store). Both paths converge on the same `Map`.
 */
const osc7ScannersBySessionId = new Map<string, Osc7Scanner>();

function getOrCreateOsc7Scanner(sessionId: string): Osc7Scanner {
  let scanner = osc7ScannersBySessionId.get(sessionId);
  if (!scanner) {
    scanner = new Osc7Scanner();
    osc7ScannersBySessionId.set(sessionId, scanner);
  }
  return scanner;
}

/**
 * Round-111 review C9: drop a tab's scanner on close so dead
 * tabs don't pin residual bytes in memory forever. Called from
 * `closeTab` (where the PTY is closed synchronously and we have
 * the session_id ready). Test-only reset is via
 * `__testResetShellOutputRouterForTests`, which clears the entire
 * scanner Map.
 */
export function dropOsc7Scanner(sessionId: string): void {
  osc7ScannersBySessionId.delete(sessionId);
}

/**
 * Round-111 review C6: best-effort merge of every alive tab's HISTFILE
 * into the global `~/.zsh_history`. Idempotent (byte-exact dedup is
 * handled server-side via `append_history_to_global`). Used by:
 *   - the App-quit intercept handler (red X path)
 *   - `requestAppClose` (⌘W + focus not in shell → app close path)
 *
 * Each individual tab's append uses `Promise.allSettled` so a single
 * failing merge does not block the others (the user can't recover a
 * failed merge after window close anyway, and the per-tab HISTFILE
 * remains on disk for a future successful merge).
 *
 * NOTE: macOS ⌘Q bypasses both `onCloseRequested` AND any
 * `requestAppClose` flow. The ⌘Q path needs a Rust-side
 * `tauri::Builder::run(|app, event| ...)` ExitRequested hook to do
 * the merge on the Rust side OR to issue a JS-side IPC before the
 * process exits. Documented in `docs/PRIVACY.md` §5 (per-session
 * JSONL; round-111 review).
 */
// Round-119 review I3 (IMPORTANT): dedupe the merge across
// concurrent close paths (⌘W-not-in-shell + ⌘Q can both fire
// `drainBeforeClose` in the same 100ms). The first call wins;
// subsequent callers await the same in-flight Promise. The
// Rust `MERGE_LOCK` already serializes the actual I/O, but
// JS-side dedupe avoids the extra Promise.allSettled scheduling
// + N duplicate IPC roundtrips. Module-level (one lock per
// module load), so this works across React effect re-runs and
// `await import` paths.
let quitDrainInFlight: Promise<void> | null = null;

// Round-120 self-review F1 fix: per-tab HISTFILE whose
// `append_history_to_global` failed during closeTab (transient
// ENOSPC, iCloud-synced dir lock, etc) is preserved across
// reloads via a localStorage-persisted set. App.tsx boot reads
// this set and passes it as `preserve_tab_ids` to the Rust
// `prune_history_orphans` so the boot-time sweep doesn't delete
// the file. A future successful merge clears the entry.
//
// We use a SEPARATE localStorage key (not the zustand store)
// because:
//   1. The zustand store may be in the middle of a migration
//      during boot; localStorage is unconditionally available.
//   2. The list is only ever read at boot and only ever written
//      from closeTab's catch — no need to be reactive.
const FAILED_MERGE_KEY = "kaya.failedMergeTabIds.v1";

export function loadFailedMergeTabIds(): string[] {
  try {
    const raw = localStorage.getItem(FAILED_MERGE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter((x): x is string => typeof x === "string");
  } catch {
    // Corrupt JSON or localStorage unavailable — treat as empty
    // rather than blocking boot.
    return [];
  }
}

export function addFailedMergeTabId(tabId: string): void {
  try {
    const current = loadFailedMergeTabIds();
    if (current.includes(tabId)) return;
    current.push(tabId);
    localStorage.setItem(FAILED_MERGE_KEY, JSON.stringify(current));
  } catch {
    // localStorage quota / private mode — best-effort only.
  }
}

export function clearFailedMergeTabId(tabId: string): void {
  try {
    const current = loadFailedMergeTabIds();
    if (!current.includes(tabId)) return;
    const next = current.filter((id) => id !== tabId);
    localStorage.setItem(FAILED_MERGE_KEY, JSON.stringify(next));
  } catch {
    // best-effort
  }
}

export async function mergeAllAliveTabHistory(): Promise<void> {
  if (quitDrainInFlight) {
    await jsDebug("mergeAllAliveTabHistory: reusing in-flight drain");
    return quitDrainInFlight;
  }
  quitDrainInFlight = (async () => {
    const { terminal } = useStore.getState();
    // v31: HISTFILE 按 paneId 落盘(closePaneCore/createTab 同键),merge
    // 也按 pane 遍历 —— 单 pane tab 下 paneId 集合与旧 tabId 集合一致。
    const alivePaneIds = terminal.tabs.flatMap((t) =>
      Object.values(t.panes)
        .filter((p) => p.status === "alive")
        .map((p) => p.id),
    );
    await jsDebug(`mergeAllAliveTabHistory alive panes: ${alivePaneIds.join(",")}`);
    if (alivePaneIds.length === 0) return;
    await Promise.allSettled(
      alivePaneIds.map((id) => appendTabHistoryToGlobal(id)),
    );
    await jsDebug("mergeAllAliveTabHistory allSettled done");
  })();
  try {
    await quitDrainInFlight;
  } finally {
    quitDrainInFlight = null;
  }
}

/**
 * round-114 (P0-A) close-paths helper: merge every alive tab's
 * HISTFILE into the global `~/.zsh_history`, then drain the
 * debounced persist buffer so a trailing `set()` during the close
 * survives. Replaces the two-line `mergeAllAliveTabHistory() +
 * flushPersistedState()` pair that was duplicated at App.tsx's
 * `installWindowCloseIntercept` (line ~274) and the ⌘W-non-shell
 * confirmation flow (line ~450).
 *
 * Callers: any future close path that gets added (e.g. the planned
 * Rust-side `tauri::Builder::run` ExitRequested hook for ⌘Q per
 * CLAUDE.md round-111 review C6) should use this helper too so
 * the invariant lives in exactly one place. Forgetting either
 * half leaves a quiet-but-real data loss — see the file flush's
 * 500ms debounce window for the trailing-set case, and
 * `mergeAllAliveTabHistory`'s "kills the in-flight merge" race
 * for the close-tab case.
 *
 * Round-128 (2026-07-20, user-reported "无法关闭"): the whole drain
 * is bounded by `DRAIN_BEFORE_CLOSE_TIMEOUT_MS`. Every caller awaits
 * this helper inside a close path whose Promise resolution gates the
 * actual close (Tauri's async onCloseRequested wrapper only destroys
 * the window after the handler settles). If an
 * `append_history_to_global` IPC ever stalls (disk hang, iCloud-synced
 * dir lock, wedged IPC), an unbounded await would freeze the close
 * itself — the dialog dismisses but the window stays, and re-clicking
 * red X just re-prompts. History merge is best-effort by design (the
 * per-tab HISTFILE stays on disk and re-merges on a later close via
 * the round-120 FAILED_MERGE_KEY preserve list); the user's ability
 * to close the app always wins. 10s is far above p99 merge time
 * (all-settled IPCs appending a few-MB ~/.zsh_history).
 */
export const DRAIN_BEFORE_CLOSE_TIMEOUT_MS = 10_000;

export async function drainBeforeClose(): Promise<void> {
  await jsDebug("drainBeforeClose started");
  let timer: ReturnType<typeof setTimeout> | null = null;
  const timeout = new Promise<void>((resolve) => {
    timer = setTimeout(resolve, DRAIN_BEFORE_CLOSE_TIMEOUT_MS);
  });
  try {
    await Promise.race([
      (async () => {
        // 2026-09-04:analytics 退出补发与 history merge 并列,共享下方
        // race 的 DRAIN_BEFORE_CLOSE_TIMEOUT_MS 硬上限,不单独加超时。
        // flushAnalyticsOnExit 是尽力而为:有在途 flush 时先等其完成,再
        // 补发一轮把等待期间新入队的拍带走;丢拍可接受(统计不阻塞退出)。
        await Promise.allSettled([
          mergeAllAliveTabHistory(),
          flushAnalyticsOnExit(),
          // 2026-10-26(Task 4):云端用量上传的退出补发。与 heartbeat /
          // history 共用下方 race 的 DRAIN_BEFORE_CLOSE_TIMEOUT_MS(10s)
          // 总上限,**不单独加超时** —— 补发失败(allSettled 吞掉)不阻止
          // 退出;未同意 / 未登录 / 已撤销时后端零网络,秒回。
          usageUploadSyncNow(),
        ]);
        // round-115: use the static import (already declared at line 17 via
        // `useStore, flushPersistedState`) instead of `await import("./store")`.
        // store.ts does NOT import terminalTabs.ts back (verified via grep),
        // so there is no actual circular dep to dodge; the dynamic import was
        // a microtask tax on every app-quit path with a misleading comment
        // inviting future refactors to remove the real static import.
        flushPersistedState();
      })(),
      timeout,
    ]);
    await jsDebug("drainBeforeClose settled (merge or timeout)");
  } finally {
    // Merge won the race → cancel the trailing timer so it doesn't
    // fire after the close completed. Timeout won → the merge work
    // keeps running detached (quitDrainInFlight dedupes repeat calls);
    // the per-tab HISTFILE on disk is untouched by abandoning the
    // await, and append writes are temp+rename atomic.
    if (timer) clearTimeout(timer);
  }
}

// ─── Shell:output router ────────────────────────────────────────────────────────

/**
 * EOF → closeOnEof hook wiring. The `installShellOutputRouter` callback is
 * installed at boot and outlives any React component, so it can't directly
 * call the `useTerminalTabs().closeTab` hook function. Instead it calls a
 * module-level handler that `useTerminalTabs()` registers when the hook
 * mounts (and clears via `setCloseOnEofHook(null)` on unmount / hook
 * identity change — see the `setCloseOnEofHook` setter just below).
 *
 * Round-UX: when a PTY emits EOF (user typed `exit`, kernel tore down the
 * session, ssh tunnel died, etc.) we want exactly the ⌘W UX: prompt the
 * user with `confirmCloseTab`, then run the normal `closeTabCore`
 * (history merge / deleteHistory / scrollback cleanup / drop OSC 7 scanner
 * / remove from store / re-focus a neighbor if this was the active tab).
 * The pre-UX behavior — flipping `status: "dead"` and `shellAlive: false`
 * — left the composer unusable until the user dug into Settings to
 * reconnect.
 */
let closeOnEofHook: ((id: string) => void) | null = null;
/**
 * Single-slot setter mirroring `setActiveXtermRef`'s "latest-callback
 * wins" pattern: pass `fn` to install, `null` to clear. Replaces the
 * earlier register/unregister pair — the cleanup callback's effect
 * already clears via `setCloseOnEofHook(null)` on unmount / hook
 * identity change, so the symmetric unregister API was pure surface.
 */
export function setCloseOnEofHook(fn: ((id: string) => void) | null): void {
  closeOnEofHook = fn;
}

// DEV-only e2e 探针(main.tsx `__kayaGrantsHooks__` 同款先例):boot-race
// fallback 只在 closeOnEofHook 为 null 时触发,而正常挂载的 app 永远
// 注册了 hook —— e2e 需要一个入口把 hook 清掉才能驱动该路径。
// 生产 build 不带(import.meta.env.DEV 门)。
if (import.meta.env.DEV) {
  (window as unknown as Record<string, unknown>).__kayaEofHookForTests__ = {
    setCloseOnEofHook,
  };
}

/**
 * Close a PTY session + drop its OSC 7 scanner in the order the
 * round-126 review C9 / REV-9 contract requires: await
 * `closeShellSession` first (so the Tauri IPC resolves and the
 * `shell:output` listener can't deliver another chunk for that
 * sessionId), then free the scanner. Three callers (closeTabCore
 * entry / closeTabCore lateSid / reconnectShell) used to inline
 * this pair with slightly different error-handling drift — one
 * shared helper keeps them in lockstep.
 */
export async function killSessionAndDropScanner(sessionId: string): Promise<void> {
  await closeShellSession(sessionId).catch(() => {});
  dropOsc7Scanner(sessionId);
  clearHostedSession(sessionId);
}

/** 托管会话 UI 静默解绑 + 释放 OSC 7 scanner（不杀宿主进程）。 */
export async function detachSessionAndDropScanner(
  sessionId: string,
  paneId?: string,
): Promise<void> {
  const resolvedPaneId = paneId ?? getHostedPaneForSession(sessionId);
  await trackPaneDetach(resolvedPaneId, detachShellUi(sessionId).catch(() => {}));
  dropOsc7Scanner(sessionId);
  clearHostedSession(sessionId);
}

// ─── Task 3 (mem-leak) + Task 4: 旧/失败 session 的有界异步回收 owner ────────
//
// 根因:下方 router 的 boot-race fallback(最后一个 tab 的最后一个 pane EOF
// 且 closeOnEofHook 未注册)保留 dead tab,但同步把 pane.sessionId 清成 ""
// 且从不 closeShellSession(旧 ID)—— Rust 注册表条目与其持有的句柄 /
// init-dir 失去前端身份。同步 dead-flip 本身必须保留(去重后续 EOF、
// pending/prewarm 语义依赖 dead + 空 sessionId),所以回收转交给非阻塞
// owner:
//   - fallback / parser 失败入口处按**值**捕获旧 sessionId(dead-flip 后
//     pane 上已读不到),owner 只 close 这个字面量,绝不 reread
//     pane.sessionId —— 迟到结果 / 重试不得影响 reconnect 后的新 session;
//   - 按 **session ID** 去重,绝不用 paneId:同一 pane 可以先后完成
//     EOF/reconnect/EOF 多代,每个不同的旧 ID 都需要自己独立的
//     exactly-once 回收链;同一旧 ID 的重复 EOF / 重复 parser 失败 / 在途
//     有意关闭不得叠加第二个 owner;
//   - 最多 3 次尝试(初次 + 2 次重试),reject 后 1s / 3s backoff;
//     成功或最终失败后摘除 owner,并按 round-126 C9 的 close-then-drop
//     顺序 drop 对应 session 的 OSC 7 scanner;
//   - 最终失败只留一条零内容诊断(DEV console.warn + 生产可见的计数型
//     app log),不无限重试,异常不得抛穿同步事件路由;
//   - EOF 与 parser 两条来源的 tag / 计数**分开**(parser 绝不误标 EOF,
//     旧 EOF tag `eof-fallback-close-failed` 与其计数口径保持兼容)。
interface SessionCloseOwner {
  attempts: number;
  timer: ReturnType<typeof setTimeout> | null;
  kind: "eof" | "parser";
  paneId?: string;
  cancelled?: boolean;
}
const sessionCloseOwners = new Map<string, SessionCloseOwner>();
const SESSION_CLOSE_MAX_ATTEMPTS = 3;
const SESSION_CLOSE_RETRY_BACKOFF_MS = [1000, 3000] as const;
/** EOF fallback 最终失败累计:只作零内容诊断的计数字段(2026-11-15)。 */
let eofFallbackCloseFailures = 0;
/** parser 失败 close 最终失败累计:与 EOF 分开计数(2026-11-21 Task 4)。 */
let parserCloseFailures = 0;

/**
 * 登记一条有界 close 回收链(按 session ID 去重)。`kind` 只决定最终
 * 失败诊断的 tag / 计数来源,close 行为本身两种来源完全一致。
 */
function scheduleSessionClose(sessionId: string, kind: "eof" | "parser"): void {
  if (!sessionId) return; // 空 ID(重复 EOF 命中已 dead 的 pane)不建 owner
  if (sessionCloseOwners.has(sessionId)) return; // session-ID 去重
  const owner: SessionCloseOwner = {
    attempts: 0,
    timer: null,
    kind,
    paneId: kind === "parser" ? getHostedPaneForSession(sessionId) : undefined,
  };
  sessionCloseOwners.set(sessionId, owner);
  // 非阻塞:同步事件路由立即返回,close 的 await 在 owner 链内消化。
  void runSessionCloseAttempt(sessionId, owner);
}

function cancelPendingHostedDetachesForPane(paneId: string): string[] {
  const sids: string[] = [];
  for (const [sid, owner] of sessionCloseOwners) {
    if (owner.kind === "parser" && owner.paneId === paneId) {
      owner.cancelled = true;
      if (owner.timer !== null) {
        clearTimeout(owner.timer);
        owner.timer = null;
      }
      sessionCloseOwners.delete(sid);
      sids.push(sid);
    }
  }
  return sids;
}

/** EOF boot-race fallback 的旧 session 回收(Task 3 语义不变)。 */
function scheduleEofFallbackClose(sessionId: string): void {
  scheduleSessionClose(sessionId, "eof");
}

async function runSessionCloseAttempt(
  sessionId: string,
  owner: SessionCloseOwner,
): Promise<void> {
  const hostedParserDetach =
    owner.kind === "parser" && (Boolean(owner.paneId) || isHostedSession(sessionId));
  try {
    if (hostedParserDetach) {
      await trackPaneDetach(owner.paneId, detachShellUi(sessionId));
    } else {
      await closeShellSession(sessionId);
    }
  } catch {
    if (owner.cancelled) return;
    owner.attempts += 1;
    if (
      owner.attempts < SESSION_CLOSE_MAX_ATTEMPTS &&
      (!owner.paneId || Boolean(findPaneById(useStore.getState().terminal.tabs, owner.paneId)))
    ) {
      owner.timer = setTimeout(() => {
        owner.timer = null;
        if (!owner.cancelled) void runSessionCloseAttempt(sessionId, owner);
      }, SESSION_CLOSE_RETRY_BACKOFF_MS[owner.attempts - 1] ?? 3000);
      return;
    }
    // 最终失败:零内容诊断(无 payload / 正文 / session id / raw error),
    // 随后摘掉 owner。2026-11-15:除 DEV console.warn 之外再落一条**生产
    // 可见**的计数型 app log —— 旧实现生产环境完全没有信号,旧 session 的
    // Rust 注册表条目与其句柄是否残留无法从现场判断。payload 只有计数
    // (尝试次数 + 累计失败次数),不带 session id / 路径 / 正文。
    if (owner.kind === "parser") {
      parserCloseFailures += 1;
      void appendAppLog("parser-close-failed", "warn", {
        attempts: owner.attempts,
        failures: parserCloseFailures,
      }).catch(() => {});
      if (import.meta.env.DEV) {
        console.warn("[parser-close] close failed after bounded retries");
      }
    } else {
      eofFallbackCloseFailures += 1;
      void appendAppLog("eof-fallback-close-failed", "warn", {
        attempts: owner.attempts,
        failures: eofFallbackCloseFailures,
      }).catch(() => {});
      if (import.meta.env.DEV) {
        console.warn("[eof-fallback] close old session failed after bounded retries");
      }
    }
  }
  sessionCloseOwners.delete(sessionId);
  dropOsc7Scanner(sessionId);
  clearHostedSession(sessionId);
}

/** 测试专用:EOF-fallback 最终 close 失败的累计次数(零内容计数)。 */
export function __eofFallbackCloseFailuresForTests(): number {
  return eofFallbackCloseFailures;
}

/** 测试专用:parser 失败 close 最终失败的累计次数(零内容计数)。 */
export function __parserCloseFailuresForTests(): number {
  return parserCloseFailures;
}

/** 测试专用:返回在途 close owner(EOF + parser 共用)的 session ID 列表。 */
export function __eofFallbackCloseOwnersForTests(): string[] {
  return [...sessionCloseOwners.keys()];
}

/** 测试专用:某 session 的 OSC 7 scanner 是否仍存在(close-then-drop 断言用)。 */
export function __hasOsc7ScannerForTests(sessionId: string): boolean {
  return osc7ScannersBySessionId.has(sessionId);
}

// v2.0.1 ⌘W 双弹窗根因修复:「有意关闭中」的 pane 集合。
// closePaneCore/closeTabCore 先 `await killSessionAndDropScanner` 杀掉
// 会话、后从 store 移除 pane —— 而 PTY dispatcher 在 master 关闭(含
// 主动 kill)时同样发 `kind:"eof"`,与用户键入 `exit` 的 EOF 无法区分
// (dispatcher.rs:EOF = reader channel 断开)。kill 触发的 eof 在 store
// 移除之前到达 router,EOF 分支按「用户 exit」走 closeOnEofHook →
// confirmClosePane,同一关闭动作弹出第二个确认框(真机实证:
// ~/.kaya/logs 2026-08-19 22:49,dialog 1 确认后 15ms dialog 2 打开,
// 连续 3 轮 blur/focus)。登记后 EOF 分支直接放行 —— 清理与 store
// 移除由 in-flight 的 closePaneCore/closeTabCore 自己完成。finally
// 里摘除:store 移除后迟到的 eof 由 findPaneById miss 兜底。
const intentionalClosePanes = new Set<string>();

// 2026-10-30:关 pane 只改变布局；后续 RO 由统一尺寸协调器处理。
// 不打清屏标记，避免向仍存活的 PTY 字节流插入本地 ED2/H。

/**
 * v31: pane 级清理(closeTabCore / closePaneCore 共用)——kill PTY +
 * drop OSC 7 scanner → merge HISTFILE 进全局 → deleteScrollback →
 * deleteHistory(仅 merge 成功)→ resetScrollbackState。所有磁盘/IPC
 * 键都是 paneId(HISTFILE / scrollback log 的 per-tab 命名在 v31 起
 * 按 pane 计;单 pane tab 下 paneId 与旧 tabId 相同,磁盘布局不变)。
 */
async function cleanupPaneSessionAndFiles(pane: TerminalPane): Promise<void> {
  const hadHostedBackend =
    isSurvivingHostedPane(pane.id) ||
    (Boolean(pane.sessionId) && isHostedSession(pane.sessionId));
  const cancelledDetachSids = cancelPendingHostedDetachesForPane(pane.id);
  await awaitPendingPaneDetaches(pane.id);
  const sidsToKill = new Set<string>(cancelledDetachSids);
  if (pane.sessionId) sidsToKill.add(pane.sessionId);
  for (const sid of sidsToKill) {
    await killSessionAndDropScanner(sid);
  }
  await awaitPendingPaneDetaches(pane.id);
  if (hadHostedBackend || isSurvivingHostedPane(pane.id)) {
    // 若并发 detach 将会话轮换为 detached-* 或窗格从未挂载，按 paneId 幂等补杀宿主会话。
    await closeShellSession(pane.id).catch(() => {});
  }
  removeLivePaneId(pane.id);
  let mergeSucceeded = false;
  try {
    await appendTabHistoryToGlobal(pane.id);
    clearFailedMergeTabId(pane.id);
    mergeSucceeded = true;
  } catch (e) {
    if (import.meta.env.DEV) {
      console.warn("[round-111] append_history_to_global failed for pane", pane.id, e);
    }
    addFailedMergeTabId(pane.id);
  }
  deleteScrollback(pane.id).catch((e) => {
    if (import.meta.env.DEV) {
      console.warn("[scrollback] delete failed for pane", pane.id, e);
    }
  });
  if (mergeSucceeded) {
    deleteHistory(pane.id).catch((e) => {
      if (import.meta.env.DEV) {
        console.warn("[round-113] delete_history failed for pane", pane.id, e);
      }
    });
  }
  resetScrollbackState(pane.id);
}

/**
 * 2026-08-20 tab/pane 失配修复:授权镜像 / 未决授权请求 / waiting 角标 /
 * agent 绑定的 key 都是 paneId(Rust wire 的 tab_id 实为 paneId,v31 起
 * 每 pane 独立 PTY)。pane 生命周期终点(closePaneCore 与 closeTabCore →
 * removeTabAndRefocusNeighbor 共用)按 paneId 清理这些镜像 —— 此前按
 * tab.id 清,split pane / 新 tab 下全部落空,关 pane 后残留僵尸授权、
 * 孤儿对账复活死 pane 的卡、chat 头部残留「已绑定」。
 * 各 remove* 对不存在的 key 幂等;removeInteractionNotice 只翻 badge
 * (保留 msgId 映射,迟到的 resolved 仍能翻卡片终态,见
 * interactionNotices.ts 的契约注释)。
 */
async function dropPaneAgentMirrors(paneId: string): Promise<void> {
  removeGrant(paneId);
  removePendingGrantRequest(paneId);
  removeInteractionNotice(paneId);
  // 2026-09-14 复审 round-2 Important-2:运行中 agent 状态栏条目同键
  // 清理 —— watcher 对 tab-gone 刻意不发 agent_exited(见
  // interaction_watch.rs),不摘就残留幽灵卡片到下一次 snapshot。
  removeRunningAgent(paneId);
  // 2026-09-21 死 pane 修复:pane 关闭 = 实例死亡,但 watcher 对
  // tab-gone 刻意不发 agent_exited(上行注释)—— 队列条目走同一出口:
  // running 归位(attempts+1,达上限落 failed)+ 清实例指针,否则钉着
  // 死 pane 的条目永远等不到时机、派发会写死 pane。
  await normalizeTodoListOnAgentExit(paneId, i18n.t("chat:queue.paneClosed"));
  // 2026-08-18 review 缺陷 #4 的 pane 级对应:被绑定的 pane 关闭后清
  // agentTarget + 一次性切换便签(绑定快照的 tabId 实为 paneId)。
  const st = useStore.getState();
  if (st.agentTarget?.tabId === paneId) {
    st.setAgentTarget(null);
    st.setPendingAgentTargetNote(null);
  }
}

/**
 * v31: 整 tab 从 store 移除 + active 时切邻居 tab(closeTabCore 与
 * closePaneCore 的「树删空」分支共用)。邻居选择/activeTabId/shellAlive
 * 语义与 v22-30 完全一致。`refocus` 拿到的是邻居 **tabId**(selectTab
 * 内部会解析它的 activePaneId 做 DOM focus)。
 */
async function removeTabAndRefocusNeighbor(
  postClose: ReturnType<typeof useStore.getState>,
  id: string,
  refocus?: (neighborTabId: string) => void,
): Promise<void> {
  const freshTabs = postClose.terminal.tabs;
  // 2026-08-20 tab/pane 失配修复:授权/未决请求/waiting/绑定的 key 是
  // paneId —— 先记下被关 tab 的全部 paneId,移除 tab 后逐一按 pane 清。
  const closingPaneIds = Object.keys(
    freshTabs.find((t) => t.id === id)?.panes ?? {},
  );
  const remaining = freshTabs.filter((t) => t.id !== id);
  postClose.setTerminalTabs(remaining);
  // P1 (2026-08-16): tab 关闭时清掉前端授权镜像(Rust 侧 grant
  // 由 close_shell_session 清理,这里是角标数据源)。
  // round-2 review Important-2: 未决授权请求也要清 —— 否则僵尸条目在
  // 下一次 messages 重置时被孤儿对账复活成一张指向死 tab 的卡。
  // B 工作流(2026-08-16): 同理清交互等待角标镜像;卡片由 watcher 的
  // tab-gone resolved 事件翻终态。
  // 2026-08-18 review 缺陷 #4:被绑定的 pane 关闭后清 agentTarget ——
  // 否则 chat 头部残留「已绑定」,直到下次转发被 Rust 侧 fail-closed
  // 拒绝才清(同分支顺手清一次性切换便签)。
  for (const paneId of closingPaneIds) await dropPaneAgentMirrors(paneId);
  // 内存修复(2026-09-19):fittedPtySizeByTabId(prewarm 代理尺寸,按
  // tabId 记录)此前没有任何删除点,关 tab 只增不减。tab 整棵移除的
  // 统一出口就在这里,顺带摘除;若被删的恰是「全局最近记录」,把
  // lastFittedTabId 让给任一存活 tab(没有则置 null,
  // getLastFittedPtySize 自然回落到「无代理尺寸 → 放弃预热」)。
  fittedPtySizeByTabId.delete(id);
  if (lastFittedTabId === id) {
    lastFittedTabId = fittedPtySizeByTabId.keys().next().value ?? null;
  }
  if (postClose.terminal.activeTabId === id) {
    const idx = freshTabs.findIndex((t) => t.id === id);
    const neighbor = remaining[idx] ?? remaining[idx - 1] ?? null;
    postClose.setActiveTabId(neighbor?.id ?? "");
    if (remaining.length === 0) {
      postClose.setShellAlive(false);
    } else if (neighbor && refocus) {
      refocus(neighbor.id);
    }
  }
}

/**
 * Module-level close-tab body. Same as `useTerminalTabs().closeTab`
 * (对 tab 的每个 pane 依序跑 cleanupPaneSessionAndFiles:history merge →
 * deleteHistory → closeShellSession → drop OSC 7 scanner → scrollback
 * cleanup)→ 整 tab 从 store 移除 → if active, swap to a neighbor and
 * call `refocus(neighborId)` so the caller can re-focus the xterm overlay.
 *
 * Lifting the body out of the hook lets the EOF handler in
 * `installShellOutputRouter` drive the same flow without going through
 * React. `refocus` is optional — the hook path passes `selectTab` (which
 * does the focus RAF); the EOF path omits it (the user's next click
 * will refocus naturally; no programmatic focus stealing from a non-user
 * trigger).
 */
export async function closeTabCore(
  id: string,
  refocus?: (neighborTabId: string) => void,
): Promise<void> {
  const freshState = useStore.getState();
  const currentTabs = freshState.terminal.tabs;
  const tab = currentTabs.find((t) => t.id === id);
  if (!tab) return;
  // v31: 逐 pane 清理。leafIds 保布局序;panes map 缺条目(corrupt
  // state)时跳过该 leaf,不阻塞其余 pane。
  const panes = leafIds(tab.layout)
    .map((paneId) => tab.panes[paneId])
    .filter((p): p is TerminalPane => p !== undefined);
  // v2.0.1: 逐 pane kill 期间到达的 eof 会被 router 误判为用户 exit 再弹
  // 一次确认(TabStrip × 同款双弹窗)—— 登记「有意关闭」,EOF 分支跳过
  // (见 intentionalClosePanes 注释)。
  for (const pane of panes) intentionalClosePanes.add(pane.id);
  try {
    for (const pane of panes) {
      await cleanupPaneSessionAndFiles(pane);
    }
    // round-126 R4 / round-131 late-sessionId guard:post-await 在同一个
    // 同步块里 read lateSid + remove。cleanup 的多个 await 期间 in-flight
    // D1 可能完成 setPaneSessionId 给某 pane 安上新 sessionId —— 移除出
    // store 后该 PTY 无人持有会泄漏,这里补关。
    //
    // v31 / Task 6(Task 3 deferred minor 修复):差集基于 freshTab 的
    // **当前** panes,而非 entry 快照的 leafIds —— close 期间并发
    // splitPane 插入的新 pane 不在 entry 快照里,但它的 D1 同样可能在
    // cleanup await 期间完成并安上 sessionId。entrySids 查不到的新 pane
    // 按 `sid !== undefined` 命中补关;entry pane 保持原语义(只有
    // sessionId 相对快照发生变化才算 late,未变的已在 cleanup 里关过)。
    const postClose = useStore.getState();
    const freshTab = postClose.terminal.tabs.find((t) => t.id === id);
    const entrySids = new Map(panes.map((p) => [p.id, p.sessionId]));
    const lateSids = Object.values(freshTab?.panes ?? {})
      .filter((p) => !!p.sessionId && p.sessionId !== entrySids.get(p.id))
      .map((p) => p.sessionId);
    await removeTabAndRefocusNeighbor(postClose, id, refocus);
    for (const lateSid of lateSids) {
      await killSessionAndDropScanner(lateSid);
    }
    const closedPaneIds = new Set([
      ...panes.map((p) => p.id),
      ...Object.keys(freshTab?.panes ?? {}),
    ]);
    for (const pid of closedPaneIds) {
      if (isSurvivingHostedPane(pid)) {
        await closeShellSession(pid).catch(() => {});
      }
      removeLivePaneId(pid);
    }
  } finally {
    for (const pane of panes) intentionalClosePanes.delete(pane.id);
  }
}

/**
 * v31: pane 级关闭(closeTabCore 的 pane 版)。清理该 pane 的
 * PTY/history/scrollback(同 cleanupPaneSessionAndFiles),然后从
 * tab.layout removeLeaf + delete panes[paneId]:
 *   - 树删空(null)→ 移除整个 tab 并做邻居 tab 切换(与 closeTabCore
 *     同一 helper,单 pane tab 下行为与旧 closeTab 完全等价);
 *   - 树非空 → 若关的是 active pane,activePaneId 让给
 *     siblingLeafId(旧树, paneId) ?? firstLeafId(新树);关的是非
 *     active pane 时 activePaneId 不动(对齐「关非 active tab 不改
 *     activeTabId」的既有语义)。
 * late-sessionId guard 同 closeTabCore(D1 在清理 await 期间完成的
 * 补关)。
 */
export async function closePaneCore(
  paneId: string,
  refocus?: (neighborTabId: string) => void,
): Promise<void> {
  const freshState = useStore.getState();
  const found = findPaneById(freshState.terminal.tabs, paneId);
  if (!found) return;
  const { tab, pane } = found;
  // 2026-09-02:关闭前快照 —— 被关 pane 是否是 tab 的 active pane 且其
  // overlay 正持有 DOM 焦点。cleanup 的 await 之后 DOM 已卸载,焦点回落
  // <body>,这两个事实必须提前记(wasFocused 防止从 chat composer /
  // 其它输入处抢焦 —— 只有键盘本来就落在被关 pane 上才补焦点)。
  // 耦合注意(F7):经确认框关闭的路径里,wasFocused 成立依赖
  // ConfirmDialog 的焦点恢复(关弹窗时把焦点还给之前聚焦的 overlay)
  // 先于本快照执行 —— 否则焦点已在 <body>,这里会误判「未聚焦」不补焦。
  const wasActivePane = tab.activePaneId === paneId;
  const wasFocused =
    document.activeElement instanceof HTMLTextAreaElement &&
    document.activeElement.matches(
      `textarea.terminal-overlay[data-pane-id="${CSS.escape(paneId)}"]`,
    );
  // v2.0.1: kill 会话先于 store 移除,kill 触发的 eof 会被 router 误判为
  // 用户 exit 再弹一次确认(⌘W 双弹窗根因)—— 登记「有意关闭」,EOF
  // 分支跳过(见 intentionalClosePanes 注释)。
  intentionalClosePanes.add(paneId);
  try {
    await cleanupPaneSessionAndFiles(pane);
    // 2026-08-20 tab/pane 失配修复:pane 级清理 —— 授权镜像/未决请求/
    // waiting 角标/绑定都按 paneId 清(树删空分支的
    // removeTabAndRefocusNeighbor 会对同一 paneId 再清一次,幂等)。
    await dropPaneAgentMirrors(paneId);
    const postClose = useStore.getState();
    const freshTabs = postClose.terminal.tabs;
    const freshTab = freshTabs.find((t) => t.id === tab.id);
    const lateSid = freshTab?.panes[paneId]?.sessionId;
    if (freshTab) {
      const newLayout = removeLeaf(freshTab.layout, paneId);
      if (newLayout === null) {
        await removeTabAndRefocusNeighbor(postClose, tab.id, refocus);
      } else {
        const newPanes = { ...freshTab.panes };
        delete newPanes[paneId];
        const keepActive =
          freshTab.activePaneId !== paneId &&
          newPanes[freshTab.activePaneId] !== undefined;
        const nextActivePaneId = keepActive
          ? freshTab.activePaneId
          : (siblingLeafId(freshTab.layout, paneId) ?? firstLeafId(newLayout));
        postClose.setTerminalTabs(
          freshTabs.map((t) =>
            t.id === tab.id
              ? {
                  ...t,
                  layout: newLayout,
                  panes: newPanes,
                  activePaneId: nextActivePaneId,
                }
              : t,
          ),
        );
        // 2026-09-02:被关 pane 是原 active 且焦点在它上面 —— unmount 后
        // 焦点回落 <body>,键盘输入断流。rAF 等 React commit 出新 DOM 后
        // 把焦点还给新 active pane 的 overlay(模式同 selectTab 的 rAF
        // focus;新 activePaneId 就是 siblingLeafId 选出的临近 pane)。
        if (wasActivePane && wasFocused) {
          const focusPaneId = nextActivePaneId;
          requestAnimationFrame(() => {
            // F7(2026-09-02 review):rAF 回调内复核焦点 —— cleanup 的
            // await 窗口内用户可能已把焦点移进 composer / 其它 input,
            // 此时不抢;只有焦点是 <body>(unmount 自然回落)或仍挂在
            // 被关 pane 的残留 overlay 上才补焦。
            const active = document.activeElement;
            const shouldRefocus =
              active === null ||
              active === document.body ||
              (active instanceof HTMLTextAreaElement &&
                active.matches(
                  `textarea.terminal-overlay[data-pane-id="${CSS.escape(paneId)}"]`,
                ));
            if (!shouldRefocus) return;
            document
              .querySelector<HTMLTextAreaElement>(
                `textarea.terminal-overlay[data-pane-id="${CSS.escape(focusPaneId)}"]`,
              )
              // preventScroll 对齐 selectTab(terminalTabs.ts 的 rAF focus)
              ?.focus({ preventScroll: true });
          });
        }
      }
    }
    if (lateSid && lateSid !== pane.sessionId) {
      await killSessionAndDropScanner(lateSid);
    }
    if (isSurvivingHostedPane(paneId)) {
      await closeShellSession(paneId).catch(() => {});
    }
    removeLivePaneId(paneId);
  } finally {
    intentionalClosePanes.delete(paneId);
  }
}

// ─── v33: 关最后一个 tab = 关 app ────────────────────────────────────────────
//
// v33 (2026-08-18): kaya 是 terminal —— 零 tab 的窗口是僵尸态(黑屏 +
// shellAlive=false + Settings 重连必然报 "no pane to reconnect"),没有存在
// 意义。三个 UI 关闭入口(⌘W focus-in-shell / TabStrip × / EOF hook)在
// 目标是「最后一个 tab 的最后一个 pane」时路由到 confirmAndCloseApp,
// 而不是 closePane/closeTab —— iTerm2 / WezTerm / VS Code 同款语义:
// 最后一个 tab 就是窗口本身。
//
// 边界与反模式:
//   - closePaneCore/closeTabCore 本体【不】做此特判 —— 它们是纯业务逻辑。
//     EOF boot-race fallback(router 里 closeOnEofHook 未注册时)此前直接
//     closePaneCore,v33 review 后加守卫:最后一个 pane 改翻 dead 标记
//     (tab 保留、可重连),其余 pane 仍走 closePaneCore 正常移除。
//   - 不做「关掉就自动补一个新 tab」:shell 启动即退(坏的 .zshrc / 失效
//     路径)时会变成无限 spawn PTY 死循环;用户故意关掉的 shell 也不该被
//     重开(migrate 保持 dead→dead 不自动复活是同一考量)。
//   - confirmAndCloseApp 不移除 tab —— 与红 X 关窗一致:drain 后直接退,
//     下次启动 restore(scrollbackPersistence 开启时内容也回来)。

/** 该 pane 是否最后一个 tab 的最后一个 pane(关掉它 = 零 tab)。 */
export function isLastPaneOfLastTab(paneId: string): boolean {
  const { tabs } = useStore.getState().terminal;
  if (tabs.length !== 1) return false;
  const only = tabs[0]!;
  return (
    only.panes[paneId] !== undefined && Object.keys(only.panes).length === 1
  );
}

/** 该 tab 是否最后一个 tab(TabStrip × 整 tab 关闭用,不管 pane 数)。 */
export function isLastTab(tabId: string): boolean {
  const { tabs } = useStore.getState().terminal;
  return tabs.length === 1 && tabs[0]!.id === tabId;
}

// v2.0.1: 屏上当前打开的是否「app 级关闭确认」(由 askAppCloseConfirm
// 打开)。close-requested handler 的去重靠它区分:同一次关闭手势重复
// 触发的 handler 实例看到屏上已是 app 关闭框 → intercept 不重弹(双
// 弹窗止血);屏上是 tab 关闭 / logout 等其它确认框 → 放行,askConfirm
// 的「最新者优先」singleton 语义自然替换它(红 X 的关闭意图不被静默
// 吞掉 —— review Important-1)。
// 刻意用布尔而非计数器:两个 askAppCloseConfirm 重叠时(如 app 确认
// 打开期间再按 ⌘W not-in-shell),先到者被 singleton resolve(false)
// 后其 finally 会瞬时把 flag 清为 false —— 此窗口内红 X 走「替换」
// 而非「intercept」,后果仅是 dialog 换一次(无吞没,与下方 Known
// race 注释同族),终态必归 false。
let appCloseConfirmOpen = false;

/** 屏上是否正开着 app 级关闭确认(见上)。 */
export function isAppCloseConfirmOpen(): boolean {
  return appCloseConfirmOpen;
}

/** app 级关闭确认(「退出 kaya」)。confirmAndCloseApp 与 App.tsx 的
 *  close-requested handler 共用,保证 flag 覆盖两条入口。 */
export async function askAppCloseConfirm(): Promise<boolean> {
  appCloseConfirmOpen = true;
  try {
    const hostStatus = getPtyHostStatus();
    const hostedCount =
      hostStatus.mode !== "in_process" ? hostStatus.live_sessions : 0;
    return await askConfirm({
      message:
        hostedCount > 0
          ? i18n.t("app.confirmCloseHosted", { count: hostedCount })
          : i18n.t("app.confirmClose"),
      title: "kaya",
      position: "app-center",
    });
  } finally {
    appCloseConfirmOpen = false;
  }
}

/** 显式终止全部托管后台终端并同步前端窗格/Agent 镜像（供 Settings 调用）。 */
export async function stopAllHostedTerminals(): Promise<number> {
  const hostedPaneIds = new Set<string>();
  const hostedSessionsByPane = new Map<string, Set<string>>();
  const recordHostedPane = (paneId: string, sessionId?: string) => {
    hostedPaneIds.add(paneId);
    if (sessionId) {
      let set = hostedSessionsByPane.get(paneId);
      if (!set) {
        set = new Set();
        hostedSessionsByPane.set(paneId, set);
      }
      set.add(sessionId);
    }
  };
  const collectHostedSnapshot = () => {
    for (const tab of useStore.getState().terminal.tabs) {
      for (const pane of Object.values(tab.panes)) {
        if (
          isSurvivingHostedPane(pane.id) ||
          (Boolean(pane.sessionId) && isHostedSession(pane.sessionId))
        ) {
          recordHostedPane(pane.id, pane.sessionId || undefined);
        }
      }
    }
  };

  collectHostedSnapshot();
  const stopped = await ptyHostShutdownAll();
  // 在清空本地托管镜像前复采一次，捕获 await 期间刚落地的在途 D1 会话。
  collectHostedSnapshot();
  clearAllHostedSessions();
  const postStatus = await refreshPtyHostStatus();
  const stillLive = new Set(
    postStatus.mode !== "in_process" ? postStatus.live_pane_ids : [],
  );
  const stoppedPaneIds = [...hostedPaneIds].filter((pid) => !stillLive.has(pid));

  if (stoppedPaneIds.length > 0) {
    const stoppedSet = new Set(stoppedPaneIds);
    for (const paneId of stoppedPaneIds) {
      const sids = hostedSessionsByPane.get(paneId) ?? new Set<string>();
      for (const sid of cancelPendingHostedDetachesForPane(paneId)) {
        sids.add(sid);
      }
      if (sids.size > 0) {
        for (const sid of sids) {
          dropOsc7Scanner(sid);
          resetScrollbackState(paneId, sid);
        }
      } else {
        resetScrollbackState(paneId);
      }
    }
    const st = useStore.getState();
    let anyAliveRemaining = false;
    const nextTabs = st.terminal.tabs.map((tab) => {
      let tabChanged = false;
      const nextPanes = { ...tab.panes };
      for (const [pid, pane] of Object.entries(tab.panes)) {
        if (stoppedSet.has(pid) && pane.status === "alive") {
          nextPanes[pid] = { ...pane, status: "dead", sessionId: "" };
          tabChanged = true;
        } else if (pane.status === "alive") {
          anyAliveRemaining = true;
        }
      }
      return tabChanged ? { ...tab, panes: nextPanes } : tab;
    });
    st.setTerminalTabs(nextTabs);
    if (!anyAliveRemaining) st.setShellAlive(false);
    for (const paneId of stoppedPaneIds) {
      await dropPaneAgentMirrors(paneId);
    }
  }
  return stopped;
}

let quitStopAllInFlight = false;

/** 「退出并结束所有终端」流程是否在途（供 App.tsx 菜单路由去重，避免重入 confirmLeave）。 */
export function isQuitStopAllInFlight(): boolean {
  return quitStopAllInFlight;
}

/** 原生菜单「退出并结束所有终端」(⌥⌘Q)：确认 → drain → 终止全部托管后台终端 → 退出。 */
export async function confirmAndQuitStopAllTerminals(): Promise<void> {
  if (quitStopAllInFlight) return;
  quitStopAllInFlight = true;
  try {
    const status = await refreshPtyHostStatus();
    const count = status.mode !== "in_process" ? status.live_sessions : 0;
    appCloseConfirmOpen = true;
    let ok = false;
    try {
      ok = await askConfirm({
        message:
          count > 0
            ? i18n.t("app.confirmQuitStopAll", { count })
            : i18n.t("app.confirmQuitStopAllEmpty"),
        title: "kaya",
        position: "app-center",
      });
    } finally {
      appCloseConfirmOpen = false;
    }
    if (!ok) return;
    await drainBeforeClose();
    try {
      await ptyHostShutdownAll();
      clearAllHostedSessions();
    } catch (e) {
      void jsDebug(
        `confirmAndQuitStopAllTerminals shutdown_all failed: ${e instanceof Error ? e.message : String(e)}`,
      );
      toast.error(i18n.t("app.quitStopAllFailed"));
      return;
    }
    await appExitAfterMerge();
  } catch (e) {
    void jsDebug(
      `confirmAndQuitStopAllTerminals failed: ${e instanceof Error ? e.message : String(e)}`,
    );
  } finally {
    quitStopAllInFlight = false;
    resetKeyboardClosePending();
  }
}

/**
 * 「关最后一个 tab」的确认 + 关 app 流程:弹 app 级确认(措辞是退出
 * kaya,不是关 tab —— 用户需要知道整个 app 会退)→ drainBeforeClose
 * (HISTFILE merge + persist flush,与红 X / ⌘W-not-in-shell 路径同一个
 * drain)→ requestAppClose(destroy 窗口,不经 close-requested,无递归)。
 *
 * finally 里 resetKeyboardClosePending:与 tabCloseConfirm 的 round-91
 * 修复同理 —— ⌘W 入口在弹 confirm 前已 markKeyboardClosePending,用户
 * resolve(无论 OK/Cancel)后 flag 必须立刻清,否则 200ms 窗口内改点 X
 * 会被误按 ⌘W 拦截语义处理。
 *
 * Known race(v33 review,有意保留):confirm 打开期间再按一次 ⌘W,
 * askConfirm 的 singleton 语义会先 resolve(false) 掉第一个 dialog
 * (confirmDialog.ts),其 finally 把第二次 ⌘W 刚 set 的 flag 清掉。
 * (v2.0.1 注:菜单 Close Window 移除后已【无】trailing native
 * close-requested,下面这条分支成为历史描述;flag 是 legacy 安全网。)
 * trailing native close-requested 于是落到 X 按钮分支再弹一个相同的
 * app confirm —— 用户看到 dialog 换一次,无数据丢失(drain 两条路径
 * 都跑)。tab 级 confirm 有同款行为(pre-existing);不要试图通过去掉
 * finally reset 来"修"它,那会重新引入 round-91 的 X 按钮误拦截。
 */
export async function confirmAndCloseApp(): Promise<void> {
  try {
    const ok = await askAppCloseConfirm();
    if (!ok) return;
    await drainBeforeClose();
    await requestAppClose();
  } catch (e) {
    // drain/requestAppClose 异常不能变成 unhandled rejection(三个入口
    // 都是 `void confirmAndCloseApp()`)—— 记录后窗口保持打开,用户可
    // 经红 X / 菜单重试。requestAppClose 的 destroy 有权限回归前科
    // (round-122/129),这里的日志是下一次排查的第一现场。
    void jsDebug(
      `confirmAndCloseApp failed: ${e instanceof Error ? e.message : String(e)}`,
    );
    if (import.meta.env.DEV) console.warn("[v33] confirmAndCloseApp failed", e);
  } finally {
    resetKeyboardClosePending();
  }
}

export async function installShellOutputRouter(): Promise<void> {
  if (shellOutputRouterInstalled) return;
  shellOutputRouterInstalled = true;

  await onShellOutput((payload: ShellOutputPayload) => {
    // Read fresh state at dispatch time — never stale
    const { tabs } = useStore.getState().terminal;

    // v31: 按 sessionId 找 pane(PTY 1:1 属于 pane);后续所有路由 key
    // (xtermWriteMap / pendingOutput / buffering / scrollbackBuffer …)
    // 都是 paneId。
    const target = findPaneBySessionId(tabs, payload.session_id);
    const targetPane = target?.pane;
    if (payload.kind === "agy_query") {
      const query = payload.agy_query;
      if (targetPane?.status === "alive" && query
        && typeof query.generation === "string"
        && typeof query.query_id === "string"
        && payload.data === ""
        && payload.seq === undefined && payload.raw_bytes === undefined) {
        // 使用收到查询时的 PTY ID；Rust 在同一张 FIFO 票上复验原 AGY。
        void writeTerminalReply(payload.session_id, "\x1b]7501;?\x1b\\", query).catch(() => {});
      }
      return;
    }

    // Task 6: 解码 + credit 校验/lease 前置 —— unknown-session 的
    // buffer 与正常路由同样「入队即 lease」。无效内部帧(base64 解码
    // 失败 / raw_bytes 与实际字节不符 / 非安全整数)绝不发明 ACK 长度:
    // 可见失败,精确关闭该 session(Rust close 清台账 + 会话可重连)。
    const bytes = toUint8Array(payload.data);
    let frame: ParserFrame | null = null;
    if (payload.kind !== "eof") {
      const hasCredit =
        payload.seq !== undefined || payload.raw_bytes !== undefined;
      const decodeFailed = payload.data.length > 0 && bytes.length === 0;
      if (hasCredit) {
        // 十进制字符串口径与 Rust 一致:`0x10` / `1e3` / `01` / ` 1` 等
        // 形态一律按无效内部帧处理,绝不参与 lease。
        const seq = parseWireDecimal(payload.seq, { allowZero: false });
        const rawBytes = parseWireDecimal(payload.raw_bytes, { allowZero: true });
        if (
          decodeFailed ||
          seq === null ||
          rawBytes === null ||
          bytes.length !== rawBytes
        ) {
          failParserSession(payload.session_id, "invalid frame credit metadata");
          return;
        }
        const st = getCreditState(payload.session_id);
        if (st.failed) return; // 已失败关闭的会话:后续帧静默丢弃
        // reset 前预留的旧帧可能晚于回执到达:字节仍写 xterm,但其信用
        // 已由 reset 归还,不得重新登记 lease 或参与后续混批 ACK。
        if (seq > st.resetWatermark) st.outstanding.set(seq, rawBytes);
        // 首帧单飞 reset 认领 consumer;入队本身不 ACK。
        ensureParserReset(payload.session_id);
        frame = { bytes, sessionId: payload.session_id, seq, rawBytes };
      } else {
        frame = { bytes, sessionId: payload.session_id, seq: null, rawBytes: null };
      }
    }

    if (!targetPane) {
      // round-126 R3-3: unknown session 的 eof 不 buffer —— 没有可归因
      // 的 tab (dead-flip 也无对象), buffer 一个空 chunk 只会制造一个
      // 永不 drain 的 orphan entry (旧 session 拆除后迟到的 eof 是每次
      // reconnect 必发的)。
      if (payload.kind === "eof") {
        // Task 6:该会话(可能曾有 orphan buffer 持 lease)的本地
        // credit 状态一并丢弃 —— Rust EOF/close 已清其台账。
        dropParserSession(payload.session_id);
        clearHostedSession(payload.session_id);
        return;
      }
      // round-92: tab 还没进 store(典型:createTab 路径下 await
      // createShellSession 返回 → setTerminalTabs 之间的 race
      // window)。把 chunk buffer 到 session_id 上,等 setActiveXtermRef
      // 注册 writer 时 drain。
      const buf = pendingChunksBySessionId.get(payload.session_id) ?? [];
      pushBoundedChunk(
        buf,
        frame!,
        pendingSessionBytes,
        payload.session_id,
        "session",
      );
      pendingChunksBySessionId.set(payload.session_id, buf);
      // round-126 R3-3: orphan entry 总数封顶 (见常量注释)。注意同 key
      // 重复 set 不改变插入序, 只有新 key 才可能触发淘汰。
      if (pendingChunksBySessionId.size > pendingChunksMaxOrphanSessions) {
        const oldest = pendingChunksBySessionId.keys().next().value;
        if (oldest !== undefined) {
          // Task 6:orphan 淘汰是实际丢弃 —— 为该会话被淘汰的帧
          // finalize(ACK);随后整会话状态丢弃(不再有 drain 机会)。
          for (const evicted of pendingChunksBySessionId.get(oldest) ?? []) {
            finalizeDiscardedFrame(evicted);
          }
          dropParserSession(oldest);
          pendingChunksBySessionId.delete(oldest);
          pendingSessionBytes.delete(oldest);
        }
      }
      if (import.meta.env.DEV) {
        console.log(
          `[YH-PTY] router: tab NOT in store, session_id=${payload.session_id.slice(0, 8)}, ` +
            `buf=${buf.length} chunks (${payload.data.length}B)`,
        );
      }
      return;
    }

    // Round-114 (P0-C) / Task 6: `bytes` 已在路由分流前解码一次
    //(credit 校验需要解码后长度),OSC 7 scanner / xterm writer /
    // scrollback 路径共用同一视图,零二次分配。M-perf-1
    // (v2.1.10): payload.data 是 base64 字符串,toUint8Array 负责
    // atob 解码。

    // Round-111 (revised round-111 review C9): feed the
    // session-specific OSC 7 scanner — keyed by payload.session_id,
    // not the module-singleton from pre-review round-111 that
    // cross-pollinated interleaved PTY chunks across tabs.
    const scanner = getOrCreateOsc7Scanner(payload.session_id);
    scanner.feed(bytes);
    // 2026-10-04(P2-①):host 一并带出,Rust set_tab_cwd 做 host
    // 白名单校验(伪造 host 的 cwd 更新被拒,reject 走下方 catch)。
    const newCwd = scanner.takeLastHostPath();
    if (newCwd) {
      // Fire-and-forget. setTabCwd validates server-side and
      // returns the final cwd (input or $HOME fallback). Errors
      // are logged in dev only; production silently ignores them
      // because the next chunk will likely carry a fresher cwd.
      setTabCwd(newCwd.path, targetPane.id, newCwd.host)
        .then((result) => {
          if (!result) return;
          if (result.fell_back) {
            // 通知由界面显示，绑定触发这次 OSC 7 的原会话。
            const cur = findPaneById(
              useStore.getState().terminal.tabs,
              targetPane.id,
            );
            if (cur?.pane.sessionId !== payload.session_id) return;
            toast.info(i18n.t("terminal:cwdFallback", {
              original: result.original_cwd,
              cwd: result.cwd,
            }));
          }
          // Round-111 review C5 (revised round-112): setPaneCwdById patches
          // the SPECIFIC pane's cwd, and when target pane is the active
          // tab's active pane also mirrors to shell.cwd (for safety.ts /
          // SettingsAudit consumers). The round-91 App.tsx CWD watcher
          // that used to fire handleReconnect on shell.cwd change is
          // removed (round-112 fix) — the mirror is now safe. Previously
          // this mirror accidentally re-activated the watcher and caused
          // every `cd` to kill + re-spawn the PTY ("shell reloads on
          // cd" user bug).
          useStore.getState().setPaneCwdById(targetPane.id, result.cwd);
        })
        .catch((e) => {
          if (import.meta.env.DEV) {
            console.warn("[osc7] setTabCwd failed for pane", targetPane.id, e);
          }
        });
    }

    if (payload.kind === "eof") {
      // Task 6: Rust dispatcher 在 EOF 已清该会话台账并唤醒等待者;
      // 前端丢弃本地 outstanding(不 ACK —— 未消费帧的信用已由
      // Rust 归还)。
      dropParserSession(payload.session_id);
      discardTaskOnEof(targetPane.id, payload.session_id);
      clearHostedSession(payload.session_id);
      removeLivePaneId(targetPane.id);
      // v2.0.1: 「有意关闭」的 pane(closePaneCore/closeTabCore 先 kill
      // 会话、后移除 store,kill 本身触发 eof)—— 不是用户 exit,清理
      // 由 in-flight 的 close 流程负责,直接放行;否则 closeOnEofHook
      // 会把这次「自杀」当用户 exit 再弹一次 confirmClosePane(⌘W /
      // TabStrip × 双弹窗根因,见 intentionalClosePanes 注释)。
      if (intentionalClosePanes.has(targetPane.id)) return;
      // round-139: flush any queued coalesced output BEFORE the pane
      // close path runs — chunks sitting in the 8ms trailing window
      // would otherwise be dropped (or flushed into a dead xterm).
      flushPendingOutput(targetPane.id);
      // Round-UX: close the pane exactly like ⌘W / ×. The normal
      // path delegates to the registered hook (registered by
      // `useTerminalTabs` on mount), which wraps `confirmClosePane`
      // + `closePane`. If the hook isn't registered yet — a
      // very-early-boot / hot-reload / unmount race where
      // `installShellOutputRouter` resolves before the
      // `useTerminalTabs` useEffect commit — fall back to
      // `closePaneCore` directly so the pane still gets cleaned up
      // (history merge → deleteHistory → scrollback cleanup → drop
      // OSC 7 scanner → remove from store; 树删空时整 tab 移除).
      // This avoids two regressions: (1) the pre-UX behavior of
      // leaving a `status: dead` + `shellAlive: false` tab that the
      // composer is gated on, and (2) a window where prewarmed tabs
      // whose PTYs immediately EOF (e.g. corrupt scrollback on disk)
      // strand because the hook isn't ready yet.
      //
      // Skipping `confirmClosePane` in the fallback is intentional:
      // there's no UI affordance to ask (the useTerminalTabs
      // consumer isn't mounted) and the EOF is the user's typed
      // `exit` — they already signaled intent. ⌘W and the
      // post-mount EOF path both still run the confirm.
      //
      // v33 review fix (Important): fallback 也不能把最后一个 tab 的
      // 最后一个 pane 删成零 tab 僵尸窗口(黑屏 + shellAlive=false +
      // Settings 重连必然 "no pane to reconnect") —— 该场景真实存在:
      // boot 预热 pane 的 PTY 因盘上 scrollback 损坏等原因立即 EOF,
      // 而 useTerminalTabs 尚未注册 hook。此时退回 pre-round-UX 的
      // dead 标记:tab 保留(TabStrip 显示 dead),shellAlive 翻 false,
      // Settings 的「立即重连」可用(reconnectShell 找得到 pane)。
      // 历史 merge 在此跳过:该 pane 的 per-pane HISTFILE 留在盘上但
      // 不进全局 —— 此场景 shell 启动即退,几乎无未 merge 的新命令;
      // copyGlobalHistoryToTab 对已有 HISTFILE 是 no-op,reconnect 也
      // 不会覆盖它。与 pre-round-UX 的 EOF dead-flip 同构,是继承语义。
      if (closeOnEofHook) {
        closeOnEofHook(targetPane.id);
      } else if (isLastPaneOfLastTab(targetPane.id)) {
        // Task 3: dead-flip 前先按值捕获旧 sessionId —— 翻转会把 pane
        // 的 sessionId 同步清成 "",旧 ID 只能从这里的局部变量拿到。
        const eofFallbackOldSessionId = targetPane.sessionId;
        const st = useStore.getState();
        st.setTerminalTabs(
          st.terminal.tabs.map((t) =>
            t.panes[targetPane.id]
              ? {
                  ...t,
                  panes: {
                    ...t.panes,
                    [targetPane.id]: {
                      ...t.panes[targetPane.id]!,
                      status: "dead" as const,
                      sessionId: "",
                    },
                  },
                }
              : t,
          ),
        );
        st.setShellAlive(false);
        // 旧 session 的非阻塞回收(按 sessionId 去重、有界重试);同步
        // dead-flip 语义本身保持原样。
        scheduleEofFallbackClose(eofFallbackOldSessionId);
      } else {
        void closePaneCore(targetPane.id);
      }
      return;
    }

    // round-76: write to the OWNING tab's xterm regardless of active/inactive
    // status.  In v22's old architecture we only forwarded chunks to the
    // active xterm, which meant inactive tabs' scrollback went stale and a
    // tab switch (which remounted <Terminal> for the new active tab) erased
    // the new active tab's buffer entirely.  Round-76 has App.tsx mount all
    // <Terminal>s at boot (inactive are display:none); xterm happily
    // receives writes while hidden and renders the live buffer the moment
    // the tab becomes active again.  Cross-talk is still impossible because
    // each session_id is owned by exactly one tab (1:1 mapping).
    //
    // round-89: route chunks differently based on tab's buffering status.
    // Buffering tabs (boot race window) buffer chunks so the
    // replay-then-live order is preserved. Non-buffering tabs (default
    // state, including user-created tabs) get live write — chunks go
    // to BOTH the xterm (live display) AND the on-disk scrollback log
    // (fire-and-forget — failure logged but never blocks the live
    // display path).
    if (bufferingTabs.has(targetPane.id)) {
      // round-114 (P0-C) / Task 6: `frame` 复用路由分流前解码的同一
      // 视图(零二次分配),ParserFrame 元数据随帧进 buffer。
      const buf = scrollbackBuffer.get(targetPane.id) ?? [];
      pushBoundedChunk(buf, frame!, scrollbackBufferBytes, targetPane.id, "scrollback");
      scrollbackBuffer.set(targetPane.id, buf);
      if (import.meta.env.DEV) {
        console.log(
          `[YH-PTY] router: pane ${targetPane.id.slice(0, 8)} buffering, ` +
            `buf=${buf.length} chunks`,
        );
      }
      return;
    }
    const writer = xtermWriteMap.get(targetPane.id);
    if (writer) {
      // Round-105: pass the raw bytes (Uint8Array) to xterm.write.
      // xterm's internal Utf8ToUtf32 decoder buffers split multi-byte
      // sequences in `interim`; doing a String conversion here would
      // turn leading bytes of a split codepoint into U+FFFD and lose
      // the original character. M-perf-1(v2.1.10):Tauri 事件携带的
      // `data` 是 base64 字符串,顶部已解码成 Uint8Array。
      //
      // round-114 (P0-C) / Task 6: `frame.bytes` 是路由分流前解码的
      // 同一视图 —— 零二次分配;ParserFrame 携带 credit 元数据进
      // rAF 合帧窗,flush 时按 onParsed 精确 ACK。
      //
      // round-139: writes go through the rAF-aligned coalescing
      // window (see OUTPUT_COALESCE_RAF_CAP_MS) — all chunks arriving
      // within one animation frame merge into a single term.write so
      // xterm parses them atomically and only paints the stable
      // end-of-frame state (cursor flicker fix).
      queueOrWriteOutput(targetPane.id, frame!);
      // round-141 diagnostics (dev-only): sync-frame (?2026h…l) 跨
      // chunk 拆分探针。字节流重放实验证明 reasonix 的 sync 帧在原子
      // 写入下渲染完全干净;线上仍闪 ⇒ 帧的 h 与 l 被拆到不同 chunk
      // (或帧开着超过 xterm 的 1000ms sync timeout 被强制 flush)。
      // 这里直接量:h→l 同 chunk(atomic,好)还是跨 chunk(记录
      // open 时长),配合 Terminal.tsx 的 cursor-paint 探针可对出
      // "哪一次拆分对应哪一次闪烁"。fire-and-forget,永不阻塞路由。
      if (import.meta.env.DEV && payload.kind === "stdout") {
        probeSyncFrameBoundaries(targetPane.id, bytes);
      }
      if (import.meta.env.DEV && payload.kind === "stdout") {
        // 偶尔 log(每 100 chunk),避免 spam
        const counter = ((globalThis as Record<string, unknown>).__yh_router_count as number | undefined ?? 0) + 1;
        (globalThis as Record<string, unknown>).__yh_router_count = counter;
        if (counter % 100 === 0) {
          console.log(
            `[YH-PTY] router: pane ${targetPane.id.slice(0, 8)} direct-write ` +
              `(${counter} chunks total)`,
          );
        }
      }
    } else {
      // round-92 (user 报告 2026-07-08): 之前没有 writer 又没
      // bufferingTabs 的 tab(典型:user-created tab 启动到
      // Terminal useEffect 之间的几 ms race window),chunk 直接
      // drop 掉,user 看到新 tab 空空如也(没 prompt 没光标)。
      // 修:writer 不在时永远 fallback 到 scrollbackBuffer(进
      // setActiveXtermRef 时 drain)。这样 createTab 路径
      // 不需要显式 markScrollbackBuffering 也安全。
      //
      // 注:scrollbackBuffer 是 in-memory,app restart 后清空
      // (跟磁盘 log 互补),所以这条路径不需要持久化。
      //
      // Round-105 / Task 6: store the ParserFrame here so the drain
      // path doesn't need a second conversion;`frame.bytes` 复用
      // 路由分流前的同一视图(零二次分配),credit 元数据随帧保留,
      // drain(写 xterm + onParsed)或淘汰时统一 finalize。
      const buf = scrollbackBuffer.get(targetPane.id) ?? [];
      pushBoundedChunk(buf, frame!, scrollbackBufferBytes, targetPane.id, "scrollback");
      scrollbackBuffer.set(targetPane.id, buf);
      if (import.meta.env.DEV) {
        console.log(
          `[YH-PTY] router: pane ${targetPane.id.slice(0, 8)} no-writer fallback, ` +
            `buf=${buf.length} chunks`,
        );
      }
    }
    // Scrollback persistence no longer happens here: the Rust
    // dispatcher thread appends each chunk to
    // `~/.kaya/terminal/<tabId>.log` directly (the bytes already
    // exist there), gated per-session by the scrollbackPersistence
    // toggle passed at createShellSession time / flipped live via
    // syncScrollbackPersistence. The old per-chunk appendScrollback
    // IPC round-trip (same bytes crossing IPC twice) is gone.
  });
}

/**
 * M-perf-1(v2.1.10 review 修复):`ShellOutputPayload.data` 的 wire
 * 形态从 JSON 数字数组(Tauri 序列化 `Vec<u8>`,~3.5x 膨胀,WebView
 * 主线程「JSON.parse 10 万级数字 → 逐元素转 Uint8Array」两次拷贝)
 * 改为 base64 字符串(1.33x)。这里 `atob` 解码成 binary string 后
 * 循环 `charCodeAt` 直接赋值 —— 热路径上避免逐字节字符串拼接 /
 * `String.fromCharCode(...)` spread(大 chunk 会触发参数上限)。
 * 产出 Uint8Array 交给 xterm.write(同时兼容 string / Uint8Array
 * 两个 overload)。选 base64 而非 ipc Channel 的取舍见 Rust 侧
 * `ShellOutputPayload` 注释。
 *
 * v2.1.10 review R2(L-5):`atob` 遇非法 base64 字符抛
 * InvalidCharacterError —— 不 catch 会让异常穿透 shell:output 的
 * listen 回调,该 chunk 之后的路由(OSC 7 / xterm 写入 / scrollback
 * buffer)全部被打断。降级为一次性 console.warn + 丢该 chunk(返回空
 * 数组,下游 feed/write 空数组均是无害 no-op)。
 */
let base64DecodeWarned = false;
function toUint8Array(data: string): Uint8Array {
  try {
    const bin = atob(data);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  } catch (e) {
    if (!base64DecodeWarned) {
      base64DecodeWarned = true;
      console.warn("[YH-PTY] shell:output base64 decode failed, dropping chunk:", e);
    }
    return new Uint8Array(0);
  }
}

/** Buffer new PTY output until static history handoff completes. */
// The 15s read defense prevents a stuck read from locking live output forever;
// this 90s sentinel adds diagnostics for any remaining stuck buffering path.
const SCROLLBACK_BUFFERING_OVERDUE_MS = 90_000;

/** Successful reads distinguish a stuck first chunk from slow but healthy progress. */
const scrollbackReplayPulled = new Map<string, number>();

export function markScrollbackBuffering(tabId: string): void {
  bufferingTabs.add(tabId);
  setTimeout(() => {
    if (!bufferingTabs.has(tabId)) return;
    void appendAppLog("scrollback-buffering-overdue", "warn", {
      pane_id: tabId,
      overdue_ms: SCROLLBACK_BUFFERING_OVERDUE_MS,
      chunks_pulled: scrollbackReplayPulled.get(tabId) ?? 0,
    }).catch(() => {});
  }, SCROLLBACK_BUFFERING_OVERDUE_MS);
}

// ─── round-144: scrollback 保护 —— 剥离 PTY 输出的 ED 3 ─────────────────
//
// 背景(2026-08-05 用户报告 "kaya 用 kimi code 时, 滚动条忽然跳回顶部 +
// 一部分已输出内容丢失"):kimi code / Claude Code 这类 **normal-buffer**
// TUI 收到 SIGWINCH(kaya resize 触发)时重绘整屏, 先发
// `ESC[2J ESC[3J ESC[H`(实测捕获字节序, ?2026h 同步帧内)。
//   - xterm 6.0 `2J`(ED 2)默认只清可视区, 不进 scrollback(选项
//     scrollOnEraseInDisplay 默认 false)—— 可视区内容被销毁;
//   - `3J`(ED 3, "erase saved lines")在正常 buffer 把整个
//     scrollback trimStart 掉(scrollback 非空时生效):ybase→0、
//     ydisp→0、fire onScroll(0)
//     —— 用户全部滚动历史瞬间消失, 滚动条回初始位置。
// iTerm2 等真终端同样执行 3J;但 kaya 把用户滚动历史当资产(round-89
// scrollback persistence), 且 kaya 的 resize 触发面比真终端更宽
// (viewMode 切换 / pane 布局), 因此在本层剥离, 保护 scrollback。
//
// 语义取舍(刻意):macOS `clear`(ncurses)发 `ESC[H ESC[2J ESC[3J`,
// 剥离后 `clear` 只清可视区、不清 scrollback(可视内容随
// scrollOnEraseInDisplay 进 scrollback)。要连 scrollback 一起清用
// `reset`(`ESC c` 全量复位)。tmux `clear-history` 只影响 kaya 侧可视区,
// tmux 自己的 pane history 由 tmux 内部管理, 不受影响。
//
// ─── round-145 (2026-08-06): redraw-aware —— TUI 全量重绘的 3J 放行 ─────
//
// 背景(2026-08-06 用户报告 "kaya 用 kimi 时, 某个时间会自动把 kimi 从头
// 到尾的所有内容追加到当前上下文末尾"):round-144 无条件剥 3J +
// scrollOnEraseInDisplay:true 的组合, 把 kimi code 的 SIGWINCH 全量重绘
// 从真终端的 **replace** 语义退化成 **append** 语义。实证(PTY 磁盘 log
// ~/.kaya/terminal/0b157ac2….log):kimi 重绘字节序为
//   `ESC[?2026h ESC[2J ESC[H ESC[3J <全量 transcript 重印> ESC[?2026l`
// 单 session 27 次全量重印(27× "Welcome to Kimi Code", log 冲 10MB
// cap)。3J 被剥 → scrollback 旧内容全留;2J 把 viewport 滚进 scrollback;
// 随后整段 transcript 从 home 重印 → **每份重印整体追加到 scrollback
// 末尾**, 27 份副本把 5000 行 scrollback cap 占满、真历史被挤出。
//
// 修复: 3J 不再无条件剥离, 改为按语义分流 ——
//   - **放行**: `?2026h` 同步帧内、且本帧已见 `ESC[2J` 的 3J(= TUI 全量
//     重绘 triplet)。此时 TUI 随即全量重印, 真终端语义就是 replace:
//     2J 滚出的 viewport 与旧 scrollback 被 3J trim, 重印重建最新
//     transcript —— scrollback 不丢内容(kimi 重印从头到尾)、不累积
//     副本、滚动条随重印停在底部。磁盘 log 仍存原始全量字节(round-89
//     资产保存在磁盘层, 不受 xterm trim 影响)。
//   - **仍剥离**: 同步帧外的 3J(如 macOS `clear` 的 `ESC[H ESC[2J ESC[3J`
//     —— 无 ?2026 包裹)与帧内无 2J 的孤立 3J —— 保留 round-144 的
//     clear 语义(clear 只清可视区, 不清 scrollback)。
//     2026-09-11 补:被剥离的裸 3J 现在**替换**为一段 `ESC[2J ESC[H`
//     (`ED3_VIEWPORT_CLEAR`)—— Windows PowerShell Clear-Host 在 ConPTY
//     下可能只发 3J / 可视区清除不完整, 只剥不补会让 clear 看起来无效
//     (用户报告「清屏不生效、遗留信息不刷新」)。scrollback 保护不变。
//     2026-09-11 review:仅在此前无 ED2 时补(macOS `clear` 自带 2J,
//     无条件补会让每条 clear 多滚一屏空白进 scrollback)。
//
// ─── round-148 (2026-08-14): xterm 补丁闭合 ED3 的 isUserScrolling 泄漏 ───
//
// 放行的 triplet 会让 ED3 把 ybase/ydisp 打到 0, 但 6.1.0-beta.300 的
// ED3 trim **不重置 isUserScrolling**(xtermjs/xterm.js#6046)。用户在
// 重绘前正向上滚动阅读时, 标志残留 true → 视口钉死在最顶部、输出继续
// 写底部、不再跟随, 必须手动滚回底部 —— 即 2026-08-14 "TUI 长会话视口
// 跳到起始顶部"报告的另一半(round-144 已解决 scrollback 丢失, 这里
// 解决卡顶不跟随)。修复不在字节层:scripts/patch-xterm.mjs apply6046
// 给 ED3 trim 补 `isUserScrolling=!1`;applyDrift 处理另一条
// capped-scrollback 打满后 ydisp 漂移到 0 卡顶的路径。字节分流语义不变,
// 本文件零代码改动, 仅注记。
//
// 已知边界:
//   - 首个被放行的 triplet 会 trim 整个 scrollback —— 包括 kimi 启动前
//     的 shell 历史。kimi 全量重印会重建 kimi session 内容(不丢), 但
//     pre-TUI 的 shell 输出在 xterm 里不再可回滚(字节仍在磁盘 log)。
//     这是真终端 replace 语义的本来面目, 刻意接受。
//   - 不用 ?2026 同步包裹做全量重绘的 TUI 仍走剥离路径(重绘会追加
//     重复, 与 round-144 相同、不差于它);7-bit 限定同下。alt-buffer
//     TUI(vim/tmux)无 scrollback, 3J 本就 no-op, 放行与否无实害。
//   - live 侧残余风险:TUI 在 ?2026h 与 ?2026l 之间被杀/崩溃时
//     inSyncFrame 泄漏为 true, 之后裸 `clear`(自带 2J)的 3J 会被误
//     放行而清空 scrollback —— 字节级无法区分"泄漏帧里的 clear"与
//     "重绘", 概率极低, 刻意接受。
//   - 嵌套 ?2026h(spec 本就不允许)会把 ed2InFrame 重置为 false —
//     视为新帧, 帧内 3J 需重新武装;一帧内第二个 3J 同理(credit 在
//     放行时被消费)。两者都退回剥离, 是安全方向。
//
// ─── 2026-10-10: Windows 平台分支 —— ConPTY 吞 ?2026h,ED3 一律放行 ───
//
// 背景(2026-10-10 Windows 用户报告:tab 里跑 Claude Code(ink 系 TUI,
// 频繁全屏重绘)时屏幕刷新出现大量重复,「当前屏幕和上一屏完全重叠」):
// round-145 的重绘识别依赖 `?2026h/l` 同步帧标记,但 **ConPTY 不是透传
// 管道而是完整仿真器 —— inbox conhost 会吞掉不识别的私有序列
// `?2026h/l`**(sync passthrough 只是 Windows build 22621+ 的实验
// 旗标,旧 conhost 必吞)。帧标记到不了 kaya → inSyncFrame 恒 false →
// 重绘 triplet 的 3J 在 Windows 上一律被剥,精确复现上文 round-145
// 描述的退化形态(3J 被剥 → scrollback 旧内容全留;2J 把 viewport 滚进
// scrollback;整段 transcript 从 home 重印 → 每份重印整体追加 = 用户
// 看到的重叠重复)。macOS PTY 原样透传 ?2026h,不犯。
//
// 取舍(isWindowsHost() 平台分支,创建 filter 时一次性判定):Windows
// 上 ED3 **一律放行**,不再依赖帧判定 —— ConPTY 是仿真器,它转发出来
// 的 ED3 都是完整清屏意图(TUI 全量重绘 / Clear-Host),「clear 误清
// scrollback」的代价远低于「每次重绘重复刷屏」。曾评估更保守的
// 「ED2 后紧邻 ED3 才放行」方案,但真实 triplet 里 2J 与 3J 之间隔着
// `ESC[H` 等序列,「紧邻」判定要再造一套状态机,而误放行的代价同样
// 只是 clear 清 scrollback —— 复杂度买不到安全,故取最简形态。
//   - round-144 的 scrollback 保护在 Windows 上因此让位:Clear-Host
//     会连 scrollback 一起清(真终端 replace 语义的本来面目);磁盘
//     log 仍存全量字节(round-89,资产保存在磁盘层,不受 xterm trim
//     影响)。
//   - 裸 ED3(此前无 ED2,viewportCleared=false)仍先补一段
//     ED3_VIEWPORT_CLEAR 再放行 —— ED3 只 trim scrollback、不清
//     可视区,Clear-Host 只发 ED3 时不补会让「clear 看起来无效」
//     (2026-09-11 修复语义在放行分支下保留);重绘路径上多补的一屏
//     空白会被紧跟的 ED3 一并 trim,无实害。
//   - macOS / linux 行为一字不变(帧内 triplet 放行、裸 3J 剥离)。
//   - 诊断(chain-coalesce 先例,每个 filter 生命周期至多两条 debug 级
//     app_log,tag `ed3-filter`):首次目击 ?2026h /
//     ED3 时各记一条计数 —— Windows 现场 ED3 频繁而 syncBegin 恒 0
//     即坐实 ConPTY 吞帧;若 sync-begin 日志出现说明该机构建支持
//     passthrough,帧判定本可用,需另查。
//
// ─── round-144 原始实现注 ────────────────────────────────────────────
//
// 实现: 单 chokepoint —— Terminal.tsx 的 xterm writer 包装。live 输出
// 经 writer 到 xterm;静态历史由 Task 3 提供为有界纯文本,不含 ED3。
// 序列可能跨 writer 调用拆分(`ESC[3` 结尾 + `J` 开头, 或 `ESC[?2026`
// + `h`), 用 per-writer 的 tail 滞留: 结尾是任一跟踪序列的前缀时滞留到
// 下一次写, 合并成完整序列后判定; 普通文本绝不滞留。
//
// 覆盖范围(review round-2, 2026-08-05): 只匹配 7-bit 形式
// `ESC[3J` / `ESC[?3J` / `ESC[2J` / `ESC[?2026h` / `ESC[?2026l`。
// 8-bit CSI 形式(`0x9B …`)刻意不匹配 —— `0x9B` 是 UTF-8 的
// continuation byte(10xxxxxx), 合法文本里可作为多字节字符的内部字节
// 出现(如 `C2 9B` 编码的字符后紧跟字面 "3J"), 匹配它会误剥真实文本;
// 且 8-bit C1 只在 8-bit TERM 下才可能被 TUI 发出, kimi code / Claude
// Code / vim / tmux 在 TERM=xterm-256color 下全部发 7-bit 形式。若未来
// 出现 8-bit 场景, 需先解决误伤问题再加匹配。
//
// 性能纪律(review round-1, 2026-08-05): 本函数在每块 PTY 输出的热路径。
// 因此不物化 number[] 中间数组: 两趟 O(n) 扫描直接在 Uint8Array 上做
// (第二趟从快照状态重放同一状态机, 剥离判定与第一趟逐字节一致),
// 无 match 且无滞留时**零拷贝**原样返回调用方的 buffer(调用方每 chunk
// 新建、不复用, 共享 backing 安全); 有剥离时才分配一次输出。
const SEQ_ESC = 0x1b; // ESC
const SEQ_OPEN = 0x5b; // [
const SEQ_SELECT = 0x3f; // ?
const SEQ_DIGIT_0 = 0x30; // '0'
const SEQ_DIGIT_2 = 0x32; // '2'
const SEQ_DIGIT_3 = 0x33; // '3'
const SEQ_DIGIT_6 = 0x36; // '6'
const SEQ_FINAL_J = 0x4a; // J
const SEQ_FINAL_H = 0x68; // h (?2026h sync-update begin)
const SEQ_FINAL_L = 0x6c; // l (?2026l sync-update end)

/** 跟踪序列表 —— 完整匹配与滞留前缀判定共用。最长 8 字节 → 滞留上限 7。 */
const TRACKED_SEQS: ReadonlyArray<ReadonlyArray<number>> = [
  [SEQ_ESC, SEQ_OPEN, SEQ_DIGIT_3, SEQ_FINAL_J], // ESC[3J
  [SEQ_ESC, SEQ_OPEN, SEQ_SELECT, SEQ_DIGIT_3, SEQ_FINAL_J], // ESC[?3J
  [SEQ_ESC, SEQ_OPEN, SEQ_DIGIT_2, SEQ_FINAL_J], // ESC[2J
  // ESC[?2026h / ESC[?2026l (同步更新帧起止)
  [SEQ_ESC, SEQ_OPEN, SEQ_SELECT, SEQ_DIGIT_2, SEQ_DIGIT_0, SEQ_DIGIT_2, SEQ_DIGIT_6, SEQ_FINAL_H],
  [SEQ_ESC, SEQ_OPEN, SEQ_SELECT, SEQ_DIGIT_2, SEQ_DIGIT_0, SEQ_DIGIT_2, SEQ_DIGIT_6, SEQ_FINAL_L],
];
const MAX_TRACKED_LEN = 8;

const MATCH_NONE = 0;
const MATCH_ED3 = 1; // CSI 3 J / CSI ? 3 J —— 剥离候选(redraw 时放行)
const MATCH_ED2 = 2; // CSI 2 J —— 不剥离, 只参与 redraw 判定
const MATCH_SYNC_BEGIN = 3; // CSI ? 2026 h
const MATCH_SYNC_END = 4; // CSI ? 2026 l

/** 空结果共享实例 —— 返回后只读传给 term.write, 调用方不修改。 */
const EMPTY_BYTES: Uint8Array = new Uint8Array(0);

/**
 * 裸 ED3(用户 `clear` / `cls`)被剥离后补的一段可视区清屏
 * (`ESC[2J ESC[H`)。剥离 ED3 保护 scrollback 的语义不变,但**必须补一个
 * ED2**:Windows PowerShell 的 `Clear-Host` 在 ConPTY 下可能只发 ED3(或
 * 可视区清除序列与 ED3 的到达形式不完整),kaya 把 ED3 丢掉后可视区就
 * 残留旧内容 —— 用户报告「Windows 下 clear 不生效、遗留信息不刷新屏幕」。
 * 补 ED2 后:可视区一定清干净(内容按 scrollOnEraseInDisplay 进 scrollback)。
 *
 * 2026-09-11 review:只在**此前未见 ED2**时补 —— macOS `clear` 发
 * `H 2J 3J`(本就带 ED2),无条件再补一段会让每条 `clear` 多滚一屏空白进
 * scrollback。`viewportCleared` 状态机负责该判定(见其定义)。
 */
const ED3_VIEWPORT_CLEAR: ReadonlyArray<number> = [
  0x1b,
  0x5b,
  0x32,
  0x4a,
  0x1b,
  0x5b,
  0x48,
];

/**
 * round-144/145: 返回一个 per-writer 的 ED 3 分流 filter。调用方每次把
 * 准备写 xterm 的字节传给 filter, 返回可写的字节:
 *   - 裸 `3J`(clear 等)→ 剥离, 并替换为一段可视区清屏
 *     (`ESC[2J ESC[H`, 见 `ED3_VIEWPORT_CLEAR`;2026-09-11 Windows
 *     `clear` 修复 —— 只剥不补会让可视区残留旧内容);
 *   - `?2026h` 帧内、本帧已见 `2J` 的 `3J`(TUI 全量重绘)→ 放行
 *     (round-145, 恢复真终端 replace 语义, 重印重建 scrollback);
 *   - **Windows(isWindowsHost)一律放行**(2026-10-10):ConPTY 吞
 *     `?2026h/l`, 帧判定不可用, 剥 3J 会把每次全量重绘退化成 append
 *     (屏幕重叠重复);裸 ED3 仍先补 `ED3_VIEWPORT_CLEAR` 再放行
 *     (ED3 不清可视区, Clear-Host 场景必须补)。
 * 结尾是任一跟踪序列前缀的 ≤7 字节被滞留(不输出), 下次调用自动拼接
 * —— 跨调用拆分的 `ESC[3` / `ESC[?2026` 等也能合并判定。`.flush()`
 * 返回剩余滞留字节(测试/收尾用;生产收尾时滞留的都是半个控制序列,
 * 丢弃无害)。
 */
export interface ScrollbackEraseFilter {
  (bytes: Uint8Array): Uint8Array;
  flush: () => Uint8Array;
  reset: () => void;
}

export function createScrollbackEraseFilter(): ScrollbackEraseFilter {
  // 滞留 ≤7 字节:上一批结尾可能是任一跟踪序列的前缀(跨调用拆分)。
  let tail: number[] = [];
  // round-145 redraw 判定状态(随 writer 注册存活, 重注册时重置):
  let inSyncFrame = false; // 已见 `ESC[?2026h` 且未见配对 `ESC[?2026l`
  let ed2InFrame = false; // 本同步帧内已见 `ESC[2J`
  // 2026-10-10 Windows 平台分支(见文件头「ConPTY 吞 ?2026h」一节):
  // Windows 上 ED3 一律放行。平台运行期不变,创建时一次性判定 ——
  // 本函数在每块 PTY 输出的热路径上,不每 chunk 现查 process.platform。
  const windowsHost = isWindowsHost();
  // 2026-09-11 review 修复: 最近是否已出现 ED2 且此后无其它可写内容。
  // 被剥离的裸 ED3 只在此值为 false 时才补 `ED3_VIEWPORT_CLEAR` —— macOS
  // `clear`(`H 2J 3J`)本就带 ED2, 再补一段会多滚一屏空白进 scrollback;
  // Windows 只发 ED3 的场景此值为 false, 照常补。任何非匹配字节 / 新帧 / 已
  // 处理的 ED3 都复位。2026-10-10 起同一状态机也服务 Windows 放行分支
  // 的补偿判定(见下)。
  let viewportCleared = false;
  // 2026-10-10 诊断(chain-coalesce 先例,每个 filter 生命周期至多两条
  // debug 级日志;reset 时随判定状态一并复位):现场验证「ConPTY 吞
  // ?2026h」假设 ——
  // Windows 上 ED3 频繁而 syncBegin 恒 0 即坐实;sync-begin 日志出现
  // 则说明该机构建支持 passthrough,帧判定本可用,需另查。
  let syncBeginSeen = 0;
  let ed3Seen = 0;
  let syncBeginLogged = false;
  let ed3Logged = false;
  const ed3Diag = (kind: "sync-begin" | "ed3", inSync: boolean): void => {
    void appendAppLog("ed3-filter", "debug", {
      kind,
      windows: windowsHost,
      syncBeginSeen,
      ed3Seen,
      inSync,
    }).catch(() => {});
  };
  const filter = (bytes: Uint8Array): Uint8Array => {
    const tailLen = tail.length;
    // 快照本批的滞留尾 —— `tail` 会在处理中被重赋(新滞留 / 清空),
    // at() 必须读的是**本批开头**的滞留字节, 不是重赋后的值。
    const prevTail = tail;
    const len = bytes.length + tailLen;
    // 绝对索引取字节(combined = prevTail ++ bytes, 但不物化 combined)。
    const at = (idx: number): number =>
      idx < tailLen ? prevTail[idx] : bytes[idx - tailLen];
    // 快照本批入口的 redraw 状态 —— 第二趟拷贝从快照重放状态机, 保证
    // 两趟对同一 `3J` 的剥离/放行判定逐字节一致。
    const snapInSync = inSyncFrame;
    const snapEd2 = ed2InFrame;
    const snapViewportCleared = viewportCleared;
    // 在绝对索引 i 处尝试完整匹配任一跟踪序列。
    // 返回 [kind, seqLen];不匹配返回 [MATCH_NONE, 0]。
    const matchAt = (i: number): [number, number] => {
      if (i + 4 > len) return [MATCH_NONE, 0]; // 最短序列 4 字节
      if (at(i) !== SEQ_ESC || at(i + 1) !== SEQ_OPEN) return [MATCH_NONE, 0];
      const b2 = at(i + 2);
      if (b2 === SEQ_DIGIT_3) {
        return at(i + 3) === SEQ_FINAL_J ? [MATCH_ED3, 4] : [MATCH_NONE, 0];
      }
      if (b2 === SEQ_DIGIT_2) {
        return at(i + 3) === SEQ_FINAL_J ? [MATCH_ED2, 4] : [MATCH_NONE, 0];
      }
      if (b2 === SEQ_SELECT) {
        if (
          i + 5 <= len &&
          at(i + 3) === SEQ_DIGIT_3 &&
          at(i + 4) === SEQ_FINAL_J
        ) {
          return [MATCH_ED3, 5];
        }
        if (
          i + 8 <= len &&
          at(i + 3) === SEQ_DIGIT_2 &&
          at(i + 4) === SEQ_DIGIT_0 &&
          at(i + 5) === SEQ_DIGIT_2 &&
          at(i + 6) === SEQ_DIGIT_6
        ) {
          if (at(i + 7) === SEQ_FINAL_H) return [MATCH_SYNC_BEGIN, 8];
          if (at(i + 7) === SEQ_FINAL_L) return [MATCH_SYNC_END, 8];
        }
      }
      return [MATCH_NONE, 0];
    };
    // 结尾滞留判定: 长度 k 的后缀是任一跟踪序列的**真前缀**(完整序列
    // 已被扫描器消费, 不会走到这里)。
    const isHoldSuffix = (k: number): boolean => {
      for (const seq of TRACKED_SEQS) {
        if (k >= seq.length) continue;
        let ok = true;
        for (let j = 0; j < k; j++) {
          if (at(len - k + j) !== seq[j]) {
            ok = false;
            break;
          }
        }
        if (ok) return true;
      }
      return false;
    };
    // 第一趟: 数剥离字节数 + 记最后一个跟踪序列的结束位(绝对索引) +
    // 推进 redraw 状态机(直接写 live 状态, 供下一批用)。
    let stripped = 0;
    // 需要补 ED3_VIEWPORT_CLEAR 的被剥离裸 ED3 条数(仅在此前无 ED2 时计入)。
    let ed3Replaced = 0;
    let lastMatchEnd = 0;
    let i = 0;
    while (i < len) {
      const [kind, seqLen] = matchAt(i);
      if (kind === MATCH_NONE) {
        viewportCleared = false;
        i++;
        continue;
      }
      if (kind === MATCH_SYNC_BEGIN) {
        inSyncFrame = true;
        ed2InFrame = false;
        viewportCleared = false;
        syncBeginSeen += 1;
        if (!syncBeginLogged) {
          syncBeginLogged = true;
          ed3Diag("sync-begin", true);
        }
      } else if (kind === MATCH_SYNC_END) {
        inSyncFrame = false;
        ed2InFrame = false;
        viewportCleared = false;
      } else if (kind === MATCH_ED2) {
        if (inSyncFrame) ed2InFrame = true;
        viewportCleared = true;
      } else {
        // MATCH_ED3
        ed3Seen += 1;
        if (!ed3Logged) {
          ed3Logged = true;
          ed3Diag("ed3", inSyncFrame);
        }
        if (windowsHost) {
          // 2026-10-10 Windows:ED3 一律放行(ConPTY 吞 ?2026h,帧判定
          // 不可用)。裸 ED3(此前无 ED2)仍计一条补偿 —— ED3 只 trim
          // scrollback、不清可视区,Clear-Host 只发 ED3 时不补会显得
          // clear 无效;重绘路径上多补的空白被紧跟的 ED3 trim,无实害。
          // ed2InFrame 在 Windows 无判定作用,但与第二趟同步消费
          // (pass 2 的 `if (!strip) pEd2 = false`),保持两趟状态逐字节一致。
          if (!viewportCleared) ed3Replaced += 1;
          ed2InFrame = false;
          viewportCleared = false;
        } else if (!(inSyncFrame && ed2InFrame)) {
          // 非全量重绘 → 剥离;重绘的 3J 原样放行。只有此前
          // 未清过可视区(无 ED2)才补清屏, 避免 macOS clear 多补一段。
          stripped += seqLen;
          if (!viewportCleared) ed3Replaced += 1;
          viewportCleared = false;
        } else {
          // 重绘 3J 放行后消费 credit:一帧一个 triplet;帧内第二个 3J
          // 需本帧新的 2J 重新武装, 否则退回剥离(安全方向)。
          ed2InFrame = false;
          viewportCleared = false;
        }
      }
      i += seqLen;
      lastMatchEnd = i;
    }
    // 结尾滞留:lastMatchEnd 之后最长的一条"跟踪序列真前缀"后缀(≤7B)。
    let hold = 0;
    for (let k = Math.min(MAX_TRACKED_LEN - 1, len - lastMatchEnd); k >= 1; k--) {
      if (isHoldSuffix(k)) {
        hold = k;
        break;
      }
    }
    // 新 tail = 滞留区(绝对索引 [len-hold, len))。
    if (hold > 0) {
      const t = new Array<number>(hold);
      for (let j = 0; j < hold; j++) t[j] = at(len - hold + j);
      tail = t;
    } else {
      tail = [];
    }
    const outLen =
      len - stripped - hold + ed3Replaced * ED3_VIEWPORT_CLEAR.length;
    if (outLen === 0) return EMPTY_BYTES;
    if (tailLen === 0 && stripped === 0 && ed3Replaced === 0) {
      // 零拷贝快路径: 原缓冲原样返回, 或(有滞留)返回其前缀 subarray。
      // ed3Replaced === 0 是 2026-10-10 Windows 分支补的守卫:放行 ED3
      // 不再计入 stripped,但裸 ED3 的补偿段会改变输出,不能走快路径。
      return hold === 0 ? bytes : bytes.subarray(0, outLen);
    }
    // 通用路径: 分配一次输出, 第二趟从快照状态重放状态机并拷贝(跳过
    // 剥离序列与滞留区;放行的序列完整拷贝)。
    const out = new Uint8Array(outLen);
    let o = 0;
    let pInSync = snapInSync;
    let pEd2 = snapEd2;
    let pViewportCleared = snapViewportCleared;
    i = 0;
    while (i < len) {
      const [kind, seqLen] = matchAt(i);
      if (kind === MATCH_NONE) {
        pViewportCleared = false;
        if (i < len - hold) out[o++] = at(i);
        i++;
        continue;
      }
      let strip = false;
      if (kind === MATCH_SYNC_BEGIN) {
        pInSync = true;
        pEd2 = false;
        pViewportCleared = false;
      } else if (kind === MATCH_SYNC_END) {
        pInSync = false;
        pEd2 = false;
        pViewportCleared = false;
      } else if (kind === MATCH_ED2) {
        if (pInSync) pEd2 = true;
        pViewportCleared = true;
      } else {
        // 2026-10-10 Windows:ED3 一律放行(与第一趟判定逐字节一致)。
        strip = !windowsHost && !(pInSync && pEd2);
        // 与第一趟同步消费 credit(见 pass 1 的 MATCH_ED3 分支)。
        if (!strip) pEd2 = false;
      }
      if (!strip) {
        // Windows 放行的裸 ED3:先补一段可视区清屏再拷 ED3 本体(补偿
        // 条件与第一趟 ed3Replaced 计数逐字节一致;重绘路径上多补的
        // 空白会被 ED3 本体 trim,无实害 —— 见文件头 2026-10-10 一节)。
        if (kind === MATCH_ED3 && windowsHost && !pViewportCleared) {
          for (let j = 0; j < ED3_VIEWPORT_CLEAR.length; j++) {
            out[o++] = ED3_VIEWPORT_CLEAR[j];
          }
        }
        // 完整序列必在滞留区之前(滞留的只是前缀), 直接整体拷贝。
        for (let j = 0; j < seqLen; j++) out[o++] = at(i + j);
        if (kind === MATCH_ED3) pViewportCleared = false;
      } else {
        // 裸 ED3 被剥离 → 仅在无前置 ED2 时补一段可视区清屏(见
        // ED3_VIEWPORT_CLEAR 注释;判定与第一趟逐字节一致)。
        if (!pViewportCleared) {
          for (let j = 0; j < ED3_VIEWPORT_CLEAR.length; j++) {
            out[o++] = ED3_VIEWPORT_CLEAR[j];
          }
        }
        pViewportCleared = false;
      }
      i += seqLen;
    }
    return out;
  };
  filter.flush = (): Uint8Array => {
    const t = tail;
    tail = [];
    return new Uint8Array(t);
  };
  filter.reset = (): void => {
    inSyncFrame = false;
    ed2InFrame = false;
    viewportCleared = false;
    syncBeginSeen = 0;
    ed3Seen = 0;
    syncBeginLogged = false;
    ed3Logged = false;
    tail = [];
  };
  return filter;
}

/** Static history is already bounded plain text; deferred handoff keeps at most one chunk. */
const STATIC_HISTORY_SLOW_PATH_CAP_BYTES = 512 * 1024;

/** Every handoff owns a generation; reconnect/reset invalidates late continuations. */
const historyAttemptGeneration = new Map<string, number>();
let historyAttemptCounter = 0;
const historyHandoffInProgress = new Set<string>();
const historyHandoffAwaitingWriter = new Set<string>();

function beginHistoryAttempt(paneId: string): number {
  historyAttemptCounter += 1;
  historyAttemptGeneration.set(paneId, historyAttemptCounter);
  return historyAttemptCounter;
}

function isHistoryAttemptCurrent(paneId: string, attempt: number): boolean {
  return historyAttemptGeneration.get(paneId) === attempt;
}

/** A bound writer function is the identity of one xterm registration. */
function isXtermRegistrationCurrent(paneId: string, writer: XtermWriter): boolean {
  return xtermWriteMap.get(paneId) === writer && !disposedXtermTabs.has(paneId);
}

type XtermWriter = (data: Uint8Array, onParsed?: () => void) => void;

/** cleanup/creation-dispose are owned by the actual registration, not the pane id alone. */
export interface XtermRegistrationCleanup {
  (): void;
  markDisposed: () => void;
}

export interface StaticHistoryChunk {
  bytes: Uint8Array;
  degraded: boolean;
}

const SCROLLBACK_CHUNK_TIMEOUT_DEFAULT_MS = 15_000;
let scrollbackChunkTimeoutMs = SCROLLBACK_CHUNK_TIMEOUT_DEFAULT_MS;

/** Test-only: override the per-read no-progress timeout; omit to restore the default. */
export function __setScrollbackChunkTimeoutForTests(ms?: number): void {
  scrollbackChunkTimeoutMs = ms ?? SCROLLBACK_CHUNK_TIMEOUT_DEFAULT_MS;
}

/**
 * 静态历史按块读取时,CRLF 可能被切在块边界上(前块末字节是 CR、
 * 后块首字节是 LF)。转换器必须跨块携带「上一块是否以 CR 结尾」,
 * 否则后块的首个 LF 被当成裸 LF 再补一个 CR —— 写出 "OLD\r\r\nNEW",
 * 字节语义已经偏离源历史。
 *
 * state 由**一次交接**共享(快路径 / 慢路径同源),不跨交接复用;
 * 空块不携带字节,不能清掉「上一块以 CR 结尾」的事实。
 */
interface StaticHistoryCrlfState {
  /** 上一块(原始字节)是否以 CR(0x0d)结尾 —— 下一块的首个 LF 已配对。 */
  prevEndedWithCr: boolean;
}

function staticHistoryBytesForXterm(
  bytes: Uint8Array,
  state: StaticHistoryCrlfState,
): Uint8Array {
  const prevEndedWithCr = state.prevEndedWithCr;
  let bareLfCount = 0;
  for (let index = 0; index < bytes.length; index += 1) {
    if (bytes[index] !== 0x0a) continue;
    if (index === 0) {
      if (!prevEndedWithCr) bareLfCount += 1;
      continue;
    }
    if (bytes[index - 1] !== 0x0d) bareLfCount += 1;
  }
  if (bytes.length > 0) {
    state.prevEndedWithCr = bytes[bytes.length - 1] === 0x0d;
  }
  if (bareLfCount === 0) return bytes;
  const converted = new Uint8Array(bytes.length + bareLfCount);
  let target = 0;
  for (let index = 0; index < bytes.length; index += 1) {
    const byte = bytes[index]!;
    if (byte === 0x0a) {
      const paired =
        (index === 0 && prevEndedWithCr) ||
        (index > 0 && bytes[index - 1] === 0x0d);
      if (!paired) {
        converted[target] = 0x0d;
        target += 1;
      }
    }
    converted[target] = byte;
    target += 1;
  }
  return converted;
}

const STATIC_HISTORY_BOUNDARY = new Uint8Array([0x0d, 0x0a]);

/** 末字节已是 CR 时只补 LF —— 再补一整段 CRLF 会写出 "…\r\r\n"。 */
const STATIC_HISTORY_LF = new Uint8Array([0x0a]);

function withStaticHistoryBoundary(bytes: Uint8Array): Uint8Array {
  if (bytes.length === 0) return bytes;
  const last = bytes[bytes.length - 1]!;
  if (last === 0x0a) return bytes;
  if (last === 0x0d) {
    const terminated = new Uint8Array(bytes.length + 1);
    terminated.set(bytes);
    terminated.set(STATIC_HISTORY_LF, bytes.length);
    return terminated;
  }
  const terminated = new Uint8Array(bytes.length + 2);
  terminated.set(bytes);
  terminated.set(STATIC_HISTORY_BOUNDARY, bytes.length);
  return terminated;
}

/**
 * Writes static history first, then drains early session live and pane-buffered live
 * through one FIFO path. Read failures degrade history only; they never escape into
 * PTY creation failure handling and never leave live output locked.
 */
export async function streamScrollbackThenLive(
  paneId: string,
  sessionId: string,
  nextChunk: () => Promise<StaticHistoryChunk | null>,
  options?: { rawReplay?: boolean },
): Promise<{ degraded: boolean }> {
  const rawReplay = options?.rawReplay === true;
  if (readyTabs.has(paneId)) return { degraded: false };
  const sessionIsCurrent = () =>
    findPaneById(useStore.getState().terminal.tabs, paneId)?.pane.sessionId === sessionId;
  if (!sessionIsCurrent()) return { degraded: false };

  readyTabs.add(paneId);
  const attempt = beginHistoryAttempt(paneId);
  historyHandoffInProgress.add(paneId);
  const registeredWriter = xtermWriteMap.get(paneId);
  const writer = registeredWriter && isXtermRegistrationCurrent(paneId, registeredWriter)
    ? registeredWriter
    : undefined;
  if (!writer) historyHandoffAwaitingWriter.add(paneId);
  const isCurrent = () =>
    isHistoryAttemptCurrent(paneId, attempt) &&
    sessionIsCurrent() &&
    (writer === undefined || isXtermRegistrationCurrent(paneId, writer));
  let degraded = false;
  // 一次交接共享的 CRLF 跨块状态(快/慢路径同源):块边界可能把 CRLF
  // 切成 "…\r" + "\n…",转换时必须认出后块的首 LF 已配对。
  const crlfState: StaticHistoryCrlfState = { prevEndedWithCr: false };

  const timedNextChunk = (): Promise<StaticHistoryChunk | null> =>
    new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (isCurrent()) {
          void appendAppLog("scrollback-chunk-timeout", "warn", {
            pane_id: paneId,
            timeout_ms: scrollbackChunkTimeoutMs,
          }).catch(() => {});
        }
        reject(new Error(
          `scrollback chunk fetch timed out after ${scrollbackChunkTimeoutMs}ms`,
        ));
      }, scrollbackChunkTimeoutMs);
      Promise.resolve().then(nextChunk).then(
        (chunk) => {
          clearTimeout(timer);
          if (isCurrent()) {
            scrollbackReplayPulled.set(
              paneId,
              (scrollbackReplayPulled.get(paneId) ?? 0) + 1,
            );
          }
          // Production xterm uses convertEol:false; static projector rows need CRLF,
          // while live-attach VT100 snapshots must pass through raw byte-for-byte.
          resolve(chunk === null ? null : {
            ...chunk,
            bytes: rawReplay ? chunk.bytes : staticHistoryBytesForXterm(chunk.bytes, crlfState),
          });
        },
        (error) => {
          clearTimeout(timer);
          reject(error);
        },
      );
    });

  if (!writer) {
    const slowPathCap = rawReplay
      ? 4 * 1024 * 1024
      : STATIC_HISTORY_SLOW_PATH_CAP_BYTES;
    const chunks: Uint8Array[] = [];
    let total = 0;
    try {
      for (;;) {
        const chunk = await timedNextChunk();
        if (!isCurrent()) return { degraded };
        if (chunk === null) break;
        degraded ||= chunk.degraded;
        if (chunk.bytes.length === 0) continue;
        const remaining = slowPathCap - total;
        if (remaining <= 0) {
          degraded = true;
          continue;
        }
        const projected = chunk.bytes.subarray(0, remaining);
        degraded ||= projected.length !== chunk.bytes.length;
        if (!rawReplay && projected.length !== chunk.bytes.length) {
          // 本块被投影上限截断 —— 「上一块是否以 CR 结尾」必须按**实际
          // 写入**的投影末字节算,不能按被丢弃的完整块算。
          crlfState.prevEndedWithCr =
            projected.length > 0 && projected[projected.length - 1] === 0x0d;
        }
        chunks.push(projected);
        total += projected.length;
      }
    } catch (error) {
      degraded = true;
      if (isCurrent() && import.meta.env.DEV) {
        console.warn("[scrollback] chunked replay fetch failed (slow path)", paneId, error);
      }
    }
    if (!isCurrent()) return { degraded };
    const merged = new Uint8Array(total);
    let offset = 0;
    for (const chunk of chunks) {
      merged.set(chunk, offset);
      offset += chunk.length;
    }
    pendingHistory.set(paneId, rawReplay ? merged : withStaticHistoryBoundary(merged));
    pendingHistoryAttempts.set(paneId, attempt);
    let resolveDrain!: () => void;
    const drainCompleted = new Promise<void>((resolve) => { resolveDrain = resolve; });
    pendingHistoryDrains.set(paneId, {
      attempt,
      completed: drainCompleted,
      resolve: resolveDrain,
    });
    historyHandoffInProgress.delete(paneId);
    historyHandoffAwaitingWriter.delete(paneId);
    const currentWriter = xtermWriteMap.get(paneId);
    if (currentWriter && isXtermRegistrationCurrent(paneId, currentWriter)) {
      scheduleXtermDrain(paneId, currentWriter);
    }
    return { degraded };
  }

  let hasHistory = false;
  let historyEndsWithNewline = true;
  let historyEndsWithCr = false;
  try {
    for (;;) {
      const chunk = await timedNextChunk();
      if (!isCurrent()) return { degraded };
      if (chunk === null) break;
      degraded ||= chunk.degraded;
      if (chunk.bytes.length > 0) {
        hasHistory = true;
        const lastByte = chunk.bytes[chunk.bytes.length - 1]!;
        historyEndsWithNewline = lastByte === 0x0a;
        historyEndsWithCr = lastByte === 0x0d;
        writer(chunk.bytes);
      }
    }
  } catch (error) {
    degraded = true;
    if (isCurrent() && import.meta.env.DEV) {
      console.warn("[scrollback] chunked replay fetch failed", paneId, error);
    }
  } finally {
    if (isCurrent()) {
      // 交接边界:末字节已是 LF → 什么都不补;末字节是 CR → 只补 LF 配成
      // CRLF;否则补一整段 CRLF(与慢路径 withStaticHistoryBoundary 同语义)。
      if (!rawReplay && hasHistory && !historyEndsWithNewline) {
        writer(historyEndsWithCr ? STATIC_HISTORY_LF : STATIC_HISTORY_BOUNDARY);
      }
      historyHandoffInProgress.delete(paneId);
      drainLiveOutput(paneId, sessionId, writer, isCurrent);
    }
  }
  return { degraded };
}

/** Shared live-only drain: session-id early chunks precede pane chunks; static history never enters OSC7. */
function drainLiveOutput(
  paneId: string,
  sessionId: string,
  writer: XtermWriter,
  isCurrent: () => boolean,
): void {
  const drainChunks = (frames: ParserFrame[]): void => {
    const scanner = sessionId ? getOrCreateOsc7Scanner(sessionId) : null;
    for (const frame of frames) {
      if (!isCurrent()) return;
      scanner?.feed(frame.bytes);
      if (frame.seq !== null) {
        // Task 6:drain 进入 xterm 的帧在 parser 完成后精确 ACK
        //(fired 标记 + outstanding 成员检查双幂等;__yhSessionIds
        // 供 patch-xterm 的 parse-fail 钩子归因 —— 单帧写入恒一个会话)。
        let fired = false;
        const sid = frame.sessionId;
        const seq = frame.seq;
        const onParsed = () => {
          if (fired) return;
          fired = true;
          finalizeParsedSeqs(sid, [seq]);
        };
        (onParsed as { __yhSessionIds?: string[] }).__yhSessionIds = [sid];
        writer(frame.bytes, onParsed);
      } else {
        writer(frame.bytes);
      }
    }
    if (!scanner || !isCurrent()) return;
    const drainedCwd = scanner.takeLastHostPath();
    if (!drainedCwd) return;
    setTabCwd(drainedCwd.path, paneId, drainedCwd.host)
      .then((result) => {
        if (!result || !isCurrent()) return;
        useStore.getState().setPaneCwdById(paneId, result.cwd);
      })
      .catch(() => {});
  };

  if (sessionId && pendingChunksBySessionId.has(sessionId)) {
    const pending = pendingChunksBySessionId.get(sessionId)!;
    if (import.meta.env.DEV) {
      console.log(
        `[YH-PTY] drainLiveOutput(${paneId.slice(0, 8)}): ` +
          `draining ${pending.length} session_id-buffered chunks`,
      );
    }
    drainChunks(pending);
    if (!isCurrent()) return;
    pendingChunksBySessionId.delete(sessionId);
    pendingSessionBytes.delete(sessionId);
  }

  const buffered = scrollbackBuffer.get(paneId) ?? [];
  if (buffered.length > 0 && import.meta.env.DEV) {
    console.log(
      `[YH-PTY] drainLiveOutput(${paneId.slice(0, 8)}): ` +
        `draining ${buffered.length} scrollbackBuffer chunks`,
    );
  }
  drainChunks(buffered);
  if (!isCurrent()) return;
  scrollbackBuffer.delete(paneId);
  scrollbackBufferBytes.delete(paneId);
  bufferingTabs.delete(paneId);
}

/**
 * Tear down buffering, ready, deferred history, and generation state on close or
 * reconnect. Passing the outgoing session id avoids resolving a newer session and
 * clears its early-live buffer without a soft TOCTOU.
 */
export function resetScrollbackState(tabId: string, sessionId?: string): void {
  bufferingTabs.delete(tabId);
  readyTabs.delete(tabId);
  settlePendingHistoryDrain(tabId);
  pendingHistory.delete(tabId);
  pendingHistoryAttempts.delete(tabId);
  historyAttemptGeneration.delete(tabId);
  historyHandoffInProgress.delete(tabId);
  historyHandoffAwaitingWriter.delete(tabId);
  // round-139: clear the coalescing window state — queued chunks belong
  // to the dead session and must not flush into the tab's next xterm.
  // 2026-08-04 review:先 flush 再清 —— 未到 rAF/quiet 时限的尾部 chunk
  // 属于即将离开的 session,应在清队列前上屏(writer 可能还活着:closeTab
  // 在 React unmount 之前 / reconnectShell 在新 xterm mount 之前)。
  // flushPendingOutput 尊重 disposed-xterm 守卫(死 xterm → scrollbackBuffer
  // fallback)—— 因此 scrollbackBuffer.delete 必须放在 flush **之后**,
  // 才能把 fallback 写入的条目一并丢弃(dead-writer 场景该输出已在磁盘
  // scrollback log,下次 boot replay 可见;2026-08-04 review P3:此前 delete
  // 在前,fallback 在后,会留下 orphan 条目)。
  flushPendingOutput(tabId);
  const pending = pendingOutputByTab.get(tabId);
  if (pending) {
    if (pending.rafId !== null) cancelAnimationFrame(pending.rafId);
    if (pending.capTimer !== null) clearTimeout(pending.capTimer);
    if (pending.quietTimer !== null) clearTimeout(pending.quietTimer);
    pendingOutputByTab.delete(tabId);
  }
  // 在 flush 之后删(见上方注释:flush 的 dead-writer fallback 会重写)。
  scrollbackBuffer.delete(tabId);
  scrollbackBufferBytes.delete(tabId);
  // round-92: 也要清 pendingChunksBySessionId(per-sessionId
  // buffer)。round-126 R3-7: 调用方可显式传 sessionId (reconnectShell
  // 手里就有 oldId), 不传时回查 store (closeTab 之前 tab 还在 store 里)。
  const sid =
    sessionId ??
    findPaneById(useStore.getState().terminal.tabs, tabId)?.pane.sessionId;
  if (sid) {
    pendingChunksBySessionId.delete(sid);
    pendingSessionBytes.delete(sid);
    // Task 6:close/reconnect 由 Rust close/EOF 清台账,前端丢本地
    // credit 状态(未消费帧不再 ACK)。
    dropParserSession(sid);
  }
  // review 修复:syncFrameProbeByTab(per-tab sync-frame 探测状态)随
  // reset 一并清理 —— pre-fix 只有 DEV 写入却无任何删除点,dev 长会话
  // 开关大量 tab 会缓慢累积。
  syncFrameProbeByTab.delete(tabId);
  // 内存修复(2026-09-19):disposedXtermTabs 的 dispose 标记随 reset
  // 一并摘除 —— 此前 pane 关闭后标记永存,只增不减。close 路径上真正的
  // 终点清理在注册返回的 cleanup(unmount 时 creation cleanup 会
  // 在本 reset 之后重新打标,见该处注释);这里兜底 reconnect / D1 失败
  // 等 pane 不卸载的复位路径,并保持 reset 作为「统一清 map 出口」的
  // 完整性。
  disposedXtermTabs.delete(tabId);
  // v3.0.9 review round-2:pane id 跨 reconnect 存活,计数器不清会让
  // 下一次重放的 chunks_pulled 累计旧值,破坏哨兵日志「0=首块楔死 /
  // N>0=慢而未死」的判别语义;close 路径也顺带回收条目。
  scrollbackReplayPulled.delete(tabId);
}

/**
 * Test-only: reset the singleton guard so the next `installShellOutputRouter`
 * call re-runs the install.  Production callers should not need this — the
 * guard is set on the first call and cleared only by full app reload.  Tests
 * use this in `beforeEach` so each test re-installs the listener and the
 * captured handler reflects that test's expectations.
 *
 * Also clears live buffers, handoff generations, deferred history, and writer
 * registrations so module state cannot leak between tests.
 * @internal
 */
export function __testResetShellOutputRouterForTests(): void {
  shellOutputRouterInstalled = false;
  scrollbackBuffer.clear();
  scrollbackBufferBytes.clear();
  pendingChunksBySessionId.clear();
  pendingSessionBytes.clear();
  bufferCapWarned.clear();
  bufferingTabs.clear();
  readyTabs.clear();
  scrollbackReplayPulled.clear();
  // Task 6: credit 状态随 router 重置清零(测试再经
  // __resetParserCreditForTests 独立清计数)。
  parserCreditBySession.clear();
  for (const paneId of pendingHistoryDrains.keys()) settlePendingHistoryDrain(paneId);
  pendingHistory.clear();
  pendingHistoryAttempts.clear();
  historyAttemptGeneration.clear();
  historyAttemptCounter = 0;
  historyHandoffInProgress.clear();
  historyHandoffAwaitingWriter.clear();
  xtermWriteMap.clear();
  disposedXtermTabs.clear();
  // review 修复:syncFrameProbeByTab(DEV 探测状态)测试间清零。
  syncFrameProbeByTab.clear();
  // Round-111 review C9: also clear per-session OSC 7 scanners so
  // tests don't leak scanner state across `beforeEach` boundaries
  // (the test-reset hook is the documented owner of the Map).
  osc7ScannersBySessionId.clear();
  // Task 3 + Task 4: clear in-flight close owners (timers + map) ——
  // 否则上个用例挂起的 backoff timer / owner 会漏进下个用例。
  for (const owner of sessionCloseOwners.values()) {
    if (owner.timer !== null) clearTimeout(owner.timer);
  }
  sessionCloseOwners.clear();
  // Task 4: close 最终失败的零内容计数同样按用例清零(parser / EOF
  // 分开计数,重置也分开,互不串味)。
  eofFallbackCloseFailures = 0;
  parserCloseFailures = 0;
}

/**
 * Test-only: 查询 tab 的 xterm dispose 标记(round-2 修复的接线
 * tripwire —— Terminal.tsx 必须在 term.dispose() 前打标记,否则
 * unmount flush 写死 xterm)。
 * @internal
 */
export function __isXtermDisposedForTests(tabId: string): boolean {
  return disposedXtermTabs.has(tabId);
}

// ─── round-130: boot 预热 (prewarm) ────────────────────────────────────────────
//
// 用户报告:"切换 tab 的时候会有些晃眼"。根因之一是 persisted pane 首次
// 激活才创建 PTY 并恢复静态历史。预热策略:boot 完成后后台串行跑各 pane 的
// D1;隐藏容器用已记录的代理尺寸,静态历史在隐藏时完成,切换时直接呈现成品。
//
// 不变量:
//   - PTY 创建仍然只走 Terminal.tsx 的 D1 闭包(registerTabD1 注册),不
//     违反 CLAUDE.md "不要在 D1/reconnect 之外加 createShellSession"。
//   - 用户在预热期间切到某 tab:trigger effect 调同一个 doCreateRef →
//     inFlightD1 dedupe(round-120)→ 不会重复 spawn。
//   - 无代理尺寸时预热整体放弃,tab 保持 pending,退回激活时懒创建的
//     pre-round-130 行为(graceful degradation)。

// v31 / Task 4: 按 tabId 分桶;lastFittedTabId 跟踪最近一次记录的 tab,
// 维持「全局代理尺寸」语义(单 pane 下与改造前完全等价)。
// Task 8: getLastFittedPtySize 加可选 tabId —— 传 tabId 时优先返回该 tab
// 自己的记录(预热 tab B 的隐藏 pane 用 tab B 实测尺寸,而不是恰好最后
// fit 的那个 tab 的),没有记录才回落全局最近值。
const fittedPtySizeByTabId = new Map<string, { cols: number; rows: number }>();
let lastFittedTabId: string | null = null;

/** 可见 tab 量到真实 cols/rows 后记录,供预热路径的隐藏 tab 复用。
 *  tabId 为空(仅测试里的裸 <Terminal/> 没传 tabId)时跳过 —— 否则
 *  尺寸会落进 "" 桶,并经 lastFittedTabId 变成全局代理尺寸的 fallback。 */
export function recordFittedPtySize(
  tabId: string,
  cols: number,
  rows: number,
): void {
  if (tabId && cols > 0 && rows > 0) {
    fittedPtySizeByTabId.set(tabId, { cols, rows });
    lastFittedTabId = tabId;
  }
}

/**
 * 代理尺寸查询。传 `tabId` 时优先返回该 tab 的记录,无记录(或没传)
 * 回落「全局最近记录」;完全没有记录返回 null。
 * 已知近似(spec §8 风险 2):同 tab 多 pane 下各 pane 尺寸可能不同,
 * 这里只有 tab 粒度 —— 接受隐藏 pane 首帧 minor reflow(切过去 RO fit
 * 会立即修正)。
 */
export function getLastFittedPtySize(tabId?: string): {
  cols: number;
  rows: number;
} | null {
  if (tabId) {
    const perTab = fittedPtySizeByTabId.get(tabId);
    if (perTab) return perTab;
  }
  return lastFittedTabId
    ? (fittedPtySizeByTabId.get(lastFittedTabId) ?? null)
    : null;
}

type TabD1Fn = () => Promise<void>;
const d1ByTabId = new Map<string, TabD1Fn>();

/** Terminal.tsx 的 doCreateRef effect 注册/反注册本 pane 的 D1 闭包
 *  (v31: key 语义 paneId,名字不动 —— 调用方 Task 4 适配)。 */
export function registerTabD1(tabId: string, d1: TabD1Fn): void {
  d1ByTabId.set(tabId, d1);
}

export function unregisterTabD1(tabId: string): void {
  d1ByTabId.delete(tabId);
}

let prewarmInFlight: Promise<void> | null = null;

/**
 * 后台串行预热所有 pending tab。并发调人去重(返回同一个 Promise)。
 * `proxyWaitMs`: 等可见 tab 首次 fit 记录代理尺寸的上限(boot 后 active
 * tab 的 mount-fit ~200ms 内会记录;超时仍无 → 放弃预热,tab 保持懒创建)。
 * `perTabTimeoutMs`: 单个 tab 的 D1 超时(round-131 review F5)—— 一个
 * hanging D1(RAF throttle / IPC 卡死)不得拖死整条串行链;超时跳过,
 * 该 tab 保持 pending。D1 本体自 E11 修复(2026-09-18)起带 30s 看门狗:
 * 超时解除 inFlightD1 占位(隐藏 pane 保持 pending、可见 pane 翻 dead),
 * 用户激活时 trigger effect 起的是**全新**一轮而不再并入悬挂的旧尝试
 * (E11 前会经 inFlightD1 dedupe 并入同一个永不 settle 的 Promise,
 * 只能 reload 恢复);迟到恢复的旧 body 由 attemptStale 检查点拦下,
 * 已建出的会话走孤儿清理。迟到的 D1 若最终失败,
 * dead-mark 发生在 prewarm 的 F4 回退检查之后,不会被回退(该 tab 显示
 * dead + reconnect 按钮,语义可接受 —— 失败最终是真实发生的)。
 */
export async function prewarmPendingTabs(
  {
    proxyWaitMs = 4000,
    perTabTimeoutMs = 30_000,
  }: { proxyWaitMs?: number; perTabTimeoutMs?: number } = {},
): Promise<void> {
  if (prewarmInFlight) return prewarmInFlight;
  prewarmInFlight = (async () => {
    const pollStepMs = 100;
    for (
      let waited = 0;
      waited < proxyWaitMs && !getLastFittedPtySize();
      waited += pollStepMs
    ) {
      await new Promise((r) => setTimeout(r, pollStepMs));
    }
    if (!getLastFittedPtySize()) return;
    // round-131 (2026-07-20) review F2: 每个 tab 每轮预热最多尝试一次。
    // d1() 可能不翻 status 就 resolve(fit-bail / cancelled / 任何
    // silent-bail)—— 没有 attempted 守卫,循环会每 120ms 反复命中
    // 同一个 tab 无限自旋。
    const attempted = new Set<string>();
    for (;;) {
      // v31: pending 判定按 pane 粒度 —— 每轮读 fresh state:预热期间
      // 用户可能切 tab(该 pane 变 alive)、关 pane/tab(从 store 移除)、
      // reconnect(翻 pending)—— 都实时反映。
      let nextPaneId: string | undefined;
      for (const t of useStore.getState().terminal.tabs) {
        for (const p of Object.values(t.panes)) {
          if (
            p.status === "pending" &&
            d1ByTabId.has(p.id) &&
            !attempted.has(p.id) &&
            !isSurvivingHostedPane(p.id)
          ) {
            nextPaneId = p.id;
            break;
          }
        }
        if (nextPaneId !== undefined) break;
      }
      if (nextPaneId === undefined) break;
      attempted.add(nextPaneId);
      const d1 = d1ByTabId.get(nextPaneId);
      if (!d1) break;
      try {
        await Promise.race([
          d1(),
          new Promise<void>((resolve) =>
            setTimeout(resolve, perTabTimeoutMs),
          ),
        ]);
      } catch {
        // doCreate 内部已处理失败(标 dead + 关孤儿 PTY);这里兜底
        // 防止未预期的 rejection 中断整个预热链。
      }
      // round-131 review F4: prewarm 触发的 D1 失败不得把用户从未看过
      // 的 pane 标 dead —— dead 是"用户看着它失败"的语义(接 TabStrip
      // reconnect 按钮),后台预热失败应回退 pending,留给激活时的
      // trigger-effect 懒路径重试(pre-round-130 行为)。
      //
      // round-131 review 2nd pass (MED): 只回退 D1-失败风味的 dead
      // (catch 标 dead 时清空了 sessionId)。EOF 风味的 dead(D1 成功
      // 后 zsh 立即退出,router dead-flip 保留 sessionId)不能回退 ——
      // 否则产生 "pending + 非空 sessionId":违反 reconnect.ts R4-C
      // 依赖的不变量,reconnectShell early-return,session + zdotdir
      // 永久泄漏;且回退路径没有 resetScrollbackState,retry 的 handoff
      // 会被 stale readyTabs entry 吞掉。EOF dead
      // 是真实死亡,保留 dead 让用户走 reconnect 按钮。
      const after = findPaneById(
        useStore.getState().terminal.tabs,
        nextPaneId,
      )?.pane;
      if (after?.status === "dead" && after.sessionId === "") {
        useStore.getState().setTerminalTabs(
          useStore.getState().terminal.tabs.map((t) =>
            t.panes[nextPaneId]
              ? {
                  ...t,
                  panes: {
                    ...t.panes,
                    [nextPaneId]: {
                      ...t.panes[nextPaneId]!,
                      status: "pending" as const,
                    },
                  },
                }
              : t,
          ),
        );
      }
      // 串行 + 让出主线程:避免 boot 后瞬间连续 spawn N 个 zsh 抢占
      // IPC / CPU,也给用户主动切 tab 的 D1 让路。
      await new Promise((r) => setTimeout(r, 120));
    }
  })();
  try {
    await prewarmInFlight;
  } finally {
    prewarmInFlight = null;
  }
}

/**
 * Test-only: 清预热相关模块态(lastFittedPtySize / D1 registry /
 * in-flight 标记),避免跨测试污染。生产代码不应调用。
 * @internal
 */
export function __resetPrewarmForTests(): void {
  fittedPtySizeByTabId.clear();
  lastFittedTabId = null;
  d1ByTabId.clear();
  prewarmInFlight = null;
}

// ─── Ref registration ─────────────────────────────────────────────────────────

// review round-2:tab 关闭的 unmount 路径上,React 按声明顺序跑
// cleanup —— creation effect 先 term.dispose(),registration effect
// 后注册的 cleanup → flushPendingOutput 的直写会写进已 dispose 的
// xterm(WriteBuffer 的 setTimeout _innerWrite 在死 core 上跑)。
// Terminal.tsx 在 dispose 前通过同一注册的 markDisposed 打标,
// flush 检查标记走 scrollbackBuffer fallback
// (chunk 本就已进磁盘 log,丢弃无感)。重新注册(同一 tab remount)
// 时清除标记。
const disposedXtermTabs = new Set<string>();

export function markXtermDisposed(tabId: string): void {
  disposedXtermTabs.add(tabId);
}

/** Only the captured registration may unregister itself. */
function unregisterXtermWriter(paneId: string, writer: XtermWriter): void {
  if (xtermWriteMap.get(paneId) !== writer) return;
  flushPendingOutput(paneId);
  if (xtermWriteMap.get(paneId) !== writer) return;
  xtermWriteMap.delete(paneId);
  disposedXtermTabs.delete(paneId);
}

export function setActiveXtermRef(
  paneId: string,
  ref: {
    write: (data: Uint8Array, onParsed?: () => void) => void;
  } | null,
): XtermRegistrationCleanup | undefined {
  if (ref === null) {
    const current = xtermWriteMap.get(paneId);
    if (current) unregisterXtermWriter(paneId, current);
    else {
      flushPendingOutput(paneId);
      disposedXtermTabs.delete(paneId);
    }
    return;
  }
  disposedXtermTabs.delete(paneId);
  // A fast handoff bound to an old writer is cancelled by replacement. A slow
  // handoff keeps buffering when its first (or replacement) writer arrives.
  if (!historyHandoffAwaitingWriter.has(paneId)) {
    historyHandoffInProgress.delete(paneId);
  }
  const writer = ref.write.bind(ref);
  xtermWriteMap.set(paneId, writer);
  scheduleXtermDrain(paneId, writer);
  return Object.assign(() => unregisterXtermWriter(paneId, writer), {
    markDisposed: () => {
      if (xtermWriteMap.get(paneId) === writer) markXtermDisposed(paneId);
    },
  });
}

/** Registration and deferred static handoff share the same owned drain. */
function scheduleXtermDrain(paneId: string, writer: XtermWriter): void {
  const isCurrentRegistration = () => isXtermRegistrationCurrent(paneId, writer);
  requestAnimationFrame(() => {
    if (!isCurrentRegistration() || historyHandoffInProgress.has(paneId)) return;
    const sessionId = findPaneById(
      useStore.getState().terminal.tabs,
      paneId,
    )?.pane.sessionId ?? "";
    const content = pendingHistory.get(paneId);
    const historyAttempt = pendingHistoryAttempts.get(paneId);
    const isCurrentDrain = () =>
      isCurrentRegistration() &&
      (historyAttempt === undefined || isHistoryAttemptCurrent(paneId, historyAttempt));

    if (content !== undefined) {
      if (!isCurrentDrain()) return;
      if (content.length > 0) writer(content);
      if (!isCurrentDrain()) return;
      pendingHistory.delete(paneId);
      pendingHistoryAttempts.delete(paneId);
    }
    drainLiveOutput(paneId, sessionId, writer, isCurrentDrain);
    if (historyAttempt !== undefined && isCurrentDrain()) {
      settlePendingHistoryDrain(paneId, historyAttempt);
    }
  });
}

// ─── Helpers ────────────────────────────────────────────────────────────────
//
// round-82 (2026-07-07): writeCwdAnchor and writeZshHooks are now
// NO-OPS — the cwd anchor and OSC hooks are installed at shell
// spawn time by Rust (`build_zsh_init_script` in
// `src-tauri/src/pty_tauri.rs`). The pre-round-82 approach wrote
// `cd "<path>"` and `preexec() {...}; precmd() {...}` to the PTY
// via `writeToShell` after zsh had already entered zle mode, and
// zle echoed those bytes back to the user as visible source-code
// noise on every new tab — kernel-level ECHO off
// (`configure_pty_no_echo`) only stops the line discipline from
// echoing, not zle's own input render path. The Rust-side init
// runs in `zsh -c` non-interactive mode (no zle), installs the
// hooks silently, then forks `zsh -l` (no `exec` so the function
// table survives) as the user-facing interactive shell.
//
// The functions are kept (as no-ops) so callers in createTab stay
// the same; round-80's trailing `stty echo\n` is no longer needed
// because we never write to a brand-new PTY that was started with
// ECHO off.
//
// round-99 (D1 follow-up): `writeCwdAnchor` / `writeZshHooks` were
// deleted entirely — they're no-ops and `createTab` no longer calls
// them (PTY creation moved to Terminal.tsx's mount effect). The
// cwd is set on the process via `CommandBuilder::cwd()` before zsh
// spawns (see pty_tauri.rs::create_shell_session); zsh hooks are
// installed by `build_zsh_init_script` in Rust.

// ─── Hook ──────────────────────────────────────────────────────────────────

export function useTerminalTabs(): UseTerminalTabsReturn {
  // round-114 (P1-3): subscribe to individual terminal fields rather than
  // the whole `terminal` object so a cwd-only mutation (setPaneCwdById) that
  // rebuilds the tabs array still triggers this hook — but mutations that
  // touch only one pane's status/sessionId now produce finer-grained
  // re-renders.
  const tabs = useStore((s) => s.terminal.tabs);
  const activeTabId = useStore((s) => s.terminal.activeTabId);
  // round-114 REV-10: `activeTab` is recomputed INSIDE the useMemo
  // factory below, not here. The pre-fix version did `tabs.find(...)`
  // on every render, returning a fresh object reference each time,
  // which then went into the memoized `return` and — because the
  // returned object's ref changed — made the memo invalid on every
  // render anyway (defeating the memo). Moving the find into the
  // factory means `activeTab` is only re-derived when the factory
  // re-runs (i.e. when `tabs` or `activeTabId` actually change),
  // and the memo's identity stays stable across unrelated renders.

  // round-114 (P1-4): each action callback is wrapped in
  // `useCallback(..., [])` so its ref is stable across renders.
  // They all read fresh state via `useStore.getState()` at call
  // time, which is correct under React's stale-closure rules and
  // also avoids the need for any state to appear in deps. With
  // stable refs the useMemo at the bottom only invalidates when
  // `tabs` or `activeTabId` actually changes (the legitimate
  // triggers) instead of every render.
  const createTab = useCallback(async (opts?: { cwd?: string; initialCommand?: string; initialAgentLaunch?: import("./agentLaunch").InitialAgentLaunch }): Promise<TerminalTab> => {
    // Read tabs fresh from the store — never use the React-snapshot `tabs`
    // from the hook closure, which can be stale if createTab is called twice
    // in quick succession (e.g. user spams ⌘T or clicks + twice). Stale
    // tabs would cause one of the two concurrent createTabs to overwrite the
    // other's tab from the store.
    const freshState = useStore.getState();
    const currentTabs = freshState.terminal.tabs;
    const currentActive = currentTabs.find(
      (t) => t.id === freshState.terminal.activeTabId,
    );
    // v31: cwd 继承 active tab 的 active pane。
    const cwd = opts?.cwd
      ?? (currentActive ? getActivePane(currentActive)?.cwd : undefined)
      ?? freshState.shell.cwd
      ?? "~/.kaya";
    // round-99 (D1 follow-up): createTab no longer calls
    // createShellSession itself. The actual PTY creation moved to
    // Terminal.tsx's mount effect so we can measure the rendered pane
    // size first (FitAddon.proposeDimensions after document.fonts.ready
    // resolves) and pass the correct cols/rows to createShellSession.
    // Otherwise the PTY is born at the Rust fallback 120x40 and any
    // TUI that reads `process.stdout.columns` at startup (Claude
    // Code, htop, etc.) formats for 120 cols in a 177-col pane —
    // visible as a huge right margin in /help output.
    //
    // The tab is added to the store as status="pending" (sessionId="");
    // Terminal.tsx's mount effect awaits fonts.ready, measures the
    // container, calls createShellSession, and flips the pane to
    // status="alive" via the setPaneSessionId action. Until then
    // the tab strip shows the new tab (UX unchanged from pre-round-99)
    // and the Terminal panel renders an empty xterm that activates
    // the moment the PTY is born.
    //
    // v31: tabId 与 paneId 各自独立生成(不再同 id —— 迁移过来的旧
    // tab 才是 tab.id === pane.id)。新 tab 恒为单 pane 叶子布局。
    const paneId = crypto.randomUUID();
    const now = Date.now();
    const tab: TerminalTab = {
      id: crypto.randomUUID(),
      layout: { kind: "leaf", paneId },
      panes: {
        [paneId]: {
          id: paneId,
          sessionId: "",
          title: "shell",
          cwd,
          hasForeground: false,
          status: "pending",
          createdAt: now,
          lastAgentId: "",
        },
      },
      activePaneId: paneId,
      createdAt: now,
      initialCommand: opts?.initialCommand,
      ...(opts?.initialAgentLaunch ? { initialAgentLaunch: opts.initialAgentLaunch } : {}),
    };
    // Round-118 (v1.1.6): insert the new tab IMMEDIATELY AFTER the active
    // tab instead of pushing to the end. macOS-standard behavior
    // (iTerm2 / Terminal.app / Chrome / VSCode all do this): ⌘T feels
    // like "split a new tab from the current one and focus it", so
    // the new tab lands right next to the active one. Tabs that were
    // AFTER the active tab get pushed back by 1. Edge case: when there
    // is no active tab (activeTabId empty or pointing at a removed
    // tab), fall back to push-to-end — the strip can't anchor
    // "after" an absent reference.
    const activeIndex = currentTabs.findIndex(
      (t) => t.id === freshState.terminal.activeTabId,
    );
    const nextTabs = [...currentTabs];
    if (activeIndex === -1) {
      nextTabs.push(tab);
    } else {
      nextTabs.splice(activeIndex + 1, 0, tab);
    }
    freshState.setTerminalTabs(nextTabs);
    freshState.setActiveTabId(tab.id);
    // round-111: seed the new pane's HISTFILE with a snapshot of the
    // global ~/.zsh_history so ↑ in the new pane sees the user's prior
    // command history from before the pane was created. Runs in
    // parallel with the rest of the tab creation; if it fails (rare
    // — disk full, permission error) we log in dev and the pane
    // simply starts with an empty history ring (acceptable).
    // v31: HISTFILE 键是 paneId(closePaneCore 的 merge/delete 同键)。
    copyGlobalHistoryToTab(paneId).catch((e) => {
      if (import.meta.env.DEV) {
        console.warn("[round-111] copy_global_to_tab failed for pane", paneId, e);
      }
    });
    return tab;
  }, []);

  // NOTE: confirm dialog for hasForeground tabs is handled by TabStrip
  // (TabStrip has useTranslation; useTerminalTabs is a plain module, not a hook).
  // TabStrip checks hasForeground before calling closeTab and shows the i18n
  // confirm dialog. closeTab itself does NOT window.confirm.
  //
  // Defined BEFORE `closeTab` so closeTab's `[selectTab]` dep can
  // resolve at module-load time (TDZ). `selectTab` is stable via
  // `useCallback(..., [])`, so closeTab is stable too.
  const selectTab = useCallback((id: string): void => {
    useStore.getState().setActiveTabId(id);
    // round-81 (2026-07-07): ⌘⇧[ / ⌘⇧] hotkey (and ⌘1-⌘9 in
    // general) previously set activeTabId but did NOT transfer DOM
    // focus — so the previously-focused element (chat composer, or
    // nothing) kept focus, leaving the user unable to type into the
    // newly-active tab without first clicking the terminal body.
    // After the active tab id flips, find the corresponding overlay
    // textarea by its `data-pane-id` attribute (v31: 原为
    // `data-tab-id`,Terminal.tsx 在 Task 4 改为按 pane 打标) and
    // focus it. The query is scoped to mounted overlays — inactive
    // tabs are hidden via the HTML `hidden` attribute (display: none)
    // but their <textarea> is still in the DOM (TerminalPanelMulti
    // mounts all tabs at boot), so the querySelector still finds them.
    // 目标 pane = 该 tab 的 activePaneId(rAF 时 fresh read,不等
    // React commit 的旧快照)。
    //
    // We use requestAnimationFrame to defer the focus to after
    // React commits the activeTabId change — the new active tab's
    // panel just flipped from `hidden` to visible, and we want
    // xterm.js to settle its focus-class state first (round-79
    // toggles .focus on the xterm root on overlay focus/blur).
    if (typeof document !== "undefined") {
      requestAnimationFrame(() => {
        // 2026-09-05(PR #52 macOS CI flake 复盘):焦点在 <input>(tab
        // 重命名 inline 编辑、Settings 表单)时不抢。rAF 回调与「input
        // 挂载后下一帧聚焦」的先后只在同帧有序,慢机器上本回调可能晚于
        // rename input 聚焦执行 —— 无守卫会把焦点抢回 overlay,触发
        // input 的 blur 提交(撞名时直接退出编辑态)。TEXTAREA 不在
        // 守卫内:⌘1-9/⌘⇧[] 切 tab 时 activeElement 是上一个 tab 的
        // overlay(textarea),焦点必须跟到新 tab(round-81 契约)。
        if (document.activeElement instanceof HTMLInputElement) return;
        const tab = useStore.getState().terminal.tabs.find((t) => t.id === id);
        const paneId = tab?.activePaneId;
        if (!paneId) return;
        const overlay = document.querySelector<HTMLTextAreaElement>(
          `textarea.terminal-overlay[data-pane-id="${CSS.escape(paneId)}"]`,
        );
        if (overlay) {
          overlay.focus({ preventScroll: true });
        }
      });
    }
  }, []);

  const closeTab = useCallback(
    (id: string) => closeTabCore(id, selectTab),
    [selectTab],
  );

  // v31: pane 级关闭。refocus 仍传 selectTab —— 只有「树删空 → 整 tab
  // 移除」分支会用到(邻居 tabId);tab 内存活时焦点由 activePaneId
  // 落盘 + Terminal 侧 effect 负责(Task 7)。
  const closePane = useCallback(
    (paneId: string) => closePaneCore(paneId, selectTab),
    [selectTab],
  );

  // v31: tab 内分屏。只建 store 变更(pending pane 插入 + activePane
  // 切换 + HISTFILE seed);PTY 由 Terminal mount effect 的 D1 创建,
  // UI/快捷键在 Task 5 接。无 active tab/pane、或 activePaneId 不在
  // layout 里(corrupt state)时返回 null。
  const splitPane = useCallback(
    async (dir: "row" | "col"): Promise<string | null> => {
      const freshState = useStore.getState();
      const { tabs: currentTabs, activeTabId } = freshState.terminal;
      const tab = currentTabs.find((t) => t.id === activeTabId);
      if (!tab) return null;
      const activePane = getActivePane(tab);
      if (!activePane) return null;
      const newPaneId = crypto.randomUUID();
      const newLayout = splitLeaf(
        tab.layout,
        tab.activePaneId,
        dir,
        newPaneId,
        crypto.randomUUID(), // split 节点 id
      );
      if (newLayout === tab.layout) return null; // activePaneId 不在树里
      const newPane: TerminalPane = {
        id: newPaneId,
        sessionId: "",
        title: "shell",
        cwd: activePane.cwd, // cwd 继承 active pane
        hasForeground: false,
        status: "pending",
        createdAt: Date.now(),
        lastAgentId: "",
      };
      freshState.setTerminalTabs(
        currentTabs.map((t) =>
          t.id === tab.id
            ? {
                ...t,
                layout: newLayout,
                panes: { ...t.panes, [newPaneId]: newPane },
                activePaneId: newPaneId,
              }
            : t,
        ),
      );
      // 同 createTab:HISTFILE 键 paneId,seed 全局历史快照。
      copyGlobalHistoryToTab(newPaneId).catch((e) => {
        if (import.meta.env.DEV) {
          console.warn("[round-111] copy_global_to_tab failed for pane", newPaneId, e);
        }
      });
      return newPaneId;
    },
    [],
  );

  // Round-UX: register a module-level hook so the shell:output
  // router's EOF handler can drive the same close path as ⌘W / ×.
  // The router lives outside React so it can't call this hook's
  // `closePane` directly; instead it calls `closeOnEofHook(paneId)`
  // which we point at
  // `(paneId) => confirmClosePane(tab, pane).then(ok => ok && closePane(paneId))`
  // — v33 起先过 isLastPaneOfLastTab:最后一个 tab 的最后一格 exit
  // 走 confirmAndCloseApp(关 app),不再删成零 tab 僵尸窗口。
  // Registration is idempotent across hook re-mounts
  // (`setCloseOnEofHook(fn)` overwrites any prior slot); cleanup
  // restores the no-hook state so a stale captured ref doesn't
  // outlive the component (HMR safety).
  useEffect(() => {
    const fn = (paneId: string) => {
      const state = useStore.getState();
      const found = findPaneById(state.terminal.tabs, paneId);
      if (!found) return;
      // v33 (2026-08-18): 最后一个 tab 的最后一格 exit → 关 app(iTerm2
      // 语义),走 app 级确认 + drain + requestAppClose;不做「自动补新
      // tab」(shell 启动即退会变成无限 spawn 死循环)。
      if (isLastPaneOfLastTab(paneId)) {
        void confirmAndCloseApp();
        return;
      }
      void confirmClosePane(found.tab, found.pane).then((ok) => {
        if (ok) void closePane(paneId);
      });
    };
    setCloseOnEofHook(fn);
    return () => {
      setCloseOnEofHook(null);
    };
  }, [closePane]);

  // (round-114: selectTab was originally defined here; moved earlier
  // in the hook so closeTab's `[selectTab]` dep resolves without TDZ.)

  const reorderTabs = useCallback((fromIndex: number, toIndex: number): void => {
    const freshState = useStore.getState();
    const currentTabs = freshState.terminal.tabs;
    const next = Array.from(currentTabs);
    const [moved] = next.splice(fromIndex, 1);
    next.splice(toIndex, 0, moved);
    freshState.setTerminalTabs(next);
  }, []);

  return useMemo(
    () => {
      // round-114 REV-10: derived inside the factory so the result
      // is only re-computed when this factory re-runs (i.e. when
      // `tabs` or `activeTabId` change). Pre-fix this lived at the
      // hook body and produced a fresh ref on every render — the
      // returned object's identity changed each render even when
      // the underlying tabs array didn't, defeating the memo.
      const activeTab = tabs.find((t) => t.id === activeTabId);
      return {
        tabs,
        activeTabId,
        activeTab,
        // v31: active pane 同样 memo 内 derive。
        activePane: activeTab ? getActivePane(activeTab) : undefined,
        createTab,
        closeTab,
        closePane,
        splitPane,
        selectTab,
        reorderTabs,
        setActiveXtermRef,
      };
    },
    // round-114 (P1-4): deps only carry the values that legitimately
    // change the returned shape. Action callbacks above are wrapped
    // in `useCallback(..., [])` so their refs are stable; `activeTab`
    // is derived from `tabs` and changes iff `tabs` does, so listing
    // both would just double-invalidate the memo without benefit.
    [tabs, activeTabId, createTab, closeTab, closePane, splitPane, selectTab, reorderTabs],
  );
}
