// 「回合未真正起跑 → runAgent 自行复位 llmStreaming」的沿标记
// (2026-10-23 review round-8 阻塞 1)。
//
// 背景:controlGrants 的 deferred resume 以 llmStreaming true→false 沿为
// 「回合结束」信号。但 runAgent 在**回合尚未起跑**的失败路径上也会复位
// streaming(建会话失败 / 代际自检 / conv-busy 预检 / llm_chat 前置拒绝),
// 凭空造出一条沿 —— 那不是回合边界,不该驱动 deferred 补发;否则 ≥2 条
// 待办会互相点火,把 busy 重试预算在毫秒内烧光。
//
// round-7 曾用「补发尝试在飞期间全局抑制」实现,代价是**真实回合结束沿**
// 落在同一窗口里也会被吞(非 busy 登记无 TTL,可能永远等不到下一个沿),
// 且补发尝试 promise 不落定时抑制态永不解除(机制整体静默失效)。这里改成
// **按沿打标**:只有包在 withSelfInducedStreamingReset 里的那次 setState
// 可辨识,标记在同步通知窗口内有效(try/finally),不泄漏到后续沿,也不
// 需要 watchdog。
//
// 语义边界:打标的是「本回合自己造出来的沿」,与调用方是不是补发尝试无关
// —— 普通用户回合在起跑前失败同样不是回合结束。
// 精确恢复/holder降级的显示复位同样使用此闸：它只同步显示状态，
// 不能通过授权订阅启动host resume；真实chat_finished仍派发未标记的沿。

/** 当前 streaming 沿是否来自自检或只显示恢复，而非真实回合完成。
 *  同步窗口内的嵌套调用按层数还原,不引入跨时间的状态。 */
let marked = false;

/** 执行一次「self-induced」streaming 复位。标记只在同步通知窗口内为真 ——
 *  zustand 的 setState 同步回调所有订阅者,故订阅侧读到的就是本次沿。 */
export function withSelfInducedStreamingReset<T>(fn: () => T): T {
  const prev = marked;
  marked = true;
  try {
    return fn();
  } finally {
    marked = prev;
  }
}

export function isSelfInducedStreamingReset(): boolean {
  return marked;
}

/** 测试用:异常用例里标记可能被外部打断,显式清零(正常路径靠
 *  try/finally 自清)。 */
export function __resetStreamingResetMarkerForTests(): void {
  marked = false;
}
