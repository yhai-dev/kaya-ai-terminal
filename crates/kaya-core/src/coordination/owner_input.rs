//! Owner 接续的正文只在进程内有界保留；SQLite 仅保存随机引用与内容哈希。
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::capabilities::stable_hash;
use super::payload::MAX_EXECUTION_PAYLOAD_BYTES;
use super::router::ThreadWorkContext;
use super::work::{ActionScope, WorkItem};

const MAX_INPUTS: usize = 32;
const MAX_TOTAL_BYTES: usize = 512 * 1024;
const INPUT_TTL: Duration = Duration::from_secs(15 * 60);
pub const OWNER_INPUT_PREFIX: &str = "owner_input:";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerContinuationMode {
    #[default]
    AppendExisting,
    ResumeNewExecution,
}

pub fn parse_owner_input_ref(value: &str) -> Option<(OwnerContinuationMode, OwnerInputReference)> {
    let rest = value.strip_prefix(OWNER_INPUT_PREFIX)?;
    let (mode, rest) = match rest.strip_prefix("resume:") {
        Some(rest) => (OwnerContinuationMode::ResumeNewExecution, rest),
        None => (OwnerContinuationMode::AppendExisting, rest),
    };
    let (id, hash) = rest.split_once(':')?;
    let reference = OwnerInputReference {
        id: id.into(),
        hash: hash.into(),
    };
    reference.valid().then_some((mode, reference))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerInputReference {
    pub id: String,
    pub hash: String,
}
impl OwnerInputReference {
    pub fn payload_ref(&self) -> String {
        format!("{OWNER_INPUT_PREFIX}{}:{}", self.id, self.hash)
    }
    pub fn resume_payload_ref(&self) -> String {
        format!("{OWNER_INPUT_PREFIX}resume:{}:{}", self.id, self.hash)
    }
    pub fn valid(&self) -> bool {
        let generated = self.id.strip_prefix("oci_").is_some_and(|value| {
            value.len() == 32
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
        // 本域随机引用是typed身份，仅接受stage实际生成的精确格式。
        generated && super::plan::valid_hash(&self.hash)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerContinuationPayload {
    pub kaya_owner_continuation: u8,
    pub work_item_id: String,
    pub project_id: String,
    pub action_scope: Vec<ActionScope>,
    pub declared_write_scope: Vec<String>,
    pub required_resources: Vec<String>,
    pub instruction: String,
}
impl OwnerContinuationPayload {
    pub fn encode(
        item: &WorkItem,
        context: &ThreadWorkContext,
        instruction: &str,
    ) -> Result<String, &'static str> {
        if item.work_item_id != context.work_item_id
            || item.revision != context.expected_work_revision
        {
            return Err("work_revision_conflict");
        }
        let payload = Self {
            kaya_owner_continuation: 1,
            work_item_id: item.work_item_id.clone(),
            project_id: item.project_id.clone().ok_or("owner_scope_unverified")?,
            action_scope: context.action_scope.clone(),
            declared_write_scope: item.declared_write_scope.clone(),
            required_resources: item.required_resources.clone(),
            instruction: instruction.into(),
        };
        let body = serde_json::to_string(&payload).map_err(|_| "owner_input_invalid")?;
        if !payload.valid() || body.len() > MAX_EXECUTION_PAYLOAD_BYTES {
            return Err("owner_input_invalid");
        }
        Ok(body)
    }
    pub fn valid(&self) -> bool {
        self.kaya_owner_continuation == 1
            && super::plan::valid_id(&self.work_item_id)
            && super::plan::valid_id(&self.project_id)
            && !self.action_scope.is_empty()
            && self.action_scope.len() <= 32
            && !self.instruction.trim().is_empty()
            && crate::llm::scrub::scrub_text(
                &self.instruction,
                crate::llm::scrub::ScrubLevel::Strict,
            )
            .text
                == self.instruction
            && [&self.declared_write_scope, &self.required_resources]
                .into_iter()
                .all(|values| {
                    values.len() <= 32
                        && values.iter().all(|value| {
                            super::model::clean_metadata(value, 256).as_deref()
                                == Some(value.as_str())
                        })
                })
    }
}

struct Entry {
    body: String,
    expires: Instant,
}
#[derive(Clone, Default)]
pub struct OwnerInputVault(Arc<Mutex<HashMap<String, Entry>>>);
impl OwnerInputVault {
    pub fn stage(&self, body: String) -> Result<OwnerInputReference, &'static str> {
        if body.len() > MAX_EXECUTION_PAYLOAD_BYTES {
            return Err("owner_input_invalid");
        }
        let payload: OwnerContinuationPayload =
            serde_json::from_str(&body).map_err(|_| "owner_input_invalid")?;
        if body.len() > MAX_EXECUTION_PAYLOAD_BYTES || !payload.valid() {
            return Err("owner_input_invalid");
        }
        let now = Instant::now();
        let mut entries = self.0.lock();
        entries.retain(|_, entry| entry.expires > now);
        if entries.len() >= MAX_INPUTS
            || entries
                .values()
                .map(|entry| entry.body.len())
                .sum::<usize>()
                + body.len()
                > MAX_TOTAL_BYTES
        {
            return Err("owner_input_queue_full");
        }
        let reference = OwnerInputReference {
            id: format!("oci_{}", uuid::Uuid::new_v4().simple()),
            hash: stable_hash(&body),
        };
        entries.insert(
            reference.payload_ref(),
            Entry {
                body,
                expires: now + INPUT_TTL,
            },
        );
        Ok(reference)
    }
    pub fn body(&self, payload_ref: &str) -> Option<String> {
        let (_, reference) = parse_owner_input_ref(payload_ref)?;
        let now = Instant::now();
        let mut entries = self.0.lock();
        entries.retain(|_, entry| entry.expires > now);
        let entry = entries.get(&reference.payload_ref())?;
        if payload_ref.rsplit(':').next()? != stable_hash(&entry.body) {
            return None;
        }
        Some(entry.body.clone())
    }
    pub fn remove(&self, payload_ref: &str) {
        if let Some((_, reference)) = parse_owner_input_ref(payload_ref) {
            self.0.lock().remove(&reference.payload_ref());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn body(instruction: &str) -> String {
        serde_json::to_string(&OwnerContinuationPayload {
            kaya_owner_continuation: 1,
            work_item_id: "wi_1".into(),
            project_id: "prj_1".into(),
            action_scope: vec![ActionScope::Read],
            declared_write_scope: vec![],
            required_resources: vec![],
            instruction: instruction.into(),
        })
        .unwrap()
    }
    #[test]
    fn owner_mode_reference_is_strict_and_shares_only_the_exact_vault_entry() {
        let vault = OwnerInputVault::default();
        let reference = vault.stage(body("resume this task")).unwrap();
        assert_eq!(
            parse_owner_input_ref(&reference.resume_payload_ref()),
            Some((OwnerContinuationMode::ResumeNewExecution, reference.clone()))
        );
        assert_eq!(
            vault.body(&reference.resume_payload_ref()),
            vault.body(&reference.payload_ref())
        );
        for malformed in [
            reference
                .resume_payload_ref()
                .replace("resume:", "unknown:"),
            format!("{}:extra", reference.resume_payload_ref()),
            reference
                .resume_payload_ref()
                .replace("resume:", "resume:resume:"),
        ] {
            assert!(parse_owner_input_ref(&malformed).is_none());
            assert!(vault.body(&malformed).is_none());
            vault.remove(&malformed);
            assert!(vault.body(&reference.payload_ref()).is_some());
        }
        vault.remove(&reference.resume_payload_ref());
        assert!(vault.body(&reference.payload_ref()).is_none());
    }

    #[test]
    fn duplicate_staging_cleanup_cannot_delete_original_input_and_new_process_has_no_body() {
        let vault = OwnerInputVault::default();
        let original = vault.stage(body("continue the original work")).unwrap();
        assert!(original.valid(), "真实vault随机引用必须能通过同源admission");
        let duplicate = vault.stage(body("continue the original work")).unwrap();
        assert_ne!(original.id, duplicate.id);
        assert_eq!(original.hash, duplicate.hash);
        vault.remove(&duplicate.payload_ref());
        assert_eq!(
            vault.body(&original.payload_ref()),
            Some(body("continue the original work"))
        );
        assert!(vault.body(&duplicate.payload_ref()).is_none());
        assert!(OwnerInputVault::default()
            .body(&original.payload_ref())
            .is_none());
        let wrong_hash = OwnerInputReference {
            id: original.id.clone(),
            hash: "b".repeat(64),
        };
        assert!(vault.body(&wrong_hash.payload_ref()).is_none());
        vault
            .0
            .lock()
            .get_mut(&original.payload_ref())
            .unwrap()
            .expires = Instant::now();
        assert!(vault.body(&original.payload_ref()).is_none());
    }
    #[test]
    fn owner_vault_rejects_overflow_without_evicting_accepted_input() {
        let vault = OwnerInputVault::default();
        let mut refs = vec![];
        for _ in 0..MAX_INPUTS {
            refs.push(vault.stage(body("continue")).unwrap());
        }
        assert_eq!(
            vault.stage(body("later")).unwrap_err(),
            "owner_input_queue_full"
        );
        for reference in refs {
            assert_eq!(vault.body(&reference.payload_ref()), Some(body("continue")));
        }
        let large = body(&"work ".repeat(5000));
        let bounded = OwnerInputVault::default();
        let mut accepted = vec![];
        while let Ok(reference) = bounded.stage(large.clone()) {
            accepted.push(reference);
        }
        assert!(!accepted.is_empty() && accepted.len() < MAX_INPUTS);
        for reference in accepted {
            assert!(bounded.body(&reference.payload_ref()).is_some());
        }
        assert_eq!(
            vault.stage(body(&"work ".repeat(7000))).unwrap_err(),
            "owner_input_invalid"
        );
    }
    #[test]
    fn owner_envelope_cannot_expand_capability_scope_or_smuggle_secret() {
        let requirements = super::super::scheduling::ExecutionCapabilityRequirements {
            project_id: "prj_1".into(),
            action_scope: vec![ActionScope::Read],
            required_capabilities: vec![],
        };
        assert!(super::super::payload::execution_body_is_safe(
            &body("continue"),
            Some(&requirements)
        ));
        assert!(!super::super::payload::execution_body_is_safe(
            &body("continue").replace("prj_1", "prj_other"),
            Some(&requirements)
        ));
        assert!(!super::super::payload::execution_body_is_safe(
            &body("continue").replace("\"read\"", "\"edit\""),
            Some(&requirements)
        ));
        assert!(!super::super::payload::execution_body_is_safe(
            &body("continue"),
            None
        ));
        assert!(OwnerInputVault::default()
            .stage(body("api_key=sk-proj-1234567890abcdefghijklmnopqrstuv"))
            .is_err());
    }
}
