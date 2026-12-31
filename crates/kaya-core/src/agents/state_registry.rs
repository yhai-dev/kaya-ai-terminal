//! crates/kaya-core/src/agents/state_registry.rs
//! AgentStateRegistry — 运行中 coding agent 的统一实时状态注册表
//! (2026-09-23,v2.4.0;设计 docs/superpowers/specs/2026-09-23-agent-situation-awareness-design.md §4.1)
//!
//! 单一事实源:watcher 事件经 `RegistrySink`(挂 AgentStatusSinkRegistry
//! 扇出)写入,agent loop 三入口(桌面/IM/远程)回合开始时读快照注入
//! LLM 上下文。payload 到达 sink 时已过 scrub + finalize,可直接进上下文。
//! 纯内存,不落盘。
//!
//! 注意(2026-09-24,发版评审 I-1):条目里的 `ui_status` 是事件发出那
//! 一刻 finalize 的,模型段可能来自当时的模型库绑定兜底 —— 绑定变更后
//! 它即陈旧,由 watcher 主循环的模型库 mtime 哨兵重新 finalize + 重发
//! status_update 自愈(见 src-tauri interaction_watch_tauri.rs)。不要把
//! 注册表当权威模型源。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::agents::observation::screen::{PatternHealthSnapshot, ScreenObservation};
use crate::coordination::model::{Fact, InstanceFactSet};
use crate::coordination::project::ObservedProjectScope;
use crate::pty::interaction_watch::{AgentUiStatus, MenuOption, RuntimeIdleProof};
use crate::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentRunState {
    Busy,
    Idle,
    Waiting,
    Running,
    Exited,
}

impl AgentRunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Idle => "idle",
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Exited => "exited",
        }
    }
}

/// 活动台账单条(2026-09-24,分层上下文 v2,spec §3.1):一次
/// Busy/Idle/Waiting 边沿的摘要,到达注册表时已 scrub。
#[derive(Debug, Clone)]
pub struct ActivityRecord {
    pub state: AgentRunState,
    pub excerpt: String,
    pub at: SystemTime,
}

/// 活动台账上限(对齐前端 activityLedger 的 20 条窗口语义)。
pub const ACTIVITY_LEDGER_CAP: usize = 20;

/// 同一强实例的连续观察身份。Idle/状态栏/活动窗口淘汰均不能清除真实Busy历史。
#[derive(Debug)]
pub struct CancellationObservationHistory {
    id: String,
    busy_seen: AtomicBool,
    active: AtomicBool,
    observations: parking_lot::Mutex<Vec<BusyHistoryObservation>>,
    sequence: std::sync::atomic::AtomicU64,
    last_related_frame:
        parking_lot::Mutex<Option<(AgentRunState, Option<String>, ObservedProjectScope)>>,
    capture_inflight: std::sync::atomic::AtomicUsize,
    continuity_gap_pending: AtomicBool,
}

#[derive(Debug, Clone)]
pub struct BusyHistoryObservation {
    pub sequence: u64,
    pub scope: ObservedProjectScope,
    pub captured_at: Option<std::time::Instant>,
    pub frame_fingerprint: Option<String>,
    pub observed_at: SystemTime,
}
impl CancellationObservationHistory {
    pub(crate) fn new(busy_seen: bool) -> Arc<Self> {
        let history = Arc::new(Self {
            id: uuid::Uuid::new_v4().simple().to_string(),
            busy_seen: AtomicBool::new(busy_seen),
            active: AtomicBool::new(true),
            observations: parking_lot::Mutex::new(Vec::new()),
            sequence: std::sync::atomic::AtomicU64::new(0),
            last_related_frame: parking_lot::Mutex::new(None),
            capture_inflight: std::sync::atomic::AtomicUsize::new(0),
            continuity_gap_pending: AtomicBool::new(false),
        });
        if busy_seen {
            history.record_busy(None, None, SystemTime::now());
        }
        history
    }
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
    pub(crate) fn active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }
    pub(crate) fn clean(&self) -> bool {
        self.active.load(Ordering::SeqCst)
            && !self.busy_seen.load(Ordering::SeqCst)
            && self.capture_inflight.load(Ordering::SeqCst) == 0
    }
    pub fn observations(&self) -> Vec<BusyHistoryObservation> {
        self.observations.lock().clone()
    }
    pub fn token(&self, sequence: u64) -> (String, u64) {
        (self.id.clone(), sequence)
    }
    fn record_busy(
        &self,
        captured_at: Option<std::time::Instant>,
        frame_fingerprint: Option<String>,
        observed_at: SystemTime,
    ) {
        self.record_related_frame(
            AgentRunState::Busy,
            captured_at,
            frame_fingerprint,
            observed_at,
        );
    }
    fn record_related_frame(
        &self,
        state: AgentRunState,
        captured_at: Option<std::time::Instant>,
        frame_fingerprint: Option<String>,
        observed_at: SystemTime,
    ) {
        self.record_related_frame_scoped(
            state,
            captured_at,
            frame_fingerprint,
            observed_at,
            ObservedProjectScope::default(),
        );
    }
    fn record_related_frame_scoped(
        &self,
        state: AgentRunState,
        captured_at: Option<std::time::Instant>,
        frame_fingerprint: Option<String>,
        observed_at: SystemTime,
        scope: ObservedProjectScope,
    ) {
        self.taint();
        // 相邻原帧去重独立于pending回收；A→B→A和离开相关态后的A都须重新登记。
        let next = (state, frame_fingerprint.clone(), scope.clone());
        let mut previous = self.last_related_frame.lock();
        if captured_at.is_some() && frame_fingerprint.is_some() {
            if previous.as_ref() == Some(&next) {
                return;
            }
            *previous = Some(next);
        } else {
            *previous = None;
        }
        drop(previous);
        let mut observations = self.observations.lock();
        if observations.len() < 64 {
            let sequence = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
            observations.push(BusyHistoryObservation {
                sequence,
                scope,
                captured_at,
                frame_fingerprint,
                observed_at,
            });
        } else if observations.len() == 64 {
            let sequence = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
            observations.push(BusyHistoryObservation {
                sequence,
                scope: ObservedProjectScope::default(),
                captured_at: None,
                frame_fingerprint: None,
                observed_at,
            });
        }
        // 满时保留原64条和同一缺capture溢出槽，不丢失旧事件或凭空跳seq。
    }
    fn clear_related_frame(&self) {
        *self.last_related_frame.lock() = None;
    }
    pub(crate) fn acknowledge_through(&self, sequence: u64) {
        self.observations
            .lock()
            .retain(|observation| observation.sequence > sequence);
    }
    fn has_pending(&self) -> bool {
        !self.observations.lock().is_empty()
            || self.has_inflight_capture()
            || self.pending_continuity_gap()
    }
    fn try_has_pending(&self) -> Option<bool> {
        if self.has_inflight_capture() || self.pending_continuity_gap() {
            return Some(true);
        }
        Some(!self.observations.try_lock()?.is_empty())
    }
    pub(crate) fn has_inflight_capture(&self) -> bool {
        self.capture_inflight.load(Ordering::SeqCst) != 0
    }
    pub(crate) fn pending_continuity_gap(&self) -> bool {
        self.continuity_gap_pending.load(Ordering::SeqCst)
    }
    pub(crate) fn acknowledge_continuity_gap(&self) {
        self.continuity_gap_pending.store(false, Ordering::SeqCst);
    }
    fn break_continuity(&self) {
        self.retire();
        self.taint();
        self.clear_related_frame();
        self.continuity_gap_pending.store(true, Ordering::SeqCst);
    }
    fn taint(&self) {
        self.busy_seen.store(true, Ordering::SeqCst);
    }
    fn retire(&self) {
        self.active.store(false, Ordering::SeqCst);
    }
}
impl PartialEq for CancellationObservationHistory {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl Eq for CancellationObservationHistory {}

#[derive(Debug, Clone)]
pub struct RetiredBusyHistory {
    pub agent_id: String,
    pub generation: String,
    pub history: Arc<CancellationObservationHistory>,
}

#[derive(Debug, Clone)]
pub struct AgentInstanceState {
    pub agent_id: String,
    pub state: AgentRunState,
    /// 最近一条 watcher 摘要(到达注册表时已 scrub)。
    pub excerpt: String,
    /// waiting 时解析出的菜单选项;非 waiting 恒为空。
    pub options: Vec<MenuOption>,
    /// 本机 AGY 实例通过 OSC 7501 报告的只读回合状态，仅用于只读展示与 Chat 感知。
    pub agy_status: Option<crate::pty::agy_status::AgyTurnStatus>,
    /// 状态栏解析值(模型/权限/上下文);只有 status_update 事件更新它,
    /// payload.status 为 None 时保留旧值(与 watcher Some→None 语义一致)。
    pub ui_status: Option<AgentUiStatus>,
    /// 分来源的模型事实；仅内存投影，不改变公开 watcher wire。
    pub coordination_facts: InstanceFactSet,
    /// **已验证的运行时状态**(2026-10-29,spec §7):运行时配置执行
    /// 核验过的真实状态(模型 / 思考 / Permission)。
    ///
    /// 存在的原因是「模型不一定出现在常规状态栏」(实测 Claude Code 的
    /// 状态栏没有模型段)—— 核验过的事实不能因为屏幕没渲染就丢掉。
    ///
    /// 来源优先级(spec §7):**实时屏幕解析 > 本项 > 模型库绑定兜底**。
    /// 只在本进程内存活,不落盘;agent 退出 / 前台身份变化即失效
    /// (见 [`apply_payload`] 与 [`record_verified_runtime_status`]。
    pub verified_runtime_status: Option<AgentUiStatus>,
    /// 已验证运行时状态对应的**实例代号**(进程 id + 启动时间合成)。
    ///
    /// 同一个 agent 换实例(旧进程退出、另一个顶上)时 agent_id 不变 ——
    /// 只有代号能分辨「这份核验事实属于哪个实例」。代号变了 = 新实例,
    /// 旧的核验事实整体作废(spec §7「身份改变时按来源清理」)。
    pub verified_runtime_generation: Option<String>,
    /// watcher 最近观察到的实例代号，仅内存，不进入 snapshot/payload。
    /// 用于拒绝实例替换后才到达的旧执行结果。
    pub observed_instance_generation: Option<String>,
    /// 本轮的结构化屏幕观察(Task 3,2026-11-23 spec):activity 词表 +
    /// 输入区状态 + 帧身份,**无 raw 屏幕正文**。独立只读证据 ——
    /// 只被「本轮 poll + 同 agent + 同实例代号」的当前观察替换,未知
    /// 前台 / agent 切换 / 退出即清除;不改变 AgentRunState /
    /// RuntimeIdleProof / Busy 历史语义,不是 Acceptance 或 Claim 释放。
    pub screen_observation: Option<ScreenObservation>,
    /// 写域注册身份随原网格采样固定，当前 writer 只用于后续复验。
    pub screen_writer_epoch: Option<String>,
    /// 本代际的 pattern health 快照(Task 5,2026-11-23 spec §8.3):
    /// per-category 枚举 / 计数 / 尺寸 / 固定短码,**无屏幕正文、无 pattern
    /// 原文、无版本推断**。只读证据 —— 只被「本轮 poll + 同 agent + 同实例
    /// 代号」替换,未知前台 / agent 切换 / 退出即清除;不改变 AgentRunState /
    /// RuntimeIdleProof / Busy 历史语义,不参与任何写许可。
    pub pattern_health: Vec<PatternHealthSnapshot>,
    /// 是否已完成至少一次 watcher 身份对账；区分「尚未观察」与「读取失败」。
    pub observed_instance_checked: bool,
    pub cancellation_history: Arc<CancellationObservationHistory>,
    cancellation_history_generation: Option<String>,
    cancellation_history_agent_id: String,
    pub retired_busy_histories: Vec<RetiredBusyHistory>,
    pub history_capacity_exhausted: bool,
    pub observation_captured_at: Option<std::time::Instant>,
    pub observation_frame_fingerprint: Option<String>,
    observation_scope: ObservedProjectScope,
    observation_sample_ticket_published: bool,
    pub busy_captured_at: Option<std::time::Instant>,
    /// 运行时写入的帧证明，仅内存，不进入snapshot/payload。
    pub runtime_idle_proof: Option<RuntimeIdleProof>,
    /// 滚动活动台账(新→旧 push_back,上限 ACTIVITY_LEDGER_CAP)。
    pub activity: VecDeque<ActivityRecord>,
    /// 当前 Agent 进程的 OS cwd。PTY 的 OSC 7 目录留在本机 history。
    pub cwd: Option<String>,
    /// 上次核验对应的本机目录版本；仅作为重采提示，不提供目录事实。
    pub observed_cwd_revision: Option<u64>,
    /// 绑定采样期间的cwd变化；A→B→A也不能复用原范围。
    cwd_revision: u64,
    /// 与 OS 核验 `cwd` 绑定的归一化 Git 仓库键（如 `github.com/org/kaya`）与分支名，
    /// 仅供侧栏与跨机归组展示，绝不参与路由/授权；`revise_observed_cwd` 时同步清空。
    pub repo_key: Option<String>,
    pub git_branch: Option<String>,
    /// pane 项目标签(pane_labels_sync 全量覆盖写入)。
    pub project: Option<String>,
    /// 本机展示序号(pane_labels_sync 全量覆盖写入,2026-11-16):与前端
    /// `runningAgents` 的 `<显示名> #N` 同源,供 peer 出站帧携带,使同一
    /// 实例在对端侧栏显示同一个序号。只是展示元数据 —— 不参与路由 /
    /// 授权 / 任务归属 / 换代,也不替代 `observed_instance_generation`。
    pub instance_number: Option<u64>,
    pub last_event_kind: &'static str,
    pub last_event_at: SystemTime,
    /// 最近一次 watcher 身份对账；状态事件去重不影响这份存活证据。
    pub last_observation_at: SystemTime,
}

/// Exited 条目保留时长:过期 prune,避免死实例堆积。
pub const EXITED_PRUNE_TTL: Duration = Duration::from_secs(600);

type ObservationUpdateHook = Arc<dyn Fn() -> Box<dyn Send> + Send + Sync>;

pub struct AgentStateRegistryInner {
    entries: parking_lot::Mutex<HashMap<String, AgentInstanceState>>,
    observation_update_hook: parking_lot::RwLock<Option<ObservationUpdateHook>>,
}

impl AgentStateRegistryInner {
    pub fn lock(&self) -> parking_lot::MutexGuard<'_, HashMap<String, AgentInstanceState>> {
        self.entries.lock()
    }

    pub fn set_observation_update_hook(&self, hook: Option<ObservationUpdateHook>) {
        *self.observation_update_hook.write() = hook;
    }

    fn begin_observation_update(&self) -> Option<Box<dyn Send>> {
        let hook = self.observation_update_hook.read().clone();
        hook.map(|hook| hook())
    }
}

impl std::ops::Deref for AgentStateRegistryInner {
    type Target = parking_lot::Mutex<HashMap<String, AgentInstanceState>>;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

pub type AgentStateRegistry = Arc<AgentStateRegistryInner>;

pub fn new_agent_state_registry() -> AgentStateRegistry {
    Arc::new(AgentStateRegistryInner {
        entries: parking_lot::Mutex::new(HashMap::new()),
        observation_update_hook: parking_lot::RwLock::new(None),
    })
}

/// 每轮事件落地后替换证明；缺失/未知帧清除旧证明，非Idle绝不被迟到证明复活。
pub fn replace_runtime_idle_proofs(
    registry: &AgentStateRegistry,
    proofs: HashMap<String, RuntimeIdleProof>,
) {
    let mut map = registry.lock();
    for (tab, entry) in map.iter_mut() {
        entry.runtime_idle_proof = proofs
            .get(tab)
            .filter(|proof| entry.state == AgentRunState::Idle && proof.agent_id == entry.agent_id)
            .cloned();
    }
}

/// 一轮 screen_observation 同步的候选更新(Task 3,2026-11-23 spec):
/// 观察本体 + 它属于哪个前台身份。只有身份与注册表条目当前实例
/// 完全一致时才被接受。
#[derive(Debug, Clone)]
pub struct ScreenObservationUpdate {
    pub agent_id: String,
    pub instance_generation: Option<String>,
    pub writer_epoch: Option<String>,
    pub observation: ScreenObservation,
}

/// 每轮 watcher poll 后替换 screen_observation(2026-11-23 Task 3)。
///
/// 接受条件:**同 agent + 同实例代号 + 非 Exited**。换代 / 前台换人 /
/// 退出 / 本轮不在更新集(识别不确定轮 glue 层直接不放入更新集)一律
/// 清除 —— 旧实例的画面绝不挂到新实例头上。语义与
/// `replace_runtime_idle_proofs` 同款「每轮整体替换」。
pub fn replace_screen_observations(
    registry: &AgentStateRegistry,
    updates: HashMap<String, ScreenObservationUpdate>,
) {
    let mut map = registry.lock();
    for (tab, entry) in map.iter_mut() {
        let update = updates.get(tab).filter(|update| {
            entry.state != AgentRunState::Exited
                && entry.agent_id == update.agent_id
                && entry.observed_instance_generation == update.instance_generation
        });
        entry.screen_observation = update.map(|update| update.observation.clone());
        entry.screen_writer_epoch = update
            .filter(|update| update.instance_generation.is_some())
            .and_then(|update| update.writer_epoch.clone());
    }
}

/// 一轮 pattern health 同步的候选更新(Task 5,2026-11-23 spec):健康快照
/// + 它属于哪个前台身份。只有身份与注册表条目当前实例完全一致才接受。
#[derive(Debug, Clone)]
pub struct PatternHealthUpdate {
    pub agent_id: String,
    pub instance_generation: Option<String>,
    pub entries: Vec<PatternHealthSnapshot>,
}

/// 每轮 watcher poll 后替换 pattern health(2026-11-23 Task 5)。
///
/// 接受条件与 [`replace_screen_observations`] 同款:**同 agent + 同实例
/// 代号 + 非 Exited**;换代 / 前台换人 / 退出 / 本轮不在更新集一律清除
/// —— 旧实例的健康计数绝不挂到新实例头上。
pub fn replace_pattern_health(
    registry: &AgentStateRegistry,
    updates: HashMap<String, PatternHealthUpdate>,
) {
    let mut map = registry.lock();
    for (tab, entry) in map.iter_mut() {
        entry.pattern_health = updates
            .get(tab)
            .filter(|update| {
                entry.state != AgentRunState::Exited
                    && entry.agent_id == update.agent_id
                    && entry.observed_instance_generation == update.instance_generation
            })
            .map(|update| update.entries.clone())
            .unwrap_or_default();
    }
}

/// 单条 watcher payload 的状态迁移(纯函数,方便单测)。
// 未ack的历史只在携完整原强身份时退休；容量满时保留原历史并拒新强身份。
fn retire_cancellation_history(entry: &mut AgentInstanceState) -> bool {
    entry
        .retired_busy_histories
        .retain(|retired| retired.history.has_pending());
    if entry.cancellation_history.has_pending() {
        if entry.retired_busy_histories.len() >= 64
            || entry.cancellation_history_generation.is_none()
        {
            entry.history_capacity_exhausted = true;
            entry.observed_instance_generation = None;
            entry.screen_writer_epoch = None;
            entry.cancellation_history.taint();
            return false;
        }
        entry.retired_busy_histories.push(RetiredBusyHistory {
            agent_id: entry.cancellation_history_agent_id.clone(),
            generation: entry.cancellation_history_generation.clone().unwrap(),
            history: entry.cancellation_history.clone(),
        });
    }
    entry.cancellation_history.retire();
    true
}

impl AgentInstanceState {
    pub fn safety_observation_continuous(&self) -> bool {
        self.cancellation_history.active()
    }
    pub fn safety_observation_ready(&self) -> bool {
        self.safety_observation_continuous() && !self.has_pending_safety_observations()
    }

