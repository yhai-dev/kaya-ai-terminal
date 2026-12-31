import { ownerViewId } from "./turnRecovery";
// src/lib/llmClient.ts
//
// Thin wrapper around the Rust-side llm_chat Tauri command.
//
// INVARIANT: payload field names must be snake_case to match the Rust
// `ChatArgs` / `ChatOptions` / `llm_get_history` structs in
// `src-tauri/src/llm_commands.rs`. Tauri 2 does NOT auto-convert case for
// command arguments, and these structs do NOT carry
// `#[serde(rename_all = "camelCase")]`. Sending camelCase here causes
// serde to fail, the invoke promise rejects with an error whose `.message`
// is `undefined`, and the chat UI renders "启动失败: undefined" with no
// diagnostic. The Rust-side `chat_args_deserializes_js_payload` test
// (llm_commands.rs) locks the snake_case shape; the e2e spec
// `llm_chat_error_path` (chat.spec.ts) locks the error rendering.
// All other Tauri command wrappers in `src/lib/tauri.ts` already follow
// this convention — see `write_to_shell` / `audit_read_session` for
// the reference shape.

import { invoke } from "@tauri-apps/api/core";

import type { Locale } from "./locale";
import { isBuiltinProvider } from "./builtinProvider";
import { builtinModelSupportsThinking, useChatModels } from "./chatModels";
import { useStore, type ChatWorkspace } from "./store";
import { activeProfileProviderId, isChatModelSelectionMissing } from "./modelLibrary";

/**
 * 任务清单快照条目 —— runAgent 每次 turn 从 store.tasks(记录条目)
 * 投影出来(只带 title/completed/in_progress/folder,id/时间戳对 LLM
 * 无意义),喂给 Rust 侧 task_list 只读工具。Wire 上是 ChatArgs 顶层
 * `tasks` 字段(与 chat_session_id 同级,不在 options 里)。
 * v36: in_progress 三态(进行中);缺省 = false,Rust 端 serde default 兜底。
 * v50(2026-09-21 跨 Agent ToDoList 重设计):folder 投影还原 —— 投影
 * 文件夹名字(不传 id),未分组条目**不带该键**(undefined 序列化时被
 * JSON 丢弃,对齐 Rust None)。
 */
export interface TaskSnapshotItem {
  title: string;
  completed: boolean;
  in_progress: boolean;
  folder?: string;
}

/**
 * 定时任务快照条目(v41,2026-09-02 schedule_manage)—— runAgent 每次
 * turn 从 store.schedules 投影,喂给 Rust 侧 schedule_manage 工具的 list
 * 分支;mutation(remove / set_enabled)按 id 引用,所以**必须带 id**
 * (与 TaskSnapshotItem 刻意不带 id 不同)。Wire 上是 ChatArgs 顶层
 * `schedules` 字段(与 tasks 同级,不在 options 里),Rust 侧
 * `#[serde(default)]` 兜底老 client。字段全 snake_case,可选字段缺省
 * = 不上 wire(undefined 序列化时被 JSON 丢弃,对齐 Rust None)。
 */
export interface ScheduleSnapshotItem {
  id: string;
  prompt: string;
  kind: "interval" | "daily";
  interval_minutes?: number;
  daily_time?: string;
  enabled: boolean;
  last_run_at?: number;
  run_count?: number;
  max_runs?: number;
}

/**
 * 任务队列条目投影(2026-09-21 跨 Agent ToDoList,v50 重设计);带 id
 * (report 按 item_id 引用),与 tasks 刻意不带 id 不同。只投影
 * pending/running/failed(2026-10-10 四态起 done 是持久状态,由
 * queueSnapshotItems 过滤掉不上 wire)。可选字段缺省 = 不上
 * wire(undefined 序列化时被 JSON 丢弃,对齐 Rust None)。
 */
export interface QueueSnapshotItem {
  seq: number;
  id: string;
  title: string;
  brief: string;
  state: "pending" | "running" | "failed";
  target_agent_id: string;
  target_pane_id?: string;
  target_device_id?: string;
  /** 执行前置(自然语言,时机判断依据);无前置不带该键。 */
  precondition?: string;
  /** failed 时的原因(来自验收 verdict_summary);非 failed 不带该键。 */
  fail_reason?: string;
  /** failed 条目的结构化失败分类(2026-10-10,spec §7):agent_failed |
   *  sensing_failed | target_gone | env_blocked;与 Rust QueueItem 的
   *  fail_cause(serde default)逐字对齐;非 failed 或无归类不带该键。 */
  fail_cause?: string;
  /**
   * 2026-09-25(commander spec §6.3):failed 条目的归因(reflect 回合
   * 写入)。不上 ts(前端展示用),与 Rust QueueItemReflection
   * (kaya-core/llm/tools/task_queue.rs)逐字对齐;无归因此键不出现。
   */
  reflection?: { cause: string; suggestion: string };
}

