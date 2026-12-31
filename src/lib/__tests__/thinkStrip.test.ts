import { describe, expect, it } from "vitest";
import { stripThinkBlocks } from "../thinkStrip";

// 语义与 Rust 侧 crates/kaya-core/src/llm/think_strip.rs 的
// strip_think_blocks 一一对应(两侧同步义务见该文件模块头)。
describe("stripThinkBlocks", () => {
  it("剥除完整块(开头)", () => {
    expect(stripThinkBlocks("<think>english thought</think>正文")).toBe("正文");
  });

  it("剥除中段块与多块", () => {
    expect(stripThinkBlocks("答:<think>mid</think>案")).toBe("答:案");
    expect(stripThinkBlocks("<think>a</think>X<think>b</think>Y")).toBe("XY");
  });

  it("未闭合 <think> 到结尾的尾巴丢弃", () => {
    expect(stripThinkBlocks("前文<think>没收尾")).toBe("前文");
    expect(stripThinkBlocks("<think>only")).toBe("");
  });

  it("孤立 </think> 原样保留", () => {
    expect(stripThinkBlocks("a</think>b")).toBe("a</think>b");
    expect(stripThinkBlocks("</think><think>x</think>")).toBe("</think>");
  });

  it("无标签 / 空串 / 标签残片原样", () => {
    expect(stripThinkBlocks("纯文本 🚀")).toBe("纯文本 🚀");
    expect(stripThinkBlocks("")).toBe("");
    // 没有 `>` 的残片不是标签
    expect(stripThinkBlocks("x<think")).toBe("x<think");
  });

  it("嵌套开标签按字面内容处理(与 Rust 状态机一致)", () => {
    expect(stripThinkBlocks("<think>a<think>b</think>c")).toBe("c");
  });

  it("多字节字符紧贴标签两侧", () => {
    expect(stripThinkBlocks("🙂前<think>思考🤔</think>后🚀")).toBe("🙂前后🚀");
  });
});
