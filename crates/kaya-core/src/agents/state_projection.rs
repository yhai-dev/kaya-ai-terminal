//! 统一只读状态投影的字段事实与显式缺失语义（2026-11-23，阶段 2）。
//!
//! 只描述「某个字段此刻有哪些证据」。`Unknown` / `Conflict` 绝不借用空字符串、
//! 默认枚举、某个胜出来源或当前时间来冒充真实事实；本模块不产生执行许可、
//! 任务验收或 Claim 释放，也不回写任何 registry。
use std::collections::BTreeMap;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::agents::observation::screen::{PatternHealthSnapshot, PATTERN_CATEGORY_COUNT};
use crate::agents::observation::{
    BackgroundCompleteness, BindingCompatibility, CapabilityEvidenceWire, NativeActivity,
    NativeObservation, NativeTurnState, ObservationCapability, ObservationHealth, PendingKind,
    PendingRequest, PendingState, TurnObservation, MAX_BACKGROUND_TASKS,
};
use crate::agents::state_registry::{AgentInstanceState, AgentRunState};
use crate::coordination::model::FactConfidence;

/// 字段是否存在可用事实；`Conflict` 表示两个当前来源给出不一致事实。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldState {
    Known,
    Unknown,
    Conflict,
}

/// 证据来源闭集；本设计没有 `native_api`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionSource {
    /// OS 前台进程、PID / started_at、PTY 与 writer 注册身份。
    OsProcess,
    /// 当前 PTY 屏幕帧及样式。
    Screen,
    /// 官方 Hook / 事件插件经 helper 上报的白名单事件。
    NativeHook,
    /// 既有专门运行时核验流程产生的状态。
    VerifiedRuntime,
    /// 模型库绑定声明；不代表当前实例实际值。
    ModelLibrary,
}

/// 确定程度；`Observed` 不等于 `Verified`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionConfidence {
    /// 直接观察到屏幕或 Agent 报告。
    Observed,
    /// 由画面活动、稳定帧、输入区或进程事实推断。
    Inferred,
    /// 经过专门核验流程确认。
    Verified,
    /// 配置或模型库声明。
    Declared,
}

/// 证据健康度；只有 `Fresh` 可直接当作当前值展示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceHealth {
    Fresh,
    Stale,
    Degraded,
    Unknown,
}

/// 投影中的回合阶段词表；原生 session / turn ID 只留在 Rust 内存配对。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectedTurn {
    Submitted,
    Running,
    StopCandidate,
    EndedReported,
    InterruptedReported,
    FailedReported,
    Unknown,
}

/// 单字段事实。`value` 只在 `Known` 时存在；缺失与冲突不保留胜出值。
///
/// `health` 是独立证据维度：存在 `value` + `observed_at_ms` 不等于新鲜，
/// 消费方必须结合 `stale_after_ms` 与当前时刻判定，不得盲目信任观察时间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldFact<T> {
    pub state: FieldState,
    pub value: Option<T>,
    pub source: Option<ProjectionSource>,
    pub confidence: Option<ProjectionConfidence>,
    pub observed_at_ms: Option<u64>,
    pub stale_after_ms: Option<u64>,
    pub generation: Option<String>,
    pub health: EvidenceHealth,
}

impl<T> FieldFact<T> {
    /// 没有足够证据：不猜值，也不补来源、置信度或时间戳。
    pub fn unknown() -> Self {
        Self {
            state: FieldState::Unknown,
            value: None,
            source: None,
            confidence: None,
            observed_at_ms: None,
            stale_after_ms: None,
            generation: None,
            health: EvidenceHealth::Unknown,
        }
    }

    /// 两个当前来源不一致：不保留某个胜出的 `value`。
    pub fn conflict() -> Self {
        Self {
            state: FieldState::Conflict,
            value: None,
            source: None,
            confidence: None,
            observed_at_ms: None,
            stale_after_ms: None,
            generation: None,
            health: EvidenceHealth::Degraded,
        }
    }

    /// 由明确证据构造；来源、置信度、观察时间与健康度都必须显式给出。
    ///
    /// 健康度不由 `observed_at_ms` 推导：调用方（后续仲裁层）必须按 `stale_after_ms`
    /// 与当前时刻自行判定；本构造不做「有观察时间就等于新鲜」的假设。
    pub fn known(
        value: T,
        source: ProjectionSource,
        confidence: ProjectionConfidence,
        observed_at_ms: u64,
        stale_after_ms: Option<u64>,
        generation: Option<String>,
        health: EvidenceHealth,
    ) -> Self {
        Self {
            state: FieldState::Known,
            value: Some(value),
            source: Some(source),
            confidence: Some(confidence),
            observed_at_ms: Some(observed_at_ms),
            stale_after_ms,
            generation,
            health,
        }
    }

    /// 配置 / 模型库声明：有值但不是当前实例事实。
    ///
    /// 故意不带观察时间、健康度置 `Unknown` —— 声明描述的是「配置里写了什么」，
    /// 不是「现在屏幕上是什么」；消费方不得把它当成新鲜当前值展示。
    pub fn declared(value: T, source: ProjectionSource, generation: Option<String>) -> Self {
        Self {
            state: FieldState::Known,
            value: Some(value),
            source: Some(source),
            confidence: Some(ProjectionConfidence::Declared),
            observed_at_ms: None,
            stale_after_ms: None,
            generation,
            health: EvidenceHealth::Unknown,
        }
    }

    pub fn is_known(&self) -> bool {
        self.state == FieldState::Known && self.value.is_some()
    }
}

/// 投影的实例身份：OS / PTY / writer 权威；任何事件不得晚绑定到其他实例。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProjectionIdentity {
    pub agent_id: String,
    pub pane_id: String,
    /// 不透明实例代号，逐字比较；缺省不序列化。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// 只来自当前写域的不透明 writer 注册身份，逐字比较；缺省不序列化。
    ///
    /// 故意用字符串而不是数字：实例 / writer 身份绝不经过 JS Number 往返，
    /// 否则超出安全整数后会被静默改写。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_epoch: Option<String>,
}

/// 统一只读投影。携带身份、活动 / 回合 / 等待 / 后台、runtime 字段、
/// 兼容性与通道健康。`compatibility` 缺失表示没有该绑定的兼容证据，
/// 不伪造 `Stable`。
///
/// 本结构不产生执行许可、任务验收或 Claim 释放，也不回写任何 registry。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStateProjection {
    pub identity: AgentProjectionIdentity,
    pub activity: ActivityProjection,
    pub turn: ProjectedTurn,
    pub pending: PendingProjection,
    pub background: BackgroundProjection,
    pub runtime: RuntimeProjection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<CompatibilityProjection>,
    pub channel_health: ChannelHealth,
    /// 读屏正则的近期健康(Task 5,spec §8.3):固定类别、只含枚举 /
    /// 计数 / 尺寸 / 固定短码。**空集合 = 没有健康证据**,不得据此推断
    /// healthy;`suspected_drift` / `degraded` 只说明正则可能漂移,
    /// 绝不表示当前 CLI 版本不受支持。
    #[serde(default)]
    pub pattern_health: Vec<PatternHealthSnapshot>,
}

/// 上下文用量：`pct` 是明确屏幕字段，`detail` 是同一来源行的明细串。
///
/// 只接受屏幕显式字段；没有模型库或推断兜底 —— 读不到就保持 unknown，
/// 绝不发明 0%。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    pub pct: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// 运行时字段投影：每项独立 `FieldFact`，来源 / 置信度 / 健康度逐字段表达。
///
/// 优先级（spec §9「模型 / Permission / thinking」）：**新鲜屏幕 >
/// 已核验运行时 > 模型库声明**。前两者已经由 `finalize_ui_status` /
/// `record_verified_runtime_status` 归约成 `coordination_facts.actual_*`
/// 的单字段事实；投影只读这些事实自带的来源、观察时间与 `stale_after`，
/// 不再维护第二套时间戳，也不读 merged / hook / library 的 `ui_status`。
///
/// 事实过期时：模型字段退回只有 `Declared` 置信度的模型库声明；其它字段
/// 保留陈旧事实但显式标 `Stale`，不冒充当前值。字段缺失保持 unknown，
/// 不用默认权限 / 模型补齐。
///
/// 屏幕事实的 `stale_after` 是 `observed_at + 15s`；只要同一新鲜当前帧
/// 仍解析出**相同值**，registry 的 `refresh_screen_actual_facts` 就会把
/// `observed_at` 前移并顺延 `stale_after`（值变化走 StatusUpdate /
/// finalize）。watcher 保留值 / 未解析不刷新，因此这里不会把陈旧显示值
/// 伪装成「刚观察到」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeProjection {
    pub model: FieldFact<String>,
    pub thinking: FieldFact<String>,
    pub permission: FieldFact<String>,
    pub context: FieldFact<ContextUsage>,
}

impl RuntimeProjection {
    fn unknown() -> Self {
        Self {
            model: FieldFact::unknown(),
            thinking: FieldFact::unknown(),
            permission: FieldFact::unknown(),
            context: FieldFact::unknown(),
        }
    }
}

/// 每绑定兼容性证据的只读投影：状态、十进制字符串代号与逐能力证据行。
///
/// `compatibility_epoch` 故意是字符串：它是 u64 单调计数，绝不经过 JS
/// Number 往返。capabilities 只按原样透传已被 collector 有界归约的行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatibilityProjection {
    pub state: BindingCompatibility,
    pub compatibility_epoch: String,
    pub capabilities: BTreeMap<ObservationCapability, CapabilityEvidenceWire>,
}

/// 兼容性证据的纯输入快照；epoch 仍是 u64，投影出口才转十进制字符串。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatibilityInput {
    pub state: BindingCompatibility,
    pub compatibility_epoch: u64,
    pub capabilities: BTreeMap<ObservationCapability, CapabilityEvidenceWire>,
}

/// 通道健康：屏幕与原生 Hook 各自独立，一方失效不改写另一方。
///
/// 这是**通道**是否可用的证据，不是字段是否存在：新鲜但无信息量的画面
/// 仍是 `Fresh` 通道，只是对应字段为 unknown。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelHealth {
    pub screen: EvidenceHealth,
    pub native_hook: EvidenceHealth,
}

pub use crate::agents::observation::screen::ScreenActivity;

/// 融合后的活动词表；`WaitingPermission` / `WaitingInput` 区分等待类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectedActivity {
    Active,
    IdleCandidate,
    WaitingPermission,
    WaitingInput,
    Retrying,
    Running,
    Unknown,
    /// 两个当前来源给出不一致事实且无法按规则取一侧（例：原生 idle + 屏幕 active）。
    Conflict,
}

/// 活动投影：即使按规则取了某个 `effective_value`，来源矛盾也必须显式保留。
///
/// `health` 描述胜出来源自身的证据健康度；`conflict` 独立表达两个当前来源
/// 是否互相矛盾 —— 不允许用固定优先级把冲突伪装成健康状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityProjection {
    pub effective_value: ProjectedActivity,
    /// 显式原生活动；`None` = 没有可用的原生活动事实（缺失 / 陈旧 / 退役 / Unknown）。
    pub native_activity: Option<NativeActivity>,
    pub screen_activity: ScreenActivity,
    pub source: Option<ProjectionSource>,
    pub confidence: Option<ProjectionConfidence>,
    pub observed_at_ms: Option<u64>,
    pub health: EvidenceHealth,
    pub conflict: bool,
}

/// 等待槽：计数 + 状态 + 独立健康度。
///
/// `count` 只统计未解决的原生请求；屏幕确认的单个活动对话框在缺少原生请求 ID
/// 时计 1（不为此伪造 request ID）。`health` / `observed_at_ms` 是该槽证据自身
/// 的新鲜度：陈旧 / 降级证据不得看起来像刚观察到。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSlotProjection {
    pub count: u32,
    pub state: PendingState,
    pub health: EvidenceHealth,
    pub observed_at_ms: Option<u64>,
}

/// 权限 / 输入两类等待；`conflict` 表示 Result 与活动对话框等无法定论的矛盾。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingProjection {
    pub permission: PendingSlotProjection,
    pub input: PendingSlotProjection,
    pub conflict: bool,
}

/// 后台任务只读投影。`known_count` 有界；`completeness` 缺快照时恒为
/// `Unknown` / `Partial`，绝不用空计数冒充全部完成。`health` / `observed_at_ms`
/// 独立记录通道新鲜度，陈旧快照不得看起来像当前事实。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundProjection {
    pub known_count: u32,
    pub completeness: BackgroundCompleteness,
    pub health: EvidenceHealth,
    pub observed_at_ms: Option<u64>,
}

/// 阶段 2 的共享屏幕新鲜度上界：activity / pending / 后台归属都只看同一份
/// 屏幕证据。watcher 主循环每轮 reconcile 刷新 `last_observation_at`（**不是**
/// 帧自带的 `captured_at`）；约 15 轮（2s/轮）未刷新即过期。阶段 3 的屏幕
/// 活动 / 输入区证据仍沿用这一时间口径，帧指纹只用于变化检测。
pub const SCREEN_OBSERVATION_STALE_AFTER_MS: u64 = 30_000;

/// 纯函数仲裁输入：同一身份的一份 `AgentInstanceState` 克隆、可选原生观测、
/// 可选 writer 注册身份、可选兼容性证据与当前时刻。函数内不取任何锁、
/// 不做 IO、不回写 registry。
///
/// `pane_id` 是 `AgentStateRegistry` 的 tab / pane 键（`AgentInstanceState`
/// 自身不保存它）。`compatibility` 只按调用方已核实的绑定快照透传：缺失
/// 表示没有该绑定证据，不伪造 `Stable`。
#[derive(Debug, Clone)]
pub struct ProjectionInput {
    pub pane_id: String,
    pub instance: AgentInstanceState,
    pub native: Option<NativeObservation>,
    /// 只来自当前写域的不透明 writer 注册身份，逐字透传，绝不解析成数字。
    pub writer_epoch: Option<String>,
    pub now_ms: u64,
    pub compatibility: Option<CompatibilityInput>,
}

