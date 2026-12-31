// v31 / Task 7: paneNav.findPaneInDirection —— DOM 几何法方向导航。
//
// jsdom 不做布局,getBoundingClientRect 默认全 0;测试按项目既有做法
// (TabStrip.test.tsx / PaneTreeView.test.tsx)逐元素 stub rect。
// 隐藏 tab 的 leaf 用「全 0 rect」模拟 display:none(与实现里的
// 可见性判定一致:width/height === 0 即不可见)。

import { describe, it, expect, beforeEach, afterEach } from "vitest";
import { findPaneInDirection } from "../paneNav";

interface Rect {
  left: number;
  top: number;
  width: number;
  height: number;
}

function plantLeaf(paneId: string, rect: Rect | null): HTMLElement {
  const el = document.createElement("div");
  el.className = "pane-leaf";
  el.setAttribute("data-pane-id", paneId);
  const r = rect ?? { left: 0, top: 0, width: 0, height: 0 };
  el.getBoundingClientRect = () =>
    ({
      ...r,
      right: r.left + r.width,
      bottom: r.top + r.height,
      x: r.left,
      y: r.top,
      toJSON: () => ({}),
    }) as DOMRect;
  document.body.appendChild(el);
  return el;
}

beforeEach(() => {
  document.body.innerHTML = "";
});

afterEach(() => {
  document.body.innerHTML = "";
});

describe("findPaneInDirection", () => {
  it("right:选主轴最近、垂直轴对齐的 pane", () => {
    plantLeaf("a", { left: 0, top: 0, width: 100, height: 100 });
    plantLeaf("b", { left: 200, top: 0, width: 100, height: 100 });
    plantLeaf("c", { left: 400, top: 0, width: 100, height: 100 });
    expect(findPaneInDirection("a", "right")).toBe("b");
    expect(findPaneInDirection("b", "right")).toBe("c");
  });

  it("left / up / down 对称生效", () => {
    plantLeaf("a", { left: 200, top: 200, width: 100, height: 100 });
    plantLeaf("l", { left: 0, top: 200, width: 100, height: 100 });
    plantLeaf("u", { left: 200, top: 0, width: 100, height: 100 });
    plantLeaf("d", { left: 200, top: 400, width: 100, height: 100 });
    expect(findPaneInDirection("a", "left")).toBe("l");
    expect(findPaneInDirection("a", "up")).toBe("u");
    expect(findPaneInDirection("a", "down")).toBe("d");
  });

  it("同方向多候选时:主轴距离 + 垂直轴偏移打分取最小", () => {
    // active 在左上(中心 50,50);b 正右方(中心 450,50):main 400
    // cross 0 → 400;c 右下方(中心 250,230):main 200 cross 180 →
    // 380 → c 赢。
    plantLeaf("a", { left: 0, top: 0, width: 100, height: 100 });
    plantLeaf("b", { left: 400, top: 0, width: 100, height: 100 });
    plantLeaf("c", { left: 200, top: 180, width: 100, height: 100 });
    expect(findPaneInDirection("a", "right")).toBe("c");
  });

  it("反向 / 共线的 pane 不是候选", () => {
    plantLeaf("a", { left: 0, top: 0, width: 100, height: 100 });
    plantLeaf("b", { left: 200, top: 0, width: 100, height: 100 });
    // b 在 a 右边;往左找没有候选 → null
    expect(findPaneInDirection("a", "left")).toBeNull();
    // 边缘:往右越界 → null
    expect(findPaneInDirection("b", "right")).toBeNull();
  });

  it("隐藏 tab 的 leaf(rect 全 0)不参与候选", () => {
    plantLeaf("a", { left: 0, top: 0, width: 100, height: 100 });
    // 隐藏 tab 的 pane(display:none → 全 0),若不排除会被误判为
    // 「左上方向」候选。
    plantLeaf("hidden", null);
    plantLeaf("b", { left: 200, top: 0, width: 100, height: 100 });
    expect(findPaneInDirection("a", "left")).toBeNull();
    expect(findPaneInDirection("a", "up")).toBeNull();
    expect(findPaneInDirection("a", "right")).toBe("b");
  });

  it("active pane 不可见(rect 全 0)时不导航", () => {
    plantLeaf("a", null);
    plantLeaf("b", { left: 200, top: 0, width: 100, height: 100 });
    expect(findPaneInDirection("a", "right")).toBeNull();
  });

  it("activePaneId 不在 DOM 中返回 null", () => {
    plantLeaf("a", { left: 0, top: 0, width: 100, height: 100 });
    expect(findPaneInDirection("ghost", "right")).toBeNull();
  });

  it("单 pane(无兄弟)任何方向都返回 null", () => {
    plantLeaf("a", { left: 0, top: 0, width: 100, height: 100 });
    expect(findPaneInDirection("a", "right")).toBeNull();
    expect(findPaneInDirection("a", "down")).toBeNull();
  });
});
