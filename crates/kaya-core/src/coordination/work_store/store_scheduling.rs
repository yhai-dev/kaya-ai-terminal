// 同一 actor 内读取工作图,前端不提供 Assignment / Claim / 依赖权威。
use super::{CoordinationError, CoordinationResult, WorkStore};
use crate::coordination::model::SchedulingAuthority;
use crate::coordination::plan::PlanNode;
use crate::coordination::scheduler::ScheduleSnapshot;
use rusqlite::{params, OptionalExtension};

impl WorkStore {
    pub fn execution_payload(
        &self,
        id: &str,
        expected_revision: u64,
        expected_fingerprint: Option<&str>,
    ) -> CoordinationResult<String> {
        use crate::coordination::payload::{
            validate_execution_payload, ExecutionDependencyInput, ExecutionPayload,
        };
        let item = self
            .work_item(id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if item.revision != expected_revision {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let mandate = self
            .mandate(
                item.mandate_id
                    .as_deref()
                    .ok_or(CoordinationError::UnknownWorkEntity)?,
            )?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if !item.is_open() || !item.is_managed() || !mandate.status.is_active() {
            return Err(CoordinationError::WorkWriteDenied);
        }
        self.check_dependencies(id, expected_fingerprint)?;
        let Some(plan_id) = item.plan_id.as_deref() else {
            if mandate.strength == crate::coordination::work::MandateStrength::Inferred {
                return self.inferred_execution_payload(&item, &mandate);
            }
            let has_target: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM work_targets WHERE work_item_id=?1)",
                params![id],
                |row| row.get(0),
            )?;
            if has_target {
                return Err(CoordinationError::InvalidWorkEntity("target_stale"));
            }
            return Ok(item.goal_summary);
        };
        if expected_fingerprint.is_none() {
            return Err(CoordinationError::InvalidWorkEntity(
                "dependency_unresolved",
            ));
        }
        let plan_revision = item
            .plan_revision
            .ok_or(CoordinationError::InvalidWorkEntity("plan_stale"))?;
        let plan = self
            .plan_get(plan_id, plan_revision)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if plan.status != crate::coordination::plan::PlanStatus::Approved
            || mandate.plan_id != item.plan_id
            || mandate.plan_revision != item.plan_revision
            || mandate.approved_plan_hash.as_deref() != Some(plan.plan_hash.as_str())
        {
            return Err(CoordinationError::InvalidWorkEntity("plan_stale"));
        }
        crate::coordination::plan::validate_plan(&plan)?;
        let view = self.work_dependencies(id)?;
        let mut dependencies = vec![];
        for spec in &view.specs {
            let binding = view
                .bindings
                .iter()
                .find(|binding| {
                    binding.dependency_id == spec.dependency_id
                        && binding.spec_plan_revision == spec.plan_revision
                })
                .ok_or(CoordinationError::InvalidWorkEntity(
                    "dependency_unresolved",
                ))?;
            dependencies.push(ExecutionDependencyInput {
                dependency_id: spec.dependency_id.clone(),
                spec_plan_revision: spec.plan_revision,
                upstream_work_item_id: spec.upstream_work_item_id.clone(),
                acceptance_id: binding.acceptance_id.clone().ok_or(
                    CoordinationError::InvalidWorkEntity("dependency_unresolved"),
                )?,
                acceptance_generation: binding.acceptance_generation.ok_or(
                    CoordinationError::InvalidWorkEntity("dependency_unresolved"),
                )?,
                artifact_id: binding.artifact_id.clone(),
                artifact_kind: spec
                    .artifact_selector
                    .as_ref()
                    .map(|selector| selector.kind),
                logical_name: spec
                    .artifact_selector
                    .as_ref()
                    .and_then(|selector| selector.logical_name.clone()),
                artifact_revision: binding.artifact_revision,
                artifact_hash: binding.artifact_hash.clone(),
                artifact_validity_revision: binding.artifact_validity_revision,
            });
        }
        let payload = ExecutionPayload {
            kaya_execution_payload: 1,
            work_item_id: item.work_item_id,
            project_id: item.project_id.ok_or(CoordinationError::UnknownProject)?,
            plan_id: plan.plan_id,
            plan_revision,
            approved_plan_hash: plan.plan_hash,
            goal_summary: item.goal_summary,
            acceptance_criteria: item.acceptance_criteria,
            declared_write_scope: item.declared_write_scope,
            required_resources: item.required_resources,
            action_scope: mandate.action_scope,
            dependencies,
        };
        validate_execution_payload(&payload)?;
        serde_json::to_string(&payload)
            .map_err(|_| CoordinationError::InvalidWorkEntity("execution_payload"))
    }
    fn inferred_execution_payload(
        &self,
        item: &crate::coordination::work::WorkItem,
        mandate: &crate::coordination::work::Mandate,
    ) -> CoordinationResult<String> {
        use crate::coordination::payload::{
            validate_inferred_execution_payload, InferredExecutionPayload, RuleExecutionProvenance,
        };
        let invalid = || CoordinationError::InvalidWorkEntity("inferred_payload_stale");
        let policy = super::store_proactivity::current_policy(&self.conn)?;
        if mandate.policy_version != policy.policy_version || mandate.matched_rules.len() != 1 {
            return Err(invalid());
        }
        let raw: Option<(String, i64, String)> = self
            .conn
            .query_row(
                "SELECT plan_id,plan_revision,target_json FROM work_targets WHERE work_item_id=?1",
                params![item.work_item_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (source, revision, raw) = raw.ok_or_else(invalid)?;
        let id = source.strip_prefix("rule:").ok_or_else(invalid)?;
        let rule = policy
            .rules
            .iter()
            .find(|rule| {
                rule.rule_id == id
                    && rule.enabled
                    && revision > 0
                    && rule.revision == revision as u64
            })
            .ok_or_else(invalid)?;
        if crate::coordination::proactivity::rule_hash(rule)? != rule.rule_hash
            || mandate.matched_rules[0]
                != format!("{}:{}:{}", rule.rule_id, rule.revision, rule.rule_hash)
        {
            return Err(invalid());
        }
        let target: PlanNode = serde_json::from_str(&raw).map_err(|_| invalid())?;
        crate::coordination::plan::validate_plan_node(&target)?;
        if target.work_item_id != item.work_item_id
            || Some(target.project_id.as_str()) != item.project_id.as_deref()
            || target.goal_summary != item.goal_summary
            || target.acceptance_criteria != item.acceptance_criteria
            || target.acceptance_criteria != rule.acceptance_criteria
            || target.declared_write_scope != item.declared_write_scope
            || target.required_resources != item.required_resources
            || target.action_scope != mandate.action_scope
            || target
                .action_scope
                .iter()
                .any(|action| !rule.action_scope.contains(action))
        {
            return Err(invalid());
        }
        let payload = InferredExecutionPayload {
            kaya_execution_payload: 2,
            work_item_id: item.work_item_id.clone(),
            project_id: item.project_id.clone().ok_or_else(invalid)?,
            provenance: RuleExecutionProvenance {
                rule_id: rule.rule_id.clone(),
                rule_revision: rule.revision,
                rule_hash: rule.rule_hash.clone(),
                policy_version: mandate.policy_version.clone(),
                source_trigger_id: mandate.source_trigger_id.clone().ok_or_else(invalid)?,
                mandate_id: mandate.mandate_id.clone(),
                approved_target_hash: crate::coordination::capabilities::stable_hash(&target),
            },
            goal_summary: item.goal_summary.clone(),
            acceptance_criteria: item.acceptance_criteria.clone(),
            declared_write_scope: item.declared_write_scope.clone(),
            required_resources: item.required_resources.clone(),
            action_scope: mandate.action_scope.clone(),
        };
        validate_inferred_execution_payload(&payload)?;
        serde_json::to_string(&payload).map_err(|_| invalid())
    }
    pub fn execution_capability_requirements(
        &self,
        id: &str,
    ) -> CoordinationResult<crate::coordination::scheduling::ExecutionCapabilityRequirements> {
        let item = self
            .work_item(id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT target_json FROM work_targets WHERE work_item_id=?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(raw) = raw {
            let node: PlanNode = serde_json::from_str(&raw)
                .map_err(|_| CoordinationError::StorageCorrupt("work_target"))?;
            if Some(node.project_id.as_str()) != item.project_id.as_deref()
                || node.work_item_id != item.work_item_id
            {
                return Err(CoordinationError::InvalidWorkEntity("target_stale"));
            }
            return Ok(
                crate::coordination::scheduling::ExecutionCapabilityRequirements {
                    project_id: node.project_id,
                    action_scope: node.action_scope,
                    required_capabilities: node.required_capabilities,
                },
            );
        }
        if item.plan_id.is_some() {
            return Err(CoordinationError::InvalidWorkEntity("target_unknown"));
        }
        let mandate = self
            .mandate(
                item.mandate_id
                    .as_deref()
                    .ok_or(CoordinationError::UnknownWorkEntity)?,
            )?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        Ok(
            crate::coordination::scheduling::ExecutionCapabilityRequirements {
                project_id: item.project_id.ok_or(CoordinationError::UnknownProject)?,
                action_scope: mandate.action_scope,
                required_capabilities: vec![],
            },
        )
    }
    pub fn scheduling_snapshot(
        &self,
        owner_device_id: &str,
        policy_version: &str,
    ) -> CoordinationResult<ScheduleSnapshot> {
        let authority = self.scheduling_authority()?;
        if authority.authority != SchedulingAuthority::Coordination || authority.tombstone {
            return Err(CoordinationError::WorkWriteDenied);
        }
        let mut statement = self.conn.prepare("SELECT work_item_id FROM work_items WHERE lifecycle='open' AND owner_device_id=?1 ORDER BY created_at,work_item_id LIMIT 512")?;
        let ids = statement
            .query_map(params![owner_device_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut snapshot = ScheduleSnapshot {
            work_revision: self.work_revision()?,
            owner_device_id: owner_device_id.into(),
            coordinator_epoch: authority.writer_epoch,
            policy_version: policy_version.into(),
            works: vec![],
            targets: vec![],
            dependencies: vec![],
            bindings: vec![],
            mandates: vec![],
            instances: vec![],
            claims: vec![],
            assignments: vec![],
            reservations: vec![],
            acceptances: vec![],
            artifacts: vec![],
            priorities: vec![],
            scheduler_blocks: vec![],
        };
        for id in ids {
            let item = self
                .work_item(&id)?
                .ok_or(CoordinationError::UnknownWorkEntity)?;
            let mandate = match item.mandate_id.as_deref() {
                Some(id) => self.mandate(id)?,
                None => None,
            };
            let target: Option<String> = self
                .conn
                .query_row(
                    "SELECT target_json FROM work_targets WHERE work_item_id=?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(target) = target {
                snapshot.targets.push(
                    serde_json::from_str(&target)
                        .map_err(|_| CoordinationError::StorageCorrupt("work_target"))?,
                );
            } else if item.plan_id.is_none() {
                // 兼容阶段三显式单任务,只使用已有 Mandate 范围,不伪造能力。
                if let Some(mandate) = &mandate {
                    snapshot.targets.push(PlanNode {
                        work_item_id: item.work_item_id.clone(),
                        project_id: item.project_id.clone().unwrap_or_default(),
                        goal_summary: item.goal_summary.clone(),
                        acceptance_criteria: item.acceptance_criteria.clone(),
                        target: None,
                        required_capabilities: vec![],
                        declared_write_scope: item.declared_write_scope.clone(),
                        required_resources: item.required_resources.clone(),
                        action_scope: mandate.action_scope.clone(),
                        target_reason: "explicit_single_task".into(),
                    });
                }
            }
            if let Some(mandate) = mandate {
                snapshot.mandates.push(mandate);
            }
            snapshot.assignments.extend(self.list_assignments(&id)?);
            let view = self.work_dependencies(&id)?;
            for spec in &view.specs {
                for record in self.list_acceptances(&spec.upstream_work_item_id)? {
                    for reference in &record.artifacts {
                        if let Some(artifact) =
                            super::store_work::read_artifact_tx(&self.conn, &reference.artifact_id)?
                        {
                            let upstream = self
                                .work_item(&spec.upstream_work_item_id)?
                                .ok_or(CoordinationError::UnknownWorkEntity)?;
                            if upstream.project_id.as_deref() == Some(artifact.project_id.as_str())
                            {
                                snapshot.artifacts.push(artifact);
                            }
                        }
                    }
                    snapshot.acceptances.push(record);
                }
            }
            snapshot.dependencies.extend(view.specs);
            snapshot.bindings.extend(view.bindings);
            if let Some(block) = self.scheduler_block(&id, item.revision)? {
                snapshot.scheduler_blocks.push(block);
            }
            snapshot.works.push(item);
        }
        let mut claims = self
            .conn
            .prepare("SELECT claim_id FROM execution_claims WHERE occupancy='held'")?;
        for id in claims
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
        {
            snapshot.claims.push(
                self.execution_claim(&id)?
                    .ok_or(CoordinationError::UnknownWorkEntity)?,
            );
        }
        let mut reservations = self.conn.prepare("SELECT reservation_id FROM execution_reservations WHERE state IN ('prepared','accepted','unknown','release_requested')")?;
        for id in reservations
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
        {
            snapshot.reservations.push(
                self.execution_reservation(&id)?
                    .ok_or(CoordinationError::UnknownWorkEntity)?,
            );
        }
        snapshot
            .acceptances
            .sort_by(|left, right| left.acceptance_id.cmp(&right.acceptance_id));
        snapshot
            .acceptances
            .dedup_by(|left, right| left.acceptance_id == right.acceptance_id);
        snapshot
            .artifacts
            .sort_by(|left, right| left.artifact_id.cmp(&right.artifact_id));
        snapshot
            .artifacts
            .dedup_by(|left, right| left.artifact_id == right.artifact_id);
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_reads_held_claims_without_frontend_state() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = WorkStore::open(directory.path().join("work.sqlite")).unwrap();
        store
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .unwrap();
        store.cutover_complete(1).unwrap();
        let snapshot = store.scheduling_snapshot("device-a", "policy-a").unwrap();
        assert_eq!(snapshot.owner_device_id, "device-a");
        assert_eq!(snapshot.coordinator_epoch, 1);
        assert!(snapshot.claims.is_empty());
        assert!(snapshot.targets.is_empty());
    }
}
