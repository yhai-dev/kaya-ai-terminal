//! 本次持域输入的短期证明。只保存在内存；不授予新执行权，也不隐藏独立 Busy。
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Weak,
};
use std::time::{Duration, Instant};

use super::{model::AgentInstanceKey, outbox::ExecutionOutboxKind};
use crate::pty::pane_writer::PaneWriteDomain;

pub struct OwnedInputPhase {
    pub(crate) effect_id: String,
    pub(crate) claim_id: String,
    pub(crate) claim_revision: u64,
    pub(crate) instance: AgentInstanceKey,
    pub(crate) kind: ExecutionOutboxKind,
    pub(crate) started_at: chrono::DateTime<chrono::Utc>,
    pub(crate) started: Instant,
    domain: Weak<PaneWriteDomain>,
    epoch: (u64, u64),
    until: Instant,
    active: AtomicBool,
    evidence: Box<dyn Fn(chrono::DateTime<chrono::Utc>, Instant, &str) -> bool + Send + Sync>,
}

/// 请求持有唯一 lease；Drop 同步失效，即使 actor 已升级 Weak 也不能沿用。
pub struct OwnedInputPhaseLease(Arc<OwnedInputPhase>);
impl OwnedInputPhaseLease {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        effect_id: String,
        claim_id: String,
        claim_revision: u64,
        instance: AgentInstanceKey,
        kind: ExecutionOutboxKind,
        domain: &Arc<PaneWriteDomain>,
        epoch: (u64, u64),
        evidence: impl Fn(chrono::DateTime<chrono::Utc>, Instant, &str) -> bool + Send + Sync + 'static,
    ) -> Self {
        let ttl = if kind == ExecutionOutboxKind::RuntimeConfig {
            Duration::from_secs(45)
        } else {
            Duration::from_secs(10)
        };
        let started = Instant::now();
        Self(Arc::new(OwnedInputPhase {
            effect_id,
            claim_id,
            claim_revision,
            instance,
            kind,
            started_at: chrono::Utc::now(),
            started,
            domain: Arc::downgrade(domain),
            epoch,
            until: started + ttl,
            active: AtomicBool::new(true),
            evidence: Box::new(evidence),
        }))
    }
    pub fn marker(&self) -> Arc<OwnedInputPhase> {
        self.0.clone()
    }
}
impl Drop for OwnedInputPhaseLease {
    fn drop(&mut self) {
        self.0.active.store(false, Ordering::SeqCst);
    }
}
impl OwnedInputPhase {
    fn epoch_current(&self) -> bool {
        self.domain.upgrade().is_some_and(|domain| {
            let current = if self.kind == ExecutionOutboxKind::RuntimeConfig {
                domain.runtime_config_input_epoch()
            } else {
                domain.dispatch_input_epoch()
            };
            current == Some(self.epoch)
        })
    }
    pub(crate) fn current(
        &self,
        observed_at: chrono::DateTime<chrono::Utc>,
        captured_at: Instant,
        frame_fingerprint: &str,
    ) -> bool {
        self.active.load(Ordering::SeqCst)
            && Instant::now() <= self.until
            && captured_at >= self.started
            && self.epoch_current()
            && (self.evidence)(observed_at, captured_at, frame_fingerprint)
            && self.active.load(Ordering::SeqCst)
            && Instant::now() <= self.until
            && self.epoch_current()
    }
}
