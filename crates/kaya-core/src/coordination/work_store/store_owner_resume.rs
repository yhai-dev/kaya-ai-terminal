//! Owner 新执行恢复：原目标来源和当前观察分开，最终仍在 Source 事务内重新核对。
use super::*;
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::work::{Assignment, WorkItem};
use crate::coordination::work_store::store_execution::ReservationTarget;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResumeSelection {
    instance: AgentInstanceKey,
    recovery_of: Option<String>,
    source_hash: String,
    work_revision: u64,
}

// 不支持serde且字段私有；壳层不能把caller的alive bool包装成受信事实。
#[derive(Debug, Clone)]
pub(crate) struct TrustedResumeTarget {
    selection: ResumeSelection,
    observed: ReservationTarget,
}
impl TrustedResumeTarget {
    pub(super) fn for_selection(&self, selection: &ResumeSelection) -> Option<ReservationTarget> {
        (&self.selection == selection && self.observed.alive).then(|| self.observed.clone())
    }
}

pub(super) enum ResumeCandidate {
    Blocked,
    Missing,
    Target(ResumeSelection),
}

pub(super) fn resume_candidate(
    conn: &rusqlite::Connection,
    item: &WorkItem,
) -> CoordinationResult<ResumeCandidate> {
    let mut statement = conn
        .prepare("SELECT assignment_id FROM assignments WHERE work_item_id=?1 ORDER BY attempt")?;
    let ids = statement
        .query_map(params![item.work_item_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let assignments = ids
        .iter()
        .map(|id| read_assignment_tx(conn, id)?.ok_or(CoordinationError::UnknownWorkEntity))
        .collect::<CoordinationResult<Vec<Assignment>>>()?;
    if assignments
        .iter()
        .any(|a| a.state != AssignmentState::Ended || a.active_children != 0)
    {
        return Ok(ResumeCandidate::Blocked);
    }
    let unsettled: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM execution_claims c JOIN assignments a ON a.assignment_id=c.current_assignment_id WHERE a.work_item_id=?1 AND c.occupancy!='released') OR EXISTS(SELECT 1 FROM execution_reservations r JOIN assignments a ON a.assignment_id=r.assignment_id WHERE a.work_item_id=?1 AND r.state NOT IN ('released','denied')) OR EXISTS(SELECT 1 FROM execution_outbox_effects WHERE work_item_id=?1 AND state IN ('pending','executing','ambiguous'))", params![item.work_item_id], |row| row.get(0))?;
    if unsettled {
        return Ok(ResumeCandidate::Blocked);
    }
    if let Some(last) = assignments.last() {
        if !last.agent_instance.has_required_identity() {
            return Ok(ResumeCandidate::Missing);
        }
        return Ok(ResumeCandidate::Target(ResumeSelection {
            instance: last.agent_instance.clone(),
            recovery_of: Some(last.assignment_id.clone()),
            source_hash: crate::coordination::capabilities::stable_hash(last),
            work_revision: item.revision,
        }));
    }
    let raw: Option<(String, i64, String)> = conn
        .query_row(
            "SELECT plan_id,plan_revision,target_json FROM work_targets WHERE work_item_id=?1",
            params![item.work_item_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((plan_id, revision, raw)) = raw else {
        return Ok(ResumeCandidate::Missing);
    };
    let revision = u64::try_from(revision)
        .map_err(|_| CoordinationError::StorageCorrupt("work_target_revision"))?;
    if item.plan_id.as_deref() != Some(plan_id.as_str()) {
        return Ok(ResumeCandidate::Missing);
    }
    let node: crate::coordination::plan::PlanNode =
        serde_json::from_str(&raw).map_err(|_| CoordinationError::StorageCorrupt("work_target"))?;
    let Some(plan) = super::super::store_plan::read_plan(conn, &plan_id, revision)? else {
        return Ok(ResumeCandidate::Missing);
    };
    let mandate = read_mandate_tx(
        conn,
        item.mandate_id
            .as_deref()
            .ok_or(CoordinationError::UnknownWorkEntity)?,
    )?
    .ok_or(CoordinationError::UnknownWorkEntity)?;
    if plan.status != crate::coordination::plan::PlanStatus::Approved
        || crate::coordination::plan::validate_plan(&plan).is_err()
        || mandate.plan_revision != Some(revision)
        || mandate.approved_plan_hash.as_ref() != Some(&plan.plan_hash)
        || !plan.nodes.contains(&node)
        || node.work_item_id != item.work_item_id
        || Some(node.project_id.as_str()) != item.project_id.as_deref()
        || node.declared_write_scope != item.declared_write_scope
        || node.required_resources != item.required_resources
        || node.action_scope != mandate.action_scope
    {
        return Ok(ResumeCandidate::Missing);
    }
    let Some(instance) = node
        .target
        .clone()
        .filter(AgentInstanceKey::has_required_identity)
    else {
        return Ok(ResumeCandidate::Missing);
    };
    Ok(ResumeCandidate::Target(ResumeSelection {
        instance,
        recovery_of: None,
        source_hash: crate::coordination::capabilities::stable_hash(&(plan_id, revision, node)),
        work_revision: item.revision,
    }))
}

pub(super) fn selection_is_local(selection: &ResumeSelection, owner: &str) -> bool {
    selection.instance.device_id == owner
}

pub(super) fn resume_dispatch(
    tx: &rusqlite::Transaction<'_>,
    item: &WorkItem,
    selection: &ResumeSelection,
    observed: Option<ReservationTarget>,
    trigger_id: &str,
    input: &OwnerInputReference,
    histories: &mut std::collections::HashMap<
        String,
        std::sync::Arc<crate::agents::state_registry::CancellationObservationHistory>,
    >,
) -> CoordinationResult<OwnerContinuation> {
    let mandate = read_mandate_tx(
        tx,
        item.mandate_id
            .as_deref()
            .ok_or(CoordinationError::UnknownWorkEntity)?,
    )?
    .ok_or(CoordinationError::UnknownWorkEntity)?;
    if !selection_is_local(selection, &item.owner_device_id) {
        return Err(CoordinationError::InvalidWorkEntity(
            "owner_resume_unavailable",
        ));
    }
    let effect_id = format!("eff_owner_{trigger_id}");
    let payload = input.resume_payload_ref();
    let result = super::super::store_dispatch::dispatch_tx(
        tx,
        &super::super::store_dispatch::DispatchCommand {
            begin: super::super::store_lifecycle::BeginAssignmentCommand {
                owner_device_id: item.owner_device_id.clone(),
                work_item_id: item.work_item_id.clone(),
                assignment_id: super::super::new_id("as"),
                agent_instance: selection.instance.clone(),
                recovery_of: selection.recovery_of.clone(),
                expected_work_revision: item.revision,
                expected_mandate_revision: mandate.revision,
                now: chrono::Utc::now(),
            },
            reservation_id: super::super::new_id("rsv"),
            reserve_effect_id: super::super::new_id("eff"),
            dispatch_effect_id: effect_id.clone(),
            target: observed,
        },
        histories,
        Some(&payload),
    )?;
    if result.claim.is_none() || result.reservation.state != ReservationState::Accepted {
        return Err(CoordinationError::InvalidWorkEntity(
            "owner_resume_unavailable",
        ));
    }
    tx.execute(
        "UPDATE work_items SET current_acceptance_id=NULL WHERE work_item_id=?1",
        params![item.work_item_id],
    )?;
    let effect = read_effect_tx(tx, &effect_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
    Ok(OwnerContinuation {
        mode: OwnerContinuationMode::ResumeNewExecution,
        effect,
        assignment_revision: result.assignment.revision,
    })
}

impl crate::coordination::engine::CoordinationEngine {
    pub async fn route_owner_admission(
        &self,
        command: RouterAdmissionCommand,
        registry: &crate::agents::state_registry::AgentStateRegistry,
    ) -> CoordinationResult<RouterAdmissionReceipt> {
        let target = if let Some(context) = command
            .context
            .as_ref()
            .filter(|_| command.owner_input.is_some())
        {
            let id = context.work_item_id.clone();
            let candidate = self
                .store()
                .access(move |store| {
                    let Some(item) = store.work_item(&id)? else {
                        return Ok(None);
                    };
                    Ok(match resume_candidate(&store.conn, &item)? {
                        ResumeCandidate::Target(selection) => Some(selection),
                        _ => None,
                    })
                })
                .await?;
            candidate
                .filter(|selection| selection.instance.device_id == self.device_id())
                .map(|selection| {
                    let observed = self
                        .execution()
                        .reservation_target(registry, &selection.instance);
                    TrustedResumeTarget {
                        selection,
                        observed,
                    }
                })
        } else {
            None
        };
        self.store()
            .access(move |store| store.route_admission_with_target(command, target))
            .await
    }
}

#[cfg(all(test, feature = "isolated-test"))]
mod tests {
    use super::*;
    use crate::agents::state_registry::{
        new_agent_state_registry, reconcile_observed_instance, seed, update_registry_cwd,
        AgentRunState,
    };
    use crate::coordination::engine::CoordinationEngine;
    use crate::coordination::model::AgentInstanceKey;
    use crate::coordination::owner_input::{OwnerContinuationPayload, OwnerInputVault};
    use crate::coordination::plan::{PlanDraft, PlanNode};
    use crate::coordination::source::Actor;
    use crate::coordination::work::{AcceptanceCriterion, ActionScope, WaitingOn, WorkOutcome};
    use crate::g2_safety_audit::{global, AuditEventKind, NonPtyEffectKind};

    #[tokio::test]
    async fn owner_resume_dispatch_records_coordination_dispatch_audit_effect() {
        let directory = tempfile::Builder::new()
            .prefix("owner-resume-audit-")
            .tempdir_in(if cfg!(target_os = "macos") {
                std::path::PathBuf::from("/private/tmp")
            } else {
                std::env::temp_dir()
            })
            .unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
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
            .unwrap();
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "resume-pane",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "resume-pane", "claude-code", Some("42:100"));
        update_registry_cwd(&registry, "resume-pane", root.to_str().unwrap());
        let target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "resume-pane".into(),
            agent_id: "claude-code".into(),
            generation: "42:100".into(),
            native_session_id: None,
        };
        let plan = engine
            .store()
            .save_plan_draft(
                PlanDraft {
                    plan_id: None,
                    expected_revision: None,
                    source_trigger_id: "trg_resume_audit".into(),
                    base_work_graph_revision: engine.store().work_revision().await.unwrap(),
                    policy_version: engine
                        .store()
                        .proactivity_policy()
                        .await
                        .unwrap()
                        .policy_version,
                    nodes: vec![PlanNode {
                        work_item_id: "wi_resume_audit".into(),
                        project_id: project.project_id,
                        goal_summary: "owner resume audit check".into(),
                        acceptance_criteria: vec![
                            AcceptanceCriterion::new("test", "tests pass").unwrap()
                        ],
                        target: Some(target),
                        required_capabilities: vec![],
                        declared_write_scope: vec!["src".into()],
                        required_resources: vec![],
                        action_scope: vec![
                            ActionScope::Read,
                            ActionScope::Edit,
                            ActionScope::Dispatch,
                        ],
                        target_reason: "explicit original instance".into(),
                    }],
                    dependencies: vec![],
                },
                1,
            )
            .await
            .unwrap();
        let mut approval = crate::coordination::work_store::store_plan::tests::command(&plan);
        approval.owner_device_id = "device-a".into();
        engine.store().approve_plan(approval).await.unwrap();
        let mut item = engine.work_item("wi_resume_audit").await.unwrap().unwrap();
        let revision = item.revision;
        item.lifecycle = WorkLifecycle::Ended;
        item.outcome = Some(WorkOutcome::Dropped);
        item.waiting_on = WaitingOn::None;
        item.attention = None;
        let item = engine
            .store()
            .access(move |store| store.update_work_item(&item, revision))
            .await
            .unwrap();
        let context = ThreadWorkContext {
            work_item_id: item.work_item_id.clone(),
            expected_work_revision: item.revision,
            project_scope: vec![item.project_id.clone().unwrap()],
            action_scope: vec![ActionScope::Read, ActionScope::Edit, ActionScope::Dispatch],
        };
        let body =
            OwnerContinuationPayload::encode(&item, &context, "verify dispatch audit").unwrap();
        let inputs = OwnerInputVault::default();
        let reference = inputs.stage(body.clone()).unwrap();
        let request = RouterAdmissionCommand {
            event: ConsumeEventCommand {
                source_id: "desktop-chat:resume-audit".into(),
                source_event_id: "resume-audit-1".into(),
                cursor_sequence: None,
                thread_ids: vec!["resume-audit".into()],
                actor: Actor {
                    kind: ActorKind::User,
                    id: None,
                },
                trust: Trust::AuthenticatedUser,
                payload_ref: "conversation:resume-audit/resume-audit-1".into(),
                observed_at: chrono::Utc::now(),
                disposition: Disposition::Accepted,
                decision: DecisionInput {
                    kind: DecisionKind::Accept,
                    reason_code: "chat_admission".into(),
                    policy_version: "old".into(),
                    work_refs: vec![],
                },
                outbox: vec![],
            },
            owner_device_id: "device-a".into(),
            context: Some(context),
            payload_bytes: body.len(),
            owner_input: Some(reference),
        };
        let start = global().cursor();
        let receipt = engine
            .route_owner_admission(request, &registry)
            .await
            .unwrap();
        let end = global().cursor();
        assert!(receipt.continuation.is_some());
        let window = global().window(&start, &end);
        assert!(window.events.iter().any(|event| matches!(
            event.kind,
            AuditEventKind::NonPtyEffect {
                kind: NonPtyEffectKind::CoordinationDispatch,
            }
        )));
        actor.shutdown().await.unwrap();
    }
}
