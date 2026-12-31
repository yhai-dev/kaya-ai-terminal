// 受控主动性只接受 typed 范围；规则不是执行自然语言或 shell 的入口。
use crate::coordination::capabilities::stable_hash;
use crate::coordination::model::clean_metadata;
use crate::coordination::source::valid_bounded_identifier;
use crate::coordination::work::{AcceptanceCriterion, ActionScope};
use crate::coordination::work_store::{CoordinationError, CoordinationResult};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const DEFAULT_INTERVAL_MS: u64 = 900_000;
pub const MIN_INTERVAL_MS: u64 = 60_000;
pub const MAX_INTERVAL_MS: u64 = 86_400_000;
pub const MAX_PROACTIVE_RULES: usize = 64;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProactivityMode {
    Off,
    #[default]
    Observe,
    Auto,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeculationMode {
    ReadOnly,
    IsolatedWorktree,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerClass {
    AgentProgress,
    TaskReady,
    ProjectEvidence,
    Scheduled,
    ExternalPr,
    ExternalCi,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProactiveRule {
    pub rule_id: String,
    pub revision: u64,
    pub enabled: bool,
    pub summary: String,
    pub rule_hash: String,
    pub trigger_classes: Vec<TriggerClass>,
    pub source_ids: Vec<String>,
    pub project_scope: Vec<String>,
    pub action_scope: Vec<ActionScope>,
    pub resource_scope: Vec<String>,
    pub speculation: SpeculationMode,
    pub max_active_work: u32,
    pub cooldown_ms: u64,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProactivityPolicy {
    pub revision: u64,
    pub mode: ProactivityMode,
    pub rules: Vec<ProactiveRule>,
    pub policy_version: String,
    pub stall_after_ms: u64,
    pub watchdog_enabled: bool,
    pub watchdog_cooldown_ms: u64,
}
impl Default for ProactivityPolicy {
    fn default() -> Self {
        let mut policy = Self {
            revision: 0,
            mode: ProactivityMode::Observe,
            rules: vec![],
            policy_version: String::new(),
            stall_after_ms: DEFAULT_INTERVAL_MS,
            watchdog_enabled: false,
            watchdog_cooldown_ms: DEFAULT_INTERVAL_MS,
        };
        policy.policy_version = policy_version(&policy, &[]);
        policy
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationDecision {
    WouldAccept,
    Blocked,
    Ignored,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProactiveObservation {
    pub observation_id: String,
    pub trigger_id: String,
    pub rule_id: String,
    pub rule_revision: u64,
    pub policy_version: String,
    pub decision: ObservationDecision,
    pub reason_code: String,
    pub proposed_goal_summary: Option<String>,
    pub created_at: DateTime<Utc>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProactiveTrigger {
    pub source_id: String,
    pub trigger_class: TriggerClass,
    pub project_id: String,
    pub verified_local_source: bool,
    pub verified_external_source: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleMatch {
    None,
    Unique { rule_id: String, revision: u64 },
    Ambiguous,
}

/// 本机用户书面规则是固定目标来源；外部正文/终端摘要从不充当任务目标。
pub(crate) fn fixed_rule_proposal(
    rule: &ProactiveRule,
    project_id: String,
    target: Option<crate::coordination::model::AgentInstanceKey>,
) -> crate::coordination::plan::PlanNode {
    crate::coordination::plan::PlanNode {
        work_item_id: "rule-goal".into(),
        project_id,
        goal_summary: rule.summary.clone(),
        acceptance_criteria: rule.acceptance_criteria.clone(),
        target,
        required_capabilities: vec![],
        declared_write_scope: if rule.action_scope.contains(&ActionScope::Edit) {
            rule.resource_scope.clone()
        } else {
            vec![]
        },
        required_resources: rule.resource_scope.clone(),
        action_scope: rule.action_scope.clone(),
        target_reason: "explicit_rule_goal".into(),
    }
}

pub fn valid_interval(ms: u64) -> bool {
    (MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&ms)
}
fn invalid() -> CoordinationError {
    CoordinationError::InvalidWorkEntity("proactive_rule")
}
pub fn validate_rule(rule: &ProactiveRule) -> CoordinationResult<()> {
    if !crate::coordination::plan::valid_id(&rule.rule_id)
        || rule.revision == 0
        || rule.revision > i64::MAX as u64
        || clean_metadata(&rule.summary, 512).as_deref() != Some(rule.summary.as_str())
        || !valid_bounded_identifier(&rule.created_by, 128)
        || !(1..=4).contains(&rule.max_active_work)
        || !valid_interval(rule.cooldown_ms)
        || rule.project_scope.is_empty()
        || rule.trigger_classes.is_empty()
        || rule.action_scope.is_empty()
        || rule.trigger_classes.len() > 32
        || rule.action_scope.len() > 32
        || rule.acceptance_criteria.is_empty()
        || rule.acceptance_criteria.len() > 32
    {
        return Err(invalid());
    }
    for scope in [&rule.source_ids, &rule.project_scope] {
        if scope.len() > 32
            || scope
                .iter()
                .any(|id| !crate::coordination::plan::valid_id(id))
        {
            return Err(invalid());
        }
    }
    if rule.resource_scope.len() > 32
        || rule.resource_scope.iter().any(|resource| {
            !valid_bounded_identifier(resource, 128)
                || clean_metadata(resource, 128).as_deref() != Some(resource.as_str())
        })
    {
        return Err(invalid());
    }
    for criterion in &rule.acceptance_criteria {
        if AcceptanceCriterion::new(&criterion.kind, &criterion.summary).as_ref() != Some(criterion)
        {
            return Err(invalid());
        }
    }
    if serde_json::to_vec(rule).map_err(|_| invalid())?.len() > 16 * 1024 {
        return Err(invalid());
    }
    Ok(())
}
pub fn rule_hash(rule: &ProactiveRule) -> CoordinationResult<String> {
    validate_rule(rule)?;
    let mut value = serde_json::to_value(rule).map_err(|_| invalid())?;
    let object = value.as_object_mut().ok_or_else(invalid)?;
    for key in ["rule_hash", "created_by", "created_at"] {
        object.remove(key);
    }
    for key in [
        "source_ids",
        "project_scope",
        "action_scope",
        "resource_scope",
        "trigger_classes",
        "acceptance_criteria",
    ] {
        if let Some(values) = object.get_mut(key).and_then(|v| v.as_array_mut()) {
            values.sort_by_key(|v| v.to_string());
            values.dedup();
        }
    }
    Ok(stable_hash(&value))
}
pub fn policy_version(policy: &ProactivityPolicy, projects: &[(String, u64)]) -> String {
    let mut rules = policy
        .rules
        .iter()
        .filter(|r| r.enabled)
        .map(|r| (&r.rule_id, r.revision, &r.rule_hash))
        .collect::<Vec<_>>();
    rules.sort();
    let mut projects = projects.to_vec();
    projects.sort();
    // 第 4 项保留历史 `0u64` 占位字段，确保纯本机策略升级前后 `policy_version` 哈希逐字节一致。
    stable_hash(&(
        policy.mode,
        rules,
        projects,
        0u64,
        policy.stall_after_ms,
        policy.watchdog_enabled,
        policy.watchdog_cooldown_ms,
    ))
}
pub fn match_rules(event: &ProactiveTrigger, policy: &ProactivityPolicy) -> RuleMatch {
    let matches = policy
        .rules
        .iter()
        .filter(|rule| {
            rule.enabled
                && validate_rule(rule).is_ok()
                && rule_hash(rule).ok().as_deref() == Some(rule.rule_hash.as_str())
                && rule.project_scope.contains(&event.project_id)
                && rule.trigger_classes.contains(&event.trigger_class)
                && if rule.source_ids.is_empty() {
                    event.verified_local_source
                        && !matches!(
                            event.trigger_class,
                            TriggerClass::ExternalPr | TriggerClass::ExternalCi
                        )
                } else {
                    (event.verified_local_source || event.verified_external_source)
                        && rule.source_ids.contains(&event.source_id)
                }
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => RuleMatch::None,
        [rule] => RuleMatch::Unique {
            rule_id: rule.rule_id.clone(),
            revision: rule.revision,
        },
        _ => RuleMatch::Ambiguous,
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyUpdateCommand {
    pub expected_revision: u64,
    pub mode: ProactivityMode,
    pub stall_after_ms: u64,
    pub watchdog_enabled: bool,
    pub watchdog_cooldown_ms: u64,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleUpdateCommand {
    pub expected_policy_revision: u64,
    pub expected_rule_revision: Option<u64>,
    pub rule: ProactiveRule,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    pub(crate) fn rule() -> ProactiveRule {
        let mut rule = ProactiveRule {
            rule_id: "rule-1".into(),
            revision: 1,
            enabled: true,
            summary: "只读核对项目证据".into(),
            rule_hash: String::new(),
            trigger_classes: vec![TriggerClass::ProjectEvidence],
            source_ids: vec![],
            project_scope: vec!["project-1".into()],
            action_scope: vec![ActionScope::Read, ActionScope::Dispatch],
            resource_scope: vec!["src".into()],
            speculation: SpeculationMode::ReadOnly,
            max_active_work: 1,
            cooldown_ms: DEFAULT_INTERVAL_MS,
            acceptance_criteria: vec![AcceptanceCriterion::new("test", "报告检查结果").unwrap()],
            created_by: "local-user".into(),
            created_at: Utc::now(),
        };
        rule.rule_hash = rule_hash(&rule).unwrap();
        rule
    }
    pub(crate) fn trigger() -> ProactiveTrigger {
        ProactiveTrigger {
            source_id: "pty:local".into(),
            trigger_class: TriggerClass::ProjectEvidence,
            project_id: "project-1".into(),
            verified_local_source: true,
            verified_external_source: false,
        }
    }
    #[test]
    fn defaults_are_observe_empty_and_watchdog_off() {
        let policy = ProactivityPolicy::default();
        assert_eq!(policy.mode, ProactivityMode::Observe);
        assert!(policy.rules.is_empty());
        assert!(!policy.watchdog_enabled);
    }
    #[test]
    fn rule_identity_rejects_secret_shaped_ids() {
        for id in [
            "sk-proj-abcdefghijklmnopqrstuvwxyz01234567890123456789",
            "rule_sk-proj-abcdefghijklmnopqrstuvwxyz01234567890123456789",
        ] {
            let mut value = rule();
            value.rule_id = id.into();
            assert!(
                validate_rule(&value).is_err(),
                "secret-shaped rule identity must not be stored"
            );
        }
    }

    #[test]
    fn rule_bounds_and_scope_are_not_optional() {
        assert!(validate_rule(&rule()).is_ok());
        for field in 0..5 {
            let mut value = rule();
            match field {
                0 => value.project_scope.clear(),
                1 => value.trigger_classes.clear(),
                2 => value.action_scope.clear(),
                3 => value.max_active_work = 5,
                _ => value.cooldown_ms = 1,
            }
            assert!(validate_rule(&value).is_err());
        }
    }
    #[test]
    fn ambiguous_rules_do_not_union_scope_or_trust_external_by_default() {
        let mut policy = ProactivityPolicy::default();
        policy.rules.push(rule());
        assert!(matches!(
            match_rules(&trigger(), &policy),
            RuleMatch::Unique { .. }
        ));
        let mut external = trigger();
        external.verified_local_source = false;
        external.verified_external_source = true;
        assert_eq!(match_rules(&external, &policy), RuleMatch::None);
        let mut second = rule();
        second.rule_id = "rule-2".into();
        second.resource_scope = vec!["tests".into()];
        second.rule_hash = rule_hash(&second).unwrap();
        policy.rules.push(second);
        assert_eq!(match_rules(&trigger(), &policy), RuleMatch::Ambiguous);
    }
    #[test]
    fn hash_is_canonical_and_policy_changes_with_authority() {
        let original = rule();
        let mut reordered = original.clone();
        reordered.action_scope.reverse();
        reordered.created_at += chrono::Duration::seconds(1);
        assert_eq!(
            rule_hash(&original).unwrap(),
            rule_hash(&reordered).unwrap()
        );
        let mut policy = ProactivityPolicy::default();
        policy.rules.push(original);
        let version = policy_version(&policy, &[("project-1".into(), 1)]);
        assert_ne!(version, policy_version(&policy, &[("project-1".into(), 2)]));
        policy.mode = ProactivityMode::Auto;
        assert_ne!(version, policy_version(&policy, &[("project-1".into(), 1)]));
    }
    #[test]
    fn generated_project_identity_is_not_free_text_or_a_secret() {
        let mut value = rule();
        value.project_scope = vec!["prj_0f9ac61e2a474b9881d34ae7648f011c".into()];
        assert!(validate_rule(&value).is_ok());
        value.project_scope = vec!["sk-proj-abcdefghijklmnopqrstuvwxyz01234567890123456789".into()];
        assert!(validate_rule(&value).is_err());
    }
    #[test]
    fn policy_version_matches_pre_upgrade_pure_local_hash_shape() {
        let mut policy = ProactivityPolicy::default();
        assert_eq!(
            policy.policy_version,
            stable_hash(&(
                ProactivityMode::Observe,
                Vec::<(&String, u64, &String)>::new(),
                Vec::<(String, u64)>::new(),
                0u64,
                policy.stall_after_ms,
                policy.watchdog_enabled,
                policy.watchdog_cooldown_ms,
            ))
        );

        let r = rule();
        policy.mode = ProactivityMode::Auto;
        policy.rules.push(r.clone());
        let projects = vec![("project-1".to_string(), 3u64)];
        let legacy_hash = stable_hash(&(
            policy.mode,
            vec![(&r.rule_id, r.revision, &r.rule_hash)],
            projects.clone(),
            0u64,
            policy.stall_after_ms,
            policy.watchdog_enabled,
            policy.watchdog_cooldown_ms,
        ));
        assert_eq!(policy_version(&policy, &projects), legacy_hash);
    }
}
