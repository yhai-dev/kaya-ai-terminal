// 执行设备的统一占用入口(阶段三 Task 2;spec §5)。
// watcher 只提供目标事实；实例互斥、资源冲突与耐久重放仍由 WorkStore
// 的单个 BEGIN IMMEDIATE 事务裁决。

use chrono::Utc;
use uuid::Uuid;

use crate::agents::state_registry::{entry_snapshot, AgentRunState, AgentStateRegistry};
use crate::coordination::execution::{
    ClaimExecutionState, ClaimOccupancy, ExecutionClaim, ExecutionReceiptOutcome, ExecutionRequest,
    ExecutionResponse, ReleaseExecutionRequest, ReleaseReason, ResourceScope,
};
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::work::Evidence;
use crate::coordination::work_store::store_execution::{ReservationTarget, ReserveOutcome};
use crate::coordination::work_store::{CoordinationError, CoordinationResult, WorkStoreHandle};

#[derive(Clone)]
pub struct ExecutionRegistry {
    device_id: String,
    store: WorkStoreHandle,
}

impl ExecutionRegistry {
    async fn request_was_seen(&self, request: &ExecutionRequest) -> CoordinationResult<bool> {
        let owner = request.owner_device_id.clone();
        let reservation = request.reservation_id.clone();
        self.store
            .access(move |store| {
                store
                    .execution_request(&owner, &reservation)
                    .map(|value| value.is_some())
            })
            .await
    }
    pub(crate) fn store_handle(&self) -> &WorkStoreHandle {
        &self.store
    }
    pub(crate) fn device_id(&self) -> &str {
        &self.device_id
    }
    pub(crate) fn new(device_id: String, store: WorkStoreHandle) -> Self {
        Self { device_id, store }
    }

    pub fn reservation_target(
        &self,
        registry: &AgentStateRegistry,
        instance: &AgentInstanceKey,
    ) -> ReservationTarget {
        let entry = entry_snapshot(registry, &instance.pane_id);
        let identity_matches = entry.as_ref().is_some_and(|entry| {
            instance.device_id == self.device_id
                && entry.agent_id == instance.agent_id
                && entry.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
                && entry.observed_instance_checked
                && entry.observed_instance_generation.as_deref()
                    == Some(instance.generation.as_str())
        });
        let alive = identity_matches
            && entry
                .as_ref()
                .is_some_and(|entry| entry.state != AgentRunState::Exited);
        let observed_busy = alive
            && entry.as_ref().is_some_and(|entry| {
                matches!(
                    entry.state,
                    AgentRunState::Busy | AgentRunState::Running | AgentRunState::Waiting
                )
            });
        let mut target = ReservationTarget::from_instance(instance, alive, observed_busy);
        if let Some(entry) = entry.filter(|_| identity_matches) {
            target.cancellation_history = entry.cancellation_history;
        }
        target
    }

    pub async fn reserve(
        &self,
        request: ExecutionRequest,
        target: ReservationTarget,
    ) -> CoordinationResult<ReserveOutcome> {
        self.store.reserve_execution(request, target).await
    }

