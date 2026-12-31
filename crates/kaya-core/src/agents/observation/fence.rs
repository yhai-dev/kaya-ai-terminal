//! 只限制自动操作的耐久 fence；永不签发执行许可。
use super::fence_store::{FenceStore, ScopeDocument, MAX_SCOPES};
use crate::coordination::work_store::gate_epoch::{GateEpochControlLock, GateEpochTicket};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeIdentity {
    pub device_digest: String,
    pub boot_digest: String,
    pub installation_digest: String,
    pub native_pid: u32,
    pub native_started_at: u64,
    pub pane_digest: String,
    pub generation_digest: String,
    pub writer_digest: String,
    pub pty_digest: String,
}
impl ScopeIdentity {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: &str,
        boot: &str,
        installation: &str,
        pid: u32,
        started_at: u64,
        pane: &str,
        generation: &str,
        writer: &str,
        pty: &str,
    ) -> Result<Self, FenceError> {
        if pid == 0
            || started_at == 0
            || [device, boot, installation, pane, generation, writer, pty]
                .iter()
                .any(|v| v.is_empty() || v.len() > 4096)
        {
            return Err(FenceError::InvalidIdentity);
        }
        Ok(Self {
            device_digest: digest("device", device),
            boot_digest: digest("boot", boot),
            installation_digest: digest("installation", installation),
            native_pid: pid,
            native_started_at: started_at,
            pane_digest: digest("pane", pane),
            generation_digest: digest("generation", generation),
            writer_digest: digest("writer", writer),
            pty_digest: digest("pty", pty),
        })
    }
    fn scope_id(&self) -> String {
        digest(
            "scope",
            &format!(
                "{}:{}:{}:{}:{}",
                self.device_digest,
                self.boot_digest,
                self.installation_digest,
                self.native_pid,
                self.native_started_at
            ),
        )
    }
    fn validate(&self) -> Result<(), FenceError> {
        if self.native_pid == 0
            || self.native_started_at == 0
            || [
                &self.device_digest,
                &self.boot_digest,
                &self.installation_digest,
                &self.pane_digest,
                &self.generation_digest,
                &self.writer_digest,
                &self.pty_digest,
            ]
            .iter()
            .any(|s| !valid_digest(s))
        {
            return Err(FenceError::InvalidIdentity);
        }
        Ok(())
    }
    fn target(&self) -> (String, String, String) {
        (
            self.pane_digest.clone(),
            self.generation_digest.clone(),
            self.writer_digest.clone(),
        )
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationScopeState {
    Open,
    Paused,
    NeedsReconcile,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialScopeState {
    Open,
    NeedsReconcile,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FenceReason {
    None,
    NativeInterrupt,
    Restarted,
    ObservationUnknown,
    PersistenceUnavailable,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeSnapshot {
    pub scope_id: String,
    pub identity: ScopeIdentity,
    pub revision: u64,
    pub state: AutomationScopeState,
    pub reason: FenceReason,
    pub collector_epoch_digest: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FenceError {
    Unavailable,
    Paused,
    NeedsReconcile,
    Unregistered,
    RevisionConflict,
    CapacityExceeded,
    InvalidIdentity,
    Busy,
}
impl std::fmt::Display for FenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for FenceError {}

impl ScopeSnapshot {
    pub(crate) fn validate(&self) -> Result<(), FenceError> {
        self.identity.validate()?;
        if self.scope_id != self.identity.scope_id()
            || self.revision == 0
            || self.revision == u64::MAX
            || !valid_digest(&self.collector_epoch_digest)
        {
            return Err(FenceError::InvalidIdentity);
        }
        Ok(())
    }
}
fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || b"abcdef".contains(&b))
}
fn digest(namespace: &str, value: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"kaya-observation-v1:");
    hash.update(namespace.as_bytes());
    hash.update([0]);
    hash.update(value.as_bytes());
    format!("{:x}", hash.finalize())
}

/// 生产者的准入守卫：先宣告、取准入锁，结束时撤销宣告。
struct ProducerAdmission<'a> {
    fence: &'a AutomaticContinuationFence,
    _admission: parking_lot::MutexGuard<'a, ()>,
}
impl Drop for ProducerAdmission<'_> {
    fn drop(&mut self) {
        self.fence.producer_inflight.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug)]
