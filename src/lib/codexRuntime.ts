// Codex Agent Runtime 前端控制面（P1a Task 8）：
// - 封装三条窄范围、零内容 Tauri IPC：
//   `codex_runtime_status`、`codex_runtime_model_compatibility`、`codex_runtime_prepare_switch`；
// - 在回合边界执行模型切换，防止流式中切换、并发双点或陈旧回执污染状态；
// - 提供模型兼容性查表与 `codex_runtime:<code>` 错误码解析/友好文案映射。
import { invoke } from "@tauri-apps/api/core";
import { useStore, type ModelProfile } from "./store";
import {
  compoundProviderId,
  gatewayOpenAiSlices,
  modelProtocolCovers,
  profileProviderId,
  providerModelAlias,
  visionOf,
} from "./modelLibrary";


export type CodexModelCompatStatus =
  | "verified"
  | "limited"
  | "unverified"
  | "unsupported";

export interface CodexRuntimeStatus {
  available: boolean;
  reason_code: string;
  platform_supported: boolean;
  sidecar_verified: boolean;
  gateway_running: boolean;
  active_domains: number;
  max_domains: number;
  pinned_version: string;
  native_capabilities_enabled?: boolean;
}

export interface CodexModelCompatEntry {
  provider_id: string;
  model_id: string;
  is_builtin: boolean;
  status: CodexModelCompatStatus;
  reason_code: string;
  usable_in_codex: boolean;
}

export interface PrepareSwitchResult {
  conversation_id: string;
  handoff_summary: string | null;
  handoff_id?: string | null;
  summary_redactions: number;
}

export interface SwitchChatRuntimeResult {
  ok: boolean;
  reasonCode?: string;
  summaryRedactions?: number;
}

/** 固定错误码的可读兜底文案（Task 9 补齐 i18n JSON 前与缺键时均生效，绝不泄露内容/密钥）。 */
export const CODEX_TOOL_BUDGET_EXHAUSTED = "codex_tool_budget_exhausted";

