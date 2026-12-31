// crates/kaya-core/src/llm/events.rs
//
// Transport-agnostic LlmEvent enum + 50ms batched emitter.
//
// The Tauri-flavored emitter lives in `src-tauri/src/llm_commands.rs`
// (`TauriLlmEventSink`). This file is purely about the wire format
// and the batching helper — no Tauri imports, no AppHandle, no
// `Emitter` trait. Consumers wire a `&dyn LlmEventSink` (or
// `Arc<dyn LlmEventSink>` for the batched emitter task) and the
// transport is their problem.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::llm::agent_events::LlmEventSink;
use crate::llm::types::ScrubRedaction;
use tokio::sync::watch;
use tokio::sync::Mutex;

/// LLM event-emitter batch cadence. round-114 (P1-10) also aliases
/// this constant from `crates/kaya-core/src/pty/dispatcher.rs::
/// DISPATCHER_POLL_MS` so the two stay in lock-step — any future
/// bump to one carries through to the other. Public visibility is
/// required for the cross-crate reference.
pub const BATCH_INTERVAL_MS: u64 = 50;

/// host 回合静默 sentinel(2026-09-29,spec
/// docs/superpowers/specs/2026-09-29-chat-host-silence-and-relay-safety-design
/// §1.1):host 自动回合(消息以 `[host` 开头)中,模型判断「与上次相比
/// 无实质变化、无需行动、无需用户决策」时整条回复只输出本字面量(前后
/// 允许空白,不允许任何其他文字)。`run_chat_loop(host_turn = true)` 在
/// TextDelta 流上对它做前缀 defer,流结束确认整段就是 sentinel 时抑制全部
/// text_delta emit(AssistantFinished / ChatFinished 照常,前端回合正常
/// 收尾、无气泡);用户消息回合不特殊处理(违规输出按普通文本显示,
/// fail-open 可见)。system prompt zh/en 引用同一字面量。
pub const SILENT_REPLY: &str = "[silent]";

// ─── Event types ───────────────────────────────────────────────────────────