    /// 实际OS写入前的末检；任何历史锁竞争都拒绝，不再等待新事实。
    pub fn try_safety_observation_ready(&self) -> bool {
        !self.history_capacity_exhausted
            && (self.state == AgentRunState::Exited || self.safety_observation_continuous())
            && self.cancellation_history.try_has_pending() == Some(false)
            && self
                .retired_busy_histories
                .iter()
                .all(|retired| retired.history.try_has_pending() == Some(false))
    }
    pub fn has_pending_safety_observations(&self) -> bool {
        self.history_capacity_exhausted
            || self.cancellation_history.has_pending()
            || self
                .retired_busy_histories
                .iter()
                .any(|retired| retired.history.has_pending())
    }
    pub(crate) fn current_busy_history(&self) -> Option<RetiredBusyHistory> {
        self.cancellation_history_generation
            .as_ref()
            .map(|generation| RetiredBusyHistory {
                agent_id: self.cancellation_history_agent_id.clone(),
                generation: generation.clone(),
                history: self.cancellation_history.clone(),
            })
    }
    pub(crate) fn acknowledge_busy_histories(&mut self) {
        self.retired_busy_histories
            .retain(|retired| retired.history.has_pending());
        if self.retired_busy_histories.is_empty() && !self.cancellation_history.has_pending() {
            self.history_capacity_exhausted = false;
        }
    }
}

pub fn apply_payload(
    map: &mut HashMap<String, AgentInstanceState>,
    payload: &TuiInteractionPayload,
    now: SystemTime,
) {
    let entry = map
        .entry(payload.tab_id.clone())
        .or_insert_with(|| AgentInstanceState {
            agent_id: payload.agent_id.clone(),
            state: AgentRunState::Running,
            excerpt: String::new(),
            options: Vec::new(),
            agy_status: None,
            ui_status: None,
            coordination_facts: InstanceFactSet::default(),
            verified_runtime_status: None,
            verified_runtime_generation: None,
            observed_instance_generation: None,
            screen_observation: None,
            screen_writer_epoch: None,
            pattern_health: Vec::new(),
            observed_instance_checked: false,
            cancellation_history: CancellationObservationHistory::new(false),
            cancellation_history_generation: None,
            cancellation_history_agent_id: payload.agent_id.clone(),
            retired_busy_histories: Vec::new(),
            history_capacity_exhausted: false,
            observation_captured_at: None,
            observation_frame_fingerprint: None,
            observation_scope: ObservedProjectScope::default(),
            observation_sample_ticket_published: false,
            busy_captured_at: None,
            runtime_idle_proof: None,
            activity: VecDeque::new(),
            cwd: None,
            observed_cwd_revision: None,
            cwd_revision: 0,
            repo_key: None,
            git_branch: None,
            project: None,
            instance_number: None,
            last_event_kind: payload.kind,
            last_event_at: now,
            last_observation_at: SystemTime::UNIX_EPOCH,
        });
    if payload.kind != "status_update"
        || (!payload.agent_id.is_empty() && entry.agent_id != payload.agent_id)
    {
        entry.runtime_idle_proof = None;
    }
    // resolved 等 payload 的 agent_id 为空串,不覆盖已知值。
    if !payload.agent_id.is_empty() {
        if entry.agent_id != payload.agent_id {
            entry.cancellation_history.taint();
            if retire_cancellation_history(entry) {
                entry.cancellation_history = CancellationObservationHistory::new(false);
                entry.cancellation_history.taint();
                // 新agent的历史不继承旧强身份；不伪造真实Busy事件。
                entry.cancellation_history_agent_id = payload.agent_id.clone();
                entry.cancellation_history_generation = None;
            }
            entry.observation_captured_at = None;
            entry.observation_frame_fingerprint = None;
            entry.observation_scope = ObservedProjectScope::default();
            entry.observation_sample_ticket_published = false;
            // 前台身份变化(旧 agent 退出、另一个顶上):旧实例的已验证
            // 运行时状态**作废** —— 那是旧实例的事实,不能挂在新实例头上
            // (spec §7「身份改变时按来源清理」)。
            entry.verified_runtime_status = None;
            entry.verified_runtime_generation = None;
            entry.coordination_facts = InstanceFactSet::default();
            entry.observed_instance_generation = None;
            entry.observed_instance_checked = false;
            clear_observed_cwd(entry);
            // 旧实例的屏幕观察同属「身份改变清理」纪律(Task 3)。
            entry.screen_observation = None;
            entry.screen_writer_epoch = None;
            // 旧实例的 pattern health 同理(Task 5):计数属于原实例。
            entry.pattern_health.clear();
            entry.agy_status = None;
        }
        entry.agent_id = payload.agent_id.clone();
    }
    match payload.kind {
        "waiting" => {
            if !entry.history_capacity_exhausted && !entry.observation_sample_ticket_published {
                entry.cancellation_history.record_related_frame_scoped(
                    AgentRunState::Waiting,
                    entry.observation_captured_at,
                    entry.observation_frame_fingerprint.clone(),
                    now,
                    entry.observation_scope.clone(),
                );
            }
            entry.busy_captured_at = entry.observation_captured_at;
            entry.state = AgentRunState::Waiting;
            entry.excerpt = payload.excerpt.clone();
            entry.options = payload.options.clone();
            record_activity(entry, AgentRunState::Waiting, now);
        }
        "idle" => {
            entry.state = AgentRunState::Idle;
            entry.excerpt = payload.excerpt.clone();
            entry.options.clear();
            record_activity(entry, AgentRunState::Idle, now);
        }
        "busy" => {
            if !entry.history_capacity_exhausted && !entry.observation_sample_ticket_published {
                entry.cancellation_history.record_related_frame_scoped(
                    AgentRunState::Busy,
                    entry.observation_captured_at,
                    entry.observation_frame_fingerprint.clone(),
                    now,
                    entry.observation_scope.clone(),
                );
            }
            entry.busy_captured_at = entry.observation_captured_at;
            entry.state = AgentRunState::Busy;
            entry.excerpt = payload.excerpt.clone();
            entry.options.clear();
            record_activity(entry, AgentRunState::Busy, now);
        }
        "agent_appeared" => {
            entry.state = AgentRunState::Running;
            entry.excerpt.clear();
            entry.options.clear();
            entry.agy_status = None;
        }
        "agent_exited" => {
            entry.cancellation_history.taint();
            entry.state = AgentRunState::Exited;
            entry.runtime_idle_proof = None;
            entry.options.clear();
            entry.agy_status = None;
            // 已验证的运行时状态随实例一起失效(spec §7「退出时清理」):
            // 那个值是**这个实例**核验出来的,实例没了就没有依据了。
            entry.verified_runtime_status = None;
            entry.verified_runtime_generation = None;
            entry.coordination_facts = InstanceFactSet::default();
            // 已退出实例没有「当前」屏幕事实(Task 3)与健康计数(Task 5)。
            entry.screen_observation = None;
            entry.screen_writer_epoch = None;
            entry.pattern_health.clear();
            clear_observed_cwd(entry);
        }
        "resolved" => {
            entry.state = AgentRunState::Running;
            entry.excerpt.clear();
            entry.options.clear();
        }
        "status_update" if payload.status.is_some() => {
            // 空 status 规整为 None(2026-09-24,发版评审 I-1):解绑 /
            // 删条目后 watcher 哨兵重发空 status 做清零;快照 wire 上
            // None 整键不序列化,与「补完仍全空不携带」的快照口径一致。
            let screen = payload.status.clone().filter(|s| !s.is_empty());
            entry.ui_status = screen.clone();
            // 2026-10-30(Task 4 fix round 1,spec §7):**屏幕证据更新鲜** ——
            // 屏幕给出的**不同**值作废对应的「已验证运行时状态」字段。
            // 否则旧核验值会在屏幕字段消失后冒出来(屏幕退到 tail 之外
            // 时状态栏解析不到该字段,合并时又用旧核验值顶上 → 卡片
            // 显示一个早就不是当前值的模型)。
            if let Some(screen) = screen {
                if let Some(verified) = entry.verified_runtime_status.as_mut() {
                    invalidate_contradicted(verified, &screen);
                    if verified.is_empty() {
                        entry.verified_runtime_status = None;
                    }
                }
            }
        }
        _ => {}
    }
    entry.last_event_kind = payload.kind;
    entry.last_event_at = now;
}

/// 屏幕证据与已验证运行时状态**矛盾**的字段:作废已验证那一侧。
///
/// 只在两边都有值且**不相等**时作废 —— 相等是同一个事实(保留),
/// 屏幕缺该段只是「这一帧没看到」(不作废,Claude 的状态栏本来就没有
/// 模型段)。
fn invalidate_contradicted(verified: &mut AgentUiStatus, screen: &AgentUiStatus) {
    if verified.model.is_some() && screen.model.is_some() && verified.model != screen.model {
        verified.model = None;
    }
    if verified.thinking.is_some()
        && screen.thinking.is_some()
        && verified.thinking != screen.thinking
    {
        verified.thinking = None;
    }
    if verified.permission.is_some()
        && screen.permission.is_some()
        && verified.permission != screen.permission
    {
        verified.permission = None;
    }
}

/// 台账记账(apply_payload 唯一调用点,spec §3.1):excerpt 空不记;
/// 与上一条 state+excerpt 全同不记(连续重复边沿);满 CAP 弹最旧。
fn record_activity(entry: &mut AgentInstanceState, state: AgentRunState, now: SystemTime) {
    if entry.excerpt.is_empty() {
        return;
    }
    if let Some(last) = entry.activity.back() {
        if last.state == state && last.excerpt == entry.excerpt {
            return;
        }
    }
    entry.activity.push_back(ActivityRecord {
        state,
        excerpt: entry.excerpt.clone(),
        at: now,
    });
    while entry.activity.len() > ACTIVITY_LEDGER_CAP {
        entry.activity.pop_front();
    }
}

/// 直接播种已知 cwd，供测试构造进程观察。
#[cfg(any(test, feature = "test-helpers"))]
pub fn update_registry_cwd(registry: &AgentStateRegistry, tab_id: &str, cwd: &str) -> bool {
    let _observation_update = registry.begin_observation_update();
    let mut map = registry.lock();
    let Some(e) = map.get_mut(tab_id) else {
        return false;
    };
    replace_observed_cwd(e, Some(cwd))
}

/// 更新本机存活 AGY 实例的 OSC 7501 只读状态并记入活动台账。
/// 不改变 `entry.state`、不设置 `observed_instance_generation`、不开放协调归属。
pub fn set_agy_status(
    registry: &AgentStateRegistry,
    tab_id: &str,
    status: Option<crate::pty::agy_status::AgyTurnStatus>,
    at: SystemTime,
) -> bool {
    use crate::pty::agy_status::AgyTurnStatus;

    let mut map = registry.lock();
    let Some(entry) = map.get_mut(tab_id) else {
        return false;
    };
    if entry.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
        || entry.state == AgentRunState::Exited
    {
        return false;
    }
    if entry.agy_status == status {
        return false;
    }
    entry.agy_status = status;
    entry.last_event_kind = "agy_status";
    entry.last_event_at = at;
    if let Some(status) = status {
        let mapped = match status {
            AgyTurnStatus::Working => AgentRunState::Busy,
            AgyTurnStatus::Waiting => AgentRunState::Waiting,
            AgyTurnStatus::Idle | AgyTurnStatus::Done => AgentRunState::Idle,
            AgyTurnStatus::Error => AgentRunState::Running,
        };
        let label = format!("agy:{}", status.as_str());
        let duplicate = entry
            .activity
            .back()
            .is_some_and(|last| last.state == mapped && last.excerpt == label);
        if !duplicate {
            entry.activity.push_back(ActivityRecord {
                state: mapped,
                excerpt: label,
                at,
            });
            while entry.activity.len() > ACTIVITY_LEDGER_CAP {
                entry.activity.pop_front();
            }
        }
    }
    true
}

/// 更新本机存活 AGY 实例的只读工作目录；不影响 `matches_cwd_owner`。
pub fn set_agy_cwd(registry: &AgentStateRegistry, tab_id: &str, cwd: Option<String>) -> bool {
    let mut map = registry.lock();
    let Some(entry) = map.get_mut(tab_id) else {
        return false;
    };
    if entry.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
        || entry.state == AgentRunState::Exited
    {
        return false;
    }
    let normalized = cwd.filter(|value| !value.is_empty());
    if entry.cwd == normalized {
        return false;
    }
    entry.cwd = normalized;
    true
}

/// 当前是否存在存活的本机 AGY 实例（用于非 Coding 态仅注入本机 AGY 只读态势）。
pub fn has_live_local_agy(registry: &AgentStateRegistry) -> bool {
    let map = registry.lock();
    map.values().any(|entry| {
        entry.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID
            && entry.state != AgentRunState::Exited
    })
}

/// 当前是否存在任意存活的本机 Agent（含协作 Agent 与本机只读 AGY）。
pub fn has_live_local_agent(registry: &AgentStateRegistry) -> bool {
    let map = registry.lock();
    map.values()
        .any(|entry| entry.state != AgentRunState::Exited)
}

/// 当前是否存在存活的本机非 AGY 协作 Agent（用于 `allow_local_agy = false` 时的上下文判定）。
pub fn has_live_local_non_agy_agent(registry: &AgentStateRegistry) -> bool {
    let map = registry.lock();
    map.values().any(|entry| {
        entry.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
            && entry.state != AgentRunState::Exited
    })
}

/// 目录采样与注册表更新之间可能发生换代，持锁核对后才提交。
pub fn update_observed_cwd(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    generation: &str,
    local_revision: u64,
    cwd: Option<&str>,
) -> bool {
    let mut map = registry.lock();
    let Some(entry) = map.get_mut(tab_id) else {
        return false;
    };
    if !entry.matches_cwd_owner(agent_id, generation)
        || entry
            .observed_cwd_revision
            .is_some_and(|previous| previous > local_revision)
    {
        return false;
    }
    let same_revision = entry.observed_cwd_revision == Some(local_revision);
    if same_revision && cwd.is_none() && entry.cwd.is_some() {
        return false;
    }
    let refreshed = entry
        .observed_cwd_revision
        .replace(local_revision)
        .is_some();
    let changed = replace_observed_cwd(entry, cwd);
    if refreshed && !changed && !same_revision {
        // 原生 cwd 可能已变化再回到原值，仍撤掉在途项目范围的旧证据。
        entry.revise_observed_cwd();
    }
    changed
}

impl AgentInstanceState {
    pub fn cwd_revision(&self) -> u64 {
        self.cwd_revision
    }

    fn revise_observed_cwd(&mut self) {
        self.cwd_revision = self.cwd_revision.saturating_add(1);
        self.observation_scope = ObservedProjectScope::default();
        self.repo_key = None;
        self.git_branch = None;
    }