/**
 * /agents 绑定目标(2026-09-15,远程访问 Phase 0-C)—— runAgent 每次 turn
 * 从 store.agentTarget 投影(camelCase → snake_case)。绑定前缀组装已下沉
 * Rust(kaya-core/llm/agent_binding.rs,桌面 / IM / 远程三端共用,spec
 * §7.2),前端**不再拼前缀文本**,只传这个结构化字段。Wire 上是 ChatArgs
 * 顶层 `agent_target`(与 tasks / host_turn 同级,不在 options 里);
 * 缺省 = 未绑定(undefined 序列化时被 JSON 丢弃,Rust serde default →
 * None)。字段类型与 Rust `AgentTargetBinding` 一一对应。
 */
export interface AgentTargetArg {
  tab_id: string;
  agent_id: string;
  display_name: string;
  label: string;
  /**
   * 最近状态锚点(watcher 报来的该 tab 最近一条事实状态,数据源
   * agentActivity.ts)。kind 原样透传(未知 kind 由 Rust 忽略、不附状态
   * 句);分钟数由 Rust 按 at_ms 自算(与 TS 旧逻辑同公式),前端只透传
   * 原始时间戳。缺省 = 无记录,前缀不附状态句。
   */
  recent_activity?: { kind: string; at_ms: number };
  /** 跨机目标绑定可选字段(Contract D):仅绑定远程实例时携带;tab_id 为纯净原生 UUID。 */
  device_id?: string;
  device_name?: string;
  generation?: string;
}

/**
 * 粘贴图片(2026-10-02,spec 2026-10-02-chat-image-paste-design.md §2.3):
 * llmChat options 里的图片条目(dataUrl 完整形态 `data:<mime>;base64,…`,
 * 映射层 llmChat 负责剥前缀成 `data_base64` 上 wire)。bytes 在 wire 上
 * 用不到(Rust 侧按 data_base64 解码后自算体积),这里只有 mime/dataUrl。
 */
export type CodexPermissionModeWire =
  | "read_only"
  | "ask_workspace"
  | "auto_workspace"
  | "full_access";
export type CodexCollaborationModeWire = "default" | "plan";
export type CodexReasoningEffortWire = "auto" | "low" | "medium" | "high" | "xhigh";

export interface OutboundImageWire {
  mime: string;
  dataUrl: string;
}

