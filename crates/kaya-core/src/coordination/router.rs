// 确定性 Router 只裁决入口与建议有效性，不调用模型、不创建 Mandate。
use crate::coordination::model::clean_metadata;
use crate::coordination::plan::PlanDraft;
use crate::coordination::source::{ActorKind, DecisionKind, Trust};
use crate::coordination::work::{ActionScope, WorkLifecycle, WorkOutcome};
use crate::coordination::work_store::{CoordinationError, CoordinationResult};
use serde::{Deserialize, Serialize};

pub const COORDINATION_POLICY_VERSION: &str = "phase4-v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadWorkContext {
    pub work_item_id: String,
    pub expected_work_revision: u64,
    pub project_scope: Vec<String>,
    pub action_scope: Vec<ActionScope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouterSnapshot {
    pub policy_version: String,
    pub work_graph_revision: u64,
    pub writer_epoch: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerSnapshot {
    pub work_item_id: String,
    pub lifecycle: WorkLifecycle,
    pub outcome: Option<WorkOutcome>,
    pub mandate_active: bool,
    pub policy_version: String,
    pub project_scope: Vec<String>,
    pub action_scope: Vec<ActionScope>,
}
#[derive(Debug, Clone)]
pub struct RouterInput {
    pub source_trigger_id: String,
    pub thread_id: String,
    pub actor: ActorKind,
    pub trust: Trust,
    pub admitted: bool,
    pub payload_bytes: usize,
    pub projects_enrolled: bool,
    pub requested_projects: Vec<String>,
    pub requested_actions: Vec<ActionScope>,
    pub owner: Option<OwnerSnapshot>,
    pub snapshot: RouterSnapshot,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalSnapshot {
    pub source_trigger_id: String,
    pub thread_id: String,
    pub actor: ActorKind,
    pub trust: Trust,
    pub project_scope: Vec<String>,
    pub action_scope: Vec<ActionScope>,
    pub baseline: RouterSnapshot,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "route", content = "value", rename_all = "snake_case")]
pub enum RouterRoute {
    Filtered(String),
    Owner(String),
    Handback(String),
    Eval(EvalSnapshot),
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalSuggestion {
    pub kind: DecisionKind,
    pub reason_code: String,
    pub plan: Option<PlanDraft>,
    pub work_refs: Vec<String>,
}
#[derive(Debug, Clone)]
pub struct ValidatedSuggestion {
    pub snapshot: EvalSnapshot,
    pub suggestion: EvalSuggestion,
}

pub fn route_trigger(input: &RouterInput) -> RouterRoute {
    if !input.admitted || input.trust == Trust::Untrusted {
        return RouterRoute::Filtered("entry_denied".into());
    }
    if input.payload_bytes > 128 * 1024
        || input.thread_id.is_empty()
        || clean_metadata(&input.source_trigger_id, 128).is_none()
        || crate::coordination::model::clean_policy_version(&input.snapshot.policy_version)
            .is_none()
    {
        return RouterRoute::Filtered("invalid_trigger".into());
    }
    if !input.projects_enrolled {
        return RouterRoute::Filtered("project_not_enrolled".into());
    }
    let human = input.actor == ActorKind::User && input.trust == Trust::AuthenticatedUser;
    if human {
        if let Some(owner) = &input.owner {
            if owner.outcome == Some(WorkOutcome::Stopped) || !owner.mandate_active {
                return RouterRoute::Handback("owner_stopped".into());
            }
            if owner.policy_version != input.snapshot.policy_version {
                return RouterRoute::Handback("owner_policy_changed".into());
            }
            let same_scope = !input.requested_projects.is_empty()
                && input
                    .requested_projects
                    .iter()
                    .all(|project| owner.project_scope.contains(project))
                && input
                    .requested_actions
                    .iter()
                    .all(|action| owner.action_scope.contains(action));
            if !same_scope {
                return RouterRoute::Handback("owner_out_of_scope".into());
            }
            if owner.lifecycle == WorkLifecycle::Open
                || matches!(
                    owner.outcome,
                    Some(WorkOutcome::Completed | WorkOutcome::Dropped)
                )
            {
                return RouterRoute::Owner(owner.work_item_id.clone());
            }
        }
    }
    RouterRoute::Eval(EvalSnapshot {
        source_trigger_id: input.source_trigger_id.clone(),
        thread_id: input.thread_id.clone(),
        actor: input.actor,
        trust: input.trust,
        project_scope: input.requested_projects.clone(),
        action_scope: input.requested_actions.clone(),
        baseline: input.snapshot.clone(),
    })
}

pub fn validate_eval_result(
    snapshot: &EvalSnapshot,
    suggestion: EvalSuggestion,
    current: &RouterSnapshot,
) -> CoordinationResult<ValidatedSuggestion> {
    if &snapshot.baseline != current {
        return Err(CoordinationError::InvalidWorkEntity("plan_stale"));
    }
    let human = snapshot.actor == ActorKind::User && snapshot.trust == Trust::AuthenticatedUser;
    if clean_metadata(&suggestion.reason_code, 64).as_deref()
        != Some(suggestion.reason_code.as_str())
        || suggestion.work_refs.len() > 64
        || suggestion
            .work_refs
            .iter()
            .any(|id| clean_metadata(id, 128).as_deref() != Some(id.as_str()))
        || (!human
            && (suggestion.plan.is_some()
                || matches!(suggestion.kind, DecisionKind::Accept | DecisionKind::Stop)))
    {
        return Err(CoordinationError::InvalidWorkEntity("eval_denied"));
    }
    if let Some(plan) = &suggestion.plan {
        if suggestion.kind != DecisionKind::Accept
            || plan.source_trigger_id != snapshot.source_trigger_id
            || plan.policy_version != current.policy_version
            || plan.base_work_graph_revision != current.work_graph_revision
            || plan.nodes.iter().any(|node| {
                !snapshot.project_scope.contains(&node.project_id)
                    || node
                        .action_scope
                        .iter()
                        .any(|action| !snapshot.action_scope.contains(action))
            })
        {
            return Err(CoordinationError::InvalidWorkEntity("eval_denied"));
        }
        let revision = plan
            .expected_revision
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(CoordinationError::InvalidWorkEntity("plan_invalid"))?;
        plan.clone().into_plan(
            plan.plan_id
                .clone()
                .unwrap_or_else(|| "plan_validation".into()),
            revision,
            chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
        )?;
    }
    Ok(ValidatedSuggestion {
        snapshot: snapshot.clone(),
        suggestion,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn input() -> RouterInput {
        RouterInput {
            source_trigger_id: "trg_1".into(),
            thread_id: "th_1".into(),
            actor: ActorKind::User,
            trust: Trust::AuthenticatedUser,
            admitted: true,
            payload_bytes: 10,
            projects_enrolled: true,
            requested_projects: vec!["prj_1".into()],
            requested_actions: vec![ActionScope::Dispatch],
            owner: None,
            snapshot: RouterSnapshot {
                policy_version: "p1".into(),
                work_graph_revision: 7,
                writer_epoch: 1,
            },
        }
    }
    #[test]
    fn gate_denial_is_zero_eval() {
        let mut value = input();
        value.admitted = false;
        assert!(matches!(route_trigger(&value), RouterRoute::Filtered(_)));
    }
    #[test]
    fn owner_receives_only_same_scope_human_request() {
        let mut value = input();
        value.owner = Some(OwnerSnapshot {
            work_item_id: "wi_1".into(),
            lifecycle: WorkLifecycle::Open,
            outcome: None,
            mandate_active: true,
            policy_version: "p1".into(),
            project_scope: vec!["prj_1".into()],
            action_scope: vec![ActionScope::Dispatch],
        });
        assert_eq!(route_trigger(&value), RouterRoute::Owner("wi_1".into()));
        value.requested_projects = vec!["prj_2".into()];
        assert_eq!(
            route_trigger(&value),
            RouterRoute::Handback("owner_out_of_scope".into())
        );
        value.owner.as_mut().unwrap().outcome = Some(WorkOutcome::Stopped);
        assert_eq!(
            route_trigger(&value),
            RouterRoute::Handback("owner_stopped".into())
        );
        value.actor = ActorKind::Bot;
        assert!(matches!(route_trigger(&value), RouterRoute::Eval(_)));
    }
    #[test]
    fn late_policy_eval_and_nonhuman_accept_are_denied() {
        let RouterRoute::Eval(mut snapshot) = route_trigger(&input()) else {
            panic!("eval");
        };
        let suggestion = EvalSuggestion {
            kind: DecisionKind::Accept,
            reason_code: "request".into(),
            plan: None,
            work_refs: vec![],
        };
        let mut current = snapshot.baseline.clone();
        current.policy_version = "p2".into();
        assert!(validate_eval_result(&snapshot, suggestion.clone(), &current).is_err());
        current = snapshot.baseline.clone();
        snapshot.actor = ActorKind::Bot;
        assert!(validate_eval_result(&snapshot, suggestion, &current).is_err());
    }
}
