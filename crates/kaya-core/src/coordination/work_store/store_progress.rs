// 停滞时钟只接收持久语义事实。观测心跳、全局 revision 与模型猜测都不算进展。
use super::store_work::{read_assignment_tx, read_work_item_tx};
use super::*;
use crate::coordination::capabilities::stable_hash;
use crate::coordination::model::{clean_metadata, AgentInstanceKey};
use crate::coordination::source::{Actor, ActorKind, Trust};
use crate::coordination::work::{AssignmentReport, AssignmentState, ReportKind, ReportSource};
use rusqlite::{params, OptionalExtension};

pub(super) const PROGRESS_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS work_semantic_progress (
 work_item_id TEXT PRIMARY KEY REFERENCES work_items(work_item_id), revision INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS work_progress_receipts (
 work_item_id TEXT NOT NULL REFERENCES work_items(work_item_id), kind TEXT NOT NULL,
 identity_hash TEXT NOT NULL, PRIMARY KEY(work_item_id,kind,identity_hash)
);
CREATE TABLE IF NOT EXISTS work_report_receipts (
 report_id TEXT PRIMARY KEY, source_key TEXT NOT NULL UNIQUE, request_hash TEXT NOT NULL,
 work_item_id TEXT NOT NULL REFERENCES work_items(work_item_id),
 assignment_id TEXT NOT NULL REFERENCES assignments(assignment_id), report_json TEXT NOT NULL
);
"#;

pub(super) fn semantic_revision(conn: &rusqlite::Connection, id: &str) -> CoordinationResult<u64> {
    let value = conn
        .query_row(
            "SELECT revision FROM work_semantic_progress WHERE work_item_id=?1",
            params![id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0);
    u64::try_from(value)
        .map_err(|_| CoordinationError::StorageCorrupt("semantic_progress_revision"))
}
pub(super) fn record_progress_tx(
    conn: &rusqlite::Connection,
    id: &str,
    kind: &str,
    identity_hash: &str,
) -> CoordinationResult<bool> {
    let changed = conn.execute(
        "INSERT INTO work_progress_receipts VALUES(?1,?2,?3) ON CONFLICT DO NOTHING",
        params![id, kind, identity_hash],
    )?;
    if changed != 0 {
        conn.execute("INSERT INTO work_semantic_progress VALUES(?1,1) ON CONFLICT(work_item_id) DO UPDATE SET revision=revision+1",params![id])?;
    }
    Ok(changed != 0)
}
impl WorkStore {
    pub fn semantic_progress_revision(&self, id: &str) -> CoordinationResult<u64> {
        semantic_revision(&self.conn, id)
    }

    pub(crate) fn record_inferred_report(
        &mut self,
        input: ReportInput,
    ) -> CoordinationResult<StoredReport> {
        if [
            &input.work_item_id,
            &input.assignment_id,
            &input.source_trigger_id,
        ]
        .iter()
        .any(|value| !crate::coordination::plan::valid_id(value))
            || !crate::coordination::source::valid_bounded_identifier(&input.conversation_id, 256)
        {
            return Err(CoordinationError::InvalidWorkEntity("report_scope"));
        }
        let summary = clean_metadata(&input.summary, 512)
            .ok_or(CoordinationError::InvalidWorkEntity("report_summary"))?;
        if summary.trim().is_empty() {
            return Err(CoordinationError::InvalidWorkEntity("report_summary"));
        }
        let source_key = stable_hash(&(
            &input.work_item_id,
            &input.assignment_id,
            &input.conversation_id,
            &input.source_trigger_id,
        ));
        let request_hash = stable_hash(&(&source_key, &input.target, &input.kind, &summary));
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let existing:Option<(String,String,String)>=tx.query_row("SELECT report_id,request_hash,report_json FROM work_report_receipts WHERE source_key=?1",params![source_key],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional()?;
        if let Some((id, hash, json)) = existing {
            if hash != request_hash {
                return Err(CoordinationError::WorkRevisionConflict);
            }
            return Ok(StoredReport {
                report_id: id,
                report: serde_json::from_str(&json)
                    .map_err(|_| CoordinationError::StorageCorrupt("report_receipt"))?,
                duplicate: true,
            });
        }
        let item = read_work_item_tx(&tx, &input.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        let assignment = read_assignment_tx(&tx, &input.assignment_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if !item.is_open()
            || !item.is_managed()
            || item.owner_device_id != input.owner_device_id
            || item.coordinator_epoch != read_meta_u64(&tx, "task_scheduling_writer_epoch")?
            || assignment.work_item_id != item.work_item_id
            || assignment.agent_instance != input.target
            || assignment.state != AssignmentState::Running
        {
            return Err(CoordinationError::InvalidWorkEntity("report_scope"));
        }
        let current: bool = tx.query_row(
            "SELECT COUNT(*)=1 FROM assignments WHERE work_item_id=?1 AND state!='ended'",
            params![item.work_item_id],
            |row| row.get(0),
        )?;
        let subscribed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM subscriptions WHERE work_item_id=?1 AND thread_id=?2)",
            params![item.work_item_id, input.conversation_id],
            |row| row.get(0),
        )?;
        let source:Option<(String,String,String,String)>=tx.query_row("SELECT actor_json,trust,thread_ids_json,observed_at FROM triggers WHERE trigger_id=?1",params![input.source_trigger_id],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).optional()?;
        let (actor, trust, threads, observed) =
            source.ok_or(CoordinationError::InvalidWorkEntity("report_source"))?;
        let actor: Actor = serde_json::from_str(&actor)
            .map_err(|_| CoordinationError::StorageCorrupt("report_source"))?;
        let trust: Trust = serde_json::from_str(&trust)
            .map_err(|_| CoordinationError::StorageCorrupt("report_source"))?;
        let threads: Vec<String> = serde_json::from_str(&threads)
            .map_err(|_| CoordinationError::StorageCorrupt("report_source"))?;
        let observed = chrono::DateTime::parse_from_rfc3339(&observed)
            .map_err(|_| CoordinationError::StorageCorrupt("report_source"))?
            .with_timezone(&Utc);
        if !current
            || !subscribed
            || actor.kind != ActorKind::User
            || trust != Trust::AuthenticatedUser
            || !threads.contains(&input.conversation_id)
            || observed < assignment.started_at
        {
            return Err(CoordinationError::InvalidWorkEntity("report_source"));
        }
        let report = AssignmentReport {
            kind: input.kind,
            source: ReportSource::Inferred,
            summary,
            observed_at: Utc::now(),
        };
        let report_id = format!("rpt_{}", &source_key[..32]);
        let json = to_json(&report)?;
        tx.execute(
            "INSERT INTO work_report_receipts VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                report_id,
                source_key,
                request_hash,
                item.work_item_id,
                assignment.assignment_id,
                json
            ],
        )?;
        tx.execute(
            "UPDATE assignments SET latest_report_json=?1 WHERE assignment_id=?2",
            params![json, assignment.assignment_id],
        )?;
        // 仅报告投影更新，不改Work/Mandate/Claim，也不把模型陈述伪装成真实进展。
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(StoredReport {
            report_id,
            report,
            duplicate: false,
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ReportInput {
    pub owner_device_id: String,
    pub work_item_id: String,
    pub assignment_id: String,
    pub target: AgentInstanceKey,
    pub conversation_id: String,
    pub source_trigger_id: String,
    pub kind: ReportKind,
    pub summary: String,
}
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct StoredReport {
    pub report_id: String,
    pub report: AssignmentReport,
    pub duplicate: bool,
}

impl crate::coordination::engine::CoordinationEngine {
    pub(crate) async fn record_inferred_work_report(
        &self,
        work_id: String,
        conversation_id: String,
        source_trigger_id: String,
        kind: ReportKind,
        summary: String,
    ) -> CoordinationResult<StoredReport> {
        let assignments = self.store().list_assignments(work_id.clone()).await?;
        let active = assignments
            .iter()
            .filter(|assignment| assignment.state == AssignmentState::Running)
            .collect::<Vec<_>>();
        if active.len() != 1 {
            return Err(CoordinationError::InvalidWorkEntity("report_assignment"));
        }
        let assignment = active[0];
        let input = ReportInput {
            owner_device_id: self.device_id().into(),
            work_item_id: work_id,
            assignment_id: assignment.assignment_id.clone(),
            target: assignment.agent_instance.clone(),
            conversation_id,
            source_trigger_id,
            kind,
            summary,
        };
        self.store()
            .access(move |store| store.record_inferred_report(input))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::work::{Artifact, ArtifactKind, ArtifactValidity};
    fn running(store: &mut WorkStore) -> crate::coordination::work::Assignment {
        let item = super::super::store_dispatch::tests::accept(store);
        let result = store
            .dispatch(&super::super::store_dispatch::tests::command(&item, false))
            .unwrap();
        let claim = result.claim.unwrap();
        store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .unwrap();
        store
            .list_assignments(&item.work_item_id)
            .unwrap()
            .remove(0)
    }
    fn source(
        store: &mut WorkStore,
        id: &str,
        kind: ActorKind,
        at: chrono::DateTime<Utc>,
    ) -> String {
        use crate::coordination::source::*;
        store
            .consume_event(ConsumeEventCommand {
                source_id: "chat-report".into(),
                source_event_id: id.into(),
                cursor_sequence: None,
                thread_ids: vec!["conversation-1".into()],
                actor: Actor {
                    kind,
                    id: Some("local_user".into()),
                },
                trust: Trust::AuthenticatedUser,
                payload_ref: format!("report:{id}"),
                observed_at: at,
                disposition: Disposition::Evaluated,
                decision: DecisionInput {
                    kind: DecisionKind::Ignore,
                    reason_code: "report_context".into(),
                    policy_version: "policy-1".into(),
                    work_refs: vec![],
                },
                outbox: vec![],
            })
            .unwrap()
            .trigger
            .trigger_id
    }
    #[test]
    fn real_artifact_and_manual_evidence_advance_but_duplicate_content_and_other_work_revisions_do_not(
    ) {
        let (_dir, mut store) = super::super::store_dispatch::tests::store();
        let item = super::super::store_dispatch::tests::accept(&mut store);
        assert_eq!(
            store
                .semantic_progress_revision(&item.work_item_id)
                .unwrap(),
            0
        );
        let artifact = Artifact {
            artifact_id: "art_progress".into(),
            kind: ArtifactKind::FileSet,
            project_id: item.project_id.clone().unwrap(),
            logical_name: Some("契约".into()),
            revision: 1,
            content_hash: Some("a".repeat(64)),
            source_assignment: None,
            validity: ArtifactValidity::Valid,
            validity_revision: 1,
            validity_reason: None,
            created_at: Utc::now(),
        };
        store
            .register_work_artifact("device-a", &item.work_item_id, &artifact, item.revision)
            .unwrap();
        assert_eq!(
            store
                .semantic_progress_revision(&item.work_item_id)
                .unwrap(),
            1
        );
        let item = store.work_item(&item.work_item_id).unwrap().unwrap();
        let mut duplicate = artifact;
        duplicate.artifact_id = "art_duplicate".into();
        store
            .register_work_artifact("device-a", &item.work_item_id, &duplicate, item.revision)
            .unwrap();
        assert_eq!(
            store
                .semantic_progress_revision(&item.work_item_id)
                .unwrap(),
            1
        );
        let item = store.work_item(&item.work_item_id).unwrap().unwrap();
        store
            .register_manual_evidence(
                "device-a",
                &item.work_item_id,
                item.revision,
                "人工核验契约测试通过",
            )
            .unwrap();
        assert_eq!(
            store
                .semantic_progress_revision(&item.work_item_id)
                .unwrap(),
            2
        );
        let tx = store.conn.transaction().unwrap();
        bump_work_revision(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            store
                .semantic_progress_revision(&item.work_item_id)
                .unwrap(),
            2
        );
    }

    #[test]
    fn report_is_durable_inferred_scoped_and_idempotent_without_acceptance_or_fake_progress() {
        use crate::coordination::work::{Subscription, SubscriptionMode};
        let (dir, mut store) = super::super::store_dispatch::tests::store();
        let assignment = running(&mut store);
        store
            .insert_subscription(&Subscription {
                work_item_id: "wi_1".into(),
                thread_id: "conversation-1".into(),
                mode: SubscriptionMode::Owner,
                created_at: Utc::now(),
            })
            .unwrap();
        let trigger = source(&mut store, "turn-report", ActorKind::User, Utc::now());
        let input = ReportInput {
            owner_device_id: "device-a".into(),
            work_item_id: "wi_1".into(),
            assignment_id: assignment.assignment_id.clone(),
            target: assignment.agent_instance.clone(),
            conversation_id: "conversation-1".into(),
            source_trigger_id: trigger,
            kind: ReportKind::Ready,
            summary: "报告建议检查完成，secret=sk-test-abcdefghijklmnopqrstuvwxyz123456789".into(),
        };
        let stored = store.record_inferred_report(input.clone()).unwrap();
        assert_eq!(stored.report.source, ReportSource::Inferred);
        assert!(!stored.report.summary.contains("sk-test-"));
        assert!(
            store
                .record_inferred_report(input.clone())
                .unwrap()
                .duplicate
        );
        let mut changed = input.clone();
        changed.summary = "同一回合改变报告".into();
        assert!(store.record_inferred_report(changed).is_err());
        assert_eq!(store.semantic_progress_revision("wi_1").unwrap(), 0);
        assert!(store.list_acceptances("wi_1").unwrap().is_empty());
        assert!(store
            .execution_claim(assignment.claim_id.as_deref().unwrap())
            .unwrap()
            .unwrap()
            .is_held());
        let latest = store
            .assignment(&assignment.assignment_id)
            .unwrap()
            .unwrap()
            .latest_report
            .unwrap();
        assert_eq!(latest, stored.report);
        let mut wrong = input.clone();
        wrong.conversation_id = "other-conversation".into();
        assert!(store.record_inferred_report(wrong).is_err());
        let mut old = input.clone();
        old.source_trigger_id = source(
            &mut store,
            "old-turn",
            ActorKind::User,
            assignment.started_at - chrono::Duration::seconds(1),
        );
        assert!(store.record_inferred_report(old).is_err());
        let mut bot = input;
        bot.source_trigger_id = source(&mut store, "bot-turn", ActorKind::Bot, Utc::now());
        assert!(store.record_inferred_report(bot).is_err());
        drop(store);
        let store = WorkStore::open(dir.path().join("work.sqlite3")).unwrap();
        assert_eq!(
            store
                .assignment(&assignment.assignment_id)
                .unwrap()
                .unwrap()
                .latest_report,
            Some(latest)
        );
        assert_eq!(store.semantic_progress_revision("wi_1").unwrap(), 0);
    }

    #[test]
    fn real_progress_resets_stall_clock_but_heartbeat_and_inferred_reports_do_not_and_restart_is_cold(
    ) {
        use crate::coordination::proactivity::{PolicyUpdateCommand, ProactivityMode};
        use crate::coordination::stall::{StallFacts, StallState};
        let (dir, mut store) = super::super::store_dispatch::tests::store();
        store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: 0,
                mode: ProactivityMode::Observe,
                stall_after_ms: 60_000,
                watchdog_enabled: true,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        // 先配置当前 Policy，再创建许可；Policy 更新会 fence 已许可的执行。
        let assignment = running(&mut store);
        let facts = StallFacts {
            instance: assignment.agent_instance.clone(),
            running: true,
            held_claim: true,
            fresh: true,
            presence_known: true,
            waiting_on: crate::coordination::work::WaitingOn::Worker,
            semantic_progress_revision: u64::MAX,
        };
        let now = Utc::now();
        let baseline = store
            .update_stall_sample(assignment.assignment_id.clone(), None, facts.clone(), now)
            .unwrap();
        assert_eq!(
            baseline.last_progress_revision, 0,
            "caller cannot fabricate semantic progress"
        );
        let stalled = store
            .update_stall_sample(
                assignment.assignment_id.clone(),
                Some(baseline.revision),
                facts.clone(),
                now + chrono::Duration::seconds(61),
            )
            .unwrap();
        assert_eq!(stalled.state, StallState::Stalled);
        let item = store.work_item("wi_1").unwrap().unwrap();
        let artifact = Artifact {
            artifact_id: "art_stall".into(),
            kind: ArtifactKind::TestReport,
            project_id: item.project_id.unwrap(),
            logical_name: Some("契约测试".into()),
            revision: 1,
            content_hash: Some("b".repeat(64)),
            source_assignment: Some(assignment.assignment_id.clone()),
            validity: ArtifactValidity::Valid,
            validity_revision: 1,
            validity_reason: None,
            created_at: Utc::now(),
        };
        store
            .register_work_artifact("device-a", "wi_1", &artifact, item.revision)
            .unwrap();
        let healthy = store
            .update_stall_sample(
                assignment.assignment_id.clone(),
                Some(stalled.revision),
                facts.clone(),
                now + chrono::Duration::seconds(62),
            )
            .unwrap();
        assert_eq!(healthy.state, StallState::Healthy);
        assert_eq!(healthy.last_progress_revision, 1);
        let stalled = store
            .update_stall_sample(
                assignment.assignment_id.clone(),
                Some(healthy.revision),
                facts.clone(),
                now + chrono::Duration::seconds(123),
            )
            .unwrap();
        assert_eq!(stalled.state, StallState::Stalled);
        let item = store.work_item("wi_1").unwrap().unwrap();
        store
            .register_manual_evidence("device-a", "wi_1", item.revision, "人工核验第二轮契约通过")
            .unwrap();
        let healthy = store
            .update_stall_sample(
                assignment.assignment_id.clone(),
                Some(stalled.revision),
                facts.clone(),
                now + chrono::Duration::seconds(124),
            )
            .unwrap();
        assert_eq!(healthy.state, StallState::Healthy);
        assert_eq!(healthy.last_progress_revision, 2);
        drop(store);
        let mut store = WorkStore::open(dir.path().join("work.sqlite3")).unwrap();
        store.reset_stall_baselines().unwrap();
        let cold = store.stall_samples().unwrap().remove(0);
        assert_eq!(cold.state, StallState::Unknown);
        let resumed = store
            .update_stall_sample(
                assignment.assignment_id,
                Some(cold.revision),
                facts,
                now + chrono::Duration::hours(2),
            )
            .unwrap();
        assert_eq!(resumed.state, StallState::Healthy);
        assert_eq!(resumed.last_progress_revision, 2);
    }

    #[tokio::test]
    async fn actual_task_queue_report_reaches_durable_assignment_projection_without_authority_effects(
    ) {
        use crate::coordination::work::{Subscription, SubscriptionMode};
        use crate::llm::{
            locale::Locale,
            tool_registry::{dummy_abort_rx, Tool},
        };
        struct Quiet;
        impl crate::llm::agent_events::LlmEventSink for Quiet {
            fn emit(&self, _: crate::llm::events::LlmEvent) {
                panic!("coordination report must not emit legacy queue or Chat events");
            }
        }
        let (dir, mut store) = super::super::store_dispatch::tests::store();
        let assignment = running(&mut store);
        store
            .insert_subscription(&Subscription {
                work_item_id: "wi_1".into(),
                thread_id: "conversation-1".into(),
                mode: SubscriptionMode::Owner,
                created_at: Utc::now(),
            })
            .unwrap();
        let trigger = source(&mut store, "actual-report", ActorKind::User, Utc::now());
        drop(store);
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            dir.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .unwrap();
        let tool = crate::llm::tools::task_queue::TaskQueueTool {
            queue_item_ids: vec![],
            queue: vec![],
            sink: std::sync::Arc::new(Quiet),
            conversation_id: "conversation-1".into(),
            coordination: Some(engine.clone()),
            source_trigger_id: Some(trigger),
            local_tabs: None,
            state_registry: None,
            remote_bridge: None,
            strict_scrub: false,
        };
        let args = serde_json::json!({"action":"report","item_id":"wi_1","verdict":"in_progress","verdict_summary":"已检查一轮契约，等待用户核验"});
        let first = tool
            .execute(args.clone(), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        let first: serde_json::Value = serde_json::from_str(&first.output).unwrap();
        assert_eq!(first["source"], "inferred");
        assert_eq!(first["duplicate"], false);
        let second = tool
            .execute(args, dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        let second: serde_json::Value = serde_json::from_str(&second.output).unwrap();
        assert_eq!(second["duplicate"], true);
        assert_eq!(first["report_id"], second["report_id"]);
        let stored = engine
            .store()
            .assignment(assignment.assignment_id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.latest_report.unwrap().source, ReportSource::Inferred);
        assert_eq!(stored.state, AssignmentState::Running);
        assert!(engine
            .store()
            .list_acceptances("wi_1".into())
            .await
            .unwrap()
            .is_empty());
        assert!(engine
            .execution()
            .claim(assignment.claim_id.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap()
            .is_held());
        actor.shutdown().await.unwrap();
    }
}