export interface ChatOptions {
  model: string;
  reasoningModel?: string;
  thinkingEnabled: boolean;
  apiKey: string;
  baseUrl?: string;
  scrubLevel?: string;
  /**
   * 统一模型库 provider id(Phase 3 Task 5):active profile 是 v2
   * `<provider_id>:<model_id>` 编码时携带(Rust 走统一 resolver:库解析
   * endpoint + 凭据,**wire 的 apiKey / baseUrl 被忽略**);legacy 裸 id /
   * 内置 / 非 v2 → undefined(旧路径逐字不变)。Snake-case as
   * `provider_id` on the wire(Rust `ChatOptions.provider_id`,
   * `#[serde(default)]` for old clients)。
   */
  providerId?: string;
  /**
   * Per-session id from the frontend (useStore.chatSessionId), used by the
   * Rust agent loop to write per-session debug payloads to
   * `~/.kaya/debug/<chatSessionId>/turn-N.json`. Required by
   * the wire format (Rust has no other way to know which session a turn
   * belongs to). Snake-case as `chat_session_id` on the wire.
   */
  chatSessionId: string;
  /**
   * 2026-10-24(review 轮 4 阻塞项):**本回合的前端身份**(listener 侧
   * `setTurnContext` 铸造的 `turnId`)。随 wire 上行,Rust 原样挂在提案
   * 事件上回传 —— 前端据此把提案**精确**归位到产出它的那一次回合。
   *
   * 为什么必须回传身份:桌面会话里一次 inline 回合被中止(⏹)后,同会话
   * 又起了普通回合 —— 被中止回合的工具调用仍可能跑完并发射提案
   * (`agent_config_analyze` 忽略 abort_rx,agent loop 直接 await 工具
   * 完成),而它的发射时刻晚于新回合的开始时刻 ⇒ 只按「事件 ts 之前最后
   * 一个窗口」推断会落到新回合头上 → inline 产物漏进 Chat 屏。来源标记
   * 区分不了同源的两个桌面回合,身份可以。
   *
   * Snake-case 为 `turn_id` on the wire(Rust `ChatArgs.turn_id`,
   * `#[serde(default)]` 兜底老 client = None → 提案不带身份,前端退回
   * 时间序推断,行为与改动前一致)。
   */
  turnId?: string;
  /** 设置页 inline 尝试身份;Rust 随提案事件原样回传,普通回合缺省。 */
  inlineOptimizeAttemptId?: string;
  /**
   * Frontend debug-capture toggle (useStore.debugCapture). Rust writes
   * the request payload immediately and the response payload on turn
   * exit when true. Snake-case as `debug_capture` on the wire.
   */
  debugCapture: boolean;
  /**
   * Builtin-chat mode (yunhou `/chat` proxy). When true, Rust ignores
   * api_key / base_url / model and uses the user's yunhou JWT (refreshed
   * per turn) against the yunhou endpoint — no personal LLM key needed.
   * Snake-case as `use_builtin_chat` on the wire (Rust `ChatOptions`
   * field, `#[serde(default)]` for old clients).
   */
  useBuiltinChat?: boolean;
  /**
   * 上下文窗口(agent loop 入口的 provider 无关历史裁剪)。来源:
   * useStore.llm.maxContextMessages(Settings 可调,默认 50)。Snake-case
   * 为 `max_context_messages` on the wire;Rust 侧 None = 不裁剪。
   */
  maxContextMessages?: number;
  /**
   * 快速决策层开关(2026-09-22,Phase 1-d)。来源:useStore.llm.
   * decisionEnabled(Settings「快速决策层」开关,persist v52,默认 true)。
   * true 时 Rust llm_chat 入口先做轻量路由判断,高置信「不需要工具」走
   * 瘦身回合(空工具表 + 轻量 system prompt);false/缺省 = 永远完整回合
   * (旧版行为)。Snake-case 为 ChatOptions 内层 `decision_enabled`
   * (Rust 侧 `#[serde(default)]` 兜底老 client = false,fail closed)。
   */
  decisionEnabled?: boolean;
  /**
   * 内置模型选择器(2026-09-28,model picker):用户显式选择的目录模型
   * id;undefined / 空串 = 「跟随默认」(请求体不出现 model 字段,
   * 服务端默认模型生效 —— 不允许把默认模型 id 显式钉住,需求文档
   * §3.2)。仅 useBuiltinChat = true 时有意义。Snake-case 为
   * ChatOptions 内层 `builtin_model`(Rust 侧 `#[serde(default)]`
   * 兜底老 client = None;wire tripwire:chat_args_builtin_model_*)。
   */
  builtinModel?: string;
  /**
   * Locale for the LLM system prompt. Frontend reads
   * `useStore.getState().locale` and ships it on every `llm_chat` invoke.
   * Rust `ChatOptions.locale` (kebab-case rename via serde) feeds
   * `system_prompt::load_system_prompt(locale, ...)`. Wire field name
   * is `locale` (kebab-case enum variant, e.g. `"zh-CN"` / `"en"`) —
   * see `crates/kaya-core/src/llm/locale.rs::Locale` serde rename.
   *
   * Optional for back-compat with pre-v20 clients; Rust defaults to
   * Locale::ZhCn when missing.
   *
   * Typed as `Locale` (not `string`) so the TS compiler catches
   * typos like `"English"` or `"zh_CN"` (underscore) at the call site —
   * `chat_args_locale_field_deserializes_kebab_case` (Rust tripwire)
   * catches the rest at the wire boundary.
   */
  locale?: Locale;
  /**
   * 任务清单快照(见 TaskSnapshotItem)。可选 —— 缺省时 Rust
   * `ChatArgs.tasks` 走 `#[serde(default)]` 按空清单处理,老流程
   * / 测试不受影响。
   */
  tasks?: TaskSnapshotItem[];
  /**
   * 定时任务快照(v41,见 ScheduleSnapshotItem)。可选 —— 缺省时 Rust
   * `ChatArgs.schedules` 走 `#[serde(default)]` 按空清单处理。
   */
  schedules?: ScheduleSnapshotItem[];
  /**
   * 任务队列快照(2026-09-19,见 QueueSnapshotItem)。可选 —— 缺省时
   * Rust `ChatArgs.queue_snapshot` 走 `#[serde(default)]` 按空队列处理;
   * 投影组装在后续任务(本任务只加类型,`undefined` 不上 wire,
   * 对齐 schedules 口径)。
   */
  queue_snapshot?: QueueSnapshotItem[];
  /** host 感知/反思 prompt 的 task_ref_N 有序映射；独立 wire 元数据，不进入 provider 正文。 */
  queue_item_ids?: string[];
  /**
   * coding 模式总闸(2026-08-17)。来源:useStore.codingMode(顶栏
   * 开关,persist 持久化)。true 时 Rust 才注册 terminal_write ——
   * chat 向 coding agent tab 写输入的唯一通道;false/缺省时工具不
   * 注册(serde default fail closed),模型连工具名都看不到。监控
   * (通知卡片 / Agent 工作台)是只读链路,不受此闸影响。
   * Wire 字段为 args 顶层 `coding_mode`(与 debug_capture 同级,
   * 非 ChatOptions)。
   */
  codingMode?: boolean;
  /**
   * Coding 自动感知汇报的只读工具 profile。独立于 coding_mode：true 时
   * Rust 在完整注册后仅保留必要只读工具，任务/日程/配置/Agent 变更
   * 与非必要网络工具全部 fail-closed。缺省字段由 Rust serde default=false
   * 保持旧 client 的普通完整回合语义。
   */
  readOnlyReport?: boolean;
  /**
   * host 自动回合标记(2026-09-06,H1 修复配套)。来源:runAgent 的
   * messageKind === "host"(定时任务 / 授权补回合等自动回合)。
   * true 时 Rust 在 llm_chat 注册点发现本 conv 有 IM 渠道
   * 在途回合(turn_origins)则不抢(不 signal-prev),直接返回
   * `host_turn_skipped:` 前缀 Err —— 前端 runAgent 识别后静默放弃。
   * Wire 字段为 args 顶层 `host_turn`(与 coding_mode 同级,非
   * ChatOptions);Rust 侧 `#[serde(default)]` 兜底老 client = false。
   */
  hostTurn?: boolean;
  /**
   * 必须可见答复标记(2026-09-29 复审 #3,spec §1.5):host 回合中
   * 「给用户看的提问/汇报」(时机询问 / 工作台手动汇报 / 定时任务触发)
   * 置 true —— Rust 确认模型回了 [silent] 后注入一次纠偏 nudge 重试;
   * 重试仍静默才接受静默。普通回合与不须答复的 host 回合(监控通知 /
   * 授权补回合 / 队列派发)恒 false / 缺省。Wire 字段为 args 顶层
   * `must_reply`(与 host_turn 同级,非 ChatOptions);Rust 侧
   * `#[serde(default)]` 兜底老 client = false。
   */
  mustReply?: boolean;
  /**
   * /agents 绑定目标(见 AgentTargetArg,2026-09-15 Phase 0-C)。来源:
   * useStore.agentTarget(/agents 卡片 / Agents 侧栏绑定的会话级内存态)。
   * 绑定前缀由 Rust 在 scrub 后拼到最终文本;前端不再拼前缀。Wire 字段
   * 为 args 顶层 `agent_target`(与 tasks 同级,非 ChatOptions)。
   */
  agentTarget?: AgentTargetArg;
  /**
   * 粘贴图片(2026-10-02):用户消息携带的图片。**独立顶层字段**上 wire
   * (args.images,与 tasks / schedules 同级;**不进** buildChatOptions /
   * providerOptionsWire —— 那是 provider 身份字段专用),不进 user_text
   * (防 32KiB input guard 把 base64 截断)。缺省 = 无图(undefined 不上
   * wire,Rust `ChatArgs.images` `#[serde(default)]` → 空 vec,老流程
   * 零影响)。Rust 侧逐张复验(≤4 张 / ≤5MB / mime 白名单),内置模型按
   * OpenAI 标准多模态 `image_url` 数组经网关转发。
   */
  images?: OutboundImageWire[];
  /**
   * IM 镜像降噪 ①(2026-10-07):host 回合的一句话展示摘要(runAgent 的
   * displayText 经 guard 后)。Rust 随 UserMessageCommitted 的
   * display_content 扇出到 IM 镜像 —— UserEcho 回显这句摘要而非完整
   * 机器指令全文。普通回合缺省(undefined 不上 wire,Rust None → 回显
   * content 全文,行为不变)。Wire 字段为 args 顶层 `display_content`
   * (与 host_turn 同级,非 ChatOptions);Rust 侧 `#[serde(default)]`
   * 兜底老 client → None(tripwire:chat_args_display_content_*)。
   */
  displayContent?: string;
  visibleUserText?: string;
  /**
   * IM 镜像降噪 ②(2026-10-07):显式 host 回合(如时机询问)可携带
   * 事件标记。Rust 确认本回合
   * 扇出到 IM 镜像后,消费掉 notify() 为同一 (tab_id, kind) 登记的
   * 延迟通知(pending_notify),同一事件不再「通知 push + 回合镜像」
   * 双发。字段口径与 AgentTargetArg 同:TS 接口直接用 snake_case,
   * wire 原样透传(args 顶层 `interaction_notice`);Rust 侧
   * `#[serde(default)]` 兜底老 client → None(tripwire:
   * chat_args_interaction_notice_*)。
   */
  interactionNotice?: { tab_id: string; kind: string };
  /** Chat 明确选择的工作目录，含宿主校验的项目与授权版本。 */
  chatWorkspace?: ChatWorkspace;
  /** /sessions 精确恢复，仅随普通用户首发提交给宿主。 */
  resumeFingerprint?: string;
  /** 稳定用户消息身份；Source sequence 由 Rust Engine 在事务内分配。 */
  sourceEvent?: { event_id: string; observed_at: string };
  coordinationContext?: import("./coordinationThreadContext").ThreadWorkContext;
  /**
   * 双运行时 Chat 执行引擎（P1a Task 8）：
   * 桌面 Chat 与手动压缩始终发送 Codex，辅助模型调用保持独立。
   */
  runtime?: "codex";
  /**
   * 回合边界切换引擎时携带的一次性受控交接摘要（P1a Task 8）：
   * 仅顶层 `args.handoff_summary` 上 wire；空串/缺省整键省略。
   */
  handoffSummary?: string;
  /** 原生 Codex 权限档位（Layer 4 契约；Layer 5 受 native_capabilities_enabled 门控后透传）。 */
  codexPermissionMode?: CodexPermissionModeWire;
  /** 原生 Codex 协作模式（Default / Plan）。 */
  codexCollaborationMode?: CodexCollaborationModeWire;
  /** 原生 Codex 推理强度（Auto / Low / Medium / High / XHigh）。 */
  codexReasoningEffort?: CodexReasoningEffortWire;
  /** 原生 Codex 外部生态授权开关（MCP / Plugins / Marketplaces，默认 false）。 */
  codexAllowExternalEcosystem?: boolean;
}

