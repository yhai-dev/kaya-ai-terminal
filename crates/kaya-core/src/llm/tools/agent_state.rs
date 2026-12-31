//! crates/kaya-core/src/llm/tools/agent_state.rs
//! agent_state — 运行中编程 agent 实时状态自查(只读;2026-09-23,v2.4.0)。
//! 供 LLM 在回合中途(态势块可能已过期)主动拉取;无 policy/safety 语义,
//! 不需要 TS 镜像。

use std::borrow::Cow;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agents::state_registry::{snapshot, AgentStateRegistry};
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::model::AgentInstanceKey;
use crate::llm::locale::Locale;
use crate::llm::scrub::ScrubLevel;
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};
use crate::llm::tools::task_queue::QueueItem;
use crate::remote::peer_agent_access::RemoteAgentBridge;
use crate::remote::peer_protocol::PeerAccessMode;

pub struct AgentStateTool {
    pub registry: AgentStateRegistry,
    pub allowed_tabs: Option<std::collections::HashSet<String>>,
    pub coordination: Option<CoordinationEngine>,
    pub queue: Vec<QueueItem>,
    pub remote_bridge: Option<Arc<dyn RemoteAgentBridge>>,
    pub strict_scrub: bool,
    pub allow_local_agy: bool,
    pub scrub_level: Arc<tokio::sync::Mutex<ScrubLevel>>,
}

/// 原生引用只供本机内存配对；所有模型工具出口仅保留枚举、能力和计数。
fn native_observation_output(native: &crate::agents::observation::NativeObservation) -> Value {
    let mut output = serde_json::to_value(
        crate::remote::peer_protocol::PeerNativeObservation::from(native),
    )
    .unwrap_or(Value::Null);
    if let Some(object) = output.as_object_mut() {
        object.insert("schema_version".into(), json!(native.schema_version));
        object.insert("capabilities".into(), json!(native.capabilities));
        object.insert("source".into(), json!(native.source));
        object.insert("confidence".into(), json!(native.confidence));
        object.insert(
            "tool_failure_count".into(),
            json!(native.tool_failure_count),
        );
    }
    output
}

/// 统一投影的唯一窄化出口(Task 6):与 peer 帧共享同一个
/// `PeerStateProjection::from` 转换,LLM 只能看到枚举、计数、来源、
/// 健康与兼容性证据;runtime 值、identity / writer_epoch / generation
/// 与屏幕正文一律不出现在工具输出。
fn state_projection_output(
    projection: &crate::agents::state_projection::AgentStateProjection,
) -> Value {
    serde_json::to_value(crate::remote::peer_protocol::PeerStateProjection::from(
        projection,
    ))
    .unwrap_or(Value::Null)
}

fn narrow_instance_observation(instance: &mut Value) {
    if let Some(native) = instance.get_mut("native_observation") {
        *native =
            serde_json::from_value::<crate::agents::observation::NativeObservation>(native.take())
                .map(|value| native_observation_output(&value))
                .unwrap_or(Value::Null);
    }
    if let Some(state) = instance.get_mut("state_projection") {
        *state = serde_json::from_value::<crate::agents::state_projection::AgentStateProjection>(
            state.take(),
        )
        .map(|value| state_projection_output(&value))
        .unwrap_or(Value::Null);
    }
}

fn narrow_observation_view(output: &mut Value, view: &str) {
    if view == "instance" {
        narrow_instance_observation(output);
    } else {
        let instances = match view {
            "overview" => output.as_array_mut(),
            "project" | "relations" => output.get_mut("instances").and_then(Value::as_array_mut),
            _ => None,
        };
        if let Some(instances) = instances {
            for instance in instances {
                narrow_instance_observation(instance);
            }
        }
    }
}

#[async_trait]
impl Tool for AgentStateTool {
    fn name(&self) -> &str {
        "agent_state"
    }

