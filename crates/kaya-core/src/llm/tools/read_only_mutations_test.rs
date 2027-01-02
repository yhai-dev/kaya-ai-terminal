use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use super::agent_manage::{AgentActionKind, AgentActionStarter, AgentManageTool};
use super::task_list::{TaskItem, TaskListTool};
use super::task_queue::{QueueItem, QueueItemState, TaskQueueTool};
use super::{is_read_only_mutations_blocked, scope_read_only_mutations};
use crate::agents::methods::ToolchainProbe;
use crate::llm::agent_events::LlmEventSink;
use crate::llm::events::LlmEvent;
use crate::llm::locale::Locale;
use crate::llm::scrub::ScrubLevel;
use crate::llm::tool_registry::{dummy_abort_rx, DeniedStage, Tool, ToolError};

#[derive(Default)]
struct RecordingStarter {
    calls: Mutex<Vec<(String, AgentActionKind)>>,
}

#[async_trait]
impl AgentActionStarter for RecordingStarter {
    async fn start(&self, agent_id: &str, kind: AgentActionKind) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push((agent_id.to_string(), kind));
        Ok(())
    }
}

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<LlmEvent>>,
}

impl RecordingSink {
    fn count(&self) -> usize {
        self.events.lock().unwrap().len()
    }
}

impl LlmEventSink for RecordingSink {
    fn emit(&self, event: LlmEvent) {
        self.events.lock().unwrap().push(event);
    }
}

fn make_agent_manage(starter: Arc<RecordingStarter>) -> AgentManageTool {
    AgentManageTool {
        catalog_dir: None,
        bundle_dirs: Some(vec![]),
        toolchain_probe: Some(ToolchainProbe::default()),
        scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Minimal)),
        starter,
    }
}

fn make_task_queue(sink: Arc<RecordingSink>) -> TaskQueueTool {
    TaskQueueTool {
        queue: vec![QueueItem {
            id: "q_1".into(),
            seq: 1,
            title: "Audit".into(),
            brief: "Check status".into(),
            state: QueueItemState::Running,
            target_agent_id: "claude-code".into(),
            target_pane_id: None,
            target_device_id: None,
            precondition: None,
            fail_reason: None,
            reflection: None,
            fail_cause: None,
        }],
        queue_item_ids: vec![],
        sink,
        conversation_id: "conv-ro-test".into(),
        coordination: None,
        source_trigger_id: Some("trig-ro".into()),
        local_tabs: None,
        state_registry: None,
        remote_bridge: None,
        strict_scrub: false,
    }
}

fn make_task_list(sink: Arc<RecordingSink>) -> TaskListTool {
    TaskListTool {
        tasks: vec![TaskItem {
            title: "Inspect logs".into(),
            completed: false,
            in_progress: false,
            folder: None,
        }],
        sink: Some(sink),
        conversation_id: "conv-ro-test".into(),
    }
}

