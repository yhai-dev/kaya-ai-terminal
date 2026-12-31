// 只读确定性候选选择。Ready 不等于执行许可,实际派发仍须执行端 Registry 预留。
#[cfg(test)]
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::coordination::execution::{
    ExecutionClaim, ExecutionReservation, ReservationState, ResourceScope,
};
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::plan::{valid_hash, PlanNode};
use crate::coordination::work::{
    AcceptanceRecord, ActionScope, Artifact, Assignment, AssignmentState, Attention, Mandate,
    MandateStatus, MandateStrength, WaitingOn, WorkItem,
};
use crate::coordination::work_graph::{
    dependency_fingerprint, validate_binding, DependencyBinding, DependencySpec,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulePriority {
    Control,
    OwnerFollowup,
    Recovery,
    Explicit,
    Inferred,
}

#[derive(Debug, Clone)]
pub struct ScheduleInstance {
    pub instance: AgentInstanceKey,
    pub project_id: String,
    /// 壳层已真实归一的执行根,不能用 caller 提供的 project_id 代替。
    pub execution_root: String,
    pub project_enrolled: bool,
    pub alive: bool,
    pub facts_fresh: bool,
    pub available_capabilities: Vec<String>,
    /// 当前模型 / Permission 事实允许的动作，仅用于候选选择，不替代最终执行许可。
    pub available_actions: Vec<ActionScope>,
    pub coding_enabled: bool,
    pub tab_grant_valid: bool,
}

impl ScheduleInstance {
    pub(super) fn supports_actions(&self, actions: &[ActionScope]) -> bool {
        !self.available_actions.is_empty()
            && actions
                .iter()
                .all(|action| self.available_actions.contains(action))
    }
}

#[derive(Debug, Clone)]
pub struct ScheduleSnapshot {
    pub work_revision: u64,
    pub owner_device_id: String,
    pub coordinator_epoch: u64,
    pub policy_version: String,
    pub works: Vec<WorkItem>,
    pub targets: Vec<PlanNode>,
    pub dependencies: Vec<DependencySpec>,
    pub bindings: Vec<DependencyBinding>,
    pub mandates: Vec<Mandate>,
    pub instances: Vec<ScheduleInstance>,
    pub claims: Vec<ExecutionClaim>,
    pub assignments: Vec<Assignment>,
    pub reservations: Vec<ExecutionReservation>,
    pub acceptances: Vec<AcceptanceRecord>,
    pub artifacts: Vec<Artifact>,
    pub priorities: Vec<(String, SchedulePriority)>,
    pub scheduler_blocks: Vec<SchedulerBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerBlock {
    pub work_item_id: String,
    pub work_revision: u64,
    pub reason_code: String,
    pub target: Option<AgentInstanceKey>,
    pub previous_waiting_on: WaitingOn,
    pub previous_attention: Option<Attention>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ScheduleCandidate {
    Ready {
        work_item_id: String,
        target: AgentInstanceKey,
        dependency_fingerprint: String,
    },
    Blocked {
        work_item_id: String,
        reason_code: String,
    },
}

impl ScheduleCandidate {
    pub fn work_item_id(&self) -> &str {
        match self {
            Self::Ready { work_item_id, .. } | Self::Blocked { work_item_id, .. } => work_item_id,
        }
    }
}

fn priority(snapshot: &ScheduleSnapshot, item: &WorkItem) -> SchedulePriority {
    snapshot
        .priorities
        .iter()
        .find(|(id, _)| id == &item.work_item_id)
        .map(|(_, priority)| *priority)
        .unwrap_or_else(|| {
            if snapshot.mandates.iter().any(|mandate| {
                Some(mandate.mandate_id.as_str()) == item.mandate_id.as_deref()
                    && mandate.strength == MandateStrength::Inferred
            }) {
                SchedulePriority::Inferred
            } else {
                SchedulePriority::Explicit
            }
        })
}

fn work_permit<'a>(
    snapshot: &'a ScheduleSnapshot,
    item: &WorkItem,
) -> Result<&'a PlanNode, &'static str> {
    if !item.is_managed() {
        return Err("observed_only");
    }
    if !item.is_open() {
        return Err("work_ended");
    }
    if item.owner_device_id != snapshot.owner_device_id
        || item.coordinator_epoch != snapshot.coordinator_epoch
    {
        return Err("coordinator_stale");
    }
    let scheduler_owned = snapshot.scheduler_blocks.iter().any(|block| {
        block.work_item_id == item.work_item_id && block.work_revision == item.revision
    });
    if matches!(
        item.waiting_on,
        WaitingOn::Person | WaitingOn::Delivery | WaitingOn::Evidence
    ) && !(item.waiting_on == WaitingOn::Person && scheduler_owned)
    {
        return Err("waiting_on_evidence_or_person");
    }
    let mandates: Vec<_> = snapshot
        .mandates
        .iter()
        .filter(|mandate| Some(mandate.mandate_id.as_str()) == item.mandate_id.as_deref())
        .collect();
    if mandates.len() != 1 {
        return Err("mandate_missing");
    }
    let mandate = mandates[0];
    if mandate.status != MandateStatus::Active
        || mandate.policy_version != snapshot.policy_version
        || !mandate
            .project_scope
            .iter()
            .any(|project| Some(project.as_str()) == item.project_id.as_deref())
        || mandate.plan_id != item.plan_id
        || mandate.plan_revision != item.plan_revision
        || (item.plan_id.is_some()
            && !mandate
                .approved_plan_hash
                .as_deref()
                .is_some_and(valid_hash))
        || !mandate.action_scope.contains(&ActionScope::Dispatch)
        || item
            .required_resources
            .iter()
            .any(|resource| !mandate.resource_scope.contains(resource))
    {
        return Err("mandate_invalid");
    }
    let targets: Vec<_> = snapshot
        .targets
        .iter()
        .filter(|target| target.work_item_id == item.work_item_id)
        .collect();
    if targets.len() != 1 {
        return Err("target_unknown");
    }
    let target = targets[0];
    if Some(target.project_id.as_str()) != item.project_id.as_deref()
        || target
            .action_scope
            .iter()
            .any(|action| !mandate.action_scope.contains(action))
        || target.acceptance_criteria != item.acceptance_criteria
        || target.declared_write_scope != item.declared_write_scope
        || target.required_resources != item.required_resources
    {
        return Err("target_stale");
    }
    if snapshot.assignments.iter().any(|assignment| {
        assignment.work_item_id == item.work_item_id && assignment.state != AssignmentState::Ended
    }) {
        return Err("execution_pending");
    }
    let assignments: Vec<_> = snapshot
        .assignments
        .iter()
        .filter(|assignment| assignment.work_item_id == item.work_item_id)
        .map(|assignment| assignment.assignment_id.as_str())
        .collect();
    if snapshot.reservations.iter().any(|reservation| {
        assignments.contains(&reservation.assignment_id.as_str())
            && matches!(
                reservation.state,
                ReservationState::Prepared
                    | ReservationState::Accepted
                    | ReservationState::Unknown
                    | ReservationState::ReleaseRequested
            )
    }) || snapshot
        .claims
        .iter()
        .any(|claim| claim.is_held() && assignments.contains(&claim.current_assignment_id.as_str()))
    {
        return Err("execution_unknown");
    }
    Ok(target)
}

fn scopes(
    item: &WorkItem,
    node: &PlanNode,
    instance: &ScheduleInstance,
) -> Result<ResourceScope, &'static str> {
    let root = crate::coordination::execution::resource_path_spelling(&instance.execution_root);
    let root = root.trim_end_matches('/');
    let root_absolute = root.starts_with('/') || root.as_bytes().get(1) == Some(&b':');
    if !root_absolute || root.split('/').any(|part| part == "..") {
        return Err("execution_root_unknown");
    }
    let writes = node.action_scope.contains(&ActionScope::Edit)
        || node.action_scope.contains(&ActionScope::Configure);
    if writes && item.declared_write_scope.is_empty() {
        return Err("unknown_write_scope");
    }
    let mut resources: Vec<String> = item
        .required_resources
        .iter()
        .map(|resource| format!("name:{resource}"))
        .collect();
    if writes {
        for scope in &item.declared_write_scope {
            let scope = crate::coordination::execution::resource_path_spelling(scope);
            if scope.is_empty()
                || scope.contains('*')
                || scope.contains('?')
                || scope.split('/').any(|part| part == "..")
            {
                return Err("unknown_write_scope");
            }
            let absolute = scope.starts_with('/') || scope.as_bytes().get(1) == Some(&b':');
            let path = if absolute {
                scope
            } else {
                format!("{root}/{scope}")
            };
            let normalized: Vec<_> = path
                .split('/')
                .filter(|part| !part.is_empty() && *part != ".")
                .collect();
            let path = format!(
                "{}{}",
                if root.starts_with("//") {
                    "//"
                } else if root.starts_with('/') {
                    "/"
                } else {
                    ""
                },
                normalized.join("/")
            );
            if path != root && !path.starts_with(&format!("{root}/")) {
                return Err("write_scope_escape");
            }
            resources.push(path);
        }
    }
    ResourceScope::new(resources).ok_or("resource_scope_invalid")
}

/// 每个输入工作产生一个 Ready / Blocked,稳定排序并在同一轮内保留已选占用。
pub fn schedule(snapshot: &ScheduleSnapshot) -> Vec<ScheduleCandidate> {
    let mut works: Vec<_> = snapshot.works.iter().collect();
    works.sort_by(|left, right| {
        priority(snapshot, left)
            .cmp(&priority(snapshot, right))
            .then(left.created_at.cmp(&right.created_at))
            .then(left.work_item_id.cmp(&right.work_item_id))
    });
    let mut selected: Vec<(AgentInstanceKey, ResourceScope)> = Vec::new();
    works
        .into_iter()
        .map(|item| {
            let result = (|| {
                let node = work_permit(snapshot, item)?;
                let specs: Vec<_> = snapshot
                    .dependencies
                    .iter()
                    .filter(|spec| spec.downstream_work_item_id == item.work_item_id)
                    .cloned()
                    .collect();
                let bindings: Vec<_> = snapshot
                    .bindings
                    .iter()
                    .filter(|binding| {
                        specs.iter().any(|spec| {
                            spec.dependency_id == binding.dependency_id
                                && spec.plan_revision == binding.spec_plan_revision
                        })
                    })
                    .cloned()
                    .collect();
                for spec in &specs {
                    let matches: Vec<_> = bindings
                        .iter()
                        .filter(|binding| binding.dependency_id == spec.dependency_id)
                        .collect();
                    if matches.len() != 1 {
                        return Err("dependency_unresolved");
                    }
                    validate_binding(spec, matches[0], &snapshot.acceptances, &snapshot.artifacts)
                        .map_err(|_| "dependency_invalidated")?;
                }
                let fingerprint = dependency_fingerprint(&specs, &bindings)
                    .map_err(|_| "dependency_unresolved")?;
                let mut instances: Vec<_> = snapshot
                    .instances
                    .iter()
                    .filter(|instance| {
                        instance.project_id == node.project_id
                            && node
                                .target
                                .as_ref()
                                .is_none_or(|target| *target == instance.instance)
                    })
                    .collect();
                instances.sort_by(|left, right| {
                    left.instance
                        .source_partition()
                        .cmp(&right.instance.source_partition())
                });
                let mut reason = "target_unknown";
                for instance in instances {
                    if !instance.project_enrolled {
                        reason = "project_not_enrolled";
                        continue;
                    }
                    if !instance.alive
                        || !instance.facts_fresh
                        || !instance.instance.has_required_identity()
                    {
                        reason = "instance_stale";
                        continue;
                    }
                    if !instance.supports_actions(&node.action_scope)
                        || node
                            .required_capabilities
                            .iter()
                            .any(|capability| !instance.available_capabilities.contains(capability))
                    {
                        reason = "capability_unavailable";
                        continue;
                    }
                    if !instance.coding_enabled || !instance.tab_grant_valid {
                        reason = "authorization_required";
                        continue;
                    }
                    let resource_scope = scopes(item, node, instance)?;
                    let conflict =
                        snapshot
                            .claims
                            .iter()
                            .filter(|claim| claim.is_held())
                            .any(|claim| {
                                claim.agent_instance == instance.instance
                                    || (claim.execution_device_id == instance.instance.device_id
                                        && !resource_scope.is_empty()
                                        && claim.blocks_scope(&resource_scope))
                            })
                            || selected.iter().any(|(key, scope)| {
                                *key == instance.instance
                                    || (key.device_id == instance.instance.device_id
                                        && resource_scope.overlaps(scope))
                            });
                    if conflict {
                        reason = "resource_busy";
                        continue;
                    }
                    selected.push((instance.instance.clone(), resource_scope));
                    return Ok((instance.instance.clone(), fingerprint));
                }
                Err(reason)
            })();
            match result {
                Ok((target, fingerprint)) => ScheduleCandidate::Ready {
                    work_item_id: item.work_item_id.clone(),
                    target,
                    dependency_fingerprint: fingerprint,
                },
                Err(reason) => ScheduleCandidate::Blocked {
                    work_item_id: item.work_item_id.clone(),
                    reason_code: reason.into(),
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::capabilities::stable_hash;
    use crate::coordination::model::AgentInstanceKey;
    use crate::coordination::plan::tests::node;
    use crate::coordination::work::{WorkItemMode, WorkLifecycle};

    fn instance(pane: &str) -> ScheduleInstance {
        ScheduleInstance {
            instance: AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: pane.into(),
                agent_id: "claude-code".into(),
                generation: "42:1".into(),
                native_session_id: None,
            },
            project_id: "project-a".into(),
            execution_root: "/repo".into(),
            project_enrolled: true,
            alive: true,
            facts_fresh: true,
            available_capabilities: vec!["edit".into()],
            available_actions: vec![
                ActionScope::Read,
                ActionScope::Edit,
                ActionScope::Configure,
                ActionScope::Dispatch,
            ],
            coding_enabled: true,
            tab_grant_valid: true,
        }
    }

    fn snapshot() -> ScheduleSnapshot {
        let target = node("a");
        let now = Utc::now();
        let item = WorkItem {
            work_item_id: "a".into(),
            owner_device_id: "device-a".into(),
            coordinator_epoch: 1,
            plan_id: None,
            plan_revision: None,
            mode: WorkItemMode::Managed,
            project_id: Some("project-a".into()),
            parent_id: None,
            goal_summary: target.goal_summary.clone(),
            goal_hash: stable_hash(&target.goal_summary),
            acceptance_criteria: target.acceptance_criteria.clone(),
            current_acceptance_id: None,
            mandate_id: Some("mandate-a".into()),
            inputs: vec![],
            declared_write_scope: target.declared_write_scope.clone(),
            required_resources: vec![],
            legacy_evidence: None,
            lifecycle: WorkLifecycle::Open,
            outcome: None,
            waiting_on: WaitingOn::None,
            attention: None,
            revision: 1,
            created_at: now,
            updated_at: now,
        };
        let mandate = Mandate {
            mandate_id: "mandate-a".into(),
            source_trigger_id: None,
            plan_id: None,
            plan_revision: None,
            approved_plan_hash: None,
            strength: MandateStrength::Explicit,
            project_scope: vec!["project-a".into()],
            action_scope: target.action_scope.clone(),
            resource_scope: vec![],
            policy_version: "policy-a".into(),
            matched_rules: vec![],
            status: MandateStatus::Active,
            revision: 1,
            created_at: now,
        };
        ScheduleSnapshot {
            work_revision: 1,
            owner_device_id: "device-a".into(),
            coordinator_epoch: 1,
            policy_version: "policy-a".into(),
            works: vec![item],
            targets: vec![target],
            dependencies: vec![],
            bindings: vec![],
            mandates: vec![mandate],
            instances: vec![instance("pane-a"), instance("pane-b")],
            claims: vec![],
            assignments: vec![],
            reservations: vec![],
            acceptances: vec![],
            artifacts: vec![],
            priorities: vec![],
            scheduler_blocks: vec![],
        }
    }

    #[test]
    fn scheduler_selects_matching_instance_and_never_invents_grants() {
        let mut input = snapshot();
        assert!(
            matches!(&schedule(&input)[0], ScheduleCandidate::Ready { target, .. } if target.pane_id == "pane-a")
        );
        input
            .instances
            .iter_mut()
            .for_each(|instance| instance.tab_grant_valid = false);
        assert!(
            matches!(&schedule(&input)[0], ScheduleCandidate::Blocked { reason_code, .. } if reason_code == "authorization_required")
        );
    }

    #[test]
    fn windows_verbatim_and_unc_relative_write_scopes_are_schedulable() {
        for root in [
            r"\\?\C:\repo",
            r"\\server\share\repo",
            r"\\?\UNC\server\share\repo",
        ] {
            for action in [ActionScope::Edit, ActionScope::Configure] {
                let mut input = snapshot();
                input
                    .instances
                    .iter_mut()
                    .for_each(|instance| instance.execution_root = root.into());
                input.works[0].declared_write_scope = vec!["src/config".into()];
                input.targets[0].declared_write_scope = vec!["src/config".into()];
                input.targets[0].action_scope = vec![ActionScope::Dispatch, action];
                input.mandates[0].action_scope = input.targets[0].action_scope.clone();
                assert!(
                    matches!(&schedule(&input)[0], ScheduleCandidate::Ready { .. }),
                    "{root}: {:?}",
                    schedule(&input)
                );
            }
        }
    }

    #[test]
    fn scheduler_priority_and_fifo_are_stable() {
        let mut input = snapshot();
        let mut second = input.works[0].clone();
        second.work_item_id = "b".into();
        second.mandate_id = Some("mandate-b".into());
        second.created_at -= chrono::Duration::seconds(5);
        let mut mandate = input.mandates[0].clone();
        mandate.mandate_id = "mandate-b".into();
        let mut target = input.targets[0].clone();
        target.work_item_id = "b".into();
        input.works.push(second);
        input.mandates.push(mandate);
        input.targets.push(target);
        input
            .priorities
            .push(("a".into(), SchedulePriority::Recovery));
        let candidates = schedule(&input);
        assert_eq!(candidates[0].work_item_id(), "a");
        input.priorities.clear();
        assert_eq!(schedule(&input)[0].work_item_id(), "b");
    }

    #[test]
    fn unknown_scope_and_cross_project_same_root_do_not_run_in_parallel() {
        let mut input = snapshot();
        input.works[0].declared_write_scope.clear();
        input.targets[0].declared_write_scope.clear();
        assert!(
            matches!(&schedule(&input)[0], ScheduleCandidate::Blocked { reason_code, .. } if reason_code == "unknown_write_scope")
        );
        let mut input = snapshot();
        let mut item = input.works[0].clone();
        item.work_item_id = "b".into();
        item.project_id = Some("project-b".into());
        item.mandate_id = Some("mandate-b".into());
        let mut mandate = input.mandates[0].clone();
        mandate.mandate_id = "mandate-b".into();
        mandate.project_scope = vec!["project-b".into()];
        let mut target = input.targets[0].clone();
        target.work_item_id = "b".into();
        target.project_id = "project-b".into();
        let mut other = instance("pane-c");
        other.project_id = "project-b".into();
        input.works.push(item);
        input.mandates.push(mandate);
        input.targets.push(target);
        input.instances.push(other);
        let candidates = schedule(&input);
        assert!(matches!(&candidates[0], ScheduleCandidate::Ready { .. }));
        assert!(
            matches!(&candidates[1], ScheduleCandidate::Blocked { reason_code, .. } if reason_code == "resource_busy")
        );
    }

    #[test]
    fn readonly_empty_claim_only_blocks_its_instance_while_unknown_writer_is_global() {
        use crate::coordination::execution::{ClaimExecutionState, ClaimOccupancy};
        let mut input = snapshot();
        let readonly = ExecutionClaim {
            claim_id: "claim-readonly".into(),
            reservation_id: Some("reservation-readonly".into()),
            current_assignment_id: "assignment-readonly".into(),
            coordinator_device_id: "device-a".into(),
            coordinator_epoch: 1,
            execution_device_id: "device-a".into(),
            execution_epoch: 1,
            agent_instance: instance("pane-readonly").instance,
            resource_scope: ResourceScope::new([]).unwrap(),
            execution_state: ClaimExecutionState::Running,
            occupancy: ClaimOccupancy::Held,
            confirmed: true,
            release_reason: None,
            release_evidence_id: None,
            created_at: Utc::now(),
            released_at: None,
            revision: 1,
        };
        input.claims.push(readonly);
        assert!(
            matches!(&schedule(&input)[0], ScheduleCandidate::Ready { .. }),
            "a known readonly claim is not an unknown writer"
        );
        input.claims[0].agent_instance = input.instances[0].instance.clone();
        input.instances.truncate(1);
        assert!(
            matches!(&schedule(&input)[0],ScheduleCandidate::Blocked{reason_code,..} if reason_code=="resource_busy")
        );
        input.claims[0].agent_instance = instance("pane-readonly").instance;
        input.claims[0].resource_scope =
            ResourceScope::new(["/different/project/file".into()]).unwrap();
        input.claims[0].execution_state = ClaimExecutionState::Unknown;
        assert!(
            matches!(&schedule(&input)[0],ScheduleCandidate::Blocked{reason_code,..} if reason_code=="resource_busy"),
            "unknown independent work keeps the original durable scope but blocks other writers globally"
        );
        input.claims[0].resource_scope = ResourceScope::new(["*".into()]).unwrap();
        assert!(
            matches!(&schedule(&input)[0],ScheduleCandidate::Blocked{reason_code,..} if reason_code=="resource_busy")
        );
    }

    #[test]
    fn observed_and_unknown_reservation_never_get_new_dispatch() {
        let mut input = snapshot();
        input.works[0].mode = WorkItemMode::Observed;
        assert!(
            matches!(&schedule(&input)[0], ScheduleCandidate::Blocked { reason_code, .. } if reason_code == "observed_only")
        );
        let mut input = snapshot();
        input.assignments.push(Assignment {
            assignment_id: "assignment-a".into(),
            work_item_id: "a".into(),
            agent_instance: input.instances[0].instance.clone(),
            mode: crate::coordination::work::AssignmentMode::Dispatched,
            attempt: 1,
            state: AssignmentState::Pending,
            recovery_of: None,
            claim_id: None,
            active_children: 0,
            latest_report: None,
            started_at: Utc::now(),
            ended_at: None,
            end_reason: None,
            revision: 1,
        });
        assert!(
            matches!(&schedule(&input)[0], ScheduleCandidate::Blocked { reason_code, .. } if reason_code == "execution_pending")
        );
    }
}
