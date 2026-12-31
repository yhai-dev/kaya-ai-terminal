// PaneTreeView — v31 / Task 5: 分屏布局渲染 + 分隔条拖拽。
// v31 / Task 5 fix（评审 Important）:扁平化绝对定位。
//
// 结构契约：
//   - 所有 .pane-leaf 是 .pane-root(position:relative)下的**平级**
//     兄弟,各用 left/top/width/height 百分比绝对定位(几何来自
//     paneLayout.computeLayoutRects 的递归累乘)
//   - 分隔条同样绝对定位、同为 .pane-root 平级子元素
//
// 核心不变量(本 fix 的验收标准):split(1→2、2→3)和 close(3→2、
// 2→1)前后,已存在 pane 的 DOM 节点保持**同一实例**(React
// key=paneId + 同一父容器保证),Terminal 不 remount —— round-76
// mount-once 语义延伸到 pane 级。
//
// 拖拽契约:pointerdown → pointermove 把指针位置换算成 split 区域内
// 比例 → store.setSplitRatioAction(tabId, splitId, ratio)(clamp
// [0.1,0.9] 在 paneLayout 内做)→ pointerup/pointercancel 结束。
// 未按下时的 move 不得改 ratio。

import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, fireEvent, cleanup } from "@testing-library/react";
import { PaneTreeView } from "../PaneTreeView";
import { useStore } from "../../lib/store";
import type { TerminalPane, TerminalTab } from "../../lib/store";
import type { PaneLayoutNode } from "../../lib/paneLayout";
import { splitLeaf, removeLeaf } from "../../lib/paneLayout";

// Terminal 重组件 stub —— 只留 data-testid 供断言。
vi.mock("../Terminal", () => ({
  Terminal: ({ pane }: { tabId?: string; pane?: TerminalPane }) => (
    <div data-testid={`terminal-${pane?.id ?? ""}`} />
  ),
}));

beforeEach(() => {
  cleanup();
  useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
});

function makePane(id: string): TerminalPane {
  return {
    id,
    sessionId: `sess_${id}`,
    title: "shell",
    cwd: "/tmp",
    hasForeground: false,
    status: "alive",
    createdAt: 1,
  };
}

function makeTab(layout: PaneLayoutNode, paneIds: string[]): TerminalTab {
  return {
    id: "tab1",
    layout,
    panes: Object.fromEntries(paneIds.map((id) => [id, makePane(id)])),
    activePaneId: paneIds[0]!,
    createdAt: 1,
  };
}

/** 3-pane 树：row split(s1, 0.25) [ p1 | col split(s2, 0.6) [ p2 / p3 ] ] */
function threePaneLayout(): PaneLayoutNode {
  return {
    kind: "split",
    id: "s1",
    dir: "row",
    ratio: 0.25,
    first: { kind: "leaf", paneId: "p1" },
    second: {
      kind: "split",
      id: "s2",
      dir: "col",
      ratio: 0.6,
      first: { kind: "leaf", paneId: "p2" },
      second: { kind: "leaf", paneId: "p3" },
    },
  };
}

function mockRect(el: Element, rect: Partial<DOMRect>) {
  vi.spyOn(el, "getBoundingClientRect").mockReturnValue({
    left: 0,
    top: 0,
    right: 0,
    bottom: 0,
    width: 0,
    height: 0,
    x: 0,
    y: 0,
    toJSON: () => ({}),
    ...rect,
  } as DOMRect);
}

