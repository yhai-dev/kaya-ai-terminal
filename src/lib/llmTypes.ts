import type { TurnIdentity } from "./turnRecovery";
// src/lib/llmTypes.ts
//
// TypeScript mirror of src-tauri/src/llm/types.rs.
// Keep in sync with the Rust types.

export type Role = "user" | "assistant" | "tool" | "system";
export type ToolCallStatus = "pending" | "running" | "done" | "error";

export interface ScrubRedaction {
  category: string;
  count: number;
}

export interface ToolCall {
  id: string;
  name: string;
  args: Record<string, unknown>;
  status: ToolCallStatus;
  output?: string;
  outputFull?: string;
  outputTruncated?: boolean;
  redactions?: ScrubRedaction[];
  /** Run_shell specific: exit code from the subprocess. */
  exitCode?: number;
  /** Run_shell specific: true if the 8s timeout fired and the process was killed. */
  timedOut?: boolean;
  /** Run_shell specific: true if the scrubber redacted secrets from the output. */
  hadRedactions?: boolean;
  error?: string;
  startedAt: number;
  finishedAt?: number;
}

export interface Message {
  turn_identity?: TurnIdentity;
  id: string;
  role: Role;
  content: string;
  reasoning?: string;
  toolCalls?: ToolCall[];
  /**
   * 2026-10-02 粘贴图片:与 Rust kaya-core `Message.images` 对齐
   * (types.rs::ImageAttachment)。Rust 侧 `#[serde(skip)]` 永不落盘
   * (仅进程内;R6 语义 = 会话结束图片不保留);wire 上图片走 ChatArgs
   * 顶层独立 `images` 字段(不进 user_text)。本镜像字段同样只作
   * 进程内 wire 对齐,前端消费的是 store.ts 的 MessageImage(dataUrl
   * 形态),此处保持 snake_case 与 Rust 逐字段一致。
   */
  images?: { mime: string; data_base64: string }[];
  createdAt: number;
}

// ─── LLM event payload shapes (from Rust LlmEvent) ──────────────────────────
//
// Rust uses #[serde(rename_all = "snake_case")] on LlmEvent, so wire format
// is snake_case (conversation_id, message_id, tool_call_id, finish_reason).
// These types mirror the actual JSON — do NOT use camelCase here.

/**
 * 配置优化建议项(wire 镜像 Rust `agents::config_optimize::ValidatedItem`)。
 * 2026-10-21 通用 Agent 配置优化 —— 值已双层脱敏(键名敏感词表 +
 * secret scrub),与模型所见一致;键名可上事件,审计只记键名与计数。
 */
export interface ConfigOptimizeItemWire {
  key_path: string;
  current: unknown;
  proposed: unknown;
  grade: string;
  reason: string;
  source_kind: string;
  source_ref: string;
  group: string;
  reject_reason?: string | null;
}

export interface ToolErrorInfo {
  code: string;
  message: string;
  isPermanent: boolean;
}

