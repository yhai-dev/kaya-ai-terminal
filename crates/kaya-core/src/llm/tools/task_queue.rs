// crates/kaya-core/src/llm/tools/task_queue.rs
//
// task_queue 工具 —— 任务队列(agent 间交接 / 忙时排队 / 验收)。
//
// 数据流与 task_list 同款:前端 store 的 todoList(2026-09-21 跨 Agent
// ToDoList,v50 重设计)是唯一权威,每回合经 ChatArgs.queue_snapshot
// 透传进来(全量投影,state 三态 pending / running / failed —— 三值是
// 刻意保住的 wire 边界:done 是前端 store 持久态(2026-10-10 感知底座:
// 验收 completed 在前端落 done 留痕而非删除),不进 queue_snapshot)。
// 差异:本工具可写 —— create / dispatch /
// report / reflect(2026-09-25)经 LlmEvent::QueueMutationRequested 发给
// 前端,前端校验后落
// store(ScheduleChangeRequested 先例:Rust 不持有队列状态、无 respond
// 命令)。事件在回合进行中到达,listener 有闸门豁免。
// 注意:queue 投影带 id(dispatch / report 要按 item_id 引用),与 tasks
// 投影刻意不带 id 不同(对齐 schedules 投影)。
// report 语义:state 字段**只校验不使用**(白名单三态,未知值
// fail-closed),结果由 verdict 决定 —— 2026-10-10 感知底座(spec §4.3)
// 五值收敛:completed | in_progress | failed | uncertain | unrelated
// (旧六值 pass|fail|inconclusive|done|doing|unrelated 废止),可选
// evidence 引用证据来源 —— 与前端 queueMutations 的判定逐字对齐。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::coordination::model::{SchedulingAuthority, SchedulingAuthoritySnapshot};
use crate::llm::agent_events::LlmEventSink;
use crate::llm::events::LlmEvent;
use crate::llm::locale::Locale;
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};

/// 队列条目状态(2026-09-21 跨 Agent ToDoList 重设计):收窄为三态枚举,
/// 与 TS `QueueSnapshotItem.state` / 前端 `KNOWN_TODO_STATES` 白名单逐字
/// 对齐;旧值(queued / dispatched / done)与未知值反序列化直接失败
/// (fail-closed)。三值是刻意保住的 wire 边界:done 是前端 store 持久态
/// (2026-10-10 感知底座:验收 completed 在前端落 done 留痕而非删除),
/// 不进 queue_snapshot,故 list 永远看不到 done。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueueItemState {
    Pending,
    Running,
    Failed,
}

impl QueueItemState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Failed => "failed",
        }
    }
}

/// reflect 回写的归因(2026-09-25 commander spec §6.2):验收失败后由
/// 前端引擎写入条目,随快照回传。Task 5 的 TS 投影按此形状发。
#[derive(Debug, Clone, Deserialize)]
pub struct QueueItemReflection {
    pub cause: String,
    pub suggestion: String,
}

/// 队列条目快照。wire 与前端 queueSnapshotItems(src/lib/llm.ts)逐字对齐。
#[derive(Debug, Clone, Deserialize)]
pub struct QueueItem {
    pub id: String,
    pub seq: u32,
    pub title: String,
    pub brief: String,
    pub state: QueueItemState,
    pub target_agent_id: String,
    #[serde(default)]
    pub target_pane_id: Option<String>,
    /// 远端任务可在派发前只选设备，并通过独立观察 pane 进入感知回合。
    #[serde(default)]
    pub target_device_id: Option<String>,
    /// 执行前置(自然语言,时机判断依据);无前置不带该键。
    #[serde(default)]
    pub precondition: Option<String>,
    /// failed 条目的失败原因(供 agent 向用户说明);非 failed 不带该键。
    #[serde(default)]
    pub fail_reason: Option<String>,
    /// failed 条目的归因回写(reflect action,2026-09-25);未 reflect 不带该键。
    #[serde(default)]
    pub reflection: Option<QueueItemReflection>,
    /// failed 条目的结构化失败分类(2026-10-10 感知底座 spec §7):
    /// agent_failed | sensing_failed | target_gone | env_blocked;
    /// 非 failed 或无归因不带该键。
    /// 注意:四值白名单只在前端(queueMutations)强制;Rust 侧按透传
    /// 字符串处理、不校验(工具表由前端快照注入,值域闸收敛在一处)。
    #[serde(default)]
    pub fail_cause: Option<String>,
}

pub struct TaskQueueTool {
    pub queue: Vec<QueueItem>,
    /// 本回合感知 / 反思条目原顺序；短引用只在该不可变快照中解析，不代表授权。
    pub queue_item_ids: Vec<String>,
    pub sink: Arc<dyn LlmEventSink>,
    pub conversation_id: String,
    pub coordination: Option<crate::coordination::engine::CoordinationEngine>,
    /// 由壳层注入的本回合用户 Trigger；host 不获得规划授权。
    pub source_trigger_id: Option<String>,
    pub local_tabs: Option<crate::pty::history::TerminalHistoryStore>,
    pub state_registry: Option<crate::agents::state_registry::AgentStateRegistry>,
    pub remote_bridge: Option<Arc<dyn crate::remote::peer_agent_access::RemoteAgentBridge>>,
    pub strict_scrub: bool,
}

