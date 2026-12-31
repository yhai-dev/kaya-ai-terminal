//! 真实任务lease与UI订阅分离。sender替换、WebView卸载都不结束旧任务。
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{agent_events::LlmEventSink, events::LlmEvent};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnIdentity {
    pub process_epoch: String,
    pub runtime_turn_id: String,
    pub conversation_id: String,
    pub turn_id: Option<String>,
    pub turn_origin: String,
    pub inline_optimize_attempt_id: Option<String>,
    pub chat_session_id: Option<String>,
    pub owner_view_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TurnEventStamp {
    pub current_holder: bool,
    pub turn_identity: TurnIdentity,
    pub process_epoch: String,
    pub runtime_turn_id: String,
    pub event_seq: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct TurnSnapshot {
    pub identity: TurnIdentity,
    pub live: bool,
    pub current_holder: bool,
    pub ui_finished: bool,
    pub ui_succeeded: bool,
    pub ui_failed: bool,
    pub watermark: u64,
    /// 仅保留 guard/scrub 后的显示投影，不含推理、授权或队列事件。
    pub display_events: Vec<Value>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LifecycleSnapshot {
    pub process_epoch: String,
    pub registry_revision: u64,
    pub watermark: u64,
    pub turns: Vec<TurnSnapshot>,
}

struct Entry {
    identity: TurnIdentity,
    live: bool,
    activated: bool,
    watermark: u64,
    display_events: Vec<Value>,
    completed_revision: Option<u64>,
    user_projection: Option<Value>,
    retain_completion: bool,
}

#[derive(Default)]
struct Inner {
    revision: u64,
    sequence: u64,
    entries: HashMap<String, Entry>,
    holders: HashMap<String, String>,
    conversation_holders: HashMap<String, String>,
    evicted_terminals: VecDeque<(String, &'static str)>,
}

const MAX_EVICTED_TERMINALS: usize = 1024;

fn classify_display_terminal(events: &[Value]) -> (bool, bool, bool) {
    let ui_finished = events.iter().any(|event| event["kind"] == "chat_finished");
    let ui_failed = events.iter().any(|event| {
        event["kind"] == "chat_finished"
            && (!event["error"].is_null() || event["finish_reason"] == "error")
    });
    let ui_succeeded = !ui_failed
        && events.iter().any(|event| {
            event["kind"] == "chat_finished"
                && event["error"].is_null()
                && !matches!(event["finish_reason"].as_str(), Some("error" | "aborted"))
        });
    (ui_finished, ui_succeeded, ui_failed)
}

fn record_evicted_terminal(inner: &mut Inner, runtime_turn_id: &str, events: &[Value]) {
    let (_, ui_succeeded, ui_failed) = classify_display_terminal(events);
    let disposition = if ui_succeeded {
        "succeeded"
    } else if ui_failed {
        "failed"
    } else {
        "incomplete"
    };
    if let Some(existing) = inner
        .evicted_terminals
        .iter_mut()
        .find(|(id, _)| id == runtime_turn_id)
    {
        existing.1 = disposition;
        return;
    }
    if inner.evicted_terminals.len() >= MAX_EVICTED_TERMINALS {
        inner.evicted_terminals.pop_front();
    }
    inner
        .evicted_terminals
        .push_back((runtime_turn_id.to_owned(), disposition));
}

pub struct TurnLifecycleRegistry {
    epoch: String,
    inner: Mutex<Inner>,
    publication: Mutex<()>,
}

impl Default for TurnLifecycleRegistry {
    fn default() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().to_string(),
            inner: Mutex::new(Inner::default()),
            publication: Mutex::new(()),
        }
    }
}

impl TurnLifecycleRegistry {
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        self: &Arc<Self>,
        conversation_id: String,
        turn_id: Option<String>,
        turn_origin: String,
        inline_optimize_attempt_id: Option<String>,
        chat_session_id: Option<String>,
        owner_view_id: Option<String>,
    ) -> TurnLease {
        let runtime_turn_id = uuid::Uuid::new_v4().to_string();
        let identity = TurnIdentity {
            process_epoch: self.epoch.clone(),
            runtime_turn_id: runtime_turn_id.clone(),
            conversation_id,
            turn_id,
            turn_origin,
            inline_optimize_attempt_id,
            chat_session_id,
            owner_view_id,
        };
        let mut inner = self.inner.lock();
        inner.revision += 1;
        inner.entries.insert(
            runtime_turn_id.clone(),
            Entry {
                identity,
                live: true,
                activated: false,
                watermark: 0,
                display_events: Vec::new(),
                completed_revision: None,
                user_projection: None,
                retain_completion: true,
            },
        );
        TurnLease {
            registry: self.clone(),
            runtime_turn_id,
        }
    }

    /// 同锁取得投影与水位。调用方不能把不匹配的owner/session/conv当作当前holder。
    pub fn snapshot(&self) -> LifecycleSnapshot {
        let inner = self.inner.lock();
        LifecycleSnapshot {
            process_epoch: self.epoch.clone(),
            registry_revision: inner.revision,
            watermark: inner.sequence,
            turns: inner
                .entries
                .values()
                .map(|entry| {
                    let (ui_finished, ui_succeeded, ui_failed) =
                        classify_display_terminal(&entry.display_events);
                    TurnSnapshot {
                        identity: entry.identity.clone(),
                        live: entry.live,
                        watermark: entry.watermark,
                        ui_finished,
                        ui_succeeded,
                        ui_failed,
                        current_holder: inner
                            .conversation_holders
                            .get(&entry.identity.conversation_id)
                            == Some(&entry.identity.runtime_turn_id)
                            && entry.identity.owner_view_id.as_ref().is_none_or(|owner| {
                                inner.holders.get(owner) == Some(&entry.identity.runtime_turn_id)
                            }),
                        display_events: entry.display_events.clone(),
                    }
                })
                .collect(),
        }
    }

    /// 远端确认必须仍由发起它的桌面视图和会话持有。只核对身份，不复制消息投影。
    pub fn is_live_holder(&self, identity: &TurnIdentity) -> bool {
        let inner = self.inner.lock();
        let id = &identity.runtime_turn_id;
        inner
            .entries
            .get(id)
            .is_some_and(|entry| entry.live && entry.activated && &entry.identity == identity)
            && inner.conversation_holders.get(&identity.conversation_id) == Some(id)
            && identity
                .owner_view_id
                .as_ref()
                .is_some_and(|owner| inner.holders.get(owner) == Some(id))
    }

    pub fn metadata_snapshot(&self) -> LifecycleSnapshot {
        let mut snapshot = self.snapshot();
        for turn in &mut snapshot.turns {
            turn.display_events.clear();
        }
        snapshot
    }

    pub fn detach(&self, epoch: &str, runtime: &str, owner: &str) {
        if epoch != self.epoch {
            return;
        }
        let mut inner = self.inner.lock();
        let Some(entry) = inner.entries.get_mut(runtime) else {
            return;
        };
        if entry.identity.owner_view_id.as_deref() != Some(owner) {
            return;
        }
        entry.retain_completion = false;
        if !entry.live {
            if let Some(removed) = inner.entries.remove(runtime) {
                record_evicted_terminal(&mut inner, runtime, &removed.display_events);
            }
        }
        inner.holders.retain(|_, id| id != runtime);
        inner.revision += 1;
    }

    pub fn evicted_terminal(&self, epoch: &str, runtime_turn_id: &str) -> Option<&'static str> {
        if epoch != self.epoch {
            return None;
        }
        let inner = self.inner.lock();
        inner
            .evicted_terminals
            .iter()
            .rev()
            .find(|(id, _)| id == runtime_turn_id)
            .map(|(_, disposition)| *disposition)
    }

    fn publish(&self, id: &str, event: &LlmEvent) -> Option<TurnEventStamp> {
        let value = serde_json::to_value(event).ok()?;
        let mut inner = self.inner.lock();
        if !inner.entries.get(id)?.live {
            return None;
        }
        inner.sequence += 1;
        let seq = inner.sequence;
        let identity = &inner.entries.get(id)?.identity;
        let current_holder = inner
            .conversation_holders
            .get(&identity.conversation_id)
            .is_some_and(|holder| holder == id)
            && identity
                .owner_view_id
                .as_ref()
                .is_none_or(|owner| inner.holders.get(owner).is_some_and(|holder| holder == id));
        let entry = inner.entries.get_mut(id)?;
        entry.watermark = seq;
        let value = if value["kind"] == "user_message_committed" {
            if let Some(display) = &entry.user_projection {
                let mut value = value;
                value["content"] = display["content"].clone();
                value["display_content"] = display["display_content"].clone();
                value["message_kind"] = display["message_kind"].clone();
                value
            } else {
                value
            }
        } else {
            value
        };
        fold_display_event(&mut entry.display_events, value);
        Some(TurnEventStamp {
            current_holder,
            turn_identity: entry.identity.clone(),
            process_epoch: self.epoch.clone(),
            runtime_turn_id: id.to_owned(),
            event_seq: seq,
        })
    }
}