const CODEX_RUNTIME_ERROR_FALLBACKS: Record<string, string> = {
  turn_in_progress:
    "当前回合正在进行中，请等待本回合结束或先停止后再切换模型。",
  workspace_unavailable: "工作目录不可用或项目授权已变更。请重新选择目录。",
  platform_unsupported:
    "当前系统暂不支持 Codex Chat，需要 Apple Silicon Mac。",
  codex_path_blocked: "PATH 中排在首位的 Codex 位于 Chat 可写的 Kaya 数据目录。请让可信的 Codex 排在它前面，然后重启 Kaya。",
  sidecar_missing:
    "当前终端环境未找到 Codex。可在「Agent 管理」中安装。",
  sidecar_hash_mismatch:
    "检测到的 Codex 程序尚未通过 Kaya Chat 兼容性验证。请在「Agent 管理」中查看安装。",
  system_config_unverified:
    "Codex 已安装。Kaya 无法验证 App Server 的有效模型配置，请检查系统 Codex 配置。",
  gateway_unavailable:
    "模型网关未运行，无法启动 Codex 运行时；请先在设置中恢复模型网关。",
  builtin_chat_unsupported:
    "当前版本的内置模型暂不可用，请更新应用或切换到模型库中的兼容模型。",
  builtin_chat_not_enabled:
    "当前账号或环境尚未启用内置模型服务，请检查账号状态或切换其他模型。",
  provider_required:
    "Codex 运行时仅支持模型库中的自有供应商模型，请先选择一个模型库模型。",
  chatgpt_subscription_unqualified:
    "ChatGPT 订阅模型暂不支持用于 Codex 运行时，请选择支持 Responses 的自有模型。",
  chatgpt_subscription_unsupported:
    "ChatGPT 订阅模型暂不支持用于 Codex 运行时，请选择支持 Responses 的自有模型。",
  model_disabled:
    "当前选中的模型已在模型库中停用，请先启用该模型或选择其他兼容模型。",
  credential_missing:
    "当前模型缺少可用凭据，请先在模型库中配置 API Key 或重新登录，再试一次。",
  protocol_unsupported:
    "当前模型协议不兼容 Codex 运行时，请选择支持 OpenAI Responses 的模型。",
  model_unsupported:
    "当前模型不支持 Codex 运行时，请在模型选择器中切换兼容模型。",
  route_revoked:
    "当前模型的网关路由已失效或凭据已变更，请重试或检查模型网关配置。",
  domain_pool_full:
    "Codex 运行时隔离域已达并发上限，请稍后重试或关闭部分闲置会话。",
  domain_pool_exhausted:
    "Codex 运行时隔离域已达并发上限，请稍后重试或关闭部分闲置会话。",
  launch_failed:
    "Codex 运行时启动失败，请重试。",
  spawn_failed:
    "Codex 运行时启动失败，请重试。",
  protocol_error:
    "Codex 运行时协议通信异常，请重试。",
  sensitive_thread_unverified:
    "无法确认 Codex 线程仅在内存中运行，本次交接或图片未提交。",
  transport_closed:
    "Codex 运行时连接意外中断，请重试或开启新会话。",
  timed_out: "Codex 运行时响应超时，请稍后重试。",
  tool_not_allowlisted:
    "Codex 运行时请求了未授权的工具，已被安全策略拦截。",
  shell_denied:
    "Codex 运行时直接执行本地 Shell 的请求已被安全策略拒绝。",
  permission_denied:
    "当前入口无权启用更高权限档位或外部生态。",
  reclaim_unconfirmed:
    "旧的 Codex 运行时进程尚未完成回收，请稍后重试。",
  interrupted: "Codex 运行时当前回合已中断。",
  turn_failed:
    "Codex 运行时回合执行失败，请重试。",
  internal_error:
    "Codex 运行时发生内部错误，请重试。",
  upstream_context_window_exceeded:
    "当前对话已超出模型上下文窗口，请先执行 /compact 压缩上下文或开启新会话后重试。",
  upstream_session_budget_exceeded:
    "当前会话已达到模型的会话预算上限，请开启新会话后重试。",
  upstream_usage_limit_exceeded:
    "模型供应商的用量额度已用尽，请检查供应商额度或切换其他模型。",
  upstream_rate_limit_exceeded:
    "模型供应商限流，请稍后重试或切换其他模型。",
  upstream_server_overloaded:
    "模型供应商服务繁忙，请稍后重试。",
  upstream_model_not_found:
    "模型供应商未找到所选模型，请在模型库检查模型 ID 后重试。",
  upstream_internal_server_error:
    "模型供应商服务内部错误，请稍后重试。",
  upstream_unauthorized:
    "模型供应商拒绝了凭据，请在模型库检查 API Key 或重新登录。",
  upstream_bad_request:
    "模型供应商拒绝了本次请求，请检查模型配置或切换兼容模型后重试。",
  upstream_connection_failed:
    "无法连接到模型服务，请检查网络、代理与模型网关后重试。",
  upstream_stream_disconnected:
    "模型响应流中途断开，本回合未完成，请重试。",
  upstream_too_many_failed_attempts:
    "模型请求多次失败，请稍后重试或切换其他模型。",
  upstream_other:
    "Codex 运行时上游模型请求失败，请重试。",
  compact_route_mismatch: "当前 Codex 线程绑定了其他模型。请先用所选模型发送消息，或切回线程原来的模型，再压缩。",
  compact_unbound: "当前会话没有可压缩的 Codex 活跃线程。请先在 Codex 中发送消息，再重试。",
  invalid_runtime: "无效的对话运行时类型。",
  switch_in_progress: "正在切换模型，请稍候。",
  switch_failed: "切换模型失败，请稍后重试。",
};

// 单飞与代际守卫：防止双击并发发起多条 prepare_switch IPC 或陈旧回执晚到落盘。
let switchInFlight = false;
let switchGeneration = 0;

