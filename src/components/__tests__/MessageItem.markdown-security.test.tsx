import { describe, expect, it } from "vitest";
import { render } from "@testing-library/react";
import { MessageItem } from "../MessageItem";
import type { Message } from "../../lib/store";

function makeMessage(content: string): Message {
  return {
    id: "markdown-security-test",
    role: "assistant",
    content,
    reasoning: undefined,
    toolCalls: undefined,
    createdAt: 0,
  };
}

describe("MessageItem markdown media safety", () => {
  it("does not mount remote markdown images", () => {
    const { container } = render(
      <MessageItem m={makeMessage("说明 ![tracking pixel](https://evil.example/pixel.gif)")} />,
    );

    // 断言范围限定 markdown 正文(.message-body)—— assistant 角色徽标
    // (img.message-role-icon,本地静态资源)在 .message-body 外,与本测试
    // 的「远程 markdown 图片不挂载」语义无关。
    expect(container.querySelector(".message-body img")).toBeNull();
    expect(container.querySelector(".message-image-alt")?.textContent).toBe(
      "tracking pixel",
    );
    expect(container.textContent).toContain("说明");
  });

  it("renders nothing for markdown images with empty alt text", () => {
    // markdownComponents.img 的 `alt ? <span>…</span> : null` false 分支:
    // 空 alt(`![]()`)→ 渲染 null,既不挂载 img 也不渲染 alt span。
    const { container } = render(
      <MessageItem m={makeMessage("看这个 ![](https://evil.example/pixel.gif)")} />,
    );
    expect(container.querySelector(".message-body img")).toBeNull();
    expect(container.querySelector(".message-image-alt")).toBeNull();
  });
});
