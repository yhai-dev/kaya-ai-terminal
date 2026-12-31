//! 原生生命周期 Collector：只有只读投影与限制性 fence，没有 PTY 写入入口。
use crate::agent_observation_commands::feed::{
    AgentObservationFeed, FeedSourceUpdate, ObservationEdge, ObservationEdgeKind,
};
use kaya_core::agents::{
    catalog,
    observation::{
        self, can_recover,
        identity::{capture_binding, BindingValidity, ObservationBinding},
        transport::{self, native},
        AgentObservationRegistry, AutomaticContinuationFence, BindingCompatibility,
        BindingCompatibilityEvidence, ExecutableStamp, FenceError, FenceReason, InitialScopeState,
        NativeObservation, ObservationError, ObservationEvent, ObservationEventKind, ScopeIdentity,
        ScopeSnapshot,
    },
    observation_install::{
        load_enabled_consent, read_installation_evidence, EvidenceBudget, EvidenceRead,
        InstallationEvidence, IntegrityCache, ObservationConsent, EVIDENCE_BUDGET_BYTES,
    },
    state_projection::AgentStateProjection,
    state_registry::AgentStateRegistry,
};
use kaya_core::pty::{pane_writer::PaneWriteDomain, writer_store::TerminalWriterStore};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const QUEUE_LIMIT: usize = 1024;
const PER_INSTANCE_LIMIT: usize = 128;
const CONNECTION_LIMIT: usize = 32;
const INTERRUPT_BUSY_RETRY_LIMIT: usize = 4;
const INTERRUPT_BUSY_RETRY_DELAY: Duration = Duration::from_millis(10);
/// 退休前等待原写域的有界上限（整轮共享）；超时即保留记录，不阻塞禁用。
const RETIRE_DOMAIN_BUDGET: Duration = Duration::from_secs(1);
/// 活跃原绑定的低频安装扫描；普通 2 秒读屏轮询永不进入版本探测。
const INSTALLATION_SCAN_INTERVAL_MS: u64 = 30_000;
/// 真实冲突遇到 fence 暂忙（内存 / 事务 / 控制锁）后持久 `needs_reconcile`
/// 的有界重试次数。重试挂在既有 worker 上（空闲 100ms tick 与每个 worker
/// 候选之前各 drain 一次），不是紧密循环；耗尽只保留内存 Conflict +
/// degraded 与零正文计数，不伪造已落盘。
const RECONCILE_RETRY_LIMIT: u32 = 8;
/// 重试退避基数：第 n 次失败后等待 `base << n`（封顶 2s），总跨度约 5s。
/// 同一个持续 Busy 不得在毫秒级烧完预算；Busy 窗口结束后仍由同一 worker
/// 落盘。退避以单调时钟判定，不 sleep、不占线程。
const RECONCILE_RETRY_BACKOFF: Duration = Duration::from_millis(25);

fn reconcile_backoff(attempts: u32) -> Duration {
    RECONCILE_RETRY_BACKOFF
        .saturating_mul(1u32 << attempts.min(7))
        .min(Duration::from_secs(2))
}

#[derive(Clone, Serialize)]
pub(crate) struct ObservationInstanceSnapshot {
    pub tab_id: String,
    pub agent_id: String,
    pub generation: String,
    pub native_observation: NativeObservation,
    pub automation_scope: Option<ScopeSnapshot>,
    /// 每绑定内存兼容性；IPC 只输出枚举与十进制 epoch，不带 Instant / 原生 ID。
    pub compatibility: BindingCompatibility,
    pub compatibility_epoch: u64,
    /// 固定闭集原因；只用于需要人工 repair 的可见诊断，不含安装 ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility_reason: Option<&'static str>,
    /// 绑定时 consent 记录的安装版本；来自内存同意，不读清单、不跑版本探测。
    pub installed_version: String,
    #[serde(skip)]
    pub writer_registration: String,
    #[serde(skip)]
    pub native_anchor: Option<NativeObservationAnchor>,
    /// 当前安装与 consent 仍匹配；仅供 feed 决定是否融合原生观察。
    #[serde(skip)]
    pub consent_current: bool,
}

/// 同一次 Collector 绑定的代次。只在 Rust 内用于复核监督关系归属。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NativeObservationAnchor {
    pub collector_epoch: String,
    pub binding_epoch: String,
    pub consent_revision: u64,
    pub collection_epoch: u64,
    pub compatibility_epoch: u64,
}

/// 统一状态投影 IPC 条目（Task 4）：watcher 全量屏幕实例左连接原生绑定。
///
/// 与旧 [`ObservationInstanceSnapshot`] 分开，是为了不把 screen-only 实例塞进
/// `NativeObservation`：`native_observation` 缺省即没有 Hook 证据，绝不伪造
/// `NativeHook` 来源。`compatibility` 同样缺省表示没有该绑定证据，不猜 Stable。
#[derive(Clone)]
pub(crate) struct StateProjectionInstanceSnapshot {
    pub tab_id: String,
    pub agent_id: String,
    /// 已完成身份对账时为原实例代号；未对账 / 未知为空字符串。
    pub generation: String,
    pub native_observation: Option<NativeObservation>,
    pub automation_scope: Option<ScopeSnapshot>,
    pub compatibility: Option<BindingCompatibility>,
    pub compatibility_epoch: Option<u64>,
    pub compatibility_reason: Option<&'static str>,
    pub installed_version: Option<String>,
    pub state_projection: AgentStateProjection,
    pub native_anchor: Option<NativeObservationAnchor>,
}

#[derive(Clone)]
struct BoundInstance {
    binding: ObservationBinding,
    target_id: String,
    installation_id: String,
    /// 绑定时 consent 记录的安装版本；每绑定只捕获一次，供 IPC 诊断展示。
    installed_version: String,
    consent_revision: u64,
    scope_id: String,
    collecting: bool,
    recovery_view: NativeObservation,
    evidence: BindingCompatibilityEvidence,
    config: InstallationEvidence,
    compatibility_reason: Option<&'static str>,
}
struct ProjectionState {
    registry: AgentObservationRegistry,
    bindings: HashMap<String, BoundInstance>,
    degraded: HashSet<String>,
    collection_epochs: HashMap<String, u64>,
    feed: Option<Arc<AgentObservationFeed>>,
}
impl ProjectionState {
    fn collection_epoch(&self, agent_id: &str) -> Option<u64> {
        let epoch = self.collection_epochs.get(agent_id).copied().unwrap_or(0);
        (epoch != u64::MAX).then_some(epoch)
    }
}

/// 在原 Collector 锁内登记源写入与边沿。发布端采样时不持 feed 锁读 Collector。
struct ProjectionUpdate<'a> {
    projection: parking_lot::MutexGuard<'a, ProjectionState>,
    source: Option<FeedSourceUpdate>,
    edges: Vec<ObservationEdge>,
}

impl std::ops::Deref for ProjectionUpdate<'_> {
    type Target = ProjectionState;
    fn deref(&self) -> &Self::Target {
        &self.projection
    }
}

impl std::ops::DerefMut for ProjectionUpdate<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.projection
    }
}

impl Drop for ProjectionUpdate<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            if let Some(source) = self.source.take() {
                source.finish(std::mem::take(&mut self.edges));
            }
        }
    }
}

fn native_feed_edge(
    candidate: &Candidate,
    bound: &BoundInstance,
    collector_epoch: &str,
    applied: ObservationEventKind,
) -> Option<ObservationEdge> {
    let kind = match applied {
        ObservationEventKind::TurnStarted | ObservationEventKind::ActivityRunning => {
            ObservationEdgeKind::Busy
        }
        ObservationEventKind::PermissionRequested | ObservationEventKind::InputRequested => {
            ObservationEdgeKind::Waiting
        }
        ObservationEventKind::ActivityIdle => ObservationEdgeKind::Idle,
        ObservationEventKind::TurnInterrupted => ObservationEdgeKind::Interrupted,
        ObservationEventKind::TurnFailed => ObservationEdgeKind::Failed,
        ObservationEventKind::ActivityRetrying => ObservationEdgeKind::Retrying,
        ObservationEventKind::TurnEnded | ObservationEventKind::StopCandidate => {
            ObservationEdgeKind::CompletionCandidate
        }
        _ => return None,
    };
    let instance = &candidate.binding.instance;
    Some(ObservationEdge {
        pane_id: instance.pane_id.clone(),
        agent_id: instance.agent_id.clone(),
        generation: instance.generation.clone(),
        writer_registration: bound.binding.writer_registration.clone(),
        native: Some(NativeObservationAnchor {
            collector_epoch: collector_epoch.to_owned(),
            binding_epoch: bound.binding.binding_epoch.clone(),
            consent_revision: bound.consent_revision,
            collection_epoch: candidate.collection_epoch,
            compatibility_epoch: bound.evidence.compatibility_epoch,
        }),
        kind,
    })
}
#[derive(Clone)]
struct Candidate {
    binding: ObservationBinding,
    message: transport::WireMessage,
    event: ObservationEvent,
    pending_key: String,
    collection_epoch: u64,
    /// 握手时该绑定看到的 compatibility epoch；迟到的旧 epoch 事件不得恢复。
    compatibility_epoch: u64,
    /// receive 阶段的分流结果；契约问题不会生成候选。
    validity: CandidateValidity,
}

/// 结构可读事件的接收分流：契约维度问题直接 unbound，字段问题只降级能力。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateValidity {
    Valid,
    /// 契约相符但字段非法；只有已绑定实例才留下能力证据。
    Field(ObservationError),
}

/// receive 的固定分流；`None` 表示契约 / 协议维度不一致，按 unbound 处理。
fn candidate_validity(agent_id: &str, event: &ObservationEvent) -> Option<CandidateValidity> {
    match observation::adapters::classify_event(agent_id, event) {
        Ok(()) => Some(CandidateValidity::Valid),
        Err(observation::adapters::EventRejection::Field(error)) => {
            Some(CandidateValidity::Field(error))
        }
        Err(observation::adapters::EventRejection::Contract) => None,
    }
}