/**
 * 递增单调切换代际，使当前在途 `switchChatModel` 的陈旧回执失效
 * （防总开关关→开、回合起→止、compact 起→止、stopAgent 等 ABA 竞态）。
 */
export function invalidateChatRuntimeSwitch(): void {
  switchGeneration += 1;
}

/** 查询 Codex 运行时可用性（singleton 无参 IPC，零路径零密钥），同步最新状态至 store。 */
export async function fetchCodexRuntimeStatus(): Promise<CodexRuntimeStatus> {
  const status = await invoke<CodexRuntimeStatus>("codex_runtime_status");
  if (status && typeof status === "object") {
    useStore.getState().setCodexRuntimeStatus?.(status);
  }
  return status;
}

/** 查询所有模型在 Codex 运行时下的兼容矩阵（singleton 无参 IPC）。 */
export async function fetchCodexModelCompatibility(): Promise<
  CodexModelCompatEntry[]
> {
  return invoke<CodexModelCompatEntry[]>("codex_runtime_model_compatibility");
}

/**
 * Best-effort 回收空闲 Codex 运行时进程（关闭开关或流式结束后触发，不阻塞 UI、不抛错）。
 */
export async function shutdownIdleCodexRuntime(): Promise<void> {
  if (typeof invoke !== "function") return;
  try {
    await Promise.resolve(invoke("codex_runtime_shutdown_idle"));
  } catch {
    // best-effort: 忽略同步/异步异常
  }
}

export interface ChatBoundary {
  currentConversationId: string;
  pendingHandoffSummary: string | null;
  pendingHandoffId: string | null;
}

type ModelState = ReturnType<typeof useStore.getState>;

function codexModelConfiguration(state: ModelState, modelId: string) {
  const profile = state.modelProfiles.find((row) => row.id === modelId);
  const provider = state.modelLibraryProviders.find((row) => row.id === compoundProviderId(modelId));
  const model = provider?.models.find((row) => row.id === profile?.model);
  const route = provider && model ? gatewayOpenAiSlices(provider, model) : null;
  const active = modelId === state.activeModelId ? state.llm : undefined;
  return {
    values: [
      state.removedChatModelId === modelId,
      profile?.model, profile?.kind, profile?.baseUrl, profile?.reasoningModel,
      profile?.thinking, profile?.maxContextMessages, visionOf(profile),
      active?.provider, active?.model, active?.baseUrl, active?.reasoningModel,
      active?.thinking, active?.maxContextMessages,
      profile?.kind === "builtin" ? state.builtinChatModel : undefined,
      provider?.id, provider?.preset_id ?? null, provider?.auth_kind ?? "api_key",
      model?.id, model?.enabled !== false, visionOf(model),
      model && modelProtocolCovers(model, "openai"),
      provider && model ? providerModelAlias(provider, model) : undefined,
      route?.responsesBaseUrl, route?.responsesViaChat,
      model?.effective_thinking ?? model?.thinking,
      model?.thinking_default ?? null,
      (model?.effective_thinking_efforts ?? model?.thinking_efforts ?? []).join(","),
      model?.context_window ?? null, model?.max_output_tokens ?? null,
    ],
    headers: provider?.extra_headers ?? {},
  };
}

/** 等待中的 Codex 操作绑定有效模型配置。等价刷新或未选中模型变化可继续。 */
export function codexModelConfigurationChanged(before: ModelState, after: ModelState, modelId = before.activeModelId): boolean {
  if (before.activeModelId !== after.activeModelId) return true;
  if (before.modelProfiles === after.modelProfiles && before.modelLibraryProviders === after.modelLibraryProviders
      && before.llm === after.llm && before.removedChatModelId === after.removedChatModelId
      && before.builtinChatModel === after.builtinChatModel) return false;
  const previous = codexModelConfiguration(before, modelId);
  const next = codexModelConfiguration(after, modelId);
  if (previous.values.some((value, index) => value !== next.values[index])) return true;
  const headers = Object.entries(previous.headers);
  return headers.length !== Object.keys(next.headers).length
    || headers.some(([name, value]) => !Object.prototype.hasOwnProperty.call(next.headers, name)
      || next.headers[name] !== value);
}