/**
 * ChatOptions 的 provider 身份子集(client 构造相关字段)—— 与 turn 级
 * 字段(chatSessionId/debugCapture/tasks/codingMode/hostTurn/agentTarget/
 * handoffSummary)相对。llmChat 与 llmDecide 的 options 来源都从这里出。
 */
export type ChatProviderOptions = Pick<
  ChatOptions,
  | "model"
  | "reasoningModel"
  | "thinkingEnabled"
  | "apiKey"
  | "baseUrl"
  | "scrubLevel"
  | "useBuiltinChat"
  | "maxContextMessages"
  | "decisionEnabled"
  | "builtinModel"
  | "locale"
  | "runtime"
> & {
  /**
   * 统一模型库 provider id(Phase 3 Task 5):active profile 是 v2
   * `<provider_id>:<model_id>` 编码时携带(Rust 走统一 resolver:库解析
   * endpoint + 凭据,**wire 的 apiKey / baseUrl 被忽略**);legacy 裸 id /
   * 内置 / 非 v2 → undefined(旧路径逐字不变)。providerOptionsWire 在
   * providerId 存在时省略 apiKey / baseUrl —— 明文 key 不再上 wire。
   */
  providerId?: string;
};

/**
 * 快速决策层(2026-09-22,Phase 1-c):provider 身份字段的唯一构造点 ——
 * llm.ts runAgent 与下方 llmDecide 共用,两处字段集合必须永远一致
 * (抽函数就是为了消除「两处各自维护漂移」的可能)。
 *
 * 放在 llmClient.ts(叶子模块)而非 llm.ts:llm.ts 静态 import 本模块
 * (llmChat),若 helper 放 llm.ts 而 llmDecide 在本模块,会形成
 * llm ↔ llmClient 静态环(项目惯例:agentActivity / builtinProvider
 * 都是为断环而生的叶子模块)。
 *
 * state 参数:runAgent 传 turn 入口快照(在途 turn 不随中途改设置变化,
 * 与 chatSessionId 快照同语义);llmDecide 缺省读当前值。
 */