describe("PaneTreeView — 扁平化绝对定位渲染", () => {
  it("所有 pane-leaf 是 .pane-root 的平级子元素,data-pane-id 先序", () => {
    const { container } = render(
      <PaneTreeView tab={makeTab(threePaneLayout(), ["p1", "p2", "p3"])} isActiveTab />,
    );
    const root = container.querySelector(".pane-root");
    expect(root).not.toBeNull();
    // 3 leaf + 2 divider,全部直挂 .pane-root(无嵌套 split 容器)
    expect(root!.children.length).toBe(5);
    const leaves = container.querySelectorAll(".pane-root > .pane-leaf");
    expect(leaves.length).toBe(3);
    expect(
      Array.from(leaves).map((el) => el.getAttribute("data-pane-id")),
    ).toEqual(["p1", "p2", "p3"]);
    expect(container.querySelectorAll(".pane-root > .pane-divider").length).toBe(2);
    // 每个 leaf 里挂了一个 <Terminal>
    expect(
      container.querySelector('.pane-leaf[data-pane-id="p1"] [data-testid="terminal-p1"]'),
    ).not.toBeNull();
  });

  it("leaf 几何 = 祖先链 ratio 累乘的百分比(嵌套树)", () => {
    const { container } = render(
      <PaneTreeView tab={makeTab(threePaneLayout(), ["p1", "p2", "p3"])} isActiveTab />,
    );
    const leaf = (id: string) =>
      container.querySelector(`.pane-leaf[data-pane-id="${id}"]`) as HTMLElement;
    // p1 = s1 first 侧:左 0,宽 25%
    expect(leaf("p1").style.left).toBe("0%");
    expect(leaf("p1").style.top).toBe("0%");
    expect(leaf("p1").style.width).toBe("25%");
    expect(leaf("p1").style.height).toBe("100%");
    // p2 = s1 second × s2 first:left 25%,宽 75%,高 60%
    expect(leaf("p2").style.left).toBe("25%");
    expect(leaf("p2").style.width).toBe("75%");
    expect(leaf("p2").style.top).toBe("0%");
    expect(leaf("p2").style.height).toBe("60%");
    // p3 = s1 second × s2 second:top 60%,高 40%
    const p3 = leaf("p3");
    expect(p3.style.left).toBe("25%");
    expect(parseFloat(p3.style.top)).toBeCloseTo(60);
    expect(parseFloat(p3.style.height)).toBeCloseTo(40);
  });

  it("单 pane:leaf 100% 满铺,无分隔条", () => {
    const { container } = render(
      <PaneTreeView
        tab={makeTab({ kind: "leaf", paneId: "p1" }, ["p1"])}
        isActiveTab
      />,
    );
    const leaf = container.querySelector(".pane-leaf") as HTMLElement;
    expect(leaf.style.left).toBe("0%");
    expect(leaf.style.top).toBe("0%");
    expect(leaf.style.width).toBe("100%");
    expect(leaf.style.height).toBe("100%");
    expect(container.querySelectorAll(".pane-divider").length).toBe(0);
  });

  it("layout 引用不存在的 paneId 时跳过该 leaf,不炸整棵树", () => {
    const { container } = render(
      <PaneTreeView tab={makeTab(threePaneLayout(), ["p1", "p2"])} isActiveTab />,
    );
    expect(container.querySelectorAll(".pane-leaf").length).toBe(2);
  });
});

