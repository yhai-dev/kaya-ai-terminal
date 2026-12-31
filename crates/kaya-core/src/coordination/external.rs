// 外部来源准入由壳层提供，payload 无权声明 trust / owner / 用户授权。
use crate::coordination::capabilities::stable_hash;
use crate::coordination::model::clean_metadata;
use crate::coordination::proactivity::TriggerClass;
use crate::coordination::source::{
    valid_bounded_identifier, Actor, ActorKind, ConsumeEventCommand, DecisionInput, DecisionKind,
    Disposition, Trust,
};
use crate::coordination::work::ArtifactRef;
use crate::coordination::work_store::{CoordinationError, CoordinationResult};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalSourceBinding {
    pub source_id: String,
    pub source_kind: TriggerClass,
    pub project_id: String,
    pub thread_namespace: String,
    pub source_identity_hash: String,
    pub enabled: bool,
    pub revision: u64,
    pub created_at: DateTime<Utc>,
}
#[derive(Debug, Clone)]
pub enum ExternalAdmission {
    UserImport,
    VerifiedConnection { identity_hash: String },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalActorKind {
    Bot,
    Unknown,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalStatus {
    Opened,
    Updated,
    Succeeded,
    Failed,
    Closed,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalCoordinationEvent {
    pub version: u32,
    pub source_id: String,
    pub source_event_id: String,
    pub external_thread_id: String,
    pub kind: TriggerClass,
    pub project_id: String,
    pub actor_kind: ExternalActorKind,
    pub observed_at: DateTime<Utc>,
    pub summary: Option<String>,
    pub artifact_refs: Vec<ArtifactRef>,
    pub external_status: ExternalStatus,
}
pub fn validate_external_binding(binding: &ExternalSourceBinding) -> CoordinationResult<()> {
    if !matches!(
        binding.source_kind,
        TriggerClass::ExternalPr | TriggerClass::ExternalCi
    ) || [&binding.source_id, &binding.project_id].iter().any(|s| {
        !crate::coordination::plan::valid_id(s) || s.contains("..") || s.contains(['/', '\\'])
    }) || !valid_bounded_identifier(&binding.thread_namespace, 128)
        || binding.thread_namespace.contains("..")
        || binding.thread_namespace.contains(['/', '\\'])
        || clean_metadata(&binding.thread_namespace, 128).as_deref()
            != Some(binding.thread_namespace.as_str())
        || binding.source_identity_hash.len() != 64
        || !binding
            .source_identity_hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
    {
        return Err(CoordinationError::InvalidSourceEvent("external_binding"));
    }
    Ok(())
}
pub fn normalize_external_event(
    binding: &ExternalSourceBinding,
    admission: &ExternalAdmission,
    mut event: ExternalCoordinationEvent,
) -> CoordinationResult<ConsumeEventCommand> {
    validate_external_binding(binding)?;
    if !binding.enabled
        || binding.source_id != event.source_id
        || binding.project_id != event.project_id
        || binding.source_kind != event.kind
        || event.version != 1
        || event.artifact_refs.len() > 32
        || !valid_bounded_identifier(&event.source_event_id, 128)
        || !valid_bounded_identifier(&event.external_thread_id, 256)
        || !crate::coordination::plan::valid_id(&event.source_event_id)
        || clean_metadata(&event.external_thread_id, 256).as_deref()
            != Some(event.external_thread_id.as_str())
        || !event
            .external_thread_id
            .starts_with(&format!("{}:", binding.thread_namespace))
        || event.external_thread_id.contains("..")
        || event.external_thread_id.contains(['/', '\\'])
        || serde_json::to_vec(&event).map_or(true, |v| v.len() > 32 * 1024)
    {
        return Err(CoordinationError::InvalidSourceEvent("external_admission"));
    }
    if let ExternalAdmission::VerifiedConnection { identity_hash } = admission {
        if identity_hash != &binding.source_identity_hash {
            return Err(CoordinationError::InvalidSourceEvent("external_identity"));
        }
    }
    if let Some(summary) = &event.summary {
        if summary.len() > 512 {
            return Err(CoordinationError::InvalidSourceEvent("external_summary"));
        }
        event.summary = clean_metadata(summary, 512);
    }
    let fingerprint = stable_hash(&event);
    Ok(ConsumeEventCommand {
        source_id: format!("external:{}", binding.source_id),
        source_event_id: event.source_event_id,
        cursor_sequence: None,
        thread_ids: vec![format!(
            "external:{}:{}",
            binding.source_id,
            stable_hash(&event.external_thread_id)
        )],
        actor: Actor {
            kind: match event.actor_kind {
                ExternalActorKind::Bot => ActorKind::Bot,
                ExternalActorKind::Unknown => ActorKind::Unknown,
            },
            id: None,
        },
        trust: match admission {
            ExternalAdmission::UserImport => Trust::LocalObserved,
            ExternalAdmission::VerifiedConnection { .. } => Trust::Untrusted,
        },
        payload_ref: format!("external_event:{fingerprint}"),
        observed_at: event.observed_at,
        disposition: Disposition::Evaluated,
        decision: DecisionInput {
            kind: DecisionKind::Ignore,
            reason_code: "external_context_only".into(),
            policy_version: "external-v1".into(),
            work_refs: vec![binding.project_id.clone()],
        },
        outbox: vec![],
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    pub fn binding() -> ExternalSourceBinding {
        ExternalSourceBinding {
            source_id: "ci".into(),
            source_kind: TriggerClass::ExternalCi,
            project_id: "p".into(),
            thread_namespace: "repo".into(),
            source_identity_hash: "a".repeat(64),
            enabled: true,
            revision: 1,
            created_at: Utc::now(),
        }
    }
    pub fn event() -> ExternalCoordinationEvent {
        ExternalCoordinationEvent {
            version: 1,
            source_id: "ci".into(),
            source_event_id: "e1".into(),
            external_thread_id: "repo:pr:1".into(),
            kind: TriggerClass::ExternalCi,
            project_id: "p".into(),
            actor_kind: ExternalActorKind::Bot,
            observed_at: Utc::now(),
            summary: Some("检查通过".into()),
            artifact_refs: vec![],
            external_status: ExternalStatus::Succeeded,
        }
    }
    #[test]
    fn disabled_spoofed_project_namespace_and_identity_are_zero_route() {
        for field in 0..4 {
            let mut b = binding();
            let mut e = event();
            match field {
                0 => b.enabled = false,
                1 => e.project_id = "another".into(),
                2 => e.external_thread_id = "repo:../another".into(),
                _ => b.source_identity_hash = "b".repeat(64),
            }
            assert!(normalize_external_event(
                &b,
                &ExternalAdmission::VerifiedConnection {
                    identity_hash: "a".repeat(64)
                },
                e
            )
            .is_err());
        }
    }
    #[test]
    fn ci_success_is_context_not_acceptance_or_human_owner() {
        let command =
            normalize_external_event(&binding(), &ExternalAdmission::UserImport, event()).unwrap();
        assert_eq!(command.actor.kind, ActorKind::Bot);
        assert_ne!(command.trust, Trust::AuthenticatedUser);
        assert_eq!(command.decision.kind, DecisionKind::Ignore);
        assert!(command.outbox.is_empty());
        assert!(serde_json::from_value::<ExternalCoordinationEvent>(
            serde_json::json!({"authenticated_user":true})
        )
        .is_err());
    }
    #[test]
    fn binding_accepts_real_generated_project_ids_and_rejects_secret_ids() {
        let mut value = binding();
        value.project_id = "prj_0f9ac61e2a474b9881d34ae7648f011c".into();
        assert!(validate_external_binding(&value).is_ok());
        value.project_id = "sk-proj-abcdefghijklmnopqrstuvwxyz01234567890123456789".into();
        assert!(validate_external_binding(&value).is_err());
    }
}
