//! 只读观察帧的有界发布；源写入和采样由调用方负责。
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

const SOURCE_EDGE_LIMIT: usize = 128;
const SUBSCRIBER_FRAME_LIMIT: usize = 32;

#[derive(Debug)]
pub struct ObservationFrame<T, E> {
    pub epoch: String,
    pub revision: u64,
    pub value: T,
    pub edges: Vec<E>,
    /// 源边沿不完整；订阅者自身落后另通过 `ObservationEvent::Gap` 表示。
    pub gap: bool,
}

struct Subscriber<T, E> {
    frames: VecDeque<Arc<ObservationFrame<T, E>>>,
    gap: bool,
    needs_recovery: bool,
    notify: Arc<Notify>,
}

struct State<T, E> {
    frame: Arc<ObservationFrame<T, E>>,
    source_revision: u64,
    #[cfg(feature = "isolated-test")]
    sampled_source_revision: Option<u64>,
    in_flight: usize,
    edges: VecDeque<E>,
    source_gap: bool,
    subscribers: HashMap<u64, Subscriber<T, E>>,
    next_subscriber: u64,
}

pub struct ObservationFeed<T, E> {
    state: Arc<Mutex<State<T, E>>>,
}

impl<T, E> Clone for ObservationFeed<T, E> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

/// 在修改源之前取得，必须在源写入落定后 finish；中途丢弃会产生源 gap。
pub struct SourceUpdate<T, E> {
    state: Option<Arc<Mutex<State<T, E>>>>,
    #[cfg(feature = "isolated-test")]
    source_revision: u64,
}

/// 捕获签发时的源版本及发布水位，并绑定其来源 feed。
pub struct ObservationCapture<T, E> {
    state: Arc<Mutex<State<T, E>>>,
    source_revision: u64,
    published_revision: u64,
}

/// 在源锁内可读，调用方可拒绝尚未发布/消费的语义边沿。
pub struct ObservationSourceView<'a, T, E> {
    pub frame: &'a ObservationFrame<T, E>,
    pub pending_edges: &'a VecDeque<E>,
    pub gap_pending: bool,
    #[cfg(feature = "isolated-test")]
    pub source_revision: u64,
    #[cfg(feature = "isolated-test")]
    pub sampled_source_revision: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleObservationCapture;

pub enum ObservationEvent<T, E> {
    Frame(Arc<ObservationFrame<T, E>>),
    /// 该订阅落后；接收方必须先调用 recover 取得原子水位。
    Gap,
}

pub struct ObservationReceiver<T, E> {
    state: Arc<Mutex<State<T, E>>>,
    id: u64,
    notify: Arc<Notify>,
}

impl<T, E> ObservationFeed<T, E> {
    pub fn new(epoch: impl Into<String>, initial: T) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                frame: Arc::new(ObservationFrame {
                    epoch: epoch.into(),
                    revision: 0,
                    value: initial,
                    edges: Vec::new(),
                    gap: false,
                }),
                source_revision: 0,
                #[cfg(feature = "isolated-test")]
                sampled_source_revision: None,
                in_flight: 0,
                edges: VecDeque::new(),
                source_gap: false,
                subscribers: HashMap::new(),
                next_subscriber: 0,
            })),
        }
    }

    pub fn snapshot(&self) -> Arc<ObservationFrame<T, E>> {
        Arc::clone(&self.state.lock().unwrap().frame)
    }

    /// 当前水位和后续队列在同一锁内登记，交接不漏帧。
    pub fn subscribe(&self) -> (Arc<ObservationFrame<T, E>>, ObservationReceiver<T, E>) {
        let mut state = self.state.lock().unwrap();
        let id = state.next_subscriber;
        state.next_subscriber = id
            .checked_add(1)
            .expect("observation subscriber id exhausted");
        let notify = Arc::new(Notify::new());
        state.subscribers.insert(
            id,
            Subscriber {
                frames: VecDeque::new(),
                gap: false,
                needs_recovery: false,
                notify: Arc::clone(&notify),
            },
        );
        (
            Arc::clone(&state.frame),
            ObservationReceiver {
                state: Arc::clone(&self.state),
                id,
                notify,
            },
        )
    }

    pub fn begin_source_update(&self) -> SourceUpdate<T, E> {
        let mut state = self.state.lock().unwrap();
        state.source_revision = state
            .source_revision
            .checked_add(1)
            .expect("observation source revision exhausted");
        state.in_flight = state
            .in_flight
            .checked_add(1)
            .expect("observation source update count exhausted");
        SourceUpdate {
            state: Some(Arc::clone(&self.state)),
            #[cfg(feature = "isolated-test")]
            source_revision: state.source_revision,
        }
    }

    pub fn begin_capture(&self) -> Option<ObservationCapture<T, E>> {
        let state = self.state.lock().unwrap();
        (state.in_flight == 0).then(|| ObservationCapture {
            state: Arc::clone(&self.state),
            source_revision: state.source_revision,
            published_revision: state.frame.revision,
        })
    }

    /// 复验后在同一短锁内同步交付。回调不能再次进入 feed 或执行阻塞 I/O。
    pub fn with_current_source<R>(
        &self,
        capture: &ObservationCapture<T, E>,
        commit: impl FnOnce(ObservationSourceView<'_, T, E>) -> R,
    ) -> Option<R> {
        if !Arc::ptr_eq(&self.state, &capture.state) {
            return None;
        }
        let state = self.state.lock().unwrap();
        (state.in_flight == 0 && state.source_revision == capture.source_revision).then(|| {
            commit(ObservationSourceView {
                frame: state.frame.as_ref(),
                pending_edges: &state.edges,
                gap_pending: state.source_gap,
                #[cfg(feature = "isolated-test")]
                source_revision: state.source_revision,
                #[cfg(feature = "isolated-test")]
                sampled_source_revision: state.sampled_source_revision,
            })
        })
    }
}