    pub fn matches_cwd_owner(&self, agent_id: &str, generation: &str) -> bool {
        self.agent_id == agent_id
            && self.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID
            && self.state != AgentRunState::Exited
            && self.observed_instance_checked
            && self.observed_instance_generation.as_deref() == Some(generation)
    }
}

/// 快照当前 OS 核验 `cwd` 的所有权与修订号，供后台异步 Git 探测无锁执行。
pub fn observed_cwd_snapshot(
    registry: &AgentStateRegistry,
    tab_id: &str,
) -> Option<(String, String, u64, String)> {
    let map = registry.lock();
    let entry = map.get(tab_id)?;
    let generation = entry.observed_instance_generation.as_ref()?;
    if !entry.matches_cwd_owner(&entry.agent_id, generation) {
        return None;
    }
    let cwd = entry.cwd.as_ref()?;
    Some((
        entry.agent_id.clone(),
        generation.clone(),
        entry.cwd_revision,
        cwd.clone(),
    ))
}

/// 后台异步 Git 身份探测回写：仅当实例所有权与 `cwd_revision` 均未漂移，且值有实变时写入并返回 true。
pub fn set_observed_git_identity(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    generation: &str,
    expected_cwd_revision: u64,
    repo_key: Option<String>,
    git_branch: Option<String>,
) -> bool {
    let mut map = registry.lock();
    let Some(entry) = map.get_mut(tab_id) else {
        return false;
    };
    if !entry.matches_cwd_owner(agent_id, generation) || entry.cwd_revision != expected_cwd_revision
    {
        return false;
    }
    let changed = entry.repo_key != repo_key || entry.git_branch != git_branch;
    entry.repo_key = repo_key;
    entry.git_branch = git_branch;
    changed
}

fn clear_observed_cwd(entry: &mut AgentInstanceState) {
    let had_sample = entry.observed_cwd_revision.take().is_some();
    if !replace_observed_cwd(entry, None) && had_sample {
        entry.revise_observed_cwd();
    }
}

/// 本机 OSC 目录实变时即时撤掉旧授权范围。调用方与 watcher 提交
/// 共用当前 PTY history entry 锁，旧采样不能填回刚作废的 cwd。
pub fn invalidate_observed_cwd(registry: &AgentStateRegistry, tab_id: &str) {
    if let Some(entry) = registry.lock().get_mut(tab_id) {
        entry.observed_cwd_revision = None;
        entry.cwd = None;
        entry.revise_observed_cwd();
    }
}

fn replace_observed_cwd(entry: &mut AgentInstanceState, cwd: Option<&str>) -> bool {
    if entry.cwd.as_deref() == cwd {
        return false;
    }
    entry.cwd = cwd.map(str::to_owned);
    entry.revise_observed_cwd();
    true
}

/// pane_labels_sync 的全量覆盖写入(spec §3.3):帧内出现的 tab 写
/// project,未出现的条目清 project(对齐前端「空串 = 删除字段」)。
/// 返回实际变化的 tab_id(升序;2026-10-17,跨机卡片字段对齐)——
/// 调用方只对这些 tab 做 peer 补推:标签未变的重复同步(前端在
/// runningAgents 任意变化时都会重发)不再产生出站帧,切断两端
/// 「收到补推 → 再同步 → 再补推」的回环;被清空的 tab 天然在返回
/// 列表里,清空传播不依赖额外补集。
pub fn replace_pane_projects(
    registry: &AgentStateRegistry,
    labels: &[(String, String)],
) -> Vec<String> {
    let _observation_update = registry.begin_observation_update();
    let mut map = registry.lock();
    let mut changed = Vec::new();
    for (tab_id, e) in map.iter_mut() {
        let next = labels
            .iter()
            .find(|(t, _)| t == tab_id)
            .map(|(_, p)| p.clone());
        if e.project != next {
            e.project = next;
            changed.push(tab_id.clone());
        }
    }
    changed.sort();
    changed
}

/// pane_labels_sync 的本机展示序号全量覆盖写入(2026-11-16):帧内出现的
/// tab 写序号,未出现的条目清回 None;不存在的 tab 静默跳过(无 agent 的
/// pane 不建条目)。返回实际变化的 tab_id(升序)—— 与
/// [`replace_pane_projects`] 同一理由:调用方只对变化的 tab 做 peer 补推,
/// 未变化的重复同步(前端在 runningAgents 任意变化时都会重发)不产生出站
/// 帧,避免两端「收到补推 → 再同步 → 再补推」的 1s 回环。
pub fn replace_pane_instance_numbers(
    registry: &AgentStateRegistry,
    labels: &[(String, u64)],
) -> Vec<String> {
    let _observation_update = registry.begin_observation_update();
    let mut map = registry.lock();
    let mut changed = Vec::new();
    for (tab_id, entry) in map.iter_mut() {
        let next = labels
            .iter()
            .find(|(tab, _)| tab == tab_id)
            .map(|(_, number)| *number);
        if entry.instance_number != next {
            entry.instance_number = next;
            changed.push(tab_id.clone());
        }
    }
    changed.sort();
    changed
}

/// 单条目克隆(peer 出站取数用,2026-10-17):条目缺失 → None。
/// 与 `snapshot` 的区别是只克隆一个 tab,且不排序 —— 供 cwd/project
/// 变更后的定向补推帧走单点取数。
pub fn entry_snapshot(registry: &AgentStateRegistry, tab_id: &str) -> Option<AgentInstanceState> {
    registry.lock().get(tab_id).cloned()
}

/// 清理退出超 TTL 的条目(RegistrySink 每条事件后顺带跑)。
pub fn prune_exited(map: &mut HashMap<String, AgentInstanceState>, now: SystemTime) {
    map.retain(|_, e| {
        e.state != AgentRunState::Exited
            || e.cancellation_history.has_pending()
            || e.retired_busy_histories
                .iter()
                .any(|retired| retired.history.has_pending())
            || now.duration_since(e.last_event_at).unwrap_or_default() < EXITED_PRUNE_TTL
    });
}

/// watcher 主循环 reconcile(v2.4.0 终审 M1,2026-09-23):tab 关闭 /
/// PTY EOF 都不发 AgentExited 事件 —— close_shell_session 直接把 tab
/// 从 history/writers 摘除(pty_tauri.rs),EOF 路径 alive=false 被
/// collect_observations 跳过 —— 注册表条目会以最后状态无限期残留
/// (幽灵 agent 挂在 snapshot / 态势注入 / agent_state 上)。主循环每轮
/// 以「本轮观察到的 tab 集」为权威全集对账(该集合对注册表条目是权威
/// 的:条目只会来自曾被观察到的 tab —— watcher 事件与冷启动 seed 同
/// 源;tab 一旦有过网格句柄,存活期间句柄不消失,只有关闭 / EOF 才会
/// 从观察集里掉出去):key 不在集合中且尚未 Exited 的条目就地标记
/// Exited。读者路径(snapshot / 态势注入)对 Exited 即刻不可见;内存
/// 回收由 prune_exited 的 TTL 兜底(故已 Exited 的条目不重复标记、
/// 不刷新 last_event_at,否则 TTL 永远走不到)。返回本轮新标记的
/// `(tab_id, agent_id)` 列表(空 = 无变化,调用方不记日志)——
/// 跨机 peer sink 据此补发 agent_exited(2026-10-18),不再只报条数。
pub fn mark_tabs_missing_exited(
    registry: &AgentStateRegistry,
    active_tabs: &std::collections::HashSet<String>,
) -> Vec<(String, String)> {
    let now = SystemTime::now();
    let mut map = registry.lock();
    let mut marked = Vec::new();
    for (tab_id, entry) in map.iter_mut() {
        if entry.state != AgentRunState::Exited && !active_tabs.contains(tab_id) {
            entry.cancellation_history.taint();
            entry.state = AgentRunState::Exited;
            clear_observed_cwd(entry);
            entry.runtime_idle_proof = None;
            entry.options.clear();
            entry.agy_status = None;
            // 2026-10-30:tab 消失 = 实例没了 → 已验证运行时状态一并作废
            // (与 agent_exited 事件路径同款清理,spec §7「退出时清理」)。
            entry.verified_runtime_status = None;
            entry.verified_runtime_generation = None;
            entry.coordination_facts = InstanceFactSet::default();
            entry.last_event_kind = "agent_exited";
            entry.last_event_at = now;
            marked.push((tab_id.clone(), entry.agent_id.clone()));
        }
    }
    marked
}

/// 全部 tab_id(升序,单次锁,不克隆条目)。hello 回放用它逐条调用
/// `peer_sender::with_agent_event_for_tab` —— 避免整表克隆 / 长锁
/// (2026-10-17 review)。
pub fn tab_ids(registry: &AgentStateRegistry) -> Vec<String> {
    let mut ids: Vec<String> = registry.lock().keys().cloned().collect();
    ids.sort();
    ids
}

/// 每轮 watcher 观察在任何状态 finalize 之前对账实例代号。
/// 代号变化或本轮读取失败都会作废旧实例的核验来源与已投影字段;
/// 返回是否真的清除了旧事实。
pub fn reconcile_observed_instance(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    generation: Option<&str>,
) -> bool {
    let stale = {
        let mut map = registry.lock();
        let Some(entry) = map.get_mut(tab_id) else {
            return false;
        };
        if entry.agent_id != agent_id {
            return false;
        }
        entry.last_observation_at = SystemTime::now();
        let stale = entry.verified_runtime_status.is_some()
            && (entry.verified_runtime_generation.as_deref() != generation || generation.is_none());
        if entry.observed_instance_generation.as_deref() != generation {
            entry.coordination_facts = InstanceFactSet::default();
        }
        let mut accepted_generation = generation;
        match generation {
            Some(next) => {
                if entry.history_capacity_exhausted {
                    accepted_generation = None;
                } else if entry
                    .cancellation_history_generation
                    .as_deref()
                    .is_some_and(|previous| previous != next)
                    || entry.cancellation_history_agent_id != entry.agent_id
                {
                    if retire_cancellation_history(entry) {
                        entry.cancellation_history = CancellationObservationHistory::new(false);
                        entry.cancellation_history_agent_id = entry.agent_id.clone();
                        entry.state = AgentRunState::Running;
                        entry.runtime_idle_proof = None;
                        entry.observation_captured_at = None;
                        entry.observation_frame_fingerprint = None;
                        entry.observation_scope = ObservedProjectScope::default();
                        entry.observation_sample_ticket_published = false;
                        entry.busy_captured_at = None;
                    } else {
                        accepted_generation = None;
                    }
                }
                if accepted_generation.is_some() {
                    entry.cancellation_history_generation = Some(next.to_owned());
                }
            }
            None if entry.cancellation_history_agent_id
                != crate::agents::catalog::ANTIGRAVITY_CLI_ID =>
            {
                entry.cancellation_history.break_continuity();
            }
            None => {}
        }
        if accepted_generation.is_none()
            || entry.observed_instance_generation.as_deref() != accepted_generation
        {
            clear_observed_cwd(entry);
        }
        if entry.observed_instance_generation.as_deref() != accepted_generation {
            entry.screen_observation = None;
            entry.screen_writer_epoch = None;
        }
        entry.observed_instance_generation = accepted_generation.map(str::to_string);
        entry.observed_instance_checked = true;
        stale
    };
    if stale {
        clear_verified_runtime_status(registry, tab_id, Some(agent_id));
    }
    stale
}

/// 原生frame采样的单调时间；由watcher在事件判定前登记，不以publish/consume时间替代。
pub fn record_observation_capture(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    generation: Option<&str>,
    captured_at: Option<std::time::Instant>,
) {
    record_observation_frame(registry, tab_id, agent_id, generation, captured_at, None);
}

/// 时间与指纹必须来自同一次原生grid锁内采样，缺任一证明不能解释为own input。
pub fn record_observation_frame(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    generation: Option<&str>,
    captured_at: Option<std::time::Instant>,
    frame_fingerprint: Option<String>,
) {
    let mut map = registry.lock();
    if let Some(entry) = map.get_mut(tab_id) {
        entry.observation_sample_ticket_published = false;
        entry.observation_scope = ObservedProjectScope::default();
        entry.observation_captured_at = captured_at.filter(|_| {
            entry.agent_id == agent_id
                && entry.observed_instance_checked
                && generation.is_some()
                && entry.observed_instance_generation.as_deref() == generation
        });
        entry.observation_frame_fingerprint =
            frame_fingerprint.filter(|_| entry.observation_captured_at.is_some());
    }
}

/// 记录「本次已验证的运行时状态」(2026-10-29,spec §7)。
///
/// 写入前提:**条目存在**且**前台身份与调用方一致** —— 不同 agentId
/// 一律拒写(旧实例的核验结果不能落到新实例头上;身份变化的清理由
/// [`apply_payload`] 负责)。
///
/// 返回是否真的写入(调用方据此决定要不要发状态刷新)。
pub fn record_verified_runtime_status(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    generation: Option<String>,
    status: AgentUiStatus,
) -> bool {
    if status.is_empty() {
        return false;
    }
    let _observation_update = registry.begin_observation_update();
    let mut map = registry.lock();
    let Some(entry) = map.get_mut(tab_id) else {
        return false; // 无条目 = 该 pane 没有已知 agent,不凭空建条目
    };
    if entry.agent_id != agent_id {
        return false; // 身份不符:不是同一个实例
    }
    if entry.state == AgentRunState::Exited {
        // 实例已退出 —— 那次核验的依据没了,拒写(spec §7「退出时清理」)。
        return false;
    }
    // 完成过 watcher 对账后,任何代号不匹配(含本轮身份读取失败)都拒写;
    // 尚未观察的 legacy / test 路径保持原有 None 语义。
    if entry.observed_instance_checked
        && entry.observed_instance_generation.as_deref() != generation.as_deref()
    {
        return false;
    }
    // 实例代号:同一个 agent 换实例时,旧的核验事实整体作废(新实例的
    // 核验值只属于新实例)。
    if let Some(generation) = generation {
        if entry
            .verified_runtime_generation
            .as_ref()
            .is_some_and(|prev| prev != &generation)
        {
            entry.verified_runtime_status = None;
        }
        entry.verified_runtime_generation = Some(generation);
    }
    // 逐字段并入:本次核验到的字段覆盖,本次没核验到的字段保留(旧的
    // 核验事实不该被一次部分核验抹掉)。屏幕证据矛盾时由
    // `invalidate_contradicted` 作废对应字段。
    let observed_at = chrono::Utc::now();
    let fact_generation = entry
        .verified_runtime_generation
        .clone()
        .or_else(|| entry.observed_instance_generation.clone());
    let verified_model = status.model.clone();
    let verified_thinking = status.thinking.clone();
    let verified_permission = status.permission.clone();
    let target = entry
        .verified_runtime_status
        .get_or_insert_with(AgentUiStatus::default);
    if let Some(model) = status.model {
        target.model = Some(model);
    }
    if let Some(thinking) = status.thinking {
        target.thinking = Some(thinking);
    }
    if let Some(permission) = status.permission {
        target.permission = Some(permission);
    }
    if target.is_empty() {
        entry.verified_runtime_status = None;
        return false;
    }
    let fact = |existing: Option<&crate::coordination::model::Fact<String>>,
                value: String|
     -> crate::coordination::model::Fact<String> {
        let value =
            crate::llm::scrub::scrub_text(&value, crate::llm::scrub::ScrubLevel::Strict).text;
        // 值未变化 → 复用原事实时间；只有真的变化才换新时间戳 (W1)。
        crate::coordination::model::Fact::verified_or_new(
            existing,
            value,
            observed_at,
            fact_generation.clone(),
        )
    };
    if let Some(model) = verified_model {
        entry.coordination_facts.actual_model =
            Some(fact(entry.coordination_facts.actual_model.as_ref(), model));
    }
    if let Some(thinking) = verified_thinking {
        entry.coordination_facts.actual_thinking = Some(fact(
            entry.coordination_facts.actual_thinking.as_ref(),
            thinking,
        ));
    }
    if let Some(permission) = verified_permission {
        entry.coordination_facts.actual_permission = Some(fact(
            entry.coordination_facts.actual_permission.as_ref(),
            permission,
        ));
    }
    true
}

/// 作废当前 pane 的已验证运行时状态(实例已换 / 退出)。
///
/// 同一 agent 换实例时,旧实例的核验事实必须整体作废 —— 它描述的是**旧
/// 实例**,挂在新实例上就是假事实(spec §7「身份改变时按来源清理」)。
///
/// `agent_id` 给了就只作废**同一身份**的那份(不同身份早该由身份清理
/// 路径处理)。
///
/// 返回是否真的作废过(有东西被清掉)。
pub fn clear_verified_runtime_status(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: Option<&str>,
) -> bool {
    let _observation_update = registry.begin_observation_update();
    let mut map = registry.lock();
    let Some(entry) = map.get_mut(tab_id) else {
        return false;
    };
    if let Some(agent) = agent_id {
        if entry.agent_id != agent {
            return false;
        }
    }
    entry.runtime_idle_proof = None;
    let verified = entry.verified_runtime_status.take();
    // status_update已把核验值投影进ui_status；只清来源而保留投影，会让
    // 纯读registry的快照继续展示/回灌旧字段。但**当前 ui 值与 verified
    // 不同**说明那是更新的屏幕证据，必须保留（F1）；只清与 verified 逐字
    // 相同的那一份投影，保留 context 等无关观测与 roster 身份。
    if let (Some(verified), Some(ui)) = (verified.as_ref(), entry.ui_status.as_mut()) {
        if verified.model.is_some() && ui.model == verified.model {
            ui.model = None;
        }
        if verified.thinking.is_some() && ui.thinking == verified.thinking {
            ui.thinking = None;
        }
        if verified.permission.is_some() && ui.permission == verified.permission {
            ui.permission = None;
        }
        if ui.is_empty() {
            entry.ui_status = None;
        }
    }
    entry.verified_runtime_generation = None;
    // 只清 verified_runtime 来源的 actual 行；直接屏幕事实（及 context）必须
    // 保留，不能因为核验来源失效而删掉真实屏幕观察（F1）。
    let clear_verified_row = |row: &mut Option<Fact<String>>| {
        if row
            .as_ref()
            .is_some_and(|fact| fact.source == "verified_runtime")
        {
            *row = None;
        }
    };
    clear_verified_row(&mut entry.coordination_facts.actual_model);
    clear_verified_row(&mut entry.coordination_facts.actual_thinking);
    clear_verified_row(&mut entry.coordination_facts.actual_permission);
    verified.is_some()
}

pub fn record_coordination_facts(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    facts: InstanceFactSet,
) -> bool {
    let mut map = registry.lock();
    let Some(entry) = map.get_mut(tab_id) else {
        return false;
    };
    if entry.agent_id != agent_id || entry.state == AgentRunState::Exited {
        return false;
    }
    entry.coordination_facts = facts;
    true
}

/// 屏幕来源 runtime actual 事实的有效期（秒）。
///
/// `observed_at` 是**最近一次从新鲜当前帧解析出该值**的时刻（值相同也会
/// 刷新）；`stale_after = observed_at + 本值`。只有真实解析（`parse_ui_status`
/// 返回 Some）才刷新 —— watcher 保留的 `last_status` / retained fallback
/// 绝不刷新，避免把陈旧显示值变成「刚观察到」的证据。verified_runtime
/// 事实没有人工 TTL（按实例代号失效），不在此口径内。
pub const SCREEN_ACTUAL_FACT_TTL_SECS: i64 = 15;

/// 同一新鲜当前帧重新解析出**相同**屏幕字段值时，延长既有 screen 来源
/// actual 事实的观察时间与有效期。
///
/// 只处理 `source == "screen"`、`generation` 与当前已对账实例逐字一致的
/// 事实：值不同不在这里写（由 StatusUpdate / finalize 的变更路径负责），
/// verified_runtime 事实原样保留，`screen` 里没有的字段（None）不刷新。
/// 纯内存、不取其它锁、不做 IO；返回是否真的有字段被刷新。
pub fn refresh_screen_actual_facts(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    generation: Option<&str>,
    screen: &AgentUiStatus,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let mut map = registry.lock();
    let Some(entry) = map.get_mut(tab_id) else {
        return false;
    };
    if entry.agent_id != agent_id
        || entry.state == AgentRunState::Exited
        || !entry.observed_instance_checked
        || generation.is_none()
        || entry.observed_instance_generation.as_deref() != generation
    {
        return false;
    }
    let deadline = now + chrono::Duration::seconds(SCREEN_ACTUAL_FACT_TTL_SECS);
    let mut changed = false;
    let facts = &mut entry.coordination_facts;
    let refresh = |fact: &mut Option<Fact<String>>, value: Option<&String>| {
        let (Some(fact), Some(value)) = (fact.as_mut(), value) else {
            return false;
        };
        if fact.source != "screen"
            || fact.value != *value
            || fact.generation.as_deref() != generation
        {
            return false;
        }
        fact.observed_at = now;
        fact.stale_after = Some(deadline);
        true
    };
    changed |= refresh(&mut facts.actual_model, screen.model.as_ref());
    changed |= refresh(&mut facts.actual_thinking, screen.thinking.as_ref());
    changed |= refresh(&mut facts.actual_permission, screen.permission.as_ref());
    if let (Some(fact), Some(pct)) = (facts.actual_context_pct.as_mut(), screen.context_pct) {
        if fact.source == "screen" && fact.value == pct && fact.generation.as_deref() == generation
        {
            fact.observed_at = now;
            fact.stale_after = Some(deadline);
            changed = true;
        }
    }
    changed |= refresh(
        &mut facts.actual_context_detail,
        screen.context_detail.as_ref(),
    );
    changed
}

/// 读当前 pane 的已验证运行时状态(spec §7 的第二优先级来源)。
pub fn verified_runtime_status(
    registry: &AgentStateRegistry,
    tab_id: &str,
) -> Option<AgentUiStatus> {
    registry
        .lock()
        .get(tab_id)
        .and_then(|e| e.verified_runtime_status.clone())
}

/// 运行时状态的来源优先级合并(spec §7):
/// **实时屏幕解析 > 已验证运行时状态 > 模型库绑定兜底**。
///
/// 逐字段取第一个有值的 —— 屏幕解析到的新字段立刻盖过旧核验值,而
/// 屏幕没渲染的字段(实测 Claude 的状态栏没有模型段)由已验证运行时
/// 状态补上,再没有才回落到模型库绑定(只有 model 段)。
///
/// 三段全空 → `None`(调用方据此不带状态)。
pub fn merge_runtime_status(
    screen: Option<&AgentUiStatus>,
    verified: Option<&AgentUiStatus>,
    fallback: Option<&AgentUiStatus>,
) -> Option<AgentUiStatus> {
    let pick = |field: fn(&AgentUiStatus) -> Option<String>| -> Option<String> {
        screen
            .and_then(field)
            .or_else(|| verified.and_then(field))
            .or_else(|| fallback.and_then(field))
    };
    let merged = AgentUiStatus {
        model: pick(|s| s.model.clone()),
        thinking: pick(|s| s.thinking.clone()),
        permission: pick(|s| s.permission.clone()),
        // context 只来自屏幕解析(核验与绑定兜底都不产出 context 段)。
        context_pct: screen.and_then(|s| s.context_pct),
        context_detail: screen.and_then(|s| s.context_detail.clone()),
    };
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

/// 快照(按 tab_id 排序,输出确定性)。
pub fn snapshot(registry: &AgentStateRegistry) -> Vec<(String, AgentInstanceState)> {
    let map = registry.lock();
    let mut v: Vec<_> = map.iter().map(|(k, e)| (k.clone(), e.clone())).collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// sink 实现:常驻注册进 AgentStatusSinkRegistry 扇出。纪律(对齐
/// LlmEventSink):同步非阻塞、绝不 panic 上抛、失败静默。
pub struct RegistrySink {
    pub registry: AgentStateRegistry,
}

impl RegistrySink {
    pub fn new(registry: AgentStateRegistry) -> Self {
        Self { registry }
    }
}

impl AgentStatusSink for RegistrySink {
    fn emit(&self, payload: &TuiInteractionPayload) {
        let _observation_update = self.registry.begin_observation_update();
        let now = SystemTime::now();
        let mut map = self.registry.lock();
        apply_payload(&mut map, payload, now);
        prune_exited(&mut map, now);
    }

    fn on_polled_observations(
        &self,
        observations: &[crate::pty::interaction_watch::TabObservation],
        watcher: &crate::pty::interaction_watch::InteractionWatcher,
    ) {
        let mut map = self.registry.lock();
        for observation in observations {
            if let Some(entry) = map.get_mut(&observation.tab_id) {
                if !entry.observation_sample_ticket_published {
                    record_polled_safety_frame(entry, observation, watcher);
                }
            }
        }
    }
}

fn record_polled_safety_frame(
    entry: &mut AgentInstanceState,
    observation: &crate::pty::interaction_watch::TabObservation,
    watcher: &crate::pty::interaction_watch::InteractionWatcher,
) {
    use crate::pty::interaction_watch::SafetyObservationState;
    if !entry.cancellation_history.active()
        || entry.cancellation_history_agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID
    {
        return;
    }
    let identity_matches = observation.fg_unknown.is_none()
        && observation.agent_id.as_deref() == Some(entry.agent_id.as_str())
        && observation.instance_generation.is_some()
        && entry.observed_instance_checked
        && observation.instance_generation == entry.observed_instance_generation;
    if !identity_matches {
        entry.cancellation_history.break_continuity();
        entry.observed_instance_generation = None;
        entry.screen_writer_epoch = None;
        entry.observation_captured_at = None;
        entry.observation_frame_fingerprint = None;
        entry.observation_scope = ObservedProjectScope::default();
        return;
    }
    let state = match watcher.safety_observation_state(observation) {
        Some(SafetyObservationState::Waiting) => Some(AgentRunState::Waiting),
        Some(SafetyObservationState::Busy | SafetyObservationState::Resolved) => {
            Some(AgentRunState::Busy)
        }
        None if entry.state == AgentRunState::Busy
            && watcher.runtime_idle_proof(observation).is_none() =>
        {
            Some(AgentRunState::Busy)
        }
        _ => None,
    };
    if let Some(state) = state {
        if !entry.history_capacity_exhausted {
            entry.cancellation_history.record_related_frame_scoped(
                state,
                entry.observation_captured_at,
                entry.observation_frame_fingerprint.clone(),
                SystemTime::now(),
                entry.observation_scope.clone(),
            );
        }
    } else {
        entry.cancellation_history.clear_related_frame();
    }
}

/// 从首次native/grid读取之前持有；所有失败路径Drop都断开原观察连续性。
pub struct SafetyObservationCapture {
    registry: AgentStateRegistry,
    pane_id: String,
    original: Option<Arc<CancellationObservationHistory>>,
    original_cwd: Option<String>,
    original_cwd_revision: u64,
    scope: ObservedProjectScope,
    completed: bool,
}

pub fn begin_safety_observation_capture_with_projects(
    registry: &AgentStateRegistry,
    pane_id: &str,
    projects: &crate::coordination::project::ProjectRegistry,
) -> SafetyObservationCapture {
    let mut capture = begin_safety_observation_capture(registry, pane_id);
    // 原history在途票先登记；FS解析期间不持registry锁，publish时再核对原cwd。
    capture.scope = projects.capture_observed_scope(capture.original_cwd.as_deref());
    capture
}

pub fn begin_safety_observation_capture(
    registry: &AgentStateRegistry,
    pane_id: &str,
) -> SafetyObservationCapture {
    let (original, original_cwd, original_cwd_revision) = registry
        .lock()
        .get(pane_id)
        .filter(|entry| entry.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID)
        .map(|entry| {
            entry
                .cancellation_history
                .capture_inflight
                .fetch_add(1, Ordering::SeqCst);
            (
                Some(entry.cancellation_history.clone()),
                entry.cwd.clone(),
                entry.cwd_revision,
            )
        })
        .unwrap_or_default();
    SafetyObservationCapture {
        registry: registry.clone(),
        pane_id: pane_id.into(),
        original,
        scope: ObservedProjectScope {
            observed_cwd: original_cwd.clone(),
            ..Default::default()
        },
        original_cwd,
        original_cwd_revision,
        completed: false,
    }
}

impl SafetyObservationCapture {
    /// 最初采样时注册表无条目；后来的并发插入不得由旧帧覆盖。
    pub fn began_vacant(&self) -> bool {
        self.original.is_none()
    }

    /// 只在采样时和提交时均为空时，原子建立首代 Running。
    /// 调用方仍须在调用前复验原 PTY/writer/grid；本方法不执行 OS 采样。
    pub fn seed_first_running(&self, agent_id: &str, generation: &str) -> bool {
        if !self.began_vacant() || agent_id.is_empty() || generation.is_empty() {
            return false;
        }
        let _observation_update = self.registry.begin_observation_update();
        let mut map = self.registry.lock();
        let std::collections::hash_map::Entry::Vacant(slot) = map.entry(self.pane_id.clone())
        else {
            return false;
        };
        let mut entry = seed_entry(
            agent_id,
            AgentRunState::Running,
            String::new(),
            Vec::new(),
            None,
        );
        entry.observed_instance_generation = Some(generation.to_owned());
        entry.observed_instance_checked = true;
        entry.cancellation_history_generation = Some(generation.to_owned());
        entry.last_observation_at = SystemTime::now();
        slot.insert(entry);
        true
    }

    pub fn publish(
        self,
        observation: &crate::pty::interaction_watch::TabObservation,
        captured_at: Option<std::time::Instant>,
        frame_fingerprint: Option<String>,
        watcher: &crate::pty::interaction_watch::InteractionWatcher,
    ) {
        self.publish_inner(observation, captured_at, frame_fingerprint, Some(watcher));
    }
    /// 控制流程结束前保守登记这张原帧；不授Idle/豁免，仍须精确原phase证据解释。
    pub fn publish_related_frame(
        self,
        observation: &crate::pty::interaction_watch::TabObservation,
        captured_at: Option<std::time::Instant>,
        frame_fingerprint: Option<String>,
    ) {
        self.publish_inner(observation, captured_at, frame_fingerprint, None);
    }
    fn publish_inner(
        mut self,
        observation: &crate::pty::interaction_watch::TabObservation,
        captured_at: Option<std::time::Instant>,
        frame_fingerprint: Option<String>,
        watcher: Option<&crate::pty::interaction_watch::InteractionWatcher>,
    ) {
        let mut map = self.registry.lock();
        let mut published = false;
        if observation.tab_id == self.pane_id {
            if let (Some(entry), Some(original)) =
                (map.get_mut(&self.pane_id), self.original.as_ref())
            {
                let identity_matches = Arc::ptr_eq(original, &entry.cancellation_history)
                    && original.active()
                    && observation.fg_unknown.is_none()
                    && observation.agent_id.as_deref() == Some(entry.agent_id.as_str())
                    && observation.instance_generation.is_some()
                    && entry.observed_instance_checked
                    && observation.instance_generation == entry.observed_instance_generation;
                if identity_matches {
                    entry.observation_scope = if entry.cwd == self.original_cwd
                        && entry.cwd_revision == self.original_cwd_revision
                        && entry.cwd_revision != u64::MAX
                    {
                        self.scope.clone()
                    } else {
                        ObservedProjectScope {
                            observed_cwd: self.original_cwd.clone(),
                            ..Default::default()
                        }
                    };
                    entry.observation_captured_at = captured_at;
                    entry.observation_frame_fingerprint =
                        frame_fingerprint.filter(|_| captured_at.is_some());
                    if entry.observation_captured_at.is_none()
                        || entry.observation_frame_fingerprint.is_none()
                    {
                        entry.cancellation_history.break_continuity();
                    }
                    if let Some(watcher) = watcher {
                        record_polled_safety_frame(entry, observation, watcher);
                    } else {
                        entry.cancellation_history.record_related_frame_scoped(
                            AgentRunState::Busy,
                            captured_at,
                            entry.observation_frame_fingerprint.clone(),
                            SystemTime::now(),
                            entry.observation_scope.clone(),
                        );
                    }
                    entry.observation_sample_ticket_published = true;
                    published = true;
                }
            }
        }
        if let Some(original) = &self.original {
            if !published {
                original.break_continuity();
            }
            original.capture_inflight.fetch_sub(1, Ordering::SeqCst);
        }
        self.completed = true;
    }
}

impl Drop for SafetyObservationCapture {
    fn drop(&mut self) {
        if !self.completed {
            let _map = self.registry.lock();
            if let Some(original) = &self.original {
                original.break_continuity();
                original.capture_inflight.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }
}

fn seed_entry(
    agent_id: &str,
    state: AgentRunState,
    excerpt: String,
    options: Vec<MenuOption>,
    ui_status: Option<AgentUiStatus>,
) -> AgentInstanceState {
    AgentInstanceState {
        agent_id: agent_id.to_string(),
        state,
        excerpt,
        options,
        agy_status: None,
        ui_status,
        coordination_facts: InstanceFactSet::default(),
        verified_runtime_status: None,
        verified_runtime_generation: None,
        observed_instance_generation: None,
        screen_observation: None,
        screen_writer_epoch: None,
        pattern_health: Vec::new(),
        observed_instance_checked: false,
        cancellation_history: CancellationObservationHistory::new(matches!(
            state,
            AgentRunState::Busy | AgentRunState::Waiting
        )),
        cancellation_history_generation: None,
        cancellation_history_agent_id: agent_id.to_owned(),
        retired_busy_histories: Vec::new(),
        history_capacity_exhausted: false,
        observation_captured_at: None,
        observation_frame_fingerprint: None,
        observation_scope: ObservedProjectScope::default(),
        observation_sample_ticket_published: false,
        busy_captured_at: None,
        runtime_idle_proof: None,
        activity: VecDeque::new(),
        cwd: None,
        observed_cwd_revision: None,
        cwd_revision: 0,
        repo_key: None,
        git_branch: None,
        project: None,
        instance_number: None,
        last_event_kind: "seed",
        last_event_at: SystemTime::now(),
        last_observation_at: SystemTime::UNIX_EPOCH,
    }
}

/// 冷启动播种(watcher loop 启动时一次):仅当条目不存在时写入
/// (事件可能已先到,实时事件优先于快照)。
pub fn seed(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    state: AgentRunState,
    excerpt: String,
    options: Vec<MenuOption>,
    ui_status: Option<AgentUiStatus>,
) {
    let _observation_update = registry.begin_observation_update();
    let mut map = registry.lock();
    map.entry(tab_id.to_string())
        .or_insert_with(|| seed_entry(agent_id, state, excerpt, options, ui_status));
}

#[cfg(test)]
mod tests {
    #[test]
    fn vacant_capture_cannot_overwrite_concurrently_inserted_same_agent_generation() {
        use super::*;
        let registry = new_agent_state_registry();
        let old = begin_safety_observation_capture(&registry, "pane");
        assert!(old.began_vacant());
        seed(
            &registry,
            "pane",
            "codex",
            AgentRunState::Waiting,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane", "codex", Some("2:20"));
        assert!(!old.seed_first_running("codex", "1:10"));
        let entry = entry_snapshot(&registry, "pane").unwrap();
        assert_eq!(entry.state, AgentRunState::Waiting);
        assert_eq!(entry.observed_instance_generation.as_deref(), Some("2:20"));
        assert_eq!(
            entry.cancellation_history_generation.as_deref(),
            Some("2:20")
        );
    }

    #[test]
    fn vacant_capture_atomically_seeds_only_one_original_generation() {
        use super::*;
        let registry = new_agent_state_registry();
        let first = begin_safety_observation_capture(&registry, "pane");
        let late = begin_safety_observation_capture(&registry, "pane");
        assert!(!first.seed_first_running("codex", ""));
        assert!(first.seed_first_running("codex", "1:10"));
        assert!(!late.seed_first_running("codex", "2:20"));
        let entry = entry_snapshot(&registry, "pane").unwrap();
        assert_eq!(entry.state, AgentRunState::Running);
        assert_eq!(entry.observed_instance_generation.as_deref(), Some("1:10"));
        assert!(entry.observed_instance_checked);
        assert_eq!(
            entry.cancellation_history_generation.as_deref(),
            Some("1:10")
        );
        assert!(entry.runtime_idle_proof.is_none());
        assert!(!entry.observation_sample_ticket_published);
    }

    #[test]
    fn observation_capture_is_invalidated_by_seed_and_verified_runtime_writes() {
        use super::*;
        use crate::agents::observation::feed::ObservationFeed;
        let registry = new_agent_state_registry();
        let feed = ObservationFeed::<(), ()>::new("epoch", ());
        let writer_feed = feed.clone();
        registry.set_observation_update_hook(Some(std::sync::Arc::new(move || {
            Box::new(writer_feed.begin_source_update())
        })));

        let capture = feed.begin_capture().unwrap();
        seed(
            &registry,
            "pane",
            "codex",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        assert!(
            feed.publish(capture, ()).is_err(),
            "seed must invalidate a concurrent sample"
        );
        let capture = feed.begin_capture().unwrap();
        record_verified_runtime_status(
            &registry,
            "pane",
            "codex",
            Some("1:1".into()),
            AgentUiStatus {
                model: Some("model".into()),
                ..Default::default()
            },
        );
        assert!(
            feed.publish(capture, ()).is_err(),
            "verified runtime write must invalidate a concurrent sample"
        );
        let capture = feed.begin_capture().unwrap();
        clear_verified_runtime_status(&registry, "pane", Some("codex"));
        assert!(
            feed.publish(capture, ()).is_err(),
            "verified runtime clear must invalidate a concurrent sample"
        );
    }

    #[test]
    fn registry_sink_emit_invalidates_concurrent_observation_capture() {
        use super::*;
        use crate::agents::observation::feed::ObservationFeed;
        let registry = new_agent_state_registry();
        let feed = ObservationFeed::<(), ()>::new("epoch", ());
        let writer_feed = feed.clone();
        registry.set_observation_update_hook(Some(std::sync::Arc::new(move || {
            Box::new(writer_feed.begin_source_update())
        })));

        let sink = RegistrySink::new(registry.clone());
        let capture = feed.begin_capture().unwrap();
        sink.emit(&TuiInteractionPayload {
            kind: "status_update",
            tab_id: "pane".into(),
            agent_id: "codex".into(),
            excerpt: String::new(),
            options: Vec::new(),
            status: Some(AgentUiStatus {
                model: Some("gpt-5".into()),
                ..Default::default()
            }),
        });
        assert!(
            feed.publish(capture, ()).is_err(),
            "RegistrySink::emit must invalidate a concurrent observation sample"
        );
    }

    #[test]
    fn metadata_updates_invalidate_concurrent_observation_capture() {
        use super::*;
        use crate::agents::observation::feed::ObservationFeed;
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "codex",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        let feed = ObservationFeed::<(), ()>::new("epoch", ());
        let writer_feed = feed.clone();
        registry.set_observation_update_hook(Some(std::sync::Arc::new(move || {
            Box::new(writer_feed.begin_source_update())
        })));

        let capture = feed.begin_capture().unwrap();
        assert!(update_registry_cwd(&registry, "pane", "/tmp/project"));
        assert!(
            feed.publish(capture, ()).is_err(),
            "update_registry_cwd must invalidate a concurrent sample"
        );

        let capture = feed.begin_capture().unwrap();
        assert_eq!(
            replace_pane_projects(&registry, &[("pane".into(), "proj".into())]),
            vec!["pane".to_string()]
        );
        assert!(
            feed.publish(capture, ()).is_err(),
            "replace_pane_projects must invalidate a concurrent sample"
        );

        let capture = feed.begin_capture().unwrap();
        assert_eq!(
            replace_pane_instance_numbers(&registry, &[("pane".into(), 2)]),
            vec!["pane".to_string()]
        );
        assert!(
            feed.publish(capture, ()).is_err(),
            "replace_pane_instance_numbers must invalidate a concurrent sample"
        );
    }
    use super::*;
    use crate::agents::observation::screen::ScreenActivity;
    use crate::pty::interaction_watch::{AgentUiStatus, MenuOption};
    use crate::pty::status_sink::TuiInteractionPayload;

    fn payload(kind: &'static str, tab: &str, agent: &str, excerpt: &str) -> TuiInteractionPayload {
        TuiInteractionPayload {
            kind,
            tab_id: tab.to_string(),
            agent_id: agent.to_string(),
            excerpt: excerpt.to_string(),
            options: Vec::new(),
            status: None,
        }
    }

    fn poll_registry_safety_frame(
        watcher: &mut crate::pty::interaction_watch::InteractionWatcher,
        sink: &RegistrySink,
        agent: &str,
        screen: &str,
    ) -> (Vec<crate::pty::interaction_watch::InteractionEvent>, String) {
        use crate::pty::interaction_watch::{InteractionEvent, TabObservation};
        let ticket = begin_safety_observation_capture(&sink.registry, "t");
        let mut grid = crate::pty::screen::ScreenGrid::new(24, 100);
        grid.feed(screen.as_bytes());
        // 2026-11-24 review 修复:Idle 事件要求光标落在输入区。原始字节
        // 流把光标留在帧尾(feed 末尾),旧夹具会因此永远判 Unknown 而
        // 不再发 Idle —— 这里把光标重定位到该 agent 的 idle 锚点行
        // (有锚点才动;纯忙碌帧无锚点,保持原样)。
        let lines: Vec<&str> = screen.lines().collect();
        if let Some(anchor) = watcher.input_anchor_row(agent, &lines, u16::MAX) {
            let row = anchor as usize + 1; // vt100 光标寻址 1 起
            grid.feed(format!("\x1b[{row};1H").as_bytes());
        }
        let captured_at = std::time::Instant::now();
        let raw = grid.input_snapshot();
        let fingerprint = raw.observation_fingerprint(grid.resize_generation());
        let frame = grid.observation_frame(captured_at);
        let observation = TabObservation::from_frame(
            "t".into(),
            Some(agent.into()),
            frame,
            Some("42:1".into()),
            None,
        );
        sink.on_observations(std::slice::from_ref(&observation), watcher);
        let events = watcher.poll(std::slice::from_ref(&observation));
        ticket.publish(
            &observation,
            Some(captured_at),
            Some(fingerprint.clone()),
            watcher,
        );
        for event in &events {
            let (kind, tab, agent, excerpt, status) = match event {
                InteractionEvent::Busy {
                    tab_id,
                    agent_id,
                    excerpt,
                } => ("busy", tab_id, agent_id.as_str(), excerpt.as_str(), None),
                InteractionEvent::Idle {
                    tab_id,
                    agent_id,
                    excerpt,
                } => ("idle", tab_id, agent_id.as_str(), excerpt.as_str(), None),
                InteractionEvent::Waiting {
                    tab_id,
                    agent_id,
                    excerpt,
                } => ("waiting", tab_id, agent_id.as_str(), excerpt.as_str(), None),
                InteractionEvent::Resolved { tab_id } => ("resolved", tab_id, "", "", None),
                InteractionEvent::AgentAppeared { tab_id, agent_id } => {
                    ("agent_appeared", tab_id, agent_id.as_str(), "", None)
                }
                InteractionEvent::AgentExited { tab_id, agent_id } => {
                    ("agent_exited", tab_id, agent_id.as_str(), "", None)
                }
                InteractionEvent::StatusUpdate {
                    tab_id,
                    agent_id,
                    status,
                } => (
                    "status_update",
                    tab_id,
                    agent_id.as_str(),
                    "",
                    Some(status.clone()),
                ),
            };
            sink.emit(&TuiInteractionPayload {
                kind,
                tab_id: tab.clone(),
                agent_id: agent.into(),
                excerpt: excerpt.into(),
                options: vec![],
                status,
            });
        }
        sink.on_polled_observations(std::slice::from_ref(&observation), watcher);
        (events, fingerprint)
    }

    #[test]
    fn real_poll_continuous_busy_frames_enter_history_without_duplicate_ui_edges() {
        use crate::agents::catalog::load_catalog_from;
        use crate::pty::interaction_watch::{InteractionEvent, InteractionWatcher};
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "t",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "t", "claude-code", Some("42:1"));
        let sink = RegistrySink::new(registry.clone());
        let mut watcher = InteractionWatcher::new(&load_catalog_from(None)).0;
        for _ in 0..6 {
            poll_registry_safety_frame(&mut watcher, &sink, "claude-code", "result\r\n❯\r\nfooter");
        }
        let (events, _) = poll_registry_safety_frame(
            &mut watcher,
            &sink,
            "claude-code",
            "result\r\n❯ owned input\r\nfooter",
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, InteractionEvent::Busy { .. }))
                .count(),
            1
        );
        let history = entry_snapshot(&registry, "t").unwrap().cancellation_history;
        let first = history.observations();
        assert_eq!(first.len(), 1);
        history.acknowledge_through(first[0].sequence);
        let (events, original_hash) = poll_registry_safety_frame(
            &mut watcher,
            &sink,
            "claude-code",
            "result\r\n❯ owned input\r\nINDEPENDENT_OUTPUT",
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, InteractionEvent::Busy { .. })),
            "UI仍须边沿去重"
        );
        let pending = history.observations();
        assert_eq!(
            pending.len(),
            1,
            "无UI边沿的真实改帧仍须有原frame安全history"
        );
        assert_eq!(
            pending[0].frame_fingerprint.as_deref(),
            Some(original_hash.as_str())
        );
    }

    #[test]
    fn real_poll_same_waiting_fingerprint_keeps_changed_original_frame_history() {
        use crate::agents::catalog::load_catalog_from;
        use crate::pty::interaction_watch::{InteractionEvent, InteractionWatcher};
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "t",
            "kimi-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "t", "kimi-code", Some("42:1"));
        let sink = RegistrySink::new(registry.clone());
        let mut watcher = InteractionWatcher::new(&load_catalog_from(None)).0;
        let menu = "▶ Run this command?\r\n  $ ls src\r\n  ▶ 1. Approve once\r\n    2. Reject";
        let (events, _) = poll_registry_safety_frame(
            &mut watcher,
            &sink,
            "kimi-code",
            &format!("{menu}\r\nTip A"),
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, InteractionEvent::Waiting { .. }))
                .count(),
            1
        );
        let history = entry_snapshot(&registry, "t").unwrap().cancellation_history;
        let first = history.observations();
        assert_eq!(first.len(), 1);
        history.acknowledge_through(first[0].sequence);
        let (events, original_hash) = poll_registry_safety_frame(
            &mut watcher,
            &sink,
            "kimi-code",
            &format!("INDEPENDENT_WORK\r\n{menu}\r\nTip B"),
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, InteractionEvent::Waiting { .. })),
            "相同菜单指纹不重复推送UI"
        );
        let pending = history.observations();
        assert_eq!(pending.len(), 1, "Waiting指纹去重不能丢原frame");
        assert_eq!(
            pending[0].frame_fingerprint.as_deref(),
            Some(original_hash.as_str())
        );
    }

    #[test]
    fn real_poll_resolved_unknown_frame_is_not_a_running_placeholder() {
        use crate::agents::catalog::load_catalog_from;
        use crate::pty::interaction_watch::{InteractionEvent, InteractionWatcher};
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "t",
            "kimi-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "t", "kimi-code", Some("42:1"));
        let sink = RegistrySink::new(registry.clone());
        let mut watcher = InteractionWatcher::new(&load_catalog_from(None)).0;
        poll_registry_safety_frame(
            &mut watcher,
            &sink,
            "kimi-code",
            "▶ Run this command?\r\n  ▶ 1. Approve once\r\n    2. Reject",
        );
        let history = entry_snapshot(&registry, "t").unwrap().cancellation_history;
        let first = history.observations();
        history.acknowledge_through(first.last().unwrap().sequence);
        let (events, hash) = poll_registry_safety_frame(
            &mut watcher,
            &sink,
            "kimi-code",
            "independent output without any busy marker",
        );
        assert!(events
            .iter()
            .any(|event| matches!(event, InteractionEvent::Resolved { .. })));
        let pending = history.observations();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].frame_fingerprint.as_deref(), Some(hash.as_str()));
        assert_eq!(
            entry_snapshot(&registry, "t").unwrap().state,
            AgentRunState::Running
        );
    }

    #[test]
    fn source_ticket_pending_failure_and_recreated_entry_cannot_restore_original_continuity() {
        use crate::agents::catalog::load_catalog_from;
        use crate::pty::interaction_watch::{InteractionWatcher, TabObservation};
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "t",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "t", "claude-code", Some("42:1"));
        let original = entry_snapshot(&registry, "t").unwrap().cancellation_history;
        let ticket = begin_safety_observation_capture(&registry, "t");
        assert!(!entry_snapshot(&registry, "t")
            .unwrap()
            .safety_observation_ready());
        assert!(!original.clean());
        registry.lock().remove("t");
        seed(
            &registry,
            "t",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "t", "claude-code", Some("42:1"));
        let replacement = entry_snapshot(&registry, "t").unwrap().cancellation_history;
        assert!(!Arc::ptr_eq(&original, &replacement));
        let mut watcher = InteractionWatcher::new(&load_catalog_from(None)).0;
        let observation = TabObservation::from_frame(
            "t".into(),
            Some("claude-code".into()),
            crate::pty::screen_frame::ScreenFrame::for_test("stale source", 0),
            Some("42:1".into()),
            None,
        );
        watcher.poll(std::slice::from_ref(&observation));
        ticket.publish_related_frame(
            &observation,
            Some(std::time::Instant::now()),
            Some("old-frame".into()),
        );
        assert!(!original.active());
        assert!(original.pending_continuity_gap());
        assert!(replacement.observations().is_empty());
        assert!(entry_snapshot(&registry, "t")
            .unwrap()
            .observation_frame_fingerprint
            .is_none());
        let failed = begin_safety_observation_capture(&registry, "t");
        drop(failed);
        reconcile_observed_instance(&registry, "t", "claude-code", Some("42:1"));
        assert!(!entry_snapshot(&registry, "t")
            .unwrap()
            .safety_observation_continuous());
        assert!(!replacement.has_inflight_capture());
    }

    #[test]
    fn capture_ticket_rejects_missing_entry_wrong_pane_and_initial_absence() {
        use crate::agents::catalog::load_catalog_from;
        use crate::pty::interaction_watch::{InteractionWatcher, TabObservation};
        let watcher = InteractionWatcher::new(&load_catalog_from(None)).0;
        for variant in 0..3 {
            let registry = new_agent_state_registry();
            if variant != 2 {
                seed(
                    &registry,
                    "t",
                    "claude-code",
                    AgentRunState::Idle,
                    String::new(),
                    vec![],
                    None,
                );
                reconcile_observed_instance(&registry, "t", "claude-code", Some("42:1"));
            }
            let original = entry_snapshot(&registry, "t").map(|entry| entry.cancellation_history);
            let ticket = begin_safety_observation_capture(&registry, "t");
            if variant == 0 {
                registry.lock().remove("t");
            }
            if variant == 2 {
                seed(
                    &registry,
                    "t",
                    "claude-code",
                    AgentRunState::Idle,
                    String::new(),
                    vec![],
                    None,
                );
                reconcile_observed_instance(&registry, "t", "claude-code", Some("42:1"));
            }
            let observation = TabObservation::from_frame(
                if variant == 1 { "wrong-pane" } else { "t" }.into(),
                Some("claude-code".into()),
                crate::pty::screen_frame::ScreenFrame::for_test("old frame", 0),
                Some("42:1".into()),
                None,
            );
            ticket.publish(
                &observation,
                Some(std::time::Instant::now()),
                Some("old-frame".into()),
                &watcher,
            );
            if let Some(original) = original {
                assert!(!original.active());
                assert!(!original.has_inflight_capture());
                assert!(original.pending_continuity_gap());
            }
            if let Some(current) = entry_snapshot(&registry, "t") {
                assert!(current.observation_frame_fingerprint.is_none());
                assert!(current.cancellation_history.observations().is_empty());
            }
        }
    }

    #[test]
    fn adjacent_frame_dedup_survives_ack_but_not_intervening_activity_or_idle() {
        use crate::agents::catalog::load_catalog_from;
        use crate::pty::interaction_watch::InteractionWatcher;
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "t",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "t", "claude-code", Some("42:1"));
        let sink = RegistrySink::new(registry.clone());
        let mut watcher = InteractionWatcher::new(&load_catalog_from(None)).0;
        let idle = "result\r\n❯\r\nfooter";
        let a = "result\r\n❯ owned\r\nfooter";
        let b = "result\r\n❯ owned\r\nindependent";
        for _ in 0..6 {
            poll_registry_safety_frame(&mut watcher, &sink, "claude-code", idle);
        }
        poll_registry_safety_frame(&mut watcher, &sink, "claude-code", a);
        let history = entry_snapshot(&registry, "t").unwrap().cancellation_history;
        let pending = history.observations();
        history.acknowledge_through(pending.last().unwrap().sequence);
        poll_registry_safety_frame(&mut watcher, &sink, "claude-code", a);
        assert!(history.observations().is_empty());
        poll_registry_safety_frame(&mut watcher, &sink, "claude-code", b);
        poll_registry_safety_frame(&mut watcher, &sink, "claude-code", a);
        assert_eq!(history.observations().len(), 2);
        for _ in 0..6 {
            poll_registry_safety_frame(&mut watcher, &sink, "claude-code", idle);
        }
        let pending = history.observations();
        history.acknowledge_through(pending.last().unwrap().sequence);
        poll_registry_safety_frame(&mut watcher, &sink, "claude-code", a);
        assert_eq!(history.observations().len(), 1);
    }

    #[test]
    fn history_capacity_counts_unacknowledged_events_without_resetting_busy_taint() {
        let history = CancellationObservationHistory::new(false);
        for frame in 0..100 {
            let captured = std::time::Instant::now();
            history.record_busy(
                Some(captured),
                Some(format!("original-frame-{frame}")),
                SystemTime::now(),
            );
            let pending = history.observations();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].captured_at, Some(captured));
            history.acknowledge_through(pending[0].sequence);
            assert!(!history.clean());
        }
        for _ in 0..100 {
            history.record_busy(Some(std::time::Instant::now()), None, SystemTime::now());
        }
        let pending = history.observations();
        assert_eq!(pending.len(), 65);
        assert!(pending.last().unwrap().captured_at.is_none());
        history.acknowledge_through(pending.last().unwrap().sequence);
        assert!(history.observations().is_empty());
        assert!(!history.clean());
    }

    #[test]
    fn cancellation_history_keeps_real_busy_across_idle_identity_gaps_and_ledger_pruning() {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "t",
            "kimi-code",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "t", "kimi-code", Some("1:1"));
        let original = entry_snapshot(&registry, "t").unwrap().cancellation_history;
        assert!(original.clean(), "agent_appeared/seed Running只是占位");
        let capture = std::time::Instant::now();
        record_observation_capture(&registry, "t", "kimi-code", Some("1:1"), Some(capture));
        let sink = RegistrySink::new(registry.clone());
        sink.emit(&payload("busy", "t", "kimi-code", ""));
        for _ in 0..30 {
            sink.emit(&payload("idle", "t", "kimi-code", ""));
        }
        reconcile_observed_instance(&registry, "t", "kimi-code", None);
        reconcile_observed_instance(&registry, "t", "kimi-code", Some("1:1"));
        let current = entry_snapshot(&registry, "t").unwrap();
        assert!(Arc::ptr_eq(&original, &current.cancellation_history));
        assert!(!current.cancellation_history.clean());
        assert_eq!(
            current.cancellation_history.observations()[0].captured_at,
            Some(capture)
        );
        reconcile_observed_instance(&registry, "t", "kimi-code", Some("2:1"));
        let next = entry_snapshot(&registry, "t").unwrap();
        assert!(!Arc::ptr_eq(&original, &next.cancellation_history));
        assert!(next.cancellation_history.clean());
        sink.emit(&payload("agent_appeared", "t", "claude-code", ""));
        sink.emit(&payload("agent_appeared", "t", "kimi-code", ""));
        assert!(!entry_snapshot(&registry, "t")
            .unwrap()
            .cancellation_history
            .clean());
    }

    #[test]
    fn runtime_idle_proof_clears_on_transitions_and_never_enters_payload() {
        use crate::agents::catalog::load_catalog_from;
        use crate::pty::interaction_watch::{InteractionWatcher, TabObservation};
        let mut watcher = InteractionWatcher::new(&load_catalog_from(None)).0;
        // 光标放在输入锚点行(row 2):Idle 事件与证明自 2026-11-24 起
        // 要求输入区为空的光标证据。
        let obs = TabObservation::from_frame(
            "t1".into(),
            Some("kimi-code".into()),
            crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(
                "…\n ╭──────────╮\n │ >        │\n ╰──────────╯\n deepseek-v4-flash thinking\n",
                0,
                2,
                6,
            ),
            Some("123:456".into()),
            None,
        );
        for _ in 0..10 {
            watcher.poll(std::slice::from_ref(&obs));
        }
        let proof = watcher.runtime_idle_proof(&obs).unwrap();
        for kind in [
            "busy",
            "waiting",
            "resolved",
            "agent_appeared",
            "agent_exited",
        ] {
            let registry = new_agent_state_registry();
            seed(
                &registry,
                "t1",
                "kimi-code",
                AgentRunState::Idle,
                String::new(),
                Vec::new(),
                None,
            );
            replace_runtime_idle_proofs(
                &registry,
                [("t1".into(), proof.clone())].into_iter().collect(),
            );
            assert!(entry_snapshot(&registry, "t1")
                .unwrap()
                .runtime_idle_proof
                .is_some());
            let event = payload(kind, "t1", "kimi-code", "");
            apply_payload(&mut registry.lock(), &event, SystemTime::now());
            assert!(entry_snapshot(&registry, "t1")
                .unwrap()
                .runtime_idle_proof
                .is_none());
            replace_runtime_idle_proofs(
                &registry,
                [("t1".into(), proof.clone())].into_iter().collect(),
            );
            assert!(entry_snapshot(&registry, "t1")
                .unwrap()
                .runtime_idle_proof
                .is_none());
            let wire = serde_json::to_value(event).unwrap();
            assert_eq!(wire.as_object().unwrap().len(), 5);
            assert!(wire.get("runtime_idle_proof").is_none());
        }
        assert_eq!(format!("{proof:?}"), "RuntimeIdleProof { .. }");
    }

    // ── Task 3(2026-11-23 spec):ScreenObservation 注册表同步 ─────────────
    // screen_observation 是独立只读证据:只被「本轮 poll + 同 agent + 同
    // 实例代号」的当前观察替换;未知前台 / agent 切换 / 退出 / 本轮未观察
    // 一律清除,绝不让旧实例的画面挂到新实例头上。

    fn screen_obs_fixture(
        activity: ScreenActivity,
    ) -> crate::agents::observation::screen::ScreenObservation {
        crate::agents::observation::screen::ScreenObservation {
            activity,
            input_state: crate::agents::observation::screen::InputState::Unknown,
            captured_at: std::time::Instant::now(),
            frame_fingerprint: "fixture-fingerprint".into(),
            resize_generation: 0,
        }
    }

    fn screen_obs_update(
        agent: &str,
        generation: Option<&str>,
        activity: ScreenActivity,
    ) -> crate::agents::state_registry::ScreenObservationUpdate {
        crate::agents::state_registry::ScreenObservationUpdate {
            agent_id: agent.into(),
            instance_generation: generation.map(Into::into),
            writer_epoch: None,
            observation: screen_obs_fixture(activity),
        }
    }

    #[test]
    fn replace_screen_observations_requires_current_same_instance() {
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "kimi-code",
            AgentRunState::Idle,
            String::new(),
            Vec::new(),
            None,
        );
        reconcile_observed_instance(&reg, "t1", "kimi-code", Some("42:1"));
        // 同 agent + 同实例代号的当前观察 → 落入注册表。
        replace_screen_observations(
            &reg,
            [(
                "t1".into(),
                screen_obs_update("kimi-code", Some("42:1"), ScreenActivity::IdleCandidate),
            )]
            .into_iter()
            .collect(),
        );
        let entry = entry_snapshot(&reg, "t1").unwrap();
        assert_eq!(
            entry.screen_observation.as_ref().map(|obs| obs.activity),
            Some(ScreenActivity::IdleCandidate)
        );
        // 实例代号不匹配(换代)→ 清除,绝不挂到新实例头上。
        replace_screen_observations(
            &reg,
            [(
                "t1".into(),
                screen_obs_update("kimi-code", Some("42:2"), ScreenActivity::Active),
            )]
            .into_iter()
            .collect(),
        );
        assert!(entry_snapshot(&reg, "t1")
            .unwrap()
            .screen_observation
            .is_none());
        // agent 不匹配(前台换人)→ 清除。
        replace_screen_observations(
            &reg,
            [(
                "t1".into(),
                screen_obs_update("claude-code", Some("42:1"), ScreenActivity::Active),
            )]
            .into_iter()
            .collect(),
        );
        assert!(entry_snapshot(&reg, "t1")
            .unwrap()
            .screen_observation
            .is_none());
        // 识别不确定轮(该 tab 不在更新集)= 清除。
        replace_screen_observations(&reg, std::collections::HashMap::new());
        assert!(entry_snapshot(&reg, "t1")
            .unwrap()
            .screen_observation
            .is_none());
    }

    #[test]
    fn screen_writer_epoch_follows_only_its_accepted_frame_and_is_cleared_at_turnover() {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "kimi-code",
            AgentRunState::Idle,
            String::new(),
            Vec::new(),
            None,
        );
        reconcile_observed_instance(&registry, "pane", "kimi-code", Some("42:1"));
        let mut frame = screen_obs_update("kimi-code", Some("42:1"), ScreenActivity::IdleCandidate);
        frame.writer_epoch = Some("writer-one".into());
        replace_screen_observations(&registry, [("pane".into(), frame)].into());
        assert_eq!(
            entry_snapshot(&registry, "pane")
                .unwrap()
                .screen_writer_epoch
                .as_deref(),
            Some("writer-one")
        );

        reconcile_observed_instance(&registry, "pane", "kimi-code", Some("42:2"));
        assert!(entry_snapshot(&registry, "pane")
            .unwrap()
            .screen_writer_epoch
            .is_none());
        let mut late = screen_obs_update("kimi-code", Some("42:1"), ScreenActivity::Active);
        late.writer_epoch = Some("writer-one".into());
        replace_screen_observations(&registry, [("pane".into(), late)].into());
        assert!(entry_snapshot(&registry, "pane")
            .unwrap()
            .screen_writer_epoch
            .is_none());
    }

    /// 已退出实例没有「当前」屏幕事实:Exited 条目即使收到同身份更新也
    /// 不得保留 screen_observation。
    #[test]
    fn exited_entry_never_keeps_screen_observation() {
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "kimi-code",
            AgentRunState::Exited,
            String::new(),
            Vec::new(),
            None,
        );
        reconcile_observed_instance(&reg, "t1", "kimi-code", Some("42:1"));
        replace_screen_observations(
            &reg,
            [(
                "t1".into(),
                screen_obs_update("kimi-code", Some("42:1"), ScreenActivity::Active),
            )]
            .into_iter()
            .collect(),
        );
        assert!(entry_snapshot(&reg, "t1")
            .unwrap()
            .screen_observation
            .is_none());
    }

    /// 前台身份变化(apply_payload 换 agent / agent_exited 事件)同步
    /// 作废旧屏幕观察 —— 与 verified_runtime_status 同一清理纪律。
    #[test]
    fn apply_payload_identity_change_clears_screen_observation() {
        let mut map = HashMap::new();
        apply_payload(
            &mut map,
            &payload("idle", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        map.get_mut("t1").unwrap().screen_observation =
            Some(screen_obs_fixture(ScreenActivity::IdleCandidate));
        // 换成另一个 agent 的 payload:旧实例的屏幕观察作废。
        apply_payload(
            &mut map,
            &payload("busy", "t1", "claude-code", "干活"),
            SystemTime::now(),
        );
        assert!(map["t1"].screen_observation.is_none());
        map.get_mut("t1").unwrap().screen_observation =
            Some(screen_obs_fixture(ScreenActivity::Active));
        // 退出事件同样清除。
        apply_payload(
            &mut map,
            &payload("agent_exited", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        assert!(map["t1"].screen_observation.is_none());
    }

    // ── Task 5(2026-11-23 spec §8.3):pattern health 注册表同步 ───────────

    fn pattern_health_fixture(
        agent: &str,
    ) -> crate::agents::observation::screen::PatternHealthSnapshot {
        crate::agents::observation::screen::PatternHealthSnapshot {
            agent_id: agent.into(),
            category: crate::agents::observation::screen::PatternCategory::Idle,
            state: crate::agents::observation::screen::PatternHealthState::SuspectedDrift,
            last_match_ms: Some(1_700_000_000_000),
            consecutive_misses: 30,
            rows: 40,
            cols: 120,
            reason_code: Some(
                crate::agents::observation::screen::PatternHealthReason::StaticUnattributed,
            ),
        }
    }

    fn pattern_health_update(
        agent: &str,
        generation: Option<&str>,
    ) -> crate::agents::state_registry::PatternHealthUpdate {
        crate::agents::state_registry::PatternHealthUpdate {
            agent_id: agent.into(),
            instance_generation: generation.map(Into::into),
            entries: vec![pattern_health_fixture(agent)],
        }
    }

    #[test]
    fn replace_pattern_health_requires_current_same_instance() {
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "kimi-code",
            AgentRunState::Idle,
            String::new(),
            Vec::new(),
            None,
        );
        reconcile_observed_instance(&reg, "t1", "kimi-code", Some("42:1"));
        // 同 agent + 同实例代号 → 落入注册表。
        replace_pattern_health(
            &reg,
            [(
                "t1".into(),
                pattern_health_update("kimi-code", Some("42:1")),
            )]
            .into_iter()
            .collect(),
        );
        let entry = entry_snapshot(&reg, "t1").unwrap();
        assert_eq!(entry.pattern_health.len(), 1);
        assert_eq!(entry.pattern_health[0].agent_id, "kimi-code");
        // 代号不匹配(换代)→ 清除。
        replace_pattern_health(
            &reg,
            [(
                "t1".into(),
                pattern_health_update("kimi-code", Some("42:2")),
            )]
            .into_iter()
            .collect(),
        );
        assert!(entry_snapshot(&reg, "t1")
            .unwrap()
            .pattern_health
            .is_empty());
        // 前台换人 → 清除。
        replace_pattern_health(
            &reg,
            [(
                "t1".into(),
                pattern_health_update("claude-code", Some("42:1")),
            )]
            .into_iter()
            .collect(),
        );
        assert!(entry_snapshot(&reg, "t1")
            .unwrap()
            .pattern_health
            .is_empty());
        // 本轮不在更新集 → 清除。
        replace_pattern_health(&reg, std::collections::HashMap::new());
        assert!(entry_snapshot(&reg, "t1")
            .unwrap()
            .pattern_health
            .is_empty());
    }

    #[test]
    fn exited_entry_never_keeps_pattern_health() {
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "kimi-code",
            AgentRunState::Exited,
            String::new(),
            Vec::new(),
            None,
        );
        reconcile_observed_instance(&reg, "t1", "kimi-code", Some("42:1"));
        replace_pattern_health(
            &reg,
            [(
                "t1".into(),
                pattern_health_update("kimi-code", Some("42:1")),
            )]
            .into_iter()
            .collect(),
        );
        assert!(entry_snapshot(&reg, "t1")
            .unwrap()
            .pattern_health
            .is_empty());
    }

    #[test]
    fn apply_payload_identity_change_clears_pattern_health() {
        let mut map = HashMap::new();
        apply_payload(
            &mut map,
            &payload("idle", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        map.get_mut("t1").unwrap().pattern_health = vec![pattern_health_fixture("kimi-code")];
        apply_payload(
            &mut map,
            &payload("busy", "t1", "claude-code", "干活"),
            SystemTime::now(),
        );
        assert!(map["t1"].pattern_health.is_empty());
        map.get_mut("t1").unwrap().pattern_health = vec![pattern_health_fixture("claude-code")];
        apply_payload(
            &mut map,
            &payload("agent_exited", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        assert!(map["t1"].pattern_health.is_empty());
    }

    #[test]
    fn waiting_then_busy_clears_options() {
        let mut map = HashMap::new();
        let mut p = payload("waiting", "t1", "kimi-code", "等确认");
        p.options = vec![MenuOption {
            key: "1".into(),
            label: "允许".into(),
        }];
        apply_payload(&mut map, &p, SystemTime::now());
        assert_eq!(map["t1"].state, AgentRunState::Waiting);
        assert_eq!(map["t1"].options.len(), 1);
        apply_payload(
            &mut map,
            &payload("busy", "t1", "kimi-code", "干活中"),
            SystemTime::now(),
        );
        assert_eq!(map["t1"].state, AgentRunState::Busy);
        assert!(map["t1"].options.is_empty());
        assert_eq!(map["t1"].excerpt, "干活中");
    }

    #[test]
    fn status_update_preserves_on_none_and_never_clears_state() {
        let mut map = HashMap::new();
        apply_payload(
            &mut map,
            &payload("busy", "t1", "kimi-code", "x"),
            SystemTime::now(),
        );
        let mut sp = payload("status_update", "t1", "kimi-code", "");
        sp.status = Some(AgentUiStatus {
            model: Some("k3".into()),
            ..Default::default()
        });
        apply_payload(&mut map, &sp, SystemTime::now());
        assert_eq!(map["t1"].state, AgentRunState::Busy); // status_update 不动 state
        assert_eq!(
            map["t1"].ui_status.as_ref().unwrap().model.as_deref(),
            Some("k3")
        );
        // None 不覆盖旧值
        apply_payload(
            &mut map,
            &payload("status_update", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        assert_eq!(
            map["t1"].ui_status.as_ref().unwrap().model.as_deref(),
            Some("k3")
        );
    }

    // 发版评审 I-1(2026-09-24):解绑 / 删条目后 watcher 哨兵重发空
    // status 做清零 —— 落注册表时规整为 None(快照 wire 整键不序列化,
    // 与「补完仍全空不携带」的快照口径一致)。
    #[test]
    fn status_update_empty_status_normalizes_to_none() {
        let mut map = HashMap::new();
        let mut sp = payload("status_update", "t1", "claude-code", "");
        sp.status = Some(AgentUiStatus {
            model: Some("claude-old".into()),
            ..Default::default()
        });
        apply_payload(&mut map, &sp, SystemTime::now());
        assert!(map["t1"].ui_status.is_some());
        let mut clear = payload("status_update", "t1", "claude-code", "");
        clear.status = Some(AgentUiStatus::default());
        apply_payload(&mut map, &clear, SystemTime::now());
        assert_eq!(map["t1"].ui_status, None);
    }

    #[test]
    fn resolved_goes_running_and_empty_agent_id_keeps_old() {
        let mut map = HashMap::new();
        apply_payload(
            &mut map,
            &payload("waiting", "t1", "kimi-code", "等确认"),
            SystemTime::now(),
        );
        apply_payload(
            &mut map,
            &payload("resolved", "t1", "", ""),
            SystemTime::now(),
        );
        assert_eq!(map["t1"].state, AgentRunState::Running);
        assert_eq!(map["t1"].agent_id, "kimi-code"); // resolved payload agent_id 为空,不覆盖
    }

    #[test]
    fn exited_pruned_after_ttl() {
        let mut map = HashMap::new();
        let t0 = SystemTime::now();
        apply_payload(
            &mut map,
            &payload("agent_exited", "t1", "kimi-code", ""),
            t0,
        );
        assert_eq!(map["t1"].state, AgentRunState::Exited);
        prune_exited(&mut map, t0 + EXITED_PRUNE_TTL + Duration::from_secs(1));
        assert!(map.is_empty());
    }

    #[test]
    fn seed_does_not_overwrite_existing() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("busy", "t1", "kimi-code", "实时"),
            SystemTime::now(),
        );
        seed(
            &reg,
            "t1",
            "kimi-code",
            AgentRunState::Idle,
            "旧快照".into(),
            Vec::new(),
            None,
        );
        assert_eq!(reg.lock()["t1"].excerpt, "实时"); // 事件先到,seed 不覆盖
    }

    // v2.4.0 终审 M1(2026-09-23):tab 关闭 / EOF 不发 AgentExited 事件,
    // 注册表条目靠 watcher 主循环每轮 reconcile 就地标记 Exited。
    #[test]
    fn mark_tabs_missing_exited_marks_absent_live_entry() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("busy", "t1", "kimi-code", "干活"),
            SystemTime::now(),
        );
        let active = std::collections::HashSet::new();
        let n = mark_tabs_missing_exited(&reg, &active);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].0, "t1");
        assert_eq!(n[0].1, "kimi-code");
        let map = reg.lock();
        assert_eq!(map["t1"].state, AgentRunState::Exited);
        assert_eq!(map["t1"].last_event_kind, "agent_exited");
    }

    #[test]
    fn mark_tabs_missing_exited_does_not_remark_exited() {
        let reg = new_agent_state_registry();
        let t0 = SystemTime::now();
        apply_payload(
            &mut reg.lock(),
            &payload("agent_exited", "t1", "kimi-code", ""),
            t0,
        );
        let active = std::collections::HashSet::new();
        let n = mark_tabs_missing_exited(&reg, &active);
        assert_eq!(n.len(), 0); // 已 Exited 不重复标记
                                // last_event_at 不被刷新(否则 prune_exited 的 TTL 永远不到)。
        assert_eq!(reg.lock()["t1"].last_event_at, t0);
    }

    #[test]
    fn mark_tabs_missing_exited_leaves_active_entries() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        apply_payload(
            &mut reg.lock(),
            &payload("busy", "t2", "codex", "x"),
            SystemTime::now(),
        );
        let active: std::collections::HashSet<String> = ["t1".to_string()].into_iter().collect();
        let n = mark_tabs_missing_exited(&reg, &active);
        assert_eq!(n.len(), 1); // 只有 t2 被标记
        assert_eq!(n[0].0, "t2");
        let map = reg.lock();
        assert_eq!(map["t1"].state, AgentRunState::Idle); // active 不动
        assert_eq!(map["t2"].state, AgentRunState::Exited);
    }

    #[test]
    fn snapshot_sorted_by_tab_id() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t2", "a", ""),
            SystemTime::now(),
        );
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "a", ""),
            SystemTime::now(),
        );
        let keys: Vec<String> = snapshot(&reg).into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, vec!["t1", "t2"]);
        assert_eq!(tab_ids(&reg), vec!["t1".to_string(), "t2".to_string()]);
    }

    #[test]
    fn activity_ledger_records_busy_idle_waiting_edges() {
        let mut map = HashMap::new();
        let t0 = SystemTime::now();
        apply_payload(&mut map, &payload("busy", "t1", "kimi-code", "写代码"), t0);
        apply_payload(&mut map, &payload("idle", "t1", "kimi-code", "完成了"), t0);
        apply_payload(
            &mut map,
            &payload("waiting", "t1", "kimi-code", "等确认"),
            t0,
        );
        let acts: Vec<_> = map["t1"]
            .activity
            .iter()
            .map(|a| (a.state, a.excerpt.as_str()))
            .collect();
        assert_eq!(
            acts,
            vec![
                (AgentRunState::Busy, "写代码"),
                (AgentRunState::Idle, "完成了"),
                (AgentRunState::Waiting, "等确认"),
            ]
        );
    }

    #[test]
    fn activity_ledger_dedups_consecutive_and_skips_empty_excerpt() {
        let mut map = HashMap::new();
        let t0 = SystemTime::now();
        apply_payload(&mut map, &payload("busy", "t1", "a", "干活"), t0);
        apply_payload(&mut map, &payload("busy", "t1", "a", "干活"), t0); // 连续全同不记
        apply_payload(&mut map, &payload("busy", "t1", "a", ""), t0); // 空 excerpt 不记
        assert_eq!(map["t1"].activity.len(), 1);
        // 同 state 不同 excerpt 要记
        apply_payload(&mut map, &payload("busy", "t1", "a", "换个活"), t0);
        assert_eq!(map["t1"].activity.len(), 2);
    }

    #[test]
    fn activity_ledger_caps_at_20() {
        let mut map = HashMap::new();
        let t0 = SystemTime::now();
        for i in 0..25 {
            apply_payload(&mut map, &payload("busy", "t1", "a", &format!("活{i}")), t0);
        }
        assert_eq!(map["t1"].activity.len(), ACTIVITY_LEDGER_CAP);
        assert_eq!(map["t1"].activity.front().unwrap().excerpt, "活5"); // 最旧的被弹出
    }

    #[test]
    fn update_registry_cwd_writes_and_noops_on_missing() {
        let reg = new_agent_state_registry();
        assert!(!update_registry_cwd(&reg, "ghost", "/tmp")); // 无条目静默 no-op
        apply_payload(
            &mut reg.lock(),
            &payload("busy", "t1", "a", "x"),
            SystemTime::now(),
        );
        assert!(update_registry_cwd(&reg, "t1", "/tmp/proj"));
        assert_eq!(reg.lock()["t1"].cwd.as_deref(), Some("/tmp/proj"));
        // 2026-10-17(跨机卡片字段对齐):值未变 → false(调用方跳过补推)。
        assert!(!update_registry_cwd(&reg, "t1", "/tmp/proj"));
    }

    #[test]
    fn replace_pane_projects_full_replace_semantics() {
        let reg = new_agent_state_registry();
        for tab in ["t1", "t2"] {
            apply_payload(
                &mut reg.lock(),
                &payload("busy", tab, "a", "x"),
                SystemTime::now(),
            );
        }
        let changed = replace_pane_projects(&reg, &[("t1".to_string(), "文档站".to_string())]);
        assert_eq!(changed, vec!["t1".to_string()]);
        let map = reg.lock();
        assert_eq!(map["t1"].project.as_deref(), Some("文档站"));
        assert_eq!(map["t2"].project, None); // 帧内未出现 → 清掉
        drop(map);
        // 重复同步同一投影 → 零变化(前端 runningAgents 任意变化都会重发,
        // 未变的重复帧不得产生 peer 补推)。
        assert!(
            replace_pane_projects(&reg, &[("t1".to_string(), "文档站".to_string())]).is_empty()
        );
        // t1 从帧里消失也要清,且清空进入返回列表(清空传播)。
        assert_eq!(replace_pane_projects(&reg, &[]), vec!["t1".to_string()]);
        assert_eq!(reg.lock()["t1"].project, None);
    }

    /// 2026-11-16:本机展示序号的全量覆盖写入 —— 与 replace_pane_projects
    /// 同一语义(帧内出现才写,未出现清 None),返回实际变化的 tab 以
    /// 独占 peer 补推;不存在的 tab 不建条目。
    #[test]
    fn replace_pane_instance_numbers_full_replace_semantics() {
        let reg = new_agent_state_registry();
        for tab in ["t1", "t2"] {
            apply_payload(
                &mut reg.lock(),
                &payload("busy", tab, "a", "x"),
                SystemTime::now(),
            );
        }
        // 不存在的 tab 不建条目。
        assert!(replace_pane_instance_numbers(&reg, &[("ghost".to_string(), 9)]).is_empty());
        assert!(reg.lock().get("ghost").is_none());

        let changed = replace_pane_instance_numbers(&reg, &[("t1".to_string(), 4)]);
        assert_eq!(changed, vec!["t1".to_string()]);
        assert_eq!(reg.lock()["t1"].instance_number, Some(4));
        assert_eq!(reg.lock()["t2"].instance_number, None);

        // 重复同一投影 → 零变化(前端 runningAgents 任意变化都会重发)。
        assert!(replace_pane_instance_numbers(&reg, &[("t1".to_string(), 4)]).is_empty());
        assert_eq!(reg.lock()["t1"].instance_number, Some(4));

        // 序号变化与清空都进入返回列表(传播不依赖补集)。
        assert_eq!(
            replace_pane_instance_numbers(&reg, &[("t1".to_string(), 5)]),
            vec!["t1".to_string()]
        );
        assert_eq!(reg.lock()["t1"].instance_number, Some(5));
        assert_eq!(
            replace_pane_instance_numbers(&reg, &[]),
            vec!["t1".to_string()]
        );
        assert_eq!(reg.lock()["t1"].instance_number, None);
    }

    #[test]
    fn observed_cwd_updates_only_in_its_confirmed_generation() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;

        let reg = new_agent_state_registry();
        let now = SystemTime::now();
        apply_payload(
            &mut reg.lock(),
            &payload("busy", "t1", "kimi-code", "x"),
            now,
        );
        assert!(!update_observed_cwd(
            &reg,
            "t1",
            "kimi-code",
            "42:1",
            0,
            Some("/first")
        ));
        reconcile_observed_instance(&reg, "t1", "kimi-code", Some("42:1"));
        assert!(update_observed_cwd(
            &reg,
            "t1",
            "kimi-code",
            "42:1",
            0,
            Some("/first")
        ));
        assert!(update_observed_cwd(
            &reg,
            "t1",
            "kimi-code",
            "42:1",
            2,
            Some("/changed")
        ));
        assert!(!update_observed_cwd(
            &reg,
            "t1",
            "kimi-code",
            "42:1",
            1,
            Some("/late")
        ));
        assert_eq!(
            entry_snapshot(&reg, "t1").unwrap().cwd.as_deref(),
            Some("/changed")
        );

        reconcile_observed_instance(&reg, "t1", "kimi-code", None);
        assert!(entry_snapshot(&reg, "t1").unwrap().cwd.is_none());
        reconcile_observed_instance(&reg, "t1", "kimi-code", Some("43:1"));
        assert!(!update_observed_cwd(
            &reg,
            "t1",
            "kimi-code",
            "42:1",
            3,
            Some("/late")
        ));
        assert!(update_observed_cwd(
            &reg,
            "t1",
            "kimi-code",
            "43:1",
            0,
            Some("/replacement")
        ));

        apply_payload(
            &mut reg.lock(),
            &payload("agent_appeared", "t1", ANTIGRAVITY_CLI_ID, ""),
            now,
        );
        reconcile_observed_instance(&reg, "t1", ANTIGRAVITY_CLI_ID, Some("44:1"));
        assert!(!update_observed_cwd(
            &reg,
            "t1",
            ANTIGRAVITY_CLI_ID,
            "44:1",
            1,
            Some("/local-only")
        ));
        assert!(entry_snapshot(&reg, "t1").unwrap().cwd.is_none());
    }

    #[test]
    fn observed_cwd_resamples_same_revision_and_keeps_unchanged_idempotent() {
        let reg = new_agent_state_registry();
        let now = SystemTime::now();
        apply_payload(
            &mut reg.lock(),
            &payload("agent_appeared", "t1", "codex", ""),
            now,
        );
        reconcile_observed_instance(&reg, "t1", "codex", Some("52:1"));

        // 首次采样目录未知，随后同 revision 恢复为 Some("/first")
        assert!(!update_observed_cwd(&reg, "t1", "codex", "52:1", 0, None));
        assert!(entry_snapshot(&reg, "t1").unwrap().cwd.is_none());
        assert!(update_observed_cwd(
            &reg,
            "t1",
            "codex",
            "52:1",
            0,
            Some("/first")
        ));
        assert_eq!(
            entry_snapshot(&reg, "t1").unwrap().cwd.as_deref(),
            Some("/first")
        );
        let rev_after_first = entry_snapshot(&reg, "t1").unwrap().cwd_revision();
        assert!(set_observed_git_identity(
            &reg,
            "t1",
            "codex",
            "52:1",
            rev_after_first,
            Some("github.com/org/repo".into()),
            Some("main".into()),
        ));

        // 同 revision + 相同目录必须幂等：返回 false 且不递增 cwd_revision 或清空 Git 事实
        assert!(!update_observed_cwd(
            &reg,
            "t1",
            "codex",
            "52:1",
            0,
            Some("/first")
        ));
        let unchanged = entry_snapshot(&reg, "t1").unwrap();
        assert_eq!(unchanged.cwd_revision(), rev_after_first);
        assert_eq!(unchanged.repo_key.as_deref(), Some("github.com/org/repo"));
        assert_eq!(unchanged.git_branch.as_deref(), Some("main"));

        // 同 revision 传入 None 不得抹掉已确认目录
        assert!(!update_observed_cwd(&reg, "t1", "codex", "52:1", 0, None));
        assert_eq!(
            entry_snapshot(&reg, "t1").unwrap().cwd.as_deref(),
            Some("/first")
        );

        // 同 revision 目录真实变更为 Some("/second")：更新 cwd、递增 cwd_revision 并清空旧 Git 事实
        assert!(update_observed_cwd(
            &reg,
            "t1",
            "codex",
            "52:1",
            0,
            Some("/second")
        ));
        let updated = entry_snapshot(&reg, "t1").unwrap();
        assert_eq!(updated.cwd.as_deref(), Some("/second"));
        assert!(updated.cwd_revision() > rev_after_first);
        assert_eq!(updated.repo_key, None);
        assert_eq!(updated.git_branch, None);

        // 新 revision 才允许显式清空 cwd
        assert!(update_observed_cwd(&reg, "t1", "codex", "52:1", 1, None));
        assert_eq!(entry_snapshot(&reg, "t1").unwrap().cwd, None);
    }

    // ---- 2026-10-29 已验证运行时状态覆盖(spec §7)----

    fn status_with_model(model: &str) -> AgentUiStatus {
        AgentUiStatus {
            model: Some(model.to_string()),
            ..Default::default()
        }
    }

    /// 已验证的运行时模型**不被下一次空屏幕的库兜底覆盖**:
    /// 屏幕解析为空、模型库绑定兜底有值时,合并结果必须仍是已核验值。
    #[test]
    fn verified_runtime_status_model_survives_empty_screen_library_fallback() {
        let verified = status_with_model("kaya/deepseek-v4");
        let fallback = status_with_model("library-bound-model");
        let merged = merge_runtime_status(None, Some(&verified), Some(&fallback)).unwrap();
        assert_eq!(merged.model.as_deref(), Some("kaya/deepseek-v4"));
    }

    /// 新的**非空屏幕字段**优先:屏幕解析到的模型盖过旧的已核验值。
    #[test]
    fn fresh_screen_field_wins_over_verified_runtime_status() {
        let verified = status_with_model("old-model");
        let screen = AgentUiStatus {
            model: Some("new-model".into()),
            permission: Some("plan".into()),
            ..Default::default()
        };
        let merged = merge_runtime_status(Some(&screen), Some(&verified), None).unwrap();
        assert_eq!(merged.model.as_deref(), Some("new-model"));
        assert_eq!(merged.permission.as_deref(), Some("plan"));
    }

    /// `agent_exited` 清空覆盖:实例没了,那份核验结果就没有依据了。
    #[test]
    fn agent_exited_clears_verified_runtime_status() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            None,
            status_with_model("kaya/x")
        ));
        assert!(verified_runtime_status(&reg, "t1").is_some());
        apply_payload(
            &mut reg.lock(),
            &payload("agent_exited", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        assert!(verified_runtime_status(&reg, "t1").is_none());
    }

    /// 身份变化清空覆盖:旧实例的核验结果不挂到新实例头上。
    #[test]
    fn agent_identity_change_clears_verified_runtime_status() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            None,
            status_with_model("kaya/x")
        ));
        apply_payload(
            &mut reg.lock(),
            &payload("agent_exited", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        assert!(verified_runtime_status(&reg, "t1").is_none());
    }

    /// 不同 agentId 不得写入:旧实例的核验结果不能落到新实例头上。
    #[test]
    fn record_verified_runtime_status_rejects_other_agent_id() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        assert!(!record_verified_runtime_status(
            &reg,
            "t1",
            "kimi-code",
            None,
            status_with_model("kaya/x")
        ));
        assert!(verified_runtime_status(&reg, "t1").is_none());
        // 无条目也不凭空建条目。
        assert!(!record_verified_runtime_status(
            &reg,
            "ghost",
            "claude-code",
            None,
            status_with_model("kaya/x")
        ));
    }

    /// 逐字段并入:一次部分核验只更新它核验到的字段,其余保留。
    #[test]
    fn record_verified_runtime_status_merges_per_field() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "kimi-code",
            None,
            AgentUiStatus {
                model: Some("K3".into()),
                thinking: Some("high".into()),
                ..Default::default()
            },
        ));
        // 第二次只核验到 Permission —— 模型 / 思考保留。
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "kimi-code",
            None,
            AgentUiStatus {
                permission: Some("manual".into()),
                ..Default::default()
            },
        ));
        let verified = verified_runtime_status(&reg, "t1").unwrap();
        assert_eq!(verified.model.as_deref(), Some("K3"));
        assert_eq!(verified.thinking.as_deref(), Some("high"));
        assert_eq!(verified.permission.as_deref(), Some("manual"));
    }

    #[test]
    fn verified_runtime_updates_refresh_coordination_actual_facts() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        reconcile_observed_instance(&reg, "t1", "claude-code", Some("42:1700000000"));
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("42:1700000000".into()),
            AgentUiStatus {
                model: Some("model-x".into()),
                thinking: Some("low".into()),
                ..Default::default()
            },
        ));
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("42:1700000000".into()),
            AgentUiStatus {
                model: Some("model-y".into()),
                thinking: Some("high".into()),
                permission: Some("manual".into()),
                ..Default::default()
            },
        ));
        let map = reg.lock();
        let facts = &map["t1"].coordination_facts;
        assert_eq!(facts.actual_model.as_ref().unwrap().value, "model-y");
        assert_eq!(facts.actual_thinking.as_ref().unwrap().value, "high");
        assert_eq!(facts.actual_permission.as_ref().unwrap().value, "manual");
        for fact in [
            facts.actual_model.as_ref().unwrap(),
            facts.actual_thinking.as_ref().unwrap(),
            facts.actual_permission.as_ref().unwrap(),
        ] {
            assert_eq!(fact.source, "verified_runtime");
            assert_eq!(fact.generation.as_deref(), Some("42:1700000000"));
        }
    }

    #[test]
    fn verified_runtime_coordination_facts_are_strictly_scrubbed() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        reconcile_observed_instance(&reg, "t1", "claude-code", Some("42:1700000000"));
        let secret = "c2VjcmV0LW1vZGVsLXRva2VuLXZhbHVl";
        let raw = format!("-----BEGIN PRIVATE KEY-----\n{secret}\n-----END PRIVATE KEY-----");
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("42:1700000000".into()),
            AgentUiStatus {
                model: Some(raw),
                ..Default::default()
            },
        ));
        let map = reg.lock();
        let actual = map["t1"]
            .coordination_facts
            .actual_model
            .as_ref()
            .expect("actual model");
        assert!(!actual.value.contains(secret));
        assert!(!actual.value.contains("BEGIN PRIVATE KEY"));
    }

    /// 屏幕证据与已核验值矛盾 → 该字段的已核验值作废;屏幕随后不再显示
    /// 该字段时,**旧核验值不得冒出来**。
    #[test]
    fn newer_screen_evidence_invalidates_contradicted_verified_field() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "kimi-code",
            None,
            AgentUiStatus {
                model: Some("old-model".into()),
                ..Default::default()
            },
        ));
        // 屏幕给出**不同**的模型 → 旧的已核验模型作废。
        let mut sp = payload("status_update", "t1", "kimi-code", "");
        sp.status = Some(AgentUiStatus {
            model: Some("new-model".into()),
            ..Default::default()
        });
        apply_payload(&mut reg.lock(), &sp, SystemTime::now());
        assert!(verified_runtime_status(&reg, "t1").is_none());
        // 屏幕随后不再解析到模型(字段滚出 tail)→ 旧值也不许回来。
        let mut empty = payload("status_update", "t1", "kimi-code", "");
        empty.status = Some(AgentUiStatus::default());
        apply_payload(&mut reg.lock(), &empty, SystemTime::now());
        assert!(verified_runtime_status(&reg, "t1").is_none());
    }

    /// 屏幕给出的值与已核验值**相同** → 保留(同一个事实)。
    #[test]
    fn matching_screen_evidence_keeps_verified_field() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        record_verified_runtime_status(
            &reg,
            "t1",
            "kimi-code",
            None,
            AgentUiStatus {
                model: Some("K3".into()),
                ..Default::default()
            },
        );
        let mut sp = payload("status_update", "t1", "kimi-code", "");
        sp.status = Some(AgentUiStatus {
            model: Some("K3".into()),
            ..Default::default()
        });
        apply_payload(&mut reg.lock(), &sp, SystemTime::now());
        assert_eq!(
            verified_runtime_status(&reg, "t1")
                .unwrap()
                .model
                .as_deref(),
            Some("K3")
        );
    }

    /// Exited 条目拒写:实例没了,核验结果没有依据。
    #[test]
    fn record_verified_runtime_status_rejects_exited_entry() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        apply_payload(
            &mut reg.lock(),
            &payload("agent_exited", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        assert!(!record_verified_runtime_status(
            &reg,
            "t1",
            "kimi-code",
            None,
            AgentUiStatus {
                model: Some("K3".into()),
                ..Default::default()
            },
        ));
        assert!(verified_runtime_status(&reg, "t1").is_none());
    }

    /// tab 消失(watcher 对账标 Exited)同样清空已验证状态。
    #[test]
    fn missing_tab_cleanup_clears_verified_runtime_status() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        record_verified_runtime_status(
            &reg,
            "t1",
            "kimi-code",
            None,
            AgentUiStatus {
                model: Some("K3".into()),
                ..Default::default()
            },
        );
        let active = std::collections::HashSet::new();
        mark_tabs_missing_exited(&reg, &active);
        assert!(verified_runtime_status(&reg, "t1").is_none());
        let map = reg.lock();
        assert!(map["t1"].coordination_facts.actual_model.is_none());
        assert!(map["t1"].coordination_facts.actual_thinking.is_none());
        assert!(map["t1"].coordination_facts.actual_permission.is_none());
    }

    /// 实例代号变了 = 同一个 agent 换实例 → 旧的核验事实整体作废
    /// (新实例的核验值只属于新实例)。
    #[test]
    fn new_instance_generation_discards_previous_verified_status() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("111:0".to_string()),
            status_with_model("old-instance-model")
        ));
        // 同一实例再记一次 → 并入。
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("111:0".to_string()),
            AgentUiStatus {
                permission: Some("manual".into()),
                ..Default::default()
            },
        ));
        let verified = verified_runtime_status(&reg, "t1").unwrap();
        assert_eq!(verified.model.as_deref(), Some("old-instance-model"));
        // **新实例**(代号变了)→ 旧事实作废,只留这次的。
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("222:0".to_string()),
            status_with_model("new-instance-model")
        ));
        let verified = verified_runtime_status(&reg, "t1").unwrap();
        assert_eq!(verified.model.as_deref(), Some("new-instance-model"));
        assert!(
            verified.permission.is_none(),
            "旧实例的字段不得留到新实例上:{:?}",
            verified.permission
        );
    }

    #[test]
    fn observed_instance_change_clears_projection_and_rejects_late_old_results() {
        for (kind, generation) in [
            ("busy", Some("222:0")),
            ("busy", None),
            ("idle", Some("222:0")),
            ("idle", None),
        ] {
            let reg = new_agent_state_registry();
            apply_payload(
                &mut reg.lock(),
                &payload(kind, "t1", "claude-code", ""),
                SystemTime::now(),
            );
            record_verified_runtime_status(
                &reg,
                "t1",
                "claude-code",
                Some("111:0".to_string()),
                AgentUiStatus {
                    model: Some("old-model".into()),
                    thinking: Some("high".into()),
                    context_pct: Some(42),
                    ..Default::default()
                },
            );
            apply_payload(
                &mut reg.lock(),
                &TuiInteractionPayload {
                    kind: "status_update",
                    status: Some(AgentUiStatus {
                        model: Some("old-model".into()),
                        thinking: Some("high".into()),
                        context_pct: Some(42),
                        ..Default::default()
                    }),
                    ..payload("status_update", "t1", "claude-code", "")
                },
                SystemTime::now(),
            );

            assert!(
                reconcile_observed_instance(&reg, "t1", "claude-code", generation),
                "{kind} / {generation:?} 必须作废旧实例事实"
            );
            let snapshot = entry_snapshot(&reg, "t1").unwrap();
            assert!(snapshot.verified_runtime_status.is_none());
            let ui = snapshot.ui_status.unwrap_or_default();
            assert!(ui.model.is_none());
            assert!(ui.thinking.is_none());
            assert_eq!(ui.context_pct, Some(42));
            assert_eq!(snapshot.observed_instance_generation.as_deref(), generation);
            assert!(
                !record_verified_runtime_status(
                    &reg,
                    "t1",
                    "claude-code",
                    Some("111:0".to_string()),
                    status_with_model("late-old-model")
                ),
                "旧执行结果不得在新实例观察后回灌: {kind} / {generation:?}"
            );
            assert!(verified_runtime_status(&reg, "t1").is_none());
        }
    }

    /// 显式作废:同 agent 换实例时,旧实例的核验事实整体作废。
    #[test]
    fn clear_verified_runtime_status_drops_stale_instance_facts() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("111:0".to_string()),
            status_with_model("old-instance-model"),
        );
        assert!(verified_runtime_status(&reg, "t1").is_some());
        // 身份不符 → 不动(那是别的实例的条目)。
        assert!(!clear_verified_runtime_status(
            &reg,
            "t1",
            Some("kimi-code")
        ));
        assert!(verified_runtime_status(&reg, "t1").is_some());
        // 同一身份 → 作废。
        assert!(clear_verified_runtime_status(
            &reg,
            "t1",
            Some("claude-code")
        ));
        assert!(verified_runtime_status(&reg, "t1").is_none());
        // 再清一次 → 没有可清的(返回 false)。
        assert!(!clear_verified_runtime_status(
            &reg,
            "t1",
            Some("claude-code")
        ));
    }

    /// 空状态不写入(没有事实就没有覆盖)。
    #[test]
    fn record_verified_runtime_status_ignores_empty_status() {
        let reg = new_agent_state_registry();
        apply_payload(
            &mut reg.lock(),
            &payload("idle", "t1", "claude-code", ""),
            SystemTime::now(),
        );
        assert!(!record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            None,
            AgentUiStatus::default()
        ));
        assert!(verified_runtime_status(&reg, "t1").is_none());
    }

    // ---- 阶段 3：runtime 事实来源 ----

    use crate::coordination::model::{Fact, FactConfidence};

    fn fact<T>(
        value: T,
        source: &str,
        confidence: FactConfidence,
        stale_after: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Fact<T> {
        Fact {
            value,
            source: source.into(),
            observed_at: chrono::Utc::now(),
            generation: Some("42:1".into()),
            confidence,
            stale_after,
        }
    }

    fn screen_fact<T>(value: T) -> Fact<T> {
        fact(
            value,
            "screen",
            FactConfidence::Observed,
            Some(chrono::Utc::now() + chrono::Duration::seconds(15)),
        )
    }

    fn full_coordination_facts() -> InstanceFactSet {
        InstanceFactSet {
            expected_model: Some(fact(
                "declared-model".to_string(),
                "model_library",
                FactConfidence::Declared,
                None,
            )),
            actual_model: Some(screen_fact("model-a".to_string())),
            actual_thinking: Some(screen_fact("high".to_string())),
            actual_permission: Some(screen_fact("ask".to_string())),
            actual_context_pct: Some(screen_fact(42u32)),
            actual_context_detail: Some(screen_fact("42k/128k".to_string())),
        }
    }

    /// 前台身份变化 / 退出 / tab 消失都必须清 actual 事实（含 context）。
    #[test]
    fn coordination_facts_cleared_on_agent_change_exit_and_missing_tab() {
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&reg, "t1", "claude-code", Some("42:1"));
        assert!(record_coordination_facts(
            &reg,
            "t1",
            "claude-code",
            full_coordination_facts()
        ));

        // 前台换成另一个 agent = 实例替换。
        apply_payload(
            &mut reg.lock(),
            &payload("busy", "t1", "kimi-code", "x"),
            SystemTime::now(),
        );
        assert_eq!(
            entry_snapshot(&reg, "t1").unwrap().coordination_facts,
            InstanceFactSet::default(),
            "agent 变化必须清掉旧实例的 actual 事实"
        );

        // 重新写入后 agent_exited 也要清。
        assert!(record_coordination_facts(
            &reg,
            "t1",
            "kimi-code",
            full_coordination_facts()
        ));
        apply_payload(
            &mut reg.lock(),
            &payload("agent_exited", "t1", "kimi-code", ""),
            SystemTime::now(),
        );
        assert_eq!(
            entry_snapshot(&reg, "t1").unwrap().coordination_facts,
            InstanceFactSet::default()
        );

        // tab 从观察集消失（mark_tabs_missing_exited）也要清；退出条目
        // 拒写 coordination facts，所以用新条目验证。
        let missing = new_agent_state_registry();
        seed(
            &missing,
            "t2",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&missing, "t2", "claude-code", Some("42:1"));
        assert!(record_coordination_facts(
            &missing,
            "t2",
            "claude-code",
            full_coordination_facts()
        ));
        let active = std::collections::HashSet::new();
        mark_tabs_missing_exited(&missing, &active);
        let entry = entry_snapshot(&missing, "t2").unwrap();
        assert_eq!(entry.state, AgentRunState::Exited);
        assert_eq!(entry.coordination_facts, InstanceFactSet::default());
    }

    /// 部分 verified 写入只更新自己字段：其它 actual 事实的时间/值不变，
    /// 不存在 blob 级时间戳可以刷新整份状态。
    #[test]
    fn partial_verified_write_keeps_other_actual_facts_untouched() {
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&reg, "t1", "claude-code", Some("42:1"));
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("42:1".to_string()),
            status_with_model("model-a"),
        ));
        let ancient = chrono::DateTime::from_timestamp_millis(1_000_000_000_000).unwrap();
        {
            let mut map = reg.lock();
            let facts = &mut map.get_mut("t1").unwrap().coordination_facts;
            facts.actual_model.as_mut().unwrap().observed_at = ancient;
            facts.actual_permission = Some(screen_fact("ask".to_string()));
            facts.actual_context_pct = Some(screen_fact(42u32));
            facts.actual_context_detail = Some(screen_fact("42k/128k".to_string()));
        }

        // 只写 thinking 的部分核验。
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("42:1".to_string()),
            AgentUiStatus {
                thinking: Some("low".into()),
                ..Default::default()
            },
        ));
        let facts = entry_snapshot(&reg, "t1").unwrap().coordination_facts;
        assert_eq!(facts.actual_model.as_ref().unwrap().value, "model-a");
        assert_eq!(
            facts.actual_model.as_ref().unwrap().observed_at,
            ancient,
            "后到的部分核验不得刷新其它字段的观察时间"
        );
        assert_eq!(
            facts.actual_thinking.as_ref().unwrap().value,
            "low",
            "本次核验字段照常更新"
        );

        // 清理 verified 来源只清 verified 投影；直接屏幕事实与 context 不受影响。
        assert!(clear_verified_runtime_status(
            &reg,
            "t1",
            Some("claude-code")
        ));
        let facts = entry_snapshot(&reg, "t1").unwrap().coordination_facts;
        assert!(facts.actual_model.is_none(), "verified 来源 model 应被清除");
        assert_eq!(
            facts.actual_permission.as_ref().map(|f| f.value.as_str()),
            Some("ask"),
            "屏幕来源 permission 不随 verified 失效"
        );
        assert_eq!(
            facts.actual_permission.as_ref().map(|f| f.source.as_str()),
            Some("screen")
        );
        assert_eq!(
            facts.actual_context_pct.as_ref().map(|fact| fact.value),
            Some(42),
            "屏幕 context 事实不随 verified 失效"
        );
        assert_eq!(
            facts
                .actual_context_detail
                .as_ref()
                .map(|f| f.value.as_str()),
            Some("42k/128k")
        );
    }

    /// F1：clear 只删 verified_runtime 来源的 actual 行；屏幕事实保留原时间。
    #[test]
    fn clear_verified_only_clears_verified_sourced_facts() {
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&reg, "t1", "claude-code", Some("42:1"));
        let screen_at = chrono::Utc::now() - chrono::Duration::seconds(5);
        let screen_model = Fact {
            value: "screen-model".to_string(),
            source: "screen".into(),
            observed_at: screen_at,
            generation: Some("42:1".into()),
            confidence: FactConfidence::Observed,
            stale_after: Some(screen_at + chrono::Duration::seconds(15)),
        };
        let screen_permission = Fact {
            value: "ask".to_string(),
            source: "screen".into(),
            observed_at: screen_at,
            generation: Some("42:1".into()),
            confidence: FactConfidence::Observed,
            stale_after: Some(screen_at + chrono::Duration::seconds(15)),
        };
        {
            let mut map = reg.lock();
            let entry = map.get_mut("t1").unwrap();
            entry.coordination_facts.actual_model = Some(screen_model.clone());
            entry.coordination_facts.actual_permission = Some(screen_permission.clone());
            entry.coordination_facts.actual_thinking = Some(fact(
                "high".to_string(),
                "verified_runtime",
                FactConfidence::Verified,
                None,
            ));
            entry.verified_runtime_status = Some(AgentUiStatus {
                thinking: Some("high".into()),
                model: Some("verified-old".into()),
                ..Default::default()
            });
            entry.verified_runtime_generation = Some("42:1".into());
            entry.ui_status = Some(AgentUiStatus {
                model: Some("screen-model".into()),
                thinking: Some("high".into()),
                permission: Some("ask".into()),
                ..Default::default()
            });
        }

        assert!(clear_verified_runtime_status(
            &reg,
            "t1",
            Some("claude-code")
        ));
        let entry = entry_snapshot(&reg, "t1").unwrap();
        let facts = entry.coordination_facts;
        assert_eq!(
            facts.actual_model.as_ref().map(|f| f.value.as_str()),
            Some("screen-model")
        );
        assert_eq!(
            facts.actual_model.as_ref().map(|f| f.observed_at),
            Some(screen_at),
            "屏幕事实的时间不能被 clear 改写"
        );
        assert_eq!(
            facts.actual_permission.as_ref().map(|f| f.value.as_str()),
            Some("ask")
        );
        assert!(facts.actual_thinking.is_none(), "verified 来源事实应被清除");
        let ui = entry.ui_status.expect("ui_status 仍有屏幕值");
        assert_eq!(
            ui.model.as_deref(),
            Some("screen-model"),
            "ui 值与 verified 不同 → 视为更新的屏幕证据，保留"
        );
        assert!(ui.thinking.is_none(), "ui 值等于 verified → 清除旧核验投影");
        assert!(entry.verified_runtime_status.is_none());
    }

    /// F1：ui_status 里与 verified 不同的值可能是更新的屏幕证据，不得删除。
    #[test]
    fn clear_verified_keeps_differing_screen_ui_value() {
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&reg, "t1", "claude-code", Some("42:1"));
        {
            let mut map = reg.lock();
            let entry = map.get_mut("t1").unwrap();
            entry.coordination_facts.actual_model = Some(screen_fact("screen-new".to_string()));
            entry.verified_runtime_status = Some(AgentUiStatus {
                model: Some("verified-old".into()),
                thinking: Some("high".into()),
                ..Default::default()
            });
            entry.verified_runtime_generation = Some("42:1".into());
            entry.ui_status = Some(AgentUiStatus {
                model: Some("screen-new".into()),
                thinking: Some("high".into()),
                ..Default::default()
            });
        }

        assert!(clear_verified_runtime_status(
            &reg,
            "t1",
            Some("claude-code")
        ));
        let entry = entry_snapshot(&reg, "t1").unwrap();
        let ui = entry.ui_status.expect("屏幕值必须保留");
        assert_eq!(
            ui.model.as_deref(),
            Some("screen-new"),
            "ui 值不等于 verified → 不得清除"
        );
        assert!(ui.thinking.is_none());
        assert_eq!(
            entry
                .coordination_facts
                .actual_model
                .as_ref()
                .map(|f| f.value.as_str()),
            Some("screen-new"),
            "屏幕来源 actual 行保留"
        );
    }

    /// W1：值未变化的 verified 写入复用原事实时间；值变化才新建时间戳。
    #[test]
    fn record_verified_preserves_unchanged_fact_observed_at() {
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&reg, "t1", "claude-code", Some("42:1"));
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("42:1".to_string()),
            status_with_model("model-a"),
        ));
        let ancient = chrono::DateTime::from_timestamp_millis(1_000_000_000_000).unwrap();
        reg.lock()
            .get_mut("t1")
            .unwrap()
            .coordination_facts
            .actual_model
            .as_mut()
            .unwrap()
            .observed_at = ancient;

        // 同一值重复核验：复用原事实（时间不被刷新）。
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("42:1".to_string()),
            status_with_model("model-a"),
        ));
        let facts = entry_snapshot(&reg, "t1").unwrap().coordination_facts;
        assert_eq!(
            facts.actual_model.as_ref().map(|f| f.observed_at),
            Some(ancient),
            "值未变化时不得刷新 verified 事实时间"
        );
        assert_eq!(
            facts.actual_model.as_ref().map(|f| f.source.as_str()),
            Some("verified_runtime")
        );

        // 值变化：本次变化必须得到新的时间戳。
        assert!(record_verified_runtime_status(
            &reg,
            "t1",
            "claude-code",
            Some("42:1".to_string()),
            status_with_model("model-b"),
        ));
        let facts = entry_snapshot(&reg, "t1").unwrap().coordination_facts;
        assert_eq!(
            facts.actual_model.as_ref().map(|f| f.value.as_str()),
            Some("model-b")
        );
        assert_ne!(
            facts.actual_model.as_ref().map(|f| f.observed_at),
            Some(ancient),
            "值变化必须换新时间戳"
        );
    }

    /// 2026-11-25 review:同一新鲜当前帧重新解析出相同屏幕值时，刷新
    /// screen actual 事实的 observed_at / stale_after；值不同 / verified /
    /// 未解析字段 / 换代或退出一律不动。
    #[test]
    fn refresh_screen_actual_facts_only_extends_matching_fresh_screen_values() {
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&reg, "t1", "claude-code", Some("42:1"));
        let old = chrono::Utc::now() - chrono::Duration::seconds(14);
        let old_deadline = old + chrono::Duration::seconds(15);
        {
            let mut map = reg.lock();
            let facts = &mut map.get_mut("t1").unwrap().coordination_facts;
            facts.actual_model = Some(Fact {
                value: "screen-model".into(),
                source: "screen".into(),
                observed_at: old,
                generation: Some("42:1".into()),
                confidence: FactConfidence::Observed,
                stale_after: Some(old_deadline),
            });
            facts.actual_thinking = Some(Fact {
                value: "high".into(),
                source: "screen".into(),
                observed_at: old,
                generation: Some("42:1".into()),
                confidence: FactConfidence::Observed,
                stale_after: Some(old_deadline),
            });
            facts.actual_permission = Some(Fact {
                value: "ask".into(),
                source: "verified_runtime".into(),
                observed_at: old,
                generation: Some("42:1".into()),
                confidence: FactConfidence::Verified,
                stale_after: None,
            });
            facts.actual_context_pct = Some(Fact {
                value: 42u32,
                source: "screen".into(),
                observed_at: old,
                generation: Some("42:1".into()),
                confidence: FactConfidence::Observed,
                stale_after: Some(old_deadline),
            });
        }
        let now = chrono::Utc::now();
        let screen = AgentUiStatus {
            model: Some("screen-model".into()),
            thinking: Some("low".into()),
            permission: Some("ask".into()),
            context_pct: Some(42),
            ..Default::default()
        };
        assert!(refresh_screen_actual_facts(
            &reg,
            "t1",
            "claude-code",
            Some("42:1"),
            &screen,
            now,
        ));
        let facts = entry_snapshot(&reg, "t1").unwrap().coordination_facts;
        let expected_deadline = now + chrono::Duration::seconds(SCREEN_ACTUAL_FACT_TTL_SECS);
        assert_eq!(facts.actual_model.as_ref().unwrap().observed_at, now);
        assert_eq!(
            facts.actual_model.as_ref().unwrap().stale_after,
            Some(expected_deadline)
        );
        assert_eq!(
            facts.actual_thinking.as_ref().unwrap().observed_at,
            old,
            "值不同不在这里刷新（交给 StatusUpdate/finalize）"
        );
        assert_eq!(
            facts.actual_permission.as_ref().unwrap().observed_at,
            old,
            "verified 事实没有人工 TTL，不得被屏幕刷新"
        );
        assert_eq!(facts.actual_permission.as_ref().unwrap().stale_after, None);
        assert_eq!(facts.actual_context_pct.as_ref().unwrap().observed_at, now);

        // 未解析字段（None）不刷新；旧时间保持不变。
        let later = now + chrono::Duration::seconds(1);
        let without_model = AgentUiStatus::default();
        assert!(!refresh_screen_actual_facts(
            &reg,
            "t1",
            "claude-code",
            Some("42:1"),
            &without_model,
            later,
        ));

        // 代号不符 / 未知代号 / 换 agent / 退出都不刷新。
        for generation in [Some("99:1"), None] {
            assert!(!refresh_screen_actual_facts(
                &reg,
                "t1",
                "claude-code",
                generation,
                &screen,
                later,
            ));
        }
        assert!(!refresh_screen_actual_facts(
            &reg,
            "t1",
            "kimi-code",
            Some("42:1"),
            &screen,
            later,
        ));
        reg.lock().get_mut("t1").unwrap().state = AgentRunState::Exited;
        assert!(!refresh_screen_actual_facts(
            &reg,
            "t1",
            "claude-code",
            Some("42:1"),
            &screen,
            later,
        ));
    }

    #[test]
    fn set_observed_git_identity_rejects_stale_revision_and_clears_on_invalidate() {
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "claude-code",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&reg, "t1", "claude-code", Some("42:1"));
        assert!(update_observed_cwd(
            &reg,
            "t1",
            "claude-code",
            "42:1",
            1,
            Some("/work/kaya"),
        ));

        let (agent, gen, rev, cwd) = observed_cwd_snapshot(&reg, "t1").expect("observed cwd");
        assert_eq!(agent, "claude-code");
        assert_eq!(gen, "42:1");
        assert_eq!(cwd, "/work/kaya");

        // 错 revision / 错 generation 拒绝
        assert!(!set_observed_git_identity(
            &reg,
            "t1",
            "claude-code",
            "42:1",
            rev + 99,
            Some("github.com/org/kaya".into()),
            Some("main".into()),
        ));
        assert!(!set_observed_git_identity(
            &reg,
            "t1",
            "claude-code",
            "99:9",
            rev,
            Some("github.com/org/kaya".into()),
            Some("main".into()),
        ));

        // 正确 owner + revision 写入返回 true；同值重写入返回 false（幂等）
        assert!(set_observed_git_identity(
            &reg,
            "t1",
            "claude-code",
            "42:1",
            rev,
            Some("github.com/org/kaya".into()),
            Some("main".into()),
        ));
        assert!(!set_observed_git_identity(
            &reg,
            "t1",
            "claude-code",
            "42:1",
            rev,
            Some("github.com/org/kaya".into()),
            Some("main".into()),
        ));
        let snap = entry_snapshot(&reg, "t1").unwrap();
        assert_eq!(snap.repo_key.as_deref(), Some("github.com/org/kaya"));
        assert_eq!(snap.git_branch.as_deref(), Some("main"));

        // invalidate_observed_cwd（OSC 7 目录实变）同步清空 repo_key/git_branch 并推进 revision
        invalidate_observed_cwd(&reg, "t1");
        let after = entry_snapshot(&reg, "t1").unwrap();
        assert_eq!(after.cwd, None);
        assert_eq!(after.repo_key, None);
        assert_eq!(after.git_branch, None);
        assert!(!set_observed_git_identity(
            &reg,
            "t1",
            "claude-code",
            "42:1",
            rev,
            Some("github.com/org/kaya".into()),
            Some("main".into()),
        ));
    }

    #[test]
    fn agy_read_only_status_and_cwd_do_not_open_coordination_owner() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        use crate::pty::agy_status::AgyTurnStatus;

        let reg = new_agent_state_registry();
        assert!(!has_live_local_agy(&reg));

        seed(
            &reg,
            "p-collab",
            "claude-code",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        assert!(!has_live_local_agy(&reg));
        assert!(!set_agy_status(
            &reg,
            "p-collab",
            Some(AgyTurnStatus::Working),
            SystemTime::now(),
        ));

        seed(
            &reg,
            "p-agy",
            ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        assert!(has_live_local_agy(&reg));
        assert!(set_agy_status(
            &reg,
            "p-agy",
            Some(AgyTurnStatus::Working),
            SystemTime::now(),
        ));
        assert!(set_agy_status(
            &reg,
            "p-agy",
            Some(AgyTurnStatus::Waiting),
            SystemTime::now(),
        ));
        assert!(set_agy_cwd(&reg, "p-agy", Some("/work/agy".into())));

        let snap = entry_snapshot(&reg, "p-agy").unwrap();
        assert_eq!(snap.agy_status, Some(AgyTurnStatus::Waiting));
        assert_eq!(snap.state, AgentRunState::Running);
        assert_eq!(snap.cwd.as_deref(), Some("/work/agy"));
        assert_eq!(snap.observed_instance_generation, None);
        assert!(!snap.matches_cwd_owner(ANTIGRAVITY_CLI_ID, "99:1"));
        assert_eq!(snap.activity.len(), 2);

        apply_payload(
            &mut reg.lock(),
            &TuiInteractionPayload {
                kind: "agent_exited",
                tab_id: "p-agy".into(),
                agent_id: ANTIGRAVITY_CLI_ID.into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            },
            SystemTime::now(),
        );
        assert!(!has_live_local_agy(&reg));
        let exited = entry_snapshot(&reg, "p-agy").unwrap();
        assert_eq!(exited.agy_status, None);
        assert_eq!(exited.cwd, None);
        assert!(!set_agy_status(
            &reg,
            "p-agy",
            Some(AgyTurnStatus::Done),
            SystemTime::now(),
        ));
    }

    #[test]
    fn has_live_local_agent_tracks_both_collaborative_and_agy_entries() {
        let reg = new_agent_state_registry();
        assert!(!has_live_local_agent(&reg));

        seed(
            &reg,
            "p-codex",
            "codex",
            AgentRunState::Busy,
            "working".into(),
            vec![],
            None,
        );
        assert!(has_live_local_agent(&reg));

        apply_payload(
            &mut reg.lock(),
            &TuiInteractionPayload {
                kind: "agent_exited",
                tab_id: "p-codex".into(),
                agent_id: "codex".into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            },
            SystemTime::now(),
        );
        assert!(!has_live_local_agent(&reg));

        seed(
            &reg,
            "p-agy",
            crate::agents::catalog::ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        assert!(has_live_local_agent(&reg));
    }

    #[test]
    fn has_live_local_non_agy_agent_ignores_agy_and_exited_entries() {
        let reg = new_agent_state_registry();
        assert!(!has_live_local_non_agy_agent(&reg));

        seed(
            &reg,
            "p-agy",
            crate::agents::catalog::ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        assert!(!has_live_local_non_agy_agent(&reg));

        seed(
            &reg,
            "p-codex",
            "codex",
            AgentRunState::Busy,
            "working".into(),
            vec![],
            None,
        );
        assert!(has_live_local_non_agy_agent(&reg));

        apply_payload(
            &mut reg.lock(),
            &TuiInteractionPayload {
                kind: "agent_exited",
                tab_id: "p-codex".into(),
                agent_id: "codex".into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            },
            SystemTime::now(),
        );
        assert!(!has_live_local_non_agy_agent(&reg));
    }
}