/// 不克隆的任务所有权。publisher可在batch task里共享，但不会保活任务lease。
pub struct TurnLease {
    registry: Arc<TurnLifecycleRegistry>,
    runtime_turn_id: String,
}
impl TurnLease {
    /// 与abort sender替换同持flags锁调用：事实holder不是“最新desktop”。
    pub fn activate(&self) {
        let mut inner = self.registry.inner.lock();
        let identity = {
            let entry = inner
                .entries
                .get_mut(&self.runtime_turn_id)
                .expect("live TurnLease must have an entry");
            entry.activated = true;
            entry.identity.clone()
        };
        inner
            .conversation_holders
            .insert(identity.conversation_id, self.runtime_turn_id.clone());
        if let Some(owner) = identity.owner_view_id {
            inner.holders.insert(owner, self.runtime_turn_id.clone());
        }
        inner.revision += 1;
    }

    /// 仅本机进程内显示投影，原事件及ConversationStore正文不受影响。
    pub fn set_user_projection(
        &self,
        content: String,
        display_content: Option<String>,
        host: bool,
    ) {
        if let Some(entry) = self
            .registry
            .inner
            .lock()
            .entries
            .get_mut(&self.runtime_turn_id)
        {
            entry.user_projection = Some(
                serde_json::json!({ "content": content, "display_content": display_content, "message_kind": if host { Some("host") } else { None } }),
            );
        }
    }

