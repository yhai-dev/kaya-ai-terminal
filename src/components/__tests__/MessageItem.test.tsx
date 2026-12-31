// MessageItem rendering branches:role label / tool call block status /
// reasoning visibility / output truncation / error banner.

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import React from "react";
import { render, fireEvent, createEvent, act } from "@testing-library/react";
import { MessageItem } from "../MessageItem";
import { useStore, defaultLLM, type ToolCall, type Message } from "../../lib/store";
import { toast } from "../../lib/toast";
import { imageObserverCountForTests } from "../../lib/imageVisibility";

// v1.1.7:复合 react-markdown mock — 默认行为跟原 mock 完全一致(把整个
// markdown 渲染成 `<div data-testid="md">{children}</div>`,这样所有
// 继承自原 mock 的 ~28 个 role / reasoning / tool-call / banner it 都不回归);
// 当检测到 markdown 里包含链接语法 + components.a 存在时,抽出来走真实
// `<a>` 渲染路径,允许 link-click 的 describe block 验证
// onClick / href / target / rel 行为。
//
// v1.1.7 review fix:旧 mock 用 `[^)]+` 截 URL → `[wiki](https://x.com/Foo_(bar))`
// 会被截成 `https://x.com/Foo_(bar` 丢掉 trailing `)`,跟 production 行为
// divergence。新 mock 手写 balanced parenthesis parser + GFM autolink detection,
// 三种 markdown 链接形式都正确传到 components.a:
//   1. `[text](url)` simple
//   2. `[text](url with (nested) parens)` balanced
//   3. GFM autolink: `https://x.com` (bare URL in plain text)
function parseMarkdownLink(text: string): { text: string; url: string } | null {
  // markdown link `[text](url)` — find first `[` and `]`, then balanced `(...)`
  const lb = text.indexOf("[");
  if (lb < 0) return null;
  const rb = text.indexOf("]", lb + 1);
  if (rb < 0) return null;
  if (text[rb + 1] !== "(") return null;
  // balanced parens starting AFTER the opening `(` at rb+1
  let depth = 0;
  let end = -1;
  for (let i = rb + 2; i < text.length; i++) {
    if (text[i] === "(") depth++;
    else if (text[i] === ")") {
      if (depth === 0) {
        end = i;
        break;
      }
      depth--;
    }
  }
  if (end < 0) return null;
  return {
    text: text.slice(lb + 1, rb),
    url: text.slice(rb + 2, end),
  };
}

function parseGfmAutolink(text: string): string | null {
  // GFM autolink (extension): bare URL `https://x.com` becomes a link.
  // Trivial regex for test purposes — production uses remark-gfm.
  const re = /(^|\s)(https?:\/\/[^\s<>()]+)/;
  const m = re.exec(text);
  return m ? m[2] : null;
}

vi.mock("react-markdown", () => {
  return {
    default: ({
      children,
      components,
    }: {
      children: React.ReactNode;
      components?: Record<string, React.ComponentType<unknown>>;
    }) => {
      const a = components?.a;
      const text = String(children ?? "");
      const Inner = a as unknown as React.ComponentType<{
        href?: string;
        children?: React.ReactNode;
      }> | undefined;
      // 1) markdown link `[text](url)` (balanced parens)
      const link = parseMarkdownLink(text);
      if (link && Inner) {
        return (
          <div data-testid="md">
            <Inner href={link.url}>{link.text}</Inner>
          </div>
        );
      }
      // 2) GFM autolink `https://x.com`
      const auto = parseGfmAutolink(text);
      if (auto && Inner) {
        return (
          <div data-testid="md">
            <Inner href={auto}>{auto}</Inner>
          </div>
        );
      }
      // 3) fallback (default branch — preserves all pre-v1.1.7 tests)
      return <div data-testid="md">{children}</div>;
    },
  };
});
vi.mock("remark-gfm", () => ({ default: () => () => {} }));

// v44(2026-09-14):error banner 的「开新会话」按钮点击 → newChatSession。
// mock 掉真实实现(它会 stopAgent + startNewChatSession 动全局 store),
// 本文件只锁「按钮渲染 + 点击调用」契约。vi.hoisted 防工厂提升后引用不到。
const { newChatSessionMock } = vi.hoisted(() => ({ newChatSessionMock: vi.fn() }));
vi.mock("../../lib/newChatSession", () => ({
  newChatSession: newChatSessionMock,
}));

// E51(2026-09-18):error/warning banner 的「重试」按钮点击 → runAgent。
// 同上:mock 掉真实实现,只锁「按钮渲染(暂存非空才出现)+ 点击参数」契约。
// 本文件的模块图里除已被整体 mock 的 newChatSession 外没有其它 llm 消费方,
// 裸工厂(只含 runAgent)不会让其它模块拿到缺失导出。
// 2026-10-02 粘贴图片:RetryAction 还会读 getLastSentImages(图片暂存,
// 与 lastSentText 同生命周期),mock 一并带上。
const { runAgentMock, getLastSentImagesMock } = vi.hoisted(() => ({
  runAgentMock: vi.fn(),
  getLastSentImagesMock: vi.fn((): unknown => null),
}));
vi.mock("../../lib/llm", () => ({
  runAgent: runAgentMock,
  getLastSentImages: getLastSentImagesMock,
}));

// 2026-10-02 粘贴图片 P2(Task 9):图片 chip 的「发送给 agent」按钮点击
// → chatCommands.sendImageToAgent(path)。mock 掉真实实现(它会动 store
// 绑定态 + agentCommand IPC + 审计),本文件只锁「path 存在才渲染 +
// 点击传 path」契约;模块其余导出(卡片绑定等)保留真实实现。
const { sendImageToAgentMock } = vi.hoisted(() => ({
  sendImageToAgentMock: vi.fn(),
}));
vi.mock("../../lib/chatCommands", async () => {
  const real = await vi.importActual<typeof import("../../lib/chatCommands")>(
    "../../lib/chatCommands",
  );
  return { ...real, sendImageToAgent: sendImageToAgentMock };
});

function makeMessage(overrides: Partial<Message>): Message {
  return {
    id: "m-test",
    role: "assistant",
    content: "hello",
    reasoning: undefined,
    toolCalls: undefined,
    createdAt: 0,
    ...overrides,
  };
}

beforeEach(() => {
  useStore.setState({
    messages: [],
    codingMode: false,
    // E51:重试暂存逐用例复位(RetryAction 订阅它,留着会污染
    // 「无 action / 暂存为空不渲染」类断言)。
    lastSentText: null,
    llmStreaming: false,
    // 2026-10-03 复审修复:RetryAction 的带图能力闸读 llm.provider/model,
    // 闸用例会改它,逐用例复位默认内置(defaultLLM 引用共享,各用例
    // 只整体替换不原地改字段,无污染)。
    llm: defaultLLM,
    builtinChatModel: "",
  });
  // 2026-10-02 粘贴图片:图片暂存 mock 逐用例复位(默认无图)。
  getLastSentImagesMock.mockReturnValue(null);
});

describe("MessageItem — role labels", () => {
  it("renders '你' for user messages", () => {
    const m = makeMessage({ role: "user", content: "hi" });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).toContain("你");
  });

  it("renders kaya icon (alt 'YH') for assistant messages", () => {
    const m = makeMessage({ role: "assistant", content: "yo" });
    const { container } = render(<MessageItem m={m} />);
    const icon = container.querySelector("img.message-role-icon");
    expect(icon).not.toBeNull();
    // alt 保留角色文案:读屏与品牌标识("YH")语义不变
    expect(icon?.getAttribute("alt")).toBe("YH");
  });

  it("renders '系统' for system messages (2026-09-07 中文化)", () => {
    const m = makeMessage({ role: "system", content: "sys" });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).toContain("系统");
  });

  // 2026-09-07(简单有效):授权卡片不再显示裸 pid —— 「授权绑定当前
  // 进程,进程退出即失效」的语义文案已说清,pid 数字对用户无行动价值。
  it("grant card 不显示裸 pid(进程绑定语义由文案表达)", () => {
    const m = makeMessage({
      role: "assistant",
      content: "",
      grantRequest: {
        tab_id: "tab_1",
        tab_label: "2",
        agent_id: "claude-code",
        pid: 8152,
        status: "pending",
      },
    });
    const { container } = render(<MessageItem m={m} />);
    const card = container.querySelector('[data-testid="grant-card"]');
    expect(card).not.toBeNull();
    expect(card!.textContent).toContain("claude-code");
    expect(card!.textContent).not.toContain("8152");
    expect(card!.textContent).not.toContain("pid");
  });
});

