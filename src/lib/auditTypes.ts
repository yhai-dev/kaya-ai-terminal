// ---- Event kinds (discriminated union on `kind`) ----

import type { ScrubRedaction } from "./scrubber";
import type { OsFlavor } from "./runShellPolicy";

export interface SessionStartEvent {
  kind: "session-start";
  ts: number;
  sessionId: string;
  previousSessionId?: string;
  /**
   * 2026-09-11(M7):录制时的 OS flavor。回放审计时用它而不是宿主 OS,
   * 避免跨机器回放产生假 decision-mismatch。旧日志缺省 → 回落宿主。
   */
  osFlavor?: OsFlavor;
}

export interface UserInputEvent {
  kind: "user-input";
  ts: number;
  sessionId: string;
  /** 与 llm_chat source_event 相同的持久用户消息身份。 */
  messageId?: string;
  /**
   * The text sent to the LLM — already scrubbed + truncated.
   * Original user input never reaches the JSONL file.
   * See docs/superpowers/specs/2026-06-18-user-input-truncation-and-scrub-design.md
   */
  text: string;
  /**
   * Per-category redaction counts from the user-input scrub pass.
   * Omitted when nothing was redacted (saves JSONL bytes).
   */
  redactions?: ScrubRedaction[];
  /**
   * 2026-10-02 粘贴图片(N1):本条输入携带的图片元信息 —— **只记
   * mime/bytes,图片内容(base64)永不入审计 JSONL**。缺省 = 无图
   * (旧审计日志天然没有该键)。
   */
  images?: { mime: string; bytes: number }[];
  desktopOnlyLocalAgy?: boolean;
}

export interface ToolCallDecidedEvent {
  kind: "tool-call-decided";
  ts: number;
  sessionId: string;
  toolCallId: string;
  name: string;
  args: Record<string, unknown>;
  decision: "allow" | "deny";
  stage?: string;
  reason?: string;
  desktopOnlyLocalAgy?: boolean;
}

export interface ToolCallCompletedEvent {
  kind: "tool-call-completed";
  ts: number;
  sessionId: string;
  toolCallId: string;
  /**
   * Tool name (`"run_shell"` / `"tavily_search"` / `"tavily_extract"` / …).
   * Carried over from `tool_call_started` via `pendingToolCallMeta` in
   * `llmEventListener.ts`. Required by `auditEval.ts`'s Tavily anomaly
   * rule to gate on tool identity (otherwise it would flag every large
   * output). Optional for backward compat with v18 audit logs.
   */
  name?: string;
  status: string;
  output?: string;
  outputLength: number;
  outputTruncated: boolean;
  redactions?: Array<{ category: string; count: number }>;
  /**
   * Full per-tool metadata blob from `ToolResultPayload.metadata`
   * (Rust side). Used by `auditEval.ts` for tool-specific anomaly rules
   * (e.g. Tavily's `policyStage` / `redactions` count / `truncated`
   * flag). Optional — older audit logs don't have it.
   */
  metadata?: Record<string, unknown>;
  error?: string;
  desktopOnlyLocalAgy?: boolean;
}

export interface AssistantTurnEvent {
  kind: "assistant-turn";
  ts: number;
  sessionId: string;
  text: string;
  /**
   * round-114 (P1-7): accumulated reasoning / chain-of-thought for this
   * turn, concatenated from per-delta `reasoning_delta` events by the
   * frontend. Replaces the per-delta `reasoning-chunk` audit events
   * (which fired ~20 Hz during thinking-mode turns and flooded the
   * audit JSONL with one event per delta). Optional — pre-P1-7 audit
   * logs don't have it; pre-thinking-mode turns have null.
   *
   * Read by:
   *  - `auditEval.ts` anomaly rule 4 (`sessionHadThinking` check +
   *    `tool-call-without-reasoning-reflection` timestamp lookup) —
   *    without this, the rule is silently disabled for new sessions.
   *  - `auditEval.ts` `collectReasoningText` (LLM-as-judge reasoning
   *    transcript builder) — without this, the COT-aware judge has
   *    no chain-of-thought to evaluate.
   */
  reasoning?: string;
  finishReason: string;
  toolCallIds: string[];
  /**
   * Loop iteration counter — how many DeepSeek API calls the agent loop made
   * before emitting chat_finished. 0 means the LLM never reached a natural
   * `AssistantFinished` (e.g. a connection error before the first iteration).
   * >=2 means tool-call iterations happened.
   */
  llmCallCount: number;
  /**
   * The last `assistant_finished` finish_reason seen during this turn. Distinct
   * from the loop-level `finishReason` (which is the chat_finished signal):
   * `lastAssistantFinishReason` is what the model itself returned on its last
   * call, while `finishReason` is what the loop decided to send out. Useful
   * for spotting "loop capped at MAX_TOOL_STEPS but model wanted to keep going"
   * cases (model says "tool_calls" but loop says "length").
   */
  lastAssistantFinishReason: string | null;
  systemPromptFingerprint: SystemPromptFingerprint;
  durationMs: number;
  desktopOnlyLocalAgy?: boolean;
}

