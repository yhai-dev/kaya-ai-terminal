// src/lib/imageVisibility.ts
//
// 2026-11-12(Task 7,内存泄漏修复):图片「可视才挂 <img>/decode」门控。
// fix round 1(独立审核改判):**双向**门控 —— 每图恒定一个 observer,
// enter 挂全质量 <img>,exit 卸载 <img> 恢复同尺寸轻量占位。
//
// 为什么必须双向:32 MiB 源预算(dataURL)约束不了 RGBA 解码膨胀 —
// 100 张 1568×1568 各约 300KiB 可在源预算内,但全部「看过一遍」后
// 解码内存接近 0.98GiB。单向「首次相交挂上永不卸」让解码集随浏览历史
// 无限增长;双向卸载让解码内存有界于当前可视集,反复滚动不累积。
//
// 口径(brief「Visible rendering, no objectURL/virtualized list」):
// - 不用 objectURL / Blob 新真相源,不远程拉图;data: 白名单语义与既有
//   Rust / 前端图片守卫全部不变。
// - observer 生命周期 = 元素观察期(组件挂载期),**恒定一个**:enter /
//   exit 双向回调,反复进出不增加 observer/节点。
// - 无 IntersectionObserver 的环境(旧 WebView / jsdom)= 确定性测试
//   兜底:回调一次 visible=true,不创建 observer,dispose no-op —— 既有
//   MessageItem 缩略图用例语义不变。
// - dispose 恰好 disconnect 一次(幂等);dispose 后迟到的 IO 事件静默
//   丢弃。无提前 revocation(没有 objectURL 可 revoke)。
// - activeObservers 是纯内存账目计数,供测试断言「挂载中每图一个、
//   unmount 归零」;「不累积」的断言是计数恒定,不是必须归零。
//   不参与任何运行时决策。

/** 当前存活的图片 visibility observer 计数(仅测试断言用)。 */
let activeObservers = 0;

/** 测试断言入口:存活 observer 数。 */
export function imageObserverCountForTests(): number {
  return activeObservers;
}

/**
 * 测试专用:把存活计数归零。
 * 用途:用例异常退出(断言失败 / 抛错)时组件不会 unmount,也就不会
 * dispose,计数会跨用例泄漏 —— 在 afterEach 里兜底清零,保证每条例例
 * 从同一基线开始。不参与任何生产语义。
 */
export function __resetImageObserverCountForTests(): void {
  activeObservers = 0;
}

/** 观察 el 的可见性(双向):
 *  - enter(首次及每次相交)→ onVisibility(true);
 *  - exit(离开可视区)→ onVisibility(false);
 *  - 回调不携带自断开语义 —— observer 存活到 dispose。
 *  返回 dispose 函数:恰好 disconnect 一次(幂等);dispose 后迟到的
 *  IO 事件静默丢弃。无 IntersectionObserver 的环境按立即可见处理
 *  (回调一次 true,不创建 observer)。 */
export function observeImageVisibility(
  el: Element,
  onVisibility: (visible: boolean) => void,
): () => void {
  if (typeof IntersectionObserver === "undefined") {
    onVisibility(true);
    return () => {};
  }
  let disposed = false;
  const io = new IntersectionObserver((entries) => {
    if (disposed) return;
    const last = entries[entries.length - 1];
    if (!last) return;
    onVisibility(last.isIntersecting);
  }, { rootMargin: "200px" });
  activeObservers++;
  io.observe(el);
  return () => {
    if (disposed) return;
    disposed = true;
    activeObservers--;
    io.disconnect();
  };
}
