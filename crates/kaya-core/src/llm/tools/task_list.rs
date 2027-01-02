// crates/kaya-core/src/llm/tools/task_list.rs
//
// task_list 工具 —— 任务清单(待办)快照(list)+ 受控写(create)。
//
// 数据流:前端 store.ts 的 tasks 切片是任务清单的唯一权威
// (persist 到 localStorage);runAgent 每次 llm_chat 把快照
// (仅 title/completed/in_progress/folder,folder 为文件夹名字;
// folder 字段 2026-09-21 随跨 Agent ToDoList 重设计恢复)透传到
// `ChatArgs.tasks`,Tauri 命令层
// 在构建 per-turn ToolRegistry 时把它交给本工具。模型由此可以
// 回答绕过前端意图门(src/lib/taskIntent.ts)的「有哪些待办 /
// 任务清单 / todos」类问题。
//
// **list 只读、create 受控(2026-10-04)**:action="create" 经
// LlmEvent::TaskMutationRequested 发给前端,前端 taskMutations 校验后
// 落 store(QueueMutationRequested 先例:Rust 不持有清单状态、无
// respond 命令,前端仍是唯一权威);事件在回合进行中到达,listener
// 有闸门豁免。完成 / 删除任务仍只由前端意图门(taskChat.ts)与面板
// 本地处理,本工具不提供。sink=None(IM 渠道)时 create fail-closed:
// 返回提示文本,不 emit 事件。

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::llm::agent_events::LlmEventSink;
use crate::llm::events::LlmEvent;
use crate::llm::locale::Locale;
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};

/// create 的 title 长度上限(字符数,与前端 taskMutations 校验同口径)。
const MAX_TASK_TITLE_CHARS: usize = 200;

/// 任务清单条目快照。wire 格式与 `src/lib/llmClient.ts` 的
/// `TaskSnapshotItem` 对齐(snake_case,无 rename)。
#[derive(Debug, Clone, Deserialize)]
pub struct TaskItem {
    pub title: String,
    #[serde(default)]
    pub completed: bool,
    /// 「进行中」标记(v36 三态)。与 completed 互斥(前端 store 保证),
    /// 渲染时 completed 优先,防御脏数据。`#[serde(default)]` 兜底老 client。
    #[serde(default)]
    pub in_progress: bool,
    /// 所属文件夹名字(只投影名字,不传 id)。未分组为 None(未分组
    /// payload 不带 folder 键),`#[serde(default)]` 兜底老 client。
    #[serde(default)]
    pub folder: Option<String>,
}

pub struct TaskListTool {
    pub tasks: Vec<TaskItem>,
    /// create 的事件出口;None = IM 渠道(create fail-closed,不 emit)。
    pub sink: Option<Arc<dyn LlmEventSink>>,
    pub conversation_id: String,
}

/// 可选参数:无 action = 旧行为(list);模型幻觉出的多余字段忽略
/// (serde 默认行为,见 tolerates_extra_args 测试)。
#[derive(Debug, Deserialize)]
struct TaskListArgs {
    action: Option<String>,
    title: Option<String>,
    folder: Option<String>,
}

