// v31 / Task 5: tab 内分屏的布局树渲染器。
// v31 / Task 5 fix（评审 Important）:从「嵌套 flex 容器」改为
// 「扁平化绝对定位」——
//
//   <div className="pane-root">            ← position:relative 根容器
//     <div className="pane-leaf" …/>       ← 所有 pane 的平级兄弟,
//     <div className="pane-leaf" …/>         各用 left/top/width/height
//     <div className="pane-divider" …/>      百分比绝对定位
//     …
//   </div>
//
// 几何由 paneLayout.computeLayoutRects(tab.layout) 从布局树递归累乘
// (0-1 分数坐标)算出。
//
// 为什么拍平:嵌套 flex 结构下 splitLeaf(1→2 pane)/ removeLeaf(2→1)
// 会改变已有 leaf 的父链组件类型,React 必然 unmount/remount 已有 pane
// 的 Terminal → xterm 销毁重建,视觉闪烁 + scrollback 依赖磁盘 replay
// (round-76 的 mount-once 改造就是为了消灭这种 remount)。拍平后
// split/close 只改各 leaf 的 style 百分比;React key=paneId + 同一父
// 容器保证已存在 pane 的 DOM 节点保持同一实例,Terminal 不 remount。
//
// 分隔条拖拽照抄 App.tsx 的 chat/terminal 分隔条模式(pointerdown +
// setPointerCapture + pointermove/pointerup/pointercancel)。拖拽只调
// store.setSplitRatioAction 改 ratio → 百分比重算 → leaf 只更新 style;
// pane 对象引用不变 → Terminal memo 不重渲,xterm 由各自 ResizeObserver
// refit。全部用百分比 → 容器 resize 由浏览器自己算,无 JS 重算。

import { useEffect, useRef } from "react";
import type { PointerEvent as ReactPointerEvent, RefObject } from "react";
import { Terminal } from "./Terminal";
import { useStore } from "../lib/store";
import { computeLayoutRects } from "../lib/paneLayout";
import type { PaneDividerInfo } from "../lib/paneLayout";
import type { TerminalTab } from "../lib/store";

export interface PaneTreeViewProps {
  tab: TerminalTab;
  isActiveTab: boolean;
}

const pct = (n: number): string => `${n * 100}%`;

export function PaneTreeView({ tab, isActiveTab }: PaneTreeViewProps) {
  // v31 / Task 7: active pane 高亮接线 —— 仅当本 tab 是 active tab 且
  // 该 leaf 是 tab.activePaneId 时加 .pane-active(App.css 的
  // box-shadow inset 1px var(--accent) 钩子)。非 active tab 不高亮,
  // 避免隐藏 tab 恢复时残留误导性边框。
  const containerRef = useRef<HTMLDivElement>(null);
  const { leaves, dividers } = computeLayoutRects(tab.layout);
  return (
    <div className="pane-root" ref={containerRef}>
      {[...leaves].map(([paneId, rect]) => {
        const pane = tab.panes[paneId];
        // corrupt state（layout 引用了不存在的 paneId）时跳过该 leaf,
        // 不炸整棵树。
        if (!pane) return null;
        const isActivePane = isActiveTab && tab.activePaneId === paneId;
        return (
          <div
            key={paneId}
            className={isActivePane ? "pane-leaf pane-active" : "pane-leaf"}
            data-pane-id={paneId}
            style={{
              left: pct(rect.left),
              top: pct(rect.top),
              width: pct(rect.width),
              height: pct(rect.height),
            }}
          >
            <Terminal tabId={tab.id} pane={pane} />
          </div>
        );
      })}
      {dividers.map((d) => (
        <PaneDivider
          key={d.splitId}
          tabId={tab.id}
          divider={d}
          containerRef={containerRef}
        />
      ))}
    </div>
  );
}

function PaneDivider({
  tabId,
  divider,
  containerRef,
}: {
  tabId: string;
  divider: PaneDividerInfo;
  containerRef: RefObject<HTMLDivElement | null>;
}) {
  const draggingRef = useRef(false);
  // 本 divider 是否设置过 body 级 cursor/user-select(卸载兜底用)。
  const bodyStyledRef = useRef(false);

  // 卸载兜底:拖拽中若本 split 被消除(例如另一 pane EOF 触发关窗
  // 导致 PaneDivider 卸载),pointerup/pointercancel 不会到达,endDrag
  // 的还原会被跳过,body 样式残留(全 app 文本选择失效直到 reload)。
  useEffect(() => {
    return () => {
      if (bodyStyledRef.current) {
        document.body.style.cursor = "";
        document.body.style.userSelect = "";
      }
    };
  }, []);

  const onPointerDown = (e: ReactPointerEvent<HTMLDivElement>) => {
    // 只响应主键（鼠标左键 / 触控）。
    if (e.button !== 0) return;
    draggingRef.current = true;
    bodyStyledRef.current = true;
    // pointer capture 让 move/up 始终投递到分隔条本身,即使指针滑出
    // 4px 热区。jsdom 未实现 pointer capture,?. 兜底。
    e.currentTarget.setPointerCapture?.(e.pointerId);
    // Task 8: 拖拽期间全局 cursor/user-select(对照 App.tsx chat 分隔条)
    // —— pointer capture 后指针会滑出分隔条热区,body 级 cursor 保证
    // 全程显示 resize 光标;user-select:none 防止拖拽扫过终端文本触发
    // 选中。endDrag(pointerup/pointercancel)统一还原;拖拽中卸载由
    // 上面的 useEffect cleanup 兜底还原。
    document.body.style.cursor =
      divider.dir === "row" ? "col-resize" : "row-resize";
    document.body.style.userSelect = "none";
  };
  const onPointerMove = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (!draggingRef.current) return;
    const rect = containerRef.current?.getBoundingClientRect();
    if (!rect) return;
    // 指针位置 → 容器分数 → split 区域内比例。clamp [0.1, 0.9] 在
    // paneLayout.setSplitRatio 内做;同值短路让高频 move 不产生多余
    // store 更新。容器在拖动轴上尺寸为 0(隐藏/未布局)时放弃本次
    // move,避免除零。
    const { region } = divider;
    if (divider.dir === "row" && rect.width === 0) return;
    if (divider.dir === "col" && rect.height === 0) return;
    const ratio =
      divider.dir === "row"
        ? ((e.clientX - rect.left) / rect.width - region.left) / region.width
        : ((e.clientY - rect.top) / rect.height - region.top) / region.height;
    useStore.getState().setSplitRatioAction(tabId, divider.splitId, ratio);
  };
  const endDrag = (e: ReactPointerEvent<HTMLDivElement>) => {
    draggingRef.current = false;
    bodyStyledRef.current = false;
    e.currentTarget.releasePointerCapture?.(e.pointerId);
    document.body.style.cursor = "";
    document.body.style.userSelect = "";
  };

  // 中心线对齐 split 边界:4px 分隔条向 first 侧偏移 2px。
  const style =
    divider.dir === "row"
      ? {
          left: `calc(${pct(divider.offset)} - 2px)`,
          top: pct(divider.region.top),
          height: pct(divider.region.height),
        }
      : {
          top: `calc(${pct(divider.offset)} - 2px)`,
          left: pct(divider.region.left),
          width: pct(divider.region.width),
        };
  return (
    <div
      className={`pane-divider pane-divider--${divider.dir}`}
      style={style}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={endDrag}
      onPointerCancel={endDrag}
    />
  );
}
