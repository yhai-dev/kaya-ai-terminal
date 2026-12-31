// LLM API mock —— 拦截 deepseek 兼容的 chat completions endpoint,
// 用本地脚本化的 SSE 流响应,不调真 API。
//
// 同时支持 live 模式:TEST_MODE=live 时不 mock,真正调 .env 里的 endpoint。
import type { Page } from "@playwright/test";

export interface MockToolCall {
  toolCallId: string;
  toolName: string;
  args: Record<string, unknown>;
}

/**
 * Schedule a script of streamed responses for chat completions.
 * Each call to /chat/completions consumes one entry in order.
 */
export type LLMScriptEntry =
  | { kind: "text"; text: string; enterDelay?: number; reasoningFirst?: string }
  | {
      kind: "tool"; // 一个 tool call,然后短文本结束
      call: MockToolCall;
      thenText?: string;
    }
  | { kind: "error"; status: number; body?: string }
  | {
      /** 在两个 text chunk 间插入一段 wait —— 用来给 e2e 一点时间触发 abort。 */
      kind: "delay";
      ms: number;
    }
  | {
      /**
       * 模拟模型 reasoning_content(DeepSeek style)/ reasoning(OpenAI gpt-oss style)。
       * SSE delta 字段用 `reasoning_content`(openai-compatible provider 优先识别),
       * AI SDK v6 会把它映射成 reasoning-delta 事件。
       *
       * 注意:thinking=true 时 reasoning 必须和后续 text 在同一响应里,
       * 否则 streamText 收到 [DONE] 后认为流结束,text 不会被消费。
       * 如需 reasoning + text 配对,使用 text entry 的 `reasoningFirst` 字段。
       */
      kind: "reasoning";
      text: string;
    };

const LIVE = process.env.TEST_MODE === "live";

/** LLM 请求体的最小子集 —— 测试断言需要,不必完整建模。 */
export interface CapturedLLMRequest {
  model: string;
  system?: string;
  tools?: Array<{ name: string }>;
  messages?: Array<{ role: string; content?: string }>;
}