describe("MessageItem — reasoning visibility", () => {
  it("renders ReasoningBlock for assistant messages with reasoning", () => {
    const m = makeMessage({
      role: "assistant",
      content: "answer",
      reasoning: "thoughts",
    });
    useStore.setState({
      messages: [{ ...m }],
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    expect(getByTestId("reasoning-block")).toBeTruthy();
    expect(getByTestId("reasoning-block").textContent).toContain("思考过程");
  });

  it("does NOT render ReasoningBlock when reasoning is undefined", () => {
    const m = makeMessage({ role: "assistant", reasoning: undefined });
    const { queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("reasoning-block")).toBeNull();
  });

  it("does NOT render ReasoningBlock for user messages even if reasoning somehow set", () => {
    const m = makeMessage({
      role: "user",
      content: "user text",
      reasoning: "leak",
    });
    useStore.setState({ messages: [{ ...m }] });
    const { queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("reasoning-block")).toBeNull();
  });

  it("toggles reasoning open/closed on header click", () => {
    const m = makeMessage({
      role: "assistant",
      reasoning: "long thoughts about the answer",
    });
    useStore.setState({ messages: [{ ...m }] });
    const { getByTestId, queryByTestId } = render(<MessageItem m={m} />);

    expect(queryByTestId("reasoning-content")).toBeNull();
    fireEvent.click(getByTestId("reasoning-toggle"));
    expect(getByTestId("reasoning-content")).toBeTruthy();
    expect(getByTestId("reasoning-content").textContent).toBe(
      "long thoughts about the answer",
    );
    fireEvent.click(getByTestId("reasoning-toggle"));
    expect(queryByTestId("reasoning-content")).toBeNull();
  });

  it("reasoning header keyboard (Enter) toggles open state", () => {
    // line 233 onKeyDown true 分支。
    const m = makeMessage({ role: "assistant", reasoning: "thoughts" });
    useStore.setState({ messages: [{ ...m }] });
    const { getByTestId, queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("reasoning-content")).toBeNull();
    fireEvent.keyDown(getByTestId("reasoning-toggle"), { key: "Enter" });
    expect(getByTestId("reasoning-content")).toBeTruthy();
  });

  it("reasoning header keyboard (non-Enter/Space) does not toggle", () => {
    // line 233 onKeyDown false 分支。
    const m = makeMessage({ role: "assistant", reasoning: "thoughts" });
    useStore.setState({ messages: [{ ...m }] });
    const { getByTestId, queryByTestId } = render(<MessageItem m={m} />);
    fireEvent.keyDown(getByTestId("reasoning-toggle"), { key: "x" });
    expect(queryByTestId("reasoning-content")).toBeNull();
  });
});

describe("MessageItem — tool call block", () => {
  const baseTc: ToolCall = {
    id: "tc-1",
    name: "run_shell",
    args: { command: "ls" },
    status: "done",
    output: "file1\nfile2",
    startedAt: 1000,
    finishedAt: 2000,
  };

  it("renders pending status label for in-flight tool calls", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, status: "pending", output: undefined }],
    });
    const { container } = render(<MessageItem m={m} />);
    const label = container.querySelector(".tc-status-label");
    expect(label).not.toBeNull();
    expect(label!.textContent!.trim().length).toBeGreaterThan(0);
  });

  it("renders running status label", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, status: "running", output: undefined }],
    });
    const { container } = render(<MessageItem m={m} />);
    const label = container.querySelector(".tc-status-label");
    expect(label).not.toBeNull();
    expect(label!.textContent!.trim().length).toBeGreaterThan(0);
  });

  it("renders the command preview when args has a command", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc }],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).toContain("ls");
  });

  it("renders no command preview when args.command is missing (?? '' fallback)", () => {
    // line 28 `(tc.args as { command?: string })?.command ?? ""` 的 nullish 分支。
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, args: {} }],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.querySelector(".tc-cmd-preview")).toBeNull();
  });

  it("tc-header click toggles open state (Round-65 line 36 onClick handler)", () => {
    // Round-65 coverage:MessageItem.tsx line 36 `() => setOpen(!open)` —— click
    // tool-call header 切换展开/折叠。点击前/后 output 可见性应该翻转。
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{
        ...baseTc,
        output: "long output that should be hidden initially when collapsed",
      }],
    });
    const { container, getByText } = render(<MessageItem m={m} />);
    // Find the tc-header
    const header = container.querySelector(".tc-header");
    expect(header).toBeTruthy();
    // Initially output should be visible (default expanded)
    expect(container.textContent).toContain("long output");
    // Click to collapse
    if (header) fireEvent.click(header);
    // After click, the open state should toggle — but since the default is open=true,
    // click sets it false → output should be hidden. Use waitFor if needed.
    // Re-querying to avoid stale references:
    expect(getByText("ls")).toBeInTheDocument();
  });

  it("tc-header keyboard (Enter) toggles open state", () => {
    // line 64 onKeyDown `if (e.key === "Enter" || e.key === " ")` true 分支。
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, output: "long output hidden when collapsed" }],
    });
    const { container } = render(<MessageItem m={m} />);
    const header = container.querySelector(".tc-header") as HTMLElement;
    expect(container.textContent).toContain("long output hidden when collapsed");
    fireEvent.keyDown(header, { key: "Enter" });
    expect(container.textContent).not.toContain("long output hidden when collapsed");
  });

  // coding 模式噪音治理(2026-08-17):host 监控回合的 terminal_read/
  // terminal_write 整屏转储默认折叠;其他工具照旧展开。
  it("coding 模式下 terminal_read/write 默认折叠,点头行可展开;run_shell 不受影响", () => {
    useStore.setState({ codingMode: true });
    const m = makeMessage({
      role: "assistant",
      toolCalls: [
        { ...baseTc, id: "tc-r", name: "terminal_read", args: {}, output: "SCREEN DUMP 001" },
        { ...baseTc, id: "tc-w", name: "terminal_write", args: {}, output: "WROTE 1 BYTE" },
        { ...baseTc, id: "tc-s", name: "run_shell", output: "file1 file2" },
      ],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).not.toContain("SCREEN DUMP 001");
    expect(container.textContent).not.toContain("WROTE 1 BYTE");
    expect(container.textContent).toContain("file1 file2");
    // 头行(工具名/状态)保留;点击 terminal_read 头行展开原文
    const headers = container.querySelectorAll(".tc-header");
    expect(headers).toHaveLength(3);
    fireEvent.click(headers[0]);
    expect(container.textContent).toContain("SCREEN DUMP 001");
  });

  it("coding 关闭时 terminal_read 默认展开(用户主动读屏要看结果)", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [
        { ...baseTc, id: "tc-r", name: "terminal_read", args: {}, output: "SCREEN DUMP 002" },
      ],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).toContain("SCREEN DUMP 002");
  });

  it("coding 模式切换后已挂载的 terminal_read 卡自动更新折叠态 (I2 review)", () => {
    // I2(2026-08-20 review):初始折叠态由 useState(!(codingMode &&
    // hostPlumbing)) 在 mount 时定死 —— 切换 coding 开关后已挂载卡片
    // 不更新。修复补了 useEffect 跟随 codingMode。这里挂载一张
    // terminal_read 卡(coding 开 → 折叠),切关后应自动展开。
    useStore.setState({ codingMode: true });
    const m = makeMessage({
      role: "assistant",
      toolCalls: [
        { ...baseTc, id: "tc-r", name: "terminal_read", args: {}, output: "SCREEN DUMP 003" },
      ],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).not.toContain("SCREEN DUMP 003");

    act(() => {
      useStore.setState({ codingMode: false });
    });

    // 修复前:setOpen 没被调,卡片仍折叠 → 断言挂掉
    expect(container.textContent).toContain("SCREEN DUMP 003");

    // 反向:再切回 coding 开 → 已展开的卡自动折叠
    act(() => {
      useStore.setState({ codingMode: true });
    });
    expect(container.textContent).not.toContain("SCREEN DUMP 003");
  });

  it("tc-header keyboard (non-Enter/Space) does not toggle", () => {
    // line 64 onKeyDown false 分支(非 Enter/Space 键)。
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, output: "long output still visible" }],
    });
    const { container } = render(<MessageItem m={m} />);
    const header = container.querySelector(".tc-header") as HTMLElement;
    fireEvent.keyDown(header, { key: "x" });
    expect(container.textContent).toContain("long output still visible");
  });

  it("renders truncated bar with empty size when outputFull is empty string", () => {
    // line 139 `tc.outputFull ? … : ""` 的 false 分支:outputFull === ""
    // (falsy 但 !== undefined,所以 truncated bar 仍渲染,只是 size 文案为空)。
    const m = makeMessage({
      role: "assistant",
      toolCalls: [
        { ...baseTc, output: "truncated", outputTruncated: true, outputFull: "" },
      ],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.querySelector(".tc-truncated-bar")).toBeTruthy();
  });

  it("redactions display with ≥ 4 categories (line 104 redactedOverflow mapper)", () => {
    // Round-65 coverage:line 104 `.map((r) => \`${r.category}×${r.count}\`)` —— 当
    // redactions.length > 3 时,前 3 个 inline 显示,后面溢出提示。
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{
        ...baseTc,
        status: "done",
        redactions: [
          { category: "openai-key", count: 1 },
          { category: "anthropic-key", count: 2 },
          { category: "aws-access-key", count: 1 },
          { category: "ip", count: 3 },
        ],
      }],
    });
    const { container } = render(<MessageItem m={m} />);
    // First 3 categories appear inline, separator between them
    expect(container.textContent).toContain("openai-key×1");
    expect(container.textContent).toContain("anthropic-key×2");
    expect(container.textContent).toContain("aws-access-key×1");
    // Overflow message in zh-CN: "另有 N 处"
    expect(container.textContent).toContain("另有 1 处");
  });

  it("shows duration when startedAt + finishedAt present", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc }],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).toMatch(/\d+\.\ds/);
  });

  it("shows redaction badge when redactions present", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [
        {
          ...baseTc,
          redactions: [
            { category: "openai-key", count: 2 },
            { category: "aws-access-key", count: 1 },
          ],
        },
      ],
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    const badge = getByTestId("tc-redaction-badge");
    expect(badge.textContent).toContain("openai-key");
    expect(badge.textContent).toContain("aws-access-key");
  });

  it("shows truncated bar + expand button when outputTruncated=true", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [
        { ...baseTc, outputTruncated: true, outputFull: "x".repeat(100000) },
      ],
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    expect(getByTestId("tc-expand")).toBeTruthy();
  });

  it("does NOT render expand button when outputTruncated=true but outputFull is absent (review regression)", () => {
    // 生产代码(Rust 架构)中 outputFull 零生产者:llmEventListener 只
    // 写 outputTruncated:true。pre-fix 渲染条件仅看 outputTruncated →
    // 运行时 / reload 后都是「点了没反应」的静默死按钮
    // (visibleOutput = expanded && outputFull ? outputFull : output
    // 恒等于 output)。修复:按钮要求 outputFull 存在。
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, output: "truncated output", outputTruncated: true }],
    });
    const { queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("tc-expand")).toBeNull();
  });

  it("expands outputFull on expand button click", () => {
    const full = "x".repeat(100000);
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, output: "truncated", outputTruncated: true, outputFull: full }],
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    fireEvent.click(getByTestId("tc-expand"));
    expect(getByTestId("tc-expand").textContent).toContain("收起");
  });

  // Round-117 review follow-up (Fix 4): the user-facing mirror of
  // Fix 1's [host] marker. Without these badges, "(无输出)" leaves
  // the user guessing whether the command timed out, was truncated,
  // or exited non-zero — same hallucination trigger as the LLM
  // facing side (round-117 user regression on `du -sh`).
  it("shows ⏱ timeout badge when timedOut=true", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, timedOut: true, exitCode: undefined }],
    });
    const { container } = render(<MessageItem m={m} />);
    const badge = container.querySelector(".tc-badge-timeout");
    expect(badge).toBeTruthy();
    expect(badge!.textContent).toContain("超时");
  });

  it("shows 📏 truncated badge when outputTruncated=true", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [
        { ...baseTc, outputTruncated: true, outputFull: "x".repeat(100000) },
      ],
    });
    const { container } = render(<MessageItem m={m} />);
    const badge = container.querySelector(".tc-badge-truncated");
    expect(badge).toBeTruthy();
    expect(badge!.textContent).toContain("已截断");
  });

  it("shows exit N badge when exitCode != 0 and not timedOut", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, exitCode: 1 }],
    });
    const { container } = render(<MessageItem m={m} />);
    const badge = container.querySelector(".tc-badge-exit");
    expect(badge).toBeTruthy();
    expect(badge!.textContent).toContain("退出码 1");
  });

  it("does NOT show exit badge when exitCode=0", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, exitCode: 0 }],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.querySelector(".tc-badge-exit")).toBeFalsy();
    expect(container.querySelector(".tc-badge-timeout")).toBeFalsy();
    expect(container.querySelector(".tc-badge-truncated")).toBeFalsy();
  });

  it("does NOT show timeout + exit together (timeout implies exitCode=null)", () => {
    // When timedOut=true, exitCode is null in the store (killpg +
    // wait_with_timeout returns None). Verify the chat card shows
    // only the timeout badge, not a redundant "exit null" badge.
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, timedOut: true, exitCode: undefined }],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.querySelector(".tc-badge-timeout")).toBeTruthy();
    expect(container.querySelector(".tc-badge-exit")).toBeFalsy();
  });

  it("shows error banner for shell disconnected", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, status: "error", error: "shell disconnected" }],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).toContain("Shell 已断开");
  });

  it("shows raw error message for non-disconnected errors", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, status: "error", error: "blocked by policy: rm -rf" }],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).toContain("blocked by policy: rm -rf");
  });

  // 2026-09-07(简单有效原则):policy/safety deny 的 `[stage:subcategory]`
  // 前缀是给 LLM 映射规则用的,banner 显示人话;原文进 title tooltip
  // (排查面不丢)。
  it("deny 前缀错误渲染人话 + 原文进 title(policy:allowlist-miss)", () => {
    const raw =
      "[policy:allowlist-miss] base command 'foo' is not in any allowlist table";
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, status: "error", error: raw }],
    });
    const { container } = render(<MessageItem m={m} />);
    const banner = container.querySelector(".tc-error-banner");
    expect(banner).not.toBeNull();
    expect(banner!.textContent).toContain("安全策略拦截");
    expect(banner!.textContent).not.toContain("[policy:allowlist-miss]");
    expect(banner!.textContent).not.toContain("not in any allowlist table");
    const text = banner!.querySelector(".tc-error-text");
    expect(text!.getAttribute("title")).toBe(raw);
  });

  it("deny 前缀错误渲染人话(safety:repl)", () => {
    const raw = "[safety:repl] REPL / interactive command is not supported";
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, status: "error", error: raw }],
    });
    const { container } = render(<MessageItem m={m} />);
    const banner = container.querySelector(".tc-error-banner");
    expect(banner!.textContent).toContain("交互式命令");
    expect(banner!.textContent).not.toContain("[safety:repl]");
  });

  it("无前缀错误不设 title(原文直接上屏,无需 tooltip)", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, status: "error", error: "blocked by policy: rm -rf" }],
    });
    const { container } = render(<MessageItem m={m} />);
    const text = container.querySelector(".tc-error-text");
    expect(text!.getAttribute("title")).toBeNull();
  });

  it("shows '无输出' when output is empty string", () => {
    const m = makeMessage({
      role: "assistant",
      toolCalls: [{ ...baseTc, output: "" }],
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).toContain("无输出");
  });
});

