// streamingReset 的独立单测(2026-10-23 #129 item 115)。
//
// 这个模块是 entire 「自造 streaming 沿」修复的地基:controlGrants /
// configEditGrants 的 deferred 补发都靠 isSelfInducedStreamingReset 分辨
// 「真实回合结束」与「runAgent 起跑前失败自己复位的假沿」。此前只有间接
// 覆盖(controlGrants.test 经 __reset...ForTests、llm.test 断言一条自造沿),
// 这里把三个语义边界钉死:嵌套按层还原、抛错也还原、跨调用(跨沿)不泄漏。
import { beforeEach, describe, expect, it } from "vitest";
import {
  __resetStreamingResetMarkerForTests,
  isSelfInducedStreamingReset,
  withSelfInducedStreamingReset,
} from "../streamingReset";

describe("streamingReset", () => {
  beforeEach(() => {
    __resetStreamingResetMarkerForTests();
  });

  it("嵌套:内层退出后外层仍为真(按层数还原)", () => {
    expect(isSelfInducedStreamingReset()).toBe(false);
    withSelfInducedStreamingReset(() => {
      expect(isSelfInducedStreamingReset()).toBe(true);
      withSelfInducedStreamingReset(() => {
        expect(isSelfInducedStreamingReset()).toBe(true);
      });
      // 内层 finally 还原到「外层仍在窗口内」,不是简单清 false。
      expect(isSelfInducedStreamingReset()).toBe(true);
    });
    expect(isSelfInducedStreamingReset()).toBe(false);
  });

  it("抛错:finally 还原标记,不把后续沿误判成自造沿", () => {
    expect(() =>
      withSelfInducedStreamingReset(() => {
        throw new Error("boom");
      }),
    ).toThrow("boom");
    expect(isSelfInducedStreamingReset()).toBe(false);
  });

  it("跨沿不泄漏:标记只在同步窗口内为真", () => {
    const seen: boolean[] = [];
    // 第一条沿:窗口内为真、窗口外为假。
    withSelfInducedStreamingReset(() => seen.push(isSelfInducedStreamingReset()));
    seen.push(isSelfInducedStreamingReset());
    // 第二条沿(普通调用,未打标):仍为假 —— 上一条沿的标记不得残留。
    seen.push(isSelfInducedStreamingReset());
    withSelfInducedStreamingReset(() => seen.push(isSelfInducedStreamingReset()));
    seen.push(isSelfInducedStreamingReset());
    expect(seen).toEqual([true, false, false, true, false]);
  });
});