describe("PaneTreeView — split/close 不 remount 已有 pane(核心不变量)", () => {
  it("split 2→3(在 p2 上嵌套拆):p1/p2 的 DOM 节点实例不变", () => {
    const two: PaneLayoutNode = {
      kind: "split",
      id: "s1",
      dir: "row",
      ratio: 0.5,
      first: { kind: "leaf", paneId: "p1" },
      second: { kind: "leaf", paneId: "p2" },
    };
    const { container, rerender } = render(
      <PaneTreeView tab={makeTab(two, ["p1", "p2"])} isActiveTab />,
    );
    const p1Before = container.querySelector('[data-pane-id="p1"]');
    const p2Before = container.querySelector('[data-pane-id="p2"]');

    // 在 p2 上竖拆 → p2/p3 上下排列(嵌套 col split)
    const three = splitLeaf(two, "p2", "col", "p3", "s2");
    rerender(
      <PaneTreeView tab={makeTab(three, ["p1", "p2", "p3"])} isActiveTab />,
    );

    expect(container.querySelector('[data-pane-id="p1"]')).toBe(p1Before);
    expect(container.querySelector('[data-pane-id="p2"]')).toBe(p2Before);
    // p2 的 style 变了(高度收缩),但节点是同一个
    expect(
      parseFloat((p2Before as HTMLElement).style.height),
    ).toBeCloseTo(50);
    expect(container.querySelector('[data-pane-id="p3"]')).not.toBeNull();
  });

  it("close 3→2→1:剩余 pane 的 DOM 节点实例不变", () => {
    const three = threePaneLayout();
    const { container, rerender } = render(
      <PaneTreeView tab={makeTab(three, ["p1", "p2", "p3"])} isActiveTab />,
    );
    const p1Before = container.querySelector('[data-pane-id="p1"]');
    const p2Before = container.querySelector('[data-pane-id="p2"]');

    // 关 p3:s2 被 p2 顶替(3→2)
    const two = removeLeaf(three, "p3")!;
    rerender(<PaneTreeView tab={makeTab(two, ["p1", "p2"])} isActiveTab />);
    expect(container.querySelector('[data-pane-id="p1"]')).toBe(p1Before);
    expect(container.querySelector('[data-pane-id="p2"]')).toBe(p2Before);
    expect(container.querySelector('[data-pane-id="p3"]')).toBeNull();

    // 关 p2:s1 被 p1 顶替(2→1,回到单子叶)
    const one = removeLeaf(two, "p2")!;
    rerender(<PaneTreeView tab={makeTab(one, ["p1"])} isActiveTab />);
    expect(container.querySelector('[data-pane-id="p1"]')).toBe(p1Before);
    expect(container.querySelectorAll(".pane-leaf").length).toBe(1);
    expect(container.querySelectorAll(".pane-divider").length).toBe(0);
  });
});