function boundaryFrom(result: PrepareSwitchResult): ChatBoundary {
  return {
    currentConversationId: result.conversation_id,
    pendingHandoffSummary: result.handoff_summary || null,
    pendingHandoffId: result.handoff_id || null,
  };
}

export async function switchChatModel(
  model: ModelProfile,
  apiKey: string,
  isCurrent: () => boolean,
  options?: { preserveConversation?: boolean; builtinModelId?: string },
): Promise<SwitchChatRuntimeResult> {
  const state = useStore.getState();
  const normalizedBuiltin =
    model.kind === "builtin"
      ? (options?.builtinModelId ?? state.builtinChatModel).trim()
      : undefined;
  const sameProvider =
    model.kind === "builtin"
      ? state.activeModelId === "builtin"
      : profileProviderId(model.id) === profileProviderId(state.activeModelId);
  // 只有跨供应商交接需要宿主立即分配会话。同供应商换模型只校验，成功后由
  // setActiveModel 解绑旧 ID，真正发送时再建会话，避免空切换挤掉可续聊历史。
  const carrySummary = !options?.preserveConversation && !sameProvider && !!state.currentConversationId;
  const commit = (boundary?: ChatBoundary) => useStore.getState().setActiveModel(
    model.id,
    apiKey,
    options?.preserveConversation ? {
      currentConversationId: state.currentConversationId,
      pendingHandoffSummary: state.pendingHandoffSummary,
      pendingHandoffId: state.pendingHandoffId,
    } : boundary,
    normalizedBuiltin,
  );
  return switchAtBoundary(model, {
    carrySummary,
    validateOnly: !carrySummary,
    isCurrent,
    commit,
    builtinModelId: normalizedBuiltin,
  });
}

async function switchAtBoundary(
  model: ModelProfile,
  options: {
    carrySummary: boolean;
    validateOnly: boolean;
    isCurrent?: () => boolean;
    commit: (boundary?: ChatBoundary) => void;
    builtinModelId?: string;
  },
): Promise<SwitchChatRuntimeResult> {
  const state = useStore.getState();
  if (state.llmStreaming || state.compactInProgress) {
    return { ok: false, reasonCode: "turn_in_progress" };
  }
  if (switchInFlight || options.isCurrent?.() === false) {
    return { ok: false, reasonCode: "switch_in_progress" };
  }
  switchInFlight = true;
  const myGen = ++switchGeneration;
  const unsubscribe = useStore.subscribe((next, prev) => {
    if (
      next.llmStreaming !== prev.llmStreaming ||
      next.compactInProgress !== prev.compactInProgress ||
      next.chatSessionId !== prev.chatSessionId ||
      next.currentConversationId !== prev.currentConversationId ||
      next.pendingHandoffSummary !== prev.pendingHandoffSummary ||
      next.pendingHandoffId !== prev.pendingHandoffId ||
      next.activeModelId !== prev.activeModelId ||
      codexModelConfigurationChanged(prev, next, model.id)
    ) {
      invalidateChatRuntimeSwitch();
    }
  });

  try {
    const result = await invoke<PrepareSwitchResult>("codex_runtime_prepare_switch", {
      args: {
        old_conversation_id: state.currentConversationId || null,
        target_runtime: "codex",
        carry_summary: options.carrySummary,
        target_model: {
          builtin: model.kind === "builtin",
          provider_id: model.kind === "builtin" ? null : compoundProviderId(model.id),
          model_id: model.kind === "builtin" ? (options.builtinModelId ?? "") : model.model,
        },
        ...(options.validateOnly ? { validate_only: true } : {}),
      },
    });
    if (myGen !== switchGeneration || options.isCurrent?.() === false) {
      return { ok: false, reasonCode: "turn_in_progress" };
    }
    if (!result || typeof result.conversation_id !== "string" || (!options.validateOnly && !result.conversation_id)) {
      return { ok: false, reasonCode: "switch_failed" };
    }
    options.commit(options.validateOnly ? undefined : boundaryFrom(result));
    return { ok: true, summaryRedactions: result.summary_redactions };
  } catch (err: unknown) {
    if (myGen !== switchGeneration || options.isCurrent?.() === false) {
      return { ok: false, reasonCode: "turn_in_progress" };
    }
    return { ok: false, reasonCode: parseCodexRuntimeErrorCode(err) ?? "switch_failed" };
  } finally {
    unsubscribe();
    switchInFlight = false;
  }
}

