// llm_extract_tasks 的 TS wrapper。wire 字段 snake_case（与 Rust ExtractTasksArgs 对齐）。

import { invoke } from "@tauri-apps/api/core";
import type { ChatOptions } from "./llmClient";

export interface TaskDraftDto {
  title: string;
}

export async function llmExtractTasks(
  userText: string,
  options: ChatOptions,
): Promise<TaskDraftDto[]> {
  // Phase 3 Task 5:provider_id 存在 = Rust 走统一 resolver(库解析 endpoint
  // + 凭据)—— api_key / base_url 一律不上 wire(与 providerOptionsWire
  // 同口径;undefined 时整键省略,旧路径逐字不变)。
  const providerRoute = options.providerId || undefined;
  return invoke<TaskDraftDto[]>("llm_extract_tasks", {
    args: {
      user_text: userText,
      options: {
        model: options.model,
        reasoning_model: options.reasoningModel,
        thinking_enabled: options.thinkingEnabled,
        api_key: providerRoute ? undefined : options.apiKey,
        base_url: providerRoute ? undefined : options.baseUrl,
        ...(providerRoute ? { provider_id: providerRoute } : {}),
        scrub_level: options.scrubLevel,
        locale: options.locale,
        use_builtin_chat: options.useBuiltinChat ?? false,
        max_context_messages: options.maxContextMessages,
      },
    },
  });
}
