use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::coordination::model::{Activity, AgentInstanceKey, Fact, Presence};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizedRootKind {
    Directory,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizedRoot {
    pub root_id: String,
    pub path: PathBuf,
    pub kind: AuthorizedRootKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectAccessGrant {
    pub project_id: String,
    pub agent_id: String,
    pub include_user_config: bool,
    pub user_roots: Vec<AuthorizedRoot>,
    pub extra_roots: Vec<AuthorizedRoot>,
    pub granted_at: DateTime<Utc>,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKind {
    Skill,
    Subagent,
    Mcp,
    Rule,
    Tool,
    RuntimeControl,
    ModelCapability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityScope {
    Builtin,
    User,
    Project,
    Extra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityInvocation {
    Automatic,
    Manual,
    Disabled,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityAction {
    Read,
    Write,
    Execute,
    Network,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapabilityRequirement {
    ToolUse,
    ImageIn,
    Thinking,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityRestrictions {
    pub actions: BTreeSet<CapabilityAction>,
    pub model_capabilities: BTreeSet<ModelCapabilityRequirement>,
    pub unknown: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitySource {
    pub root_id: String,
    pub relative_path: String,
    pub content_hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilityDefinition {
    pub definition_id: String,
    pub agent_id: String,
    pub project_id: Option<String>,
    pub kind: CapabilityKind,
    pub name: String,
    pub scope: CapabilityScope,
    pub invocation: CapabilityInvocation,
    pub enabled: bool,
    pub restrictions: CapabilityRestrictions,
    pub source: CapabilitySource,
    pub observed_at: DateTime<Utc>,
    pub conflict: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectEdgeKind {
    Contains,
    DependsOn,
    WorktreeRelated,
    UserDefined,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEdge {
    pub from_project: String,
    pub to_project: String,
    pub kind: ProjectEdgeKind,
    pub source: String,
    pub confidence: crate::coordination::model::FactConfidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanDiagnostic {
    pub code: String,
    pub source: Option<CapabilitySource>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeclaredConfig {
    pub fields: BTreeMap<String, Fact<String>>,
    pub profiles: BTreeMap<String, BTreeMap<String, Fact<String>>>,
    pub coverage: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySnapshotState {
    Ready,
    Degraded,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilitySnapshot {
    pub project_id: String,
    pub agent_id: String,
    pub revision: u64,
    pub content_hash: String,
    pub definitions: Vec<CapabilityDefinition>,
    pub declared: DeclaredConfig,
    pub edges: Vec<ProjectEdge>,
    pub observed_at: DateTime<Utc>,
    pub stale_after: DateTime<Utc>,
    pub last_attempt_at: DateTime<Utc>,
    pub state: CapabilitySnapshotState,
    pub diagnostics: Vec<ScanDiagnostic>,
}

impl CapabilitySnapshot {
    pub fn is_current(&self, now: DateTime<Utc>) -> bool {
        self.state == CapabilitySnapshotState::Ready && self.stale_after > now
    }

    /// 内容身份只覆盖"声明了什么"，不覆盖"什么时候看到的"：两次扫描同一
    /// 组文件必须得到同一 revision，否则每次刷新都会被误判成内容变化。
    pub fn refresh_content_hash(&mut self) {
        let epoch = DateTime::<Utc>::from_timestamp(0, 0).expect("valid epoch");
        let mut definitions = self.definitions.clone();
        for definition in &mut definitions {
            definition.observed_at = epoch;
        }
        let mut declared = self.declared.clone();
        for fact in declared.fields.values_mut().chain(
            declared
                .profiles
                .values_mut()
                .flat_map(|fields| fields.values_mut()),
        ) {
            fact.observed_at = epoch;
            fact.stale_after = None;
        }
        self.content_hash = stable_hash(&(&definitions, &declared, &self.edges));
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredProject {
    pub project: crate::coordination::model::Project,
    pub observed_root: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilityScanOutcome {
    pub snapshot: CapabilitySnapshot,
    pub discovered_projects: Vec<DiscoveredProject>,
    pub root_kind: Option<crate::coordination::model::ProjectKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapability {
    pub canonical_id: String,
    pub aliases: BTreeSet<String>,
    pub tool_use: Option<bool>,
    pub image_in: Option<bool>,
    pub thinking: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilityCatalog {
    pub revision: String,
    pub models: Vec<ModelCapability>,
}

impl ModelCapabilityCatalog {
    pub fn refresh_revision(&mut self) {
        self.revision = stable_hash(&self.models);
    }

    pub fn canonical_model(&self, value: &str) -> Option<String> {
        self.matching_model(value)
            .map(|model| model.canonical_id.clone())
    }

    pub fn matching_model(&self, value: &str) -> Option<&ModelCapability> {
        let mut matches = self
            .models
            .iter()
            .filter(|model| model.aliases.contains(value));
        let first = matches.next()?;
        if matches.next().is_some() {
            None
        } else {
            Some(first)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityAvailability {
    Available,
    ManualOnly,
    Unavailable,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectiveCapability {
    pub definition: CapabilityDefinition,
    pub availability: CapabilityAvailability,
    pub reason_codes: Vec<String>,
    pub requires_confirmation: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectiveCapabilitySet {
    pub agent_instance_key: AgentInstanceKey,
    pub definition_revision: String,
    pub model_fact_revision: String,
    pub permission_fact_revision: String,
    pub health_fact_revision: String,
    pub evaluated_at: DateTime<Utc>,
    pub capabilities: Vec<EffectiveCapability>,
}

pub struct EffectiveCapabilityInput<'a> {
    pub instance: &'a AgentInstanceKey,
    pub presence: Presence,
    pub activity: Activity,
    pub snapshot: Option<&'a CapabilitySnapshot>,
    pub actual_model: Option<&'a Fact<String>>,
    pub actual_permission: Option<&'a Fact<String>>,
    pub model_catalog: &'a ModelCapabilityCatalog,
    pub now: DateTime<Utc>,
}

pub fn effective_capabilities(input: EffectiveCapabilityInput<'_>) -> EffectiveCapabilitySet {
    let mut capabilities = Vec::new();
    if let Some(snapshot) = input.snapshot {
        for definition in &snapshot.definitions {
            let mut availability = CapabilityAvailability::Available;
            let mut reasons = Vec::new();
            let mut requires_confirmation = false;
            let unknown = |reason: &str,
                           availability: &mut CapabilityAvailability,
                           reasons: &mut Vec<String>| {
                *availability = CapabilityAvailability::Unknown;
                reasons.push(reason.to_owned());
            };
            if !snapshot.is_current(input.now) {
                unknown("capability_snapshot_stale", &mut availability, &mut reasons);
            }
            if let Some(conflict) = &definition.conflict {
                availability = CapabilityAvailability::Unknown;
                reasons.push(conflict.clone());
            }
            if !definition.enabled || definition.invocation == CapabilityInvocation::Disabled {
                availability = CapabilityAvailability::Unavailable;
                reasons.push("disabled".into());
            }
            match input.presence {
                Presence::Exited => {
                    availability = CapabilityAvailability::Unavailable;
                    reasons.push("instance_exited".into());
                }
                Presence::Unknown => {
                    unknown("instance_health_unknown", &mut availability, &mut reasons);
                }
                Presence::Alive => {}
            }
            if definition.restrictions.unknown && availability == CapabilityAvailability::Available
            {
                unknown("restrictions_unknown", &mut availability, &mut reasons);
            }
            if definition.kind == CapabilityKind::Mcp
                && availability != CapabilityAvailability::Unavailable
            {
                unknown("mcp_runtime_unverified", &mut availability, &mut reasons);
            }
            if availability == CapabilityAvailability::Available {
                for action in &definition.restrictions.actions {
                    match permission_effect(
                        &definition.agent_id,
                        input.actual_permission.map(|fact| fact.value.as_str()),
                        *action,
                    ) {
                        PermissionEffect::Deny => {
                            availability = CapabilityAvailability::Unavailable;
                            reasons.push("permission_denied".into());
                        }
                        PermissionEffect::Ask => {
                            requires_confirmation = true;
                        }
                        PermissionEffect::Unknown => {
                            unknown("permission_unknown", &mut availability, &mut reasons);
                        }
                        PermissionEffect::Allow => {}
                    }
                }
            }
            if availability == CapabilityAvailability::Available
                && !definition.restrictions.model_capabilities.is_empty()
            {
                let model = input
                    .actual_model
                    .and_then(|fact| input.model_catalog.matching_model(&fact.value));
                let Some(model) = model else {
                    unknown("model_capability_unknown", &mut availability, &mut reasons);
                    capabilities.push(EffectiveCapability {
                        definition: definition.clone(),
                        availability,
                        reason_codes: reasons,
                        requires_confirmation,
                    });
                    continue;
                };
                let mut model_unknown = false;
                for requirement in &definition.restrictions.model_capabilities {
                    let supported = match requirement {
                        ModelCapabilityRequirement::ToolUse => model.tool_use,
                        ModelCapabilityRequirement::ImageIn => model.image_in,
                        ModelCapabilityRequirement::Thinking => model.thinking,
                    };
                    match supported {
                        Some(true) => {}
                        // 明确声明不支持才会判不可用;未声明不得当成 false。
                        Some(false) => {
                            availability = CapabilityAvailability::Unavailable;
                            reasons.push("model_capability_missing".into());
                        }
                        None => model_unknown = true,
                    }
                }
                if model_unknown && availability == CapabilityAvailability::Available {
                    unknown("model_capability_unknown", &mut availability, &mut reasons);
                }
            }
            if availability == CapabilityAvailability::Available {
                match definition.invocation {
                    CapabilityInvocation::Manual => {
                        availability = CapabilityAvailability::ManualOnly;
                        reasons.push("manual_invocation_only".into());
                    }
                    CapabilityInvocation::Unknown => {
                        unknown("invocation_unknown", &mut availability, &mut reasons);
                    }
                    CapabilityInvocation::Automatic | CapabilityInvocation::Disabled => {}
                }
            }
            capabilities.push(EffectiveCapability {
                definition: definition.clone(),
                availability,
                reason_codes: reasons,
                requires_confirmation,
            });
        }
    }
    EffectiveCapabilitySet {
        agent_instance_key: input.instance.clone(),
        definition_revision: input
            .snapshot
            .map(|snapshot| snapshot.content_hash.clone())
            .unwrap_or_default(),
        model_fact_revision: stable_hash(&input.actual_model),
        permission_fact_revision: stable_hash(&input.actual_permission),
        health_fact_revision: stable_hash(&(input.instance, input.presence, input.activity)),
        evaluated_at: input.now,
        capabilities,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionEffect {
    Allow,
    Ask,
    Deny,
    Unknown,
}

/// Ask仍由Agent原生确认处理,不代表Kaya能够代答;未知与Plan写权限均拒绝。
pub fn permission_supports_write(agent_id: &str, permission: &str) -> bool {
    matches!(
        permission_effect(agent_id, Some(permission), CapabilityAction::Write),
        PermissionEffect::Allow | PermissionEffect::Ask
    )
}

fn permission_effect(
    agent_id: &str,
    permission: Option<&str>,
    action: CapabilityAction,
) -> PermissionEffect {
    if action == CapabilityAction::Read {
        return PermissionEffect::Allow;
    }
    let Some(permission) = permission else {
        return PermissionEffect::Unknown;
    };
    let normalized = permission
        .trim()
        .to_lowercase()
        .replace(['_', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    match agent_id {
        "claude-code" => match normalized.as_str() {
            "plan" if matches!(action, CapabilityAction::Write | CapabilityAction::Execute) => {
                PermissionEffect::Deny
            }
            "accept edits" if action == CapabilityAction::Write => PermissionEffect::Allow,
            "auto" | "bypass permissions" => PermissionEffect::Allow,
            "manual" | "default" | "accept edits" | "plan" => PermissionEffect::Ask,
            _ => PermissionEffect::Unknown,
        },
        "kimi-code" => match normalized.as_str() {
            "never ask" | "yolo" => PermissionEffect::Allow,
            "manual" | "ask when needed" | "auto" => PermissionEffect::Ask,
            "plan" if matches!(action, CapabilityAction::Write | CapabilityAction::Execute) => {
                PermissionEffect::Deny
            }
            _ => PermissionEffect::Unknown,
        },
        "opencode" => match normalized.as_str() {
            "plan" if matches!(action, CapabilityAction::Write | CapabilityAction::Execute) => {
                PermissionEffect::Deny
            }
            "build" => PermissionEffect::Ask,
            "plan" => PermissionEffect::Unknown,
            _ => PermissionEffect::Unknown,
        },
        "codex" => match normalized.as_str() {
            "read only"
                if matches!(action, CapabilityAction::Write | CapabilityAction::Execute) =>
            {
                PermissionEffect::Deny
            }
            "auto" => PermissionEffect::Ask,
            _ => PermissionEffect::Unknown,
        },
        _ => PermissionEffect::Unknown,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigDriftStatus {
    Match,
    Mismatch,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigFieldDrift {
    pub field: String,
    pub declared: Option<Fact<String>>,
    pub expected: Option<Fact<String>>,
    pub actual: Option<Fact<String>>,
    pub declared_expected: ConfigDriftStatus,
    pub declared_actual: ConfigDriftStatus,
    pub expected_actual: ConfigDriftStatus,
}

pub fn config_field_drift(
    field: &str,
    declared: Option<Fact<String>>,
    expected: Option<Fact<String>>,
    actual: Option<Fact<String>>,
    model_catalog: &ModelCapabilityCatalog,
) -> ConfigFieldDrift {
    let compare = |left: &Option<Fact<String>>, right: &Option<Fact<String>>| match (left, right) {
        (Some(left), Some(right)) => {
            compare_config_values(field, &left.value, &right.value, model_catalog)
        }
        _ => ConfigDriftStatus::Unknown,
    };
    ConfigFieldDrift {
        field: field.to_owned(),
        declared_expected: compare(&declared, &expected),
        declared_actual: compare(&declared, &actual),
        expected_actual: compare(&expected, &actual),
        declared,
        expected,
        actual,
    }
}

fn compare_config_values(
    field: &str,
    left: &str,
    right: &str,
    model_catalog: &ModelCapabilityCatalog,
) -> ConfigDriftStatus {
    if field == "model" {
        if left == right {
            return ConfigDriftStatus::Match;
        }
        return match (
            model_catalog.canonical_model(left),
            model_catalog.canonical_model(right),
        ) {
            (Some(left), Some(right)) if left == right => ConfigDriftStatus::Match,
            (Some(_), Some(_)) => ConfigDriftStatus::Mismatch,
            _ => ConfigDriftStatus::Unknown,
        };
    }
    let normalize = |value: &str| {
        value
            .trim()
            .to_lowercase()
            .replace(['_', '-'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    if normalize(left) == normalize(right) {
        ConfigDriftStatus::Match
    } else {
        ConfigDriftStatus::Mismatch
    }
}

pub fn stable_hash<T: Serialize>(value: &T) -> String {
    let bytes =
        serde_json::to_vec(value).expect("coordination metadata serialization is infallible");
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::model::FactConfidence;

    fn fact(value: &str) -> Fact<String> {
        Fact {
            value: value.into(),
            source: "test".into(),
            observed_at: Utc::now(),
            generation: Some("g1".into()),
            confidence: FactConfidence::Verified,
            stale_after: None,
        }
    }

    fn definition() -> CapabilityDefinition {
        CapabilityDefinition {
            definition_id: "cap-1".into(),
            agent_id: "claude-code".into(),
            project_id: Some("prj-1".into()),
            kind: CapabilityKind::Skill,
            name: "edit-project".into(),
            scope: CapabilityScope::Project,
            invocation: CapabilityInvocation::Automatic,
            enabled: true,
            restrictions: CapabilityRestrictions {
                actions: BTreeSet::from([CapabilityAction::Write]),
                model_capabilities: BTreeSet::from([ModelCapabilityRequirement::ToolUse]),
                unknown: false,
            },
            source: CapabilitySource {
                root_id: "project".into(),
                relative_path: ".claude/skills/edit/SKILL.md".into(),
                content_hash: "hash".into(),
            },
            observed_at: Utc::now(),
            conflict: None,
        }
    }

    fn snapshot(definition: CapabilityDefinition) -> CapabilitySnapshot {
        let now = Utc::now();
        CapabilitySnapshot {
            project_id: "prj-1".into(),
            agent_id: "claude-code".into(),
            revision: 1,
            content_hash: "definitions-v1".into(),
            definitions: vec![definition],
            declared: DeclaredConfig::default(),
            edges: vec![],
            observed_at: now,
            stale_after: now + chrono::Duration::minutes(15),
            last_attempt_at: now,
            state: CapabilitySnapshotState::Ready,
            diagnostics: vec![],
        }
    }

    fn catalog() -> ModelCapabilityCatalog {
        ModelCapabilityCatalog {
            revision: "catalog-v1".into(),
            models: vec![ModelCapability {
                canonical_id: "p1:model-a".into(),
                aliases: BTreeSet::from(["model-a".into(), "kaya/a".into()]),
                tool_use: Some(true),
                image_in: Some(false),
                thinking: Some(true),
            }],
        }
    }

    #[test]
    fn plan_permission_blocks_write_capability() {
        let permission = fact("Plan");
        let model = fact("model-a");
        let instance = AgentInstanceKey {
            device_id: "d1".into(),
            pane_id: "p1".into(),
            agent_id: "claude-code".into(),
            generation: "g1".into(),
            native_session_id: None,
        };
        let result = effective_capabilities(EffectiveCapabilityInput {
            instance: &instance,
            presence: Presence::Alive,
            activity: Activity::Idle,
            snapshot: Some(&snapshot(definition())),
            actual_model: Some(&model),
            actual_permission: Some(&permission),
            model_catalog: &catalog(),
            now: Utc::now(),
        });
        assert_eq!(
            result.capabilities[0].availability,
            CapabilityAvailability::Unavailable
        );
        assert!(result.capabilities[0]
            .reason_codes
            .contains(&"permission_denied".into()));
    }

    #[test]
    fn undeclared_model_capability_is_unknown_not_available() {
        let mut definition = definition();
        definition.restrictions.actions.clear();
        definition.restrictions.model_capabilities =
            BTreeSet::from([ModelCapabilityRequirement::ToolUse]);
        let permission = fact("Auto");
        let model = fact("model-a");
        let mut catalog = catalog();
        catalog.models[0].tool_use = None;
        let instance = AgentInstanceKey {
            device_id: "d1".into(),
            pane_id: "p1".into(),
            agent_id: "claude-code".into(),
            generation: "g1".into(),
            native_session_id: None,
        };
        let result = effective_capabilities(EffectiveCapabilityInput {
            instance: &instance,
            presence: Presence::Alive,
            activity: Activity::Idle,
            snapshot: Some(&snapshot(definition)),
            actual_model: Some(&model),
            actual_permission: Some(&permission),
            model_catalog: &catalog,
            now: Utc::now(),
        });
        assert_eq!(
            result.capabilities[0].availability,
            CapabilityAvailability::Unknown
        );
        assert!(result.capabilities[0]
            .reason_codes
            .contains(&"model_capability_unknown".into()));
    }

    #[test]
    fn manual_only_is_not_disabled() {
        let mut definition = definition();
        definition.invocation = CapabilityInvocation::Manual;
        definition.restrictions.actions.clear();
        definition.restrictions.model_capabilities.clear();
        let permission = fact("Manual");
        let instance = AgentInstanceKey {
            device_id: "d1".into(),
            pane_id: "p1".into(),
            agent_id: "claude-code".into(),
            generation: "g1".into(),
            native_session_id: None,
        };
        let result = effective_capabilities(EffectiveCapabilityInput {
            instance: &instance,
            presence: Presence::Alive,
            activity: Activity::Idle,
            snapshot: Some(&snapshot(definition)),
            actual_model: None,
            actual_permission: Some(&permission),
            model_catalog: &catalog(),
            now: Utc::now(),
        });
        assert_eq!(
            result.capabilities[0].availability,
            CapabilityAvailability::ManualOnly
        );
    }

    #[test]
    fn stale_snapshot_and_ambiguous_model_fail_closed() {
        let mut snapshot = snapshot(definition());
        snapshot.stale_after = Utc::now();
        let permission = fact("Auto");
        let model = fact("duplicate");
        let mut catalog = catalog();
        catalog.models.push(ModelCapability {
            canonical_id: "p2:model-b".into(),
            aliases: BTreeSet::from(["duplicate".into()]),
            tool_use: Some(true),
            image_in: Some(true),
            thinking: Some(false),
        });
        catalog.models[0].aliases.insert("duplicate".into());
        let instance = AgentInstanceKey {
            device_id: "d1".into(),
            pane_id: "p1".into(),
            agent_id: "claude-code".into(),
            generation: "g1".into(),
            native_session_id: None,
        };
        let result = effective_capabilities(EffectiveCapabilityInput {
            instance: &instance,
            presence: Presence::Alive,
            activity: Activity::Idle,
            snapshot: Some(&snapshot),
            actual_model: Some(&model),
            actual_permission: Some(&permission),
            model_catalog: &catalog,
            now: Utc::now(),
        });
        assert_eq!(
            result.capabilities[0].availability,
            CapabilityAvailability::Unknown
        );
        assert!(result.capabilities[0]
            .reason_codes
            .contains(&"capability_snapshot_stale".into()));
    }

    #[test]
    fn model_alias_drift_uses_unique_catalog_identity() {
        let catalog = catalog();
        assert_eq!(
            config_field_drift(
                "model",
                Some(fact("model-a")),
                Some(fact("kaya/a")),
                None,
                &catalog,
            )
            .declared_expected,
            ConfigDriftStatus::Match
        );
        assert_eq!(
            config_field_drift(
                "model",
                Some(fact("unknown-a")),
                Some(fact("unknown-b")),
                None,
                &catalog
            )
            .declared_expected,
            ConfigDriftStatus::Unknown
        );
    }
}
