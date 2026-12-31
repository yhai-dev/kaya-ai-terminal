// crates/kaya-core/src/llm/tools/schedule_manage.rs
//
// schedule_manage 工具(2026-09-02)—— 定时任务(schedules)的
// list / add / remove / set_enabled。
//
// 数据流照 task_list 模式:前端 store.ts 的 schedules 切片是唯一权威
// (persist 到 localStorage);runAgent 每次 llm_chat 把快照透传到
// `ChatArgs.schedules`,Tauri 命令层在构建 per-turn ToolRegistry 时把它
// 交给本工具。**Rust 不持有也不写 schedules 状态**。
//
// mutation 授权模式(与 agent_config edit 同姿态、结构性简化):
// add/remove/set_enabled 校验通过后发 `LlmEvent::ScheduleChangeRequested`
// 事件,前端出一次性确认卡片;**用户批准后由前端卡片 handler 直接调
// store action 落状态**——不需要 Rust 侧 grant store / respond 命令。
// 工具只回 [host] marker 让模型告知用户等卡片、不要重试。
//
// headless 模式(kaya-cli,无卡片 UI):mutation 一律拒绝,只能 list
// (agent_config headless 同款语义——任何环境都不允许模型的静默写)。

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::llm::agent_events::LlmEventSink;
use crate::llm::events::LlmEvent;
use crate::llm::locale::Locale;
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};
use crate::llm::user_input_guard::USER_INPUT_MAX_BYTES;

/// 定时任务条目快照。wire 格式与 `src/lib/llmClient.ts` 的
/// `ScheduleSnapshotItem` 对齐(snake_case,无 rename);可选字段全
/// `#[serde(default)]` 兜底老 client。
#[derive(Debug, Clone, Deserialize)]
pub struct ScheduleItem {
    pub id: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub kind: String, // "interval" | "daily"
    #[serde(default)]
    pub interval_minutes: Option<u32>,
    #[serde(default)]
    pub daily_time: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub last_run_at: Option<u64>,
    #[serde(default)]
    pub run_count: Option<u32>,
    #[serde(default)]
    pub max_runs: Option<u32>,
}

pub struct ScheduleManageTool {
    /// 本回合的任务快照(前端透传;可能滞后,mutation 的 id 校验以它为准)。
    pub schedules: Vec<ScheduleItem>,
    /// 授权请求事件出口(桌面端 = TauriLlmEventSink;headless 模式不 emit)。
    pub sink: Arc<dyn LlmEventSink>,
    pub conversation_id: String,
    /// true = headless(CLI):无确认卡片 UI,mutation 一律拒绝,只能 list。
    pub headless: bool,
}

/// mutation 校验通过、事件发出后返回给模型的 marker(约定 marker,
/// 不含敏感内容)。按 locale 中英双语;zh 与本地化前逐字节一致。
///
/// 关于脱敏(2026-09-03 review 更正):本工具的输出**不过中央
/// scrubber** —— scrub 是各工具自管的(run_shell / terminal_read /
/// agent_config 各自调 scrub_text),本工具与 task_list 同款:list
/// 输出(含用户 schedule prompt 的 40 字预览)是用户自己的数据,
/// 按 task_list 先例不脱敏、原文直达 LLM provider。
fn pending_marker(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "[host] 定时任务变更请求已发送至用户界面等待确认。\
         请告诉用户:在聊天中的确认卡片上点「允许」后变更才会生效;不要重复调用本工具。"
    } else {
        "[host] The schedule change request has been sent to the user interface for confirmation. \
         Tell the user: the change takes effect only after they click \"Allow\" on the \
         confirmation card in the chat; do not call this tool again."
    }
}

/// headless(CLI)下 mutation 的固定回绝 marker(按 locale 中英双语;
/// zh 与本地化前逐字节一致)。
fn headless_marker(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "[host] 定时任务的增删改仅桌面端可用(需要用户在确认卡片上授权);当前环境只能 list。"
    } else {
        "[host] Adding/removing/modifying schedules is only available in the desktop app \
         (it requires the user's authorization on a confirmation card); \
         this environment only supports list."
    }
}

#[derive(Deserialize)]
struct Args {
    action: String,
    #[serde(default)]
    schedule_id: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    interval_minutes: Option<u32>,
    #[serde(default)]
    daily_time: Option<String>,
    #[serde(default)]
    max_runs: Option<u32>,
}

/// 校验 daily_time:必须匹配 `^\d{1,2}:\d{2}$` 且 hour≤23 / min≤59
/// (前端 schedules.ts parseDailyTime 的 Rust 版)。
fn valid_daily_time(s: &str) -> bool {
    let Some((h, m)) = s.split_once(':') else {
        return false;
    };
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return false;
    }
    if !h.bytes().all(|b| b.is_ascii_digit()) || !m.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match (h.parse::<u32>(), m.parse::<u32>()) {
        (Ok(h), Ok(m)) => h <= 23 && m <= 59,
        _ => false,
    }
}