#[derive(Serialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LlmEvent {
    UserMessageCommitted {
        conversation_id: String,
        message_id: String,
        content: String,
        /// 一句话展示摘要(2026-10-07,IM 镜像降噪 ①):host 自动回合的
        /// content 是完整机器指令,桌面 banner 只上屏 displayText 一句;
        /// 本字段把那句带过 wire,IM 侧 UserEcho 回显摘要而非指令全文。
        /// None = 普通用户消息,回显 content 全文(行为不变);整键不
        /// 序列化,旧 wire 逐字节不变。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_content: Option<String>,
        /// 2026-10-24(PR #131 Task 2):**回合身份三字段**。七类回合事件
        /// (`user_message_committed` / `text_delta` / `reasoning_delta` /
        /// `tool_call_started` / `tool_call_completed` /
        /// `assistant_finished` / `chat_finished`)与
        /// `AgentConfigOptimizeProposed` 同形携带,供前端精确归位回合。
        ///
        /// - `turn_id`:回合身份(桌面 = 前端 listener 铸造、经
        ///   `ChatArgs.turn_id` 上行;IM / peer = Rust 侧
        ///   `channel-turn-{generation}`;CLI / 旧事件 = None);
        /// - `turn_origin`:回合来源 `"desktop"` / `"im"` / `"peer"`,由产出
        ///   方钉死,前端不可推断;
        /// - `inline_optimize_attempt_id`:设置页 inline 分析尝试身份。
        ///
        /// 全部由 `IdentifiedLlmEventSink` 在出口统一补齐(只补缺、不覆盖),
        /// 构造方一律填 None。
        ///
        /// **兼容性来自「None 不上 wire」,不是反序列化兜底**:本枚举只
        /// derive `Serialize`(见 `remote/protocol.rs` 的同类说明),Rust 侧
        /// 从不反序列化 `LlmEvent`,因此下方的 `#[serde(default)]` 不承担
        /// 「旧事件仍可反序列化」的语义 —— 保留该属性只为与既有可选字段
        /// (`display_content` / `warnings` 等)同形。真正的兼容面是
        /// `skip_serializing_if`(None ⇒ 该键整条不上 wire,旧 wire 逐字节
        /// 不变)+ 前端把三字段当可选字段处理(2026-10-25,Task 2 deferred)。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_origin: Option<&'static str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline_optimize_attempt_id: Option<String>,
        ts: i64,
    },
    TextDelta {
        conversation_id: String,
        message_id: String,
        delta: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_origin: Option<&'static str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline_optimize_attempt_id: Option<String>,
        ts: i64,
    },
    ReasoningDelta {
        conversation_id: String,
        message_id: String,
        delta: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_origin: Option<&'static str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline_optimize_attempt_id: Option<String>,
        ts: i64,
    },
    ToolCallStarted {
        conversation_id: String,
        message_id: String,
        tool_call_id: String,
        name: String,
        args: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_origin: Option<&'static str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline_optimize_attempt_id: Option<String>,
        ts: i64,
    },
    ToolCallOutputDelta {
        conversation_id: String,
        message_id: String,
        tool_call_id: String,
        delta: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_origin: Option<&'static str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline_optimize_attempt_id: Option<String>,
        ts: i64,
    },
    ToolCallCompleted {
        conversation_id: String,
        message_id: String,
        tool_call_id: String,
        result: Option<ToolResultPayload>,
        error: Option<ToolErrorInfo>,
        /// 工具调用在哪一阶段失败(or "exec" on success). 由 Rust 端填,
        /// 不是从 error 字符串前缀解析 —— 后者容易遗漏新增的 ToolError 变体
        /// (例如 Timeout 不带任何前缀)。取值与 run_shell 4-stage pipeline 一一对应:
        /// "policy" | "safety" | "exec" | "timeout" | "invalid_args" | "not_found"
        /// | "target_not_found"(2026-09-29:工具在、目标资源不存在,如 tab
        /// 已关闭;与 registry 级 "not_found" 分流)。
        /// 没有 error 时固定为 "exec"。
        stage: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_origin: Option<&'static str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline_optimize_attempt_id: Option<String>,
        ts: i64,
    },
    AssistantFinished {
        conversation_id: String,
        message_id: String,
        finish_reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_origin: Option<&'static str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline_optimize_attempt_id: Option<String>,
        ts: i64,
    },
    /// Codex 对话的临时阶段提示，完成或切换会话时清除。
    CodexTurnPhase {
        conversation_id: String,
        phase: CodexPhase,
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_origin: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        inline_optimize_attempt_id: Option<String>,
        ts: i64,
    },
    ChatFinished {
        conversation_id: String,
        finish_reason: String,
        error: Option<String>,
        /// Round-60 (2026-06-29): soft warnings surfaced from the chat
        /// loop. Currently used by the `self_report::detect_tavily_self_report`
        /// guard — when the LLM mentions `tavily_search` / `tavily_extract`
        /// in its text or reasoning but the step's `tool_calls` vec is
        /// empty (e.g. debug log `s_8a6f2940/turn-3.json`), the agent
        /// loop attaches a user-actionable warning here. The frontend
        /// (`llmEventListener.ts`) renders the first warning as a
        /// chat-banner; the rest stay in the audit JSONL via the
        /// `assistant-turn` event for Settings → Audit inspection.
        ///
        /// `None` when no warnings — the default for the vast majority
        /// of turns. `Some(vec![])` is also fine (means the chat loop
        /// checked but found nothing); TS-side checks `?.length` so
        /// both behave the same.
        warnings: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_origin: Option<&'static str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline_optimize_attempt_id: Option<String>,
        ts: i64,
    },
    /// P1 (2026-08-16): terminal_write 命中未授权 tab 时由工具发出,
    /// 前端弹确认 dialog,回写走 control_grant_respond command;
    /// 跨机命中远程 NeedGrant 时携带 grant_id/device_id/device_name/generation/preview。
    TuiControlGrantRequested {
        conversation_id: String,
        tab_id: String,
        agent_id: String,
        pid: i32,
        ts: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
    },
    /// P2-F1 (2026-08-17): agent_config 的 action="edit" 未授权时由工具
    /// 发出,前端出授权卡片,回写走 agent_config_edit_respond command。
    /// `keys` 只含待合并的**顶层键名**——值可能含密钥,绝不上事件。
    AgentConfigEditRequested {
        conversation_id: String,
        agent_id: String,
        path: String,
        keys: Vec<String>,
        ts: i64,
    },
    /// 2026-10-21(通用 Agent 配置优化 Phase 0):LLM 提交配置建议提案后,
    /// 由 `agent_config_analyze`(mode="propose")工具经 Rust 校验器过滤后发出 ——
    /// 前端出建议卡(ConfigOptimizeCard),用户逐条勾选后经
    /// `agent_config_optimize_grant` / `agent_config_apply_proposal`
    /// 走一次性 patch 级授权落盘。
    ///
    /// 事件名 `agent_config_optimize_proposed` 全程未变(2026-10-22 起
    /// 提案入口与只读 inspect 合并为单一工具 `agent_config_analyze`,
    /// 参数 `mode` 取 "inspect" / "propose")。
    ///
    /// `items` 里的值**已双层脱敏**(键名敏感词表 + secret scrub),与
    /// `agent_config action="read"` 同口径 —— 用户看到的不比模型少。
    /// 键名可上事件,值同样可上事件(已脱敏);但**审计只记键名与计数**。
    AgentConfigOptimizeProposed {
        conversation_id: String,
        proposal_id: String,
        agent_id: String,
        path: String,
        items: Vec<crate::agents::config_optimize::ValidatedItem>,
        /// 2026-10-24(review 轮 3 阻塞项 1):**产出这条提案的回合来源**
        /// (`"desktop"` / `"im"` / `"peer"`)。
        ///
        /// 为什么必须由事件携带:桌面会话与 IM 渠道**共享同一个
        /// conversation id**(镜像绑定把 IM chat 绑到桌面会话,见
        /// `channel_tauri.rs::mirror_on_turn_start`),于是同一会话里
        /// 可能既有设置页的 inline 回合,又有 IM 渠道的回合。前端只靠
        /// 「回合窗口 + 事件 ts」推断归属时,两者无法区分 —— inline 回合
        /// 的提案可能被判成 IM 回合的(从 Chat 消失,违反「聊天入口的
        /// 提案必须可见」),IM 回合的提案也可能被判成 inline 的(漏进
        /// Chat 屏,违反「inline 产物不上屏」)。
        ///
        /// 来源由**建工具表的一方**钉死(桌面 = `desktop`;IM / peer 渠道
        /// 若注册本工具则为 `im` / `peer`)—— 权威、不可由前端推断。
        /// 前端据此直接判定:非 `desktop` 的提案一律是聊天入口(可见)。
        ///
        /// 缺省(None)= 未知来源(老事件 / CLI)—— 前端按桌面口径处理
        /// (走回合窗口归属),保持旧行为不变。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_origin: Option<&'static str>,
        /// 2026-10-24(review 轮 4 阻塞项):**产出这条提案的那一次回合的
        /// 身份**(前端 listener 侧铸造的 `turnId`,经 `ChatArgs.turn_id`
        /// 上行后原样回传)。
        ///
        /// 前端据此把提案**精确**归位到产出它的那一次回合,不再靠「事件
        /// ts 之前最后一个回合窗口」推断:桌面会话里一次 inline 回合被
        /// 中止(⏹)后,同会话又起了普通回合 —— 被中止回合的工具调用仍
        /// 可能跑完并发射提案(工具忽略 abort_rx,agent loop 直接 await
        /// 工具完成),其发射时刻晚于新回合的开始时刻 ⇒ 按时间序推断会
        /// 落到新回合头上 → inline 产物漏进 Chat 屏(违反「inline 产物
        /// 不上 Chat 屏」)。来源标记区分不了同源的两个桌面回合,身份可以。
        ///
        /// None = 未知回合(IM / peer 渠道 / CLI / 老 client)—— 前端退回
        /// 时间序推断(旧行为)。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        /// 设置页 inline 尝试身份;存在即权威归位设置页,不依赖前端内存窗口。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline_optimize_attempt_id: Option<String>,
        ts: i64,
    },
    /// 2026-10-21(通用 Agent 配置优化 Phase 2):状态栏解析确认「写入的
    /// 配置真的生效了」。
    ///
    /// 文件读回只证明「写进去了」;thinking 档位这类键要 agent 重启才生效,
    /// 而生效与否在状态栏上看得见。写入成功的键若映射到状态栏维度
    /// (catalog_builtin.toml 的 `status_dimensions`,数据层),交互 watcher
    /// 解析到目标值后由本事件把卡片翻成「已生效」。
    ///
    /// 解析不到**不是失败**(用户还没重启 / 模型不同)—— 卡片停在
    /// 「待生效确认」,超时翻「未确认」,由用户决策(不自动回滚)。
    AgentConfigOptimizeConfirmed {
        conversation_id: String,
        proposal_id: String,
        agent_id: String,
        /// 已确认的状态栏维度(如 `thinking`)。
        dimensions: Vec<String>,
        ts: i64,
    },
    /// 2026-09-02(schedule_manage):schedule_manage 工具的
    /// add/remove/set_enabled 由工具发出,前端出一次性确认卡片。
    /// 与 AgentConfigEditRequested 的结构性差异:schedules 真相源在
    /// 前端 zustand store,用户批准后**前端卡片 handler 直接落
    /// store**,不需要 Rust 侧 grant store / respond 命令——所以事件
    /// 直接带上变更 payload(不含 secret 面,prompt 是用户自己的
    /// 任务文本)。`change_id` 供前端对账/去重。字段名与
    /// `src/lib/llmTypes.ts` 的 `schedule_change_requested` variant
    /// 逐字对齐;`schedule_kind` 不能叫 `kind`(与事件的 serde tag
    /// 冲突)。无 ts:卡片消息时间戳由前端生成。
    ScheduleChangeRequested {
        change_id: String,
        conversation_id: String,
        action: String, // "add" | "remove" | "set_enabled"
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schedule_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schedule_kind: Option<String>, // "interval" | "daily"
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interval_minutes: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        daily_time: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_runs: Option<u32>,
    },
    /// 2026-09-19(task_queue 工具):create / dispatch / report 由工具发出,
    /// 前端校验后直接落 store(队列真相源在前端,同 ScheduleChangeRequested
    /// 先例:无 Rust 侧状态、无 respond 命令)。与 schedule 的差异:本事件
    /// 在**回合进行中**到达即落 store,必须进 listener 闸门豁免名单。
    /// `mutation_id` 供前端对账/去重;字段名与 `src/lib/llmTypes.ts` 的
    /// `queue_mutation_requested` variant(QueueMutationEvt)逐字对齐;
    /// 无 ts(前端生成);字段不能叫 `kind`(与 serde tag 冲突)。
    /// 2026-09-21 跨 Agent ToDoList 重设计:action 三值
    /// (create / dispatch / report);mark_ready / phase / ok /
    /// dispatch_mode / summary 删除,新增 state / verdict_summary /
    /// source_pane_id。report 语义:**`state` 只校验不使用**(白名单
    /// 三态,未知值前端 fail-closed),验收结果由 `verdict` 决定。
    /// 2026-09-25 commander 角色升级:action 增第四值 `reflect`
    /// (验收失败后的归因回写),新增 `cause` / `suggestion` 两字段,
    /// 仅 reflect 形态上 wire。
    QueueMutationRequested {
        mutation_id: String,
        conversation_id: String,
        action: String, // "create" | "dispatch" | "report" | "reflect"
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        brief: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_agent_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_pane_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_device_id: Option<String>,
        /// create 形态:来源 pane;缺省 = None 不上 wire,前端回退当前绑定 pane。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_pane_id: Option<String>,
        // create 编排三参,仅 create 形态上 wire;dispatch / report 全 None。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        precondition: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        watch_pane_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        watch_device_id: Option<String>,
        /// report 形态:条目状态("pending" | "running" | "failed")——
        /// 只校验不使用,验收结果由 verdict 决定。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<String>,
        /// report 形态:感知结论(2026-10-10 感知底座 spec §4.3 五值收敛:
        /// "completed" | "in_progress" | "failed" | "uncertain" |
        /// "unrelated";旧六值 pass|fail|inconclusive|done|doing|
        /// unrelated 废止)—— 决定结果的唯一字段(白名单与前端
        /// queueMutations 逐字对齐)。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdict: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdict_summary: Option<String>,
        /// report 形态(2026-10-10 感知底座 spec §4.3):证据来源引用,
        /// ≤500 字符由前端校验;None 不上 wire。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence: Option<String>,
        /// reflect 形态(2026-09-25 commander spec §6.2):验收失败归因,
        /// 白名单 task_unclear | dispatch_issue | agent_blocked | env_issue;
        /// 仅 reflect 上 wire,其余形态 None。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<String>,
        /// reflect 形态(2026-09-25):给前端/用户的改进建议,必填非空。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suggestion: Option<String>,
    },
    /// 2026-10-04(task_list 受控写):task_list 工具的 action="create"
    /// 由工具发出,前端校验后直接落 store(tasks 真相源在前端,同
    /// QueueMutationRequested 先例:无 Rust 侧状态、无 respond 命令)。
    /// 事件在回合进行中到达即落 store,必须进 listener 闸门豁免名单。
    /// `mutation_id` 供前端对账/去重;`folder` 是文件夹**名字**(非 id,
    /// 与 task_list 快照投影口径一致),前端按名字解析 id,未知名字
    /// fail-closed。字段名与 `src/lib/llmTypes.ts` 的
    /// `task_mutation_requested` variant(TaskMutationEvt)逐字对齐;
    /// 无 ts(前端生成);字段不能叫 `kind`(与 serde tag 冲突)。
    TaskMutationRequested {
        mutation_id: String,
        conversation_id: String,
        action: String, // 目前只有 "create"
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// 目标文件夹名字(非 id);未分组 None 不上 wire。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
    },
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CodexPhase {
    Running,
    Compacting,
    Retrying,
}