impl<T: PartialEq, E> ObservationFeed<T, E> {
    /// 票已过期返回 Err，成功但语义不变返回 Ok(None)；旧票不消费源边沿。
    pub fn publish(
        &self,
        capture: ObservationCapture<T, E>,
        value: T,
    ) -> Result<Option<Arc<ObservationFrame<T, E>>>, StaleObservationCapture> {
        if !Arc::ptr_eq(&self.state, &capture.state) {
            return Err(StaleObservationCapture);
        }
        let mut state = self.state.lock().unwrap();
        if state.in_flight != 0
            || state.source_revision != capture.source_revision
            || state.frame.revision != capture.published_revision
        {
            return Err(StaleObservationCapture);
        }
        // 只有真实成功的 capture 才登记，包括语义不变的采样。
        #[cfg(feature = "isolated-test")]
        {
            state.sampled_source_revision = Some(capture.source_revision);
        }
        if state.frame.value == value && state.edges.is_empty() && !state.source_gap {
            return Ok(None);
        }
        let revision = state
            .frame
            .revision
            .checked_add(1)
            .expect("observation revision exhausted");
        let frame = Arc::new(ObservationFrame {
            epoch: state.frame.epoch.clone(),
            revision,
            value,
            edges: state.edges.drain(..).collect(),
            gap: std::mem::take(&mut state.source_gap),
        });
        state.frame = Arc::clone(&frame);
        for sub in state.subscribers.values_mut() {
            if sub.needs_recovery || sub.gap {
                continue;
            }
            if sub.frames.len() == SUBSCRIBER_FRAME_LIMIT {
                sub.frames.clear();
                sub.gap = true;
            } else {
                sub.frames.push_back(Arc::clone(&frame));
            }
            sub.notify.notify_one();
        }
        Ok(Some(frame))
    }
}

impl<T, E> SourceUpdate<T, E> {
    /// 只供隔离诊断绑定真实源更新票；不影响发布或生产权威。
    #[cfg(feature = "isolated-test")]
    pub fn source_revision(&self) -> u64 {
        self.source_revision
    }

    pub fn finish(mut self, mut edges: Vec<E>) {
        // 大批输入的裁剪在锁外完成，源票仍保持在途。
        let overflow = edges.len() > SOURCE_EDGE_LIMIT;
        if overflow {
            edges = edges.split_off(edges.len() - SOURCE_EDGE_LIMIT);
        }
        let inner = self.state.take().expect("source update already finished");
        let mut state = inner.lock().unwrap();
        state.source_gap |= overflow;
        for edge in edges {
            if state.edges.len() == SOURCE_EDGE_LIMIT {
                state.edges.pop_front();
                state.source_gap = true;
            }
            state.edges.push_back(edge);
        }
        state.in_flight -= 1;
    }
}

impl<T, E> Drop for SourceUpdate<T, E> {
    fn drop(&mut self) {
        if let Some(inner) = self.state.take() {
            let mut state = inner.lock().unwrap();
            state.source_gap = true;
            state.in_flight -= 1;
        }
    }
}

impl<T, E> ObservationReceiver<T, E> {
    pub fn try_recv(&mut self) -> Option<ObservationEvent<T, E>> {
        let mut state = self.state.lock().unwrap();
        let sub = state
            .subscribers
            .get_mut(&self.id)
            .expect("active observation subscriber");
        if sub.gap {
            sub.gap = false;
            sub.needs_recovery = true;
            return Some(ObservationEvent::Gap);
        }
        if sub.needs_recovery {
            return None;
        }
        sub.frames.pop_front().map(ObservationEvent::Frame)
    }