/// prompt 列表预览:按 char 截到 40 字(不切多字节字符)。
fn prompt_preview(s: &str) -> String {
    let mut it = s.chars();
    let preview: String = it.by_ref().take(40).collect();
    if it.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

impl ScheduleManageTool {
    /// 校验失败不是系统错误,是模型参数问题 —— 返回 Ok(ToolResult)
    /// 带按 locale 中英双语的说明,引导模型修正参数重试(agent_config
    /// 之前的 InvalidArgs 会直接中断工具调用,这里让模型有自我纠错机会)。
    fn invalid(reason: String) -> Result<ToolResult, ToolError> {
        Ok(ToolResult {
            output: reason,
            metadata: Some(json!({ "invalid_args": true })),
        })
    }

    fn render_list(&self, locale: Locale) -> ToolResult {
        // 空清单也是合法答案 —— 如实回答「没有」,而不是编造。
        if self.schedules.is_empty() {
            return ToolResult {
                output: if locale.is_zh() {
                    "(没有定时任务)".to_string()
                } else {
                    "(no scheduled tasks)".to_string()
                },
                metadata: Some(json!({ "count": 0 })),
            };
        }
        let zh = locale.is_zh();
        let lines: Vec<String> = self
            .schedules
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let cadence = match (s.kind.as_str(), zh) {
                    ("interval", true) => format!("每 {} 分钟", s.interval_minutes.unwrap_or(0)),
                    ("interval", false) => {
                        format!("every {} minutes", s.interval_minutes.unwrap_or(0))
                    }
                    ("daily", true) => format!("每天 {}", s.daily_time.as_deref().unwrap_or("?")),
                    ("daily", false) => {
                        format!("daily at {}", s.daily_time.as_deref().unwrap_or("?"))
                    }
                    (other, true) => format!("未知周期({other})"),
                    (other, false) => format!("unknown cadence ({other})"),
                };
                let state = match (s.enabled, zh) {
                    (true, true) => "启用",
                    (true, false) => "enabled",
                    (false, true) => "已停用",
                    (false, false) => "disabled",
                };
                let runs = match (s.run_count, s.max_runs, zh) {
                    (Some(c), Some(max), true) => format!("已跑 {c}/{max} 次"),
                    (Some(c), Some(max), false) => format!("ran {c}/{max} times"),
                    (Some(c), None, true) => format!("已跑 {c} 次"),
                    (Some(c), None, false) => format!("ran {c} times"),
                    (None, Some(max), true) => format!("上限 {max} 次"),
                    (None, Some(max), false) => format!("cap {max} runs"),
                    (None, None, true) => "未跑过".to_string(),
                    (None, None, false) => "never run".to_string(),
                };
                let last = match s.last_run_at {
                    Some(ts) => {
                        // epoch millis(前端 Date.now());本地时区渲染。
                        let dt = chrono::DateTime::from_timestamp_millis(ts as i64)
                            .map(|d| d.with_timezone(&chrono::Local));
                        match (dt, zh) {
                            (Some(d), true) => format!(",上次 {}", d.format("%Y-%m-%d %H:%M")),
                            (Some(d), false) => format!(", last {}", d.format("%Y-%m-%d %H:%M")),
                            (None, _) => String::new(),
                        }
                    }
                    None => String::new(),
                };
                // zh 行格式与本地化前逐字节一致(「」引号 + 全角逗号);
                // en 用 ASCII 引号与逗号。
                if zh {
                    format!(
                        "{}. [id: {}] 「{}」— {},{},{}{}",
                        i + 1,
                        s.id,
                        prompt_preview(&s.prompt),
                        cadence,
                        state,
                        runs,
                        last
                    )
                } else {
                    format!(
                        "{}. [id: {}] \"{}\" — {}, {}, {}{}",
                        i + 1,
                        s.id,
                        prompt_preview(&s.prompt),
                        cadence,
                        state,
                        runs,
                        last
                    )
                }
            })
            .collect();
        ToolResult {
            output: lines.join("\n"),
            metadata: Some(json!({ "count": self.schedules.len() })),
        }
    }

    fn emit_request(&self, args: &Args, locale: Locale) -> ToolResult {
        self.sink.emit(LlmEvent::ScheduleChangeRequested {
            change_id: format!("sc_{}", uuid::Uuid::new_v4().simple()),
            conversation_id: self.conversation_id.clone(),
            action: args.action.clone(),
            schedule_id: args.schedule_id.clone(),
            enabled: args.enabled,
            prompt: args.prompt.clone(),
            schedule_kind: args.kind.clone(),
            interval_minutes: args.interval_minutes,
            daily_time: args.daily_time.clone(),
            max_runs: args.max_runs,
        });
        ToolResult {
            output: pending_marker(locale).to_string(),
            metadata: Some(json!({ "change_requested": true, "action": args.action })),
        }
    }
}

