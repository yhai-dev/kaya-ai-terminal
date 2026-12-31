//! 远程显示事件的 sender 实例/序号闸（v2，有界 LRU 防重连锁死）与握手冷却追踪。

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use super::peer_protocol::{is_valid_peer_id, PeerEnvelopeV2, PeerFrameV2};

pub const STREAM_DEVICE_LIMIT: usize = 256;
pub const EVICTED_STREAM_HISTORY_LIMIT: usize = 1024;
pub const RETIRED_STREAM_LIMIT: usize = 64;
pub const HELLO_CHALLENGE_COOLDOWN: Duration = Duration::from_secs(2);
const CHALLENGE_MAX_OUTSTANDING_NONCES: usize = 4;

#[derive(Debug, Clone)]
struct LruSet {
    cap: usize,
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl LruSet {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.set.contains(key)
    }

    fn insert(&mut self, key: String) {
        if self.set.contains(&key) {
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
            self.order.push_back(key);
            return;
        }
        while self.order.len() >= self.cap {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        self.set.insert(key.clone());
        self.order.push_back(key);
    }

    fn as_vec(&self) -> Vec<String> {
        self.order.iter().cloned().collect()
    }
}

#[derive(Debug)]
struct Stream {
    id: String,
    seq: u64,
    open: bool,
    retired: LruSet,
}

#[derive(Debug, Clone)]
struct EvictedStreamRecord {
    last_id: String,
    last_seq: u64,
    retired: LruSet,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerProjectionStamp {
    pub projection_epoch: String,
    pub projection_revision: String,
}

#[derive(Debug)]
pub struct PeerEventStreams {
    device_limit: usize,
    devices: HashMap<String, Stream>,
    device_order: VecDeque<String>,
    evicted_ever: bool,
    evicted_streams: HashMap<String, EvictedStreamRecord>,
    evicted_order: VecDeque<String>,
    projection_epoch: String,
    projection_revision: u64,
}

impl Default for PeerEventStreams {
    fn default() -> Self {
        Self::with_device_limit(STREAM_DEVICE_LIMIT)
    }
}

impl PeerEventStreams {
    pub fn with_device_limit(limit: usize) -> Self {
        Self {
            device_limit: limit.max(1),
            devices: HashMap::new(),
            device_order: VecDeque::new(),
            evicted_ever: false,
            evicted_streams: HashMap::new(),
            evicted_order: VecDeque::new(),
            projection_epoch: uuid::Uuid::new_v4().to_string(),
            projection_revision: 0,
        }
    }

    pub fn projection_stamp(&self) -> PeerProjectionStamp {
        PeerProjectionStamp {
            projection_epoch: self.projection_epoch.clone(),
            projection_revision: self.projection_revision.to_string(),
        }
    }

    pub fn next_projection_stamp(&mut self) -> Option<PeerProjectionStamp> {
        self.projection_revision = self.projection_revision.checked_add(1)?;
        Some(self.projection_stamp())
    }

    fn touch_device(&mut self, device: &str) {
        if let Some(pos) = self.device_order.iter().position(|d| d == device) {
            self.device_order.remove(pos);
        }
        self.device_order.push_back(device.to_owned());
    }

    fn record_evicted(&mut self, device: String, stream: Stream) {
        self.evicted_ever = true;
        let Stream {
            id, seq, retired, ..
        } = stream;
        if let Some(pos) = self.evicted_order.iter().position(|d| d == &device) {
            self.evicted_order.remove(pos);
        }
        let next_record = if let Some(existing) = self.evicted_streams.remove(&device) {
            let mut merged = existing.retired;
            let last_seq = if existing.last_id == id {
                seq.max(existing.last_seq)
            } else {
                merged.insert(existing.last_id);
                seq
            };
            for item in retired.as_vec() {
                merged.insert(item);
            }
            EvictedStreamRecord {
                last_id: id,
                last_seq,
                retired: merged,
            }
        } else {
            while self.evicted_streams.len() >= EVICTED_STREAM_HISTORY_LIMIT {
                let Some(oldest) = self.evicted_order.pop_front() else {
                    break;
                };
                self.evicted_streams.remove(&oldest);
            }
            EvictedStreamRecord {
                last_id: id,
                last_seq: seq,
                retired,
            }
        };
        self.evicted_streams.insert(device.clone(), next_record);
        self.evicted_order.push_back(device);
    }