/// 短引用的映射只来自本机 host 回合元数据，不接受普通 Chat 扩大成员集。
/// 真正写入仍受当前 authority、turn 身份和前端 activeTurn 覆盖集校验。
pub fn validate_queue_item_ids(
    host_turn: bool,
    ids: &[String],
    queue: &[QueueItem],
) -> Result<(), ToolError> {
    if ids.is_empty() {
        return Ok(());
    }
    let invalid = || ToolError::InvalidArgs("task_queue: invalid host item context".into());
    if !host_turn || ids.len() > queue.len() {
        return Err(invalid());
    }
    let mut counts = HashMap::new();
    for item in queue {
        *counts.entry(item.id.as_str()).or_insert(0usize) += 1;
    }
    let mut seen = HashSet::new();
    for (index, id) in ids.iter().enumerate() {
        if id.is_empty()
            || id.len() > 128
            || id.trim() != id
            || !seen.insert(id.as_str())
            || counts.get(id.as_str()) != Some(&1)
            // 真实 legacy ID 若恰好等于短引用，绝不猜它表示哪一个成员。
            || counts.contains_key(format!("task_ref_{}", index + 1).as_str())
        {
            return Err(invalid());
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct TaskQueueArgs {
    action: String,
    plan: Option<Value>,
    // create 参数:title / brief / target_agent_id 必填,其余可选
    //(2026-09-21 重设计:dispatch_mode 删除,派发一律由前端引擎执行)。
    title: Option<String>,
    brief: Option<String>,
    target_agent_id: Option<String>,
    target_pane_id: Option<String>,
    target_device_id: Option<String>,
    precondition: Option<String>,
    watch_pane_id: Option<String>,
    watch_device_id: Option<String>,
    context: Option<String>,
    // dispatch / report 参数:item_id。
    item_id: Option<String>,
    // report 参数:state 只校验不使用(verdict 决定结果);verdict /
    // state 白名单与前端 queueMutations 逐字对齐。
    state: Option<String>,
    verdict: Option<String>,
    verdict_summary: Option<String>,
    // report 参数(2026-10-10 感知底座 spec §4.3):证据来源引用
    //(≤500 字符,前端校验),如「git log 新增 2 个 commit」;可选。
    evidence: Option<String>,
    // reflect 参数(2026-09-25):cause 白名单四值,suggestion 必填非空。
    cause: Option<String>,
    suggestion: Option<String>,
}

/// target_agent_id 建时校验(spec §5,盘点硬伤 #2):只接受 catalog 内置
/// 且 collaborative 的 agent(内置四家 AI CLI);拼错/不存在直接拒,
/// 不再产生永远滞留的幽灵条目。不读 agents.d 覆盖与 overrides
/// (load_catalog_from(None) 是测试基线同款口径)。
fn is_known_collaborative_agent(agent_id: &str) -> bool {
    crate::agents::catalog::load_catalog_from(None).supports_programmatic_input(agent_id)
}

/// reflect 的 cause 白名单(2026-09-25 commander spec §6.2):前端
/// queueMutations 同一份,改动两侧同步。
const REFLECT_CAUSES: [&str; 4] = [
    "task_unclear",
    "dispatch_issue",
    "agent_blocked",
    "env_issue",
];

/// dispatch / report / reflect 共用的 item_id 非空校验。校验失败是模型参数问题,
/// 返回 Err(InvalidArgs) —— 与 schedule_manage 的 Ok-marker 姿态不同:
/// 缺字段属于协议错误,事件绝不能发出。
/// 文案按 locale 中英双语(zh 与本地化前逐字节一致)。
fn require_item_id(
    args: &TaskQueueArgs,
    action: &str,
    locale: Locale,
) -> Result<String, ToolError> {
    match &args.item_id {
        Some(s) if !s.trim().is_empty() => Ok(s.clone()),
        _ => Err(ToolError::InvalidArgs(if locale.is_zh() {
            format!("task_queue: {action} 需要非空 item_id(从 list 快照的 [id: ...] 取)")
        } else {
            format!(
                "task_queue: {action} requires a non-empty item_id (take it from the [id: ...] field of the list snapshot)"
            )
        })),
    }
}

/// create / dispatch / report / reflect 共用的受理标记(已提交,等待前端
/// 校验执行)。zh 与本地化前逐字节一致(含两处全角分号);en 为对应译文。
fn acceptance_marker(action: &str, locale: Locale) -> String {
    if locale.is_zh() {
        format!("已提交,等待前端校验执行({action})。快照在下回合更新;不要在同一回合用 list 确认。")
    } else {
        format!(
            "Submitted for client-side validation ({action}). The snapshot updates next turn; \
             do NOT call list to confirm in the same turn."
        )
    }
}

struct NormalizedPaneRef {
    pane_id: String,
    device_id: Option<String>,
    from_remote_prefix: bool,
}

fn normalize_pane_ref(
    raw_pane: Option<&str>,
    explicit_device: Option<&str>,
    pane_field: &str,
    device_field: &str,
    locale: Locale,
) -> Result<Option<NormalizedPaneRef>, ToolError> {
    let Some(raw) = raw_pane else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Err(ToolError::InvalidArgs(if locale.is_zh() {
            format!("task_queue: {pane_field} 不能为空")
        } else {
            format!("task_queue: {pane_field} cannot be empty")
        }));
    }
    if let Some(rest) = raw.strip_prefix("remote:") {
        let Some((dev, native)) = rest.split_once(':') else {
            return Err(ToolError::InvalidArgs(if locale.is_zh() {
                format!(
                    "task_queue: {pane_field} 非法远程前缀格式 (应为 remote:<device_id>:<pane_id>)"
                )
            } else {
                format!("task_queue: malformed remote prefix in {pane_field} (expected remote:<device_id>:<pane_id>)")
            }));
        };
        if !crate::remote::peer_protocol::is_valid_peer_id(dev)
            || !crate::history::io::is_valid_tab_id(native)
        {
            return Err(ToolError::InvalidArgs(if locale.is_zh() {
                format!("task_queue: {pane_field} 非法远程标识 (应为 remote:<device_id>:<pane_id>)")
            } else {
                format!("task_queue: invalid remote target in {pane_field} (expected remote:<device_id>:<pane_id>)")
            }));
        }
        if let Some(exp_dev) = explicit_device {
            if exp_dev != dev {
                return Err(ToolError::InvalidArgs(if locale.is_zh() {
                    format!(
                        "task_queue: {pane_field} 指定了设备 {dev:?}, 与 {device_field} {exp_dev:?} 冲突"
                    )
                } else {
                    format!(
                        "task_queue: {pane_field} specifies device {dev:?}, which conflicts with {device_field} {exp_dev:?}"
                    )
                }));
            }
        }
        return Ok(Some(NormalizedPaneRef {
            pane_id: native.to_string(),
            device_id: Some(dev.to_string()),
            from_remote_prefix: true,
        }));
    }
    Ok(Some(NormalizedPaneRef {
        pane_id: raw.to_string(),
        device_id: explicit_device.map(str::to_string),
        from_remote_prefix: false,
    }))
}

fn is_explicit_local_device(dev: &str, self_device_id: Option<&str>) -> bool {
    self_device_id == Some(dev) || (self_device_id.is_none() && dev == "local")
}

fn rewrite_ambiguous_device_param(
    err: ToolError,
    pane_param: &str,
    device_param: &str,
) -> ToolError {
    match err {
        ToolError::InvalidArgs(mut msg) => {
            if let Some(rest) = msg.strip_prefix("tab_id ") {
                msg = format!("{pane_param} {rest}");
            } else if let Some(rest) = msg.strip_prefix("ambiguous tab_id ") {
                msg = format!("ambiguous {pane_param} {rest}");
            }
            if let Some(prefix) = msg.strip_suffix(";请传 device_id 参数消歧") {
                msg = format!("{prefix};请传 {device_param} 参数消歧");
            } else if let Some(prefix) = msg.strip_suffix("; pass device_id to disambiguate") {
                msg = format!("{prefix}; pass {device_param} to disambiguate");
            }
            ToolError::InvalidArgs(msg)
        }
        other => other,
    }
}

impl TaskQueueTool {
    fn is_runtime_wired(&self) -> bool {
        self.remote_bridge.is_some() || self.local_tabs.is_some() || self.state_registry.is_some()
    }

    fn self_device_id(&self) -> Option<String> {
        self.remote_bridge
            .as_deref()
            .and_then(|bridge| bridge.self_device_id())
            .filter(|id| !id.is_empty())
    }

    fn has_local_pane(&self, pane_id: &str) -> bool {
        let in_tabs = self.local_tabs.as_ref().is_some_and(|store| {
            store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(pane_id)
        });
        if in_tabs {
            return true;
        }
        self.state_registry.as_ref().is_some_and(|reg| {
            reg.lock().get(pane_id).is_some_and(|entry| {
                entry.state != crate::agents::state_registry::AgentRunState::Exited
            })
        })
    }

    fn resolve_runtime_pane_ref(
        &self,
        pane_ref: NormalizedPaneRef,
        explicit_device_passed: bool,
        required_agent_id: Option<&str>,
        pane_param: &str,
        device_param: &str,
        locale: Locale,
    ) -> Result<(Option<String>, Option<String>), ToolError> {
        let zh = locale.is_zh();
        let self_device_id = self.self_device_id();
        let has_local = self.has_local_pane(&pane_ref.pane_id);

        if !pane_ref.from_remote_prefix {
            if let Some(dev) = pane_ref.device_id.as_deref() {
                if is_explicit_local_device(dev, self_device_id.as_deref()) {
                    if has_local {
                        return Ok((Some(pane_ref.pane_id), Some("local".to_string())));
                    }
                    let safe_pane = super::scrub_remote_single_line(
                        &pane_ref.pane_id,
                        self.strict_scrub,
                        crate::llm::scrub::ScrubLevel::Strict,
                    );
                    return Err(ToolError::TargetNotFound(if zh {
                        format!("task_queue: 本机未找到 {pane_param} {safe_pane:?}")
                    } else {
                        format!("task_queue: unknown local {pane_param} {safe_pane:?}")
                    }));
                }
            }
        }

        let resolved = super::resolve_target_or_err(
            &pane_ref.pane_id,
            pane_ref.device_id.as_deref(),
            has_local,
            self.remote_bridge.as_deref(),
            zh,
            self.strict_scrub,
            crate::llm::scrub::ScrubLevel::Strict,
        )
        .map_err(|err| rewrite_ambiguous_device_param(err, pane_param, device_param))?;

        match resolved {
            super::ResolvedToolTarget::Local => {
                if pane_ref.from_remote_prefix {
                    let safe_pane = super::scrub_remote_single_line(
                        &pane_ref.pane_id,
                        self.strict_scrub,
                        crate::llm::scrub::ScrubLevel::Strict,
                    );
                    return Err(ToolError::TargetNotFound(if zh {
                        format!("task_queue: 未知或离线远程 {pane_param} {safe_pane:?}")
                    } else {
                        format!("task_queue: unknown or offline remote {pane_param} {safe_pane:?}")
                    }));
                }
                let out_device = if explicit_device_passed {
                    Some("local".to_string())
                } else {
                    None
                };
                Ok((Some(pane_ref.pane_id), out_device))
            }
            super::ResolvedToolTarget::Remote(entry) => {
                if entry.state == crate::agents::state_registry::AgentRunState::Exited
                    || entry.access_mode == crate::remote::peer_protocol::PeerAccessMode::Off
                    || entry.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID
                {
                    let safe_pane = super::scrub_remote_single_line(
                        &entry.pane_id,
                        self.strict_scrub,
                        crate::llm::scrub::ScrubLevel::Strict,
                    );
                    return Err(ToolError::TargetNotFound(if zh {
                        format!("task_queue: 远程 {pane_param} {safe_pane:?} 不可用或已退出")
                    } else {
                        format!("task_queue: remote {pane_param} {safe_pane:?} is unavailable or exited")
                    }));
                }
                if let Some(expected_agent_id) = required_agent_id {
                    if entry.agent_id != expected_agent_id {
                        let safe_agent = super::scrub_remote_single_line(
                            &entry.agent_id,
                            self.strict_scrub,
                            crate::llm::scrub::ScrubLevel::Strict,
                        );
                        return Err(ToolError::InvalidArgs(if zh {
                            format!(
                                "task_queue: 目标 pane {:?} (device_id={}) 上运行的是 {:?}, 与 target_agent_id {:?} 不匹配",
                                entry.pane_id, entry.device_id, safe_agent, expected_agent_id
                            )
                        } else {
                            format!(
                                "task_queue: target pane {:?} (device_id={}) is running {:?}, which does not match target_agent_id {:?}",
                                entry.pane_id, entry.device_id, safe_agent, expected_agent_id
                            )
                        }));
                    }
                }
                Ok((Some(entry.pane_id), Some(entry.device_id)))
            }
        }
    }

    fn resolve_item_id(&self, id: String) -> Result<String, ToolError> {
        if self.queue_item_ids.is_empty() {
            // 旧 client / 普通 Chat 继续使用真实 ID；没有映射时不解释新引用。
            if id.starts_with("task_ref_") && !self.queue.iter().any(|item| item.id == id) {
                return Err(ToolError::InvalidArgs(
                    "task_queue: unknown item reference".into(),
                ));
            }
            return Ok(id);
        }
        validate_queue_item_ids(true, &self.queue_item_ids, &self.queue)?;
        if let Some(index) = id.strip_prefix("task_ref_") {
            if let Ok(index) = index.parse::<usize>() {
                if index > 0 && id == format!("task_ref_{index}") {
                    if let Some(value) = self.queue_item_ids.get(index - 1) {
                        return Ok(value.clone());
                    }
                }
            }
            // 非引用范围的同名真实 ID 仍可按普通 ID 使用，但须属于本回合。
        }
        if self.queue_item_ids.contains(&id) {
            return Ok(id);
        }
        Err(ToolError::InvalidArgs(
            "task_queue: unknown item reference".into(),
        ))
    }

    fn is_local_host_item(&self, item_id: &str) -> bool {
        let self_id = self
            .coordination
            .as_ref()
            .map(|c| c.device_id())
            .filter(|s| !s.is_empty());
        self.queue
            .iter()
            .find(|i| i.id == item_id)
            .is_some_and(|i| {
                let dev_ok = i
                    .target_device_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none_or(|d| Some(d) == self_id);
                let pane_ok = !i
                    .target_pane_id
                    .as_deref()
                    .is_some_and(|s| s.trim().starts_with("remote:"));
                dev_ok && pane_ok
            })
    }

    fn is_captured_remote_item(
        &self,
        item_id: Option<&str>,
        local_device_id: &str,
        locale: Locale,
    ) -> bool {
        if self.queue_item_ids.is_empty() {
            return false;
        }
        let Some(item) = item_id
            .and_then(|id| self.resolve_item_id(id.to_owned()).ok())
            .and_then(|id| self.queue.iter().find(|item| item.id == id))
        else {
            return false;
        };
        // 设备和 pane 取自已校验的 host 队列快照，旧快照仍可从远端 pane 前缀取设备。
        let Ok(device_id) = super::validate_optional_device_id(item.target_device_id.as_deref())
        else {
            return false;
        };
        let Ok(pane) = normalize_pane_ref(
            item.target_pane_id.as_deref(),
            device_id.as_deref(),
            "target_pane_id",
            "target_device_id",
            locale,
        ) else {
            return false;
        };
        let device_id = match pane {
            Some(pane) if crate::history::io::is_valid_tab_id(&pane.pane_id) => pane.device_id,
            Some(_) => return false,
            None => device_id,
        };
        device_id.is_some_and(|id| id != local_device_id)
    }

    async fn execute_coordination(
        &self,
        raw: Value,
        engine: &crate::coordination::engine::CoordinationEngine,
        authority: SchedulingAuthoritySnapshot,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        use crate::coordination::plan::PlanDraft;
        use crate::coordination::router::{
            validate_eval_result, EvalSnapshot, EvalSuggestion, RouterSnapshot,
        };
        use crate::coordination::source::{ActorKind, DecisionKind, Trust};
        let args: TaskQueueArgs = serde_json::from_value(raw)
            .map_err(|_| ToolError::InvalidArgs("invalid_coordination_request".into()))?;
        if super::is_read_only_mutations_blocked()
            && matches!(
                args.action.as_str(),
                "create" | "dispatch" | "report" | "reflect" | "propose_plan" | "propose_adopt"
            )
        {
            return Err(super::read_only_mutation_denied(
                "task_queue",
                args.action.as_str(),
                locale,
            ));
        }
        let writer_epoch = authority.writer_epoch;
        let result = match args.action.as_str() {
            "report" | "reflect"
                if authority.authority == SchedulingAuthority::Coordination
                    && self.is_captured_remote_item(
                        args.item_id.as_deref(),
                        engine.device_id(),
                        locale,
                    ) =>
            {
                return if args.action == "report" {
                    self.report(&args, locale)
                } else {
                    self.reflect(&args, locale)
                };
            }
            "list" => {
                let mut value = serde_json::to_value(engine.work_list(100).await.map_err(|error| ToolError::Execution(error.code().into()))?).map_err(|_| ToolError::Execution("coordination_projection_failed".into()))?;
                value["policy_version"] = json!(engine.store().proactivity_policy().await.map_err(|error| ToolError::Execution(error.code().into()))?.policy_version);
                Ok(value)
            }
            "propose_plan" => {
                let trigger = self.source_trigger_id.as_ref().ok_or_else(|| ToolError::Execution("eval_denied".into()))?;
                let mut proposal = args.plan.ok_or_else(|| ToolError::InvalidArgs("plan_required".into()))?;
                if !proposal.is_object() { return Err(ToolError::InvalidArgs("plan_invalid".into())); }
                if serde_json::to_vec(&proposal).map_or(true, |bytes| bytes.len() > 128 * 1024) {
                    return Err(ToolError::InvalidArgs("plan_invalid".into()));
                }
                proposal["source_trigger_id"] = json!(trigger);
                if let Some(dependencies) = proposal.get_mut("dependencies").and_then(Value::as_array_mut) {
                    for dependency in dependencies {
                        let value = dependency.as_object_mut().ok_or_else(|| ToolError::InvalidArgs("plan_invalid".into()))?;
                        value.entry("acceptance_criteria_hash").or_insert_with(|| json!("0".repeat(64)));
                        value.entry("plan_revision").or_insert(json!(1));
                    }
                }
                // 摘要哈希是确定性派生元数据，不要求模型猜 SHA-256。
                if let Some(nodes) = proposal.get_mut("nodes").and_then(Value::as_array_mut) {
                    for node in nodes {
                        if let Some(criteria) = node.get_mut("acceptance_criteria").and_then(Value::as_array_mut) {
                            for criterion in criteria {
                                let clean = crate::coordination::work::AcceptanceCriterion::new(
                                    criterion.get("kind").and_then(Value::as_str).unwrap_or_default(),
                                    criterion.get("summary").and_then(Value::as_str).unwrap_or_default(),
                                ).ok_or_else(|| ToolError::InvalidArgs("plan_invalid".into()))?;
                                *criterion = serde_json::to_value(clean).map_err(|_| ToolError::InvalidArgs("plan_invalid".into()))?;
                            }
                        }
                    }
                }
                let mut draft: PlanDraft = serde_json::from_value(proposal).map_err(|_| ToolError::InvalidArgs("plan_invalid".into()))?;
                let criteria: std::collections::HashMap<_, _> = draft.nodes.iter().map(|node| (node.work_item_id.clone(), node.criteria_hash())).collect();
                for dependency in &mut draft.dependencies {
                    dependency.acceptance_criteria_hash = criteria.get(&dependency.upstream_work_item_id).cloned().ok_or_else(|| ToolError::InvalidArgs("plan_invalid".into()))?;
                    dependency.plan_revision = draft.expected_revision.unwrap_or(0).checked_add(1).ok_or_else(|| ToolError::InvalidArgs("plan_invalid".into()))?;
                }
                let current = RouterSnapshot { policy_version: engine.store().proactivity_policy().await.map_err(|error| ToolError::Execution(error.code().into()))?.policy_version, work_graph_revision: engine.store().work_revision().await.map_err(|error| ToolError::Execution(error.code().into()))?, writer_epoch };
                let baseline = RouterSnapshot { policy_version: draft.policy_version.clone(), work_graph_revision: draft.base_work_graph_revision, writer_epoch };
                let enrolled_projects = self
                    .coordination
                    .as_ref()
                    .unwrap()
                    .projects()
                    .projects()
                    .into_iter()
                    .filter(|project| {
                        project.enrollment == crate::coordination::model::ProjectEnrollment::Enrolled
                    })
                    .map(|project| project.project_id)
                    .collect::<Vec<_>>();
                let snapshot = EvalSnapshot { source_trigger_id: trigger.clone(), thread_id: self.conversation_id.clone(), actor: ActorKind::User, trust: Trust::AuthenticatedUser,
                    project_scope: enrolled_projects,
                    action_scope: vec![crate::coordination::work::ActionScope::Read, crate::coordination::work::ActionScope::Edit, crate::coordination::work::ActionScope::Dispatch, crate::coordination::work::ActionScope::Configure], baseline };
                validate_eval_result(&snapshot, EvalSuggestion { kind: DecisionKind::Accept, reason_code: "user_plan_proposal".into(), plan: Some(draft.clone()), work_refs: vec![] }, &current)
                    .map_err(|error| ToolError::Execution(error.code().into()))?;
                let proposal_hash = crate::coordination::capabilities::stable_hash(&(trigger, &draft));
                let source_event = crate::coordination::source::ConsumeEventCommand {
                    source_id: format!("planner-result:{}", self.conversation_id),
                    source_event_id: proposal_hash.clone(), cursor_sequence: None,
                    thread_ids: vec![self.conversation_id.clone()],
                    actor: crate::coordination::source::Actor { kind: ActorKind::User, id: Some("local_user".into()) },
                    trust: Trust::AuthenticatedUser,
                    payload_ref: format!("planner-result:{trigger}:{proposal_hash}"),
                    observed_at: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
                    disposition: crate::coordination::source::Disposition::Evaluated,
                    decision: crate::coordination::source::DecisionInput { kind: DecisionKind::Accept, reason_code: "user_plan_proposal".into(), policy_version: current.policy_version, work_refs: draft.nodes.iter().map(|node| node.work_item_id.clone()).collect() }, outbox: vec![],
                };
                let plan = engine.store().save_plan_proposal(draft, writer_epoch, source_event).await.map_err(|error| ToolError::Execution(error.code().into()))?;
                Ok(json!({ "plan_id": plan.plan_id, "revision": plan.revision, "plan_hash": plan.plan_hash, "state": "requires_local_approval" }))
            }
            "propose_adopt" => {
                if self.source_trigger_id.is_none() { return Err(ToolError::Execution("eval_denied".into())); }
                let id = args.item_id.as_deref().filter(|id| crate::coordination::plan::valid_id(id))
                    .ok_or_else(|| ToolError::InvalidArgs("work_item_required".into()))?;
                if engine.work_item(id).await.map_err(|error| ToolError::Execution(error.code().into()))?.is_none() { return Err(ToolError::TargetNotFound("unknown_work_item".into())); }
                Ok(json!({ "work_item_id": id, "state": "requires_local_approval", "action": "propose_adopt" }))
            }
            "report" => {
                let id = args.item_id.as_deref().ok_or_else(|| ToolError::InvalidArgs("work_item_required".into()))?;
                let trigger=self.source_trigger_id.clone().ok_or_else(||ToolError::Execution("eval_denied".into()))?;
                use crate::coordination::work::ReportKind;
                let kind=match args.verdict.as_deref(){Some("in_progress")=>ReportKind::Progress,Some("completed")=>ReportKind::Ready,Some("failed")=>ReportKind::Failed,Some("uncertain")=>ReportKind::Blocked,Some("unrelated")=>ReportKind::Dropped,_=>return Err(ToolError::InvalidArgs("report_verdict".into()))};
                let stored=engine.record_inferred_work_report(id.into(),self.conversation_id.clone(),trigger,kind,args.verdict_summary.unwrap_or_default()).await.map_err(|error|ToolError::Execution(error.code().into()))?;
                // 耐久报告仍是Inferred建议，不完成任务、不释放占用、不替代真实进展证据。
                Ok(json!({ "work_item_id": id, "source": "inferred", "state": "evidence_suggestion", "report_id":stored.report_id,"duplicate":stored.duplicate,"summary":stored.report.summary }))
            }
            _ => return Err(ToolError::Execution("legacy_write_denied".into())),
        }.map_err(|_: serde_json::Error| ToolError::Execution("coordination_projection_failed".into()))?;
        // 结构化身份/hash 来自本机权威；自由摘要已在各字段出口 Strict scrub。
        let output = result.to_string();
        Ok(ToolResult {
            output,
            metadata: Some(json!({ "coordination": true, "mutation_requested": false })),
        })
    }

    fn list_result(&self, locale: Locale) -> ToolResult {
        // 空队列也是合法答案 —— 如实回答「没有」,而不是编造(task_list
        // 同款语义)。
        if self.queue.is_empty() {
            return ToolResult {
                output: if locale.is_zh() {
                    "(任务队列为空)".to_string()
                } else {
                    "(task queue is empty)".to_string()
                },
                metadata: Some(json!({ "count": 0 })),
            };
        }
        let zh = locale.is_zh();
        let lines: Vec<String> = self
            .queue
            .iter()
            .filter(|item| self.queue_item_ids.is_empty() || self.queue_item_ids.contains(&item.id))
            .map(|q| {
                let pane = q
                    .target_pane_id
                    .as_deref()
                    .map(|p| format!("(pane {p})"))
                    .unwrap_or_default();
                // 2026-09-21 重设计:前置有值才追加显示;fail_reason 只对
                // failed 条目展示(供 agent 向用户说明失败原因)。
                let mut extra: Vec<String> = Vec::new();
                if let Some(p) = q.precondition.as_deref() {
                    extra.push(format!("pre:{p}"));
                }
                if q.state == QueueItemState::Failed {
                    if let Some(r) = q.fail_reason.as_deref() {
                        if zh {
                            extra.push(format!("失败原因:{r}"));
                        } else {
                            extra.push(format!("fail reason: {r}"));
                        }
                    }
                    if let Some(c) = q.fail_cause.as_deref() {
                        if zh {
                            extra.push(format!("失败类型:{c}"));
                        } else {
                            extra.push(format!("fail cause: {c}"));
                        }
                    }
                    // 2026-09-25 reflect:归因回写随 list 展示,供 agent
                    // 在下回合看到验收失败的归因与建议。
                    if let Some(r) = &q.reflection {
                        if zh {
                            extra.push(format!("归因:{} {}", r.cause, r.suggestion));
                        } else {
                            extra.push(format!("attribution: {} {}", r.cause, r.suggestion));
                        }
                    }
                }
                format!(
                    "#{} [{}] {} → {}{} [id: {}]{}",
                    q.seq,
                    q.state.as_str(),
                    q.title,
                    q.target_agent_id,
                    pane,
                    self.queue_item_ids
                        .iter()
                        .position(|id| id == &q.id)
                        .map(|index| format!("task_ref_{}", index + 1))
                        .unwrap_or_else(|| q.id.clone()),
                    if extra.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", extra.join(" "))
                    },
                )
            })
            .collect();
        ToolResult {
            output: lines.join("\n"),
            metadata: Some(json!({ "count": lines.len() })),
        }
    }

    /// create:必填校验 + target_agent_id 白名单后 emit 事件,返回受理
    /// 标记(已提交,等待前端校验执行)—— 落库在前端 queueMutations。
    fn create(&self, args: &TaskQueueArgs, locale: Locale) -> Result<ToolResult, ToolError> {
        for (name, v) in [
            ("title", &args.title),
            ("brief", &args.brief),
            ("target_agent_id", &args.target_agent_id),
        ] {
            match v {
                Some(s) if !s.trim().is_empty() => {}
                _ => {
                    return Err(ToolError::InvalidArgs(if locale.is_zh() {
                        format!("task_queue: create 需要非空 {name}")
                    } else {
                        format!("task_queue: create requires a non-empty {name}")
                    }))
                }
            }
        }
        let target = args.target_agent_id.clone().unwrap();
        if !is_known_collaborative_agent(&target) {
            return Err(ToolError::InvalidArgs(if locale.is_zh() {
                format!(
                    "task_queue: 未知 target_agent_id {target:?}(只接受内置协作 agent:claude-code / kimi-code / opencode / codex)"
                )
            } else {
                format!(
                    "task_queue: unknown target_agent_id {target:?} (only built-in collaborative agents are accepted: claude-code / kimi-code / opencode / codex)"
                )
            }));
        }
        let explicit_target_dev =
            super::validate_optional_device_id(args.target_device_id.as_deref())?;
        let explicit_watch_dev =
            super::validate_optional_device_id(args.watch_device_id.as_deref())?;
        if explicit_watch_dev.is_some()
            && args
                .watch_pane_id
                .as_deref()
                .is_none_or(|p| p.trim().is_empty())
        {
            return Err(ToolError::InvalidArgs(if locale.is_zh() {
                "task_queue: 传 watch_device_id 时必须同时提供非空 watch_pane_id".into()
            } else {
                "task_queue: watch_device_id requires a non-empty watch_pane_id".into()
            }));
        }
        let normalized_target = normalize_pane_ref(
            args.target_pane_id.as_deref(),
            explicit_target_dev.as_deref(),
            "target_pane_id",
            "target_device_id",
            locale,
        )?;
        let normalized_watch = normalize_pane_ref(
            args.watch_pane_id.as_deref(),
            explicit_watch_dev.as_deref(),
            "watch_pane_id",
            "watch_device_id",
            locale,
        )?;

        let (
            resolved_target_pane_id,
            resolved_target_device_id,
            resolved_watch_pane_id,
            resolved_watch_device_id,
        ) = if self.is_runtime_wired() {
            let (out_target_pane, out_target_device) = match normalized_target {
                Some(target_ref) => self.resolve_runtime_pane_ref(
                    target_ref,
                    explicit_target_dev.is_some(),
                    Some(&target),
                    "target_pane_id",
                    "target_device_id",
                    locale,
                )?,
                None => match explicit_target_dev {
                    Some(dev) => {
                        let self_device_id = self.self_device_id();
                        if is_explicit_local_device(&dev, self_device_id.as_deref()) {
                            (None, Some("local".to_string()))
                        } else {
                            let has_remote_match = self
                                    .remote_bridge
                                    .as_deref()
                                    .is_some_and(|bridge| {
                                        bridge.list_agents(Some(&dev)).into_iter().any(|entry| {
                                            entry.device_id == dev
                                                && entry.agent_id == target
                                                && entry.state
                                                    != crate::agents::state_registry::AgentRunState::Exited
                                                && entry.access_mode
                                                    != crate::remote::peer_protocol::PeerAccessMode::Off
                                                && entry.agent_id
                                                    != crate::agents::catalog::ANTIGRAVITY_CLI_ID
                                        })
                                    });
                            if !has_remote_match {
                                return Err(ToolError::TargetNotFound(if locale.is_zh() {
                                    format!(
                                            "task_queue: 设备 {dev:?} 上未找到可用的在线 {target:?} 实例"
                                        )
                                } else {
                                    format!(
                                            "task_queue: no authorized live {target:?} instance on device {dev:?}"
                                        )
                                }));
                            }
                            (None, Some(dev))
                        }
                    }
                    None => (None, None),
                },
            };
            let (out_watch_pane, out_watch_device) = match normalized_watch {
                Some(watch_ref) => self.resolve_runtime_pane_ref(
                    watch_ref,
                    explicit_watch_dev.is_some(),
                    None,
                    "watch_pane_id",
                    "watch_device_id",
                    locale,
                )?,
                None => (None, None),
            };
            (
                out_target_pane,
                out_target_device,
                out_watch_pane,
                out_watch_device,
            )
        } else {
            (
                normalized_target.as_ref().map(|r| r.pane_id.clone()),
                normalized_target
                    .as_ref()
                    .and_then(|r| r.device_id.clone())
                    .or(explicit_target_dev),
                normalized_watch.as_ref().map(|r| r.pane_id.clone()),
                normalized_watch
                    .as_ref()
                    .and_then(|r| r.device_id.clone())
                    .or(explicit_watch_dev),
            )
        };

        self.sink.emit(LlmEvent::QueueMutationRequested {
            mutation_id: format!("qm_{}", uuid::Uuid::new_v4().simple()),
            conversation_id: self.conversation_id.clone(),
            action: "create".to_string(),
            item_id: None,
            title: args.title.clone(),
            brief: args.brief.clone(),
            target_agent_id: args.target_agent_id.clone(),
            target_pane_id: resolved_target_pane_id,
            target_device_id: resolved_target_device_id,
            // source_pane_id 不由工具推断(模型不知道当前绑定 pane),
            // None 不上 wire,前端回退当前绑定 pane。
            source_pane_id: None,
            context: args.context.clone(),
            precondition: args.precondition.clone(),
            watch_pane_id: resolved_watch_pane_id,
            watch_device_id: resolved_watch_device_id,
            state: None,
            verdict: None,
            verdict_summary: None,
            evidence: None,
            cause: None,
            suggestion: None,
        });
        Ok(ToolResult {
            output: acceptance_marker("create", locale),
            metadata: Some(json!({ "mutation_requested": true, "action": "create" })),
        })
    }

    /// dispatch(2026-09-21 重设计:独立 action,不再是 report
    /// phase="dispatch"):请求前端派发 pending 条目。条目状态 / 派发闸
    /// 校验在前端 queueMutations(与引擎 peekDispatchBlockReason 同一份
    /// 判定),本侧只验 item_id 非空。
    fn dispatch(&self, args: &TaskQueueArgs, locale: Locale) -> Result<ToolResult, ToolError> {
        let item_id = require_item_id(args, "dispatch", locale)?;
        self.sink.emit(LlmEvent::QueueMutationRequested {
            mutation_id: format!("qm_{}", uuid::Uuid::new_v4().simple()),
            conversation_id: self.conversation_id.clone(),
            action: "dispatch".to_string(),
            item_id: Some(item_id),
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
        });
        Ok(ToolResult {
            output: acceptance_marker("dispatch", locale),
            metadata: Some(json!({ "mutation_requested": true, "action": "dispatch" })),
        })
    }

    /// report(2026-09-21 重设计:只保留验收回报):verdict 决定结果,
    /// state 只校验不使用。2026-10-10 感知底座(spec §4.3):verdict
    /// 收敛为五值(completed|in_progress|failed|uncertain|unrelated),
    /// 受理闸按条目状态路由,在前端引擎 notifyPerceiveVerdict;可选
    /// evidence 随事件上 wire 供前端留痕。
    fn report(&self, args: &TaskQueueArgs, locale: Locale) -> Result<ToolResult, ToolError> {
        let item_id = self.resolve_item_id(require_item_id(args, "report", locale)?)?;
        // verdict 白名单与前端 queueMutations 逐字对齐;缺 / 未知一律
        // Err(协议错误,事件绝不能发出)。2026-10-10 感知底座(spec §4.3):
        // 六值(pass|fail|inconclusive|done|doing|unrelated)收敛为五值
        // (completed|in_progress|failed|uncertain|unrelated)—— 受理闸按
        // 条目状态路由,在前端引擎 notifyPerceiveVerdict。
        match args.verdict.as_deref() {
            Some("completed") | Some("in_progress") | Some("failed") | Some("uncertain")
            | Some("unrelated") => {}
            other => {
                return Err(ToolError::InvalidArgs(if locale.is_zh() {
                    format!(
                        "task_queue: report 需要 verdict(completed|in_progress|failed|uncertain|unrelated),收到 {other:?}"
                    )
                } else {
                    format!(
                        "task_queue: report requires verdict (completed|in_progress|failed|uncertain|unrelated), got {other:?}"
                    )
                }))
            }
        }
        // state 只校验不使用:白名单三态,未知值 fail-closed。
        if let Some(s) = args.state.as_deref() {
            match s {
                "pending" | "running" | "failed" => {}
                other => {
                    return Err(ToolError::InvalidArgs(if locale.is_zh() {
                        format!(
                            "task_queue: report 的 state 只接受 pending|running|failed,收到 {other:?}"
                        )
                    } else {
                        format!(
                            "task_queue: report's state only accepts pending|running|failed, got {other:?}"
                        )
                    }))
                }
            }
        }
        self.sink.emit(LlmEvent::QueueMutationRequested {
            mutation_id: format!("qm_{}", uuid::Uuid::new_v4().simple()),
            conversation_id: self.conversation_id.clone(),
            action: "report".to_string(),
            item_id: Some(item_id),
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
            state: args.state.clone(),
            verdict: args.verdict.clone(),
            verdict_summary: args.verdict_summary.clone(),
            evidence: args.evidence.clone(),
            cause: None,
            suggestion: None,
        });
        Ok(ToolResult {
            output: acceptance_marker("report", locale),
            metadata: Some(json!({ "mutation_requested": true, "action": "report" })),
        })
    }

    /// reflect(2026-09-25 commander spec §6):验收失败后的归因回写。
    /// 落库与自动重试判定都在前端(引擎 notifyReflection),本侧只验参数。
    fn reflect(&self, args: &TaskQueueArgs, locale: Locale) -> Result<ToolResult, ToolError> {
        let item_id = self.resolve_item_id(require_item_id(args, "reflect", locale)?)?;
        let cause = match args.cause.as_deref() {
            Some(c) if REFLECT_CAUSES.contains(&c) => c.to_string(),
            other => {
                return Err(ToolError::InvalidArgs(if locale.is_zh() {
                    format!(
                        "task_queue: reflect 需要 cause(task_unclear|dispatch_issue|agent_blocked|env_issue),收到 {other:?}"
                    )
                } else {
                    format!(
                        "task_queue: reflect requires cause (task_unclear|dispatch_issue|agent_blocked|env_issue), got {other:?}"
                    )
                }))
            }
        };
        let suggestion = match &args.suggestion {
            Some(s) if !s.trim().is_empty() => s.clone(),
            _ => {
                return Err(ToolError::InvalidArgs(if locale.is_zh() {
                    "task_queue: reflect 需要非空 suggestion".into()
                } else {
                    "task_queue: reflect requires a non-empty suggestion".into()
                }))
            }
        };
        self.sink.emit(LlmEvent::QueueMutationRequested {
            mutation_id: format!("qm_{}", uuid::Uuid::new_v4().simple()),
            conversation_id: self.conversation_id.clone(),
            action: "reflect".to_string(),
            item_id: Some(item_id),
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
            cause: Some(cause),
            suggestion: Some(suggestion),
        });
        Ok(ToolResult {
            output: acceptance_marker("reflect", locale),
            metadata: Some(json!({ "mutation_requested": true, "action": "reflect" })),
        })
    }
}

#[async_trait]
impl Tool for TaskQueueTool {
    fn name(&self) -> &str {
        "task_queue"
    }

    fn isolated_host_call_allowed(&self, args: Option<&Value>) -> bool {
        if self.queue_item_ids.is_empty()
            || validate_queue_item_ids(true, &self.queue_item_ids, &self.queue).is_err()
        {
            return false;
        }
        let Some(a) = args else {
            return self
                .queue_item_ids
                .iter()
                .any(|id| self.is_local_host_item(id));
        };
        if !matches!(
            a.get("action").and_then(Value::as_str),
            Some("report" | "reflect")
        ) {
            return false;
        }
        let Some(raw) = a.get("item_id").and_then(Value::as_str) else {
            return false;
        };
        self.resolve_item_id(raw.to_owned())
            .is_ok_and(|id| self.is_local_host_item(&id))
    }

    fn description(&self, locale: Locale) -> Cow<'_, str> {
        if self.coordination.is_some() {
            return Cow::Borrowed(if locale.is_zh() {
                "先 list 查询调度权威。legacy 支持 create/dispatch/report/reflect。coordination 的本机工作项支持 list/propose_plan/propose_adopt/report。propose_plan 提交 typed plan 建议，不执行，必须用户在计划卡批准。plan 使用 list 的 work_revision / policy_version，节点提供 project_id、work_item_id、goal_summary、acceptance_criteria(kind/summary)、target、required_capabilities、declared_write_scope、required_resources、action_scope、target_reason。dependencies 结构化引用上下游，不用自然语言前置。哈希由系统计算，source_trigger_id 由壳层注入。本机工作项的 report 是 inferred 证据建议。远端 Todo 感知或归因回合使用分配的 task_ref_N 调用 report 或 reflect，由 TodoDock 校验处理。"
            } else {
                "Call list to read scheduling authority. Legacy supports create/dispatch/report/reflect. Coordination supports list/propose_plan/propose_adopt/report for local work items. propose_plan saves a typed suggestion for user approval on its exact plan card. Use list work_revision/policy_version. Nodes require project_id, work_item_id, goal_summary, acceptance_criteria(kind/summary), target, required_capabilities, declared_write_scope, required_resources, action_scope, target_reason. Dependencies name upstream/downstream nodes. Hashes are derived and source_trigger_id is injected. Reports on local work items record inferred evidence suggestions. For a remote Todo perception or reflection turn, use its assigned task_ref_N with report or reflect. TodoDock validates the result."
            });
        }
        // zh 与本地化前逐字节一致(英文原文 + 中文注释 gloss);en 为纯英文
        // 译文(去掉 gloss,验收 / 观察 译出)。
        Cow::Borrowed(if locale.is_zh() {
            "Manage the agent task queue (任务队列/Todo:把工作交接给另一个 agent,忙时排队,完成后验收). \
             Actions: `list`; `create` (required: title, brief, target_agent_id — must be a known agent; \
             optional: target_pane_id, target_device_id (目标设备 device_id;跨设备同名 pane 消歧或指定远端设备时使用), precondition, watch_pane_id, watch_device_id (观察设备 device_id;跨设备同名 watch_pane_id 消歧时使用), context); \
             `dispatch` (request dispatch of a pending item — required: item_id); \
             `report` (perception result(感知结论)— required: item_id, verdict: completed|in_progress|failed|uncertain|unrelated, optional: evidence (证据来源引用, ≤500 字符); \
             optional: state (pending|running|failed, validated only — verdict decides), verdict_summary); \
             `reflect` (attribute a failed verification — required: item_id, cause: task_unclear|dispatch_issue|agent_blocked|env_issue, \
             suggestion (non-empty)). \
             create/dispatch/report/reflect return an acceptance marker; the snapshot is taken at turn start, \
             so do NOT list to confirm in the same turn."
        } else {
            "Manage the agent task queue (hand work off to another agent, queue it while the target is busy, verify on completion). \
             Actions: `list`; `create` (required: title, brief, target_agent_id — must be a known agent; \
             optional: target_pane_id, target_device_id (optional target device_id to disambiguate matching pane_id or target a device), precondition, watch_pane_id, watch_device_id (optional watch device_id to disambiguate matching watch_pane_id), context); \
             `dispatch` (request dispatch of a pending item — required: item_id); \
             `report` (verify/observe result — required: item_id, verdict: completed|in_progress|failed|uncertain|unrelated (perception verdict), optional: evidence (evidence reference, ≤500 chars); \
             optional: state (pending|running|failed, validated only — verdict decides), verdict_summary); \
             `reflect` (attribute a failed verification — required: item_id, cause: task_unclear|dispatch_issue|agent_blocked|env_issue, \
             suggestion (non-empty)). \
             create/dispatch/report/reflect return an acceptance marker; the snapshot is taken at turn start, \
             so do NOT list to confirm in the same turn."
        })
    }

    fn parameters_schema(&self, _locale: Locale) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "create", "dispatch", "report", "reflect", "propose_plan", "propose_adopt"] },
                "plan": { "type": "object", "description": "PlanDraft: plan_id(null for new), expected_revision(null for new), source_trigger_id(injected), base_work_graph_revision, policy_version, nodes, dependencies. Node fields follow description. Dependency: dependency_id, plan_revision, upstream_work_item_id, downstream_work_item_id, acceptance_criteria_hash(derived), artifact_selector(null or kind/logical_name), resolution_policy=first_valid_only." },
                "title": { "type": "string" },
                "brief": { "type": "string" },
                "target_agent_id": { "type": "string" },
                "target_pane_id": { "type": "string" },
                "target_device_id": { "type": "string" },
                "precondition": { "type": "string" },
                "watch_pane_id": { "type": "string" },
                "watch_device_id": { "type": "string" },
                "context": { "type": "string" },
                "item_id": { "type": "string" },
                "state": { "type": "string", "enum": ["pending", "running", "failed"] },
                "verdict": { "type": "string", "enum": ["completed", "in_progress", "failed", "uncertain", "unrelated"] },
                "verdict_summary": { "type": "string" },
                "evidence": { "type": "string" },
                "cause": { "type": "string", "enum": ["task_unclear", "dispatch_issue", "agent_blocked", "env_issue"] },
                "suggestion": { "type": "string" }
            },
            "required": ["action"]
        })
    }

    async fn execute(
        &self,
        args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        if let Some(engine) = &self.coordination {
            let authority = engine
                .scheduling_authority()
                .await
                .map_err(|error| ToolError::Execution(error.code().into()))?;
            if authority.authority != SchedulingAuthority::Legacy || authority.tombstone {
                if authority.authority == SchedulingAuthority::Migrating {
                    return Err(ToolError::Execution("task_scheduling_migrating".into()));
                }
                return self
                    .execute_coordination(args, engine, authority, locale)
                    .await;
            }
        }
        validate_queue_item_ids(true, &self.queue_item_ids, &self.queue)?;
        let args: TaskQueueArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        match args.action.as_str() {
            "list" => Ok(self.list_result(locale)),
            action @ ("create" | "dispatch" | "report" | "reflect" | "propose_plan"
            | "propose_adopt")
                if super::is_read_only_mutations_blocked() =>
            {
                Err(super::read_only_mutation_denied(
                    "task_queue",
                    action,
                    locale,
                ))
            }
            "create" => self.create(&args, locale),
            "dispatch" => self.dispatch(&args, locale),
            "report" => self.report(&args, locale),
            "reflect" => self.reflect(&args, locale),
            other => Err(ToolError::InvalidArgs(format!("unknown action: {other}"))),
        }
    }
}