    pub fn identity(&self) -> TurnIdentity {
        self.registry.inner.lock().entries[&self.runtime_turn_id]
            .identity
            .clone()
    }
    pub fn sink(&self, inner: Arc<dyn LlmEventSink>) -> Arc<dyn LlmEventSink> {
        Arc::new(LifecycleSink {
            registry: self.registry.clone(),
            runtime_turn_id: self.runtime_turn_id.clone(),
            inner,
        })
    }
}
impl Drop for TurnLease {
    fn drop(&mut self) {
        let mut inner = self.registry.inner.lock();
        inner.revision += 1;
        let revision = inner.revision;
        let activated = inner
            .entries
            .get(&self.runtime_turn_id)
            .is_some_and(|entry| entry.activated);
        if !activated {
            // 未激活的 lease（pre-commit abort / 鉴权或入场失败）仅从 live 摘除，
            // 不得污染 holders / conversation_holders 或挤占 32 条已完成环形缓冲。
            inner.entries.remove(&self.runtime_turn_id);
            return;
        }
        if let Some(entry) = inner.entries.get_mut(&self.runtime_turn_id) {
            entry.live = false;
            entry.completed_revision = Some(revision);
        }
        if inner
            .entries
            .get(&self.runtime_turn_id)
            .is_some_and(|entry| !entry.retain_completion)
        {
            if let Some(removed) = inner.entries.remove(&self.runtime_turn_id) {
                record_evicted_terminal(&mut inner, &self.runtime_turn_id, &removed.display_events);
            }
        }
        // 完成内容有界；淘汰后由ConversationStore精确身份锚点回补，并保留有界终态证明。
        let mut completed: Vec<_> = inner
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                entry
                    .completed_revision
                    .map(|revision| (revision, id.clone()))
            })
            .collect();
        completed.sort_unstable();
        let excess = completed.len().saturating_sub(32);
        for (_, id) in completed.into_iter().take(excess) {
            if let Some(removed) = inner.entries.remove(&id) {
                record_evicted_terminal(&mut inner, &id, &removed.display_events);
            }
            inner.holders.retain(|_, holder| holder != &id);
            inner.conversation_holders.retain(|_, holder| holder != &id);
        }
    }
}

