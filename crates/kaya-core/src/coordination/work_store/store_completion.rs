// 本机用户确认 + 新鲜实例终止事实 + 无在途写证据，原子完成并释放。
use super::store_work::{
    insert_acceptance_tx, insert_evidence_tx, read_assignment_tx, read_mandate_tx,
    read_work_item_tx,
};
use super::{
    bump_work_revision, ensure_work_write_allowed, format_timestamp, new_id, read_meta_u64,
    CoordinationError, CoordinationResult, WorkStore,
};
use crate::coordination::completion::VerifiedCompletion;
use crate::coordination::execution::ReleaseReason;
use crate::coordination::work::{
    AcceptanceRecord, AcceptanceStatus, AssignmentState, Evidence, EvidenceKind, WorkItem,
    WorkItemMode, WorkLifecycle,
};
use chrono::Utc;
use rusqlite::params;
impl WorkStore {
    pub(crate) fn confirm_work_completion(
        &mut self,
        command: VerifiedCompletion,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let input = &command.input;
        let item = read_work_item_tx(&tx, &input.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        let mandate = read_mandate_tx(
            &tx,
            item.mandate_id
                .as_deref()
                .ok_or(CoordinationError::UnknownWorkEntity)?,
        )?
        .ok_or(CoordinationError::UnknownWorkEntity)?;
        if item.owner_device_id != command.owner_device_id
            || item.coordinator_epoch != read_meta_u64(&tx, "task_scheduling_writer_epoch")?
            || item.revision != input.expected_work_revision
            || mandate.revision != input.expected_mandate_revision
        {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        if item.lifecycle != WorkLifecycle::Open
            || item.mode != WorkItemMode::Managed
            || !mandate.status.is_active()
        {
            return Err(CoordinationError::InvalidWorkEntity("completion_inactive"));
        }
        let in_flight:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM execution_outbox_effects WHERE work_item_id=?1 AND state IN ('pending','executing','ambiguous'))",params![item.work_item_id],|r|r.get(0))?;
        if in_flight {
            return Err(CoordinationError::InvalidWorkEntity("release_in_flight"));
        }
        let now = Utc::now();
        let evidence_id = new_id("evd");
        let acceptance_id = new_id("acc");
        let mut instance = None;
        if let Some((id, revision, target)) = &command.assignment {
            let a = read_assignment_tx(&tx, id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
            if a.work_item_id != item.work_item_id
                || a.revision != *revision
                || a.agent_instance != *target
                || a.agent_instance.device_id != command.owner_device_id
                || a.active_children != 0
                || a.state != AssignmentState::Running
            {
                return Err(CoordinationError::WorkRevisionConflict);
            }
            instance = Some(target.clone());
            let evidence = Evidence {
                evidence_id: evidence_id.clone(),
                kind: if command.process_exited {
                    EvidenceKind::ProcessExit
                } else {
                    EvidenceKind::TaskCompletion
                },
                source: "local_user_verified".into(),
                agent_instance: instance.clone(),
                observed_at: now,
                acceptance_id: None,
                summary: input.evidence_summary.clone(),
                content_hash: None,
                valid: true,
            };
            if crate::coordination::work::validate_evidence(&evidence).is_some() {
                return Err(CoordinationError::InvalidWorkEntity("completion_evidence"));
            }
            insert_evidence_tx(&tx, &evidence)?;
            tx.execute("UPDATE assignments SET state='ended',end_reason='completed',ended_at=?1,revision=revision+1 WHERE assignment_id=?2",params![format_timestamp(now),id])?;
            if let Some(claim_id) = a.claim_id {
                let claim = super::store_execution::read_claim_tx(&tx, &claim_id)?
                    .ok_or(CoordinationError::UnknownWorkEntity)?;
                if claim.is_held() {
                    super::store_execution::release_execution_claim_tx(
                        &tx,
                        &claim_id,
                        if command.process_exited {
                            ReleaseReason::Exited
                        } else {
                            ReleaseReason::Completed
                        },
                        Some(&evidence_id),
                        claim.revision,
                    )?;
                }
            }
        }
        let unresolved:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM assignments WHERE work_item_id=?1 AND state!='ended') OR EXISTS(SELECT 1 FROM execution_claims c JOIN assignments a ON a.assignment_id=c.current_assignment_id WHERE a.work_item_id=?1 AND c.occupancy='held') OR EXISTS(SELECT 1 FROM execution_reservations r JOIN assignments a ON a.assignment_id=r.assignment_id WHERE a.work_item_id=?1 AND r.state IN ('prepared','accepted','unknown','release_requested'))",params![item.work_item_id],|r|r.get(0))?;
        if unresolved {
            return Err(CoordinationError::InvalidWorkEntity("execution_still_held"));
        }
        let manual_id = new_id("evd");
        let manual = Evidence {
            evidence_id: manual_id.clone(),
            kind: EvidenceKind::ManualConfirmation,
            source: "local_user_verified".into(),
            agent_instance: instance,
            observed_at: now,
            acceptance_id: Some(acceptance_id.clone()),
            summary: input.evidence_summary.clone(),
            content_hash: None,
            valid: true,
        };
        if crate::coordination::work::validate_evidence(&manual).is_some() {
            return Err(CoordinationError::InvalidWorkEntity("completion_evidence"));
        }
        insert_evidence_tx(&tx, &manual)?;
        let generation: i64 = tx.query_row(
            "SELECT COALESCE(MAX(generation),0)+1 FROM acceptance_records WHERE work_item_id=?1",
            params![item.work_item_id],
            |r| r.get(0),
        )?;
        let mut evidence_refs = input.evidence_refs.clone();
        evidence_refs.push(manual_id);
        let record = AcceptanceRecord {
            acceptance_id: acceptance_id.clone(),
            work_item_id: item.work_item_id.clone(),
            generation: generation as u64,
            plan_revision: item.plan_revision,
            criteria_hash: item.criteria_hash(),
            artifacts: input.artifact_refs.clone(),
            evidence_refs,
            status: AcceptanceStatus::Valid,
            created_at: now,
            withdrawn_at: None,
            withdrawal_reason: None,
            revision: 1,
        };
        super::store_lifecycle::validate_acceptance_references(&tx, &item, &record)?;
        if crate::coordination::work::validate_acceptance(&record).is_some() {
            return Err(CoordinationError::InvalidWorkEntity(
                "completion_acceptance",
            ));
        }
        let record = insert_acceptance_tx(&tx, &record)?;
        tx.execute("UPDATE work_items SET lifecycle='ended',outcome='completed',waiting_on='none',attention=NULL,current_acceptance_id=?1,revision=revision+1,updated_at=?2 WHERE work_item_id=?3",params![acceptance_id,format_timestamp(now),item.work_item_id])?;
        bump_work_revision(&tx)?;
        let item = read_work_item_tx(&tx, &input.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        tx.commit()?;
        Ok((record, item))
    }
}
#[cfg(test)]
mod tests {
    use super::super::store_dispatch::tests::{accept, command, store};
    use super::*;
    use crate::coordination::{completion::ConfirmCompletionInput, work::WorkOutcome};
    fn completion(store: &WorkStore) -> VerifiedCompletion {
        let item = store.work_item("wi_1").unwrap().unwrap();
        let a = store.list_assignments("wi_1").unwrap().remove(0);
        VerifiedCompletion {
            input: ConfirmCompletionInput {
                work_item_id: "wi_1".into(),
                expected_work_revision: item.revision,
                expected_mandate_revision: 1,
                evidence_summary: "用户已核验测试与任务产物".into(),
                artifact_refs: vec![],
                evidence_refs: vec![],
            },
            owner_device_id: "device-a".into(),
            assignment: Some((a.assignment_id, a.revision, a.agent_instance)),
            process_exited: false,
        }
    }
    #[test]
    fn confirmed_completion_atomically_ends_assignment_releases_claim_and_accepts() {
        let (_dir, mut store) = store();
        let item = accept(&mut store);
        let d = store.dispatch(&command(&item, false)).unwrap();
        let claim = d.claim.unwrap();
        store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .unwrap();
        for effect in store.list_execution_effects(Some("wi_1")).unwrap() {
            store
                .conn
                .execute(
                    "UPDATE execution_outbox_effects SET state='done' WHERE effect_id=?1",
                    rusqlite::params![effect.effect_id],
                )
                .unwrap();
        }
        let command = completion(&store);
        let (a, w) = store.confirm_work_completion(command).unwrap();
        assert_eq!(w.outcome, Some(WorkOutcome::Completed));
        assert_eq!(w.current_acceptance_id, Some(a.acceptance_id));
        assert_eq!(
            store.list_assignments("wi_1").unwrap()[0].state,
            AssignmentState::Ended
        );
        assert_eq!(
            store
                .execution_claim(&claim.claim_id)
                .unwrap()
                .unwrap()
                .occupancy,
            crate::coordination::execution::ClaimOccupancy::Released
        );
    }
    #[test]
    fn in_flight_or_stale_confirmation_cannot_release_or_create_acceptance() {
        let (_dir, mut store) = store();
        let item = accept(&mut store);
        let d = store.dispatch(&command(&item, false)).unwrap();
        let claim = d.claim.unwrap();
        store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .unwrap();
        let command = completion(&store);
        assert!(store.confirm_work_completion(command).is_err());
        assert!(store
            .execution_claim(&claim.claim_id)
            .unwrap()
            .unwrap()
            .is_held());
        assert!(store.list_acceptances("wi_1").unwrap().is_empty());
    }
}

#[cfg(test)]
mod cross_project_tests {
    use super::super::{
        store_dispatch::DispatchCommand, store_execution::ReservationTarget,
        store_lifecycle::BeginAssignmentCommand,
    };
    use super::*;
    use crate::coordination::{
        capabilities::ProjectAccessGrant,
        model::{AgentInstanceKey, Project, ProjectEnrollment, ProjectKind},
        plan::{tests::node, PlanDraft},
        work_graph::{DependencySpec, ResolutionPolicy},
    };
    use crate::coordination::{completion::ConfirmCompletionInput, work::WorkOutcome};
    #[test]
    fn three_projects_approve_before_evidence_then_complete_in_dependency_order() {
        let (dir, mut store) = super::super::store_dispatch::tests::store();
        let mut nodes = vec![node("a"), node("b"), node("c")];
        for node in &mut nodes {
            let root = dir.path().join(&node.work_item_id);
            std::fs::create_dir_all(&root).unwrap();
            store
                .ensure_project(
                    Project {
                        project_id: node.project_id.clone(),
                        device_id: "device-a".into(),
                        canonical_root: root.to_string_lossy().into_owned(),
                        kind: ProjectKind::Directory,
                        parent_id: None,
                        aliases: vec![],
                        enrollment: ProjectEnrollment::MetadataOnly,
                        revision: 1,
                    },
                    None,
                )
                .unwrap();
            store
                .set_project_access(
                    1,
                    None,
                    ProjectAccessGrant {
                        project_id: node.project_id.clone(),
                        agent_id: "claude-code".into(),
                        include_user_config: false,
                        user_roots: vec![],
                        extra_roots: vec![],
                        granted_at: Utc::now(),
                        revision: 0,
                    },
                )
                .unwrap();
        }
        let edges = vec![(0, 1), (1, 2)]
            .into_iter()
            .map(|(a, b)| DependencySpec {
                dependency_id: format!("dep-{a}-{b}"),
                plan_revision: 1,
                upstream_work_item_id: nodes[a].work_item_id.clone(),
                downstream_work_item_id: nodes[b].work_item_id.clone(),
                acceptance_criteria_hash: nodes[a].criteria_hash(),
                artifact_selector: None,
                resolution_policy: ResolutionPolicy::FirstValidOnly,
            })
            .collect();
        let plan = store
            .save_plan_draft(
                PlanDraft {
                    plan_id: None,
                    expected_revision: None,
                    source_trigger_id: "trigger-cross-project".into(),
                    base_work_graph_revision: store.work_revision().unwrap(),
                    policy_version: store.proactivity_policy().unwrap().policy_version,
                    nodes,
                    dependencies: edges,
                },
                1,
            )
            .unwrap();
        let mut approval = super::super::store_plan::tests::command(&plan);
        approval.owner_device_id = "device-a".into();
        store.approve_plan(approval.clone()).unwrap();
        assert!(store.check_dependencies("b", None).is_err());
        assert!(store.check_dependencies("c", None).is_err());
        for name in ["a", "b", "c"] {
            let item = store.work_item(name).unwrap().unwrap();
            store.resolve_dependencies(name, item.revision).unwrap();
            assert!(store.check_dependencies(name, None).is_ok());
            let item = store.work_item(name).unwrap().unwrap();
            let target = AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: format!("pane-{name}"),
                agent_id: "claude-code".into(),
                generation: "42:1".into(),
                native_session_id: None,
            };
            let dispatch = store
                .dispatch(&DispatchCommand {
                    begin: BeginAssignmentCommand {
                        owner_device_id: "device-a".into(),
                        work_item_id: name.into(),
                        assignment_id: format!("as-{name}"),
                        agent_instance: target.clone(),
                        recovery_of: None,
                        expected_work_revision: item.revision,
                        expected_mandate_revision: 1,
                        now: Utc::now(),
                    },
                    reservation_id: format!("res-{name}"),
                    reserve_effect_id: format!("eff-res-{name}"),
                    dispatch_effect_id: format!("eff-dispatch-{name}"),
                    target: Some(ReservationTarget::from_instance(&target, true, false)),
                })
                .unwrap();
            let claim = dispatch.claim.unwrap();
            store
                .mark_execution_running(&claim.claim_id, claim.revision)
                .unwrap();
            let effect = store
                .claim_execution_effect(&format!("eff-dispatch-{name}"))
                .unwrap();
            store
                .finish_execution_effect(
                    &effect.effect_id,
                    effect.attempt,
                    crate::coordination::outbox::OutboxState::Done,
                )
                .unwrap();
            let item = store.work_item(name).unwrap().unwrap();
            let assignment = store.list_assignments(name).unwrap().remove(0);
            let (acceptance, item) = store
                .confirm_work_completion(VerifiedCompletion {
                    input: ConfirmCompletionInput {
                        work_item_id: name.into(),
                        expected_work_revision: item.revision,
                        expected_mandate_revision: 1,
                        evidence_summary: "用户核验本任务与契约测试均已完成".into(),
                        artifact_refs: vec![],
                        evidence_refs: vec![],
                    },
                    owner_device_id: "device-a".into(),
                    assignment: Some((assignment.assignment_id, assignment.revision, target)),
                    process_exited: false,
                })
                .unwrap();
            assert_eq!(acceptance.generation, 1);
            assert_eq!(item.outcome, Some(WorkOutcome::Completed));
            if name == "a" {
                assert!(store.check_dependencies("c", None).is_err());
            }
        }
        assert!(store.approve_plan(approval).unwrap().duplicate);
        assert!(store.held_claims("device-a").unwrap().is_empty());
        assert_eq!(store.list_work_items(100).unwrap().len(), 3);
    }
}