export function buildChatOptions(
  state: ReturnType<typeof useStore.getState> = useStore.getState(),
): ChatProviderOptions {
  // Phase 3 Task 5:统一模型库 provider id(判定口径见
  // modelLibrary.ts::activeProfileProviderId —— 四个消费点共用,review I4)。
  const providerId = activeProfileProviderId(state);
  return {
    model: state.llm.model,
    reasoningModel: state.llm.reasoningModel,
    // model picker(2026-09-28,E1):thinking_enabled 服务端原样透传、
    // 不按模型能力剥离 —— 选了静态清单(BUILTIN_MODELS_NO_THINKING)
    // 里不接 thinking 的内置模型时,发送侧强制 off。SettingsModels 的
    // checkbox 只是视觉禁用(存储值不动,切回支持的模型即恢复);真正的
    // 防线必须在 wire 构造点,否则 UI 显示关、wire 仍发 true → 上游
    // 可能 400。「跟随默认」(空 id)按支持处理,不限制。
    thinkingEnabled:
      state.llm.thinking &&
      (!isBuiltinProvider(state.llm.provider) ||
        builtinModelSupportsThinking(
          state.builtinChatModel,
          useChatModels.getState().models,
        )),
    // Round-138:内置模式不上发残留 api_key(自备 key 时代遗留值对内置
    // 无意义,Rust 侧忽略,但 wire 不携带更干净;注释与实际行为一致)。
    apiKey: isBuiltinProvider(state.llm.provider) ? "" : state.llm.apiKey,
    baseUrl: state.llm.baseUrl,
    scrubLevel: state.scrubLevel,
    // Round-138: 内置聊天(yunhou /chat 代理)。provider === "yunhou"
    // 时不携带个人 key —— Rust 侧用 yunhou JWT 走代理,忽略
    // api_key/base_url/model。未登录/未订阅时 Rust 的 require_login /
    // require_paid_access 硬门会先挡(entitlement: 前缀错误)。
    useBuiltinChat: isBuiltinProvider(state.llm.provider),
    maxContextMessages: state.llm.maxContextMessages,
    // 2026-09-22(Phase 1-d):快速决策层开关( persist v52,默认 true)。
    // 恒发;Rust 侧缺省 = false(fail closed,行为与旧版一致)。
    decisionEnabled: state.llm.decisionEnabled,
    // model picker(2026-09-28):内置模型选择(persist v54 顶层字段,
    // "" = 跟随默认)。非内置模式恒 undefined 不上 wire。
    builtinModel: isBuiltinProvider(state.llm.provider)
      ? state.builtinChatModel || undefined
      : undefined,
    // Locale for the LLM system prompt (zh-CN | en)。runAgent 传入口
    // 快照:在途 turn 用用户按 Enter 时的 locale,不随中途切换变化。
    // Wire 字段名 MUST stay snake_case(Rust ChatOptions.locale)。
    locale: state.locale ?? "zh-CN",
    // Phase 3 Task 5:库 provider 路由(见上)。
    providerId,
    runtime: "codex",
  };
}