    fn consume_evicted(&mut self, device: &str) -> Option<EvictedStreamRecord> {
        if let Some(pos) = self.evicted_order.iter().position(|d| d == device) {
            self.evicted_order.remove(pos);
        }
        self.evicted_streams.remove(device)
    }

    fn insert_new_device(&mut self, device: &str, stream: Stream) -> Option<String> {
        let mut evicted_device = None;
        while self.devices.len() >= self.device_limit {
            let victim_pos = self
                .device_order
                .iter()
                .position(|d| self.devices.get(d).is_some_and(|s| !s.open))
                .unwrap_or(0);
            let Some(evicted) = self.device_order.remove(victim_pos) else {
                break;
            };
            if let Some(evicted_stream) = self.devices.remove(&evicted) {
                self.record_evicted(evicted.clone(), evicted_stream);
                evicted_device = Some(evicted);
            }
        }
        self.devices.insert(device.to_owned(), stream);
        self.device_order.push_back(device.to_owned());
        evicted_device
    }

    /// 简化调用（无 challenge/ack 验证时仅允许首次建流与同流严格递增）。
    pub fn accept(&mut self, device: &str, env: &PeerEnvelopeV2) -> Option<bool> {
        self.accept_authenticated(device, env, false)
    }

    /// 接受强类型 `PeerEnvelopeV2`：
    /// - RPC/控制帧（Read/Write/GrantSync）直接放行（返回 `Some(false)`），不阻塞或错乱流序号。
    /// - 流帧（`Hello` / `Bye` / `AgentEvent`）要求 `stream_seq >= 1` 并按每设备有界 LRU 流状态校验。
    ///
    /// 返回 `Some(true)` 表示切换了新的 `stream_id`（上层应先清理旧显示投影），`Some(false)` 表示同流推进或无流控制帧，`None` 表示重放/乱序/未认证拒绝。
    pub fn accept_authenticated(
        &mut self,
        device: &str,
        env: &PeerEnvelopeV2,
        fresh_ack: bool,
    ) -> Option<bool> {
        self.accept_authenticated_with_evicted(device, env, fresh_ack)
            .map(|(switched, _)| switched)
    }

    /// 同 [`accept_authenticated`]，额外返回本次插入是否因容量上限淘汰了旧设备 ID。
    pub fn accept_authenticated_with_evicted(
        &mut self,
        device: &str,
        env: &PeerEnvelopeV2,
        fresh_ack: bool,
    ) -> Option<(bool, Option<String>)> {
        if !is_valid_peer_id(device) || !is_valid_peer_id(&env.stream_id) {
            return None;
        }
        let (is_hello, is_bye) = match env.frame {
            PeerFrameV2::Hello(_) => (true, false),
            PeerFrameV2::Bye(_) => (false, true),
            PeerFrameV2::AgentEvent(_) => (false, false),
            PeerFrameV2::ReadRequest(_)
            | PeerFrameV2::ReadReply(_)
            | PeerFrameV2::WriteRequest(_)
            | PeerFrameV2::WriteReply(_)
            | PeerFrameV2::GrantSync(_) => return Some((false, None)),
        };
        if env.stream_seq == 0 {
            return None;
        }
        if !self.devices.contains_key(device) {
            if !is_hello {
                return None;
            }
            if self.evicted_ever && !fresh_ack {
                return None;
            }
            if let Some(rec) = self.evicted_streams.get(device) {
                if rec.retired.contains(&env.stream_id) {
                    return None;
                }
                if rec.last_id == env.stream_id && env.stream_seq <= rec.last_seq {
                    return None;
                }
            }
            let mut retired = LruSet::new(RETIRED_STREAM_LIMIT);
            if let Some(rec) = self.consume_evicted(device) {
                retired = rec.retired;
                if env.stream_id != rec.last_id {
                    retired.insert(rec.last_id);
                }
            }
            let evicted = self.insert_new_device(
                device,
                Stream {
                    id: env.stream_id.clone(),
                    seq: env.stream_seq,
                    open: true,
                    retired,
                },
            );
            return Some((true, evicted));
        }
        self.touch_device(device);
        let current = self.devices.get_mut(device)?;
        if current.id != env.stream_id {
            if !is_hello || !fresh_ack || current.retired.contains(&env.stream_id) {
                return None;
            }
            let old = std::mem::replace(&mut current.id, env.stream_id.clone());
            current.retired.insert(old);
            current.seq = env.stream_seq;
            current.open = true;
            return Some((true, None));
        }
        if env.stream_seq <= current.seq || (!current.open && (!is_hello || !fresh_ack)) {
            return None;
        }
        current.seq = env.stream_seq;
        if is_hello {
            current.open = true;
        }
        if is_bye {
            current.open = false;
        }
        Some((false, None))
    }