#[derive(Serialize, Clone, Debug)]
pub struct ToolResultPayload {
    pub output: String,
    pub redactions: Vec<ScrubRedaction>,
    pub metadata: Option<serde_json::Value>,
}

/// Structured error info attached to `LlmEvent::ToolCallCompleted.error`.
/// Enables the frontend to trigger UI toasts on permanent errors
/// (e.g. Tavily API key issues) without relying on string matching.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ToolErrorInfo {
    /// Stable machine-readable code for pattern matching in the UI.
    /// e.g. "run_shell_error" | "tavily_api_key_invalid" | "network_error"
    pub code: String,
    /// Human-readable message (suitable for display in a toast or banner).
    pub message: String,
    /// Whether this error warrants a user-facing toast notification.
    /// `true` for permanent failures (bad config, auth); `false` for
    /// transient failures (timeout, rate limit) where retry may succeed.
    pub is_permanent: bool,
}

// ─── LlmEventEmitter ─────────────────────────────────────────────────────

#[derive(Clone, Default)]
pub struct LlmEventEmitter {
    inner: Arc<Mutex<DeltaBuffer>>,
}

#[derive(Default)]
struct DeltaBuffer {
    text: HashMap<String, String>,
    reasoning: HashMap<String, String>,
}

impl LlmEventEmitter {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn buffer_text(&self, message_id: String, delta: String) {
        let mut buf = self.inner.lock().await;
        buf.text
            .entry(message_id)
            .or_insert_with(String::new)
            .push_str(&delta);
    }

    pub async fn buffer_reasoning(&self, message_id: String, delta: String) {
        let mut buf = self.inner.lock().await;
        buf.reasoning
            .entry(message_id)
            .or_insert_with(String::new)
            .push_str(&delta);
    }

    pub async fn drain(&self) -> (HashMap<String, String>, HashMap<String, String>) {
        let mut buf = self.inner.lock().await;
        (
            std::mem::take(&mut buf.text),
            std::mem::take(&mut buf.reasoning),
        )
    }
}

// ─── emit helpers ─────────────────────────────────────────────────────────

/// Emit one `LlmEvent` to the supplied sink. This is the only
/// emit helper in the core crate — Tauri-flavored callers
/// (`src-tauri/src/llm_commands.rs`) wrap their `AppHandle` in
/// `TauriLlmEventSink` (which implements `LlmEventSink`) and pass
/// that in. CLI / TUI / test callers do the same with their own
/// sinks.
pub fn emit_through(sink: &dyn LlmEventSink, event: LlmEvent) {
    sink.emit(event);
}