/// 唯一只读仲裁入口。输入先按身份配对，融合只做字段级选择与冲突标记。
pub fn project_instance(input: ProjectionInput) -> AgentStateProjection {
    let ProjectionInput {
        pane_id,
        instance,
        native,
        writer_epoch,
        now_ms,
        compatibility,
    } = input;

    let identity = AgentProjectionIdentity {
        agent_id: instance.agent_id.clone(),
        pane_id,
        // 未完成身份对账的条目没有可用代号：不能用旧值冒充当前实例。
        generation: if instance.observed_instance_checked {
            instance.observed_instance_generation.clone()
        } else {
            None
        },
        writer_epoch,
    };

    // 已退出实例没有「当前」事实：屏幕与原生都不再证明它仍在活动。
    let alive = instance.state != AgentRunState::Exited;
    let screen = screen_evidence(&instance, alive, now_ms);
    let evidence = if alive {
        native_evidence(native.as_ref())
    } else {
        NativeEvidence::absent()
    };

    let turn = project_turn(&evidence);
    // 只有新鲜当前帧才能确认等待；陈旧画面不得 ConfirmedPending 或建立新 Waiting*。
    let dialog_present = screen.current && screen.activity == ScreenActivity::Waiting;
    let pending = project_pending(&evidence, native.as_ref(), &screen, dialog_present);
    let activity =
        reconcile_activity_with_pending(project_activity(&evidence, turn, screen), &pending);
    let background = project_background(&evidence, native.as_ref());
    let runtime = project_runtime(&instance, alive, now_ms, identity.generation.as_deref());
    let channel_health = ChannelHealth {
        screen: screen.channel_health,
        native_hook: evidence.health,
    };
    let compatibility = compatibility.map(|input| CompatibilityProjection {
        state: input.state,
        compatibility_epoch: input.compatibility_epoch.to_string(),
        capabilities: input.capabilities,
    });
    // pattern health 是只读诊断:已退出实例没有当前健康事实;条目必须
    // 属于当前 agent(换代窗口里的旧条目不得挂到新身份上),上限 4 类。
    let pattern_health = if alive {
        instance
            .pattern_health
            .iter()
            .filter(|entry| entry.agent_id == instance.agent_id)
            .take(PATTERN_CATEGORY_COUNT)
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    AgentStateProjection {
        identity,
        activity,
        turn,
        pending,
        background,
        runtime,
        compatibility,
        channel_health,
        pattern_health,
    }
}

/// 原生证据的可用性视图；退役 / 未收到事件不冒充「当前未知」，而是整体缺席。
#[derive(Debug, Clone, Copy)]
struct NativeEvidence {
    /// 通道能给出任何当前事实（Observed / Degraded / Stale）。
    present: bool,
    /// 显式原生活动；只有新鲜或降级证据才可用。
    activity: Option<NativeActivity>,
    /// 当前回合阶段；只有新鲜或降级证据才可用。
    current_turn: Option<NativeTurnState>,
    /// 明确终局（过去事实）；陈旧仍保留，退役不保留。
    last_turn: TurnObservation,
    health: EvidenceHealth,
    observed_at_ms: Option<u64>,
}

impl NativeEvidence {
    fn absent() -> Self {
        Self {
            present: false,
            activity: None,
            current_turn: None,
            last_turn: TurnObservation::Unknown,
            health: EvidenceHealth::Unknown,
            observed_at_ms: None,
        }
    }
}

fn native_evidence(native: Option<&NativeObservation>) -> NativeEvidence {
    let Some(native) = native else {
        return NativeEvidence::absent();
    };
    let health = match native.observation_health {
        ObservationHealth::Observed => EvidenceHealth::Fresh,
        ObservationHealth::Degraded => EvidenceHealth::Degraded,
        ObservationHealth::Stale => EvidenceHealth::Stale,
        ObservationHealth::Unbound | ObservationHealth::AwaitingEvent => EvidenceHealth::Unknown,
    };
    let present = matches!(
        native.observation_health,
        ObservationHealth::Observed | ObservationHealth::Degraded | ObservationHealth::Stale
    );
    if !present {
        return NativeEvidence::absent();
    }
    let current = matches!(
        native.observation_health,
        ObservationHealth::Observed | ObservationHealth::Degraded
    );
    NativeEvidence {
        present,
        activity: current
            .then_some(native.activity)
            .filter(|activity| *activity != NativeActivity::Unknown),
        current_turn: if current { native.current_turn } else { None },
        last_turn: native.last_turn_observation,
        health,
        observed_at_ms: native.observed_at_ms,
    }
}

/// 回合阶段：只有 adapter 明确终局才是终局；Hook Stop 恒为候选，绝不升级为完成。
fn project_turn(evidence: &NativeEvidence) -> ProjectedTurn {
    match evidence.last_turn {
        TurnObservation::EndedReported => ProjectedTurn::EndedReported,
        TurnObservation::InterruptedReported => ProjectedTurn::InterruptedReported,
        TurnObservation::FailedReported => ProjectedTurn::FailedReported,
        TurnObservation::StopCandidate => ProjectedTurn::StopCandidate,
        // Prompt 只证明提交，不升级 running；屏幕本身不能建立回合。
        TurnObservation::Unknown => match evidence.current_turn {
            Some(NativeTurnState::Running) => ProjectedTurn::Running,
            Some(NativeTurnState::Submitted) => ProjectedTurn::Submitted,
            None => ProjectedTurn::Unknown,
        },
    }
}

/// 原生显式活动到融合词表的映射；`Idle` 只表示原生空闲候选，不是完成证明。
fn projected_activity_for(native: NativeActivity) -> ProjectedActivity {
    match native {
        NativeActivity::Running => ProjectedActivity::Running,
        NativeActivity::Retrying => ProjectedActivity::Retrying,
        NativeActivity::WaitingPermission => ProjectedActivity::WaitingPermission,
        NativeActivity::WaitingInput => ProjectedActivity::WaitingInput,
        NativeActivity::Idle => ProjectedActivity::IdleCandidate,
        NativeActivity::Unknown => ProjectedActivity::Unknown,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenRelation {
    /// 两方同向。
    Agree,
    /// 两方互斥，必须标冲突（不允许用固定优先级静默取一侧）。
    Disagree,
    /// 没有可用的当前屏幕证据（`Unknown` 或非新鲜帧），不构成矛盾。
    NoEvidence,
}

/// 屏幕与原生活动的关系表。
///
/// 不使用「静默」格：`Waiting* + IdleCandidate` 同样是来源矛盾
/// （原生说在等用户，屏幕却说空闲），必须 `conflict = true` / `Degraded`。
/// 非新鲜屏幕整体按 `NoEvidence` 处理，旧帧既不推翻原生事实也不与之冲突。
fn screen_relation(native: NativeActivity, screen: ScreenActivity) -> ScreenRelation {
    if screen == ScreenActivity::Unknown {
        return ScreenRelation::NoEvidence;
    }
    match native {
        NativeActivity::Running | NativeActivity::Retrying => match screen {
            ScreenActivity::Active => ScreenRelation::Agree,
            ScreenActivity::IdleCandidate | ScreenActivity::Waiting => ScreenRelation::Disagree,
            ScreenActivity::Unknown => ScreenRelation::NoEvidence,
        },
        NativeActivity::WaitingPermission | NativeActivity::WaitingInput => match screen {
            ScreenActivity::Waiting => ScreenRelation::Agree,
            ScreenActivity::IdleCandidate | ScreenActivity::Active => ScreenRelation::Disagree,
            ScreenActivity::Unknown => ScreenRelation::NoEvidence,
        },
        NativeActivity::Idle => match screen {
            ScreenActivity::IdleCandidate => ScreenRelation::Agree,
            ScreenActivity::Active | ScreenActivity::Waiting => ScreenRelation::Disagree,
            ScreenActivity::Unknown => ScreenRelation::NoEvidence,
        },
        NativeActivity::Unknown => ScreenRelation::NoEvidence,
    }
}

fn project_activity(
    evidence: &NativeEvidence,
    turn: ProjectedTurn,
    screen: ScreenEvidence,
) -> ActivityProjection {
    // 没有原生活动时，明确 `current_turn = Running` 仍是执行证据；但那不是一条
    // 「原生活动」事实，`native_activity` 不得替它伪造。
    let (native_activity, from_current_turn) = match evidence.activity {
        Some(activity) => (activity, false),
        None if evidence.current_turn == Some(NativeTurnState::Running) => {
            (NativeActivity::Running, true)
        }
        None => return screen_only_activity(screen),
    };
    let reported_native = if from_current_turn {
        None
    } else {
        Some(native_activity)
    };

    // 终局回合与「仍在执行」自相矛盾：不把旧活动当当前事实。
    if matches!(
        native_activity,
        NativeActivity::Running | NativeActivity::Retrying
    ) && matches!(
        turn,
        ProjectedTurn::EndedReported
            | ProjectedTurn::InterruptedReported
            | ProjectedTurn::FailedReported
    ) {
        return ActivityProjection {
            effective_value: ProjectedActivity::Unknown,
            native_activity: reported_native,
            screen_activity: screen.activity,
            source: None,
            confidence: None,
            observed_at_ms: None,
            health: EvidenceHealth::Degraded,
            conflict: true,
        };
    }

    let relation = if screen.current {
        screen_relation(native_activity, screen.activity)
    } else {
        ScreenRelation::NoEvidence
    };
    if relation == ScreenRelation::Disagree && native_activity == NativeActivity::Idle {
        // 原生 idle 与屏幕 active / 对话框：两侧都是当前事实，谁也不能静默胜出。
        return ActivityProjection {
            effective_value: ProjectedActivity::Conflict,
            native_activity: reported_native,
            screen_activity: screen.activity,
            source: None,
            confidence: None,
            observed_at_ms: None,
            health: EvidenceHealth::Degraded,
            conflict: true,
        };
    }

    let conflict = relation == ScreenRelation::Disagree;
    ActivityProjection {
        effective_value: projected_activity_for(native_activity),
        native_activity: reported_native,
        screen_activity: screen.activity,
        source: Some(ProjectionSource::NativeHook),
        confidence: Some(ProjectionConfidence::Observed),
        observed_at_ms: evidence.observed_at_ms,
        health: if conflict {
            EvidenceHealth::Degraded
        } else {
            evidence.health
        },
        conflict,
    }
}

/// 只有屏幕事实时：陈旧 / 从未观察的画面不能建立新的 `Waiting*`。
fn screen_only_activity(screen: ScreenEvidence) -> ActivityProjection {
    let suppressed = screen.activity == ScreenActivity::Waiting && !screen.current;
    if screen.activity == ScreenActivity::Unknown
        || screen.health == EvidenceHealth::Unknown
        || suppressed
    {
        return ActivityProjection {
            effective_value: ProjectedActivity::Unknown,
            native_activity: None,
            screen_activity: screen.activity,
            source: None,
            confidence: None,
            observed_at_ms: None,
            health: screen.health,
            conflict: false,
        };
    }
    let effective_value = match screen.activity {
        ScreenActivity::Active => ProjectedActivity::Active,
        ScreenActivity::IdleCandidate => ProjectedActivity::IdleCandidate,
        // 没有原生 question / permission 时，新鲜屏幕对话框只能建立「输入等待」。
        ScreenActivity::Waiting => ProjectedActivity::WaitingInput,
        ScreenActivity::Unknown => ProjectedActivity::Unknown,
    };
    ActivityProjection {
        effective_value,
        native_activity: None,
        screen_activity: screen.activity,
        source: Some(ProjectionSource::Screen),
        confidence: Some(ProjectionConfidence::Inferred),
        observed_at_ms: screen.observed_at_ms,
        health: screen.health,
        conflict: false,
    }
}

/// 活动与等待必须自洽：原生等待已解决 / 未知时不得继续显示有效等待；
/// 生效值仍是 IdleCandidate 却有未解决等待时，不能呈现为完全健康。
fn reconcile_activity_with_pending(
    mut activity: ActivityProjection,
    pending: &PendingProjection,
) -> ActivityProjection {
    let waiting_slot = match activity.effective_value {
        ProjectedActivity::WaitingPermission => Some(pending.permission),
        ProjectedActivity::WaitingInput => Some(pending.input),
        _ => None,
    };
    if let Some(slot) = waiting_slot {
        // `Resolved` 始终撤销有效等待。`Unknown` 只在两种真矛盾下撤销：
        // 原生自己声称在等（native_activity 存在），或 Result 与同一对话框并存
        // （pending.conflict）。一个无关的空槽（权限已确认、输入槽无请求）不是矛盾。
        let removes = match slot.state {
            PendingState::Resolved => true,
            PendingState::Unknown => activity.native_activity.is_some() || pending.conflict,
            _ => false,
        };
        if removes {
            activity.effective_value = ProjectedActivity::Unknown;
            activity.source = None;
            activity.confidence = None;
            activity.observed_at_ms = None;
            activity.health = EvidenceHealth::Degraded;
            activity.conflict = true;
            return activity;
        }
    }
    let unresolved = [pending.permission, pending.input].iter().any(|slot| {
        slot.count > 0
            && matches!(
                slot.state,
                PendingState::ReportedPending | PendingState::ConfirmedPending
            )
    });
    if activity.effective_value == ProjectedActivity::IdleCandidate && unresolved {
        activity.conflict = true;
        activity.health = EvidenceHealth::Degraded;
    }
    activity
}

fn project_pending(
    evidence: &NativeEvidence,
    native: Option<&NativeObservation>,
    screen: &ScreenEvidence,
    dialog_present: bool,
) -> PendingProjection {
    let requests: &[PendingRequest] = if evidence.present {
        native
            .map(|view| view.pending_requests.as_slice())
            .unwrap_or(&[])
    } else {
        &[]
    };
    let permission_requests: Vec<&PendingRequest> = requests
        .iter()
        .filter(|request| request.kind == PendingKind::Permission)
        .collect();
    let input_requests: Vec<&PendingRequest> = requests
        .iter()
        .filter(|request| request.kind == PendingKind::Input)
        .collect();

    // 一个活动对话框只能归一处：原生 question 优先（spec §9「用户输入等待」），
    // 其次原生权限请求，最后才是纯屏幕问题面板。
    let dialog_for_input =
        dialog_present && (!input_requests.is_empty() || permission_requests.is_empty());
    let dialog_for_permission = dialog_present && !dialog_for_input;

    let empty_slot = PendingSlotProjection {
        count: 0,
        state: PendingState::Unknown,
        health: EvidenceHealth::Unknown,
        observed_at_ms: None,
    };
    let (permission, permission_conflict) = if permission_requests.is_empty() {
        (empty_slot, false)
    } else {
        arbitrate_slot(
            &permission_requests,
            dialog_for_permission,
            evidence,
            screen,
        )
    };
    let (input, input_conflict) = if input_requests.is_empty() {
        if dialog_for_input {
            // 屏幕确认的单个活动对话框：计 1，但不伪造原生 request ID。
            (
                PendingSlotProjection {
                    count: 1,
                    state: PendingState::ConfirmedPending,
                    health: screen.health,
                    observed_at_ms: screen.observed_at_ms,
                },
                false,
            )
        } else {
            (empty_slot, false)
        }
    } else {
        arbitrate_slot(&input_requests, dialog_for_input, evidence, screen)
    };

    PendingProjection {
        permission,
        input,
        conflict: permission_conflict || input_conflict,
    }
}

/// 单槽仲裁：registry 里的 `ConfirmedPending` 只是「原生上报过」，必须有当前
/// 活动屏幕对话框才能升格；`Resolved` 与活动对话框并存时无法定论。
///
/// 槽的健康度 / 观察时间按槽的归属取：**屏幕确认的槽用确认画面的健康度与
/// 时间**（`ConfirmedPending` 那条路径），其余（上报、未知、已解决）沿用原生
/// 证据自己的健康度与时间 —— 陈旧槽不得看起来像新鲜。
fn arbitrate_slot(
    requests: &[&PendingRequest],
    dialog_confirms: bool,
    evidence: &NativeEvidence,
    screen: &ScreenEvidence,
) -> (PendingSlotProjection, bool) {
    let slot = |count: u32, state: PendingState, health: EvidenceHealth| PendingSlotProjection {
        count,
        state,
        health,
        observed_at_ms: evidence.observed_at_ms,
    };
    // 屏幕确认时，确认证据来自屏幕：槽携带确认画面的健康度与时间；
    // 未确认时保留原生证据自己的时间与健康度。
    let confirmed = |count: u32| PendingSlotProjection {
        count,
        state: PendingState::ConfirmedPending,
        health: screen.health,
        observed_at_ms: screen.observed_at_ms,
    };
    let mut reported = 0u32;
    let mut unknown = 0u32;
    let mut resolved = 0u32;
    for request in requests {
        match request.state {
            // 原生直接给的 ConfirmedPending（OpenCode 旧 registry 值）同样只算上报。
            PendingState::ReportedPending | PendingState::ConfirmedPending => reported += 1,
            PendingState::Unknown => unknown += 1,
            PendingState::Resolved => resolved += 1,
        }
    }
    if reported > 0 {
        if dialog_confirms {
            (confirmed(reported), false)
        } else {
            (
                slot(reported, PendingState::ReportedPending, evidence.health),
                false,
            )
        }
    } else if unknown > 0 {
        // 陈旧 / 降级 / 非法 ID 的请求：不升格为上报，也不猜已解决。
        (slot(unknown, PendingState::Unknown, evidence.health), false)
    } else if resolved > 0 {
        if dialog_confirms {
            // Result 与同请求的活动对话框并存：不猜批准 / 拒绝。
            (slot(0, PendingState::Unknown, evidence.health), true)
        } else {
            (slot(0, PendingState::Resolved, evidence.health), false)
        }
    } else {
        (
            PendingSlotProjection {
                count: 0,
                state: PendingState::Unknown,
                health: EvidenceHealth::Unknown,
                observed_at_ms: None,
            },
            false,
        )
    }
}

fn project_background(
    evidence: &NativeEvidence,
    native: Option<&NativeObservation>,
) -> BackgroundProjection {
    match (evidence.present, native) {
        (true, Some(view)) => BackgroundProjection {
            known_count: view.background_tasks.len().min(MAX_BACKGROUND_TASKS) as u32,
            // 原样沿用通道自报的完整性；缺快照时 registry 只会给 Unknown / Partial，
            // 这里不发明 `Snapshot`，空计数也不代表全部完成。
            completeness: view.background_completeness,
            health: evidence.health,
            observed_at_ms: evidence.observed_at_ms,
        },
        _ => BackgroundProjection {
            known_count: 0,
            completeness: BackgroundCompleteness::Unknown,
            health: EvidenceHealth::Unknown,
            observed_at_ms: None,
        },
    }
}

/// 阶段 2 的屏幕证据：活动、健康度与「是否是当前帧」共用同一份判定。
#[derive(Debug, Clone, Copy)]
struct ScreenEvidence {
    activity: ScreenActivity,
    health: EvidenceHealth,
    observed_at_ms: Option<u64>,
    /// 只有新鲜当前帧可以做对话框证据、参与来源关系或建立新的 `Waiting*`。
    current: bool,
    /// 屏幕**通道**健康度：只看帧新鲜度，与字段是否有信息量无关。
    channel_health: EvidenceHealth,
}

fn screen_evidence(instance: &AgentInstanceState, alive: bool, now_ms: u64) -> ScreenEvidence {
    if !alive {
        return ScreenEvidence {
            activity: ScreenActivity::Unknown,
            health: EvidenceHealth::Unknown,
            observed_at_ms: None,
            current: false,
            channel_health: EvidenceHealth::Unknown,
        };
    }
    // Task 4(2026-11-23 spec):只有注册表里的结构化 `ScreenObservation`
    // 是屏幕字段证据 —— 没有观察就是 Unknown,**不再从 AgentRunState
    // 粗映射反推**(Idle ⇒ IdleCandidate / Busy ⇒ Active 的猜测已移除;
    // 静态 busy veto 无真实画面变化同样不是 Active)。通道健康度仍按
    // 帧新鲜度给(帧在流),但活动 / 字段健康度没有任何证据。
    let Some(observation) = instance.screen_observation.as_ref() else {
        return match system_time_ms(instance.last_observation_at).filter(|at| *at > 0) {
            Some(observed_at)
                if now_ms.saturating_sub(observed_at) <= SCREEN_OBSERVATION_STALE_AFTER_MS =>
            {
                ScreenEvidence {
                    activity: ScreenActivity::Unknown,
                    health: EvidenceHealth::Unknown,
                    observed_at_ms: Some(observed_at),
                    current: false,
                    channel_health: EvidenceHealth::Fresh,
                }
            }
            Some(observed_at) => ScreenEvidence {
                activity: ScreenActivity::Unknown,
                health: EvidenceHealth::Stale,
                observed_at_ms: Some(observed_at),
                current: false,
                channel_health: EvidenceHealth::Stale,
            },
            None => ScreenEvidence {
                activity: ScreenActivity::Unknown,
                health: EvidenceHealth::Unknown,
                observed_at_ms: None,
                current: false,
                channel_health: EvidenceHealth::Unknown,
            },
        };
    };
    let activity = observation.activity;
    // `UNIX_EPOCH` 表示「从未观察到」，不是「0 毫秒前观察过」。
    let Some(observed_at) = system_time_ms(instance.last_observation_at).filter(|at| *at > 0)
    else {
        return ScreenEvidence {
            activity,
            health: EvidenceHealth::Unknown,
            observed_at_ms: None,
            current: false,
            channel_health: EvidenceHealth::Unknown,
        };
    };
    if now_ms.saturating_sub(observed_at) > SCREEN_OBSERVATION_STALE_AFTER_MS {
        ScreenEvidence {
            activity,
            health: EvidenceHealth::Stale,
            observed_at_ms: Some(observed_at),
            current: false,
            channel_health: EvidenceHealth::Stale,
        }
    } else {
        // 新鲜但无信息量的画面（如观察 activity = Unknown）不是屏幕活动事实：
        // 时间是新的，健康度仍是 Unknown；陈旧 / 降级仍保留各自含义。
        // 通道健康度只看帧新鲜度，所以这里仍是 Fresh。
        let health = if activity == ScreenActivity::Unknown {
            EvidenceHealth::Unknown
        } else {
            EvidenceHealth::Fresh
        };
        ScreenEvidence {
            activity,
            health,
            observed_at_ms: Some(observed_at),
            current: true,
            channel_health: EvidenceHealth::Fresh,
        }
    }
}

/// 一条 actual 事实的只读视图：来源闭集、观察时间、健康度与代号。
///
/// 只有 `screen` / `verified_runtime` 两个来源可以作为「当前 actual 事实」；
/// merged / hook / model_library 等其它来源一律不参与，避免兜底补出来的值
/// 冒充直接屏幕观察。健康度只由事实自带的 `stale_after` 推导：
/// verified 没有过期时刻，只在同代号活实例内保持健康，不存在人工 TTL；
/// 它也不是永久有效 —— 退出 / 换代 / 身份读取失败都会由 registry 清空
/// actual 事实，投影随之返回 unknown。
#[derive(Debug, Clone)]
struct ActualFactView<T> {
    value: T,
    source: ProjectionSource,
    confidence: ProjectionConfidence,
    observed_at_ms: u64,
    stale_after_ms: Option<u64>,
    health: EvidenceHealth,
    generation: Option<String>,
}

fn actual_fact_view<T: Clone>(
    fact: Option<&crate::coordination::model::Fact<T>>,
    identity_checked: bool,
    identity_generation: Option<&str>,
    now_ms: u64,
) -> Option<ActualFactView<T>> {
    let fact = fact?;
    let (source, confidence) = match (fact.source.as_str(), fact.confidence) {
        ("screen", FactConfidence::Observed) => {
            (ProjectionSource::Screen, ProjectionConfidence::Observed)
        }
        ("verified_runtime", FactConfidence::Verified) => (
            ProjectionSource::VerifiedRuntime,
            ProjectionConfidence::Verified,
        ),
        // 其它来源（hook / library / merged）不是 actual 事实。
        _ => return None,
    };
    match fact.generation.as_deref() {
        Some(generation) => {
            // 带代号的事实必须与已对账的当前实例逐字一致。
            if !identity_checked || identity_generation != Some(generation) {
                return None;
            }
        }
        None => {
            // verified 事实必须能归属到具体实例；无代号的 verified 不可用。
            if source == ProjectionSource::VerifiedRuntime {
                return None;
            }
        }
    }
    let observed_at_ms = fact.observed_at.timestamp_millis().max(0) as u64;
    let deadline_ms = fact
        .stale_after
        .map(|deadline| deadline.timestamp_millis().max(0) as u64);
    let health = match deadline_ms {
        Some(deadline) => {
            if now_ms >= deadline {
                EvidenceHealth::Stale
            } else {
                EvidenceHealth::Fresh
            }
        }
        // verified 没有过期时刻：同代号活实例内保持健康。
        None if source == ProjectionSource::VerifiedRuntime => EvidenceHealth::Fresh,
        // 屏幕事实没有过期时刻 = 无法证明新鲜，不冒充当前值。
        None => EvidenceHealth::Unknown,
    };
    Some(ActualFactView {
        value: fact.value.clone(),
        source,
        confidence,
        observed_at_ms,
        stale_after_ms: deadline_ms.map(|deadline| deadline.saturating_sub(observed_at_ms)),
        health,
        generation: fact.generation.clone(),
    })
}

fn fact_field<T>(view: ActualFactView<T>) -> FieldFact<T> {
    FieldFact::known(
        view.value,
        view.source,
        view.confidence,
        view.observed_at_ms,
        view.stale_after_ms,
        view.generation,
        view.health,
    )
}

/// runtime 字段仲裁（spec §9）：actual_* 的单字段胜者（finalize 已按
/// 新鲜屏幕 > 已核验运行时 写入）> 模型库声明。
///
/// 非新鲜的 actual 事实不再冒充当前值：模型字段退回 `Declared` 声明；
/// 没有声明可退时保留陈旧事实并显式标 `Stale`。声明永远只有 `Declared`
/// 置信度，保留它自己的代号，不覆盖任何新鲜 actual。
fn project_runtime(
    instance: &AgentInstanceState,
    alive: bool,
    now_ms: u64,
    generation: Option<&str>,
) -> RuntimeProjection {
    if !alive {
        return RuntimeProjection::unknown();
    }
    let checked = instance.observed_instance_checked;
    let declared = declared_model(instance);
    let view = |fact: Option<&crate::coordination::model::Fact<String>>| {
        actual_fact_view(fact, checked, generation, now_ms)
    };

    let model = match view(instance.coordination_facts.actual_model.as_ref()) {
        Some(view) if view.health == EvidenceHealth::Fresh => fact_field(view),
        Some(view) => declared.clone().unwrap_or_else(|| fact_field(view)),
        None => declared.clone().unwrap_or_else(FieldFact::unknown),
    };
    let thinking = view(instance.coordination_facts.actual_thinking.as_ref())
        .map(fact_field)
        .unwrap_or_else(FieldFact::unknown);
    let permission = view(instance.coordination_facts.actual_permission.as_ref())
        .map(fact_field)
        .unwrap_or_else(FieldFact::unknown);
    let context = project_context(instance, checked, generation, now_ms);

    RuntimeProjection {
        model,
        thinking,
        permission,
        context,
    }
}

/// context 只接受**直接屏幕解析**写下的 `actual_context_pct/detail`。
///
/// 组合出口取各分量最早的观察时间与最早过期时刻；缺 pct 即 unknown，
/// 不用 merged / hook 的 context 兜底，也不发明 0%。
fn project_context(
    instance: &AgentInstanceState,
    identity_checked: bool,
    identity_generation: Option<&str>,
    now_ms: u64,
) -> FieldFact<ContextUsage> {
    let pct = actual_fact_view(
        instance.coordination_facts.actual_context_pct.as_ref(),
        identity_checked,
        identity_generation,
        now_ms,
    )
    .filter(|view| view.source == ProjectionSource::Screen);
    let Some(pct) = pct else {
        return FieldFact::unknown();
    };
    let detail = actual_fact_view(
        instance.coordination_facts.actual_context_detail.as_ref(),
        identity_checked,
        identity_generation,
        now_ms,
    )
    .filter(|view| view.source == ProjectionSource::Screen);

    let mut observed_at_ms = pct.observed_at_ms;
    let mut deadline_ms = pct
        .stale_after_ms
        .map(|ttl| pct.observed_at_ms.saturating_add(ttl));
    let mut health = pct.health;
    if let Some(detail) = detail.as_ref() {
        observed_at_ms = observed_at_ms.min(detail.observed_at_ms);
        if let Some(ttl) = detail.stale_after_ms {
            let deadline = detail.observed_at_ms.saturating_add(ttl);
            deadline_ms = Some(deadline_ms.map_or(deadline, |current| current.min(deadline)));
        }
        health = combine_health(health, detail.health);
    }
    // stale_after 表达「最早观察 → 最早过期」的剩余窗口。
    let stale_after_ms = deadline_ms.map(|deadline| deadline.saturating_sub(observed_at_ms));
    FieldFact::known(
        ContextUsage {
            pct: pct.value,
            detail: detail.map(|detail| detail.value),
        },
        ProjectionSource::Screen,
        ProjectionConfidence::Observed,
        observed_at_ms,
        stale_after_ms,
        pct.generation,
        health,
    )
}

fn combine_health(left: EvidenceHealth, right: EvidenceHealth) -> EvidenceHealth {
    use EvidenceHealth::{Fresh, Stale, Unknown};
    match (left, right) {
        (Stale, _) | (_, Stale) => Stale,
        (Unknown, _) | (_, Unknown) => Unknown,
        _ => Fresh,
    }
}

/// 模型库声明：只在没有可用 actual 时暴露，且永远保持 `Declared`。
///
/// 保留声明事实自己的代号（写入时快照），不复制当前实例代号。
fn declared_model(instance: &AgentInstanceState) -> Option<FieldFact<String>> {
    let fact = instance
        .coordination_facts
        .expected_model
        .as_ref()
        .filter(|fact| fact.confidence == FactConfidence::Declared)?;
    Some(FieldFact::declared(
        fact.value.clone(),
        ProjectionSource::ModelLibrary,
        fact.generation.clone(),
    ))
}

fn system_time_ms(value: SystemTime) -> Option<u64> {
    value
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_millis().min(u64::MAX as u128) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::observation::{
        capabilities, BackgroundCompleteness, NativeActivity, NativeObservation, NativeTurnState,
        ObservationConfidence, ObservationHealth, ObservationSource, PendingKind, PendingRequest,
        PendingState, TurnObservation, OBSERVATION_SCHEMA_VERSION,
    };
    use crate::agents::state_registry::{
        entry_snapshot, new_agent_state_registry, seed, AgentInstanceState, AgentRunState,
    };
    use std::time::{Duration, SystemTime};

    #[test]
    fn unknown_fact_never_fakes_value_source_confidence_or_time() {
        let fact: FieldFact<String> = FieldFact::unknown();
        assert_eq!(fact.state, FieldState::Unknown);
        assert_eq!(fact.value, None);
        assert_eq!(fact.source, None);
        assert_eq!(fact.confidence, None);
        assert_eq!(fact.observed_at_ms, None);
        assert_eq!(fact.stale_after_ms, None);
        assert_eq!(fact.generation, None);
        assert_eq!(fact.health, EvidenceHealth::Unknown);
        assert!(!fact.is_known());
    }

    #[test]
    fn conflict_fact_keeps_no_winning_value() {
        let fact: FieldFact<u8> = FieldFact::conflict();
        assert_eq!(fact.state, FieldState::Conflict);
        assert_eq!(fact.value, None);
        assert_eq!(fact.source, None);
        assert_eq!(fact.confidence, None);
        assert_eq!(fact.observed_at_ms, None);
        assert_eq!(fact.health, EvidenceHealth::Degraded);
        assert!(!fact.is_known());
        // 冲突不作为高置信事实出口。
        let wire = serde_json::to_value(&fact).unwrap();
        assert_eq!(wire["state"], "conflict");
        assert!(wire["value"].is_null());
        assert!(wire["source"].is_null());
        assert!(wire["observed_at_ms"].is_null());
    }

    #[test]
    fn known_fact_carries_explicit_provenance() {
        let fact = FieldFact::known(
            "gpt-5".to_owned(),
            ProjectionSource::Screen,
            ProjectionConfidence::Observed,
            1_700_000_000_000,
            Some(30_000),
            Some("42:100".to_owned()),
            EvidenceHealth::Fresh,
        );
        assert_eq!(fact.state, FieldState::Known);
        assert!(fact.is_known());
        assert_eq!(fact.value.as_deref(), Some("gpt-5"));
        assert_eq!(fact.source, Some(ProjectionSource::Screen));
        assert_eq!(fact.confidence, Some(ProjectionConfidence::Observed));
        assert_eq!(fact.observed_at_ms, Some(1_700_000_000_000));
        assert_eq!(fact.stale_after_ms, Some(30_000));
        assert_eq!(fact.health, EvidenceHealth::Fresh);
        let wire = serde_json::to_value(&fact).unwrap();
        assert_eq!(wire["source"], "screen");
        assert_eq!(wire["confidence"], "observed");
    }

    /// 健康度必须能表达陈旧 / 降级；`known` 不得把观察时间当成新鲜证明。
    #[test]
    fn known_fact_accepts_non_fresh_health() {
        let stale = FieldFact::known(
            "gpt-5".to_owned(),
            ProjectionSource::Screen,
            ProjectionConfidence::Observed,
            1_700_000_000_000,
            Some(1_000),
            None,
            EvidenceHealth::Stale,
        );
        assert_eq!(stale.state, FieldState::Known);
        assert_eq!(stale.health, EvidenceHealth::Stale);
        let degraded = FieldFact::known(
            7u8,
            ProjectionSource::VerifiedRuntime,
            ProjectionConfidence::Verified,
            1_700_000_100_000,
            None,
            Some("42:100".to_owned()),
            EvidenceHealth::Degraded,
        );
        assert_eq!(degraded.health, EvidenceHealth::Degraded);
        assert_eq!(degraded.value, Some(7));
        assert_eq!(
            degraded.source,
            Some(ProjectionSource::VerifiedRuntime),
            "非新鲜健康度仍保留显式来源，不伪造"
        );
    }

    /// writer 身份是不透明字符串：绝不经过 JS Number 往返。
    #[test]
    fn identity_keeps_writer_registration_as_opaque_string() {
        let identity = AgentProjectionIdentity {
            agent_id: "codex".into(),
            pane_id: "pane-1".into(),
            generation: Some("42:100".into()),
            writer_epoch: Some("writer-registration-7f3c9a".into()),
        };
        let wire = serde_json::to_value(&identity).unwrap();
        assert_eq!(wire["writer_epoch"], "writer-registration-7f3c9a");
        assert_eq!(wire["generation"], "42:100");
        let decoded: AgentProjectionIdentity = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, identity);
    }

    #[test]
    fn identity_omits_absent_generation_and_writer_epoch() {
        let identity = AgentProjectionIdentity {
            agent_id: "codex".into(),
            pane_id: "pane-1".into(),
            generation: None,
            writer_epoch: None,
        };
        let wire = serde_json::to_value(&identity).unwrap();
        assert!(wire.get("generation").is_none());
        assert!(wire.get("writer_epoch").is_none());
    }

    // ---- 阶段 2 仲裁矩阵（活动 / 回合 / 权限 / 后台） ----

    const NOW_MS: u64 = 1_700_000_000_000;

    fn at_ms(value: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(value)
    }

    /// 屏幕侧事实：用真实 seed 建条目，只覆盖 `last_observation_at` 让新鲜度可判定。
    /// Task 3 起附带与 run state 一致的结构化 `ScreenObservation`(阶段 3
    /// 观察优先);缺观察的语义由专测覆盖(Task 4 起缺观察 = Unknown,
    /// 不再有 run-state 粗映射,映射只存在于本测试夹具)。
    fn screen_instance(agent: &str, state: AgentRunState) -> AgentInstanceState {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-1",
            agent,
            state,
            String::new(),
            Vec::new(),
            None,
        );
        let mut entry = entry_snapshot(&registry, "pane-1").expect("seeded entry");
        entry.last_observation_at = at_ms(NOW_MS.saturating_sub(1_000));
        entry.screen_observation = Some(structured_observation(match state {
            AgentRunState::Busy => ScreenActivity::Active,
            AgentRunState::Idle => ScreenActivity::IdleCandidate,
            AgentRunState::Waiting => ScreenActivity::Waiting,
            AgentRunState::Running | AgentRunState::Exited => ScreenActivity::Unknown,
        }));
        entry
    }

    /// 陈旧屏幕帧：超过共享新鲜度上界仍未刷新。
    fn stale_instance(agent: &str, state: AgentRunState) -> AgentInstanceState {
        let mut entry = screen_instance(agent, state);
        entry.last_observation_at =
            at_ms(NOW_MS.saturating_sub(SCREEN_OBSERVATION_STALE_AFTER_MS * 4));
        entry
    }

    /// 从未观察到的条目：`last_observation_at == UNIX_EPOCH`。
    fn unobserved_instance(agent: &str, state: AgentRunState) -> AgentInstanceState {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-1",
            agent,
            state,
            String::new(),
            Vec::new(),
            None,
        );
        entry_snapshot(&registry, "pane-1").expect("seeded entry")
    }

    /// 结构化屏幕观察夹具(Task 3):帧身份只留结构元数据,无 raw 正文。
    fn structured_observation(
        activity: ScreenActivity,
    ) -> crate::agents::observation::screen::ScreenObservation {
        crate::agents::observation::screen::ScreenObservation {
            activity,
            input_state: if activity == ScreenActivity::IdleCandidate {
                crate::agents::observation::screen::InputState::Empty
            } else {
                crate::agents::observation::screen::InputState::Unknown
            },
            captured_at: std::time::Instant::now(),
            frame_fingerprint: format!("fixture-{activity:?}"),
            resize_generation: 0,
        }
    }

    fn input(instance: AgentInstanceState, native: Option<NativeObservation>) -> ProjectionInput {
        ProjectionInput {
            pane_id: "pane-1".to_owned(),
            instance,
            native,
            writer_epoch: None,
            now_ms: NOW_MS,
            compatibility: None,
        }
    }

    fn native_view(agent: &str) -> NativeObservation {
        NativeObservation {
            schema_version: OBSERVATION_SCHEMA_VERSION,
            activity: NativeActivity::Unknown,
            last_turn_observation: TurnObservation::Unknown,
            current_turn: None,
            native_turn_id: None,
            pending_requests: Vec::new(),
            background_tasks: Vec::new(),
            background_completeness: BackgroundCompleteness::Unknown,
            observation_health: ObservationHealth::Observed,
            capabilities: capabilities(agent).expect("adapter capabilities"),
            capability_evidence: Default::default(),
            observed_at_ms: Some(NOW_MS.saturating_sub(500)),
            source: ObservationSource::NativeHook,
            confidence: ObservationConfidence::Observed,
            tool_failure_count: 0,
        }
    }

    fn request(kind: PendingKind, id: &str, state: PendingState) -> PendingRequest {
        PendingRequest {
            kind,
            native_request_id: Some(id.to_owned()),
            state,
        }
    }

    fn permission(id: &str, state: PendingState) -> PendingRequest {
        request(PendingKind::Permission, id, state)
    }

    fn question(id: &str, state: PendingState) -> PendingRequest {
        request(PendingKind::Input, id, state)
    }

    #[test]
    fn submitted_only_prompt_is_not_running() {
        let mut native = native_view("codex");
        native.current_turn = Some(NativeTurnState::Submitted);

        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Idle),
            Some(native),
        ));

        assert_eq!(projection.turn, ProjectedTurn::Submitted);
        assert_ne!(
            projection.activity.effective_value,
            ProjectedActivity::Running
        );
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::IdleCandidate
        );
        assert_eq!(projection.activity.source, Some(ProjectionSource::Screen));
        assert_eq!(
            projection.activity.confidence,
            Some(ProjectionConfidence::Inferred)
        );
        assert!(!projection.activity.conflict);
        assert_eq!(projection.activity.health, EvidenceHealth::Fresh);
    }

    #[test]
    fn native_running_with_idle_screen_keeps_running_and_flags_conflict() {
        let mut native = native_view("codex");
        native.activity = NativeActivity::Running;
        native.current_turn = Some(NativeTurnState::Running);

        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Idle),
            Some(native),
        ));

        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Running
        );
        assert!(
            projection.activity.conflict,
            "原生 running 与屏幕 idle 必须显式冲突"
        );
        assert_eq!(projection.activity.health, EvidenceHealth::Degraded);
        assert_eq!(
            projection.activity.source,
            Some(ProjectionSource::NativeHook)
        );
        assert_eq!(
            projection.activity.confidence,
            Some(ProjectionConfidence::Observed)
        );
        assert_eq!(
            projection.activity.native_activity,
            Some(NativeActivity::Running)
        );
        assert_eq!(
            projection.activity.screen_activity,
            ScreenActivity::IdleCandidate
        );
        assert_eq!(projection.activity.observed_at_ms, Some(NOW_MS - 500));
        assert_eq!(projection.turn, ProjectedTurn::Running);
    }

    // ── Task 3(2026-11-23 spec):screen_observation 优先,缺失降级 ──────────

    /// 结构化观察在场时以其为准:IdleCandidate(Empty 输入)是新鲜屏幕
    /// 事实,与原生 Running 明确冲突 —— 观察词表取代阶段 2 粗映射。
    #[test]
    fn structured_observation_idle_candidate_conflicts_with_native_running() {
        let mut native = native_view("codex");
        native.activity = NativeActivity::Running;
        native.current_turn = Some(NativeTurnState::Running);

        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Idle),
            Some(native),
        ));

        assert_eq!(
            projection.activity.screen_activity,
            ScreenActivity::IdleCandidate
        );
        assert_eq!(projection.activity.health, EvidenceHealth::Degraded);
        assert!(projection.activity.conflict);
    }

    /// 观察在但 activity = Unknown:不得回退成「AgentRunState::Idle ⇒ 新鲜
    /// IdleCandidate」—— Unknown 就是 Unknown(新鲜通道、无信息量),
    /// 不冒充空闲候选。
    #[test]
    fn unknown_screen_observation_never_becomes_fresh_idle_candidate() {
        let mut instance = screen_instance("codex", AgentRunState::Idle);
        instance.screen_observation = Some(crate::agents::observation::screen::ScreenObservation {
            activity: ScreenActivity::Unknown,
            input_state: crate::agents::observation::screen::InputState::Unknown,
            captured_at: std::time::Instant::now(),
            frame_fingerprint: "fixture".into(),
            resize_generation: 0,
        });

        let projection = project_instance(input(instance, None));

        assert_eq!(projection.activity.screen_activity, ScreenActivity::Unknown);
        assert_ne!(
            projection.activity.effective_value,
            ProjectedActivity::IdleCandidate
        );
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Unknown
        );
        assert_eq!(projection.activity.health, EvidenceHealth::Unknown);
        assert_eq!(projection.activity.source, None);
        assert!(!projection.activity.conflict);
    }

    /// 没有 screen_observation(Task 4,2026-11-23 spec):**没有任何屏幕
    /// 字段证据** —— AgentRunState 粗映射已移除,Idle 不得反推
    /// IdleCandidate,Busy 不得反推 Active;帧仍新鲜时通道健康,但
    /// 活动 / 生效值 / 字段健康度一律 Unknown。
    #[test]
    fn missing_screen_observation_projects_unknown_never_run_state_guess() {
        for state in [
            AgentRunState::Idle,
            AgentRunState::Busy,
            AgentRunState::Waiting,
        ] {
            let mut instance = screen_instance("codex", state);
            instance.screen_observation = None;

            let projection = project_instance(input(instance, None));

            assert_eq!(
                projection.activity.screen_activity,
                ScreenActivity::Unknown,
                "缺观察时 AgentRunState::{state:?} 不得反推屏幕活动"
            );
            assert_eq!(
                projection.activity.effective_value,
                ProjectedActivity::Unknown,
                "缺观察时不得从旧 run state 恢复 Idle/Active/Waiting"
            );
            assert_eq!(projection.activity.health, EvidenceHealth::Unknown);
            assert_eq!(projection.activity.source, None);
            assert_eq!(projection.activity.confidence, None);
            assert!(!projection.activity.conflict);
            assert_eq!(projection.channel_health.screen, EvidenceHealth::Fresh);
            // 没有观察也没有当前帧:不得确认等待 / 建立 Waiting*。
            assert_eq!(projection.pending.permission.state, PendingState::Unknown);
            assert_eq!(projection.pending.permission.count, 0);
            assert_eq!(projection.pending.input.state, PendingState::Unknown);
            assert_eq!(projection.pending.input.count, 0);
        }
    }

    /// 没有观察 + 帧陈旧:字段没有证据(Unknown),但帧新鲜度本身是
    /// 有意义的 —— 屏幕**通道**健康度必须如实报 Stale,不得随字段
    /// 一起 Unknown(通道在停流,消费方应看出屏幕侧失联)。
    #[test]
    fn missing_screen_observation_with_stale_frame_keeps_stale_channel() {
        let mut instance = screen_instance("codex", AgentRunState::Idle);
        instance.screen_observation = None;
        instance.last_observation_at =
            at_ms(NOW_MS.saturating_sub(SCREEN_OBSERVATION_STALE_AFTER_MS * 4));

        let projection = project_instance(input(instance, None));

        assert_eq!(projection.activity.screen_activity, ScreenActivity::Unknown);
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Unknown
        );
        assert_eq!(projection.activity.health, EvidenceHealth::Stale);
        // 没有活动事实时活动投影不带观察时间(与结构化 Unknown 路径同
        // 口径);新鲜度证据在 health / channel_health 上表达。
        assert_eq!(projection.activity.observed_at_ms, None);
        assert_eq!(projection.channel_health.screen, EvidenceHealth::Stale);
        assert!(!projection.activity.conflict);
    }

    /// 静态 busy veto(watcher 口径:画面静止 + veto 压住 idle)落到注册表
    /// 就是 activity = Unknown 的观察:投影不得把它升级成 Active(没有
    /// 真实画面变化),也不得借 AgentRunState::Idle 降级成 IdleCandidate。
    #[test]
    fn static_busy_veto_observation_never_becomes_active_or_idle() {
        let mut instance = screen_instance("kimi-code", AgentRunState::Idle);
        instance.screen_observation = Some(crate::agents::observation::screen::ScreenObservation {
            activity: ScreenActivity::Unknown,
            input_state: crate::agents::observation::screen::InputState::Empty,
            captured_at: std::time::Instant::now(),
            frame_fingerprint: "fixture-busy-veto".into(),
            resize_generation: 0,
        });

        let projection = project_instance(input(instance, None));

        assert_eq!(projection.activity.screen_activity, ScreenActivity::Unknown);
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Unknown
        );
        assert_ne!(
            projection.activity.effective_value,
            ProjectedActivity::Active,
            "静态 busy veto 不是真实画面变化,不得当 Active"
        );
        assert_ne!(
            projection.activity.effective_value,
            ProjectedActivity::IdleCandidate,
            "busy veto 压住 idle,也不得借 run state 降级成 IdleCandidate"
        );
        assert_eq!(projection.activity.health, EvidenceHealth::Unknown);
        assert!(!projection.activity.conflict);
    }

    #[test]
    fn native_idle_with_active_screen_exposes_conflict_instead_of_picking_a_side() {
        let mut native = native_view("kimi-code");
        native.activity = NativeActivity::Idle;

        let projection = project_instance(input(
            screen_instance("kimi-code", AgentRunState::Busy),
            Some(native),
        ));

        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Conflict,
            "原生 idle 与屏幕 active 不能静默任选一侧"
        );
        assert!(projection.activity.conflict);
        assert_eq!(projection.activity.health, EvidenceHealth::Degraded);
        assert_eq!(projection.activity.source, None);
        assert_eq!(projection.activity.confidence, None);
        assert_eq!(projection.activity.observed_at_ms, None);
        assert_eq!(
            projection.activity.native_activity,
            Some(NativeActivity::Idle)
        );
        assert_eq!(projection.activity.screen_activity, ScreenActivity::Active);
    }

    #[test]
    fn screen_active_alone_is_inferred_not_running() {
        let projection =
            project_instance(input(screen_instance("codex", AgentRunState::Busy), None));

        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Active
        );
        assert_ne!(
            projection.activity.effective_value,
            ProjectedActivity::Running
        );
        assert_eq!(projection.activity.source, Some(ProjectionSource::Screen));
        assert_eq!(
            projection.activity.confidence,
            Some(ProjectionConfidence::Inferred)
        );
        assert_eq!(projection.activity.native_activity, None);
        assert!(!projection.activity.conflict);
        assert_eq!(projection.turn, ProjectedTurn::Unknown);
    }

    #[test]
    fn hook_permission_request_is_only_reported_without_screen_dialog() {
        let mut native = native_view("claude-code");
        native.activity = NativeActivity::WaitingPermission;
        native.pending_requests = vec![permission("req-1", PendingState::ReportedPending)];

        let projection = project_instance(input(
            screen_instance("claude-code", AgentRunState::Idle),
            Some(native),
        ));

        assert_eq!(
            projection.pending.permission.state,
            PendingState::ReportedPending
        );
        assert_eq!(projection.pending.permission.count, 1);
        assert!(!projection.pending.conflict);
        assert_eq!(
            projection.pending.permission.health,
            EvidenceHealth::Fresh,
            "上报请求的槽健康度来自原生证据，不借用屏幕"
        );
        assert_eq!(
            projection.pending.permission.observed_at_ms,
            Some(NOW_MS - 500)
        );
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::WaitingPermission
        );
        // 原生「在等用户」与屏幕 idle 是来源矛盾，不得静默取一侧。
        assert!(projection.activity.conflict);
        assert_eq!(projection.activity.health, EvidenceHealth::Degraded);
        assert_eq!(
            projection.activity.source,
            Some(ProjectionSource::NativeHook)
        );
    }

    #[test]
    fn active_screen_dialog_confirms_hook_permission_waiting() {
        let mut native = native_view("claude-code");
        native.activity = NativeActivity::WaitingPermission;
        native.pending_requests = vec![permission("req-1", PendingState::ReportedPending)];

        let projection = project_instance(input(
            screen_instance("claude-code", AgentRunState::Waiting),
            Some(native),
        ));

        assert_eq!(
            projection.pending.permission.state,
            PendingState::ConfirmedPending
        );
        assert_eq!(projection.pending.permission.count, 1);
        assert!(!projection.pending.conflict);
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::WaitingPermission
        );
        assert_eq!(projection.activity.screen_activity, ScreenActivity::Waiting);
        assert!(!projection.activity.conflict);
        assert_eq!(projection.activity.health, EvidenceHealth::Fresh);
        // N3：确认来自屏幕，槽的时间必须是确认屏幕的时间，而不是原生证据时间。
        assert_eq!(
            projection.pending.permission.observed_at_ms,
            Some(NOW_MS - 1_000)
        );
        assert_eq!(projection.pending.permission.health, EvidenceHealth::Fresh);
    }

    #[test]
    fn opencode_registry_confirmation_does_not_bypass_the_screen_dialog_rule() {
        let mut native = native_view("opencode");
        native.activity = NativeActivity::WaitingPermission;
        native.pending_requests = vec![permission("req-1", PendingState::ConfirmedPending)];

        let without_dialog = project_instance(input(
            screen_instance("opencode", AgentRunState::Idle),
            Some(native.clone()),
        ));
        assert_eq!(
            without_dialog.pending.permission.state,
            PendingState::ReportedPending,
            "旧 registry 的 ConfirmedPending 不得绕过「当前屏幕对话框」要求"
        );

        let with_dialog = project_instance(input(
            screen_instance("opencode", AgentRunState::Waiting),
            Some(native),
        ));
        assert_eq!(
            with_dialog.pending.permission.state,
            PendingState::ConfirmedPending
        );
    }

    #[test]
    fn resolved_permission_with_active_dialog_is_unknown_and_conflicting() {
        let mut native = native_view("claude-code");
        native.pending_requests = vec![permission("req-1", PendingState::Resolved)];

        let projection = project_instance(input(
            screen_instance("claude-code", AgentRunState::Waiting),
            Some(native),
        ));

        assert_eq!(
            projection.pending.permission.state,
            PendingState::Unknown,
            "Result 与同请求活动对话框并存时不得猜批准 / 拒绝"
        );
        assert!(projection.pending.conflict);
        assert_eq!(projection.pending.permission.count, 0);
    }

    #[test]
    fn resolved_permission_without_dialog_resolves_pending() {
        let mut native = native_view("claude-code");
        native.pending_requests = vec![permission("req-1", PendingState::Resolved)];

        let projection = project_instance(input(
            screen_instance("claude-code", AgentRunState::Idle),
            Some(native),
        ));

        assert_eq!(projection.pending.permission.state, PendingState::Resolved);
        assert!(!projection.pending.conflict);
        assert_eq!(projection.pending.permission.count, 0);
    }

    #[test]
    fn native_question_has_priority_for_input_waiting() {
        let mut native = native_view("kimi-code");
        native.activity = NativeActivity::WaitingInput;
        native.pending_requests = vec![question("q-1", PendingState::ReportedPending)];

        let projection = project_instance(input(
            screen_instance("kimi-code", AgentRunState::Waiting),
            Some(native),
        ));

        assert_eq!(
            projection.pending.input.state,
            PendingState::ConfirmedPending
        );
        assert_eq!(projection.pending.input.count, 1);
        assert_eq!(projection.pending.permission.state, PendingState::Unknown);
        assert_eq!(projection.pending.permission.count, 0);
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::WaitingInput
        );
    }

    #[test]
    fn screen_only_dialog_establishes_input_waiting_not_permission() {
        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Waiting),
            None,
        ));

        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::WaitingInput
        );
        assert_eq!(projection.activity.source, Some(ProjectionSource::Screen));
        assert_eq!(
            projection.activity.confidence,
            Some(ProjectionConfidence::Inferred)
        );
        assert_eq!(
            projection.pending.input.state,
            PendingState::ConfirmedPending
        );
        assert_eq!(projection.pending.input.count, 1);
        assert_eq!(
            projection.pending.permission.state,
            PendingState::Unknown,
            "屏幕对话框不能单独证明是权限请求"
        );
        assert_eq!(projection.pending.permission.count, 0);
    }

    #[test]
    fn missing_native_background_is_unknown_never_snapshot() {
        let projection =
            project_instance(input(screen_instance("codex", AgentRunState::Busy), None));

        assert_ne!(
            projection.background.completeness,
            BackgroundCompleteness::Snapshot
        );
        assert_eq!(
            projection.background.completeness,
            BackgroundCompleteness::Unknown
        );
        assert_eq!(projection.background.known_count, 0);
        assert_eq!(projection.background.health, EvidenceHealth::Unknown);
        assert_eq!(projection.background.observed_at_ms, None);
    }

    #[test]
    fn native_background_events_without_snapshot_stay_partial() {
        let mut native = native_view("claude-code");
        native.background_tasks = vec!["task-a".to_owned(), "task-b".to_owned()];
        native.background_completeness = BackgroundCompleteness::Partial;

        let projection = project_instance(input(
            screen_instance("claude-code", AgentRunState::Busy),
            Some(native),
        ));

        assert_eq!(
            projection.background.completeness,
            BackgroundCompleteness::Partial
        );
        assert_ne!(
            projection.background.completeness,
            BackgroundCompleteness::Snapshot,
            "有事件无快照不得冒充全部完成"
        );
        assert_eq!(projection.background.known_count, 2);
    }

    #[test]
    fn stale_native_evidence_is_not_promoted_to_running() {
        let mut native = native_view("codex");
        native.observation_health = ObservationHealth::Stale;
        native.activity = NativeActivity::Running;
        native.current_turn = Some(NativeTurnState::Running);
        native.pending_requests = vec![permission("req-1", PendingState::Unknown)];
        native.background_tasks = vec!["task-a".to_owned()];
        native.background_completeness = BackgroundCompleteness::Partial;

        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Idle),
            Some(native),
        ));

        assert_ne!(
            projection.activity.effective_value,
            ProjectedActivity::Running
        );
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::IdleCandidate
        );
        assert_eq!(projection.activity.native_activity, None);
        assert_eq!(projection.activity.source, Some(ProjectionSource::Screen));
        assert_eq!(projection.activity.health, EvidenceHealth::Fresh);
        assert_eq!(projection.turn, ProjectedTurn::Unknown);
        assert_eq!(projection.pending.permission.state, PendingState::Unknown);
        assert_eq!(
            projection.pending.permission.health,
            EvidenceHealth::Stale,
            "陈旧等待槽不得看起来像刚观察到"
        );
        assert_eq!(
            projection.background.health,
            EvidenceHealth::Stale,
            "陈旧后台投影不得看起来像新鲜"
        );
        assert_eq!(
            projection.background.observed_at_ms,
            Some(NOW_MS.saturating_sub(500))
        );
        assert_eq!(
            projection.background.completeness,
            BackgroundCompleteness::Partial
        );
    }

    #[test]
    fn retired_native_evidence_yields_no_current_facts() {
        let mut native = native_view("codex");
        native.observation_health = ObservationHealth::Unbound;
        native.activity = NativeActivity::Running;
        native.current_turn = Some(NativeTurnState::Running);
        native.last_turn_observation = TurnObservation::EndedReported;
        native.pending_requests = vec![permission("req-1", PendingState::ReportedPending)];
        native.background_tasks = vec!["task-a".to_owned()];
        native.background_completeness = BackgroundCompleteness::Partial;

        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Idle),
            Some(native),
        ));

        assert_eq!(projection.turn, ProjectedTurn::Unknown);
        assert_ne!(
            projection.activity.effective_value,
            ProjectedActivity::Running
        );
        assert_eq!(projection.activity.native_activity, None);
        assert_eq!(projection.pending.permission.state, PendingState::Unknown);
        assert_eq!(projection.pending.permission.count, 0);
        assert_eq!(
            projection.background.completeness,
            BackgroundCompleteness::Unknown
        );
        assert_eq!(projection.background.known_count, 0);
        assert_eq!(projection.background.health, EvidenceHealth::Unknown);
        assert_eq!(
            projection.pending.permission.health,
            EvidenceHealth::Unknown
        );
    }

    #[test]
    fn interrupted_turn_does_not_keep_running_activity() {
        for terminal in [
            TurnObservation::InterruptedReported,
            TurnObservation::FailedReported,
        ] {
            let mut native = native_view("claude-code");
            native.activity = NativeActivity::Running;
            native.last_turn_observation = terminal;

            let projection = project_instance(input(
                screen_instance("claude-code", AgentRunState::Idle),
                Some(native),
            ));

            let expected = if terminal == TurnObservation::InterruptedReported {
                ProjectedTurn::InterruptedReported
            } else {
                ProjectedTurn::FailedReported
            };
            assert_eq!(projection.turn, expected);
            assert_ne!(
                projection.activity.effective_value,
                ProjectedActivity::Running,
                "终局之后不得继续声称仍在执行"
            );
            assert_eq!(
                projection.activity.effective_value,
                ProjectedActivity::Unknown
            );
            assert!(projection.activity.conflict);
            assert_eq!(projection.activity.health, EvidenceHealth::Degraded);
        }
    }

    #[test]
    fn stop_candidate_stays_stop_candidate_never_ended_reported() {
        let mut native = native_view("kimi-code");
        native.activity = NativeActivity::Running;
        native.last_turn_observation = TurnObservation::StopCandidate;

        let projection = project_instance(input(
            screen_instance("kimi-code", AgentRunState::Busy),
            Some(native),
        ));

        assert_eq!(projection.turn, ProjectedTurn::StopCandidate);
        assert_ne!(projection.turn, ProjectedTurn::EndedReported);
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Running,
            "Stop 只是候选，同回合活动仍可成立"
        );
    }

    #[test]
    fn exited_instance_projection_carries_no_acceptance_or_claim_surface() {
        let mut native = native_view("codex");
        native.activity = NativeActivity::Running;
        native.current_turn = Some(NativeTurnState::Running);

        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Exited),
            Some(native),
        ));

        assert_eq!(projection.activity.screen_activity, ScreenActivity::Unknown);
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Unknown
        );
        assert!(!projection.activity.conflict);
        assert_eq!(projection.activity.health, EvidenceHealth::Unknown);
        assert_eq!(projection.turn, ProjectedTurn::Unknown);

        let wire = serde_json::to_string(&projection).unwrap();
        for forbidden in [
            "acceptance",
            "claim",
            "permit",
            "idle_proof",
            "native_turn_id",
            "native_request_id",
        ] {
            assert!(
                !wire.contains(forbidden),
                "投影 wire 不得包含 {forbidden}: {wire}"
            );
        }
    }

    #[test]
    fn projection_is_pure_and_deterministic_without_native_ids_on_the_wire() {
        let build = || {
            let mut native = native_view("claude-code");
            native.activity = NativeActivity::Running;
            native.current_turn = Some(NativeTurnState::Running);
            native.native_turn_id = Some("turn-secret".to_owned());
            native.pending_requests = vec![permission("req-secret", PendingState::ReportedPending)];
            native.background_tasks = vec!["task-secret".to_owned()];
            native.background_completeness = BackgroundCompleteness::Partial;
            input(
                screen_instance("claude-code", AgentRunState::Busy),
                Some(native),
            )
        };

        let first = project_instance(build());
        let second = project_instance(build());
        assert_eq!(first, second, "纯函数：同输入必须同输出");

        let wire = serde_json::to_string(&first).unwrap();
        for secret in ["turn-secret", "req-secret", "task-secret"] {
            assert!(
                !wire.contains(secret),
                "原生 ID 只留在 Rust 内存配对，不得进入投影 wire: {wire}"
            );
        }
        let parsed: serde_json::Value = serde_json::from_str(&wire).unwrap();
        for object in [
            &parsed,
            &parsed["activity"],
            &parsed["pending"],
            &parsed["background"],
        ] {
            assert!(object.get("acceptance").is_none());
            assert!(object.get("claim").is_none());
        }
    }

    #[test]
    fn native_current_turn_running_wins_over_screen_without_inventing_activity_fact() {
        let mut native = native_view("codex");
        native.current_turn = Some(NativeTurnState::Running);

        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Idle),
            Some(native),
        ));

        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Running,
            "明确 TurnStarted / 执行阶段优先于屏幕 idle 推断"
        );
        assert_eq!(
            projection.activity.native_activity, None,
            "current_turn 不是一条原生活动事实，不得伪造 native_activity"
        );
        assert!(projection.activity.conflict);
        assert_eq!(projection.activity.health, EvidenceHealth::Degraded);
        assert_eq!(
            projection.activity.source,
            Some(ProjectionSource::NativeHook)
        );
    }

    #[test]
    fn stale_screen_frame_is_not_reported_as_fresh() {
        let mut instance = screen_instance("codex", AgentRunState::Idle);
        instance.last_observation_at =
            at_ms(NOW_MS.saturating_sub(SCREEN_OBSERVATION_STALE_AFTER_MS * 4));

        let projection = project_instance(input(instance, None));

        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::IdleCandidate
        );
        assert_eq!(projection.activity.source, Some(ProjectionSource::Screen));
        assert_eq!(
            projection.activity.health,
            EvidenceHealth::Stale,
            "旧屏幕帧不得因存在观察时间就当作新鲜"
        );
        assert_eq!(
            projection.activity.observed_at_ms,
            Some(NOW_MS.saturating_sub(SCREEN_OBSERVATION_STALE_AFTER_MS * 4))
        );
    }

    #[test]
    fn stale_screen_waiting_does_not_confirm_reported_permission() {
        let mut native = native_view("claude-code");
        native.activity = NativeActivity::WaitingPermission;
        native.pending_requests = vec![permission("req-1", PendingState::ReportedPending)];

        let projection = project_instance(input(
            stale_instance("claude-code", AgentRunState::Waiting),
            Some(native),
        ));

        assert_eq!(projection.activity.screen_activity, ScreenActivity::Waiting);
        assert_ne!(
            projection.pending.permission.state,
            PendingState::ConfirmedPending,
            "陈旧画面不得 ConfirmedPending"
        );
        assert_eq!(
            projection.pending.permission.state,
            PendingState::ReportedPending
        );
        assert_eq!(projection.pending.input.state, PendingState::Unknown);
        assert_eq!(projection.pending.input.count, 0);
        // 旧帧不参与来源关系：原生等待既不被推翻，也不算「已确认一致」。
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::WaitingPermission
        );
        assert!(!projection.activity.conflict);
    }

    #[test]
    fn stale_screen_waiting_does_not_establish_waiting_input() {
        let projection =
            project_instance(input(stale_instance("codex", AgentRunState::Waiting), None));

        assert_ne!(
            projection.activity.effective_value,
            ProjectedActivity::WaitingInput,
            "陈旧画面不得建立新的等待"
        );
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Unknown
        );
        assert_eq!(projection.activity.screen_activity, ScreenActivity::Waiting);
        assert_eq!(projection.activity.health, EvidenceHealth::Stale);
        assert_eq!(projection.pending.input.state, PendingState::Unknown);
        assert_eq!(projection.pending.input.count, 0);
        assert_eq!(projection.pending.permission.state, PendingState::Unknown);
    }

    #[test]
    fn waiting_input_with_idle_screen_is_always_conflicting() {
        let mut native = native_view("kimi-code");
        native.activity = NativeActivity::WaitingInput;
        native.pending_requests = vec![question("q-1", PendingState::ReportedPending)];

        let projection = project_instance(input(
            screen_instance("kimi-code", AgentRunState::Idle),
            Some(native),
        ));

        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::WaitingInput
        );
        assert!(projection.activity.conflict);
        assert_eq!(projection.activity.health, EvidenceHealth::Degraded);
        assert_eq!(
            projection.pending.input.state,
            PendingState::ReportedPending
        );
    }

    #[test]
    fn native_idle_with_screen_waiting_is_explicit_conflict() {
        let mut native = native_view("kimi-code");
        native.activity = NativeActivity::Idle;

        let projection = project_instance(input(
            screen_instance("kimi-code", AgentRunState::Waiting),
            Some(native),
        ));

        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Conflict
        );
        assert!(projection.activity.conflict);
        assert_eq!(projection.activity.health, EvidenceHealth::Degraded);
        assert_eq!(projection.activity.source, None);
        assert_eq!(projection.activity.screen_activity, ScreenActivity::Waiting);
        // 活动两方对峙，但新鲜对话框仍建立输入等待。
        assert_eq!(
            projection.pending.input.state,
            PendingState::ConfirmedPending
        );
        assert_eq!(projection.pending.input.count, 1);
    }

    #[test]
    fn native_retrying_follows_running_arbitration() {
        let mut native = native_view("kimi-code");
        native.activity = NativeActivity::Retrying;

        let with_idle = project_instance(input(
            screen_instance("kimi-code", AgentRunState::Idle),
            Some(native.clone()),
        ));
        assert_eq!(
            with_idle.activity.effective_value,
            ProjectedActivity::Retrying
        );
        assert!(with_idle.activity.conflict);
        assert_eq!(with_idle.activity.health, EvidenceHealth::Degraded);
        assert_eq!(
            with_idle.activity.native_activity,
            Some(NativeActivity::Retrying)
        );

        let with_active = project_instance(input(
            screen_instance("kimi-code", AgentRunState::Busy),
            Some(native),
        ));
        assert_eq!(
            with_active.activity.effective_value,
            ProjectedActivity::Retrying
        );
        assert!(!with_active.activity.conflict);
        assert_eq!(with_active.activity.health, EvidenceHealth::Fresh);
    }

    #[test]
    fn screen_and_native_absent_yields_only_unknown_facts() {
        let projection = project_instance(input(
            unobserved_instance("codex", AgentRunState::Idle),
            None,
        ));

        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Unknown
        );
        assert_eq!(
            projection.activity.screen_activity,
            ScreenActivity::Unknown,
            "Task 4 起缺观察即无屏幕证据,绝不从 run state 反推"
        );
        assert_eq!(projection.activity.source, None);
        assert_eq!(
            projection.activity.observed_at_ms, None,
            "UNIX_EPOCH 是未观察，不是 observed_at=0"
        );
        assert_eq!(projection.activity.health, EvidenceHealth::Unknown);
        assert_eq!(projection.turn, ProjectedTurn::Unknown);
        assert_eq!(projection.pending.permission.state, PendingState::Unknown);
        assert_eq!(projection.pending.input.state, PendingState::Unknown);
        assert_eq!(projection.pending.permission.count, 0);
        assert_eq!(projection.pending.input.count, 0);
        assert_eq!(
            projection.background.completeness,
            BackgroundCompleteness::Unknown
        );
        assert_eq!(projection.background.health, EvidenceHealth::Unknown);
    }

    #[test]
    fn opencode_resolved_permission_drops_effective_waiting() {
        let mut native = native_view("opencode");
        native.activity = NativeActivity::WaitingPermission;
        native.pending_requests = vec![permission("req-1", PendingState::Resolved)];

        let without_dialog = project_instance(input(
            screen_instance("opencode", AgentRunState::Idle),
            Some(native.clone()),
        ));
        assert_eq!(
            without_dialog.pending.permission.state,
            PendingState::Resolved
        );
        assert_ne!(
            without_dialog.activity.effective_value,
            ProjectedActivity::WaitingPermission,
            "Result 之后不得继续显示有效等待"
        );
        assert_eq!(
            without_dialog.activity.effective_value,
            ProjectedActivity::Unknown
        );
        assert!(without_dialog.activity.conflict);
        assert_eq!(without_dialog.activity.health, EvidenceHealth::Degraded);

        let with_dialog = project_instance(input(
            screen_instance("opencode", AgentRunState::Waiting),
            Some(native),
        ));
        assert_eq!(with_dialog.pending.permission.state, PendingState::Unknown);
        assert!(with_dialog.pending.conflict);
        assert_ne!(
            with_dialog.activity.effective_value,
            ProjectedActivity::WaitingPermission
        );
        assert_eq!(
            with_dialog.activity.effective_value,
            ProjectedActivity::Unknown
        );
        assert!(with_dialog.activity.conflict);
    }

    #[test]
    fn native_idle_with_reported_pending_is_conflicting() {
        let mut native = native_view("codex");
        native.activity = NativeActivity::Idle;
        native.pending_requests = vec![permission("req-1", PendingState::ReportedPending)];

        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Idle),
            Some(native),
        ));

        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::IdleCandidate
        );
        assert_eq!(
            projection.pending.permission.state,
            PendingState::ReportedPending,
            "未解决的上报仍保留 reported"
        );
        assert_eq!(projection.pending.permission.count, 1);
        assert!(
            projection.activity.conflict,
            "idle 与未解决等待并存不得呈现为完全健康"
        );
        assert_eq!(projection.activity.health, EvidenceHealth::Degraded);
    }

    #[test]
    fn current_turn_synthesized_running_matches_registry_unknown_activity() {
        // registry 可能只留 current_turn 而无显式 activity。
        let mut native = native_view("codex");
        native.current_turn = Some(NativeTurnState::Running);

        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Running),
            Some(native),
        ));

        assert_eq!(projection.turn, ProjectedTurn::Running);
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Running
        );
        assert_eq!(projection.activity.native_activity, None);
        assert!(!projection.activity.conflict);
        assert_eq!(projection.activity.health, EvidenceHealth::Fresh);
        assert_eq!(
            projection.activity.screen_activity,
            ScreenActivity::Unknown,
            "AgentRunState::Running 不是屏幕事实"
        );
    }

    /// N1：原生权限请求 + 新鲜屏幕对话框（原生没有显式 activity）是常见 Claude / Codex
    /// 路径 —— 权限槽 Confirmed、输入槽为空，活动仍是等待，不是 Unknown。
    #[test]
    fn fresh_screen_dialog_confirms_permission_without_downgrading_activity() {
        let mut native = native_view("claude-code");
        native.pending_requests = vec![permission("req-1", PendingState::ReportedPending)];

        let projection = project_instance(input(
            screen_instance("claude-code", AgentRunState::Waiting),
            Some(native),
        ));

        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::WaitingInput,
            "空输入槽不是矛盾，不得把等待降级成 Unknown"
        );
        assert!(!projection.activity.conflict);
        assert_eq!(projection.activity.source, Some(ProjectionSource::Screen));
        assert_eq!(
            projection.pending.permission.state,
            PendingState::ConfirmedPending
        );
        assert_eq!(projection.pending.permission.count, 1);
        assert_eq!(projection.pending.input.state, PendingState::Unknown);
        assert!(!projection.pending.conflict);
    }

    /// N2：新鲜但无信息量的画面（`AgentRunState::Running` → 屏幕 Unknown）不是 Fresh。
    #[test]
    fn fresh_uninformative_screen_has_unknown_health() {
        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Running),
            None,
        ));

        assert_eq!(projection.activity.screen_activity, ScreenActivity::Unknown);
        assert_eq!(
            projection.activity.health,
            EvidenceHealth::Unknown,
            "没有屏幕活动事实时不得声称 Fresh"
        );
        assert_ne!(projection.activity.health, EvidenceHealth::Fresh);
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Unknown
        );
        assert_eq!(projection.activity.source, None);

        let stale = project_instance(input(stale_instance("codex", AgentRunState::Running), None));
        assert_eq!(
            stale.activity.health,
            EvidenceHealth::Stale,
            "陈旧仍是有意义的健康度，不被无信息量覆盖"
        );
    }

    #[test]
    fn identity_generation_requires_observed_instance_check() {
        let mut instance = screen_instance("codex", AgentRunState::Idle);
        instance.observed_instance_generation = Some("42:100".to_owned());
        instance.observed_instance_checked = false;

        let unchecked = project_instance(ProjectionInput {
            pane_id: "pane-1".to_owned(),
            instance: instance.clone(),
            native: None,
            writer_epoch: Some("writer-registration-7f3c9a".to_owned()),
            now_ms: NOW_MS,
            compatibility: None,
        });
        assert_eq!(unchecked.identity.generation, None);
        assert_eq!(
            unchecked.identity.writer_epoch.as_deref(),
            Some("writer-registration-7f3c9a")
        );
        assert_eq!(unchecked.identity.agent_id, "codex");
        assert_eq!(unchecked.identity.pane_id, "pane-1");

        instance.observed_instance_checked = true;
        let checked = project_instance(ProjectionInput {
            pane_id: "pane-1".to_owned(),
            instance,
            native: None,
            writer_epoch: None,
            now_ms: NOW_MS,
            compatibility: None,
        });
        assert_eq!(checked.identity.generation.as_deref(), Some("42:100"));
        assert_eq!(checked.identity.writer_epoch, None);
    }

    // ---- 阶段 3：runtime 字段、identity 与通道健康 ----

    use crate::agents::observation::{
        BindingCompatibility, CapabilityEvidenceWire, CapabilityState, ObservationCapability,
    };
    use crate::coordination::model::{Fact, FactConfidence};
    use crate::pty::interaction_watch::AgentUiStatus;
    use std::collections::BTreeMap;

    fn dt(ms: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp_millis(ms).expect("valid millisecond timestamp")
    }

    fn fact_value<T>(
        value: T,
        source: &str,
        confidence: FactConfidence,
        observed_at_ms: i64,
        stale_after_ms: Option<i64>,
        generation: Option<&str>,
    ) -> Fact<T> {
        Fact {
            value,
            source: source.into(),
            observed_at: dt(observed_at_ms),
            generation: generation.map(str::to_owned),
            confidence,
            stale_after: stale_after_ms.map(dt),
        }
    }

    const SCREEN_FACT_TTL_MS: i64 = 15_000;

    fn screen_string_fact(value: &str, observed_at_ms: i64) -> Fact<String> {
        fact_value(
            value.to_owned(),
            "screen",
            FactConfidence::Observed,
            observed_at_ms,
            Some(observed_at_ms + SCREEN_FACT_TTL_MS),
            Some("42:100"),
        )
    }

    fn verified_string_fact(value: &str, observed_at_ms: i64) -> Fact<String> {
        fact_value(
            value.to_owned(),
            "verified_runtime",
            FactConfidence::Verified,
            observed_at_ms,
            None,
            Some("42:100"),
        )
    }

    fn declared_model(value: &str, generation: Option<&str>) -> Fact<String> {
        fact_value(
            value.to_owned(),
            "model_library",
            FactConfidence::Declared,
            NOW_MS as i64,
            None,
            generation,
        )
    }

    fn screen_context_facts(
        pct: u32,
        detail: &str,
        observed_at_ms: i64,
        deadline_ms: i64,
    ) -> (Fact<u32>, Fact<String>) {
        (
            fact_value(
                pct,
                "screen",
                FactConfidence::Observed,
                observed_at_ms,
                Some(deadline_ms),
                Some("42:100"),
            ),
            fact_value(
                detail.to_owned(),
                "screen",
                FactConfidence::Observed,
                observed_at_ms,
                Some(deadline_ms),
                Some("42:100"),
            ),
        )
    }

    /// 已完成 watcher 身份对账的条目：代号为 `42:100`。
    fn checked_instance(agent: &str, state: AgentRunState) -> AgentInstanceState {
        let mut entry = screen_instance(agent, state);
        entry.observed_instance_checked = true;
        entry.observed_instance_generation = Some("42:100".to_owned());
        entry
    }

    fn runtime_input(instance: AgentInstanceState) -> ProjectionInput {
        ProjectionInput {
            pane_id: "pane-1".to_owned(),
            instance,
            native: None,
            writer_epoch: None,
            now_ms: NOW_MS,
            compatibility: None,
        }
    }

    #[test]
    fn runtime_fresh_screen_wins_over_verified_and_declared() {
        let mut instance = checked_instance("claude-code", AgentRunState::Idle);
        instance.coordination_facts.actual_model =
            Some(screen_string_fact("screen-model", NOW_MS as i64 - 1_000));
        instance.coordination_facts.actual_thinking =
            Some(screen_string_fact("high", NOW_MS as i64 - 1_000));
        instance.coordination_facts.actual_permission =
            Some(screen_string_fact("ask", NOW_MS as i64 - 1_000));
        let (pct, detail) = screen_context_facts(
            37,
            "370k/1M",
            NOW_MS as i64 - 1_000,
            NOW_MS as i64 + SCREEN_FACT_TTL_MS - 1_000,
        );
        instance.coordination_facts.actual_context_pct = Some(pct);
        instance.coordination_facts.actual_context_detail = Some(detail);
        instance.coordination_facts.expected_model =
            Some(declared_model("library-model", Some("42:100")));
        // 已核验事实更旧，但实际来源以 actual_* 的单字段胜者为准。
        instance.verified_runtime_status = Some(AgentUiStatus {
            model: Some("verified-model".into()),
            thinking: Some("low".into()),
            permission: Some("deny".into()),
            ..Default::default()
        });
        instance.verified_runtime_generation = Some("42:100".into());

        let projection = project_instance(runtime_input(instance));

        assert_eq!(
            projection.runtime.model.value.as_deref(),
            Some("screen-model"),
            "新鲜屏幕优先于 verified 与模型库声明"
        );
        assert_eq!(
            projection.runtime.model.source,
            Some(ProjectionSource::Screen)
        );
        assert_eq!(
            projection.runtime.model.confidence,
            Some(ProjectionConfidence::Observed)
        );
        assert_eq!(projection.runtime.model.health, EvidenceHealth::Fresh);
        assert_eq!(
            projection.runtime.model.observed_at_ms,
            Some(NOW_MS - 1_000)
        );
        assert_eq!(
            projection.runtime.model.stale_after_ms,
            Some(SCREEN_FACT_TTL_MS as u64)
        );
        assert_eq!(
            projection.runtime.model.generation.as_deref(),
            Some("42:100")
        );
        assert_eq!(projection.runtime.thinking.value.as_deref(), Some("high"));
        assert_eq!(projection.runtime.permission.value.as_deref(), Some("ask"));
        let context = projection
            .runtime
            .context
            .value
            .expect("direct screen context facts");
        assert_eq!(context.pct, 37);
        assert_eq!(context.detail.as_deref(), Some("370k/1M"));
        assert_eq!(
            projection.runtime.context.source,
            Some(ProjectionSource::Screen)
        );
        assert_eq!(projection.runtime.context.health, EvidenceHealth::Fresh);
    }

    #[test]
    fn runtime_verified_fills_fields_missing_from_fresh_screen() {
        let mut instance = checked_instance("claude-code", AgentRunState::Idle);
        // Claude 状态栏没有模型段：actual_* 里只有 verified 的模型 / 权限。
        instance.coordination_facts.actual_model = Some(verified_string_fact(
            "verified-model",
            NOW_MS as i64 - 2_000,
        ));
        instance.coordination_facts.actual_permission =
            Some(verified_string_fact("workspace", NOW_MS as i64 - 2_000));
        instance.coordination_facts.expected_model =
            Some(declared_model("library-model", Some("42:100")));

        let projection = project_instance(runtime_input(instance));

        assert_eq!(
            projection.runtime.model.value.as_deref(),
            Some("verified-model"),
            "屏幕字段缺失时 verified 补位"
        );
        assert_eq!(
            projection.runtime.model.source,
            Some(ProjectionSource::VerifiedRuntime)
        );
        assert_eq!(
            projection.runtime.model.confidence,
            Some(ProjectionConfidence::Verified)
        );
        assert_eq!(projection.runtime.model.health, EvidenceHealth::Fresh);
        assert_eq!(projection.runtime.model.stale_after_ms, None);
        assert_eq!(
            projection.runtime.permission.value.as_deref(),
            Some("workspace")
        );
        assert_eq!(
            projection.runtime.thinking.value, None,
            "没有 actual thinking 时保持 unknown，不猜"
        );
        assert_eq!(projection.runtime.context.state, FieldState::Unknown);
    }

    /// verified 事实不带过期时间：无论观察多久，只要代号仍是当前活实例就健康，
    /// 不得引入 300s / 5min 之类的人工过期。
    #[test]
    fn runtime_verified_has_no_artificial_expiry() {
        let mut instance = checked_instance("claude-code", AgentRunState::Idle);
        instance.coordination_facts.actual_model = Some(verified_string_fact(
            "hour-old-model",
            NOW_MS as i64 - 3_600_000,
        ));
        instance.coordination_facts.actual_thinking = Some(verified_string_fact(
            "day-old-thinking",
            NOW_MS as i64 - 86_400_000,
        ));

        let projection = project_instance(runtime_input(instance));

        assert_eq!(
            projection.runtime.model.value.as_deref(),
            Some("hour-old-model")
        );
        assert_eq!(
            projection.runtime.model.health,
            EvidenceHealth::Fresh,
            "verified 事实没有 stale_after 时按当前活实例保持健康"
        );
        assert_eq!(projection.runtime.model.stale_after_ms, None);
        assert_eq!(
            projection.runtime.model.observed_at_ms,
            Some(NOW_MS - 3_600_000)
        );
        assert_eq!(
            projection.runtime.thinking.value.as_deref(),
            Some("day-old-thinking")
        );
        assert_eq!(projection.runtime.thinking.health, EvidenceHealth::Fresh);
    }

    #[test]
    fn runtime_stale_actual_facts_do_not_pretend_current() {
        let mut instance = checked_instance("claude-code", AgentRunState::Idle);
        let stale_at = NOW_MS as i64 - 60_000;
        instance.coordination_facts.actual_model =
            Some(screen_string_fact("stale-screen-model", stale_at));
        instance.coordination_facts.actual_permission =
            Some(screen_string_fact("stale-permission", stale_at));
        instance.coordination_facts.expected_model =
            Some(declared_model("library-model", Some("42:100")));

        let projection = project_instance(runtime_input(instance));

        assert_eq!(
            projection.runtime.model.value.as_deref(),
            Some("library-model"),
            "实际来源已过期时模型库声明保留 Declared，不冒充当前值"
        );
        assert_eq!(
            projection.runtime.model.confidence,
            Some(ProjectionConfidence::Declared)
        );
        assert_ne!(projection.runtime.model.health, EvidenceHealth::Fresh);
        assert_eq!(projection.runtime.model.observed_at_ms, None);

        // 没有声明可退的字段：保留陈旧事实但明确 health=Stale，不当作当前。
        assert_eq!(
            projection.runtime.permission.value.as_deref(),
            Some("stale-permission")
        );
        assert_eq!(
            projection.runtime.permission.source,
            Some(ProjectionSource::Screen)
        );
        assert_eq!(
            projection.runtime.permission.confidence,
            Some(ProjectionConfidence::Observed)
        );
        assert_eq!(projection.runtime.permission.health, EvidenceHealth::Stale);
        assert_eq!(
            projection.runtime.permission.stale_after_ms,
            Some(SCREEN_FACT_TTL_MS as u64)
        );
        assert_eq!(projection.runtime.thinking.state, FieldState::Unknown);
    }

    #[test]
    fn runtime_declared_only_keeps_its_own_generation() {
        let mut instance = checked_instance("claude-code", AgentRunState::Idle);
        // 声明的代号是它自己的（写入时快照），不是当前实例代号的复制。
        instance.coordination_facts.expected_model =
            Some(declared_model("library-model", Some("7:3")));

        let projection = project_instance(runtime_input(instance));

        assert_eq!(
            projection.runtime.model.value.as_deref(),
            Some("library-model")
        );
        assert_eq!(
            projection.runtime.model.source,
            Some(ProjectionSource::ModelLibrary)
        );
        assert_eq!(
            projection.runtime.model.confidence,
            Some(ProjectionConfidence::Declared)
        );
        assert_eq!(
            projection.runtime.model.generation.as_deref(),
            Some("7:3"),
            "声明保留自己的 generation"
        );
        assert_eq!(
            projection.runtime.model.health,
            EvidenceHealth::Unknown,
            "没有实际来源时声明不是当前事实"
        );
        assert_eq!(projection.runtime.model.observed_at_ms, None);
        for fact in [&projection.runtime.thinking, &projection.runtime.permission] {
            assert_eq!(fact.state, FieldState::Unknown);
            assert!(fact.value.is_none());
        }
        assert_eq!(projection.runtime.context.state, FieldState::Unknown);
        assert!(projection.runtime.context.value.is_none());
    }

    /// merged / library / hook 值可能出现在 ui_status，但它们不是 actual_* 事实：
    /// 不得冒充 Screen / Observed / Fresh，也不得填 context。
    #[test]
    fn runtime_merged_or_library_status_cannot_masquerade_as_screen() {
        let mut instance = checked_instance("claude-code", AgentRunState::Idle);
        instance.ui_status = Some(AgentUiStatus {
            model: Some("merged-library-model".into()),
            thinking: Some("merged-thinking".into()),
            permission: Some("merged-permission".into()),
            context_pct: Some(42),
            context_detail: Some("42k/128k".into()),
        });
        instance.coordination_facts.expected_model =
            Some(declared_model("declared-model", Some("42:100")));

        let projection = project_instance(runtime_input(instance.clone()));

        assert_eq!(
            projection.runtime.model.value.as_deref(),
            Some("declared-model"),
            "ui_status 的 merged/library model 不得当成屏幕事实"
        );
        assert_eq!(
            projection.runtime.model.source,
            Some(ProjectionSource::ModelLibrary)
        );
        assert_eq!(
            projection.runtime.model.confidence,
            Some(ProjectionConfidence::Declared)
        );
        assert_eq!(
            projection.runtime.thinking.state,
            FieldState::Unknown,
            "merged thinking 没有 actual 事实 → unknown"
        );
        assert_eq!(
            projection.runtime.permission.state,
            FieldState::Unknown,
            "merged permission 没有 actual 事实 → unknown"
        );
        assert_eq!(
            projection.runtime.context.state,
            FieldState::Unknown,
            "merged / hook context 不是直接屏幕解析 → unknown"
        );
        assert!(projection.runtime.context.value.is_none());

        // 非 screen / verified_runtime 来源的 actual 行同样不可用。
        instance.coordination_facts.actual_model = Some(fact_value(
            "hook-model".to_owned(),
            "hook_status",
            FactConfidence::Declared,
            NOW_MS as i64 - 1_000,
            Some(NOW_MS as i64 + 10_000),
            Some("42:100"),
        ));
        instance.coordination_facts.actual_permission = Some(fact_value(
            "hook-permission".to_owned(),
            "hook_status",
            FactConfidence::Declared,
            NOW_MS as i64 - 1_000,
            Some(NOW_MS as i64 + 10_000),
            Some("42:100"),
        ));
        let projection = project_instance(runtime_input(instance));
        assert_eq!(
            projection.runtime.model.value.as_deref(),
            Some("declared-model"),
            "hook 来源不得冒充 actual 屏幕模型"
        );
        assert_eq!(
            projection.runtime.permission.state,
            FieldState::Unknown,
            "hook 来源权限不冒充 actual"
        );
    }

    /// 部分 verified 更新只改自己那一项：其它字段保留各自 observed_at，
    /// blob 级 verified_runtime_status 也不得成为第二套时间权威。
    #[test]
    fn runtime_partial_verified_updates_do_not_refresh_other_fields() {
        let mut instance = checked_instance("claude-code", AgentRunState::Idle);
        instance.coordination_facts.actual_model = Some(verified_string_fact(
            "verified-model",
            NOW_MS as i64 - 600_000,
        ));
        instance.coordination_facts.actual_thinking =
            Some(verified_string_fact("low", NOW_MS as i64 - 1_000));
        // blob 里有更「新」的整份状态：不得用它刷新任何字段或时间。
        instance.verified_runtime_status = Some(AgentUiStatus {
            model: Some("blob-model".into()),
            thinking: Some("blob-thinking".into()),
            permission: Some("blob-permission".into()),
            ..Default::default()
        });
        instance.verified_runtime_generation = Some("42:100".into());

        let projection = project_instance(runtime_input(instance));

        assert_eq!(
            projection.runtime.model.value.as_deref(),
            Some("verified-model")
        );
        assert_eq!(
            projection.runtime.model.observed_at_ms,
            Some(NOW_MS - 600_000),
            "后到的 thinking 更新不得刷新 model 的观察时间"
        );
        assert_eq!(projection.runtime.thinking.value.as_deref(), Some("low"));
        assert_eq!(
            projection.runtime.thinking.observed_at_ms,
            Some(NOW_MS - 1_000)
        );
        assert_eq!(
            projection.runtime.permission.state,
            FieldState::Unknown,
            "blob 里的 permission 不是 actual fact，不得被读出来"
        );
    }

    #[test]
    fn runtime_context_uses_direct_screen_facts_only() {
        let mut instance = checked_instance("kimi-code", AgentRunState::Idle);
        // 两个分量的观察时间 / 过期时间不同：出口取最早观察与最早过期。
        instance.coordination_facts.actual_context_pct = Some(fact_value(
            37u32,
            "screen",
            FactConfidence::Observed,
            NOW_MS as i64 - 3_000,
            Some(NOW_MS as i64 + 12_000),
            Some("42:100"),
        ));
        instance.coordination_facts.actual_context_detail = Some(fact_value(
            "370k/1M".to_owned(),
            "screen",
            FactConfidence::Observed,
            NOW_MS as i64 - 5_000,
            Some(NOW_MS as i64 + 10_000),
            Some("42:100"),
        ));
        // merged/hook 值存在但不得参与。
        instance.ui_status = Some(AgentUiStatus {
            context_pct: Some(99),
            context_detail: Some("99k/100k".into()),
            ..Default::default()
        });

        let projection = project_instance(runtime_input(instance.clone()));
        let context = projection
            .runtime
            .context
            .value
            .expect("direct context facts");
        assert_eq!(context.pct, 37);
        assert_eq!(context.detail.as_deref(), Some("370k/1M"));
        assert_eq!(
            projection.runtime.context.observed_at_ms,
            Some(NOW_MS - 5_000),
            "取各分量最早的观察时间"
        );
        assert_eq!(
            projection.runtime.context.stale_after_ms,
            Some(15_000),
            "stale_after = 最早过期时刻 - 最早观察时刻"
        );
        assert_eq!(projection.runtime.context.health, EvidenceHealth::Fresh);

        // 只有 detail 没有 pct → 不发明 0%。
        instance.coordination_facts.actual_context_pct = None;
        let projection = project_instance(runtime_input(instance.clone()));
        assert_eq!(projection.runtime.context.state, FieldState::Unknown);
        assert!(projection.runtime.context.value.is_none());

        // 只有 merged/hook context（没有 actual 事实）→ unknown。
        instance.coordination_facts.actual_context_detail = None;
        let projection = project_instance(runtime_input(instance));
        assert_eq!(projection.runtime.context.state, FieldState::Unknown);
    }

    #[test]
    fn runtime_actual_facts_require_matching_live_generation() {
        let mut instance = checked_instance("claude-code", AgentRunState::Idle);
        instance.coordination_facts.actual_model = Some(fact_value(
            "other-instance-model".to_owned(),
            "verified_runtime",
            FactConfidence::Verified,
            NOW_MS as i64 - 500,
            None,
            Some("99:1"),
        ));
        let projection = project_instance(runtime_input(instance));
        assert_eq!(projection.runtime.model.state, FieldState::Unknown);
        assert!(projection.runtime.model.value.is_none());

        // 未对账身份：带代号的屏幕事实无法确认属于当前实例。
        let mut unchecked = screen_instance("claude-code", AgentRunState::Idle);
        unchecked.observed_instance_checked = false;
        unchecked.observed_instance_generation = Some("42:100".into());
        unchecked.coordination_facts.actual_model =
            Some(screen_string_fact("screen-model", NOW_MS as i64 - 500));
        let projection = project_instance(runtime_input(unchecked));
        assert_eq!(projection.identity.generation, None);
        assert_eq!(
            projection.runtime.model.state,
            FieldState::Unknown,
            "未对账身份的 actual 事实不得当作当前值"
        );

        // 退出实例：任何残留事实都不再是当前事实。
        let mut exited = checked_instance("claude-code", AgentRunState::Exited);
        exited.coordination_facts.actual_model =
            Some(screen_string_fact("screen-model", NOW_MS as i64 - 500));
        exited.coordination_facts.actual_context_pct =
            Some(screen_context_facts(9, "9k", NOW_MS as i64 - 500, NOW_MS as i64 + 10_000).0);
        let projection = project_instance(runtime_input(exited));
        assert_eq!(projection.runtime.model.state, FieldState::Unknown);
        assert_eq!(projection.runtime.context.state, FieldState::Unknown);
    }

    #[test]
    fn runtime_without_any_source_is_unknown_not_default_permission() {
        let projection = project_instance(runtime_input(checked_instance(
            "codex",
            AgentRunState::Idle,
        )));

        for fact in [
            &projection.runtime.model,
            &projection.runtime.thinking,
            &projection.runtime.permission,
        ] {
            assert_eq!(fact.state, FieldState::Unknown);
            assert!(fact.value.is_none());
            assert_eq!(fact.source, None);
            assert_eq!(fact.confidence, None);
            assert_eq!(fact.observed_at_ms, None);
            assert_eq!(fact.health, EvidenceHealth::Unknown);
        }
        assert!(
            projection.runtime.permission.value.is_none(),
            "未知权限不得落成默认值"
        );
        assert_eq!(projection.runtime.context.state, FieldState::Unknown);
    }

    #[test]
    fn identity_is_never_rebound_by_native_events() {
        let mut instance = screen_instance("codex", AgentRunState::Idle);
        instance.observed_instance_checked = false;
        instance.observed_instance_generation = Some("42:100".into());
        let mut native = native_view("codex");
        native.activity = NativeActivity::Running;

        let projection = project_instance(ProjectionInput {
            pane_id: "pane-9".to_owned(),
            instance,
            native: Some(native),
            writer_epoch: Some("writer-registration-7f3c9a".to_owned()),
            now_ms: NOW_MS,
            compatibility: None,
        });

        assert_eq!(projection.identity.agent_id, "codex");
        assert_eq!(projection.identity.pane_id, "pane-9");
        assert_eq!(
            projection.identity.generation, None,
            "原生事件不得建立实例代号"
        );
        assert_eq!(
            projection.identity.writer_epoch.as_deref(),
            Some("writer-registration-7f3c9a")
        );
        let wire = serde_json::to_value(&projection.identity).unwrap();
        assert_eq!(wire["writer_epoch"], "writer-registration-7f3c9a");
    }

    #[test]
    fn channel_health_keeps_each_side_independent() {
        // 屏幕新鲜 + 原生陈旧：屏幕健康不受原生失效影响。
        let mut stale_native = native_view("codex");
        stale_native.observation_health = ObservationHealth::Stale;
        stale_native.activity = NativeActivity::Running;
        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Idle),
            Some(stale_native),
        ));
        assert_eq!(projection.channel_health.screen, EvidenceHealth::Fresh);
        assert_eq!(projection.channel_health.native_hook, EvidenceHealth::Stale);
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::IdleCandidate
        );

        // 屏幕陈旧 + 原生新鲜：原生仍可用。
        let mut fresh_native = native_view("codex");
        fresh_native.activity = NativeActivity::Running;
        fresh_native.current_turn = Some(NativeTurnState::Running);
        let projection = project_instance(input(
            stale_instance("codex", AgentRunState::Idle),
            Some(fresh_native.clone()),
        ));
        assert_eq!(projection.channel_health.screen, EvidenceHealth::Stale);
        assert_eq!(projection.channel_health.native_hook, EvidenceHealth::Fresh);
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Running
        );

        // 没有原生：native 通道 Unknown，不伪造。
        let projection =
            project_instance(input(screen_instance("codex", AgentRunState::Idle), None));
        assert_eq!(projection.channel_health.screen, EvidenceHealth::Fresh);
        assert_eq!(
            projection.channel_health.native_hook,
            EvidenceHealth::Unknown
        );

        // 退出实例：两侧都没有当前通道事实。
        let projection = project_instance(input(
            screen_instance("codex", AgentRunState::Exited),
            Some(fresh_native),
        ));
        assert_eq!(projection.channel_health.screen, EvidenceHealth::Unknown);
        assert_eq!(
            projection.channel_health.native_hook,
            EvidenceHealth::Unknown
        );
    }

    /// Task 5:pattern health 是只读诊断 —— 原样透传当前实例的 4 类快照,
    /// 不过滤/不改写活动、等待或写安全事实;退出实例没有当前健康事实;
    /// 换代窗口里的旧 agent 条目不得挂到当前身份上。
    #[test]
    fn pattern_health_is_readonly_and_bound_to_current_identity() {
        use crate::agents::observation::screen::{
            PatternCategory, PatternHealthReason, PatternHealthSnapshot, PatternHealthState,
        };
        let entry = |agent: &str, category: PatternCategory| PatternHealthSnapshot {
            agent_id: agent.into(),
            category,
            state: PatternHealthState::SuspectedDrift,
            last_match_ms: Some(1_700_000_000_000),
            consecutive_misses: 30,
            rows: 40,
            cols: 120,
            reason_code: Some(PatternHealthReason::StaticUnattributed),
        };
        let mut instance = screen_instance("codex", AgentRunState::Idle);
        instance.pattern_health = vec![
            entry("codex", PatternCategory::Waiting),
            entry("codex", PatternCategory::Idle),
            entry("codex", PatternCategory::Busy),
            entry("codex", PatternCategory::Status),
            entry("kimi-code", PatternCategory::Idle),
        ];
        let baseline = project_instance(input(screen_instance("codex", AgentRunState::Idle), None));
        let projection = project_instance(input(instance, None));
        assert_eq!(projection.pattern_health.len(), 4);
        assert!(projection
            .pattern_health
            .iter()
            .all(|row| row.agent_id == "codex"));
        assert_eq!(projection.pattern_health[1].category, PatternCategory::Idle);
        assert_eq!(
            projection.pattern_health[1].state,
            PatternHealthState::SuspectedDrift
        );
        // 只读:活动 / 通道 / 等待判定的既有字段逐字不变。
        assert_eq!(projection.activity, baseline.activity);
        assert_eq!(projection.pending, baseline.pending);
        assert_eq!(projection.channel_health, baseline.channel_health);
        assert_eq!(projection.turn, baseline.turn);
        // 退出实例没有「当前」健康事实。
        let mut exited = screen_instance("codex", AgentRunState::Exited);
        exited.pattern_health = vec![entry("codex", PatternCategory::Idle)];
        assert!(project_instance(input(exited, None))
            .pattern_health
            .is_empty());
        // 快照线形状只含枚举 / 计数 / 尺寸 / 固定短码。
        let wire = serde_json::to_value(&projection.pattern_health).unwrap();
        let row = wire[0].as_object().unwrap();
        let mut keys: Vec<&str> = row.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "agent_id",
                "category",
                "cols",
                "consecutive_misses",
                "last_match_ms",
                "reason_code",
                "rows",
                "state"
            ]
        );
    }

    /// Task 6 交叉验证:未登记 CLI 版本只会把绑定推进到 Compatibility
    /// Checking / Conflict —— 它**不能**禁用或改写读屏证据。投影的
    /// activity / runtime / pattern health 必须与没有兼容性输入时逐字一致,
    /// 只有 `compatibility` 字段不同(兼容性只增加否决,不撤销观察)。
    #[test]
    fn unregistered_compatibility_never_disables_screen_evidence() {
        use crate::agents::observation::screen::{
            PatternCategory, PatternHealthReason, PatternHealthSnapshot, PatternHealthState,
        };
        let mut instance = screen_instance("codex", AgentRunState::Idle);
        instance.pattern_health = vec![PatternHealthSnapshot {
            agent_id: "codex".into(),
            category: PatternCategory::Idle,
            state: PatternHealthState::SuspectedDrift,
            last_match_ms: Some(1_700_000_000_000),
            consecutive_misses: 30,
            rows: 40,
            cols: 120,
            reason_code: Some(PatternHealthReason::StaticUnattributed),
        }];
        let baseline = project_instance(input(instance.clone(), None));
        assert_eq!(
            baseline.activity.effective_value,
            ProjectedActivity::IdleCandidate
        );

        for state in [
            BindingCompatibility::Checking,
            BindingCompatibility::Conflict,
        ] {
            let mut with_compatibility = input(instance.clone(), None);
            with_compatibility.compatibility = Some(CompatibilityInput {
                state,
                compatibility_epoch: 7,
                capabilities: BTreeMap::new(),
            });
            let projection = project_instance(with_compatibility);
            assert_eq!(
                projection.activity, baseline.activity,
                "兼容性 {state:?} 不得改写屏幕活动"
            );
            assert_eq!(projection.pending, baseline.pending);
            assert_eq!(projection.turn, baseline.turn);
            assert_eq!(projection.channel_health, baseline.channel_health);
            assert_eq!(
                projection.pattern_health, baseline.pattern_health,
                "兼容性状态不得禁用 pattern health"
            );
            assert_eq!(projection.runtime, baseline.runtime);
            assert_eq!(
                projection.compatibility.as_ref().map(|c| c.state),
                Some(state),
                "兼容性只出现在独立字段"
            );
        }
    }

    #[test]
    fn compatibility_projection_preserves_decimal_epoch_and_capability_rows() {
        let mut capabilities_map = BTreeMap::new();
        capabilities_map.insert(
            ObservationCapability::Start,
            CapabilityEvidenceWire {
                state: CapabilityState::Observed,
                last_observed_at_ms: Some(1_700_000_000_000),
                reason_code: None,
            },
        );
        capabilities_map.insert(
            ObservationCapability::TurnEnd,
            CapabilityEvidenceWire {
                state: CapabilityState::Degraded,
                last_observed_at_ms: None,
                reason_code: Some("invalid_payload".into()),
            },
        );

        let projection = project_instance(ProjectionInput {
            pane_id: "pane-1".to_owned(),
            instance: screen_instance("codex", AgentRunState::Idle),
            native: None,
            writer_epoch: None,
            now_ms: NOW_MS,
            compatibility: Some(CompatibilityInput {
                state: BindingCompatibility::Checking,
                // 超出 JS 安全整数：必须逐字保持十进制字符串。
                compatibility_epoch: 9_007_199_254_740_993,
                capabilities: capabilities_map.clone(),
            }),
        });

        let compatibility = projection
            .compatibility
            .as_ref()
            .expect("compatibility evidence");
        assert_eq!(compatibility.state, BindingCompatibility::Checking);
        assert_eq!(
            compatibility.compatibility_epoch,
            "9007199254740993".to_owned()
        );
        assert_eq!(compatibility.capabilities, capabilities_map);
        let wire = serde_json::to_value(&projection).unwrap();
        assert_eq!(
            wire["compatibility"]["compatibility_epoch"],
            "9007199254740993"
        );
        assert_eq!(
            wire["compatibility"]["capabilities"]["start"]["state"],
            "observed"
        );
        assert_eq!(
            wire["compatibility"]["capabilities"]["turn_end"]["reason_code"],
            "invalid_payload"
        );

        // 缺绑定证据：整段缺席，不伪造 Stable。
        let projection =
            project_instance(runtime_input(screen_instance("codex", AgentRunState::Idle)));
        assert!(projection.compatibility.is_none());
    }

    /// 延迟 minor（Task 2）：原生 activity 缺失、只有屏幕对话框 + Resolved Result 时，
    /// screen-derived conflict 仍必须撤掉有效等待。
    #[test]
    fn screen_derived_resolved_dialog_removes_effective_waiting_without_native_activity() {
        let mut native = native_view("claude-code");
        native.activity = NativeActivity::Unknown;
        native.pending_requests = vec![permission("req-1", PendingState::Resolved)];

        let projection = project_instance(input(
            screen_instance("claude-code", AgentRunState::Waiting),
            Some(native),
        ));

        assert_eq!(
            projection.activity.native_activity, None,
            "该路径没有可用的原生 activity 事实"
        );
        assert_eq!(projection.pending.permission.state, PendingState::Unknown);
        assert!(projection.pending.conflict);
        assert_ne!(
            projection.activity.effective_value,
            ProjectedActivity::WaitingPermission,
            "screen-derived Result+dialog 冲突必须撤掉有效等待"
        );
        assert_eq!(
            projection.activity.effective_value,
            ProjectedActivity::Unknown
        );
        assert!(projection.activity.conflict);
        assert_eq!(projection.activity.health, EvidenceHealth::Degraded);
    }
}