#[async_trait]
impl Tool for ScheduleManageTool {
    fn name(&self) -> &str {
        "schedule_manage"
    }

    fn description(&self, locale: Locale) -> Cow<'_, str> {
        // zh 与本地化前逐字节一致;en 为对应译文(确认卡片 → confirmation
        // card,action 名 / 字段名保持 code 形态)。
        Cow::Borrowed(if locale.is_zh() {
            "管理用户的定时任务(schedules)。action=\"list\" 返回当前任务快照(每回合由客户端透传)。\
             action=\"add\" 新增任务:需 prompt(要做什么)、kind=\"interval\"+interval_minutes(分钟,≥1)\
             或 kind=\"daily\"+daily_time(HH:mm),可选 max_runs(跑 N 次后自动停止,≥1)。\
             action=\"remove\" / \"set_enabled\" 按 schedule_id 删除 / 启停(id 先从 list 快照里取)。\
             **增删改不会立即生效**:每次都向用户界面发确认卡片,用户点「允许」后才真正变更——\
             调用后告诉用户去卡片上确认,不要重复调用。周期只支持「每 N 分钟」和「每天 HH:mm」两种。"
        } else {
            "Manage the user's scheduled tasks (schedules). action=\"list\" returns the current \
             snapshot (relayed by the client each turn). \
             action=\"add\" adds a task: requires prompt (what to do) and either \
             kind=\"interval\" + interval_minutes (minutes, ≥1) or kind=\"daily\" + daily_time (HH:mm); \
             optional max_runs (auto-stop after N runs, ≥1). \
             action=\"remove\" / \"set_enabled\" delete / enable-disable by schedule_id \
             (take the id from the list snapshot first). \
             **Mutations do NOT take effect immediately**: each one sends a confirmation card to \
             the user interface and is applied only after the user clicks \"Allow\" — after calling, \
             tell the user to confirm on the card; do not call again. Only two cadences are \
             supported: \"every N minutes\" and \"daily at HH:mm\"."
        })
    }

    fn parameters_schema(&self, locale: Locale) -> Value {
        // zh 参数文案逐字节锁定;en 为对应译文(action 值 / 参数名保持 code 形态)。
        if locale.is_zh() {
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "add", "remove", "set_enabled"],
                        "description": "\"list\" 查快照;\"add\" 新增;\"remove\" 删除;\"set_enabled\" 启停"
                    },
                    "schedule_id": {
                        "type": "string",
                        "description": "remove / set_enabled 必填:任务 id(从 list 快照的 [id: ...] 取)"
                    },
                    "enabled": {
                        "type": "boolean",
                        "description": "set_enabled 必填:true 启用 / false 停用"
                    },
                    "prompt": {
                        "type": "string",
                        "description": "add 必填:任务要做什么(会原样作为 host 消息触发)"
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["interval", "daily"],
                        "description": "add 必填:\"interval\" = 每 N 分钟;\"daily\" = 每天 HH:mm"
                    },
                    "interval_minutes": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "kind=\"interval\" 必填:间隔分钟数(≥1)"
                    },
                    "daily_time": {
                        "type": "string",
                        "description": "kind=\"daily\" 必填:每天触发时间,HH:mm(如 09:30)"
                    },
                    "max_runs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "add 可选:跑够 N 次后自动停用(≥1;不传 = 不限次数)"
                    }
                },
                "required": ["action"]
            })
        } else {
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "add", "remove", "set_enabled"],
                        "description": "\"list\" = view the snapshot; \"add\" = add; \"remove\" = delete; \"set_enabled\" = enable/disable"
                    },
                    "schedule_id": {
                        "type": "string",
                        "description": "Required for remove / set_enabled: the task id (take it from the [id: ...] entries in the list snapshot)"
                    },
                    "enabled": {
                        "type": "boolean",
                        "description": "Required for set_enabled: true to enable / false to disable"
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Required for add: what the task should do (fired verbatim as a host message)"
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["interval", "daily"],
                        "description": "Required for add: \"interval\" = every N minutes; \"daily\" = daily at HH:mm"
                    },
                    "interval_minutes": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Required when kind=\"interval\": interval in minutes (≥1)"
                    },
                    "daily_time": {
                        "type": "string",
                        "description": "Required when kind=\"daily\": daily trigger time, HH:mm (e.g. 09:30)"
                    },
                    "max_runs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional for add: auto-disable after N runs (≥1; omit = unlimited runs)"
                    }
                },
                "required": ["action"]
            })
        }
    }

    async fn execute(
        &self,
        args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        let args: Args =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;

        match args.action.as_str() {
            "list" => Ok(self.render_list(locale)),
            "add" | "remove" | "set_enabled" => {
                // headless(CLI):无确认卡片 UI,mutation 一律拒绝——
                // 任何环境都不允许模型的静默写(agent_config headless 同款)。
                if self.headless {
                    return Ok(ToolResult {
                        output: headless_marker(locale).to_string(),
                        metadata: Some(json!({ "mutation_blocked": "headless" })),
                    });
                }
                let zh = locale.is_zh();
                match args.action.as_str() {
                    "add" => {
                        let prompt = args.prompt.clone().unwrap_or_default();
                        if prompt.trim().is_empty() {
                            return Self::invalid(if zh {
                                "schedule_manage: add 需要非空 prompt(要做什么);请补 prompt 重试"
                                    .into()
                            } else {
                                "schedule_manage: add requires a non-empty prompt (what to do); \
                                 please supply prompt and retry"
                                    .into()
                            });
                        }
                        // 与 runAgent 入口的用户输入同一 32KiB 上限
                        // (USER_INPUT_MAX_BYTES):prompt 会原样成为触发时
                        // 的 host 消息,超长直接拒(不截断——截断的任务文本
                        // 语义会 silently 改变)。
                        if prompt.len() > USER_INPUT_MAX_BYTES {
                            return Self::invalid(if zh {
                                format!(
                                    "schedule_manage: prompt 超长({} 字节 > {} 上限);请精简后重试",
                                    prompt.len(),
                                    USER_INPUT_MAX_BYTES
                                )
                            } else {
                                format!(
                                    "schedule_manage: prompt too long ({} bytes > {} limit); \
                                     please shorten it and retry",
                                    prompt.len(),
                                    USER_INPUT_MAX_BYTES
                                )
                            });
                        }
                        match args.kind.as_deref() {
                            Some("interval") => match args.interval_minutes {
                                Some(n) if n >= 1 => {}
                                _ => {
                                    return Self::invalid(if zh {
                                        "schedule_manage: kind=\"interval\" 需要 interval_minutes ≥ 1(分钟);请补正重试"
                                            .into()
                                    } else {
                                        "schedule_manage: kind=\"interval\" requires \
                                         interval_minutes ≥ 1 (minutes); please fix and retry"
                                            .into()
                                    })
                                }
                            },
                            Some("daily") => match args.daily_time.as_deref() {
                                Some(t) if valid_daily_time(t) => {}
                                _ => {
                                    return Self::invalid(if zh {
                                        "schedule_manage: kind=\"daily\" 需要 daily_time,格式 HH:mm(小时 0-23,分钟 00-59,如 09:30);请补正重试"
                                            .into()
                                    } else {
                                        "schedule_manage: kind=\"daily\" requires daily_time in \
                                         HH:mm format (hour 0-23, minute 00-59, e.g. 09:30); \
                                         please fix and retry"
                                            .into()
                                    })
                                }
                            },
                            other => {
                                return Self::invalid(if zh {
                                    format!(
                                        "schedule_manage: kind 只支持 \"interval\"(每 N 分钟)/ \"daily\"(每天 HH:mm),收到 {other:?};请修正重试"
                                    )
                                } else {
                                    format!(
                                        "schedule_manage: kind only supports \"interval\" (every N minutes) / \
                                         \"daily\" (daily at HH:mm), got {other:?}; please fix and retry"
                                    )
                                })
                            }
                        }
                        if let Some(0) = args.max_runs {
                            return Self::invalid(if zh {
                                "schedule_manage: max_runs 必须 ≥ 1(或不传 = 不限次数);请修正重试"
                                    .into()
                            } else {
                                "schedule_manage: max_runs must be ≥ 1 (or omit it for unlimited \
                                 runs); please fix and retry"
                                    .into()
                            });
                        }
                    }
                    "remove" | "set_enabled" => {
                        let id = args.schedule_id.clone().unwrap_or_default();
                        if id.is_empty() {
                            return Self::invalid(if zh {
                                "schedule_manage: 需要 schedule_id;请先 list 拿任务 id 再重试"
                                    .into()
                            } else {
                                "schedule_manage: schedule_id is required; please list first to \
                                 get the task id, then retry"
                                    .into()
                            });
                        }
                        if !self.schedules.iter().any(|s| s.id == id) {
                            return Self::invalid(if zh {
                                format!(
                                    "schedule_manage: 快照里没有 id 为 {id:?} 的任务;请先 list 确认现有任务再重试"
                                )
                            } else {
                                format!(
                                    "schedule_manage: no task with id {id:?} in the snapshot; \
                                     please list to confirm existing tasks, then retry"
                                )
                            });
                        }
                        if args.action == "set_enabled" && args.enabled.is_none() {
                            return Self::invalid(if zh {
                                "schedule_manage: set_enabled 需要 enabled(true 启用 / false 停用);请补正重试"
                                    .into()
                            } else {
                                "schedule_manage: set_enabled requires enabled (true to enable / \
                                 false to disable); please fix and retry"
                                    .into()
                            });
                        }
                    }
                    _ => unreachable!(),
                }
                Ok(self.emit_request(&args, locale))
            }
            other => Self::invalid(if locale.is_zh() {
                format!(
                    "schedule_manage: 未知 action {other:?} — 只支持 \"list\" / \"add\" / \"remove\" / \"set_enabled\""
                )
            } else {
                format!(
                    "schedule_manage: unknown action {other:?} — only \"list\" / \"add\" / \"remove\" / \"set_enabled\" are supported"
                )
            }),
        }
    }
}