#[tokio::test]
async fn agent_manage_read_only_allows_status_and_blocks_all_mutations() {
    assert!(!is_read_only_mutations_blocked());
    let starter = Arc::new(RecordingStarter::default());
    let tool = make_agent_manage(starter.clone());

    // 开启只读门控：status 放行；install / update / uninstall 全部返回 Policy Denied 且 starter 零调用
    scope_read_only_mutations(true, async {
        let st = tool
            .execute(
                json!({"action": "status", "agent_id": "claude-code"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .expect("status must succeed under read-only");
        assert!(!st.output.is_empty());

        for (action, locale, expected_substr) in [
            ("install", Locale::En, "read-only"),
            ("update", Locale::ZhCn, "只读模式"),
            ("uninstall", Locale::En, "uninstall"),
        ] {
            let err = tool
                .execute(
                    json!({"action": action, "agent_id": "claude-code"}),
                    dummy_abort_rx(),
                    locale,
                )
                .await
                .expect_err("mutation must be denied under read-only");
            assert!(
                matches!(err, ToolError::Denied { stage: DeniedStage::Policy, ref reason } if reason.contains(expected_substr)),
                "unexpected error for {action}: {err:?}"
            );
        }
        assert_eq!(starter.calls.lock().unwrap().len(), 0);

        // 未知 action 仍精确归类为 InvalidArgs，不被误判为 Policy Denied
        assert!(matches!(
            tool.execute(
                json!({"action": "purge", "agent_id": "claude-code"}),
                dummy_abort_rx(),
                Locale::En
            )
            .await,
            Err(ToolError::InvalidArgs(_))
        ));
    })
    .await;

    // 显式关闭门控与未包裹默认态：变更照常执行
    scope_read_only_mutations(false, async {
        tool.execute(
            json!({"action": "install", "agent_id": "claude-code"}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .expect("install allowed when read_only=false");
    })
    .await;
    tool.execute(
        json!({"action": "update", "agent_id": "claude-code"}),
        dummy_abort_rx(),
        Locale::En,
    )
    .await
    .expect("update allowed when unscoped");
    assert_eq!(starter.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn task_queue_legacy_and_coordination_read_only_allows_list_and_blocks_mutations() {
    let sink = Arc::new(RecordingSink::default());
    let tool = make_task_queue(sink.clone());

    // 1. Legacy 路径：只读放行 list，阻断 6 类变更动作，保留未知动作 InvalidArgs
    scope_read_only_mutations(true, async {
        let list = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::En)
            .await
            .expect("legacy list must succeed");
        assert!(list.output.contains("Audit"));

        for payload in [
            json!({"action": "create", "title": "t", "brief": "b", "target_agent_id": "claude-code"}),
            json!({"action": "dispatch", "item_id": "q_1"}),
            json!({"action": "report", "item_id": "q_1", "verdict": "completed"}),
            json!({"action": "reflect", "item_id": "q_1", "cause": "env_issue", "suggestion": "retry"}),
            json!({"action": "propose_plan"}),
            json!({"action": "propose_adopt", "item_id": "w_1"}),
        ] {
            let err = tool
                .execute(payload.clone(), dummy_abort_rx(), Locale::En)
                .await
                .expect_err("legacy mutation must be denied under read-only");
            assert!(
                matches!(err, ToolError::Denied { stage: DeniedStage::Policy, .. }),
                "unexpected error for {payload}: {err:?}"
            );
        }
        assert_eq!(sink.count(), 0);

        assert!(matches!(
            tool.execute(json!({"action": "bogus"}), dummy_abort_rx(), Locale::En)
                .await,
            Err(ToolError::InvalidArgs(_))
        ));
    })
    .await;

    // Legacy 放行对照组（scoped=false 与默认未包裹）
    scope_read_only_mutations(false, async {
        tool.execute(
            json!({"action": "create", "title": "t", "brief": "b", "target_agent_id": "claude-code"}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .expect("create allowed when read_only=false");
    })
    .await;
    tool.execute(
        json!({"action": "dispatch", "item_id": "q_1"}),
        dummy_abort_rx(),
        Locale::En,
    )
    .await
    .expect("dispatch allowed when unscoped");
    assert_eq!(sink.count(), 2);

    // 2. Coordination 路径：只读放行 list，阻断 propose_plan / propose_adopt / report / reflect / create / dispatch
    let dir = tempfile::tempdir().unwrap();
    let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
        dir.path().join("work.sqlite3"),
        "device-ro".into(),
    )
    .unwrap();
    engine.recover().await.unwrap();
    engine
        .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
        .await
        .unwrap();
    engine.cutover_complete(1).await.unwrap();

    let coord_sink = Arc::new(RecordingSink::default());
    let mut coord_tool = make_task_queue(coord_sink.clone());
    coord_tool.coordination = Some(engine);

    scope_read_only_mutations(true, async {
        let list = coord_tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::En)
            .await
            .expect("coordination list must succeed under read-only");
        assert!(list.output.contains("policy_version"));

        for action in [
            "propose_plan",
            "propose_adopt",
            "report",
            "reflect",
            "create",
            "dispatch",
        ] {
            let err = coord_tool
                .execute(
                    json!({"action": action, "item_id": "w_1"}),
                    dummy_abort_rx(),
                    Locale::ZhCn,
                )
                .await
                .expect_err("coordination mutation must be denied under read-only");
            assert!(
                matches!(
                    err,
                    ToolError::Denied {
                        stage: DeniedStage::Policy,
                        ..
                    }
                ),
                "unexpected error for coordination {action}: {err:?}"
            );
        }
        assert_eq!(coord_sink.count(), 0);
    })
    .await;

    // Coordination 放行对照组：关闭只读后 propose_adopt 不再被 Policy 拦截（进入正常 TargetNotFound 校验）
    scope_read_only_mutations(false, async {
        let err = coord_tool
            .execute(
                json!({"action": "propose_adopt", "item_id": "w_missing"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .expect_err("missing work item returns TargetNotFound");
        assert!(matches!(err, ToolError::TargetNotFound(_)), "got {err:?}");
    })
    .await;

    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn task_list_read_only_allows_default_and_list_and_blocks_create() {
    let sink = Arc::new(RecordingSink::default());
    let tool = make_task_list(sink.clone());

    scope_read_only_mutations(true, async {
        // 缺省 action 与显式 list 均放行
        let default_res = tool
            .execute(json!({}), dummy_abort_rx(), Locale::En)
            .await
            .expect("default omitted action must succeed");
        assert!(default_res.output.contains("Inspect logs"));
        let list_res = tool
            .execute(json!({"action": "list"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("explicit list must succeed");
        assert!(list_res.output.contains("Inspect logs"));

        // create 被策略拒绝且零事件发出
        let err = tool
            .execute(
                json!({"action": "create", "title": "Write report"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .expect_err("create must be denied under read-only");
        assert!(matches!(
            err,
            ToolError::Denied {
                stage: DeniedStage::Policy,
                ..
            }
        ));
        assert_eq!(sink.count(), 0);

        // 未知 action 仍返回 InvalidArgs
        assert!(matches!(
            tool.execute(json!({"action": "delete"}), dummy_abort_rx(), Locale::En)
                .await,
            Err(ToolError::InvalidArgs(_))
        ));
    })
    .await;

    // 放行对照组（scoped=false 与默认未包裹）
    scope_read_only_mutations(false, async {
        tool.execute(
            json!({"action": "create", "title": "Allowed task 1"}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .expect("create allowed when read_only=false");
    })
    .await;
    tool.execute(
        json!({"action": "create", "title": "Allowed task 2"}),
        dummy_abort_rx(),
        Locale::En,
    )
    .await
    .expect("create allowed when unscoped");
    assert_eq!(sink.count(), 2);
}