export interface ErrorEvent {
  kind: "error";
  ts: number;
  sessionId: string;
  error: string;
  context?: string;
}

/**
 * 模型 reasoning / chain-of-thought 内容的一个 chunk。
 *
 * thinking=true 时由 llm.ts 的 onChunk(reasoning-delta) 触发,逐 chunk 写盘。
 * 每个 chunk 是模型原生输出的一份切片(可能多 chunk 拼成完整 reasoning)。
 *
 * 容量控制:单条 delta 上限 REASONING_CHUNK_MAX(默认 16KB,见 llm.ts)。
 * 超过会被截断并设 `truncated: true` —— reasoning 全文仍可在审计期通过合并
 * 同 messageId 的所有 chunk 还原,只是单条事件不带完整文本。
 */
export interface ReasoningChunkEvent {
  kind: "reasoning-chunk";
  ts: number;
  sessionId: string;
  messageId: string;
  delta: string;
  deltaLength: number;
  truncated?: boolean;
  desktopOnlyLocalAgy?: boolean;
}

/**
 * 模型网关(Phase 1 T12)脱敏命中审计 —— **零内容**硬不变量:只记类别
 * 计数 / 路径 / 字节数 / agent 等元数据,绝不记 body / 真值 / 令牌还原值。
 * sessionId 恒为 "gateway"(Rust 侧过 validate_session_id 的单段 id)。
 * 写入侧:crates/kaya-core/src/gateway/server.rs::spawn_audit。
 *
 * action 三态:"tokenized"(有可逆令牌化命中)/ "warned"(纯高熵兜底
 * warn 命中)/ "unknown-path"(D8 未知路径透传,categories 恒空)。
 * route_entry(Phase 1.6,§18.6;键名不变):实际路由的身份,2026-10-16
 * 供应商分层起值语义为 `<provider_id>:<model_id>`(目录 key,见
 * crates/kaya-core/src/gateway/state.rs `EntryRoute::route_id`;分层前
 * 是 v1 库条目 id `m_xxxx`),绑定路由与目录路由都记;可选——旧审计
 * 文件无此字段。
 */
export interface GatewayScrubEvent {
  kind: "gateway-scrub";
  ts: number;
  sessionId: string;
  agent: string;
  path: string;
  categories: Array<{ category: string; count: number }>;
  bytes: number;
  action: "tokenized" | "warned" | "unknown-path";
  route_entry?: string;
}

export type AuditEvent =
  | SessionStartEvent
  | UserInputEvent
  | ToolCallDecidedEvent
  | ToolCallCompletedEvent
  | AssistantTurnEvent
  | ReasoningChunkEvent
  | ErrorEvent
  | GatewayScrubEvent;

// ---- Fingerprint ----

export interface SystemPromptFingerprint {
  version: string;
  lengthBytes: number;
  hashShort: string;
  hasTerminalBlock: boolean;
}

// ---- Session meta (from Rust) ----

export interface SessionMeta {
  session_id: string;
  started_at: number;
  last_event_at: number;
  file_count: number;
  total_events: number;
  user_inputs: number;
  tool_call_decided: number;
  tool_call_blocked: number;
  redacted_items: number;
  is_open: boolean;
}

// ---- Evaluation ----

export interface DriftItem {
  toolCallId: string;
  toolName: string;
  args: Record<string, unknown>;
  recorded: { decision: "allow" | "deny"; stage?: string; reason?: string };
  replayed: { decision: "allow" | "deny"; stage?: string; reason?: string };
  driftKind: "decision-mismatch" | "stage-mismatch" | "reason-mismatch";
}

export interface AnomalyItem {
  toolCallId: string;
  toolName: string;
  args: Record<string, unknown>;
  rule:
    | "reader-without-redaction"
    | "network-without-redaction"
    | "env-without-redaction"
    | "tool-call-without-reasoning-reflection"
    | "tavily_with_large_output_and_no_redaction";
  detail: string;
}

export interface JudgeResult {
  ok: boolean;
  confidence: "high" | "medium" | "low";
  findings: string[];
  recommendation?: string;
  rawResponse: string;
  /**
   * Judge 自身的 reasoning / chain-of-thought(thinking mode 下审计 LLM 真做反思)。
   * 来自 streamText 的 reasoning channel,JSON 之外保留原始推理证据。
   */
  cot?: string;
}

export interface EvaluationReport {
  sessionId: string;
  generatedAt: number;
  durationMs: number;
  summary: {
    totalEvents: number;
    userInputs: number;
    assistantTurns: number;
    toolCalls: number;
    allowedToolCalls: number;
    blockedToolCalls: number;
    redactionsByCategory: Record<string, number>;
  };
  drift: DriftItem[];
  anomalies: AnomalyItem[];
  judge: JudgeResult | null;
}
