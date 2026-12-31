// 稳定前缀分块渲染的正确性测试 —— **不 mock react-markdown**,跑真实
// unified/remark-gfm pipeline(同 MessageItem.markdown-security.test 的做法)。
//
// 锁两件事:
//   1. 分块渲染(sealed 块各自一个 ReactMarkdown + 尾部块)与整文档一次性
//      解析的输出逐字节一致 —— 覆盖代表性结构:标题 / 带链接段落 / tight
//      list / GFM 表格 / 内含空行的代码围栏 / 结尾段落。
//   2. 流式中途状态(围栏未闭合、内含空行)渲染不丢内容。

import { describe, it, expect } from "vitest";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { render } from "@testing-library/react";
import { MessageItem } from "../MessageItem";
import type { Message } from "../../lib/store";

function makeMessage(content: string): Message {
  return {
    id: "streaming-blocks-test",
    role: "assistant",
    content,
    reasoning: undefined,
    toolCalls: undefined,
    createdAt: 0,
  };
}

// 代表性样本:每个结构之间都有空行 → 分块路径切成 6 块;代码围栏内部的
// 空行必须被 fence 状态保护,不能把 code block 劈成两半。
const SAMPLE = [
  "# 标题",
  "",
  "介绍段落,带 [链接](https://example.com)。",
  "",
  "- 项目一",
  "- 项目二",
  "- 项目三",
  "",
  "| 命令 | 端口 |",
  "| --- | --- |",
  "| dev | 5173 |",
  "",
  "```ts",
  "const a = 1;",
  "",
  "const b = 2;",
  "```",
  "",
  "结尾段落。",
].join("\n");

describe("MessageItem 稳定前缀分块渲染 —— 真实 markdown pipeline", () => {
  it("分块渲染与整文档一次性解析逐字节一致", () => {
    const { container } = render(<MessageItem m={makeMessage(SAMPLE)} />);
    const actual = container.querySelector(".message-text")!.innerHTML;

    // 参照:同一个 SAMPLE 用单个 ReactMarkdown(默认 components)整文档解析
    const ref = render(
      <div className="message-text">
        <ReactMarkdown remarkPlugins={[remarkGfm]}>{SAMPLE}</ReactMarkdown>
      </div>,
    );
    const expected = ref.container.querySelector(".message-text")!.innerHTML;

    // 唯一已知差异:MessageItem 的自定义 `a` 渲染器给外部链接加
    // target/rel(v1.1.7 WKWebView 修复,行为本身由 MessageItem.test
    // 的 link-click block 单独锁)。归一化后必须与整文档解析逐字节相等。
    // 另:整文档解析在顶层块元素之间保留 "\n" 文本节点(mdast-util-to-hast
    // 行为),分块渲染没有;这些标签间空白在 HTML 里不可见,两边同样折叠。
    const strip = (html: string) =>
      html
        .replaceAll(' target="_blank" rel="noopener noreferrer"', "")
        .replace(/>\n+</g, "><");
    expect(strip(actual)).toBe(strip(expected));
  });

  it("代表性样本的结构完整性:表格 / 列表 / 含空行的代码块 / 链接", () => {
    const { container } = render(<MessageItem m={makeMessage(SAMPLE)} />);
    expect(container.querySelectorAll("h1")).toHaveLength(1);
    expect(container.querySelectorAll("ul > li")).toHaveLength(3);
    expect(container.querySelectorAll("table tbody td")).toHaveLength(2);
    // 围栏内的空行必须保留在同一个 code block 里
    const code = container.querySelector("pre code");
    expect(code?.textContent).toBe("const a = 1;\n\nconst b = 2;\n");
    // 自定义 `a` 渲染器:外部链接 target/rel(v1.1.7)
    const a = container.querySelector("a");
    expect(a?.getAttribute("href")).toBe("https://example.com");
    expect(a?.getAttribute("target")).toBe("_blank");
    expect(a?.getAttribute("rel")).toBe("noopener noreferrer");
  });

  it("流式中途(围栏未闭合、内含空行):按未闭合 code block 渲染,内容不丢", () => {
    // CommonMark:围栏到文档末尾未闭合,仍渲染为 code block。
    const partial = "前文。\n\n```ts\nconst a = 1;\n\nconst b = 2;";
    const { container } = render(<MessageItem m={makeMessage(partial)} />);
    expect(container.textContent).toContain("前文。");
    const code = container.querySelector("pre code");
    expect(code?.textContent).toBe("const a = 1;\n\nconst b = 2;\n");
  });

  it("流式中途(只有半行文字、无任何块边界):单块渲染与整文档解析一致", () => {
    const partial = "正在输出的一段 **粗体** 文字,还没写完";
    const { container } = render(<MessageItem m={makeMessage(partial)} />);
    const actual = container.querySelector(".message-text")!.innerHTML;
    const ref = render(
      <div className="message-text">
        <ReactMarkdown remarkPlugins={[remarkGfm]}>{partial}</ReactMarkdown>
      </div>,
    );
    expect(actual).toBe(
      ref.container.querySelector(".message-text")!.innerHTML,
    );
  });
});
