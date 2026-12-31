use super::store_dispatch::{
    execution_effect, insert_effect_tx, read_effect_tx, read_reservation_tx,
};
use super::store_execution::read_claim_tx;
use super::store_work::{read_assignment_tx, read_mandate_tx, read_work_item_tx};
use super::{
    read_meta_u64, to_json, CoordinationError, CoordinationResult, WorkStore, WorkStoreHandle,
};
use crate::coordination::execution::{ClaimExecutionState, ReservationState};
use crate::coordination::model::ProjectEnrollment;
use crate::coordination::outbox::{ExecutionOutboxEffect, ExecutionOutboxKind, OutboxState};
use crate::coordination::owner_input::{
    parse_owner_input_ref, OwnerContinuationMode, OwnerInputReference,
};
use crate::coordination::router::{
    route_trigger, OwnerSnapshot, RouterInput, RouterRoute, RouterSnapshot, ThreadWorkContext,
};
use crate::coordination::source::{
    ActorKind, ConsumeEventCommand, ConsumeEventReceipt, DecisionInput, DecisionKind, Disposition,
    Trust,
};
use crate::coordination::work::{AssignmentState, MandateStatus, WorkItemMode, WorkLifecycle};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct RouterAdmissionCommand {
    pub event: ConsumeEventCommand,
    pub owner_device_id: String,
    pub context: Option<ThreadWorkContext>,
    pub payload_bytes: usize,
    /// 仅本机已guard的明确Owner输入；没有正文。
    pub owner_input: Option<OwnerInputReference>,
}
#[derive(Debug, Clone)]
pub struct RouterAdmissionReceipt {
    pub event: ConsumeEventReceipt,
    pub route: RouterRoute,
    pub continuation: Option<OwnerContinuation>,
    pub resumed: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnerContinuation {
    #[serde(default)]
    pub mode: OwnerContinuationMode,
    pub effect: ExecutionOutboxEffect,
    pub assignment_revision: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredRoute {
    route: RouterRoute,
    baseline: RouterSnapshot,
    #[serde(default)]
    handback_reason: Option<String>,
    #[serde(default)]
    continuation: Option<OwnerContinuation>,
    #[serde(default)]
    resumed: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct StoredRouteRead {
    route: RouterRoute,
    baseline: RouterSnapshot,
    #[serde(default)]
    handback_reason: Option<String>,
    #[serde(default)]
    continuation: Option<serde_json::Value>,
    #[serde(default)]
    resumed: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct LegacyPeerSendEffect {
    effect_id: String,
    kind: String,
    work_item_id: String,
    assignment_id: Option<String>,
    reservation_id: Option<String>,
    owner_device_id: String,
    coordinator_epoch: u64,
    execution_device_id: Option<String>,
    execution_epoch: Option<u64>,
    claim_id: Option<String>,
    claim_revision: Option<u64>,
    mandate_revision: Option<u64>,
    work_revision: u64,
    payload_ref: String,
    dependency_fingerprint: Option<String>,
    state: OutboxState,
    attempt: u32,
    not_before: Option<chrono::DateTime<chrono::Utc>>,
    created_at: chrono::DateTime<chrono::Utc>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct LegacyPeerSendContinuation {
    #[serde(default)]
    mode: OwnerContinuationMode,
    effect: LegacyPeerSendEffect,
    assignment_revision: u64,
}

/// 读侧兼容旧路由回执中的 `peer_send` continuation：校验旧结构完整性后剥离为 `None`（零投递），
/// 不恢复 `ExecutionOutboxKind::PeerSend`；损坏行或未知 kind 仍返回 `StorageCorrupt("router_receipt")`。
fn parse_stored_route(raw: &str) -> CoordinationResult<StoredRoute> {
    let corrupt = || CoordinationError::StorageCorrupt("router_receipt");
    let parsed: StoredRouteRead = serde_json::from_str(raw).map_err(|_| corrupt())?;
    let continuation = match parsed.continuation {
        None => None,
        Some(value)
            if value
                .get("effect")
                .and_then(|effect| effect.get("kind"))
                .and_then(|kind| kind.as_str())
                == Some("peer_send") =>
        {
            let legacy: LegacyPeerSendContinuation =
                serde_json::from_value(value).map_err(|_| corrupt())?;
            if legacy.effect.kind != "peer_send" {
                return Err(corrupt());
            }
            None
        }
        Some(value) => {
            Some(serde_json::from_value::<OwnerContinuation>(value).map_err(|_| corrupt())?)
        }
    };
    Ok(StoredRoute {
        route: parsed.route,
        baseline: parsed.baseline,
        handback_reason: parsed.handback_reason,
        continuation,
        resumed: parsed.resumed,
    })
}

impl WorkStore {
    pub fn route_admission(
        &mut self,
        command: RouterAdmissionCommand,
    ) -> CoordinationResult<RouterAdmissionReceipt> {
        self.route_admission_with_target(command, None)
    }
    pub(crate) fn route_admission_with_target(
        &mut self,
        command: RouterAdmissionCommand,
        target: Option<owner_resume::TrustedResumeTarget>,
    ) -> CoordinationResult<RouterAdmissionReceipt> {
        let previous = self
            .cancellation_histories
            .keys()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let result = self.route_admission_inner(command, target);
        if result.is_err() {
            self.cancellation_histories
                .retain(|id, _| previous.contains(id));
        }
        result
    }
    fn route_admission_inner(
        &mut self,
        mut command: RouterAdmissionCommand,
        target: Option<owner_resume::TrustedResumeTarget>,
    ) -> CoordinationResult<RouterAdmissionReceipt> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        super::ensure_work_write_allowed(&tx)?;
        if command
            .owner_input
            .as_ref()
            .is_some_and(|input| !input.valid())
        {
            return Err(CoordinationError::InvalidWorkEntity("owner_input_invalid"));
        }
        let thread = command
            .event
            .thread_ids
            .first()
            .cloned()
            .ok_or(CoordinationError::InvalidSourceEvent("thread_required"))?;
        let current_policy = super::store_proactivity::current_policy(&tx)?.policy_version;
        let baseline = RouterSnapshot {
            policy_version: current_policy.clone(),
            work_graph_revision: read_meta_u64(&tx, "work_revision")?,
            writer_epoch: read_meta_u64(&tx, "task_scheduling_writer_epoch")?,
        };
        let existing: Option<String> = tx
            .query_row(
                "SELECT work_item_id FROM subscriptions WHERE thread_id = ?1 AND mode = 'owner'",
                params![thread],
                |row| row.get(0),
            )
            .optional()?;
        let human = command.event.actor.kind == ActorKind::User
            && command.event.trust == Trust::AuthenticatedUser;
        let selected = human
            .then(|| command.context.as_ref().map(|value| &value.work_item_id))
            .flatten()
            .or(existing.as_ref());
        let changed_owner = existing
            .as_ref()
            .zip(selected)
            .is_some_and(|(before, after)| before != after);
        let mut context_valid = command.context.is_none();
        let mut owner = None;
        if let Some(id) = selected {
            if let Some(item) = read_work_item_tx(&tx, id)? {
                if let Some(mandate_id) = &item.mandate_id {
                    if let Some(mandate) = read_mandate_tx(&tx, mandate_id)? {
                        context_valid = command.context.as_ref().is_some_and(|context| {
                            context.work_item_id == *id
                                && context.expected_work_revision == item.revision
                                && !context.project_scope.is_empty()
                                && !context.action_scope.is_empty()
                                && item
                                    .project_id
                                    .as_ref()
                                    .is_some_and(|project| context.project_scope.contains(project))
                                && context
                                    .project_scope
                                    .iter()
                                    .all(|project| mandate.project_scope.contains(project))
                                && context
                                    .action_scope
                                    .iter()
                                    .all(|action| mandate.action_scope.contains(action))
                        }) && item.owner_device_id == command.owner_device_id
                            && item.mode == WorkItemMode::Managed
                            && item.coordinator_epoch == baseline.writer_epoch;
                        owner = Some(OwnerSnapshot {
                            work_item_id: item.work_item_id,
                            lifecycle: item.lifecycle,
                            outcome: item.outcome,
                            mandate_active: mandate.status == MandateStatus::Active,
                            policy_version: mandate.policy_version,
                            project_scope: mandate.project_scope,
                            action_scope: mandate.action_scope,
                        });
                    }
                }
            }
        }
        let projects = command
            .context
            .as_ref()
            .map(|value| value.project_scope.clone())
            .unwrap_or_default();
        let actions = command
            .context
            .as_ref()
            .map(|value| value.action_scope.clone())
            .unwrap_or_default();
        let mut enrolled = true;
        for project in &projects {
            enrolled &= super::read_project_with_conn(&tx, project)?
                .is_some_and(|project| project.enrollment == ProjectEnrollment::Enrolled);
        }
        let mut route = route_trigger(&RouterInput {
            source_trigger_id: command.event.source_event_id.clone(),
            thread_id: thread.clone(),
            actor: command.event.actor.kind,
            trust: command.event.trust,
            admitted: true,
            payload_bytes: command.payload_bytes,
            projects_enrolled: enrolled,
            requested_projects: projects,
            requested_actions: actions,
            owner: owner.clone(),
            snapshot: baseline.clone(),
        });
        if human && selected.is_some() && !context_valid {
            route = RouterRoute::Handback("owner_scope_unverified".into());
        }
        let mut append_available = false;
        let mut resume_selection = None;
        let mut resume_observed = None;
        if human && command.owner_input.is_some() {
            if let RouterRoute::Owner(id) = &route {
                let item =
                    read_work_item_tx(&tx, id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
                append_available = owner_append_anchor(&tx, id)?.is_some();
                if !append_available {
                    match owner_resume::resume_candidate(&tx, &item)? {
                        owner_resume::ResumeCandidate::Target(selection) => {
                            let local =
                                owner_resume::selection_is_local(&selection, &item.owner_device_id);
                            let observed = target
                                .as_ref()
                                .and_then(|facts| facts.for_selection(&selection));
                            if !local || observed.is_none() {
                                route =
                                    RouterRoute::Handback("owner_new_execution_required".into());
                            } else {
                                resume_selection = Some(selection);
                                resume_observed = observed;
                            }
                        }
                        owner_resume::ResumeCandidate::Missing => {
                            route = RouterRoute::Handback("owner_new_execution_required".into())
                        }
                        owner_resume::ResumeCandidate::Blocked => {}
                    }
                }
            }
        }
        // 显式本机Continue可为本请求建立Owner；只有Context订阅、无显式选择时不恢复。
        let (kind, reason, refs) = match &route {
            RouterRoute::Owner(id) => (DecisionKind::Attach, "thread_owner", vec![id.clone()]),
            RouterRoute::Handback(_) => (DecisionKind::Unavailable, "owner_handback", vec![]),
            RouterRoute::Filtered(_) => (DecisionKind::Ignore, "router_filtered", vec![]),
            RouterRoute::Eval(_) => (DecisionKind::Accept, "router_eval", vec![]),
        };
        command.event.decision = DecisionInput {
            kind,
            reason_code: reason.into(),
            policy_version: current_policy,
            work_refs: refs,
        };
        command.event.disposition = Disposition::Evaluated;
        let event = Self::consume_event_tx(&tx, command.event)?;
        if event.duplicate {
            let raw: Option<String> = tx
                .query_row(
                    "SELECT decision_json FROM router_receipts WHERE trigger_id = ?1",
                    params![event.trigger.trigger_id],
                    |row| row.get(0),
                )
                .optional()?;
            let stored = raw.map(|raw| parse_stored_route(&raw)).transpose()?;
            return Ok(RouterAdmissionReceipt {
                event,
                route: stored
                    .as_ref()
                    .map(|value| value.route.clone())
                    .unwrap_or_else(|| RouterRoute::Filtered("legacy_admission".into())),
                continuation: stored.as_ref().and_then(|value| value.continuation.clone()),
                resumed: stored.is_some_and(|value| value.resumed),
            });
        }
        let mut resumed = false;
        let mut continuation = None;
        if human {
            if let RouterRoute::Owner(id) = &route {
                if append_available {
                    if owner
                        .as_ref()
                        .is_some_and(|owner| owner.lifecycle == WorkLifecycle::Ended)
                    {
                        let changed = tx.execute("UPDATE work_items SET lifecycle='open',outcome=NULL,waiting_on='worker',attention=NULL,current_acceptance_id=NULL,revision=revision+1,updated_at=?1 WHERE work_item_id=?2 AND revision=?3 AND lifecycle='ended' AND outcome IN ('completed','dropped')", params![super::format_timestamp(chrono::Utc::now()),id,super::sqlite_i64(command.context.as_ref().expect("verified context").expected_work_revision,"work_revision")?])?;
                        if changed != 1 {
                            return Err(CoordinationError::WorkRevisionConflict);
                        }
                        super::bump_work_revision(&tx)?;
                        resumed = true;
                    }
                    continuation = enqueue_owner_input(
                        &tx,
                        &event.trigger.trigger_id,
                        id,
                        command.owner_input.as_ref().expect("verified input"),
                    )?;
                    if continuation.is_none() {
                        return Err(CoordinationError::WorkRevisionConflict);
                    }
                } else if let Some(selection) = resume_selection {
                    let item =
                        read_work_item_tx(&tx, id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
                    continuation = Some(owner_resume::resume_dispatch(
                        &tx,
                        &item,
                        &selection,
                        resume_observed,
                        &event.trigger.trigger_id,
                        command.owner_input.as_ref().expect("verified input"),
                        &mut self.cancellation_histories,
                    )?);
                    resumed = item.lifecycle == WorkLifecycle::Ended;
                }
                if changed_owner {
                    tx.execute("UPDATE subscriptions SET mode='context' WHERE thread_id=?1 AND mode='owner'", params![thread])?;
                }
                tx.execute("INSERT INTO subscriptions(work_item_id,thread_id,mode,created_at) VALUES(?1,?2,'owner',?3) ON CONFLICT(work_item_id,thread_id) DO UPDATE SET mode='owner'", params![id, thread, event.trigger.observed_at.to_rfc3339()])?;
            }
        }
        tx.execute(
            "INSERT INTO router_receipts(trigger_id,decision_json) VALUES(?1,?2)",
            params![
                event.trigger.trigger_id,
                to_json(&StoredRoute {
                    route: route.clone(),
                    baseline,
                    handback_reason: changed_owner
                        .then(|| "owner_changed_by_explicit_user_reference".into()),
                    continuation: continuation.clone(),
                    resumed,
                })?
            ],
        )?;
        tx.commit()?;
        Ok(RouterAdmissionReceipt {
            event,
            route,
            continuation,
            resumed,
        })
    }
}

fn owner_append_anchor(
    conn: &rusqlite::Connection,
    work_id: &str,
) -> CoordinationResult<
    Option<(
        crate::coordination::work::Assignment,
        crate::coordination::execution::ExecutionClaim,
        crate::coordination::execution::ExecutionReservation,
    )>,
> {
    let item = read_work_item_tx(conn, work_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
    let mut statement = conn.prepare(
        "SELECT assignment_id FROM assignments WHERE work_item_id=?1 AND state!='ended'",
    )?;
    let ids = statement
        .query_map(params![work_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if ids.len() != 1 {
        return Ok(None);
    }
    let assignment =
        read_assignment_tx(conn, &ids[0])?.ok_or(CoordinationError::UnknownWorkEntity)?;
    if assignment.state != AssignmentState::Running {
        return Ok(None);
    }
    let Some(claim_id) = &assignment.claim_id else {
        return Ok(None);
    };
    let Some(claim) = read_claim_tx(conn, claim_id)? else {
        return Ok(None);
    };
    if !claim.is_held()
        || !claim.confirmed
        || claim.execution_state != ClaimExecutionState::Running
        || claim.agent_instance != assignment.agent_instance
        || claim.current_assignment_id != assignment.assignment_id
        || claim.coordinator_device_id != item.owner_device_id
        || claim.coordinator_epoch != item.coordinator_epoch
    {
        return Ok(None);
    }
    let Some(reservation_id) = &claim.reservation_id else {
        return Ok(None);
    };
    let Some(reservation) = read_reservation_tx(conn, reservation_id)? else {
        return Ok(None);
    };
    if reservation.state != ReservationState::Accepted
        || reservation.claim_id.as_ref() != Some(claim_id)
        || reservation.claim_revision != Some(claim.revision)
        || reservation.execution_epoch != Some(claim.execution_epoch)
        || reservation.assignment_id != assignment.assignment_id
        || reservation.agent_instance != claim.agent_instance
    {
        return Ok(None);
    }
    // 配置Claim不是任务执行上下文；只有曾正式投递正文的原任务可以追加。
    let task_delivery: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM execution_outbox_effects WHERE claim_id=?1 AND assignment_id=?2 AND kind='terminal_write' AND state IN ('done','executing'))",
        params![claim_id, assignment.assignment_id], |row| row.get(0))?;
    if !task_delivery {
        return Ok(None);
    }
    Ok(Some((assignment, claim, reservation)))
}

/// 同一已知执行追加输入，保留占用/epoch，不把输入就绪当完成证明。
fn enqueue_owner_input(
    tx: &rusqlite::Transaction<'_>,
    trigger_id: &str,
    work_id: &str,
    input: &OwnerInputReference,
) -> CoordinationResult<Option<OwnerContinuation>> {
    let item = read_work_item_tx(tx, work_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
    let Some((assignment, claim, reservation)) = owner_append_anchor(tx, work_id)? else {
        return Ok(None);
    };
    let claim_id = &claim.claim_id;
    let queued: i64 = tx.query_row("SELECT COUNT(*) FROM execution_outbox_effects WHERE claim_id=?1 AND state IN ('pending','executing','ambiguous')", params![claim_id], |row| row.get(0))?;
    if queued >= 16 {
        return Err(CoordinationError::InvalidWorkEntity(
            "owner_input_queue_full",
        ));
    }
    let mandate = read_mandate_tx(
        tx,
        item.mandate_id
            .as_deref()
            .ok_or(CoordinationError::UnknownWorkEntity)?,
    )?
    .ok_or(CoordinationError::UnknownWorkEntity)?;
    super::store_lifecycle::validate_dispatch(tx, &item, &mandate, &assignment.agent_instance)?;
    let mut effect = execution_effect(
        format!("eff_owner_{trigger_id}"),
        ExecutionOutboxKind::TerminalWrite,
        &item,
        &assignment,
        &reservation,
        &mandate,
        Some(&claim),
        input.payload_ref(),
        OutboxState::Pending,
        0,
    );
    effect.created_at = super::canonical_store_timestamp(chrono::Utc::now());
    insert_effect_tx(tx, &effect)?;
    let effect =
        read_effect_tx(tx, &effect.effect_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
    Ok(Some(OwnerContinuation {
        mode: OwnerContinuationMode::AppendExisting,
        effect,
        assignment_revision: assignment.revision,
    }))
}

pub(super) fn signed_owner_continuation(
    conn: &rusqlite::Connection,
    effect_id: &str,
) -> CoordinationResult<OwnerContinuation> {
    let denied = || CoordinationError::InvalidWorkEntity("gate_payload");
    let trigger_id = effect_id.strip_prefix("eff_owner_").ok_or_else(denied)?;
    let raw: String = conn
        .query_row(
            "SELECT decision_json FROM router_receipts WHERE trigger_id=?1",
            params![trigger_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(denied)?;
    let receipt: StoredRoute = parse_stored_route(&raw).map_err(|_| denied())?;
    let signed = receipt.continuation.ok_or_else(denied)?;
    if signed.effect.effect_id != effect_id
        || receipt.route != RouterRoute::Owner(signed.effect.work_item_id.clone())
    {
        return Err(denied());
    }
    Ok(signed)
}

/// 只有原Owner admission签出的完整Effect身份允许取内存输入；普通payload规则不变。
pub(super) fn validate_owner_input_effect(
    conn: &rusqlite::Connection,
    effect: &ExecutionOutboxEffect,
    assignment: &crate::coordination::work::Assignment,
) -> CoordinationResult<()> {
    let denied = || CoordinationError::InvalidWorkEntity("gate_payload");
    let signed = signed_owner_continuation(conn, &effect.effect_id)?;
    let mut original = effect.clone();
    original.state = OutboxState::Pending;
    original.attempt = 0;
    original.not_before = None;
    if original != signed.effect
        || signed.assignment_revision != assignment.revision
        || parse_owner_input_ref(&effect.payload_ref).map(|(mode, _)| mode) != Some(signed.mode)
        || assignment.state
            != match signed.mode {
                OwnerContinuationMode::AppendExisting => AssignmentState::Running,
                OwnerContinuationMode::ResumeNewExecution => AssignmentState::Pending,
            }
        || effect.kind != ExecutionOutboxKind::TerminalWrite
        || assignment.agent_instance.device_id != effect.owner_device_id
        || effect.execution_device_id.as_deref()
            != Some(assignment.agent_instance.device_id.as_str())
    {
        return Err(denied());
    }
    let item = read_work_item_tx(conn, &effect.work_item_id)?.ok_or_else(denied)?;
    let mandate = read_mandate_tx(conn, item.mandate_id.as_deref().ok_or_else(denied)?)?
        .ok_or_else(denied)?;
    if item.mode != WorkItemMode::Managed
        || item.lifecycle != WorkLifecycle::Open
        || item.owner_device_id != effect.owner_device_id
        || item.revision != effect.work_revision
        || item.coordinator_epoch != effect.coordinator_epoch
        || item.coordinator_epoch != read_meta_u64(conn, "task_scheduling_writer_epoch")?
        || mandate.revision != effect.mandate_revision.unwrap_or(0)
        || !mandate.status.is_active()
        || mandate.policy_version != super::store_proactivity::current_policy(conn)?.policy_version
    {
        return Err(denied());
    }
    super::store_lifecycle::validate_dispatch(conn, &item, &mandate, &assignment.agent_instance)?;
    ensure_owner_fifo_head(conn, effect)?;
    Ok(())
}

pub(super) fn ensure_owner_fifo_head(
    conn: &rusqlite::Connection,
    effect: &ExecutionOutboxEffect,
) -> CoordinationResult<()> {
    let earlier: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM execution_outbox_effects WHERE claim_id=?1 AND state IN ('pending','executing','ambiguous') AND rowid < (SELECT rowid FROM execution_outbox_effects WHERE effect_id=?2))", params![effect.claim_id, effect.effect_id], |row| row.get(0))?;
    if earlier {
        return Err(CoordinationError::InvalidWorkEntity("owner_input_waiting"));
    }
    Ok(())
}

impl WorkStore {
    /// 仅真实写入器确认零OS尝试后使用；不接受普通Effect或ambiguous。
    pub fn defer_owner_input(
        &mut self,
        expected: &ExecutionOutboxEffect,
    ) -> CoordinationResult<ExecutionOutboxEffect> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        super::ensure_work_write_allowed(&tx)?;
        let current = read_effect_tx(&tx, &expected.effect_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if current != *expected
            || current.state != OutboxState::Executing
            || current.kind != ExecutionOutboxKind::TerminalWrite
            || current.execution_device_id.as_deref() != Some(current.owner_device_id.as_str())
            || !current
                .payload_ref
                .starts_with(crate::coordination::owner_input::OWNER_INPUT_PREFIX)
        {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let assignment = read_assignment_tx(
            &tx,
            current
                .assignment_id
                .as_deref()
                .ok_or(CoordinationError::UnknownWorkEntity)?,
        )?
        .ok_or(CoordinationError::UnknownWorkEntity)?;
        validate_owner_input_effect(&tx, &current, &assignment)?;
        tx.execute(
            "UPDATE execution_outbox_effects SET state='pending' WHERE effect_id=?1",
            params![current.effect_id],
        )?;
        let stored =
            read_effect_tx(&tx, &current.effect_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        tx.commit()?;
        Ok(stored)
    }
}

impl WorkStoreHandle {
    pub async fn defer_owner_input(
        &self,
        expected: ExecutionOutboxEffect,
    ) -> CoordinationResult<ExecutionOutboxEffect> {
        self.access(move |store| store.defer_owner_input(&expected))
            .await
    }

    pub async fn route_admission(
        &self,
        command: RouterAdmissionCommand,
    ) -> CoordinationResult<RouterAdmissionReceipt> {
        self.access(move |store| store.route_admission(command))
            .await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::store_dispatch::tests::{accept, command, store};
    use super::*;
    use crate::coordination::source::{Actor, ActorKind};
    use crate::coordination::work::{ActionScope, Subscription, SubscriptionMode, WorkOutcome};

    pub(crate) fn request(store: &WorkStore) -> RouterAdmissionCommand {
        let item = store.work_item("wi_1").unwrap().unwrap();
        RouterAdmissionCommand {
            event: ConsumeEventCommand {
                source_id: "desktop-chat:th_1".into(),
                source_event_id: "message-1".into(),
                cursor_sequence: None,
                thread_ids: vec!["th_1".into()],
                actor: Actor {
                    kind: ActorKind::User,
                    id: None,
                },
                trust: Trust::AuthenticatedUser,
                payload_ref: "conversation:th_1/message-1".into(),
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
            context: Some(ThreadWorkContext {
                work_item_id: "wi_1".into(),
                expected_work_revision: item.revision,
                project_scope: vec!["prj_1".into()],
                action_scope: vec![ActionScope::Dispatch],
            }),
            payload_bytes: 20,
            owner_input: Some(OwnerInputReference {
                id: "oci_11111111111111111111111111111111".into(),
                hash: "a".repeat(64),
            }),
        }
    }

    pub(crate) fn owner(store: &mut WorkStore, mode: SubscriptionMode) {
        store
            .insert_subscription(&Subscription {
                work_item_id: "wi_1".into(),
                thread_id: "th_1".into(),
                mode,
                created_at: chrono::Utc::now(),
            })
            .unwrap();
    }

    #[test]
    fn owner_running_request_creates_one_effect_on_original_claim_and_assignment() {
        use crate::coordination::outbox::{
            ExecutionGateCheckpoint, ExecutionGateFacts, OutboxState,
        };
        let (_dir, mut store) = store();
        let item = accept(&mut store);
        let dispatched = store.dispatch(&command(&item, false)).unwrap();
        let initial = store.claim_execution_effect("eff_dispatch").unwrap();
        let claim = dispatched.claim.unwrap();
        let claim = store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .unwrap();
        store
            .finish_execution_effect("eff_dispatch", initial.attempt, OutboxState::Done)
            .unwrap();
        owner(&mut store, SubscriptionMode::Owner);
        let request = request(&store);
        let before = store.work_item("wi_1").unwrap().unwrap();
        let assignments = store.list_assignments("wi_1").unwrap();
        let receipt = store.route_admission(request.clone()).unwrap();
        assert_eq!(receipt.route, RouterRoute::Owner("wi_1".into()));
        let effects = store.list_execution_effects(None).unwrap();
        assert_eq!(
            effects.len(),
            3,
            "Owner follow-up must produce an actual execution effect"
        );
        let effect = effects
            .iter()
            .find(|effect| effect.effect_id != "eff_dispatch" && effect.effect_id != "eff_reserve")
            .unwrap();
        assert_eq!(effect.claim_id.as_deref(), Some(claim.claim_id.as_str()));
        assert_eq!(effect.assignment_id.as_deref(), Some("as_1"));
        assert_eq!(effect.execution_epoch, Some(claim.execution_epoch));
        assert_eq!(effect.claim_revision, Some(claim.revision));
        assert_eq!(
            store.execution_claim(&claim.claim_id).unwrap().unwrap(),
            claim
        );
        assert_eq!(store.list_assignments("wi_1").unwrap(), assignments);
        assert_eq!(store.work_item("wi_1").unwrap().unwrap(), before);
        let effect = store.claim_execution_effect(&effect.effect_id).unwrap();
        store
            .check_execution_gate(
                &effect.effect_id,
                ExecutionGateCheckpoint::BodyWrite,
                &ExecutionGateFacts {
                    coding_enabled: true,
                    tab_grant_valid: true,
                    capabilities_valid: true,
                    target_alive: true,
                    target_generation: Some("1:1".into()),
                },
            )
            .unwrap();
        let replay = store.route_admission(request).unwrap();
        assert!(replay.event.duplicate);
        assert_eq!(store.list_execution_effects(None).unwrap().len(), 3);
    }

    pub(crate) fn running_owner() -> (
        tempfile::TempDir,
        WorkStore,
        crate::coordination::execution::ExecutionClaim,
    ) {
        let (directory, mut store) = store();
        let item = accept(&mut store);
        let dispatched = store.dispatch(&command(&item, false)).unwrap();
        let initial = store.claim_execution_effect("eff_dispatch").unwrap();
        let claim = dispatched.claim.unwrap();
        let claim = store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .unwrap();
        store
            .finish_execution_effect("eff_dispatch", initial.attempt, OutboxState::Done)
            .unwrap();
        owner(&mut store, SubscriptionMode::Owner);
        (directory, store, claim)
    }

    #[test]
    fn owner_cannot_turn_runtime_configuration_claim_into_task_input() {
        let (_directory, mut store, claim) = running_owner();
        store.conn.execute("UPDATE execution_outbox_effects SET kind='runtime_config' WHERE effect_id='eff_dispatch'", []).unwrap();
        let receipt = store.route_admission(request(&store)).unwrap();
        assert!(receipt.continuation.is_none());
        assert_eq!(
            store.execution_claim(&claim.claim_id).unwrap().unwrap(),
            claim
        );
        assert_eq!(store.list_execution_effects(None).unwrap().len(), 2);
    }

    #[test]
    fn owner_running_input_phase_requires_exact_signed_effect_and_rejects_unknown() {
        use crate::coordination::input_phase::OwnedInputPhaseLease;
        let (_directory, mut store, claim) = running_owner();
        let pending = store
            .route_admission(request(&store))
            .unwrap()
            .continuation
            .unwrap()
            .effect;
        let effect = store.claim_execution_effect(&pending.effect_id).unwrap();
        let domain = crate::pty::pane_writer::PaneWriteDomain::new();
        let _guard = domain.acquire().unwrap();
        let lease = |effect_id: String| {
            OwnedInputPhaseLease::new(
                effect_id,
                claim.claim_id.clone(),
                claim.revision,
                claim.agent_instance.clone(),
                ExecutionOutboxKind::TerminalWrite,
                &domain,
                (0, 0),
                |_, _, _| true,
            )
        };
        let current = lease(effect.effect_id.clone());
        assert!(store.register_owned_input_phase(current.marker()).is_ok());
        let unrelated = lease("eff_dispatch".into());
        assert!(store
            .register_owned_input_phase(unrelated.marker())
            .is_err());
        store
            .conn
            .execute("UPDATE execution_claims SET execution_state='unknown'", [])
            .unwrap();
        assert!(store.register_owned_input_phase(current.marker()).is_err());
    }

    #[test]
    fn owner_fifo_defers_only_unwritten_head_and_ambiguous_head_never_replays() {
        for ambiguous in [false, true] {
            let (_directory, mut store, claim) = running_owner();
            let first = store
                .route_admission(request(&store))
                .unwrap()
                .continuation
                .unwrap()
                .effect;
            let mut next = request(&store);
            next.event.source_event_id = "message-2".into();
            next.event.payload_ref = "conversation:th_1/message-2".into();
            next.owner_input.as_mut().unwrap().id = "oci_22222222222222222222222222222222".into();
            let second = store
                .route_admission(next)
                .unwrap()
                .continuation
                .unwrap()
                .effect;
            assert!(store.claim_execution_effect(&second.effect_id).is_err());
            let executing = store.claim_execution_effect(&first.effect_id).unwrap();
            assert!(store.claim_execution_effect(&second.effect_id).is_err());
            assert_eq!(
                store.defer_owner_input(&executing).unwrap().state,
                OutboxState::Pending
            );
            assert!(store.claim_execution_effect(&second.effect_id).is_err());
            let executing = store.claim_execution_effect(&first.effect_id).unwrap();
            assert_eq!(executing.attempt, 2);
            store
                .finish_execution_effect(
                    &first.effect_id,
                    executing.attempt,
                    if ambiguous {
                        OutboxState::Ambiguous
                    } else {
                        OutboxState::Done
                    },
                )
                .unwrap();
            assert!(store.defer_owner_input(&executing).is_err());
            assert!(store.claim_execution_effect(&first.effect_id).is_err());
            assert_eq!(
                store.claim_execution_effect(&second.effect_id).is_err(),
                ambiguous
            );
            assert_eq!(
                store.execution_claim(&claim.claim_id).unwrap().unwrap(),
                claim
            );
        }
    }

    #[test]
    fn owner_final_gate_rechecks_original_scope_policy_assignment_claim_and_payload() {
        use crate::coordination::outbox::{ExecutionGateCheckpoint, ExecutionGateFacts};
        for drift in [
            "policy",
            "work_revision",
            "claim_revision",
            "claim_unknown",
            "assignment_revision",
            "assignment_ended",
            "scope",
            "mandate",
            "generation",
            "payload",
        ] {
            let (_directory, mut store, claim) = running_owner();
            let pending = store
                .route_admission(request(&store))
                .unwrap()
                .continuation
                .unwrap()
                .effect;
            let effect = store.claim_execution_effect(&pending.effect_id).unwrap();
            let mut facts = ExecutionGateFacts {
                coding_enabled: true,
                tab_grant_valid: true,
                capabilities_valid: true,
                target_alive: true,
                target_generation: Some("1:1".into()),
            };
            match drift {
                "policy" => {
                    store
                        .conn
                        .execute("UPDATE mandates SET policy_version='changed'", [])
                        .unwrap();
                }
                "work_revision" => {
                    store
                        .conn
                        .execute("UPDATE work_items SET revision=revision+1", [])
                        .unwrap();
                }
                "claim_revision" => {
                    store
                        .conn
                        .execute("UPDATE execution_claims SET revision=revision+1", [])
                        .unwrap();
                }
                "claim_unknown" => {
                    store
                        .conn
                        .execute("UPDATE execution_claims SET execution_state='unknown'", [])
                        .unwrap();
                }
                "assignment_revision" => {
                    store
                        .conn
                        .execute("UPDATE assignments SET revision=revision+1", [])
                        .unwrap();
                }
                "assignment_ended" => {
                    store
                        .conn
                        .execute("UPDATE assignments SET state='ended'", [])
                        .unwrap();
                }
                "scope" => {
                    store
                        .conn
                        .execute(
                            "UPDATE work_items SET declared_write_scope_json='[\"other\"]'",
                            [],
                        )
                        .unwrap();
                }
                "mandate" => {
                    store
                        .conn
                        .execute("UPDATE mandates SET status='revoked'", [])
                        .unwrap();
                }
                "generation" => facts.target_generation = Some("2:1".into()),
                "payload" => {
                    store.conn.execute("UPDATE execution_outbox_effects SET payload_ref='owner_input:oci_other:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' WHERE effect_id=?1", params![effect.effect_id]).unwrap();
                }
                _ => unreachable!(),
            }
            assert!(
                store
                    .check_execution_gate(
                        &effect.effect_id,
                        ExecutionGateCheckpoint::BodyWrite,
                        &facts
                    )
                    .is_err(),
                "{drift}"
            );
            assert_eq!(
                store
                    .execution_claim(&claim.claim_id)
                    .unwrap()
                    .unwrap()
                    .occupancy,
                crate::coordination::execution::ClaimOccupancy::Held
            );
        }
    }

    #[test]
    fn owner_queue_overflow_rolls_back_source_admission_and_plain_chat_never_enqueues() {
        let (_directory, mut store, _claim) = running_owner();
        let mut plain = request(&store);
        plain.context = None;
        plain.owner_input = None;
        assert!(store.route_admission(plain).unwrap().continuation.is_none());
        for index in 0..16 {
            let mut next = request(&store);
            next.event.source_event_id = format!("message-{index}");
            // message-1 was consumed as plain chat; distinguish this source for the queue.
            next.event.source_id = "desktop-chat:queue".into();
            next.event.payload_ref = format!("conversation:queue/message-{index}");
            assert!(store.route_admission(next).unwrap().continuation.is_some());
        }
        let mut overflow = request(&store);
        overflow.event.source_event_id = "overflow".into();
        assert!(store.route_admission(overflow.clone()).is_err());
        let event_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM triggers WHERE source_event_id='overflow'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(event_count, 0);
        assert_eq!(store.list_execution_effects(None).unwrap().len(), 18);
    }

    #[test]
    fn owner_completed_and_dropped_unknown_execution_keeps_work_and_acceptance_until_real_resume() {
        for (outcome, subscription) in [
            ("completed", SubscriptionMode::Owner),
            ("dropped", SubscriptionMode::Owner),
            ("completed", SubscriptionMode::Context),
            ("dropped", SubscriptionMode::Context),
        ] {
            let (_dir, mut store) = store();
            let item = accept(&mut store);
            let dispatched = store.dispatch(&command(&item, false)).unwrap();
            owner(&mut store, subscription);
            store
                .conn
                .execute("UPDATE execution_claims SET execution_state='unknown'", [])
                .unwrap();
            store.conn.execute("UPDATE work_items SET lifecycle='ended',outcome=?1,waiting_on='none',revision=revision+1 WHERE work_item_id='wi_1'", params![outcome]).unwrap();
            let acceptance = store
                .insert_acceptance(&crate::coordination::work::AcceptanceRecord {
                    acceptance_id: "acc_original".into(),
                    work_item_id: "wi_1".into(),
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
                })
                .unwrap();
            store.conn.execute("UPDATE work_items SET current_acceptance_id='acc_original' WHERE work_item_id='wi_1'", []).unwrap();
            let request = request(&store);
            let before = store.work_item("wi_1").unwrap().unwrap();
            let claim = store
                .execution_claim(&dispatched.claim.unwrap().claim_id)
                .unwrap()
                .unwrap();
            let assignments = store.list_assignments("wi_1").unwrap();
            let effects = store.list_execution_effects(None).unwrap();
            let first = store.route_admission(request.clone()).unwrap();
            assert_eq!(first.route, RouterRoute::Owner("wi_1".into()));
            let after = store.work_item("wi_1").unwrap().unwrap();
            assert_eq!(after, before);
            assert!(!first.resumed);
            assert!(first.continuation.is_none());
            assert_eq!(
                store.acceptance("acc_original").unwrap().unwrap(),
                acceptance
            );
            assert_eq!(
                store.execution_claim(&claim.claim_id).unwrap().unwrap(),
                claim
            );
            assert_eq!(store.list_assignments("wi_1").unwrap(), assignments);
            assert_eq!(store.list_execution_effects(None).unwrap(), effects);
            let duplicate = store.route_admission(request).unwrap();
            assert!(duplicate.event.duplicate);
            assert_eq!(duplicate.route, first.route);
            assert_eq!(store.work_item("wi_1").unwrap().unwrap(), after);
        }
    }

    #[test]
    fn owner_resume_rejects_stopped_context_nonhuman_scope_policy_and_epoch_drift() {
        for denial in [
            "stopped",
            "context",
            "bot",
            "untrusted",
            "scope",
            "policy",
            "epoch",
            "revision",
            "withdrawn",
            "unenrolled",
            "device",
        ] {
            let (_dir, mut store) = store();
            accept(&mut store);
            owner(
                &mut store,
                if denial == "context" {
                    SubscriptionMode::Context
                } else {
                    SubscriptionMode::Owner
                },
            );
            store.conn.execute("UPDATE work_items SET lifecycle='ended',outcome='dropped',revision=revision+1 WHERE work_item_id='wi_1'", []).unwrap();
            let mut request = request(&store);
            match denial {
                "context" => request.context = None,
                "stopped" => {
                    store
                        .conn
                        .execute(
                            "UPDATE work_items SET outcome='stopped' WHERE work_item_id='wi_1'",
                            [],
                        )
                        .unwrap();
                }
                "bot" => request.event.actor.kind = ActorKind::Bot,
                "untrusted" => request.event.trust = Trust::Untrusted,
                "scope" => {
                    request.context.as_mut().unwrap().project_scope = vec!["prj_other".into()]
                }
                "policy" => {
                    store
                        .conn
                        .execute("UPDATE mandates SET policy_version='changed'", [])
                        .unwrap();
                }
                "epoch" => {
                    store
                        .conn
                        .execute("UPDATE work_items SET coordinator_epoch=0", [])
                        .unwrap();
                }
                "revision" => request.context.as_mut().unwrap().expected_work_revision = 0,
                "withdrawn" => {
                    store
                        .conn
                        .execute("UPDATE mandates SET status='withdrawn'", [])
                        .unwrap();
                }
                "unenrolled" => {
                    store
                        .conn
                        .execute("UPDATE projects SET enrollment='\"metadata_only\"'", [])
                        .unwrap();
                }
                "device" => request.owner_device_id = "device-other".into(),
                _ => {}
            }
            let before = store.work_item("wi_1").unwrap().unwrap();
            let admitted = store.route_admission(request).unwrap();
            assert!(!matches!(admitted.route, RouterRoute::Owner(_)), "{denial}");
            assert_eq!(
                store.work_item("wi_1").unwrap().unwrap(),
                before,
                "{denial}"
            );
            assert!(store.list_execution_effects(None).unwrap().is_empty());
            if denial == "stopped" {
                assert_eq!(before.outcome, Some(WorkOutcome::Stopped));
            }
        }
    }

    #[test]
    fn duplicate_route_admission_strips_legacy_peer_send_continuation_and_rejects_corrupt_rows() {
        // 1. 覆盖三种合法历史 peer_send 形态：append_existing / resume_new_execution / 缺省 mode。
        for mode_case in ["append_existing", "resume_new_execution", "omitted"] {
            let (_dir, mut store, _claim) = running_owner();
            let mut req = request(&store);
            req.event.source_event_id = format!("legacy-peer-send-{mode_case}");
            req.event.payload_ref = format!("conversation:th_1/legacy-peer-send-{mode_case}");

            // 先经真实 route_admission 生成真实 trigger 与 router_receipts 基准行。
            let first = store.route_admission(req.clone()).unwrap();
            let trigger_id = first.event.trigger.trigger_id.clone();
            let owner_effect_id = first
                .continuation
                .as_ref()
                .unwrap()
                .effect
                .effect_id
                .clone();

            // 将刚生成的 router_receipts 改写为真实历史 peer_send decision_json，并移除测试期插入的新 effect。
            let raw: String = store
                .conn
                .query_row(
                    "SELECT decision_json FROM router_receipts WHERE trigger_id = ?1",
                    params![trigger_id],
                    |row| row.get(0),
                )
                .unwrap();
            let mut doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let cont = doc
                .get_mut("continuation")
                .and_then(|v| v.as_object_mut())
                .unwrap();
            match mode_case {
                "append_existing" => {
                    cont.insert("mode".into(), serde_json::json!("append_existing"));
                }
                "resume_new_execution" => {
                    cont.insert("mode".into(), serde_json::json!("resume_new_execution"));
                }
                "omitted" => {
                    cont.remove("mode");
                }
                _ => unreachable!(),
            }
            let eff = cont
                .get_mut("effect")
                .and_then(|v| v.as_object_mut())
                .unwrap();
            eff.insert("kind".into(), serde_json::json!("peer_send"));
            eff.insert("execution_device_id".into(), serde_json::json!("device-b"));

            store
                .conn
                .execute(
                    "UPDATE router_receipts SET decision_json = ?1 WHERE trigger_id = ?2",
                    params![serde_json::to_string(&doc).unwrap(), trigger_id],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "DELETE FROM execution_outbox_effects WHERE effect_id = ?1",
                    params![owner_effect_id],
                )
                .unwrap();

            let effects_before = store.list_execution_effects(None).unwrap();
            let replay = store.route_admission(req).unwrap();
            assert!(replay.event.duplicate, "{mode_case}");
            assert_eq!(
                replay.route,
                RouterRoute::Owner("wi_1".into()),
                "{mode_case}"
            );
            assert!(
                replay.continuation.is_none(),
                "legacy peer_send continuation must be stripped to None for {mode_case}"
            );
            assert_eq!(
                store.list_execution_effects(None).unwrap(),
                effects_before,
                "duplicate replay must insert zero new outbox effects for {mode_case}"
            );
            // signed_owner_continuation 必须对历史 peer_send 拒绝投递（零投递）。
            assert!(
                matches!(
                    signed_owner_continuation(&store.conn, &owner_effect_id),
                    Err(CoordinationError::InvalidWorkEntity("gate_payload"))
                ),
                "signed_owner_continuation must refuse legacy peer_send for {mode_case}"
            );
        }

        // 2. 负例基线：未知 kind 或损坏的 peer_send effect JSON 必须仍报 StorageCorrupt("router_receipt")。
        for corrupt_case in ["invalid_kind", "missing_created_at", "invalid_mode"] {
            let (_dir, mut store, _claim) = running_owner();
            let mut req = request(&store);
            req.event.source_event_id = format!("corrupt-receipt-{corrupt_case}");
            req.event.payload_ref = format!("conversation:th_1/corrupt-receipt-{corrupt_case}");
            let first = store.route_admission(req.clone()).unwrap();
            let trigger_id = first.event.trigger.trigger_id.clone();
            let raw: String = store
                .conn
                .query_row(
                    "SELECT decision_json FROM router_receipts WHERE trigger_id = ?1",
                    params![trigger_id],
                    |row| row.get(0),
                )
                .unwrap();
            let mut doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let cont = doc
                .get_mut("continuation")
                .and_then(|v| v.as_object_mut())
                .unwrap();
            let eff = cont
                .get_mut("effect")
                .and_then(|v| v.as_object_mut())
                .unwrap();
            match corrupt_case {
                "invalid_kind" => {
                    eff.insert("kind".into(), serde_json::json!("invalid_kind"));
                }
                "missing_created_at" => {
                    eff.insert("kind".into(), serde_json::json!("peer_send"));
                    eff.remove("created_at");
                }
                "invalid_mode" => {
                    eff.insert("kind".into(), serde_json::json!("peer_send"));
                    cont.insert("mode".into(), serde_json::json!("bogus_mode"));
                }
                _ => unreachable!(),
            }
            store
                .conn
                .execute(
                    "UPDATE router_receipts SET decision_json = ?1 WHERE trigger_id = ?2",
                    params![serde_json::to_string(&doc).unwrap(), trigger_id],
                )
                .unwrap();

            let err = store.route_admission(req).unwrap_err();
            assert!(
                matches!(err, CoordinationError::StorageCorrupt("router_receipt")),
                "{corrupt_case}: expected StorageCorrupt(\"router_receipt\"), got {err:?}"
            );
        }
    }
}

#[cfg(test)]
#[path = "store_owner_resume_tests.rs"]
mod owner_resume_tests;

#[path = "store_owner_resume.rs"]
pub(crate) mod owner_resume;
