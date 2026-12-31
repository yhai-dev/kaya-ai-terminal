import { describe, it, expect } from "vitest";
import {
  firstLeafId, leafIds, containsLeaf, splitLeaf, removeLeaf,
  setSplitRatio, siblingLeafId, computeLayoutRects,
  type PaneLayoutNode,
} from "../paneLayout";

const leaf = (paneId: string): PaneLayoutNode => ({ kind: "leaf", paneId });
const split = (id: string, dir: "row" | "col", first: PaneLayoutNode, second: PaneLayoutNode, ratio = 0.5): PaneLayoutNode =>
  ({ kind: "split", id, dir, ratio, first, second });

describe("paneLayout", () => {
  it("firstLeafId / leafIds 先序遍历", () => {
    const t = split("s1", "row", leaf("a"), split("s2", "col", leaf("b"), leaf("c")));
    expect(firstLeafId(t)).toBe("a");
    expect(leafIds(t)).toEqual(["a", "b", "c"]);
  });
  it("containsLeaf", () => {
    const t = split("s1", "row", leaf("a"), leaf("b"));
    expect(containsLeaf(t, "b")).toBe(true);
    expect(containsLeaf(t, "zzz")).toBe(false);
  });
  it("splitLeaf 把目标 leaf 换成 split（原 pane 在 first，ratio 0.5）", () => {
    const t = splitLeaf(leaf("a"), "a", "row", "b", "s1");
    expect(t).toEqual(split("s1", "row", leaf("a"), leaf("b")));
    // 嵌套：只替换目标 leaf，其余子树引用不变
    const t2 = split("s0", "col", leaf("x"), leaf("a"));
    const out = splitLeaf(t2, "a", "row", "b", "s1");
    expect(out).toEqual(split("s0", "col", leaf("x"), split("s1", "row", leaf("a"), leaf("b"))));
    expect((out as any).first).toBe((t2 as any).first); // 未动子树保持引用（render 优化依赖）
  });
  it("splitLeaf 找不到目标 → 原样返回（同引用）", () => {
    const t = leaf("a");
    expect(splitLeaf(t, "zzz", "row", "b", "s1")).toBe(t);
  });
  it("removeLeaf 收缩：父 split 被兄弟子树顶替", () => {
    const t = split("s1", "row", leaf("a"), split("s2", "col", leaf("b"), leaf("c")));
    expect(removeLeaf(t, "a")).toEqual(split("s2", "col", leaf("b"), leaf("c")));
    expect(removeLeaf(t, "c")).toEqual(split("s1", "row", leaf("a"), leaf("b")));
  });
  it("removeLeaf 删到空 → null；找不到 → 原样返回", () => {
    const t = leaf("a");
    expect(removeLeaf(t, "a")).toBeNull();
    expect(removeLeaf(t, "zzz")).toBe(t);
  });
  it("removeLeaf 在 split 节点内找不到目标 → 原样返回(同引用)", () => {
    // 两个子树都递归未命中 → line 63 `if (second !== node.second)` false
    // 分支,最终 line 64 return node(同引用)。
    const t = split("s1", "row", leaf("a"), split("s2", "col", leaf("b"), leaf("c")));
    expect(removeLeaf(t, "zzz")).toBe(t);
  });
  it("removeLeaf 目标在 first 子树且未删空 → 用新 first 重建父节点", () => {
    // 覆盖 line 61 三目 `first === null ? node.second : { ...node, first }`
    // 的 false 分支:first 子树删除后收缩成非 null 子树(而非整棵删空)。
    const t = split("s1", "row", split("s2", "col", leaf("a"), leaf("b")), leaf("c"));
    const out = removeLeaf(t, "a");
    expect(out).toEqual(split("s1", "row", leaf("b"), leaf("c")));
    // second 子树未动,保持引用。
    expect((out as any).second).toBe((t as any).second);
  });
  it("setSplitRatio clamp [0.1, 0.9]，找不到原样返回", () => {
    const t = split("s1", "row", leaf("a"), leaf("b"));
    expect((setSplitRatio(t, "s1", 0.7) as any).ratio).toBe(0.7);
    expect((setSplitRatio(t, "s1", 0.05) as any).ratio).toBe(0.1);
    expect((setSplitRatio(t, "s1", 0.95) as any).ratio).toBe(0.9);
    expect(setSplitRatio(t, "zzz", 0.7)).toBe(t);
  });
  it("setSplitRatio 同值短路：clamp 后等于当前 ratio → 同引用返回", () => {
    const t = split("s1", "row", leaf("a"), leaf("b")); // ratio = 0.5
    expect(setSplitRatio(t, "s1", 0.5)).toBe(t);
    // clamp 后与现值相同(0.5 下方 clamp 到 0.1;先造一个 0.1 的树)
    const t2 = split("s1", "row", leaf("a"), leaf("b"), 0.1);
    expect(setSplitRatio(t2, "s1", 0.05)).toBe(t2);
    // 嵌套场景:目标 split 同值,整棵树同引用返回
    const t3 = split("s1", "row", leaf("a"), split("s2", "col", leaf("b"), leaf("c")));
    expect(setSplitRatio(t3, "s2", 0.5)).toBe(t3);
  });
  it("siblingLeafId：优先同父兄弟子树首叶，否则整树首叶", () => {
    const t = split("s1", "row", leaf("a"), split("s2", "col", leaf("b"), leaf("c")));
    expect(siblingLeafId(t, "b")).toBe("c"); // 同父兄弟
    expect(siblingLeafId(t, "a")).toBe("b"); // 兄弟子树 firstLeaf
    expect(siblingLeafId(leaf("a"), "a")).toBeNull();
  });

  it("splitLeaf 目标在 first 子树：替换后返回新节点，second 子树引用不变", () => {
    // 递归进入 first 子树命中 → 走 `if (first !== node.first) return
    // { ...node, first }` 分支(此前只在 second 子树命中 / 直接 leaf 命中)。
    const t = split("s0", "col", leaf("a"), leaf("x"));
    const out = splitLeaf(t, "a", "row", "b", "s1");
    expect(out).toEqual(
      split("s0", "col", split("s1", "row", leaf("a"), leaf("b")), leaf("x")),
    );
    // 未触碰的 second 子树保持引用(memo / React key 稳定性依赖)。
    expect((out as any).second).toBe((t as any).second);
  });

  it("splitLeaf 在 split 节点内找不到目标 → 原样返回(同引用)", () => {
    // 两个子树都递归未命中 → line 53 的三目走 `: node` 兜底(同引用)。
    const t = split("s0", "row", leaf("a"), split("s2", "col", leaf("b"), leaf("c")));
    expect(splitLeaf(t, "zzz", "row", "d", "s3")).toBe(t);
  });

  it("setSplitRatio 目标在 first 子树：更新该子树，second 子树引用不变", () => {
    // 递归进入 first 子树命中 → line 80 `if (first !== node.first)` true 分支。
    const t = split("s0", "col", split("s1", "row", leaf("a"), leaf("b")), leaf("c"));
    const out = setSplitRatio(t, "s1", 0.8);
    expect((out as any).first.ratio).toBe(0.8);
    expect((out as any).second).toBe((t as any).second);
  });

  it("setSplitRatio 目标在 second 子树且 ratio 实际变化 → 用新 second 重建父节点", () => {
    // 覆盖 line 82 三目 `second !== node.second ? { ...node, second } : node`
    // 的 true 分支。注意 ratio 必须真的变化(0.5 → 0.8),否则 line 76
    // 同值短路会让 second 保持同引用,走不到这个分支。
    const t = split("s1", "row", leaf("a"), split("s2", "col", leaf("b"), leaf("c")));
    const out = setSplitRatio(t, "s2", 0.8);
    expect((out as any).second.ratio).toBe(0.8);
    expect((out as any).first).toBe((t as any).first);
  });

  it("siblingLeafId 树中不含目标 paneId → null", () => {
    // line 98 `if (!containsLeaf(node, paneId)) return null` true 分支。
    const t = split("s1", "row", leaf("a"), leaf("b"));
    expect(siblingLeafId(t, "zzz")).toBeNull();
  });

  it("siblingLeafId 目标在 second 子树、first 是 split → 递归走 r.found=false 兜底", () => {
    // 覆盖 walk 里 line 95 `if (r.found)` false 分支:目标在 second 子树,
    // 而 first 子树本身是 split(不含目标),walk 递归进 first 的两个 leaf
    // 都未命中 → 在 first split 节点 return {found:false}。
    const t = split(
      "s1", "row",
      split("s2", "col", leaf("x"), leaf("y")),
      leaf("target"),
    );
    expect(siblingLeafId(t, "target")).toBe("x");
  });

  // v31 / Task 5 fix: 扁平化绝对定位的几何计算。
  describe("computeLayoutRects", () => {
    it("单子叶树:唯一 leaf 满铺,无分隔条", () => {
      const { leaves, dividers } = computeLayoutRects(leaf("a"));
      expect(leaves.get("a")).toEqual({ left: 0, top: 0, width: 1, height: 1 });
      expect(dividers).toEqual([]);
    });

    it("单 split row:first 占 ratio,second 占 1-ratio,分隔条在边界", () => {
      const { leaves, dividers } = computeLayoutRects(
        split("s1", "row", leaf("a"), leaf("b"), 0.25),
      );
      expect(leaves.get("a")).toEqual({ left: 0, top: 0, width: 0.25, height: 1 });
      expect(leaves.get("b")).toEqual({ left: 0.25, top: 0, width: 0.75, height: 1 });
      expect(dividers).toEqual([
        {
          splitId: "s1",
          dir: "row",
          region: { left: 0, top: 0, width: 1, height: 1 },
          offset: 0.25,
        },
      ]);
    });

    it("嵌套树:rect 沿祖先链累乘(row 里套 col)", () => {
      // s1 row 0.25 [ a | s2 col 0.6 [ b / c ] ]
      const t = split(
        "s1", "row",
        leaf("a"),
        split("s2", "col", leaf("b"), leaf("c"), 0.6),
        0.25,
      );
      const { leaves, dividers } = computeLayoutRects(t);
      const b = leaves.get("b")!;
      expect(b.left).toBeCloseTo(0.25);
      expect(b.top).toBeCloseTo(0);
      expect(b.width).toBeCloseTo(0.75);
      expect(b.height).toBeCloseTo(0.6);
      const c = leaves.get("c")!;
      expect(c.left).toBeCloseTo(0.25);
      expect(c.top).toBeCloseTo(0.6);
      expect(c.width).toBeCloseTo(0.75);
      expect(c.height).toBeCloseTo(0.4);
      // 分隔条先序:s1 后 s2;s2 的 region 是 s1 second 侧,offset 是
      // 区域内 ratio 边界换算到容器坐标。
      expect(dividers.map((d) => d.splitId)).toEqual(["s1", "s2"]);
      expect(dividers[1]).toEqual({
        splitId: "s2",
        dir: "col",
        region: { left: 0.25, top: 0, width: 0.75, height: 1 },
        offset: 0.6,
      });
    });

    it("嵌套同向:两次 row 累乘宽度", () => {
      // s1 row 0.5 [ s2 row 0.5 [ a | b ] | c ] → a 宽 0.25,b 宽 0.25
      const t = split(
        "s1", "row",
        split("s2", "row", leaf("a"), leaf("b")),
        leaf("c"),
      );
      const { leaves } = computeLayoutRects(t);
      expect(leaves.get("a")!.width).toBeCloseTo(0.25);
      expect(leaves.get("b")!.left).toBeCloseTo(0.25);
      expect(leaves.get("b")!.width).toBeCloseTo(0.25);
      expect(leaves.get("c")!.left).toBeCloseTo(0.5);
    });
  });
});