    pub async fn reserve_from_watcher(
        &self,
        request: ExecutionRequest,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<ReserveOutcome> {
        if !self.request_was_seen(&request).await? {
            self.sync_observed_registry(registry).await?;
        }
        let target = self.reservation_target(registry, &request.agent_instance);
        self.reserve(request, target).await
    }

    pub async fn reserve_with_receipt(
        &self,
        effect_id: String,
        request: ExecutionRequest,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<ExecutionReceiptOutcome> {
        if !self.request_was_seen(&request).await? {
            self.sync_observed_registry(registry).await?;
        }
        let target = self.reservation_target(registry, &request.agent_instance);
        self.store
            .reserve_execution_with_receipt(effect_id, request, target)
            .await
    }

    pub async fn release_with_receipt(
        &self,
        request: ReleaseExecutionRequest,
    ) -> CoordinationResult<ExecutionReceiptOutcome> {
        self.store.release_execution_with_receipt(request).await
    }

    pub async fn query(
        &self,
        owner_device_id: String,
        reservation_id: String,
    ) -> CoordinationResult<ExecutionResponse> {
        self.store
            .query_execution(owner_device_id, reservation_id)
            .await
    }

    pub async fn query_effect(
        &self,
        owner_device_id: String,
        reservation_id: String,
        effect_id: String,
    ) -> CoordinationResult<ExecutionResponse> {
        self.store
            .query_execution_effect(owner_device_id, reservation_id, effect_id)
            .await
    }

    pub async fn register_observed_from_watcher(
        &self,
        registry: &AgentStateRegistry,
        assignment_id: String,
        instance: AgentInstanceKey,
        resource_scope: ResourceScope,
    ) -> CoordinationResult<ExecutionClaim> {
        let target = self.reservation_target(registry, &instance);
        if !target.alive || !target.observed_busy {
            return Err(CoordinationError::InvalidWorkEntity("observed_not_busy"));
        }
        let claim = ExecutionClaim {
            claim_id: format!("clm_{}", Uuid::new_v4().simple()),
            reservation_id: None,
            current_assignment_id: assignment_id,
            coordinator_device_id: self.device_id.clone(),
            coordinator_epoch: 0,
            execution_device_id: self.device_id.clone(),
            execution_epoch: 1,
            agent_instance: instance,
            resource_scope,
            execution_state: ClaimExecutionState::Running,
            occupancy: ClaimOccupancy::Held,
            confirmed: true,
            release_reason: None,
            release_evidence_id: None,
            created_at: Utc::now(),
            released_at: None,
            revision: 1,
        };
        self.store.register_observed_execution(claim).await
    }

    pub async fn record_evidence(&self, evidence: Evidence) -> CoordinationResult<()> {
        self.store.record_execution_evidence(evidence).await
    }

    pub async fn mark_running(
        &self,
        claim_id: &str,
        expected_revision: u64,
    ) -> CoordinationResult<ExecutionClaim> {
        self.store
            .mark_execution_running(claim_id.to_owned(), expected_revision)
            .await
    }

    pub async fn release(
        &self,
        claim_id: &str,
        reason: ReleaseReason,
        evidence_id: Option<String>,
        expected_revision: u64,
    ) -> CoordinationResult<ExecutionClaim> {
        self.store
            .release_execution_claim(claim_id.to_owned(), reason, evidence_id, expected_revision)
            .await
    }

    pub async fn continue_claim(
        &self,
        claim_id: &str,
        assignment_id: &str,
        expected_revision: u64,
    ) -> CoordinationResult<ExecutionClaim> {
        self.store
            .continue_execution_claim(
                claim_id.to_owned(),
                assignment_id.to_owned(),
                expected_revision,
            )
            .await
    }

    pub async fn claim(&self, claim_id: &str) -> CoordinationResult<Option<ExecutionClaim>> {
        self.store.execution_claim(claim_id.to_owned()).await
    }

    pub async fn held_claims(&self) -> CoordinationResult<Vec<ExecutionClaim>> {
        self.store.held_claims(self.device_id.clone()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::state_registry::{
        new_agent_state_registry, reconcile_observed_instance, seed,
    };
    use crate::coordination::execution::{request_fingerprint, DenialCode, ReservationState};
    use crate::coordination::work::EvidenceKind;
    use crate::coordination::work_store::WorkStoreActor;
    use tempfile::tempdir;

    fn instance() -> AgentInstanceKey {
        AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "claude-code".into(),
            generation: "1:1".into(),
            native_session_id: None,
        }
    }

    fn watcher(state: AgentRunState) -> AgentStateRegistry {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-1",
            "claude-code",
            state,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane-1", "claude-code", Some("1:1"));
        registry
    }

    fn request() -> ExecutionRequest {
        let instance = instance();
        let resource_scope = ResourceScope::new(Vec::<String>::new()).expect("scope");
        let fingerprint = request_fingerprint(
            "as_1",
            "device-b",
            1,
            "device-a",
            &instance,
            &resource_scope,
        );
        ExecutionRequest {
            reservation_id: "rsv_1".into(),
            owner_device_id: "device-b".into(),
            coordinator_epoch: 1,
            assignment_id: "as_1".into(),
            agent_instance: instance,
            resource_scope,
            request_fingerprint: fingerprint,
            state: ReservationState::Prepared,
            claim_id: None,
            execution_epoch: None,
            claim_revision: None,
            denial_code: None,
            received_at: Utc::now(),
            revision: 1,
        }
    }

    #[tokio::test]
    async fn watcher_target_requires_exact_identity_and_treats_waiting_as_busy() {
        let directory = tempdir().expect("tempdir");
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).expect("actor");
        let execution = ExecutionRegistry::new("device-a".into(), actor.handle.clone());
        let registry = watcher(AgentRunState::Waiting);
        let target = execution.reservation_target(&registry, &instance());
        assert!(target.alive);
        assert!(target.observed_busy);
        let idle = watcher(AgentRunState::Idle);
        assert!(
            !execution
                .reservation_target(&idle, &instance())
                .observed_busy
        );
        let mut wrong_generation = instance();
        wrong_generation.generation = "2:2".into();
        assert!(
            !execution
                .reservation_target(&registry, &wrong_generation)
                .alive
        );
        let missing = new_agent_state_registry();
        assert!(!execution.reservation_target(&missing, &instance()).alive);
        drop(execution);
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn registry_reserves_with_watcher_facts_and_replays_through_actor() {
        let directory = tempdir().expect("tempdir");
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).expect("actor");
        let execution = ExecutionRegistry::new("device-a".into(), actor.handle.clone());
        let registry = watcher(AgentRunState::Idle);
        let first = execution
            .reserve_from_watcher(request(), &registry)
            .await
            .expect("reserve");
        assert!(first.claim.is_some());
        let replay = execution
            .reserve_from_watcher(request(), &registry)
            .await
            .expect("replay");
        assert!(replay.duplicate);
        assert_eq!(replay.request.claim_id, first.request.claim_id);
        let busy = watcher(AgentRunState::Busy);
        let mut other = request();
        other.reservation_id = "rsv_2".into();
        other.assignment_id = "as_2".into();
        other.request_fingerprint = request_fingerprint(
            "as_2",
            "device-b",
            1,
            "device-a",
            &other.agent_instance,
            &other.resource_scope,
        );
        let denied = execution
            .reserve_from_watcher(other, &busy)
            .await
            .expect("busy");
        assert_eq!(denied.request.denial_code, Some(DenialCode::Busy));
        drop(execution);
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn observed_registration_and_release_use_the_same_actor_boundary() {
        let directory = tempdir().expect("tempdir");
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).expect("actor");
        let execution = ExecutionRegistry::new("device-a".into(), actor.handle.clone());
        let registry = watcher(AgentRunState::Busy);
        let claim = execution
            .register_observed_from_watcher(
                &registry,
                "obs_1".into(),
                instance(),
                ResourceScope::new(Vec::<String>::new()).expect("scope"),
            )
            .await
            .expect("observed");
        assert_eq!(execution.held_claims().await.expect("held").len(), 1);
        execution
            .record_evidence(Evidence {
                evidence_id: "ev_stop".into(),
                kind: EvidenceKind::TaskStop,
                source: "execution_registry:verified".into(),
                agent_instance: Some(instance()),
                observed_at: Utc::now(),
                acceptance_id: None,
                summary: "observed task stopped".into(),
                content_hash: None,
                valid: true,
            })
            .await
            .expect("evidence");
        let released = execution
            .release(
                &claim.claim_id,
                ReleaseReason::Stopped,
                Some("ev_stop".into()),
                claim.revision,
            )
            .await
            .expect("release");
        assert_eq!(released.occupancy, ClaimOccupancy::Released);
        drop(execution);
        actor.shutdown().await.expect("shutdown");
    }
}
