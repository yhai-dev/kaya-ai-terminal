//! 运行中 Agent 运行时配置的执行侧测试(2026-10-29,spec §6.1/§6.3/§7/§8)。
//!
//! 三层:
//! - 门槛层(Task 2):五种不可写的情形必须**零写入** —— busy / waiting /
//!   前台身份不符 / 死 PTY / 同 pane 第二个执行器;
//! - 适配器层(Task 3):四家原生控制面的 fake-screen 回归 —— 字段顺序、
//!   picker 失步、未知当前模式不盲按、步骤上限、未核验不 applied、
//!   部分成功逐字段返回,以及 Claude / Kimi 的 session-only 提交键;
//! - 收紧轮(fix round 1):焦点必须可表达、区域发现必须 fail closed、
//!   核验只认新鲜状态栏、实例代号、字段预算端到端、清理失败即停手。
//!
//! 全程 fake session —— 不碰真实 PTY、不按键到真实 agent、不改任何全局
//! 配置。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::*;
use kaya_core::agents::runtime_config::{ModelTarget, RuntimeConfigField, RuntimeConfigPatch};
use kaya_core::pty::interaction_watch::AgentUiStatus;
use kaya_core::pty::screen::{ScreenBackground, ScreenStyleSpan, StyledRuntimeScreen};

// ============================================================================
// 通用假会话(Task 2 门槛层)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FakeState {
    Idle,
    Busy,
    Waiting,
    Exited,
}

/// 假会话:记录每一次按键,便于断言「零写入」。
struct FakeSession {
    agent_id: String,
    state: FakeState,
    writes: Vec<RuntimeKey>,
    clock_base: Instant,
    clock_offset: Duration,
    /// 画面;None = 读不出来(PTY 已关)。
    screen: Option<String>,
    frames: std::collections::VecDeque<String>,
    status: AgentUiStatus,
    /// 事件顺序(read:<超时毫秒> / write:<键>):断言「读-写」的先后。
    events: Vec<String>,
    /// 每次 read_screen_within 都「等满」这个时长(虚拟时钟推进)——
    /// 用来模拟「画面不变、每步都超时」的真实等待。
    burn_per_read: Option<Duration>,
}

impl FakeSession {
    fn new(agent_id: &str, state: FakeState) -> Self {
        Self {
            agent_id: agent_id.to_string(),
            state,
            clock_base: Instant::now(),
            clock_offset: Duration::ZERO,
            writes: Vec::new(),
            screen: Some(String::new()),
            frames: Default::default(),
            status: AgentUiStatus::default(),
            events: Vec::new(),
            burn_per_read: None,
        }
    }

    /// 死 PTY:画面读不出来。
    fn dead(mut self) -> Self {
        self.screen = None;
        self
    }

    fn with_status(mut self, status: AgentUiStatus) -> Self {
        self.status = status;
        self
    }
}

impl RuntimeSession for FakeSession {
    fn agent_id(&self) -> &str {
        &self.agent_id
    }

    fn state(&self) -> RuntimeSessionState {
        match self.state {
            FakeState::Idle => RuntimeSessionState::Idle,
            FakeState::Busy => RuntimeSessionState::Busy,
            FakeState::Waiting => RuntimeSessionState::Waiting,
            FakeState::Exited => RuntimeSessionState::Exited,
        }
    }

    fn read_screen(&mut self) -> Result<String, String> {
        self.screen.clone().ok_or_else(|| "pty closed".to_string())
    }

    fn monotonic_now(&self) -> Instant {
        self.clock_base + self.clock_offset
    }

    fn read_screen_within(&mut self, _timeout: Duration) -> Result<Option<String>, String> {
        self.events.push(format!("read:{}", _timeout.as_millis()));
        if let Some(burn) = self.burn_per_read {
            // 一次读最多等满它自己的时限。
            self.clock_offset += burn.min(_timeout);
        }
        if let Some(screen) = self.frames.pop_front() {
            self.screen = Some(screen);
        }
        self.read_screen().map(Some)
    }

    fn write_key(&mut self, key: RuntimeKey) -> Result<(), String> {
        self.events.push(match key {
            RuntimeKey::Text(_) => "write:text".to_string(),
            RuntimeKey::Enter => "write:enter".to_string(),
            _ => "write:other".to_string(),
        });
        self.writes.push(key);
        Ok(())
    }

    fn verified_status(&mut self) -> Result<AgentUiStatus, String> {
        Ok(self.status.clone())
    }

    fn instance_generation(&self) -> String {
        "1:0".to_string()
    }

    /// 显式 legacy 会话:没有目录 → `Ok(None)`(旧口径候选)。
    fn model_target(&mut self, _alias: &str) -> Result<Option<ModelTarget>, String> {
        Ok(None)
    }
}

/// 真实失败(2026-11-10 桌面验收):模型切换后**立刻**重开 picker 时,
/// Kimi 的 TUI 还在过渡态 —— 命令正文被消费(composer 空了),弹层始终
/// 没开 → 模型字段恒 `agent_runtime_verify_failed`。
///
/// 命令正文**还在** composer 里 = 只是弹层没画出来,继续等(不得重复
/// 发送:命令回显不是 picker 证据);命令正文**已被消费**却仍无弹层 =
/// 输入被 TUI 吞掉 → 有界重发整串按键。
#[test]
fn open_picker_resends_when_the_command_was_consumed_without_a_picker() {
    let mut session = FakeSession::new("kimi-code", FakeState::Idle);
    // 命令回显 → 随后被消费(composer 空了);**弹层始终没出现**。
    session.frames = ["│ > /model\n", "│ >\n"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut driver = Driver::new(&mut session, "kimi-code");
    driver
        .open_picker(
            &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
            &["Select a model"],
            &["Esc cancel"],
            &["❯"],
            false,
            None,
        )
        .unwrap();
    let command_sequences = session
        .writes
        .windows(2)
        .filter(|pair| {
            matches!(pair[0], RuntimeKey::Text(_)) && matches!(pair[1], RuntimeKey::Enter)
        })
        .count();
    assert!(
        command_sequences >= 2,
        "命令被消费却没有弹层时必须有界重发: {:?}",
        session.writes
    );
}

/// 命令正文与 Enter 之间必须**等画面落定**(实测 2026-11-10 桌面验收真机
/// 失败:Kimi 的 TUI 在输入正文时弹出 `/` 命令菜单,紧接着来的 Enter 被
/// 吞掉 —— composer 里留着 "/model",命令菜单开着,`/model` picker 始终没开)。
/// 原生 harness 的既有做法也是「发完正文等一会儿再发 Enter」。
#[test]
fn open_picker_settles_between_the_command_text_and_the_enter() {
    let mut session = FakeSession::new("kimi-code", FakeState::Idle);
    session.frames = [
        "│ > /model\n",
        "│   → model            Switch LLM model          │\n",
        "Select a model  (type to search)\n  Tab toggle provider · Enter sele...\n    live-a\n  ❯ live-b\n────────────────────\n",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let mut driver = Driver::new(&mut session, "kimi-code");
    driver
        .open_picker(
            &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
            &["Select a model"],
            &["Esc cancel"],
            &["❯"],
            false,
            None,
        )
        .unwrap();
    let events = &session.events;
    let text_at = events
        .iter()
        .position(|e| e == "write:text")
        .expect("正文已发送");
    let enter_at = events
        .iter()
        .position(|e| e == "write:enter")
        .expect("Enter 已发送");
    // 必须是**落定读**(单步 400ms),不是 press 自身那次读(单步 2s)。
    let settle_read = format!("read:{}", super::RUNTIME_SETTLE_STEP.as_millis());
    assert!(
        events[text_at..enter_at].iter().any(|e| e == &settle_read),
        "正文与 Enter 之间必须有落定读({settle_read}): {events:?}"
    );
}

/// 初轮等待不能吃光字段预算:否则重发时只剩 `field_remaining().is_zero()`,
/// 重发永远到不了(独立审查 I3)。
///
/// 模拟:每次读都「等满」单步时限(画面一直不变),初轮读循环若不加约束会
/// 把字段预算耗尽 → 重发被预算闸拒绝。
#[test]
fn open_picker_first_attempt_reserves_budget_for_the_retry() {
    let mut session = FakeSession::new("kimi-code", FakeState::Idle);
    // 命令回显 → 随后被消费(composer 空了),弹层始终不出现。
    session.frames = ["│ > /model\n", "│ >\n"]
        .into_iter()
        .map(str::to_string)
        .collect();
    // 真实单步上限就是 2s:画面一直不变时每次读都等满。
    session.burn_per_read = Some(Duration::from_secs(2));
    let mut driver = Driver::new(&mut session, "kimi-code");
    let _outcome = driver.open_picker(
        &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
        &["Select a model"],
        &["Esc cancel"],
        &["❯"],
        false,
        None,
    );
    // **重发必须真的发得出去**:初轮等待若吃光字段预算,重发会在
    // `field_remaining().is_zero()` 上被拒(连按键都发不出去)。
    let command_sequences = session
        .writes
        .windows(2)
        .filter(|pair| {
            matches!(pair[0], RuntimeKey::Text(_)) && matches!(pair[1], RuntimeKey::Enter)
        })
        .count();
    assert!(
        command_sequences >= 2,
        "初轮等待吃光字段预算会让重发到不了: {:?}",
        session.writes
    );
    // 总耗时必须留在字段预算之内。
    assert!(
        session.clock_offset <= super::RUNTIME_FIELD_TIMEOUT,
        "总耗时超出字段预算: {:?}",
        session.clock_offset
    );
}

/// 命令正文还在 composer 里(Enter 被 TUI 吞掉)→ **只重发 Enter**,不重复
/// 正文(原生 harness 的既有做法:「有界重发 Enter」)。
#[test]
fn open_picker_resends_only_the_enter_while_the_command_is_still_pending() {
    let mut session = FakeSession::new("kimi-code", FakeState::Idle);
    // 命令回显一直在 composer 里,弹层始终没出现。
    session.frames = ["│ > /model\n"].into_iter().map(str::to_string).collect();
    let mut driver = Driver::new(&mut session, "kimi-code");
    driver
        .open_picker(
            &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
            &["Select a model"],
            &["Esc cancel"],
            &["❯"],
            false,
            None,
        )
        .unwrap();
    assert!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Text(_)))
            .count()
            == 1,
        "正文不得重复发送: {:?}",
        session.writes
    );
    assert!(
        session.writes.len() > 2,
        "命令还在 composer 里时必须有界重发 Enter: {:?}",
        session.writes
    );
}

/// 真实 Kimi 2.5.2 帧:首个 Enter 可以先只更新 composer,原生 picker 随后才到。
/// 不得把这张命令回显当成「picker 已打开」,也不能因此重复发送命令。
#[test]
fn open_picker_waits_for_native_evidence_instead_of_accepting_command_echo() {
    let mut session = FakeSession::new("kimi-code", FakeState::Idle);
    session.frames = [
        "│ > /model\n",
        "│ > /model\n",
        "Select a model  (type to search)\n  Tab toggle provider · Enter select · Esc cancel\n    live-a\n  ❯ live-b\n────────────────────\n",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let mut driver = Driver::new(&mut session, "kimi-code");
    let screen = driver
        .open_picker(
            &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
            &["Select a model"],
            &["Esc cancel"],
            &["❯"],
            false,
            None,
        )
        .unwrap();
    assert!(screen.contains("❯ live-b"), "{screen}");
    assert_eq!(
        session.writes,
        vec![RuntimeKey::Text("/model".into()), RuntimeKey::Enter]
    );
}

fn valid_patch() -> RuntimeConfigPatch {
    RuntimeConfigPatch {
        model: Some("kaya/deepseek-v4".into()),
        thinking: Some("high".into()),
        // Kimi 的 Permission 闭集**没有** plan(2026-10-30 真机验收:
        // Kimi Code 2.4.0 的 `/permission` picker 只有三项)—— 用闭集内
        // 的值,否则值闸会先于「busy」等闸拒掉,测试就测错了闸。
        permission: Some("never ask".into()),
    }
}

/// busy 会话:零写入 + 固定码。
#[test]
fn busy_session_writes_nothing() {
    let mut session = FakeSession::new("kimi-code", FakeState::Busy);
    let err = execute_runtime_patch(&mut session, "kimi-code", &valid_patch()).unwrap_err();
    assert_eq!(err, "agent_runtime_not_idle");
    assert!(session.writes.is_empty());
}

/// waiting 会话(选择器 / 确认菜单在屏上):零写入 + 固定码。
#[test]
fn waiting_session_writes_nothing() {
    let mut session = FakeSession::new("kimi-code", FakeState::Waiting);
    let err = execute_runtime_patch(&mut session, "kimi-code", &valid_patch()).unwrap_err();
    assert_eq!(err, "agent_runtime_waiting");
    assert!(session.writes.is_empty());
}

/// 会话已退出:零写入 + 固定码(旧意图作废,不得写进新实例)。
#[test]
fn exited_session_writes_nothing() {
    let mut session = FakeSession::new("kimi-code", FakeState::Exited);
    let err = execute_runtime_patch(&mut session, "kimi-code", &valid_patch()).unwrap_err();
    assert_eq!(err, "agent_runtime_instance_changed");
    assert!(session.writes.is_empty());
}

/// 前台身份与调用方指定的不一致:零写入 + 固定码。
#[test]
fn wrong_agent_id_writes_nothing() {
    let mut session = FakeSession::new("claude-code", FakeState::Idle);
    let err = execute_runtime_patch(&mut session, "kimi-code", &valid_patch()).unwrap_err();
    assert_eq!(err, "agent_runtime_instance_changed");
    assert!(session.writes.is_empty());
}

/// 死 PTY(画面读不出来):零写入 + 固定码。
#[test]
fn dead_pty_writes_nothing() {
    let mut session = FakeSession::new("kimi-code", FakeState::Idle).dead();
    let err = execute_runtime_patch(&mut session, "kimi-code", &valid_patch()).unwrap_err();
    assert_eq!(err, "agent_runtime_instance_changed");
    assert!(session.writes.is_empty());
}

/// 同 pane 第二个执行器:busy 固定码 + 零写入(不得交叉写入)。
#[test]
fn second_execution_on_same_pane_is_busy() {
    let executions = RuntimeExecutions::new();
    let mut session = FakeSession::new("kimi-code", FakeState::Idle);
    let _guard = executions.acquire("p1").unwrap();
    let err = executions
        .execute("p1", &mut session, "kimi-code", &valid_patch())
        .unwrap_err();
    assert_eq!(err, "agent_runtime_busy");
    assert!(session.writes.is_empty());
}

/// 别的 pane 不受同 pane 单飞影响。
#[test]
fn other_pane_is_not_blocked_by_single_flight() {
    let executions = RuntimeExecutions::new();
    let mut session = FakeSession::new("kimi-code", FakeState::Idle);
    let _guard = executions.acquire("p1").unwrap();
    // p2 上没有在途执行 → 不报 busy。
    let outcome = executions
        .execute("p2", &mut session, "kimi-code", &valid_patch())
        .unwrap();
    assert!(outcome.applied.is_empty());
}

/// 守卫释放后同 pane 可再次执行(单飞不吞后续执行)。
#[test]
fn released_slot_allows_next_execution() {
    let executions = RuntimeExecutions::new();
    {
        let _guard = executions.acquire("p1").unwrap();
        assert!(executions.is_running("p1"));
    }
    assert!(!executions.is_running("p1"));
    let mut session = FakeSession::new("kimi-code", FakeState::Idle);
    assert!(executions
        .execute("p1", &mut session, "kimi-code", &valid_patch())
        .is_ok());
}

/// 未知 agent:整批 unsupported(零写入)—— 没有可靠控制面就不写。
#[test]
fn unknown_agent_is_unsupported_and_writes_nothing() {
    let mut session = FakeSession::new("some-other-agent", FakeState::Idle);
    let err = execute_runtime_patch(&mut session, "some-other-agent", &valid_patch()).unwrap_err();
    assert_eq!(err, "agent_runtime_unsupported");
    assert!(session.writes.is_empty());
}

/// 非法值在写入之前就被拒(零写入)。
#[test]
fn invalid_patch_is_rejected_before_any_write() {
    let mut session = FakeSession::new("kimi-code", FakeState::Idle);
    let patch = RuntimeConfigPatch {
        model: Some("kaya/a\r".into()),
        thinking: None,
        permission: Some("everything".into()),
    };
    let err = execute_runtime_patch(&mut session, "kimi-code", &patch).unwrap_err();
    assert!(err.starts_with("agent_runtime_invalid_value"), "{err}");
    assert!(session.writes.is_empty());
}

/// 目标值非法时不得退化成「按原样写进去」。
#[test]
fn unknown_permission_is_not_passed_through() {
    let mut session = FakeSession::new("kimi-code", FakeState::Idle);
    let patch = RuntimeConfigPatch {
        model: None,
        thinking: None,
        permission: Some("everything".into()),
    };
    assert!(execute_runtime_patch(&mut session, "kimi-code", &patch).is_err());
    assert!(session.writes.is_empty());
}

/// 结果带回已验证的真实状态(不是「我们以为写进去了」)。
#[test]
fn outcome_carries_verified_status() {
    let status = AgentUiStatus {
        model: Some("K3".into()),
        thinking: Some("high".into()),
        permission: Some("manual".into()),
        context_pct: None,
        context_detail: None,
    };
    let mut session = FakeSession::new("kimi-code", FakeState::Idle).with_status(status.clone());
    let outcome = execute_runtime_patch(&mut session, "kimi-code", &valid_patch()).unwrap();
    assert_eq!(outcome.status, status);
}

// ============================================================================
// 假 TUI(适配器层)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerKind {
    /// 列表(焦点行带 `❯`)。
    List,
    /// slider(刻度行上方 `▲` 指示当前档位)。
    Slider,
    /// 单行档位(Kimi `/effort`:当前档位带方括号)。
    Options,
}

/// 提交后状态栏怎么变。
#[derive(Debug, Clone)]
enum FakeApply {
    /// 状态栏「该行归属的字段」设成提交行的文案。
    FromRow,
    /// 状态栏不变(模拟「写进去了但状态栏没变」—— 核验必须失败)。
    None,
}

/// Codex `/status` 输出块(实测 codex-cli 0.166.0 的真实帧形态):
///
/// ```text
/// /status
///
///   >_ OpenAI Codex (v0.166.0)
///
///   Model:               isolated mock (live-b) (reasoning medium, summaries auto)
///   Model provider:      mock
/// ```
///
/// `Model:` 的值是**目录里的完整行锚点**(生产上是 `provider 名 (模型 id)`),
/// 尾部还跟着 `(reasoning …, summaries …)` —— 剥离后必须逐字等于锚点。
#[derive(Debug, Clone)]
struct FakeStatusBlock {
    /// `Model:` 行的值(不含 reasoning 后缀)。
    model: String,
    /// `Model provider:` 行的值(None = 该行缺失)。
    provider: Option<String>,
    /// `Model:` 行尾部 `(reasoning <档位>, summaries auto)` 里的档位
    /// (None = 该版本不展示 reasoning)。
    reasoning: Option<String>,
    /// `Permissions:` 行的值(实测形态:`Workspace (Ask for approval)`)。
    ///
    /// None = 该版本不展示权限段(核验只能走 picker 兜底)。
    permissions: Option<String>,
}

/// 假 picker / slider。
#[derive(Debug, Clone)]
struct FakePicker {
    kind: PickerKind,
    /// picker 标题(区域发现的证据)。
    title: String,
    /// picker 页脚(区域的下界)。
    footer: String,
    /// 提示行(例如 `(type to search)`)—— 过滤时被输入框替换而消失。
    hint: Option<String>,
    rows: Vec<String>,
    /// 折叠区的行(渲染成「▼ N more」;过滤后可能进入可见区)。
    hidden: Vec<String>,
    /// 不渲染标题行(标题不在屏上,但行与焦点标记还在)。
    hide_title: bool,
    /// 整个 picker 归属的字段(模型 / 思考 / Permission)。
    field: RuntimeConfigField,
    /// 逐行归属的字段(与 `rows` 等长)—— Codex 的 `/model` 弹层里模型行
    /// 属模型、档位行属思考档位。None = 整个 picker 属同一个字段。
    row_fields: Option<Vec<RuntimeConfigField>>,
    /// 焦点行标记(行首)。默认 `❯`;换成别的字形 = 模拟「这个版本的
    /// 弹层用另一种焦点标记」(声明的标记认不出来)。
    focus_marker: String,
    /// 每个选项下面的**说明行**(实测 Kimi Code 2.5.0 的 `/permission`
    /// 三行选项各带一句说明)。说明行**不参与焦点导航** —— 实测 ↓ 只在
    /// 选项之间移动。
    descriptions: Vec<String>,
    /// 提交后写进状态栏的**规范化值**(与 `rows` 等长)。
    ///
    /// 实测 Kimi 的 picker 行标签是显示名(`Always Ask`),而状态栏解析
    /// 出来的是规范化值(`manual`)—— 两者不是同一个词,必须分开建模。
    /// 缺省 = 用行文案。
    status_values: Option<Vec<String>>,
    /// 「当前值」标记(实测:Claude `✔`、Kimi `← current`)。
    current_marker: String,
    /// **弹层布局**:提示行在标题**下面**(Kimi Code 2.4.0 实测)还是
    /// 页脚在列表**下面**(Claude Code v2.1.312 实测)。
    ///
    /// 2026-10-30 最终评审 IMPORTANT 7 真机验收:两种布局都真实存在 ——
    /// 区域发现必须同时认得(Kimi 的提示行紧贴标题,页脚不是下界)。
    hint_above: bool,
    focus: usize,
    /// 提交键(Claude = `s`,Kimi = `Alt+S`,其余 = Enter)。
    commit: RuntimeKey,
    apply: FakeApply,
    /// 档位行在窄终端下被屏幕边缘截断(真机 52 列:`Xhi...`)。
    ///
    /// `Some((可见选项数, 下一个选项保留的字符数))`。
    truncated_tail: Option<(usize, usize)>,
    /// 列表视口行数(`None` = 全部渲染)。`Some(n)` 模拟真实 picker 的
    /// **滚动窗口**:一次只显示 n 行,焦点移动时窗口跟着滚动。
    ///
    /// 2026-11-17 run d8ffe8e7c2b1:Claude 20 模型时弹层高度超过终端,
    /// 标题被挤出屏幕(footer 仍在),目标/当前行也可能不在首屏。
    window: Option<usize>,
    /// 视口第一行的原始索引(窗口滚动位置)。
    offset: usize,
    /// 行首编号(真实 Claude `/model` picker 的 `N.` 列)。
    numbered: bool,
    /// 按**真实 53 列窄帧**渲染:编号行 + 折成三行的描述 + chrome 行
    /// (`… +N models` / `←/→ to adjust`)+ 折成两行的页脚。
    narrow: bool,
    /// 过滤时回显搜索框(真实 Kimi 帧:`Search: <过滤词>`)—— 回显行会
    /// 命中同一个标签,用来锁「过滤后的目标定位必须限定在结果行」。
    search_echo: bool,
    /// 已输入的过滤词(仅用于 `search_echo` 渲染)。
    search_text: Option<String>,
}

impl FakePicker {
    fn list(
        title: &str,
        footer: &str,
        rows: &[&str],
        focus: usize,
        field: RuntimeConfigField,
    ) -> Self {
        Self {
            kind: PickerKind::List,
            title: title.to_string(),
            footer: footer.to_string(),
            hint: None,
            hidden: Vec::new(),
            hide_title: false,
            rows: rows.iter().map(|row| row.to_string()).collect(),
            row_fields: None,
            focus_marker: "❯".to_string(),
            descriptions: Vec::new(),
            status_values: None,
            current_marker: "✔".to_string(),
            hint_above: false,
            focus,
            commit: RuntimeKey::Enter,
            apply: FakeApply::FromRow,
            truncated_tail: None,
            window: None,
            offset: 0,
            numbered: false,
            narrow: false,
            search_echo: false,
            search_text: None,
            field,
        }
    }

    /// 逐行归属不同字段的 picker(Codex 的 `/model` 弹层)。
    fn list_with_row_fields(
        title: &str,
        footer: &str,
        rows: &[(&str, RuntimeConfigField)],
        focus: usize,
        field: RuntimeConfigField,
    ) -> Self {
        Self {
            rows: rows.iter().map(|(row, _)| row.to_string()).collect(),
            row_fields: Some(rows.iter().map(|(_, field)| *field).collect()),
            ..Self::list(title, footer, &[], focus, field)
        }
    }

    fn session_only(
        title: &str,
        footer: &str,
        rows: &[&str],
        focus: usize,
        field: RuntimeConfigField,
        commit: RuntimeKey,
    ) -> Self {
        Self {
            commit,
            ..Self::list(title, footer, rows, focus, field)
        }
    }

    fn slider(title: &str, footer: &str, rows: &[&str], focus: usize) -> Self {
        Self {
            kind: PickerKind::Slider,
            title: title.to_string(),
            footer: footer.to_string(),
            hint: None,
            hidden: Vec::new(),
            hide_title: false,
            rows: rows.iter().map(|row| row.to_string()).collect(),
            row_fields: None,
            focus_marker: "❯".to_string(),
            descriptions: Vec::new(),
            status_values: None,
            current_marker: "✔".to_string(),
            hint_above: false,
            focus,
            commit: RuntimeKey::Char('s'),
            apply: FakeApply::FromRow,
            truncated_tail: None,
            window: None,
            offset: 0,
            numbered: false,
            narrow: false,
            search_echo: false,
            search_text: None,
            field: RuntimeConfigField::Thinking,
        }
    }

    fn options(title: &str, footer: &str, rows: &[&str], focus: usize) -> Self {
        Self {
            kind: PickerKind::Options,
            title: title.to_string(),
            footer: footer.to_string(),
            hint: None,
            hidden: Vec::new(),
            hide_title: false,
            rows: rows.iter().map(|row| row.to_string()).collect(),
            row_fields: None,
            focus_marker: "❯".to_string(),
            descriptions: Vec::new(),
            status_values: None,
            current_marker: "✔".to_string(),
            hint_above: false,
            focus,
            commit: RuntimeKey::Alt('s'),
            apply: FakeApply::FromRow,
            truncated_tail: None,
            window: None,
            offset: 0,
            numbered: false,
            narrow: false,
            search_echo: false,
            search_text: None,
            field: RuntimeConfigField::Thinking,
        }
    }

    fn with_apply(mut self, apply: FakeApply) -> Self {
        self.apply = apply;
        self
    }

    /// 不渲染标题行(标题不在屏上,焦点标记还在)。
    fn without_title(mut self) -> Self {
        self.hide_title = true;
        self
    }

    /// 行首编号(真实 Claude `/model` picker 的 `N.` 列)。
    fn numbered(mut self) -> Self {
        self.numbered = true;
        self
    }

    /// 按真实 53 列窄帧渲染(编号行 + 三行描述 + chrome + 两行页脚)。
    fn narrow_layout(mut self) -> Self {
        self.narrow = true;
        self.numbered = true;
        self
    }

    /// 过滤时回显搜索框(真实 Kimi 帧:`Search: <过滤词>`)。
    fn with_search_echo(mut self) -> Self {
        self.search_echo = true;
        self
    }

    /// 折叠区的行(下方「▼ N more」)。
    fn with_hidden(mut self, rows: &[&str]) -> Self {
        self.hidden = rows.iter().map(|row| row.to_string()).collect();
        self
    }

    /// 加一行提示(过滤时消失 —— 模拟搜索框替换提示行)。
    fn with_hint(mut self, hint: &str) -> Self {
        self.hint = Some(hint.to_string());
        self
    }

    /// 换掉焦点行标记 —— 模拟「这个版本的弹层用另一种焦点标记」
    /// (声明的标记认不出来,焦点行定位不了)。
    fn with_focus_marker(mut self, marker: &str) -> Self {
        self.focus_marker = marker.to_string();
        self
    }

    /// 提示行在标题**下面**(Kimi Code 2.4.0 实测布局)。
    fn with_hint_above(mut self) -> Self {
        self.hint_above = true;
        self
    }

    /// 换掉「当前值」标记(实测:Claude `✔`、Kimi `← current`)。
    fn with_current_marker(mut self, marker: &str) -> Self {
        self.current_marker = marker.to_string();
        self
    }

    /// 每个选项下面的说明行(实测 Kimi Code 2.5.0 的 `/permission`)。
    fn with_descriptions(mut self, descriptions: &[&str]) -> Self {
        self.descriptions = descriptions.iter().map(|text| text.to_string()).collect();
        self
    }

    /// 提交后写进状态栏的规范化值(与行标签不是同一个词)。
    fn with_status_values(mut self, values: &[&str]) -> Self {
        self.status_values = Some(values.iter().map(|text| text.to_string()).collect());
        self
    }

    /// 档位行在**窄终端**下被屏幕边缘截断(真机 2026-11-11 桌面验收
    /// run 0c32b1150cbd,52 列):`Off Low Medium [ High ] Xhi...`。
    ///
    /// `(可见选项数, 下一个选项保留的字符数)` —— 可见的选项照常渲染,
    /// 下一个选项只渲染**前 N 个字符 + `...`**(屏幕边缘就在那里),再往后
    /// 根本不在屏上。
    fn with_truncated_tail(mut self, visible: usize, keep: usize) -> Self {
        self.truncated_tail = Some((visible, keep));
        self
    }

    /// 列表视口只显示 n 行(滚动窗口;焦点移动时窗口跟随,模拟真实
    /// TUI 的滚动列表 —— 20 模型时标题会被挤出屏幕、目标行可能不在
    /// 首屏)。
    fn with_window(mut self, visible: usize) -> Self {
        self.window = Some(visible.max(1));
        self
    }

    /// 焦点移动后把滚动窗口收进 [focus-n+1, focus](真实 TUI 的滚动列表
    /// 始终让焦点行可见)。
    fn clamp_offset(&mut self) {
        let Some(n) = self.window else {
            return;
        };
        if self.focus < self.offset {
            self.offset = self.focus;
        }
        if self.focus >= self.offset + n {
            self.offset = self.focus + 1 - n;
        }
        self.offset = self.offset.min(self.rows.len().saturating_sub(n));
    }
}

// `FakePicker::list` 需要一个「整个 picker 属哪个字段」的字段 —— 用
// 独立字段承载,避免与逐行归属混在一起。
impl FakePicker {
    fn field_of(&self) -> RuntimeConfigField {
        self.field
    }
}

/// 假会话的「目录解析」形态(模拟生产 `PtyRuntimeSession` 的解析结果)。
///
/// 生产上目录解析只有两种结局:**解析到目标** 或 **失败**(库读不到 / 库
/// 损坏 / 别名不在库里)。失败必须 fail-closed(字段级
/// `agent_runtime_unsupported`,零写入)—— 绝不能退回「按 slug 模糊匹配」
/// 的旧口径,那会把模型切到**别的 provider** 的同名模型上。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FakeCatalog {
    /// **显式 legacy**:目录里有登记就用,没登记就「没有目录」(旧口径的
    /// 别名候选)。只给明确的 legacy / test / live 会话用。
    Legacy,
    /// 目录解析失败(库读不到 / 库损坏)。
    ResolutionFailed,
    /// 别名在目录里消失了(条目被删 / 模型被摘)。
    AliasMissing,
}

/// 假 TUI:按实测画面形态模拟四家的 picker / slider / 循环切换。
struct FakeTui {
    agent_id: String,
    /// 实例代号(同 agent 换实例时代号必须变)。
    generation: String,
    swapped_generation: Option<String>,
    status: AgentUiStatus,
    writes: Vec<RuntimeKey>,
    /// 打开过的字段(按顺序)—— 用来断言「模型 → 思考 → Permission」。
    opened: Vec<RuntimeConfigField>,
    /// 提交键被按下的次数( picker 开着时)—— 断言「没有提交」。
    commit_attempts: usize,
    input: String,
    picker: Option<FakePicker>,
    /// 命令 → picker(打开时克隆一份)。
    commands: Vec<(String, FakePicker)>,
    /// 当前值标记挂在哪一行。
    current_label: Option<String>,
    /// Shift+Tab / Tab 的权限循环。
    permission_cycle: Vec<String>,
    /// Ctrl+T 的思考档位循环。
    thinking_cycle: Vec<String>,
    /// 当前模型是否明确声明 variants；未声明时保持“未知不盲按”。
    thinking_variants_declared: bool,
    /// Ctrl+T 一律返回「未选」(原生异常形态):用于钉死生产只在
    /// 「当前确为有效集合末项」时才接受取消选择步,绝不把 None 当档位。
    thinking_unexpected_deselect: bool,
    /// 读屏恒超时(模拟单步超时)。
    hang: bool,
    /// 写入达到指定数量后读屏恒超时(模拟打开序列已完成、随后采样失败)。
    read_timeout_after_writes: Option<usize>,
    /// 读屏达到指定次数后恒超时(模拟有界等待期间的采样失败 / 身份观察
    /// 暂不可用 —— 只在 read_screen_within 计数,不按键)。
    read_timeout_after_reads: Option<usize>,
    /// 写入达到指定次数后,**读屏**恒返回瞬时不可用
    /// (`runtime_session_unavailable:*`)—— 与「画面不再变化」严格区分。
    read_error_after_writes: Option<usize>,
    /// 写入达到指定次数后,后续写入直接失败(不落 writes)。
    blocked_write_after: Option<usize>,
    /// read_screen_within 的累计读数(配合 `read_timeout_after_reads`)。
    read_count: usize,
    /// picker 打开后第 N 次按键时失步(picker 自己关掉)。
    desync_after: Option<usize>,
    /// picker 内容在第 N 次**弹层内**按键后整体下移一行(模拟 resize /
    /// 重排 —— 真机上终端高度变化后 TUI 会重新排版,弹层的行号变了)。
    ///
    /// 适配器必须在**新帧**里重新定位(标题 / 目标行),沿用旧行号会按到
    /// 别的行上。
    row_shift_after: Option<usize>,
    /// 已经发生过行位移(位移后**持续**生效 —— 真实重排是稳定的)。
    row_shifted: bool,
    /// slider 不响应左右键(模拟「调不动档位」)。
    freeze_slider: bool,
    keys_in_picker: usize,
    /// picker 开着时按 Enter 的次数。
    enter_in_picker: usize,
    /// 实例被换掉(前台身份变化)。
    swapped_agent: Option<String>,
    /// (写第几个键之后, 新代号)—— 同 agent 换实例。
    instance_swap: Option<(usize, String)>,
    /// 虚拟时钟基准(构造时取一次)。
    clock_base: Instant,
    /// 虚拟时钟偏移(确定性时限测试)。
    clock_offset: Duration,
    execution_deadline: Option<Instant>,
    write_domain: Option<std::sync::Arc<kaya_core::pty::pane_writer::PaneWriteDomain>>,
    /// 每写一个键推进的虚拟时间(确定性「字段预算用尽」测试)。
    advance_per_write: Duration,
    /// 写入被阻塞(模拟 PTY 卡住)。
    blocked_write: bool,
    /// 状态读被阻塞。
    blocked_status: bool,
    /// Escape 关不掉 picker(清理失败)。
    cleanup_ignored: bool,
    /// 过滤不生效(输入被回显但列表不变)。
    filter_noop: bool,
    /// 提交被忽略(picker 留在屏上 —— 「命令没被接受」)。
    ignore_commit: bool,
    /// Permission 直参异常地打开模态弹层。
    direct_permission_picker: bool,
    /// 重开 picker 时不恢复到「当前值」那一行(模拟陈旧的 picker)。
    stale_reopen: bool,
    /// 重开 picker 时把初始焦点放到指定行(模拟重开游标回到首行 / 另一位置)。
    reopen_focus: Option<usize>,
    /// 空闲画面上常驻的文字(模拟「目标文字还在屏上」)。
    sticky_text: Option<String>,
    /// 提交被忽略后,留在屏上的 picker 的页脚换成这个文案(模拟**文案
    /// 漂移**:声明的页脚串不再出现,但弹层还开着)。
    footer_drift: Option<String>,
    /// 重开 picker 时不渲染出可识别的区域(标题对不上)—— 模拟「重开
    /// 失败」:命令发出去了,但屏幕上没有那个控件。
    reopen_without_region: bool,
    /// 每个命令被打开过几次(判断是不是「重开」)。
    command_open_counts: HashMap<String, usize>,
    /// **不渲染**「当前值」标记(模拟「提交被接受但当前行没动」——
    /// 即没有生效证据)。
    no_current_marker: bool,
    /// `/plan off` 不被接受(状态栏仍是 plan)。
    ignore_plan_off: bool,
    /// 别名 → 目录目标(模拟「模型库是权威目录」)。
    ///
    /// 2026-10-30 最终评审 IMPORTANT 2:别名 ≠ 模型 id —— slug 可能带
    /// provider / 冲突后缀,同一模型 id 还可能跨 provider 重名。
    model_targets: HashMap<String, ModelTarget>,
    /// `/model <别名>` 直参 → 目录里的**完整行锚点**(实测 codex 用显示名
    /// 渲染当前模型,不是别名)。
    model_aliases: HashMap<String, String>,
    /// `/status` 的输出块**历史**(每次 `/status` 追加一块 —— 实测 codex
    /// 的 transcript 里旧块不会被改写,新块追加在后面)。
    ///
    /// 空 = 屏上没有状态块。
    status_blocks: Vec<FakeStatusBlock>,
    /// `/status` 是否**追加**新状态块(false = 陈旧证据形态:屏上只有变更前
    /// 那一块,新的还没渲染出来)。
    status_block_refreshes: bool,
    /// `/status` 块**延迟**渲染(实测 codex-cli 0.167.1 真机,controller run
    /// 08f237729e72:Enter 后第一帧只是菜单关闭 + 回显,完整状态块下一帧
    /// 才到)—— 值 = 命令之后第几次**读**才出现块(0 = 立即,与旧行为
    /// 一致)。
    status_block_delay: usize,
    /// 待渲染的 `/status` 块(剩余读数;None = 没有待渲染块)。
    status_block_pending: Option<usize>,
    /// **饱和屏**形态(0.167.1 真机,controller run 28c399c78ccf 实证):
    /// `/status` 块 + composer 占满整屏,屏上**只有最后一块**可见 ——
    /// 新块把旧块逐行滚出,「可见块数 / 字段值」都不变。渲染进行中
    /// (有待渲染块)时追加一行过渡标记,让「渲染活动」在纯文本帧上可见
    /// (真机上对应菜单关闭 / 逐行重画的过渡帧)。
    status_screen_saturated: bool,
    /// Enter 被吞形态(实测事故:命令菜单/别的组件消费了 Enter,正文没
    /// 提交):保留 composer 里的命令文本、不执行命令,画面加一行吞键
    /// 标记(模拟菜单关闭那一下的画面变化)。
    swallow_enter: bool,
    /// 吞键标记是否已画到屏上(swallow_enter 形态的一次性变化)。
    swallowed: bool,
    /// **真实 echo 生命周期**(0.167.1 真机,controller run 80e18607cd05
    /// 实证):Enter 被消费后,composer 里的命令文本**保留到响应 flush**
    /// 把它清掉(实测滞后 ≥240ms)——不是 Enter 落地即消失。fake 用
    /// `retained_echo` 建模:Enter 置真,块渲染(pending 归零)时清掉;
    /// stale(命令不渲染)则永远保留 → composer 持续持有命令 → 探测拒绝。
    retained_echo: bool,
    retained_command: String,
    /// `read_screen_within` 单次调用的内部轮询读数上界(1 = 读一次就
    /// 判定「无变化」;>1 模拟真实会话在单步时限内轮询直到画面变化)。
    /// 验证(press 读回)路径的延迟渲染测试用它桥接「pending 期间画面
    /// 静止」的真实静默窗口。
    status_poll_reads: usize,
    /// 当前模型可用的 reasoning 档位(实测 codex 拒绝其它档位时的
    /// `Available: low, medium, high, xhigh.`)。
    effort_levels: Vec<String>,
    /// `/status` 块是否展示 reasoning 后缀(false = 该版本不展示 → 只能
    /// 走 picker 兜底核验)。
    status_shows_reasoning: bool,
    /// `/status` 块的 reasoning 后缀**折行**到 `Model:` 行的下一行(0.167.1
    /// 真机窄终端实测,run 631e8e3a1829:`Model:` 行只有锚点,
    /// `(reasoning …, summaries auto)` 折到下一行 → 单行解析拿不到档位)。
    status_wrap_reasoning: bool,
    /// `/status` 块是否展示 `Permissions:` 段(false = 该版本不展示 →
    /// Permission 只能走 picker 兜底核验)。
    status_shows_permissions: bool,
    /// `Model provider:` 行的值(None = 该行缺失)。
    status_provider: Option<String>,
    /// transcript 正文(历史回放)—— **不是**证据,只用来验证「文字出现
    /// 不等于生效」。
    transcript: Vec<String>,
    /// picker 开着时**原样**渲染的画面(回归用:喂真机抓到的真实帧)。
    picker_literal: Option<String>,
    /// 真实帧从**第几次**打开 picker 起生效(None = 每次都生效)。
    ///
    /// 用于「第一次打开走可交互渲染、第二次打开喂真机抓到的真实帧」——
    /// 核验兜底路径不需要导航,可以直接喂真实帧。
    picker_literal_after_opens: Option<usize>,
    /// 已打开 picker 的次数。
    picker_open_count: usize,
    /// 目录解析的形态(模拟生产 `PtyRuntimeSession` 的解析结果)。
    catalog: FakeCatalog,
    /// `model_target` 返回的**会话层**错误(模拟生产读闸竞争 / 采样超时 /
    /// PTY 消失这类外层失败 —— 它们不是数据层结论)。
    model_target_session_error: Option<String>,
    /// 上一次读到的画面(真实会话同款:`read_screen_within` 只在画面
    /// **变化**时返回 Some;画面稳定不变 → 等到时限 → None)。
    ///
    /// 这条忠实度很关键(2026-10-30 最终评审 IMPORTANT 1):真实会话里
    /// 「画面没变」= 单步超时 = 固定失败码 —— 适配器若在拿到一帧**稳定**
    /// 画面后再去「观察一次」,就会把自己等超时。
    last_screen: Option<String>,
    /// 输入 slash 命令后渲染「/ 命令菜单」(实测 Kimi Code 2.5.3 真机帧,
    /// 2026-11-11):命令菜单里被键入的命令带高亮标记 `→`。
    ///
    /// 命令菜单是**重绘**出来的(旧帧是 composer 回显)—— 适配器开
    /// picker 的 Enter 必须基于**证明菜单**的那一帧。
    command_menu: bool,
    /// 「/ 命令菜单」在正文落地后**第几次交互**才被画出来(0 = 立刻)。
    ///
    /// 真机形态(2026-11-11 隔离探针):正文回显那一帧(旧帧)**没有**菜单,
    /// TUI 随后才把菜单重绘出来 —— 旧帧证明不了 Enter 会落在哪条命令上,
    /// 真机上正是这个「稍后」把基于旧帧的提交撞进写闸
    /// (`screen_changed_since_read`)。0 = 菜单与回显同一帧(旧 fixture)。
    menu_delay: usize,
    /// 正文落地后已经发生的交互次数(读或写)。
    interactions: usize,
    /// 弹层**分几帧**画(真机 2026-11-11 桌面验收 run 0c32b1150cbd,
    /// 52 列):标题/提示行先到,**选项行/档位行后到**。
    ///
    /// `picker_delay_frames` = 内容行在第几次渲染才出现(0 = 一次画完;
    /// `usize::MAX` = 永远不出现 —— 原生没画完)。
    picker_delay_frames: usize,
    /// 当前弹层已经渲染过几次(内部可变性:`render(&self)` 里要推进)。
    picker_renders: std::cell::Cell<usize>,
    /// 每次写入时**驱动上次读到的帧**(写前最后证据)。
    ///
    /// 生产写闸按「屏幕自上次**成功**读以来变了没有」比对 —— 这份记录
    /// 就是那条比对的输入:断言「某键是基于哪一帧发的」。
    writes_with_evidence: Vec<(RuntimeKey, String)>,
}

impl FakeTui {
    fn new(agent_id: &str, status: AgentUiStatus) -> Self {
        Self {
            agent_id: agent_id.to_string(),
            generation: "1:0".to_string(),
            swapped_generation: None,
            status,
            writes: Vec::new(),
            opened: Vec::new(),
            commit_attempts: 0,
            input: String::new(),
            picker: None,
            commands: Vec::new(),
            current_label: None,
            permission_cycle: Vec::new(),
            thinking_cycle: Vec::new(),
            thinking_variants_declared: false,
            thinking_unexpected_deselect: false,
            hang: false,
            read_timeout_after_writes: None,
            read_timeout_after_reads: None,
            read_error_after_writes: None,
            blocked_write_after: None,
            read_count: 0,
            desync_after: None,
            row_shift_after: None,
            row_shifted: false,
            freeze_slider: false,
            keys_in_picker: 0,
            enter_in_picker: 0,
            swapped_agent: None,
            instance_swap: None,
            clock_base: Instant::now(),
            clock_offset: Duration::ZERO,
            execution_deadline: None,
            write_domain: None,
            advance_per_write: Duration::ZERO,
            blocked_write: false,
            blocked_status: false,
            cleanup_ignored: false,
            filter_noop: false,
            ignore_commit: false,
            direct_permission_picker: false,
            stale_reopen: false,
            reopen_focus: None,
            sticky_text: None,
            footer_drift: None,
            reopen_without_region: false,
            command_open_counts: HashMap::new(),
            model_targets: HashMap::new(),
            model_aliases: HashMap::new(),
            status_blocks: Vec::new(),
            status_block_refreshes: true,
            status_block_delay: 0,
            status_block_pending: None,
            status_screen_saturated: false,
            swallow_enter: false,
            swallowed: false,
            retained_echo: false,
            retained_command: String::new(),
            status_poll_reads: 1,
            effort_levels: Vec::new(),
            status_shows_reasoning: true,
            status_wrap_reasoning: false,
            status_shows_permissions: true,
            status_provider: Some("mock".into()),
            transcript: Vec::new(),
            picker_literal: None,
            picker_literal_after_opens: None,
            picker_open_count: 0,
            catalog: FakeCatalog::Legacy,
            model_target_session_error: None,
            no_current_marker: false,
            ignore_plan_off: false,
            last_screen: None,
            command_menu: false,
            menu_delay: 0,
            interactions: 0,
            picker_delay_frames: 0,
            picker_renders: std::cell::Cell::new(0),
            writes_with_evidence: Vec::new(),
        }
    }

    fn command(mut self, command: &str, picker: FakePicker) -> Self {
        self.commands.push((command.to_string(), picker));
        self
    }

    /// **替换**某个命令的 picker(同名命令只留最后一个)。
    ///
    /// 用来在既有 fixture 上换掉某个弹层的形态(标题 / 行 / 焦点标记),
    /// 而不用把整个 fixture 复制一遍。
    fn replace_command(mut self, command: &str, picker: FakePicker) -> Self {
        self.commands.retain(|(name, _)| name != command);
        self.commands.push((command.to_string(), picker));
        self
    }

    fn permission_cycle(mut self, cycle: &[&str]) -> Self {
        self.permission_cycle = cycle.iter().map(|value| value.to_string()).collect();
        self
    }

    fn thinking_cycle(mut self, cycle: &[&str]) -> Self {
        self.thinking_cycle = cycle.iter().map(|value| value.to_string()).collect();
        self
    }

    fn declare_thinking_variants(mut self) -> Self {
        self.thinking_variants_declared = true;
        self
    }

    fn thinking_always_deselects(mut self) -> Self {
        self.thinking_unexpected_deselect = true;
        self
    }

    fn hang(mut self) -> Self {
        self.hang = true;
        self
    }

    fn read_timeout_after_writes(mut self, writes: usize) -> Self {
        self.read_timeout_after_writes = Some(writes);
        self
    }

    /// 读屏第 N 次后恒超时(模拟有界等待期间的采样失败 / 身份观察暂不可用)。
    fn read_timeout_after_reads(mut self, reads: usize) -> Self {
        self.read_timeout_after_reads = Some(reads);
        self
    }

    /// picker 内容在第 N 次**弹层内**按键后整体下移一行(resize / 重排)。
    fn with_row_shift_after(mut self, keys: usize) -> Self {
        self.row_shift_after = Some(keys);
        self
    }

    fn desync_after(mut self, keys: usize) -> Self {
        self.desync_after = Some(keys);
        self
    }

    fn freeze_slider(mut self) -> Self {
        self.freeze_slider = true;
        self
    }

    fn swap_agent(mut self, agent_id: &str) -> Self {
        self.swapped_agent = Some(agent_id.to_string());
        self
    }

    /// 同 agent 换实例:代号变(前台身份不变)。
    ///
    /// `after_writes` = 写第几个键之后换(模拟「执行到一半实例被换掉」)。
    fn swap_instance(mut self, after_writes: usize, generation: &str) -> Self {
        self.instance_swap = Some((after_writes, generation.to_string()));
        self
    }

    /// `/plan off` 不被接受(状态栏仍是 plan)。

    /// 提交被接受但**当前值标记不动**(没有生效证据)。
    fn no_current_marker(mut self) -> Self {
        self.no_current_marker = true;
        self
    }

    /// 预置「当前值」(行标签)—— 重开 picker 时焦点落在这一行
    /// (实测:重开时焦点落在当前档位那一行)。
    /// 写入 N 次之后,读屏恒返回瞬时不可用(模拟读闸竞争 / 采样超时)。
    fn fail_reads_after_writes(mut self, writes: usize) -> Self {
        self.read_error_after_writes = Some(writes);
        self
    }

    /// 写入 N 次之后,写入直接失败(不落 writes;模拟写域/PTY 瞬时拒绝)。
    fn block_writes_after(mut self, writes: usize) -> Self {
        self.blocked_write_after = Some(writes);
        self
    }

    fn with_current_label(mut self, label: &str) -> Self {
        self.current_label = Some(label.to_string());
        self
    }

    /// 预置状态栏里的 Permission 值(规范化值,不是行标签)。
    fn with_status_permission(mut self, value: &str) -> Self {
        self.status.permission = Some(value.to_string());
        self
    }

    /// 登记一个「别名 → 目录目标」映射(模拟模型库里的 provider × model)。
    fn with_model_target(mut self, alias: &str, target: ModelTarget) -> Self {
        self.model_targets.insert(alias.to_string(), target);
        self
    }

    /// 登记「别名 → 目录里的完整行锚点」(实测 codex 用显示名渲染模型)。
    fn with_model_alias(mut self, alias: &str, anchor: &str) -> Self {
        self.model_aliases
            .insert(alias.to_string(), anchor.to_string());
        self
    }

    /// 预置一块 `/status` 输出块(模型 = 当前模型,档位 = 当前档位)。
    fn with_status_block(mut self) -> Self {
        self.status_blocks.push(FakeStatusBlock {
            model: self.status.model.clone().unwrap_or_default(),
            provider: self.status_provider.clone(),
            reasoning: self.status_reasoning(),
            permissions: self.status_permissions(),
        });
        self
    }

    /// 声明当前模型**可用**的 reasoning 档位(实测 codex 拒绝其它档位时
    /// 的 `Available: low, medium, high, xhigh.`)。
    fn with_effort_levels(mut self, levels: &[&str]) -> Self {
        self.effort_levels = levels.iter().map(|level| level.to_string()).collect();
        self
    }

    /// `/status` **不展示** reasoning 后缀(该版本没有这个字段 → 核验
    /// 只能走 picker 兜底)。
    fn without_status_reasoning(mut self) -> Self {
        self.status_shows_reasoning = false;
        self
    }

    /// `/status` 块的 reasoning 后缀**折行**到 `Model:` 行的下一行
    /// (0.167.1 真机窄终端形态)。
    fn with_wrapped_status_reasoning(mut self) -> Self {
        self.status_wrap_reasoning = true;
        self
    }

    /// `/status` **不展示** `Permissions:` 段(该版本没有这个字段 →
    /// Permission 核验只能走 picker 兜底)。
    fn without_status_permissions(mut self) -> Self {
        self.status_shows_permissions = false;
        self
    }

    /// `/status` **不追加**新状态块(陈旧证据形态:屏上只有变更前那一块)。
    fn stale_status(mut self) -> Self {
        self.status_block_refreshes = false;
        self
    }

    /// `/status` 块**延迟** N 次读后渲染(0.167.1 真机形态:Enter 后第一帧
    /// 只是菜单关闭 + 回显,完整状态块下一帧才到)。
    fn with_delayed_status_block(mut self, delay: usize) -> Self {
        self.status_block_delay = delay;
        self
    }

    /// **饱和屏**形态(0.167.1 真机):屏上只有最后一块 `/status` 可见
    /// (块 + composer 占满整屏);渲染进行中追加过渡标记行。
    fn with_saturated_status_screen(mut self) -> Self {
        self.status_screen_saturated = true;
        self
    }

    /// Enter 被吞形态:保留 composer 命令文本、不执行命令(画面只有吞键
    /// 标记那一下变化)。
    fn with_swallowed_enter(mut self) -> Self {
        self.swallow_enter = true;
        self
    }

    /// `read_screen_within` 的单步内部轮询读数(模拟真实会话在单步时限
    /// 内轮询直到画面变化);默认 1(读一次即判定)。
    fn with_status_poll_reads(mut self, reads: usize) -> Self {
        self.status_poll_reads = reads.max(1);
        self
    }

    /// transcript 正文(历史回放)—— **不是**生效证据。
    fn transcript_line(mut self, line: &str) -> Self {
        self.transcript.push(line.to_string());
        self
    }

    /// transcript 正文(**动态**内容)—— **不是**生效证据。
    fn transcript_owned_line(mut self, line: String) -> Self {
        self.transcript.push(line);
        self
    }

    /// 追加一行 transcript 正文(可追加多行)。
    fn push_transcript(&mut self, line: &str) {
        self.transcript.push(line.to_string());
    }

    /// 打开「/ 命令菜单」形态(实测 Kimi Code:键入 slash 命令后 TUI 把
    /// 命令菜单**重绘**出来,被键入的命令带 `→` 高亮)。
    fn with_command_menu(mut self) -> Self {
        self.command_menu = true;
        self
    }

    /// 关掉「/ 命令菜单」形态(模拟该版本不画命令菜单 —— 证明不了焦点,
    /// 就不许发 Enter)。
    fn without_command_menu(mut self) -> Self {
        self.command_menu = false;
        self
    }

    /// 「/ 命令菜单」在正文落地后**第几次交互**才被画出来。
    ///
    /// 真机形态(2026-11-11 隔离探针):正文回显那一帧**没有**菜单,TUI
    /// 随后才重绘 —— 旧帧证明不了 Enter 会落在哪条命令上。
    fn with_menu_delay(mut self, delay: usize) -> Self {
        self.menu_delay = delay;
        self
    }

    /// 弹层**分几帧**画:内容行在第几次渲染才出现。
    ///
    /// 真机形态(2026-11-11 桌面验收 run 0c32b1150cbd,52 列):标题/提示行
    /// 先到,选项行/档位行后到。`usize::MAX` = 永远不出现(原生没画完)。
    fn with_picker_delay_frames(mut self, frames: usize) -> Self {
        self.picker_delay_frames = frames;
        self
    }

    /// picker 开着时**原样**渲染的画面(回归用:喂真机抓到的真实帧)。
    fn with_picker_literal(mut self, frame: &str) -> Self {
        self.picker_literal = Some(frame.to_string());
        self
    }

    /// 真实帧从**第几次**打开 picker 起生效。
    fn with_picker_literal_after_opens(mut self, opens: usize) -> Self {
        self.picker_literal_after_opens = Some(opens);
        self
    }

    /// 设定目录解析的形态(见 [`FakeCatalog`]):默认 `Legacy`。
    fn with_catalog(mut self, catalog: FakeCatalog) -> Self {
        self.catalog = catalog;
        self
    }

    /// `model_target` 返回会话层错误(生产 `runtime_session_unavailable:*` /
    /// `runtime_session_gone:*` 等外层失败)。
    fn with_model_target_session_error(mut self, message: &str) -> Self {
        self.model_target_session_error = Some(message.to_string());
        self
    }

    /// 每写一个键推进虚拟时钟(确定性「字段预算用尽」测试)。
    fn advance_per_write(mut self, delta: Duration) -> Self {
        self.advance_per_write = delta;
        self
    }

    fn blocked_write(mut self) -> Self {
        self.blocked_write = true;
        self
    }

    fn blocked_status(mut self) -> Self {
        self.blocked_status = true;
        self
    }

    fn cleanup_ignored(mut self) -> Self {
        self.cleanup_ignored = true;
        self
    }

    fn filter_noop(mut self) -> Self {
        self.filter_noop = true;
        self
    }

    /// 提交被忽略(picker 留在屏上)。
    fn ignore_commit(mut self) -> Self {
        self.ignore_commit = true;
        self
    }

    fn direct_permission_opens_picker(mut self) -> Self {
        self.direct_permission_picker = true;
        self
    }

    /// 重开 picker 时不恢复到「当前值」那一行。
    fn stale_reopen(mut self) -> Self {
        self.stale_reopen = true;
        self
    }

    /// 重开 picker 时将初始焦点放到指定行(0 起),核验须自行滚动定位。
    fn with_reopen_focus(mut self, focus: usize) -> Self {
        self.reopen_focus = Some(focus);
        self
    }

    fn sticky_text(mut self, text: &str) -> Self {
        self.sticky_text = Some(text.to_string());
        self
    }

    /// 提交被忽略后,留在屏上的 picker 的页脚换成别的文案(文案漂移)。
    fn footer_drift(mut self, footer: &str) -> Self {
        self.footer_drift = Some(footer.to_string());
        self
    }

    /// 重开 picker 时渲染不出可识别的区域(标题对不上)。
    fn reopen_without_region(mut self) -> Self {
        self.reopen_without_region = true;
        self
    }

    /// 渲染当前画面。
    /// picker 是否还开着(测试用:证明没有留下没人管的 slider)。
    fn picker_open(&self) -> bool {
        self.picker.is_some()
    }

    fn render(&self) -> String {
        if let Some(literal) = &self.picker_literal {
            let ready = self
                .picker_literal_after_opens
                .map_or(true, |opens| self.picker_open_count >= opens);
            if self.picker.is_some() && ready {
                // 原样渲染真实抓到的帧(回归用:核验逻辑必须能吃真机形态)。
                return literal.clone();
            }
        }
        match &self.picker {
            Some(picker) => {
                // 弹层分几帧画:内容行还没到的那几帧只画标题/提示行。
                let renders = self.picker_renders.get();
                self.picker_renders.set(renders + 1);
                let staged = self.picker_delay_frames > renders;
                match picker.kind {
                    PickerKind::List => self.render_list(picker, staged),
                    PickerKind::Slider => self.render_slider(picker),
                    PickerKind::Options => self.render_options(picker, staged),
                }
            }
            None => self.render_idle(),
        }
    }

    /// 「/ 命令菜单」在正文落地后**第几次交互**才被画出来(真机:稍后)。
    ///
    /// 计数只在「composer 里正躺着一条 slash 命令」时前进 —— 那是命令
    /// 菜单等待被画出来的那段时间。
    fn tick_interaction(&mut self) {
        if self.input.starts_with('/') {
            self.interactions += 1;
        }
    }

    /// 空闲画面。
    ///
    /// **含 composer 回显**(真实 TUI 的输入行会显示已键入的字符)——
    /// 这一条是「画面变化」判定的关键:键入 `/model` 之后画面**确实变了**,
    /// 真实会话的 `read_screen_within` 才会返回 Some。少了它,假会话就
    /// 会把「键入命令」误判成「画面没变」(= 单步超时)。
    ///
    /// 回显行刻意**不带** `❯`(Claude 的 composer 提示符就是 `❯` ——
    /// 带上会让「行首焦点标记」把 composer 误判成 picker 的焦点行)。
    fn render_idle(&self) -> String {
        let mut parts = Vec::new();
        if let Some(model) = &self.status.model {
            parts.push(format!("model: {model}"));
        }
        if let Some(thinking) = &self.status.thinking {
            parts.push(format!("thinking: {thinking}"));
        }
        if let Some(permission) = &self.status.permission {
            parts.push(format!("permission: {permission}"));
        }
        if let Some(sticky) = &self.sticky_text {
            parts.push(sticky.clone());
        }
        let mut screen = format!("  agent ready\n  {}\n", parts.join(" · "));
        for line in &self.transcript {
            screen.push_str(line);
            screen.push('\n');
        }
        // `/status` 块**逐块追加**(实测 codex 的 transcript:旧块不被改写,
        // 每次 `/status` 追加一块新的)。**饱和屏**形态(0.167.1 真机)下
        // 只有最后一块可见:新块把旧块逐行滚出,可见块数与字段值都不变。
        let visible_blocks: &[FakeStatusBlock] = if self.status_screen_saturated {
            self.status_blocks
                .last()
                .map(std::slice::from_ref)
                .unwrap_or(&[])
        } else {
            &self.status_blocks
        };
        for block in visible_blocks {
            // 实测 codex-cli 0.166.0 的 `/status` 块:回显行 + 标题 +
            // `Model:` / `Model provider:` 两行。
            screen.push_str("\n/status\n\n  >_ OpenAI Codex (v0.166.0)\n\n");
            if self.status_wrap_reasoning {
                // 0.167.1 真机窄终端:`Model:` 行只有锚点,`(reasoning …)`
                // 折到下一行(run 631e8e3a1829 实测)。
                screen.push_str(&format!("  Model:               {}\n", block.model));
                if let Some(level) = &block.reasoning {
                    screen.push_str(&format!(
                        "                       (reasoning {level}, summaries auto)\n"
                    ));
                }
            } else {
                let reasoning = match &block.reasoning {
                    Some(level) => format!(" (reasoning {level}, summaries auto)"),
                    None => String::new(),
                };
                screen.push_str(&format!(
                    "  Model:               {}{reasoning}\n",
                    block.model
                ));
            }
            if let Some(provider) = &block.provider {
                screen.push_str(&format!("  Model provider:      {provider}\n"));
            }
            // `Permissions:` 行(实测 codex-cli 0.166.0:权限段跟在 provider
            // 之后,形态是 `<profile 展示名> (<审批策略展示名>)`)。
            if let Some(permissions) = &block.permissions {
                screen.push_str(&format!("  Permissions:         {permissions}\n"));
            }
        }
        // 饱和屏的**渲染过渡帧**(0.167.1 真机:块是分帧重画的,渲染
        // 彻底结束前画面与最终帧不同)—— 让「命令后的渲染活动」在纯文本
        // 帧上可见;渲染结束后(待渲染块清零)标记消失,最终帧与旧块
        // 逐字一致(字段值没变的新块形态)。
        if self.status_screen_saturated && self.status_block_pending.is_some() {
            screen.push_str("  · rendering status\n");
        }
        // Enter 被吞的一次性画面变化(菜单关闭那一帧的模拟)。
        if self.swallowed {
            screen.push_str("  ! enter swallowed\n");
        }
        if !self.input.is_empty() {
            screen.push_str(&format!("  > {}\n", self.input));
        } else if self.retained_echo {
            // Enter 已消费、响应 flush 未到:composer 仍显示命令文本
            // (0.167.1 真机实测,controller run 80e18607cd05)。
            screen.push_str(&format!("  > {}\n", self.retained_command));
        }
        // 「/ 命令菜单」(实测 Kimi Code 2.5.3):键入 slash 命令后 TUI 把
        // 命令菜单**重绘**出来 —— 菜单里被键入的命令带 `→` 高亮。
        //
        // `menu_delay` = 菜单在正文落地后的第几次交互才被画出来(真机:
        // 菜单是**稍后**重绘的,正文回显那一帧没有菜单)。
        if self.command_menu
            && self.input.starts_with('/')
            && (self.menu_delay == 0 || self.interactions >= self.menu_delay)
        {
            let command = self.input.trim_start_matches('/');
            let known = self
                .commands
                .iter()
                .any(|(name, _)| name.trim() == self.input.trim());
            if known && !command.is_empty() {
                screen.push_str(&format!("   → {command}\n"));
            }
        }
        screen
    }

    /// 当前状态栏里的 reasoning 档位(None = 该版本的 `/status` 不展示)。
    fn status_reasoning(&self) -> Option<String> {
        if !self.status_shows_reasoning {
            return None;
        }
        self.status.thinking.clone()
    }

    /// `/status` 块里的 `Permissions:` 值(None = 该版本不展示权限段)。
    fn status_permissions(&self) -> Option<String> {
        if !self.status_shows_permissions {
            return None;
        }
        self.status.permission.clone()
    }

    fn render_list(&self, picker: &FakePicker, staged: bool) -> String {
        if picker.narrow {
            return self.render_narrow_list(picker, staged);
        }
        let mut out = String::new();
        // transcript 在 picker **上方**(实测 codex 0.166.0:转写在上、
        // picker 弹层在下)—— 屏上因此可能同时留着「旧 picker 渲染」与
        // 「本次 picker 弹层」,核验必须只认后者。
        for line in &self.transcript {
            out.push_str(line);
            out.push('\n');
        }
        // resize / 重排:弹层整体下移一行(真机:终端高度变化后 TUI 重排)。
        if self.row_shifted {
            out.push('\n');
        }
        if !picker.hide_title {
            out.push_str(&format!("  {}\n", picker.title));
        }
        if picker.hint_above {
            // Kimi 实测:提示行(页脚文案)紧跟在标题**下面**,列表在它之后。
            out.push_str(&format!("  {}\n", picker.footer));
        }
        if let Some(hint) = &picker.hint {
            out.push_str(&format!("  {hint}\n"));
        }
        // 内容行还没画出来的那几帧(真机:标题/提示行先到)→ 只有区域,没有行。
        if staged {
            return out;
        }
        if picker.search_echo {
            if let Some(text) = &picker.search_text {
                out.push_str(&format!("  Search: {text}\n"));
            }
        }
        let (visible_start, visible_end) = match picker.window {
            Some(n) => {
                let start = picker.offset.min(picker.rows.len());
                (start, (start + n).min(picker.rows.len()))
            }
            None => (0, picker.rows.len()),
        };
        for (index, row) in picker.rows.iter().enumerate() {
            if index < visible_start || index >= visible_end {
                continue;
            }
            let focused = index == picker.focus;
            let current =
                if !self.no_current_marker && self.current_label.as_deref() == Some(row.as_str()) {
                    format!(" {}", picker.current_marker)
                } else {
                    String::new()
                };
            if picker.hint_above {
                // Kimi 实测缩进:普通行 5 列起,焦点行「   ❯ 」之后也是
                // 5 列起(内容列一致 —— 适配器按内容列区分「结果行」与
                // 标题 / 提示行)。
                if focused {
                    out.push_str(&format!("   {} {row}{current}\n", picker.focus_marker));
                } else {
                    out.push_str(&format!("     {row}{current}\n"));
                }
            } else {
                let marker = if focused {
                    picker.focus_marker.as_str()
                } else {
                    " "
                };
                if picker.numbered {
                    // 真实 Claude `/model` picker:行首编号 + `N.` 列(标签
                    // 统一从第 8 列开始)。
                    out.push_str(&format!("  {marker} {:>2}. {row}{current}\n", index + 1));
                } else {
                    out.push_str(&format!("{marker} {row}{current}\n"));
                }
            }
            // 选项下面的说明行(实测 Kimi Code 2.5.0 的 `/permission`):
            // **不参与焦点导航**(实测 ↓ 只在选项之间移动),但它确实在
            // picker 区域里 —— 区域发现必须能把它算进去。
            if let Some(description) = picker.descriptions.get(index) {
                out.push_str(&format!("     {description}\n"));
            }
        }
        if !picker.hidden.is_empty() {
            out.push_str(&format!("  ▼ {} more\n", picker.hidden.len()));
        }
        if picker.hint_above {
            // Kimi 实测:弹层底部是一整行分隔线。
            out.push_str(&format!("  {}\n", "─".repeat(40)));
        } else {
            out.push_str(&format!("  {}\n", picker.footer));
        }
        out
    }

    /// 真实 53 列窄帧(2026-11-17 run 753a3ab7f158 的结构):编号行 +
    /// 描述折成三行(描述列 35)+ 列表与页脚之间的 chrome + 折成两行的页脚。
    ///
    /// 标题不在屏上由 `.without_title()` 表达(真实帧里标题被挤出)。
    fn render_narrow_list(&self, picker: &FakePicker, staged: bool) -> String {
        if staged {
            return String::new();
        }
        let mut out = String::new();
        let visible = picker.window.unwrap_or(picker.rows.len());
        let start = picker.offset.min(picker.rows.len());
        let end = (start + visible).min(picker.rows.len());
        for (index, row) in picker.rows.iter().enumerate() {
            if index < start || index >= end {
                continue;
            }
            let focused = index == picker.focus;
            let marker = if focused {
                picker.focus_marker.as_str()
            } else {
                " "
            };
            let current =
                if !self.no_current_marker && self.current_label.as_deref() == Some(row.as_str()) {
                    format!(" {}", picker.current_marker)
                } else {
                    String::new()
                };
            // 描述列固定 35:标签只能用「编号前缀之后到第 35 列」的宽度,
            // 超出的部分用 `…` 截断(两位编号的行同样对齐到 35)。
            let prefix = format!("  {marker} {:>2}.  ", index + 1);
            // 真实帧里截断标签后面仍留 ≥2 个空格再到描述列 35 —— 截断宽度
            // 要预留这段间隔。
            let avail =
                35usize.saturating_sub(prefix.chars().count() + current.chars().count() + 2);
            let label: String = if row.chars().count() > avail {
                let mut truncated: String = row.chars().take(avail.saturating_sub(1)).collect();
                truncated.push('…');
                truncated
            } else {
                row.clone()
            };
            let mut head = format!("{prefix}{label}{current}");
            let width = head.chars().count();
            if width < 35 {
                head.push_str(&" ".repeat(35 - width));
            }
            out.push_str(&head);
            out.push_str("Custom model ·\n");
            out.push_str(&format!("{}configured by\n", " ".repeat(35)));
            out.push_str(&format!("{}kaya\n", " ".repeat(35)));
        }
        if end < picker.rows.len() {
            let remaining = picker.rows.len() - end;
            // 真实 TUI:1 个隐藏行用单数 `model`。
            let word = if remaining == 1 { "model" } else { "models" };
            out.push_str(&format!("     … +{remaining} {word}\n"));
        }
        // 列表与页脚之间已证明的 picker chrome(真实帧顺序)。
        out.push('\n');
        out.push_str("  ◐ Medium effort ←/→ to adjust\n");
        out.push('\n');
        // 折成两行的模型专属页脚(53 列)。
        out.push_str("  Enter to set as default · s to use this session\n");
        out.push_str("  only · Esc to cancel\n");
        out
    }

    /// 单行档位(Kimi `/effort`):当前档位在方括号里。
    fn render_options(&self, picker: &FakePicker, staged: bool) -> String {
        // resize / 重排:弹层整体下移一行。
        let mut out = String::new();
        if self.row_shifted {
            out.push('\n');
        }
        out.push_str(&format!("  {}\n", picker.title));
        if picker.hint_above {
            out.push_str(&format!("  {}\n", picker.footer));
        }
        // 内容行(档位行)还没画出来的那几帧 → 只有区域,没有档位。
        if staged {
            return out;
        }
        let mut line = String::new();
        for (index, option) in picker.rows.iter().enumerate() {
            if index > 0 {
                line.push_str("      ");
            }
            // 屏幕边缘:可见选项之后的那一个只画前 N 个字符 + `...`
            // (真机 52 列:`Off Low Medium [ High ] Xhi...`)。
            if let Some((visible, keep)) = picker.truncated_tail {
                if index == visible {
                    let stem: String = option.chars().take(keep).collect();
                    if index == picker.focus {
                        // 真机(2026-11-11 桌面验收 run 8ce5410e3a4c,52 列):
                        // 焦点落在**被截断**的那一档时,右括号被屏幕边缘
                        // 切掉 —— 渲染成 `[ Xhi...`(没有闭合的 `]`)。
                        line.push_str(&format!("[ {stem}..."));
                    } else {
                        line.push_str(&format!("{stem}..."));
                    }
                    break;
                }
            }
            if index == picker.focus {
                line.push_str(&format!("[ {option} ]"));
            } else {
                line.push_str(option);
            }
        }
        out.push_str(&format!("  {line}\n"));
        if picker.hint_above {
            out.push_str(&format!("  {}\n", "─".repeat(40)));
        } else {
            out.push_str(&format!("  {}\n", picker.footer));
        }
        out
    }

    /// slider 画面:刻度行的 `▲` 落在当前档位上方,档位名在下一行。
    fn render_slider(&self, picker: &FakePicker) -> String {
        let mut labels = String::new();
        let mut ruler = String::new();
        for (index, level) in picker.rows.iter().enumerate() {
            let start = index * 12;
            while labels.chars().count() < start {
                labels.push(' ');
            }
            labels.push_str(level);
            while ruler.chars().count() < start {
                ruler.push('─');
            }
            if index == picker.focus {
                ruler.push('▲');
            } else {
                ruler.push('─');
            }
        }
        // resize / 重排:弹层整体下移一行。
        let shift = if self.row_shifted { "\n" } else { "" };
        format!(
            "{shift}  {title}\n\n  {ruler}\n  {labels}\n\n  {footer}\n",
            title = picker.title,
            ruler = ruler,
            labels = labels,
            footer = picker.footer
        )
    }

    fn write_key(&mut self, key: RuntimeKey) {
        // 写前最后证据:驱动上次**成功**读到的帧(生产写闸比对的输入)。
        self.writes_with_evidence
            .push((key.clone(), self.last_screen.clone().unwrap_or_default()));
        self.writes.push(key.clone());
        self.clock_offset += self.advance_per_write;
        // 正文落地后,「读或写」都算一次交互 —— 命令菜单在第几次交互才
        // 被画出来由 `menu_delay` 决定(真机:菜单是**稍后**重绘的)。
        self.tick_interaction();
        // 执行到一半实例被换掉(同 agent,代号变)。
        if let Some((after, generation)) = self.instance_swap.clone() {
            if self.writes.len() >= after {
                self.swapped_generation = Some(generation);
            }
        }
        if self.picker.is_some() {
            self.keys_in_picker += 1;
            // resize / 重排:弹层内容整体下移一行(下一帧生效)。
            if let Some(limit) = self.row_shift_after {
                if self.keys_in_picker >= limit {
                    self.row_shifted = true;
                }
            }
            if let Some(limit) = self.desync_after {
                if self.keys_in_picker >= limit {
                    // 失步:picker 自己关掉了(焦点标记消失)。
                    self.picker = None;
                    return;
                }
            }
            self.picker_key(key);
        } else {
            self.idle_key(key);
        }
    }

    fn picker_key(&mut self, key: RuntimeKey) {
        let Some(mut picker) = self.picker.take() else {
            return;
        };
        match key {
            RuntimeKey::Down => {
                if picker.focus + 1 < picker.rows.len() {
                    picker.focus += 1;
                }
                picker.clamp_offset();
            }
            RuntimeKey::Up => {
                picker.focus = picker.focus.saturating_sub(1);
                picker.clamp_offset();
            }
            RuntimeKey::Text(filter) => {
                picker.search_text = Some(filter.clone());
                if self.filter_noop {
                    // 过滤没生效:输入被回显,但列表不变(picker 照旧开着)。
                    self.picker = Some(picker);
                    return;
                }
                // 过滤:可见行 + 折叠行一起过滤,命中的成为可见行;一个都不
                // 匹配 → 列表清空(真实 picker 就是这样)。
                let needle = filter.to_lowercase();
                let mut all = picker.rows.clone();
                all.extend(picker.hidden.iter().cloned());
                let filtered: Vec<String> = all
                    .into_iter()
                    .filter(|row| row.to_lowercase().contains(&needle))
                    .collect();
                picker.rows = filtered;
                picker.hidden = Vec::new();
                picker.focus = 0;
                picker.offset = 0;
                // 提示行被输入框替换(消失)——「有任何一行消失」的旧判据
                // 会被这个回显骗过。
                picker.hint = None;
            }
            RuntimeKey::Left => {
                if !self.freeze_slider {
                    picker.focus = picker.focus.saturating_sub(1);
                }
            }
            RuntimeKey::Right => {
                if !self.freeze_slider && picker.focus + 1 < picker.rows.len() {
                    picker.focus += 1;
                }
            }
            RuntimeKey::Enter | RuntimeKey::Char(_) | RuntimeKey::Alt(_) => {
                if key == picker.commit {
                    self.commit_attempts += 1;
                    if self.ignore_commit {
                        // 提交被忽略:什么都没变(状态栏不变、当前标记不动)。
                        // 留在屏上的 picker 的页脚可以漂移(文案变化)。
                        if let Some(drift) = self.footer_drift.take() {
                            picker.footer = drift;
                        }
                        self.picker = Some(picker);
                        return;
                    }
                    let label = picker.rows.get(picker.focus).cloned().unwrap_or_default();
                    let field = picker
                        .row_fields
                        .as_ref()
                        .and_then(|fields| fields.get(picker.focus).copied())
                        .unwrap_or_else(|| picker.field_of());
                    self.current_label = Some(label.clone());
                    // 状态栏拿到的**不是**行标签本身,而是规范化值
                    // (实测:行标签 `Always Ask` ↔ 状态栏 `manual`)。
                    let value = picker
                        .status_values
                        .as_ref()
                        .and_then(|values| values.get(picker.focus).cloned())
                        .unwrap_or(label);
                    match &picker.apply {
                        FakeApply::FromRow => self.set_field(field, value),
                        FakeApply::None => {}
                    }
                    // 提交后 picker 关闭(实测四家都是提交即关)。
                    return;
                }
                if key == RuntimeKey::Enter {
                    // picker 开着时按了 Enter —— 提交键不是 Enter 的 picker
                    // 里,这属于「用 Enter 提交」(Claude 的默认值写入路径)。
                    self.enter_in_picker += 1;
                }
            }
            RuntimeKey::Escape => {
                if self.cleanup_ignored {
                    // Escape 不关 picker(清理失败)。
                    self.picker = Some(picker);
                    return;
                }
                // 关闭 picker。
                return;
            }
            _ => {}
        }
        self.picker = Some(picker);
    }

    fn set_field(&mut self, field: RuntimeConfigField, value: String) {
        match field {
            RuntimeConfigField::Model => self.status.model = Some(value),
            RuntimeConfigField::Thinking => self.status.thinking = Some(value),
            RuntimeConfigField::Permission => self.status.permission = Some(value),
        }
    }

    fn idle_key(&mut self, key: RuntimeKey) {
        match key {
            RuntimeKey::Text(text) => {
                self.input.push_str(&text);
                // 正文落地:交互计数从头开始(菜单在正文之后的第几次交互
                // 才被画出来)。
                self.interactions = 0;
            }
            RuntimeKey::Enter => {
                if self.swallow_enter {
                    // Enter 被吞:正文留在 composer 里,命令不执行;画面
                    // 出现一次性变化(吞键标记),模拟菜单关闭那一帧。
                    self.swallowed = true;
                } else {
                    let command = std::mem::take(&mut self.input);
                    let command = command.trim();
                    if command == "/status" {
                        // 真实 echo 生命周期:Enter 被消费后 composer 文本
                        // 保留到响应 flush 清掉(retained_echo,渲染时清除);
                        // 块按 delay 在第 N 次读后渲染(0 = 下一次读)。
                        self.retained_echo = true;
                        self.retained_command = command.to_string();
                        self.status_block_pending = if self.status_block_refreshes {
                            Some(self.status_block_delay)
                        } else {
                            // stale:命令不渲染 → echo 永远保留(composer
                            // 持续持有命令,与真机被吞/无响应形态一致)。
                            None
                        };
                    } else {
                        self.run_command(command);
                    }
                }
            }
            RuntimeKey::Escape => self.input.clear(),
            RuntimeKey::BackTab | RuntimeKey::Tab if !self.permission_cycle.is_empty() => {
                let current = self.status.permission.clone().unwrap_or_default();
                self.status.permission = Some(next_in_cycle(&self.permission_cycle, &current));
                self.opened.push(RuntimeConfigField::Permission);
            }
            RuntimeKey::Ctrl('t') if !self.thinking_cycle.is_empty() => {
                let mut cycle = self.thinking_cycle.clone();
                if self.thinking_variants_declared {
                    cycle.sort();
                }
                // 真机环(2026-11-12 run 1f7f006df641 pane A 字节证据):
                // Ctrl+T 从未选 → 首项;末项 → **取消选择**(variant 段被
                // 空格擦除、状态行整行重绘,不是转回首项);其余 → 下一项。
                self.status.thinking = if self.thinking_unexpected_deselect {
                    None
                } else {
                    match self.status.thinking.take() {
                        None => Some(cycle.first().cloned().unwrap_or_default()),
                        Some(current) if cycle.last() == Some(&current) => None,
                        Some(current) => Some(next_in_cycle(&cycle, &current)),
                    }
                };
                self.opened.push(RuntimeConfigField::Thinking);
            }
            _ => {}
        }
    }

    /// 追加一块 `/status` 输出块(按**当前**模型与档位渲染)。
    fn append_status_block(&mut self) {
        // 块渲染 = 响应 flush 落地 → composer 里保留的命令文本被清掉。
        self.retained_echo = false;
        self.status_blocks.push(FakeStatusBlock {
            model: self.status.model.clone().unwrap_or_default(),
            provider: self.status_provider.clone(),
            reasoning: self.status_reasoning(),
            permissions: self.status_permissions(),
        });
    }

    fn run_command(&mut self, command: &str) {
        // `/status`:追加一块输出块(按**当前**模型与档位渲染)—— 新鲜证据
        // 的来源(旧块不被改写)。延迟渲染形态下先登记,块在之后的第 N 次
        // 读才出现(见 `status_block_delay`)。
        if command == "/status" {
            if self.status_block_refreshes {
                if self.status_block_delay == 0 {
                    self.append_status_block();
                } else {
                    self.status_block_pending = Some(self.status_block_delay);
                }
            }
            return;
        }
        // `/model --reasoning=<档位>` 直参(实测 codex-cli 0.166.0):**只**
        // 改 reasoning effort,模型不变。当前模型不支持的档位 → codex
        // 自己拒(原生文案),档位不变。
        if let Some(level) = command.strip_prefix("/model --reasoning=") {
            let level = level.trim();
            if self.effort_levels.is_empty() || self.effort_levels.iter().any(|l| l == level) {
                self.status.thinking = Some(level.to_string());
                // 重开 picker 时这一行带「当前」标记。
                self.current_label = Some(level.to_string());
            } else {
                // 实测原生文案:
                // `■ Reasoning level 'minimal' is unavailable for kaya/live-a.
                //   Available: low, medium, high, xhigh.`
                let available = self.effort_levels.join(", ");
                self.transcript.push(format!(
                    "■ Reasoning level '{level}' is unavailable for kaya/live-a. Available: {available}."
                ));
            }
            return;
        }
        if self.direct_permission_picker
            && matches!(
                command,
                "/permissions :read-only" | "/permissions :workspace --reviewer=user"
            )
        {
            self.picker = Some(
                FakePicker::list(
                    "Update Model Permissions",
                    CODEX_PERMISSION_FOOTER,
                    CODEX_PERMISSION_ROWS,
                    0,
                    RuntimeConfigField::Permission,
                )
                .with_focus_marker("›")
                .with_current_marker("(current)"),
            );
            self.opened.push(RuntimeConfigField::Permission);
            self.picker_open_count += 1;
            return;
        }
        // `/permissions` 的闭集直参走 thread-scoped 更新，不写全局 reviewer。
        match command {
            "/permissions :read-only" => {
                if !self.ignore_commit {
                    self.status.permission = Some(CODEX_PERMISSION_READ_ONLY_STATUS.into());
                    self.current_label = Some(CODEX_PERMISSION_ROWS[3].into());
                    self.opened.push(RuntimeConfigField::Permission);
                }
                return;
            }
            "/permissions :workspace --reviewer=user" => {
                if !self.ignore_commit {
                    self.status.permission = Some(CODEX_PERMISSION_AUTO_STATUS.into());
                    self.current_label = Some(CODEX_PERMISSION_ROWS[0].into());
                    self.opened.push(RuntimeConfigField::Permission);
                }
                return;
            }
            _ => {}
        }
        // `/model <别名>` 直参(实测 codex-cli 0.166.0):别名 → 目录锚点。
        if let Some(alias) = command.strip_prefix("/model ") {
            if let Some(anchor) = self.model_aliases.get(alias).cloned() {
                self.status.model = Some(anchor.clone());
                // 重开 picker 时这一行带「当前」标记。
                self.current_label = Some(anchor);
            }
            return;
        }
        if command == "/plan on" {
            self.status.permission = Some("plan".into());
            self.opened.push(RuntimeConfigField::Permission);
            return;
        }
        if command == "/plan off" {
            if self.ignore_plan_off {
                // 命令没被接受:状态栏仍是 plan。
                return;
            }
            // Plan 关掉 → 回到默认的「Always Ask」(实测 Kimi 的 Plan 是
            // 独立开关,关掉后 permission 回到常规模式)。
            self.status.permission = Some("manual".into());
            self.opened.push(RuntimeConfigField::Permission);
            return;
        }
        let Some((_, picker)) = self.commands.iter().find(|(name, _)| name == command) else {
            return;
        };
        let mut picker = picker.clone();
        // 重开计数:第 2 次及以后算「重开」。
        let opened = self
            .command_open_counts
            .entry(command.to_string())
            .or_insert(0);
        *opened += 1;
        let is_reopen = *opened > 1;
        if self.reopen_without_region && is_reopen {
            // 重开失败:命令发出去了,但屏幕上没有那个控件(标题对不上)。
            picker.title = "Thinking level".to_string();
        }
        if is_reopen {
            if let Some(focus) = self.reopen_focus {
                picker.focus = focus.min(picker.rows.len().saturating_sub(1));
                picker.clamp_offset();
            }
        }
        // 重开时焦点落在「当前值」那一行(实测:重开 picker 时当前模型带 ✔)。
        if !self.stale_reopen && !(is_reopen && self.reopen_focus.is_some()) {
            if let Some(current) = &self.current_label {
                // 当前行若在折叠区 → 把它挪到可见区(真实 picker 重开会
                // 滚到 / 露出当前模型那一行)。少了这一步,「核验时重开
                // picker」根本看不到刚选中的那一行。
                if let Some(index) = picker.hidden.iter().position(|row| row == current) {
                    let row = picker.hidden.remove(index);
                    picker.rows.push(row);
                }
                if let Some(index) = picker.rows.iter().position(|row| row == current) {
                    picker.focus = index;
                    // 真实 picker 重开会把当前行滚进可见区。
                    picker.clamp_offset();
                }
            }
        }
        picker.focus = picker.focus.min(picker.rows.len().saturating_sub(1));
        self.opened.push(picker.field_of());
        self.picker = Some(picker);
        // 新弹层从第一帧重新画(真机:重开 picker 同样是分几帧画)。
        self.picker_renders.set(0);
        self.picker_open_count += 1;
    }
}

fn next_in_cycle(cycle: &[String], current: &str) -> String {
    match cycle.iter().position(|value| value == current) {
        Some(index) => cycle[(index + 1) % cycle.len()].clone(),
        None => cycle.first().cloned().unwrap_or_default(),
    }
}

impl RuntimeSession for FakeTui {
    fn agent_id(&self) -> &str {
        self.swapped_agent.as_deref().unwrap_or(&self.agent_id)
    }

    fn state(&self) -> RuntimeSessionState {
        RuntimeSessionState::Idle
    }

    fn read_screen(&mut self) -> Result<String, String> {
        let screen = self.render();
        self.last_screen = Some(screen.clone());
        Ok(screen)
    }

    fn write_key(&mut self, key: RuntimeKey) -> Result<(), String> {
        if self.blocked_write {
            return Err("pane blocked".to_string());
        }
        if self
            .blocked_write_after
            .is_some_and(|writes| self.writes.len() >= writes)
        {
            return Err("pane blocked".to_string());
        }
        self.write_key(key);
        Ok(())
    }

    fn verified_status(&mut self) -> Result<AgentUiStatus, String> {
        if self.blocked_status {
            return Err("status blocked".to_string());
        }
        Ok(self.status.clone())
    }

    fn instance_generation(&self) -> String {
        self.swapped_generation
            .clone()
            .unwrap_or_else(|| self.generation.clone())
    }

    fn model_target(&mut self, alias: &str) -> Result<Option<ModelTarget>, String> {
        // 会话层失败(读闸竞争 / 采样超时 / PTY 消失)先于目录形态返回:
        // 生产同款外层错误,不是数据层结论。
        if let Some(message) = &self.model_target_session_error {
            return Err(message.clone());
        }
        match self.catalog {
            // 显式 legacy:目录里有登记就用,没登记就「没有目录」。
            FakeCatalog::Legacy => Ok(self.model_targets.get(alias).cloned()),
            // 解析失败 / 别名消失 → 固定 unsupported(生产 fail-closed:
            // 绝不能退回 slug / 完整别名的旧口径)。
            FakeCatalog::ResolutionFailed | FakeCatalog::AliasMissing => {
                Err(RUNTIME_ERR_UNSUPPORTED.to_string())
            }
        }
    }

    fn thinking_efforts(
        &mut self,
        observed_model: Option<&str>,
    ) -> Result<Option<Vec<String>>, String> {
        if !self.thinking_variants_declared {
            return Ok(None);
        }
        if observed_model != self.status.model.as_deref() {
            return Err("agent_runtime_unsupported".into());
        }
        let mut efforts = self.thinking_cycle.clone();
        efforts.sort();
        Ok(Some(efforts))
    }

    fn set_native_picker(&mut self, open: bool) {
        if let Some(domain) = &self.write_domain {
            domain.set_native_picker(open);
        }
    }

    fn execution_deadline(&self) -> Option<Instant> {
        self.execution_deadline
    }

    fn monotonic_now(&self) -> Instant {
        // 虚拟时钟:固定基准 + 偏移(偏移推进 = 时间真的走了,时限断言确定)。
        self.clock_base + self.clock_offset
    }

    /// 真实会话同款:画面**变化**才返回 Some;稳定不变 → 时限内等不到
    /// 变化 → None(单步超时)。
    ///
    /// `status_poll_reads` > 1 时在单次调用内轮询(每轮推进 pending /
    /// 交互计数),模拟真实会话在单步时限内反复采样直到画面变化。
    fn read_screen_within(&mut self, _timeout: Duration) -> Result<Option<String>, String> {
        if self
            .read_error_after_writes
            .is_some_and(|writes| self.writes.len() >= writes)
        {
            // 瞬时不可用:**不是**「画面没变化」。
            return Err("runtime_session_unavailable:read_gate_busy".to_string());
        }
        let mut polls = self.status_poll_reads.max(1);
        loop {
            self.read_count += 1;
            if self.hang
                || self
                    .read_timeout_after_writes
                    .is_some_and(|writes| self.writes.len() >= writes)
                || self
                    .read_timeout_after_reads
                    .is_some_and(|reads| self.read_count > reads)
            {
                // 超时:画面在时限内没更新。
                return Ok(None);
            }
            // 读也是一次交互(真机:菜单在正文之后的第几次交互才被画出来)。
            self.tick_interaction();
            // 延迟渲染的 `/status` 块:每次读推进一帧(0 = 下一次读渲染),
            // 归零时块出现(画面随之变化 → 本次读返回 Some)。
            if let Some(pending) = self.status_block_pending {
                if pending == 0 {
                    self.status_block_pending = None;
                    self.append_status_block();
                } else {
                    self.status_block_pending = Some(pending - 1);
                }
            }
            let screen = self.render();
            if self.last_screen.as_deref() != Some(screen.as_str()) {
                self.last_screen = Some(screen.clone());
                return Ok(Some(screen));
            }
            polls -= 1;
            if polls == 0 {
                // 画面没变 → 真实会话会一直等到时限然后返回 None。
                return Ok(None);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 各家 fixture(文案按实测抓帧)
// ---------------------------------------------------------------------------

const CLAUDE_MODEL_FOOTER: &str =
    "Enter to set as default · s to use this session only · Esc to cancel";
const CLAUDE_EFFORT_FOOTER: &str =
    "←/→ to adjust · Enter to confirm · s for this session only · Esc to cancel";
const KIMI_MODEL_FOOTER: &str =
    "Tab toggle provider · ↑↓ navigate · Enter select · Alt+S session-only · Esc cancel";
const KIMI_EFFORT_FOOTER: &str = "←→ switch · Enter select · Alt+S session-only · Esc cancel";
const KIMI_PERMISSION_FOOTER: &str = "↑↓ navigate · Enter select · Esc cancel";
/// Codex `/model` picker 的原生页脚(实测 codex-cli 0.166.0)。
const CODEX_MODEL_FOOTER: &str = "enter select · esc back";
/// Codex 目录里的**完整行锚点**(实测形态:`provider 名 (模型 id)`)。
const CODEX_MODEL_A_ANCHOR: &str = "isolated mock (live-a)";
const CODEX_MODEL_B_ANCHOR: &str = "isolated mock (live-b)";

/// Claude fixture:实测 v2.1.312 的 `/model` picker 与 `/effort` slider。
fn claude_tui() -> FakeTui {
    FakeTui::new(
        "claude-code",
        AgentUiStatus {
            model: None, // Claude 状态栏没有模型段(实测)
            thinking: None,
            permission: Some("manual".into()),
            context_pct: None,
            context_detail: None,
        },
    )
    .command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &[
                "Default (recommended)  Use the default model (currently kaya/deepseek-flash[1m])",
                "DeepSeek-offical (deepseek-flash)",
                "Kimi-code-0632 (k3-256k)",
            ],
            1,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        )
        .numbered(),
    )
    .command(
        "/effort",
        FakePicker::slider(
            "Effort",
            CLAUDE_EFFORT_FOOTER,
            &["low", "medium", "high", "xhigh", "max"],
            2,
        ),
    )
    // 生产里 Claude 的模型别名来自模型库(完整行锚点)——夹具按同一口径
    // 登记目录目标,让「逐字等值」的定位有真实锚点可用。
    .with_model_target(
        "kaya/deepseek-flash",
        ModelTarget {
            provider_id: "p_deepseek".into(),
            model_id: "deepseek-flash".into(),
            provider_name: "DeepSeek-offical".into(),
            display: "DeepSeek-offical (deepseek-flash)".into(),
            display_name: None,
        },
    )
    .with_model_target(
        "kaya/k3-256k",
        ModelTarget {
            provider_id: "p_kimi".into(),
            model_id: "k3-256k".into(),
            provider_name: "Kimi-code-0632".into(),
            display: "Kimi-code-0632 (k3-256k)".into(),
            display_name: None,
        },
    )
    .with_model_target(
        "kaya/kimi-code-0632",
        ModelTarget {
            provider_id: "p_kimi".into(),
            model_id: "k3-256k".into(),
            provider_name: "Kimi-code-0632".into(),
            display: "Kimi-code-0632 (k3-256k)".into(),
            display_name: None,
        },
    )
    .permission_cycle(&["manual", "accept edits", "plan", "auto"])
    // 实测:Claude 的空闲状态行里也写着 `High effort` —— 清理/提交闭合的
    // 判据不能用标题 `Effort` 这种泛化词。
    .sticky_text("High effort (default)")
}

/// Kimi fixture:实测 v2.4.0 的三张 picker。
fn kimi_tui() -> FakeTui {
    FakeTui::new(
        "kimi-code",
        AgentUiStatus {
            model: Some("K3".into()),
            thinking: Some("high".into()),
            permission: Some("manual".into()),
            context_pct: None,
            context_detail: None,
        },
    )
    // 实测 Kimi Code 2.5.3:键入 slash 命令后 TUI 把命令菜单**重绘**
    // 出来(菜单里被键入的命令带 `→` 高亮)—— 模型字段的 Enter 必须
    // 基于**证明菜单**的那一帧发。
    .with_command_menu()
    .command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["K3", "Kimi-code-0632 (kimi-for-coding)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        // 实测 Kimi v2.4.0:当前模型行带 `← current`(不是 Claude 的 `✔`)。
        .with_current_marker("← current"),
    )
    .command(
        "/effort",
        // 实测 Kimi Code 2.5.0:档位在**同一行**,一共七档
        // (`Off Minimal Low Medium [ High ] Xhigh Max`),当前档位带方括号。
        // 2.4.0 时代只有四档 —— 按真实帧更新。
        FakePicker::options(
            "Select thinking effort",
            KIMI_EFFORT_FOOTER,
            &["Off", "Minimal", "Low", "Medium", "High", "Xhigh", "Max"],
            4,
        )
        .with_hint_above(),
    )
    .command(
        "/permission",
        // 实测 Kimi Code 2.5.0(隔离环境抓帧):`/permission` picker 只有三行
        // 选项,**每行下面各带一句说明**;说明行不参与焦点导航(实测 ↓ 只在
        // 选项之间移动),但确实在 picker 区域里。
        FakePicker::list(
            "Select permission mode",
            KIMI_PERMISSION_FOOTER,
            &["Always Ask", "Ask When Needed", "Never Ask"],
            0,
            RuntimeConfigField::Permission,
        )
        .with_hint_above()
        // 实测 2.5.0:当前档位行带 `← current`(与 `/model` 同一标记)。
        .with_current_marker("← current")
        .with_descriptions(&[
            "Auto-read only; everything else needs your approval first.",
            "Routine edits and commands run automatically; risky actions, questions, and plans still ask.",
            "Everything runs and is decided automatically; only plans in Plan mode wait for your review.",
        ])
        // 状态栏里的规范化值 ≠ 行标签(实测:行标签 `Always Ask` ↔ 状态栏
        // `manual`;`Ask When Needed` ↔ `ask when needed`)。
        .with_status_values(&["manual", "ask when needed", "never ask"]),
    )
}

/// OpenCode fixture:实测 1.18.32 的 `/models` 对话框(焦点是背景色,
/// 纯文本里没有焦点标记)+ `ctrl+t` 变体循环 + `tab` agent 循环。
fn opencode_tui() -> FakeTui {
    FakeTui::new(
        "opencode",
        AgentUiStatus {
            model: Some("Big Pickle".into()),
            thinking: Some("high".into()),
            permission: Some("build".into()),
            context_pct: None,
            context_detail: None,
        },
    )
    .command(
        "/models",
        FakePicker::list(
            "Select model",
            "esc",
            &["Big Pickle", "Kimi-code-0632 (kimi-for-coding)"],
            0,
            RuntimeConfigField::Model,
        ),
    )
    .thinking_cycle(&["low", "medium", "high"])
    .permission_cycle(&["build", "plan"])
}

/// Codex fixture:`/model` 弹层里同列模型与 reasoning effort;`/permissions`
/// 弹层是 Auto / Read Only preset(标题按 codex-cli 0.160.1 的二进制
/// 字符串)。
fn codex_tui() -> FakeTui {
    FakeTui::new(
        "codex",
        AgentUiStatus {
            model: Some("gpt-6.1-sol".into()),
            thinking: Some("low".into()),
            permission: Some("auto".into()),
            context_pct: None,
            context_detail: None,
        },
    )
    .command(
        "/model",
        FakePicker::list_with_row_fields(
            "Select Model",
            "",
            &[
                ("kaya/gpt", RuntimeConfigField::Model),
                ("low", RuntimeConfigField::Thinking),
                ("high", RuntimeConfigField::Thinking),
            ],
            0,
            RuntimeConfigField::Model,
        ),
    )
    .command(
        "/permissions",
        FakePicker::list(
            "Update Model Permissions",
            CODEX_PERMISSION_FOOTER,
            CODEX_PERMISSION_ROWS,
            0,
            RuntimeConfigField::Permission,
        )
        .with_focus_marker("›")
        .with_current_marker("(current)"),
    )
}

/// 实测 codex-cli 0.166.0 的 `/model` picker **真实帧**(隔离环境,最终
/// donor/锚点 fixture 下真实打开 `/model` 抓取)。
///
/// 行形态:序号 + 显示名 + `(current)` + 描述 —— 完整行锚点(`provider 名
/// (模型 id)`)在行里出现两次(显示名 + 描述前缀),当前标记夹在显示名与
/// 描述之间。
const CODEX_REAL_PICKER_FRAME: &str = "\
  Select Model and Effort
\x20
\x20
  1. isolated mock (live-a)            isolated mock (live-a) (via Kaya)
› 2. isolated mock (live-b) (current)  isolated mock (live-b) (via Kaya)
\x20
  enter select · esc back
";

/// Codex fixture(模型字段):**实测 codex-cli 0.166.0 的真实帧形态**。
///
/// - `/model` picker:标题 `Select Model and Effort`、页脚
///   `enter select · esc back`、当前行带 `(current)`、焦点标记 `›`
///   (实测;真机上 composer 提示符也是 `›`,所以焦点标记不能当闭合证据);
/// - `/status` 输出块:`Model:` / `Model provider:` 两行;
/// - 直参形式 `/model <别名>` 把当前模型切到**目录锚点**。
///
/// 行文本不带真机上的 `N.` 序号前缀(序号不参与锚点/标记判定,省掉它
/// 才能让「当前值标记」与行文本逐字对应)。
fn codex_model_tui() -> FakeTui {
    FakeTui::new(
        "codex",
        AgentUiStatus {
            model: Some(CODEX_MODEL_A_ANCHOR.to_string()),
            thinking: None,
            permission: Some("auto".into()),
            context_pct: None,
            context_detail: None,
        },
    )
    .command(
        "/model",
        FakePicker::list(
            "Select Model and Effort",
            CODEX_MODEL_FOOTER,
            &[CODEX_MODEL_A_ANCHOR, CODEX_MODEL_B_ANCHOR],
            0,
            RuntimeConfigField::Model,
        )
        .with_focus_marker("›")
        .with_current_marker("(current)"),
    )
    .with_model_alias("kaya/live-b", CODEX_MODEL_B_ANCHOR)
    .with_model_target(
        "kaya/live-b",
        ModelTarget {
            provider_id: "mock".into(),
            model_id: "live-b".into(),
            provider_name: "isolated mock".into(),
            display: CODEX_MODEL_B_ANCHOR.into(),
            display_name: None,
        },
    )
}

/// Codex fixture(思考强度字段):**实测 codex-cli 0.166.0 的真实帧形态**。
///
/// - `/model --reasoning=<档位>` 直参:**只**改 reasoning effort,模型
///   不变(实测 `/status` 的 `Model:` 行仍是同一个锚点,只有尾部的
///   `(reasoning …)` 变了);
/// - `/status` 块尾部带 `(reasoning <档位>, summaries auto)`;
/// - 当前模型**可用**的档位(实测 codex 的拒绝文案:
///   `Available: low, medium, high, xhigh.`);
/// - `/model` picker 只渲染**模型行**(实测 0.166.0 的 picker 帧里没有
///   档位段 —— 兜底核验路径拿不到证据,fail-closed)。
fn codex_effort_tui() -> FakeTui {
    FakeTui::new(
        "codex",
        AgentUiStatus {
            model: Some(CODEX_MODEL_A_ANCHOR.to_string()),
            thinking: Some("medium".into()),
            permission: Some("auto".into()),
            context_pct: None,
            context_detail: None,
        },
    )
    .command(
        "/model",
        FakePicker::list(
            "Select Model and Effort",
            CODEX_MODEL_FOOTER,
            &[CODEX_MODEL_A_ANCHOR, CODEX_MODEL_B_ANCHOR],
            0,
            RuntimeConfigField::Model,
        )
        .with_focus_marker("›")
        .with_current_marker("(current)"),
    )
    .with_status_block()
    .with_effort_levels(&["low", "medium", "high", "xhigh"])
}

/// Codex fixture(思考档位 · **picker 兜底**路径):`/model` picker 里
/// **有**档位行 —— 用于核验「`/status` 不展示 reasoning 时改走 picker」
/// 这条路径(0.166.0 的 picker 没有档位段,这条路径在真机上拿不到证据)。
///
/// 模型行带**序号**(实测真实帧形态:`› 2. <锚点> (current)  <锚点>
/// (via Kaya)`)—— 序号闸(`N.` 前缀 = 模型行)必须真的被触达,否则
/// 「模型锚点里含档位词」的行会被误当档位行。
fn codex_effort_picker_tui() -> FakeTui {
    FakeTui::new(
        "codex",
        AgentUiStatus {
            model: Some(CODEX_MODEL_A_ANCHOR.to_string()),
            thinking: Some("medium".into()),
            permission: Some("auto".into()),
            context_pct: None,
            context_detail: None,
        },
    )
    .command(
        "/model",
        FakePicker::list(
            "Select Model and Effort",
            CODEX_MODEL_FOOTER,
            &[
                // 模型行带序号(真实帧形态)—— 序号闸靠它把模型行排除掉。
                "1. isolated mock (live-a)",
                "2. isolated mock (live-b)",
                // 档位行不带序号 —— 它才是「当前档位」的候选。
                "low",
                "medium",
                "high",
            ],
            0,
            RuntimeConfigField::Model,
        )
        .with_focus_marker("›")
        .with_current_marker("(current)"),
    )
    .with_status_block()
    .with_effort_levels(&["low", "medium", "high", "xhigh"])
}

/// Codex `/permissions` picker 的原生页脚(实测 codex-cli 0.166.0,与
/// `/model` picker 同款)。
const CODEX_PERMISSION_FOOTER: &str = "enter select · esc back";
/// Codex `/permissions` picker 的**实测真实行**(codex-cli 0.166.0,隔离
/// 环境真实打开 `/permissions` 抓取)。
///
/// 形态:`<序号>. <标签><空白列><说明>`;焦点标记 `›`(U+203A)与
/// composer 提示符同形;当前行带 `(current)`。
const CODEX_PERMISSION_ROWS: &[&str] = &[
    "1. Ask for approval  Read and edit workspace files and run commands, with approval required for internet access or edits outside the workspace",
    "2. Approve for me    Only ask for actions detected as potentially unsafe",
    "3. Full Access       Use with caution: Codex can edit files outside this workspace and access the internet without approval",
    "4. Read Only         Read workspace files, with approval required for edits or internet access",
];
/// `/status` 的 `Permissions:` 值(实测 codex-cli 0.166.0)。
///
/// 形态是 `<profile 展示名> (<审批策略展示名>)`:
/// - preset `auto`(reviewer=user)= `Workspace (Ask for approval)`;
/// - preset `read-only` = `Read Only (Ask for approval)`;
/// - preset `auto`(reviewer=auto_review)= `Workspace (Approve for me)`。
const CODEX_PERMISSION_AUTO_STATUS: &str = "Workspace (Ask for approval)";
const CODEX_PERMISSION_AUTO_REVIEW_STATUS: &str = "Workspace (Approve for me)";
const CODEX_PERMISSION_FULL_ACCESS_STATUS: &str = "Full Access (Ask for approval)";
const CODEX_PERMISSION_READ_ONLY_STATUS: &str = "Read Only (Ask for approval)";
/// 全新会话的默认权限段(实测:`Workspace (granular)` —— 默认档位既不是
/// `Ask for approval` 也不是 `Approve for me`)。
const CODEX_PERMISSION_DEFAULT_STATUS: &str = "Workspace (granular)";

/// Codex `/permissions` picker 的**实测真实帧**(codex-cli 0.166.0,隔离
/// 环境真实打开 `/permissions` 抓取)。
///
/// 行形态:`<焦点标记><序号>. <标签><空白列><说明>`。
const CODEX_PERMISSION_REAL_FRAME: &str = "\
  Update Model Permissions
\x20
\x20
› 1. Ask for approval  Read and edit workspace files and run commands, with approval required for internet access or edits outside the workspace
  2. Approve for me    Only ask for actions detected as potentially unsafe
  3. Full Access       Use with caution: Codex can edit files outside this workspace and access the internet without approval
  4. Read Only         Read workspace files, with approval required for edits or internet access
\x20
  enter select · esc back
";

/// 同一 picker 在 **Read Only 已被选中**后的真实帧:当前项标记 `(current)`
/// 挂在**标签后面**(`4. Read Only (current)  Read workspace files, …`)——
/// 标签提取不能被它带偏,也不能把说明文字当成标签。
const CODEX_PERMISSION_REAL_FRAME_CURRENT: &str = "\
  Update Model Permissions
  1. Ask for approval     Read and edit workspace files and run commands, with approval required for internet access or edits outside the workspace
  2. Approve for me       Only ask for actions detected as potentially unsafe
  3. Full Access          Use with caution: Codex can edit files outside this workspace and access the internet without approval
› 4. Read Only (current)  Read workspace files, with approval required for edits or internet access
  enter select · esc back
";

/// Codex fixture(Permission 字段):**实测 codex-cli 0.166.0 的真实帧形态**。
///
/// - `/permissions` picker:标题 `Update Model Permissions`、页脚
///   `enter select · esc back`、焦点标记 `›`、当前行带 `(current)`;
/// - `/status` 输出块带 `Permissions:` 段。
fn codex_permission_tui() -> FakeTui {
    FakeTui::new(
        "codex",
        AgentUiStatus {
            model: Some(CODEX_MODEL_A_ANCHOR.to_string()),
            thinking: Some("medium".into()),
            permission: Some(CODEX_PERMISSION_DEFAULT_STATUS.to_string()),
            context_pct: None,
            context_detail: None,
        },
    )
    .command(
        "/permissions",
        FakePicker::list(
            "Update Model Permissions",
            CODEX_PERMISSION_FOOTER,
            CODEX_PERMISSION_ROWS,
            0,
            RuntimeConfigField::Permission,
        )
        .with_focus_marker("›")
        .with_current_marker("(current)")
        .with_status_values(&[
            CODEX_PERMISSION_AUTO_STATUS,
            CODEX_PERMISSION_AUTO_REVIEW_STATUS,
            CODEX_PERMISSION_FULL_ACCESS_STATUS,
            CODEX_PERMISSION_READ_ONLY_STATUS,
        ]),
    )
    .with_status_block()
}

/// Codex fixture(Permission 字段 · **picker 兜底**路径):`/status` **不**
/// 展示 `Permissions:` 段 —— 核验只能走 picker 的当前项标记。
fn codex_permission_picker_tui() -> FakeTui {
    codex_permission_tui().without_status_permissions()
}

fn patch_of(
    model: Option<&str>,
    thinking: Option<&str>,
    permission: Option<&str>,
) -> RuntimeConfigPatch {
    RuntimeConfigPatch {
        model: model.map(str::to_string),
        thinking: thinking.map(str::to_string),
        permission: permission.map(str::to_string),
    }
}

fn apply_to(
    agent_id: &str,
    session: &mut FakeTui,
    patch: &RuntimeConfigPatch,
) -> RuntimeConfigOutcome {
    let mut adapter = adapter_for(agent_id).expect("适配器应存在");
    adapter.apply(session, patch).unwrap()
}

/// OpenCode 专用:样式帧假会话上的执行(焦点证据只走样式帧)。
fn apply_styled_to(
    agent_id: &str,
    session: &mut OpencodeTui,
    patch: &RuntimeConfigPatch,
) -> RuntimeConfigOutcome {
    let mut adapter = adapter_for(agent_id).expect("适配器应存在");
    adapter.apply(session, patch).unwrap()
}

// ============================================================================
// 四家共用的行为契约
// ============================================================================

/// 字段顺序固定:模型 → 思考 → Permission。
#[test]
fn supported_fields_run_in_fixed_order() {
    let mut session = kimi_tui();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), Some("max"), Some("never ask")),
    );
    // 模型字段被打开**两次**:一次选中,一次**核验时重开**(核验看的是
    // picker 的「当前」标记 —— 状态栏显示名不足以当证据)。
    // 思考档位同样被打开两次:一次选中,一次**核验时重开**(核验看的是
    // picker 当前档位的方括号 —— 状态栏的 `thinking:` 段只在模型声明了
    // 思考能力时才渲染,不是可靠来源)。
    assert_eq!(
        session.opened,
        vec![
            RuntimeConfigField::Model,
            RuntimeConfigField::Model,
            RuntimeConfigField::Thinking,
            RuntimeConfigField::Thinking,
            RuntimeConfigField::Permission
        ]
    );
    assert_eq!(
        outcome.applied,
        vec![
            RuntimeConfigField::Model,
            RuntimeConfigField::Thinking,
            RuntimeConfigField::Permission
        ]
    );
    assert!(outcome.failed.is_empty(), "{outcome:?}");
}

/// 未知当前模式不盲按:状态栏给不出当前 Permission → 一个键都不发。
#[test]
fn unknown_current_permission_does_not_press_anything() {
    let mut session = claude_tui();
    session.status.permission = None;
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(None, None, Some("plan")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert!(session.writes.is_empty(), "未知当前模式时不得盲按");
}

/// picker 失步:焦点标记消失 → 字段失败(verify_failed),不继续盲按。
#[test]
fn picker_desync_fails_the_field() {
    let mut session = kimi_tui().desync_after(2);
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

#[test]
fn long_model_navigation_does_not_consume_later_field_steps() {
    let mut session = claude_tui();
    let rows: Vec<String> = (0..24).map(|index| format!("model-{index}")).collect();
    let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
    session.commands.retain(|(command, _)| command != "/model");
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &refs,
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        )
        .numbered(),
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("model-23"), Some("max"), Some("plan")),
    );
    assert_eq!(
        outcome.applied,
        vec![
            RuntimeConfigField::Model,
            RuntimeConfigField::Thinking,
            RuntimeConfigField::Permission
        ],
        "{outcome:?}"
    );
    assert!(session.writes.len() > 32);
    assert!(session.writes.len() <= 96);
}

/// 步骤上限:目标行太远,32 步内到不了 → 固定码失败,不无限循环。
#[test]
fn step_limit_stops_the_navigation() {
    let mut session = claude_tui();
    // 40 行,目标在最后一行 —— 32 步到不了。
    let rows: Vec<String> = (0..40).map(|index| format!("model-{index}")).collect();
    let row_refs: Vec<&str> = rows.iter().map(String::as_str).collect();
    session.commands.clear();
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &row_refs,
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        )
        .numbered(),
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("model-39"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert!(session.writes.len() <= 40, "步骤上限后不再继续发键");
}

/// 单步超时(画面不更新)→ 字段失败,不盲按。
#[test]
fn step_timeout_fails_the_field() {
    let mut session = kimi_tui().hang();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("max"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// 模型/思考成功不回滚,Permission 单独失败(Plan 状态 → unsupported)。
#[test]
fn partial_success_is_reported_per_field() {
    let mut session = kimi_tui();
    // 当前是 Plan:Permission 字段级 unsupported(零按键),前两个字段照常。
    session.status.permission = Some("plan".into());
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), Some("max"), Some("never ask")),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model, RuntimeConfigField::Thinking]
    );
    assert_eq!(outcome.failed.len(), 1);
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
}

/// 未读回目标值不得 applied:提交成功但状态栏没变 → verify_failed。
#[test]
fn unverified_value_is_not_applied() {
    // 提交被接受,但 picker 的「当前」标记没动 → 没有生效证据 → 不得算
    // applied(2026-10-30 最终评审 IMPORTANT 5:核验看的是 picker 的行级
    // 标记,不是状态栏显示名)。
    let mut session = claude_tui().no_current_marker();
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/deepseek-flash"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// 实例在执行途中换了 → 旧意图作废,不再往新实例写。
#[test]
fn instance_change_during_execution_invalidates_remaining_fields() {
    let mut session = kimi_tui().swap_agent("claude-code");
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("max"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_instance_changed");
}

// ============================================================================
// fix round 1:焦点 / 区域 / 核验 / 实例代号 / 预算 / 清理
// ============================================================================

/// CRITICAL 1:**no-op filter** —— 过滤没让结果行变少(只是输入被回显),
/// 不得提交。没提交 = picker 的提交键一次都没被按。
#[test]
fn no_op_filter_does_not_commit() {
    let mut session = kimi_tui().filter_noop();
    session.commands.clear();
    // 目标行一开始不在可见区 → 走过滤兜底;但过滤是 no-op(列表不变)。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["K3"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_current_marker("← current")
        .with_search_echo(),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert_eq!(session.commit_attempts, 0, "过滤没生效时不得提交");
}

/// CRITICAL 1:**目标 + 另一个结果**同时可见 → 歧义 → 不得提交。
#[test]
fn filter_with_extra_result_does_not_commit() {
    let mut session = kimi_tui();
    session.commands.clear();
    // 两个结果都含目标片段 "gpt" → 过滤后仍有歧义。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["gpt-4o", "gpt-5", "kimi-for-coding"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_current_marker("← current")
        .with_search_echo(),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/gpt"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert_eq!(session.commit_attempts, 0, "有歧义时不得提交");
}

/// CRITICAL 2:**没有原生 picker 证据** → unsupported,且**不做任何导航 /
// 过滤**(连 composer 里的同名文字都不许当选择器行)。
#[test]
fn missing_picker_evidence_is_unsupported_and_does_not_navigate() {
    let mut session = kimi_tui();
    session.commands.clear();
    // 标题对不上(不是 Kimi 的原生标题)→ 区域发现失败。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "some other dialog",
            KIMI_MODEL_FOOTER,
            &["kimi-for-coding"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        ),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    // 只允许「打开 picker」那两个键 + 清理用的 Escape;不许有导航 / 过滤 /
    // 提交。
    let after_open: Vec<RuntimeKey> = session.writes.iter().skip(2).cloned().collect();
    assert!(
        after_open.iter().all(|key| *key == RuntimeKey::Escape),
        "没有 picker 证据时不得导航 / 过滤:{after_open:?}"
    );
    assert_eq!(session.commit_attempts, 0);
}

/// CRITICAL 3:**屏幕上有目标文字不算生效** —— 只认新鲜的状态栏观测。
#[test]
fn screen_text_alone_is_not_applied() {
    // 空闲画面上带着目标模型的文字(历史回放 / 输入回显都可能长这样),
    // 但 picker 的「当前」标记没动 → 不得算 applied。
    let mut session = kimi_tui()
        .sticky_text("previously used kimi-for-coding")
        .no_current_marker();
    session.commands.clear();
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["Kimi-code-0632 (kimi-for-coding)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_apply(FakeApply::None)
        .with_current_marker("← current"),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// IMPORTANT 4:**同 agent 换实例**(前台身份不变、实例代号变)→ 旧意图作废。
#[test]
fn same_agent_instance_replacement_is_detected() {
    let mut session = kimi_tui().swap_instance(2, "2:0");
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("max"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_instance_changed");
    // 实例换掉之前只允许「打开 picker」那两个键;换掉之后不得再发键。
    assert!(
        session.writes.len() <= 2,
        "实例换了以后不得再发键:{:?}",
        session.writes
    );
}

/// IMPORTANT 5:**写入被阻塞** → 字段失败(固定码),不 panic、不算生效。
#[test]
fn blocked_write_fails_the_field() {
    let mut session = kimi_tui().blocked_write();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("max"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// IMPORTANT 5:**状态读被阻塞** → 依赖状态栏的字段核验失败,不得算生效。
///
/// Kimi 的 Permission 字段要先读状态栏(Plan 闸)→ 状态读被阻塞时
/// **零按键**失败。思考档位改成**重开 `/effort` picker**核验(不依赖状态栏),
/// 见 `kimi_effort_is_verified_by_reopening_the_picker`。
#[test]
fn blocked_status_fails_the_field() {
    let mut session = kimi_tui().blocked_status();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, None, Some("never ask")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert!(
        session.writes.is_empty(),
        "状态读不到时不得发任何键:{:?}",
        session.writes
    );
}

/// IMPORTANT 5:**单字段预算端到端**:预算用尽后不再发键。
///
/// 假 session 每写一个键就把虚拟时钟推进 10s → 第三个键之后字段预算
/// (30s)用尽 → 第四个键不得再发。
#[test]
fn field_deadline_blocks_further_writes() {
    let mut session = kimi_tui().advance_per_write(Duration::from_secs(10));
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("max"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert!(
        session.writes.len() <= 3,
        "字段预算用尽后不得再发键:{:?}",
        session.writes
    );
}

/// IMPORTANT 6:**清理失败**(Escape 关不掉 picker)→ 后续字段不执行,
/// 并显式标成失败。
#[test]
fn cleanup_failure_stops_later_fields() {
    let mut session = kimi_tui().cleanup_ignored();
    // 模型字段在 picker 开着时失败(目标不在 picker 里)→ 触发清理;
    // Escape 关不掉 picker → 停手,后面的字段**没有执行**。
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/not-offered"), Some("max"), Some("never ask")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed.len(), 3, "未执行的字段也要显式失败");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert_eq!(outcome.failed[1].field, RuntimeConfigField::Thinking);
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
    assert_eq!(outcome.failed[2].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[2].code, "agent_runtime_cleanup_failed");
}

// ============================================================================
// Claude Code
// ============================================================================

// ============================================================================
// Claude 20 模型:标题被挤出屏幕 / 目标不在可见区(2026-11-17 run d8ffe8e7c2b1)
// ============================================================================

/// 造一个 20 行的 Claude `/model` picker:19 个 filler + 目标 `live-b` 放最后。
fn claude_twenty_model_rows() -> Vec<String> {
    let mut rows: Vec<String> = (1..=19)
        .map(|index| format!("Filler-{index:02} (filler-{index:02})"))
        .collect();
    rows.push("Isolated-mock (live-b)".to_string());
    rows
}

fn claude_twenty_model_picker(rows: &[String], focus: usize) -> FakePicker {
    let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
    FakePicker::session_only(
        "Select model",
        CLAUDE_MODEL_FOOTER,
        &refs,
        focus,
        RuntimeConfigField::Model,
        RuntimeKey::Char('s'),
    )
    // 真机:弹层高于终端,标题被挤出屏幕(只有 footer 与列表可见)。
    .without_title()
    // 视口只有 6 行 —— 目标 / 当前行都可能不在首屏。
    .numbered()
    .with_window(6)
}

/// 旧实现(只靠标题发现区域)在 20 模型/标题挤出时整字段 unsupported。
/// 新实现必须用**严格页脚底部锚定**找到可见行,并有界滚动到目标行后
/// 仍以 session-only `s` 提交;重开的核验同样要可达。
#[test]
fn claude_model_applies_when_twenty_models_push_the_title_off_screen() {
    let rows = claude_twenty_model_rows();
    let mut session = claude_tui();
    session.commands.clear();
    session = session.command("/model", claude_twenty_model_picker(&rows, 0));
    session = session.with_model_target(
        "kaya/live-b",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "live-b".into(),
            provider_name: "Isolated-mock".into(),
            display: "Isolated-mock (live-b)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "{outcome:?} writes={:?} opens={:?} picker_open={}",
        session.writes,
        session.command_open_counts,
        session.picker.is_some()
    );
    // 提交键仍必须是 session-only `s`;picker 里一次 Enter 都不能有。
    assert!(session.writes.contains(&RuntimeKey::Char('s')));
    assert_eq!(session.enter_in_picker, 0, "不得用 Enter 提交(会写默认值)");
    // 有界滚动:目标在第 20 行,视口 6 行 → 必须真的发过 ↓,但仍受总步数约束。
    let downs = session
        .writes
        .iter()
        .filter(|key| matches!(key, RuntimeKey::Down))
        .count();
    assert!(downs > 0 && downs <= 32, "有界滚动:{downs}");
}

/// 真实 53 列窄帧(2026-11-17 run 753a3ab7f158):编号行 + 描述折成三行 +
/// chrome(`… +N models` / `←/→ to adjust`)+ **折成两行的页脚**;标题被挤出。
fn claude_narrow_picker(rows: &[String], focus: usize) -> FakePicker {
    claude_twenty_model_picker(rows, focus).narrow_layout()
}

/// 旧实现(单行页脚 + 单行锚点)在真实窄帧下整字段失败。新实现必须:
/// 认两行页脚、只跳过已证明的 chrome、按折行结构组成逻辑行、有界滚动到
/// 首屏外的目标行,并且仍只用 session-only `s` 提交。
#[test]
fn claude_model_applies_in_the_real_narrow_twenty_model_frame() {
    let rows = claude_twenty_model_rows();
    let mut session = claude_tui();
    session.commands.clear();
    session = session.command("/model", claude_narrow_picker(&rows, 0));
    session = session.with_model_target(
        "kaya/live-b",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "live-b".into(),
            provider_name: "Isolated-mock".into(),
            display: "Isolated-mock (live-b)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "{outcome:?} writes={:?} opens={:?} picker_open={}",
        session.writes,
        session.command_open_counts,
        session.picker.is_some()
    );
    assert!(session.writes.contains(&RuntimeKey::Char('s')));
    assert_eq!(session.enter_in_picker, 0, "不得用 Enter 提交(会写默认值)");
    assert!(
        session
            .writes
            .iter()
            .any(|key| matches!(key, RuntimeKey::Down)),
        "目标在首屏外,必须有界滚动:{:?}",
        session.writes
    );
    // 提交的是**目标行**,不是折行描述或别的行。
    assert_eq!(
        session.current_label.as_deref(),
        Some("Isolated-mock (live-b)"),
        "提交必须落在唯一锚点行上"
    );
}

/// 折行行也要能被 baseline 探测读到:当前模型行(✔)在首屏外,
/// 有界滚动后按**完整锚点等值**反查别名。
#[test]
fn claude_probe_reads_the_wrapped_current_row_in_the_narrow_frame() {
    let rows = claude_twenty_model_rows();
    let current = rows[12].clone();
    let mut session = claude_tui().with_current_label(&current);
    session.commands.retain(|(name, _)| name != "/model");
    session = session.command("/model", claude_narrow_picker(&rows, 0));
    let probe_rows = vec![
        probe_model_row("kaya/live-a", &["Filler-01 (filler-01)"]),
        probe_model_row("kaya/live-b", &["Isolated-mock (live-b)"]),
        probe_model_row("kaya/filler-13", &["Filler-13 (filler-13)"]),
    ];
    let value = claude_probe_to(&mut session, &probe_rows)
        .expect("窄帧里的折行 ✔ 行也必须能读到并反查别名");
    assert_eq!(value, "kaya/filler-13");
    assert!(
        session
            .writes
            .iter()
            .all(|key| !matches!(key, RuntimeKey::Char('s'))),
        "探测绝不按提交键:{:?}",
        session.writes
    );
}

/// **负例:跨选项拼接**。把相邻两个选项的标签拼起来恰好等于目录完整锚点
/// 时,实现必须**不**匹配(每个编号逻辑行单独等值),而是走真实边界 →
/// 数据层不支持,**零提交**。
#[test]
fn claude_narrow_region_never_stitches_across_options() {
    let mut session = claude_tui();
    session.commands.clear();
    session = session.command(
        "/model",
        claude_narrow_picker(
            &[
                "Aaa (x)".to_string(),
                "Bar (y)".to_string(),
                "Baz (z)".to_string(),
            ],
            0,
        ),
    );
    session = session.with_model_target(
        "kaya/stitch",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "stitch".into(),
            provider_name: "Aaa".into(),
            display: "Aaa (x) Bar (y)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/stitch"), None, None),
    );
    assert_eq!(
        outcome.failed[0].code, "agent_runtime_unsupported",
        "拼接不得被当成目标:{outcome:?}"
    );
    assert!(
        !session.writes.contains(&RuntimeKey::Char('s')),
        "没有唯一目标时绝不提交:{:?}",
        session.writes
    );
}

/// **真实帧回归**(§17 回放,24×53):编号行 + 描述折行(含一个空行)+
/// 汇总行 / effort chrome + 两行页脚必须被解析成 5 条逻辑行,焦点唯一,
/// 折行截断的标签**不**参与等值。
#[test]
fn claude_narrow_real_frame_parses_into_logical_rows() {
    let frame = "    1.  Default (recommended)      Use the default\n                                   model (currently\n\n                                   kaya/live-a[1m])\n  ❯ 2.  isolated mock (live-a) ✔   Custom model ·\n                                   configured by\n                                   kaya\n    3.  isolated mock (live-b)     Custom model ·\n                                   configured by\n                                   kaya\n    4.  isolated mock (live-fill…  Custom model ·\n                                   configured by\n                                   kaya\n  ↓ 5.  isolated mock (live-fill…  Custom model ·\n                                   configured by\n                                   kaya\n     … +16 models\n\n  ◐ Medium effort ←/→ to adjust\n\n  Enter to set as default · s to use this session\n  only · Esc to cancel\n";
    let region = claude::footer_anchored_model_region(frame).expect("真实窄帧必须被接受");
    let options = claude::parse_model_options(frame, region);
    assert_eq!(options.len(), 5, "{options:?}");
    assert_eq!(options[0].label, "Default (recommended)");
    assert_eq!(options[1].label, "isolated mock (live-a)");
    assert!(options[1].current && options[1].focused);
    assert_eq!(options[2].label, "isolated mock (live-b)");
    assert!(
        options[3].label.ends_with('…') && options[4].label.ends_with('…'),
        "折行截断的标签必须保留 `…`(于是永远不参与等值):{options:?}"
    );
    assert!(
        options[4].label.starts_with("isolated mock (live-fill"),
        "{options:?}"
    );
    assert_eq!(
        options.iter().filter(|option| option.focused).count(),
        1,
        "焦点唯一"
    );
}

/// **I-2**:当前行在中间、目标在**上方且首屏外** 时,固定「先下后上」
/// 会先把整份列表走到底再折回,20 模型下可能耗尽共享 32 步 → 到不了目标。
/// 方向策略必须按可证的距离选择(此例向上 4 步可达),结果 applied。
#[test]
fn claude_narrow_target_above_mid_focus_is_reachable() {
    let mut rows = claude_twenty_model_rows();
    // 目标 = 第 2 行(编号 2);当前 = 第 6 行(编号 6);视口 3 行。
    let mut session = claude_tui();
    session.commands.clear();
    session = session
        .command("/model", claude_narrow_picker(&rows, 5).with_window(3))
        .with_current_label(&rows[5]);
    session = session.with_model_target(
        "kaya/filler-02",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "filler-02".into(),
            provider_name: "Filler-02".into(),
            display: "Filler-02 (filler-02)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/filler-02"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "当前在中间、目标在上方首屏外必须可达:{outcome:?} writes={:?}",
        session.writes
    );
    assert!(session.writes.contains(&RuntimeKey::Char('s')));
    assert!(
        session
            .writes
            .iter()
            .any(|key| matches!(key, RuntimeKey::Up)),
        "必须向**上**滚动:{:?}",
        session.writes
    );
}

/// summary 只用于**方向**:精确形态 + 必须紧跟在最后一个编号选项之后;
/// 更上方的 transcript 即使长得像 `… +N models` 也不参与(更不影响提交)。
#[test]
fn claude_summary_chrome_is_exact_and_position_bound() {
    assert_eq!(claude::summary_hidden_count("     … +16 models"), Some(16));
    assert_eq!(claude::summary_hidden_count("… + 2 models"), Some(2));
    for bad in [
        "… +16 models!",
        "… +x models",
        "… +16 model",
        "prefix … +16 models",
        "… 16 models",
        "… + models",
    ] {
        assert_eq!(claude::summary_hidden_count(bad), None, "{bad:?}");
    }

    // transcript 里的伪汇总在选项之上 → 不参与。
    let screen = "  chat … +99 models\n  ❯  1.  A (a)\n     2.  B (b)\n";
    let region = super::PickerRegion { start: 1, end: 4 };
    let options = claude::parse_model_options(screen, region);
    assert_eq!(options.len(), 2);
    assert_eq!(
        claude::summary_row_count(screen, &options),
        None,
        "transcript 行不得被当成汇总"
    );

    // 紧跟最后一个选项的汇总才有效。
    let with_summary = "  chat … +99 models\n  ❯  1.  A (a)\n     2.  B (b)\n     … +2 models\n";
    let region = super::PickerRegion { start: 1, end: 5 };
    let options = claude::parse_model_options(with_summary, region);
    assert_eq!(
        claude::summary_row_count(with_summary, &options),
        Some(4),
        "只认紧邻的汇总行"
    );
}

/// **run 805238c44b7c**:真实 `/model` 帧在只有 1 个隐藏行时写
/// `… +1 model`(单数)。旧精确判据只认 `models`,于是跳过汇总失败 →
/// 页脚上方是汇总行 → 锚点块为空 → 目标明明在可见区也 verify_failed。
#[test]
fn claude_summary_chrome_accepts_the_singular_one_model() {
    assert_eq!(claude::summary_hidden_count("     … +1 model"), Some(1));
    assert_eq!(claude::summary_hidden_count("     … +16 models"), Some(16));
    assert_eq!(claude::summary_hidden_count("     … +2 model!"), None);
    // 真实帧(54 列:rows 16-20、单数汇总、折行 footer)必须能解析出区域与焦点。
    let frame = "  the default for new sessions. For other/previous\n  model names, specify with --model.\n\n  ↑ 16. isolated mock (live-a-fil…  Custom model ·\n                                    configured by\n                                    kaya\n  ❯ 17. isolated mock (live-a-fil…  Custom model ·\n                                    configured by\n                                    kaya\n    18. isolated mock (live-a-fil…  Custom model ·\n                                    configured by\n                                    kaya\n    19. isolated mock (live-a-fil…  Custom model ·\n                                    configured by\n                                    kaya\n  ↓ 20. isolated mock (live-a-fil…  Custom model ·\n                                    configured by\n                                    kaya\n     … +1 model\n\n  ◐ Medium effort ←/→ to adjust\n\n  Enter to set as default · s to use this session\n  only · Esc to cancel\n\n";
    let region =
        claude::footer_anchored_model_region(frame).expect("单数汇总行不得让真实帧的区域解析失败");
    let options = claude::parse_model_options(frame, region);
    assert!(
        options.iter().any(|option| option.focused),
        "区域里必须有唯一焦点:{options:?}"
    );
}

/// 真实 Claude picker 的 21 个编号行/// 真实 Claude picker 的 21 个编号行 = `Default (recommended)` + 20 模型。
fn claude_twenty_one_rows() -> Vec<String> {
    let mut rows = vec!["Default (recommended)".to_string()];
    rows.extend(claude_twenty_model_rows());
    rows
}

/// **I-2 剩余**:21 编号行、current = 编号 11、target = 编号 21(下方最末)。
/// 近端同距时先上会走 31 次列表滚动 + 打开 2 — 共享 32 步会在到达前拒绝;
/// 列表导航必须有独立的 48 硬上界(共享字段步数仍 32,导航按键照常有余量)。
#[test]
fn claude_twenty_one_rows_target_last_from_mid_focus_is_reachable() {
    let rows = claude_twenty_one_rows();
    let mut session = claude_tui();
    session.commands.clear();
    session = session
        .command(
            "/model",
            claude_twenty_model_picker(&rows, 10)
                .narrow_layout()
                .with_window(5),
        )
        .with_current_label(&rows[10]);
    session = session.with_model_target(
        "kaya/live-b",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "live-b".into(),
            provider_name: "Isolated-mock".into(),
            display: "Isolated-mock (live-b)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "21 行、current=11、target=21 必须可达:{outcome:?} writes={:?}",
        session.writes
    );
    assert!(session.writes.contains(&RuntimeKey::Char('s')));
    assert_eq!(
        session.current_label.as_deref(),
        Some("Isolated-mock (live-b)"),
        "只提交目标行(不是 summary / 别的行)"
    );
}

/// **I-2 剩余(返回)**:current = 编号 21、target = 编号 2(上方,首屏外)。
#[test]
fn claude_twenty_one_rows_current_last_target_row_two_is_reachable() {
    let rows = claude_twenty_one_rows();
    let mut session = claude_tui();
    session.commands.clear();
    session = session
        .command(
            "/model",
            claude_twenty_model_picker(&rows, 20)
                .narrow_layout()
                .with_window(5),
        )
        .with_current_label(&rows[20]);
    session = session.with_model_target(
        "kaya/filler-01",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "filler-01".into(),
            provider_name: "Filler-01".into(),
            display: "Filler-01 (filler-01)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/filler-01"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "21 行、current=21、target=2 必须可达:{outcome:?} writes={:?}",
        session.writes
    );
    assert_eq!(
        session.current_label.as_deref(),
        Some("Filler-01 (filler-01)"),
        "只提交目标行"
    );
}

/// **run 2eceae94d2d5**:同一条返回路径(21 编号行、current=21、target=2)
/// 在**真实逐帧节奏**下要 ~15.4s:打开 picker 4.1s(含两次瞬时读重试)+
/// 向上导航 19 帧 × ~0.42s + 提交 / 关闭证明 + 核验重开 2.1s。旧 15s 字段
/// 期限正好在**核验重开后的收尾**(身份复核 / Escape 关闭证明)到期:提交
/// 其实已经生效,却报 `agent_runtime_verify_failed`。
///
/// 回归用「每写一键 = 650ms 虚拟时间」固定这条真实节奏(25 次写 ≈ 16.25s):
/// 字段预算必须容得下完整路径。预算仍是有限值 —— 请求 45s、单步 2s、
/// 48 步列表上界与每步身份 / 帧 / 实例闸全部不变。
#[test]
fn claude_model_return_from_far_end_fits_the_field_budget() {
    let rows = claude_twenty_one_rows();
    let mut session = claude_tui()
        .advance_per_write(Duration::from_millis(650))
        .with_current_label(&rows[20]);
    session.commands.clear();
    session = session.command(
        "/model",
        claude_twenty_model_picker(&rows, 20)
            .narrow_layout()
            .with_window(5),
    );
    session = session.with_model_target(
        "kaya/filler-01",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "filler-01".into(),
            provider_name: "Filler-01".into(),
            display: "Filler-01 (filler-01)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/filler-01"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "返回路径必须跑完导航 + 提交 + 核验重开 + 关闭证明:{outcome:?} \
         clock={:?} writes={:?}",
        session.clock_offset,
        session.writes
    );
    // 仍是 session-only `s` 提交;picker 里一次 Enter 都不能有。
    assert!(session.writes.contains(&RuntimeKey::Char('s')));
    assert_eq!(session.enter_in_picker, 0, "不得用 Enter 提交(会写默认值)");
    assert_eq!(
        session.current_label.as_deref(),
        Some("Filler-01 (filler-01)")
    );
    // **必须真的重开核验**:`/model` 正文要出现两次(首次打开 + 重开),
    // 且第二次在 `s` 提交之后。跳过核验直接返回 Ok 的实现只能写一次,
    // 不能靠「少一次开合」在同一预算下混绿。
    let open_positions: Vec<usize> = session
        .writes
        .iter()
        .enumerate()
        .filter(|(_, key)| matches!(key, RuntimeKey::Text(text) if text == "/model"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        open_positions.len(),
        2,
        "`/model` 必须写两次(打开 + 核验重开):{:?}",
        session.writes
    );
    let commit_position = session
        .writes
        .iter()
        .position(|key| matches!(key, RuntimeKey::Char('s')))
        .expect("必须有 session-only `s` 提交");
    assert!(
        open_positions[1] > commit_position,
        "第二次 `/model` 必须是 `s` 之后的核验重开:positions={open_positions:?} \
         commit={commit_position}"
    );
    // 向上 19 步:方向仍然按可证距离选(不是先下后上)。
    let ups = session
        .writes
        .iter()
        .filter(|key| matches!(key, RuntimeKey::Up))
        .count();
    assert_eq!(ups, 19, "21 行、current=21、target=2 应向上 19 步:{ups}");
}

fn claude_numbered_rows(total: usize, target_index: usize, target_label: &str) -> Vec<String> {
    (0..total)
        .map(|index| {
            if index == target_index {
                target_label.to_string()
            } else {
                format!("Fill-{index:02} (f-{index:02})")
            }
        })
        .collect()
}

fn claude_long_list_tui(
    rows: &[String],
    initial_current: usize,
    reopen_focus: Option<usize>,
) -> FakeTui {
    let mut session = claude_tui().with_current_label(&rows[initial_current]);
    if let Some(focus) = reopen_focus {
        session = session.with_reopen_focus(focus);
    }
    session.commands.clear();
    session
        .command(
            "/model",
            claude_twenty_model_picker(rows, initial_current)
                .narrow_layout()
                .with_window(5),
        )
        .with_model_target(
            "kaya/live-b",
            ModelTarget {
                provider_id: "p_aaaa0001".into(),
                model_id: "live-b".into(),
                provider_name: "Mock".into(),
                display: "Mock (live-b)".into(),
                display_name: None,
            },
        )
}

/// **L242 回归**:同一字段的 apply(`focus_claude_model_row`)与核验重开
/// (`current_model_marked`)各持独立的 48 步列表预算 —— apply 消耗约 35 步
/// 列表滚动、核验重开消耗约 20 步列表滚动(合计 55 > 48),仍在 96 总步
/// 硬上限与字段/请求时间上限内成功 `applied`。
#[test]
fn claude_model_apply_and_verify_reopen_have_independent_48_step_list_budgets() {
    let rows = claude_numbered_rows(33, 18, "Mock (live-b)");
    let mut session = claude_long_list_tui(&rows, 15, Some(0));
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "apply(35 列表步) + verify reopen(20 列表步) 必须成功:{outcome:?} writes={:?}",
        session.writes
    );
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    let commit_pos = session
        .writes
        .iter()
        .position(|key| matches!(key, RuntimeKey::Char('s')))
        .expect("必须有 session-only `s` 提交");
    let apply_list_steps = session.writes[..commit_pos]
        .iter()
        .filter(|key| matches!(key, RuntimeKey::Up | RuntimeKey::Down))
        .count();
    let verify_list_steps = session.writes[commit_pos + 1..]
        .iter()
        .filter(|key| matches!(key, RuntimeKey::Up | RuntimeKey::Down))
        .count();
    assert_eq!(
        apply_list_steps, 35,
        "apply 应消耗 35 列表步:{:?}",
        session.writes
    );
    assert_eq!(
        verify_list_steps, 20,
        "核验重开应消耗 20 列表步:{:?}",
        session.writes
    );
    assert!(
        apply_list_steps + verify_list_steps > super::RUNTIME_LIST_MAX_STEPS as usize,
        "两阶段合计应跨过单阶段 48 步上限"
    );
    assert!(
        session.writes.len() <= super::RUNTIME_TOTAL_MAX_STEPS as usize,
        "总步数不得超过 96 硬上限:{}",
        session.writes.len()
    );
    assert_eq!(session.current_label.as_deref(), Some("Mock (live-b)"));
    assert!(!session.picker_open(), "核验结束必须关闭 picker");
}

/// **L242 单阶段封顶回归**:拆分阶段后,单个列表阶段(`Apply` 与 `VerifyReopen`)
/// 仍然各自严格受 48 步(`RUNTIME_LIST_MAX_STEPS`)硬上限约束。
#[test]
fn claude_model_single_list_phase_still_enforces_48_step_cap() {
    // 1) Apply 阶段单次超过 48 列表步 → verify_failed,零 `s` 提交。
    let rows = claude_numbered_rows(52, 49, "Mock (live-b)");
    let mut apply_session = claude_long_list_tui(&rows, 0, None);
    let apply_outcome = apply_to(
        "claude-code",
        &mut apply_session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(apply_outcome.applied.is_empty(), "{apply_outcome:?}");
    assert_eq!(apply_outcome.failed[0].code, "agent_runtime_verify_failed");
    assert!(!apply_session.writes.contains(&RuntimeKey::Char('s')));
    let apply_arrows = apply_session
        .writes
        .iter()
        .filter(|key| matches!(key, RuntimeKey::Up | RuntimeKey::Down))
        .count();
    assert_eq!(
        apply_arrows,
        super::RUNTIME_LIST_MAX_STEPS as usize,
        "Apply 单阶段必须在第 48 步列表键后停手:{:?}",
        apply_session.writes
    );
    assert!(!apply_session.picker_open());

    // 2) Apply 只花 1 步列表滚动,VerifyReopen 阶段需要 >48 步 → 即使总步数远低于 96,
    //    VerifyReopen 仍必须在第 48 步列表键处被单阶段上限拦住。
    let mut verify_session = claude_long_list_tui(&rows, 48, Some(0));
    let verify_outcome = apply_to(
        "claude-code",
        &mut verify_session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(verify_outcome.applied.is_empty(), "{verify_outcome:?}");
    assert_eq!(verify_outcome.failed[0].code, "agent_runtime_verify_failed");
    let commit_pos = verify_session
        .writes
        .iter()
        .position(|key| matches!(key, RuntimeKey::Char('s')))
        .expect("Apply 阶段已提交,核验阶段才超限");
    let verify_arrows = verify_session.writes[commit_pos + 1..]
        .iter()
        .filter(|key| matches!(key, RuntimeKey::Up | RuntimeKey::Down))
        .count();
    assert_eq!(
        verify_arrows,
        super::RUNTIME_LIST_MAX_STEPS as usize,
        "VerifyReopen 单阶段必须在第 48 步列表键后停手:{:?}",
        verify_session.writes
    );
    assert!(
        verify_session.writes.len() < super::RUNTIME_TOTAL_MAX_STEPS as usize,
        "应当由单阶段 48 步而非 96 总步拦住:{}",
        verify_session.writes.len()
    );
    assert!(!verify_session.picker_open());
}

/// **L242 总步数 96 封顶回归**:两个阶段合计达到 96 总步硬上限时,即便
/// VerifyReopen 自身尚未耗尽 48 步也必须立即停手(`verify_failed`)。
#[test]
fn claude_model_total_step_96_cap_still_applies_across_apply_and_verify_reopen() {
    let rows = claude_numbered_rows(50, 45, "Mock (live-b)");
    let mut session = claude_long_list_tui(&rows, 0, Some(0));
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert_eq!(
        session.writes.len(),
        super::RUNTIME_TOTAL_MAX_STEPS as usize,
        "整次执行总写入步数必须严格封顶 96"
    );
    let commit_pos = session
        .writes
        .iter()
        .position(|key| matches!(key, RuntimeKey::Char('s')))
        .expect("Apply(47 列表步) 应能提交");
    let verify_arrows = session.writes[commit_pos + 1..]
        .iter()
        .filter(|key| matches!(key, RuntimeKey::Up | RuntimeKey::Down))
        .count();
    assert!(
        verify_arrows < super::RUNTIME_LIST_MAX_STEPS as usize,
        "应在 VerifyReopen 达 48 步前先撞到 96 总步上限:{verify_arrows}"
    );
}

/// **I-2 反向**:当前在中下部、目标在**下方最末**且首屏外 —— 方向策略应
/// 先向下(较近),同样在 20 行内到达。
#[test]
fn claude_narrow_target_below_mid_focus_is_reachable() {
    let rows = claude_twenty_model_rows();
    let mut session = claude_tui();
    session.commands.clear();
    session = session
        .command("/model", claude_narrow_picker(&rows, 15).with_window(3))
        .with_current_label(&rows[15]);
    session = session.with_model_target(
        "kaya/live-b",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "live-b".into(),
            provider_name: "Isolated-mock".into(),
            display: "Isolated-mock (live-b)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "当前在中下部、目标在末尾必须可达:{outcome:?} writes={:?}",
        session.writes
    );
    let downs = session
        .writes
        .iter()
        .filter(|key| matches!(key, RuntimeKey::Down))
        .count();
    assert!(downs > 0 && downs <= 8, "应先向下(较近):{downs}");
}

/// **滚动中途的截断必须跨帧聚合**:中间某帧出现过 `…` 截断行、而最终
/// (边界)帧已经没有它时,「没找到」仍然不能证明「不可选」→ `verify_failed`,
/// **不得**因最后一帧干净就报 `unsupported`。
#[test]
fn claude_narrow_truncation_seen_mid_scroll_is_not_unsupported() {
    let mut rows: Vec<String> = (1..=9)
        .map(|index| format!("Filler-{index:02} (filler-{index:02})"))
        .collect();
    rows.push("Isolated-mock (live-b)".to_string());
    // 长标签放在列表中部、视口只有 3 行:列表两端(最终边界帧)都看不到它。
    rows[4] = "Very-long-provider-name (very-long-model-id)".to_string();
    let mut session = claude_tui();
    session.commands.clear();
    session = session.command("/model", claude_narrow_picker(&rows, 0).with_window(3));
    session = session.with_model_target(
        "kaya/missing",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "missing".into(),
            provider_name: "Nope".into(),
            display: "Nope (missing)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/missing"), None, None),
    );
    assert_eq!(
        outcome.failed[0].code, "agent_runtime_verify_failed",
        "中途出现过截断行就不得报 unsupported(最后一帧干净也不行):{outcome:?}"
    );
    assert!(
        !session.writes.contains(&RuntimeKey::Char('s')),
        "不得提交:{:?}",
        session.writes
    );
}

/// **截断行不能证明「不可选」**:目标锚点在窄终端里被 TUI 截断成 `…` 时,
/// 逐字等值永远不成立 → 找不到只能是 not_proven(`verify_failed`),
/// **不能**报数据层 `unsupported`,更不能提交。
#[test]
fn claude_narrow_truncated_labels_are_not_data_layer_unsupported() {
    let mut session = claude_tui();
    session.commands.clear();
    session = session.command(
        "/model",
        claude_narrow_picker(
            &[
                "Aaa (x)".to_string(),
                "Very-long-provider-name (very-long-model-id)".to_string(),
            ],
            0,
        ),
    );
    session = session.with_model_target(
        "kaya/long",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "very-long-model-id".into(),
            provider_name: "Very-long-provider-name".into(),
            display: "Very-long-provider-name (very-long-model-id)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/long"), None, None),
    );
    assert_eq!(
        outcome.failed[0].code, "agent_runtime_verify_failed",
        "截断行无法证明不可选:{outcome:?}"
    );
    assert!(
        !session.writes.contains(&RuntimeKey::Char('s')),
        "不得提交:{:?}",
        session.writes
    );
}

/// **负例:未知 chrome**。列表与已证明 chrome 之间出现一条无法证明归属的
/// 行 → 区域整体拒绝(锚点块不跨未知行),不猜;**零方向键**。
#[test]
fn claude_narrow_region_rejects_unknown_chrome() {
    let unknown = "  ❯  2.  Filler-01 (filler-01) ✔  Custom model ·\n                                   configured by\n                                   kaya\n  ⇒ unexpected banner\n  ◐ Medium effort ←/→ to adjust\n\n  Enter to set as default · s to use this session\n  only · Esc to cancel\n";
    assert!(
        claude::footer_anchored_model_region(unknown).is_none(),
        "未知 chrome 必须截断区域(不跨到 Footer)"
    );
    let mut session = TransientReadSession::new(unknown, Vec::new());
    let mut drv = Driver::new(&mut session, "claude-code");
    let error = claude::scroll_model_picker(&mut drv, unknown, |_, _| false)
        .expect_err("未知 chrome 必须 fail-closed");
    assert_eq!(error.code, "agent_runtime_verify_failed");
    drop(drv);
    assert!(
        session.writes.is_empty(),
        "区域未证明(未知 chrome)时零方向键:{:?}",
        session.writes
    );
}

/// **负例:伪焦点**。两个编号选项都带行首 `❯`(一个不是真实焦点) →
/// 区域必须 fail-closed,不能任选一个当焦点。
#[test]
fn claude_narrow_region_rejects_two_focused_options() {
    let two = "  ❯ 2.  Filler-01 (filler-01) ✔  Custom model ·\n                                   configured by\n                                   kaya\n  ❯ 3.  Filler-02 (filler-02)     Custom model ·\n                                   configured by\n                                   kaya\n  ◐ Medium effort ←/→ to adjust\n\n  Enter to set as default · s to use this session\n  only · Esc to cancel\n";
    assert!(
        claude::footer_anchored_model_region(two).is_none(),
        "两个焦点行必须 fail-closed"
    );
}

/// **I1**:滚动中的**瞬时读失败**不是列表边界 —— 必须是 not_proven
/// (`verify_failed`),绝不能报数据层 `unsupported`。
#[test]
fn claude_model_scroll_read_failure_is_not_data_layer_unsupported() {
    let rows = claude_twenty_model_rows();
    let mut session = claude_tui();
    session.commands.retain(|(name, _)| name != "/model");
    session = session.command("/model", claude_twenty_model_picker(&rows, 0));
    // 打开序列(Text + Enter)之后,第一次滚动键的读屏就瞬时不可用。
    session = session.fail_reads_after_writes(3);
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(
        outcome.failed[0].code, "agent_runtime_verify_failed",
        "读失败不得变成数据层不支持:{outcome:?}"
    );
}

/// **I1**:滚动中的**写失败**(键没写出去)同样不是列表边界。
#[test]
fn claude_model_scroll_write_failure_is_not_data_layer_unsupported() {
    let rows = claude_twenty_model_rows();
    let mut session = claude_tui();
    session.commands.retain(|(name, _)| name != "/model");
    session = session.command("/model", claude_twenty_model_picker(&rows, 0));
    // 打开序列之后的第一个滚动键写入被拒。
    session = session.block_writes_after(2);
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(
        outcome.failed[0].code, "agent_runtime_verify_failed",
        "写失败不得变成数据层不支持:{outcome:?}"
    );
}

/// 读屏脚本 + 瞬时标记:锁定 `press_list_boundary` 对 `Ok(None)` 的来源区分
/// (真无变化 vs 瞬时耗尽)。
struct TransientReadSession {
    screen: String,
    reads: std::collections::VecDeque<(Option<String>, bool)>,
    transient: std::sync::atomic::AtomicBool,
    writes: Vec<RuntimeKey>,
    base: Instant,
}

impl TransientReadSession {
    fn new(screen: &str, reads: Vec<(Option<String>, bool)>) -> Self {
        Self {
            screen: screen.to_string(),
            reads: reads.into_iter().collect(),
            transient: std::sync::atomic::AtomicBool::new(false),
            writes: Vec::new(),
            base: Instant::now(),
        }
    }
}

impl RuntimeSession for TransientReadSession {
    fn agent_id(&self) -> &str {
        "claude-code"
    }
    fn state(&self) -> RuntimeSessionState {
        RuntimeSessionState::Idle
    }
    fn last_read_transient(&self) -> bool {
        self.transient.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn read_screen(&mut self) -> Result<String, String> {
        Ok(self.screen.clone())
    }
    fn monotonic_now(&self) -> Instant {
        self.base
    }
    fn read_screen_within(&mut self, _timeout: Duration) -> Result<Option<String>, String> {
        let (next, transient) = self.reads.pop_front().unwrap_or((None, false));
        self.transient
            .store(transient, std::sync::atomic::Ordering::SeqCst);
        match next {
            Some(screen) => {
                self.screen = screen.clone();
                Ok(Some(screen))
            }
            None => Ok(None),
        }
    }
    fn write_key(&mut self, key: RuntimeKey) -> Result<(), String> {
        self.writes.push(key);
        Ok(())
    }
    fn verified_status(&mut self) -> Result<AgentUiStatus, String> {
        Ok(AgentUiStatus::default())
    }
    fn instance_generation(&self) -> String {
        "1:0".to_string()
    }
    fn model_target(&mut self, _alias: &str) -> Result<Option<ModelTarget>, String> {
        Ok(None)
    }
}

/// **I1-R**:`Ok(None)` + 瞬时标记 = 现场不可读,绝不能当列表边界;
/// 下一次**干净**的 `Ok(None)` 仍必须被识别为边界。
#[test]
fn press_list_boundary_distinguishes_transient_exhaustion_from_a_real_boundary() {
    let mut session = TransientReadSession::new("  picker\n", vec![(None, true), (None, false)]);
    let mut drv = Driver::new(&mut session, "claude-code");
    let error = drv
        .press_list_boundary(RuntimeKey::Down)
        .expect_err("瞬时耗尽的 None 不是边界");
    assert_eq!(error.code, "agent_runtime_verify_failed");
    let boundary = drv
        .press_list_boundary(RuntimeKey::Down)
        .expect("随后真「没变化」仍是边界");
    assert!(boundary.is_none());
    drop(drv);
    assert_eq!(session.writes.len(), 2, "{:?}", session.writes);
}

/// **I1-R**:滚动层同样区分 —— 瞬时耗尽 → `verify_failed`(不是 unsupported);
/// 之后**连续两次**干净的无变化才返回「真实边界」(单次可能是吞键 / 慢重绘,
/// 见 [`a_single_unchanged_frame_is_not_a_confirmed_list_boundary`])。
#[test]
fn scroll_model_picker_transient_none_fails_then_clean_none_is_boundary() {
    let picker = "  ❯  1.  Filler-01 (filler-01)\n     2.  Filler-02 (filler-02)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    let mut transient_session = TransientReadSession::new(picker, vec![(None, true)]);
    let mut drv = Driver::new(&mut transient_session, "claude-code");
    let error = claude::scroll_model_picker(&mut drv, picker, |_, _| false)
        .expect_err("瞬时耗尽的 None 必须 verify_failed");
    assert_eq!(error.code, "agent_runtime_verify_failed");
    drop(drv);

    // 两次干净的无变化:第一次只是候选,第二次才确认边界。
    // 2026-11-21(台账 249 / 复审):前提是该方向先见过**焦点编号真实位移**
    // —— 初始焦点第 2 行、方向「先上」,第一键编号 2 → 1,随后的连续
    // 两次无变化才是边界证明。
    let clean_picker = focus_moved_frame(2);
    let mut clean_session = TransientReadSession::new(
        &clean_picker,
        vec![
            (Some(focus_moved_frame(1)), false),
            (None, false),
            (None, false),
        ],
    );
    let mut drv = Driver::new(&mut clean_session, "claude-code");
    let search = claude::scroll_model_picker(&mut drv, &clean_picker, |_, _| false)
        .expect("真实位移后的连续两次干净的无变化必须能当边界");
    assert!(!search.found, "没有目标行");
    assert!(search.saw_boundary, "真实边界必须被识别");
}

/// 一张仍然合法、但每帧都在变的模型 picker(模拟「滚动还在继续 / TUI 在
/// 重绘」:读得到新帧,但永远凑不出「连续两次无变化」)。
fn moving_picker_frame(index: usize) -> String {
    format!(
        "  ❯  1.  Filler-01 (filler-{index:02})\n     2.  Filler-02 (filler-02)\n  Enter to set as default · s to use this session only · Esc to cancel\n"
    )
}

/// 焦点**编号真实位移**的 picker 帧:行首 `❯` 跟着焦点走(1 起)。
/// TransientReadSession 的正向滚动脚本必须按对应方向移动焦点编号,
/// 不能拿 label 变化冒充位移(复审 2026-11-21)。
fn focus_moved_frame(focus: usize) -> String {
    let row1 = if focus == 1 {
        "  ❯  1.  Filler-01 (filler-01)"
    } else {
        "     1.  Filler-01 (filler-01)"
    };
    let row2 = if focus == 2 {
        "  ❯  2.  Filler-02 (filler-02)"
    } else {
        "     2.  Filler-02 (filler-02)"
    };
    format!(
        "{row1}\n{row2}\n  Enter to set as default · s to use this session only · Esc to cancel\n"
    )
}

/// **回归(独立复审 2026-11-17)**:滚动层**单次**画面无变化不能确认列表边界。
///
/// TUI 可能吞键或慢重绘:一次 `Ok(None)` 只是「这一帧没动」,不代表列表到
/// 底。旧实现任意一次 `Ok(None)` 就置 `saw_boundary`,另一侧还没扫完时
/// `focus_claude_model_row` 会把「没找到」误报成数据层 `unsupported`
/// (用户看到「模型不支持」,实际只是没扫完)。
#[test]
fn a_single_unchanged_frame_is_not_a_confirmed_list_boundary() {
    let picker = "  ❯  1.  Filler-01 (filler-01)\n     2.  Filler-02 (filler-02)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    // 两侧各一次无变化,中间夹着成功新帧:旧实现两次都直接换方向并误报
    // 边界;新实现不确认边界,最终按列表预算收敛为 verify_failed。
    let mut reads: Vec<(Option<String>, bool)> = vec![
        (None, false),
        (Some(moving_picker_frame(0)), false),
        (None, false),
    ];
    for index in 1..128 {
        reads.push((Some(moving_picker_frame(index)), false));
    }
    let mut session = TransientReadSession::new(picker, reads);
    let mut drv = Driver::new(&mut session, "claude-code");
    let error = claude::scroll_model_picker(&mut drv, picker, |_, _| false)
        .expect_err("单次无变化不是边界:预算耗尽必须 verify_failed,不得报 unsupported");
    assert_eq!(error.code, "agent_runtime_verify_failed");
}

/// **回归(独立复审 2026-11-17)**:连续两次「键已写、画面没变化」仍必须
/// 被识别为真实列表边界(不因上一处收紧而永远判不出边界)。
///
/// 2026-11-21(台账 249)补充前提:该方向必须先见过**真实选项/焦点位移**
/// —— 本用例的第一步滚动真实移动了列表(新帧的选项指纹不同),随后的
/// 连续两次无变化才是边界证明。
#[test]
fn two_consecutive_unchanged_frames_confirm_a_real_list_boundary() {
    // 初始焦点在第 2 行:方向策略「先上」,第一键把焦点编号 2 → 1
    // (真实位移),随后连续两次干净的无变化 → 边界证明成立。
    let picker = focus_moved_frame(2);
    let reads: Vec<(Option<String>, bool)> = vec![
        (Some(focus_moved_frame(1)), false),
        (None, false),
        (None, false),
    ];
    let mut session = TransientReadSession::new(&picker, reads);
    let mut drv = Driver::new(&mut session, "claude-code");
    let search = claude::scroll_model_picker(&mut drv, &picker, |_, _| false)
        .expect("真实位移后的连续两次无变化必须能确认边界");
    assert!(!search.found, "没有目标行");
    assert!(
        search.saw_boundary,
        "焦点编号真实位移 + 连续两次无变化 = 真实边界"
    );
}

/// **负例(台账 249)**:TUI 把**两个方向**的方向键都吞掉(键已写、画面
/// 永远不变)时,「连续两次无变化」**不构成**边界证明 —— 该方向从未见过
/// 真实位移,列表可能根本没动。两侧都扫不出位移 → `saw_boundary` 保持
/// false,「没找到」只能按 not_proven(`verify_failed`)交付,绝不能误报
/// 数据层 `unsupported`。
#[test]
fn scroll_model_picker_swallowed_keys_in_both_directions_are_not_a_boundary() {
    let picker = "  ❯  1.  Filler-01 (filler-01)\n     2.  Filler-02 (filler-02)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    // 读队列空:每次方向键写入后画面都「无变化」。
    let mut session = TransientReadSession::new(picker, Vec::new());
    let mut drv = Driver::new(&mut session, "claude-code");
    let search = claude::scroll_model_picker(&mut drv, picker, |_, _| false)
        .expect("吞键不是读失败:滚动有界收敛并返回结果");
    assert!(!search.found, "没有目标行");
    assert!(
        !search.saw_boundary,
        "两侧都没见过真实位移:两次 unchanged 不能当边界证明(纯吞键)"
    );
}

/// footer 里只有 spinner / chrome 变化的帧:画面确实变了(不是吞键),
/// 但编号逻辑行与焦点行都没动 —— 这不是「列表在滚动」。随后连续两次
/// 无变化同样**不构成**边界证明(台账 249:只有真实选项/焦点位移才算)。
#[test]
fn scroll_model_picker_chrome_only_changes_are_not_real_movement() {
    let picker = "  ❯  1.  Filler-01 (filler-01)\n     2.  Filler-02 (filler-02)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    let chrome_only = |index: usize| {
        let spinner = ["◐", "◓", "◑", "◒"][index % 4];
        format!(
            "  ❯  1.  Filler-01 (filler-01)\n     2.  Filler-02 (filler-02)\n  {spinner} Enter to set as default · s to use this session only · Esc to cancel\n"
        )
    };
    // 方向一:三帧 chrome-only 变化(选项/焦点不动),再两次无变化;
    // 方向二:直接两次无变化。
    let reads: Vec<(Option<String>, bool)> = vec![
        (Some(chrome_only(0)), false),
        (Some(chrome_only(1)), false),
        (Some(chrome_only(2)), false),
        (None, false),
        (None, false),
        (None, false),
        (None, false),
    ];
    let mut session = TransientReadSession::new(picker, reads);
    let mut drv = Driver::new(&mut session, "claude-code");
    let search = claude::scroll_model_picker(&mut drv, picker, |_, _| false)
        .expect("chrome 重绘不是读失败:滚动有界收敛并返回结果");
    assert!(!search.found, "没有目标行");
    assert!(
        !search.saw_boundary,
        "chrome-only 变化不是真实位移:两次 unchanged 不能当边界证明"
    );
}

/// **负例(复审 2026-11-21)**:两帧之间只有 label / `✔` 变化(当前模型
/// 标记刷新、折行重绘、行文案微调),焦点**编号**没变 —— 这不是焦点位移,
/// 随后两次 unchanged 不构成边界证明。
#[test]
fn scroll_model_picker_label_or_marker_change_is_not_movement() {
    let picker = "  ❯  1.  Filler-01 (filler-01)\n     2.  Filler-02 (filler-02)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    // 同焦点(编号 1):先多一个 `✔` 当前模型标记,再改行标签。
    let marked = "  ❯  1.  Filler-01 (filler-01) ✔  Custom model ·\n     2.  Filler-02 (filler-02)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    let renamed = "  ❯  1.  Filler-01-renamed (filler-01)\n     2.  Filler-02 (filler-02)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    let reads: Vec<(Option<String>, bool)> = vec![
        (Some(marked.to_string()), false),
        (Some(renamed.to_string()), false),
        (None, false),
        (None, false),
        (None, false),
        (None, false),
    ];
    let mut session = TransientReadSession::new(picker, reads);
    let mut drv = Driver::new(&mut session, "claude-code");
    let search = claude::scroll_model_picker(&mut drv, picker, |_, _| false)
        .expect("label/✔ 重绘不是读失败:滚动有界收敛并返回结果");
    assert!(!search.found, "没有目标行");
    assert!(
        !search.saw_boundary,
        "label/✔ 变化不是焦点编号位移:两次 unchanged 不能当边界证明"
    );
}

/// **负例(复审 2026-11-21)**:「最新帧焦点未知不确认边界」—— 该方向
/// 先有一次真实上移(编号 2 → 1),随后一帧焦点标记暂缺(重绘中,区域
/// 仍可识别),再连续两次无变化。位移证据成立,但**最新帧**读不出唯一
/// 焦点 → 不知道自己停在哪儿,边界不确认(not_proven)。
#[test]
fn scroll_model_picker_unknown_focus_at_boundary_is_not_confirmed() {
    // 带标题帧走 discover_region(不要求唯一焦点),焦点暂缺的帧才能
    // 作为「焦点未知但区域可读」的形态进入滚动。
    let titled = |focus: Option<usize>| {
        let row1 = if focus == Some(1) {
            "  ❯  1.  Filler-01 (filler-01)"
        } else {
            "     1.  Filler-01 (filler-01)"
        };
        let row2 = if focus == Some(2) {
            "  ❯  2.  Filler-02 (filler-02)"
        } else {
            "     2.  Filler-02 (filler-02)"
        };
        format!("  Select model\n{row1}\n{row2}\n  Enter to set as default · s to use this session only · Esc to cancel\n")
    };
    let picker = titled(Some(2));
    let reads: Vec<(Option<String>, bool)> = vec![
        (Some(titled(Some(1))), false), // 真实上移:编号 2 → 1
        (Some(titled(None)), false),    // 焦点标记暂缺(焦点未知)
        (None, false),
        (None, false),
        (None, false),
        (None, false),
    ];
    let mut session = TransientReadSession::new(&picker, reads);
    let mut drv = Driver::new(&mut session, "claude-code");
    let search = claude::scroll_model_picker(&mut drv, &picker, |_, _| false)
        .expect("焦点暂缺不是读失败:滚动有界收敛并返回结果");
    assert!(!search.found, "没有目标行");
    assert!(
        !search.saw_boundary,
        "最新帧焦点未知:即使有早前的位移证据也不确认边界"
    );
}

/// **I2**:区域**从未证明**时一个方向键都不能发(不能把 ↓/↑ 打进
/// composer / 用户草稿)。
#[test]
fn scroll_model_picker_sends_no_arrow_keys_without_a_proven_picker_region() {
    let mut session = claude_tui(); // 空闲画面:没有模型 picker 区域
    let mut drv = Driver::new(&mut session, "claude-code");
    let error = claude::scroll_model_picker(&mut drv, "  ❯ /model\n", |_, _| false)
        .expect_err("区域未证明必须 verify_failed");
    assert_eq!(error.code, "agent_runtime_verify_failed");
    drop(drv);
    assert!(
        session.writes.is_empty(),
        "未证明 picker 区域前不得发方向键:{:?}",
        session.writes
    );
}

/// 极简会话:首帧是合法模型 picker,写出一个键之后画面变成 composer
/// (区域丢失)。
struct PickerThenComposer {
    screen: String,
    after_write: String,
    writes: Vec<RuntimeKey>,
    base: Instant,
}

impl RuntimeSession for PickerThenComposer {
    fn agent_id(&self) -> &str {
        "claude-code"
    }
    fn state(&self) -> RuntimeSessionState {
        RuntimeSessionState::Idle
    }
    fn read_screen(&mut self) -> Result<String, String> {
        Ok(self.screen.clone())
    }
    fn monotonic_now(&self) -> Instant {
        self.base
    }
    fn read_screen_within(&mut self, _timeout: Duration) -> Result<Option<String>, String> {
        if self.writes.is_empty() {
            return Ok(None);
        }
        if self.screen == self.after_write {
            return Ok(None);
        }
        self.screen = self.after_write.clone();
        Ok(Some(self.screen.clone()))
    }
    fn write_key(&mut self, key: RuntimeKey) -> Result<(), String> {
        self.writes.push(key);
        Ok(())
    }
    fn verified_status(&mut self) -> Result<AgentUiStatus, String> {
        Ok(AgentUiStatus::default())
    }
    fn instance_generation(&self) -> String {
        "1:0".to_string()
    }
    fn model_target(&mut self, _alias: &str) -> Result<Option<ModelTarget>, String> {
        Ok(None)
    }
}

/// **I2**:滚动中区域**丢失** → 立即 verify_failed,不再继续发方向键。
#[test]
fn scroll_model_picker_stops_when_the_region_disappears_mid_scroll() {
    let picker = "  ❯  1.  Filler-01 (filler-01)\n     2.  Filler-02 (filler-02)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    let composer = "  ❯ /model\n";
    let mut session = PickerThenComposer {
        screen: picker.to_string(),
        after_write: composer.to_string(),
        writes: Vec::new(),
        base: Instant::now(),
    };
    let mut drv = Driver::new(&mut session, "claude-code");
    let error = claude::scroll_model_picker(&mut drv, picker, |_, _| false)
        .expect_err("区域丢失必须 verify_failed");
    assert_eq!(error.code, "agent_runtime_verify_failed");
    drop(drv);
    assert_eq!(
        session.writes.len(),
        1,
        "区域丢失后不得继续发方向键:{:?}",
        session.writes
    );
    assert!(
        matches!(session.writes[0], RuntimeKey::Up | RuntimeKey::Down),
        "第一键必须是方向键(方向由 I-2 策略决定):{:?}",
        session.writes
    );
}

/// 连续锚点上界:**不跨空行**(页脚上方的空行之后是 composer / 对话)。
#[test]
fn footer_anchored_model_region_does_not_cross_blank_lines() {
    let blank_above_footer = "  Filler-01 (filler-01)\n  ❯ Isolated-mock (live-b)\n\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    assert!(
        claude::footer_anchored_model_region(blank_above_footer).is_none(),
        "空行必须截断区域上界"
    );
}

/// 区域里出现**两个**焦点行(第二个也在区域内)→ 歧义 → fail-closed。
#[test]
fn footer_anchored_model_region_rejects_two_focus_rows_inside_the_region() {
    let two = "  ❯ Filler-01 (filler-01)\n  ❯ Isolated-mock (live-b)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    assert!(claude::footer_anchored_model_region(two).is_none());
}

/// 共享 `focus_picker_row` 的硬前提:**没有焦点标记连 picker 都不开**。
#[test]
fn claude_model_focus_requires_focus_markers_before_opening_the_picker() {
    let mut session = claude_tui();
    let spec = PickerSpec {
        open: vec![RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
        commit: RuntimeKey::Char('s'),
        labels: vec!["live-b".into(), "kaya/live-b".into()],
        exclude: Vec::new(),
        focus_markers: Vec::new(),
        evidence: &["Select model"],
        footer: &["Esc to cancel"],
        close_markers: Vec::new(),
        filterable: false,
        command_menu: None,
        separator_when_footer_missing: false,
    };
    let mut drv = Driver::new(&mut session, "claude-code");
    let error =
        claude::focus_claude_model_row(&mut drv, &spec).expect_err("没有焦点标记必须 unsupported");
    assert_eq!(error.code, "agent_runtime_unsupported");
    drop(drv);
    assert!(
        session.writes.is_empty(),
        "不得打开 picker:{:?}",
        session.writes
    );
}

/// 只读基线探测:当前模型行(✔)不在首屏时,必须有界滚动把它带进
/// 可见区再反查目录别名;仍然只发 `/model` + Enter + Escape,不按 `s`。
#[test]
fn claude_probe_scrolls_to_current_model_when_it_is_off_screen() {
    let rows = claude_twenty_model_rows();
    let current = rows[12].clone();
    let mut session = claude_tui().with_current_label(&current);
    session.commands.retain(|(name, _)| name != "/model");
    session = session.command("/model", claude_twenty_model_picker(&rows, 0));
    let probe_rows = vec![
        probe_model_row("kaya/live-a", &["Filler-01 (filler-01)"]),
        probe_model_row("kaya/live-b", &["Isolated-mock (live-b)"]),
        probe_model_row("kaya/filler-13", &["Filler-13 (filler-13)"]),
    ];
    let value = claude_probe_to(&mut session, &probe_rows).expect("滚动到 ✔ 行后应读到当前别名");
    assert_eq!(value, "kaya/filler-13");
    assert!(
        session
            .writes
            .iter()
            .all(|key| !matches!(key, RuntimeKey::Char('s'))),
        "探测绝不按提交键:{:?}",
        session.writes
    );
}

/// 标题缺失时的区域上界必须**严格**:composer、其它弹层、混入的第二个
/// 焦点行都不能被当成模型 picker 区域。
#[test]
fn footer_anchored_model_region_rejects_composer_and_other_overlays() {
    // 普通 composer:没有模型页脚。
    assert!(
        claude::footer_anchored_model_region("  ❯ /model\n  ❯\n").is_none(),
        "composer 不得被当成 picker"
    );
    // /effort 弹层:footer 只有 Esc to cancel / confirm,没有 set as default。
    let effort = "  Effort\n  ❯ low   medium   [ high ]\n  ←/→ to adjust · Enter to confirm · s for this session only · Esc to cancel\n";
    assert!(
        claude::footer_anchored_model_region(effort).is_none(),
        "/effort 弹层不得被当成模型 picker"
    );
    // composer 的 ❯ 混进模型弹层上方 → 两个焦点行 = 歧义 → 拒绝。
    let mixed = "  ❯ /model\n  Isolated-mock (live-b)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    assert!(
        claude::footer_anchored_model_region(mixed).is_none(),
        "多个焦点行必须 fail-closed"
    );
    // 正常形态:只看页脚之上的**编号选项块**;更上面的对话行被上界排除。
    let ok = "  earlier chat line\n  ...\n  ❯  1.  Filler-01 (filler-01)\n     2.  Isolated-mock (live-b)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    let region = claude::footer_anchored_model_region(ok).expect("严格页脚 + 编号行必须被识别");
    let lines: Vec<&str> = region.lines(ok).map(|(_, line)| line).collect();
    assert!(
        lines.iter().all(|line| line.contains('(')),
        "区域里只能有编号选项行:{lines:?}"
    );
}

/// 成功路径不得打任何区域诊断短码(避免把正常帧污染成「像失败」)。
#[test]
fn footer_anchored_model_region_is_silent_on_success() {
    crate::verify_trace::clear_driver_gate_calls();
    let ok = "  earlier chat line\n  ...\n  ❯  1.  Filler-01 (filler-01)\n     2.  Isolated-mock (live-b)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    assert!(claude::footer_anchored_model_region(ok).is_some());
    assert!(
        crate::verify_trace::driver_gate_calls().is_empty(),
        "成功路径不得打诊断短码"
    );
}

/// 真实 run 753a3ab7f158 的窄终端形态:**两行页脚 + 折行编号行 + 已证明
/// chrome 必须被接受**(这是 §18 的生产修复);只留零正文的接纳分支短码。
#[test]
fn footer_anchored_model_region_accepts_the_wrapped_narrow_footer() {
    crate::verify_trace::clear_driver_gate_calls();
    let wrapped = "  ❯  2.  isolated mock (live-a) ✔  Custom model ·\n                                   configured by\n                                   kaya\n     3.  isolated mock (live-b)    Custom model ·\n                                   configured by\n                                   kaya\n     … +16 models\n\n  ◐ Medium effort ←/→ to adjust\n\n  Enter to set as default · s to use this session\n  only · Esc to cancel\n";
    let region =
        claude::footer_anchored_model_region(wrapped).expect("两行页脚 + 编号行必须被接受");
    let lines: Vec<&str> = region.lines(wrapped).map(|(_, line)| line).collect();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("isolated mock (live-a)")),
        "区域必须包含编号选项:{lines:?}"
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("Medium effort") || line.contains("Esc to cancel")),
        "chrome / 页脚不得进入选项区域:{lines:?}"
    );
    let gates = crate::verify_trace::driver_gate_calls();
    assert_eq!(
        gates,
        vec!["claude_model_region_footer_split"],
        "只留接纳分支的零正文短码:{gates:?}"
    );
}

/// 页脚正常但正上方是空行 → `anchors_missing`(零正文)。
#[test]
fn footer_anchored_model_region_flags_a_missing_anchor_block() {
    crate::verify_trace::clear_driver_gate_calls();
    let blank_above = "  ❯ Filler-01 (filler-01)\n\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    assert!(claude::footer_anchored_model_region(blank_above).is_none());
    let gates = crate::verify_trace::driver_gate_calls();
    assert_eq!(
        gates,
        vec!["claude_model_region_anchors_missing"],
        "只打锚点块为空,不得报页脚 / 焦点类:{gates:?}"
    );
}

/// 页脚紧邻行是**非空的非锚点行**(多行描述末行 / 裸 provider 名 / 汇总行)
/// → 在 `anchors_missing` 之外再打 `anchors_blocked`(与「紧邻行是空行」区
/// 分开;零正文,不输出行内容)。
#[test]
fn footer_anchored_model_region_flags_a_non_anchor_row_blocking_the_block() {
    crate::verify_trace::clear_driver_gate_calls();
    let blocked = "  ❯ Filler-01 (filler-01)\n  Custom model · configured by kaya\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    assert!(claude::footer_anchored_model_region(blocked).is_none());
    let gates = crate::verify_trace::driver_gate_calls();
    assert_eq!(
        gates,
        vec![
            "claude_model_region_anchors_blocked",
            "claude_model_region_anchors_missing"
        ],
        "非锚行阻断必须与空行阻断区分:{gates:?}"
    );
}

/// 区域里没有焦点行 / 有多个焦点行 → 两个固定短码(不输出计数)。
#[test]
fn footer_anchored_model_region_flags_focus_zero_and_multiple() {
    crate::verify_trace::clear_driver_gate_calls();
    let no_focus = "     1.  Filler-01 (filler-01)\n     2.  Filler-02 (filler-02)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    assert!(claude::footer_anchored_model_region(no_focus).is_none());
    assert_eq!(
        crate::verify_trace::driver_gate_calls(),
        vec!["claude_model_region_focus_missing"]
    );

    crate::verify_trace::clear_driver_gate_calls();
    let two_focus = "  ❯  1.  Filler-01 (filler-01)\n  ❯  2.  Isolated-mock (live-b)\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    assert!(claude::footer_anchored_model_region(two_focus).is_none());
    assert_eq!(
        crate::verify_trace::driver_gate_calls(),
        vec!["claude_model_region_focus_ambiguous"]
    );
}

/// Claude 模型切换必须走 picker 的 session-only `s`,绝不按会写默认值的
/// Enter,也绝不发 `/model <name>` 直参形式。
#[test]
fn claude_model_uses_session_only_key() {
    let mut session = claude_tui();
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/deepseek-flash"), None, None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    // 提交键必须是 `s`。
    assert!(session.writes.contains(&RuntimeKey::Char('s')));
    // picker 开着时一次 Enter 都不能有(Enter = 写成新会话默认模型)。
    assert_eq!(session.enter_in_picker, 0);
    // 也绝不能发 `/model <name>` 直参形式(会写默认值)。
    assert!(
        !session.writes.iter().any(
            |key| matches!(key, RuntimeKey::Text(text) if text.contains("kaya/deepseek-flash"))
        ),
        "不得发 `/model <name>` 直参形式"
    );
}

/// Claude 的 `/model` 直参命令不得被当成别名来发(只有裸 `/model`)。
#[test]
fn claude_only_sends_bare_model_command() {
    let mut session = claude_tui();
    apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/deepseek-flash"), None, None),
    );
    let texts: Vec<String> = session
        .writes
        .iter()
        .filter_map(|key| match key {
            RuntimeKey::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    // 只有裸 `/model`(核验时重开 picker 会再发一次,但仍是裸命令)。
    assert!(!texts.is_empty());
    assert!(texts.iter().all(|text| text == "/model"), "{texts:?}");
}

/// Claude 思考档位走 `/effort` slider 的 session-only `s`。
#[test]
fn claude_effort_uses_slider_session_only_key() {
    let mut session = claude_tui();
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(session.writes.contains(&RuntimeKey::Char('s')));
    assert!(session.writes.contains(&RuntimeKey::Right));
    // slider 开着时不得按 Enter(那是「存为默认档位」)。
    assert_eq!(session.enter_in_picker, 0);
    let texts: Vec<String> = session
        .writes
        .iter()
        .filter_map(|key| match key {
            RuntimeKey::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(!texts.is_empty());
    assert!(texts.iter().all(|text| text == "/effort"), "{texts:?}");
}

/// Claude slider 调不动档位时:不得提交(否则会把**别的**档位应用出去)。
#[test]
fn claude_effort_does_not_commit_when_level_not_reached() {
    let mut session = claude_tui().freeze_slider();
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert!(
        !session.writes.contains(&RuntimeKey::Char('s')),
        "没走到目标档位就不许提交"
    );
}

/// Claude Permission:Shift+Tab 有界切换到目标模式。
#[test]
fn claude_permission_cycles_with_shift_tab() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = claude_tui();
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(None, None, Some("plan")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(session.writes.contains(&RuntimeKey::BackTab));
    assert_eq!(session.status.permission.as_deref(), Some("plan"));
    // Shift+Tab 是真实的原生交互序列:与 picker 路径同款的零正文标记
    // 恰好一次(与 codex 直参同款证据口径)。
    assert_eq!(crate::verify_trace::open_sequence_calls() - before, 1);
}

/// 已是目标模式 → 零按键零标记(无变化提交不算交互序列)。
#[test]
fn claude_permission_already_at_target_writes_nothing() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = claude_tui(); // 状态栏权限默认 manual
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(None, None, Some("manual")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(
        !session.writes.contains(&RuntimeKey::BackTab),
        "已是目标模式时不许按 Shift+Tab:{:?}",
        session.writes
    );
    assert_eq!(crate::verify_trace::open_sequence_calls() - before, 0);
}

/// Claude 的目标 Permission 不在循环里 → unsupported(不盲按到底)。
#[test]
fn claude_permission_out_of_cycle_is_unsupported() {
    let mut session = claude_tui();
    session.permission_cycle = vec!["manual".into(), "accept edits".into()];
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(None, None, Some("auto")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
}

// ============================================================================
// Kimi Code
// ============================================================================

/// Kimi 模型切换必须用 **`Alt+S`(session-only)** —— `Enter` 会写成默认模型。
#[test]
fn kimi_model_uses_session_only_key() {
    let mut session = kimi_tui();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert!(session.writes.contains(&RuntimeKey::Alt('s')));
    assert_eq!(session.enter_in_picker, 0, "不得用 Enter 提交模型选择");
    let texts: Vec<String> = session
        .writes
        .iter()
        .filter_map(|key| match key {
            RuntimeKey::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(texts.iter().all(|text| text == "/model"), "{texts:?}");
}

/// Kimi 模型字段:**命令菜单证明不了就不发 Enter**(不得盲发)。
///
/// 真机形态(2026-11-11):正文 `/model` 落地后 TUI 把命令菜单**重绘**
/// 出来,开 picker 的 Enter 必须基于**那一帧**(`→ model` 唯一高亮)发 ——
/// 命令回显(旧帧)证明不了 Enter 会落在哪条命令上。
///
/// 命令菜单证明不了 → 模型字段零 Enter、字段级失败。
#[test]
fn kimi_model_does_not_open_the_picker_without_a_command_menu_proof() {
    let mut session = kimi_tui().without_command_menu();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    // 正文发了(那是开 picker 的必要输入),但 **Enter 一次都没发**。
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Enter))
            .count(),
        0,
        "命令菜单证明不了时不得发 Enter: {:?}",
        session.writes
    );
}

/// Kimi 思考档位:`/effort` picker + `Alt+S`(session-only)。
#[test]
fn kimi_effort_uses_session_only_key() {
    let mut session = kimi_tui();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("max"), None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(session.writes.contains(&RuntimeKey::Alt('s')));
    assert!(session.writes.contains(&RuntimeKey::Right));
    let texts: Vec<String> = session
        .writes
        .iter()
        .filter_map(|key| match key {
            RuntimeKey::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(texts.iter().all(|text| text == "/effort"), "{texts:?}");
}

/// 思考档位的核验**不依赖状态栏**:重开 `/effort` picker 读当前档位
/// (方括号),并**证明**重开的 picker 关了。
///
/// 2026-11-06 隔离复核:Kimi Code 2.5.0 的 footer **只在模型声明了思考
/// 能力时**才渲染 `thinking:` 段 —— 状态栏不是可靠的档位来源;picker 的
/// 当前档位与模型能力无关,始终在。
#[test]
fn kimi_effort_is_verified_by_reopening_the_picker() {
    let mut session = kimi_tui();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("max"), None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    // picker 被打开两次:一次选中,一次**核验时重开**。
    assert_eq!(
        session
            .opened
            .iter()
            .filter(|field| **field == RuntimeConfigField::Thinking)
            .count(),
        2,
        "{:?}",
        session.opened
    );
    // 提交键仍是 `Alt+S`(session-only),不是 Enter。
    assert!(session.writes.contains(&RuntimeKey::Alt('s')));
    assert_eq!(session.enter_in_picker, 0, "不得用 Enter 提交档位");
}

/// 核验时重开的 picker 显示**别的**档位 → 字段失败(不得算生效)。
#[test]
fn kimi_effort_fails_when_reopened_picker_shows_another_level() {
    let mut session = kimi_tui().stale_reopen();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("max"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Thinking);
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

// ─── Task 6G:Kimi `/effort` 与 `/permission` 的「/ 命令菜单」闸 ─────────
//
// 真机事实(2026-11-11 隔离探针:Kimi Code 2.5.3,52 列窄终端,**已建立
// 会话**,隔离 HOME + 本机回环 mock provider;正文落地后的那一帧):
//
//   正文 `/effort` 落地 → 屏上先出现 composer 回显(旧帧)→ TUI 随后把
//   「/ 命令菜单」重绘出来:
//
//   │ > /effort                                      │
//   │   → effort      Switch thinking effort         │
//
//   正文 `/permission` 落地 → 同形,唯一高亮就是目标命令:
//
//   │ > /permission                                  │
//   │   → permission  Select permission mode         │
//
// 与 `/model` 同形(唯一 `→` + 高亮行就是目标命令)→ 开 picker 的 Enter
// 必须基于**证明菜单**的那一帧发:命令回显(旧帧)证明不了 Enter 会落在
// 哪条命令上,真机上还会被写闸按「屏幕已变」拒掉。

/// 开 picker 的那个 Enter 必须基于**证明命令菜单**的那一帧。
fn first_enter_evidence(session: &FakeTui) -> String {
    session
        .writes_with_evidence
        .iter()
        .find(|(key, _)| matches!(key, RuntimeKey::Enter))
        .map(|(_, frame)| frame.clone())
        .expect("必须发过 Enter")
}

/// `/effort`:命令菜单**晚**于正文回显出现时,开 picker 的 Enter 必须等到
/// 证明菜单(`→ effort` 唯一高亮)的那一帧才发。
#[test]
fn kimi_effort_opens_the_picker_from_a_command_menu_frame() {
    let mut session = kimi_tui().with_menu_delay(3);
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    let evidence = first_enter_evidence(&session);
    assert!(
        evidence.contains("→ effort"),
        "开 picker 的 Enter 必须基于证明命令菜单的帧: {evidence}"
    );
}

/// `/permission`:同形 —— 唯一高亮是 `→ permission`。
#[test]
fn kimi_permission_opens_the_picker_from_a_command_menu_frame() {
    let mut session = kimi_tui().with_menu_delay(3);
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, None, Some("ask when needed")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    let evidence = first_enter_evidence(&session);
    assert!(
        evidence.contains("→ permission"),
        "开 picker 的 Enter 必须基于证明命令菜单的帧: {evidence}"
    );
}

/// 命令菜单**始终没画出来** → 两个字段都**零 Enter**(fail closed)。
///
/// 命令回显(旧帧)证明不了 Enter 会落在哪条命令上:盲发会把命令跑在
/// 别的命令上(实测 `/model` 的真实事故形态)。
#[test]
fn kimi_effort_and_permission_send_no_enter_without_a_command_menu_proof() {
    for (patch, field) in [
        (
            patch_of(None, Some("xhigh"), None),
            RuntimeConfigField::Thinking,
        ),
        (
            patch_of(None, None, Some("ask when needed")),
            RuntimeConfigField::Permission,
        ),
    ] {
        let mut session = kimi_tui().without_command_menu();
        let outcome = apply_to("kimi-code", &mut session, &patch);
        assert!(outcome.applied.is_empty(), "{outcome:?}");
        assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
        assert_eq!(outcome.failed[0].field, field);
        assert_eq!(
            session
                .writes
                .iter()
                .filter(|key| matches!(key, RuntimeKey::Enter))
                .count(),
            0,
            "命令菜单证明不了时不得发 Enter: {:?}",
            session.writes
        );
    }
}

// ─── Task 6G 续:真机 run 0c32b1150cbd 暴露的两个生产缺口 ─────────────
//
// G1 —— **弹层分几帧画**:标题/提示行先到,选项行/档位行后到。
//   真机帧(52 列,同一 pane 的 PTY 日志):
//
//   ```text
//    Select permission mode
//    ↑↓ navigate · Enter select · Esc cancel
//    ❯ Always Ask ← current
//      Auto-read only; everything else needs your
//      approval first.
//      Ask When Needed
//   ```
//
//   区域(标题+提示行)一旦可发现,`open_picker` 就返回 → 适配器可能拿到
//   **半张**弹层(没有选项行)→ 目标行读不到 → 被判成「这个 picker 没有
//   这个目标」(unsupported)。那不是数据层结论,是**原生还没画完**。
//
// G2 —— **52 列下档位行被屏幕边缘截断**:
//
//   ```text
//     Off      Low      Medium    [ High ]    Xhi...
//   ```
//
//   `xhigh` 在数据层闭集里、也在当前模型的有效集合里(模型声明
//   low/medium/high/xhigh)→ **不得**因为原生行被截断就报 unsupported。
//
// 两个缺口的修复纪律:有界等待、只读不发、不重复正文/命令、证明不了就
// fail-closed(零写入),并且**不得**误报成数据层 unsupported。

/// Kimi fixture(52 列窄终端的真实形态):档位行被屏幕边缘截断成
/// `Off Low Medium [ High ] Xhi...`。
fn kimi_tui_truncated() -> FakeTui {
    kimi_tui().replace_command(
        "/effort",
        FakePicker::options(
            "Select thinking effort",
            KIMI_EFFORT_FOOTER,
            // 真机帧里模型声明的档位(声明 minimal/max 的模型会多几档)。
            &["Off", "Low", "Medium", "High", "Xhigh"],
            3, // 焦点在 High
        )
        .with_hint_above()
        // 屏幕边缘:`Xhigh` 只画前 3 个字符 + `...`。
        .with_truncated_tail(4, 3),
    )
}

/// 真实 run b7d8dd2ba305:目标 `live-b` 在 Kimi `/model` 的折叠区
/// (`▼ 12 more`),过滤兜底把它捞出来后,搜索框回显 `Search: <完整锚点>`
/// **同样命中标签** —— 旧实现用整区域 `locate_row` 会把回显当成第二行 →
/// `agent_runtime_unsupported`(目标明明在过滤结果里且已聚焦)。
#[test]
fn kimi_model_filter_finds_hidden_last_target_despite_search_echo() {
    let mut session = kimi_tui();
    session.commands.retain(|(name, _)| name != "/model");
    let visible = [
        "isolated mock (live-a)",
        "isolated mock (live-a-filler-01)",
        "isolated mock (live-a-filler-02)",
        "isolated mock (live-a-filler-03)",
        "isolated mock (live-a-filler-04)",
        "isolated mock (live-a-filler-05)",
        "isolated mock (live-a-filler-06)",
        "isolated mock (live-a-filler-07)",
    ];
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &visible,
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_current_marker("← current")
        .with_hidden(&["isolated mock (live-b)"])
        .with_window(8)
        .with_search_echo(),
    );
    session = session.with_current_label("isolated mock (live-a)");
    session = session.with_model_target(
        "kaya/live-b",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "live-b".into(),
            provider_name: "isolated mock".into(),
            display: "isolated mock (live-b)".into(),
            display_name: None,
        },
    );
    crate::verify_trace::clear_driver_gate_calls();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "过滤结果唯一且已聚焦时必须成功(搜索回显不是第二行):{outcome:?} writes={:?}",
        session.writes
    );
    assert!(
        session.writes.contains(&RuntimeKey::Alt('s')),
        "提交仍是 session-only Alt+S:{:?}",
        session.writes
    );
}

/// G1:`/permission` 的弹层分几帧画 → 驱动必须**等内容行就绪**再定位目标行。
#[test]
fn kimi_permission_waits_for_the_picker_content_before_locating_the_row() {
    // 内容行在第 2 次渲染才出现(真机:标题/提示行先到)。
    let mut session = kimi_tui().with_picker_delay_frames(1);
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, None, Some("ask when needed")),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Permission],
        "{outcome:?}"
    );
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(
        session.status.permission.as_deref(),
        Some("ask when needed")
    );
}

/// G1:`/effort` 同样受影响 —— 档位行后到,不能把「还没画完」当成
/// 「目标不在闭集」。
#[test]
fn kimi_effort_waits_for_the_picker_content_before_reading_the_levels() {
    let mut session = kimi_tui().with_picker_delay_frames(1);
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Thinking],
        "{outcome:?}"
    );
    assert!(outcome.failed.is_empty(), "{outcome:?}");
}

/// G1:原生**始终没画完**(内容行一直不出现)→ fail-closed、零写入,
/// 且**不得**报成数据层 unsupported(那是「原生读不到」→ not_proven)。
#[test]
fn kimi_permission_fails_closed_when_the_picker_content_never_arrives() {
    let mut session = kimi_tui().with_picker_delay_frames(usize::MAX);
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, None, Some("ask when needed")),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Permission);
    assert_eq!(
        outcome.failed[0].code, "agent_runtime_verify_failed",
        "原生没画完 = not_proven(verify_failed),不是数据层 unsupported"
    );
    // 零提交:开 picker 的那一次 Enter 是必须的,**提交**用的 Enter 不得出现。
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Enter))
            .count(),
        1,
        "内容没就绪不得提交: {:?}",
        session.writes
    );
}

/// G1:`/effort` 的同一形态(档位行永远不出现)→ 同样 fail-closed、零写入。
#[test]
fn kimi_effort_fails_closed_when_the_level_row_never_arrives() {
    let mut session = kimi_tui().with_picker_delay_frames(usize::MAX);
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Thinking);
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Alt('s')))
            .count(),
        0,
        "内容没就绪不得提交: {:?}",
        session.writes
    );
}

/// G2:档位行被截断(`Xhi...`)时,目标 `xhigh` 仍**可严格定位** —— 截断形态
/// 在 Kimi 2.5.3 的已知档位词表里唯一对应 `xhigh`,且当前焦点(`[ High ]`)
/// 与顺序都能严格证明 → 允许走到目标档位并提交。
#[test]
fn kimi_effort_navigates_to_a_truncated_level_target() {
    let mut session = kimi_tui_truncated();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Thinking],
        "{outcome:?}"
    );
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    // 只往右走一格(High → Xhigh),不多走。
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Right))
            .count(),
        1,
        "只走到目标档位: {:?}",
        session.writes
    );
}

/// G2:返回方向(目标 `high`,当前焦点在截断的 `Xhigh` 上)→ 往左走一格。
#[test]
fn kimi_effort_navigates_back_from_a_truncated_level_target() {
    let mut session = kimi_tui_truncated();
    // 先把焦点落在被截断的那一档(模拟「上一轮已经切到 xhigh」)。
    session = session.replace_command(
        "/effort",
        FakePicker::options(
            "Select thinking effort",
            KIMI_EFFORT_FOOTER,
            &["Off", "Low", "Medium", "High", "Xhigh"],
            4, // 焦点在 Xhigh(被截断的那一档)
        )
        .with_hint_above()
        .with_truncated_tail(4, 3),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("high"), None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Thinking],
        "{outcome:?}"
    );
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Left))
            .count(),
        1,
        "只走到目标档位: {:?}",
        session.writes
    );
}

/// G2:截断形态**歧义**(前缀命中多个已知档位)→ 不许猜,fail-closed、零写入。
#[test]
fn kimi_effort_refuses_an_ambiguous_truncated_level() {
    let mut session = kimi_tui().replace_command(
        "/effort",
        FakePicker::options(
            "Select thinking effort",
            KIMI_EFFORT_FOOTER,
            &["Off", "Minimal", "Low", "Medium", "High", "Xhigh"],
            // 焦点落在被截断的 `M...` 上:`m` 前缀同时命中
            // minimal / medium / max → 歧义。
            3,
        )
        .with_hint_above()
        .with_truncated_tail(3, 1),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Thinking);
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    // 零写入:歧义不得提交。
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Alt('s')))
            .count(),
        0,
        "截断形态歧义不得提交: {:?}",
        session.writes
    );
}

/// G2:提交后**重开** picker 时,当前档位必须以**同一严格证据**证明是目标
/// 档位(截断形态也要能唯一解析)—— 不得用状态栏或输入回显代替。
#[test]
fn kimi_effort_reopen_must_prove_the_truncated_target() {
    // 重开时焦点落到别的档位(High)→ 核验必须失败。
    let mut session = kimi_tui_truncated().stale_reopen();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Thinking);
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// 返回方向:Permission 从 `ask when needed` 回到 `manual`(Always Ask)。
///
/// 真机形态:当前档位那一行带 `← current`,重开 picker 时焦点落在它上面
/// → 回到 `manual` 只需**往上一格**。
#[test]
fn kimi_permission_navigates_back_to_manual() {
    let mut session = kimi_tui()
        .with_current_label("Ask When Needed")
        .with_status_permission("ask when needed");
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, None, Some("manual")),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Permission],
        "{outcome:?}"
    );
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(session.status.permission.as_deref(), Some("manual"));
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Up))
            .count(),
        1,
        "只走到目标档位: {:?}",
        session.writes
    );
}

/// Kimi Permission:三个目标各自映射到**精确行标签**,用 Enter 提交
/// (实测 2.5.0 的 `/permission` 页脚**没有** `Alt+S session-only`),提交后
/// 读回状态栏的**规范化值**。
#[test]
fn kimi_permission_applies_each_target_and_verifies_status() {
    for (target, label, expected) in [
        ("manual", "Always Ask", "manual"),
        ("ask when needed", "Ask When Needed", "ask when needed"),
        ("never ask", "Never Ask", "never ask"),
    ] {
        let mut session = kimi_tui();
        let outcome = apply_to(
            "kimi-code",
            &mut session,
            &patch_of(None, None, Some(target)),
        );
        assert_eq!(
            outcome.applied,
            vec![RuntimeConfigField::Permission],
            "target={target}"
        );
        assert!(outcome.failed.is_empty(), "target={target}");
        assert_eq!(
            session.status.permission.as_deref(),
            Some(expected),
            "target={target} label={label}"
        );
        // 提交键是 Enter(2.5.0 的 `/permission` 没有 session-only 键)。
        assert!(
            session.writes.contains(&RuntimeKey::Enter),
            "target={target} writes={:?}",
            session.writes
        );
        // 只发过 `/permission` 这一个命令。
        let texts: Vec<String> = session
            .writes
            .iter()
            .filter_map(|key| match key {
                RuntimeKey::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().all(|text| text == "/permission"),
            "target={target} texts={texts:?}"
        );
        // 焦点标记落在目标行上(不是别的行)。
        assert!(
            session.writes.contains(&RuntimeKey::Down) || target == "manual",
            "target={target} writes={:?}",
            session.writes
        );
    }
}

/// 当前状态是 **Plan** 时:字段级 unsupported、**零按键** —— 不擅自先
/// 退出 Plan(Plan 不在 `/permission` 的三个选项里,退出它会改变用户的
/// 审批语义,必须由用户自己决定)。
#[test]
fn kimi_plan_source_rejects_permission_without_writes() {
    let mut session = kimi_tui();
    session.status.permission = Some("plan".into());
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, None, Some("manual")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(
        session.writes.is_empty(),
        "Plan 状态下不得发任何键:{:?}",
        session.writes
    );
}

/// 当前模式**读不出来**时也不盲按:读不到就不能证明「当前不在 Plan」
/// (Kimi 的 `plan` 本身就是一种权限模式)→ 零按键 + 可重试。
#[test]
fn kimi_unknown_current_permission_does_not_press_anything() {
    let mut session = kimi_tui();
    session.status.permission = None;
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, None, Some("never ask")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert!(
        session.writes.is_empty(),
        "读不到当前模式时不得发任何键:{:?}",
        session.writes
    );
}

/// 不在闭集里的目标值(例如 `plan`)→ 字段级 unsupported、零按键。
#[test]
fn kimi_unknown_permission_target_is_unsupported_without_writes() {
    for target in ["plan", "auto", "yolo", "accept edits", ""] {
        let mut session = kimi_tui();
        let outcome = apply_to(
            "kimi-code",
            &mut session,
            &patch_of(None, None, Some(target)),
        );
        assert!(outcome.applied.is_empty(), "target={target}");
        assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
        assert!(
            session.writes.is_empty(),
            "target={target} writes={:?}",
            session.writes
        );
    }
}

/// Kimi 的 Plan 走 `/plan on`(Plan 不在 permission 列表里)。
///
/// 本用例走**适配器**层(`apply_to` 直接调 `adapter.apply`,不过
/// `execute_runtime_patch` 的值闸),断言的是「即使把 plan 送到 Kimi
/// 适配器,它也 fail-closed 且零写入」。**值闸**那一侧由
/// `agents/runtime_config.rs` 的 `rejects_permission_outside_declared_enum`
/// 与 `field_options_table_contents_are_pinned`(Kimi 闭集里没有 plan)覆盖
/// —— 2026-10-30(review I3)闭集改单一 JSON 源后,Kimi 的 Permission 闭集
/// 也不含 plan,两层各自 fail-closed。
#[test]
fn kimi_plan_target_is_unsupported() {
    // 2026-10-30 最终评审 IMPORTANT 7 真机验收:Kimi Code 2.4.0 的
    // `/permission` picker 只有 Always Ask / Ask When Needed / Never Ask
    // —— **没有 Plan**;`/plan on` 在真机上不生效(命令没被接受)/
    // 报 `Unknown plan subcommand: on` ⇒ 「切进 Plan」fail-closed。
    let mut session = kimi_tui();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, None, Some("plan")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(
        session.writes.is_empty(),
        "不支持时不得发任何键:{:?}",
        session.writes
    );
}

/// Kimi 的 `/model` picker 没有目标行 → unsupported(不猜、不改配置)。
#[test]
fn kimi_model_not_offered_is_unsupported() {
    let mut session = kimi_tui();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/not-offered"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
}

// ============================================================================
// OpenCode
// ============================================================================

/// OpenCode 模型切换:**不支持** —— 对话框把焦点画成背景色,纯文本画面里
/// 无法表达焦点 → 连 picker 都不许开(零写入)。
#[test]
fn opencode_model_is_unsupported_without_focus_marker() {
    let mut session = opencode_tui();
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(session.writes.is_empty(), "不支持时不得发任何键");
}

/// OpenCode 思考档位:`ctrl+t` 循环变体,每步复核状态栏。
#[test]
fn opencode_thinking_cycles_variants() {
    let mut session = opencode_tui().declare_thinking_variants();
    let outcome = apply_to("opencode", &mut session, &patch_of(None, Some("low"), None));
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(session.writes.contains(&RuntimeKey::Ctrl('t')));
    assert_eq!(session.status.thinking.as_deref(), Some("low"));
}

/// 当前模型已声明 variants 但尚未选择时，第一次 Ctrl+T 进入实际首项，
/// 随后可以继续循环；首项不能按共享词表或旧绑定猜测。
#[test]
fn opencode_unselected_variant_starts_at_the_serialized_first_value() {
    let mut session = opencode_tui()
        .thinking_cycle(&["medium", "low", "high"])
        .declare_thinking_variants();
    session.status.thinking = None;
    let outcome = apply_to("opencode", &mut session, &patch_of(None, Some("low"), None));
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert_eq!(session.status.thinking.as_deref(), Some("low"));
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| **key == RuntimeKey::Ctrl('t'))
            .count(),
        2,
        "序列化首项 high → 目标 low 必须恰好两步"
    );
}

/// 未选择 variant 也不能用别的模型的档位；目标不在当前集合时零写入。
#[test]
fn opencode_unselected_variant_rejects_value_outside_model_set() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = opencode_tui().declare_thinking_variants();
    session.status.thinking = None;
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(session.writes.is_empty());
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        0,
        "零写入的字段级拒绝不得留下原生交互序列标记"
    );
}

/// 真机帧(Task 6M fix round 4,run 1f7f006df641 pane A 字节证据):
/// Ctrl+T 从有效集合**末项**再按一次不是转回首项,而是**取消选择**
/// (状态栏 variant 段被空格擦除、状态行整行重绘,thinking 读回 None)。
/// 从 xhigh 返回 high 必须经「取消选择 → 首项」两键,生产不得把 None
/// 当 high,也不得在取消选择步verify_failed。
#[test]
fn opencode_thinking_last_variant_deselects_then_restarts_cycle() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = opencode_tui()
        .thinking_cycle(&["high", "low", "medium", "xhigh"])
        .declare_thinking_variants();
    session.status.thinking = Some("xhigh".into());
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(None, Some("high"), None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| **key == RuntimeKey::Ctrl('t'))
            .count(),
        2,
        "xhigh → 取消选择 → high 必须恰好两键(真机环,不转回首项绕路)"
    );
    assert_eq!(session.status.thinking.as_deref(), Some("high"));
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        1,
        "取消选择步仍属于同一条原生交互序列,标记恰好一次"
    );
}

/// 取消选择步的负例钉:当前**不是**有效集合末项时,读回 None 一律
/// verify_failed(绝不为通过而把 None 解释成任何档位或合法步)。
#[test]
fn opencode_thinking_deselect_from_non_last_variant_fails_closed() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = opencode_tui()
        .thinking_cycle(&["high", "low", "medium", "xhigh"])
        .declare_thinking_variants()
        .thinking_always_deselects();
    session.status.thinking = Some("low".into());
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(None, Some("high"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        1,
        "首键前的序列标记只证明交互尝试:尝试后读回失败仍留一次标记(与 run 1f7f006df641 的 open_sequence=1 + failed 形态一致)"
    );
}

/// 取消选择步的负例钉:同一字段周期内「未选」至多出现一次 —— 原生从
/// 取消选择再按必达首项,连续两次 None 是原生异常形态,verify_failed。
#[test]
fn opencode_thinking_repeated_deselect_fails_closed() {
    let mut session = opencode_tui()
        .thinking_cycle(&["high", "low", "medium", "xhigh"])
        .declare_thinking_variants()
        .thinking_always_deselects();
    session.status.thinking = Some("xhigh".into());
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(None, Some("high"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// OpenCode Permission:`tab` 在 Build / Plan 间切换。
#[test]
fn opencode_permission_switches_agent() {
    let mut session = opencode_tui();
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(None, None, Some("plan")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(session.writes.contains(&RuntimeKey::Tab));
    assert_eq!(session.status.permission.as_deref(), Some("plan"));
}

/// OpenCode 当前 variant 与有效集合都未知 → 不盲按。
#[test]
fn opencode_unknown_variant_does_not_press_anything() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = opencode_tui();
    session.status.thinking = None;
    let outcome = apply_to("opencode", &mut session, &patch_of(None, Some("low"), None));
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert!(session.writes.is_empty());
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        0,
        "零写入的字段级拒绝不得留下原生交互序列标记"
    );
}

/// OpenCode 思考档位的**原生交互序列标记**(Task 6M)。
///
/// Ctrl+T 循环是真实的原生交互序列(不开 picker),必须与 codex 直参 /
/// claude Shift+Tab 的同款证据口径:在全部零键前置闸通过之后、首键之前
/// 留一次零正文 `runtime_open_sequence` 标记;标记只证明交互**尝试**,
/// 不证明 applied(applied 的最终裁决是写后核验)。
#[test]
fn opencode_thinking_records_the_native_open_sequence_marker() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = opencode_tui().declare_thinking_variants();
    let outcome = apply_to("opencode", &mut session, &patch_of(None, Some("low"), None));
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert!(session.writes.contains(&RuntimeKey::Ctrl('t')));
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        1,
        "opencode 的 Ctrl+T 路径必须留下一次原生交互序列标记"
    );
}

/// 未选择 variant 的首键预判路径同样是真实交互序列:标记恰好一次
/// (建立首项 + 循环到目标共两次 Ctrl+T,序列只有一条)。
#[test]
fn opencode_unselected_variant_records_a_single_open_sequence_marker() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = opencode_tui()
        .thinking_cycle(&["medium", "low", "high"])
        .declare_thinking_variants();
    session.status.thinking = None;
    let outcome = apply_to("opencode", &mut session, &patch_of(None, Some("low"), None));
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        1,
        "建立首项 + 循环是同一条原生序列,标记恰好一次"
    );
}

/// 已是目标档位 → 零按键零标记(无变化提交不算交互序列)。
#[test]
fn opencode_thinking_already_at_target_writes_nothing() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = opencode_tui(); // 状态栏 variant 默认 high
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(None, Some("high"), None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(
        !session.writes.contains(&RuntimeKey::Ctrl('t')),
        "已是目标档位时不许按 Ctrl+T:{:?}",
        session.writes
    );
    assert_eq!(crate::verify_trace::open_sequence_calls() - before, 0);
}

/// OpenCode Permission 的**原生交互序列标记**(Task 6M)。
///
/// Tab 在 Build / Plan 间有界循环同样是真实的原生交互序列(不开
/// picker),必须留下与 picker 路径同款的零正文标记,否则桌面验收无法
/// 用同一套证据口径区分「原生序列真的发生过」与「凭空报 applied」。
#[test]
fn opencode_permission_records_the_native_open_sequence_marker() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = opencode_tui();
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(None, None, Some("plan")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert!(session.writes.contains(&RuntimeKey::Tab));
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        1,
        "opencode 的 Tab 路径必须留下一次原生交互序列标记"
    );
}

/// 已是目标模式 → 零按键零标记(无变化提交不算交互序列)。
#[test]
fn opencode_permission_already_at_target_writes_nothing() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = opencode_tui(); // 状态栏模式默认 build
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(None, None, Some("build")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(
        !session.writes.contains(&RuntimeKey::Tab),
        "已是目标模式时不许按 Tab:{:?}",
        session.writes
    );
    assert_eq!(crate::verify_trace::open_sequence_calls() - before, 0);
}

/// 当前模式未知 → 不盲按,零按键零标记。
#[test]
fn opencode_permission_unknown_mode_does_not_press_anything() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = opencode_tui();
    session.status.permission = None;
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(None, None, Some("plan")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert!(session.writes.is_empty());
    assert_eq!(crate::verify_trace::open_sequence_calls() - before, 0);
}

// ============================================================================
// Codex
// ============================================================================

/// brief 的基准用例:思考档位未核验 → 不得 applied。
///
/// 2026-11-06(codex 思考字段放开后):核验通道换成**新鲜 `/status` 的
/// reasoning 证据**(`/status` 不展示时才走 picker 兜底)—— 状态栏
/// (`AgentUiStatus.thinking`)对 codex 不可靠(watcher 的 codex
/// `status_patterns` 只解析 model),不参与判定。
#[test]
fn codex_requires_verified_effort_before_applied() {
    // `/status` 渲染不出 reasoning 后缀(该版本不展示)→ 没有证据。
    let mut session = codex_effort_tui().without_status_reasoning();
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("high"), None));
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// Codex 思考强度:**当前会话直参** `/model --reasoning=<档位>` +
/// 新鲜 `/status` 的 reasoning 证据核验。
///
/// 实测 codex-cli 0.166.0(隔离环境)的真实帧:
///
/// ```text
/// › /model --reasoning=high
/// • Model changed to kaya/live-a high for this session only
/// ```
#[test]
fn codex_effort_applies_direct_command_and_verifies_status() {
    let mut session = codex_effort_tui();
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("high"), None));
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    let texts: Vec<&str> = session
        .writes
        .iter()
        .filter_map(|key| match key {
            RuntimeKey::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    // 只发**直参** + 核验用的 `/status` —— **不发** `/model <别名>`
    // (那是模型字段的命令,会把模型一起换掉)。
    assert_eq!(texts, vec!["/model --reasoning=high", "/status"]);
    // **模型不变**:只有 reasoning effort 变了。
    assert_eq!(session.status.model.as_deref(), Some(CODEX_MODEL_A_ANCHOR));
    assert_eq!(session.status.thinking.as_deref(), Some("high"));
}

/// **闭集外**的档位 → 字段级 unsupported + **零写入**(不替换成别的档位)。
#[test]
fn codex_effort_target_outside_closed_set_writes_nothing() {
    let mut session = codex_effort_tui();
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("turbo"), None));
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(session.writes.is_empty(), "{:?}", session.writes);
    assert_eq!(session.status.thinking.as_deref(), Some("medium"));
}

/// **当前模型的目录能力**:codex 自己拒不支持的档位 → 字段级
/// unsupported(实测原生文案:`■ Reasoning level 'max' is unavailable for
/// … Available: low, medium, high, xhigh.`)—— 绝不替换成别的档位。
#[test]
fn codex_effort_level_unavailable_for_model_is_unsupported() {
    let mut session = codex_effort_tui();
    // `max` 在 Codex 声明的闭集里,但当前模型不支持它。
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("max"), None));
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    let evidence = outcome.failed[0]
        .evidence
        .as_ref()
        .expect("本次原生拒绝应回传当前模型的可用档位");
    assert_eq!(evidence.model_alias, "kaya/live-a");
    assert_eq!(
        evidence.available_values,
        vec!["low", "medium", "high", "xhigh"]
    );
    // 档位没被换成别的值。
    assert_eq!(session.status.thinking.as_deref(), Some("medium"));
    assert_eq!(session.status.model.as_deref(), Some(CODEX_MODEL_A_ANCHOR));
}

#[test]
fn codex_effort_evidence_requires_fresh_exact_safe_native_refusal() {
    use super::codex::effort_capability_evidence;

    let fresh = "■ Reasoning level 'max' is unavailable for kaya/deepseek-v4-1-flash. Available: low, HIGH, low, xhigh.";
    let evidence = effort_capability_evidence("", fresh, "max").expect("合法的新拒绝");
    assert_eq!(evidence.model_alias, "kaya/deepseek-v4-1-flash");
    assert_eq!(evidence.available_values, vec!["low", "high", "xhigh"]);

    // 历史拒绝、别的目标、非法别名与全未知档位都不产生证据。
    assert!(effort_capability_evidence(fresh, fresh, "max").is_none());
    assert!(effort_capability_evidence("", fresh, "ultra").is_none());
    let bad_alias = fresh.replace("kaya/deepseek-v4-1-flash", "deepseek-v4.1-flash");
    assert!(effort_capability_evidence("", &bad_alias, "max").is_none());
    let unknown = fresh.replace("low, HIGH, low, xhigh", "turbo, quantum");
    assert!(effort_capability_evidence("", &unknown, "max").is_none());
    let unrelated = fresh.replace("is unavailable for", "was previously unavailable for");
    assert!(effort_capability_evidence("", &unrelated, "max").is_none());

    // vt100 是物理行：同一原生拒绝在窄窗折行后仍应恢复完整枚举。
    let wrapped = format!("{}\n{}", &fresh[..80], &fresh[80..]);
    let wrapped_evidence = effort_capability_evidence("", &wrapped, "max").expect("折行拒绝");
    assert_eq!(
        wrapped_evidence.available_values,
        vec!["low", "high", "xhigh"]
    );
    // 词边界折行可能吞掉分隔空格：两种形态都必须恢复，不能粘成新词。
    let after_for = fresh.replacen(" for kaya/", " for\nkaya/", 1);
    let after_dot = fresh.replacen(". Available:", ".\nAvailable:", 1);
    for wrapped in [&after_for, &after_dot] {
        let evidence = effort_capability_evidence("", wrapped, "max").expect("词边界折行");
        assert_eq!(evidence.model_alias, "kaya/deepseek-v4-1-flash");
        assert_eq!(evidence.available_values, vec!["low", "high", "xhigh"]);
    }
    // 右缘裁掉结尾导致可用列表不完整时，不得猜测补全。
    let cropped = &fresh[..fresh.len() - 7];
    assert!(effort_capability_evidence("", cropped, "max").is_none());
}

/// **陈旧 `/status` 不得让字段 applied**:屏上只有变更前那一块(命令还没
/// 被 codex 渲染),而 0.166.0 的 `/model` picker 没有档位段 → 两条路都
/// 拿不到证据。
#[test]
fn codex_effort_stale_status_cannot_produce_applied() {
    let mut session = codex_effort_tui().stale_status();
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("high"), None));
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert_eq!(session.status.thinking.as_deref(), Some("high"));
}

/// `/status` 读不到 reasoning 时兜底走 picker:重开 `/model`,目标档位行
/// 带 `(current)` 才算生效;并且要**证明**重开的 picker 关掉了。
#[test]
fn codex_effort_falls_back_to_picker_current_marker() {
    let mut session = codex_effort_picker_tui().stale_status();
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("high"), None));
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    // 兜底路径真的重开了 `/model` picker。
    assert!(session
        .writes
        .iter()
        .any(|key| matches!(key, RuntimeKey::Text(text) if text == "/model")));
    // 重开的 picker 被 Escape 关掉了(不留一个没人管的弹层)。
    assert!(!session.picker_open());
}

/// **模型锚点里含目标档位词**时,模型行不得被当档位行(真实帧形态)。
///
/// 实测 codex 的模型行带序号、焦点标记是 `›`:
/// `› 2. <锚点> (current)  <锚点> (via Kaya)` —— 不剥焦点标记就认不出
/// 序号,含档位词的模型行会被误当「当前档位」→ **误报 applied**。
#[test]
fn codex_effort_picker_never_treats_a_model_row_as_an_effort_row() {
    // 真实帧 + 模型 id 就是档位名(`isolated mock (high)`)—— token 判定
    // 会命中这一行(括号是非词字符,token 边界成立)。
    let frame = CODEX_REAL_PICKER_FRAME.replace("live-b", "high");
    let mut session = codex_effort_picker_tui()
        .stale_status()
        .with_picker_literal(&frame);
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("high"), None));
    assert!(
        outcome.applied.is_empty(),
        "模型行不得被当成当前档位:{outcome:?}"
    );
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// 闭合证明**不靠**静态推断的焦点标记:正文里出现 `❯` 开头的行不得被
/// 当成「picker 还开着」。
///
/// 焦点标记(`❯`/`▸`)只是二进制静态推断的形态,拿它当独立证据会被
/// 正文里的任意一行骗到 —— 那样会把「picker 已关」误判成「还开着」,
/// 字段误报失败、后续字段被 `cleanup_failed` 无辜拦下。闭合证明只认
/// 原生标题与页脚(与模型路径同一口径)。
#[test]
fn codex_effort_picker_closure_ignores_unverified_focus_markers() {
    let mut session = codex_effort_picker_tui()
        .stale_status()
        .transcript_line("❯ 之前的一次输出");
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("high"), None));
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(!session.picker_open(), "重开的 picker 必须被关掉");
}

/// picker 里的目标档位行**没有**当前标记 → 不得 applied。
#[test]
fn codex_effort_picker_without_current_marker_fails() {
    let mut session = codex_effort_picker_tui().stale_status().no_current_marker();
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("high"), None));
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// 重开的 picker **关不掉** → 字段失败(不得 applied),后续字段停手。
#[test]
fn codex_effort_picker_cleanup_failure_is_not_applied() {
    let mut session = codex_effort_picker_tui().stale_status().cleanup_ignored();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, Some("high"), Some("auto")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    // 弹层还开着 → 清理失败 → 后续字段停手。
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
}

/// Codex Permission:`/permissions` picker 选 preset(实测真实帧形态)。
///
/// 实测 codex-cli 0.166.0(隔离环境):
///
/// ```text
///   Update Model Permissions
///
/// › 1. Ask for approval  Read and edit workspace files and run commands, with approval required for internet access or edits outside the workspace
///   2. Approve for me    Only ask for actions detected as potentially unsafe
///   3. Full Access       Use with caution: Codex can edit files outside this workspace and access the internet without approval
///   4. Read Only         Read workspace files, with approval required for edits or internet access
///
///   enter select · esc back
/// ```
#[test]
fn codex_permission_uses_thread_scoped_direct_preset() {
    let mut session = codex_permission_tui();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    let texts: Vec<String> = session
        .writes
        .iter()
        .filter_map(|key| match key {
            RuntimeKey::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec!["/permissions :read-only".to_string(), "/status".to_string()]
    );
    assert_eq!(
        session.status.permission.as_deref(),
        Some(CODEX_PERMISSION_READ_ONLY_STATUS)
    );
}

/// 直参若异常打开模态层，必须登记、拒绝并由收尾关闭，不能把 `/status`
/// 或后续字段写进这个弹层。
#[test]
fn codex_permission_direct_arg_modal_is_registered_and_rejected() {
    let mut session = codex_permission_tui().direct_permission_opens_picker();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(!session.picker_open(), "异常弹层必须由收尾关闭");
    assert!(!session
        .writes
        .iter()
        .any(|key| matches!(key, RuntimeKey::Text(text) if text == "/status")));
}

/// Codex Permission:内部值 `auto` → thread-scoped workspace + reviewer=user。
///
/// 实测 `/status` 的 `Permissions:` 行读出 `Workspace (Ask for approval)`。
#[test]
fn codex_permission_applies_auto_preset_and_verifies_status() {
    let mut session = codex_permission_tui();
    let outcome = apply_to("codex", &mut session, &patch_of(None, None, Some("auto")));
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    let texts: Vec<String> = session
        .writes
        .iter()
        .filter_map(|key| match key {
            RuntimeKey::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec![
            "/permissions :workspace --reviewer=user".to_string(),
            "/status".to_string()
        ]
    );
    assert_eq!(
        session.status.permission.as_deref(),
        Some(CODEX_PERMISSION_AUTO_STATUS)
    );
}

/// Codex Permission:往返 —— `auto` → `read only` → `auto`。
///
/// 每一段都必须拿到**新鲜证据**才算生效(不许「上一段的状态」蒙混过关)。
#[test]
fn codex_permission_round_trips_between_auto_and_read_only() {
    let mut session = codex_permission_tui();
    for (target, expected) in [
        ("auto", CODEX_PERMISSION_AUTO_STATUS),
        ("read only", CODEX_PERMISSION_READ_ONLY_STATUS),
        ("auto", CODEX_PERMISSION_AUTO_STATUS),
    ] {
        let outcome = apply_to("codex", &mut session, &patch_of(None, None, Some(target)));
        assert_eq!(
            outcome.applied,
            vec![RuntimeConfigField::Permission],
            "目标 {target} 未生效:{outcome:?}"
        );
        assert!(outcome.failed.is_empty(), "目标 {target}:{outcome:?}");
        assert_eq!(session.status.permission.as_deref(), Some(expected));
    }
}

/// 闭集外(比如 `full access`)→ **零写入**的字段级 unsupported。
///
/// 首版只开放 `auto` / `read only` 两个 preset —— 任意 profile id /
/// approval policy / reviewer / 自由文本参数都不开放。
#[test]
fn codex_permission_target_outside_closed_set_writes_nothing() {
    let mut session = codex_permission_tui();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("full access")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(session.writes.is_empty(), "闭集外不得发任何键");
}

/// 没有当前项标记 → 不得 applied。
///
/// `/status` 不展示权限段(该版本形态)+ picker 里目标行没有 `(current)` ⇒
/// 两条核验路都拿不到证据 ⇒ 字段级 `verify_failed`,**不 applied**。
#[test]
fn codex_permission_missing_current_marker_is_not_applied() {
    let mut session = codex_permission_picker_tui().no_current_marker();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// transcript 里的历史文字**不是**证据。
///
/// 屏上写着「Permission selection requested: Read Only」,但提交实际
/// 没生效(状态没变、picker 里也没有当前标记)→ 不得 applied。
#[test]
fn codex_permission_transcript_text_is_not_evidence() {
    let mut session = codex_permission_tui()
        .ignore_commit()
        .transcript_line("• Permission selection requested: Read Only");
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert!(outcome.applied.is_empty(), "transcript 文本不得当生效证据");
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// 陈旧 `/status` + picker 里也没有当前标记 → 不得 applied。
#[test]
fn codex_permission_stale_status_cannot_produce_applied() {
    let mut session = codex_permission_tui().stale_status().no_current_marker();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// `/status` 不展示权限段时,兜底走 picker 的**当前项标记**。
#[test]
fn codex_permission_falls_back_to_picker_current_marker() {
    let mut session = codex_permission_picker_tui();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    // 兜底核验用的 picker 必须被关掉(不许留一个没人管的弹层)。
    assert!(!session.picker_open(), "核验用的 picker 必须关掉");
}

/// 新鲜性闸:目标行**在基线里已经出现过** → 不是本次新产生的当前项 ⇒
/// 不得 applied。
#[test]
fn codex_permission_picker_row_seen_before_is_not_fresh() {
    let mut session = codex_permission_picker_tui();
    // 基线里已经有「带当前标记的目标行」—— 那是上一次渲染的旧行。
    session = session.transcript_owned_line(format!("› {} (current)", CODEX_PERMISSION_ROWS[3]));
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert!(outcome.applied.is_empty(), "旧渲染不得当成生效证据");
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// 核验用的 picker 关不掉 → 字段失败 + 后续字段 `cleanup_failed`。
#[test]
fn codex_permission_picker_cleanup_failure_is_not_applied() {
    let mut session = codex_permission_picker_tui().cleanup_ignored();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// picker 兜底核验必须吃**真机抓到的原始帧**。
///
/// 真实帧的当前标记挂在**标签后面**(`4. Read Only (current)  Read workspace
/// files, …`)—— 标签提取不能被它带偏,也不能把说明文字当成标签。
#[test]
fn codex_permission_picker_fallback_reads_the_real_captured_frame() {
    let mut session = codex_permission_picker_tui()
        .with_picker_literal(CODEX_PERMISSION_REAL_FRAME_CURRENT)
        // 直参提交不打开弹层；第一次打开就是只读核验。
        .with_picker_literal_after_opens(1);
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert!(!session.picker_open(), "核验用的 picker 必须关掉");
}

/// 真实帧**没有**当前标记 → 不得 applied。
#[test]
fn codex_permission_real_frame_without_current_marker_is_not_applied() {
    let mut session = codex_permission_picker_tui()
        .with_picker_literal(CODEX_PERMISSION_REAL_FRAME)
        .with_picker_literal_after_opens(1);
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// Codex 模型切换:**当前会话直参** `/model <别名>` + 新鲜 `/status` 核验。
///
/// 实测 codex-cli 0.166.0(隔离环境)的真实帧形态:
///
/// ```text
/// › /model kaya/live-b
/// • Model changed to kaya/live-b medium for this session only
/// ```
#[test]
fn codex_model_applies_direct_command_and_verifies_status() {
    let mut session = codex_model_tui();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    let texts: Vec<&str> = session
        .writes
        .iter()
        .filter_map(|key| match key {
            RuntimeKey::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["/model kaya/live-b", "/status"]);
    assert_eq!(session.status.model.as_deref(), Some(CODEX_MODEL_B_ANCHOR));
}

/// Codex 模型字段的**原生交互序列标记**(Task 6H)。
///
/// Codex 的模型切换是**当前会话直参**(`/model <别名>`),生产路径**不开
/// picker** —— 但它同样是真实的原生交互序列,必须留下与 picker 路径同款
/// 的零正文标记(`runtime_open_sequence`)。桌面验收据此区分「原生序列真的
/// 发生过」与「凭空报 applied」;没有标记时,验收侧只能看到 applied 与
/// 零序列事件,证据口径与其它 agent 不一致。
#[test]
fn codex_model_records_the_native_open_sequence_marker() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = codex_model_tui();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        1,
        "codex 的直参路径必须留下一次原生交互序列标记"
    );
}

/// Codex 思考强度的**原生交互序列标记**(Task 6I)。
///
/// 与模型字段同款:Codex 的思考强度走**当前会话直参**
/// (`/model --reasoning=<档位>`),生产路径**不开 picker** —— 但它同样是
/// 真实的原生交互序列,必须留下与 picker 路径同款的零正文标记,否则桌面
/// 验收无法用同一套证据口径区分「原生序列真的发生过」与「凭空报 applied」。
#[test]
fn codex_effort_records_the_native_open_sequence_marker() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = codex_effort_tui();
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("high"), None));
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        1,
        "codex 的思考直参路径必须留下一次原生交互序列标记"
    );
}

/// 闭集外的思考档位 → **零写入** → 不得留下原生交互序列标记。
///
/// 标记的语义是「原生交互**尝试**已发出」;一个键都没发就没有尝试 ——
/// 标记不能落在闭集闸之前(那会把「零写入的拒绝」说成「发生过交互」)。
#[test]
fn codex_effort_closed_set_rejection_records_no_open_sequence_marker() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = codex_effort_tui();
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("turbo"), None));
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(session.writes.is_empty(), "{:?}", session.writes);
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        0,
        "零写入的字段级拒绝不得留下原生交互序列标记"
    );
}

/// Codex Permission 的**原生交互序列标记**(Task 6I)。
///
/// Permission 走 thread-scoped 闭集直参(`/permissions :read-only` 等),
/// 生产路径**不用 picker 提交** —— 但它同样是真实的原生交互序列,必须
/// 留下同款零正文标记(标记只证明交互**尝试**,不证明 applied)。
#[test]
fn codex_permission_records_the_native_open_sequence_marker() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = codex_permission_tui();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        1,
        "codex 的 permission 直参路径必须留下一次原生交互序列标记"
    );
}

/// 闭集外的 Permission → **零写入** → 不得留下原生交互序列标记。
#[test]
fn codex_permission_closed_set_rejection_records_no_open_sequence_marker() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = codex_permission_tui();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("full access")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(session.writes.is_empty(), "{:?}", session.writes);
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        0,
        "零写入的字段级拒绝不得留下原生交互序列标记"
    );
}

// ============================================================================
// Task 6I:只读原生探测(前向 / 返回 / fresh C 的当轮真实基线)
// ============================================================================

/// 探测走与 apply 相同的 Driver 闸(逐步身份 / 实例代号 / 预算)。
fn probe_to(session: &mut FakeTui, field: RuntimeConfigField) -> Result<String, FieldError> {
    super::codex::probe_session_field(session, field)
}

/// 思考探测:新鲜 `/status` 的 reasoning 后缀 → 闭集档位。
///
/// 这是**当轮、前向写入之前**的真实基线(Task 6I §2):探测只发一次
/// `/status`(只读命令,不改任何配置),证据要求与核验同款 —— 逐字回显行
/// + 新渲染块 + 档位落在数据层闭集里。
#[test]
fn codex_probe_thinking_reads_fresh_status_reasoning() {
    let before = crate::verify_trace::native_probe_calls();
    let mut session = codex_effort_tui();
    let value = probe_to(&mut session, RuntimeConfigField::Thinking)
        .expect("新鲜 /status 的 reasoning 后缀应读到当轮真实档位");
    assert_eq!(value, "medium");
    assert_eq!(
        session.writes.len(),
        2,
        "探测只发 /status 正文 + Enter 各一键:{:?}",
        session.writes
    );
    assert_eq!(
        crate::verify_trace::native_probe_calls() - before,
        1,
        "原生探测必须留下一次零正文 runtime_native_probe 标记"
    );
}

/// 陈旧块(命令之后没有新渲染 `/status` 块)→ 读到的可能是旧块 →
/// not_proven,不把历史值当当前值。
#[test]
fn codex_probe_thinking_rejects_stale_status_block() {
    let mut session = codex_effort_tui().stale_status();
    let error = probe_to(&mut session, RuntimeConfigField::Thinking)
        .expect_err("陈旧 /status 块不得作为当轮基线");
    assert_eq!(error.code, "agent_runtime_verify_failed");
}

/// 该版本的 `/status` 不展示 reasoning → 没有正向原生证据 → not_proven
/// (绝不回退到历史默认 medium)。
#[test]
fn codex_probe_thinking_not_proven_without_reasoning() {
    let mut session = codex_effort_tui().without_status_reasoning();
    let error = probe_to(&mut session, RuntimeConfigField::Thinking)
        .expect_err("/status 不展示 reasoning 时基线不可知");
    assert_eq!(error.code, "agent_runtime_verify_failed");
}

/// 读到的档位不在数据层闭集里 → 固定 `"unknown"` token(读到了真实值,
/// 但不是可往返的闭集档位;不猜、不换档,也不并成「没读到」)。
#[test]
fn codex_probe_thinking_marks_out_of_closed_set_level_unknown() {
    let mut session = codex_effort_tui();
    session.status.thinking = Some("turbo".to_string());
    let value = probe_to(&mut session, RuntimeConfigField::Thinking)
        .expect("闭集外的 reasoning 档位读到真实值,记 unknown");
    assert_eq!(value, "unknown");
}

/// Permission 探测:`Permissions:` 精确值 → 闭集 preset(auto)。
#[test]
fn codex_probe_permission_maps_status_to_preset() {
    let mut session = codex_permission_tui();
    session.status.permission = Some(CODEX_PERMISSION_AUTO_STATUS.to_string());
    let value = probe_to(&mut session, RuntimeConfigField::Permission)
        .expect("新鲜 /status 的 Permissions 值应映射到闭集 preset");
    assert_eq!(value, "auto");
}

/// Permission 探测:read only preset 同样逐字映射。
#[test]
fn codex_probe_permission_maps_read_only_status() {
    let mut session = codex_permission_tui();
    session.status.permission = Some(CODEX_PERMISSION_READ_ONLY_STATUS.to_string());
    let value = probe_to(&mut session, RuntimeConfigField::Permission)
        .expect("Read Only (Ask for approval) 应映射到 read only");
    assert_eq!(value, "read only");
}

/// 全新会话的出厂权限段实测是 `Workspace (granular)` —— 它**不在**
/// 生产闭集 {auto, read only} 里。探测如实返回固定 `"unknown"` token
/// (读到了真实权限段,但不是可往返的闭集 preset),**绝不把 granular
/// 伪记成 auto**(Task 6I §3);探测交互真实发生,标记如实留下。
#[test]
fn codex_probe_permission_marks_unknown_status() {
    let before = crate::verify_trace::native_probe_calls();
    let mut session = codex_permission_tui();
    let value = probe_to(&mut session, RuntimeConfigField::Permission)
        .expect("granular 权限段读到真实值,记 unknown");
    assert_eq!(value, "unknown");
    assert_eq!(
        crate::verify_trace::native_probe_calls() - before,
        1,
        "探测交互已真实发生(发了 /status),标记必须如实留下"
    );
}

/// `/status` 不展示 `Permissions:` 段 → not_proven(不回退、不猜)。
#[test]
fn codex_probe_permission_not_proven_without_permissions_section() {
    let mut session = codex_permission_picker_tui();
    let error = probe_to(&mut session, RuntimeConfigField::Permission)
        .expect_err("/status 不展示权限段时基线不可知");
    assert_eq!(error.code, "agent_runtime_verify_failed");
}

/// 探测只服务 thinking / permission 两个字段;model 在状态栏上读,
/// 不开探测(闭集外 → unsupported,零写入、零标记)。
#[test]
fn codex_probe_rejects_model_field() {
    let before = crate::verify_trace::native_probe_calls();
    let mut session = codex_model_tui();
    let error =
        probe_to(&mut session, RuntimeConfigField::Model).expect_err("model 字段不在探测闭集里");
    assert_eq!(error.code, "agent_runtime_unsupported");
    assert!(session.writes.is_empty(), "{:?}", session.writes);
    assert_eq!(crate::verify_trace::native_probe_calls() - before, 0);
}

/// 初始基线读失败(**零按键**)不得留下 `runtime_native_probe` 标记
/// (2026-11-14 #185)。
///
/// 标记只证明「探测交互尝试过」,不是 applied 证据。旧实现把标记放在
/// `read_baseline` **之前**:一次读失败(这里是请求期限已到)会留下一个
/// 零键的「探测发生过」痕迹,报告分不清「发了 /status 但没读到」与
/// 「根本没开始」。标记现在落在第一个零键前置闸通过之后、真实发键之前。
#[test]
fn codex_probe_initial_read_failure_leaves_no_native_probe_marker() {
    let before = crate::verify_trace::native_probe_calls();
    let mut session = codex_effort_tui();
    // 期限已到:Driver 的 request_deadline == now ⇒ 首次 read_baseline 失败。
    session.execution_deadline = Some(session.clock_base);
    let error = probe_to(&mut session, RuntimeConfigField::Thinking)
        .expect_err("期限已到时基线读失败,不得继续探测");
    assert_eq!(error.code, "agent_runtime_verify_failed");
    assert!(session.writes.is_empty(), "零按键:{:?}", session.writes);
    assert_eq!(
        crate::verify_trace::native_probe_calls() - before,
        0,
        "初始读失败零键不得留下 runtime_native_probe 标记(它不是 attempt/applied 证据)"
    );
}

// —— /status 块异步渲染的有界等待(fix round 1,controller run 08f237729e72)——
//
// 0.167.1 真机实测:Enter 后第一帧只是菜单关闭 + 回显,完整状态块**下一帧**
// 才到(探测在过渡帧上解析 → verify_failed → 被吞成 verify_baseline_unknown)。
// 探测与字段核验(新鲜 /status 路径)共用同一根因,必须同款有界等待。

/// 探测:状态块异步渲染时不得在过渡帧上判失败。
#[test]
fn codex_probe_thinking_waits_for_the_async_status_block() {
    let mut session = codex_effort_tui()
        .with_delayed_status_block(2)
        .with_status_poll_reads(3);
    let value = probe_to(&mut session, RuntimeConfigField::Thinking)
        .expect("状态块异步渲染时,探测应有界等待后续帧");
    assert_eq!(value, "medium");
}

/// 探测(Permission):同款有界等待。
#[test]
fn codex_probe_permission_waits_for_the_async_status_block() {
    let mut session = codex_permission_tui();
    session.status.permission = Some(CODEX_PERMISSION_AUTO_STATUS.to_string());
    let mut session = session
        .with_delayed_status_block(2)
        .with_status_poll_reads(3);
    let value = probe_to(&mut session, RuntimeConfigField::Permission)
        .expect("状态块异步渲染时,探测应有界等待后续帧");
    assert_eq!(value, "auto");
}

// —— 饱和屏(0.167.1 真机,controller run 28c399c78ccf / cdc5e670c335)——
//
// `/status` 块 + composer 占满整屏:屏上**只有最后一块**可见。Permission
// 基线探测之前,屏上已留着上一命令(如上一字段的核验)的块 —— 新块把
// 旧块逐行滚出后,「可见块数不变 + 字段值不变」,旧的「块数增加 / 值变化」
// 两道新鲜性判据**同时失效**,但屏上这块仍是本次命令的真实渲染结果
// (帧历史上亲眼见过命令后的渲染活动,且画面已彻底稳定)。修复前探测在
// 这里恒 verify_failed(真机连续多 run 复现);修复后按「渲染活动 + 稳定」
// 回退接受当前块,值判定仍由调用方逐字比对,不放宽任何闸。

/// 探测(Permission):饱和屏 + 字段值未变 → 当前块仍应如实读出。
#[test]
fn codex_probe_permission_reads_saturated_unchanged_status() {
    let before = crate::verify_trace::native_probe_calls();
    // 先定值再预置旧块:饱和屏上「旧块」与本次新渲染的块**逐字一致**
    // (字段值没变) —— 这正是真机 0.167.1 的失败形态。
    let mut session = codex_permission_tui();
    session.status.permission = Some(CODEX_PERMISSION_AUTO_STATUS.to_string());
    let session = session
        .with_status_block()
        .with_saturated_status_screen()
        .with_delayed_status_block(2)
        .with_status_poll_reads(3);
    let mut session = session;
    let value = probe_to(&mut session, RuntimeConfigField::Permission)
        .expect("饱和屏上本次命令渲染的当前块应作为当轮真实基线");
    assert_eq!(value, "auto");
    assert_eq!(
        session.writes.len(),
        2,
        "探测只发 /status 正文 + Enter 各一键(不重发命令):{:?}",
        session.writes
    );
    assert_eq!(
        crate::verify_trace::native_probe_calls() - before,
        1,
        "原生探测必须留下一次零正文 runtime_native_probe 标记"
    );
}

/// 探测(thinking):饱和屏 + 档位**未变**(fresh C 的同值基线形态)→
/// 与 Permission 同款回退接受当前块(探测两个字段共用等待函数)。
#[test]
fn codex_probe_thinking_reads_saturated_unchanged_status() {
    let mut session = codex_effort_tui();
    session.status.thinking = Some("medium".to_string());
    let mut session = session
        .with_status_block()
        .with_saturated_status_screen()
        .with_delayed_status_block(2)
        .with_status_poll_reads(3);
    let value = probe_to(&mut session, RuntimeConfigField::Thinking)
        .expect("档位未变的饱和块仍应读出当轮真实档位");
    assert_eq!(value, "medium");
}

/// 陈旧块纪律(fail-closed 形态对齐真机事故,controller run 80e18607cd05
/// 之后重修):**Enter 被吞**(composer 保留命令文本,命令没执行)→ 屏上
/// 那块不是本次命令的产物 → not_proven。 composer 清空 + 完整块 + 画面
/// 稳定 已证明命令被消费且 TUI 按序执行(本地串行 TUI 不存在「composer
/// 清了但命令丢了」的路径);被吞(正文残留)与冻住(零画面变化)是
/// 真机可达的陈旧形态,必须继续拒绝。
#[test]
fn codex_probe_stale_block_fails_closed_when_enter_swallowed() {
    let mut session = codex_permission_tui();
    session.status.permission = Some(CODEX_PERMISSION_AUTO_STATUS.to_string());
    let mut session = session
        .with_status_block()
        .with_saturated_status_screen()
        .with_swallowed_enter();
    let error = probe_to(&mut session, RuntimeConfigField::Permission)
        .expect_err("Enter 被吞时 composer 保留命令文本,旧块不得作为当轮基线");
    assert_eq!(error.code, "agent_runtime_verify_failed");
    assert_eq!(
        session.writes.len(),
        2,
        "被吞键也不得重发 /status:{:?}",
        session.writes
    );
}

/// 渲染**始终不完**(块分帧渲染卡死 / 持续变化但 Permissions 段始终不
/// 完整)→ 有界等待耗尽 → not_proven,不重发命令。
#[test]
fn codex_probe_fails_closed_when_status_render_stalls() {
    let mut session = codex_permission_tui();
    session.status.permission = Some(CODEX_PERMISSION_AUTO_STATUS.to_string());
    let mut session = session.with_delayed_status_block(50);
    let error = probe_to(&mut session, RuntimeConfigField::Permission)
        .expect_err("块始终渲染不完时基线不可知");
    assert_eq!(error.code, "agent_runtime_verify_failed");
    assert_eq!(
        session.writes.len(),
        2,
        "渲染卡死也不得重发 /status:{:?}",
        session.writes
    );
}

// —— 极快渲染(0.167.1 真机,controller run 80e18607cd05 实证)——
//
// Enter 后 codex 先到一个 380B **纯样式重绘**(文本投影不变),~300ms 后
// 到 441B 块绘制(echo 清掉 + 块上屏)—— press 的 settle 窗口可能把响应
// 整段消费掉,press-based 流程的自有观察永远见不到渲染活动(controller
// run 80e18607cd05 按此失败)。修复:探测两键都 `press_key_only`(写后
// 不读),渲染活动只能由探测自己的身份闸观察见证;echo 帧(composer 持有
// 命令)先被 composer_holds 拒绝,块帧到达后按「消费 + 完整 + 稳定」接受。
// fake 的 delay 1 = 真机「响应在 Enter 后下一读才落地」的最小形态。

/// 探测(Permission):极快渲染 + 饱和屏 + 值未变 → 接受现有完整帧。
#[test]
fn codex_probe_permission_reads_saturated_fast_render_status() {
    let before = crate::verify_trace::native_probe_calls();
    let mut session = codex_permission_tui();
    session.status.permission = Some(CODEX_PERMISSION_AUTO_STATUS.to_string());
    let mut session = session
        .with_status_block()
        .with_saturated_status_screen()
        .with_delayed_status_block(1);
    let value = probe_to(&mut session, RuntimeConfigField::Permission)
        .expect("极快渲染的完整最终帧应作为当轮真实基线");
    assert_eq!(value, "auto");
    assert_eq!(
        session.writes.len(),
        2,
        "探测只发 /status 正文 + Enter 各一键(不重发命令):{:?}",
        session.writes
    );
    assert_eq!(
        crate::verify_trace::native_probe_calls() - before,
        1,
        "原生探测必须留下一次零正文 runtime_native_probe 标记"
    );
}

/// 探测(thinking):极快渲染 + 饱和屏同款。
#[test]
fn codex_probe_thinking_reads_saturated_fast_render_status() {
    let mut session = codex_effort_tui();
    session.status.thinking = Some("medium".to_string());
    let mut session = session
        .with_status_block()
        .with_saturated_status_screen()
        .with_delayed_status_block(1);
    let value = probe_to(&mut session, RuntimeConfigField::Thinking)
        .expect("极快渲染的饱和块仍应读出当轮真实档位");
    assert_eq!(value, "medium");
}

/// 字段核验(Permission,饱和屏):apply 后值已变 → 签名判据命中,照常
/// applied(与探测共用等待函数,核验路径不得回退成更宽)。
#[test]
fn codex_permission_verify_saturated_changed_value_applies() {
    let mut session = FakeTui::new(
        "codex",
        AgentUiStatus {
            model: Some(CODEX_MODEL_A_ANCHOR.to_string()),
            thinking: Some("medium".into()),
            permission: Some(CODEX_PERMISSION_DEFAULT_STATUS.into()),
            context_pct: None,
            context_detail: None,
        },
    )
    .with_status_block()
    .with_saturated_status_screen();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
}

/// 字段核验(新鲜 /status 路径)同款:异步渲染不得把已生效的字段误判成
/// verify_failed(与探测共用根因;picker 兜底在 0.166.0 形态下拿不到档位,
/// 不影响本用例的判定路径)。
#[test]
fn codex_effort_verify_waits_for_the_async_status_block() {
    let mut session = codex_effort_tui()
        .with_delayed_status_block(2)
        .with_status_poll_reads(3);
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("high"), None));
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
}

/// Permission 核验(新鲜 /status 路径):不注册 /permissions picker,核验
/// 只能走新鲜 /status —— 异步渲染下修复前必须如实失败,修复后有界等待
/// 拿到块。
#[test]
fn codex_permission_verify_waits_for_the_async_status_block() {
    let mut session = FakeTui::new(
        "codex",
        AgentUiStatus {
            model: Some(CODEX_MODEL_A_ANCHOR.to_string()),
            thinking: Some("medium".into()),
            permission: Some(CODEX_PERMISSION_DEFAULT_STATUS.into()),
            context_pct: None,
            context_detail: None,
        },
    )
    .with_status_block()
    .with_delayed_status_block(2)
    .with_status_poll_reads(3);
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, None, Some("read only")),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Permission]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
}

// —— reasoning 后缀折行(0.167.1 真机窄终端,run 631e8e3a1829)——
//
// 真机 `/status` 块在窄终端折行:`Model:` 行只有锚点,`(reasoning …,
// summaries auto)` 折到**下一行** —— 只在 `Model:` 行内找后缀会拿到
// None → 探测与字段核验双双 verify_failed。

/// 探测:reasoning 折到下一行时仍要拿到档位。
#[test]
fn codex_probe_thinking_reads_wrapped_status_reasoning() {
    let mut session = codex_effort_tui().with_wrapped_status_reasoning();
    let value = probe_to(&mut session, RuntimeConfigField::Thinking)
        .expect("reasoning 折行时探测仍应拿到当轮真实档位");
    assert_eq!(value, "medium");
}

/// 字段核验(新鲜 /status 路径)同款:折行不得把已生效的字段误判成
/// verify_failed。
#[test]
fn codex_effort_verify_reads_wrapped_status_reasoning() {
    let mut session = codex_effort_tui().with_wrapped_status_reasoning();
    let outcome = apply_to("codex", &mut session, &patch_of(None, Some("high"), None));
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Thinking]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
}

/// 有界等待的纪律(controller fix round 2):读失败 / 身份暂不可用即
/// fail closed(not_proven)—— 绝不重发 /status、不放宽 identity、不把
/// 多次读取拼成成功。
#[test]
fn codex_probe_never_resends_status_on_read_failure() {
    // echo 保留期间 pending 静默窗口由轮询桥接;读失败注入在读 #3 咬线
    // (echo 帧已见、块渲染前)—— 稳定确认建立在失败的读上,必须 fail
    // closed。
    let mut session = codex_effort_tui()
        .with_delayed_status_block(2)
        .with_status_poll_reads(3)
        .read_timeout_after_reads(2);
    let error = probe_to(&mut session, RuntimeConfigField::Thinking)
        .expect_err("读失败时探测必须 fail closed(not_proven)");
    assert_eq!(error.code, "agent_runtime_verify_failed");
    assert_eq!(
        session.writes.len(),
        2,
        "读失败不得重发 /status(只发过一次正文 + Enter):{:?}",
        session.writes
    );
}

// ============================================================================
// Task 6J:Claude model 的只读原生探测(前向基线 / fresh C 的真实当前模型)
// ============================================================================
//
// Claude 的状态栏**没有模型段**(catalog:模型由模型库绑定兜底)—— 绑定
// 兜底不是当轮真实证据,前向基线与 fresh C 的「默认未变」必须来自只读
// picker 证据:重开 `/model` picker,读「当前模型」行的 `✔` 标记,反查
// 目录行得到别名。探测只发 `/model` 正文 + Enter + Escape(只读交互,
// 不按提交键 `s`),证据口径与字段核验(`current_model_marked`)同款。

/// 探测行的构造助手(别名 + 该行的候选标签,与 `alias_candidates` 同形)。
fn probe_model_row(alias: &str, labels: &[&str]) -> super::ProbeModelRow {
    super::ProbeModelRow {
        alias: alias.to_string(),
        labels: labels.iter().map(|label| label.to_string()).collect(),
    }
}

fn claude_probe_to(
    session: &mut FakeTui,
    rows: &[super::ProbeModelRow],
) -> Result<String, FieldError> {
    super::claude::probe_session_field(session, RuntimeConfigField::Model, rows)
}

/// 当前模型行带 `✔` → 反查到目录行,返回该行的**别名**(闭集 token)。
///
/// 真实帧形态(2026-10-30 真机验收):`✔` 落在目录行
/// (`DeepSeek-offical (deepseek-flash) ✔`)上,不是「Default
/// (recommended)」行 —— 即使当前模型就是默认模型。
#[test]
fn claude_probe_reads_current_model_alias_from_picker_marker() {
    let before = crate::verify_trace::native_probe_calls();
    let mut session = claude_tui().with_current_label("DeepSeek-offical (deepseek-flash)");
    let rows = vec![
        probe_model_row(
            "kaya/deepseek-flash",
            &["DeepSeek-offical (deepseek-flash)"],
        ),
        probe_model_row("kaya/k3-256k", &["Kimi-code-0632 (k3-256k)"]),
    ];
    let value = claude_probe_to(&mut session, &rows).expect("✔ 行反查目录行应得到当轮真实模型别名");
    assert_eq!(value, "kaya/deepseek-flash");
    // 只读交互:`/model` 正文 + Enter + Escape —— **绝不按提交键 `s`**
    // (Enter 会写成新会话默认,s 会改当前会话;探测两者都不按)。
    assert_eq!(
        session.writes,
        vec![
            RuntimeKey::Text("/model".into()),
            RuntimeKey::Enter,
            RuntimeKey::Escape,
        ],
        "探测只发开 picker 与 Escape,不按任何提交键:{:?}",
        session.writes
    );
    assert_eq!(
        crate::verify_trace::native_probe_calls() - before,
        1,
        "原生探测必须留下一次零正文 runtime_native_probe 标记"
    );
}

/// `✔` 行不在目录闭集里(读到真实行,但不是任何目录行)→ 固定
/// `"unknown"` token(与 codex 探测同款语义:读到了但不可作为往返锚点,
/// 不猜、不冒充)。
#[test]
fn claude_probe_marks_row_outside_catalog_unknown() {
    let mut session = claude_tui().with_current_label("Kimi-code-0632 (k3-256k)");
    let rows = vec![probe_model_row(
        "kaya/deepseek-flash",
        &["DeepSeek-offical (deepseek-flash)"],
    )];
    let value = claude_probe_to(&mut session, &rows).expect("闭集外的 ✔ 行读到真实值,记 unknown");
    assert_eq!(value, "unknown");
}

/// 没有 `✔` 行(这个版本不渲染当前标记)→ 读不到当前模型 →
/// verify_failed(not_proven);picker 仍必须被证明关掉(不留无人管的
/// picker)。
#[test]
fn claude_probe_fails_closed_without_current_marker() {
    let mut session = claude_tui().no_current_marker();
    let rows = vec![probe_model_row(
        "kaya/deepseek-flash",
        &["DeepSeek-offical (deepseek-flash)"],
    )];
    let error = claude_probe_to(&mut session, &rows).expect_err("没有 ✔ 行时基线不可知");
    assert_eq!(error.code, "agent_runtime_verify_failed");
    // 收尾纪律:Escape 已发,picker 已关(假 TUI 的 picker 状态为证)。
    assert!(
        session.writes.contains(&RuntimeKey::Escape),
        "失败路径也要关 picker:{:?}",
        session.writes
    );
}

/// 区域里出现**两行** `✔`(歧义画面)→ fail closed,不猜哪一行是
/// 当前模型。
#[test]
fn claude_probe_fails_closed_on_ambiguous_current_rows() {
    let mut session = claude_tui();
    session.picker_literal = Some(
        "\
  Select model
  ❯ DeepSeek-offical (deepseek-flash) ✔
    Kimi-code-0632 (k3-256k) ✔
  Enter to set as default · s to use this session only · Esc to cancel
"
        .to_string(),
    );
    let rows = vec![probe_model_row(
        "kaya/deepseek-flash",
        &["DeepSeek-offical (deepseek-flash)"],
    )];
    let error =
        claude_probe_to(&mut session, &rows).expect_err("两行 ✔ 是歧义画面,必须 fail closed");
    assert_eq!(error.code, "agent_runtime_verify_failed");
}

/// Task 6K:探测服务 claude 的全部三个字段(model / thinking / permission)。
/// thinking 探测重开 `/effort` slider 读 `▲` 当前档位;permission 探测是
/// **零按键**的只读投影(verified_status 的状态栏解析)。
#[test]
fn claude_probe_reads_current_effort_from_slider() {
    let before = crate::verify_trace::native_probe_calls();
    let mut session = claude_tui();
    let value = super::claude::probe_session_field(&mut session, RuntimeConfigField::Thinking, &[])
        .expect("slider 的 ▲ 行应给出当轮真实思考档位");
    assert_eq!(value, "high");
    // 只读交互:`/effort` 正文 + Enter + Escape —— **绝不按 `s`**(那是
    // session-only 提交键,会把当前档位改掉)。
    assert_eq!(
        session.writes,
        vec![
            RuntimeKey::Text("/effort".into()),
            RuntimeKey::Enter,
            RuntimeKey::Escape,
        ],
        "探测只发开 slider 与 Escape,不按任何提交键:{:?}",
        session.writes
    );
    assert_eq!(
        crate::verify_trace::native_probe_calls() - before,
        1,
        "原生探测必须留下一次零正文 runtime_native_probe 标记"
    );
}

/// 这个版本没有 `/effort` slider(区域发现失败)→ 读不到当前档位 →
/// 基线不可知(not_proven)。Driver 发过开 slider 的命令但证明不了
/// 「没有 slider 被留下」→ 收尾兜底也关不上 → 如实报 cleanup_failed
/// (与 model 探测的 cleanup 纪律同款;两种码都是 not_proven,绝不把
/// 「可能留着一个 slider」报成探测成功)。
#[test]
fn claude_probe_fails_closed_when_effort_slider_missing() {
    let mut session = FakeTui::new(
        "claude-code",
        AgentUiStatus {
            model: None,
            thinking: None,
            permission: Some("manual".into()),
            context_pct: None,
            context_detail: None,
        },
    )
    .permission_cycle(&["manual", "accept edits", "plan", "auto"])
    .sticky_text("High effort (default)");
    let error = super::claude::probe_session_field(&mut session, RuntimeConfigField::Thinking, &[])
        .expect_err("没有 /effort slider 时思考基线不可知");
    assert_eq!(error.code, "agent_runtime_cleanup_failed");
}

/// Permission 探测 = 已核验状态栏的只读投影(claude 状态栏有权限段,
/// `⏵⏵ auto mode on` 这类行是真实屏幕解析,不是绑定兜底)→ **零按键**。
#[test]
fn claude_probe_reads_permission_from_verified_status() {
    let before = crate::verify_trace::native_probe_calls();
    let mut session = claude_tui();
    let value =
        super::claude::probe_session_field(&mut session, RuntimeConfigField::Permission, &[])
            .expect("状态栏权限段应给出当轮真实权限模式");
    assert_eq!(value, "manual");
    assert!(
        session.writes.is_empty(),
        "permission 探测是零按键只读投影:{:?}",
        session.writes
    );
    assert_eq!(
        crate::verify_trace::native_probe_calls() - before,
        1,
        "原生探测必须留下一次零正文 runtime_native_probe 标记"
    );
}

/// 状态栏权限值不在闭集(`manual/accept edits/plan/auto`)里 → 固定
/// `"unknown"` token(读到真实值但不可作为往返锚点,不猜、不冒充)。
#[test]
fn claude_probe_marks_permission_outside_closed_set_unknown() {
    let mut session = claude_tui().with_status_permission("bypass permissions");
    let value =
        super::claude::probe_session_field(&mut session, RuntimeConfigField::Permission, &[])
            .expect("闭集外的权限段读到真实值,记 unknown");
    assert_eq!(value, "unknown");
    assert!(
        session.writes.is_empty(),
        "permission 探测是零按键只读投影:{:?}",
        session.writes
    );
}

/// 状态栏权限值的大小写 / 连字符形态归一到闭集 token(与
/// `status_matches` 同一归一口径)。
#[test]
fn claude_probe_normalizes_permission_status_value() {
    let mut session = claude_tui().with_status_permission("Accept-Edits");
    let value =
        super::claude::probe_session_field(&mut session, RuntimeConfigField::Permission, &[])
            .expect("归一后应落在闭集里");
    assert_eq!(value, "accept edits");
}

/// Escape 关不掉 picker(清理失败)→ 收尾兜底再关一次仍失败 →
/// cleanup_failed;**绝不**把「picker 还开着」报成探测成功。
#[test]
fn claude_probe_fails_closed_when_picker_cannot_be_closed() {
    let mut session = claude_tui()
        .with_current_label("DeepSeek-offical (deepseek-flash)")
        .cleanup_ignored();
    let rows = vec![probe_model_row(
        "kaya/deepseek-flash",
        &["DeepSeek-offical (deepseek-flash)"],
    )];
    let error =
        claude_probe_to(&mut session, &rows).expect_err("picker 关不掉时必须 cleanup_failed");
    assert_eq!(error.code, "agent_runtime_cleanup_failed");
}

// ============================================================================
// Task 6L:OpenCode model 的只读原生探测(桌面验收的状态栏兜底证据)
// ============================================================================
//
// OpenCode 状态栏**有**模型段(完整行锚点形态)—— 桌面验收的基线优先取
// 生产 watcher 的新鲜状态栏;状态栏读不到(窄终端紧凑布局 / 首页视图
// 状态行不在尾部窗口)时回落本探测:重开 `/models` 对话框,在**弹层**里找
// 「当前模型行」的 `●` 标记(与 `verify_model_by_picker` 同一证据口径),
// 反查探测行得到别名。只读交互:只发 `/models` 正文 + Enter + Escape ——
// 不导航(方向键会移动焦点)、不按提交 Enter(那会把焦点行提交掉)。

fn opencode_probe_to(
    session: &mut OpencodeTui,
    rows: &[super::ProbeModelRow],
) -> Result<String, FieldError> {
    super::opencode::probe_session_field(session, RuntimeConfigField::Model, rows)
}

/// 当前模型行带 `●` → 反查到探测行,返回该行的**别名**(闭集 token)。
#[test]
fn opencode_probe_reads_current_model_alias_from_marker() {
    let before = crate::verify_trace::native_probe_calls();
    let mut session = OpencodeTui::new();
    let rows = vec![
        probe_model_row("kaya/live-a", &["isolated mock (live-a)"]),
        probe_model_row("kaya/live-b", &["isolated mock (live-b)"]),
    ];
    let value =
        opencode_probe_to(&mut session, &rows).expect("● 行反查探测行应得到当轮真实模型别名");
    assert_eq!(value, "kaya/live-a");
    // 只读交互:`/models` 正文 + Enter + Escape —— **不导航、不按提交
    // Enter**(方向键 / 提交 Enter 都会改变会话状态,探测两者都不按)。
    assert_eq!(
        session.writes,
        vec![
            RuntimeKey::Text("/models".into()),
            RuntimeKey::Enter,
            RuntimeKey::Escape,
        ],
        "探测只发开对话框与 Escape,不导航、不按提交键:{:?}",
        session.writes
    );
    assert_eq!(
        crate::verify_trace::native_probe_calls() - before,
        1,
        "原生探测必须留下一次零正文 runtime_native_probe 标记"
    );
}

/// `●` 行不在探测行闭集里(读到真实行,但不是任何目录行)→ 固定
/// `"unknown"` token(与 claude / codex 探测同款语义:读到了但不可作为
/// 往返锚点,不猜、不冒充)。
#[test]
fn opencode_probe_marks_row_outside_catalog_unknown() {
    let mut session = OpencodeTui::new();
    let rows = vec![probe_model_row("kaya/live-b", &["isolated mock (live-b)"])];
    let value = opencode_probe_to(&mut session, &rows).expect("闭集外的 ● 行读到真实值,记 unknown");
    assert_eq!(value, "unknown");
}

/// 弹层里没有 `●` 行(这个版本不渲染当前标记)→ 读不到当前模型 →
/// verify_failed(not_proven);picker 仍必须被证明关掉(不留无人管的
/// 对话框)。
#[test]
fn opencode_probe_fails_closed_without_current_marker() {
    let mut session = OpencodeTui::new();
    let marked = usize::from(OPENCODE_CURRENT_ROW);
    session.lines[marked] = session.lines[marked].replacen('●', " ", 1);
    session.current_row = None;
    let rows = vec![probe_model_row("kaya/live-a", &["isolated mock (live-a)"])];
    let error = opencode_probe_to(&mut session, &rows).expect_err("没有 ● 行时基线不可知");
    assert_eq!(error.code, "agent_runtime_verify_failed");
    assert!(
        session.writes.contains(&RuntimeKey::Escape),
        "失败路径也要关对话框:{:?}",
        session.writes
    );
}

/// 弹层里出现**两行** `●`(歧义画面)→ fail closed,不猜哪一行是
/// 当前模型。
#[test]
fn opencode_probe_fails_closed_on_ambiguous_current_rows() {
    let mut session = OpencodeTui::new();
    let anchor_at = session.lines[36]
        .find("isolated mock (live-b)")
        .expect("fixture 36 行是 live-b 目录行");
    session.lines[36].insert_str(anchor_at, "● ");
    let rows = vec![probe_model_row("kaya/live-a", &["isolated mock (live-a)"])];
    let error =
        opencode_probe_to(&mut session, &rows).expect_err("两行 ● 是歧义画面,必须 fail closed");
    assert_eq!(error.code, "agent_runtime_verify_failed");
}

/// 样式帧读不到(探测路径:弹层定位不了)→ 字段级 unsupported
/// (not_proven),零提交以外的键一个不再发。
#[test]
fn opencode_probe_fails_closed_when_styled_frame_unavailable() {
    let mut session = OpencodeTui::new();
    session.styled_unavailable = true;
    let rows = vec![probe_model_row("kaya/live-a", &["isolated mock (live-a)"])];
    let error =
        opencode_probe_to(&mut session, &rows).expect_err("读不到样式帧时弹层定位不了,基线不可知");
    assert_eq!(error.code, "agent_runtime_unsupported");
}

/// Escape 关不掉对话框(清理失败)→ 收尾兜底再关一次仍失败 →
/// cleanup_failed;**绝不**把「对话框还开着」报成探测成功。
#[test]
fn opencode_probe_fails_closed_when_picker_cannot_be_closed() {
    let mut session = OpencodeTui::new().cleanup_ignored();
    let rows = vec![probe_model_row("kaya/live-a", &["isolated mock (live-a)"])];
    let error =
        opencode_probe_to(&mut session, &rows).expect_err("对话框关不掉时必须 cleanup_failed");
    assert_eq!(error.code, "agent_runtime_cleanup_failed");
}

// ─── Task 6L fix round 1(controller run a533329b6746)────────────────────
//
// run 实证:`opencode-model` 的 native 结局 failed / agent_runtime_unsupported,
// open_sequence=0,apply ~1s 零按键 —— 数据层明明已证明目标在闭集内
// (credential-ready 目录给了别名,弹窗提供了选项,基线 / B / C / violations
// 全部成立)。根因是 `apply_model` 把 `model_target` 的**外层**错误(读闸
// 竞争 / 采样超时的 `runtime_session_unavailable:*`)blanket 映射成
// unsupported —— 瞬时可重试的证据不足被写成「数据层不支持」。同时
// opencode 的提交路径不经 `Driver::open_picker`(样式帧逐键),从未留下
// `runtime_open_sequence` 标记,即使提交成功也过不了验收的 open_sequence
// 闸(codex 直参路径的同款先例,6K)。

/// 目录解析的**瞬时不可用**(读闸竞争)是 verify_failed(可见错误、可
/// 重试),**不是** unsupported —— unsupported 只允许数据层明确证明目标
/// 闭集外(controller run a533329b6746 把这条写成了 unsupported,生产
/// 缺陷被藏成「不支持」)。
#[test]
fn opencode_model_transient_gate_error_is_verify_failed_not_unsupported() {
    let mut session = OpencodeTui::new();
    session.target_gate_busy = true;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty());
    assert_eq!(
        outcome.failed[0].code, "agent_runtime_verify_failed",
        "读闸竞争的瞬时不可用必须报 verify_failed(可重试),不是 unsupported"
    );
    assert!(
        session.writes.is_empty(),
        "字段失败前不得发任何键:{:?}",
        session.writes
    );
}

/// 数据层明确证明目标不可用(目录解析失败 = 固定 unsupported 串)仍报
/// unsupported —— 上面的归类修复不得把真 unsupported 改没。
#[test]
fn opencode_model_resolution_failure_stays_unsupported() {
    let mut session = OpencodeTui::new();
    session.catalog = FakeCatalog::ResolutionFailed;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty());
    assert_eq!(
        outcome.failed[0].code, "agent_runtime_unsupported",
        "数据层解析失败(unsupported 串)仍必须报 unsupported"
    );
    assert!(
        session.writes.is_empty(),
        "unsupported 零写入:{:?}",
        session.writes
    );
}

/// opencode 的模型提交路径(不经 `Driver::open_picker`,样式帧逐键)同样
/// 必须留下一次 `runtime_open_sequence` 零正文标记 —— 否则桌面验收无法
/// 用同一套证据口径区分「原生交互序列真的发生过」与「凭空报 applied」
/// (codex 直参路径的同款先例;标记落在首键之前、全部零键前置闸通过之后)。
#[test]
fn opencode_model_apply_records_the_native_open_sequence_marker() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        1,
        "opencode 的模型 picker 路径必须留下一次原生交互序列标记"
    );
}

/// 零键前置闸拒掉(unsupported)→ 不得留下交互序列标记(与 codex 的
/// 「闭集外零按键零标记」同款纪律)。
#[test]
fn opencode_model_prekey_rejection_records_no_open_sequence_marker() {
    let before = crate::verify_trace::open_sequence_calls();
    let mut session = OpencodeTui::new();
    session.target_gate_busy = true;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty());
    assert_eq!(
        crate::verify_trace::open_sequence_calls() - before,
        0,
        "零键前置拒写不得留下原生交互序列标记"
    );
}

// ─── Task 6L fix round 2(controller run ac7d09af171b)────────────────────
//
// run 实证:open_sequence=1(前置闸全过、首键已发),仍 unsupported —— 失败
// 发生在弹层 locate / 焦点导航。真机桌面帧(52×25,vt100 网格投影)与
// 160 列 harness 帧的关键结构差异:opencode **整屏带显式背景色**,标题行
// 上有多个非默认背景区间(屏幕背景在左右缘各占一段),`locate_modal`
// 的「标题行恰好一段非默认背景」把真机帧判成「形态未知」;且弹层下方的
// 屏幕背景行也被 `modal_rows` 一路收进弹层,焦点判定被污染成多命中。
// 两处都按**弹层本体背景**这一真实结构修正,完整行锚点 / 唯一焦点 /
// 同帧证据 / Search 安全文本 / variant Default / 关闭证明全部不变。

/// 真机桌面帧(controller run ac7d09af171b 的 pane 日志经仓库自带
/// 渲染器投影,52×25,opencode 1.19.5):整屏显式背景 16,弹层本体 233,
/// 焦点行 216(侧 padding 保留 233)。
const OPENCODE_DESKTOP_FIXTURE: &str = include_str!("fixtures/opencode_models_picker_desktop.json");

const DESKTOP_ANCHOR_A: &str = "isolated mock (live-a)";
const DESKTOP_ANCHOR_B: &str = "isolated mock (live-b)";

/// 桌面帧里的弹层行号(0 起):标题 7 / Search 9 / provider 头 11 /
/// 当前模型行 12(● + 焦点)/ 目标行 13 / 页脚 15。
const DESKTOP_TITLE_ROW: u16 = 7;
const DESKTOP_CURRENT_ROW: u16 = 12;
const DESKTOP_TARGET_ROW: u16 = 13;

fn desktop_frame() -> (Vec<String>, Vec<ScreenStyleSpan>) {
    let value: serde_json::Value =
        serde_json::from_str(OPENCODE_DESKTOP_FIXTURE).expect("fixture json");
    let text = value["text"].as_str().expect("fixture text").to_string();
    let mut spans: Vec<ScreenStyleSpan> = Vec::new();
    for item in value["spans"].as_array().expect("fixture spans") {
        spans.push(ScreenStyleSpan {
            row: item[0].as_u64().expect("row") as u16,
            start_col: item[1].as_u64().expect("start") as u16,
            end_col: item[2].as_u64().expect("end") as u16,
            background: ScreenBackground::Indexed(item[3].as_u64().expect("bg") as u8),
        });
    }
    (text.split('\n').map(str::to_string).collect(), spans)
}

/// 桌面真机帧驱动的假会话:对话框开着时渲染真机帧(焦点可在当前模型行
/// 与目标行之间移动),关闭时渲染空闲状态栏。
struct OpencodeDesktopTui {
    lines: Vec<String>,
    base_spans: Vec<ScreenStyleSpan>,
    picker_open: bool,
    /// 焦点是否已移到目标行(live-b)。
    focus_on_target: bool,
    status: AgentUiStatus,
    catalog: FakeCatalog,
    target: Option<ModelTarget>,
    target_alias: String,
    writes: Vec<RuntimeKey>,
}

impl OpencodeDesktopTui {
    fn new() -> Self {
        let (lines, spans) = desktop_frame();
        Self {
            lines,
            base_spans: spans,
            picker_open: false,
            focus_on_target: false,
            status: AgentUiStatus {
                model: Some(DESKTOP_ANCHOR_A.to_string()),
                thinking: Some("high".into()),
                permission: Some("build".into()),
                context_pct: None,
                context_detail: None,
            },
            catalog: FakeCatalog::Legacy,
            target: None,
            target_alias: String::new(),
            writes: Vec::new(),
        }
    }

    fn with_target(mut self, alias: &str, anchor: &str) -> Self {
        self.target = Some(ModelTarget {
            provider_id: "mock".into(),
            model_id: anchor
                .rsplit_once(" (")
                .map(|(id, _)| id)
                .unwrap_or(anchor)
                .to_string(),
            provider_name: "isolated mock".into(),
            display: anchor.to_string(),
            display_name: None,
        });
        self.target_alias = alias.to_string();
        self
    }

    fn resolve(&self, alias: &str) -> Option<ModelTarget> {
        if alias == self.target_alias {
            return self.target.clone();
        }
        None
    }

    /// 当前帧样式:焦点行的 216 按焦点位置生成(真机形态:233 / 216 / 233)。
    fn frame_spans(&self) -> Vec<ScreenStyleSpan> {
        let focus = if self.focus_on_target {
            DESKTOP_TARGET_ROW
        } else {
            DESKTOP_CURRENT_ROW
        };
        let mut spans: Vec<ScreenStyleSpan> = self
            .base_spans
            .iter()
            .filter(|span| span.row != DESKTOP_CURRENT_ROW && span.row != DESKTOP_TARGET_ROW)
            .cloned()
            .collect();
        for row in [DESKTOP_CURRENT_ROW, DESKTOP_TARGET_ROW] {
            if row == focus {
                spans.push(ScreenStyleSpan {
                    row,
                    start_col: 1,
                    end_col: 2,
                    background: ScreenBackground::Indexed(233),
                });
                spans.push(ScreenStyleSpan {
                    row,
                    start_col: 2,
                    end_col: 50,
                    background: ScreenBackground::Indexed(216),
                });
                spans.push(ScreenStyleSpan {
                    row,
                    start_col: 50,
                    end_col: 51,
                    background: ScreenBackground::Indexed(233),
                });
            } else {
                spans.push(ScreenStyleSpan {
                    row,
                    start_col: 1,
                    end_col: 51,
                    background: ScreenBackground::Indexed(233),
                });
            }
        }
        spans
    }

    fn frame_text(&self) -> String {
        if self.picker_open {
            return self.lines.join("\n");
        }
        // 空闲态:状态栏(模型段 = 完整行锚点形态)。
        format!(
            "  opencode ready\n  Build · {} kaya\n",
            self.status.model.clone().unwrap_or_default()
        )
    }
}

impl RuntimeSession for OpencodeDesktopTui {
    fn agent_id(&self) -> &str {
        "opencode"
    }

    fn state(&self) -> RuntimeSessionState {
        RuntimeSessionState::Idle
    }

    fn read_screen(&mut self) -> Result<String, String> {
        Ok(self.frame_text())
    }

    fn write_key(&mut self, key: RuntimeKey) -> Result<(), String> {
        self.writes.push(key.clone());
        if self.picker_open {
            match key {
                RuntimeKey::Down => self.focus_on_target = true,
                RuntimeKey::Up => self.focus_on_target = false,
                RuntimeKey::Enter => {
                    // 提交焦点行:当前模型标记移到焦点行,状态栏换模型。
                    self.lines[usize::from(DESKTOP_CURRENT_ROW)] =
                        self.lines[usize::from(DESKTOP_CURRENT_ROW)].replacen('●', " ", 1);
                    let committed = if self.focus_on_target {
                        DESKTOP_TARGET_ROW
                    } else {
                        DESKTOP_CURRENT_ROW
                    };
                    let anchor = self.lines[usize::from(committed)].trim().to_string();
                    self.lines[usize::from(committed)] = format!("   ● {anchor}");
                    self.status.model = Some(anchor);
                    self.picker_open = false;
                }
                RuntimeKey::Escape => self.picker_open = false,
                _ => {}
            }
            return Ok(());
        }
        match key {
            RuntimeKey::Text(text) if text == "/models" => {}
            RuntimeKey::Enter => self.picker_open = true,
            _ => {}
        }
        Ok(())
    }

    fn verified_status(&mut self) -> Result<AgentUiStatus, String> {
        Ok(self.status.clone())
    }

    fn instance_generation(&self) -> String {
        "1:0".to_string()
    }

    fn model_target(&mut self, alias: &str) -> Result<Option<ModelTarget>, String> {
        match self.catalog {
            FakeCatalog::Legacy => Ok(self.resolve(alias)),
            FakeCatalog::ResolutionFailed | FakeCatalog::AliasMissing => {
                Err(RUNTIME_ERR_UNSUPPORTED.to_string())
            }
        }
    }

    fn read_styled_screen(&mut self) -> Result<Option<StyledRuntimeScreen>, String> {
        Ok(Some(StyledRuntimeScreen {
            text: self.frame_text(),
            resize_generation: 0,
            spans: self.frame_spans(),
        }))
    }

    fn read_styled_screen_within(
        &mut self,
        _timeout: Duration,
    ) -> Result<Option<StyledRuntimeScreen>, String> {
        self.read_styled_screen()
    }
}

/// 弹层标题的列区间必须按**终端格**算(2026-11-14 #185:旧实现拿 lowercase
/// 字符串的**字节**下标当列号,又用 `chars().count()` 算长度)。
///
/// 前缀用**非 ASCII 的空白**(全角空格 U+3000 / NBSP U+00A0):它们会被
/// 行首 trim 去掉(所以旧实现照样选中这一行),但字节数 ≠ 格数 —— 旧的
/// 字节下标让标题区间整体右移,一旦右侧还有另一段背景(真机帧左右缘就是
/// 屏幕背景),覆盖判定会命中**两段** ⇒ 弹层被判「形态未知」fail-closed。
/// 这里直接断言定位出的列区间。
#[test]
fn opencode_modal_title_columns_follow_renderer_grid_cells() {
    // (前缀, 标题起始列, 标题结束列):标题 12 格宽。
    let cases = [
        ("\u{3000}", 2u16, 14u16),   // 全角空格:3 字节 / 2 格
        ("\u{3000}\u{3000}", 4, 16), // 两个全角空格:6 字节 / 4 格
        ("\u{00A0}", 1, 13),         // NBSP:2 字节 / 1 格
        ("  ", 2, 14),               // ASCII 对照:字节 == 格
    ];
    for (prefix, start, end) in cases {
        let sample = styled_row_frame(&format!("{prefix}Select model"), start, end);
        assert!(
            usize::from(start) <= prefix.len(),
            "{prefix:?}: 回归前提——非 ASCII 前缀的格数小于字节数"
        );
        assert_eq!(
            super::opencode::modal_geometry(&sample),
            Some((0, start, end, ScreenBackground::Indexed(233))),
            "{prefix:?}: 标题列区间必须是网格列(弹层本体 {start}..{end})"
        );
    }
}

/// 同一形态下的**满宽屏幕背景**对照(真机 fixture 的左右缘):列区间不变,
/// 且旧的字节下标会同时命中弹层本体与右侧屏幕背景(两段 ⇒ 拒认)。
#[test]
fn opencode_modal_title_columns_are_stable_with_screen_background_edges() {
    let sample = styled_row_frame("\u{3000}Select model", 2, 14);
    assert_eq!(
        super::opencode::modal_geometry(&sample),
        Some((0, 2, 14, ScreenBackground::Indexed(233)))
    );
    // 全宽帧(左右各有屏幕背景边 + 弹层中间的标题)同样是唯一一段。
    let mut wide = styled_row_frame("\u{3000}Select model   esc", 2, 20);
    wide.spans.push(ScreenStyleSpan {
        row: 0,
        start_col: 20,
        end_col: 40,
        background: ScreenBackground::Indexed(234),
    });
    assert_eq!(
        super::opencode::modal_geometry(&wide),
        Some((0, 2, 20, ScreenBackground::Indexed(233)))
    );
}

/// 标题必须**紧跟行首空白**:屏上更靠后 / 前面还有可见字符出现的同名文字
/// 不能当标题(保持标题精确匹配,不放宽成任意子串 —— 放宽会让屏上任何写着
/// `Select model` 的历史行变成弹层标题)。
#[test]
fn opencode_modal_title_must_follow_only_leading_spaces() {
    for text in ["x Select model", "│ Select model", "│x Select model"] {
        let sample = styled_row_frame(text, 2, 14);
        assert_eq!(
            super::opencode::modal_geometry(&sample),
            None,
            "{text:?}: 标题不在行首空白之后 ⇒ 必须 fail-closed"
        );
    }
}

/// 一行的样式帧:屏幕背景 [0,start) + 弹层本体 [start,end) + 屏幕背景
/// [end,end+1)(与真机帧同形:整屏显式背景,弹层嵌在中间)。
fn styled_row_frame(text: &str, start: u16, end: u16) -> StyledRuntimeScreen {
    StyledRuntimeScreen {
        text: text.to_string(),
        resize_generation: 1,
        spans: vec![
            ScreenStyleSpan {
                row: 0,
                start_col: 0,
                end_col: start,
                background: ScreenBackground::Indexed(234),
            },
            ScreenStyleSpan {
                row: 0,
                start_col: start,
                end_col: end,
                background: ScreenBackground::Indexed(233),
            },
            ScreenStyleSpan {
                row: 0,
                start_col: end,
                end_col: end + 1,
                background: ScreenBackground::Indexed(234),
            },
        ],
    }
}

/// 桌面真机帧(整屏显式背景):模型提交必须正常走完焦点导航 + Enter +
/// 状态栏核验(controller run ac7d09af171b 在同一帧上 unsupported ——
/// 真机形态不识别,生产缺陷)。
#[test]
fn opencode_model_applies_on_the_desktop_full_background_frame() {
    let mut session = OpencodeDesktopTui::new().with_target("kaya/live-b", DESKTOP_ANCHOR_B);
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "桌面真机帧(整屏显式背景)上模型字段必须可提交:{:?}",
        outcome.failed
    );
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(
        session.status.model.as_deref(),
        Some(DESKTOP_ANCHOR_B),
        "committed model must be the target anchor"
    );
    assert!(
        session.writes.contains(&RuntimeKey::Down),
        "焦点必须从当前模型行导航到目标行:{:?}",
        session.writes
    );
}

/// 探测行构建(纯函数):从模型库快照得到「别名 → 候选标签」。
/// 自定义显示名整条替换行文字(候选第一位);目录解析冲突的行**不进**
/// 探测行(✔ 落在这种行上 → unknown,不猜)。
#[test]
fn probe_model_rows_builds_alias_labels_from_library() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("model-library.json");
    let library = serde_json::json!({
        "version": 2,
        "providers": [
            {
                "id": "p_aaaa0001",
                "name": "Deepseek",
                "models": [
                    { "id": "deepseek-v4", "slug": "deepseek-v4" },
                    {
                        "id": "kimi-for-coding",
                        "slug": "kimi-for-coding",
                        "display_name": "我的 Kimi 模型"
                    }
                ]
            },
            {
                "id": "p_bbbbbbbb",
                "name": "Deepseek EU",
                "models": [
                    // 同名模型但 provider 名不同 → 锚点不冲突,正常进探测行。
                    { "id": "deepseek-v4", "slug": "deepseek-v4-2" }
                ]
            },
            {
                "id": "p_cccccccc",
                "name": "Deepseek",
                "models": [
                    // 与 p_aaaa0001 的 deepseek-v4 **同名同 provider 名** →
                    // 完整行锚点冲突:两行都不进探测行(fail-closed,不猜)。
                    { "id": "deepseek-v4", "slug": "deepseek-v4-3" }
                ]
            }
        ]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&library).unwrap()).unwrap();
    let store = crate::model_library::load_library(&path).expect("库应可读");
    let providers = crate::model_library::providers_of(&store).expect("providers 应可解析");
    let rows = super::probe_model_rows(&providers);
    let by_alias: std::collections::HashMap<_, _> = rows
        .iter()
        .map(|row| (row.alias.as_str(), row.labels.clone()))
        .collect();
    // 自定义显示名行:显示名在候选第一位,完整行锚点兜底。
    assert_eq!(
        by_alias["kaya/kimi-for-coding"],
        vec![
            "我的 Kimi 模型".to_string(),
            "Deepseek (kimi-for-coding)".to_string()
        ]
    );
    // 同名模型、provider 名不同 → 锚点天然消歧,两行都在。
    assert_eq!(
        by_alias["kaya/deepseek-v4-2"],
        vec!["Deepseek EU (deepseek-v4)".to_string()]
    );
    // 冲突行(两个 provider 都有 Deepseek (deepseek-v4) 锚点)不进探测行。
    assert!(!by_alias.contains_key("kaya/deepseek-v4"));
    assert!(!by_alias.contains_key("kaya/deepseek-v4-3"));
}

/// 目录解析失败(库读不到 / 库损坏)→ 字段级 unsupported + **零写入**。
#[test]
fn codex_model_unresolved_catalog_target_writes_nothing() {
    let mut session = codex_model_tui().with_catalog(FakeCatalog::ResolutionFailed);
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(
        session.writes.is_empty(),
        "目录解析失败不得发任何键:{:?}",
        session.writes
    );
}

/// 目录解析的**会话层**失败不是数据层结论(2026-11-14 #185,与 opencode
/// 61adb1ea 同型):`runtime_session_unavailable:*`(读闸竞争 / 采样超时)
/// 是瞬时、可重试的 `verify_failed`;`runtime_session_gone:*` 与
/// `agent_runtime_instance_changed` 是实例换代(`instance_changed`)。这些都
/// **不得**被 blanket 映射成 unsupported —— 那会把一次可重试的读缺口写成
/// 「数据层不支持」,把生产缺陷藏起来。
#[test]
fn codex_model_session_error_is_not_blanket_unsupported() {
    for (message, expected) in [
        (
            "runtime_session_unavailable:identity_read_gate_busy",
            "agent_runtime_verify_failed",
        ),
        (
            "runtime_session_unavailable:screen_sample_timeout",
            "agent_runtime_verify_failed",
        ),
        (
            "runtime_session_gone:pane removed",
            "agent_runtime_instance_changed",
        ),
        (
            "agent_runtime_instance_changed",
            "agent_runtime_instance_changed",
        ),
        ("status bar unavailable", "agent_runtime_verify_failed"),
    ] {
        let mut session = codex_model_tui().with_model_target_session_error(message);
        let outcome = apply_to(
            "codex",
            &mut session,
            &patch_of(Some("kaya/live-b"), None, None),
        );
        assert!(outcome.applied.is_empty(), "{message}: {outcome:?}");
        assert_eq!(outcome.failed.len(), 1, "{message}: {outcome:?}");
        assert_eq!(
            outcome.failed[0].field,
            RuntimeConfigField::Model,
            "{message}"
        );
        assert_eq!(
            outcome.failed[0].code, expected,
            "{message}: session 类错误必须保留真实归类,不得 blanket unsupported"
        );
        assert!(
            session.writes.is_empty(),
            "{message}: 字段失败前不得发任何键:{:?}",
            session.writes
        );
        assert_eq!(session.commit_attempts, 0, "{message}: 不得提交");
    }
    // 对照:真正的数据层结论(目录解析失败)仍是 unsupported —— 上面的收窄
    // 不得把真 unsupported 改没。
    let mut session = codex_model_tui().with_catalog(FakeCatalog::ResolutionFailed);
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(session.writes.is_empty(), "{:?}", session.writes);
}

/// 别名不在目录里(显式 legacy 会话:`Ok(None)`)→ 同样零写入。
#[test]
fn codex_model_missing_catalog_entry_writes_nothing() {
    let mut session = codex_model_tui();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/does-not-exist"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(session.writes.is_empty(), "{:?}", session.writes);
}

/// Codex 模型切换:别名含**不可见双向字符** ⇒ 字段级 unsupported、零写入。
///
/// 别名会被原样打进 codex 的 composer(`/model <别名>`)—— 不可见字符
/// (U+202E RLO / U+200B ZWSP 等)原样打进去等于给 TUI 一个注入口:
/// 屏幕上看着是 `kaya/live-b`,实际字节里藏着方向覆盖。
///
/// 注意:值归一那道闸(`normalize_model_alias`)只拒**控制字符**与行/段
/// 分隔符 —— 不可见双向 / 零宽字符**能绕过它**,所以执行侧要自己再拦一道
/// (与 picker 候选标签同一道判定)。
#[test]
fn codex_model_with_invisible_alias_characters_writes_nothing() {
    for unsafe_alias in [
        "kaya/live\u{202e}b", // RLO:方向覆盖
        "kaya/live\u{200b}b", // ZWSP:零宽空格
    ] {
        let mut session = codex_model_tui();
        session.model_targets.insert(
            unsafe_alias.to_string(),
            ModelTarget {
                provider_id: "mock".into(),
                model_id: "live-b".into(),
                provider_name: "isolated mock".into(),
                display: CODEX_MODEL_B_ANCHOR.into(),
                display_name: None,
            },
        );
        let outcome = execute_runtime_patch(
            &mut session,
            "codex",
            &RuntimeConfigPatch {
                model: Some(unsafe_alias.to_string()),
                ..RuntimeConfigPatch::default()
            },
        )
        .expect("execution");
        assert!(outcome.applied.is_empty(), "{:?}", outcome.applied);
        assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
        assert_eq!(outcome.failed[0].code, RUNTIME_ERR_UNSUPPORTED);
        assert!(
            session.writes.is_empty(),
            "an unsafe alias must not be typed at all: {:?}",
            session.writes
        );
    }
}

/// **陈旧 `/status` 不得让字段 applied**:屏上只有变更前那一块(新的还没
/// 渲染出来),且当前模型确实没切过去 —— 两条路都拿不到目标证据。
#[test]
fn codex_model_stale_status_cannot_produce_applied() {
    // 别名不登记 → 直参命令不生效(当前模型仍是 A);屏上只有变更前的
    // 那一块 `/status`。
    let mut session = codex_model_tui().with_status_block().stale_status();
    session.model_aliases.clear();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert_eq!(session.status.model.as_deref(), Some(CODEX_MODEL_A_ANCHOR));
}

/// transcript 正文**不是**证据:屏上出现别名与「已切换」的转写,但新鲜
/// `/status` 与 picker 当前行都不指向目标 → 不得 applied。
#[test]
fn codex_model_transcript_text_is_not_evidence() {
    let mut session = codex_model_tui()
        .transcript_line("• Model changed to kaya/live-b medium for this session only");
    // 直参没生效(当前模型仍是 A)→ 两条核验路径都指向 A。
    session.model_aliases.clear();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// `/status` 读不到时兜底走 picker:重开 `/model`,目标行带 `(current)`
/// 才算生效。
#[test]
fn codex_model_falls_back_to_picker_current_marker() {
    // 直参生效(模型切到 B),但 `/status` 块渲染不出来 → 只能靠 picker。
    let mut session = codex_model_tui().stale_status();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    // picker 被打开过(证明核验真的走了兜底路径),且最后被 Escape 关掉。
    assert!(session
        .writes
        .iter()
        .any(|key| matches!(key, RuntimeKey::Text(text) if text == "/model")));
    assert!(!session.picker_open());
}

/// picker 兜底按**真实帧**核验:实测 0.166.0 的行里带序号、描述与
/// `(current)`,完整行锚点出现两次 —— 仍必须能精确定位目标行并认出当前标记。
#[test]
fn codex_model_picker_verifies_against_the_real_captured_frame() {
    // `/status` 读不到(状态块不刷新)→ 只能靠 picker 兜底。
    let mut session = codex_model_tui()
        .stale_status()
        .with_picker_literal(CODEX_REAL_PICKER_FRAME);
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    // 真实帧里没有旧渲染 → 目标行是本次新产生的 → 新鲜性闸放行。
    assert!(session
        .writes
        .iter()
        .any(|key| matches!(key, RuntimeKey::Text(text) if text == "/model")));
}

/// **旧 picker 渲染的目标行带 `(current)` 也不得 applied**。
///
/// 场景:上一次打开 `/model` 时的渲染还留在屏上(旧行带 `(current)`),
/// 本次打开后屏上出现的是**同一行** —— 这一行不是本次新产生的,不得
/// 当生效证据。没有新鲜性闸时,实现会把旧行读成当前项 → 误报 applied。
#[test]
fn codex_model_picker_row_seen_before_is_not_fresh() {
    let mut session = codex_model_tui()
        .stale_status()
        .with_picker_literal(CODEX_REAL_PICKER_FRAME);
    // 基线里已经有**同一行**(上一次打开 picker 时的旧渲染)。
    session.push_transcript(
        "› 2. isolated mock (live-b) (current)  isolated mock (live-b) (via Kaya)",
    );
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(
        outcome.applied.is_empty(),
        "旧渲染不得当成生效证据:{outcome:?}"
    );
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// 屏上留着**旧 picker 渲染**时,核验必须只认**本次**的 picker(最后一次
/// 标题),不能认到旧渲染里的目标行。
#[test]
fn codex_model_picker_ignores_an_older_picker_render() {
    let mut session = codex_model_tui().stale_status();
    // 旧渲染:目标行带 `(current)`(上一次打开 picker 时的画面)。
    session.push_transcript("  Select Model and Effort");
    session.push_transcript(" ");
    session.push_transcript(
        "› 2. isolated mock (live-b) (current)  isolated mock (live-b) (via Kaya)",
    );
    session.push_transcript(" ");
    session.push_transcript("  enter select · esc back");
    // 本次打开的 picker 里目标行**没有**当前标记(当前模型不是目标)。
    session.current_label = None;
    session.model_aliases.clear();
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// picker 打开但目标行**没有**当前标记 → 不得 applied(不能只看行存在)。
#[test]
fn codex_model_picker_without_current_marker_fails() {
    let mut session = codex_model_tui().stale_status();
    // 直参生效,但 picker 的当前标记不渲染。
    session.no_current_marker = true;
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// **裸 model id 不是目标**:目录锚点是 `provider 名 (模型 id)`,`/status`
/// 只给出裸 model id 时不得算生效(跨 provider 歧义)。
#[test]
fn codex_model_bare_model_id_is_not_accepted() {
    let mut session = codex_model_tui();
    // 直参把当前模型切到**裸 model id**(不是目录锚点)。
    session
        .model_aliases
        .insert("kaya/live-b".into(), "live-b".into());
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
}

/// 四家都有适配器;未知 agent 没有。
#[test]
fn adapter_for_covers_the_four_agents() {
    for agent_id in ["claude-code", "kimi-code", "opencode", "codex"] {
        let adapter = adapter_for(agent_id).expect("四家都要有适配器");
        assert_eq!(adapter.agent_id(), agent_id);
    }
    assert!(adapter_for("some-other-agent").is_none());
}

// ============================================================================
// 真机帧回归(Claude Code v2.1.312,PTY 只读抓帧)
// ============================================================================

/// 实测帧(本机 Claude Code v2.1.312 的 `/effort` slider,PTY 只读抓帧,
/// 未发送模型回合):刻度行上方 `▲` 落在当前档位 **high** 的正上方 ——
///
/// ```text
///                                        ────────────────────▲─────────────────────
///                                        low     medium     high     xhigh      max
/// ```
///
/// 解析必须按**列位置**(`▲` 的字符列落在哪个档位名的区间里),不能按固定
/// 偏移 —— 档位名长度不同,固定偏移会认错档位。
const CLAUDE_EFFORT_SCREEN: &str = "\
 ▐▛███▛█   Claude Code v2.1.312
▝▜██████▀  DeepSeek-offical (deepseek-flash) · API Usage Billing
 ▝▝   ▝▝   ~/Downloads/github/kaya-agent

❯ /effort

────────────────────────────────────────────────────────────────────────────────────────
  Effort

                                       Faster                             Smarter
                                       ────────────────────▲─────────────────────
                                       low     medium     high     xhigh      max

  ←/→ to adjust · Enter to confirm · s for this session only · Esc to cancel
";

/// 实测帧解析:当前档位 = `high`,刻度顺序 = low → medium → high → xhigh → max。
#[test]
fn claude_effort_slider_parses_real_frame() {
    let region =
        super::discover_region(CLAUDE_EFFORT_SCREEN, &["Effort"], &["Esc to cancel"], false)
            .expect("实测帧里应有 picker 区域");
    let (current, order) =
        super::claude::slider_focus(CLAUDE_EFFORT_SCREEN, region).expect("应解析出档位");
    assert_eq!(current, "high");
    assert_eq!(order, vec!["low", "medium", "high", "xhigh", "max"]);
}

/// 实测帧(本机 Claude Code v2.1.312 的 `/model` picker,PTY 只读抓帧):
/// 焦点行首 `❯`,当前模型行带 `✔`,页脚写明
/// `Enter to set as default · s to use this session only` —— 所以提交键
/// 必须是 `s`。
const CLAUDE_MODEL_SCREEN: &str = "\
 ▐▛███▛█   Claude Code v2.1.312
▝▜██████▀  DeepSeek-offical (deepseek-flash) · API Usage Billing
 ▝▝   ▝▝   ~/Downloads/github/kaya-agent

❯ /model

────────────────────────────────────────────────────────────────────────────────────────
  Select model
  Switch between Claude models. Your pick becomes the default for new sessions. For other/previous model names,
  specify with --model.

    1.  Default (recommended)                Use the default model (currently kaya/deepseek-flash[1m])
  ❯ 2.  DeepSeek-offical (deepseek-flash) ✔  Custom model · configured by kaya
    3.  Kimi-code-0632 (k3-256k)             Custom model · configured by kaya
    4.  Kimi-code-0632 (kimi-for-coding)     Custom model · configured by kaya
    5.  Kimi-code-3379 (k3-256k)             Custom model · configured by kaya
    6.  Kimi-code-3379 (kimi-for-coding)     Custom model · configured by kaya
    7.  Kimi-code-3523 (kimi-for-coding)     Custom model · configured by kaya
    8.  MiniMax (MiniMax-M3.1-Flash)         Custom model · configured by kaya
    9.  OpenCode Go (deepseek-v4.1-flash)    Custom model · configured by kaya
    10. OpenCode Go (mimo-v2.6-flash)        Custom model · configured by kaya

  ● High effort (default) ←/→ to adjust

  Enter to set as default · s to use this session only · Esc to cancel
";

/// 实测帧(2026-11-10 桌面验收真实失败):Kimi Code 2.5.2 的 `/model`
/// picker,**窄终端(52 列)**里页脚被截断(`Tab toggle provider · ↑↓ navigate ·
/// Enter sele...` —— `Esc cancel` 不在屏上)。
///
/// 页脚缺失时区域下界退化成「屏尾」→ **状态栏**也被圈进区域;状态栏里
/// 重复同一个模型显示名 → 目标行命中两行 → `locate_row` 的全局唯一性闸
/// 拒绝 → 字段级 `agent_runtime_verify_failed`(模型永远提交不出去)。
///
/// 帧 = 桌面同款 vt100 投影(24×52),来自真实 Kimi 2.5.2 在隔离环境里的
/// `/model` picker(切换成功后的重开帧)。
const KIMI_MODEL_PICKER_NARROW: &str = "\
 │  Version:   2.5.2                              │
 │                                                │
 ╰────────────────────────────────────────────────╯

  No session yet — one will be created on your
 first message.
  Switched to isolated mock (live-b) with thinking
 high for this session only.

──────────────────────────────────────────────────
 Select a model  (type to search)
 Tab toggle provider · ↑↓ navigate · Enter sele...

  All   kaya-switch

    isolated mock (live-a)  kaya-switch
  ❯ isolated mock (live-b)  kaya-switch ← current

 Thinking  (←→ to switch)
    Off      Low      Medium    [ High ]    Xhi...

──────────────────────────────────────────────────
isolated mock (live-b) thinking: high  …/run/work
                              context: 0% (0/256k)
";

/// 页脚被截断时,picker 区域的下界必须是**弹层底部的分隔线**,不是屏尾 ——
/// 否则状态栏(重复同一个模型显示名)被圈进区域,目标行不再唯一。
#[test]
fn kimi_model_picker_region_stops_at_the_separator_when_footer_is_truncated() {
    let region = super::discover_region(
        KIMI_MODEL_PICKER_NARROW,
        &["Select a model"],
        &["Esc cancel"],
        true,
    )
    .expect("实测帧里应有 picker 区域");
    assert!(
        !region
            .lines(KIMI_MODEL_PICKER_NARROW)
            .any(|(_, line)| line.contains("context:") || line.contains("thinking: high")),
        "区域不得把状态栏圈进来: {region:?}"
    );
    let labels = vec!["isolated mock (live-b)".to_string()];
    let row =
        locate_row(KIMI_MODEL_PICKER_NARROW, &labels, &[], region).expect("目标模型行必须唯一命中");
    let target = KIMI_MODEL_PICKER_NARROW
        .lines()
        .nth(row.index)
        .unwrap_or_default();
    assert!(target.contains("← current"), "{target}");
}

/// 「页脚缺失 → 分隔线下界」是 **Kimi 显式 opt-in**:没 opt-in 时必须保持
/// 旧口径(下界退化成屏尾)—— 共享开启会把没有对应真机帧的 Codex /
/// OpenCode 的目标行截掉(独立审查 I4)。
#[test]
fn narrow_picker_frame_without_opt_in_keeps_the_old_lower_bound() {
    let region = super::discover_region(
        KIMI_MODEL_PICKER_NARROW,
        &["Select a model"],
        &["Esc cancel"],
        false,
    )
    .expect("区域仍应可发现");
    assert!(
        region
            .lines(KIMI_MODEL_PICKER_NARROW)
            .any(|(_, line)| line.contains("context:")),
        "未 opt-in 时不得改用分隔线下界(状态栏仍在区域内): {region:?}"
    );
}

/// 实测帧定位:别名 `kaya/deepseek-flash` 命中 `DeepSeek-offical
/// (deepseek-flash)` 那一行 —— 不是「Default (recommended)」那行。
#[test]
fn claude_model_picker_locates_alias_row_in_real_frame() {
    let labels = alias_candidates("kaya/deepseek-flash", None);
    let region = super::discover_region(
        CLAUDE_MODEL_SCREEN,
        &["Select model"],
        &["Esc to cancel"],
        false,
    )
    .expect("实测帧里应有 picker 区域");
    let row =
        locate_row(CLAUDE_MODEL_SCREEN, &labels, &["default"], region).expect("应定位到别名行");
    let line = CLAUDE_MODEL_SCREEN.lines().nth(row.index).unwrap();
    assert!(line.contains("DeepSeek-offical"), "{line}");
}

/// 「Default (recommended)」那行的说明里也带网关别名 —— 不排除时默认行
/// 与模型行都会命中,必须按全局歧义拒绝,不能按候选顺序猜默认行。
#[test]
fn claude_default_row_and_alias_row_are_ambiguous_without_exclusion() {
    let labels = alias_candidates("kaya/deepseek-flash", None);
    let region = super::discover_region(
        CLAUDE_MODEL_SCREEN,
        &["Select model"],
        &["Esc to cancel"],
        false,
    )
    .expect("实测帧里应有 picker 区域");
    assert_eq!(
        locate_row(CLAUDE_MODEL_SCREEN, &labels, &[], region)
            .unwrap_err()
            .code,
        "agent_runtime_unsupported"
    );
}

/// 候选之间也必须全局唯一:不同候选各命中不同行、首候选多行而次候选
/// 一行都不能按顺序猜测;多个候选命中同一行则仍是合法精确定位。
#[test]
fn locate_row_requires_global_uniqueness_across_candidates() {
    let region = super::PickerRegion { start: 0, end: 3 };
    let labels = |values: &[&str]| {
        values
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
    };
    assert!(locate_row(
        "first\nsecond\n",
        &labels(&["first", "second"]),
        &[],
        region
    )
    .is_err());
    assert!(locate_row(
        "first\nfirst again\nsecond\n",
        &labels(&["first", "second"]),
        &[],
        region,
    )
    .is_err());

    let row = locate_row(
        "full alias\n",
        &labels(&["alias", "full alias"]),
        &[],
        region,
    )
    .expect("同一行被多个候选命中仍是唯一目标");
    assert_eq!(row.index, 0);
    assert_eq!(row.label, "alias");
}

/// 实测帧里的焦点标记必须被认出来(而且是 picker 里的那一行,不是输入框
/// 那行 —— Claude 的 composer 提示符也是 `❯`)。
#[test]
fn claude_model_picker_focus_marker_is_detected_in_real_frame() {
    let region = super::discover_region(
        CLAUDE_MODEL_SCREEN,
        &["Select model"],
        &["Esc to cancel"],
        false,
    )
    .expect("实测帧里应有 picker 区域");
    let focused = focused_row(CLAUDE_MODEL_SCREEN, &["❯"], region).expect("应认出焦点行");
    let line = CLAUDE_MODEL_SCREEN.lines().nth(focused).unwrap();
    assert!(line.contains("DeepSeek-offical"), "{line}");
}

/// CRITICAL 1:**焦点无法用纯文本表达的 picker**(OpenCode 的对话框把焦点
/// 画成背景色)→ 连 picker 都不许开,更不许提交。
///
/// 旧行为:焦点标记缺失时走「过滤 + 有一行消失就算收窄」的兜底 → 会把
/// **别的**行提交上去。
#[test]
fn picker_without_focus_marker_does_not_commit() {
    let mut session = opencode_tui();
    session.commands.clear();
    session = session.command(
        "/models",
        FakePicker::list(
            "Select model",
            "esc",
            &["Big Pickle", "Kimi-code-0632 (kimi-for-coding)"],
            0,
            RuntimeConfigField::Model,
        )
        .with_hint("(type to search)"),
    );
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert_eq!(session.commit_attempts, 0, "没有焦点证据时不得提交");
    assert!(session.writes.is_empty(), "不支持时不得发任何键");
}

// ============================================================================
// fix round 2:过滤路径 / 清理证明 / 提交后核验失败
// ============================================================================

/// finding 1:**正向过滤路径** —— 目标在折叠区里,过滤后恰好剩一行且焦点
/// 在它身上 → 必须真的提交并生效。
#[test]
fn filter_reaching_single_focused_row_commits() {
    let mut session = kimi_tui();
    session.commands.clear();
    // 目标行在折叠区(「▼ 1 more」)—— 可见区里没有。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["K3"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_hidden(&["Kimi-code-0632 (kimi-for-coding)"])
        .with_current_marker("← current"),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert_eq!(session.commit_attempts, 1, "过滤到唯一结果后必须提交");
    assert_eq!(
        session.status.model.as_deref(),
        Some("Kimi-code-0632 (kimi-for-coding)")
    );
}

#[test]
fn kimi_model_accepts_current_marker_truncated_by_the_screen_edge() {
    let mut session = kimi_tui();
    session.commands.clear();
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["K3"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_hidden(&["Kimi-code-0632 (kimi-for-coding)"])
        .with_current_marker("← cur..."),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "{outcome:?}"
    );
    assert_eq!(session.command_open_counts.get("/model"), Some(&2));
}

// ============================================================================
// 20 模型 / 首屏外:四家共用的验收结构锁
// ============================================================================

// ============================================================================
// open_picker 收尾的零正文结构诊断(2026-11-17 run 287d49a15ced)
// ============================================================================

/// 只回答四个布尔:命令正文是否还在屏上 / 标题 evidence / footer / picker
/// 锚点。**绝不输出行内容** —— 判定只做包含匹配,输出只有预定义 token。
#[test]
fn picker_tail_tokens_distinguish_composer_title_footer_and_anchors() {
    let evidence = ["Select a model"];
    let footer = ["Esc cancel"];
    // 正文还在 composer(命令被吞):区域没出现、footer 命中、锚点在。
    let composer = "  composer keeps /model
  Esc cancel\n";
    assert_eq!(
        picker_tail_tokens(composer, Some("/model"), &evidence, &footer, true),
        vec![
            "picker_tail_body_present",
            "picker_tail_title_missing",
            "picker_tail_footer_present",
            "picker_tail_anchors_present",
        ]
    );
    // 正文已被消费、标题与 footer 都出现、锚点已消失。
    let picker = "  Select a model
  ↑↓ navigate · Esc cancel\n";
    assert_eq!(
        picker_tail_tokens(picker, Some("/model"), &evidence, &footer, false),
        vec![
            "picker_tail_body_consumed",
            "picker_tail_title_present",
            "picker_tail_footer_present",
            "picker_tail_anchors_absent",
        ]
    );
    // 没有 Text 键(不是命令正文形态)→ 正文未知,不臆造 present/consumed。
    assert_eq!(
        picker_tail_tokens("  Select a model\n", None, &evidence, &footer, false)[0],
        "picker_tail_body_unknown"
    );
    // Kimi 窄终端:标题在、footer 被截掉 —— 两个 token 必须分开。
    assert_eq!(
        picker_tail_tokens(
            "  Select a model\n",
            Some("/model"),
            &evidence,
            &footer,
            true
        ),
        vec![
            "picker_tail_body_consumed",
            "picker_tail_title_present",
            "picker_tail_footer_missing",
            "picker_tail_anchors_present",
        ]
    );
}

/// 共享 open_picker 的失败收尾必须真的打出这组 token(顺序:body → title →
/// footer → anchors → region_not_found),且不改变既有失败码/行为。
#[test]
fn open_picker_failure_emits_zero_content_tail_tokens() {
    let mut session = kimi_tui();
    session.commands.clear();
    // 标题与 evidence 对不上 → 区域发现失败 → 走 open_picker 收尾。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "some other dialog",
            KIMI_MODEL_FOOTER,
            &["Kimi-code-0632 (kimi-for-coding)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        ),
    );
    crate::verify_trace::clear_driver_gate_calls();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    let gates = crate::verify_trace::driver_gate_calls();
    let tail: Vec<&str> = gates
        .iter()
        .copied()
        .filter(|gate| gate.starts_with("picker_tail_"))
        .collect();
    assert_eq!(tail.len(), 4, "四个结构 token 各一条: {gates:?}");
    assert!(tail[0].starts_with("picker_tail_body_"), "{tail:?}");
    assert!(tail[1].starts_with("picker_tail_title_"), "{tail:?}");
    assert!(tail[2].starts_with("picker_tail_footer_"), "{tail:?}");
    assert!(tail[3].starts_with("picker_tail_anchors_"), "{tail:?}");
    assert_eq!(tail[1], "picker_tail_title_missing", "标题对不上必须报缺失");
    assert_eq!(
        tail[2], "picker_tail_footer_present",
        "footer 在屏上必须报出现"
    );
    assert!(
        gates.contains(&"driver_picker_region_not_found"),
        "既有失败码不变: {gates:?}"
    );
}

/// 20 个模型、目标在**首屏外**时,Kimi 的 `/model` 仍必须走过滤兜底并在
/// 提交后**重开 picker 核验**(两次打开)。
///
/// 旧 fixture 是 1 可见 + 1 折叠(`▼ 1 more`):它只证明「目标不在可见区」,
/// 锁不住用户要求的那条真实验收条件(20 个模型时目标被挤到首屏外)。
/// 这条用例把结构写死:可见 1 行 + `▼ 19 more`,首屏帧里**没有**目标行。
#[test]
fn kimi_twenty_model_picker_keeps_the_target_beyond_the_first_screen() {
    let mut session = kimi_tui();
    session.commands.clear();
    let fillers: Vec<String> = (1..=18)
        .map(|index| format!("filler-{index:02} (filler-model)"))
        .collect();
    let mut hidden_rows: Vec<&str> = fillers.iter().map(String::as_str).collect();
    hidden_rows.push("Kimi-code-0632 (kimi-for-coding)");
    let picker = FakePicker::session_only(
        "Select a model",
        KIMI_MODEL_FOOTER,
        &["K3"],
        0,
        RuntimeConfigField::Model,
        RuntimeKey::Alt('s'),
    )
    .with_hint_above()
    .with_hidden(&hidden_rows)
    .with_current_marker("← cur...");
    // —— 首屏帧结构:20 行里只有 1 行可见,另有 `▼ 19 more`;目标不在屏上。
    assert_eq!(picker.rows.len() + picker.hidden.len(), 20);
    let first_frame = session.render_list(&picker, false);
    assert!(first_frame.contains("▼ 19 more"), "{first_frame}");
    assert!(
        !first_frame.contains("kimi-for-coding"),
        "目标不得出现在首屏:{first_frame}"
    );
    session = session.command("/model", picker);

    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "{outcome:?}"
    );
    // 目标在首屏外 → 必须靠**过滤兜底**把它捞出来(不是首屏直接命中)。
    // 断言**逐字**等于适配器选的过滤词(完整锚点候选的第一项),不是子串 ——
    // 子串断言会让「过滤词被截断成更短前缀」也通过。
    assert!(
        session
            .writes
            .iter()
            .any(|key| *key == RuntimeKey::Text("kimi-for-coding".to_string())),
        "目标在首屏外时必须用完整过滤词走兜底:{:?}",
        session.writes
    );
    // 提交一次,核验重开 picker(第二次打开)。
    assert_eq!(session.commit_attempts, 1, "{:?}", session.writes);
    assert_eq!(session.command_open_counts.get("/model"), Some(&2));
    assert_eq!(
        session.status.model.as_deref(),
        Some("Kimi-code-0632 (kimi-for-coding)")
    );
}

/// 回归(run b7d8dd2ba305,2026-11-17):Kimi 模型 picker 首屏只画了
/// 标题/页脚(内容行后到),20 模型且目标在折叠区。共享
/// `focus_picker_row` 不得把「内容还没画出来」当成数据层 unsupported:
/// 必须先等内容行就绪,再走过滤兜底把目标捞出来。
#[test]
fn kimi_model_offscreen_target_waits_for_picker_content_before_filter() {
    let mut session = kimi_tui().with_picker_delay_frames(1);
    session.commands.clear();
    let fillers: Vec<String> = (1..=18)
        .map(|index| format!("filler-{index:02} (filler-model)"))
        .collect();
    let mut hidden_rows: Vec<&str> = fillers.iter().map(String::as_str).collect();
    hidden_rows.push("Kimi-code-0632 (kimi-for-coding)");
    let picker = FakePicker::session_only(
        "Select a model",
        KIMI_MODEL_FOOTER,
        &["K3"],
        0,
        RuntimeConfigField::Model,
        RuntimeKey::Alt('s'),
    )
    .with_hint_above()
    .with_hidden(&hidden_rows)
    .with_current_marker("← cur...");
    session = session.command("/model", picker);

    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "{outcome:?}"
    );
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert!(
        session
            .writes
            .iter()
            .any(|key| *key == RuntimeKey::Text("kimi-for-coding".to_string())),
        "首屏内容后到时,必须先等内容行再走过滤兜底: {:?}",
        session.writes
    );
}

// ============================================================================
// 2026-10-30 最终评审 IMPORTANT 1:稳定画面不得被当成「单步超时」
// ============================================================================
//
// 真实会话的 `read_screen_within` **只在画面变化时**返回 Some —— 画面稳定
// 不变时它会等满单步时限(2s)然后返回 None(= 单步超时 = 固定失败码)。
// 于是「拿到一帧之后再观察一次」在真实系统上必然超时:
//   - `filter_to_target`:过滤兜底前重新观察一次 → 稳定画面 → 超时;
//   - `close_picker`:丢掉 Escape 返回的那一帧、再观察一次 → 稳定画面 →
//     超时 → 判成「没关干净」→ 后续字段全被无辜拦下。
//
// 假会话现在**忠实**这一点(画面不变 → None),这两条用例锁住修复。

/// 过滤兜底必须用**已经拿到的那一帧 picker 画面**,不得重新观察
/// (重新观察在真实系统上必然等满 2s 然后报单步超时)。
#[test]
fn stable_picker_frame_is_used_for_filter_fallback() {
    let mut session = kimi_tui();
    session.commands.clear();
    // 目标行在折叠区(可见区里没有)→ 必须走过滤兜底。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["K3"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_hidden(&["Kimi-code-0632 (kimi-for-coding)"])
        .with_current_marker("← current"),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "过滤兜底必须能在稳定画面上完成:{outcome:?}"
    );
    assert_eq!(session.commit_attempts, 1);
}

/// 清理必须用 **Escape 那一帧**判定 picker 是否关掉;不得再观察一次
/// (Escape 之后画面已稳定 → 观察必然超时 → 误判成「没关干净」)。
#[test]
fn close_picker_uses_the_escape_frame() {
    // 用默认的 Kimi fixture(它有 `/model` 与 `/effort` 两张 picker):
    // 目标模型不在 `/model` 的列表里 → 字段 unsupported(必须走清理)。
    let mut session = kimi_tui();
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/not-offered"), Some("max"), None),
    );
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(
        !outcome
            .failed
            .iter()
            .any(|failure| failure.code == "agent_runtime_cleanup_failed"),
        "Escape 之后画面已稳定,清理必须用那一帧判定:{outcome:?}"
    );
    assert!(
        outcome.applied.contains(&RuntimeConfigField::Thinking),
        "清理成功后,后面的字段照常执行:{outcome:?}"
    );
}

/// finding 2:**清理证明不能靠「标题不见了」** —— 一个标题从来没被认出来的
/// 弹层还开着时,必须判成清理失败并停手(不许往还开着的弹层里继续打字)。
#[test]
fn unrecognized_open_dialog_fails_cleanup_and_stops_fields() {
    let mut session = kimi_tui().cleanup_ignored();
    session.commands.clear();
    // 标题对不上 → 区域发现失败 → 字段 unsupported;而且弹层**真的还开着**
    // (Escape 也关不掉)→ 清理必须有独立证据才认「关掉了」。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "some other dialog",
            KIMI_MODEL_FOOTER,
            &["Kimi-code-0632 (kimi-for-coding)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        ),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), Some("max"), Some("never ask")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed.len(), 3);
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    // 后面的字段没有执行,而且是因为「弹层没关掉」停的手。
    assert_eq!(outcome.failed[1].field, RuntimeConfigField::Thinking);
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
    assert_eq!(outcome.failed[2].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[2].code, "agent_runtime_cleanup_failed");
}

/// finding 3:**提交被忽略**(picker 留在屏上)且提交后核验失败 → 必须触发
/// 清理,并且不许让后面的字段往还开着的 picker 里打字。
#[test]
fn post_commit_verification_failure_triggers_cleanup_and_stops() {
    let mut session = kimi_tui().ignore_commit().cleanup_ignored();
    session.commands.clear();
    // 提交被忽略 → picker 还在屏上;状态栏也没变 → 核验失败。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["Kimi-code-0632 (kimi-for-coding)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_apply(FakeApply::None)
        .with_current_marker("← current"),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), Some("max"), Some("never ask")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    // 清理失败(picker 还开着)→ 后面的字段不得执行。
    assert_eq!(outcome.failed[1].field, RuntimeConfigField::Thinking);
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
    assert_eq!(outcome.failed[2].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[2].code, "agent_runtime_cleanup_failed");
    // 清理确实尝试过(Escape 发过一次)。
    assert!(session.writes.contains(&RuntimeKey::Escape));
    // 思考档位的命令**没有**被发出去(不许往还开着的 picker 里打字)。
    assert!(
        !session
            .writes
            .iter()
            .any(|key| matches!(key, RuntimeKey::Text(text) if text == "/effort")),
        "后续字段不得往还开着的 picker 里打字"
    );
}

// ============================================================================
// fix round 3:清理判据 / 独立证据 / 重开登记 / 提交闭合 / 泛化标题
// ============================================================================

/// finding 1:**真正还开着的弹层** → 清理失败 + 后续字段停手。
///
/// 判据必须看**独立证据**(页脚 / 焦点标记),不是「标题不见了」。
#[test]
fn still_open_dialog_fails_cleanup_and_stops_fields() {
    let mut session = kimi_tui().cleanup_ignored().ignore_commit();
    session.commands.clear();
    // 标题是认得出来的,但提交被忽略 → 弹层**真的还开着**(Escape 也关不掉)
    // → 页脚还在屏上 → 清理必须判失败。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["Kimi-code-0632 (kimi-for-coding)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_apply(FakeApply::None)
        .with_current_marker("← current"),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), Some("max"), Some("never ask")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
    assert_eq!(outcome.failed[2].code, "agent_runtime_cleanup_failed");
}

/// finding 1:**根本没有 picker**(能力级 unsupported,picker 都没开)→
/// 不得把后续字段变成误导性的 cleanup_failed,后面的字段照常执行。
#[test]
fn no_picker_present_lets_later_fields_proceed() {
    let mut session = opencode_tui().declare_thinking_variants();
    let outcome = apply_to(
        "opencode",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), Some("low"), Some("plan")),
    );
    // 模型字段:焦点无法用纯文本表达 → unsupported(picker 都没开)。
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    // 思考 / Permission 不依赖 picker → 照常执行。
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Thinking, RuntimeConfigField::Permission]
    );
    assert!(!outcome
        .failed
        .iter()
        .any(|failure| failure.code == "agent_runtime_cleanup_failed"));
}

/// finding 2:Codex 不能只靠标题 —— 弹层还开着时,焦点标记(独立证据)
/// 必须让清理判失败。
#[test]
fn codex_open_dialog_is_detected_by_focus_marker() {
    let mut session = codex_tui().stale_status().cleanup_ignored().ignore_commit();
    session.commands.clear();
    // 思考档位走**同一个** `/model` 弹层(模型字段已按 IMPORTANT 7 关掉)。
    // 标题用实测文案;页脚留空 —— 这一版只能靠焦点标记当独立证据。
    session = session.command(
        "/model",
        FakePicker::list_with_row_fields(
            "Select Model and Effort",
            "",
            &[
                ("kaya/gpt", RuntimeConfigField::Model),
                ("low", RuntimeConfigField::Thinking),
                ("high", RuntimeConfigField::Thinking),
            ],
            0,
            RuntimeConfigField::Model,
        )
        .with_apply(FakeApply::None),
    );
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, Some("high"), Some("auto")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    // 弹层还开着(焦点标记还在)→ 清理失败 → 后续字段停手。
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
}

/// finding 3:Claude 的 effort **重开**路径必须登记 picker —— 重开后的
/// 核验失败时,由收尾清理把那个 slider 关掉(不许留一个没人管的 slider)。
#[test]
fn claude_effort_reopen_is_registered_and_cleaned_up() {
    let mut session = claude_tui().stale_reopen();
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    // 重开的 slider 被收尾清理关掉了(Escape 发过),没有留下没人管的 slider。
    assert!(session.writes.contains(&RuntimeKey::Escape));
    assert!(!session.picker_open(), "重开的 slider 必须被登记并关掉");
}

/// finding 4:Claude 的 effort **提交被忽略**时,光标位置不算生效证据 →
/// 不得 applied,并且要触发清理。
#[test]
fn claude_effort_ignored_commit_is_not_applied() {
    let mut session = claude_tui().ignore_commit();
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert!(outcome.applied.is_empty(), "提交被忽略时不得算生效");
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    // 收尾清理:Escape 发过(slider 被关掉)。
    assert!(session.writes.contains(&RuntimeKey::Escape));
}

/// finding 5:空闲画面里带 `High effort` 这种泛化文本时,**不得**触发
/// 误判的清理(否则会往 composer 里多发一个 Escape)。
#[test]
fn claude_effort_idle_text_does_not_trigger_spurious_cleanup() {
    let mut session = claude_tui();
    // 思考档位后面还跟一个 Permission 字段:如果提交闭合用「标题」判
    // (`Effort` 在空闲状态行的 `High effort` 里也会命中),就会误判成
    // 「slider 还开着」→ 收尾清理判失败 → 后面的字段被无辜拦下。
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(None, Some("xhigh"), Some("plan")),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Thinking, RuntimeConfigField::Permission]
    );
    assert!(
        !outcome
            .failed
            .iter()
            .any(|failure| failure.code == "agent_runtime_cleanup_failed"),
        "空闲画面里的 `High effort` 不该触发误判清理:{outcome:?}"
    );
    // 只有「重开核验后关掉 slider」那一次 Escape;没有多出来的清理 Escape。
    let escapes = session
        .writes
        .iter()
        .filter(|key| **key == RuntimeKey::Escape)
        .count();
    assert_eq!(escapes, 1, "不应有多余的清理 Escape:{escapes}");
}

/// finding 2:Codex 不能只靠标题 —— 弹层还开着、**标题不在屏上**时,
/// 焦点标记(独立证据)必须让清理判失败。
#[test]
fn codex_open_dialog_without_title_is_detected_by_focus_marker() {
    let mut session = codex_tui().stale_status().cleanup_ignored().ignore_commit();
    session.commands.clear();
    session = session.command(
        "/model",
        FakePicker::list_with_row_fields(
            "Select Model and Effort",
            "",
            &[
                ("kaya/gpt", RuntimeConfigField::Model),
                ("low", RuntimeConfigField::Thinking),
                ("high", RuntimeConfigField::Thinking),
            ],
            0,
            RuntimeConfigField::Model,
        )
        .without_title()
        .with_apply(FakeApply::None),
    );
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, Some("high"), Some("auto")),
    );
    assert!(outcome.applied.is_empty());
    // 标题不在屏上 → 区域发现失败 → 读不到证据(字段失败)。
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    // 焦点标记还在屏上 → 弹层还开着 → 清理失败 → 后续字段停手。
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
}

// ============================================================================
// fix round 4:正向锚点 / 闭合证明 / 行首焦点标记 / 重开失败可表达
// ============================================================================

/// finding 1:Codex 的闭合证明不能只靠那个**未验证**的 `❯`/`▸` 字形。
///
/// 弹层用另一种焦点标记时,「声明的标记不在屏上」= 什么都没证明 → 弹层
/// 还开着却被判成关了 → 下一个字段的 Enter 会把**别的行**提交上去。
///
/// 正向锚点 = Codex 弹层的**原生标题**(`Select Model`):标题在 = 弹层在。
#[test]
fn codex_open_dialog_with_unknown_marker_stops_later_fields() {
    let mut session = codex_tui().stale_status().cleanup_ignored();
    session.commands.clear();
    // 焦点标记换成 codex 没声明的 `>` —— 声明的 `❯`/`▸` 都不在屏上。
    session = session.command(
        "/model",
        FakePicker::list_with_row_fields(
            "Select Model and Effort",
            CODEX_MODEL_FOOTER,
            &[
                ("kaya/gpt", RuntimeConfigField::Model),
                ("low", RuntimeConfigField::Thinking),
                ("high", RuntimeConfigField::Thinking),
            ],
            0,
            RuntimeConfigField::Model,
        )
        .with_focus_marker(">"),
    );
    let outcome = apply_to(
        "codex",
        &mut session,
        &patch_of(None, Some("high"), Some("auto")),
    );
    assert!(outcome.applied.is_empty());
    // 字段失败(读不到当前档位证据)→ 弹层**还开着**。
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    // 闭合证明必须靠**页脚 / 标题锚点**判定失败 → 后续字段停手。
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
    // 绝不许往还开着的弹层里提交(那会把错的行提交上去)。
    assert_eq!(session.commit_attempts, 0, "不得往还开着的弹层里提交");
}

/// finding 2:闭合证明不能是**纯否定**的 —— 声明的文案与真实版本对不上
/// 时,「证据不在屏上」什么都没证明(空证)。
///
/// 场景:弹层**被认出来过**(标题在屏上),但提交之后页脚文案漂移了
/// (声明的 `Esc to cancel` 不在了)→ 闭合证明必须失败(cleanup_failed)
/// 并停手,不许让后面的字段往还开着的弹层里打字。
#[test]
fn wording_drift_after_recognized_picker_fails_cleanup_and_stops_fields() {
    let mut session = claude_tui()
        .ignore_commit()
        .cleanup_ignored()
        .footer_drift("Esc to close");
    session.commands.clear();
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &["DeepSeek-offical (deepseek-flash)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        )
        .numbered()
        .with_apply(FakeApply::None),
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/deepseek-flash"), Some("xhigh"), Some("plan")),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    // 弹层还开着(标题锚点还在)→ 清理失败 → 后面的字段**没有执行**。
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
    assert_eq!(outcome.failed[2].code, "agent_runtime_cleanup_failed");
    assert!(
        !session
            .writes
            .iter()
            .any(|key| matches!(key, RuntimeKey::Text(text) if text == "/effort")),
        "后续字段不得往还开着的弹层里打字"
    );
}

/// finding 3:焦点标记必须按**行首**认 —— 正文 / 代码 / 回放里出现的
/// `❯` 不是焦点标记。整屏子串匹配会让「picker 还开着」误判。
#[test]
fn prose_focus_marker_is_not_a_focus_marker() {
    // 正文里的 `❯` —— 行首匹配不算它。
    assert!(!super::screen_has_focus_marker(
        "  hint: press ❯ to continue",
        &["❯"]
    ));
    assert!(!super::screen_has_focus_marker(
        "  const marker = \"❯\";",
        &["❯"]
    ));
    // 行首的 `❯` 才是焦点标记。
    assert!(super::screen_has_focus_marker(
        "  ❯ DeepSeek-offical (deepseek-flash)",
        &["❯"]
    ));
}

/// finding 3(端到端):空闲画面里的正文含 `❯` 时,不得被当成「弹层还开着」
/// → 清理必须成功,后面的字段照常执行。
#[test]
fn prose_focus_marker_does_not_block_later_fields() {
    let mut session = kimi_tui().sticky_text("hint: press ❯ to continue");
    // 模型字段:目标不在 picker 里 → unsupported(触发清理)。
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/not-offered"), Some("max"), Some("never ask")),
    );
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    // 清理必须成功(正文里的 `❯` 不是焦点标记)→ 后面的字段照常执行。
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Thinking, RuntimeConfigField::Permission]
    );
    assert!(
        !outcome
            .failed
            .iter()
            .any(|failure| failure.code == "agent_runtime_cleanup_failed"),
        "正文里的 `❯` 不该被判成残留弹层:{outcome:?}"
    );
}

/// finding 4:Claude 的 effort **重开**拿不到 slider 区域(重开失败)时,
/// 重开的 picker 必须**先登记**再失败 —— 由字段收尾的清理把它关掉,
/// 不许留一个没人管的 slider 给后面的字段。
#[test]
fn claude_effort_reopen_without_region_is_registered_and_cleaned_up() {
    let mut session = claude_tui().reopen_without_region();
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(None, Some("xhigh"), None),
    );
    assert!(outcome.applied.is_empty());
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    // 重开的 picker 被登记 → 收尾清理发过 Escape 并把它关掉。
    assert!(session.writes.contains(&RuntimeKey::Escape));
    assert!(!session.picker_open(), "重开的 picker 必须被登记并关掉");
}

// ============================================================================
// Task 5 fix round 1:期望实例代号闸(2026-10-30)
// ============================================================================

/// 期望代号与当前实例不符 → 旧意图作废,**零写入**。
///
/// 场景:Kimi A 退出、Kimi B 在同一个 pane 顶上 —— agent_id 不变,但实例
/// 已经换了。前端保存时记下的是 **A** 的代号;执行时当前代号是 **B** 的
/// → 必须在**任何按键之前**拒绝,否则 A 的意图会落到 B 头上。
///
/// 现有的「同 agent 换实例」检测(`Driver::check_identity`)只比对**执行
/// 期间**的代号变化 —— 执行开始后换成谁都会被认出来,但「开始之前就
/// 换过」这一段没人管。这道闸补的就是那一段。
#[test]
fn expected_generation_mismatch_writes_nothing() {
    let mut session = FakeSession::new("kimi-code", FakeState::Idle);
    let current = session.instance_generation();
    let other = format!("{}:1", current.split(':').next().unwrap_or("0"));
    let err =
        execute_runtime_patch_guarded(&mut session, "kimi-code", Some(&other), &valid_patch())
            .unwrap_err();
    assert_eq!(err, "agent_runtime_instance_changed");
    assert!(
        session.writes.is_empty(),
        "代号不符时不得发任何按键:{:?}",
        session.writes
    );
}

/// 代号一致 → 闸放行(不误伤正常执行)。
#[test]
fn matching_generation_passes_the_gate() {
    assert!(check_expected_generation(Some("7:0"), "7:0").is_ok());
}

/// 老调用方不带代号 → 闸放行(兼容既有 API:没带代号就没有这道闸)。
#[test]
fn absent_expected_generation_passes_the_gate() {
    assert!(check_expected_generation(None, "7:0").is_ok());
}

/// CRITICAL 1(2026-10-30 最终评审):代号是**不透明字符串** ——
/// 数值形态在真实系统上会溢出 u64 / 超出 JS 安全整数范围,经 IPC 往返
/// 被四舍五入 → 假「实例已换」。这条锁住「代号逐字可比」。
#[test]
fn generation_gate_compares_opaque_strings_verbatim() {
    // 超过 2^53 的启动时间(macOS 形态):数字形态经 IPC 会被舍入,
    // 字符串形态逐字可比。
    let macos = format!("4242:{}", (1_787_000_000u64 << 20) | 123_456);
    let windows = "4242:1787000000".to_string();
    assert!(check_expected_generation(Some(macos.as_str()), macos.as_str()).is_ok());
    assert!(check_expected_generation(Some(macos.as_str()), windows.as_str()).is_err());
    // 同一台机器上「同 pid 不同启动时间」→ 不同代号。
    assert!(check_expected_generation(Some("4242:1"), "4242:2").is_err());
}

// ============================================================================
// 2026-10-30 最终评审 IMPORTANT 2:模型定位必须用目录里的 (provider, model)
// ============================================================================
//
// 别名 ≠ 模型 id:
// - slug 可能带 provider / 冲突后缀(`deepseek-v4` → `deepseek-v4-2`);
// - slug 的派生还会把模型 id 里的字符规范化掉
//   (`claude-opus-4-1@20250805` → `claude-opus-4-1-20250805`);
// - 同一个模型 id 可能**跨 provider 重名**。
//
// picker 的行用「provider 名 (模型 id)」标识,所以定位那一行必须带
// provider 与 model 两维。

/// 目录目标 → picker 行的候选标签:**只有完整行锚点**。
///
/// 生产路径(`target = Some`)只允许目录事实给出的**完整行锚点**:
/// 自定义显示名(若有)+ 「provider 名 (模型 id)」。**裸 model id / slug /
/// 完整别名一律不是候选** —— 它们不携带 provider 维度,会唯一命中**另一个
/// provider** 的同名模型行(生产上 = 切错模型)。
#[test]
fn alias_candidates_with_catalog_target_use_only_full_row_anchors() {
    let target = ModelTarget {
        provider_id: "p_aaaa0001".into(),
        model_id: "claude-opus-4-1@20250805".into(),
        provider_name: "Anthropic".into(),
        display: "Anthropic (claude-opus-4-1@20250805)".into(),
        display_name: None,
    };
    let labels = alias_candidates("kaya/claude-opus-4-1-20250805", Some(&target));
    assert_eq!(
        labels,
        vec!["Anthropic (claude-opus-4-1@20250805)".to_string()],
        "有目录目标时只允许完整行锚点"
    );
    // 裸 model id / slug / 完整别名**不再**是候选:它们不携带 provider
    // 维度,会命中别的 provider 的同名行。
    assert!(!labels.iter().any(|l| l == "claude-opus-4-1@20250805"));
    assert!(!labels.iter().any(|l| l == "claude-opus-4-1-20250805"));
    assert!(!labels.iter().any(|l| l == "kaya/claude-opus-4-1-20250805"));
}

/// **没有**目录目标(显式 legacy / test / live 会话)→ 保留旧口径的候选:
/// 别名尾段(slug)+ 完整别名。
#[test]
fn alias_candidates_without_catalog_target_keep_the_legacy_slug_candidates() {
    let labels = alias_candidates("kaya/deepseek-flash", None);
    assert_eq!(
        labels,
        vec![
            "deepseek-flash".to_string(),
            "kaya/deepseek-flash".to_string()
        ],
        "legacy 会话保留旧口径的候选"
    );
}

/// 自定义显示名会**整条替换**行上的文字 —— 它是那一行唯一的锚点。
#[test]
fn alias_candidates_put_custom_display_name_first() {
    let target = ModelTarget {
        provider_id: "p_aaaa0001".into(),
        model_id: "kimi-for-coding".into(),
        provider_name: "Kimi-code-0632".into(),
        display: "Kimi-code-0632 (kimi-for-coding)".into(),
        display_name: Some("我的 Kimi 模型".into()),
    };
    let labels = alias_candidates("kaya/kimi-for-coding", Some(&target));
    assert_eq!(labels[0], "我的 Kimi 模型");
    assert_eq!(labels[1], "Kimi-code-0632 (kimi-for-coding)");
    // 仍然只有这两个完整行锚点(没有裸 model id / slug / 完整别名)。
    assert_eq!(labels.len(), 2);
}

/// 2026-10-30(review M4):候选标签会被**打进 picker 搜索框**,自定义显示名
/// 是自由文本 —— 控制字符 / 不可见双向字符 / Unicode 行分隔符原样打进去
/// 等于给 agent TUI 一个注入口。不安全的显示名直接丢弃(fail-closed:
/// 候选空了就走 unsupported,零按键);安全的那行锚点仍可用。
#[test]
fn alias_candidates_drop_unsafe_custom_display_name() {
    let target_with = |display_name: &str| ModelTarget {
        provider_id: "p_aaaa0001".into(),
        model_id: "kimi-for-coding".into(),
        provider_name: "Kimi-code-0632".into(),
        display: "Kimi-code-0632 (kimi-for-coding)".into(),
        display_name: Some(display_name.into()),
    };
    // ESC 序列(可劫持 TUI 输入行)→ 显示名被丢弃,只剩服务端生成的那行。
    let labels = alias_candidates("kaya/kimi-for-coding", Some(&target_with("evil\u{1b}[2J")));
    assert_eq!(
        labels,
        vec!["Kimi-code-0632 (kimi-for-coding)".to_string()],
        "含控制字符的显示名不得成为候选"
    );
    // 不可见双向字符(RLO 覆盖)与 U+2028 行分隔符同样拒。
    let labels = alias_candidates("kaya/kimi-for-coding", Some(&target_with("a\u{202e}b")));
    assert_eq!(labels, vec!["Kimi-code-0632 (kimi-for-coding)".to_string()]);
    let labels = alias_candidates("kaya/kimi-for-coding", Some(&target_with("a\u{2028}b")));
    assert_eq!(labels, vec!["Kimi-code-0632 (kimi-for-coding)".to_string()]);
    // 正常显示名不受影响。
    let labels = alias_candidates("kaya/kimi-for-coding", Some(&target_with("我的 Kimi 模型")));
    assert_eq!(labels[0], "我的 Kimi 模型");
}

/// Claude:模型 id 含 `@`(slug 规范化掉了它)→ 必须靠**目录里的完整行锚点**
/// 定位。
///
/// 锚点是「provider 名 (模型 id)」那一整行 —— 裸 model id / slug 都不带
/// provider 维度,不能当候选(会命中别的 provider 的同名行)。
#[test]
fn claude_model_locates_row_by_catalog_display() {
    let mut session = claude_tui();
    session.commands.clear();
    // picker 行 = 「provider 名 (模型 id)」—— 模型 id 与 slug 不同。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &[
                "Default (recommended)  Use the default model (currently kaya/deepseek-flash[1m])",
                "Anthropic (claude-opus-4-1@20250805)",
                "DeepSeek-offical (deepseek-flash)",
            ],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        )
        .numbered(),
    );
    session = session.with_model_target(
        "kaya/claude-opus-4-1-20250805",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "claude-opus-4-1@20250805".into(),
            provider_name: "Anthropic".into(),
            display: "Anthropic (claude-opus-4-1@20250805)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/claude-opus-4-1-20250805"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "必须靠目录里的完整行锚点定位到那一行:{outcome:?}"
    );
}

/// Claude:slug 带**冲突后缀**(`deepseek-v4-2`)→ 别名找不到行,必须靠
/// 目录里的显示名定位。
#[test]
fn claude_model_locates_row_by_display_when_slug_has_collision_suffix() {
    let mut session = claude_tui();
    session.commands.clear();
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &["Deepseek (deepseek-v4)", "Deepseek EU (deepseek-v4)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        )
        .numbered(),
    );
    session = session.with_model_target(
        "kaya/deepseek-v4-2",
        ModelTarget {
            provider_id: "p_aaaa0002".into(),
            model_id: "deepseek-v4".into(),
            provider_name: "Deepseek EU".into(),
            display: "Deepseek EU (deepseek-v4)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/deepseek-v4-2"), None, None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    // 选中的必须是**第二行**(带 provider 名的那个),不是第一行。
    assert_eq!(
        session.status.model.as_deref(),
        Some("Deepseek EU (deepseek-v4)")
    );
}

/// 跨 provider **同名模型**:只按模型 id 找行有歧义 → 必须靠显示名消歧。
#[test]
fn duplicate_model_ids_across_providers_are_disambiguated() {
    let mut session = claude_tui();
    session.commands.clear();
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &["Provider A (deepseek-v4)", "Provider B (deepseek-v4)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        )
        .numbered(),
    );
    session = session.with_model_target(
        "kaya/provider-b-deepseek",
        ModelTarget {
            provider_id: "p_bbbbbbbb".into(),
            model_id: "deepseek-v4".into(),
            provider_name: "Provider B".into(),
            display: "Provider B (deepseek-v4)".into(),
            display_name: None,
        },
    );
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/provider-b-deepseek"), None, None),
    );
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert_eq!(
        session.status.model.as_deref(),
        Some("Provider B (deepseek-v4)"),
        "必须选中 provider B 那一行"
    );
}

// ============================================================================
// 2026-10-30 最终评审 IMPORTANT 5:Kimi 模型核验看 picker 的「当前」标记
// ============================================================================

/// 自定义显示名:状态栏给的是显示名(既不含别名也不含模型 id)——
/// 旧口径「拿别名比状态栏」必然失败。核验必须看 picker 的 `← current`。
#[test]
fn kimi_model_with_custom_display_name_is_verified_by_picker_marker() {
    let mut session = kimi_tui();
    session.commands.clear();
    // picker 行只有自定义显示名(官方 `display_name` 会整条替换行文字)。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["我的 Kimi 模型"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_current_marker("← current"),
    );
    session = session.with_model_target(
        "kaya/kimi-for-coding",
        ModelTarget {
            provider_id: "p_aaaa0001".into(),
            model_id: "kimi-for-coding".into(),
            provider_name: "Kimi-code-0632".into(),
            display: "Kimi-code-0632 (kimi-for-coding)".into(),
            display_name: Some("我的 Kimi 模型".into()),
        },
    );
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "自定义显示名也必须算生效:{outcome:?}"
    );
}

/// 别名 → 目录目标的解析(权威来源 = 本机模型库)。
///
/// 用 tempdir 造一份库文件(**不读用户真实模型库** —— 测试不得依赖机器
/// 状态)。
#[test]
fn model_target_resolution_uses_the_library_catalog() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("model-library.json");
    let library = serde_json::json!({
        "version": 2,
        "providers": [
            {
                "id": "p_aaaa0001",
                "name": "Deepseek",
                "models": [
                    { "id": "deepseek-v4", "slug": "deepseek-v4" }
                ]
            },
            {
                "id": "p_bbbbbbbb",
                "name": "Deepseek EU",
                "models": [
                    // 同名模型 + 冲突后缀 slug。
                    { "id": "deepseek-v4", "slug": "deepseek-v4-2" },
                    // 自定义显示名。
                    {
                        "id": "kimi-for-coding",
                        "slug": "kimi-for-coding",
                        "display_name": "我的 Kimi 模型"
                    }
                ]
            }
        ]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&library).unwrap()).unwrap();

    // 冲突后缀 slug → 解析到**第二个** provider 的同名模型。
    let target = resolve_model_target_in(&path, "kaya/deepseek-v4-2").expect("应解析得到");
    assert_eq!(target.provider_id, "p_bbbbbbbb");
    assert_eq!(target.model_id, "deepseek-v4");
    assert_eq!(target.provider_name, "Deepseek EU");
    assert_eq!(target.display, "Deepseek EU (deepseek-v4)");
    assert_eq!(target.display_name, None);

    // 第一个 provider 的同名模型是另一个 slug → 另一个目标。
    let other = resolve_model_target_in(&path, "kaya/deepseek-v4").expect("应解析得到");
    assert_eq!(other.provider_id, "p_aaaa0001");
    assert_eq!(other.display, "Deepseek (deepseek-v4)");
    // 跨 provider **同名模型**(两个 provider 都有 `deepseek-v4`)→ 别名
    // 逐字解析到**各自**那一个,不串。
    assert_eq!(target.model_id, other.model_id);
    assert_ne!(target.provider_id, other.provider_id);

    // 自定义显示名随目标带出。
    let named = resolve_model_target_in(&path, "kaya/kimi-for-coding").expect("应解析得到");
    assert_eq!(named.display_name.as_deref(), Some("我的 Kimi 模型"));

    // 别名不在库里 / 空别名 → 固定 unsupported(fail-closed)。
    assert_eq!(
        resolve_model_target_in(&path, "kaya/nope").unwrap_err(),
        "agent_runtime_unsupported"
    );
    assert_eq!(
        resolve_model_target_in(&path, "  ").unwrap_err(),
        "agent_runtime_unsupported"
    );
    // 库文件读不到 → 固定 unsupported(不得上抛进执行路径)。
    assert_eq!(
        resolve_model_target_in(&dir.path().join("missing.json"), "kaya/x").unwrap_err(),
        "agent_runtime_unsupported"
    );
}

/// 不同 provider 可以声明同一个自定义显示名。它在 picker 上不带 provider
/// 维度,不能作为消歧锚点;即使目标行折叠、另一个同名行单独可见,也必须
/// 在目录解析阶段 fail-closed,而不是凭候选顺序误选。
#[test]
fn model_target_resolution_rejects_duplicate_custom_display_names() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("model-library.json");
    let library = serde_json::json!({
        "version": 2,
        "providers": [
            {
                "id": "p_aaaa0001",
                "name": "Provider A",
                "models": [
                    { "id": "model-a", "slug": "model-a", "display_name": "Same display" }
                ]
            },
            {
                "id": "p_bbbbbbbb",
                "name": "Provider B",
                "models": [
                    { "id": "model-b", "slug": "model-b", "display_name": " SAME DISPLAY " }
                ]
            }
        ]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&library).unwrap()).unwrap();

    for alias in ["kaya/model-a", "kaya/model-b"] {
        assert_eq!(
            resolve_model_target_in(&path, alias).unwrap_err(),
            "agent_runtime_unsupported",
            "重复显示名不能作为 picker 锚点: {alias}"
        );
    }
}

/// 默认 `provider (model)` 锚点以及自定义/默认交叉锚点也必须全局唯一,
/// 否则换一组候选仍可能命中另一个 provider 的行。
#[test]
fn model_target_resolution_rejects_default_and_cross_type_anchor_conflicts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("model-library.json");
    let library = serde_json::json!({
        "version": 2,
        "providers": [
            { "id": "p_aaaa0001", "name": "Same Provider", "models": [{ "id": "shared", "slug": "shared-a" }] },
            { "id": "p_bbbbbbbb", "name": "same provider", "models": [{ "id": "shared", "slug": "shared-b" }] },
            { "id": "p_cccccccc", "name": "Cross", "models": [{ "id": "cross-model", "slug": "cross-model" }] },
            { "id": "p_dddddddd", "name": "Other", "models": [{ "id": "other-model", "slug": "other-model", "display_name": " cross (cross-model) " }] }
        ]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&library).unwrap()).unwrap();

    for alias in [
        "kaya/shared-a",
        "kaya/shared-b",
        "kaya/cross-model",
        "kaya/other-model",
    ] {
        assert_eq!(
            resolve_model_target_in(&path, alias).unwrap_err(),
            "agent_runtime_unsupported",
            "锚点冲突必须 fail-closed: {alias}"
        );
    }
}

/// IMPORTANT 7 真机验收(Claude Code v2.1.312 实测帧):slider 区域里夹着
/// transcript 的历史说明行,那一行里也有 "max",而 ▲ 的列恰好落在某个
/// **普通词**("use")上 —— 旧实现把「marker 列落在哪个 token 上」直接当
/// 档位 → 核验读到 "use" → 明明生效了却判 `verify_failed`。
#[test]
fn claude_effort_slider_ignores_transcript_lines_with_level_words() {
    // 实测帧(真机抓取,2026-10-30):提交后重开 slider 的画面。
    const REAL_FRAME: &str = "\
 ▐▛███▛█   Claude Code v2.1.312
▝▜██████▀  Kimi-code-0632 (k3-256k) with max effort · API Usage Billing
 ▝▝   ▝▝   /tmp/proj

❯ /effort
  ⎿  Set effort level to max (this session only): Maximum capability with deepest reasoning. May use excessive tokens resulting in long response times or
     overthinking. Use sparingly for the hardest tasks.

❯ /effort

────────────────────────────────────────────────────────────────────────────────────────────────
  Effort

                                                           Faster                             Smarter
                                                           ────────────────────────────────────────▲─
                                                           low     medium     high     xhigh      max
                         May use excessive tokens resulting in long response times or overthinking. Use sparingly for the hardest tasks.

  ←/→ to adjust · Enter to confirm · s for this session only · Esc to cancel";
    let region =
        discover_region(REAL_FRAME, &["Effort"], &["Esc to cancel"], false).expect("区域发现失败");
    let (level, order) = claude::slider_focus(REAL_FRAME, region).expect("应当解析出档位");
    assert_eq!(level, "max", "必须解析出真实档位,而不是历史行里的普通词");
    assert_eq!(
        order,
        vec!["low", "medium", "high", "xhigh", "max"],
        "档位顺序只能来自刻度那一行"
    );
}

/// Claude Code 2.1.319 的 Ultracode 控件与档位名同行，不能把
/// `Tab to toggle` 当成档位，也不能因此丢掉整行刻度。
#[test]
fn claude_effort_slider_accepts_ultracode_suffix() {
    const REAL_FRAME: &str = "\
   Effort

                                                 Faster                             Smarter
                                                 ──────────▲───────────────────────────────      Ultracode  off
                                                 low     medium     high     xhigh      max      Tab to toggle

   ←/→ to adjust · Enter to confirm · s for this session only · Esc to cancel";
    let region =
        discover_region(REAL_FRAME, &["Effort"], &["Esc to cancel"], false).expect("区域发现失败");
    let (level, order) = claude::slider_focus(REAL_FRAME, region).expect("应解析新界面档位");
    assert_eq!(level, "medium");
    assert_eq!(order, vec!["low", "medium", "high", "xhigh", "max"]);
    let padded = REAL_FRAME.replace("Tab to toggle", "Tab to toggle   ");
    let (level, _) = claude::slider_focus(&padded, region).expect("尾部空格不得改变档位行");
    assert_eq!(level, "medium");
}

// ============================================================================
// 目录解析失败必须 fail-closed(生产会话不得退回 slug / 完整别名模糊匹配)
// ============================================================================
//
// 旧实现把「目录解析失败」「别名不在库里」「本会话没有目录」三件事压成
// 同一个 `None`,适配器据此退回旧口径的别名候选(slug / 完整别名)。在
// 生产上那是**选错模型**:目录解析失败时,slug 会命中**另一个 provider**
// 的同名模型行(picker 的行是「provider 名 (模型 id)」,只按模型 id 找
// 行天然有歧义)。
//
// 修法:目录查询在类型上可失败(`Result`),生产会话失败即字段级
// `agent_runtime_unsupported`(**零写入**);`Ok(None)` 只留给显式的
// legacy / test / live 会话。

/// 目录解析结果的归一视图(测试用)。
///
/// 生产的解析 API 从 `Option<ModelTarget>` 改成
/// `Result<ModelTarget, String>` —— 两者的**失败语义不同**(「没有目录」
/// vs「解析失败」)。测试要同时锁住两者,故用归一视图承接断言:
///
/// - `Target` —— 解析到了权威目标;
/// - `Missing` —— 没有目录 / 别名不在其中(旧 API 的 `None`);
/// - `Failed(code)` —— 解析失败(新 API 的 `Err`);**错误码原文**带出来,
///   以便断言「固定码、零内容」。
#[derive(Debug, Clone, PartialEq, Eq)]
enum CatalogResolution {
    Target(ModelTarget),
    Missing,
    Failed(String),
}

/// 把两种 API 的返回值归一到 [`CatalogResolution`]。
trait AsCatalogResolution {
    fn as_catalog_resolution(&self) -> CatalogResolution;
}

impl AsCatalogResolution for Option<ModelTarget> {
    fn as_catalog_resolution(&self) -> CatalogResolution {
        match self {
            Some(target) => CatalogResolution::Target(target.clone()),
            None => CatalogResolution::Missing,
        }
    }
}

impl AsCatalogResolution for Result<ModelTarget, String> {
    fn as_catalog_resolution(&self) -> CatalogResolution {
        match self {
            Ok(target) => CatalogResolution::Target(target.clone()),
            Err(code) => CatalogResolution::Failed(code.clone()),
        }
    }
}

/// 目录解析失败的固定错误码(测试侧的期望值)。
const EXPECTED_RESOLUTION_FAILURE: &str = "agent_runtime_unsupported";

/// Claude:目录解析失败 → 字段级 unsupported,**零写入**(picker 都不许开)。
#[test]
fn claude_model_fails_closed_when_catalog_resolution_fails() {
    let mut session = claude_tui();
    session.commands.clear();
    // picker 里有一行**会**被旧口径的 slug 候选命中 —— 旧实现会选中它。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &["DeepSeek-offical (deepseek-flash)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        ),
    );
    session = session.with_catalog(FakeCatalog::ResolutionFailed);

    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/deepseek-flash"), None, None),
    );
    assert!(
        outcome.applied.is_empty(),
        "目录解析失败不得算生效:{outcome:?}"
    );
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(
        session.writes.is_empty(),
        "不得发任何键(picker 都不许开):{:?}",
        session.writes
    );
    assert!(
        session.opened.is_empty(),
        "不得打开 picker:{:?}",
        session.opened
    );
    assert_eq!(session.commit_attempts, 0, "不得提交");
    assert!(!session.picker_open(), "不得留下开着的 picker");
    assert_eq!(session.status.model.as_deref(), None, "当前模型不得改变");
}

/// Claude 同型(2026-11-14 #185):`model_target` 的**外层**错误是会话层
/// 失败(读闸竞争 / 采样超时 / PTY 消失),不是数据层结论 —— 必须保留真实
/// 归类(`verify_failed` 可重试 / `instance_changed` 作废旧意图),不得
/// blanket unsupported;picker 也不得被打开(零写入)。
#[test]
fn claude_model_session_error_is_not_blanket_unsupported() {
    for (message, expected) in [
        (
            "runtime_session_unavailable:identity_read_gate_busy",
            "agent_runtime_verify_failed",
        ),
        (
            "runtime_session_unavailable:screen_sample_timeout",
            "agent_runtime_verify_failed",
        ),
        (
            "runtime_session_gone:pane removed",
            "agent_runtime_instance_changed",
        ),
        (
            "agent_runtime_instance_changed",
            "agent_runtime_instance_changed",
        ),
        ("status bar unavailable", "agent_runtime_verify_failed"),
    ] {
        let mut session = claude_tui().with_model_target_session_error(message);
        let outcome = apply_to(
            "claude-code",
            &mut session,
            &patch_of(Some("kaya/deepseek-flash"), None, None),
        );
        assert!(outcome.applied.is_empty(), "{message}: {outcome:?}");
        assert_eq!(outcome.failed.len(), 1, "{message}: {outcome:?}");
        assert_eq!(
            outcome.failed[0].field,
            RuntimeConfigField::Model,
            "{message}"
        );
        assert_eq!(
            outcome.failed[0].code, expected,
            "{message}: session 类错误必须保留真实归类,不得 blanket unsupported"
        );
        assert!(
            session.writes.is_empty(),
            "{message}: 不得发任何键(picker 都不许开):{:?}",
            session.writes
        );
        assert!(
            session.opened.is_empty(),
            "{message}: 不得打开 picker:{:?}",
            session.opened
        );
        assert_eq!(session.commit_attempts, 0, "{message}: 不得提交");
        assert!(!session.picker_open(), "{message}: 不得留下开着的 picker");
        assert_eq!(
            session.status.model.as_deref(),
            None,
            "{message}: 当前模型不得改变"
        );
    }
    // 对照:数据层解析失败仍 unsupported。
    let mut session = claude_tui().with_catalog(FakeCatalog::ResolutionFailed);
    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/deepseek-flash"), None, None),
    );
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(session.writes.is_empty(), "{:?}", session.writes);
}

/// Kimi 同型:`model_target` 的外层错误必须保留会话分类,瞬时读失败可重试,
/// 实例消失 / 换代作废旧意图,不得 blanket unsupported 或打开 picker。
#[test]
fn kimi_model_session_error_is_not_blanket_unsupported() {
    for (message, expected) in [
        (
            "runtime_session_unavailable:identity_read_gate_busy",
            "agent_runtime_verify_failed",
        ),
        (
            "runtime_session_unavailable:screen_sample_timeout",
            "agent_runtime_verify_failed",
        ),
        (
            "runtime_session_gone:pane removed",
            "agent_runtime_instance_changed",
        ),
        (
            "agent_runtime_instance_changed",
            "agent_runtime_instance_changed",
        ),
        ("status bar unavailable", "agent_runtime_verify_failed"),
    ] {
        let mut session = kimi_tui().with_model_target_session_error(message);
        let outcome = apply_to(
            "kimi-code",
            &mut session,
            &patch_of(Some("kaya/kimi-for-coding"), None, None),
        );
        assert!(outcome.applied.is_empty(), "{message}: {outcome:?}");
        assert_eq!(outcome.failed.len(), 1, "{message}: {outcome:?}");
        assert_eq!(
            outcome.failed[0].field,
            RuntimeConfigField::Model,
            "{message}"
        );
        assert_eq!(
            outcome.failed[0].code, expected,
            "{message}: session 类错误必须保留真实归类,不得 blanket unsupported"
        );
        assert!(
            session.writes.is_empty(),
            "{message}: 不得发任何键(picker 都不许开):{:?}",
            session.writes
        );
        assert!(
            session.opened.is_empty(),
            "{message}: 不得打开 picker:{:?}",
            session.opened
        );
        assert_eq!(session.commit_attempts, 0, "{message}: 不得提交");
        assert!(!session.picker_open(), "{message}: 不得留下开着的 picker");
        assert_eq!(
            session.status.model.as_deref(),
            Some("K3"),
            "{message}: 当前模型不得改变"
        );
    }
}

/// Kimi:目录解析失败 → 字段级 unsupported,**零写入**。
#[test]
fn kimi_model_fails_closed_when_catalog_resolution_fails() {
    let mut session = kimi_tui();
    session.commands.clear();
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["Kimi-code-0632 (kimi-for-coding)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_current_marker("← current"),
    );
    session = session.with_catalog(FakeCatalog::ResolutionFailed);

    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert!(
        outcome.applied.is_empty(),
        "目录解析失败不得算生效:{outcome:?}"
    );
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(
        session.writes.is_empty(),
        "不得发任何键(picker 都不许开):{:?}",
        session.writes
    );
    assert!(
        session.opened.is_empty(),
        "不得打开 picker:{:?}",
        session.opened
    );
    assert_eq!(session.commit_attempts, 0, "不得提交");
    assert!(!session.picker_open(), "不得留下开着的 picker");
    assert_eq!(
        session.status.model.as_deref(),
        Some("K3"),
        "当前模型不得改变"
    );
}

/// 别名在目录里消失(条目被删 / 模型被摘)→ 同样 fail-closed。
#[test]
fn claude_model_fails_closed_when_alias_disappeared_from_catalog() {
    let mut session = claude_tui();
    session.commands.clear();
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &["DeepSeek-offical (deepseek-flash)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        ),
    );
    // 别名不在目录里了(旧实现与「解析失败」同形)。
    session = session.with_catalog(FakeCatalog::AliasMissing);

    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/deepseek-flash"), None, None),
    );
    assert!(outcome.applied.is_empty(), "别名消失不得算生效:{outcome:?}");
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(
        session.writes.is_empty(),
        "不得发任何键(picker 都不许开):{:?}",
        session.writes
    );
    assert_eq!(session.status.model.as_deref(), None, "当前模型不得改变");
}

/// **危险场景**:跨 provider 同名模型。目标那一行不在屏上,屏上只有**另一个
/// provider** 的同名模型 —— 旧口径的 slug 候选会精准命中它并把它选中。
///
/// 目录解析失败时必须 fail-closed,绝不能切到别的 provider 的同名模型。
#[test]
fn cross_provider_same_model_id_is_not_selected_when_catalog_resolution_fails() {
    let mut session = claude_tui();
    session.commands.clear();
    // 屏上只有 Provider B 的 `deepseek-v4`(目标是 Provider A 的同名模型)。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &["Provider B (deepseek-v4)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        ),
    );
    session = session.with_catalog(FakeCatalog::ResolutionFailed);

    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/deepseek-v4"), None, None),
    );
    assert!(
        outcome.applied.is_empty(),
        "目录解析失败不得算生效:{outcome:?}"
    );
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert!(
        session.writes.is_empty(),
        "不得发任何键(picker 都不许开):{:?}",
        session.writes
    );
    assert_eq!(
        session.status.model.as_deref(),
        None,
        "不得切到别的 provider 的同名模型"
    );
}

/// **解析成功**但权威目标那一行当前不可见:屏上只有**另一个 provider** 的
/// 同名模型(相同 `model_id`)。
///
/// 裸 model id / slug 候选不携带 provider 维度 → 会**唯一命中**屏上那一行
/// 并提交 = 生产上把模型切到别的 provider。完整行锚点
/// (「provider 名 (model id)」)定位不到 → 字段级 unsupported,**绝不提交**
/// (可以开 picker 再失败清理,但 session-only 提交一次都不许)。
#[test]
fn catalog_anchor_never_selects_another_provider_with_the_same_model_id() {
    let mut session = claude_tui();
    session.commands.clear();
    // 屏上只有 Provider B 的同名模型(Provider A 那一行当前不可见)。
    // 2026-11-21(台账 249):列表给两行编号行,方向键真实移动焦点 ——
    // 滚动到边界(真实位移 + 连续两次无变化)仍足以证明「目标行不在列表
    // 里」;单行/无位移列表的「无变化」可能是吞键,不再构成 unsupported
    // 证明。
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &["Provider B (deepseek-v4)", "Provider C (claude-other)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        )
        .numbered(),
    );
    // 权威目录目标 = **Provider A** 的同名模型(解析成功)。
    session = session.with_model_target(
        "kaya/provider-a-deepseek",
        ModelTarget {
            provider_id: "p_aaaaaaaa".into(),
            model_id: "deepseek-v4".into(),
            provider_name: "Provider A".into(),
            display: "Provider A (deepseek-v4)".into(),
            display_name: None,
        },
    );

    let outcome = apply_to(
        "claude-code",
        &mut session,
        &patch_of(Some("kaya/provider-a-deepseek"), None, None),
    );
    assert!(
        outcome.applied.is_empty(),
        "定位不到权威行不得算生效:{outcome:?}"
    );
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert_eq!(
        session.commit_attempts, 0,
        "绝不许提交(session-only 也不行):{:?}",
        session.writes
    );
    assert!(!session.picker_open(), "不得留下开着的 picker");
    assert_eq!(
        session.status.model.as_deref(),
        None,
        "不得切到别的 provider 的同名模型"
    );
}

/// 同上(Kimi):权威目标不可见时不得凭裸 model id 命中另一个 provider。
#[test]
fn kimi_catalog_anchor_never_selects_another_provider_with_the_same_model_id() {
    let mut session = kimi_tui();
    session.commands.clear();
    session = session.command(
        "/model",
        FakePicker::session_only(
            "Select a model",
            KIMI_MODEL_FOOTER,
            &["Provider B (deepseek-v4)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        )
        .with_hint_above()
        .with_current_marker("← current"),
    );
    session = session.with_model_target(
        "kaya/provider-a-deepseek",
        ModelTarget {
            provider_id: "p_aaaaaaaa".into(),
            model_id: "deepseek-v4".into(),
            provider_name: "Provider A".into(),
            display: "Provider A (deepseek-v4)".into(),
            display_name: None,
        },
    );

    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/provider-a-deepseek"), None, None),
    );
    assert!(
        outcome.applied.is_empty(),
        "定位不到权威行不得算生效:{outcome:?}"
    );
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert_eq!(
        session.commit_attempts, 0,
        "绝不许提交(session-only 也不行):{:?}",
        session.writes
    );
    assert!(!session.picker_open(), "不得留下开着的 picker");
    assert_eq!(
        session.status.model.as_deref(),
        Some("K3"),
        "不得切到别的 provider 的同名模型"
    );
}

/// 目录解析的四种失败形态(库读不到 / 库 JSON 损坏 / 别名不存在 / 空别名)
/// 全部收敛成**固定**的 unsupported —— 不带回任何 IO / 库内容。
#[test]
fn model_target_resolution_failures_are_fixed_unsupported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("model-library.json");
    let library = serde_json::json!({
        "version": 2,
        "providers": [
            {
                "id": "p_aaaa0001",
                "name": "Deepseek",
                "models": [
                    { "id": "deepseek-v4", "slug": "deepseek-v4" }
                ]
            }
        ]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&library).unwrap()).unwrap();

    // 对照:有效目录解析得到权威目标。
    let ok = resolve_model_target_in(&path, "kaya/deepseek-v4").as_catalog_resolution();
    assert!(
        matches!(ok, CatalogResolution::Target(_)),
        "有效目录必须解析得到目标:{ok:?}"
    );

    // 1) 库文件读不到(路径是个目录 → IO 失败)。
    let unreadable =
        resolve_model_target_in(dir.path(), "kaya/deepseek-v4").as_catalog_resolution();
    assert_eq!(
        unreadable,
        CatalogResolution::Failed(EXPECTED_RESOLUTION_FAILURE.to_string()),
        "库文件读不到必须 fail-closed(固定码、零内容)"
    );

    // 2) 库 JSON 损坏。
    let broken = dir.path().join("broken.json");
    std::fs::write(&broken, "{ this is not json ").unwrap();
    let corrupt = resolve_model_target_in(&broken, "kaya/deepseek-v4").as_catalog_resolution();
    assert_eq!(
        corrupt,
        CatalogResolution::Failed(EXPECTED_RESOLUTION_FAILURE.to_string()),
        "库 JSON 损坏必须 fail-closed(固定码、零内容)"
    );

    // 3) 别名不在库里。
    let missing = resolve_model_target_in(&path, "kaya/nope").as_catalog_resolution();
    assert_eq!(
        missing,
        CatalogResolution::Failed(EXPECTED_RESOLUTION_FAILURE.to_string()),
        "别名不存在必须 fail-closed(固定码、零内容)"
    );

    // 4) 空别名。
    let empty = resolve_model_target_in(&path, "   ").as_catalog_resolution();
    assert_eq!(
        empty,
        CatalogResolution::Failed(EXPECTED_RESOLUTION_FAILURE.to_string()),
        "空别名必须 fail-closed(固定码、零内容)"
    );
}

/// 显式的 legacy / test 会话:目录里没有登记目标时,**旧口径的别名候选
/// 仍然保留**(slug / 完整别名)—— fail-closed 只约束生产会话。
#[test]
fn legacy_session_keeps_the_slug_candidate_fallback() {
    let mut session = kimi_tui();
    // 不登记任何目录目标(显式 legacy 会话)。
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "legacy 会话仍按旧口径定位:{outcome:?}"
    );
    assert_eq!(
        session.status.model.as_deref(),
        Some("Kimi-code-0632 (kimi-for-coding)")
    );
}

#[test]
fn request_deadline_consumes_domain_wait_and_cannot_reset_for_next_field() {
    let mut session = kimi_tui().advance_per_write(Duration::from_secs(1));
    // 域等待已经吃掉44秒；字段/cleanup不能重新拿到完整的字段预算。
    session.execution_deadline = Some(session.clock_base + Duration::from_secs(45));
    session.clock_offset = Duration::from_secs(44);
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/kimi-for-coding"), Some("max"), Some("never ask")),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(
        session.writes.len(),
        1,
        "期限到达后不发cleanup或下一字段的键"
    );
}

#[test]
fn expired_request_writes_nothing_even_when_domain_is_available() {
    let mut session = kimi_tui();
    session.execution_deadline = Some(session.clock_base);
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(None, None, Some("never ask")),
    );
    assert!(outcome.applied.is_empty());
    assert!(session.writes.is_empty());
}

#[test]
fn later_fields_only_receive_remaining_request_budget() {
    let mut session = kimi_tui().advance_per_write(Duration::from_secs(1));
    session.execution_deadline = Some(session.clock_base + Duration::from_secs(10));
    let patch = patch_of(Some("a"), Some("b"), Some("c"));
    let outcome = apply_in_order(&mut session, "kimi-code", &patch, |drv, field, _| {
        let writes = if field == RuntimeConfigField::Model {
            2
        } else {
            6
        };
        for _ in 0..writes {
            drv.press(RuntimeKey::Text("x".into()))?;
        }
        Ok(())
    });
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert_eq!(outcome.failed.len(), 2);
    assert_eq!(session.writes.len(), 10);
}

#[test]
fn slow_fields_reserve_request_budget_for_every_later_field() {
    // 步进 999ms:Model 30 次写入实走 29.97s,把首字段的完整 30 秒上限
    // 用满到最后一次写入(台账 262)。**锁定 30s 的是闭包入口对
    // `field_remaining()` 的直接断言**(预留扣除后恰好 30s),写入次数
    // 本身不声称能区分 29s 与 30s 的削弱 —— 它只保证慢字段真把预算
    // 用到了接近上限的位置,任何显著的预留回归都会让末次写入撞闸。
    let mut session = kimi_tui().advance_per_write(Duration::from_millis(999));
    session.execution_deadline = Some(session.clock_base + Duration::from_secs(45));
    let patch = patch_of(Some("a"), Some("b"), Some("c"));
    let mut attempted = Vec::new();
    let outcome = apply_in_order(&mut session, "kimi-code", &patch, |drv, field, _| {
        attempted.push(field);
        // 2026-11-21(台账 262):首字段在进入时必须有预留扣除后的完整
        // 30 秒字段预算(请求 45s − 后续字段预留 10s,字段上限 30s 取满)。
        if field == RuntimeConfigField::Model {
            assert_eq!(
                drv.field_remaining(),
                Duration::from_secs(30),
                "首字段预算必须在预留后续字段份额后仍取满 30 秒上限"
            );
        }
        // Thinking 30 次必在自身预算内耗尽;Permission 1 次仍须拿到执行机会。
        let writes = match field {
            RuntimeConfigField::Model => 30,
            RuntimeConfigField::Thinking => 30,
            RuntimeConfigField::Permission => 1,
        };
        for _ in 0..writes {
            drv.press(RuntimeKey::Text("x".into()))?;
        }
        Ok(())
    });

    assert_eq!(
        attempted,
        vec![
            RuntimeConfigField::Model,
            RuntimeConfigField::Thinking,
            RuntimeConfigField::Permission,
        ],
        "后续字段必须获得非零执行预算,而不是被前面的慢字段直接跳过"
    );
    assert!(
        outcome.applied.contains(&RuntimeConfigField::Model),
        "首字段必须保留长列表需要的完整 30 秒上限: {outcome:?}"
    );
    assert!(
        outcome
            .failed
            .iter()
            .any(|failure| failure.field == RuntimeConfigField::Thinking
                && failure.code == "agent_runtime_verify_failed"),
        "第二字段在自身预算内耗尽必须按 verify_failed 失败: {outcome:?}"
    );
    assert!(
        outcome.applied.contains(&RuntimeConfigField::Permission),
        "第二字段耗尽自身预算后,末字段仍须能执行: {outcome:?}"
    );
    assert!(
        session.clock_offset <= Duration::from_secs(45),
        "虚拟运行总时长不得超过 45 秒请求预算: {:?}",
        session.clock_offset
    );
}

#[test]
fn failed_native_cleanup_blocks_queued_user_prompt_after_domain_release() {
    let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
    let lease = domain.acquire().unwrap();
    let mut queued = domain.enqueue_user(12, false).unwrap();
    let mut session = kimi_tui().cleanup_ignored();
    session.write_domain = Some(domain.clone());
    let outcome = apply_to(
        "kimi-code",
        &mut session,
        &patch_of(Some("kaya/not-offered"), Some("max"), None),
    );
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
    drop(lease);
    assert!(queued
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .is_err());
    assert!(domain
        .acquire_until(Instant::now() + Duration::from_secs(1))
        .is_err());
}

#[test]
fn picker_open_read_timeout_still_cleans_and_quarantines_following_fields() {
    for (agent_id, field, command) in [
        ("kimi-code", RuntimeConfigField::Model, "/model"),
        ("claude-code", RuntimeConfigField::Model, "/model"),
        ("kimi-code", RuntimeConfigField::Thinking, "/effort"),
        ("claude-code", RuntimeConfigField::Thinking, "/effort"),
    ] {
        let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
        let lease = domain.acquire().unwrap();
        let mut queued = domain.enqueue_user(13, false).unwrap();
        let mut session = match agent_id {
            "kimi-code" => kimi_tui(),
            "claude-code" => claude_tui(),
            _ => unreachable!(),
        }
        .read_timeout_after_writes(2);
        session.write_domain = Some(domain.clone());
        let patch = match field {
            RuntimeConfigField::Model => patch_of(Some("kaya/deepseek-flash"), Some("max"), None),
            RuntimeConfigField::Thinking => patch_of(
                None,
                Some("max"),
                Some(if agent_id == "claude-code" {
                    "plan"
                } else {
                    "never ask"
                }),
            ),
            RuntimeConfigField::Permission => unreachable!(),
        };
        let outcome = apply_to(agent_id, &mut session, &patch);

        assert!(outcome.applied.is_empty(), "{agent_id} / {field:?}");
        assert_eq!(outcome.failed[0].field, field);
        assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
        assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
        assert_eq!(
            session.writes,
            vec![
                RuntimeKey::Text(command.into()),
                RuntimeKey::Enter,
                RuntimeKey::Escape,
            ],
            "打开序列后读屏失败也必须清理,且不得继续下一字段: {agent_id} / {field:?}"
        );
        drop(lease);
        assert!(queued
            .acquire_until(Instant::now() + Duration::from_secs(1))
            .is_err());
        assert!(domain
            .acquire_until(Instant::now() + Duration::from_secs(1))
            .is_err());
    }
}

// 复用既有 Kimi v2.4.0 native fixture，包括上置提示行与底部分隔线。
pub(super) fn kimi_picker_screens_for_input_phase() -> (String, String) {
    let fixture = kimi_tui();
    let model = &fixture
        .commands
        .iter()
        .find(|(command, _)| command == "/model")
        .unwrap()
        .1;
    let effort = &fixture
        .commands
        .iter()
        .find(|(command, _)| command == "/effort")
        .unwrap()
        .1;
    (
        fixture.render_list(model, false),
        fixture.render_options(effort, false),
    )
}

// ============================================================================
// OpenCode:样式焦点证据(2026-11-06)
// ============================================================================
//
// OpenCode 的 `/models` 对话框把**行焦点渲染成背景色** —— 纯文本画面里
// 根本没有焦点标记(所以本模块之前对模型字段一律 unsupported)。
// 下面的假会话用**真机抓到的帧**(隔离沙箱里的 opencode 1.19.5)驱动:
// 正文与逐格背景都来自 `fixtures/opencode_models_picker.json`。

/// 真机抓到的 `/models` 对话框帧(隔离沙箱,opencode 1.19.5,160×50)。
const OPENCODE_PICKER_FIXTURE: &str = include_str!("fixtures/opencode_models_picker.json");

/// 真机帧里**可导航的模型行**(行号)。
///
/// 标题(14)/ 搜索框(16)/ 分组头(34)/ 页脚(38)都不可导航;34 是 provider
/// 分组头(`isolated mock`),不是模型行。
const OPENCODE_MODEL_ROWS: &[u16] = &[
    18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 35, 36,
];

/// 真机帧里**当前模型**那一行(带 `●`)。
const OPENCODE_CURRENT_ROW: u16 = 35;

/// 目录里的**完整行锚点**(生产形态:`provider 名 (模型 id)`)。
const OPENCODE_ANCHOR_A: &str = "isolated mock (live-a)";
const OPENCODE_ANCHOR_B: &str = "isolated mock (live-b)";

/// 真机帧:正文行 + 样式区间(焦点样式**已剔除**,由焦点索引动态生成)。
fn opencode_picker_frame() -> (Vec<String>, Vec<ScreenStyleSpan>) {
    let value: serde_json::Value =
        serde_json::from_str(OPENCODE_PICKER_FIXTURE).expect("fixture json");
    let text = value["text"].as_str().expect("fixture text").to_string();
    let mut spans: Vec<ScreenStyleSpan> = Vec::new();
    for item in value["spans"].as_array().expect("fixture spans") {
        let row = item[0].as_u64().expect("row") as u16;
        let start = item[1].as_u64().expect("start") as u16;
        let end = item[2].as_u64().expect("end") as u16;
        let background = item[3].as_u64().expect("bg") as u8;
        // 焦点样式(216)由焦点索引动态生成 —— 静态帧里剔除。
        if background == 216 {
            continue;
        }
        spans.push(ScreenStyleSpan {
            row,
            start_col: start,
            end_col: end,
            background: ScreenBackground::Indexed(background),
        });
    }
    // 合并同行相邻的同背景区间(捕获帧里焦点行的 233 被切成两段)。
    spans.sort_by_key(|span| (span.row, span.start_col));
    let mut merged: Vec<ScreenStyleSpan> = Vec::new();
    for span in spans {
        match merged.last_mut() {
            Some(last)
                if last.row == span.row
                    && last.background == span.background
                    && last.end_col == span.start_col =>
            {
                last.end_col = span.end_col;
            }
            _ => merged.push(span),
        }
    }
    (text.split('\n').map(str::to_string).collect(), merged)
}

/// OpenCode 专用假会话:真机帧 + 样式焦点。
struct OpencodeTui {
    /// 真机帧正文(逐行;`●` 标记动态改写)。
    lines: Vec<String>,
    /// 真机帧样式区间(焦点样式已剔除)。
    base_spans: Vec<ScreenStyleSpan>,
    /// 当前可见的模型行。
    visible_rows: Vec<u16>,
    /// 焦点在 `visible_rows` 里的下标。
    focus: usize,
    /// 当前模型行(带 `●`)。
    current_row: Option<u16>,
    /// 对话框是否开着。
    picker_open: bool,
    /// 搜索框里输入的词(真机行为:输入后 `Search` 占位符被替换成它)。
    search_text: Option<String>,
    /// composer 里的输入。
    input: String,
    /// 状态栏。
    status: AgentUiStatus,
    /// 目录解析形态。
    catalog: FakeCatalog,
    /// 目录目标(解析成功时)。
    target: Option<ModelTarget>,
    /// 目录目标对应的**别名**。
    target_alias: String,
    /// 写入记录。
    writes: Vec<RuntimeKey>,
    /// 对话框开着时按下的 Enter 次数(= 提交次数)。
    commit_attempts: usize,
    /// 焦点样式是否存在(false = 焦点无法证明)。
    focus_style: bool,
    /// 是否**另一个**行也带焦点样式(false = 焦点不唯一)。
    ambiguous_focus: bool,
    /// 样式帧是否陈旧(按键后不更新)。
    stale_style: bool,
    /// 样式帧完全读不到(探测路径:弹层定位不了 → unsupported)。
    styled_unavailable: bool,
    /// 目录解析**瞬时不可用**(读闸竞争 / 采样超时,controller run
    /// a533329b6746 实证形态):`model_target` 外层错误不是数据层结论,
    /// 绝不得报成 unsupported。
    target_gate_busy: bool,
    /// 提交是否真的生效(false = 提交被忽略)。
    commit_effective: bool,
    /// `/models` **不开**对话框(命令没被接受 / 对话框没起来)。
    picker_not_opened: bool,
    /// 对话框标题**漂移**(实测形态之外的说法)—— 弹层定位不到。
    title_drift: Option<String>,
    /// 整个画面是**空的**(vt100 panic 后网格被重置的形态)。
    empty_frame: bool,
    /// 对话框**没有** `Search` 行(这个版本的输入框不叫这个名字)。
    no_search_row: bool,
    /// 打开对话框时目标行**不在可见区**(列表很长、目标被滚动出去)。
    target_off_screen: bool,
    /// 终端宽度变化后的**列平移**(resize 重排):弹层整体右移 `offset`
    /// 列 —— 适配器必须从**新帧**里重新定位弹层与焦点,不能沿用旧坐标。
    col_offset: u16,
    /// 实例代号(同 agent 换实例时代号必须变)。
    swapped_generation: Option<String>,
    /// (写第几个键之后, 新代号)—— 同 agent 换实例。
    instance_swap: Option<(usize, String)>,
    /// Escape 关不掉对话框(清理失败)—— 模拟「提交被忽略后弹层赖着不走」。
    cleanup_ignored: bool,
    /// 模型提交后打开原生 variant 选择器。
    variant_picker_after_model: bool,
    /// 当前停在 variant 选择器。
    variant_open: bool,
    /// variant 焦点所在行，默认是 Default 所在的 18 行。
    variant_focus_row: u16,
    /// 弹层关闭后仍留在 transcript 里的普通正文。
    transcript_note: Option<String>,
    /// `ctrl+t` 的思考档位循环。
    thinking_cycle: Vec<String>,
    /// `tab` 的 Permission 循环。
    permission_cycle: Vec<String>,
}

impl OpencodeTui {
    fn new() -> Self {
        let (lines, base_spans) = opencode_picker_frame();
        Self {
            lines,
            base_spans,
            visible_rows: OPENCODE_MODEL_ROWS.to_vec(),
            focus: OPENCODE_MODEL_ROWS
                .iter()
                .position(|row| *row == OPENCODE_CURRENT_ROW)
                .unwrap_or(0),
            current_row: Some(OPENCODE_CURRENT_ROW),
            picker_open: false,
            search_text: None,
            input: String::new(),
            status: AgentUiStatus {
                model: Some(OPENCODE_ANCHOR_A.to_string()),
                thinking: Some("high".into()),
                permission: Some("build".into()),
                context_pct: None,
                context_detail: None,
            },
            catalog: FakeCatalog::Legacy,
            target: None,
            target_alias: String::new(),
            writes: Vec::new(),
            commit_attempts: 0,
            focus_style: true,
            ambiguous_focus: false,
            stale_style: false,
            styled_unavailable: false,
            target_gate_busy: false,
            commit_effective: true,
            picker_not_opened: false,
            title_drift: None,
            empty_frame: false,
            no_search_row: false,
            target_off_screen: false,
            col_offset: 0,
            swapped_generation: None,
            instance_swap: None,
            cleanup_ignored: false,
            variant_picker_after_model: false,
            variant_open: false,
            variant_focus_row: 18,
            transcript_note: None,
            thinking_cycle: Vec::new(),
            permission_cycle: Vec::new(),
        }
    }

    /// Escape 关不掉对话框(清理失败)。
    fn cleanup_ignored(mut self) -> Self {
        self.cleanup_ignored = true;
        self
    }

    /// 模型提交后打开 Default 聚焦的 variant 选择器。
    fn variant_picker_after_model(mut self) -> Self {
        self.variant_picker_after_model = true;
        self
    }

    /// `ctrl+t` 的思考档位循环。
    fn thinking_cycle(mut self, cycle: &[&str]) -> Self {
        self.thinking_cycle = cycle.iter().map(|value| value.to_string()).collect();
        self
    }

    /// `tab` 的 Permission 循环。
    fn permission_cycle(mut self, cycle: &[&str]) -> Self {
        self.permission_cycle = cycle.iter().map(|value| value.to_string()).collect();
        self
    }

    /// 终端宽度变化(resize)后的**列平移**:对话框整体右移 `offset` 列。
    ///
    /// 真机上窗口拖动会让 TUI 重新排版 —— 弹层的列区间变了。适配器必须
    /// 从**新帧**里重新定位弹层与焦点行,沿用旧坐标会按到别的行上。
    fn with_resize_col_offset(mut self, offset: u16) -> Self {
        self.col_offset = offset;
        self
    }

    /// 同 agent 换实例:写第 `after` 个键之后实例代号变。
    fn swap_instance(mut self, after: usize, generation: &str) -> Self {
        self.instance_swap = Some((after, generation.to_string()));
        self
    }

    fn with_target(mut self, alias: &str, anchor: &str) -> Self {
        self.target = Some(ModelTarget {
            provider_id: "mock".into(),
            model_id: anchor
                .rsplit_once(" (")
                .map(|(id, _)| id)
                .unwrap_or(anchor)
                .to_string(),
            provider_name: "isolated mock".into(),
            display: anchor.to_string(),
            display_name: None,
        });
        self.target_alias = alias.to_string();
        self
    }

    /// 目录目标:完整行锚点 `display` **含控制字符**,但另有安全的
    /// 自定义显示名 —— 候选标签仍非空(走 `alias_candidates` 的过滤),
    /// 但**搜索过滤词**(完整行锚点)不安全 ⇒ 必须零写入。
    fn with_unsafe_anchor(mut self, alias: &str, display: &str) -> Self {
        self.target = Some(ModelTarget {
            provider_id: "mock".into(),
            model_id: "live-b".into(),
            provider_name: "isolated mock".into(),
            display: display.to_string(),
            display_name: Some("safe label".into()),
        });
        self.target_alias = alias.to_string();
        self
    }

    /// 目录里的目标按别名解析(别名 → 完整行锚点)。
    fn resolve(&self, alias: &str) -> Option<ModelTarget> {
        if alias == self.target_alias {
            return self.target.clone();
        }
        None
    }

    /// 焦点所在行。
    fn focus_row(&self) -> Option<u16> {
        self.visible_rows.get(self.focus).copied()
    }

    fn variant_frame_text(&self) -> String {
        let mut lines = vec![String::new(); 24];
        lines[14] = format!(
            "{:50}    Select variant                                   esc    ",
            ""
        );
        lines[16] = format!("{:50}    Search", "");
        lines[18] = format!("{:50}    Default", "");
        for (row, level) in [
            (19, "high"),
            (20, "low"),
            (21, "max"),
            (22, "medium"),
            (23, "xhigh"),
        ] {
            lines[row] = format!("{:50}    {level}", "");
        }
        lines.join("\n")
    }

    /// 当前帧正文(带动态 `●` 标记)。
    ///
    /// 对话框**没开着**时渲染应用画面(不含对话框正文)—— 真机上对话框
    /// 关掉后屏上不会留着 `Select model`。
    fn frame_text(&self) -> String {
        if self.empty_frame {
            // vt100 panic 后网格被重置 → 空帧(没有任何可定位的弹层)。
            return String::new();
        }
        if self.variant_open {
            return self.variant_frame_text();
        }
        if !self.picker_open {
            let transcript = self
                .transcript_note
                .as_deref()
                .map(|note| format!("{note}\n"))
                .unwrap_or_default();
            return format!(
                "{transcript}  opencode ready\n  Build · {} · {}\n",
                self.status.model.clone().unwrap_or_default(),
                self.status.thinking.clone().unwrap_or_default()
            );
        }
        let mut lines = self.lines.clone();
        // 这个版本没有 `Search` 行 ⇒ 认不出搜索框 ⇒ 不敢往「未知输入框」
        // 里写完整锚点。
        if self.no_search_row {
            for line in lines.iter_mut() {
                if line.trim().eq_ignore_ascii_case("search") {
                    *line = format!("{:52}Filter", "");
                    break;
                }
            }
        }
        // 标题漂移:实测形态之外的说法 ⇒ 弹层**定位不到**。
        if let Some(title) = &self.title_drift {
            for line in lines.iter_mut() {
                if line.trim().to_lowercase().starts_with("select model") {
                    *line = format!("{:52}{title}", "");
                    break;
                }
            }
        }
        // 搜索框:输入后 `Search` 占位符被替换成过滤词本身(真机行为)——
        // 这一行与目标行**逐字相同**,目标行定位必须排除它。
        if let Some(term) = &self.search_text {
            for line in lines.iter_mut() {
                if line.trim().eq_ignore_ascii_case("search") {
                    *line = format!("{:52}{term}", "");
                    break;
                }
            }
        }
        // 被过滤掉的行不再渲染(真机行为:列表收缩)。
        for (index, line) in lines.iter_mut().enumerate() {
            let row = index as u16;
            if OPENCODE_MODEL_ROWS.contains(&row) && !self.visible_rows.contains(&row) {
                *line = String::new();
            }
        }
        // resize 后的**列平移**:整帧右移 —— 弹层的列区间变了,适配器必须
        // 从新帧里重新定位。
        if self.col_offset > 0 {
            let pad = " ".repeat(usize::from(self.col_offset));
            for line in lines.iter_mut() {
                *line = format!("{pad}{line}");
            }
        }
        lines.join("\n")
    }

    /// 当前帧样式(焦点样式动态生成)。
    fn frame_spans(&self) -> Vec<ScreenStyleSpan> {
        if self.empty_frame {
            // panic 后网格被重置:正文与样式**一起**没了(真机同款)。
            return Vec::new();
        }
        let mut spans = self.base_spans.clone();
        // resize 后的**列平移**:样式区间跟着正文一起平移(同一帧)。
        if self.col_offset > 0 {
            for span in spans.iter_mut() {
                span.start_col += self.col_offset;
                span.end_col += self.col_offset;
            }
        }
        if self.variant_open {
            let base = self.col_offset;
            let focus = self.variant_focus_row;
            spans.retain(|span| (14..=23).contains(&span.row) && span.row != focus);
            spans.extend([
                ScreenStyleSpan {
                    row: focus,
                    start_col: 50 + base,
                    end_col: 51 + base,
                    background: ScreenBackground::Indexed(233),
                },
                ScreenStyleSpan {
                    row: focus,
                    start_col: 51 + base,
                    end_col: 109 + base,
                    background: ScreenBackground::Indexed(216),
                },
                ScreenStyleSpan {
                    row: focus,
                    start_col: 109 + base,
                    end_col: 110 + base,
                    background: ScreenBackground::Indexed(233),
                },
            ]);
            return spans;
        }
        if !self.picker_open || !self.focus_style {
            return spans;
        }
        let Some(row) = self.focus_row() else {
            return spans;
        };
        let base = self.col_offset;
        // 焦点行:弹层背景被切成三段(233 / 216 / 233)—— 真机形态。
        spans.retain(|span| span.row != row);
        spans.push(ScreenStyleSpan {
            row,
            start_col: 50 + base,
            end_col: 51 + base,
            background: ScreenBackground::Indexed(233),
        });
        spans.push(ScreenStyleSpan {
            row,
            start_col: 51 + base,
            end_col: 109 + base,
            background: ScreenBackground::Indexed(216),
        });
        spans.push(ScreenStyleSpan {
            row,
            start_col: 109 + base,
            end_col: 110 + base,
            background: ScreenBackground::Indexed(233),
        });
        if self.ambiguous_focus {
            // 另一个行也带同样的焦点样式 ⇒ 焦点**不唯一**。
            let other = self
                .visible_rows
                .iter()
                .copied()
                .find(|candidate| *candidate != row)
                .unwrap_or(row);
            spans.retain(|span| span.row != other);
            spans.push(ScreenStyleSpan {
                row: other,
                start_col: 50 + base,
                end_col: 51 + base,
                background: ScreenBackground::Indexed(233),
            });
            spans.push(ScreenStyleSpan {
                row: other,
                start_col: 51 + base,
                end_col: 109 + base,
                background: ScreenBackground::Indexed(216),
            });
            spans.push(ScreenStyleSpan {
                row: other,
                start_col: 109 + base,
                end_col: 110 + base,
                background: ScreenBackground::Indexed(233),
            });
        }
        spans
    }

    /// 样式帧样本。
    fn styled_sample(&self) -> StyledRuntimeScreen {
        StyledRuntimeScreen {
            text: self.frame_text(),
            resize_generation: 0,
            spans: self.frame_spans(),
        }
    }

    /// 把 `●` 标记挪到新行(提交生效)。
    fn move_current_marker(&mut self, row: u16) {
        if let Some(old) = self.current_row {
            if let Some(line) = self.lines.get_mut(usize::from(old)) {
                *line = line.replacen('●', " ", 1);
            }
        }
        if let Some(line) = self.lines.get_mut(usize::from(row)) {
            let trimmed = line.trim_start().to_string();
            *line = format!("{:52}● {trimmed}", "");
        }
        self.current_row = Some(row);
    }
}

impl RuntimeSession for OpencodeTui {
    fn agent_id(&self) -> &str {
        "opencode"
    }

    fn state(&self) -> RuntimeSessionState {
        RuntimeSessionState::Idle
    }

    fn read_screen(&mut self) -> Result<String, String> {
        Ok(self.frame_text())
    }

    fn write_key(&mut self, key: RuntimeKey) -> Result<(), String> {
        self.writes.push(key.clone());
        // 执行到一半实例被换掉(同 agent,代号变)—— 旧意图必须作废。
        if let Some((after, generation)) = self.instance_swap.clone() {
            if self.writes.len() >= after {
                self.swapped_generation = Some(generation);
            }
        }
        if self.picker_open {
            self.picker_key(key);
        } else {
            self.idle_key(key);
        }
        Ok(())
    }

    fn verified_status(&mut self) -> Result<AgentUiStatus, String> {
        Ok(self.status.clone())
    }

    fn instance_generation(&self) -> String {
        self.swapped_generation
            .clone()
            .unwrap_or_else(|| "1:0".to_string())
    }

    /// 目录解析:生产同款三态(有目录 → 目标;解析失败 → 固定错误码)。
    fn model_target(&mut self, alias: &str) -> Result<Option<ModelTarget>, String> {
        if self.target_gate_busy {
            // 读闸竞争 / 采样超时的**瞬时**形态(外层错误,不是数据层):
            // `runtime_session_unavailable:*` 前缀,由驱动归类成可重试的
            // verify_failed —— 绝不得报成 unsupported。
            return Err(format!(
                "{RUNTIME_SESSION_ERR_UNAVAILABLE}identity_read_gate_busy"
            ));
        }
        match self.catalog {
            FakeCatalog::Legacy => Ok(self.resolve(alias)),
            FakeCatalog::ResolutionFailed | FakeCatalog::AliasMissing => {
                Err(RUNTIME_ERR_UNSUPPORTED.to_string())
            }
        }
    }

    /// 样式帧:焦点证据的唯一来源。
    fn read_styled_screen(&mut self) -> Result<Option<StyledRuntimeScreen>, String> {
        if self.styled_unavailable {
            return Ok(None);
        }
        Ok(Some(self.styled_sample()))
    }

    /// 样式帧的「变化」判定(陈旧样式 = 按键后不更新 → 单步超时)。
    fn read_styled_screen_within(
        &mut self,
        _timeout: Duration,
    ) -> Result<Option<StyledRuntimeScreen>, String> {
        let sample = self.styled_sample();
        if self.stale_style {
            return Ok(None);
        }
        Ok(Some(sample))
    }
}

impl OpencodeTui {
    /// 对话框开着时的按键。
    fn picker_key(&mut self, key: RuntimeKey) {
        if self.variant_open {
            if key == RuntimeKey::Enter {
                self.commit_attempts += 1;
                self.variant_open = false;
                self.picker_open = false;
            }
            return;
        }
        match key {
            RuntimeKey::Down => {
                if self.focus + 1 < self.visible_rows.len() {
                    self.focus += 1;
                }
            }
            RuntimeKey::Up => {
                self.focus = self.focus.saturating_sub(1);
            }
            RuntimeKey::Text(filter) => {
                // 搜索框过滤:在**整个模型列表**里找(真机行为:目标在可见
                // 区之外时,搜索正是把它捞出来的手段),命中的行留下,焦点
                // 落到第一行。
                self.search_text = Some(filter.clone());
                let needle = filter.to_lowercase();
                self.visible_rows = OPENCODE_MODEL_ROWS
                    .iter()
                    .copied()
                    .filter(|row| {
                        self.lines
                            .get(usize::from(*row))
                            .is_some_and(|line| line.to_lowercase().contains(&needle))
                    })
                    .collect();
                self.focus = 0;
            }
            RuntimeKey::Enter => {
                self.commit_attempts += 1;
                if self.commit_effective {
                    if let Some(row) = self.focus_row() {
                        let anchor = self
                            .lines
                            .get(usize::from(row))
                            .map(|line| line.trim().trim_start_matches('●').trim().to_string())
                            .unwrap_or_default();
                        self.move_current_marker(row);
                        self.status.model = Some(anchor);
                    }
                }
                self.picker_open = false;
                if self.commit_effective && self.variant_picker_after_model {
                    self.variant_open = true;
                    self.picker_open = true;
                }
            }
            RuntimeKey::Escape => {
                if self.cleanup_ignored {
                    // Escape 不关对话框(清理失败)。
                    return;
                }
                self.picker_open = false;
            }
            _ => {}
        }
    }

    /// 空闲时的按键。
    fn idle_key(&mut self, key: RuntimeKey) {
        match key {
            RuntimeKey::Text(text) => self.input.push_str(&text),
            RuntimeKey::Enter => {
                let command = std::mem::take(&mut self.input);
                if command.trim() == "/models" {
                    if self.picker_not_opened {
                        // 命令没被接受:对话框没起来 ⇒ 弹层定位不到。
                        return;
                    }
                    self.picker_open = true;
                    self.visible_rows = if self.target_off_screen {
                        vec![OPENCODE_CURRENT_ROW]
                    } else {
                        OPENCODE_MODEL_ROWS.to_vec()
                    };
                    self.focus = self
                        .visible_rows
                        .iter()
                        .position(|row| Some(*row) == self.current_row)
                        .unwrap_or(0);
                }
            }
            RuntimeKey::Escape => self.input.clear(),
            RuntimeKey::BackTab | RuntimeKey::Tab if !self.permission_cycle.is_empty() => {
                let current = self.status.permission.clone().unwrap_or_default();
                self.status.permission = Some(next_in_cycle(&self.permission_cycle, &current));
            }
            RuntimeKey::Ctrl('t') if !self.thinking_cycle.is_empty() => {
                let current = self.status.thinking.clone().unwrap_or_default();
                self.status.thinking = Some(next_in_cycle(&self.thinking_cycle, &current));
            }
            _ => {}
        }
    }

    /// 提交键(Enter)的次数 —— 断言「零提交」。
    ///
    /// 只数**对话框开着时**按下的 Enter:打开对话框那一步也按 Enter,
    /// 它不是「提交某一行」。
    fn enter_count(&self) -> usize {
        self.commit_attempts
    }
}

/// OpenCode 模型字段:焦点落在目标行才允许 Enter。
#[test]
fn opencode_model_commits_only_when_the_focused_row_is_the_target() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
    // 焦点从当前模型行(`●`)移到目标行才提交 —— 提交落在**目标**上。
    assert_eq!(
        session.status.model.as_deref(),
        Some(OPENCODE_ANCHOR_B),
        "committed model must be the full provider×model anchor"
    );
    // 至少按过一次 Enter(提交),并且焦点移动用的是方向键。
    assert!(session.enter_count() >= 1, "{:?}", session.writes);
    assert!(
        session
            .writes
            .iter()
            .any(|key| matches!(key, RuntimeKey::Down)),
        "focus must move by a bounded arrow key: {:?}",
        session.writes
    );
}

/// 模型后的 Default variant 弹层不得吞掉后续思考配置。
#[test]
fn opencode_model_default_variant_follow_up_does_not_swallow_thinking() {
    let mut session = OpencodeTui::new()
        .with_target("kaya/live-b", OPENCODE_ANCHOR_B)
        .variant_picker_after_model()
        .thinking_cycle(&["high", "low"]);
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            thinking: Some("low".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model, RuntimeConfigField::Thinking],
        "{outcome:?}"
    );
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert!(!session.variant_open, "variant picker must be closed");
    assert!(!session.picker_open, "model picker must be closed");
    assert_eq!(session.enter_count(), 2, "model + Default commits");
    assert!(session.writes.contains(&RuntimeKey::Ctrl('t')));
}

/// transcript 里的 describe 不得被当成 variant 仍打开的 esc 证据。
#[test]
fn opencode_default_variant_close_ignores_transcript_esc_substring() {
    let mut session = OpencodeTui::new()
        .with_target("kaya/live-b", OPENCODE_ANCHOR_B)
        .variant_picker_after_model();
    session.transcript_note = Some("describe the previous change".into());
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "{outcome:?}"
    );
    assert!(outcome.failed.is_empty(), "{outcome:?}");
}

/// Default 之外的焦点不得获得第二次 Enter。
#[test]
fn opencode_variant_non_default_focus_is_not_committed() {
    let mut session = OpencodeTui::new()
        .with_target("kaya/live-b", OPENCODE_ANCHOR_B)
        .variant_picker_after_model();
    session.variant_focus_row = 19;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(session.enter_count(), 1, "only the model row was committed");
    assert!(session.variant_open, "unknown focus must fail closed");
}

/// OpenCode 模型字段:**当前模型标记 `●` 不等于焦点**。
///
/// 真机实测:按一次 ↓ 之后焦点背景从 `●` 那一行**移到了下一行**,`●`
/// 留在原行 —— 拿 `●` 当焦点会把 Enter 提交到**别的模型**上。
#[test]
fn opencode_model_does_not_treat_the_current_marker_as_focus() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    // 焦点初始落在当前模型那一行(`●` 在同一行)—— 适配器必须**先移动**
    // 焦点再提交,不能因为「目标行看起来被标记了」就直接 Enter。
    assert_eq!(session.current_row, Some(OPENCODE_CURRENT_ROW));
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert_eq!(
        session.status.model.as_deref(),
        Some(OPENCODE_ANCHOR_B),
        "the commit must land on the focused target row, not on the ● row"
    );
}

/// OpenCode 模型字段:**没有焦点样式 ⇒ 零提交**。
#[test]
fn opencode_model_without_focus_style_never_enters() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    session.focus_style = false;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty(), "{:?}", outcome.applied);
    assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
    assert_eq!(outcome.failed[0].code, RUNTIME_ERR_UNSUPPORTED);
    assert_eq!(session.enter_count(), 0, "no Enter without focus evidence");
    assert_eq!(
        session.status.model.as_deref(),
        Some(OPENCODE_ANCHOR_A),
        "the model must not change"
    );
}

/// OpenCode 模型字段:**焦点样式不唯一 ⇒ 零提交**。
#[test]
fn opencode_model_with_ambiguous_focus_never_enters() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    session.ambiguous_focus = true;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty(), "{:?}", outcome.applied);
    assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
    assert_eq!(
        session.enter_count(),
        0,
        "no Enter without a unique focus row"
    );
}

/// OpenCode 模型字段:**样式帧陈旧 ⇒ 零提交**。
#[test]
fn opencode_model_with_stale_styles_never_enters() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    session.stale_style = true;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty(), "{:?}", outcome.applied);
    assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
    assert_eq!(session.enter_count(), 0, "no Enter on a stale style frame");
}

/// OpenCode 模型字段:**目录目标解析失败 ⇒ 零写入**(连 picker 都不开)。
#[test]
fn opencode_model_without_a_resolved_target_writes_nothing() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    session.catalog = FakeCatalog::ResolutionFailed;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty(), "{:?}", outcome.applied);
    assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
    assert_eq!(outcome.failed[0].code, RUNTIME_ERR_UNSUPPORTED);
    assert!(
        session.writes.is_empty(),
        "unresolved target must write nothing: {:?}",
        session.writes
    );
}

/// OpenCode 模型字段:**提交没生效 ⇒ 不得 applied**。
///
/// 提交被忽略(状态栏模型没变)时,必须报失败 —— 「按了 Enter」不等于
/// 「模型换了」。
#[test]
fn opencode_model_requires_fresh_post_commit_evidence() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    session.commit_effective = false;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty(), "{:?}", outcome.applied);
    assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
    assert_eq!(
        session.status.model.as_deref(),
        Some(OPENCODE_ANCHOR_A),
        "the model must be unchanged"
    );
}

/// OpenCode 模型字段:**对话框没开** ⇒ 弹层定位不到 ⇒ 零写入。
///
/// 定位不到时**绝不能**把完整锚点写进一个不知道是什么的输入框
/// (composer)—— 那会把模型名打进用户的输入行。
#[test]
fn opencode_model_without_the_dialog_writes_nothing() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    session.picker_not_opened = true;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty(), "{:?}", outcome.applied);
    assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
    assert_eq!(
        session.enter_count(),
        0,
        "no Enter without a located dialog"
    );
    assert!(
        !session
            .writes
            .iter()
            .any(|key| matches!(key, RuntimeKey::Text(text) if text.contains(OPENCODE_ANCHOR_B))),
        "the full anchor must never be typed into an unknown input: {:?}",
        session.writes
    );
}

/// OpenCode 模型字段:**标题漂移** ⇒ 弹层定位不到 ⇒ 零写入。
#[test]
fn opencode_model_with_a_drifted_title_writes_nothing() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    session.title_drift = Some("Select provider".into());
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty(), "{:?}", outcome.applied);
    assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
    assert_eq!(
        session.enter_count(),
        0,
        "no Enter without a located dialog"
    );
    assert!(
        !session
            .writes
            .iter()
            .any(|key| matches!(key, RuntimeKey::Text(text) if text.contains(OPENCODE_ANCHOR_B))),
        "the full anchor must never be typed into an unknown input: {:?}",
        session.writes
    );
}

/// OpenCode 模型字段:**空帧**(panic 后网格被重置)⇒ 零写入。
#[test]
fn opencode_model_on_an_empty_frame_writes_nothing() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    session.empty_frame = true;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty(), "{:?}", outcome.applied);
    assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
    assert!(
        session.writes.is_empty(),
        "an empty frame must not be written to: {:?}",
        session.writes
    );
}

/// OpenCode 模型字段:**认不出 `Search` 行** ⇒ 不用搜索兜底、零写入。
///
/// 目标不在可见区时唯一的出路是把完整锚点打进对话框的搜索框 —— 认不出
/// 那一行就等于不知道键会打到哪 ⇒ 宁可不提交。
#[test]
fn opencode_model_without_a_search_row_never_types_the_anchor() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    session.no_search_row = true;
    session.target_off_screen = true;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert!(outcome.applied.is_empty(), "{:?}", outcome.applied);
    assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
    assert!(
        !session
            .writes
            .iter()
            .any(|key| matches!(key, RuntimeKey::Text(text) if text.contains(OPENCODE_ANCHOR_B))),
        "the full anchor must never be typed without a known search box: {:?}",
        session.writes
    );
}

/// OpenCode 模型字段:**锚点含控制字符** ⇒ 字段级 unsupported、零写入。
///
/// 搜索过滤词 = 目录里的完整行锚点(`provider 名 (模型 id)`)—— provider 名
/// / 模型 id 是模型库里的**用户自由文本**(写盘漏斗只 trim,不校验控制字符)。
/// 含换行 / ESC 时原样打进 `Search` 输入框等于给 agent TUI 一个注入口:
/// 换行把后半截甩进 composer,ESC 序列能劫持输入行。
///
/// 与 picker 候选标签同一道判定(`is_safe_picker_label`)—— 不安全即
/// unsupported,**连 picker 都不开**(零写入)。
#[test]
fn opencode_model_with_unsafe_anchor_never_types_the_search_term() {
    for unsafe_display in ["evil\nprovider (live-b)", "evil\u{1b}[2J provider (live-b)"] {
        // 自定义显示名安全 ⇒ 候选标签非空(流程会继续),但**搜索过滤词**
        // (完整行锚点)不安全 ⇒ 必须在生成 term 之前 fail-closed。
        let mut session = OpencodeTui::new().with_unsafe_anchor("kaya/live-b", unsafe_display);
        // 目标不在可见区 ⇒ 唯一出路就是把锚点打进搜索框。
        session.target_off_screen = true;
        let outcome = execute_runtime_patch(
            &mut session,
            "opencode",
            &RuntimeConfigPatch {
                model: Some("kaya/live-b".into()),
                ..RuntimeConfigPatch::default()
            },
        )
        .expect("execution");
        assert!(outcome.applied.is_empty(), "{:?}", outcome.applied);
        assert_eq!(outcome.failed.len(), 1, "{:?}", outcome.failed);
        assert_eq!(outcome.failed[0].code, RUNTIME_ERR_UNSUPPORTED);
        assert!(
            session.writes.is_empty(),
            "an unsafe anchor must not be typed at all: {:?}",
            session.writes
        );
    }
}

/// OpenCode 模型字段:**安全锚点照旧可用**(闸不许误伤合法值)。
#[test]
fn opencode_model_with_safe_anchor_still_types_the_search_term() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    session.target_off_screen = true;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert!(
        session
            .writes
            .iter()
            .any(|key| matches!(key, RuntimeKey::Text(text) if text.contains(OPENCODE_ANCHOR_B))),
        "the full anchor must still be used as the search term: {:?}",
        session.writes
    );
}

/// OpenCode 模型字段:目标不在可见区时,用对话框的 `Search` 框把它捞进来。
#[test]
fn opencode_model_uses_the_search_box_when_the_target_is_off_screen() {
    let mut session = OpencodeTui::new().with_target("kaya/live-b", OPENCODE_ANCHOR_B);
    // 可见区里没有目标行(只留当前模型那一行)⇒ 必须走搜索框。
    session.target_off_screen = true;
    let outcome = execute_runtime_patch(
        &mut session,
        "opencode",
        &RuntimeConfigPatch {
            model: Some("kaya/live-b".into()),
            ..RuntimeConfigPatch::default()
        },
    )
    .expect("execution");
    assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
    assert_eq!(session.status.model.as_deref(), Some(OPENCODE_ANCHOR_B));
    assert!(
        session
            .writes
            .iter()
            .any(|key| matches!(key, RuntimeKey::Text(text) if text.contains(OPENCODE_ANCHOR_B))),
        "the full anchor must be used as the search term: {:?}",
        session.writes
    );
}

// ============================================================================
// Task 8(2026-11-06):四家共同回归
// ============================================================================
//
// 同一组场景跑遍四家 × 已开放字段(spec §8 / §10.2):
//
// - 忙碌 / 等待:零写入(硬门槛先于任何按键);
// - 实例换代与陈旧代号:旧意图作废、零写入;
// - 画面变化与 resize:必须用**新帧**重新定位,陈旧帧不算证据;
// - picker 清理失败:后续字段**不执行**并显式失败;
// - 部分成功:仍是部分(不伪报整批、不回滚);
// - 第二实例与全新默认:不受影响;
// - 未知形态:fail closed(零提交、绝不把完整锚点打进未知输入框)。
//
// 这里的假会话只证明**执行侧**的纪律;「第二实例不变 / 全新默认不变」
// 的**真机**证据在隔离环境里由 `native_harness.py --live` 采集
// (见 `live_isolated_native_evidence`)。

/// 假会话的两种形态:纯文本 TUI 与样式帧 TUI。
///
/// OpenCode 的焦点证据只走**样式帧**(对话框的行焦点是背景色),其余三家
/// 走纯文本 —— 同一组共同回归必须能同时跑这两种形态。
enum SessionKind {
    Text(FakeTui),
    Styled(OpencodeTui),
}

impl SessionKind {
    fn writes(&self) -> &[RuntimeKey] {
        match self {
            SessionKind::Text(tui) => &tui.writes,
            SessionKind::Styled(tui) => &tui.writes,
        }
    }

    fn status(&self) -> &AgentUiStatus {
        match self {
            SessionKind::Text(tui) => &tui.status,
            SessionKind::Styled(tui) => &tui.status,
        }
    }

    fn apply(&mut self, agent_id: &str, patch: &RuntimeConfigPatch) -> RuntimeConfigOutcome {
        match self {
            SessionKind::Text(tui) => {
                execute_runtime_patch(tui, agent_id, patch).expect("执行应返回逐字段结果")
            }
            SessionKind::Styled(tui) => {
                execute_runtime_patch(tui, agent_id, patch).expect("执行应返回逐字段结果")
            }
        }
    }
}

/// 一个「家 × 字段」用例:干净会话 + 只带该字段的补丁。
struct FieldCase {
    agent_id: &'static str,
    field: RuntimeConfigField,
    /// 构造一份**干净**的会话(fixture)。
    build: fn() -> SessionKind,
    /// 只带该字段的补丁。
    patch: RuntimeConfigPatch,
}

/// 每家的**合法值**补丁(值必须落在该 agent 的闭集内 —— 值闸先于行为闸,
/// 用闭集外的值会先被值闸拒掉,测到的就不是要测的那道闸)。
fn gate_patches() -> Vec<(&'static str, RuntimeConfigPatch)> {
    vec![
        (
            "claude-code",
            patch_of(Some("kaya/deepseek-flash"), Some("high"), Some("plan")),
        ),
        (
            "kimi-code",
            patch_of(
                Some("kaya/kimi-for-coding"),
                Some("high"),
                Some("never ask"),
            ),
        ),
        (
            "opencode",
            patch_of(Some("kaya/kimi-for-coding"), Some("high"), Some("plan")),
        ),
        (
            "codex",
            patch_of(Some("kaya/live-b"), Some("high"), Some("read only")),
        ),
    ]
}

/// Codex fixture(模型 / 思考 / Permission **三项齐备**):共同回归要在
/// **一个**会话里跑完整的三字段补丁。
fn codex_full_tui() -> FakeTui {
    FakeTui::new(
        "codex",
        AgentUiStatus {
            model: Some(CODEX_MODEL_A_ANCHOR.to_string()),
            thinking: Some("medium".into()),
            permission: Some(CODEX_PERMISSION_DEFAULT_STATUS.to_string()),
            context_pct: None,
            context_detail: None,
        },
    )
    .command(
        "/model",
        FakePicker::list(
            "Select Model and Effort",
            CODEX_MODEL_FOOTER,
            &[CODEX_MODEL_A_ANCHOR, CODEX_MODEL_B_ANCHOR],
            0,
            RuntimeConfigField::Model,
        )
        .with_focus_marker("›")
        .with_current_marker("(current)"),
    )
    .command(
        "/permissions",
        FakePicker::list(
            "Update Model Permissions",
            CODEX_PERMISSION_FOOTER,
            CODEX_PERMISSION_ROWS,
            0,
            RuntimeConfigField::Permission,
        )
        .with_focus_marker("›")
        .with_current_marker("(current)")
        .with_status_values(&[
            CODEX_PERMISSION_AUTO_STATUS,
            CODEX_PERMISSION_AUTO_REVIEW_STATUS,
            CODEX_PERMISSION_FULL_ACCESS_STATUS,
            CODEX_PERMISSION_READ_ONLY_STATUS,
        ]),
    )
    .with_model_alias("kaya/live-b", CODEX_MODEL_B_ANCHOR)
    .with_model_target(
        "kaya/live-b",
        ModelTarget {
            provider_id: "mock".into(),
            model_id: "live-b".into(),
            provider_name: "isolated mock".into(),
            display: CODEX_MODEL_B_ANCHOR.into(),
            display_name: None,
        },
    )
    .with_status_block()
    .with_effort_levels(&["low", "medium", "high", "xhigh"])
}

/// OpenCode fixture(三项齐备):模型字段走样式帧,思考 / Permission 走
/// 状态栏循环。
fn opencode_full_tui() -> OpencodeTui {
    OpencodeTui::new()
        .with_target("kaya/live-b", OPENCODE_ANCHOR_B)
        .thinking_cycle(&["low", "medium", "high"])
        .permission_cycle(&["build", "plan"])
}

/// 四家 × 已开放字段的用例表。
fn agent_field_cases() -> Vec<FieldCase> {
    vec![
        // ── Claude Code ──
        FieldCase {
            agent_id: "claude-code",
            field: RuntimeConfigField::Model,
            build: || SessionKind::Text(claude_tui()),
            patch: patch_of(Some("kaya/deepseek-flash"), None, None),
        },
        FieldCase {
            agent_id: "claude-code",
            field: RuntimeConfigField::Thinking,
            build: || SessionKind::Text(claude_tui()),
            patch: patch_of(None, Some("xhigh"), None),
        },
        FieldCase {
            agent_id: "claude-code",
            field: RuntimeConfigField::Permission,
            build: || SessionKind::Text(claude_tui()),
            patch: patch_of(None, None, Some("plan")),
        },
        // ── Kimi Code ──
        FieldCase {
            agent_id: "kimi-code",
            field: RuntimeConfigField::Model,
            build: || SessionKind::Text(kimi_tui()),
            patch: patch_of(Some("kaya/kimi-for-coding"), None, None),
        },
        FieldCase {
            agent_id: "kimi-code",
            field: RuntimeConfigField::Thinking,
            build: || SessionKind::Text(kimi_tui()),
            patch: patch_of(None, Some("max"), None),
        },
        FieldCase {
            agent_id: "kimi-code",
            field: RuntimeConfigField::Permission,
            build: || SessionKind::Text(kimi_tui()),
            patch: patch_of(None, None, Some("never ask")),
        },
        // ── Codex ──
        FieldCase {
            agent_id: "codex",
            field: RuntimeConfigField::Model,
            build: || SessionKind::Text(codex_full_tui()),
            patch: patch_of(Some("kaya/live-b"), None, None),
        },
        FieldCase {
            agent_id: "codex",
            field: RuntimeConfigField::Thinking,
            build: || SessionKind::Text(codex_full_tui()),
            patch: patch_of(None, Some("high"), None),
        },
        FieldCase {
            agent_id: "codex",
            field: RuntimeConfigField::Permission,
            build: || SessionKind::Text(codex_full_tui()),
            patch: patch_of(None, None, Some("read only")),
        },
        // ── OpenCode ──
        FieldCase {
            agent_id: "opencode",
            field: RuntimeConfigField::Model,
            build: || SessionKind::Styled(opencode_full_tui()),
            patch: patch_of(Some("kaya/live-b"), None, None),
        },
        FieldCase {
            agent_id: "opencode",
            field: RuntimeConfigField::Thinking,
            build: || SessionKind::Styled(opencode_full_tui()),
            patch: patch_of(None, Some("low"), None),
        },
        FieldCase {
            agent_id: "opencode",
            field: RuntimeConfigField::Permission,
            build: || SessionKind::Styled(opencode_full_tui()),
            patch: patch_of(None, None, Some("plan")),
        },
    ]
}

/// 共同回归 1:忙碌 / 等待 ⇒ **零写入**(硬门槛先于任何按键)。
#[test]
fn busy_and_waiting_write_nothing_for_every_agent() {
    for (agent_id, patch) in gate_patches() {
        let mut busy = FakeSession::new(agent_id, FakeState::Busy);
        let err = execute_runtime_patch(&mut busy, agent_id, &patch).unwrap_err();
        assert_eq!(err, "agent_runtime_not_idle", "{agent_id}");
        assert!(busy.writes.is_empty(), "{agent_id} 忙碌时不得写入");

        let mut waiting = FakeSession::new(agent_id, FakeState::Waiting);
        let err = execute_runtime_patch(&mut waiting, agent_id, &patch).unwrap_err();
        assert_eq!(err, "agent_runtime_waiting", "{agent_id}");
        assert!(waiting.writes.is_empty(), "{agent_id} 等待决策时不得写入");
    }
}

/// 共同回归 2:保存时的实例代号与当前不符 ⇒ 旧意图作废、**零写入**。
#[test]
fn stale_expected_generation_writes_nothing_for_every_agent() {
    for (agent_id, patch) in gate_patches() {
        let mut session = FakeSession::new(agent_id, FakeState::Idle);
        let err = execute_runtime_patch_guarded(&mut session, agent_id, Some("4242:100"), &patch)
            .unwrap_err();
        assert_eq!(err, "agent_runtime_instance_changed", "{agent_id}");
        assert!(
            session.writes.is_empty(),
            "{agent_id} 实例代号不符时不得写入"
        );
    }
}

/// 共同回归 3:执行途中实例换代 ⇒ 旧意图作废,**不再往新实例写**。
#[test]
fn instance_replacement_during_execution_stops_the_field_for_every_agent() {
    for case in agent_field_cases() {
        let mut session = match (case.build)() {
            SessionKind::Text(tui) => SessionKind::Text(tui.swap_instance(1, "2:0")),
            SessionKind::Styled(tui) => SessionKind::Styled(tui.swap_instance(1, "2:0")),
        };
        let outcome = session.apply(case.agent_id, &case.patch);
        assert!(
            outcome.applied.is_empty(),
            "{} {:?}: 换代后不得算生效:{outcome:?}",
            case.agent_id,
            case.field
        );
        assert_eq!(
            outcome.failed.len(),
            1,
            "{} {:?}",
            case.agent_id,
            case.field
        );
        assert_eq!(
            outcome.failed[0].code, "agent_runtime_instance_changed",
            "{} {:?}",
            case.agent_id, case.field
        );
        assert!(
            session.writes().len() <= 2,
            "{} {:?}: 换代后不得继续发键:{:?}",
            case.agent_id,
            case.field,
            session.writes()
        );
    }
}

/// 共同回归 4:picker 清理失败 ⇒ 后续字段**没有执行**,并显式失败。
#[test]
fn picker_cleanup_failure_blocks_later_fields_for_every_agent() {
    // Claude / Kimi:模型字段失败后 picker 留在屏上。
    let mut claude = claude_tui().cleanup_ignored();
    let outcome = apply_to(
        "claude-code",
        &mut claude,
        &patch_of(Some("kaya/not-offered"), Some("xhigh"), Some("plan")),
    );
    assert_eq!(outcome.failed.len(), 3, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert_eq!(outcome.failed[1].field, RuntimeConfigField::Thinking);
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
    assert_eq!(outcome.failed[2].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[2].code, "agent_runtime_cleanup_failed");

    let mut kimi = kimi_tui().cleanup_ignored();
    let outcome = apply_to(
        "kimi-code",
        &mut kimi,
        &patch_of(Some("kaya/not-offered"), Some("max"), Some("never ask")),
    );
    assert_eq!(outcome.failed.len(), 3, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
    assert_eq!(outcome.failed[2].code, "agent_runtime_cleanup_failed");

    // Codex:思考字段的核验兜底会重开 `/model` picker(该版本 `/status` 不
    // 展示 reasoning)⇒ 核验失败后 picker 留在屏上 ⇒ 权限字段不执行。
    let mut codex = codex_full_tui()
        .without_status_reasoning()
        .cleanup_ignored();
    let outcome = apply_to(
        "codex",
        &mut codex,
        &patch_of(Some("kaya/live-b"), Some("high"), Some("read only")),
    );
    assert_eq!(outcome.failed.len(), 2, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Thinking);
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert_eq!(outcome.failed[1].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");

    // OpenCode:模型字段因标题漂移定位不到弹层 ⇒ 对话框留在屏上 ⇒ 后续
    // 字段不执行。
    let mut opencode = opencode_full_tui().cleanup_ignored();
    opencode.title_drift = Some("Select provider".into());
    let outcome = apply_styled_to(
        "opencode",
        &mut opencode,
        &patch_of(Some("kaya/live-b"), Some("low"), Some("plan")),
    );
    assert_eq!(outcome.failed.len(), 3, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
    assert_eq!(outcome.failed[2].code, "agent_runtime_cleanup_failed");
}

/// 共同回归 5:部分成功**仍是部分** —— 不伪报整批、不回滚已生效的字段。
#[test]
fn partial_field_success_stays_partial_for_every_agent() {
    // Claude / Kimi:当前 Permission 读不出来 ⇒ 权限字段失败,前两个字段
    // 照常生效。
    let mut claude = claude_tui();
    claude.status.permission = None;
    let outcome = apply_to(
        "claude-code",
        &mut claude,
        &patch_of(Some("kaya/deepseek-flash"), Some("xhigh"), Some("plan")),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model, RuntimeConfigField::Thinking],
        "{outcome:?}"
    );
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");

    let mut kimi = kimi_tui();
    kimi.status.permission = None;
    let outcome = apply_to(
        "kimi-code",
        &mut kimi,
        &patch_of(Some("kaya/kimi-for-coding"), Some("max"), Some("never ask")),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model, RuntimeConfigField::Thinking],
        "{outcome:?}"
    );
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");

    // Codex:`/status` 不展示权限段 + picker 里没有当前项标记 ⇒ 权限字段
    // 拿不到证据;模型与思考照常生效。
    let mut codex = codex_full_tui()
        .without_status_permissions()
        .no_current_marker();
    let outcome = apply_to(
        "codex",
        &mut codex,
        &patch_of(Some("kaya/live-b"), Some("high"), Some("read only")),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model, RuntimeConfigField::Thinking],
        "{outcome:?}"
    );
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");

    // OpenCode:Permission 循环里没有目标模式 ⇒ 字段级 unsupported;模型与
    // 思考照常生效。
    let mut opencode = opencode_full_tui();
    opencode.permission_cycle = vec!["build".into()];
    let outcome = apply_styled_to(
        "opencode",
        &mut opencode,
        &patch_of(Some("kaya/live-b"), Some("low"), Some("plan")),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model, RuntimeConfigField::Thinking],
        "{outcome:?}"
    );
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
}

/// 共同回归 6:一次字段变更**只**改那个字段,其余字段逐字不变;
/// 第二实例与全新默认实例不受影响。
#[test]
fn a_field_change_leaves_other_fields_and_other_instances_untouched() {
    for case in agent_field_cases() {
        let mut target = (case.build)();
        let before = target.status().clone();
        let outcome = target.apply(case.agent_id, &case.patch);
        assert_eq!(
            outcome.applied,
            vec![case.field],
            "{} {:?}: {outcome:?}",
            case.agent_id,
            case.field
        );
        let after = target.status();
        // 目标字段之外的两个字段必须**逐字不变**(不得顺手改别的档位)。
        for other in [
            RuntimeConfigField::Model,
            RuntimeConfigField::Thinking,
            RuntimeConfigField::Permission,
        ] {
            if other == case.field {
                continue;
            }
            let (before_value, after_value) = match other {
                RuntimeConfigField::Model => (&before.model, &after.model),
                RuntimeConfigField::Thinking => (&before.thinking, &after.thinking),
                RuntimeConfigField::Permission => (&before.permission, &after.permission),
            };
            assert_eq!(
                before_value, after_value,
                "{} {:?}: 不该动的字段 {other:?} 变了",
                case.agent_id, case.field
            );
        }
        // 第二实例与全新默认实例:零写入、状态不变(执行面只拿到目标会话,
        // 没有任何跨实例的副作用)。
        let second = (case.build)();
        let fresh = (case.build)();
        let second_before = second.status().clone();
        let fresh_before = fresh.status().clone();
        assert!(
            second.writes().is_empty(),
            "{}: 第二实例不得有写入",
            case.agent_id
        );
        assert!(
            fresh.writes().is_empty(),
            "{}: 全新实例不得有写入",
            case.agent_id
        );
        assert_eq!(second.status(), &second_before);
        assert_eq!(fresh.status(), &fresh_before);
    }
}

/// 共同回归 7:未知形态(标题 / 焦点标记对不上)⇒ fail closed:零提交、
/// 完整锚点绝不进未知输入框。
#[test]
fn unknown_picker_shape_fails_closed_for_every_agent() {
    // Claude:焦点标记换成另一个字形 ⇒ 焦点行定位不到。
    let mut claude = claude_tui().replace_command(
        "/model",
        FakePicker::session_only(
            "Select model",
            CLAUDE_MODEL_FOOTER,
            &["DeepSeek-offical (deepseek-flash)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Char('s'),
        )
        .numbered()
        .with_focus_marker("▸"),
    );
    let outcome = apply_to(
        "claude-code",
        &mut claude,
        &patch_of(Some("kaya/deepseek-flash"), None, None),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert_eq!(claude.commit_attempts, 0, "认不出焦点就不得提交");

    // Kimi:标题对不上 ⇒ 弹层定位不到。
    let mut kimi = kimi_tui().replace_command(
        "/model",
        FakePicker::session_only(
            "some other dialog",
            KIMI_MODEL_FOOTER,
            &["Kimi-code-0632 (kimi-for-coding)"],
            0,
            RuntimeConfigField::Model,
            RuntimeKey::Alt('s'),
        ),
    );
    let outcome = apply_to(
        "kimi-code",
        &mut kimi,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert_eq!(kimi.commit_attempts, 0, "认不出弹层就不得提交");

    // Codex:直参未被接受且状态 / 只读 picker 都无法证明生效 ⇒ verify_failed。
    let mut codex = codex_full_tui().ignore_commit();
    let outcome = apply_to(
        "codex",
        &mut codex,
        &patch_of(None, None, Some("read only")),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    assert_eq!(codex.commit_attempts, 0, "未核验就不得当成已提交");

    // OpenCode:对话框标题漂移 ⇒ 弹层定位不到,完整锚点绝不进输入框。
    let mut opencode = opencode_full_tui();
    opencode.title_drift = Some("Select provider".into());
    let outcome = apply_styled_to(
        "opencode",
        &mut opencode,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed[0].code, "agent_runtime_unsupported");
    assert_eq!(opencode.commit_attempts, 0, "认不出弹层就不得提交");
    assert!(
        !opencode
            .writes
            .iter()
            .any(|key| matches!(key, RuntimeKey::Text(text) if text.contains(OPENCODE_ANCHOR_B))),
        "完整锚点绝不进未知输入框:{:?}",
        opencode.writes
    );
}

/// 共同回归 8:**resize 之后的画面变了** —— 弹层的列区间整体平移,适配器
/// 必须从**新帧**里重新定位弹层与焦点行(沿用旧坐标会按到别的行上)。
#[test]
fn opencode_model_relocates_after_a_resize_shifts_the_dialog() {
    let mut session = opencode_full_tui().with_resize_col_offset(17);
    let outcome = apply_styled_to(
        "opencode",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "{outcome:?}"
    );
    assert_eq!(
        session.status.model.as_deref(),
        Some(OPENCODE_ANCHOR_B),
        "resize 后仍要落到目标行"
    );
}

/// 驱动层:样式帧按键**写后**复核身份 —— 那一帧不是证据,绝不提交。
///
/// **口径说明(不要夸大)**:这条锁的是**驱动层**的纪律(样式帧路径与纯文本
/// 路径**对称**)。它**不是**生产上「同 agent 换实例」实时闸的证明 ——
/// 生产的实时闸在**会话自己的读路径**里(每次读都实时复核当前身份,
/// 见 `agent_runtime_config_tauri::tests::production_read_path_refuses_a_
/// replaced_instance`);驱动层比较的 `instance_generation()` 是**执行前
/// 捕获的常量**,在生产里不会自己变。
///
/// 纯文本路径靠 `observe()` 里的同一道闸拦住;样式帧路径必须自己复核 ——
/// 否则读回来的帧可能来自**新实例**,拿它当焦点证据就等于往新实例里按
/// Enter。
#[test]
fn driver_refuses_a_style_frame_after_the_instance_changed() {
    let mut session = opencode_full_tui().swap_instance(1, "2:0");
    let outcome = apply_styled_to(
        "opencode",
        &mut session,
        &patch_of(Some("kaya/live-b"), None, None),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed[0].code, "agent_runtime_instance_changed");
    assert_eq!(session.commit_attempts, 0, "换代后绝不提交");
}

/// 共同回归 9:**画面变了**(resize / 重排 → 弹层整体下移一行)—— 适配器
/// 必须在**新帧**里重新定位标题与目标行。沿用旧行号会按到别的行上。
#[test]
fn plain_text_agents_relocate_after_the_frame_shifts() {
    // Claude：模型 picker 的目标在第 3 行、焦点在第 2 行 → 要按一次 ↓。
    // 按下 ↓ 的那一帧画面**整体下移一行**(resize / 重排)。
    let mut claude = claude_tui().with_row_shift_after(1);
    let outcome = apply_to(
        "claude-code",
        &mut claude,
        &patch_of(Some("kaya/kimi-code-0632"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "{outcome:?}"
    );
    assert_eq!(
        claude.status.model.as_deref(),
        Some("Kimi-code-0632 (k3-256k)"),
        "位移后仍要落到目标行"
    );

    // Kimi：模型 picker 的目标在第 2 行、焦点在第 1 行 → 按一次 ↓。
    let mut kimi = kimi_tui().with_row_shift_after(1);
    let outcome = apply_to(
        "kimi-code",
        &mut kimi,
        &patch_of(Some("kaya/kimi-for-coding"), None, None),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Model],
        "{outcome:?}"
    );
    assert_eq!(
        kimi.status.model.as_deref(),
        Some("Kimi-code-0632 (kimi-for-coding)"),
        "位移后仍要落到目标行"
    );

    // Codex：Permission picker 的目标在第 4 行、焦点在第 1 行 → 按三次 ↓。
    let mut codex = codex_full_tui().with_row_shift_after(1);
    let outcome = apply_to(
        "codex",
        &mut codex,
        &patch_of(None, None, Some("read only")),
    );
    assert_eq!(
        outcome.applied,
        vec![RuntimeConfigField::Permission],
        "{outcome:?}"
    );
    assert_eq!(
        codex.status.permission.as_deref(),
        Some(CODEX_PERMISSION_READ_ONLY_STATUS),
        "位移后仍要落到目标行"
    );
}

/// OpenCode 模型字段:**核验兜底重开的对话框必须登记** —— 关不掉时由
/// 字段收尾的清理负责,后面的字段不许执行。
///
/// 路径(刻意**不**走标题漂移):提交后**状态栏不变**(核验因此走 picker
/// 兜底)→ 重开 `/models` → Escape **关不掉**(提交被忽略的形态)⇒
/// 模型字段 `verify_failed`,后续字段 `cleanup_failed`。
///
/// 标题漂移那条路在**开 picker 之前**就失败了,证明不了「核验兜底重开
/// 的那个对话框」有没有被登记 —— 所以这里必须走「提交生效但状态栏不变」
/// 的路径。
///
/// 去掉 `set_picker_open(true)` 后本用例**必须失败**:弹层不会被登记 →
/// 字段收尾不清理 → 后续字段照常执行(thinking 字段会真的生效)。
#[test]
fn opencode_model_verification_picker_is_registered_for_cleanup() {
    // 提交被忽略 → 状态栏模型不变 → 核验走 picker 兜底。
    // Escape 关不掉对话框(核验兜底因此关不掉它)。
    let mut session = opencode_full_tui().cleanup_ignored();
    session.commit_effective = false;
    let outcome = apply_styled_to(
        "opencode",
        &mut session,
        &patch_of(Some("kaya/live-b"), Some("low"), Some("plan")),
    );
    assert!(outcome.applied.is_empty(), "{outcome:?}");
    assert_eq!(outcome.failed.len(), 3, "{outcome:?}");
    assert_eq!(outcome.failed[0].field, RuntimeConfigField::Model);
    assert_eq!(outcome.failed[0].code, "agent_runtime_verify_failed");
    // 重开的核验弹层**没被登记**的话,后面的字段会照常执行 —— 这里它们
    // 必须被 cleanup_failed 拦下(弹层还开着,不许往里打字)。
    assert_eq!(outcome.failed[1].field, RuntimeConfigField::Thinking);
    assert_eq!(outcome.failed[1].code, "agent_runtime_cleanup_failed");
    assert_eq!(outcome.failed[2].field, RuntimeConfigField::Permission);
    assert_eq!(outcome.failed[2].code, "agent_runtime_cleanup_failed");
}

// ============================================================================
// Task 6F:Kimi「/ 命令菜单」重绘后的新鲜帧闸(2026-11-11)
// ============================================================================
//
// 真机事实(run c859c47adb65,2026-11-11 11:51,同一 pane 的 PTY 日志):
//
// 1. 正文 `/model` 落地后,屏上先出现 **composer 回显**(旧帧);
// 2. TUI 随后把 **/ 命令菜单重绘**出来(新帧):菜单里 `→ model` 高亮,
//    `secondary-model` 没有高亮;
// 3. 驱动在旧帧上做的判断(「正文还在 → Enter 被吞了 → 重发」)与
//    **写闸的原帧比对**都会撞上旧帧:真机上前向字段就是在这里失败的
//    (`runtime_write_gate screen_changed_since_read`)。
//
// 回归要求:开 picker 的 Enter 必须基于**一帧新鲜画面**发出,且这一帧
// 同时证明「同一个 `/` 命令菜单」+「唯一高亮行就是目标命令」。

/// 真机帧(run c859c47adb65):正文落地后的**旧帧** —— composer 里是命令
/// 正文,命令菜单还没画出来。
const KIMI_COMMAND_ECHO_FRAME: &str = "\
 ╭────────────────────────────────────────────────╮
 │ > /model                                       │
 ╰────────────────────────────────────────────────╯
 isolated mock (live-a) thinking: high  ~
                               context: 0% (0/256k)
";

/// 真机帧(同一 run,同一 pane):命令菜单**重绘**后的**新帧**。
const KIMI_COMMAND_MENU_FRAME: &str = "\
 ╰────────────────────────────────────────────────╯
 │   → model            Switch LLM model          │
 │     secondary-model  Configure the             │
 │                      secondary model for…      │
 isolated mock (live-a) thinking: high  ~
                               context: 0% (0/256k)
";

/// 命令菜单的**过渡帧**(实测:菜单是分几帧画出来的 —— 第一帧已经有高亮,
/// 但画面还没画完)。
///
/// 这一帧**能**证明菜单(唯一 `→ model`),但它**不是**最终画面:真机上
/// TUI 随后把它补完,此刻拿它提交会被写闸按「屏幕已变」拒掉
/// (`screen_changed_since_read`)。
const KIMI_COMMAND_MENU_TRANSITION_FRAME: &str = "\
 │   → model            Switch LLM model          │
";

/// 菜单补完后的画面**丢掉了**菜单证明(高亮跑到别的命令上)——
/// 沉降后拿它提交 = 盲发,必须零 Enter。
const KIMI_COMMAND_MENU_PROOF_LOST_FRAME: &str = "\
 │   → effort           Switch thinking effort     │
";

/// 真机帧(成功 run d7a84bd4b0c4 的同一 pane):命令菜单被 Enter 选中后,
/// 原生 `/model` picker 打开(52 列窄终端 → 页脚被截断,下界是分隔线)。
const KIMI_MODEL_PICKER_FRAME: &str = "\
 ──────────────────────────────────────────────────
  Select a model  (type to search)
  Tab toggle provider · ↑↓ navigate · Enter sele...

   All   kaya-switch

   ❯ isolated mock (live-a)  kaya-switch ← current
     isolated mock (live-b)  kaya-switch

  Thinking  (←→ to switch)
     Off      Low      Medium    [ High ]    Xhi...

 ──────────────────────────────────────────────────
 isolated mock (live-a) thinking: high  ~
                               context: 0% (0/256k)
";

/// 一次读屏的结局(生产语义的三种形态)。
#[derive(Debug, Clone)]
enum ReadOutcome {
    /// 交付**当前**屏(生产语义:画面变了才交付一帧)。
    Deliver,
    /// 被「饿死」:一步之内没交付任何帧(真机:身份观察吃光了单步窗口)。
    Starved,
    /// TUI 把命令菜单**重绘**出来(旧帧 → 新帧),随后交付当前屏。
    Redraw,
    /// 交付菜单的**过渡帧**,并让 TUI 随后**自发**把菜单补完
    /// (实测:菜单是分几帧画出来的;补完发生在「读」与「写」之间)。
    Transition,
}

/// 真机形状的假会话:命令正文落地后命令菜单**重绘**(旧帧 → 新帧)。
///
/// 忠实生产的四点:
/// - 读屏**只在画面变了**时交付一帧(生产语义);
/// - 写闸按「屏幕自上次**成功**读以来变了没有」拒写(生产语义:
///   `screen_changed_since_read`)—— 基于**旧帧**的提交会被它挡住;
/// - 正文写入后屏上先出现 composer 回显,命令菜单随后重绘;
/// - 读可以被饿死(真机:身份观察吃光单步窗口)。
struct KimiCommandMenuSession {
    /// 当前屏。
    screen: String,
    /// 驱动上次**成功**读到的屏(写闸的原帧)。
    last_read: String,
    writes: Vec<RuntimeKey>,
    /// 每次写入时**驱动上次读到的帧**(写前最后证据)—— 用来断言
    /// 「这一键是基于哪一帧发的」。
    writes_with_evidence: Vec<(RuntimeKey, String)>,
    /// 读屏脚本(按顺序);用完 → 「画面没变」(None)。
    script: std::collections::VecDeque<ReadOutcome>,
    /// 命令菜单重绘后被高亮的命令(默认 `model`)。
    highlighted_command: String,
    /// 命令菜单是否出现(false = 菜单始终没画出来)。
    menu_appears: bool,
    /// TUI **自发**补完菜单时画出的画面(在「读」与「写」之间落地)。
    pending_finalize: Option<String>,
    /// 补完后画出的画面(默认真实帧的最终菜单帧)。
    finalize_frame: String,
}

impl KimiCommandMenuSession {
    fn new(script: Vec<ReadOutcome>) -> Self {
        Self {
            screen: KIMI_COMMAND_ECHO_FRAME.replace("/model", ""),
            last_read: KIMI_COMMAND_ECHO_FRAME.replace("/model", ""),
            writes: Vec::new(),
            writes_with_evidence: Vec::new(),
            script: script.into_iter().collect(),
            highlighted_command: "model".to_string(),
            menu_appears: true,
            pending_finalize: None,
            finalize_frame: KIMI_COMMAND_MENU_FRAME.to_string(),
        }
    }

    /// TUI 补完菜单时画出的画面(默认:真实帧的最终菜单帧)。
    fn with_finalize(mut self, frame: &str) -> Self {
        self.finalize_frame = frame.to_string();
        self
    }

    /// 菜单里高亮的**不是**目标命令(歧义 / 别的命令被选中)。
    fn highlight_other(mut self) -> Self {
        self.highlighted_command = "effort".to_string();
        self
    }

    /// 命令菜单始终没画出来。
    fn without_menu(mut self) -> Self {
        self.menu_appears = false;
        self
    }

    fn menu_frame(&self) -> String {
        KIMI_COMMAND_MENU_FRAME.replace("→ model", &format!("→ {}", self.highlighted_command))
    }

    /// 菜单的过渡帧(已经有高亮,但还没画完)。
    fn transition_frame(&self) -> String {
        KIMI_COMMAND_MENU_TRANSITION_FRAME
            .replace("→ model", &format!("→ {}", self.highlighted_command))
    }

    /// 落地 TUI 自发补完的画面(只发生一次)。
    fn apply_pending_finalize(&mut self) {
        if let Some(frame) = self.pending_finalize.take() {
            self.screen = frame;
        }
    }
}

impl RuntimeSession for KimiCommandMenuSession {
    fn agent_id(&self) -> &str {
        "kimi-code"
    }

    fn state(&self) -> RuntimeSessionState {
        RuntimeSessionState::Idle
    }

    fn read_screen(&mut self) -> Result<String, String> {
        Ok(self.screen.clone())
    }

    fn read_screen_within(&mut self, _timeout: Duration) -> Result<Option<String>, String> {
        // TUI 自发补完菜单(发生在「读」与「写」之间 —— 真机上正是这个
        // 时机把过渡帧变成最终帧)。
        self.apply_pending_finalize();
        let outcome = self.script.pop_front().unwrap_or(ReadOutcome::Deliver);
        match outcome {
            ReadOutcome::Starved => Ok(None),
            ReadOutcome::Redraw => {
                if self.menu_appears {
                    self.screen = self.menu_frame();
                }
                if self.screen != self.last_read {
                    self.last_read = self.screen.clone();
                    return Ok(Some(self.screen.clone()));
                }
                Ok(None)
            }
            ReadOutcome::Transition => {
                if self.menu_appears {
                    self.screen = self.transition_frame();
                    self.pending_finalize = Some(self.finalize_frame.clone());
                }
                if self.screen != self.last_read {
                    self.last_read = self.screen.clone();
                    return Ok(Some(self.screen.clone()));
                }
                Ok(None)
            }
            ReadOutcome::Deliver => {
                if self.screen != self.last_read {
                    self.last_read = self.screen.clone();
                    return Ok(Some(self.screen.clone()));
                }
                Ok(None)
            }
        }
    }

    fn write_key(&mut self, key: RuntimeKey) -> Result<(), String> {
        // TUI 自发补完菜单(读与写之间)。
        self.apply_pending_finalize();
        // 写闸:屏幕自上次**成功**读以来变了 → 拒写(生产语义:
        // `screen_changed_since_read`)。基于**旧帧**的提交到这里就被挡下。
        if self.screen != self.last_read {
            return Err("screen_changed_since_read".to_string());
        }
        self.writes.push(key.clone());
        self.writes_with_evidence
            .push((key.clone(), self.last_read.clone()));
        match key {
            RuntimeKey::Text(text) => {
                // TUI 回显正文 → 旧帧(composer 里是命令正文)。
                self.screen = KIMI_COMMAND_ECHO_FRAME.replace("/model", &text);
            }
            RuntimeKey::Enter => {
                // 菜单被选中 → 原生 picker 打开。
                self.screen = KIMI_MODEL_PICKER_FRAME.to_string();
            }
            _ => {}
        }
        Ok(())
    }

    fn verified_status(&mut self) -> Result<AgentUiStatus, String> {
        Ok(AgentUiStatus::default())
    }

    fn instance_generation(&self) -> String {
        "1:0".to_string()
    }

    fn model_target(&mut self, _alias: &str) -> Result<Option<ModelTarget>, String> {
        Ok(None)
    }
}

/// 真机形状的回归:正文落地后的**第一次**读被饿死(真机:身份观察吃光了
/// 单步窗口),命令菜单在第二次读时才重绘出来。
///
/// 修复前:正文写完后驱动**必须**在写后那一读拿到一帧,读不到就直接
/// 失败(`driver_step_no_change`)→ 字段恒失败,Enter 永远发不出去。
///
/// 修复后:驱动**重新取一帧**,证明「同一个 `/` 命令菜单」+「唯一高亮行
/// 就是 `model`」,再基于**那一帧**发**一次** Enter。
#[test]
fn open_picker_sends_the_enter_on_a_fresh_command_menu_frame() {
    let mut session = KimiCommandMenuSession::new(vec![
        // 第一次读被饿死(真机形态)。
        ReadOutcome::Starved,
        // 命令菜单重绘出来。
        ReadOutcome::Redraw,
        // Enter 之后:原生 picker 打开。
        ReadOutcome::Deliver,
    ]);
    let mut driver = Driver::new(&mut session, "kimi-code");
    let screen = driver
        .open_picker(
            &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
            &["Select a model"],
            &["Esc cancel"],
            &["❯"],
            true,
            Some(&super::kimi::COMMAND_MENU),
        )
        .expect("命令菜单重绘后必须能取到一帧证明菜单并发出 Enter");
    assert!(
        screen.contains("Select a model"),
        "必须拿到原生 picker 帧: {screen}"
    );
    // 正文**只发一次**、Enter **只发一次**。
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Text(_)))
            .count(),
        1,
        "正文不得重复发送: {:?}",
        session.writes
    );
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Enter))
            .count(),
        1,
        "Enter 只能发一次: {:?}",
        session.writes
    );
}

/// 命令菜单是**分几帧**画出来的:第一帧(过渡帧)已经有唯一高亮,TUI 随后
/// 把它补完 —— 真机上正是这个补完把「过渡帧」变成「最终帧」。
///
/// 旧路径在「正文 → Enter」之间有 `settle()` 等画面落定;命令菜单形态
/// 若**不等**就发 Enter,写闸会比对「屏幕自上次成功读以来变了没有」→
/// 过渡帧 ≠ 当前屏 → **拒写**(`screen_changed_since_read`)→ 字段
/// `verify_failed` —— 正是本任务要消灭的失败,只是换了位置。
///
/// 修复后:Enter 必须基于**沉降后**那一帧(最终帧)发出。
#[test]
fn open_picker_settles_the_command_menu_before_sending_the_enter() {
    let mut session = KimiCommandMenuSession::new(vec![
        // 第一次读被饿死(真机形态)。
        ReadOutcome::Starved,
        // 菜单的**过渡帧**(已经有唯一高亮,但还没画完)。
        ReadOutcome::Transition,
        // 沉降时拿到 TUI 补完后的最终帧。
        ReadOutcome::Deliver,
        ReadOutcome::Deliver,
    ]);
    let mut driver = Driver::new(&mut session, "kimi-code");
    let screen = driver
        .open_picker(
            &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
            &["Select a model"],
            &["Esc cancel"],
            &["❯"],
            true,
            Some(&super::kimi::COMMAND_MENU),
        )
        .expect("沉降后必须能基于最终帧发出 Enter");
    assert!(
        screen.contains("Select a model"),
        "必须拿到原生 picker 帧: {screen}"
    );
    // 正文**只发一次**、Enter **只发一次**。
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Text(_)))
            .count(),
        1,
        "正文不得重复发送: {:?}",
        session.writes
    );
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Enter))
            .count(),
        1,
        "Enter 只能发一次: {:?}",
        session.writes
    );
    // **最终证据**:Enter 必须基于**沉降后**那一帧发出 —— 不是过渡帧
    // (过渡帧会被写闸按「屏幕已变」拒掉)。
    let enter_evidence = session
        .writes_with_evidence
        .iter()
        .find(|(key, _)| matches!(key, RuntimeKey::Enter))
        .map(|(_, frame)| frame.clone())
        .expect("Enter 已发送");
    assert_eq!(
        enter_evidence, KIMI_COMMAND_MENU_FRAME,
        "Enter 必须基于沉降后的最终菜单帧发出"
    );
}

/// 沉降后那一帧**证明不了**菜单(高亮跑到别的命令上)→ **零 Enter**。
///
/// 沉降后的帧才是最终用于 Enter 的证据:它必须**独立**证明菜单 ——
/// 证明不了就 fail closed(不得拿前一帧的证明「借」许可)。
#[test]
fn open_picker_does_not_send_the_enter_when_the_settled_frame_loses_the_proof() {
    let mut session = KimiCommandMenuSession::new(vec![
        ReadOutcome::Starved,
        ReadOutcome::Transition,
        ReadOutcome::Deliver,
        ReadOutcome::Deliver,
    ])
    .with_finalize(KIMI_COMMAND_MENU_PROOF_LOST_FRAME);
    let mut driver = Driver::new(&mut session, "kimi-code");
    let result = driver.open_picker(
        &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
        &["Select a model"],
        &["Esc cancel"],
        &["❯"],
        true,
        Some(&super::kimi::COMMAND_MENU),
    );
    assert!(result.is_err(), "沉降后证明不了菜单必须失败: {result:?}");
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Enter))
            .count(),
        0,
        "沉降后证明不了菜单时不得发 Enter: {:?}",
        session.writes
    );
}

/// 命令菜单**始终没画出来** → 不得发 Enter(fail closed)。
///
/// 「证明不了就不发」是硬要求:发出去的 Enter 会打在 composer 上,把
/// 命令正文提交成一条消息。
#[test]
fn open_picker_does_not_send_the_enter_without_a_command_menu_proof() {
    let mut session = KimiCommandMenuSession::new(vec![
        ReadOutcome::Starved,
        ReadOutcome::Deliver,
        ReadOutcome::Deliver,
        ReadOutcome::Deliver,
    ])
    .without_menu();
    let mut driver = Driver::new(&mut session, "kimi-code");
    let result = driver.open_picker(
        &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
        &["Select a model"],
        &["Esc cancel"],
        &["❯"],
        true,
        Some(&super::kimi::COMMAND_MENU),
    );
    assert!(result.is_err(), "菜单证明不了必须失败: {result:?}");
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Enter))
            .count(),
        0,
        "证明不了菜单时不得发 Enter: {:?}",
        session.writes
    );
}

/// 命令菜单里高亮的**不是**目标命令 → 不得发 Enter(唯一高亮闸)。
#[test]
fn open_picker_does_not_send_the_enter_when_another_command_is_highlighted() {
    let mut session = KimiCommandMenuSession::new(vec![
        ReadOutcome::Starved,
        ReadOutcome::Redraw,
        ReadOutcome::Deliver,
    ])
    .highlight_other();
    let mut driver = Driver::new(&mut session, "kimi-code");
    let result = driver.open_picker(
        &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
        &["Select a model"],
        &["Esc cancel"],
        &["❯"],
        true,
        Some(&super::kimi::COMMAND_MENU),
    );
    assert!(result.is_err(), "高亮在别的命令上必须失败: {result:?}");
    assert_eq!(
        session
            .writes
            .iter()
            .filter(|key| matches!(key, RuntimeKey::Enter))
            .count(),
        0,
        "高亮不在目标命令上时不得发 Enter: {:?}",
        session.writes
    );
}
