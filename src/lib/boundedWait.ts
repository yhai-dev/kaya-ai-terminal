// D1 的「不可信异步等待」有界退化工具(2026-11-11,Task 6D)。
//
// 背景 WKWebView(窗口不在前台 / 被遮挡 / 机器睡眠)不派发
// requestAnimationFrame,document.fonts.ready 也可能永不 settle —— D1 若
// 裸 await,整条 attempt 永久 pending:30s 看门狗只释放本轮占位,PTY 永远
// 建不出来(真机证据:新 tab 可见但 session 未注册,app_log 记
// `d1-timeout released-visible`)。
//
// 本模块给每个不可信等待一个**有界**退化:预算内没等到 → 返回「没等到」
// 的事实,由调用方走**既有**的安全回退(而不是把失败伪装成成功,也不是
// 无限 pending)。迟到结果对调用方无副作用:Promise 只 settle 一次,
// 帧等待超时会 cancel 掉未送达的帧回调。

export interface BoundedResult<T> {
  /** true = 等待在预算内完成;false = 超时或被拒绝(调用方走退化路径)。 */
  settled: boolean;
  /** settled 为 true 时的值;超时为 undefined。 */
  value?: T;
}

/**
 * 有界等待一个 Promise。超时或拒绝都返回 `settled: false` —— 两者对
 * 调用方同义:拿不到值。迟到的 resolve/reject 不再改变结果。
 */
export function awaitBounded<T>(
  promise: PromiseLike<T>,
  timeoutMs: number,
): Promise<BoundedResult<T>> {
  return new Promise<BoundedResult<T>>((resolve) => {
    let done = false;
    const timer = setTimeout(() => {
      if (done) return;
      done = true;
      resolve({ settled: false });
    }, timeoutMs);
    Promise.resolve(promise).then(
      (value) => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        resolve({ settled: true, value });
      },
      () => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        // 拒绝与「永不 settle」同义:都拿不到值 → 调用方走退化路径。
        resolve({ settled: false });
      },
    );
  });
}

export interface FrameWaitResult {
  /** 预算内真正派发的帧数。 */
  delivered: number;
  /** 请求的帧是否全部在预算内送达。 */
  complete: boolean;
}

/**
 * 有界等待若干动画帧。预算内没等到全部帧 → `complete: false`,未送达的帧
 * 回调被 cancel(迟到的帧不得再触发任何副作用)。后台 WKWebView 永不派发
 * 帧时,这里在预算后返回,调用方据此走「尺寸不可信」的退化路径。
 */
export function waitAnimationFrames(
  requested: number,
  budgetMs: number,
): Promise<FrameWaitResult> {
  return new Promise<FrameWaitResult>((resolve) => {
    if (requested <= 0) {
      resolve({ delivered: 0, complete: true });
      return;
    }
    let delivered = 0;
    let settled = false;
    const pending = new Set<number>();
    let timer: ReturnType<typeof setTimeout> | null = null;
    const finish = (complete: boolean) => {
      if (settled) return;
      settled = true;
      if (timer !== null) clearTimeout(timer);
      for (const handle of pending) cancelAnimationFrame(handle);
      pending.clear();
      resolve({ delivered, complete });
    };
    const step = () => {
      if (settled) return;
      if (delivered >= requested) {
        finish(true);
        return;
      }
      // handle 用可变绑定:测试替身可能**同步**回调 rAF,此时 const 还在
      // TDZ(生产浏览器的 rAF 永远异步,但这不该成为隐含前提)。
      let handle = 0;
      const onFrame = () => {
        pending.delete(handle);
        delivered += 1;
        step();
      };
      handle = requestAnimationFrame(onFrame);
      if (!settled) pending.add(handle);
    };
    timer = setTimeout(() => finish(false), budgetMs);
    step();
  });
}