/// 回合身份装饰器(2026-10-24,PR #131 Task 2)。
///
/// 在**事件出口**为整轮回合事件统一附加身份(`turn_id` /
/// `turn_origin` / `inline_optimize_attempt_id`),让前端可以把同一条
/// 会话里并存的多个回合(设置页 inline 回合、IM / peer 渠道回合、被
/// 中止后仍在跑完工具调用的旧桌面回合)精确归位。
///
/// 用法:包在**最终 fanout sink** 外一层 —— 桌面 `llm_chat` 包在
/// `FanoutSink` / 单 sink 之外(之后 user commit、batch loop、
/// `run_chat_loop` 的正常 / abort / error 路径、panic fallback 全都
/// 经同一个已装饰 sink);IM / peer 的 `run_im_turn` 同样包在 mirror
/// fanout 之外。装饰器是唯一写身份的出口,调用方构造事件时一律填
/// `None`。
///
/// 不变量:**只补缺、不覆盖** —— `AgentConfigOptimizeProposed` 由工具
/// 侧自己带身份(`turn_origin` 由建工具表的一方钉死,`turn_id` /
/// `inline_optimize_attempt_id` 来自 `ChatArgs`),装饰器只在对应字段
/// 为 `None` 时补,绝不改写已有值。
pub struct IdentifiedLlmEventSink {
    inner: Arc<dyn LlmEventSink>,
    turn_id: Option<String>,
    turn_origin: Option<&'static str>,
    inline_optimize_attempt_id: Option<String>,
}

impl IdentifiedLlmEventSink {
    pub fn new(
        inner: Arc<dyn LlmEventSink>,
        turn_id: Option<String>,
        turn_origin: Option<&'static str>,
        inline_optimize_attempt_id: Option<String>,
    ) -> Self {
        Self {
            inner,
            turn_id,
            turn_origin,
            inline_optimize_attempt_id,
        }
    }
}

impl LlmEventSink for IdentifiedLlmEventSink {
    fn turn_identity(&self) -> Option<super::turn_lifecycle::TurnIdentity> {
        self.inner.turn_identity()
    }
    fn emit(&self, mut event: LlmEvent) {
        match &mut event {
            LlmEvent::UserMessageCommitted {
                turn_id,
                turn_origin,
                inline_optimize_attempt_id,
                ..
            }
            | LlmEvent::TextDelta {
                turn_id,
                turn_origin,
                inline_optimize_attempt_id,
                ..
            }
            | LlmEvent::ReasoningDelta {
                turn_id,
                turn_origin,
                inline_optimize_attempt_id,
                ..
            }
            | LlmEvent::ToolCallStarted {
                turn_id,
                turn_origin,
                inline_optimize_attempt_id,
                ..
            }
            | LlmEvent::ToolCallOutputDelta {
                turn_id,
                turn_origin,
                inline_optimize_attempt_id,
                ..
            }
            | LlmEvent::ToolCallCompleted {
                turn_id,
                turn_origin,
                inline_optimize_attempt_id,
                ..
            }
            | LlmEvent::AssistantFinished {
                turn_id,
                turn_origin,
                inline_optimize_attempt_id,
                ..
            }
            | LlmEvent::CodexTurnPhase {
                turn_id,
                turn_origin,
                inline_optimize_attempt_id,
                ..
            }
            | LlmEvent::ChatFinished {
                turn_id,
                turn_origin,
                inline_optimize_attempt_id,
                ..
            }
            | LlmEvent::AgentConfigOptimizeProposed {
                turn_id,
                turn_origin,
                inline_optimize_attempt_id,
                ..
            } => {
                if turn_id.is_none() {
                    *turn_id = self.turn_id.clone();
                }
                if turn_origin.is_none() {
                    *turn_origin = self.turn_origin;
                }
                if inline_optimize_attempt_id.is_none() {
                    *inline_optimize_attempt_id = self.inline_optimize_attempt_id.clone();
                }
            }
            _ => {}
        }
        self.inner.emit(event);
    }
}

/// Spawn a background task that drains the emitter every 50ms and
/// emits batched TextDelta / ReasoningDelta events through the
/// supplied sink.
///
/// Returns an abort sender — send `true` to stop the loop cleanly
/// (remaining deltas are drained before exit).
pub fn spawn_batch_loop(
    sink: Arc<dyn LlmEventSink>,
    emitter: LlmEventEmitter,
    conversation_id: String,
) -> Arc<watch::Sender<bool>> {
    let (tx, mut rx) = watch::channel(false);
    let conv_id = conversation_id;

    tokio::spawn(async move {
        // Use `sleep` against an `Instant::now()` baseline instead of
        // `tokio::time::interval`. `interval` schedules the next tick
        // based on the previous tick's completion time, so when
        // `drain_and_emit` does real work (lock the emitter's Mutex,
        // clone the HashMap, call `sink.emit` N times — measurable
        // milliseconds under load) the cadence drifts. Reasoning
        // deltas then arrive at ~80ms effective cadence instead of
        // the design target of ~50ms; the user-visible reasoning UI
        // shows visibly chunkier updates. Sleeping against a baseline
        // gives bounded cadence regardless of drain latency.
        //
        // The `next_tick = max(next_tick + interval, now + interval)`
        // clamp prevents busy-spinning when drain latency exceeds
        // the interval: without it, `next_tick += interval` keeps
        // `next_tick` in the past, `sleep_until(past)` returns
        // immediately, and the loop tight-spins under sustained load,
        // starving the chat loop and the abort signal watcher.
        let interval = Duration::from_millis(BATCH_INTERVAL_MS);
        let mut next_tick = tokio::time::Instant::now() + interval;

        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(next_tick) => {
                    drain_and_emit(sink.as_ref(), &emitter, &conv_id).await;
                    let now = tokio::time::Instant::now();
                    next_tick = std::cmp::max(next_tick + interval, now + interval);
                }
                _ = rx.changed() => {
                    if *rx.borrow() {
                        break;
                    }
                }
            }
        }

        // Drain remaining deltas on exit so the last frame isn't lost.
        drain_and_emit(sink.as_ref(), &emitter, &conv_id).await;
    });

    Arc::new(tx)
}