// ─── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::tool_registry::dummy_abort_rx;
    use serde_json::json;
    use std::sync::Mutex;

    /// 测试录制 sink:与 agent_events::RecordingSink 同构,但带 brief
    /// 约定的 `events()` / `event_count()` 断言入口。
    #[derive(Default)]
    struct QueueRecordingSink {
        recorded: Mutex<Vec<LlmEvent>>,
    }

    impl QueueRecordingSink {
        fn events(&self) -> Vec<LlmEvent> {
            self.recorded.lock().unwrap().clone()
        }
        fn event_count(&self) -> usize {
            self.recorded.lock().unwrap().len()
        }
    }

    impl LlmEventSink for QueueRecordingSink {
        fn emit(&self, event: LlmEvent) {
            self.recorded.lock().unwrap().push(event);
        }
    }

    fn tool_with_queue(queue: Vec<QueueItem>) -> (TaskQueueTool, Arc<QueueRecordingSink>) {
        let sink = Arc::new(QueueRecordingSink::default());
        let tool = TaskQueueTool {
            queue,
            queue_item_ids: vec![],
            sink: sink.clone(),
            conversation_id: "conv-test".to_string(),
            coordination: None,
            source_trigger_id: None,
            local_tabs: None,
            state_registry: None,
            remote_bridge: None,
            strict_scrub: false,
        };
        (tool, sink)
    }

    #[tokio::test]
    async fn perception_references_resolve_in_captured_order_and_never_echo_raw_ids() {
        let sensitive = "0733ef50-8261-4723-8829-22c3f8321637";
        let mut first = item(QueueItemState::Running);
        first.id = sensitive.into();
        let mut second = item(QueueItemState::Running);
        second.id = "q_second".into();
        let (mut tool, sink) = tool_with_queue(vec![first, second]);
        tool.queue_item_ids = vec!["q_second".into(), sensitive.into()];
        let output = tool
            .execute(
                json!({"action":"report", "item_id":"task_ref_2", "verdict":"uncertain"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(!output.output.contains(sensitive));
        assert!(
            matches!(&sink.events()[0], LlmEvent::QueueMutationRequested {item_id:Some(id), ..} if id == sensitive)
        );
        let list = tool
            .execute(json!({"action":"list"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(list.output.contains("[id: task_ref_2]"));
        assert!(list.output.contains("[id: task_ref_1]"));
        assert!(!list.output.contains(sensitive));
        assert!(!list.output.contains("q_second"));
    }

    #[tokio::test]
    async fn invalid_perception_reference_context_never_emits_a_mutation() {
        let mut first = item(QueueItemState::Running);
        first.id = "q_first".into();
        let mut collision = item(QueueItemState::Running);
        collision.id = "task_ref_1".into();
        for (queue, ids, reference) in [
            (
                vec![first.clone()],
                vec!["q_first", "q_first"],
                "task_ref_1",
            ),
            (vec![first.clone()], vec!["q_missing"], "task_ref_1"),
            (
                vec![first.clone(), collision],
                vec!["q_first"],
                "task_ref_1",
            ),
            (vec![first.clone()], vec!["q_first"], "task_ref_0"),
            (vec![first.clone()], vec!["q_first"], "task_ref_01"),
            (vec![first.clone()], vec!["q_first"], "task_ref_2"),
            (
                vec![first.clone()],
                vec!["q_first"],
                "task_ref_18446744073709551616",
            ),
            (vec![first.clone()], vec!["q_first"], "q_other_round"),
        ] {
            let (mut tool, sink) = tool_with_queue(queue);
            tool.queue_item_ids = ids.into_iter().map(str::to_owned).collect();
            assert!(
                tool.execute(
                    json!({"action":"report", "item_id":reference, "verdict":"completed"}),
                    dummy_abort_rx(),
                    Locale::En
                )
                .await
                .is_err(),
                "reference {reference}"
            );
            assert_eq!(sink.event_count(), 0);
        }
    }

    #[test]
    fn queue_item_context_requires_host_unique_snapshot_members_and_no_id_collision() {
        let queue = vec![item(QueueItemState::Running)];
        let ids = vec![queue[0].id.clone()];
        assert!(validate_queue_item_ids(true, &ids, &queue).is_ok());
        assert!(validate_queue_item_ids(false, &ids, &queue).is_err());
        assert!(validate_queue_item_ids(false, &[], &queue).is_ok());
        assert!(
            validate_queue_item_ids(true, &ids, &[queue[0].clone(), queue[0].clone()]).is_err()
        );
    }

    #[tokio::test]
    async fn ordinary_real_ids_including_reference_shaped_ids_remain_unchanged() {
        for id in ["0733ef50-8261-4723-8829-22c3f8321637", "task_ref_1"] {
            let mut original = item(QueueItemState::Running);
            original.id = id.into();
            let (tool, sink) = tool_with_queue(vec![original]);
            tool.execute(
                json!({"action":"report","item_id":id,"verdict":"uncertain"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
            assert!(
                matches!(&sink.events()[0], LlmEvent::QueueMutationRequested { item_id: Some(actual), .. } if actual == id)
            );
        }
    }

    #[tokio::test]
    async fn reflect_references_and_stale_report_references_stay_in_their_original_snapshot() {
        let mut original = item(QueueItemState::Failed);
        original.id = "0733ef50-8261-4723-8829-22c3f8321637".into();
        let (mut old, old_sink) = tool_with_queue(vec![original.clone()]);
        old.queue_item_ids = vec![original.id.clone()];
        let mut current_item = original.clone();
        current_item.id = "q_new_round".into();
        let (mut current, current_sink) = tool_with_queue(vec![current_item.clone()]);
        current.queue_item_ids = vec![current_item.id.clone()];
        old.execute(json!({"action":"reflect","item_id":"task_ref_1","cause":"env_issue","suggestion":"retry when ready"}), dummy_abort_rx(), Locale::En).await.unwrap();
        assert!(
            matches!(&old_sink.events()[0], LlmEvent::QueueMutationRequested {item_id:Some(id),action,..} if id == &original.id && action == "reflect")
        );
        assert!(current
            .execute(
                json!({"action":"report","item_id":original.id,"verdict":"completed"}),
                dummy_abort_rx(),
                Locale::En
            )
            .await
            .is_err());
        assert_eq!(current_sink.event_count(), 0);
        current
            .execute(
                json!({"action":"report","item_id":"task_ref_1","verdict":"uncertain"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            matches!(&current_sink.events()[0], LlmEvent::QueueMutationRequested {item_id:Some(id),..} if id == &current_item.id)
        );
        let (plain, plain_sink) = tool_with_queue(vec![current_item]);
        assert!(plain
            .execute(
                json!({"action":"report","item_id":"task_ref_1","verdict":"completed"}),
                dummy_abort_rx(),
                Locale::En
            )
            .await
            .is_err());
        assert_eq!(plain_sink.event_count(), 0);
    }

    #[tokio::test]
    async fn legacy_task_queue_mutations_cannot_bypass_coordination() {
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .unwrap();
        engine.recover().await.unwrap();
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        let (mut tool, sink) = tool_with_queue(vec![]);
        tool.coordination = Some(engine.clone());
        let denied = tool.execute(json!({"action":"create", "title":"do work", "brief":"body", "target_agent_id":"claude-code"}), dummy_abort_rx(), Locale::En).await;
        assert!(denied.is_err());
        engine.cutover_complete(1).await.unwrap();
        for action in ["create", "dispatch", "reflect"] {
            assert!(tool
                .execute(
                    json!({"action":action,"item_id":"q_1"}),
                    dummy_abort_rx(),
                    Locale::En
                )
                .await
                .is_err());
        }
        let output = tool
            .execute(json!({"action":"list"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(output.output.contains("coordination"));
        assert!(output.output.contains("policy_version"));
        assert_eq!(sink.event_count(), 0);
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn coordination_remote_todo_report_reaches_the_captured_queue_item() {
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .unwrap();
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();

        let mut remote = item(QueueItemState::Running);
        remote.id = "q_remote".into();
        remote.target_pane_id = Some("remote:device-b:pane-1".into());
        let (mut tool, sink) = tool_with_queue(vec![remote]);
        tool.coordination = Some(engine);
        // 与远程 Todo 的 perceive host 回合同形：仅有本轮条目映射，没有用户 Trigger。
        tool.queue_item_ids = vec!["q_remote".into()];

        let result = tool
            .execute(
                json!({"action":"report", "item_id":"task_ref_1", "verdict":"completed"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await;
        assert!(
            result.is_ok(),
            "remote report must reach TodoDock: {result:?}"
        );
        tool.queue[0].state = QueueItemState::Failed;
        tool.execute(
            json!({"action":"reflect", "item_id":"task_ref_1", "cause":"task_unclear", "suggestion":"Check acceptance criteria"}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();
        actor.shutdown().await.unwrap();
        assert!(matches!(
            sink.events().as_slice(),
            [
                LlmEvent::QueueMutationRequested {
                    action: report, item_id: Some(reported), verdict: Some(verdict), ..
                },
                LlmEvent::QueueMutationRequested {
                    action: reflect, item_id: Some(reflected), cause: Some(cause), ..
                }
            ] if report == "report" && reported == "q_remote" && verdict == "completed"
                && reflect == "reflect" && reflected == "q_remote" && cause == "task_unclear"
        ));
    }

    #[tokio::test]
    async fn coordination_remote_todo_routes_only_captured_remote_items() {
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .unwrap();
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();

        let mut queue: Vec<_> = [
            ("q_local", "pane-1", None),
            ("q_self", "remote:device-a:pane-1", None),
            ("q_malformed", "remote:device-b:pane:1", Some("device-b")),
            ("q_mismatch", "remote:device-c:pane-1", Some("device-b")),
            ("q_uncaptured", "remote:device-b:pane-2", None),
        ]
        .into_iter()
        .map(|(id, pane_id, device_id)| QueueItem {
            id: id.to_owned(),
            target_pane_id: Some(pane_id.to_owned()),
            target_device_id: device_id.map(str::to_owned),
            ..item(QueueItemState::Running)
        })
        .collect();
        // 此 pending 条目靠 watch pane 被桌面纳入感知回合，尚未派发取得 target pane。
        queue.push(
            serde_json::from_value(json!({
                "id": "q_remote", "seq": 1, "title": "Remote task", "brief": "b",
                "state": "pending", "target_agent_id": "kimi-code", "target_device_id": "device-b"
            }))
            .unwrap(),
        );
        let (mut tool, sink) = tool_with_queue(queue);
        tool.coordination = Some(engine.clone());
        tool.queue_item_ids = ["q_remote", "q_local", "q_self", "q_malformed", "q_mismatch"]
            .map(str::to_owned)
            .to_vec();
        let report = |id: &str| {
            json!({
                "action": "report", "item_id": id, "verdict": "completed",
                "target_device_id": "device-b", "target_pane_id": "remote:device-b:pane-1"
            })
        };
        let migrating = tool
            .execute(report("task_ref_1"), dummy_abort_rx(), Locale::En)
            .await;
        assert!(matches!(
            migrating,
            Err(ToolError::Execution(code)) if code == "task_scheduling_migrating"
        ));
        engine.cutover_complete(1).await.unwrap();

        for id in [
            "task_ref_2",
            "task_ref_3",
            "task_ref_4",
            "task_ref_5",
            "q_uncaptured",
        ] {
            assert!(
                tool.execute(report(id), dummy_abort_rx(), Locale::En)
                    .await
                    .is_err(),
                "model arguments cannot authorize {id}"
            );
        }
        assert_eq!(sink.event_count(), 0);
        tool.execute(report("task_ref_1"), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(tool
            .execute(
                json!({"action":"dispatch", "item_id":"q_remote"}),
                dummy_abort_rx(),
                Locale::En
            )
            .await
            .is_err());
        tool.queue_item_ids.clear();
        assert!(tool
            .execute(report("q_remote"), dummy_abort_rx(), Locale::En)
            .await
            .is_err());
        assert!(matches!(
            sink.events().as_slice(),
            [LlmEvent::QueueMutationRequested {
                action, item_id: Some(id), ..
            }] if action == "report" && id == "q_remote"
        ));
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn propose_adopt_accepts_generated_list_id_and_rejects_secret_shaped_id() {
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .unwrap();
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();
        engine
            .store()
            .sync_observed_busy(vec![crate::coordination::observed::ObservedBusyFact {
                captured_at: Some(std::time::Instant::now()),
                frame_fingerprint: None,
                history_token: None,
                instance: crate::coordination::model::AgentInstanceKey {
                    device_id: "device-a".into(),
                    pane_id: "pane-1".into(),
                    agent_id: "claude-code".into(),
                    generation: "42:1".into(),
                    native_session_id: None,
                },
                project_id: None,
                canonical_root: None,
                observed_at: chrono::Utc::now(),
            }])
            .await
            .unwrap();
        let (mut tool, sink) = tool_with_queue(vec![]);
        tool.coordination = Some(engine.clone());
        tool.source_trigger_id = Some("trg_user".into());
        let list = tool
            .execute(json!({"action":"list"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        let list: serde_json::Value = serde_json::from_str(&list.output).unwrap();
        let id = list["items"][0]["work_item_id"].as_str().unwrap();
        assert!(id.starts_with("work_") && id.len() == 37);
        let proposal = tool
            .execute(
                json!({"action":"propose_adopt","item_id":id}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&proposal.output).unwrap()["work_item_id"],
            id
        );
        let denied = tool
            .execute(
                json!({"action":"propose_adopt","item_id":"sk-a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(matches!(denied,ToolError::InvalidArgs(code) if code=="work_item_required"));
        assert_eq!(sink.event_count(), 0);
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn host_turn_without_user_trigger_cannot_propose_plan() {
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .unwrap();
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();
        let (mut tool, sink) = tool_with_queue(vec![]);
        tool.coordination = Some(engine.clone());
        let denied = tool
            .execute(
                json!({"action":"propose_plan","plan":{}}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await;
        assert!(denied.is_err());
        assert!(engine.store().plan_list(100).await.unwrap().is_empty());
        assert_eq!(sink.event_count(), 0);
        actor.shutdown().await.unwrap();
    }

    /// 最小条目构造器(2026-09-21 重设计:state 三态枚举 +
    /// precondition / fail_reason 可选字段)。
    fn item(state: QueueItemState) -> QueueItem {
        QueueItem {
            id: "q_1".into(),
            seq: 1,
            title: "联调登录页".into(),
            brief: "b".into(),
            state,
            target_agent_id: "kimi-code".into(),
            target_pane_id: None,
            target_device_id: None,
            precondition: None,
            fail_reason: None,
            reflection: None,
            fail_cause: None,
        }
    }

    #[tokio::test]
    async fn list_renders_queue_snapshot() {
        let (tool, sink) = tool_with_queue(vec![item(QueueItemState::Pending)]);
        let out = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(out.output.contains("联调登录页"));
        assert!(out.output.contains("[pending]"), "got: {}", out.output);
        assert!(out.output.contains("q_1"));
        assert_eq!(sink.event_count(), 0); // list 不 emit
    }

    #[tokio::test]
    async fn list_shows_precondition_and_fail_reason_for_failed() {
        let mut failed = item(QueueItemState::Failed);
        failed.id = "q_2".into();
        failed.seq = 2;
        failed.precondition = Some("kaya 发版完成".into());
        failed.fail_reason = Some("目标 pane 已关闭".into());
        let (tool, _sink) = tool_with_queue(vec![failed]);
        let out = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(out.output.contains("[failed]"), "got: {}", out.output);
        assert!(
            out.output.contains("pre:kaya 发版完成"),
            "got: {}",
            out.output
        );
        // fail_reason 对 failed 条目展示(供 agent 向用户说明失败原因)。
        assert!(
            out.output.contains("目标 pane 已关闭"),
            "got: {}",
            out.output
        );
    }

    #[tokio::test]
    async fn list_empty_says_so() {
        let (tool, sink) = tool_with_queue(vec![]);
        let out = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(out.output.contains("任务队列为空"), "got: {}", out.output);
        assert_eq!(sink.event_count(), 0);
    }

    #[tokio::test]
    async fn create_emits_queue_mutation_requested() {
        let (tool, sink) = tool_with_queue(vec![]);
        let out = tool
            .execute(
                json!({
                    "action": "create", "title": "t", "brief": "b",
                    "target_agent_id": "kimi-code",
                }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(out.output.contains("已提交")); // 受理标记,不对 LLM 报错
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let v = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(v["kind"], "queue_mutation_requested");
        assert_eq!(v["action"], "create");
        assert_eq!(v["title"], "t");
        assert!(v["mutation_id"].as_str().unwrap().starts_with("qm_"));
        // 2026-09-21 重设计:dispatch_mode / phase / ok / summary 已删除,
        // 不再出现在 wire 上。
        assert!(v.get("dispatch_mode").is_none(), "got: {v}");
        assert!(v.get("phase").is_none(), "got: {v}");
        assert!(v.get("ok").is_none(), "got: {v}");
        assert!(v.get("summary").is_none(), "got: {v}");
    }

    #[tokio::test]
    async fn create_with_orchestration_params_emits_full_event() {
        let (tool, sink) = tool_with_queue(vec![]);
        let out = tool
            .execute(
                json!({
                    "action": "create", "title": "发布官网", "brief": "发版完成后部署",
                    "target_agent_id": "kimi-code",
                    "precondition": "kaya 发版完成",
                    "watch_pane_id": "p1",
                    "context": "release PR 已合并,tag v2.3.7"
                }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(out.output.contains("已提交"));
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let v = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(v["precondition"], "kaya 发版完成");
        assert_eq!(v["watch_pane_id"], "p1");
        assert_eq!(v["context"], "release PR 已合并,tag v2.3.7");
        assert!(v.get("dispatch_mode").is_none(), "got: {v}");
    }

    #[tokio::test]
    async fn create_rejects_missing_fields() {
        let (tool, sink) = tool_with_queue(vec![]);
        for args in [
            json!({"action": "create", "brief": "b", "target_agent_id": "kimi-code"}),
            json!({"action": "create", "title": "  ", "brief": "b", "target_agent_id": "kimi-code"}),
            json!({"action": "create", "title": "t", "target_agent_id": "kimi-code"}),
            json!({"action": "create", "title": "t", "brief": "b"}),
        ] {
            assert!(tool
                .execute(args, dummy_abort_rx(), Locale::ZhCn)
                .await
                .is_err());
        }
        assert_eq!(sink.event_count(), 0);
    }

    #[tokio::test]
    async fn create_rejects_unknown_target_agent() {
        let (tool, sink) = tool_with_queue(vec![]);
        assert!(tool
            .execute(
                json!({"action": "create", "title": "t", "brief": "b",
                       "target_agent_id": "not-an-agent"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .is_err());
        assert_eq!(sink.event_count(), 0);
    }

    #[tokio::test]
    async fn dispatch_requires_item_id_and_emits_event() {
        let (tool, sink) = tool_with_queue(vec![]);
        // 缺 item_id → 工具级校验失败(Err),不 emit
        assert!(tool
            .execute(
                json!({"action": "dispatch"}),
                dummy_abort_rx(),
                Locale::ZhCn
            )
            .await
            .is_err());
        assert_eq!(sink.event_count(), 0);
        let out = tool
            .execute(
                json!({"action": "dispatch", "item_id": "q_1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(out.output.contains("已提交"));
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let v = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(v["kind"], "queue_mutation_requested");
        assert_eq!(v["action"], "dispatch");
        assert_eq!(v["item_id"], "q_1");
        // dispatch 形态:create / report 专属字段不上 wire。
        assert!(v.get("title").is_none(), "got: {v}");
        assert!(v.get("verdict").is_none(), "got: {v}");
        assert!(v.get("state").is_none(), "got: {v}");
    }

    #[tokio::test]
    async fn report_requires_item_id() {
        let (tool, sink) = tool_with_queue(vec![]);
        assert!(tool
            .execute(
                json!({"action": "report", "verdict": "completed"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .is_err());
        assert_eq!(sink.event_count(), 0);
    }

    #[tokio::test]
    async fn report_requires_known_verdict() {
        let (tool, sink) = tool_with_queue(vec![]);
        // 缺 verdict → Err;未知 verdict → Err;旧值域 pass/fail/inconclusive/
        // done/doing 一律拒(2026-10-10 五值收敛,与前端 queueMutations
        // KNOWN_VERDICTS 逐字对齐)。
        assert!(tool
            .execute(
                json!({"action": "report", "item_id": "q_1"}),
                dummy_abort_rx(),
                Locale::ZhCn
            )
            .await
            .is_err());
        for bad in ["maybe", "pass", "fail", "inconclusive", "done", "doing"] {
            assert!(
                tool.execute(
                    json!({"action": "report", "item_id": "q_1", "verdict": bad}),
                    dummy_abort_rx(),
                    Locale::ZhCn,
                )
                .await
                .is_err(),
                "verdict {bad:?} 必须被拒"
            );
        }
        assert_eq!(sink.event_count(), 0);
    }

    #[tokio::test]
    async fn report_accepts_five_value_verdicts_with_evidence() {
        for v in [
            "completed",
            "in_progress",
            "failed",
            "uncertain",
            "unrelated",
        ] {
            let (tool, sink) = tool_with_queue(vec![]);
            let out = tool
                .execute(
                    json!({"action": "report", "item_id": "q_1", "verdict": v,
                           "evidence": "git log 新增 2 个 commit"}),
                    dummy_abort_rx(),
                    Locale::ZhCn,
                )
                .await
                .unwrap();
            assert!(out.output.contains("已提交"));
            let events = sink.events();
            assert_eq!(events.len(), 1);
            let e = serde_json::to_value(&events[0]).unwrap();
            assert_eq!(e["verdict"], v);
            assert_eq!(e["evidence"], "git log 新增 2 个 commit");
        }
    }

    #[tokio::test]
    async fn report_without_evidence_omits_key() {
        let (tool, sink) = tool_with_queue(vec![]);
        tool.execute(
            json!({"action": "report", "item_id": "q_1", "verdict": "uncertain"}),
            dummy_abort_rx(),
            Locale::ZhCn,
        )
        .await
        .unwrap();
        let e = serde_json::to_value(&sink.events()[0]).unwrap();
        // None 不上 wire(skip_serializing_if,与 verdict_summary 同规约)。
        assert!(e.get("evidence").is_none(), "got: {e}");
    }

    #[tokio::test]
    async fn report_state_is_validated_not_used() {
        let (tool, sink) = tool_with_queue(vec![]);
        // state 只校验不使用(verdict 决定结果):未知值 fail-closed。
        assert!(tool
            .execute(
                json!({"action": "report", "item_id": "q_1",
                       "verdict": "completed", "state": "done"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .is_err());
        assert_eq!(sink.event_count(), 0);
        // 合法三态透传上 wire。
        let out = tool
            .execute(
                json!({"action": "report", "item_id": "q_1",
                       "verdict": "failed", "state": "failed",
                       "verdict_summary": "测试红"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(out.output.contains("已提交"));
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let v = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(v["action"], "report");
        assert_eq!(v["state"], "failed");
        assert_eq!(v["verdict"], "failed");
        assert_eq!(v["verdict_summary"], "测试红");
    }

    #[tokio::test]
    async fn report_valid_emits_event() {
        let (tool, sink) = tool_with_queue(vec![]);
        let out = tool
            .execute(
                json!({"action": "report", "item_id": "q_1",
                       "verdict": "uncertain", "verdict_summary": "s"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(out.output.contains("已提交"));
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let v = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(v["kind"], "queue_mutation_requested");
        assert_eq!(v["action"], "report");
        assert_eq!(v["item_id"], "q_1");
        assert_eq!(v["verdict"], "uncertain");
        // create 专属字段不上 wire(None 被 skip_serializing_if 丢掉)。
        assert!(v.get("title").is_none());
        assert!(v.get("state").is_none());
    }

    #[tokio::test]
    async fn reflect_emits_event_with_cause_and_suggestion() {
        let (tool, sink) = tool_with_queue(vec![item(QueueItemState::Failed)]);
        let out = tool
            .execute(
                json!({"action": "reflect", "item_id": "q_1",
                       "cause": "agent_blocked", "suggestion": "换 claude-code 重试"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(out.output.contains("已提交"));
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let v = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(v["action"], "reflect");
        assert_eq!(v["item_id"], "q_1");
        assert_eq!(v["cause"], "agent_blocked");
        assert_eq!(v["suggestion"], "换 claude-code 重试");
    }

    #[tokio::test]
    async fn reflect_rejects_invalid_args() {
        let (tool, sink) = tool_with_queue(vec![]);
        // 缺 item_id / 缺 cause / 未知 cause / 空 suggestion 一律 Err,不 emit。
        for args in [
            json!({"action": "reflect", "cause": "agent_blocked", "suggestion": "s"}),
            json!({"action": "reflect", "item_id": "q_1", "suggestion": "s"}),
            json!({"action": "reflect", "item_id": "q_1", "cause": "maybe", "suggestion": "s"}),
            json!({"action": "reflect", "item_id": "q_1", "cause": "agent_blocked", "suggestion": "  "}),
        ] {
            assert!(tool
                .execute(args, dummy_abort_rx(), Locale::ZhCn)
                .await
                .is_err());
        }
        assert_eq!(sink.event_count(), 0);
    }

    #[tokio::test]
    async fn list_renders_reflection_for_failed() {
        let mut failed = item(QueueItemState::Failed);
        failed.reflection = Some(QueueItemReflection {
            cause: "env_issue".into(),
            suggestion: "先装依赖再重试".into(),
        });
        let (tool, _sink) = tool_with_queue(vec![failed]);
        let out = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(out.output.contains("归因:env_issue"), "got: {}", out.output);
        assert!(out.output.contains("先装依赖再重试"), "got: {}", out.output);
    }

    #[tokio::test]
    async fn mark_ready_is_no_longer_an_action() {
        // 2026-09-21 跨 Agent ToDoList 重设计:mark_ready 删除(前置翻转
        // 由前端引擎负责),按未知 action 拒绝。
        let (tool, sink) = tool_with_queue(vec![]);
        assert!(tool
            .execute(
                json!({"action": "mark_ready", "item_id": "q_1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .is_err());
        assert_eq!(sink.event_count(), 0);
    }

    #[tokio::test]
    async fn unknown_action_is_err() {
        let (tool, sink) = tool_with_queue(vec![]);
        assert!(tool
            .execute(json!({"action": "pause"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .is_err());
        assert_eq!(sink.event_count(), 0);
    }

    #[test]
    fn queue_item_deserializes_frontend_snapshot() {
        // wire 格式锁:src/lib/llmClient.ts 的 QueueSnapshotItem(state 收窄
        // 为 pending | running | failed 三态;precondition / fail_reason 可选)。
        let item: QueueItem = serde_json::from_str(
            r#"{"id":"q_1","seq":1,"title":"t","brief":"b","state":"pending",
               "target_agent_id":"kimi-code","target_pane_id":"p_1"}"#,
        )
        .unwrap();
        assert_eq!(item.id, "q_1");
        assert_eq!(item.state, QueueItemState::Pending);
        assert_eq!(item.target_pane_id.as_deref(), Some("p_1"));
        // target_pane_id / precondition / fail_reason 缺省 → None(可选字段兜底)。
        let legacy: QueueItem = serde_json::from_str(
            r#"{"id":"q_2","seq":2,"title":"t","brief":"b","state":"running",
               "target_agent_id":"codex"}"#,
        )
        .unwrap();
        assert!(legacy.target_pane_id.is_none());
        assert!(legacy.precondition.is_none());
        assert!(legacy.fail_reason.is_none());
        // 2026-09-25 reflect:reflection 缺省 → None。
        assert!(legacy.reflection.is_none());
        // failed 条目带 fail_reason。
        let failed: QueueItem = serde_json::from_str(
            r#"{"id":"q_3","seq":3,"title":"t","brief":"b","state":"failed",
               "target_agent_id":"codex","fail_reason":"pane gone"}"#,
        )
        .unwrap();
        assert_eq!(failed.state, QueueItemState::Failed);
        assert_eq!(failed.fail_reason.as_deref(), Some("pane gone"));
        // 2026-09-25 reflect:带 reflection 的 failed 条目按 {cause, suggestion}
        // 形状反序列化(Task 5 的 TS 投影按此形状发)。
        let reflected: QueueItem = serde_json::from_str(
            r#"{"id":"q_4","seq":4,"title":"t","brief":"b","state":"failed",
               "target_agent_id":"codex",
               "reflection":{"cause":"env_issue","suggestion":"先装依赖再重试"}}"#,
        )
        .unwrap();
        let r = reflected.reflection.unwrap();
        assert_eq!(r.cause, "env_issue");
        assert_eq!(r.suggestion, "先装依赖再重试");
        // state 收窄:旧值(queued/dispatched/done)与未知值一律反序列化
        // 失败(fail-closed,与前端 KNOWN_TODO_STATES 同款白名单)。
        for bad in ["queued", "dispatched", "done", "whatever"] {
            let payload = format!(
                r#"{{"id":"q_x","seq":9,"title":"t","brief":"b","state":"{bad}",
                   "target_agent_id":"codex"}}"#
            );
            assert!(
                serde_json::from_str::<QueueItem>(&payload).is_err(),
                "state {bad:?} 必须被拒"
            );
        }
        // 2026-10-10(spec §7):failed 条目快照可带 fail_cause;缺省 → None。
        assert!(legacy.fail_cause.is_none());
        let failed_with_cause: QueueItem = serde_json::from_str(
            r#"{"id":"q_5","seq":5,"title":"t","brief":"b","state":"failed",
               "target_agent_id":"codex","fail_reason":"感知不明","fail_cause":"sensing_failed"}"#,
        )
        .unwrap();
        assert_eq!(
            failed_with_cause.fail_cause.as_deref(),
            Some("sensing_failed")
        );
    }

    // ─── 本地化(R2/R3):en 文案断言(zh 用例保持原样,见上方) ─────────

    #[test]
    fn description_zh_byte_identical_en_pure_english() {
        let (tool, _sink) = tool_with_queue(vec![]);
        let zh = tool.description(Locale::ZhCn);
        // zh 锁死本地化前文案(英文原文 + 中文 gloss)。
        assert!(
            zh.contains("任务队列/Todo:把工作交接给另一个 agent"),
            "got: {zh}"
        );
        assert!(zh.contains("验收"), "got: {zh}");
        // 2026-10-11 发版 review:verify/observe 已并入 perceive,report 的
        // zh 口径与 en (perception verdict) 对齐,不再残留 verify/observe。
        assert!(zh.contains("perception result"), "got: {zh}");
        assert!(!zh.contains("verify/observe"), "got: {zh}");
        let en = tool.description(Locale::En);
        // en 是纯英文:不含中文 gloss。
        assert!(en.contains("hand work off to another agent"), "got: {en}");
        assert!(en.contains("(perception verdict)"), "got: {en}");
        assert!(!en.contains('队'), "en 不得含中文 gloss: {en}");
        assert!(
            !en.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "en 描述应为纯英文: {en}"
        );
    }

    #[tokio::test]
    async fn list_empty_en_says_so() {
        let (tool, _sink) = tool_with_queue(vec![]);
        let out = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert_eq!(out.output, "(task queue is empty)");
    }

    #[tokio::test]
    async fn list_failed_item_en_labels() {
        let mut failed = item(QueueItemState::Failed);
        failed.fail_reason = Some("target pane closed".into());
        failed.reflection = Some(QueueItemReflection {
            cause: "env_issue".into(),
            suggestion: "install deps first".into(),
        });
        let (tool, _sink) = tool_with_queue(vec![failed]);
        let out = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(
            out.output.contains("fail reason: target pane closed"),
            "got: {}",
            out.output
        );
        assert!(
            out.output
                .contains("attribution: env_issue install deps first"),
            "got: {}",
            out.output
        );
        // zh 标签不出现在 en 输出。
        assert!(!out.output.contains("失败原因"), "got: {}", out.output);
        assert!(!out.output.contains("归因"), "got: {}", out.output);
    }

    #[tokio::test]
    async fn acceptance_marker_en_for_all_write_actions() {
        let (tool, sink) = tool_with_queue(vec![]);
        let out = tool
            .execute(
                json!({"action": "create", "title": "t", "brief": "b",
                       "target_agent_id": "kimi-code"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            out.output,
            "Submitted for client-side validation (create). The snapshot updates next turn; \
             do NOT call list to confirm in the same turn."
        );
        let out = tool
            .execute(
                json!({"action": "dispatch", "item_id": "q_1"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(out.output.contains("(dispatch)"), "got: {}", out.output);
        assert!(out.output.starts_with("Submitted"), "got: {}", out.output);
        let out = tool
            .execute(
                json!({"action": "report", "item_id": "q_1", "verdict": "completed"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(out.output.contains("(report)"), "got: {}", out.output);
        let out = tool
            .execute(
                json!({"action": "reflect", "item_id": "q_1",
                       "cause": "env_issue", "suggestion": "s"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(out.output.contains("(reflect)"), "got: {}", out.output);
        assert_eq!(sink.event_count(), 4);
    }

    #[tokio::test]
    async fn error_messages_en() {
        let (tool, _sink) = tool_with_queue(vec![]);
        // 缺 item_id
        let err = tool
            .execute(json!({"action": "dispatch"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("requires a non-empty item_id"),
            "got: {err}"
        );
        // 未知 target_agent_id
        let err = tool
            .execute(
                json!({"action": "create", "title": "t", "brief": "b",
                       "target_agent_id": "not-an-agent"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("unknown target_agent_id"),
            "got: {err}"
        );
        // verdict 白名单
        let err = tool
            .execute(
                json!({"action": "report", "item_id": "q_1", "verdict": "maybe"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("requires verdict"), "got: {err}");
        // state 白名单
        let err = tool
            .execute(
                json!({"action": "report", "item_id": "q_1",
                       "verdict": "completed", "state": "done"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("only accepts pending|running|failed"),
            "got: {err}"
        );
        // reflect cause / suggestion
        let err = tool
            .execute(
                json!({"action": "reflect", "item_id": "q_1",
                       "cause": "maybe", "suggestion": "s"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("requires cause"), "got: {err}");
        let err = tool
            .execute(
                json!({"action": "reflect", "item_id": "q_1",
                       "cause": "env_issue", "suggestion": "  "}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("requires a non-empty suggestion"),
            "got: {err}"
        );
        // create 缺字段
        let err = tool
            .execute(
                json!({"action": "create", "brief": "b", "target_agent_id": "kimi-code"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("create requires a non-empty title"),
            "got: {err}"
        );
    }

    #[test]
    fn acceptance_marker_zh_byte_identical_to_pre_localization() {
        // zh 受理标记逐字节锁(本地化前内联文案的合并形态)。
        assert_eq!(
            acceptance_marker("create", Locale::ZhCn),
            "已提交,等待前端校验执行(create)。快照在下回合更新;不要在同一回合用 list 确认。"
        );
        assert_eq!(
            acceptance_marker("reflect", Locale::ZhCn),
            "已提交,等待前端校验执行(reflect)。快照在下回合更新;不要在同一回合用 list 确认。"
        );
    }

    struct MockRemoteBridge {
        self_id: Option<String>,
        online_devices: HashSet<String>,
        entries: Vec<crate::remote::peer_agent_access::RemoteAgentEntry>,
    }

    impl MockRemoteBridge {
        fn new(self_id: Option<&str>) -> Self {
            Self {
                self_id: self_id.map(str::to_string),
                online_devices: HashSet::new(),
                entries: Vec::new(),
            }
        }

        fn with_online(mut self, device_id: &str) -> Self {
            self.online_devices.insert(device_id.to_string());
            self
        }

        fn with_entry(
            mut self,
            device_id: &str,
            device_name: &str,
            pane_id: &str,
            agent_id: &str,
            state: crate::agents::state_registry::AgentRunState,
            access_mode: crate::remote::peer_protocol::PeerAccessMode,
        ) -> Self {
            self.entries
                .push(crate::remote::peer_agent_access::RemoteAgentEntry {
                    device_id: device_id.to_string(),
                    device_name: device_name.to_string(),
                    pane_id: pane_id.to_string(),
                    agent_id: agent_id.to_string(),
                    generation: "100:1".to_string(),
                    state,
                    access_mode,
                    excerpt: "working".to_string(),
                    cwd: Some("/srv/app".to_string()),
                    project: None,
                    repo_key: None,
                    git_branch: None,
                    instance_number: Some(1),
                    options: vec![],
                    waiting_token: None,
                    status: None,
                    native_observation: None,
                    state_projection: None,
                    updated_at_ms: 0,
                });
            self
        }
    }

    #[async_trait]
    impl crate::remote::peer_agent_access::RemoteAgentBridge for MockRemoteBridge {
        fn self_device_id(&self) -> Option<String> {
            self.self_id.clone()
        }

        fn list_agents(
            &self,
            device_id: Option<&str>,
        ) -> Vec<crate::remote::peer_agent_access::RemoteAgentEntry> {
            self.entries
                .iter()
                .filter(|entry| {
                    self.online_devices.contains(&entry.device_id)
                        && entry.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
                        && entry.state != crate::agents::state_registry::AgentRunState::Exited
                        && entry.access_mode != crate::remote::peer_protocol::PeerAccessMode::Off
                        && device_id.is_none_or(|d| entry.device_id == d)
                })
                .cloned()
                .collect()
        }

        fn resolve_remote(
            &self,
            pane_id: &str,
            device_id: Option<&str>,
        ) -> crate::remote::peer_agent_access::TargetResolution {
            if !crate::history::io::is_valid_tab_id(pane_id) {
                return crate::remote::peer_agent_access::TargetResolution::NotFound;
            }
            if let Some(dev) = device_id {
                if !crate::remote::peer_protocol::is_valid_peer_id(dev) {
                    return crate::remote::peer_agent_access::TargetResolution::NotFound;
                }
                if !self.online_devices.contains(dev) {
                    return crate::remote::peer_agent_access::TargetResolution::DeviceOffline {
                        device_id: dev.to_string(),
                    };
                }
                return match self.entries.iter().find(|e| {
                    e.device_id == dev
                        && e.pane_id == pane_id
                        && e.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
                        && e.state != crate::agents::state_registry::AgentRunState::Exited
                        && e.access_mode != crate::remote::peer_protocol::PeerAccessMode::Off
                }) {
                    Some(entry) => crate::remote::peer_agent_access::TargetResolution::Remote(
                        Box::new(entry.clone()),
                    ),
                    None => crate::remote::peer_agent_access::TargetResolution::NotFound,
                };
            }
            let mut matched: Vec<_> = self
                .entries
                .iter()
                .filter(|e| {
                    self.online_devices.contains(&e.device_id)
                        && e.pane_id == pane_id
                        && e.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
                        && e.state != crate::agents::state_registry::AgentRunState::Exited
                        && e.access_mode != crate::remote::peer_protocol::PeerAccessMode::Off
                })
                .cloned()
                .collect();
            match matched.len() {
                0 => crate::remote::peer_agent_access::TargetResolution::NotFound,
                1 => crate::remote::peer_agent_access::TargetResolution::Remote(Box::new(
                    matched.remove(0),
                )),
                _ => crate::remote::peer_agent_access::TargetResolution::Ambiguous {
                    candidates: matched
                        .into_iter()
                        .map(|e| (e.device_id, e.device_name))
                        .collect(),
                },
            }
        }

        async fn read_screen(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteReadOutput,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            unreachable!()
        }

        async fn read_report(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteReadOutput,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            unreachable!()
        }

        async fn write_input(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _input: crate::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteWriteOutcome,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            unreachable!()
        }

        async fn answer_menu(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), crate::remote::peer_protocol::PeerErrorCode> {
            unreachable!()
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
            unreachable!()
        }
    }

    fn runtime_tool(
        local_tabs: Option<crate::pty::history::TerminalHistoryStore>,
        state_registry: Option<crate::agents::state_registry::AgentStateRegistry>,
        remote_bridge: Option<Arc<dyn crate::remote::peer_agent_access::RemoteAgentBridge>>,
        strict_scrub: bool,
    ) -> (TaskQueueTool, Arc<QueueRecordingSink>) {
        let sink = Arc::new(QueueRecordingSink::default());
        let tool = TaskQueueTool {
            queue: vec![],
            queue_item_ids: vec![],
            sink: sink.clone(),
            conversation_id: "conv-remote-test".to_string(),
            coordination: None,
            source_trigger_id: None,
            local_tabs,
            state_registry,
            remote_bridge,
            strict_scrub,
        };
        (tool, sink)
    }

    #[tokio::test]
    async fn create_resolves_unique_remote_target_and_watch_panes() {
        use crate::agents::state_registry::AgentRunState;
        use crate::remote::peer_protocol::PeerAccessMode;

        let local_tabs = crate::pty::history::new_terminal_history_store();
        crate::pty::history::feed_test_screen(&local_tabs, "local-1", "ready\n");

        let bridge = Arc::new(
            MockRemoteBridge::new(Some("dev-self"))
                .with_online("dev-b")
                .with_online("dev-c")
                .with_entry(
                    "dev-b",
                    "MacB",
                    "p-remote",
                    "claude-code",
                    AgentRunState::Busy,
                    PeerAccessMode::Control,
                )
                .with_entry(
                    "dev-c",
                    "MacC",
                    "pw-observe",
                    "kimi-code",
                    AgentRunState::Running,
                    PeerAccessMode::Observe,
                ),
        );

        let (tool, sink) = runtime_tool(Some(local_tabs), None, Some(bridge), true);

        // 1. Unique remote native target_pane_id + unique remote Observe watch_pane_id (different agent_id)
        tool.execute(
            json!({
                "action": "create",
                "title": "remote task",
                "brief": "run tests",
                "target_agent_id": "claude-code",
                "target_pane_id": "p-remote",
                "watch_pane_id": "pw-observe"
            }),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();

        // 2. Unique local target_pane_id omits target_device_id, while remote watch emits watch_device_id
        tool.execute(
            json!({
                "action": "create",
                "title": "local target remote watch",
                "brief": "wait on remote",
                "target_agent_id": "claude-code",
                "target_pane_id": "local-1",
                "watch_pane_id": "pw-observe"
            }),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();

        let events = sink.events();
        assert_eq!(events.len(), 2);

        let v0 = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(v0["target_pane_id"], "p-remote");
        assert_eq!(v0["target_device_id"], "dev-b");
        assert_eq!(v0["watch_pane_id"], "pw-observe");
        assert_eq!(v0["watch_device_id"], "dev-c");

        let v1 = serde_json::to_value(&events[1]).unwrap();
        assert_eq!(v1["target_pane_id"], "local-1");
        assert!(v1.get("target_device_id").is_none(), "got: {v1}");
        assert_eq!(v1["watch_pane_id"], "pw-observe");
        assert_eq!(v1["watch_device_id"], "dev-c");
    }

    #[tokio::test]
    async fn create_fails_closed_on_multi_remote_collision_and_disambiguates() {
        use crate::agents::state_registry::AgentRunState;
        use crate::remote::peer_protocol::PeerAccessMode;

        let bridge = Arc::new(
            MockRemoteBridge::new(Some("dev-self"))
                .with_online("dev-b")
                .with_online("dev-c")
                .with_entry(
                    "dev-b",
                    "MacB",
                    "p1",
                    "claude-code",
                    AgentRunState::Busy,
                    PeerAccessMode::Control,
                )
                .with_entry(
                    "dev-c",
                    "MacC",
                    "p1",
                    "claude-code",
                    AgentRunState::Idle,
                    PeerAccessMode::Control,
                )
                .with_entry(
                    "dev-b",
                    "MacB",
                    "pw",
                    "kimi-code",
                    AgentRunState::Running,
                    PeerAccessMode::Observe,
                )
                .with_entry(
                    "dev-c",
                    "MacC",
                    "pw",
                    "codex",
                    AgentRunState::Running,
                    PeerAccessMode::Observe,
                ),
        );

        let (tool, sink) = runtime_tool(None, None, Some(bridge), true);

        let err_target = tool
            .execute(
                json!({
                    "action": "create",
                    "title": "t",
                    "brief": "b",
                    "target_agent_id": "claude-code",
                    "target_pane_id": "p1"
                }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        let err_target_msg = err_target.to_string();
        assert!(
            err_target_msg.contains("pass target_device_id to disambiguate"),
            "got: {err_target_msg}"
        );
        assert!(
            err_target_msg.contains("device_id=dev-b"),
            "got: {err_target_msg}"
        );
        assert!(
            err_target_msg.contains("device_id=dev-c"),
            "got: {err_target_msg}"
        );

        let err_watch = tool
            .execute(
                json!({
                    "action": "create",
                    "title": "t",
                    "brief": "b",
                    "target_agent_id": "claude-code",
                    "target_pane_id": "p1",
                    "target_device_id": "dev-b",
                    "watch_pane_id": "pw"
                }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap_err();
        let err_watch_msg = err_watch.to_string();
        assert!(
            err_watch_msg.contains("请传 watch_device_id 参数消歧"),
            "got: {err_watch_msg}"
        );
        assert_eq!(sink.event_count(), 0);

        tool.execute(
            json!({
                "action": "create",
                "title": "t",
                "brief": "b",
                "target_agent_id": "claude-code",
                "target_pane_id": "p1",
                "target_device_id": "dev-c",
                "watch_pane_id": "pw",
                "watch_device_id": "dev-b"
            }),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();

        let events = sink.events();
        assert_eq!(events.len(), 1);
        let v = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(v["target_pane_id"], "p1");
        assert_eq!(v["target_device_id"], "dev-c");
        assert_eq!(v["watch_pane_id"], "pw");
        assert_eq!(v["watch_device_id"], "dev-b");
    }

    #[tokio::test]
    async fn create_fails_closed_on_local_remote_collision_and_disambiguates() {
        use crate::agents::state_registry::{seed, AgentRunState};
        use crate::remote::peer_protocol::PeerAccessMode;

        let local_tabs = crate::pty::history::new_terminal_history_store();
        crate::pty::history::feed_test_screen(&local_tabs, "p1", "local prompt\n");
        let state_registry = crate::agents::state_registry::new_agent_state_registry();
        seed(
            &state_registry,
            "p_live_reg",
            "claude-code",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        seed(
            &state_registry,
            "p_exited",
            "claude-code",
            AgentRunState::Exited,
            String::new(),
            vec![],
            None,
        );

        let bridge = Arc::new(
            MockRemoteBridge::new(Some("dev-self"))
                .with_online("dev-b")
                .with_entry(
                    "dev-b",
                    "MacB",
                    "p1",
                    "claude-code",
                    AgentRunState::Busy,
                    PeerAccessMode::Control,
                )
                .with_entry(
                    "dev-b",
                    "MacB",
                    "p_live_reg",
                    "kimi-code",
                    AgentRunState::Running,
                    PeerAccessMode::Observe,
                )
                .with_entry(
                    "dev-b",
                    "MacB",
                    "p_exited",
                    "claude-code",
                    AgentRunState::Idle,
                    PeerAccessMode::Control,
                ),
        );

        let (tool, sink) = runtime_tool(
            Some(local_tabs.clone()),
            Some(state_registry.clone()),
            Some(bridge),
            true,
        );

        // Collision on target_pane_id ("p1" in local_tabs and dev-b)
        let err_target = tool
            .execute(
                json!({
                    "action": "create",
                    "title": "t",
                    "brief": "b",
                    "target_agent_id": "claude-code",
                    "target_pane_id": "p1"
                }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(
            err_target
                .to_string()
                .contains("pass target_device_id to disambiguate"),
            "got: {err_target}"
        );

        // Collision on watch_pane_id ("p_live_reg" in state_registry and dev-b)
        let err_watch = tool
            .execute(
                json!({
                    "action": "create",
                    "title": "t",
                    "brief": "b",
                    "target_agent_id": "claude-code",
                    "target_pane_id": "p1",
                    "target_device_id": "dev-self",
                    "watch_pane_id": "p_live_reg"
                }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(
            err_watch
                .to_string()
                .contains("pass watch_device_id to disambiguate"),
            "got: {err_watch}"
        );
        assert_eq!(sink.event_count(), 0);

        // Explicit self_device_id disambiguates to local ("local" on wire)
        tool.execute(
            json!({
                "action": "create",
                "title": "local both",
                "brief": "b",
                "target_agent_id": "claude-code",
                "target_pane_id": "p1",
                "target_device_id": "dev-self",
                "watch_pane_id": "p1",
                "watch_device_id": "dev-self"
            }),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();

        // Explicit remote dev-b disambiguates to remote ("dev-b" on wire)
        tool.execute(
            json!({
                "action": "create",
                "title": "remote both",
                "brief": "b",
                "target_agent_id": "claude-code",
                "target_pane_id": "p1",
                "target_device_id": "dev-b",
                "watch_pane_id": "p1",
                "watch_device_id": "dev-b"
            }),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();

        // Exited entry in state_registry does NOT count as has_local, so remote p_exited resolves uniquely
        tool.execute(
            json!({
                "action": "create",
                "title": "exited local does not collide",
                "brief": "b",
                "target_agent_id": "claude-code",
                "target_pane_id": "p_exited"
            }),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();

        // When self_device_id is None, explicit "local" resolves to local and emits "local"
        let bridge_no_self = Arc::new(MockRemoteBridge::new(None).with_online("dev-b").with_entry(
            "dev-b",
            "MacB",
            "p1",
            "claude-code",
            AgentRunState::Busy,
            PeerAccessMode::Control,
        ));
        let (tool_no_self, sink_no_self) = runtime_tool(
            Some(local_tabs),
            Some(state_registry),
            Some(bridge_no_self),
            true,
        );
        tool_no_self
            .execute(
                json!({
                    "action": "create",
                    "title": "explicit local no self id",
                    "brief": "b",
                    "target_agent_id": "claude-code",
                    "target_pane_id": "p1",
                    "target_device_id": "local",
                    "watch_pane_id": "p1",
                    "watch_device_id": "local"
                }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();

        let events = sink.events();
        assert_eq!(events.len(), 3);
        let v0 = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(v0["target_pane_id"], "p1");
        assert_eq!(v0["target_device_id"], "local");
        assert_eq!(v0["watch_pane_id"], "p1");
        assert_eq!(v0["watch_device_id"], "local");

        let v1 = serde_json::to_value(&events[1]).unwrap();
        assert_eq!(v1["target_pane_id"], "p1");
        assert_eq!(v1["target_device_id"], "dev-b");
        assert_eq!(v1["watch_pane_id"], "p1");
        assert_eq!(v1["watch_device_id"], "dev-b");

        let v2 = serde_json::to_value(&events[2]).unwrap();
        assert_eq!(v2["target_pane_id"], "p_exited");
        assert_eq!(v2["target_device_id"], "dev-b");

        let no_self_v = serde_json::to_value(&sink_no_self.events()[0]).unwrap();
        assert_eq!(no_self_v["target_pane_id"], "p1");
        assert_eq!(no_self_v["target_device_id"], "local");
        assert_eq!(no_self_v["watch_pane_id"], "p1");
        assert_eq!(no_self_v["watch_device_id"], "local");
    }

    #[tokio::test]
    async fn create_rejects_mismatch_agy_off_offline_malformed_and_accepts_canonical_remote() {
        use crate::agents::state_registry::AgentRunState;
        use crate::remote::peer_protocol::PeerAccessMode;

        let local_tabs = crate::pty::history::new_terminal_history_store();
        crate::pty::history::feed_test_screen(&local_tabs, "local-1", "hi\n");

        let bridge = Arc::new(
            MockRemoteBridge::new(Some("dev-self"))
                .with_online("dev-b")
                .with_entry(
                    "dev-b",
                    "MacB",
                    "p-codex",
                    "codex",
                    AgentRunState::Idle,
                    PeerAccessMode::Control,
                )
                .with_entry(
                    "dev-b",
                    "MacB",
                    "p-agy",
                    crate::agents::catalog::ANTIGRAVITY_CLI_ID,
                    AgentRunState::Running,
                    PeerAccessMode::Control,
                )
                .with_entry(
                    "dev-b",
                    "MacB",
                    "p-off",
                    "claude-code",
                    AgentRunState::Running,
                    PeerAccessMode::Off,
                )
                .with_entry(
                    "dev-offline",
                    "MacOffline",
                    "p-offline",
                    "claude-code",
                    AgentRunState::Running,
                    PeerAccessMode::Control,
                )
                .with_entry(
                    "dev-b",
                    "MacB",
                    "p-claude",
                    "claude-code",
                    AgentRunState::Running,
                    PeerAccessMode::Control,
                ),
        );

        let (tool, sink) = runtime_tool(Some(local_tabs), None, Some(bridge), true);

        let bad_cases = [
            // Mismatched remote target_agent_id
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "p-codex"
            }),
            // AGY remote agent (target and watch)
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "p-agy"
            }),
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "watch_pane_id": "p-agy"
            }),
            // Off access mode (target and watch)
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "p-off"
            }),
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "watch_pane_id": "p-off"
            }),
            // Offline device (pane and device-only)
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "p-offline"
            }),
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_device_id": "dev-offline"
            }),
            // Device-only target on dev-b where only codex is live, not claude-code (actually p-claude IS live, test dev-only mismatch with kimi-code)
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "kimi-code", "target_device_id": "dev-b"
            }),
            // watch_device_id without watch_pane_id or blank watch_pane_id
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "watch_device_id": "dev-b"
            }),
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "watch_pane_id": "   ", "watch_device_id": "dev-b"
            }),
            // Blank target_pane_id / invalid device_id syntax
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "  "
            }),
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_device_id": "bad id!"
            }),
            // Malformed remote: prefix
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "remote:dev-b"
            }),
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "remote::p-claude"
            }),
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "remote:dev-b:p-claude:extra"
            }),
            // Conflicting remote:<dev>:<native> + explicit device_id
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "remote:dev-b:p-claude", "target_device_id": "dev-c"
            }),
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "watch_pane_id": "remote:dev-b:p-codex", "watch_device_id": "dev-c"
            }),
            // Canonical remote: pointing at self local device fails closed
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "remote:dev-self:local-1"
            }),
        ];

        for args in bad_cases {
            assert!(
                tool.execute(args.clone(), dummy_abort_rx(), Locale::En)
                    .await
                    .is_err(),
                "expected error for {args}"
            );
        }
        assert_eq!(sink.event_count(), 0);

        // Legacy mode also enforces syntax, watch_device_id requirement, and remote: conflict
        let (legacy_tool, legacy_sink) = tool_with_queue(vec![]);
        for args in [
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "watch_device_id": "dev-b"
            }),
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "remote:dev-b:p1", "target_device_id": "dev-c"
            }),
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_device_id": "bad id"
            }),
            json!({
                "action": "create", "title": "t", "brief": "b",
                "target_agent_id": "claude-code", "target_pane_id": "  "
            }),
        ] {
            assert!(
                legacy_tool
                    .execute(args.clone(), dummy_abort_rx(), Locale::En)
                    .await
                    .is_err(),
                "legacy expected error for {args}"
            );
        }
        assert_eq!(legacy_sink.event_count(), 0);

        // Canonical remote:<dev>:<native> accepted when authorized live and normalized
        tool.execute(
            json!({
                "action": "create",
                "title": "canonical remote",
                "brief": "b",
                "target_agent_id": "claude-code",
                "target_pane_id": "remote:dev-b:p-claude",
                "watch_pane_id": "remote:dev-b:p-codex",
                "watch_device_id": "dev-b"
            }),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();

        // Device-only target_device_id accepted for authorized live remote & self local
        tool.execute(
            json!({
                "action": "create",
                "title": "remote device only",
                "brief": "b",
                "target_agent_id": "claude-code",
                "target_device_id": "dev-b"
            }),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();
        tool.execute(
            json!({
                "action": "create",
                "title": "local device only",
                "brief": "b",
                "target_agent_id": "claude-code",
                "target_device_id": "dev-self"
            }),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();

        let events = sink.events();
        assert_eq!(events.len(), 3);
        let v0 = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(v0["target_pane_id"], "p-claude");
        assert_eq!(v0["target_device_id"], "dev-b");
        assert_eq!(v0["watch_pane_id"], "p-codex");
        assert_eq!(v0["watch_device_id"], "dev-b");

        let v1 = serde_json::to_value(&events[1]).unwrap();
        assert!(v1.get("target_pane_id").is_none(), "got: {v1}");
        assert_eq!(v1["target_device_id"], "dev-b");

        let v2 = serde_json::to_value(&events[2]).unwrap();
        assert!(v2.get("target_pane_id").is_none(), "got: {v2}");
        assert_eq!(v2["target_device_id"], "local");
    }

    #[tokio::test]
    async fn create_strict_scrubs_remote_device_name_in_ambiguous_error() {
        use crate::agents::state_registry::AgentRunState;
        use crate::remote::peer_protocol::PeerAccessMode;

        let secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let email = "alice@example.com";
        let bridge = Arc::new(
            MockRemoteBridge::new(Some("dev-self"))
                .with_online("dev-b")
                .with_online("dev-c")
                .with_entry(
                    "dev-b",
                    &format!("Studio {secret}"),
                    "p1",
                    "claude-code",
                    AgentRunState::Running,
                    PeerAccessMode::Control,
                )
                .with_entry(
                    "dev-c",
                    &format!("Laptop {email}"),
                    "p1",
                    "claude-code",
                    AgentRunState::Running,
                    PeerAccessMode::Control,
                ),
        );

        let (tool, sink) = runtime_tool(None, None, Some(bridge), true);
        let err = tool
            .execute(
                json!({
                    "action": "create",
                    "title": "t",
                    "brief": "b",
                    "target_agent_id": "claude-code",
                    "target_pane_id": "p1"
                }),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err()
            .to_string();

        assert_eq!(sink.event_count(), 0);
        assert!(
            !err.contains(secret),
            "secret leaked in ambiguous error: {err}"
        );
        assert!(!err.contains("sk-ant-"), "secret prefix leaked: {err}");
        assert!(
            !err.contains(email),
            "email leaked in ambiguous error: {err}"
        );
        assert!(
            err.contains("[REDACTED:anthropic-key]"),
            "expected key redaction marker: {err}"
        );
        assert!(
            err.contains("[REDACTED:email]"),
            "expected email redaction marker: {err}"
        );
        assert!(err.contains("device_id=dev-b"), "got: {err}");
        assert!(err.contains("device_id=dev-c"), "got: {err}");
        assert!(
            err.contains("pass target_device_id to disambiguate"),
            "got: {err}"
        );
    }
}
