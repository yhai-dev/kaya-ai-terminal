// observed 是已发生的事实；登记它不授予执行权、不触发任务调度切换。
use super::store_execution::{insert_claim_tx, read_claim_tx};
use super::store_work::{insert_assignment_tx, insert_work_item_tx};
use super::{
    bump_work_revision, new_id, CoordinationError, CoordinationResult, WorkStore, WorkStoreHandle,
};
use crate::coordination::capabilities::stable_hash;
use crate::coordination::execution::{
    ClaimExecutionState, ClaimOccupancy, ExecutionClaim, ResourceScope,
};
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::observed::ObservedBusyFact;
use crate::coordination::work::{
    Assignment, AssignmentMode, AssignmentState, WaitingOn, WorkItem, WorkItemMode, WorkLifecycle,
};
use rusqlite::{params, OptionalExtension};

impl WorkStore {
    pub(crate) fn confirm_observed_process_exit(
        &mut self,
        claim_id: String,
        expected_revision: u64,
        instance: AgentInstanceKey,
    ) -> CoordinationResult<bool> {
        use super::store_work::{insert_evidence_tx, read_assignment_tx, read_work_item_tx};
        use crate::coordination::work::{Evidence, EvidenceKind};
        if !crate::coordination::observed_exit::verified_process_exit(&instance) {
            return Ok(false);
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(claim) = read_claim_tx(&tx, &claim_id)? else {
            return Ok(false);
        };
        if claim.revision != expected_revision
            || !claim.is_held()
            || !claim.confirmed
            || claim.reservation_id.is_some()
            || claim.agent_instance != instance
        {
            return Ok(false);
        }
        let Some(assignment) = read_assignment_tx(&tx, &claim.current_assignment_id)? else {
            return Ok(false);
        };
        let Some(item) = read_work_item_tx(&tx, &assignment.work_item_id)? else {
            return Ok(false);
        };
        if item.mode != WorkItemMode::Observed
            || assignment.mode != AssignmentMode::Observed
            || assignment.agent_instance != instance
        {
            return Ok(false);
        }
        let pending:i64=tx.query_row("SELECT COUNT(*) FROM execution_outbox_effects WHERE assignment_id=?1 AND state IN ('pending','executing','ambiguous')",params![assignment.assignment_id],|r|r.get(0))?;
        let unknown:i64=tx.query_row("SELECT COUNT(*) FROM execution_effect_receipts WHERE (assignment_id=?1 OR claim_id=?2) AND state='unknown'",params![assignment.assignment_id,claim_id],|r|r.get(0))?;
        if assignment.active_children != 0 || pending != 0 || unknown != 0 {
            if claim.execution_state != ClaimExecutionState::Unknown {
                tx.execute("UPDATE execution_claims SET execution_state='unknown',revision=revision+1 WHERE claim_id=?1",params![claim_id])?;
                bump_work_revision(&tx)?;
            }
            tx.commit()?;
            return Ok(false);
        }
        let now = chrono::Utc::now();
        let evidence_id = new_id("ev");
        insert_evidence_tx(
            &tx,
            &Evidence {
                evidence_id: evidence_id.clone(),
                kind: EvidenceKind::ProcessExit,
                source: "os_verified_observed_exit".into(),
                agent_instance: Some(instance),
                observed_at: now,
                acceptance_id: None,
                summary: "操作系统已核验原实例进程结束，相关写入与后台工作已收口".into(),
                content_hash: None,
                valid: true,
            },
        )?;
        tx.execute("UPDATE assignments SET state='ended',ended_at=?1,end_reason='interrupted',revision=revision+1 WHERE assignment_id=?2",params![now.to_rfc3339(),assignment.assignment_id])?;
        super::store_execution::release_execution_claim_tx(
            &tx,
            &claim_id,
            crate::coordination::execution::ReleaseReason::Exited,
            Some(&evidence_id),
            claim.revision,
        )?;
        tx.execute("UPDATE work_items SET lifecycle='ended',outcome='dropped',waiting_on='none',attention=NULL,revision=revision+1,updated_at=?1 WHERE work_item_id=?2 AND lifecycle='open'",params![now.to_rfc3339(),item.work_item_id])?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(true)
    }
    /// 连续性缺失只围栏已存在的原身份占用，不把未知帧伪造成新Observed工作。
    pub(crate) fn fence_observation_continuity(
        &mut self,
        mut instances: Vec<AgentInstanceKey>,
    ) -> CoordinationResult<()> {
        for (claim_id, history) in &self.cancellation_histories {
            if !history.active() {
                if let Some(claim) = read_claim_tx(&self.conn, claim_id)? {
                    if claim.is_held() && !instances.contains(&claim.agent_instance) {
                        instances.push(claim.agent_instance);
                    }
                }
            }
        }
        let changes_before = self.conn.total_changes();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut changed = false;
        for instance in instances {
            let id: Option<String> = tx.query_row("SELECT claim_id FROM execution_claims WHERE execution_device_id=?1 AND pane_id=?2 AND agent_id=?3 AND generation=?4 AND occupancy='held'", params![instance.device_id,instance.pane_id,instance.agent_id,instance.generation], |row| row.get(0)).optional()?;
            let Some(id) = id else {
                continue;
            };
            let mut claim = read_claim_tx(&tx, &id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
            if !independent_busy_seen(&tx, &claim)? {
                super::store_work::insert_evidence_tx(
                    &tx,
                    &crate::coordination::work::Evidence {
                        evidence_id: new_id("ev"),
                        kind: crate::coordination::work::EvidenceKind::TerminalObservation,
                        source: format!("independent_busy:{}", claim.claim_id),
                        agent_instance: Some(claim.agent_instance.clone()),
                        observed_at: chrono::Utc::now(),
                        acceptance_id: None,
                        summary: "原执行观察连续性缺失，旧许可保持未知占用".into(),
                        content_hash: None,
                        valid: true,
                    },
                )?;
                changed = true;
            }
            if claim.execution_state != ClaimExecutionState::Unknown {
                claim.execution_state = ClaimExecutionState::Unknown;
                claim.revision += 1;
                tx.execute("UPDATE execution_claims SET execution_state='unknown',revision=?1 WHERE claim_id=?2",params![super::sqlite_i64(claim.revision,"claim_revision")?,claim.claim_id])?;
                super::store_execution::update_request_claim_tx(
                    &tx,
                    &claim,
                    crate::coordination::execution::ReservationState::Unknown,
                )?;
                tx.execute("UPDATE execution_reservations SET state='unknown',claim_revision=?1,revision=revision+1 WHERE claim_id=?2 AND state='accepted'",params![claim.revision as i64,claim.claim_id])?;
                tx.execute("UPDATE execution_outbox_effects SET state=CASE WHEN state='pending' THEN 'dropped' ELSE 'ambiguous' END WHERE claim_id=?1 AND state IN ('pending','executing')",params![claim.claim_id])?;
                tx.execute("UPDATE work_items SET waiting_on='person',attention='review',revision=revision+1 WHERE lifecycle='open' AND work_item_id IN (SELECT work_item_id FROM assignments WHERE assignment_id=?1)",params![claim.current_assignment_id])?;
                changed = true;
            }
        }
        if changed {
            bump_work_revision(&tx)?;
        }
        // 清洁观察同步没有SQL变更；只释放读快照，不能凭空撤销刚签出的能力许可。
        if tx.total_changes() == changes_before {
            tx.rollback()?;
        } else {
            tx.commit()?;
        }
        Ok(())
    }

    pub fn sync_observed_busy(
        &mut self,
        facts: Vec<ObservedBusyFact>,
    ) -> CoordinationResult<Vec<ExecutionClaim>> {
        if facts.len() > 512 {
            return Err(CoordinationError::InvalidWorkEntity("observed_capacity"));
        }
        let mut history_ack = self.observation_history_ack.clone();
        let changes_before = self.conn.total_changes();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut claims = Vec::new();
        let mut changed = false;
        for fact in facts {
            let history_duplicate =
                fact.history_token
                    .as_ref()
                    .is_some_and(|(history, sequence)| {
                        // observer与最终写同步可能乱序，不能用最大seq吞掉更早的pre-phase Busy。
                        !history_ack
                            .entry(history.clone())
                            .or_default()
                            .mark(*sequence)
                    });
            if !fact.instance.has_required_identity() {
                return Err(CoordinationError::UnknownInstance);
            }
            let existing:Option<String>=tx.query_row("SELECT claim_id FROM execution_claims WHERE execution_device_id=?1 AND agent_device_id=?1 AND pane_id=?2 AND agent_id=?3 AND generation=?4 AND occupancy='held'",params![fact.instance.device_id,fact.instance.pane_id,fact.instance.agent_id,fact.instance.generation],|r|r.get(0)).optional()?;
            if let Some(id) = existing {
                let mut claim =
                    read_claim_tx(&tx, &id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
                // 重复事件只允许扩大既有Observed范围，不重做执行fence或创造新工作。
                if history_duplicate && claim.reservation_id.is_some() {
                    continue;
                }
                // 仅本次确证的持域输入可解释 Busy。没有完整 proof 的观测仍永久 fence。
                if owned_input_phase_matches(
                    &self.input_phases,
                    &tx,
                    &claim,
                    fact.observed_at,
                    fact.captured_at,
                    fact.frame_fingerprint.as_deref(),
                )? {
                    claims.push(claim);
                    continue;
                }
                // 预留后、实际投递前出现独立 Busy，旧许可已经不能归属该用户工作。
                // 后续 Idle 只表示当前状态，不能恢复旧 Effect 的授权。
                let independently_observed: bool = independent_busy_seen(&tx, &claim)?;
                if claim.reservation_id.is_some()
                    && claim.execution_state != ClaimExecutionState::Running
                    && !independently_observed
                {
                    super::store_work::insert_evidence_tx(
                        &tx,
                        &crate::coordination::work::Evidence {
                            evidence_id: new_id("ev"),
                            kind: crate::coordination::work::EvidenceKind::TerminalObservation,
                            source: format!("independent_busy:{}", claim.claim_id),
                            agent_instance: Some(claim.agent_instance.clone()),
                            observed_at: fact.observed_at,
                            acceptance_id: None,
                            summary: "原预留期间观察到独立用户工作，零投递取消不能释放其占用"
                                .into(),
                            content_hash: None,
                            valid: true,
                        },
                    )?;
                    claim.execution_state = ClaimExecutionState::Unknown;
                    claim.revision += 1;
                    tx.execute("UPDATE execution_claims SET execution_state='unknown',revision=?1 WHERE claim_id=?2",params![super::sqlite_i64(claim.revision,"claim_revision")?,claim.claim_id])?;
                    super::store_execution::update_request_claim_tx(
                        &tx,
                        &claim,
                        crate::coordination::execution::ReservationState::Unknown,
                    )?;
                    tx.execute("UPDATE execution_reservations SET state='unknown',claim_revision=?1,revision=revision+1 WHERE claim_id=?2 AND state='accepted'", params![super::sqlite_i64(claim.revision,"claim_revision")?,claim.claim_id])?;
                    tx.execute("UPDATE execution_outbox_effects SET state=CASE WHEN state='pending' THEN 'dropped' ELSE 'ambiguous' END WHERE claim_id=?1 AND state IN ('pending','executing')",params![claim.claim_id])?;
                    tx.execute("UPDATE work_items SET waiting_on='person',attention='review',revision=revision+1 WHERE lifecycle='open' AND work_item_id IN (SELECT work_item_id FROM assignments WHERE assignment_id=?1)",params![claim.current_assignment_id])?;
                    changed = true;
                }
                // 同一用户工作换过 cwd 只能扩大观察范围，不能把旧范围遗忘。
                if claim.reservation_id.is_none()
                    && !claim.resource_scope.resources.iter().any(|r| r == "*")
                {
                    let next = observed_scope(fact.canonical_root.as_deref());
                    let mut resources = claim.resource_scope.resources.clone();
                    resources.extend(next.resources);
                    resources.sort();
                    resources.dedup();
                    let widened = if resources.len() > 32 || resources.iter().any(|r| r == "*") {
                        observed_scope(None)
                    } else {
                        ResourceScope::new(resources)
                            .ok_or(CoordinationError::InvalidWorkEntity("observed_scope"))?
                    };
                    if widened != claim.resource_scope {
                        claim.resource_scope = widened;
                        claim.revision += 1;
                        tx.execute("UPDATE execution_claims SET resource_scope_json=?1,revision=?2 WHERE claim_id=?3",params![super::to_json(&claim.resource_scope)?,super::sqlite_i64(claim.revision,"claim_revision")?,claim.claim_id])?;
                        changed = true;
                    }
                }
                claims.push(claim);
                continue;
            }
            if history_duplicate {
                continue;
            }
            let scope = observed_scope(fact.canonical_root.as_deref());
            let work_id = new_id("work");
            let assignment_id = new_id("as");
            let claim_id = new_id("clm");
            let summary = "观察到 Agent 正在执行用户工作".to_owned();
            let item = WorkItem {
                work_item_id: work_id.clone(),
                owner_device_id: fact.instance.device_id.clone(),
                coordinator_epoch: 0,
                plan_id: None,
                plan_revision: None,
                mode: WorkItemMode::Observed,
                project_id: fact.project_id,
                parent_id: None,
                goal_summary: summary.clone(),
                goal_hash: stable_hash(&summary),
                acceptance_criteria: vec![],
                current_acceptance_id: None,
                mandate_id: None,
                inputs: vec![],
                declared_write_scope: vec![],
                required_resources: vec![],
                legacy_evidence: None,
                lifecycle: WorkLifecycle::Open,
                outcome: None,
                waiting_on: WaitingOn::Evidence,
                attention: None,
                revision: 1,
                created_at: fact.observed_at,
                updated_at: fact.observed_at,
            };
            let assignment = Assignment {
                assignment_id: assignment_id.clone(),
                work_item_id: work_id,
                agent_instance: fact.instance.clone(),
                mode: AssignmentMode::Observed,
                attempt: 1,
                state: AssignmentState::Running,
                recovery_of: None,
                claim_id: Some(claim_id.clone()),
                active_children: 0,
                latest_report: None,
                started_at: fact.observed_at,
                ended_at: None,
                end_reason: None,
                revision: 1,
            };
            let claim = ExecutionClaim {
                claim_id,
                reservation_id: None,
                current_assignment_id: assignment_id,
                coordinator_device_id: fact.instance.device_id.clone(),
                coordinator_epoch: 0,
                execution_device_id: fact.instance.device_id.clone(),
                execution_epoch: 1,
                agent_instance: fact.instance,
                resource_scope: scope,
                execution_state: ClaimExecutionState::Running,
                occupancy: ClaimOccupancy::Held,
                confirmed: true,
                release_reason: None,
                release_evidence_id: None,
                created_at: fact.observed_at,
                released_at: None,
                revision: 1,
            };
            insert_work_item_tx(&tx, &item)?;
            insert_assignment_tx(&tx, &assignment)?;
            // 与已有另一实例的真实占用重叠时也必须保留这一事实；Registry
            // 后续预留/最终 Gate 会拒绝冲突，不能因冲突而丢弃观察。
            insert_claim_tx(&tx, &claim)?;
            claims.push(claim);
            changed = true;
        }
        if changed {
            bump_work_revision(&tx)?;
        }
        // 仅确认本次持域回显/重复历史时无需SQL提交；有独立事实的写入仍完整提交后ack。
        if tx.total_changes() == changes_before {
            tx.rollback()?;
        } else {
            tx.commit()?;
        }
        self.observation_history_ack = history_ack;
        Ok(claims)
    }
}
pub(super) fn independent_busy_seen(
    conn: &rusqlite::Connection,
    claim: &ExecutionClaim,
) -> CoordinationResult<bool> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM evidence WHERE source=?1 AND kind='terminal_observation' AND valid=1 AND agent_instance_json=?2)", params![format!("independent_busy:{}",claim.claim_id),super::to_json(&Some(claim.agent_instance.clone()))?], |row|row.get(0))?)
}

/// Running只能由原Owner签出的同执行输入持域；普通Running和Unknown不扩大权限。
fn owned_input_claim_state_allowed(
    conn: &rusqlite::Connection,
    phase: &crate::coordination::input_phase::OwnedInputPhase,
    claim: &ExecutionClaim,
) -> CoordinationResult<bool> {
    let local_owner = phase.kind == crate::coordination::outbox::ExecutionOutboxKind::TerminalWrite
        && super::store_dispatch::read_effect_tx(conn, &phase.effect_id)?.is_some_and(|effect| {
            effect
                .payload_ref
                .starts_with(crate::coordination::owner_input::OWNER_INPUT_PREFIX)
        });
    if claim.execution_state == ClaimExecutionState::Reserved && !local_owner {
        return Ok(true);
    }
    if !matches!(
        claim.execution_state,
        ClaimExecutionState::Running | ClaimExecutionState::Reserved
    ) || !claim.confirmed
    {
        return Ok(false);
    }
    if phase.kind != crate::coordination::outbox::ExecutionOutboxKind::TerminalWrite {
        return Ok(false);
    }
    let Some(effect) = super::store_dispatch::read_effect_tx(conn, &phase.effect_id)? else {
        return Ok(false);
    };
    if effect.kind != phase.kind
        || effect.state != crate::coordination::outbox::OutboxState::Executing
        || effect.claim_id.as_deref() != Some(claim.claim_id.as_str())
        || effect.claim_revision != Some(claim.revision)
        || effect.assignment_id.as_deref() != Some(claim.current_assignment_id.as_str())
        || effect.execution_epoch != Some(claim.execution_epoch)
        || !effect
            .payload_ref
            .starts_with(crate::coordination::owner_input::OWNER_INPUT_PREFIX)
    {
        return Ok(false);
    }
    let Some(assignment) =
        super::store_work::read_assignment_tx(conn, &claim.current_assignment_id)?
    else {
        return Ok(false);
    };
    Ok(super::store_router::validate_owner_input_effect(conn, &effect, &assignment).is_ok())
}

fn owned_input_phase_matches(
    phases: &std::collections::HashMap<
        String,
        std::sync::Weak<crate::coordination::input_phase::OwnedInputPhase>,
    >,
    conn: &rusqlite::Connection,
    claim: &ExecutionClaim,
    observed_at: chrono::DateTime<chrono::Utc>,
    captured_at: Option<std::time::Instant>,
    frame_fingerprint: Option<&str>,
) -> CoordinationResult<bool> {
    let (Some(captured_at), Some(frame_fingerprint)) = (captured_at, frame_fingerprint) else {
        return Ok(false);
    };
    let Some(phase) = phases
        .get(&claim.claim_id)
        .and_then(std::sync::Weak::upgrade)
    else {
        return Ok(false);
    };
    if observed_at < phase.started_at
        || phase.claim_id != claim.claim_id
        || phase.claim_revision != claim.revision
        || phase.instance != claim.agent_instance
        || !claim.is_held()
        || !owned_input_claim_state_allowed(conn, &phase, claim)?
    {
        return Ok(false);
    }
    let permitted =
        super::store_dispatch::read_effect_tx(conn, &phase.effect_id)?.is_some_and(|effect| {
            effect.kind == phase.kind
                && effect.claim_id.as_deref() == Some(claim.claim_id.as_str())
                && effect.claim_revision == Some(claim.revision)
                && effect.state == crate::coordination::outbox::OutboxState::Executing
        });
    Ok(permitted && phase.current(observed_at, captured_at, frame_fingerprint))
}
impl WorkStore {
    pub fn register_owned_input_phase(
        &mut self,
        marker: std::sync::Arc<crate::coordination::input_phase::OwnedInputPhase>,
    ) -> CoordinationResult<()> {
        self.input_phases
            .retain(|_, phase| phase.strong_count() != 0);
        let claim = read_claim_tx(&self.conn, &marker.claim_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if marker.instance != claim.agent_instance
            || marker.claim_revision != claim.revision
            || !claim.is_held()
            || !owned_input_claim_state_allowed(&self.conn, &marker, &claim)?
            || self.input_phases.len() >= 1024
        {
            return Err(CoordinationError::InvalidWorkEntity("gate_claim_permit"));
        }
        self.input_phases
            .insert(marker.claim_id.clone(), std::sync::Arc::downgrade(&marker));
        Ok(())
    }
}
impl WorkStoreHandle {
    pub async fn register_owned_input_phase(
        &self,
        marker: std::sync::Arc<crate::coordination::input_phase::OwnedInputPhase>,
    ) -> CoordinationResult<()> {
        self.access(move |store| store.register_owned_input_phase(marker))
            .await
    }
}

fn observed_scope(root: Option<&str>) -> ResourceScope {
    let root = root
        .map(|s| s.replace('\\', "/"))
        .map(|s| s.trim_end_matches('/').to_owned());
    let safe = root.filter(|r| {
        !r.is_empty()
            && r.len() <= 256
            && crate::coordination::model::clean_metadata(r, 256).as_deref() == Some(r.as_str())
    });
    ResourceScope::new(vec![safe.unwrap_or_else(|| "*".into())]).expect("fixed observed scope")
}
impl WorkStoreHandle {
    pub async fn sync_observed_busy(
        &self,
        facts: Vec<ObservedBusyFact>,
    ) -> CoordinationResult<Vec<ExecutionClaim>> {
        self.access(move |store| store.sync_observed_busy(facts))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::execution::{request_fingerprint, ExecutionRequest, ReservationState};
    use crate::coordination::work_store::store_execution::ReservationTarget;
    use chrono::Utc;
    use rusqlite::Connection;
    fn instance(pane: &str) -> AgentInstanceKey {
        AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: pane.into(),
            agent_id: "kimi-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        }
    }
    fn fact(root: Option<&str>) -> ObservedBusyFact {
        ObservedBusyFact {
            captured_at: Some(std::time::Instant::now()),
            frame_fingerprint: None,
            history_token: None,
            instance: instance("busy-pane"),
            project_id: None,
            canonical_root: root.map(str::to_owned),
            observed_at: Utc::now(),
        }
    }
    fn reserve(store: &mut WorkStore, root: &str) -> super::super::store_execution::ReserveOutcome {
        let target = instance("idle-pane");
        let scope = ResourceScope::new(vec![root.into()]).unwrap();
        let request = ExecutionRequest {
            reservation_id: "reservation-1".into(),
            owner_device_id: "home-b".into(),
            coordinator_epoch: 1,
            assignment_id: "assignment-b".into(),
            agent_instance: target.clone(),
            resource_scope: scope.clone(),
            request_fingerprint: request_fingerprint(
                "assignment-b",
                "home-b",
                1,
                "device-a",
                &target,
                &scope,
            ),
            state: ReservationState::Prepared,
            claim_id: None,
            execution_epoch: None,
            claim_revision: None,
            denial_code: None,
            received_at: Utc::now(),
            revision: 1,
        };
        store
            .reserve_execution(
                &request,
                &ReservationTarget::from_instance(&target, true, false),
            )
            .unwrap()
    }
    #[test]
    fn replayed_history_only_widens_existing_observed_scope_without_creating_work() {
        let mut store = WorkStore::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let mut scoped = fact(Some("/repo-a"));
        scoped.history_token = Some(("history-a".into(), 1));
        let original = store
            .sync_observed_busy(vec![scoped.clone()])
            .unwrap()
            .remove(0);
        scoped.canonical_root = None;
        let widened = store
            .sync_observed_busy(vec![scoped.clone()])
            .unwrap()
            .remove(0);
        assert_eq!(original.claim_id, widened.claim_id);
        assert_eq!(widened.resource_scope.resources, vec!["*"]);
        assert_eq!(store.list_work_items(10).unwrap().len(), 1);
        // 已处理的own/历史token没有当前held投影时，不可凭重放生出新Claim。
        store
            .conn
            .execute(
                "UPDATE execution_claims SET occupancy='released' WHERE claim_id=?1",
                params![widened.claim_id],
            )
            .unwrap();
        assert!(store.sync_observed_busy(vec![scoped]).unwrap().is_empty());
        assert_eq!(store.list_work_items(10).unwrap().len(), 1);
    }

    #[test]
    fn observed_busy_blocks_other_instance_and_keeps_original_claim_on_replay() {
        let mut store = WorkStore::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let first = store.sync_observed_busy(vec![fact(Some("/repo"))]).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(
            store.sync_observed_busy(vec![fact(Some("/repo"))]).unwrap()[0].claim_id,
            first[0].claim_id
        );
        assert!(reserve(&mut store, "/repo/src").claim.is_none());
        assert_eq!(store.list_work_items(10).unwrap().len(), 1);
        assert_eq!(
            store.scheduling_authority().unwrap().authority,
            crate::coordination::model::SchedulingAuthority::Legacy
        );
    }
    #[test]
    fn unknown_observed_scope_blocks_any_writer_but_not_readonly() {
        let mut store = WorkStore::initialize(Connection::open_in_memory().unwrap()).unwrap();
        store.sync_observed_busy(vec![fact(None)]).unwrap();
        assert!(reserve(&mut store, "/unrelated/src").claim.is_none());
        let unknown = ResourceScope::new(vec!["*".into()]).unwrap();
        assert!(!unknown.overlaps(&ResourceScope::new(vec![]).unwrap()));
    }
    #[test]
    fn real_observed_conflict_is_recorded_and_idle_does_not_release() {
        let mut store = WorkStore::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let managed = reserve(&mut store, "/repo/src").claim.unwrap();
        let observed = store.sync_observed_busy(vec![fact(Some("/repo"))]).unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(store.held_claims("device-a").unwrap().len(), 2);
        store.sync_observed_busy(vec![]).unwrap();
        assert_eq!(
            store
                .execution_claim(&managed.claim_id)
                .unwrap()
                .unwrap()
                .occupancy,
            ClaimOccupancy::Held
        );
    }
    #[test]
    fn changing_observed_cwd_widens_scope_instead_of_forgetting_old_root() {
        let mut store = WorkStore::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let first = store
            .sync_observed_busy(vec![fact(Some("/repo-a"))])
            .unwrap();
        let second = store
            .sync_observed_busy(vec![fact(Some("/repo-b"))])
            .unwrap();
        assert_eq!(first[0].claim_id, second[0].claim_id);
        assert!(second[0]
            .resource_scope
            .resources
            .contains(&"/repo-a".to_owned()));
        assert!(second[0]
            .resource_scope
            .resources
            .contains(&"/repo-b".to_owned()));
        assert!(reserve(&mut store, "/repo-b/src").claim.is_none());
    }
    #[test]
    fn pid_replacement_and_finished_effect_do_not_release_observed_claim_without_containment() {
        let mut store = WorkStore::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let pid = std::process::id() as i32;
        let start = crate::agents::instance::process_started_at(pid);
        assert_ne!(start, 0);
        let mut observation = fact(Some("/repo"));
        observation.instance.generation = format!("{pid}:{start}");
        let claim = store
            .sync_observed_busy(vec![observation.clone()])
            .unwrap()
            .remove(0);
        assert!(!store
            .confirm_observed_process_exit(
                claim.claim_id.clone(),
                claim.revision,
                claim.agent_instance.clone()
            )
            .unwrap());
        observation.instance.generation = format!("{pid}:{}", start + 1);
        let dead = store
            .sync_observed_busy(vec![observation])
            .unwrap()
            .remove(0);
        store.conn.execute("INSERT INTO execution_outbox_effects(effect_id,kind,work_item_id,assignment_id,owner_device_id,coordinator_epoch,work_revision,payload_ref,state,attempt,created_at) VALUES('inflight','terminal_write',?1,?2,'device-a',0,1,'work:observed','ambiguous',1,?3)",params![store.assignment(&dead.current_assignment_id).unwrap().unwrap().work_item_id,dead.current_assignment_id,Utc::now().to_rfc3339()]).unwrap();
        assert!(!store
            .confirm_observed_process_exit(
                dead.claim_id.clone(),
                dead.revision,
                dead.agent_instance.clone()
            )
            .unwrap());
        let unknown = store.execution_claim(&dead.claim_id).unwrap().unwrap();
        assert!(unknown.is_held());
        assert_eq!(unknown.execution_state, dead.execution_state);
        store
            .conn
            .execute(
                "UPDATE execution_outbox_effects SET state='done' WHERE effect_id='inflight'",
                [],
            )
            .unwrap();
        assert!(!store
            .confirm_observed_process_exit(
                unknown.claim_id.clone(),
                unknown.revision,
                unknown.agent_instance.clone()
            )
            .unwrap());
        assert_eq!(
            store
                .execution_claim(&unknown.claim_id)
                .unwrap()
                .unwrap()
                .release_reason,
            None
        );
        assert!(store
            .execution_claim(&unknown.claim_id)
            .unwrap()
            .unwrap()
            .is_held());
        let assignment = store
            .assignment(&unknown.current_assignment_id)
            .unwrap()
            .unwrap();
        assert!(store
            .list_acceptances(&assignment.work_item_id)
            .unwrap()
            .is_empty());
    }
}
