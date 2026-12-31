import {
  discardScrollbackReplay,
  prepareScrollbackReplay,
} from "./tauri";

export interface PreparedHistory {
  replayId: string | null;
  degraded: boolean;
}

const HISTORY_PREPARE_TIMEOUT_MS = 15_000;
let historyPrepareTimeoutMs = HISTORY_PREPARE_TIMEOUT_MS;

/** Test-only: shorten the independent preparation defense; omit to restore 15s. */
export function __setHistoryPrepareTimeoutForTests(ms?: number): void {
  historyPrepareTimeoutMs = ms ?? HISTORY_PREPARE_TIMEOUT_MS;
}

/**
 * 一次**进行中**的静态历史准备。
 *
 * D1-6D round 1(2026-11-11):历史准备与「真实 PTY 创建」**解耦** ——
 * 调用方先发起准备(不等它),PTY 立刻建;准备晚到时按「迟到 lease」处理。
 *
 * 关键语义:**lease 的可用性由顺序证明,不由超时决定**。Rust 侧
 * `prepare_scrollback_replay` 在收到命令时就把 per-tab 日志尾部拍成内存
 * 快照(响应在快照之后才发出);而新 PTY 会往**同一份**日志追加自己的
 * 输出。因此:
 *   - 调用方在**创建 PTY 之前**看到本准备已落定 → 快照早于新会话的
 *     首批输出 → lease 可用(静态回放不会与 early-live 重复);
 *   - 没落定 → 快照可能晚于新会话输出 → lease 里混进了新实例的输出,
 *     回放会让它出现两次 → 必须**丢弃**,不得写进新实例。
 *
 * 「落定」在这里是**顺序证据**,不是时间窗口:调用方不该为了「等它落定」
 * 而推迟建 PTY(round 2,review N1)。
 */
export interface HistoryPreparation {
  /** 是否已落定(lease 可用,或已降级)。 */
  readonly settled: boolean;
  /** 落定后的结果;未落定为 null。 */
  readonly result: PreparedHistory | null;
  /** 落定信号(未落定时一直 pending)。 */
  readonly whenSettled: Promise<void>;
  /**
   * 放弃本次准备:调用方**不会**使用 lease。
   * - 已落定 → 立刻丢弃 lease(否则 Rust 侧 replay 容量会泄漏);
   * - 未落定 → 标记放弃,迟到的 lease 到达时被丢弃。
   * 已落定且调用方**已经**用掉的 lease 不该走这条路径(调用方自己
   * discard,D1 的 finally 就是这么做的)。
   */
  abandon(): void;
}

/**
 * 发起静态历史准备(**不等待**)。
 *
 * - 迟到的 lease:调用方 `abandon()` 后,本模块在它到达时丢弃它
 *   (不泄漏 Rust 侧 replay 容量,也不写进任何实例)。
 * - 模块自带兜底上限(15s):超时后到达的 lease 同样被丢弃,结果降级为
 *   「无历史回放」。
 * - 调用方**不得**为了「等它落定」而推迟创建 PTY:可用性靠「在
 *   createShellSession 之前已落定」这个顺序证据来证明(round 2)。
 */
export function beginHistoryPreparation(tabId: string): HistoryPreparation {
  let abandoned = false;
  let settled = false;
  let result: PreparedHistory | null = null;
  let resolveSettled!: () => void;
  const whenSettled = new Promise<void>((resolve) => {
    resolveSettled = resolve;
  });
  // 模块兜底:超时后到达的 lease 不得再被使用。
  const timer = setTimeout(() => {
    abandoned = true;
  }, historyPrepareTimeoutMs);
  void prepareScrollbackReplay(tabId)
    .catch(() => null)
    .then((prepared) => {
      clearTimeout(timer);
      const replayId = prepared?.replay_id ?? null;
      if (abandoned) {
        // 迟到 lease:丢弃(不污染新实例、不泄漏 replay 容量)。
        if (replayId) void discardScrollbackReplay(replayId).catch(() => {});
        settled = true;
        result = { replayId: null, degraded: true };
      } else {
        settled = true;
        // 与 pre-fix 同形:prepare 成功但**没有**历史文件(replay_id 为
        // null)不是「降级」,只是没有静态历史可回放;只有 prepare 失败
        // 才算降级。
        result = {
          replayId,
          degraded: prepared ? prepared.truncated === true : true,
        };
      }
      resolveSettled();
    });
  return {
    get settled() {
      return settled;
    },
    get result() {
      return result;
    },
    whenSettled,
    abandon() {
      abandoned = true;
      // 已落定且带 lease:调用方放弃 → 立刻丢弃(否则 Rust 侧 replay 容量
      // 会泄漏;调用方若已用掉这条路径不该被走到)。
      if (settled && result?.replayId) {
        const orphan = result.replayId;
        result = { replayId: null, degraded: true };
        void discardScrollbackReplay(orphan).catch(() => {});
      }
    },
  };
}