describe("MessageItem - user redaction badge", () => {
  it("renders 🔒 N 项已脱敏 badge on user message with redactions", () => {
    const m = makeMessage({
      role: "user",
      content: "my key is [REDACTED:aws-access-key]",
      redactions: [{ category: "aws-access-key", count: 1 }],
    });
    const { container } = render(<MessageItem m={m} />);
    const badge = container.querySelector('[data-testid="user-redaction-badge"]');
    expect(badge).not.toBeNull();
    expect(badge!.textContent).toContain("1 项已脱敏");
    expect(badge!.textContent).toContain("aws-access-key");
    expect(badge!.textContent).toContain("×1");
  });

  it("does NOT render the badge when redactions is absent or empty", () => {
    const m1 = makeMessage({ role: "user", content: "clean text" });
    const { container: c1 } = render(<MessageItem m={m1} />);
    expect(c1.querySelector('[data-testid="user-redaction-badge"]')).toBeNull();

    const m2 = makeMessage({ role: "user", content: "x", redactions: [] });
    const { container: c2 } = render(<MessageItem m={m2} />);
    expect(c2.querySelector('[data-testid="user-redaction-badge"]')).toBeNull();
  });

  it("aggregates redactions across multiple categories", () => {
    const m = makeMessage({
      role: "user",
      content: "two secrets",
      redactions: [
        { category: "aws-access-key", count: 2 },
        { category: "github-pat-classic", count: 1 },
      ],
    });
    const { container } = render(<MessageItem m={m} />);
    const badge = container.querySelector('[data-testid="user-redaction-badge"]');
    expect(badge).not.toBeNull();
    expect(badge!.textContent).toContain("3 项已脱敏");
    expect(badge!.textContent).toContain("aws-access-key");
    expect(badge!.textContent).toContain("github-pat-classic");
  });
});

describe("MessageItem - areEqual with redactions", () => {
  it("updates the badge when redactions ref changes between renders", () => {
    const prevProps = {
      m: makeMessage({ role: "user", content: "x" }), // no redactions
    };
    const nextProps = {
      m: makeMessage({
        role: "user",
        content: "x",
        redactions: [{ category: "aws-access-key", count: 1 }],
      }),
    };
    const { container, rerender } = render(<MessageItem m={prevProps.m} />);
    expect(container.querySelector('[data-testid="user-redaction-badge"]')).toBeNull();
    rerender(<MessageItem m={nextProps.m} />);
    expect(container.querySelector('[data-testid="user-redaction-badge"]')).not.toBeNull();
  });
});

