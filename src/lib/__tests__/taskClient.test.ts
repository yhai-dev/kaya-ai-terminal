import { beforeEach, describe, expect, it, vi } from "vitest";
import { llmExtractTasks } from "../taskClient";

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...a: unknown[]) => invokeMock(...a) }));

describe("llmExtractTasks", () => {
  // 用例间清调用历史:下面按 calls[0] 断言 payload。
  beforeEach(() => {
    invokeMock.mockClear();
  });

  it("invokes llm_extract_tasks with snake_case args", async () => {
    invokeMock.mockResolvedValue([{ title: "a" }]);
    const result = await llmExtractTasks("写周报", {
      model: "m", reasoningModel: "rm", thinkingEnabled: true, apiKey: "k",
      baseUrl: "http://x", scrubLevel: "aggressive", chatSessionId: "s",
      debugCapture: false, useBuiltinChat: true, maxContextMessages: 50, locale: "zh-CN",
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_extract_tasks", {
      args: {
        user_text: "写周报",
        options: {
          model: "m", reasoning_model: "rm", thinking_enabled: true, api_key: "k",
          base_url: "http://x", scrub_level: "aggressive", locale: "zh-CN",
          use_builtin_chat: true, max_context_messages: 50,
        },
      },
    });
    expect(result).toEqual([{ title: "a" }]);
  });

  // Phase 3 Task 5:库 provider 路由 —— provider_id 上 wire,api_key /
  // base_url 省略(明文 key 不再过 IPC)。
  it("库 provider:provider_id 上 wire,api_key / base_url 省略", async () => {
    invokeMock.mockResolvedValue([{ title: "a" }]);
    await llmExtractTasks("写周报", {
      model: "kimi-for-coding", thinkingEnabled: false, apiKey: "sk-must-not-leave",
      baseUrl: "https://must-not-leave.example/v1", chatSessionId: "s",
      debugCapture: false, providerId: "p_00000001",
    });
    const payload = invokeMock.mock.calls[0][1] as {
      args: { options: Record<string, unknown> };
    };
    expect(payload.args.options.provider_id).toBe("p_00000001");
    expect(payload.args.options.api_key).toBeUndefined();
    expect(payload.args.options.base_url).toBeUndefined();
    expect(JSON.stringify(payload)).not.toContain("sk-must-not-leave");
    expect(JSON.stringify(payload)).not.toContain("must-not-leave.example");
  });
});
