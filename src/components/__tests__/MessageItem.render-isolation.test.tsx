// Render-isolation 回归测试 —— 锁住 thinking 阶段 UI 卡顿的根因修复
//
// 背景:DeepSeek reasoner / o-series thinking 阶段 reasoning-delta 30-100 t/s,
// Rust 端按 50ms 批量上抛事件(crates/kaya-core/src/llm/events.rs 的
// BATCH_INTERVAL_MS;前端没有 rAF 节流),store 写入 ~20Hz,每次 store.messages
// 都是全新数组 → Chat 重渲染 → 所有 MessageItem 被调用 → 每个 MessageItem 的
// <ReactMarkdown> 元素每批重新创建。react-markdown v10 内部没 memo,意味着
// 每批都重跑 unified(remark/rehype)pipeline 解析 markdown。
//
// 历史里若已有 N 条带大段 markdown(表格/代码块)的旧消息,N 条 markdown
// 每批 reparse,主线程被打满 → UI 冻死。
//
// 修复策略(分三层,本测试覆盖这三层):
//   [1] MessageItem 加 React.memo + 自定义 areEqual,忽略 m.reasoning 字段
//       —— 历史消息(m.content/toolCalls 都没变)整条 bail,markdown 不再
//       被重解析。
//   [2] ReasoningBlock 改为按 messageId narrow subscribe,自己订阅
//       m.reasoning,跟 MessageItem 解耦 —— 正在 thinking 的那条 message
//       即使 reasoning 在更新,它的 MessageItem 也不重渲染(memo bail),
//       ReactMarkdown 不重跑;只有 ReasoningBlock 自己每批更新一次字数。
//   [3] MarkdownContent 稳定前缀分块 + MarkdownBlock memo —— 正在流式输出
//       的那条 message content 每个 50ms 批次都在涨,memo 挡不住它;分块
//       后 sealed 块(空行边界之前、围栏已闭合的内容)不再重解析,只有尾部
//       in-progress 块随 delta 重跑 pipeline。因此一条多段 markdown 消息会
//       mount *多个* ReactMarkdown 实例(每块一个),下方的 initial 计数
//       断言的是块数,不再是"每条消息恰好 1 次"。
//
// 测点:mock react-markdown 后数它被调用次数 —— 等于 markdown 真正被
// reparse 的次数。修复前历史消息每帧 +N,修复后 0;流式消息每个 delta
// 只 +1(尾部块),与已累积的 sealed 块数无关。

import { describe, it, expect, vi, beforeEach } from "vitest";
import React from "react";
import { render, act } from "@testing-library/react";
import { useStore } from "../../lib/store";

// Mock react-markdown:数它被调用多少次。这是 thinking 卡顿最贵的那一步,
// 锁住它 = 锁住 UI 不卡。
const markdownCalls = vi.fn<(args: { children: React.ReactNode }) => null>();
vi.mock("react-markdown", () => ({
  default: (props: { children: React.ReactNode }) => {
    markdownCalls(props);
    return <div data-testid="md">{props.children}</div>;
  },
}));
// remark-gfm 只是个 plugin object,不需要真实实现
vi.mock("remark-gfm", () => ({ default: () => () => {} }));

// 静态 import 必须放在 vi.mock 之后(vitest hoists vi.mock 到顶,但显式
// 顺序更清晰)
import { MessageItem } from "../MessageItem";

beforeEach(() => {
  markdownCalls.mockClear();
  useStore.setState({ messages: [] });
});

/**
 * 一个最小的 Chat 行为复刻:订阅整个 messages,渲染 MessageItem 列表 ——
 * 等价于 Chat.tsx 里的 `messages.map(m => <MessageItem m={m} />)` 路径,
 * 但不引入 Composer/listen 副作用。
 */
function TestList() {
  const messages = useStore((s) => s.messages);
  return (
    <>
      {messages.map((m) => (
        <MessageItem key={m.id} m={m} />
      ))}
    </>
  );
}

