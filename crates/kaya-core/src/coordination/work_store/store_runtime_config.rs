// Configure工作与统一Registry同事务登记；不保存配置值，不自动验收用户任务。
use super::store_dispatch::{
    execution_effect, execution_resource_scope, insert_effect_tx, insert_reservation_tx,
};
use super::store_execution::{
    read_claim_tx, release_execution_claim_tx, reserve_execution_tx, ReservationTarget,
};
use super::store_lifecycle::{begin_assignment_tx, BeginAssignmentCommand};
use super::store_work::{insert_evidence_tx, insert_mandate_tx, insert_work_item_tx};
use super::*;
use crate::coordination::capabilities::stable_hash;
use crate::coordination::execution::{
    request_fingerprint, ClaimExecutionState, ExecutionRequest, ExecutionReservation,
    ReservationState,
};
use crate::coordination::outbox::ExecutionOutboxKind;
use crate::coordination::runtime_config::{
    RuntimeConfigIntent, RuntimeConfigLease, RuntimeConfigSettlement,
};
use crate::coordination::work::{
    AcceptanceCriterion, ActionScope, Evidence, EvidenceKind, MandateStatus, MandateStrength,
    WaitingOn, WorkItemMode, WorkLifecycle,
};
use rusqlite::params;

pub(super) const RUNTIME_CONFIG_SCHEMA_SQL:&str="CREATE TABLE IF NOT EXISTS runtime_config_intents(effect_id TEXT PRIMARY KEY REFERENCES execution_outbox_effects(effect_id),patch_hash TEXT NOT NULL,fields_json TEXT NOT NULL,policy_version TEXT NOT NULL,project_revision INTEGER NOT NULL,grant_revision INTEGER NOT NULL)";

fn invalid() -> CoordinationError {
    CoordinationError::InvalidWorkEntity("runtime_config_permit")
}
impl WorkStore {
    pub(crate) fn runtime_config_observation_matches(
        &self,
        lease: &RuntimeConfigLease,
        current: Option<&crate::agents::state_registry::AgentInstanceState>,
    ) -> bool {
        current.is_some_and(|entry| {
            entry.agent_id == lease.target.agent_id
                && entry.observed_instance_checked
                && entry.observed_instance_generation.as_deref()
                    == Some(lease.target.generation.as_str())
                && entry.state != crate::agents::state_registry::AgentRunState::Exited
                && entry.cancellation_history.active()
                && !entry.has_pending_safety_observations()
                && lease.effect.claim_id.as_deref().is_some_and(|claim_id| {
                    self.cancellation_histories
                        .get(claim_id)
                        .is_some_and(|original| {
                            std::sync::Arc::ptr_eq(original, &entry.cancellation_history)
                        })
                })
        })
    }
    pub(crate) fn begin_runtime_config(
        &mut self,
        intent: RuntimeConfigIntent,
    ) -> CoordinationResult<RuntimeConfigLease> {
        self.begin_runtime_config_at(intent, Utc::now())
    }