    /// 只读判断该帧是否合法且需要先完成 `hello_challenge` 握手；不会修改流状态。
    pub fn handshake_needed(&self, device: &str, env: &PeerEnvelopeV2) -> Option<bool> {
        if !is_valid_peer_id(device) || !is_valid_peer_id(&env.stream_id) {
            return None;
        }
        match env.frame {
            PeerFrameV2::Hello(_) | PeerFrameV2::Bye(_) | PeerFrameV2::AgentEvent(_) => {}
            _ => return Some(false),
        }
        if env.stream_seq == 0 {
            return None;
        }
        let Some(current) = self.devices.get(device) else {
            if !matches!(env.frame, PeerFrameV2::Hello(_)) {
                return None;
            }
            if let Some(rec) = self.evicted_streams.get(device) {
                if rec.retired.contains(&env.stream_id) {
                    return None;
                }
                if rec.last_id == env.stream_id && env.stream_seq <= rec.last_seq {
                    return None;
                }
                return Some(true);
            }
            if self.evicted_ever {
                return Some(true);
            }
            return Some(false);
        };
        if current.id == env.stream_id {
            return (env.stream_seq > current.seq).then_some(!current.open);
        }
        if current.retired.contains(&env.stream_id) {
            return None;
        }
        Some(true)
    }

    pub fn close_device(&mut self, device: &str) {
        if let Some(stream) = self.devices.get_mut(device) {
            stream.open = false;
        }
    }

    pub fn close_all(&mut self) {
        for stream in self.devices.values_mut() {
            stream.open = false;
        }
    }

    pub fn clear(&mut self) {
        self.devices.clear();
        self.device_order.clear();
        self.evicted_streams.clear();
        self.evicted_order.clear();
        self.evicted_ever = false;
    }

    pub fn stamp_for(&self, device: &str) -> Option<(String, String)> {
        let stream = self.devices.get(device)?;
        stream
            .open
            .then(|| (stream.id.clone(), stream.seq.to_string()))
    }

    pub fn retired_for(&self, device: &str) -> Vec<String> {
        if let Some(stream) = self.devices.get(device) {
            return stream.retired.as_vec();
        }
        self.evicted_streams
            .get(device)
            .map(|r| r.retired.as_vec())
            .unwrap_or_default()
    }

    pub fn snapshot_allowed(&self, device: &str) -> bool {
        self.devices.get(device).is_some_and(|s| s.open)
    }

    /// 校验入站 RPC/控制帧是否严格绑定该对端当前处于 open 状态的已握手 stream_id。
    pub fn matches_open_stream(&self, device: &str, stream_id: &str) -> bool {
        is_valid_peer_id(device)
            && is_valid_peer_id(stream_id)
            && self
                .devices
                .get(device)
                .is_some_and(|s| s.open && s.id == stream_id)
    }

    /// 返回该对端当前处于 open 状态的已握手 stream_id。
    pub fn open_stream_id(&self, device: &str) -> Option<String> {
        let stream = self.devices.get(device)?;
        stream.open.then(|| stream.id.clone())
    }

