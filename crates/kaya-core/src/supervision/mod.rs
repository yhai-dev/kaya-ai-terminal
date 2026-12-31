//! 只读监督关系和有界通知调度；不持有执行、Claim 或终端写权限。
pub mod report;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::Mutex,
};
use tokio::sync::watch;
use uuid::Uuid;

pub const RELATION_LIMIT: usize = 32;
pub const INFLIGHT_LIMIT: usize = 4;
pub const PENDING_LIMIT: usize = 128;
pub const COALESCE_MS: u64 = 2_000;
pub const ANOMALY_INTERVAL_MS: u64 = 30_000;
pub const MAX_QUEUE_AGE_MS: u64 = 120_000;

/// 内存中持有全部精确锚；只把其指纹写入关系文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SupervisorTarget {
    pub device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub pty_session_id: String,
    pub cli_generation: String,
    pub writer_registration: String,
    pub native: Option<NativeAnchor>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NativeAnchor {
    pub collector_epoch: String,
    pub binding_id: String,
    pub consent_revision: u64,
    pub collection_epoch: u64,
    pub compatibility_epoch: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupervisorOwner {
    pub session_id: String,
    pub epoch: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationStatus {
    Active,
    NeedsReconcile,
    Disabled,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupervisorRelation {
    pub id: String,
    pub owner: SupervisorOwner,
    pub scope_ref: String,
    pub authorization_ref: String,
    pub task_revision: u64,
    pub observation_epoch: String,
    pub delivered_observation_revision: u64,
    pub status: RelationStatus,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisionError {
    Storage,
    Corrupt,
    Invalid,
    Capacity,
    AlreadyBound,
    NotFound,
    Stale,
    QueueFull,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Trigger {
    /// 重采样但语义不变；忽略其新水位，不使在途结果饥饿。
    Healthy,
    /// 有实质变化但不要求后台推理，仅使旧结果失效。
    FactChanged,
    Progress,
    Waiting,
    Failed,
    Interrupted,
    CompletionCandidate,
    UserRequest,
    HealthAnomaly,
}
impl Trigger {
    fn anomaly(self) -> bool {
        matches!(self, Self::Failed | Self::Interrupted | Self::HealthAnomaly)
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationNotice {
    pub reason: Trigger,
    pub observation_revision: u64,
    pub created_ms: u64,
    pub expires_ms: u64,
}
#[derive(Debug, Clone)]
pub struct SupervisorJob {
    run_id: Uuid,
    pub relation_id: String,
    pub owner: SupervisorOwner,
    pub target: SupervisorTarget,
    pub task_revision: u64,
    pub reconcile_epoch: u64,
    pub observation_epoch: String,
    pub observation_revision: u64,
    pub events: Vec<ObservationNotice>,
    pub cancel: watch::Receiver<bool>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryTicket {
    id: Uuid,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedReport {
    pub relation: SupervisorRelation,
    pub reconcile_epoch: u64,
    pub claim_seq: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedRelation {
    relation: SupervisorRelation,
    target_digest: String,
    instance_digest: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Persisted {
    version: u32,
    next_owner_epoch: u64,
    relations: Vec<PersistedRelation>,
}
struct RuntimeRelation {
    target: Option<SupervisorTarget>,
    reconcile_epoch: u64,
    observation_revision: u64,
    delivered_observation_revision: Option<u64>,
    delivered_reconcile_epoch: u64,
    report_claim_seq: u64,
    report_eligible: bool,
    pending: VecDeque<ObservationNotice>,
    last_anomaly: HashMap<Trigger, u64>,
    blocked_until_ms: u64,
}
struct Run {
    relation_id: String,
    owner: SupervisorOwner,
    target: SupervisorTarget,
    task_revision: u64,
    reconcile_epoch: u64,
    observation_epoch: String,
    observation_revision: u64,
    events: Vec<ObservationNotice>,
    cancel: watch::Sender<bool>,
}
struct State {
    disk: Persisted,
    runtime: HashMap<String, RuntimeRelation>,
    runs: HashMap<Uuid, Run>,
    deliveries: HashMap<Uuid, Run>,
}
pub struct SupervisorStore {
    path: PathBuf,
    // 常驻锁文件，不随关系文件的原子替换换 inode；禁止多个 Store 并发写。
    _lock_file: std::fs::File,
    state: Mutex<State>,
}

impl Drop for SupervisorStore {
    fn drop(&mut self) {
        // Unix flock 绑定在打开文件描述上；若并发 fork 子进程在 exec 前短暂继承了
        // 复制 FD，仅 close 不会立刻放锁。显式 unlock 立即释放该文件描述的锁。
        let _ = self._lock_file.unlock();
    }
}

fn valid_ref(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}
fn valid_target(t: &SupervisorTarget) -> bool {
    [
        &t.device_id,
        &t.pane_id,
        &t.agent_id,
        &t.pty_session_id,
        &t.cli_generation,
        &t.writer_registration,
    ]
    .into_iter()
    .all(|s| valid_ref(s))
        && t.native.as_ref().is_none_or(|n| {
            valid_ref(&n.collector_epoch)
                && valid_ref(&n.binding_id)
                && n.consent_revision > 0
                && n.collection_epoch < u64::MAX
                && n.compatibility_epoch < u64::MAX
        })
}
fn digest(t: &SupervisorTarget) -> String {
    let bytes = serde_json::to_vec(t).expect("target serializes");
    format!("{:x}", Sha256::digest(bytes))
}
/// 物理实例唯一性不随 writer / native 观察代际改变。
fn instance_digest(t: &SupervisorTarget) -> String {
    let bytes = serde_json::to_vec(&(&t.device_id, &t.pty_session_id, &t.cli_generation))
        .expect("instance identity serializes");
    format!("{:x}", Sha256::digest(bytes))
}
fn same_instance(a: &SupervisorTarget, b: &SupervisorTarget) -> bool {
    a.device_id == b.device_id
        && a.pty_session_id == b.pty_session_id
        && a.cli_generation == b.cli_generation
}
fn relation_index(disk: &Persisted, id: &str) -> Result<usize, SupervisionError> {
    disk.relations
        .iter()
        .position(|r| r.relation.id == id)
        .ok_or(SupervisionError::NotFound)
}
fn run_current(state: &State, run: &Run) -> bool {
    let Ok(i) = relation_index(&state.disk, &run.relation_id) else {
        return false;
    };
    let relation = &state.disk.relations[i].relation;
    relation.status == RelationStatus::Active
        && relation.owner == run.owner
        && relation.task_revision == run.task_revision
        && relation.observation_epoch == run.observation_epoch
        && state.runtime.get(&run.relation_id).is_some_and(|r| {
            r.target.as_ref() == Some(&run.target) && r.reconcile_epoch == run.reconcile_epoch
        })
}
fn job_matches(run: &Run, job: &SupervisorJob) -> bool {
    run.relation_id == job.relation_id
        && run.owner == job.owner
        && run.target == job.target
        && run.task_revision == job.task_revision
        && run.reconcile_epoch == job.reconcile_epoch
        && run.observation_epoch == job.observation_epoch
        && run.observation_revision == job.observation_revision
        && run.events == job.events
}
fn restore(state: &mut State, run: &Run, now_ms: u64) -> bool {
    if !run_current(state, run) {
        return false;
    }
    let Some(runtime) = state.runtime.get_mut(&run.relation_id) else {
        return false;
    };
    let mut restored = false;
    for event in run.events.iter().rev().filter(|e| e.expires_ms > now_ms) {
        runtime.pending.push_front(event.clone());
        restored = true;
    }
    restored
}
fn cancel_relation(state: &mut State, id: &str) {
    if let Some(runtime) = state.runtime.get_mut(id) {
        runtime.pending.clear();
        runtime.report_eligible = false;
        runtime.delivered_observation_revision = None;
    }
    for run in state.runs.values().filter(|r| r.relation_id == id) {
        run.cancel.send_replace(true);
    }
    state.deliveries.retain(|_, run| {
        if run.relation_id == id {
            run.cancel.send_replace(true);
            false
        } else {
            true
        }
    });
}
fn expire_locked(state: &mut State, now_ms: u64) {
    for run in state.runs.values() {
        if run.events.iter().any(|event| event.expires_ms <= now_ms) {
            run.cancel.send_replace(true);
        }
    }
    let stale: Vec<Uuid> = state
        .deliveries
        .iter()
        .filter(|(_, run)| {
            !run_current(state, run)
                || state
                    .runtime
                    .get(&run.relation_id)
                    .is_none_or(|r| r.observation_revision != run.observation_revision)
                || run.events.iter().any(|event| event.expires_ms <= now_ms)
        })
        .map(|(id, _)| *id)
        .collect();
    for id in stale {
        if let Some(run) = state.deliveries.remove(&id) {
            run.cancel.send_replace(true);
            restore(state, &run, now_ms);
        }
    }
    for runtime in state.runtime.values_mut() {
        runtime.pending.retain(|event| event.expires_ms > now_ms);
    }
}
impl SupervisorStore {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, SupervisionError> {
        let path = path.into();
        let name = path.file_name().ok_or(SupervisionError::Invalid)?;
        let mut lock_name = name.to_os_string();
        lock_name.push(".lock");
        let lock_path = path.with_file_name(lock_name);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|_| SupervisionError::Storage)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock_file = options
            .open(lock_path)
            .map_err(|_| SupervisionError::Storage)?;
        // 极短有界重试（最多 100ms），吸收并发 fork→exec 或 Windows 句柄释放窗口，
        // 真正存在并发持有者时仍 fail-closed 返回 SupervisionError::Storage。
        for attempt in 0..20 {
            match lock_file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if attempt + 1 < 20 => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => return Err(SupervisionError::Storage),
            }
        }
        let mut disk: Persisted = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| SupervisionError::Corrupt)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Persisted {
                version: 1,
                next_owner_epoch: 1,
                relations: Vec::new(),
            },
            Err(_) => return Err(SupervisionError::Storage),
        };
        if disk.version != 1 || disk.next_owner_epoch == 0 || disk.relations.len() > RELATION_LIMIT
        {
            return Err(SupervisionError::Corrupt);
        }
        let mut runtime = HashMap::new();
        let mut hashes = std::collections::HashSet::new();
        for entry in &mut disk.relations {
            let relation = &mut entry.relation;
            if !valid_ref(&relation.id)
                || !valid_ref(&relation.owner.session_id)
                || !valid_ref(&relation.scope_ref)
                || !valid_ref(&relation.authorization_ref)
                || !valid_ref(&relation.observation_epoch)
                || relation.owner.epoch == 0
                || relation.owner.epoch >= disk.next_owner_epoch
                || entry.target_digest.len() != 64
                || !entry
                    .target_digest
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                || entry.instance_digest.len() != 64
                || !entry
                    .instance_digest
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                || runtime.contains_key(&relation.id)
                || (relation.status != RelationStatus::Disabled
                    && !hashes.insert(entry.instance_digest.clone()))
            {
                return Err(SupervisionError::Corrupt);
            }
            if relation.status == RelationStatus::Active {
                relation.status = RelationStatus::NeedsReconcile;
            }
            runtime.insert(
                relation.id.clone(),
                RuntimeRelation {
                    target: None,
                    reconcile_epoch: 0,
                    observation_revision: relation.delivered_observation_revision,
                    delivered_observation_revision: None,
                    delivered_reconcile_epoch: 0,
                    report_claim_seq: 0,
                    report_eligible: false,
                    pending: VecDeque::new(),
                    last_anomaly: HashMap::new(),
                    blocked_until_ms: 0,
                },
            );
        }
        Ok(Self {
            path,
            _lock_file: lock_file,
            state: Mutex::new(State {
                disk,
                runtime,
                runs: HashMap::new(),
                deliveries: HashMap::new(),
            }),
        })
    }
    fn persist(&self, disk: &Persisted) -> Result<(), SupervisionError> {
        let bytes = serde_json::to_vec(disk).map_err(|_| SupervisionError::Storage)?;
        crate::memory::store::write_atomic_0600(&self.path, &bytes)
            .map_err(|_| SupervisionError::Storage)
    }
    /// 只校验本模块内登记的完整实例和 owner；调用方仍须复验 OS/授权的新鲜证据。
    pub fn target_is_current(
        &self,
        id: &str,
        owner: &SupervisorOwner,
        target: &SupervisorTarget,
    ) -> bool {
        let state = self.state.lock().unwrap();
        relation_index(&state.disk, id).ok().is_some_and(|index| {
            let relation = &state.disk.relations[index].relation;
            relation.status == RelationStatus::Active
                && &relation.owner == owner
                && state.runtime.get(id).and_then(|r| r.target.as_ref()) == Some(target)
        })
    }

    /// 已交付报告重新进入模型上下文或展示前，复验同作用域、同对账代际、同认领序号且无更新的实质观察。
    pub fn with_current_report<R>(
        &self,
        relation: &SupervisorRelation,
        target: &SupervisorTarget,
        delivered_revision: u64,
        reconcile_epoch: u64,
        claim_seq: u64,
        commit: impl FnOnce() -> R,
    ) -> Option<R> {
        let state = self.state.lock().unwrap();
        let index = relation_index(&state.disk, &relation.id).ok()?;
        let current = &state.disk.relations[index].relation;
        let runtime = state.runtime.get(&relation.id)?;
        if current.status != RelationStatus::Active
            || current.owner != relation.owner
            || current.scope_ref != relation.scope_ref
            || current.authorization_ref != relation.authorization_ref
            || current.observation_epoch != relation.observation_epoch
            || current.task_revision != relation.task_revision
            || !runtime.report_eligible
            || current.delivered_observation_revision != delivered_revision
            || runtime.delivered_observation_revision != Some(delivered_revision)
            || runtime.observation_revision != delivered_revision
            || runtime.delivered_reconcile_epoch != runtime.reconcile_epoch
            || reconcile_epoch != runtime.reconcile_epoch
            || claim_seq == 0
            || claim_seq != runtime.report_claim_seq
            || runtime.target.as_ref() != Some(target)
        {
            return None;
        }
        Some(commit())
    }

    pub fn snapshot(&self) -> Vec<SupervisorRelation> {
        self.state
            .lock()
            .unwrap()
            .disk
            .relations
            .iter()
            .map(|r| r.relation.clone())
            .collect()
    }
    pub fn bind_with_epoch(
        &self,
        target: SupervisorTarget,
        session: &str,
        scope: &str,
        authorization: &str,
        task_revision: u64,
        observation_epoch: &str,
    ) -> Result<SupervisorRelation, SupervisionError> {
        if !valid_ref(observation_epoch)
            || !valid_target(&target)
            || !valid_ref(session)
            || !valid_ref(scope)
            || !valid_ref(authorization)
        {
            return Err(SupervisionError::Invalid);
        }
        let mut state = self.state.lock().unwrap();
        if state.disk.relations.len() >= RELATION_LIMIT {
            return Err(SupervisionError::Capacity);
        }
        let fingerprint = digest(&target);
        let physical_instance = instance_digest(&target);
        if state.disk.relations.iter().any(|r| {
            r.instance_digest == physical_instance && r.relation.status != RelationStatus::Disabled
        }) {
            return Err(SupervisionError::AlreadyBound);
        }
        let mut disk = state.disk.clone();
        let epoch = disk.next_owner_epoch;
        disk.next_owner_epoch = epoch.checked_add(1).ok_or(SupervisionError::Capacity)?;
        let relation = SupervisorRelation {
            id: Uuid::new_v4().to_string(),
            owner: SupervisorOwner {
                session_id: session.into(),
                epoch,
            },
            scope_ref: scope.into(),
            authorization_ref: authorization.into(),
            task_revision,
            observation_epoch: observation_epoch.into(),
            delivered_observation_revision: 0,
            status: RelationStatus::Active,
        };
        disk.relations.push(PersistedRelation {
            relation: relation.clone(),
            target_digest: fingerprint,
            instance_digest: physical_instance,
        });
        self.persist(&disk)?;
        state.disk = disk;
        state.runtime.insert(
            relation.id.clone(),
            RuntimeRelation {
                target: Some(target),
                reconcile_epoch: 0,
                observation_revision: 0,
                delivered_observation_revision: None,
                delivered_reconcile_epoch: 0,
                report_claim_seq: 0,
                report_eligible: false,
                pending: VecDeque::new(),
                last_anomaly: HashMap::new(),
                blocked_until_ms: 0,
            },
        );
        Ok(relation)
    }
    pub fn reconcile_epoch(&self, id: &str) -> Option<u64> {
        self.state
            .lock()
            .unwrap()
            .runtime
            .get(id)
            .map(|r| r.reconcile_epoch)
    }
    fn prune_ids_locked(
        &self,
        state: &mut State,
        pruned: &HashSet<String>,
    ) -> Result<usize, SupervisionError> {
        if pruned.is_empty() {
            return Ok(0);
        }
        for id in pruned {
            cancel_relation(state, id);
        }
        let mut disk = state.disk.clone();
        disk.relations
            .retain(|entry| !pruned.contains(&entry.relation.id));
        self.persist(&disk)?;
        state.disk = disk;
        for id in pruned {
            state.runtime.remove(id);
        }
        Ok(pruned.len())
    }

    /// 清理非 `Active` 且不再受本进程追踪的孤立关系，避免跨重启/换会话累积占满 `RELATION_LIMIT`。
    pub fn prune_orphaned(&self, keep_ids: &HashSet<String>) -> Result<usize, SupervisionError> {
        let mut state = self.state.lock().unwrap();
        let pruned: HashSet<String> = state
            .disk
            .relations
            .iter()
            .filter(|entry| {
                entry.relation.status != RelationStatus::Active
                    && !keep_ids.contains(&entry.relation.id)
            })
            .map(|entry| entry.relation.id.clone())
            .collect();
        self.prune_ids_locked(&mut state, &pruned)
    }

    /// 清理不再追踪的 `Disabled` 关系；保留 `NeedsReconcile` 供重启后展示和显式停用，
    /// 仅当持久化总数已达 `RELATION_LIMIT` 时按从旧到新顺序淘汰未被追踪的 `NeedsReconcile`。
    pub fn prune_disabled_or_overflow(
        &self,
        keep_ids: &HashSet<String>,
    ) -> Result<usize, SupervisionError> {
        let mut state = self.state.lock().unwrap();
        let mut pruned: HashSet<String> = state
            .disk
            .relations
            .iter()
            .filter(|entry| {
                entry.relation.status == RelationStatus::Disabled
                    && !keep_ids.contains(&entry.relation.id)
            })
            .map(|entry| entry.relation.id.clone())
            .collect();
        let remaining = state.disk.relations.len().saturating_sub(pruned.len());
        if remaining >= RELATION_LIMIT {
            let mut need_evict = remaining - (RELATION_LIMIT - 1);
            for entry in &state.disk.relations {
                if need_evict == 0 {
                    break;
                }
                if entry.relation.status == RelationStatus::NeedsReconcile
                    && !keep_ids.contains(&entry.relation.id)
                    && pruned.insert(entry.relation.id.clone())
                {
                    need_evict -= 1;
                }
            }
        }
        self.prune_ids_locked(&mut state, &pruned)
    }
    pub fn reconcile_with_epoch(
        &self,
        id: &str,
        target: SupervisorTarget,
        observation_epoch: &str,
    ) -> Result<SupervisorRelation, SupervisionError> {
        if !valid_ref(observation_epoch) || !valid_target(&target) {
            return Err(SupervisionError::Invalid);
        }
        let mut state = self.state.lock().unwrap();
        let index = relation_index(&state.disk, id)?;
        if state.disk.relations[index].relation.status != RelationStatus::NeedsReconcile
            || state.disk.relations[index].target_digest != digest(&target)
            || state.disk.relations[index].instance_digest != instance_digest(&target)
        {
            return Err(SupervisionError::Stale);
        }
        let mut disk = state.disk.clone();
        let changed_epoch = disk.relations[index].relation.observation_epoch != observation_epoch;
        if changed_epoch {
            disk.relations[index].relation.observation_epoch = observation_epoch.into();
            disk.relations[index]
                .relation
                .delivered_observation_revision = 0;
        }
        disk.relations[index].relation.status = RelationStatus::Active;
        self.persist(&disk)?;
        let relation = disk.relations[index].relation.clone();
        state.disk = disk;
        let runtime = state.runtime.get_mut(id).expect("persisted runtime");
        runtime.target = Some(target);
        runtime.reconcile_epoch = runtime.reconcile_epoch.saturating_add(1);
        runtime.report_eligible = false;
        runtime.delivered_observation_revision = None;
        if changed_epoch {
            runtime.observation_revision = 0;
        }
        Ok(relation)
    }
    pub fn replace_owner(
        &self,
        id: &str,
        owner: &SupervisorOwner,
        session: &str,
    ) -> Result<SupervisorRelation, SupervisionError> {
        if !valid_ref(session) {
            return Err(SupervisionError::Invalid);
        }
        let mut state = self.state.lock().unwrap();
        let index = relation_index(&state.disk, id)?;
        let previous = &state.disk.relations[index].relation;
        if previous.status != RelationStatus::Active || &previous.owner != owner {
            return Err(SupervisionError::Stale);
        }
        let mut disk = state.disk.clone();
        let epoch = disk.next_owner_epoch;
        disk.next_owner_epoch = epoch.checked_add(1).ok_or(SupervisionError::Capacity)?;
        disk.relations[index].relation.owner = SupervisorOwner {
            session_id: session.into(),
            epoch,
        };
        // 先撤发布权并真实通知取消，再提交新 owner；事务锁覆盖整个过程。
        cancel_relation(&mut state, id);
        if let Err(error) = self.persist(&disk) {
            state.disk.relations[index].relation.status = RelationStatus::NeedsReconcile;
            state.runtime.get_mut(id).expect("persisted runtime").target = None;
            return Err(error);
        }
        let result = disk.relations[index].relation.clone();
        state.disk = disk;
        Ok(result)
    }
    pub fn disable(&self, id: &str, owner: &SupervisorOwner) -> Result<(), SupervisionError> {
        let mut state = self.state.lock().unwrap();
        let index = relation_index(&state.disk, id)?;
        if &state.disk.relations[index].relation.owner != owner {
            return Err(SupervisionError::Stale);
        }
        // 撤权与真实取消先于落盘；落盘失败仍保留进程内撤权。
        cancel_relation(&mut state, id);
        state.disk.relations[index].relation.status = RelationStatus::Disabled;
        state.runtime.get_mut(id).expect("persisted runtime").target = None;
        self.persist(&state.disk)
    }
    /// 全局关 Coding 或退出登录时一次事务撤权、取消所有待发及在途请求。
    pub fn disable_all(&self) -> Result<(), SupervisionError> {
        self.disable_matching(None)
    }

    /// 注销一个本机 Chat owner；其他会话不受影响。
    pub fn disable_owner(&self, session_id: &str) -> Result<(), SupervisionError> {
        if !valid_ref(session_id) {
            return Err(SupervisionError::Invalid);
        }
        self.disable_matching(Some(session_id))
    }

    fn disable_matching(&self, session: Option<&str>) -> Result<(), SupervisionError> {
        let mut state = self.state.lock().unwrap();
        let ids: Vec<String> = state
            .disk
            .relations
            .iter()
            .filter(|r| {
                r.relation.status != RelationStatus::Disabled
                    && session.is_none_or(|id| r.relation.owner.session_id == id)
            })
            .map(|r| r.relation.id.clone())
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        for id in &ids {
            cancel_relation(&mut state, id);
            if let Some(runtime) = state.runtime.get_mut(id) {
                runtime.target = None;
            }
        }
        for entry in &mut state.disk.relations {
            if ids.contains(&entry.relation.id) {
                entry.relation.status = RelationStatus::Disabled;
            }
        }
        self.persist(&state.disk)
    }

    pub fn invalidate_target(
        &self,
        id: &str,
        owner: &SupervisorOwner,
        target: &SupervisorTarget,
    ) -> Result<(), SupervisionError> {
        let mut state = self.state.lock().unwrap();
        let index = relation_index(&state.disk, id)?;
        if &state.disk.relations[index].relation.owner != owner
            || state.runtime.get(id).and_then(|r| r.target.as_ref()) != Some(target)
        {
            return Err(SupervisionError::Stale);
        }
        cancel_relation(&mut state, id);
        state.disk.relations[index].relation.status = RelationStatus::NeedsReconcile;
        state.runtime.get_mut(id).expect("persisted runtime").target = None;
        self.persist(&state.disk)
    }

    /// 在观察缺口或队列满等不确定边界无条件撤销旧报告资格，并取消同关系在途结果。
    pub fn revoke_reports(&self, id: &str, owner: &SupervisorOwner, target: &SupervisorTarget) {
        let mut state = self.state.lock().unwrap();
        let Ok(index) = relation_index(&state.disk, id) else {
            return;
        };
        if &state.disk.relations[index].relation.owner != owner
            || state.runtime.get(id).and_then(|r| r.target.as_ref()) != Some(target)
        {
            return;
        }
        if let Some(runtime) = state.runtime.get_mut(id) {
            runtime.report_eligible = false;
        }
        for run in state.runs.values().filter(|r| r.relation_id == id) {
            run.cancel.send_replace(true);
        }
        state.deliveries.retain(|_, run| {
            if run.relation_id == id {
                run.cancel.send_replace(true);
                false
            } else {
                true
            }
        });
    }
    pub fn update_task_revision(
        &self,
        id: &str,
        owner: &SupervisorOwner,
        target: &SupervisorTarget,
        revision: u64,
    ) -> Result<SupervisorRelation, SupervisionError> {
        let mut state = self.state.lock().unwrap();
        let index = relation_index(&state.disk, id)?;
        let relation = &state.disk.relations[index].relation;
        if relation.status != RelationStatus::Active
            || &relation.owner != owner
            || revision <= relation.task_revision
            || state.runtime.get(id).and_then(|r| r.target.as_ref()) != Some(target)
        {
            return Err(SupervisionError::Stale);
        }
        let mut disk = state.disk.clone();
        disk.relations[index].relation.task_revision = revision;
        cancel_relation(&mut state, id);
        if let Err(error) = self.persist(&disk) {
            state.disk.relations[index].relation.status = RelationStatus::NeedsReconcile;
            state.runtime.get_mut(id).expect("persisted runtime").target = None;
            return Err(error);
        }
        let result = disk.relations[index].relation.clone();
        state.disk = disk;
        Ok(result)
    }
    pub fn remove_disabled(
        &self,
        id: &str,
        owner: &SupervisorOwner,
    ) -> Result<(), SupervisionError> {
        let mut state = self.state.lock().unwrap();
        let index = relation_index(&state.disk, id)?;
        if state.disk.relations[index].relation.status != RelationStatus::Disabled
            || &state.disk.relations[index].relation.owner != owner
        {
            return Err(SupervisionError::Stale);
        }
        let mut disk = state.disk.clone();
        disk.relations.remove(index);
        self.persist(&disk)?;
        state.disk = disk;
        state.runtime.remove(id);
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_with_epoch(
        &self,
        id: &str,
        owner: &SupervisorOwner,
        target: &SupervisorTarget,
        task_revision: u64,
        observation_epoch: &str,
        observation_revision: u64,
        reason: Trigger,
        now_ms: u64,
        expires_ms: u64,
    ) -> Result<(), SupervisionError> {
        if expires_ms <= now_ms || expires_ms > now_ms.saturating_add(MAX_QUEUE_AGE_MS) {
            return Err(SupervisionError::Invalid);
        }
        let mut state = self.state.lock().unwrap();
        let index = relation_index(&state.disk, id)?;
        let relation = &state.disk.relations[index].relation;
        if relation.status != RelationStatus::Active
            || &relation.owner != owner
            || relation.task_revision != task_revision
            || relation.observation_epoch != observation_epoch
            || state.runtime.get(id).and_then(|r| r.target.as_ref()) != Some(target)
        {
            return Err(SupervisionError::Stale);
        }
        if reason == Trigger::Healthy {
            return Ok(());
        }
        let held: usize = state
            .runs
            .values()
            .chain(state.deliveries.values())
            .filter(|r| r.relation_id == id)
            .map(|r| r.events.len())
            .sum();
        let runtime = state.runtime.get_mut(id).expect("persisted runtime");
        if observation_revision < runtime.observation_revision {
            return Err(SupervisionError::Stale);
        }
        // 所有非 Healthy 触发均使既有报告失格并推进观察水位，覆盖 FactChanged、去重与 QueueFull 路径。
        runtime.report_eligible = false;
        runtime.observation_revision = runtime.observation_revision.max(observation_revision);
        if reason == Trigger::FactChanged {
            return Ok(());
        }
        if runtime
            .pending
            .iter()
            .any(|e| e.reason == reason && e.observation_revision == observation_revision)
        {
            return Ok(());
        }
        if held + runtime.pending.len() >= PENDING_LIMIT {
            return Err(SupervisionError::QueueFull);
        }
        {
            runtime.pending.push_back(ObservationNotice {
                reason,
                observation_revision,
                created_ms: now_ms,
                expires_ms,
            });
        }
        Ok(())
    }
    /// 调用方的周期驱动可显式运行过期回收；在途只发取消，直到任务确认结束才释放额度。
    pub fn expire(&self, now_ms: u64) {
        let mut state = self.state.lock().unwrap();
        expire_locked(&mut state, now_ms);
    }
    pub fn next(&self, now_ms: u64) -> Option<SupervisorJob> {
        let mut state = self.state.lock().unwrap();
        expire_locked(&mut state, now_ms);
        if state.runs.len() >= INFLIGHT_LIMIT {
            return None;
        }
        let ids: Vec<_> = state
            .disk
            .relations
            .iter()
            .filter(|r| r.relation.status == RelationStatus::Active)
            .map(|r| r.relation.id.clone())
            .collect();
        let mut selected: Option<(String, u64)> = None;
        for id in ids {
            let Some(target) = state.runtime.get(&id).and_then(|r| r.target.clone()) else {
                continue;
            };
            // 已撤销但仍运行的旧 relation 也占据该物理实例，直至实际收口。
            if state
                .runs
                .values()
                .any(|r| same_instance(&r.target, &target))
                || state
                    .deliveries
                    .values()
                    .any(|r| same_instance(&r.target, &target))
            {
                continue;
            }
            let runtime = state.runtime.get_mut(&id)?;
            runtime.pending.retain(|e| e.expires_ms > now_ms);
            if runtime.blocked_until_ms > now_ms {
                continue;
            }
            let eligible = runtime
                .pending
                .iter()
                .filter(|e| {
                    now_ms >= e.created_ms.saturating_add(COALESCE_MS)
                        && (!e.reason.anomaly()
                            || runtime.last_anomaly.get(&e.reason).is_none_or(|last| {
                                now_ms >= last.saturating_add(ANOMALY_INTERVAL_MS)
                            }))
                })
                .map(|e| e.created_ms)
                .min();
            if let Some(created) = eligible {
                if selected
                    .as_ref()
                    .is_none_or(|(_, oldest)| created < *oldest)
                {
                    selected = Some((id, created));
                }
            }
        }
        let (id, _) = selected?;
        let index = relation_index(&state.disk, &id).ok()?;
        let relation = state.disk.relations[index].relation.clone();
        let runtime = state.runtime.get_mut(&id)?;
        let target = runtime.target.clone()?;
        let mut events = Vec::new();
        let mut pending = VecDeque::new();
        while let Some(event) = runtime.pending.pop_front() {
            let ready = now_ms >= event.created_ms.saturating_add(COALESCE_MS)
                && (!event.reason.anomaly()
                    || runtime
                        .last_anomaly
                        .get(&event.reason)
                        .is_none_or(|last| now_ms >= last.saturating_add(ANOMALY_INTERVAL_MS)));
            if ready {
                events.push(event);
            } else {
                pending.push_back(event);
            }
        }
        runtime.pending = pending;
        for event in &events {
            if event.reason.anomaly() {
                runtime.last_anomaly.insert(event.reason, now_ms);
            }
        }
        let observation_revision = runtime.observation_revision;
        let reconcile_epoch = runtime.reconcile_epoch;
        let (tx, rx) = watch::channel(false);
        let run_id = Uuid::new_v4();
        state.runs.insert(
            run_id,
            Run {
                relation_id: id.clone(),
                owner: relation.owner.clone(),
                target: target.clone(),
                task_revision: relation.task_revision,
                reconcile_epoch,
                observation_epoch: relation.observation_epoch.clone(),
                observation_revision,
                events: events.clone(),
                cancel: tx,
            },
        );
        Some(SupervisorJob {
            run_id,
            relation_id: id,
            owner: relation.owner,
            target,
            task_revision: relation.task_revision,
            reconcile_epoch,
            observation_epoch: relation.observation_epoch,
            observation_revision,
            events,
            cancel: rx,
        })
    }
    /// 出站前复核所有关系身份、物质观察水位、取消和到期；网关出口仍需自己的可撤销许可。
    pub fn validate_job(&self, job: &SupervisorJob, now_ms: u64) -> Result<(), SupervisionError> {
        self.with_current_job(job, now_ms, || ())
    }

    /// 在同一关系修订下提交同步动作，动作不得再进入此 store。
    pub fn with_current_job<R>(
        &self,
        job: &SupervisorJob,
        now_ms: u64,
        commit: impl FnOnce() -> R,
    ) -> Result<R, SupervisionError> {
        let state = self.state.lock().unwrap();
        let run = state.runs.get(&job.run_id).ok_or(SupervisionError::Stale)?;
        if *run.cancel.borrow()
            || !job_matches(run, job)
            || !run_current(&state, run)
            || state
                .runtime
                .get(&run.relation_id)
                .is_none_or(|r| r.observation_revision != run.observation_revision)
            || run.events.iter().any(|event| event.expires_ms <= now_ms)
        {
            return Err(SupervisionError::Stale);
        }
        Ok(commit())
    }

    pub fn finish(
        &self,
        job: SupervisorJob,
        now_ms: u64,
    ) -> Result<DeliveryTicket, SupervisionError> {
        let mut state = self.state.lock().unwrap();
        let run = state
            .runs
            .remove(&job.run_id)
            .ok_or(SupervisionError::Stale)?;
        let current = !*run.cancel.borrow()
            && job_matches(&run, &job)
            && run_current(&state, &run)
            && state
                .runtime
                .get(&run.relation_id)
                .is_some_and(|r| r.observation_revision == run.observation_revision)
            && run.events.iter().all(|e| e.expires_ms > now_ms);
        if !current {
            restore(&mut state, &run, now_ms);
            return Err(SupervisionError::Stale);
        }
        let id = Uuid::new_v4();
        state.deliveries.insert(id, run);
        Ok(DeliveryTicket { id })
    }
    pub fn abandon(&self, job: SupervisorJob, now_ms: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        state
            .runs
            .remove(&job.run_id)
            .is_some_and(|run| restore(&mut state, &run, now_ms))
    }

    /// 域池忙时保留原事件、观测水位和截止时间，避免高频争抢。
    pub fn defer_for_capacity(&self, job: SupervisorJob, now_ms: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(run) = state.runs.remove(&job.run_id) {
            restore(&mut state, &run, now_ms);
            if let Some(runtime) = state.runtime.get_mut(&run.relation_id) {
                runtime.blocked_until_ms = now_ms.saturating_add(COALESCE_MS);
                for event in run.events {
                    runtime.last_anomaly.remove(&event.reason);
                }
            }
        }
    }

    /// 终局错误不自动重排已消费的事件。后续真实边沿或显式查询可以再次入队。
    pub fn discard(&self, job: SupervisorJob) {
        self.state.lock().unwrap().runs.remove(&job.run_id);
    }

    pub fn discard_delivery(&self, ticket: DeliveryTicket) {
        self.state.lock().unwrap().deliveries.remove(&ticket.id);
    }

    pub fn abandon_delivery(&self, ticket: DeliveryTicket, now_ms: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        state
            .deliveries
            .remove(&ticket.id)
            .is_some_and(|run| restore(&mut state, &run, now_ms))
    }
    pub fn claim(
        &self,
        ticket: DeliveryTicket,
        now_ms: u64,
    ) -> Result<ClaimedReport, SupervisionError> {
        let mut state = self.state.lock().unwrap();
        let run = state
            .deliveries
            .remove(&ticket.id)
            .ok_or(SupervisionError::Stale)?;
        if !run_current(&state, &run)
            || state
                .runtime
                .get(&run.relation_id)
                .is_none_or(|r| r.observation_revision != run.observation_revision)
            || run.events.iter().any(|e| e.expires_ms <= now_ms)
        {
            restore(&mut state, &run, now_ms);
            return Err(SupervisionError::Stale);
        }
        let next_claim_seq = match state
            .runtime
            .get(&run.relation_id)
            .expect("persisted runtime")
            .report_claim_seq
            .checked_add(1)
        {
            Some(seq) => seq,
            None => {
                restore(&mut state, &run, now_ms);
                return Err(SupervisionError::Capacity);
            }
        };
        let index = relation_index(&state.disk, &run.relation_id)?;
        // 报告和它的认领票均只在本进程存活，重启后的关系仍强制对账。
        // 在同一短锁内发布内存水位，持久关系的写入留给正常的生命周期事务。
        state.disk.relations[index]
            .relation
            .delivered_observation_revision = run.observation_revision;
        let relation = state.disk.relations[index].relation.clone();
        let runtime = state
            .runtime
            .get_mut(&run.relation_id)
            .expect("persisted runtime");
        runtime.delivered_observation_revision = Some(run.observation_revision);
        runtime.delivered_reconcile_epoch = run.reconcile_epoch;
        runtime.report_claim_seq = next_claim_seq;
        runtime.report_eligible = true;
        Ok(ClaimedReport {
            relation,
            reconcile_epoch: run.reconcile_epoch,
            claim_seq: next_claim_seq,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    trait TestStore {
        fn bind(
            &self,
            target: SupervisorTarget,
            session: &str,
            scope: &str,
            authorization: &str,
            revision: u64,
        ) -> Result<SupervisorRelation, SupervisionError>;
        fn reconcile(
            &self,
            id: &str,
            target: SupervisorTarget,
        ) -> Result<SupervisorRelation, SupervisionError>;
        #[allow(clippy::too_many_arguments)]
        fn enqueue(
            &self,
            id: &str,
            owner: &SupervisorOwner,
            target: &SupervisorTarget,
            task: u64,
            revision: u64,
            reason: Trigger,
            now: u64,
            expires: u64,
        ) -> Result<(), SupervisionError>;
    }
    impl TestStore for SupervisorStore {
        fn bind(
            &self,
            target: SupervisorTarget,
            session: &str,
            scope: &str,
            authorization: &str,
            revision: u64,
        ) -> Result<SupervisorRelation, SupervisionError> {
            self.bind_with_epoch(
                target,
                session,
                scope,
                authorization,
                revision,
                "test-epoch",
            )
        }
        fn reconcile(
            &self,
            id: &str,
            target: SupervisorTarget,
        ) -> Result<SupervisorRelation, SupervisionError> {
            self.reconcile_with_epoch(id, target, "test-epoch")
        }
        fn enqueue(
            &self,
            id: &str,
            owner: &SupervisorOwner,
            target: &SupervisorTarget,
            task: u64,
            revision: u64,
            reason: Trigger,
            now: u64,
            expires: u64,
        ) -> Result<(), SupervisionError> {
            self.enqueue_with_epoch(
                id,
                owner,
                target,
                task,
                "test-epoch",
                revision,
                reason,
                now,
                expires,
            )
        }
    }

    fn target(pane: &str, generation: &str) -> SupervisorTarget {
        SupervisorTarget {
            device_id: "device".into(),
            pane_id: pane.into(),
            agent_id: "claude-code".into(),
            pty_session_id: format!("pty-{pane}"),
            cli_generation: generation.into(),
            writer_registration: format!("writer-{pane}"),
            native: None,
        }
    }

    #[test]
    fn durable_binding_requires_exact_reconciliation_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("supervision.json");
        let store = SupervisorStore::open(&path).unwrap();
        let relation = store
            .bind(target("p1", "1:2"), "chat", "scope", "auth", 1)
            .unwrap();
        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("writer-p1"));
        assert!(!disk.contains("pty-p1"));
        drop(store);
        let store = SupervisorStore::open(&path).unwrap();
        assert_eq!(store.snapshot()[0].status, RelationStatus::NeedsReconcile);
        assert_eq!(
            store.reconcile(&relation.id, target("p1", "3:4")),
            Err(SupervisionError::Stale)
        );
        assert_eq!(
            store
                .reconcile(&relation.id, target("p1", "1:2"))
                .unwrap()
                .status,
            RelationStatus::Active
        );
    }

    #[test]
    fn failed_durable_write_cannot_activate_relation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relations.json");
        let store = SupervisorStore::open(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            store.bind(target("p1", "1:2"), "chat", "scope", "auth", 1),
            Err(SupervisionError::Storage)
        );
        assert!(store.snapshot().is_empty());
    }

    #[test]
    fn owner_switch_cancels_real_receiver_and_rejects_late_result() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let a = store
            .bind(target("p1", "1:2"), "chat-a", "scope", "auth", 1)
            .unwrap();
        store
            .enqueue(
                &a.id,
                &a.owner,
                &target("p1", "1:2"),
                1,
                1,
                Trigger::Waiting,
                0,
                60_000,
            )
            .unwrap();
        let job = store.next(2_000).unwrap();
        assert!(!*job.cancel.borrow());
        let b = store.replace_owner(&a.id, &a.owner, "chat-b").unwrap();
        assert!(b.owner.epoch > a.owner.epoch);
        assert!(*job.cancel.borrow());
        assert_eq!(store.finish(job, 2_001), Err(SupervisionError::Stale));
    }

    #[test]
    fn coalescing_preserves_waiting_failure_and_interrupt_facts() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let a = store
            .bind(target("p1", "1:2"), "chat", "scope", "auth", 1)
            .unwrap();
        for (rev, reason) in [
            (1, Trigger::Waiting),
            (2, Trigger::Failed),
            (3, Trigger::Interrupted),
        ] {
            store
                .enqueue(
                    &a.id,
                    &a.owner,
                    &target("p1", "1:2"),
                    1,
                    rev,
                    reason,
                    0,
                    60_000,
                )
                .unwrap();
        }
        assert!(store.next(1_999).is_none());
        let job = store.next(2_000).unwrap();
        assert_eq!(
            job.events.iter().map(|e| e.reason).collect::<Vec<_>>(),
            vec![Trigger::Waiting, Trigger::Failed, Trigger::Interrupted]
        );
        let receipt = store.finish(job, 2_001).unwrap();
        assert!(store.claim(receipt, 2_001).is_ok());
    }

    #[test]
    fn newer_observation_rejects_old_result_and_preserves_unhandled_fact() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let a = store
            .bind(target("p1", "1:2"), "chat", "scope", "auth", 1)
            .unwrap();
        store
            .enqueue(
                &a.id,
                &a.owner,
                &target("p1", "1:2"),
                1,
                1,
                Trigger::Waiting,
                0,
                60_000,
            )
            .unwrap();
        let job = store.next(2_000).unwrap();
        store
            .enqueue(
                &a.id,
                &a.owner,
                &target("p1", "1:2"),
                1,
                2,
                Trigger::Progress,
                2_001,
                60_000,
            )
            .unwrap();
        assert_eq!(store.finish(job, 2_002), Err(SupervisionError::Stale));
        let job = store.next(4_001).unwrap();
        assert_eq!(
            job.events.iter().map(|e| e.reason).collect::<Vec<_>>(),
            vec![Trigger::Waiting, Trigger::Progress]
        );
    }

    #[test]
    fn delivered_report_cannot_reenter_context_after_observed_wait_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let relation = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        store
            .enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                1,
                Trigger::Waiting,
                0,
                60_000,
            )
            .unwrap();
        let job = store.next(2000).unwrap();
        let ticket = store.finish(job, 2001).unwrap();
        let claimed = store.claim(ticket, 2002).unwrap();
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                1,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                || "accepted"
            ),
            Some("accepted")
        );
        store
            .enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                2,
                Trigger::FactChanged,
                2003,
                60_000,
            )
            .unwrap();
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                1,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                || "accepted"
            ),
            None
        );
    }

    #[test]
    fn healthy_refresh_does_not_invalidate_inflight_analysis() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let a = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Waiting, 0, 60_000)
            .unwrap();
        let job = store.next(2_000).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 2, Trigger::Healthy, 2_500, 60_000)
            .unwrap();
        let ticket = store.finish(job, 3_000).unwrap();
        assert!(store.claim(ticket, 3_000).is_ok());
        assert!(store.next(4_000).is_none());
    }

    #[test]
    fn owner_switch_notifies_receipt_cancellation_and_revokes_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let a = store.bind(t.clone(), "chat-a", "scope", "auth", 1).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Waiting, 0, 60_000)
            .unwrap();
        let job = store.next(2_000).unwrap();
        let cancel = job.cancel.clone();
        let receipt = store.finish(job, 2_001).unwrap();
        store.replace_owner(&a.id, &a.owner, "chat-b").unwrap();
        assert!(*cancel.borrow());
        assert_eq!(store.claim(receipt, 2_002), Err(SupervisionError::Stale));
    }

    #[test]
    fn expired_unclaimed_receipt_does_not_block_fresh_work() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let a = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Waiting, 0, 3_000)
            .unwrap();
        let job = store.next(2_000).unwrap();
        let _unclaimed = store.finish(job, 2_001).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 2, Trigger::Progress, 3_000, 60_000)
            .unwrap();
        assert!(store.next(5_000).is_some());
    }

    #[test]
    fn owner_change_storage_failure_still_revokes_old_work() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("data");
        let store = SupervisorStore::open(parent.join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let a = store.bind(t.clone(), "chat-a", "scope", "auth", 1).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Waiting, 0, 60_000)
            .unwrap();
        let job = store.next(2_000).unwrap();
        std::fs::remove_file(parent.join("relations.json")).unwrap();
        std::fs::create_dir(parent.join("relations.json")).unwrap();
        assert_eq!(
            store.replace_owner(&a.id, &a.owner, "chat-b"),
            Err(SupervisionError::Storage)
        );
        assert!(*job.cancel.borrow());
        assert_ne!(store.snapshot()[0].status, RelationStatus::Active);
        assert_eq!(store.finish(job, 2_001), Err(SupervisionError::Stale));
    }

    #[test]
    fn repeated_same_anomaly_waits_thirty_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let a = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Failed, 0, 60_000)
            .unwrap();
        let job = store.next(2_000).unwrap();
        let receipt = store.finish(job, 2_001).unwrap();
        store.claim(receipt, 2_001).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 2, Trigger::Failed, 2_100, 60_000)
            .unwrap();
        assert!(store.next(31_999).is_none());
        assert!(store.next(32_000).is_some());
    }

    #[test]
    fn same_store_path_has_one_process_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relations.json");
        let first = SupervisorStore::open(&path).unwrap();
        assert!(SupervisorStore::open(&path).is_err());
        drop(first);
        assert!(SupervisorStore::open(&path).is_ok());
    }

    #[test]
    fn disabled_target_cannot_restart_until_old_worker_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let old = store.bind(t.clone(), "chat-a", "scope", "auth", 1).unwrap();
        store
            .enqueue(&old.id, &old.owner, &t, 1, 1, Trigger::Waiting, 0, 60_000)
            .unwrap();
        let old_job = store.next(2_000).unwrap();
        store.disable(&old.id, &old.owner).unwrap();
        let new = store.bind(t.clone(), "chat-b", "scope", "auth", 1).unwrap();
        store
            .enqueue(
                &new.id,
                &new.owner,
                &t,
                1,
                1,
                Trigger::Progress,
                2_000,
                60_000,
            )
            .unwrap();
        assert!(store.next(4_000).is_none());
        store.abandon(old_job, 4_000);
        assert!(store.next(4_000).is_some());
    }

    #[test]
    fn fact_change_invalidates_without_creating_new_work() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let a = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::FactChanged, 0, 60_000)
            .unwrap();
        assert!(store.next(2_000).is_none());
    }

    #[test]
    fn outbound_validation_detects_material_revision_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let a = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Waiting, 0, 60_000)
            .unwrap();
        let job = store.next(2_000).unwrap();
        assert_eq!(store.validate_job(&job, 2_001), Ok(()));
        store
            .enqueue(
                &a.id,
                &a.owner,
                &t,
                1,
                2,
                Trigger::FactChanged,
                2_002,
                60_000,
            )
            .unwrap();
        assert_eq!(
            store.validate_job(&job, 2_003),
            Err(SupervisionError::Stale)
        );
    }

    #[test]
    fn disabling_all_cancels_every_owner_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let mut jobs = Vec::new();
        for i in 0..2 {
            let t = target(&format!("p{i}"), "1:2");
            let a = store
                .bind(t.clone(), &format!("chat-{i}"), "scope", "auth", 1)
                .unwrap();
            store
                .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Waiting, 0, 60_000)
                .unwrap();
            jobs.push(store.next(2_000).unwrap());
        }
        store.disable_all().unwrap();
        assert!(jobs.iter().all(|job| *job.cancel.borrow()));
        assert!(store
            .snapshot()
            .iter()
            .all(|relation| relation.status == RelationStatus::Disabled));
        for job in jobs {
            assert_eq!(store.finish(job, 2_001), Err(SupervisionError::Stale));
        }
    }

    #[test]
    fn logical_relations_and_source_queue_have_hard_limits() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p0", "1:2");
        let first = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        for revision in 1..=128 {
            store
                .enqueue(
                    &first.id,
                    &first.owner,
                    &t,
                    1,
                    revision,
                    Trigger::Waiting,
                    0,
                    60_000,
                )
                .unwrap();
        }
        assert_eq!(
            store.enqueue(
                &first.id,
                &first.owner,
                &t,
                1,
                129,
                Trigger::Waiting,
                0,
                60_000
            ),
            Err(SupervisionError::QueueFull)
        );
        assert_eq!(store.next(2_000).unwrap().events.len(), 128);
        for i in 1..32 {
            store
                .bind(target(&format!("p{i}"), "1:2"), "chat", "scope", "auth", 1)
                .unwrap();
        }
        assert_eq!(
            store.bind(target("p32", "1:2"), "chat", "scope", "auth", 1),
            Err(SupervisionError::Capacity)
        );
    }

    #[test]
    fn inflight_expiry_notifies_but_holds_capacity_until_actual_end() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let mut jobs = Vec::new();
        for i in 0..4 {
            let t = target(&format!("p{i}"), "1:2");
            let a = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
            store
                .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Waiting, 0, 3_000)
                .unwrap();
            jobs.push(store.next(2_000).unwrap());
        }
        store.expire(3_000);
        assert!(jobs.iter().all(|job| *job.cancel.borrow()));
        let t = target("p4", "1:2");
        let a = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Progress, 3_000, 60_000)
            .unwrap();
        assert!(store.next(5_000).is_none());
        store.abandon(jobs.pop().unwrap(), 5_000);
        assert!(store.next(5_000).is_some());
    }

    #[test]
    fn native_epoch_change_cannot_create_two_owners_for_same_instance() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let mut first = target("pane", "1:2");
        first.native = Some(NativeAnchor {
            collector_epoch: "collector".into(),
            binding_id: "binding".into(),
            consent_revision: 1,
            collection_epoch: 1,
            compatibility_epoch: 1,
        });
        store
            .bind(first.clone(), "chat-a", "scope", "auth", 1)
            .unwrap();
        let mut second = first.clone();
        second.native.as_mut().unwrap().consent_revision = 2;
        assert_eq!(
            store.bind(second, "chat-b", "scope", "auth", 1),
            Err(SupervisionError::AlreadyBound)
        );
    }

    #[test]
    fn bind_accepts_initial_zero_native_collection_and_compatibility_epochs() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let mut fresh = target("pane-native", "1:2");
        fresh.native = Some(NativeAnchor {
            collector_epoch: "collector".into(),
            binding_id: "binding".into(),
            consent_revision: 1,
            collection_epoch: 0,
            compatibility_epoch: 0,
        });
        assert!(store
            .bind(fresh.clone(), "chat-a", "scope", "auth", 1)
            .is_ok());

        for mutate in [
            Box::new(|n: &mut NativeAnchor| n.consent_revision = 0)
                as Box<dyn FnOnce(&mut NativeAnchor)>,
            Box::new(|n: &mut NativeAnchor| n.collection_epoch = u64::MAX),
            Box::new(|n: &mut NativeAnchor| n.compatibility_epoch = u64::MAX),
        ] {
            let mut bad = target("pane-bad", "9:9");
            let mut native = NativeAnchor {
                collector_epoch: "collector".into(),
                binding_id: "binding".into(),
                consent_revision: 1,
                collection_epoch: 0,
                compatibility_epoch: 0,
            };
            mutate(&mut native);
            bad.native = Some(native);
            assert_eq!(
                store.bind(bad, "chat-a", "scope", "auth", 1),
                Err(SupervisionError::Invalid)
            );
        }
    }

    #[test]
    fn changed_writer_and_binding_cannot_overlap_old_worker_for_same_instance() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let first = target("pane", "1:2");
        let a = store
            .bind(first.clone(), "chat-a", "scope", "auth", 1)
            .unwrap();
        store
            .enqueue(&a.id, &a.owner, &first, 1, 1, Trigger::Waiting, 0, 60_000)
            .unwrap();
        let job = store.next(2_000).unwrap();
        store.disable(&a.id, &a.owner).unwrap();
        let mut second = first;
        second.writer_registration = "new-writer".into();
        let b = store
            .bind(second.clone(), "chat-b", "scope", "auth", 1)
            .unwrap();
        store
            .enqueue(
                &b.id,
                &b.owner,
                &second,
                1,
                1,
                Trigger::Waiting,
                2_000,
                60_000,
            )
            .unwrap();
        assert!(store.next(4_000).is_none());
        store.abandon(job, 4_000);
        assert!(store.next(4_000).is_some());
    }

    #[test]
    fn changed_job_fields_cannot_pass_outbound_validation() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let a = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Waiting, 0, 60_000)
            .unwrap();
        let mut job = store.next(2_000).unwrap();
        job.target.writer_registration = "other-writer".into();
        assert_eq!(
            store.validate_job(&job, 2_001),
            Err(SupervisionError::Stale)
        );
    }

    #[test]
    fn mismatched_durable_instance_digest_cannot_be_reconciled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relations.json");
        let store = SupervisorStore::open(&path).unwrap();
        let t = target("p1", "1:2");
        let a = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        drop(store);
        let mut wire: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        wire["relations"][0]["instance_digest"] = "0".repeat(64).into();
        std::fs::write(&path, serde_json::to_vec(&wire).unwrap()).unwrap();
        let store = SupervisorStore::open(&path).unwrap();
        assert_eq!(store.reconcile(&a.id, t), Err(SupervisionError::Stale));
    }

    #[test]
    fn observation_epoch_is_checked_and_new_epoch_resets_revision_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relations.json");
        let store = SupervisorStore::open(&path).unwrap();
        let t = target("p1", "1:2");
        let a = store
            .bind_with_epoch(t.clone(), "chat", "scope", "auth", 1, "process-a")
            .unwrap();
        store
            .enqueue_with_epoch(
                &a.id,
                &a.owner,
                &t,
                1,
                "process-a",
                7,
                Trigger::Waiting,
                0,
                60_000,
            )
            .unwrap();
        let job = store.next(2_000).unwrap();
        let receipt = store.finish(job, 2_001).unwrap();
        store.claim(receipt, 2_001).unwrap();
        drop(store);
        let store = SupervisorStore::open(&path).unwrap();
        let restored = store
            .reconcile_with_epoch(&a.id, t.clone(), "process-b")
            .unwrap();
        assert_eq!(restored.delivered_observation_revision, 0);
        assert_eq!(
            store.enqueue_with_epoch(
                &a.id,
                &a.owner,
                &t,
                1,
                "process-a",
                8,
                Trigger::Waiting,
                3_000,
                60_000
            ),
            Err(SupervisionError::Stale)
        );
        assert!(store
            .enqueue_with_epoch(
                &a.id,
                &a.owner,
                &t,
                1,
                "process-b",
                1,
                Trigger::Waiting,
                3_000,
                60_000
            )
            .is_ok());
    }

    #[test]
    fn four_inflight_and_one_per_instance_are_hard_caps() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        for n in 0..5 {
            let t = target(&format!("p{n}"), "1:2");
            let relation = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
            store
                .enqueue(
                    &relation.id,
                    &relation.owner,
                    &t,
                    1,
                    1,
                    Trigger::Progress,
                    0,
                    60_000,
                )
                .unwrap();
        }
        let jobs = (0..4)
            .map(|_| store.next(2_000).unwrap())
            .collect::<Vec<_>>();
        assert!(store.next(2_000).is_none());
        store.abandon(jobs.into_iter().next().unwrap(), 2_000);
        assert!(store.next(2_000).is_some());
    }

    #[test]
    fn claim_is_process_local_and_does_not_write_the_relation_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relations.json");
        let store = SupervisorStore::open(&path).unwrap();
        let t = target("p1", "1:2");
        let a = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        store
            .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Waiting, 0, 60_000)
            .unwrap();
        let job = store.next(2_000).unwrap();
        let ticket = store.finish(job, 2_001).unwrap();
        let original = std::fs::read(&path).unwrap();
        let claimed = store.claim(ticket, 2_002).unwrap();
        assert_eq!(claimed.relation.delivered_observation_revision, 1);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(store.state.lock().unwrap().deliveries.is_empty());
        drop(store);
        let reopened = SupervisorStore::open(&path).unwrap();
        assert_eq!(
            reopened.snapshot()[0].status,
            RelationStatus::NeedsReconcile
        );
        assert!(reopened.next(2_003).is_none());
    }

    #[test]
    fn reconcile_advances_monotonic_reconcile_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let a = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        assert_eq!(store.reconcile_epoch(&a.id), Some(0));
        store.invalidate_target(&a.id, &a.owner, &t).unwrap();
        store.reconcile(&a.id, t.clone()).unwrap();
        assert_eq!(store.reconcile_epoch(&a.id), Some(1));
        store
            .enqueue(&a.id, &a.owner, &t, 1, 1, Trigger::Waiting, 0, 60_000)
            .unwrap();
        let job = store.next(2_000).unwrap();
        assert_eq!(job.reconcile_epoch, 1);
    }

    #[test]
    fn prune_orphaned_prevents_capacity_exhaustion_across_thirty_five_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relations.json");
        for round in 0..35usize {
            let store = SupervisorStore::open(&path).unwrap();
            store.prune_orphaned(&HashSet::new()).unwrap();
            let t = target(&format!("p{round}"), &format!("1:{round}"));
            let relation = store
                .bind(t, &format!("chat-{round}"), "scope", "auth", 1)
                .unwrap();
            assert_eq!(relation.status, RelationStatus::Active);
        }
        let store = SupervisorStore::open(&path).unwrap();
        assert_eq!(store.prune_orphaned(&HashSet::new()).unwrap(), 1);
        assert!(store.snapshot().is_empty());
    }

    #[test]
    fn concurrent_open_rejects_with_storage_and_reopen_after_drop_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relations.json");
        let first = SupervisorStore::open(&path).unwrap();
        assert!(matches!(
            SupervisorStore::open(&path),
            Err(SupervisionError::Storage)
        ));
        drop(first);
        let second = SupervisorStore::open(&path).unwrap();
        assert!(second.snapshot().is_empty());
    }

    #[test]
    fn gap_or_queue_full_revokes_delivered_report_even_at_same_revision_or_unchanged_facts() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let relation = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();

        // 1) 同 revision 显式 revoke_reports（模拟事实不变的观察缺口）立即使旧报告失格。
        store
            .enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                5,
                Trigger::Waiting,
                0,
                60_000,
            )
            .unwrap();
        let job = store.next(2_000).unwrap();
        let ticket = store.finish(job, 2_001).unwrap();
        let first = store.claim(ticket, 2_002).unwrap();
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                5,
                first.reconcile_epoch,
                first.claim_seq,
                || "ok"
            ),
            Some("ok")
        );
        store.revoke_reports(&relation.id, &relation.owner, &t);
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                5,
                first.reconcile_epoch,
                first.claim_seq,
                || "ok"
            ),
            None
        );

        // 2) 同 revision 的 FactChanged 与去重命中的 HealthAnomaly 也必须撤销已认领报告资格。
        store
            .enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                5,
                Trigger::HealthAnomaly,
                2_100,
                60_000,
            )
            .unwrap();
        let job2 = store.next(4_100).unwrap();
        let ticket2 = store.finish(job2, 4_101).unwrap();
        let second = store.claim(ticket2, 4_102).unwrap();
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                5,
                second.reconcile_epoch,
                second.claim_seq,
                || "ok"
            ),
            Some("ok")
        );
        store
            .enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                5,
                Trigger::FactChanged,
                4_103,
                60_000,
            )
            .unwrap();
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                5,
                second.reconcile_epoch,
                second.claim_seq,
                || "ok"
            ),
            None
        );

        // 去重早退路径：即使 pending 中已有同 (reason, rev)，再次入队非 Healthy 触发也须撤销资格。
        store
            .enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                5,
                Trigger::Progress,
                4_200,
                60_000,
            )
            .unwrap();
        let job3 = store.next(6_200).unwrap();
        let ticket3 = store.finish(job3, 6_201).unwrap();
        let third = store.claim(ticket3, 6_202).unwrap();
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                5,
                third.reconcile_epoch,
                third.claim_seq,
                || "ok"
            ),
            Some("ok")
        );
        {
            let mut state = store.state.lock().unwrap();
            let runtime = state.runtime.get_mut(&relation.id).unwrap();
            runtime.pending.push_back(ObservationNotice {
                reason: Trigger::HealthAnomaly,
                observation_revision: 5,
                created_ms: 6_203,
                expires_ms: 60_000,
            });
        }
        store
            .enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                5,
                Trigger::HealthAnomaly,
                6_204,
                60_000,
            )
            .unwrap();
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                5,
                third.reconcile_epoch,
                third.claim_seq,
                || "ok"
            ),
            None
        );

        // 3) QueueFull 返回前也必须立刻撤销 report_eligible 并推进 observation_revision。
        {
            let mut state = store.state.lock().unwrap();
            let runtime = state.runtime.get_mut(&relation.id).unwrap();
            runtime.pending.clear();
            for offset in 0..PENDING_LIMIT {
                runtime.pending.push_back(ObservationNotice {
                    reason: Trigger::Progress,
                    observation_revision: 5 + offset as u64,
                    created_ms: 6_300,
                    expires_ms: 120_000,
                });
            }
            runtime.report_eligible = true;
        }
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                5,
                third.reconcile_epoch,
                third.claim_seq,
                || "ok"
            ),
            Some("ok")
        );
        assert_eq!(
            store.enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                200,
                Trigger::Waiting,
                6_301,
                120_000,
            ),
            Err(SupervisionError::QueueFull)
        );
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                5,
                third.reconcile_epoch,
                third.claim_seq,
                || "ok"
            ),
            None
        );
        assert_eq!(
            store
                .state
                .lock()
                .unwrap()
                .runtime
                .get(&relation.id)
                .unwrap()
                .observation_revision,
            200
        );
    }

    #[test]
    fn invalidate_and_reconcile_same_epoch_revokes_previous_delivered_report() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let relation = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();
        store
            .enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                7,
                Trigger::Waiting,
                0,
                60_000,
            )
            .unwrap();
        let job = store.next(2_000).unwrap();
        let ticket = store.finish(job, 2_001).unwrap();
        let claimed = store.claim(ticket, 2_002).unwrap();
        assert_eq!(claimed.reconcile_epoch, 0);
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                7,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                || "ok"
            ),
            Some("ok")
        );

        store
            .invalidate_target(&relation.id, &relation.owner, &t)
            .unwrap();
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                7,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                || "ok"
            ),
            None
        );

        // 同 observation_epoch 对账恢复 Active 后，旧报告依然失格（即便新对账尚未改变 observation_revision）。
        let reconciled = store.reconcile(&relation.id, t.clone()).unwrap();
        assert_eq!(reconciled.status, RelationStatus::Active);
        assert_eq!(store.reconcile_epoch(&relation.id), Some(1));
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                7,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                || "ok"
            ),
            None
        );
        assert_eq!(
            store.with_current_report(&relation, &t, 7, 1, claimed.claim_seq, || "ok"),
            None
        );

        // 对账后重新完成一次新认领：仅新报告有效，旧报告永久保持拒绝。
        store
            .enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                7,
                Trigger::UserRequest,
                2_100,
                60_000,
            )
            .unwrap();
        let post_job = store.next(4_100).unwrap();
        assert_eq!(post_job.reconcile_epoch, 1);
        let post_ticket = store.finish(post_job, 4_101).unwrap();
        let post_claimed = store.claim(post_ticket, 4_102).unwrap();
        assert_eq!(post_claimed.reconcile_epoch, 1);
        assert!(post_claimed.claim_seq > claimed.claim_seq);
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                7,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                || "old"
            ),
            None
        );
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                7,
                post_claimed.reconcile_epoch,
                post_claimed.claim_seq,
                || "new"
            ),
            Some("new")
        );
    }

    #[test]
    fn newer_claim_at_same_revision_supersedes_older_claim_seq() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let relation = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();

        store
            .enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                3,
                Trigger::Waiting,
                0,
                60_000,
            )
            .unwrap();
        let job1 = store.next(2_000).unwrap();
        let ticket1 = store.finish(job1, 2_001).unwrap();
        let first = store.claim(ticket1, 2_002).unwrap();
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                3,
                first.reconcile_epoch,
                first.claim_seq,
                || "first"
            ),
            Some("first")
        );

        // 同一 observation_revision=3 再次触发并认领新报告，旧 claim_seq 立即被淘汰。
        store
            .enqueue(
                &relation.id,
                &relation.owner,
                &t,
                1,
                3,
                Trigger::UserRequest,
                2_100,
                60_000,
            )
            .unwrap();
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                3,
                first.reconcile_epoch,
                first.claim_seq,
                || "first"
            ),
            None
        );
        let job2 = store.next(4_100).unwrap();
        let ticket2 = store.finish(job2, 4_101).unwrap();
        let second = store.claim(ticket2, 4_102).unwrap();
        assert_eq!(second.reconcile_epoch, first.reconcile_epoch);
        assert_eq!(second.claim_seq, first.claim_seq + 1);
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                3,
                first.reconcile_epoch,
                first.claim_seq,
                || "first"
            ),
            None
        );
        assert_eq!(
            store.with_current_report(
                &relation,
                &t,
                3,
                second.reconcile_epoch,
                second.claim_seq,
                || "second"
            ),
            Some("second")
        );
    }

    #[test]
    fn prune_disabled_or_overflow_preserves_reconcile_rows_until_limit_and_evicts_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relations.json");
        let mut ids = Vec::new();
        for round in 0..35usize {
            let store = SupervisorStore::open(&path).unwrap();
            store.prune_disabled_or_overflow(&HashSet::new()).unwrap();
            let t = target(&format!("p{round}"), &format!("1:{round}"));
            let relation = store
                .bind(t, &format!("chat-{round}"), "scope", "auth", 1)
                .unwrap();
            ids.push(relation.id);
        }
        let store = SupervisorStore::open(&path).unwrap();
        let snapshot = store.snapshot();
        assert_eq!(snapshot.len(), RELATION_LIMIT);
        assert!(snapshot
            .iter()
            .all(|r| r.status == RelationStatus::NeedsReconcile));

        // 超过 32 后再裁剪会从最旧开始逐出 1 条，预留新建槽位。
        assert_eq!(
            store.prune_disabled_or_overflow(&HashSet::new()).unwrap(),
            1
        );
        let after = store.snapshot();
        assert_eq!(after.len(), RELATION_LIMIT - 1);
        assert!(!after.iter().any(|r| r.id == ids[0]));
        assert!(after.iter().any(|r| r.id == ids[34]));
    }

    #[test]
    fn abandon_and_abandon_delivery_report_requeued_vs_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let store = SupervisorStore::open(dir.path().join("relations.json")).unwrap();
        let t = target("p1", "1:2");
        let rel = store.bind(t.clone(), "chat", "scope", "auth", 1).unwrap();

        // 1. abandon：未过期且关系仍当前 → true（已重新入队）；已过期 → false（终局丢弃）。
        store
            .enqueue(&rel.id, &rel.owner, &t, 1, 1, Trigger::Waiting, 0, 10_000)
            .unwrap();
        let job_requeue = store.next(2_000).unwrap();
        assert!(store.abandon(job_requeue, 2_500));
        let job_expired = store.next(4_500).unwrap();
        assert!(!store.abandon(job_expired, 10_000));

        // 2. abandon_delivery：未过期且当前 → true；关系失效或过期 → false。
        store
            .enqueue(
                &rel.id,
                &rel.owner,
                &t,
                1,
                2,
                Trigger::Waiting,
                10_100,
                20_000,
            )
            .unwrap();
        let job2 = store.next(12_100).unwrap();
        let ticket_requeue = store.finish(job2, 12_101).unwrap();
        assert!(store.abandon_delivery(ticket_requeue, 12_102));

        let job3 = store.next(14_102).unwrap();
        let ticket_terminal = store.finish(job3, 14_103).unwrap();
        store.invalidate_target(&rel.id, &rel.owner, &t).unwrap();
        assert!(!store.abandon_delivery(ticket_terminal, 14_104));
    }
}