describe("PaneTreeView — 分隔条拖拽", () => {
  function seedAndRender() {
    const tab = makeTab(threePaneLayout(), ["p1", "p2", "p3"]);
    useStore.setState({ terminal: { tabs: [tab], activeTabId: "tab1" } });
    const utils = render(<PaneTreeView tab={tab} isActiveTab />);
    const root = utils.container.querySelector(".pane-root") as HTMLElement;
    return { ...utils, root };
  }

  it("row split: pointerdown→move→up 把 ratio 写进 store", () => {
    const { container, root } = seedAndRender();
    mockRect(root, { left: 0, width: 1000 });
    // s1 的分隔条:dir row,region = 整个容器
    const divider = container.querySelector(".pane-divider--row") as HTMLElement;

    fireEvent.pointerDown(divider, { button: 0, pointerId: 1, clientX: 250 });
    fireEvent.pointerMove(divider, { pointerId: 1, clientX: 700 });
    fireEvent.pointerUp(divider, { pointerId: 1 });

    const layout = useStore.getState().terminal.tabs[0]!.layout;
    expect(layout.kind).toBe("split");
    if (layout.kind === "split") {
      expect(layout.id).toBe("s1");
      expect(layout.ratio).toBeCloseTo(0.7);
    }
  });

  it("col split(嵌套):按 split 区域换算比例,不是整容器", () => {
    const { container, root } = seedAndRender();
    mockRect(root, { top: 100, height: 400 });
    const divider = container.querySelector(".pane-divider--col") as HTMLElement;

    fireEvent.pointerDown(divider, { button: 0, pointerId: 1, clientY: 160 });
    // s2 region top=0 height=1(纵向满);fy=(200-100)/400=0.25 → ratio 0.25
    fireEvent.pointerMove(divider, { pointerId: 1, clientY: 200 });
    fireEvent.pointerUp(divider, { pointerId: 1 });

    const layout = useStore.getState().terminal.tabs[0]!.layout;
    if (layout.kind === "split" && layout.second.kind === "split") {
      expect(layout.second.ratio).toBeCloseTo(0.25);
    } else {
      throw new Error("expected nested col split");
    }
  });

  it("未按下时的 pointermove 不改 ratio", () => {
    const { container, root } = seedAndRender();
    mockRect(root, { left: 0, width: 1000 });
    const divider = container.querySelector(".pane-divider--row") as HTMLElement;

    fireEvent.pointerMove(divider, { pointerId: 1, clientX: 700 });
    const layout = useStore.getState().terminal.tabs[0]!.layout;
    if (layout.kind === "split") expect(layout.ratio).toBe(0.25);
  });

  it("pointercancel 结束拖拽(之后 move 不再改 ratio)", () => {
    const { container, root } = seedAndRender();
    mockRect(root, { left: 0, width: 1000 });
    const divider = container.querySelector(".pane-divider--row") as HTMLElement;

    fireEvent.pointerDown(divider, { button: 0, pointerId: 1, clientX: 250 });
    fireEvent.pointerCancel(divider, { pointerId: 1 });
    fireEvent.pointerMove(divider, { pointerId: 1, clientX: 700 });
    const layout = useStore.getState().terminal.tabs[0]!.layout;
    if (layout.kind === "split") expect(layout.ratio).toBe(0.25);
  });

  it("拖出边界被 clamp 到 [0.1, 0.9]", () => {
    const { container, root } = seedAndRender();
    mockRect(root, { left: 0, width: 1000 });
    const divider = container.querySelector(".pane-divider--row") as HTMLElement;

    fireEvent.pointerDown(divider, { button: 0, pointerId: 1, clientX: 250 });
    fireEvent.pointerMove(divider, { pointerId: 1, clientX: 990 });
    fireEvent.pointerUp(divider, { pointerId: 1 });
    const layout = useStore.getState().terminal.tabs[0]!.layout;
    if (layout.kind === "split") expect(layout.ratio).toBe(0.9);
  });

  it("非主键 pointerdown 不启动拖拽", () => {
    // line 113 `if (e.button !== 0) return` true 分支。
    const { container } = seedAndRender();
    const divider = container.querySelector(".pane-divider--row") as HTMLElement;
    fireEvent.pointerDown(divider, { button: 1, pointerId: 1, clientX: 250 });
    fireEvent.pointerMove(divider, { pointerId: 1, clientX: 700 });
    const layout = useStore.getState().terminal.tabs[0]!.layout;
    if (layout.kind === "split") expect(layout.ratio).toBe(0.25);
  });

  it("容器无 bounding rect 时 pointermove 放弃本次(不除零)", () => {
    // line 131 `if (!rect) return` true 分支:getBoundingClientRect 返回 null。
    const { container, root } = seedAndRender();
    vi.spyOn(root, "getBoundingClientRect").mockReturnValue(
      null as unknown as DOMRect,
    );
    const divider = container.querySelector(".pane-divider--row") as HTMLElement;
    fireEvent.pointerDown(divider, { button: 0, pointerId: 1, clientX: 250 });
    fireEvent.pointerMove(divider, { pointerId: 1, clientX: 700 });
    const layout = useStore.getState().terminal.tabs[0]!.layout;
    if (layout.kind === "split") expect(layout.ratio).toBe(0.25);
  });

  it("row split 容器宽度为 0 → pointermove 放弃(避免除零)", () => {
    // line 137 `if (divider.dir === "row" && rect.width === 0) return` true 分支。
    const { container, root } = seedAndRender();
    mockRect(root, { left: 0, width: 0 });
    const divider = container.querySelector(".pane-divider--row") as HTMLElement;
    fireEvent.pointerDown(divider, { button: 0, pointerId: 1, clientX: 250 });
    fireEvent.pointerMove(divider, { pointerId: 1, clientX: 700 });
    const layout = useStore.getState().terminal.tabs[0]!.layout;
    if (layout.kind === "split") expect(layout.ratio).toBe(0.25);
  });

  it("col split 容器高度为 0 → pointermove 放弃(避免除零)", () => {
    // line 138 `if (divider.dir === "col" && rect.height === 0) return` true 分支。
    const { container, root } = seedAndRender();
    mockRect(root, { top: 0, height: 0 });
    const divider = container.querySelector(".pane-divider--col") as HTMLElement;
    fireEvent.pointerDown(divider, { button: 0, pointerId: 1, clientY: 160 });
    fireEvent.pointerMove(divider, { pointerId: 1, clientY: 200 });
    const layout = useStore.getState().terminal.tabs[0]!.layout;
    if (layout.kind === "split" && layout.second.kind === "split") {
      expect(layout.second.ratio).toBe(0.6);
    } else {
      throw new Error("expected nested col split");
    }
  });

  it("拖拽中卸载 → cleanup 还原 body cursor/user-select", () => {
    // line 104 `if (bodyStyledRef.current)` true 分支:bodyStyledRef 在
    // pointerdown 后为 true,卸载时 cleanup 必须还原 body 样式。
    const { container, root, unmount } = seedAndRender();
    mockRect(root, { left: 0, width: 1000 });
    const divider = container.querySelector(".pane-divider--row") as HTMLElement;
    fireEvent.pointerDown(divider, { button: 0, pointerId: 1, clientX: 250 });
    expect(document.body.style.cursor).toBe("col-resize");
    expect(document.body.style.userSelect).toBe("none");
    unmount();
    expect(document.body.style.cursor).toBe("");
    expect(document.body.style.userSelect).toBe("");
  });
});