    #[cfg(test)]
    fn device_count(&self) -> usize {
        self.devices.len()
    }
}

#[derive(Debug)]
struct PendingChallenge {
    nonces: VecDeque<String>,
    last_sent_at: tokio::time::Instant,
}

/// 握手 challenge 发送冷却与 nonce 核验器（2s 冷却重发，防丢包死锁）。
#[derive(Debug)]
pub struct HelloChallengeTracker {
    cooldown: Duration,
    entries: HashMap<String, PendingChallenge>,
    order: VecDeque<String>,
}

impl Default for HelloChallengeTracker {
    fn default() -> Self {
        Self::new(HELLO_CHALLENGE_COOLDOWN)
    }
}

impl HelloChallengeTracker {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// 首次或距离上次发送已满冷却期时签发 challenge nonce；冷却期内返回 `None`。
    pub fn issue_or_cooldown(
        &mut self,
        device_id: &str,
        now: tokio::time::Instant,
        nonce_gen: impl FnOnce() -> String,
    ) -> Option<String> {
        if !is_valid_peer_id(device_id) {
            return None;
        }
        if let Some(entry) = self.entries.get_mut(device_id) {
            if now.saturating_duration_since(entry.last_sent_at) < self.cooldown {
                return None;
            }
            let nonce = nonce_gen();
            if entry.nonces.len() >= CHALLENGE_MAX_OUTSTANDING_NONCES {
                entry.nonces.pop_front();
            }
            entry.nonces.push_back(nonce.clone());
            entry.last_sent_at = now;
            if let Some(pos) = self.order.iter().position(|d| d == device_id) {
                self.order.remove(pos);
            }
            self.order.push_back(device_id.to_owned());
            return Some(nonce);
        }

        while self.entries.len() >= STREAM_DEVICE_LIMIT {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&evicted);
        }
        let nonce = nonce_gen();
        let mut nonces = VecDeque::new();
        nonces.push_back(nonce.clone());
        self.entries.insert(
            device_id.to_owned(),
            PendingChallenge {
                nonces,
                last_sent_at: now,
            },
        );
        self.order.push_back(device_id.to_owned());
        Some(nonce)
    }

    /// 验证来自对端 Hello 的 `ack_nonce`；命中任一未过期签发 nonce 即消费并清除待决记录。
    pub fn consume_ack(&mut self, device_id: &str, ack_nonce: Option<&str>) -> bool {
        let Some(ack) = ack_nonce else {
            return false;
        };
        let matched = self
            .entries
            .get(device_id)
            .is_some_and(|entry| entry.nonces.iter().any(|n| n == ack));
        if matched {
            self.clear_device(device_id);
        }
        matched
    }

