// 按批准内容生成的执行载荷,只携带本任务摘要和固定产物引用,从不复制上游正文。
use crate::coordination::model::clean_metadata;
use crate::coordination::plan::{valid_hash, valid_id};
use crate::coordination::scheduling::ExecutionCapabilityRequirements;
use crate::coordination::work::{AcceptanceCriterion, ActionScope, ArtifactKind};
use crate::coordination::work_store::{CoordinationError, CoordinationResult};
use serde::{Deserialize, Serialize};

pub const MAX_EXECUTION_PAYLOAD_BYTES: usize = 32 * 1024;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionDependencyInput {
    pub dependency_id: String,
    pub spec_plan_revision: u64,
    pub upstream_work_item_id: String,
    pub acceptance_id: String,
    pub acceptance_generation: u64,
    pub artifact_id: Option<String>,
    pub artifact_kind: Option<ArtifactKind>,
    pub logical_name: Option<String>,
    pub artifact_revision: Option<u64>,
    pub artifact_hash: Option<String>,
    pub artifact_validity_revision: Option<u64>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionPayload {
    pub kaya_execution_payload: u8,
    pub work_item_id: String,
    pub project_id: String,
    pub plan_id: String,
    pub plan_revision: u64,
    pub approved_plan_hash: String,
    pub goal_summary: String,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    pub declared_write_scope: Vec<String>,
    pub required_resources: Vec<String>,
    pub action_scope: Vec<ActionScope>,
    pub dependencies: Vec<ExecutionDependencyInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleExecutionProvenance {
    pub rule_id: String,
    pub rule_revision: u64,
    pub rule_hash: String,
    pub policy_version: String,
    pub source_trigger_id: String,
    pub mandate_id: String,
    pub approved_target_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferredExecutionPayload {
    pub kaya_execution_payload: u8,
    pub work_item_id: String,
    pub project_id: String,
    pub provenance: RuleExecutionProvenance,
    pub goal_summary: String,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    pub declared_write_scope: Vec<String>,
    pub required_resources: Vec<String>,
    pub action_scope: Vec<ActionScope>,
}

pub fn validate_inferred_execution_payload(
    payload: &InferredExecutionPayload,
) -> CoordinationResult<()> {
    let invalid = || CoordinationError::InvalidWorkEntity("execution_payload");
    let provenance = &payload.provenance;
    if payload.kaya_execution_payload != 2
        || !valid_id(&provenance.rule_id)
        || !valid_id(&provenance.source_trigger_id)
        || !valid_id(&provenance.mandate_id)
        || !valid_hash(&provenance.rule_hash)
        || !valid_hash(&provenance.approved_target_hash)
        || crate::coordination::model::clean_policy_version(&provenance.policy_version).as_deref()
            != Some(&provenance.policy_version)
        || serde_json::to_vec(payload).map_err(|_| invalid())?.len() > MAX_EXECUTION_PAYLOAD_BYTES
    {
        return Err(invalid());
    }
    // 复用相同任务字段的结构/隐私校验；此临时值不会进入wire，也不表示计划授权。
    validate_execution_payload(&ExecutionPayload {
        kaya_execution_payload: 1,
        work_item_id: payload.work_item_id.clone(),
        project_id: payload.project_id.clone(),
        plan_id: provenance.rule_id.clone(),
        plan_revision: provenance.rule_revision,
        approved_plan_hash: provenance.rule_hash.clone(),
        goal_summary: payload.goal_summary.clone(),
        acceptance_criteria: payload.acceptance_criteria.clone(),
        declared_write_scope: payload.declared_write_scope.clone(),
        required_resources: payload.required_resources.clone(),
        action_scope: payload.action_scope.clone(),
        dependencies: vec![],
    })
}
pub fn validate_execution_payload(payload: &ExecutionPayload) -> CoordinationResult<()> {
    let invalid = || CoordinationError::InvalidWorkEntity("execution_payload");
    if payload.kaya_execution_payload != 1
        || !valid_id(&payload.work_item_id)
        || !valid_id(&payload.project_id)
        || !valid_id(&payload.plan_id)
        || payload.plan_revision == 0
        || !valid_hash(&payload.approved_plan_hash)
        || clean_metadata(&payload.goal_summary, 512).as_deref()
            != Some(payload.goal_summary.as_str())
        || payload.acceptance_criteria.is_empty()
        || payload.acceptance_criteria.len() > 32
        || payload.action_scope.is_empty()
        || payload.action_scope.len() > 32
        || payload.dependencies.len() > 128
        || serde_json::to_vec(payload).map_err(|_| invalid())?.len() > MAX_EXECUTION_PAYLOAD_BYTES
    {
        return Err(invalid());
    }
    for criterion in &payload.acceptance_criteria {
        if AcceptanceCriterion::new(&criterion.kind, &criterion.summary).as_ref() != Some(criterion)
        {
            return Err(invalid());
        }
    }
    for values in [&payload.declared_write_scope, &payload.required_resources] {
        if values.len() > 32
            || values
                .iter()
                .any(|value| clean_metadata(value, 256).as_deref() != Some(value.as_str()))
        {
            return Err(invalid());
        }
    }
    for input in &payload.dependencies {
        if !valid_id(&input.dependency_id)
            || !valid_id(&input.upstream_work_item_id)
            || !valid_id(&input.acceptance_id)
            || input.spec_plan_revision != payload.plan_revision
            || input.acceptance_generation == 0
            || input
                .logical_name
                .as_ref()
                .is_some_and(|value| clean_metadata(value, 256).as_deref() != Some(value.as_str()))
        {
            return Err(invalid());
        }
        if input.artifact_id.is_some() {
            if !input.artifact_id.as_deref().is_some_and(valid_id)
                || input.artifact_kind.is_none()
                || !input.artifact_hash.as_deref().is_some_and(valid_hash)
                || input.artifact_revision.is_none_or(|value| value == 0)
                || input
                    .artifact_validity_revision
                    .is_none_or(|value| value == 0)
            {
                return Err(invalid());
            }
        } else if input.artifact_kind.is_some()
            || input.logical_name.is_some()
            || input.artifact_hash.is_some()
            || input.artifact_revision.is_some()
            || input.artifact_validity_revision.is_some()
        {
            return Err(invalid());
        }
    }
    Ok(())
}
pub fn execution_body_is_safe(
    body: &str,
    requirements: Option<&ExecutionCapabilityRequirements>,
) -> bool {
    if body.len() > MAX_EXECUTION_PAYLOAD_BYTES {
        return false;
    }
    if body.contains("\"kaya_owner_continuation\"") {
        let Ok(payload) =
            serde_json::from_str::<super::owner_input::OwnerContinuationPayload>(body)
        else {
            return false;
        };
        return payload.valid()
            && requirements.is_some_and(|requirements| {
                payload.project_id == requirements.project_id
                    && payload
                        .action_scope
                        .iter()
                        .all(|action| requirements.action_scope.contains(action))
            });
    }
    if body.contains("\"kaya_execution_payload\"") {
        if let Ok(payload) = serde_json::from_str::<InferredExecutionPayload>(body) {
            return validate_inferred_execution_payload(&payload).is_ok()
                && requirements.is_some_and(|requirements| {
                    payload.project_id == requirements.project_id
                        && payload.action_scope == requirements.action_scope
                });
        }
        let Ok(payload) = serde_json::from_str::<ExecutionPayload>(body) else {
            return false;
        };
        validate_execution_payload(&payload).is_ok()
            && requirements.is_some_and(|requirements| {
                payload.project_id == requirements.project_id
                    && payload.action_scope == requirements.action_scope
            })
    } else {
        crate::llm::scrub::scrub_text(body, crate::llm::scrub::ScrubLevel::Strict).text == body
    }
}
