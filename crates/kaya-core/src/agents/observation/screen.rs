//! 屏幕观察与读屏健康的纯数据类型；不依赖 watcher 或统一投影实现。

use serde::{Deserialize, Serialize};

/// 屏幕活动词表；只作只读事实输入，不参与写安全判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenActivity {
    /// 非 resize 的真实画面变化；只表示画面活跃，不证明 Agent 内部在执行。
    Active,
    /// 稳定帧 + idle 锚点 + 输入区为空 + 无 busy veto；不证明回合 / 任务完成。
    IdleCandidate,
    /// 当前活动对话框仍在（权限或问题面板）。
    Waiting,
    /// 无法取得可靠当前帧。
    Unknown,
}

/// 输入区状态：`Empty` 必须同时有输入锚点、光标在锚点行且提示符后正文为空。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputState {
    Empty,
    NonEmpty,
    Unknown,
}

/// 没有输入区证据时的缺省:Unknown,绝不默认成 Empty(那会放行 Idle)。
impl Default for InputState {
    fn default() -> Self {
        Self::Unknown
    }
}

/// 本轮的结构化屏幕观察；只含结构元数据，不含 raw 屏幕正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenObservation {
    pub activity: ScreenActivity,
    pub input_state: InputState,
    pub captured_at: std::time::Instant,
    pub frame_fingerprint: String,
    pub resize_generation: u64,
}

impl ScreenObservation {
    /// 缺省观察:从未 poll / 无帧 / 识别不确定的 tab —— 一切 Unknown。
    pub(crate) fn absent() -> Self {
        Self {
            activity: ScreenActivity::Unknown,
            input_state: InputState::Unknown,
            captured_at: std::time::Instant::now(),
            frame_fingerprint: String::new(),
            resize_generation: 0,
        }
    }
}

/// 每 tab 的 pattern 类别数(Waiting / Idle / Busy / Status)。
pub const PATTERN_CATEGORY_COUNT: usize = 4;

/// pattern 类别;`Status` 指底部状态栏字段解析(status_patterns)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatternCategory {
    Waiting,
    Idle,
    Busy,
    Status,
}

impl PatternCategory {
    /// 固定顺序(wire 与 UI 行序一致,便于跨端逐项对照)。
    pub const ALL: [PatternCategory; PATTERN_CATEGORY_COUNT] =
        [Self::Waiting, Self::Idle, Self::Busy, Self::Status];

    pub(crate) fn index(self) -> usize {
        match self {
            Self::Waiting => 0,
            Self::Idle => 1,
            Self::Busy => 2,
            Self::Status => 3,
        }
    }
}

/// 类别健康度。`Unknown` = 没有足够证据，不借用 Healthy 或默认值冒充。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatternHealthState {
    Unknown,
    Healthy,
    SuspectedDrift,
    Degraded,
}

/// 固定原因短码(闭集,零正文)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatternHealthReason {
    /// 静止帧 + 前台 Agent，活动 / 结构对话框都不在屏且 waiting / idle 零命中。
    StaticUnattributed,
    /// 独立结构对话框在屏，但 waiting pattern 不识别它。
    DialogWithoutPattern,
    /// idle 正则命中，但同一帧的输入区无法证明为空。
    IdleInputUnconfirmed,
    /// idle 正则命中，但输入区有肉眼可见的正文；正确否决，不算正则漂移。
    IdleInputNotEmpty,
}

/// 类别健康快照(wire 形状):只含枚举、计数、尺寸与固定短码。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatternHealthSnapshot {
    pub agent_id: String,
    pub category: PatternCategory,
    pub state: PatternHealthState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_match_ms: Option<u64>,
    pub consecutive_misses: u32,
    pub rows: u16,
    pub cols: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<PatternHealthReason>,
}
