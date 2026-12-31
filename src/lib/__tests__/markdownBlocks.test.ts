import { describe, it, expect } from "vitest";
import { splitMarkdownBlocks } from "../markdownBlocks";

describe("splitMarkdownBlocks", () => {
  it("空行切分段落:sealed 块含结尾空行,尾部块原样保留", () => {
    expect(splitMarkdownBlocks("para1\n\npara2\n\npara3")).toEqual([
      "para1\n\n",
      "para2\n\n",
      "para3",
    ]);
  });

  it("无空行 → 单个尾部块", () => {
    expect(splitMarkdownBlocks("# 标题\n正文一行")).toEqual(["# 标题\n正文一行"]);
  });

  it("空字符串 → 空数组", () => {
    expect(splitMarkdownBlocks("")).toEqual([]);
  });

  it("整块以空行结尾 → 全部 sealed,不产生空尾块", () => {
    expect(splitMarkdownBlocks("done\n\n")).toEqual(["done\n\n"]);
  });

  it("连续空行折叠进前一块,不产生空白块", () => {
    expect(splitMarkdownBlocks("a\n\n\n\nb")).toEqual(["a\n\n", "b"]);
  });

  it("fence 安全:未闭合 ``` 内的空行不切分", () => {
    const content = "```ts\nconst a = 1;\n\nconst b = 2;";
    expect(splitMarkdownBlocks(content)).toEqual([content]);
  });

  it("围栏闭合 + 空行后,整个代码块(含内部空行)作为一块封存", () => {
    const content = "前文\n\n```ts\nconst a = 1;\n\nconst b = 2;\n```\n\n后文";
    expect(splitMarkdownBlocks(content)).toEqual([
      "前文\n\n",
      "```ts\nconst a = 1;\n\nconst b = 2;\n```\n\n",
      "后文",
    ]);
  });

  it("流式中途:围栏未闭合时全部内容都是尾部块", () => {
    // 模拟 delta 到达中段:已有一个 sealed 段落,代码围栏刚开、内含空行
    const partial = "介绍\n\n```python\ndef f():\n    pass\n";
    expect(splitMarkdownBlocks(partial)).toEqual([
      "介绍\n\n",
      "```python\ndef f():\n    pass\n",
    ]);
  });

  it("~~~ 围栏同样受保护", () => {
    const content = "~~~\ncode\n\ncode\n~~~\n\nafter";
    expect(splitMarkdownBlocks(content)).toEqual([
      "~~~\ncode\n\ncode\n~~~\n\n",
      "after",
    ]);
  });

  it("闭合围栏行带 info string 不算闭合(CommonMark:围栏内 ```js 是字面文本)", () => {
    const content = "```\ncode\n```js\nmore\n```\n\nafter";
    expect(splitMarkdownBlocks(content)).toEqual([
      "```\ncode\n```js\nmore\n```\n\n",
      "after",
    ]);
  });

  it("更长的开围栏需要等长或更长的闭围栏", () => {
    const content = "````\n```\n\nstill inside\n````\n\nafter";
    expect(splitMarkdownBlocks(content)).toEqual([
      "````\n```\n\nstill inside\n````\n\n",
      "after",
    ]);
  });

  it("前缀稳定:流式追加不会移动已产生的块边界", () => {
    const full = "# 标题\n\n第一段\n\n- a\n- b\n\n结尾段";
    // 模拟流式过程中的若干前缀,每个前缀的分块结果都是 full 结果的前缀
    // (sealed 块逐字节一致;最后一个块允许是 full 对应块的前缀)
    const fullBlocks = splitMarkdownBlocks(full);
    for (const prefix of ["# 标题", "# 标题\n\n第一段", "# 标题\n\n第一段\n\n- a\n- b"]) {
      const prefixBlocks = splitMarkdownBlocks(prefix);
      expect(prefixBlocks.length).toBeLessThanOrEqual(fullBlocks.length);
      // sealed 部分(除各自最后一块)必须与 full 完全一致
      const sealed = prefix.endsWith("\n\n")
        ? prefixBlocks
        : prefixBlocks.slice(0, -1);
      expect(sealed).toEqual(fullBlocks.slice(0, sealed.length));
    }
    // full 自身的 sealed 前缀
    expect(fullBlocks.slice(0, -1)).toEqual([
      "# 标题\n\n",
      "第一段\n\n",
      "- a\n- b\n\n",
    ]);
  });

  it("行首 ≤3 空格的围栏标记也识别(>3 空格是缩进代码,不算围栏)", () => {
    expect(splitMarkdownBlocks("  ```\nc\n\nc\n  ```\n\nx")).toEqual([
      "  ```\nc\n\nc\n  ```\n\n",
      "x",
    ]);
    // 4 空格缩进的 ``` 是 indented code block,不是围栏 → 空行正常切分
    expect(splitMarkdownBlocks("    ```\n\nafter")).toEqual([
      "    ```\n\n",
      "after",
    ]);
  });
});
