// v31 / Task 7: tab 内 pane 的方向导航(DOM 几何法)。
//
// 为什么不从布局树(paneLayout)算:树里只有 0-1 分数坐标,而导航的
// 正确语义是「用户视觉上哪个 pane 在那个方向最近」——经过任意嵌套
// split + ratio 拖拽后,分数坐标的几何判断(尤其跨嵌套层级的「主轴
// 距离 + 垂直轴偏移」打分)容易跟真实渲染位置脱节。直接读渲染后的
// .pane-leaf[data-pane-id] 的 getBoundingClientRect,几何即真相。
//
// 只考虑**当前可见**的 leaf:round-76 mount-once 让所有 tab 的 pane
// 常驻 DOM,隐藏 tab 的容器是 display:none,其 leaf 的 rect 全 0
// (width/height === 0),直接排除,不参与候选。
//
// 打分:候选 = 中心点落在目标方向半平面内的 pane(中心点严格位于该
// 方向才算;共线/反向不算),score = 主轴距离 + 垂直轴偏移,取最小。
// 无候选(active pane 已在边缘 / 找不到 active leaf)返回 null。

export type PaneNavDirection = "left" | "right" | "up" | "down";

const PANE_LEAF_SELECTOR = ".pane-leaf[data-pane-id]";

export function findPaneInDirection(
  activePaneId: string,
  dir: PaneNavDirection,
): string | null {
  const leaves = Array.from(
    document.querySelectorAll<HTMLElement>(PANE_LEAF_SELECTOR),
  );
  const active = leaves.find(
    (el) => el.getAttribute("data-pane-id") === activePaneId,
  );
  if (!active) return null;
  const a = active.getBoundingClientRect();
  // active pane 自己不可见(隐藏 tab)时不导航。
  if (a.width === 0 || a.height === 0) return null;
  const acx = a.left + a.width / 2;
  const acy = a.top + a.height / 2;

  let bestId: string | null = null;
  let bestScore = Infinity;
  for (const el of leaves) {
    if (el === active) continue;
    const r = el.getBoundingClientRect();
    // 隐藏 tab 的 leaf:display:none → rect 全 0,排除。
    if (r.width === 0 || r.height === 0) continue;
    const dx = r.left + r.width / 2 - acx;
    const dy = r.top + r.height / 2 - acy;
    let main: number;
    let cross: number;
    if (dir === "left") {
      if (dx >= 0) continue;
      main = -dx;
      cross = Math.abs(dy);
    } else if (dir === "right") {
      if (dx <= 0) continue;
      main = dx;
      cross = Math.abs(dy);
    } else if (dir === "up") {
      if (dy >= 0) continue;
      main = -dy;
      cross = Math.abs(dx);
    } else {
      if (dy <= 0) continue;
      main = dy;
      cross = Math.abs(dx);
    }
    const score = main + cross;
    if (score < bestScore) {
      bestScore = score;
      bestId = el.getAttribute("data-pane-id");
    }
  }
  return bestId;
}