/**
 * ChatProviderOptions → wire 形态(snake_case)。llmChat / llmDecide
 * 共用 —— 与 Rust `ChatOptions` 字段一一对应,两处映射必须永远一致
 * (tripwire:chat_args_* / decide_args_* cargo 测试 + 本文件头注释)。
 */
function providerOptionsWire(o: ChatProviderOptions, auxiliary = false) {
  // Phase 3 Task 5:provider_id 存在 = Rust 走统一 resolver(库解析 endpoint
  // + 凭据)—— api_key / base_url 一律不上 wire(明文 key 不再过 IPC;
  // Rust 侧对伪造值防御性忽略,此处省略让 wire 形状即事实)。undefined 时
  // 整键省略,旧路径逐字不变(Rust serde default → None)。
  const providerRoute = o.providerId || undefined;
  return {
    model: o.model,
    reasoning_model: o.reasoningModel,
    thinking_enabled: o.thinkingEnabled,
    ...(auxiliary && !providerRoute ? { api_key: o.apiKey, base_url: o.baseUrl } : {}),
    // undefined 时整键省略(与 builtin_model 同一惯例;Rust serde
    // default → None = 旧路径)。
    ...(providerRoute ? { provider_id: providerRoute } : {}),
    scrub_level: o.scrubLevel,
    locale: o.locale,
    use_builtin_chat: o.useBuiltinChat ?? false,
    max_context_messages: o.maxContextMessages,
    // 2026-09-22(Phase 1-d):快速决策层开关恒发(?? false fail closed,
    // 与 use_builtin_chat / coding_mode 同一惯例;缺省 = 旧版完整回合)。
    decision_enabled: o.decisionEnabled ?? false,
    // model picker(2026-09-28):显式选择才上 wire;undefined 时 JSON
    // 序列化整键省略,Rust serde default → None(跟随默认)。
    builtin_model: o.builtinModel || undefined,
  };
}