    pub fn clear_device(&mut self, device_id: &str) {
        self.entries.remove(device_id);
        if let Some(pos) = self.order.iter().position(|d| d == device_id) {
            self.order.remove(pos);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::peer_protocol::{
        PeerAccessMode, PeerAgentEventKind, PeerAgentEventV2, PeerByeReason, PeerByeV2,
        PeerHelloV2, PeerReadOp, PeerReadRequest, PEER_PROTOCOL_VERSION,
    };

    fn hello_env(stream_id: &str, seq: u64) -> PeerEnvelopeV2 {
        PeerEnvelopeV2::new(
            stream_id,
            seq,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Peer".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        )
    }

    fn bye_env(stream_id: &str, seq: u64) -> PeerEnvelopeV2 {
        PeerEnvelopeV2::new(
            stream_id,
            seq,
            PeerFrameV2::Bye(PeerByeV2 {
                reason: PeerByeReason::Shutdown,
            }),
        )
    }

    fn event_env(stream_id: &str, seq: u64) -> PeerEnvelopeV2 {
        PeerEnvelopeV2::new(
            stream_id,
            seq,
            PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                pane_id: "p1".into(),
                agent_id: "codex".into(),
                generation: "1:1".into(),
                event_kind: PeerAgentEventKind::Busy,
                access_mode: PeerAccessMode::Observe,
                instance_number: None,
                excerpt: None,
                cwd: None,
                project: None,
                repo_key: None,
                git_branch: None,
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: None,
            }),
        )
    }

    #[test]
    fn retired_streams_lru_supports_over_256_reconnects_without_lockout() {
        let mut streams = PeerEventStreams::default();
        assert_eq!(
            streams.accept_authenticated("dev-a", &hello_env("s0", 1), true),
            Some(true)
        );

        for i in 1..=300u64 {
            let sid = format!("s{i}");
            assert_eq!(
                streams.accept_authenticated("dev-a", &hello_env(&sid, 1), true),
                Some(true),
                "重连 {i} 次不应锁死"
            );
            assert!(streams
                .accept_authenticated("dev-a", &event_env(&sid, 2), false)
                .is_some());
        }

        let retired = streams.retired_for("dev-a");
        assert_eq!(retired.len(), RETIRED_STREAM_LIMIT);
        assert!(retired.contains(&"s299".to_owned()));
        assert!(
            !retired.contains(&"s0".to_owned()),
            "最旧 retired 应已从 LRU 淘汰"
        );
        assert_eq!(
            streams.accept_authenticated("dev-a", &hello_env("s299", 1), true),
            None,
            "仍在 LRU 窗口内的旧 stream 不得重放"
        );
    }

    #[test]
    fn devices_lru_evicts_oldest_beyond_256() {
        let mut streams = PeerEventStreams::default();
        for i in 0..=300usize {
            let dev = format!("dev-{i}");
            assert_eq!(
                streams.accept_authenticated(&dev, &hello_env("s1", 1), true),
                Some(true)
            );
        }
        assert_eq!(streams.device_count(), STREAM_DEVICE_LIMIT);
        assert!(!streams.snapshot_allowed("dev-0"));
        assert!(streams.snapshot_allowed("dev-300"));
    }

    #[test]
    fn closed_stream_and_rpc_bypass_and_seq_ordering() {
        let mut streams = PeerEventStreams::default();
        assert_eq!(
            streams.accept_authenticated("dev-a", &event_env("s1", 1), false),
            None,
            "未知设备首帧必须是 Hello"
        );
        assert_eq!(
            streams.accept_authenticated("dev-a", &hello_env("s1", 1), true),
            Some(true)
        );
        assert_eq!(
            streams.accept_authenticated("dev-a", &event_env("s1", 2), false),
            Some(false)
        );
        assert_eq!(
            streams.accept_authenticated("dev-a", &event_env("s1", 2), false),
            None,
            "同序号重放必须被拒绝"
        );

        let rpc = PeerEnvelopeV2::new(
            "s-other",
            99,
            PeerFrameV2::ReadRequest(PeerReadRequest {
                request_id: "req-1".into(),
                pane_id: "p1".into(),
                agent_id: "codex".into(),
                generation: "1:1".into(),
                op: PeerReadOp::Screen,
                tail_kb: None,
                strict_scrub: false,
            }),
        );
        assert_eq!(
            streams.accept_authenticated("dev-a", &rpc, false),
            Some(false),
            "RPC/控制帧不受流状态门禁阻塞"
        );

        assert_eq!(
            streams.accept_authenticated("dev-a", &bye_env("s1", 3), false),
            Some(false)
        );
        assert!(!streams.snapshot_allowed("dev-a"));
        assert_eq!(
            streams.accept_authenticated("dev-a", &event_env("s1", 4), false),
            None,
            "Bye 关流后不再受理事件"
        );
        assert_eq!(
            streams.accept_authenticated("dev-a", &hello_env("s1", 4), false),
            None,
            "未携带 fresh_ack 不得重开已关流"
        );
        assert_eq!(
            streams.accept_authenticated("dev-a", &hello_env("s1", 4), true),
            Some(false)
        );
    }

    #[tokio::test]
    async fn hello_challenge_tracker_enforces_2s_cooldown_and_accepts_recent_nonces() {
        tokio::time::pause();
        let mut tracker = HelloChallengeTracker::default();

        let n1 = tracker
            .issue_or_cooldown("dev-b", tokio::time::Instant::now(), || "n1".into())
            .expect("首次 challenge 应签发");
        assert_eq!(n1, "n1");

        // 冷却期内禁止重复发 challenge。
        tokio::time::advance(Duration::from_millis(1900)).await;
        assert!(tracker
            .issue_or_cooldown("dev-b", tokio::time::Instant::now(), || "n2".into())
            .is_none());

        // 满 2s 冷却后可重发防丢包死锁，同时仍兼容前一迟到的 nonce ack。
        tokio::time::advance(Duration::from_millis(100)).await;
        let n2 = tracker
            .issue_or_cooldown("dev-b", tokio::time::Instant::now(), || "n2".into())
            .expect("冷却满 2s 后应允许重发");
        assert_eq!(n2, "n2");
        assert!(tracker.consume_ack("dev-b", Some("n1")));
        assert!(!tracker.consume_ack("dev-b", Some("n2")), "消费后必须清除");
    }

    #[test]
    fn matches_open_stream_and_open_stream_id_enforce_stream_lifecycle() {
        let mut streams = PeerEventStreams::default();

        // 1) 未知设备 / 非法标识 -> false / None
        assert!(!streams.matches_open_stream("dev-unknown", "s1"));
        assert_eq!(streams.open_stream_id("dev-unknown"), None);
        assert!(!streams.matches_open_stream("../bad", "s1"));
        assert!(!streams.matches_open_stream("dev-a", "bad stream"));

        // 2) 建立 open 流后匹配当前 stream_id，拒绝失配 stream_id
        assert_eq!(
            streams.accept_authenticated("dev-a", &hello_env("s1", 1), true),
            Some(true)
        );
        assert!(streams.matches_open_stream("dev-a", "s1"));
        assert!(!streams.matches_open_stream("dev-a", "s-other"));
        assert_eq!(streams.open_stream_id("dev-a").as_deref(), Some("s1"));

        // 3) 经 Bye 关流 -> false / None
        assert_eq!(
            streams.accept_authenticated("dev-a", &bye_env("s1", 2), false),
            Some(false)
        );
        assert!(!streams.matches_open_stream("dev-a", "s1"));
        assert_eq!(streams.open_stream_id("dev-a"), None);

        // 4) 未带 fresh_ack 尝试切流不得打开，已关流仍 false / None
        assert_eq!(
            streams.accept_authenticated("dev-a", &hello_env("s2", 1), false),
            None
        );
        assert!(!streams.matches_open_stream("dev-a", "s1"));
        assert!(!streams.matches_open_stream("dev-a", "s2"));
        assert_eq!(streams.open_stream_id("dev-a"), None);

        // 5) 带 fresh_ack 切换到新 stream_id -> 旧 s1（已 retired）false，新 s2 true
        assert_eq!(
            streams.accept_authenticated("dev-a", &hello_env("s2", 1), true),
            Some(true)
        );
        assert!(!streams.matches_open_stream("dev-a", "s1"));
        assert!(streams.matches_open_stream("dev-a", "s2"));
        assert_eq!(streams.open_stream_id("dev-a").as_deref(), Some("s2"));

        // 6) close_device 关流 -> false / None
        streams.close_device("dev-a");
        assert!(!streams.matches_open_stream("dev-a", "s2"));
        assert_eq!(streams.open_stream_id("dev-a"), None);

        // 7) close_device 后经 fresh_ack 切换到 s3 -> s1/s2 均 false，s3 true
        assert_eq!(
            streams.accept_authenticated("dev-a", &hello_env("s3", 1), true),
            Some(true)
        );
        assert!(!streams.matches_open_stream("dev-a", "s1"));
        assert!(!streams.matches_open_stream("dev-a", "s2"));
        assert!(streams.matches_open_stream("dev-a", "s3"));
        assert_eq!(streams.open_stream_id("dev-a").as_deref(), Some("s3"));

        // 8) 再次使用 retired 的 s1 / s2 切换必须被拒，当前 s3 不受影响
        assert_eq!(
            streams.accept_authenticated("dev-a", &hello_env("s1", 1), true),
            None
        );
        assert_eq!(
            streams.accept_authenticated("dev-a", &hello_env("s2", 1), true),
            None
        );
        assert!(streams.matches_open_stream("dev-a", "s3"));
        assert_eq!(streams.open_stream_id("dev-a").as_deref(), Some("s3"));
    }

    #[test]
    fn eviction_prefers_closed_devices_over_open_devices() {
        let mut streams = PeerEventStreams::with_device_limit(3);
        assert_eq!(
            streams.accept_authenticated_with_evicted("dev-open-1", &hello_env("s1", 1), false),
            Some((true, None))
        );
        assert_eq!(
            streams.accept_authenticated_with_evicted("dev-closed", &hello_env("s1", 1), false),
            Some((true, None))
        );
        assert_eq!(
            streams.accept_authenticated_with_evicted("dev-open-2", &hello_env("s1", 1), false),
            Some((true, None))
        );
        streams.close_device("dev-closed");

        // 满容插入新设备：优先淘汰已关闭的 dev-closed，保持 dev-open-1 与 dev-open-2 在线。
        assert_eq!(
            streams.accept_authenticated_with_evicted("dev-new-1", &hello_env("s1", 1), false),
            Some((true, Some("dev-closed".into())))
        );
        assert!(streams.matches_open_stream("dev-open-1", "s1"));
        assert!(streams.matches_open_stream("dev-open-2", "s1"));
        assert!(!streams.matches_open_stream("dev-closed", "s1"));
        assert!(streams.matches_open_stream("dev-new-1", "s1"));

        // 全员均 open 时再插入：淘汰最旧 open 设备 dev-open-1。
        assert_eq!(
            streams.accept_authenticated_with_evicted("dev-new-2", &hello_env("s1", 1), true),
            Some((true, Some("dev-open-1".into())))
        );
        assert!(!streams.matches_open_stream("dev-open-1", "s1"));
        assert!(streams.matches_open_stream("dev-open-2", "s1"));
        assert!(streams.matches_open_stream("dev-new-1", "s1"));
        assert!(streams.matches_open_stream("dev-new-2", "s1"));
    }

    #[test]
    fn evicted_device_blocks_old_rpcs_and_old_hello_cannot_bypass_challenge() {
        let mut streams = PeerEventStreams::with_device_limit(2);

        // dev-d 建立 s0 -> 切到 s1 并推进到 seq 5（retired={s0}, last_id=s1, last_seq=5）。
        assert_eq!(
            streams.accept_authenticated("dev-d", &hello_env("s0", 1), false),
            Some(true)
        );
        assert_eq!(
            streams.accept_authenticated("dev-d", &hello_env("s1", 1), true),
            Some(true)
        );
        assert_eq!(
            streams.accept_authenticated("dev-d", &event_env("s1", 5), false),
            Some(false)
        );
        assert!(streams.matches_open_stream("dev-d", "s1"));

        // 挤出 dev-d。
        assert_eq!(
            streams.accept_authenticated_with_evicted("dev-x", &hello_env("sx", 1), false),
            Some((true, None))
        );
        assert_eq!(
            streams.accept_authenticated_with_evicted("dev-y", &hello_env("sy", 1), false),
            Some((true, Some("dev-d".into())))
        );

        // 1) 被淘汰后旧流立即拦截 RPC，且未知/被淘汰设备不得接收非 Hello 流帧。
        assert!(!streams.matches_open_stream("dev-d", "s1"));
        assert_eq!(streams.handshake_needed("dev-d", &event_env("s1", 6)), None);
        assert_eq!(
            streams.accept_authenticated("dev-d", &event_env("s1", 6), true),
            None
        );

        // 2) retired 流或旧流同/更低序号：handshake_needed 返回 None，即使 fresh_ack=true 也拒收。
        assert_eq!(
            streams.handshake_needed("dev-d", &hello_env("s0", 99)),
            None
        );
        assert_eq!(streams.handshake_needed("dev-d", &hello_env("s1", 5)), None);
        assert_eq!(streams.handshake_needed("dev-d", &hello_env("s1", 4)), None);
        assert_eq!(
            streams.accept_authenticated("dev-d", &hello_env("s0", 99), true),
            None
        );
        assert_eq!(
            streams.accept_authenticated("dev-d", &hello_env("s1", 5), true),
            None
        );

        // 3) 候选新流或更高 seq 必须强制 hello_challenge（handshake_needed == Some(true)），
        //    且 fresh_ack == false 必须拒绝。
        assert_eq!(
            streams.handshake_needed("dev-d", &hello_env("s2", 1)),
            Some(true)
        );
        assert_eq!(
            streams.handshake_needed("dev-d", &hello_env("s1", 6)),
            Some(true)
        );
        assert_eq!(
            streams.accept_authenticated("dev-d", &hello_env("s2", 1), false),
            None
        );
        assert_eq!(
            streams.accept_authenticated("dev-d", &hello_env("s1", 6), false),
            None
        );

        // 4) 合法重连（fresh_ack == true + 新 stream_id s2）成功并继承 retired={s0, s1}。
        assert_eq!(
            streams.accept_authenticated_with_evicted("dev-d", &hello_env("s2", 1), true),
            Some((true, Some("dev-x".into())))
        );
        assert!(streams.matches_open_stream("dev-d", "s2"));
        let retired = streams.retired_for("dev-d");
        assert!(retired.contains(&"s0".to_owned()));
        assert!(retired.contains(&"s1".to_owned()));
        assert_eq!(
            streams.accept_authenticated("dev-d", &hello_env("s0", 1), true),
            None
        );
        assert_eq!(
            streams.accept_authenticated("dev-d", &hello_env("s1", 10), true),
            None
        );

        // 5) 也验证同流更高 seq（s2 再次被挤出后以 s2 seq=2 + fresh_ack=true 重连）同样合法并保留 retired。
        assert_eq!(
            streams.accept_authenticated_with_evicted("dev-z", &hello_env("sz", 1), true),
            Some((true, Some("dev-y".into())))
        );
        assert_eq!(
            streams.accept_authenticated_with_evicted("dev-w", &hello_env("sw", 1), true),
            Some((true, Some("dev-d".into())))
        );
        assert_eq!(
            streams.accept_authenticated("dev-d", &hello_env("s2", 1), true),
            None
        );
        assert_eq!(
            streams.accept_authenticated("dev-d", &hello_env("s2", 2), true),
            Some(true)
        );
        assert!(streams.matches_open_stream("dev-d", "s2"));
        assert!(streams.retired_for("dev-d").contains(&"s0".to_owned()));
        assert!(streams.retired_for("dev-d").contains(&"s1".to_owned()));
    }

    #[test]
    fn evicted_ever_requires_challenge_even_after_tombstone_overflow_and_clear_resets() {
        let mut streams = PeerEventStreams::with_device_limit(2);

        // 发生超过 EVICTED_STREAM_HISTORY_LIMIT 的淘汰，将 dev-0 挤出墓碑 LRU。
        for i in 0..=(EVICTED_STREAM_HISTORY_LIMIT + 10) {
            let dev = format!("dev-{i}");
            assert!(streams
                .accept_authenticated(&dev, &hello_env("s1", 1), true)
                .is_some());
        }
        assert!(!streams.evicted_streams.contains_key("dev-0"));
        assert!(streams.evicted_ever);

        // 即使墓碑已溢出，非在表设备（含 dev-0 与全新 dev-fresh）仍必须走 challenge 握手。
        assert_eq!(
            streams.handshake_needed("dev-0", &hello_env("s1", 1)),
            Some(true)
        );
        assert_eq!(
            streams.accept_authenticated("dev-0", &hello_env("s1", 1), false),
            None
        );
        assert_eq!(
            streams.handshake_needed("dev-fresh", &hello_env("s1", 1)),
            Some(true)
        );
        assert_eq!(
            streams.accept_authenticated("dev-fresh", &hello_env("s1", 1), false),
            None
        );
        assert_eq!(
            streams.accept_authenticated("dev-0", &hello_env("s1", 1), true),
            Some(true)
        );

        // clear() 清空全部设备与淘汰墓碑状态，恢复冷启动免 challenge 语义。
        streams.clear();
        assert!(!streams.evicted_ever);
        assert!(streams.evicted_streams.is_empty());
        assert_eq!(
            streams.handshake_needed("dev-clean", &hello_env("s1", 1)),
            Some(false)
        );
        assert_eq!(
            streams.accept_authenticated("dev-clean", &hello_env("s1", 1), false),
            Some(true)
        );
    }
}
