// src-tauri/src/llm_commands.rs
//
// Tauri command handlers for the LLM backend.
//
// The agent loop (`run_chat_loop`), the `MAX_TOOL_STEPS` /
// `STREAM_IDLE_TIMEOUT` constants, the `AbortFlagGuard` /
// `DebugCaptureResponseGuard` RAII types, and the
// `extract_tool_calls_from_stream` / `emit_finish` helpers all live
// in `kaya_core::llm::agent` (extracted in Task 5 of the
// kaya-cli refactor). This file is now the Tauri-flavored
// boundary: wire-shape structs (`ChatArgs` / `ChatOptions` /
// `AbortArgs` / `GetHistoryArgs`), the `TauriLlmEventSink`
// adapter, the request-side `write_debug_request` helper, and the
// 4 `#[tauri::command]` handlers (`llm_chat` / `llm_abort` /
// `llm_new_conversation` / `llm_last_persist_error`).

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::watch;

use futures::{FutureExt, StreamExt};
use kaya_core::llm::client::{ChatRequest, LlmError};
use kaya_core::llm::types::{Role, StreamEvent};

use crate::auth_tauri::AuthState;
use kaya_core::debug::io as debug_io;
use kaya_core::llm::agent;
#[cfg(test)]
use kaya_core::llm::agent::run_chat_loop_with_turn_scope;
use kaya_core::llm::agent_events::LlmEventSink;
use kaya_core::llm::agent_situation::render_live_local_agy_situation_block as agy_block;
use kaya_core::llm::client::LLMClient;
#[cfg(test)]
use kaya_core::llm::events::{drain_and_emit, spawn_batch_loop, LlmEventEmitter};
use kaya_core::llm::events::{emit_through, LlmEvent};
use kaya_core::llm::locale::Locale;
use kaya_core::llm::scrub::ScrubLevel;
use kaya_core::llm::state::LLMState;
use kaya_core::llm::tools::tavily;
use kaya_core::llm::types::{ImageAttachment, Message, ToolDefinition};

use crate::auth_region::{users_base, Region};
use crate::channel_tauri::{build_mirror_sink, ChannelState};
use kaya_core::coordination::source::{
    Actor, ActorKind, ConsumeEventCommand, DecisionInput, DecisionKind, Disposition, Trust,
};

// ─── Command types ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct ChatOptions {
    pub model: String,
    /// `#[serde(default)]` 兜底老 client 没有 reasoning_model 字段的情况 —— 跟
    /// `ChatArgs.chat_session_id` / `debug_capture` 一致,legacy 默认 None 让
    /// agent loop 走 preset fallback 而不是 deserialization 失败(review task #20)。
    #[serde(default)]
    pub reasoning_model: Option<String>,
    pub thinking_enabled: bool,
    /// BYOK api_key。**库 provider 路由时前端整键省略**(凭据由 Rust 从
    /// keychain 解析,明文 key 不再上 wire)—— `#[serde(default)]` 兜底
    /// 空串;空串在 provider 路由下被忽略,legacy 路径的空串语义与省略前
    /// 逐字一致(review C1 配套:此前无 default,省略即反序列化失败,
    /// 库 provider 的 Chat 主路径整个不可达)。
    #[serde(default)]
    pub api_key: String,
    /// Base URL for the OpenAI-compatible endpoint. The Settings UI
    /// always populates this (preset auto-fills it), so the field is
    /// effectively required; we keep it `Option<String>` for backward
    /// compat with old client payloads and to lock the wire format
    /// (`chat_args_optional_fields_default_to_none` test).
    #[serde(default)]
    pub base_url: Option<String>,
    /// 统一模型库 provider id(Phase 3 Task 5):存在 = 走
    /// `统一网关的模型库路由解析`(**wire 的 api_key / base_url
    /// 被完全忽略**,凭据由 Rust 从 keychain 解析 —— 明文 key 不再上
    /// wire);None = 旧路径逐字不变(内置走 yunhou;BYOK 用 wire 的
    /// api_key + base_url)。前端只在 active profile 是 v2
    /// `<provider_id>:<model_id>` 编码时携带(legacy 裸 id 不带)。
    /// `#[serde(default)]` 兜底老 client → None。
    #[serde(default)]
    pub provider_id: Option<String>,
    /// Scrub level for tool output redaction (strict | balanced | minimal).
    #[serde(default)]
    pub scrub_level: Option<String>,
    /// Locale for the LLM system prompt (zh-CN | en). Frontend reads
    /// `useStore.getState().locale` and ships it on every `llm_chat` invoke
    /// so the chat loop can dispatch to the right `load_system_prompt(locale, ...)`.
    ///
    /// `#[serde(default)]` 兜底老 client(pre-v20 / 任何 v20 之前版本):
    /// 旧 payload 没 locale 字段 → 默认 `Locale::default()` = `Locale::ZhCn`,
    /// 走中文 prompt 跟 v20 之前行为一致。
    ///
    /// Wire format: kebab-case "zh-CN" / "en" 跟 serde rename 一致
    /// (`Locale` enum 用 `#[serde(rename = "zh-CN")]` / `#[serde(rename = "en")]`)。
    #[serde(default)]
    pub locale: Locale,
    /// 内置聊天开关(yunhou `/chat` 代理)。true 时忽略 api_key / base_url /
    /// model 字段 —— 服务端用自己的 DeepSeek key 代答,客户端只提供
    /// yunhou JWT(由 `chat_access_token` 每次 refresh 获取)。
    ///
    /// `#[serde(default)]` 兜底老 client:旧 payload 没这个字段 → false,
    /// 走原有 OpenAI-compatible 路径,行为不变。
    #[serde(default)]
    pub use_builtin_chat: bool,
    /// 上下文窗口(agent loop 入口的 provider 无关历史裁剪)。前端
    /// useStore.llm.maxContextMessages(Settings 可调,min 4 / max 200,
    /// 默认 50)。`#[serde(default)]` 兜底老 client:None = 不裁剪,
    /// 行为与旧版一致。内置模式在此之后仍经 trim_for_proxy 服从代理
    /// 限额(两层不冲突:本层统一用户体验,proxy 层服从服务端契约)。
    #[serde(default)]
    pub max_context_messages: Option<usize>,
    /// 快速决策层开关(2026-09-22,Phase 1-b):开 = llm_chat 入口先做轻量
    /// 路由判断,判定「不需要工具」且高置信时走瘦身回合(空工具表 +
    /// 轻量 system prompt)。`#[serde(default)]` 兜底老 client = false
    /// (行为与旧版一致)。wire 测试:chat_args_decision_enabled_defaults_false。
    #[serde(default)]
    pub decision_enabled: bool,
    /// 内置模型选择器(2026-09-28,model picker):用户显式选择的目录模型
    /// id;None / 空串 = 「跟随默认」(请求体不出现 model 字段,服务端
    /// 默认模型生效 —— 不允许把默认模型 id 显式钉住,需求文档 §3.2)。
    /// 仅 `use_builtin_chat = true` 时生效;BYOK 路径忽略(模型仍走
    /// `model` 字段)。`#[serde(default)]` 兜底老 client:无字段 → None,
    /// 行为与 picker 之前逐字节一致。
    #[serde(default)]
    pub builtin_model: Option<String>,
    /// 双运行时 Chat 执行引擎选择（P1a Task 7）：
    /// 只接受 Codex 或缺省。旧 Native 标记会在任何提交前被拒绝。
    ///
    /// `#[serde(default)]` 兜底老 client → `None`。
    #[serde(default)]
    pub runtime: Option<kaya_core::chat_runtime::ChatRuntimeKind>,
    #[serde(default)]
    pub codex_permission_mode:
        Option<kaya_core::chat_runtime::codex_interaction::CodexPermissionMode>,
    #[serde(default)]
    pub codex_collaboration_mode:
        Option<kaya_core::chat_runtime::codex_interaction::CodexCollaborationMode>,
    #[serde(default)]
    pub codex_reasoning_effort:
        Option<kaya_core::chat_runtime::codex_interaction::CodexReasoningEffort>,
    #[serde(default)]
    pub codex_allow_external_ecosystem: bool,
}

#[derive(Deserialize)]
pub struct ChatArgs {
    pub conversation_id: String,
    /// 仅 /sessions 选定原线程后的首次用户输入携带，由宿主核验。
    #[serde(default)]
    pub resume_fingerprint: Option<String>,
    #[serde(default)]
    pub coordination_context: Option<kaya_core::coordination::router::ThreadWorkContext>,
    pub user_text: String,
    pub options: ChatOptions,
    /// Frontend per-session id (useStore.chatSessionId). Required by
    /// the agent loop to write per-session debug payloads to
    /// `~/.kaya/debug/<chatSessionId>/turn-N.json`. Rust has
    /// no other way to know which session a turn belongs to (the
    /// conversation_id is per-LLM-thread, not per-user-session).
    ///
    /// `#[serde(default)]` 兜底:老 client(LLM Rust 化之前的版本)不带
    /// 这个字段,默认空字符串,debug 写盘路径因 `chat_session_id.is_empty()`
    /// 短路掉,跟 Rust 化前的行为一致 —— `chat_args_missing_debug_fields_default_safely`
    /// 测试锁这条不变量。
    #[serde(default)]
    pub chat_session_id: String,
    /// 2026-10-24(review 轮 4 阻塞项):**本回合的前端身份**(`turnId`)——
    /// 前端 listener 建回合窗口时铸造,随本参数上行;Rust 原样挂在提案
    /// 事件 `AgentConfigOptimizeProposed.turn_id` 上回传,前端据此把
    /// 提案**精确**归位到产出它的那一次回合。
    ///
    /// 为什么必须回传身份:桌面会话里一次 inline 回合被中止(⏹)后,同会话
    /// 又起了普通回合 —— 被中止回合的工具调用仍可能跑完并发射提案
    /// (`agent_config_analyze` 忽略 abort_rx,agent loop 直接 await 工具
    /// 完成),而它的发射时刻晚于新回合的开始时刻 ⇒ 只按「事件 ts 之前
    /// 最后一个回合窗口」推断会落到新回合头上 → inline 产物漏进 Chat 屏。
    /// 来源标记(`turn_origin`)区分不了同源的两个桌面回合,身份可以。
    ///
    /// `#[serde(default)]` 兜底老 client → None(提案事件不带身份,前端
    /// 退回时间序推断,行为与改动前一致)。
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub owner_view_id: Option<String>,
    /// 设置页 inline 尝试身份;随提案事件原样回传,页面重载后仍能归位。
    #[serde(default)]
    pub inline_optimize_attempt_id: Option<String>,
    /// Frontend debug-capture toggle (useStore.debugCapture). When true,
    /// the agent loop writes the request payload to disk before streaming
    /// and merges the response payload on turn exit. When false, no I/O.
    ///
    /// `#[serde(default)]` 兜底老 client,默认 false(不出 debug 写盘)。
    #[serde(default)]
    pub debug_capture: bool,
    /// 任务清单快照(前端 store.tasks 的 title/completed/in_progress/folder
    /// 投影;folder 只带文件夹名字,2026-09-21 跨 Agent ToDoList 重设计
    /// 还原),喂给 per-turn
    /// 注册的 `task_list` 只读工具 —— 让 agent 能回答绕过
    /// 前端意图门(src/lib/taskIntent.ts)的「有哪些待办」类问题。
    /// `#[serde(default)]` 兜底老 client → 空清单(工具如实回答
    /// 「清单为空」)。`chat_args_tasks_field_deserializes_and_defaults_to_empty`
    /// 测试锁这条不变量。
    #[serde(default)]
    pub tasks: Vec<kaya_core::llm::tools::task_list::TaskItem>,
    /// 定时任务快照(前端 store.schedules 投影,含 id —— LLM 按 id 引用
    /// remove/set_enabled),喂给 per-turn 注册的 `schedule_manage` 工具:
    /// list 直接读快照,add/remove/set_enabled 校验后发
    /// `ScheduleChangeRequested` 事件由前端卡片落 store(Rust 不持有
    /// schedules 状态)。
    /// `#[serde(default)]` 兜底老 client → 空快照(list 如实回答
    /// 「没有定时任务」)。`chat_args_schedules_field_deserializes_and_defaults_to_empty`
    /// 测试锁这条不变量。
    #[serde(default)]
    pub schedules: Vec<kaya_core::llm::tools::schedule_manage::ScheduleItem>,
    /// 任务队列快照(2026-09-19):前端每次 llm_chat 透传,
    /// task_queue 工具 list 的数据源;带 id(report 按 id 引用)。
    /// `#[serde(default)]` 兜底老 client → 空队列(list 如实回答
    /// 「任务队列为空」)。`chat_args_queue_snapshot_field_deserializes_and_defaults_to_empty`
    /// 测试锁这条不变量。
    /// fail-closed 注意(2026-09-21 T13 评审遗留):QueueItem.state 是
    /// 三态枚举,单条 state 非法(如旧版 "queued"/"done")会导致整个
    /// ChatArgs 反序列化失败、整回合被拒 —— TS 投影侧
    /// (llm.ts::queueSnapshotItems)必须只产 pending/running/failed。
    #[serde(default)]
    pub queue_snapshot: Vec<kaya_core::llm::tools::task_queue::QueueItem>,
    /// host 感知 / 反思的本回合条目映射；不入 provider prompt、不落会话。
    #[serde(default)]
    pub queue_item_ids: Vec<String>,
    /// coding 模式总闸(前端 store.codingMode,2026-08-17):开 = 注册
    /// terminal_write,chat 才能向白名单 AI CLI tab 写输入(仍受逐 tab
    /// 授权卡约束);关 = 工具根本不注册,模型连工具名都看不到 ——
    /// system prompt 的工具行与驾驶段随 available_tool_names 条件化
    /// 自动消失,不会出现「模型想写写不了」的幻觉面。监控(通知卡片 /
    /// coding 自动回合)是只读链路,不受此闸影响。
    /// `#[serde(default)]` 兜底 = false:缺省 fail closed,不注册。
    #[serde(default)]
    pub coding_mode: bool,
    /// Coding 自动感知汇报的只读 profile。独立于 coding_mode：注册完成后
    /// 只保留六个必要只读工具，并禁用记忆兜底写入；缺省 false 保持旧 client
    /// 普通完整回合语义。
    #[serde(default)]
    pub read_only_report: bool,
    /// host 自动回合标记(2026-09-06,H1 修复):前端 coding 模式 watcher
    /// 触发的自动回合(runAgent messageKind="host")置 true。此类回合是
    /// 通知性质的旁路信息,在 llm_chat 注册 abort 时若发现本 conv 的在途
    /// 回合来自 IM 渠道(turn_origins),不抢(不 signal-prev),直接返回
    /// `host_turn_skipped:` 前缀 Err 让前端静默放弃 —— 此前会把飞书用户
    /// 刚发的消息的回合杀掉,IM 侧卡片定格半截。
    /// `#[serde(default)]` 兜底老 client = false(行为与之前一致)。
    #[serde(default)]
    pub host_turn: bool,
    /// 必须可见答复标记(2026-09-29 复审 #3,spec §1.5):host 回合中
    /// 「给用户看的提问/汇报」(时机询问 / 侧栏手动汇报 / 定时任务触发)
    /// 置 true —— run_chat_loop 确认静默后不直接收场,注入一次
    /// MUST_REPLY_NUDGE_* 纠偏重试;重试仍静默才接受静默。
    /// `#[serde(default)]` 兜底老 client = false(host 回合可静默,
    /// 行为与之前一致)。
    #[serde(default)]
    pub must_reply: bool,
    /// /agents 绑定目标(2026-09-15,远程访问 Phase 0-C):结构化绑定快照,
    /// 绑定前缀组装已下沉 kaya-core(`llm/agent_binding.rs`,桌面 / IM /
    /// 远程三端共用,spec §7.2)。前端 runAgent 不再拼前缀文本,只把
    /// store.agentTarget 投影成这个字段;Rust 在 user_input scrub **之后**
    /// 把前缀拼到最终文本(机器生成的可信内容,不过 scrub,也不占 32KiB
    /// 截断预算)。
    /// `#[serde(default)]` 兜底老 client → None(无前缀,行为同旧版未绑定)。
    #[serde(default)]
    pub agent_target: Option<kaya_core::llm::agent_binding::AgentTargetBinding>,
    /// 粘贴图片(2026-10-02,Task 2):前端把剪贴板图片重编码后随消息透传。
    /// 独立字段、不过文本 guard(base64 是机器生成内容,与 agent_target
    /// 前缀在 guard 后拼接同一先例);图片内容经 `validate_images` 校验
    /// (张数 / mime 白名单 / 体积)后映射进 Message.images —— 后者
    /// `#[serde(skip)]` 不落盘(会话/进程结束即消失),也不进 debug dump。
    /// `#[serde(default)]` 兜底老 client → 空 vec(纯文本消息,行为不变)。
    /// `chat_args_images_field_deserializes_and_defaults_to_empty` 测试锁
    /// 这条不变量。
    #[serde(default)]
    pub images: Vec<ImageArgs>,
    /// 一句话展示摘要(2026-10-07,IM 镜像降噪 ①):host 自动回合
    /// (messageKind="host")的 user_text 是完整机器指令,桌面 banner 只
    /// 上屏 displayText 一句;前端把那句透传到本字段,Rust 随
    /// UserMessageCommitted 事件的 display_content 扇出 —— IM 镜像侧
    /// UserEcho 回显摘要而非指令全文(此前注释挂的 follow-up 落地)。
    /// 普通用户回合不带(None → 回显 content 全文,行为不变)。
    /// `#[serde(default)]` 兜底老 client → None。
    /// `chat_args_display_content_field_deserializes_and_defaults_to_none`
    /// 测试锁这条不变量。
    #[serde(default)]
    pub display_content: Option<String>,
    /// 普通桌面气泡在拼接机器上下文前已展示的正文。旧行和无证据的调用不做交接。
    #[serde(default)]
    pub visible_user_text: Option<String>,
    /// watcher 交互事件标记(2026-10-07,IM 镜像降噪 ②):仅 watcher 触发
    /// 的 host 回合(codingMode waiting/idle 自动回合、时机询问)携带 —
    /// llm_chat 确认本回合会扇出到 IM 镜像时,据此消费掉 notify() 为同一
    /// (tab, kind) 事件登记的延迟通知(pending_notify),同一事件不再
    /// 「通知 push + host 回合镜像」双发。普通回合与手动 host 回合不带。
    /// `#[serde(default)]` 兜底老 client → None(无去重,行为同旧版)。
    /// `chat_args_interaction_notice_field_deserializes_and_defaults_to_none`
    /// 测试锁这条不变量。
    #[serde(default)]
    pub interaction_notice: Option<InteractionNotice>,
    /// P1 scope(2026-10-13 review round-2):桌面端「本项目」规则注入/检索的
    /// cwd,前端透传活动 pane cwd(与写侧 scope 绑定同源)——此前恒取
    /// state.run_shell_cwd(setup 一次性解析,缺省 ~/.kaya),写/读不对称
    /// 导致 project 规则在默认配置下永不命中。`#[serde(default)]` 兜底
    /// 老 client → None 时回退 run_shell_cwd(行为与之前一致)。
    #[serde(default)]
    pub memory_cwd: Option<String>,
    /// 用户在 Chat 明确选择的工作目录。缺省时固定使用本机 Kaya 数据根。
    #[serde(default)]
    pub(crate) chat_workspace: Option<crate::codex_projects::ChatProject>,
    /// 前端持久用户消息身份；Source sequence 由协调 Engine 在事务内分配。
    #[serde(default)]
    pub source_event: Option<ChatSourceEvent>,
    /// 仅用于反序列化旧客户端请求，执行时忽略收到的值。交接从
    /// `codex_runtime_prepare_switch` 签发的内存记录领取。
    #[allow(dead_code)]
    #[serde(default)]
    pub handoff_summary: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct ChatSourceEvent {
    pub event_id: String,
    pub observed_at: chrono::DateTime<chrono::Utc>,
}

const CHAT_DUPLICATE_RESULT: &str = "coordination:duplicate";

fn chat_source_command(args: &ChatArgs, source: &ChatSourceEvent) -> ConsumeEventCommand {
    ConsumeEventCommand {
        source_id: format!("desktop-chat:{}", args.conversation_id),
        source_event_id: source.event_id.clone(),
        cursor_sequence: None,
        thread_ids: vec![args.conversation_id.clone()],
        actor: Actor {
            kind: if args.host_turn {
                ActorKind::System
            } else {
                ActorKind::User
            },
            id: None,
        },
        trust: if args.host_turn {
            Trust::LocalObserved
        } else {
            Trust::AuthenticatedUser
        },
        payload_ref: format!(
            "conversation:{}/{}/{}",
            args.conversation_id,
            source.event_id,
            kaya_core::coordination::capabilities::stable_hash(&(
                &args.coordination_context,
                kaya_core::llm::user_input_guard::apply_user_input_guard(
                    &args.user_text,
                    kaya_core::llm::scrub::ScrubLevel::Strict
                )
                .text,
            ))
        ),
        observed_at: source.observed_at,
        disposition: Disposition::Accepted,
        decision: DecisionInput {
            kind: DecisionKind::Accept,
            reason_code: "legacy_chat_accepted".into(),
            policy_version: "phase1-v1".into(),
            work_refs: vec![],
        },
        outbox: vec![],
    }
}

/// watcher 交互事件标记(2026-10-07,IM 镜像降噪 ②):见
/// [`ChatArgs::interaction_notice`]。tab_id 对齐 watcher 事件的 pane/tab
/// id,kind 对齐 `TuiInteractionPayloadView.kind`(waiting / idle)。
#[derive(Deserialize, Clone, Debug)]
pub struct InteractionNotice {
    pub tab_id: String,
    pub kind: String,
}

/// Chat 粘贴图片(2026-10-02,Task 2):单张图片的 wire 形态。
/// 与 kaya-core 的 `ImageAttachment` 同构,但它是 IPC 入参(Deserialize),
/// 与内部的 ImageAttachment(serde skip,永不落盘)分开演进。
#[derive(Deserialize, Clone, Debug)]
pub struct ImageArgs {
    pub mime: String,
    pub data_base64: String,
}

/// 单条消息最多携带的图片张数(粘贴场景,4 张已远超正常用法)。
/// 与 kaya-core `attachments.rs` 的同名上限常量同值 —— 两处各存一份
/// (stage 侧是独立 IPC 入口,需自挡),改一侧必须同步另一侧。
const MAX_IMAGES_PER_MESSAGE: usize = 4;
/// 单张图片 decoded 体积上限(5MB);校验用 base64 长度估算
/// (decoded ≈ len*3/4),前端 canvas 已重编码,估算即可。
/// 与 attachments.rs 的 `MAX_IMAGE_BYTES` 同值,对齐义务同上。
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// 允许的图片 mime 白名单(与前端 canvas 重编码产物一致;attachments.rs
/// 的 `ext_for_mime` 白名单同源,两侧同步)。
const ALLOWED_IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// ChatArgs.images 的入口校验(2026-10-02,Task 2):张数 / mime 白名单 /
/// 单张体积三道闸,任一不过返回 Err(原因文本;调用方拼
/// `images_invalid:` sentinel 前缀)。在 llm_chat 的用户消息入库与任何
/// 副作用之前调用,fail-closed。
fn validate_images(images: &[ImageArgs]) -> Result<(), String> {
    if images.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(format!(
            "图片数量 {} 超过上限 {}",
            images.len(),
            MAX_IMAGES_PER_MESSAGE
        ));
    }
    for img in images {
        if !ALLOWED_IMAGE_MIMES.contains(&img.mime.as_str()) {
            return Err(format!("不支持的图片类型 {}", img.mime));
        }
        if img.data_base64.len() * 3 / 4 > MAX_IMAGE_BYTES {
            return Err(format!("图片超过 {} 字节上限", MAX_IMAGE_BYTES));
        }
    }
    Ok(())
}

// ─── Tauri-flavored LlmEventSink ──────────────────────────────────────────
//
// Bridges kaya-core's transport-agnostic `LlmEventSink` trait to
// Tauri's `app.emit("llm", payload)`. Held as `Arc<dyn LlmEventSink>`
// by the chat loop / batched emitter and threaded through every emit
// site (replacing the previous `emit_event(&app, ...)` calls that
// reached into `tauri::Emitter` directly).
//
// Failure mode: `app.emit` only fails on internal Tauri state
// corruption (channel closed, app tearing down). We log to stderr
// and swallow — the chat loop's `chat_finished` event is the
// authoritative signal that the frontend will see; a dropped
// intermediate event just means a missed streaming delta, not a
// broken turn.
//
// pub + 泛型化(Task 9,2026-08-22 飞书 → 桌面反向):channel_tauri.rs
// 的 dispatch_inbound 复用本 sink 把镜像 chat 的 IM turn 事件扇出到
// WebView;泛型 R 让测试可以传 `AppHandle<MockRuntime>`(tauri::test::
// mock_app 先例:app_info.rs),生产路径 R = Wry(默认值)。
pub struct TauriLlmEventSink<R: tauri::Runtime = tauri::Wry> {
    app: AppHandle<R>,
}

impl<R: tauri::Runtime> TauriLlmEventSink<R> {
    pub fn new(app: AppHandle<R>) -> Self {
        Self { app }
    }
}

impl<R: tauri::Runtime> LlmEventSink for TauriLlmEventSink<R> {
    fn emit_with_turn(
        &self,
        event: LlmEvent,
        stamp: kaya_core::llm::turn_lifecycle::TurnEventStamp,
    ) {
        if let Ok(mut value) = serde_json::to_value(event) {
            value["turn_identity"] = serde_json::to_value(stamp.turn_identity).unwrap_or_default();
            value["process_epoch"] = stamp.process_epoch.into();
            value["runtime_turn_id"] = stamp.runtime_turn_id.into();
            value["event_seq"] = stamp.event_seq.into();
            value["current_holder"] = stamp.current_holder.into();
            let _ = self.app.emit("llm", value);
        }
    }

    fn emit(&self, event: LlmEvent) {
        if let Err(e) = self.app.emit("llm", &event) {
            eprintln!("[kaya] failed to emit llm event: {e}");
        }
    }
}

struct DesktopHandoffSink<R: tauri::Runtime> {
    inner: Arc<dyn LlmEventSink>,
    app: AppHandle<R>,
    conversation_id: String,
    turn_id: String,
    handoff_id: String,
    pending: crate::codex_runtime_tauri::PendingHandoffs,
}

impl<R: tauri::Runtime> LlmEventSink for DesktopHandoffSink<R> {
    fn emit(&self, event: LlmEvent) {
        self.inner.emit(event);
    }

    fn turn_identity(&self) -> Option<kaya_core::llm::turn_lifecycle::TurnIdentity> {
        self.inner.turn_identity()
    }

    fn handoff_accepted(&self) {
        if crate::codex_runtime_tauri::CodexRuntimeState::accept_handoff(
            &self.pending,
            &self.conversation_id,
            &self.handoff_id,
            &self.turn_id,
        ) {
            let _ = self.app.emit(
                "llm",
                serde_json::json!({
                    "kind": "handoff_accepted",
                    "conversation_id": self.conversation_id,
                    "turn_id": self.turn_id,
                    "handoff_id": self.handoff_id,
                }),
            );
        }
    }

    fn handoff_committed(&self) {
        crate::codex_runtime_tauri::CodexRuntimeState::commit_handoff(
            &self.pending,
            &self.conversation_id,
            &self.handoff_id,
            &self.turn_id,
        );
    }
}

/// 普通桌面回合先预留 fanout 位置，提交前没有 writer、超时计时器或 IM 卡片。
#[derive(Default)]
struct CommittedMirrorSink(std::sync::OnceLock<Arc<dyn LlmEventSink>>);

impl LlmEventSink for CommittedMirrorSink {
    fn emit(&self, event: LlmEvent) {
        if let Some(sink) = self.0.get() {
            sink.emit(event);
        }
    }
}

struct CodexSubmissionSink {
    inner: Arc<dyn LlmEventSink>,
    submitted: Arc<std::sync::atomic::AtomicBool>,
}

impl CodexSubmissionSink {
    fn should_emit(&self, event: &LlmEvent) -> bool {
        // 提交前的终态只通过 llm_chat 错误返回，避免事件流重复结束桌面回合。
        !matches!(event, LlmEvent::ChatFinished { .. })
            || self.submitted.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl LlmEventSink for CodexSubmissionSink {
    fn emit(&self, event: LlmEvent) {
        if self.should_emit(&event) {
            self.inner.emit(event);
        }
    }

    fn emit_with_turn(
        &self,
        event: LlmEvent,
        stamp: kaya_core::llm::turn_lifecycle::TurnEventStamp,
    ) {
        if self.should_emit(&event) {
            self.inner.emit_with_turn(event, stamp);
        }
    }

    fn turn_identity(&self) -> Option<kaya_core::llm::turn_lifecycle::TurnIdentity> {
        self.inner.turn_identity()
    }

    fn handoff_accepted(&self) {
        self.inner.handoff_accepted();
    }

    fn handoff_committed(&self) {
        self.inner.handoff_committed();
    }
}

// ─── llm_chat ──────────────────────────────────────────────────────────

/// 桌面 Chat 统一付费/7 天试用门禁：
/// - 未登录 → `entitlement: not logged in`；
/// - 已登录但既无有效订阅也不在 7 天试用期内 → `entitlement: subscription required (feature=<chat|builtin_chat>, ...)`；
/// - 放行时绑定 `paid_epoch`，失权即同步撤销在途内置凭据。
async fn check_chat_gates(
    auth_state: &State<'_, AuthState>,
    use_builtin_chat: bool,
) -> Result<Arc<crate::auth_tauri::ChatPrincipal>, String> {
    let feature = if use_builtin_chat {
        "builtin_chat"
    } else {
        "chat"
    };
    crate::auth_tauri::ChatPrincipal::capture_paid(auth_state, feature)
        .await
        .map(Arc::new)
}

fn is_builtin_chat_args(args: &ChatArgs) -> bool {
    args.options.use_builtin_chat
        || args
            .options
            .provider_id
            .as_deref()
            .is_some_and(crate::codex_runtime_tauri::is_builtin_provider_alias)
}

pub(crate) fn normalize_requested_builtin_model<'a>(
    use_builtin_chat: bool,
    explicit_builtin_model: Option<&'a str>,
    fallback_builtin_model: Option<&'a str>,
    options_model: &'a str,
) -> &'a str {
    if let Some(model) = explicit_builtin_model.or(fallback_builtin_model) {
        return model.trim();
    }
    if !use_builtin_chat {
        return options_model.trim();
    }
    ""
}

fn requested_builtin_model(args: &ChatArgs) -> &str {
    normalize_requested_builtin_model(
        args.options.use_builtin_chat,
        args.options.builtin_model.as_deref(),
        None,
        &args.options.model,
    )
}

/// 回合的**执行面**(2026-11-04 #172 建立付费/执行分离,2026-11-09 付费
/// 维度移除 —— BYOK 登录即全功能,coding 不再是付费来源):
///
/// - `coding_mode` = coding 总闸 → 决定 `terminal_write` 是否注册;
/// - `read_only_report` = coding 派生汇报 → 工具面只读。
///
/// 「要不要给执行面」只由**总闸**决定:`coding_tools = coding_mode &&
/// !read_only_report`。raw IPC 直接构造 `coding_mode=false` +
/// `read_only_report=true` 只能得到只读工具面,得不到写面。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TurnGates {
    /// 是否注册 `terminal_write`(coding 执行面)。
    coding_tools: bool,
}

/// 从 wire 参数推导本回合的执行面(纯函数,便于单测锁定口径)。
fn turn_gates(args: &ChatArgs) -> TurnGates {
    TurnGates {
        // 执行面按**总闸**判定:只读汇报永不注册 terminal_write。
        coding_tools: args.coding_mode && !args.read_only_report,
    }
}

/// 回合级门禁(wire → 登录门 / builtin 付费门)。
///
/// `llm_chat` 的第一条语句就是它 —— 用户消息 append、事件 emit、工具
/// 注册等任何副作用之前完成,拒绝时不留半提交回合。
#[cfg(test)]
async fn check_turn_gates(
    auth_state: &State<'_, AuthState>,
    args: &ChatArgs,
) -> Result<(TurnGates, Arc<crate::auth_tauri::ChatPrincipal>), String> {
    Ok((
        turn_gates(args),
        check_chat_gates(auth_state, is_builtin_chat_args(args)).await?,
    ))
}

/// base_url 解析 + 校验(2026-09-22 Phase 1-c 从 llm_chat 抽出,
/// llm_chat / llm_decide 共用;2026-10-10 起核心下沉为
/// resolve_byok_base_url,options 形状不同的命令(llm_extract_tasks 经
/// 本壳、llm_compact_conversation 直接调核心)
/// 共用同一条解析链)。行为契约见 resolve_byok_base_url 注释。
///
/// 调用方负责在同一区段读取 staging/region 并传入:「staging 只读一次,
/// base_url 解析与 chat_access_token 共用同一值,避免 dev/prod 切换瞬间
/// 来源错位」(llm_chat 既有契约)。
fn resolve_chat_base_url(
    options: &ChatOptions,
    region: Region,
    staging: bool,
) -> Result<String, String> {
    resolve_byok_base_url(
        options.use_builtin_chat,
        options.base_url.as_deref(),
        &options.model,
        region,
        staging,
    )
}

/// BYOK base_url 解析链核心(2026-10-10 从 resolve_chat_base_url 下沉):
/// 内置模式 = yunhou origin(prod/staging 由 region + staging 决定);
/// BYOK = trim + 去尾斜杠 + 无路径补 /v1(default_base_url_for 归一)。
///
/// 空 base_url → 一律配置引导错误(fail-closed):
/// - 空 base_url 且空 model → 「配置 Base URL 与模型」(防 Custom 用户静默
///   落到默认端点打出 400/401,既有契约,文案不变);
/// - 空 base_url 但有 model → **2026-10-10 行为变更**:此前静默落 DeepSeek
///   出厂默认(`default_base_url_for(None)`)。模型库条目场景下空 base_url
///   本应不可能(`model_library::normalize_entry` 已拦),走到这里的是旧
///   迁移 / 手工构造的 profile;静默把对话发往 api.deepseek.com 等于把用户
///   数据打给他从未配置的供应商,改为配置引导错误。
pub(crate) fn resolve_byok_base_url(
    use_builtin_chat: bool,
    base_url: Option<&str>,
    model: &str,
    region: Region,
    staging: bool,
) -> Result<String, String> {
    if use_builtin_chat {
        // Builtin-chat mode (yunhou `/chat` proxy):the endpoint is the
        // yunhou origin, the model is chosen server-side, and the api key
        // is the user's yunhou JWT.
        return Ok(users_base(region, staging).to_string());
    }
    match base_url.filter(|s| !s.trim().is_empty()) {
        // Normalize through the same helper the provider uses (trim +
        // strip trailing `/` + append `/v1` when the URL has no path),
        // so the value recorded in debug capture and traces matches the
        // endpoint that actually gets hit.
        Some(u) => Ok(kaya_core::llm::openai_compatible::default_base_url_for(
            Some(u),
        )),
        None => {
            if model.trim().is_empty() {
                return Err(
                    "请先在 设置 → AI 对话 中配置 Base URL 与模型(或选择一个 preset)".into(),
                );
            }
            Err("请先在 设置 → AI 对话 中配置 Base URL(当前只配置了模型,Base URL 为空)".into())
        }
    }
}

/// 统一构造 Native Kaya 网关路由规格（P1b Task 4a）：
/// - `use_builtin_chat == true` → `Builtin`（保留调用方指定的 `builtin_model`：`llm_chat` / `llm_decide`
///   透传 `options.builtin_model`，`llm_extract_tasks` 传 `None` 跟随服务端默认）；
/// - `provider_id` 非空 → `Library`（由 `native_gateway_chat` 走模型库与快照解析，不撞空 `base_url` 闸）；
/// - 其余 → 先经 `resolve_chat_base_url` 保留空 `base_url` 配置引导报错再走 `LegacyByok`。
fn build_native_chat_route_spec(
    options: &ChatOptions,
    region: Region,
    staging: bool,
    builtin_model: Option<String>,
) -> Result<crate::native_gateway_chat::NativeChatRouteSpec, String> {
    if options.use_builtin_chat {
        return Ok(crate::native_gateway_chat::NativeChatRouteSpec::Builtin {
            region,
            staging,
            builtin_model,
        });
    }
    if let Some(provider_id) = options
        .provider_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        agent::_llm_trace(
            "llm_chat.provider_route",
            &format!("provider_id={provider_id} model={}", options.model),
        );
        return Ok(crate::native_gateway_chat::NativeChatRouteSpec::Library {
            provider_id: provider_id.to_string(),
            model: options.model.clone(),
        });
    }
    let base_url = resolve_chat_base_url(options, region, staging)?;
    Ok(
        crate::native_gateway_chat::NativeChatRouteSpec::LegacyByok {
            base_url,
            api_key: options.api_key.clone(),
            model: options.model.clone(),
        },
    )
}

#[cfg(test)]
async fn resolve_chat_gateway_route_with_state(
    gateway: &crate::gateway_tauri::GatewayTauriState,
    options: &ChatOptions,
    region: Region,
    staging: bool,
    builtin_refresher: Option<kaya_core::llm::yunhou_chat::TokenRefresher>,
    conversation_id: Option<&str>,
) -> Result<crate::native_gateway_chat::ResolvedNativeGatewayChat, String> {
    let spec =
        build_native_chat_route_spec(options, region, staging, options.builtin_model.clone())?;
    crate::native_gateway_chat::resolve_native_gateway_client_with_state(
        gateway,
        spec,
        builtin_refresher,
        conversation_id,
    )
    .await
}

#[cfg(test)]
async fn resolve_decide_gateway_route_with_state(
    gateway: &crate::gateway_tauri::GatewayTauriState,
    options: &ChatOptions,
    region: Region,
    staging: bool,
    builtin_refresher: Option<kaya_core::llm::yunhou_chat::TokenRefresher>,
) -> Result<Arc<dyn LLMClient>, String> {
    let spec =
        build_native_chat_route_spec(options, region, staging, options.builtin_model.clone())?;
    crate::native_gateway_chat::resolve_native_aux_gateway_client_with_state(
        gateway,
        spec,
        builtin_refresher,
        None,
    )
    .await
    .map(|resolved| resolved.client)
}

#[cfg(test)]
async fn resolve_extract_gateway_route_with_state(
    gateway: &crate::gateway_tauri::GatewayTauriState,
    options: &ChatOptions,
    region: Region,
    staging: bool,
    builtin_refresher: Option<kaya_core::llm::yunhou_chat::TokenRefresher>,
) -> Result<Arc<dyn LLMClient>, String> {
    let spec = build_native_chat_route_spec(options, region, staging, None)?;
    crate::native_gateway_chat::resolve_native_aux_gateway_client_with_state(
        gateway,
        spec,
        builtin_refresher,
        None,
    )
    .await
    .map(|resolved| resolved.client)
}

/// 快速决策层入口路由的前置判定(2026-09-22 终审 m1):只有「开关开 +
/// 用户回合」才过 route_entry。host 回合(coding 模式 watcher/闸触发的
/// 自动回合)已过 T7 语义闸,且恰恰是最需要工具(terminal_read 等)的
/// 回合 —— 再路由可能被瘦身成无工具回合,直接跳过。
/// v2.4.2(2026-09-25):再加一格 —— 会话尾部有工具活动时不路由。
/// 生产事故:用户在工具密集型会话中途回「1」(选方案),分类器只看
/// 这一条文本误判「不需要工具」→ 瘦身成空注册表回合,模型凭历史惯性
/// 发 terminal_read / agent_report 全部 tool not found。
#[cfg(test)]
fn should_route_entry(decision_enabled: bool, host_turn: bool, recent_tool_activity: bool) -> bool {
    decision_enabled && !host_turn && !recent_tool_activity
}

#[cfg(test)]
fn has_desktop_agent_context(
    coding_mode: bool,
    args_coding_mode: bool,
    read_only_report: bool,
    has_agent_target: bool,
    allow_local_agy: bool,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
) -> bool {
    coding_mode
        || args_coding_mode
        || read_only_report
        || has_agent_target
        || if allow_local_agy {
            kaya_core::agents::state_registry::has_live_local_agent(registry)
        } else {
            kaya_core::agents::state_registry::has_live_local_non_agy_agent(registry)
        }
}

#[cfg(test)]
fn should_route_entry_desktop(
    decision_enabled: bool,
    host_turn: bool,
    recent_tool_activity: bool,
    agent_context_active: bool,
) -> bool {
    should_route_entry(decision_enabled, host_turn, recent_tool_activity) && !agent_context_active
}

/// 桌面聊天的用量记账身份(2026-10-21,spec §3.1/§3.3)。
///
/// Native Kaya 统一走本地网关后已由网关按 `agent = "kaya_native_chat"` 单一记账，
/// 本 helper 与 `build_usage_meter` 仅留作既有单测契约验证（Desktop `llm_chat` 不再装配 `UsageMeter`）。
#[cfg(test)]
fn usage_identity(
    provider_target: Option<&crate::provider_chat::ChatTarget>,
    use_builtin_chat: bool,
    builtin_model: Option<&str>,
    legacy_model: &str,
) -> (String, String) {
    if let Some(target) = provider_target {
        return (target.provider_id.clone(), target.model.clone());
    }
    if use_builtin_chat {
        let model = builtin_model
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("default")
            .to_string();
        return ("builtin".to_string(), model);
    }
    let m = legacy_model.trim();
    let id = if m.is_empty() {
        "default".to_string()
    } else {
        m.to_string()
    };
    ("custom".to_string(), id)
}

#[cfg(test)]
#[allow(dead_code)]
fn build_usage_meter(
    region: Region,
    provider_target: Option<&crate::provider_chat::ChatTarget>,
    use_builtin_chat: bool,
    builtin_model: Option<&str>,
    legacy_model: &str,
) -> Option<kaya_core::usage_stats::UsageMeter> {
    let dir = kaya_core::usage_stats::usage_dir()?;
    let (provider_id, model_id) = usage_identity(
        provider_target,
        use_builtin_chat,
        builtin_model,
        legacy_model,
    );
    Some(kaya_core::usage_stats::UsageMeter {
        deployment: region.usage_deployment(),
        recorder: std::sync::Arc::new(kaya_core::usage_stats::JsonlUsageRecorder::new(dir)),
        source: "chat".into(),
        agent: "chat".into(),
        provider_id,
        model_id,
    })
}

/// v2.4.2(2026-09-25):会话尾部工具活动窗口 —— 最近 N 条消息里有
/// assistant tool_calls 或 tool 结果,即视为「工具密集型任务中途」,
/// 入口路由跳过(不瘦身)。窗口要盖住中途穿插的 host 上下文注入
/// (role=user 的态势/绑定前缀消息),6 条是保守下限。
const ROUTE_SKIP_TOOL_ACTIVITY_WINDOW: usize = 6;

/// `messages` 含刚 append 的本轮 user 消息(末尾一条),不参与判定。
#[cfg(test)]
fn has_recent_tool_activity(messages: &[Message]) -> bool {
    let hist = &messages[..messages.len().saturating_sub(1)];
    hist.iter()
        .rev()
        .take(ROUTE_SKIP_TOOL_ACTIVITY_WINDOW)
        .any(|m| {
            matches!(m.role, Role::Tool)
                || m.tool_calls.as_ref().is_some_and(|calls| !calls.is_empty())
        })
}

/// llm_decide 的 user_input_guard backstop(2026-09-22 终审 M2):
/// state_text 与 llm_chat 的 user_text 同款处理 —— Strict scrub +
/// truncate 后才进 decide()。state_text 由前端拼接(事件类型 / agent /
/// 画面摘要),excerpt 源自终端画面、可能含 secret;guard 是确定性防线,
/// 不靠上游自觉。与 llm_chat 一样硬编码 Strict(输入侧 threat model,
/// 与用户可选的输出 scrub 档位无关)。
fn guard_decide_state_text(state_text: &str) -> String {
    kaya_core::llm::user_input_guard::apply_user_input_guard(
        state_text,
        kaya_core::llm::scrub::ScrubLevel::Strict,
    )
    .text
}

/// 桌面工具集与基础态清单的偏差(2026-10-22)。
///
/// `missing` = 清单里有、注册表里没有的基础工具(条件注册失败,或有人
/// 把它从注册路径删了);`unexpected` = 注册表里有、清单里没有的工具
/// (新增常驻工具忘了更新清单 —— 它会挤占内置代理 16 个槽位里的一个)。
#[derive(Debug, PartialEq)]
struct BaseToolSetDrift {
    missing: Vec<String>,
    unexpected: Vec<String>,
}

/// 基础态工具集漂移检测(纯函数,可测)。
///
/// 判定口径:
/// - 条件注册的工具(`DESKTOP_OPTIONAL_TOOLS`:terminal_write /
///   tavily×2)按「在 / 不在」都合法 —— 它们本来就只在特定形态出现;
/// - 基础态清单里的工具必须**全部注册**;缺一个 → missing(降级信号);
/// - 注册表里既不在基础态清单、也不在条件清单里的工具 → unexpected
///   (新增常驻工具忘了更新清单)。
///
/// `$HOME` 未设时 agent_config / memory 三件套本来就不注册 —— 那不是
/// 漂移而是环境缺失,故 missing 里的这几项按「环境性缺失」豁免:调用方
/// 传入 `allow_missing` 即可。
fn base_tool_set_drift_with(
    registered: &[String],
    allow_missing: &[&str],
) -> Option<BaseToolSetDrift> {
    let base = kaya_core::llm::tool_registry::DESKTOP_BASE_TOOLS;
    let optional = kaya_core::llm::tool_registry::DESKTOP_OPTIONAL_TOOLS;
    let missing: Vec<String> = base
        .iter()
        .filter(|name| !registered.iter().any(|r| r == *name))
        .filter(|name| !allow_missing.contains(name))
        .map(|name| name.to_string())
        .collect();
    let unexpected: Vec<String> = registered
        .iter()
        .filter(|name| !base.contains(&name.as_str()) && !optional.contains(&name.as_str()))
        .cloned()
        .collect();
    if missing.is_empty() && unexpected.is_empty() {
        None
    } else {
        Some(BaseToolSetDrift {
            missing,
            unexpected,
        })
    }
}

/// 桌面工具集漂移检测(生产口径)。
///
/// 环境性缺失($HOME 未设 → agent_config 两件套与 memory 三件套注册不了)
/// 豁免,避免每回合刷无意义的 warn。豁免名单是 kaya-core 的单一来源
/// `tool_registry::DESKTOP_ENV_DEPENDENT_TOOLS`(2026-10-22 review S1-7:
/// 此前这份名单在本文件另抄一份,同一个事实两套机制跨 crate 表达)。
fn base_tool_set_drift(registered: &[String]) -> Option<BaseToolSetDrift> {
    base_tool_set_drift_with(
        registered,
        kaya_core::llm::tool_registry::DESKTOP_ENV_DEPENDENT_TOOLS,
    )
}

/// 自动汇报在完整装配后统一收口；新增常驻/条件工具默认被白名单排除。
fn apply_turn_tool_profile(
    registry: &mut kaya_core::llm::tool_registry::ToolRegistry,
    read_only_report: bool,
) {
    if read_only_report {
        registry.retain_only(kaya_core::llm::tool_registry::DESKTOP_READ_ONLY_REPORT_TOOLS);
    }
}

/// 只读 profile 也必须做漂移检查：白名单里的必要读取工具漏注册不能无声降级。
fn read_only_report_tool_set_drift(registered: &[String]) -> Option<BaseToolSetDrift> {
    let allowed = kaya_core::llm::tool_registry::DESKTOP_READ_ONLY_REPORT_TOOLS;
    let missing: Vec<String> = allowed
        .iter()
        .filter(|name| !registered.iter().any(|registered| registered == *name))
        .map(|name| name.to_string())
        .collect();
    let unexpected: Vec<String> = registered
        .iter()
        .filter(|name| !allowed.contains(&name.as_str()))
        .cloned()
        .collect();
    if missing.is_empty() && unexpected.is_empty() {
        None
    } else {
        Some(BaseToolSetDrift {
            missing,
            unexpected,
        })
    }
}

/// 已上报过的漂移形态(进程内去重;2026-10-22 review S1-5)。
///
/// 同一形态只报一次 —— release 下漂移是**每回合**都会复现的静态事实,
/// 不去重就是每回合一条 warn,日志被刷爆、告警价值归零。形态变了
/// (missing / unexpected 集合不同)再报新的。
fn remember_base_tool_set_drift(drift: &BaseToolSetDrift) -> bool {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let shape = format!(
        "missing={};unexpected={}",
        drift.missing.join(","),
        drift.unexpected.join(",")
    );
    let mut guard = match seen.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    // insert 返回 true = 本形态首次出现 → 本次应当上报。
    guard.insert(shape)
}

/// 已上报过的工具裁剪形态(进程内去重;2026-10-22 review R4-1)。
///
/// 与 [`remember_base_tool_set_drift`] 同构:裁剪是**每回合**都会复现的
/// 静态事实(基础态 15 + Tavily×2 = 17 → 每个聊天回合都裁掉
/// `tavily_extract`),不去重就是每回合一条 warn,日志被刷爆、告警价值
/// 归零 —— 而这条恰恰是更该被看见的信号(网页正文提取正在被降级)。
/// 形态变了(coding 开/关、「记住」意图切换、Tavily 开关 → 被摘工具或
/// 前后工具数不同)再报新的。
///
/// 形态键 = **排序后的被摘工具名** + 裁剪前后的工具数(顺序无关:
/// `trim_to_cap` 按优先级表摘,顺序本就确定,排序只为形态键稳定)。
#[cfg(test)]
fn remember_tools_trimmed(dropped: &[String], before: usize, after: usize) -> bool {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let mut names = dropped.to_vec();
    names.sort();
    let shape = format!("dropped={};{}->{}", names.join(","), before, after);
    let mut guard = match seen.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    // insert 返回 true = 本形态首次出现 → 本次应当上报。
    guard.insert(shape)
}

/// 保留共享的当前配置记录；工具只持有本请求的独立快照，
/// 后续并行请求不得改变在途回合的脱敏档位。
/// `read_only_report = true` 时强制返回独立的 `ScrubLevel::Strict` 快照，
/// 既忽略 raw IPC 传入的较低 `scrub_level`，也绝不改写共享 `state.scrub_level`。
async fn prepare_turn_tool_scrub(
    shared: &Arc<tokio::sync::Mutex<ScrubLevel>>,
    requested: Option<&str>,
    read_only_report: bool,
) -> Arc<tokio::sync::Mutex<ScrubLevel>> {
    if read_only_report {
        return Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict));
    }
    let level = ScrubLevel::frontend_name_or_default(requested);
    *shared.lock().await = level;
    Arc::new(tokio::sync::Mutex::new(level))
}

#[allow(clippy::too_many_arguments)]
async fn validate_codex_chat_preflight_with_hooks<WS, F, Fut>(
    args: &ChatArgs,
    codex_runtime: &crate::codex_runtime_tauri::CodexRuntimeState,
    gateway: &crate::gateway_tauri::GatewayTauriState,
    region: Region,
    staging: bool,
    check_image_budget: bool,
    wait_for_settle: WS,
    mut refresh_snapshot: F,
) -> Result<crate::codex_runtime_tauri::ResolvedCodexRoute, String>
where
    WS: std::future::Future<Output = ()>,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    if check_image_budget {
        validate_codex_image_frame_budget(args)?;
    }
    if is_builtin_chat_args(args) {
        return codex_runtime
            .resolve_builtin_turn_route_with_settle(
                gateway,
                region,
                staging,
                requested_builtin_model(args),
                wait_for_settle,
            )
            .await;
    }
    let provider_id = args
        .options
        .provider_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "codex_runtime:provider_required".to_string())?;
    match codex_runtime
        .resolve_turn_route_with_settle(gateway, provider_id, &args.options.model, wait_for_settle)
        .await
    {
        Ok(route) => Ok(route),
        Err(err)
            if err == "codex_runtime:credential_missing"
                || err == "codex_runtime:model_unsupported" =>
        {
            if !refresh_snapshot().await {
                return Err(err);
            }
            codex_runtime
                .resolve_turn_route_with_settle(
                    gateway,
                    provider_id,
                    &args.options.model,
                    std::future::ready(()),
                )
                .await
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
async fn validate_codex_chat_preflight(
    app: Option<&AppHandle>,
    args: &ChatArgs,
    codex_runtime: &crate::codex_runtime_tauri::CodexRuntimeState,
    gateway: &crate::gateway_tauri::GatewayTauriState,
) -> Result<crate::codex_runtime_tauri::ResolvedCodexRoute, String> {
    validate_codex_chat_preflight_inner(app, args, codex_runtime, gateway, Region::Cn, false, true)
        .await
}

async fn validate_codex_chat_preflight_inner<R: tauri::Runtime>(
    app: Option<&AppHandle<R>>,
    args: &ChatArgs,
    codex_runtime: &crate::codex_runtime_tauri::CodexRuntimeState,
    gateway: &crate::gateway_tauri::GatewayTauriState,
    region: Region,
    staging: bool,
    check_image_budget: bool,
) -> Result<crate::codex_runtime_tauri::ResolvedCodexRoute, String> {
    let wait_for_settle = async {
        if let Some(app) = app {
            let _ =
                crate::gateway_tauri::recover_app_gateway_for_consumer(app, "codex_chat_preflight")
                    .await;
        } else {
            gateway
                .wait_for_boot_settle(std::time::Duration::from_secs(3))
                .await;
        }
    };
    validate_codex_chat_preflight_with_hooks(
        args,
        codex_runtime,
        gateway,
        region,
        staging,
        check_image_budget,
        wait_for_settle,
        || async move {
            if let Some(app) = app {
                let _ = crate::gateway_tauri::push_route_snapshot_async(app).await;
                true
            } else {
                false
            }
        },
    )
    .await
}

fn normalize_lexical_path(path: &std::path::Path) -> String {
    use std::path::{Component, PathBuf};

    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => out.push(comp.as_os_str()),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().into_owned()
}

/// 为 Codex 隔离域生成确定性的项目键：优先 `memory_cwd`，缺省回退 `run_shell_cwd`，
/// 两者均为空时返回 `"unbound"`；存在路径走 `canonicalize` 收口尾斜杠/符号链接，
/// 不存在路径走词法归一化，保证同项目稳定命中同一隔离域、不同项目严格隔离。
fn compute_codex_domain_key(memory_cwd: Option<&str>, run_shell_cwd: &str) -> String {
    let raw = memory_cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let trimmed = run_shell_cwd.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        });
    let Some(raw_path) = raw else {
        return "unbound".to_string();
    };
    let normalized = match std::fs::canonicalize(raw_path) {
        Ok(canon) => canon.to_string_lossy().into_owned(),
        Err(_) => normalize_lexical_path(std::path::Path::new(raw_path)),
    };
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        "unbound".to_string()
    } else if trimmed == "unbound" {
        "path:unbound".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Codex 线程提示词二分：`base` 替换 Codex 内建英文 coding-agent 基础提示词，
/// `developer` 承载本回合动态上下文。避免两套系统提示词叠加（双倍 token、中英文风格互相冲突）。
struct CodexInstructions {
    base: String,
    developer: String,
}

/// 为 Codex 运行时装配线程提示词：
/// - `base`：Kaya 既有 `load_system_prompt`（经 `thread/start.baseInstructions` 替换 Codex 内建提示词）；
/// - `developer`：`kaya_tool__<name>` 动态工具名映射引导。回答语言随 `turn/start` 更新。
fn assemble_codex_instructions(
    locale: Locale,
    trusted_root: &str,
    available_tool_names: &[&str],
) -> CodexInstructions {
    let base = kaya_core::llm::system_prompt::load_system_prompt(
        locale,
        trusted_root,
        available_tool_names,
    );
    let mut sections = Vec::new();
    if !available_tool_names.is_empty() {
        let mut tool_lines = Vec::with_capacity(available_tool_names.len() + 2);
        tool_lines.push("[Kaya Dynamic Tools Bridge]".to_string());
        tool_lines.push(
            "All Kaya tools in this Codex session are registered with the `kaya_tool__` wire \
             prefix. Do not invoke built-in Codex shell or exec tools directly; call only the \
             registered Kaya dynamic tools below:"
                .to_string(),
        );
        for name in available_tool_names {
            let wire = kaya_core::chat_runtime::codex_protocol::encode_wire_tool_name(name);
            tool_lines.push(format!("- `{name}` -> `{wire}`"));
        }
        sections.push(tool_lines.join("\n"));
    }

    CodexInstructions {
        base,
        developer: sections.join("\n\n"),
    }
}

struct DesktopTurnToolInputs {
    slim_turn: bool,
    coding_mode: bool,
    read_only_report: bool,
    allow_local_agy: bool,
    run_shell_cwd: String,
    run_shell_shell: String,
    run_shell_timeout_secs: u64,
    run_shell_output_cap_bytes: u64,
    env_snapshot: Arc<std::collections::HashMap<String, String>>,
    policy_context: kaya_core::llm::policy::PolicyContext,
    scrub: Arc<tokio::sync::Mutex<ScrubLevel>>,
    terminal_history: kaya_core::pty::TerminalHistoryStore,
    terminal_writers: kaya_core::pty::TerminalWriterStore,
    control_grants: kaya_core::llm::control_grants::ControlGrantStore,
    config_edit_grants: kaya_core::llm::config_edit_grants::ConfigEditGrantStore,
    agent_state_registry: kaya_core::agents::state_registry::AgentStateRegistry,
    coordination: Option<kaya_core::coordination::engine::CoordinationEngine>,
    remote_bridge: Option<Arc<dyn kaya_core::remote::peer_agent_access::RemoteAgentBridge>>,
    write_dedup: kaya_core::llm::tools::terminal_write::WriteDedupStore,
    task_snapshot: Vec<kaya_core::llm::tools::task_list::TaskItem>,
    schedule_snapshot: Vec<kaya_core::llm::tools::schedule_manage::ScheduleItem>,
    queue_snapshot: Vec<kaya_core::llm::tools::task_queue::QueueItem>,
    queue_item_ids: Vec<String>,
    planning_source_trigger: Option<String>,
    conversation_id: String,
    turn_id: Option<String>,
    inline_optimize_attempt_id: Option<String>,
    sink: Arc<dyn LlmEventSink>,
    search_cfg: kaya_core::llm::search_config::SearchProvidersConfig,
    http: Option<Arc<kaya_core::llm::tools::tavily::client::TavilyClient>>,
    agent_action_starter: Arc<dyn kaya_core::llm::tools::agent_manage::AgentActionStarter>,
}

async fn build_desktop_turn_tools(
    inputs: DesktopTurnToolInputs,
) -> kaya_core::llm::tool_registry::ToolRegistry {
    let DesktopTurnToolInputs {
        slim_turn,
        coding_mode,
        read_only_report,
        allow_local_agy,
        run_shell_cwd,
        run_shell_shell,
        run_shell_timeout_secs,
        run_shell_output_cap_bytes,
        env_snapshot,
        policy_context,
        scrub,
        terminal_history,
        terminal_writers,
        control_grants,
        config_edit_grants,
        agent_state_registry,
        coordination,
        remote_bridge,
        write_dedup,
        task_snapshot,
        schedule_snapshot,
        queue_snapshot,
        queue_item_ids,
        planning_source_trigger,
        conversation_id,
        turn_id,
        inline_optimize_attempt_id,
        sink,
        search_cfg,
        http,
        agent_action_starter,
    } = inputs;

    let mut tools_registry = if slim_turn {
        kaya_core::llm::tool_registry::ToolRegistry::new()
    } else {
        let mut tools_registry = kaya_core::llm::tool_registry::ToolRegistry::new();
        tools_registry.register(Arc::new(kaya_core::llm::tools::probe_env::ProbeEnvTool));
        // 工具装配时尚未确定回合能否使用持久线程。完整文件权限只能由宿主在授权后赋予。
        let mut policy_context = policy_context;
        policy_context.restrict_sensitive_reads = true;
        let policy_context_for_list_dir = policy_context.clone();
        tools_registry.register(Arc::new(kaya_core::llm::tools::run_shell::RunShellTool {
            cwd: run_shell_cwd,
            shell: run_shell_shell,
            scrub_level: scrub.clone(),
            policy_context,
            timeout_secs: run_shell_timeout_secs,
            output_cap_bytes: run_shell_output_cap_bytes,
            env_snapshot,
        }));
        tools_registry.register(Arc::new(kaya_core::llm::tools::list_dir::ListDirTool {
            policy_context: policy_context_for_list_dir,
            scrub_level: scrub.clone(),
        }));
        let agent_catalog = std::sync::Arc::new(kaya_core::agents::catalog::load_catalog());
        tools_registry.register(Arc::new(
            kaya_core::llm::tools::terminal_read::TerminalReadTool {
                store: terminal_history.clone(),
                scrub_level: scrub.clone(),
                writers: terminal_writers.clone(),
                grants: control_grants.clone(),
                catalog: agent_catalog.clone(),
                conversation_id: conversation_id.clone(),
                allowed_tabs: None,
                remote_bridge: remote_bridge.clone(),
                strict_scrub: read_only_report,
                allow_local_agy,
                state_registry: Some(agent_state_registry.clone()),
            },
        ));
        tools_registry.register(Arc::new(
            kaya_core::llm::tools::agent_state::AgentStateTool {
                registry: agent_state_registry.clone(),
                allowed_tabs: None,
                coordination: coordination.clone(),
                queue: queue_snapshot.clone(),
                remote_bridge: remote_bridge.clone(),
                strict_scrub: read_only_report,
                allow_local_agy,
                scrub_level: scrub.clone(),
            },
        ));
        tools_registry.register(Arc::new(
            kaya_core::llm::tools::agent_report::AgentReportTool {
                scrub_level: scrub.clone(),
                allowed_tabs: None,
                remote_bridge: remote_bridge.clone(),
                strict_scrub: read_only_report,
                allow_local_agy,
                writers: terminal_writers.clone(),
                catalog: agent_catalog.clone(),
                state_registry: Some(agent_state_registry.clone()),
            },
        ));
        if coding_mode {
            tools_registry.register(Arc::new(
                kaya_core::llm::tools::terminal_write::TerminalWriteTool {
                    legacy_write_allowed:
                        kaya_core::llm::tools::terminal_write::legacy_write_authority(
                            coordination.clone(),
                        ),
                    writers: terminal_writers,
                    grants: control_grants,
                    catalog: agent_catalog,
                    sink: sink.clone(),
                    conversation_id: conversation_id.clone(),
                    scrub_level: scrub.clone(),
                    detect: Arc::new(kaya_core::agents::running::foreground_agent_outcome),
                    max_writes_per_min:
                        kaya_core::llm::tools::terminal_write::DEFAULT_MAX_WRITES_PER_MIN,
                    state_registry: Some(agent_state_registry.clone()),
                    dedup: Some(write_dedup),
                    history: terminal_history.clone(),
                    remote_bridge: remote_bridge.clone(),
                    strict_scrub: read_only_report,
                    remote_origin: Some(
                        kaya_core::remote::peer_agent_access::RemoteGrantOrigin::Desktop {
                            conversation_id: conversation_id.clone(),
                        },
                    ),
                },
            ));
        }
        tools_registry.register(Arc::new(kaya_core::llm::tools::task_list::TaskListTool {
            tasks: task_snapshot,
            sink: Some(sink.clone()),
            conversation_id: conversation_id.clone(),
        }));
        tools_registry.register(Arc::new(
            kaya_core::llm::tools::schedule_manage::ScheduleManageTool {
                schedules: schedule_snapshot,
                sink: sink.clone(),
                conversation_id: conversation_id.clone(),
                headless: false,
            },
        ));
        tools_registry.register(Arc::new(kaya_core::llm::tools::task_queue::TaskQueueTool {
            queue_item_ids,
            queue: queue_snapshot,
            sink: sink.clone(),
            conversation_id: conversation_id.clone(),
            coordination,
            source_trigger_id: planning_source_trigger,
            local_tabs: Some(terminal_history),
            state_registry: Some(agent_state_registry),
            remote_bridge,
            strict_scrub: read_only_report,
        }));
        if let (Ok(home), Ok(kimi_home), Ok(codex_home)) = (
            kaya_core::agents::config::agent_home("claude-code"),
            kaya_core::agents::config::agent_home("kimi-code"),
            kaya_core::agents::config::agent_home("codex"),
        ) {
            tools_registry.register(Arc::new(
                kaya_core::llm::tools::agent_config::AgentConfigTool {
                    home: home.clone(),
                    kimi_home: kimi_home.clone(),
                    codex_home: codex_home.clone(),
                    grants: config_edit_grants,
                    sink: sink.clone(),
                    conversation_id: conversation_id.clone(),
                    scrub_level: scrub.clone(),
                    headless: false,
                },
            ));
            let metadata_resolver: kaya_core::llm::config_optimize::ModelMetadataResolver =
                Arc::new(|agent_id: String| {
                    Box::pin(async move {
                        tauri::async_runtime::spawn_blocking(move || {
                            crate::agent_config_optimize_tauri::resolve_model_metadata(&agent_id)
                        })
                        .await
                        .ok()
                        .flatten()
                    })
                });
            tools_registry.register(Arc::new(
                kaya_core::llm::tools::agent_config_analyze::AgentConfigAnalyzeTool {
                    home,
                    kimi_home,
                    codex_home,
                    metadata: metadata_resolver,
                    sink,
                    conversation_id,
                    turn_origin: "desktop",
                    turn_id,
                    inline_optimize_attempt_id,
                    scrub_level: scrub.clone(),
                },
            ));
        }
        tools_registry.register(Arc::new(
            kaya_core::llm::tools::agent_manage::AgentManageTool {
                catalog_dir: None,
                bundle_dirs: None,
                toolchain_probe: None,
                scrub_level: scrub.clone(),
                starter: agent_action_starter,
            },
        ));
        if let Some(http) = http {
            for tool in tavily::build_tools(&search_cfg, http, scrub) {
                tools_registry.register(tool);
            }
        }
        tools_registry
    };

    apply_turn_tool_profile(&mut tools_registry, read_only_report);

    let drift = if slim_turn {
        None
    } else if read_only_report {
        read_only_report_tool_set_drift(&tools_registry.names())
    } else {
        base_tool_set_drift(&tools_registry.names())
    };
    debug_assert!(
        drift.is_none(),
        "桌面工具集与对应 profile 清单漂移(新增/删除工具后必须同步 \
         tool_registry 清单): {drift:?}"
    );
    if let Some(drift) = drift {
        if remember_base_tool_set_drift(&drift) {
            let _ = kaya_core::app_log::io::append_line(
                "llm_chat",
                "warn",
                serde_json::json!({
                    "event": if read_only_report {
                        "llm_chat.read_only_report_tool_set_drift"
                    } else {
                        "llm_chat.base_tool_set_drift"
                    },
                    "missing": drift.missing,
                    "unexpected": drift.unexpected,
                }),
            )
            .await;
        }
    }
    tools_registry
}

#[async_trait::async_trait]
trait CodexTurnExecutor: Send + Sync {
    async fn run_turn(
        &self,
        params: kaya_core::chat_runtime::codex_host::CodexTurnParams,
    ) -> Result<(), kaya_core::chat_runtime::RuntimeError>;
}

#[async_trait::async_trait]
impl CodexTurnExecutor for kaya_core::chat_runtime::codex_host::CodexRuntimeHost {
    async fn run_turn(
        &self,
        params: kaya_core::chat_runtime::codex_host::CodexTurnParams,
    ) -> Result<(), kaya_core::chat_runtime::RuntimeError> {
        kaya_core::chat_runtime::codex_host::CodexRuntimeHost::run_turn(self, params).await
    }
}

struct DesktopCodexExecutor {
    host: Arc<kaya_core::chat_runtime::codex_host::CodexRuntimeHost>,
    pre_scoped:
        parking_lot::Mutex<Option<kaya_core::chat_runtime::codex_host::ScopedSupervisorContext>>,
}

#[async_trait::async_trait]
impl CodexTurnExecutor for DesktopCodexExecutor {
    async fn run_turn(
        &self,
        params: kaya_core::chat_runtime::codex_host::CodexTurnParams,
    ) -> Result<(), kaya_core::chat_runtime::RuntimeError> {
        if params.host_turn || params.read_only_report {
            return self.host.run_turn(params).await;
        }
        let pre = self.pre_scoped.lock().take();
        self.host
            .run_turn_with_supervisor_context(params, move || pre)
            .await
    }
}

#[cfg(test)]
struct DesktopCodexTestDispatch {
    route: crate::codex_runtime_tauri::ResolvedCodexRoute,
    executor: Arc<dyn CodexTurnExecutor>,
}

struct CodexDesktopTurnInputs {
    executor: Arc<dyn CodexTurnExecutor>,
    lifecycle_lease: Arc<kaya_core::llm::turn_lifecycle::TurnLease>,
    user_commit: Option<kaya_core::chat_runtime::codex_host::CodexUserCommit>,
    abort_flags:
        Arc<tokio::sync::Mutex<std::collections::HashMap<String, Arc<watch::Sender<bool>>>>>,
    my_sender: Arc<watch::Sender<bool>>,
    abort_rx: watch::Receiver<bool>,
    conversations: kaya_core::llm::conversation::ConversationStore,
    conversation_id: String,
    resume_fingerprint: Option<String>,
    domain_key: String,
    final_user_text: String,
    situation_prefix: Option<String>,
    images: Vec<ImageAttachment>,
    handoff_summary: Option<(String, u64)>,
    codex_route: crate::codex_runtime_tauri::ResolvedCodexRoute,
    builtin_auth: Option<Arc<kaya_core::gateway::consumer_capability::BuiltinChatAuthorization>>,
    paid_authority: Option<kaya_core::net::proxy::SendGate>,
    thinking_enabled: bool,
    read_only_report: bool,
    host_turn: bool,
    must_reply: bool,
    locale: Locale,
    trusted_root: String,
    memory_cwd: Option<String>,
    memory_caller: Option<kaya_core::memory::scope::CallerScope>,
    project_registry: Option<kaya_core::coordination::project::ProjectRegistry>,
    codex_host: Option<Arc<kaya_core::chat_runtime::codex_host::CodexRuntimeHost>>,
    messages_for_reply_language: Vec<Message>,
    tool_inputs: DesktopTurnToolInputs,
    native_options: kaya_core::chat_runtime::codex_interaction::NativeTurnPreferences,
    caller_window_label: Option<String>,
    sink: Arc<dyn LlmEventSink>,
    app_log_dir: std::path::PathBuf,
}

/// Codex 桌面回合执行体：
/// - 持 `_lifecycle_lease` 与 RAII `AbortFlagGuard`（Controller Ruling #3：`abort_flags`
///   清理由壳层经 `Arc::ptr_eq` 拥有，绝不误删后起回合的 flag）；
async fn execute_codex_desktop_turn(
    inputs: CodexDesktopTurnInputs,
) -> Result<(), kaya_core::chat_runtime::RuntimeError> {
    let CodexDesktopTurnInputs {
        executor,
        lifecycle_lease,
        user_commit,
        abort_flags,
        my_sender,
        abort_rx,
        conversations,
        conversation_id,
        resume_fingerprint,
        domain_key,
        final_user_text,
        situation_prefix,
        images,
        handoff_summary,
        codex_route,
        builtin_auth,
        paid_authority,
        thinking_enabled,
        read_only_report,
        host_turn,
        must_reply,
        locale,
        trusted_root,
        memory_cwd,
        memory_caller,
        project_registry,
        codex_host,
        messages_for_reply_language,
        tool_inputs,
        native_options,
        caller_window_label,
        sink,
        app_log_dir,
    } = inputs;

    let _lifecycle_lease = lifecycle_lease;
    let turn_identity = _lifecycle_lease.identity();
    let user_submitted = Arc::new(std::sync::atomic::AtomicBool::new(user_commit.is_none()));
    let sink: Arc<dyn LlmEventSink> = Arc::new(CodexSubmissionSink {
        inner: sink,
        submitted: user_submitted.clone(),
    });
    let sink_for_panic = sink.clone();
    let conv_for_panic = conversation_id.clone();

    let panic_result = std::panic::AssertUnwindSafe(async move {
        let _abort_flag_guard = kaya_core::llm::agent::AbortFlagGuard::new(
            abort_flags,
            conversation_id.clone(),
            my_sender,
        );

        // 系统 Codex 的学习、召回和线程压缩由 App Server 处理，不能再投递到旧巩固链路。
        let shared_codex = codex_host
            .as_ref()
            .is_some_and(|host| host.uses_persistent_system_homes());
        let registry_access = kaya_core::memory::scope::ProjectRegistryAccess::from_option_strict(
            project_registry,
            "coordination_unavailable",
        );
        let local_only = tool_inputs.allow_local_agy;
        let tools_registry = build_desktop_turn_tools(tool_inputs).await;
        let tool_names_owned = tools_registry.names();
        let tool_names: Vec<&str> = tool_names_owned.iter().map(String::as_str).collect();
        let reply_language = if host_turn {
            None
        } else {
            kaya_core::llm::reply_language::latest_real_user_language(&messages_for_reply_language)
        };
        let (instructions, memory_thread) = build_current_codex_instructions(
            codex_host.as_deref(),
            &conversation_id,
            locale,
            &trusted_root,
            &tool_names,
            memory_cwd.as_deref(),
            &registry_access,
            memory_caller.as_ref(),
        )
        .await;
        if shared_codex
            && memory_cwd.is_some()
            && matches!(
                memory_thread,
                kaya_core::chat_runtime::codex_host::CodexMemoryThread::Ephemeral
            )
        {
            return Err(kaya_core::chat_runtime::RuntimeError::RouteRevoked);
        }
        if !*abort_rx.borrow() {
            if let Some(ref caller) = memory_caller {
                let _ = conversations
                    .bind_turn_memory_scope_if_idle(
                        &conversation_id,
                        &turn_identity.runtime_turn_id,
                        caller.to_write_scope(),
                    )
                    .await;
            }
        }

        let handoff_scope = memory_caller.as_ref().and_then(|caller| {
            let current = kaya_core::memory::scope::CallerScope::from_cwd_with_access(
                memory_cwd.as_deref(),
                &registry_access,
            );
            (current == *caller)
                .then(|| current.handoff_scope(memory_cwd.as_deref()))
                .flatten()
        });
        // 领取后才签发 proof。把来源与这份不可变证明对齐；之后清空由宿主在首发锁内拦截。
        let erasure_epoch = memory_thread.handoff_erasure_epoch();
        if let Some(epoch) = erasure_epoch {
            conversations.bind_handoff_erasure_epoch(epoch);
        }
        let guarded_handoff_summary = handoff_summary
            .filter(|(_, source)| {
                handoff_scope.is_some() && (!shared_codex || Some(*source) == erasure_epoch)
            })
            .and_then(|(text, _)| {
                kaya_core::chat_runtime::handoff::guard_handoff_summary_text(&text)
            })
            .map(|summary| summary.text);
        let tracked_commit = user_commit.map(|mut user| {
            let submitted = user_submitted.clone();
            let commit = user.commit;
            user.commit = Box::pin(async move {
                // 调用 commit 时发送已经成立。即便本地 owner 变化，也须经事件关闭原回合。
                submitted.store(true, std::sync::atomic::Ordering::Release);
                commit.await
            });
            user
        });
        let params = kaya_core::chat_runtime::codex_host::CodexTurnParams {
            conversation_id: conversation_id.clone(),
            resume_fingerprint,
            domain_key,
            user_text: final_user_text,
            situation_prefix,
            images,
            handoff_summary: guarded_handoff_summary,
            handoff_scope,
            user_commit: parking_lot::Mutex::new(tracked_commit),
            provider_id: codex_route.provider_id,
            model_id: codex_route.model_id,
            wire_model: codex_route.wire_model,
            protocol: codex_route.protocol,
            route: codex_route.route,
            route_revision: codex_route.route_revision,
            builtin_auth,
            paid_authority,
            thinking_enabled,
            read_only_report,
            host_turn,
            must_reply,
            locale,
            reply_language: reply_language.unwrap_or(locale),
            base_instructions: instructions.base,
            developer_instructions: instructions.developer,
            memory_thread: if local_only {
                memory_thread.into_local_only()
            } else {
                memory_thread
            },
            tools: tools_registry,
            conversations,
            turn_identity: Some(turn_identity),
            native_options,
            caller_window_label,
            sink,
            abort_rx,
        };

        let turn_result = executor.run_turn(params).await;
        if let Err(err) = &turn_result {
            agent::_llm_trace(
                "llm_chat.codex_turn_error",
                &format!("conv_id={conversation_id} code={}", err.code()),
            );
        }
        turn_result
    })
    .catch_unwind()
    .await;

    match panic_result {
        Ok(outcome) => outcome,
        Err(_) => {
            codex_turn_panic_fallback(sink_for_panic, conv_for_panic, app_log_dir).await;
            Err(kaya_core::chat_runtime::RuntimeError::InternalError)
        }
    }
}

pub(crate) async fn abort_conversation_inner(
    state: &LLMState,
    codex_runtime: &crate::codex_runtime_tauri::CodexRuntimeState,
    conversation_id: &str,
) -> Result<(), String> {
    state
        .desktop_chat_cancellations
        .cancel(conversation_id, None);
    {
        let map = state.abort_flags.lock().await;
        if let Some(flag) = map.get(conversation_id) {
            let _ = flag.send_replace(true);
        }
    }
    // #17: 显式中止会话必须同步清除 Rust 内存中的待交接摘要，避免前端 stopAgent() 清空后
    // 下一次切后端时把已中止的旧摘要重新复活。
    codex_runtime.clear_pending_handoff(conversation_id);
    // 严格在释放 `abort_flags` 锁后再向 CodexRuntimeHost 发零阻塞 `turn/interrupt`：
    // Native Kaya 会话不在 Codex 池内时为 no-op Ok(())，且绝不向任何外部 PTY 写 Ctrl+C。
    if let Err(err) = codex_runtime
        .current_chat_host()
        .interrupt_conversation(conversation_id)
        .await
    {
        agent::_llm_trace(
            "llm_abort.codex_interrupt_err",
            &format!("conv_id={conversation_id} code={}", err.code()),
        );
    }
    Ok(())
}

async fn await_chat_preflight<T>(
    cancel: &mut watch::Receiver<bool>,
    work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        _ = cancel.wait_for(|cancelled| *cancelled) => Err("codex_runtime:interrupted".into()),
        result = work => result,
    }
}

/// Codex 模式忙态前置门禁：持 `lock_desktop_chat_start` 后、一切状态变更
/// （`source_event` / `situation_fingerprints` / `mirror_on_turn_start` / `abort_flags` /
/// `TurnLifecycleRegistry` / `ConversationStore` / `UserMessageCommitted`）之前校验。
///
/// Codex 运行时（回合或压缩）严格单飞不支持覆盖抢占：若同 `conversation_id` 已有在途操作，
/// host 回合遇到 IM 在途时沿用 `host_turn_skipped:`，其余一律 fail-closed 返回
/// `codex_runtime:turn_in_progress`，且绝不向既有 `abort_flags` 发送中断信号或覆写条目。
async fn ensure_codex_conversation_idle(
    state: &LLMState,
    channel: &ChannelState,
    args: &ChatArgs,
) -> Result<(), String> {
    // 锁序:先 abort_flags 后 turn_origins(与 inbound.rs / register_desktop_turn_slot 一致)。
    let flags = state.abort_flags.lock().await;
    if !flags.contains_key(&args.conversation_id) {
        return Ok(());
    }
    if args.host_turn {
        let origin = channel
            .turn_origins()
            .lock()
            .await
            .get(&args.conversation_id)
            .copied();
        if origin == Some(kaya_core::channels::TurnOrigin::Im) {
            return Err(format!(
                "host_turn_skipped: conversation {} has an in-flight IM turn",
                args.conversation_id
            ));
        }
    }
    Err(format!(
        "codex_runtime:{}",
        kaya_core::chat_runtime::RuntimeError::TurnInProgress.code()
    ))
}

/// 在 `abort_flags` 锁内原子登记桌面回合槽位与未激活的 `TurnLifecycleRegistry` lease
/// （激活延迟到 JWT 探测与 `source_event` 入场校验全部通过、临近提交用户消息之前执行）：
/// - Native Kaya（`is_codex_runtime == false`）：沿用既有「host 回合不抢 IM，其余后到者 signal-prev 并覆盖」；
/// - Codex（`is_codex_runtime == true`）：二次校验防 IM 并发竞态，发现任何在途条目即
///   fail-closed 拒绝，绝不覆盖 `abort_flags` 或登记 `TurnLifecycleRegistry`。
async fn register_desktop_turn_slot(
    state: &LLMState,
    channel: &ChannelState,
    args: &ChatArgs,
    is_codex_runtime: bool,
    my_sender: &Arc<watch::Sender<bool>>,
) -> Result<kaya_core::llm::turn_lifecycle::TurnLease, String> {
    // 锁序:先 abort_flags 后 turn_origins(与 inbound.rs 注册点一致,两处都按这个顺序取锁,防死锁)。
    let mut flags = state.abort_flags.lock().await;
    let turn_origins = channel.turn_origins();
    let mut origins = turn_origins.lock().await;
    let cancelled = my_sender.borrow();
    if *cancelled {
        return Err("codex_runtime:interrupted".into());
    }
    if let Some(prev) = flags.get(&args.conversation_id) {
        if args.host_turn {
            let origin = origins.get(&args.conversation_id).copied();
            if origin == Some(kaya_core::channels::TurnOrigin::Im) {
                return Err(format!(
                    "host_turn_skipped: conversation {} has an in-flight IM turn",
                    args.conversation_id
                ));
            }
        }
        if is_codex_runtime {
            return Err(format!(
                "codex_runtime:{}",
                kaya_core::chat_runtime::RuntimeError::TurnInProgress.code()
            ));
        }
        let _ = prev.send_replace(true);
    }
    flags.insert(args.conversation_id.clone(), my_sender.clone());
    let lifecycle_lease = state.turn_lifecycle.register(
        args.conversation_id.clone(),
        args.turn_id.clone(),
        "desktop".into(),
        args.inline_optimize_attempt_id.clone(),
        Some(args.chat_session_id.clone()),
        args.owner_view_id.clone(),
    );

    // 登记本回合来源(与 IM 侧 handle_inbound 的 TurnOrigin::Im 对称)。
    origins.insert(
        args.conversation_id.clone(),
        kaya_core::channels::TurnOrigin::Desktop,
    );
    Ok(lifecycle_lease)
}

fn validate_codex_image_frame_budget(args: &ChatArgs) -> Result<(), String> {
    validate_codex_image_echo(&args.user_text, &args.images)
}

fn validate_codex_image_echo(text: &str, images: &[ImageArgs]) -> Result<(), String> {
    if images.is_empty() {
        return Ok(());
    }
    let attachments: Vec<ImageAttachment> = images
        .iter()
        .map(|i| ImageAttachment {
            mime: i.mime.clone(),
            data_base64: i.data_base64.clone(),
        })
        .collect();
    let req = kaya_core::chat_runtime::codex_protocol::RpcRequest::turn_start(
        0,
        kaya_core::chat_runtime::codex_protocol::RequestId::Int(i64::MAX),
        &kaya_core::chat_runtime::codex_protocol::TurnStartSpec {
            thread_id: "preflight",
            text,
            images: &attachments,
            effort: None,
            reply_language: None,
        },
    );
    if !req.image_user_item_fits_inbound_frame() {
        return Err(
            "images_invalid:Codex userMessage 超过 1 MiB 入站帧预算，请缩小图片或减少图片数量"
                .into(),
        );
    }
    Ok(())
}

fn validate_chat_images_preflight(args: &ChatArgs, is_codex_runtime: bool) -> Result<(), String> {
    if let Err(e) = validate_images(&args.images) {
        return Err(format!("images_invalid:{e}"));
    }
    if is_codex_runtime {
        validate_codex_image_frame_budget(args)?;
    }
    Ok(())
}

async fn preflight_chat_images_and_codex_for_runtime<R: tauri::Runtime>(
    app: Option<&AppHandle<R>>,
    args: &ChatArgs,
    is_codex_runtime: bool,
    codex_runtime: &crate::codex_runtime_tauri::CodexRuntimeState,
    gateway: &crate::gateway_tauri::GatewayTauriState,
    region: Region,
    staging: bool,
) -> Result<Option<crate::codex_runtime_tauri::ResolvedCodexRoute>, String> {
    // 粘贴图片校验必须在网关解析 / 路由预检之前快败：
    // `images_invalid:<原因>`（超限 / 类型不符 / Codex `turn/start` 1 MiB 帧超限）。
    validate_chat_images_preflight(args, is_codex_runtime)?;

    #[cfg(test)]
    if is_codex_runtime {
        if let Some(fixture) =
            app.and_then(|app| tauri::Manager::try_state::<DesktopCodexTestDispatch>(app))
        {
            return Ok(Some(fixture.route.clone()));
        }
    }

    if is_codex_runtime {
        Ok(Some(
            validate_codex_chat_preflight_inner(
                app,
                args,
                codex_runtime,
                gateway,
                region,
                staging,
                false,
            )
            .await?,
        ))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
async fn preflight_chat_images_and_codex(
    app: Option<&AppHandle>,
    args: &ChatArgs,
    is_codex: bool,
    codex: &crate::codex_runtime_tauri::CodexRuntimeState,
    gateway: &crate::gateway_tauri::GatewayTauriState,
) -> Result<Option<crate::codex_runtime_tauri::ResolvedCodexRoute>, String> {
    preflight_chat_images_and_codex_for_runtime(
        app,
        args,
        is_codex,
        codex,
        gateway,
        Region::Cn,
        false,
    )
    .await
}

#[cfg(test)]
async fn probe_builtin_jwt_after_slot_with<F>(
    state: &LLMState,
    args: &ChatArgs,
    is_codex_runtime: bool,
    probe: F,
    my_sender: &Arc<watch::Sender<bool>>,
    abort_rx: &watch::Receiver<bool>,
) -> Result<bool, String>
where
    F: std::future::Future<Output = Result<String, String>>,
{
    if !is_codex_runtime && args.options.use_builtin_chat {
        let mut cancel = abort_rx.clone();
        let result = tokio::select! {
            biased;
            _ = cancel.wait_for(|cancelled| *cancelled) => Ok(String::new()),
            result = probe => result,
        };
        if let Err(e) = result {
            remove_abort_flag(state, &args.conversation_id, my_sender).await;
            return Err(e);
        }
    }
    if *abort_rx.borrow() {
        remove_abort_flag(state, &args.conversation_id, my_sender).await;
        return Ok(true);
    }
    Ok(false)
}

type PinnedRemoteBridgeResult = (
    Option<kaya_core::remote::peer_agent_access::PinnedRemoteTarget>,
    Option<Arc<dyn kaya_core::remote::peer_agent_access::RemoteAgentBridge>>,
);

/// 回合入口跨机绑定目标校验与代际钉死：当 `agent_target` 指定远端设备时，
/// 在任何状态变更前核验 `device_id`、`generation` 与远端注册表现存实例精确匹配，
/// 失配即 fail-closed 返回 `stale_remote_target:<agent_id>@<pane_id>#<device_id>`；
/// 通过后返回 `GenerationPinnedRemoteBridge`，在整个回合内锁定该代次。
fn codex_read_only_blocks_remote(a: &ChatArgs, native: bool, bound: bool, tmp: bool) -> bool {
    let ro = matches!(a.options.codex_permission_mode, Some(m) if m.is_read_only());
    let temp = !bound || a.host_turn || a.read_only_report || !a.images.is_empty() || tmp;
    ro || (native && (temp || a.inline_optimize_attempt_id.is_some()))
}
fn check_remote_target_policy(
    target: Option<&kaya_core::llm::agent_binding::AgentTargetBinding>,
    isolated: bool,
) -> Result<(), String> {
    if let (true, Some(t)) = (isolated, target) {
        if let Some(d) = t.device_id.as_deref() {
            return Err(format!(
                "remote_target_isolated:{}@{}#{d}",
                t.agent_id, t.tab_id
            ));
        }
    }
    Ok(())
}
fn validate_and_pin_remote_target(
    agent_target: Option<&kaya_core::llm::agent_binding::AgentTargetBinding>,
    remote_bridge: Option<Arc<dyn kaya_core::remote::peer_agent_access::RemoteAgentBridge>>,
) -> Result<PinnedRemoteBridgeResult, String> {
    use kaya_core::remote::peer_agent_access::{
        GenerationPinnedRemoteBridge, PinnedRemoteTarget, RemoteAgentBridge, TargetResolution,
    };
    use kaya_core::remote::peer_protocol::{is_valid_peer_generation, is_valid_peer_id};

    let Some(target) = agent_target else {
        return Ok((None, remote_bridge));
    };
    let Some(dev_id) = target.device_id.as_deref() else {
        return Ok((None, remote_bridge));
    };
    let stale_err = || {
        format!(
            "stale_remote_target:{}@{}#{}",
            target.agent_id, target.tab_id, dev_id
        )
    };
    if !is_valid_peer_id(dev_id) {
        return Err(stale_err());
    }
    let Some(gen) = target
        .generation
        .as_deref()
        .filter(|g| is_valid_peer_generation(g))
    else {
        return Err(stale_err());
    };
    let Some(bridge) = remote_bridge else {
        return Err(stale_err());
    };
    match bridge.resolve_remote(&target.tab_id, Some(dev_id)) {
        TargetResolution::Remote(entry)
            if entry.device_id == dev_id
                && entry.pane_id == target.tab_id
                && entry.agent_id == target.agent_id
                && entry.generation == gen =>
        {
            let pin = PinnedRemoteTarget {
                device_id: dev_id.to_owned(),
                pane_id: target.tab_id.clone(),
                agent_id: target.agent_id.clone(),
                generation: gen.to_owned(),
            };
            let pinned_bridge: Arc<dyn RemoteAgentBridge> =
                Arc::new(GenerationPinnedRemoteBridge::new(bridge, pin.clone()));
            Ok((Some(pin), Some(pinned_bridge)))
        }
        _ => Err(stale_err()),
    }
}

// 只有 agent_manage 的桌面安装入口依赖 Wry，其余 Chat 命令逻辑共享。
pub trait DesktopChatRuntime: tauri::Runtime {
    fn chat_action_starter(
        app: AppHandle<Self>,
    ) -> Arc<dyn kaya_core::llm::tools::agent_manage::AgentActionStarter>;
}

impl DesktopChatRuntime for tauri::Wry {
    fn chat_action_starter(
        app: AppHandle<Self>,
    ) -> Arc<dyn kaya_core::llm::tools::agent_manage::AgentActionStarter> {
        Arc::new(crate::agents_tauri::TauriAgentActionStarter { app })
    }
}

#[cfg(test)]
impl DesktopChatRuntime for tauri::test::MockRuntime {
    fn chat_action_starter(
        _: AppHandle<Self>,
    ) -> Arc<dyn kaya_core::llm::tools::agent_manage::AgentActionStarter> {
        Arc::new(tests::NoopAgentActionStarter)
    }
}

fn claim_desktop_handoff(
    codex: &crate::codex_runtime_tauri::CodexRuntimeState,
    args: &ChatArgs,
    scope: Option<&kaya_core::memory::types::MemoryScope>,
    abort: &watch::Receiver<bool>,
) -> Option<(
    crate::codex_runtime_tauri::PendingHandoff,
    crate::codex_runtime_tauri::PendingHandoffs,
)> {
    args.turn_id
        .as_deref()
        .filter(|_| ordinary_desktop_turn(args))
        .and_then(|turn_id| codex.claim_handoff(&args.conversation_id, turn_id, scope, abort))
}

fn validate_desktop_native_preferences(
    window_label: &str,
    args: &ChatArgs,
) -> Result<kaya_core::chat_runtime::codex_interaction::NativeTurnPreferences, String> {
    let pref = kaya_core::chat_runtime::codex_interaction::NativeTurnPreferences {
        permission_mode: args.options.codex_permission_mode.unwrap_or_default(),
        collaboration_mode: args.options.codex_collaboration_mode.unwrap_or_default(),
        reasoning_effort: args.options.codex_reasoning_effort.unwrap_or_default(),
        allow_external_ecosystem: args.options.codex_allow_external_ecosystem,
    };
    if pref.requests_elevation()
        && (window_label != "main"
            || args.host_turn
            || args.read_only_report
            || args.inline_optimize_attempt_id.is_some())
    {
        return Err(format!(
            "codex_runtime:{}",
            kaya_core::chat_runtime::RuntimeError::PermissionDenied.code()
        ));
    }
    Ok(pref)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn llm_chat<R: DesktopChatRuntime>(
    window: tauri::WebviewWindow<R>,
    app: AppHandle<R>,
    state: State<'_, LLMState>,
    auth_state: State<'_, AuthState>,
    // Task 3(2026-08-22):Tauri 按类型注入,前端 invoke 参数不变;
    // 仅用于把任务清单快照顺带写进 channel 侧共享。
    channel: State<'_, ChannelState>,
    // 远程访问 1-D(2026-09-15):远程运行时在线时本 turn 的原始
    // LlmEvent 同步扇出到 SPA。未启用时零成本(见下方 sink 装配注释)。
    remote: State<'_, crate::remote_tauri::RemoteState>,
    // 双运行时 Chat(P1a Task 7):Tauri 按类型注入，前端 invoke payload 不变。
    codex_runtime: State<'_, crate::codex_runtime_tauri::CodexRuntimeState>,
    gateway: State<'_, crate::gateway_tauri::GatewayTauriState>,
    args: ChatArgs,
) -> Result<String, String> {
    kaya_core::llm::tools::task_queue::validate_queue_item_ids(
        args.host_turn,
        &args.queue_item_ids,
        &args.queue_snapshot,
    )
    .map_err(|error| error.to_string())?;
    // 桌面入口只有 Codex。旧调用方不得通过 runtime 字段恢复另一条执行路径。
    if args.options.runtime == Some(kaya_core::chat_runtime::ChatRuntimeKind::Kaya) {
        return Err("codex_runtime:invalid_runtime".into());
    }
    let native_options = validate_desktop_native_preferences(window.label(), &args)?;
    let caller_window_label = Some(window.label().to_owned());
    validate_session_resume(&args)?;
    // 首次 poll 即登记精确取消票。预检期间尚不占用正式回合槽，也不会抢占 IM。
    let (abort_tx, abort_rx) = watch::channel(false);
    let my_sender = Arc::new(abort_tx);
    if !state.desktop_chat_cancellations.register(
        &args.conversation_id,
        args.turn_id.as_deref(),
        &my_sender,
    ) {
        return Err("codex_runtime:interrupted".into());
    }
    let mut preflight_cancel = abort_rx.clone();
    let is_builtin_chat = is_builtin_chat_args(&args);
    let principal = await_chat_preflight(
        &mut preflight_cancel,
        check_chat_gates(&auth_state, is_builtin_chat),
    )
    .await?;
    let coding_mode = turn_gates(&args).coding_tools;
    if args.host_turn
        && args.read_only_report
        && args.interaction_notice.as_ref().is_some_and(|notice| {
            crate::supervision_tauri::owns_legacy_notice(
                &app,
                &args.chat_session_id,
                &notice.tab_id,
            )
        })
    {
        return Err("host_turn_skipped: supervisor owns this instance".into());
    }

    // 安装、网关和模型校验均先于用户消息提交，失败时保留原草稿。
    let mut codex_route = await_chat_preflight(
        &mut preflight_cancel,
        preflight_chat_images_and_codex_for_runtime(
            Some(&app),
            &args,
            true,
            &codex_runtime,
            &gateway,
            principal.region,
            principal.staging,
        ),
    )
    .await?
    .ok_or("codex_runtime:model_unsupported")?;

    let builtin_auth = if is_builtin_chat {
        #[cfg(test)]
        let has_test_dispatch =
            tauri::Manager::try_state::<DesktopCodexTestDispatch>(&app).is_some();
        #[cfg(not(test))]
        let has_test_dispatch = false;
        if has_test_dispatch {
            None
        } else {
            let (initial_refresher, auth) =
                crate::native_gateway_chat::bind_builtin_chat_for_principal(
                    &app,
                    Arc::clone(&principal),
                    kaya_core::gateway::consumer_capability::ConsumerKind::CodexMainChat,
                    None,
                );
            let jwt = await_chat_preflight(
                &mut preflight_cancel,
                initial_refresher(
                    false,
                    Some(crate::native_gateway_chat::abort_send_authority(
                        abort_rx.clone(),
                    )),
                ),
            )
            .await?;
            codex_route.route.api_key = Some(jwt);
            Some(auth)
        }
    } else {
        None
    };

    // BYOK 桌面回合的付费身份发送闸:每次外发复核账号 / 登录 / 环境 / 付费代际
    // 与实时到期状态(内置路径由 BuiltinChatAuthorization 复核同一 principal)。
    let paid_authority = if is_builtin_chat {
        None
    } else {
        Some(crate::native_gateway_chat::principal_send_authority(
            &app,
            Arc::clone(&principal),
        ))
    };

    let desktop_host = await_chat_preflight(
        &mut preflight_cancel,
        codex_runtime.desktop_host_for_login(&auth_state, &principal),
    )
    .await?;

    let workspace =
        if args.host_turn || args.inline_optimize_attempt_id.is_some() || args.read_only_report {
            None
        } else {
            args.chat_workspace.clone()
        };
    let selected_cwd = workspace
        .as_ref()
        .map(|project| crate::codex_projects::checked_project(state.coordination.as_ref(), project))
        .transpose()?;
    let _chat_start_guard = state.lock_desktop_chat_start(&args.conversation_id).await;
    if *abort_rx.borrow() {
        return Err("codex_runtime:interrupted".into());
    }
    // Codex 模式单飞忙态门禁：先于 source_event、situation_fingerprints、mirror_on_turn_start、
    // abort_flags、TurnLifecycleRegistry、ConversationStore 与 UserMessageCommitted 等一切副作用。
    ensure_codex_conversation_idle(&state, &channel, &args).await?;
    if let Some(expected) = args.resume_fingerprint.as_deref() {
        // 在协调事务接收用户输入前拒绝失效的卡片，宿主在实际提交时还会复核线程。
        let selected = await_chat_preflight(
            &mut preflight_cancel,
            crate::codex_projects::checked_chat_history(
                &state,
                &desktop_host,
                &args.chat_session_id,
                &codex_route,
                workspace.as_ref(),
            ),
        )
        .await?;
        if selected.history.conversation_id != args.conversation_id
            || selected.resume_fingerprint != expected
            || gateway.core.snapshot_revision() != codex_route.route_revision
            || gateway.live_endpoint().is_none()
        {
            return Err("codex_runtime:session_unavailable".into());
        }
    }
    let mut planning_source_trigger = None;
    let mut coordination_route_notice = None;
    let mut owner_queued = false;
    if let Some(source) = args.source_event.as_ref() {
        let Some(engine) = state.coordination.clone() else {
            return Err("coordination:coordination_unavailable".into());
        };
        match engine
            .find_duplicate(chat_source_command(&args, source))
            .await
        {
            Ok(Some(_)) => return Ok(CHAT_DUPLICATE_RESULT.into()),
            Ok(None) => {}
            Err(error) => return Err(format!("coordination:{}", error.code())),
        }
    }

    // Round-14 backend defense-in-depth: scrub + truncate user_text
    // at the IPC entry point so a direct `invoke("llm_chat", ...)`
    // (devtools, future extension, raw IPC) cannot leak secrets into
    // the conversation store, LLM context, or debug capture. The
    // frontend `runAgent` runs the same pipeline first and renders
    // the redaction badge / truncation notice; this backend pass
    // is the backstop. The 4-stage pipeline (policy → safety → exec
    // → scrub) on `run_shell` tool output is unrelated — this is
    // about the raw USER INPUT before it lands in the conversation
    // store as the user's message.
    //
    // Round-71 (2026-07-06, P0 — user-reported regression): hardcode
    // the user-input scrub level to `ScrubLevel::Strict` (Rust's
    // MOST aggressive tier, equivalent to the frontend "aggressive"
    // preset). Previously this was `frontend_name_or_default(args.
    // options.scrub_level.as_deref())`, which routed through the
    // user's persisted scrubLevel — but user-scrubLevel is a knob
    // for run_shell OUTPUT scrubbing (a different threat model),
    // not INPUT scrubbing. A user who picked "balanced" or "strict"
    // in Settings (or whose v18 hard-overwrite somehow didn't run)
    // would have their raw PII reach the conversation store on a
    // direct IPC call. Hardcoding `Strict` here matches the frontend
    // `runAgent` fix in the same round and closes the leak on both
    // surfaces. `args.options.scrub_level` is still consumed below
    // in step 4 for the run_shell output scrub level (that's where
    // the user's choice legitimately applies).
    let scrub_level = kaya_core::llm::scrub::ScrubLevel::Strict;
    let guarded =
        kaya_core::llm::user_input_guard::apply_user_input_guard(&args.user_text, scrub_level);
    if guarded.was_truncated {
        agent::_llm_trace(
            "llm_chat.user_input_truncated",
            &format!(
                "orig={} final={} redactions={}",
                guarded.original_bytes,
                guarded.final_bytes,
                guarded.redactions.len()
            ),
        );
    }
    if !guarded.redactions.is_empty() {
        agent::_llm_trace(
            "llm_chat.user_input_redacted",
            &format!(
                "{} categories: {:?}",
                guarded.redactions.len(),
                guarded
                    .redactions
                    .iter()
                    .map(|r| &r.category)
                    .collect::<Vec<_>>()
            ),
        );
    }
    use kaya_core::memory::scope::{CallerScope as Cs, ProjectRegistryAccess as Pra};
    let def_cwd = || desktop_chat_memory_cwd(&args, &state.run_shell_cwd);
    let p = desktop_host.uses_persistent_system_homes();
    let memory_cwd = p.then_some(selected_cwd).unwrap_or_else(def_cwd);
    let coordination = state.coordination.clone();
    let project_registry = coordination.as_ref().map(|c| c.projects().clone());
    let pr = project_registry.clone();
    let registry_access = Pra::from_option_strict(pr, "coordination_unavailable");
    let mc = memory_cwd.as_deref();
    let memory_caller = Some(Cs::from_cwd_with_access(mc, &registry_access));
    let handoff_scope = memory_caller.as_ref().and_then(|c| c.handoff_scope(mc));
    let (nr, ns) = (!args.read_only_report, args.resume_fingerprint.is_none());
    let fan = nr && (channel.will_mirror_turn().await || remote.has_live_spa().await);
    let pre_local_agy =
        agy_block(&state.agent_state_registry, args.options.locale).filter(|_| !fan);
    let lease = crate::supervision_tauri::lease_chat_context;
    let sc = (!args.host_turn && nr && ns).then(|| lease(app.clone(), &args.chat_session_id));
    let pre_scoped = sc.flatten();
    let live_tmp = ns && desktop_host.has_live_temporary_binding(&args.conversation_id);
    let (cid, hs) = (&args.conversation_id, handoff_scope.as_ref());
    let ord = args.turn_id.is_some() && ordinary_desktop_turn(&args);
    let pend = ord && codex_runtime.check_pending_handoff(cid, hs, false);
    let tmp = pre_scoped.is_some() || pre_local_agy.is_some() || live_tmp || pend;
    let nv = desktop_host.native_capabilities_enabled();
    #[cfg(test)]
    let nv = readonly_remote_test::native_override(&app, nv);
    let no_remote = codex_read_only_blocks_remote(&args, nv, memory_cwd.is_some(), tmp);
    let strip = kaya_core::chat_runtime::codex_native_guard::strip_remote_report_rows;
    let safe_user_text = strip(guarded.text, no_remote && args.read_only_report);
    let remote_bridge: Option<Arc<dyn kaya_core::remote::peer_agent_access::RemoteAgentBridge>> =
        match no_remote {
            true => None,
            #[cfg(test)]
            false => readonly_remote_test::bridge_or(&app, &remote).await,
            #[cfg(not(test))]
            false => remote.peer_bridge().await.map(|b| b as _),
        };
    check_remote_target_policy(args.agent_target.as_ref(), no_remote)?;
    let (_pinned_remote_target, remote_bridge) =
        validate_and_pin_remote_target(args.agent_target.as_ref(), remote_bridge)?;

    // /agents 绑定前缀(2026-09-15,远程访问 Phase 0-C 下沉):agent_target
    // 存在时把 kaya-core 生成的前缀拼到 scrub 后文本之前(前缀 +
    // "\n\n" + 正文,与下沉前 TS runAgent 的 outboundText 形状逐字节一致)。
    // 语义变化:此前前缀随 user_text 一起过上方 scrub;此后前缀在 scrub
    // 之后拼接 —— 前缀是机器生成的可信内容,scrub 对它只会误伤,且前缀
    // 不再占 32KiB 截断预算。入库消息与 UserMessageCommitted 事件都用
    // 最终文本(与下沉前一致)。
    let final_user_text = kaya_core::llm::agent_binding::apply_agent_target_prefix(
        &safe_user_text,
        args.agent_target.as_ref(),
        chrono::Utc::now().timestamp_millis(),
        args.options.locale,
    );

    // v2.4.0(态势注入,设计 §4.2;2026-09-24 分层上下文 v2,spec §3.4
    // 签名收敛):coding 模式、只读汇报或已绑定时,把协作/远端 agent
    // 态势块拼入共享文本；本机只读 AGY 态势仅作当回合桌面 LLM 临时前缀，
    // 绝不进入共享 ConversationStore、UserMessageCommitted 或外部镜像/SPA。
    let situation = inject_desktop_turn_situation(
        &state,
        &args.conversation_id,
        &args.queue_snapshot,
        &final_user_text,
        args.options.locale,
        coding_mode,
        args.coding_mode,
        args.read_only_report,
        args.agent_target.is_some(),
        remote_bridge.as_deref(),
        pre_local_agy,
    )
    .await;
    let desktop_only_local_agy_report = read_only_report_involves_local_agy(
        &args,
        &state.agent_state_registry,
        situation.ephemeral_local_agy_block.is_some(),
    );

    // 2.5 镜像绑定解析 + mirror_convs 登记(2026-08-23 review Fix #1):
    // 必须在下方 abort flag 注册**之前**。stop_inner 的跳过判据是
    // 「conv 在 mirror_convs 里 ⇒ 是桌面镜像 conv,不 abort」;若登记
    // 晚于 flag 注册,app 重启后(内存集合空、磁盘绑定 Keep)首个桌面
    // turn 会在 builtin prefetch 的网络往返窗口内暴露 —— 此时用户关
    // 渠道开关,stop_inner 读到 flag 却看不到登记,误 abort 桌面在途
    // turn。提前后不变量成立:flag 可见 ⇒ mirror_convs 必已含本 conv。
    //
    // 绑定解析不依赖 prefetch / append 的结果(mirror_on_turn_start
    // 只读 runtime / sessions / last_chat),提前无顺序问题;返回的
    // binding 存下,下方 emit UserMessageCommitted 前再装配 sink。
    // 代价(可接受):builtin prefetch 失败(auth 过期等)时绑定/迁移
    // 与通知可能已发生而本 turn 未跑 —— 绑定是 conv 级状态,下个成功
    // turn 走 Keep 分支,无功能损害。
    // 包含本机 AGY 的只读汇报仅桌面可见，不得触发 IM 绑定/镜像/消费通知。
    let mirror_binding = if desktop_only_local_agy_report {
        None
    } else {
        channel.mirror_on_turn_start(&args.conversation_id).await
    };

    // 3. Set up abort flag — BEFORE the builtin prefetch (2026-08-04 review
    //    #12):否则 prefetch 的网络往返(冷缓存 + 慢网,最长 10s)窗口内用户
    //    点 ⏹,`llm_abort` 找不到本 turn 的 flag → no-op → 刷新完成后 turn
    //    照常启动跑完(消耗额度 + conversation 持久化用户看不到的僵尸消息)。
    //    flag 提前注册后,窗口内 ⏹ → abort=true → prefetch 完成后下方检查
    //    早退,不跑 turn。
    //
    // If a previous chat for the same conversation_id is still running, signal
    // it to abort first. We then install a fresh sender and pass its Receiver
    // AND a clone of the sender-Arc to the chat loop; the chat loop's cleanup
    // uses `Arc::ptr_eq` to ensure it only removes the entry it owns (otherwise
    // a late cleanup from a stale chat would tear down the new chat's flag).
    if *abort_rx.borrow() {
        return Err("codex_runtime:interrupted".into());
    }
    let lifecycle_lease =
        Arc::new(register_desktop_turn_slot(&state, &channel, &args, true, &my_sender).await?);
    let startup_abort_guard = kaya_core::llm::agent::AbortFlagGuard::new(
        state.abort_flags.clone(),
        args.conversation_id.clone(),
        my_sender.clone(),
    );

    if let Some(source) = args.source_event.as_ref() {
        let Some(engine) = state.coordination.clone() else {
            remove_abort_flag(&state, &args.conversation_id, &my_sender).await;
            return Err("coordination:coordination_unavailable".into());
        };
        let authority = engine.scheduling_authority().await;
        // 仅明确Continue的本机用户输入进入内存；容量/正文失败发生在Source提交前。
        let staged_owner_input = if !args.host_turn
            && args.images.is_empty()
            && authority.as_ref().is_ok_and(|value| {
                value.authority == kaya_core::coordination::model::SchedulingAuthority::Coordination
            }) {
            if let Some(context) = &args.coordination_context {
                match engine.work_item(&context.work_item_id).await {
                    Ok(Some(item))
                        if item.owner_device_id == engine.device_id()
                            && item.revision == context.expected_work_revision =>
                    {
                        let staged =
                            kaya_core::coordination::owner_input::OwnerContinuationPayload::encode(
                                &item,
                                context,
                                &safe_user_text,
                            )
                            .and_then(|body| state.owner_inputs.stage(body));
                        match staged {
                            Ok(input) => Some(input),
                            Err(code) => {
                                remove_abort_flag(&state, &args.conversation_id, &my_sender).await;
                                return Err(format!("coordination:{code}"));
                            }
                        }
                    }
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };
        let admission = if authority.as_ref().is_ok_and(|value| {
            value.authority == kaya_core::coordination::model::SchedulingAuthority::Coordination
        }) {
            engine.route_owner_admission(kaya_core::coordination::work_store::store_router::RouterAdmissionCommand {
                event: chat_source_command(&args, source), owner_device_id: engine.device_id().to_owned(),
                context: args.coordination_context.clone(), payload_bytes: safe_user_text.len(), owner_input: staged_owner_input.clone(),
            }, &state.agent_state_registry).await.map(|value| {
                use kaya_core::coordination::router::RouterRoute;
                if let Some(input) = &staged_owner_input {
                    if value.continuation.as_ref().is_none_or(|queued| kaya_core::coordination::owner_input::parse_owner_input_ref(&queued.effect.payload_ref).is_none_or(|(_,reference)| reference != *input)) {
                        // duplicate只能清掉本次随机引用，不能删除原receipt的待投递正文。
                        state.owner_inputs.remove(&input.payload_ref());
                    }
                }
                if value.continuation.is_some() && !value.event.duplicate {
                    owner_queued = true;
                    crate::coordination_scheduler_tauri::request_tick(app.clone());
                }
                coordination_route_notice = match &value.route {
                    RouterRoute::Owner(id) => Some(if let Some(queued) = &value.continuation {
                        format!("[coordination: owner work_item_id={id}; continuation effect_id={} is queued within the original approved scope (mode={:?}). Delivery is not yet confirmed; do not forward it again or use terminal_write. Scope validation is structural, not a semantic assessment of the instruction.]", queued.effect.effect_id, queued.mode)
                    } else {
                        format!("[coordination: owner work_item_id={id}; request attributed, but NO input was queued or delivered. restored_work_revision={}; original execution is unavailable for continuation (unknown, ended, unsupported execution, or no text input). Preserve existing occupancy; explain that execution has not resumed. Do not use terminal_write or dispatch the old goal as a substitute.]", value.resumed)
                    }),
                    RouterRoute::Handback(reason) => Some(if reason == "owner_new_execution_required" { format!("[coordination: handback={reason}; the original exact execution target is absent or no longer alive. The old WorkItem was not reopened. Propose a new plan with an explicit current target and obtain local approval; do not late-bind the old pane or replay the old goal.]") } else { format!("[coordination: handback={reason}; do not attach this request to the old WorkItem or revive it; clarify scope or propose a new plan]") }),
                    _ => None,
                };
                value.event
            })
        } else {
            match authority {
                Ok(_) => {
                    engine
                        .consume_event(chat_source_command(&args, source))
                        .await
                }
                Err(error) => Err(error),
            }
        };
        match admission {
            Ok(receipt) if receipt.duplicate => {
                remove_abort_flag(&state, &args.conversation_id, &my_sender).await;
                return Ok(CHAT_DUPLICATE_RESULT.into());
            }
            Ok(receipt) => {
                if !args.host_turn {
                    planning_source_trigger = Some(receipt.trigger.trigger_id);
                }
            }
            Err(error) => {
                if let Some(input) = &staged_owner_input {
                    state.owner_inputs.remove(&input.payload_ref());
                }
                remove_abort_flag(&state, &args.conversation_id, &my_sender).await;
                return Err(format!("coordination:{}", error.code()));
            }
        }
    } else {
        agent::_llm_trace(
            "coordination.source_event_unavailable",
            &args.conversation_id,
        );
    }

    let shared_user_text = if let Some(notice) = coordination_route_notice {
        format!("{notice}\n{}", situation.shared_user_text)
    } else {
        situation.shared_user_text
    };
    let run_shell_cwd = state.run_shell_cwd.clone();
    let turn_scope_id = lifecycle_lease.identity().runtime_turn_id.clone();
    let turn_write_scope = memory_caller
        .as_ref()
        .map(|c| c.to_write_scope())
        .unwrap_or(kaya_core::memory::types::MemoryScope::Unbound);
    let base_conversations = if desktop_only_local_agy_report {
        kaya_core::llm::conversation::ConversationStore::new()
    } else {
        state.conversations.clone()
    };
    base_conversations
        .bind_turn_memory_scope(
            &args.conversation_id,
            Some(&turn_scope_id),
            turn_write_scope.clone(),
        )
        .await;
    if !desktop_only_local_agy_report {
        if let Some(ref caller) = memory_caller {
            desktop_host.bind_conversation_memory_scope(&args.conversation_id, &caller.scope_key());
        }
    }

    let conversations = base_conversations.for_codex_chat(&[
        "codex-desktop",
        &codex_route.provider_id,
        &codex_route.model_id,
        &codex_route.route.base_url,
        if codex_route.is_limited_adapter {
            "responses-to-chat"
        } else {
            "responses"
        },
    ]);
    validate_codex_image_echo(&shared_user_text, &args.images)?;
    let user_message = desktop_user_message(
        &args,
        &shared_user_text,
        &safe_user_text,
        lifecycle_lease.identity(),
    );
    let display_text = handoff_scope
        .as_ref()
        .and_then(|_| handoff_user_projection(&args, &safe_user_text));
    let pending_handoff = if no_remote || !nv {
        claim_desktop_handoff(&codex_runtime, &args, hs, &abort_rx)
    } else {
        let _ = ord && codex_runtime.check_pending_handoff(cid, hs, true);
        None
    };
    // UserMessageCommitted 与后续事件走同一个带身份的 fanout。
    let ui_sink: Arc<dyn LlmEventSink> = Arc::new(TauriLlmEventSink::new(app.clone()));
    let mut sinks: Vec<Arc<dyn LlmEventSink>> = vec![ui_sink];
    let mut pending_mirror = None;
    if let Some(binding) = mirror_binding {
        if args.host_turn {
            // host 仍按可见内容惰性建卡，只有已装配的镜像才消费同一事件的延迟通知。
            if let Some(mirror) = build_mirror_sink(&channel, &binding, true).await {
                sinks.push(mirror);
                if let Some(notice) = &args.interaction_notice {
                    channel
                        .consume_pending_notify(&notice.tab_id, &notice.kind)
                        .await;
                }
            }
        } else {
            let slot = Arc::new(CommittedMirrorSink::default());
            sinks.push(slot.clone());
            pending_mirror = Some((slot, channel.inner().clone(), binding));
        }
    }
    // 远程访问 1-D(2026-09-15,设计 §4.3):远程运行时在线时本 turn
    // 的原始 LlmEvent 经共享 GenerationRegistry 晋级代次后同步喂
    // SPA —— 与 IM mirror sink 并列(对齐 build_mirror_sink 先例,
    // 「多端同看一个 turn」是加 sink,不是改 loop)。零成本路径:
    // 未启用时 build_turn_sink 仅一次锁读返回 None,sinks 保持
    // [ui_sink],行为与接线前逐字节一致(remote_tauri 有测试锁死)。
    // 包含本机 AGY 的只读汇报仅桌面可见，不得装配 SPA sink。
    if !desktop_only_local_agy_report {
        if let Some(remote_sink) = remote.build_turn_sink(&args.conversation_id).await {
            sinks.push(remote_sink);
        }
    }
    // 预留的镜像也按外扇处理，提交时即使目标失效也不放宽本机 AGY 隔离。
    let externally_fanned = sinks.len() > 1;
    let allow_local_agy = if args.read_only_report {
        // 只有切入独立 ConversationStore 且不向外转发的汇报才允许读取本机 AGY。
        desktop_only_local_agy_report
    } else {
        // 仅在起跑时确认存在本机 AGY 才选用隔离线程。中途新出现的实例留到下一轮。
        !externally_fanned && situation.ephemeral_local_agy_block.is_some()
    };
    let ephemeral_local_agy_block = allow_local_agy
        .then_some(situation.ephemeral_local_agy_block)
        .flatten();
    let model_user_text =
        compose_ephemeral_user_text(ephemeral_local_agy_block.as_deref(), &shared_user_text);
    if ephemeral_local_agy_block.is_some() {
        validate_codex_image_echo(&model_user_text, &args.images)?;
    }
    let sink: Arc<dyn LlmEventSink> = if sinks.len() == 1 {
        sinks.pop().expect("ui_sink 恒在")
    } else {
        Arc::new(kaya_core::llm::fanout_sink::FanoutSink::new(sinks))
    };
    let sink = lifecycle_lease.sink(sink);
    let sink: Arc<dyn LlmEventSink> =
        Arc::new(kaya_core::llm::events::IdentifiedLlmEventSink::new(
            sink,
            args.turn_id.clone(),
            Some("desktop"),
            args.inline_optimize_attempt_id.clone(),
        ));
    let codex_handoff = pending_handoff
        .as_ref()
        .map(|(entry, _)| (entry.summary.text.clone(), entry.erasure_epoch));
    let sink: Arc<dyn LlmEventSink> = match (pending_handoff, args.turn_id.clone()) {
        (Some((entry, pending)), Some(turn_id)) => Arc::new(DesktopHandoffSink {
            inner: sink,
            app: app.clone(),
            conversation_id: args.conversation_id.clone(),
            turn_id,
            handoff_id: entry.id,
            pending,
        }),
        _ => sink,
    };
    let user_msg_id = user_message.id.clone();
    let reply_language_user = user_message.clone();
    let (submission_tx, submission_rx) = tokio::sync::oneshot::channel();
    let user_commit = {
        let conversations = conversations.clone();
        let lifecycle_lease = lifecycle_lease.clone();
        let sink = sink.clone();
        let abort_rx = abort_rx.clone();
        let conversation_id = args.conversation_id.clone();
        let scope = turn_write_scope.clone();
        let scope_id = turn_scope_id.clone();
        let displayed_content = args
            .host_turn
            .then(|| {
                args.display_content
                    .as_ref()
                    .map(|text| text.chars().take(300).collect::<String>())
            })
            .flatten();
        let host_turn = args.host_turn;
        let project_scope = handoff_scope
            .filter(|scope| matches!(scope, kaya_core::memory::types::MemoryScope::Project(_)));
        let registry_access = registry_access.clone();
        let memory_cwd = memory_cwd.clone();
        let safe_user_text = safe_user_text.clone();
        let workspace_engine = state.coordination.clone();
        let committed = LlmEvent::UserMessageCommitted {
            conversation_id: conversation_id.clone(),
            message_id: user_message.id.clone(),
            content: shared_user_text,
            display_content: displayed_content.clone(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: user_message.created_at,
        };
        let owner = conversations.clone();
        let owner_conversation = conversation_id.clone();
        let owner_turn = scope_id.clone();
        let validate_app = app.clone();
        let validate_principal = Arc::clone(&principal);
        let validate = async move {
            // 失权即停止:用户消息提交前复核付费身份 —— 入口通过后、等待期间
            // 失权的回合不再提交用户消息,也不进入 turn/start。
            if !validate_principal.with_current(
                &tauri::Manager::state::<crate::auth_tauri::AuthState>(&validate_app),
                &mut || {},
            ) {
                return Err(kaya_core::chat_runtime::RuntimeError::Interrupted);
            }
            if !owner
                .is_active_scope_turn(&owner_conversation, &owner_turn)
                .await
            {
                return Err(kaya_core::chat_runtime::RuntimeError::Interrupted);
            }
            if let Some(expected) = workspace.as_ref() {
                crate::codex_projects::checked_project(workspace_engine.as_ref(), expected)
                    .map_err(|_| kaya_core::chat_runtime::RuntimeError::RouteRevoked)?;
                if project_scope.is_none() {
                    return Err(kaya_core::chat_runtime::RuntimeError::RouteRevoked);
                }
            }
            if let Some(expected) = project_scope {
                let current = kaya_core::memory::scope::CallerScope::from_cwd_with_access(
                    memory_cwd.as_deref(),
                    &registry_access,
                )
                .handoff_scope(memory_cwd.as_deref());
                if current.as_ref() != Some(&expected) {
                    return Err(kaya_core::chat_runtime::RuntimeError::RouteRevoked);
                }
            }
            Ok(())
        };
        let commit = async move {
            let appended = conversations
                .append_messages_with_scope_for_turn(
                    &conversation_id,
                    vec![(user_message, display_text)],
                    scope,
                    Some(&scope_id),
                    || {
                        let guard = abort_rx.borrow();
                        // turn/start 已发出。停止只阻止旧 lease 重夺显示权，不撤销原回合消息。
                        if !*guard {
                            lifecycle_lease.activate();
                        }
                        lifecycle_lease.set_user_projection(
                            safe_user_text,
                            displayed_content,
                            host_turn,
                        );
                        Some(guard)
                    },
                )
                .await;
            if !appended {
                // 在途时会话已换代，不写入新会话，也不把已发出的输入作为未提交交回重试。
                let _ = submission_tx.send(());
                return Err(kaya_core::chat_runtime::RuntimeError::Interrupted);
            }
            // App Server 启动失败或 turn/start 明确拒绝时不会到这里。只在原回合
            // 成功写入后复核原渠道实例与收件人，先接通镜像再扇出本次回显。
            if let Some((slot, channel, binding)) = pending_mirror {
                if let Some(mirror) = build_mirror_sink(&channel, &binding, false).await {
                    let _ = slot.0.set(mirror);
                }
            }
            emit_through(sink.as_ref(), committed);
            let _ = submission_tx.send(());
            Ok(())
        };
        Some(kaya_core::chat_runtime::codex_host::CodexUserCommit {
            validate: Box::pin(validate),
            commit: Box::pin(commit),
        })
    };

    // 4. 记录当前配置，并固定本回合工具的独立脱敏档位。
    //    Per round-54 (2026-06-25, privacy-first), the default is now
    //    "aggressive" (= Rust `ScrubLevel::Strict`, the MOST-redacting enum
    //    variant) when the frontend omits the field, instead of the old
    //    "balanced" (= `ScrubLevel::Balanced`) baseline.
    //
    // The frontend ships "strict" | "balanced" | "aggressive"; the Rust enum
    // is `Minimal` | `Balanced` | `Strict` and the naming is **inverted**.
    // The mapping + default are centralized in `ScrubLevel::frontend_name_or_default`
    // (see scrub.rs) so this site doesn't re-derive either the inversion or
    // the default. Round-7 (2026-06-23) introduced the single source of
    // truth; round-54 (2026-06-25) flipped the default value to
    // "aggressive". Spec:
    // docs/superpowers/specs/2026-06-25-scrub-default-aggressive-design.md
    // §12 (Round-54-followup drift fix — the §4.4 "CLI 端:无代码改动"
    // assertion was wrong for this CLI-display path; the only pre-round-54
    // site that needed updating alongside the Rust constant flip).
    let scrub = prepare_turn_tool_scrub(
        &state.scrub_level,
        args.options.scrub_level.as_deref(),
        args.read_only_report,
    )
    .await;

    // 5. 共享回合历史、配置快照与工具输入装配。
    let mut messages = conversations.messages(&args.conversation_id).await;
    messages.push(reply_language_user);
    let conversation_id = args.conversation_id.clone();
    let thinking = args.options.thinking_enabled;
    let abort_flags = state.abort_flags.clone();
    let search_cfg = state.search_config.read().clone();
    let http = state.tavily_http();
    let trusted_root = state.trusted_root.clone();
    let run_shell_shell = state.run_shell_shell.clone();
    let run_shell_timeout_secs = state.run_shell_timeout_secs;
    let run_shell_output_cap_bytes = state.run_shell_output_cap_bytes;
    let env_snapshot = state.env_snapshot.clone();
    let policy_context = state.policy_context.clone();
    let terminal_history = state.terminal_history.clone();
    let terminal_writers = state.terminal_writers.clone();
    let control_grants = state.control_grants.clone();
    let config_edit_grants = state.config_edit_grants.clone();
    let agent_state_registry = state.agent_state_registry.clone();
    let write_dedup = state.write_dedup.clone();
    let app_for_agent_manage = app.clone();
    let task_snapshot = args.tasks.clone();
    let schedule_snapshot = args.schedules.clone();
    let queue_snapshot = args.queue_snapshot.clone();
    let queue_item_ids = args.queue_item_ids.clone();
    // 任务清单快照同步给 channel 侧共享(Task 3):IM turn 的 task_list 与桌面读同一份。
    if let Ok(mut guard) = channel.inner_shared_tasks().write() {
        *guard = args.tasks.clone();
    } else {
        eprintln!("[llm_chat] channel shared_tasks lock poisoned, task snapshot not synced");
    }
    let tool_inputs = DesktopTurnToolInputs {
        slim_turn: false,
        coding_mode,
        read_only_report: args.read_only_report,
        allow_local_agy,
        run_shell_cwd: run_shell_cwd.clone(),
        run_shell_shell,
        run_shell_timeout_secs,
        run_shell_output_cap_bytes,
        env_snapshot,
        policy_context,
        scrub,
        terminal_history,
        terminal_writers,
        control_grants,
        config_edit_grants,
        agent_state_registry,
        coordination,
        remote_bridge,
        write_dedup,
        task_snapshot,
        schedule_snapshot,
        queue_snapshot,
        queue_item_ids,
        planning_source_trigger,
        conversation_id: conversation_id.clone(),
        turn_id: args.turn_id.clone(),
        inline_optimize_attempt_id: args.inline_optimize_attempt_id.clone(),
        sink: sink.clone(),
        search_cfg,
        http,
        agent_action_starter: R::chat_action_starter(app_for_agent_manage),
    };

    // 明确拒绝返回命令错误，已受理或已发出但结果不明的回合经事件结束。
    let domain_key = compute_codex_domain_key(memory_cwd.as_deref(), &run_shell_cwd);
    let images: Vec<ImageAttachment> = args
        .images
        .iter()
        .map(|i| ImageAttachment {
            mime: i.mime.clone(),
            data_base64: i.data_base64.clone(),
        })
        .collect();
    agent::_llm_trace(
                "llm_chat.codex_entry",
                &format!(
                    "conv_id={} provider_id={} model={} wire_model={} route_rev={} limited_adapter={} read_only_report={} thinking={}",
                    conversation_id,
                    codex_route.provider_id,
                    codex_route.model_id,
                    codex_route.wire_model,
                    codex_route.route_revision,
                    codex_route.is_limited_adapter,
                    args.read_only_report,
                    thinking,
                ),
            );
    let executor: Arc<dyn CodexTurnExecutor> = Arc::new(DesktopCodexExecutor {
        host: desktop_host.clone(),
        pre_scoped: parking_lot::Mutex::new(pre_scoped),
    });
    #[cfg(test)]
    let executor = tauri::Manager::try_state::<DesktopCodexTestDispatch>(&app)
        .map_or(executor, |fixture| fixture.executor.clone());
    let pfx = (!nr).then(|| model_user_text.strip_suffix(&safe_user_text));
    let sp = pfx.flatten().filter(|s| !s.is_empty()).map(str::to_owned);
    let final_user_text = sp.as_ref().map_or(model_user_text, |_| safe_user_text);
    let codex_inputs = CodexDesktopTurnInputs {
        executor,
        lifecycle_lease,
        user_commit,
        abort_flags,
        my_sender,
        abort_rx,
        conversations,
        conversation_id,
        resume_fingerprint: args.resume_fingerprint,
        domain_key,
        final_user_text,
        situation_prefix: sp,
        images,
        handoff_summary: codex_handoff,
        codex_route,
        builtin_auth,
        paid_authority,
        thinking_enabled: thinking,
        read_only_report: args.read_only_report,
        host_turn: args.host_turn,
        must_reply: args.must_reply,
        locale: args.options.locale,
        trusted_root,
        memory_cwd,
        memory_caller: memory_caller.clone(),
        project_registry: project_registry.clone(),
        codex_host: Some(desktop_host.clone()),
        messages_for_reply_language: messages,
        tool_inputs,
        native_options,
        caller_window_label,
        sink,
        app_log_dir: kaya_core::app_log::io::app_log_dir(),
    };
    let task = tokio::spawn(async move {
        let _startup_abort_guard = startup_abort_guard;
        execute_codex_desktop_turn(codex_inputs).await
    });
    finish_chat_submission(user_msg_id, owner_queued, submission_rx, task).await
}

async fn finish_chat_submission(
    user_msg_id: String,
    owner_queued: bool,
    submission_rx: tokio::sync::oneshot::Receiver<()>,
    task: tokio::task::JoinHandle<Result<(), kaya_core::chat_runtime::RuntimeError>>,
) -> Result<String, String> {
    if submission_rx.await.is_err() {
        let error = match task.await {
            Ok(Err(error)) => error,
            _ => kaya_core::chat_runtime::RuntimeError::InternalError,
        };
        // 工作项输入已由 SQLite 事务接收，Codex 未启动不能让前端把它当作未发送草稿。
        if owner_queued {
            return Ok("coordination:queued_without_chat".into());
        }
        return Err(format!("codex_runtime:{}", error.code()));
    }
    Ok(user_msg_id)
}

pub(crate) fn read_memory_authority_epoch(
    memory_root: &std::path::Path,
    scope_key: &str,
) -> Option<u64> {
    kaya_core::memory::lease::ScopeAuthorityStore::read_existing(memory_root, scope_key)
        .ok()
        .map(|state| state.map_or(0, |st| st.thread_invalidation_epoch))
}

async fn build_current_codex_instructions(
    host: Option<&kaya_core::chat_runtime::codex_host::CodexRuntimeHost>,
    conversation_id: &str,
    locale: Locale,
    trusted_root: &str,
    tool_names: &[&str],
    memory_cwd: Option<&str>,
    registry: &kaya_core::memory::scope::ProjectRegistryAccess,
    memory_caller: Option<&kaya_core::memory::scope::CallerScope>,
) -> (
    CodexInstructions,
    kaya_core::chat_runtime::codex_host::CodexMemoryThread,
) {
    use kaya_core::chat_runtime::codex_host::CodexMemoryThread;
    use kaya_core::memory::scope::{CallerScope, ProjectHandoffPermit, ProjectRegistryAccess};
    use kaya_core::memory::types::MemoryScope;
    let instructions = assemble_codex_instructions(locale, trusted_root, tool_names);
    let Some(host) = host else {
        return (instructions, CodexMemoryThread::Untracked);
    };
    let Some(root) = host.desktop_memory_root() else {
        return (instructions, CodexMemoryThread::Ephemeral);
    };
    let project = match memory_caller {
        Some(CallerScope::Project(path)) => match registry {
            ProjectRegistryAccess::Enforced(registry) => ProjectHandoffPermit::capture(
                registry,
                memory_cwd.unwrap_or(path),
                &MemoryScope::Project(path.clone()),
            )
            .map(Some),
            _ => None,
        },
        Some(CallerScope::Unbound) if memory_cwd.is_none() => Some(None),
        _ => None,
    };
    // 只将项目身份和擦除代际绑定到回合。记忆内容由 App Server 管理。
    let snapshot = || {
        let caller = memory_caller?;
        let epochs = [
            kaya_core::memory::scope::GLOBAL_SCOPE_KEY.to_owned(),
            caller.scope_key(),
        ]
        .into_iter()
        .map(|key| Some((key.clone(), Some(read_memory_authority_epoch(root, &key)?))))
        .collect::<Option<Vec<_>>>()?;
        Some(epochs)
    };
    let Some(epochs) = snapshot() else {
        return (instructions, CodexMemoryThread::Ephemeral);
    };
    for (key, epoch) in &epochs {
        host.observe_memory_authority_epoch(key, *epoch).await;
    }
    let proof = host
        .memory_thread_proof(conversation_id, &epochs)
        .and_then(|p| match project? {
            Some(permit) => p.bind_system_project(permit),
            None => Some(p),
        });
    let memory_thread = match proof {
        Some(p) if snapshot() == Some(epochs) => CodexMemoryThread::Verified(p),
        _ => CodexMemoryThread::Ephemeral,
    };
    (instructions, memory_thread)
}

/// 从 `LLMState::abort_flags` 移除**本 turn** 的 entry(Arc::ptr_eq 校验,
/// 防误删并发注册的新 turn)。run_chat_loop 的 `AbortFlagGuard` 只在 loop
/// 真正跑起来时清理 —— llm_chat 在 prefetch 失败 / prefetch 窗口内 ⏹ 的
/// 早退路径没有 loop,必须手动清,否则 map 里留一个永远无人消费的死
/// sender(下次同 conv 的 llm_chat 会先 send(true) 给它,无害但泄漏)。
/// 2026-08-04 review #12。
async fn remove_abort_flag(
    state: &LLMState,
    conversation_id: &str,
    sender: &Arc<watch::Sender<bool>>,
) {
    let mut flags = state.abort_flags.lock().await;
    if flags
        .get(conversation_id)
        .is_some_and(|s| Arc::ptr_eq(s, sender))
    {
        flags.remove(conversation_id);
    }
}

/// v2.1.10 review 修复(M-cap-1):run_chat_loop panic 的统一兜底。
///
/// 由 `llm_chat` spawn 块的 `catch_unwind` 在 panic 时调用,做三件事:
///
/// 1. 冲掉 emitter 里残留的 delta 并停掉 50ms batch loop —— 正常退出路径
///    由 run_chat_loop 的 `flush_emitter_and_emit_finish` 做这两步,panic
///    跳过了它,不停的话 batch ticker 会每 50ms 空转到进程退出(task 泄漏)。
/// 2. app_log 落一行 error(tag "llm")—— 只记 conversation_id 与事件名,
///    不带 panic payload(可能含路径 / 内部状态;panic 横幅 tokio 默认 hook
///    已打到 stderr,这里不重复也不外泄)。
/// 3. 经 sink 补发 `chat_finished`(finish_reason="error" + 通用内部错误
///    文案)—— 前端 `llmEventListener` 收到任何 `chat_finished` 都会
///    `setLLMStreaming(false)` + `markPendingToolCallsStopped`,error 形态
///    走既有 provider 错误 banner 分支,无需前端改动。
///
/// `app_log_dir` 显式传参(生产 = `app_log_dir()`,测试 = tempdir),
/// 与 kaya-core app_log 的 `append_line_in` 注入模式一致,避免测试写真实
/// `~/.kaya`。
async fn emit_panic_chat_finished(
    sink: Arc<dyn LlmEventSink>,
    conversation_id: String,
    app_log_dir: std::path::PathBuf,
) {
    let _ = kaya_core::app_log::io::append_line_in(
        &app_log_dir,
        "llm",
        "error",
        serde_json::json!({
            "event": "chat_loop_panic",
            "conversation_id": conversation_id,
        }),
    )
    .await;
    emit_through(
        sink.as_ref(),
        LlmEvent::ChatFinished {
            conversation_id,
            finish_reason: "error".to_string(),
            // 通用文案,不含 panic payload 细节。
            error: Some("内部错误:本轮对话意外中断(已记录日志),请重试".to_string()),
            warnings: None,
            // 身份由调用点的 IdentifiedLlmEventSink 补齐(panic 路径与
            // 正常路径共用同一个已装饰 sink,见 llm_chat 的 fanout 包装)。
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: chrono::Utc::now().timestamp_millis(),
        },
    );
}

async fn codex_turn_panic_fallback(
    sink: Arc<dyn LlmEventSink>,
    conversation_id: String,
    app_log_dir: std::path::PathBuf,
) {
    emit_panic_chat_finished(sink, conversation_id, app_log_dir).await;
}

#[cfg(test)]
async fn chat_loop_panic_fallback(
    sink: Arc<dyn LlmEventSink>,
    emitter: LlmEventEmitter,
    batch_handle: Arc<watch::Sender<bool>>,
    conversation_id: String,
    app_log_dir: std::path::PathBuf,
) {
    // 顺序与 flush_emitter_and_emit_finish 一致:先同步 drain 残留 delta,
    // 再停 batch loop,最后发 chat_finished(防止 finish 之后还有迟到的
    // delta 打到已关闭的消息上 —— round-10 修过的同类顺序问题)。
    drain_and_emit(sink.as_ref(), &emitter, &conversation_id).await;
    let _ = batch_handle.send_replace(true);
    emit_panic_chat_finished(sink, conversation_id, app_log_dir).await;
}

// ─── Debug capture: 请求侧写盘 helper ──────────────────────────────────────
//
// 把 LLM 实际看到的「输入快照」写到 debug 目录,跟前端
// `DebugRequestData` 同构(2026-06-17 round-3 把 debug 写盘从前端搬到
// Rust 时定下的形状)。history 过滤掉 system + tool,跟 audit eval
// 看的视角一致 —— 评估重放时只想看 LLM 实际响应的 user/assistant 对话。
//
// 返回写入的 turn_index —— 调用方要存到 `LLMState::debug_turn_indexes`
// (按 conversation_id key),让 response 侧的 Drop guard 在 `tokio::spawn`
// 异步写盘时能精确取到这次 turn 的编号,避免在 `last_turn_index_in`
// 扫目录的瞬间被同一 conversation 的下一次 request 把 turn_index 推进,
// 然后误写到新 turn 的文件上覆盖 request 侧刚写的 payload。
// 8 args is one over clippy's default of 7; the alternative is a
// DebugRequestInput struct for 8 fields, which is more boilerplate
// than it's worth for an internal helper that's called from exactly
// one site.
#[allow(clippy::too_many_arguments)]
async fn write_debug_request(
    chat_session_id: &str,
    model: &str,
    base_url: &str,
    thinking_enabled: bool,
    reasoning_model: Option<&str>,
    tool_defs: &[ToolDefinition],
    history: &[Message],
    trusted_root: &str,
    locale: Locale,
) -> Result<u64, String> {
    let turn_index = debug_io::next_turn_index_in(&debug_io::debug_base_dir(), chat_session_id);
    let now = chrono::Utc::now().timestamp_millis();

    // systemPromptFingerprint —— 跟前端 audit.ts 同结构(v5 / 字节数 / 短 hash /
    // hasTerminalBlock)。systemPrompt 本身是 debug 的"完整 systemPrompt 文本"
    // 字段,跟 fingerprint 并存(debug 是 prompt 工程的工具,要看全文)。
    // trusted_root 在 prompt 文本里出现,debug 写盘要让两处保持一致:
    // 一个跑出来的 system prompt 跟 llm 实际看到的必须完全相同 —— 见
    // system_prompt.rs。
    //
    // Round-60 (2026-06-29): derive the available tool names from
    // `tool_defs` (the same source `run_chat_loop` reads) and pass
    // them in so the Tavily section appears in the debug capture
    // exactly when the LLM actually sees it. Without this the debug
    // snapshot would diverge from runtime and SettingsDebug.tsx would
    // show a Tavily section the model never received.
    let tool_names: Vec<&str> = tool_defs.iter().map(|t| t.name.as_str()).collect();
    // Locale-aware system prompt: 前端 ChatOptions.locale 决定走 zh 还是 en 版本。
    // 兜底 Locale::default() = ZhCn 跟 chat_args_locale_default tripwire 一致。
    let sys_prompt =
        kaya_core::llm::system_prompt::load_system_prompt(locale, trusted_root, &tool_names);
    let sys_prompt_bytes = sys_prompt.len();
    // djb2 hash(32-bit)—— 跟前端 audit.ts::computeSystemPromptFingerprint 同步。
    let mut hash: u32 = 5381;
    for b in sys_prompt.bytes() {
        hash = hash.wrapping_mul(33).wrapping_add(b as u32);
    }
    let hash_short = format!("{:08x}", hash);

    // history 过滤 + 只保留 user/assistant 的 content(把整个 Message 全量
    // 序列化进去会带 reasoning / tool_calls / id / createdAt,前者
    // 已经在 audit 里有专存,后者是会话内部 ID,debug 看 LLM 实际看到什么
    // 不需要这些)。2026-10-02(Task 2)抽成 filter_debug_history 供
    // tripwire 测试直调:图片(Message.images)永不进 dump。
    let history_filtered: Vec<Value> = filter_debug_history(history);

    // tools schema —— `ToolDefinition` 已经是 {name, description, parameters}
    // 形状,直接 to_value 序列化。parameters 是 JSON Schema,跟前端
    // `extractToolsSchema` 的输出同构(同源不同端)。
    let tools_schema: Vec<Value> = tool_defs
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters,
            })
        })
        .collect();

    // modelProvider 推断 —— kaya_core::llm::agent 的单一实现
    // `infer_provider_from_base_url`(与 debug response 侧共用,防两份
    // 拷贝漂移),粗分类,debug UI 不需要严格匹配。
    let model_provider = agent::infer_provider_from_base_url(base_url);

    let payload = serde_json::json!({
        "schemaVersion": 1,
        "turnIndex": turn_index,
        "capturedAt": now,
        "request": {
            "modelIdRequested": model,
            "modelProvider": model_provider,
            "thinkingEnabled": thinking_enabled,
            "reasoningModelRequested": reasoning_model,
            "systemPrompt": sys_prompt,
            "systemPromptFingerprint": {
                "version": "v5",
                "lengthBytes": sys_prompt_bytes,
                "hashShort": hash_short,
                "hasTerminalBlock": sys_prompt.contains("<terminal_recent>"),
            },
            "toolsSchema": tools_schema,
            "history": history_filtered,
        },
        "response": null,
    });

    debug_io::write_turn_to_dir(
        debug_io::debug_base_dir().as_path(),
        chat_session_id.to_string(),
        turn_index,
        payload,
        false,
    )
    .await?;
    Ok(turn_index)
}

/// debug capture 的 history 过滤(2026-10-02 Task 2 从 write_debug_request
/// 抽出,行为逐字节不变):只保留 user/assistant 的 role+content ——
/// reasoning / tool_calls / id / created_at 已在 audit 里有专存或属会话
/// 内部状态;**图片(Message.images)永不进 debug dump**(与
/// `#[serde(skip)]` 不落盘契约同向,`debug_history_filter_never_serializes_images`
/// tripwire 锁死)。
fn filter_debug_history(history: &[Message]) -> Vec<Value> {
    history
        .iter()
        .filter(|m| {
            matches!(
                m.role,
                kaya_core::llm::types::Role::User | kaya_core::llm::types::Role::Assistant
            )
        })
        .map(|m| {
            serde_json::json!({
                "role": match m.role {
                    kaya_core::llm::types::Role::User => "user",
                    kaya_core::llm::types::Role::Assistant => "assistant",
                    _ => unreachable!("filtered above"),
                },
                "content": m.content,
            })
        })
        .collect()
}

// ─── llm_abort ───────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct AbortArgs {
    pub conversation_id: String,
    #[serde(default)]
    pub turn_id: Option<String>,
}

#[cfg(test)]
thread_local! {
    static AFTER_EXACT_CANCEL_PUBLISH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const {
        std::cell::RefCell::new(None)
    };
}

#[tauri::command]
pub async fn llm_abort(
    state: State<'_, LLMState>,
    codex_runtime: State<'_, crate::codex_runtime_tauri::CodexRuntimeState>,
    args: AbortArgs,
) -> Result<(), String> {
    if let Some(turn_id) = args.turn_id.as_deref() {
        // 精确取消使用回合自身的 watch；线程中断也由该回合直接发出。
        codex_runtime.cancel_claimed_handoff(
            &state.desktop_chat_cancellations,
            &args.conversation_id,
            turn_id,
        );
        #[cfg(test)]
        if let Some(advance) = AFTER_EXACT_CANCEL_PUBLISH.with(|hook| hook.borrow_mut().take()) {
            advance();
        }
        return Ok(());
    }
    abort_conversation_inner(&state, &codex_runtime, &args.conversation_id).await
}

// ─── llm_conv_busy ───────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct ConvBusyArgs {
    pub conversation_id: String,
}

/// 2026-09-06(H1 修复配套):查询某 conv 是否有在途回合 —— 前端 coding
/// 模式 watcher 自动回合(codingMode.ts fire)开火前的一道预检闸,避免
/// host 回合 signal-prev 杀掉 IM 渠道在途回合。判定 = abort_flags 表内有
/// 该 conv 的条目(回合结束的 RAII cleanup 会移除;abort 后到 cleanup
/// 之间的短暂残留窗口会误报 busy,后果只是 host 回合推迟一次,无害)。
/// 真正的互斥在 llm_chat 注册点(turn_origins + host_turn),本查询只是
/// 提前避让,两道配合。
#[tauri::command]
pub async fn llm_conv_busy(state: State<'_, LLMState>, args: ConvBusyArgs) -> Result<bool, String> {
    Ok(state
        .abort_flags
        .lock()
        .await
        .contains_key(&args.conversation_id))
}

// ─── llm_new_conversation ───────────────────────────────────────────

#[tauri::command]
pub async fn llm_new_conversation(
    state: State<'_, LLMState>,
    auth_state: State<'_, AuthState>,
) -> Result<String, String> {
    // 桌面 Chat 统一付费/7 天试用门禁：未登录或未订阅且试用到期不允许新建会话。
    // err 文本以 "entitlement:" 开头，前端统一处理。
    // 入口检查与真正插入之间还有等待 ConversationStore 写锁的窗口：捕获
    // 本次入口的付费身份,并在写锁内复核。等待期间登出/换号/失权不能再
    // 插入空会话,满容量时也不得淘汰旧历史。
    let principal = crate::auth_tauri::ChatPrincipal::capture_paid(&auth_state, "chat").await?;
    state
        .conversations
        .create_with_guard(|_| principal.lock_current(&auth_state))
        .await
        .ok_or_else(|| crate::codex_runtime_tauri::SWITCH_PRINCIPAL_CHANGED.to_string())
}

/// Round-23: surface conversation-persist write failures to the UI.
/// Singleton exception per CLAUDE.md "Tauri command call shape" —
/// no `args` field (returns the latest error string or `None`).
/// Frontend reads this on app boot and after each chat turn; if
/// non-null, renders a banner in the chat panel.
#[tauri::command]
pub async fn llm_last_persist_error(state: State<'_, LLMState>) -> Result<Option<String>, String> {
    Ok(state.conversations.last_persist_error().await)
}

/// Round-117: 生产可观察性 — 暴露累计 dropped persist snapshot 数。
/// Singleton exception per CLAUDE.md "Tauri command call shape" —
/// no `args` field, no State (counter 是 crate-level static,跟
/// `state.conversations` 实例解耦)。SettingsDebug 每 5s 调一次
/// 并把结果显示在顶栏。
#[tauri::command]
pub async fn llm_persist_drops() -> Result<u64, String> {
    Ok(kaya_core::llm::conversation::persist_drops_count())
}

// ─── llm_extract_tasks ──────────────────────────────────────────────────────
//
// 一次性 LLM 调用：把用户文本提炼为任务标题列表。用于 chat 的「提炼任务」
// 意图 —— 前端拿到结构化 JSON 后渲染确认卡片，用户确认后才写入任务清单。
// 不写入 conversation 历史，不触发工具循环，不走事件流。

#[derive(Deserialize)]
pub struct ExtractTasksArgs {
    pub user_text: String,
    pub options: ChatOptions,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct TaskDraftDto {
    pub title: String,
}

const EXTRACT_SYSTEM_ZH: &str = "你是任务提炼助手。把用户文本提炼为任务列表，每项一个简洁、可执行的标题。只输出 JSON 数组，形如 [{\"title\":\"...\"}]，不要输出任何其他文字或代码围栏。";
const EXTRACT_SYSTEM_EN: &str = "You are a task extraction assistant. Extract the user's text into a task list, one concise actionable title per item. Output only a JSON array like [{\"title\":\"...\"}], with no other text or code fences.";
const EXTRACT_MAX_TASKS: usize = 20;
/// 提炼输出的累计字节上限 —— 模型异常输出不得无限累积内存(stream
/// 无限吐 delta)。超过即中断并报错:截断后的 JSON 大概率解析失败,
/// 显式报错比把半截内容静默丢给 parse 更诚实。
const EXTRACT_MAX_OUTPUT_BYTES: usize = 64 * 1024;

#[tauri::command]
pub async fn llm_extract_tasks(
    app: AppHandle,
    _state: State<'_, LLMState>,
    auth_state: State<'_, AuthState>,
    args: ExtractTasksArgs,
) -> Result<Vec<TaskDraftDto>, String> {
    // 统一付费门禁（登录 + 订阅或 7 天试用，与 llm_chat 同口径）。
    let principal = check_chat_gates(&auth_state, args.options.use_builtin_chat).await?;
    let (region_for_builtin, staging_for_builtin) = (principal.region, principal.staging);

    // model picker(2026-09-28):任务提取刻意**不**应用用户的内置模型选择
    // (builtin_model: None)—— 提取是后台辅助调用,跟随服务端默认模型即可。
    let spec =
        build_native_chat_route_spec(&args.options, region_for_builtin, staging_for_builtin, None)?;
    let client = crate::native_gateway_chat::resolve_native_aux_gateway_client(
        &app, spec, None, principal, None,
    )
    .await?
    .client;

    run_extract_tasks_with_client(&client, &args).await
}

async fn run_extract_tasks_with_client(
    client: &Arc<dyn LLMClient>,
    args: &ExtractTasksArgs,
) -> Result<Vec<TaskDraftDto>, String> {
    let scrub_level = kaya_core::llm::scrub::ScrubLevel::Strict;
    let guarded =
        kaya_core::llm::user_input_guard::apply_user_input_guard(&args.user_text, scrub_level);
    let safe_user_text = guarded.text;

    let sys_prompt = match args.options.locale {
        Locale::En => EXTRACT_SYSTEM_EN,
        _ => EXTRACT_SYSTEM_ZH,
    };

    let mut last_err = String::new();
    for _ in 0..2 {
        match extract_once(client, &args.options.model, sys_prompt, &safe_user_text).await {
            Ok(tasks) => return Ok(tasks),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

async fn extract_once(
    client: &Arc<dyn LLMClient>,
    model: &str,
    system_prompt: &str,
    user_text: &str,
) -> Result<Vec<TaskDraftDto>, String> {
    let now = chrono::Utc::now().timestamp_millis();
    let messages = vec![
        Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_sys_{}", uuid::Uuid::new_v4().simple()),
            role: Role::System,
            content: system_prompt.to_string(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: now,
        },
        Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_user_{}", uuid::Uuid::new_v4().simple()),
            role: Role::User,
            content: user_text.to_string(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: now,
        },
    ];
    let request = ChatRequest {
        model: model.to_string(),
        messages,
        tools: vec![],
        reasoning_model: None,
        thinking_enabled: false,
    };

    let (_tx, rx) = tokio::sync::watch::channel(false);
    let mut stream = client
        .stream_chat(request, rx)
        .await
        .map_err(|e: LlmError| e.to_string())?;
    let mut out = String::new();
    while let Some(ev) = stream.next().await {
        match ev.map_err(|e: LlmError| e.to_string())? {
            StreamEvent::TextDelta { delta, .. } => push_extract_delta(&mut out, &delta)?,
            StreamEvent::Finish { .. } => break,
            _ => {}
        }
    }
    parse_task_drafts(&out)
}

/// 把一段 TextDelta 追加进提炼输出,并强制累计字节 cap
/// (`EXTRACT_MAX_OUTPUT_BYTES`)—— 模型异常输出不允许无限累积内存。
/// 超限(含单段本身超限)返回 Err,`out` 停在 cap 内状态,调用方直接中断。
/// 抽成纯函数便于单测(I2)。
fn push_extract_delta(out: &mut String, delta: &str) -> Result<(), String> {
    if out.len() + delta.len() > EXTRACT_MAX_OUTPUT_BYTES {
        return Err(format!(
            "任务提炼输出超过 {} 字节上限,已中断",
            EXTRACT_MAX_OUTPUT_BYTES
        ));
    }
    out.push_str(delta);
    Ok(())
}

fn strip_code_fence(s: &str) -> &str {
    let s = s.trim();
    let s = s.strip_prefix("```json").unwrap_or(s);
    let s = s.strip_prefix("```").unwrap_or(s);
    let s = s.strip_prefix('\n').unwrap_or(s);
    let s = s.strip_suffix("```").unwrap_or(s);
    s.trim()
}

fn parse_task_drafts(text: &str) -> Result<Vec<TaskDraftDto>, String> {
    let candidates = [text.trim().to_string(), strip_code_fence(text).to_string()];
    for candidate in candidates.iter() {
        if let Ok(list) = serde_json::from_str::<Vec<TaskDraftDto>>(candidate) {
            let mut seen = std::collections::HashSet::new();
            let mut tasks: Vec<TaskDraftDto> = Vec::new();
            for mut item in list {
                item.title = item.title.trim().to_string();
                if item.title.is_empty() {
                    continue;
                }
                if !seen.insert(item.title.clone()) {
                    continue;
                }
                tasks.push(item);
                if tasks.len() >= EXTRACT_MAX_TASKS {
                    break;
                }
            }
            if tasks.is_empty() {
                return Err("未提炼出任何任务".into());
            }
            return Ok(tasks);
        }
    }
    Err("任务提炼结果解析失败".into())
}

// Note: `llm_get_history` and `llm_list_conversations` were removed
// in round-11. They had no production consumer — the agent loop reads
// `ConversationStore::messages()` directly (internal Rust call, no
// IPC hop), and the chat-history / sidebar UI never shipped. The
// `messages()` and `list()` methods on `ConversationStore` are still
// used by the agent loop / tests respectively, so this only deletes
// the IPC + JS wrapper layer. Re-add when a consumer needs them.

// ─── llm_decide(快速决策层,2026-09-22,Phase 1-c)────────────────────
//
// 一次性轻量调用:对一段状态文本回答若干封闭判断问题(Choice 枚举 /
// Noul 是否概率),返回类型化答案 + 置信度。不写 conversation 历史、
// 不触发工具循环、不走事件流(与 llm_extract_tasks 同级的旁路调用)。
// client 构造与门禁口径与 llm_chat 完全一致:同一份 ChatOptions →
// 同一个用户已选 provider;内置模型过同一个 builtin_chat 付费门。

#[derive(Deserialize)]
pub struct DecideQuestionArgs {
    pub id: String,
    pub instruction: String,
    /// 有 options = Choice;缺省/None = Noul(是否概率)。
    #[serde(default)]
    pub options: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct DecideArgs {
    pub state_text: String,
    pub questions: Vec<DecideQuestionArgs>,
    /// 与 llm_chat 同一份 ChatOptions —— client 构造(base_url/api_key/
    /// model/use_builtin_chat)完全复用,接收方恒等于用户已选 provider。
    pub options: ChatOptions,
}

#[derive(Serialize)]
pub struct DecideAnswerWire {
    pub id: String,
    pub choice: Option<String>,
    pub noul: Option<f64>,
    pub confidence: f64,
}

#[derive(Serialize)]
pub struct DecideResponse {
    pub answers: Vec<DecideAnswerWire>,
}

#[tauri::command]
pub async fn llm_decide(
    app: AppHandle,
    auth_state: State<'_, AuthState>,
    args: DecideArgs,
) -> Result<DecideResponse, String> {
    // 统一付费门禁（登录 + 订阅或 7 天试用，与 llm_chat 同口径）。err 文本以
    // "entitlement:" 开头，与 llm_chat 同一前缀契约。
    let principal = check_chat_gates(&auth_state, args.options.use_builtin_chat).await?;
    let (region_for_builtin, staging_for_builtin) = (principal.region, principal.staging);

    // llm_decide 是不属于具体 conversation 的一次性辅助调用;conversation
    // id 传 None，但保留用户选定的 builtin_model，统一经本地网关转发。
    let spec = build_native_chat_route_spec(
        &args.options,
        region_for_builtin,
        staging_for_builtin,
        args.options.builtin_model.clone(),
    )?;
    let client = crate::native_gateway_chat::resolve_native_aux_gateway_client(
        &app, spec, None, principal, None,
    )
    .await?
    .client;
    run_decide_with_client(&client, &args).await
}

async fn run_decide_with_client(
    client: &Arc<dyn LLMClient>,
    args: &DecideArgs,
) -> Result<DecideResponse, String> {
    let questions: Vec<kaya_core::llm::decide::DecisionQuestion> = args
        .questions
        .iter()
        .map(|q| match &q.options {
            Some(options) => kaya_core::llm::decide::DecisionQuestion::Choice {
                id: q.id.clone(),
                instruction: q.instruction.clone(),
                options: options.clone(),
            },
            None => kaya_core::llm::decide::DecisionQuestion::Noul {
                id: q.id.clone(),
                instruction: q.instruction.clone(),
            },
        })
        .collect();
    // decide 内部已带 DECIDE_TIMEOUT 总预算 + 非法答案重试一次;任何
    // Err 直接透传给调用方(前端 fail-open 降级为现状路径)。
    // 终审 M2(2026-09-22):state_text 先过 user_input_guard(Strict)
    // 再进 decide —— 与 llm_chat 入口同款 backstop(见
    // guard_decide_state_text 注释)。
    let safe_state_text = guard_decide_state_text(&args.state_text);
    let answers =
        kaya_core::llm::decide::decide(client, &args.options.model, &safe_state_text, &questions)
            .await
            .map_err(|e| e.to_string())?;
    Ok(DecideResponse {
        answers: answers
            .into_iter()
            .map(|a| DecideAnswerWire {
                id: a.id,
                choice: a.choice,
                noul: a.noul,
                confidence: a.confidence,
            })
            .collect(),
    })
}

// ─── Tests ────────────────────────────────────────────────────────────────
//
// `chat_args_deserializes_js_payload` locks the wire format between
// `src/lib/llmClient.ts` and the Rust `ChatArgs` / `ChatOptions` structs.
// JS sends snake_case; the structs do NOT carry
// `#[serde(rename_all = "camelCase")]`; Tauri 2 does not auto-convert
// command-argument case. A previous camelCase payload caused real users
// to see "启动失败: undefined" in the chat — see commit log for the
// snake_case fix and the e2e spec `llm_chat_error_path` that locks the
// error-banner rendering. If a future change flips the convention back
// to camelCase (or adds the rename attribute), update the test AND
// `src/lib/llmClient.ts` AND `tests/e2e/helpers/tauri-shim.ts` together.
//
// The `abort_flag_guard_*` and `stream_idle_*` tests moved to
// `kaya-core::llm::agent::tests` in Task 5 — they exercise the
// agent loop, not the wire format.
struct DesktopTurnSituationText {
    shared_user_text: String,
    ephemeral_local_agy_block: Option<String>,
}

impl DesktopTurnSituationText {
    #[cfg(test)]
    fn model_user_text(&self) -> String {
        compose_ephemeral_user_text(
            self.ephemeral_local_agy_block.as_deref(),
            &self.shared_user_text,
        )
    }
}

fn compose_ephemeral_user_text(prefix: Option<&str>, base: &str) -> String {
    match prefix.filter(|s| !s.is_empty()) {
        Some(block) => format!("{block}\n\n{base}"),
        None => base.to_string(),
    }
}

fn read_only_report_mentions_local_agy(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains(kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID)
        || lower.contains("\"agy_status\"")
        || lower.contains("\"read_only\":true")
        || lower.contains("\"read_only\": true")
}

fn read_only_report_involves_local_agy(
    args: &ChatArgs,
    _registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    has_ephemeral_local_agy: bool,
) -> bool {
    if !args.read_only_report {
        return false;
    }
    has_ephemeral_local_agy || read_only_report_mentions_local_agy(&args.user_text)
}

#[allow(clippy::too_many_arguments)]
async fn inject_desktop_turn_situation(
    state: &LLMState,
    conversation_id: &str,
    queue_snapshot: &[kaya_core::llm::tools::task_queue::QueueItem],
    user_text: &str,
    locale: kaya_core::llm::locale::Locale,
    coding_mode: bool,
    args_coding_mode: bool,
    read_only_report: bool,
    has_agent_target: bool,
    remote_bridge: Option<&dyn kaya_core::remote::peer_agent_access::RemoteAgentBridge>,
    ephemeral_local_agy_block: Option<String>,
) -> DesktopTurnSituationText {
    let after_situation = if coding_mode || args_coding_mode || read_only_report || has_agent_target
    {
        kaya_core::llm::agent_situation::inject_situation_with_coordination_and_remote_with_scrub(
            &state.agent_state_registry,
            &state.situation_fingerprints,
            conversation_id,
            queue_snapshot,
            user_text,
            locale,
            state.coordination.as_ref(),
            remote_bridge,
            ScrubLevel::Strict,
            true,
            false,
        )
    } else {
        user_text.to_string()
    };

    let shared_user_text = if args_coding_mode || has_agent_target {
        match state.coordination.as_ref() {
            Some(engine) => match engine
                .coordination_context(&state.agent_state_registry, None)
                .await
            {
                Ok(context) => kaya_core::coordination::context::inject_coordination_context(
                    &state.situation_fingerprints,
                    conversation_id,
                    &after_situation,
                    &context,
                ),
                Err(_) => after_situation,
            },
            None => after_situation,
        }
    } else {
        after_situation
    };

    DesktopTurnSituationText {
        shared_user_text,
        ephemeral_local_agy_block,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::Manager;

    #[tokio::test]
    async fn turn_terminal_read_keeps_strict_scrub_after_later_balanced_turn() {
        use kaya_core::llm::tool_registry::Tool;
        use kaya_core::llm::tools::terminal_read::TerminalReadTool;
        use kaya_core::pty::{new_terminal_history_store, TerminalHistoryEntry};
        use std::sync::atomic::AtomicBool;

        let shared = Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced));
        let strict_scrub = prepare_turn_tool_scrub(&shared, Some("aggressive"), false).await;
        let store = new_terminal_history_store();
        let mut entry = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        entry.feed(b"result: test.person@example.com\n");
        store
            .lock()
            .unwrap()
            .insert("report-pane".into(), Arc::new(std::sync::Mutex::new(entry)));
        let tool = TerminalReadTool {
            store: store.clone(),
            scrub_level: strict_scrub,
            writers: kaya_core::pty::TerminalWriterStore::new(),
            grants: kaya_core::llm::control_grants::new_control_grant_store(),
            catalog: Arc::new(kaya_core::agents::catalog::load_catalog_from(None)),
            conversation_id: "strict-report".into(),
            allowed_tabs: None,
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            state_registry: None,
        };

        // 第一回合已经持有工具，随后另一请求发布较低档位；真实读取发生在其后。
        let later_scrub = prepare_turn_tool_scrub(&shared, Some("balanced"), false).await;
        assert_eq!(*shared.lock().await, ScrubLevel::Balanced);
        let (_abort_tx, abort_rx) = watch::channel(false);
        let strict_result = tool
            .execute(
                serde_json::json!({ "tab_id": "report-pane" }),
                abort_rx.clone(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(strict_result.output.contains("result:"));
        assert!(
            !strict_result.output.contains("test.person@example.com"),
            "在途 Strict 回合的读屏不得被后续请求降级: {}",
            strict_result.output
        );
        assert_eq!(strict_result.metadata.unwrap()["hadRedactions"], true);

        // 后续回合仍遵守它自己选的 balanced 档位，不因隔离而强行升级用户设置。
        let later_tool = TerminalReadTool {
            scrub_level: later_scrub,
            conversation_id: "later-balanced".into(),
            ..tool
        };
        let later_result = later_tool
            .execute(
                serde_json::json!({ "tab_id": "report-pane" }),
                abort_rx,
                Locale::En,
            )
            .await
            .unwrap();
        assert!(later_result.output.contains("test.person@example.com"));
    }

    #[tokio::test]
    async fn read_only_report_forces_isolated_strict_scrub_without_mutating_shared_level() {
        let shared = Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced));
        // 即使 raw IPC 传入前端最低档位 "strict"（对应 Rust ScrubLevel::Minimal），
        // read_only_report=true 也必须产出独立的 ScrubLevel::Strict 且不改写共享 state.scrub_level。
        let isolated = prepare_turn_tool_scrub(&shared, Some("strict"), true).await;
        assert_eq!(*isolated.lock().await, ScrubLevel::Strict);
        assert_eq!(*shared.lock().await, ScrubLevel::Balanced);
        assert!(!Arc::ptr_eq(&isolated, &shared));
    }

    // ─── 桌面基础态工具集(2026-10-22)───

    /// 基础态(无 coding / 无「记住」意图 / 无 Tavily)的工具名集合 =
    /// 清单本身。清单是单一来源(kaya-core 的 DESKTOP_BASE_TOOLS),
    /// 桌面注册路径的漂移由 app_log warn 兜住(见 base_tool_set_drift)。
    ///
    /// 数量口径**不写死魔数**:基础态与服务端上限之间必须留出余量(至少
    /// 能再塞进 tavily_search)—— 工具数会随增删变,余量不变式才是要守
    /// 的东西(此前这里与 kaya-core 各写一份「15」,魔数散落两处)。
    #[test]
    fn desktop_base_tool_manifest_leaves_headroom_under_cap() {
        let cap = kaya_core::llm::yunhou_chat::MAX_BUILTIN_TOOLS;
        let base_len = kaya_core::llm::tool_registry::DESKTOP_BASE_TOOLS.len();
        assert!(
            base_len < cap,
            "桌面基础态({base_len} 个)必须至少留一个槽位给 tavily_search(上限 {cap})"
        );
        // 核心驾驶 / 安全 / 意图工具一个都不许进裁剪优先级表 —— 否则
        // 「用户一开口就少一个工具」,而内置代理上限只有 16。
        // 不可裁集合取 kaya-core 的单一来源(2026-10-22 review R4-8:
        // 本文件此前另抄一份,注释那份已过期)。
        for core in kaya_core::llm::tool_registry::BUILTIN_CORE_TOOLS {
            assert!(
                !kaya_core::llm::tool_registry::BUILTIN_TOOL_DROP_PRIORITY.contains(core),
                "核心工具 {core} 不得进裁剪优先级表"
            );
        }
    }

    /// 「不可裁工具数」必须 ≤ 内置代理服务端上限 —— 不可裁工具超上限
    /// 意味着裁剪表摘完仍超限 → 整轮「工具数量超限(>16)」全灭
    /// (PR #122 的事故形态)。
    #[test]
    fn desktop_non_droppable_count_fits_under_builtin_cap() {
        let non_droppable = kaya_core::llm::tool_registry::DESKTOP_BASE_TOOLS
            .iter()
            .filter(|name| {
                !kaya_core::llm::tool_registry::BUILTIN_TOOL_DROP_PRIORITY.contains(name)
            })
            .count();
        assert!(
            non_droppable <= kaya_core::llm::yunhou_chat::MAX_BUILTIN_TOOLS,
            "不可裁工具数 {non_droppable} 超过内置代理上限"
        );
    }

    /// 漂移检测:基础工具缺一个 → missing;多一个清单外的常驻工具 →
    /// unexpected;条件工具(tavily / terminal_write)在不在
    /// 都合法。
    #[test]
    fn base_tool_set_drift_detects_missing_and_unexpected() {
        let base: Vec<String> = kaya_core::llm::tool_registry::DESKTOP_BASE_TOOLS
            .iter()
            .map(|s| s.to_string())
            .collect();
        // 齐全 → 无漂移。
        assert!(base_tool_set_drift_with(&base, &[]).is_none());
        // 缺一个基础工具 → missing。
        let mut missing_one = base.clone();
        missing_one.retain(|n| n != "agent_config_analyze");
        let drift = base_tool_set_drift_with(&missing_one, &[]).expect("缺基础工具必须报漂移");
        assert_eq!(drift.missing, vec!["agent_config_analyze".to_string()]);
        assert!(drift.unexpected.is_empty());
        // 条件工具在 / 不在都不算漂移。
        let mut with_optional = base.clone();
        with_optional.push("tavily_search".to_string());
        with_optional.push("terminal_write".to_string());
        assert!(base_tool_set_drift_with(&with_optional, &[]).is_none());
        // 清单外的常驻工具 → unexpected。
        let mut extra = base.clone();
        extra.push("brand_new_tool".to_string());
        let drift = base_tool_set_drift_with(&extra, &[]).expect("新增常驻工具必须报漂移");
        assert_eq!(drift.unexpected, vec!["brand_new_tool".to_string()]);
        assert!(drift.missing.is_empty());
    }

    #[test]
    fn read_only_report_profile_prunes_after_registration_and_checks_drift() {
        use kaya_core::llm::agent_events::NullSink;
        use kaya_core::llm::tool_registry::ToolRegistry;
        use kaya_core::llm::tools::task_queue::TaskQueueTool;

        let registry = || {
            let mut registry = ToolRegistry::new();
            registry.register(Arc::new(kaya_core::llm::tools::probe_env::ProbeEnvTool));
            registry.register(Arc::new(TaskQueueTool {
                queue: vec![],
                queue_item_ids: vec![],
                sink: Arc::new(NullSink),
                conversation_id: "readonly-test".into(),
                coordination: None,
                source_trigger_id: None,
                local_tabs: None,
                state_registry: None,
                remote_bridge: None,
                strict_scrub: true,
            }));
            registry
        };
        let mut normal = registry();
        apply_turn_tool_profile(&mut normal, false);
        assert!(normal.get("task_queue").is_some(), "普通回合工具不变");

        let mut readonly = registry();
        apply_turn_tool_profile(&mut readonly, true);
        assert!(readonly.get("probe_env").is_some());
        assert!(readonly.get("task_queue").is_none());
        let drift = read_only_report_tool_set_drift(&readonly.names()).expect("缺少必要只读工具");
        assert_eq!(drift.unexpected, Vec::<String>::new());
        assert!(drift.missing.contains(&"terminal_read".to_string()));
        assert!(!drift.missing.contains(&"run_shell".to_string()));
        assert!(!drift.missing.contains(&"task_queue".to_string()));
    }

    /// 自动只读汇报的**真实注册结果**不得保留 shell 执行面。
    ///
    /// 2026-11-04(#172):`run_shell` 曾留在只读汇报白名单里。普通
    /// `npm install <pkg>` 之类并不在 policy / safety 的全量禁止之列,而
    /// 自动回合的输入含不可信终端内容 —— 汇报回合因此带着一条执行面。
    ///
    /// 本用例按**生产同款**注册真实工具再套 profile 收口,断言最终注册表
    /// 与模型可见工具表里都没有 run_shell / terminal_write / 任务·日程·
    /// 配置·Agent 变更与记忆写入(不只断言 stub 事件)。
    #[test]
    fn read_only_report_registration_has_no_shell_execution_surface() {
        use kaya_core::agents::running::DetectOutcome;
        use kaya_core::agents::state_registry::new_agent_state_registry;
        use kaya_core::llm::policy::PolicyContext;
        use kaya_core::llm::tool_registry::ToolRegistry;
        use kaya_core::llm::tools::agent_report::AgentReportTool;
        use kaya_core::llm::tools::agent_state::AgentStateTool;
        use kaya_core::llm::tools::list_dir::ListDirTool;
        use kaya_core::llm::tools::probe_env::ProbeEnvTool;
        use kaya_core::llm::tools::run_shell::RunShellTool;
        use kaya_core::llm::tools::schedule_manage::ScheduleManageTool;
        use kaya_core::llm::tools::task_list::TaskListTool;
        use kaya_core::llm::tools::task_queue::TaskQueueTool;
        use kaya_core::llm::tools::terminal_read::TerminalReadTool;
        use kaya_core::llm::tools::terminal_write::TerminalWriteTool;
        use kaya_core::pty::writer_store::FgDetectFd;
        use std::collections::HashMap;

        let scrub = Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict));
        let policy_context = PolicyContext {
            home: "/tmp/kaya-home".into(),
            cwd: "/tmp/kaya-home".into(),
            trusted_root: "/tmp/kaya-home/.kaya".into(),
            restrict_sensitive_reads: false,
        };
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ProbeEnvTool));
        registry.register(Arc::new(RunShellTool {
            cwd: "/tmp/kaya-home".into(),
            shell: "/bin/zsh".into(),
            scrub_level: scrub.clone(),
            policy_context: policy_context.clone(),
            timeout_secs: 8,
            output_cap_bytes: 1024,
            env_snapshot: Arc::new(HashMap::new()),
        }));
        registry.register(Arc::new(ListDirTool {
            policy_context: policy_context.clone(),
            scrub_level: scrub.clone(),
        }));
        let terminal_catalog = Arc::new(kaya_core::agents::catalog::load_catalog_from(None));
        let terminal_writers = kaya_core::pty::TerminalWriterStore::new();
        let agent_registry = new_agent_state_registry();
        registry.register(Arc::new(TerminalReadTool {
            store: kaya_core::pty::new_terminal_history_store(),
            scrub_level: scrub.clone(),
            writers: terminal_writers.clone(),
            grants: kaya_core::llm::control_grants::new_control_grant_store(),
            catalog: terminal_catalog.clone(),
            conversation_id: "readonly-report".into(),
            allowed_tabs: None,
            remote_bridge: None,
            strict_scrub: true,
            allow_local_agy: true,
            state_registry: Some(agent_registry.clone()),
        }));
        registry.register(Arc::new(AgentStateTool {
            registry: agent_registry.clone(),
            allowed_tabs: None,
            coordination: None,
            queue: vec![],
            remote_bridge: None,
            strict_scrub: true,
            allow_local_agy: true,
            scrub_level: scrub.clone(),
        }));
        registry.register(Arc::new(AgentReportTool {
            scrub_level: scrub.clone(),
            allowed_tabs: None,
            remote_bridge: None,
            strict_scrub: true,
            allow_local_agy: true,
            writers: terminal_writers,
            catalog: terminal_catalog,
            state_registry: Some(agent_registry),
        }));
        registry.register(Arc::new(TaskQueueTool {
            queue: vec![],
            queue_item_ids: vec![],
            sink: Arc::new(kaya_core::llm::agent_events::NullSink),
            conversation_id: "readonly-report".into(),
            coordination: None,
            source_trigger_id: None,
            local_tabs: None,
            state_registry: None,
            remote_bridge: None,
            strict_scrub: true,
        }));
        registry.register(Arc::new(TaskListTool {
            tasks: vec![],
            sink: Some(Arc::new(kaya_core::llm::agent_events::NullSink)),
            conversation_id: "readonly-report".into(),
        }));
        registry.register(Arc::new(ScheduleManageTool {
            schedules: vec![],
            sink: Arc::new(kaya_core::llm::agent_events::NullSink),
            conversation_id: "readonly-report".into(),
            headless: false,
        }));
        registry.register(Arc::new(TerminalWriteTool {
            legacy_write_allowed: kaya_core::llm::tools::terminal_write::legacy_write_authority(
                None,
            ),
            writers: kaya_core::pty::TerminalWriterStore::new(),
            grants: kaya_core::llm::control_grants::new_control_grant_store(),
            catalog: Arc::new(kaya_core::agents::catalog::load_catalog_from(None)),
            sink: Arc::new(kaya_core::llm::agent_events::NullSink),
            conversation_id: "readonly-report".into(),
            scrub_level: scrub.clone(),
            detect: Arc::new(
                |_fd: &FgDetectFd, _catalog: &kaya_core::agents::catalog::Catalog| {
                    DetectOutcome::NoAgent
                },
            ),
            max_writes_per_min: 5,
            state_registry: None,
            dedup: None,
            history: kaya_core::pty::new_terminal_history_store(),
            remote_bridge: None,
            strict_scrub: false,
            remote_origin: None,
        }));

        apply_turn_tool_profile(&mut registry, true);

        for forbidden in [
            "run_shell",
            "terminal_write",
            "task_queue",
            "task_list",
            "schedule_manage",
            "memory_add",
        ] {
            assert!(
                registry.get(forbidden).is_none(),
                "{forbidden} 不得留在只读汇报的注册表里"
            );
        }
        let definitions = registry.definitions(Locale::En);
        for forbidden in ["run_shell", "terminal_write", "task_queue", "memory_add"] {
            assert!(
                definitions.iter().all(|def| def.name != forbidden),
                "{forbidden} 不得出现在模型可见工具表"
            );
        }
        for kept in [
            "probe_env",
            "list_dir",
            "terminal_read",
            "agent_state",
            "agent_report",
        ] {
            assert!(registry.get(kept).is_some(), "{kept} 必须保留");
        }
        assert!(
            read_only_report_tool_set_drift(&registry.names()).is_none(),
            "只读 profile 收口后不得有漂移"
        );
    }

    /// 环境性缺失($HOME 未设 → agent_config 两件套与 memory 三件套注册
    /// 不了)豁免,不刷无意义的 warn。豁免名单取 kaya-core 的单一来源
    /// (`DESKTOP_ENV_DEPENDENT_TOOLS`),本文件不再另抄一份。
    #[test]
    fn base_tool_set_drift_ignores_environment_missing() {
        let registered: Vec<String> = kaya_core::llm::tool_registry::DESKTOP_BASE_TOOLS
            .iter()
            .filter(|name| {
                !kaya_core::llm::tool_registry::DESKTOP_ENV_DEPENDENT_TOOLS.contains(name)
            })
            .map(|s| s.to_string())
            .collect();
        assert!(base_tool_set_drift(&registered).is_none());
    }

    /// 漂移 warn 按形态去重(2026-10-22 review S1-5):同一形态只报一次,
    /// 形态变了再报新的 —— 否则 release 下每回合一条 warn,日志被刷爆。
    #[test]
    fn base_tool_set_drift_report_is_deduplicated_per_shape() {
        let drift = BaseToolSetDrift {
            missing: vec!["agent_config_analyze".to_string()],
            unexpected: vec!["brand_new_tool".to_string()],
        };
        assert!(remember_base_tool_set_drift(&drift), "新形态必须上报一次");
        assert!(
            !remember_base_tool_set_drift(&drift),
            "同一形态不得重复上报"
        );
        let other = BaseToolSetDrift {
            missing: vec!["memory_get".to_string()],
            unexpected: vec!["brand_new_tool".to_string()],
        };
        assert!(remember_base_tool_set_drift(&other), "形态变了必须再报一次");
    }

    /// 工具裁剪 warn 按形态去重(2026-10-22 review R4-1):同一形态只报
    /// 一次 —— 裁剪是**每回合**都会复现的静态事实(基础态 15 + Tavily×2
    /// = 17 → 每个聊天回合都裁掉 `tavily_extract`),不去重就是每回合一条
    /// warn,日志被刷爆、告警价值归零。形态变了(被摘工具或前后工具数
    /// 不同)再报新的。
    #[test]
    fn tools_trimmed_report_is_deduplicated_per_shape() {
        let dropped = vec!["tavily_extract".to_string()];
        assert!(
            remember_tools_trimmed(&dropped, 17, 16),
            "新形态必须上报一次"
        );
        assert!(
            !remember_tools_trimmed(&dropped, 17, 16),
            "同一形态不得重复上报"
        );
        // 被摘工具变了(coding 形态多摘一个)→ 新形态,再报一次。
        let dropped2 = vec!["tavily_extract".to_string(), "agent_manage".to_string()];
        assert!(
            remember_tools_trimmed(&dropped2, 18, 16),
            "被摘工具变了必须再报一次"
        );
        // 前后工具数变了(同一批被摘工具,起始形态不同)→ 也是新形态。
        assert!(
            remember_tools_trimmed(&dropped, 19, 16),
            "裁剪前工具数变了必须再报一次"
        );
    }

    #[test]
    fn chat_args_deserializes_js_payload() {
        // What `src/lib/llmClient.ts::llmChat` actually sends.
        let json = r#"{
            "conversation_id": "c_test_1",
            "user_text": "hello",
            "options": {
                "model": "deepseek-v4-flash",
                "reasoning_model": "deepseek-reasoner",
                "thinking_enabled": true,
                "api_key": "sk-test",
                "base_url": "https://api.deepseek.com/v1",
                "scrub_level": "balanced"
            },
            "chat_session_id": "s_a1b2c3d4",
            "debug_capture": true,
            "source_event": {
                "event_id": "msg_frontend_1",
                "observed_at": "2026-11-02T01:02:03.004Z"
            }
        }"#;
        let parsed: ChatArgs = serde_json::from_str(json)
            .expect("snake_case JS payload must deserialize into ChatArgs");
        assert_eq!(parsed.conversation_id, "c_test_1");
        assert_eq!(parsed.user_text, "hello");
        assert_eq!(parsed.options.model, "deepseek-v4-flash");
        assert_eq!(
            parsed.options.reasoning_model.as_deref(),
            Some("deepseek-reasoner")
        );
        assert!(parsed.options.thinking_enabled);
        assert_eq!(parsed.options.api_key, "sk-test");
        assert_eq!(
            parsed.options.base_url.as_deref(),
            Some("https://api.deepseek.com/v1")
        );
        assert_eq!(parsed.options.scrub_level.as_deref(), Some("balanced"));
        assert_eq!(parsed.chat_session_id, "s_a1b2c3d4");
        assert!(parsed.debug_capture);
        let source = parsed.source_event.as_ref().expect("source_event");
        assert_eq!(source.event_id, "msg_frontend_1");
        let command = chat_source_command(&parsed, source);
        assert_eq!(command.source_id, "desktop-chat:c_test_1");
        assert_eq!(command.source_event_id, "msg_frontend_1");
        assert_eq!(command.cursor_sequence, None);
        assert!(command.outbox.is_empty());
        // Round-138: 老 client payload 无 use_builtin_chat 字段 → 默认 false
        // (内置开关是纯增量,老 payload 行为不变)。
        assert!(!parsed.options.use_builtin_chat);
    }

    #[test]
    fn owner_source_replay_identity_binds_guarded_text_without_persisting_text() {
        let json = r#"{"conversation_id":"owner_thread","user_text":"continue with regression test","options":{"model":"test","api_key":"","thinking_enabled":false},"chat_session_id":"session","source_event":{"event_id":"message","observed_at":"2026-11-04T00:00:00Z"}}"#;
        let mut args: ChatArgs = serde_json::from_str(json).unwrap();
        args.coordination_context = Some(kaya_core::coordination::router::ThreadWorkContext {
            work_item_id: "wi_1".into(),
            expected_work_revision: 3,
            project_scope: vec!["prj_1".into()],
            action_scope: vec![kaya_core::coordination::work::ActionScope::Dispatch],
        });
        let source = args.source_event.clone().unwrap();
        let first = chat_source_command(&args, &source);
        assert_eq!(
            first.event_fingerprint(),
            chat_source_command(&args, &source).event_fingerprint()
        );
        assert!(!first.payload_ref.contains(&args.user_text));
        args.user_text = "different follow-up".into();
        assert_ne!(
            first.event_fingerprint(),
            chat_source_command(&args, &source).event_fingerprint()
        );
        args.user_text = "continue with regression test".into();
        args.coordination_context
            .as_mut()
            .unwrap()
            .expected_work_revision = 4;
        assert_ne!(
            first.event_fingerprint(),
            chat_source_command(&args, &source).event_fingerprint()
        );
    }

    #[test]
    fn chat_args_accepts_builtin_chat_flag() {
        // 内置聊天模式的 payload:api_key / base_url / model 为空或占位,
        // use_builtin_chat=true 走 yunhou /chat 代理。
        let json = r#"{
            "conversation_id": "c_builtin_1",
            "user_text": "hi",
            "options": {
                "model": "",
                "thinking_enabled": true,
                "api_key": "",
                "use_builtin_chat": true
            },
            "chat_session_id": "s_b1",
            "debug_capture": false
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("builtin-chat payload must deserialize");
        assert!(parsed.options.use_builtin_chat);
        assert!(parsed.options.api_key.is_empty());
        assert_eq!(parsed.options.base_url, None);
    }

    // ─── resolve_chat_base_url / resolve_byok_base_url(2026-10-10 空
    // base_url fail-closed 收口)───

    fn chat_options(base_url: Option<&str>, model: &str, builtin: bool) -> ChatOptions {
        ChatOptions {
            model: model.to_string(),
            reasoning_model: None,
            thinking_enabled: false,
            api_key: String::new(),
            base_url: base_url.map(str::to_string),
            provider_id: None,
            scrub_level: None,
            locale: Locale::default(),
            use_builtin_chat: builtin,
            max_context_messages: None,
            decision_enabled: false,
            builtin_model: None,
            runtime: None,
            codex_permission_mode: None,
            codex_collaboration_mode: None,
            codex_reasoning_effort: None,
            codex_allow_external_ecosystem: false,
        }
    }

    pub(super) fn main_test_window(
        app: &tauri::App<tauri::test::MockRuntime>,
    ) -> tauri::WebviewWindow<tauri::test::MockRuntime> {
        use tauri::Manager;
        app.get_webview_window("main").unwrap_or_else(|| {
            tauri::WebviewWindowBuilder::new(app, "main", Default::default())
                .build()
                .expect("build main mock window")
        })
    }

    #[test]
    fn resolve_chat_base_url_normalizes_byok_url() {
        let opts = chat_options(Some("https://api.deepseek.com"), "deepseek-flash", false);
        let resolved = resolve_chat_base_url(&opts, Region::Cn, false).expect("byok url");
        assert_eq!(resolved, "https://api.deepseek.com/v1");
    }

    #[test]
    fn resolve_chat_base_url_builtin_returns_yunhou_origin() {
        // 内置模式忽略 base_url / model,端点恒为 yunhou origin。
        let opts = chat_options(None, "", true);
        let resolved = resolve_chat_base_url(&opts, Region::Cn, false).expect("builtin");
        assert_eq!(resolved, "https://www.yunhouai.com");
    }

    #[test]
    fn resolve_chat_base_url_empty_base_url_and_model_is_config_error() {
        let opts = chat_options(None, "", false);
        let err = resolve_chat_base_url(&opts, Region::Cn, false).unwrap_err();
        assert!(
            err.contains("Base URL"),
            "空 base_url + 空 model 必须是配置引导错误,实际 {err}"
        );
    }

    #[test]
    fn resolve_chat_base_url_empty_base_url_with_model_no_longer_falls_back_to_deepseek() {
        // 2026-10-10 行为变更:空 base_url + 有 model 此前静默落 DeepSeek
        // 出厂默认(https://api.deepseek.com/v1)——把对话发往用户从未配置
        // 的供应商;现在 fail-closed 配置引导错误。
        for base_url in [None, Some(""), Some("   ")] {
            let opts = chat_options(base_url, "deepseek-v4-flash", false);
            let err = resolve_chat_base_url(&opts, Region::Cn, false).unwrap_err();
            assert!(
                err.contains("Base URL"),
                "base_url={base_url:?} 必须报配置引导错误,实际 {err}"
            );
            assert!(
                !err.contains("deepseek.com"),
                "错误路径不得再出现 DeepSeek 默认端点,实际 {err}"
            );
        }
    }

    #[test]
    fn resolve_byok_base_url_shared_chain_matches_chat_shell() {
        // 共享核心(供 ConsolidateLlmOptions 形状的 compact / memory 命令
        // 直调)与 ChatOptions 壳同口径。
        let direct = resolve_byok_base_url(
            false,
            Some(" https://api.deepseek.com/v1/ "),
            "m",
            Region::Cn,
            false,
        )
        .expect("direct");
        assert_eq!(direct, "https://api.deepseek.com/v1");
        let err = resolve_byok_base_url(false, None, "m", Region::Cn, false).unwrap_err();
        assert!(err.contains("Base URL"), "实际 {err}");
    }

    // ─── Phase 3 Task 5 review C1:provider 路由的前置解析 ─────────────
    //
    // 回归锁定:provider_id 命中时**不得**再撞空 base_url 的 fail-closed
    // (前端 provider 路由时 wire 本就不带 base_url),且解析必须发生在
    // 任何状态变更之前(resolve_chat_route 在 llm_chat / llm_decide 的
    // P6 块被调用,先于用户消息 append / emit)。
    //
    // 用例设计为零 keychain 接触:空库 → provider 查找失败即返回
    // `model_provider_not_found`(库解析已执行、凭据解析未开始)——
    // 既证明 base_url 闸被绕过,又不依赖机器 keychain 状态(AGENTS.md
    // 「环境依赖 fixture」反模式)。

    /// 临时 HOME(Windows 上 USERPROFILE 优先,双钉;与
    /// agent_model_sync / interaction_watch_tauri 的 HomeGuard 同模式)。
    struct HomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp = std::env::temp_dir()
                .join(format!("kaya-chat-route-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            // SAFETY:Drop 恢复;并行测试靠 HOME_LOCK 串行 + 独立 tempdir。
            std::env::set_var("HOME", &tmp);
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            std::env::set_var("USERPROFILE", &tmp);
            Self {
                previous,
                previous_userprofile,
                tmp,
            }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
            let _ = std::fs::remove_dir_all(&self.tmp);
        }
    }

    fn chat_options_with_provider(
        base_url: Option<&str>,
        model: &str,
        builtin: bool,
        provider_id: Option<&str>,
    ) -> ChatOptions {
        ChatOptions {
            provider_id: provider_id.map(str::to_string),
            ..chat_options(base_url, model, builtin)
        }
    }

    // ── 用量记账身份(2026-10-21,spec §3.1/§3.3)─────────────────────────

    /// provider 路由 → 库 provider id + 实际请求模型。
    #[test]
    fn usage_identity_provider_route_uses_library_provider_and_model() {
        let target = crate::provider_chat::ChatTarget {
            provider_id: "p_1a2b3c4d".to_string(),
            model: "kimi-for-coding".to_string(),
            base_url: "https://api.example.com/v1".to_string(),
        };
        let (provider_id, model_id) = usage_identity(Some(&target), false, None, "wire-model");
        assert_eq!(provider_id, "p_1a2b3c4d");
        assert_eq!(model_id, "kimi-for-coding");
    }

    /// 内置模型 → provider "builtin";选定模型 id 原样;未选 → "default"
    /// (不硬编码服务端当前默认模型名)。
    #[test]
    fn usage_identity_builtin_uses_builtin_provider_and_selected_model() {
        let (provider_id, model_id) = usage_identity(None, true, Some("deepseek-v4-flash"), "x");
        assert_eq!(provider_id, "builtin");
        assert_eq!(model_id, "deepseek-v4-flash");

        let (provider_id, model_id) = usage_identity(None, true, None, "x");
        assert_eq!(provider_id, "builtin");
        assert_eq!(model_id, "default");

        // 空白串等价于「未选」→ "default"。
        let (provider_id, model_id) = usage_identity(None, true, Some("   "), "x");
        assert_eq!(provider_id, "builtin");
        assert_eq!(model_id, "default");
    }

    /// legacy BYOK(自定义端点 + 自带 key,无模型库条目)→ provider
    /// "custom" + 本次请求模型(不冒充内置,也不泄漏端点信息)。
    #[test]
    fn usage_identity_legacy_byok_uses_custom_provider_and_wire_model() {
        let (provider_id, model_id) = usage_identity(None, false, None, "deepseek-chat");
        assert_eq!(provider_id, "custom");
        assert_eq!(model_id, "deepseek-chat");
    }

    /// legacy BYOK 的 model_id 归一口径与 builtin 一致:trim 后判空,
    /// 空 / 空白 → "default"(不记空模型行)。
    #[test]
    fn usage_identity_legacy_byok_trims_model_and_defaults_when_blank() {
        // 空模型 → "default"(UI 上不留一行空模型)。
        let (provider_id, model_id) = usage_identity(None, false, None, "");
        assert_eq!(provider_id, "custom");
        assert_eq!(model_id, "default");

        // 纯空白 → "default"。
        let (provider_id, model_id) = usage_identity(None, false, None, "   ");
        assert_eq!(provider_id, "custom");
        assert_eq!(model_id, "default");

        // 前后空白 trim 掉,模型名本体保留。
        let (provider_id, model_id) = usage_identity(None, false, None, " m-x ");
        assert_eq!(provider_id, "custom");
        assert_eq!(model_id, "m-x");
    }

    /// provider 路由优先于内置标记(路由命中即按库身份记,不看
    /// use_builtin_chat)。
    #[test]
    fn usage_identity_provider_route_wins_over_builtin_flag() {
        let target = crate::provider_chat::ChatTarget {
            provider_id: "p_00000001".to_string(),
            model: "m-1".to_string(),
            base_url: "https://api.example.com/v1".to_string(),
        };
        let (provider_id, model_id) = usage_identity(Some(&target), true, Some("ignored"), "x");
        assert_eq!(provider_id, "p_00000001");
        assert_eq!(model_id, "m-1");
    }

    /// provider_id 命中 + 空 base_url → 不再报配置引导错误;网关活跃且快照未装载
    /// 时返回模型不支持哨兵（而非空 base_url 配置引导文案）。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn resolve_chat_route_provider_id_skips_empty_base_url_gate() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let tmp = tempfile::tempdir().expect("tempdir");
        kaya_core::gateway::config::save_config(
            tmp.path(),
            &kaya_core::gateway::config::GatewayConfig {
                port: 0,
                ..kaya_core::gateway::config::GatewayConfig::default()
            },
        )
        .unwrap();
        let gw = crate::gateway_tauri::GatewayTauriState::new(
            tmp.path().to_path_buf(),
            "com.kaya.test.route.lib".into(),
        );
        let _endpoint = gw.start_live_listener_for_test().await.unwrap();

        let opts = chat_options_with_provider(None, "kimi-for-coding", false, Some("p_00000001"));
        assert!(matches!(
            build_native_chat_route_spec(&opts, Region::Cn, false, None).unwrap(),
            crate::native_gateway_chat::NativeChatRouteSpec::Library { .. }
        ));
        let err = resolve_chat_gateway_route_with_state(&gw, &opts, Region::Cn, false, None, None)
            .await
            .expect_err("空快照必须报路由侧哨兵");
        assert_eq!(err, "model_unsupported");
        assert!(
            !err.contains("Base URL"),
            "provider 路由不得再撞空 base_url fail-closed(review C1): {err}"
        );
        assert!(
            !err.contains("设置 → AI 对话"),
            "不得是旧路径的配置引导文案: {err}"
        );
        gw.stop_live_listener_for_test().await;
    }

    /// legacy / 内置路径逐字不变:无 provider_id 时空 base_url 仍
    /// fail-closed;内置恒 yunhou origin;BYOK 有 base_url 时归一化。
    #[tokio::test]
    async fn resolve_chat_route_legacy_and_builtin_paths_unchanged() {
        let tmp = tempfile::tempdir().expect("tempdir");
        kaya_core::gateway::config::save_config(
            tmp.path(),
            &kaya_core::gateway::config::GatewayConfig {
                port: 0,
                ..kaya_core::gateway::config::GatewayConfig::default()
            },
        )
        .unwrap();
        let gw = crate::gateway_tauri::GatewayTauriState::new(
            tmp.path().to_path_buf(),
            "com.kaya.test.route.legacy".into(),
        );
        let _endpoint = gw.start_live_listener_for_test().await.unwrap();

        // legacy + 空 base_url → 配置引导错误(旧行为,回归护栏)。
        let opts = chat_options_with_provider(None, "deepseek-v4-flash", false, None);
        let err = resolve_chat_gateway_route_with_state(&gw, &opts, Region::Cn, false, None, None)
            .await
            .expect_err("legacy 空 base_url 必须 fail-closed");
        assert!(err.contains("Base URL"), "实际 {err}");

        // legacy + base_url → 归一化(去尾斜杠 + 补 /v1)。
        let opts = chat_options_with_provider(
            Some(" https://api.deepseek.com/ "),
            "deepseek-v4-flash",
            false,
            None,
        );
        let resolved =
            resolve_chat_gateway_route_with_state(&gw, &opts, Region::Cn, false, None, None)
                .await
                .expect("legacy 有 base_url 必须成功");
        assert!(resolved.target.is_none(), "legacy 不得产出 provider 路由");
        assert_eq!(resolved.base_url, "https://api.deepseek.com/v1");

        // 内置:即使带了 provider_id 也走内置(use_builtin_chat 优先),
        // 端点恒 yunhou origin。
        let opts = chat_options_with_provider(None, "", true, Some("p_00000001"));
        let refresher: kaya_core::llm::yunhou_chat::TokenRefresher =
            Arc::new(|_| Box::pin(async { Ok("jwt-unused".to_string()) }));
        let resolved = resolve_chat_gateway_route_with_state(
            &gw,
            &opts,
            Region::Cn,
            false,
            Some(refresher),
            None,
        )
        .await
        .expect("内置必须成功");
        assert!(resolved.target.is_none(), "内置不得产出 provider 路由");
        assert_eq!(resolved.base_url, "https://www.yunhouai.com");

        gw.stop_live_listener_for_test().await;
    }

    /// llm_decide 的 provider_id wire 形状(snake_case;缺省 None)。
    #[test]
    fn decide_args_provider_id_snake_case_and_default() {
        let json = r#"{
            "state_text": "s",
            "questions": [{"id": "q1", "instruction": "选", "options": ["a", "b"]}],
            "options": {
                "model": "kimi-for-coding",
                "thinking_enabled": false,
                "provider_id": "p_00000001"
            }
        }"#;
        let args: DecideArgs = serde_json::from_str(json).expect("provider_id payload");
        assert_eq!(args.options.provider_id.as_deref(), Some("p_00000001"));

        let legacy = r#"{
            "state_text": "s",
            "questions": [{"id": "q1", "instruction": "选"}],
            "options": {"model": "m", "thinking_enabled": false, "api_key": "k"}
        }"#;
        let args: DecideArgs = serde_json::from_str(legacy).expect("legacy payload");
        assert!(args.options.provider_id.is_none(), "缺省必须 None");

        // camelCase tripwire。
        let camel = r#"{
            "state_text": "s",
            "questions": [{"id": "q1", "instruction": "选"}],
            "options": {"model": "m", "thinking_enabled": false, "providerId": "p_1"}
        }"#;
        let args: DecideArgs = serde_json::from_str(camel).expect("camelCase payload");
        assert!(args.options.provider_id.is_none());
    }

    #[test]
    fn chat_args_optional_fields_default_to_none() {
        // reasoning_model / scrub_level / base_url are Option<>; the JS
        // wrapper can also omit api_key-less shapes for audit-judge calls.
        // Round-trip a minimal payload to make sure missing optionals still work.
        let json = r#"{
            "conversation_id": "c_test_2",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            }
        }"#;
        let parsed: ChatArgs = serde_json::from_str(json).expect("minimal payload");
        assert!(parsed.options.reasoning_model.is_none());
        assert!(parsed.options.base_url.is_none());
        assert!(parsed.options.scrub_level.is_none());
        assert!(!parsed.options.thinking_enabled);
        // v20: locale defaults to ZhCn when omitted (legacy pre-v20 client).
        assert_eq!(parsed.options.locale, Locale::ZhCn);
        // model picker(2026-09-28):builtin_model 缺省 None(跟随默认)。
        assert!(parsed.options.builtin_model.is_none());
    }

    /// model picker(2026-09-28):老 client payload 不带 `builtin_model`
    /// → None(跟随服务端默认,请求体无 model 字段,行为与 picker 之前
    /// 逐字节一致);显式值正确反序列化(snake_case wire)。
    #[test]
    fn chat_args_builtin_model_defaults_to_none() {
        let json = r#"{
            "conversation_id": "c_picker",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k",
                "use_builtin_chat": true,
                "builtin_model": "kimi-k2"
            }
        }"#;
        let parsed: ChatArgs = serde_json::from_str(json).expect("payload with builtin_model");
        assert_eq!(parsed.options.builtin_model.as_deref(), Some("kimi-k2"));
    }

    /// Phase 3 Task 5:provider_id 走 snake_case;老 payload(无该字段)
    /// 兼容(None = 旧路径逐字不变);伪造前端 api_key / base_url 与
    /// provider_id 同时出现时反序列化成功(忽略行为在
    /// 统一网关的模型库路由解析 —— 它根本不接受这两个入参)。
    #[test]
    fn chat_args_provider_id_snake_case_and_legacy_compat() {
        // 库 provider payload 的**真实形状**(前端 providerOptionsWire:
        // api_key / base_url 整键省略)—— review C1 配套回归:缺 api_key
        // 必须能反序列化(此前无 serde default → 主路径整个不可达)。
        let json = r#"{
            "conversation_id": "c_provider",
            "user_text": "x",
            "options": {
                "model": "kimi-for-coding",
                "thinking_enabled": false,
                "provider_id": "p_00000001"
            }
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("库 provider payload(无 api_key)必须可反序列化");
        assert_eq!(
            parsed.options.provider_id.as_deref(),
            Some("p_00000001"),
            "provider_id 必须按 snake_case 反序列化"
        );
        assert!(parsed.options.api_key.is_empty(), "省略 → 空串占位");
        assert!(parsed.options.base_url.is_none());

        // 伪造值同 payload(防御纵深:wire 层照单全收,解析层忽略 ——
        // 忽略行为由 resolve_chat_route 的签名与 provider_chat 测试锁定)。
        let json = r#"{
            "conversation_id": "c_provider",
            "user_text": "x",
            "options": {
                "model": "kimi-for-coding",
                "thinking_enabled": false,
                "api_key": "forged-key",
                "base_url": "https://forged.example/v1",
                "provider_id": "p_00000001"
            }
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("provider_id payload must deserialize");
        assert_eq!(
            parsed.options.provider_id.as_deref(),
            Some("p_00000001"),
            "provider_id 必须按 snake_case 反序列化"
        );

        // 老 client:无 provider_id → None(旧路径)。
        let legacy = r#"{
            "conversation_id": "c_legacy",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k",
                "base_url": "https://api.deepseek.com/v1"
            }
        }"#;
        let parsed: ChatArgs = serde_json::from_str(legacy).expect("legacy payload");
        assert!(
            parsed.options.provider_id.is_none(),
            "缺省必须 None(旧路径逐字不变)"
        );

        // camelCase tripwire:providerId 不得被识别(仍是未知键)。
        let camel = r#"{
            "conversation_id": "c_camel",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k",
                "providerId": "p_00000001"
            }
        }"#;
        let parsed: ChatArgs = serde_json::from_str(camel).expect("camelCase payload");
        assert!(
            parsed.options.provider_id.is_none(),
            "providerId 不得被识别为 provider_id(camelCase tripwire)"
        );
    }

    /// 快速决策层(2026-09-22,Phase 1-b):老 client payload 不带
    /// `decision_enabled` 字段 → `#[serde(default)]` 兜底 false,行为与
    /// 旧版一致(不做入口路由,永远走完整回合)。显式 true 也要正确
    /// 反序列化。
    #[test]
    fn chat_args_decision_enabled_defaults_false() {
        let json = r#"{
            "conversation_id": "c_decision_legacy",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            }
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("legacy payload without decision_enabled");
        assert!(
            !parsed.options.decision_enabled,
            "decision_enabled must default to false"
        );

        let json_on = r#"{
            "conversation_id": "c_decision_on",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k",
                "decision_enabled": true
            }
        }"#;
        let parsed_on: ChatArgs =
            serde_json::from_str(json_on).expect("payload with decision_enabled=true");
        assert!(parsed_on.options.decision_enabled);
    }

    /// 终审 m1(2026-09-22):入口路由前置判定 —— host 回合(已过 coding
    /// 语义闸)与开关关闭都不路由;只有「开关开 + 用户回合」才过
    /// route_entry。锁死真值表,防回退成只看 decision_enabled。
    /// v2.4.2(2026-09-25):新增第三格 —— 会话尾部有工具活动时不路由
    /// (工具密集型任务中途的短回复极易被误判瘦身)。
    #[test]
    fn should_route_entry_truth_table() {
        assert!(
            should_route_entry(true, false, false),
            "开关开 + 用户回合 + 无近期工具活动 → 路由"
        );
        assert!(
            !should_route_entry(true, true, false),
            "host 回合不得再被路由(可能瘦身成无工具回合)"
        );
        assert!(
            !should_route_entry(false, false, false),
            "开关关闭 → 不路由"
        );
        assert!(!should_route_entry(false, true, false));
        assert!(
            !should_route_entry(true, false, true),
            "会话尾部有工具活动 → 不路由(v2.4.2 事故修复)"
        );
        assert!(!should_route_entry(true, true, true));
        assert!(!should_route_entry(false, false, true));
        assert!(!should_route_entry(false, true, true));
    }

    /// v2.4.2(2026-09-25):has_recent_tool_activity —— 末尾一条(刚 append
    /// 的本轮 user 消息)不参与;窗口内任一 assistant tool_calls 或
    /// role=Tool 命中即 true;窗口外(>6 条前)的旧工具活动不命中。
    #[test]
    fn has_recent_tool_activity_window_semantics() {
        use kaya_core::llm::types::{Message, Role, ToolCall, ToolCallStatus};
        let mk = |id: &str, role: Role, with_calls: bool| Message {
            turn_identity: None,
            images: vec![],
            id: id.into(),
            role,
            content: "x".into(),
            reasoning: None,
            tool_calls: if with_calls {
                Some(vec![ToolCall {
                    id: "tc".into(),
                    name: "terminal_read".into(),
                    args: serde_json::json!({}),
                    status: ToolCallStatus::Done,
                    output: None,
                    output_full: None,
                    output_truncated: None,
                    redactions: None,
                    error: None,
                    started_at: 0,
                    finished_at: None,
                }])
            } else {
                None
            },
            tool_call_id: None,
            created_at: 0,
        };
        let user = |id: &str| mk(id, Role::User, false);

        // 空历史 / 只有本轮 user 消息 → false
        assert!(!has_recent_tool_activity(&[]));
        assert!(!has_recent_tool_activity(&[user("u1")]));

        // 窗口内 assistant 带 tool_calls → true(末尾 user 消息不算)
        let msgs = vec![
            user("u0"),
            mk("a1", Role::Assistant, true),
            user("u1"),
            user("u2"), // 本轮消息
        ];
        assert!(has_recent_tool_activity(&msgs));

        // 窗口内 role=Tool → true
        let msgs = vec![mk("t1", Role::Tool, false), user("u1"), user("u2")];
        assert!(has_recent_tool_activity(&msgs));

        // 工具活动在窗口(6 条)之外 → false
        let mut msgs = vec![mk("a0", Role::Assistant, true)];
        for i in 0..7 {
            msgs.push(user(&format!("u{i}")));
        }
        assert!(!has_recent_tool_activity(&msgs));

        // 纯文本会话 → false
        let msgs = vec![user("u0"), mk("a1", Role::Assistant, false), user("u1")];
        assert!(!has_recent_tool_activity(&msgs));
    }

    /// 终审 M2(2026-09-22):llm_decide 的 state_text 经
    /// guard_decide_state_text 后才进 decide —— secret 被 redact、
    /// 超长被截断,与 llm_chat 入口同款 Strict backstop。锁 helper 的
    /// 确定性行为(llm_decide 调它,改回直传原文这里立刻红)。
    #[test]
    fn decide_state_text_guard_redacts_secrets_and_truncates() {
        let secret = format!("sk-{}", "a".repeat(40));
        let input = format!("画面摘要:export KEY={secret}");
        let guarded = guard_decide_state_text(&input);
        assert!(
            !guarded.contains(&secret),
            "secret 必须被 redact,got: {guarded}"
        );
        assert!(guarded.contains("[REDACTED"));

        // 截断:>32KiB 的输入必须压到 32KiB 上限内(UTF-8 字节,不切半
        // 个字符)。
        let long = "界".repeat(20_000); // 60_000 字节 > 32KiB
        let guarded_long = guard_decide_state_text(&long);
        assert!(guarded_long.len() <= 32 * 1024);
    }

    /// 终审 M1(2026-09-22)锚点:llm_chat 的入口路由传的是
    /// safe_user_text(user_input_guard 产物),不是 args.user_text 原文。
    /// 命令级无法注入 mock client(client 由 options 内部构造),这里的
    /// 锁法是:kaya-core 侧 route_entry 逐字节透传契约由
    /// decide.rs::route_entry_forwards_user_text_verbatim 锁定,本测试
    /// 从守卫侧锁「guard 产物 ≠ 含 secret 的原文」—— 两端合起来保证
    /// 路由请求看到的是脱敏文本。
    #[test]
    fn route_entry_input_is_guarded_text_not_raw() {
        let secret = format!("sk-{}", "b".repeat(40));
        let raw = format!("帮我看看 export OPENAI_API_KEY={secret} 为什么报错");
        let guarded = kaya_core::llm::user_input_guard::apply_user_input_guard(
            &raw,
            kaya_core::llm::scrub::ScrubLevel::Strict,
        )
        .text;
        assert!(raw.contains(&secret), "前置:原文必须含 secret");
        assert!(
            !guarded.contains(&secret),
            "路由输入(guard 产物)不得含 secret,got: {guarded}"
        );
    }

    /// 快速决策层(2026-09-22,Phase 1-c):llm_decide 的 wire 格式锁 ——
    /// 与 chat_args_deserializes_js_payload 同模式:JS 形态的 snake_case
    /// payload 反序列化成功;questions 的 options 缺省 → None(→ Noul
    /// 是否概率题),带 options → Choice。options 与 llm_chat 是同一份
    /// ChatOptions(client 构造口径完全一致)。
    #[test]
    fn decide_args_deserializes_js_payload() {
        let json = r#"{
            "state_text": "事件类型:idle\nagent:kimi-code\n画面摘要:task done",
            "questions": [
                { "id": "worth_notify", "instruction": "值得立即打断用户吗" },
                { "id": "category", "instruction": "选一类", "options": ["progress", "noise"] }
            ],
            "options": {
                "model": "deepseek-v4-flash",
                "thinking_enabled": false,
                "api_key": "sk-test",
                "use_builtin_chat": false
            }
        }"#;
        let parsed: DecideArgs = serde_json::from_str(json)
            .expect("snake_case JS payload must deserialize into DecideArgs");
        assert_eq!(
            parsed.state_text,
            "事件类型:idle\nagent:kimi-code\n画面摘要:task done"
        );
        assert_eq!(parsed.questions.len(), 2);
        assert_eq!(parsed.questions[0].id, "worth_notify");
        assert_eq!(parsed.questions[0].instruction, "值得立即打断用户吗");
        assert!(
            parsed.questions[0].options.is_none(),
            "options 缺省 → None(Noul 是否概率题)"
        );
        assert_eq!(parsed.questions[1].id, "category");
        assert_eq!(
            parsed.questions[1].options.as_deref(),
            Some(&["progress".to_string(), "noise".to_string()][..]),
            "带 options → Choice"
        );
        assert_eq!(parsed.options.model, "deepseek-v4-flash");
        assert!(!parsed.options.use_builtin_chat);
    }

    /// 与 chat_args_rejects_camel_case_payload 同模式的 tripwire:
    /// stateText / thinkingEnabled 等 camelCase 形态必须拒绝 —— Tauri 2
    /// 不做参数大小写转换,DecideArgs 也不带 rename_all;若未来有人加
    /// 上 camelCase rename,本测试必须大声失败(wire 双端同步漂移事故
    /// 的同一道防线)。
    #[test]
    fn decide_args_rejects_camel_case_payload() {
        let json = r#"{
            "stateText": "x",
            "questions": [{ "id": "q", "instruction": "i" }],
            "options": { "model": "m", "thinkingEnabled": false, "apiKey": "k" }
        }"#;
        let res: Result<DecideArgs, _> = serde_json::from_str(json);
        assert!(
            res.is_err(),
            "camelCase payload must NOT deserialize into DecideArgs"
        );
    }

    /// i18n wire format tripwire (spec 2026-07-04-i18n §4 row 8):
    /// `locale` field deserializes from kebab-case variants "zh-CN" / "en"
    /// (the same shape frontend `llmClient.ts` ships). Locks the kebab-case
    /// rename — if someone flips `Locale`'s serde rename to snake_case
    /// ("zh_cn") or camelCase, this test fails loudly so the wire format
    /// doesn't drift between frontend TS enum and Rust enum.
    #[test]
    fn chat_args_locale_field_deserializes_kebab_case() {
        // English client
        let json = r#"{
            "conversation_id": "c_locale_en",
            "user_text": "hi",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k",
                "locale": "en"
            }
        }"#;
        let parsed: ChatArgs = serde_json::from_str(json).expect("en locale");
        assert_eq!(parsed.options.locale, Locale::En);

        // Chinese client (default)
        let json_zh = r#"{
            "conversation_id": "c_locale_zh",
            "user_text": "hi",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k",
                "locale": "zh-CN"
            }
        }"#;
        let parsed_zh: ChatArgs = serde_json::from_str(json_zh).expect("zh-CN locale");
        assert_eq!(parsed_zh.options.locale, Locale::ZhCn);

        // camelCase MUST fail (consistent with chat_args_rejects_camel_case_payload)
        let json_camel = r#"{
            "conversation_id": "c_locale_camel",
            "user_text": "hi",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k",
                "locale": "zhCn"
            }
        }"#;
        let result: Result<ChatArgs, _> = serde_json::from_str(json_camel);
        assert!(result.is_err(), "camelCase zhCn must NOT deserialize");
    }

    /// Round-3 fix 回归保护:老 client(LLM 后端 Rust 化之前的版本)发
    /// 的 payload 不带 `chat_session_id` / `debug_capture`。不能让
    /// 升级后用户的旧 client 把 llm_chat 整条炸掉 —— 这两个字段
    /// 必须 `#[serde(default)]` 兜底,debug_capture 默认 false(不出
    /// debug 写盘,行为跟 Rust 化前一致)。
    #[test]
    fn chat_args_missing_debug_fields_default_safely() {
        let json = r#"{
            "conversation_id": "c_test_legacy",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            }
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("legacy payload must still deserialize");
        assert_eq!(parsed.chat_session_id, "");
        assert!(parsed.resume_fingerprint.is_none());
        assert!(!parsed.debug_capture, "debug_capture must default to false");
        assert_eq!(parsed.inline_optimize_attempt_id, None);
        assert_eq!(parsed.turn_id, None, "老 client 不带身份 → None");
        // 2026-08-17 coding 模式总闸:老 client 不带 coding_mode 字段
        // 必须 fail closed —— 默认不注册 terminal_write。
        assert!(
            !parsed.coding_mode,
            "coding_mode must default to false (fail closed)"
        );
        assert!(!parsed.read_only_report, "老 client 缺省必须是普通完整回合");
    }

    #[test]
    fn chat_args_coding_mode_deserializes_explicit_values() {
        // 总闸 wire 字段锁:true/false 显式值都要正确反序列化。
        // 前端 llmClient 恒发 coding_mode(?? false),这里锁住字段名
        // snake_case 不被改回 camelCase 的同类事故。
        let base = |v: bool| {
            format!(
                r#"{{
            "conversation_id": "c_cm",
            "user_text": "x",
            "options": {{ "model": "m", "thinking_enabled": false, "api_key": "k" }},
            "coding_mode": {v}
        }}"#
            )
        };
        let on: ChatArgs = serde_json::from_str(&base(true)).expect("true must deserialize");
        assert!(on.coding_mode);
        let off: ChatArgs = serde_json::from_str(&base(false)).expect("false must deserialize");
        assert!(!off.coding_mode);
    }

    #[test]
    fn chat_args_read_only_report_uses_snake_case_and_ignores_camel_case() {
        let json = r#"{
            "conversation_id": "c_readonly",
            "user_text": "x",
            "options": { "model": "m", "thinking_enabled": false, "api_key": "k" },
            "read_only_report": true
        }"#;
        let parsed: ChatArgs = serde_json::from_str(json).expect("snake_case read_only_report");
        assert!(parsed.read_only_report);

        let camel = json.replace("read_only_report", "readOnlyReport");
        let parsed: ChatArgs = serde_json::from_str(&camel).expect("未知 camel 键按旧 client 忽略");
        assert!(!parsed.read_only_report, "不得新增 camelCase 兼容层");
    }

    /// 回合身份 wire 字段(2026-10-24,PR #131 Task 2;2026-10-25 Task 4 补
    /// fixture):`turn_id` / `inline_optimize_attempt_id` 是 `ChatArgs` 顶层
    /// 的内层 snake_case 键(前端 `llmClient.ts` 恒发),桌面装饰器直接取它们
    /// 作为本回合身份。这里锁住三件事:
    ///   ① 显式值正确反序列化 —— 字段名被改成 camelCase 时本断言先红;
    ///   ② 缺键 → `None`(老 client / 手工 fixture 不破,装饰器不补身份);
    ///   ③ camelCase 身份键**静默不读取**(serde 忽略未知字段)—— 这类
    ///      漂移不会报错,只能靠本断言抓(目前**无** `deny_unknown_fields`)。
    #[test]
    fn chat_args_turn_identity_fields_deserialize_and_ignore_camel_case() {
        let json = r#"{
            "conversation_id": "c_identity",
            "user_text": "hi",
            "options": { "model": "m", "thinking_enabled": false, "api_key": "k" },
            "turn_id": "turn-abc-1",
            "inline_optimize_attempt_id": "attempt-abc"
        }"#;
        let parsed: ChatArgs = serde_json::from_str(json).expect("identity payload");
        assert_eq!(parsed.turn_id.as_deref(), Some("turn-abc-1"));
        assert_eq!(
            parsed.inline_optimize_attempt_id.as_deref(),
            Some("attempt-abc")
        );

        let camel = r#"{
            "conversation_id": "c_identity",
            "user_text": "hi",
            "options": { "model": "m", "thinking_enabled": false, "api_key": "k" },
            "turnId": "turn-abc-1",
            "inlineOptimizeAttemptId": "attempt-abc"
        }"#;
        let parsed: ChatArgs = serde_json::from_str(camel).expect("camel 身份键被忽略");
        assert_eq!(parsed.turn_id, None, "camelCase turnId 不得被读取");
        assert_eq!(
            parsed.inline_optimize_attempt_id, None,
            "camelCase inlineOptimizeAttemptId 不得被读取"
        );
    }

    #[test]
    fn chat_args_rejects_camel_case_payload() {
        // Tripwire: if someone flips the convention back to camelCase
        // (the historical bug that produced "启动失败: undefined"), this
        // test MUST fail loudly. Do not weaken it by adding
        // `#[serde(rename_all = "camelCase")]` to ChatArgs / ChatOptions
        // — that would silently re-introduce the case-mismatch trap the
        // e2e shim is built to mirror.
        let json = r#"{
            "conversationId": "c_test_3",
            "userText": "x",
            "options": {
                "model": "m",
                "reasoningModel": null,
                "thinkingEnabled": false,
                "apiKey": "k"
            }
        }"#;
        let res: Result<ChatArgs, _> = serde_json::from_str(json);
        assert!(
            res.is_err(),
            "camelCase payload must NOT deserialize; if this test starts \
             passing, the wire format drifted back to camelCase and the \
             '启动失败: undefined' bug is back."
        );
    }

    /// 任务清单快照字段(runAgent 每次 turn 透传 store.tasks 投影,
    /// 喂给 per-turn 注册的 task_list 只读工具)。锁 wire 格式:
    /// ChatArgs 顶层 `tasks`(与 chat_session_id 同级,不在 options
    /// 里);`#[serde(default)]` 兜底老 client → 空清单。
    #[test]
    fn chat_args_tasks_field_deserializes_and_defaults_to_empty() {
        let json = r#"{
            "conversation_id": "c_tasks",
            "user_text": "有哪些待办",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            },
            "tasks": [
                { "title": "买牛奶", "completed": false },
                { "title": "写报告", "completed": true, "in_progress": false, "folder": "工作" },
                { "title": "写周报", "in_progress": true }
            ]
        }"#;
        let parsed: ChatArgs = serde_json::from_str(json).expect("tasks payload must deserialize");
        assert_eq!(parsed.tasks.len(), 3);
        assert_eq!(parsed.tasks[0].title, "买牛奶");
        assert!(!parsed.tasks[0].completed);
        assert!(parsed.tasks[1].completed);
        // 2026-09-21 跨 Agent ToDoList 重设计:folder 随 tasks 还原恢复
        // (只带文件夹名字);无 folder 键 → None。
        assert_eq!(parsed.tasks[0].folder, None);
        assert_eq!(parsed.tasks[1].folder.as_deref(), Some("工作"));
        assert_eq!(parsed.tasks[2].folder, None);
        // v36: in_progress 三态;缺省 → false(老 client 快照兜底)。
        assert!(!parsed.tasks[1].in_progress);
        assert!(parsed.tasks[2].in_progress);
        assert!(!parsed.tasks[2].completed);

        // 老 client 不带 tasks 字段 → 空清单(task_list 工具回答「清单为空」)。
        let legacy = r#"{
            "conversation_id": "c_tasks_legacy",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            }
        }"#;
        let parsed_legacy: ChatArgs =
            serde_json::from_str(legacy).expect("legacy payload must still deserialize");
        assert!(parsed_legacy.tasks.is_empty());
    }

    /// 定时任务快照字段(2026-09-02 schedule_manage;runAgent 每次 turn
    /// 透传 store.schedules 投影,喂给 per-turn 注册的 schedule_manage
    /// 工具)。锁 wire 格式:ChatArgs 顶层 `schedules`(与 tasks 同级,
    /// snake_case);`#[serde(default)]` 兜底老 client → 空快照。
    /// camelCase 拒绝由 `chat_args_rejects_camel_case_payload` 顶层
    /// payload tripwire 统一覆盖(非逐字段),此处不再重复。
    #[test]
    fn chat_args_schedules_field_deserializes_and_defaults_to_empty() {
        let json = r#"{
            "conversation_id": "c_schedules",
            "user_text": "我有哪些定时任务",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            },
            "schedules": [
                { "id": "s1", "prompt": "每分钟发 hello", "kind": "interval",
                  "interval_minutes": 1, "enabled": true, "run_count": 3, "max_runs": 10 },
                { "id": "s2", "prompt": "每天早报", "kind": "daily", "daily_time": "9:00",
                  "last_run_at": 1756800000000 }
            ]
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("schedules payload must deserialize");
        assert_eq!(parsed.schedules.len(), 2);
        assert_eq!(parsed.schedules[0].id, "s1");
        assert_eq!(parsed.schedules[0].prompt, "每分钟发 hello");
        assert_eq!(parsed.schedules[0].kind, "interval");
        assert_eq!(parsed.schedules[0].interval_minutes, Some(1));
        assert!(parsed.schedules[0].enabled);
        assert_eq!(parsed.schedules[0].run_count, Some(3));
        assert_eq!(parsed.schedules[0].max_runs, Some(10));
        // 可选字段缺省 → None / false(老 client 快照兜底)。
        assert_eq!(parsed.schedules[1].daily_time.as_deref(), Some("9:00"));
        assert!(parsed.schedules[1].interval_minutes.is_none());
        assert!(!parsed.schedules[1].enabled);
        assert_eq!(parsed.schedules[1].last_run_at, Some(1756800000000));
        assert!(parsed.schedules[1].run_count.is_none());
        assert!(parsed.schedules[1].max_runs.is_none());

        // 老 client 不带 schedules 字段 → 空快照(schedule_manage list
        // 如实回答「没有定时任务」)。
        let legacy = r#"{
            "conversation_id": "c_schedules_legacy",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            }
        }"#;
        let parsed_legacy: ChatArgs =
            serde_json::from_str(legacy).expect("legacy payload must still deserialize");
        assert!(parsed_legacy.schedules.is_empty());
    }

    /// 任务队列快照字段(2026-09-19 task_queue;runAgent 每次 turn 透传
    /// store.taskQueue 投影,喂给 per-turn 注册的 task_queue 工具的 list
    /// 分支;report 按 item_id 引用,所以投影**带 id**)。锁 wire 格式:
    /// ChatArgs 顶层 `queue_snapshot`(与 tasks / schedules 同级,
    /// snake_case);`#[serde(default)]` 兜底老 client → 空队列。
    #[test]
    fn chat_args_queue_snapshot_field_deserializes_and_defaults_to_empty() {
        let json = r#"{
            "conversation_id": "c_queue",
            "user_text": "队列里有什么任务",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            },
            "queue_snapshot": [
                { "id": "q_1", "seq": 1, "title": "联调登录页", "brief": "b",
                  "state": "pending", "target_agent_id": "kimi-code", "target_pane_id": "p_1" },
                { "id": "q_2", "seq": 2, "title": "写验收脚本", "brief": "b",
                  "state": "running", "target_agent_id": "codex" }
            ]
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("queue_snapshot payload must deserialize");
        assert_eq!(parsed.queue_snapshot.len(), 2);
        assert_eq!(parsed.queue_snapshot[0].id, "q_1");
        assert_eq!(parsed.queue_snapshot[0].seq, 1);
        assert_eq!(parsed.queue_snapshot[0].title, "联调登录页");
        // state 三态枚举(2026-09-21 重设计:pending | running | failed)。
        assert_eq!(
            parsed.queue_snapshot[0].state,
            kaya_core::llm::tools::task_queue::QueueItemState::Pending
        );
        assert_eq!(parsed.queue_snapshot[0].target_agent_id, "kimi-code");
        assert_eq!(
            parsed.queue_snapshot[0].target_pane_id.as_deref(),
            Some("p_1")
        );
        // target_pane_id 缺省 → None(可选字段兜底)。
        assert!(parsed.queue_snapshot[1].target_pane_id.is_none());

        // 老 client 不带 queue_snapshot 字段 → 空队列(task_queue list
        // 如实回答「任务队列为空」)。
        let legacy = r#"{
            "conversation_id": "c_queue_legacy",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            }
        }"#;
        let parsed_legacy: ChatArgs =
            serde_json::from_str(legacy).expect("legacy payload must still deserialize");
        assert!(parsed_legacy.queue_snapshot.is_empty());
        assert!(parsed_legacy.queue_item_ids.is_empty());
    }

    #[test]
    fn chat_args_host_queue_item_ids_keep_order_and_reject_nonhost_metadata() {
        let mut value = serde_json::json!({
            "conversation_id":"c_queue", "user_text":"[host] inspect task_ref_1",
            "options":{"model":"m","thinking_enabled":false,"api_key":"k"},
            "host_turn":true,
            "queue_snapshot":[
                {"id":"q_1","seq":1,"title":"one","brief":"b","state":"running","target_agent_id":"kimi-code"},
                {"id":"0733ef50-8261-4723-8829-22c3f8321637","seq":2,"title":"two","brief":"b","state":"failed","target_agent_id":"kimi-code"}
            ],
            "queue_item_ids":["0733ef50-8261-4723-8829-22c3f8321637","q_1"]
        });
        let args: ChatArgs = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(
            args.queue_item_ids,
            ["0733ef50-8261-4723-8829-22c3f8321637", "q_1"]
        );
        assert!(kaya_core::llm::tools::task_queue::validate_queue_item_ids(
            args.host_turn,
            &args.queue_item_ids,
            &args.queue_snapshot
        )
        .is_ok());
        value["host_turn"] = serde_json::json!(false);
        let args: ChatArgs = serde_json::from_value(value).unwrap();
        assert!(kaya_core::llm::tools::task_queue::validate_queue_item_ids(
            args.host_turn,
            &args.queue_item_ids,
            &args.queue_snapshot
        )
        .is_err());
    }

    /// must_reply 字段(2026-09-29 复审 #3,spec §1.5):锁 wire 格式 —
    /// ChatArgs 顶层 `must_reply`(与 host_turn 同级,不在 options 里),
    /// `#[serde(default)]` 兜底老 client = false(host 回合可静默,
    /// 行为与之前一致)。
    #[test]
    fn chat_args_must_reply_field_deserializes_and_defaults_to_false() {
        let json = r#"{
            "conversation_id": "c_must_reply",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            },
            "host_turn": true,
            "must_reply": true
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("must_reply payload must deserialize");
        assert!(parsed.host_turn);
        assert!(parsed.must_reply);

        // 老 client 不带 must_reply → false(可静默)。
        let legacy = r#"{
            "conversation_id": "c_must_reply_legacy",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            },
            "host_turn": true
        }"#;
        let parsed_legacy: ChatArgs =
            serde_json::from_str(legacy).expect("legacy payload must still deserialize");
        assert!(parsed_legacy.host_turn);
        assert!(!parsed_legacy.must_reply);
    }

    /// display_content 字段(2026-10-07,IM 镜像降噪 ①):锁 wire 格式 —
    /// ChatArgs 顶层 `display_content`(与 host_turn 同级),
    /// `#[serde(default)]` 兜底老 client → None(UserEcho 回显 content
    /// 全文,行为与之前一致)。
    #[test]
    fn chat_args_display_content_field_deserializes_and_defaults_to_none() {
        let json = r#"{
            "conversation_id": "c_dc",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            },
            "host_turn": true,
            "display_content": "Claude Code #1 在等待输入"
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("display_content payload must deserialize");
        assert_eq!(
            parsed.display_content.as_deref(),
            Some("Claude Code #1 在等待输入")
        );

        // 老 client 不带 → None。
        let legacy = r#"{
            "conversation_id": "c_dc_legacy",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            }
        }"#;
        let parsed_legacy: ChatArgs =
            serde_json::from_str(legacy).expect("legacy payload must still deserialize");
        assert!(parsed_legacy.display_content.is_none());
    }

    /// interaction_notice 字段(2026-10-07,IM 镜像降噪 ②):锁 wire 格式 —
    /// ChatArgs 顶层 `interaction_notice`(与 host_turn 同级),内层
    /// tab_id / kind 全 snake_case;`#[serde(default)]` 兜底老 client →
    /// None(无 pending_notify 去重,行为与之前一致)。
    #[test]
    fn chat_args_interaction_notice_field_deserializes_and_defaults_to_none() {
        let json = r#"{
            "conversation_id": "c_in",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            },
            "host_turn": true,
            "interaction_notice": { "tab_id": "tab-9", "kind": "waiting" }
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("interaction_notice payload must deserialize");
        let notice = parsed.interaction_notice.expect("notice must parse");
        assert_eq!(notice.tab_id, "tab-9");
        assert_eq!(notice.kind, "waiting");

        // 老 client 不带 → None。
        let legacy = r#"{
            "conversation_id": "c_in_legacy",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            }
        }"#;
        let parsed_legacy: ChatArgs =
            serde_json::from_str(legacy).expect("legacy payload must still deserialize");
        assert!(parsed_legacy.interaction_notice.is_none());
    }

    /// P1 scope(2026-10-13 review round-2 修复 G):`memory_cwd` 顶层字段
    /// (前端透传活动 pane cwd,与写侧 scope 绑定同源);缺省 → None,
    /// Rust 回退 run_shell_cwd(老 client 行为不变)。
    #[test]
    fn chat_args_memory_cwd_field_deserializes_and_defaults_to_none() {
        let json = r#"{
            "conversation_id": "c_mcwd",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            },
            "memory_cwd": "/repo/a"
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("memory_cwd payload must deserialize");
        assert_eq!(parsed.memory_cwd.as_deref(), Some("/repo/a"));

        // 老 client 不带 → None(回退 run_shell_cwd,行为与之前一致)。
        let legacy = r#"{
            "conversation_id": "c_mcwd_legacy",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            }
        }"#;
        let parsed_legacy: ChatArgs =
            serde_json::from_str(legacy).expect("legacy payload must still deserialize");
        assert!(parsed_legacy.memory_cwd.is_none());

        // camelCase tripwire(口径同 chat_args_rejects_camel_case_payload /
        // memory_tauri 的 sessionId 先例):serde 默认忽略未知键而不报错,
        // 锁的是「memoryCwd 不得映射到 memory_cwd」这个行为。
        let camel = r#"{
            "conversation_id": "c_mcwd_camel",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            },
            "memoryCwd": "/repo/a"
        }"#;
        let parsed_camel: ChatArgs =
            serde_json::from_str(camel).expect("unknown camelCase key is ignored");
        assert!(
            parsed_camel.memory_cwd.is_none(),
            "camelCase memoryCwd 不得映射到 memory_cwd(snake_case wire)"
        );
    }

    /// /agents 绑定目标字段(2026-09-15,远程访问 Phase 0-C):结构化绑定
    /// 快照,绑定前缀组装下沉 kaya-core 后 wire 只传这个字段(前端不再
    /// 拼前缀文本)。锁 wire 格式:ChatArgs 顶层 `agent_target`(与
    /// tasks / host_turn 同级,不在 options 里),内层字段全 snake_case;
    /// `#[serde(default)]` 兜底老 client → None(无前缀)。
    #[test]
    fn chat_args_agent_target_field_deserializes_and_defaults_to_none() {
        let json = r#"{
            "conversation_id": "c_agent_target",
            "user_text": "把模式切成 auto",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            },
            "agent_target": {
                "tab_id": "p1",
                "agent_id": "kimi-code",
                "display_name": "Kimi Code",
                "label": "kimi pane",
                "recent_activity": { "kind": "waiting", "at_ms": 1758000000000 }
            }
        }"#;
        let parsed: ChatArgs =
            serde_json::from_str(json).expect("agent_target payload must deserialize");
        let target = parsed.agent_target.expect("agent_target present");
        assert_eq!(target.tab_id, "p1");
        assert_eq!(target.agent_id, "kimi-code");
        assert_eq!(target.display_name, "Kimi Code");
        assert_eq!(target.label, "kimi pane");
        let act = target.recent_activity.expect("recent_activity present");
        assert_eq!(act.kind, "waiting");
        assert_eq!(act.at_ms, 1_758_000_000_000);

        // 老 client 不带 agent_target 字段 → None(无前缀,行为同旧版未绑定)。
        let legacy = r#"{
            "conversation_id": "c_agent_target_legacy",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            }
        }"#;
        let parsed_legacy: ChatArgs =
            serde_json::from_str(legacy).expect("legacy payload must still deserialize");
        assert!(parsed_legacy.agent_target.is_none());

        // 内层 camelCase 必须拒绝(与顶层
        // chat_args_rejects_camel_case_payload 同一道 tripwire 的内层侧):
        // tabId 而非 tab_id → 缺 required 字段,反序列化失败。
        let camel = r#"{
            "conversation_id": "c_agent_target_camel",
            "user_text": "x",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "k"
            },
            "agent_target": {
                "tabId": "p1",
                "agentId": "kimi-code",
                "displayName": "Kimi Code",
                "label": "kimi pane"
            }
        }"#;
        assert!(
            serde_json::from_str::<ChatArgs>(camel).is_err(),
            "camelCase agent_target inner fields must NOT deserialize"
        );
    }

    #[test]
    fn extract_tasks_args_deserializes_snake_case() {
        let json = r#"{
            "user_text": "写周报 联系法务",
            "options": {
                "model": "deepseek-v4-flash",
                "thinking_enabled": false,
                "api_key": "sk-test",
                "use_builtin_chat": false
            }
        }"#;
        let parsed: ExtractTasksArgs = serde_json::from_str(json).expect("snake_case payload");
        assert_eq!(parsed.user_text, "写周报 联系法务");
        assert!(!parsed.options.use_builtin_chat);
    }

    #[test]
    fn parse_task_drafts_accepts_clean_json_array() {
        let tasks = parse_task_drafts(r#"[{"title":"写周报"},{"title":"联系法务"}]"#).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].title, "写周报");
    }

    #[test]
    fn parse_task_drafts_strips_code_fence_and_dedupes() {
        let tasks = parse_task_drafts(
            "```json\n[{\"title\":\" a \"},{\"title\":\"a\"},{\"title\":\"\"}]\n```",
        )
        .unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].title, "a");
    }

    #[test]
    fn parse_task_drafts_strips_fence_with_trailing_newline() {
        let tasks = parse_task_drafts("```json\n[{\"title\":\"a\"}]\n```\n").unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].title, "a");
    }

    #[test]
    fn parse_task_drafts_rejects_invalid() {
        assert!(parse_task_drafts("not json").is_err());
        assert!(parse_task_drafts("[]").is_err()); // 空列表 = 未提炼出任务
    }

    /// review 修复(I2):extract_once 的累计输出 cap —— 模型异常输出
    /// (无限吐 delta)必须被 64 KiB 上限中断,不能无限累积内存。
    #[test]
    fn push_extract_delta_caps_at_64k() {
        // 未达上限:正常累积
        let mut out = String::new();
        push_extract_delta(&mut out, "abc").expect("under cap");
        assert_eq!(out, "abc");

        // 单段本身超限:拒绝且不写入
        let mut out = String::new();
        let big = "x".repeat(EXTRACT_MAX_OUTPUT_BYTES + 1);
        let err = push_extract_delta(&mut out, &big).unwrap_err();
        assert!(err.contains("上限"), "cap 命中必须报错: {err}");
        assert!(out.is_empty(), "超限 delta 不得写入 out");

        // 多段累积超限:超限的那段被拒,out 停在 cap 内状态
        let mut out = String::new();
        let half = "x".repeat(EXTRACT_MAX_OUTPUT_BYTES / 2);
        push_extract_delta(&mut out, &half).unwrap();
        let err = push_extract_delta(&mut out, &"y".repeat(EXTRACT_MAX_OUTPUT_BYTES / 2 + 1))
            .unwrap_err();
        assert!(err.contains("上限"));
        assert_eq!(out.len(), EXTRACT_MAX_OUTPUT_BYTES / 2);

        // 恰好 cap:允许(边界)
        let mut out = String::new();
        push_extract_delta(&mut out, &big[..EXTRACT_MAX_OUTPUT_BYTES]).unwrap();
        assert_eq!(out.len(), EXTRACT_MAX_OUTPUT_BYTES);
    }

    // ─── 门禁 wiring 测试(2026-08-25 建立,2026-11-09 BYOK 全功能矩阵)──
    //
    // 命令本体(llm_chat)持 `AppHandle<Wry>`,`tauri::test::mock_app()`
    // 只给 `AppHandle<MockRuntime>`,无法直接调用 —— 门禁块抽成
    // `check_chat_gates`(只依赖 `State<AuthState>`),这里用 mock_app +
    // `.manage(AuthState)` 锁定 wiring:登录门 → builtin 付费门
    // (BYOK / coding 不再过付费门,2026-11-09 起 BYOK 登录即全功能)、
    // feature 标签、`entitlement:` err 前缀契约(前端 runAgent grep
    // 分流依赖此前缀)。`llm_new_conversation` 不持 AppHandle,可直接
    // 整命令调用。

    use crate::auth_state::{EntitlementSnapshot, Plan, Status};

    /// 仿 auth_tauri.rs::tests::gate_test_snapshot:status 决定
    /// has_paid_access() 结果(Expired/Cancelled → false;
    /// Active + 未来 expires → true)。
    pub(super) fn gate_snapshot(plan: Plan, status: Status) -> EntitlementSnapshot {
        let now = chrono::Utc::now();
        EntitlementSnapshot {
            user_id: "usr_gate".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan,
            status,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: Some(now + chrono::Duration::days(5)),
            subscription_expires_at: Some(now + chrono::Duration::days(5)),
            verified_at: now,
        }
    }

    #[tokio::test]
    async fn exact_stop_during_preflight_cancels_only_that_turn() {
        let state = test_llm_state();
        let conv = state.conversations.create().await;
        let (sender, mut rx) = watch::channel(false);
        let sender = Arc::new(sender);
        assert!(state
            .desktop_chat_cancellations
            .register(&conv, Some("preflight-1"), &sender));
        let (entered, during_preflight) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let preflight = tokio::spawn(async move {
            await_chat_preflight(&mut rx, async move {
                entered.send(()).unwrap();
                released.await.unwrap();
                Ok(())
            })
            .await
        });
        during_preflight.await.unwrap();
        assert!(!state
            .desktop_chat_cancellations
            .cancel(&conv, Some("another-turn")));
        assert!(!*sender.borrow());
        assert!(state
            .desktop_chat_cancellations
            .cancel(&conv, Some("preflight-1")));
        assert_eq!(
            preflight.await.unwrap(),
            Err("codex_runtime:interrupted".into())
        );
        assert!(release.send(()).is_err());
        assert!(state.conversations.messages(&conv).await.is_empty());
        assert!(state.abort_flags.lock().await.is_empty());
        let (new_sender, _) = watch::channel(false);
        let new_sender = Arc::new(new_sender);
        assert!(!state.desktop_chat_cancellations.register(
            &conv,
            Some("another-turn"),
            &new_sender
        ));
        assert!(*new_sender.borrow());
    }

    #[test]
    fn handoff_uses_explicit_display_text_without_machine_preamble() {
        let mut args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": "handoff-test", "user_text": "MACHINE NOTE\n\nHello",
            "options": { "model": "m", "thinking_enabled": false },
        }))
        .unwrap();
        assert_eq!(handoff_user_projection(&args, &args.user_text), None);
        args.visible_user_text = Some("Hello".into());
        assert_eq!(
            handoff_user_projection(&args, &args.user_text),
            Some("Hello".into())
        );
        args.host_turn = true;
        assert_eq!(handoff_user_projection(&args, &args.user_text), None);
        args.host_turn = false;
        args.inline_optimize_attempt_id = Some("inline".into());
        assert_eq!(handoff_user_projection(&args, &args.user_text), None);
        args.inline_optimize_attempt_id = None;
        args.visible_user_text = Some("unrelated text".into());
        assert_eq!(handoff_user_projection(&args, &args.user_text), None);
    }

    pub(super) fn test_llm_state() -> LLMState {
        LLMState::new(
            kaya_core::llm::conversation::ConversationStore::new(),
            kaya_core::llm::tool_registry::ToolRegistry::new(),
            Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
            "/tmp/kaya-gate-test/.kaya".to_string(),
            "/tmp/kaya-gate-test".to_string(),
            Arc::new(parking_lot::RwLock::new(
                kaya_core::llm::search_config::SearchProvidersConfig::default(),
            )),
            None,
            kaya_core::llm::policy::PolicyContext {
                home: "/tmp/kaya-gate-test".into(),
                cwd: "/tmp/kaya-gate-test/.kaya".into(),
                trusted_root: "/tmp/kaya-gate-test/.kaya".into(),
                restrict_sensitive_reads: false,
            },
            "/tmp/kaya-gate-test/.kaya".into(),
            "/bin/zsh".into(),
            8,
            102_400,
            Arc::new(std::collections::HashMap::new()),
            kaya_core::pty::new_terminal_history_store(),
            kaya_core::pty::TerminalWriterStore::new(),
            kaya_core::llm::control_grants::new_control_grant_store(),
            kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
        )
    }

    #[test]
    fn situation_injection_pure_path() {
        // 注入逻辑本体由 kaya-core 单测覆盖(Task 3);这里锁桌面接线的
        // 触发条件:coding_mode 或有绑定时才走 inject_situation。
        // 构造最小 LLMState 后断言两字段存在且可写:
        let state = test_llm_state(); // 复用本文件测试模块已有的 LLMState 构造 helper
        kaya_core::agents::state_registry::seed(
            &state.agent_state_registry,
            "t1",
            "kimi-code",
            kaya_core::agents::state_registry::AgentRunState::Busy,
            "干活".into(),
            Vec::new(),
            None,
        );
        let out = kaya_core::llm::agent_situation::inject_situation(
            &state.agent_state_registry,
            &state.situation_fingerprints,
            "conv-1",
            &[],
            "push",
            kaya_core::llm::locale::Locale::ZhCn,
        );
        assert!(out.contains("[host] 运行中 agent 态势:"));
    }

    #[tokio::test]
    async fn desktop_situation_helper_injects_local_agy_even_when_coding_mode_is_off() {
        let state = test_llm_state();
        kaya_core::agents::state_registry::seed(
            &state.agent_state_registry,
            "tab-collab",
            "kimi-code",
            kaya_core::agents::state_registry::AgentRunState::Busy,
            "busy coding".into(),
            Vec::new(),
            None,
        );
        kaya_core::agents::state_registry::seed(
            &state.agent_state_registry,
            "tab-agy",
            kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID,
            kaya_core::agents::state_registry::AgentRunState::Running,
            String::new(),
            Vec::new(),
            None,
        );
        kaya_core::agents::state_registry::set_agy_status(
            &state.agent_state_registry,
            "tab-agy",
            Some(kaya_core::pty::agy_status::AgyTurnStatus::Working),
            std::time::SystemTime::now(),
        );

        let agy_en = agy_block(&state.agent_state_registry, Locale::En);
        let non_coding = inject_desktop_turn_situation(
            &state,
            "conv-non-coding",
            &[],
            "hello",
            kaya_core::llm::locale::Locale::En,
            false,
            false,
            false,
            false,
            None,
            agy_en.clone(),
        )
        .await;
        let non_coding_model = non_coding.model_user_text();
        assert!(non_coding_model.contains("tab-agy"), "{non_coding_model}");
        assert!(non_coding_model.contains("working"), "{non_coding_model}");
        assert!(non_coding_model.contains("read-only"), "{non_coding_model}");
        assert!(
            !non_coding_model.contains("tab-collab"),
            "{non_coding_model}"
        );
        assert_eq!(non_coding.shared_user_text, "hello");

        let coding = inject_desktop_turn_situation(
            &state,
            "conv-coding",
            &[],
            "hello",
            kaya_core::llm::locale::Locale::En,
            true,
            false,
            false,
            false,
            None,
            agy_en,
        )
        .await;
        let coding_model = coding.model_user_text();
        assert!(coding_model.contains("tab-agy"), "{coding_model}");
        assert!(coding_model.contains("tab-collab"), "{coding_model}");
        assert!(
            !coding.shared_user_text.contains("tab-agy"),
            "{}",
            coding.shared_user_text
        );
        assert!(
            coding.shared_user_text.contains("tab-collab"),
            "{}",
            coding.shared_user_text
        );
        assert!(
            !should_route_entry_desktop(true, false, false, true),
            "本机存在存活 AGY 时 Native Kaya 也不得切到 slim_turn，以保持与 Codex 工具集对齐"
        );
        assert!(should_route_entry_desktop(true, false, false, false));
    }

    #[test]
    fn desktop_entry_routing_guards_coding_target_and_live_local_agents() {
        let reg = kaya_core::agents::state_registry::new_agent_state_registry();
        assert!(!has_desktop_agent_context(
            false, false, false, false, true, &reg
        ));
        assert!(should_route_entry_desktop(
            true,
            false,
            false,
            has_desktop_agent_context(false, false, false, false, true, &reg),
        ));

        for (coding, args_coding, read_only_report, has_target) in [
            (true, false, false, false),
            (false, true, false, false),
            (false, false, true, false),
            (false, false, false, true),
        ] {
            let active = has_desktop_agent_context(
                coding,
                args_coding,
                read_only_report,
                has_target,
                true,
                &reg,
            );
            assert!(active);
            assert!(!should_route_entry_desktop(true, false, false, active));
        }

        kaya_core::agents::state_registry::seed(
            &reg,
            "tab-claude",
            "claude-code",
            kaya_core::agents::state_registry::AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        let collab_active = has_desktop_agent_context(false, false, false, false, false, &reg);
        assert!(collab_active);
        assert!(!should_route_entry_desktop(
            true,
            false,
            false,
            collab_active
        ));

        let exited_reg = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &exited_reg,
            "tab-exited",
            "codex",
            kaya_core::agents::state_registry::AgentRunState::Exited,
            String::new(),
            vec![],
            None,
        );
        assert!(!has_desktop_agent_context(
            false,
            false,
            false,
            false,
            true,
            &exited_reg
        ));

        let agy_reg = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &agy_reg,
            "tab-agy",
            kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID,
            kaya_core::agents::state_registry::AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        assert!(has_desktop_agent_context(
            false, false, false, false, true, &agy_reg
        ));
        assert!(!has_desktop_agent_context(
            false, false, false, false, false, &agy_reg
        ));
    }

    #[tokio::test]
    async fn chat_gate_anonymous_rejected_at_login_gate() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let auth = app.state::<AuthState>();
        // 未登录:BYOK / 内置都必须在登录门被拒(付费门不可达)。
        for builtin in [false, true] {
            let err = check_chat_gates(&auth, builtin)
                .await
                .expect_err("未登录必须被拒");
            assert_eq!(err, "entitlement: not logged in", "got: {err}");
        }
    }

    #[tokio::test]
    async fn chat_gate_expired_builtin_rejected_with_feature_tag() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Expired));
        let auth = app.state::<AuthState>();
        let err = check_chat_gates(&auth, true)
            .await
            .expect_err("已登录非付费 + 内置模型必须被拒");
        assert!(
            err.starts_with("entitlement: subscription required"),
            "got: {err}"
        );
        assert!(err.contains("feature=builtin_chat"), "got: {err}");
    }

    #[tokio::test]
    async fn desktop_chat_paid_gate_blocks_expired_byok_and_builtin() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Trial, Status::Expired));
        let auth = app.state::<AuthState>();

        let byok_err = check_chat_gates(&auth, false)
            .await
            .expect_err("试用到期后自备模型桌面 Chat 必须被拒");
        assert!(
            byok_err.starts_with("entitlement: subscription required"),
            "got: {byok_err}"
        );
        assert!(byok_err.contains("feature=chat"), "got: {byok_err}");

        let builtin_err = check_chat_gates(&auth, true)
            .await
            .expect_err("试用到期后内置模型桌面 Chat 必须被拒");
        assert!(
            builtin_err.starts_with("entitlement: subscription required"),
            "got: {builtin_err}"
        );
        assert!(
            builtin_err.contains("feature=builtin_chat"),
            "got: {builtin_err}"
        );

        // 有效 7 天试用放行两种模型。
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Trial, Status::Active));
        assert!(check_chat_gates(&auth, false).await.is_ok());
        assert!(check_chat_gates(&auth, true).await.is_ok());
    }

    #[test]
    fn validate_chat_images_preflight_allows_builtin_images() {
        let args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": "conv_img_ok",
            "user_text": "看图",
            "options": { "model": "", "thinking_enabled": false, "use_builtin_chat": true },
            "images": [{ "mime": "image/png", "data_base64": "QUJD" }]
        }))
        .unwrap();
        assert!(validate_chat_images_preflight(&args, false).is_ok());
        assert!(validate_chat_images_preflight(&args, true).is_ok());
    }

    #[tokio::test]
    async fn build_desktop_turn_tools_keeps_all_tools_for_builtin() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let state = test_llm_state();
        let conv_id = state.conversations.create().await;
        let sink: Arc<dyn LlmEventSink> = Arc::new(RecordingSink::new());
        let mut inputs = make_tool_inputs_for_test(&state, &conv_id, true, false, sink);
        inputs.search_cfg = kaya_core::llm::search_config::SearchProvidersConfig {
            tavily: Some(kaya_core::llm::search_config::TavilyConfig {
                api_key: "tvly-test".into(),
                search_enabled: true,
                extract_enabled: true,
            }),
        };
        inputs.http = Some(Arc::new(
            kaya_core::llm::tools::tavily::client::TavilyClient::new().expect("tavily client"),
        ));
        let registry = build_desktop_turn_tools(inputs).await;
        let names = registry.names();
        for expected in kaya_core::llm::tool_registry::DESKTOP_BASE_TOOLS
            .iter()
            .chain(kaya_core::llm::tool_registry::DESKTOP_OPTIONAL_TOOLS.iter())
        {
            assert!(
                names.iter().any(|n| n == expected),
                "桌面工具集不应丢弃工具 {expected}，实际={names:?}"
            );
        }
        assert_eq!(
            names.len(),
            kaya_core::llm::tool_registry::DESKTOP_BASE_TOOLS.len()
                + kaya_core::llm::tool_registry::DESKTOP_OPTIONAL_TOOLS.len()
        );
    }

    #[tokio::test]
    async fn validate_codex_chat_preflight_accepts_builtin_route() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let tmp = tempfile::tempdir().unwrap();
        let gw = crate::gateway_tauri::GatewayTauriState::new(
            tmp.path().to_path_buf(),
            "com.kaya.test.builtin_preflight".into(),
        );
        kaya_core::gateway::config::save_config(
            tmp.path(),
            &kaya_core::gateway::config::GatewayConfig {
                port: 0,
                ..kaya_core::gateway::config::GatewayConfig::default()
            },
        )
        .unwrap();
        gw.core.set_app_log(false);
        gw.core.set_audit(false);
        gw.core.set_usage(false);
        gw.core.set_privacy(false);
        gw.start_live_listener_for_test().await.unwrap();

        let codex_runtime =
            crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().to_path_buf(),
                gw.consumer_bridge(),
            );
        let default_args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": "conv_builtin_default",
            "user_text": "hello",
            "options": { "model": "stale-byok", "thinking_enabled": false, "use_builtin_chat": true }
        }))
        .unwrap();
        let default_route = validate_codex_chat_preflight(None, &default_args, &codex_runtime, &gw)
            .await
            .expect("builtin default preflight must succeed");
        assert_eq!(
            default_route.provider_id,
            kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID
        );
        assert_eq!(default_route.model_id, "");
        assert_eq!(default_route.route.route_id, "builtin:default");
        assert!(default_route.is_limited_adapter);

        let named_args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": "conv_builtin_named",
            "user_text": "hello",
            "options": {
                "model": "",
                "thinking_enabled": true,
                "use_builtin_chat": true,
                "builtin_model": "kimi-k2"
            }
        }))
        .unwrap();
        let named_route = validate_codex_chat_preflight_inner(
            None::<&AppHandle>,
            &named_args,
            &codex_runtime,
            &gw,
            Region::Intl,
            true,
            true,
        )
        .await
        .expect("builtin named preflight must succeed");
        assert_eq!(named_route.model_id, "kimi-k2");
        assert_eq!(named_route.route.route_id, "builtin:kimi-k2");
        assert_eq!(
            named_route.route.base_url,
            crate::auth_region::users_base(Region::Intl, true)
        );

        gw.stop_live_listener_for_test().await;
    }

    /// 已登录非付费(expired)+ BYOK + coding_mode → 桌面 Chat 统一受付费/试用门禁保护，必须被拒。
    #[tokio::test]
    async fn chat_gate_expired_byok_coding_mode_rejected() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Expired));
        let auth = app.state::<AuthState>();
        let err = check_chat_gates(&auth, false)
            .await
            .expect_err("已登录非付费 + BYOK 桌面 Chat 必须被拒");
        assert!(
            err.starts_with("entitlement: subscription required"),
            "got: {err}"
        );
        assert!(err.contains("feature=chat"), "got: {err}");
    }

    /// 有效试用/订阅下 `read_only_report` 永不注册 `terminal_write` 的执行面语义不变；
    /// 过期用户无论普通回合、coding 回合还是只读汇报均被桌面 Chat 付费门拒绝。
    #[tokio::test]
    async fn read_only_report_turn_allowed_without_opening_write_surface() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Trial, Status::Active));
        let auth = app.state::<AuthState>();

        // wire 形态:前端实际会发的组合(coding_mode=false + read_only_report=true)。
        let report_args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": "conv-gate",
            "user_text": "汇报工作区状态",
            "options": { "use_builtin_chat": false, "model": "test-model", "thinking_enabled": false },
            "coding_mode": false,
            "read_only_report": true,
        }))
        .expect("read_only_report wire");
        let report_gates = turn_gates(&report_args);
        assert!(
            !report_gates.coding_tools,
            "只读汇报不得注册 terminal_write"
        );
        check_turn_gates(&auth, &report_args)
            .await
            .expect("有效试用 + 只读汇报必须放行");

        // 普通 BYOK Chat(无 coding 派生)同样放行。
        let plain_args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": "conv-gate",
            "user_text": "普通提问",
            "options": { "use_builtin_chat": false, "model": "test-model", "thinking_enabled": false },
        }))
        .expect("plain wire");
        let plain_gates = turn_gates(&plain_args);
        assert!(!plain_gates.coding_tools);
        check_turn_gates(&auth, &plain_args)
            .await
            .expect("有效试用 + 普通 BYOK Chat 必须放行");

        // coding 总闸开 → 执行面开。
        let coding_args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": "conv-gate",
            "user_text": "写一下",
            "options": { "use_builtin_chat": false, "model": "test-model", "thinking_enabled": false },
            "coding_mode": true,
        }))
        .expect("coding wire");
        let coding_gates = turn_gates(&coding_args);
        assert!(coding_gates.coding_tools);
        check_turn_gates(&auth, &coding_args)
            .await
            .expect("有效试用 + BYOK + coding 总闸必须放行");

        // raw IPC 同时打开两者 → 执行面关(coding 总闸被 read_only_report 压制)。
        let both_args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": "conv-gate",
            "user_text": "写一下",
            "options": { "use_builtin_chat": false, "model": "test-model", "thinking_enabled": false },
            "coding_mode": true,
            "read_only_report": true,
        }))
        .expect("both wire");
        let both_gates = turn_gates(&both_args);
        assert!(!both_gates.coding_tools, "只读汇报不得注册 terminal_write");

        // 试用到期后一律拒绝。
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Expired));
        assert!(check_turn_gates(&auth, &report_args).await.is_err());
        assert!(check_turn_gates(&auth, &plain_args).await.is_err());
        assert!(check_turn_gates(&auth, &coding_args).await.is_err());
    }

    #[tokio::test]
    async fn chat_gate_checks_builtin_before_coding_mode() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Expired));
        let auth = app.state::<AuthState>();
        // 内置模型 + 非付费:coding flag 不再影响判定,builtin 付费门必拒
        // (err 顺序影响前端提示文案)。
        let err = check_chat_gates(&auth, true)
            .await
            .expect_err("已登录非付费 + 内置模型必须被拒");
        assert!(err.contains("feature=builtin_chat"), "got: {err}");
    }

    #[tokio::test]
    async fn chat_gate_logged_in_expired_byok_plain_rejected() {
        // 桌面 Chat 统一付费/7 天试用门禁：expired 快照 + BYOK → 拒收。
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Expired));
        let auth = app.state::<AuthState>();
        let err = check_chat_gates(&auth, false)
            .await
            .expect_err("已登录过期 BYOK 桌面 Chat 必须被拒");
        assert!(
            err.starts_with("entitlement: subscription required"),
            "got: {err}"
        );
        assert!(err.contains("feature=chat"), "got: {err}");
    }

    #[tokio::test]
    async fn chat_gate_paid_passes_all_flag_combos() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Active));
        let auth = app.state::<AuthState>();
        for builtin in [false, true] {
            check_chat_gates(&auth, builtin)
                .await
                .expect("付费用户必须全组合放行");
        }
    }

    #[tokio::test]
    async fn new_conversation_rejects_anonymous() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        app.manage(test_llm_state());
        let auth = app.state::<AuthState>();
        let llm = app.state::<LLMState>();
        let err = llm_new_conversation(llm, auth)
            .await
            .expect_err("未登录不允许建会话");
        assert_eq!(err, "entitlement: not logged in", "got: {err}");
    }

    #[tokio::test]
    async fn new_conversation_rejects_expired_and_allows_active_trial() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        app.manage(test_llm_state());
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Trial, Status::Expired));
        let auth = app.state::<AuthState>();
        let llm = app.state::<LLMState>();
        let err = llm_new_conversation(llm.clone(), auth.clone())
            .await
            .expect_err("试用到期不允许建桌面 Chat 会话");
        assert!(
            err.starts_with("entitlement: subscription required"),
            "got: {err}"
        );
        assert!(err.contains("feature=chat"), "got: {err}");

        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Trial, Status::Active));
        let conv_id = llm_new_conversation(llm, auth)
            .await
            .expect("有效 7 天试用必须能建会话");
        assert!(!conv_id.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn new_conversation_rechecks_paid_principal_after_store_lock_wait() {
        use std::time::Duration;

        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        app.manage(test_llm_state());
        app.state::<AuthState>()
            .replace_snapshot(Some(gate_snapshot(Plan::Monthly, Status::Active)))
            .await;

        let store = app.state::<LLMState>().conversations.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let handle = tokio::runtime::Handle::current();
        let holder = std::thread::spawn(move || {
            handle.block_on(async move {
                let _ = store
                    .create_with_guard(|_| {
                        let _ = locked_tx.send(());
                        let _ = release_rx.recv();
                        Some(())
                    })
                    .await;
            });
        });
        locked_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("holder must acquire the conversation store write lock");

        let auth = app.state::<AuthState>();
        let llm = app.state::<LLMState>();
        let mut waiting = Box::pin(llm_new_conversation(llm.clone(), auth.clone()));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut waiting)
                .await
                .is_err(),
            "入口付费检查后必须停在 ConversationStore 写锁等待"
        );
        auth.replace_snapshot(Some(gate_snapshot(Plan::Monthly, Status::Expired)))
            .await;
        release_tx.send(()).unwrap();
        let err = waiting.await.expect_err("等待期间失权不得创建会话");
        assert_eq!(err, crate::codex_runtime_tauri::SWITCH_PRINCIPAL_CHANGED);
        assert_eq!(
            app.state::<LLMState>()
                .conversations
                .list_meta()
                .await
                .len(),
            1,
            "只允许持锁夹具创建的一条,不能额外插入空会话"
        );
        holder.join().unwrap();
    }

    // ─── v2.1.10 review 修复(M-cap-1):chat loop panic 兜底 ──────────

    use kaya_core::llm::agent_events::RecordingSink;

    /// panic 兜底 helper 的行为锁:补发 `chat_finished`(finish_reason=
    /// "error" + 通用内部错误文案,不含 panic payload),残留 delta 先于
    /// finish 冲出,batch loop 被停,app_log 落一行 error。
    #[tokio::test]
    async fn chat_loop_panic_fallback_emits_chat_finished_error() {
        let sink = Arc::new(RecordingSink::new());
        let emitter = LlmEventEmitter::new();
        emitter.buffer_text("m1".into(), "半截输出".into()).await;
        let batch_handle = spawn_batch_loop(sink.clone(), emitter.clone(), "c_panic".into());
        let tmp = tempfile::tempdir().unwrap();

        chat_loop_panic_fallback(
            sink.clone(),
            emitter,
            batch_handle.clone(),
            "c_panic".into(),
            tmp.path().to_path_buf(),
        )
        .await;

        let events = sink.snapshot();
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| match e {
                LlmEvent::TextDelta { .. } => "text_delta",
                LlmEvent::ChatFinished { .. } => "chat_finished",
                _ => "other",
            })
            .collect();
        // 残留 delta 先冲出,chat_finished 收尾(round-10 同序)。
        assert_eq!(kinds, ["text_delta", "chat_finished"]);
        match &events[1] {
            LlmEvent::ChatFinished {
                conversation_id,
                finish_reason,
                error,
                ..
            } => {
                assert_eq!(conversation_id, "c_panic");
                assert_eq!(finish_reason, "error");
                let err = error.as_ref().expect("error 文案必须存在");
                assert!(
                    err.contains("内部错误"),
                    "必须是通用文案(不含 panic payload 细节): {err}"
                );
            }
            other => panic!("expected ChatFinished, got {other:?}"),
        }

        // batch loop 已停(receiver drop 后 is_closed;轮询等 batch task 退出)。
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !batch_handle.is_closed() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "batch loop must stop after panic fallback"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // app_log 落了一行 error,tag "llm",事件名 chat_loop_panic。
        let log_path = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("app-") && n.ends_with(".jsonl"))
            })
            .expect("app_log 文件必须存在");
        let content = std::fs::read_to_string(log_path).unwrap();
        assert!(content.contains("chat_loop_panic"), "got: {content}");
        assert!(content.contains("c_panic"), "got: {content}");
        assert!(content.contains("\"error\""), "got: {content}");
    }

    /// 锁 spawn 点的接线形状:`AssertUnwindSafe + catch_unwind` 能兜住一个
    /// panic 的 loop future 并走进 fallback。与 `llm_chat` 的 tokio::spawn
    /// 块同构的迷你复刻 —— 若接线被改回裸 spawn,上面那个 helper 测试照样
    /// 绿,回归会静默失效,所以这里直接测「panic → 补发事件」的完整链路。
    ///
    /// 2026-10-25(PR #131 Task 4,Task 2 deferred):sink **必须**按生产形状
    /// 包一层 `IdentifiedLlmEventSink`(桌面 `llm_chat` 在 fanout 外包装后
    /// `sink_for_panic = sink.clone()` 才交给 fallback)并断言补发的
    /// `ChatFinished` 带三身份字段。此前这里用裸 `RecordingSink`,「panic
    /// 兜底也带同一身份」只有代码审读保证 —— 一旦有人把包装点挪到 `spawn`
    /// 之后或把 `sink_for_panic` 改成取未包装的 sink,回归会静默失效。
    #[tokio::test]
    async fn catch_unwind_wiring_recovers_panicking_loop_future() {
        let recorder = Arc::new(RecordingSink::new());
        let sink: Arc<dyn LlmEventSink> =
            Arc::new(kaya_core::llm::events::IdentifiedLlmEventSink::new(
                recorder.clone(),
                Some("turn-panic-1".into()),
                Some("desktop"),
                Some("attempt-panic-1".into()),
            ));
        let emitter = LlmEventEmitter::new();
        let batch_handle = spawn_batch_loop(sink.clone(), emitter.clone(), "c_pw".into());
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = tmp.path().to_path_buf();

        let task = tokio::spawn({
            let sink = sink.clone();
            let tmp_path = tmp_path.clone();
            async move {
                let panic_result = std::panic::AssertUnwindSafe(async move {
                    panic!("boom: 模拟 run_chat_loop 内部 panic");
                })
                .catch_unwind()
                .await;
                if panic_result.is_err() {
                    chat_loop_panic_fallback(sink, emitter, batch_handle, "c_pw".into(), tmp_path)
                        .await;
                }
            }
        });
        task.await.expect("catch_unwind 后 task 不得为 JoinError");

        let events = recorder.snapshot();
        let finished = events.iter().find_map(|e| match e {
            LlmEvent::ChatFinished {
                finish_reason,
                error,
                ..
            } => Some((finish_reason.clone(), error.clone())),
            _ => None,
        });
        let (finish_reason, error) =
            finished.expect("panic 后必须补发 chat_finished,否则前端永久卡 streaming");
        assert_eq!(finish_reason, "error");
        assert!(error.unwrap().contains("内部错误"));

        // 身份不丢:补发的 finish 与正常出口同源(装饰器在最终 sink 外)。
        let wire = serde_json::to_value(
            events
                .iter()
                .find(|e| matches!(e, LlmEvent::ChatFinished { .. }))
                .expect("chat_finished 必须在录制里"),
        )
        .expect("LlmEvent 必须可序列化");
        assert_eq!(wire["turn_id"], "turn-panic-1");
        assert_eq!(wire["turn_origin"], "desktop");
        assert_eq!(wire["inline_optimize_attempt_id"], "attempt-panic-1");
    }

    /// Chat 粘贴图片(2026-10-02,Task 2):ChatArgs.images wire 字段 ——
    /// 老 payload 无 images 键 → serde default 空 vec(行为与旧版一致);
    /// 新 payload 带图正确反序列化(snake_case wire,与 llmClient.ts 对齐)。
    #[test]
    fn chat_args_images_field_deserializes_and_defaults_to_empty() {
        // 老 payload(无 images 键)→ 空
        let legacy = serde_json::json!({
            "conversation_id": "c1", "user_text": "hi",
            "options": {"model":"m","thinking_enabled":false,"api_key":"k"}
        });
        let args: ChatArgs = serde_json::from_value(legacy).unwrap();
        assert!(args.images.is_empty());
        // 新 payload 带图
        let with_img = serde_json::json!({
            "conversation_id": "c1", "user_text": "hi",
            "options": {"model":"m","thinking_enabled":false,"api_key":"k"},
            "images": [{"mime":"image/png","data_base64":"QUJD"}]
        });
        let args: ChatArgs = serde_json::from_value(with_img).unwrap();
        assert_eq!(args.images.len(), 1);
        assert_eq!(args.images[0].mime, "image/png");
    }

    /// 图片校验(2026-10-02,Task 2):张数 / mime 白名单 / 单张体积
    /// (base64 长度估算 decoded = len*3/4)三道闸,任一不过即拒。
    #[test]
    fn validate_images_rejects_oversize_overcount_and_bad_mime() {
        let ok = ImageArgs {
            mime: "image/png".into(),
            data_base64: "QUJD".into(),
        };
        assert!(validate_images(std::slice::from_ref(&ok)).is_ok());
        // 5 张 → 拒
        assert!(validate_images(&vec![ok.clone(); 5]).is_err());
        // svg → 拒
        let svg = ImageArgs {
            mime: "image/svg+xml".into(),
            ..ok.clone()
        };
        assert!(validate_images(&[svg]).is_err());
        // >5MB(base64 长度估算 decoded = len*3/4)→ 拒
        let huge = ImageArgs {
            data_base64: "A".repeat(7 * 1024 * 1024),
            ..ok
        };
        assert!(validate_images(&[huge]).is_err());
    }

    /// debug capture tripwire(2026-10-02,Task 2):write_debug_request 的
    /// history 过滤(抽出的 filter_debug_history)只序列化 role+content ——
    /// 带图消息过该过滤后,输出 JSON 不得含 base64 样本串,也不得出现
    /// images 键(图片永不进 debug dump,与 Message.images 的
    /// #[serde(skip)] 不落盘契约同向)。
    #[test]
    fn debug_history_filter_never_serializes_images() {
        let sample = "QUJDQUJD";
        let msgs = vec![Message {
            turn_identity: None,
            images: vec![ImageAttachment {
                mime: "image/png".into(),
                data_base64: sample.into(),
            }],
            id: "m_img".into(),
            role: Role::User,
            content: "看图".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        }];
        let filtered = filter_debug_history(&msgs);
        let s = serde_json::to_string(&filtered).unwrap();
        assert!(!s.contains(sample), "debug dump 不得含图片 base64:{s}");
        assert!(!s.contains("images"), "debug dump 不得出现 images 键:{s}");
    }
    fn recovery_args(identity: &kaya_core::llm::turn_lifecycle::TurnIdentity) -> TurnAttachArgs {
        TurnAttachArgs {
            conversation_id: identity.conversation_id.clone(),
            chat_session_id: identity.chat_session_id.clone().unwrap(),
            owner_view_id: identity.owner_view_id.clone().unwrap(),
            turn_id: identity.turn_id.clone().unwrap(),
            process_epoch: Some(identity.process_epoch.clone()),
            runtime_turn_id: Some(identity.runtime_turn_id.clone()),
            inline_optimize_attempt_id: identity.inline_optimize_attempt_id.clone(),
        }
    }

    #[tokio::test]
    async fn recovery_desktop_real_user_append_excludes_host_and_injected_prompts() {
        let state = test_llm_state();
        let conv = state.conversations.create().await;
        let lease = state.turn_lifecycle.register(
            conv.clone(),
            Some("turn".into()),
            "desktop".into(),
            None,
            Some("session".into()),
            Some("owner".into()),
        );
        let identity = lease.identity();
        let mut args: ChatArgs = serde_json::from_value(serde_json::json!({ "conversation_id": conv, "user_text": "visible", "options": {"model":"fake","thinking_enabled":false,"api_key":"fake"}, "chat_session_id": "session" })).unwrap();
        for (host, model_text, expected) in [
            (false, "visible", true),
            (false, "[injected context] visible", false),
            (true, "visible", false),
        ] {
            args.host_turn = host;
            let message = desktop_user_message(&args, model_text, "visible", identity.clone());
            assert_eq!(message.turn_identity.is_some(), expected);
            state.conversations.append_message(&conv, message).await;
        }
        drop(lease);
        for n in 0..33 {
            drop(state.turn_lifecycle.register(
                format!("other-{n}"),
                None,
                "im".into(),
                None,
                None,
                None,
            ));
        }
        let recovered = recover_exact_turn(&state, &identity).await;
        assert_eq!(recovered.messages.len(), 1);
        assert_eq!(recovered.messages[0].content, "visible");
        assert!(!recovered.messages[0].id.starts_with("host-"));
    }

    #[tokio::test]
    async fn recovery_exact_cache_eviction_uses_only_visible_anchors() {
        let state = test_llm_state();
        let conv = state.conversations.create().await;
        let lease = state.turn_lifecycle.register(
            conv.clone(),
            Some("turn".into()),
            "desktop".into(),
            None,
            Some("session".into()),
            Some("owner".into()),
        );
        lease.activate();
        let identity = lease.identity();
        // 模拟真实append的不同显示依据：仅普通可见user/assistant带锚，
        // host/注入user、silent/system/tool保留原模型历史但没有UI锚。
        for (id, role, content, anchored) in [
            ("user", "user", "safe question", true),
            ("assistant", "assistant", "visible answer", true),
            ("host-user", "user", "hidden host instruction", false),
            ("injected", "user", "hidden injected context", false),
            ("silent", "assistant", "[silent]", false),
            ("sys", "system", "hidden system", false),
        ] {
            let mut message: Message = serde_json::from_value(
                serde_json::json!({"id": id, "role":role, "content":content, "created_at":1}),
            )
            .unwrap();
            message.turn_identity = anchored.then(|| identity.clone());
            message.reasoning = Some("private reasoning".into());
            state.conversations.append_message(&conv, message).await;
        }
        drop(lease);
        assert_eq!(recover_exact_turn(&state, &identity).await.turns.len(), 1);
        for n in 0..33 {
            let other = state.turn_lifecycle.register(
                format!("other-{n}"),
                Some(format!("t-{n}")),
                "im".into(),
                None,
                None,
                None,
            );
            other.activate();
            drop(other);
        }
        assert!(state
            .turn_lifecycle
            .snapshot()
            .turns
            .iter()
            .all(|turn| turn.identity != identity));
        let recovered = recover_exact_turn(&state, &identity).await;
        assert!(!recovered.recovery_unavailable);
        assert_eq!(
            recovered
                .messages
                .iter()
                .map(|message| message.id.as_str())
                .collect::<Vec<_>>(),
            ["user", "assistant"]
        );
        assert!(recovered
            .messages
            .iter()
            .all(|message| message.reasoning.is_none() && message.images.is_empty()));
        for field in ["owner", "epoch", "runtime", "conversation"] {
            let mut wrong = identity.clone();
            match field {
                "owner" => wrong.owner_view_id = Some("wrong".into()),
                "epoch" => wrong.process_epoch = "wrong".into(),
                "runtime" => wrong.runtime_turn_id = "wrong".into(),
                _ => wrong.conversation_id = "wrong".into(),
            }
            assert!(
                recover_exact_turn(&state, &wrong)
                    .await
                    .recovery_unavailable,
                "{field}"
            );
        }
        let mut missing = identity.clone();
        missing.turn_id = Some("unanchored".into());
        assert!(
            recover_exact_turn(&state, &missing)
                .await
                .recovery_unavailable
        );
    }

    #[tokio::test]
    async fn recovery_replaced_desktop_never_reclaims_holder_even_after_im_finishes() {
        let state = test_llm_state();
        let old = state.turn_lifecycle.register(
            "conv".into(),
            Some("a".into()),
            "desktop".into(),
            None,
            Some("session".into()),
            Some("owner".into()),
        );
        old.activate();
        let identity = old.identity();
        assert!(
            attach_current_turn_inner(&state, recovery_args(&identity))
                .await
                .turns[0]
                .current_holder
        );
        let im = state.turn_lifecycle.register(
            "conv".into(),
            Some("b".into()),
            "im".into(),
            None,
            None,
            None,
        );
        im.activate();
        for completed in [false, true] {
            let attached = attach_current_turn_inner(&state, recovery_args(&identity)).await;
            assert_eq!(attached.turns.len(), 1);
            assert!(attached.turns[0].live);
            assert!(!attached.turns[0].current_holder, "completed={completed}");
            if !completed { /* 下一步由下方drop验证真实lease完成 */ }
        }
        drop(im);
        assert!(
            !attach_current_turn_inner(&state, recovery_args(&identity))
                .await
                .turns[0]
                .current_holder
        );
        let mut wrong = recovery_args(&identity);
        wrong.owner_view_id = "foreign".into();
        assert!(
            attach_current_turn_inner(&state, wrong)
                .await
                .recovery_unavailable
        );
        state
            .turn_lifecycle
            .detach(&identity.process_epoch, &identity.runtime_turn_id, "owner");
        assert!(
            !attach_current_turn_inner(&state, recovery_args(&identity))
                .await
                .turns[0]
                .current_holder
        );
        drop(old);
    }

    // ─── P1a Task 7: 双运行时 Chat 分发、预检、域键与重载恢复测试 ────────────

    pub(super) struct NoopAgentActionStarter;

    #[async_trait::async_trait]
    impl kaya_core::llm::tools::agent_manage::AgentActionStarter for NoopAgentActionStarter {
        async fn start(
            &self,
            _agent_id: &str,
            _kind: kaya_core::llm::tools::agent_manage::AgentActionKind,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    pub(super) fn make_codex_chat_args(
        conv_id: &str,
        use_builtin_chat: bool,
        provider_id: Option<&str>,
        model: &str,
        base_url: Option<&str>,
        handoff_summary: Option<&str>,
    ) -> ChatArgs {
        let mut opts = serde_json::json!({
            "model": model,
            "thinking_enabled": false,
            "api_key": "sk-legacy-direct-key-must-never-be-used",
            "use_builtin_chat": use_builtin_chat,
            "runtime": "codex"
        });
        if let Some(pid) = provider_id {
            opts["provider_id"] = serde_json::json!(pid);
        }
        if let Some(url) = base_url {
            opts["base_url"] = serde_json::json!(url);
        }
        let mut payload = serde_json::json!({
            "conversation_id": conv_id,
            "user_text": "hello codex",
            "options": opts,
            "chat_session_id": "sess_codex_test"
        });
        if let Some(summary) = handoff_summary {
            payload["handoff_summary"] = serde_json::json!(summary);
        }
        serde_json::from_value(payload).expect("valid codex ChatArgs")
    }

    #[test]
    fn session_resume_requires_a_real_desktop_turn_and_an_exact_digest() {
        let mut args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id":"chat", "chat_session_id":"session", "user_text":"continue",
            "resume_fingerprint": "a1".repeat(32),
            "options":{"model":"test","thinking_enabled":false,"api_key":""}
        }))
        .unwrap();
        assert_eq!(args.resume_fingerprint, Some("a1".repeat(32)));
        assert!(validate_session_resume(&args).is_ok());
        args.host_turn = true;
        assert!(validate_session_resume(&args).is_err());
        args.host_turn = false;
        args.read_only_report = true;
        assert!(validate_session_resume(&args).is_err());
        args.read_only_report = false;
        args.inline_optimize_attempt_id = Some("inline".into());
        assert!(validate_session_resume(&args).is_err());
        args.inline_optimize_attempt_id = None;
        args.images.push(ImageArgs {
            mime: "image/png".into(),
            data_base64: "AAAA".into(),
        });
        assert!(validate_session_resume(&args).is_err());
        args.images.clear();
        for invalid in [
            String::new(),
            "a".repeat(63),
            "A".repeat(64),
            "x".repeat(64),
        ] {
            args.resume_fingerprint = Some(invalid);
            assert_eq!(
                validate_session_resume(&args).unwrap_err(),
                "codex_runtime:session_unavailable"
            );
        }
    }

    fn make_tool_inputs_for_test(
        state: &LLMState,
        conv_id: &str,
        coding_mode: bool,
        read_only_report: bool,
        sink: Arc<dyn LlmEventSink>,
    ) -> DesktopTurnToolInputs {
        DesktopTurnToolInputs {
            slim_turn: false,
            coding_mode,
            read_only_report,
            allow_local_agy: true,
            run_shell_cwd: state.run_shell_cwd.clone(),
            run_shell_shell: state.run_shell_shell.clone(),
            run_shell_timeout_secs: state.run_shell_timeout_secs,
            run_shell_output_cap_bytes: state.run_shell_output_cap_bytes,
            env_snapshot: state.env_snapshot.clone(),
            policy_context: state.policy_context.clone(),
            scrub: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
            terminal_history: state.terminal_history.clone(),
            terminal_writers: state.terminal_writers.clone(),
            control_grants: state.control_grants.clone(),
            config_edit_grants: state.config_edit_grants.clone(),
            agent_state_registry: state.agent_state_registry.clone(),
            coordination: state.coordination.clone(),
            remote_bridge: None,
            write_dedup: state.write_dedup.clone(),
            task_snapshot: vec![],
            schedule_snapshot: vec![],
            queue_snapshot: vec![],
            queue_item_ids: vec![],
            planning_source_trigger: None,
            conversation_id: conv_id.to_string(),
            turn_id: Some("turn_codex_1".to_string()),
            inline_optimize_attempt_id: None,
            sink,
            search_cfg: state.search_config.read().clone(),
            http: None,
            agent_action_starter: Arc::new(NoopAgentActionStarter),
        }
    }

    #[test]
    fn chat_args_runtime_defaults_to_none_and_deserializes_codex() {
        use kaya_core::chat_runtime::ChatRuntimeKind;

        let legacy: ChatArgs = serde_json::from_str(
            r#"{"conversation_id":"c_1","user_text":"hi","options":{"model":"deepseek-chat","thinking_enabled":false,"api_key":"k"}}"#,
        )
        .expect("legacy payload must deserialize");
        assert_eq!(legacy.options.runtime, None);
        assert_eq!(legacy.handoff_summary, None);

        let kaya_explicit: ChatArgs = serde_json::from_str(
            r#"{"conversation_id":"c_2","user_text":"hi","options":{"model":"deepseek-chat","thinking_enabled":false,"runtime":"kaya"}}"#,
        )
        .expect("explicit kaya payload must deserialize");
        assert_eq!(kaya_explicit.options.runtime, Some(ChatRuntimeKind::Kaya));

        let codex_explicit: ChatArgs = serde_json::from_str(
            r#"{"conversation_id":"c_3","user_text":"hi","handoff_summary":"User: prev","options":{"model":"deepseek-v4.1-flash","thinking_enabled":true,"provider_id":"p_ds","runtime":"codex"}}"#,
        )
        .expect("explicit codex payload must deserialize");
        assert_eq!(codex_explicit.options.runtime, Some(ChatRuntimeKind::Codex));
        assert_eq!(
            codex_explicit.handoff_summary.as_deref(),
            Some("User: prev")
        );

        // camelCase tripwire: handoffSummary 不得被识别。
        let camel_handoff: ChatArgs = serde_json::from_str(
            r#"{"conversation_id":"c_4","user_text":"hi","handoffSummary":"User: wrong","options":{"model":"m","thinking_enabled":false}}"#,
        )
        .expect("unknown camelCase field ignored cleanly");
        assert_eq!(camel_handoff.handoff_summary, None);

        // 非法 runtime 字符串必须 fail-closed 拒收。
        let bad_runtime: Result<ChatArgs, _> = serde_json::from_str(
            r#"{"conversation_id":"c_5","user_text":"hi","options":{"model":"m","thinking_enabled":false,"runtime":"invalid_engine"}}"#,
        );
        assert!(
            bad_runtime.is_err(),
            "unknown runtime must fail deserialization"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn codex_preflight_rejects_builtin_and_legacy_byok_without_provider_id_before_state_mutation(
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.t7.preflight1".into(),
            );
            let codex_runtime =
                crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                    tmp.path().to_path_buf(),
                    gw.consumer_bridge(),
                );
            let llm_state = test_llm_state();
            let conv_id = llm_state.conversations.create().await;

            // 1. 网关离线时，Built-in Chat 与合成 provider_id="builtin" 均走内置路由解析并报 gateway_unavailable（不再返回 builtin_chat_unsupported）。
            let builtin_args = make_codex_chat_args(&conv_id, true, Some("p_ds"), "m", None, None);
            let err = validate_codex_chat_preflight(None, &builtin_args, &codex_runtime, &gw)
                .await
                .expect_err("offline builtin chat must fail closed with gateway_unavailable");
            assert_eq!(err, "codex_runtime:gateway_unavailable");

            // 2. 合成 provider_id="builtin" 同样走内置路由解析。
            let synth_builtin_args =
                make_codex_chat_args(&conv_id, false, Some("builtin"), "m", None, None);
            let err = validate_codex_chat_preflight(None, &synth_builtin_args, &codex_runtime, &gw)
                .await
                .expect_err("offline synthetic builtin provider_id must fail closed with gateway_unavailable");
            assert_eq!(err, "codex_runtime:gateway_unavailable");

            // 3. 缺省 provider_id（legacy BYOK）必须拒收为 provider_required。
            let legacy_byok = make_codex_chat_args(
                &conv_id,
                false,
                None,
                "deepseek-v4.1-flash",
                Some("https://api.deepseek.com/v1"),
                None,
            );
            let err = validate_codex_chat_preflight(None, &legacy_byok, &codex_runtime, &gw)
                .await
                .expect_err("legacy BYOK without provider_id must be rejected");
            assert_eq!(err, "codex_runtime:provider_required");

            // 4. 空白 provider_id 同样拒收为 provider_required。
            let blank_provider =
                make_codex_chat_args(&conv_id, false, Some("   "), "m", None, None);
            let err = validate_codex_chat_preflight(None, &blank_provider, &codex_runtime, &gw)
                .await
                .expect_err("whitespace provider_id must be rejected");
            assert_eq!(err, "codex_runtime:provider_required");

            // 预检失败前后不得产生任何会话、abort_flags 或生命周期状态变更。
            assert!(llm_state.conversations.messages(&conv_id).await.is_empty());
            assert!(llm_state.abort_flags.lock().await.is_empty());
            assert!(llm_state.turn_lifecycle.snapshot().turns.is_empty());
        })
        .await
        .expect("preflight builtin/provider test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn codex_preflight_rejects_gateway_off_and_chatgpt_without_direct_fallback() {
        use kaya_core::catalog::UpstreamFlavor;
        use kaya_core::gateway::config;
        use kaya_core::gateway::pipeline::Protocol;
        use kaya_core::gateway::state::{
            AdapterKind, CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot,
        };
        use std::collections::HashMap;

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.t7.preflight2".into(),
            );
            let codex_runtime =
                crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                    tmp.path().to_path_buf(),
                    gw.consumer_bridge(),
                );

            let ds_args = make_codex_chat_args(
                "c_gw",
                false,
                Some("p_ds"),
                "deepseek-v4.1-flash",
                Some("https://api.deepseek.com/v1"),
                None,
            );

            // 1. 网关关闭时即便携带了直连 base_url/api_key 也必须 fail-closed（零直连回退）。
            let err_off = validate_codex_chat_preflight(None, &ds_args, &codex_runtime, &gw)
                .await
                .expect_err("gateway off must fail closed with zero direct fallback");
            if kaya_core::chat_runtime::codex_launch::platform_isolation_supported() {
                assert_eq!(err_off, "codex_runtime:gateway_unavailable");
            } else {
                assert_eq!(err_off, "codex_runtime:platform_unsupported");
                return;
            }

            // 2. 启动网关测试监听并装载目录：ChatGPT 订阅拒绝、Anthropic-only 拒绝、
            //    原生 Responses 与 ResponsesToChat 正常解析。
            gw.start_live_listener_for_test()
                .await
                .expect("start gateway test listener");

            let mut catalog = HashMap::new();
            catalog.insert(
                "p_chatgpt:gpt-5.4".to_string(),
                CatalogEntry {
                    provider_id: "p_chatgpt".to_string(),
                    model_id: "gpt-5.4".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://chatgpt.com/backend-api/codex".to_string(),
                            model: "gpt-5.4".to_string(),
                            api_key: Some("oauth-token".to_string()),
                            auth: RouteAuth::Bearer,
                            provider_id: "p_chatgpt".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            upstream_flavor: Some(UpstreamFlavor::ChatgptResponses),
                            adapter: None,
                            route_id: "p_chatgpt:gpt-5.4".to_string(),
                            alias: "chatgpt-gpt54".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..CatalogEntry::default()
                },
            );
            catalog.insert(
                "p_anth:claude-sonnet".to_string(),
                CatalogEntry {
                    provider_id: "p_anth".to_string(),
                    model_id: "claude-sonnet".to_string(),
                    routes: [(
                        Protocol::Anthropic,
                        EntryRoute {
                            base_url: "https://api.anthropic.com".to_string(),
                            model: "claude-sonnet".to_string(),
                            api_key: Some("sk-ant".to_string()),
                            auth: RouteAuth::XApiKey,
                            provider_id: "p_anth".to_string(),
                            protocol: Some(Protocol::Anthropic),
                            adapter: None,
                            route_id: "p_anth:claude-sonnet".to_string(),
                            alias: "claude-sonnet".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..CatalogEntry::default()
                },
            );
            catalog.insert(
                "p_ds:deepseek-v4.1-flash".to_string(),
                CatalogEntry {
                    provider_id: "p_ds".to_string(),
                    model_id: "deepseek-v4.1-flash".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://api.deepseek.com/v1".to_string(),
                            model: "deepseek-v4.1-flash".to_string(),
                            api_key: Some("sk-ds".to_string()),
                            auth: RouteAuth::Bearer,
                            provider_id: "p_ds".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            adapter: None,
                            route_id: "p_ds:deepseek-v4.1-flash".to_string(),
                            alias: "deepseek-v4-1".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..CatalogEntry::default()
                },
            );
            catalog.insert(
                "p_compat:qwen-max".to_string(),
                CatalogEntry {
                    provider_id: "p_compat".to_string(),
                    model_id: "qwen-max".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://compat.example.com/v1".to_string(),
                            model: "qwen-max".to_string(),
                            api_key: Some("sk-compat".to_string()),
                            auth: RouteAuth::Bearer,
                            provider_id: "p_compat".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            adapter: Some(AdapterKind::ResponsesToChat),
                            route_id: "p_compat:qwen-max".to_string(),
                            alias: "qwen-compat".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..CatalogEntry::default()
                },
            );
            gw.core.swap_snapshot(RouteSnapshot::assemble(
                HashMap::new(),
                HashMap::new(),
                catalog,
                ScrubLevel::Minimal,
                false,
                config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ));

            let chatgpt_args = make_codex_chat_args(
                "c_gw",
                false,
                Some("p_chatgpt"),
                "gpt-5.4",
                Some("https://chatgpt.com/backend-api/codex"),
                None,
            );
            let err_chatgpt =
                validate_codex_chat_preflight(None, &chatgpt_args, &codex_runtime, &gw)
                    .await
                    .expect_err("ChatGPT flavor must fail closed");
            assert_eq!(
                err_chatgpt,
                "codex_runtime:chatgpt_subscription_unqualified"
            );

            let anth_args =
                make_codex_chat_args("c_gw", false, Some("p_anth"), "claude-sonnet", None, None);
            let err_anth = validate_codex_chat_preflight(None, &anth_args, &codex_runtime, &gw)
                .await
                .expect_err("Anthropic-only model must fail closed");
            assert_eq!(err_anth, "codex_runtime:model_unsupported");

            let resolved_native =
                validate_codex_chat_preflight(None, &ds_args, &codex_runtime, &gw)
                    .await
                    .expect("native Responses route must succeed");
            assert_eq!(resolved_native.wire_model, "kaya/deepseek-v4-1");
            assert!(!resolved_native.is_limited_adapter);

            let compat_args =
                make_codex_chat_args("c_gw", false, Some("p_compat"), "qwen-max", None, None);
            let resolved_compat =
                validate_codex_chat_preflight(None, &compat_args, &codex_runtime, &gw)
                    .await
                    .expect("ResponsesToChat route must succeed");
            assert_eq!(resolved_compat.wire_model, "kaya/qwen-compat");
            assert!(resolved_compat.is_limited_adapter);

            gw.stop_live_listener_for_test().await;
        })
        .await
        .expect("preflight gateway/chatgpt test timed out");
    }

    #[test]
    fn codex_domain_key_isolates_distinct_projects_and_unbound_sessions() {
        assert_eq!(compute_codex_domain_key(None, ""), "unbound");
        assert_eq!(compute_codex_domain_key(Some("   "), "  \t "), "unbound");

        let tmp = tempfile::tempdir().expect("tempdir");
        let proj_a = tmp.path().join("project-alpha");
        let proj_b = tmp.path().join("project-beta");
        std::fs::create_dir_all(&proj_a).expect("mkdir proj_a");
        std::fs::create_dir_all(&proj_b).expect("mkdir proj_b");

        let key_a = compute_codex_domain_key(Some(proj_a.to_str().unwrap()), "");
        let key_b = compute_codex_domain_key(Some(proj_b.to_str().unwrap()), "");
        assert_ne!(key_a, "unbound");
        assert_ne!(key_b, "unbound");
        assert_ne!(key_a, key_b, "distinct projects must isolate domain keys");

        // 尾斜杠、"." 与符号链接必须规范化到同一确定性 domain key。
        let proj_a_dot = format!("{}/./", proj_a.display());
        assert_eq!(compute_codex_domain_key(Some(&proj_a_dot), ""), key_a);
        #[cfg(unix)]
        {
            let link_a = tmp.path().join("link-to-alpha");
            std::os::unix::fs::symlink(&proj_a, &link_a).expect("symlink proj_a");
            assert_eq!(
                compute_codex_domain_key(Some(link_a.to_str().unwrap()), ""),
                key_a
            );
        }

        // memory_cwd 优先于 run_shell_cwd；memory_cwd 缺省时回落 run_shell_cwd。
        assert_eq!(
            compute_codex_domain_key(Some(proj_a.to_str().unwrap()), proj_b.to_str().unwrap()),
            key_a
        );
        assert_eq!(
            compute_codex_domain_key(None, proj_b.to_str().unwrap()),
            key_b
        );

        // 不存在的路径仍须稳定规范化且隔离不同目录。
        let miss_a1 = compute_codex_domain_key(Some("/nonexistent/kaya-p1a/proj-a/./"), "");
        let miss_a2 = compute_codex_domain_key(Some("/nonexistent/kaya-p1a/proj-a"), "");
        let miss_b = compute_codex_domain_key(Some("/nonexistent/kaya-p1a/proj-b"), "");
        assert_eq!(miss_a1, miss_a2);
        assert_ne!(miss_a1, miss_b);
        assert_ne!(miss_a1, "unbound");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn codex_turn_reload_recovery_restores_display_events_and_anchored_messages() {
        use kaya_core::chat_runtime::codex_host::CodexTurnParams;
        use kaya_core::chat_runtime::RuntimeError;
        use kaya_core::gateway::pipeline::Protocol;
        use kaya_core::gateway::state::{EntryRoute, RouteAuth};
        use kaya_core::llm::types::{ToolCall, ToolCallStatus};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FakeCodexExecutor {
            saw_abort_flag_registered: Arc<AtomicBool>,
            saw_scrubbed_handoff: Arc<AtomicBool>,
            saw_wire_tool_guidance: Arc<AtomicBool>,
            abort_flags: Arc<
                tokio::sync::Mutex<std::collections::HashMap<String, Arc<watch::Sender<bool>>>>,
            >,
        }

        #[async_trait::async_trait]
        impl CodexTurnExecutor for FakeCodexExecutor {
            async fn run_turn(&self, params: CodexTurnParams) -> Result<(), RuntimeError> {
                let busy = self
                    .abort_flags
                    .lock()
                    .await
                    .contains_key(&params.conversation_id);
                self.saw_abort_flag_registered.store(busy, Ordering::SeqCst);

                if let Some(ref handoff) = params.handoff_summary {
                    let scrubbed = !handoff.contains("sk-proj-TOPSECRET11112222333344445555")
                        && handoff.contains("User:");
                    self.saw_scrubbed_handoff.store(scrubbed, Ordering::SeqCst);
                }

                let has_guidance = params
                    .developer_instructions
                    .contains("kaya_tool__probe_env");
                self.saw_wire_tool_guidance
                    .store(has_guidance, Ordering::SeqCst);

                let msg_id = "m_codex_assistant_1".to_string();
                params.sink.emit(LlmEvent::TextDelta {
                    conversation_id: params.conversation_id.clone(),
                    message_id: msg_id.clone(),
                    delta: "Checking env...".to_string(),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 8,
                });
                // 授权事件绝不得在重载恢复 display_events 中重放。
                params.sink.emit(LlmEvent::TuiControlGrantRequested {
                    conversation_id: params.conversation_id.clone(),
                    tab_id: "pane_1".to_string(),
                    agent_id: "codex".to_string(),
                    pid: 4242,
                    ts: 9,
                    grant_id: None,
                    device_id: None,
                    device_name: None,
                    generation: None,
                    preview: None,
                });
                params.sink.emit(LlmEvent::ToolCallStarted {
                    conversation_id: params.conversation_id.clone(),
                    message_id: msg_id.clone(),
                    tool_call_id: "tc_codex_1".to_string(),
                    name: "probe_env".to_string(),
                    args: serde_json::json!({}),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 10,
                });
                params.sink.emit(LlmEvent::ToolCallCompleted {
                    conversation_id: params.conversation_id.clone(),
                    message_id: msg_id.clone(),
                    tool_call_id: "tc_codex_1".to_string(),
                    result: Some(kaya_core::llm::events::ToolResultPayload {
                        output: "ok".to_string(),
                        redactions: vec![],
                        metadata: None,
                    }),
                    error: None,
                    stage: "exec".to_string(),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 11,
                });
                params.sink.emit(LlmEvent::TextDelta {
                    conversation_id: params.conversation_id.clone(),
                    message_id: msg_id.clone(),
                    delta: " Done.".to_string(),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 12,
                });

                let assistant_msg = Message {
                    turn_identity: params
                        .turn_identity
                        .clone()
                        .or_else(|| params.sink.turn_identity()),
                    id: msg_id.clone(),
                    role: Role::Assistant,
                    content: "Checking env... Done.".to_string(),
                    reasoning: Some("private-codex-reasoning".to_string()),
                    tool_calls: Some(vec![ToolCall {
                        id: "tc_codex_1".to_string(),
                        name: "probe_env".to_string(),
                        args: serde_json::json!({}),
                        status: ToolCallStatus::Done,
                        output: Some("ok".to_string()),
                        output_full: Some("full-output-must-be-stripped".to_string()),
                        output_truncated: Some(false),
                        redactions: None,
                        error: None,
                        started_at: 10,
                        finished_at: Some(11),
                    }]),
                    tool_call_id: None,
                    images: Vec::new(),
                    created_at: 12,
                };
                params
                    .conversations
                    .append_message(&params.conversation_id, assistant_msg)
                    .await;
                params
                    .conversations
                    .append_message(
                        &params.conversation_id,
                        Message {
                            turn_identity: None,
                            id: "m_codex_tool_1".to_string(),
                            role: Role::Tool,
                            content: "ok".to_string(),
                            reasoning: None,
                            tool_calls: None,
                            tool_call_id: Some("tc_codex_1".to_string()),
                            images: Vec::new(),
                            created_at: 13,
                        },
                    )
                    .await;

                params.sink.emit(LlmEvent::AssistantFinished {
                    conversation_id: params.conversation_id.clone(),
                    message_id: msg_id,
                    finish_reason: "stop".to_string(),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 14,
                });
                params.sink.emit(LlmEvent::ChatFinished {
                    conversation_id: params.conversation_id.clone(),
                    finish_reason: "stop".to_string(),
                    error: None,
                    warnings: None,
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 15,
                });
                Ok(())
            }
        }

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let state = test_llm_state();
            let conv_id = state.conversations.create().await;
            let args = make_codex_chat_args(
                &conv_id,
                false,
                Some("p_ds"),
                "deepseek-v4.1-flash",
                None,
                Some("User: secret sk-proj-TOPSECRET11112222333344445555"),
            );

            let (abort_tx, abort_rx) = watch::channel(false);
            let my_sender = Arc::new(abort_tx);
            state
                .abort_flags
                .lock()
                .await
                .insert(conv_id.clone(), my_sender.clone());

            let lease = state.turn_lifecycle.register(
                conv_id.clone(),
                Some("turn_codex_1".into()),
                "desktop".into(),
                None,
                Some("sess_codex_test".into()),
                Some("owner_codex_1".into()),
            );
            lease.activate();
            let identity = lease.identity();

            let user_msg =
                desktop_user_message(&args, "hello codex", "hello codex", identity.clone());
            state
                .conversations
                .append_message(&conv_id, user_msg.clone())
                .await;

            let recorder = Arc::new(RecordingSink::default());
            let lifecycle_sink = lease.sink(recorder.clone());
            let sink: Arc<dyn LlmEventSink> =
                Arc::new(kaya_core::llm::events::IdentifiedLlmEventSink::new(
                    lifecycle_sink,
                    Some("turn_codex_1".into()),
                    Some("desktop"),
                    None,
                ));
            emit_through(
                sink.as_ref(),
                LlmEvent::UserMessageCommitted {
                    conversation_id: conv_id.clone(),
                    message_id: user_msg.id.clone(),
                    content: "hello codex".to_string(),
                    display_content: None,
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: user_msg.created_at,
                },
            );

            let saw_abort_flag_registered = Arc::new(AtomicBool::new(false));
            let saw_scrubbed_handoff = Arc::new(AtomicBool::new(false));
            let saw_wire_tool_guidance = Arc::new(AtomicBool::new(false));
            let executor = Arc::new(FakeCodexExecutor {
                saw_abort_flag_registered: saw_abort_flag_registered.clone(),
                saw_scrubbed_handoff: saw_scrubbed_handoff.clone(),
                saw_wire_tool_guidance: saw_wire_tool_guidance.clone(),
                abort_flags: state.abort_flags.clone(),
            });

            let messages_for_reply_language = state.conversations.messages(&conv_id).await;
            let tool_inputs =
                make_tool_inputs_for_test(&state, &conv_id, false, false, sink.clone());
            let tmp_log = tempfile::tempdir().expect("tempdir");

            let _ = execute_codex_desktop_turn(CodexDesktopTurnInputs {
                executor,
                lifecycle_lease: Arc::new(lease),
                user_commit: None,
                abort_flags: state.abort_flags.clone(),
                my_sender,
                abort_rx,
                conversations: state.conversations.clone(),
                conversation_id: conv_id.clone(),
                resume_fingerprint: None,
                domain_key: "unbound".to_string(),
                final_user_text: "hello codex".to_string(),
                situation_prefix: None,
                images: vec![],
                handoff_summary: args.handoff_summary.clone().map(|text| (text, 0)),
                codex_route: crate::codex_runtime_tauri::ResolvedCodexRoute {
                    provider_id: "p_ds".to_string(),
                    model_id: "deepseek-v4.1-flash".to_string(),
                    wire_model: "kaya/deepseek-v4-1".to_string(),
                    protocol: Protocol::OpenAiResponses,
                    route: EntryRoute {
                        base_url: "https://api.deepseek.com/v1".to_string(),
                        model: "deepseek-v4.1-flash".to_string(),
                        api_key: Some("sk-ds".to_string()),
                        auth: RouteAuth::Bearer,
                        provider_id: "p_ds".to_string(),
                        protocol: Some(Protocol::OpenAiResponses),
                        route_id: "p_ds:deepseek-v4.1-flash".to_string(),
                        alias: "deepseek-v4-1".to_string(),
                        ..EntryRoute::default()
                    },
                    route_revision: 1,
                    is_limited_adapter: false,
                },
                builtin_auth: None,
                paid_authority: None,
                thinking_enabled: false,
                read_only_report: false,
                host_turn: false,
                must_reply: false,
                locale: Locale::En,
                trusted_root: state.trusted_root.clone(),
                memory_cwd: None,
                memory_caller: Some(kaya_core::memory::scope::CallerScope::Unbound),
                project_registry: None,
                codex_host: None,
                messages_for_reply_language,
                tool_inputs,
                native_options: Default::default(),
                caller_window_label: None,
                sink,
                app_log_dir: tmp_log.path().to_path_buf(),
            })
            .await;

            assert!(saw_abort_flag_registered.load(Ordering::SeqCst));
            assert!(saw_scrubbed_handoff.load(Ordering::SeqCst));
            assert!(saw_wire_tool_guidance.load(Ordering::SeqCst));
            // RAII AbortFlagGuard 必须在回合结束后清除本回合的 abort_flag。
            assert!(
                !state.abort_flags.lock().await.contains_key(&conv_id),
                "Codex turn must clean up its abort_flag on exit"
            );

            // 1. 仍在 TurnLifecycleRegistry 缓存期内：恢复显示事件且绝不重放授权事件。
            let in_cache = attach_current_turn_inner(&state, recovery_args(&identity)).await;
            assert!(!in_cache.recovery_unavailable);
            assert_eq!(in_cache.turns.len(), 1);
            let kinds: Vec<&str> = in_cache.turns[0]
                .display_events
                .iter()
                .filter_map(|v| v["kind"].as_str())
                .collect();
            assert!(kinds.contains(&"user_message_committed"));
            assert!(kinds.contains(&"text_delta"));
            assert!(kinds.contains(&"tool_call_started"));
            assert!(kinds.contains(&"tool_call_completed"));
            assert!(kinds.contains(&"assistant_finished"));
            assert!(kinds.contains(&"chat_finished"));
            assert!(
                !kinds.contains(&"tui_control_grant_requested"),
                "reload recovery must NEVER replay grant requests"
            );

            // 2. 淘汰完成缓存后：按精确 turn_identity 锚点恢复可见消息，并剥除 reasoning/output_full/Role::Tool。
            for n in 0..33 {
                let other = state.turn_lifecycle.register(
                    format!("other-codex-{n}"),
                    Some(format!("t-{n}")),
                    "im".into(),
                    None,
                    None,
                    None,
                );
                other.activate();
                drop(other);
            }
            let evicted = recover_exact_turn(&state, &identity).await;
            assert!(!evicted.recovery_unavailable);
            assert!(evicted.turns.is_empty());
            assert_eq!(evicted.messages.len(), 2);
            assert_eq!(evicted.messages[0].role, Role::User);
            assert_eq!(evicted.messages[1].role, Role::Assistant);
            assert_eq!(evicted.messages[1].content, "Checking env... Done.");
            assert!(evicted.messages[1].reasoning.is_none());
            assert!(evicted.messages[1].images.is_empty());
            let calls = evicted.messages[1].tool_calls.as_ref().unwrap();
            assert_eq!(calls.len(), 1);
            assert!(
                calls[0].output_full.is_none(),
                "output_full must be stripped on recovery"
            );
        })
        .await
        .expect("codex reload recovery test timed out");
    }

    #[test]
    fn codex_instructions_include_system_prompt_and_wire_tools() {
        let instructions = assemble_codex_instructions(
            Locale::ZhCn,
            "/Users/test/.kaya",
            &["probe_env", "run_shell", "terminal_read"],
        );
        assert!(
            instructions.base.contains("/Users/test/.kaya"),
            "base instructions must carry the Kaya system prompt with trusted_root"
        );
        assert!(
            !instructions.developer.contains("/Users/test/.kaya"),
            "developer instructions must not duplicate the Kaya system prompt"
        );
        let instructions = instructions.developer;
        assert!(
            instructions.contains("kaya_tool__probe_env")
                && instructions.contains("kaya_tool__run_shell")
                && instructions.contains("kaya_tool__terminal_read"),
            "must list wire tool names with kaya_tool__ prefix"
        );
    }

    #[tokio::test]
    async fn desktop_defaults_reject_direct_reads_of_memory_before_workspace_grant() {
        let root = tempfile::tempdir().unwrap();
        let kaya = root.path().join(".kaya");
        let dir = kaya.join("codex/memories_v2");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("memory_summary.md"), "synthetic").unwrap();
        let mut inputs = make_tool_inputs_for_test(
            &test_llm_state(),
            "temp",
            false,
            false,
            Arc::new(kaya_core::llm::agent_events::NullSink),
        );
        inputs.policy_context.trusted_root = kaya.to_string_lossy().to_string();
        inputs.policy_context.home = root.path().to_string_lossy().to_string();
        inputs.policy_context.cwd = inputs.policy_context.trusted_root.clone();
        inputs.run_shell_cwd = inputs.policy_context.cwd.clone();
        inputs.policy_context.restrict_sensitive_reads = false;
        let tools = build_desktop_turn_tools(inputs).await;
        for (name, args) in [
            ("list_dir", serde_json::json!({"path":dir})),
            (
                "run_shell",
                serde_json::json!({"command":"cat codex/memories_v2/memory_summary.md"}),
            ),
        ] {
            let out = tools
                .get(name)
                .unwrap()
                .execute(args, tokio::sync::watch::channel(false).1, Locale::En)
                .await;
            assert!(out.is_err(), "{name} allowed the read");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn desktop_tools_enforce_coding_and_read_only_profiles_without_memory_writers() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let state = test_llm_state();
            let sink: Arc<dyn LlmEventSink> = Arc::new(kaya_core::llm::agent_events::NullSink);

            // 1. coding_mode = false -> 无 terminal_write；有基础工具 probe_env / run_shell。
            let reg_normal = build_desktop_turn_tools(make_tool_inputs_for_test(
                &state,
                "c_tools_1",
                false,
                false,
                sink.clone(),
            ))
            .await;
            assert!(reg_normal.get("probe_env").is_some());
            assert!(reg_normal.get("run_shell").is_some());
            assert!(reg_normal.get("terminal_write").is_none());
            assert!(reg_normal.get("memory_add").is_none());

            // 2. coding_mode = true -> 注册 terminal_write。
            let reg_coding = build_desktop_turn_tools(make_tool_inputs_for_test(
                &state,
                "c_tools_2",
                true,
                false,
                sink.clone(),
            ))
            .await;
            assert!(reg_coding.get("terminal_write").is_some());

            // 3. read_only_report = true -> 严格只保留 5 个只读白名单工具，排除 run_shell 与 terminal_write。
            let reg_ro = build_desktop_turn_tools(make_tool_inputs_for_test(
                &state,
                "c_tools_3",
                true,
                true,
                sink,
            ))
            .await;
            let mut ro_names = reg_ro.names();
            ro_names.sort();
            let mut expected: Vec<String> =
                kaya_core::llm::tool_registry::DESKTOP_READ_ONLY_REPORT_TOOLS
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
            expected.sort();
            assert_eq!(ro_names, expected);
            assert!(reg_ro.get("run_shell").is_none());
            assert!(reg_ro.get("terminal_write").is_none());
            assert!(reg_ro.get("memory_add").is_none());
        })
        .await
        .expect("shared desktop turn tools test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn llm_abort_signals_abort_flag_and_noops_cleanly_on_native_kaya_conversation() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.t7.abort".into(),
            );
            let codex_runtime =
                crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                    tmp.path().to_path_buf(),
                    gw.consumer_bridge(),
                );
            let state = test_llm_state();
            let (tx, rx) = watch::channel(false);
            state
                .abort_flags
                .lock()
                .await
                .insert("c_native_1".to_string(), Arc::new(tx));

            abort_conversation_inner(&state, &codex_runtime, "c_native_1")
                .await
                .expect("abort on native Kaya conversation must succeed cleanly");
            assert!(
                *rx.borrow(),
                "abort_conversation_inner must flip the abort watch channel"
            );
        })
        .await
        .expect("llm_abort test timed out");
    }

    #[tokio::test]
    async fn queued_owner_input_remains_accepted_if_codex_rejects_turn_start() {
        use kaya_core::chat_runtime::RuntimeError;
        for (queued, submitted, expected) in [
            (false, false, Err("codex_runtime:protocol_error".to_owned())),
            (
                true,
                false,
                Ok("coordination:queued_without_chat".to_owned()),
            ),
            (true, true, Ok("user-id".to_owned())),
        ] {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                if submitted {
                    tx.send(()).unwrap();
                }
                Err(RuntimeError::ProtocolError)
            });
            assert_eq!(
                finish_chat_submission("user-id".into(), queued, rx, task).await,
                expected
            );
        }
    }

    #[test]
    fn codex_submission_sink_leaves_precommit_failure_to_command_reply() {
        let recorder = Arc::new(RecordingSink::default());
        let submitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink = CodexSubmissionSink {
            inner: recorder.clone(),
            submitted: submitted.clone(),
        };
        let finished = || LlmEvent::ChatFinished {
            conversation_id: "codex-startup".into(),
            finish_reason: "error".into(),
            error: Some("codex_runtime:system_config_unverified".into()),
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        };
        sink.emit(finished());
        assert!(recorder.snapshot().is_empty());
        submitted.store(true, std::sync::atomic::Ordering::Release);
        sink.emit(finished());
        assert!(matches!(
            recorder.snapshot().as_slice(),
            [LlmEvent::ChatFinished { .. }]
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn desktop_mirror_starts_only_after_commit_and_closes_each_retry() {
        use crate::codex_runtime_tauri::CodexRuntimeState;
        use crate::gateway_tauri::GatewayTauriState;
        use kaya_core::channels::outbound::OutboundUpdate;
        use kaya_core::chat_runtime::{codex_host::CodexTurnParams, RuntimeError};
        use tauri::{Listener, Manager};

        struct ScriptedExecutor;
        #[async_trait::async_trait]
        impl CodexTurnExecutor for ScriptedExecutor {
            async fn run_turn(&self, params: CodexTurnParams) -> Result<(), RuntimeError> {
                let turn = params.turn_identity.as_ref().unwrap().turn_id.as_deref();
                let result = if turn == Some("launch") {
                    Err(RuntimeError::LaunchFailed)
                } else {
                    let submit = params.user_commit.lock().take().unwrap();
                    submit.validate.await?;
                    if turn == Some("rejected") {
                        Err(RuntimeError::ProtocolError)
                    } else {
                        submit.commit.await?;
                        if turn == Some("lost") {
                            Err(RuntimeError::TransportClosed)
                        } else {
                            params.sink.emit(LlmEvent::TextDelta {
                                conversation_id: params.conversation_id.clone(),
                                message_id: "reply".into(),
                                delta: "done".into(),
                                turn_id: None,
                                turn_origin: None,
                                inline_optimize_attempt_id: None,
                                ts: 1,
                            });
                            Ok(())
                        }
                    }
                };
                // 与真实宿主一致：启动失败、明确拒绝也发终态，桌面由提交门决定是否转发。
                params.sink.emit(LlmEvent::ChatFinished {
                    conversation_id: params.conversation_id,
                    finish_reason: if result.is_ok() { "stop" } else { "error" }.into(),
                    error: result.err().map(|err| format!("codex_runtime:{err}")),
                    warnings: None,
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 2,
                });
                result
            }
        }

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.mirror".into());
        app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().into(),
            gw.consumer_bridge(),
        ));
        app.manage(gw);
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Active));
        app.manage(test_llm_state());
        let state = app.state::<LLMState>();
        let id = state.conversations.create().await;
        let transport = Arc::new(AgyIsolationMirrorTransport::default());
        app.manage(
            ChannelState::new_mirrored_for_test(
                tmp.path(),
                "slack:C1",
                Some(&id),
                transport.clone(),
            )
            .await,
        );
        app.manage(crate::remote_tauri::RemoteState::new());
        app.manage(desktop_test_dispatch(Arc::new(ScriptedExecutor)));
        let ui = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let captured = ui.clone();
        app.listen("llm", move |evt| {
            let event: serde_json::Value = serde_json::from_str(evt.payload()).unwrap();
            captured
                .lock()
                .push((event["turn_id"].clone(), event["kind"].clone()));
        });
        let mut previous_generation = None;
        for (turn, rejection) in [
            ("launch", Some("codex_runtime:launch_failed")),
            ("rejected", Some("codex_runtime:protocol_error")),
            ("retry", None),
            ("lost", None),
        ] {
            let mut args = make_codex_chat_args(&id, false, Some("p"), "m", None, None);
            args.turn_id = Some(turn.into());
            let result = llm_chat(
                main_test_window(&app),
                app.handle().clone(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                args,
            )
            .await;
            wait_desktop_conv_idle(&state, &id).await;
            if let Some(error) = rejection {
                assert_eq!(result.unwrap_err(), error);
                assert!(
                    transport.updates.lock().is_empty(),
                    "{turn} left an IM card"
                );
                assert!(ui.lock().is_empty(), "{turn} duplicated the command error");
                continue;
            }
            result.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !transport.updates.lock().last().is_some_and(|(_, tagged)| {
                    matches!(
                        tagged.update,
                        OutboundUpdate::Finish(_) | OutboundUpdate::Error(_)
                    )
                }) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("mirror terminal update");
            let updates = std::mem::take(&mut *transport.updates.lock());
            let generation = updates[0].1.generation;
            assert_ne!(previous_generation.replace(generation), Some(generation));
            assert!(updates
                .iter()
                .all(|(chat, u)| chat == "C1" && u.generation == generation));
            let mut expected = vec![
                OutboundUpdate::Start,
                OutboundUpdate::UserEcho("hello codex".into()),
            ];
            if turn == "retry" {
                expected.push(OutboundUpdate::Delta("done".into()));
                expected.push(OutboundUpdate::Finish("done".into()));
            } else {
                expected.push(OutboundUpdate::Error(
                    "codex_runtime:transport_closed".into(),
                ));
            }
            let actual: Vec<_> = updates.into_iter().map(|(_, u)| u.update).collect();
            assert_eq!(actual, expected);
            let events = std::mem::take(&mut *ui.lock());
            assert!(events.iter().all(|(id, _)| id == turn));
            for kind in ["user_message_committed", "chat_finished"] {
                assert_eq!(events.iter().filter(|(_, k)| k == kind).count(), 1);
            }
        }
        assert!(transport.pushes.lock().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn codex_turn_panic_fallback_emits_chat_finished_error_and_cleans_abort_flag() {
        use kaya_core::chat_runtime::codex_host::CodexTurnParams;
        use kaya_core::chat_runtime::RuntimeError;
        use kaya_core::gateway::pipeline::Protocol;
        use kaya_core::gateway::state::{EntryRoute, RouteAuth};

        struct PanickingCodexExecutor;

        #[async_trait::async_trait]
        impl CodexTurnExecutor for PanickingCodexExecutor {
            async fn run_turn(&self, _params: CodexTurnParams) -> Result<(), RuntimeError> {
                panic!("simulated codex host panic with /secret/path");
            }
        }

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let state = test_llm_state();
            let conv_id = state.conversations.create().await;
            let (abort_tx, abort_rx) = watch::channel(false);
            let my_sender = Arc::new(abort_tx);
            state
                .abort_flags
                .lock()
                .await
                .insert(conv_id.clone(), my_sender.clone());

            let lease = state.turn_lifecycle.register(
                conv_id.clone(),
                Some("turn_codex_panic".into()),
                "desktop".into(),
                None,
                Some("sess_panic".into()),
                Some("owner_panic".into()),
            );
            lease.activate();
            let recorder = Arc::new(RecordingSink::default());
            let sink: Arc<dyn LlmEventSink> =
                Arc::new(kaya_core::llm::events::IdentifiedLlmEventSink::new(
                    lease.sink(recorder.clone()),
                    Some("turn_codex_panic".into()),
                    Some("desktop"),
                    None,
                ));
            let tool_inputs =
                make_tool_inputs_for_test(&state, &conv_id, false, false, sink.clone());
            let tmp_log = tempfile::tempdir().expect("tempdir");

            let _ = execute_codex_desktop_turn(CodexDesktopTurnInputs {
                executor: Arc::new(PanickingCodexExecutor),
                lifecycle_lease: Arc::new(lease),
                user_commit: None,
                abort_flags: state.abort_flags.clone(),
                my_sender,
                abort_rx,
                conversations: state.conversations.clone(),
                conversation_id: conv_id.clone(),
                resume_fingerprint: None,
                domain_key: "unbound".to_string(),
                final_user_text: "panic me".to_string(),
                situation_prefix: None,
                images: vec![],
                handoff_summary: None,
                codex_route: crate::codex_runtime_tauri::ResolvedCodexRoute {
                    provider_id: "p_ds".to_string(),
                    model_id: "deepseek-v4.1-flash".to_string(),
                    wire_model: "kaya/deepseek-v4-1".to_string(),
                    protocol: Protocol::OpenAiResponses,
                    route: EntryRoute {
                        base_url: "https://api.deepseek.com/v1".to_string(),
                        model: "deepseek-v4.1-flash".to_string(),
                        api_key: Some("sk-ds".to_string()),
                        auth: RouteAuth::Bearer,
                        provider_id: "p_ds".to_string(),
                        protocol: Some(Protocol::OpenAiResponses),
                        route_id: "p_ds:deepseek-v4.1-flash".to_string(),
                        alias: "deepseek-v4-1".to_string(),
                        ..EntryRoute::default()
                    },
                    route_revision: 1,
                    is_limited_adapter: false,
                },
                builtin_auth: None,
                paid_authority: None,
                thinking_enabled: false,
                read_only_report: false,
                host_turn: false,
                must_reply: false,
                locale: Locale::ZhCn,
                trusted_root: state.trusted_root.clone(),
                memory_cwd: None,
                memory_caller: None,
                project_registry: None,
                codex_host: None,
                messages_for_reply_language: vec![],
                tool_inputs,
                native_options: Default::default(),
                caller_window_label: None,
                sink,
                app_log_dir: tmp_log.path().to_path_buf(),
            })
            .await;

            assert!(
                !state.abort_flags.lock().await.contains_key(&conv_id),
                "AbortFlagGuard must still clean abort_flags on Codex panic"
            );
            let events = recorder.snapshot();
            let finished = events
                .iter()
                .find_map(|ev| match ev {
                    LlmEvent::ChatFinished {
                        finish_reason,
                        error,
                        turn_id,
                        turn_origin,
                        ..
                    } => Some((
                        finish_reason.clone(),
                        error.clone(),
                        turn_id.clone(),
                        *turn_origin,
                    )),
                    _ => None,
                })
                .expect("panic fallback must emit ChatFinished");
            assert_eq!(finished.0, "error");
            let err_msg = finished.1.expect("error message must be present");
            assert!(
                !err_msg.contains("/secret/path"),
                "panic payload must never leak into ChatFinished"
            );
            assert_eq!(finished.2.as_deref(), Some("turn_codex_panic"));
            assert_eq!(finished.3, Some("desktop"));
        })
        .await
        .expect("codex panic fallback test timed out");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn codex_busy_gate_rejects_active_turn_and_in_flight_compaction_without_state_mutation() {
        use kaya_core::chat_runtime::codex_host::CodexCompactResult;
        use kaya_core::chat_runtime::RuntimeError;
        use tokio::sync::Notify;

        struct BlockingCompactHost {
            bound_conv: String,
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl crate::compact_tauri::CodexCompactHost for BlockingCompactHost {
            async fn has_conversation(&self, conversation_id: &str) -> bool {
                conversation_id == self.bound_conv
            }

            async fn compact_conversation(
                &self,
                _conversation_id: &str,
                _: (&str, &str),
                _abort_rx: tokio::sync::watch::Receiver<bool>,
            ) -> Result<CodexCompactResult, RuntimeError> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(CodexCompactResult::new(
                    "Compacted cleanly without sabotage".to_string(),
                    1,
                ))
            }
        }

        let _home_lock = crate::HOME_LOCK.lock();
        let _home_guard = crate::app_log_tauri::HomeGuard::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let state = Arc::new(test_llm_state());
            let channel = ChannelState::new();
            let conv_id = state.conversations.create().await;
            let codex_args = make_codex_chat_args(
                &conv_id,
                false,
                Some("p_ds"),
                "deepseek-v4.1-flash",
                None,
                None,
            );

            // 1. 活跃 Codex 回合在途时：ensure_codex_conversation_idle 与 register_desktop_turn_slot
            //    均须 fail-closed 返回 codex_runtime:turn_in_progress，不得发 abort 信号或覆写任何状态。
            let (existing_tx, existing_rx) = watch::channel(false);
            let existing_sender = Arc::new(existing_tx);
            state
                .abort_flags
                .lock()
                .await
                .insert(conv_id.clone(), existing_sender.clone());

            let err_pre = ensure_codex_conversation_idle(&state, &channel, &codex_args)
                .await
                .expect_err("active Codex turn must fail closed before side effects");
            assert_eq!(err_pre, "codex_runtime:turn_in_progress");

            let (new_tx, _new_rx) = watch::channel(false);
            let new_sender = Arc::new(new_tx);
            let err_reg =
                register_desktop_turn_slot(&state, &channel, &codex_args, true, &new_sender)
                    .await
                    .err()
                    .expect("register_desktop_turn_slot must reject busy Codex conv");
            assert_eq!(err_reg, "codex_runtime:turn_in_progress");

            assert!(
                !*existing_rx.borrow(),
                "busy Codex check must NEVER signal prev abort flag"
            );
            assert!(
                state
                    .abort_flags
                    .lock()
                    .await
                    .get(&conv_id)
                    .is_some_and(|s| Arc::ptr_eq(s, &existing_sender)),
                "existing abort_flags owner must remain untouched"
            );
            assert!(state.turn_lifecycle.snapshot().turns.is_empty());
            assert!(state.conversations.messages(&conv_id).await.is_empty());

            // 1b. host_turn 撞上 IM 在途回合仍沿用 host_turn_skipped: 前缀。
            channel
                .turn_origins()
                .lock()
                .await
                .insert(conv_id.clone(), kaya_core::channels::TurnOrigin::Im);
            let mut host_codex_args = make_codex_chat_args(
                &conv_id,
                false,
                Some("p_ds"),
                "deepseek-v4.1-flash",
                None,
                None,
            );
            host_codex_args.host_turn = true;
            let err_im = ensure_codex_conversation_idle(&state, &channel, &host_codex_args)
                .await
                .expect_err("host_turn must still skip in-flight IM turns");
            assert!(err_im.starts_with("host_turn_skipped:"), "got: {err_im}");
            channel.turn_origins().lock().await.remove(&conv_id);

            // 1c. Native Kaya（is_codex_runtime == false）保持既有「signal-prev 并覆盖」语义不变。
            let lease_kaya =
                register_desktop_turn_slot(&state, &channel, &codex_args, false, &new_sender)
                    .await
                    .expect("Native Kaya must retain signal-prev overwrite semantics");
            assert!(*existing_rx.borrow(), "Native Kaya must signal prev flag");
            assert!(state
                .abort_flags
                .lock()
                .await
                .get(&conv_id)
                .is_some_and(|s| Arc::ptr_eq(s, &new_sender)));
            drop(lease_kaya);
            state.abort_flags.lock().await.remove(&conv_id);

            // 2. Codex 压缩在途时：并发 Codex llm_chat 必须被拒且不得破坏压缩写盘。
            state
                .conversations
                .append_message(
                    &conv_id,
                    Message {
                        turn_identity: None,
                        id: "m_before_compact".into(),
                        role: Role::User,
                        content: "history before compact".into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        images: vec![],
                        created_at: 1,
                    },
                )
                .await;

            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let compact_host = Arc::new(BlockingCompactHost {
                bound_conv: conv_id.clone(),
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            });
            let state_bg = Arc::clone(&state);
            let host_bg = Arc::clone(&compact_host);
            let conv_bg = conv_id.clone();
            let compact_task = tokio::spawn(async move {
                crate::compact_tauri::try_compact_codex_conversation(
                    &state_bg,
                    host_bg.as_ref(),
                    &conv_bg,
                    Locale::En,
                )
                .await
            });
            entered.notified().await;

            // 压缩期间并发 Codex llm_chat 走同一 start_guard + busy gate：必须被拒！
            {
                let _start_guard = state.lock_desktop_chat_start(&conv_id).await;
                let err_during_compact =
                    ensure_codex_conversation_idle(&state, &channel, &codex_args)
                        .await
                        .expect_err("Codex chat during compaction must fail closed");
                assert_eq!(err_during_compact, "codex_runtime:turn_in_progress");
            }

            // 放行压缩：摘要必须完好落盘（无孤儿用户消息、无 desync）。
            release.notify_one();
            let compacted = compact_task
                .await
                .expect("compact join")
                .expect("compaction must succeed intact")
                .expect("must return Some(CompactResult)");
            assert_eq!(compacted.summary, "Compacted cleanly without sabotage");
            let msgs_after = state.conversations.messages(&conv_id).await;
            assert_eq!(msgs_after.len(), 1);
            assert!(msgs_after[0]
                .content
                .contains("Compacted cleanly without sabotage"));
        })
        .await
        .expect("codex busy gate test timed out");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn native_kaya_handoff_summary_is_ephemeral_scrubbed_capped_across_tool_steps_and_never_persisted(
    ) {
        use kaya_core::llm::conversation::ConversationStore;
        use kaya_core::llm::tool_registry::{Tool, ToolError, ToolRegistry, ToolResult};
        use kaya_core::llm::types::FinishReason;

        struct EchoStubTool;

        #[async_trait::async_trait]
        impl Tool for EchoStubTool {
            fn name(&self) -> &str {
                "echo_stub"
            }
            fn description(&self, _locale: Locale) -> std::borrow::Cow<'_, str> {
                std::borrow::Cow::Borrowed("echo test tool")
            }
            fn parameters_schema(&self, _locale: Locale) -> serde_json::Value {
                serde_json::json!({ "type": "object", "properties": {} })
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
                _abort_rx: tokio::sync::watch::Receiver<bool>,
                _locale: Locale,
            ) -> Result<ToolResult, ToolError> {
                Ok(ToolResult {
                    output: "stub tool ok".into(),
                    metadata: None,
                })
            }
        }

        #[derive(Default)]
        struct ReceiptSink {
            delivered: std::sync::atomic::AtomicUsize,
            committed: std::sync::atomic::AtomicUsize,
        }

        impl LlmEventSink for ReceiptSink {
            fn emit(&self, _: LlmEvent) {}

            fn handoff_accepted(&self) {
                self.delivered
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }

            fn handoff_committed(&self) {
                self.committed
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }

        struct RecordingMultiStepClient {
            captured: parking_lot::Mutex<Vec<ChatRequest>>,
            step: std::sync::atomic::AtomicUsize,
        }

        #[async_trait::async_trait]
        impl LLMClient for RecordingMultiStepClient {
            async fn stream_chat(
                &self,
                request: ChatRequest,
                _abort: tokio::sync::watch::Receiver<bool>,
            ) -> Result<
                std::pin::Pin<
                    Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>,
                >,
                LlmError,
            > {
                self.captured.lock().push(request);
                let idx = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let events = if idx == 0 {
                    vec![
                        Ok(StreamEvent::TextDelta {
                            message_id: "partial".into(),
                            delta: "partial response".into(),
                        }),
                        Err(LlmError::Network(
                            "fixture stream cut after first delta".into(),
                        )),
                    ]
                } else if idx == 1 {
                    vec![
                        Ok(StreamEvent::ToolCall {
                            message_id: "m_asst_1".into(),
                            tool_call_id: "tc_1".into(),
                            name: "echo_stub".into(),
                            args: serde_json::json!({}),
                        }),
                        Ok(StreamEvent::Finish {
                            message_id: "m_asst_1".into(),
                            finish_reason: FinishReason::ToolCalls,
                            usage: None,
                        }),
                    ]
                } else {
                    vec![
                        Ok(StreamEvent::TextDelta {
                            message_id: "m_asst_2".into(),
                            delta: "Final answer after tool step.".into(),
                        }),
                        Ok(StreamEvent::Finish {
                            message_id: "m_asst_2".into(),
                            finish_reason: FinishReason::Stop,
                            usage: None,
                        }),
                    ]
                };
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            // 1. None / 空白 / is_codex_runtime=true 全部为 None，原生无交接路径零行为变化。
            assert!(native_kaya_handoff_message(None, Locale::ZhCn).is_none());
            assert!(native_kaya_handoff_message(Some("   \n\t "), Locale::En).is_none());
            let codex_ephemeral = (!true)
                .then(|| {
                    native_kaya_handoff_message(
                        Some("User: codex handles handoff in developer_instructions"),
                        Locale::ZhCn,
                    )
                })
                .flatten();
            assert!(codex_ephemeral.is_none());

            // 2. Native Kaya (!is_codex_runtime) 携带超大且含敏感信息的 handoff_summary：
            //    强制二次 Strict 脱敏 + 8 KiB 封顶 + turn_identity: None。
            let raw_secret = "sk-proj-AAAABBBBCCCCDDDDEEEEFFFF11112222";
            let oversized_summary = format!(
                "User: 旧密钥 {raw_secret} 邮箱 alice@example.com\nUser: DB_PASSWORD=supersecret999\n{} TAIL_CONTEXT_MARKER",
                "中".repeat(3600)
            );
            let ephemeral_handoff = (!false)
                .then(|| native_kaya_handoff_message(Some(&oversized_summary), Locale::ZhCn))
                .flatten()
                .expect("native Kaya must build ephemeral handoff message");
            assert!(ephemeral_handoff.id.starts_with("m_handoff_"));
            assert_eq!(ephemeral_handoff.role, Role::User);
            assert!(ephemeral_handoff.turn_identity.is_none());
            assert!(ephemeral_handoff
                .content
                .contains("[Conversation Handoff Summary]"));
            assert!(ephemeral_handoff
                .content
                .ends_with("\n[/Conversation Handoff Summary]"));
            assert!(ephemeral_handoff.content.contains("TAIL_CONTEXT_MARKER"));
            assert!(!ephemeral_handoff.content.contains(raw_secret));
            assert!(!ephemeral_handoff.content.contains("alice@example.com"));
            assert!(!ephemeral_handoff.content.contains("supersecret999"));
            let body = ephemeral_handoff
                .content
                .split_once("\n\n")
                .map(|(_, b)| b)
                .and_then(|b| b.strip_suffix("\n[/Conversation Handoff Summary]"))
                .unwrap_or("");
            assert!(
                body.len() <= kaya_core::chat_runtime::handoff::HANDOFF_SUMMARY_MAX_BYTES,
                "handoff body must be capped at 8 KiB, got {}",
                body.len()
            );

            // 3. 真实持久化 ConversationStore::new_persistent(tempdir) + 多步工具回合：
            //    (a) 每一步发给模型的 ChatRequest.messages 均在 System 前缀之后、真实 User 之前携带交接消息；
            //    (b) 内存中的 ConversationStore 与磁盘上的 c_*.json 文件均零 m_handoff_ / 交接正文！
            let tmp = tempfile::tempdir().unwrap();
            let conv_dir = tmp.path().join("convs");
            std::fs::create_dir_all(&conv_dir).unwrap();
            let conversations = ConversationStore::new_persistent(conv_dir.clone()).await;
            let writer_handle = conversations.spawn_persistence_writer();
            let conv_id = conversations.create().await;

            let user_msg = Message {
                turn_identity: None,
                images: vec![],
                id: kaya_core::llm::types::new_user_message_id(false),
                role: Role::User,
                content: "Please continue in English from the previous context.".into(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                created_at: 100,
            };
            conversations
                .append_message(&conv_id, user_msg.clone())
                .await;

            let mut tools = ToolRegistry::new();
            tools.register(Arc::new(EchoStubTool));
            let tool_defs = tools.definitions(Locale::En);
            let client = Arc::new(RecordingMultiStepClient {
                captured: parking_lot::Mutex::new(Vec::new()),
                step: std::sync::atomic::AtomicUsize::new(0),
            });
            let receipts = Arc::new(ReceiptSink::default());
            use std::sync::atomic::Ordering;
            for completed in [false, true] {
            let abort_flags = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
            let (abort_tx, abort_rx) = watch::channel(false);
            let my_sender = Arc::new(abort_tx);
            abort_flags
                .lock()
                .await
                .insert(conv_id.clone(), my_sender.clone());
            let (batch_tx, _batch_rx) = watch::channel(false);
            let initial_msgs = conversations.messages(&conv_id).await;

            run_chat_loop_with_turn_scope(
                receipts.clone(),
                client.clone(),
                conversations.clone(),
                tools.clone(),
                conv_id.clone(),
                initial_msgs,
                tool_defs.clone(),
                "mock-model".into(),
                None,
                false,
                abort_rx,
                LlmEventEmitter::new(),
                Arc::new(batch_tx),
                abort_flags,
                my_sender,
                "sess_ephemeral".into(),
                false,
                "https://api.openai.com/v1".into(),
                tmp.path().to_string_lossy().into_owned(),
                Locale::En,
                None,
                Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
                None,
                false,
                false,
                false,
                None,
                None,
                None,
                Some(ephemeral_handoff.clone()),None,
            )
            .await;


                assert_eq!(receipts.delivered.load(Ordering::SeqCst), if completed { 2 } else { 1 });
                assert_eq!(receipts.committed.load(Ordering::SeqCst), usize::from(completed));
            }
            let captured = client.captured.lock().clone();
            assert_eq!(
                captured.len(),
                3,
                "expected failed delivery, tool call step and final answer step"
            );
            for (step_idx, req) in captured.iter().enumerate() {
                let sys_prefix_len = req
                    .messages
                    .iter()
                    .take_while(|m| m.role == Role::System)
                    .count();
                assert!(sys_prefix_len >= 1, "step {step_idx} must have system prompt");
                let handoff_pos = sys_prefix_len;
                let handoff = &req.messages[handoff_pos];
                assert!(
                    handoff.id.starts_with("m_handoff_"),
                    "step {step_idx} must inject ephemeral handoff right after System messages"
                );
                assert!(handoff.content.contains("[Conversation Handoff Summary]"));
                assert!(handoff.content.contains("TAIL_CONTEXT_MARKER"));
                assert!(!handoff.content.contains(raw_secret));
                assert!(!handoff.content.contains("alice@example.com"));
                assert!(!handoff.content.contains("supersecret999"));
                let user_after = &req.messages[handoff_pos + 1];
                assert_eq!(
                    user_after.id, user_msg.id,
                    "step {step_idx}: real user message must immediately follow ephemeral handoff"
                );
            }

            // 内存中的 ConversationStore 绝不得含任何 m_handoff_ 或交接摘要正文。
            let stored_msgs = conversations.messages(&conv_id).await;
            assert!(stored_msgs.iter().any(|m| m.id == user_msg.id));
            assert!(stored_msgs
                .iter()
                .any(|m| m.role == Role::Assistant && m.content.contains("Final answer")));
            assert!(
                stored_msgs.iter().all(|m| {
                    !m.id.starts_with("m_handoff_")
                        && !m.content.contains("[Conversation Handoff Summary]")
                        && !m.content.contains("TAIL_CONTEXT_MARKER")
                }),
                "ConversationStore in-memory must contain ZERO handoff messages: {stored_msgs:?}"
            );
            assert_eq!(
                kaya_core::llm::reply_language::latest_real_user_language(&stored_msgs),
                Some(Locale::En)
            );

            // 落盘 c_*.json 文件同样绝不得含任何 m_handoff_ 或交接摘要正文。
            drop(conversations);
            writer_handle.await.expect("writer flush");
            let persisted_json =
                std::fs::read_to_string(conv_dir.join(format!("{conv_id}.json")))
                    .expect("persisted conversation JSON must exist on disk");
            assert!(persisted_json.contains("Final answer after tool step."));
            assert!(!persisted_json.contains("m_handoff_"));
            assert!(!persisted_json.contains("[Conversation Handoff Summary]"));
            assert!(!persisted_json.contains("TAIL_CONTEXT_MARKER"));
        })
        .await
        .expect("native kaya ephemeral handoff test timed out");
    }

    fn handoff_source_view(state: &LLMState) -> kaya_core::llm::conversation::ConversationStore {
        let view = state.conversations.for_codex_chat(&["source"]);
        view.bind_handoff_erasure_epoch(0);
        view
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn handoff_clear_before_or_after_switch_never_dispatches_previous_epoch() {
        use crate::codex_runtime_tauri::{
            codex_clear_shared_memory, CodexRuntimeState, PrepareSwitchArgs,
        };
        use crate::gateway_tauri::GatewayTauriState;
        use kaya_core::chat_runtime::{codex_host::CodexTurnParams, ChatRuntimeKind, RuntimeError};
        use kaya_core::memory::{lease::ScopeAuthorityStore, scope::GLOBAL_SCOPE_KEY};
        use tauri::Manager;

        const CHILD_ROOT: &str = "KAYA_TEST_HANDOFF_CLEAR_ROOT";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            ScopeAuthorityStore::open_or_init(std::path::Path::new(&root), GLOBAL_SCOPE_KEY)
                .unwrap()
                .advance(true)
                .unwrap();
            return;
        }

        #[derive(Default)]
        struct Capture(parking_lot::Mutex<Vec<(String, Option<String>)>>);
        #[async_trait::async_trait]
        impl CodexTurnExecutor for Capture {
            async fn run_turn(&self, params: CodexTurnParams) -> Result<(), RuntimeError> {
                let user = params.user_commit.lock().take().unwrap();
                user.validate.await?;
                self.0
                    .lock()
                    .push((params.user_text, params.handoff_summary));
                user.commit.await?;
                Ok(())
            }
        }

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.handoff.clear".into());
        app.manage(CodexRuntimeState::new(
            tmp.path().into(),
            gw.consumer_bridge(),
        ));
        app.manage(gw);
        app.manage(AuthState::new(false));
        app.manage(test_llm_state());
        app.manage(crate::channel_tauri::ChannelState::new());
        app.manage(crate::remote_tauri::RemoteState::new());
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Active));
        let executor = Arc::new(Capture::default());
        app.manage(desktop_test_dispatch(executor.clone()));
        let state = app.state::<LLMState>();
        let codex = app.state::<CodexRuntimeState>();
        let send = async |id: &str, text: &str| {
            let mut args =
                make_codex_chat_args(id, false, Some("p"), "m", None, Some("OLD_CLIENT_COPY"));
            args.turn_id = Some(uuid::Uuid::new_v4().to_string());
            args.user_text = text.into();
            args.visible_user_text = Some(text.into());
            llm_chat(
                main_test_window(&app),
                app.handle().clone(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                args,
            )
            .await
            .unwrap();
            wait_desktop_conv_idle(&state, id).await;
        };
        let switch = async |id: &str| {
            codex
                .prepare_switch(
                    &state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(id.into()),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .unwrap()
        };
        let source = state.conversations.create().await;
        send(&source, "BEFORE_CLEAR").await;
        let queued = switch(&source).await;
        assert_eq!(
            queued.handoff_summary.as_deref(),
            Some("User: BEFORE_CLEAR")
        );
        codex_clear_shared_memory(app.state(), app.state())
            .await
            .unwrap();
        assert!(codex.pending_handoff(&queued.conversation_id).is_none());
        send(&queued.conversation_id, "AFTER_CLEAR").await;

        let rebuilt = switch(&source).await;
        assert!(rebuilt.handoff_summary.is_none());
        send(&rebuilt.conversation_id, "SECOND_TARGET").await;
        assert_eq!(
            state.conversations.messages(&source).await[0].content,
            "BEFORE_CLEAR"
        );

        // 另一进程只推进同一份持久代际，不会触发本进程的清队列回调。
        let foreign = switch(&queued.conversation_id).await;
        assert_eq!(
            foreign.handoff_summary.as_deref(),
            Some("User: AFTER_CLEAR")
        );
        let host = codex.current_chat_host();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD_ROOT, host.desktop_memory_root().unwrap())
            .output()
            .unwrap();
        assert!(
            child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
            "{child:?}"
        );
        assert!(codex.pending_handoff(&foreign.conversation_id).is_some());
        send(&foreign.conversation_id, "AFTER_FOREIGN_CLEAR").await;
        assert!(codex.pending_handoff(&foreign.conversation_id).is_none());
        let valid = switch(&foreign.conversation_id).await;
        send(&valid.conversation_id, "VALID_TARGET").await;

        // 领取后、签发本轮 proof 前清空：队列已撤销，但异步任务仍持有摘要副本。
        let racing = switch(&foreign.conversation_id).await;
        assert!(racing.handoff_summary.is_some());
        let scrub = state.scrub_level.lock().await;
        let clear_after_claim = async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !codex.handoff_claimed(&racing.conversation_id) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            codex_clear_shared_memory(app.state(), app.state())
                .await
                .unwrap();
            drop(scrub);
        };
        tokio::join!(
            send(&racing.conversation_id, "RACING_TARGET"),
            clear_after_claim
        );
        let captured = executor.0.lock();
        assert_eq!(captured.len(), 6);
        assert!(captured[..4].iter().all(|(_, summary)| summary.is_none()));
        assert_eq!(captured[4].1.as_deref(), Some("User: AFTER_FOREIGN_CLEAR"));
        assert!(captured[5].1.is_none());
        assert!(!format!("{:?}", &captured[1..]).contains("BEFORE_CLEAR"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn round1_llm_chat_codex_retry_reclaims_real_handoff_and_stops_replay_after_commit() {
        use crate::codex_runtime_tauri::{
            CodexRuntimeState, PrepareSwitchArgs, ResolvedCodexRoute,
        };
        use crate::gateway_tauri::GatewayTauriState;
        use kaya_core::{
            chat_runtime::{codex_host::CodexTurnParams, ChatRuntimeKind, RuntimeError},
            gateway::{pipeline::Protocol, state::EntryRoute},
            memory::types::MemoryScope,
        };
        struct PartialResponseExecutor {
            received: parking_lot::Mutex<Vec<Option<String>>>,
            abort_flags: Arc<
                tokio::sync::Mutex<std::collections::HashMap<String, Arc<watch::Sender<bool>>>>,
            >,
        }
        #[async_trait::async_trait]
        impl CodexTurnExecutor for PartialResponseExecutor {
            async fn run_turn(&self, params: CodexTurnParams) -> Result<(), RuntimeError> {
                let submit = params
                    .user_commit
                    .lock()
                    .take()
                    .expect("real desktop submit");
                submit.validate.await?;
                let turn = params.turn_identity.as_ref().unwrap().turn_id.as_deref();
                if turn == Some("rejected") {
                    return Err(RuntimeError::ProtocolError);
                }
                if turn == Some("accepted-then-stopped") {
                    self.abort_flags.lock().await[&params.conversation_id].send_replace(true);
                    submit.commit.await?;
                    return Err(RuntimeError::Interrupted);
                }
                submit.commit.await?;
                let first = {
                    let mut received = self.received.lock();
                    received.push(params.handoff_summary.clone());
                    received.len() == 1
                };
                if params.handoff_summary.is_some() {
                    params.sink.handoff_accepted();
                }
                if first {
                    return Err(RuntimeError::TransportClosed);
                }
                params.sink.handoff_committed();
                Ok(())
            }
        }
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.retry.round1".into());
        app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().into(),
            gw.consumer_bridge(),
        ));
        app.manage(gw);
        app.manage(AuthState::new(false));
        let mut llm = test_llm_state();
        llm.run_shell_cwd.clear();
        app.manage(llm);
        app.manage(crate::channel_tauri::ChannelState::new());
        app.manage(crate::remote_tauri::RemoteState::new());
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Active));
        let executor = Arc::new(PartialResponseExecutor {
            received: Default::default(),
            abort_flags: app.state::<LLMState>().abort_flags.clone(),
        });
        app.manage(DesktopCodexTestDispatch {
            executor: executor.clone(),
            route: ResolvedCodexRoute {
                provider_id: "p".into(),
                model_id: "m".into(),
                wire_model: "kaya/m".into(),
                protocol: Protocol::OpenAiResponses,
                route: EntryRoute::default(),
                route_revision: 1,
                is_limited_adapter: false,
            },
        });
        let state = app.state::<LLMState>();
        let source = state.conversations.create().await;
        let marker = "ORIGINAL_PREVIOUS_RUNTIME_TOPIC";
        handoff_source_view(&state)
            .append_messages_with_scope_for_turn(
                &source,
                vec![(
                    Message {
                        turn_identity: None,
                        id: "source".into(),
                        role: Role::User,
                        content: marker.into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        images: vec![],
                        created_at: 1,
                    },
                    Some(marker.into()),
                )],
                MemoryScope::Unbound,
                None,
                || Some(()),
            )
            .await;
        let codex = app.state::<CodexRuntimeState>();
        let prepared = codex
            .prepare_switch(
                &state,
                PrepareSwitchArgs {
                    old_conversation_id: Some(source),
                    target_runtime: ChatRuntimeKind::Codex,
                    carry_summary: true,
                },
            )
            .await
            .unwrap();
        let id = prepared.conversation_id;
        let expected_summary = prepared.handoff_summary.expect("prepared handoff summary");
        let pending = codex.pending_handoff(&id).expect("pending after prepare").0;
        assert_eq!(Some(&pending.id), prepared.handoff_id.as_ref());
        assert_eq!(pending.summary.text, expected_summary);
        for turn in [
            "rejected",
            "first",
            "retry",
            "third",
            "accepted-then-stopped",
        ] {
            let before = state.conversations.messages(&id).await.len();
            let mut args = make_codex_chat_args(&id, false, Some("p"), "m", None, None);
            args.turn_id = Some(turn.into());
            args.handoff_summary = Some("CLIENT_SUPPLIED_LEGACY_HANDOFF".into());
            let result = llm_chat(
                main_test_window(&app),
                app.handle().clone(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                args,
            )
            .await;
            let messages = state.conversations.messages(&id).await;
            if turn == "rejected" {
                assert_eq!(result.unwrap_err(), "codex_runtime:protocol_error");
                assert_eq!(messages.len(), before);
            } else {
                assert_eq!(messages.len(), before + 1);
                assert_eq!(messages.last().unwrap().id, result.unwrap());
            }
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while state.desktop_chat_cancellations.has_turn(&id)
                    || state.abort_flags.lock().await.contains_key(&id)
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                codex.pending_handoff(&id).is_some(),
                matches!(turn, "rejected" | "first")
            );
        }
        let received = executor.received.lock();
        assert_eq!(received.len(), 3);
        assert!(expected_summary.contains(marker));
        assert_eq!(received[0].as_deref(), Some(expected_summary.as_str()));
        assert_eq!(received[1], received[0]);
        assert!(received[2].is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn round1_llm_chat_unbound_real_dir_native_to_codex_handoff_delivers_and_cross_scope_fails_closed(
    ) {
        use crate::codex_runtime_tauri::{
            CodexRuntimeState, PrepareSwitchArgs, ResolvedCodexRoute,
        };
        use crate::gateway_tauri::GatewayTauriState;
        use kaya_core::{
            chat_runtime::{codex_host::CodexTurnParams, ChatRuntimeKind, RuntimeError},
            coordination::{engine::CoordinationEngine, model::ProjectEnrollment},
            gateway::{pipeline::Protocol, state::EntryRoute},
            memory::types::MemoryScope,
        };

        #[derive(Default)]
        struct CaptureHandoffExecutor(parking_lot::Mutex<Vec<Option<String>>>);
        #[async_trait::async_trait]
        impl CodexTurnExecutor for CaptureHandoffExecutor {
            async fn run_turn(&self, params: CodexTurnParams) -> Result<(), RuntimeError> {
                let submit = params
                    .user_commit
                    .lock()
                    .take()
                    .expect("real desktop submit");
                submit.validate.await?;
                submit.commit.await?;
                self.0.lock().push(params.handoff_summary.clone());
                if params.handoff_summary.is_some() {
                    params.sink.handoff_accepted();
                    params.sink.handoff_committed();
                }
                Ok(())
            }
        }

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        let unbound_dir = tmp.path().join("unbound-home/.kaya");
        let project_dir = tmp.path().join("enrolled-project");
        std::fs::create_dir_all(&unbound_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();

        let (engine, actor) =
            CoordinationEngine::spawn(tmp.path().join("work.sqlite"), "dev-handoff".into())
                .unwrap();
        let mut proj = engine
            .projects()
            .ensure_metadata_only(&project_dir)
            .await
            .unwrap();
        proj.enrollment = ProjectEnrollment::Enrolled;
        let enrolled_root = proj.canonical_root.clone();
        engine.projects().apply_project(proj, None);

        let app = tauri::test::mock_app();
        let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.unbound.handoff".into());
        app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().into(),
            gw.consumer_bridge(),
        ));
        app.manage(gw);
        app.manage(AuthState::new(false));
        let mut llm = test_llm_state();
        llm.run_shell_cwd = unbound_dir.to_string_lossy().into_owned();
        llm.coordination = Some(engine);
        app.manage(llm);
        app.manage(crate::channel_tauri::ChannelState::new());
        app.manage(crate::remote_tauri::RemoteState::new());
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Active));

        let executor = Arc::new(CaptureHandoffExecutor::default());
        app.manage(DesktopCodexTestDispatch {
            executor: executor.clone(),
            route: ResolvedCodexRoute {
                provider_id: "p".into(),
                model_id: "m".into(),
                wire_model: "kaya/m".into(),
                protocol: Protocol::OpenAiResponses,
                route: EntryRoute::default(),
                route_revision: 1,
                is_limited_adapter: false,
            },
        });

        let state = app.state::<LLMState>();
        let codex = app.state::<CodexRuntimeState>();
        let source = state.conversations.create().await;
        let marker = "UNBOUND_NATIVE_TO_CODEX_MARKER";
        handoff_source_view(&state)
            .append_messages_with_scope_for_turn(
                &source,
                vec![(
                    Message {
                        turn_identity: None,
                        id: "source_unbound".into(),
                        role: Role::User,
                        content: marker.into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        images: vec![],
                        created_at: 1,
                    },
                    Some(marker.into()),
                )],
                MemoryScope::Unbound,
                None,
                || Some(()),
            )
            .await;

        let prepared_same_scope = codex
            .prepare_switch(
                &state,
                PrepareSwitchArgs {
                    old_conversation_id: Some(source.clone()),
                    target_runtime: ChatRuntimeKind::Codex,
                    carry_summary: true,
                },
            )
            .await
            .unwrap();
        let expected_summary = prepared_same_scope
            .handoff_summary
            .clone()
            .expect("prepared unbound handoff summary");
        assert!(expected_summary.contains(marker));

        let mut args_unbound = make_codex_chat_args(
            &prepared_same_scope.conversation_id,
            false,
            Some("p"),
            "m",
            None,
            None,
        );
        args_unbound.turn_id = Some("unbound-same-scope".into());
        llm_chat(
            main_test_window(&app),
            app.handle().clone(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            args_unbound,
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state
                .desktop_chat_cancellations
                .has_turn(&prepared_same_scope.conversation_id)
                || state
                    .abort_flags
                    .lock()
                    .await
                    .contains_key(&prepared_same_scope.conversation_id)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let prepared_cross_scope = codex
            .prepare_switch(
                &state,
                PrepareSwitchArgs {
                    old_conversation_id: Some(source),
                    target_runtime: ChatRuntimeKind::Codex,
                    carry_summary: true,
                },
            )
            .await
            .unwrap();
        assert!(prepared_cross_scope.handoff_summary.is_some());
        let mut args_project = make_codex_chat_args(
            &prepared_cross_scope.conversation_id,
            false,
            Some("p"),
            "m",
            None,
            None,
        );
        args_project.turn_id = Some("cross-scope-project".into());
        args_project.memory_cwd = Some(enrolled_root);
        llm_chat(
            main_test_window(&app),
            app.handle().clone(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            args_project,
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state
                .desktop_chat_cancellations
                .has_turn(&prepared_cross_scope.conversation_id)
                || state
                    .abort_flags
                    .lock()
                    .await
                    .contains_key(&prepared_cross_scope.conversation_id)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let received = executor.0.lock();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].as_deref(), Some(expected_summary.as_str()));
        assert_eq!(
            received[1], None,
            "跨作用域（Unbound -> Enrolled Project）必须 fail-closed 丢弃交接"
        );
        let _ = actor.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn round1_llm_chat_rejects_oversized_image_before_user_commit() {
        use crate::codex_runtime_tauri::CodexRuntimeState;
        use crate::gateway_tauri::GatewayTauriState;
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.image.round1".into());
        app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().into(),
            gw.consumer_bridge(),
        ));
        app.manage(gw);
        app.manage(AuthState::new(false));
        app.manage(test_llm_state());
        app.manage(crate::channel_tauri::ChannelState::new());
        app.manage(crate::remote_tauri::RemoteState::new());
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Active));

        let state = app.state::<LLMState>();
        let id = state.conversations.create().await;
        let revision = state.conversations.revision(&id).await;
        let mut args = make_codex_chat_args(&id, false, Some("p"), "m", None, None);
        args.turn_id = Some("image".into());
        args.images = vec![ImageArgs {
            mime: "image/png".into(),
            data_base64: "A".repeat(1_048_576),
        }];
        let err = llm_chat(
            main_test_window(&app),
            app.handle().clone(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            args,
        )
        .await
        .unwrap_err();
        assert!(err.starts_with("images_invalid:"), "{err}");
        assert_eq!(state.conversations.revision(&id).await, revision);
        assert!(state.conversations.messages(&id).await.is_empty());
        assert!(state.turn_lifecycle.snapshot().turns.is_empty());
        assert!(!state.abort_flags.lock().await.contains_key(&id));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn round1_llm_abort_before_claim_does_not_leave_replay_source() {
        use crate::codex_runtime_tauri::{CodexRuntimeState, PrepareSwitchArgs};
        use kaya_core::{chat_runtime::ChatRuntimeKind, memory::types::MemoryScope};
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let gw = crate::gateway_tauri::GatewayTauriState::new(
            tmp.path().into(),
            "com.kaya.test.stop.round1".into(),
        );
        app.manage(test_llm_state());
        app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().into(),
            gw.consumer_bridge(),
        ));
        let state = app.state::<LLMState>();
        let codex = app.state::<CodexRuntimeState>();
        let source = state.conversations.create().await;
        handoff_source_view(&state)
            .append_messages_with_scope_for_turn(
                &source,
                vec![(
                    Message {
                        turn_identity: None,
                        id: "source".into(),
                        role: Role::User,
                        content: "old handoff".into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        images: vec![],
                        created_at: 1,
                    },
                    Some("old handoff".into()),
                )],
                MemoryScope::Unbound,
                None,
                || Some(()),
            )
            .await;
        let id = codex
            .prepare_switch(
                &state,
                PrepareSwitchArgs {
                    old_conversation_id: Some(source),
                    target_runtime: ChatRuntimeKind::Kaya,
                    carry_summary: true,
                },
            )
            .await
            .unwrap()
            .conversation_id;
        let (sender, abort) = watch::channel(false);
        let sender = Arc::new(sender);
        assert!(state
            .desktop_chat_cancellations
            .register(&id, Some("preflight"), &sender));
        assert!(!*abort.borrow());
        llm_abort(
            app.state(),
            app.state(),
            AbortArgs {
                conversation_id: id.clone(),
                turn_id: Some("preflight".into()),
            },
        )
        .await
        .unwrap();
        let mut args = make_codex_chat_args(&id, false, Some("p"), "m", None, None);
        args.turn_id = Some("preflight".into());
        assert!(
            claim_desktop_handoff(&codex, &args, Some(&MemoryScope::Unbound), &abort).is_none(),
            "an already stopped desktop admission claimed the handoff"
        );
        assert!(codex.pending_handoff(&id).is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn round2_llm_abort_fences_successor_claim_after_old_slot_releases() {
        use crate::codex_runtime_tauri::{CodexRuntimeState, PrepareSwitchArgs};
        use kaya_core::{chat_runtime::ChatRuntimeKind, memory::types::MemoryScope};
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let gw = crate::gateway_tauri::GatewayTauriState::new(
            tmp.path().into(),
            "com.kaya.test.stop.round1".into(),
        );
        app.manage(test_llm_state());
        app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().into(),
            gw.consumer_bridge(),
        ));
        let state = app.state::<LLMState>();
        let codex = app.state::<CodexRuntimeState>();
        let source = state.conversations.create().await;
        handoff_source_view(&state)
            .append_messages_with_scope_for_turn(
                &source,
                vec![(
                    Message {
                        turn_identity: None,
                        id: "source".into(),
                        role: Role::User,
                        content: "old handoff".into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        images: vec![],
                        created_at: 1,
                    },
                    Some("old handoff".into()),
                )],
                MemoryScope::Unbound,
                None,
                || Some(()),
            )
            .await;
        let id = codex
            .prepare_switch(
                &state,
                PrepareSwitchArgs {
                    old_conversation_id: Some(source),
                    target_runtime: ChatRuntimeKind::Kaya,
                    carry_summary: true,
                },
            )
            .await
            .unwrap()
            .conversation_id;
        let (old_tx, old_rx) = watch::channel(false);
        let old_tx = Arc::new(old_tx);
        assert!(state
            .desktop_chat_cancellations
            .register(&id, Some("old"), &old_tx));
        let (_, pending) = codex
            .claim_handoff(&id, "old", Some(&MemoryScope::Unbound), &old_rx)
            .unwrap();
        state
            .abort_flags
            .lock()
            .await
            .insert(id.clone(), old_tx.clone());

        let app_handle = app.handle().clone();
        let conv = id.clone();
        let observed = Arc::new(std::sync::Mutex::new(None));
        let successor = observed.clone();
        AFTER_EXACT_CANCEL_PUBLISH.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                assert!(*old_rx.borrow(), "A cancellation was published");
                let state = app_handle.state::<LLMState>();
                let codex = app_handle.state::<CodexRuntimeState>();
                {
                    let mut flags = state.abort_flags.try_lock().unwrap();
                    assert!(Arc::ptr_eq(&flags.remove(&conv).unwrap(), &old_tx));
                }
                drop(old_tx);

                let (new_tx, new_rx) = watch::channel(false);
                let new_tx = Arc::new(new_tx);
                assert!(state
                    .desktop_chat_cancellations
                    .register(&conv, Some("new"), &new_tx));
                assert!(state
                    .abort_flags
                    .try_lock()
                    .unwrap()
                    .insert(conv.clone(), new_tx)
                    .is_none());
                let mut args = make_codex_chat_args(&conv, false, Some("p"), "m", None, None);
                args.turn_id = Some("new".into());
                let claim =
                    claim_desktop_handoff(&codex, &args, Some(&MemoryScope::Unbound), &new_rx);
                *successor.lock().unwrap() = Some(claim.map(|(entry, _)| entry.id));
            }));
        });
        llm_abort(
            app.state(),
            app.state(),
            AbortArgs {
                conversation_id: id.clone(),
                turn_id: Some("old".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            *observed.lock().unwrap(),
            Some(None),
            "B replayed A's revoked source"
        );
        assert!(pending.lock().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn round1_llm_abort_revokes_old_claim_with_new_preflight_registered() {
        use crate::codex_runtime_tauri::{CodexRuntimeState, PrepareSwitchArgs};
        use kaya_core::{chat_runtime::ChatRuntimeKind, memory::types::MemoryScope};
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let gw = crate::gateway_tauri::GatewayTauriState::new(
            tmp.path().into(),
            "com.kaya.test.stop.round1".into(),
        );
        app.manage(test_llm_state());
        app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().into(),
            gw.consumer_bridge(),
        ));
        let state = app.state::<LLMState>();
        let codex = app.state::<CodexRuntimeState>();
        let source = state.conversations.create().await;
        handoff_source_view(&state)
            .append_messages_with_scope_for_turn(
                &source,
                vec![(
                    Message {
                        turn_identity: None,
                        id: "source".into(),
                        role: Role::User,
                        content: "old handoff".into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        images: vec![],
                        created_at: 1,
                    },
                    Some("old handoff".into()),
                )],
                MemoryScope::Unbound,
                None,
                || Some(()),
            )
            .await;
        let id = codex
            .prepare_switch(
                &state,
                PrepareSwitchArgs {
                    old_conversation_id: Some(source),
                    target_runtime: ChatRuntimeKind::Kaya,
                    carry_summary: true,
                },
            )
            .await
            .unwrap()
            .conversation_id;
        let (old_tx, old_rx) = watch::channel(false);
        let old_tx = Arc::new(old_tx);
        assert!(state
            .desktop_chat_cancellations
            .register(&id, Some("old"), &old_tx));
        assert!(codex
            .claim_handoff(&id, "old", Some(&MemoryScope::Unbound), &old_rx)
            .is_some());
        let (new_tx, new_rx) = watch::channel(false);
        let new_tx = Arc::new(new_tx);
        assert!(state
            .desktop_chat_cancellations
            .register(&id, Some("new"), &new_tx));
        llm_abort(
            app.state(),
            app.state(),
            AbortArgs {
                conversation_id: id.clone(),
                turn_id: Some("old".into()),
            },
        )
        .await
        .unwrap();
        assert!(*old_rx.borrow());
        assert!(!*new_rx.borrow());
        assert!(
            codex.pending_handoff(&id).is_none(),
            "stopped claimant remained replayable"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn abort_conversation_inner_clears_pending_handoff_preventing_resurrection_on_next_switch(
    ) {
        use crate::codex_runtime_tauri::{CodexRuntimeState, PrepareSwitchArgs};
        use kaya_core::chat_runtime::ChatRuntimeKind;

        let tmp = tempfile::tempdir().expect("tempdir");
        let llm_state = test_llm_state();
        let gw = crate::gateway_tauri::GatewayTauriState::new(
            tmp.path().to_path_buf(),
            "com.kaya.test.abort.handoff".into(),
        );
        let codex_runtime = CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().to_path_buf(),
            gw.consumer_bridge(),
        );

        let c1 = llm_state.conversations.create().await;
        handoff_source_view(&llm_state)
            .append_messages_with_scope_for_turn(
                &c1,
                vec![(
                    Message {
                        turn_identity: None,
                        id: "m_1".to_string(),
                        role: Role::User,
                        content: "Carry this handoff summary across switch".to_string(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        images: Vec::new(),
                        created_at: 1,
                    },
                    Some("Carry this handoff summary across switch".into()),
                )],
                kaya_core::memory::types::MemoryScope::Unbound,
                None,
                || Some(()),
            )
            .await;

        let s1 = codex_runtime
            .prepare_switch(
                &llm_state,
                PrepareSwitchArgs {
                    old_conversation_id: Some(c1),
                    target_runtime: ChatRuntimeKind::Codex,
                    carry_summary: true,
                },
            )
            .await
            .expect("first switch");
        assert!(s1.handoff_summary.is_some());

        // stopAgent() 触发 llm_abort -> abort_conversation_inner 必须同步清除 Rust 内存中的待交接摘要。
        abort_conversation_inner(&llm_state, &codex_runtime, &s1.conversation_id)
            .await
            .expect("abort succeeds");

        let s2 = codex_runtime
            .prepare_switch(
                &llm_state,
                PrepareSwitchArgs {
                    old_conversation_id: Some(s1.conversation_id),
                    target_runtime: ChatRuntimeKind::Kaya,
                    carry_summary: true,
                },
            )
            .await
            .expect("second switch after abort");
        assert_eq!(
            s2.handoff_summary, None,
            "aborted conversation must not resurrect cleared pending handoff on subsequent switch"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn native_chat_decide_and_extract_fail_closed_when_gateway_off_or_foreign_owned_zero_upstream(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        use wiremock::matchers::method as wm_method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream = MockServer::start().await;
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = hits.clone();
            Mock::given(wm_method("POST"))
                .respond_with(move |_: &wiremock::Request| {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).insert_header("connection", "close")
                })
                .mount(&upstream)
                .await;

            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.chat.off".into(),
            );
            let refresher: kaya_core::llm::yunhou_chat::TokenRefresher =
                Arc::new(|_| Box::pin(async { Ok("jwt-unused".to_string()) }));

            let lib_opts = chat_options_with_provider(None, "ds-v4", false, Some("p_ds"));
            let mut builtin_opts = chat_options_with_provider(None, "", true, None);
            builtin_opts.builtin_model = Some("deepseek-v4-flash".into());
            let mut legacy_opts = chat_options_with_provider(
                Some(&format!("{}/v1", upstream.uri())),
                "legacy-m",
                false,
                None,
            );
            legacy_opts.api_key = "sk-legacy".into();

            // 1. 网关停止/未运行时，llm_chat / llm_decide / llm_extract_tasks 三条路由均 fail-closed 返回 gateway_unavailable。
            for opts in [&lib_opts, &builtin_opts, &legacy_opts] {
                assert_eq!(
                    resolve_chat_gateway_route_with_state(
                        &gw,
                        opts,
                        Region::Cn,
                        false,
                        Some(refresher.clone()),
                        Some("conv_off"),
                    )
                    .await
                    .err()
                    .as_deref(),
                    Some("gateway_unavailable")
                );
                assert_eq!(
                    resolve_decide_gateway_route_with_state(
                        &gw,
                        opts,
                        Region::Cn,
                        false,
                        Some(refresher.clone()),
                    )
                    .await
                    .err()
                    .as_deref(),
                    Some("gateway_unavailable")
                );
                assert_eq!(
                    resolve_extract_gateway_route_with_state(
                        &gw,
                        opts,
                        Region::Cn,
                        false,
                        Some(refresher.clone()),
                    )
                    .await
                    .err()
                    .as_deref(),
                    Some("gateway_unavailable")
                );
            }

            // 2. 空 base_url 保留配置引导报错。
            let empty_legacy = chat_options_with_provider(None, "legacy-m", false, None);
            let err = resolve_extract_gateway_route_with_state(
                &gw,
                &empty_legacy,
                Region::Cn,
                false,
                None,
            )
            .await
            .err()
            .unwrap();
            assert!(err.contains("Base URL"), "got: {err}");

            // 3. ForeignOwned 时三条路由均返回 gateway_owner_blocked:<variant>。
            match kaya_core::gateway::config::claim_owner(tmp.path(), "com.kaya.other", 19739) {
                kaya_core::gateway::config::OwnerClaim::Acquired => {}
                other => panic!("unexpected owner claim: {other:?}"),
            }
            assert_eq!(
                resolve_chat_gateway_route_with_state(
                    &gw,
                    &legacy_opts,
                    Region::Cn,
                    false,
                    None,
                    Some("conv_owner"),
                )
                .await
                .err()
                .as_deref(),
                Some("gateway_owner_blocked:com.kaya.other")
            );
            assert_eq!(
                resolve_decide_gateway_route_with_state(&gw, &legacy_opts, Region::Cn, false, None)
                    .await
                    .err()
                    .as_deref(),
                Some("gateway_owner_blocked:com.kaya.other")
            );
            assert_eq!(
                resolve_extract_gateway_route_with_state(
                    &gw,
                    &legacy_opts,
                    Region::Cn,
                    false,
                    None
                )
                .await
                .err()
                .as_deref(),
                Some("gateway_owner_blocked:com.kaya.other")
            );
            assert_eq!(hits.load(Ordering::SeqCst), 0, "网关关闭或阻塞不得直连上游");
        })
        .await
        .expect("gateway off test timed out");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn native_chat_gateway_on_forwards_library_byok_ollama_and_legacy_byok_and_stops_mid_loop(
    ) {
        use kaya_core::gateway::config::{self, GatewayConfig};
        use kaya_core::gateway::pipeline::Protocol;
        use kaya_core::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};
        use kaya_core::llm::events::{spawn_batch_loop, LlmEventEmitter};
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        use wiremock::matchers::{method as wm_method, path as wm_path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home_guard = HomeGuard::new();
        tokio::time::timeout(Duration::from_secs(15), async {

            let upstream = MockServer::start().await;
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = hits.clone();
            let sse_text = |text: &str| {
                format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n\
                     data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}}}\n\n\
                     data: [DONE]\n\n"
                )
            };
            let sse_decide_tool = || {
                let args_json = r#"{"needs_tools":0.05,"needs_tools__confidence":0.95}"#;
                let tc = serde_json::json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_route_1",
                                "type": "function",
                                "function": {
                                    "name": "report_decision",
                                    "arguments": args_json
                                }
                            }]
                        }
                    }]
                });
                format!(
                    "data: {tc}\n\n\
                     data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n\
                     data: [DONE]\n\n"
                )
            };

            Mock::given(wm_method("POST"))
                .and(wm_path("/v1/chat/completions"))
                .respond_with(move |req: &wiremock::Request| {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let auth = req
                        .headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok());
                    if let Some(val) = auth {
                        assert!(
                            !val.contains("kayacp_"),
                            "kayacp_ 能力凭据绝不得泄露到上游: {val}"
                        );
                    }
                    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    let is_route_entry = body
                        .get("tools")
                        .and_then(|t| t.as_array())
                        .is_some_and(|arr| {
                            arr.iter().any(|item| {
                                item["function"]["name"] == "report_decision"
                            })
                        });
                    match body["model"].as_str() {
                        Some("ds-v4") => {
                            assert_eq!(auth, Some("Bearer sk-chat-byok"));
                            if is_route_entry {
                                ResponseTemplate::new(200)
                                    .insert_header("connection", "close")
                                    .set_body_raw(sse_decide_tool(), "text/event-stream")
                            } else {
                                ResponseTemplate::new(200)
                                    .insert_header("connection", "close")
                                    .set_body_raw(sse_text("chat-byok-ok"), "text/event-stream")
                            }
                        }
                        Some("llama3.2") => {
                            assert!(auth.is_none(), "免 key Ollama 不得携带 Authorization");
                            ResponseTemplate::new(200)
                                .insert_header("connection", "close")
                                .set_body_raw(sse_text("chat-ollama-ok"), "text/event-stream")
                        }
                        Some("legacy-m") => {
                            assert_eq!(auth, Some("Bearer sk-chat-legacy"));
                            ResponseTemplate::new(200)
                                .insert_header("connection", "close")
                                .set_body_raw(sse_text("chat-legacy-ok"), "text/event-stream")
                        }
                        other => panic!("unexpected upstream model: {other:?}"),
                    }
                })
                .mount(&upstream)
                .await;

            let tmp = tempfile::tempdir().expect("tempdir");
            let usage_dir = tmp.path().join("usage");
            std::fs::create_dir_all(&usage_dir).unwrap();
            config::save_config(
                tmp.path(),
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.chat.on".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_privacy(false);
            gw.core.set_usage(true);
            gw.core.set_usage_dir(usage_dir.clone());
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();

            let mut catalog = HashMap::new();
            for (pid, mid, key, auth) in [
                (
                    "p_ds",
                    "ds-v4",
                    Some("sk-chat-byok".to_string()),
                    RouteAuth::Bearer,
                ),
                ("p_ollama", "llama3.2", None, RouteAuth::Passthrough),
            ] {
                let route = EntryRoute {
                    base_url: format!("{}/v1", upstream.uri()),
                    model: mid.to_string(),
                    api_key: key,
                    auth,
                    oauth_bearer: false,
                    provider_id: pid.to_string(),
                    protocol: Some(Protocol::OpenAiChat),
                    route_id: format!("{pid}:{mid}"),
                    alias: mid.to_string(),
                    ..EntryRoute::default()
                };
                catalog.insert(
                    format!("{pid}:{mid}"),
                    CatalogEntry {
                        provider_id: pid.to_string(),
                        model_id: mid.to_string(),
                        slug: Some(mid.to_string()),
                        routes: [(Protocol::OpenAiChat, route)].into_iter().collect(),
                        ..CatalogEntry::default()
                    },
                );
            }
            gw.core.swap_snapshot(RouteSnapshot::assemble(
                HashMap::new(),
                HashMap::new(),
                catalog,
                ScrubLevel::Minimal,
                false,
                config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ));

            // 1. Library BYOK: route_entry + run_chat_loop(usage_meter: None) 全程走本地网关，且只由网关单次记账。
            let state = test_llm_state();
            let conv_id = state.conversations.create().await;
            let mut lib_opts = chat_options_with_provider(None, "ds-v4", false, Some("p_ds"));
            lib_opts.decision_enabled = true;
            let resolved_lib = resolve_chat_gateway_route_with_state(
                &gw,
                &lib_opts,
                Region::Cn,
                false,
                None,
                Some(&conv_id),
            )
            .await
            .unwrap();
            assert_eq!(
                resolved_lib.target.as_ref().unwrap().provider_id,
                "p_ds"
            );

            let aux_spec = build_native_chat_route_spec(&lib_opts, Region::Cn, false, None).unwrap();
            let auxiliary = crate::native_gateway_chat::resolve_native_aux_gateway_client_with_state(
                &gw, aux_spec, None, Some(&conv_id),
            ).await.unwrap();
            let slim = kaya_core::llm::decide::route_entry(
                &auxiliary.client,
                &lib_opts.model,
                "hello",
            )
            .await
            .expect("route_entry via gateway must succeed");
            assert!(slim);

            let user_msg = Message {
                turn_identity: None,
                images: vec![],
                id: "m_u_gw_1".into(),
                role: Role::User,
                content: "hello".into(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                created_at: 1,
            };
            state.conversations.append_message(&conv_id, user_msg).await;
            let msgs = state.conversations.messages(&conv_id).await;
            let (abort_tx, abort_rx) = watch::channel(false);
            let my_sender = Arc::new(abort_tx);
            let recorder = Arc::new(RecordingSink::default());
            let emitter = LlmEventEmitter::new();
            let batch_handle = spawn_batch_loop(recorder.clone(), emitter.clone(), conv_id.clone());
            let tools_reg = kaya_core::llm::tool_registry::ToolRegistry::new();
            kaya_core::llm::agent::run_chat_loop(
                recorder.clone(),
                resolved_lib.client.clone(),
                state.conversations.clone(),
                tools_reg,
                conv_id.clone(),
                msgs,
                vec![],
                lib_opts.model.clone(),
                None,
                false,
                abort_rx,
                emitter,
                batch_handle,
                state.abort_flags.clone(),
                my_sender,
                String::new(),
                false,
                resolved_lib.base_url.clone(),
                state.trusted_root.clone(),
                Locale::En,
                None,
                state.debug_turn_indexes.clone(),
                None,
                slim,
                false,
                false,
                None,
                None,
            )
            .await;

            let stored = state.conversations.messages(&conv_id).await;
            let recorded_events = recorder.snapshot();
            assert!(
                stored
                    .iter()
                    .any(|m| m.role == Role::Assistant && m.content == "chat-byok-ok"),
                "run_chat_loop must persist gateway reply; stored={stored:?}, events={recorded_events:?}"
            );

            // 验证用量只由网关按 agent = "kaya_native_chat" 记录，绝无 source = "chat" 双计。
            let mut usage_content = String::new();
            for _ in 0..40 {
                if let Ok(rd) = std::fs::read_dir(&usage_dir) {
                    for entry in rd.flatten() {
                        if let Ok(text) = std::fs::read_to_string(entry.path()) {
                            if text.contains("kaya_native_chat") {
                                usage_content.push_str(&text);
                            }
                        }
                    }
                }
                if !usage_content.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(
                usage_content.contains("\"agent\":\"kaya_native_chat\""),
                "gateway must record kaya_native_chat usage: {usage_content}"
            );
            assert!(
                !usage_content.contains("\"source\":\"chat\""),
                "desktop llm_chat must NOT double-count source=chat: {usage_content}"
            );
            let usage_events: Vec<serde_json::Value> = usage_content.lines()
                .map(|line| serde_json::from_str(line).unwrap()).collect();
            assert_eq!(usage_events.len(), 1, "route_entry must not add a usage event: {usage_content}");
            assert_eq!(usage_events[0]["agent"], "kaya_native_chat");

            // 2. Ollama keyless & LegacyByok 也走本地网关。
            let ollama_opts =
                chat_options_with_provider(None, "llama3.2", false, Some("p_ollama"));
            let resolved_ollama = resolve_chat_gateway_route_with_state(
                &gw,
                &ollama_opts,
                Region::Cn,
                false,
                None,
                None,
            )
            .await
            .unwrap();
            let (_tx, rx) = watch::channel(false);
            let mut s_ollama = resolved_ollama
                .client
                .stream_chat(
                    ChatRequest::one_shot("llama3.2".into(), "hi".into(), vec![]),
                    rx.clone(),
                )
                .await
                .unwrap();
            let mut ollama_out = String::new();
            while let Some(ev) = s_ollama.next().await {
                if let Ok(StreamEvent::TextDelta { delta, .. }) = ev {
                    ollama_out.push_str(&delta);
                }
            }
            drop(s_ollama);
            assert_eq!(ollama_out, "chat-ollama-ok");

            let mut legacy_opts = chat_options_with_provider(
                Some(&format!("{}/v1", upstream.uri())),
                "legacy-m",
                false,
                None,
            );
            legacy_opts.api_key = "sk-chat-legacy".into();
            let resolved_legacy = resolve_chat_gateway_route_with_state(
                &gw,
                &legacy_opts,
                Region::Cn,
                false,
                None,
                None,
            )
            .await
            .unwrap();
            let mut s_legacy = resolved_legacy
                .client
                .stream_chat(
                    ChatRequest::one_shot("legacy-m".into(), "hi".into(), vec![]),
                    rx.clone(),
                )
                .await
                .unwrap();
            let mut legacy_out = String::new();
            while let Some(ev) = s_legacy.next().await {
                if let Ok(StreamEvent::TextDelta { delta, .. }) = ev {
                    legacy_out.push_str(&delta);
                }
            }
            drop(s_legacy);
            assert_eq!(legacy_out, "chat-legacy-ok");

            let hits_before_stop = hits.load(Ordering::SeqCst);
            assert_eq!(hits_before_stop, 4); // route_entry + run_chat_loop + ollama + legacy

            // 3. 中途停网关后，已持有 client 的下一跳立即 fail-closed 返回 gateway_unavailable，零直连上游。
            gw.stop_live_listener_for_test().await;
            let err = match resolved_lib
                .client
                .stream_chat(
                    ChatRequest::one_shot("ds-v4".into(), "next hop".into(), vec![]),
                    rx,
                )
                .await
            {
                Ok(_) => panic!("stopped gateway must fail closed"),
                Err(e) => e,
            };
            assert!(
                matches!(err, LlmError::Api(ref msg) if msg == "gateway_unavailable"),
                "expected gateway_unavailable, got: {err:?}"
            );
            assert_eq!(hits.load(Ordering::SeqCst), hits_before_stop);
        })
        .await
        .expect("native chat gateway on test timed out");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn native_decide_and_extract_gateway_on_forward_through_gateway_and_preserve_contracts() {
        use kaya_core::gateway::config::{self, GatewayConfig};
        use kaya_core::gateway::pipeline::Protocol;
        use kaya_core::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        use wiremock::matchers::{method as wm_method, path as wm_path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream = MockServer::start().await;
            let saw_scrubbed_input = Arc::new(AtomicBool::new(false));
            let saw_scrubbed_c = saw_scrubbed_input.clone();

            Mock::given(wm_method("POST"))
                .and(wm_path("/v1/chat/completions"))
                .respond_with(move |req: &wiremock::Request| {
                    let auth = req
                        .headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok());
                    if let Some(val) = auth {
                        assert!(
                            !val.contains("kayacp_"),
                            "kayacp_ 能力凭据绝不得泄露到上游: {val}"
                        );
                    }
                    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    let body_str = body.to_string();
                    assert!(
                        !body_str.contains("sk-proj-SECRETDECIDE1111222233334444"),
                        "user_input_guard 必须在出网关前脱敏"
                    );
                    if body_str.contains("[REDACTED") {
                        saw_scrubbed_c.store(true, Ordering::SeqCst);
                    }
                    let is_decide = body
                        .get("tools")
                        .and_then(|t| t.as_array())
                        .is_some_and(|arr| {
                            arr.iter().any(|item| item["function"]["name"] == "report_decision")
                        });
                    if is_decide {
                        assert_eq!(auth, Some("Bearer sk-decide-byok"));
                        let tc = serde_json::json!({
                            "choices": [{
                                "delta": {
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_decide_1",
                                        "type": "function",
                                        "function": {
                                            "name": "report_decision",
                                            "arguments": r#"{"q1":"yes","q1__confidence":0.9}"#
                                        }
                                    }]
                                }
                            }]
                        });
                        let raw = format!(
                            "data: {tc}\n\n\
                             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n\
                             data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}}}\n\n\
                             data: [DONE]\n\n"
                        );
                        ResponseTemplate::new(200)
                            .insert_header("connection", "close")
                            .set_body_raw(raw, "text/event-stream")
                    } else {
                        assert_eq!(auth, Some("Bearer sk-extract-legacy"));
                        let raw = "data: {\"choices\":[{\"delta\":{\"content\":\"[{\\\"title\\\":\\\"Buy milk\\\"}]\"}}]}\n\n\
                                   data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                                   data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\n\
                                   data: [DONE]\n\n";
                        ResponseTemplate::new(200)
                            .insert_header("connection", "close")
                            .set_body_raw(raw, "text/event-stream")
                    }
                })
                .mount(&upstream)
                .await;

            let tmp = tempfile::tempdir().expect("tempdir");
            config::save_config(
                tmp.path(),
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.decide.extract".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            let usage_dir = tmp.path().join("usage-fixture");
            gw.core.set_usage_dir(usage_dir.clone());
            gw.core.set_usage(true);
            gw.core.set_privacy(false);
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();

            let route = EntryRoute {
                base_url: format!("{}/v1", upstream.uri()),
                model: "ds-v4".to_string(),
                api_key: Some("sk-decide-byok".to_string()),
                auth: RouteAuth::Bearer,
                oauth_bearer: false,
                provider_id: "p_ds".to_string(),
                protocol: Some(Protocol::OpenAiChat),
                route_id: "p_ds:ds-v4".to_string(),
                alias: "ds-v4".to_string(),
                ..EntryRoute::default()
            };
            let mut catalog = HashMap::new();
            catalog.insert(
                "p_ds:ds-v4".to_string(),
                CatalogEntry {
                    provider_id: "p_ds".to_string(),
                    model_id: "ds-v4".to_string(),
                    slug: Some("ds-v4".to_string()),
                    routes: [(Protocol::OpenAiChat, route)].into_iter().collect(),
                    ..CatalogEntry::default()
                },
            );
            gw.core.swap_snapshot(RouteSnapshot::assemble(
                HashMap::new(),
                HashMap::new(),
                catalog,
                ScrubLevel::Minimal,
                false,
                config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ));

            // 1. llm_decide 经网关（Library BYOK）+ guard_decide_state_text。
            let decide_opts = chat_options_with_provider(None, "ds-v4", false, Some("p_ds"));
            let decide_client = resolve_decide_gateway_route_with_state(
                &gw,
                &decide_opts,
                Region::Cn,
                false,
                None,
            )
            .await
            .unwrap();
            let decide_res = run_decide_with_client(
                &decide_client,
                &DecideArgs {
                    state_text: "key is sk-proj-SECRETDECIDE1111222233334444".into(),
                    questions: vec![DecideQuestionArgs {
                        id: "q1".into(),
                        instruction: "ok?".into(),
                        options: Some(vec!["yes".into(), "no".into()]),
                    }],
                    options: decide_opts,
                },
            )
            .await
            .expect("decide via gateway must succeed");
            assert_eq!(decide_res.answers.len(), 1);
            assert_eq!(decide_res.answers[0].choice.as_deref(), Some("yes"));
            assert!(saw_scrubbed_input.load(Ordering::SeqCst));

            // 2. llm_extract_tasks 经网关（LegacyByok）+ user_input_guard。
            let mut extract_opts = chat_options_with_provider(
                Some(&format!("{}/v1", upstream.uri())),
                "legacy-m",
                false,
                None,
            );
            extract_opts.api_key = "sk-extract-legacy".into();
            let extract_client = resolve_extract_gateway_route_with_state(
                &gw,
                &extract_opts,
                Region::Cn,
                false,
                None,
            )
            .await
            .unwrap();
            let tasks = run_extract_tasks_with_client(
                &extract_client,
                &ExtractTasksArgs {
                    user_text: "Buy milk with key sk-proj-SECRETDECIDE1111222233334444".into(),
                    options: extract_opts,
                },
            )
            .await
            .expect("extract via gateway must succeed");
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].title, "Buy milk");

            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(std::fs::read_dir(&usage_dir).map_or(true, |mut files| files.next().is_none()), "辅助调用不得产生用量事件");

            // 3. Builtin spec 口径：llm_decide 保留 builtin_model，llm_extract_tasks 保持 builtin_model = None。
            let mut builtin_opts = chat_options_with_provider(None, "", true, None);
            builtin_opts.builtin_model = Some("kimi-k2".into());
            assert!(matches!(
                build_native_chat_route_spec(
                    &builtin_opts,
                    Region::Cn,
                    false,
                    builtin_opts.builtin_model.clone(),
                )
                .unwrap(),
                crate::native_gateway_chat::NativeChatRouteSpec::Builtin {
                    builtin_model: Some(ref m),
                    ..
                } if m == "kimi-k2"
            ));
            assert!(matches!(
                build_native_chat_route_spec(&builtin_opts, Region::Cn, false, None).unwrap(),
                crate::native_gateway_chat::NativeChatRouteSpec::Builtin {
                    builtin_model: None,
                    ..
                }
            ));

            gw.stop_live_listener_for_test().await;
        })
        .await
        .expect("decide and extract gateway on test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn llm_chat_preflight_validates_images_before_gateway_and_probes_builtin_jwt_after_slot()
    {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.preflight.order".into(),
            );
            let codex_runtime =
                crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                    tmp.path().to_path_buf(),
                    gw.consumer_bridge(),
                );

            let mut native_builtin_with_image: ChatArgs =
                serde_json::from_value(serde_json::json!({
                    "conversation_id": "conv_img_builtin",
                    "user_text": "hi",
                    "options": {
                        "model": "",
                        "thinking_enabled": false,
                        "use_builtin_chat": true
                    },
                    "images": [{ "mime": "image/png", "data_base64": "QUJD" }]
                }))
                .unwrap();

            // 1. 内置模型合法图片不再触发 images_unsupported_builtin:。
            assert!(matches!(
                preflight_chat_images_and_codex(
                    None,
                    &native_builtin_with_image,
                    false,
                    &codex_runtime,
                    &gw,
                )
                .await,
                Ok(None)
            ));

            // 2. 非法图片同样在网关解析之前快败为 images_invalid:*。
            native_builtin_with_image.images[0].mime = "image/svg+xml".into();
            let err = preflight_chat_images_and_codex(
                None,
                &native_builtin_with_image,
                false,
                &codex_runtime,
                &gw,
            )
            .await
            .expect_err("invalid image must fail fast");
            assert!(err.starts_with("images_invalid:"), "got: {err}");

            // 3. Codex Builtin 带合法图片不再返回 builtin_chat_unsupported；网关关闭时快败为 gateway_unavailable。
            let mut codex_builtin_with_image =
                make_codex_chat_args("conv_codex_img", true, Some("p_ds"), "m", None, None);
            codex_builtin_with_image.images = vec![ImageArgs {
                mime: "image/png".into(),
                data_base64: "QUJD".into(),
            }];
            let err = preflight_chat_images_and_codex(
                None,
                &codex_builtin_with_image,
                true,
                &codex_runtime,
                &gw,
            )
            .await
            .expect_err("offline codex builtin with image must report gateway_unavailable");
            assert_eq!(err, "codex_runtime:gateway_unavailable");

            // 4. 启动网关后，Native Builtin 预检不触发 refresher；随后在 register_desktop_turn_slot
            //    登记 abort_flags 后再执行 probe_builtin_jwt_after_slot_with：
            //    - JWT 刷新窗口内点 ⏹（经 abort_flags 触发）→ 返回 Ok(true) 并清理 abort_flags；
            //    - JWT 失败 → 返回 Err(entitlement:...) 并清理 abort_flags。
            kaya_core::gateway::config::save_config(
                tmp.path(),
                &kaya_core::gateway::config::GatewayConfig {
                    port: 0,
                    ..kaya_core::gateway::config::GatewayConfig::default()
                },
            )
            .unwrap();
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            gw.start_live_listener_for_test().await.unwrap();

            let native_builtin_args: ChatArgs = serde_json::from_value(serde_json::json!({
                "conversation_id": "conv_deferred_jwt",
                "user_text": "hi",
                "options": {
                    "model": "",
                    "thinking_enabled": false,
                    "use_builtin_chat": true
                }
            }))
            .unwrap();

            assert!(matches!(
                preflight_chat_images_and_codex(
                    None,
                    &native_builtin_args,
                    false,
                    &codex_runtime,
                    &gw,
                )
                .await,
                Ok(None)
            ));
            let refresh_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let refresh_calls_c = refresh_calls.clone();
            let counting_refresher: kaya_core::llm::yunhou_chat::TokenRefresher =
                Arc::new(move |_| {
                    refresh_calls_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async { Ok("jwt-unused".to_string()) })
                });
            let _resolved = resolve_chat_gateway_route_with_state(
                &gw,
                &native_builtin_args.options,
                Region::Cn,
                false,
                Some(counting_refresher),
                Some(&native_builtin_args.conversation_id),
            )
            .await
            .expect("gateway on must build deferred builtin client");
            assert_eq!(
                refresh_calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "pre-flight must not invoke builtin refresher before slot registration"
            );

            let llm_state = test_llm_state();
            let channel = ChannelState::new();

            // 4a. 慢 JWT 刷新窗口内通过 abort_flags 触发 ⏹ → 早退 Ok(true) 且移除 abort_flags。
            let (abort_tx, abort_rx) = watch::channel(false);
            let sender = Arc::new(abort_tx);
            let _lease = register_desktop_turn_slot(
                &llm_state,
                &channel,
                &native_builtin_args,
                false,
                &sender,
            )
            .await
            .unwrap();
            let flags_clone = llm_state.abort_flags.clone();
            let conv_id = native_builtin_args.conversation_id.clone();
            let aborted = probe_builtin_jwt_after_slot_with(
                &llm_state,
                &native_builtin_args,
                false,
                async move {
                    if let Some(tx) = flags_clone.lock().await.get(&conv_id) {
                        let _ = tx.send(true);
                    }
                    Ok("jwt-after-abort".to_string())
                },
                &sender,
                &abort_rx,
            )
            .await
            .expect("aborted probe should return Ok(true)");
            assert!(aborted);
            assert!(!llm_state
                .abort_flags
                .lock()
                .await
                .contains_key(&native_builtin_args.conversation_id));

            // 4b. JWT 失败 → 返回 Err 并清理 abort_flags。
            let (abort_tx2, abort_rx2) = watch::channel(false);
            let sender2 = Arc::new(abort_tx2);
            let _lease2 = register_desktop_turn_slot(
                &llm_state,
                &channel,
                &native_builtin_args,
                false,
                &sender2,
            )
            .await
            .unwrap();
            let err = probe_builtin_jwt_after_slot_with(
                &llm_state,
                &native_builtin_args,
                false,
                async { Err("entitlement:login_required".to_string()) },
                &sender2,
                &abort_rx2,
            )
            .await
            .expect_err("failed probe must fail");
            assert_eq!(err, "entitlement:login_required");
            assert!(!llm_state
                .abort_flags
                .lock()
                .await
                .contains_key(&native_builtin_args.conversation_id));

            gw.stop_live_listener_for_test().await;
        })
        .await
        .expect("preflight order test timed out");
    }

    #[test]
    fn codex_image_preflight_reserves_fixed_user_item_echo_budget() {
        let args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": "image-budget", "user_text": "describe",
            "options": {"model": "m", "thinking_enabled": false, "runtime": "codex"},
            "images": [{"mime": "image/png", "data_base64": "A".repeat(1_048_576)}]
        }))
        .unwrap();
        assert!(
            validate_codex_image_frame_budget(&args).is_err(),
            "image payload alone exceeds the inbound cap after the fixed userMessage envelope"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn r1_2_codex_preflight_enforces_turn_start_image_frame_budget_before_commit() {
        use kaya_core::gateway::config;
        use kaya_core::gateway::pipeline::Protocol;
        use kaya_core::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};
        use std::collections::HashMap;

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.r1_2".into(),
            );
            let codex_runtime =
                crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                    tmp.path().to_path_buf(),
                    gw.consumer_bridge(),
                );
            let llm_state = test_llm_state();
            let conv_id = llm_state.conversations.create().await;

            gw.start_live_listener_for_test()
                .await
                .expect("start gateway test listener");
            let mut catalog = HashMap::new();
            catalog.insert(
                "p_ds:deepseek-v4.1-flash".to_string(),
                CatalogEntry {
                    provider_id: "p_ds".to_string(),
                    model_id: "deepseek-v4.1-flash".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://api.deepseek.com/v1".to_string(),
                            model: "deepseek-v4.1-flash".to_string(),
                            api_key: Some("sk-secret".to_string()),
                            auth: RouteAuth::Bearer,
                            provider_id: "p_ds".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            adapter: None,
                            route_id: "p_ds:deepseek-v4.1-flash".to_string(),
                            alias: "ds".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..CatalogEntry::default()
                },
            );
            gw.core.swap_snapshot(RouteSnapshot::assemble(
                HashMap::new(),
                HashMap::new(),
                catalog,
                ScrubLevel::Minimal,
                false,
                config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ));

            // 合法带图请求为固定 userMessage 回显预留入站空间。
            let mut normal_args = make_codex_chat_args(
                &conv_id,
                false,
                Some("p_ds"),
                "deepseek-v4.1-flash",
                None,
                None,
            );
            normal_args.images = vec![ImageArgs {
                mime: "image/png".into(),
                data_base64: "A".repeat(512 * 1024),
            }];
            assert!(validate_codex_image_frame_budget(&normal_args).is_ok());
            let res =
                preflight_chat_images_and_codex(None, &normal_args, true, &codex_runtime, &gw)
                    .await;
            if kaya_core::chat_runtime::codex_launch::platform_isolation_supported() {
                assert!(res.is_ok(), "bounded image must pass preflight: {res:?}");
            }

            // 单张图片经转义后的固定回显超过 1 MiB，预检必须拒绝。
            let secret_marker = "SECRET_RAW_PAYLOAD_MARKER";
            let mut escaped_oversize = make_codex_chat_args(
                &conv_id,
                false,
                Some("p_ds"),
                "deepseek-v4.1-flash",
                None,
                None,
            );
            escaped_oversize.user_text = secret_marker.into();
            escaped_oversize.images = vec![
                ImageArgs {
                    mime: "image/png".into(),
                    data_base64: "\"".repeat(6_990_504),
                };
                4
            ];
            let err =
                preflight_chat_images_and_codex(None, &escaped_oversize, true, &codex_runtime, &gw)
                    .await
                    .expect_err("oversized serialized turn/start frame must be rejected");
            assert!(err.starts_with("images_invalid:"), "got: {err}");
            assert!(
                !err.contains(secret_marker),
                "error must not leak user text"
            );

            // 超大文本也计入同一个 userMessage 回显。
            let mut text_plus_images_oversize = normal_args;
            text_plus_images_oversize.user_text = "x".repeat(6 * 1024 * 1024);
            let err_direct = validate_codex_chat_preflight(
                None,
                &text_plus_images_oversize,
                &codex_runtime,
                &gw,
            )
            .await
            .expect_err(
                "oversized text+images turn/start must fail in validate_codex_chat_preflight",
            );
            assert!(
                err_direct.starts_with("images_invalid:"),
                "got: {err_direct}"
            );

            // 预检拒绝后不得提交用户消息或登记回合槽位。
            assert!(llm_state.conversations.messages(&conv_id).await.is_empty());
            assert!(llm_state.abort_flags.lock().await.is_empty());
            assert!(llm_state.turn_lifecycle.snapshot().turns.is_empty());

            gw.stop_live_listener_for_test().await;
        })
        .await
        .expect("r1_2 codex image frame budget test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn r1_5_codex_preflight_waits_for_boot_settle_reports_owner_blocked_and_retries_snapshot_once(
    ) {
        use kaya_core::gateway::config;
        use kaya_core::gateway::pipeline::Protocol;
        use kaya_core::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            if !kaya_core::chat_runtime::codex_launch::platform_isolation_supported() {
                return;
            }
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = Arc::new(crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.r1_5".into(),
            ));
            let codex_runtime = Arc::new(
                crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                    tmp.path().to_path_buf(),
                    gw.consumer_bridge(),
                ),
            );
            let args = make_codex_chat_args(
                "conv_r1_5",
                false,
                Some("p_ds"),
                "deepseek-v4.1-flash",
                None,
                None,
            );

            let make_ds_catalog = |with_key: bool| {
                let mut catalog = HashMap::new();
                catalog.insert(
                    "p_ds:deepseek-v4.1-flash".to_string(),
                    CatalogEntry {
                        provider_id: "p_ds".to_string(),
                        model_id: "deepseek-v4.1-flash".to_string(),
                        routes: [(
                            Protocol::OpenAiResponses,
                            EntryRoute {
                                base_url: "https://api.deepseek.com/v1".to_string(),
                                model: "deepseek-v4.1-flash".to_string(),
                                api_key: with_key.then(|| "sk-secret".to_string()),
                                auth: RouteAuth::Bearer,
                                provider_id: "p_ds".to_string(),
                                protocol: Some(Protocol::OpenAiResponses),
                                adapter: None,
                                route_id: "p_ds:deepseek-v4.1-flash".to_string(),
                                alias: "ds".to_string(),
                                ..EntryRoute::default()
                            },
                        )]
                        .into_iter()
                        .collect(),
                        ..CatalogEntry::default()
                    },
                );
                catalog
            };

            // (a) 等待 boot settle 完成后成功解析路由。
            let (settle_tx, mut settle_rx) = watch::channel(false);
            let args_c = make_codex_chat_args(
                "conv_r1_5",
                false,
                Some("p_ds"),
                "deepseek-v4.1-flash",
                None,
                None,
            );
            let gw_c = Arc::clone(&gw);
            let cr_c = Arc::clone(&codex_runtime);
            let waiter = tokio::spawn(async move {
                validate_codex_chat_preflight_with_hooks(
                    &args_c,
                    &cr_c,
                    &gw_c,
                    Region::Cn,
                    false,
                    true,
                    async move {
                        while !*settle_rx.borrow_and_update() {
                            if settle_rx.changed().await.is_err() {
                                break;
                            }
                        }
                    },
                    || async { false },
                )
                .await
            });
            tokio::task::yield_now().await;
            assert!(!waiter.is_finished(), "preflight must wait for boot settle");

            gw.start_live_listener_for_test()
                .await
                .expect("start gateway test listener");
            gw.core.swap_snapshot(RouteSnapshot::assemble(
                HashMap::new(),
                HashMap::new(),
                make_ds_catalog(true),
                ScrubLevel::Minimal,
                false,
                config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ));
            let _ = settle_tx.send(true);
            let settled_route = waiter
                .await
                .expect("waiter join")
                .expect("preflight must succeed after boot settle");
            assert_eq!(settled_route.wire_model, "kaya/ds");

            // (c1) 冷快照缺失 model_unsupported：触发一次补偿推送后成功恢复。
            gw.core.swap_snapshot(RouteSnapshot::assemble(
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                ScrubLevel::Minimal,
                false,
                config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ));
            let pushes_missing = Arc::new(AtomicUsize::new(0));
            let pushes_missing_c = Arc::clone(&pushes_missing);
            let gw_push = Arc::clone(&gw);
            let recovered_missing = validate_codex_chat_preflight_with_hooks(
                &args,
                &codex_runtime,
                &gw,
                Region::Cn,
                false,
                true,
                std::future::ready(()),
                move || {
                    let count = Arc::clone(&pushes_missing_c);
                    let gw_inner = Arc::clone(&gw_push);
                    let cat = make_ds_catalog(true);
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        gw_inner.core.swap_snapshot(RouteSnapshot::assemble(
                            HashMap::new(),
                            HashMap::new(),
                            cat,
                            ScrubLevel::Minimal,
                            false,
                            config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
                        ));
                        true
                    }
                },
            )
            .await
            .expect("model_unsupported must recover via single compensating snapshot push");
            assert_eq!(pushes_missing.load(Ordering::SeqCst), 1);
            assert_eq!(recovered_missing.wire_model, "kaya/ds");

            // (c2) 冷快照缺失 credential_missing：触发一次补偿推送后成功恢复；
            //      若补偿后仍缺凭据，必须只重试一次并 fail-closed。
            gw.core.swap_snapshot(RouteSnapshot::assemble(
                HashMap::new(),
                HashMap::new(),
                make_ds_catalog(false),
                ScrubLevel::Minimal,
                false,
                config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ));
            let pushes_cred = Arc::new(AtomicUsize::new(0));
            let pushes_cred_c = Arc::clone(&pushes_cred);
            let gw_push2 = Arc::clone(&gw);
            let recovered_cred = validate_codex_chat_preflight_with_hooks(
                &args,
                &codex_runtime,
                &gw,
                Region::Cn,
                false,
                true,
                std::future::ready(()),
                move || {
                    let count = Arc::clone(&pushes_cred_c);
                    let gw_inner = Arc::clone(&gw_push2);
                    let cat = make_ds_catalog(true);
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        gw_inner.core.swap_snapshot(RouteSnapshot::assemble(
                            HashMap::new(),
                            HashMap::new(),
                            cat,
                            ScrubLevel::Minimal,
                            false,
                            config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
                        ));
                        true
                    }
                },
            )
            .await
            .expect("credential_missing must recover via single compensating snapshot push");
            assert_eq!(pushes_cred.load(Ordering::SeqCst), 1);
            assert_eq!(recovered_cred.wire_model, "kaya/ds");

            gw.core.swap_snapshot(RouteSnapshot::assemble(
                HashMap::new(),
                HashMap::new(),
                make_ds_catalog(false),
                ScrubLevel::Minimal,
                false,
                config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ));
            let pushes_fail = Arc::new(AtomicUsize::new(0));
            let pushes_fail_c = Arc::clone(&pushes_fail);
            let err_still_missing = validate_codex_chat_preflight_with_hooks(
                &args,
                &codex_runtime,
                &gw,
                Region::Cn,
                false,
                true,
                std::future::ready(()),
                move || {
                    let count = Arc::clone(&pushes_fail_c);
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        true
                    }
                },
            )
            .await
            .expect_err("persistent credential_missing must fail closed after 1 retry");
            assert_eq!(err_still_missing, "codex_runtime:credential_missing");
            assert_eq!(pushes_fail.load(Ordering::SeqCst), 1);

            // (b) 停机且被异 variant 占用时返回 gateway_owner_blocked:<variant>。
            gw.stop_live_listener_for_test().await;
            match config::claim_owner(tmp.path(), "com.kaya.other", 19739) {
                config::OwnerClaim::Acquired => {}
                other => panic!("unexpected owner claim: {other:?}"),
            }
            let err_owner = preflight_chat_images_and_codex(None, &args, true, &codex_runtime, &gw)
                .await
                .expect_err("foreign owner must fail closed with gateway_owner_blocked");
            assert_eq!(err_owner, "gateway_owner_blocked:com.kaya.other");
        })
        .await
        .expect("r1_5 codex preflight test timed out");
    }

    #[test]
    fn builtin_preflight_invokes_gateway_ready_hook_and_succeeds_after_recovery() {
        use kaya_core::gateway::config::{self, GatewayConfig, OwnerClaim};
        use kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID;
        use kaya_core::gateway::state::AdapterKind;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home_guard = crate::app_log_tauri::HomeGuard::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                if !kaya_core::chat_runtime::codex_launch::platform_isolation_supported() {
                    return;
                }
                let tmp = tempfile::tempdir().expect("tempdir");
                config::save_config(
                    tmp.path(),
                    &GatewayConfig {
                        port: 0,
                        ..GatewayConfig::default()
                    },
                )
                .expect("save config");
                let gw = Arc::new(crate::gateway_tauri::GatewayTauriState::new(
                    tmp.path().to_path_buf(),
                    "com.kaya.test.builtin_recovery_hook".into(),
                ));
                gw.core.set_app_log(false);
                gw.core.set_audit(false);
                gw.core.set_usage(false);
                gw.core.set_privacy(false);
                assert!(gw.live_endpoint().is_none());

                let codex_runtime = Arc::new(
                    crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                        tmp.path().to_path_buf(),
                        gw.consumer_bridge(),
                    ),
                );
                let builtin_args = make_codex_chat_args(
                    "conv_builtin_recover",
                    true,
                    None,
                    "stale-byok",
                    None,
                    None,
                );

                // 1. 通过 wait_for_settle hook 拉起未运行的监听，is_builtin_chat_args 预检成功返回 ResponsesToChat 路由。
                let hook_calls = Arc::new(AtomicUsize::new(0));
                let hook_calls_c = Arc::clone(&hook_calls);
                let gw_c = Arc::clone(&gw);
                let route_from_hook = validate_codex_chat_preflight_with_hooks(
                    &builtin_args,
                    &codex_runtime,
                    &gw,
                    Region::Cn,
                    false,
                    true,
                    async move {
                        hook_calls_c.fetch_add(1, Ordering::SeqCst);
                        gw_c.start_live_listener_for_test()
                            .await
                            .expect("hook must start listener");
                    },
                    || async { false },
                )
                .await
                .expect("builtin preflight must succeed after wait_for_settle recovery");
                assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
                assert_eq!(route_from_hook.provider_id, BUILTIN_CHAT_PROVIDER_ID);
                assert_eq!(
                    route_from_hook.route.adapter,
                    Some(AdapterKind::ResponsesToChat)
                );
                assert!(gw.live_endpoint().is_some());

                // 2. 未拉起监听时返回 codex_runtime:gateway_unavailable；被异 variant 占用时返回 gateway_owner_blocked:<variant>。
                gw.stop_live_listener_for_test().await;
                let err_unavail = validate_codex_chat_preflight_with_hooks(
                    &builtin_args,
                    &codex_runtime,
                    &gw,
                    Region::Cn,
                    false,
                    true,
                    std::future::ready(()),
                    || async { false },
                )
                .await
                .expect_err("stopped listener without recovery must fail closed");
                assert_eq!(err_unavail, "codex_runtime:gateway_unavailable");

                match config::claim_owner(tmp.path(), "com.kaya.other", 19739) {
                    OwnerClaim::Acquired => {}
                    other => panic!("unexpected owner claim: {other:?}"),
                }
                let err_blocked = validate_codex_chat_preflight_with_hooks(
                    &builtin_args,
                    &codex_runtime,
                    &gw,
                    Region::Cn,
                    false,
                    true,
                    std::future::ready(()),
                    || async { false },
                )
                .await
                .expect_err("foreign owner must fail closed");
                assert_eq!(err_blocked, "gateway_owner_blocked:com.kaya.other");

                // 3. 真实 AppHandle 入口 validate_codex_chat_preflight_inner(Some(app)) 必须对停机网关按需自愈，
                //    并在 ForeignOwned 时透传 gateway_owner_blocked:<variant>。
                let app_tmp = tempfile::tempdir().expect("app tempdir");
                config::save_config(
                    app_tmp.path(),
                    &GatewayConfig {
                        port: 0,
                        ..GatewayConfig::default()
                    },
                )
                .expect("save app config");
                let app = tauri::test::mock_app();
                app.manage(AuthState::new(false));
                let app_gw = crate::gateway_tauri::GatewayTauriState::new(
                    app_tmp.path().to_path_buf(),
                    "com.kaya.test.builtin_inner_recover".into(),
                );
                app_gw.core.set_app_log(false);
                app_gw.core.set_audit(false);
                app_gw.core.set_usage(false);
                app_gw.core.set_privacy(false);
                assert!(app_gw.live_endpoint().is_none());
                app.manage(app_gw);
                let app_codex =
                    crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                        app_tmp.path().to_path_buf(),
                        app.state::<crate::gateway_tauri::GatewayTauriState>()
                            .consumer_bridge(),
                    );

                let recovered_route = validate_codex_chat_preflight_inner(
                    Some(app.handle()),
                    &builtin_args,
                    &app_codex,
                    &app.state::<crate::gateway_tauri::GatewayTauriState>(),
                    Region::Cn,
                    false,
                    true,
                )
                .await
                .expect("validate_codex_chat_preflight_inner must recover stopped listener");
                assert_eq!(recovered_route.provider_id, BUILTIN_CHAT_PROVIDER_ID);
                assert_eq!(
                    recovered_route.route.adapter,
                    Some(AdapterKind::ResponsesToChat)
                );
                let gw_state = app.state::<crate::gateway_tauri::GatewayTauriState>();
                assert!(gw_state.live_endpoint().is_some());

                gw_state.stop_live_listener_for_test().await;
                match config::claim_owner(app_tmp.path(), "com.kaya.other", 19740) {
                    OwnerClaim::Acquired => {}
                    other => panic!("unexpected owner claim: {other:?}"),
                }
                let inner_blocked = validate_codex_chat_preflight_inner(
                    Some(app.handle()),
                    &builtin_args,
                    &app_codex,
                    &gw_state,
                    Region::Cn,
                    false,
                    true,
                )
                .await
                .expect_err("foreign owner in preflight_inner must fail closed");
                assert_eq!(inner_blocked, "gateway_owner_blocked:com.kaya.other");
                assert!(gw_state.live_endpoint().is_none());
            })
            .await
            .expect("builtin recovery preflight test timed out");
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn r1_6_unactivated_turn_lease_early_return_preserves_existing_holder_and_completed() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let state = Arc::new(test_llm_state());
            let channel = ChannelState::new();
            let conv_id = state.conversations.create().await;

            // 先激活一个既有的 holder（归属 owner_1）。
            let existing_lease = state.turn_lifecycle.register(
                conv_id.clone(),
                Some("turn_existing".into()),
                "desktop".into(),
                None,
                Some("session_1".into()),
                Some("owner_1".into()),
            );
            existing_lease.activate();
            let existing_rt_id = existing_lease.identity().runtime_turn_id.clone();

            let make_args_for_owner = |turn_id: &str, owner: &str| -> ChatArgs {
                serde_json::from_value(serde_json::json!({
                    "conversation_id": conv_id,
                    "user_text": "hello",
                    "turn_id": turn_id,
                    "chat_session_id": "session_2",
                    "owner_view_id": owner,
                    "options": {
                        "model": "m",
                        "thinking_enabled": false,
                        "use_builtin_chat": true
                    }
                }))
                .unwrap()
            };

            // 1. register_desktop_turn_slot 后因 probe_builtin_jwt_after_slot_with 报错早退：
            //    未调用 activate() 的 lease 在 drop 时不得覆写 holders / conversation_holders 或污染 completed。
            let args_jwt_err = make_args_for_owner("turn_jwt_err", "owner_1");
            let (tx1, rx1) = watch::channel(false);
            let sender1 = Arc::new(tx1);
            let lease_jwt_err =
                register_desktop_turn_slot(&state, &channel, &args_jwt_err, false, &sender1)
                    .await
                    .expect("register slot");
            let err = probe_builtin_jwt_after_slot_with(
                &state,
                &args_jwt_err,
                false,
                async { Err("entitlement:login_required".to_string()) },
                &sender1,
                &rx1,
            )
            .await
            .expect_err("probe error");
            assert_eq!(err, "entitlement:login_required");
            drop(lease_jwt_err);

            let snap_after_err = state.turn_lifecycle.snapshot();
            assert_eq!(snap_after_err.turns.len(), 1);
            assert_eq!(
                snap_after_err.turns[0].identity.runtime_turn_id,
                existing_rt_id
            );
            assert!(snap_after_err.turns[0].current_holder);

            // 2. register_desktop_turn_slot 后因 probe_builtin_jwt_after_slot_with 被 abort 早退，
            //    以及因 source_event duplicate 早退（drop 未激活 lease）：同样不覆写 holder / 不留 completed 记录。
            let args_abort = make_args_for_owner("turn_abort", "owner_1");
            let (tx2, rx2) = watch::channel(false);
            let sender2 = Arc::new(tx2);
            let lease_abort =
                register_desktop_turn_slot(&state, &channel, &args_abort, false, &sender2)
                    .await
                    .expect("register slot");
            let _ = sender2.send(true);
            let aborted = probe_builtin_jwt_after_slot_with(
                &state,
                &args_abort,
                false,
                async { Ok("jwt".to_string()) },
                &sender2,
                &rx2,
            )
            .await
            .expect("aborted probe returns Ok(true)");
            assert!(aborted);
            drop(lease_abort);

            let args_dup = make_args_for_owner("turn_dup", "owner_1");
            let (tx3, _rx3) = watch::channel(false);
            let sender3 = Arc::new(tx3);
            let lease_dup =
                register_desktop_turn_slot(&state, &channel, &args_dup, false, &sender3)
                    .await
                    .expect("register slot");
            // 模拟 source_event duplicate 早退路径：清理 abort_flags 后 drop 未激活 lease。
            remove_abort_flag(&state, &args_dup.conversation_id, &sender3).await;
            drop(lease_dup);

            let snap_after_dup = state.turn_lifecycle.snapshot();
            assert_eq!(snap_after_dup.turns.len(), 1);
            assert_eq!(
                snap_after_dup.turns[0].identity.runtime_turn_id,
                existing_rt_id
            );
            assert!(snap_after_dup.turns[0].current_holder);

            // 3. 预提交校验全部通过后，显式 activate() 才将 holder 切换给新回合。
            let args_commit = make_args_for_owner("turn_commit", "owner_1");
            let (tx4, _rx4) = watch::channel(false);
            let sender4 = Arc::new(tx4);
            let lease_commit =
                register_desktop_turn_slot(&state, &channel, &args_commit, false, &sender4)
                    .await
                    .expect("register slot");
            lease_commit.activate();
            let committed_rt_id = lease_commit.identity().runtime_turn_id.clone();

            let snap_after_commit = state.turn_lifecycle.snapshot();
            assert_eq!(snap_after_commit.turns.len(), 2);
            let old_turn = snap_after_commit
                .turns
                .iter()
                .find(|t| t.identity.runtime_turn_id == existing_rt_id)
                .expect("existing turn");
            let new_turn = snap_after_commit
                .turns
                .iter()
                .find(|t| t.identity.runtime_turn_id == committed_rt_id)
                .expect("committed turn");
            assert!(!old_turn.current_holder);
            assert!(new_turn.current_holder);

            drop(lease_commit);
            drop(existing_lease);
        })
        .await
        .expect("r1_6 deferred activate test timed out");
    }

    struct RegistryBackedRemoteBridge {
        registry: kaya_core::remote::peer_agent_access::RemoteAgentRegistry,
        writes: std::sync::atomic::AtomicUsize,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl RegistryBackedRemoteBridge {
        fn new(registry: kaya_core::remote::peer_agent_access::RemoteAgentRegistry) -> Self {
            Self {
                registry,
                writes: std::sync::atomic::AtomicUsize::new(0),
                reads: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl kaya_core::remote::peer_agent_access::RemoteAgentBridge for RegistryBackedRemoteBridge {
        fn self_device_id(&self) -> Option<String> {
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAA".into())
        }

        fn list_agents(
            &self,
            device_id: Option<&str>,
        ) -> Vec<kaya_core::remote::peer_agent_access::RemoteAgentEntry> {
            self.registry.list(device_id)
        }

        fn resolve_remote(
            &self,
            pane_id: &str,
            device_id: Option<&str>,
        ) -> kaya_core::remote::peer_agent_access::TargetResolution {
            self.registry.resolve_remote(pane_id, device_id)
        }

        async fn read_screen(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<
            kaya_core::remote::peer_agent_access::RemoteReadOutput,
            kaya_core::remote::peer_protocol::PeerErrorCode,
        > {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(kaya_core::remote::peer_agent_access::RemoteReadOutput {
                text: "screen ok".into(),
                truncated: false,
            })
        }

        async fn read_report(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<
            kaya_core::remote::peer_agent_access::RemoteReadOutput,
            kaya_core::remote::peer_protocol::PeerErrorCode,
        > {
            Ok(kaya_core::remote::peer_agent_access::RemoteReadOutput {
                text: "report ok".into(),
                truncated: false,
            })
        }

        async fn write_input(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _input: kaya_core::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<
            kaya_core::remote::peer_agent_access::RemoteWriteOutcome,
            kaya_core::remote::peer_protocol::PeerErrorCode,
        > {
            self.writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(
                kaya_core::remote::peer_agent_access::RemoteWriteOutcome::Ok {
                    duplicate_warning: None,
                },
            )
        }

        async fn answer_menu(
            &self,
            _target: &kaya_core::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), kaya_core::remote::peer_protocol::PeerErrorCode> {
            Ok(())
        }

        async fn send_grant_decision(
            &self,
            _device_id: &str,
            _grant_id: &str,
            _pane_id: &str,
            _agent_id: &str,
            _generation: &str,
            _approved: bool,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    fn remote_appeared_event(
        pane_id: &str,
        agent_id: &str,
        generation: &str,
    ) -> kaya_core::remote::peer_protocol::PeerAgentEventV2 {
        kaya_core::remote::peer_protocol::PeerAgentEventV2 {
            pane_id: pane_id.into(),
            agent_id: agent_id.into(),
            generation: generation.into(),
            event_kind: kaya_core::remote::peer_protocol::PeerAgentEventKind::Appeared,
            access_mode: kaya_core::remote::peer_protocol::PeerAccessMode::Control,
            excerpt: None,
            cwd: Some("/work/repo".into()),
            project: Some("repo".into()),
            repo_key: None,
            git_branch: None,
            instance_number: Some(1),
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        }
    }

    fn remote_binding(
        device_id: Option<&str>,
        pane_id: &str,
        agent_id: &str,
        generation: Option<&str>,
    ) -> kaya_core::llm::agent_binding::AgentTargetBinding {
        kaya_core::llm::agent_binding::AgentTargetBinding {
            tab_id: pane_id.into(),
            agent_id: agent_id.into(),
            display_name: "Claude Code".into(),
            label: "Claude Code #1".into(),
            recent_activity: None,
            device_id: device_id.map(str::to_owned),
            device_name: device_id.map(|_| "RemoteMac".into()),
            generation: generation.map(str::to_owned),
        }
    }

    #[test]
    fn validate_and_pin_remote_target_rejects_missing_stale_or_mismatched_target() {
        use kaya_core::remote::peer_agent_access::{RemoteAgentBridge, RemoteAgentRegistry};

        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let registry = RemoteAgentRegistry::new();
        assert!(registry.apply_event(
            dev_id,
            "RemoteMac",
            &remote_appeared_event("pane-1", "claude-code", "10:1"),
            1_000,
        ));
        let bridge: Arc<dyn RemoteAgentBridge> =
            Arc::new(RegistryBackedRemoteBridge::new(registry.clone()));

        // 本机目标（device_id = None）原样放行、不钉死。
        let local = remote_binding(None, "pane-1", "claude-code", None);
        let (pin, passed) =
            validate_and_pin_remote_target(Some(&local), Some(bridge.clone())).unwrap();
        assert!(pin.is_none());
        assert!(passed.is_some());

        // 缺 generation → stale_remote_target:
        let no_gen = remote_binding(Some(dev_id), "pane-1", "claude-code", None);
        let err = validate_and_pin_remote_target(Some(&no_gen), Some(bridge.clone()))
            .err()
            .expect("missing generation must fail");
        assert_eq!(
            err,
            format!("stale_remote_target:claude-code@pane-1#{dev_id}")
        );

        // 非法 generation 格式 → stale_remote_target:
        let bad_gen = remote_binding(Some(dev_id), "pane-1", "claude-code", Some("not-a-gen"));
        let err = validate_and_pin_remote_target(Some(&bad_gen), Some(bridge.clone()))
            .err()
            .expect("invalid generation must fail");
        assert_eq!(
            err,
            format!("stale_remote_target:claude-code@pane-1#{dev_id}")
        );

        // 陈旧 generation → stale_remote_target:
        let stale_gen = remote_binding(Some(dev_id), "pane-1", "claude-code", Some("9:1"));
        let err = validate_and_pin_remote_target(Some(&stale_gen), Some(bridge.clone()))
            .err()
            .expect("stale generation must fail");
        assert_eq!(
            err,
            format!("stale_remote_target:claude-code@pane-1#{dev_id}")
        );

        // agent_id 不匹配 → stale_remote_target:
        let wrong_agent = remote_binding(Some(dev_id), "pane-1", "codex", Some("10:1"));
        let err = validate_and_pin_remote_target(Some(&wrong_agent), Some(bridge.clone()))
            .err()
            .expect("mismatched agent_id must fail");
        assert_eq!(err, format!("stale_remote_target:codex@pane-1#{dev_id}"));

        // 缺少 remote_bridge → stale_remote_target:
        let valid_target = remote_binding(Some(dev_id), "pane-1", "claude-code", Some("10:1"));
        let err = validate_and_pin_remote_target(Some(&valid_target), None)
            .err()
            .expect("missing bridge must fail");
        assert_eq!(
            err,
            format!("stale_remote_target:claude-code@pane-1#{dev_id}")
        );

        // 非法 device_id → stale_remote_target:
        let bad_dev = remote_binding(Some("bad dev!"), "pane-1", "claude-code", Some("10:1"));
        let err = validate_and_pin_remote_target(Some(&bad_dev), Some(bridge))
            .err()
            .expect("invalid device_id must fail");
        assert!(err.starts_with("stale_remote_target:"));
    }

    #[tokio::test]
    async fn validate_and_pin_remote_target_pins_generation_and_rejects_mid_turn_rotation() {
        use kaya_core::remote::peer_agent_access::{
            PinnedRemoteTarget, RemoteAgentRegistry, RemoteGrantOrigin, RemoteWriteInput,
            TargetResolution,
        };
        use kaya_core::remote::peer_protocol::PeerErrorCode;

        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let registry = RemoteAgentRegistry::new();
        assert!(registry.apply_event(
            dev_id,
            "RemoteMac",
            &remote_appeared_event("pane-1", "claude-code", "10:1"),
            1_000,
        ));
        let inner = Arc::new(RegistryBackedRemoteBridge::new(registry.clone()));
        let target = remote_binding(Some(dev_id), "pane-1", "claude-code", Some("10:1"));

        let (pin, pinned_opt) =
            validate_and_pin_remote_target(Some(&target), Some(inner.clone())).unwrap();
        assert_eq!(
            pin,
            Some(PinnedRemoteTarget {
                device_id: dev_id.into(),
                pane_id: "pane-1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
            })
        );
        let pinned = pinned_opt.expect("pinned bridge");

        // 回合初段 gen=10:1 时，解析、读屏与写入均成功。
        let entry_gen1 = match pinned.resolve_remote("pane-1", Some(dev_id)) {
            TargetResolution::Remote(entry) => *entry,
            other => panic!("expected Remote for gen-1, got {other:?}"),
        };
        assert_eq!(entry_gen1.generation, "10:1");
        assert!(pinned.read_screen(&entry_gen1, None, true).await.is_ok());
        assert!(pinned
            .write_input(
                &entry_gen1,
                RemoteWriteInput {
                    text: Some("hello".into()),
                    key: None,
                    submit: true,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-1".into(),
                    },
                },
            )
            .await
            .is_ok());
        assert_eq!(inner.reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(inner.writes.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 回合中途对端同 pane 换代为 10:2，钉死桥接必须立即以 StaleInstance 拒绝一切操作。
        assert!(registry.apply_event(
            dev_id,
            "RemoteMac",
            &remote_appeared_event("pane-1", "claude-code", "10:2"),
            2_000,
        ));
        assert_eq!(
            pinned.resolve_remote("pane-1", Some(dev_id)),
            TargetResolution::StaleInstance
        );
        assert!(
            pinned.list_agents(Some(dev_id)).is_empty(),
            "换代后的同 pane 实例不得再出现在钉死桥接列表中"
        );
        assert_eq!(
            pinned
                .read_screen(&entry_gen1, None, true)
                .await
                .unwrap_err(),
            PeerErrorCode::StaleInstance
        );
        assert_eq!(
            pinned
                .write_input(
                    &entry_gen1,
                    RemoteWriteInput {
                        text: Some("late write".into()),
                        key: None,
                        submit: true,
                        queue_on_grant: false,
                        origin: RemoteGrantOrigin::Desktop {
                            conversation_id: "conv-1".into(),
                        },
                    },
                )
                .await
                .unwrap_err(),
            PeerErrorCode::StaleInstance
        );
        let mut entry_gen2 = entry_gen1.clone();
        entry_gen2.generation = "10:2".into();
        assert_eq!(
            pinned
                .write_input(
                    &entry_gen2,
                    RemoteWriteInput {
                        text: Some("hijacked gen2".into()),
                        key: None,
                        submit: true,
                        queue_on_grant: false,
                        origin: RemoteGrantOrigin::Desktop {
                            conversation_id: "conv-1".into(),
                        },
                    },
                )
                .await
                .unwrap_err(),
            PeerErrorCode::StaleInstance
        );
        assert_eq!(
            inner.writes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "换代后绝不得向内层桥接发出任何新写入"
        );
    }

    #[derive(Default)]
    struct AgyIsolationMirrorTransport {
        updates: parking_lot::Mutex<Vec<(String, kaya_core::channels::outbound::TaggedUpdate)>>,
        pushes: parking_lot::Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl kaya_core::channels::outbound::ChannelTransport for AgyIsolationMirrorTransport {
        async fn send_update(
            &self,
            chat_id: &str,
            update: &kaya_core::channels::outbound::TaggedUpdate,
        ) -> Result<(), String> {
            self.updates
                .lock()
                .push((chat_id.to_owned(), update.clone()));
            Ok(())
        }

        async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
            self.pushes
                .lock()
                .push((chat_id.to_owned(), text.to_owned()));
            Ok(())
        }
    }

    struct AgyIsolationScriptedClient {
        steps: parking_lot::Mutex<std::collections::VecDeque<Vec<StreamEvent>>>,
        requests: parking_lot::Mutex<Vec<ChatRequest>>,
    }

    impl AgyIsolationScriptedClient {
        fn new(steps: Vec<Vec<StreamEvent>>) -> Self {
            Self {
                steps: parking_lot::Mutex::new(steps.into()),
                requests: parking_lot::Mutex::new(Vec::new()),
            }
        }

        fn take_requests(&self) -> Vec<ChatRequest> {
            std::mem::take(&mut *self.requests.lock())
        }
    }

    #[async_trait::async_trait]
    impl LLMClient for AgyIsolationScriptedClient {
        async fn stream_chat(
            &self,
            request: ChatRequest,
            _abort_rx: watch::Receiver<bool>,
        ) -> Result<
            std::pin::Pin<Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>>,
            LlmError,
        > {
            self.requests.lock().push(request);
            let events = self.steps.lock().pop_front().unwrap_or_default();
            Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
        }
    }

    fn text_assert_no_leaked_agy_content(haystack: &str, context: &str) {
        for forbidden in [
            "antigravity-cli",
            "secret-agy-repo",
            "SECRET_AGY_SCREEN_LINE",
            "SECRET_AGY_SCROLLBACK_LINE",
            "SECRET_AGY_MIDTURN",
            "agy_status",
            "local_read_only",
            "本机只读 AGY 态势",
            "Local read-only AGY status",
        ] {
            assert!(
                !haystack.contains(forbidden),
                "{context} must not contain {forbidden:?}: {haystack}"
            );
        }
    }

    fn text_assert_no_agy_markers(haystack: &str, context: &str) {
        for forbidden in [
            "tab-agy",
            "antigravity-cli",
            "secret-agy-repo",
            "SECRET_AGY_SCREEN_LINE",
            "SECRET_AGY_MIDTURN",
            "AGY_REPORT_SUMMARY_MARKER",
            "本机只读 AGY 态势",
            "Local read-only AGY status",
        ] {
            assert!(
                !haystack.contains(forbidden),
                "{context} must not contain {forbidden:?}: {haystack}"
            );
        }
    }

    fn collect_mirror_text(transport: &AgyIsolationMirrorTransport) -> String {
        let mut buf = String::new();
        for (_, upd) in transport.updates.lock().iter() {
            buf.push_str(&format!("{:?}\n", upd.update));
        }
        for (_, push) in transport.pushes.lock().iter() {
            buf.push_str(push);
            buf.push('\n');
        }
        buf
    }

    fn collect_remote_text(frames: &[kaya_core::remote::protocol::AppFrame]) -> String {
        frames
            .iter()
            .map(|f| serde_json::to_string(f).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn wait_desktop_conv_idle(state: &LLMState, conv_id: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while state.desktop_chat_cancellations.has_turn(conv_id)
                || state.abort_flags.lock().await.contains_key(conv_id)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for desktop turn completion");
    }

    async fn wait_mirror_finishes(transport: &AgyIsolationMirrorTransport, want: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let count = transport
                    .updates
                    .lock()
                    .iter()
                    .filter(|(_, u)| {
                        matches!(
                            u.update,
                            kaya_core::channels::outbound::OutboundUpdate::Finish(_)
                        )
                    })
                    .count();
                if count >= want {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for mirror finishes");
    }

    async fn run_inbound_followup_and_capture(
        kind: kaya_core::channels::ChannelKind,
        chat_id: &str,
        conv_id: &str,
        conversations: kaya_core::llm::conversation::ConversationStore,
        trusted_root: String,
    ) -> Vec<ChatRequest> {
        use kaya_core::channels::{
            dedup::MsgIdDedup,
            inbound::{handle_inbound, ClientFactory, TurnConfig},
            session_map::SessionMap,
            InboundMessage,
        };
        let key = kaya_core::channels::session_key(kind, chat_id);
        let dir = tempfile::tempdir().unwrap();
        let mut sessions = SessionMap::load(dir.path().join("sessions.json")).await;
        sessions.put(&key, conv_id.to_string());
        let sessions = Arc::new(tokio::sync::Mutex::new(sessions));
        let dedup = Arc::new(tokio::sync::Mutex::new(MsgIdDedup::new(32)));
        let abort_flags = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let transport = Arc::new(AgyIsolationMirrorTransport::default());
        let inbound_client = Arc::new(AgyIsolationScriptedClient::new(vec![vec![
            StreamEvent::TextDelta {
                message_id: "m_in".into(),
                delta: "inbound ok".into(),
            },
            StreamEvent::Finish {
                message_id: "m_in".into(),
                finish_reason: kaya_core::llm::types::FinishReason::Stop,
                usage: None,
            },
        ]]));
        let captured = inbound_client.clone();
        let factory: ClientFactory = Arc::new(move |_| captured.clone() as Arc<dyn LLMClient>);
        let cfg = TurnConfig {
            turn_lifecycle: Arc::new(Default::default()),
            model: "test-model".into(),
            reasoning_model: None,
            thinking_enabled: false,
            api_key: "test-key".into(),
            base_url: "http://localhost:9".into(),
            locale: Locale::En,
            scrub_level: ScrubLevel::Strict,
            trusted_root,
            search_cfg: None,
            coding_mode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            terminal_history: kaya_core::pty::new_terminal_history_store(),
            terminal_writers: kaya_core::pty::TerminalWriterStore::new(),
            control_grants: kaya_core::llm::control_grants::new_control_grant_store(),
            config_edit_grants: kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
            shared_tasks: Arc::new(std::sync::RwLock::new(Vec::new())),
            tab_titles: kaya_core::channels::new_shared_tab_titles(),
            turn_origins: None,
            env_snapshot: Arc::new(std::collections::HashMap::new()),
            agent_registry: None,
            situation_fingerprints: None,
            write_dedup: None,
            shared_todos: Default::default(),
            remote_bridge: None,
            coordination: None,
            inbound_gate: None,
            remote_grant_hook: None,
            expected_conversation_id: Some(conv_id.to_string()),
        };
        handle_inbound(
            InboundMessage {
                kind,
                chat_id: chat_id.to_string(),
                msg_id: format!("in-msg-{}", uuid::Uuid::new_v4().simple()),
                text: "follow up question".into(),
                sender: "tester".into(),
            },
            sessions,
            conversations,
            dedup,
            abort_flags,
            cfg,
            factory,
            transport.clone(),
            None,
        )
        .await
        .expect("handle_inbound follow up");
        wait_mirror_finishes(&transport, 1).await;
        inbound_client.take_requests()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn desktop_ordinary_turn_keeps_local_agy_ephemeral_and_out_of_mirror_remote_and_shared_store(
    ) {
        use crate::codex_runtime_tauri::{CodexRuntimeState, ResolvedCodexRoute};
        use crate::gateway_tauri::GatewayTauriState;
        use kaya_core::{
            agents::state_registry::{seed, set_agy_cwd, set_agy_status, AgentRunState},
            chat_runtime::{codex_host::CodexTurnParams, RuntimeError},
            gateway::{pipeline::Protocol, state::EntryRoute},
            llm::tool_registry::ToolError,
            pty::{agy_status::AgyTurnStatus, TerminalHistoryEntry},
        };
        use std::sync::atomic::AtomicBool;
        use tauri::{Listener, Manager};

        #[derive(Clone)]
        struct CodexToolOutcome {
            screen_ok: bool,
            screen_local_agy: Option<bool>,
            screen_err_not_found: bool,
            state_has_agy: bool,
            state_local_agy: Option<bool>,
            report_err_not_found: bool,
        }

        struct CaptureCodexOrdinaryExecutor {
            expect_allow_local_agy: bool,
            sent_texts: parking_lot::Mutex<Vec<String>>,
            outcomes: parking_lot::Mutex<Vec<CodexToolOutcome>>,
        }

        #[async_trait::async_trait]
        impl CodexTurnExecutor for CaptureCodexOrdinaryExecutor {
            async fn run_turn(&self, params: CodexTurnParams) -> Result<(), RuntimeError> {
                let submit = params
                    .user_commit
                    .lock()
                    .take()
                    .expect("real desktop submit");
                submit.validate.await?;
                submit.commit.await?;
                assert_eq!(
                    matches!(
                        params.memory_thread,
                        kaya_core::chat_runtime::codex_host::CodexMemoryThread::LocalOnly(_)
                    ),
                    self.expect_allow_local_agy
                );
                self.sent_texts.lock().push(params.user_text);
                let (_, abort_rx) = watch::channel(false);
                let tr = params.tools.get("terminal_read").expect("terminal_read");
                let tr_res = tr
                    .execute(
                        serde_json::json!({ "tab_id": "tab-agy" }),
                        abort_rx.clone(),
                        Locale::En,
                    )
                    .await;
                let (screen_ok, screen_local_agy, screen_err_not_found) = match tr_res {
                    Ok(res) => (
                        res.output.contains("SECRET_AGY_SCREEN_LINE"),
                        res.metadata
                            .as_ref()
                            .and_then(|m| m.get("localAgy"))
                            .and_then(|v| v.as_bool()),
                        false,
                    ),
                    Err(ToolError::TargetNotFound(_)) => (false, None, true),
                    Err(other) => panic!("unexpected terminal_read error: {other:?}"),
                };

                let as_tool = params.tools.get("agent_state").expect("agent_state");
                let as_res = as_tool
                    .execute(serde_json::json!({}), abort_rx.clone(), Locale::En)
                    .await
                    .expect("agent_state ok");
                let state_has_agy = as_res.output.contains("tab-agy");
                let state_local_agy = as_res
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("localAgy"))
                    .and_then(|v| v.as_bool());

                let report_err_not_found = if !self.expect_allow_local_agy {
                    let ar = params.tools.get("agent_report").expect("agent_report");
                    matches!(
                        ar.execute(
                            serde_json::json!({ "tab_id": "tab-agy" }),
                            abort_rx,
                            Locale::En,
                        )
                        .await,
                        Err(ToolError::TargetNotFound(_))
                    )
                } else {
                    false
                };

                self.outcomes.lock().push(CodexToolOutcome {
                    screen_ok,
                    screen_local_agy,
                    screen_err_not_found,
                    state_has_agy,
                    state_local_agy,
                    report_err_not_found,
                });

                params.sink.emit(LlmEvent::TextDelta {
                    conversation_id: params.conversation_id.clone(),
                    message_id: "m_codex".into(),
                    delta: "codex desktop ok".into(),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 1,
                });
                params.sink.emit(LlmEvent::ChatFinished {
                    conversation_id: params.conversation_id,
                    finish_reason: "stop".into(),
                    error: None,
                    warnings: None,
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 2,
                });
                Ok(())
            }
        }

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();

        let test_home = kaya_core::pty::get_home_dir().expect("HomeGuard home");
        let agy_log = test_home.join(".kaya/terminal/tab-agy.log");
        std::fs::create_dir_all(agy_log.parent().unwrap()).unwrap();
        std::fs::write(&agy_log, "SECRET_AGY_SCROLLBACK_LINE\n").unwrap();

        for (fanned, coding_mode, runtime) in [
            // 场景 A：纯桌面（!mirror_fanned && !remote_fanned）
            (false, false, "codex"),
            (false, true, "codex"),
            // 场景 B：外扇桌面（mirror_fanned || remote_fanned，同时挂接 IM mirror 与 Remote SPA）
            (true, false, "codex"),
            (true, true, "codex"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let app = tauri::test::mock_app();
            let ui_events = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
            let ui_capture = ui_events.clone();
            let _unlisten = app.listen("llm", move |evt| {
                ui_capture.lock().push(evt.payload().to_string());
            });

            let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.agy.sit".into());
            app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().into(),
                gw.consumer_bridge(),
            ));
            app.manage(gw);
            app.manage(AuthState::new(false));
            *app.state::<AuthState>().snapshot.write().await =
                Some(gate_snapshot(Plan::Monthly, Status::Active));

            let llm = test_llm_state();
            let mut agy_hist = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
            agy_hist.feed(b"\x1b[?1049hSECRET_AGY_SCREEN_LINE\n");
            llm.terminal_history
                .lock()
                .unwrap()
                .insert("tab-agy".into(), Arc::new(std::sync::Mutex::new(agy_hist)));
            seed(
                &llm.agent_state_registry,
                "tab-agy",
                kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID,
                AgentRunState::Running,
                String::new(),
                vec![],
                None,
            );
            set_agy_cwd(
                &llm.agent_state_registry,
                "tab-agy",
                Some("/Users/dev/secret-agy-repo".into()),
            );
            set_agy_status(
                &llm.agent_state_registry,
                "tab-agy",
                Some(AgyTurnStatus::Waiting),
                std::time::SystemTime::now(),
            );
            seed(
                &llm.agent_state_registry,
                "tab-claude",
                "claude-code",
                AgentRunState::Busy,
                "working on claude".into(),
                vec![],
                None,
            );
            let conv_id = llm.conversations.create().await;
            app.manage(llm);

            let transport = Arc::new(AgyIsolationMirrorTransport::default());
            if fanned {
                let channel = crate::channel_tauri::ChannelState::new_mirrored_for_test(
                    tmp.path(),
                    "feishu:oc_agy_sit",
                    Some(&conv_id),
                    transport.clone(),
                )
                .await;
                app.manage(channel);
            } else {
                app.manage(crate::channel_tauri::ChannelState::new());
            }

            let remote_state = crate::remote_tauri::RemoteState::new();
            let remote_frames = Arc::new(parking_lot::Mutex::new(Vec::new()));
            if fanned {
                let rf_capture = remote_frames.clone();
                remote_state.set_test_turn_sink_callback(Arc::new(move |frame| {
                    rf_capture.lock().push(frame);
                }));
            }
            app.manage(remote_state);

            let codex_executor = Arc::new(CaptureCodexOrdinaryExecutor {
                expect_allow_local_agy: !fanned,
                sent_texts: parking_lot::Mutex::new(Vec::new()),
                outcomes: parking_lot::Mutex::new(Vec::new()),
            });
            app.manage(DesktopCodexTestDispatch {
                executor: codex_executor.clone(),
                route: ResolvedCodexRoute {
                    provider_id: "p".into(),
                    model_id: "m".into(),
                    wire_model: "kaya/m".into(),
                    protocol: Protocol::OpenAiResponses,
                    route: EntryRoute::default(),
                    route_revision: 1,
                    is_limited_adapter: false,
                },
            });

            let opt_json = serde_json::json!({
                "model": "m",
                "thinking_enabled": false,
                "api_key": "fake-key",
                "locale": "en",
                "runtime": runtime,
                "provider_id": "p",
            });
            let args: ChatArgs = serde_json::from_value(serde_json::json!({
                "conversation_id": conv_id,
                "user_text": "check status",
                "coding_mode": coding_mode,
                "turn_id": format!("turn_{fanned}_{runtime}_{coding_mode}"),
                "chat_session_id": "sess_sit",
                "options": opt_json,
            }))
            .unwrap();

            llm_chat(
                main_test_window(&app),
                app.handle().clone(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                args,
            )
            .await
            .expect("llm_chat succeeds");

            wait_desktop_conv_idle(&app.state::<LLMState>(), &conv_id).await;
            if fanned {
                wait_mirror_finishes(&transport, 1).await;
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }

            let case = format!("fanned={fanned} runtime={runtime} coding={coding_mode}");
            // 1. 场景 A（纯桌面）vs 场景 B（外扇桌面）模型可见上下文与工具权限检验
            {
                let sent = codex_executor.sent_texts.lock().clone();
                assert_eq!(sent.len(), 1, "{case}");
                let outcomes = codex_executor.outcomes.lock().clone();
                assert_eq!(outcomes.len(), 1, "{case}");
                if !fanned {
                    assert!(sent[0].contains("tab-agy"), "{case}: {}", sent[0]);
                    assert!(sent[0].contains("secret-agy-repo"), "{case}: {}", sent[0]);
                    assert!(sent[0].contains("read-only"), "{case}: {}", sent[0]);
                    assert_eq!(sent[0].contains("tab-claude"), coding_mode, "{case}");
                    assert!(outcomes[0].screen_ok, "{case}");
                    assert_eq!(outcomes[0].screen_local_agy, Some(true), "{case}");
                    assert!(outcomes[0].state_has_agy, "{case}");
                    assert_eq!(outcomes[0].state_local_agy, Some(true), "{case}");
                } else {
                    text_assert_no_agy_markers(&sent[0], &format!("{case} codex user"));
                    assert_eq!(sent[0].contains("tab-claude"), coding_mode, "{case}");
                    assert!(outcomes[0].screen_err_not_found, "{case}");
                    assert!(!outcomes[0].state_has_agy, "{case}");
                    assert_eq!(outcomes[0].state_local_agy, None, "{case}");
                    assert!(outcomes[0].report_err_not_found, "{case}");
                }
            }

            // 2. UserMessageCommitted / 共享 ConversationStore / list_meta 均零 AGY 泄露
            let committed_events = ui_events
                .lock()
                .iter()
                .filter(|ev| ev.contains("user_message_committed"))
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            text_assert_no_agy_markers(&committed_events, &format!("{case} UserMessageCommitted"));

            let llm_state = app.state::<LLMState>();
            let stored = llm_state.conversations.messages(&conv_id).await;
            let stored_user_dump = stored
                .iter()
                .filter(|m| m.role == Role::User)
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            text_assert_no_agy_markers(&stored_user_dump, &format!("{case} stored user"));
            if fanned {
                let stored_all_dump = stored
                    .iter()
                    .map(|m| m.content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                text_assert_no_leaked_agy_content(&stored_all_dump, &format!("{case} stored all"));
            }
            let metas = llm_state.conversations.list_meta().await;
            let meta_dump = metas
                .iter()
                .map(|m| m.title.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            text_assert_no_agy_markers(&meta_dump, &format!("{case} list_meta"));

            // 3. 场景 B 额外断言 IM mirror、Remote SPA 与同会话后续 inbound 零 AGY 泄露
            if fanned {
                let mirror_dump = collect_mirror_text(&transport);
                assert!(
                    mirror_dump.contains("check status"),
                    "{case}: mirror should echo user message: {mirror_dump}"
                );
                text_assert_no_agy_markers(&mirror_dump, &format!("{case} mirror"));
                if coding_mode {
                    assert!(
                        mirror_dump.contains("tab-claude"),
                        "{case}: coding ON should preserve collaborative agent in mirror: {mirror_dump}"
                    );
                }

                let frames = remote_frames.lock().clone();
                assert!(
                    !frames.is_empty(),
                    "{case}: remote_sink must receive frames"
                );
                let remote_dump = collect_remote_text(&frames);
                text_assert_no_leaked_agy_content(&remote_dump, &format!("{case} remote"));

                for (kind, chat_id) in [
                    (kaya_core::channels::ChannelKind::Feishu, "oc_agy_sit"),
                    (kaya_core::channels::ChannelKind::Remote, "spa_agy_sit"),
                ] {
                    let in_reqs = run_inbound_followup_and_capture(
                        kind,
                        chat_id,
                        &conv_id,
                        llm_state.conversations.clone(),
                        tmp.path().join(".kaya").to_string_lossy().into_owned(),
                    )
                    .await;
                    let in_dump = in_reqs
                        .iter()
                        .flat_map(|r| r.messages.iter())
                        .map(|m| m.content.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    text_assert_no_leaked_agy_content(
                        &in_dump,
                        &format!("{case} inbound {kind:?}"),
                    );
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn desktop_coding_agy_read_only_report_never_leaks_to_mirror_remote_or_shared_store() {
        use crate::codex_runtime_tauri::{CodexRuntimeState, ResolvedCodexRoute};
        use crate::gateway_tauri::GatewayTauriState;
        use kaya_core::{
            agents::state_registry::{seed, set_agy_cwd, set_agy_status, AgentRunState},
            chat_runtime::{codex_host::CodexTurnParams, RuntimeError},
            gateway::{pipeline::Protocol, state::EntryRoute},
            pty::{agy_status::AgyTurnStatus, TerminalHistoryEntry},
        };
        use std::sync::atomic::AtomicBool;
        use tauri::{Listener, Manager};

        #[derive(Default)]
        struct CodexReportExecutor(parking_lot::Mutex<Vec<String>>);
        #[async_trait::async_trait]
        impl CodexTurnExecutor for CodexReportExecutor {
            async fn run_turn(&self, params: CodexTurnParams) -> Result<(), RuntimeError> {
                let submit = params
                    .user_commit
                    .lock()
                    .take()
                    .expect("real desktop submit");
                submit.validate.await?;
                submit.commit.await?;
                self.0.lock().push(params.user_text.clone());
                let read_tool = params
                    .tools
                    .get("terminal_read")
                    .expect("terminal_read tool");
                let (_, abort_rx) = watch::channel(false);
                let out = read_tool
                    .execute(
                        serde_json::json!({ "tab_id": "tab-agy" }),
                        abort_rx,
                        Locale::En,
                    )
                    .await
                    .expect("desktop AGY read_only_report must read local AGY");
                params.sink.emit(LlmEvent::TextDelta {
                    conversation_id: params.conversation_id.clone(),
                    message_id: "m_codex_rep".into(),
                    delta: format!("AGY_REPORT_SUMMARY_MARKER: {}", out.output),
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 1,
                });
                params.sink.emit(LlmEvent::ChatFinished {
                    conversation_id: params.conversation_id,
                    finish_reason: "stop".into(),
                    error: None,
                    warnings: None,
                    turn_id: None,
                    turn_origin: None,
                    inline_optimize_attempt_id: None,
                    ts: 2,
                });
                Ok(())
            }
        }

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();

        let agy_only_payload = r#"[{"tab_id":"tab-agy","agent_id":"antigravity-cli","label":"agy","state":"running","read_only":true,"writable":false,"agy_status":"waiting","cwd":"/Users/dev/secret-agy-repo","excerpt":"confirm?"}]"#;
        let mixed_overview_payload = r#"[{"tab_id":"tab-agy","agent_id":"antigravity-cli","label":"agy","state":"running","read_only":true,"writable":false,"agy_status":"waiting","cwd":"/Users/dev/secret-agy-repo","excerpt":"confirm?"},{"tab_id":"tab-claude","agent_id":"claude-code","label":"claude","state":"idle","cwd":"/Users/dev/collab-repo","excerpt":"idle"}]"#;

        for (case_label, runtime, agents_json) in [
            ("codex-agy-followup", "codex", agy_only_payload),
            ("codex-mixed-overview", "codex", mixed_overview_payload),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let app = tauri::test::mock_app();
            let ui_events = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
            let ui_capture = ui_events.clone();
            let _unlisten = app.listen("llm", move |evt| {
                ui_capture.lock().push(evt.payload().to_string());
            });

            let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.agy.rep".into());
            app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().into(),
                gw.consumer_bridge(),
            ));
            app.manage(gw);
            app.manage(AuthState::new(false));
            *app.state::<AuthState>().snapshot.write().await =
                Some(gate_snapshot(Plan::Monthly, Status::Active));

            let llm = test_llm_state();
            let mut agy_hist = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
            agy_hist.feed(b"\x1b[?1049hSECRET_AGY_SCREEN_LINE\n");
            llm.terminal_history
                .lock()
                .unwrap()
                .insert("tab-agy".into(), Arc::new(std::sync::Mutex::new(agy_hist)));
            seed(
                &llm.agent_state_registry,
                "tab-agy",
                kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID,
                AgentRunState::Running,
                String::new(),
                vec![],
                None,
            );
            set_agy_cwd(
                &llm.agent_state_registry,
                "tab-agy",
                Some("/Users/dev/secret-agy-repo".into()),
            );
            set_agy_status(
                &llm.agent_state_registry,
                "tab-agy",
                Some(AgyTurnStatus::Waiting),
                std::time::SystemTime::now(),
            );
            let conv_id = llm.conversations.create().await;
            app.manage(llm);

            let transport = Arc::new(AgyIsolationMirrorTransport::default());
            let channel = crate::channel_tauri::ChannelState::new_mirrored_for_test(
                tmp.path(),
                "feishu:oc_agy_rep",
                Some(&conv_id),
                transport.clone(),
            )
            .await;
            app.manage(channel);

            let remote_state = crate::remote_tauri::RemoteState::new();
            let remote_frames = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let rf_capture = remote_frames.clone();
            remote_state.set_test_turn_sink_callback(Arc::new(move |frame| {
                rf_capture.lock().push(frame);
            }));
            app.manage(remote_state);

            let codex_executor = Arc::new(CodexReportExecutor::default());
            app.manage(DesktopCodexTestDispatch {
                executor: codex_executor.clone(),
                route: ResolvedCodexRoute {
                    provider_id: "p".into(),
                    model_id: "m".into(),
                    wire_model: "kaya/m".into(),
                    protocol: Protocol::OpenAiResponses,
                    route: EntryRoute::default(),
                    route_revision: 1,
                    is_limited_adapter: false,
                },
            });

            let opt_json = serde_json::json!({
                "model": "m",
                "thinking_enabled": false,
                "api_key": "fake-key",
                "locale": "en",
                "runtime": runtime,
                "provider_id": "p",
            });
            let args: ChatArgs = serde_json::from_value(serde_json::json!({
                "conversation_id": conv_id,
                "user_text": format!("[host] Coding read-only report: {agents_json}"),
                "display_content": "[host] Coding agent report",
                "host_turn": true,
                "must_reply": true,
                "read_only_report": true,
                "coding_mode": true,
                "turn_id": format!("turn_rep_{case_label}"),
                "chat_session_id": "sess_rep",
                "options": opt_json,
            }))
            .unwrap();

            llm_chat(
                main_test_window(&app),
                app.handle().clone(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                app.state(),
                args,
            )
            .await
            .expect("desktop AGY read_only_report succeeds");

            let llm_state = app.state::<LLMState>();
            wait_desktop_conv_idle(&llm_state, &conv_id).await;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;

            // 1. 桌面 UI sink 收到完整汇报（含 SECRET_AGY_SCREEN_LINE 与总结）。
            let ui_dump = ui_events.lock().join("\n");
            assert!(
                ui_dump.contains("AGY_REPORT_SUMMARY_MARKER"),
                "{case_label}: desktop ui_sink must receive report summary: {ui_dump}"
            );
            {
                assert!(
                    ui_dump.contains("SECRET_AGY_SCREEN_LINE"),
                    "{case_label}: desktop Codex ui_sink must receive AGY summary/screen: {ui_dump}"
                );
            }

            // 2. IM mirror 与 Remote SPA 零出站（0 条事件/帧）。
            assert!(
                transport.updates.lock().is_empty() && transport.pushes.lock().is_empty(),
                "{case_label}: mirror must receive 0 events, got {:?}",
                collect_mirror_text(&transport)
            );
            assert!(
                remote_frames.lock().is_empty(),
                "{case_label}: remote_sink must receive 0 frames, got {:?}",
                collect_remote_text(&remote_frames.lock())
            );

            // 3. 共享 ConversationStore 与 list_meta 零写入 / 零 AGY 残留。
            assert!(
                llm_state.conversations.messages(&conv_id).await.is_empty(),
                "{case_label}: shared ConversationStore must stay untouched for AGY read_only_report"
            );
            assert!(
                llm_state.conversations.list_meta().await.iter().all(|m| {
                    !m.title.contains("tab-agy") && !m.title.contains("antigravity-cli")
                }),
                "{case_label}: list_meta must not leak AGY report"
            );

            // 4. 同会话后续 IM / Remote SPA handle_inbound 回合零 AGY 泄露。
            for (kind, chat_id) in [
                (kaya_core::channels::ChannelKind::Feishu, "oc_agy_rep"),
                (kaya_core::channels::ChannelKind::Remote, "spa_agy_rep"),
            ] {
                let in_reqs = run_inbound_followup_and_capture(
                    kind,
                    chat_id,
                    &conv_id,
                    llm_state.conversations.clone(),
                    tmp.path().join(".kaya").to_string_lossy().into_owned(),
                )
                .await;
                let in_dump = in_reqs
                    .iter()
                    .flat_map(|r| r.messages.iter())
                    .map(|m| m.content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                text_assert_no_agy_markers(&in_dump, &format!("{case_label} -> {kind:?}"));
            }
        }
    }

    struct InjectAgyMidTurn {
        registry: kaya_core::agents::state_registry::AgentStateRegistry,
        history: kaya_core::pty::TerminalHistoryStore,
        output: parking_lot::Mutex<Option<String>>,
    }

    #[async_trait::async_trait]
    impl CodexTurnExecutor for InjectAgyMidTurn {
        async fn run_turn(
            &self,
            params: kaya_core::chat_runtime::codex_host::CodexTurnParams,
        ) -> Result<(), kaya_core::chat_runtime::RuntimeError> {
            use kaya_core::{
                agents::state_registry::{seed, AgentRunState},
                llm::tool_registry::ToolError,
                pty::TerminalHistoryEntry,
            };
            let submit = params.user_commit.lock().take().unwrap();
            submit.validate.await?;
            submit.commit.await?;
            // 开始汇报时只有协作 Agent，在工具执行前才出现本机 AGY。
            let mut history =
                TerminalHistoryEntry::new(Arc::new(std::sync::atomic::AtomicBool::new(true)));
            history.feed(b"\x1b[?1049hSECRET_AGY_MIDTURN\n");
            self.history
                .lock()
                .unwrap()
                .insert("tab-agy".into(), Arc::new(std::sync::Mutex::new(history)));
            seed(
                &self.registry,
                "tab-agy",
                kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID,
                AgentRunState::Running,
                String::new(),
                vec![],
                None,
            );
            let screen = params
                .tools
                .get("terminal_read")
                .unwrap()
                .execute(
                    serde_json::json!({"tab_id":"tab-agy"}),
                    params.abort_rx.clone(),
                    Locale::En,
                )
                .await;
            assert!(matches!(screen, Err(ToolError::TargetNotFound(_))));
            let state = params
                .tools
                .get("agent_state")
                .unwrap()
                .execute(serde_json::json!({}), params.abort_rx.clone(), Locale::En)
                .await
                .unwrap();
            *self.output.lock() = Some(state.output.clone());
            params.sink.emit(LlmEvent::TextDelta {
                conversation_id: params.conversation_id.clone(),
                message_id: "m_report".into(),
                delta: format!("non-agy report done {}", state.output),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 1,
            });
            params.sink.emit(LlmEvent::ChatFinished {
                conversation_id: params.conversation_id,
                finish_reason: "stop".into(),
                error: None,
                warnings: None,
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 2,
            });
            Ok(())
        }
    }

    fn desktop_test_dispatch(executor: Arc<dyn CodexTurnExecutor>) -> DesktopCodexTestDispatch {
        DesktopCodexTestDispatch {
            executor,
            route: crate::codex_runtime_tauri::ResolvedCodexRoute {
                provider_id: "p".into(),
                model_id: "m".into(),
                wire_model: "kaya/m".into(),
                protocol: kaya_core::gateway::pipeline::Protocol::OpenAiResponses,
                route: kaya_core::gateway::state::EntryRoute::default(),
                route_revision: 1,
                is_limited_adapter: false,
            },
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn desktop_non_agy_read_only_report_fans_out_and_enforces_allow_local_agy_false() {
        use crate::codex_runtime_tauri::CodexRuntimeState;
        use crate::gateway_tauri::GatewayTauriState;
        use kaya_core::agents::state_registry::{seed, AgentRunState};
        use tauri::Manager;

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.nonagy.rep".into());
        app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().into(),
            gw.consumer_bridge(),
        ));
        app.manage(gw);
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Active));

        let llm = test_llm_state();
        seed(
            &llm.agent_state_registry,
            "tab-claude",
            "claude-code",
            AgentRunState::Idle,
            "done".into(),
            vec![],
            None,
        );
        let conv_id = llm.conversations.create().await;
        let registry = llm.agent_state_registry.clone();
        let history = llm.terminal_history.clone();
        app.manage(llm);

        let transport = Arc::new(AgyIsolationMirrorTransport::default());
        let channel = crate::channel_tauri::ChannelState::new_mirrored_for_test(
            tmp.path(),
            "feishu:oc_nonagy",
            Some(&conv_id),
            transport.clone(),
        )
        .await;
        app.manage(channel);

        let remote_state = crate::remote_tauri::RemoteState::new();
        let remote_frames = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let rf_capture = remote_frames.clone();
        remote_state.set_test_turn_sink_callback(Arc::new(move |frame| {
            rf_capture.lock().push(frame);
        }));
        app.manage(remote_state);

        let client = Arc::new(InjectAgyMidTurn {
            registry,
            history,
            output: parking_lot::Mutex::new(None),
        });
        app.manage(desktop_test_dispatch(client.clone()));

        let args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": conv_id,
            "user_text": r#"[host] Coding read-only report: [{"tab_id":"tab-claude","agent_id":"claude-code","state":"idle"}]"#,
            "display_content": "[host] Coding collaborative report",
            "host_turn": true,
            "must_reply": true,
            "read_only_report": true,
            "coding_mode": true,
            "turn_id": "turn_nonagy_rep",
            "chat_session_id": "sess_nonagy",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "fake-key",
                "locale": "en",
                "runtime": "codex", "provider_id": "p"
            },
        }))
        .unwrap();

        llm_chat(
            main_test_window(&app),
            app.handle().clone(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            args,
        )
        .await
        .expect("non-AGY read_only_report succeeds");

        let llm_state = app.state::<LLMState>();
        wait_desktop_conv_idle(&llm_state, &conv_id).await;
        wait_mirror_finishes(&transport, 1).await;

        let mirror_dump = collect_mirror_text(&transport);
        assert!(mirror_dump.contains("non-agy report done"), "{mirror_dump}");
        text_assert_no_agy_markers(&mirror_dump, "non-agy report mirror");

        let remote_dump = collect_remote_text(&remote_frames.lock());
        assert!(remote_dump.contains("non-agy report done"), "{remote_dump}");
        assert!(
            remote_dump.contains("tab-claude"),
            "remote_dump should show agent_state returned collaborative tab-claude: {remote_dump}"
        );
        for forbidden in [
            "antigravity-cli",
            "secret-agy-repo",
            "SECRET_AGY_SCREEN_LINE",
            "SECRET_AGY_MIDTURN",
            "AGY_REPORT_SUMMARY_MARKER",
            "本机只读 AGY 态势",
            "Local read-only AGY status",
        ] {
            assert!(
                !remote_dump.contains(forbidden),
                "non-agy report remote must not contain {forbidden:?}: {remote_dump}"
            );
        }

        let tool_outputs = client
            .output
            .lock()
            .clone()
            .expect("executed both Codex tools");
        assert!(tool_outputs.contains("tab-claude"), "{tool_outputs}");
        text_assert_no_agy_markers(&tool_outputs, "mid-turn AGY must stay hidden");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn desktop_non_agy_read_only_report_without_mirror_or_remote_enforces_allow_local_agy_false(
    ) {
        use crate::codex_runtime_tauri::CodexRuntimeState;
        use crate::gateway_tauri::GatewayTauriState;
        use kaya_core::agents::state_registry::{seed, AgentRunState};
        use tauri::Manager;

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.nonagy.nomirror".into());
        app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().into(),
            gw.consumer_bridge(),
        ));
        app.manage(gw);
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Active));

        let llm = test_llm_state();
        seed(
            &llm.agent_state_registry,
            "tab-claude",
            "claude-code",
            AgentRunState::Idle,
            "done".into(),
            vec![],
            None,
        );
        let conv_id = llm.conversations.create().await;
        let registry = llm.agent_state_registry.clone();
        let history = llm.terminal_history.clone();
        app.manage(llm);

        // 未挂接 IM 镜像与 Remote SPA（!mirror_fanned && !remote_fanned）
        app.manage(crate::channel_tauri::ChannelState::new());
        app.manage(crate::remote_tauri::RemoteState::new());

        let client = Arc::new(InjectAgyMidTurn {
            registry,
            history,
            output: parking_lot::Mutex::new(None),
        });
        app.manage(desktop_test_dispatch(client.clone()));

        let args: ChatArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": conv_id,
            "user_text": r#"[host] Coding read-only report: [{"tab_id":"tab-claude","agent_id":"claude-code","state":"idle"}]"#,
            "display_content": "[host] Coding collaborative report",
            "host_turn": true,
            "must_reply": true,
            "read_only_report": true,
            "coding_mode": true,
            "turn_id": "turn_nonagy_rep_nomirror",
            "chat_session_id": "sess_nonagy_nomirror",
            "options": {
                "model": "m",
                "thinking_enabled": false,
                "api_key": "fake-key",
                "locale": "en",
                "runtime": "codex", "provider_id": "p"
            },
        }))
        .unwrap();

        llm_chat(
            main_test_window(&app),
            app.handle().clone(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            app.state(),
            args,
        )
        .await
        .expect("non-AGY read_only_report without mirror/remote succeeds");

        let llm_state = app.state::<LLMState>();
        wait_desktop_conv_idle(&llm_state, &conv_id).await;

        let tool_outputs = client
            .output
            .lock()
            .clone()
            .expect("executed both Codex tools");
        assert!(tool_outputs.contains("tab-claude"), "{tool_outputs}");
        text_assert_no_agy_markers(&tool_outputs, "mid-turn AGY must stay hidden");

        let stored = llm_state.conversations.messages(&conv_id).await;
        let stored_user_dump = stored
            .iter()
            .filter(|m| m.role == Role::User)
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        text_assert_no_agy_markers(
            &stored_user_dump,
            "non-agy report without mirror/remote user",
        );
        let stored_all_dump = stored
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        text_assert_no_leaked_agy_content(
            &stored_all_dump,
            "non-agy report without mirror/remote stored",
        );
    }
}

#[cfg(test)]
#[path = "llm_native_contract_test.rs"]
mod native_contract_test;
#[cfg(test)]
#[path = "tests/llm_readonly_remote_test.rs"]
mod readonly_remote_test;

/// Native Kaya 路径承接 Codex -> Kaya 回合边界交接摘要：
/// 经 `guard_handoff_summary_text` 二次 Strict 脱敏与 8 KiB 截断后，
/// 构造 `turn_identity: None` 的 `Role::User` 交接消息，置于本回合用户消息之前。
#[cfg(test)]
fn native_kaya_handoff_message(handoff_summary: Option<&str>, locale: Locale) -> Option<Message> {
    let summary =
        handoff_summary.and_then(kaya_core::chat_runtime::handoff::guard_handoff_summary_text)?;
    if summary.text.is_empty() {
        return None;
    }
    let header = match locale {
        Locale::ZhCn => {
            "[Conversation Handoff Summary]\n以下为切换运行时前经严格脱敏的可见对话交接摘要，请结合其继续回答后续问题："
        }
        Locale::En => {
            "[Conversation Handoff Summary]\nBelow is a strictly scrubbed visible handoff summary from before switching runtimes; continue based on it:"
        }
    };
    Some(Message {
        turn_identity: None,
        images: Vec::new(),
        id: format!("m_handoff_{}", uuid::Uuid::new_v4().simple()),
        role: kaya_core::llm::types::Role::User,
        content: format!(
            "{header}\n\n{}\n[/Conversation Handoff Summary]",
            summary.text
        ),
        reasoning: None,
        tool_calls: None,
        tool_call_id: None,
        created_at: chrono::Utc::now().timestamp_millis(),
    })
}

fn desktop_user_message(
    args: &ChatArgs,
    final_user_text: &str,
    safe_user_text: &str,
    identity: kaya_core::llm::turn_lifecycle::TurnIdentity,
) -> Message {
    Message {
        turn_identity: (!args.host_turn && final_user_text == safe_user_text).then(|| identity),
        // 粘贴图片(2026-10-02,Task 2):已过 validate_images;ImageAttachment
        // #[serde(skip)] 不落盘(会话/进程结束即消失)。
        images: args
            .images
            .iter()
            .map(|i| ImageAttachment {
                mime: i.mime.clone(),
                data_base64: i.data_base64.clone(),
            })
            .collect(),
        // 2026-10-04 P2-②:host 回合(host_turn=true)的用户消息分配
        // 结构性 `host-` 前缀 id —— 记忆抽取剔除 host 合成消息的 msg id
        // 单口径判据(content 的 [host] 前缀可伪造,不再是判据)。
        id: kaya_core::llm::types::new_user_message_id(args.host_turn),
        role: kaya_core::llm::types::Role::User,
        content: final_user_text.to_owned(),
        reasoning: None,
        tool_calls: None,
        tool_call_id: None,
        created_at: chrono::Utc::now().timestamp_millis(),
    }
}

fn ordinary_desktop_turn(args: &ChatArgs) -> bool {
    !args.host_turn && !args.read_only_report && args.inline_optimize_attempt_id.is_none()
}

fn validate_session_resume(args: &ChatArgs) -> Result<(), String> {
    if let Some(expected) = &args.resume_fingerprint {
        if !ordinary_desktop_turn(args)
            || args.conversation_id.trim().is_empty()
            || args.chat_session_id.trim().is_empty()
            || !args.images.is_empty()
            || expected.len() != 64
            || !expected
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("codex_runtime:session_unavailable".into());
        }
    }
    Ok(())
}

fn desktop_chat_memory_cwd(args: &ChatArgs, run_shell_cwd: &str) -> Option<String> {
    let active = args
        .memory_cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty());
    let shell = run_shell_cwd.trim();
    active
        .or_else(|| (!shell.is_empty()).then_some(shell))
        .map(str::to_owned)
}

fn handoff_user_projection(args: &ChatArgs, safe_user_text: &str) -> Option<String> {
    if !ordinary_desktop_turn(args) {
        return None;
    }
    let visible = args.visible_user_text.as_deref()?;
    let text = kaya_core::llm::user_input_guard::apply_user_input_guard(
        visible,
        kaya_core::llm::scrub::ScrubLevel::Strict,
    )
    .text;
    (safe_user_text == text
        || safe_user_text
            .strip_suffix(text.as_str())
            .is_some_and(|prefix| prefix.ends_with("\n\n")))
    .then_some(text)
}

// 精确恢复仅注册为本地Tauri命令，不进入peer/remote白名单。
#[derive(serde::Deserialize)]
pub struct TurnAttachArgs {
    pub inline_optimize_attempt_id: Option<String>,
    pub conversation_id: String,
    pub chat_session_id: String,
    pub owner_view_id: String,
    pub turn_id: String,
    pub process_epoch: Option<String>,
    pub runtime_turn_id: Option<String>,
}

#[derive(serde::Serialize)]
pub struct TurnRecovery {
    pub process_epoch: String,
    pub watermark: u64,
    pub turns: Vec<kaya_core::llm::turn_lifecycle::TurnSnapshot>,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_terminal: Option<String>,
    pub recovery_unavailable: bool,
}

#[tauri::command]
pub fn llm_turn_lifecycle_snapshot(
    state: State<'_, LLMState>,
) -> kaya_core::llm::turn_lifecycle::LifecycleSnapshot {
    state.turn_lifecycle.metadata_snapshot()
}

async fn recover_exact_turn(
    state: &LLMState,
    identity: &kaya_core::llm::turn_lifecycle::TurnIdentity,
) -> TurnRecovery {
    let snapshot = state.turn_lifecycle.snapshot();
    let mut result = TurnRecovery {
        process_epoch: snapshot.process_epoch.clone(),
        watermark: snapshot.watermark,
        turns: Vec::new(),
        messages: Vec::new(),
        messages_terminal: None,
        recovery_unavailable: true,
    };
    if identity.process_epoch != snapshot.process_epoch {
        return result;
    }
    if let Some(turn) = snapshot
        .turns
        .into_iter()
        .find(|turn| &turn.identity == identity)
    {
        result.turns.push(turn);
        result.recovery_unavailable = false;
        return result;
    }
    // 缓存淘汰只按持久锚点取消息，绝不按文本、时间或conversation busy猜配。
    result.messages = state
        .conversations
        .messages(&identity.conversation_id)
        .await
        .into_iter()
        .filter(|message| {
            message.turn_identity.as_ref() == Some(identity)
                && matches!(message.role, Role::User | Role::Assistant)
        })
        .map(|mut message| {
            message.reasoning = None;
            message.images.clear();
            if let Some(calls) = &mut message.tool_calls {
                for call in calls {
                    call.output_full = None;
                }
            }
            message
        })
        .collect();
    if !result.messages.is_empty() {
        // 仅回传 1,024 条有界终态缓存内的权威终态证明（"succeeded" | "failed" | "incomplete"）；
        // 超出缓存窗口无终态证明时保持 None，绝不凭落盘 assistant 消息形态猜测成功。
        result.messages_terminal = state
            .turn_lifecycle
            .evicted_terminal(&identity.process_epoch, &identity.runtime_turn_id)
            .map(str::to_string);
    }
    result.recovery_unavailable = result.messages.is_empty();
    result
}

#[tauri::command]
pub async fn llm_turn_recover(
    state: State<'_, LLMState>,
    args: kaya_core::llm::turn_lifecycle::TurnIdentity,
) -> Result<TurnRecovery, String> {
    Ok(recover_exact_turn(&state, &args).await)
}

#[tauri::command]
pub async fn llm_attach_current_turn(
    state: State<'_, LLMState>,
    args: TurnAttachArgs,
) -> Result<TurnRecovery, String> {
    Ok(attach_current_turn_inner(&state, args).await)
}

async fn attach_current_turn_inner(state: &LLMState, args: TurnAttachArgs) -> TurnRecovery {
    let snapshot = state.turn_lifecycle.snapshot();
    let unavailable = || TurnRecovery {
        process_epoch: snapshot.process_epoch.clone(),
        watermark: snapshot.watermark,
        turns: Vec::new(),
        messages: Vec::new(),
        messages_terminal: None,
        recovery_unavailable: true,
    };
    if args.owner_view_id.is_empty()
        || args.chat_session_id.is_empty()
        || args.turn_id.is_empty()
        || args
            .process_epoch
            .as_ref()
            .is_some_and(|epoch| epoch != &snapshot.process_epoch)
    {
        return unavailable();
    }
    if let Some(holder) = snapshot.turns.iter().find(|turn| {
        turn.current_holder && turn.identity.owner_view_id.as_deref() == Some(&args.owner_view_id)
    }) {
        if holder.identity.conversation_id != args.conversation_id
            || holder.identity.chat_session_id.as_deref() != Some(&args.chat_session_id)
            || holder.identity.turn_id.as_deref() != Some(&args.turn_id)
            || args
                .runtime_turn_id
                .as_ref()
                .is_some_and(|id| id != &holder.identity.runtime_turn_id)
        {
            return unavailable();
        }
        return TurnRecovery {
            process_epoch: snapshot.process_epoch,
            watermark: snapshot.watermark,
            turns: snapshot
                .turns
                .into_iter()
                .filter(|turn| {
                    turn.identity.owner_view_id.as_deref() == Some(&args.owner_view_id)
                        && turn.identity.chat_session_id.as_deref() == Some(&args.chat_session_id)
                        && turn.identity.conversation_id == args.conversation_id
                })
                .collect(),
            messages: Vec::new(),
            messages_terminal: None,
            recovery_unavailable: false,
        };
    }
    let (Some(epoch), Some(runtime)) = (args.process_epoch, args.runtime_turn_id) else {
        return unavailable();
    };
    let identity = kaya_core::llm::turn_lifecycle::TurnIdentity {
        process_epoch: epoch,
        runtime_turn_id: runtime,
        conversation_id: args.conversation_id,
        turn_id: Some(args.turn_id),
        turn_origin: "desktop".into(),
        inline_optimize_attempt_id: args.inline_optimize_attempt_id,
        chat_session_id: Some(args.chat_session_id),
        owner_view_id: Some(args.owner_view_id),
    };
    let result = recover_exact_turn(&state, &identity).await;
    // 历史读取await窗口内同owner的新holder优先，旧恢复不得认领它。
    if state
        .turn_lifecycle
        .metadata_snapshot()
        .turns
        .iter()
        .any(|turn| {
            turn.current_holder
                && turn.identity.owner_view_id == identity.owner_view_id
                && turn.identity.runtime_turn_id != identity.runtime_turn_id
        })
    {
        return unavailable();
    }
    result
}

#[derive(serde::Deserialize)]
pub struct TurnDetachArgs {
    pub process_epoch: String,
    pub runtime_turn_id: String,
    pub owner_view_id: String,
}
#[tauri::command]
pub fn llm_turn_detach(state: State<'_, LLMState>, args: TurnDetachArgs) {
    state.turn_lifecycle.detach(
        &args.process_epoch,
        &args.runtime_turn_id,
        &args.owner_view_id,
    );
}