/** Start a chat turn. Returns a message ID, `coordination:duplicate` or `coordination:queued_without_chat`. */
export async function llmChat(
  conversationId: string,
  userText: string,
  options: ChatOptions,
): Promise<string> {
  return invoke<string>("llm_chat", {
    args: {
      conversation_id: conversationId,
      user_text: userText,
      // 2026-09-22(Phase 1-c):provider 身份字段的 snake_case 映射抽成
      // providerOptionsWire(llmDecide 共用),字段与抽出前逐一相同。
      options: {
        ...providerOptionsWire(options),
        runtime: "codex",
        ...(options.codexPermissionMode !== undefined
          ? { codex_permission_mode: options.codexPermissionMode }
          : {}),
        ...(options.codexCollaborationMode !== undefined
          ? { codex_collaboration_mode: options.codexCollaborationMode }
          : {}),
        ...(options.codexReasoningEffort !== undefined
          ? { codex_reasoning_effort: options.codexReasoningEffort }
          : {}),
        ...(options.codexAllowExternalEcosystem !== undefined
          ? { codex_allow_external_ecosystem: options.codexAllowExternalEcosystem }
          : {}),
      },
      chat_session_id: options.chatSessionId,
      owner_view_id: ownerViewId(),
      // 2026-10-24(review 轮 4 阻塞项):本回合身份上行,Rust 原样回传
      // 到提案事件 —— 前端据此把提案精确归位到产出它的回合(仅靠 emit ts
      // 推断会把「被中止回合的迟到提案」算到后起的回合头上)。
      // undefined 不上 wire(与 tasks / schedules 同一惯例),Rust serde
      // default → None。
      turn_id: options.turnId,
      inline_optimize_attempt_id: options.inlineOptimizeAttemptId,
      debug_capture: options.debugCapture,
      tasks: options.tasks,
      // v41(2026-09-02):定时任务快照(schedule_manage 工具 list 的数据源,
      // mutation 按 id 引用)。undefined 时不上 wire,Rust serde default
      // 兜底为空清单(与 tasks 同一惯例)。
      schedules: options.schedules,
      // 任务队列快照(2026-09-19,task_queue 工具 list 的数据源,report
      // 按 id 引用):与 schedules 同一位置/同一惯例(undefined 不上 wire)。
      queue_snapshot: options.queue_snapshot,
      ...(options.hostTurn && options.queue_item_ids
        ? { queue_item_ids: [...options.queue_item_ids] }
        : {}),
      // 2026-10-02 粘贴图片:独立字段上 wire(不进 user_text,防 32KiB
      // guard 截断;Rust 侧逐张白名单复验)。undefined 不上 wire,与
      // tasks/schedules 同一惯例。
      images: options.images?.map((i) => ({
        mime: i.mime,
        data_base64: i.dataUrl.slice(i.dataUrl.indexOf(",") + 1),
      })),
      // coding 模式总闸:恒发(?? false),Rust 侧仅在为 true 时注册
      // terminal_write;缺省/旧 client 由 serde default 兜底 false,
      // fail closed(与 use_builtin_chat 的恒发约定一致)。
      coding_mode: options.codingMode ?? false,
      // 自动汇报的只读 profile 仅在 true 时上 wire；旧 client 缺省 false。
      ...(options.readOnlyReport === true ? { read_only_report: true } : {}),
      // host 自动回合标记(2026-09-06):恒发(?? false),与 coding_mode
      // 同一惯例;Rust 仅在 true 且本 conv 有 IM 在途回合时返回
      // `host_turn_skipped:` 让位于 IM 回合。
      host_turn: options.hostTurn ?? false,
      // must_reply(2026-09-29 复审 #3):恒发(?? false),与 host_turn
      // 同一惯例;Rust 在确认静默后注入一次纠偏 nudge 重试。
      must_reply: options.mustReply ?? false,
      // /agents 绑定目标(2026-09-15,Phase 0-C):可选 —— undefined 不上
      // wire,Rust serde default → None(无前缀),与 tasks / schedules
      // 同一惯例。
      agent_target: options.agentTarget,
      // IM 镜像降噪 ①/②(2026-10-07):可选 —— undefined 不上 wire,
      // Rust serde default → None,与 agent_target 同一惯例。
      display_content: options.displayContent,
      ...(options.visibleUserText !== undefined ? { visible_user_text: options.visibleUserText } : {}),
      interaction_notice: options.interactionNotice,
      chat_workspace: options.chatWorkspace,
      ...(options.resumeFingerprint ? { resume_fingerprint: options.resumeFingerprint } : {}),
      source_event: options.sourceEvent,
      coordination_context: options.coordinationContext,
      // P1a Task 8:回合边界切换携带的受控交接摘要；空串或缺省整键省略。
      ...(options.handoffSummary ? { handoff_summary: options.handoffSummary } : {}),
    },
  });
}

/**
 * 2026-09-06(H1 修复配套):查询某 conv 是否有在途回合 —— host 回合
 * 开火前的预检闸,避免 signal-prev 杀掉 IM 渠道在途回合。真正的互斥在
 * Rust llm_chat 注册点
 * (turn_origins + host_turn),本查询只是提前避让;查询失败应按
 * 「不 busy」fail-open 处理(调用方约定)。
 * Wire 形状与 llm_abort 同:`{ args: { conversation_id } }`。
 */
export async function llmConvBusy(conversationId: string): Promise<boolean> {
  return invoke<boolean>("llm_conv_busy", {
    args: { conversation_id: conversationId },
  });
}

/** Abort an in-progress chat turn. */
export async function llmAbort(conversationId: string, turnId?: string): Promise<void> {
  return invoke("llm_abort", {
    args: { conversation_id: conversationId, ...(turnId ? { turn_id: turnId } : {}) },
  });
}

// ─── 快速决策层(2026-09-22,Phase 1-c)────────────────────────────────

export interface DecideQuestionSpec {
  id: string;
  instruction: string;
  /** 有 options = Choice(枚举选一);缺省 = Noul(是否概率 0-1) */
  options?: string[];
}

export interface DecideAnswer {
  id: string;
  choice: string | null;
  noul: number | null;
  confidence: number;
}