describe("PaneTreeView — active pane 高亮(v31 / Task 7)", () => {
  const twoPaneLayout = (): PaneLayoutNode => ({
    kind: "split",
    id: "s1",
    dir: "row",
    ratio: 0.5,
    first: { kind: "leaf", paneId: "p1" },
    second: { kind: "leaf", paneId: "p2" },
  });

  it("isActiveTab 时 activePaneId 的 leaf 加 .pane-active,其余不加", () => {
    const tab = { ...makeTab(twoPaneLayout(), ["p1", "p2"]), activePaneId: "p2" };
    const { container } = render(<PaneTreeView tab={tab} isActiveTab />);
    const p1 = container.querySelector('.pane-leaf[data-pane-id="p1"]')!;
    const p2 = container.querySelector('.pane-leaf[data-pane-id="p2"]')!;
    expect(p1.classList.contains("pane-active")).toBe(false);
    expect(p2.classList.contains("pane-active")).toBe(true);
  });

  it("非 active tab 不给任何 leaf 加 .pane-active", () => {
    const tab = { ...makeTab(twoPaneLayout(), ["p1", "p2"]), activePaneId: "p2" };
    const { container } = render(<PaneTreeView tab={tab} isActiveTab={false} />);
    expect(container.querySelectorAll(".pane-leaf.pane-active").length).toBe(0);
  });

  it("activePaneId 变化后高亮跟随(rerender)", () => {
    const tab = makeTab(twoPaneLayout(), ["p1", "p2"]); // activePaneId = p1
    const { container, rerender } = render(
      <PaneTreeView tab={tab} isActiveTab />,
    );
    expect(
      container
        .querySelector('.pane-leaf[data-pane-id="p1"]')!
        .classList.contains("pane-active"),
    ).toBe(true);
    rerender(
      <PaneTreeView tab={{ ...tab, activePaneId: "p2" }} isActiveTab />,
    );
    expect(
      container
        .querySelector('.pane-leaf[data-pane-id="p1"]')!
        .classList.contains("pane-active"),
    ).toBe(false);
    expect(
      container
        .querySelector('.pane-leaf[data-pane-id="p2"]')!
        .classList.contains("pane-active"),
    ).toBe(true);
  });
});