// ─── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::agent_events::RecordingSink;
    use crate::llm::tool_registry::dummy_abort_rx;
    use serde_json::json;

    fn item(id: &str, prompt: &str, kind: &str) -> ScheduleItem {
        ScheduleItem {
            id: id.to_string(),
            prompt: prompt.to_string(),
            kind: kind.to_string(),
            interval_minutes: if kind == "interval" { Some(5) } else { None },
            daily_time: if kind == "daily" {
                Some("09:30".to_string())
            } else {
                None
            },
            enabled: true,
            last_run_at: None,
            run_count: None,
            max_runs: None,
        }
    }

    /// headless=false → 桌面模式(带 RecordingSink);true → CLI。
    fn make_tool(
        schedules: Vec<ScheduleItem>,
        headless: bool,
    ) -> (ScheduleManageTool, Arc<RecordingSink>) {
        let sink = Arc::new(RecordingSink::new());
        let tool = ScheduleManageTool {
            schedules,
            sink: sink.clone(),
            conversation_id: "conv-test".to_string(),
            headless,
        };
        (tool, sink)
    }

    // ─── list 渲染 ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn list_empty_says_so() {
        let (tool, _sink) = make_tool(vec![], false);
        let r = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("empty list is a valid answer");
        assert!(r.output.contains("没有定时任务"), "got: {}", r.output);
        assert_eq!(r.metadata.unwrap()["count"], 0);
    }

    #[tokio::test]
    async fn list_renders_snapshot() {
        let mut a = item("s1", "每分钟说 hello", "interval");
        a.run_count = Some(3);
        a.max_runs = Some(10);
        a.last_run_at = Some(1_759_000_000_000);
        let mut b = item("s2", "每天早上汇总邮件", "daily");
        b.enabled = false;
        let (tool, _sink) = make_tool(vec![a, b], false);
        let r = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("execute should succeed");
        assert!(r.output.contains("1. [id: s1]"), "got: {}", r.output);
        assert!(r.output.contains("每 5 分钟"), "got: {}", r.output);
        assert!(r.output.contains("已跑 3/10 次"), "got: {}", r.output);
        assert!(r.output.contains("上次"), "got: {}", r.output);
        assert!(r.output.contains("2. [id: s2]"), "got: {}", r.output);
        assert!(r.output.contains("每天 09:30"), "got: {}", r.output);
        assert!(r.output.contains("已停用"), "got: {}", r.output);
        assert_eq!(r.metadata.unwrap()["count"], 2);
    }

    // ─── add 校验分支 ────────────────────────────────────────────────────

    #[tokio::test]
    async fn add_rejects_empty_prompt() {
        let (tool, sink) = make_tool(vec![], false);
        for args in [
            json!({"action": "add", "kind": "interval", "interval_minutes": 5}),
            json!({"action": "add", "prompt": "   ", "kind": "interval", "interval_minutes": 5}),
        ] {
            let r = tool
                .execute(args, dummy_abort_rx(), Locale::ZhCn)
                .await
                .unwrap();
            assert!(r.output.contains("prompt"), "got: {}", r.output);
        }
        assert!(sink.snapshot().is_empty(), "校验失败不得发事件");
    }

    #[tokio::test]
    async fn add_rejects_oversized_prompt() {
        let (tool, sink) = make_tool(vec![], false);
        let big = "x".repeat(USER_INPUT_MAX_BYTES + 1);
        let r = tool
            .execute(
                json!({"action": "add", "prompt": big, "kind": "interval", "interval_minutes": 5}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("超长"), "got: {}", r.output);
        assert!(sink.snapshot().is_empty());
    }

    #[tokio::test]
    async fn add_rejects_bad_kind() {
        let (tool, sink) = make_tool(vec![], false);
        let r = tool
            .execute(
                json!({"action": "add", "prompt": "hi", "kind": "weekly"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("kind"), "got: {}", r.output);
        assert!(sink.snapshot().is_empty());
    }

    #[tokio::test]
    async fn add_interval_requires_minutes() {
        let (tool, sink) = make_tool(vec![], false);
        for args in [
            json!({"action": "add", "prompt": "hi", "kind": "interval"}),
            json!({"action": "add", "prompt": "hi", "kind": "interval", "interval_minutes": 0}),
        ] {
            let r = tool
                .execute(args, dummy_abort_rx(), Locale::ZhCn)
                .await
                .unwrap();
            assert!(r.output.contains("interval_minutes"), "got: {}", r.output);
        }
        assert!(sink.snapshot().is_empty());
    }

    #[tokio::test]
    async fn add_daily_validates_time() {
        let (tool, sink) = make_tool(vec![], false);
        for (t, ok) in [
            ("09:30", true),
            ("9:05", true),
            ("23:59", true),
            ("25:00", false), // 小时越界
            ("10:60", false), // 分钟越界
            ("0930", false),  // 无冒号
            ("9:5", false),   // 分钟必须两位
            ("ab:00", false),
        ] {
            let r = tool
                .execute(
                    json!({"action": "add", "prompt": "hi", "kind": "daily", "daily_time": t}),
                    dummy_abort_rx(),
                    Locale::ZhCn,
                )
                .await
                .unwrap();
            assert_eq!(
                r.output.starts_with("[host]"),
                ok,
                "daily_time={t:?} ok={ok}, got: {}",
                r.output
            );
        }
        // 只有 3 个合法时间发出事件
        let n = sink
            .snapshot()
            .iter()
            .filter(|e| matches!(e, LlmEvent::ScheduleChangeRequested { .. }))
            .count();
        assert_eq!(n, 3);
    }

    #[tokio::test]
    async fn add_rejects_zero_max_runs() {
        let (tool, sink) = make_tool(vec![], false);
        let r = tool
            .execute(
                json!({"action": "add", "prompt": "hi", "kind": "interval", "interval_minutes": 5, "max_runs": 0}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("max_runs"), "got: {}", r.output);
        assert!(sink.snapshot().is_empty());
    }

    // ─── remove / set_enabled ───────────────────────────────────────────

    #[tokio::test]
    async fn remove_unknown_id_explains() {
        let (tool, sink) = make_tool(vec![item("s1", "hi", "interval")], false);
        let r = tool
            .execute(
                json!({"action": "remove", "schedule_id": "nope"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("快照里没有"), "got: {}", r.output);
        assert!(r.output.contains("list"), "got: {}", r.output);
        assert!(sink.snapshot().is_empty());
    }

    #[tokio::test]
    async fn set_enabled_requires_known_id_and_bool() {
        let (tool, sink) = make_tool(vec![item("s1", "hi", "interval")], false);
        // 未知 id
        let r = tool
            .execute(
                json!({"action": "set_enabled", "schedule_id": "nope", "enabled": false}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("快照里没有"), "got: {}", r.output);
        // 已知 id 但缺 enabled
        let r = tool
            .execute(
                json!({"action": "set_enabled", "schedule_id": "s1"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("enabled"), "got: {}", r.output);
        assert!(sink.snapshot().is_empty());
    }

    // ─── headless(CLI)───────────────────────────────────────────────────

    #[tokio::test]
    async fn headless_mutations_denied_list_works() {
        let (tool, sink) = make_tool(vec![item("s1", "hi", "interval")], true);
        for args in [
            json!({"action": "add", "prompt": "hi", "kind": "interval", "interval_minutes": 5}),
            json!({"action": "remove", "schedule_id": "s1"}),
            json!({"action": "set_enabled", "schedule_id": "s1", "enabled": false}),
        ] {
            let r = tool
                .execute(args, dummy_abort_rx(), Locale::ZhCn)
                .await
                .unwrap();
            assert!(r.output.starts_with("[host]"), "got: {}", r.output);
            assert!(r.output.contains("仅桌面端可用"), "got: {}", r.output);
        }
        assert!(
            sink.snapshot().is_empty(),
            "headless 不得发授权请求事件(没人能响应)"
        );
        // list 在 headless 下仍可用
        let r = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(r.output.contains("[id: s1]"), "got: {}", r.output);
    }

    // ─── 成功路径:事件 + marker ─────────────────────────────────────────

    #[tokio::test]
    async fn add_valid_emits_event_and_marker() {
        let (tool, sink) = make_tool(vec![], false);
        let r = tool
            .execute(
                json!({"action": "add", "prompt": "每分钟说 hello", "kind": "interval",
                       "interval_minutes": 5, "max_runs": 10}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.starts_with("[host]"), "got: {}", r.output);
        assert!(r.output.contains("确认卡片"), "got: {}", r.output);
        assert!(r.output.contains("不要重复调用"), "got: {}", r.output);
        let events = sink.snapshot();
        assert_eq!(events.len(), 1);
        match &events[0] {
            LlmEvent::ScheduleChangeRequested {
                change_id,
                conversation_id,
                action,
                prompt,
                schedule_kind,
                interval_minutes,
                max_runs,
                schedule_id,
                ..
            } => {
                assert!(change_id.starts_with("sc_"), "{change_id}");
                assert_eq!(conversation_id, "conv-test");
                assert_eq!(action, "add");
                assert_eq!(prompt.as_deref(), Some("每分钟说 hello"));
                assert_eq!(schedule_kind.as_deref(), Some("interval"));
                assert_eq!(*interval_minutes, Some(5));
                assert_eq!(*max_runs, Some(10));
                assert!(schedule_id.is_none());
            }
            other => panic!("expected ScheduleChangeRequested, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn remove_and_set_enabled_emit_events() {
        let (tool, sink) = make_tool(vec![item("s1", "hi", "interval")], false);
        tool.execute(
            json!({"action": "remove", "schedule_id": "s1"}),
            dummy_abort_rx(),
            Locale::ZhCn,
        )
        .await
        .unwrap();
        tool.execute(
            json!({"action": "set_enabled", "schedule_id": "s1", "enabled": false}),
            dummy_abort_rx(),
            Locale::ZhCn,
        )
        .await
        .unwrap();
        let events = sink.snapshot();
        assert_eq!(events.len(), 2);
        match &events[0] {
            LlmEvent::ScheduleChangeRequested {
                action,
                schedule_id,
                enabled,
                prompt,
                ..
            } => {
                assert_eq!(action, "remove");
                assert_eq!(schedule_id.as_deref(), Some("s1"));
                assert!(enabled.is_none());
                assert!(prompt.is_none());
            }
            other => panic!("expected ScheduleChangeRequested, got {other:?}"),
        }
        match &events[1] {
            LlmEvent::ScheduleChangeRequested {
                action,
                schedule_id,
                enabled,
                ..
            } => {
                assert_eq!(action, "set_enabled");
                assert_eq!(schedule_id.as_deref(), Some("s1"));
                assert_eq!(*enabled, Some(false));
            }
            other => panic!("expected ScheduleChangeRequested, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unknown_action_explains() {
        let (tool, sink) = make_tool(vec![], false);
        let r = tool
            .execute(json!({"action": "pause"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(r.output.contains("未知 action"), "got: {}", r.output);
        assert!(sink.snapshot().is_empty());
    }

    #[test]
    fn tool_name_and_schema() {
        let (tool, _sink) = make_tool(vec![], false);
        assert_eq!(tool.name(), "schedule_manage");
        assert_eq!(
            tool.parameters_schema(Locale::ZhCn)["required"],
            json!(["action"])
        );
        // 授权契约必须写进 description,防模型以为调用即生效。
        assert!(tool.description(Locale::ZhCn).contains("确认卡片"));
        assert!(tool.description(Locale::ZhCn).contains("不要重复调用"));
    }

    #[test]
    fn schedule_item_deserializes_frontend_snapshot() {
        // wire 格式锁:src/lib/llmClient.ts 的 ScheduleSnapshotItem。
        let item: ScheduleItem = serde_json::from_str(
            r#"{"id":"s1","prompt":"hi","kind":"daily","daily_time":"09:30","enabled":false,
               "last_run_at":1759000000000,"run_count":2,"max_runs":10}"#,
        )
        .unwrap();
        assert_eq!(item.id, "s1");
        assert_eq!(item.daily_time.as_deref(), Some("09:30"));
        assert!(!item.enabled);
        assert_eq!(item.last_run_at, Some(1_759_000_000_000));
        assert_eq!(item.run_count, Some(2));
        assert_eq!(item.max_runs, Some(10));
        // 可选字段缺省兜底(老 client 快照)
        let legacy: ScheduleItem = serde_json::from_str(r#"{"id":"s2"}"#).unwrap();
        assert_eq!(legacy.kind, "");
        assert!(legacy.interval_minutes.is_none());
        assert!(legacy.run_count.is_none());
        assert!(!legacy.enabled);
    }

    // ─── 本地化(R2/R3):en 文案断言(zh 用例保持原样,见上方) ─────────

    #[test]
    fn markers_zh_byte_identical_en_translated() {
        // zh marker 逐字节锁(本地化前的 PENDING_MARKER / HEADLESS_MARKER 常量)。
        assert_eq!(
            pending_marker(Locale::ZhCn),
            "[host] 定时任务变更请求已发送至用户界面等待确认。\
             请告诉用户:在聊天中的确认卡片上点「允许」后变更才会生效;不要重复调用本工具。"
        );
        assert_eq!(
            headless_marker(Locale::ZhCn),
            "[host] 定时任务的增删改仅桌面端可用(需要用户在确认卡片上授权);当前环境只能 list。"
        );
        // en marker:[host] 前缀保留(UI 解析锚),语义同译文。
        assert!(pending_marker(Locale::En).starts_with("[host]"));
        assert!(pending_marker(Locale::En).contains("confirmation card"));
        assert!(pending_marker(Locale::En).contains("do not call this tool again"));
        assert!(headless_marker(Locale::En).starts_with("[host]"));
        assert!(headless_marker(Locale::En).contains("only available in the desktop app"));
        assert!(headless_marker(Locale::En).contains("only supports list"));
    }

    #[test]
    fn description_en_translation() {
        let (tool, _sink) = make_tool(vec![], false);
        let en = tool.description(Locale::En);
        assert!(en.contains("scheduled tasks"), "got: {en}");
        assert!(en.contains("confirmation card"), "got: {en}");
        assert!(en.contains("do not call again"), "got: {en}");
        assert!(
            !en.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "en 描述应为纯英文: {en}"
        );
        // schema 的 param 描述同样按 locale 出 zh/en(tavily/search.rs 先例):
        // zh 侧逐字节锁本地化前文案,en 侧断言为英文译文。
        let zh_schema = tool.parameters_schema(Locale::ZhCn);
        assert_eq!(
            zh_schema["properties"]["action"]["description"],
            json!("\"list\" 查快照;\"add\" 新增;\"remove\" 删除;\"set_enabled\" 启停")
        );
        let en_schema = tool.parameters_schema(Locale::En);
        let props = en_schema["properties"].as_object().expect("properties");
        assert_eq!(
            props["action"]["description"],
            json!("\"list\" = view the snapshot; \"add\" = add; \"remove\" = delete; \"set_enabled\" = enable/disable")
        );
        assert!(props["schedule_id"]["description"]
            .as_str()
            .unwrap()
            .contains("Required for remove / set_enabled"));
        assert!(props["prompt"]["description"]
            .as_str()
            .unwrap()
            .contains("Required for add"));
        assert!(props["kind"]["description"]
            .as_str()
            .unwrap()
            .contains("every N minutes"));
        assert!(props["interval_minutes"]["description"]
            .as_str()
            .unwrap()
            .contains("interval in minutes"));
        assert!(props["daily_time"]["description"]
            .as_str()
            .unwrap()
            .contains("HH:mm"));
        assert!(props["max_runs"]["description"]
            .as_str()
            .unwrap()
            .contains("auto-disable after N runs"));
        assert!(props["enabled"]["description"]
            .as_str()
            .unwrap()
            .contains("true to enable"));
        assert_eq!(
            en_schema["required"], zh_schema["required"],
            "required 不随 locale 变"
        );
    }

    #[tokio::test]
    async fn list_empty_en_says_so() {
        let (tool, _sink) = make_tool(vec![], true);
        let r = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert_eq!(r.output, "(no scheduled tasks)");
    }

    #[tokio::test]
    async fn list_renders_snapshot_en() {
        let mut a = item("s1", "say hello every minute", "interval");
        a.run_count = Some(3);
        a.max_runs = Some(10);
        a.last_run_at = Some(1_759_000_000_000);
        let mut b = item("s2", "summarize mail every morning", "daily");
        b.enabled = false;
        let (tool, _sink) = make_tool(vec![a, b], false);
        let r = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(r.output.contains("1. [id: s1]"), "got: {}", r.output);
        assert!(r.output.contains("every 5 minutes"), "got: {}", r.output);
        assert!(r.output.contains("ran 3/10 times"), "got: {}", r.output);
        assert!(r.output.contains(", last "), "got: {}", r.output);
        assert!(r.output.contains("daily at 09:30"), "got: {}", r.output);
        assert!(r.output.contains("disabled"), "got: {}", r.output);
        // zh 标签不出现在 en 输出。
        assert!(!r.output.contains("启用"), "got: {}", r.output);
        assert!(!r.output.contains("已跑"), "got: {}", r.output);
    }

    #[tokio::test]
    async fn invalid_messages_en() {
        let (tool, sink) = make_tool(vec![item("s1", "hi", "interval")], false);
        // add 缺 prompt
        let r = tool
            .execute(
                json!({"action": "add", "kind": "interval", "interval_minutes": 5}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(
            r.output.contains("requires a non-empty prompt"),
            "got: {}",
            r.output
        );
        // 未知 id
        let r = tool
            .execute(
                json!({"action": "remove", "schedule_id": "nope"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(r.output.contains("no task with id"), "got: {}", r.output);
        // 未知 action
        let r = tool
            .execute(json!({"action": "pause"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(r.output.contains("unknown action"), "got: {}", r.output);
        assert!(sink.snapshot().is_empty());
    }

    #[tokio::test]
    async fn add_valid_en_emits_event_and_en_marker() {
        let (tool, sink) = make_tool(vec![], false);
        let r = tool
            .execute(
                json!({"action": "add", "prompt": "say hello", "kind": "interval",
                       "interval_minutes": 5}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(r.output.starts_with("[host]"), "got: {}", r.output);
        assert!(r.output.contains("confirmation card"), "got: {}", r.output);
        assert!(!r.output.contains("确认卡片"), "got: {}", r.output);
        assert_eq!(sink.snapshot().len(), 1);
    }

    #[tokio::test]
    async fn headless_mutation_en_marker() {
        let (tool, sink) = make_tool(vec![item("s1", "hi", "interval")], true);
        let r = tool
            .execute(
                json!({"action": "remove", "schedule_id": "s1"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(r.output.starts_with("[host]"), "got: {}", r.output);
        assert!(
            r.output.contains("only available in the desktop app"),
            "got: {}",
            r.output
        );
        assert!(sink.snapshot().is_empty());
    }
}
