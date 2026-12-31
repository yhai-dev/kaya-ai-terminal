// 计划依赖契约与首次解析的固定输入。不得读取浮动 current_acceptance。
use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::coordination::capabilities::stable_hash;
use crate::coordination::model::clean_metadata;
use crate::coordination::plan::{
    valid_hash, valid_id, PlanNode, MAX_PLAN_DEPENDENCIES, MAX_PLAN_NODES,
};
use crate::coordination::work::{
    AcceptanceRecord, AcceptanceStatus, Artifact, ArtifactKind, ArtifactValidity,
};
use crate::coordination::work_store::{CoordinationError, CoordinationResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionPolicy {
    FirstValidOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactSelector {
    pub kind: ArtifactKind,
    pub logical_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependencySpec {
    pub dependency_id: String,
    pub plan_revision: u64,
    pub upstream_work_item_id: String,
    pub downstream_work_item_id: String,
    pub acceptance_criteria_hash: String,
    pub artifact_selector: Option<ArtifactSelector>,
    pub resolution_policy: ResolutionPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingState {
    Unresolved,
    Resolved,
    Invalidated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependencyBinding {
    pub dependency_id: String,
    pub spec_plan_revision: u64,
    pub upstream_work_item_id: String,
    pub state: BindingState,
    pub acceptance_id: Option<String>,
    pub acceptance_generation: Option<u64>,
    pub artifact_id: Option<String>,
    pub artifact_hash: Option<String>,
    pub artifact_revision: Option<u64>,
    pub artifact_validity_revision: Option<u64>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub revision: u64,
}

impl DependencyBinding {
    pub fn unresolved(spec: &DependencySpec) -> Self {
        Self {
            dependency_id: spec.dependency_id.clone(),
            spec_plan_revision: spec.plan_revision,
            upstream_work_item_id: spec.upstream_work_item_id.clone(),
            state: BindingState::Unresolved,
            acceptance_id: None,
            acceptance_generation: None,
            artifact_id: None,
            artifact_hash: None,
            artifact_revision: None,
            artifact_validity_revision: None,
            resolved_at: None,
            revision: 1,
        }
    }
}

fn graph_error(reason: &'static str) -> CoordinationError {
    CoordinationError::InvalidWorkEntity(reason)
}

fn validate_spec(spec: &DependencySpec) -> CoordinationResult<()> {
    if !valid_id(&spec.dependency_id)
        || !valid_id(&spec.upstream_work_item_id)
        || !valid_id(&spec.downstream_work_item_id)
        || spec.plan_revision == 0
        || spec.upstream_work_item_id == spec.downstream_work_item_id
        || !valid_hash(&spec.acceptance_criteria_hash)
        || spec.artifact_selector.as_ref().is_some_and(|selector| {
            selector
                .logical_name
                .as_ref()
                .is_some_and(|name| clean_metadata(name, 256).as_deref() != Some(name))
        })
    {
        return Err(graph_error("plan_invalid"));
    }
    Ok(())
}

pub fn validate_dag(
    nodes: &[PlanNode],
    specs: &[DependencySpec],
) -> CoordinationResult<Vec<String>> {
    if nodes.is_empty() || nodes.len() > MAX_PLAN_NODES || specs.len() > MAX_PLAN_DEPENDENCIES {
        return Err(graph_error("plan_invalid"));
    }
    let mut indegree = BTreeMap::new();
    let mut outgoing: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for node in nodes {
        if !valid_id(&node.work_item_id)
            || indegree
                .insert(node.work_item_id.as_str(), 0usize)
                .is_some()
        {
            return Err(graph_error("plan_invalid"));
        }
    }
    let mut ids = BTreeSet::new();
    for spec in specs {
        validate_spec(spec)?;
        if !ids.insert(spec.dependency_id.as_str())
            || !indegree.contains_key(spec.upstream_work_item_id.as_str())
        {
            return Err(graph_error("plan_invalid"));
        }
        let upstream = nodes
            .iter()
            .find(|node| node.work_item_id == spec.upstream_work_item_id)
            .unwrap();
        if upstream.criteria_hash() != spec.acceptance_criteria_hash {
            return Err(graph_error("plan_invalid"));
        }
        let degree = indegree
            .get_mut(spec.downstream_work_item_id.as_str())
            .ok_or(graph_error("plan_invalid"))?;
        *degree += 1;
        outgoing
            .entry(spec.upstream_work_item_id.as_str())
            .or_default()
            .push(spec.downstream_work_item_id.as_str());
    }
    let mut ready: BTreeSet<&str> = indegree
        .iter()
        .filter_map(|(&id, &degree)| (degree == 0).then_some(id))
        .collect();
    let mut order = Vec::with_capacity(nodes.len());
    while let Some(id) = ready.pop_first() {
        order.push(id.to_owned());
        if let Some(children) = outgoing.get(id) {
            for child in children {
                let degree = indegree.get_mut(child).unwrap();
                *degree -= 1;
                if *degree == 0 {
                    ready.insert(child);
                }
            }
        }
    }
    if order.len() != nodes.len() {
        return Err(graph_error("plan_invalid"));
    }
    Ok(order)
}

fn artifact_for_acceptance<'a>(
    spec: &DependencySpec,
    acceptance: &AcceptanceRecord,
    artifacts: &'a [Artifact],
) -> CoordinationResult<Option<&'a Artifact>> {
    let Some(selector) = &spec.artifact_selector else {
        return Ok(None);
    };
    let mut matches = Vec::new();
    for reference in &acceptance.artifacts {
        if reference.kind != selector.kind || reference.logical_name != selector.logical_name {
            continue;
        }
        let registered: Vec<_> = artifacts
            .iter()
            .filter(|artifact| artifact.artifact_id == reference.artifact_id)
            .collect();
        if registered.len() != 1 {
            continue;
        }
        let artifact = registered[0];
        if artifact.kind == reference.kind
            && artifact.logical_name == reference.logical_name
            && artifact.revision == reference.revision
            && artifact.content_hash == reference.content_hash
            && artifact.validity == ArtifactValidity::Valid
            && artifact.validity_revision > 0
            && artifact.content_hash.as_deref().is_some_and(valid_hash)
        {
            matches.push(artifact);
        }
    }
    match matches.len() {
        0 => Err(graph_error("dependency_unresolved")),
        1 => Ok(matches.pop()),
        _ => Err(graph_error("dependency_ambiguous")),
    }
}

fn acceptance_matches(spec: &DependencySpec, record: &AcceptanceRecord) -> bool {
    record.work_item_id == spec.upstream_work_item_id
        && record.criteria_hash == spec.acceptance_criteria_hash
        && record.status == AcceptanceStatus::Valid
        && record.generation > 0
        && valid_id(&record.acceptance_id)
}

pub fn resolve_first_valid(
    spec: &DependencySpec,
    acceptances: &[AcceptanceRecord],
    artifacts: &[Artifact],
) -> CoordinationResult<DependencyBinding> {
    validate_spec(spec)?;
    let mut candidates = Vec::new();
    for acceptance in acceptances
        .iter()
        .filter(|record| acceptance_matches(spec, record))
    {
        match artifact_for_acceptance(spec, acceptance, artifacts) {
            Ok(artifact) => candidates.push((acceptance, artifact)),
            Err(CoordinationError::InvalidWorkEntity("dependency_unresolved")) => (),
            Err(error) => return Err(error),
        }
    }
    if candidates.len() != 1 {
        return Err(graph_error(if candidates.is_empty() {
            "dependency_unresolved"
        } else {
            "dependency_ambiguous"
        }));
    }
    let (acceptance, artifact) = candidates.pop().unwrap();
    let mut binding = DependencyBinding::unresolved(spec);
    binding.state = BindingState::Resolved;
    binding.acceptance_id = Some(acceptance.acceptance_id.clone());
    binding.acceptance_generation = Some(acceptance.generation);
    if let Some(artifact) = artifact {
        binding.artifact_id = Some(artifact.artifact_id.clone());
        binding.artifact_hash = artifact.content_hash.clone();
        binding.artifact_revision = Some(artifact.revision);
        binding.artifact_validity_revision = Some(artifact.validity_revision);
    }
    binding.resolved_at = Some(Utc::now());
    binding.revision = 2;
    Ok(binding)
}

fn validate_binding_shape(
    spec: &DependencySpec,
    binding: &DependencyBinding,
) -> CoordinationResult<()> {
    validate_spec(spec)?;
    if binding.state != BindingState::Resolved
        || binding.dependency_id != spec.dependency_id
        || binding.spec_plan_revision != spec.plan_revision
        || binding.upstream_work_item_id != spec.upstream_work_item_id
        || !binding.acceptance_id.as_deref().is_some_and(valid_id)
        || binding.acceptance_generation.is_none_or(|value| value == 0)
        || binding.resolved_at.is_none()
        || binding.revision == 0
    {
        return Err(graph_error("dependency_unresolved"));
    }
    let artifact_values = [
        binding.artifact_id.is_some(),
        binding.artifact_hash.is_some(),
        binding.artifact_revision.is_some(),
        binding.artifact_validity_revision.is_some(),
    ];
    if spec.artifact_selector.is_some() {
        if !artifact_values.iter().all(|value| *value)
            || !binding.artifact_id.as_deref().is_some_and(valid_id)
            || !binding.artifact_hash.as_deref().is_some_and(valid_hash)
            || binding.artifact_revision.is_none_or(|value| value == 0)
            || binding
                .artifact_validity_revision
                .is_none_or(|value| value == 0)
        {
            return Err(graph_error("dependency_unresolved"));
        }
    } else if artifact_values.iter().any(|value| *value) {
        return Err(graph_error("dependency_invalidated"));
    }
    Ok(())
}

pub fn validate_binding(
    spec: &DependencySpec,
    binding: &DependencyBinding,
    acceptances: &[AcceptanceRecord],
    artifacts: &[Artifact],
) -> CoordinationResult<()> {
    validate_binding_shape(spec, binding)?;
    let matches: Vec<_> = acceptances
        .iter()
        .filter(|record| {
            Some(record.acceptance_id.as_str()) == binding.acceptance_id.as_deref()
                && Some(record.generation) == binding.acceptance_generation
                && acceptance_matches(spec, record)
        })
        .collect();
    if matches.len() != 1 {
        return Err(graph_error("dependency_invalidated"));
    }
    let artifact = artifact_for_acceptance(spec, matches[0], artifacts)?;
    if let Some(artifact) = artifact {
        if Some(artifact.artifact_id.as_str()) != binding.artifact_id.as_deref()
            || artifact.content_hash != binding.artifact_hash
            || Some(artifact.revision) != binding.artifact_revision
            || Some(artifact.validity_revision) != binding.artifact_validity_revision
        {
            return Err(graph_error("dependency_invalidated"));
        }
    }
    Ok(())
}

pub fn dependency_fingerprint(
    specs: &[DependencySpec],
    bindings: &[DependencyBinding],
) -> CoordinationResult<String> {
    if specs.len() != bindings.len() || specs.len() > MAX_PLAN_DEPENDENCIES {
        return Err(graph_error("dependency_unresolved"));
    }
    let mut values = Vec::new();
    let mut ids = BTreeSet::new();
    for spec in specs {
        if !ids.insert(spec.dependency_id.as_str()) {
            return Err(graph_error("plan_invalid"));
        }
        let matches: Vec<_> = bindings
            .iter()
            .filter(|binding| binding.dependency_id == spec.dependency_id)
            .collect();
        if matches.len() != 1 {
            return Err(graph_error("dependency_unresolved"));
        }
        let binding = matches[0];
        validate_binding_shape(spec, binding)?;
        values.push((
            spec,
            binding.state,
            &binding.acceptance_id,
            binding.acceptance_generation,
            &binding.artifact_id,
            &binding.artifact_hash,
            binding.artifact_revision,
            binding.artifact_validity_revision,
        ));
    }
    values.sort_by(|left, right| left.0.dependency_id.cmp(&right.0.dependency_id));
    Ok(stable_hash(&values))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::plan::tests::{node, plan};
    use crate::coordination::work::{
        AcceptanceStatus, ArtifactKind, ArtifactRef, ArtifactValidity,
    };

    fn acceptance(id: &str) -> AcceptanceRecord {
        AcceptanceRecord {
            acceptance_id: id.into(),
            work_item_id: "a".into(),
            generation: 1,
            plan_revision: Some(1),
            criteria_hash: node("a").criteria_hash(),
            artifacts: vec![],
            evidence_refs: vec!["evidence-a".into()],
            status: AcceptanceStatus::Valid,
            created_at: Utc::now(),
            withdrawn_at: None,
            withdrawal_reason: None,
            revision: 1,
        }
    }

    #[test]
    fn dag_rejects_cycles_dangling_and_duplicate_ids() {
        let value = plan();
        assert_eq!(
            validate_dag(&value.nodes, &value.dependencies).unwrap(),
            vec!["a", "b"]
        );
        let mut edges = value.dependencies.clone();
        let mut cycle = edges[0].clone();
        cycle.dependency_id = "dep-b-a".into();
        cycle.upstream_work_item_id = "b".into();
        cycle.downstream_work_item_id = "a".into();
        edges.push(cycle);
        assert!(validate_dag(&value.nodes, &edges).is_err());
        edges[1].downstream_work_item_id = "missing".into();
        assert!(validate_dag(&value.nodes, &edges).is_err());
        assert!(validate_dag(&[node("a"), node("a")], &[]).is_err());
    }

    #[test]
    fn unresolved_never_becomes_empty_dependency() {
        let value = plan();
        let spec = &value.dependencies[0];
        assert!(resolve_first_valid(spec, &[], &[]).is_err());
        let binding = DependencyBinding::unresolved(spec);
        assert!(dependency_fingerprint(&value.dependencies, &[binding]).is_err());
        assert!(dependency_fingerprint(&[], &[]).is_ok());
        assert!(dependency_fingerprint(&value.dependencies, &[]).is_err());
    }

    #[test]
    fn first_resolution_requires_unique_valid_matching_acceptance() {
        let spec = plan().dependencies.remove(0);
        let first = acceptance("acceptance-a1");
        let binding = resolve_first_valid(&spec, std::slice::from_ref(&first), &[]).unwrap();
        assert_eq!(binding.acceptance_id.as_deref(), Some("acceptance-a1"));
        assert_eq!(binding.acceptance_generation, Some(1));
        assert_eq!(binding.state, BindingState::Resolved);
        let mut second = acceptance("acceptance-a2");
        second.generation = 2;
        assert!(resolve_first_valid(&spec, &[first.clone(), second.clone()], &[]).is_err());
        // 已绑定的旧验收仍有效时,新 generation 不会静默替换旧绑定。
        validate_binding(&spec, &binding, &[first.clone(), second], &[]).unwrap();
        let mut withdrawn = first;
        withdrawn.status = AcceptanceStatus::Withdrawn;
        assert!(validate_binding(&spec, &binding, &[withdrawn], &[]).is_err());
    }

    #[test]
    fn selector_requires_exact_artifact_snapshot_and_validity_revision() {
        let mut spec = plan().dependencies.remove(0);
        spec.artifact_selector = Some(ArtifactSelector {
            kind: ArtifactKind::Schema,
            logical_name: Some("api".into()),
        });
        let artifact = Artifact {
            artifact_id: "artifact-api".into(),
            kind: ArtifactKind::Schema,
            project_id: "project-a".into(),
            logical_name: Some("api".into()),
            revision: 3,
            content_hash: Some("a".repeat(64)),
            source_assignment: Some("assignment-a".into()),
            validity: ArtifactValidity::Valid,
            validity_revision: 1,
            validity_reason: None,
            created_at: Utc::now(),
        };
        let mut accepted = acceptance("acceptance-a1");
        accepted.artifacts.push(ArtifactRef {
            artifact_id: artifact.artifact_id.clone(),
            kind: artifact.kind,
            logical_name: artifact.logical_name.clone(),
            revision: artifact.revision,
            content_hash: artifact.content_hash.clone(),
        });
        let binding = resolve_first_valid(&spec, &[accepted.clone()], &[artifact.clone()]).unwrap();
        let hash = dependency_fingerprint(&[spec.clone()], &[binding.clone()]).unwrap();
        let mut changed = artifact.clone();
        changed.validity_revision += 1;
        assert!(validate_binding(&spec, &binding, &[accepted.clone()], &[changed]).is_err());
        let mut changed_binding = binding.clone();
        changed_binding.artifact_validity_revision = Some(2);
        assert_ne!(
            hash,
            dependency_fingerprint(&[spec.clone()], &[changed_binding]).unwrap()
        );
        let mut wrong = artifact;
        wrong.content_hash = Some("b".repeat(64));
        assert!(resolve_first_valid(&spec, &[accepted], &[wrong]).is_err());
    }
}