/** 快速决策层(2026-09-22,Phase 1-c):一次性回答若干封闭判断问题。
 *  options 与 llm_chat 同来源(buildChatOptions() —— 上方共享 helper,
 *  与 runAgent 的字段集合永远一致)。Wire 内层全 snake_case;Rust 侧
 *  tripwire:decide_args_deserializes_js_payload /
 *  decide_args_rejects_camel_case_payload(llm_commands.rs)。
 *  失败(门禁 / 超时 / 非法答案)以 reject 透出,调用方约定 fail-open。 */
export async function llmDecide(
  stateText: string,
  questions: DecideQuestionSpec[],
): Promise<DecideAnswer[]> {
  const state = useStore.getState();
  if (isChatModelSelectionMissing(state)) throw new Error("chat_model_unavailable");
  const res = await invoke<{ answers: DecideAnswer[] }>("llm_decide", {
    args: {
      state_text: stateText,
      questions: questions.map((q) => ({
        id: q.id,
        instruction: q.instruction,
        // 缺省显式置 null(而不是 undefined 丢键):wire 上两种形态都
        // 反序列化为 Rust None,显式 null 让 wire 断言可锁死。
        options: q.options ?? null,
      })),
      // options 与 llm_chat 同一份 ChatOptions 的 provider 身份子集,
      // camel→snake 映射也共用(llmChat 同一函数),接收方恒等于用户
      // 已选 provider。
      options: providerOptionsWire(buildChatOptions(state), true),
    },
  });
  return res.answers;
}

/** Create a new conversation. Returns the new conversation ID. */
export async function llmNewConversation(): Promise<string> {
  return invoke<string>("llm_new_conversation");
}

// ─── /compact 会话压缩(2026-10-02)────────────────────────────────────

/** `llm_compact_conversation` 返回(Rust CompactResult,snake_case wire)。 */
export interface CompactResult {
  summary: string;
  dropped_messages: number;
}

/** /compact 仅压缩当前 Codex 线程，路由取自发起操作时的模型快照。 */
export async function llmCompactConversation(
  conversationId: string,
  snapshot?: ChatProviderOptions,
): Promise<CompactResult> {
  const state = useStore.getState();
  if (!snapshot && isChatModelSelectionMissing(state)) throw new Error("chat_model_unavailable");
  const o = snapshot ?? buildChatOptions(state);
  // 压缩与 Chat 均只传模型库身份，缺少路由时也不发送旧凭据。
  const providerRoute = o.providerId || undefined;
  return invoke<CompactResult>("llm_compact_conversation", {
    args: {
      conversation_id: conversationId,
      runtime: "codex",
      ...(o.useBuiltinChat && o.builtinModel ? { builtin_model: o.builtinModel } : {}),
      options: {
        model: o.model,
        use_builtin_chat: o.useBuiltinChat ?? false,
        ...(providerRoute ? { provider_id: providerRoute } : {}),
        locale: o.locale,
      },
    },
  });
}

/**
 * Round-23: read the latest conversation-persist write error
 * (None if the last write succeeded). The Tauri command is a
 * singleton exception per CLAUDE.md "Tauri command call shape"
 * (no `args` field). Frontend reads this on app boot and after
 * each chat turn; if non-null, renders a banner in the chat
 * panel so the user knows their conversation history is no
 * longer being persisted (e.g. disk full, read-only mount).
 */
export async function llmLastPersistError(): Promise<string | null> {
  return invoke<string | null>("llm_last_persist_error");
}

/**
 * Round-117: 读累计 dropped persist snapshot 数 (process lifetime) ——
 * 慢盘下 try_send 满 256 槽就会 drop 后续 snapshot,内存 state 保留
 * 但磁盘没追上。这个 counter 让用户能看到 drops 有没有发生。
 * SettingsDebug (dev-only) 5s 轮询一次。
 * Singleton exception (no `args` field),per CLAUDE.md.
 */
export async function llmPersistDrops(): Promise<number> {
  return invoke<number>("llm_persist_drops");
}

/** Tavily search: configure API key and feature flags. */
export async function searchSetConfig(args: {
  tavily_api_key: string | null;
  tavily_search_enabled: boolean;
  tavily_extract_enabled: boolean;
}): Promise<void> {
  return invoke<void>("search_set_config", { args });
}

/** Tavily search: probe connectivity with the given API key. */
export async function searchTestConnection(args: {
  tavily_api_key: string;
}): Promise<void> {
  return invoke<void>("search_test_connection", { args });
}

// Note: `llmGetHistory` and `llmListConversations` removed in round-11
// (no production consumer). The Rust agent loop reads
// `ConversationStore::messages()` directly — IPC would just be an
// unnecessary hop. Re-add when a chat-history / sidebar UI consumer
// actually needs them.