    /// 落后后丢弃旧队列，原子读取水位并继续接收后续帧。
    pub fn recover(&mut self) -> Option<Arc<ObservationFrame<T, E>>> {
        let mut state = self.state.lock().unwrap();
        let sub = state
            .subscribers
            .get_mut(&self.id)
            .expect("active observation subscriber");
        if !sub.needs_recovery {
            return None;
        }
        sub.frames.clear();
        sub.needs_recovery = false;
        Some(Arc::clone(&state.frame))
    }

    pub async fn recv(&mut self) -> ObservationEvent<T, E> {
        loop {
            let notify = Arc::clone(&self.notify);
            let notified = notify.notified();
            if let Some(event) = self.try_recv() {
                return event;
            }
            notified.await;
        }
    }
}

impl<T, E> Drop for ObservationReceiver<T, E> {
    fn drop(&mut self) {
        self.state.lock().unwrap().subscribers.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "isolated-test")]
    #[test]
    fn unchanged_sample_records_the_real_source_watermark_without_new_frame() {
        let feed = ObservationFeed::<_, ()>::new("epoch", 7);
        let update = feed.begin_source_update();
        let source = update.source_revision();
        update.finish(vec![]);
        let ticket = feed.begin_capture().unwrap();
        assert_eq!(
            feed.with_current_source(&ticket, |view| view.sampled_source_revision),
            Some(None)
        );
        assert!(feed.publish(ticket, 7).unwrap().is_none());
        let ticket = feed.begin_capture().unwrap();
        feed.with_current_source(&ticket, |view| {
            assert_eq!(view.sampled_source_revision, Some(source));
            assert_eq!(view.source_revision, source);
            assert_eq!(view.frame.revision, 0);
        })
        .unwrap();
    }

    #[cfg(feature = "isolated-test")]
    #[test]
    fn stale_capture_does_not_record_a_completed_source_watermark() {
        let feed = ObservationFeed::<_, ()>::new("epoch", 7);
        let ticket = feed.begin_capture().unwrap();
        let update = feed.begin_source_update();
        assert!(feed.publish(ticket, 7).is_err());
        update.finish(vec![]);
        let current = feed.begin_capture().unwrap();
        assert_eq!(
            feed.with_current_source(&current, |view| view.sampled_source_revision),
            Some(None)
        );
    }

    #[test]
    fn completed_mutation_between_sampling_and_commit_cannot_publish_old_evidence() {
        let feed = ObservationFeed::<_, &str>::new("epoch", 0);
        let old = feed.begin_capture().unwrap();
        feed.begin_source_update().finish(vec!["replacement"]);
        let mut committed = false;
        assert!(feed
            .with_current_source(&old, |_| committed = true)
            .is_none());
        assert!(!committed);
        let fresh = feed.begin_capture().unwrap();
        assert!(feed
            .with_current_source(&fresh, |source| {
                assert_eq!(source.frame.revision, 0);
                assert_eq!(source.pending_edges.front(), Some(&"replacement"));
                committed = true;
            })
            .is_some());
        assert!(committed);
        assert_eq!(
            feed.publish(fresh, 1).unwrap().unwrap().edges,
            ["replacement"]
        );
    }

    #[test]
    fn capture_rejects_source_updates_and_stale_publications_without_losing_edges() {
        let feed = ObservationFeed::<_, &str>::new("epoch", 0);
        let initial = feed.snapshot();
        assert_eq!(initial.revision, 0);
        let update = feed.begin_source_update();
        assert!(feed.begin_capture().is_none());
        update.finish(vec!["busy"]);
        let old = feed.begin_capture().unwrap();
        feed.begin_source_update().finish(vec!["waiting", "idle"]);
        assert!(feed.publish(old, 1).is_err());
        let capture = feed.begin_capture().unwrap();
        let frame = feed.publish(capture, 1).unwrap().unwrap();
        assert_eq!(frame.edges, vec!["busy", "waiting", "idle"]);
        assert!(!frame.gap);
        assert_eq!(frame.revision, 1);
        let a = feed.begin_capture().unwrap();
        let b = feed.begin_capture().unwrap();
        assert!(feed.publish(a, 2).unwrap().is_some());
        assert!(feed.publish(b, 3).is_err());
    }

    #[test]
    fn abandoned_update_and_source_overflow_become_visible_gap() {
        let feed = ObservationFeed::<_, usize>::new("epoch", 0);
        drop(feed.begin_source_update());
        let frame = feed
            .publish(feed.begin_capture().unwrap(), 0)
            .unwrap()
            .unwrap();
        assert!(frame.gap);
        feed.begin_source_update().finish((0..129).collect());
        let frame = feed
            .publish(feed.begin_capture().unwrap(), 0)
            .unwrap()
            .unwrap();
        assert!(frame.gap);
        assert_eq!(frame.edges.len(), 128);
        assert_eq!(frame.edges[0], 1);
        assert_eq!(frame.edges[127], 128);
    }

    #[test]
    fn subscribe_and_recover_are_atomic_and_lag_is_distinct_from_source_gap() {
        let feed = ObservationFeed::<_, ()>::new("epoch", 0);
        let (first, mut rx) = feed.subscribe();
        assert_eq!(first.revision, 0);
        for value in 1..=33 {
            feed.publish(feed.begin_capture().unwrap(), value)
                .unwrap()
                .unwrap();
        }
        assert!(matches!(rx.try_recv(), Some(ObservationEvent::Gap)));
        let recovered = rx.recover().unwrap();
        assert_eq!(recovered.value, 33);
        assert!(!recovered.gap);
        assert!(rx.try_recv().is_none());
        feed.publish(feed.begin_capture().unwrap(), 34)
            .unwrap()
            .unwrap();
        match rx.try_recv().unwrap() {
            ObservationEvent::Frame(frame) => assert_eq!(frame.value, 34),
            ObservationEvent::Gap => panic!("unexpected subscription gap"),
        }
        let (snapshot, mut next) = feed.subscribe();
        assert_eq!(snapshot.value, 34);
        feed.publish(feed.begin_capture().unwrap(), 35)
            .unwrap()
            .unwrap();
        assert!(
            matches!(next.try_recv(), Some(ObservationEvent::Frame(frame)) if frame.value == 35)
        );
    }

    #[test]
    fn pending_subscription_gap_cannot_be_cleared_before_delivery() {
        let feed = ObservationFeed::<_, ()>::new("epoch", 0);
        let (_, mut rx) = feed.subscribe();
        for value in 1..=33 {
            feed.publish(feed.begin_capture().unwrap(), value)
                .unwrap()
                .unwrap();
        }
        assert!(rx.recover().is_none());
        assert!(matches!(rx.try_recv(), Some(ObservationEvent::Gap)));
        assert_eq!(rx.recover().unwrap().value, 33);
        feed.publish(feed.begin_capture().unwrap(), 34)
            .unwrap()
            .unwrap();
        assert!(matches!(rx.try_recv(), Some(ObservationEvent::Frame(f)) if f.value == 34));
    }

    #[test]
    fn overlapping_updates_block_capture_until_both_finish_and_foreign_tickets_fail() {
        let feed = ObservationFeed::<_, &str>::new("epoch", 0);
        let other = ObservationFeed::<_, &str>::new("other", 0);
        let first = feed.begin_source_update();
        let second = feed.begin_source_update();
        first.finish(vec!["busy"]);
        assert!(feed.begin_capture().is_none());
        second.finish(vec!["waiting"]);
        assert!(other.publish(feed.begin_capture().unwrap(), 1).is_err());
        let frame = feed
            .publish(feed.begin_capture().unwrap(), 1)
            .unwrap()
            .unwrap();
        assert_eq!(frame.edges, vec!["busy", "waiting"]);
    }

    #[tokio::test]
    async fn receiver_wakes_for_new_frame() {
        let feed = ObservationFeed::<_, ()>::new("epoch", 0);
        let (_, mut rx) = feed.subscribe();
        let writer = feed.clone();
        let task = tokio::spawn(async move {
            tokio::task::yield_now().await;
            writer
                .publish(writer.begin_capture().unwrap(), 1)
                .unwrap()
                .unwrap();
        });
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .unwrap();
        assert!(matches!(event, ObservationEvent::Frame(frame) if frame.value == 1));
        task.await.unwrap();
    }

    #[test]
    fn unchanged_capture_does_not_publish_or_consume_pending_update() {
        let feed = ObservationFeed::<_, &str>::new("epoch", 7);
        let (_, mut rx) = feed.subscribe();
        assert!(feed
            .publish(feed.begin_capture().unwrap(), 7)
            .unwrap()
            .is_none());
        assert!(rx.try_recv().is_none());
        let stale = feed.begin_capture().unwrap();
        let update = feed.begin_source_update();
        assert!(feed.publish(stale, 8).is_err());
        update.finish(vec!["waiting"]);
        let frame = feed
            .publish(feed.begin_capture().unwrap(), 7)
            .unwrap()
            .unwrap();
        assert_eq!(frame.edges, vec!["waiting"]);
        assert_eq!(frame.revision, 1);
    }
}
