/**
 * paneLayout.ts — iTerm2 风格 tab 内分屏的布局二叉树纯函数。
 *
 * 布局模型：二叉树，leaf 节点持有一个 paneId，split 节点持有方向（row=左右分
 * /col=上下分）、ratio（first 子树占比，clamp 到 [0.1, 0.9]）和两棵子树。
 *
 * 约定：
 * - 所有函数不可变更新：未触碰的子树保持原引用（Terminal 的 React.memo /
 *   React key 稳定性依赖这一点），调用方必须保留旧树引用才能享受 memo。
 * - `removeLeaf` 返回 null 表示整棵树被删空（单子叶树删掉唯一 leaf）。
 * - `siblingLeafId` 用于 closePane 时选新的 active pane：必须在 removeLeaf
 *   之前的原树上调用。
 *
 * Spec: docs/superpowers/specs/2026-08-11-terminal-panes-design.md §5
 */
export type PaneLayoutNode =
  | { kind: "leaf"; paneId: string }
  | { kind: "split"; id: string; dir: "row" | "col"; ratio: number; first: PaneLayoutNode; second: PaneLayoutNode };

/** 整棵树最左/最上的那个 leaf 的 paneId。 */
export function firstLeafId(node: PaneLayoutNode): string {
  return node.kind === "leaf" ? node.paneId : firstLeafId(node.first);
}

/** 先序（左→右 / 上→下）列出全部 leaf 的 paneId。 */
export function leafIds(node: PaneLayoutNode): string[] {
  return node.kind === "leaf" ? [node.paneId] : [...leafIds(node.first), ...leafIds(node.second)];
}

/** 树中是否存在指定 paneId 的 leaf。 */
export function containsLeaf(node: PaneLayoutNode, paneId: string): boolean {
  return node.kind === "leaf" ? node.paneId === paneId
    : containsLeaf(node.first, paneId) || containsLeaf(node.second, paneId);
}

/** 把目标 leaf 替换为 split 节点：原 pane 在 first，新 pane 在 second，ratio=0.5。
 *  找不到目标时原样返回（同引用）。 */
export function splitLeaf(
  node: PaneLayoutNode,
  paneId: string,
  dir: "row" | "col",
  newPaneId: string,
  newSplitId: string,
): PaneLayoutNode {
  if (node.kind === "leaf") {
    if (node.paneId !== paneId) return node;
    return { kind: "split", id: newSplitId, dir, ratio: 0.5,
      first: { kind: "leaf", paneId }, second: { kind: "leaf", paneId: newPaneId } };
  }
  const first = splitLeaf(node.first, paneId, dir, newPaneId, newSplitId);
  if (first !== node.first) return { ...node, first };
  const second = splitLeaf(node.second, paneId, dir, newPaneId, newSplitId);
  return second !== node.second ? { ...node, second } : node;
}

/** 删除指定 leaf；父 split 被另一侧子树整体顶替；删空返回 null。
 *  找不到目标时原样返回（同引用，未触碰子树引用不变）。 */
export function removeLeaf(node: PaneLayoutNode, paneId: string): PaneLayoutNode | null {
  if (node.kind === "leaf") return node.paneId === paneId ? null : node;
  const first = removeLeaf(node.first, paneId);
  if (first !== node.first) return first === null ? node.second : { ...node, first };
  const second = removeLeaf(node.second, paneId);
  if (second !== node.second) return second === null ? node.first : { ...node, second };
  return node;
}

/** 设置 split 节点的 ratio（clamp 到 [0.1, 0.9]）；找不到 splitId 原样返回（同引用）。 */
export function setSplitRatio(node: PaneLayoutNode, splitId: string, ratio: number): PaneLayoutNode {
  if (node.kind === "leaf") return node;
  const clamped = Math.max(0.1, Math.min(0.9, ratio));
  if (node.id === splitId) {
    // v31 / Task 5: 同值短路 —— 分隔条拖拽的高频 pointermove 回调会反复
    // 打到同一个 ratio（像素级移动常落在同一 clamp 结果上）。同引用返回让
    // store.setSplitRatioAction 的引用相等检查跳过 set,避免多余 re-render
    // / persist。
    if (clamped === node.ratio) return node;
    return { ...node, ratio: clamped };
  }
  const first = setSplitRatio(node.first, splitId, ratio);
  if (first !== node.first) return { ...node, first };
  const second = setSplitRatio(node.second, splitId, ratio);
  return second !== node.second ? { ...node, second } : node;
}