struct LifecycleSink {
    registry: Arc<TurnLifecycleRegistry>,
    runtime_turn_id: String,
    inner: Arc<dyn LlmEventSink>,
}
impl LlmEventSink for LifecycleSink {
    fn turn_identity(&self) -> Option<TurnIdentity> {
        self.registry
            .inner
            .lock()
            .entries
            .get(&self.runtime_turn_id)
            .map(|entry| entry.identity.clone())
    }
    fn emit(&self, event: LlmEvent) {
        let _publication = self.registry.publication.lock();
        if let Some(stamp) = self.registry.publish(&self.runtime_turn_id, &event) {
            self.inner.emit_with_turn(event, stamp);
        }
    }
}

fn fold_display_event(events: &mut Vec<Value>, value: Value) {
    let kind = value["kind"].as_str().unwrap_or("");
    if !matches!(
        kind,
        "user_message_committed"
            | "text_delta"
            | "tool_call_started"
            | "tool_call_completed"
            | "assistant_finished"
            | "chat_finished"
    ) {
        return;
    }
    if kind == "text_delta" {
        if let Some(existing) = events.iter_mut().find(|event| {
            event["kind"] == "text_delta" && event["message_id"] == value["message_id"]
        }) {
            let mut content = existing["delta"].as_str().unwrap_or("").to_owned();
            content.push_str(value["delta"].as_str().unwrap_or(""));
            existing["delta"] = content.into();
            return;
        }
    }
    events.push(value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::agent_events::RecordingSink;

    fn start(registry: &Arc<TurnLifecycleRegistry>, turn: &str) -> TurnLease {
        let lease = registry.register(
            "conv".into(),
            Some(turn.into()),
            "desktop".into(),
            None,
            Some("session".into()),
            Some("owner".into()),
        );
        lease.activate();
        lease
    }
    fn text(delta: &str) -> LlmEvent {
        LlmEvent::TextDelta {
            conversation_id: "conv".into(),
            message_id: "msg".into(),
            delta: delta.into(),
            turn_id: Some("a".into()),
            turn_origin: Some("desktop"),
            inline_optimize_attempt_id: None,
            ts: 0,
        }
    }
    #[test]
    fn holder_stamp_and_snapshot_share_monotonic_publication_order() {
        let registry = Arc::new(TurnLifecycleRegistry::default());
        let a = start(&registry, "a");
        let before = registry
            .publish(&a.runtime_turn_id, &text("before"))
            .unwrap();
        assert!(before.current_holder);
        let b = start(&registry, "b");
        let next = registry.publish(&b.runtime_turn_id, &text("next")).unwrap();
        let old = registry
            .publish(&a.runtime_turn_id, &text("old tail"))
            .unwrap();
        assert!(next.current_holder);
        assert!(!old.current_holder);
        assert!(before.event_seq < next.event_seq && next.event_seq < old.event_seq);
        assert_eq!(registry.snapshot().watermark, old.event_seq);
        drop(b);
        assert!(
            !registry
                .publish(&a.runtime_turn_id, &text("after b"))
                .unwrap()
                .current_holder
        );
    }

    #[test]
    fn replaced_sender_and_detached_ui_do_not_end_old_task() {
        let registry = Arc::new(TurnLifecycleRegistry::default());
        let a = start(&registry, "a");
        let b = start(&registry, "b");
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.turns.iter().filter(|turn| turn.live).count(), 2);
        assert_eq!(
            snapshot
                .turns
                .iter()
                .filter(|turn| turn.current_holder)
                .count(),
            1
        );
        drop(a);
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.turns.iter().filter(|turn| turn.live).count(), 1);
        assert!(snapshot
            .turns
            .iter()
            .any(|turn| turn.live && turn.identity.turn_id.as_deref() == Some("b")));
        drop(b);
        assert!(registry.snapshot().turns.iter().all(|turn| !turn.live));
    }
    #[test]
    fn panic_releases_lease_even_when_publisher_survives() {
        let registry = Arc::new(TurnLifecycleRegistry::default());
        let lease = start(&registry, "panic");
        let sink = lease.sink(Arc::new(RecordingSink::default()));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _lease = lease;
            panic!("fake panic");
        }));
        assert!(result.is_err());
        sink.emit(text("late"));
        let snapshot = registry.snapshot();
        assert!(!snapshot.turns[0].live);
        assert_eq!(snapshot.watermark, 0);
    }
    #[test]
    fn snapshot_has_atomic_cumulative_utf8_text_and_watermark() {
        let registry = Arc::new(TurnLifecycleRegistry::default());
        let lease = start(&registry, "a");
        let sink = lease.sink(Arc::new(RecordingSink::default()));
        sink.emit(text("中文"));
        let before = registry.snapshot();
        sink.emit(text("🙂"));
        let after = registry.snapshot();
        assert_eq!(before.watermark, 1);
        assert_eq!(after.watermark, 2);
        assert_eq!(after.turns[0].display_events[0]["delta"], "中文🙂");
        drop(lease);
        assert_eq!(
            registry.snapshot().turns[0].display_events[0]["delta"],
            "中文🙂"
        );
    }
    #[test]
    fn live_turns_have_no_age_or_capacity_eviction_and_epochs_are_unique() {
        let registry = Arc::new(TurnLifecycleRegistry::default());
        let leases: Vec<_> = (0..1024)
            .map(|n| start(&registry, &n.to_string()))
            .collect();
        assert_eq!(
            registry
                .snapshot()
                .turns
                .iter()
                .filter(|turn| turn.live)
                .count(),
            1024
        );
        assert_ne!(
            registry.snapshot().process_epoch,
            TurnLifecycleRegistry::default().snapshot().process_epoch
        );
        drop(leases);
        assert!(registry.snapshot().turns.iter().all(|turn| !turn.live));
    }
    #[test]
    fn im_replacement_does_not_promote_old_desktop_after_im_finishes() {
        let registry = Arc::new(TurnLifecycleRegistry::default());
        let a = start(&registry, "a");
        let b = registry.register(
            "conv".into(),
            Some("im-b".into()),
            "im".into(),
            None,
            None,
            None,
        );
        b.activate();
        assert!(
            !registry
                .snapshot()
                .turns
                .iter()
                .find(|turn| turn.identity.turn_id.as_deref() == Some("a"))
                .unwrap()
                .current_holder
        );
        drop(b);
        let a_snapshot = registry
            .snapshot()
            .turns
            .into_iter()
            .find(|turn| turn.identity.turn_id.as_deref() == Some("a"))
            .unwrap();
        assert!(a_snapshot.live);
        assert!(!a_snapshot.current_holder);
        drop(a);
    }
    #[test]
    fn chat_finished_is_ui_terminal_but_lease_stays_live_until_drop() {
        let registry = Arc::new(TurnLifecycleRegistry::default());
        let lease = start(&registry, "a");
        let sink = lease.sink(Arc::new(RecordingSink::default()));
        sink.emit(LlmEvent::ChatFinished {
            conversation_id: "conv".into(),
            finish_reason: "stop".into(),
            error: None,
            warnings: None,
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 1,
        });
        let snapshot = registry.snapshot();
        assert!(snapshot.turns[0].live);
        assert!(snapshot.turns[0].ui_finished);
        assert_eq!(snapshot.watermark, 1);
        assert_eq!(snapshot.turns[0].display_events.len(), 1);
        drop(lease);
        assert!(!registry.snapshot().turns[0].live);
    }
    #[test]
    fn detach_only_releases_completed_content_and_never_live_lease() {
        let registry = Arc::new(TurnLifecycleRegistry::default());
        let lease = start(&registry, "a");
        let identity = lease.identity();
        registry.detach(
            &identity.process_epoch,
            &identity.runtime_turn_id,
            "wrong-owner",
        );
        assert!(registry.snapshot().turns[0].current_holder);
        registry.detach(&identity.process_epoch, &identity.runtime_turn_id, "owner");
        assert!(registry.snapshot().turns[0].live);
        assert!(!registry.snapshot().turns[0].current_holder);
        drop(lease);
        assert!(registry.snapshot().turns.is_empty());
    }

    #[test]
    fn dropping_unactivated_lease_does_not_mutate_holders_or_completed_ring() {
        let registry = Arc::new(TurnLifecycleRegistry::default());

        // 先占满 32 条 completed 环形缓存，验证未激活 lease 的 drop 不会挤占淘汰任何一条。
        let mut completed_ids = Vec::with_capacity(32);
        for i in 0..32 {
            let done = registry.register(
                format!("done-conv-{i}"),
                Some(format!("done-turn-{i}")),
                "desktop".into(),
                None,
                None,
                Some(format!("done-owner-{i}")),
            );
            done.activate();
            completed_ids.push(done.identity().runtime_turn_id);
            drop(done);
        }

        // 当前活跃 holder，位于同一 conversation_id 和 owner_view_id。
        let active = start(&registry, "active");
        let active_id = active.identity().runtime_turn_id;

        // 注册但未 activate 的 lease（模拟 pre-commit abort / 鉴权失败）。
        let unactivated = registry.register(
            "conv".into(),
            Some("aborted".into()),
            "desktop".into(),
            None,
            Some("session".into()),
            Some("owner".into()),
        );
        let unactivated_id = unactivated.identity().runtime_turn_id;

        {
            let before = registry.snapshot();
            assert_eq!(before.turns.len(), 34);
            let active_snap = before
                .turns
                .iter()
                .find(|t| t.identity.runtime_turn_id == active_id)
                .unwrap();
            assert!(active_snap.current_holder);
            let unact_snap = before
                .turns
                .iter()
                .find(|t| t.identity.runtime_turn_id == unactivated_id)
                .unwrap();
            assert!(unact_snap.live);
            assert!(!unact_snap.current_holder);
        }

        drop(unactivated);

        let after = registry.snapshot();
        assert!(
            !after
                .turns
                .iter()
                .any(|t| t.identity.runtime_turn_id == unactivated_id),
            "unactivated lease drop must remove entry without leaving a completed snapshot"
        );
        assert_eq!(after.turns.len(), 33);
        for cid in &completed_ids {
            assert!(
                after
                    .turns
                    .iter()
                    .any(|t| !t.live && &t.identity.runtime_turn_id == cid),
                "completed ring entry {cid} must not be evicted by unactivated drop"
            );
        }
        let active_after = after
            .turns
            .iter()
            .find(|t| t.identity.runtime_turn_id == active_id)
            .unwrap();
        assert!(active_after.live);
        assert!(active_after.current_holder);

        let inner = registry.inner.lock();
        assert_eq!(inner.holders.get("owner"), Some(&active_id));
        assert_eq!(inner.conversation_holders.get("conv"), Some(&active_id));
        drop(inner);

        // 对照：已激活的 lease 仍保留既有的 completed 行为与 holder 更新。
        drop(active);
        let final_snap = registry.snapshot();
        assert!(final_snap
            .turns
            .iter()
            .any(|t| !t.live && t.identity.runtime_turn_id == active_id));
    }
}