pub struct AutomaticContinuationCheck {
    local_epoch: Arc<AtomicU64>,
    revision: u64,
    available: Arc<AtomicBool>,
    shared: GateEpochTicket,
}
impl AutomaticContinuationCheck {
    /// 最后一笔 OS admission 只读原子状态，不等待 mutex 或磁盘。
    pub fn is_current(&self) -> bool {
        self.available.load(Ordering::SeqCst)
            && self.local_epoch.load(Ordering::SeqCst) == self.revision
            && self.shared.is_current()
    }
}
#[derive(Default)]
struct FenceMemory {
    scopes: BTreeMap<String, ScopeSnapshot>,
    pending: BTreeSet<(String, String, String)>,
    interrupts: BTreeSet<(String, String, String)>,
    ticket: Option<GateEpochTicket>,
    persisted: bool,
    /// 此 handle 已发布限制的精确共享代际；不可把其它 handle 未落盘的 pause 补成已提交。
    owned_epochs: BTreeSet<u64>,
    /// 只有已合并限制的固定本地版本可签票；不得在ticket()现取未消费mailbox的新版本。
    local_revision: u64,
    /// 最近一次成功 user `resume` 对应提交代际（按 `scope_id`）：
    /// 迟到 drain 的旧 `Paused(ObservationUnknown)`（全部 epoch <= 此值）
    /// 不得把已 Open 的 scope 重新暂停；`NativeInterrupt` / `NeedsReconcile`
    /// 与更新的暂停仍按优先级正常生效。
    resumed_epochs: BTreeMap<String, u64>,
}
/// 待登记 / 待中断的 mailbox 条目：是否中断与推进过的共享代际。
type DeferredTargets = BTreeMap<(String, String, String), (bool, BTreeSet<u64>)>;
/// 内存忙时暂存的暂停记录：原因与推进过的共享代际。
type DeferredPauses = BTreeMap<String, (FenceReason, BTreeSet<u64>)>;
pub struct AutomaticContinuationFence {
    store: Option<FenceStore>,
    memory: Mutex<FenceMemory>,
    operation: Mutex<()>,
    deferred_pauses: Mutex<DeferredPauses>,
    deferred_targets: Mutex<DeferredTargets>,
    /// 生产者准入锁：从最早的 local/shared 撤票开始，到 mailbox 写入或直接内存
    /// 限制完成为止，整段都在这把锁内。退休的最终临界区也按
    /// `memory → producer_admission → deferred_targets → deferred_pauses` 取锁，
    /// 因此生产者的撤票与 mailbox 要么整体先于最终复核被看见，要么整体在其之后。
    producer_admission: Mutex<()>,
    /// 已宣告但尚未完成的生产者数量。生产者在取准入锁之前先宣告，退休在发布
    /// 前据此拒绝删除：晚到的限制仍能落在仍存在的 scope 上，不会被丢掉。
    producer_inflight: AtomicUsize,
    deferred_overflow: AtomicBool,
    local_epoch: Arc<AtomicU64>,
    available: Arc<AtomicBool>,
    collector_epoch: String,
    /// 仅测试构建存在的退休流程探针；生产不持有任何额外状态。
    #[cfg(test)]
    probe: Mutex<Option<RetirementProbeFn>>,
    /// 仅测试构建存在的外层探针：在不持内存锁的位置触发真实生产路径。
    #[cfg(test)]
    external_probe: Mutex<Option<RetirementExternalProbeFn>>,
}
impl AutomaticContinuationFence {
    /// 宿主启动时统一处理缺 data root 与缺 kernel boot 身份的不同降级。
    pub fn load_for_bootstrap(
        path: Option<&Path>,
        collector_epoch: &str,
        boot: Option<&str>,
    ) -> Self {
        match (path, boot) {
            (Some(path), Some(boot)) if !boot.is_empty() => {
                Self::load_with_boot(path, collector_epoch, boot)
            }
            (Some(path), _) => Self::load(path, collector_epoch),
            _ => Self::unavailable(),
        }
    }
    pub fn unavailable() -> Self {
        Self {
            store: None,
            memory: Mutex::new(FenceMemory::default()),
            operation: Mutex::new(()),
            deferred_pauses: Mutex::new(BTreeMap::new()),
            deferred_targets: Mutex::new(BTreeMap::new()),
            producer_admission: Mutex::new(()),
            producer_inflight: AtomicUsize::new(0),
            deferred_overflow: AtomicBool::new(false),
            local_epoch: Arc::new(AtomicU64::new(1)),
            available: Arc::new(AtomicBool::new(false)),
            collector_epoch: String::new(),
            #[cfg(test)]
            probe: Mutex::new(None),
            #[cfg(test)]
            external_probe: Mutex::new(None),
        }
    }
    pub fn begin_interruption_for_target(
        &self,
        pane: &str,
        generation: &str,
        writer: &str,
    ) -> Result<(), FenceError> {
        self.begin_target(pane, generation, writer, true)
    }
    pub fn load(path: impl AsRef<Path>, collector_epoch: &str) -> Self {
        Self::load_inner(path.as_ref(), collector_epoch, None)
    }
    /// 当前 kernel boot identity 由原生身份层提供；不同 boot 的旧进程已不可能复活。
    pub fn load_with_boot(path: impl AsRef<Path>, collector_epoch: &str, boot: &str) -> Self {
        Self::load_inner(path.as_ref(), collector_epoch, Some(boot))
    }
    fn load_inner(path: &Path, collector_epoch: &str, boot: Option<&str>) -> Self {
        let store = FenceStore::open(path).ok();
        let f = Self {
            store,
            memory: Mutex::new(FenceMemory::default()),
            operation: Mutex::new(()),
            deferred_pauses: Mutex::new(BTreeMap::new()),
            deferred_targets: Mutex::new(BTreeMap::new()),
            producer_admission: Mutex::new(()),
            producer_inflight: AtomicUsize::new(0),
            deferred_overflow: AtomicBool::new(false),
            local_epoch: Arc::new(AtomicU64::new(1)),
            available: Arc::new(AtomicBool::new(false)),
            collector_epoch: digest("collector", collector_epoch),
            #[cfg(test)]
            probe: Mutex::new(None),
            #[cfg(test)]
            external_probe: Mutex::new(None),
        };
        let result = (|| {
            if collector_epoch.is_empty() {
                return Err(FenceError::InvalidIdentity);
            }
            let store = f.store.as_ref().ok_or(FenceError::Unavailable)?;
            let guard = store
                .epoch
                .lock_control()
                .map_err(|_| FenceError::Unavailable)?;
            let previous = store.read()?;
            let mut doc = previous.clone().unwrap_or_default();
            if let Some(boot) = boot {
                let current = digest("boot", boot);
                doc.scopes.retain(|s| s.identity.boot_digest == current);
                doc.retiring.retain(|s| s.identity.boot_digest == current);
            }
            // 退休意图必须比活动记录更长寿；所有事务入口都走同一恢复函数。
            // 旧 boot 已在上面过滤。
            recover_retiring(&mut doc)?;
            for scope in &mut doc.scopes {
                if scope.state == AutomationScopeState::Open
                    && scope.collector_epoch_digest != f.collector_epoch
                {
                    scope.state = AutomationScopeState::NeedsReconcile;
                    scope.reason = FenceReason::Restarted;
                    scope.revision = scope
                        .revision
                        .checked_add(1)
                        .ok_or(FenceError::Unavailable)?;
                }
            }
            let dirty = doc.durable_epoch != store.epoch.current();
            let recovered = !doc
                .scopes
                .iter()
                .any(|scope| scope.state == AutomationScopeState::Open);
            if previous.as_ref().is_some_and(|old| old != &doc) || (dirty && recovered) {
                // 新 collector 已把所有旧 Open 收紧；可以结算崩溃前没有提交的失效。
                // 同 epoch 的另一个活 handle 不得越过仍有 Open 的未知缺口。
                if dirty && !recovered {
                    return Err(FenceError::Unavailable);
                }
                doc.durable_epoch = store.epoch.bump_value();
                doc.settled_epochs.clear();
                store.write(&doc)?;
            }
            let ticket = store
                .epoch
                .ticket(&guard)
                .map_err(|_| FenceError::Unavailable)?;
            let mut mem = f.memory.lock();
            mem.scopes = doc
                .scopes
                .into_iter()
                .map(|s| (s.scope_id.clone(), s))
                .collect();
            mem.persisted = previous.is_some() || doc.durable_epoch != 1;
            mem.ticket = Some(ticket);
            mem.local_revision = 1;
            if mem
                .ticket
                .as_ref()
                .is_none_or(|ticket| !ticket.is_current())
                || doc.durable_epoch != store.epoch.current()
            {
                return Err(FenceError::Unavailable);
            }
            Ok(())
        })();
        f.available.store(result.is_ok(), Ordering::SeqCst);
        f
    }
    fn invalidate(&self, mem: &mut FenceMemory) -> u64 {
        if let Some(store) = &self.store {
            mem.owned_epochs.insert(store.epoch.bump_value());
        }
        mem.local_revision
    }
    fn invalidate_local(&self) -> u64 {
        self.local_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }
    /// 在 helper ACK / 磁盘队列之前调用；失败也不能重新放行旧票。
    pub fn begin_registration(
        &self,
        pane: &str,
        generation: &str,
        writer: &str,
    ) -> Result<(), FenceError> {
        self.begin_target(pane, generation, writer, false)
    }
    /// 取得生产者准入：先宣告，再取准入锁。
    ///
    /// 宣告发生在取锁之前，因此等待准入锁的生产者也会被退休的发布前检查看见，
    /// 它的晚到限制能落在仍存在的 scope 上而不会被丢掉。
    fn admit_producer(&self) -> ProducerAdmission<'_> {
        self.producer_inflight.fetch_add(1, Ordering::SeqCst);
        let admission = self.producer_admission.lock();
        ProducerAdmission {
            fence: self,
            _admission: admission,
        }
    }
    fn begin_target(
        &self,
        pane: &str,
        generation: &str,
        writer: &str,
        interrupted: bool,
    ) -> Result<(), FenceError> {
        validate_target(pane, generation, writer)?;
        let operation = if interrupted {
            self.operation.try_lock()
        } else {
            None
        };
        let key = (
            digest("pane", pane),
            digest("generation", generation),
            digest("writer", writer),
        );
        // 准入锁覆盖整段生产：最早的 local/shared 撤票到 mailbox 写入或直接
        // 内存限制完成。退休的最终临界区也持这把锁，因此撤票与 mailbox 不会
        // 只完成一半。
        let _admission = self.admit_producer();
        // mailbox和本地代际在同一短锁内发布；drain也在这把锁内捕获固定版本，
        // 不能吞掉“已bump但尚未登记target”的中间状态。
        {
            let mut deferred = self.deferred_targets.lock();
            if deferred.len() >= MAX_SCOPES && !deferred.contains_key(&key) {
                self.available.store(false, Ordering::SeqCst);
                self.deferred_overflow.store(true, Ordering::SeqCst);
                return Err(FenceError::CapacityExceeded);
            }
            let record = deferred.entry(key.clone()).or_default();
            record.0 |= interrupted;
            if let Some(epoch) = interrupted
                .then(|| self.store.as_ref().map(|store| store.epoch.bump_value()))
                .flatten()
            {
                if record.1.len() >= 4096 {
                    self.available.store(false, Ordering::SeqCst);
                    self.deferred_overflow.store(true, Ordering::SeqCst);
                    return Err(FenceError::CapacityExceeded);
                }
                record.1.insert(epoch);
            }
            self.invalidate_local();
        }
        let Some(mut mem) = self.memory.try_lock() else {
            self.available.store(false, Ordering::SeqCst);
            return Err(FenceError::Busy);
        };
        self.drain_deferred_pauses(&mut mem)?;
        let known = mem.scopes.values().any(|scope| {
            scope.identity.target() == key || scope.identity.generation_digest == key.1
        });
        drop(mem);
        if interrupted {
            self.confirm_durable_interruption(operation, !known, |scope| {
                scope.identity.target() == key || scope.identity.generation_digest == key.1
            })
        } else {
            Ok(())
        }
    }
    pub fn begin_pause(&self, scope_id: &str, reason: FenceReason) -> Result<(), FenceError> {
        let operation = self.operation.try_lock();
        // 准入锁覆盖整段生产：最早的 local/shared 撤票到 mailbox 写入或直接内存
        // 限制完成；持锁期间只用 try_lock 取内存锁，不会与退休互相等待。
        let _admission = self.admit_producer();
        self.invalidate_local();
        let Some(mut mem) = self.memory.try_lock() else {
            self.available.store(false, Ordering::SeqCst);
            // 内存短锁忙时仍保存精确scope的限制，worker随后合并，不能永远污染无关目标。
            if let Some(store) = &self.store {
                let epoch = store.epoch.bump_value();
                let mut deferred = self.deferred_pauses.lock();
                if deferred.len() < MAX_SCOPES || deferred.contains_key(scope_id) {
                    let record = deferred
                        .entry(scope_id.to_owned())
                        .or_insert_with(|| (reason, BTreeSet::new()));
                    if restriction_rank(AutomationScopeState::Paused, reason)
                        > restriction_rank(AutomationScopeState::Paused, record.0)
                    {
                        record.0 = reason;
                    }
                    if record.1.len() < 4096 {
                        record.1.insert(epoch);
                    } else {
                        self.deferred_overflow.store(true, Ordering::SeqCst);
                    }
                } else {
                    self.deferred_overflow.store(true, Ordering::SeqCst);
                }
            }
            return Err(FenceError::Busy);
        };
        self.drain_deferred_pauses(&mut mem)?;
        if !mem.scopes.contains_key(scope_id) {
            return Err(FenceError::Unregistered);
        }
        let local_revision = self.invalidate(&mut mem);
        let scope = mem
            .scopes
            .get_mut(scope_id)
            .ok_or(FenceError::Unregistered)?;
        // 窄竞态：Interrupt 可能在 require_reconcile 的初次检查之后、这里之前落地。
        // 原生中断原因优先，任何非 Interrupt 的 pause 不得把它改写成 ObservationUnknown。
        let preserve_interrupt = scope.state == AutomationScopeState::Paused
            && scope.reason == FenceReason::NativeInterrupt
            && reason != FenceReason::NativeInterrupt;
        // 同一纪律向真实冲突推广：needs_reconcile 的人工核对入口不得被兼容性
        // pause 降级(Interrupt 仍可覆盖)。
        let preserve_reconcile = scope.state == AutomationScopeState::NeedsReconcile
            && reason != FenceReason::NativeInterrupt;
        if !preserve_reconcile {
            scope.state = AutomationScopeState::Paused;
        }
        if !preserve_interrupt && !preserve_reconcile {
            scope.reason = reason;
        }
        scope.revision = scope
            .revision
            .checked_add(1)
            .filter(|n| *n != u64::MAX)
            .ok_or(FenceError::Unavailable)?;
        mem.local_revision = local_revision;
        drop(mem);
        self.confirm_durable_interruption(operation, false, |scope| scope.scope_id == scope_id)
    }
    /// 已关联旧 scope 只有仍存在可恢复的耐久记录时，才确认中断已接收；
    /// 未关联新 target 仍只形成 pending 候选。deny 已在调用前发布；锁忙或读盘
    /// 不确定时返回错误，由后台 settle 收口。
    fn confirm_durable_interruption(
        &self,
        operation: Option<parking_lot::MutexGuard<'_, ()>>,
        allow_missing: bool,
        matches: impl FnMut(&ScopeSnapshot) -> bool,
    ) -> Result<(), FenceError> {
        let result = (|| {
            let Some(_operation) = operation else {
                return Err(FenceError::Busy);
            };
            let store = self.store.as_ref().ok_or(FenceError::Unavailable)?;
            let _control = store
                .epoch
                .try_lock_control()
                .map_err(|_| FenceError::Busy)?;
            let mut doc = store.read()?.unwrap_or_default();
            recover_retiring(&mut doc)?;
            if doc.scopes.iter().chain(&doc.retiring).any(matches) || allow_missing {
                Ok(())
            } else {
                Err(FenceError::Unregistered)
            }
        })();
        if result.is_err() {
            self.available.store(false, Ordering::SeqCst);
        }
        result
    }
    pub fn register(
        &self,
        identity: ScopeIdentity,
        initial: InitialScopeState,
    ) -> Result<ScopeSnapshot, FenceError> {
        self.register_checked(identity, initial, || true)
    }
    /// Collector 在耐久登记之后、开放自动检查之前复验不可换向的原候选。
    pub fn register_checked(
        &self,
        identity: ScopeIdentity,
        initial: InitialScopeState,
        validate: impl FnOnce() -> bool,
    ) -> Result<ScopeSnapshot, FenceError> {
        identity.validate()?;
        let id = identity.scope_id();
        // 即使调用方没有 handshake 预登记，也在任何磁盘等待前拒绝本目标。
        {
            let mut mem = self.memory.lock();
            self.invalidate_local();
            if mem.pending.len() >= MAX_SCOPES && !mem.pending.contains(&identity.target()) {
                return Err(FenceError::CapacityExceeded);
            }
            mem.pending.insert(identity.target());
            self.drain_deferred_pauses(&mut mem)?;
        }
        let result = self.transaction_checked(
            |doc, mem| {
                if let Some(existing) = doc.scopes.iter_mut().find(|s| s.scope_id == id) {
                    if let Some(local) = mem.scopes.get(&id) {
                        if local.state == AutomationScopeState::Paused
                            && local.revision >= existing.revision
                        {
                            existing.state = local.state;
                            existing.reason = local.reason;
                            existing.revision = local.revision;
                        }
                    }
                    if existing.identity != identity {
                        existing.identity = identity.clone();
                        existing.revision = next_revision(existing.revision)?;
                    }
                    if existing.collector_epoch_digest != self.collector_epoch
                        && existing.state == AutomationScopeState::Open
                    {
                        existing.state = AutomationScopeState::NeedsReconcile;
                        existing.reason = FenceReason::Restarted;
                        existing.revision = next_revision(existing.revision)?;
                    }
                    existing.collector_epoch_digest = self.collector_epoch.clone();
                    return Ok(existing.clone());
                }
                if doc.scopes.len() + doc.retiring.len() >= MAX_SCOPES {
                    return Err(FenceError::CapacityExceeded);
                }
                let record = ScopeSnapshot {
                    scope_id: id.clone(),
                    identity: identity.clone(),
                    revision: 1,
                    state: match initial {
                        InitialScopeState::Open => AutomationScopeState::Open,
                        InitialScopeState::NeedsReconcile => AutomationScopeState::NeedsReconcile,
                    },
                    reason: match initial {
                        InitialScopeState::Open => FenceReason::None,
                        InitialScopeState::NeedsReconcile => FenceReason::ObservationUnknown,
                    },
                    collector_epoch_digest: self.collector_epoch.clone(),
                };
                doc.scopes.push(record.clone());
                Ok(record)
            },
            Some(identity.target()),
            validate,
            false,
        );
        if result.is_err() {
            let _ = self.settle_rejected_candidates();
        }
        result
    }
    /// 真实冲突的统一持久化入口：先暂停并发布原子 deny，再把精确 scope 写成
    /// `NeedsReconcile`。锁、容量与失败语义完全复用 `pause` / `transaction`；
    /// 任何一步 Busy 或读盘失败都保持既有限制，不伪造人工冲突。
    pub fn require_reconcile(
        &self,
        scope_id: &str,
        reason: FenceReason,
    ) -> Result<ScopeSnapshot, FenceError> {
        // 已持久化冲突时保持幂等：不再推进 revision，也不会被 pause 降级。
        if let Some(mem) = self.memory.try_lock() {
            if let Some(scope) = mem.scopes.get(scope_id) {
                if scope.state == AutomationScopeState::NeedsReconcile
                    || (scope.state == AutomationScopeState::Paused
                        && scope.reason == FenceReason::NativeInterrupt)
                {
                    // 已持久冲突幂等；原生 Interrupt 暂停优先，不被兼容性冲突覆盖。
                    return Ok(scope.clone());
                }
            }
        }
        self.begin_pause(scope_id, reason)?;
        if let Some(mem) = self.memory.try_lock() {
            if let Some(scope) = mem.scopes.get(scope_id) {
                if scope.state == AutomationScopeState::Paused
                    && scope.reason == FenceReason::NativeInterrupt
                {
                    return Ok(scope.clone());
                }
            }
        }
        // pause 是 deny 的第一步；随后把内存记录直接提升为 NeedsReconcile，
        // 使持久化合并阶段不会把并发可见的限制降回 Paused。
        {
            let mut mem = self.memory.lock();
            let scope = mem
                .scopes
                .get_mut(scope_id)
                .ok_or(FenceError::Unregistered)?;
            scope.state = AutomationScopeState::NeedsReconcile;
            scope.reason = reason;
            scope.revision = next_revision(scope.revision)?;
            mem.local_revision = self.invalidate_local();
        }
        let result = self.transaction(
            |doc, mem| {
                // 事务内再复核一次：Interrupt 可能在本函数 snapshot 之后、
                // 事务开始之前完成；NativeInterrupt Paused 必须原样保留。
                let local = mem.scopes.get(scope_id);
                if local.is_some_and(|scope| {
                    scope.state == AutomationScopeState::Paused
                        && scope.reason == FenceReason::NativeInterrupt
                }) {
                    return Ok(local.cloned().unwrap());
                }
                let scope = doc
                    .scopes
                    .iter_mut()
                    .find(|s| s.scope_id == scope_id)
                    .ok_or(FenceError::Unregistered)?;
                if scope.state == AutomationScopeState::Paused
                    && scope.reason == FenceReason::NativeInterrupt
                {
                    return Ok(scope.clone());
                }
                scope.state = AutomationScopeState::NeedsReconcile;
                scope.reason = reason;
                scope.revision = next_revision(scope.revision)?
                    .max(mem.scopes.get(scope_id).map_or(1, |s| s.revision));
                scope.collector_epoch_digest = self.collector_epoch.clone();
                Ok(scope.clone())
            },
            None,
        );
        if result.is_err() {
            let _ = self.settle_rejected_candidates();
        }
        result
    }
    pub fn pause(&self, scope_id: &str, reason: FenceReason) -> Result<ScopeSnapshot, FenceError> {
        self.begin_pause(scope_id, reason)?;
        self.transaction(
            |doc, mem| {
                let scope = doc
                    .scopes
                    .iter_mut()
                    .find(|s| s.scope_id == scope_id)
                    .ok_or(FenceError::Unregistered)?;
                scope.state = AutomationScopeState::Paused;
                scope.reason = reason;
                scope.revision = next_revision(scope.revision)?
                    .max(mem.scopes.get(scope_id).map_or(1, |s| s.revision));
                scope.collector_epoch_digest = self.collector_epoch.clone();
                Ok(scope.clone())
            },
            None,
        )
    }
    /// 调用方必须从 AuthenticatedUser 专用入口复验当前授权与原生绑定。
    /// 先落盘再发布 open；此 API 不派发、不补发、不释放任何 Claim。
    pub fn resume(&self, scope_id: &str, revision: u64) -> Result<ScopeSnapshot, FenceError> {
        self.resume_checked(scope_id, revision, || true)
    }
    pub fn resume_checked(
        &self,
        scope_id: &str,
        revision: u64,
        validate: impl FnOnce() -> bool,
    ) -> Result<ScopeSnapshot, FenceError> {
        let result = self.transaction_checked(
            |doc, mem| {
                let scope = doc
                    .scopes
                    .iter_mut()
                    .find(|s| s.scope_id == scope_id)
                    .ok_or(FenceError::Unregistered)?;
                if scope.revision != revision
                    || mem
                        .scopes
                        .get(scope_id)
                        .is_some_and(|s| s.revision != revision)
                {
                    return Err(FenceError::RevisionConflict);
                }
                scope.state = AutomationScopeState::Open;
                scope.reason = FenceReason::None;
                scope.revision = next_revision(revision)?;
                scope.collector_epoch_digest = self.collector_epoch.clone();
                Ok(scope.clone())
            },
            None,
            validate,
            true,
        );
        if result.is_err() {
            let _ = self.settle_rejected_candidates();
        }
        result
    }
    /// 只退休精确 revision 的 `Open` scope。
    ///
    /// `Paused` / `NeedsReconcile`、陈旧 revision、待登记 / 待暂停 mailbox 与
    /// 最终 `validate=false` 一律不得删除；退休不创建 Acceptance、不释放
    /// Claim，也不按 TTL / PID / pgid / Idle 判断。
    pub fn retire_open_checked(
        &self,
        scope_id: &str,
        expected_revision: u64,
        validate: impl FnOnce() -> bool,
    ) -> Result<(), FenceError> {
        let mut validate = Some(validate);
        let _operation = self.operation.lock();
        let store = self.store.as_ref().ok_or(FenceError::Unavailable)?;
        let guard = store
            .epoch
            .lock_control()
            .map_err(|_| FenceError::Unavailable)?;
        let previous = match store.read() {
            Ok(doc) => doc,
            Err(error) => {
                self.available.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        let mut doc = previous.clone().unwrap_or_default();
        recover_retiring(&mut doc).inspect_err(|_| {
            self.available.store(false, Ordering::SeqCst);
        })?;
        // 精确复核：同一 revision 的 Open，且目标上没有待登记 / 待暂停事实。
        let removed = {
            let mut mem = self.memory.lock();
            self.drain_deferred_pauses(&mut mem)?;
            if previous.is_none() && mem.persisted {
                self.available.store(false, Ordering::SeqCst);
                return Err(FenceError::Unavailable);
            }
            let scope = doc
                .scopes
                .iter()
                .find(|record| record.scope_id == scope_id)
                .ok_or(FenceError::Unregistered)?;
            if scope.revision != expected_revision {
                return Err(FenceError::RevisionConflict);
            }
            if scope.state != AutomationScopeState::Open {
                return Err(restrictive_error(scope.state));
            }
            if let Some(state) = Self::target_memory_restriction(&mem, scope_id, expected_revision)
            {
                return Err(restrictive_error(state));
            }
            let target = scope.identity.target();
            if mem.pending.contains(&target) || mem.interrupts.contains(&target) {
                return Err(FenceError::Unavailable);
            }
            scope.clone()
        };
        let target = removed.identity.target();
        doc.scopes.retain(|record| record.scope_id != scope_id);
        doc.retiring.push(removed.clone());
        // 初次复核之后、准备阶段之前不持内存锁：真实生产路径可在里发布限制。
        #[cfg(test)]
        self.external_probe(RetirementProbe::AfterPrecheck);
        // 撤票 → 原子写 → 读回。删除写盘一旦成功，后续任何出口都必须先走统一
        // 收口：把限制性记录写回磁盘、收紧内存并让 fence fail-closed。
        let mut deleted = false;
        let mut validation: Option<bool> = None;
        for _ in 0..3 {
            // 准备：合并迟到限制、撤票、推进耐久代际。第二轮起磁盘已删除，
            // 因此这里的错误同样必须汇入统一收口。
            let prepared = {
                let mut mem = self.memory.lock();
                (|| -> Result<Option<AutomationScopeState>, FenceError> {
                    self.drain_deferred_pauses(&mut mem)?;
                    reconcile_restrictions(&mut doc, &mem)?;
                    self.invalidate(&mut mem);
                    reconcile_epochs(&mut doc, &mem)?;
                    // 目标内存必须仍是精确 Open：初次复核之后可能有直接 pause
                    // 改写了内存记录（它不产生 mailbox 事实）。
                    Ok(Self::target_memory_restriction(
                        &mem,
                        scope_id,
                        expected_revision,
                    ))
                })()
            };
            match prepared {
                Err(error) => {
                    return self.finalize_retirement_failure(
                        store, &guard, &mut doc, &removed, &target, deleted, error, None,
                    )
                }
                // Paused / needs_reconcile 必须按对应状态统一收口，不得删除。
                Ok(Some(state)) => {
                    return self.finalize_retirement_failure(
                        store,
                        &guard,
                        &mut doc,
                        &removed,
                        &target,
                        deleted,
                        FenceError::Unavailable,
                        Some((state, restrictive_reason(state))),
                    )
                }
                Ok(None) => {}
            }
            let ticket = match store.epoch.ticket(&guard) {
                Ok(ticket) => ticket,
                Err(_) => {
                    return self.finalize_retirement_failure(
                        store,
                        &guard,
                        &mut doc,
                        &removed,
                        &target,
                        deleted,
                        FenceError::Unavailable,
                        None,
                    )
                }
            };
            if let Err(error) = store.write(&doc) {
                // 写盘失败：首轮删除尚未成功时磁盘上仍是原记录；删除已经成功时
                // 必须走统一收口，尝试把限制性记录写回，不能只收紧内存。
                return self.finalize_retirement_failure(
                    store, &guard, &mut doc, &removed, &target, deleted, error, None,
                );
            }
            deleted = true;
            // 最终验证是调用方回调：不能持 deferred 锁（回调再进 fence 会自死锁），
            // 也不能持内存锁（回调可能等待同一把锁）。它在最终临界区之前执行，
            // 其后的 drain、状态复核与代际判定覆盖它之后的全部并发事实。
            // validate 是 FnOnce：只求值一次，三轮之间复用同一结论。
            let validated = *validation
                .get_or_insert_with(|| validate.take().map(|validate| validate()).unwrap_or(false));
            // 最终临界区：同时持有 memory 与 deferred mailbox 锁，完成
            // 「drain → 状态复核 → 发布」。这一段与 deferred 生产者线性化：
            // 生产者在临界区内的写入只能排在发布之后；磁盘等待不在临界区内。
            let step = {
                let mut mem = self.memory.lock();
                // 锁序：memory → producer_admission → deferred_targets → deferred_pauses。
                // 生产者持准入锁时只用 try_lock 取内存锁，因此不会形成等待环。
                let _admission = self.producer_admission.lock();
                let mut targets = self.deferred_targets.lock();
                let mut deferred = self.deferred_pauses.lock();
                let drained = self.drain_deferred_locked(&mut mem, &mut targets, &mut deferred);
                #[cfg(test)]
                self.probe(RetirementProbe::AfterFinalDrain, &mut mem);
                #[cfg(test)]
                self.probe(RetirementProbe::AfterDeleteWrite, &mut mem);
                match drained {
                    Err(error) => Err(error),
                    Ok(()) if !validated => {
                        // 最终验证失败：目标必须保持限制性状态。
                        Ok(RetirementStep::Restore(
                            AutomationScopeState::NeedsReconcile,
                            FenceReason::ObservationUnknown,
                        ))
                    }
                    Ok(()) => {
                        let review = self.final_review(
                            &mut mem,
                            &mut doc,
                            scope_id,
                            expected_revision,
                            &target,
                            &ticket,
                            store,
                        )?;
                        match review {
                            Some(step) => Ok(step),
                            None => {
                                #[cfg(test)]
                                self.probe(RetirementProbe::AfterFinalReview, &mut mem);
                                #[cfg(test)]
                                self.probe(RetirementProbe::BeforePublish, &mut mem);
                                // 发布前在同一把锁下重新确认干净。
                                if self.mailbox_dirty_locked(&mem, &target) {
                                    Ok(RetirementStep::Restore(
                                        AutomationScopeState::Paused,
                                        FenceReason::NativeInterrupt,
                                    ))
                                } else if self.producer_inflight.load(Ordering::SeqCst) > 0 {
                                    // 有生产者已宣告但尚未完成：它的晚到限制必须落在
                                    // 仍存在的 scope 上，退休不得把它删掉。
                                    Ok(RetirementStep::Restore(
                                        AutomationScopeState::Paused,
                                        FenceReason::NativeInterrupt,
                                    ))
                                } else {
                                    // 先在同一临界区内停止接受旧 scope 的内存操作，再提交
                                    // 清除耐久意图。写盘前崩溃有意图可恢复；写盘后旧
                                    // begin_pause 只能得到 Unregistered，不能确认一笔
                                    // 已无记录可恢复的暂停。
                                    self.available.store(false, Ordering::SeqCst);
                                    doc.retiring.retain(|record| record.scope_id != scope_id);
                                    mem.scopes = doc
                                        .scopes
                                        .iter()
                                        .cloned()
                                        .map(|scope| (scope.scope_id.clone(), scope))
                                        .collect();
                                    mem.persisted = true;
                                    mem.ticket = Some(ticket);
                                    mem.resumed_epochs.remove(scope_id);
                                    mem.owned_epochs.retain(|epoch| *epoch > doc.durable_epoch);
                                    Ok(RetirementStep::Commit)
                                }
                            }
                        }
                    }
                }
            };
            match step {
                Ok(RetirementStep::Commit) => {
                    if let Err(error) = store.write(&doc) {
                        return self.finalize_retirement_failure(
                            store, &guard, &mut doc, &removed, &target, deleted, error, None,
                        );
                    }
                    #[cfg(test)]
                    self.external_probe(RetirementProbe::AfterCommitWrite);
                    self.available.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                Ok(RetirementStep::Restore(state, reason)) => {
                    return self.finalize_retirement_failure(
                        store,
                        &guard,
                        &mut doc,
                        &removed,
                        &target,
                        deleted,
                        FenceError::Unavailable,
                        Some((state, reason)),
                    );
                }
                Ok(RetirementStep::Retry) => continue,
                Err(error) => {
                    return self.finalize_retirement_failure(
                        store, &guard, &mut doc, &removed, &target, deleted, error, None,
                    );
                }
            }
        }
        // 三轮未收敛：明确的最终恢复路径，不能只在内存收紧。
        self.finalize_retirement_failure(
            store,
            &guard,
            &mut doc,
            &removed,
            &target,
            deleted,
            FenceError::Unavailable,
            None,
        )
    }
    /// 退休失败后的统一收口。
    ///
    /// 磁盘已删除时先把限制性记录持久写回（迟到中断按 `paused` 恢复）；恢复
    /// 失败也必须收紧内存并把 fence 置为不可用，绝不把目标悄悄放开。
    #[allow(clippy::too_many_arguments)]
    fn finalize_retirement_failure(
        &self,
        store: &FenceStore,
        guard: &GateEpochControlLock<'_>,
        doc: &mut ScopeDocument,
        removed: &ScopeSnapshot,
        target: &(String, String, String),
        deleted: bool,
        error: FenceError,
        directive: Option<(AutomationScopeState, FenceReason)>,
    ) -> Result<(), FenceError> {
        // 磁盘已删除时必须把限制性记录写回；目标已被限制时同样要落盘，
        // 否则只收紧内存会让磁盘上的 open 记录在重启后复活。
        if deleted || directive.is_some() {
            let (state, reason) = directive.unwrap_or_else(|| {
                if self.late_interrupt_pending(target) {
                    (AutomationScopeState::Paused, FenceReason::NativeInterrupt)
                } else {
                    (
                        AutomationScopeState::NeedsReconcile,
                        FenceReason::ObservationUnknown,
                    )
                }
            });
            if self
                .restore_retired(store, guard, doc, removed, state, reason)
                .is_ok()
            {
                // 记录已耐久恢复为限制性状态；fence 仍按 fail-closed 收口。
                self.available.store(false, Ordering::SeqCst);
                return Err(error);
            }
        }
        // 磁盘上无法恢复：内存必须立刻收紧并撤票。
        self.restrict_failed_publication(&mut self.memory.lock(), removed)?;
        self.available.store(false, Ordering::SeqCst);
        Err(error)
    }
    /// 目标上仍有迟到中断时按暂停恢复；读不到时保守按需要核对处理。
    fn late_interrupt_pending(&self, target: &(String, String, String)) -> bool {
        self.memory
            .try_lock()
            .is_some_and(|mem| mem.interrupts.contains(target))
    }
    /// 安装退休流程探针；只在测试构建存在。
    #[cfg(test)]
    fn set_probe(&self, probe: impl FnMut(RetirementProbe, &mut FenceMemory) + Send + 'static) {
        *self.probe.lock() = Some(Box::new(probe));
    }
    /// 在持锁状态下调用探针，让测试确定性地注入并发事实。
    #[cfg(test)]
    fn probe(&self, phase: RetirementProbe, mem: &mut FenceMemory) {
        let mut slot = self.probe.lock();
        if let Some(probe) = slot.as_mut() {
            probe(phase, mem);
        }
    }
    /// 安装外层探针；调用点不持内存锁，测试可触发真实生产路径。
    #[cfg(test)]
    fn set_external_probe(&self, probe: impl Fn(RetirementProbe) + Send + 'static) {
        *self.external_probe.lock() = Some(Box::new(probe));
    }
    /// 在不持内存锁的位置调用外层探针。
    #[cfg(test)]
    fn external_probe(&self, phase: RetirementProbe) {
        let slot = self.external_probe.lock();
        if let Some(probe) = slot.as_ref() {
            probe(phase);
        }
    }
    /// 已在持锁状态下检查目标是否仍脏；调用方已完成最终 drain。
    fn mailbox_dirty_locked(&self, mem: &FenceMemory, target: &(String, String, String)) -> bool {
        mem.pending.contains(target) || mem.interrupts.contains(target)
    }
    /// 最终复核：drain 之后的精确状态检查。
    ///
    /// 返回 `Ok(None)` 表示目标仍可删除；否则给出应当收口或重写的结论。调用方
    /// 必须已持有 memory 与 deferred 锁，使本复核与 deferred 生产者线性化。
    #[allow(clippy::too_many_arguments)]
    fn final_review(
        &self,
        mem: &mut FenceMemory,
        doc: &mut ScopeDocument,
        scope_id: &str,
        expected_revision: u64,
        target: &(String, String, String),
        ticket: &GateEpochTicket,
        store: &FenceStore,
    ) -> Result<Option<RetirementStep>, FenceError> {
        let durable = doc.clone();
        reconcile_restrictions(doc, mem)?;
        // 写盘期间到达的限制还没落盘，需要重新写回。
        if *doc != durable {
            return Ok(Some(RetirementStep::Retry));
        }
        // 目标内存必须仍是精确 Open；非精确状态按对应状态收口。
        if let Some(state) = Self::target_memory_restriction(mem, scope_id, expected_revision) {
            return Ok(Some(RetirementStep::Restore(
                state,
                restrictive_reason(state),
            )));
        }
        // 迟到中断 / 新登记：目标重新有效，不能删除。
        if self.mailbox_dirty_locked(mem, target) {
            return Ok(Some(RetirementStep::Restore(
                AutomationScopeState::Paused,
                FenceReason::NativeInterrupt,
            )));
        }
        // 本地或共享代际被抢占：生产者的撤票先于其 mailbox 写入发布，
        // 因此代际检查是最终 mailbox 之外的最后一道线性化信号。
        if mem.local_revision != self.local_epoch.load(Ordering::SeqCst)
            || !ticket.is_current()
            || doc.durable_epoch != store.epoch.current()
        {
            return Ok(Some(RetirementStep::Restore(
                AutomationScopeState::NeedsReconcile,
                FenceReason::ObservationUnknown,
            )));
        }
        Ok(None)
    }
    /// 目标在内存中的精确状态：返回 None 表示仍是精确的 Open。
    ///
    /// 初次复核之后可能有直接 `pause` 改写内存记录（不产生 mailbox 事实），
    /// 因此准备与最终发布都必须在同一把内存锁下重新核验；版本已变按需要核对处理。
    fn target_memory_restriction(
        mem: &FenceMemory,
        scope_id: &str,
        expected_revision: u64,
    ) -> Option<AutomationScopeState> {
        let Some(local) = mem.scopes.get(scope_id) else {
            return Some(AutomationScopeState::NeedsReconcile);
        };
        if local.revision != expected_revision {
            return Some(match local.state {
                AutomationScopeState::Open => AutomationScopeState::NeedsReconcile,
                other => other,
            });
        }
        match local.state {
            AutomationScopeState::Open => None,
            other => Some(other),
        }
    }
    /// 退休失败时把记录放回限制性状态并耐久写回；不得让目标被悄悄放开。
    fn restore_retired(
        &self,
        store: &FenceStore,
        guard: &GateEpochControlLock<'_>,
        doc: &mut ScopeDocument,
        removed: &ScopeSnapshot,
        state: AutomationScopeState,
        reason: FenceReason,
    ) -> Result<(), FenceError> {
        let mut record = removed.clone();
        record.state = state;
        record.reason = reason;
        record.revision = next_revision(removed.revision)?;
        // 删除尚未落盘时记录仍在文档里：就地收紧而不是追加重复记录。
        match doc
            .scopes
            .iter_mut()
            .find(|scope| scope.scope_id == removed.scope_id)
        {
            Some(existing) => {
                existing.state = record.state;
                existing.reason = record.reason;
                existing.revision = record.revision;
            }
            None => doc.scopes.push(record),
        }
        doc.retiring
            .retain(|scope| scope.scope_id != removed.scope_id);
        // 合并最新限制；合并失败时仍要 best-effort 写回目标限制，但不得用未完整
        // 合并的文档覆盖内存投影——那会把其它 scope 的新限制回滚掉。
        for _ in 0..3 {
            let merged = {
                let mut mem = self.memory.lock();
                #[cfg(test)]
                self.probe(RetirementProbe::BeforeRestore, &mut mem);
                if self.drain_deferred_pauses(&mut mem).is_err() {
                    false
                } else {
                    reconcile_restrictions(doc, &mem).is_ok() && reconcile_epochs(doc, &mem).is_ok()
                }
            };
            let ticket = store
                .epoch
                .ticket(guard)
                .map_err(|_| FenceError::Unavailable)?;
            store.write(doc)?;
            if !merged {
                // 合并失败：保留现有内存限制，交由统一收口与延迟重试处理。
                return Err(FenceError::Unavailable);
            }
            #[cfg(test)]
            self.external_probe(RetirementProbe::AfterRestoreWrite);
            let mut mem = self.memory.lock();
            let durable = doc.clone();
            self.drain_deferred_pauses(&mut mem)?;
            reconcile_restrictions(doc, &mem)?;
            reconcile_epochs(doc, &mem)?;
            if *doc != durable {
                drop(mem);
                continue;
            }
            if !ticket.is_current() || doc.durable_epoch != store.epoch.current() {
                return Err(FenceError::Unavailable);
            }
            mem.scopes = doc
                .scopes
                .iter()
                .cloned()
                .map(|scope| (scope.scope_id.clone(), scope))
                .collect();
            mem.persisted = true;
            for scope in &doc.scopes {
                if scope.state == AutomationScopeState::Paused {
                    mem.interrupts.remove(&scope.identity.target());
                }
            }
            mem.ticket = Some(ticket);
            mem.owned_epochs.retain(|epoch| *epoch > doc.durable_epoch);
            self.available.store(true, Ordering::SeqCst);
            return Ok(());
        }
        Err(FenceError::Unavailable)
    }
    fn transaction<F>(
        &self,
        change: F,
        registered: Option<(String, String, String)>,
    ) -> Result<ScopeSnapshot, FenceError>
    where
        F: FnOnce(&mut ScopeDocument, &FenceMemory) -> Result<ScopeSnapshot, FenceError>,
    {
        self.transaction_checked(change, registered, || true, false)
    }
    fn transaction_checked<F, V>(
        &self,
        change: F,
        registered: Option<(String, String, String)>,
        validate: V,
        is_resume: bool,
    ) -> Result<ScopeSnapshot, FenceError>
    where
        F: FnOnce(&mut ScopeDocument, &FenceMemory) -> Result<ScopeSnapshot, FenceError>,
        V: FnOnce() -> bool,
    {
        let mut validate = Some(validate);
        let _operation = self.operation.lock();
        let store = self.store.as_ref().ok_or(FenceError::Unavailable)?;
        let guard = store
            .epoch
            .lock_control()
            .map_err(|_| FenceError::Unavailable)?;
        let previous = match store.read() {
            Ok(doc) => doc,
            Err(error) => {
                self.available.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        let mut doc = previous.clone().unwrap_or_default();
        recover_retiring(&mut doc).inspect_err(|_| {
            self.available.store(false, Ordering::SeqCst);
        })?;
        let result = {
            let mut mem = self.memory.lock();
            self.drain_deferred_pauses(&mut mem)?;
            if previous.is_none() && mem.persisted {
                self.available.store(false, Ordering::SeqCst);
                return Err(FenceError::Unavailable);
            }
            match change(&mut doc, &mem) {
                Ok(result) => result,
                Err(error) => return Err(error),
            }
        };
        // fsync 期间仍可收到中断。公开前将晚到限制合并并耐久写回；有界失败保留 deny。
        for _ in 0..3 {
            let local_revision = {
                let mut mem = self.memory.lock();
                self.drain_deferred_pauses(&mut mem)?;
                reconcile_restrictions(&mut doc, &mem)?;
                let local_revision = self.invalidate(&mut mem);
                reconcile_epochs(&mut doc, &mem)?;
                local_revision
            };
            // 在写盘前签出固定代际，后来的 pause 即使落在最终 publication 内也会使票失效。
            let ticket = store
                .epoch
                .ticket(&guard)
                .map_err(|_| FenceError::Unavailable)?;
            if let Err(error) = store.write(&doc) {
                self.restrict_failed_publication(&mut self.memory.lock(), &result)?;
                self.available.store(false, Ordering::SeqCst);
                return Err(error);
            }
            let mut mem = self.memory.lock();
            let durable = doc.clone();
            reconcile_restrictions(&mut doc, &mem)?;
            if doc != durable {
                drop(mem);
                continue;
            }
            if !ticket.is_current() || doc.durable_epoch != store.epoch.current() {
                self.restrict_failed_publication(&mut mem, &result)?;
                self.available.store(false, Ordering::SeqCst);
                return Err(FenceError::Unavailable);
            }
            let commit_epoch = doc.durable_epoch;
            if !validate.take().ok_or(FenceError::Unavailable)?() {
                self.restrict_failed_publication(&mut mem, &result)?;
                return Err(FenceError::Unavailable);
            }
            mem.scopes = doc
                .scopes
                .iter()
                .cloned()
                .map(|s| (s.scope_id.clone(), s))
                .collect();
            mem.persisted = true;
            if let Some(target) = &registered {
                mem.pending.remove(target);
            }
            if let Some(scope) = mem
                .scopes
                .get(&result.scope_id)
                .filter(|scope| scope.state == AutomationScopeState::Open)
            {
                let target = scope.identity.target();
                mem.pending.remove(&target);
                if is_resume {
                    // 用户显式 resume 成功打开 scope：记录提交代际并清理 <= 该代际的
                    // 残留 ObservationUnknown 延迟暂停（决不清理 NativeInterrupt）。
                    mem.resumed_epochs
                        .insert(result.scope_id.clone(), commit_epoch);
                    let mut deferred = self.deferred_pauses.lock();
                    if let Some((reason, epochs)) = deferred.get_mut(&result.scope_id) {
                        if *reason == FenceReason::ObservationUnknown {
                            let stale: Vec<u64> = epochs
                                .iter()
                                .copied()
                                .filter(|epoch| *epoch <= commit_epoch)
                                .collect();
                            for epoch in stale {
                                epochs.remove(&epoch);
                                mem.owned_epochs.insert(epoch);
                            }
                            if epochs.is_empty() {
                                deferred.remove(&result.scope_id);
                            }
                        }
                    }
                }
            }
            for scope in &doc.scopes {
                if scope.state == AutomationScopeState::Paused {
                    mem.interrupts.remove(&scope.identity.target());
                }
            }
            mem.ticket = Some(ticket);
            mem.local_revision = local_revision;
            mem.owned_epochs.retain(|epoch| *epoch > doc.durable_epoch);
            self.available.store(true, Ordering::SeqCst);
            return Ok(mem.scopes.get(&result.scope_id).cloned().unwrap_or(result));
        }
        self.restrict_failed_publication(&mut self.memory.lock(), &result)?;
        self.available.store(false, Ordering::SeqCst);
        Err(FenceError::Unavailable)
    }
    fn restrict_failed_publication(
        &self,
        mem: &mut FenceMemory,
        result: &ScopeSnapshot,
    ) -> Result<(), FenceError> {
        // 已写盘但未完成原候选/代际复验；后台settle不得把失败resume补成Open。
        let mut restricted = mem
            .scopes
            .get(&result.scope_id)
            .cloned()
            .unwrap_or_else(|| result.clone());
        if restricted.state != AutomationScopeState::Paused {
            restricted.state = AutomationScopeState::NeedsReconcile;
            restricted.reason = FenceReason::ObservationUnknown;
        }
        restricted.revision = next_revision(restricted.revision.max(result.revision))?;
        mem.pending.insert(restricted.identity.target());
        mem.scopes.insert(restricted.scope_id.clone(), restricted);
        mem.local_revision = self.invalidate(mem);
        Ok(())
    }
    fn ticket(&self, mem: &FenceMemory) -> Result<AutomaticContinuationCheck, FenceError> {
        if !self.available.load(Ordering::SeqCst)
            || mem.local_revision != self.local_epoch.load(Ordering::SeqCst)
        {
            return Err(FenceError::Unavailable);
        }
        let shared = mem
            .ticket
            .as_ref()
            .filter(|t| t.is_current())
            .ok_or(FenceError::Unavailable)?
            .clone();
        Ok(AutomaticContinuationCheck {
            local_epoch: self.local_epoch.clone(),
            revision: mem.local_revision,
            available: self.available.clone(),
            shared,
        })
    }
    pub fn check(&self, scope_id: &str) -> Result<AutomaticContinuationCheck, FenceError> {
        let mem = self.memory.try_lock().ok_or(FenceError::Busy)?;
        let scope = mem.scopes.get(scope_id).ok_or(FenceError::Unregistered)?;
        if mem.pending.contains(&scope.identity.target()) {
            return Err(FenceError::Unavailable);
        }
        check_state(scope.state)?;
        self.ticket(&mem)
    }
    pub fn check_for_target(
        &self,
        pane: &str,
        generation: &str,
        writer: &str,
    ) -> Result<AutomaticContinuationCheck, FenceError> {
        self.check_for_target_required(pane, generation, writer, false)
    }
    pub fn check_for_target_required(
        &self,
        pane: &str,
        generation: &str,
        writer: &str,
        require_registered: bool,
    ) -> Result<AutomaticContinuationCheck, FenceError> {
        validate_target(pane, generation, writer)?;
        let mem = self.memory.try_lock().ok_or(FenceError::Busy)?;
        let target = (
            digest("pane", pane),
            digest("generation", generation),
            digest("writer", writer),
        );
        if mem.pending.contains(&target) {
            return Err(FenceError::Unavailable);
        }
        let mut found = false;
        for scope in mem.scopes.values() {
            // 恢复期间 writer 尚未重新关联时，仍按原生前台 generation 拒绝旧执行。
            if scope.identity.generation_digest == target.1 {
                found = true;
                check_state(scope.state)?;
                if scope.identity.target() != target {
                    return Err(FenceError::NeedsReconcile);
                }
            }
        }
        if require_registered && !found {
            return Err(FenceError::Unregistered);
        }
        self.ticket(&mem)
    }
    pub fn snapshots(&self) -> Vec<ScopeSnapshot> {
        self.memory.lock().scopes.values().cloned().collect()
    }

    /// 丢弃 / 超时 / 版本或 consent 失败的候选仍保留目标 deny；后台同步已知限制后
    /// 重新签出当前磁盘快照票，让不相关实例可取得新检查。绝不把新候选补造成 Open。
    pub fn settle_rejected_candidates(&self) -> Result<(), FenceError> {
        let _operation = self.operation.lock();
        let store = self.store.as_ref().ok_or(FenceError::Unavailable)?;
        let guard = store
            .epoch
            .lock_control()
            .map_err(|_| FenceError::Unavailable)?;
        let previous = store.read().inspect_err(|_| {
            self.available.store(false, Ordering::SeqCst);
        })?;
        let mut doc = previous.clone().unwrap_or_default();
        let mut recovered = recover_retiring(&mut doc).inspect_err(|_| {
            self.available.store(false, Ordering::SeqCst);
        })?;
        {
            let mut mem = self.memory.lock();
            self.drain_deferred_pauses(&mut mem)?;
            if previous.is_none() && mem.persisted {
                self.available.store(false, Ordering::SeqCst);
                return Err(FenceError::Unavailable);
            }
            if !recovered
                && mem.ticket.as_ref().is_some_and(GateEpochTicket::is_current)
                && self.available.load(Ordering::SeqCst)
                && mem.owned_epochs.is_empty()
                && mem.local_revision == self.local_epoch.load(Ordering::SeqCst)
            {
                return Ok(());
            }
        }
        for _ in 0..3 {
            let before = doc.clone();
            let local_revision = {
                let mut mem = self.memory.lock();
                self.drain_deferred_pauses(&mut mem)?;
                reconcile_restrictions(&mut doc, &mem)?;
                reconcile_epochs(&mut doc, &mem)?;
                mem.local_revision
            };
            if recovered || doc != before {
                // 每个被合并的限制在发布时已撤票；不能用新的bump掩盖其它handle的缺口。
                store.write(&doc).inspect_err(|_| {
                    self.available.store(false, Ordering::SeqCst);
                })?;
                recovered = false;
            }
            let ticket = store
                .epoch
                .ticket(&guard)
                .map_err(|_| FenceError::Unavailable)?;
            let mut mem = self.memory.lock();
            let durable = doc.clone();
            reconcile_restrictions(&mut doc, &mem)?;
            reconcile_epochs(&mut doc, &mem)?;
            if doc != durable {
                drop(mem);
                continue;
            }
            if !ticket.is_current() || doc.durable_epoch != store.epoch.current() {
                drop(mem);
                continue;
            }
            // 没有 scope 的 pending 候选仍只在内存，不能被这次修复当成已关联。
            mem.scopes = doc
                .scopes
                .iter()
                .cloned()
                .map(|s| (s.scope_id.clone(), s))
                .collect();
            mem.persisted = previous.is_some() || !doc.scopes.is_empty();
            for scope in &doc.scopes {
                if scope.state == AutomationScopeState::Paused {
                    mem.interrupts.remove(&scope.identity.target());
                }
            }
            mem.ticket = Some(ticket);
            mem.local_revision = local_revision;
            mem.owned_epochs.retain(|epoch| *epoch > doc.durable_epoch);
            self.available.store(true, Ordering::SeqCst);
            return Ok(());
        }
        Err(FenceError::Unavailable)
    }
    fn drain_deferred_pauses(&self, mem: &mut FenceMemory) -> Result<(), FenceError> {
        if self.deferred_overflow.load(Ordering::SeqCst) {
            return Err(FenceError::CapacityExceeded);
        }
        let mut targets = self.deferred_targets.lock();
        let mut deferred = self.deferred_pauses.lock();
        self.drain_deferred_locked(mem, &mut targets, &mut deferred)
    }
    /// 已持 deferred 锁时的 drain。
    ///
    /// 调用方必须按既有锁序持有 `memory → deferred_targets → deferred_pauses`，
    /// 并在临界区结束前完成发布；这样最终 drain 与 deferred 生产者线性化，
    /// 生产者在临界区内的写入只能排在发布之后。
    fn drain_deferred_locked(
        &self,
        mem: &mut FenceMemory,
        targets: &mut DeferredTargets,
        deferred: &mut DeferredPauses,
    ) -> Result<(), FenceError> {
        if self.deferred_overflow.load(Ordering::SeqCst) {
            return Err(FenceError::CapacityExceeded);
        }
        for (target, (interrupted, epochs)) in targets.iter() {
            if mem.pending.len() >= MAX_SCOPES && !mem.pending.contains(target) {
                self.deferred_overflow.store(true, Ordering::SeqCst);
                return Err(FenceError::CapacityExceeded);
            }
            mem.pending.insert(target.clone());
            if *interrupted {
                mem.interrupts.insert(target.clone());
            }
            mem.owned_epochs.extend(epochs);
        }
        targets.clear();
        for (id, (reason, epochs)) in deferred.iter() {
            let scope = mem.scopes.get_mut(id).ok_or(FenceError::Unregistered)?;
            // 与 begin_pause / preserve_pause 同一纪律:延迟落地的限制不得降低
            // 既有优先级 —— Interrupt 原因保留,真实 needs_reconcile 也不被
            // 兼容性 pause 降级(deny 已由更高优先级承担,epoch 照常消费)。
            // 同时:已成功 user resume 为 Open 的 scope 不被 <= resume_epoch 的
            // 残留 ObservationUnknown 重新暂停;已在同一 ObservationUnknown 暂停态的
            // 重复延迟记录也不伪推进 revision(避免阻断合法 resume)。
            let stale_after_resume = *reason == FenceReason::ObservationUnknown
                && scope.state == AutomationScopeState::Open
                && mem
                    .resumed_epochs
                    .get(id)
                    .is_some_and(|resumed_at| epochs.iter().all(|epoch| epoch <= resumed_at));
            let redundant_observation_unknown = *reason == FenceReason::ObservationUnknown
                && scope.state == AutomationScopeState::Paused
                && scope.reason == FenceReason::ObservationUnknown;
            if stale_after_resume
                || redundant_observation_unknown
                || restriction_rank(AutomationScopeState::Paused, *reason)
                    < restriction_rank(scope.state, scope.reason)
            {
                mem.owned_epochs.extend(epochs);
                continue;
            }
            scope.state = AutomationScopeState::Paused;
            scope.reason = *reason;
            scope.revision = next_revision(scope.revision)?;
            mem.owned_epochs.extend(epochs);
        }
        deferred.clear();
        // target生产者必须先持targets锁才bump；这里的固定版本对应已合并的全部target。
        mem.local_revision = self.local_epoch.load(Ordering::SeqCst);
        Ok(())
    }
}
fn reconcile_epochs(doc: &mut ScopeDocument, mem: &FenceMemory) -> Result<(), FenceError> {
    let epochs: BTreeSet<_> = doc
        .settled_epochs
        .iter()
        .chain(mem.owned_epochs.iter())
        .copied()
        .filter(|epoch| *epoch > doc.durable_epoch)
        .collect();
    if epochs.len() > 4096 || epochs.contains(&u64::MAX) {
        return Err(FenceError::Unavailable);
    }
    doc.settled_epochs.clear();
    for epoch in epochs {
        if epoch == doc.durable_epoch + 1 {
            doc.durable_epoch = epoch;
        } else {
            doc.settled_epochs.push(epoch);
        }
    }
    Ok(())
}
fn validate_target(pane: &str, generation: &str, writer: &str) -> Result<(), FenceError> {
    if [pane, generation, writer]
        .iter()
        .any(|v| v.is_empty() || v.len() > 4096)
    {
        Err(FenceError::InvalidIdentity)
    } else {
        Ok(())
    }
}
fn recover_retiring(doc: &mut ScopeDocument) -> Result<bool, FenceError> {
    let retiring = std::mem::take(&mut doc.retiring);
    let recovered = !retiring.is_empty();
    for mut scope in retiring {
        scope.state = AutomationScopeState::NeedsReconcile;
        scope.reason = FenceReason::ObservationUnknown;
        scope.revision = next_revision(scope.revision)?;
        doc.scopes.push(scope);
    }
    Ok(recovered)
}
fn reconcile_restrictions(doc: &mut ScopeDocument, mem: &FenceMemory) -> Result<(), FenceError> {
    for record in &mut doc.scopes {
        if let Some(local) = mem.scopes.get(&record.scope_id) {
            preserve_pause(record, local);
        }
        if mem.interrupts.contains(&record.identity.target())
            && record.state != AutomationScopeState::Paused
        {
            record.state = AutomationScopeState::Paused;
            record.reason = FenceReason::NativeInterrupt;
            record.revision = next_revision(record.revision)?;
        }
    }
    Ok(())
}
fn preserve_pause(persisted: &mut ScopeSnapshot, local: &ScopeSnapshot) {
    if local.state != AutomationScopeState::Open && local.revision >= persisted.revision {
        // 限制性优先级(Interrupt 暂停 > needs_reconcile > 其它暂停):低优先级
        // 状态即使 revision 更大,也不得把更高优先级的持久限制降级。既有
        // Interrupt 规则如此,真实冲突的人工核对入口同样如此。
        if restriction_rank(local.state, local.reason)
            < restriction_rank(persisted.state, persisted.reason)
        {
            return;
        }
        persisted.state = local.state;
        persisted.reason = local.reason;
        persisted.revision = local.revision;
    }
}
/// 限制性状态优先级:NativeInterrupt 暂停(3) > 真实 NeedsReconcile(2) >
/// 其它暂停(1) > Open(0)。更低优先级不得靠更大的 revision 覆盖更高优先级,
/// 让人工核对入口(needs_reconcile)与原生中断语义同时稳定。
fn restriction_rank(state: AutomationScopeState, reason: FenceReason) -> u8 {
    match state {
        AutomationScopeState::Open => 0,
        AutomationScopeState::Paused if reason == FenceReason::NativeInterrupt => 3,
        AutomationScopeState::NeedsReconcile => 2,
        AutomationScopeState::Paused => 1,
    }
}

fn check_state(state: AutomationScopeState) -> Result<(), FenceError> {
    match state {
        AutomationScopeState::Open => Ok(()),
        AutomationScopeState::Paused => Err(FenceError::Paused),
        AutomationScopeState::NeedsReconcile => Err(FenceError::NeedsReconcile),
    }
}
/// 非 Open 状态对应的固定 reason；退休收口与恢复共用同一口径。
fn restrictive_reason(state: AutomationScopeState) -> FenceReason {
    match state {
        AutomationScopeState::Paused => FenceReason::NativeInterrupt,
        AutomationScopeState::Open | AutomationScopeState::NeedsReconcile => {
            FenceReason::ObservationUnknown
        }
    }
}
/// 非 Open 状态的既有拒绝码；退休与恢复共用同一口径。
fn restrictive_error(state: AutomationScopeState) -> FenceError {
    match state {
        AutomationScopeState::Open => FenceError::Unavailable,
        AutomationScopeState::Paused => FenceError::Paused,
        AutomationScopeState::NeedsReconcile => FenceError::NeedsReconcile,
    }
}
/// 退休流程的测试探针阶段；只在测试构建存在，生产零开销。
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RetirementProbe {
    /// 初次复核之后、准备阶段之前（此时不持内存锁）。
    AfterPrecheck,
    /// 删除写盘成功之后、写后复核之前。
    AfterDeleteWrite,
    /// 最终 drain 之后、代际判定之前。
    AfterFinalDrain,
    /// 最终复核通过之后、发布之前。
    AfterFinalReview,
    /// 最终检查之后、发布之前。
    BeforePublish,
    /// 统一收口写回限制性记录之前。
    BeforeRestore,
    /// 退休意图清除写盘成功之后、返回之前（此时不持内存锁）。
    AfterCommitWrite,
    /// 恢复写盘成功之后、写后合并之前（此时不持内存锁）。
    AfterRestoreWrite,
}
/// 仅测试构建使用的探针回调：阶段与可写的内存投影。
#[cfg(test)]
type RetirementProbeFn = Box<dyn FnMut(RetirementProbe, &mut FenceMemory) + Send>;
/// 仅测试构建使用的外层探针回调：在不持内存锁的位置调用真实生产路径。
#[cfg(test)]
type RetirementExternalProbeFn = Box<dyn Fn(RetirementProbe) + Send>;
/// 退休写后阶段的结论；写盘后的错误只能经统一收口返回。
enum RetirementStep {
    /// 内存已停止接受旧 scope 操作，可以持久清除退休意图并结束。
    Commit,
    /// 必须把记录恢复为限制性状态。
    Restore(AutomationScopeState, FenceReason),
    /// 写后复核发现尚未落盘的变化，需要重新写回。
    Retry,
}
fn next_revision(revision: u64) -> Result<u64, FenceError> {
    revision
        .checked_add(1)
        .filter(|n| *n != u64::MAX)
        .ok_or(FenceError::Unavailable)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn settled_target_interrupt_allows_the_first_exact_user_resume() {
        let dir = tempfile::tempdir().unwrap();
        let fence = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        let scope = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        fence
            .begin_interruption_for_target("pane", "1:123", "writer")
            .unwrap();
        fence.settle_rejected_candidates().unwrap();
        let paused = fence
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == scope.scope_id)
            .unwrap();
        assert_eq!(paused.state, AutomationScopeState::Paused);
        let resumed = fence
            .resume_checked(&scope.scope_id, paused.revision, || true)
            .unwrap();
        assert_eq!(resumed.state, AutomationScopeState::Open);
        assert!(fence.check(&scope.scope_id).unwrap().is_current());
    }
    #[test]
    fn late_available_publication_cannot_issue_the_unconsumed_target_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let fence = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        let queued = fence.check_for_target("pane", "1:123", "writer").unwrap();
        let held = fence.memory.lock();
        assert_eq!(
            fence.begin_registration("pane", "1:123", "writer"),
            Err(FenceError::Busy)
        );
        // 模拟publisher已经通过自己的最终检查，之后才覆盖available=true。
        // 它只能发布之前捕获的mem.local_revision，不能消费这个新mailbox版本。
        fence.available.store(true, Ordering::SeqCst);
        drop(held);
        assert!(!queued.is_current());
        assert!(fence.check_for_target("pane", "1:123", "writer").is_err());
        fence.settle_rejected_candidates().unwrap();
        assert!(fence.check_for_target("pane", "1:123", "writer").is_err());
        assert!(fence
            .check_for_target("other", "9:99", "writer")
            .unwrap()
            .is_current());
    }
    #[test]
    fn busy_target_interrupt_survives_settlement_and_later_registration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = AutomaticContinuationFence::load(&path, "e1");
        let scope = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let other = AutomaticContinuationFence::load(&path, "e1");
        let old = other.check(&scope.scope_id).unwrap();
        let held = fence.memory.lock();
        assert_eq!(
            fence.begin_interruption_for_target("pane", "1:123", "writer"),
            Err(FenceError::Busy)
        );
        assert!(!old.is_current());
        drop(held);
        fence.settle_rejected_candidates().unwrap();
        let rebound = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        assert_eq!(rebound.state, AutomationScopeState::Paused);
        assert!(fence.check(&scope.scope_id).is_err());
        assert!(fence
            .check_for_target("other", "9:99", "writer")
            .unwrap()
            .is_current());
    }
    #[test]
    fn busy_new_target_interrupt_stays_pending_until_registered_as_paused() {
        let dir = tempfile::tempdir().unwrap();
        let fence = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        let held = fence.memory.lock();
        assert_eq!(
            fence.begin_registration("pane", "1:123", "writer"),
            Err(FenceError::Busy)
        );
        assert_eq!(
            fence.begin_interruption_for_target("pane", "1:123", "writer"),
            Err(FenceError::Busy)
        );
        drop(held);
        fence.settle_rejected_candidates().unwrap();
        assert!(fence.check_for_target("pane", "1:123", "writer").is_err());
        assert!(fence
            .check_for_target("other", "9:99", "writer")
            .unwrap()
            .is_current());
        assert_eq!(
            fence
                .register(identity(1), InitialScopeState::Open)
                .unwrap()
                .state,
            AutomationScopeState::Paused
        );
    }
    #[test]
    fn busy_pause_is_settled_without_releasing_its_target_or_poisoning_unrelated_targets() {
        let dir = tempfile::tempdir().unwrap();
        let fence = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        let scope = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let old = fence.check(&scope.scope_id).unwrap();
        let held = fence.memory.lock();
        assert_eq!(
            fence.begin_pause(&scope.scope_id, FenceReason::NativeInterrupt),
            Err(FenceError::Busy)
        );
        assert!(!old.is_current());
        drop(held);
        fence.settle_rejected_candidates().unwrap();
        assert!(fence.check(&scope.scope_id).is_err());
        assert!(fence
            .check_for_target("other", "9:99", "writer")
            .unwrap()
            .is_current());
    }
    #[test]
    fn another_handle_cannot_settle_an_unpersisted_foreign_pause() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let first = AutomaticContinuationFence::load(&path, "e1");
        let one = first
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let two = first
            .register(identity(2), InitialScopeState::Open)
            .unwrap();
        let second = AutomaticContinuationFence::load(&path, "e1");
        first
            .begin_pause(&one.scope_id, FenceReason::NativeInterrupt)
            .unwrap();
        assert!(second.settle_rejected_candidates().is_err());
        assert!(second.check(&one.scope_id).is_err());
        // 外国尚未落盘的缺口不能被本handle自己的暂停或失败候选掩盖。
        second
            .begin_pause(&two.scope_id, FenceReason::NativeInterrupt)
            .unwrap();
        assert!(second.settle_rejected_candidates().is_err());
        assert!(second.check_for_target("other", "9:99", "writer").is_err());
        first.settle_rejected_candidates().unwrap();
        second.settle_rejected_candidates().unwrap();
        for fence in [&first, &second] {
            assert!(fence.check(&one.scope_id).is_err());
            assert!(fence.check(&two.scope_id).is_err());
            assert!(fence
                .check_for_target("other", "9:99", "writer")
                .unwrap()
                .is_current());
        }
        let reopened = AutomaticContinuationFence::load(&path, "e1");
        assert!(reopened
            .snapshots()
            .iter()
            .all(|scope| scope.state == AutomationScopeState::Paused));
    }
    #[test]
    fn failed_resume_during_foreign_pause_cannot_be_reopened_by_settlement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let first = AutomaticContinuationFence::load(&path, "e1");
        let one = first
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let two = first
            .register(identity(2), InitialScopeState::Open)
            .unwrap();
        let paused = first
            .pause(&one.scope_id, FenceReason::NativeInterrupt)
            .unwrap();
        let second = AutomaticContinuationFence::load(&path, "e1");
        second
            .begin_pause(&two.scope_id, FenceReason::NativeInterrupt)
            .unwrap();
        assert!(first
            .resume_checked(&one.scope_id, paused.revision, || true)
            .is_err());
        second.settle_rejected_candidates().unwrap();
        first.settle_rejected_candidates().unwrap();
        assert!(first.check(&one.scope_id).is_err());
        assert!(first.check(&two.scope_id).is_err());
        assert!(first
            .check_for_target("other", "9:99", "writer")
            .unwrap()
            .is_current());
        // 失败后的专用用户重试仍可按新revision恢复原scope，而非留下永久pending。
        let exact = first
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == one.scope_id)
            .unwrap();
        first
            .resume_checked(&one.scope_id, exact.revision, || true)
            .unwrap();
        assert!(first.check(&one.scope_id).unwrap().is_current());
    }
    #[test]
    fn rejected_pending_candidate_denies_only_its_target_for_fresh_checks() {
        let dir = tempfile::tempdir().unwrap();
        let f = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        let queued = f.check_for_target("other", "9:99", "other-writer").unwrap();
        f.begin_registration("pane", "1:123", "writer").unwrap();
        assert!(!queued.is_current());
        assert!(f.check_for_target("pane", "1:123", "writer").is_err());
        assert!(f
            .check_for_target("other", "9:99", "other-writer")
            .unwrap()
            .is_current());
        assert!(f
            .register_checked(identity(1), InitialScopeState::Open, || false)
            .is_err());
        assert!(f.check_for_target("pane", "1:123", "writer").is_err());
        assert!(f
            .check_for_target("other", "9:99", "other-writer")
            .unwrap()
            .is_current());
    }
    #[test]
    fn dropped_interrupt_candidate_still_persists_pause_and_refreshes_unrelated_tickets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        let scope = f.register(identity(1), InitialScopeState::Open).unwrap();
        let other_handle = AutomaticContinuationFence::load(&path, "e1");
        let old = other_handle.check(&scope.scope_id).unwrap();
        f.begin_pause(&scope.scope_id, FenceReason::NativeInterrupt)
            .unwrap();
        assert!(!old.is_current());
        f.settle_rejected_candidates().unwrap();
        assert!(f.check(&scope.scope_id).is_err());
        assert!(f
            .check_for_target("other", "9:99", "other-writer")
            .unwrap()
            .is_current());
        let restored = AutomaticContinuationFence::load(&path, "e1");
        assert_eq!(restored.snapshots()[0].state, AutomationScopeState::Paused);
        assert!(restored
            .check_for_target("other", "9:99", "other-writer")
            .unwrap()
            .is_current());
    }
    fn identity(n: u32) -> ScopeIdentity {
        ScopeIdentity::new(
            "device",
            "boot",
            "installation",
            n,
            123,
            "pane",
            &format!("{n}:123"),
            "writer",
            "pty",
        )
        .unwrap()
    }
    #[test]
    fn unknown_boot_preserves_existing_fences_without_blocking_unrelated_disabled_targets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let first = AutomaticContinuationFence::load_for_bootstrap(Some(&path), "e1", None);
        assert!(first
            .check_for_target_required("unrelated", "2:456", "writer", false)
            .unwrap()
            .is_current());
        let scope = first
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        first
            .pause(&scope.scope_id, FenceReason::NativeInterrupt)
            .unwrap();
        drop(first);
        let restored = AutomaticContinuationFence::load_for_bootstrap(Some(&path), "e2", None);
        assert!(restored
            .check_for_target("pane", "1:123", "writer")
            .is_err());
        assert!(restored
            .check_for_target("unrelated", "2:456", "writer")
            .unwrap()
            .is_current());
        assert!(
            AutomaticContinuationFence::load_for_bootstrap(None, "e1", None)
                .check_for_target("pane", "1:123", "writer")
                .is_err()
        );
    }
    #[test]
    fn resume_final_validation_failure_preserves_deny_and_never_replays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        let scope = f.register(identity(1), InitialScopeState::Open).unwrap();
        let paused = f
            .pause(&scope.scope_id, FenceReason::NativeInterrupt)
            .unwrap();
        assert!(f
            .resume_checked(&scope.scope_id, paused.revision, || false)
            .is_err());
        assert!(f.check(&scope.scope_id).is_err());
        drop(f);
        let restored = AutomaticContinuationFence::load(&path, "e2");
        assert!(restored.check(&scope.scope_id).is_err());
    }
    #[test]
    fn enabled_target_requires_durable_registration_before_its_first_event() {
        let dir = tempfile::tempdir().unwrap();
        let f = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        assert!(matches!(
            f.check_for_target_required("pane", "1:123", "writer", true),
            Err(FenceError::Unregistered)
        ));
        assert!(f
            .check_for_target_required("pane", "1:123", "writer", false)
            .unwrap()
            .is_current());
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        assert!(f
            .check_for_target_required("pane", "1:123", "writer", true)
            .unwrap()
            .is_current());
        f.pause(&s.scope_id, FenceReason::NativeInterrupt).unwrap();
        assert!(f
            .check_for_target_required("pane", "1:123", "writer", false)
            .is_err());
    }
    #[test]
    fn invalid_fixed_candidate_never_publishes_open_after_durable_registration() {
        let dir = tempfile::tempdir().unwrap();
        let f = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        assert!(f
            .register_checked(identity(1), InitialScopeState::Open, || false)
            .is_err());
        assert!(f.check_for_target("pane", "1:123", "writer").is_err());
    }
    #[test]
    fn pending_interrupt_cannot_be_cleared_by_first_open_registration() {
        let dir = tempfile::tempdir().unwrap();
        let f = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        f.begin_registration("pane", "1:123", "writer").unwrap();
        f.begin_interruption_for_target("pane", "1:123", "writer")
            .unwrap();
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        assert_eq!(s.state, AutomationScopeState::Paused);
        assert!(f.check(&s.scope_id).is_err());
        let f = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e2");
        assert_eq!(f.snapshots()[0].state, AutomationScopeState::Paused);
    }
    #[test]
    fn unknown_target_identity_and_unavailable_bootstrap_never_allow_auto_write() {
        assert!(AutomaticContinuationFence::unavailable()
            .check_for_target("pane", "1:123", "writer")
            .is_err());
        let dir = tempfile::tempdir().unwrap();
        let f = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        assert!(f.check_for_target("pane", "", "writer").is_err());
    }
    #[test]
    fn handshake_deny_precedes_registration_and_original_scope_survives_rebind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        let before = f.check_for_target("pane", "1:123", "writer").unwrap();
        f.begin_registration("pane", "1:123", "writer").unwrap();
        assert!(!before.is_current());
        assert!(f.check_for_target("pane", "1:123", "writer").is_err());
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        let old = f.check(&s.scope_id).unwrap();
        f.begin_pause(&s.scope_id, FenceReason::NativeInterrupt)
            .unwrap();
        assert!(!old.is_current());
        assert!(f.check(&s.scope_id).is_err());
        f.pause(&s.scope_id, FenceReason::NativeInterrupt).unwrap();
        drop(f);
        let f = AutomaticContinuationFence::load(&path, "e2");
        let rebound = ScopeIdentity::new(
            "device",
            "boot",
            "installation",
            1,
            123,
            "new-pane",
            "1:123",
            "new-writer",
            "new-pty",
        )
        .unwrap();
        let s2 = f.register(rebound, InitialScopeState::Open).unwrap();
        assert_eq!(s.scope_id, s2.scope_id);
        assert_eq!(s2.state, AutomationScopeState::Paused);
        assert_eq!(f.snapshots().len(), 1);
        f.resume(&s2.scope_id, s2.revision).unwrap();
        assert!(f
            .check_for_target("new-pane", "1:123", "new-writer")
            .unwrap()
            .is_current());
    }
    #[test]
    fn proven_new_kernel_boot_does_not_pause_unrelated_reused_pid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load_with_boot(&path, "e1", "boot");
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        f.pause(&s.scope_id, FenceReason::NativeInterrupt).unwrap();
        drop(f);
        let f = AutomaticContinuationFence::load_with_boot(&path, "e2", "new-boot");
        assert!(f.snapshots().is_empty());
        assert!(f
            .check_for_target("pane", "1:123", "writer")
            .unwrap()
            .is_current());
    }
    #[test]
    fn pending_pause_cannot_be_reopened_by_resume_when_revisions_tie() {
        let dir = tempfile::tempdir().unwrap();
        let f = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        let mut persisted = f.register(identity(1), InitialScopeState::Open).unwrap();
        persisted.revision = 3;
        let mut newer_pause = persisted.clone();
        newer_pause.state = AutomationScopeState::Paused;
        newer_pause.reason = FenceReason::NativeInterrupt;
        preserve_pause(&mut persisted, &newer_pause);
        assert_eq!(persisted.state, AutomationScopeState::Paused);
    }
    #[test]
    fn registering_scope_revokes_previously_queued_unscoped_write() {
        let dir = tempfile::tempdir().unwrap();
        let f =
            AutomaticContinuationFence::load(dir.path().join("automation-scopes.json"), "epoch-1");
        let queued = f.check_for_target("pane", "1:123", "writer").unwrap();
        assert!(queued.is_current());
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        assert!(!queued.is_current());
        assert!(f.check(&s.scope_id).unwrap().is_current());
    }
    #[test]
    fn require_reconcile_pauses_first_then_persists_needs_reconcile_without_skipping_steps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        let ticket = f.check(&s.scope_id).unwrap();
        let persisted = f
            .require_reconcile(&s.scope_id, FenceReason::ObservationUnknown)
            .unwrap();
        assert_eq!(persisted.state, AutomationScopeState::NeedsReconcile);
        assert_eq!(persisted.reason, FenceReason::ObservationUnknown);
        assert!(persisted.revision > s.revision);
        assert!(!ticket.is_current(), "真实冲突必须先撤掉旧自动写票");
        assert!(matches!(
            f.check(&s.scope_id),
            Err(FenceError::NeedsReconcile)
        ));
        // 再次调用不得无限推进 revision，也不得把持久冲突改回 Open。
        let again = f
            .require_reconcile(&s.scope_id, FenceReason::ObservationUnknown)
            .unwrap();
        assert_eq!(again.revision, persisted.revision);
        let reloaded = AutomaticContinuationFence::load(&path, "e1");
        assert_eq!(
            reloaded
                .snapshots()
                .into_iter()
                .find(|scope| scope.scope_id == s.scope_id)
                .unwrap()
                .state,
            AutomationScopeState::NeedsReconcile
        );
    }
    #[test]
    fn require_reconcile_busy_leaves_the_existing_state_and_is_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let f = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        // 内存短锁被占用：try_lock 判不出，必须按 Busy 返回且不写任何冲突。
        let held = f.memory.lock();
        let busy = f.require_reconcile(&s.scope_id, FenceReason::ObservationUnknown);
        drop(held);
        assert!(matches!(busy, Err(FenceError::Busy)));
        let after = f
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == s.scope_id)
            .unwrap();
        assert_eq!(after.state, AutomationScopeState::Open, "Busy 不得伪造冲突");
        assert_eq!(after.revision, s.revision);
        let retried = f
            .require_reconcile(&s.scope_id, FenceReason::ObservationUnknown)
            .unwrap();
        assert_eq!(retried.state, AutomationScopeState::NeedsReconcile);
    }
    #[test]
    fn require_reconcile_keeps_a_native_interrupt_pause() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        let paused = f.pause(&s.scope_id, FenceReason::NativeInterrupt).unwrap();
        let after = f
            .require_reconcile(&s.scope_id, FenceReason::ObservationUnknown)
            .unwrap();
        assert_eq!(after.state, AutomationScopeState::Paused);
        assert_eq!(after.reason, FenceReason::NativeInterrupt);
        assert_eq!(after.revision, paused.revision);
        let reloaded = AutomaticContinuationFence::load(&path, "e1");
        let scope = reloaded
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == s.scope_id)
            .unwrap();
        assert_eq!(scope.state, AutomationScopeState::Paused);
        assert_eq!(scope.reason, FenceReason::NativeInterrupt);
    }
    /// 窄窗口：Interrupt pause 在 `require_reconcile` 的初次检查之后、`begin_pause`
    /// 落地之前完成时，后者不得把既有 NativeInterrupt 原因改写成 ObservationUnknown。
    #[test]
    fn begin_pause_never_rewrites_an_existing_native_interrupt_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        let paused = f.pause(&s.scope_id, FenceReason::NativeInterrupt).unwrap();
        // 模拟竞态中落地的兼容性 pause：状态仍是 Paused + NativeInterrupt。
        f.begin_pause(&s.scope_id, FenceReason::ObservationUnknown)
            .unwrap();
        let after = f
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == s.scope_id)
            .unwrap();
        assert_eq!(after.state, AutomationScopeState::Paused);
        assert_eq!(
            after.reason,
            FenceReason::NativeInterrupt,
            "既有中断原因不得被兼容性未知覆盖"
        );
        assert!(after.revision >= paused.revision);
        // 内存锁忙时延迟落地的兼容性 pause 在 drain 时同样不得改写原因。
        {
            let _held = f.memory.lock();
            assert_eq!(
                f.begin_pause(&s.scope_id, FenceReason::ObservationUnknown),
                Err(FenceError::Busy)
            );
        }
        f.settle_rejected_candidates().unwrap();
        let drained = f
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == s.scope_id)
            .unwrap();
        assert_eq!(drained.state, AutomationScopeState::Paused);
        assert_eq!(drained.reason, FenceReason::NativeInterrupt);
        // require_reconcile 走同一窗口后同样保留 Interrupt，并耐久保持。
        let reconciled = f
            .require_reconcile(&s.scope_id, FenceReason::ObservationUnknown)
            .unwrap();
        assert_eq!(reconciled.state, AutomationScopeState::Paused);
        assert_eq!(reconciled.reason, FenceReason::NativeInterrupt);
        let persisted = AutomaticContinuationFence::load(&path, "e2")
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == s.scope_id)
            .unwrap();
        assert_eq!(persisted.state, AutomationScopeState::Paused);
        assert_eq!(persisted.reason, FenceReason::NativeInterrupt);
    }
    /// 合并阶段：即使本地 pause / needs_reconcile 的 revision 更新，也不得把
    /// 已持久化的 NativeInterrupt 原因改写。
    #[test]
    fn native_interrupt_survives_higher_revision_non_interrupt_restrictions() {
        let identity = identity(1);
        let mut persisted = ScopeSnapshot {
            scope_id: identity.scope_id(),
            identity: identity.clone(),
            revision: 3,
            state: AutomationScopeState::Paused,
            reason: FenceReason::NativeInterrupt,
            collector_epoch_digest: "a".repeat(64),
        };
        let local = ScopeSnapshot {
            state: AutomationScopeState::NeedsReconcile,
            reason: FenceReason::ObservationUnknown,
            revision: 9,
            ..persisted.clone()
        };
        preserve_pause(&mut persisted, &local);
        assert_eq!(persisted.state, AutomationScopeState::Paused);
        assert_eq!(persisted.reason, FenceReason::NativeInterrupt);
        assert_eq!(persisted.revision, 3);
        // 相反的 Interrupt 本地限制仍可覆盖普通 pause。
        let mut persisted = ScopeSnapshot {
            state: AutomationScopeState::Paused,
            reason: FenceReason::ObservationUnknown,
            revision: 3,
            ..persisted
        };
        let interrupt_local = ScopeSnapshot {
            state: AutomationScopeState::Paused,
            reason: FenceReason::NativeInterrupt,
            revision: 4,
            ..persisted.clone()
        };
        preserve_pause(&mut persisted, &interrupt_local);
        assert_eq!(persisted.reason, FenceReason::NativeInterrupt);
        assert_eq!(persisted.revision, 4);
    }
    /// 限制性优先级:NativeInterrupt 暂停 > 真实 NeedsReconcile > 其它暂停 > Open。
    /// 低优先级不得靠更大的 revision 覆盖高优先级。
    #[test]
    fn restriction_priority_never_downgrades_needs_reconcile() {
        let identity = identity(1);
        let reconciled = ScopeSnapshot {
            scope_id: identity.scope_id(),
            identity: identity.clone(),
            revision: 3,
            state: AutomationScopeState::NeedsReconcile,
            reason: FenceReason::ObservationUnknown,
            collector_epoch_digest: "a".repeat(64),
        };
        // local 是更低优先级的兼容性暂停,revision 更大也不得降级持久冲突。
        let mut persisted = reconciled.clone();
        let compat_local = ScopeSnapshot {
            state: AutomationScopeState::Paused,
            reason: FenceReason::ObservationUnknown,
            revision: 9,
            ..reconciled.clone()
        };
        preserve_pause(&mut persisted, &compat_local);
        assert_eq!(persisted.state, AutomationScopeState::NeedsReconcile);
        assert_eq!(persisted.revision, 3);
        // 反向:更高优先级的 local needs_reconcile 可覆盖普通暂停。
        let mut persisted = ScopeSnapshot {
            state: AutomationScopeState::Paused,
            reason: FenceReason::ObservationUnknown,
            revision: 3,
            ..reconciled.clone()
        };
        let reconcile_local = ScopeSnapshot {
            revision: 4,
            ..reconciled.clone()
        };
        preserve_pause(&mut persisted, &reconcile_local);
        assert_eq!(persisted.state, AutomationScopeState::NeedsReconcile);
        assert_eq!(persisted.revision, 4);
        // NativeInterrupt 仍高于 needs_reconcile。
        let mut persisted = reconciled.clone();
        let interrupt_local = ScopeSnapshot {
            state: AutomationScopeState::Paused,
            reason: FenceReason::NativeInterrupt,
            revision: 4,
            ..reconciled.clone()
        };
        preserve_pause(&mut persisted, &interrupt_local);
        assert_eq!(persisted.state, AutomationScopeState::Paused);
        assert_eq!(persisted.reason, FenceReason::NativeInterrupt);
        // Open 永不覆盖持久限制。
        let mut persisted = reconciled.clone();
        let open_local = ScopeSnapshot {
            state: AutomationScopeState::Open,
            reason: FenceReason::None,
            revision: 9,
            ..reconciled.clone()
        };
        preserve_pause(&mut persisted, &open_local);
        assert_eq!(persisted.state, AutomationScopeState::NeedsReconcile);
    }

    /// 延迟落地(deferred)的兼容性暂停不得把已持久 / 已发布的
    /// `needs_reconcile` 降级成 `paused`;重载磁盘后仍是 needs_reconcile。
    #[test]
    fn deferred_compatibility_pause_never_downgrades_needs_reconcile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        let reconciled = f
            .require_reconcile(&s.scope_id, FenceReason::ObservationUnknown)
            .unwrap();
        assert_eq!(
            reconciled.state,
            AutomationScopeState::NeedsReconcile,
            "前置:真实冲突必须已持久化"
        );
        // 内存短锁忙时的延迟兼容性暂停。
        {
            let _held = f.memory.lock();
            assert_eq!(
                f.begin_pause(&s.scope_id, FenceReason::ObservationUnknown),
                Err(FenceError::Busy)
            );
        }
        f.settle_rejected_candidates().unwrap();
        let after = f
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == s.scope_id)
            .unwrap();
        assert_eq!(
            after.state,
            AutomationScopeState::NeedsReconcile,
            "延迟 pause 不得把 needs_reconcile 降级: {after:?}"
        );
        let persisted = AutomaticContinuationFence::load(&path, "e2")
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == s.scope_id)
            .unwrap();
        assert_eq!(
            persisted.state,
            AutomationScopeState::NeedsReconcile,
            "磁盘上也必须保持 needs_reconcile"
        );
        // 仍保持 deny:人工入口存在。
        assert!(matches!(
            f.check(&s.scope_id),
            Err(FenceError::NeedsReconcile)
        ));
    }

    #[test]
    fn pause_revokes_body_to_cr_ticket_and_only_exact_revision_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let f = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        let body = f.check(&s.scope_id).unwrap();
        let paused = f.pause(&s.scope_id, FenceReason::NativeInterrupt).unwrap();
        assert!(!body.is_current());
        assert!(matches!(f.check(&s.scope_id), Err(FenceError::Paused)));
        assert_eq!(
            f.resume(&s.scope_id, s.revision),
            Err(FenceError::RevisionConflict)
        );
        f.resume(&s.scope_id, paused.revision).unwrap();
        assert!(!body.is_current());
        assert!(f.check(&s.scope_id).unwrap().is_current());
    }
    #[test]
    fn restart_never_reopens_an_open_scope_or_retargets_another_instance() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        drop(f);
        let f = AutomaticContinuationFence::load(&path, "e2");
        assert!(matches!(
            f.check(&s.scope_id),
            Err(FenceError::NeedsReconcile)
        ));
        assert!(f
            .check_for_target("new-pane", "1:123", "new-writer")
            .is_err());
        assert!(f
            .check_for_target("pane", "2:123", "writer")
            .unwrap()
            .is_current());
        let paused = f.pause(&s.scope_id, FenceReason::NativeInterrupt).unwrap();
        drop(f);
        let f = AutomaticContinuationFence::load(&path, "e3");
        assert_eq!(f.snapshots()[0].state, AutomationScopeState::Paused);
        assert_eq!(f.snapshots()[0].revision, paused.revision);
    }
    #[test]
    fn disk_failure_keeps_deny_and_failed_resume_cannot_publish_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        let old = f.check(&s.scope_id).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(f.pause(&s.scope_id, FenceReason::NativeInterrupt).is_err());
        assert!(!old.is_current());
        assert!(f.check(&s.scope_id).is_err());
        assert!(f.resume(&s.scope_id, s.revision + 1).is_err());
        assert!(f.check_for_target("pane", "1:123", "writer").is_err());
        let restored = AutomaticContinuationFence::load(&path, "e2");
        assert!(restored.check_for_target("other", "9:99", "other").is_err());
    }
    #[test]
    fn registration_failure_never_allows_first_automatic_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        std::fs::create_dir(&path).unwrap();
        assert!(f.register(identity(1), InitialScopeState::Open).is_err());
        assert!(f.check_for_target("pane", "1:123", "writer").is_err());
    }
    #[test]
    fn capacity_never_evicts_unsettled_scopes_and_persistence_is_metadata_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        for n in 1..=256 {
            f.register(identity(n), InitialScopeState::Open).unwrap();
        }
        assert_eq!(
            f.register(identity(257), InitialScopeState::Open),
            Err(FenceError::CapacityExceeded)
        );
        assert_eq!(f.snapshots().len(), 256);
        let data = std::fs::read_to_string(path).unwrap();
        assert!(!data.contains("installation\""));
        assert!(!data.contains("writer\""));
    }
    #[test]
    fn another_store_handle_cannot_keep_checks_across_a_pause() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let first = AutomaticContinuationFence::load(&path, "e1");
        let s = first
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let old = first.check(&s.scope_id).unwrap();
        let second = AutomaticContinuationFence::load(&path, "e1");
        second
            .pause(&s.scope_id, FenceReason::NativeInterrupt)
            .unwrap();
        assert!(!old.is_current());
        assert!(first.check(&s.scope_id).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn startup_creates_private_parent_chain_and_refuses_symlink_ancestors() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("new-root");
        let path = root.join("agent-observation/scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        assert!(f.check_for_target("pane", "1:123", "writer").is_ok());
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let alias = dir.path().join("alias");
        symlink(&elsewhere, &alias).unwrap();
        let bad = AutomaticContinuationFence::load(alias.join("observation/scopes.json"), "e1");
        assert!(bad.check_for_target("pane", "1:123", "writer").is_err());
        assert!(!elsewhere.join("observation").exists());
    }
    #[cfg(unix)]
    #[test]
    fn control_file_and_fixed_inode_are_private_and_symlinks_rejected() {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        let lock = dir.path().join("scopes.json.gate-epoch");
        let inode = std::fs::metadata(&lock).unwrap().ino();
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        f.pause(&s.scope_id, FenceReason::NativeInterrupt).unwrap();
        assert_eq!(std::fs::metadata(lock).unwrap().ino(), inode);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let alias = dir.path().join("alias.json");
        symlink(path, &alias).unwrap();
        let bad = AutomaticContinuationFence::load(alias, "e1");
        assert!(bad.check_for_target("pane", "1:123", "writer").is_err());
    }
    #[test]
    fn retire_open_checked_removes_only_the_exact_open_scope_and_persists_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = AutomaticContinuationFence::load(&path, "e1");
        let scope = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let queued = fence.check(&scope.scope_id).unwrap();
        assert!(queued.is_current());
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains(&scope.scope_id));

        fence
            .retire_open_checked(&scope.scope_id, scope.revision, || true)
            .unwrap();

        assert!(!queued.is_current(), "退休必须撤销本 handle 已签出的 check");
        assert!(fence.check(&scope.scope_id).is_err());
        assert!(fence.snapshots().is_empty());
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains(&scope.scope_id),
            "退休必须持久删除记录"
        );
        let reopened = AutomaticContinuationFence::load(&path, "e2");
        assert!(reopened.snapshots().is_empty());
        assert!(reopened.check(&scope.scope_id).is_err());
    }
    #[test]
    fn retire_open_checked_revokes_a_check_signed_by_another_handle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = AutomaticContinuationFence::load(&path, "e1");
        let scope = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let other = AutomaticContinuationFence::load(&path, "e1");
        let queued = other.check(&scope.scope_id).unwrap();
        assert!(queued.is_current());

        fence
            .retire_open_checked(&scope.scope_id, scope.revision, || true)
            .unwrap();

        assert!(!queued.is_current(), "另一 handle 的 check 必须同时失效");
        assert!(other.check(&scope.scope_id).is_err());
        assert_eq!(
            other.begin_pause(&scope.scope_id, FenceReason::NativeInterrupt),
            Err(FenceError::Unregistered),
            "退休完成后 sibling 必须读到耐久删除，不能凭旧内存确认暂停"
        );
        assert_eq!(
            other.begin_interruption_for_target("pane", "1:123", "writer"),
            Err(FenceError::Unregistered)
        );
    }
    #[test]
    fn retire_open_checked_frees_capacity_for_a_new_registration() {
        let dir = tempfile::tempdir().unwrap();
        let fence = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        for n in 1..=256 {
            fence
                .register(identity(n), InitialScopeState::Open)
                .unwrap();
        }
        assert_eq!(
            fence.register(identity(257), InitialScopeState::Open),
            Err(FenceError::CapacityExceeded)
        );
        let target = fence
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == identity(1).scope_id())
            .unwrap();
        fence
            .retire_open_checked(&target.scope_id, target.revision, || true)
            .unwrap();
        fence
            .register(identity(257), InitialScopeState::Open)
            .unwrap();
        assert_eq!(fence.snapshots().len(), 256);
    }
    #[test]
    fn retire_open_checked_refuses_paused_needs_reconcile_and_stale_revision() {
        let dir = tempfile::tempdir().unwrap();
        let fence = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        let open = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let unknown = fence
            .register(identity(2), InitialScopeState::NeedsReconcile)
            .unwrap();
        let paused = fence
            .pause(&open.scope_id, FenceReason::NativeInterrupt)
            .unwrap();

        assert_eq!(
            fence.retire_open_checked(&open.scope_id, paused.revision, || true),
            Err(FenceError::Paused)
        );
        assert_eq!(
            fence.retire_open_checked(&unknown.scope_id, unknown.revision, || true),
            Err(FenceError::NeedsReconcile)
        );
        assert_eq!(
            fence.retire_open_checked(&open.scope_id, open.revision, || true),
            Err(FenceError::RevisionConflict)
        );
        assert_eq!(
            fence.retire_open_checked("missing-scope", 1, || true),
            Err(FenceError::Unregistered)
        );
        let scopes = fence.snapshots();
        assert_eq!(scopes.len(), 2);
        assert!(scopes
            .iter()
            .any(|scope| scope.scope_id == open.scope_id
                && scope.state == AutomationScopeState::Paused));
        assert!(scopes.iter().any(|scope| scope.scope_id == unknown.scope_id
            && scope.state == AutomationScopeState::NeedsReconcile));
    }
    #[test]
    fn retire_open_checked_refuses_a_pending_or_interrupted_mailbox() {
        let dir = tempfile::tempdir().unwrap();
        let fence = AutomaticContinuationFence::load(dir.path().join("scopes.json"), "e1");
        let scope = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let clean = fence
            .register(identity(3), InitialScopeState::Open)
            .unwrap();
        fence.begin_registration("pane", "1:123", "writer").unwrap();
        assert!(matches!(
            fence.retire_open_checked(&scope.scope_id, scope.revision, || true),
            Err(FenceError::Unavailable)
        ));
        assert_eq!(fence.snapshots().len(), 2);

        let interrupted = fence
            .register(identity(2), InitialScopeState::Open)
            .unwrap();
        fence
            .begin_interruption_for_target("pane", "2:123", "writer")
            .unwrap();
        assert!(matches!(
            fence.retire_open_checked(&interrupted.scope_id, interrupted.revision, || true),
            Err(FenceError::Unavailable)
        ));
        assert_eq!(fence.snapshots().len(), 3);
        assert!(fence
            .snapshots()
            .iter()
            .any(|current| current.scope_id == scope.scope_id
                && current.state == AutomationScopeState::Open));

        // 拒绝只针对被占用的目标：没有 mailbox 的同批 scope 仍可精确退休。
        fence
            .retire_open_checked(&clean.scope_id, clean.revision, || true)
            .unwrap();
        assert_eq!(fence.snapshots().len(), 2);
    }
    #[test]
    fn retire_open_checked_keeps_the_scope_restricted_when_the_final_validation_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = AutomaticContinuationFence::load(&path, "e1");
        let scope = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        assert!(fence
            .retire_open_checked(&scope.scope_id, scope.revision, || false)
            .is_err());
        assert!(
            fence.check(&scope.scope_id).is_err(),
            "验证失败后不得把目标悄悄放开"
        );
        let reopened = AutomaticContinuationFence::load(&path, "e2");
        let restored = reopened
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == scope.scope_id)
            .expect("验证失败后记录必须耐久保留为限制性状态");
        assert_ne!(restored.state, AutomationScopeState::Open);
        assert!(reopened.check(&scope.scope_id).is_err());
    }
    #[test]
    fn a_late_interrupt_during_retirement_converges_to_paused_instead_of_deleting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = AutomaticContinuationFence::load(&path, "e1");
        let scope = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        assert!(fence
            .retire_open_checked(&scope.scope_id, scope.revision, || {
                // 只在最终发布边界才到达的中断必须让本次退休失败并收敛为暂停。
                fence
                    .begin_interruption_for_target("pane", "1:123", "writer")
                    .ok();
                true
            })
            .is_err());
        let current = fence
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == scope.scope_id)
            .expect("迟到中断后记录必须保留");
        assert_eq!(current.state, AutomationScopeState::Paused);
        assert!(fence.check(&scope.scope_id).is_err());
        let reopened = AutomaticContinuationFence::load(&path, "e2");
        let restored = reopened
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == scope.scope_id)
            .expect("迟到中断后记录必须耐久保留");
        assert_eq!(restored.state, AutomationScopeState::Paused);
    }
    #[test]
    fn a_failure_after_the_deletion_write_keeps_the_target_denied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = AutomaticContinuationFence::load(&path, "e1");
        let scope = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let queued = fence.check(&scope.scope_id).unwrap();
        assert!(queued.is_current());
        // validate 位于删除写盘之后的最终发布边界：在这里注入 drain 失败，
        // 让写后阶段的中断 / reconcile 路径真正返回错误。
        let result = fence.retire_open_checked(&scope.scope_id, scope.revision, || {
            fence.deferred_overflow.store(true, Ordering::SeqCst);
            true
        });
        assert!(result.is_err());
        assert!(!queued.is_current(), "删除写盘后的失败也必须撤销旧票");
        // fence 恢复可用并重新签票后，目标必须继续被拒绝，不能回到可自动续接。
        fence.deferred_overflow.store(false, Ordering::SeqCst);
        fence.settle_rejected_candidates().unwrap();
        assert!(
            fence.check_for_target("pane", "1:123", "writer").is_err(),
            "删除写盘后的失败不得让目标回到可自动续接"
        );
        assert!(fence.check(&scope.scope_id).is_err());
        let reopened = AutomaticContinuationFence::load(&path, "e2");
        let restored = reopened
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == scope.scope_id)
            .expect("删除写盘后的失败必须把限制性记录写回，不能让它消失");
        assert_ne!(restored.state, AutomationScopeState::Open);
        assert!(reopened.check(&scope.scope_id).is_err());
    }
    #[test]
    fn a_direct_pause_after_the_precheck_blocks_the_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = Arc::new(AutomaticContinuationFence::load(&path, "e1"));
        let target = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let queued = fence.check(&target.scope_id).unwrap();
        let scope_id = target.scope_id.clone();
        let producer = fence.clone();
        // 外层探针：初次复核之后、ticket 签发之前调用真实 begin_pause。此时内存空闲，
        // 生产者走直接路径改写内存记录（不产生 mailbox 事实），退休必须看见。
        fence.set_external_probe(move |phase| {
            if phase == RetirementProbe::AfterPrecheck {
                assert_eq!(
                    producer.begin_pause(&scope_id, FenceReason::NativeInterrupt),
                    Err(FenceError::Busy),
                    "退休持操作锁时仍发布 deny，但不得 ACK 为已完成耐久确认"
                );
            }
        });
        let result = fence.retire_open_checked(&target.scope_id, target.revision, || true);
        assert!(result.is_err(), "初次复核后的暂停必须阻止删除");
        assert!(!queued.is_current(), "旧 check 必须失效");
        // 内存：必须收敛为暂停，而不是开放。
        let current = fence
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == target.scope_id)
            .expect("暂停记录必须保留");
        assert_eq!(current.state, AutomationScopeState::Paused);
        assert!(fence.check(&target.scope_id).is_err());
        // 磁盘：限制性记录必须耐久保留为暂停。
        let reopened = AutomaticContinuationFence::load(&path, "e2");
        let restored = reopened
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == target.scope_id)
            .expect("暂停记录必须耐久保留");
        assert_eq!(restored.state, AutomationScopeState::Paused);
        assert!(reopened.check(&target.scope_id).is_err());
    }
    /// 生产者在最终 drain 之后到达：准入锁必须把它整体挡在临界区之外。
    #[test]
    fn a_producer_racing_the_final_drain_keeps_the_target_denied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = Arc::new(AutomaticContinuationFence::load(&path, "e1"));
        let target = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let queued = fence.check(&target.scope_id).unwrap();
        let producer_fence = fence.clone();
        let epoch = fence.store.as_ref().unwrap().epoch.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        // 探针：最终 drain 之后启动真实生产者。退休此时持准入锁，生产者必须整体
        // 阻塞到临界区结束（不得只完成撤票）。
        fence.set_probe(move |phase, _mem| {
            if phase != RetirementProbe::AfterFinalDrain {
                return;
            }
            let producer = producer_fence.clone();
            let epoch = epoch.clone();
            let baseline = epoch.current();
            std::thread::spawn(move || {
                producer
                    .begin_interruption_for_target("pane", "1:123", "writer")
                    .ok();
            });
            // 有界等待生产者的撤票（共享代际推进）：修复前它会在临界区内完成。
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
            while epoch.current() == baseline && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            sender.send(epoch.current() != baseline).ok();
        });
        let result = fence.retire_open_checked(&target.scope_id, target.revision, || true);
        let completed_inside = receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("探针必须触发生产者");
        assert!(
            !completed_inside,
            "生产者的撤票不得在退休的最终临界区内完成"
        );
        assert!(result.is_err(), "有晚到的生产者时退休不得删除 scope");
        assert!(!queued.is_current(), "旧 check 必须失效");
        // 晚到的限制必须落在仍存在的 scope 上：内存与磁盘都是暂停。
        let current = fence
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == target.scope_id)
            .expect("记录必须保留");
        assert_eq!(current.state, AutomationScopeState::Paused);
        let reopened = AutomaticContinuationFence::load(&path, "e2");
        let restored = reopened
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == target.scope_id)
            .expect("记录必须耐久保留");
        assert_eq!(restored.state, AutomationScopeState::Paused);
        // settle 之后限制仍在。
        fence.settle_rejected_candidates().ok();
        assert!(
            fence.check_for_target("pane", "1:123", "writer").is_err(),
            "晚到的限制必须在 settle 之后仍然保留"
        );
    }
    /// 生产者在最终复核之后、发布之前到达：撤票不得只完成一半。
    #[test]
    fn a_producer_racing_the_final_review_cannot_revoke_between_review_and_publish() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = Arc::new(AutomaticContinuationFence::load(&path, "e1"));
        let target = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let queued = fence.check(&target.scope_id).unwrap();
        let producer_fence = fence.clone();
        let scope_id = target.scope_id.clone();
        let epoch = fence.store.as_ref().unwrap().epoch.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        // 探针：final_review 已通过、发布之前启动真实生产者。
        fence.set_probe(move |phase, _mem| {
            if phase != RetirementProbe::AfterFinalReview {
                return;
            }
            let producer = producer_fence.clone();
            let scope_id = scope_id.clone();
            let epoch = epoch.clone();
            let baseline = epoch.current();
            std::thread::spawn(move || {
                producer
                    .begin_pause(&scope_id, FenceReason::NativeInterrupt)
                    .ok();
            });
            // 有界等待生产者的撤票（共享代际推进）：修复前它会在临界区内完成，
            // 即「只完成撤票、还没写 mailbox」的交错。
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
            while epoch.current() == baseline && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            sender.send(epoch.current() != baseline).ok();
        });
        let result = fence.retire_open_checked(&target.scope_id, target.revision, || true);
        let completed_inside = receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("探针必须触发生产者");
        assert!(
            !completed_inside,
            "复核之后的生产者不得只完成撤票：必须整体排在发布之后"
        );
        assert!(result.is_err(), "有晚到的生产者时退休不得删除 scope");
        assert!(!queued.is_current(), "旧 check 必须失效");
        // 晚到的限制必须落在仍存在的 scope 上：内存与磁盘都是暂停。
        let current = fence
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == target.scope_id)
            .expect("记录必须保留");
        assert_eq!(current.state, AutomationScopeState::Paused);
        let reopened = AutomaticContinuationFence::load(&path, "e2");
        let restored = reopened
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == target.scope_id)
            .expect("记录必须耐久保留");
        assert_eq!(restored.state, AutomationScopeState::Paused);
        // settle 之后限制仍在。
        fence.settle_rejected_candidates().ok();
        assert!(
            fence.check_for_target("pane", "1:123", "writer").is_err(),
            "晚到的限制必须在 settle 之后仍然保留"
        );
    }
    /// 三轮写后变化确实耗尽循环，并耐久保留暂停记录。
    #[test]
    fn retirement_loop_exhaustion_restores_the_retired_scope_durably() {
        use std::sync::atomic::AtomicUsize;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = AutomaticContinuationFence::load(&path, "e1");
        let target = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let helper = fence
            .register(identity(2), InitialScopeState::Open)
            .unwrap();
        let queued = fence.check(&target.scope_id).unwrap();
        let helper_id = helper.scope_id.clone();
        let target_key = target.identity.target();
        // 确定性探针：每次写后阶段推进另一个 scope 的内存限制版本，使写后复核必然
        // 发现新变化并重试；第三轮之后才在恢复写回前注入目标中断。
        let after_write = Arc::new(AtomicUsize::new(0));
        let before_restore = Arc::new(AtomicUsize::new(0));
        let writes = after_write.clone();
        let restores = before_restore.clone();
        fence.set_probe(move |phase, mem| {
            match phase {
                RetirementProbe::AfterDeleteWrite => {
                    writes.fetch_add(1, Ordering::SeqCst);
                    if let Some(local) = mem.scopes.get_mut(&helper_id) {
                        local.state = AutomationScopeState::Paused;
                        local.revision = local.revision.saturating_add(1);
                    }
                }
                RetirementProbe::BeforeRestore => {
                    restores.fetch_add(1, Ordering::SeqCst);
                    // 迟到中断只在耗尽后的恢复写回前注入。
                    mem.interrupts.insert(target_key.clone());
                }
                _ => {}
            }
        });
        let result = fence.retire_open_checked(&target.scope_id, target.revision, || true);
        assert!(result.is_err(), "循环耗尽不得返回成功");
        assert_eq!(
            after_write.load(Ordering::SeqCst),
            3,
            "必须确实发生三次写后变化并耗尽三轮"
        );
        assert_eq!(
            before_restore.load(Ordering::SeqCst),
            1,
            "耗尽后必须恰好恢复一次"
        );
        assert!(!queued.is_current());
        // 磁盘：目标必须以暂停记录保留，而不是消失。
        let reopened = AutomaticContinuationFence::load(&path, "e2");
        let restored = reopened
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == target.scope_id)
            .expect("循环耗尽后必须把限制性记录写回磁盘");
        assert_eq!(restored.state, AutomationScopeState::Paused);
        assert!(reopened.check(&target.scope_id).is_err());
        // 内存：目标继续被拒绝，且必须收敛为暂停而不是需要核对。
        let current = fence
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == target.scope_id)
            .expect("循环耗尽后内存必须保留限制性记录");
        assert_eq!(current.state, AutomationScopeState::Paused);
        assert!(fence.check(&target.scope_id).is_err());
    }
    /// 恢复写回时合并失败，不得用未完整合并的文档回滚另一个 scope 的新限制。
    #[test]
    fn a_failed_merge_does_not_roll_back_another_scope_restriction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = Arc::new(AutomaticContinuationFence::load(&path, "e1"));
        let target = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let other = fence
            .register(identity(2), InitialScopeState::Open)
            .unwrap();
        let other_id = other.scope_id.clone();
        let probe_fence = fence.clone();
        // 探针：恢复写回前给另一个 scope 制造只在内存里的新限制，并让合并失败。
        fence.set_probe(move |phase, mem| {
            if phase == RetirementProbe::BeforeRestore {
                if let Some(local) = mem.scopes.get_mut(&other_id) {
                    local.state = AutomationScopeState::Paused;
                    local.revision = local.revision.saturating_add(1);
                }
                probe_fence.deferred_overflow.store(true, Ordering::SeqCst);
            }
        });
        // validate=false 让退休进入恢复路径。
        let result = fence.retire_open_checked(&target.scope_id, target.revision, || false);
        assert!(result.is_err());
        // 合并失败不得用未完整合并的文档回滚另一个 scope 的内存限制。
        let current = fence
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == other.scope_id)
            .expect("另一个 scope 的记录必须仍在");
        assert_eq!(
            current.state,
            AutomationScopeState::Paused,
            "合并失败不得回滚另一个 scope 的新限制"
        );
    }
    /// 只在 unix 上验证写盘失败注入：权限语义与其它平台不同。
    #[cfg(unix)]
    #[test]
    fn a_later_write_failure_after_the_deletion_restores_the_record_durably() {
        use std::sync::atomic::AtomicUsize;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = AutomaticContinuationFence::load(&path, "e1");
        let target = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let helper = fence
            .register(identity(2), InitialScopeState::Open)
            .unwrap();
        let queued = fence.check(&target.scope_id).unwrap();
        let helper_id = helper.scope_id.clone();
        let parent = path.parent().unwrap().to_path_buf();
        let probe_parent = parent.clone();
        let after_write = Arc::new(AtomicUsize::new(0));
        let before_restore = Arc::new(AtomicUsize::new(0));
        let writes = after_write.clone();
        let restores = before_restore.clone();
        // 探针：每次写后阶段推进内存限制版本以强制重试；第二轮之后把控制目录改成
        // 只读，下一轮 store.write 的临时文件创建必然失败；恢复写回前再改回可写。
        fence.set_probe(move |phase, mem| match phase {
            RetirementProbe::AfterDeleteWrite => {
                writes.fetch_add(1, Ordering::SeqCst);
                if let Some(local) = mem.scopes.get_mut(&helper_id) {
                    local.state = AutomationScopeState::Paused;
                    local.revision = local.revision.saturating_add(1);
                }
                if writes.load(Ordering::SeqCst) == 2 {
                    restrict_control_dir(&probe_parent, 0o500);
                }
            }
            RetirementProbe::BeforeRestore => {
                restores.fetch_add(1, Ordering::SeqCst);
                restrict_control_dir(&probe_parent, 0o700);
            }
            _ => {}
        });
        let result = fence.retire_open_checked(&target.scope_id, target.revision, || true);
        restrict_control_dir(&parent, 0o700);
        assert!(result.is_err());
        assert_eq!(
            after_write.load(Ordering::SeqCst),
            2,
            "必须确实进入两次写后阶段"
        );
        assert_eq!(
            before_restore.load(Ordering::SeqCst),
            1,
            "统一收口必须恰好恢复一次"
        );
        assert!(!queued.is_current(), "写失败也必须撤销旧票");
        // 统一收口必须把限制性记录写回磁盘，而不是只收紧内存。
        let reopened = AutomaticContinuationFence::load(&path, "e2");
        let restored = reopened
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == target.scope_id)
            .expect("删除写之后的写失败必须走统一收口并写回限制性记录");
        assert_ne!(restored.state, AutomationScopeState::Open);
        assert!(reopened.check(&target.scope_id).is_err());
        assert!(fence.check(&target.scope_id).is_err());
    }
    #[test]
    fn restore_write_reconciles_a_pause_before_replacing_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = Arc::new(AutomaticContinuationFence::load(&path, "e1"));
        let target = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let other = fence
            .register(identity(2), InitialScopeState::Open)
            .unwrap();
        let producer = fence.clone();
        let other_id = other.scope_id.clone();
        let fired = Arc::new(AtomicBool::new(false));
        let probe_fired = fired.clone();
        fence.set_external_probe(move |phase| {
            if phase == RetirementProbe::AfterRestoreWrite
                && !probe_fired.swap(true, Ordering::SeqCst)
            {
                assert_eq!(
                    producer.begin_pause(&other_id, FenceReason::NativeInterrupt),
                    Err(FenceError::Busy),
                    "恢复写盘期间仍发布暂停，但不伪报已完成耐久确认"
                );
            }
        });

        assert!(fence
            .retire_open_checked(&target.scope_id, target.revision, || false)
            .is_err());
        fence.settle_rejected_candidates().unwrap();
        let current = fence
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == other.scope_id)
            .unwrap();
        assert_eq!(current.state, AutomationScopeState::Paused);
        assert!(fence.check(&other.scope_id).is_err());

        let reopened = AutomaticContinuationFence::load(&path, "e1");
        let persisted = reopened
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == other.scope_id)
            .unwrap();
        assert_eq!(persisted.state, AutomationScopeState::Paused);
        assert!(reopened.check(&other.scope_id).is_err());
    }

    #[test]
    fn crash_after_retirement_delete_recovers_the_durable_intent_as_restricted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = AutomaticContinuationFence::load(&path, "e1");
        let target = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = fence.retire_open_checked(&target.scope_id, target.revision, || {
                assert_eq!(
                    fence.begin_interruption_for_target("pane", "1:123", "writer"),
                    Err(FenceError::Busy)
                );
                panic!("模拟最终复核前崩溃");
            });
        }));
        assert!(result.is_err());
        let interrupted = fence.store.as_ref().unwrap().read().unwrap().unwrap();
        assert!(interrupted
            .scopes
            .iter()
            .all(|scope| scope.scope_id != target.scope_id));
        assert!(interrupted
            .retiring
            .iter()
            .any(|scope| scope.scope_id == target.scope_id));

        let reopened = AutomaticContinuationFence::load(&path, "e1");
        let restored = reopened
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == target.scope_id)
            .expect("未完成退休必须在启动时恢复");
        assert_eq!(restored.state, AutomationScopeState::NeedsReconcile);
        assert!(reopened.check(&target.scope_id).is_err());
        assert!(reopened
            .check_for_target("pane", "1:123", "writer")
            .is_err());
        let persisted = reopened.store.as_ref().unwrap().read().unwrap().unwrap();
        assert!(persisted.retiring.is_empty());
    }

    #[test]
    fn commit_never_acknowledges_an_interrupt_without_a_recoverable_scope() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = Arc::new(AutomaticContinuationFence::load(&path, "e1"));
        let target = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let sibling = AutomaticContinuationFence::load(&path, "e1");
        let producer = fence.clone();
        let scope_id = target.scope_id.clone();
        let interrupt_results = Arc::new(Mutex::new(None));
        let observed_interrupts = interrupt_results.clone();
        let fired = Arc::new(AtomicBool::new(false));
        let probe_fired = fired.clone();
        fence.set_external_probe(move |phase| {
            if phase == RetirementProbe::AfterCommitWrite
                && !probe_fired.swap(true, Ordering::SeqCst)
            {
                *observed_interrupts.lock() = Some(vec![
                    producer.begin_pause(&scope_id, FenceReason::NativeInterrupt),
                    sibling.begin_pause(&scope_id, FenceReason::NativeInterrupt),
                    producer.begin_interruption_for_target("pane", "1:123", "writer"),
                    sibling.begin_interruption_for_target("pane", "1:123", "writer"),
                ]);
                panic!("模拟退休提交后的进程崩溃");
            }
        });

        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = fence.retire_open_checked(&target.scope_id, target.revision, || true);
        }));
        assert!(crashed.is_err());
        assert!(fired.load(Ordering::SeqCst), "必须到达退休提交写盘之后");
        assert_eq!(
            *interrupt_results.lock(),
            Some(vec![
                Err(FenceError::Unregistered),
                Err(FenceError::Busy),
                Err(FenceError::Busy),
                Err(FenceError::Busy),
            ]),
            "本 handle 与 sibling 的两类中断入口都不得确认无恢复记录的暂停"
        );
        let reopened = AutomaticContinuationFence::load(&path, "e1");
        assert!(reopened.snapshots().is_empty());
    }

    #[test]
    fn an_existing_handle_settles_unfinished_retirement_as_restricted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let fence = AutomaticContinuationFence::load(&path, "e1");
        let target = fence
            .register(identity(1), InitialScopeState::Open)
            .unwrap();
        let sibling = AutomaticContinuationFence::load(&path, "e1");
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = fence.retire_open_checked(&target.scope_id, target.revision, || {
                panic!("模拟退休最终复核前崩溃");
            });
        }));
        assert!(crashed.is_err());
        assert!(fence
            .store
            .as_ref()
            .unwrap()
            .read()
            .unwrap()
            .unwrap()
            .retiring
            .iter()
            .any(|scope| scope.scope_id == target.scope_id));

        sibling.settle_rejected_candidates().unwrap();

        let restored = sibling
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == target.scope_id)
            .expect("已打开 handle 也必须恢复未完成退休意图");
        assert_eq!(restored.state, AutomationScopeState::NeedsReconcile);
        assert!(sibling.check(&target.scope_id).is_err());
        assert!(sibling.check_for_target("pane", "1:123", "writer").is_err());
        let persisted = sibling.store.as_ref().unwrap().read().unwrap().unwrap();
        assert!(persisted.retiring.is_empty());
        assert_eq!(
            persisted
                .scopes
                .iter()
                .find(|scope| scope.scope_id == target.scope_id)
                .map(|scope| scope.state),
            Some(AutomationScopeState::NeedsReconcile)
        );
    }

    /// L289: 残留或较旧的 deferred `Paused(ObservationUnknown)` 在 user `resume`
    /// 之后不得阻断 resume 或把已 Open 的 scope 重新暂停；更晚的 pause 以及
    /// `NativeInterrupt` / `NeedsReconcile` 优先级必须完整保留。
    #[test]
    fn resume_clears_stale_deferred_observation_unknown_without_weakening_interrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scopes.json");
        let f = AutomaticContinuationFence::load(&path, "e1");
        let s = f.register(identity(1), InitialScopeState::Open).unwrap();
        let paused = f
            .pause(&s.scope_id, FenceReason::ObservationUnknown)
            .unwrap();

        // 1) resume 前存在残留的 deferred ObservationUnknown：resume 仍按原 revision 成功，
        // 后续 settle 也不得把已 Open 的 scope 重新暂停。
        {
            let _held = f.memory.lock();
            assert_eq!(
                f.begin_pause(&s.scope_id, FenceReason::ObservationUnknown),
                Err(FenceError::Busy)
            );
        }
        let resumed = f.resume(&s.scope_id, paused.revision).unwrap();
        assert_eq!(resumed.state, AutomationScopeState::Open);
        f.settle_rejected_candidates().unwrap();
        assert!(f.check(&s.scope_id).unwrap().is_current());

        // 2) resume 提交前夕仍残留在 deferred_pauses 中的旧 epoch ObservationUnknown：
        // drain 时按 resume epoch 判旧，不得重暂停 Open scope。
        let stale_epoch = f.store.as_ref().unwrap().epoch.current();
        f.deferred_pauses.lock().insert(
            s.scope_id.clone(),
            (FenceReason::ObservationUnknown, [stale_epoch].into()),
        );
        f.settle_rejected_candidates().unwrap();
        assert!(f.check(&s.scope_id).unwrap().is_current());

        // 3) 反向：resume 之后新发生的 deferred ObservationUnknown（epoch > resume_epoch）
        // 必须正常暂停 Open scope。
        {
            let _held = f.memory.lock();
            assert_eq!(
                f.begin_pause(&s.scope_id, FenceReason::ObservationUnknown),
                Err(FenceError::Busy)
            );
        }
        f.settle_rejected_candidates().unwrap();
        assert!(matches!(f.check(&s.scope_id), Err(FenceError::Paused)));

        // 4) NativeInterrupt 优先级不得被削弱：即使先有 deferred ObservationUnknown，
        // 随后到达的 NativeInterrupt 仍升级原因并阻止 stale 跳过或被旧 revision resume 绕过。
        let paused2 = f
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == s.scope_id)
            .unwrap();
        let resumed2 = f.resume(&s.scope_id, paused2.revision).unwrap();
        assert_eq!(resumed2.state, AutomationScopeState::Open);
        {
            let _held = f.memory.lock();
            assert_eq!(
                f.begin_pause(&s.scope_id, FenceReason::ObservationUnknown),
                Err(FenceError::Busy)
            );
            assert_eq!(
                f.begin_pause(&s.scope_id, FenceReason::NativeInterrupt),
                Err(FenceError::Busy)
            );
        }
        assert!(matches!(
            f.resume(&s.scope_id, resumed2.revision),
            Err(FenceError::RevisionConflict)
        ));
        f.settle_rejected_candidates().unwrap();
        let interrupted = f
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == s.scope_id)
            .unwrap();
        assert_eq!(interrupted.state, AutomationScopeState::Paused);
        assert_eq!(interrupted.reason, FenceReason::NativeInterrupt);
        assert!(matches!(f.check(&s.scope_id), Err(FenceError::Paused)));

        // 5) NeedsReconcile 优先级不得被削弱：有 deferred ObservationUnknown 时
        // require_reconcile 仍保持 NeedsReconcile，只有明确 user resume 才能恢复 Open。
        let reconciled = f
            .require_reconcile(&s.scope_id, FenceReason::ObservationUnknown)
            .unwrap();
        // NativeInterrupt 暂停优先于 NeedsReconcile（现有不变量继续成立）。
        assert_eq!(reconciled.state, AutomationScopeState::Paused);
        assert_eq!(reconciled.reason, FenceReason::NativeInterrupt);
        let reopened = f.resume(&s.scope_id, reconciled.revision).unwrap();
        let needs_reconcile = f
            .require_reconcile(&s.scope_id, FenceReason::ObservationUnknown)
            .unwrap();
        assert_eq!(needs_reconcile.state, AutomationScopeState::NeedsReconcile);
        {
            let _held = f.memory.lock();
            assert_eq!(
                f.begin_pause(&s.scope_id, FenceReason::ObservationUnknown),
                Err(FenceError::Busy)
            );
        }
        f.settle_rejected_candidates().unwrap();
        assert!(matches!(
            f.check(&s.scope_id),
            Err(FenceError::NeedsReconcile)
        ));
        let final_open = f.resume(&s.scope_id, needs_reconcile.revision).unwrap();
        assert_eq!(final_open.state, AutomationScopeState::Open);
        assert!(reopened.revision < final_open.revision);
        // 6) 同 collector_epoch 重载保持 Open；旧 epoch 的 deferred NativeInterrupt
        // 仍不得被 resume epoch 跳过，必须在 drain 后暂停。
        let reloaded_same = AutomaticContinuationFence::load(&path, "e1");
        assert!(reloaded_same.check(&s.scope_id).unwrap().is_current());
        drop(reloaded_same);
        f.deferred_pauses.lock().insert(
            s.scope_id.clone(),
            (FenceReason::NativeInterrupt, [stale_epoch].into()),
        );
        f.settle_rejected_candidates().unwrap();
        let after_interrupt = f
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == s.scope_id)
            .unwrap();
        assert_eq!(after_interrupt.state, AutomationScopeState::Paused);
        assert_eq!(after_interrupt.reason, FenceReason::NativeInterrupt);
        assert!(matches!(f.check(&s.scope_id), Err(FenceError::Paused)));
        let reloaded = AutomaticContinuationFence::load(&path, "e2");
        assert!(matches!(
            reloaded.check(&s.scope_id),
            Err(FenceError::Paused)
        ));
    }

    /// 只用于 unix 测试：临时改变控制目录权限，制造确定性的写盘失败。
    #[cfg(unix)]
    fn restrict_control_dir(parent: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(mode));
    }
}