describe("MessageItem render isolation —— thinking 阶段不重 reparse 历史 markdown", () => {
  it("appendReasoning 到 msg B 后,msg A 的 ReactMarkdown 不重新调用 (修复 [1] 锁住)", () => {
    // 历史:msg A 带较长 markdown(表格 + 代码块),msg B 是这次刚 push 的
    // assistant 占位,content 还空。msg A 的 id 不需要捕获 —— 不会用到。
    useStore.getState().pushMessage({
      role: "assistant",
      content: "# 历史回复\n\n| 命令 | 端口 |\n| --- | --- |\n| dev | 5173 |\n\n```ts\nconsole.log('a')\n```",
    });
    const idB = useStore.getState().pushMessage({ role: "assistant", content: "" });

    render(<TestList />);

    // 初始渲染:只有 msg A 有 content,msg B content 空
    // (MessageItem 内 `m.content && ...` 短路掉)。msg A 的 content 有
    // 两个空行边界 → 分成 3 块(标题 / 表格 / 代码围栏),每块 mount
    // 一个 ReactMarkdown → initial = 3(修复 [3] 后是"块数"而非 1)。
    const initial = markdownCalls.mock.calls.length;
    expect(initial).toBe(3);

    // 模拟 thinking 阶段 60 批 reasoning 增量(Rust 50ms 批量 ≈ 20Hz,
    // 这里 60 次就够;关键不是次数,是"历史 markdown 不该跟着 reparse")
    for (let i = 0; i < 60; i++) {
      act(() => {
        useStore.getState().appendReasoning(idB, "x");
      });
    }

    // CRITICAL: 修复前 markdownCalls 会涨 60(msg A 每批 reparse);
    // 修复后等于 initial(msg A 整条 memo bail)
    expect(markdownCalls.mock.calls.length).toBe(initial);

    // 自检:state 上 reasoning 确实更新了(否则测试本身没生效)
    const msgB = useStore.getState().messages.find((m) => m.id === idB);
    expect(msgB?.reasoning).toBe("x".repeat(60));
  });

  it("appendReasoning 到 msg B 自己,msg B 的 ReactMarkdown 也不重新调用 (修复 [2] 锁住)", () => {
    // 只有一条 msg B,已经有 content(模拟 thinking 跟流式 text 并行的情况:
    // content 还没变,但 reasoning 在涨)
    const idB = useStore.getState().pushMessage({
      role: "assistant",
      content: "# 已经有内容的 B\n\n```python\nprint('b')\n```",
    });

    render(<TestList />);

    const initial = markdownCalls.mock.calls.length;
    expect(initial).toBe(2); // msg B 初次渲染:空行边界 → 2 块(标题 / 代码围栏)

    for (let i = 0; i < 60; i++) {
      act(() => {
        useStore.getState().appendReasoning(idB, "x");
      });
    }

    // [2] 的核心断言:即使是"正在思考的那条"自己,只要 content 没变,
    // markdown 就不应该被重 parse。修复 [1] 单做不够 —— msg B 的 m 引用
    // 跟着 reasoning 变了,默认 shallow memo 会 bail 不掉;必须 areEqual
    // 忽略 reasoning 字段,且 ReasoningBlock 走自己的 narrow selector。
    expect(markdownCalls.mock.calls.length).toBe(initial);
  });

  it("content 真变化时 markdown 必须重新调用 (memo 不能误 bail)", () => {
    // 防御性:确保 areEqual 自定义不会把 content 也忽略掉了
    const idB = useStore.getState().pushMessage({ role: "assistant", content: "hi" });
    render(<TestList />);
    const initial = markdownCalls.mock.calls.length;
    expect(initial).toBe(1);

    act(() => {
      useStore.getState().appendToMessage(idB, " world");
    });

    // content 变了 → markdown 必须重 parse
    expect(markdownCalls.mock.calls.length).toBe(initial + 1);
  });

  it("toolCalls 变化时 MessageItem 必须真重渲染 (tool card 出现在 DOM)", () => {
    // 修复 [3] 之前,本测试用 markdownCalls 计数当"MessageItem 重渲染了"
    // 的代理;分块 memo 之后,content 没变 → MarkdownBlock 直接 bail,
    // markdown 不会(也不需要)因 toolCalls 变化而重解析 —— 这正是优化
    // 意图。改为直接断言重渲染的可见结果:tool card 出现在 DOM 里。
    // store state 变了但 DOM 没变 = 组件被 memo 误吞,这条会 fail,CI 拦住。
    const id = useStore
      .getState()
      .pushMessage({ role: "assistant", content: "# msg with content" });
    const { container } = render(<TestList />);
    expect(container.querySelector(".tc-block")).toBeNull();

    act(() => {
      useStore.getState().setToolCall(id, {
        id: "tc-1",
        name: "run_shell",
        args: { command: "ls" },
        status: "running",
        startedAt: 0,
      });
    });

    // toolCalls 引用变化 → areEqual 返 false → MessageItem 重渲染 →
    // tool card 挂载。顺带验证 markdown 确实没被重 parse(content 没变)。
    expect(container.querySelector(".tc-block")).not.toBeNull();
    expect(container.textContent).toContain("run_shell");
    expect(markdownCalls.mock.calls.length).toBe(1);
    // 顺带自检:store 也真改了
    const msg = useStore.getState().messages.find((m) => m.id === id);
    expect(msg?.toolCalls?.length).toBe(1);
  });

  it("流式 delta:sealed 块不重解析,每个 delta 只重跑尾部块 (修复 [3] 锁住)", () => {
    // 模拟正在流式输出的 assistant 消息:已经有一个 sealed 段落(空行
    // 边界),第二段还在增长。
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: "第一段完成。\n\n第二段开头",
    });
    render(<TestList />);
    // 2 块:sealed "第一段完成。\n\n" + 尾部 "第二段开头"
    const initial = markdownCalls.mock.calls.length;
    expect(initial).toBe(2);

    // delta 落在尾部块内:只有尾部块重解析(+1),sealed 块 memo bail
    act(() => {
      useStore.getState().appendToMessage(id, "，继续增长");
    });
    expect(markdownCalls.mock.calls.length).toBe(initial + 1);

    // delta 跨过空行边界:旧尾部块内容变化(+1),新尾部块 mount(+1);
    // sealed 的 "第一段完成。\n\n" 仍不重解析
    act(() => {
      useStore.getState().appendToMessage(id, "\n\n第三段");
    });
    expect(markdownCalls.mock.calls.length).toBe(initial + 3);

    // 继续追加:两个 sealed 块都不再参与,仍然只 +1
    act(() => {
      useStore.getState().appendToMessage(id, " abc");
    });
    expect(markdownCalls.mock.calls.length).toBe(initial + 4);
  });

  it("流式 delta:已累积大量 sealed 块时,单 delta 重解析成本与历史长度无关", () => {
    // O(n²) 回归锁:10 个 sealed 段落 + 增长中的尾部。修复前每个 delta
    // 重解析全部 11 段(+1 次整体调用但 parse 全文 —— mock 层面表现为
    // 每次 delta 都是整条消息一次调用);分块后每个 delta 恰好 +1 次
    // ReactMarkdown 调用,且被 parse 的只是尾部块。
    const paragraphs = Array.from(
      { length: 10 },
      (_, i) => `第 ${i} 段,已经写完。`,
    ).join("\n\n");
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: `${paragraphs}\n\n尾部增长中`,
    });
    render(<TestList />);
    const initial = markdownCalls.mock.calls.length;
    expect(initial).toBe(11);

    for (let i = 0; i < 20; i++) {
      act(() => {
        useStore.getState().appendToMessage(id, ".");
      });
    }
    // 20 个 delta,每个只重解析尾部块 → 恰好 +20,不随 sealed 段数放大
    expect(markdownCalls.mock.calls.length).toBe(initial + 20);
    // 最后一次调用拿到的 children 只是尾部块,不是整条 30KB 级全文
    const lastCall = markdownCalls.mock.calls.at(-1);
    expect(String(lastCall?.[0]?.children)).toBe("尾部增长中" + ".".repeat(20));
  });

  it("流式 fence 安全:未闭合 ``` 内的空行不产生新块,闭合后才封存", () => {
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: "```ts\nconst a = 1;",
    });
    render(<TestList />);
    const initial = markdownCalls.mock.calls.length;
    expect(initial).toBe(1); // 整条还是尾部块

    // 围栏未闭合:delta 里的空行不切块,仍只有一个(尾部)块 → +1
    act(() => {
      useStore.getState().appendToMessage(id, "\n\nconst b = 2;");
    });
    expect(markdownCalls.mock.calls.length).toBe(initial + 1);

    // 围栏闭合 + 空行:旧尾部块作为整体封存(内容变化 +1),新尾部块
    // "后文" mount(+1)。被封存的代码块必须含内部空行,没被劈成两半。
    act(() => {
      useStore.getState().appendToMessage(id, "\n```\n\n后文");
    });
    expect(markdownCalls.mock.calls.length).toBe(initial + 3);
    const sealedFenceCall = markdownCalls.mock.calls.at(-2);
    expect(String(sealedFenceCall?.[0]?.children)).toBe(
      "```ts\nconst a = 1;\n\nconst b = 2;\n```\n\n",
    );

    // 自检:store 里的完整内容
    const msg = useStore.getState().messages.find((m) => m.id === id);
    expect(msg?.content).toBe("```ts\nconst a = 1;\n\nconst b = 2;\n```\n\n后文");
  });

  it("user 消息不订阅 ReasoningBlock (role gate)", () => {
    // 历史里塞一条 user message —— 应该没有任何 ReasoningBlock 实例
    // (role gate 在 MessageItemInner 里挡住了)
    useStore.getState().pushMessage({ role: "user", content: "hello" });
    const { queryAllByTestId } = render(<TestList />);
    // user 消息根本不该 mount ReasoningBlock
    expect(queryAllByTestId("reasoning-block").length).toBe(0);
  });

  it("MessageItem 的 displayName 保留为 'MessageItem'(React DevTools DX)", () => {
    // memo(F) 默认不透传 F.name 到 wrapper,DevTools 会显示 "Memo(F)";
    // 显式设 displayName 才能让 DevTools / Profiler 抓到原名。
    expect(MessageItem.displayName).toBe("MessageItem");
  });
});
