// 不可变计划内容与批准哈希。这里只验证结构,不授予任何执行权限。
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::coordination::capabilities::stable_hash;
use crate::coordination::model::{clean_metadata, AgentInstanceKey};
use crate::coordination::source::valid_bounded_identifier;
use crate::coordination::work::{AcceptanceCriterion, ActionScope};
use crate::coordination::work_graph::{validate_dag, DependencySpec};
use crate::coordination::work_store::{CoordinationError, CoordinationResult};

pub const MAX_PLAN_NODES: usize = 32;
pub const MAX_PLAN_DEPENDENCIES: usize = 128;
pub const MAX_PLAN_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Draft,
    Approved,
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanNode {
    pub work_item_id: String,
    pub project_id: String,
    pub goal_summary: String,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    pub target: Option<AgentInstanceKey>,
    pub required_capabilities: Vec<String>,
    pub declared_write_scope: Vec<String>,
    pub required_resources: Vec<String>,
    pub action_scope: Vec<ActionScope>,
    pub target_reason: String,
}

impl PlanNode {
    pub fn criteria_hash(&self) -> String {
        stable_hash(
            &self
                .acceptance_criteria
                .iter()
                .map(|criterion| criterion.hash.clone())
                .collect::<Vec<_>>(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanDraft {
    pub plan_id: Option<String>,
    pub expected_revision: Option<u64>,
    pub source_trigger_id: String,
    pub base_work_graph_revision: u64,
    pub policy_version: String,
    pub nodes: Vec<PlanNode>,
    pub dependencies: Vec<DependencySpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationPlan {
    pub plan_id: String,
    pub revision: u64,
    pub source_trigger_id: String,
    pub plan_hash: String,
    pub base_work_graph_revision: u64,
    pub policy_version: String,
    pub status: PlanStatus,
    pub nodes: Vec<PlanNode>,
    pub dependencies: Vec<DependencySpec>,
    pub approved_by: Option<String>,
    pub approved_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

impl PlanDraft {
    pub fn into_plan(
        self,
        plan_id: String,
        revision: u64,
        now: DateTime<Utc>,
    ) -> CoordinationResult<CoordinationPlan> {
        if self.plan_id.as_ref().is_some_and(|id| id != &plan_id) {
            return Err(invalid_plan());
        }
        let mut plan = CoordinationPlan {
            plan_id,
            revision,
            source_trigger_id: self.source_trigger_id,
            plan_hash: String::new(),
            base_work_graph_revision: self.base_work_graph_revision,
            policy_version: self.policy_version,
            status: PlanStatus::Draft,
            nodes: self.nodes,
            dependencies: self.dependencies,
            approved_by: None,
            approved_at: None,
            created_at: now,
        };
        plan.plan_hash = plan_hash(&plan)?;
        Ok(plan)
    }
}

fn invalid_plan() -> CoordinationError {
    CoordinationError::InvalidWorkEntity("plan_invalid")
}

pub(crate) fn valid_id(value: &str) -> bool {
    valid_bounded_identifier(value, 128)
        && (generated_identifier(value) || clean_metadata(value, 128).as_deref() == Some(value))
}

// typed 身份不是自由文本。只豁免本域确定的生成格式,不放宽通用scrub。
fn generated_identifier(value: &str) -> bool {
    // 迁移身份由稳定哈希生成；只豁免本域固定namespace与精确32位小写hex。
    if ["wi_mig_", "mnd_mig_", "as_mig_", "clm_mig_", "acc_mig_"]
        .iter()
        .any(|prefix| {
            value.strip_prefix(prefix).is_some_and(|suffix| {
                suffix.len() == 32
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
        })
    {
        return true;
    }
    if let Some((prefix, suffix)) = value.split_once('_') {
        // Settings 使用 crypto.randomUUID；只接受此 typed namespace 的标准小写格式。
        if prefix == "rule"
            && suffix.len() == 36
            && uuid::Uuid::parse_str(suffix).is_ok_and(|id| id.hyphenated().to_string() == suffix)
        {
            return true;
        }
        if [
            "prj", "plan", "wi", "work", "mnd", "as", "eff", "rsv", "trg", "dec", "ev", "evd",
            "acc", "artifact", "art", "clm", "cap", "dep", "tab", "rule",
        ]
        .contains(&prefix)
            && suffix.len() == 32
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return true;
        }
    }
    value.len() == 26
        && value.as_bytes()[0] <= b'7'
        && value
            .bytes()
            .all(|byte| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&byte))
}

pub(crate) fn valid_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn validate_plan_node(node: &PlanNode) -> CoordinationResult<()> {
    if !valid_id(&node.work_item_id)
        || !valid_id(&node.project_id)
        || clean_metadata(&node.goal_summary, 512).as_deref() != Some(&node.goal_summary)
        || clean_metadata(&node.target_reason, 512).as_deref() != Some(&node.target_reason)
        || node.acceptance_criteria.is_empty()
        || node.acceptance_criteria.len() > 32
        || node.action_scope.is_empty()
        || node.action_scope.len() > 32
    {
        return Err(invalid_plan());
    }
    for criterion in &node.acceptance_criteria {
        if AcceptanceCriterion::new(&criterion.kind, &criterion.summary).as_ref() != Some(criterion)
        {
            return Err(invalid_plan());
        }
    }
    for values in [
        &node.required_capabilities,
        &node.declared_write_scope,
        &node.required_resources,
    ] {
        if values.len() > 32
            || values
                .iter()
                .any(|value| clean_metadata(value, 256).as_deref() != Some(value))
        {
            return Err(invalid_plan());
        }
    }
    if let Some(target) = &node.target {
        if !target.has_required_identity()
            || [&target.device_id, &target.pane_id, &target.agent_id]
                .iter()
                .any(|value| !valid_id(value))
            || target
                .native_session_id
                .as_ref()
                .is_some_and(|value| !valid_id(value))
        {
            return Err(invalid_plan());
        }
    }
    Ok(())
}

pub fn plan_hash(plan: &CoordinationPlan) -> CoordinationResult<String> {
    if !valid_id(&plan.plan_id)
        || !valid_id(&plan.source_trigger_id)
        || plan.revision == 0
        || (!valid_hash(&plan.policy_version)
            && clean_metadata(&plan.policy_version, 64).as_deref() != Some(&plan.policy_version))
        || plan.nodes.is_empty()
        || plan.nodes.len() > MAX_PLAN_NODES
        || plan.dependencies.len() > MAX_PLAN_DEPENDENCIES
        || serde_json::to_vec(plan).map_err(|_| invalid_plan())?.len() > MAX_PLAN_BYTES
        || plan
            .dependencies
            .iter()
            .any(|spec| spec.plan_revision != plan.revision)
    {
        return Err(invalid_plan());
    }
    for node in &plan.nodes {
        validate_plan_node(node)?;
    }
    validate_dag(&plan.nodes, &plan.dependencies)?;
    let mut nodes = plan.nodes.clone();
    nodes.sort_by(|left, right| left.work_item_id.cmp(&right.work_item_id));
    for node in &mut nodes {
        for values in [
            &mut node.required_capabilities,
            &mut node.declared_write_scope,
            &mut node.required_resources,
        ] {
            values.sort();
            values.dedup();
        }
        node.action_scope.sort_by_key(|scope| match scope {
            ActionScope::Read => 0,
            ActionScope::Edit => 1,
            ActionScope::Dispatch => 2,
            ActionScope::Configure => 3,
        });
        node.action_scope.dedup();
        if let Some(target) = &mut node.target {
            target.native_session_id = None;
        }
    }
    let mut dependencies = plan.dependencies.clone();
    dependencies.sort_by(|left, right| left.dependency_id.cmp(&right.dependency_id));
    Ok(stable_hash(&(
        &plan.plan_id,
        plan.revision,
        &plan.source_trigger_id,
        plan.base_work_graph_revision,
        &plan.policy_version,
        nodes,
        dependencies,
    )))
}

pub fn validate_plan(plan: &CoordinationPlan) -> CoordinationResult<()> {
    if !valid_hash(&plan.plan_hash)
        || plan_hash(plan)? != plan.plan_hash
        || plan
            .approved_by
            .as_ref()
            .is_some_and(|value| !valid_id(value))
        || (plan.status == PlanStatus::Approved
            && (plan.approved_by.is_none() || plan.approved_at.is_none()))
        || (plan.status == PlanStatus::Draft
            && (plan.approved_by.is_some() || plan.approved_at.is_some()))
    {
        return Err(invalid_plan());
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::coordination::work::AcceptanceCriterion;
    use crate::coordination::work_graph::{DependencySpec, ResolutionPolicy};

    pub(crate) fn node(id: &str) -> PlanNode {
        PlanNode {
            work_item_id: id.into(),
            project_id: format!("project-{id}"),
            goal_summary: format!("完成 {id} 的契约变更"),
            acceptance_criteria: vec![AcceptanceCriterion::new("test", "契约测试通过").unwrap()],
            target: None,
            required_capabilities: vec!["edit".into()],
            declared_write_scope: vec!["src".into()],
            required_resources: vec![],
            action_scope: vec![ActionScope::Read, ActionScope::Edit, ActionScope::Dispatch],
            target_reason: "项目能力与任务匹配".into(),
        }
    }

    pub(crate) fn plan() -> CoordinationPlan {
        let a = node("a");
        let b = node("b");
        let dependency = DependencySpec {
            dependency_id: "dep-a-b".into(),
            plan_revision: 1,
            upstream_work_item_id: "a".into(),
            downstream_work_item_id: "b".into(),
            acceptance_criteria_hash: a.criteria_hash(),
            artifact_selector: None,
            resolution_policy: ResolutionPolicy::FirstValidOnly,
        };
        PlanDraft {
            plan_id: None,
            expected_revision: None,
            source_trigger_id: "trigger-1".into(),
            base_work_graph_revision: 7,
            policy_version: "policy-1".into(),
            nodes: vec![a, b],
            dependencies: vec![dependency],
        }
        .into_plan("plan-1".into(), 1, Utc::now())
        .unwrap()
    }

    #[test]
    fn ui_uuid_rule_and_generated_evidence_ids_have_typed_namespaces() {
        for id in [
            "rule_a1714a7b-6c54-418e-a31c-4b97c9c0ec53",
            "rule_a1714a7b6c54418ea31c4b97c9c0ec53",
            "evd_a1714a7b6c54418ea31c4b97c9c0ec53",
        ] {
            assert!(valid_id(id), "typed identity rejected: {id}");
        }
        for id in [
            "sk-proj-abcdefghijklmnopqrstuvwxyz01234567890123456789",
            "rule_sk-proj-abcdefghijklmnopqrstuvwxyz01234567890123456789",
            "rule_a1714a7b-6c54-418e-a31c-4b97c9c0ec5z",
        ] {
            assert!(!valid_id(id));
        }
    }

    #[test]
    fn migrated_work_ids_are_typed_only_in_fixed_generated_namespaces() {
        let id = "wi_mig_18808203735205471880820373520547";
        assert!(valid_id(id));
        assert!(generated_identifier(id));
        assert_eq!(
            clean_metadata("1880820373520547", 128).as_deref(),
            Some("[REDACTED:credit-card]")
        );
        assert!(!generated_identifier(
            "wi_mig_1880820373520547188082037352054z"
        ));
        assert!(!generated_identifier(
            "arbitrary_mig_18808203735205471880820373520547"
        ));
    }

    #[test]
    fn generated_coordination_identities_and_policy_hashes_are_valid_metadata() {
        let mut value = plan();
        value.plan_id = "plan_abcdef0123456789abcdef0123456789".into();
        value.nodes[0].project_id = "prj_abcdef0123456789abcdef0123456789".into();
        value.policy_version = stable_hash(&"policy-v1");
        assert!(plan_hash(&value).is_ok());
        assert!(!valid_id(
            "sk-proj-abcdefghijklmnopqrstuvwxyz01234567890123456789"
        ));
    }

    #[test]
    fn native_generation_is_typed_metadata_only_in_the_target_slot() {
        let generation = "70885:1880820373520547";
        assert!(
            !valid_id(generation),
            "ordinary IDs must retain Strict scrub"
        );
        let mut value = node("native-target");
        value.target = Some(AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "claude-code".into(),
            generation: generation.into(),
            native_session_id: None,
        });
        validate_plan_node(&value).unwrap();
    }

    #[test]
    fn node_criteria_hash_matches_existing_work_item_contract() {
        let node = node("a");
        let criterion_hashes: Vec<_> = node
            .acceptance_criteria
            .iter()
            .map(|criterion| criterion.hash.clone())
            .collect();
        assert_eq!(node.criteria_hash(), stable_hash(&criterion_hashes));
    }

    #[test]
    fn plan_hash_canonical_and_covers_authority_fields() {
        let original = plan();
        let mut reordered = original.clone();
        reordered.nodes.reverse();
        reordered.nodes[0].action_scope.reverse();
        reordered.created_at += chrono::Duration::seconds(20);
        reordered.approved_by = Some("local-user".into());
        reordered.approved_at = Some(Utc::now());
        reordered.status = PlanStatus::Approved;
        assert_eq!(
            plan_hash(&original).unwrap(),
            plan_hash(&reordered).unwrap()
        );
        for field in 0..6 {
            let mut changed = original.clone();
            match field {
                0 => changed.policy_version = "policy-2".into(),
                1 => changed.base_work_graph_revision += 1,
                2 => changed.nodes[0].declared_write_scope.push("tests".into()),
                3 => changed.nodes[0].goal_summary = "增加另一项任务".into(),
                4 => {
                    changed.dependencies[0].artifact_selector =
                        Some(crate::coordination::work_graph::ArtifactSelector {
                            kind: crate::coordination::work::ArtifactKind::Schema,
                            logical_name: Some("api".into()),
                        })
                }
                _ => {
                    changed.nodes[0].target = Some(AgentInstanceKey {
                        device_id: "device-a".into(),
                        pane_id: "pane-a".into(),
                        agent_id: "claude-code".into(),
                        generation: "42:1".into(),
                        native_session_id: None,
                    })
                }
            }
            assert_ne!(plan_hash(&original).unwrap(), plan_hash(&changed).unwrap());
        }
    }

    #[test]
    fn native_session_fact_does_not_change_approved_target_identity() {
        let mut original = plan();
        original.nodes[0].target = Some(AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-a".into(),
            agent_id: "claude-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        });
        let mut changed = original.clone();
        changed.nodes[0].target.as_mut().unwrap().native_session_id = Some("native-later".into());
        assert_eq!(plan_hash(&original).unwrap(), plan_hash(&changed).unwrap());
    }

    #[test]
    fn plan_validation_rejects_tampered_hash_secret_and_bounds() {
        let mut value = plan();
        assert!(validate_plan(&value).is_ok());
        value.plan_hash = "0".repeat(64);
        assert!(validate_plan(&value).is_err());
        let mut value = plan();
        value.nodes[0].goal_summary =
            "secret=sk-proj-abcdefghijklmnopqrstuvwxyz01234567890123456789".into();
        assert!(validate_plan(&value).is_err());
        let mut value = plan();
        value.nodes = (0..33).map(|i| node(&format!("node-{i}"))).collect();
        assert!(plan_hash(&value).is_err());
    }

    #[test]
    fn plan_rejects_criteria_or_dependency_hash_mismatch() {
        let mut value = plan();
        value.nodes[0].acceptance_criteria[0].hash = "0".repeat(64);
        assert!(plan_hash(&value).is_err());
        let mut value = plan();
        value.dependencies[0].acceptance_criteria_hash = "0".repeat(64);
        assert!(plan_hash(&value).is_err());
    }
}