export async function installLLMMock(
  page: Page,
  script: LLMScriptEntry[],
): Promise<void> {
  if (LIVE) {
    // 不拦截,真打 endpoint(由 .env 决定)
    return;
  }
  let cursor = 0;
  const captured: CapturedLLMRequest[] = [];

  // setHandler:允许 spec 动态替换 mock 响应(用于 tool call 测试)
  // handler 存在时优先用它,否则走 script
  let handler:
    | ((msgs: Array<{ role: string; content?: string }>) => Promise<{
        text: string;
        toolCalls?: Array<{ name: string; args: Record<string, unknown> }>;
      }>)
    | null = null;

  await page.route("**/chat/completions", async (route, request) => {
    // 抓请求体 —— 存最近一条(测试断言用)
    let messages: Array<{ role: string; content?: string }> = [];
    try {
      const body = JSON.parse(request.postData() ?? "{}");
      messages = body.messages ?? [];
      // AI SDK v6 + openai-compatible provider 把 system 当成 messages[0]
      // (role="system", content=<text>) 发出去 —— 这是主要路径。
      // 顶层 `body.system` 字段是某些 client 直发的 path(不在 AI SDK v6 里出现),
      // 留个 fallback,既不增加 surface 又保证未来扩展也兼容。
      const topLevelSystem =
        typeof body.system === "string"
          ? body.system
          : Array.isArray(body.system)
            ? body.system
                .map((p: { text?: string; content?: string }) =>
                  typeof p === "string" ? p : p.text ?? p.content ?? "",
                )
                .join("\n")
            : undefined;
      const messageSystem = Array.isArray(body.messages)
        ? body.messages.find((m: { role: string }) => m.role === "system")
            ?.content
        : undefined;
      captured.push({
        model: body.model,
        system: messageSystem ?? topLevelSystem,
        tools: Array.isArray(body.tools)
          ? body.tools.map((t: { function?: { name?: string } }) => ({
              name: t.function?.name ?? "",
            }))
          : undefined,
        messages: body.messages,
      });
    } catch {
      // 解析失败不影响 mock 行为
    }

    // 动态 handler 优先(通过 page.evaluate 调浏览器侧的 __llm_handler__)
    const dynamicResult = await page.evaluate(
      async (msgs: unknown) => {
        const w = window as unknown as Record<string, unknown>;
        const fn = w.__llm_handler__ as
          | ((m: unknown) => Promise<{
              text: string;
              toolCalls?: Array<{ name: string; args: Record<string, unknown> }>;
            }>)
          | undefined;
        if (!fn) return null;
        return fn(msgs);
      },
      messages,
    ).catch(() => null);

    const baseChunk = {
      id: "chatcmpl-mock",
      object: "chat.completion.chunk",
      created: 1700000000,
      model: "deepseek-chat",
    };

    // 如果有动态 handler,用它的结果构造 SSE
    if (dynamicResult) {
      const events: string[] = [];
      if (dynamicResult.toolCalls && dynamicResult.toolCalls.length > 0) {
        // tool call SSE
        const toolCallsDelta = dynamicResult.toolCalls.map(
          (tc: { name: string; args: Record<string, unknown> }, i: number) => ({
            index: i,
            id: `tc_${Date.now()}_${i}`,
            type: "function",
            function: {
              name: tc.name,
              arguments: JSON.stringify(tc.args),
            },
          }),
        );
        events.push(
          `data: ${JSON.stringify({
            ...baseChunk,
            choices: [
              {
                index: 0,
                delta: { role: "assistant", tool_calls: toolCallsDelta },
                finish_reason: null,
              },
            ],
          })}\n\n`,
        );
        events.push(
          `data: ${JSON.stringify({
            ...baseChunk,
            choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }],
          })}\n\n`,
        );
      }
      // text SSE — only when NO tool calls (real API: tool_calls finish_reason
      // ends the stream; text comes from a follow-up request after tool result)
      if (!dynamicResult.toolCalls?.length && dynamicResult.text) {
        const tokens = dynamicResult.text.match(/.{1,8}/g) ?? [dynamicResult.text];
        let first = true;
        for (const tok of tokens) {
          events.push(
            `data: ${JSON.stringify({
              ...baseChunk,
              choices: [
                {
                  index: 0,
                  delta: first
                    ? { role: "assistant", content: tok }
                    : { content: tok },
                  finish_reason: null,
                },
              ],
            })}\n\n`,
          );
          first = false;
        }
      }
      events.push(
        `data: ${JSON.stringify({
          ...baseChunk,
          choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
        })}\n\n`,
      );
      events.push("data: [DONE]\n\n");
      await route.fulfill({
        status: 200,
        contentType: "text/event-stream",
        body: events.join(""),
      });
      return;
    }

    // 否则走 script
    const entry = script[cursor] ?? { kind: "text", text: "(no more)" };
    cursor++;

    if (entry.kind === "error") {
      await route.fulfill({
        status: entry.status,
        contentType: "application/json",
        body: entry.body ?? '{"error":"mocked"}',
      });
      return;
    }

    const events: string[] = [];

    if (entry.kind === "text") {
      // 可选 enterDelay:让 mock 在 fulfill 前等几毫秒,给 e2e 时间触发 abort
      if (entry.enterDelay && entry.enterDelay > 0) {
        await new Promise((r) => setTimeout(r, entry.enterDelay));
      }
      // reasoningFirst:在 content 之前先吐一段 reasoning_content(thinking mode 用)
      if (entry.reasoningFirst && entry.reasoningFirst.length > 0) {
        const rTokens = entry.reasoningFirst.match(/.{1,8}/g) ?? [
          entry.reasoningFirst,
        ];
        for (const tok of rTokens) {
          events.push(
            `data: ${JSON.stringify({
              ...baseChunk,
              choices: [
                {
                  index: 0,
                  delta: { reasoning_content: tok },
                  finish_reason: null,
                },
              ],
            })}\n\n`,
          );
        }
      }
      // 按 token 切几段流
      const tokens = entry.text.match(/.{1,8}/g) ?? [entry.text];
      // 第一个 chunk 带 role
      let first = true;
      for (const tok of tokens) {
        events.push(
          `data: ${JSON.stringify({
            ...baseChunk,
            choices: [
              {
                index: 0,
                delta: first
                  ? { role: "assistant", content: tok }
                  : { content: tok },
                finish_reason: null,
              },
            ],
          })}\n\n`,
        );
        first = false;
      }
      events.push(
        `data: ${JSON.stringify({
          ...baseChunk,
          choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
        })}\n\n`,
      );
    } else if (entry.kind === "tool") {
      // 一次性吐 tool call 整体
      events.push(
        `data: ${JSON.stringify({
          ...baseChunk,
          choices: [
            {
              index: 0,
              delta: {
                role: "assistant",
                tool_calls: [
                  {
                    index: 0,
                    id: entry.call.toolCallId,
                    type: "function",
                    function: {
                      name: entry.call.toolName,
                      arguments: JSON.stringify(entry.call.args),
                    },
                  },
                ],
              },
              finish_reason: null,
            },
          ],
        })}\n\n`,
      );
      events.push(
        `data: ${JSON.stringify({
          ...baseChunk,
          choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }],
        })}\n\n`,
      );
      if (entry.thenText) {
        // 注意:本 mock 只覆盖第一次 streamText 响应,后续 streamText (tool result 注入后)
        // 由 script 下一条 entry 提供。
      }
    } else if (entry.kind === "delay") {
      // 单独的延迟条目 —— 不产 chunk,只睡。等测试在浏览器侧触发 abort。
      await new Promise((r) => setTimeout(r, entry.ms));
      // 直接放 [DONE] 收尾(否则 cursor 不会前进,后续条目不会被读)
      events.push("data: [DONE]\n\n");
    } else if (entry.kind === "reasoning") {
      // 模拟 reasoning_content 流 —— openai-compatible provider 会把它映射成
      // reasoning-delta 事件。仅在 onChunk(thinking=true)时被前端捕获。
      const tokens = entry.text.match(/.{1,8}/g) ?? [entry.text];
      for (const tok of tokens) {
        events.push(
          `data: ${JSON.stringify({
            ...baseChunk,
            choices: [
              {
                index: 0,
                delta: { reasoning_content: tok },
                finish_reason: null,
              },
            ],
          })}\n\n`,
        );
      }
      // reasoning 不需要 finish_reason 收尾(只有 content/tool_calls 才 finish),
      // 但 streamText 整体必须有一个 finish —— 后续如果同 entry 还有 text,
      // 由下游 entry 提供;这里只发 [DONE]
    }
    events.push("data: [DONE]\n\n");

    await route.fulfill({
      status: 200,
      contentType: "text/event-stream",
      body: events.join(""),
    });
  });

  // 暴露抓到的请求体给 spec 断言用。
  await page.exposeBinding(
    "__llmMockGetRequests__",
    async () => captured.slice(),
  );
  await page.addInitScript(() => {
    (window as unknown as Record<string, unknown>).__llm_mock__ = {
      lastRequest: async () => {
        const w = window as unknown as Record<string, unknown>;
        const fn = w.__llmMockGetRequests__ as
          | (() => Promise<CapturedLLMRequest[]>)
          | undefined;
        if (!fn) return null;
        const all = await fn();
        return all[all.length - 1] ?? null;
      },
      allRequests: async () => {
        const w = window as unknown as Record<string, unknown>;
        const fn = w.__llmMockGetRequests__ as
          | (() => Promise<CapturedLLMRequest[]>)
          | undefined;
        if (!fn) return [];
        return fn();
      },
      setHandler: (fn: unknown) => {
        (window as unknown as Record<string, unknown>).__llm_handler__ = fn;
      },
    };
  });
}

declare global {
  interface Window {
    __llm_mock__: {
      lastRequest: () => Promise<CapturedLLMRequest | null>;
      allRequests: () => Promise<CapturedLLMRequest[]>;
      setHandler: (
        fn: (msgs: Array<{ role: string; content?: string }>) => Promise<{
          text: string;
          toolCalls?: Array<{ name: string; args: Record<string, unknown> }>;
        }>,
      ) => void;
    };
    __llm_handler__?: (
      msgs: Array<{ role: string; content?: string }>,
    ) => Promise<{
      text: string;
      toolCalls?: Array<{ name: string; args: Record<string, unknown> }>;
    }>;
  }
}
