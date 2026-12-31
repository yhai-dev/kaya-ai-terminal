//! ResumeNewExecution 的真实事务夹具：释放只来自零投递取消，绝不伪造完成证明。
use super::*;
use crate::agents::state_registry::AgentRunState;
use crate::agents::state_registry::{
    new_agent_state_registry, reconcile_observed_instance, seed, update_registry_cwd,
    AgentStateRegistry,
};
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::execution::{ClaimOccupancy, DispatchOutcome, ReleaseReason};
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::owner_input::{OwnerContinuationPayload, OwnerInputVault};
use crate::coordination::plan::{PlanDraft, PlanNode};
use crate::coordination::source::{Actor, ActorKind};
use crate::coordination::work::{
    AcceptanceCriterion, ActionScope, AssignmentEndReason, WaitingOn, WorkItem, WorkOutcome,
};
use crate::coordination::work_store::WorkStoreActor;

struct Fixture {
    _directory: tempfile::TempDir,
    engine: CoordinationEngine,
    actor: WorkStoreActor,
    registry: AgentStateRegistry,
    target: AgentInstanceKey,
}

impl Fixture {
    async fn new(with_target: bool) -> Self {
        let directory = tempfile::Builder::new()
            .prefix("owner-resume-")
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
                    source_trigger_id: "trg_resume_plan".into(),
                    base_work_graph_revision: engine.store().work_revision().await.unwrap(),
                    policy_version: engine
                        .store()
                        .proactivity_policy()
                        .await
                        .unwrap()
                        .policy_version,
                    nodes: vec![PlanNode {
                        work_item_id: "wi_resume".into(),
                        project_id: project.project_id,
                        goal_summary: "original goal must not be replayed".into(),
                        acceptance_criteria: vec![
                            AcceptanceCriterion::new("test", "tests pass").unwrap()
                        ],
                        target: with_target.then(|| target.clone()),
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
        let mut approval = super::super::store_plan::tests::command(&plan);
        approval.owner_device_id = "device-a".into();
        engine.store().approve_plan(approval).await.unwrap();
        Self {
            _directory: directory,
            engine,
            actor,
            registry,
            target,
        }
    }

    async fn item(&self) -> WorkItem {
        self.engine.work_item("wi_resume").await.unwrap().unwrap()
    }

    async fn dispatch(&self) -> DispatchOutcome {
        let item = self.item().await;
        let mandate_id = item.mandate_id.clone().unwrap();
        let mandate = self
            .engine
            .store()
            .access(move |store| store.mandate(&mandate_id))
            .await
            .unwrap()
            .unwrap();
        self.engine
            .dispatch_work(
                "wi_resume",
                self.target.clone(),
                item.revision,
                mandate.revision,
                &self.registry,
            )
            .await
            .unwrap()
    }

    async fn drop_work(&self) -> WorkItem {
        let mut item = self.item().await;
        let revision = item.revision;
        item.lifecycle = WorkLifecycle::Ended;
        item.outcome = Some(WorkOutcome::Dropped);
        item.waiting_on = WaitingOn::None;
        item.attention = None;
        self.engine
            .store()
            .access(move |store| store.update_work_item(&item, revision))
            .await
            .unwrap()
    }

    async fn cancel_receipt(
        &self,
    ) -> (
        DispatchOutcome,
        crate::coordination::execution::ExecutionResponse,
    ) {
        let dispatch = self.dispatch().await;
        let original = self
            .engine
            .list_execution_effects(Some("wi_resume"))
            .await
            .unwrap()
            .into_iter()
            .find(|effect| effect.kind == ExecutionOutboxKind::TerminalWrite)
            .unwrap();
        let original = self
            .engine
            .claim_execution_effect(&original.effect_id)
            .await
            .unwrap();
        // 测试没有调用任何writer或admission，原Effect明确零字节终止。
        self.engine
            .finish_execution_effect(&original.effect_id, original.attempt, OutboxState::Dropped)
            .await
            .unwrap();
        let domain = crate::pty::pane_writer::PaneWriteDomain::new();
        let response = self
            .engine
            .store()
            .cancel_undelivered_execution(
                dispatch.reservation.cancellation_request(),
                Some(domain.acquire().unwrap()),
                self.registry.clone(),
            )
            .await
            .unwrap();
        let released = response.claim.as_ref().unwrap();
        assert_eq!(
            released.occupancy,
            ClaimOccupancy::Released,
            "夹具必须获得真实零投递取消证明"
        );
        assert_eq!(
            released.release_reason,
            Some(ReleaseReason::CancelledBeforeDelivery)
        );
        (dispatch, response)
    }

    async fn cancel_before_delivery(&self) -> DispatchOutcome {
        let (dispatch, response) = self.cancel_receipt().await;
        assert!(self
            .engine
            .store()
            .settle_execution_cancellation(dispatch.reservation.reservation_id.clone(), response)
            .await
            .unwrap());
        let assignment = self
            .engine
            .store()
            .assignment(dispatch.assignment.assignment_id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(assignment.state, AssignmentState::Ended);
        assert_eq!(
            assignment.end_reason,
            Some(AssignmentEndReason::Interrupted)
        );
        dispatch
    }

    async fn request(&self) -> (RouterAdmissionCommand, OwnerInputVault, String) {
        let item = self.item().await;
        let context = ThreadWorkContext {
            work_item_id: item.work_item_id.clone(),
            expected_work_revision: item.revision,
            project_scope: vec![item.project_id.clone().unwrap()],
            action_scope: vec![ActionScope::Read, ActionScope::Edit, ActionScope::Dispatch],
        };
        let body =
            OwnerContinuationPayload::encode(&item, &context, "write the new regression case only")
                .unwrap();
        let inputs = OwnerInputVault::default();
        let reference = inputs.stage(body.clone()).unwrap();
        (
            RouterAdmissionCommand {
                event: ConsumeEventCommand {
                    source_id: "desktop-chat:resume-thread".into(),
                    source_event_id: "resume-message-1".into(),
                    cursor_sequence: None,
                    thread_ids: vec!["resume-thread".into()],
                    actor: Actor {
                        kind: ActorKind::User,
                        id: None,
                    },
                    trust: Trust::AuthenticatedUser,
                    payload_ref: "conversation:resume-thread/resume-message-1".into(),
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
            },
            inputs,
            body,
        )
    }
}

#[tokio::test]
async fn owner_resume_released_cancellation_creates_new_execution_with_only_new_input() {
    let fixture = Fixture::new(true).await;
    let original = fixture.cancel_before_delivery().await;
    let old_acceptance = fixture
        .engine
        .store()
        .access(|store| {
            let item = store.work_item("wi_resume")?.unwrap();
            let acceptance =
                store.insert_acceptance(&crate::coordination::work::AcceptanceRecord {
                    acceptance_id: "acc_resume_original".into(),
                    work_item_id: item.work_item_id.clone(),
                    generation: 1,
                    plan_revision: None,
                    criteria_hash: item.criteria_hash(),
                    artifacts: vec![],
                    evidence_refs: vec![],
                    status: crate::coordination::work::AcceptanceStatus::Valid,
                    created_at: chrono::Utc::now(),
                    withdrawn_at: None,
                    withdrawal_reason: None,
                    revision: 1,
                })?;
            let mut current = item.clone();
            current.current_acceptance_id = Some(acceptance.acceptance_id.clone());
            store.update_work_item(&current, item.revision)?;
            Ok(acceptance)
        })
        .await
        .unwrap();
    let ended = fixture.drop_work().await;
    let released = fixture
        .engine
        .store()
        .execution_claim(original.claim.unwrap().claim_id)
        .await
        .unwrap()
        .unwrap();
    let (request, inputs, body) = fixture.request().await;
    let receipt = fixture
        .engine
        .route_owner_admission(request.clone(), &fixture.registry)
        .await
        .unwrap();
    let continued = receipt
        .continuation
        .expect("合法Released原实例恢复必须原子生成新输入执行，不能只reopen成Evidence");
    assert!(receipt.resumed);
    let work = fixture.item().await;
    assert_eq!(work.lifecycle, WorkLifecycle::Open);
    assert!(work.revision > ended.revision);
    assert_eq!(work.current_acceptance_id, None);
    assert_eq!(
        fixture
            .engine
            .store()
            .access(|store| store.acceptance("acc_resume_original"))
            .await
            .unwrap()
            .unwrap(),
        old_acceptance
    );
    let assignments = fixture
        .engine
        .store()
        .list_assignments("wi_resume".into())
        .await
        .unwrap();
    assert_eq!(assignments.len(), 2);
    let current = assignments.last().unwrap();
    assert_eq!(current.state, AssignmentState::Pending);
    assert_eq!(current.agent_instance, fixture.target);
    assert_eq!(
        current.recovery_of.as_deref(),
        Some(original.assignment.assignment_id.as_str())
    );
    assert_ne!(
        current.claim_id.as_deref(),
        Some(released.claim_id.as_str())
    );
    let new_claim = fixture
        .engine
        .store()
        .execution_claim(current.claim_id.clone().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(new_claim.execution_state, ClaimExecutionState::Reserved);
    assert_eq!(new_claim.occupancy, ClaimOccupancy::Held);
    assert_ne!(new_claim.claim_id, released.claim_id);
    assert_ne!(new_claim.reservation_id, released.reservation_id);
    assert_ne!(
        new_claim.current_assignment_id,
        released.current_assignment_id
    );
    assert_eq!(
        continued.effect.claim_id.as_deref(),
        Some(new_claim.claim_id.as_str())
    );
    assert_eq!(continued.effect.reservation_id, new_claim.reservation_id);
    assert_eq!(
        continued.effect.assignment_id.as_deref(),
        Some(new_claim.current_assignment_id.as_str())
    );
    assert_eq!(
        continued.effect.execution_epoch,
        Some(new_claim.execution_epoch)
    );
    assert_eq!(
        fixture
            .engine
            .store()
            .execution_claim(released.claim_id.clone())
            .await
            .unwrap()
            .unwrap(),
        released
    );
    assert_eq!(
        inputs.body(&continued.effect.payload_ref).as_deref(),
        Some(body.as_str())
    );
    assert!(!body.contains("original goal"));
    let wire = serde_json::to_value(&continued).unwrap();
    assert_eq!(
        wire.get("mode").and_then(serde_json::Value::as_str),
        Some("resume_new_execution")
    );
    let repeated = fixture
        .engine
        .route_owner_admission(request, &fixture.registry)
        .await
        .unwrap();
    assert!(repeated.event.duplicate);
    assert_eq!(repeated.continuation.unwrap().effect, continued.effect);
    assert_eq!(
        fixture
            .engine
            .store()
            .list_assignments("wi_resume".into())
            .await
            .unwrap()
            .len(),
        2
    );
    fixture.actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn owner_resume_never_dispatched_uses_original_approved_exact_target() {
    let fixture = Fixture::new(true).await;
    fixture.drop_work().await;
    let (request, inputs, body) = fixture.request().await;
    let receipt = fixture
        .engine
        .route_owner_admission(request, &fixture.registry)
        .await
        .unwrap();
    let continued = receipt
        .continuation
        .expect("已批准精确原目标且从未派发，必须新预留并使用本次输入");
    let assignments = fixture
        .engine
        .store()
        .list_assignments("wi_resume".into())
        .await
        .unwrap();
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0].agent_instance, fixture.target);
    assert_eq!(assignments[0].recovery_of, None);
    assert_eq!(
        inputs.body(&continued.effect.payload_ref).as_deref(),
        Some(body.as_str())
    );
    fixture.actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn owner_resume_without_original_target_hands_back_without_reopening() {
    let fixture = Fixture::new(false).await;
    let ended = fixture.drop_work().await;
    let (request, _, _) = fixture.request().await;
    let receipt = fixture
        .engine
        .route_owner_admission(request, &fixture.registry)
        .await
        .unwrap();
    assert_eq!(
        receipt.route,
        RouterRoute::Handback("owner_new_execution_required".into())
    );
    assert!(!receipt.resumed);
    assert!(receipt.continuation.is_none());
    assert_eq!(fixture.item().await, ended);
    assert!(fixture
        .engine
        .list_execution_effects(Some("wi_resume"))
        .await
        .unwrap()
        .is_empty());
    fixture.actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn owner_resume_unknown_held_execution_never_reserves_again() {
    let fixture = Fixture::new(true).await;
    let original = fixture.dispatch().await;
    let claim_id = original.claim.unwrap().claim_id;
    let id = claim_id.clone();
    fixture.engine.store().access(move |store| {
        store.conn.execute("UPDATE execution_claims SET execution_state='unknown',revision=revision+1 WHERE claim_id=?1", params![id])?;
        Ok(())
    }).await.unwrap();
    let before = fixture
        .engine
        .list_execution_effects(Some("wi_resume"))
        .await
        .unwrap();
    let (request, _, _) = fixture.request().await;
    let receipt = fixture
        .engine
        .route_owner_admission(request, &fixture.registry)
        .await
        .unwrap();
    assert!(receipt.continuation.is_none());
    assert_eq!(
        fixture
            .engine
            .list_execution_effects(Some("wi_resume"))
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        fixture
            .engine
            .store()
            .list_assignments("wi_resume".into())
            .await
            .unwrap()
            .len(),
        1
    );
    let claim = fixture
        .engine
        .store()
        .execution_claim(claim_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.occupancy, ClaimOccupancy::Held);
    assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
    fixture.actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn owner_resume_original_instance_replaced_hands_back_without_rebinding_pane() {
    let fixture = Fixture::new(true).await;
    fixture.cancel_before_delivery().await;
    let ended = fixture.drop_work().await;
    reconcile_observed_instance(
        &fixture.registry,
        "resume-pane",
        "claude-code",
        Some("43:200"),
    );
    assert!(
        !fixture
            .engine
            .execution()
            .reservation_target(&fixture.registry, &fixture.target)
            .alive
    );
    let (request, _, _) = fixture.request().await;
    let receipt = fixture
        .engine
        .route_owner_admission(request, &fixture.registry)
        .await
        .unwrap();
    assert_eq!(
        receipt.route,
        RouterRoute::Handback("owner_new_execution_required".into())
    );
    assert!(!receipt.resumed);
    assert!(receipt.continuation.is_none());
    assert_eq!(fixture.item().await, ended);
    assert_eq!(
        fixture
            .engine
            .store()
            .list_assignments("wi_resume".into())
            .await
            .unwrap()
            .len(),
        1
    );
    fixture.actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn owner_resume_local_cancellation_settles_pending_once_and_rejects_inexact_proof() {
    for case in ["exact", "identity", "old_proof", "revision", "children"] {
        let fixture = Fixture::new(true).await;
        let (dispatch, mut response) = fixture.cancel_receipt().await;
        let assignment_id = dispatch.assignment.assignment_id.clone();
        match case {
            "identity" => {
                response.claim.as_mut().unwrap().agent_instance.generation = "43:200".into()
            }
            "old_proof" => {
                response.claim.as_mut().unwrap().release_evidence_id = Some("ev_old".into())
            }
            "revision" => {
                response.claim.as_mut().unwrap().revision += 1;
                response.request.as_mut().unwrap().claim_revision =
                    Some(response.claim.as_ref().unwrap().revision);
            }
            "children" => {
                let id = assignment_id.clone();
                fixture
                    .engine
                    .store()
                    .access(move |store| {
                        store.conn.execute(
                            "UPDATE assignments SET active_children=1 WHERE assignment_id=?1",
                            params![id],
                        )?;
                        Ok(())
                    })
                    .await
                    .unwrap();
            }
            _ => {}
        }
        let before = fixture
            .engine
            .store()
            .assignment(assignment_id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.state, AssignmentState::Pending);
        let before_revision = fixture.engine.store().work_revision().await.unwrap();
        let result = fixture
            .engine
            .store()
            .settle_execution_cancellation(
                dispatch.reservation.reservation_id.clone(),
                response.clone(),
            )
            .await;
        if case == "exact" {
            assert!(result.unwrap());
            let after = fixture
                .engine
                .store()
                .assignment(assignment_id.clone())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(after.state, AssignmentState::Ended);
            let revision = fixture.engine.store().work_revision().await.unwrap();
            assert!(fixture
                .engine
                .store()
                .settle_execution_cancellation(dispatch.reservation.reservation_id, response)
                .await
                .unwrap());
            assert_eq!(
                fixture
                    .engine
                    .store()
                    .assignment(assignment_id)
                    .await
                    .unwrap()
                    .unwrap(),
                after
            );
            assert_eq!(
                fixture.engine.store().work_revision().await.unwrap(),
                revision
            );
        } else {
            // 完整released身份仍可只读确认；不代表旧proof/children获得补收口许可。
            assert_eq!(
                result.unwrap_or(false),
                matches!(case, "revision" | "children"),
                "{case}"
            );
            assert_eq!(
                fixture.engine.store().work_revision().await.unwrap(),
                before_revision
            );
            assert_eq!(
                fixture
                    .engine
                    .store()
                    .assignment(assignment_id)
                    .await
                    .unwrap()
                    .unwrap(),
                before
            );
        }
        fixture.actor.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn owner_resume_unsettled_effect_or_children_cannot_revive_ended_work() {
    for case in ["effect", "children"] {
        let fixture = Fixture::new(true).await;
        let original = fixture.cancel_before_delivery().await;
        let ended = fixture.drop_work().await;
        fixture.engine.store().access(move |store| {
            if case == "effect" {
                store.conn.execute("UPDATE execution_outbox_effects SET state='ambiguous' WHERE work_item_id='wi_resume' AND kind='terminal_write'",[])?;
            } else { store.conn.execute("UPDATE assignments SET active_children=1 WHERE assignment_id=?1",params![original.assignment.assignment_id])?; }
            Ok(())
        }).await.unwrap();
        let (request, _, _) = fixture.request().await;
        let receipt = fixture
            .engine
            .route_owner_admission(request, &fixture.registry)
            .await
            .unwrap();
        assert!(receipt.continuation.is_none());
        assert!(!receipt.resumed);
        assert_eq!(fixture.item().await, ended);
        assert_eq!(
            fixture
                .engine
                .store()
                .list_assignments("wi_resume".into())
                .await
                .unwrap()
                .len(),
            1
        );
        fixture.actor.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn owner_resume_signed_mode_and_new_execution_state_are_required_at_final_gate() {
    use crate::coordination::outbox::{ExecutionGateCheckpoint, ExecutionGateFacts};
    for case in [
        "mode",
        "claim_running",
        "assignment_running",
        "generation",
        "policy",
    ] {
        let fixture = Fixture::new(true).await;
        fixture.drop_work().await;
        let (request, _, _) = fixture.request().await;
        let receipt = fixture
            .engine
            .route_owner_admission(request, &fixture.registry)
            .await
            .unwrap();
        let effect = fixture
            .engine
            .claim_execution_effect(&receipt.continuation.unwrap().effect.effect_id)
            .await
            .unwrap();
        let mut facts = ExecutionGateFacts {
            coding_enabled: true,
            tab_grant_valid: true,
            capabilities_valid: true,
            target_alive: true,
            target_generation: Some(fixture.target.generation.clone()),
        };
        let id = effect.effect_id.clone();
        assert!(fixture
            .engine
            .store()
            .access(move |store| store.check_execution_gate(
                &id,
                ExecutionGateCheckpoint::BodyWrite,
                &ExecutionGateFacts {
                    coding_enabled: true,
                    tab_grant_valid: true,
                    capabilities_valid: true,
                    target_alive: true,
                    target_generation: Some("42:100".into())
                }
            ))
            .await
            .is_ok());
        let id = effect.effect_id.clone();
        fixture.engine.store().access(move |store| {
            match case {
                "mode" => {store.conn.execute("UPDATE execution_outbox_effects SET payload_ref=replace(payload_ref,'owner_input:resume:','owner_input:') WHERE effect_id=?1",params![id])?;},
                "claim_running" => {store.conn.execute("UPDATE execution_claims SET execution_state='running' WHERE current_assignment_id IN (SELECT assignment_id FROM assignments WHERE work_item_id='wi_resume')",[])?;},
                "assignment_running" => {store.conn.execute("UPDATE assignments SET state='running' WHERE work_item_id='wi_resume'",[])?;},
                "policy" => {store.conn.execute("UPDATE mandates SET policy_version='changed'",[])?;},
                _=>{},
            }
            Ok(())
        }).await.unwrap();
        if case == "generation" {
            facts.target_generation = Some("43:200".into());
        }
        let id = effect.effect_id;
        assert!(
            fixture
                .engine
                .store()
                .access(move |store| store.check_execution_gate(
                    &id,
                    ExecutionGateCheckpoint::BodyWrite,
                    &facts
                ))
                .await
                .is_err(),
            "{case}"
        );
        fixture.actor.shutdown().await.unwrap();
    }
}