impl TaskListTool {
    /// create:title 必填校验(trim 非空、≤ MAX_TASK_TITLE_CHARS 字符)
    /// 后 emit TaskMutationRequested,返回受理标记(已提交,等待前端
    /// 校验执行)—— 落库在前端 taskMutations。sink=None(IM 渠道)
    /// fail-closed:返回提示文本,不 emit、不 Err。
    /// 文案按 locale 中英双语(zh 与本地化前逐字节一致)。
    fn create(&self, args: &TaskListArgs, locale: Locale) -> Result<ToolResult, ToolError> {
        let zh = locale.is_zh();
        let title = match &args.title {
            Some(s) if !s.trim().is_empty() => s.trim().to_string(),
            _ => {
                return Err(ToolError::InvalidArgs(if zh {
                    "task_list: create 需要非空 title".to_string()
                } else {
                    "task_list: create requires a non-empty title".to_string()
                }))
            }
        };
        if title.chars().count() > MAX_TASK_TITLE_CHARS {
            return Err(ToolError::InvalidArgs(if zh {
                format!(
                    "task_list: title 超长({} > {MAX_TASK_TITLE_CHARS} 字符)",
                    title.chars().count()
                )
            } else {
                format!(
                    "task_list: title too long ({} > {MAX_TASK_TITLE_CHARS} chars)",
                    title.chars().count()
                )
            }));
        }
        // folder 是文件夹名字(与快照投影同口径),前端按名字解析 id。
        let folder = args
            .folder
            .as_deref()
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map(str::to_string);
        let Some(sink) = &self.sink else {
            return Ok(ToolResult {
                output: if zh {
                    "此渠道不支持创建任务,请在桌面端操作。".to_string()
                } else {
                    "This channel does not support creating tasks; please use the desktop app."
                        .to_string()
                },
                metadata: Some(json!({ "mutation_requested": false, "action": "create" })),
            });
        };
        sink.emit(LlmEvent::TaskMutationRequested {
            mutation_id: format!("tm_{}", uuid::Uuid::new_v4().simple()),
            conversation_id: self.conversation_id.clone(),
            action: "create".to_string(),
            title: Some(title),
            folder,
        });
        Ok(ToolResult {
            output: if zh {
                "已提交,等待前端校验执行(create)。快照在下回合更新;不要在同一回合用 list 确认。"
                    .to_string()
            } else {
                "Submitted for client-side validation (create). The snapshot updates next turn; \
                 do NOT call list to confirm in the same turn."
                    .to_string()
            },
            metadata: Some(json!({ "mutation_requested": true, "action": "create" })),
        })
    }

    fn list_result(&self, locale: Locale) -> ToolResult {
        // 空清单也是合法答案 —— 工具无条件注册,模型问「有哪些待办」
        // 时如实回答「没有」,而不是编造。
        if self.tasks.is_empty() {
            return ToolResult {
                output: if locale.is_zh() {
                    "(任务清单为空)".to_string()
                } else {
                    "(task list is empty)".to_string()
                },
                metadata: Some(json!({ "count": 0 })),
            };
        }
        // v36 三态:completed 优先于 in_progress(store 层已保证互斥,
        // 这里仍按序判断防御脏数据)。
        let line = |t: &TaskItem| {
            let mark = if t.completed {
                "x"
            } else if t.in_progress {
                "~"
            } else {
                " "
            };
            format!("- [{}] {}", mark, t.title)
        };
        // 有任务带文件夹时按组输出 —— 未分组在前(沿用旧的扁平行
        // 格式,不加组头),之后每个文件夹一节,节内顺序即首次出现顺序;
        // 全部未分组时保持旧的纯扁平输出,wire 渲染不发生变化。
        let has_folders = self.tasks.iter().any(|t| t.folder.is_some());
        let output = if !has_folders {
            self.tasks.iter().map(line).collect::<Vec<_>>().join("\n")
        } else {
            let mut sections: Vec<String> = Vec::new();
            let ungrouped = self
                .tasks
                .iter()
                .filter(|t| t.folder.is_none())
                .map(line)
                .collect::<Vec<_>>();
            if !ungrouped.is_empty() {
                sections.push(ungrouped.join("\n"));
            }
            let mut folder_names: Vec<&str> = Vec::new();
            for t in &self.tasks {
                if let Some(name) = t.folder.as_deref() {
                    if !folder_names.contains(&name) {
                        folder_names.push(name);
                    }
                }
            }
            for name in folder_names {
                let mut section = vec![format!("[{}]", name)];
                section.extend(
                    self.tasks
                        .iter()
                        .filter(|t| t.folder.as_deref() == Some(name))
                        .map(line),
                );
                sections.push(section.join("\n"));
            }
            sections.join("\n")
        };
        ToolResult {
            output,
            metadata: Some(json!({ "count": self.tasks.len() })),
        }
    }
}

#[async_trait]
impl Tool for TaskListTool {
    fn name(&self) -> &str {
        "task_list"
    }