    fn description(&self, locale: Locale) -> Cow<'_, str> {
        // 本地化(2026-10-06):zh 文案逐字节冻结,en 同义全译;
        // execute 输出是 JSON 数据(英文键),不做 locale 分支。
        if locale.is_zh() {
            Cow::Borrowed(
                "查看运行中编程 agent 的实时状态:忙/空闲/等待确认、正在做什么(滚动活动台账)、所在目录与项目、\
                 模型/权限/上下文用量、等待确认的选项全文。capabilities 视图解释项目技能、子 Agent、MCP 声明、当前实例有效能力与配置漂移；relations 查看项目关系；work 查看可靠工作项、当前 Assignment、Claim 与报告来源。\
                 转发或派发指令前先用它确认目标状态；\
                 态势块只含最近一条摘要,要追溯「这十分钟干了什么」时调它;要读具体输出用 agent_report。\
                 state=exited = 已关闭,勿读/写。",
            )
        } else {
            Cow::Borrowed(
                "View the real-time status of running coding agents: busy/idle/waiting-for-confirmation, \
                 what they are doing (rolling activity ledger), working directory and project, \
                 model/permission/context usage, and the full text of options awaiting confirmation. \
                 The capabilities view explains project skills, subagents, MCP declarations, effective capabilities and config drift for one instance; relations shows project edges; work shows durable work items, the current assignment, claim occupancy and report provenance. \
                 Check the target's state with it before forwarding or dispatching instructions; \
                 the situation block only carries the latest summary — call this to trace \"what happened \
                 over the last ten minutes\"; to read concrete output use agent_report. \
                 state=exited = closed; do not read from or write to it.",
            )
        }
    }

    fn parameters_schema(&self, locale: Locale) -> Value {
        let tab_id_desc = if locale.is_zh() {
            "只看指定 tab;缺省返回全部"
        } else {
            "only the given tab; omit to return all"
        };
        let device_id_desc = if locale.is_zh() {
            "可选:按设备 device_id 筛选本机或特定在线远程设备"
        } else {
            "optional: filter instances by local or online remote device_id"
        };
        json!({
            "type": "object",
            "properties": {
                "tab_id": { "type": "string", "description": tab_id_desc },
                "device_id": { "type": "string", "description": device_id_desc },
                "view": { "type": "string", "enum": ["overview", "instance", "project", "capabilities", "relations", "work"] },
                "project_id": { "type": "string" },
                "work_item_id": { "type": "string" },
                "instance": { "type": "object" }
            }
        })
    }

    async fn execute(
        &self,
        args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        let local_level = *self.scrub_level.lock().await;
        let tab_filter = args
            .get("tab_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let raw_device_id = match args.get("device_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => return Err(ToolError::InvalidArgs("invalid_device_id".into())),
        };
        let device_filter = super::validate_optional_device_id(raw_device_id)?;
        let self_device_id = super::effective_remote_bridge(self.remote_bridge.as_deref())
            .and_then(|bridge| bridge.self_device_id())
            .filter(|id| !id.is_empty());
        let include_local = device_filter
            .as_deref()
            .is_none_or(|dev_id| self_device_id.as_deref() == Some(dev_id));
        let instance_filter = args
            .get("instance")
            .cloned()
            .map(serde_json::from_value::<AgentInstanceKey>)
            .transpose()
            .map_err(|_| ToolError::InvalidArgs("invalid_instance".into()))?;
        if instance_filter
            .as_ref()
            .is_some_and(|instance| !instance.has_required_identity())
        {
            return Err(ToolError::InvalidArgs("invalid_instance".into()));
        }
        let view_opt = args.get("view").and_then(Value::as_str);
        if let Some(view) = view_opt {
            if !matches!(
                view,
                "overview" | "instance" | "project" | "capabilities" | "relations" | "work"
            ) {
                return Err(ToolError::InvalidArgs("unsupported_view".into()));
            }
            if view != "overview" && !include_local {
                return Err(ToolError::Execution(
                    "remote_coordination_unsupported".into(),
                ));
            }
        }
        if device_filter.is_none() {
            let rb = super::effective_remote_bridge(self.remote_bridge.as_deref());
            if let (Some(tab), Some(bridge)) = (tab_filter.as_deref(), rb) {
                let allowed_local = self
                    .allowed_tabs
                    .as_ref()
                    .is_none_or(|tabs| tabs.contains(tab));
                let allow_local_agy_view = self.allow_local_agy
                    && matches!(view_opt, None | Some("overview") | Some("instance"));
                let has_local = allowed_local
                    && self.registry.lock().get(tab).is_some_and(|e| {
                        e.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
                            || (allow_local_agy_view
                                && e.state != crate::agents::state_registry::AgentRunState::Exited)
                    });
                match super::resolve_target_or_err(
                    tab,
                    None,
                    has_local,
                    Some(bridge),
                    locale.is_zh(),
                    self.strict_scrub,
                    local_level,
                ) {
                    Ok(super::ResolvedToolTarget::Remote(_)) => {
                        if view_opt.is_some_and(|view| view != "overview") {
                            return Err(ToolError::Execution(
                                "remote_coordination_unsupported".into(),
                            ));
                        }
                    }
                    Ok(super::ResolvedToolTarget::Local) => {}
                    Err(err @ ToolError::InvalidArgs(_)) => return Err(err),
                    Err(_) => {
                        // 保持既有对 unknown tab / coordination 自身错误码的兼容
                    }
                }
            }
        }
        if let Some(view) = view_opt {
            let engine = self
                .coordination
                .as_ref()
                .ok_or_else(|| ToolError::Execution("coordination_unavailable".into()))?;
            let now = chrono::Utc::now();
            let model = engine.read_model(&self.registry, &self.queue, now);
            let allowed = |tab_id: &str| {
                self.allowed_tabs
                    .as_ref()
                    .is_none_or(|tabs| tabs.contains(tab_id))
            };
            let instances: Vec<_> = if include_local {
                model
                    .instances
                    .iter()
                    .filter(|instance| allowed(&instance.tab_id))
                    .filter(|instance| {
                        tab_filter
                            .as_deref()
                            .is_none_or(|tab| tab == instance.tab_id)
                    })
                    .filter(|instance| {
                        instance_filter
                            .as_ref()
                            .is_none_or(|expected| instance.instance.as_ref() == Some(expected))
                    })
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            let mut is_local_agy_instance = false;
            let mut has_local_agy_items = false;
            let mut output = match view {
                "work" => {
                    let project_id = args.get("project_id").and_then(Value::as_str);
                    let visible_projects = self.allowed_tabs.as_ref().map(|_| {
                        model
                            .instances
                            .iter()
                            .filter(|instance| allowed(&instance.tab_id))
                            .filter_map(|instance| instance.project_id.clone())
                            .collect::<std::collections::HashSet<_>>()
                    });
                    let visible = |item: &crate::coordination::work_view::WorkItemView| {
                        project_id
                            .is_none_or(|expected| item.project_id.as_deref() == Some(expected))
                            && visible_projects.as_ref().is_none_or(|projects| {
                                item.project_id
                                    .as_ref()
                                    .is_some_and(|project| projects.contains(project))
                            })
                    };
                    if let Some(work_item_id) = args.get("work_item_id").and_then(Value::as_str) {
                        let item = engine
                            .work_view_scoped(work_item_id, visible_projects.as_ref())
                            .await
                            .map_err(|error| ToolError::Execution(error.code().to_owned()))?
                            .filter(visible)
                            .ok_or_else(|| ToolError::TargetNotFound("unknown_work_item".into()))?;
                        serde_json::to_value(&json!({ "item": item }))
                    } else {
                        let mut list = engine
                            .work_list_scoped(100, visible_projects.as_ref())
                            .await
                            .map_err(|error| ToolError::Execution(error.code().to_owned()))?;
                        list.items.retain(visible);
                        serde_json::to_value(&list)
                    }
                }
                "overview" => serde_json::to_value(&instances),
                "instance" => {
                    if tab_filter.is_none() && instance_filter.is_none() {
                        return Err(ToolError::InvalidArgs("instance_selector_required".into()));
                    }
                    match instances.into_iter().next() {
                        Some(instance) => serde_json::to_value(&instance),
                        None if self.allow_local_agy
                            && include_local
                            && instance_filter.is_none() =>
                        {
                            let agy = self
                                .local_agy_items(
                                    self_device_id.as_deref(),
                                    tab_filter.as_deref(),
                                    SystemTime::now(),
                                    true,
                                )
                                .into_iter()
                                .next()
                                .ok_or_else(|| {
                                    ToolError::TargetNotFound("unknown_instance".into())
                                })?;
                            is_local_agy_instance = true;
                            Ok(agy)
                        }
                        None => return Err(ToolError::TargetNotFound("unknown_instance".into())),
                    }
                }
                "project" => {
                    let project_id = args
                        .get("project_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolError::InvalidArgs("project_id_required".into()))?;
                    let instances: Vec<_> = model
                        .instances_for_project(project_id)
                        .into_iter()
                        .filter(|instance| allowed(&instance.tab_id))
                        .collect();
                    if self.allowed_tabs.is_some() && instances.is_empty() {
                        return Err(ToolError::TargetNotFound("unknown_project".into()));
                    }
                    let project = model
                        .project(project_id)
                        .ok_or_else(|| ToolError::TargetNotFound("unknown_project".into()))?;
                    serde_json::to_value(&json!({
                        "project": project,
                        "instances": instances,
                    }))
                }
                "capabilities" => {
                    if tab_filter.is_none() && instance_filter.is_none() {
                        return Err(ToolError::InvalidArgs("instance_selector_required".into()));
                    }
                    let instance = instances
                        .into_iter()
                        .next()
                        .ok_or_else(|| ToolError::TargetNotFound("unknown_instance".into()))?;
                    let snapshot = instance.project_id.as_ref().and_then(|project_id| {
                        model.capability_snapshots.iter().find(|snapshot| {
                            snapshot.project_id == *project_id
                                && snapshot.agent_id == instance.agent_id
                        })
                    });
                    let Some(snapshot) = snapshot else {
                        return Err(ToolError::Execution("project_not_enrolled".into()));
                    };
                    let effective = model
                        .effective_capabilities(&instance.tab_id, now)
                        .ok_or_else(|| ToolError::TargetNotFound("unknown_instance".into()))?;
                    serde_json::to_value(&json!({
                        "effective": effective,
                        "declared": snapshot.declared,
                        "config_drift": instance.config_drift,
                    }))
                }
                "relations" => {
                    let project_id = args
                        .get("project_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolError::InvalidArgs("project_id_required".into()))?;
                    let instances: Vec<_> = model
                        .instances_for_project(project_id)
                        .into_iter()
                        .filter(|instance| allowed(&instance.tab_id))
                        .collect();
                    if self.allowed_tabs.is_some() && instances.is_empty() {
                        return Err(ToolError::TargetNotFound("unknown_project".into()));
                    }
                    let project = model
                        .project(project_id)
                        .ok_or_else(|| ToolError::TargetNotFound("unknown_project".into()))?;
                    let mut relations = model.relations_for_project(project_id);
                    if self.allowed_tabs.is_some() {
                        let visible = model
                            .instances
                            .iter()
                            .filter(|instance| allowed(&instance.tab_id))
                            .filter_map(|instance| instance.project_id.clone())
                            .collect::<std::collections::HashSet<_>>();
                        relations.retain(|edge| {
                            visible.contains(&edge.from_project)
                                && visible.contains(&edge.to_project)
                        });
                    }
                    serde_json::to_value(&json!({
                        "project": project,
                        "instances": instances,
                        "relations": relations,
                    }))
                }
                _ => return Err(ToolError::InvalidArgs("unsupported_view".into())),
            }
            .map_err(|error| ToolError::Execution(error.to_string()))?;
            narrow_observation_view(&mut output, view);
            use crate::coordination::projection_output::{scrub_projection, Shape};
            let shape = match view {
                "work" if args.get("work_item_id").and_then(Value::as_str).is_some() => {
                    Shape::WorkEnvelope
                }
                "work" => Shape::WorkList,
                "overview" | "instance" => Shape::Instance,
                "project" => Shape::ProjectEnvelope,
                "relations" => Shape::RelationsEnvelope,
                "capabilities" => Shape::CapabilityEnvelope,
                _ => Shape::Free,
            };
            scrub_projection(&mut output, shape);
            if is_local_agy_instance {
                if let Some(obj) = output.as_object_mut() {
                    obj.insert("device_id".into(), json!(self_device_id));
                    obj.insert("device_name".into(), json!("local"));
                    obj.insert("access_mode".into(), json!("local_read_only"));
                }
            }
            if view == "overview" {
                if let Some(arr) = output.as_array_mut() {
                    for item in arr.iter_mut() {
                        if let Some(obj) = item.as_object_mut() {
                            obj.insert("device_id".into(), json!(self_device_id));
                            obj.insert("device_name".into(), json!("local"));
                            obj.insert("access_mode".into(), json!("local"));
                        }
                    }
                    if self.allow_local_agy && include_local && instance_filter.is_none() {
                        let agy_items = self.local_agy_items(
                            self_device_id.as_deref(),
                            tab_filter.as_deref(),
                            SystemTime::now(),
                            true,
                        );
                        has_local_agy_items = !agy_items.is_empty();
                        arr.extend(agy_items);
                    }
                    if instance_filter.is_none() {
                        let remote_items = self.collect_remote_items(
                            tab_filter.as_deref(),
                            device_filter.as_deref(),
                            SystemTime::now(),
                            local_level,
                        );
                        arr.extend(remote_items);
                    }
                }
            }
            let output = serde_json::to_string_pretty(&output)
                .map_err(|_| ToolError::Execution("coordination_projection_failed".into()))?;
            let has_local_agy = is_local_agy_instance || has_local_agy_items;
            return Ok(ToolResult {
                output,
                metadata: has_local_agy.then(|| json!({ "localAgy": true })),
            });
        }
        let now = SystemTime::now();
        let mut has_local_agy = false;
        let mut items: Vec<Value> = if include_local {
            let mut entries: Vec<Value> = snapshot(&self.registry)
                .into_iter()
                .filter(|(_, entry)| entry.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID)
                .filter(|(tab, _)| tab_filter.as_deref().map_or(true, |f| f == tab))
                .filter(|(tab, _)| {
                    self.allowed_tabs
                        .as_ref()
                        .map_or(true, |s| s.contains(tab))
                })
                .map(|(tab_id, e)| {
                    let native_observation = self.coordination.as_ref().and_then(|engine| {
                        let generation = e
                            .observed_instance_checked
                            .then_some(e.observed_instance_generation.as_ref())
                            .flatten()?;
                        engine.native_observation(&crate::coordination::model::AgentInstanceKey {
                            device_id: engine.device_id().into(),
                            pane_id: tab_id.clone(),
                            agent_id: e.agent_id.clone(),
                            generation: generation.clone(),
                            native_session_id: None,
                        })
                    });
                    let state_projection = self.coordination.as_ref().and_then(|engine| {
                        let generation = e
                            .observed_instance_checked
                            .then_some(e.observed_instance_generation.as_ref())
                            .flatten()?;
                        engine.state_projection(&crate::coordination::model::AgentInstanceKey {
                            device_id: engine.device_id().into(),
                            pane_id: tab_id.clone(),
                            agent_id: e.agent_id.clone(),
                            generation: generation.clone(),
                            native_session_id: None,
                        })
                    });
                    json!({
                        "device_id": self_device_id,
                        "device_name": "local",
                        "access_mode": "local",
                        "native_observation": native_observation.as_ref().map(native_observation_output),
                        "state_projection": state_projection.as_ref().map(state_projection_output),
                        "tab_id": tab_id,
                        "agent_id": e.agent_id,
                        "state": e.state.as_str(),
                        "excerpt": e.excerpt,
                        // v2(2026-09-24,分层上下文 v2,spec §3.5):定位 +
                        // 状态栏全量 + waiting 选项全文 + 滚动活动台账。
                        "cwd": e.cwd,
                        "project": e.project,
                        "model": e.ui_status.as_ref().and_then(|s| s.model.clone()),
                        "thinking": e.ui_status.as_ref().and_then(|s| s.thinking.clone()),
                        "permission": e.ui_status.as_ref().and_then(|s| s.permission.clone()),
                        "context_pct": e.ui_status.as_ref().and_then(|s| s.context_pct),
                        "options": e.options.iter().map(|o| json!({
                            "key": o.key, "label": o.label,
                        })).collect::<Vec<_>>(),
                        "activity": e.activity.iter().rev().map(|a| json!({
                            "state": a.state.as_str(),
                            "excerpt": a.excerpt,
                            "minutes_ago": now.duration_since(a.at).unwrap_or_default().as_secs() / 60,
                        })).collect::<Vec<_>>(),
                        "last_event_kind": e.last_event_kind,
                        "minutes_ago": now.duration_since(e.last_event_at).unwrap_or_default().as_secs() / 60,
                    })
                })
                .collect();
            if self.allow_local_agy {
                let agy_entries = self.local_agy_items(
                    self_device_id.as_deref(),
                    tab_filter.as_deref(),
                    now,
                    false,
                );
                has_local_agy = agy_entries.iter().any(|item| {
                    item.get("agent_id").and_then(Value::as_str)
                        == Some(crate::agents::catalog::ANTIGRAVITY_CLI_ID)
                });
                entries.extend(agy_entries);
            }
            entries
        } else {
            Vec::new()
        };
        items.extend(self.collect_remote_items(
            tab_filter.as_deref(),
            device_filter.as_deref(),
            now,
            local_level,
        ));
        Ok(ToolResult {
            output: serde_json::to_string_pretty(&items).unwrap_or_default(),
            metadata: has_local_agy.then(|| json!({ "localAgy": true })),
        })
    }
}

impl AgentStateTool {
    fn local_agy_items(
        &self,
        self_device_id: Option<&str>,
        tab_filter: Option<&str>,
        now: SystemTime,
        overview_shape: bool,
    ) -> Vec<Value> {
        snapshot(&self.registry)
            .into_iter()
            .filter(|(_, entry)| {
                entry.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID
                    && entry.state != crate::agents::state_registry::AgentRunState::Exited
            })
            .filter(|(tab, _)| tab_filter.is_none_or(|f| f == tab))
            .filter(|(tab, _)| {
                self.allowed_tabs
                    .as_ref()
                    .is_none_or(|tabs| tabs.contains(tab))
            })
            .map(|(tab_id, e)| {
                let agy_status = e
                    .agy_status
                    .map(crate::pty::agy_status::AgyTurnStatus::as_str);
                let ledger: Vec<Value> = e
                    .activity
                    .iter()
                    .rev()
                    .map(|a| {
                        json!({
                            "state": a.state.as_str(),
                            "excerpt": a.excerpt,
                            "minutes_ago": now.duration_since(a.at).unwrap_or_default().as_secs() / 60,
                        })
                    })
                    .collect();
                let mut item = json!({
                    "read_only": true,
                    "writable": false,
                    "native_observation": Value::Null,
                    "state_projection": Value::Null,
                    "tab_id": tab_id,
                    "agent_id": e.agent_id,
                    "presence": "running",
                    "state": e.state.as_str(),
                    "agy_status": agy_status,
                    "excerpt": e.excerpt,
                    "cwd": e.cwd,
                    "project": e.project,
                    "model": Value::Null,
                    "thinking": Value::Null,
                    "permission": Value::Null,
                    "context_pct": Value::Null,
                    "options": [],
                    "last_event_kind": e.last_event_kind,
                    "minutes_ago": now.duration_since(e.last_event_at).unwrap_or_default().as_secs() / 60,
                });
                if let Some(obj) = item.as_object_mut() {
                    if overview_shape {
                        obj.insert(
                            "activity".into(),
                            json!(agy_status.unwrap_or("unknown")),
                        );
                        obj.insert("activity_ledger".into(), Value::Array(ledger));
                    } else {
                        obj.insert("activity".into(), Value::Array(ledger));
                    }
                }
                crate::coordination::projection_output::scrub_projection(
                    &mut item,
                    crate::coordination::projection_output::Shape::Instance,
                );
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("device_id".into(), json!(self_device_id));
                    obj.insert("device_name".into(), json!("local"));
                    obj.insert("access_mode".into(), json!("local_read_only"));
                }
                item
            })
            .collect()
    }

    fn scrub_remote_str(&self, value: &str, local_level: ScrubLevel) -> String {
        super::scrub_remote_text(value, self.strict_scrub, local_level).text
    }

    fn scrub_remote_opt(&self, value: Option<&str>, local_level: ScrubLevel) -> Option<String> {
        value.map(|s| self.scrub_remote_str(s, local_level))
    }

    fn collect_remote_items(
        &self,
        tab_filter: Option<&str>,
        device_filter: Option<&str>,
        now: SystemTime,
        local_level: ScrubLevel,
    ) -> Vec<Value> {
        let Some(bridge) = super::effective_remote_bridge(self.remote_bridge.as_deref()) else {
            return Vec::new();
        };
        let now_ms = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        bridge
            .list_agents(device_filter)
            .into_iter()
            .filter(|r| {
                r.state != crate::agents::state_registry::AgentRunState::Exited
                    && r.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
                    && r.access_mode != PeerAccessMode::Off
            })
            .filter(|r| tab_filter.is_none_or(|tab| tab == r.pane_id))
            .filter(|r| {
                self.allowed_tabs
                    .as_ref()
                    .is_none_or(|tabs| tabs.contains(&r.pane_id))
            })
            .map(|r| {
                let status = r.status.as_ref();
                let safe_device_id = if crate::remote::peer_protocol::is_valid_peer_id(&r.device_id)
                {
                    r.device_id.clone()
                } else {
                    super::scrub_remote_single_line(&r.device_id, self.strict_scrub, local_level)
                };
                let clean_name = super::clean_remote_device_name(
                    &r.device_name,
                    &safe_device_id,
                    self.strict_scrub,
                    local_level,
                );
                let clean_cwd = r
                    .cwd
                    .as_deref()
                    .map(|c| super::scrub_remote_single_line(c, self.strict_scrub, local_level))
                    .filter(|c| !c.is_empty());
                json!({
                    "device_id": safe_device_id,
                    "device_name": clean_name,
                    "access_mode": super::peer_access_mode_str(r.access_mode),
                    "native_observation": r.native_observation,
                    "state_projection": r.state_projection,
                    "tab_id": super::scrub_remote_single_line(&r.pane_id, self.strict_scrub, local_level),
                    "agent_id": super::scrub_remote_single_line(&r.agent_id, self.strict_scrub, local_level),
                    "state": r.state.as_str(),
                    "excerpt": self.scrub_remote_str(&r.excerpt, local_level),
                    "cwd": clean_cwd,
                    "project": self.scrub_remote_opt(r.project.as_deref(), local_level),
                    "model": self.scrub_remote_opt(status.and_then(|s| s.model.as_deref()), local_level),
                    "thinking": self.scrub_remote_opt(status.and_then(|s| s.thinking.as_deref()), local_level),
                    "permission": self.scrub_remote_opt(status.and_then(|s| s.permission.as_deref()), local_level),
                    "context_pct": status.and_then(|s| s.context_pct),
                    "options": r.options.iter().map(|o| json!({
                        "key": self.scrub_remote_str(&o.key, local_level),
                        "label": self.scrub_remote_str(&o.label, local_level),
                    })).collect::<Vec<_>>(),
                    "activity": Vec::<Value>::new(),
                    "minutes_ago": ((now_ms.saturating_sub(r.updated_at_ms)).max(0) as u64) / 60_000,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::state_registry::{apply_payload, new_agent_state_registry};
    use crate::llm::scrub::scrub_text;
    use crate::pty::status_sink::TuiInteractionPayload;
    use std::time::SystemTime;

    fn tool_with_one_busy() -> AgentStateTool {
        let registry = new_agent_state_registry();
        apply_payload(
            &mut registry.lock(),
            &TuiInteractionPayload {
                kind: "busy",
                tab_id: "t1".into(),
                agent_id: "kimi-code".into(),
                excerpt: "干活".into(),
                options: Vec::new(),
                status: None,
            },
            SystemTime::now(),
        );
        AgentStateTool {
            registry,
            allowed_tabs: None,
            coordination: None,
            queue: vec![],
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
        }
    }

    #[tokio::test]
    async fn agy_local_is_read_only_in_state_views_and_absent_from_coordination_views() {
        use crate::agents::state_registry::{
            seed, set_agy_cwd, set_agy_status, update_registry_cwd, AgentRunState,
        };
        use crate::pty::agy_status::AgyTurnStatus;

        let mut tool = tool_with_one_busy();
        let directory = tempfile::tempdir().unwrap();
        let project_root = directory.path().canonicalize().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(project_root.join("work.sqlite3"), "device".into()).unwrap();
        engine.recover().await.unwrap();
        let project = engine.ensure_project(&project_root).await.unwrap();
        tool.coordination = Some(engine);
        seed(
            &tool.registry,
            "private-pane",
            crate::agents::catalog::ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        update_registry_cwd(&tool.registry, "t1", project_root.to_str().unwrap());
        set_agy_cwd(
            &tool.registry,
            "private-pane",
            Some(project_root.to_str().unwrap().into()),
        );
        set_agy_status(
            &tool.registry,
            "private-pane",
            Some(AgyTurnStatus::Working),
            SystemTime::now(),
        );

        for args in [
            json!({}),
            json!({"view": "overview"}),
            json!({"view": "instance", "tab_id": "private-pane"}),
        ] {
            let output = tool
                .execute(
                    args.clone(),
                    crate::llm::tool_registry::dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap()
                .output;
            assert!(output.contains("private-pane"), "{args}: {output}");
            assert!(output.contains("antigravity-cli"), "{args}: {output}");
            assert!(output.contains("local_read_only"), "{args}: {output}");
            assert!(output.contains("\"read_only\": true"), "{args}: {output}");
            assert!(output.contains("\"writable\": false"), "{args}: {output}");
            assert!(
                output.contains("\"agy_status\": \"working\""),
                "{args}: {output}"
            );
        }

        // 协调专用视图（project/relations/capabilities/work）依然严格排除 AGY
        for args in [
            json!({"view":"project","project_id":project.project_id}),
            json!({"view":"relations","project_id":project.project_id}),
        ] {
            let output = tool
                .execute(
                    args.clone(),
                    crate::llm::tool_registry::dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap()
                .output;
            assert!(output.contains("kimi-code"), "{args}: {output}");
            assert!(!output.contains("private-pane"), "{args}: {output}");
            assert!(!output.contains("antigravity-cli"), "{args}: {output}");
        }
        let cap_err = tool
            .execute(
                json!({"view": "capabilities", "tab_id": "private-pane"}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(cap_err, ToolError::TargetNotFound(_)),
            "{cap_err:?}"
        );

        // allow_local_agy = false (IM / Remote SPA) 时必须从默认 / overview / instance 彻底隐藏本机 AGY
        tool.allow_local_agy = false;
        for args in [json!({}), json!({"view": "overview"})] {
            let output = tool
                .execute(
                    args.clone(),
                    crate::llm::tool_registry::dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap()
                .output;
            assert!(!output.contains("private-pane"), "{args}: {output}");
            assert!(!output.contains("antigravity-cli"), "{args}: {output}");
        }
        let hidden_instance = tool
            .execute(
                json!({"view": "instance", "tab_id": "private-pane"}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(hidden_instance, ToolError::TargetNotFound(_)),
            "{hidden_instance:?}"
        );

        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn agy_preserves_local_ulid_and_exited_local_agy_does_not_collide_with_remote() {
        use crate::agents::state_registry::{apply_payload, seed, set_agy_status, AgentRunState};
        use crate::pty::agy_status::AgyTurnStatus;
        use crate::remote::peer_agent_access::RemoteAgentEntry;

        let local_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let remote_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "live-agy",
            crate::agents::catalog::ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        set_agy_status(
            &registry,
            "live-agy",
            Some(AgyTurnStatus::Working),
            SystemTime::now(),
        );
        seed(
            &registry,
            "shared-tab",
            crate::agents::catalog::ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        apply_payload(
            &mut registry.lock(),
            &TuiInteractionPayload {
                kind: "agent_exited",
                tab_id: "shared-tab".into(),
                agent_id: crate::agents::catalog::ANTIGRAVITY_CLI_ID.into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            },
            SystemTime::now(),
        );

        let dir = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(dir.path().join("work.sqlite3"), local_dev.into()).unwrap();
        engine.recover().await.unwrap();
        let tool = AgentStateTool {
            registry,
            allowed_tabs: None,
            coordination: Some(engine),
            queue: vec![],
            remote_bridge: Some(Arc::new(StubAgentStateBridge {
                self_id: local_dev.into(),
                entries: vec![RemoteAgentEntry {
                    device_id: remote_dev.into(),
                    device_name: "Remote".into(),
                    pane_id: "shared-tab".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    state: AgentRunState::Busy,
                    access_mode: PeerAccessMode::Control,
                    excerpt: "busy".into(),
                    cwd: Some("/srv/app".into()),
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
                }],
            })),
            strict_scrub: true,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
        };

        for args in [
            json!({"tab_id": "live-agy"}),
            json!({"view": "overview", "tab_id": "live-agy"}),
            json!({"view": "instance", "tab_id": "live-agy"}),
        ] {
            let out = tool
                .execute(
                    args.clone(),
                    crate::llm::tool_registry::dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap()
                .output;
            assert!(
                out.contains(local_dev),
                "ULID self_device_id must survive scrub on local AGY ({args}): {out}"
            );
        }

        // 已退出的同名本机 AGY 不得与在线远端 claude-code 触发 Ambiguous
        let resolved = tool
            .execute(
                json!({"tab_id": "shared-tab"}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap()
            .output;
        assert!(resolved.contains(remote_dev), "{resolved}");
        assert!(resolved.contains("claude-code"), "{resolved}");

        drop(tool);
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn native_observation_tool_outputs_never_include_native_identifiers() {
        use crate::agents::observation::*;
        let mut tool = tool_with_one_busy();
        crate::agents::state_registry::reconcile_observed_instance(
            &tool.registry,
            "t1",
            "kimi-code",
            Some("42:100"),
        );
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        crate::agents::state_registry::update_registry_cwd(
            &tool.registry,
            "t1",
            root.to_str().unwrap(),
        );
        let (engine, actor) =
            CoordinationEngine::spawn(root.join("work.sqlite3"), "device".into()).unwrap();
        engine.recover().await.unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        engine.set_native_observer(std::sync::Arc::new(|_| {
            Some(NativeObservation {
                schema_version: 1,
                activity: NativeActivity::WaitingPermission,
                last_turn_observation: TurnObservation::Unknown,
                current_turn: None,
                native_turn_id: Some("PRIVATE_TURN_REFERENCE".into()),
                pending_requests: vec![PendingRequest {
                    kind: PendingKind::Permission,
                    native_request_id: Some("PRIVATE_REQUEST_REFERENCE".into()),
                    state: PendingState::ReportedPending,
                }],
                background_tasks: vec!["PRIVATE_TASK_REFERENCE".into()],
                background_completeness: BackgroundCompleteness::Partial,
                observation_health: ObservationHealth::Observed,
                capabilities: capabilities("kimi-code").unwrap(),
                capability_evidence: Default::default(),
                observed_at_ms: Some(1),
                source: ObservationSource::NativeHook,
                confidence: ObservationConfidence::Observed,
                tool_failure_count: 0,
            })
        }));
        tool.coordination = Some(engine);
        for args in [
            json!({}),
            json!({"view":"overview"}),
            json!({"view":"instance","tab_id":"t1"}),
            json!({"view":"project","project_id":project.project_id}),
            json!({"view":"relations","project_id":project.project_id}),
        ] {
            let output = tool
                .execute(
                    args.clone(),
                    crate::llm::tool_registry::dummy_abort_rx(),
                    Locale::ZhCn,
                )
                .await
                .unwrap()
                .output;
            assert!(output.contains("waiting_permission"), "{args}: {output}");
            assert!(
                !output.contains("PRIVATE_"),
                "原生关联ID不得进入工具输出: {args}: {output}"
            );
        }
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn state_projection_tool_outputs_narrow_to_peer_summary_without_runtime_or_identity() {
        use crate::agents::state_projection::{
            ActivityProjection, AgentProjectionIdentity, AgentStateProjection,
            BackgroundProjection, ChannelHealth, ContextUsage, EvidenceHealth, FieldFact,
            PendingProjection, PendingSlotProjection, ProjectedActivity, ProjectedTurn,
            ProjectionConfidence, ProjectionSource, RuntimeProjection, ScreenActivity,
        };
        let mut tool = tool_with_one_busy();
        crate::agents::state_registry::reconcile_observed_instance(
            &tool.registry,
            "t1",
            "kimi-code",
            Some("42:100"),
        );
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        crate::agents::state_registry::update_registry_cwd(
            &tool.registry,
            "t1",
            root.to_str().unwrap(),
        );
        let (engine, actor) =
            CoordinationEngine::spawn(root.join("work.sqlite3"), "device".into()).unwrap();
        engine.recover().await.unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        let projection = AgentStateProjection {
            identity: AgentProjectionIdentity {
                agent_id: "kimi-code".into(),
                pane_id: "t1".into(),
                generation: Some("must-not-leave-generation".into()),
                writer_epoch: Some("must-not-leave-writer".into()),
            },
            activity: ActivityProjection {
                effective_value: ProjectedActivity::Running,
                native_activity: None,
                screen_activity: ScreenActivity::Active,
                source: Some(ProjectionSource::Screen),
                confidence: Some(ProjectionConfidence::Observed),
                observed_at_ms: Some(1),
                health: EvidenceHealth::Fresh,
                conflict: false,
            },
            turn: ProjectedTurn::Running,
            pending: PendingProjection {
                permission: PendingSlotProjection {
                    count: 2,
                    state: crate::agents::observation::PendingState::ReportedPending,
                    health: EvidenceHealth::Fresh,
                    observed_at_ms: Some(2),
                },
                input: PendingSlotProjection {
                    count: 0,
                    state: crate::agents::observation::PendingState::Unknown,
                    health: EvidenceHealth::Unknown,
                    observed_at_ms: None,
                },
                conflict: false,
            },
            background: BackgroundProjection {
                known_count: 1,
                completeness: crate::agents::observation::BackgroundCompleteness::Partial,
                health: EvidenceHealth::Fresh,
                observed_at_ms: Some(3),
            },
            runtime: RuntimeProjection {
                model: FieldFact::known(
                    "Authorization: Bearer RUNTIME_SECRET".into(),
                    ProjectionSource::Screen,
                    ProjectionConfidence::Observed,
                    1,
                    None,
                    None,
                    EvidenceHealth::Fresh,
                ),
                thinking: FieldFact::unknown(),
                permission: FieldFact::unknown(),
                context: FieldFact::known(
                    ContextUsage {
                        pct: 50,
                        detail: Some("RUNTIME_SECRET_DETAIL".into()),
                    },
                    ProjectionSource::Screen,
                    ProjectionConfidence::Observed,
                    1,
                    None,
                    None,
                    EvidenceHealth::Fresh,
                ),
            },
            compatibility: None,
            channel_health: ChannelHealth {
                screen: EvidenceHealth::Fresh,
                native_hook: EvidenceHealth::Unknown,
            },
            pattern_health: Vec::new(),
        };
        engine
            .set_state_projection_observer(std::sync::Arc::new(move |_| Some(projection.clone())));
        tool.coordination = Some(engine);
        for args in [
            json!({"view":"overview"}),
            json!({"view":"instance","tab_id":"t1"}),
            json!({"view":"project","project_id":project.project_id}),
            json!({"view":"relations","project_id":project.project_id}),
        ] {
            let output = tool
                .execute(
                    args.clone(),
                    crate::llm::tool_registry::dummy_abort_rx(),
                    Locale::ZhCn,
                )
                .await
                .unwrap()
                .output;
            let value: Value = serde_json::from_str(&output).unwrap();
            let state = if args.get("view").and_then(Value::as_str) == Some("instance") {
                value["state_projection"].clone()
            } else if args.get("view").and_then(Value::as_str) == Some("overview") {
                value[0]["state_projection"].clone()
            } else {
                value["instances"][0]["state_projection"].clone()
            };
            assert!(
                !state.is_null(),
                "state_projection 必须出现在视图输出: {args}"
            );
            assert_eq!(state["activity"], "running", "{args}: {state}");
            assert_eq!(state["pending_permission_count"], 2);
            assert_eq!(state["activity_source"], "screen");
            let wire = state.to_string();
            for forbidden in [
                "RUNTIME_SECRET",
                "must-not-leave",
                "writer_epoch",
                "runtime",
                "identity",
            ] {
                assert!(
                    !wire.contains(forbidden),
                    "{forbidden} 不得进入 agent_state 输出: {args}: {wire}"
                );
            }
            assert!(state.get("generation").is_none(), "{args}: {wire}");
        }
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn returns_all_entries_as_json() {
        let tool = tool_with_one_busy();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let out = tool
            .execute(serde_json::json!({}), rx, Locale::ZhCn)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out.output).unwrap();
        assert_eq!(v[0]["tab_id"], "t1");
        assert_eq!(v[0]["agent_id"], "kimi-code");
        assert_eq!(v[0]["state"], "busy");
        assert_eq!(v[0]["excerpt"], "干活");
    }

    #[tokio::test]
    async fn filters_by_tab_id() {
        let tool = tool_with_one_busy();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let out = tool
            .execute(serde_json::json!({ "tab_id": "t-other" }), rx, Locale::ZhCn)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out.output).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 0);
    }

    /// v2.4.0(Task 8 顺手补,Task 5 评审 deferred minor):tab_id 命中的
    /// 正向过滤 —— 恰好 1 条,且 permission / context_pct /
    /// last_event_kind 键在 JSON 里出现(None 序列化为 null,键仍在)。
    #[tokio::test]
    async fn filters_by_tab_id_hit_returns_full_fields() {
        let tool = tool_with_one_busy();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let out = tool
            .execute(serde_json::json!({ "tab_id": "t1" }), rx, Locale::ZhCn)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out.output).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        let obj = arr[0].as_object().unwrap();
        assert_eq!(obj["tab_id"], "t1");
        assert!(obj.contains_key("permission"));
        assert!(obj.contains_key("context_pct"));
        assert_eq!(obj["last_event_kind"], "busy");
    }

    /// Task 9(2026-10-19,spec §5.3):peer 回合的 agent 圈定 ——
    /// `allowed_tabs` 过滤快照,圈定外 tab 不得出现在输出。
    #[tokio::test]
    async fn allowed_tabs_filters_snapshot() {
        let mut tool = tool_with_one_busy(); // t1 / kimi-code
        let registry = tool.registry.clone();
        apply_payload(
            &mut registry.lock(),
            &TuiInteractionPayload {
                kind: "idle",
                tab_id: "t2".into(),
                agent_id: "codex".into(),
                excerpt: "空闲".into(),
                options: Vec::new(),
                status: None,
            },
            SystemTime::now(),
        );
        tool.allowed_tabs = Some(std::collections::HashSet::from(["t1".to_string()]));
        let r = tool
            .execute(
                json!({}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("\"t1\""));
        assert!(!r.output.contains("\"t2\""), "圈定外 tab 不得出现在输出");
    }

    #[tokio::test]
    async fn v2_exposes_full_context_fields() {
        let registry = new_agent_state_registry();
        let mut p = TuiInteractionPayload {
            kind: "waiting",
            tab_id: "t1".into(),
            agent_id: "kimi-code".into(),
            excerpt: "等确认".into(),
            options: vec![crate::pty::interaction_watch::MenuOption {
                key: "1".into(),
                label: "允许".into(),
            }],
            status: Some(crate::pty::interaction_watch::AgentUiStatus {
                model: Some("k3".into()),
                thinking: Some("high".into()),
                permission: Some("Never Ask".into()),
                ..Default::default()
            }),
        };
        apply_payload(&mut registry.lock(), &p, SystemTime::now());
        // ui_status 只由 status_update 边沿写入(state_registry 既有语义,
        // waiting payload 的 status 字段不入注册表),补一条状态栏边沿。
        p.kind = "status_update";
        apply_payload(&mut registry.lock(), &p, SystemTime::now());
        // 再来一条 busy 边沿,台账应有两条(waiting + busy),新→旧。
        p.kind = "busy";
        p.excerpt = "干活".into();
        p.options = Vec::new();
        p.status = None;
        apply_payload(&mut registry.lock(), &p, SystemTime::now());
        crate::agents::state_registry::update_registry_cwd(&registry, "t1", "/Users/x/proj");
        crate::agents::state_registry::replace_pane_projects(
            &registry,
            &[("t1".to_string(), "文档站".to_string())],
        );

        let tool = AgentStateTool {
            registry,
            allowed_tabs: None,
            coordination: None,
            queue: vec![],
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
        };
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let out = tool
            .execute(serde_json::json!({}), rx, Locale::ZhCn)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out.output).unwrap();
        let o = &v[0];
        assert_eq!(o["cwd"], "/Users/x/proj");
        assert_eq!(o["project"], "文档站");
        assert_eq!(o["model"], "k3");
        assert_eq!(o["thinking"], "high");
        // busy 边沿会清 options(既有语义),所以此断言是空数组;
        // waiting 终态的 options 全文断言见下一个用例。
        assert!(o["options"].as_array().unwrap().is_empty());
        let acts = o["activity"].as_array().unwrap();
        assert_eq!(acts.len(), 2);
        assert_eq!(acts[0]["state"], "busy"); // 新→旧
        assert_eq!(acts[0]["excerpt"], "干活");
        assert_eq!(acts[1]["state"], "waiting");
        assert!(acts[0]["minutes_ago"].is_number());
    }

    #[tokio::test]
    async fn v2_waiting_entry_exposes_options_full_text() {
        let registry = new_agent_state_registry();
        let p = TuiInteractionPayload {
            kind: "waiting",
            tab_id: "t1".into(),
            agent_id: "kimi-code".into(),
            excerpt: "等确认".into(),
            options: vec![
                crate::pty::interaction_watch::MenuOption {
                    key: "1".into(),
                    label: "允许".into(),
                },
                crate::pty::interaction_watch::MenuOption {
                    key: "2".into(),
                    label: "拒绝".into(),
                },
            ],
            status: None,
        };
        apply_payload(&mut registry.lock(), &p, SystemTime::now());
        let tool = AgentStateTool {
            registry,
            allowed_tabs: None,
            coordination: None,
            queue: vec![],
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
        };
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let out = tool
            .execute(serde_json::json!({}), rx, Locale::ZhCn)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out.output).unwrap();
        let opts = v[0]["options"].as_array().unwrap();
        assert_eq!(opts.len(), 2);
        assert_eq!(opts[1]["key"], "2");
        assert_eq!(opts[1]["label"], "拒绝");
    }

    // ─── 本地化(2026-10-06):en 描述/schema 锁定;execute 输出是
    //     JSON 数据(英文键),无 locale 分支 ───

    #[test]
    fn description_and_schema_follow_locale() {
        let tool = tool_with_one_busy();
        let zh = tool.description(Locale::ZhCn);
        assert!(zh.contains("实时状态"), "{zh}");
        assert!(zh.contains("state=exited"), "{zh}");
        let en = tool.description(Locale::En);
        assert!(en.contains("real-time status"), "{en}");
        assert!(en.contains("agent_report"), "{en}");
        assert!(en.contains("state=exited"), "{en}");
        assert!(!en.contains("实时状态"), "en 不得混入中文: {en}");
        assert_eq!(
            tool.parameters_schema(Locale::ZhCn)["properties"]["tab_id"]["description"],
            "只看指定 tab;缺省返回全部"
        );
        assert_eq!(
            tool.parameters_schema(Locale::En)["properties"]["tab_id"]["description"],
            "only the given tab; omit to return all"
        );
    }

    #[tokio::test]
    async fn overview_uses_strong_instance_projection() {
        let mut tool = tool_with_one_busy();
        crate::agents::state_registry::reconcile_observed_instance(
            &tool.registry,
            "t1",
            "kimi-code",
            Some("42:1700000000"),
        );
        let directory = tempfile::tempdir().expect("tempdir");
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        engine.recover().await.expect("recover");
        tool.coordination = Some(engine);
        let out = tool
            .execute(
                json!({"view": "overview"}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("overview");
        let value: Value = serde_json::from_str(&out.output).expect("json");
        assert_eq!(value[0]["presence"], "alive");
        assert_eq!(value[0]["activity"], "busy");
        assert_eq!(value[0]["task_health"], "unknown");
        assert_eq!(value[0]["instance"]["generation"], "42:1700000000");
        let by_identity = tool
            .execute(
                json!({
                    "view": "instance",
                    "instance": {
                        "device_id": "device-a",
                        "pane_id": "t1",
                        "agent_id": "kimi-code",
                        "generation": "42:1700000000",
                        "native_session_id": null
                    }
                }),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("instance by identity");
        let by_identity: Value = serde_json::from_str(&by_identity.output).expect("json");
        assert_eq!(by_identity["tab_id"], "t1");
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn peer_project_view_is_limited_to_scoped_instances() {
        let registry = crate::agents::state_registry::new_agent_state_registry();
        for tab in ["t1", "t2"] {
            apply_payload(
                &mut registry.lock(),
                &TuiInteractionPayload {
                    kind: "busy",
                    tab_id: tab.into(),
                    agent_id: "claude".into(),
                    excerpt: "working".into(),
                    options: vec![],
                    status: None,
                },
                SystemTime::now(),
            );
            crate::agents::state_registry::reconcile_observed_instance(
                &registry,
                tab,
                "claude",
                Some("42:1700000000"),
            );
        }
        let directory = tempfile::tempdir().expect("tempdir");
        let root_a = directory.path().join("a");
        let root_b = directory.path().join("b");
        std::fs::create_dir(&root_a).expect("a");
        std::fs::create_dir(&root_b).expect("b");
        let root_a = root_a.canonicalize().expect("canonical a");
        let root_b = root_b.canonicalize().expect("canonical b");
        crate::agents::state_registry::update_registry_cwd(
            &registry,
            "t1",
            root_a.to_str().unwrap(),
        );
        crate::agents::state_registry::update_registry_cwd(
            &registry,
            "t2",
            root_b.to_str().unwrap(),
        );
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        engine.recover().await.expect("recover");
        let project_a = engine.ensure_project(&root_a).await.expect("project a");
        let project_b = engine.ensure_project(&root_b).await.expect("project b");
        let tool = AgentStateTool {
            registry,
            allowed_tabs: Some(std::collections::HashSet::from(["t1".to_string()])),
            coordination: Some(engine),
            queue: vec![],
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
        };
        let error = tool
            .execute(
                json!({"view": "project", "project_id": project_b.project_id}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect_err("outside scope");
        assert!(
            matches!(error, ToolError::TargetNotFound(message) if message == "unknown_project")
        );
        let allowed = tool
            .execute(
                json!({"view": "project", "project_id": project_a.project_id}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("inside scope");
        let allowed: Value = serde_json::from_str(&allowed.output).expect("json");
        assert_eq!(allowed["instances"].as_array().unwrap().len(), 1);
        assert_eq!(allowed["instances"][0]["tab_id"], "t1");
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn work_view_is_read_only_and_peer_scoped() {
        let registry = crate::agents::state_registry::new_agent_state_registry();
        // 先建立可准入的空闲实例，再检验只读投影的项目隔离。
        for tab in ["t1", "t2"] {
            apply_payload(
                &mut registry.lock(),
                &TuiInteractionPayload {
                    kind: "idle",
                    tab_id: tab.into(),
                    agent_id: "claude-code".into(),
                    excerpt: "ready".into(),
                    options: vec![],
                    status: None,
                },
                SystemTime::now(),
            );
            crate::agents::state_registry::reconcile_observed_instance(
                &registry,
                tab,
                "claude-code",
                Some("42:1700000000"),
            );
        }
        let directory = tempfile::tempdir().expect("tempdir");
        let root_a = directory.path().join("a");
        let root_b = directory.path().join("b");
        std::fs::create_dir(&root_a).expect("a");
        std::fs::create_dir(&root_b).expect("b");
        let root_a = root_a.canonicalize().expect("canonical a");
        let root_b = root_b.canonicalize().expect("canonical b");
        crate::agents::state_registry::update_registry_cwd(
            &registry,
            "t1",
            root_a.to_str().unwrap(),
        );
        crate::agents::state_registry::update_registry_cwd(
            &registry,
            "t2",
            root_b.to_str().unwrap(),
        );
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        engine.recover().await.expect("recover");
        let project_a = engine.ensure_project(&root_a).await.expect("project a");
        let project_b = engine.ensure_project(&root_b).await.expect("project b");
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .expect("begin");
        engine.cutover_complete(1).await.expect("complete");
        let mut accepted = Vec::new();
        for (project, goal) in [(&project_a, "visible work"), (&project_b, "hidden work")] {
            engine
                .enroll_project(
                    project.clone(),
                    "claude-code",
                    project.revision,
                    None,
                    false,
                    vec![],
                )
                .await
                .expect("enroll");
            let (_, item) = engine
                .accept_work(crate::coordination::engine::AcceptWorkInput {
                    project_id: project.project_id.clone(),
                    goal_summary: goal.into(),
                    acceptance_criteria: vec![crate::coordination::work::AcceptanceCriterion::new(
                        "test", "green",
                    )
                    .expect("criterion")],
                    inputs: vec![],
                    declared_write_scope: vec![],
                    required_resources: vec![],
                    action_scope: vec![crate::coordination::work::ActionScope::Dispatch],
                    resource_scope: vec![],
                    policy_version: engine
                        .store()
                        .proactivity_policy()
                        .await
                        .unwrap()
                        .policy_version,
                    expected_writer_epoch: 1,
                })
                .await
                .expect("accept");
            accepted.push(item);
        }
        let dispatch = engine
            .dispatch_work(
                &accepted[0].work_item_id,
                AgentInstanceKey {
                    device_id: "device-a".into(),
                    pane_id: "t1".into(),
                    agent_id: "claude-code".into(),
                    generation: "42:1700000000".into(),
                    native_session_id: None,
                },
                1,
                1,
                &registry,
            )
            .await
            .expect("dispatch");
        assert_eq!(
            dispatch.reservation.state,
            crate::coordination::execution::ReservationState::Accepted,
            "work-view fixture requires an accepted dispatch: {dispatch:?}"
        );
        let tool = AgentStateTool {
            registry,
            allowed_tabs: Some(std::collections::HashSet::from(["t1".to_string()])),
            coordination: Some(engine),
            queue: vec![],
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
        };
        let output = tool
            .execute(
                json!({"view": "work"}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("work list");
        let value: Value = serde_json::from_str(&output.output).expect("json");
        assert_eq!(value["authority"]["authority"], "coordination");
        assert_eq!(value["items"].as_array().unwrap().len(), 1);
        assert_eq!(value["items"][0]["goal_summary"], "visible work");
        assert_eq!(value["items"][0]["work_item_id"], accepted[0].work_item_id);
        assert_eq!(value["items"][0]["project_id"], project_a.project_id);
        let listed_id = value["items"][0]["work_item_id"].as_str().unwrap();
        let detail = tool
            .execute(
                json!({"view":"work", "work_item_id":listed_id}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("listed generated ID must be reusable for get");
        let detail: Value = serde_json::from_str(&detail.output).unwrap();
        assert_eq!(detail["item"]["work_item_id"], accepted[0].work_item_id);
        assert_eq!(value["items"][0]["assignment"]["state"], "pending");
        assert_eq!(value["items"][0]["claim"]["occupancy"], "held");
        assert!(!output.output.contains("hidden work"));
        let hidden = tool
            .execute(
                json!({"view": "work", "work_item_id": accepted[1].work_item_id}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect_err("out of scope");
        assert!(
            matches!(hidden, ToolError::TargetNotFound(message) if message == "unknown_work_item")
        );
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn unsupported_view_is_a_fixed_error_even_without_engine() {
        let tool = tool_with_one_busy();
        let error = tool
            .execute(
                json!({"view": "not_a_view"}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect_err("unsupported");
        assert!(matches!(error, ToolError::InvalidArgs(message) if message == "unsupported_view"));
    }

    #[tokio::test]
    async fn capabilities_view_reports_permission_blocked_skill_without_body() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().join("project");
        std::fs::create_dir_all(root.join(".claude/skills/review")).expect("skill dir");
        std::fs::write(
            root.join(".claude/skills/review/SKILL.md"),
            "---\nname: review\ndescription: review code\nallowed-tools: Write\n---\nSECRET SKILL BODY",
        )
        .expect("skill");
        let root = root.canonicalize().expect("canonical");
        let registry = crate::agents::state_registry::new_agent_state_registry();
        apply_payload(
            &mut registry.lock(),
            &TuiInteractionPayload {
                kind: "busy",
                tab_id: "t1".into(),
                agent_id: "claude-code".into(),
                excerpt: "working".into(),
                options: vec![],
                status: None,
            },
            SystemTime::now(),
        );
        crate::agents::state_registry::reconcile_observed_instance(
            &registry,
            "t1",
            "claude-code",
            Some("42:1700000000"),
        );
        crate::agents::state_registry::update_registry_cwd(&registry, "t1", root.to_str().unwrap());
        registry
            .lock()
            .get_mut("t1")
            .unwrap()
            .coordination_facts
            .actual_permission = Some(crate::coordination::model::Fact {
            value: "Plan".into(),
            source: "verified_runtime".into(),
            observed_at: chrono::Utc::now(),
            generation: Some("42:1700000000".into()),
            confidence: crate::coordination::model::FactConfidence::Verified,
            stale_after: None,
        });
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        engine.configure_home(directory.path());
        engine.recover().await.expect("recover");
        let project = engine.ensure_project(&root).await.expect("project");
        engine
            .enroll_project(
                project.clone(),
                "claude-code",
                project.revision,
                None,
                false,
                vec![],
            )
            .await
            .expect("enroll");
        let tool = AgentStateTool {
            registry,
            allowed_tabs: None,
            coordination: Some(engine),
            queue: vec![],
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
        };
        let out = tool
            .execute(
                json!({"view": "capabilities", "tab_id": "t1"}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("capabilities");
        assert!(out.output.contains("permission_denied"), "{}", out.output);
        assert!(out.output.contains("review"));
        assert!(!out.output.contains("SECRET SKILL BODY"));
        let relations = tool
            .execute(
                json!({"view": "relations", "project_id": project.project_id}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("relations");
        assert!(relations.output.contains("\"project\""));
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn peer_relations_never_expose_out_of_scope_projects() {
        let registry = crate::agents::state_registry::new_agent_state_registry();
        for tab in ["t1", "t2"] {
            apply_payload(
                &mut registry.lock(),
                &TuiInteractionPayload {
                    kind: "idle",
                    tab_id: tab.into(),
                    agent_id: "claude".into(),
                    excerpt: "idle".into(),
                    options: vec![],
                    status: None,
                },
                SystemTime::now(),
            );
            crate::agents::state_registry::reconcile_observed_instance(
                &registry,
                tab,
                "claude",
                Some("42:1700000000"),
            );
        }
        let directory = tempfile::tempdir().expect("tempdir");
        let root_a = directory.path().join("a");
        let root_b = root_a.join("b");
        std::fs::create_dir_all(&root_b).expect("b");
        let root_a = root_a.canonicalize().expect("canonical a");
        let root_b = root_b.canonicalize().expect("canonical b");
        crate::agents::state_registry::update_registry_cwd(
            &registry,
            "t1",
            root_a.to_str().unwrap(),
        );
        crate::agents::state_registry::update_registry_cwd(
            &registry,
            "t2",
            root_b.to_str().unwrap(),
        );
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        engine.recover().await.expect("recover");
        let project_a = engine.ensure_project(&root_a).await.expect("project a");
        engine.ensure_project(&root_b).await.expect("project b");
        let tool = AgentStateTool {
            registry,
            allowed_tabs: Some(std::collections::HashSet::from(["t1".to_string()])),
            coordination: Some(engine),
            queue: vec![],
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
        };
        let out = tool
            .execute(
                json!({"view": "relations", "project_id": project_a.project_id}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("relations");
        let value: Value = serde_json::from_str(&out.output).expect("json");
        assert!(
            value["relations"].as_array().unwrap().is_empty(),
            "圈定外项目的关系不得出现: {}",
            out.output
        );
        assert!(value["instances"]
            .as_array()
            .unwrap()
            .iter()
            .all(|instance| instance["tab_id"] == "t1"));
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn capabilities_view_requires_enrollment() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().join("project");
        std::fs::create_dir(&root).expect("project");
        let root = root.canonicalize().expect("canonical");
        let registry = crate::agents::state_registry::new_agent_state_registry();
        apply_payload(
            &mut registry.lock(),
            &TuiInteractionPayload {
                kind: "idle",
                tab_id: "t1".into(),
                agent_id: "codex".into(),
                excerpt: "idle".into(),
                options: vec![],
                status: None,
            },
            SystemTime::now(),
        );
        crate::agents::state_registry::reconcile_observed_instance(
            &registry,
            "t1",
            "codex",
            Some("42:1700000000"),
        );
        crate::agents::state_registry::update_registry_cwd(&registry, "t1", root.to_str().unwrap());
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        engine.configure_home(directory.path());
        engine.recover().await.expect("recover");
        engine.ensure_project(&root).await.expect("project");
        let tool = AgentStateTool {
            registry,
            allowed_tabs: None,
            coordination: Some(engine),
            queue: vec![],
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
        };
        let error = tool
            .execute(
                json!({"view": "capabilities", "tab_id": "t1"}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect_err("not enrolled");
        assert!(
            matches!(error, ToolError::Execution(message) if message == "project_not_enrolled")
        );
        actor.shutdown().await.expect("shutdown");
    }

    struct StubAgentStateBridge {
        self_id: String,
        entries: Vec<crate::remote::peer_agent_access::RemoteAgentEntry>,
    }

    #[async_trait::async_trait]
    impl RemoteAgentBridge for StubAgentStateBridge {
        fn self_device_id(&self) -> Option<String> {
            Some(self.self_id.clone())
        }
        fn list_agents(
            &self,
            device_id: Option<&str>,
        ) -> Vec<crate::remote::peer_agent_access::RemoteAgentEntry> {
            self.entries
                .iter()
                .filter(|entry| device_id.is_none_or(|id| entry.device_id == id))
                .cloned()
                .collect()
        }
        fn resolve_remote(
            &self,
            _pane_id: &str,
            _device_id: Option<&str>,
        ) -> crate::remote::peer_agent_access::TargetResolution {
            crate::remote::peer_agent_access::TargetResolution::NotFound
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
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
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
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
        }
        async fn write_input(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _input: crate::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<
            crate::remote::peer_agent_access::RemoteWriteOutcome,
            crate::remote::peer_protocol::PeerErrorCode,
        > {
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
        }
        async fn answer_menu(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), crate::remote::peer_protocol::PeerErrorCode> {
            Err(crate::remote::peer_protocol::PeerErrorCode::BadRequest)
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
            Err("unsupported".into())
        }
    }

    #[tokio::test]
    async fn coordination_views_fail_closed_on_colliding_local_and_remote_tab_id() {
        use crate::agents::state_registry::AgentRunState;
        use crate::remote::peer_agent_access::RemoteAgentEntry;

        let local_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let remote_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let email = "alice@example.com";

        let baseline = scrub_text(&format!("{secret} {email}"), ScrubLevel::Strict);
        assert!(baseline.text.contains("[REDACTED:anthropic-key]"));
        assert!(baseline.text.contains("[REDACTED:email]"));

        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().join("project-colliding");
        std::fs::create_dir_all(&root).expect("mkdir");
        let registry = new_agent_state_registry();
        crate::agents::state_registry::apply_payload(
            &mut registry.lock(),
            &TuiInteractionPayload {
                kind: "idle",
                tab_id: "t1".into(),
                agent_id: "claude-code".into(),
                excerpt: "ready".into(),
                options: Vec::new(),
                status: None,
            },
            SystemTime::now(),
        );
        crate::agents::state_registry::update_registry_cwd(&registry, "t1", root.to_str().unwrap());
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            local_dev.into(),
        )
        .expect("engine");
        engine.configure_home(directory.path());
        engine.recover().await.expect("recover");
        let project = engine.ensure_project(&root).await.expect("project");
        engine
            .enroll_project(
                project.clone(),
                "claude-code",
                project.revision,
                None,
                false,
                vec![],
            )
            .await
            .expect("enroll");

        let bridge = Arc::new(StubAgentStateBridge {
            self_id: local_dev.into(),
            entries: vec![RemoteAgentEntry {
                device_id: remote_dev.into(),
                device_name: format!("Colliding Mac {secret} {email}"),
                pane_id: "t1".into(),
                agent_id: "claude-code".into(),
                generation: "gen-remote".into(),
                state: AgentRunState::Busy,
                access_mode: PeerAccessMode::Control,
                excerpt: "remote busy".into(),
                cwd: Some("/srv/remote".into()),
                project: Some("coop".into()),
                repo_key: None,
                git_branch: None,
                instance_number: Some(1),
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: None,
                updated_at_ms: 0,
            }],
        });

        let tool = AgentStateTool {
            registry,
            allowed_tabs: None,
            coordination: Some(engine),
            queue: vec![],
            remote_bridge: Some(bridge),
            strict_scrub: true,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
        };

        // 不传 device_id：本机 + 远端同 pane_id("t1") 碰撞，必须 fail-closed 报错并脱敏远端设备名
        for view in ["instance", "capabilities"] {
            let err = tool
                .execute(
                    json!({"view": view, "tab_id": "t1"}),
                    crate::llm::tool_registry::dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap_err();
            match err {
                ToolError::InvalidArgs(msg) => {
                    assert!(msg.contains("ambiguous"), "{view}: {msg}");
                    assert!(!msg.contains(secret), "{view}: {msg}");
                    assert!(!msg.contains("sk-ant-api03"), "{view}: {msg}");
                    assert!(!msg.contains(email), "{view}: {msg}");
                    assert!(msg.contains("[REDACTED:anthropic-key]"), "{view}: {msg}");
                    assert!(msg.contains("[REDACTED:email]"), "{view}: {msg}");
                    assert!(msg.contains(local_dev), "{view}: {msg}");
                    assert!(msg.contains(remote_dev), "{view}: {msg}");
                }
                other => panic!("{view} 碰撞必须返回 InvalidArgs，实际得到: {other:?}"),
            }
        }

        // 显式传本机 device_id 消歧后，正常返回本机 instance 视图
        let local_out = tool
            .execute(
                json!({"view": "instance", "tab_id": "t1", "device_id": local_dev}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::En,
            )
            .await
            .expect("explicit local device_id should succeed");
        let parsed: Value = serde_json::from_str(&local_out.output).unwrap();
        assert_eq!(parsed["tab_id"], "t1");

        // 显式传远端 device_id，仍明确拒绝远程 coordination
        let remote_err = tool
            .execute(
                json!({"view": "instance", "tab_id": "t1", "device_id": remote_dev}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            remote_err,
            ToolError::Execution(ref s) if s == "remote_coordination_unsupported"
        ));

        drop(tool);
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn default_and_overview_views_fail_closed_on_same_pane_collision() {
        use crate::agents::state_registry::AgentRunState;
        use crate::remote::peer_agent_access::RemoteAgentEntry;

        let local_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let remote_dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let remote_dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAC";
        let secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let email = "alice@example.com";

        let baseline = scrub_text(&format!("{secret} {email}"), ScrubLevel::Strict);
        assert!(baseline.text.contains("[REDACTED:anthropic-key]"));
        assert!(baseline.text.contains("[REDACTED:email]"));

        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().join("project-collision-all-modes");
        std::fs::create_dir_all(&root).expect("mkdir");
        let registry = new_agent_state_registry();
        for (pane, agent) in [
            ("t1", "claude-code"),
            ("t-local-only", "codex"),
            ("t-agy", crate::agents::catalog::ANTIGRAVITY_CLI_ID),
        ] {
            crate::agents::state_registry::apply_payload(
                &mut registry.lock(),
                &TuiInteractionPayload {
                    kind: "idle",
                    tab_id: pane.into(),
                    agent_id: agent.into(),
                    excerpt: "ready".into(),
                    options: Vec::new(),
                    status: None,
                },
                SystemTime::now(),
            );
            crate::agents::state_registry::update_registry_cwd(
                &registry,
                pane,
                root.to_str().unwrap(),
            );
        }

        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            local_dev.into(),
        )
        .expect("engine");
        engine.configure_home(directory.path());
        engine.recover().await.expect("recover");
        let project = engine.ensure_project(&root).await.expect("project");
        engine
            .enroll_project(
                project.clone(),
                "claude-code",
                project.revision,
                None,
                false,
                vec![],
            )
            .await
            .expect("enroll");

        let make_remote = |dev_id: &str, dev_name: &str, pane_id: &str| RemoteAgentEntry {
            device_id: dev_id.into(),
            device_name: dev_name.into(),
            pane_id: pane_id.into(),
            agent_id: "claude-code".into(),
            generation: "gen-remote".into(),
            state: AgentRunState::Busy,
            access_mode: PeerAccessMode::Control,
            excerpt: "remote busy".into(),
            cwd: Some("/srv/remote".into()),
            project: Some("coop".into()),
            repo_key: None,
            git_branch: None,
            instance_number: Some(1),
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
            updated_at_ms: 0,
        };

        let bridge = Arc::new(StubAgentStateBridge {
            self_id: local_dev.into(),
            entries: vec![
                make_remote(remote_dev_a, &format!("Studio {secret}"), "t1"),
                make_remote(remote_dev_b, &format!("Laptop {email}"), "t1"),
                make_remote(remote_dev_a, &format!("Studio {secret}"), "r-two"),
                make_remote(remote_dev_b, &format!("Laptop {email}"), "r-two"),
                make_remote(remote_dev_a, &format!("Studio {secret}"), "r-single"),
                // t-agy 在本机是只读可见的 AGY，因此同名远端条目未传 device_id 时同样触发消歧
                make_remote(remote_dev_a, &format!("Studio {secret}"), "t-agy"),
            ],
        });

        let tool = AgentStateTool {
            registry,
            allowed_tabs: None,
            coordination: Some(engine),
            queue: vec![],
            remote_bridge: Some(bridge),
            strict_scrub: true,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
        };

        let assert_ambiguous_err =
            |err: ToolError, expect_local: bool, expect_remote_b: bool| match err {
                ToolError::InvalidArgs(msg) => {
                    assert!(msg.contains("ambiguous"), "{msg}");
                    assert!(!msg.contains(secret), "{msg}");
                    assert!(!msg.contains("sk-ant-api03"), "{msg}");
                    assert!(!msg.contains(email), "{msg}");
                    assert!(msg.contains("[REDACTED:anthropic-key]"), "{msg}");
                    assert!(msg.contains(remote_dev_a), "{msg}");
                    if expect_remote_b {
                        assert!(msg.contains("[REDACTED:email]"), "{msg}");
                        assert!(msg.contains(remote_dev_b), "{msg}");
                    }
                    if expect_local {
                        assert!(msg.contains(local_dev), "{msg}");
                    }
                }
                other => panic!("expected InvalidArgs, got {other:?}"),
            };

        for base_args in [json!({}), json!({"view": "overview"})] {
            // 1) 本机 + 远端同 tab_id("t1" / "t-agy") 未传 device_id -> fail-closed
            for colliding in ["t1", "t-agy"] {
                let mut local_remote_args = base_args.clone();
                local_remote_args["tab_id"] = json!(colliding);
                let err = tool
                    .execute(
                        local_remote_args,
                        crate::llm::tool_registry::dummy_abort_rx(),
                        Locale::En,
                    )
                    .await
                    .unwrap_err();
                assert_ambiguous_err(err, true, colliding == "t1");
            }

            // 2) 两台远端同 tab_id("r-two") 未传 device_id -> fail-closed
            let mut multi_remote_args = base_args.clone();
            multi_remote_args["tab_id"] = json!("r-two");
            let err2 = tool
                .execute(
                    multi_remote_args,
                    crate::llm::tool_registry::dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap_err();
            assert_ambiguous_err(err2, false, true);

            // 3) 显式传 device_id 消歧后，只返回该设备条目
            for (tab, dev, expected_mode) in [
                ("t1", local_dev, "local"),
                ("t1", remote_dev_a, "control"),
                ("t1", remote_dev_b, "control"),
                ("t-agy", local_dev, "local_read_only"),
                ("t-agy", remote_dev_a, "control"),
                ("r-two", remote_dev_a, "control"),
            ] {
                let mut disambig = base_args.clone();
                disambig["tab_id"] = json!(tab);
                disambig["device_id"] = json!(dev);
                let res = tool
                    .execute(
                        disambig,
                        crate::llm::tool_registry::dummy_abort_rx(),
                        Locale::En,
                    )
                    .await
                    .expect("explicit device_id should succeed");
                let items: Vec<Value> = serde_json::from_str(&res.output).unwrap();
                assert_eq!(items.len(), 1, "{base_args} {tab} {dev}: {}", res.output);
                assert_eq!(items[0]["tab_id"], tab);
                assert_eq!(items[0]["device_id"], dev);
                assert_eq!(items[0]["access_mode"], expected_mode);
            }

            // 4) 无碰撞单远端 / 单本机，不传 device_id 保持正常返回
            for (tab, expected_dev) in [("r-single", remote_dev_a), ("t-local-only", local_dev)] {
                let mut single_args = base_args.clone();
                single_args["tab_id"] = json!(tab);
                let res = tool
                    .execute(
                        single_args,
                        crate::llm::tool_registry::dummy_abort_rx(),
                        Locale::En,
                    )
                    .await
                    .expect("unambiguous tab_id should succeed");
                let items: Vec<Value> = serde_json::from_str(&res.output).unwrap();
                assert_eq!(items.len(), 1, "{base_args} {tab}: {}", res.output);
                assert_eq!(items[0]["tab_id"], tab);
                assert_eq!(items[0]["device_id"], expected_dev);
            }
        }

        drop(tool);
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn default_view_merges_remote_filters_by_device_and_omits_generation() {
        use crate::agents::state_registry::AgentRunState;
        use crate::remote::peer_agent_access::RemoteAgentEntry;

        let local_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let remote_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let api_secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let email = "alice@example.com";

        // 正向基线：Minimal 命中 Tier-0 key 但放过 email；Strict 同时命中两者
        let base_key = scrub_text(api_secret, ScrubLevel::Minimal);
        assert!(base_key.text.contains("[REDACTED:anthropic-key]"));
        let base_email_min = scrub_text(email, ScrubLevel::Minimal);
        assert!(!base_email_min.had_redactions);
        let base_email_strict = scrub_text(email, ScrubLevel::Strict);
        assert!(base_email_strict.text.contains("[REDACTED:email]"));

        let mut tool = tool_with_one_busy();
        *tool.scrub_level.lock().await = ScrubLevel::Minimal;
        tool.strict_scrub = false;
        tool.remote_bridge = Some(Arc::new(StubAgentStateBridge {
            self_id: local_dev.into(),
            entries: vec![
                RemoteAgentEntry {
                    device_id: remote_dev.into(),
                    device_name: "Remote Mini".into(),
                    pane_id: "r-1".into(),
                    agent_id: "claude-code".into(),
                    generation: "secret-generation-xyz".into(),
                    state: AgentRunState::Waiting,
                    access_mode: PeerAccessMode::Control,
                    excerpt: format!("token={api_secret} owner={email}"),
                    cwd: Some("/Users/remote/app".into()),
                    project: Some("coop".into()),
                    repo_key: None,
                    git_branch: None,
                    instance_number: Some(1),
                    options: vec![],
                    waiting_token: Some("wt-1".into()),
                    status: None,
                    native_observation: None,
                    state_projection: None,
                    updated_at_ms: 0,
                },
                RemoteAgentEntry {
                    device_id: remote_dev.into(),
                    device_name: "Remote Mini".into(),
                    pane_id: "r-agy".into(),
                    agent_id: crate::agents::catalog::ANTIGRAVITY_CLI_ID.into(),
                    generation: "gen-agy".into(),
                    state: AgentRunState::Running,
                    access_mode: PeerAccessMode::Control,
                    excerpt: "hidden".into(),
                    cwd: None,
                    project: None,
                    repo_key: None,
                    git_branch: None,
                    instance_number: None,
                    options: vec![],
                    waiting_token: None,
                    status: None,
                    native_observation: None,
                    state_projection: None,
                    updated_at_ms: 0,
                },
                RemoteAgentEntry {
                    device_id: remote_dev.into(),
                    device_name: "Remote Mini".into(),
                    pane_id: "r-exited".into(),
                    agent_id: "codex".into(),
                    generation: "gen-exit".into(),
                    state: AgentRunState::Exited,
                    access_mode: PeerAccessMode::Observe,
                    excerpt: "gone".into(),
                    cwd: None,
                    project: None,
                    repo_key: None,
                    git_branch: None,
                    instance_number: None,
                    options: vec![],
                    waiting_token: None,
                    status: None,
                    native_observation: None,
                    state_projection: None,
                    updated_at_ms: 0,
                },
            ],
        }));

        // 对照（local=Minimal + strict_scrub=false）：Tier-0 API key 仍必须脱敏，Strict-only email 保持明文以验证后续 Strict 升级生效
        let min_out = tool
            .execute(
                json!({}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("minimal list");
        assert!(
            !min_out.output.contains(api_secret) && !min_out.output.contains("sk-ant-api03"),
            "即使 strict_scrub=false 也不得跳过 Tier-0 脱敏: {}",
            min_out.output
        );
        assert!(min_out.output.contains("[REDACTED:anthropic-key]"));
        assert!(min_out.output.contains(email));

        tool.strict_scrub = true;
        let out = tool
            .execute(
                json!({}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("merged list");
        let items: Vec<Value> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(items.len(), 2, "本机 + 1 条有效远程: {}", out.output);
        assert!(
            !out.output.contains("secret-generation-xyz"),
            "不得泄露 generation"
        );
        assert!(!out.output.contains("r-agy") && !out.output.contains("r-exited"));
        assert!(
            !out.output.contains(api_secret) && !out.output.contains("sk-ant-api03"),
            "strict_scrub 应脱敏精确注入的 API key: {}",
            out.output
        );
        assert!(
            !out.output.contains(email),
            "strict_scrub 应脱敏 Strict-only email: {}",
            out.output
        );
        let remote_item = items.iter().find(|i| i["tab_id"] == "r-1").unwrap();
        let excerpt_str = remote_item["excerpt"].as_str().unwrap();
        assert!(
            excerpt_str.contains("[REDACTED:anthropic-key]"),
            "{excerpt_str}"
        );
        assert!(excerpt_str.contains("[REDACTED:email]"), "{excerpt_str}");
        assert_eq!(remote_item["device_id"], remote_dev);
        assert_eq!(remote_item["device_name"], "Remote Mini");
        assert_eq!(remote_item["access_mode"], "control");
        assert!(remote_item.get("generation").is_none());

        // 按 remote device_id 筛选只返回远程实例
        let filtered = tool
            .execute(
                json!({"device_id": remote_dev}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        let f_items: Vec<Value> = serde_json::from_str(&filtered.output).unwrap();
        assert_eq!(f_items.len(), 1);
        assert_eq!(f_items[0]["tab_id"], "r-1");

        // 按本机 device_id 筛选只返回本机实例
        let local_only = tool
            .execute(
                json!({"device_id": local_dev}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        let l_items: Vec<Value> = serde_json::from_str(&local_only.output).unwrap();
        assert_eq!(l_items.len(), 1);
        assert_eq!(l_items[0]["tab_id"], "t1");
        assert_eq!(l_items[0]["device_id"], local_dev);

        // remote_projects 已移除
        let err = tool
            .execute(
                json!({"view": "remote_projects"}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect_err("remote_projects must be removed");
        assert!(matches!(err, ToolError::InvalidArgs(msg) if msg == "unsupported_view"));

        // 远程设备调用协调专用 view 明确拒绝
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite3"), local_dev.into())
                .unwrap();
        engine.recover().await.unwrap();
        tool.coordination = Some(engine);
        let coord_err = tool
            .execute(
                json!({"view": "work", "device_id": remote_dev}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect_err("coordination view on remote device must reject");
        assert!(
            matches!(coord_err, ToolError::Execution(m) if m == "remote_coordination_unsupported")
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn remote_items_scrub_all_fields_at_local_level_when_strict_scrub_is_false() {
        use crate::agents::state_registry::AgentRunState;
        use crate::pty::interaction_watch::{AgentUiStatus, MenuOption};
        use crate::remote::peer_agent_access::RemoteAgentEntry;

        let local_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let remote_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let api_secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let email = "alice@example.com";

        let base_key = scrub_text(api_secret, ScrubLevel::Minimal);
        assert!(base_key.text.contains("[REDACTED:anthropic-key]"));
        let base_email_min = scrub_text(email, ScrubLevel::Minimal);
        assert!(!base_email_min.had_redactions);
        let base_email_strict = scrub_text(email, ScrubLevel::Strict);
        assert!(base_email_strict.text.contains("[REDACTED:email]"));

        let mut tool = tool_with_one_busy();
        tool.strict_scrub = false;
        *tool.scrub_level.lock().await = ScrubLevel::Minimal;
        tool.remote_bridge = Some(Arc::new(StubAgentStateBridge {
            self_id: local_dev.into(),
            entries: vec![RemoteAgentEntry {
                device_id: remote_dev.into(),
                device_name: format!("Desktop {api_secret} {email}"),
                pane_id: "r-desktop".into(),
                agent_id: "claude-code".into(),
                generation: "gen-desktop".into(),
                state: AgentRunState::Waiting,
                access_mode: PeerAccessMode::Control,
                excerpt: format!("ex {api_secret} {email}"),
                cwd: Some(format!("/srv/{api_secret}/{email}")),
                project: Some(format!("proj {api_secret} {email}")),
                repo_key: None,
                git_branch: None,
                instance_number: Some(1),
                options: vec![MenuOption {
                    key: "1".into(),
                    label: format!("opt {api_secret} {email}"),
                }],
                waiting_token: Some("wt-1".into()),
                status: Some(AgentUiStatus {
                    model: Some(format!("model {api_secret} {email}")),
                    thinking: Some(format!("think {api_secret} {email}")),
                    permission: Some(format!("perm {api_secret} {email}")),
                    context_pct: Some(50),
                    context_detail: None,
                }),
                native_observation: None,
                state_projection: None,
                updated_at_ms: 0,
            }],
        }));

        // 1. 普通桌面会话（strict_scrub=false，local_level=Minimal）：全部远端字段必须脱敏 Tier-0 secret；email 按 Minimal 保留作正向基线
        let min_out = tool
            .execute(
                json!({"device_id": remote_dev}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::En,
            )
            .await
            .expect("non-strict minimal list");
        let min_items: Vec<Value> = serde_json::from_str(&min_out.output).unwrap();
        let min_item = &min_items[0];
        for field in [
            min_item["device_name"].as_str().unwrap(),
            min_item["excerpt"].as_str().unwrap(),
            min_item["cwd"].as_str().unwrap(),
            min_item["project"].as_str().unwrap(),
            min_item["model"].as_str().unwrap(),
            min_item["thinking"].as_str().unwrap(),
            min_item["permission"].as_str().unwrap(),
            min_item["options"][0]["label"].as_str().unwrap(),
        ] {
            assert!(
                !field.contains(api_secret) && !field.contains("sk-ant-api03"),
                "strict_scrub=false 仍必须脱敏 Tier-0 secret: {field}"
            );
            assert!(
                field.contains("[REDACTED:anthropic-key]"),
                "缺少脱敏标记: {field}"
            );
            assert!(field.contains(email), "Minimal 基线应保留 email: {field}");
        }

        // 2. 普通桌面会话（strict_scrub=false，local_level=Strict）：全部远端字段同步脱敏 Tier-0 与 Strict-only email
        *tool.scrub_level.lock().await = ScrubLevel::Strict;
        let strict_out = tool
            .execute(
                json!({"device_id": remote_dev}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::En,
            )
            .await
            .expect("non-strict strict-level list");
        let strict_items: Vec<Value> = serde_json::from_str(&strict_out.output).unwrap();
        let strict_item = &strict_items[0];
        for field in [
            strict_item["device_name"].as_str().unwrap(),
            strict_item["excerpt"].as_str().unwrap(),
            strict_item["cwd"].as_str().unwrap(),
            strict_item["project"].as_str().unwrap(),
            strict_item["model"].as_str().unwrap(),
            strict_item["thinking"].as_str().unwrap(),
            strict_item["permission"].as_str().unwrap(),
            strict_item["options"][0]["label"].as_str().unwrap(),
        ] {
            assert!(
                !field.contains(api_secret) && !field.contains("sk-ant-api03"),
                "{field}"
            );
            assert!(
                !field.contains(email),
                "local Strict 必须脱敏 email: {field}"
            );
            assert!(field.contains("[REDACTED:anthropic-key]"), "{field}");
            assert!(field.contains("[REDACTED:email]"), "{field}");
        }
    }

    #[tokio::test]
    async fn remote_items_cwd_scrubs_obfuscated_and_multiline_env_secrets() {
        use crate::agents::state_registry::AgentRunState;
        use crate::remote::peer_agent_access::RemoteAgentEntry;

        let local_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let remote_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let gh_plain = "ghp_1234567890abcdef1234567890abcdef1234";
        let gh_obf = "ghp_\u{200B}1234567890abcdef1234567890abcdef1234";
        let email_obf = "alice\u{200B}@example.com";
        let env_pw = "env_secret_val_99";

        let mut tool = tool_with_one_busy();
        tool.strict_scrub = true;
        *tool.scrub_level.lock().await = ScrubLevel::Minimal;
        tool.remote_bridge = Some(Arc::new(StubAgentStateBridge {
            self_id: local_dev.into(),
            entries: vec![RemoteAgentEntry {
                device_id: remote_dev.into(),
                device_name: "Remote Mini".into(),
                pane_id: "r-obf".into(),
                agent_id: "claude-code".into(),
                generation: "gen-obf".into(),
                state: AgentRunState::Busy,
                access_mode: PeerAccessMode::Control,
                excerpt: "running".into(),
                cwd: Some(format!("/srv/{gh_obf}/{email_obf}\nMY_SECRET={env_pw}")),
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
            }],
        }));

        let out = tool
            .execute(
                json!({"device_id": remote_dev}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        let items: Vec<Value> = serde_json::from_str(&out.output).unwrap();
        let cwd = items[0]["cwd"].as_str().unwrap();
        assert!(!cwd.contains(gh_plain) && !cwd.contains("ghp_"), "{cwd}");
        assert!(!cwd.contains("alice@example.com"), "{cwd}");
        assert!(!cwd.contains(env_pw), "{cwd}");
        assert!(cwd.contains("[REDACTED:email]"), "{cwd}");
        assert!(cwd.contains("[REDACTED:env-var-secret]"), "{cwd}");
    }

    #[tokio::test]
    async fn remote_items_all_text_fields_defeat_zero_width_and_multiline_env_secrets() {
        use crate::agents::state_registry::AgentRunState;
        use crate::remote::peer_agent_access::RemoteAgentEntry;
        use crate::remote::peer_protocol::PeerMenuOption;

        let local_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let remote_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let gh_plain = "ghp_1234567890abcdef1234567890abcdef1234";
        let gh_obf = "ghp_\u{200B}1234567890abcdef1234567890abcdef1234";
        let email_obf = "alice\u{200B}@example.com";
        let env_pw = "env_secret_field_77";

        let mut tool = tool_with_one_busy();
        tool.strict_scrub = true;
        *tool.scrub_level.lock().await = ScrubLevel::Minimal;
        tool.remote_bridge = Some(Arc::new(StubAgentStateBridge {
            self_id: local_dev.into(),
            entries: vec![RemoteAgentEntry {
                device_id: remote_dev.into(),
                device_name: format!("Remote\nMY_SECRET={env_pw}"),
                pane_id: format!("r-obf\nMY_TOKEN={env_pw}"),
                agent_id: "claude-code".into(),
                generation: "gen-obf-2".into(),
                state: AgentRunState::Waiting,
                access_mode: PeerAccessMode::Control,
                excerpt: format!("line\nMY_SECRET={env_pw} {gh_obf} {email_obf}"),
                cwd: Some(format!("/srv/{gh_obf}\nMY_SECRET={env_pw}")),
                project: Some(format!("proj {gh_obf} {email_obf}\nMY_TOKEN={env_pw}")),
                repo_key: None,
                git_branch: None,
                instance_number: Some(1),
                options: vec![PeerMenuOption {
                    key: format!("1\nMY_TOKEN={env_pw}"),
                    label: format!("approve {gh_obf} {email_obf}"),
                }],
                waiting_token: None,
                status: Some(crate::pty::interaction_watch::AgentUiStatus {
                    model: Some(format!("m {gh_obf} {email_obf}")),
                    thinking: Some(format!("t {gh_obf}\nMY_SECRET={env_pw}")),
                    permission: Some(format!("p {email_obf}\nMY_TOKEN={env_pw}")),
                    context_pct: Some(12),
                    context_detail: None,
                }),
                native_observation: None,
                state_projection: None,
                updated_at_ms: 0,
            }],
        }));

        let out = tool
            .execute(
                json!({"device_id": remote_dev}),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            !out.output.contains(gh_plain) && !out.output.contains("ghp_"),
            "{}",
            out.output
        );
        assert!(!out.output.contains("alice@example.com"), "{}", out.output);
        assert!(!out.output.contains(env_pw), "{}", out.output);
        assert!(out.output.contains("[REDACTED:email]"), "{}", out.output);
        assert!(
            out.output.contains("[REDACTED:env-var-secret]"),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn agent_state_tags_local_agy_metadata_across_views_and_omits_when_absent() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        use crate::agents::state_registry::{new_agent_state_registry, seed, AgentRunState};

        let local_dev = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t-claude",
            "claude-code",
            AgentRunState::Busy,
            "working".into(),
            vec![],
            None,
        );
        let dir = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(dir.path().join("work.sqlite3"), local_dev.into()).unwrap();
        engine.recover().await.unwrap();

        let mut tool = AgentStateTool {
            registry: reg.clone(),
            allowed_tabs: None,
            coordination: Some(engine),
            queue: vec![],
            remote_bridge: None,
            strict_scrub: false,
            allow_local_agy: true,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
        };

        // 1. 仅协作 Agent 时不打 localAgy
        for args in [
            json!({}),
            json!({ "view": "overview" }),
            json!({ "view": "instance", "tab_id": "t-claude" }),
        ] {
            let res = tool
                .execute(
                    args.clone(),
                    crate::llm::tool_registry::dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap();
            assert_eq!(
                res.metadata.as_ref().and_then(|m| m.get("localAgy")),
                None,
                "non-AGY only should omit localAgy for {args}"
            );
        }

        // 2. 存在存活本机 AGY 且 allow_local_agy=true 时，view=None / overview / instance 均带 localAgy: true
        seed(
            &reg,
            "t-agy",
            ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        for args in [
            json!({}),
            json!({ "view": "overview" }),
            json!({ "view": "instance", "tab_id": "t-agy" }),
        ] {
            let res = tool
                .execute(
                    args.clone(),
                    crate::llm::tool_registry::dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap();
            assert_eq!(
                res.metadata.as_ref().and_then(|m| m.get("localAgy")),
                Some(&json!(true)),
                "AGY present should tag localAgy for {args}"
            );
        }

        // 3. allow_local_agy=false 时省略 AGY 且不带 localAgy
        tool.allow_local_agy = false;
        for args in [json!({}), json!({ "view": "overview" })] {
            let res = tool
                .execute(
                    args.clone(),
                    crate::llm::tool_registry::dummy_abort_rx(),
                    Locale::En,
                )
                .await
                .unwrap();
            assert!(!res.output.contains("t-agy"), "{}", res.output);
            assert_eq!(res.metadata.as_ref().and_then(|m| m.get("localAgy")), None);
        }
        actor.shutdown().await.unwrap();
    }
}
