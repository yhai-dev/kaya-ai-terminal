//! 持续只读观察的单采样入口；不持有执行许可。
use crate::pty_tauri::PtyObservationIdentity;
use kaya_core::agents::{
    instance::InstanceIdentity,
    observation::feed::{
        ObservationFeed, ObservationFrame, ObservationReceiver, ObservationSourceView, SourceUpdate,
    },
    state_projection::AgentStateProjection,
};
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::sync::{watch, Notify};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CliProcessEvidence {
    /// 此全量采样未纳入跟进 pane 的 CLI 身份。
    NotRequested,
    /// 已请求采样，身份缺失或两次结果不一致。
    Unproven,
    Verified(InstanceIdentity),
}

impl CliProcessEvidence {
    pub(crate) fn verified(self) -> Option<InstanceIdentity> {
        match self {
            Self::Verified(identity) => Some(identity),
            Self::NotRequested | Self::Unproven => None,
        }
    }

    /// 已由单 pane 末检证明的身份，可与尚未采集该 pane 的发布帧对账。
    pub(crate) fn matches_published(self, identity: InstanceIdentity) -> bool {
        self == Self::NotRequested || self == Self::Verified(identity)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StrongObservationAnchor {
    pub device_id: Option<String>,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    /// 已授权监督的 pane 与单实例末检携带实采的 CLI 进程身份。
    pub cli_process: CliProcessEvidence,
    pub pty: PtyObservationIdentity,
    pub native: Option<crate::agent_observation_tauri::NativeObservationAnchor>,
}

/// 隔离验证内部携带的同一物理屏幕捕获。与取消历史独立，无正文和 wire 出口。
#[cfg(feature = "isolated-test")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScreenCaptureStamp {
    pub agent_id: String,
    pub generation: String,
    pub writer_registration: String,
    pub captured_at: std::time::Instant,
    pub resize_generation: u64,
    pub physical_fingerprint: String,
    pub cursor_hidden: Option<bool>,
}

#[cfg(feature = "isolated-test")]
impl ScreenCaptureStamp {
    pub(crate) fn matches(
        &self,
        agent: &str,
        generation: &str,
        writer: &str,
        screen: &kaya_core::agents::observation::screen::ScreenObservation,
    ) -> bool {
        self.agent_id == agent
            && !generation.is_empty()
            && self.generation == generation
            && !writer.is_empty()
            && self.writer_registration == writer
            && self.captured_at == screen.captured_at
            && self.resize_generation == screen.resize_generation
            && !screen.frame_fingerprint.is_empty()
            && !self.physical_fingerprint.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FeedInstance {
    pub pane_id: String,
    pub agent_id: String,
    pub generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automation_scope: Option<super::AutomationScopeDto>,
    /// 缺乏原始采样锚或当前性证据时为 None，表示 Unknown。
    pub projection: Option<AgentStateProjection>,
    #[serde(skip)]
    pub anchor: Option<StrongObservationAnchor>,
    /// 仅隔离验收进程内关联该不可变 feed 行与原屏幕帧；不进 wire。
    #[cfg(feature = "isolated-test")]
    #[serde(skip)]
    pub screen_captured_at: Option<std::time::Instant>,
    #[cfg(feature = "isolated-test")]
    #[serde(skip)]
    pub screen_input_state: Option<kaya_core::agents::observation::screen::InputState>,
    #[cfg(feature = "isolated-test")]
    #[serde(skip)]
    pub screen_capture_stamp: Option<ScreenCaptureStamp>,
}

impl FeedInstance {
    pub(crate) fn cli_process(&self) -> CliProcessEvidence {
        self.anchor
            .as_ref()
            .map_or(CliProcessEvidence::Unproven, |anchor| anchor.cli_process)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ObservationFeedValue {
    pub initialized: bool,
    pub instances: Vec<FeedInstance>,
}

#[derive(Serialize)]
pub(crate) struct FeedSnapshotDto {
    pub epoch: String,
    pub revision: String,
    pub gap: bool,
    pub value: ObservationFeedValue,
}

#[derive(Clone, Serialize)]
pub(crate) struct FeedCursorDto {
    pub epoch: String,
    pub revision: String,
    pub gap: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub invalidated_panes: Vec<String>,
}

impl FeedSnapshotDto {
    pub fn from_frame(frame: Arc<ObservationFrame<ObservationFeedValue, ObservationEdge>>) -> Self {
        let mut value = frame.value.clone();
        for instance in &mut value.instances {
            instance.session_id = instance
                .anchor
                .as_ref()
                .map(|anchor| anchor.pty.session_id.clone());
            if instance.anchor.is_none() {
                instance.automation_scope = None;
            }
            if let Some(projection) = instance.projection.take() {
                let mut projection = super::scrub_state_projection(projection);
                projection.identity.writer_epoch = None;
                instance.projection = Some(projection);
            }
        }
        Self {
            epoch: frame.epoch.clone(),
            revision: frame.revision.to_string(),
            gap: frame.gap,
            value,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ObservationEdgeKind {
    Busy,
    Waiting,
    Idle,
    Interrupted,
    Failed,
    Retrying,
    CompletionCandidate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservationEdge {
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub writer_registration: String,
    pub native: Option<crate::agent_observation_tauri::NativeObservationAnchor>,
    pub kind: ObservationEdgeKind,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SampleOutcome {
    Published,
    Unchanged,
    Stale,
    Busy,
    Stopped,
}

pub(crate) struct AgentObservationFeed {
    feed: ObservationFeed<ObservationFeedValue, ObservationEdge>,
    sampling: parking_lot::Mutex<()>,
    wake: Arc<Notify>,
    stop_tx: watch::Sender<bool>,
    started: AtomicBool,
    #[cfg(feature = "isolated-test")]
    g2_setup: parking_lot::Mutex<Option<crate::verify_g2_safety::FrozenG2Setup>>,
    #[cfg(feature = "isolated-test")]
    slow_tracker: std::sync::Mutex<crate::verify_slow_discovery::Tracker>,
    #[cfg(feature = "isolated-test")]
    cold_negative_tracker: std::sync::Mutex<crate::verify_cold_negative::Tracker>,
    #[cfg(feature = "isolated-test")]
    screen_capture_stamps:
        parking_lot::RwLock<std::collections::HashMap<String, ScreenCaptureStamp>>,
}

pub(crate) struct FeedSourceUpdate {
    update: Option<SourceUpdate<ObservationFeedValue, ObservationEdge>>,
    wake: Arc<Notify>,
}

/// 注册表写入的 RAII 票；正常结束只唤醒采样，panic 则保留 gap。
pub(crate) struct RegistrySourceUpdate(Option<FeedSourceUpdate>);

impl Drop for RegistrySourceUpdate {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            if let Some(update) = self.0.take() {
                update.finish(Vec::new());
            }
        }
    }
}

impl FeedSourceUpdate {
    #[cfg(feature = "isolated-test")]
    pub(crate) fn source_revision(&self) -> Option<u64> {
        self.update.as_ref().map(SourceUpdate::source_revision)
    }

    pub fn finish(mut self, edges: Vec<ObservationEdge>) {
        self.update
            .take()
            .expect("source update consumed")
            .finish(edges);
        self.wake.notify_one();
    }
}

impl Drop for FeedSourceUpdate {
    fn drop(&mut self) {
        if let Some(update) = self.update.take() {
            drop(update);
            self.wake.notify_one();
        }
    }
}

impl AgentObservationFeed {
    pub fn new(epoch: impl Into<String>) -> Self {
        Self {
            feed: ObservationFeed::new(
                epoch,
                ObservationFeedValue {
                    initialized: false,
                    instances: Vec::new(),
                },
            ),
            sampling: parking_lot::Mutex::new(()),
            wake: Arc::new(Notify::new()),
            stop_tx: watch::channel(false).0,
            started: AtomicBool::new(false),
            #[cfg(feature = "isolated-test")]
            g2_setup: Default::default(),
            #[cfg(feature = "isolated-test")]
            slow_tracker: std::sync::Mutex::new(crate::verify_slow_discovery::Tracker::default()),
            #[cfg(feature = "isolated-test")]
            cold_negative_tracker: std::sync::Mutex::new(
                crate::verify_cold_negative::Tracker::default(),
            ),
            #[cfg(feature = "isolated-test")]
            screen_capture_stamps: parking_lot::RwLock::default(),
        }
    }

    #[cfg(feature = "isolated-test")]
    pub(crate) fn replace_cold_negative_scan(
        &self,
        scan: Option<(u64, bool, u64, Vec<crate::verify_cold_negative::ScanRow>)>,
    ) {
        if let Ok(mut tracker) = self.cold_negative_tracker.lock() {
            if let Some((seq, slow, source, rows)) = scan {
                tracker.replace(seq, slow, source, rows);
            } else {
                tracker.clear();
            }
        }
    }

    #[cfg(feature = "isolated-test")]
    pub(crate) fn cold_negative_current(
        &self,
        pane: &str,
        agent: &str,
        pty: &PtyObservationIdentity,
        process: crate::verify_cold_negative::ProcessIdentity,
        epoch: &str,
        baseline: u64,
        fence: u64,
        completed_scan: u64,
    ) -> Option<(crate::verify_cold_negative::Candidate, u64, bool, u64)> {
        // 锁序：gear → feed source → cold tracker；不在闭包内读进程、writer 或 I/O。
        self.with_current_source(
            || (),
            |_, source| {
                let tracker = self.cold_negative_tracker.lock().ok()?;
                let candidate = tracker.after(pane, pty, fence)?;
                if candidate.scan_seq != completed_scan
                    || candidate.process != process
                    || source.frame.epoch != epoch
                    || !tracker.continuous(epoch, baseline, source.frame.revision)
                    || !candidate.sampled_current_source(
                        source.source_revision,
                        source.sampled_source_revision,
                        source.gap_pending,
                        !source.pending_edges.is_empty(),
                        source.frame.gap,
                        source.frame.value.initialized,
                    )
                {
                    return None;
                }
                let rows: Vec<_> = source
                    .frame
                    .value
                    .instances
                    .iter()
                    .filter(|row| row.pane_id == pane)
                    .take(2)
                    .map(|row| {
                        let anchor = row.anchor.as_ref();
                        let anchored = row.projection.is_some()
                            && anchor.is_some_and(|a| {
                                a.pane_id == row.pane_id
                                    && a.agent_id == row.agent_id
                                    && row.generation.as_deref() == Some(a.generation.as_str())
                                    && row.session_id.as_deref() == Some(a.pty.session_id.as_str())
                            });
                        crate::verify_cold_negative::ProjectionRow {
                            agent: row.agent_id.clone(),
                            pty: anchor.map(|a| a.pty.clone()),
                            anchored,
                        }
                    })
                    .collect();
                let present = crate::verify_cold_negative::classify_projection(&rows, agent, pty)?;
                Some((
                    candidate,
                    source.frame.revision,
                    present,
                    source.source_revision,
                ))
            },
        )
        .flatten()
    }

    #[cfg(feature = "isolated-test")]
    pub(crate) fn stage_slow_scan(
        &self,
        pane: &str,
        candidate: Option<crate::verify_slow_discovery::Candidate>,
        why: Option<crate::verify_slow_discovery::CandidateMissing>,
        epoch: &str,
        revision: u64,
        gap: bool,
    ) {
        if let Ok(mut tracker) = self.slow_tracker.lock() {
            tracker.stage_scan_diagnostic(pane, candidate, why, epoch, revision, gap);
        }
    }

    #[cfg(feature = "isolated-test")]
    pub(crate) fn finish_slow_scan(&self, seen: &std::collections::HashSet<String>) {
        if let Ok(mut tracker) = self.slow_tracker.lock() {
            tracker.finish_scan(seen);
        }
    }

    #[cfg(feature = "isolated-test")]
    pub(crate) fn slow_discovery_proof(
        &self,
        pane: &str,
        agent: &str,
        generation: &str,
        pty: &PtyObservationIdentity,
        epoch: &str,
        revision: u64,
        baseline_revision: u64,
    ) -> Option<crate::verify_slow_discovery::SlowDiscoveryProof> {
        self.slow_tracker.lock().ok()?.proof_for(
            pane,
            agent,
            generation,
            pty,
            epoch,
            revision,
            baseline_revision,
        )
    }

    #[cfg(feature = "isolated-test")]
    pub(crate) fn slow_discovery_diagnostic(
        &self,
        pane: &str,
        agent: &str,
        generation: &str,
        pty: &PtyObservationIdentity,
        epoch: &str,
        revision: u64,
        baseline_revision: u64,
    ) -> Result<crate::verify_slow_discovery::SlowDiscoveryProof, &'static str> {
        let tracker = self
            .slow_tracker
            .lock()
            .map_err(|_| "tracker_unavailable")?;
        if let Some(proof) = tracker.proof_for(
            pane,
            agent,
            generation,
            pty,
            epoch,
            revision,
            baseline_revision,
        ) {
            Ok(proof)
        } else {
            Err(tracker.diagnose_for(
                pane,
                agent,
                generation,
                pty,
                epoch,
                revision,
                baseline_revision,
            ))
        }
    }

    /// watcher 持现有 source update 时整轮替换；缺失和超限轮清掉旧来源。
    #[cfg(feature = "isolated-test")]
    pub(crate) fn replace_screen_capture_stamps(
        &self,
        stamps: std::collections::HashMap<String, ScreenCaptureStamp>,
    ) {
        const MAX_SCREEN_STAMPS: usize = 128;
        let mut current = self.screen_capture_stamps.write();
        if stamps.len() > MAX_SCREEN_STAMPS {
            current.clear();
        } else {
            *current = stamps;
        }
    }

    #[cfg(feature = "isolated-test")]
    pub(crate) fn screen_capture_stamp(
        &self,
        anchor: &StrongObservationAnchor,
        screen: &kaya_core::agents::observation::screen::ScreenObservation,
    ) -> Option<ScreenCaptureStamp> {
        self.screen_capture_stamps
            .read()
            .get(&anchor.pane_id)
            .filter(|stamp| {
                stamp.matches(
                    &anchor.agent_id,
                    &anchor.generation,
                    &anchor.pty.writer_registration,
                    screen,
                )
            })
            .cloned()
    }

    pub fn snapshot(&self) -> Arc<ObservationFrame<ObservationFeedValue, ObservationEdge>> {
        self.feed.snapshot()
    }

    pub fn subscribe(
        &self,
    ) -> (
        Arc<ObservationFrame<ObservationFeedValue, ObservationEdge>>,
        ObservationReceiver<ObservationFeedValue, ObservationEdge>,
    ) {
        self.feed.subscribe()
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.stop_tx.subscribe()
    }

    pub fn begin_source_update(&self) -> FeedSourceUpdate {
        FeedSourceUpdate {
            update: Some(self.feed.begin_source_update()),
            wake: self.wake.clone(),
        }
    }

    pub fn registry_source_update(&self) -> RegistrySourceUpdate {
        RegistrySourceUpdate(Some(self.begin_source_update()))
    }

    pub fn attach_registry(
        self: &Arc<Self>,
        registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    ) {
        let weak_feed = Arc::downgrade(self);
        registry.set_observation_update_hook(Some(Arc::new(move || -> Box<dyn Send> {
            match weak_feed.upgrade() {
                Some(feed) => Box::new(feed.registry_source_update()),
                None => Box::new(()),
            }
        })));
    }

    pub fn sample_with(&self, sample: impl FnOnce() -> ObservationFeedValue) -> SampleOutcome {
        if *self.stop_tx.borrow() {
            return SampleOutcome::Stopped;
        }
        let Some(_single) = self.sampling.try_lock() else {
            return SampleOutcome::Busy;
        };
        let Some(ticket) = self.feed.begin_capture() else {
            return SampleOutcome::Stale;
        };
        let value = sample();
        if *self.stop_tx.borrow() {
            return SampleOutcome::Stopped;
        }
        match self.feed.publish(ticket, value) {
            Ok(Some(frame)) => {
                #[cfg(feature = "isolated-test")]
                if let Some(setup) = self.g2_setup.lock().as_mut() {
                    setup.observe(&frame);
                }
                #[cfg(feature = "isolated-test")]
                if let Ok(mut tracker) = self.cold_negative_tracker.lock() {
                    tracker.record_frame(
                        &frame.epoch,
                        frame.revision,
                        frame.gap,
                        frame.value.initialized,
                    );
                }
                #[cfg(feature = "isolated-test")]
                if let Ok(mut tracker) = self.slow_tracker.lock() {
                    crate::verify_slow_discovery::published(&mut tracker, &frame);
                }
                SampleOutcome::Published
            }
            Ok(None) => SampleOutcome::Unchanged,
            Err(_) => SampleOutcome::Stale,
        }
    }

    pub fn with_current_source<T, R>(
        &self,
        sample: impl FnOnce() -> T,
        commit: impl FnOnce(T, ObservationSourceView<'_, ObservationFeedValue, ObservationEdge>) -> R,
    ) -> Option<R> {
        let ticket = self.feed.begin_capture()?;
        let value = sample();
        self.feed
            .with_current_source(&ticket, |source| {
                (!*self.stop_tx.borrow()).then(|| commit(value, source))
            })
            .flatten()
    }

    /// 隔离验收：只在所有源更新已发布且没有待发边沿时取得发布水位。
    /// 它不是进程、授权或安全真值；调用方仍须连续消费订阅并拒绝 gap。
    #[cfg(feature = "isolated-test")]
    pub(crate) fn verification_publication_fence(&self) -> Option<(String, u64)> {
        self.with_verified_publication(|frame| (frame.epoch.clone(), frame.revision))
    }

    #[cfg(feature = "isolated-test")]
    fn with_verified_publication<R>(
        &self,
        read: impl FnOnce(&ObservationFrame<ObservationFeedValue, ObservationEdge>) -> R,
    ) -> Option<R> {
        self.with_current_source(
            || (),
            |(), source| {
                (source.frame.value.initialized
                    && !source.frame.gap
                    && !source.gap_pending
                    && source.pending_edges.is_empty()
                    && source.sampled_source_revision == Some(source.source_revision))
                .then(|| read(source.frame))
            },
        )
        .flatten()
    }

    #[cfg(feature = "isolated-test")]
    pub(crate) fn freeze_g2_setup(
        &self,
        expected: &[crate::verify_g2_safety::ExpectedPaneBinding],
    ) -> bool {
        // 发布帧与资格账本在 sampling 锁下一同推进，开窗不会略过两者之间的更新。
        let _sample = self.sampling.lock();
        self.with_verified_publication(|frame| {
            let mut setup = self.g2_setup.lock();
            if let Some(frozen) = setup.as_ref() {
                return frozen.matches(frame, Some(expected));
            }
            *setup = crate::verify_g2_safety::FrozenG2Setup::capture(frame, expected);
            setup.is_some()
        })
        .unwrap_or(false)
    }

    #[cfg(feature = "isolated-test")]
    pub(crate) fn g2_setup_current(
        &self,
        expected: Option<&[crate::verify_g2_safety::ExpectedPaneBinding]>,
    ) -> bool {
        let _sample = self.sampling.lock();
        self.with_verified_publication(|frame| {
            self.g2_setup
                .lock()
                .as_ref()
                .is_some_and(|frozen| frozen.matches(frame, expected))
        })
        .unwrap_or(false)
    }

    /// watcher 的身份失效通知可在同水位发出，发布去重不会抹去这段失效。
    #[cfg(feature = "isolated-test")]
    pub(crate) fn invalidate_g2_setup(&self, panes: &[String]) {
        if !panes.is_empty() {
            if let Some(setup) = self.g2_setup.lock().as_mut() {
                setup.invalidate();
            }
        }
    }

    /// 启动一次，串行取样；源变化立即唤醒，空闲也每秒重算过期。
    pub fn start(
        self: &Arc<Self>,
        sample: impl Fn() -> ObservationFeedValue + Send + Sync + 'static,
    ) {
        if *self.stop_tx.borrow() || self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let feed = self.clone();
        let sample = Arc::new(sample);
        tauri::async_runtime::spawn(async move {
            loop {
                if *feed.stop_tx.borrow() {
                    break;
                }
                let worker = feed.clone();
                let sample = sample.clone();
                let _ =
                    tauri::async_runtime::spawn_blocking(move || worker.sample_with(|| sample()))
                        .await;
                if *feed.stop_tx.borrow() {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {},
                    _ = feed.wake.notified() => {},
                }
            }
        });
    }

    pub fn shutdown(&self) {
        // 与 publish 通过源版本互斥：停机信号生效后旧采样不可发布。
        let invalidation = self.feed.begin_source_update();
        self.stop_tx.send_replace(true);
        drop(invalidation);
        self.wake.notify_one();
    }
}

pub(crate) fn screen_anchor_matches(
    captured_writer: Option<&str>,
    generation: Option<&str>,
    current_generation: Option<&str>,
    before: Option<&PtyObservationIdentity>,
    after: Option<&PtyObservationIdentity>,
) -> bool {
    match (
        captured_writer,
        generation,
        current_generation,
        before,
        after,
    ) {
        (Some(writer), Some(generation), Some(current), Some(before), Some(after)) => {
            !writer.is_empty()
                && !generation.is_empty()
                && generation == current
                && before == after
                && writer == before.writer_registration
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "isolated-test")]
    #[test]
    fn publication_fence_requires_initialized_sample_and_drained_source() {
        let feed = AgentObservationFeed::new("epoch");
        assert!(feed.verification_publication_fence().is_none());
        let initialized = || ObservationFeedValue {
            initialized: true,
            instances: vec![],
        };
        assert_eq!(feed.sample_with(initialized), SampleOutcome::Published);
        assert_eq!(
            feed.verification_publication_fence(),
            Some(("epoch".into(), 1))
        );
        let update = feed.begin_source_update();
        assert!(feed.verification_publication_fence().is_none());
        update.finish(vec![]);
        assert!(feed.verification_publication_fence().is_none());
        assert_eq!(feed.sample_with(initialized), SampleOutcome::Unchanged);
        assert_eq!(
            feed.verification_publication_fence(),
            Some(("epoch".into(), 1))
        );
    }

    #[cfg(feature = "isolated-test")]
    #[test]
    fn publication_fence_rejects_pending_edges_gap_and_shutdown() {
        let feed = AgentObservationFeed::new("epoch");
        let initialized = || ObservationFeedValue {
            initialized: true,
            instances: vec![],
        };
        assert_eq!(feed.sample_with(initialized), SampleOutcome::Published);
        feed.begin_source_update().finish(vec![ObservationEdge {
            pane_id: "p".into(),
            agent_id: "a".into(),
            generation: "g".into(),
            writer_registration: "w".into(),
            native: None,
            kind: ObservationEdgeKind::Idle,
        }]);
        assert!(feed.verification_publication_fence().is_none());
        assert_eq!(feed.sample_with(initialized), SampleOutcome::Published);
        assert_eq!(
            feed.verification_publication_fence(),
            Some(("epoch".into(), 2))
        );
        drop(feed.begin_source_update());
        assert!(feed.verification_publication_fence().is_none());
        assert_eq!(feed.sample_with(initialized), SampleOutcome::Published);
        assert!(feed.verification_publication_fence().is_none());
        feed.shutdown();
        assert!(feed.verification_publication_fence().is_none());
    }

    #[test]
    fn captured_writer_and_generation_must_match_both_pty_samples() {
        let old = PtyObservationIdentity {
            session_id: "session-a".into(),
            writer_registration: "writer-a".into(),
        };
        let replaced = PtyObservationIdentity {
            session_id: "session-b".into(),
            writer_registration: "writer-b".into(),
        };
        assert!(screen_anchor_matches(
            Some("writer-a"),
            Some("12:34"),
            Some("12:34"),
            Some(&old),
            Some(&old)
        ));
        assert!(!screen_anchor_matches(
            None,
            Some("12:34"),
            Some("12:34"),
            Some(&old),
            Some(&old)
        ));
        assert!(!screen_anchor_matches(
            Some("writer-a"),
            Some("12:34"),
            Some("12:34"),
            Some(&old),
            Some(&replaced)
        ));
        assert!(!screen_anchor_matches(
            Some("writer-a"),
            Some("12:34"),
            Some("12:35"),
            Some(&old),
            Some(&old)
        ));
        assert!(!screen_anchor_matches(
            Some("writer-a"),
            Some("12:34"),
            None,
            Some(&old),
            Some(&old)
        ));
    }

    #[test]
    fn concurrent_source_update_discards_sample_without_advancing_freshness() {
        let feed = AgentObservationFeed::new("epoch");
        let result = feed.sample_with(|| {
            let update = feed.begin_source_update();
            update.finish(vec![]);
            ObservationFeedValue {
                initialized: true,
                instances: vec![],
            }
        });
        assert_eq!(result, SampleOutcome::Stale);
        assert!(!feed.snapshot().value.initialized);
        assert_eq!(
            feed.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: vec![]
            }),
            SampleOutcome::Published
        );
        assert_eq!(
            feed.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: vec![]
            }),
            SampleOutcome::Unchanged
        );
    }

    #[test]
    fn snapshot_wire_uses_decimal_revision_and_hides_pty_anchor() {
        let service = AgentObservationFeed::new("epoch");
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &registry,
            "pane",
            "agent",
            kaya_core::agents::state_registry::AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        let instance = kaya_core::agents::state_registry::snapshot(&registry)
            .pop()
            .unwrap()
            .1;
        let projection = kaya_core::agents::state_projection::project_instance(
            kaya_core::agents::state_projection::ProjectionInput {
                pane_id: "pane".into(),
                instance,
                native: None,
                writer_epoch: Some("private-writer".into()),
                now_ms: 0,
                compatibility: None,
            },
        );
        assert_eq!(
            service.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: vec![FeedInstance {
                    #[cfg(feature = "isolated-test")]
                    screen_captured_at: None,
                    #[cfg(feature = "isolated-test")]
                    screen_input_state: None,
                    #[cfg(feature = "isolated-test")]
                    screen_capture_stamp: None,
                    pane_id: "pane".into(),
                    agent_id: "agent".into(),
                    generation: Some("12:34".into()),
                    projection: Some(projection),
                    session_id: None,
                    automation_scope: Some(super::super::AutomationScopeDto {
                        scope_id: "scope".into(),
                        revision: "9".into(),
                        state: kaya_core::agents::observation::AutomationScopeState::Paused,
                        reason: kaya_core::agents::observation::FenceReason::NativeInterrupt
                    }),
                    anchor: Some(StrongObservationAnchor {
                        cli_process: CliProcessEvidence::NotRequested,
                        device_id: None,
                        pane_id: "pane".into(),
                        agent_id: "agent".into(),
                        generation: "12:34".into(),
                        pty: PtyObservationIdentity {
                            session_id: "private-session".into(),
                            writer_registration: "private-writer".into()
                        },
                        native: None,
                    }),
                }],
            }),
            SampleOutcome::Published
        );
        let wire = serde_json::to_value(FeedSnapshotDto::from_frame(service.snapshot())).unwrap();
        assert_eq!(wire["revision"], "1");
        assert_eq!(wire["epoch"], "epoch");
        assert_eq!(
            wire["value"]["instances"][0]["automation_scope"]["revision"],
            "9"
        );
        assert!(wire.get("edges").is_none());
        assert_eq!(wire["value"]["instances"][0]["pane_id"], "pane");
        assert_eq!(
            wire["value"]["instances"][0]["session_id"],
            "private-session"
        );
        assert!(!wire.to_string().contains("private-writer"));
    }

    #[test]
    fn unanchored_instance_never_exports_a_pty_session() {
        let service = AgentObservationFeed::new("epoch");
        service.sample_with(|| ObservationFeedValue {
            initialized: true,
            instances: vec![FeedInstance {
                #[cfg(feature = "isolated-test")]
                screen_captured_at: None,
                #[cfg(feature = "isolated-test")]
                screen_input_state: None,
                #[cfg(feature = "isolated-test")]
                screen_capture_stamp: None,
                pane_id: "pane".into(),
                agent_id: "agent".into(),
                generation: None,
                projection: None,
                session_id: None,
                automation_scope: None,
                anchor: None,
            }],
        });
        let wire = serde_json::to_value(FeedSnapshotDto::from_frame(service.snapshot())).unwrap();
        assert!(wire["value"]["instances"][0].get("session_id").is_none());
    }

    #[tokio::test]
    async fn timer_samples_again_and_shutdown_stops_future_samples() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let feed = Arc::new(AgentObservationFeed::new("epoch"));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_sample = calls.clone();
        feed.start(move || {
            calls_for_sample.fetch_add(1, Ordering::SeqCst);
            ObservationFeedValue {
                initialized: true,
                instances: vec![],
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            while calls.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("1s sampler did not run twice");
        feed.shutdown();
        let count = calls.load(Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        assert_eq!(calls.load(Ordering::SeqCst), count);
    }

    #[test]
    fn shutdown_during_sampling_discards_candidate() {
        let feed = AgentObservationFeed::new("epoch");
        let outcome = feed.sample_with(|| {
            feed.shutdown();
            ObservationFeedValue {
                initialized: true,
                instances: vec![],
            }
        });
        assert_eq!(outcome, SampleOutcome::Stopped);
        assert!(!feed.snapshot().value.initialized);
    }

    #[test]
    fn in_flight_source_update_prevents_capture() {
        let feed = AgentObservationFeed::new("epoch");
        let update = feed.begin_source_update();
        assert_eq!(
            feed.sample_with(|| panic!("source update is in flight")),
            SampleOutcome::Stale
        );
        update.finish(vec![]);
    }

    #[test]
    fn attached_registry_writes_reject_a_concurrent_sample_without_a_false_gap() {
        use kaya_core::agents::state_registry::{new_agent_state_registry, seed, AgentRunState};
        let feed = Arc::new(AgentObservationFeed::new("epoch"));
        let registry = new_agent_state_registry();
        feed.attach_registry(&registry);
        let value = || ObservationFeedValue {
            initialized: true,
            instances: vec![],
        };
        assert_eq!(
            feed.sample_with(|| {
                seed(
                    &registry,
                    "pane",
                    "codex",
                    AgentRunState::Idle,
                    String::new(),
                    vec![],
                    None,
                );
                value()
            }),
            SampleOutcome::Stale
        );
        assert_eq!(feed.sample_with(value), SampleOutcome::Published);
        assert!(!feed.snapshot().gap);
    }
}