type LlmEventBody =
  // 2026-10-24(PR #131 Task 2):以下 7 个回合事件与提案事件同形地携带
  // **回合身份**三字段(全部可选,None 不上 wire —— Rust 侧
  // `#[serde(skip_serializing_if = "Option::is_none")]`):
  //   - `turn_id`:前端 listener 铸造的回合身份(桌面经 `ChatArgs.turn_id`
  //     上行、IM 由 Rust 侧按 `channel-turn-{generation}` 铸造);
  //   - `turn_origin`:回合来源(桌面 `desktop`、IM `im`),
  //     由产出方钉死,权威不可前端推断;
  //   - `inline_optimize_attempt_id`:设置页 inline 分析尝试身份。
  // 关键不变量:同一轮内的 user commit / delta / tool / finish 共享同一组
  // 身份,Rust `IdentifiedLlmEventSink` 装饰器只补缺、不覆盖已有值;CLI 与
  // 旧事件缺省为 undefined(保持旧展示语义)。消费端见下一任务的 listener。
  | { kind: "user_message_committed"; conversation_id: string; message_id: string; content: string; display_content?: string; turn_id?: string; turn_origin?: "desktop" | "im"; inline_optimize_attempt_id?: string; ts: number }
  | { kind: "text_delta"; conversation_id: string; message_id: string; delta: string; turn_id?: string; turn_origin?: "desktop" | "im"; inline_optimize_attempt_id?: string; ts: number }
  | { kind: "reasoning_delta"; conversation_id: string; message_id: string; delta: string; turn_id?: string; turn_origin?: "desktop" | "im"; inline_optimize_attempt_id?: string; ts: number }
  | { kind: "tool_call_started"; conversation_id: string; message_id: string; tool_call_id: string; name: string; args: Record<string, unknown>; turn_id?: string; turn_origin?: "desktop" | "im"; inline_optimize_attempt_id?: string; ts: number }
  | { kind: "tool_call_output_delta"; conversation_id: string; message_id: string; tool_call_id: string; delta: string; turn_id?: string; turn_origin?: "desktop" | "im"; inline_optimize_attempt_id?: string; ts: number }
  // Round-16: added `stage` field. Rust emits this for every
  // ToolCallCompleted (see `crates/kaya-core/src/llm/events.rs::ToolCallCompleted`
  // and the `stage` value computation in `agent.rs::run_chat_loop`).
  // The listener at `src/lib/llmEventListener.ts` reads `evt.stage`
  // today under `evt: any` (with eslint-disable) — when the listener
  // type is tightened, this field MUST stay in sync or the
  // `tool-call-decided` audit emission breaks at compile time.
  //
  // Stage values (mirrors `agent.rs` comments): `"policy"` |
  // `"safety"` | `"exec"` (success) | `"timeout"` | `"invalid_args"`
  // | `"not_found"` | `"target_not_found"` (2026-09-29: tool exists but
  // its target is gone, e.g. closed tab — split from registry-level
  // `"not_found"`). Empty string is treated as a missing value
  // by the audit judge — the listener normalizes "" → "exec" before
  // stamping the audit `tool-call-decided` event.
  | { kind: "tool_call_completed"; conversation_id: string; message_id: string; tool_call_id: string; result: { output: string; redactions?: ScrubRedaction[]; metadata?: Record<string, unknown> } | null; error: ToolErrorInfo | null; stage: string; turn_id?: string; turn_origin?: "desktop" | "im"; inline_optimize_attempt_id?: string; ts: number }
  | { kind: "assistant_finished"; conversation_id: string; message_id: string; finish_reason: string; turn_id?: string; turn_origin?: "desktop" | "im"; inline_optimize_attempt_id?: string; ts: number }
  | { kind: "handoff_accepted"; conversation_id: string; turn_id?: string; handoff_id: string; turn_origin?: "desktop" | "im"; inline_optimize_attempt_id?: string; ts?: number }
  | { kind: "codex_turn_phase"; conversation_id: string; phase: "running" | "compacting" | "retrying"; turn_id?: string; turn_origin?: "desktop" | "im"; inline_optimize_attempt_id?: string; ts: number }
  // Round-60 (2026-06-29): added `warnings` field. Rust `emit_finish`
  // stashes self-report detections (e.g. "model mentioned tavily_search
  // but didn't actually call it") here; the listener renders each as
  // a yellow banner. Default `[]` (not present in the JSON when there
  // are no warnings) is folded to "no banner" by `evt.warnings ?? []`.
  | { kind: "chat_finished"; conversation_id: string; finish_reason: string; error: string | null; warnings?: string[] | null; turn_id?: string; turn_origin?: "desktop" | "im"; inline_optimize_attempt_id?: string; ts: number }
  // P1 (2026-08-16): terminal_write 命中未授权 tab 时 Rust 发出;
  // 跨机命中远程 NeedGrant 时额外携带 grant_id/device_id/device_name/generation/preview。
  | { kind: "tui_control_grant_requested"; conversation_id: string; tab_id: string; agent_id: string; pid: number; ts: number; grant_id?: string; device_id?: string; device_name?: string; generation?: string; preview?: string }
  // P2-F1 (2026-08-17): agent_config 的 edit 未授权时 Rust 发出;
  // 前端出授权卡片,回写 agent_config_edit_respond。keys 只有顶层
  // 键名(Rust 侧保证不带值——值可能含密钥)。
  | { kind: "agent_config_edit_requested"; conversation_id: string; agent_id: string; path: string; keys: string[]; ts: number }
  // 2026-10-21(通用 Agent 配置优化 Phase 0):LLM 提交配置建议提案后,
  // Rust 校验器逐条审核(未知 agent / 拒写键 / 白名单外 / 用户显式值 /
  // 虚报分级 / 编造出处 → 逐项落 manual 或 rejected 分组),前端出建议卡
  // (ConfigOptimizeCard),用户逐条勾选后走一次性 patch 级授权落盘。
  // items[].current / items[].proposed 已双层脱敏(键名敏感词表 +
  // secret scrub),与模型所见一致;reject_reason 为固定短码。
  // 2026-10-24(review 轮 3 阻塞项 1):提案事件带**产出它的回合来源**
  // (`turn_origin`)—— Rust 侧由建工具表的一方钉死,权威。桌面会话与
  // IM 渠道共享 conversation id,归属不能靠时间序推断:非桌面的来源
  // 一律判为聊天入口(提案必须可见)。缺省 = 未知来源(旧事件)→ 按桌面
  // 口径走回合窗口归属(旧行为)。
  // inline_optimize_attempt_id 是重载后仍有效的权威 inline 标识;
  // turn_id / turn_origin 用于兼容归属,时间序仅服务无身份旧事件。
  | { kind: "agent_config_optimize_proposed"; conversation_id: string; proposal_id: string; agent_id: string; path: string; items: ConfigOptimizeItemWire[]; turn_origin?: "desktop" | "im"; turn_id?: string; inline_optimize_attempt_id?: string; ts: number }
  // 2026-10-21(通用 Agent 配置优化 Phase 2):状态栏解析确认「写进去的
  // 配置真的生效了」—— 写入成功的键若映射到状态栏维度(catalog 的
  // status_dimensions),agent 重启后 watcher 解析到目标值即发本事件。
  | { kind: "agent_config_optimize_confirmed"; conversation_id: string; proposal_id: string; agent_id: string; dimensions: string[]; ts: number }
  // v41 (2026-09-02): schedule_manage 的 mutation(add/remove/set_enabled)
  // 走一次性授权卡 —— Rust 发出本事件,前端出卡片,批准后卡片 handler
  // 直接调 store action(schedules 真相源在前端,无 Rust 侧 grant store /
  // respond 命令)。可选字段缺省 = 不上 wire(与 Rust None 对齐)。
  // 无 ts 字段(Rust 侧该事件不带时间戳)。
  | { kind: "schedule_change_requested"; change_id: string; conversation_id: string; action: "add" | "remove" | "set_enabled"; schedule_id?: string; enabled?: boolean; prompt?: string; schedule_kind?: "interval" | "daily"; interval_minutes?: number; daily_time?: string; max_runs?: number }
  // 2026-09-21 跨 Agent ToDoList(v50 重设计,spec §5):task_queue 工具
  // 的 create/dispatch/report 由 Rust 发出,前端校验后直接落 store
  // (todoList 真相源在前端,同 schedule 先例:无授权卡、无 Rust 侧
  // respond 命令)。可选字段缺省 = 不上 wire(与 Rust None 对齐);无 ts
  // (前端生成)。回合进行中到达即落 store,故在 llmEventListener 的
  // conversation_id 闸门豁免名单内。
  // action:create(新建)/ dispatch(派发,按 item_id)/ report(感知
  // 回报,带 state/verdict/verdict_summary/evidence;2026-10-10 感知
  // 底座:verdict 五值 completed|in_progress|failed|uncertain|unrelated,
  // evidence 为可选证据来源引用)/ reflect(2026-09-25
  // commander spec §6.3:验收失败后的归因回写,带 cause/suggestion)。
  | { kind: "queue_mutation_requested"; mutation_id: string; conversation_id: string; action: "create" | "dispatch" | "report" | "reflect"; item_id?: string; title?: string; brief?: string; target_agent_id?: string; target_pane_id?: string; target_device_id?: string; source_pane_id?: string; context?: string; precondition?: string; watch_pane_id?: string; watch_device_id?: string; state?: string; verdict?: string; verdict_summary?: string; evidence?: string; cause?: string; suggestion?: string }
  // 2026-10-04(task_list 受控写):task_list 工具的 action="create" 由
  // Rust 发出,前端 taskMutations 校验后直接落 store(tasks 真相源在
  // 前端,同 queue 先例:无授权卡、无 Rust 侧 respond 命令)。可选字段
  // 缺省 = 不上 wire(与 Rust None 对齐);无 ts。回合进行中到达即落
  // store,故在 llmEventListener 的 conversation_id 闸门豁免名单内。
  // action 放宽为 string(目前只有 "create"),未知值前端 fail-closed。
  // folder 是文件夹**名字**(非 id),前端按名字解析。
  | { kind: "task_mutation_requested"; mutation_id: string; conversation_id: string; action: string; title?: string; folder?: string };

/** 仅本地Tauri出口的精确恢复元数据，channel/remote仍使用原事件正文。 */
export type LlmEvent = LlmEventBody & {
  turn_identity?: TurnIdentity;
  process_epoch?: string;
  runtime_turn_id?: string;
  event_seq?: number;
  current_holder?: boolean;
};

/** task_queue 工具的 create/dispatch/report/reflect 事件(2026-09-19;
 *  2026-09-21 增 dispatch;2026-09-25 增 reflect —— cause/suggestion 仅
 *  reflect 形态上 wire);wire 镜像见上方联合成员。 */
export type QueueMutationEvt = Extract<LlmEvent, { kind: "queue_mutation_requested" }>;

/** task_list 工具的 create 事件(2026-10-04 受控写);wire 镜像见上方
 *  联合成员。 */
export type TaskMutationEvt = Extract<LlmEvent, { kind: "task_mutation_requested" }>;
