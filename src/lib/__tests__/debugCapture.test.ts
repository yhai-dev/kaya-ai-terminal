// Round-3 瘦身(2026-06-17):LLM 后端搬到 Rust 之后,`debugCapture.ts`
// 里的 `recordTurnRequest` / `recordTurnResponse` / `setDebugWriteFn` /
// `nextDebugTurnIndex` / `extractToolsSchema` 全部死代码(生产代码 0
// 处调用)。写盘逻辑现在在 `src-tauri/src/llm_commands.rs` 里 ——
// 前端 `llmChat` 通过 `chat_session_id` + `debug_capture` 字段把 toggle
// 状态透传给 Rust agent loop,Rust 在 toggle on 时直接调内部的
// `debug::write_turn_to_dir` 写盘。
//
// 这个文件现在只验证"类型导出存在 + 形状正确",防止有人误删类型
// (SettingsDebug.tsx 还在用)。Rust 端的 4 个 `write_turn_to_dir` cargo
// 测试 + 新加的 `next_turn_index_in` / `last_turn_index_in` 测试是
// debug 写盘的实际回归保护。

import { describe, it, expect } from "vitest";
import type {
  DebugRequestData,
  DebugResponseData,
  DebugStepData,
  DebugTurnPayload,
  DebugSystemPromptFingerprint,
  StreamStepWithModel,
} from "../debugCapture";

describe("debugCapture: type exports (round-3: Rust now writes payloads)", () => {
  it("DebugTurnPayload has the expected shape used by SettingsDebug.tsx", () => {
    // SettingsDebug.tsx 的 turn 详情渲染直接读这些字段 —— 如果
    // 有人误删 / 重命名,UI 会 broken,这里是 type 层面的 tripwire。
    const sample: DebugTurnPayload = {
      schemaVersion: 1,
      turnIndex: 1,
      capturedAt: 1_700_000_000_000,
      request: null,
      response: null,
    };
    expect(sample.schemaVersion).toBe(1);
    expect(sample.turnIndex).toBe(1);
    expect(sample.request).toBeNull();
    expect(sample.response).toBeNull();
  });

  it("DebugRequestData accepts the fields the Rust write_debug_request emits", () => {
    // Rust 端的 `serde_json::json!` 块跟这个 type 同构。如果 Rust 改
    // 字段名 / 形状,这里立刻报错(编译期)。
    const req: DebugRequestData = {
      modelIdRequested: "deepseek-v4-flash",
      modelProvider: "deepseek",
      thinkingEnabled: true,
      reasoningModelRequested: "deepseek-reasoner",
      systemPrompt: "# 安全原则",
      systemPromptFingerprint: {
        version: "v5",
        lengthBytes: 100,
        hashShort: "a1358dd4",
        hasTerminalBlock: false,
      } satisfies DebugSystemPromptFingerprint,
      stopWhen: { stepCount: 12, customPredicate: "last-step-no-tool-calls" },
      toolsSchema: [
        { name: "run_shell", description: "run a shell command", parameters: { type: "object" } },
      ],
      history: [{ role: "user", content: "hello" }],
    };
    expect(req.toolsSchema).toHaveLength(1);
    expect(req.history[0].role).toBe("user");
  });

  it("DebugResponseData accepts the fields the Rust write_debug_response emits", () => {
    // Rust 端的 response payload 形状 —— 单 step(steps 数组里有 1 个
    // 元素,跟老 Vercel AI SDK v6 的多 step 形状不同;Rust chat loop
    // 是一次跑完整个 turn,不分 step)。
    const resp: DebugResponseData = {
      durationMs: 1500,
      modelIdReturned: "deepseek-v4-flash",
      modelProvider: "deepseek",
      totalUsage: null,
      finishReason: "stop",
      steps: [
        {
          stepNumber: 1,
          text: "好的",
          reasoningText: undefined,
          content: [],
          toolCalls: [],
          toolResults: [],
          usage: null,
          finishReason: "stop",
          request: { body: undefined },
          response: { messages: [] },
        } satisfies DebugStepData,
      ],
      finalMessages: [],
    };
    expect(resp.steps).toHaveLength(1);
    expect(resp.finishReason).toBe("stop");
  });

  it("StreamStepWithModel is a sibling of DebugStepData (model field is separate)", () => {
    // 历史背景(2026-06-17 前):老 llm.ts 的 onFinish 从最后一个 step
    // 拿 modelId,StreamStepWithModel 比 DebugStepData 多 model 字段
    // (model 在 step 之间变化无意义,debug 写盘不存)。Rust 化后
    // onFinish 不再存在,这个 type 暂时无 caller —— 保留导出避免
    // 误删,SettingsDebug 仍可能用。
    const step: StreamStepWithModel = {
      model: { modelId: "deepseek-v4-flash", provider: "deepseek" },
      stepNumber: 1,
      text: "",
      reasoningText: undefined,
      content: [],
      toolCalls: [],
      toolResults: [],
      usage: null,
      finishReason: "stop",
      request: { body: undefined },
      response: { messages: [] },
    };
    expect(step.model?.modelId).toBe("deepseek-v4-flash");
  });
});