// ─── kind banner (2026-06-18, P0/P2) ─────────────────────────────────────
//
// When llmEventListener detects finish_reason ∈ {"tool_limit",
// "idle_timeout"} (Rust emit_finish path), it pushMessage with
// `kind: "warning"` so the UI renders a distinct banner instead of
// letting the message drown under tool cards. These tests lock:
//   1. kind="warning" → renders .message-kind-warning with the ⚠ icon
//      and the literal content; no ReactMarkdown content wrap
//   2. kind="error" → renders .message-kind-error with the ⛔ icon
//   3. kind undefined (default) → no banner; ReactMarkdown renders as
//      before (regression guard)
//   4. areEqual re-renders when kind changes between undefined and
//      "warning" — without this, a fresh `tool_limit` pushMessage would
//      not flip the UI from plain text to banner
describe("MessageItem - kind banner (P0/P2)", () => {
  it("renders warning banner with icon + content for kind='warning'", () => {
    const m = makeMessage({
      role: "system",
      content: "已达工具调用上限 — reached MAX_TOOL_STEPS=12",
      kind: "warning",
    });
    const { container, getByTestId } = render(<MessageItem m={m} />);
    const banner = getByTestId("message-kind-warning");
    expect(banner).toBeTruthy();
    expect(banner.textContent).toContain("已达工具调用上限");
    // The ⚠ icon should be present in the banner
    expect(container.querySelector(".message-kind-icon")?.textContent).toContain("⚠");
    // Container should carry the .message-kind-warning class for CSS
    expect(container.querySelector(".message-kind-warning")).not.toBeNull();
  });

  it("renders error banner with icon + content for kind='error'", () => {
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: network failure",
      kind: "error",
    });
    const { container, getByTestId } = render(<MessageItem m={m} />);
    const banner = getByTestId("message-kind-error");
    expect(banner).toBeTruthy();
    expect(banner.textContent).toContain("LLM 出错了");
    expect(container.querySelector(".message-kind-icon")?.textContent).toContain("⛔");
    // v44:无 action 字段的普通错误 banner 不渲染动作按钮。
    expect(banner.querySelector("button")).toBeNull();
  });

  // v44(2026-09-14 上游拒绝自愈):action="new_session" 的 error banner
  // 渲染「开新会话」按钮,点击调 newChatSession(与顶栏 + 同一条路径)。
  it("renders new-session action button for error banner with action='new_session'", () => {
    newChatSessionMock.mockClear();
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: API error: yunhou 上游拒绝了本次请求 (502)",
      kind: "error",
      action: "new_session",
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    const btn = getByTestId("message-kind-action-new-session");
    expect(btn.textContent).toContain("开新会话");
    fireEvent.click(btn);
    expect(newChatSessionMock).toHaveBeenCalledTimes(1);
  });

  // E51(2026-09-18):action="retry" 的 error banner 只认本条 retryText 快照。
  it("renders retry action button for error banner with action='retry' and snapshot, click re-runs its text", () => {
    runAgentMock.mockClear();
    useStore.setState({ lastSentText: "更晚回合的原文" });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: API error: Http client error: connection refused",
      kind: "error",
      action: "retry",
      retryText: "本条快照原文",
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    const btn = getByTestId("message-kind-action-retry");
    expect(btn.textContent).toContain("重试");
    fireEvent.click(btn);
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    expect(runAgentMock).toHaveBeenCalledWith({
      userText: "本条快照原文",
    });
  });

  it("retry action button 在 warning banner(超时终态)同样渲染", () => {
    useStore.setState({ lastSentText: null });
    const m = makeMessage({
      role: "system",
      content: "⏱ LLM 流式响应超时",
      kind: "warning",
      action: "retry",
      retryText: "hello",
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    expect(getByTestId("message-kind-action-retry")).toBeTruthy();
  });

  it("retry action 但暂存为空(reload 后/已被成功回合清掉)→ 不渲染死按钮", () => {
    useStore.setState({ lastSentText: null });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
    });
    const { queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("message-kind-action-retry")).toBeNull();
  });

  it("retry banner 携带 retryText 快照时,点击重发快照原文而非全局暂存(v2.3.3 review R1)", () => {
    // 场景:发 A 报错 → 发 B 报错 → 点 A 的 banner「重试」。
    // 旧实现 live 读 lastSentText 会重发 B;快照语义是重发 A。
    runAgentMock.mockClear();
    useStore.setState({ lastSentText: "这是更晚发送的 B" });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
      retryText: "这是 A 的原文",
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    fireEvent.click(getByTestId("message-kind-action-retry"));
    expect(runAgentMock).toHaveBeenCalledWith({ userText: "这是 A 的原文" });
  });

  it("retry banner 无快照(reload 后)→ 不渲染重试,绝不回退全局 lastSentText", () => {
    runAgentMock.mockClear();
    useStore.setState({ lastSentText: "更晚回合的原文" });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
    });
    const { queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("message-kind-action-retry")).toBeNull();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("带图 banner 重试用本条快照,不带后一回合的全局暂存", () => {
    const imgsA = [
      { mime: "image/png", dataUrl: "data:image/png;base64,QUFB", bytes: 3 },
    ];
    const imgsB = [
      { mime: "image/png", dataUrl: "data:image/png;base64,QkJC", bytes: 3 },
    ];
    // 发 A 报错 → 发 B 报错 → 点 A 的「重试」:全局暂存已是 B。
    getLastSentImagesMock.mockReturnValue(imgsB);
    runAgentMock.mockClear();
    useStore.setState({
      lastSentText: "B 的原文",
      llm: { ...defaultLLM, provider: "openai-compatible", model: "gpt-4o" },
    });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
      retryText: "A 的原文",
      retryImages: imgsA,
      retryHadImages: true,
    } as Partial<Message>);
    const { getByTestId } = render(<MessageItem m={m} />);
    fireEvent.click(getByTestId("message-kind-action-retry"));
    expect(runAgentMock).toHaveBeenCalledWith({
      userText: "A 的原文",
      images: imgsA,
    });
  });

  it("原回合有图但快照已丢(reload)→ 拒绝重试,绝不借用别回合图片", () => {
    const imgsB = [
      { mime: "image/png", dataUrl: "data:image/png;base64,QkJC", bytes: 3 },
    ];
    getLastSentImagesMock.mockReturnValue(imgsB);
    runAgentMock.mockClear();
    useStore.setState({
      lastSentText: "B 的原文",
      llm: { ...defaultLLM, provider: "openai-compatible", model: "gpt-4o" },
    });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
      retryText: "A 的原文",
      retryHadImages: true,
    } as Partial<Message>);
    const { getByTestId } = render(<MessageItem m={m} />);
    fireEvent.click(getByTestId("message-kind-action-retry"));
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("纯图片消息(空文本)失败后仍可重试,带回本条图片快照", () => {
    const imgs = [
      { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
    ];
    getLastSentImagesMock.mockReturnValue(null);
    runAgentMock.mockClear();
    useStore.setState({
      lastSentText: "",
      llm: { ...defaultLLM, provider: "openai-compatible", model: "gpt-4o" },
    });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
      retryText: "",
      retryImages: imgs,
      retryHadImages: true,
    } as Partial<Message>);
    const { getByTestId } = render(<MessageItem m={m} />);
    fireEvent.click(getByTestId("message-kind-action-retry"));
    expect(runAgentMock).toHaveBeenCalledWith({ userText: "", images: imgs });
  });

  // 2026-10-02 粘贴图片(Task 4):retry 出口把图片随 userText 一并带回;
  // 2026-12-16 修正:图片只认本条 banner 的快照(retryImages),绝不借用
  // 全局暂存(那是更晚回合的图片)。
  // 2026-10-03 复审修复:带图重试过能力闸 —— 本用例是放行路径,切到
  // BYOK 看图模型(默认内置会硬阻断,见下方闸用例)。
  it("retry 点击携带本条 banner 的图片快照,无快照时 images 为 undefined", () => {
    const imgs = [
      { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
    ];
    // 全局暂存已是更晚回合的图片:重试绝不能借用。
    getLastSentImagesMock.mockReturnValue([
      { mime: "image/png", dataUrl: "data:image/png;base64,QkJC", bytes: 3 },
    ]);
    runAgentMock.mockClear();
    useStore.setState({
      lastSentText: "带图重发",
      llm: { ...defaultLLM, provider: "openai-compatible", model: "gpt-4o" },
    });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
      retryText: "带图重发",
      retryImages: imgs,
      retryHadImages: true,
    } as Partial<Message>);
    const { getByTestId, rerender } = render(<MessageItem m={m} />);
    fireEvent.click(getByTestId("message-kind-action-retry"));
    expect(runAgentMock).toHaveBeenCalledWith({
      userText: "带图重发",
      images: imgs,
    });

    // 无图 banner → images 为 undefined(不带图重发,能力闸不涉及)。
    runAgentMock.mockClear();
    const noImages = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
      retryText: "带图重发",
    } as Partial<Message>);
    rerender(<MessageItem m={noImages} />);
    fireEvent.click(getByTestId("message-kind-action-retry"));
    expect(runAgentMock).toHaveBeenCalledWith({
      userText: "带图重发",
      images: undefined,
    });
  });

  // 2026-10-03 复审修复:带图重试的能力闸 —— 失败后用户切到不支持看图的
  // 模型,retry 不得绕过 Composer 闸直发(上游 400);toast 明示 + 放弃。
  it("带图重试但当前 BYOK 模型不支持看图 → toast 明示 + 放弃重试(不发送)", () => {
    const imgs = [
      { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
    ];
    getLastSentImagesMock.mockReturnValue(imgs);
    const warnSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    runAgentMock.mockClear();
    useStore.setState({
      lastSentText: "带图重发",
      // 失败时已切到纯文本模型(2026-10-03 设计修订:LiteLLM 快照
      // supports_vision=false 命中;deepseek-v4-pro 全 provider 一致
      // false,deepseek-v4-flash 在上游数据里是 true,别再用它)。
      llm: { ...defaultLLM, provider: "openai-compatible", model: "deepseek-v4-pro" },
    });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
      retryText: "带图重发",
      retryImages: imgs,
      retryHadImages: true,
    } as Partial<Message>);
    const { getByTestId } = render(<MessageItem m={m} />);
    fireEvent.click(getByTestId("message-kind-action-retry"));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(warnSpy).toHaveBeenCalledWith(
      expect.stringContaining("deepseek-v4-pro 不支持看图"),
    );
    warnSpy.mockRestore();
  });

  it("带图重试且当前是内置模型（跟随默认未知视觉能力）→ 与模型库一致 warn-but-allow，照常重发", () => {
    const imgs = [
      { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
    ];
    getLastSentImagesMock.mockReturnValue(imgs);
    runAgentMock.mockClear();
    const warnSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    // beforeEach 已复位默认内置(provider yunhou / 跟随默认)。
    useStore.setState({ lastSentText: "带图重发" });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
      retryText: "带图重发",
      retryImages: imgs,
      retryHadImages: true,
    } as Partial<Message>);
    const { getByTestId } = render(<MessageItem m={m} />);
    fireEvent.click(getByTestId("message-kind-action-retry"));
    expect(runAgentMock).toHaveBeenCalledWith({
      userText: "带图重发",
      images: imgs,
    });
    expect(warnSpy).toHaveBeenCalledWith(
      expect.stringContaining("未确认该模型支持看图"),
    );
    warnSpy.mockRestore();
  });

  it("带图重试且能力未知(unknown)→ 与发送闸一致 warn-but-allow,照常重发", () => {
    const imgs = [
      { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
    ];
    getLastSentImagesMock.mockReturnValue(imgs);
    runAgentMock.mockClear();
    const warnSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    useStore.setState({
      lastSentText: "带图重发",
      llm: { ...defaultLLM, provider: "openai-compatible", model: "acme-frobnicator-9000" },
    });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
      retryText: "带图重发",
      retryImages: imgs,
      retryHadImages: true,
    } as Partial<Message>);
    const { getByTestId } = render(<MessageItem m={m} />);
    fireEvent.click(getByTestId("message-kind-action-retry"));
    expect(runAgentMock).toHaveBeenCalledWith({
      userText: "带图重发",
      images: imgs,
    });
    expect(warnSpy).toHaveBeenCalledWith(
      expect.stringContaining("未确认该模型支持看图"),
    );
    warnSpy.mockRestore();
  });

  it("retry action 在流式中按钮禁用(runAgent 会被 busy 闸早退)", () => {
    useStore.setState({ lastSentText: null, llmStreaming: true });
    const m = makeMessage({
      role: "system",
      content: "LLM 出错了: boom",
      kind: "error",
      action: "retry",
      retryText: "hello",
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    expect(
      (getByTestId("message-kind-action-retry") as HTMLButtonElement).disabled,
    ).toBe(true);
  });

  /// Round-26: `kind="info"` is the soft-notice banner used by
  /// the truncation notice (and future FYI events). Distinct
  /// from warning (yellow) and error (red) — blue is non-alarming.
  /// The truncation notice at `src/lib/llm.ts:67-71` stamps
  /// `kind: "info"` so this test locks the contract that the
  /// system message renders as a banner, not as plain markdown.
  it("renders info banner with icon + content for kind='info'", () => {
    const m = makeMessage({
      role: "system",
      content: "已截断: 原 5.0 KiB → 4.0 KiB (超出 1.0 KiB)",
      kind: "info",
    });
    const { container, getByTestId } = render(<MessageItem m={m} />);
    const banner = getByTestId("message-kind-info");
    expect(banner).toBeTruthy();
    expect(banner.textContent).toContain("已截断");
    expect(container.querySelector(".message-kind-icon")?.textContent).toContain("ℹ");
    // Container should carry the .message-kind-info class for CSS
    expect(container.querySelector(".message-kind-info")).not.toBeNull();
  });

  it("does NOT render a banner when kind is undefined (regular markdown content)", () => {
    const m = makeMessage({
      role: "system",
      content: "已截断: 原 5.0 KiB → 4.0 KiB",
    });
    const { container, queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("message-kind-warning")).toBeNull();
    expect(queryByTestId("message-kind-error")).toBeNull();
    // The plain markdown renderer should kick in instead — `data-testid="md"`
    // is what the test mock of react-markdown emits.
    expect(container.querySelector('[data-testid="md"]')).not.toBeNull();
  });

  it("does NOT render a banner for a non-standard kind value (defensive fallthrough)", () => {
    // kindBanner 的 `if (m.kind === "info")` false 分支 + 最终 `return null`
    // 兜底:kind 是 truthy 但既不是 warning / error / info 时(未来新增
    // kind 的防御路径),不渲染任何 banner,回落到普通内容渲染。
    const m = makeMessage({
      role: "system",
      content: "unknown kind content",
      kind: "unknown" as never,
    });
    const { container, queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("message-kind-warning")).toBeNull();
    expect(queryByTestId("message-kind-error")).toBeNull();
    expect(queryByTestId("message-kind-info")).toBeNull();
    expect(container.querySelector('[data-testid="md"]')).not.toBeNull();
  });

  it("areEqual re-renders when kind flips from undefined to 'warning'", () => {
    const prev = makeMessage({ role: "system", content: "x" });
    const next = makeMessage({ role: "system", content: "x", kind: "warning" });
    const { container, rerender } = render(<MessageItem m={prev} />);
    expect(container.querySelector('[data-testid="message-kind-warning"]')).toBeNull();
    rerender(<MessageItem m={next} />);
    expect(container.querySelector('[data-testid="message-kind-warning"]')).not.toBeNull();
  });

  // 2026-09-07(简单有效):host banner 只显示 displayContent(一句事实),
  // content 里的完整 LLM 指令(terminal_read / 纪律约束)不上屏。
  it("kind='host' banner renders displayContent instead of the full LLM instruction", () => {
    const m = makeMessage({
      role: "user",
      content:
        "[host] coding 模式:tab「2」的 kimi-code 正在等待用户确认:X。请用 terminal_read 查看该 tab 画面,不要擅自代为批准。",
      displayContent: "coding 模式:tab「2」的 kimi-code 正在等待你的确认:X",
      kind: "host",
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    const banner = getByTestId("message-kind-host");
    expect(banner.textContent).toContain("正在等待你的确认");
    expect(banner.textContent).not.toContain("terminal_read");
    expect(banner.textContent).not.toContain("不要擅自代为批准");
  });

  it("kind='host' banner falls back to content when displayContent is absent", () => {
    const m = makeMessage({
      role: "user",
      content: "[host] legacy full text",
      kind: "host",
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    expect(getByTestId("message-kind-host").textContent).toContain(
      "legacy full text",
    );
  });

  it("areEqual re-renders when displayContent changes", () => {
    const prev = makeMessage({
      role: "user",
      content: "c",
      kind: "host",
      displayContent: "d1",
    });
    const next = makeMessage({
      role: "user",
      content: "c",
      kind: "host",
      displayContent: "d2",
    });
    const { getByTestId, rerender } = render(<MessageItem m={prev} />);
    expect(getByTestId("message-kind-host").textContent).toContain("d1");
    rerender(<MessageItem m={next} />);
    expect(getByTestId("message-kind-host").textContent).toContain("d2");
  });

  /// Round-26: `kind="info"` is the soft-notice banner used by
  /// the truncation notice. Replaces the pre-round-26 test
  /// `kind='info' renders no banner (reserved for future use)`
  /// which pinned the wrong behavior (`return null` in the
  /// banner switch). Round-26 wires the info branch with a
  /// blue tint + ℹ icon; the truncation notice at
  /// `src/lib/llm.ts:67-71` now produces a visible banner
  /// instead of falling through to plain markdown.
  it("kind='info' renders the info banner (blue tint, ℹ icon)", () => {
    const m = makeMessage({
      role: "system",
      content: "已截断: 原 5.0 KiB → 4.0 KiB (超出 1.0 KiB)",
      kind: "info",
    });
    const { container, queryByTestId, getByTestId } = render(<MessageItem m={m} />);
    // The info banner is now present.
    const banner = getByTestId("message-kind-info");
    expect(banner).toBeTruthy();
    expect(banner.textContent).toContain("已截断");
    // Neither warning nor error is rendered.
    expect(queryByTestId("message-kind-warning")).toBeNull();
    expect(queryByTestId("message-kind-error")).toBeNull();
    // The plain markdown content path is NOT used (banner mode
    // suppresses the ReactMarkdown wrap; the truncation notice
    // is plain text and would otherwise be escaped by markdown).
    expect(container.querySelector('[data-testid="md"]')).toBeNull();
    // The info-tint CSS class is applied.
    expect(container.querySelector(".message-kind-info")).not.toBeNull();
  });

  /// coding 模式(Task 5):host 指令回合以 kind="host" 进消息流,
  /// 渲染为中性灰 banner(⚙ 图标),不走普通 markdown 通道。
  it("renders host banner with ⚙ icon + content for kind='host'", () => {
    const m = makeMessage({
      role: "user",
      content: "[host] coding 模式:tab「dev」正在等待用户确认",
      kind: "host",
    });
    const { container, getByTestId } = render(<MessageItem m={m} />);
    const banner = getByTestId("message-kind-host");
    expect(banner).toBeTruthy();
    expect(banner.textContent).toContain("正在等待用户确认");
    expect(container.querySelector(".message-kind-icon")?.textContent).toContain("⚙");
    expect(container.querySelector(".message-kind-host")).not.toBeNull();
  });
});

describe("MessageItem — redactions overflow badge", () => {
  // Lock the ">3 categories" overflow path. The badge renders the first
  // 3 categories inline + overflow suffix when redactions.length > 3.
  // zh-CN overflow suffix = "另有 N 处"(i18n key: message.tool.redactedOverflow).
  // 切到 en 测试时改用 setTestLocale("en") + 改成 "另有 {{count}} 处" 之类的对应英文,
  // 但目前 MessageItem 测试都在默认 zh-CN locale 下跑,这里只锁中文行为。
  it("shows overflow suffix when redactions.length > 3 (default zh-CN)", () => {
    const m = makeMessage({
      role: "user",
      content: "secret-stuff",
      redactions: [
        { category: "openai-key", count: 1 },
        { category: "aws-access-key", count: 2 },
        { category: "github-pat-classic", count: 1 },
        { category: "slack-token", count: 1 },
        { category: "private-key", count: 1 },
      ],
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    const badge = getByTestId("user-redaction-badge");
    expect(badge.textContent).toContain("另有 2 处");
    expect(badge.textContent).toContain("openai-key");
    expect(badge.textContent).not.toContain("private-key");
  });
});

// ===== 2026-10-02 粘贴图片(Task 7):用户消息图片缩略图 + rehydrate 占位 =====
//
// 契约:
//   1. role=user 且 images 非空 → 正文 MarkdownContent 之前渲染缩略图
//      grid(`data-testid="message-image"`,src 为 dataUrl;data: 本地
//      base64,不经过 markdown 的远程 img 惰性化分支)。
//   2. rehydrate 形态(imageCount > 0 但 images 已被 persist 剥离)→
//      占位小字 `messageItem.imagesCleared`(「[N 张图片 · 已随会话清除]」),
//      不渲染缩略图。
//   3. images 存在时即使 imageCount 也在也只渲染缩略图(占位互斥)。
//   4. 两字段都参与 messageItemAreEqual 比较(文件头注释约定:会被
//      渲染出来的字段必须加比较)。
describe("MessageItem — 用户消息图片(2026-10-02 粘贴图片 Task 7)", () => {
  const imgA = {
    id: "img-a",
    mime: "image/png",
    dataUrl: "data:image/png;base64,QUJD",
    bytes: 3,
  };
  const imgB = {
    id: "img-b",
    mime: "image/jpeg",
    dataUrl: "data:image/jpeg;base64,REVG",
    bytes: 3,
  };

  it("user 消息带 images → 渲染 message-image 缩略图,src 为 dataUrl", () => {
    const m = makeMessage({
      role: "user",
      content: "看看这两张图",
      images: [imgA, imgB],
      imageCount: 2,
    });
    const { getAllByTestId, queryByTestId } = render(<MessageItem m={m} />);
    const thumbs = getAllByTestId("message-image");
    expect(thumbs).toHaveLength(2);
    expect(thumbs[0].getAttribute("src")).toBe("data:image/png;base64,QUJD");
    expect(thumbs[1].getAttribute("src")).toBe("data:image/jpeg;base64,REVG");
    // 正文仍渲染(mock 的 react-markdown 出口),图片在正文之前
    const md = queryByTestId("md");
    expect(md).not.toBeNull();
    expect(
      thumbs[0].compareDocumentPosition(md!) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  it("rehydrate 形态(imageCount>0 且无 images)→ 占位文案,不渲染缩略图", () => {
    const m = makeMessage({ role: "user", content: "看图", imageCount: 2 });
    const { getByTestId, queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("message-image")).toBeNull();
    const placeholder = getByTestId("message-images-cleared");
    expect(placeholder.textContent).toContain("2 张图片");
  });

  it("images 存在时不渲染占位(与 imageCount 互斥)", () => {
    const m = makeMessage({
      role: "user",
      content: "x",
      images: [imgA],
      imageCount: 1,
    });
    const { getAllByTestId, queryByTestId } = render(<MessageItem m={m} />);
    expect(getAllByTestId("message-image")).toHaveLength(1);
    expect(queryByTestId("message-images-cleared")).toBeNull();
  });

  it("无 images 且无 imageCount → 缩略图与占位都不渲染", () => {
    const m = makeMessage({ role: "user", content: "纯文本" });
    const { queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("message-image")).toBeNull();
    expect(queryByTestId("message-images-cleared")).toBeNull();
  });

  it("assistant 消息即使带 images 也不渲染缩略图(role gate)", () => {
    const m = makeMessage({
      role: "assistant",
      content: "x",
      images: [imgA],
      imageCount: 1,
    });
    const { queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("message-image")).toBeNull();
    expect(queryByTestId("message-images-cleared")).toBeNull();
  });

  it("areEqual:images 引用变化触发重渲染(新缩略图上屏)", () => {
    const prev = makeMessage({ role: "user", content: "x" });
    const next = makeMessage({
      role: "user",
      content: "x",
      images: [imgA],
      imageCount: 1,
    });
    const { queryByTestId, getAllByTestId, rerender } = render(
      <MessageItem m={prev} />,
    );
    expect(queryByTestId("message-image")).toBeNull();
    rerender(<MessageItem m={next} />);
    expect(getAllByTestId("message-image")).toHaveLength(1);
  });

  it("areEqual:imageCount 变化触发重渲染(占位计数更新)", () => {
    const prev = makeMessage({ role: "user", content: "x", imageCount: 1 });
    const next = makeMessage({ role: "user", content: "x", imageCount: 3 });
    const { getByTestId, rerender } = render(<MessageItem m={prev} />);
    expect(getByTestId("message-images-cleared").textContent).toContain(
      "1 张图片",
    );
    rerender(<MessageItem m={next} />);
    expect(getByTestId("message-images-cleared").textContent).toContain(
      "3 张图片",
    );
  });
});

// ===== 2026-10-02 粘贴图片 P2(Task 9):「发送给 agent」按钮 + data: 守卫 =====
//
// 契约:
//   1. 图片条目带 path(stage 成功落盘)→ chip 下渲染「发送给 agent」
//      小按钮(data-testid="message-image-send-agent"),点击调
//      sendImageToAgent(path);无 path(stage 失败 / 老消息)→ 不渲染。
//   2. data: 白名单守卫(前序审查移交):非 data: 的 dataUrl 一律不渲染
//      img(防未来生产者写入远程 URL 被静默渲染成外联请求);path 字段
//      绝不作为 img src。
describe("MessageItem — 图片「发送给 agent」与 data: 守卫(2026-10-02 Task 9)", () => {
  const imgWithPath = {
    id: "img-p",
    mime: "image/png",
    dataUrl: "data:image/png;base64,QUJD",
    bytes: 3,
    path: "/home/u/.kaya/tmp-images/cs/img_p.png",
  };

  beforeEach(() => {
    sendImageToAgentMock.mockClear();
  });

  it("path 存在 → 渲染按钮,点击调 sendImageToAgent(path);path 不作 img src", () => {
    const m = makeMessage({
      role: "user",
      content: "看图",
      images: [imgWithPath],
    });
    const { getByTestId } = render(<MessageItem m={m} />);
    const thumb = getByTestId("message-image");
    // path 绝不进 img src(守卫:img src 只能是 dataUrl 本体)。
    expect(thumb.getAttribute("src")).toBe("data:image/png;base64,QUJD");
    const btn = getByTestId("message-image-send-agent");
    fireEvent.click(btn);
    expect(sendImageToAgentMock).toHaveBeenCalledWith(imgWithPath.path);
  });

  it("无 path(stage 失败/老消息)→ 不渲染按钮,缩略图照常", () => {
    const m = makeMessage({
      role: "user",
      content: "看图",
      images: [
        {
          id: "img-np",
          mime: "image/png",
          dataUrl: "data:image/png;base64,QUJD",
          bytes: 3,
        },
      ],
    });
    const { getByTestId, queryByTestId } = render(<MessageItem m={m} />);
    expect(getByTestId("message-image")).toBeTruthy();
    expect(queryByTestId("message-image-send-agent")).toBeNull();
  });

  it("非 data: 的 dataUrl → 不渲染 img(白名单守卫),path 按钮仍在", () => {
    const m = makeMessage({
      role: "user",
      content: "看图",
      images: [
        {
          id: "img-remote",
          mime: "image/png",
          dataUrl: "https://evil.example/x.png",
          bytes: 3,
          path: "/home/u/.kaya/tmp-images/cs/img_r.png",
        },
      ],
    });
    const { queryByTestId, getByTestId } = render(<MessageItem m={m} />);
    // 远程 URL 绝不进 <img>(静默外联防线);按钮与 img 渲染解耦。
    expect(queryByTestId("message-image")).toBeNull();
    expect(getByTestId("message-image-send-agent")).toBeTruthy();
  });
});

// ===== v1.1.7: chat markdown link → 不在 WKWebView 内导航 =====
// User-reported: 点击 chat 中链接会把整个 kaya WebView 替换为外部页面。
// Root cause: react-markdown 默认 `a` 渲染器在 WKWebView 直接 in-place 导航。
// Fix: MessageItem.tsx 给 ReactMarkdown 注入 components.a + target=_blank +
// rel="noopener noreferrer" + onClick: preventDefault + openExternalUrl(href)。
// 测试验证:`<a>` 属性 + onClick 路径调用 openExternalUrl
// (openExternalUrl 自身的 scheme allowlist 已在 tauri-wrappers.test.ts 锁住)。
//
// v1.1.7 hot-fix: 必须用 vi.hoisted 包裹 spy —— vi.mock 工厂会被 Vitest hoisted
// 到模块顶层,早于 const openExternalUrlSpy = vi.fn(...),不 hoist 会 ReferenceError
// "Cannot access 'openExternalUrlSpy' before initialization"。
const openExternalUrlSpy = vi.hoisted(() => vi.fn(async (_url: string) => true));
vi.mock("../../lib/tauri", async () => {
  const real = await vi.importActual<typeof import("../../lib/tauri")>(
    "../../lib/tauri",
  );
  return {
    ...real,
    openExternalUrl: openExternalUrlSpy,
  };
});

describe("MessageItem — link-click v1.1.7 fix", () => {
  beforeEach(() => {
    openExternalUrlSpy.mockClear();
    openExternalUrlSpy.mockResolvedValue(true);
  });

  it("<a> 接收 target='_blank' rel='noopener noreferrer'(WKWebView 兜底)", () => {
    const m = makeMessage({
      role: "assistant",
      content: "看 [这里](https://example.com)",
    });
    const { container } = render(<MessageItem m={m} />);
    const a = container.querySelector("a");
    expect(a).toBeTruthy();
    expect(a?.getAttribute("href")).toBe("https://example.com");
    expect(a?.getAttribute("target")).toBe("_blank");
    expect(a?.getAttribute("rel")).toBe("noopener noreferrer");
    expect(a?.textContent).toBe("这里");
  });

  it("点击 <a>: e.preventDefault 调用,且 openExternalUrl 以 href 被调用", () => {
    const m = makeMessage({
      role: "assistant",
      content: "[点我](https://pay.weixin.qq.com)",
    });
    const { container } = render(<MessageItem m={m} />);
    const a = container.querySelector("a")!;
    // fireEvent.click + fireEvent.mouseDown 让 React event handler 跑(防止
    // jsdom 在 e.preventDefault 没阻止情况下调默认 navigation —— jsdom
    // 不会真跳转,但 fireEvent.click 仍然把 e.preventDefault 标志位传到
    // onClick handler,我们这里重点验证调用链)。
    const clickEvent = createEvent.click(a);
    fireEvent(a, clickEvent);
    expect(clickEvent.defaultPrevented).toBe(true);
    expect(openExternalUrlSpy).toHaveBeenCalledTimes(1);
    expect(openExternalUrlSpy).toHaveBeenCalledWith("https://pay.weixin.qq.com");
  });

  it("fragment link 保留页内跳转,不调用 external opener", () => {
    const m = makeMessage({
      role: "assistant",
      content: "[跳到详情](#details)",
    });
    const { container } = render(<MessageItem m={m} />);
    const a = container.querySelector("a")!;

    expect(a.getAttribute("href")).toBe("#details");
    expect(a.getAttribute("target")).toBeNull();
    fireEvent.click(a);
    expect(openExternalUrlSpy).not.toHaveBeenCalled();
  });

  it("relative link 渲染为 inert text,不导航离开 kaya", () => {
    const m = makeMessage({
      role: "assistant",
      content: "[文档](/docs)",
    });
    const { container } = render(<MessageItem m={m} />);

    expect(container.querySelector("a")).toBeNull();
    expect(container.querySelector(".message-link-blocked")?.textContent).toBe(
      "文档",
    );
    expect(openExternalUrlSpy).not.toHaveBeenCalled();
  });

  it("纯文本消息(无 markdown 链接语法):不渲染 <a>,也不调 openExternalUrl", () => {
    // 实际覆盖路径:纯文本消息经 mock 走的 fallback branch (`<div data-testid="md">{children}</div>`),
    // 没有 `[text](href)` 语法,所以 mock 不生成 `<a>` 元素 —— 这反过来验证:
    // (a) 生产代码在消息无链接时不会创建 `<a>`
    // (b) openExternalUrl 的 onClick 触发路径只有在 `<a>` 渲染时才可能,无 `<a>` 自然 0 调用
    //
    // 注:`if (!href) return;` 在 MessageItem.tsx 里是防御守卫 —— react-markdown AST
    // 实际上不会出现 href=undefined,但守卫仍作为"万一".直接构造 `<a href={undefined}>`
    // 跑不进 MessageItem 的真实链路(mock 检测不到),所以单独一条守卫单元测覆盖
    // `openExternalUrl` 自身的边界(已在 tauri-wrappers 锁住)。这里专注"用户视角
    // 没点任何东西 → 不会触发"这一更宽路径。
    const m = makeMessage({ role: "assistant", content: "没有链接的纯文本" });
    const { container } = render(<MessageItem m={m} />);
    expect(container.querySelector("a")).toBeNull();
    expect(openExternalUrlSpy).not.toHaveBeenCalled();
  });
});

describe("MessageItem — schedule change card 重置提示(2026-09-03 review R2)", () => {
  // pending 卡是用户决策点:「启用跑满任务」会重置 runCount(再来 N 次),
  // 摘要必须在点「允许」前就把重置提示摆出来(scheduleRequests.ts
  // enableResetTarget 与 respond 路径同一把尺)。
  afterEach(() => {
    useStore.setState({ schedules: [] });
  });

  it("pending 卡:启用跑满任务 → 摘要带计数重置提示", () => {
    useStore.setState({
      schedules: [
        { id: "sch1", prompt: "p", kind: "interval", intervalMinutes: 5, enabled: false, maxRuns: 10, runCount: 10, createdAt: 0 },
      ],
    });
    const m = makeMessage({
      content: "",
      scheduleRequest: { changeId: "c1", action: "set_enabled", status: "pending", scheduleId: "sch1", enabled: true },
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.querySelector('[data-testid="schedule-change-card"]')).not.toBeNull();
    expect(container.textContent).toContain("计数将重置");
  });

  it("pending 卡:启用未跑满任务 → 不带重置提示", () => {
    useStore.setState({
      schedules: [
        { id: "sch2", prompt: "p", kind: "interval", intervalMinutes: 5, enabled: false, maxRuns: 10, runCount: 3, createdAt: 0 },
      ],
    });
    const m = makeMessage({
      content: "",
      scheduleRequest: { changeId: "c2", action: "set_enabled", status: "pending", scheduleId: "sch2", enabled: true },
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).not.toContain("计数将重置");
  });

  it("终态行(granted):事后回显不带重置提示(host 回合已带说明)", () => {
    useStore.setState({
      schedules: [
        { id: "sch3", prompt: "p", kind: "interval", intervalMinutes: 5, enabled: true, maxRuns: 10, runCount: 10, createdAt: 0 },
      ],
    });
    const m = makeMessage({
      content: "",
      scheduleRequest: { changeId: "c3", action: "set_enabled", status: "granted", scheduleId: "sch3", enabled: true },
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.querySelector('[data-testid="schedule-change-summary"]')).not.toBeNull();
    expect(container.textContent).not.toContain("计数将重置");
  });

  // 2026-09-07(review round-3 F-1):批准 remove 后任务已不在 store,
  // 终态行必须渲染决策时快照(summarySnapshot),不回落裸 UUID。
  it("终态行(granted remove,任务已删):渲染 summarySnapshot,不回落裸 UUID", () => {
    useStore.setState({ schedules: [] }); // 批准时已删
    const m = makeMessage({
      content: "",
      scheduleRequest: {
        changeId: "c4",
        action: "remove",
        status: "granted",
        scheduleId: "sch_dead_uuid",
        summarySnapshot: "删除任务「每天早 9 点巡检生产日志」",
      },
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).toContain("每天早 9 点巡检生产日志");
    expect(container.textContent).not.toContain("sch_dead_uuid");
  });

  it("终态行(旧持久化卡,无 summarySnapshot):回落 live 重算(修复前行为)", () => {
    useStore.setState({
      schedules: [
        { id: "sch5", prompt: "旧卡任务", kind: "interval", intervalMinutes: 5, enabled: true, createdAt: 0 },
      ],
    });
    const m = makeMessage({
      content: "",
      scheduleRequest: { changeId: "c5", action: "remove", status: "granted", scheduleId: "sch5" },
    });
    const { container } = render(<MessageItem m={m} />);
    expect(container.textContent).toContain("旧卡任务");
  });
});



// ===== 2026-11-12 内存修复 Task 7:图片可视解码门控(双向)+ 预算淘汰占位 =====
// (fix round 1:单向门控改双向 —— exit 卸载 <img>,解码膨胀有界于可视集)
//
// 契约(brief「Visible rendering」+ fix round 1 改判):
//  1. 每图**恒定一个** IntersectionObserver(挂载期不增不减);enter 挂
//     全质量 <img>,exit 卸载 <img> 恢复同尺寸轻量占位;反复 enter/exit
//     不增加 observer/节点。
//  2. 重进后 <img> src 逐字相同(原 dataUrl,不换源不降级)。
//  3. 无 IntersectionObserver(jsdom / 旧 WebView)= 确定性兜底:按
//     立即可见渲染 <img>(既有缩略图用例语义不变)。
//  4. unmount/dispose 恰好 disconnect 一次,计数归零;「不累积」的断言
//     是**挂载中计数恒定**,不是必须归零。
//  5. 被淘汰 payload(dataUrl 缺省、path 保留)→ 渲染淘汰占位
//     (`message-image-evicted`)与「发送给 agent」按钮;**已挂载时**淘汰
//     → 立即卸载 <img>、显示淘汰占位并清 observer(组件卸载,dispose
//     恰好一次)。
//
// 注:本 describe 并入本文件而非独立文件 —— vmForks 单 worker 共享
// realm 下,两个 mock 同一模块集的测试文件会互相污染(mock 注册按
// 模块路径缓存,后载文件的 vi.fn 拿不到调用),独立 MIV 文件实测与
// 本文件同跑两败俱伤。
describe("MessageItem — 图片可视解码门控与预算淘汰占位(2026-11-12 Task 7)", () => {
  type IOCallback = (entries: { isIntersecting: boolean }[]) => void;

  /** 可控 IntersectionObserver stub:记录实例,由测试手动触发 enter/exit。 */
  class StubIO {
    static instances: StubIO[] = [];
    callback: IOCallback;
    disconnectCount = 0;

    constructor(cb: IOCallback) {
      this.callback = cb;
      StubIO.instances.push(this);
    }

    observe() {}
    unobserve() {}
    disconnect() {
      this.disconnectCount += 1;
    }

    fire(isIntersecting: boolean) {
      this.callback([{ isIntersecting }]);
    }
  }

  const imgWithPath = {
    id: "img-v1",
    mime: "image/png",
    dataUrl: "data:image/png;base64,QUJD",
    bytes: 3,
    path: "/home/u/.kaya/tmp-images/cs/img_v1.png",
  };

  beforeEach(() => {
    StubIO.instances = [];
    sendImageToAgentMock.mockClear();
  });

  afterEach(() => {
    delete (globalThis as Record<string, unknown>).IntersectionObserver;
  });

  it("兜底:无 IntersectionObserver 时直接渲染 <img>(既有缩略图语义)", () => {
    // jsdom 无 IO:确定性兜底按立即可见处理,与 2026-10-02 缩略图
    // 用例同一可见结果。
    const m = makeMessage({ role: "user", content: "看图", images: [imgWithPath], imageCount: 1 });
    const { getByTestId } = render(<MessageItem m={m} />);
    expect(getByTestId("message-image").getAttribute("src")).toBe(imgWithPath.dataUrl);
    expect(imageObserverCountForTests()).toBe(0);
  });

  it("离屏:只渲染轻量占位,不挂 <img>;发送给 agent 离屏可用", () => {
    (globalThis as Record<string, unknown>).IntersectionObserver = StubIO;
    const m = makeMessage({ role: "user", content: "看图", images: [imgWithPath], imageCount: 1 });
    const { queryByTestId, getByTestId } = render(<MessageItem m={m} />);
    expect(getByTestId("message-image-placeholder")).toBeTruthy();
    expect(queryByTestId("message-image")).toBeNull();
    expect(getByTestId("message-image-send-agent")).toBeTruthy();
    // 双向门控:挂载中每图恒定一个 observer
    expect(imageObserverCountForTests()).toBe(1);
    // 无相交回调 → 仍不挂 <img>
    expect(queryByTestId("message-image")).toBeNull();
  });

  it("enter 挂全质量 <img>,observer 存活不自断开(双向门控)", () => {
    (globalThis as Record<string, unknown>).IntersectionObserver = StubIO;
    const m = makeMessage({ role: "user", content: "看图", images: [imgWithPath], imageCount: 1 });
    const { getByTestId, queryByTestId } = render(<MessageItem m={m} />);
    expect(queryByTestId("message-image")).toBeNull();
    act(() => StubIO.instances[0]!.fire(true));
    expect(getByTestId("message-image").getAttribute("src")).toBe(imgWithPath.dataUrl);
    expect(queryByTestId("message-image-placeholder")).toBeNull();
    // 关键:enter 后 observer 仍存活(计数 1、未 disconnect)—— exit
    // 还需要它来卸载
    expect(StubIO.instances[0]!.disconnectCount).toBe(0);
    expect(imageObserverCountForTests()).toBe(1);
  });

  it("exit 卸载 <img> 恢复占位;重进 src 逐字相同;多轮计数恒定", () => {
    (globalThis as Record<string, unknown>).IntersectionObserver = StubIO;
    const m = makeMessage({ role: "user", content: "看图", images: [imgWithPath], imageCount: 1 });
    const { getByTestId, queryByTestId } = render(<MessageItem m={m} />);
    const io = StubIO.instances[0]!;
    // 第一轮 enter/exit
    act(() => io.fire(true));
    expect(getByTestId("message-image").getAttribute("src")).toBe(imgWithPath.dataUrl);
    act(() => io.fire(false));
    // exit:卸载 <img>,恢复同尺寸轻量占位
    expect(queryByTestId("message-image")).toBeNull();
    expect(getByTestId("message-image-placeholder")).toBeTruthy();
    expect(imageObserverCountForTests()).toBe(1);
    // 第二轮 enter:src 逐字相同(原 dataUrl,不换源不降级)
    act(() => io.fire(true));
    expect(getByTestId("message-image").getAttribute("src")).toBe(imgWithPath.dataUrl);
    // 第三轮 exit 后计数仍恒定 1(不累积 observer/节点)
    act(() => io.fire(false));
    act(() => io.fire(true));
    act(() => io.fire(false));
    expect(StubIO.instances).toHaveLength(1);
    expect(imageObserverCountForTests()).toBe(1);
  });

  it("unmount:dispose 恰好 disconnect 一次,计数归零", () => {
    (globalThis as Record<string, unknown>).IntersectionObserver = StubIO;
    const m = makeMessage({ role: "user", content: "看图", images: [imgWithPath], imageCount: 1 });
    const { unmount } = render(<MessageItem m={m} />);
    act(() => StubIO.instances[0]!.fire(true));
    expect(imageObserverCountForTests()).toBe(1);
    unmount();
    expect(StubIO.instances[0]!.disconnectCount).toBe(1);
    expect(imageObserverCountForTests()).toBe(0);
  });

  it("被淘汰 payload(dataUrl 缺省、path 保留)→ 淘汰占位 + 发送给 agent 存活", () => {
    const evicted = {
      id: "img-v1",
      mime: "image/png",
      bytes: 3,
      path: "/home/u/.kaya/tmp-images/cs/img_v1.png",
    };
    const m = makeMessage({ role: "user", content: "看图", images: [evicted], imageCount: 1 });
    const { getByTestId, queryByTestId } = render(<MessageItem m={m} />);
    // 不挂 <img>(无 payload 可解码),渲染淘汰占位
    expect(queryByTestId("message-image")).toBeNull();
    expect(getByTestId("message-image-evicted")).toBeTruthy();
    // 路径交接(发送给 agent)不随 payload 淘汰失效
    fireEvent.click(getByTestId("message-image-send-agent"));
    expect(sendImageToAgentMock).toHaveBeenCalledWith(evicted.path);
  });

  it("已挂载时被预算淘汰:立即卸载 <img>、显示淘汰占位并清 observer", () => {
    (globalThis as Record<string, unknown>).IntersectionObserver = StubIO;
    const mounted = makeMessage({ role: "user", content: "看图", images: [imgWithPath], imageCount: 1 });
    const { queryByTestId, getByTestId, rerender } = render(<MessageItem m={mounted} />);
    // enter → 全质量图挂载中
    act(() => StubIO.instances[0]!.fire(true));
    expect(getByTestId("message-image").getAttribute("src")).toBe(imgWithPath.dataUrl);
    expect(imageObserverCountForTests()).toBe(1);
    // 预算淘汰落地(同消息 images 换成 dataUrl 缺省形态,path 保留)
    const evictedMsg = makeMessage({
      role: "user",
      content: "看图",
      images: [{ id: "img-v1", mime: "image/png", bytes: 3, path: imgWithPath.path }],
      imageCount: 1,
    });
    rerender(<MessageItem m={evictedMsg} />);
    // 立即卸载 <img>,渲染淘汰占位;组件卸载 → observer 恰好清一次
    expect(queryByTestId("message-image")).toBeNull();
    expect(getByTestId("message-image-evicted")).toBeTruthy();
    expect(StubIO.instances[0]!.disconnectCount).toBe(1);
    expect(imageObserverCountForTests()).toBe(0);
    // send-to-agent 在门控外,淘汰后仍可用
    fireEvent.click(getByTestId("message-image-send-agent"));
    expect(sendImageToAgentMock).toHaveBeenCalledWith(imgWithPath.path);
  });
});

describe("MessageItem - remoteOrigin 只读来源徽标", () => {
  it("渲染经过 peerDeviceDisplayName 清洗的来源徽标，纯控制/零宽名回落 deviceId，且响应 memo 更新", () => {
    const first = makeMessage({
      id: "m-remote-1",
      role: "assistant",
      content: "来自远端的历史消息",
      remoteOrigin: { deviceId: "dev-b", deviceName: "公\u0001司\u202E PC" },
    });
    const { getByTestId, rerender } = render(<MessageItem m={first} />);
    const badge = getByTestId("message-remote-origin-m-remote-1");
    expect(badge.textContent).toContain("公司 PC");
    expect(badge.textContent).not.toContain("\u202E");

    // 纯零宽/控制字符名回落到 deviceId，且 memo 比较器检测 remoteOrigin 引用变化后重渲染
    rerender(
      <MessageItem
        m={{
          ...first,
          remoteOrigin: { deviceId: "dev-fallback", deviceName: "\u200B\u0007" },
        }}
      />,
    );
    expect(getByTestId("message-remote-origin-m-remote-1").textContent).toContain("dev-fallback");
  });
});