/// 首个 observe 失败时丢弃本次新建的 registry 条目，避免无 BoundInstance 的
/// 孤立条目长期占用活跃容量；已接受历史与真实 StaleBinding 冲突不受影响。
fn discard_failed_registration(
    projection: &mut ProjectionState,
    key: &str,
    created: bool,
    error: ObservationError,
) -> bool {
    if created && error != ObservationError::StaleBinding {
        projection.registry.discard_binding(key);
        return true;
    }
    false
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateOutcome {
    Published,
    Busy,
    Rejected,
    /// 采集 / compatibility epoch 已推进：只拒绝旧事件，不算通道降级。
    Stale,
    /// 单能力字段非法：只记局部拒绝，不计 unbound、不降级整个绑定。
    ScopedRejected,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum CandidateEpoch {
    Current,
    Stale,
    Busy,
}
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum CandidateProbe {
    AfterRegistration,
    PauseBusy,
    ProjectionBusy,
    BeforeFailureFinalization,
    /// 精确命中固定拒绝分支；与事件解析失败共用计数，必须单独观测。
    RejectionObserved,
    /// 即将运行一次有界 `--version` 探测；用于证明未变化时不探测。
    VersionProbe,
    /// 证据刷新之后、最终 epoch 复核与 registry observe 之前。
    BeforeRegistryObserve,
    /// 最终 epoch 复核通过之后、取投影锁做 registry observe 之前。
    BeforeRegistryLock,
    /// `escalate_reconcile` 已读过 fence 快照、即将调用一次
    /// `require_reconcile`。仅用于在测试里制造真实的暂忙竞争。
    BeforeEscalateReconcile,
    /// 重试复核已完成原实例当前性采样、尚未做落盘前的第二次复核。
    /// 仅用于在测试里制造「采样期间事实变化」的竞态。
    AfterReconcileSampling,
}
#[cfg(test)]
type CandidateProbeFn = dyn Fn(CandidateProbe) + Send + 'static;

/// 一次待重试的持久 `needs_reconcile`：只含 scope 与已核验的事实（身份 /
/// 代号 / 兼容性 epoch），无正文、无路径、无屏幕内容。
#[derive(Clone, PartialEq, Eq)]
struct ReconcileRetry {
    scope_id: String,
    goal: ReconcileGoal,
    /// 含首次失败在内的已尝试次数（有界，达到
    /// [`RECONCILE_RETRY_LIMIT`] 即放弃并保留 Conflict / degraded）。
    attempts: u32,
    /// 下一次允许尝试的单调时刻（退避窗口）；未到只保留候选，不算尝试。
    not_before: Instant,
}

/// 重试目标：正常路径按精确绑定事实；同 scope 多个收集中的 Conflict 绑定
/// （同实例重复登记）无法归因到某一代时，按 scope + 原身份锚保守持久
/// scope 级 `needs_reconcile` —— 不猜兄弟，也不放弃人工核对入口。
#[derive(Clone, PartialEq, Eq)]
enum ReconcileGoal {
    Exact(ReconcileTarget),
    ScopeConflict(ScopeConflictAnchor),
}

/// scope 级目标的原身份锚：agent / 实例代号必须逐字相同，原 scope 仍由同一
/// 身份的收集中的真实 Conflict 支撑，才允许写持久冲突。
#[derive(Clone, PartialEq, Eq)]
struct ScopeConflictAnchor {
    scope_id: String,
    agent_id: String,
    instance_generation: String,
}

/// 首次冲突时的绑定事实；每次重试按 `pending_key` 精确取原绑定并逐项复核，
/// 迟到旧重试不得作用于新绑定 / 已恢复的冲突 / 同 scope 的兄弟绑定。
#[derive(Clone, PartialEq, Eq)]
struct ReconcileTarget {
    pending_key: String,
    scope_id: String,
    agent_id: String,
    instance_generation: String,
    compatibility_epoch: u64,
}

/// 重试前的目标复核结果（精确绑定与 scope 级目标共用）：`Busy` 不是失效证据。
enum ReconcileVerification {
    StillConflicted,
    Cleared,
    Busy,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BindingCurrentState {
    Current,
    NotCurrent,
    Busy,
}

/// 精确目标的一次性事实快照：锁内取，锁外判当前性，落盘前必须再复核。
struct ExactRetryFacts {
    target: ReconcileTarget,
    state: BindingCompatibility,
    collecting: bool,
    /// 会影响原绑定归属的字段：落盘前必须逐项复核。
    target_id: String,
    installation_id: String,
    consent_revision: u64,
    binding: ObservationBinding,
}

/// scope 内一个绑定的锁内事实快照（身份 / 证据 / 采集态；不做 OS 采样）。
struct ScopeBindingFact {
    key: String,
    target: ReconcileTarget,
    state: BindingCompatibility,
    collecting: bool,
    binding: ObservationBinding,
}

/// display-only 摘要的候选：锁内克隆，锁外判当前性。
struct SnapshotCandidate {
    binding: ObservationBinding,
    target_id: String,
    installation_id: String,
    collecting: bool,
    scope_id: String,
    compatibility: BindingCompatibility,
    compatibility_epoch: u64,
    compatibility_reason: Option<&'static str>,
    installed_version: String,
    native_observation: NativeObservation,
    consent_revision: u64,
    collection_epoch: Option<u64>,
}

#[derive(Clone)]
struct ScanTarget {
    key: String,
    binding_epoch: String,
    consent_revision: u64,
    target_id: String,
    installation_id: String,
    agent_id: String,
    evidence_epoch: u64,
    collection_epoch: u64,
    scope_id: String,
    invocation: Option<observation::identity::ExactVersionInvocation>,
    cli_identity: observation::identity::NativeProcessIdentity,
    cli_exec_path: Option<PathBuf>,
    stamp: Option<Vec<ExecutableStamp>>,
    config: InstallationEvidence,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EvidenceOutcome {
    /// 未变化（或首次基线），事件照常发布。
    Proceed,
    /// 元数据暂时读不到：保持可重试 Checking，仍发布只读事实。
    Transient,
    /// 元数据变化：epoch 已推进，本次旧候选失效。
    Changed,
    /// 真实 adapter / 契约冲突：拒绝事件并要求人工核对。
    Conflict,
}

pub(crate) struct ObservationCollector {
    root: PathBuf,
    #[cfg(all(target_os = "macos", feature = "isolated-test"))]
    endpoint_descriptor: Option<transport::EndpointDescriptor>,
    device_id: String,
    epoch: String,
    boot: String,
    process_started_at: u64,
    writers: TerminalWriterStore,
    watcher: AgentStateRegistry,
    fence: Arc<AutomaticContinuationFence>,
    catalog: parking_lot::RwLock<catalog::Catalog>,
    consents: parking_lot::RwLock<Vec<ObservationConsent>>,
    projection: parking_lot::Mutex<ProjectionState>,
    pending: parking_lot::Mutex<HashMap<String, usize>>,
    recovery_candidates: parking_lot::Mutex<HashMap<String, Candidate>>,
    /// 真实冲突没在第一次 `require_reconcile` 落盘时的有界重试集合
    /// （与 TurnInterrupted 恢复候选共用同一个 worker owner）。只存
    /// scope / 绑定身份与代号，不存正文。
    reconcile_retries: parking_lot::Mutex<HashMap<String, ReconcileRetry>>,
    /// 重试耗尽或容量溢出的次数（零正文诊断计数）。
    reconcile_retry_exhausted: AtomicU64,
    /// 迟到候选在重试时发现目标 / 代号 / 兼容性事实已变的次数
    ///（零正文诊断计数）。
    reconcile_retry_stale: AtomicU64,
    unbound: AtomicU64,
    compatibility_rejected: AtomicU64,
    capability_rejected: AtomicU64,
    available: AtomicBool,
    stopping: AtomicBool,
    active_connections: AtomicUsize,
    versions: parking_lot::Mutex<HashMap<String, (Vec<ExecutableStamp>, Option<String>)>>,
    integrity_cache: IntegrityCache,
    last_scan_ms: AtomicU64,
    #[cfg(test)]
    probe: parking_lot::Mutex<Option<Box<CandidateProbeFn>>>,
    /// 仅测试构建：冻结 / 推进的重试时钟（退避判定用，不涉及墙钟 sleep）。
    #[cfg(test)]
    reconcile_now: parking_lot::Mutex<Option<Instant>>,
    #[cfg(test)]
    evidence_reads: AtomicUsize,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
fn binding_key(
    binding: &ObservationBinding,
    installation_id: &str,
    revision: u64,
    collection_epoch: u64,
) -> String {
    format!(
        "{installation_id}:{revision}:{collection_epoch}:{}:{}:{}",
        binding.writer_registration, binding.cli_identity.pid, binding.cli_identity.started_at
    )
}

struct ProbeOutcome {
    version: Option<String>,
    /// 探测后观察到的新 stamp（仅「探测期间变化」时 Some）。
    stamp: Option<Vec<ExecutableStamp>>,
}
impl ProbeOutcome {
    fn unchanged(version: Option<String>) -> Self {
        Self {
            version,
            stamp: None,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum StampRead {
    Absent,
    Unreadable,
    Stamps(Vec<ExecutableStamp>),
}

/// 只读原 CLI 精确入口的元数据；不执行、不解释版本。
fn observed_slice(stamp: &Option<Vec<ExecutableStamp>>) -> &[ExecutableStamp] {
    stamp.as_deref().unwrap_or(&[])
}

fn read_executable_stamp(
    invocation: Option<&observation::identity::ExactVersionInvocation>,
) -> StampRead {
    let Some(invocation) = invocation else {
        return StampRead::Absent;
    };
    let mut stamps = Vec::new();
    for path in std::iter::once(&invocation.executable).chain(invocation.script.iter()) {
        let Ok(metadata) = std::fs::metadata(path) else {
            return StampRead::Unreadable;
        };
        if !metadata.is_file() {
            return StampRead::Unreadable;
        }
        let Ok(modified) = metadata.modified() else {
            return StampRead::Unreadable;
        };
        stamps.push(ExecutableStamp {
            path: path.clone(),
            len: metadata.len(),
            modified,
        });
    }
    StampRead::Stamps(stamps)
}

enum ScanOutcome {
    Unchanged,
    Changed {
        stamp: Option<Vec<ExecutableStamp>>,
        version: Option<String>,
        config: InstallationEvidence,
    },
    Transient,
    Conflict {
        config: Option<InstallationEvidence>,
    },
}

impl ObservationCollector {
    pub(crate) fn attach_observation_feed(&self, feed: Arc<AgentObservationFeed>) {
        self.projection.lock().feed = Some(feed);
    }

    fn begin_feed_source_update(&self) -> Option<FeedSourceUpdate> {
        let feed = self.projection.lock().feed.clone();
        feed.map(|feed| feed.begin_source_update())
    }

    fn projection_update(&self) -> ProjectionUpdate<'_> {
        let projection = self.projection.lock();
        let source = projection
            .feed
            .as_ref()
            .map(|feed| feed.begin_source_update());
        ProjectionUpdate {
            projection,
            source,
            edges: Vec::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        root: PathBuf,
        device_id: String,
        epoch: String,
        writers: TerminalWriterStore,
        watcher: AgentStateRegistry,
        fence: Arc<AutomaticContinuationFence>,
    ) -> Result<Arc<Self>, String> {
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (root, device_id, epoch, writers, watcher, fence);
            Err("observation_transport_unsupported".into())
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let observation_root = root.join("agent-observation");
            kaya_core::data_root::create_dir_all_0700(&observation_root)
                .map_err(|_| "observation_transport_unavailable")?;
            let mut loaded = None;
            writers.refresh_observation_required_agents(|| {
                let consents = load_enabled_consent(&root).map_err(|_| ())?;
                let agents = consents.iter().map(|c| c.agent_id.clone()).collect();
                loaded = Some(consents);
                Ok(agents)
            });
            let consents = loaded.ok_or("observation_consent_unavailable")?;
            let endpoint = transport::CollectorEndpoint::bind(&observation_root, &epoch)
                .map_err(|_| "observation_transport_unavailable")?;
            #[cfg(all(target_os = "macos", feature = "isolated-test"))]
            let endpoint_descriptor = endpoint.descriptor().clone();
            let boot = native::boot_identity().ok_or("observation_identity_unavailable")?;
            let process_started_at = native::sample_process(std::process::id())
                .ok_or("observation_identity_unavailable")?
                .identity
                .started_at;
            let service = Arc::new(Self {
                root,
                #[cfg(all(target_os = "macos", feature = "isolated-test"))]
                endpoint_descriptor: Some(endpoint_descriptor),
                device_id,
                epoch,
                boot,
                process_started_at,
                writers,
                watcher,
                fence,
                catalog: parking_lot::RwLock::new(catalog::load_catalog()),
                consents: parking_lot::RwLock::new(consents),
                projection: parking_lot::Mutex::new(ProjectionState {
                    registry: AgentObservationRegistry::new(),
                    bindings: HashMap::new(),
                    degraded: HashSet::new(),
                    collection_epochs: HashMap::new(),
                    feed: None,
                }),
                pending: parking_lot::Mutex::new(HashMap::new()),
                recovery_candidates: parking_lot::Mutex::new(HashMap::new()),
                reconcile_retries: parking_lot::Mutex::new(HashMap::new()),
                reconcile_retry_exhausted: AtomicU64::new(0),
                reconcile_retry_stale: AtomicU64::new(0),
                unbound: AtomicU64::new(0),
                compatibility_rejected: AtomicU64::new(0),
                capability_rejected: AtomicU64::new(0),
                available: AtomicBool::new(true),
                stopping: AtomicBool::new(false),
                active_connections: AtomicUsize::new(0),
                versions: parking_lot::Mutex::new(HashMap::new()),
                integrity_cache: IntegrityCache::new(),
                last_scan_ms: AtomicU64::new(0),
                #[cfg(test)]
                probe: parking_lot::Mutex::new(None),
                #[cfg(test)]
                reconcile_now: parking_lot::Mutex::new(None),
                #[cfg(test)]
                evidence_reads: AtomicUsize::new(0),
            });
            let validator = Arc::downgrade(&service);
            service.writers.set_observation_binding_validator(Arc::new(
                move |pane, generation, writer| {
                    validator.upgrade().is_some_and(|collector| {
                        collector.verify_target_binding(pane, generation, writer)
                    })
                },
            ));
            let (sender, receiver) = mpsc::sync_channel(QUEUE_LIMIT);
            let weak = Arc::downgrade(&service);
            std::thread::Builder::new()
                .name("agent-observation-store".into())
                .spawn(move || loop {
                    let candidate = match receiver.recv_timeout(Duration::from_millis(100)) {
                        Ok(v) => v,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let Some(service) = weak.upgrade() else {
                                break;
                            };
                            if service.stopping.load(Ordering::SeqCst) {
                                break;
                            }
                            service.retry_recovery_candidates();
                            service.retry_reconcile_candidates();
                            let _ = service.fence.settle_rejected_candidates();
                            service.scan_installations_if_due(now_ms());
                            continue;
                        }
                        Err(_) => break,
                    };
                    let Some(service) = weak.upgrade() else {
                        break;
                    };
                    service.process_worker_candidate(candidate);
                })
                .map_err(|_| "observation_transport_unavailable")?;
            let weak = Arc::downgrade(&service);
            std::thread::Builder::new()
                .name("agent-observation-ipc".into())
                .spawn(move || loop {
                    let Some(service) = weak.upgrade() else {
                        break;
                    };
                    if service.stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    let incoming =
                        match endpoint.accept_until(Instant::now() + Duration::from_millis(100)) {
                            Ok(v) => v,
                            Err(transport::TransportError::Timeout) => continue,
                            Err(_) => {
                                service.unbound.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                        };
                    if service.active_connections.fetch_add(1, Ordering::SeqCst) >= CONNECTION_LIMIT
                    {
                        service.active_connections.fetch_sub(1, Ordering::SeqCst);
                        service.unbound.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let sender = sender.clone();
                    std::thread::spawn(move || {
                        service.receive(incoming, sender);
                        service.active_connections.fetch_sub(1, Ordering::SeqCst);
                    });
                })
                .map_err(|_| "observation_transport_unavailable")?;
            Ok(service)
        }
    }

    #[cfg(unix)]
    fn receive(&self, mut incoming: transport::Incoming, sender: mpsc::SyncSender<Candidate>) {
        let deadline = Instant::now() + Duration::from_millis(90);
        // Some(true) = 已入队；Some(false) = 结构合法的固定拒绝（只计数，不建 binding/scope）。
        let result = (|| {
            let message = incoming.receive(&self.epoch).ok()?;
            let collection_epoch = self
                .projection
                .try_lock()?
                .collection_epoch(&message.agent_id)?;
            if self.stopping.load(Ordering::SeqCst) || !self.consent_current(&message) {
                return None;
            }
            let executable = native::executable_path(incoming.peer.identity)?
                .canonicalize()
                .ok()?;
            let expected_helper = self
                .consents
                .read()
                .iter()
                .find(|c| {
                    c.installation_id == message.installation_id
                        && c.revision == message.consent_revision
                })?
                .helper_path
                .canonicalize()
                .ok()?;
            if executable != expected_helper {
                return None;
            }
            // 固定拒绝：只增加既有固定计数，不运行 payload，也不创建 binding / scope。
            if message.rejection.is_some() {
                #[cfg(test)]
                self.probe(CandidateProbe::RejectionObserved);
                return Some(false);
            }
            let event: ObservationEvent = serde_json::from_value(message.event.clone()?).ok()?;
            // 契约 / 协议维度不一致仍是未绑定；结构可读但字段非法的事件先完成
            // 原 CLI / writer / consent 绑定，再由 worker 只降级对应能力。
            // 无法反序列化的载荷同样按未绑定计。
            let validity = candidate_validity(&message.agent_id, &event)?;
            let catalog = self.catalog.try_read()?;
            let binding = capture_binding(
                incoming.peer.identity,
                &message.agent_id,
                &self.device_id,
                &self.writers,
                &self.watcher,
                &catalog,
                deadline,
            )?;
            self.enqueue_candidate(binding, message, event, validity, collection_epoch, &sender)?;
            Some(true)
        })();
        match result {
            Some(true) => {
                let _ = incoming.ack(true);
            }
            _ => {
                self.unbound.fetch_add(1, Ordering::Relaxed);
                let _ = incoming.ack(false);
            }
        }
    }

    fn enqueue_candidate(
        &self,
        binding: ObservationBinding,
        message: transport::WireMessage,
        event: ObservationEvent,
        validity: CandidateValidity,
        collection_epoch: u64,
        sender: &mpsc::SyncSender<Candidate>,
    ) -> Option<()> {
        let pending_key = binding_key(
            &binding,
            &message.installation_id,
            message.consent_revision,
            collection_epoch,
        );
        let target_id = self
            .consents
            .try_read()?
            .iter()
            .find(|c| {
                c.is_v2()
                    && c.installation_id == message.installation_id
                    && c.revision == message.consent_revision
                    && c.agent_id == message.agent_id
                    && c.adapter_schema == message.adapter_schema
                    && c.contract_revision == message.contract_revision
            })?
            .target_id
            .clone();
        let bound_scope = {
            let projection = self.projection.try_lock()?;
            if projection.collection_epoch(&message.agent_id) != Some(collection_epoch) {
                return None;
            }
            // 同目标或同实例已有不同 installation_id 的收集绑定：安装被替换后
            // 必须走显式 repair + invalidate_agent，绝不按新 ID 自动重绑或另建绑定。
            if projection.bindings.values().any(|bound| {
                bound.collecting
                    && bound.installation_id != message.installation_id
                    && (bound.target_id == target_id || bound.binding.same_target(&binding))
            }) {
                return None;
            }
            projection.bindings.get(&pending_key).map(|bound| {
                if !bound.collecting || !bound.binding.same_target(&binding) {
                    None
                } else {
                    Some((bound.scope_id.clone(), bound.evidence.compatibility_epoch))
                }
            })
        };
        let (bound_scope, compatibility_epoch) = match bound_scope {
            Some(Some((scope_id, epoch))) => (Some(scope_id), epoch),
            Some(None) => return None,
            None => (None, 0),
        };
        // 字段非法的事件不产生任何 fence 副作用：不暂停、不登记自动操作目标。
        if validity == CandidateValidity::Valid {
            if let Some(scope_id) = bound_scope {
                if event.kind == ObservationEventKind::TurnInterrupted {
                    match self
                        .fence
                        .begin_pause(&scope_id, FenceReason::NativeInterrupt)
                    {
                        Ok(()) | Err(FenceError::Busy) => {}
                        Err(_) => return None,
                    }
                }
            } else {
                if event.kind == ObservationEventKind::TurnInterrupted {
                    match self.fence.begin_interruption_for_target(
                        &binding.instance.pane_id,
                        &binding.instance.generation,
                        &binding.writer_registration,
                    ) {
                        // Busy 已发布 deny；候选仍须由 worker 完成登记、投影和持久暂停。
                        Ok(()) | Err(FenceError::Busy) => {}
                        Err(_) => return None,
                    }
                } else {
                    self.fence
                        .begin_registration(
                            &binding.instance.pane_id,
                            &binding.instance.generation,
                            &binding.writer_registration,
                        )
                        .ok()?;
                }
            }
        }
        {
            let mut pending = self.pending.try_lock()?;
            if pending.values().sum::<usize>() >= QUEUE_LIMIT
                || pending.get(&pending_key).copied().unwrap_or(0) >= PER_INSTANCE_LIMIT
            {
                self.mark_degraded(&pending_key);
                return None;
            }
            *pending.entry(pending_key.clone()).or_default() += 1;
        }
        let candidate = Candidate {
            binding,
            message,
            event,
            pending_key: pending_key.clone(),
            collection_epoch,
            compatibility_epoch,
            validity,
        };
        if self.candidate_epoch_current(&candidate) != CandidateEpoch::Current
            || sender.try_send(candidate).is_err()
        {
            self.finish_pending(&pending_key);
            self.mark_degraded(&pending_key);
            return None;
        }
        Some(())
    }

    fn consent_current(&self, message: &transport::WireMessage) -> bool {
        self.consents.read().iter().any(|c| {
            c.is_v2()
                && c.installation_id == message.installation_id
                && c.revision == message.consent_revision
                && c.agent_id == message.agent_id
                && c.adapter_schema == message.adapter_schema
                && c.contract_revision == message.contract_revision
        })
    }

    /// 安装证据刷新（取代旧的版本硬门禁）。
    ///
    /// 顺序：原 candidate 身份 / epoch 已由调用方复核；这里读权威安装证据
    /// （原生事件与 30s 扫描共用同一出口），再处理真实变化/冲突，最后才允许
    /// 本次事件进入 registry。版本只作诊断，不拒绝契约合法事件。
    fn refresh_installation_evidence(
        &self,
        candidate: &Candidate,
        consent: &ObservationConsent,
    ) -> (EvidenceOutcome, Option<InstallationEvidence>) {
        let bound = self
            .projection
            .lock()
            .bindings
            .get(&candidate.pending_key)
            .cloned();
        if let Some(bound) = &bound {
            if bound.evidence.compatibility_epoch != candidate.compatibility_epoch {
                // 事件在 epoch 推进之前捕获：状态已由变化处理函数接管。
                return (EvidenceOutcome::Changed, None);
            }
        }
        let mut budget = EvidenceBudget::new(EVIDENCE_BUDGET_BYTES);
        let read = self.read_evidence(
            &consent.target_id,
            &candidate.message.installation_id,
            &candidate.message.agent_id,
            &mut budget,
        );
        let evidence = match read {
            EvidenceRead::Unreadable => {
                self.set_transient_checking(&candidate.pending_key);
                return (EvidenceOutcome::Transient, None);
            }
            EvidenceRead::Conflict(evidence) => {
                // 记录权威清单证据：人工 resume 后不会因 bound.config 陈旧再次推进 epoch。
                self.mark_conflict(&candidate.pending_key, evidence);
                return (EvidenceOutcome::Conflict, None);
            }
            EvidenceRead::Intact(evidence) => evidence,
        };
        if !evidence.is_v2()
            || bound.as_ref().is_some_and(|bound| {
                bound.config.adapter_schema != evidence.adapter_schema
                    || bound.config.contract_revision != evidence.contract_revision
            })
        {
            self.mark_conflict(&candidate.pending_key, Some(evidence.clone()));
            return (EvidenceOutcome::Conflict, Some(evidence));
        }
        let config_changed = bound.as_ref().is_some_and(|bound| bound.config != evidence);
        let observed = match read_executable_stamp(candidate.binding.version_invocation.as_ref()) {
            StampRead::Absent => {
                if config_changed {
                    self.mark_evidence_changed(
                        &candidate.pending_key,
                        None,
                        None,
                        Some(evidence.clone()),
                    );
                    return (EvidenceOutcome::Changed, Some(evidence));
                }
                return (EvidenceOutcome::Proceed, Some(evidence));
            }
            StampRead::Unreadable => {
                self.set_transient_checking(&candidate.pending_key);
                return (EvidenceOutcome::Transient, Some(evidence));
            }
            StampRead::Stamps(stamp) => stamp,
        };
        let cached = self.versions.lock().get(&candidate.pending_key).cloned();
        let previous = bound
            .as_ref()
            .and_then(|bound| bound.evidence.executable_stamp.clone())
            .or_else(|| cached.as_ref().map(|(stamp, _)| stamp.clone()));
        let had_previous = previous.is_some();
        let (stamp, stamp_changed) = match previous {
            None => (Some(observed.clone()), false),
            Some(previous) if previous == observed => (Some(observed), false),
            Some(_) => (Some(observed.clone()), true),
        };
        if !stamp_changed && !config_changed {
            if !had_previous && cached.is_none() {
                self.probe_version(candidate, observed_slice(&stamp));
            }
            return (EvidenceOutcome::Proceed, Some(evidence));
        }
        let (version, recorded_stamp) = if stamp_changed {
            let probe = self.probe_version(candidate, observed_slice(&stamp));
            (probe.version, probe.stamp.or(stamp.clone()))
        } else {
            (cached.and_then(|(_, version)| version), stamp.clone())
        };
        let had_binding = bound.is_some();
        self.mark_evidence_changed(
            &candidate.pending_key,
            recorded_stamp,
            version,
            Some(evidence.clone()),
        );
        let outcome = if had_binding {
            EvidenceOutcome::Changed
        } else {
            // 新绑定的首个事件只建立基线；没有旧票可撤。
            EvidenceOutcome::Proceed
        };
        (outcome, Some(evidence))
    }

    /// 探测期间入口可能被替换：报告是否变化，调用方必须记录探测后的 stamp，
    /// 不得把探测前的 stamp 写进证据（否则下一条事件必然再推进一次 epoch）。
    fn probe_version(&self, candidate: &Candidate, stamp: &[ExecutableStamp]) -> ProbeOutcome {
        let Some(invocation) = candidate.binding.version_invocation.as_ref() else {
            return ProbeOutcome::unchanged(None);
        };
        let version = self.probe_invocation_version(&candidate.message.agent_id, invocation);
        match read_executable_stamp(Some(invocation)) {
            StampRead::Stamps(after) if after != stamp => ProbeOutcome {
                version,
                stamp: Some(after),
            },
            StampRead::Stamps(_) => {
                self.cache_version(&candidate.pending_key, stamp, version.clone());
                ProbeOutcome::unchanged(version)
            }
            _ => ProbeOutcome::unchanged(version),
        }
    }

    fn cache_version(&self, key: &str, stamp: &[ExecutableStamp], version: Option<String>) {
        let mut versions = self.versions.lock();
        if versions.len() < 256 || versions.contains_key(key) {
            versions.insert(key.to_owned(), (stamp.to_vec(), version));
        }
    }

    /// 变化后递增 epoch、发布新否决并让旧候选失效；只改内存证据。
    fn mark_evidence_changed(
        &self,
        key: &str,
        stamp: Option<Vec<ExecutableStamp>>,
        version: Option<String>,
        config: Option<InstallationEvidence>,
    ) {
        let mut invalidated = false;
        {
            let mut projection = self.projection_update();
            if let Some(bound) = projection.bindings.get_mut(key) {
                if bound.evidence.state != BindingCompatibility::Conflict {
                    bound.evidence = BindingCompatibilityEvidence::checking(
                        bound.evidence.compatibility_epoch.saturating_add(1),
                        Instant::now(),
                        bound.evidence.known_origin,
                        stamp.clone(),
                    );
                    if let Some(config) = config {
                        bound.compatibility_reason = (bound.installation_id
                            != config.installation_id)
                            .then_some("observation_installation_replaced");
                        bound.config = config;
                    }
                    invalidated = true;
                    projection.registry.reset_capability_evidence(key);
                }
            }
        }
        // 没有可探测入口时保持「无 stamp」，不把空列表当成可比较的旧 stamp。
        if let Some(stamp) = &stamp {
            self.cache_version(key, stamp, version);
        }
        if invalidated {
            self.writers.invalidate_observation_publication();
        }
    }

    /// 真实冲突：内存立即置 Conflict 并撤销旧票；持久化由 escalate_reconcile 收口。
    /// 同时记录权威清单证据（若可解释），避免人工 resume 后因 bound.config 陈旧
    /// 再次推进一次不必要的 epoch。
    fn mark_conflict(&self, key: &str, config: Option<InstallationEvidence>) {
        let changed = {
            let mut projection = self.projection_update();
            projection.bindings.get_mut(key).is_some_and(|bound| {
                if let Some(config) = config {
                    bound.config = config;
                }
                bound.compatibility_reason = None;
                if bound.evidence.state == BindingCompatibility::Conflict {
                    false
                } else {
                    bound.evidence.state = BindingCompatibility::Conflict;
                    true
                }
            })
        };
        if changed {
            self.writers.invalidate_observation_publication();
        }
    }

    /// 瞬时读不到证据：不推进 epoch（避免 error→epoch 抖动），只失效旧票。
    fn set_transient_checking(&self, key: &str) {
        let mut changed = false;
        {
            let mut projection = self.projection_update();
            if let Some(bound) = projection.bindings.get_mut(key) {
                if bound.evidence.state != BindingCompatibility::Checking
                    && bound.evidence.state != BindingCompatibility::Conflict
                {
                    bound.evidence.state = BindingCompatibility::Checking;
                    changed = true;
                }
            }
        }
        if changed {
            self.writers.invalidate_observation_publication();
        }
    }

    /// 低频安装扫描：worker 每 100ms 检查一次到期，普通 2 秒读屏轮询不进入。
    pub(crate) fn scan_installations_if_due(&self, now_ms: u64) -> usize {
        if self.stopping.load(Ordering::SeqCst) {
            return 0;
        }
        let last = self.last_scan_ms.load(Ordering::SeqCst);
        if now_ms.saturating_sub(last) < INSTALLATION_SCAN_INTERVAL_MS {
            return 0;
        }
        if self
            .last_scan_ms
            .compare_exchange(last, now_ms, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return 0;
        }
        self.run_installation_scan(EvidenceBudget::new(EVIDENCE_BUDGET_BYTES))
    }

    /// 锁内只克隆原绑定/invocation/目标；按 installation 分组后每组只读一次
    /// 权威证据，元数据、清单与完整性读取全在锁外，整轮共享 128MiB 预算。
    fn run_installation_scan(&self, mut budget: EvidenceBudget) -> usize {
        let mut groups: BTreeMap<(String, String, String), Vec<ScanTarget>> = BTreeMap::new();
        for target in self.scan_targets() {
            groups
                .entry((
                    target.installation_id.clone(),
                    target.target_id.clone(),
                    target.agent_id.clone(),
                ))
                .or_default()
                .push(target);
        }
        let mut applied = 0;
        for ((installation_id, target_id, agent_id), targets) in groups {
            if self.stopping.load(Ordering::SeqCst) {
                break;
            }
            let evidence = self.read_evidence(&target_id, &installation_id, &agent_id, &mut budget);
            for target in targets {
                if self.stopping.load(Ordering::SeqCst) {
                    break;
                }
                let outcome = self.evaluate_scan_target(&target, &evidence);
                if self.apply_scan_outcome(&target, outcome) {
                    applied += 1;
                }
            }
        }
        applied
    }

    fn scan_targets(&self) -> Vec<ScanTarget> {
        let consents = self.consents.read().clone();
        let projection = self.projection.lock();
        projection
            .bindings
            .iter()
            .filter_map(|(key, bound)| {
                if !bound.collecting {
                    return None;
                }
                let _consent = consents.iter().find(|consent| {
                    consent.agent_id == bound.binding.instance.agent_id
                        && ((consent.installation_id == bound.installation_id
                            && consent.revision == bound.consent_revision)
                            || consent.target_id == bound.target_id)
                })?;
                Some(ScanTarget {
                    key: key.clone(),
                    binding_epoch: bound.binding.binding_epoch.clone(),
                    consent_revision: bound.consent_revision,
                    target_id: bound.target_id.clone(),
                    installation_id: bound.installation_id.clone(),
                    agent_id: bound.binding.instance.agent_id.clone(),
                    evidence_epoch: bound.evidence.compatibility_epoch,
                    collection_epoch: projection
                        .collection_epoch(&bound.binding.instance.agent_id)
                        .unwrap_or(0),
                    scope_id: bound.scope_id.clone(),
                    invocation: bound.binding.version_invocation.clone(),
                    cli_identity: bound.binding.cli_identity,
                    cli_exec_path: bound
                        .binding
                        .cli_exec_path()
                        .map(std::path::Path::to_path_buf),
                    stamp: bound.evidence.executable_stamp.clone(),
                    config: bound.config.clone(),
                })
            })
            .collect()
    }

    /// 与原生事件路径共用同一证据出口（observation_install/compatibility）。
    /// 哈希缓存只在内部做短查表 / 插入，不在锁内做 manifest / config / 128MiB IO。
    fn read_evidence(
        &self,
        target_id: &str,
        installation_id: &str,
        agent_id: &str,
        budget: &mut EvidenceBudget,
    ) -> EvidenceRead {
        #[cfg(test)]
        self.evidence_reads.fetch_add(1, Ordering::SeqCst);
        read_installation_evidence(
            &self.root,
            target_id,
            installation_id,
            agent_id,
            &self.integrity_cache,
            budget,
        )
    }

    fn evaluate_scan_target(&self, target: &ScanTarget, read: &EvidenceRead) -> ScanOutcome {
        let evidence = match read {
            EvidenceRead::Intact(evidence) => evidence.clone(),
            EvidenceRead::Conflict(config) => {
                return ScanOutcome::Conflict {
                    config: config.clone(),
                }
            }
            EvidenceRead::Unreadable => return ScanOutcome::Transient,
        };
        if !evidence.is_v2()
            || evidence.adapter_schema != target.config.adapter_schema
            || evidence.contract_revision != target.config.contract_revision
        {
            return ScanOutcome::Conflict {
                config: Some(evidence),
            };
        }
        let config_changed = evidence != target.config;
        let observed = match read_executable_stamp(target.invocation.as_ref()) {
            StampRead::Unreadable
                if target.cli_exec_path.is_some()
                    && matches!(
                        native::process_executable(target.cli_identity),
                        Some(native::ProcessExecutable::UnlinkedExecPath(ref path))
                            if Some(path) == target.cli_exec_path.as_ref()
                    ) =>
            {
                StampRead::Absent
            }
            other => other,
        };
        let (stamp, stamp_changed) = match (&observed, &target.stamp) {
            (StampRead::Absent, _) => (None, false),
            (StampRead::Unreadable, _) => return ScanOutcome::Transient,
            (StampRead::Stamps(observed), Some(previous)) => {
                (Some(observed.clone()), observed != previous)
            }
            (StampRead::Stamps(observed), None) => (Some(observed.clone()), true),
        };
        if stamp_changed || config_changed {
            let cached_version = || {
                self.versions
                    .lock()
                    .get(&target.key)
                    .and_then(|(_, version)| version.clone())
            };
            let (version, recorded_stamp) = match (&observed, stamp_changed) {
                (StampRead::Stamps(observed), true) => target
                    .invocation
                    .as_ref()
                    .map(|invocation| {
                        let version = self.probe_invocation_version(&target.agent_id, invocation);
                        let after = read_executable_stamp(target.invocation.as_ref());
                        match after {
                            StampRead::Stamps(after) if after != *observed => {
                                (version, Some(after))
                            }
                            _ => (version, Some(observed.clone())),
                        }
                    })
                    .unwrap_or_else(|| (cached_version(), Some(observed.clone()))),
                // `Absent` 表示没有可探测的精确入口：保持 `None`，绝不写成空列表。
                _ => (cached_version(), stamp.clone()),
            };
            return ScanOutcome::Changed {
                stamp: recorded_stamp,
                version,
                config: evidence,
            };
        }
        // 扫描只能维持/收紧否决；绝不在这里恢复 Stable。
        ScanOutcome::Unchanged
    }

    fn apply_scan_outcome(&self, target: &ScanTarget, outcome: ScanOutcome) -> bool {
        let mut invalidated = false;
        let mut advanced_epoch = false;
        let mut conflict = false;
        let mut version_update: Option<(Vec<ExecutableStamp>, Option<String>)> = None;
        {
            let mut projection = self.projection_update();
            if projection.collection_epoch(&target.agent_id) != Some(target.collection_epoch) {
                return false;
            }
            let Some(bound) = projection.bindings.get_mut(&target.key) else {
                return false;
            };
            if !bound.collecting
                || bound.binding.binding_epoch != target.binding_epoch
                || bound.consent_revision != target.consent_revision
                || bound.evidence.compatibility_epoch != target.evidence_epoch
            {
                return false;
            }
            match outcome {
                ScanOutcome::Unchanged => {
                    // 扫描 / 瞬时读取恢复只维持否决；只有当前 epoch 真实事件能恢复 Stable。
                }
                ScanOutcome::Changed {
                    stamp,
                    version,
                    config,
                } => {
                    bound.compatibility_reason = (bound.installation_id != config.installation_id)
                        .then_some("observation_installation_replaced");
                    bound.config = config;
                    if bound.evidence.state != BindingCompatibility::Conflict {
                        bound.evidence = BindingCompatibilityEvidence::checking(
                            bound.evidence.compatibility_epoch.saturating_add(1),
                            Instant::now(),
                            bound.evidence.known_origin,
                            stamp.clone(),
                        );
                        invalidated = true;
                        advanced_epoch = true;
                        if let Some(stamp) = &stamp {
                            version_update = Some((stamp.clone(), version));
                        }
                    }
                }
                ScanOutcome::Transient => {
                    if bound.evidence.state != BindingCompatibility::Conflict
                        && bound.evidence.state != BindingCompatibility::Checking
                    {
                        bound.evidence.state = BindingCompatibility::Checking;
                        invalidated = true;
                    }
                }
                ScanOutcome::Conflict { config } => {
                    if let Some(config) = config {
                        bound.config = config;
                    }
                    bound.compatibility_reason = None;
                    if bound.evidence.state != BindingCompatibility::Conflict {
                        bound.evidence.state = BindingCompatibility::Conflict;
                        invalidated = true;
                    }
                    conflict = true;
                }
            }
            if advanced_epoch {
                // 新 compatibility epoch：supported 能力回到 Unverified，
                // Unsupported 保持，不沿用旧版本证据。
                projection.registry.reset_capability_evidence(&target.key);
            }
        }
        if let Some((stamp, version)) = version_update {
            self.cache_version(&target.key, &stamp, version);
        }
        if invalidated {
            self.writers.invalidate_observation_publication();
        }
        if conflict {
            self.escalate_reconcile(&target.scope_id);
        }
        true
    }

    pub(crate) fn probe_invocation_version(
        &self,
        agent_id: &str,
        invocation: &observation::identity::ExactVersionInvocation,
    ) -> Option<String> {
        let entry = self
            .catalog
            .read()
            .agents
            .iter()
            .find(|entry| entry.id == agent_id)?
            .clone();
        #[cfg(test)]
        self.probe(CandidateProbe::VersionProbe);
        kaya_core::agents::observation::identity::probe_exact_invocation_version(&entry, invocation)
    }

    fn candidate_epoch_current(&self, candidate: &Candidate) -> CandidateEpoch {
        let Some(projection) = self.projection.try_lock() else {
            #[cfg(test)]
            self.probe(CandidateProbe::ProjectionBusy);
            return CandidateEpoch::Busy;
        };
        if projection.collection_epoch(&candidate.message.agent_id)
            == Some(candidate.collection_epoch)
        {
            CandidateEpoch::Current
        } else {
            CandidateEpoch::Stale
        }
    }

    /// 最终 epoch 复核：证据刷新与 scoped rejection / registry observe 之间，
    /// 管理线程可能推进 compatibility epoch。迟到的候选一律 Stale，不得恢复
    /// Stable、写能力证据或落新观测。投影锁只在内存上持有，不跨磁盘等待。
    fn candidate_compatibility_current(&self, candidate: &Candidate) -> CandidateEpoch {
        let projection = self.projection.lock();
        match projection.bindings.get(&candidate.pending_key) {
            Some(bound) if bound.evidence.compatibility_epoch != candidate.compatibility_epoch => {
                CandidateEpoch::Stale
            }
            _ => CandidateEpoch::Current,
        }
    }

    fn finish_pending(&self, key: &str) {
        let mut pending = self.pending.lock();
        if let Some(count) = pending.get_mut(key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                pending.remove(key);
            }
        }
    }

    fn retain_recovery_candidate(&self, candidate: Candidate) {
        if candidate.event.kind != ObservationEventKind::TurnInterrupted {
            return;
        }
        let key = candidate.pending_key.clone();
        let mut candidates = self.recovery_candidates.lock();
        if candidates.len() < QUEUE_LIMIT || candidates.contains_key(&key) {
            candidates.insert(key, candidate);
        }
    }

    fn retry_recovery_candidates(&self) {
        let candidates = {
            let mut retained = self.recovery_candidates.lock();
            let keys = retained.keys().cloned().collect::<Vec<_>>();
            keys.into_iter()
                .filter_map(|key| retained.remove(&key))
                .collect::<Vec<_>>()
        };
        for candidate in candidates {
            if self.process_candidate_inner(&candidate.clone()) != CandidateOutcome::Busy {
                continue;
            }
            let mut retained = self.recovery_candidates.lock();
            if retained.len() < QUEUE_LIMIT {
                retained
                    .entry(candidate.pending_key.clone())
                    .or_insert(candidate);
            }
        }
    }

    #[cfg(test)]
    fn probe(&self, phase: CandidateProbe) {
        if let Some(probe) = self.probe.lock().as_ref() {
            probe(phase);
        }
    }

    fn process_worker_candidate(&self, candidate: Candidate) {
        self.retry_recovery_candidates();
        self.retry_reconcile_candidates();
        self.process_candidate(candidate);
    }

    fn process_candidate(&self, candidate: Candidate) {
        let key = candidate.pending_key.clone();
        let mut retries = 0;
        let outcome = loop {
            match self.process_candidate_inner(&candidate.clone()) {
                CandidateOutcome::Busy if retries < INTERRUPT_BUSY_RETRY_LIMIT => {
                    retries += 1;
                    std::thread::sleep(INTERRUPT_BUSY_RETRY_DELAY);
                }
                outcome => break outcome,
            }
        };
        match outcome {
            CandidateOutcome::Published => {
                self.recovery_candidates.lock().remove(&key);
            }
            CandidateOutcome::Stale => {
                // 采集 / compatibility epoch 已推进：只拒绝旧事件，不算通道降级，
                // 也不把绑定标成 degraded。
                self.compatibility_rejected.fetch_add(1, Ordering::Relaxed);
                self.recovery_candidates.lock().remove(&key);
                let _ = self.fence.settle_rejected_candidates();
            }
            CandidateOutcome::ScopedRejected => {
                // 单能力字段非法：只记局部拒绝；不计 unbound、不降级整个绑定、
                // 也不触碰 fence。
                self.capability_rejected.fetch_add(1, Ordering::Relaxed);
            }
            CandidateOutcome::Busy | CandidateOutcome::Rejected => {
                #[cfg(test)]
                self.probe(CandidateProbe::BeforeFailureFinalization);
                self.unbound.fetch_add(1, Ordering::Relaxed);
                self.mark_degraded(&key);
                let _ = self.fence.settle_rejected_candidates();
                if outcome == CandidateOutcome::Busy {
                    self.retain_recovery_candidate(candidate);
                }
            }
        }
        self.finish_pending(&key);
    }

    fn mark_degraded(&self, key: &str) {
        let mut projection = self.projection_update();
        if projection.degraded.len() < QUEUE_LIMIT {
            projection.degraded.insert(key.to_owned());
        }
        projection.registry.mark_degraded(key);
    }

    /// 字段级非法：只在已绑定实例上降级该能力；未绑定只计数，绝不创建
    /// registry 条目 / scope / 证据，也不走全局 mark_degraded。
    ///
    /// 必须在任何 fence 登记 / scope 创建之前调用。
    fn reject_scoped_candidate(
        &self,
        candidate: &Candidate,
        error: ObservationError,
    ) -> CandidateOutcome {
        let mut projection = self.projection_update();
        if projection.collection_epoch(&candidate.message.agent_id)
            != Some(candidate.collection_epoch)
        {
            return CandidateOutcome::Stale;
        }
        let key = &candidate.pending_key;
        let bound = projection.bindings.get(key).is_some_and(|bound| {
            bound.collecting
                && bound.binding.same_target(&candidate.binding)
                && bound.consent_revision == candidate.message.consent_revision
        });
        if !bound {
            return CandidateOutcome::ScopedRejected;
        }
        match projection
            .registry
            .reject_invalid_event(key, candidate.event.kind, error)
        {
            Ok(()) => CandidateOutcome::ScopedRejected,
            Err(ObservationError::StaleBinding) => CandidateOutcome::Stale,
            Err(_) => CandidateOutcome::Rejected,
        }
    }

    /// 该 scope 是否仍被 collecting 绑定引用（与 `scope_still_retirable` 同形）。
    ///
    /// scope id 不含 collection epoch / consent revision，同一 CLI 的新 key 会复用
    /// 原 scope；锁忙按「仍被引用」保守处理，绝不退休共享 scope。
    fn scope_has_collecting_owner(&self, scope_id: &str) -> bool {
        self.projection.try_lock().is_none_or(|projection| {
            projection
                .bindings
                .values()
                .any(|bound| bound.scope_id == scope_id && bound.collecting)
        })
    }

    /// 首个事件失败：本次新建且无主的 scope 不能以 Open 状态留下。
    ///
    /// 共享 scope（更早的 collecting 绑定仍引用）原样保留，也不升级限制，
    /// 因此 NativeInterrupt / paused 语义不受影响。
    fn settle_unbound_registration(&self, scope: &ScopeSnapshot) {
        let scope_id = scope.scope_id.clone();
        if !self.scope_has_collecting_owner(&scope_id)
            && self
                .fence
                .retire_open_checked(&scope_id, scope.revision, || {
                    !self.scope_has_collecting_owner(&scope_id)
                })
                .is_err()
            && !self.scope_has_collecting_owner(&scope_id)
        {
            // 竞争中出现 owner 时保持不变；否则让刚建的 scope 不再静默 Open。
            let _ = self
                .fence
                .require_reconcile(&scope_id, FenceReason::ObservationUnknown);
        }
        // 共享 scope 不退休，但本次握手的待登记事实仍必须收口。
        let _ = self.fence.settle_rejected_candidates();
    }

    fn process_candidate_inner(&self, candidate: &Candidate) -> CandidateOutcome {
        let mut reconcile_scope: Option<String> = None;
        let outcome = (|| {
            if self.stopping.load(Ordering::SeqCst) {
                return None;
            }
            match self.candidate_epoch_current(candidate) {
                CandidateEpoch::Current => {}
                CandidateEpoch::Stale => return Some(CandidateOutcome::Stale),
                CandidateEpoch::Busy => return Some(CandidateOutcome::Busy),
            }
            if !self.consent_current(&candidate.message) {
                return None;
            }
            // 先过 live writer / TTL 与 config-conflict 优先级；字段级分流在
            // 安装证据刷新之后、任何 fence 登记 / scope 创建之前。
            match candidate
                .binding
                .publishable_validity(&self.writers, &self.watcher)
            {
                BindingValidity::Valid => {}
                BindingValidity::Invalid => return None,
                BindingValidity::Busy => return Some(CandidateOutcome::Busy),
            }
            // 磁盘工作只在独立 worker；短握手已捕获不可重定向的原候选。
            let disk = load_enabled_consent(&self.root).ok()?;
            let consent = disk
                .iter()
                .find(|c| {
                    c.is_v2()
                        && c.installation_id == candidate.message.installation_id
                        && c.revision == candidate.message.consent_revision
                        && c.agent_id == candidate.message.agent_id
                        && c.adapter_schema == candidate.message.adapter_schema
                        && c.contract_revision == candidate.message.contract_revision
                })?
                .clone();
            // 安装证据取代旧的版本硬门禁：版本只作诊断，变化才推进 epoch。
            let (evidence, read_evidence) = self.refresh_installation_evidence(candidate, &consent);
            match evidence {
                EvidenceOutcome::Proceed | EvidenceOutcome::Transient => {}
                EvidenceOutcome::Changed => return Some(CandidateOutcome::Stale),
                EvidenceOutcome::Conflict => {
                    self.mark_conflict(&candidate.pending_key, None);
                    reconcile_scope = self.bound_scope(&candidate.pending_key);
                    return None;
                }
            }
            // 字段级非法在 compat/config 与 writer 闸门之后分流：已绑定实例只降级
            // 该能力，未绑定实例只计数（不留条目 / scope / 证据）。
            #[cfg(test)]
            self.probe(CandidateProbe::BeforeRegistryObserve);
            if self.candidate_compatibility_current(candidate) != CandidateEpoch::Current {
                return Some(CandidateOutcome::Stale);
            }
            if let CandidateValidity::Field(error) = candidate.validity {
                return Some(self.reject_scoped_candidate(candidate, error));
            }
            let existing_scope = {
                let projection = self.projection.lock();
                if projection.collection_epoch(&candidate.message.agent_id)
                    != Some(candidate.collection_epoch)
                {
                    return Some(CandidateOutcome::Stale);
                }
                if projection.bindings.values().any(|bound| {
                    bound.collecting
                        && bound.installation_id != candidate.message.installation_id
                        && (bound.target_id == consent.target_id
                            || bound.binding.same_target(&candidate.binding))
                }) {
                    return None;
                }
                if let Some(bound) = projection.bindings.get(&candidate.pending_key) {
                    if !bound.collecting
                        || !bound.binding.same_target(&candidate.binding)
                        || bound.consent_revision != candidate.message.consent_revision
                    {
                        return None;
                    }
                    Some(bound.scope_id.clone())
                } else {
                    None
                }
            };
            let had_existing_scope = existing_scope.is_some();
            let known_origin = candidate.binding.cli_identity.started_at >= self.process_started_at
                && matches!(
                    candidate.event.kind,
                    ObservationEventKind::SessionStarted
                        | ObservationEventKind::PromptSubmitted
                        | ObservationEventKind::TurnStarted
                );
            let scope = if let Some(scope_id) = existing_scope {
                self.fence
                    .snapshots()
                    .into_iter()
                    .find(|scope| scope.scope_id == scope_id)?
            } else {
                let scope_identity = ScopeIdentity::new(
                    &self.device_id,
                    &self.boot,
                    &candidate.message.installation_id,
                    candidate.binding.cli_identity.pid,
                    candidate.binding.cli_identity.started_at,
                    &candidate.binding.instance.pane_id,
                    &candidate.binding.instance.generation,
                    &candidate.binding.writer_registration,
                    &candidate.binding.writer_registration,
                )
                .ok()?;
                let mut validation_busy = false;
                let registered = self.fence.register_checked(
                    scope_identity,
                    if known_origin {
                        InitialScopeState::Open
                    } else {
                        InitialScopeState::NeedsReconcile
                    },
                    || {
                        match candidate
                            .binding
                            .publishable_validity(&self.writers, &self.watcher)
                        {
                            BindingValidity::Valid => {}
                            BindingValidity::Invalid => return false,
                            BindingValidity::Busy => {
                                validation_busy = true;
                                return false;
                            }
                        }
                        if !self.consent_current(&candidate.message) {
                            return false;
                        }
                        match self.candidate_epoch_current(candidate) {
                            CandidateEpoch::Current => true,
                            CandidateEpoch::Stale => false,
                            CandidateEpoch::Busy => {
                                validation_busy = true;
                                false
                            }
                        }
                    },
                );
                if validation_busy {
                    return Some(CandidateOutcome::Busy);
                }
                registered.ok()?
            };
            #[cfg(test)]
            self.probe(CandidateProbe::AfterRegistration);
            match candidate
                .binding
                .publishable_validity(&self.writers, &self.watcher)
            {
                BindingValidity::Valid => {}
                BindingValidity::Busy => {
                    if !had_existing_scope {
                        self.settle_unbound_registration(&scope);
                    }
                    return Some(CandidateOutcome::Busy);
                }
                BindingValidity::Invalid => {
                    if had_existing_scope {
                        let _ = self.fence.begin_registration(
                            &candidate.binding.instance.pane_id,
                            &candidate.binding.instance.generation,
                            &candidate.binding.writer_registration,
                        );
                    } else {
                        self.settle_unbound_registration(&scope);
                    }
                    return None;
                }
            }
            if candidate.event.kind == ObservationEventKind::TurnInterrupted {
                // pause 先发布原子 deny 再持久化；失败仍保留 deny，不能显示已保护成功。
                let paused = self
                    .fence
                    .pause(&scope.scope_id, FenceReason::NativeInterrupt);
                match paused {
                    Ok(_) => {}
                    Err(FenceError::Busy) => {
                        #[cfg(test)]
                        self.probe(CandidateProbe::PauseBusy);
                        return Some(CandidateOutcome::Busy);
                    }
                    Err(_) => return None,
                }
            }
            let memory_consent = self.consents.read();
            if !memory_consent.iter().any(|c| {
                c.is_v2()
                    && c.installation_id == candidate.message.installation_id
                    && c.revision == candidate.message.consent_revision
                    && c.adapter_schema == candidate.message.adapter_schema
                    && c.contract_revision == candidate.message.contract_revision
            }) {
                drop(memory_consent);
                if !had_existing_scope {
                    self.settle_unbound_registration(&scope);
                }
                return None;
            }
            drop(memory_consent);
            let recover_after_observe = evidence == EvidenceOutcome::Proceed;
            // 锁内只做内存判定；清单 / 元数据读取在锁外完成。
            let already_bound = self
                .projection
                .lock()
                .bindings
                .contains_key(&candidate.pending_key);
            let baseline_stamp = if already_bound {
                None
            } else {
                self.versions
                    .lock()
                    .get(&candidate.pending_key)
                    .map(|(stamp, _)| stamp.clone())
                    .or_else(|| {
                        match read_executable_stamp(candidate.binding.version_invocation.as_ref()) {
                            StampRead::Stamps(stamp) => Some(stamp),
                            _ => None,
                        }
                    })
            };
            let mut registry_error: Option<ObservationError> = None;
            let mut applied_edge: Option<ObservationEventKind> = None;
            let mut scoped_rejection = false;
            let mut created_registry_entry = false;
            // 登记之后提前放弃（epoch 变化 / 绑定容量）的候选不得留下无主 Open scope；
            // 真正的收口在投影锁外按 ownership 判定。
            let mut abandoned_registration = false;
            let mut stale_registration = false;
            // registry observe 前再复核一次：scope 登记 / 持久暂停期间 epoch 仍可能推进。
            if self.candidate_compatibility_current(candidate) != CandidateEpoch::Current {
                if !had_existing_scope {
                    self.settle_unbound_registration(&scope);
                }
                return Some(CandidateOutcome::Stale);
            }
            #[cfg(test)]
            self.probe(CandidateProbe::BeforeRegistryLock);
            'registry: {
                let mut projection = self.projection_update();
                if projection.collection_epoch(&candidate.message.agent_id)
                    != Some(candidate.collection_epoch)
                {
                    abandoned_registration = true;
                    break 'registry;
                }
                let key = &candidate.pending_key;
                if let Some(existing) = projection.bindings.get(key) {
                    // 前置复核与取锁之间管理线程仍可能推进 epoch（无探针的生产竞态）：
                    // 锁内逐字比较，迟到的候选不得 observe 或写进新 epoch。
                    if existing.evidence.compatibility_epoch != candidate.compatibility_epoch {
                        abandoned_registration = true;
                        stale_registration = true;
                        break 'registry;
                    }
                    if !existing.collecting
                        || !existing.binding.same_target(&candidate.binding)
                        || existing.consent_revision != candidate.message.consent_revision
                    {
                        return None;
                    }
                } else {
                    if projection.bindings.values().any(|bound| {
                        bound.collecting
                            && bound.installation_id != candidate.message.installation_id
                            && (bound.target_id == consent.target_id
                                || bound.binding.same_target(&candidate.binding))
                    }) {
                        abandoned_registration = true;
                        break 'registry;
                    }
                    if projection.bindings.len() >= 256
                        && !projection
                            .bindings
                            .values()
                            .any(|bound| !bound.collecting && bound.scope_id == scope.scope_id)
                    {
                        abandoned_registration = true;
                        break 'registry;
                    }
                    match projection.registry.register_binding(
                        key,
                        &candidate.message.agent_id,
                        now_ms(),
                    ) {
                        Ok(created) => created_registry_entry = created,
                        Err(error) => registry_error = Some(error),
                    }
                }
                if registry_error.is_none() {
                    match projection.registry.observe_applied(
                        key,
                        candidate.event.clone(),
                        now_ms(),
                    ) {
                        Ok((_, applied)) => applied_edge = applied,
                        // 防御：receive 已用同一 classify 分流字段非法事件，正常不可达。
                        // 一旦发生也不得升级为全局降级，且必须丢弃本次新建条目。
                        Err(ObservationError::CapabilityRejected) => {
                            scoped_rejection = true;
                            discard_failed_registration(
                                &mut projection,
                                key,
                                created_registry_entry,
                                ObservationError::CapabilityRejected,
                            );
                        }
                        Err(error) => {
                            // 首个 observe 失败不能留下无 BoundInstance 的孤立条目。
                            discard_failed_registration(
                                &mut projection,
                                key,
                                created_registry_entry,
                                error,
                            );
                            registry_error = Some(error);
                        }
                    }
                }
                if registry_error.is_none() && !scoped_rejection {
                    if let Some(existing) = projection.bindings.get_mut(key) {
                        if recover_after_observe
                            && can_recover(
                                &existing.evidence,
                                candidate.event.kind,
                                candidate.binding.captured_at,
                            )
                        {
                            existing.evidence.state = BindingCompatibility::Stable;
                        }
                    } else {
                        let config = read_evidence
                            .clone()
                            .unwrap_or_else(|| InstallationEvidence::from_consent(&consent));
                        let stable = recover_after_observe && known_origin;
                        let evidence_state = if stable {
                            BindingCompatibilityEvidence::stable(known_origin, baseline_stamp)
                        } else {
                            BindingCompatibilityEvidence::checking(
                                0,
                                Instant::now(),
                                known_origin,
                                baseline_stamp,
                            )
                        };
                        match projection.registry.snapshot(key, now_ms()) {
                            Some(recovery_view) => {
                                // 新 consent 或 collection epoch 接入后替换恢复锚；scope 保留原暂停。
                                projection.bindings.retain(|_, bound| {
                                    bound.collecting || bound.scope_id != scope.scope_id
                                });
                                projection.bindings.insert(
                                    key.clone(),
                                    BoundInstance {
                                        binding: candidate.binding.clone(),
                                        target_id: consent.target_id.clone(),
                                        installation_id: candidate.message.installation_id.clone(),
                                        installed_version: consent.agent_version.clone(),
                                        consent_revision: candidate.message.consent_revision,
                                        scope_id: scope.scope_id.clone(),
                                        collecting: true,
                                        recovery_view,
                                        evidence: evidence_state,
                                        config,
                                        compatibility_reason: None,
                                    },
                                );
                            }
                            None => {
                                discard_failed_registration(
                                    &mut projection,
                                    key,
                                    created_registry_entry,
                                    ObservationError::UnknownBinding,
                                );
                                registry_error = Some(ObservationError::UnknownBinding);
                            }
                        }
                    }
                    if projection.degraded.contains(key) {
                        projection.registry.mark_degraded(key);
                    }
                    if !scoped_rejection && registry_error.is_none() && projection.source.is_some()
                    {
                        let edge = applied_edge.and_then(|applied| {
                            projection.bindings.get(key).and_then(|bound| {
                                native_feed_edge(candidate, bound, &self.epoch, applied)
                            })
                        });
                        projection.edges.extend(edge);
                    }
                }
            }
            if abandoned_registration {
                if !had_existing_scope {
                    self.settle_unbound_registration(&scope);
                }
                return Some(if stale_registration {
                    CandidateOutcome::Stale
                } else {
                    CandidateOutcome::Rejected
                });
            }
            if let Some(error) = registry_error {
                if error == ObservationError::StaleBinding {
                    self.mark_conflict(&candidate.pending_key, None);
                    reconcile_scope = Some(scope.scope_id.clone());
                } else if !had_existing_scope {
                    // 首个事件失败：刚登记的 scope 不能以 Open、无绑定状态留下。
                    self.settle_unbound_registration(&scope);
                }
                return None;
            }
            if scoped_rejection {
                // 防御分支：不留下 Open 的无绑定 scope，也不伪造能力拒绝计数。
                if !had_existing_scope {
                    self.settle_unbound_registration(&scope);
                }
                return Some(CandidateOutcome::Rejected);
            }
            Some(CandidateOutcome::Published)
        })()
        .unwrap_or(CandidateOutcome::Rejected);
        if let Some(scope_id) = reconcile_scope {
            self.escalate_reconcile(&scope_id);
        }
        outcome
    }

    fn bound_scope(&self, key: &str) -> Option<String> {
        self.projection
            .lock()
            .bindings
            .get(key)
            .map(|bound| bound.scope_id.clone())
    }

    /// 真实冲突的持久化：先 begin_pause，再 `NeedsReconcile`。
    /// 原生 Interrupt 已暂停的 scope 保持暂停优先，不被兼容性冲突覆盖。
    ///
    /// 2026-11-26 review 修复：`require_reconcile` 在内存短锁 / 落盘事务 /
    /// 控制锁暂忙时返回 `Busy` 且不写持久状态。此时内存绑定已置 Conflict 并
    /// 撤掉旧自动写票（自动写入继续被否决），但**持久** `needs_reconcile`
    /// 还没有落盘 —— 直接丢弃会让重启后的人工核对入口消失。现在失败一律
    /// 进入有界重试集合，由既有 worker 在后续轮次重新核验目标 / 代号 /
    /// 兼容性事实并再次尝试；耗尽只保留 Conflict + degraded 与零正文计数。
    fn escalate_reconcile(&self, scope_id: &str) {
        let Some(scope) = self
            .fence
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == scope_id)
        else {
            self.reconcile_retries.lock().remove(scope_id);
            return;
        };
        if scope.state == observation::AutomationScopeState::NeedsReconcile {
            self.reconcile_retries.lock().remove(scope_id);
            return;
        }
        if scope.state == observation::AutomationScopeState::Paused
            && scope.reason == FenceReason::NativeInterrupt
        {
            self.reconcile_retries.lock().remove(scope_id);
            return;
        }
        #[cfg(test)]
        self.probe(CandidateProbe::BeforeEscalateReconcile);
        match self
            .fence
            .require_reconcile(scope_id, FenceReason::ObservationUnknown)
        {
            Ok(_) | Err(FenceError::Unregistered) => {
                self.reconcile_retries.lock().remove(scope_id);
            }
            Err(_) => self.queue_reconcile_retry(scope_id),
        }
    }

    /// 按绑定 key 精确投影重试目标：不按 scope 选兄弟绑定。
    fn project_reconcile_target(
        projection: &ProjectionState,
        pending_key: &str,
    ) -> Option<ExactRetryFacts> {
        projection
            .bindings
            .get(pending_key)
            .map(|bound| ExactRetryFacts {
                target: ReconcileTarget {
                    pending_key: pending_key.to_owned(),
                    scope_id: bound.scope_id.clone(),
                    agent_id: bound.binding.instance.agent_id.clone(),
                    instance_generation: bound.binding.instance.generation.clone(),
                    compatibility_epoch: bound.evidence.compatibility_epoch,
                },
                state: bound.evidence.state,
                collecting: bound.collecting,
                target_id: bound.target_id.clone(),
                installation_id: bound.installation_id.clone(),
                consent_revision: bound.consent_revision,
                binding: bound.binding.clone(),
            })
    }

    /// scope 内全部绑定的锁内快照：只克隆身份与证据，不做 OS 采样。
    /// 按 key 排序，保证两次快照可逐项对齐。
    fn scope_binding_snapshot(
        projection: &ProjectionState,
        scope_id: &str,
    ) -> Vec<ScopeBindingFact> {
        let mut facts: Vec<ScopeBindingFact> = projection
            .bindings
            .iter()
            .filter(|(_, bound)| bound.scope_id == scope_id)
            .map(|(key, bound)| ScopeBindingFact {
                key: key.clone(),
                target: ReconcileTarget {
                    pending_key: key.clone(),
                    scope_id: bound.scope_id.clone(),
                    agent_id: bound.binding.instance.agent_id.clone(),
                    instance_generation: bound.binding.instance.generation.clone(),
                    compatibility_epoch: bound.evidence.compatibility_epoch,
                },
                state: bound.evidence.state,
                collecting: bound.collecting,
                binding: bound.binding.clone(),
            })
            .collect();
        facts.sort_by(|a, b| a.key.cmp(&b.key));
        facts
    }

    /// 原实例当前性的三态判定：直接复用 `ObservationBinding::current_validity`
    /// （writer store / watcher 锁暂忙 → Busy，确实换代或退出 → Invalid）。
    ///
    /// 旧实现用 `is_current()` + `watcher.try_lock()` 反推：writer store 锁暂忙
    /// 时 `is_current()` 为 false，而 watcher 未被占用，于是反推成「已失效」，
    /// 把仍在采集的 Conflict 候选误判为 NotCurrent 并清掉重试。
    fn binding_current_state(&self, binding: &ObservationBinding) -> BindingCurrentState {
        match binding.current_validity(&self.writers, &self.watcher) {
            BindingValidity::Valid => BindingCurrentState::Current,
            BindingValidity::Busy => BindingCurrentState::Busy,
            BindingValidity::Invalid => BindingCurrentState::NotCurrent,
        }
    }

    /// 首次冲突升级：按 scope 收集仍在采集且仍为当前实例（或锁暂忙）的 Conflict 绑定事实。
    ///
    /// 锁内只克隆绑定与所需证据；当前性判定（含进程 / 前台身份 OS 采样）在
    /// `projection` 锁外做，避免把 OS 采样时间算进投影锁持有时间。
    fn reconcile_candidates_for_scope(
        &self,
        scope_id: &str,
    ) -> Vec<(
        String,
        ReconcileTarget,
        BindingCompatibility,
        bool,
        BindingCurrentState,
    )> {
        let facts = {
            // 排队路径用阻塞取：投影锁暂忙时不能把候选当成「没有冲突」。
            let projection = self.projection.lock();
            Self::scope_binding_snapshot(&projection, scope_id)
        };
        facts
            .into_iter()
            .map(|fact| {
                let current = self.binding_current_state(&fact.binding);
                (fact.key, fact.target, fact.state, fact.collecting, current)
            })
            .collect()
    }

    fn reconcile_clock_now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = *self.reconcile_now.lock() {
            return now;
        }
        Instant::now()
    }

    /// 测试钩子：冻结重试时钟（`None` 恢复真实单调时钟）。
    #[cfg(test)]
    fn set_reconcile_clock(&self, now: Option<Instant>) {
        *self.reconcile_now.lock() = now;
    }

    /// 登记一条待重试事实（有界）。绑定已消失 / 已恢复 / 不再采集 / 实例已退出时
    /// 直接丢弃（不伪造死实例的持久 NeedsReconcile，也不放行自动写入）；
    /// 同 scope 多个 Conflict 绑定按 scope 级目标保守排队（不猜兄弟）。
    fn queue_reconcile_retry(&self, scope_id: &str) {
        let candidates: Vec<_> = self
            .reconcile_candidates_for_scope(scope_id)
            .into_iter()
            .filter(|(_, _, state, collecting, current)| {
                *state == BindingCompatibility::Conflict
                    && *collecting
                    && *current != BindingCurrentState::NotCurrent
            })
            .collect();
        let now = self.reconcile_clock_now();
        let goal = match candidates.as_slice() {
            [] => {
                self.reconcile_retries.lock().remove(scope_id);
                return;
            }
            [(_, target, _, _, _)] => ReconcileGoal::Exact(target.clone()),
            _ => {
                // 同 scope 多个绑定共享身份锚；锚不一致说明连身份都不可归因，
                // 只作废并计数（仍不猜兄弟）。
                let first = &candidates[0].1;
                if candidates.iter().any(|(_, target, _, _, _)| {
                    target.agent_id != first.agent_id
                        || target.instance_generation != first.instance_generation
                }) {
                    self.reconcile_retry_stale.fetch_add(1, Ordering::Relaxed);
                    self.reconcile_retries.lock().remove(scope_id);
                    return;
                }
                ReconcileGoal::ScopeConflict(ScopeConflictAnchor {
                    scope_id: scope_id.to_owned(),
                    agent_id: first.agent_id.clone(),
                    instance_generation: first.instance_generation.clone(),
                })
            }
        };
        self.retain_reconcile_retry(ReconcileRetry {
            scope_id: scope_id.to_owned(),
            goal,
            attempts: 0,
            not_before: now,
        });
    }

    /// 保留一条重试事实：已有候选只按尝试次数取更“新”的一条；容量满时
    /// 不静默丢弃 —— 计 exhausted 并保留精确目标（或 scope）的 deny / degraded。
    fn retain_reconcile_retry(&self, retry: ReconcileRetry) {
        let drained = retry.clone();
        let capacity_full = {
            let mut retries = self.reconcile_retries.lock();
            if let Some(existing) = retries.get_mut(&retry.scope_id) {
                if retry.attempts > existing.attempts {
                    *existing = retry;
                }
                return;
            }
            if retries.len() >= QUEUE_LIMIT {
                true
            } else {
                retries.insert(retry.scope_id.clone(), retry);
                false
            }
        };
        if capacity_full {
            self.give_up_reconcile_retry(&drained.scope_id, &drained.goal);
        }
    }

    /// 重试耗尽 / 容量丢弃：保留内存 Conflict（自动写入继续被拒）与 degraded
    /// 事实，只记零正文计数；不伪造已持久落盘。
    fn give_up_reconcile_retry(&self, scope_id: &str, goal: &ReconcileGoal) {
        self.reconcile_retry_exhausted
            .fetch_add(1, Ordering::Relaxed);
        // 不持重试锁取投影锁：避免锁序反转。
        self.reconcile_retries.lock().remove(scope_id);
        match goal {
            ReconcileGoal::Exact(target) => self.mark_degraded(&target.pending_key),
            ReconcileGoal::ScopeConflict(anchor) => {
                // 歧义目标没有唯一 key：只给仍处于 Conflict 且符合原身份锚的收集绑定
                // 标 degraded，健康兄弟或已恢复绑定不受粘性降级污染。
                let keys: Vec<String> = {
                    let projection = self.projection.lock();
                    projection
                        .bindings
                        .iter()
                        .filter(|(_, bound)| {
                            bound.scope_id == anchor.scope_id
                                && bound.collecting
                                && bound.evidence.state == BindingCompatibility::Conflict
                                && bound.binding.instance.agent_id == anchor.agent_id
                                && bound.binding.instance.generation == anchor.instance_generation
                        })
                        .map(|(key, _)| key.clone())
                        .collect()
                };
                for key in keys {
                    self.mark_degraded(&key);
                }
            }
        }
    }

    /// scope 级目标的复核：原 scope 仍由同一 agent / 代号的收集中的真实
    /// Conflict 且仍为当前实例支撑，且没有被替换成别的身份。
    ///
    /// 两段式：锁内取候选快照 → 锁外判当前性（OS 采样）→ 落盘前再复核同一批
    /// 绑定事实。身份被替换仍判 Cleared；任一 Busy 优先于 StillConflicted。
    fn scope_conflict_lookup(&self, anchor: &ScopeConflictAnchor) -> ReconcileVerification {
        let facts = {
            let Some(projection) = self.projection.try_lock() else {
                return ReconcileVerification::Busy;
            };
            let facts = Self::scope_binding_snapshot(&projection, &anchor.scope_id);
            drop(projection);
            facts
        };
        if facts.iter().any(|fact| {
            fact.target.agent_id != anchor.agent_id
                || fact.target.instance_generation != anchor.instance_generation
        }) {
            // 原身份被替换：迟到候选不得作用新绑定 / 新代际。
            return ReconcileVerification::Cleared;
        }
        let candidates: Vec<&ScopeBindingFact> = facts
            .iter()
            .filter(|fact| fact.collecting && fact.state == BindingCompatibility::Conflict)
            .collect();
        if candidates.is_empty() {
            return ReconcileVerification::Cleared;
        }
        let mut conflicted = false;
        let mut saw_busy = false;
        for fact in &candidates {
            match self.binding_current_state(&fact.binding) {
                BindingCurrentState::Current => conflicted = true,
                BindingCurrentState::Busy => saw_busy = true,
                BindingCurrentState::NotCurrent => {}
            }
        }
        // 采样窗口：事实可能在此期间变化，落盘前必须再复核。
        #[cfg(test)]
        self.probe(CandidateProbe::AfterReconcileSampling);
        if saw_busy {
            ReconcileVerification::Busy
        } else if conflicted {
            self.recheck_scope_candidates(anchor, &candidates)
        } else {
            ReconcileVerification::Cleared
        }
    }

    /// scope 级目标的落盘前复核：原身份锚与 Conflict / 采集候选必须仍是
    /// 同一批绑定事实。集合或身份发生无法安全解释的代际变化时按 Busy 保留
    /// 候选（下一轮基于新快照复核）；明确已恢复 / 无冲突才判 Cleared。
    fn recheck_scope_candidates(
        &self,
        anchor: &ScopeConflictAnchor,
        candidates: &[&ScopeBindingFact],
    ) -> ReconcileVerification {
        let facts = {
            let Some(projection) = self.projection.try_lock() else {
                return ReconcileVerification::Busy;
            };
            let facts = Self::scope_binding_snapshot(&projection, &anchor.scope_id);
            drop(projection);
            facts
        };
        if facts.iter().any(|fact| {
            fact.target.agent_id != anchor.agent_id
                || fact.target.instance_generation != anchor.instance_generation
        }) {
            // 原身份被替换：迟到候选不得作用新绑定 / 新代际。
            return ReconcileVerification::Cleared;
        }
        let current: Vec<&ScopeBindingFact> = facts
            .iter()
            .filter(|fact| fact.collecting && fact.state == BindingCompatibility::Conflict)
            .collect();
        if current.is_empty() {
            // 明确已恢复 / 无冲突。
            return ReconcileVerification::Cleared;
        }
        if current.len() != candidates.len() {
            // 候选集合发生代际变化：判不出是否仍是原事实，按暂忙保留候选。
            return ReconcileVerification::Busy;
        }
        for (now, before) in current.iter().zip(candidates) {
            if now.key != before.key
                || now.target.compatibility_epoch != before.target.compatibility_epoch
                || !now.binding.same_target(&before.binding)
            {
                // 同一批里换了绑定事实：无法安全解释，按暂忙保留候选。
                return ReconcileVerification::Busy;
            }
        }
        ReconcileVerification::StillConflicted
    }

    /// 精确目标的复核：两段式 —— 锁内取事实快照 → 锁外判当前性 → 落盘前再
    /// 复核同一份事实。落盘前的复核保证迟到旧重试不会按采样时的旧事实写入
    /// 持久冲突（换代 / 换绑 / 已恢复 / 改 collecting / 推进 compatibility
    /// epoch 都必须被看见）。
    fn exact_reconcile_verification(&self, target: &ReconcileTarget) -> ReconcileVerification {
        let facts = {
            let Some(projection) = self.projection.try_lock() else {
                return ReconcileVerification::Busy;
            };
            match Self::project_reconcile_target(&projection, &target.pending_key) {
                Some(facts) => facts,
                None => return ReconcileVerification::Cleared,
            }
        };
        let binding_current = self.binding_current_state(&facts.binding);
        // 采样窗口：事实可能在此期间变化，落盘前必须再复核。
        #[cfg(test)]
        self.probe(CandidateProbe::AfterReconcileSampling);
        if facts.target != *target
            || facts.state != BindingCompatibility::Conflict
            || !facts.collecting
            || binding_current == BindingCurrentState::NotCurrent
        {
            // 换代 / 换绑 / 已恢复 / 改了 scope / 实例已退出：迟到旧重试
            // 不得再写持久冲突（内存 Conflict 仍继续拒写）。
            ReconcileVerification::Cleared
        } else if binding_current == BindingCurrentState::Busy {
            ReconcileVerification::Busy
        } else {
            self.recheck_exact_facts(&facts)
        }
    }

    /// 精确目标的落盘前复核：原 `pending_key` 必须仍是同一绑定事实。
    /// 锁暂忙按 Busy 保留候选；明确消失 / 恢复 / 替换判 Cleared。
    fn recheck_exact_facts(&self, facts: &ExactRetryFacts) -> ReconcileVerification {
        let bound = {
            let Some(projection) = self.projection.try_lock() else {
                return ReconcileVerification::Busy;
            };
            let bound = projection.bindings.get(&facts.target.pending_key).cloned();
            drop(projection);
            bound
        };
        let Some(bound) = bound else {
            // 原绑定已消失：迟到重试不得凭旧快照写入。
            return ReconcileVerification::Cleared;
        };
        if bound.scope_id != facts.target.scope_id
            || bound.binding.instance.agent_id != facts.target.agent_id
            || bound.binding.instance.generation != facts.target.instance_generation
            || bound.evidence.compatibility_epoch != facts.target.compatibility_epoch
            || bound.evidence.state != BindingCompatibility::Conflict
            || !bound.collecting
            || bound.target_id != facts.target_id
            || bound.installation_id != facts.installation_id
            || bound.consent_revision != facts.consent_revision
            || !bound.binding.same_target(&facts.binding)
        {
            // 换代 / 换绑 / 已恢复 / 改了 scope / 改了采集态 / 换了安装身份：
            // 迟到旧重试不得再写持久冲突。
            return ReconcileVerification::Cleared;
        }
        ReconcileVerification::StillConflicted
    }

    /// 有界重试（退避 + 复核）。正常路径按 `pending_key` 精确取原绑定并复核
    /// scope / agent / 实例代号 / compatibility epoch / Conflict / collecting /
    /// 当前活跃性；歧义路径按 scope + 原身份锚复核后再持久 scope 级冲突。
    /// 投影、写域 / watcher 或 fence 暂忙都不是失效证据。
    fn retry_reconcile_candidates(&self) {
        let now = self.reconcile_clock_now();
        let drained: Vec<ReconcileRetry> = {
            let mut retries = self.reconcile_retries.lock();
            let keys = retries.keys().cloned().collect::<Vec<_>>();
            keys.into_iter()
                .filter_map(|key| retries.remove(&key))
                .collect()
        };
        for retry in drained {
            if self.stopping.load(Ordering::SeqCst) {
                continue;
            }
            if now < retry.not_before {
                // 退避窗口未到：原样保留，不消耗尝试次数。
                self.retain_reconcile_retry(retry);
                continue;
            }
            let verified = match &retry.goal {
                ReconcileGoal::Exact(target) => self.exact_reconcile_verification(target),
                ReconcileGoal::ScopeConflict(anchor) => self.scope_conflict_lookup(anchor),
            };
            match verified {
                ReconcileVerification::Busy => {
                    // 投影 / 写域 / watcher 暂忙不是失效证据：保留候选与退避位置。
                    self.retain_reconcile_retry(retry);
                }
                ReconcileVerification::Cleared => {
                    self.reconcile_retry_stale.fetch_add(1, Ordering::Relaxed);
                }
                ReconcileVerification::StillConflicted => {
                    match self
                        .fence
                        .require_reconcile(&retry.scope_id, FenceReason::ObservationUnknown)
                    {
                        Ok(_) | Err(FenceError::Unregistered) => {}
                        Err(_) => {
                            let attempts = retry.attempts.saturating_add(1);
                            if attempts >= RECONCILE_RETRY_LIMIT {
                                self.give_up_reconcile_retry(&retry.scope_id, &retry.goal);
                            } else {
                                self.retain_reconcile_retry(ReconcileRetry {
                                    attempts,
                                    not_before: now + reconcile_backoff(attempts),
                                    ..retry
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    /// 管理写入口必须先调用；旧事件立即失去发布资格，卸载不清除已暂停 scope。
    pub(crate) fn invalidate_agent(&self, agent_id: &str) {
        let source = self.begin_feed_source_update();
        self.consents.write().retain(|c| c.agent_id != agent_id);
        self.recovery_candidates
            .lock()
            .retain(|_, candidate| candidate.message.agent_id != agent_id);
        // 管理写入口撤销该 agent 的待重试事实：重试时的事实核对也会拒绝，
        // 这里直接丢弃以免留下无主的旧候选。
        self.reconcile_retries
            .lock()
            .retain(|_, retry| match &retry.goal {
                ReconcileGoal::Exact(target) => target.agent_id != agent_id,
                ReconcileGoal::ScopeConflict(anchor) => anchor.agent_id != agent_id,
            });
        let mut projection = self.projection_update();
        let epoch = projection
            .collection_epochs
            .entry(agent_id.to_owned())
            .or_default();
        *epoch = epoch.saturating_add(1);
        let keys: Vec<_> = projection
            .bindings
            .iter()
            .filter(|(_, b)| b.binding.instance.agent_id == agent_id)
            .map(|(k, _)| k.clone())
            .collect();
        for key in &keys {
            if let Some(bound) = projection.bindings.get_mut(key) {
                bound.evidence = BindingCompatibilityEvidence::checking(
                    bound.evidence.compatibility_epoch.saturating_add(1),
                    Instant::now(),
                    bound.evidence.known_origin,
                    bound.evidence.executable_stamp.clone(),
                );
            }
            projection.registry.reset_capability_evidence(key);
        }
        for key in keys {
            if let Some(mut view) = projection.registry.snapshot(&key, now_ms()) {
                view.activity = observation::NativeActivity::Unknown;
                view.observation_health = observation::ObservationHealth::Unbound;
                view.background_completeness = observation::BackgroundCompleteness::Unknown;
                for request in &mut view.pending_requests {
                    if request.state != observation::PendingState::Resolved {
                        request.state = observation::PendingState::Unknown;
                    }
                }
                if let Some(bound) = projection.bindings.get_mut(&key) {
                    bound.recovery_view = view;
                }
            }
            if let Some(bound) = projection.bindings.get_mut(&key) {
                bound.collecting = false;
            }
            projection.registry.retire(&key, now_ms());
        }
        drop(projection);
        // 管理写入口：已签发的自动写票也必须立即失效，而不只是新调用被拒。
        self.writers.invalidate_observation_publication();
        if let Some(source) = source {
            source.finish(Vec::new());
        }
    }

    /// 禁用感知后回收该 agent 已停止采集的 open scope。
    ///
    /// 只在原 `PaneWriteDomain` 的独占租约内退休；域被占用或存在在途 OS 写
    /// 时保留记录并跳过，不阻塞禁用，也不影响手工终端。
    pub(crate) fn retire_agent_open_scopes(&self, agent_id: &str) -> usize {
        // 先在投影锁内取快照，再在锁外等待写域；不得持投影锁阻塞写路径。
        let candidates: Vec<(String, String, Arc<PaneWriteDomain>)> = {
            let projection = self.projection.lock();
            projection
                .bindings
                .iter()
                .filter(|(_, bound)| {
                    bound.binding.instance.agent_id == agent_id && !bound.collecting
                })
                .map(|(key, bound)| {
                    (
                        key.clone(),
                        bound.scope_id.clone(),
                        bound.binding.write_domain().clone(),
                    )
                })
                .collect()
        };
        let mut retired = 0usize;
        // 整轮共享一个期限：写域等待不会随 scope 数量线性放大。
        let deadline = Instant::now() + RETIRE_DOMAIN_BUDGET;
        for (key, scope_id, domain) in candidates {
            // 只有当前仍是 open 的 scope 可退休；paused / needs_reconcile 永不退休。
            let Some(snapshot) = self
                .fence
                .snapshots()
                .into_iter()
                .find(|scope| scope.scope_id == scope_id)
            else {
                continue;
            };
            if snapshot.state != observation::AutomationScopeState::Open {
                continue;
            }
            let Ok(_guard) = domain.acquire_until(deadline) else {
                continue;
            };
            if self
                .fence
                .retire_open_checked(&scope_id, snapshot.revision, || {
                    self.scope_still_retirable(agent_id, &scope_id)
                })
                .is_ok()
            {
                let removed = {
                    let mut projection = self.projection_update();
                    let remove = projection
                        .bindings
                        .get(&key)
                        .is_some_and(|bound| !bound.collecting && bound.scope_id == scope_id);
                    if remove {
                        projection.bindings.remove(&key);
                        projection.degraded.remove(&key);
                    }
                    remove
                };
                if removed {
                    self.versions.lock().remove(&key);
                }
                retired += 1;
            }
        }
        retired
    }

    /// 退休的最终边界：scope 不能重新变成 collecting，也不能重新关联到活绑定。
    fn scope_still_retirable(&self, agent_id: &str, scope_id: &str) -> bool {
        if self
            .consents
            .read()
            .iter()
            .any(|consent| consent.agent_id == agent_id)
        {
            // 感知已重新启用：scope 重新有效，不得退休。
            return false;
        }
        let Some(projection) = self.projection.try_lock() else {
            return false;
        };
        !projection
            .bindings
            .values()
            .any(|bound| bound.scope_id == scope_id && bound.collecting)
    }

    pub(crate) fn refresh_consent(&self) -> Result<(), String> {
        let source = self.begin_feed_source_update();
        *self.catalog.write() = catalog::load_catalog();
        self.versions.lock().clear();
        let mut result = Err("observation_consent_unavailable".to_owned());
        self.writers.refresh_observation_required_agents(|| {
            let current = match load_enabled_consent(&self.root) {
                Ok(current) => current,
                Err(_) => {
                    self.consents.write().clear();
                    return Err(());
                }
            };
            let agents = current.iter().map(|c| c.agent_id.clone()).collect();
            *self.consents.write() = current;
            result = Ok(());
            Ok(agents)
        });
        if result.is_ok() {
            let consents = self.consents.read().clone();
            // 显式检测 / 启用 / 修复或外部清单变化：内存证据一律进入 Checking，
            // 由当前 epoch 的真实起点事件恢复；同时撤销旧自动写票。
            let mut projection = self.projection_update();
            let keys = projection
                .bindings
                .iter()
                .filter(|(_, bound)| bound.collecting)
                .map(|(key, _)| key.clone())
                .collect::<Vec<_>>();
            for key in keys {
                if let Some(bound) = projection.bindings.get_mut(&key) {
                    if consents.iter().any(|consent| {
                        consent.target_id == bound.target_id
                            && consent.agent_id == bound.binding.instance.agent_id
                            && consent.installation_id != bound.installation_id
                    }) {
                        bound.compatibility_reason = Some("observation_installation_replaced");
                    } else if consents.iter().any(|consent| {
                        consent.target_id == bound.target_id
                            && consent.agent_id == bound.binding.instance.agent_id
                            && consent.installation_id == bound.installation_id
                    }) {
                        bound.compatibility_reason = None;
                    }
                    bound.evidence = BindingCompatibilityEvidence::checking(
                        bound.evidence.compatibility_epoch.saturating_add(1),
                        Instant::now(),
                        bound.evidence.known_origin,
                        bound.evidence.executable_stamp.clone(),
                    );
                }
                projection.registry.reset_capability_evidence(&key);
            }
            drop(projection);
            self.writers.invalidate_observation_publication();
        }
        if let Some(source) = source {
            source.finish(Vec::new());
        }
        result
    }

    /// 只读展示摘要：锁内只克隆候选与生成快照所需的 registry / native 数据；
    /// 进程 / 前台身份采样与 writer / watcher 当前性判定一律在 `projection`
    /// 锁外做。
    ///
    /// 当前性按三态处理：Valid 保留；**Busy 也保留既有显示事实** —— 暂忙不是
    /// 消失，不能把仍在运行的实例临时从 IPC / peer 摘要里隐藏；只有 Invalid
    /// （确实换代 / 已退出）才过滤。collecting / scope Open 的原有可见性规则、
    /// recovery_view、compatibility、installation reason 等保持不变。
    ///
    /// 本摘要是**展示面**：不产生任何执行许可、任务验收或 Claim 释放。
    pub(crate) fn snapshot(&self, agent_id: &str) -> Vec<ObservationInstanceSnapshot> {
        let scopes = self.fence.snapshots();
        let consents = self.consents.read().clone();
        // watcher 的暂时未知/换前台不是原 CLI 退出的正证据；只复验原绑定，不丢恢复锚。
        let candidates: Vec<SnapshotCandidate> = {
            let projection = self.projection.lock();
            projection
                .bindings
                .iter()
                .filter(|(_, b)| b.binding.instance.agent_id == agent_id)
                .filter_map(|(key, b)| {
                    let native_observation = if b.collecting {
                        projection.registry.snapshot(key, now_ms())?
                    } else {
                        b.recovery_view.clone()
                    };
                    Some(SnapshotCandidate {
                        binding: b.binding.clone(),
                        target_id: b.target_id.clone(),
                        installation_id: b.installation_id.clone(),
                        collecting: b.collecting,
                        scope_id: b.scope_id.clone(),
                        compatibility: b.evidence.state,
                        compatibility_epoch: b.evidence.compatibility_epoch,
                        compatibility_reason: b.compatibility_reason,
                        installed_version: b.installed_version.clone(),
                        native_observation,
                        consent_revision: b.consent_revision,
                        collection_epoch: projection.collection_epoch(agent_id),
                    })
                })
                .collect()
        };
        candidates
            .into_iter()
            .filter_map(|candidate| {
                let validity = candidate
                    .binding
                    .current_validity(&self.writers, &self.watcher);
                if validity == BindingValidity::Invalid {
                    return None;
                }
                let scope = scopes
                    .iter()
                    .find(|scope| scope.scope_id == candidate.scope_id)
                    .cloned();
                if !candidate.collecting
                    && scope
                        .as_ref()
                        .is_none_or(|scope| scope.state == observation::AutomationScopeState::Open)
                {
                    return None;
                }
                let consent_current = consents.iter().any(|consent| {
                    consent.is_v2()
                        && consent.agent_id == candidate.binding.instance.agent_id
                        && consent.target_id == candidate.target_id
                        && consent.installation_id == candidate.installation_id
                        && consent.revision == candidate.consent_revision
                });
                let native_anchor = candidate
                    .collection_epoch
                    .filter(|_| {
                        candidate.collecting
                            && validity == BindingValidity::Valid
                            && consent_current
                    })
                    .map(|collection_epoch| NativeObservationAnchor {
                        collector_epoch: self.epoch.clone(),
                        binding_epoch: candidate.binding.binding_epoch.clone(),
                        consent_revision: candidate.consent_revision,
                        collection_epoch,
                        compatibility_epoch: candidate.compatibility_epoch,
                    });
                Some(ObservationInstanceSnapshot {
                    tab_id: candidate.binding.instance.pane_id.clone(),
                    agent_id: agent_id.to_owned(),
                    generation: candidate.binding.instance.generation.clone(),
                    native_observation: candidate.native_observation,
                    automation_scope: scope,
                    compatibility: candidate.compatibility,
                    compatibility_epoch: candidate.compatibility_epoch,
                    compatibility_reason: candidate.compatibility_reason,
                    installed_version: candidate.installed_version,
                    writer_registration: candidate.binding.writer_registration.clone(),
                    native_anchor,
                    consent_current,
                })
            })
            .collect()
    }
    /// 未绑定事件与固定 normalize 拒绝共用这一个计数；不含任何正文。
    /// 持久 `needs_reconcile` 重试耗尽 / 容量丢弃次数（零正文诊断计数）。
    pub(crate) fn reconcile_retry_exhausted_events(&self) -> u64 {
        self.reconcile_retry_exhausted.load(Ordering::Relaxed)
    }

    /// 迟到重试在复核时发现目标 / 代号 / 兼容性事实已变的次数（零正文）。
    pub(crate) fn reconcile_retry_stale_events(&self) -> u64 {
        self.reconcile_retry_stale.load(Ordering::Relaxed)
    }

    pub(crate) fn unbound_events(&self) -> u64 {
        self.unbound.load(Ordering::Relaxed)
    }
    /// 仅因采集 / compatibility epoch 过期而被拒绝的旧事件；不属于通道降级。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn compatibility_rejected_events(&self) -> u64 {
        self.compatibility_rejected.load(Ordering::Relaxed)
    }
    /// 结构可读但字段非法的局部能力拒绝；与 unbound / compatibility 分开计数。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn capability_rejected_events(&self) -> u64 {
        self.capability_rejected.load(Ordering::Relaxed)
    }
    /// 用户成功显式 resume 后只补 known_origin：兼容性仍保持 Checking，
    /// 必须等当前 epoch 的新鲜白名单事件才能恢复 Stable；绝不直接放行。
    pub(crate) fn note_explicit_resume(
        &self,
        scope_id: &str,
        tab_id: &str,
        generation: &str,
    ) -> bool {
        let mut projection = self.projection_update();
        let Some(bound) = projection.bindings.values_mut().find(|bound| {
            bound.scope_id == scope_id
                && bound.collecting
                && bound.binding.instance.pane_id == tab_id
                && bound.binding.instance.generation == generation
        }) else {
            return false;
        };
        bound.evidence.known_origin = true;
        if bound.evidence.state != BindingCompatibility::Stable {
            bound.evidence.state = BindingCompatibility::Checking;
        }
        true
    }

    pub(crate) fn verify_scope_binding(
        &self,
        scope_id: &str,
        tab_id: &str,
        generation: &str,
    ) -> bool {
        self.projection.lock().bindings.values().any(|bound| {
            bound.scope_id == scope_id
                && bound.binding.instance.pane_id == tab_id
                && bound.binding.instance.generation == generation
                && bound.binding.is_current(&self.writers, &self.watcher)
        })
    }
    pub(crate) fn verify_target_binding(
        &self,
        tab_id: &str,
        generation: &str,
        writer_registration: &str,
    ) -> bool {
        self.projection.try_lock().is_some_and(|projection| {
            let mut matched_stable = false;
            for bound in projection.bindings.values() {
                if bound.collecting
                    && bound.binding.instance.pane_id == tab_id
                    && bound.binding.instance.generation == generation
                    && bound.binding.writer_registration == writer_registration
                    && bound.binding.is_current(&self.writers, &self.watcher)
                {
                    if bound.evidence.state != BindingCompatibility::Stable {
                        return false;
                    }
                    matched_stable = true;
                }
            }
            matched_stable
        })
    }
    pub(crate) fn channel_available(&self) -> bool {
        self.available.load(Ordering::SeqCst) && !self.stopping.load(Ordering::SeqCst)
    }
    #[cfg(all(target_os = "macos", feature = "isolated-test"))]
    pub(crate) fn isolated_socket(&self, run_root: &std::path::Path) -> Option<(PathBuf, String)> {
        if !self.channel_available()
            || self.consents.read().is_empty()
            || self.root.canonicalize().ok()? != run_root.join("home/.kaya").canonicalize().ok()?
        {
            return None;
        }
        let path = transport::verified_owned_socket_path(
            self.endpoint_descriptor.as_ref()?,
            &self.root.join("agent-observation"),
            &self.epoch,
        )?;
        Some((path, self.epoch.clone()))
    }
    pub(crate) fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.available.store(false, Ordering::SeqCst);
        self.consents.write().clear();
    }
}
impl Drop for ObservationCollector {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use kaya_core::{
        agents::{
            instance,
            state_registry::{
                new_agent_state_registry, reconcile_observed_instance, seed, AgentRunState,
            },
        },
        pty::{
            pane_writer::PaneWriteDomain,
            session::SharedWriter,
            writer_store::{dup_master_fd, dup_master_fd_for_shell, WriterEntry},
        },
    };
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::io::{BufRead, BufReader};

    #[test]
    fn failed_mutation_same_consent_rebinds_new_epoch_and_preserves_paused_scope() {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "/bin/sleep 10 & echo $!; wait"]);
        let mut child = pair.slave.spawn_command(command).unwrap();
        let shell_pid = child.process_id();
        drop(pair.slave);
        let mut line = String::new();
        BufReader::new(pair.master.try_clone_reader().unwrap())
            .read_line(&mut line)
            .unwrap();
        let helper = native::sample_process(line.trim().parse().unwrap())
            .unwrap()
            .identity;
        struct KillNative(native::NativeProcessIdentity);
        impl Drop for KillNative {
            fn drop(&mut self) {
                if native::sample_process(self.0.pid).map(|p| p.identity) == Some(self.0) {
                    unsafe {
                        libc::kill(self.0.pid as i32, libc::SIGTERM);
                    }
                }
            }
        }
        let helper_cleanup = KillNative(helper);
        let writers = TerminalWriterStore::new();
        let domain = PaneWriteDomain::new();
        let writer: SharedWriter =
            Arc::new(parking_lot::Mutex::new(pair.master.take_writer().unwrap()));
        writers.insert(
            "pane".into(),
            WriterEntry {
                writer: writer.clone(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dup_master_fd_for_shell(&*pair.master, shell_pid).unwrap(),
                domain: domain.clone(),
            },
        );
        let foreground =
            instance::foreground_instance_for_fd(&dup_master_fd(&*pair.master).unwrap()).unwrap();
        let generation = foreground.generation();
        let watcher = new_agent_state_registry();
        seed(
            &watcher,
            "pane",
            "codex",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&watcher, "pane", "codex", Some(&generation));
        let mut catalog = catalog::load_catalog_from(None);
        for entry in &mut catalog.agents {
            entry.collaborative = entry.id == "codex";
            if entry.id == "codex" {
                entry.detect.command = "sh".into();
            }
        }
        let binding = capture_binding(
            helper,
            "codex",
            "device",
            &writers,
            &watcher,
            &catalog,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let fence = Arc::new(AutomaticContinuationFence::load(
            temp.path().join("scopes.json"),
            "epoch",
        ));
        let scope = fence
            .register(
                ScopeIdentity::new(
                    "device",
                    "boot",
                    "install",
                    binding.cli_identity.pid,
                    binding.cli_identity.started_at,
                    "pane",
                    &generation,
                    &binding.writer_registration,
                    &binding.writer_registration,
                )
                .unwrap(),
                InitialScopeState::Open,
            )
            .unwrap();
        let paused = fence
            .pause(&scope.scope_id, FenceReason::NativeInterrupt)
            .unwrap();
        let key = binding_key(&binding, "install", 1, 0);
        let mut registry = AgentObservationRegistry::new();
        registry.register_binding(&key, "codex", now_ms()).unwrap();
        for event in ["UserPromptSubmit", "Stop"] {
            registry
                .observe(
                    &key,
                    observation::normalize("codex", observation::adapters::ADAPTER_SCHEMA_V2, &serde_json::json!({
                        "hook_event_name": event, "session_id": "old-session", "turn_id": "old-turn"
                    })).unwrap(),
                    now_ms(),
                )
                .unwrap();
        }
        let recovery_view = registry.snapshot(&key, now_ms()).unwrap();
        assert_eq!(
            recovery_view.last_turn_observation,
            observation::TurnObservation::StopCandidate
        );
        let consent = ObservationConsent {
            installation_id: "install".into(),
            target_id: "target".into(),
            agent_id: "codex".into(),
            agent_version: "0.166.0".into(),
            adapter_schema: observation::adapters::ADAPTER_SCHEMA_V2,
            contract_revision: observation::adapters::EVENT_CONTRACT_REVISION,
            revision: 1,
            helper_path: temp.path().join("helper"),
            helper_sha256: {
                std::fs::write(temp.path().join("helper"), b"kaya-agent-observer-fixture").unwrap();
                evidence_hash(&std::fs::read(temp.path().join("helper")).unwrap())
            },
        };
        let installations = temp.path().join("agent-observation/installations");
        std::fs::create_dir_all(&installations).unwrap();
        std::fs::write(
            installations.join("target.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema": 2, "config_path": temp.path().join("hooks.json"), "consent": consent,
                "enabled": true, "conflict": false, "entries": [], "artifact": null, "pending": null
            }))
            .unwrap(),
        )
        .unwrap();
        // 控制 manifest 与真实 installer 一样使用 0600，避免被权限闸正确拒绝。
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                installations.join("target.json"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        assert_eq!(load_enabled_consent(temp.path()).unwrap().len(), 1);
        let captured_binding = binding.clone();
        let service = ObservationCollector {
            #[cfg(all(target_os = "macos", feature = "isolated-test"))]
            endpoint_descriptor: None,
            root: temp.path().to_owned(),
            device_id: "device".into(),
            epoch: "epoch".into(),
            boot: "boot".into(),
            process_started_at: 1,
            writers: writers.clone(),
            watcher,
            fence: fence.clone(),
            catalog: parking_lot::RwLock::new(catalog),
            consents: parking_lot::RwLock::new(vec![consent.clone()]),
            projection: parking_lot::Mutex::new(ProjectionState {
                registry,
                bindings: HashMap::from([(
                    key.clone(),
                    BoundInstance {
                        binding,
                        installation_id: "install".into(),
                        installed_version: consent.agent_version.clone(),
                        consent_revision: 1,
                        scope_id: scope.scope_id.clone(),
                        collecting: true,
                        recovery_view,
                        evidence: BindingCompatibilityEvidence::stable(true, None),
                        target_id: consent.target_id.clone(),
                        config: {
                            let cache = IntegrityCache::new();
                            let mut budget = EvidenceBudget::new(EVIDENCE_BUDGET_BYTES);
                            match read_installation_evidence(
                                temp.path(),
                                "target",
                                "install",
                                "codex",
                                &cache,
                                &mut budget,
                            ) {
                                EvidenceRead::Intact(evidence) => evidence,
                                other => panic!("测试清单必须可读: {other:?}"),
                            }
                        },
                        compatibility_reason: None,
                    },
                )]),
                degraded: HashSet::new(),
                collection_epochs: HashMap::new(),
                feed: None,
            }),
            pending: parking_lot::Mutex::new(HashMap::new()),
            recovery_candidates: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retries: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retry_exhausted: AtomicU64::new(0),
            reconcile_retry_stale: AtomicU64::new(0),
            unbound: AtomicU64::new(0),
            compatibility_rejected: AtomicU64::new(0),
            capability_rejected: AtomicU64::new(0),
            available: AtomicBool::new(true),
            stopping: AtomicBool::new(false),
            active_connections: AtomicUsize::new(0),
            versions: parking_lot::Mutex::new(HashMap::new()),
            integrity_cache: IntegrityCache::new(),
            last_scan_ms: AtomicU64::new(0),
            probe: parking_lot::Mutex::new(None),
            reconcile_now: parking_lot::Mutex::new(None),
            evidence_reads: AtomicUsize::new(0),
        };
        service.invalidate_agent("codex");
        assert_eq!(service.retire_agent_open_scopes("codex"), 0);
        assert!(service.projection.lock().bindings.contains_key(&key));
        let views = service.snapshot("codex");
        assert_eq!(views.len(), 1);
        assert_eq!(
            views[0].native_observation.observation_health,
            observation::ObservationHealth::Unbound
        );
        assert_eq!(
            views[0].automation_scope.as_ref().unwrap().state,
            observation::AutomationScopeState::Paused
        );
        assert!(service.verify_scope_binding(&scope.scope_id, "pane", &generation));
        assert!(!service.verify_target_binding("pane", &generation, domain.registration_id()));
        assert!(!service.projection.lock().bindings[&key].collecting);
        // 模拟 stale revision / 外部冲突：管理操作未改变磁盘同意，刷新还是 revision=1。
        service.refresh_consent().unwrap();
        let event = observation::normalize("codex", observation::adapters::ADAPTER_SCHEMA_V2, &serde_json::json!({
            "hook_event_name": "UserPromptSubmit", "session_id": "fresh-session", "turn_id": "fresh-turn"
        })).unwrap();
        let message = transport::WireMessage {
            schema_version: transport::WIRE_SCHEMA_VERSION,
            collector_epoch: "epoch".into(),
            installation_id: "install".into(),
            consent_revision: 1,
            agent_id: "codex".into(),
            adapter_schema: observation::adapters::ADAPTER_SCHEMA_V2,
            contract_revision: observation::adapters::EVENT_CONTRACT_REVISION,
            event: Some(serde_json::to_value(&event).unwrap()),
            rejection: None,
        };
        let old_candidate = Candidate {
            binding: captured_binding.clone(),
            message: message.clone(),
            event: event.clone(),
            pending_key: key.clone(),
            collection_epoch: 0,
            compatibility_epoch: 0,
            validity: CandidateValidity::Valid,
        };
        assert!(service.consent_current(&message));
        assert!(matches!(
            service.candidate_epoch_current(&old_candidate),
            CandidateEpoch::Stale
        ));
        assert!(matches!(
            service.process_candidate_inner(&old_candidate),
            CandidateOutcome::Stale
        ));
        let new_epoch = service.projection.lock().collection_epoch("codex").unwrap();
        let new_key = binding_key(&captured_binding, "install", 1, new_epoch);
        assert_ne!(new_key, key);
        let mut fresh_binding = captured_binding;
        fresh_binding.captured_at = Instant::now();
        // 版本核验已有独立测试；本例固定已核验的同一可执行文件 stamp，不运行 CLI。
        let invocation = fresh_binding.version_invocation.as_ref().unwrap();
        let stamps = std::iter::once(&invocation.executable)
            .chain(invocation.script.iter())
            .map(|path| {
                let metadata = std::fs::metadata(path).unwrap();
                ExecutableStamp {
                    path: path.clone(),
                    len: metadata.len(),
                    modified: metadata.modified().unwrap(),
                }
            })
            .collect();
        service
            .versions
            .lock()
            .insert(new_key.clone(), (stamps, Some("0.166.0".into())));
        let fresh_candidate = Candidate {
            binding: fresh_binding,
            message,
            event,
            pending_key: new_key.clone(),
            collection_epoch: new_epoch,
            compatibility_epoch: 0,
            validity: CandidateValidity::Valid,
        };
        assert!(matches!(
            service.candidate_epoch_current(&fresh_candidate),
            CandidateEpoch::Current
        ));
        assert!(matches!(
            service.process_candidate_inner(&fresh_candidate),
            CandidateOutcome::Published
        ));
        assert!(!service.projection.lock().bindings.contains_key(&key));
        let views = service.snapshot("codex");
        assert_eq!(views.len(), 1);
        assert_eq!(
            views[0].native_observation.activity,
            observation::NativeActivity::Unknown
        );
        // PromptSubmitted 只证明提交；缺少执行事件时不能宣称 Running。
        assert_eq!(
            views[0].native_observation.observation_health,
            observation::ObservationHealth::Observed
        );
        assert_eq!(
            views[0].native_observation.last_turn_observation,
            observation::TurnObservation::Unknown
        );
        let rebound = views[0].automation_scope.as_ref().unwrap();
        assert_eq!(rebound.scope_id, scope.scope_id);
        assert_eq!(rebound.state, observation::AutomationScopeState::Paused);
        assert_eq!(rebound.revision, paused.revision);
        // 再次撤销后仍只保留恢复锚，原本的精确身份恢复测试继续适用。
        service.invalidate_agent("codex");
        assert!(!service.projection.lock().bindings[&new_key].collecting);
        fence
            .resume_checked(&scope.scope_id, paused.revision, || {
                service.verify_scope_binding(&scope.scope_id, "pane", &generation)
            })
            .unwrap();
        assert!(service.snapshot("codex").is_empty());
        assert!(!service.verify_scope_binding(&scope.scope_id, "pane", "replaced-generation"));
        writers.remove("pane");
        assert!(!service.verify_scope_binding(&scope.scope_id, "pane", &generation));
        drop(service);
        drop(helper_cleanup);
        let _ = child.kill();
        drop(writer);
        drop(pair.master);
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(child.try_wait().unwrap().is_some());
    }
    #[test]
    fn busy_cold_interrupt_is_queued_then_registered_with_a_recovery_entry() {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "/bin/sleep 10 & echo $!; wait"]);
        let mut child = pair.slave.spawn_command(command).unwrap();
        let shell_pid = child.process_id();
        drop(pair.slave);
        let mut line = String::new();
        BufReader::new(pair.master.try_clone_reader().unwrap())
            .read_line(&mut line)
            .unwrap();
        let helper = native::sample_process(line.trim().parse().unwrap())
            .unwrap()
            .identity;
        struct KillNative(native::NativeProcessIdentity);
        impl Drop for KillNative {
            fn drop(&mut self) {
                if native::sample_process(self.0.pid).map(|p| p.identity) == Some(self.0) {
                    unsafe {
                        libc::kill(self.0.pid as i32, libc::SIGTERM);
                    }
                }
            }
        }
        let helper_cleanup = KillNative(helper);
        let writers = TerminalWriterStore::new();
        let domain = PaneWriteDomain::new();
        let writer: SharedWriter =
            Arc::new(parking_lot::Mutex::new(pair.master.take_writer().unwrap()));
        writers.insert(
            "pane".into(),
            WriterEntry {
                writer: writer.clone(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dup_master_fd_for_shell(&*pair.master, shell_pid).unwrap(),
                domain: domain.clone(),
            },
        );
        let foreground =
            instance::foreground_instance_for_fd(&dup_master_fd(&*pair.master).unwrap()).unwrap();
        let generation = foreground.generation();
        let watcher = new_agent_state_registry();
        seed(
            &watcher,
            "pane",
            "codex",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&watcher, "pane", "codex", Some(&generation));
        let mut catalog = catalog::load_catalog_from(None);
        for entry in &mut catalog.agents {
            entry.collaborative = entry.id == "codex";
            if entry.id == "codex" {
                entry.detect.command = "sh".into();
            }
        }
        let binding = capture_binding(
            helper,
            "codex",
            "device",
            &writers,
            &watcher,
            &catalog,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let fence = Arc::new(AutomaticContinuationFence::load(
            temp.path().join("scopes.json"),
            "epoch",
        ));
        let consent = ObservationConsent {
            installation_id: "install".into(),
            target_id: "target".into(),
            agent_id: "codex".into(),
            agent_version: "0.166.0".into(),
            adapter_schema: observation::adapters::ADAPTER_SCHEMA_V2,
            contract_revision: observation::adapters::EVENT_CONTRACT_REVISION,
            revision: 1,
            helper_path: temp.path().join("helper"),
            helper_sha256: {
                std::fs::write(temp.path().join("helper"), b"kaya-agent-observer-fixture").unwrap();
                evidence_hash(&std::fs::read(temp.path().join("helper")).unwrap())
            },
        };
        let installations = temp.path().join("agent-observation/installations");
        std::fs::create_dir_all(&installations).unwrap();
        std::fs::write(
            installations.join("target.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema": 2, "config_path": temp.path().join("hooks.json"), "consent": consent,
                "enabled": true, "conflict": false, "entries": [], "artifact": null, "pending": null
            }))
            .unwrap(),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                installations.join("target.json"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        let service = ObservationCollector {
            #[cfg(all(target_os = "macos", feature = "isolated-test"))]
            endpoint_descriptor: None,
            root: temp.path().to_owned(),
            device_id: "device".into(),
            epoch: "epoch".into(),
            boot: "boot".into(),
            process_started_at: 1,
            writers: writers.clone(),
            watcher,
            fence: fence.clone(),
            catalog: parking_lot::RwLock::new(catalog),
            consents: parking_lot::RwLock::new(vec![consent]),
            projection: parking_lot::Mutex::new(ProjectionState {
                registry: AgentObservationRegistry::new(),
                bindings: HashMap::new(),
                degraded: HashSet::new(),
                collection_epochs: HashMap::new(),
                feed: None,
            }),
            pending: parking_lot::Mutex::new(HashMap::new()),
            recovery_candidates: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retries: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retry_exhausted: AtomicU64::new(0),
            reconcile_retry_stale: AtomicU64::new(0),
            unbound: AtomicU64::new(0),
            compatibility_rejected: AtomicU64::new(0),
            capability_rejected: AtomicU64::new(0),
            available: AtomicBool::new(true),
            stopping: AtomicBool::new(false),
            active_connections: AtomicUsize::new(0),
            versions: parking_lot::Mutex::new(HashMap::new()),
            integrity_cache: IntegrityCache::new(),
            last_scan_ms: AtomicU64::new(0),
            probe: parking_lot::Mutex::new(None),
            reconcile_now: parking_lot::Mutex::new(None),
            evidence_reads: AtomicUsize::new(0),
        };
        let key = binding_key(&binding, "install", 1, 0);
        let invocation = binding.version_invocation.as_ref().unwrap();
        let stamps = std::iter::once(&invocation.executable)
            .chain(invocation.script.iter())
            .map(|path| {
                let metadata = std::fs::metadata(path).unwrap();
                ExecutableStamp {
                    path: path.clone(),
                    len: metadata.len(),
                    modified: metadata.modified().unwrap(),
                }
            })
            .collect();
        service
            .versions
            .lock()
            .insert(key.clone(), (stamps, Some("0.166.0".into())));
        let event = observation::normalize(
            "codex",
            observation::adapters::ADAPTER_SCHEMA_V2,
            &serde_json::json!({
                "hook_event_name": "Interrupt", "session_id": "cold-session", "turn_id": "cold-turn"
            }),
        )
        .unwrap();
        let message = transport::WireMessage {
            schema_version: transport::WIRE_SCHEMA_VERSION,
            collector_epoch: "epoch".into(),
            installation_id: "install".into(),
            consent_revision: 1,
            agent_id: "codex".into(),
            adapter_schema: observation::adapters::ADAPTER_SCHEMA_V2,
            contract_revision: observation::adapters::EVENT_CONTRACT_REVISION,
            event: Some(serde_json::to_value(&event).unwrap()),
            rejection: None,
        };

        let other_identity = ScopeIdentity::new(
            "device",
            "boot",
            "other-install",
            helper.pid,
            helper.started_at,
            "other-pane",
            "other-generation",
            "other-writer",
            "other-pty",
        )
        .unwrap();
        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let other_fence = fence.clone();
        let other_write = std::thread::spawn(move || {
            other_fence.register_checked(other_identity, InitialScopeState::Open, || {
                entered_sender.send(()).unwrap();
                release_receiver.recv().unwrap();
                true
            })
        });
        entered_receiver.recv().unwrap();

        let (sender, receiver) = mpsc::sync_channel(1);
        let queued = service.enqueue_candidate(
            binding,
            message,
            event,
            CandidateValidity::Valid,
            0,
            &sender,
        );
        release_sender.send(()).unwrap();
        let other_scope = other_write.join().unwrap().unwrap();
        let candidate = receiver.try_recv().ok();
        assert!(queued.is_some(), "暂忙中断必须保留已核验候选并入队");
        let candidate = candidate.expect("暂忙中断必须留在有界后台队列");

        fence.settle_rejected_candidates().unwrap();
        let remaining = fence.snapshots();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].scope_id, other_scope.scope_id);
        assert!(fence
            .check_for_target("pane", &generation, domain.registration_id())
            .is_err());

        let (resume_entered_sender, resume_entered_receiver) = mpsc::channel();
        let (resume_release_sender, resume_release_receiver) = mpsc::channel();
        let resume_release_receiver =
            Arc::new(std::sync::Mutex::new(Some(resume_release_receiver)));
        let competition_started = Arc::new(AtomicBool::new(false));
        let projection_started = Arc::new(AtomicBool::new(false));
        let busy_count = Arc::new(AtomicUsize::new(0));
        let projection_busy_count = Arc::new(AtomicUsize::new(0));
        let resume_thread = Arc::new(std::sync::Mutex::new(None));
        let (projection_start_sender, projection_start_receiver) = mpsc::channel();
        let (projection_locked_sender, projection_locked_receiver) = mpsc::channel();
        let (projection_release_sender, projection_release_receiver) = mpsc::channel();
        {
            let probe_fence = fence.clone();
            let other_scope_id = other_scope.scope_id.clone();
            let competition_started = competition_started.clone();
            let projection_started = projection_started.clone();
            let busy_count = busy_count.clone();
            let projection_busy_count = projection_busy_count.clone();
            let resume_thread = resume_thread.clone();
            *service.probe.lock() = Some(Box::new(move |phase| match phase {
                CandidateProbe::AfterRegistration => {
                    if competition_started.swap(true, Ordering::SeqCst) {
                        return;
                    }
                    let paused = probe_fence
                        .pause(&other_scope_id, FenceReason::NativeInterrupt)
                        .unwrap();
                    let resume_fence = probe_fence.clone();
                    let resume_scope_id = other_scope_id.clone();
                    let resume_entered_sender = resume_entered_sender.clone();
                    let release_receiver = resume_release_receiver.lock().unwrap().take().unwrap();
                    let handle = std::thread::spawn(move || {
                        resume_fence.resume_checked(&resume_scope_id, paused.revision, || {
                            resume_entered_sender.send(()).unwrap();
                            release_receiver.recv().unwrap();
                            true
                        })
                    });
                    resume_entered_receiver.recv().unwrap();
                    *resume_thread.lock().unwrap() = Some(handle);
                }
                CandidateProbe::PauseBusy => {
                    busy_count.fetch_add(1, Ordering::SeqCst);
                    if !projection_started.swap(true, Ordering::SeqCst) {
                        projection_start_sender.send(()).unwrap();
                        projection_locked_receiver.recv().unwrap();
                    }
                    let _ = resume_release_sender.send(());
                }
                CandidateProbe::ProjectionBusy => {
                    projection_busy_count.fetch_add(1, Ordering::SeqCst);
                }
                CandidateProbe::BeforeFailureFinalization => {
                    let _ = projection_release_sender.send(());
                }
                CandidateProbe::RejectionObserved
                | CandidateProbe::VersionProbe
                | CandidateProbe::BeforeRegistryObserve
                | CandidateProbe::BeforeRegistryLock
                | CandidateProbe::BeforeEscalateReconcile
                | CandidateProbe::AfterReconcileSampling => {}
            }));
        }
        std::thread::scope(|scope| {
            let service = &service;
            scope.spawn(move || {
                projection_start_receiver.recv().unwrap();
                let _projection = service.projection.lock();
                projection_locked_sender.send(()).unwrap();
                projection_release_receiver.recv().unwrap();
            });
            service.process_candidate(candidate);
        });
        let resumed = resume_thread
            .lock()
            .unwrap()
            .take()
            .expect("登记后的恢复操作必须制造第二次锁竞争")
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(resumed.state, observation::AutomationScopeState::Open);
        assert!(busy_count.load(Ordering::SeqCst) > 0);
        assert_eq!(
            projection_busy_count.load(Ordering::SeqCst),
            INTERRUPT_BUSY_RETRY_LIMIT,
            "投影锁竞争必须覆盖全部有界重试"
        );

        assert!(!service.projection.lock().bindings.contains_key(&key));
        assert!(service.recovery_candidates.lock().contains_key(&key));
        let watcher = service.watcher.lock();
        service.retry_recovery_candidates();
        assert!(
            service.recovery_candidates.lock().contains_key(&key),
            "watcher 暂忙不得丢弃恢复候选"
        );
        drop(watcher);
        assert!(service.snapshot("codex").is_empty());
        service.retry_recovery_candidates();

        let views = service.snapshot("codex");
        assert!(service.projection.lock().bindings.contains_key(&key));
        assert!(service.recovery_candidates.lock().is_empty());
        assert_eq!(views.len(), 1, "冷实例必须获得可见的恢复入口");
        assert_eq!(
            views[0].automation_scope.as_ref().map(|s| s.state),
            Some(observation::AutomationScopeState::Paused)
        );
        assert!(fence
            .check_for_target("pane", &generation, domain.registration_id())
            .is_err());
        assert_eq!(service.unbound_events(), 1);
        writers.remove("pane");
        drop(service);
        drop(helper_cleanup);
        let _ = child.kill();
        drop(writer);
        drop(pair.master);
        reap_pty_child_bounded(&mut *child);
    }

    /// 禁用后的 open scope 退休：原写域被占用或存在在途 OS 写时必须保留记录。
    #[test]
    fn disabled_agent_open_scope_is_retired_only_when_the_original_domain_is_free() {
        use std::io::Write;

        /// 可控阻塞的写端：用于制造真实的在途 OS 写。
        struct BlockingWriter {
            gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        }
        impl Write for BlockingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let (lock, cv) = &*self.gate;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cv.wait(released).unwrap();
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "/bin/sleep 10 & echo $!; wait"]);
        let mut child = pair.slave.spawn_command(command).unwrap();
        let shell_pid = child.process_id();
        drop(pair.slave);
        let mut line = String::new();
        BufReader::new(pair.master.try_clone_reader().unwrap())
            .read_line(&mut line)
            .unwrap();
        let helper = native::sample_process(line.trim().parse().unwrap())
            .unwrap()
            .identity;
        struct KillNative(native::NativeProcessIdentity);
        impl Drop for KillNative {
            fn drop(&mut self) {
                if native::sample_process(self.0.pid).map(|p| p.identity) == Some(self.0) {
                    unsafe {
                        libc::kill(self.0.pid as i32, libc::SIGTERM);
                    }
                }
            }
        }
        let helper_cleanup = KillNative(helper);
        let writers = TerminalWriterStore::new();
        let domain = PaneWriteDomain::new();
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let writer: SharedWriter =
            Arc::new(parking_lot::Mutex::new(
                Box::new(BlockingWriter { gate: gate.clone() }) as Box<dyn Write + Send>,
            ));
        writers.insert(
            "pane".into(),
            WriterEntry {
                writer: writer.clone(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dup_master_fd_for_shell(&*pair.master, shell_pid).unwrap(),
                domain: domain.clone(),
            },
        );
        let foreground =
            instance::foreground_instance_for_fd(&dup_master_fd(&*pair.master).unwrap()).unwrap();
        let generation = foreground.generation();
        let watcher = new_agent_state_registry();
        seed(
            &watcher,
            "pane",
            "codex",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&watcher, "pane", "codex", Some(&generation));
        let mut catalog = catalog::load_catalog_from(None);
        for entry in &mut catalog.agents {
            entry.collaborative = entry.id == "codex";
            if entry.id == "codex" {
                entry.detect.command = "sh".into();
            }
        }
        let binding = capture_binding(
            helper,
            "codex",
            "device",
            &writers,
            &watcher,
            &catalog,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let fence = Arc::new(AutomaticContinuationFence::load(
            temp.path().join("scopes.json"),
            "epoch",
        ));
        let scope = fence
            .register(
                ScopeIdentity::new(
                    "device",
                    "boot",
                    "install",
                    binding.cli_identity.pid,
                    binding.cli_identity.started_at,
                    "pane",
                    &generation,
                    &binding.writer_registration,
                    &binding.writer_registration,
                )
                .unwrap(),
                InitialScopeState::Open,
            )
            .unwrap();
        let key = binding_key(&binding, "install", 1, 0);
        let mut registry = AgentObservationRegistry::new();
        registry.register_binding(&key, "codex", now_ms()).unwrap();
        let recovery_view = registry.snapshot(&key, now_ms()).unwrap();
        let consent = ObservationConsent {
            installation_id: "install".into(),
            target_id: "target".into(),
            agent_id: "codex".into(),
            agent_version: "0.166.0".into(),
            adapter_schema: observation::adapters::ADAPTER_SCHEMA_V2,
            contract_revision: observation::adapters::EVENT_CONTRACT_REVISION,
            revision: 1,
            helper_path: temp.path().join("helper"),
            helper_sha256: {
                std::fs::write(temp.path().join("helper"), b"kaya-agent-observer-fixture").unwrap();
                evidence_hash(&std::fs::read(temp.path().join("helper")).unwrap())
            },
        };
        let service = ObservationCollector {
            #[cfg(all(target_os = "macos", feature = "isolated-test"))]
            endpoint_descriptor: None,
            root: temp.path().to_owned(),
            device_id: "device".into(),
            epoch: "epoch".into(),
            boot: "boot".into(),
            process_started_at: 1,
            writers: writers.clone(),
            watcher,
            fence: fence.clone(),
            catalog: parking_lot::RwLock::new(catalog),
            consents: parking_lot::RwLock::new(vec![consent.clone()]),
            projection: parking_lot::Mutex::new(ProjectionState {
                registry,
                bindings: HashMap::from([(
                    key.clone(),
                    BoundInstance {
                        binding,
                        installation_id: "install".into(),
                        installed_version: consent.agent_version.clone(),
                        consent_revision: 1,
                        scope_id: scope.scope_id.clone(),
                        collecting: true,
                        recovery_view,
                        evidence: BindingCompatibilityEvidence::stable(true, None),
                        target_id: consent.target_id.clone(),
                        config: InstallationEvidence::from_consent(&consent),
                        compatibility_reason: None,
                    },
                )]),
                degraded: HashSet::new(),
                collection_epochs: HashMap::new(),
                feed: None,
            }),
            pending: parking_lot::Mutex::new(HashMap::new()),
            recovery_candidates: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retries: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retry_exhausted: AtomicU64::new(0),
            reconcile_retry_stale: AtomicU64::new(0),
            unbound: AtomicU64::new(0),
            compatibility_rejected: AtomicU64::new(0),
            capability_rejected: AtomicU64::new(0),
            available: AtomicBool::new(true),
            stopping: AtomicBool::new(false),
            active_connections: AtomicUsize::new(0),
            versions: parking_lot::Mutex::new(HashMap::new()),
            integrity_cache: IntegrityCache::new(),
            last_scan_ms: AtomicU64::new(0),
            probe: parking_lot::Mutex::new(None),
            reconcile_now: parking_lot::Mutex::new(None),
            evidence_reads: AtomicUsize::new(0),
        };
        service
            .versions
            .lock()
            .insert(key.clone(), (Vec::new(), Some("0.166.0".into())));
        // 撤销采集后绑定不再是 collecting，open scope 才具备退休前提。
        service.invalidate_agent("codex");
        assert!(!service.projection.lock().bindings[&key].collecting);

        // 原写域被其它写路径占用时必须保留记录，不阻塞禁用。
        let held = domain.acquire().unwrap();
        assert_eq!(service.retire_agent_open_scopes("codex"), 0);
        assert!(fence
            .snapshots()
            .iter()
            .any(|current| current.scope_id == scope.scope_id));
        drop(held);

        // 存在在途 OS 写时同样保留记录。
        assert!(domain
            .write_bounded(&writer, b"x", Duration::from_millis(500))
            .is_err());
        assert_eq!(service.retire_agent_open_scopes("codex"), 0);
        assert!(fence
            .snapshots()
            .iter()
            .any(|current| current.scope_id == scope.scope_id));
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }

        // 写域空闲后精确退休，并从磁盘删除记录。
        let mut retired = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while retired == 0 && Instant::now() < deadline {
            retired = service.retire_agent_open_scopes("codex");
        }
        assert_eq!(retired, 1);
        assert!(!fence
            .snapshots()
            .iter()
            .any(|current| current.scope_id == scope.scope_id));
        assert!(!service.projection.lock().bindings.contains_key(&key));
        assert!(!service.versions.lock().contains_key(&key));
        let reopened = AutomaticContinuationFence::load(temp.path().join("scopes.json"), "epoch-2");
        assert!(reopened.snapshots().is_empty());
        writers.remove("pane");
        drop(service);
        drop(helper_cleanup);
        let _ = child.kill();
        drop(writer);
        drop(pair.master);
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(child.try_wait().unwrap().is_some());
    }

    /// 固定 normalize 拒绝只增加既有未绑定计数；不解析 payload、不建 binding / scope。
    #[test]
    fn fixed_normalize_rejection_only_counts_and_never_binds() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let endpoint = transport::CollectorEndpoint::bind(root.path(), "epoch").unwrap();
        let descriptor = endpoint.descriptor_path().to_path_buf();
        let peer = std::thread::spawn(move || {
            let descriptor: transport::EndpointDescriptor =
                serde_json::from_slice(&std::fs::read(&descriptor).unwrap()).unwrap();
            let mut stream =
                std::os::unix::net::UnixStream::connect(descriptor.socket_path).unwrap();
            let bytes = serde_json::to_vec(&serde_json::json!({
                "schema_version": 2,
                "collector_epoch": "epoch",
                "installation_id": "install",
                "consent_revision": 1,
                "agent_id": "codex",
                "adapter_schema": 2,
                "contract_revision": 1,
                "rejection": "normalize_rejected"
            }))
            .unwrap();
            stream
                .write_all(&(bytes.len() as u32).to_be_bytes())
                .unwrap();
            stream.write_all(&bytes).unwrap();
            let mut ack = [0u8; 1];
            stream.read_exact(&mut ack).unwrap();
            ack[0]
        });
        let incoming = endpoint
            .accept_until(Instant::now() + Duration::from_secs(5))
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let fence = Arc::new(AutomaticContinuationFence::load(
            temp.path().join("scopes.json"),
            "epoch",
        ));
        let consent = ObservationConsent {
            installation_id: "install".into(),
            target_id: "target".into(),
            agent_id: "codex".into(),
            agent_version: "0.166.0".into(),
            adapter_schema: observation::adapters::ADAPTER_SCHEMA_V2,
            contract_revision: observation::adapters::EVENT_CONTRACT_REVISION,
            revision: 1,
            // 真实 OS 对端身份仍是本测试进程；consent 必须指向同一 executable。
            helper_path: std::env::current_exe().unwrap(),
            helper_sha256: "test-hash".into(),
        };
        let service = ObservationCollector {
            #[cfg(all(target_os = "macos", feature = "isolated-test"))]
            endpoint_descriptor: None,
            root: temp.path().to_owned(),
            device_id: "device".into(),
            epoch: "epoch".into(),
            boot: "boot".into(),
            process_started_at: 1,
            writers: TerminalWriterStore::new(),
            watcher: new_agent_state_registry(),
            fence: fence.clone(),
            catalog: parking_lot::RwLock::new(catalog::load_catalog_from(None)),
            consents: parking_lot::RwLock::new(vec![consent]),
            projection: parking_lot::Mutex::new(ProjectionState {
                registry: AgentObservationRegistry::new(),
                bindings: HashMap::new(),
                degraded: HashSet::new(),
                collection_epochs: HashMap::new(),
                feed: None,
            }),
            pending: parking_lot::Mutex::new(HashMap::new()),
            recovery_candidates: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retries: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retry_exhausted: AtomicU64::new(0),
            reconcile_retry_stale: AtomicU64::new(0),
            unbound: AtomicU64::new(0),
            compatibility_rejected: AtomicU64::new(0),
            capability_rejected: AtomicU64::new(0),
            available: AtomicBool::new(true),
            stopping: AtomicBool::new(false),
            active_connections: AtomicUsize::new(0),
            versions: parking_lot::Mutex::new(HashMap::new()),
            integrity_cache: IntegrityCache::new(),
            last_scan_ms: AtomicU64::new(0),
            probe: parking_lot::Mutex::new(None),
            reconcile_now: parking_lot::Mutex::new(None),
            evidence_reads: AtomicUsize::new(0),
        };
        let rejection_seen = Arc::new(AtomicBool::new(false));
        {
            let seen = rejection_seen.clone();
            *service.probe.lock() = Some(Box::new(move |phase| {
                if matches!(phase, CandidateProbe::RejectionObserved) {
                    seen.store(true, Ordering::SeqCst);
                }
            }));
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        service.receive(incoming, sender);
        // 精确命中固定拒绝分支：仅靠 unbound/空绑定无法区分它和事件解析失败。
        assert!(
            rejection_seen.load(Ordering::SeqCst),
            "固定拒绝必须走 rejection 分支，而不是落回事件解析失败"
        );
        assert_eq!(service.unbound_events(), 1);
        assert!(receiver.try_recv().is_err(), "拒绝不得进入候选队列");
        assert!(service.projection.lock().bindings.is_empty());
        assert!(service.pending.lock().is_empty());
        assert!(service.recovery_candidates.lock().is_empty());
        assert!(fence.snapshots().is_empty());
        assert!(service.snapshot("codex").is_empty());
        // 固定拒绝已计数但未入队，ACK 仍为 false（true 只承诺进入内存队列）。
        assert_eq!(peer.join().unwrap(), 0);
    }

    /// v1 同意继续进入自动写限制集合（fail-closed），但 v2 Collector 不得据此发布事实。
    #[test]
    fn v1_consent_keeps_auto_write_requirement_but_cannot_publish_v2_events() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("agent-observation/installations")).unwrap();
        let manifest = temp
            .path()
            .join("agent-observation/installations/target.json");
        std::fs::write(
            &manifest,
            serde_json::to_vec(&serde_json::json!({
                "schema": 1,
                "config_path": temp.path().join("hooks.json"),
                "consent": {
                    "installation_id": "install", "target_id": "target", "agent_id": "codex",
                    "agent_version": "0.166.0", "revision": 1,
                    "helper_path": temp.path().join("helper"), "helper_sha256": "test-hash"
                },
                "enabled": true, "conflict": false, "entries": [], "artifact": null, "pending": null
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o600)).unwrap();
        let consents = load_enabled_consent(temp.path()).unwrap();
        assert_eq!(consents.len(), 1, "v1 已启用同意仍须限制自动写");
        assert!(!consents[0].is_v2());
        let fence = Arc::new(AutomaticContinuationFence::load(
            temp.path().join("scopes.json"),
            "epoch",
        ));
        let service = ObservationCollector {
            #[cfg(all(target_os = "macos", feature = "isolated-test"))]
            endpoint_descriptor: None,
            root: temp.path().to_owned(),
            device_id: "device".into(),
            epoch: "epoch".into(),
            boot: "boot".into(),
            process_started_at: 1,
            writers: TerminalWriterStore::new(),
            watcher: new_agent_state_registry(),
            fence,
            catalog: parking_lot::RwLock::new(catalog::load_catalog_from(None)),
            consents: parking_lot::RwLock::new(consents),
            projection: parking_lot::Mutex::new(ProjectionState {
                registry: AgentObservationRegistry::new(),
                bindings: HashMap::new(),
                degraded: HashSet::new(),
                collection_epochs: HashMap::new(),
                feed: None,
            }),
            pending: parking_lot::Mutex::new(HashMap::new()),
            recovery_candidates: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retries: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retry_exhausted: AtomicU64::new(0),
            reconcile_retry_stale: AtomicU64::new(0),
            unbound: AtomicU64::new(0),
            compatibility_rejected: AtomicU64::new(0),
            capability_rejected: AtomicU64::new(0),
            available: AtomicBool::new(true),
            stopping: AtomicBool::new(false),
            active_connections: AtomicUsize::new(0),
            versions: parking_lot::Mutex::new(HashMap::new()),
            integrity_cache: IntegrityCache::new(),
            last_scan_ms: AtomicU64::new(0),
            probe: parking_lot::Mutex::new(None),
            reconcile_now: parking_lot::Mutex::new(None),
            evidence_reads: AtomicUsize::new(0),
        };
        let message = transport::WireMessage {
            schema_version: transport::WIRE_SCHEMA_VERSION,
            collector_epoch: "epoch".into(),
            installation_id: "install".into(),
            consent_revision: 1,
            agent_id: "codex".into(),
            adapter_schema: observation::adapters::ADAPTER_SCHEMA_V2,
            contract_revision: observation::adapters::EVENT_CONTRACT_REVISION,
            event: None,
            rejection: None,
        };
        assert!(
            !service.consent_current(&message),
            "v1 同意不能授权 v2 发布"
        );
    }

    /// 内存同意已是 v2，但磁盘 manifest 仍是 v1：候选必须在磁盘复核处被拒绝。
    #[test]
    fn v1_disk_consent_is_rejected_by_v2_candidate_processing() {
        use std::os::unix::fs::PermissionsExt;

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "/bin/sleep 10 & echo $!; wait"]);
        let mut child = pair.slave.spawn_command(command).unwrap();
        let shell_pid = child.process_id();
        drop(pair.slave);
        let mut line = String::new();
        BufReader::new(pair.master.try_clone_reader().unwrap())
            .read_line(&mut line)
            .unwrap();
        let helper = native::sample_process(line.trim().parse().unwrap())
            .unwrap()
            .identity;
        struct KillNative(native::NativeProcessIdentity);
        impl Drop for KillNative {
            fn drop(&mut self) {
                if native::sample_process(self.0.pid).map(|p| p.identity) == Some(self.0) {
                    unsafe {
                        libc::kill(self.0.pid as i32, libc::SIGTERM);
                    }
                }
            }
        }
        let helper_cleanup = KillNative(helper);
        let writers = TerminalWriterStore::new();
        let domain = PaneWriteDomain::new();
        let writer: SharedWriter =
            Arc::new(parking_lot::Mutex::new(pair.master.take_writer().unwrap()));
        writers.insert(
            "pane".into(),
            WriterEntry {
                writer: writer.clone(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dup_master_fd_for_shell(&*pair.master, shell_pid).unwrap(),
                domain: domain.clone(),
            },
        );
        let foreground =
            instance::foreground_instance_for_fd(&dup_master_fd(&*pair.master).unwrap()).unwrap();
        let generation = foreground.generation();
        let watcher = new_agent_state_registry();
        seed(
            &watcher,
            "pane",
            "codex",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&watcher, "pane", "codex", Some(&generation));
        let mut catalog = catalog::load_catalog_from(None);
        for entry in &mut catalog.agents {
            entry.collaborative = entry.id == "codex";
            if entry.id == "codex" {
                entry.detect.command = "sh".into();
            }
        }
        let binding = capture_binding(
            helper,
            "codex",
            "device",
            &writers,
            &watcher,
            &catalog,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(
            binding.publishable_validity(&writers, &watcher),
            BindingValidity::Valid
        );
        // 预先固定版本核验通过，使磁盘 v1 consent 成为唯一可能的拒绝点。
        let key = binding_key(&binding, "install", 1, 0);
        let cached_versions = {
            let invocation = binding.version_invocation.as_ref().unwrap();
            let stamps = std::iter::once(&invocation.executable)
                .chain(invocation.script.iter())
                .map(|path| {
                    let metadata = std::fs::metadata(path).unwrap();
                    ExecutableStamp {
                        path: path.clone(),
                        len: metadata.len(),
                        modified: metadata.modified().unwrap(),
                    }
                })
                .collect();
            (stamps, Some("0.166.0".to_owned()))
        };
        let temp = tempfile::tempdir().unwrap();
        // 磁盘只留下 v1 consent；内存同意仍为 v2，确保拒绝来自磁盘复核。
        std::fs::create_dir_all(temp.path().join("agent-observation/installations")).unwrap();
        let manifest = temp
            .path()
            .join("agent-observation/installations/target.json");
        std::fs::write(
            &manifest,
            serde_json::to_vec(&serde_json::json!({
                "schema": 1,
                "config_path": temp.path().join("hooks.json"),
                "consent": {
                    "installation_id": "install", "target_id": "target", "agent_id": "codex",
                    "agent_version": "0.166.0", "revision": 1,
                    "helper_path": temp.path().join("helper"), "helper_sha256": "test-hash"
                },
                "enabled": true, "conflict": false, "entries": [], "artifact": null, "pending": null
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o600)).unwrap();
        let disk = load_enabled_consent(temp.path()).unwrap();
        assert_eq!(disk.len(), 1);
        assert!(!disk[0].is_v2());
        let consent = ObservationConsent {
            installation_id: "install".into(),
            target_id: "target".into(),
            agent_id: "codex".into(),
            agent_version: "0.166.0".into(),
            adapter_schema: observation::adapters::ADAPTER_SCHEMA_V2,
            contract_revision: observation::adapters::EVENT_CONTRACT_REVISION,
            revision: 1,
            helper_path: temp.path().join("helper"),
            helper_sha256: {
                std::fs::write(temp.path().join("helper"), b"kaya-agent-observer-fixture").unwrap();
                evidence_hash(&std::fs::read(temp.path().join("helper")).unwrap())
            },
        };
        let fence = Arc::new(AutomaticContinuationFence::load(
            temp.path().join("scopes.json"),
            "epoch",
        ));
        let service = ObservationCollector {
            #[cfg(all(target_os = "macos", feature = "isolated-test"))]
            endpoint_descriptor: None,
            root: temp.path().to_owned(),
            device_id: "device".into(),
            epoch: "epoch".into(),
            boot: "boot".into(),
            process_started_at: 1,
            writers: writers.clone(),
            watcher,
            fence: fence.clone(),
            catalog: parking_lot::RwLock::new(catalog),
            consents: parking_lot::RwLock::new(vec![consent]),
            projection: parking_lot::Mutex::new(ProjectionState {
                registry: AgentObservationRegistry::new(),
                bindings: HashMap::new(),
                degraded: HashSet::new(),
                collection_epochs: HashMap::new(),
                feed: None,
            }),
            pending: parking_lot::Mutex::new(HashMap::new()),
            recovery_candidates: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retries: parking_lot::Mutex::new(HashMap::new()),
            reconcile_retry_exhausted: AtomicU64::new(0),
            reconcile_retry_stale: AtomicU64::new(0),
            unbound: AtomicU64::new(0),
            compatibility_rejected: AtomicU64::new(0),
            capability_rejected: AtomicU64::new(0),
            available: AtomicBool::new(true),
            stopping: AtomicBool::new(false),
            active_connections: AtomicUsize::new(0),
            versions: parking_lot::Mutex::new(HashMap::new()),
            integrity_cache: IntegrityCache::new(),
            last_scan_ms: AtomicU64::new(0),
            probe: parking_lot::Mutex::new(None),
            reconcile_now: parking_lot::Mutex::new(None),
            evidence_reads: AtomicUsize::new(0),
        };
        service.versions.lock().insert(key.clone(), cached_versions);
        let event = observation::normalize(
            "codex",
            observation::adapters::ADAPTER_SCHEMA_V2,
            &serde_json::json!({
                "hook_event_name": "UserPromptSubmit", "session_id": "session", "turn_id": "turn"
            }),
        )
        .unwrap();
        let message = transport::WireMessage {
            schema_version: transport::WIRE_SCHEMA_VERSION,
            collector_epoch: "epoch".into(),
            installation_id: "install".into(),
            consent_revision: 1,
            agent_id: "codex".into(),
            adapter_schema: observation::adapters::ADAPTER_SCHEMA_V2,
            contract_revision: observation::adapters::EVENT_CONTRACT_REVISION,
            event: Some(serde_json::to_value(&event).unwrap()),
            rejection: None,
        };
        assert!(
            service.consent_current(&message),
            "内存 v2 同意必须通过内存复核，才能证明拒绝来自磁盘"
        );
        let candidate = Candidate {
            binding,
            message,
            event,
            pending_key: key.clone(),
            collection_epoch: 0,
            compatibility_epoch: 0,
            validity: CandidateValidity::Valid,
        };
        assert!(matches!(
            service.process_candidate_inner(&candidate),
            CandidateOutcome::Rejected
        ));
        assert!(service.projection.lock().bindings.is_empty());
        assert!(service.pending.lock().is_empty());
        assert!(fence.snapshots().is_empty());
        writers.remove("pane");
        drop(service);
        drop(helper_cleanup);
        let _ = child.kill();
        drop(writer);
        drop(pair.master);
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(child.try_wait().unwrap().is_some());
    }

    fn evidence_hash(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(bytes))
    }

    /// 回收判据必须是「按尝试次数有界」而不是墙钟截止时间：高并发下每次 `sleep` 都会被
    /// 拉长，墙钟判据会把正常负载误判成挂死并让整个测试二进制 panic。
    #[test]
    fn pty_teardown_is_attempt_bounded_and_reaps_stubborn_group() {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new("/bin/sh");
        // 忽略 SIGTERM 并派生同组后代，覆盖升级到进程组 SIGKILL 的回收路径。
        command.args(["-c", "trap '' HUP TERM; /bin/sleep 60 & echo $!; wait"]);
        let mut child = pair.slave.spawn_command(command).unwrap();
        let leader = child.process_id().expect("leader pid");
        drop(pair.slave);
        let mut line = String::new();
        BufReader::new(pair.master.try_clone_reader().unwrap())
            .read_line(&mut line)
            .unwrap();
        let sleeper: u32 = line.trim().parse().unwrap();
        drop(pair.master);

        assert!(
            native::sample_process(leader).is_some(),
            "回收前组长必须存活"
        );
        assert!(
            native::sample_process(sleeper).is_some(),
            "回收前同组后代必须存活"
        );

        // 零次尝试必须立即判定未退出，证明判据是尝试次数而非墙钟。
        assert!(!poll_pty_child_exit(&mut *child, 0));

        let outcome = reap_pty_child_bounded(&mut *child);
        assert_eq!(
            outcome,
            PtyReapOutcome::ProcessGroupKill,
            "stubborn 组长与后代必须触发进程组 SIGKILL 回收分支"
        );

        for _ in 0..PTY_EXIT_POLL_ATTEMPTS {
            if native::sample_process(leader).is_none() && native::sample_process(sleeper).is_none()
            {
                break;
            }
            std::thread::sleep(PTY_EXIT_POLL_INTERVAL);
        }
        assert!(
            native::sample_process(leader).is_none(),
            "回收后不得留下组长进程"
        );
        assert!(
            native::sample_process(sleeper).is_none(),
            "回收后不得留下同组后代"
        );
    }

    fn find_node() -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join("node"))
            .find(|candidate| candidate.is_file())
    }

    /// opencode 分支的 `echo $$; exec <node shebang 脚本>` 在 `echo` 回显被读到时
    /// `exec` 可能尚未完成，内核 executable 仍是 /bin/sh，立即 capture_binding 会
    /// 因命令不匹配返回 None。这里按内核 executable_path 有界等待（1s / 10ms 轮询）
    /// 直到它切换为 node 本身，再执行原有一次 capture_binding；进程退出、身份变化
    /// 或超时都显式 panic，不通过重试 capture_binding 掩盖其它绑定问题。
    fn wait_for_fixture_exec(helper: native::NativeProcessIdentity, node: &std::path::Path) {
        // 内核 proc_pidpath 报告解析后的真实路径，PATH 里的 node 可能经 symlink。
        let expected = std::fs::canonicalize(node).unwrap_or_else(|_| node.to_path_buf());
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            assert_eq!(
                native::sample_process(helper.pid).map(|sample| sample.identity),
                Some(helper),
                "opencode fixture 进程在 exec 完成前退出或身份变化: pid={}",
                helper.pid
            );
            if native::executable_path(helper).as_deref() == Some(expected.as_path()) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "opencode fixture exec 未在 1s 内切换到 node: pid={} expected={expected:?}",
                helper.pid
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 升级 / 冷终局 / 当前 epoch 恢复的共享真实 PTY 夹具。
    ///
    /// codex 用真实 `/bin/sh` 作为前台 CLI；OpenCode 用临时目录里的 node 脚本
    /// （argv1 basename = `opencode`）作为唯一前台进程，从而走真实 OpenCode
    /// descriptor 与 ActivityRunning 事件。
    struct CompatibilityFixture {
        temp: tempfile::TempDir,
        service: Arc<ObservationCollector>,
        writers: TerminalWriterStore,
        domain: Arc<PaneWriteDomain>,
        generation: String,
        binding: ObservationBinding,
        cli_path: PathBuf,
        agent_id: &'static str,
        config_path: PathBuf,
        artifact_path: PathBuf,
        entry_value: serde_json::Value,
        helper: native::NativeProcessIdentity,
        writer: SharedWriter,
        master: Option<Box<dyn portable_pty::MasterPty + Send>>,
        child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    }
    impl CompatibilityFixture {
        fn new(process_started_at: u64) -> Self {
            Self::build("codex", process_started_at).expect("codex 夹具必须可建立")
        }
        fn opencode(process_started_at: u64) -> Option<Self> {
            Self::build("opencode", process_started_at)
        }
        fn build(agent_id: &'static str, process_started_at: u64) -> Option<Self> {
            let temp = tempfile::tempdir().unwrap();
            let cli_path = temp.path().join("cli-evidence");
            std::fs::write(&cli_path, b"kaya-cli-evidence-v1").unwrap();
            let pair = native_pty_system()
                .openpty(PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let (command_line, cli_command, exec_target): (String, _, Option<PathBuf>) =
                if agent_id == "opencode" {
                    let Some(node) = find_node() else {
                        eprintln!("skip: node 不可用，无法构造真实 OpenCode 前台进程");
                        return None;
                    };
                    let script = temp.path().join("opencode");
                    std::fs::write(
                        &script,
                        format!("#!{}\nsetTimeout(() => {{}}, 10000);\n", node.display()),
                    )
                    .unwrap();
                    {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                            .unwrap();
                    }
                    (
                        format!("echo $$; exec {}", script.display()),
                        script.file_name().unwrap().to_string_lossy().into_owned(),
                        Some(node),
                    )
                } else {
                    (
                        "/bin/sleep 10 & echo $!; wait".to_owned(),
                        "sh".to_owned(),
                        None,
                    )
                };
            let mut command = CommandBuilder::new("/bin/sh");
            command.args(["-c", &command_line]);
            let child = pair.slave.spawn_command(command).unwrap();
            let shell_pid = child.process_id();
            drop(pair.slave);
            let mut line = String::new();
            BufReader::new(pair.master.try_clone_reader().unwrap())
                .read_line(&mut line)
                .unwrap();
            let helper = native::sample_process(line.trim().parse().unwrap())
                .unwrap()
                .identity;
            if let Some(node) = exec_target {
                wait_for_fixture_exec(helper, &node);
            }
            let writers = TerminalWriterStore::new();
            let domain = PaneWriteDomain::new();
            let master = pair.master;
            let writer: SharedWriter =
                Arc::new(parking_lot::Mutex::new(master.take_writer().unwrap()));
            writers.insert(
                "pane".into(),
                WriterEntry {
                    writer: writer.clone(),
                    alive: Arc::new(AtomicBool::new(true)),
                    fg_fd: dup_master_fd_for_shell(&*master, shell_pid).unwrap(),
                    domain: domain.clone(),
                },
            );
            let foreground =
                instance::foreground_instance_for_fd(&dup_master_fd(&*master).unwrap()).unwrap();
            let generation = foreground.generation();
            let watcher = new_agent_state_registry();
            seed(
                &watcher,
                "pane",
                agent_id,
                AgentRunState::Running,
                String::new(),
                vec![],
                None,
            );
            reconcile_observed_instance(&watcher, "pane", agent_id, Some(&generation));
            let mut catalog = catalog::load_catalog_from(None);
            for entry in &mut catalog.agents {
                entry.collaborative = entry.id == agent_id;
                if entry.id == agent_id {
                    entry.detect.command = cli_command.clone();
                }
            }
            let Some(mut binding) = capture_binding(
                helper,
                agent_id,
                "device",
                &writers,
                &watcher,
                &catalog,
                Instant::now() + Duration::from_secs(1),
            ) else {
                // 只有「node 不可用」允许跳过；其余前置条件失败必须显式暴露。
                panic!(
                    "{agent_id} fixture precondition failed: capture_binding=None                      cli_pid={} cli_started={} shell_pid={:?} foreground={} generation={} command={cli_command}",
                    helper.pid, helper.started_at, shell_pid, foreground.pid, generation
                );
            };
            binding.version_invocation = Some(observation::identity::ExactVersionInvocation {
                executable: cli_path.clone(),
                script: None,
            });
            let target_id = "target".to_owned();
            let config_path = temp.path().join("hooks.json");
            let entry_value = serde_json::json!({
                "command": "kaya-agent-observer --event SessionStart"
            });
            std::fs::write(
                &config_path,
                serde_json::to_vec_pretty(&serde_json::json!({
                    "kaya": { "observation": [entry_value] }
                }))
                .unwrap(),
            )
            .unwrap();
            let artifact_path = temp.path().join("kaya-observation-plugin.js");
            std::fs::write(&artifact_path, b"// kaya observation plugin v1\n").unwrap();
            let helper_path = temp.path().join("helper");
            std::fs::write(&helper_path, b"kaya-agent-observer-fixture").unwrap();
            let consent = ObservationConsent {
                installation_id: "install".into(),
                target_id: target_id.clone(),
                agent_id: agent_id.into(),
                agent_version: "0.166.0".into(),
                adapter_schema: observation::adapters::ADAPTER_SCHEMA_V2,
                contract_revision: observation::adapters::EVENT_CONTRACT_REVISION,
                revision: 1,
                helper_path,
                helper_sha256: evidence_hash(&std::fs::read(temp.path().join("helper")).unwrap()),
            };
            write_fixture_manifest(
                temp.path(),
                &consent,
                observation::adapters::ADAPTER_SCHEMA_V2,
                FixtureManifest {
                    config_path: Some(config_path.clone()),
                    entry_value: (agent_id == "codex").then(|| entry_value.clone()),
                    artifact_path: Some(artifact_path.clone()),
                    ..Default::default()
                },
            );
            let fence = Arc::new(AutomaticContinuationFence::load(
                temp.path().join("scopes.json"),
                "epoch",
            ));
            writers.set_automatic_continuation_fence(fence.clone());
            let service = Arc::new(ObservationCollector {
                #[cfg(all(target_os = "macos", feature = "isolated-test"))]
                endpoint_descriptor: None,
                root: temp.path().to_owned(),
                device_id: "device".into(),
                epoch: "epoch".into(),
                boot: "boot".into(),
                process_started_at,
                writers: writers.clone(),
                watcher,
                fence,
                catalog: parking_lot::RwLock::new(catalog),
                consents: parking_lot::RwLock::new(vec![consent.clone()]),
                projection: parking_lot::Mutex::new(ProjectionState {
                    registry: AgentObservationRegistry::new(),
                    bindings: HashMap::new(),
                    degraded: HashSet::new(),
                    collection_epochs: HashMap::new(),
                    feed: None,
                }),
                pending: parking_lot::Mutex::new(HashMap::new()),
                recovery_candidates: parking_lot::Mutex::new(HashMap::new()),
                reconcile_retries: parking_lot::Mutex::new(HashMap::new()),
                reconcile_retry_exhausted: AtomicU64::new(0),
                reconcile_retry_stale: AtomicU64::new(0),
                unbound: AtomicU64::new(0),
                compatibility_rejected: AtomicU64::new(0),
                capability_rejected: AtomicU64::new(0),
                available: AtomicBool::new(true),
                stopping: AtomicBool::new(false),
                active_connections: AtomicUsize::new(0),
                versions: parking_lot::Mutex::new(HashMap::new()),
                integrity_cache: IntegrityCache::new(),
                last_scan_ms: AtomicU64::new(0),
                probe: parking_lot::Mutex::new(None),
                reconcile_now: parking_lot::Mutex::new(None),
                evidence_reads: AtomicUsize::new(0),
            });
            let validator = Arc::downgrade(&service);
            service.writers.set_observation_binding_validator(Arc::new(
                move |pane, generation, writer| {
                    validator.upgrade().is_some_and(|collector| {
                        collector.verify_target_binding(pane, generation, writer)
                    })
                },
            ));
            Some(Self {
                temp,
                service,
                writers,
                domain,
                generation,
                binding,
                cli_path,
                agent_id,
                config_path,
                artifact_path,
                entry_value,
                helper,
                writer,
                master: Some(master),
                child: Some(child),
            })
        }
        fn key(&self) -> String {
            binding_key(&self.binding, "install", 1, 0)
        }
        fn consent(&self) -> ObservationConsent {
            self.service.consents.read()[0].clone()
        }
        fn event(&self, name: &str, turn: &str) -> ObservationEvent {
            observation::normalize(
                self.agent_id,
                observation::adapters::ADAPTER_SCHEMA_V2,
                &serde_json::json!({
                    "hook_event_name": name, "session_id": "session", "turn_id": turn
                }),
            )
            .unwrap()
        }
        fn activity_running(&self) -> ObservationEvent {
            observation::normalize(
                "opencode",
                observation::adapters::ADAPTER_SCHEMA_V2,
                &serde_json::json!({
                    "type": "session.status",
                    "properties": { "sessionID": "session-1", "status": { "type": "busy" } }
                }),
            )
            .unwrap()
        }
        fn message(&self, event: &ObservationEvent) -> transport::WireMessage {
            transport::WireMessage {
                schema_version: transport::WIRE_SCHEMA_VERSION,
                collector_epoch: "epoch".into(),
                installation_id: "install".into(),
                consent_revision: 1,
                agent_id: self.agent_id.into(),
                adapter_schema: observation::adapters::ADAPTER_SCHEMA_V2,
                contract_revision: observation::adapters::EVENT_CONTRACT_REVISION,
                event: Some(serde_json::to_value(event).unwrap()),
                rejection: None,
            }
        }
        fn candidate(&self, event: &ObservationEvent, compatibility_epoch: u64) -> Candidate {
            let mut binding = self.binding.clone();
            binding.captured_at = Instant::now();
            Candidate {
                binding,
                message: self.message(event),
                event: event.clone(),
                pending_key: self.key(),
                collection_epoch: self
                    .service
                    .projection
                    .lock()
                    .collection_epoch(self.agent_id)
                    .unwrap_or(0),
                compatibility_epoch,
                validity: CandidateValidity::Valid,
            }
        }
        fn publish(&self, event: &ObservationEvent, compatibility_epoch: u64) -> CandidateOutcome {
            self.service
                .process_candidate_inner(&self.candidate(event, compatibility_epoch))
        }
        fn evidence(&self) -> BindingCompatibilityEvidence {
            self.service.projection.lock().bindings[&self.key()]
                .evidence
                .clone()
        }
        fn scope(&self) -> ScopeSnapshot {
            self.service.fence.snapshots()[0].clone()
        }
        fn ticket(&self) -> kaya_core::pty::writer_store::AutomaticWriteCheck {
            assert!(
                self.service
                    .projection
                    .lock()
                    .bindings
                    .contains_key(&self.key()),
                "先建立绑定"
            );
            self.writers
                .refresh_observation_required_agents(|| Ok(vec![self.agent_id.into()]));
            self.writers
                .automatic_continuation_check("pane", &self.generation, &self.domain, self.agent_id)
                .unwrap()
                .expect("Stable 绑定必须签发自动写票")
        }
        fn scan(&self) {
            self.service.last_scan_ms.store(0, Ordering::SeqCst);
            assert_eq!(
                self.service
                    .scan_installations_if_due(INSTALLATION_SCAN_INTERVAL_MS),
                1,
                "到期的低频扫描必须真正检查该绑定"
            );
        }
        fn touch_cli(&self) {
            let later = SystemTime::now() + Duration::from_secs(4);
            std::fs::File::open(&self.cli_path)
                .unwrap()
                .set_modified(later)
                .unwrap();
        }
        fn rewrite_manifest(&self, adapter_schema: u32, overrides: FixtureManifest) {
            write_fixture_manifest(
                self.temp.path(),
                &self.consent(),
                adapter_schema,
                FixtureManifest {
                    config_path: Some(self.config_path.clone()),
                    entry_value: (self.agent_id == "codex").then(|| self.entry_value.clone()),
                    artifact_path: Some(self.artifact_path.clone()),
                    ..overrides
                },
            );
        }
        fn replace_installation(&self) {
            let mut consent = self.consent();
            consent.installation_id = "replacement".into();
            write_fixture_manifest(
                self.temp.path(),
                &consent,
                observation::adapters::ADAPTER_SCHEMA_V2,
                FixtureManifest {
                    config_path: Some(self.config_path.clone()),
                    entry_value: (self.agent_id == "codex").then(|| self.entry_value.clone()),
                    artifact_path: Some(self.artifact_path.clone()),
                    ..Default::default()
                },
            );
        }

        fn break_owned_entry(&self) {
            std::fs::write(&self.config_path, b"{\"kaya\":{\"observation\":[]}}").unwrap();
        }
        fn break_helper(&self) {
            let helper = self.temp.path().join("helper");
            let mut bytes = std::fs::read(&helper).unwrap();
            bytes.extend_from_slice(b"-tampered");
            std::fs::write(&helper, bytes).unwrap();
        }
        fn break_artifact(&self) {
            let mut bytes = std::fs::read(&self.artifact_path).unwrap();
            bytes.extend_from_slice(b"// tampered\n");
            std::fs::write(&self.artifact_path, bytes).unwrap();
        }
        fn rewrite_entry(&self, value: serde_json::Value) {
            std::fs::write(
                &self.config_path,
                serde_json::to_vec_pretty(&serde_json::json!({
                    "kaya": { "observation": [value] }
                }))
                .unwrap(),
            )
            .unwrap();
            write_fixture_manifest(
                self.temp.path(),
                &self.consent(),
                observation::adapters::ADAPTER_SCHEMA_V2,
                FixtureManifest {
                    config_path: Some(self.config_path.clone()),
                    entry_value: (self.agent_id == "codex").then_some(value),
                    artifact_path: Some(self.artifact_path.clone()),
                    ..Default::default()
                },
            );
        }
        fn scan_with_budget(&self, limit: u64) -> usize {
            self.service
                .run_installation_scan(EvidenceBudget::new(limit))
        }
        fn duplicate_binding_for_same_installation(&self) {
            let mut projection = self.service.projection.lock();
            let mut second = projection.bindings[&self.key()].clone();
            second.binding.binding_epoch = "second-binding".into();
            projection.bindings.insert("second".into(), second);
        }
        fn cli_modified(&self) -> SystemTime {
            std::fs::metadata(&self.cli_path)
                .unwrap()
                .modified()
                .unwrap()
        }
        fn resume_scope(&self) {
            let scope = self.scope();
            self.service
                .fence
                .resume(&scope.scope_id, scope.revision)
                .unwrap();
            assert!(self
                .service
                .note_explicit_resume(&scope.scope_id, "pane", &self.generation));
        }
    }
    /// 测试 PTY 退出的显式轮询上界（按尝试次数，不按墙钟）。
    const PTY_EXIT_POLL_ATTEMPTS: u32 = 600;
    const PTY_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

    fn poll_pty_child_exit(child: &mut dyn portable_pty::Child, attempts: u32) -> bool {
        for _ in 0..attempts {
            match child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) => std::thread::sleep(PTY_EXIT_POLL_INTERVAL),
                Err(err) => panic!("测试 PTY 状态不可读取: {err}"),
            }
        }
        false
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PtyReapOutcome {
        DirectExit,
        ProcessGroupKill,
    }

    /// 有界回收测试 PTY：先记录组 id 再杀组长；即使组长提前退出，也必须对进程组发送
    /// `SIGKILL` 清理同组后代（如 `sh -c "... & wait"` 留下的 sleeper）。两段轮询均按尝试次数有界。
    fn reap_pty_child_bounded(child: &mut dyn portable_pty::Child) -> PtyReapOutcome {
        let pgid = child.process_id();
        let _ = child.kill();
        let direct_exited = poll_pty_child_exit(child, PTY_EXIT_POLL_ATTEMPTS);
        if let Some(pid) = pgid.or_else(|| child.process_id()) {
            // portable_pty 在 pre_exec 中 setsid，子进程即进程组组长。
            // 组长即使已由 child.kill() 提前退出，同组顽固后代仍可能存活，必须对 -pgid 发 SIGKILL。
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            if !direct_exited {
                let _ = child.kill();
                assert!(
                    poll_pty_child_exit(child, PTY_EXIT_POLL_ATTEMPTS),
                    "测试 PTY 必须有界退出"
                );
            }
            return PtyReapOutcome::ProcessGroupKill;
        }
        assert!(direct_exited, "测试 PTY 必须有界退出");
        PtyReapOutcome::DirectExit
    }

    impl Drop for CompatibilityFixture {
        fn drop(&mut self) {
            if native::sample_process(self.helper.pid).map(|p| p.identity) == Some(self.helper) {
                unsafe {
                    libc::kill(self.helper.pid as i32, libc::SIGTERM);
                }
            }
            if let Some(child) = self.child.as_mut() {
                let _ = child.kill();
            }
            self.writers.remove("pane");
            let writer = self.writer.clone();
            drop(writer);
            drop(self.master.take());
            if let Some(child) = self.child.as_mut() {
                reap_pty_child_bounded(&mut **child);
            }
        }
    }

    #[derive(Default, Clone)]
    struct FixtureManifest {
        conflict: bool,
        enabled: Option<bool>,
        pending: bool,
        config_path: Option<PathBuf>,
        entry_value: Option<serde_json::Value>,
        artifact_path: Option<PathBuf>,
    }

    /// 用真实 Manifest 形状写清单：Codex 带一条 owned entry，两家都带 artifact。
    fn write_fixture_manifest(
        root: &std::path::Path,
        consent: &ObservationConsent,
        adapter_schema: u32,
        overrides: FixtureManifest,
    ) {
        use std::os::unix::fs::PermissionsExt;
        let installations = root.join("agent-observation/installations");
        std::fs::create_dir_all(&installations).unwrap();
        let mut consent = consent.clone();
        consent.adapter_schema = adapter_schema;
        let config_path = overrides
            .config_path
            .unwrap_or_else(|| root.join("hooks.json"));
        let entry = match overrides.entry_value {
            Some(value) => serde_json::json!([{
                "path": config_path,
                "slot": ["kaya", "observation"],
                "value": value
            }]),
            None => serde_json::json!([]),
        };
        let artifact = overrides.artifact_path.map(|path| {
            let sha = evidence_hash(&std::fs::read(&path).unwrap());
            serde_json::json!({ "path": path, "sha256": sha })
        });
        let manifest = installations.join(format!("{}.json", consent.target_id));
        std::fs::write(
            &manifest,
            serde_json::to_vec(&serde_json::json!({
                "schema": 2,
                "config_path": config_path,
                "consent": consent,
                "enabled": overrides.enabled.unwrap_or(true),
                "conflict": overrides.conflict,
                "entries": entry,
                "artifact": artifact,
                "pending": if overrides.pending {
                    serde_json::json!({
                        "steps": [],
                        "previous_entries": [],
                        "previous_artifact": null
                    })
                } else {
                    serde_json::Value::Null
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn upgrade_checking_recovers_only_on_current_origin() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let evidence = f.evidence();
        assert_eq!(evidence.state, BindingCompatibility::Stable);
        assert!(evidence.known_origin);
        assert_eq!(f.scope().state, observation::AutomationScopeState::Open);
        let ticket = f.ticket();
        assert!(ticket.is_current(), "Stable 绑定必须能签发自动写票");
        let before = f.service.snapshot("codex");
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].compatibility, BindingCompatibility::Stable);
        assert_eq!(before[0].compatibility_epoch, 0);
        assert_eq!(
            before[0].installed_version, "0.166.0",
            "快照必须从内存 consent 暴露安装版本，不读清单"
        );

        f.touch_cli();
        f.scan();
        let evidence = f.evidence();
        assert_eq!(evidence.state, BindingCompatibility::Checking);
        assert_eq!(evidence.compatibility_epoch, 1, "变化必须推进 epoch");
        assert!(!ticket.is_current(), "正文 / CR / 补发前的旧票必须失效");
        assert!(!f.service.verify_target_binding(
            "pane",
            &f.generation,
            f.domain.registration_id()
        ));
        let after = f.service.snapshot("codex");
        assert_eq!(after.len(), 1);
        // IPC 快照暴露每绑定兼容性与 epoch；旧票失效必须可见，而不是只看 health。
        assert_eq!(after[0].compatibility, BindingCompatibility::Checking);
        assert_eq!(after[0].compatibility_epoch, 1);
        // 新 epoch 只重置 supported 能力证据；Unsupported 保持，不沿用旧版本证据。
        assert_eq!(
            before[0].native_observation.capability_evidence
                [&observation::ObservationCapability::Start]
                .state,
            observation::CapabilityState::Observed
        );
        assert_eq!(
            after[0].native_observation.capability_evidence
                [&observation::ObservationCapability::Start]
                .state,
            observation::CapabilityState::Unverified
        );
        assert_eq!(
            after[0].native_observation.capability_evidence
                [&observation::ObservationCapability::TurnEnd]
                .state,
            observation::CapabilityState::Unsupported
        );
        // 除能力证据外，读屏事实整对象相等。
        let mut before_facts = before[0].native_observation.clone();
        let mut after_facts = after[0].native_observation.clone();
        before_facts.capability_evidence.clear();
        after_facts.capability_evidence.clear();
        assert_eq!(before_facts, after_facts);
        // 无变化扫描必须整对象不变（含 capability_evidence）。
        f.scan();
        let stable = f.service.snapshot("codex");
        assert_eq!(stable.len(), 1);
        assert_eq!(
            after[0].native_observation, stable[0].native_observation,
            "无变化扫描不得改动任何观测字段"
        );
        assert_eq!(f.scope().state, observation::AutomationScopeState::Open);

        let now = Instant::now();
        for kind in [
            ObservationEventKind::StopCandidate,
            ObservationEventKind::ActivityIdle,
            ObservationEventKind::TurnEnded,
        ] {
            assert!(!can_recover(&evidence, kind, now));
        }
        assert!(can_recover(
            &evidence,
            ObservationEventKind::PromptSubmitted,
            now
        ));
        let late = f.event("SessionStart", "old");
        assert_eq!(f.publish(&late, 0), CandidateOutcome::Stale);
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert_eq!(f.evidence().compatibility_epoch, 1);
        for name in ["Stop", "SessionEnd"] {
            let cold = f.event(name, "turn-old");
            let _ = f.publish(&cold, 1);
            assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        }
        let fresh = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&fresh, 1), CandidateOutcome::Published);
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
        assert!(f
            .service
            .verify_target_binding("pane", &f.generation, f.domain.registration_id()));
        assert!(f.ticket().is_current());
    }

    #[test]
    fn activity_running_needs_known_origin_and_a_fresh_candidate() {
        let cold = CompatibilityFixture::new(u64::MAX);
        let start = cold.event("SessionStart", "cold");
        assert_eq!(cold.publish(&start, 0), CandidateOutcome::Published);
        let evidence = cold.evidence();
        assert!(!evidence.known_origin);
        assert_ne!(evidence.state, BindingCompatibility::Stable);
        assert!(!can_recover(
            &evidence,
            ObservationEventKind::ActivityRunning,
            Instant::now()
        ));
        assert_eq!(
            cold.scope().state,
            observation::AutomationScopeState::NeedsReconcile,
            "冷实例不得由任何事件首次创建 Open scope"
        );
        assert!(!cold.service.verify_target_binding(
            "pane",
            &cold.generation,
            cold.domain.registration_id()
        ));

        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        f.touch_cli();
        f.scan();
        let evidence = f.evidence();
        assert!(evidence.known_origin);
        assert_eq!(evidence.state, BindingCompatibility::Checking);
        let changed_at = evidence.changed_at;
        let stale = changed_at
            .checked_sub(Duration::from_millis(500))
            .expect("测试时钟可构造变化前候选");
        assert!(!can_recover(
            &evidence,
            ObservationEventKind::ActivityRunning,
            stale
        ));
        assert!(can_recover(
            &evidence,
            ObservationEventKind::ActivityRunning,
            changed_at
        ));
        for kind in [
            ObservationEventKind::StopCandidate,
            ObservationEventKind::ActivityIdle,
            ObservationEventKind::TurnEnded,
            ObservationEventKind::Heartbeat,
        ] {
            assert!(!can_recover(&evidence, kind, changed_at));
        }
    }

    /// OpenCode 没有 Session/Prompt/TurnStarted：初次 ActivityRunning 只建
    /// NeedsReconcile；人工 resume 只补 known_origin，仍保持 Checking；只有
    /// 当前 epoch 的新鲜 ActivityRunning 才能恢复 Stable。
    #[test]
    fn opencode_activity_running_recovers_only_after_resume_and_fresh_event() {
        let Some(f) = CompatibilityFixture::opencode(1) else {
            return;
        };
        let running = f.activity_running();
        assert_eq!(f.publish(&running, 0), CandidateOutcome::Published);
        let evidence = f.evidence();
        assert!(
            !evidence.known_origin,
            "初次 ActivityRunning 不得伪造 known_origin"
        );
        assert_eq!(evidence.state, BindingCompatibility::Checking);
        assert_eq!(
            f.scope().state,
            observation::AutomationScopeState::NeedsReconcile,
            "初次 ActivityRunning 不得创建 Open scope"
        );
        assert!(!f.service.verify_target_binding(
            "pane",
            &f.generation,
            f.domain.registration_id()
        ));
        // resume 前的 ActivityRunning 不能恢复。
        assert_eq!(
            f.publish(&f.activity_running(), 0),
            CandidateOutcome::Published
        );
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);

        assert!(
            !f.service
                .note_explicit_resume(&f.scope().scope_id, "pane", "wrong-generation"),
            "显式 resume 只作用于精确原绑定"
        );
        assert!(!f.evidence().known_origin);
        f.resume_scope();
        let resumed = f.evidence();
        assert!(resumed.known_origin, "成功人工 resume 只补 known_origin");
        assert_eq!(
            resumed.state,
            BindingCompatibility::Checking,
            "resume 本身不得解除兼容性否决"
        );
        assert_eq!(f.scope().state, observation::AutomationScopeState::Open);
        assert!(!f.service.verify_target_binding(
            "pane",
            &f.generation,
            f.domain.registration_id()
        ));

        // 推进到新 epoch：变化前捕获的候选仍不得恢复。
        f.touch_cli();
        f.scan();
        let evidence = f.evidence();
        assert_eq!(evidence.compatibility_epoch, 1);
        let changed_at = evidence.changed_at;
        let mut stale = f.candidate(&f.activity_running(), 1);
        stale.binding.captured_at = changed_at
            .checked_sub(Duration::from_millis(500))
            .expect("测试时钟可构造变化前候选");
        assert_eq!(
            f.service.process_candidate_inner(&stale),
            CandidateOutcome::Published
        );
        assert_eq!(
            f.evidence().state,
            BindingCompatibility::Checking,
            "变化前捕获的 ActivityRunning 不得恢复"
        );
        // 当前 epoch 的新鲜 ActivityRunning：完整复核 + observe 成功后才 Stable。
        assert_eq!(
            f.publish(&f.activity_running(), 1),
            CandidateOutcome::Published
        );
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
        assert!(f
            .service
            .verify_target_binding("pane", &f.generation, f.domain.registration_id()));
        assert!(f.ticket().is_current());
    }

    #[test]
    fn scan_without_metadata_or_config_change_runs_no_version_probe() {
        use std::sync::atomic::AtomicUsize;
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let ticket = f.ticket();
        let probes = Arc::new(AtomicUsize::new(0));
        {
            let probes = probes.clone();
            *f.service.probe.lock() = Some(Box::new(move |phase| {
                if matches!(phase, CandidateProbe::VersionProbe) {
                    probes.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        let epoch = f.evidence().compatibility_epoch;
        f.scan();
        assert_eq!(
            probes.load(Ordering::SeqCst),
            0,
            "元数据与配置未变化时不得运行 --version"
        );
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
        assert_eq!(f.evidence().compatibility_epoch, epoch);
        assert!(ticket.is_current(), "未变化不得撤销自动写票");
    }

    /// 瞬时/持续不可读只能维持否决；扫描恢复不得把绑定直接改成 Stable。
    #[test]
    fn unreadable_evidence_never_heals_to_stable_without_a_live_event() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let manifest = f
            .temp
            .path()
            .join("agent-observation/installations/target.json");
        std::fs::remove_file(&manifest).unwrap();
        std::fs::create_dir(&manifest).unwrap();
        let epoch = f.evidence().compatibility_epoch;
        let ticket = f.ticket();
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert_eq!(f.evidence().compatibility_epoch, epoch);
        assert!(!ticket.is_current());
        std::fs::remove_dir(&manifest).unwrap();
        f.rewrite_manifest(
            observation::adapters::ADAPTER_SCHEMA_V2,
            FixtureManifest::default(),
        );
        for _ in 0..2 {
            f.scan();
            assert_eq!(
                f.evidence().state,
                BindingCompatibility::Checking,
                "扫描恢复只能维持否决，不能自行恢复 Stable"
            );
            assert_eq!(f.evidence().compatibility_epoch, epoch);
        }
        assert_eq!(f.scope().state, observation::AutomationScopeState::Open);
        f.writers
            .refresh_observation_required_agents(|| Ok(vec!["codex".into()]));
        assert!(f
            .writers
            .automatic_continuation_check("pane", &f.generation, &f.domain, "codex")
            .is_err());
        // 只有当前 epoch 的真实白名单事件能解除。
        let fresh = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&fresh, 0), CandidateOutcome::Published);
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
        assert!(f.ticket().is_current());
    }

    /// 让另一线程的真实 `register_checked` 事务持住 fence 内存锁 / 事务锁，
    /// 使同一窗口内的 `require_reconcile` 确定性返回 Busy —— 可控故障注入
    /// 用的是真实锁竞争，不伪造返回值。返回放行信号与 join handle。
    type FenceContention = (mpsc::Sender<()>, std::thread::JoinHandle<()>);

    fn hold_fence_locks(fence: Arc<AutomaticContinuationFence>) -> FenceContention {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let identity = ScopeIdentity::new(
                "device",
                "boot",
                "other-install",
                4242,
                100,
                "other-pane",
                "other-generation",
                "other-writer",
                "other-pty",
            )
            .expect("竞争事务身份必须合法");
            fence
                .register_checked(identity, InitialScopeState::Open, || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    true
                })
                .expect("放行后竞争事务必须完成");
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("竞争事务必须进入校验回调");
        (release_tx, handle)
    }

    /// 在 `escalate_reconcile` 的一次调用里注入真实锁竞争（只注入一次）。
    fn inject_one_fence_busy(
        f: &CompatibilityFixture,
    ) -> Arc<std::sync::Mutex<Option<FenceContention>>> {
        let contention: Arc<std::sync::Mutex<Option<FenceContention>>> =
            Arc::new(std::sync::Mutex::new(None));
        let fence = f.service.fence.clone();
        let once = Arc::new(AtomicBool::new(false));
        let slot = contention.clone();
        *f.service.probe.lock() = Some(Box::new(move |phase| {
            if phase != CandidateProbe::BeforeEscalateReconcile || once.swap(true, Ordering::SeqCst)
            {
                return;
            }
            *slot.lock().unwrap() = Some(hold_fence_locks(fence.clone()));
        }));
        contention
    }

    fn release_fence_contention(contention: &Arc<std::sync::Mutex<Option<FenceContention>>>) {
        let (release, handle) = contention
            .lock()
            .unwrap()
            .take()
            .expect("竞争事务必须仍在等待放行");
        release.send(()).expect("竞争事务必须能收到放行");
        handle.join().expect("竞争事务必须正常结束");
    }

    /// 当前内存 fence 里该 scope 的状态（竞争事务可能登记了另一个 scope，
    /// 不能按索引取）。
    fn live_scope_state(
        f: &CompatibilityFixture,
        scope_id: &str,
    ) -> Option<observation::AutomationScopeState> {
        f.service
            .fence
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == scope_id)
            .map(|scope| scope.state)
    }

    /// 持久化（重启后的）scope 状态：从磁盘重新加载 fence，不读内存投影。
    fn persisted_scope_state(
        f: &CompatibilityFixture,
        scope_id: &str,
    ) -> Option<observation::AutomationScopeState> {
        AutomaticContinuationFence::load(f.temp.path().join("scopes.json"), "epoch")
            .snapshots()
            .into_iter()
            .find(|scope| scope.scope_id == scope_id)
            .map(|scope| scope.state)
    }

    /// 自动操作是否仍被拒（真实 writer store 门禁）。
    fn automatic_write_denied(f: &CompatibilityFixture) -> bool {
        f.writers
            .refresh_observation_required_agents(|| Ok(vec![f.agent_id.into()]));
        f.writers
            .automatic_continuation_check("pane", &f.generation, &f.domain, f.agent_id)
            .is_err()
    }

    /// 2026-11-26 review（阻塞项 4）：真实冲突遇到一次 fence 暂忙（内存 /
    /// 事务锁被另一个真实事务占住）时，第一次 `require_reconcile` 不落盘
    /// 持久 `needs_reconcile`。有界 worker 必须在放行之后重新核验目标 /
    /// 代号 / 兼容性事实并再次尝试，最终落盘；重试窗口内自动写入持续被拒。
    #[test]
    fn transient_fence_busy_still_persists_reconcile_after_bounded_retry() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let scope = f.scope();
        assert_eq!(scope.state, observation::AutomationScopeState::Open);
        let contention = inject_one_fence_busy(&f);

        // 清单换成旧 schema：真实 adapter 冲突（内存立即 Conflict）。
        f.rewrite_manifest(1, FixtureManifest::default());
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        // 首次容错：持久记录尚未成为 needs_reconcile，但重试事实已入队。
        // （此时竞争事务仍持锁，不得调用 `f.scope()` 这类取内存锁的接口。）
        assert!(f
            .service
            .reconcile_retries
            .lock()
            .contains_key(&scope.scope_id));
        assert_ne!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile),
            "首次 Busy 不得伪造已落盘"
        );
        assert!(automatic_write_denied(&f), "重试窗口内自动写入必须持续被拒");

        release_fence_contention(&contention);
        assert!(
            f.service
                .reconcile_retries
                .lock()
                .contains_key(&scope.scope_id),
            "重试事实必须保留到成功落盘"
        );
        f.service.retry_reconcile_candidates();
        assert!(f.service.reconcile_retries.lock().is_empty());
        assert_eq!(
            f.service.reconcile_retry_exhausted.load(Ordering::SeqCst),
            0
        );
        assert_eq!(f.service.reconcile_retry_stale.load(Ordering::SeqCst), 0);
        assert_eq!(
            live_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile)
        );
        assert_eq!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile),
            "重试成功后必须落盘持久 needs_reconcile（重启后仍有人工核对入口）"
        );
        assert!(automatic_write_denied(&f));
    }

    /// 持续 Busy 时必须先按退避节流（同一时刻的重复 drain 不得消耗尝试次数），
    /// 再按次数有界耗尽：保留内存 Conflict / degraded 与零正文计数，不伪造
    /// 「已落盘」，也不改写中断原因；之后的真实冲突升级仍能重新尝试并落盘。
    #[test]
    fn reconcile_retry_exhaustion_keeps_conflict_denied_and_counts_without_body() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let scope = f.scope();
        let contention = inject_one_fence_busy(&f);
        // 冻结重试时钟：退避判定用单调时钟，不 sleep。
        let base = Instant::now();
        f.service.set_reconcile_clock(Some(base));
        f.rewrite_manifest(1, FixtureManifest::default());
        f.scan();
        assert!(f
            .service
            .reconcile_retries
            .lock()
            .contains_key(&scope.scope_id));

        // 竞争事务一直不放行：同一时钟下的重复 drain 被退避挡住，不烧预算。
        f.service.retry_reconcile_candidates();
        assert!(f
            .service
            .reconcile_retries
            .lock()
            .contains_key(&scope.scope_id));
        for _ in 0..RECONCILE_RETRY_LIMIT * 2 {
            f.service.retry_reconcile_candidates();
        }
        assert_eq!(
            f.service.reconcile_retry_exhausted.load(Ordering::SeqCst),
            0,
            "退避窗口内不得消耗尝试次数"
        );
        assert!(
            f.service
                .reconcile_retries
                .lock()
                .contains_key(&scope.scope_id),
            "退避窗口内候选必须保留"
        );
        // 逐次推进时钟到退避窗口之后：每次仍 Busy，最终有界耗尽。
        let mut now = base;
        for _ in 0..RECONCILE_RETRY_LIMIT + 2 {
            now += Duration::from_secs(3);
            f.service.set_reconcile_clock(Some(now));
            f.service.retry_reconcile_candidates();
        }
        f.service.set_reconcile_clock(None);
        assert!(
            f.service.reconcile_retries.lock().is_empty(),
            "持续暂忙必须按次数有界耗尽"
        );
        assert_eq!(
            f.service.reconcile_retry_exhausted.load(Ordering::SeqCst),
            1,
            "耗尽只记一次零正文计数"
        );
        assert_eq!(f.service.reconcile_retry_stale.load(Ordering::SeqCst), 0);
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        assert!(
            f.service.projection.lock().degraded.contains(&f.key()),
            "耗尽必须保留可见 degraded 事实"
        );
        assert!(automatic_write_denied(&f));
        assert_ne!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile),
            "耗尽不得伪造已持久 needs_reconcile"
        );

        release_fence_contention(&contention);
        // 之后的真实冲突升级重新尝试并落盘。
        f.scan();
        assert_eq!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile)
        );
    }

    /// 退避窗口结束 + 竞争放行后,同一 worker 仍必须把持久 `needs_reconcile`
    /// 写盘(不能因为退避/节流把冲突永久丢掉)。
    #[test]
    fn backoff_window_then_success_persists_reconcile() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let scope = f.scope();
        let contention = inject_one_fence_busy(&f);
        let base = Instant::now();
        f.service.set_reconcile_clock(Some(base));
        f.rewrite_manifest(1, FixtureManifest::default());
        f.scan();
        assert!(f
            .service
            .reconcile_retries
            .lock()
            .contains_key(&scope.scope_id));
        // 竞争仍在:退避窗口之后再次尝试仍是 Busy,尝试次数 +1。
        f.service
            .set_reconcile_clock(Some(base + Duration::from_secs(1)));
        f.service.retry_reconcile_candidates();
        assert_eq!(
            f.service
                .reconcile_retries
                .lock()
                .get(&scope.scope_id)
                .map(|retry| retry.attempts),
            Some(1)
        );
        assert_eq!(
            f.service.reconcile_retry_exhausted.load(Ordering::SeqCst),
            0
        );
        // 放行后(同一 worker 的下一次 drain)必须落盘。
        release_fence_contention(&contention);
        f.service
            .set_reconcile_clock(Some(base + Duration::from_secs(2)));
        f.service.retry_reconcile_candidates();
        f.service.set_reconcile_clock(None);
        assert!(f.service.reconcile_retries.lock().is_empty());
        assert_eq!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile),
            "退避结束 + 竞争放行后必须落盘"
        );
    }

    #[test]
    fn native_feed_edges_only_follow_applied_selected_fields() {
        use crate::agent_observation_commands::feed::{AgentObservationFeed, ObservationFeedValue};
        let f = CompatibilityFixture::new(1);
        let feed = Arc::new(AgentObservationFeed::new("epoch"));
        f.service.attach_observation_feed(feed.clone());
        let mut sample_number = 0;
        let mut publish_frame = || {
            sample_number += 1;
            feed.sample_with(|| ObservationFeedValue {
                initialized: sample_number % 2 == 1,
                instances: vec![],
            });
            feed.snapshot()
        };
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        assert!(publish_frame().edges.is_empty());
        let mut wrong = f.event("PermissionRequest", "turn-1");
        wrong.native_session_id = Some("other-session".into());
        wrong.native_request_id = Some("request-other".into());
        assert_eq!(f.publish(&wrong, 0), CandidateOutcome::Published);
        assert!(
            publish_frame().edges.is_empty(),
            "未选 session 不得制造 Waiting"
        );
        let mut current = f.event("PermissionRequest", "turn-1");
        current.native_request_id = Some("request-current".into());
        assert_eq!(f.publish(&current, 0), CandidateOutcome::Published);
        let frame = publish_frame();
        assert_eq!(frame.edges.len(), 1);
        assert_eq!(frame.edges[0].kind, ObservationEdgeKind::Waiting);
        assert_eq!(f.publish(&current, 0), CandidateOutcome::Published);
        assert!(publish_frame().edges.is_empty(), "重复请求不得重发 Waiting");
    }

    #[test]
    fn ignored_old_turn_interrupt_still_pauses_but_does_not_emit_interrupted() {
        use crate::agent_observation_commands::feed::{AgentObservationFeed, ObservationFeedValue};
        let f = CompatibilityFixture::new(1);
        let feed = Arc::new(AgentObservationFeed::new("epoch"));
        f.service.attach_observation_feed(feed.clone());
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        feed.sample_with(|| ObservationFeedValue {
            initialized: true,
            instances: vec![],
        });
        let old = f.event("Interrupt", "old-turn");
        assert_eq!(f.publish(&old, 0), CandidateOutcome::Published);
        feed.sample_with(|| ObservationFeedValue {
            initialized: true,
            instances: vec![],
        });
        assert!(
            feed.snapshot().edges.is_empty(),
            "旧回合不得触发 Interrupted 语义边沿"
        );
        assert_eq!(
            f.scope().state,
            observation::AutomationScopeState::Paused,
            "安全暂停保持 fail-closed"
        );
    }

    #[test]
    fn finalized_turn_late_request_neither_projects_waiting_nor_emits_waiting_edge() {
        use crate::agent_observation_commands::feed::{AgentObservationFeed, ObservationFeedValue};
        let f = CompatibilityFixture::new(1);
        let feed = Arc::new(AgentObservationFeed::new("epoch"));
        f.service.attach_observation_feed(feed.clone());
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        assert_eq!(
            f.publish(&f.event("Interrupt", "turn-1"), 0),
            CandidateOutcome::Published
        );
        feed.sample_with(|| ObservationFeedValue {
            initialized: true,
            instances: vec![],
        });
        let mut late = f.event("PermissionRequest", "turn-1");
        late.native_request_id = Some("request-late".into());
        assert_eq!(f.publish(&late, 0), CandidateOutcome::Published);
        feed.sample_with(|| ObservationFeedValue {
            initialized: false,
            instances: vec![],
        });
        assert!(
            feed.snapshot().edges.is_empty(),
            "明确终局的旧请求不得触发 Waiting"
        );
        let native = f.service.snapshot("codex");
        assert_eq!(native.len(), 1);
        assert!(
            native[0].native_observation.pending_requests.is_empty(),
            "旧请求不得留在当前 pending"
        );
        assert_eq!(f.scope().state, observation::AutomationScopeState::Paused);
    }

    #[test]
    fn collector_revocation_during_feed_sampling_rejects_the_old_snapshot() {
        use crate::agent_observation_commands::feed::{
            AgentObservationFeed, ObservationFeedValue, SampleOutcome,
        };
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let scope = f.scope();
        let feed = Arc::new(AgentObservationFeed::new("epoch"));
        f.service.attach_observation_feed(feed.clone());

        let result = feed.sample_with(|| {
            assert_eq!(f.service.snapshot("codex").len(), 1);
            f.service.invalidate_agent("codex");
            ObservationFeedValue {
                initialized: true,
                instances: vec![],
            }
        });
        assert_eq!(result, SampleOutcome::Stale);
        assert!(!feed.snapshot().value.initialized);
        assert!(!f.service.projection.lock().bindings[&f.key()].collecting);
        assert_eq!(f.scope().scope_id, scope.scope_id);
        assert_eq!(f.scope().state, scope.state);
    }

    #[test]
    fn collector_revocation_blocks_capture_before_taking_consent_write_lock() {
        use crate::agent_observation_commands::feed::{
            AgentObservationFeed, ObservationFeedValue, SampleOutcome,
        };
        let f = CompatibilityFixture::new(1);
        let feed = Arc::new(AgentObservationFeed::new("epoch"));
        f.service.attach_observation_feed(feed.clone());
        let consent_guard = f.service.consents.read();
        let service = f.service.clone();
        let (started, ready) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            service.invalidate_agent("codex");
        });
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut blocked = false;
        while Instant::now() < deadline {
            if feed.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: vec![],
            }) == SampleOutcome::Stale
            {
                blocked = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(consent_guard);
        worker.join().unwrap();
        assert!(
            blocked,
            "consent revocation must register its source update before waiting on the consent lock"
        );
    }

    #[test]
    fn native_snapshot_anchor_requires_the_exact_current_consent() {
        let f = CompatibilityFixture::new(1);
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let consent = f.consent();
        assert!(f.service.snapshot("codex")[0].native_anchor.is_some());
        for changed in [
            ObservationConsent {
                revision: consent.revision + 1,
                ..consent.clone()
            },
            ObservationConsent {
                target_id: "other-target".into(),
                ..consent.clone()
            },
            ObservationConsent {
                installation_id: "other-installation".into(),
                ..consent.clone()
            },
            ObservationConsent {
                adapter_schema: 1,
                ..consent.clone()
            },
        ] {
            *f.service.consents.write() = vec![changed];
            assert!(f.service.snapshot("codex")[0].native_anchor.is_none());
        }
        f.service.consents.write().clear();
        assert!(f.service.snapshot("codex")[0].native_anchor.is_none());
    }

    #[test]
    fn unreadable_consent_removes_native_anchor_without_clearing_fence() {
        let f = CompatibilityFixture::new(1);
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let scope = f.scope();
        let installations = f.temp.path().join("agent-observation/installations");
        std::fs::create_dir_all(&installations).unwrap();
        std::fs::write(installations.join("invalid.json"), b"not json").unwrap();
        assert!(f.service.refresh_consent().is_err());
        let view = f.service.snapshot("codex").pop().unwrap();
        assert!(!view.consent_current);
        assert!(view.native_anchor.is_none());
        assert_eq!(f.scope().scope_id, scope.scope_id);
        assert_eq!(f.scope().state, scope.state);
    }

    /// 同 scope 旧 / 新绑定并存(两个都已是真实冲突)+ 首次 fence 暂忙：
    /// 不猜兄弟，但必须按 scope 保守持久 `needs_reconcile`（退避后落盘），
    /// 且不误选 / 误写任一绑定。
    #[test]
    fn ambiguous_sibling_bindings_still_persist_scope_reconcile_without_picking_one() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let scope = f.scope();
        f.duplicate_binding_for_same_installation();
        // 两个绑定同 scope:与 mark_conflict 同形,都进入真实冲突。
        {
            let mut projection = f.service.projection.lock();
            for bound in projection.bindings.values_mut() {
                bound.evidence.state = BindingCompatibility::Conflict;
            }
        }
        // 首次升级遇真实 fence 暂忙(探针在快照之后接入真实持锁事务)。
        let contention = inject_one_fence_busy(&f);
        let base = Instant::now();
        f.service.set_reconcile_clock(Some(base));
        f.service.escalate_reconcile(&scope.scope_id);
        assert!(
            f.service
                .reconcile_retries
                .lock()
                .contains_key(&scope.scope_id),
            "歧义目标也必须保留待重试事实（不猜兄弟但要保住人工核对入口）"
        );
        assert_eq!(
            f.service.reconcile_retry_stale.load(Ordering::SeqCst),
            0,
            "能做 scope 级保守处理时不得记 stale"
        );
        assert!(automatic_write_denied(&f));

        release_fence_contention(&contention);
        f.service
            .set_reconcile_clock(Some(base + Duration::from_secs(1)));
        f.service.retry_reconcile_candidates();
        f.service.set_reconcile_clock(None);
        assert!(f.service.reconcile_retries.lock().is_empty());
        assert_eq!(
            f.service.reconcile_retry_exhausted.load(Ordering::SeqCst),
            0
        );
        assert_eq!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile),
            "歧义冲突必须按 scope 落持久 needs_reconcile"
        );
        // 不误选任一兄弟：两个绑定仍是 Conflict，也没有被写成别的证据。
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        assert_eq!(
            f.service.projection.lock().bindings["second"]
                .evidence
                .state,
            BindingCompatibility::Conflict
        );
        assert!(automatic_write_denied(&f));
    }

    /// 旧歧义候选不得作用新 scope / 新代际：原 scope 的绑定被换代号后，
    /// scope 级重试必须作废，不写持久冲突。
    #[test]
    fn stale_scope_conflict_retry_never_touches_a_replaced_scope() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let scope = f.scope();
        f.duplicate_binding_for_same_installation();
        {
            let mut projection = f.service.projection.lock();
            for bound in projection.bindings.values_mut() {
                bound.evidence.state = BindingCompatibility::Conflict;
            }
        }
        let contention = inject_one_fence_busy(&f);
        f.service.escalate_reconcile(&scope.scope_id);
        assert!(f
            .service
            .reconcile_retries
            .lock()
            .contains_key(&scope.scope_id));
        release_fence_contention(&contention);
        // 换代：同 scope 的绑定被新代号替换。
        {
            let mut projection = f.service.projection.lock();
            for bound in projection.bindings.values_mut() {
                bound.binding.instance.generation = "9999:99".into();
            }
        }
        f.service.retry_reconcile_candidates();
        assert_eq!(
            f.service.reconcile_retry_stale.load(Ordering::SeqCst),
            1,
            "原身份被替换时歧义候选必须作废"
        );
        assert!(f.service.reconcile_retries.lock().is_empty());
        assert_ne!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile),
            "迟到歧义候选不得写持久冲突"
        );
    }

    /// 排队后原绑定被替换、只留同 scope 的兄弟绑定:重试按精确 pending_key
    /// 取不到原目标,必须作废(Gone)而不是改写成兄弟的持久冲突。
    #[test]
    fn retry_never_falls_back_to_a_sibling_binding() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let scope = f.scope();
        let contention = inject_one_fence_busy(&f);
        f.rewrite_manifest(1, FixtureManifest::default());
        f.scan();
        assert!(f
            .service
            .reconcile_retries
            .lock()
            .contains_key(&scope.scope_id));
        release_fence_contention(&contention);
        // 原绑定消失,兄弟绑定仍持有同一 scope 与真实冲突。
        {
            let mut projection = f.service.projection.lock();
            let replaced = projection
                .bindings
                .remove(&f.key())
                .expect("原绑定必须存在");
            projection.bindings.insert("sibling".into(), replaced);
        }
        f.service.retry_reconcile_candidates();
        assert_eq!(
            f.service.reconcile_retry_stale.load(Ordering::SeqCst),
            1,
            "精确目标消失必须作废"
        );
        assert_ne!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile),
            "不得用兄弟绑定写持久冲突"
        );
    }

    /// 重试集合容量满:不静默丢候选 —— 计 exhausted 并对精确 pending_key
    /// 保留可见 degraded(deny 由内存 Conflict 承担)。
    #[test]
    fn reconcile_retry_capacity_drop_counts_and_keeps_precise_degraded() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let scope = f.scope();
        let now = Instant::now();
        {
            let mut retries = f.service.reconcile_retries.lock();
            for index in 0..QUEUE_LIMIT {
                let id = format!("filler-{index}");
                retries.insert(
                    id.clone(),
                    ReconcileRetry {
                        scope_id: id.clone(),
                        goal: ReconcileGoal::Exact(ReconcileTarget {
                            pending_key: id.clone(),
                            scope_id: id,
                            agent_id: "codex".into(),
                            instance_generation: "1:1".into(),
                            compatibility_epoch: 0,
                        }),
                        attempts: 0,
                        not_before: now,
                    },
                );
            }
        }
        f.service.retain_reconcile_retry(ReconcileRetry {
            scope_id: scope.scope_id.clone(),
            goal: ReconcileGoal::Exact(ReconcileTarget {
                pending_key: f.key(),
                scope_id: scope.scope_id.clone(),
                agent_id: "codex".into(),
                instance_generation: f.binding.instance.generation.clone(),
                compatibility_epoch: 0,
            }),
            attempts: 0,
            not_before: now,
        });
        assert_eq!(
            f.service.reconcile_retry_exhausted.load(Ordering::SeqCst),
            1,
            "容量丢弃必须计数"
        );
        assert!(
            f.service.projection.lock().degraded.contains(&f.key()),
            "必须对精确 pending_key 保留 degraded"
        );
        assert_ne!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile),
            "容量丢弃不得伪报已落盘"
        );
    }

    /// 迟到旧重试：冲突之后 compatibility epoch 又推进（管理侧证据变化），
    /// 排队的旧重试必须按已变的事实作废，不得把持久 `needs_reconcile`
    /// 写到新代际上。
    #[test]
    fn stale_reconcile_retry_never_overrides_a_newer_compatibility_epoch() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let scope = f.scope();
        let contention = inject_one_fence_busy(&f);
        f.rewrite_manifest(1, FixtureManifest::default());
        f.scan();
        assert!(f
            .service
            .reconcile_retries
            .lock()
            .contains_key(&scope.scope_id));
        release_fence_contention(&contention);

        // 真实的证据变化路径（mark_evidence_changed 同形）：推进 epoch 并回到
        // Checking —— 旧冲突事实不再成立。
        {
            let mut projection = f.service.projection.lock();
            let bound = projection.bindings.get_mut(&f.key()).expect("绑定必须存在");
            let next = BindingCompatibilityEvidence::checking(
                bound.evidence.compatibility_epoch.saturating_add(1),
                Instant::now(),
                bound.evidence.known_origin,
                bound.evidence.executable_stamp.clone(),
            );
            bound.evidence = next;
        }
        let epoch = f.evidence().compatibility_epoch;

        f.service.retry_reconcile_candidates();
        assert_eq!(
            f.service.reconcile_retry_stale.load(Ordering::SeqCst),
            1,
            "兼容性事实已变时旧重试必须作废"
        );
        assert!(f.service.reconcile_retries.lock().is_empty());
        assert_ne!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile)
        );
        assert_eq!(f.evidence().compatibility_epoch, epoch);
    }

    /// 管理写入口（禁用 / 修复）撤销待重试事实：旧重试不再落盘，也不再
    /// 触碰已被管理操作接管的绑定。
    #[test]
    fn management_write_drops_pending_reconcile_retry() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let scope = f.scope();
        let contention = inject_one_fence_busy(&f);
        f.rewrite_manifest(1, FixtureManifest::default());
        f.scan();
        assert!(f
            .service
            .reconcile_retries
            .lock()
            .contains_key(&scope.scope_id));
        release_fence_contention(&contention);

        f.service.invalidate_agent("codex");
        assert!(
            f.service.reconcile_retries.lock().is_empty(),
            "管理写入必须撤销该 agent 的待重试事实"
        );
        f.service.retry_reconcile_candidates();
        assert!(f.service.reconcile_retries.lock().is_empty());
        assert_ne!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile)
        );
    }

    /// 迟到旧重试：原绑定被换代替换（不同 key / 代号 / scope）后，旧重试
    /// 既不得写旧 scope，也不得把新绑定拖进持久冲突。
    #[test]
    fn stale_reconcile_retry_never_touches_a_replaced_binding() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let scope = f.scope();
        let contention = inject_one_fence_busy(&f);
        f.rewrite_manifest(1, FixtureManifest::default());
        f.scan();
        assert!(f
            .service
            .reconcile_retries
            .lock()
            .contains_key(&scope.scope_id));
        release_fence_contention(&contention);

        // 换代：旧绑定被新实例替换（新 key / 新代号 / 新 scope）。
        {
            let mut projection = f.service.projection.lock();
            let mut replaced = projection
                .bindings
                .remove(&f.key())
                .expect("原绑定必须存在");
            replaced.binding.instance.generation = "9999:99".into();
            replaced.scope_id = "replaced-scope".into();
            projection.bindings.insert("replaced".into(), replaced);
        }
        f.service.retry_reconcile_candidates();
        assert_eq!(
            f.service.reconcile_retry_stale.load(Ordering::SeqCst),
            1,
            "目标已换代时旧重试必须作废"
        );
        assert!(f.service.reconcile_retries.lock().is_empty());
        assert_ne!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile),
            "旧 scope 不得被迟到重试写脏"
        );
        assert_eq!(persisted_scope_state(&f, "replaced-scope"), None);
    }

    /// L286：重试前复核 `binding.is_current()`；已退出/失活实例不再落持久
    /// NeedsReconcile，同时保留内存 Conflict 并持续拒签自动写；锁暂忙则保留重试。
    #[test]
    fn reconcile_retry_skips_dead_instance_without_loosening_deny_and_keeps_lock_busy() {
        // 1) 锁暂忙（watcher 锁被占用）不是失效证据：候选保留，释放后照常落盘。
        {
            let f = CompatibilityFixture::new(1);
            let prompt = f.event("UserPromptSubmit", "turn-1");
            assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
            let scope = f.scope();
            let contention = inject_one_fence_busy(&f);
            f.rewrite_manifest(1, FixtureManifest::default());
            f.scan();
            assert!(f
                .service
                .reconcile_retries
                .lock()
                .contains_key(&scope.scope_id));
            release_fence_contention(&contention);

            {
                let _watcher_busy = f.service.watcher.lock();
                f.service.retry_reconcile_candidates();
                assert!(
                    f.service
                        .reconcile_retries
                        .lock()
                        .contains_key(&scope.scope_id),
                    "watcher 锁暂忙不得误删待重试事实"
                );
                assert_eq!(f.service.reconcile_retry_stale.load(Ordering::SeqCst), 0);
            }

            f.service.retry_reconcile_candidates();
            assert!(f.service.reconcile_retries.lock().is_empty());
            assert_eq!(
                persisted_scope_state(&f, &scope.scope_id),
                Some(observation::AutomationScopeState::NeedsReconcile)
            );
        }

        // 2) 实例已退出（watcher=Exited / writer 移除）：retry 不再落持久 NeedsReconcile，
        //    但内存 Conflict 与自动写入拒绝不得放松。
        {
            let f = CompatibilityFixture::new(1);
            let prompt = f.event("UserPromptSubmit", "turn-1");
            assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
            let scope = f.scope();
            let contention = inject_one_fence_busy(&f);
            f.rewrite_manifest(1, FixtureManifest::default());
            f.scan();
            assert!(f
                .service
                .reconcile_retries
                .lock()
                .contains_key(&scope.scope_id));
            release_fence_contention(&contention);

            {
                let mut watcher = f.service.watcher.lock();
                if let Some(entry) = watcher.get_mut("pane") {
                    entry.state = AgentRunState::Exited;
                }
            }
            assert!(!f.binding.is_current(&f.writers, &f.service.watcher));

            f.service.retry_reconcile_candidates();
            assert!(f.service.reconcile_retries.lock().is_empty());
            assert_eq!(f.service.reconcile_retry_stale.load(Ordering::SeqCst), 1);
            assert_eq!(
                f.service.reconcile_retry_exhausted.load(Ordering::SeqCst),
                0
            );
            assert_ne!(
                persisted_scope_state(&f, &scope.scope_id),
                Some(observation::AutomationScopeState::NeedsReconcile),
                "已退出实例不得在磁盘写脏 NeedsReconcile"
            );
            assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
            assert!(
                automatic_write_denied(&f),
                "绝不因跳过持久重试而放行自动写入"
            );
            assert!(!f.service.verify_target_binding(
                "pane",
                &f.generation,
                f.domain.registration_id()
            ));

            // 未入队时实例已退出也不应再排队。
            f.service.queue_reconcile_retry(&scope.scope_id);
            assert!(f.service.reconcile_retries.lock().is_empty());
        }
    }

    /// writer store 全局锁暂忙**不是**身份失效证据：当前性判定是三态
    /// （Valid / Busy / Invalid），Busy 必须保留待重试候选、不得计 stale，
    /// 释放锁后照常落持久 NeedsReconcile。
    #[test]
    fn reconcile_retry_keeps_candidate_while_writer_store_lock_is_busy() {
        let f = CompatibilityFixture::new(1);
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let scope = f.scope();
        let contention = inject_one_fence_busy(&f);
        f.rewrite_manifest(1, FixtureManifest::default());
        f.scan();
        assert!(f
            .service
            .reconcile_retries
            .lock()
            .contains_key(&scope.scope_id));
        release_fence_contention(&contention);

        // writer store 锁暂忙：判不出（Busy），不是「已失效」。
        f.writers.with_locked_inner_for_test(|| {
            f.service.retry_reconcile_candidates();
            assert!(
                f.service
                    .reconcile_retries
                    .lock()
                    .contains_key(&scope.scope_id),
                "writer store 锁暂忙不得误删待重试事实"
            );
            assert_eq!(
                f.service.reconcile_retry_stale.load(Ordering::SeqCst),
                0,
                "writer store 锁暂忙不得计为 stale"
            );
            assert_ne!(
                persisted_scope_state(&f, &scope.scope_id),
                Some(observation::AutomationScopeState::NeedsReconcile),
                "暂忙时不得写脏持久 NeedsReconcile"
            );
        });

        // 释放锁后照常落盘。
        f.service.retry_reconcile_candidates();
        assert!(f.service.reconcile_retries.lock().is_empty());
        assert_eq!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile)
        );
    }

    /// scope 级目标（同一 scope 下同身份锚的多个 Conflict 采集绑定）在
    /// writer store 锁暂忙时同样必须排队并保留：暂忙优先于「已失效」。
    #[test]
    fn scope_conflict_retry_is_queued_and_kept_while_writer_store_lock_is_busy() {
        let f = CompatibilityFixture::new(1);
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let scope = f.scope();
        {
            let mut projection = f.service.projection.lock();
            let base = projection.bindings[&f.key()].clone();
            projection
                .bindings
                .get_mut(&f.key())
                .unwrap()
                .evidence
                .state = BindingCompatibility::Conflict;
            // 同 scope、同 agent / 实例代号的第二个 Conflict 采集绑定。
            let mut sibling = base;
            sibling.binding.binding_epoch = "scope-sibling".into();
            sibling.evidence.state = BindingCompatibility::Conflict;
            projection.bindings.insert("scope-sibling".into(), sibling);
        }

        f.writers.with_locked_inner_for_test(|| {
            f.service.queue_reconcile_retry(&scope.scope_id);
            {
                let retries = f.service.reconcile_retries.lock();
                let retry = retries
                    .get(&scope.scope_id)
                    .expect("writer store 锁暂忙不得阻止 scope 级候选排队");
                assert!(
                    matches!(retry.goal, ReconcileGoal::ScopeConflict(_)),
                    "同 scope 多绑定必须走 scope 级目标"
                );
            }
            f.service.retry_reconcile_candidates();
            assert!(
                f.service
                    .reconcile_retries
                    .lock()
                    .contains_key(&scope.scope_id),
                "writer store 锁暂忙不得误删 scope 级待重试事实"
            );
            assert_eq!(
                f.service.reconcile_retry_stale.load(Ordering::SeqCst),
                0,
                "writer store 锁暂忙不得计为 stale"
            );
        });

        // 释放锁后按真实冲突落盘。
        f.service.retry_reconcile_candidates();
        assert!(f.service.reconcile_retries.lock().is_empty());
        assert_eq!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile)
        );
    }

    /// 精确目标：采样之后、落盘之前事实变化（原绑定恢复为 Stable）时，
    /// 迟到旧重试不得按采样时的旧事实写持久 needs_reconcile。
    #[test]
    fn exact_reconcile_retry_after_sampling_change_never_persists_stale_conflict() {
        let f = CompatibilityFixture::new(1);
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let scope = f.scope();
        let contention = inject_one_fence_busy(&f);
        f.rewrite_manifest(1, FixtureManifest::default());
        f.scan();
        assert!(f
            .service
            .reconcile_retries
            .lock()
            .contains_key(&scope.scope_id));
        release_fence_contention(&contention);

        // 采样窗口：原绑定恢复为 Stable，采样时的旧事实已不成立。
        let service = f.service.clone();
        let probe_service = service.clone();
        let key = f.key();
        *service.probe.lock() = Some(Box::new(move |phase| {
            if phase != CandidateProbe::AfterReconcileSampling {
                return;
            }
            let mut projection = probe_service.projection.lock();
            if let Some(bound) = projection.bindings.get_mut(&key) {
                bound.evidence.state = BindingCompatibility::Stable;
            }
        }));

        f.service.retry_reconcile_candidates();
        assert_ne!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile),
            "采样后事实已变，迟到旧重试不得写持久 needs_reconcile"
        );
        assert_eq!(
            f.service.reconcile_retry_stale.load(Ordering::SeqCst),
            1,
            "事实已变必须按 stale 作废，而不是按旧快照写盘"
        );
    }

    /// scope 级目标：采样之后、落盘之前事实变化（原 Conflict 候选全部恢复）
    /// 时，迟到旧重试同样不得写持久 needs_reconcile。
    #[test]
    fn scope_conflict_retry_after_sampling_change_never_persists_stale_conflict() {
        let f = CompatibilityFixture::new(1);
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let scope = f.scope();
        {
            let mut projection = f.service.projection.lock();
            let base = projection.bindings[&f.key()].clone();
            projection
                .bindings
                .get_mut(&f.key())
                .unwrap()
                .evidence
                .state = BindingCompatibility::Conflict;
            // 同 scope、同 agent / 实例代号的第二个 Conflict 采集绑定。
            let mut sibling = base;
            sibling.binding.binding_epoch = "scope-sibling".into();
            sibling.evidence.state = BindingCompatibility::Conflict;
            projection.bindings.insert("scope-sibling".into(), sibling);
        }
        f.service.queue_reconcile_retry(&scope.scope_id);
        {
            let retries = f.service.reconcile_retries.lock();
            assert!(
                matches!(
                    retries.get(&scope.scope_id).map(|r| &r.goal),
                    Some(ReconcileGoal::ScopeConflict(_))
                ),
                "同 scope 多绑定必须走 scope 级目标"
            );
        }

        // 采样窗口：原 Conflict 候选全部恢复为 Stable，采样时的旧事实已不成立。
        let service = f.service.clone();
        let probe_service = service.clone();
        let scope_id = scope.scope_id.clone();
        *service.probe.lock() = Some(Box::new(move |phase| {
            if phase != CandidateProbe::AfterReconcileSampling {
                return;
            }
            let mut projection = probe_service.projection.lock();
            let keys: Vec<String> = projection
                .bindings
                .iter()
                .filter(|(_, bound)| bound.scope_id == scope_id)
                .map(|(key, _)| key.clone())
                .collect();
            for key in keys {
                if let Some(bound) = projection.bindings.get_mut(&key) {
                    bound.evidence.state = BindingCompatibility::Stable;
                }
            }
        }));

        f.service.retry_reconcile_candidates();
        assert_ne!(
            persisted_scope_state(&f, &scope.scope_id),
            Some(observation::AutomationScopeState::NeedsReconcile),
            "采样后事实已变，迟到旧重试不得写持久 needs_reconcile"
        );
        assert_eq!(
            f.service.reconcile_retry_stale.load(Ordering::SeqCst),
            1,
            "事实已变必须按 stale 作废，而不是按旧快照写盘"
        );
    }

    /// L293：ScopeConflict 耗尽清理只给仍处于 Conflict 且符合身份锚的收集绑定
    /// 标 degraded，健康兄弟 / Checking / 异代 / 非采集绑定保持干净。
    #[test]
    fn give_up_reconcile_retry_scope_conflict_keeps_healthy_siblings_clean() {
        let f = CompatibilityFixture::new(1);
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let scope = f.scope();
        let healthy_key = "healthy-sibling".to_owned();
        let checking_key = "checking-sibling".to_owned();
        let other_gen_key = "other-gen-sibling".to_owned();
        let non_collecting_key = "non-collecting-sibling".to_owned();
        {
            let mut projection = f.service.projection.lock();
            let base = projection.bindings[&f.key()].clone();
            projection
                .bindings
                .get_mut(&f.key())
                .unwrap()
                .evidence
                .state = BindingCompatibility::Conflict;

            for (extra_key, state, collecting, generation) in [
                (
                    &healthy_key,
                    BindingCompatibility::Stable,
                    true,
                    f.generation.clone(),
                ),
                (
                    &checking_key,
                    BindingCompatibility::Checking,
                    true,
                    f.generation.clone(),
                ),
                (
                    &other_gen_key,
                    BindingCompatibility::Conflict,
                    true,
                    "9999:99".to_owned(),
                ),
                (
                    &non_collecting_key,
                    BindingCompatibility::Conflict,
                    false,
                    f.generation.clone(),
                ),
            ] {
                projection
                    .registry
                    .register_binding(extra_key, "codex", now_ms())
                    .unwrap();
                projection
                    .registry
                    .observe(extra_key, f.event("UserPromptSubmit", "turn-s"), now_ms())
                    .unwrap();
                let mut sibling = base.clone();
                sibling.binding.binding_epoch = extra_key.clone();
                sibling.evidence.state = state;
                sibling.collecting = collecting;
                sibling.binding.instance.generation = generation;
                projection.bindings.insert(extra_key.clone(), sibling);
            }
        }

        f.service.give_up_reconcile_retry(
            &scope.scope_id,
            &ReconcileGoal::ScopeConflict(ScopeConflictAnchor {
                scope_id: scope.scope_id.clone(),
                agent_id: "codex".into(),
                instance_generation: f.generation.clone(),
            }),
        );

        assert_eq!(
            f.service.reconcile_retry_exhausted.load(Ordering::SeqCst),
            1
        );
        let projection = f.service.projection.lock();
        assert!(
            projection.degraded.contains(&f.key()),
            "同锚的 Conflict 采集绑定必须标 degraded"
        );
        for untouched in [
            &healthy_key,
            &checking_key,
            &other_gen_key,
            &non_collecting_key,
        ] {
            assert!(
                !projection.degraded.contains(untouched),
                "非目标/健康兄弟 {untouched} 不得被粘性标 degraded"
            );
            assert_ne!(
                projection
                    .registry
                    .snapshot(untouched, now_ms())
                    .unwrap()
                    .observation_health,
                observation::ObservationHealth::Degraded,
                "非目标/健康兄弟 {untouched} 的 registry 健康度不得降级"
            );
        }
        drop(projection);
        assert!(automatic_write_denied(&f));
    }

    /// L294：ScopeConflict 表驱动回归 —— 覆盖容量耗尽多 key、按 anchor 撤销、
    /// 无 collecting Conflict 以及只剩非 collecting 绑定四类边界分支。
    #[test]
    fn scope_conflict_edge_branches_are_covered_table_driven() {
        #[derive(Clone, Copy)]
        enum Case {
            CapacityExhaustionMultiKey,
            InvalidateAgentByAnchor,
            NoCollectingConflict,
            OnlyNonCollectingBindings,
        }

        for case in [
            Case::CapacityExhaustionMultiKey,
            Case::InvalidateAgentByAnchor,
            Case::NoCollectingConflict,
            Case::OnlyNonCollectingBindings,
        ] {
            let f = CompatibilityFixture::new(1);
            assert_eq!(
                f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
                CandidateOutcome::Published
            );
            let scope = f.scope();
            f.duplicate_binding_for_same_installation();
            {
                let mut projection = f.service.projection.lock();
                projection
                    .registry
                    .register_binding("second", "codex", now_ms())
                    .unwrap();
                projection
                    .registry
                    .observe("second", f.event("UserPromptSubmit", "turn-2"), now_ms())
                    .unwrap();
            }

            match case {
                Case::CapacityExhaustionMultiKey => {
                    {
                        let mut projection = f.service.projection.lock();
                        for key in [f.key(), "second".to_owned()] {
                            projection.bindings.get_mut(&key).unwrap().evidence.state =
                                BindingCompatibility::Conflict;
                        }
                    }
                    let now = Instant::now();
                    {
                        let mut retries = f.service.reconcile_retries.lock();
                        for index in 0..QUEUE_LIMIT {
                            let id = format!("filler-{index}");
                            retries.insert(
                                id.clone(),
                                ReconcileRetry {
                                    scope_id: id.clone(),
                                    goal: ReconcileGoal::Exact(ReconcileTarget {
                                        pending_key: id.clone(),
                                        scope_id: id,
                                        agent_id: "codex".into(),
                                        instance_generation: "1:1".into(),
                                        compatibility_epoch: 0,
                                    }),
                                    attempts: 0,
                                    not_before: now,
                                },
                            );
                        }
                    }
                    f.service.queue_reconcile_retry(&scope.scope_id);
                    assert_eq!(
                        f.service.reconcile_retry_exhausted.load(Ordering::SeqCst),
                        1
                    );
                    let projection = f.service.projection.lock();
                    assert!(projection.degraded.contains(&f.key()));
                    assert!(projection.degraded.contains("second"));
                    drop(projection);
                    assert_ne!(
                        persisted_scope_state(&f, &scope.scope_id),
                        Some(observation::AutomationScopeState::NeedsReconcile)
                    );
                    assert!(automatic_write_denied(&f));
                }
                Case::InvalidateAgentByAnchor => {
                    {
                        let mut projection = f.service.projection.lock();
                        for key in [f.key(), "second".to_owned()] {
                            projection.bindings.get_mut(&key).unwrap().evidence.state =
                                BindingCompatibility::Conflict;
                        }
                    }
                    let contention = inject_one_fence_busy(&f);
                    f.service.escalate_reconcile(&scope.scope_id);
                    release_fence_contention(&contention);
                    f.service.reconcile_retries.lock().insert(
                        "other-agent-scope".into(),
                        ReconcileRetry {
                            scope_id: "other-agent-scope".into(),
                            goal: ReconcileGoal::ScopeConflict(ScopeConflictAnchor {
                                scope_id: "other-agent-scope".into(),
                                agent_id: "kimi-code".into(),
                                instance_generation: "2:2".into(),
                            }),
                            attempts: 0,
                            not_before: Instant::now(),
                        },
                    );
                    f.service.invalidate_agent("codex");
                    let retries = f.service.reconcile_retries.lock();
                    assert!(!retries.contains_key(&scope.scope_id));
                    assert!(retries.contains_key("other-agent-scope"));
                    drop(retries);
                    f.service.retry_reconcile_candidates();
                    assert_ne!(
                        persisted_scope_state(&f, &scope.scope_id),
                        Some(observation::AutomationScopeState::NeedsReconcile)
                    );
                }
                Case::NoCollectingConflict => {
                    // 排队前无 Conflict 收集绑定时不得入队。
                    f.service.queue_reconcile_retry(&scope.scope_id);
                    assert!(f.service.reconcile_retries.lock().is_empty());

                    // 排队后冲突全部恢复为非 Conflict，重试必须作废。
                    {
                        let mut projection = f.service.projection.lock();
                        for key in [f.key(), "second".to_owned()] {
                            projection.bindings.get_mut(&key).unwrap().evidence.state =
                                BindingCompatibility::Conflict;
                        }
                    }
                    let contention = inject_one_fence_busy(&f);
                    f.service.escalate_reconcile(&scope.scope_id);
                    release_fence_contention(&contention);
                    assert!(f
                        .service
                        .reconcile_retries
                        .lock()
                        .contains_key(&scope.scope_id));
                    {
                        let mut projection = f.service.projection.lock();
                        for key in [f.key(), "second".to_owned()] {
                            projection.bindings.get_mut(&key).unwrap().evidence.state =
                                BindingCompatibility::Checking;
                        }
                    }
                    f.service.retry_reconcile_candidates();
                    assert_eq!(f.service.reconcile_retry_stale.load(Ordering::SeqCst), 1);
                    assert!(f.service.reconcile_retries.lock().is_empty());
                    assert_ne!(
                        persisted_scope_state(&f, &scope.scope_id),
                        Some(observation::AutomationScopeState::NeedsReconcile)
                    );
                }
                Case::OnlyNonCollectingBindings => {
                    {
                        let mut projection = f.service.projection.lock();
                        for key in [f.key(), "second".to_owned()] {
                            projection.bindings.get_mut(&key).unwrap().evidence.state =
                                BindingCompatibility::Conflict;
                        }
                    }
                    let contention = inject_one_fence_busy(&f);
                    f.service.escalate_reconcile(&scope.scope_id);
                    release_fence_contention(&contention);
                    assert!(f
                        .service
                        .reconcile_retries
                        .lock()
                        .contains_key(&scope.scope_id));
                    {
                        let mut projection = f.service.projection.lock();
                        for key in [f.key(), "second".to_owned()] {
                            projection.bindings.get_mut(&key).unwrap().collecting = false;
                        }
                    }
                    // 仅剩非 collecting 绑定时，新排队直接跳过，既有重试作废。
                    f.service.retry_reconcile_candidates();
                    assert_eq!(f.service.reconcile_retry_stale.load(Ordering::SeqCst), 1);
                    assert!(f.service.reconcile_retries.lock().is_empty());
                    f.service.queue_reconcile_retry(&scope.scope_id);
                    assert!(f.service.reconcile_retries.lock().is_empty());
                    assert_ne!(
                        persisted_scope_state(&f, &scope.scope_id),
                        Some(observation::AutomationScopeState::NeedsReconcile)
                    );
                }
            }
        }
    }

    #[test]
    fn installation_conflict_persists_reconcile_and_transient_reads_stay_retryable() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let ticket = f.ticket();
        f.rewrite_manifest(1, FixtureManifest::default());
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        assert!(!ticket.is_current());
        let scope = f.scope();
        assert_eq!(
            scope.state,
            observation::AutomationScopeState::NeedsReconcile
        );
        let reopened = AutomaticContinuationFence::load(f.temp.path().join("scopes.json"), "epoch");
        assert_eq!(
            reopened
                .snapshots()
                .into_iter()
                .find(|current| current.scope_id == scope.scope_id)
                .unwrap()
                .state,
            observation::AutomationScopeState::NeedsReconcile,
            "真实冲突必须落盘"
        );
        // 配置修好但用户尚未解除：仍是冲突；扫描不得自动放行。
        f.rewrite_manifest(
            observation::adapters::ADAPTER_SCHEMA_V2,
            FixtureManifest::default(),
        );
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        assert!(matches!(
            f.service.fence.check(&scope.scope_id),
            Err(FenceError::NeedsReconcile)
        ));
        // 人工 resume 只进入 Checking；仍须当前 epoch 的真实事件。
        f.resume_scope();
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert!(!f.service.verify_target_binding(
            "pane",
            &f.generation,
            f.domain.registration_id()
        ));
        let fresh = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&fresh, 0), CandidateOutcome::Published);
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
        assert!(f.ticket().is_current());

        // 瞬时不可读：可重试 Checking、不写持久冲突；恢复后仍需真实事件。
        let manifest = f
            .temp
            .path()
            .join("agent-observation/installations/target.json");
        std::fs::remove_file(&manifest).unwrap();
        std::fs::create_dir(&manifest).unwrap();
        let epoch = f.evidence().compatibility_epoch;
        let ticket = f.ticket();
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert_eq!(
            f.evidence().compatibility_epoch,
            epoch,
            "瞬时失败不得推进 epoch"
        );
        assert!(!ticket.is_current(), "无法核验时也必须撤销自动写票");
        assert_eq!(f.scope().state, observation::AutomationScopeState::Open);
        std::fs::remove_dir(&manifest).unwrap();
        f.rewrite_manifest(
            observation::adapters::ADAPTER_SCHEMA_V2,
            FixtureManifest::default(),
        );
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        let fresh = f.event("UserPromptSubmit", "turn-3");
        assert_eq!(f.publish(&fresh, 0), CandidateOutcome::Published);
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
        assert!(f.ticket().is_current());
    }

    /// 原生事件路径与扫描共用同一证据：owned entry 缺失必须当场冲突并持久化。
    #[test]
    fn owned_entry_mismatch_conflicts_on_the_native_event_path() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        f.break_owned_entry();
        let next = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&next, 0), CandidateOutcome::Rejected);
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        let scope = f.scope();
        assert_eq!(
            scope.state,
            observation::AutomationScopeState::NeedsReconcile
        );
        let reopened = AutomaticContinuationFence::load(f.temp.path().join("scopes.json"), "epoch");
        assert_eq!(
            reopened
                .snapshots()
                .into_iter()
                .find(|current| current.scope_id == scope.scope_id)
                .unwrap()
                .state,
            observation::AutomationScopeState::NeedsReconcile
        );
        // 事件路径不推进 epoch：真实变化才推进；冲突本身保持现状。
        assert_eq!(f.evidence().compatibility_epoch, 0);
    }

    #[test]
    fn helper_hash_mismatch_conflicts_on_the_native_event_path() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        f.break_helper();
        let next = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&next, 0), CandidateOutcome::Rejected);
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        assert_eq!(
            f.scope().state,
            observation::AutomationScopeState::NeedsReconcile
        );
    }

    #[test]
    fn artifact_hash_mismatch_conflicts_on_the_native_event_path() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        f.break_artifact();
        let next = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&next, 0), CandidateOutcome::Rejected);
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        assert_eq!(
            f.scope().state,
            observation::AutomationScopeState::NeedsReconcile
        );
    }

    /// registry StaleBinding 必须独立于 adapter 冲突触发持久 needs_reconcile。
    #[test]
    fn stale_registry_binding_persists_reconcile() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        f.service
            .projection
            .lock()
            .registry
            .retire(&f.key(), now_ms());
        let next = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&next, 0), CandidateOutcome::Rejected);
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        let scope = f.scope();
        assert_eq!(
            scope.state,
            observation::AutomationScopeState::NeedsReconcile
        );
        let reopened = AutomaticContinuationFence::load(f.temp.path().join("scopes.json"), "epoch");
        assert_eq!(
            reopened
                .snapshots()
                .into_iter()
                .find(|current| current.scope_id == scope.scope_id)
                .unwrap()
                .state,
            observation::AutomationScopeState::NeedsReconcile
        );
    }

    /// 记住 pending / disabled / conflict 是三种不同状态：pending 与 disabled
    /// 只是可重试不可读，不制造持久冲突；conflict 才是真实冲突。
    #[test]
    fn pending_and_disabled_manifests_are_never_healthy() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let epoch = f.evidence().compatibility_epoch;
        f.rewrite_manifest(
            observation::adapters::ADAPTER_SCHEMA_V2,
            FixtureManifest {
                pending: true,
                ..Default::default()
            },
        );
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert_eq!(
            f.evidence().compatibility_epoch,
            epoch,
            "pending 不得推进 epoch"
        );
        f.rewrite_manifest(
            observation::adapters::ADAPTER_SCHEMA_V2,
            FixtureManifest {
                enabled: Some(false),
                ..Default::default()
            },
        );
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert_eq!(f.evidence().compatibility_epoch, epoch);
        assert_eq!(f.scope().state, observation::AutomationScopeState::Open);
        f.rewrite_manifest(
            observation::adapters::ADAPTER_SCHEMA_V2,
            FixtureManifest {
                conflict: true,
                ..Default::default()
            },
        );
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        assert_eq!(
            f.scope().state,
            observation::AutomationScopeState::NeedsReconcile
        );
    }

    /// 无关清单损坏不得毒化精确 installation 的扫描（不再遍历所有 manifest）。
    #[test]
    fn corrupt_unrelated_manifest_does_not_poison_the_bound_installation() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let ticket = f.ticket();
        std::fs::write(
            f.temp
                .path()
                .join("agent-observation/installations/other.json"),
            b"{not-json",
        )
        .unwrap();
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
        assert_eq!(f.evidence().compatibility_epoch, 0);
        assert!(ticket.is_current());
    }

    /// 真实配置证据变化：扫描推进 epoch、撤销旧票，变化前的旧候选失效，
    /// 当前 epoch 的新鲜事件才恢复 Stable。
    #[test]
    fn config_evidence_change_invalidates_epoch_and_old_ticket() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let ticket = f.ticket();
        f.rewrite_entry(serde_json::json!({
            "command": "kaya-agent-observer --event TurnStarted"
        }));
        let old_epoch_candidate = f.candidate(&f.event("UserPromptSubmit", "turn-2"), 0);
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert_eq!(f.evidence().compatibility_epoch, 1);
        assert!(!ticket.is_current(), "真实配置变化必须撤销旧票");
        assert_eq!(
            f.service.process_candidate_inner(&old_epoch_candidate),
            CandidateOutcome::Stale,
            "变化前捕获的旧 epoch 候选必须失效"
        );
        let fresh = f.candidate(&f.event("UserPromptSubmit", "turn-3"), 1);
        assert_eq!(
            f.service.process_candidate_inner(&fresh),
            CandidateOutcome::Published
        );
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
        assert!(f.ticket().is_current());
    }

    /// 空 owned-config 是写入中 / 瞬时清空：只能 Checking，绝不写持久冲突；
    /// 合法内容返回后仍需当前 epoch 的真实事件才能恢复 Stable。
    #[test]
    fn empty_owned_config_is_transient_and_recovers() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let ticket = f.ticket();
        std::fs::write(&f.config_path, b"").unwrap();
        // 事件路径：空文件只产生 Transient，不升级为冲突。
        let next = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&next, 0), CandidateOutcome::Published);
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert_eq!(f.evidence().compatibility_epoch, 0);
        assert_eq!(f.scope().state, observation::AutomationScopeState::Open);
        assert!(!ticket.is_current());
        // 扫描路径同样不写持久冲突。
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert_eq!(f.scope().state, observation::AutomationScopeState::Open);
        let reopened = AutomaticContinuationFence::load(f.temp.path().join("scopes.json"), "epoch");
        assert!(reopened
            .snapshots()
            .iter()
            .all(|scope| { scope.state != observation::AutomationScopeState::NeedsReconcile }));
        // 合法内容返回：扫描仍不恢复 Stable。
        f.rewrite_entry(f.entry_value.clone());
        f.scan();
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        let fresh = f.event("UserPromptSubmit", "turn-3");
        assert_eq!(f.publish(&fresh, 0), CandidateOutcome::Published);
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
        assert!(f.ticket().is_current());
    }

    /// 真正缺失的 owned-config 仍必须失败关闭为持久冲突。
    #[test]
    fn absent_owned_config_file_is_a_durable_conflict() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        std::fs::remove_file(&f.config_path).unwrap();
        let next = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&next, 0), CandidateOutcome::Rejected);
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        let scope = f.scope();
        assert_eq!(
            scope.state,
            observation::AutomationScopeState::NeedsReconcile
        );
        let reopened = AutomaticContinuationFence::load(f.temp.path().join("scopes.json"), "epoch");
        assert_eq!(
            reopened
                .snapshots()
                .into_iter()
                .find(|current| current.scope_id == scope.scope_id)
                .unwrap()
                .state,
            observation::AutomationScopeState::NeedsReconcile
        );
    }

    /// 采集 / compatibility epoch 过期的旧事件只进 compatibility_rejected，
    /// 不得增加 unbound_events 或把绑定标成 degraded；真实冲突仍走降级计数。
    #[test]
    fn stale_compatibility_events_are_not_channel_degradation() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let health_before = f.service.snapshot("codex")[0]
            .native_observation
            .observation_health;
        f.touch_cli();
        f.scan();
        // 旧 compatibility epoch。
        let mut stale = f.candidate(&f.event("SessionStart", "old"), 0);
        stale.compatibility_epoch = 0;
        f.service.process_candidate(stale);
        assert_eq!(f.service.compatibility_rejected_events(), 1);
        assert_eq!(f.service.unbound_events(), 0);
        assert_eq!(
            f.service.snapshot("codex")[0]
                .native_observation
                .observation_health,
            health_before,
            "旧 epoch 事件不得把绑定标成 degraded"
        );
        // 旧 collection epoch。
        let mut stale_collection = f.candidate(&f.event("UserPromptSubmit", "turn-2"), 1);
        stale_collection.collection_epoch = 999;
        f.service.process_candidate(stale_collection);
        assert_eq!(f.service.compatibility_rejected_events(), 2);
        assert_eq!(f.service.unbound_events(), 0);
        // 真实完整性冲突仍是通道降级（distinct）。
        f.break_helper();
        let conflict = f.candidate(&f.event("UserPromptSubmit", "turn-3"), 1);
        f.service.process_candidate(conflict);
        assert_eq!(f.service.compatibility_rejected_events(), 2);
        assert_eq!(f.service.unbound_events(), 1);
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
    }

    fn kimi_field_rejection() -> ObservationEvent {
        serde_json::from_value(serde_json::json!({
            "schema_version": observation::OBSERVATION_EVENT_SCHEMA_VERSION,
            "agent": "kimi-code",
            "adapter_schema": observation::adapters::ADAPTER_SCHEMA_V2,
            "contract_revision": observation::adapters::EVENT_CONTRACT_REVISION,
            "kind": "permission_resolved",
            "native_session_id": "session",
            "native_request_id": "/Users/secret"
        }))
        .unwrap()
    }

    /// 未绑定实例的字段非法事件：只计数，绝不创建 registry 条目、scope 或证据。
    #[test]
    fn scoped_rejection_on_unbound_instance_leaves_no_orphan() {
        let Some(f) = CompatibilityFixture::build("kimi-code", 1) else {
            return;
        };
        let invalid = kimi_field_rejection();
        assert_eq!(
            observation::adapters::classify_event("kimi-code", &invalid),
            Err(observation::adapters::EventRejection::Field(
                ObservationError::InvalidIdentifier
            )),
            "夹具必须命中字段级非法"
        );
        let mut candidate = f.candidate(&invalid, 0);
        candidate.validity = CandidateValidity::Field(ObservationError::InvalidIdentifier);
        f.service.process_candidate(candidate);
        assert_eq!(f.service.capability_rejected_events(), 1);
        assert_eq!(f.service.unbound_events(), 0);
        assert_eq!(f.service.compatibility_rejected_events(), 0);
        {
            let projection = f.service.projection.lock();
            assert!(projection.bindings.is_empty(), "不得伪造绑定实例");
            assert!(
                projection.registry.capability_evidence(&f.key()).is_none(),
                "未绑定事件不得留下 registry 条目"
            );
        }
        assert!(f.service.fence.snapshots().is_empty(), "不得创建 scope");
        assert!(f.service.pending.lock().is_empty());
        assert!(f.service.snapshot("kimi-code").is_empty());
        // 后续合法事件照常发布，能力表从 Unverified 起算：旧拒绝不留证据。
        assert_eq!(
            f.publish(&f.event("TurnStarted", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let view = f.service.snapshot("kimi-code")[0]
            .native_observation
            .clone();
        assert_eq!(
            view.capability_evidence[&observation::ObservationCapability::Start].state,
            observation::CapabilityState::Observed
        );
        assert_eq!(
            view.capability_evidence[&observation::ObservationCapability::PermissionResolution]
                .state,
            observation::CapabilityState::Unverified
        );
    }

    /// 已绑定实例的字段非法事件：只降级该能力，可见且不触发全局 mark_degraded。
    #[test]
    fn scoped_rejection_on_bound_instance_is_visible_without_global_degradation() {
        let Some(f) = CompatibilityFixture::build("kimi-code", 1) else {
            return;
        };
        assert_eq!(
            f.publish(&f.event("TurnStarted", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let mut candidate = f.candidate(&kimi_field_rejection(), 0);
        candidate.validity = CandidateValidity::Field(ObservationError::InvalidIdentifier);
        f.service.process_candidate(candidate);
        assert_eq!(f.service.capability_rejected_events(), 1);
        assert_eq!(f.service.unbound_events(), 0);
        assert_eq!(f.service.compatibility_rejected_events(), 0);
        assert!(
            !f.service.projection.lock().degraded.contains(&f.key()),
            "局部拒绝不得走全局 mark_degraded"
        );
        let view = f.service.snapshot("kimi-code")[0]
            .native_observation
            .clone();
        assert_eq!(
            view.observation_health,
            observation::ObservationHealth::Observed
        );
        let rejected =
            &view.capability_evidence[&observation::ObservationCapability::PermissionResolution];
        assert_eq!(rejected.state, observation::CapabilityState::Degraded);
        assert_eq!(rejected.reason_code.as_deref(), Some("invalid_identifier"));
        assert_eq!(
            rejected.last_observed_at_ms, None,
            "拒绝不写「最后接受事件」时间"
        );
        let start = &view.capability_evidence[&observation::ObservationCapability::Start];
        assert_eq!(start.state, observation::CapabilityState::Observed);
        assert!(start.last_observed_at_ms.is_some());
        assert_eq!(
            view.capability_evidence[&observation::ObservationCapability::TurnEnd].state,
            observation::CapabilityState::Unsupported
        );
        assert!(!view.capabilities.explicit_turn_end);
        assert_ne!(
            view.background_completeness,
            observation::BackgroundCompleteness::Snapshot
        );
    }

    /// 契约 / 协议维度不一致仍走 unbound，绝不进入能力拒绝计数。
    #[test]
    fn contract_mismatch_is_classified_as_unbound_not_scoped() {
        let Some(f) = CompatibilityFixture::build("kimi-code", 1) else {
            return;
        };
        let valid = f.event("TurnStarted", "turn-1");
        assert!(matches!(
            candidate_validity("kimi-code", &valid),
            Some(CandidateValidity::Valid)
        ));
        let mut mismatch = valid.clone();
        mismatch.adapter_schema += 1;
        assert_eq!(
            candidate_validity("kimi-code", &mismatch),
            None,
            "契约问题不得生成候选"
        );
        assert!(matches!(
            candidate_validity("kimi-code", &kimi_field_rejection()),
            Some(CandidateValidity::Field(
                ObservationError::InvalidIdentifier
            ))
        ));
        assert_eq!(f.service.capability_rejected_events(), 0);
        assert_eq!(f.service.unbound_events(), 0);
    }

    /// 首个 observe 失败时只丢弃本次新建的 registry 条目，历史与真实冲突不受影响。
    #[test]
    fn first_observe_failure_discards_only_the_new_registry_entry() {
        let Some(f) = CompatibilityFixture::build("kimi-code", 1) else {
            return;
        };
        let key = f.key();
        {
            let mut projection = f.service.projection.lock();
            assert!(projection
                .registry
                .register_binding(&key, "kimi-code", 0)
                .unwrap());
            assert!(discard_failed_registration(
                &mut projection,
                &key,
                true,
                ObservationError::CapacityExceeded
            ));
            assert!(
                projection.registry.capability_evidence(&key).is_none(),
                "本次新建的条目必须丢弃"
            );
        }
        assert_eq!(
            f.publish(&f.event("TurnStarted", "turn-1"), 0),
            CandidateOutcome::Published
        );
        {
            let mut projection = f.service.projection.lock();
            assert!(!discard_failed_registration(
                &mut projection,
                &key,
                false,
                ObservationError::CapacityExceeded
            ));
            assert!(
                projection.registry.capability_evidence(&key).is_some(),
                "已接受历史不得被丢弃"
            );
            assert!(!discard_failed_registration(
                &mut projection,
                &key,
                true,
                ObservationError::StaleBinding
            ));
            assert!(projection.registry.capability_evidence(&key).is_some());
        }
    }

    #[test]
    fn replaced_installation_requires_repair_and_never_rebinds_new_events() {
        let f = CompatibilityFixture::new(1);
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        f.replace_installation();
        f.scan();
        let bound = f.service.projection.lock().bindings[&f.key()].clone();
        assert_eq!(bound.installation_id, "install");
        assert_eq!(bound.config.installation_id, "replacement");
        assert_eq!(bound.evidence.state, BindingCompatibility::Checking);
        assert_eq!(
            bound.compatibility_reason,
            Some("observation_installation_replaced")
        );
        let snapshots = f.service.snapshot("codex");
        assert_eq!(
            snapshots[0].compatibility_reason,
            Some("observation_installation_replaced")
        );
        let event = f.event("UserPromptSubmit", "turn-2");
        let mut message = f.message(&event);
        message.installation_id = "replacement".into();
        assert!(
            !f.service.consent_current(&message),
            "新 installation id 不得自动继承旧绑定"
        );
    }

    /// L271：即使在扫描前/后执行 `refresh_consent` 加载了替换后的新同意，
    /// 仍必须保持旧 `installation_id` 并失败关闭为 Checking + `observation_installation_replaced`，
    /// 绝不自动重绑或放行新 ID 事件；`scan_targets` 仍保持可见，真实冲突会清除该原因。
    #[test]
    fn replaced_installation_after_refresh_consent_stays_checking_without_auto_rebinding() {
        let f = CompatibilityFixture::new(1);
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let ticket = f.ticket();
        assert!(ticket.is_current());

        // 磁盘清单被替换为新的 installation_id，随后调用 refresh_consent（尚未扫描）。
        f.replace_installation();
        f.service.refresh_consent().unwrap();

        let bound = f.service.projection.lock().bindings[&f.key()].clone();
        assert_eq!(
            bound.installation_id, "install",
            "refresh_consent 不得自动重绑为 replacement"
        );
        assert_eq!(bound.evidence.state, BindingCompatibility::Checking);
        assert_eq!(
            bound.compatibility_reason,
            Some("observation_installation_replaced")
        );
        assert!(!ticket.is_current(), "替换后必须撤销旧自动写票");
        assert_eq!(
            f.service.snapshot("codex")[0].compatibility_reason,
            Some("observation_installation_replaced")
        );

        // 即便 consents 已加载 replacement，新 ID 事件也绝不自动重绑或另建绑定/scope。
        let event = f.event("UserPromptSubmit", "turn-2");
        let mut replacement_candidate = f.candidate(&event, 1);
        replacement_candidate.message.installation_id = "replacement".into();
        replacement_candidate.pending_key =
            binding_key(&replacement_candidate.binding, "replacement", 1, 0);
        assert_eq!(
            f.service.process_candidate_inner(&replacement_candidate),
            CandidateOutcome::Rejected,
            "替换后必须先经显式 repair，新 ID 事件不得自动关联"
        );
        assert_eq!(f.service.projection.lock().bindings.len(), 1);
        assert_eq!(f.service.fence.snapshots().len(), 1);

        // 后续定期扫描不能丢失对该绑定的可见性，且仍维持 Checking + 替换原因。
        f.scan();
        let after_scan = f.service.projection.lock().bindings[&f.key()].clone();
        assert_eq!(after_scan.installation_id, "install");
        assert_eq!(after_scan.config.installation_id, "replacement");
        assert_eq!(after_scan.evidence.state, BindingCompatibility::Checking);
        assert_eq!(
            after_scan.compatibility_reason,
            Some("observation_installation_replaced")
        );

        // 真实完整性冲突（ScanOutcome::Conflict）必须清除替换原因并进入 NeedsReconcile。
        f.break_helper();
        f.scan();
        let conflicted = f.service.projection.lock().bindings[&f.key()].clone();
        assert_eq!(conflicted.evidence.state, BindingCompatibility::Conflict);
        assert_eq!(
            conflicted.compatibility_reason, None,
            "进入真实冲突后必须清除 observation_installation_replaced"
        );
        assert_eq!(f.service.snapshot("codex")[0].compatibility_reason, None);
    }

    /// 旧 compatibility epoch 的 Field 事件必须是 Stale：绝不能给新 epoch 写 Degraded。
    #[test]
    fn late_field_event_cannot_degrade_the_new_compatibility_epoch() {
        let Some(f) = CompatibilityFixture::build("kimi-code", 1) else {
            return;
        };
        assert_eq!(
            f.publish(&f.event("TurnStarted", "turn-1"), 0),
            CandidateOutcome::Published
        );
        f.touch_cli();
        f.scan();
        assert_eq!(f.evidence().compatibility_epoch, 1);
        let reset = f.service.snapshot("kimi-code")[0]
            .native_observation
            .clone();
        assert_eq!(
            reset.capability_evidence[&observation::ObservationCapability::PermissionResolution]
                .state,
            observation::CapabilityState::Unverified
        );
        let mut candidate = f.candidate(&kimi_field_rejection(), 0);
        candidate.validity = CandidateValidity::Field(ObservationError::InvalidIdentifier);
        f.service.process_candidate(candidate);
        assert_eq!(
            f.service.compatibility_rejected_events(),
            1,
            "旧 compatibility epoch 必须按 Stale 拒绝"
        );
        assert_eq!(
            f.service.capability_rejected_events(),
            0,
            "旧 epoch 事件不得计入能力拒绝"
        );
        assert_eq!(f.service.unbound_events(), 0);
        let view = f.service.snapshot("kimi-code")[0]
            .native_observation
            .clone();
        assert_eq!(
            view.capability_evidence[&observation::ObservationCapability::PermissionResolution]
                .state,
            observation::CapabilityState::Unverified,
            "旧 Field 事件不得写进新 epoch 证据"
        );
        assert_eq!(
            view.capability_evidence[&observation::ObservationCapability::PermissionResolution]
                .reason_code,
            None
        );
    }

    /// 管理线程在证据刷新之后、scoped rejection / registry observe 之前推进
    /// compatibility epoch：本次候选必须返回 Stale，不得写入新观测或恢复 Stable。
    #[test]
    fn epoch_advance_before_registry_observe_returns_stale() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let before = f.service.snapshot("codex");
        {
            let service = f.service.clone();
            let key = f.key();
            *f.service.probe.lock() = Some(Box::new(move |phase| {
                if matches!(phase, CandidateProbe::BeforeRegistryObserve) {
                    // 模拟管理线程 / 扫描在两者之间推进 epoch 并撤销旧票。
                    service.mark_evidence_changed(&key, None, None, None);
                }
            }));
        }
        let stop = f.event("Stop", "turn-2");
        f.service.process_candidate(f.candidate(&stop, 0));
        assert_eq!(f.service.compatibility_rejected_events(), 1);
        assert_eq!(f.service.unbound_events(), 0);
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert_eq!(f.evidence().compatibility_epoch, 1);
        let after = f.service.snapshot("codex");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].compatibility_epoch, 1);
        // epoch 推进只重置 supported 能力证据；读屏事实必须整对象不变。
        let mut before_facts = before[0].native_observation.clone();
        let mut after_facts = after[0].native_observation.clone();
        before_facts.capability_evidence.clear();
        after_facts.capability_evidence.clear();
        assert_eq!(
            before_facts, after_facts,
            "迟到的旧 epoch 候选不得写入任何新观测"
        );
        assert_eq!(f.scope().state, observation::AutomationScopeState::Open);
        // 当前 epoch 的新鲜事件仍可恢复，旧候选不永久污染绑定。
        *f.service.probe.lock() = None;
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-3"), 1),
            CandidateOutcome::Published
        );
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
    }

    /// 最终 epoch 复核通过之后、取投影锁之前仍可能推进 epoch：锁内必须再比较
    /// 一次，迟到的候选不得进入 registry.observe，也不得把证据写进新 epoch。
    #[test]
    fn epoch_advance_between_precheck_and_registry_lock_returns_stale() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let before = f.service.snapshot("codex");
        assert_eq!(
            before[0].native_observation.capability_evidence
                [&observation::ObservationCapability::StopCandidate]
                .state,
            observation::CapabilityState::Unverified
        );
        {
            let service = f.service.clone();
            let key = f.key();
            *f.service.probe.lock() = Some(Box::new(move |phase| {
                if matches!(phase, CandidateProbe::BeforeRegistryLock) {
                    // 模拟管理线程在前置复核与取投影锁之间推进 epoch。
                    service.mark_evidence_changed(&key, None, None, None);
                }
            }));
        }
        let stop = f.event("Stop", "turn-2");
        f.service.process_candidate(f.candidate(&stop, 0));
        assert_eq!(
            f.service.compatibility_rejected_events(),
            1,
            "锁内发现的旧 epoch 必须按 Stale 拒绝"
        );
        assert_eq!(f.service.unbound_events(), 0);
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert_eq!(f.evidence().compatibility_epoch, 1);
        let after = f.service.snapshot("codex");
        assert_eq!(after.len(), 1);
        // StopCandidate 能力仍必须是新 epoch 重置后的 Unverified：没有写入新证据。
        assert_eq!(
            after[0].native_observation.capability_evidence
                [&observation::ObservationCapability::StopCandidate]
                .state,
            observation::CapabilityState::Unverified,
            "旧 epoch 事件不得写进新 epoch 的能力证据"
        );
        let mut before_facts = before[0].native_observation.clone();
        let mut after_facts = after[0].native_observation.clone();
        before_facts.capability_evidence.clear();
        after_facts.capability_evidence.clear();
        assert_eq!(before_facts, after_facts, "不得写入任何新观测");
        // 当前 epoch 的新鲜事件仍可恢复。
        *f.service.probe.lock() = None;
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-3"), 1),
            CandidateOutcome::Published
        );
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
    }

    /// 没有可探测精确入口（StampRead::Absent）时，仅配置证据变化也不得把
    /// `executable_stamp` 伪造成 `Some([])`。
    #[test]
    fn absent_executable_stamp_stays_none_after_config_change() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        {
            let mut projection = f.service.projection.lock();
            let bound = projection.bindings.get_mut(&f.key()).unwrap();
            bound.binding.version_invocation = None;
            bound.evidence.executable_stamp = None;
        }
        f.rewrite_entry(serde_json::json!({
            "command": "kaya-agent-observer --event TurnStarted"
        }));
        f.scan();
        assert_eq!(f.evidence().compatibility_epoch, 1);
        assert_eq!(
            f.evidence().executable_stamp,
            None,
            "Absent 必须保持 None，而不是 Some([])"
        );
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        // 配置已同步到 bound：下一轮无变化扫描不得再推进 epoch。
        f.scan();
        assert_eq!(f.evidence().compatibility_epoch, 1);
    }

    /// 更早的 collecting 绑定仍引用同一 scope 时，任何 settle 都不得退休它。
    #[test]
    fn settling_never_retires_a_scope_shared_with_an_older_binding() {
        let Some(f) = CompatibilityFixture::build("kimi-code", 1) else {
            return;
        };
        assert_eq!(
            f.publish(&f.event("TurnStarted", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let scope = f.scope();
        assert_eq!(scope.state, observation::AutomationScopeState::Open);
        f.service.settle_unbound_registration(&scope);
        let surviving = f
            .service
            .fence
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == scope.scope_id)
            .expect("更早绑定的 scope 不得被退休");
        assert_eq!(surviving.state, observation::AutomationScopeState::Open);
        assert!(f.service.projection.lock().bindings.contains_key(&f.key()));
        assert_eq!(f.service.snapshot("kimi-code").len(), 1);
    }

    /// 无主的新 scope 必须被退休或持久限制，绝不留在 Open。
    #[test]
    fn unowned_new_scope_is_settled_or_restricted_never_open() {
        let Some(f) = CompatibilityFixture::build("kimi-code", 1) else {
            return;
        };
        let orphan = f
            .service
            .fence
            .register(
                ScopeIdentity::new(
                    "device",
                    "boot",
                    "install-orphan",
                    42,
                    4_242,
                    "pane-orphan",
                    "1:4242",
                    "writer-orphan",
                    "writer-orphan",
                )
                .unwrap(),
                InitialScopeState::Open,
            )
            .unwrap();
        assert_eq!(orphan.state, observation::AutomationScopeState::Open);
        f.service.settle_unbound_registration(&orphan);
        let remaining = f
            .service
            .fence
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == orphan.scope_id);
        assert!(
            remaining
                .as_ref()
                .is_none_or(|scope| scope.state != observation::AutomationScopeState::Open),
            "无主 scope 不得以 Open 静默留下: {remaining:?}"
        );
    }

    /// 无法证明原 CLI 身份的事件仍只计 unbound：不伪造 capability 证据或 scope。
    #[test]
    fn unbound_identity_creates_no_capability_evidence() {
        let Some(f) = CompatibilityFixture::build("kimi-code", 1) else {
            return;
        };
        let mut candidate = f.candidate(&f.event("TurnStarted", "turn-1"), 0);
        candidate.binding.cli_identity.pid = 4_000_000;
        f.service.process_candidate(candidate);
        assert_eq!(f.service.unbound_events(), 1);
        assert_eq!(f.service.capability_rejected_events(), 0);
        {
            let projection = f.service.projection.lock();
            assert!(projection.bindings.is_empty());
            assert!(projection.registry.capability_evidence(&f.key()).is_none());
        }
        assert!(f.service.fence.snapshots().is_empty());
        assert!(f.service.snapshot("kimi-code").is_empty());
    }

    /// display-only 摘要：当前性判定暂忙（writer store / watcher 锁 Busy）不得
    /// 把活实例从 IPC / peer 摘要里隐藏 —— 暂忙不是消失；确实退出才过滤。
    #[test]
    fn snapshot_keeps_instance_while_currentness_check_is_busy() {
        let f = CompatibilityFixture::new(1);
        assert_eq!(
            f.publish(&f.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        let before = f.service.snapshot("codex");
        assert_eq!(before.len(), 1, "活实例必须出现在摘要里");

        // writer store 全局锁暂忙：三态判定是 Busy，摘要保留既有显示事实。
        let busy = f
            .writers
            .with_locked_inner_for_test(|| f.service.snapshot("codex"));
        assert_eq!(busy.len(), 1, "writer store 锁暂忙不得把活实例从摘要里隐藏");
        assert_eq!(busy[0].tab_id, before[0].tab_id);
        assert_eq!(busy[0].generation, before[0].generation);
        assert_eq!(busy[0].compatibility, before[0].compatibility);
        assert_eq!(
            busy[0].native_observation.observation_health,
            before[0].native_observation.observation_health,
            "暂忙不得改写既有显示事实"
        );

        // watcher 锁暂忙：同样是 Busy，摘要同样保留。
        let watcher_busy = {
            let _watcher = f.service.watcher.lock();
            f.service.snapshot("codex")
        };
        assert_eq!(
            watcher_busy.len(),
            1,
            "watcher 锁暂忙不得把活实例从摘要里隐藏"
        );

        // 实例确实退出（Invalid）：摘要仍按既有行为过滤掉。
        {
            let mut watcher = f.service.watcher.lock();
            if let Some(entry) = watcher.get_mut("pane") {
                entry.state = AgentRunState::Exited;
            }
        }
        assert!(
            f.service.snapshot("codex").is_empty(),
            "已退出实例必须继续从摘要里消失"
        );
    }

    /// 同一 installation 的多个绑定只读取一次证据，结果分别应用到原绑定。
    #[test]
    fn scan_groups_by_installation_and_reads_evidence_once() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        f.duplicate_binding_for_same_installation();
        f.service.evidence_reads.store(0, Ordering::SeqCst);
        f.touch_cli();
        let applied = f
            .service
            .run_installation_scan(EvidenceBudget::new(EVIDENCE_BUDGET_BYTES));
        assert_eq!(applied, 2, "两个原绑定都必须应用本轮结果");
        assert_eq!(
            f.service.evidence_reads.load(Ordering::SeqCst),
            1,
            "同一 installation 只读取一次权威证据"
        );
        let projection = f.service.projection.lock();
        for key in [f.key(), "second".to_owned()] {
            assert_eq!(
                projection.bindings[&key].evidence.compatibility_epoch, 1,
                "每个原绑定都必须按身份应用同一组结果"
            );
            assert_eq!(
                projection.bindings[&key].evidence.state,
                BindingCompatibility::Checking
            );
        }
    }

    /// 预算不足必须在读取前判成 Unreadable，而不是伪造冲突。
    #[test]
    fn scan_budget_exhaustion_is_unreadable_not_conflict() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let applied = f.scan_with_budget(0);
        assert_eq!(applied, 1);
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        assert_eq!(f.evidence().compatibility_epoch, 0);
        assert_eq!(f.scope().state, observation::AutomationScopeState::Open);
        let reopened = AutomaticContinuationFence::load(f.temp.path().join("scopes.json"), "epoch");
        assert!(reopened
            .snapshots()
            .iter()
            .all(|scope| { scope.state != observation::AutomationScopeState::NeedsReconcile }));
    }

    /// 探测期间入口再次变化时必须记录探测后的 stamp，避免下一条事件必然再推进 epoch。
    #[test]
    fn probe_change_during_probe_records_post_probe_stamp() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let touched = Arc::new(AtomicBool::new(false));
        {
            let touched = touched.clone();
            let cli = f.cli_path.clone();
            *f.service.probe.lock() = Some(Box::new(move |phase| {
                if matches!(phase, CandidateProbe::VersionProbe)
                    && !touched.swap(true, Ordering::SeqCst)
                {
                    let later = SystemTime::now() + Duration::from_secs(8);
                    std::fs::File::open(&cli)
                        .unwrap()
                        .set_modified(later)
                        .unwrap();
                }
            }));
        }
        f.touch_cli();
        let changed = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&changed, 0), CandidateOutcome::Stale);
        assert_eq!(f.evidence().compatibility_epoch, 1);
        let recorded = f.evidence().executable_stamp.unwrap()[0].modified;
        assert_eq!(
            recorded,
            f.cli_modified(),
            "必须记录探测后的 stamp，而不是探测前的旧 stamp"
        );
        // 下一条当前 epoch 事件不得再因探测前 stamp 触发一次 epoch 推进。
        let fresh = f.event("UserPromptSubmit", "turn-3");
        assert_eq!(f.publish(&fresh, 1), CandidateOutcome::Published);
        assert_eq!(f.evidence().compatibility_epoch, 1);
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
    }

    /// 冲突时记录权威清单证据：人工 resume 后不得因旧 bound.config 再推进一次 epoch。
    #[test]
    fn conflict_records_authoritative_evidence_and_resume_does_not_rebump() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let old_config = f.service.projection.lock().bindings[&f.key()]
            .config
            .clone();
        let new_value = serde_json::json!({
            "command": "kaya-agent-observer --event TurnStarted"
        });
        f.rewrite_entry(new_value.clone());
        f.break_owned_entry();
        let next = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&next, 0), CandidateOutcome::Rejected);
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        assert_eq!(f.evidence().compatibility_epoch, 0);
        let recorded = f.service.projection.lock().bindings[&f.key()]
            .config
            .clone();
        assert_ne!(recorded, old_config, "冲突必须记录权威清单证据");
        f.rewrite_entry(new_value);
        f.resume_scope();
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);
        let fresh = f.event("UserPromptSubmit", "turn-3");
        assert_eq!(f.publish(&fresh, 0), CandidateOutcome::Published);
        assert_eq!(
            f.evidence().compatibility_epoch,
            0,
            "人工 resume 后不得因陈旧 bound.config 再推进 epoch"
        );
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);
    }

    /// 原生 Interrupt pause 优先：即使随后出现真实冲突，也不得改写为 NeedsReconcile。
    #[test]
    fn interrupt_pause_wins_over_evidence_conflict() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let interrupt = f.event("Interrupt", "turn-1");
        assert_eq!(f.publish(&interrupt, 0), CandidateOutcome::Published);
        let paused = f.scope();
        assert_eq!(paused.state, observation::AutomationScopeState::Paused);
        assert_eq!(paused.reason, FenceReason::NativeInterrupt);
        f.break_helper();
        let conflict = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&conflict, 0), CandidateOutcome::Rejected);
        assert_eq!(f.evidence().state, BindingCompatibility::Conflict);
        let scope = f.scope();
        assert_eq!(scope.state, observation::AutomationScopeState::Paused);
        assert_eq!(scope.reason, FenceReason::NativeInterrupt);
        let reopened = AutomaticContinuationFence::load(f.temp.path().join("scopes.json"), "epoch");
        let persisted = reopened
            .snapshots()
            .into_iter()
            .find(|current| current.scope_id == scope.scope_id)
            .unwrap();
        assert_eq!(persisted.state, observation::AutomationScopeState::Paused);
        assert_eq!(persisted.reason, FenceReason::NativeInterrupt);
    }

    /// 首个未绑定事件即冲突：失败关闭并计入 unbound 诊断，不伪造 binding / scope。
    #[test]
    fn first_event_conflict_is_counted_without_binding_or_scope() {
        let f = CompatibilityFixture::new(1);
        f.break_helper();
        let first = f.candidate(&f.event("UserPromptSubmit", "turn-1"), 0);
        f.service.process_candidate(first);
        assert_eq!(f.service.unbound_events(), 1);
        assert_eq!(f.service.compatibility_rejected_events(), 0);
        assert!(f.service.projection.lock().bindings.is_empty());
        assert!(f.service.fence.snapshots().is_empty());
    }

    /// 统一投影的执行边界 tripwire（阶段 2 收尾）：改变投影内容（后续 Hook
    /// 事件驱动回合 / 活动 / pending 槽变化）不撤销已签的 AutomaticWriteCheck、
    /// 不推进 scope revision、不改写域身份；真实中断只能保守否决，暂停期继续
    /// 上报投影内容也只能 denied —— 投影永远签不出 permit，许可只由 fence +
    /// 原身份检查给出。
    #[test]
    fn projection_content_changes_preserve_ticket_scope_revision_and_writer_identity() {
        use kaya_core::pty::writer_store::CurrentWriterState;
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        let ticket = f.ticket();
        let scope = f.scope();
        assert_eq!(scope.state, observation::AutomationScopeState::Open);

        // 投影输入真的变化：同一实例上报新回合，native_turn_id 推进。
        let turn_before = f.service.snapshot("codex")[0]
            .native_observation
            .native_turn_id
            .clone();
        let second = f.event("UserPromptSubmit", "turn-2");
        assert_eq!(f.publish(&second, 0), CandidateOutcome::Published);
        let turn_after = f.service.snapshot("codex")[0]
            .native_observation
            .native_turn_id
            .clone();
        assert_ne!(
            turn_before, turn_after,
            "投影输入必须真的变化（防恒真断言）"
        );

        // 旧票、scope revision 与写域身份逐字不变。
        assert!(
            ticket.is_current(),
            "投影内容变化不得撤销已签 AutomaticWriteCheck"
        );
        let scope_after = f.scope();
        assert_eq!(
            scope_after.revision, scope.revision,
            "scope revision 不得被投影内容变化推进"
        );
        assert_eq!(scope_after.state, observation::AutomationScopeState::Open);
        assert_eq!(
            f.writers.current_writer_state("pane", &f.domain, &f.writer),
            CurrentWriterState::Current,
            "写域身份与存活状态不变"
        );
        assert!(
            f.ticket().is_current(),
            "重签仍走原 fence：投影不参与许可判定"
        );

        // 保守否决：真实中断暂停后，即便继续上报改变投影的事件也只能 denied；
        // 显式恢复后，健康事件同样不替投影「签发 permit」。
        let interrupt = f.event("Interrupt", "turn-2");
        assert_eq!(f.publish(&interrupt, 0), CandidateOutcome::Published);
        assert_eq!(f.scope().state, observation::AutomationScopeState::Paused);
        assert_eq!(f.scope().reason, FenceReason::NativeInterrupt);
        assert!(
            f.writers
                .automatic_continuation_check("pane", &f.generation, &f.domain, &f.agent_id)
                .is_err(),
            "暂停期只能保守否决：任何投影状态都不得签发 permit"
        );
        let third = f.event("UserPromptSubmit", "turn-3");
        assert_eq!(f.publish(&third, 0), CandidateOutcome::Published);
        assert!(
            f.writers
                .automatic_continuation_check("pane", &f.generation, &f.domain, &f.agent_id)
                .is_err(),
            "暂停期继续上报投影内容仍只能 denied"
        );
        f.resume_scope();
        assert!(
            f.ticket().is_current(),
            "显式恢复后许可由原检查路径重建，不来自投影"
        );
    }

    #[test]
    fn busy_validity_after_new_open_registration_leaves_no_unbound_open_scope() {
        let f = CompatibilityFixture::new(1);
        let candidate = f.candidate(&f.event("UserPromptSubmit", "turn-1"), 0);
        let (lock_tx, lock_rx) = std::sync::mpsc::channel::<()>();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let contended_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let locked_rx = std::sync::Mutex::new(Some(locked_rx));
            let release_tx_probe = release_tx.clone();
            let contended_once = contended_once.clone();
            *f.service.probe.lock() = Some(Box::new(move |phase| match phase {
                CandidateProbe::AfterRegistration => {
                    if !contended_once.swap(true, Ordering::SeqCst) {
                        let _ = lock_tx.send(());
                        if let Some(rx) = locked_rx.lock().unwrap().take() {
                            let _ = rx.recv();
                        }
                    }
                }
                CandidateProbe::BeforeFailureFinalization => {
                    let _ = release_tx_probe.send(());
                }
                _ => {}
            }));
        }
        std::thread::scope(|s| {
            let service = &f.service;
            let release_tx_after = release_tx.clone();
            s.spawn(move || {
                if lock_rx.recv().is_ok() {
                    let _watcher_guard = service.watcher.lock();
                    let _ = locked_tx.send(());
                    let _ = release_rx.recv();
                }
            });
            service.process_candidate(candidate);
            *service.probe.lock() = None;
            let _ = release_tx_after.send(());
        });
        assert!(
            contended_once.load(Ordering::SeqCst),
            "必须触发登记后 Busy 竞争路径"
        );
        assert!(f.service.projection.lock().bindings.is_empty());
        assert!(
            f.service
                .fence
                .snapshots()
                .iter()
                .all(|scope| scope.state != observation::AutomationScopeState::Open),
            "持续 Busy 退场后不得遗留无主 Open scope"
        );
    }

    #[test]
    fn revoked_consent_after_new_open_registration_leaves_no_unbound_open_scope() {
        let f = CompatibilityFixture::new(1);
        let candidate = f.candidate(&f.event("UserPromptSubmit", "turn-1"), 0);
        {
            let service = f.service.clone();
            *f.service.probe.lock() = Some(Box::new(move |phase| {
                if matches!(phase, CandidateProbe::AfterRegistration) {
                    service.consents.write().clear();
                }
            }));
        }
        f.service.process_candidate(candidate);
        *f.service.probe.lock() = None;
        assert!(f.service.projection.lock().bindings.is_empty());
        assert!(
            f.service
                .fence
                .snapshots()
                .iter()
                .all(|scope| scope.state != observation::AutomationScopeState::Open),
            "登记后并发撤 consent 拒绝时不得遗留无主 Open scope"
        );
    }

    #[test]
    fn invalid_validity_after_new_open_registration_retires_scope_without_needs_reconcile() {
        let f = CompatibilityFixture::new(1);
        let candidate = f.candidate(&f.event("UserPromptSubmit", "turn-1"), 0);
        {
            let writers = f.writers.clone();
            let pane_id = f.binding.instance.pane_id.clone();
            *f.service.probe.lock() = Some(Box::new(move |phase| {
                if matches!(phase, CandidateProbe::AfterRegistration) {
                    writers.remove(&pane_id);
                }
            }));
        }
        f.service.process_candidate(candidate);
        *f.service.probe.lock() = None;
        assert!(f.service.projection.lock().bindings.is_empty());
        assert!(
            f.service.fence.snapshots().is_empty(),
            "新建未绑定 Open scope 遇到 BindingValidity::Invalid 应干净退休，不得遗留 Open 或幽灵 NeedsReconcile"
        );
    }

    #[test]
    fn unlinked_cli_events_stay_bound_and_stable_while_non_unlinked_loss_is_rejected() {
        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);

        let next_event = f.event("PreToolUse", "turn-2");
        let mut unlinked_candidate = f.candidate(&next_event, 0);
        unlinked_candidate.binding.version_invocation = None;
        unlinked_candidate.binding.cli_executable_unlinked = true;
        assert_eq!(
            f.service.process_candidate_inner(&unlinked_candidate),
            CandidateOutcome::Published,
            "verified unlinked CLI events must remain bound"
        );
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);

        let rejected_event = f.event("PreToolUse", "turn-3");
        let mut non_unlinked_loss = f.candidate(&rejected_event, 0);
        non_unlinked_loss.binding.version_invocation = None;
        non_unlinked_loss.binding.cli_executable_unlinked = false;
        assert_eq!(
            f.service.process_candidate_inner(&non_unlinked_loss),
            CandidateOutcome::Rejected,
            "losing version_invocation without verified unlink must fail closed"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn scan_keeps_stable_when_bound_cli_binary_is_unlinked_and_deleted_but_still_detects_config_change(
    ) {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::io::{BufRead, BufReader};
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cli.c");
        let versioned = dir.path().join("2.1.336");
        let link = dir.path().join("claude");
        std::fs::write(
            &src,
            "#include <stdio.h>\n#include <unistd.h>\nint main(void) {\n  pid_t child = fork();\n  if (child == 0) { return getchar() == EOF; }\n  printf(\"%d\\n\", (int)child);\n  fflush(stdout);\n  return getchar() == EOF;\n}\n",
        )
        .unwrap();
        assert!(Command::new("cc")
            .arg(&src)
            .arg("-o")
            .arg(&versioned)
            .status()
            .unwrap()
            .success());
        std::os::unix::fs::symlink(&versioned, &link).unwrap();

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let command = CommandBuilder::new(&link);
        let mut child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);

        let mut line = String::new();
        BufReader::new(pair.master.try_clone_reader().unwrap())
            .read_line(&mut line)
            .unwrap();
        let helper_pid: u32 = line.trim().parse().unwrap();
        let cli_pid = child.process_id().unwrap();
        let cli_identity = native::sample_process(cli_pid).unwrap().identity;
        let exec_path = native::process_exec_path(cli_identity).unwrap();

        let f = CompatibilityFixture::new(1);
        let prompt = f.event("UserPromptSubmit", "turn-1");
        assert_eq!(f.publish(&prompt, 0), CandidateOutcome::Published);
        assert_eq!(f.evidence().state, BindingCompatibility::Stable);

        {
            let mut projection = f.service.projection.lock();
            let bound = projection.bindings.get_mut(&f.key()).unwrap();
            bound.binding.cli_identity = cli_identity;
            bound.binding.version_invocation =
                Some(observation::identity::ExactVersionInvocation {
                    executable: versioned.clone(),
                    script: None,
                });
            bound
                .binding
                .set_cli_exec_path_for_test(Some(exec_path.clone()));
        }

        // Simulate auto-update deleting the old versioned binary without replacing it in place
        std::fs::remove_file(&versioned).unwrap();
        assert_eq!(
            native::process_executable(cli_identity),
            Some(native::ProcessExecutable::UnlinkedExecPath(exec_path))
        );

        f.scan();
        assert_eq!(
            f.evidence().state,
            BindingCompatibility::Stable,
            "verified unlinked CLI must stay Stable across 30s scan"
        );
        assert_eq!(f.evidence().compatibility_epoch, 0);

        // Owned config changes must still advance epoch and flip to Checking while unlinked
        f.rewrite_entry(serde_json::json!({
            "command": "kaya-agent-observer --event TurnStarted"
        }));
        f.scan();
        assert_eq!(f.evidence().compatibility_epoch, 1);
        assert_eq!(f.evidence().state, BindingCompatibility::Checking);

        // Contrast: live process with missing cli_path still flips to Checking
        let live_fixture = CompatibilityFixture::new(1);
        assert_eq!(
            live_fixture.publish(&live_fixture.event("UserPromptSubmit", "turn-1"), 0),
            CandidateOutcome::Published
        );
        std::fs::remove_file(&live_fixture.cli_path).unwrap();
        live_fixture.scan();
        assert_eq!(
            live_fixture.evidence().state,
            BindingCompatibility::Checking
        );

        unsafe {
            libc::kill(helper_pid as i32, libc::SIGTERM);
        }
        let _ = child.kill();
        drop(pair.master);
        let _ = child.wait();
    }
}
