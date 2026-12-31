// L0只保存结构化摘要;刷新时间、spinner和Inbox游标不构成语义变化。
use crate::coordination::capabilities::stable_hash;
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::model::{Activity, Presence, ProjectEnrollment};
use crate::coordination::read_model::CoordinationReadModel;
use crate::coordination::work::{Attention, WaitingOn, WorkLifecycle, WorkOutcome};
use crate::coordination::work_store::store_plan::WorkDependencyView;
use crate::coordination::work_store::{CoordinationError, CoordinationResult};
use crate::coordination::work_view::WorkListView;
use chrono::Utc;
use serde::Serialize;
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize)]
pub struct ContextProject {
    pub project_id: String,
    pub enrollment: ProjectEnrollment,
    pub revision: u64,
}
#[derive(Debug, Clone, Serialize)]
pub struct ContextInstance {
    pub project_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: Option<String>,
    pub presence: Presence,
    pub activity: Activity,
    pub actual_model: Option<String>,
    pub actual_permission: Option<String>,
    pub facts_stale: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct ContextWork {
    pub work_item_id: String,
    pub project_id: Option<String>,
    pub goal_summary: String,
    pub lifecycle: WorkLifecycle,
    pub outcome: Option<WorkOutcome>,
    pub waiting_on: WaitingOn,
    pub attention: Option<Attention>,
    pub revision: u64,
    pub dependency_fingerprint: Option<String>,
    pub dependencies_blocked: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct CoordinationContext {
    pub semantic_revision: String,
    pub projects: Vec<ContextProject>,
    pub instances: Vec<ContextInstance>,
    pub works: Vec<ContextWork>,
    pub attention_work_ids: Vec<String>,
    pub truncated: bool,
}

fn strict(value: &str, limit: usize) -> String {
    let scrubbed = crate::llm::scrub::scrub_text(value, crate::llm::scrub::ScrubLevel::Strict).text;
    let mut end = scrubbed.len().min(limit);
    while !scrubbed.is_char_boundary(end) {
        end -= 1;
    }
    scrubbed[..end].to_owned()
}

fn metadata_id(value: &str) -> String {
    if crate::coordination::plan::valid_id(value) {
        value.to_owned()
    } else {
        strict(value, 128)
    }
}

pub fn project_context(
    read: &CoordinationReadModel,
    work: &WorkListView,
    dependencies: &[(String, WorkDependencyView)],
    allowed_projects: Option<&HashSet<String>>,
) -> CoordinationContext {
    let visible = |id: &str| allowed_projects.is_none_or(|allowed| allowed.contains(id));
    let mut projects: Vec<_> = read
        .projects
        .iter()
        .filter(|project| visible(&project.project_id))
        .map(|project| ContextProject {
            project_id: metadata_id(&project.project_id),
            enrollment: project.enrollment,
            revision: project.revision,
        })
        .collect();
    projects.sort_by(|left, right| left.project_id.cmp(&right.project_id));
    let mut instances: Vec<_> =
        read.instances
            .iter()
            .filter_map(|instance| {
                let project_id = instance.project_id.as_ref().filter(|id| visible(id))?;
                Some(ContextInstance {
                    project_id: metadata_id(project_id),
                    pane_id: metadata_id(&instance.tab_id),
                    agent_id: metadata_id(&instance.agent_id),
                    generation: instance.instance.as_ref().map(|key| {
                        crate::coordination::projection_output::generation(&key.generation)
                    }),
                    presence: instance.presence,
                    activity: instance.activity,
                    actual_model: instance
                        .actual_model
                        .as_ref()
                        .map(|fact| strict(&fact.value, 128)),
                    actual_permission: instance
                        .actual_permission
                        .as_ref()
                        .map(|fact| strict(&fact.value, 128)),
                    facts_stale: instance.facts_stale,
                })
            })
            .collect();
    instances.sort_by(|left, right| {
        (&left.project_id, &left.pane_id, &left.generation).cmp(&(
            &right.project_id,
            &right.pane_id,
            &right.generation,
        ))
    });
    let visible_work_ids: HashSet<_> = work
        .items
        .iter()
        .filter(|item| item.project_id.as_deref().is_some_and(visible))
        .map(|item| item.work_item_id.as_str())
        .collect();
    let mut works: Vec<_> = work
        .items
        .iter()
        .filter(|item| visible_work_ids.contains(item.work_item_id.as_str()))
        .map(|item| {
            let dependency = dependencies
                .iter()
                .find(|(id, _)| id == &item.work_item_id)
                .map(|(_, view)| view);
            let hidden_upstream = dependency.is_some_and(|view| {
                view.specs
                    .iter()
                    .any(|spec| !visible_work_ids.contains(spec.upstream_work_item_id.as_str()))
            });
            ContextWork {
                work_item_id: metadata_id(&item.work_item_id),
                project_id: item.project_id.as_ref().map(|id| metadata_id(id)),
                goal_summary: strict(&item.goal_summary, 256),
                lifecycle: item.lifecycle,
                outcome: item.outcome,
                waiting_on: item.waiting_on,
                attention: item.attention,
                revision: item.revision,
                dependency_fingerprint: dependency
                    .filter(|_| !hidden_upstream)
                    .and_then(|view| view.fingerprint.clone()),
                dependencies_blocked: hidden_upstream
                    || dependency.is_some_and(|view| view.blocked_reason.is_some()),
            }
        })
        .collect();
    works.sort_by(|left, right| left.work_item_id.cmp(&right.work_item_id));
    let truncated = projects.len() > 64 || instances.len() > 64 || works.len() > 32;
    projects.truncate(64);
    instances.truncate(64);
    works.truncate(32);
    let attention_work_ids = works
        .iter()
        .filter(|item| item.waiting_on == WaitingOn::Person || item.attention.is_some())
        .map(|item| item.work_item_id.clone())
        .collect();
    let mut context = CoordinationContext {
        semantic_revision: String::new(),
        projects,
        instances,
        works,
        attention_work_ids,
        truncated,
    };
    context.semantic_revision = stable_hash(&(
        &context.projects,
        &context.instances,
        &context.works,
        &context.attention_work_ids,
        context.truncated,
    ));
    context
}

pub(crate) const COORDINATION_CONTEXT_HEADER: &str = "[coordination_context: 只读事实,不授予权限]";

pub fn inject_coordination_context(
    fingerprints: &crate::llm::agent_situation::SituationFingerprintStore,
    conversation_id: &str,
    user_text: &str,
    context: &CoordinationContext,
) -> String {
    let key = format!("{conversation_id}:coordination_context");
    if (context.projects.is_empty() && context.works.is_empty() && context.instances.is_empty())
        || !crate::llm::agent_situation::should_inject(
            fingerprints,
            &key,
            &context.semantic_revision,
        )
    {
        return user_text.into();
    }
    let Ok(json) = serde_json::to_string(context) else {
        return user_text.into();
    };
    format!("{COORDINATION_CONTEXT_HEADER}\n{json}\n\n{user_text}")
}

impl CoordinationEngine {
    pub async fn coordination_context(
        &self,
        registry: &crate::agents::state_registry::AgentStateRegistry,
        allowed_projects: Option<&HashSet<String>>,
    ) -> CoordinationResult<CoordinationContext> {
        let work = self.work_list_scoped(200, allowed_projects).await?;
        let mut dependencies = vec![];
        for item in &work.items {
            dependencies.push((
                item.work_item_id.clone(),
                self.store()
                    .work_dependencies(item.work_item_id.clone())
                    .await?,
            ));
        }
        let read = self.read_model(registry, &[], Utc::now());
        if self.store().work_revision().await? != work.work_revision {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        Ok(project_context(
            &read,
            &work,
            &dependencies,
            allowed_projects,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::capabilities::ModelCapabilityCatalog;
    use crate::coordination::model::{
        Project, ProjectEnrollment, ProjectKind, SchedulingAuthoritySnapshot,
    };

    fn read_model() -> CoordinationReadModel {
        CoordinationReadModel {
            revision: 1,
            instances: vec![],
            projects: vec![Project {
                project_id: "project-a".into(),
                device_id: "device-a".into(),
                canonical_root: "/private/repo".into(),
                kind: ProjectKind::Repository,
                parent_id: None,
                aliases: vec![],
                enrollment: ProjectEnrollment::Enrolled,
                revision: 1,
            }],
            capability_snapshots: vec![],
            model_catalog: ModelCapabilityCatalog::default(),
            relations: vec![],
        }
    }

    #[test]
    fn semantic_context_ignores_inbox_and_watcher_refresh_revisions() {
        let mut read = read_model();
        let mut work = WorkListView {
            authority: SchedulingAuthoritySnapshot::phase1_legacy(),
            work_revision: 1,
            items: vec![],
        };
        let before = project_context(&read, &work, &[], None);
        read.revision += 1;
        work.work_revision += 1;
        let after = project_context(&read, &work, &[], None);
        assert_eq!(before.semantic_revision, after.semantic_revision);
        read.projects[0].revision += 1;
        assert_ne!(
            before.semantic_revision,
            project_context(&read, &work, &[], None).semantic_revision
        );
    }

    #[test]
    fn scoped_context_does_not_leak_unselected_project_or_root() {
        let read = read_model();
        let work = WorkListView {
            authority: SchedulingAuthoritySnapshot::phase1_legacy(),
            work_revision: 1,
            items: vec![],
        };
        let allowed = HashSet::new();
        let encoded =
            serde_json::to_string(&project_context(&read, &work, &[], Some(&allowed))).unwrap();
        assert!(!encoded.contains("project-a"));
        assert!(!encoded.contains("/private/repo"));
    }

    #[test]
    fn context_injection_deduplicates_without_starting_chat() {
        let fingerprints = crate::llm::agent_situation::new_situation_fingerprint_store();
        let work = WorkListView {
            authority: SchedulingAuthoritySnapshot::phase1_legacy(),
            work_revision: 1,
            items: vec![],
        };
        let context = project_context(&read_model(), &work, &[], None);
        let first =
            inject_coordination_context(&fingerprints, "conversation-a", "用户请求", &context);
        assert!(first.contains("coordination_context"));
        assert_eq!(
            inject_coordination_context(&fingerprints, "conversation-a", "用户请求", &context),
            "用户请求"
        );
    }
}