/**
 * 按 profileId 与内置标志查询模型兼容条目：
 * - `isBuiltin === true`：匹配 `e.is_builtin === true`；
 * - 否则按**首个**冒号切分 v2 compound id（`<provider_id>:<model_id>`，兼容含冒号的
 *   模型 id 如 `ollama:qwen2.5:7b`）；无冒号时兜底匹配裸 `e.model_id`。
 */
export function lookupModelCompat(
  entries: CodexModelCompatEntry[],
  profileId: string,
  isBuiltin: boolean,
): CodexModelCompatEntry | null {
  if (isBuiltin) {
    return entries.find((e) => e.is_builtin) ?? null;
  }
  if (!profileId) return null;
  const cut = profileId.indexOf(":");
  if (cut !== -1) {
    const providerId = profileId.slice(0, cut);
    const modelId = profileId.slice(cut + 1);
    return (
      entries.find(
        (e) =>
          !e.is_builtin &&
          e.provider_id === providerId &&
          e.model_id === modelId,
      ) ?? null
    );
  }
  return entries.find((e) => !e.is_builtin && e.model_id === profileId) ?? null;
}

function extractErrorText(detail: unknown): string | null {
  if (typeof detail === "string") return detail;
  if (detail instanceof Error) return detail.message;
  if (
    detail &&
    typeof detail === "object" &&
    "message" in detail &&
    typeof (detail as { message?: unknown }).message === "string"
  ) {
    return (detail as { message: string }).message;
  }
  return null;
}

const GATEWAY_OWNER_BLOCKED = /^gateway_owner_blocked:([a-z0-9._-]+)$/i;

/** 识别运行时错误与网关占用哨兵，保留用于提示的实例标识。 */
export function parseCodexRuntimeErrorCode(detail: unknown): string | null {
  const text = extractErrorText(detail);
  if (!text) return null;
  const trimmed = text.trim().replace(/^(?:Error:\s*)+/i, "").trim();
  if (GATEWAY_OWNER_BLOCKED.test(trimmed)) return trimmed;
  const match = /^codex_runtime:([a-z0-9_]+)(?::|\s|$)/i.exec(trimmed);
  return match ? match[1]!.toLowerCase() : null;
}

/** 将固定错误码格式化为用户可读提示（优先走 i18n，缺键时回落可读中文指引）。 */
export function formatCodexRuntimeError(
  code: string,
  t: (key: string, opts?: Record<string, unknown>) => string,
): string {
  const blocked = GATEWAY_OWNER_BLOCKED.exec(code.trim());
  if (blocked) {
    return t("settings:agents.errors.gatewayOwnerBlocked", {
      variant: blocked[1],
      defaultValue: "模型网关正被另一个 kaya 实例（{{variant}}）占用，请先退出该实例后重试。",
    });
  }
  const normalized = code.trim().toLowerCase() || "unknown";
  if (normalized === "session_unavailable") return t("chat:commands.resumeUnavailable");
  const fallback =
    CODEX_RUNTIME_ERROR_FALLBACKS[normalized] ??
    `Codex 运行时不可用（${normalized}），请检查模型与网关状态。`;
  const key = `chat:codexRuntime.errors.${normalized}`;
  const translated = t(key, { code: normalized, defaultValue: fallback });
  if (
    translated &&
    translated !== key &&
    translated !== `codexRuntime.errors.${normalized}`
  ) {
    return translated;
  }
  return fallback;
}