    fn begin_runtime_config_at(
        &mut self,
        intent: RuntimeConfigIntent,
        now: DateTime<Utc>,
    ) -> CoordinationResult<RuntimeConfigLease> {
        if !crate::coordination::plan::valid_hash(&intent.patch_hash)
            || intent.fields.is_empty()
            || intent.fields.len() > 3
            || intent
                .fields
                .iter()
                .any(|field| !matches!(field.as_str(), "model" | "thinking" | "permission"))
            || intent.target.device_id != intent.owner
        {
            return Err(invalid());
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let project = read_project_with_conn(&tx, &intent.project_id)?
            .ok_or(CoordinationError::UnknownProject)?;
        if project.revision != intent.project_revision || project.device_id != intent.owner {
            return Err(invalid());
        }
        let grant = read_grant_with_conn(&tx, &intent.project_id, &intent.target.agent_id)?
            .ok_or(CoordinationError::ProjectNotEnrolled)?;
        if grant.revision != intent.grant_revision
            || project.enrollment != ProjectEnrollment::Enrolled
        {
            return Err(CoordinationError::ProjectNotEnrolled);
        }
        let epoch = read_meta_u64(&tx, "task_scheduling_writer_epoch")?;
        let policy = super::store_proactivity::current_policy(&tx)?;
        let id = new_id("work");
        let mandate_id = new_id("mnd");
        let assignment_id = new_id("as");
        let reservation_id = new_id("rsv");
        let summary = format!("应用实例运行时配置（{}）", intent.fields.join(", "));
        let mandate = Mandate {
            mandate_id: mandate_id.clone(),
            source_trigger_id: None,
            plan_id: None,
            plan_revision: None,
            approved_plan_hash: None,
            strength: MandateStrength::Explicit,
            project_scope: vec![project.project_id.clone()],
            action_scope: vec![ActionScope::Configure, ActionScope::Dispatch],
            resource_scope: vec![],
            policy_version: policy.policy_version.clone(),
            matched_rules: vec![],
            status: MandateStatus::Active,
            revision: 1,
            created_at: now,
        };
        let item = WorkItem {
            work_item_id: id.clone(),
            owner_device_id: intent.owner.clone(),
            coordinator_epoch: epoch,
            plan_id: None,
            plan_revision: None,
            mode: WorkItemMode::Managed,
            project_id: Some(project.project_id),
            parent_id: None,
            goal_hash: stable_hash(&summary),
            goal_summary: summary,
            acceptance_criteria: vec![AcceptanceCriterion::new(
                "runtime_config",
                "实例配置操作结束，全部写入完成且控件关闭",
            )
            .ok_or_else(invalid)?],
            current_acceptance_id: None,
            mandate_id: Some(mandate_id),
            inputs: vec![],
            declared_write_scope: vec![".".into()],
            required_resources: vec![],
            legacy_evidence: None,
            lifecycle: WorkLifecycle::Open,
            outcome: None,
            waiting_on: WaitingOn::Worker,
            attention: None,
            revision: 1,
            created_at: now,
            updated_at: now,
        };
        if crate::coordination::work::validate_mandate(&mandate).is_some()
            || crate::coordination::work::validate_work_item(&item).is_some()
        {
            return Err(invalid());
        }
        insert_mandate_tx(&tx, &mandate)?;
        insert_work_item_tx(&tx, &item)?;
        let (mut assignment, item) = begin_assignment_tx(
            &tx,
            &BeginAssignmentCommand {
                owner_device_id: intent.owner.clone(),
                work_item_id: id,
                assignment_id: assignment_id.clone(),
                agent_instance: intent.target.clone(),
                recovery_of: None,
                expected_work_revision: 1,
                expected_mandate_revision: 1,
                now,
            },
        )?;
        let project = read_project_with_conn(&tx, item.project_id.as_deref().ok_or_else(invalid)?)?
            .ok_or_else(invalid)?;
        let resources = execution_resource_scope(&item, &project)?;
        let request = ExecutionRequest {
            reservation_id: reservation_id.clone(),
            owner_device_id: intent.owner.clone(),
            coordinator_epoch: epoch,
            assignment_id,
            agent_instance: intent.target.clone(),
            resource_scope: resources.clone(),
            request_fingerprint: request_fingerprint(
                &assignment.assignment_id,
                &intent.owner,
                epoch,
                &intent.owner,
                &intent.target,
                &resources,
            ),
            state: ReservationState::Prepared,
            claim_id: None,
            execution_epoch: None,
            claim_revision: None,
            denial_code: None,
            received_at: now,
            revision: 1,
        };
        let mut target = ReservationTarget::from_instance(&intent.target, true, false);
        target.cancellation_history = intent.cancellation_history;
        let reserved =
            reserve_execution_tx(&tx, &request, &target, &mut self.cancellation_histories)?;
        let claim = reserved
            .claim
            .filter(|_| reserved.request.state == ReservationState::Accepted)
            .ok_or_else(invalid)?;
        assignment.claim_id = Some(claim.claim_id.clone());
        assignment.revision += 1;
        tx.execute(
            "UPDATE assignments SET claim_id=?1,revision=?2 WHERE assignment_id=?3",
            params![
                claim.claim_id,
                assignment.revision as i64,
                assignment.assignment_id
            ],
        )?;
        let reservation = ExecutionReservation {
            reservation_id,
            assignment_id: assignment.assignment_id.clone(),
            owner_device_id: intent.owner.clone(),
            coordinator_epoch: epoch,
            execution_device_id: intent.owner,
            agent_instance: intent.target.clone(),
            resource_scope: resources,
            request_fingerprint: request.request_fingerprint,
            state: ReservationState::Accepted,
            claim_id: Some(claim.claim_id.clone()),
            execution_epoch: Some(claim.execution_epoch),
            claim_revision: Some(claim.revision),
            denial_code: None,
            revision: 2,
            created_at: now,
        };
        insert_reservation_tx(&tx, &reservation)?;
        let reserve = execution_effect(
            new_id("eff"),
            ExecutionOutboxKind::ExecutionReserve,
            &item,
            &assignment,
            &reservation,
            &mandate,
            Some(&claim),
            format!("execution_reservation:{}", reservation.reservation_id),
            OutboxState::Done,
            1,
        );
        insert_effect_tx(&tx, &reserve)?;
        // 值无法从持久层恢复，因此同事务认领；重启后只对账，不自动重放按键。
        let effect = execution_effect(
            new_id("eff"),
            ExecutionOutboxKind::RuntimeConfig,
            &item,
            &assignment,
            &reservation,
            &mandate,
            Some(&claim),
            format!("work_item:{}/goal_summary", item.work_item_id),
            OutboxState::Executing,
            1,
        );
        insert_effect_tx(&tx, &effect)?;
        tx.execute(
            "INSERT INTO runtime_config_intents VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                effect.effect_id,
                intent.patch_hash,
                to_json(&intent.fields)?,
                policy.policy_version,
                intent.project_revision as i64,
                intent.grant_revision as i64
            ],
        )?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(RuntimeConfigLease {
            effect,
            target: intent.target,
            patch_hash: intent.patch_hash,
        })
    }
    pub(crate) fn check_runtime_config_gate(
        &self,
        lease: &RuntimeConfigLease,
    ) -> CoordinationResult<()> {
        let authority = self.scheduling_authority()?;
        if authority.authority != SchedulingAuthority::Coordination
            || authority.tombstone
            || lease.effect.kind != ExecutionOutboxKind::RuntimeConfig
            || lease.effect.execution_device_id.as_deref()
                != Some(lease.effect.owner_device_id.as_str())
        {
            return Err(invalid());
        }
        let effect = self
            .execution_effect(&lease.effect.effect_id)?
            .ok_or_else(invalid)?;
        if effect != lease.effect {
            return Err(invalid());
        }
        if self
            .execution_claim(effect.claim_id.as_deref().ok_or_else(invalid)?)?
            .is_none_or(|claim| claim.agent_instance != lease.target)
        {
            return Err(invalid());
        }
        let (hash,policy,project_revision,grant_revision):(String,String,i64,i64)=self.conn.query_row("SELECT patch_hash,policy_version,project_revision,grant_revision FROM runtime_config_intents WHERE effect_id=?1",params![effect.effect_id],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)))?;
        let item = self.work_item(&effect.work_item_id)?.ok_or_else(invalid)?;
        let mandate = self
            .mandate(item.mandate_id.as_deref().ok_or_else(invalid)?)?
            .ok_or_else(invalid)?;
        let project =
            read_project_with_conn(&self.conn, item.project_id.as_deref().ok_or_else(invalid)?)?
                .ok_or_else(invalid)?;
        let grant = read_grant_with_conn(&self.conn, &project.project_id, &lease.target.agent_id)?
            .ok_or_else(invalid)?;
        if hash != lease.patch_hash
            || policy != super::store_proactivity::current_policy(&self.conn)?.policy_version
            || project.revision != project_revision as u64
            || grant.revision != grant_revision as u64
            || mandate.action_scope != vec![ActionScope::Configure, ActionScope::Dispatch]
        {
            return Err(invalid());
        }
        let facts = ExecutionGateFacts {
            coding_enabled: true,
            tab_grant_valid: true,
            capabilities_valid: true,
            target_alive: true,
            target_generation: Some(lease.target.generation.clone()),
        };
        self.check_execution_gate(
            &effect.effect_id,
            ExecutionGateCheckpoint::BodyWrite,
            &facts,
        )
    }
    pub(crate) fn settle_runtime_config(
        &mut self,
        lease: &RuntimeConfigLease,
        evidence: RuntimeConfigSettlement,
        current: Option<&crate::agents::state_registry::AgentInstanceState>,
        observations_synchronized: bool,
    ) -> CoordinationResult<()> {
        let observations_verified = observations_synchronized
            && evidence.identity_current
            && lease.effect.claim_id.as_deref().is_some_and(|claim_id| {
                if !evidence.writes_started {
                    return self.cancellation_history_matches(claim_id, &lease.target, current);
                }
                self.runtime_config_observation_matches(lease, current)
            });
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let effect = super::store_dispatch::read_effect_tx(&tx, &lease.effect.effect_id)?
            .ok_or_else(invalid)?;
        if effect.kind != ExecutionOutboxKind::RuntimeConfig
            || effect.work_item_id != lease.effect.work_item_id
            || effect.claim_id != lease.effect.claim_id
            || effect.execution_epoch != lease.effect.execution_epoch
        {
            return Err(invalid());
        }
        if matches!(effect.state, OutboxState::Done | OutboxState::Dropped) {
            return Ok(());
        }
        let claim = read_claim_tx(&tx, effect.claim_id.as_deref().ok_or_else(invalid)?)?
            .ok_or_else(invalid)?;
        let patch_hash: String = tx.query_row(
            "SELECT patch_hash FROM runtime_config_intents WHERE effect_id=?1",
            params![effect.effect_id],
            |row| row.get(0),
        )?;
        if patch_hash != lease.patch_hash
            || !claim.is_held()
            || claim.agent_instance != lease.target
            || Some(claim.current_assignment_id.as_str()) != effect.assignment_id.as_deref()
            || Some(claim.execution_epoch) != effect.execution_epoch
            || claim.coordinator_device_id != effect.owner_device_id
            || claim.coordinator_epoch != effect.coordinator_epoch
        {
            return Err(invalid());
        }
        let independently_observed = super::store_observed::independent_busy_seen(&tx, &claim)?;
        if !observations_verified && !independently_observed {
            // 未交付observer的Busy与观察断链都不能被后续Idle/迟到成功回调洗白。
            insert_evidence_tx(
                &tx,
                &Evidence {
                    evidence_id: new_id("ev"),
                    kind: EvidenceKind::TerminalObservation,
                    source: format!("independent_busy:{}", claim.claim_id),
                    agent_instance: Some(claim.agent_instance.clone()),
                    observed_at: Utc::now(),
                    acceptance_id: None,
                    summary: "实例配置收口缺少连续原实例观察证明，独立执行占用仍待对账".into(),
                    content_hash: None,
                    valid: true,
                },
            )?;
        }
        if !observations_verified
            || independently_observed
            || (evidence.writes_started
                && !(evidence.writes_completed
                    && evidence.picker_closed
                    && evidence.identity_current))
        {
            tx.execute(
                "UPDATE execution_outbox_effects SET state='ambiguous' WHERE effect_id=?1",
                params![effect.effect_id],
            )?;
            tx.execute("UPDATE execution_claims SET execution_state='unknown',revision=revision+1 WHERE claim_id=?1",params![claim.claim_id])?;
            tx.execute("UPDATE work_items SET waiting_on='evidence',attention='review',revision=revision+1 WHERE work_item_id=?1 AND lifecycle='open'",params![effect.work_item_id])?;
        } else {
            let now = Utc::now();
            let id = new_id("ev");
            let no_writes = !evidence.writes_started;
            tx.execute(
                "UPDATE execution_outbox_effects SET state=?1 WHERE effect_id=?2",
                params![if no_writes { "dropped" } else { "done" }, effect.effect_id],
            )?;
            let stopped = claim.execution_state == ClaimExecutionState::StopRequested;
            let reason = if no_writes {
                ReleaseReason::CancelledBeforeDelivery
            } else if stopped {
                ReleaseReason::Stopped
            } else {
                ReleaseReason::Completed
            };
            let kind = if no_writes {
                EvidenceKind::DeliveryCancellation
            } else if stopped {
                EvidenceKind::TaskStop
            } else {
                EvidenceKind::TaskCompletion
            };
            let proof = Evidence {
                evidence_id: id.clone(),
                kind,
                source: "runtime_config_verified".into(),
                agent_instance: Some(lease.target.clone()),
                observed_at: now,
                acceptance_id: None,
                summary: if no_writes {
                    "实例配置未发送任何按键"
                } else {
                    "实例配置OS写入已结束且控件已核验关闭"
                }
                .into(),
                content_hash: Some(lease.patch_hash.clone()),
                valid: true,
            };
            insert_evidence_tx(&tx, &proof)?;
            tx.execute("UPDATE assignments SET state='ended',end_reason=?1,ended_at=?2,revision=revision+1 WHERE assignment_id=?3",params![if evidence.all_fields_applied{"completed"}else{"failed"},format_timestamp(now),claim.current_assignment_id])?;
            if !stopped || no_writes {
                tx.execute(
                    "UPDATE execution_claims SET execution_state=?1 WHERE claim_id=?2",
                    params![
                        if no_writes { "reserved" } else { "running" },
                        claim.claim_id
                    ],
                )?;
            }
            release_execution_claim_tx(&tx, &claim.claim_id, reason, Some(&id), claim.revision)?;
            tx.execute("UPDATE work_items SET lifecycle='ended',outcome=?1,waiting_on='none',attention=CASE WHEN ?1='dropped' THEN 'failed' ELSE NULL END,revision=revision+1,updated_at=?2 WHERE work_item_id=?3 AND lifecycle='open'",params![if evidence.all_fields_applied{"completed"}else{"dropped"},format_timestamp(now),effect.work_item_id])?;
            tx.execute("UPDATE mandates SET status='revoked',revision=revision+1 WHERE mandate_id=(SELECT mandate_id FROM work_items WHERE work_item_id=?1) AND status='active'",params![effect.work_item_id])?;
        }
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup() -> (tempfile::TempDir, WorkStore, RuntimeConfigIntent) {
        let (dir, store) = super::super::store_dispatch::tests::store();
        let project = store.list_projects().unwrap().remove(0);
        let grant = read_grant_with_conn(&store.conn, &project.project_id, "claude-code")
            .unwrap()
            .unwrap();
        let intent = RuntimeConfigIntent {
            owner: "device-a".into(),
            target: crate::coordination::model::AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "pane-1".into(),
                agent_id: "claude-code".into(),
                generation: "42:1".into(),
                native_session_id: None,
            },
            project_id: project.project_id,
            project_revision: project.revision,
            grant_revision: grant.revision,
            patch_hash: "a".repeat(64),
            fields: vec!["thinking".into()],
            cancellation_history:
                crate::agents::state_registry::CancellationObservationHistory::new(false),
        };
        (dir, store, intent)
    }
    fn proof() -> RuntimeConfigSettlement {
        RuntimeConfigSettlement {
            writes_started: true,
            writes_completed: true,
            picker_closed: true,
            identity_current: true,
            all_fields_applied: true,
        }
    }
    fn current_entry(
        store: &WorkStore,
        lease: &RuntimeConfigLease,
    ) -> crate::agents::state_registry::AgentInstanceState {
        use crate::agents::state_registry::{
            entry_snapshot, new_agent_state_registry, reconcile_observed_instance, seed,
            AgentRunState,
        };
        let registry = new_agent_state_registry();
        seed(
            &registry,
            &lease.target.pane_id,
            &lease.target.agent_id,
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(
            &registry,
            &lease.target.pane_id,
            &lease.target.agent_id,
            Some(&lease.target.generation),
        );
        let mut entry = entry_snapshot(&registry, &lease.target.pane_id).unwrap();
        entry.cancellation_history = store
            .cancellation_histories
            .get(lease.effect.claim_id.as_deref().unwrap())
            .unwrap()
            .clone();
        entry
    }
    #[test]
    fn runtime_config_final_transaction_rejects_new_pending_busy_after_observer_sync() {
        let (_dir, mut store, intent) = setup();
        let lease = store.begin_runtime_config(intent).unwrap();
        let current = current_entry(&store, &lease);
        let mut entries =
            std::collections::HashMap::from([(lease.target.pane_id.clone(), current)]);
        for kind in ["busy", "idle"] {
            crate::agents::state_registry::apply_payload(
                &mut entries,
                &crate::pty::status_sink::TuiInteractionPayload {
                    kind,
                    tab_id: lease.target.pane_id.clone(),
                    agent_id: lease.target.agent_id.clone(),
                    excerpt: String::new(),
                    options: vec![],
                    status: None,
                },
                std::time::SystemTime::now(),
            );
        }
        store
            .settle_runtime_config(&lease, proof(), entries.get(&lease.target.pane_id), true)
            .unwrap();
        let claim = store
            .execution_claim(lease.effect.claim_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert!(
            claim.is_held(),
            "最终事务前的新pending不能越过已完成的observer同步"
        );
        assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
    }

    #[test]
    fn runtime_config_final_transaction_rejects_a_capture_not_yet_published() {
        let (_dir, mut store, intent) = setup();
        let lease = store.begin_runtime_config(intent).unwrap();
        let current = current_entry(&store, &lease);
        let registry = crate::agents::state_registry::new_agent_state_registry();
        registry
            .lock()
            .insert(lease.target.pane_id.clone(), current);
        let capture = crate::agents::state_registry::begin_safety_observation_capture(
            &registry,
            &lease.target.pane_id,
        );
        let entries = registry.lock();
        store
            .settle_runtime_config(&lease, proof(), entries.get(&lease.target.pane_id), true)
            .unwrap();
        drop(entries);
        let claim = store
            .execution_claim(lease.effect.claim_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert!(
            claim.is_held(),
            "已经开始但未publish的原帧必须阻止最终事务释放"
        );
        assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
        drop(capture);
    }

    #[test]
    fn runtime_config_lease_roundtrips_submicrosecond_clock_without_weakening_gate() {
        let (_dir, mut store, intent) = setup();
        let now = DateTime::parse_from_rfc3339("2026-11-03T06:55:22.123456700Z")
            .unwrap()
            .with_timezone(&Utc);
        let lease = store.begin_runtime_config_at(intent, now).unwrap();
        let persisted = store
            .execution_effect(&lease.effect.effect_id)
            .unwrap()
            .unwrap();
        assert_eq!(lease.effect, persisted);
        store.check_runtime_config_gate(&lease).unwrap();
        for nanos in [100, 1_000] {
            let mut changed = lease.clone();
            changed.effect.created_at += chrono::Duration::nanoseconds(nanos);
            assert!(store.check_runtime_config_gate(&changed).is_err());
        }
    }
    #[test]
    fn runtime_config_formal_reservation_and_closure_release_only_configure_work() {
        let (_dir, mut store, intent) = setup();
        let lease = store.begin_runtime_config(intent).unwrap();
        store.check_runtime_config_gate(&lease).unwrap();
        let item = store
            .work_item(&lease.effect.work_item_id)
            .unwrap()
            .unwrap();
        let mandate = store
            .mandate(item.mandate_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            mandate.action_scope,
            vec![ActionScope::Configure, ActionScope::Dispatch]
        );
        assert!(!mandate.action_scope.contains(&ActionScope::Edit));
        assert_eq!(lease.effect.kind, ExecutionOutboxKind::RuntimeConfig);
        assert_eq!(lease.effect.state, OutboxState::Executing);
        assert!(store
            .execution_claim(lease.effect.claim_id.as_deref().unwrap())
            .unwrap()
            .unwrap()
            .is_held());
        let raw: String = store
            .conn
            .query_row(
                "SELECT fields_json FROM runtime_config_intents",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(raw, "[\"thinking\"]");
        let current = current_entry(&store, &lease);
        store
            .settle_runtime_config(&lease, proof(), Some(&current), true)
            .unwrap();
        assert!(!store
            .execution_claim(lease.effect.claim_id.as_deref().unwrap())
            .unwrap()
            .unwrap()
            .is_held());
        assert_eq!(
            store
                .execution_effect(&lease.effect.effect_id)
                .unwrap()
                .unwrap()
                .state,
            OutboxState::Done
        );
        assert!(store
            .list_acceptances(&lease.effect.work_item_id)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .work_item(&lease.effect.work_item_id)
                .unwrap()
                .unwrap()
                .lifecycle,
            WorkLifecycle::Ended
        );
    }
    #[test]
    fn runtime_config_zero_write_cancels_but_unfinished_write_or_unclosed_picker_stays_held() {
        for incomplete in [0, 1, 2] {
            let (_dir, mut store, intent) = setup();
            let lease = store.begin_runtime_config(intent).unwrap();
            let mut evidence = proof();
            match incomplete {
                0 => evidence.writes_started = false,
                1 => evidence.writes_completed = false,
                _ => evidence.picker_closed = false,
            }
            let current = current_entry(&store, &lease);
            store
                .settle_runtime_config(&lease, evidence, Some(&current), true)
                .unwrap();
            let claim = store
                .execution_claim(lease.effect.claim_id.as_deref().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(claim.is_held(), incomplete != 0);
            assert_eq!(
                store
                    .execution_effect(&lease.effect.effect_id)
                    .unwrap()
                    .unwrap()
                    .state,
                if incomplete == 0 {
                    OutboxState::Dropped
                } else {
                    OutboxState::Ambiguous
                }
            );
            assert!(store
                .list_acceptances(&lease.effect.work_item_id)
                .unwrap()
                .is_empty());
            let item = store
                .work_item(&lease.effect.work_item_id)
                .unwrap()
                .unwrap();
            if incomplete == 0 {
                assert_eq!(
                    item.outcome,
                    Some(crate::coordination::work::WorkOutcome::Completed)
                );
            } else {
                assert!(item.is_open());
            }
        }
    }
    #[test]
    fn runtime_config_rechecks_policy_grant_hash_and_late_observed_conflict() {
        for mutation in [0, 1, 2, 3] {
            let (_dir, mut store, intent) = setup();
            let mut lease = store.begin_runtime_config(intent.clone()).unwrap();
            match mutation {
                0 => {
                    store
                        .conn
                        .execute("UPDATE project_access_grants SET revision=revision+1", [])
                        .unwrap();
                }
                1 => {
                    store
                        .update_proactivity_policy(
                            crate::coordination::proactivity::PolicyUpdateCommand {
                                expected_revision: 0,
                                mode: crate::coordination::proactivity::ProactivityMode::Off,
                                stall_after_ms: 60_000,
                                watchdog_enabled: false,
                                watchdog_cooldown_ms: 60_000,
                            },
                        )
                        .unwrap();
                }
                2 => lease.patch_hash = "b".repeat(64),
                _ => {
                    let project = store.list_projects().unwrap().remove(0);
                    let mut other = intent.target;
                    other.pane_id = "pane-user".into();
                    store
                        .sync_observed_busy(vec![crate::coordination::observed::ObservedBusyFact {
                            captured_at: Some(std::time::Instant::now()),
                            frame_fingerprint: None,
                            history_token: None,
                            instance: other,
                            project_id: Some(project.project_id),
                            canonical_root: Some(project.canonical_root),
                            observed_at: Utc::now(),
                        }])
                        .unwrap();
                }
            }
            assert!(store.check_runtime_config_gate(&lease).is_err());
        }
    }

    #[test]
    fn runtime_config_failed_operation_uses_existing_dropped_outcome_and_failure_attention() {
        let (_dir, mut store, intent) = setup();
        let lease = store.begin_runtime_config(intent).unwrap();
        let mut evidence = proof();
        evidence.all_fields_applied = false;
        evidence.writes_started = false;
        let current = current_entry(&store, &lease);
        store
            .settle_runtime_config(&lease, evidence, Some(&current), true)
            .unwrap();
        let item = store
            .work_item(&lease.effect.work_item_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            item.outcome,
            Some(crate::coordination::work::WorkOutcome::Dropped)
        );
        assert_eq!(
            serde_json::to_value(item.attention).unwrap(),
            serde_json::json!("failed")
        );
    }
    #[test]
    fn runtime_config_conflict_is_atomic_and_restart_never_replays_values() {
        let (dir, mut store, intent) = setup();
        let lease = store.begin_runtime_config(intent.clone()).unwrap();
        let count = store.list_work_items(100).unwrap().len();
        assert!(store.begin_runtime_config(intent).is_err());
        assert_eq!(store.list_work_items(100).unwrap().len(), count);
        store.recover_execution_outbox().unwrap();
        assert!(store.check_runtime_config_gate(&lease).is_err());
        assert_eq!(
            store
                .execution_effect(&lease.effect.effect_id)
                .unwrap()
                .unwrap()
                .state,
            OutboxState::Ambiguous
        );
        assert!(store
            .execution_claim(lease.effect.claim_id.as_deref().unwrap())
            .unwrap()
            .unwrap()
            .is_held());
        drop(store);
        let recovered = WorkStore::open(dir.path().join("work.sqlite3")).unwrap();
        assert!(recovered
            .execution_claim(lease.effect.claim_id.as_deref().unwrap())
            .unwrap()
            .unwrap()
            .is_held());
    }

    #[test]
    fn runtime_config_schema_is_created_on_fresh_and_early_v6_upgrade_without_authority_change() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("work.sqlite");
        let store = WorkStore::open(&path).unwrap();
        let authority = store.scheduling_authority().unwrap();
        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM runtime_config_intents", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
        store
            .conn
            .execute_batch("DROP TABLE runtime_config_intents")
            .unwrap();
        drop(store);
        let upgraded = WorkStore::open(&path).unwrap();
        assert_eq!(upgraded.scheduling_authority().unwrap(), authority);
        let count: i64 = upgraded
            .conn
            .query_row("SELECT COUNT(*) FROM runtime_config_intents", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }
}

impl WorkStore {
    pub(crate) fn runtime_config_exit_candidates(
        &self,
        device: &str,
    ) -> CoordinationResult<Vec<crate::coordination::execution::ExecutionClaim>> {
        let mut query=self.conn.prepare("SELECT DISTINCT c.claim_id FROM execution_claims c JOIN execution_outbox_effects e ON e.claim_id=c.claim_id JOIN runtime_config_intents i ON i.effect_id=e.effect_id WHERE c.occupancy='held' AND c.execution_device_id=?1 AND e.kind='runtime_config' AND c.current_assignment_id=e.assignment_id ORDER BY c.created_at LIMIT 128")?;
        let ids = query
            .query_map(params![device], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        ids.into_iter()
            .map(|id| self.execution_claim(&id)?.ok_or_else(invalid))
            .collect()
    }
    pub(crate) fn settle_runtime_config_process_exit(
        &mut self,
        id: &str,
        expected_revision: u64,
        instance: &crate::coordination::model::AgentInstanceKey,
    ) -> CoordinationResult<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(claim) = read_claim_tx(&tx, id)? else {
            return Ok(false);
        };
        if !claim.is_held()
            || claim.revision != expected_revision
            || claim.agent_instance != *instance
            || claim.execution_device_id != instance.device_id
            || claim.coordinator_device_id != instance.device_id
            || !claim.confirmed
            || !crate::coordination::observed_exit::verified_process_exit(instance)
        {
            return Ok(false);
        }
        let assignment = super::store_work::read_assignment_tx(&tx, &claim.current_assignment_id)?
            .ok_or_else(invalid)?;
        let item = super::store_work::read_work_item_tx(&tx, &assignment.work_item_id)?
            .ok_or_else(invalid)?;
        let mandate = super::store_work::read_mandate_tx(
            &tx,
            item.mandate_id.as_deref().ok_or_else(invalid)?,
        )?
        .ok_or_else(invalid)?;
        if assignment.active_children != 0
            || assignment.claim_id.as_deref() != Some(id)
            || assignment.agent_instance != *instance
            || item.plan_id.is_some()
            || item.current_acceptance_id.is_some()
            || mandate.action_scope != vec![ActionScope::Configure, ActionScope::Dispatch]
            || mandate.strength != MandateStrength::Explicit
        {
            return Ok(false);
        }
        let effect_id:Option<String>=tx.query_row("SELECT e.effect_id FROM execution_outbox_effects e JOIN runtime_config_intents i ON i.effect_id=e.effect_id WHERE e.kind='runtime_config' AND e.claim_id=?1 AND e.assignment_id=?2 AND e.reservation_id=?3",params![id,assignment.assignment_id,claim.reservation_id],|row|row.get(0)).optional()?;
        let Some(effect_id) = effect_id else {
            return Ok(false);
        };
        let effect = super::store_dispatch::read_effect_tx(&tx, &effect_id)?.ok_or_else(invalid)?;
        if effect.work_item_id != item.work_item_id
            || effect.owner_device_id != claim.coordinator_device_id
            || effect.coordinator_epoch != claim.coordinator_epoch
            || effect.execution_epoch != Some(claim.execution_epoch)
        {
            return Ok(false);
        }
        let conflicting:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM execution_outbox_effects WHERE reservation_id=?1 AND effect_id!=?2 AND kind IN ('terminal_write','runtime_config') AND state IN ('pending','executing','ambiguous')) OR EXISTS(SELECT 1 FROM execution_effect_receipts WHERE reservation_id=?1 AND state='unknown')",params![claim.reservation_id,effect_id],|row|row.get(0))?;
        if conflicting {
            return Ok(false);
        }
        // pending才证明尚未认领；已发/不确定写用done表示由退出证据收口，绝不伪记零投递。
        tx.execute("UPDATE execution_outbox_effects SET state=CASE WHEN state='pending' THEN 'dropped' WHEN state IN ('executing','ambiguous') THEN 'done' ELSE state END WHERE effect_id=?1",params![effect_id])?;
        let now = Utc::now();
        let evidence_id = new_id("ev");
        insert_evidence_tx(
            &tx,
            &Evidence {
                evidence_id: evidence_id.clone(),
                kind: EvidenceKind::ProcessExit,
                source: "runtime_config_process_exit".into(),
                agent_instance: Some(instance.clone()),
                observed_at: now,
                acceptance_id: None,
                summary: "原实例进程已退出，配置操作中断".into(),
                content_hash: None,
                valid: true,
            },
        )?;
        tx.execute("UPDATE assignments SET state='ended',end_reason='interrupted',ended_at=?1,revision=revision+1 WHERE assignment_id=?2",params![format_timestamp(now),assignment.assignment_id])?;
        release_execution_claim_tx(
            &tx,
            id,
            ReleaseReason::Exited,
            Some(&evidence_id),
            expected_revision,
        )?;
        tx.execute("UPDATE work_items SET lifecycle='ended',outcome='dropped',waiting_on='none',attention='failed',revision=revision+1,updated_at=?1 WHERE work_item_id=?2",params![format_timestamp(now),item.work_item_id])?;
        tx.execute("UPDATE mandates SET status='revoked',revision=revision+1 WHERE mandate_id=?1 AND status='active'",params![mandate.mandate_id])?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(true)
    }
}