/// Drain all buffered deltas from the emitter and emit one TextDelta /
/// ReasoningDelta event per `(message_id, delta)` pair. Shared by the
/// in-loop tick and the exit-drain path.
///
/// Round-10 fix: now `pub` so the chat loop can call it directly
/// before emitting `ChatFinished`. Previously only the batch-loop's
/// in-tick and exit-drain arms called it, which produced a race: the
/// chat loop sent `batch_handle.send(true)` then immediately called
/// `emit_finish(... ChatFinished)`, but the batch loop on a different
/// worker still had buffered deltas in the emitter and would emit
/// them AFTER `ChatFinished` — the frontend `llmEventListener` then
/// saw `chat_finished` flip streaming=false and the trailing
/// `text_delta` / `reasoning_delta` arrived against a closed message
/// (rendered out-of-order or dropped). The chat loop now drains
/// synchronously before emitting the finish event.
pub async fn drain_and_emit(sink: &dyn LlmEventSink, emitter: &LlmEventEmitter, conv_id: &str) {
    let (text_map, reasoning_map) = emitter.drain().await;
    let ts = chrono::Utc::now().timestamp_millis();
    for (message_id, delta) in text_map {
        if !delta.is_empty() {
            sink.emit(LlmEvent::TextDelta {
                conversation_id: conv_id.to_string(),
                message_id,
                delta,
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts,
            });
        }
    }
    for (message_id, delta) in reasoning_map {
        if !delta.is_empty() {
            sink.emit(LlmEvent::ReasoningDelta {
                conversation_id: conv_id.to_string(),
                message_id,
                delta,
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts,
            });
        }
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────
//
// Lock the wire-format enum (frontend's `LlmEventListener` switches
// on `kind` and reads these fields by exact name — see
// `src/lib/llmEventListener.ts`). Any rename or shape change here
// requires a matching update on the TS side AND a corresponding
// e2e spec to lock the user-facing behavior.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::agent_events::RecordingSink;
    use std::sync::Arc;

    /// Lock the JSON shape of `LlmEvent::TextDelta` — the frontend
    /// reads these field names via `evt.delta` / `evt.message_id` /
    /// etc. If you rename or add a field, update
    /// `src/lib/llmEventListener.ts::case "text_delta":` in the
    /// same PR.
    #[test]
    fn text_delta_serializes_with_snake_case_fields() {
        let e = LlmEvent::TextDelta {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            delta: "hi".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 42,
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "text_delta");
        assert_eq!(v["conversation_id"], "c1");
        assert_eq!(v["message_id"], "m1");
        assert_eq!(v["delta"], "hi");
        assert_eq!(v["ts"], 42);
    }

    /// Lock the JSON shape of `LlmEvent::ToolCallCompleted` —
    /// frontend reads `evt.result.output` / `evt.error` / `evt.stage`
    /// (see `MessageItem` tool-card render). The `stage` field is
    /// load-bearing for the audit judge's `policyStage` propagation.
    #[test]
    fn tool_call_completed_serializes_with_stage_field() {
        let e = LlmEvent::ToolCallCompleted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: "tc1".into(),
            result: Some(ToolResultPayload {
                output: "ok".into(),
                redactions: vec![],
                metadata: None,
            }),
            error: None,
            stage: "exec".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 7,
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "tool_call_completed");
        assert_eq!(v["stage"], "exec");
        assert_eq!(v["result"]["output"], "ok");
        assert!(v["error"].is_null());
    }

    #[test]
    fn tool_call_completed_error_serializes_with_all_fields() {
        let e = LlmEvent::ToolCallCompleted {
            conversation_id: "c1".into(),
            message_id: "m1".into(),
            tool_call_id: "tc1".into(),
            result: None,
            error: Some(ToolErrorInfo {
                code: "run_shell_error".into(),
                message: "execution failed: command not found".into(),
                is_permanent: false,
            }),
            stage: "exec".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 7,
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "tool_call_completed");
        assert_eq!(v["stage"], "exec");
        assert!(v["result"].is_null());
        assert_eq!(v["error"]["code"], "run_shell_error");
        assert_eq!(v["error"]["message"], "execution failed: command not found");
        assert_eq!(v["error"]["isPermanent"], false);
    }

    /// `emit_through` must delegate straight to `sink.emit` —
    /// the only abstraction layer between the chat loop and the
    /// transport. Tests verify it doesn't accidentally clone,
    /// wrap, or filter.
    #[test]
    fn emit_through_delegates_to_sink() {
        let sink = RecordingSink::new();
        emit_through(
            &sink,
            LlmEvent::ChatFinished {
                conversation_id: "c1".into(),
                finish_reason: "stop".into(),
                error: None,
                warnings: None,
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 0,
            },
        );
        let snapshot = sink.snapshot();
        assert_eq!(snapshot.len(), 1);
        match &snapshot[0] {
            LlmEvent::ChatFinished { finish_reason, .. } => {
                assert_eq!(finish_reason, "stop");
            }
            other => panic!("expected ChatFinished, got {other:?}"),
        }
    }

    /// Lock the JSON shape of `LlmEvent::TuiControlGrantRequested` —
    /// 前端 llmEventListener 的 case "tui_control_grant_requested"
    /// 按这些字段名读取(tab_id / agent_id / pid)。
    #[test]
    fn tui_control_grant_requested_serializes() {
        let e = LlmEvent::TuiControlGrantRequested {
            conversation_id: "c1".into(),
            tab_id: "tab-9".into(),
            agent_id: "claude-code".into(),
            pid: 8152,
            ts: 42,
            grant_id: None,
            device_id: None,
            device_name: None,
            generation: None,
            preview: None,
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "tui_control_grant_requested");
        // 会话锚点(2026-10-23 #129 / 2026-10-24 复审):前端据此判定
        // 「卡片属于哪个会话」,派发路径刻意 emit 空串(不是缺字段)。
        assert_eq!(v["conversation_id"], "c1");
        assert_eq!(v["tab_id"], "tab-9");
        assert_eq!(v["agent_id"], "claude-code");
        assert_eq!(v["pid"], 8152);
        // 本机 wire 逐字节兼容:None 字段不得上 wire。
        for k in [
            "grant_id",
            "device_id",
            "device_name",
            "generation",
            "preview",
        ] {
            assert!(v.get(k).is_none(), "本机模式不应序列化 {k}");
        }
    }

    #[test]
    fn tui_control_grant_requested_serializes_remote_fields_when_present() {
        let e = LlmEvent::TuiControlGrantRequested {
            conversation_id: "c1".into(),
            tab_id: "tab-2".into(),
            agent_id: "codex".into(),
            pid: 0,
            ts: 99,
            grant_id: Some("grant-1".into()),
            device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAV".into()),
            device_name: Some("Studio Mac".into()),
            generation: Some("gen-7".into()),
            preview: Some("run tests".into()),
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "tui_control_grant_requested");
        assert_eq!(v["grant_id"], "grant-1");
        assert_eq!(v["device_id"], "01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(v["device_name"], "Studio Mac");
        assert_eq!(v["generation"], "gen-7");
        assert_eq!(v["preview"], "run tests");
    }

    /// Lock the JSON shape of `LlmEvent::AgentConfigEditRequested` —
    /// 前端 llmEventListener 的 case "agent_config_edit_requested"
    /// 按这些字段名读取(agent_id / path / keys;**无 values**)。
    #[test]
    fn agent_config_edit_requested_serializes() {
        let e = LlmEvent::AgentConfigEditRequested {
            conversation_id: "c1".into(),
            agent_id: "claude-code".into(),
            path: "/home/u/.claude/settings.json".into(),
            keys: vec!["env".into(), "model".into()],
            ts: 42,
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "agent_config_edit_requested");
        assert_eq!(v["conversation_id"], "c1");
        assert_eq!(v["agent_id"], "claude-code");
        assert_eq!(v["path"], "/home/u/.claude/settings.json");
        assert_eq!(v["keys"], serde_json::json!(["env", "model"]));
    }

    /// Lock the JSON shape of `LlmEvent::AgentConfigOptimizeProposed` ——
    /// 前端 llmEventListener 的 case "agent_config_optimize_proposed" 按
    /// 这些字段名读取(proposal_id / agent_id / path / items[].key_path /
    /// items[].group / items[].reject_reason;None 字段必须不出现在 wire 上)。
    #[test]
    fn agent_config_optimize_proposed_serializes() {
        let e = LlmEvent::AgentConfigOptimizeProposed {
            conversation_id: "c1".into(),
            proposal_id: "p_ab12cd34ef567890".into(),
            agent_id: "kimi-code".into(),
            path: "/home/u/.kimi-code/config.toml".into(),
            items: vec![crate::agents::config_optimize::ValidatedItem {
                key_path: "loop_control.reserved_context_size".into(),
                current: Some(serde_json::json!(50000)),
                proposed: serde_json::json!(80000),
                grade: "doc".into(),
                reason: "官方推荐".into(),
                source_kind: "doc".into(),
                source_ref: "docs/agents/kimi-code/config-files.md".into(),
                group: "actionable".into(),
                reject_reason: None,
            }],
            turn_origin: Some("desktop"),
            turn_id: Some("turn-7".into()),
            inline_optimize_attempt_id: Some("attempt-7".into()),
            ts: 42,
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "agent_config_optimize_proposed");
        assert_eq!(v["turn_origin"], "desktop");
        assert_eq!(v["turn_id"], "turn-7");
        assert_eq!(v["inline_optimize_attempt_id"], "attempt-7");
        assert_eq!(v["conversation_id"], "c1");
        assert_eq!(v["proposal_id"], "p_ab12cd34ef567890");
        assert_eq!(v["agent_id"], "kimi-code");
        assert_eq!(v["path"], "/home/u/.kimi-code/config.toml");
        assert_eq!(
            v["items"][0]["key_path"],
            "loop_control.reserved_context_size"
        );
        assert_eq!(v["items"][0]["current"], serde_json::json!(50000));
        assert_eq!(v["items"][0]["proposed"], serde_json::json!(80000));
        assert_eq!(v["items"][0]["group"], "actionable");
        // None 字段不上 wire(前端按缺省处理)
        assert!(v["items"][0].get("reject_reason").is_none());
    }

    /// Lock the JSON shape of `LlmEvent::AgentConfigOptimizeConfirmed` ——
    /// 前端 llmEventListener 的 case "agent_config_optimize_confirmed" 按
    /// 这些字段名读取(proposal_id / agent_id / dimensions),且该事件经
    /// remote 扇出(桌面之外还有消费者),字段名漂移会静默丢确认。
    #[test]
    fn agent_config_optimize_confirmed_serializes() {
        let e = LlmEvent::AgentConfigOptimizeConfirmed {
            conversation_id: "c1".into(),
            proposal_id: "p_ab12cd34ef567890".into(),
            agent_id: "kimi-code".into(),
            dimensions: vec!["thinking".into(), "model".into()],
            ts: 42,
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "agent_config_optimize_confirmed");
        assert_eq!(v["conversation_id"], "c1");
        assert_eq!(v["proposal_id"], "p_ab12cd34ef567890");
        assert_eq!(v["agent_id"], "kimi-code");
        assert_eq!(v["dimensions"], serde_json::json!(["thinking", "model"]));
        assert_eq!(v["ts"], 42);
    }

    /// Lock the JSON shape of `LlmEvent::ScheduleChangeRequested` —
    /// 前端 llmEventListener 的 case "schedule_change_requested" 按
    /// 这些字段名读取(change_id / action / schedule_id / enabled /
    /// prompt / schedule_kind / interval_minutes / daily_time /
    /// max_runs;None 字段必须不出现在 wire 上)。
    #[test]
    fn schedule_change_requested_serializes() {
        // add:带完整 payload
        let e = LlmEvent::ScheduleChangeRequested {
            change_id: "sc_1".into(),
            conversation_id: "c1".into(),
            action: "add".into(),
            schedule_id: None,
            enabled: None,
            prompt: Some("每分钟说 hello".into()),
            schedule_kind: Some("interval".into()),
            interval_minutes: Some(5),
            daily_time: None,
            max_runs: Some(10),
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "schedule_change_requested");
        assert_eq!(v["change_id"], "sc_1");
        assert_eq!(v["conversation_id"], "c1");
        assert_eq!(v["action"], "add");
        assert_eq!(v["prompt"], "每分钟说 hello");
        assert_eq!(v["schedule_kind"], "interval");
        assert_eq!(v["interval_minutes"], 5);
        assert_eq!(v["max_runs"], 10);
        // None 字段(skip_serializing_if)不得出现在 wire 上
        assert!(v.get("schedule_id").is_none(), "got: {v}");
        assert!(v.get("enabled").is_none(), "got: {v}");
        assert!(v.get("daily_time").is_none(), "got: {v}");
        // set_enabled:只带 schedule_id + enabled
        let e = LlmEvent::ScheduleChangeRequested {
            change_id: "sc_2".into(),
            conversation_id: "c1".into(),
            action: "set_enabled".into(),
            schedule_id: Some("sched-1".into()),
            enabled: Some(false),
            prompt: None,
            schedule_kind: None,
            interval_minutes: None,
            daily_time: None,
            max_runs: None,
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "schedule_change_requested");
        assert_eq!(v["schedule_id"], "sched-1");
        assert_eq!(v["enabled"], false);
        assert!(v.get("prompt").is_none(), "got: {v}");
        assert!(v.get("schedule_kind").is_none(), "got: {v}");
    }

    /// Lock the JSON shape of `LlmEvent::QueueMutationRequested` —
    /// 前端 llmEventListener 的 case "queue_mutation_requested" 按
    /// 这些字段名读取(mutation_id / conversation_id / action /
    /// item_id / title / brief / target_agent_id / target_pane_id /
    /// source_pane_id / context / precondition / watch_pane_id /
    /// state / verdict / verdict_summary / evidence / cause /
    /// suggestion;None 字段必须不上 wire,
    /// 无 ts —— 与 ScheduleChangeRequested 同规约)。2026-09-21 跨
    /// Agent ToDoList 重设计:mark_ready / phase / ok / dispatch_mode /
    /// summary 删除,新增 dispatch action 与 state / verdict_summary /
    /// source_pane_id 字段。2026-09-25:新增 reflect action 与
    /// cause / suggestion 字段(仅 reflect 形态上 wire)。
    #[test]
    fn queue_mutation_requested_serializes_wire_shape() {
        // report 形态:state / verdict / verdict_summary 上 wire。
        let evt = LlmEvent::QueueMutationRequested {
            mutation_id: "qm_1".into(),
            conversation_id: "conv_1".into(),
            action: "report".into(),
            item_id: Some("q_1".into()),
            title: None,
            brief: None,
            target_agent_id: None,
            target_pane_id: None,
            target_device_id: None,
            source_pane_id: None,
            context: None,
            precondition: None,
            watch_pane_id: None,
            watch_device_id: None,
            state: Some("running".into()),
            verdict: Some("completed".into()),
            verdict_summary: Some("全部测试通过".into()),
            evidence: Some("屏尾显示测试全绿".into()),
            cause: None,
            suggestion: None,
        };
        let v = serde_json::to_value(&evt).unwrap();
        assert_eq!(v["kind"], "queue_mutation_requested");
        assert_eq!(v["action"], "report");
        assert_eq!(v["item_id"], "q_1");
        assert_eq!(v["state"], "running");
        assert_eq!(v["verdict"], "completed");
        assert_eq!(v["verdict_summary"], "全部测试通过");
        assert_eq!(v["evidence"], "屏尾显示测试全绿");
        // 2026-09-25 reflect:非 reflect 形态 cause / suggestion 不上 wire。
        assert!(v.get("cause").is_none(), "got: {v}");
        assert!(v.get("suggestion").is_none(), "got: {v}");
        // 无 ts 字段、None 字段不上 wire(与 ScheduleChangeRequested 同规约)
        assert!(v.get("ts").is_none());
        assert!(v.get("title").is_none());
        assert!(v.get("precondition").is_none(), "got: {v}");
        assert!(v.get("target_device_id").is_none(), "got: {v}");
        assert!(v.get("watch_device_id").is_none(), "got: {v}");
        // 旧字段(phase / ok / dispatch_mode / summary)已从变体删除,
        // 不得出现在 wire 上。
        assert!(v.get("phase").is_none(), "got: {v}");
        assert!(v.get("ok").is_none(), "got: {v}");
        assert!(v.get("dispatch_mode").is_none(), "got: {v}");
        assert!(v.get("summary").is_none(), "got: {v}");

        // create 形态:编排字段(precondition / watch_pane_id / context)上
        // wire;report 字段(state / verdict / verdict_summary)None 不上。
        let evt = LlmEvent::QueueMutationRequested {
            mutation_id: "qm_2".into(),
            conversation_id: "conv_1".into(),
            action: "create".into(),
            item_id: None,
            title: Some("发布官网".into()),
            brief: Some("发版完成后部署".into()),
            target_agent_id: Some("kimi-code".into()),
            target_pane_id: None,
            target_device_id: None,
            source_pane_id: None,
            context: Some("tag v2.3.7".into()),
            precondition: Some("kaya 发版完成".into()),
            watch_pane_id: Some("p1".into()),
            watch_device_id: None,
            state: None,
            verdict: None,
            verdict_summary: None,
            evidence: None,
            cause: None,
            suggestion: None,
        };
        let v = serde_json::to_value(&evt).unwrap();
        assert_eq!(v["action"], "create");
        assert_eq!(v["precondition"], "kaya 发版完成");
        assert_eq!(v["watch_pane_id"], "p1");
        assert_eq!(v["context"], "tag v2.3.7");
        assert!(v.get("target_device_id").is_none(), "got: {v}");
        assert!(v.get("watch_device_id").is_none(), "got: {v}");
        assert!(v.get("item_id").is_none(), "got: {v}");
        assert!(v.get("state").is_none(), "got: {v}");
        assert!(v.get("verdict").is_none(), "got: {v}");
        assert!(v.get("verdict_summary").is_none(), "got: {v}");
        assert!(v.get("evidence").is_none(), "got: {v}");
        assert!(v.get("cause").is_none(), "got: {v}");
        assert!(v.get("suggestion").is_none(), "got: {v}");

        // create 形态带跨机消歧 device_id:Some 时发射 target_device_id / watch_device_id。
        let evt = LlmEvent::QueueMutationRequested {
            mutation_id: "qm_2_remote".into(),
            conversation_id: "conv_1".into(),
            action: "create".into(),
            item_id: None,
            title: Some("跨机联调".into()),
            brief: Some("跑测试".into()),
            target_agent_id: Some("claude-code".into()),
            target_pane_id: Some("p1".into()),
            target_device_id: Some("dev-b".into()),
            source_pane_id: None,
            context: None,
            precondition: Some("等待构建".into()),
            watch_pane_id: Some("p2".into()),
            watch_device_id: Some("dev-c".into()),
            state: None,
            verdict: None,
            verdict_summary: None,
            evidence: None,
            cause: None,
            suggestion: None,
        };
        let v = serde_json::to_value(&evt).unwrap();
        assert_eq!(v["target_pane_id"], "p1");
        assert_eq!(v["target_device_id"], "dev-b");
        assert_eq!(v["watch_pane_id"], "p2");
        assert_eq!(v["watch_device_id"], "dev-c");

        // dispatch 形态:只带 item_id。
        let evt = LlmEvent::QueueMutationRequested {
            mutation_id: "qm_3".into(),
            conversation_id: "conv_1".into(),
            action: "dispatch".into(),
            item_id: Some("q_2".into()),
            title: None,
            brief: None,
            target_agent_id: None,
            target_pane_id: None,
            target_device_id: None,
            source_pane_id: None,
            context: None,
            precondition: None,
            watch_pane_id: None,
            watch_device_id: None,
            state: None,
            verdict: None,
            verdict_summary: None,
            evidence: None,
            cause: None,
            suggestion: None,
        };
        let v = serde_json::to_value(&evt).unwrap();
        assert_eq!(v["action"], "dispatch");
        assert_eq!(v["item_id"], "q_2");
        assert!(v.get("title").is_none(), "got: {v}");
        assert!(v.get("verdict").is_none(), "got: {v}");

        // reflect 形态(2026-09-25):item_id / cause / suggestion 上 wire,
        // 其余字段全 None 不上。
        let evt = LlmEvent::QueueMutationRequested {
            mutation_id: "qm_4".into(),
            conversation_id: "conv_1".into(),
            action: "reflect".into(),
            item_id: Some("q_1".into()),
            title: None,
            brief: None,
            target_agent_id: None,
            target_pane_id: None,
            target_device_id: None,
            source_pane_id: None,
            context: None,
            precondition: None,
            watch_pane_id: None,
            watch_device_id: None,
            state: None,
            verdict: None,
            verdict_summary: None,
            evidence: None,
            cause: Some("agent_blocked".into()),
            suggestion: Some("换 claude-code 重试".into()),
        };
        let v = serde_json::to_value(&evt).unwrap();
        assert_eq!(v["action"], "reflect");
        assert_eq!(v["item_id"], "q_1");
        assert_eq!(v["cause"], "agent_blocked");
        assert_eq!(v["suggestion"], "换 claude-code 重试");
        assert!(v.get("title").is_none(), "got: {v}");
        assert!(v.get("verdict").is_none(), "got: {v}");
        assert!(v.get("state").is_none(), "got: {v}");
    }

    /// Lock the JSON shape of `LlmEvent::TaskMutationRequested`(2026-10-04
    /// task_list 受控写)—— 前端 llmEventListener 的
    /// case "task_mutation_requested" 按这些字段名读取(mutation_id /
    /// conversation_id / action / title / folder;None 字段必须不上
    /// wire,无 ts —— 与 QueueMutationRequested 同规约)。
    #[test]
    fn task_mutation_requested_serializes_wire_shape() {
        // create 形态:title / folder 全上 wire。
        let evt = LlmEvent::TaskMutationRequested {
            mutation_id: "tm_1".into(),
            conversation_id: "conv_1".into(),
            action: "create".into(),
            title: Some("买牛奶".into()),
            folder: Some("生活".into()),
        };
        let v = serde_json::to_value(&evt).unwrap();
        assert_eq!(v["kind"], "task_mutation_requested");
        assert_eq!(v["mutation_id"], "tm_1");
        assert_eq!(v["conversation_id"], "conv_1");
        assert_eq!(v["action"], "create");
        assert_eq!(v["title"], "买牛奶");
        assert_eq!(v["folder"], "生活");
        assert!(v.get("ts").is_none(), "got: {v}");
        // 无 folder 的 create 形态:None 字段不上 wire。
        let evt = LlmEvent::TaskMutationRequested {
            mutation_id: "tm_2".into(),
            conversation_id: "conv_1".into(),
            action: "create".into(),
            title: Some("写周报".into()),
            folder: None,
        };
        let v = serde_json::to_value(&evt).unwrap();
        assert_eq!(v["title"], "写周报");
        assert!(v.get("folder").is_none(), "got: {v}");
        // 防御形态:title None 也不上 wire(前端必填校验 fail-closed)。
        let evt = LlmEvent::TaskMutationRequested {
            mutation_id: "tm_3".into(),
            conversation_id: "conv_1".into(),
            action: "create".into(),
            title: None,
            folder: None,
        };
        let v = serde_json::to_value(&evt).unwrap();
        assert!(v.get("title").is_none(), "got: {v}");
        assert!(v.get("folder").is_none(), "got: {v}");
    }

    /// Round-60: `ChatFinished.warnings` is `None` for the common
    /// no-warning case (the agent loop passes `Vec::new()` and
    /// `emit_finish` normalizes empty → `None` on the wire so the
    /// TS-side default-of-undefined still means "no warning").
    #[test]
    fn chat_finished_serializes_with_warnings_field() {
        let e = LlmEvent::ChatFinished {
            conversation_id: "c1".into(),
            finish_reason: "stop".into(),
            error: None,
            warnings: Some(vec!["模型声称查了 Tavily".into()]),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 99,
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "chat_finished");
        assert_eq!(v["warnings"][0], "模型声称查了 Tavily");
    }

    fn legacy_turn_events() -> Vec<LlmEvent> {
        vec![
            LlmEvent::UserMessageCommitted {
                conversation_id: "c1".into(),
                message_id: "u1".into(),
                content: "hello".into(),
                display_content: None,
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 1,
            },
            LlmEvent::TextDelta {
                conversation_id: "c1".into(),
                message_id: "m1".into(),
                delta: "text".into(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 2,
            },
            LlmEvent::ReasoningDelta {
                conversation_id: "c1".into(),
                message_id: "m1".into(),
                delta: "reasoning".into(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 3,
            },
            LlmEvent::ToolCallStarted {
                conversation_id: "c1".into(),
                message_id: "m1".into(),
                tool_call_id: "tc1".into(),
                name: "run_shell".into(),
                args: serde_json::json!({"command": "ls"}),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 4,
            },
            LlmEvent::ToolCallCompleted {
                conversation_id: "c1".into(),
                message_id: "m1".into(),
                tool_call_id: "tc1".into(),
                result: None,
                error: None,
                stage: "exec".into(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 5,
            },
            LlmEvent::AssistantFinished {
                conversation_id: "c1".into(),
                message_id: "m1".into(),
                finish_reason: "stop".into(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 6,
            },
            LlmEvent::ChatFinished {
                conversation_id: "c1".into(),
                finish_reason: "error".into(),
                error: Some("boom".into()),
                warnings: None,
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 7,
            },
        ]
    }

    #[test]
    fn identified_sink_stamps_one_identity_on_every_turn_event() {
        let sink = Arc::new(RecordingSink::new());
        let identified = IdentifiedLlmEventSink::new(
            sink.clone(),
            Some("turn-1".into()),
            Some("desktop"),
            Some("attempt-1".into()),
        );
        for event in legacy_turn_events() {
            identified.emit(event);
        }

        let events = sink.snapshot();
        assert_eq!(events.len(), 7);
        for event in events {
            let wire = serde_json::to_value(event).unwrap();
            assert_eq!(wire["turn_id"], "turn-1", "got: {wire}");
            assert_eq!(wire["turn_origin"], "desktop", "got: {wire}");
            assert_eq!(
                wire["inline_optimize_attempt_id"], "attempt-1",
                "got: {wire}"
            );
        }
    }

    #[test]
    fn identified_sink_only_fills_missing_proposal_identity() {
        let sink = Arc::new(RecordingSink::new());
        let identified = IdentifiedLlmEventSink::new(
            sink.clone(),
            Some("wrapper-turn".into()),
            Some("im"),
            Some("wrapper-attempt".into()),
        );
        identified.emit(LlmEvent::AgentConfigOptimizeProposed {
            conversation_id: "c1".into(),
            proposal_id: "p1".into(),
            agent_id: "kimi-code".into(),
            path: "/tmp/config.toml".into(),
            items: vec![],
            turn_origin: None,
            turn_id: Some("proposal-turn".into()),
            inline_optimize_attempt_id: Some("proposal-attempt".into()),
            ts: 42,
        });

        let events = sink.snapshot();
        let wire = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(wire["turn_id"], "proposal-turn");
        assert_eq!(wire["turn_origin"], "im");
        assert_eq!(wire["inline_optimize_attempt_id"], "proposal-attempt");
    }

    #[test]
    fn legacy_events_omit_all_identity_fields_from_wire() {
        for event in legacy_turn_events() {
            let wire = serde_json::to_value(event).unwrap();
            assert!(wire.get("turn_id").is_none(), "got: {wire}");
            assert!(wire.get("turn_origin").is_none(), "got: {wire}");
            assert!(
                wire.get("inline_optimize_attempt_id").is_none(),
                "got: {wire}"
            );
        }
    }

    /// `spawn_batch_loop` must drain remaining deltas on exit so the
    /// last frame isn't lost. We buffer text + reasoning, then send
    /// `true` on the abort handle, then assert the sink saw exactly
    /// the buffered content.
    #[tokio::test]
    async fn spawn_batch_loop_drains_remaining_on_exit() {
        let sink = Arc::new(RecordingSink::new());
        let emitter = LlmEventEmitter::new();
        emitter.buffer_text("m1".into(), "hello".into()).await;
        emitter
            .buffer_reasoning("m1".into(), "thinking".into())
            .await;

        let abort = spawn_batch_loop(sink.clone(), emitter.clone(), "c1".into());
        // Give the batch loop one tick to drain normally.
        tokio::time::sleep(Duration::from_millis(BATCH_INTERVAL_MS + 20)).await;
        abort.send(true).unwrap();

        // The 50ms tick should have already drained the buffers, so
        // the snapshot may already have the deltas. We don't assert
        // ordering (the tick could land anywhere) — we just assert
        // the events made it through.
        //
        // 轮询而非一次性 snapshot(2026-08-30,PR #42 Windows CI flake
        // 修复):`abort.send` 是 fire-and-forget,loop 的 `rx.changed()`
        // 唤醒 + exit drain 都是异步;高负载 runner 上 batch task 甚至
        // 可能还没被首次调度(70ms sleep 内一个 tick 都没跑),一次性
        // snapshot 会抢到两者都未落地的窗口看到 `[]`。改为带 2s
        // deadline 的条件轮询(10ms 步进),语义不变、只消除时序运气。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let _kinds: Vec<&str> = loop {
            let snapshot = sink.snapshot();
            let kinds: Vec<&str> = snapshot
                .iter()
                .map(|e| match e {
                    LlmEvent::TextDelta { .. } => "text_delta",
                    LlmEvent::ReasoningDelta { .. } => "reasoning_delta",
                    _ => "other",
                })
                .collect();
            if kinds.contains(&"text_delta") || kinds.contains(&"reasoning_delta") {
                break kinds;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected at least one delta after batch tick + exit drain; got {kinds:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
    }
}