    fn description(&self, locale: Locale) -> Cow<'_, str> {
        // zh 与本地化前逐字节一致(英文原文 + 「待办 / todos」gloss);
        // en 为纯英文译文(去掉 gloss)。
        Cow::Borrowed(if locale.is_zh() {
            "Read the user's task list (待办 / todos) and create new tasks. \
             `list` (default action) returns one line per task \
             (`- [ ] title` pending / `- [~] title` in progress / `- [x] title` done); \
             tasks belonging to a folder are \
             grouped under a `[folder name]` section, ungrouped tasks come first. Returns \
             a message saying the list is empty when there are no tasks. \
             `list` is a read-only snapshot. `create` (required: title; optional: folder — \
             the folder NAME) asks the client to add a task: the client validates and \
             applies it to the local store. The snapshot is taken at turn start, so do NOT \
             list to confirm in the same turn. Completing or deleting tasks stays \
             client-local."
        } else {
            "Read the user's task list (todos) and create new tasks. \
             `list` (default action) returns one line per task \
             (`- [ ] title` pending / `- [~] title` in progress / `- [x] title` done); \
             tasks belonging to a folder are \
             grouped under a `[folder name]` section, ungrouped tasks come first. Returns \
             a message saying the list is empty when there are no tasks. \
             `list` is a read-only snapshot. `create` (required: title; optional: folder — \
             the folder NAME) asks the client to add a task: the client validates and \
             applies it to the local store. The snapshot is taken at turn start, so do NOT \
             list to confirm in the same turn. Completing or deleting tasks stays \
             client-local."
        })
    }

    fn parameters_schema(&self, _locale: Locale) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "create"] },
                "title": { "type": "string" },
                "folder": { "type": "string" }
            }
        })
    }

    async fn execute(
        &self,
        args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        let args: TaskListArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        match args.action.as_deref() {
            // 缺省 action = 旧行为(向后兼容:旧会话只发无参 list 形态)。
            None | Some("list") => Ok(self.list_result(locale)),
            Some("create") if super::is_read_only_mutations_blocked() => Err(
                super::read_only_mutation_denied("task_list", "create", locale),
            ),
            Some("create") => self.create(&args, locale),
            Some(other) => Err(ToolError::InvalidArgs(format!("unknown action: {other}"))),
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

    /// 测试录制 sink:与 task_queue 测试的 QueueRecordingSink 同构,
    /// 供 create 断言 emit 出的事件。
    #[derive(Default)]
    struct TaskRecordingSink {
        recorded: Mutex<Vec<LlmEvent>>,
    }

    impl TaskRecordingSink {
        fn events(&self) -> Vec<LlmEvent> {
            self.recorded.lock().unwrap().clone()
        }
        fn event_count(&self) -> usize {
            self.recorded.lock().unwrap().len()
        }
    }

    impl LlmEventSink for TaskRecordingSink {
        fn emit(&self, event: LlmEvent) {
            self.recorded.lock().unwrap().push(event);
        }
    }

    fn make_tool(tasks: Vec<(&str, bool)>) -> TaskListTool {
        TaskListTool {
            tasks: tasks
                .into_iter()
                .map(|(title, completed)| TaskItem {
                    title: title.to_string(),
                    completed,
                    in_progress: false,
                    folder: None,
                })
                .collect(),
            sink: None,
            conversation_id: "conv-test".to_string(),
        }
    }

    fn make_tool_with_folders(tasks: Vec<(&str, bool, Option<&str>)>) -> TaskListTool {
        TaskListTool {
            tasks: tasks
                .into_iter()
                .map(|(title, completed, folder)| TaskItem {
                    title: title.to_string(),
                    completed,
                    in_progress: false,
                    folder: folder.map(|f| f.to_string()),
                })
                .collect(),
            sink: None,
            conversation_id: "conv-test".to_string(),
        }
    }

    fn make_tool_with_progress(tasks: Vec<(&str, bool, bool)>) -> TaskListTool {
        TaskListTool {
            tasks: tasks
                .into_iter()
                .map(|(title, completed, in_progress)| TaskItem {
                    title: title.to_string(),
                    completed,
                    in_progress,
                    folder: None,
                })
                .collect(),
            sink: None,
            conversation_id: "conv-test".to_string(),
        }
    }

    /// 带 sink 的 create 测试构造器。
    fn make_tool_with_sink() -> (TaskListTool, Arc<TaskRecordingSink>) {
        let sink = Arc::new(TaskRecordingSink::default());
        let tool = TaskListTool {
            tasks: vec![],
            sink: Some(sink.clone()),
            conversation_id: "conv-test".to_string(),
        };
        (tool, sink)
    }

    #[tokio::test]
    async fn renders_empty_task_list() {
        let tool = make_tool(vec![]);
        let r = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("empty list is a valid answer");
        assert!(
            r.output.contains("为空"),
            "empty list should say so, got: {}",
            r.output
        );
        assert_eq!(r.metadata.unwrap()["count"], 0);
    }

    #[tokio::test]
    async fn renders_mixed_completed_and_pending() {
        let tool = make_tool(vec![("买牛奶", false), ("写报告", true)]);
        let r = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("execute should succeed");
        assert!(r.output.contains("- [ ] 买牛奶"), "got: {}", r.output);
        assert!(r.output.contains("- [x] 写报告"), "got: {}", r.output);
        assert_eq!(r.metadata.unwrap()["count"], 2);
    }

    #[tokio::test]
    async fn tolerates_extra_args() {
        // schema 无参数,但模型可能幻觉出 filter 等字段 —— 忽略而不是报错。
        let tool = make_tool(vec![("写报告", false)]);
        let r = tool
            .execute(json!({ "filter": "all" }), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("extra args should be ignored");
        assert!(r.output.contains("写报告"));
    }

    #[test]
    fn tool_name_and_schema() {
        let tool = make_tool(vec![]);
        assert_eq!(tool.name(), "task_list");
        let schema = tool.parameters_schema(Locale::ZhCn);
        assert_eq!(schema["type"], "object");
        // 2026-10-04 受控写:schema 带 action 枚举(list/create),无
        // required(缺省 = list,向后兼容)。
        assert_eq!(
            schema["properties"]["action"]["enum"],
            json!(["list", "create"])
        );
        assert!(schema.get("required").is_none(), "got: {schema}");
        // 新契约必须写进 description:list 是只读快照,create 经客户端
        // 校验落库 —— 防止模型尝试在工具内直接改清单或幻觉出不存在的
        // mutation action。
        let desc = tool.description(Locale::ZhCn);
        assert!(desc.contains("read-only snapshot"), "got: {desc}");
        assert!(desc.contains("`create`"), "got: {desc}");
        assert!(desc.contains("client validates"), "got: {desc}");
    }

    #[test]
    fn task_item_deserializes_frontend_snapshot() {
        // wire 格式锁:src/lib/llmClient.ts 的 TaskSnapshotItem。
        let item: TaskItem =
            serde_json::from_str(r#"{"title":"买牛奶","completed":false}"#).unwrap();
        assert_eq!(item.title, "买牛奶");
        assert!(!item.completed);
        // completed 缺省 → false(老 payload 兜底)。
        let legacy: TaskItem = serde_json::from_str(r#"{"title":"写报告"}"#).unwrap();
        assert!(!legacy.completed);
        // v36: in_progress 缺省 → false(老 client 快照兜底)。
        assert!(!item.in_progress);
        assert!(!legacy.in_progress);
        // folder 字段(文件夹名字,非 id);缺省 → None(未分组)。
        assert!(item.folder.is_none());
        let grouped: TaskItem =
            serde_json::from_str(r#"{"title":"写报告","completed":true,"folder":"工作"}"#).unwrap();
        assert_eq!(grouped.folder.as_deref(), Some("工作"));
        let in_progress: TaskItem =
            serde_json::from_str(r#"{"title":"写报告","in_progress":true}"#).unwrap();
        assert!(in_progress.in_progress);
        assert!(!in_progress.completed);
    }

    #[tokio::test]
    async fn renders_in_progress_marker() {
        // v36 三态:- [~] 进行中;completed 与 in_progress 同 true 的脏
        // 数据按 completed 优先渲染(store 层已保证互斥,这里兜底)。
        let tool = make_tool_with_progress(vec![
            ("买牛奶", false, false),
            ("写报告", false, true),
            ("回邮件", true, false),
            ("脏数据", true, true),
        ]);
        let r = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("execute should succeed");
        assert_eq!(
            r.output,
            "- [ ] 买牛奶\n- [~] 写报告\n- [x] 回邮件\n- [x] 脏数据"
        );
    }

    #[tokio::test]
    async fn renders_grouped_by_folder_when_present() {
        // 有任务带文件夹时:未分组扁平行在前(无组头),文件夹按首次
        // 出现顺序各成一节([name] 组头)。
        let tool = make_tool_with_folders(vec![
            ("买牛奶", false, None),
            ("写报告", true, Some("工作")),
            ("交房租", false, Some("生活")),
            ("回邮件", false, Some("工作")),
        ]);
        let r = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("execute should succeed");
        let expected = "- [ ] 买牛奶\n[工作]\n- [x] 写报告\n- [ ] 回邮件\n[生活]\n- [ ] 交房租";
        assert_eq!(r.output, expected);
        assert_eq!(r.metadata.unwrap()["count"], 4);
    }

    #[tokio::test]
    async fn renders_flat_when_no_task_has_folder() {
        // 全部未分组时保持旧的纯扁平输出(渲染不随文件夹引入变化)。
        let tool = make_tool_with_folders(vec![("买牛奶", false, None), ("写报告", true, None)]);
        let r = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("execute should succeed");
        assert_eq!(r.output, "- [ ] 买牛奶\n- [x] 写报告");
    }

    // ─── create(2026-10-04 受控写) ─────────────────────────────────────

    #[tokio::test]
    async fn create_emits_task_mutation_requested() {
        let (tool, sink) = make_tool_with_sink();
        let r = tool
            .execute(
                json!({"action": "create", "title": "  买牛奶  ", "folder": " 生活 "}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("create should succeed");
        assert!(r.output.contains("已提交"), "got: {}", r.output);
        assert_eq!(r.metadata.unwrap()["mutation_requested"], true);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let LlmEvent::TaskMutationRequested {
            mutation_id,
            conversation_id,
            action,
            title,
            folder,
        } = &events[0]
        else {
            panic!("expected TaskMutationRequested, got: {:?}", events[0]);
        };
        assert!(mutation_id.starts_with("tm_"));
        assert_eq!(conversation_id, "conv-test");
        assert_eq!(action, "create");
        // title / folder 上 wire 前已 trim。
        assert_eq!(title.as_deref(), Some("买牛奶"));
        assert_eq!(folder.as_deref(), Some("生活"));
    }

    #[tokio::test]
    async fn create_without_folder_omits_folder() {
        let (tool, sink) = make_tool_with_sink();
        tool.execute(
            json!({"action": "create", "title": "写周报"}),
            dummy_abort_rx(),
            Locale::ZhCn,
        )
        .await
        .unwrap();
        let LlmEvent::TaskMutationRequested { folder, .. } = &sink.events()[0] else {
            panic!("expected TaskMutationRequested");
        };
        assert!(folder.is_none());
        // 空白 folder 视同未提供。
        tool.execute(
            json!({"action": "create", "title": "写月报", "folder": "   "}),
            dummy_abort_rx(),
            Locale::ZhCn,
        )
        .await
        .unwrap();
        let LlmEvent::TaskMutationRequested { folder, .. } = &sink.events()[1] else {
            panic!("expected TaskMutationRequested");
        };
        assert!(folder.is_none());
    }

    #[tokio::test]
    async fn create_without_sink_is_fail_closed() {
        // IM 渠道(sink=None):返回提示文本,不 emit、不 Err。
        let tool = make_tool(vec![]);
        let r = tool
            .execute(
                json!({"action": "create", "title": "买牛奶"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("no-sink create returns Ok hint text");
        assert!(r.output.contains("桌面端"), "got: {}", r.output);
        assert_eq!(r.metadata.unwrap()["mutation_requested"], false);
    }

    #[tokio::test]
    async fn create_rejects_empty_or_missing_title() {
        let (tool, sink) = make_tool_with_sink();
        for args in [
            json!({"action": "create"}),
            json!({"action": "create", "title": ""}),
            json!({"action": "create", "title": "   "}),
        ] {
            let label = args.to_string();
            let r = tool.execute(args, dummy_abort_rx(), Locale::ZhCn).await;
            assert!(r.is_err(), "expected Err for {label}");
            assert_eq!(sink.event_count(), 0);
        }
    }

    #[tokio::test]
    async fn create_rejects_overlong_title() {
        let (tool, sink) = make_tool_with_sink();
        let long = "很".repeat(MAX_TASK_TITLE_CHARS + 1);
        let r = tool
            .execute(
                json!({"action": "create", "title": long}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(r.is_err(), "overlong title must be rejected");
        assert_eq!(sink.event_count(), 0);
        // 恰好在上限内放行。
        let ok = "很".repeat(MAX_TASK_TITLE_CHARS);
        tool.execute(
            json!({"action": "create", "title": ok}),
            dummy_abort_rx(),
            Locale::ZhCn,
        )
        .await
        .expect("boundary length should pass");
        assert_eq!(sink.event_count(), 1);
    }

    #[tokio::test]
    async fn default_action_keeps_legacy_list_behavior() {
        // 缺省 action / 显式 list = 旧行为,不 emit 事件。
        let (tool, sink) = make_tool_with_sink();
        for args in [
            json!({}),
            json!({"action": "list"}),
            json!({"filter": "all"}),
        ] {
            let r = tool
                .execute(args, dummy_abort_rx(), Locale::ZhCn)
                .await
                .unwrap();
            assert!(r.output.contains("为空"), "got: {}", r.output);
        }
        assert_eq!(sink.event_count(), 0);
    }

    #[tokio::test]
    async fn unknown_action_is_invalid_args() {
        let tool = make_tool(vec![]);
        let r = tool
            .execute(
                json!({"action": "delete", "title": "x"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(r.is_err(), "unknown action must be rejected");
    }

    // ─── 本地化(R2/R3):en 文案断言(zh 用例保持原样,见上方) ─────────

    #[test]
    fn description_en_drops_chinese_gloss() {
        let tool = make_tool(vec![]);
        let zh = tool.description(Locale::ZhCn);
        assert!(zh.contains("待办 / todos"), "got: {zh}");
        let en = tool.description(Locale::En);
        assert!(en.contains("task list (todos)"), "got: {en}");
        assert!(en.contains("read-only snapshot"), "got: {en}");
        assert!(en.contains("client validates"), "got: {en}");
        assert!(
            !en.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "en 描述应为纯英文: {en}"
        );
    }

    #[tokio::test]
    async fn renders_empty_task_list_en() {
        let tool = make_tool(vec![]);
        let r = tool
            .execute(json!({}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert_eq!(r.output, "(task list is empty)");
    }

    #[tokio::test]
    async fn create_acceptance_marker_en() {
        let (tool, sink) = make_tool_with_sink();
        let r = tool
            .execute(
                json!({"action": "create", "title": "buy milk"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            r.output,
            "Submitted for client-side validation (create). The snapshot updates next turn; \
             do NOT call list to confirm in the same turn."
        );
        assert_eq!(sink.event_count(), 1);
    }

    #[tokio::test]
    async fn create_without_sink_en_hint() {
        // IM 渠道(sink=None)en 提示文本。
        let tool = make_tool(vec![]);
        let r = tool
            .execute(
                json!({"action": "create", "title": "buy milk"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_eq!(
            r.output,
            "This channel does not support creating tasks; please use the desktop app."
        );
        assert_eq!(r.metadata.unwrap()["mutation_requested"], false);
    }

    #[tokio::test]
    async fn create_error_messages_en() {
        let (tool, _sink) = make_tool_with_sink();
        let err = tool
            .execute(json!({"action": "create"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("requires a non-empty title"),
            "got: {err}"
        );
        let long = "x".repeat(MAX_TASK_TITLE_CHARS + 1);
        let err = tool
            .execute(
                json!({"action": "create", "title": long}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("title too long"), "got: {err}");
    }
}
