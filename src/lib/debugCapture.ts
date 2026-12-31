// Debug capture —— 类型定义文件。
//
// 历史背景(2026-06-17):之前这个文件是 LLM turn 抓取的执行主体
// (`recordTurnRequest` / `recordTurnResponse` / `setDebugWriteFn` /
// `extractToolsSchema` + localStorage 计数器)。LLM 后端搬到 Rust
// 之后,这些函数在生产代码里 0 处调用 —— 前端只保留了类型导出,给
// `SettingsDebug.tsx` 的 UI 渲染读 turn-N.json 用。
//
// 写盘逻辑现在在 `src-tauri/src/llm_commands.rs::write_debug_request` /
// `write_debug_response` + `DebugCaptureResponseGuard` 里(跟 audit 的
// `append_event_to_dir` 一个套路)。前端不再触发任何 debug 写盘。
//
// 这个文件现在只导出类型 —— UI(`SettingsDebug.tsx`)的 DebugTurnPayload
// 形状从 Rust 写出的 JSON 跟这些类型同构来 derive。如果有人加了 debug
// payload 字段,这些类型跟 Rust 的 `serde_json::json!` 块要同步改。

// ---- 类型 ----

export interface DebugRequestData {
  modelIdRequested: string;
  modelProvider: string;
  thinkingEnabled: boolean;
  reasoningModelRequested?: string;
  /** 完整 systemPrompt 文本 —— 对调 prompt 至关重要。 */
  systemPrompt: string;
  systemPromptFingerprint: DebugSystemPromptFingerprint;
  providerOptions?: Record<string, unknown>;
  stopWhen: { stepCount: number; customPredicate: string };
  /** 每个工具的 name + description + zod 参数 schema(zod-to-json 转换结果) */
  toolsSchema: Array<{
    name: string;
    description: string;
    parameters: unknown;
  }>;
  /** 喂给 LLM 的历史消息(已经过滤 system/tool,只 user/assistant) */
  history: Array<{ role: "user" | "assistant"; content: string }>;
}

export interface DebugResponseData {
  durationMs: number;
  /** LLM 实际响应的 modelId —— 可能跟 request 不同(provider 路由、fallback 等) */
  modelIdReturned: string;
  modelProvider: string;
  /** 全 turn 的总 token —— 选 LLM 时对比成本/质量的关键指标 */
  totalUsage: unknown;
  finishReason: string;
  rawFinishReason?: string;
  warnings?: unknown[];
  providerMetadata?: unknown;
  /** 每个 step 的细节 —— text/reasoningText/toolCalls/toolResults/usage/request.body/response */
  steps: DebugStepData[];
  /** 合并所有 step 的 response.messages —— 下一轮 LLM 会看到的最终 messages */
  finalMessages: unknown[];
}

export interface DebugStepData {
  stepNumber: number;
  text: string;
  /** SDK 自身的 reasoningText(unthrottled) —— 跟 store 的 rAF throttled 版本可能略不同 */
  reasoningText?: string;
  content: unknown[];
  toolCalls: Array<{
    toolCallId: string;
    toolName: string;
    input: unknown;
  }>;
  toolResults: Array<{
    toolCallId: string;
    toolName: string;
    output: unknown;
  }>;
  usage: unknown;
  finishReason: string;
  rawFinishReason?: string;
  /** LLM 实际看到的 wire request body —— JSON 形态,可能 undefined */
  request: { body?: unknown };
  /** LLM 实际返回的 wire response —— messages 是关键,body 可选 */
  response: { messages: unknown[]; body?: unknown };
}

export interface DebugSystemPromptFingerprint {
  /** 模板版本(随 SYSTEM_PROMPT 改 bump,跟 git 同步) */
  version: string;
  /** systemPrompt UTF-8 字节数 */
  lengthBytes: number;
  /** systemPrompt 内容的短 hash(8 字符够 debug 用) */
  hashShort: string;
  /** 是否还包含 v5 之前的 `<terminal_recent>` 块(已 drop,这个字段恒 false) */
  hasTerminalBlock: boolean;
}

/** SDK AI v6 StepResult 的 modelId 形状 —— DebugStepData 不存 model
 *  (model 在 step 之间变化无意义),但 llm.ts 要从最后一个 step 拿 modelId。
 *  跟 DebugStepData 是兄弟类型,不是子类型。 */
export interface StreamStepWithModel {
  model?: { modelId?: string; provider?: string };
  stepNumber: number;
  text: string;
  reasoningText?: string;
  content: unknown[];
  toolCalls: Array<{
    toolCallId: string;
    toolName: string;
    input: unknown;
  }>;
  toolResults: Array<{
    toolCallId: string;
    toolName: string;
    output: unknown;
  }>;
  usage: unknown;
  finishReason: string;
  rawFinishReason?: string;
  request: { body?: unknown };
  response: { messages: unknown[]; body?: unknown };
}

export interface DebugTurnPayload {
  schemaVersion: 1;
  turnIndex: number;
  capturedAt: number;
  /** request 在 request 侧写盘时填,response 在 response 侧写盘时合并 */
  request: DebugRequestData | null;
  response: DebugResponseData | null;
}
