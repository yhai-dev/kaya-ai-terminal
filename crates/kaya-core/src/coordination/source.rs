use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::coordination::outbox::{OutboxEffect, OutboxInput};

pub const MAX_EVENT_ID_BYTES: usize = 256;
pub const MAX_PAYLOAD_REF_BYTES: usize = 512;
pub const MAX_THREAD_IDS: usize = 32;
pub const MAX_WORK_REFS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCursor {
    pub sequence: u64,
    pub event_id: Option<String>,
}

impl Default for SourceCursor {
    fn default() -> Self {
        Self {
            sequence: 0,
            event_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub source_id: String,
    pub cursor: SourceCursor,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    User,
    Agent,
    Bot,
    System,
    Peer,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Actor {
    pub kind: ActorKind,
    pub id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    AuthenticatedUser,
    LocalObserved,
    PeerScoped,
    Untrusted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Filtered,
    Evaluated,
    FannedOut,
    Accepted,
    Ignored,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trigger {
    pub trigger_id: String,
    pub source_id: String,
    pub source_event_id: String,
    pub thread_ids: Vec<String>,
    pub actor: Actor,
    pub trust: Trust,
    pub payload_ref: String,
    pub observed_at: DateTime<Utc>,
    pub disposition: Disposition,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    Accept,
    Attach,
    Stop,
    Ignore,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub decision_id: String,
    pub trigger_id: String,
    pub kind: DecisionKind,
    pub reason_code: String,
    pub policy_version: String,
    pub work_refs: Vec<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionInput {
    pub kind: DecisionKind,
    pub reason_code: String,
    pub policy_version: String,
    pub work_refs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumeEventCommand {
    pub source_id: String,
    pub source_event_id: String,
    pub cursor_sequence: Option<u64>,
    pub thread_ids: Vec<String>,
    pub actor: Actor,
    pub trust: Trust,
    pub payload_ref: String,
    pub observed_at: DateTime<Utc>,
    pub disposition: Disposition,
    pub decision: DecisionInput,
    pub outbox: Vec<OutboxInput>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumeEventReceipt {
    pub trigger: Trigger,
    pub decision: Decision,
    pub effects: Vec<OutboxEffect>,
    pub source_cursor: SourceCursor,
    pub work_revision: u64,
    pub duplicate: bool,
}

impl ConsumeEventCommand {
    pub fn normalized(mut self) -> Self {
        self.thread_ids.sort();
        self.thread_ids.dedup();
        self.decision.work_refs.sort();
        self.decision.work_refs.dedup();
        self
    }

    pub fn event_fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hash_field(&mut hasher, self.source_id.as_bytes());
        hash_field(&mut hasher, self.source_event_id.as_bytes());
        for thread_id in &self.thread_ids {
            hash_field(&mut hasher, thread_id.as_bytes());
        }
        hash_field(
            &mut hasher,
            &serde_json::to_vec(&self.actor).expect("Actor serialization is infallible"),
        );
        hash_field(
            &mut hasher,
            &serde_json::to_vec(&self.trust).expect("Trust serialization is infallible"),
        );
        hash_field(&mut hasher, self.payload_ref.as_bytes());
        hash_field(
            &mut hasher,
            self.observed_at
                .to_rfc3339_opts(SecondsFormat::Micros, true)
                .as_bytes(),
        );
        format!("{:x}", hasher.finalize())
    }
}

fn hash_field(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value);
}

pub(crate) fn valid_bounded_identifier(value: &str, max_bytes: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

pub(crate) fn valid_payload_ref(value: &str) -> bool {
    if !valid_bounded_identifier(value, MAX_PAYLOAD_REF_BYTES)
        || value.chars().any(char::is_whitespace)
    {
        return false;
    }
    let Some((scheme, reference)) = value.split_once(':') else {
        return false;
    };
    !reference.is_empty()
        && !scheme.is_empty()
        && scheme
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_')
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::coordination::outbox::OutboxKind;

    pub(crate) fn command(source_event_id: &str, sequence: u64) -> ConsumeEventCommand {
        ConsumeEventCommand {
            source_id: "desktop-chat:conversation-1".into(),
            source_event_id: source_event_id.into(),
            cursor_sequence: Some(sequence),
            thread_ids: vec!["thread-b".into(), "thread-a".into(), "thread-a".into()],
            actor: Actor {
                kind: ActorKind::User,
                id: Some("local-user".into()),
            },
            trust: Trust::AuthenticatedUser,
            payload_ref: "conversation:conversation-1/message-1".into(),
            observed_at: DateTime::parse_from_rfc3339("2026-11-02T01:02:03Z")
                .expect("valid timestamp")
                .with_timezone(&Utc),
            disposition: Disposition::Evaluated,
            decision: DecisionInput {
                kind: DecisionKind::Ignore,
                reason_code: "observed_only".into(),
                policy_version: "phase1-v1".into(),
                work_refs: vec![],
            },
            outbox: vec![OutboxInput {
                kind: OutboxKind::Notification,
                payload_ref: "notification:event-1".into(),
            }],
        }
    }

    #[test]
    fn fingerprint_normalizes_thread_order_and_duplicates() {
        let first = command("message-1", 1).normalized();
        let mut reversed = command("message-1", 1);
        reversed.thread_ids.reverse();
        let reversed = reversed.normalized();
        assert_eq!(first.thread_ids, vec!["thread-a", "thread-b"]);
        assert_eq!(first.event_fingerprint(), reversed.event_fingerprint());
    }

    #[test]
    fn fingerprint_covers_event_identity_and_observation() {
        let first = command("message-1", 1).normalized();
        let mut changed = first.clone();
        changed.source_event_id = "message-2".into();
        assert_ne!(first.event_fingerprint(), changed.event_fingerprint());

        let mut changed = first.clone();
        changed.observed_at = changed.observed_at + chrono::Duration::seconds(1);
        assert_ne!(first.event_fingerprint(), changed.event_fingerprint());
    }

    #[test]
    fn payload_ref_rejects_inline_text_and_missing_scheme() {
        assert!(valid_payload_ref("conversation:c_1/m_1"));
        assert!(!valid_payload_ref("conversation:raw user text"));
        assert!(!valid_payload_ref("raw-user-text"));
        assert!(!valid_payload_ref("HTTP:value"));
        assert!(!valid_payload_ref("conversation:"));
    }
}