/** 关闭 pane 后的新 active 候选：优先目标 leaf 同父 split 的另一侧子树首叶，
 *  否则整树首叶；树中不含目标 paneId（或单子叶树）时返回 null。
 *  注意：要在 removeLeaf 之前的原树上调用。 */
export function siblingLeafId(node: PaneLayoutNode, paneId: string): string | null {
  // 递归带“祖先兄弟”语义：在目标 leaf 的父 split 处取另一侧子树首叶。
  function walk(n: PaneLayoutNode): { found: boolean; sibling: string | null } {
    if (n.kind === "leaf") return { found: n.paneId === paneId, sibling: null };
    const l = walk(n.first);
    if (l.found) return { found: true, sibling: l.sibling ?? firstLeafId(n.second) };
    const r = walk(n.second);
    if (r.found) return { found: true, sibling: r.sibling ?? firstLeafId(n.first) };
    return { found: false, sibling: null };
  }
  if (!containsLeaf(node, paneId)) return null;
  const res = walk(node);
  return res.sibling;
}

/** 容器分数坐标矩形（0-1,相对 PaneTreeView 根容器）。 */
export interface PaneRect {
  left: number;
  top: number;
  width: number;
  height: number;
}

/** 一个 split 节点的分隔条信息（扁平化渲染用）。 */
export interface PaneDividerInfo {
  splitId: string;
  dir: "row" | "col";
  /** split 节点的区域（容器分数坐标）。拖拽 pointermove 时把指针位置
   *  换算回 ratio:row → (fx - region.left) / region.width;
   *  col → (fy - region.top) / region.height。 */
  region: PaneRect;
  /** 分隔条中心线位置:row → left 分数;col → top 分数。 */
  offset: number;
}

export interface PaneLayoutRects {
  /** paneId → 容器分数坐标矩形,先序（左→右 / 上→下）。 */
  leaves: Map<string, PaneRect>;
  /** 每个 split 节点一条,先序。 */
  dividers: PaneDividerInfo[];
}

/**
 * v31 / Task 5 fix（评审 Important）：把布局树拍平成绝对定位几何。
 *
 * PaneTreeView 不再渲染嵌套 flex 容器,而是把所有 leaf 和分隔条渲染为
 * 同一 position:relative 根容器下的**平级**绝对定位元素,几何由本函数
 * 从 layout 树递归累乘算出（first 侧占 ratio,second 侧占 1-ratio）。
 *
 * 为什么拍平:嵌套 flex 结构下 splitLeaf（1→2 pane）/ removeLeaf
 * （2→1 pane）会改变已有 leaf 的父链组件类型（<Terminal> 直挂 vs
 * .pane-split-* 包裹）,React 必然 unmount/remount 已有 pane 的
 * Terminal → xterm 销毁重建（round-76 当年就是为了消灭这种 remount
 * 才把多 tab 改成 mount-once）。拍平后 split/close 只改各 leaf 的
 * style 百分比,React key=paneId + 同一父容器保证 DOM 节点实例不变。
 * 全部用百分比 → 容器 resize 由浏览器自己算,xterm 仍靠各自
 * ResizeObserver refit,无 JS 重算。
 */
export function computeLayoutRects(layout: PaneLayoutNode): PaneLayoutRects {
  const leaves = new Map<string, PaneRect>();
  const dividers: PaneDividerInfo[] = [];
  const walk = (node: PaneLayoutNode, rect: PaneRect): void => {
    if (node.kind === "leaf") {
      leaves.set(node.paneId, rect);
      return;
    }
    if (node.dir === "row") {
      const boundary = rect.left + rect.width * node.ratio;
      dividers.push({ splitId: node.id, dir: "row", region: rect, offset: boundary });
      walk(node.first, { left: rect.left, top: rect.top, width: rect.width * node.ratio, height: rect.height });
      walk(node.second, { left: boundary, top: rect.top, width: rect.width * (1 - node.ratio), height: rect.height });
    } else {
      const boundary = rect.top + rect.height * node.ratio;
      dividers.push({ splitId: node.id, dir: "col", region: rect, offset: boundary });
      walk(node.first, { left: rect.left, top: rect.top, width: rect.width, height: rect.height * node.ratio });
      walk(node.second, { left: rect.left, top: boundary, width: rect.width, height: rect.height * (1 - node.ratio) });
    }
  };
  walk(layout, { left: 0, top: 0, width: 1, height: 1 });
  return { leaves, dividers };
}
