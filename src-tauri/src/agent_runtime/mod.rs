//! 运行中 Agent 实例级运行时配置 —— 执行侧(2026-10-29,spec
//! docs/superpowers/specs/2026-10-29-agent-runtime-config-design.md §6):
//! 写入前硬门槛、每 pane 单飞、四家原生适配器与固定错误码。
//!
//! 契约类型(补丁 / 字段 / 结果 / per-agent 枚举)在
//! `kaya_core::agents::runtime_config`,本模块只放「执行」:
//!
//! - [`RuntimeSession`] —— 会话抽象(agent 身份 / 状态 / 画面 / 按键 /
//!   已验证状态),让门槛与测试都不需要真实 PTY;
//! - [`execute_runtime_patch`] —— 写入前硬门槛 + 适配器派发;
//! - [`RuntimeExecutions`] —— 每 pane 单飞(同一 tab 至多一个在途执行);
//! - [`Driver`] —— 有界步骤驱动(32 步 / 单步 2s / 单字段 30s),
//!   四家原生适配器共用。
//!
//! **硬门槛先于一切写入**:非 idle / waiting / 前台身份不符 / 死 PTY /
//! 同 pane 重复执行这五种情形一律零写入(不按键、不改画面、不碰全局
//! 配置)。前端 idle 事件只是提示,写入授权只在这里产生。
//!
//! **模型字段 fail-closed**(2026-10-30 最终评审 IMPORTANT 2 的补漏):
//! 目录(本机模型库)解析失败 —— 库读不到 / 库损坏 / 别名不在库里 ——
//! 一律字段级 `agent_runtime_unsupported` 且**零写入**(连 picker 都不
//! 开)。绝不退回「按 slug / 完整别名模糊匹配」的旧口径:那会命中**另一个
//! provider** 的同名模型行,把模型切错。`Ok(None)`(旧口径)**只**供显式的
//! legacy / test / live 会话。
//!
//! **解析成功时也只用完整行锚点**:候选 = 自定义显示名(若有)+
//! 「provider 名 (模型 id)」。**裸 model id / slug / 完整别名不是候选**
//! —— 它们不带 provider 维度,会唯一命中**另一个 provider** 的同名模型行;
//! 完整锚点定位不到或不唯一 → `unsupported`,**不得猜测**。
//!
//! **原生适配器只做「当前会话」**:Claude 的模型 / 思考档位走 picker 的
//! session-only `s`(绝不按会写默认值的 Enter),四家都不改全局配置、不
//! 重启、不 `/reload`;某版本缺控件 → 字段级 `agent_runtime_unsupported`。

// 生产消费方在 Task 4(命令壳);在此之前只有测试用得到 ——
// 非 test 构建不报 dead_code(同 `secret_tauri.rs` 的接口先立纪律)。
#![cfg_attr(not(test), allow(dead_code))]

pub(crate) mod claude;
pub(crate) mod codex;
mod kimi;
#[cfg(test)]
mod live;
pub(crate) mod opencode;
pub(crate) use opencode::owned_model_picker_frame as owned_opencode_model_picker_frame;

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kaya_core::agents::runtime_config::{
    normalize_runtime_patch, ModelTarget, RuntimeConfigField, RuntimeConfigOutcome,
    RuntimeConfigPatch, RuntimeFieldFailure, RUNTIME_ERR_BUSY, RUNTIME_ERR_CLEANUP_FAILED,
    RUNTIME_ERR_INSTANCE_CHANGED, RUNTIME_ERR_NOT_IDLE, RUNTIME_ERR_UNSUPPORTED,
    RUNTIME_ERR_VERIFY_FAILED, RUNTIME_ERR_WAITING,
};
use kaya_core::pty::interaction_watch::AgentUiStatus;
use kaya_core::pty::screen::StyledRuntimeScreen;

/// **实例没了 / 被换**的错误前缀(2026-10-30,Task 4 fix round 3)。
///
/// 与 [`RUNTIME_SESSION_ERR_UNAVAILABLE`] 一样是**会话侧**的内部标记:
/// 驱动据此把「实例没了 / 被换」与「瞬时不可用」分开 —— 前者要报
/// `agent_runtime_instance_changed`(旧意图作废),后者才是可重试的
/// `agent_runtime_verify_failed`。
pub(crate) const RUNTIME_SESSION_ERR_GONE: &str = "runtime_session_gone:";

/// **瞬时**不可用的错误前缀(2026-10-30,Task 4 fix round 1)。
///
/// 真实会话读画面时区分两种失败:
/// - **pane 真没了**(tab 不存在 / PTY 已关)→ 实例已换,旧意图作废;
/// - **瞬时不可用**(锁超时 / 渲染超时 / 画面这一刻读不到)→ **可重试**,
///   绝不能报 `instance_changed`(那会让前端把用户的待生效意图整条丢掉)。
///
/// 带此前缀的错误在写入前闸里被映射成 `agent_runtime_verify_failed`
/// (可见错误、用户可重试)。
pub(crate) const RUNTIME_SESSION_ERR_UNAVAILABLE: &str = "runtime_session_unavailable:";

/// 会话错误的分类:
/// - **瞬时不可用**(`runtime_session_unavailable:`)→ `verify_failed`
///   (可重试 —— 画面这一刻读不到,不是实例没了);
/// - **实例没了 / 被换**(`runtime_session_gone:` 或
///   `agent_runtime_instance_changed`)→ `instance_changed`(旧意图作废,
///   继续往新实例里写就是错的);
/// - 明确不支持(`agent_runtime_unsupported`)→ `unsupported`；
/// - 其余(状态栏读不到、写入失败…)→ `verify_failed`(核验/写入没成功,
///   可重试)。
pub(crate) fn classify_session_error(err: &str) -> FieldError {
    if err.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) {
        FieldError::verify_failed()
    } else if err.starts_with(RUNTIME_SESSION_ERR_GONE) || err == RUNTIME_ERR_INSTANCE_CHANGED {
        FieldError::instance_changed()
    } else if err == RUNTIME_ERR_UNSUPPORTED {
        FieldError::unsupported()
    } else {
        FieldError::verify_failed()
    }
}

/// 会话状态(watcher 语义对齐:Idle = 可写;Busy / Waiting = 不可写)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeSessionState {
    /// 空闲待输入 —— 唯一允许写入的状态。
    Idle,
    /// 正在工作。
    Busy,
    /// 等待用户决策(选择器 / 确认菜单在屏上)。
    Waiting,
    /// 会话已退出(实例不在了)。
    Exited,
}

/// 适配器可发送的结构化按键 —— 不是任意字节流。
///
/// 前端永远不接触它(spec §9:后端只接收结构化模型别名 / 思考档位 /
/// Permission 枚举),按键由后端适配器按原生 TUI 语义决定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeKey {
    /// 提交一段文本(例如 picker 过滤词 / slash 命令)。
    Text(String),
    /// 单字符按键。
    Char(char),
    Enter,
    Escape,
    Tab,
    /// Shift+Tab(上一步 / 切换模式)。
    BackTab,
    Up,
    Down,
    /// 左方向键(Claude `/effort` slider 调档)。
    Left,
    /// 右方向键(Claude `/effort` slider 调档)。
    Right,
    /// Ctrl + 字母(OpenCode 变体循环 = Ctrl+T)。
    Ctrl(char),
    /// Alt + 字母(Kimi picker 的「仅当前会话」= Alt+S)。
    Alt(char),
}

/// 结构化按键 → PTY 字节序列(与用户在终端敲的键等价)。
///
/// raw 模式下 Enter 是 CR(0x0D);Shift+Tab 是 `ESC [ Z`;Ctrl+字母是
/// 控制位;Alt+字母是 `ESC` + 字母(实测 Kimi 的「仅当前会话」是 Alt+S)。
pub(crate) fn encode_runtime_key(key: &RuntimeKey) -> Vec<u8> {
    match key {
        RuntimeKey::Text(text) => text.as_bytes().to_vec(),
        RuntimeKey::Char(c) => {
            let mut buf = [0u8; 4];
            c.encode_utf8(&mut buf).as_bytes().to_vec()
        }
        RuntimeKey::Enter => vec![b'\r'],
        RuntimeKey::Escape => vec![0x1b],
        RuntimeKey::Tab => vec![b'\t'],
        RuntimeKey::BackTab => vec![0x1b, b'[', b'Z'],
        RuntimeKey::Up => vec![0x1b, b'[', b'A'],
        RuntimeKey::Down => vec![0x1b, b'[', b'B'],
        RuntimeKey::Left => vec![0x1b, b'[', b'D'],
        RuntimeKey::Right => vec![0x1b, b'[', b'C'],
        RuntimeKey::Ctrl(c) => {
            let upper = c.to_ascii_uppercase();
            vec![(upper as u8) & 0x1f]
        }
        RuntimeKey::Alt(c) => {
            let mut buf = [0u8; 4];
            let mut out = vec![0x1b];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            out
        }
    }
}

/// 运行时会话抽象:执行门槛与单元测试都不需要真实 PTY。
///
/// `state()` 是 spec §6.1 第 3/4 道闸(「当前画面符合 idle 判定」+
/// 「没有 waiting 菜单 / 选择器」)的**合并裁决** —— 真实 session(Task 4)
/// 必须在写入互斥内**重采当前画面**再给出这个裁决,不得复用陈旧的
/// watcher 缓存;否则前端的一次 idle 提示就能换来一次盲写。
pub trait RuntimeSession {
    /// 当前前台 agent 身份(watcher 观察到的那一个)。
    fn agent_id(&self) -> &str;
    /// 当前会话状态。
    fn state(&self) -> RuntimeSessionState;

    /// 最近一次 `read_screen_within` 返回 `Ok(None)` 时,是否由**瞬时不可用 /
    /// 身份观察等待耗尽**造成(而不是画面真的没有变化)。
    ///
    /// 默认 `false`:假会话与不关心的实现保持既有「None = 没变化」语义。
    /// 生产会话在**每次读取开始时清零**,只有上面两类瞬时耗尽的 `Ok(None)`
    /// 才置位 —— 这样调用方(如列表滚动边界判定)能把「现场暂时读不到」与
    /// 「真的到列表底」分开,不会把前者误报成数据层结论。
    fn last_read_transient(&self) -> bool {
        false
    }
    /// 读当前画面(选择器导航要逐步复核画面,不许盲按)。
    fn read_screen(&mut self) -> Result<String, String>;
    /// 发送一个结构化按键。
    fn write_key(&mut self, key: RuntimeKey) -> Result<(), String>;
    /// 读回已验证的运行时状态(状态栏 / picker 证据)。
    fn verified_status(&mut self) -> Result<AgentUiStatus, String>;

    /// 当前实例的**代号**(进程 / 会话代际)。
    ///
    /// `agent_id` 只区分「哪种 agent」,**区分不了同一种 agent 的两个实例**
    /// —— 前台 Claude Code 退出、另一个 Claude Code 顶上,agent_id 不变但
    /// 实例已经换了。执行器据此在每次写入与核验前复核「还是不是同一个
    /// 实例」,旧意图绝不写进新实例(spec §6.1 闸 2 的延伸)。
    ///
    /// Task 4 把它映射到真实的进程 / 会话代际;每次实例替换必须换值。
    ///
    /// **不透明字符串**(2026-10-30 最终评审 CRITICAL 1):代号的内部
    /// 结构由实现决定,调用方**只做逐字比对**。刻意不是数字 ——
    /// 数字形态在真实系统上要么溢出 u64、要么超出 JS 安全整数范围
    /// (经 IPC 往返被四舍五入 → 假「实例已换」)。
    fn instance_generation(&self) -> String;

    /// 把**网关别名**解析回目录里的模型目标(2026-10-30 最终评审
    /// IMPORTANT 2)。
    ///
    /// 别名 ≠ 模型 id:slug 可能带 provider / 冲突后缀
    /// (`deepseek-v4` → `deepseek-v4-2`),同一模型 id 还可能跨 provider
    /// 重名 —— 只按别名找 picker 行会**找不到**或**有歧义**。
    ///
    /// 三态(生产必须 fail-closed):
    /// - `Ok(Some(target))` —— 目录里有权威事实(provider × model 两维);
    /// - `Ok(None)` —— **显式声明「本会话没有目录」**的 legacy / test /
    ///   live 会话:调用方才可退回「按别名候选找行」的旧口径;
    /// - `Err(_)` —— **解析失败**(库读不到 / 库损坏 / 别名不在库里):
    ///   调用方必须字段级 `agent_runtime_unsupported`(**零写入**),
    ///   **绝不**退回旧口径 —— 旧口径会凭 slug 命中**另一个 provider** 的
    ///   同名模型行,把模型切错。
    ///
    /// 本方法**没有默认实现**:每个实现必须显式选择上面三态之一 ——
    /// 防止未来的生产实现无意继承「没有目录 → 降级」的旧行为。
    fn model_target(&mut self, alias: &str) -> Result<Option<ModelTarget>, String>;

    /// 当前模型明确声明的思考 variants；`observed_model` 必须来自新鲜状态栏。
    /// `Ok(None)` 表示没有可核验的集合，调用方不得据此发送首次切换。
    fn thinking_efforts(
        &mut self,
        _observed_model: Option<&str>,
    ) -> Result<Option<Vec<String>>, String> {
        Ok(None)
    }

    /// 会话侧的单调时钟(默认进程单调钟)。
    ///
    /// 假 session 用它推进**虚拟时间**,让「单字段 30s 上限」这类时限
    /// 断言是确定性的(不依赖墙钟快慢)。
    fn monotonic_now(&self) -> Instant {
        Instant::now()
    }

    /// 请求的绝对期限，包含取写域等待；独立测试/旧适配器由Driver补45s。
    fn execution_deadline(&self) -> Option<Instant> {
        None
    }

    /// 生产会话的阻塞操作同样受当前字段/请求中更早的期限约束。
    fn constrain_operations_until(&mut self, _deadline: Instant) {}

    /// 原生picker关闭证明同步到写域，保护配置失败后排队的用户输入。
    fn set_native_picker(&mut self, _open: bool) {}
    /// 当前原生适配器正在打开的精确 picker 锚点；仅用于本次持域输入归属。
    fn declare_native_picker(&mut self, _evidence: &[&'static str], _footer: &[&'static str]) {}
    fn confirm_native_picker_closed(&mut self, _screen: &str) {
        self.set_native_picker(false);
    }

    /// 在 `timeout` 内等画面更新并读回最新画面。
    ///
    /// 返回 `Ok(None)` = 超时内没有观察到新画面(单步超时,适配器据此
    /// 放弃当前步骤而不是继续盲按)。默认实现立即读一次 —— fake session
    /// 与旧实现零改动;真实 session(Task 4)覆写它来落地「单步等待上限
    /// 2s」。
    fn read_screen_within(&mut self, timeout: Duration) -> Result<Option<String>, String> {
        let _ = timeout;
        self.read_screen().map(Some)
    }

    /// 读一份**样式帧**:正文 + 逐格背景 + resize 代际(**同一次采样**)。
    ///
    /// 默认实现**不支持样式**(`Ok(None)`)。只有真实生产会话与显式的
    /// 测试 fake 能提供。
    ///
    /// 为什么需要它:OpenCode 的 `/models` 对话框把行焦点渲染成**背景
    /// 色** —— 纯文本画面里既没有焦点标记,也没有「当前模型」以外的
    /// 焦点线索,没法证明 Enter 会落在哪一行。没有样式帧 ⇒ 该 picker
    /// 一律零提交(fail closed)。
    ///
    /// 正文与样式必须来自同一次采样:拼装出来的「正文 + 样式」指向不同
    /// 的渲染时刻,焦点证据就成了假证据。
    fn read_styled_screen(&mut self) -> Result<Option<StyledRuntimeScreen>, String> {
        Ok(None)
    }

    /// 在 `timeout` 内等**样式帧**更新并读回最新一帧。
    ///
    /// `Ok(None)` = 时限内样式帧没有变化(单步超时)。默认实现 = 一次读
    /// (与 [`RuntimeSession::read_styled_screen`] 同语义)。
    ///
    /// 单独存在而不是复用 `read_screen_within`:纯文本画面在**焦点移动**
    /// 时可能**一个字都不变**(焦点只是背景色)—— 用文本变化判「这一帧
    /// 是不是新的」会把「焦点移到了别的行」误判成超时。
    fn read_styled_screen_within(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<StyledRuntimeScreen>, String> {
        let _ = timeout;
        self.read_styled_screen()
    }
}

/// 原生适配器:把结构化目标值翻译成该 agent 的原生按键序列,并逐字段
/// 核验是否真的生效。
pub trait RuntimeAdapter {
    /// 该适配器负责的 agent id。
    fn agent_id(&self) -> &str;
    /// 执行一次补丁(硬门槛已过)。返回逐字段结果。
    fn apply(
        &mut self,
        session: &mut dyn RuntimeSession,
        patch: &RuntimeConfigPatch,
    ) -> Result<RuntimeConfigOutcome, String>;
}

/// agent id → 适配器。
///
/// 四家原生实现各自声明「哪些字段有会话级控制面」:缺控件的字段返回
/// 字段级 `agent_runtime_unsupported`(不是整批报错 —— 前端要能分别
/// 重试未生效的字段)。
pub fn adapter_for(agent_id: &str) -> Option<Box<dyn RuntimeAdapter>> {
    match agent_id {
        "claude-code" => Some(Box::new(claude::ClaudeAdapter)),
        "kimi-code" => Some(Box::new(kimi::KimiAdapter)),
        "opencode" => Some(Box::new(opencode::OpencodeAdapter)),
        "codex" => Some(Box::new(codex::CodexAdapter)),
        _ => None,
    }
}

/// 写入前硬门槛 + 适配器派发(spec §6.1 的五道闸)。
///
/// 闸序刻意如此 —— 身份 → 值 → 状态 → 存活:身份最先(实例一换,旧意图
/// 就作废了,后面的值校验没必要做);值校验是纯函数、零副作用;状态闸最
/// 便宜;存活闸最后(读画面略贵)。**任何一道闸不过都在任何写入之前
/// 返回,故失败路径零写入。**
///
/// - 身份不符(spec 闸 2)/ 实例已退出 / 死 PTY(spec 闸 1)→
///   `agent_runtime_instance_changed`(旧意图作废,不得写进新实例);
/// - 值非法(长度 / 字符集 / 不在该 agent 的声明枚举内,spec §9)→
///   `agent_runtime_invalid_value:<field>`;
/// - 非空闲(spec 闸 3)→ `agent_runtime_not_idle`;等待决策(spec 闸 4)→
///   `agent_runtime_waiting`。
///
/// 每 pane 单飞(spec 闸 5)不在本函数内(见 [`RuntimeExecutions::execute`]):
/// 它是跨调用的在途状态,不是本次调用的属性。
pub fn execute_runtime_patch(
    session: &mut dyn RuntimeSession,
    expected_agent_id: &str,
    patch: &RuntimeConfigPatch,
) -> Result<RuntimeConfigOutcome, String> {
    // spec 闸 2(身份):前台还是调用方指定的那个 agent 吗?换人 / 退出后
    // 旧意图必须作废,不得写进新实例(spec §8)。
    let actual = session.agent_id().to_string();
    if actual != expected_agent_id {
        return Err(RUNTIME_ERR_INSTANCE_CHANGED.to_string());
    }
    // 值(§9):未知 agent / 非法值 fail-closed(归一后的目标值才可执行)。
    let patch = normalize_runtime_patch(&actual, patch)?;
    // spec 闸 3 + 闸 4(状态):只有 idle 可写;等待决策 / 已退出都不可写。
    match session.state() {
        RuntimeSessionState::Idle => {}
        RuntimeSessionState::Busy => return Err(RUNTIME_ERR_NOT_IDLE.to_string()),
        RuntimeSessionState::Waiting => return Err(RUNTIME_ERR_WAITING.to_string()),
        RuntimeSessionState::Exited => return Err(RUNTIME_ERR_INSTANCE_CHANGED.to_string()),
    }
    // spec 闸 1(存活):画面读不出来 = PTY 已关,实例已经不在了。
    // 放在状态闸之后(状态闸更便宜),但仍在任何写入之前 —— 死 PTY 依旧
    // 零写入。
    //
    // 2026-10-30(Task 4 fix round 1):**瞬时**不可用(锁 / 渲染超时)不是
    // 「实例已换」—— 它可重试;报 instance_changed 会让前端把用户的
    // 待生效意图整条作废。区分:瞬时 → verify_failed(可见错误,可重试)。
    session.read_screen().map_err(|e| {
        if e.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) {
            RUNTIME_ERR_VERIFY_FAILED.to_string()
        } else {
            RUNTIME_ERR_INSTANCE_CHANGED.to_string()
        }
    })?;
    // spec 闸 5(单飞)由 [`RuntimeExecutions`] 在本函数之外包住。
    //
    // 派发:四家原生适配器(本模块内 claude / kimi / opencode / codex)。
    let mut outcome = match adapter_for(&actual) {
        Some(mut adapter) => adapter.apply(session, &patch)?,
        None => RuntimeConfigOutcome {
            applied: Vec::new(),
            failed: unsupported_fields(&patch),
            status: AgentUiStatus::default(),
        },
    };
    if outcome.status.is_empty() {
        // 已验证状态取不到 → 留空(不伪造);前端按「未核验」显示。
        outcome.status = session.verified_status().unwrap_or_default();
    }
    Ok(outcome)
}

/// 带**期望实例代号闸**的执行入口(Task 5 fix round 1,2026-10-30)。
///
/// 闸在最前面:它只读代号,不碰画面、不按键,所以「不符」这条路径天然
/// **零写入**。代号一致 → 走常规硬门槛(身份 / 值 / 状态 / 存活)。
///
/// 为什么要这道闸:`Driver::check_identity` 只比对**执行期间**的代号变化
/// —— 执行开始之后换成谁都能认出来;但「保存之后、执行开始之前就换过」
/// 这一段没人管(用户编辑的是 A,执行的却是 B)。前端在保存时把当时的
/// 代号带下来,这里复核。
pub fn execute_runtime_patch_guarded(
    session: &mut dyn RuntimeSession,
    expected_agent_id: &str,
    expected_generation: Option<&str>,
    patch: &RuntimeConfigPatch,
) -> Result<RuntimeConfigOutcome, String> {
    check_expected_generation(expected_generation, &session.instance_generation())?;
    execute_runtime_patch(session, expected_agent_id, patch)
}

/// 写入前的**期望实例代号闸**(spec §6.1 闸 2 的延伸)。
///
/// - `None`(老调用方没带代号)→ 放行(兼容既有 API;生产弹窗必带代号);
/// - 与当前代号一致 → 放行;
/// - 不一致 → `agent_runtime_instance_changed`(旧意图作废,**零写入**)。
pub fn check_expected_generation(expected: Option<&str>, current: &str) -> Result<(), String> {
    match expected {
        None => Ok(()),
        Some(exp) if exp == current => Ok(()),
        Some(_) => Err(RUNTIME_ERR_INSTANCE_CHANGED.to_string()),
    }
}

/// 每 pane 单飞(spec §6.2):同一 tab 同时至多一个执行器。
///
/// 键是 tab / pane id —— 别的 pane 不受影响。执行期间该 pane 的写入
/// 与配置执行器互斥,避免交叉写入。
#[derive(Debug, Default)]
pub struct RuntimeExecutions {
    inflight: Mutex<HashSet<String>>,
}

impl RuntimeExecutions {
    pub fn new() -> Self {
        Self::default()
    }

    /// 取得某 pane 的执行权;已有在途 → `agent_runtime_busy`
    /// (瞬时 pending,不是用户错误 —— 前端保持待生效且不得重复启动)。
    pub fn acquire(&self, pane_id: &str) -> Result<RuntimeExecutionGuard<'_>, String> {
        let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        if !inflight.insert(pane_id.to_string()) {
            return Err(RUNTIME_ERR_BUSY.to_string());
        }
        Ok(RuntimeExecutionGuard {
            owner: self,
            pane_id: pane_id.to_string(),
        })
    }

    /// 该 pane 当前是否有执行在途。
    pub fn is_running(&self, pane_id: &str) -> bool {
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(pane_id)
    }

    /// 单飞 + 硬门槛 + 派发(生产路径:命令壳只走这里)。
    pub fn execute(
        &self,
        pane_id: &str,
        session: &mut dyn RuntimeSession,
        expected_agent_id: &str,
        patch: &RuntimeConfigPatch,
    ) -> Result<RuntimeConfigOutcome, String> {
        let _guard = self.acquire(pane_id)?;
        execute_runtime_patch(session, expected_agent_id, patch)
    }
}

/// 在途执行凭证:Drop 时释放该 pane 的执行权(异常退出也不会卡死单飞)。
///
/// `std::sync::Mutex` 不可跨 await 点持有 —— 守卫的生命周期必须留在
/// 一次同步执行内(Task 4 的命令壳若走 async,要在同步块里跑完整段
/// 执行,别把守卫带过 await)。
#[derive(Debug)]
pub struct RuntimeExecutionGuard<'a> {
    owner: &'a RuntimeExecutions,
    pane_id: String,
}

impl Drop for RuntimeExecutionGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut inflight) = self.owner.inflight.lock() {
            inflight.remove(&self.pane_id);
        }
    }
}

/// 便捷构造:字段级 unsupported 的失败列表(Task 3 适配器复用同一形状)。
pub(crate) fn unsupported_fields(patch: &RuntimeConfigPatch) -> Vec<RuntimeFieldFailure> {
    patch
        .requested()
        .into_iter()
        .map(|(field, _)| RuntimeFieldFailure {
            field,
            code: RUNTIME_ERR_UNSUPPORTED.to_string(),
            evidence: None,
        })
        .collect()
}

// ============================================================================
// 四家原生适配器 —— 共享驱动
// ============================================================================

/// 执行级硬上限(spec §6.2「有界步骤和有界总时长」)。
///
/// - 每字段步骤上限 **32**,整次执行共用上限 **96**;
/// - 单步等待上限 **2s**(一步 = 一次按键 + 一次画面复核);
/// - 单字段总时长上限 **30s**(请求 45s 仍是更外层的硬上限),并给后续字段预留预算。
pub(crate) const RUNTIME_MAX_STEPS: u32 = 32;
/// 列表导航(`press_list_boundary_in`)**分阶段**独立的步骤上限。
///
/// 真实 Claude picker 是 `Default (recommended)` + 20 模型 = **21 个编号
/// 行**;当前行在中间、目标在另一端时,近端策略最坏约 31 次列表滚动,再把
/// 打开 picker(2 步)算进共享 32 会在到达目标前拒绝。48 是**单阶段硬上界**:
/// 目标定位(apply)与提交后重开核验(verify reopen)各自独立计数 48 步,互不
/// 挤占残额;仍不改共享 `RUNTIME_MAX_STEPS`(导航 / 重新打开 / 提交仍各有
/// 余量),也不改整次执行 96 总步(`RUNTIME_TOTAL_MAX_STEPS`)、单字段 30s /
/// 请求 45s 绝对期限与每键身份 / 帧 / 实例闸。48 用尽即 `verify_failed`。
pub(crate) const RUNTIME_LIST_MAX_STEPS: u32 = 48;

/// 列表滚动阶段(`press_list_boundary_in`)的独立预算归属。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListStepPhase {
    /// 目标定位 / 只读探测阶段的列表滚动。
    Apply,
    /// 提交后重开核验(`current_model_marked`)阶段的列表滚动。
    VerifyReopen,
}
const RUNTIME_TOTAL_MAX_STEPS: u32 = 96;
pub(crate) const RUNTIME_STEP_TIMEOUT: Duration = Duration::from_secs(2);
/// picker 打开的**有界尝试**次数(1 次首发 + 2 次重发)。只在「命令正文
/// 已被消费、弹层始终没出现」或「命令还在 composer 里」时重发
/// (见 [`Driver::open_picker`])。
const PICKER_OPEN_ATTEMPTS: u32 = 3;

/// 「/ 命令菜单」闸的取帧次数上限(小常数)。
///
/// 生产读路径**每次都复核一次身份**,所以这个次数必须小:它是「每次重试
/// 都重采一遍完整身份」的无界开销的**上界**(字段预算是第二道闸)。
const COMMAND_MENU_READ_ATTEMPTS: u32 = 3;
/// picker 打开:初轮等待只吃字段预算的**一半**,其余留给重发
/// (独立审查 I3:初轮读循环能吃光字段预算,重发时只剩
/// `field_remaining().is_zero()` → 重发永远到不了)。
const OPEN_FIRST_WAIT_SHARE: u32 = 2;
/// 落定等待最多吃字段预算的 1/4(成功 apply 后要给「重开核验」留余量)。
const SETTLE_BUDGET_SHARE: u32 = 4;
/// 落定等待:单步 1200ms、最多 4 步(≤4.8s,受字段预算约束)。
///
/// 1200ms 是原生 harness 的实测节奏(`send_text` 后 `pump(1.5)` 再发
/// Enter):Kimi 的 TUI 在输入正文后会弹出 `/` 命令菜单,菜单稳定之前来的
/// Enter 会被吞掉 —— 桌面 PTY 只有 52 列,菜单渲染更慢,400ms 不够。
const RUNTIME_SETTLE_STEP: Duration = Duration::from_millis(1200);
const RUNTIME_SETTLE_STEPS: u32 = 4;
/// 单字段总时长上限。
///
/// **30s**(2026-11-17 run `2eceae94d2d5`):Claude 的真实返回路径是
/// 「21 编号行、current=21、target=2」—— 打开 picker 4.1s(含两次瞬时读
/// 重试)+ 向上导航 19 帧 × 实测 ~0.42s + 提交 / 关闭证明 + 核验重开 2.1s
/// ≈ **15.4s**。旧 15s 期限正好在**核验重开之后的收尾**(身份复核 /
/// Escape 关闭证明)到期:提交其实已生效,却报 `verify_failed`。
///
/// 15s 也与列表导航的 48 步上界(`RUNTIME_LIST_MAX_STEPS`)自相矛盾:
/// 48 步 × 实测每步 ~0.42s 仅滚动就要 ~20s。30s 让字段预算容得下
/// 「打开 + 最坏近端导航 + 提交 + 重开核验 + 关闭证明」,同时仍是**有限
/// 值**:请求 45s 才是更外层的硬上限,单步 2s、每步身份 / 帧 / 实例闸、
/// 48 步上界与 96 总步全部不变。多字段补丁共享同一个请求期限,慢字段
/// 在**预留后续字段份额之后**只会挤占剩余请求时间,不会延长总时长。
pub(crate) const RUNTIME_FIELD_TIMEOUT: Duration = Duration::from_secs(30);
/// 预算充足时,每个尚未执行的字段预留两次单步等待及一次收尾的 5 秒。
/// 45 秒总预算不可能容纳三个完整 30 秒字段;预留只保证后续字段有实际执行
/// 机会,不保证慢字段一定成功。预算不足时当前字段至少保留均分份额。
const RUNTIME_FIELD_RESERVE: Duration = Duration::from_secs(5);
pub(crate) const RUNTIME_EXECUTION_BUDGET: Duration = Duration::from_secs(45);

// 两级预算必须真的分两级:字段期限若 ≥ 请求期限,`field_remaining()` 里的
// `min` 恒取请求期限,字段上限就不再约束任何东西(只剩请求一级)。
const _: () = assert!(
    RUNTIME_FIELD_TIMEOUT.as_secs() < RUNTIME_EXECUTION_BUDGET.as_secs(),
    "字段预算必须严格小于请求预算"
);

/// 字段级失败(固定错误码 + 可选的结构化能力证据,不含终端原文)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FieldError {
    pub code: &'static str,
    pub evidence: Option<kaya_core::agents::runtime_config::RuntimeCapabilityEvidence>,
}

impl FieldError {
    /// 该 agent / 版本没有可靠的能力面(spec §8)。
    pub(crate) fn unsupported() -> Self {
        Self {
            code: RUNTIME_ERR_UNSUPPORTED,
            evidence: None,
        }
    }
    pub(crate) fn unsupported_with_evidence(
        evidence: kaya_core::agents::runtime_config::RuntimeCapabilityEvidence,
    ) -> Self {
        Self {
            code: RUNTIME_ERR_UNSUPPORTED,
            evidence: Some(evidence),
        }
    }
    /// 命令已执行但没观察到目标状态 / 步骤超限 / 选择器失步(spec §8)。
    pub(crate) fn verify_failed() -> Self {
        Self {
            code: RUNTIME_ERR_VERIFY_FAILED,
            evidence: None,
        }
    }
    /// 前台实例换了 —— 旧意图作废,禁止写进新实例。
    pub(crate) fn instance_changed() -> Self {
        Self {
            code: RUNTIME_ERR_INSTANCE_CHANGED,
            evidence: None,
        }
    }
    /// 上一个字段的 picker 没关干净 —— 后续字段**不执行**(显式失败)。
    pub(crate) fn cleanup_failed() -> Self {
        Self {
            code: RUNTIME_ERR_CLEANUP_FAILED,
            evidence: None,
        }
    }
}

/// picker 打开期间**实际观测到**的锚点。
///
/// 闭合证明不能只靠「声明的证据不在屏上」—— 那是**纯否定**的:证据文案
/// 与真实版本对不上时,这句话什么都没证明(空证)。所以驱动在 picker
/// 开着的时候记下**实际看到过**的锚点:
///
/// - `title` —— 观测到原生标题(**正向锚点**:标题在 = 弹层在);
/// - `independent` —— 观测到独立证据(页脚 / 行首焦点标记)。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PickerObservation {
    /// 观测到 picker 的原生标题。
    pub(crate) title: bool,
    /// 观测到独立证据(页脚文案 / 行首焦点标记)。
    pub(crate) independent: bool,
}

/// 有界步骤驱动:每一步都「读最新画面 → 再决定下一键」。
///
/// 驱动只提供**机械能力**(发键、读屏、计步、计时、复核身份与实例代号);
/// 「目标标签在哪」「怎么选中」「怎么核验」是各家 adapter 的事。
pub(crate) struct Driver<'a> {
    pub(crate) session: &'a mut dyn RuntimeSession,
    /// 预期前台身份(每一步前复核)。
    agent_id: String,
    /// 执行开始时的实例代号(每一步前复核 —— 同 agent 换实例也要挡住)。
    generation: String,
    /// 已消耗步骤数(整次执行共用上限 96)。
    steps_used: u32,
    field_steps_used: u32,
    /// 列表导航专用计数(`press_list_boundary_in`),按 apply / verify reopen
    /// 分开计;与字段步数分开计,仍受 `steps_used` 96 硬上限约束。
    apply_list_steps_used: u32,
    verify_list_steps_used: u32,
    /// 当前字段的绝对期限(单字段上限与后续字段预留共同收紧)。
    field_deadline: Instant,
    request_deadline: Instant,
    /// 当前是否可能残留一个打开着的 picker(失败时据此决定要不要 Escape)。
    picker_open: bool,
    /// 上一个 picker 的标题证据(**正向锚点** + 区域起点)。
    picker_evidence: Vec<&'static str>,
    /// 上一个 picker 的页脚(独立证据 —— 不依赖标题被认出来)。
    picker_footer: Vec<&'static str>,
    /// 清理证明用的焦点标记(独立证据;按**行首**匹配)。
    picker_close_markers: Vec<&'static str>,
    /// picker 开着时**实际观测到**的锚点(闭合证明的依据)。
    observed: PickerObservation,
}

impl<'a> Driver<'a> {
    pub(crate) fn new(session: &'a mut dyn RuntimeSession, agent_id: &str) -> Self {
        let now = session.monotonic_now();
        let request_deadline = session
            .execution_deadline()
            .unwrap_or(now + RUNTIME_EXECUTION_BUDGET);
        Self {
            generation: session.instance_generation(),
            agent_id: agent_id.to_string(),
            session,
            steps_used: 0,
            field_steps_used: 0,
            apply_list_steps_used: 0,
            verify_list_steps_used: 0,
            field_deadline: now + RUNTIME_FIELD_TIMEOUT,
            request_deadline,
            picker_open: false,
            picker_evidence: Vec::new(),
            picker_footer: Vec::new(),
            picker_close_markers: Vec::new(),
            observed: PickerObservation::default(),
        }
    }

    /// 新字段开始:重置字段时间与步骤预算;整次执行计数不重置。
    /// `remaining_fields` 含当前字段;后续字段的预留不突破请求总期限。
    pub(crate) fn begin_field(&mut self, remaining_fields: usize) {
        let started = self.now();
        let request_remaining = self.request_deadline.saturating_duration_since(started);
        let later_fields = remaining_fields.saturating_sub(1) as u32;
        let fair_reserve =
            (request_remaining / remaining_fields.max(1) as u32).saturating_mul(later_fields);
        let reserved = RUNTIME_FIELD_RESERVE
            .saturating_mul(later_fields)
            .min(fair_reserve);
        let field_budget = RUNTIME_FIELD_TIMEOUT.min(request_remaining.saturating_sub(reserved));
        self.field_deadline = started + field_budget;
        self.field_steps_used = 0;
        self.apply_list_steps_used = 0;
        self.verify_list_steps_used = 0;
        self.session
            .constrain_operations_until(self.request_deadline.min(self.field_deadline));
    }

    fn now(&self) -> Instant {
        self.session.monotonic_now()
    }

    fn field_remaining(&self) -> Duration {
        self.request_deadline
            .min(self.field_deadline)
            .saturating_duration_since(self.now())
    }

    /// 身份复核:前台 agent 换了、或**同 agent 换了实例** → 立即失败。
    ///
    /// spec §6.1 闸 2 的延伸:`agent_id` 相同不代表还是同一个实例 ——
    /// Claude Code 退出、另一个 Claude Code 顶上时 agent_id 不变,但旧意图
    /// 绝不能写进新实例。
    pub(crate) fn check_identity(&self) -> Result<(), FieldError> {
        if self.session.agent_id() != self.agent_id {
            return Err(FieldError::instance_changed());
        }
        if self.session.instance_generation() != self.generation {
            return Err(FieldError::instance_changed());
        }
        Ok(())
    }

    /// 读最新画面(受单步 2s / 单字段 30s 约束)。
    pub(crate) fn observe(&mut self) -> Result<String, FieldError> {
        match self.observe_change()? {
            Some(screen) => Ok(screen),
            // 单步超时:画面在时限内没更新 —— 不继续盲按。
            None => {
                crate::verify_trace::log_driver_gate("driver_step_no_change");
                Err(FieldError::verify_failed())
            }
        }
    }

    /// 与 [`Driver::observe`] 完全同款的取帧,但把「单步超时(画面在时限内
    /// 没有变化)」以 `Ok(None)` 原样返回,不与失败混淆。
    ///
    /// 用途(Codex 状态证据,见 `codex.rs::await_fresh_status_evidence`):
    /// 0.167.1 真机的 `/status` 块 + composer 占满整屏,新块把旧块滚出后
    /// 「可见块数 / 字段值」都不变 —— 单靠画面内容无法区分「刚渲染完的
    /// 当前块」与「命令没产生新块的旧块」。区分依据之一是**后续画面是否
    /// 彻底稳定**:稳定帧里的块就是当前真实渲染,不是还没画完的过渡帧。
    /// 调用方必须自带「命令后亲眼见到过渲染活动」的正向证明,绝不拿
    /// 稳定旧块凑证据。
    ///
    /// **不改变 [`Driver::observe`] 的行为**(observe 仍把「无变化」收敛
    /// 成固定码 verify_failed);其它 Agent 路径不受影响。
    pub(crate) fn observe_change(&mut self) -> Result<Option<String>, FieldError> {
        self.check_identity()?;
        let remaining = self.field_remaining();
        if remaining.is_zero() {
            // 单字段总时长用尽 → 放弃当前字段(固定码)。
            return Err(FieldError::verify_failed());
        }
        match self
            .session
            .read_screen_within(remaining.min(RUNTIME_STEP_TIMEOUT))
        {
            Ok(Some(screen)) if !self.field_remaining().is_zero() => Ok(Some(screen)),
            Ok(Some(_)) => {
                crate::verify_trace::log_driver_gate("driver_budget_exhausted");
                Err(FieldError::verify_failed())
            }
            Ok(None) => Ok(None),
            // 期限耗尽/采样暂不可用不能伪装成实例替换。
            Err(error) if error.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) => {
                crate::verify_trace::log_driver_gate("driver_session_unavailable");
                Err(FieldError::verify_failed())
            }
            Err(_) => {
                crate::verify_trace::log_driver_gate("driver_identity_changed");
                Err(FieldError::instance_changed())
            }
        }
    }

    /// 只发一个按键(**写后不读**)。
    ///
    /// 与 [`Driver::press`] 同一套闸(步骤预算 / 字段预算 / 身份 / 实例
    /// 代号),区别只在**写后不读**:「/ 命令菜单」形态里,写后那一读拿到
    /// 的通常是**正文回显**(旧帧)—— 它证明不了菜单;菜单证据必须由调用
    /// 方**随后重新取的一帧**给出(见 [`Driver::await_stable_command_menu`])。
    ///
    /// 写**失败**(写域 / 写闸拒绝)照样上抛 —— 这一步没有任何放宽:写闸
    /// 仍按「屏幕自上次**成功**读以来变了没有」比对,所以调用方交给写闸
    /// 的必须是**当前**那一帧。
    pub(crate) fn press_key_only(&mut self, key: RuntimeKey) -> Result<(), FieldError> {
        if self.steps_used >= RUNTIME_TOTAL_MAX_STEPS || self.field_steps_used >= RUNTIME_MAX_STEPS
        {
            return Err(FieldError::verify_failed());
        }
        if self.field_remaining().is_zero() {
            return Err(FieldError::verify_failed());
        }
        self.steps_used += 1;
        self.field_steps_used += 1;
        self.check_identity()?;
        self.session
            .write_key(key)
            .map_err(|e| classify_session_error(&e))?;
        Ok(())
    }

    /// 取一帧**证明命令菜单**的画面(有界)。
    ///
    /// 判据只看**一帧**:同一帧里必须同时成立
    /// - 菜单高亮标记**有且只有一处**;
    /// - 高亮行就是目标命令。
    ///
    /// 多次取帧**不拼接**证据:每一帧各自独立判定,任何一帧证明不了就取
    /// 下一帧;预算用尽仍证明不了 → fail closed(**不发 Enter**)。
    ///
    /// **返回的那一帧可能是过渡帧**(菜单是分几帧画出来的)→ 调用方必须
    /// 再 [`Driver::settle`] 沉降,并对沉降后的那一帧**重新**证明(见
    /// [`Driver::await_stable_command_menu`]。
    ///
    /// 次数是**小常数**:生产读路径每次都复核一次身份,这里不能变成
    /// 「每次重试都重采一遍完整身份」的无界开销(字段预算是第二道闸)。
    fn await_command_menu(&mut self, menu: &CommandMenuEvidence) -> Result<String, FieldError> {
        let mut candidate = String::new();
        for _ in 0..COMMAND_MENU_READ_ATTEMPTS {
            let remaining = self.field_remaining();
            if remaining.is_zero() {
                break;
            }
            // 每次取帧前复核**同一实例**(与 [`Driver::observe`] 同款):
            // 前台 agent 换了、或同 agent 换了实例 → 旧意图作废。
            self.check_identity()?;
            match self
                .session
                .read_screen_within(remaining.min(RUNTIME_STEP_TIMEOUT))
            {
                Ok(Some(next)) => candidate = next,
                // 这一步没拿到新帧(画面没变 / 读被身份观察饿死)→ 再取一帧。
                Ok(None) => {
                    crate::verify_trace::log_driver_gate("driver_command_menu_no_frame");
                }
                Err(error) => {
                    crate::verify_trace::log_driver_gate("driver_command_menu_read_failed");
                    return Err(classify_session_error(&error));
                }
            }
            if command_menu_proven(&candidate, menu) {
                return Ok(candidate);
            }
        }
        crate::verify_trace::log_driver_gate("driver_command_menu_unproven");
        Err(FieldError::verify_failed())
    }

    /// 取一帧**稳定且证明命令菜单**的画面(有界)。
    ///
    /// = 「先找到一帧证明菜单的」+「沉降到画面稳定」+「对沉降后的那一帧
    /// **重新**证明」。
    ///
    /// 为什么必须沉降:菜单是**分几帧**画出来的 —— 第一帧(过渡帧)已经有
    /// 唯一高亮,但画面还没画完。拿过渡帧提交,写闸会比对「屏幕自上次
    /// **成功**读以来变了没有」→ 过渡帧 ≠ 当前屏 → **拒写**
    /// (`screen_changed_since_read`)→ 字段 `verify_failed` —— 正是本任务
    /// 要消灭的失败,只是换了位置。旧路径在「正文 → Enter」之间本来就有
    /// `settle()`,新路径必须保留这道等待。
    ///
    /// 沉降后的那一帧才是**最终用于 Enter 的证据**:它必须**独立**证明
    /// 菜单(不借前一帧的证明);证明不了 → **零 Enter**(fail closed)。
    ///
    /// 身份:沉降用的是**既有**有界 [`Driver::settle`] —— 它的每次读都走
    /// 生产读路径(逐读复核身份);写前的实例代号复核在
    /// [`Driver::press_key_only`] 里(同一道闸)。
    ///
    /// 预算:复用既有有界 `settle()`(字段预算的 1/4),**不新增**字段 /
    /// 操作总预算;身份窗口未动。
    fn await_stable_command_menu(
        &mut self,
        menu: &CommandMenuEvidence,
    ) -> Result<String, FieldError> {
        let proven = self.await_command_menu(menu)?;
        let settled = self.settle(&proven)?;
        if !command_menu_proven(&settled, menu) {
            crate::verify_trace::log_driver_gate("driver_command_menu_unproven_after_settle");
            return Err(FieldError::verify_failed());
        }
        Ok(settled)
    }

    /// 「/ 命令菜单」形态的打开序列:发正文 → **取一帧稳定且证明菜单的画面**
    /// → 基于那一帧发一次 Enter。
    ///
    /// 纪律:
    /// - 正文**只发一次**(不重复);
    /// - Enter **只**在一帧同时证明「同一个 `/` 命令菜单」+「唯一高亮行
    ///   就是目标命令」时发**一次**;证明不了 → **零 Enter**(fail closed);
    /// - 每一帧的证明**各自独立成立**(不靠多次取帧拼许可);
    /// - 取帧 + 沉降**有界**(固定次数 + 既有字段/操作预算双重闸)。
    fn open_by_command_menu(
        &mut self,
        keys: &[RuntimeKey],
        menu: &CommandMenuEvidence,
    ) -> Result<String, FieldError> {
        let (body, enter) = split_command_keys(keys).ok_or_else(FieldError::unsupported)?;
        // 正文:与 press 同款闸(步骤 / 字段预算 / 身份 / 实例代号);写后
        // **不读** —— 写后那一读拿到的是**正文回显**(旧帧),证明不了菜单。
        self.press_key_only(body)?;
        // 菜单证据:先找到一帧证明菜单的,再**沉降**并对沉降后的那一帧
        // **重新**证明 —— 最终用于 Enter 的就是那一帧。
        let screen = self.await_stable_command_menu(menu)?;
        // Enter:基于**沉降后**那一帧发一次(它同时是会话的 last_screen,
        // 所以写闸比对的就是它 —— 最终 frame 仍是 OS 写前最后证据)。
        self.press_key_only(enter)?;
        Ok(screen)
    }

    /// 发一个按键,再读回最新画面(消耗一步)。
    ///
    /// 写入前先查**字段剩余预算**与**身份 / 实例代号**:预算用尽不再写;
    /// 实例换了不再写(旧意图作废)。
    pub(crate) fn press(&mut self, key: RuntimeKey) -> Result<String, FieldError> {
        if self.steps_used >= RUNTIME_TOTAL_MAX_STEPS || self.field_steps_used >= RUNTIME_MAX_STEPS
        {
            // 步骤上限 → 固定码,不再发键。
            return Err(FieldError::verify_failed());
        }
        if self.field_remaining().is_zero() {
            // 单字段总时长用尽 → 不再写键。
            return Err(FieldError::verify_failed());
        }
        self.steps_used += 1;
        self.field_steps_used += 1;
        self.check_identity()?;
        self.session
            .write_key(key)
            .map_err(|e| classify_session_error(&e))?;
        self.observe()
    }

    fn list_steps_for(&self, phase: ListStepPhase) -> u32 {
        match phase {
            ListStepPhase::Apply => self.apply_list_steps_used,
            ListStepPhase::VerifyReopen => self.verify_list_steps_used,
        }
    }

    fn list_steps_mut(&mut self, phase: ListStepPhase) -> &mut u32 {
        match phase {
            ListStepPhase::Apply => &mut self.apply_list_steps_used,
            ListStepPhase::VerifyReopen => &mut self.verify_list_steps_used,
        }
    }

    /// 列表滚动专用(默认归入 `Apply` 阶段):发一个方向键,并**区分**「键已写、
    /// 画面在单步时限内没有变化」(= 真实列表边界)与其它一切失败。
    pub(crate) fn press_list_boundary(
        &mut self,
        key: RuntimeKey,
    ) -> Result<Option<String>, FieldError> {
        self.press_list_boundary_in(ListStepPhase::Apply, key)
    }

    /// 按阶段(`Apply` / `VerifyReopen`)独立计数的列表滚动键:每个阶段各有
    /// [`RUNTIME_LIST_MAX_STEPS`](48) 步上界,仍共同受 `RUNTIME_TOTAL_MAX_STEPS`(96)
    /// 与字段 / 请求时间预算及每步身份 / 实例闸约束。
    pub(crate) fn press_list_boundary_in(
        &mut self,
        phase: ListStepPhase,
        key: RuntimeKey,
    ) -> Result<Option<String>, FieldError> {
        if self.steps_used >= RUNTIME_TOTAL_MAX_STEPS
            || self.list_steps_for(phase) >= RUNTIME_LIST_MAX_STEPS
        {
            return Err(FieldError::verify_failed());
        }
        if self.field_remaining().is_zero() {
            return Err(FieldError::verify_failed());
        }
        self.steps_used += 1;
        // 列表导航按阶段独立计数:字段的 32 步仍留给导航 / 重开 / 提交。
        *self.list_steps_mut(phase) += 1;
        self.check_identity()?;
        self.session
            .write_key(key)
            .map_err(|e| classify_session_error(&e))?;
        match self.observe_change() {
            // 关键区分(独立审查 I1-R):`Ok(None)` 既可能是「真的没变化」,
            // 也可能是身份观察 / 读屏**瞬时耗尽的收敛值** —— 后者绝不能
            // 当成列表边界,更不能让上层报数据层 unsupported。
            Ok(None) if self.session.last_read_transient() => Err(FieldError::verify_failed()),
            other => other,
        }
    }

    /// 读回已验证状态(身份 / 实例代号 / 字段预算三重前置)。
    ///
    /// 核验读同样要受字段预算约束:预算用尽 = 没核验 = 不得算 applied。
    pub(crate) fn verified_status(&mut self) -> Result<AgentUiStatus, FieldError> {
        self.check_identity()?;
        if self.field_remaining().is_zero() {
            return Err(FieldError::verify_failed());
        }
        let status = self
            .session
            .verified_status()
            .map_err(|e| classify_session_error(&e))?;
        if self.field_remaining().is_zero() {
            return Err(FieldError::verify_failed());
        }
        Ok(status)
    }

    /// 依次发若干按键(打开 picker 用),返回最后一屏。
    pub(crate) fn press_all(&mut self, keys: &[RuntimeKey]) -> Result<String, FieldError> {
        let mut screen = String::new();
        for (index, key) in keys.iter().enumerate() {
            screen = self.press(key.clone())?;
            // 正文与**下一键**(Enter)之间必须等画面落定:实测 2026-11-10
            // 桌面验收真机失败 —— Kimi 的 TUI 在输入正文时会弹出 `/` 命令菜单,
            // 紧接着来的 Enter 被吞掉(composer 里留着 "/model",命令菜单开着,
            // `/model` picker 始终没开 → 模型字段恒 verify_failed)。原生
            // harness 的既有做法也是「发完正文等一会儿再发 Enter」。
            let is_text = matches!(key, RuntimeKey::Text(_));
            let has_next = index + 1 < keys.len();
            if is_text && has_next {
                screen = self.settle(&screen)?;
            }
        }
        Ok(screen)
    }

    /// 发一个按键并读回**样式帧**(焦点证据路径)。
    ///
    /// 与 [`Driver::press`] 同一套闸(步骤预算 / 字段预算 / 身份 / 实例
    /// 代号),区别只在读回的是**样式帧**而不是纯文本:
    ///
    /// - 焦点移动时**纯文本可能一个字都不变**(焦点只是背景色)—— 用
    ///   文本变化判「这一帧是不是新的」会把「焦点移到了别的行」误判成
    ///   单步超时;
    /// - 样式帧的正文与样式来自**同一次采样**,不会拼装出假证据。
    ///
    /// 会话不支持样式(`read_styled_screen_within` 返回 `Ok(None)`)→
    /// 字段级 unsupported(零提交):没有样式就没有焦点证据。
    pub(crate) fn press_styled(
        &mut self,
        key: RuntimeKey,
    ) -> Result<StyledRuntimeScreen, FieldError> {
        if self.steps_used >= RUNTIME_TOTAL_MAX_STEPS || self.field_steps_used >= RUNTIME_MAX_STEPS
        {
            return Err(FieldError::verify_failed());
        }
        if self.field_remaining().is_zero() {
            return Err(FieldError::verify_failed());
        }
        self.steps_used += 1;
        self.field_steps_used += 1;
        self.check_identity()?;
        self.session
            .write_key(key)
            .map_err(|e| classify_session_error(&e))?;
        // **写后复核身份**(与 [`Driver::press`] 同款对称,2026-11-06 Task 8):
        // 实例可能在**这次写**的过程中被顶替 —— 那一帧读回来的是**新
        // 实例**的画面,拿它当焦点证据就等于往新实例里按 Enter。
        //
        // **口径(不要夸大)**:这道闸比较的 `instance_generation()` 在生产
        // 里是**执行前捕获的常量**(会话的代号只在 `refresh()` 时刷新),
        // 所以它**不是**生产上「同 agent 换实例」的实时闸 —— 实时闸在
        // **会话自己的读路径**里(每次读都重新采样前台身份:
        // `read_styled_screen_within` / `read_screen_within` →
        // `check_instance_until`;见
        // `agent_runtime_config_tauri::tests::production_read_path_refuses_
        // a_replaced_instance`)。
        //
        // 这里补的是**驱动层**的对称:纯文本路径靠 `observe()` 里的同一道
        // 闸,样式帧路径自己复核 —— 假会话层也要能表达「这次写之后实例被
        // 换了」。
        self.check_identity()?;
        let remaining = self.field_remaining();
        let sample = self
            .session
            .read_styled_screen_within(remaining.min(RUNTIME_STEP_TIMEOUT))
            .map_err(|e| classify_session_error(&e))?;
        match sample {
            Some(sample) => Ok(sample),
            // 时限内样式帧没有变化 → 单步超时(可重试),不是「不支持」——
            // 「不支持样式」由调用方在**发第一个键之前**用
            // `read_styled_screen()` 判定(Ok(None) ⇒ 字段级 unsupported)。
            None => Err(FieldError::verify_failed()),
        }
    }

    /// 打开原生 picker。首个按键前就登记「可能已打开」与写域隔离:
    /// 打开序列完成后的首次读屏失败也必须进入既有清理路径。
    /// 首个变化可能只是命令回显;继续等原生区域,不重发打开命令。
    pub(crate) fn open_picker(
        &mut self,
        keys: &[RuntimeKey],
        evidence: &[&'static str],
        footer: &[&'static str],
        close_markers: &[&'static str],
        separator_when_footer_missing: bool,
        command_menu: Option<&CommandMenuEvidence>,
    ) -> Result<String, FieldError> {
        // isolated-test 验收标记:picker 发送序列入口的零正文 app_log 事件
        // (无正文/键值/pane 内容;Task 2 起经既有 app_log + verify context
        // 关联当前 action_seq,取代原 [kaya-verify] stderr 单行)。
        #[cfg(feature = "isolated-test")]
        crate::verify_trace::log_open_sequence();
        self.set_picker_evidence(evidence, footer, close_markers);
        self.set_picker_open(true);
        // 命令正文(用来分辨「还在 composer 里」与「已被消费」)。
        let command_text = keys.iter().find_map(|key| match key {
            RuntimeKey::Text(text) => Some(text.clone()),
            _ => None,
        });
        let mut screen = match command_menu {
            // 「/ 命令菜单」形态:正文 → **一帧证明菜单** → 一次 Enter。
            Some(menu) => self.open_by_command_menu(keys, menu)?,
            None => match self.press_all(keys) {
                Ok(screen) => screen,
                Err(error) => return Err(error),
            },
        };
        for attempt in 0..PICKER_OPEN_ATTEMPTS {
            // 本轮的等待预算:初轮只拿一半(其余留给重发),后续轮次拿全部剩余。
            // 必须是**绝对期限**(每轮开始时算一次)—— 每次读都重算的话,
            // 初轮照样能把字段预算吃光。
            let share = if attempt == 0 {
                OPEN_FIRST_WAIT_SHARE
            } else {
                1
            };
            let attempt_until = self.now() + self.field_remaining() / share;
            for _ in 0..RUNTIME_MAX_STEPS {
                if discover_region(&screen, evidence, footer, separator_when_footer_missing)
                    .is_some()
                {
                    return Ok(screen);
                }
                self.check_identity()?;
                let remaining = attempt_until
                    .saturating_duration_since(self.now())
                    .min(self.field_remaining());
                if remaining.is_zero() {
                    break;
                }
                match self
                    .session
                    .read_screen_within(remaining.min(RUNTIME_STEP_TIMEOUT))
                {
                    Ok(Some(next)) => screen = next,
                    Ok(None) => break,
                    Err(error) => {
                        crate::verify_trace::log_driver_gate("driver_open_read_failed");
                        return Err(classify_session_error(&error));
                    }
                }
            }
            if attempt + 1 >= PICKER_OPEN_ATTEMPTS {
                break;
            }
            // picker 已经开着(只是区域没识别出来)→ **不重发**:重发 Enter
            // 会打在 picker 上,误选一行。
            if self.picker_anchors_present(&screen) {
                break;
            }
            // 命令正文**还在** composer 里 → Enter 被 TUI 吞掉了(composer
            // 里留着 "/model",弹层始终没开 —— 实测 2026-11-10 桌面验收
            // 真机失败,原生 harness 的既有做法也是「有界重发 Enter」:
            // 正文已经在 composer 里,**只重发 Enter**,不重复正文)。
            if let Some(text) = command_text.as_deref() {
                if screen.lines().any(|line| token_contains(line, text)) {
                    match command_menu {
                        // 「/ 命令菜单」形态:Enter 只能基于**一帧稳定且证明
                        // 菜单**的画面发 —— 命令回显(旧帧)证明不了焦点,
                        // 过渡帧会被写闸按「屏幕已变」拒掉。
                        Some(menu) => {
                            screen = self.await_stable_command_menu(menu)?;
                            self.press_key_only(RuntimeKey::Enter)?;
                        }
                        None => {
                            screen = self.press(RuntimeKey::Enter)?;
                            screen = self.settle(&screen)?;
                        }
                    }
                    continue;
                }
            }
            // 命令正文**已被消费**(composer 空了)却仍没有弹层 → 这次输入
            // 被 TUI 整个吞掉 → 等画面落定后**有界重发**整串按键。
            if command_menu.is_some() {
                // 「/ 命令菜单」形态:正文已被消费 = 菜单开过并被 Enter 选中
                // —— 但原生弹层没出来。**不重发正文**(重复正文会把命令再
                // 跑一遍),fail closed。
                crate::verify_trace::log_driver_gate("driver_command_menu_no_picker");
                break;
            }
            screen = self.settle(&screen)?;
            screen = self.press_all(keys)?;
        }
        // 没等到原生区域时保留最后一帧,由适配器维持既有的 unsupported /
        // verify_failed 分类;身份与读取错误仍由上方原样传播。
        //
        // 收尾的**零正文**结构诊断(2026-11-17 run 287d49a15ced):只回答
        // 「命令正文还在 composer 吗 / 标题 evidence / footer / picker 锚点」
        // 四个布尔,输出只有预定义 token —— 不输出任何行内容。区域判据、
        // 重发、提交与关闭证明都不变。
        for token in picker_tail_tokens(
            &screen,
            command_text.as_deref(),
            evidence,
            footer,
            self.picker_anchors_present(&screen),
        ) {
            crate::verify_trace::log_driver_gate(token);
        }
        crate::verify_trace::log_driver_gate("driver_picker_region_not_found");
        Ok(screen)
    }

    /// 等画面**落定**:一小段时间内没有变化就算稳定(TUI 的过渡态 / toast
    /// 动画期间读到的画面还会变)。有界(单步时限内),不花掉字段预算。
    pub(crate) fn settle(&mut self, current: &str) -> Result<String, FieldError> {
        // 落定等待只吃字段预算的一部分:成功 apply 之后还要「重开 picker 核验」,
        // 落定把预算吃光会让核验没有余量(独立审查 I3)。
        let budget = self.field_remaining() / SETTLE_BUDGET_SHARE;
        let started = self.now();
        let mut last: Option<String> = None;
        for _ in 0..RUNTIME_SETTLE_STEPS {
            let remaining = budget
                .saturating_sub(self.now() - started)
                .min(self.field_remaining());
            if remaining.is_zero() {
                break;
            }
            match self
                .session
                .read_screen_within(remaining.min(RUNTIME_SETTLE_STEP))
            {
                Ok(Some(next)) => last = Some(next),
                // 这一小段时间没变化 → 画面已落定。
                Ok(None) => break,
                Err(error) => {
                    crate::verify_trace::log_driver_gate("driver_settle_read_failed");
                    return Err(classify_session_error(&error));
                }
            }
        }
        Ok(last.unwrap_or_else(|| current.to_string()))
    }

    /// 等到某一帧**内容就绪**(有界;**只读**,不发任何键)。
    ///
    /// 真机(2026-11-11 桌面验收 run 0c32b1150cbd,52 列):Kimi 的 TUI **分
    /// 几帧**画弹层 —— 标题/提示行先到,**选项行/档位行后到**。区域一旦可
    /// 发现就继续 → 适配器可能拿到**半张**弹层(只有区域、没有内容行)→
    /// 目标行读不到 → 被判成「这个 picker 没有这个目标」(unsupported)——
    /// 那不是数据层结论,是**原生还没画完**。
    ///
    /// 纪律:
    /// - **只读**:不重复打开命令、不重复正文、不发任何键;
    /// - 每一帧**各自独立**判定(不拼许可):要么这一帧证明内容就绪,要么
    ///   不算;
    /// - 有界:步数 = `RUNTIME_SETTLE_STEPS`,每步一次有界读屏,总时长吃
    ///   **字段预算**(沿用 [`Driver::settle`] 的份额,不新增预算常量);
    /// - 画面不再变化 → 内容不会再到(内容到达必然改变画面)→ 立刻收敛。
    ///
    /// 返回**最后一帧**(就绪的那一帧,或等不到时的最后一帧)—— 调用方
    /// 自己对它做判定:就绪 → 继续;不就绪 → fail-closed(零写入)。
    pub(crate) fn wait_for_ready(
        &mut self,
        current: &str,
        ready: impl Fn(&str) -> bool,
    ) -> Result<String, FieldError> {
        let mut screen = current.to_string();
        let budget = self.field_remaining() / SETTLE_BUDGET_SHARE;
        let started = self.now();
        for _ in 0..RUNTIME_SETTLE_STEPS {
            if ready(&screen) {
                return Ok(screen);
            }
            self.check_identity()?;
            let remaining = budget
                .saturating_sub(self.now() - started)
                .min(self.field_remaining());
            if remaining.is_zero() {
                break;
            }
            match self
                .session
                .read_screen_within(remaining.min(RUNTIME_SETTLE_STEP))
            {
                Ok(Some(next)) => screen = next,
                // 这一小段时间画面没变化 → 内容不会再到(内容到达必然改画面)。
                Ok(None) => break,
                Err(error) => return Err(classify_session_error(&error)),
            }
        }
        Ok(screen)
    }

    /// 标记「可能有一个 picker 开在屏上」(失败清理时据此决定 Escape)。
    pub(crate) fn set_picker_open(&mut self, open: bool) {
        self.picker_open = open;
        self.session.set_native_picker(open);
    }

    /// 当前是否可能有残留 picker。
    pub(crate) fn picker_open(&self) -> bool {
        self.picker_open
    }

    /// 记住当前 picker 的锚点声明(标题 / 独立证据)。
    ///
    /// - `evidence` —— picker 的**原生标题**:既是区域发现的证据,也是
    ///   闭合证明的**正向锚点**(标题在 = 弹层在);
    /// - `footer` —— 原生页脚文案(独立证据);
    /// - `close_markers` —— 焦点标记(独立证据;按**行首**匹配)。
    pub(crate) fn set_picker_evidence(
        &mut self,
        evidence: &[&'static str],
        footer: &[&'static str],
        close_markers: &[&'static str],
    ) {
        self.session.declare_native_picker(evidence, footer);
        self.picker_evidence = evidence.to_vec();
        self.picker_footer = footer.to_vec();
        self.picker_close_markers = close_markers.to_vec();
    }

    /// 记下 picker 开着时**实际看到过**的锚点。
    ///
    /// 闭合证明靠的是「**看到过**的东西现在没了」,不是「声明的东西现在
    /// 没了」—— 后者在文案漂移时是空证。
    pub(crate) fn observe_picker_anchors(&mut self, screen: &str) {
        if self.title_anchor_present(screen) {
            self.observed.title = true;
        }
        if self.independent_evidence_present(screen) {
            self.observed.independent = true;
        }
    }

    /// 屏上是否还有**独立证据**(页脚文案 / 行首焦点标记)。
    ///
    /// 焦点标记按**行首**匹配:正文 / 代码 / 回放里出现的 `❯` 不算
    /// (整屏子串匹配会把「picker 还开着」误判成「还开着」,让清理永远
    /// 失败,后面的字段全被无辜拦下)。
    pub(crate) fn independent_evidence_present(&self, screen: &str) -> bool {
        let footer_hit = self
            .picker_footer
            .iter()
            .any(|needle| screen.to_lowercase().contains(&needle.to_lowercase()));
        footer_hit || screen_has_focus_marker(screen, &self.picker_close_markers)
    }

    /// 屏上是否还有**标题锚点**(正向证据)。
    ///
    /// 声明的标题串必须落在某行的**行首** —— Claude 空闲状态行里的
    /// `High effort (default)` 是正文,不是 picker 的标题行(`Effort`)。
    pub(crate) fn title_anchor_present(&self, screen: &str) -> bool {
        screen_has_title_anchor(screen, &self.picker_evidence)
    }

    /// 屏上是否还有 picker 的锚点(闭合判据)。
    ///
    /// 闭合证明不能是**纯否定**的 —— 「声明的证据不在屏上」在文案漂移时
    /// 什么都没证明(空证)。所以判据分两种情况:
    ///
    /// - **观测到过独立证据**(页脚 / 行首焦点标记)→ 闭合要求**全部**
    ///   picker 锚点都没了:原生标题(正向)+ 独立证据。少一个都算还开着;
    /// - **没观测到独立证据**(这个版本的文案与声明对不上)→ 保留 round 3
    ///   的能力级兜底:「没有独立证据」可以算「没有 picker」。但观测到过
    ///   **原生标题**的话,标题仍是正向锚点 —— Codex 的正向锚点就是它
    ///   (它的焦点标记只来自二进制静态推断,不能单独当证据)。
    pub(crate) fn picker_anchors_present(&self, screen: &str) -> bool {
        // 独立证据(页脚 / 行首焦点标记):声明了就必须不在屏上 —— 它出现
        // = picker 还开着。
        if self.independent_evidence_present(screen) {
            return true;
        }
        if self.observed.independent {
            return self.title_anchor_present(screen);
        }
        self.observed.title && self.title_anchor_present(screen)
    }

    /// 提交之后判断 picker 是否真的关了。
    ///
    /// 判据是**原生 picker 锚点**(标题 + 独立证据),**不是标题单看** ——
    /// 标题可能泛化(Claude 的 slider 标题 `Effort` 在空闲状态行的
    /// `High effort` 里也会命中),拿标题判会把「早就关了」误判成
    /// 「还开着」,进而多往 composer 里发一个 Escape。
    pub(crate) fn picker_closed_after_commit(&mut self, screen: &str) -> bool {
        let still_open = self.picker_anchors_present(screen);
        if !still_open {
            self.picker_open = false;
            self.session.confirm_native_picker_closed(screen);
        }
        !still_open
    }
}

/// 画面里命中目标标签的唯一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowMatch {
    /// 命中行在屏幕里的行号(0 起)。
    pub index: usize,
    /// 命中的候选标签(过滤时用作过滤词)。
    pub label: String,
}

/// picker 列表区(行号区间 `[start, end)`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PickerRegion {
    pub start: usize,
    pub end: usize,
}

impl PickerRegion {
    /// 区域里的行(带行号)。
    pub(crate) fn lines<'a>(&self, screen: &'a str) -> impl Iterator<Item = (usize, &'a str)> {
        screen
            .lines()
            .enumerate()
            .skip(self.start)
            .take(self.end.saturating_sub(self.start))
    }
}

/// 发现 picker 列表区:**证据行之后、页脚行之前**。
///
/// - 证据(picker 的原生标题)找不到 → `None`:**绝不退回整屏匹配** ——
///   整屏里既有输入框也有历史回放,拿它们当选择器行会把目标定位到
///   composer / 回放上(实测 Claude 的标题栏就写着当前模型名,输入框那行
///   还带 `❯` —— 与 picker 的焦点标记同形)。
/// - 页脚找不到 → 区域延伸到屏末(页脚只是下界,不是证据)。
///
/// 证据与页脚都按**大小写不敏感**匹配(各版本文案大小写可能不同)。
pub(crate) fn discover_region(
    screen: &str,
    evidence: &[&str],
    footer: &[&str],
    separator_when_footer_missing: bool,
) -> Option<PickerRegion> {
    if evidence.is_empty() {
        return None;
    }
    // 证据行号:用原文逐行找(大小写不敏感)。
    let start = evidence
        .iter()
        .filter_map(|needle| {
            let needle = needle.to_lowercase();
            screen
                .lines()
                .enumerate()
                .find(|(_, line)| line.to_lowercase().contains(&needle))
                .map(|(index, _)| index + 1)
        })
        .min()?;
    let footer_end = footer
        .iter()
        .filter_map(|needle| {
            let needle = needle.to_lowercase();
            screen
                .lines()
                .enumerate()
                .skip(start)
                .find(|(_, line)| line.to_lowercase().contains(&needle))
                .map(|(index, _)| index)
        })
        .min();
    let end = footer_end.unwrap_or_else(|| screen.lines().count());
    // **页脚紧跟在标题下面时,页脚不是下界**(2026-10-30 最终评审
    // IMPORTANT 7 真机验收,Kimi Code 2.4.0 实测帧):
    //
    // ```text
    //   Select a model  (type to search)
    //   Tab toggle provider · ↑↓ navigate · Enter select · Alt+S session-only · Esc cancel   ← 提示行在**上面**
    //
    //      DeepSeek-offical (deepseek-flash)    kaya-switch
    //      …
    //   ❯ Kimi-code-3523 (k3.1-pro)            kaya-switch ← current
    //
    //    ▼ 10 more
    // ```
    //
    // 旧口径把「第一个页脚命中」当下界 → 区域里只剩提示行 → 列表行**根本
    // 不在区域里** → Kimi 的模型 / 思考 / Permission 三个字段在生产上
    // 一次都定位不到目标。
    //
    // 新口径:页脚紧贴标题(下界 ≤ 标题下一行)→ 它是**提示行**,不是下界
    // → 改用「分隔线」当下界(Kimi 的弹层底部有一整行 `─`)。
    //
    // **页脚整行缺失时同样必须用分隔线**(窄终端把页脚截断 —— 实测
    // Kimi 2.5.2 在 52 列下页脚只剩 `Enter sele...`,`Esc cancel` 不在
    // 屏上):否则下界退化成「屏尾」,**状态栏**被圈进区域;状态栏重复同一
    // 个模型显示名 → 目标行命中两行 → `locate_row` 的全局唯一性闸拒绝 →
    // 模型字段恒 `agent_runtime_verify_failed`(2026-11-10 桌面验收真机失败)。
    // 「页脚紧贴标题」是**既有**语义(提示行在下界之上)→ 分隔线当下界,
    // 四家共用,不变。
    //
    // 「页脚整行缺失」(窄终端把页脚截断)→ 用分隔线当下界是**新语义**,
    // 只有拿到真机帧证明的适配器才允许开:目前只有 Kimi(52 列真实帧,
    // 见 tests.rs::kimi_model_picker_region_stops_at_the_separator_when_footer_is_truncated)。
    // 共享开启会把 Codex/OpenCode 的目标行截掉(没有对应真机帧)。
    //
    // 未 opt-in 且页脚缺失 → 保持旧口径(下界退化成屏尾)。
    let use_separator = end <= start + 1 || (footer_end.is_none() && separator_when_footer_missing);
    if use_separator {
        if let Some(separator_end) = separator_end_after(screen, start) {
            return Some(PickerRegion {
                start,
                end: separator_end,
            });
        }
    }
    Some(PickerRegion { start, end })
}

/// 弹层底部的**分隔线**(整行只有 `─`)—— Kimi 弹层的下界锚点。
///
/// 返回它的行号(不含)。
fn separator_end_after(screen: &str, start: usize) -> Option<usize> {
    screen
        .lines()
        .enumerate()
        .skip(start)
        .find(|(_, line)| {
            let trimmed = line.trim();
            trimmed.len() >= 20 && trimmed.chars().all(|c| c == '\u{2500}')
        })
        .map(|(index, _)| index)
}

/// 行内各空白分隔 token 的**字符**区间 [start, end) 与内容。
pub(crate) fn token_spans(line: &str) -> Vec<(usize, String)> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        out.push((start, chars[start..i].iter().collect::<String>()));
    }
    out
}

/// 文本里是否包含 `token`(token 边界 + 大小写不敏感)。
///
/// 边界字符 = 非 `[A-Za-z0-9_.-]`。所以 `kaya/deepseek-flash` 在
/// `kaya/deepseek-flash[1m]` 里算命中(后接 `[`),而在 `deepseek-v4` 里
/// 不算(前接 `-` 属于词内字符 —— 别名不得匹配到别的模型)。
///
/// **不做分隔符归一**(与 `status_matches` 的枚举值口径相反):归一会把
/// `gpt-6.1-sol` 变成 `gpt 6.1 sol`,于是 token `gpt` 误命中(实测状态栏
/// 就是这种形态)。
pub(crate) fn token_contains(text: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let hay = text.to_lowercase();
    let needle = token.to_lowercase();
    let hb = hay.as_bytes();
    let nb = needle.as_bytes();
    let mut start = 0usize;
    while start <= hay.len() {
        let Some(pos) = hay[start..].find(&needle) else {
            break;
        };
        let abs = start + pos;
        let before_ok = abs == 0 || !is_word_byte(hb[abs - 1]);
        let after = abs + nb.len();
        let after_ok = after >= hb.len() || !is_word_byte(hb[after]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-'
}

/// 网关别名 → 目录里的模型目标(权威来源 = **本机模型库**)。
///
/// 2026-10-30 最终评审 IMPORTANT 2:别名 ≠ 模型 id —— slug 可能带
/// provider / 冲突后缀,同一模型 id 还可能跨 provider 重名。picker 的行
/// 用「provider 名 (模型 id)」标识,所以定位那一行必须带 provider 与
/// model 两维。
///
/// **fail-closed**:读不到库 / 库损坏 / 别名不在库里 → `Err`(固定
/// `agent_runtime_unsupported`)。旧实现把这些全压成 `None`,调用方据此
/// 退回「按 slug 模糊匹配」的旧口径 —— 在生产上那会把模型切到**另一个
/// provider** 的同名模型上。错误里**不带**任何 IO / 库内容(固定码、零
/// 内容)。
pub(crate) fn resolve_model_target(alias: &str) -> Result<ModelTarget, String> {
    let path = crate::model_library::store_path().map_err(|_| unsupported_error())?;
    resolve_model_target_in(&path, alias)
}

/// 同 [`resolve_model_target`],但库路径显式给出(测试用 tempdir,
/// 不依赖进程 HOME —— 测试不得读用户真实模型库)。
///
/// 失败一律 `Err(固定码)`:空别名 / 库读不到 / 库 JSON 损坏 / 别名不在
/// 库里 —— 四种形态**不区分**(调用方只有「能用 / 不能用」两种处境)。
pub(crate) fn resolve_model_target_in(
    path: &std::path::Path,
    alias: &str,
) -> Result<ModelTarget, String> {
    let store = crate::model_library::load_library(path).map_err(|_| unsupported_error())?;
    let providers = crate::model_library::providers_of(&store).map_err(|_| unsupported_error())?;
    resolve_model_target_from_providers(alias, &providers)
}

/// 从同一份模型库快照解析 provider × model，供模型选择与能力复核共用。
pub(crate) fn resolve_model_target_from_providers(
    alias: &str,
    providers: &[crate::model_library::ModelProvider],
) -> Result<ModelTarget, String> {
    let alias = alias.trim();
    if alias.is_empty() {
        return Err(unsupported_error());
    }
    for provider in providers {
        for model in &provider.models {
            if crate::model_library::provider_model_alias(provider, model) == alias {
                let display = crate::agent_model_sync::provider_model_display(provider, &model.id);
                let anchors: Vec<String> = std::iter::once(display.clone())
                    .chain(model.display_name.clone())
                    .map(|value| value.trim().to_lowercase())
                    .filter(|value| !value.is_empty())
                    .collect();
                let conflict = providers.iter().any(|other_provider| {
                    other_provider.models.iter().any(|other_model| {
                        if other_provider.id == provider.id && other_model.id == model.id {
                            return false;
                        }
                        let other_display = crate::agent_model_sync::provider_model_display(
                            other_provider,
                            &other_model.id,
                        );
                        std::iter::once(other_display)
                            .chain(other_model.display_name.clone())
                            .map(|value| value.trim().to_lowercase())
                            .filter(|value| !value.is_empty())
                            .any(|other| anchors.contains(&other))
                    })
                });
                // 自定义显示名与默认 `provider (model)` 锚点都必须全局唯一,
                // 含跨类型冲突;否则目标折叠时另一个同名行会被误选。
                if conflict {
                    return Err(unsupported_error());
                }
                return Ok(ModelTarget {
                    provider_id: provider.id.clone(),
                    model_id: model.id.clone(),
                    provider_name: provider.name.clone(),
                    display,
                    display_name: model.display_name.clone(),
                });
            }
        }
    }
    Err(unsupported_error())
}

/// 目录解析失败的固定错误码(零内容:不带 IO / 库信息)。
fn unsupported_error() -> String {
    RUNTIME_ERR_UNSUPPORTED.to_string()
}

/// 模型别名的候选标签(按优先级)。
///
/// **有目录目标时**(`target = Some`,生产路径)候选**只有目录事实给出的
/// 完整行锚点**:
/// 1. 自定义显示名(若有)—— 它会**整条替换**行上的文字,是那一行唯一的
///    锚点,必须排在最前;
/// 2. `provider 名 (模型 id)` —— picker 行的**精确锚点**(天然消歧:
///    跨 provider 同名的模型 id 只有这一行能命中)。
///
/// **裸 model id / slug / 完整别名一律不是候选**(2026-10-30 阻塞项一的
/// 补漏):它们不携带 provider 维度,会**唯一命中另一个 provider** 的同名
/// 模型行 —— 生产上那是「把模型切到别的 provider」。完整锚点定位不到或不
/// 唯一 → `unsupported`,**不得猜测**。
///
/// **没有目录目标**(`Ok(None)`)→ 只用旧口径的两个候选(别名尾段 /
/// 完整别名)。这条口径**只供显式的 legacy / test / live 会话**:生产会话
/// 解析失败一律 `Err`(fail-closed),绝不进到这里。
///
/// picker 搜索框里打进去的**候选标签**必须是安全文本(2026-10-30
/// review M4):自定义显示名是自由文本,原样打进 agent TUI 的输入框时,
/// 控制字符 / 不可见双向字符等于给了注入口(与
/// `validate_agent_command_text` 同款纪律,共用同一份判定)。
///
/// U+2028 / U+2029(Unicode 行/段分隔符)的 General_Category 是 Zl / Zp,
/// **不是** Cc,`is_control` 判不到 —— 但它们同样破坏「单行」约束
/// (打进搜索框会把输入行截断)。
///
/// **共享闸**:凡是要**打进 agent TUI 输入框**的文本都走这一道判定 ——
/// picker 候选标签 / picker 搜索过滤词 / 直参别名(`/model <别名>`)。
/// provider 名、模型 id、slug 都是**用户自由文本**(模型库写盘漏斗不
/// 校验它们),控制字符 / 不可见双向字符原样打进去等于给输入行一个注入口。
pub(crate) fn is_safe_picker_label(label: &str) -> bool {
    !label.chars().any(|c| {
        crate::interaction_watch_tauri::is_forbidden_command_char(c)
            || matches!(c as u32, 0x2028 | 0x2029)
    })
}

/// 只读原生探测用的目录行(Task 6J):别名 + 该行在 picker 里的候选标签。
///
/// 探测是「✔ 行 → 别名」的**反查**:候选标签与字段 apply 的
/// [`alias_candidates`] 完全同形(自定义显示名优先、完整行锚点兜底),
/// 保证「探测读到的行」与「apply 能定位的行」是同一套锚点口径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProbeModelRow {
    pub alias: String,
    pub labels: Vec<String>,
}

/// 从模型库快照构建探测行(纯函数;可回归)。
///
/// 目录解析冲突的行(锚点不全局唯一)**不进**探测行 —— 与字段 apply
/// fail-closed 同立场:✔ 落在这种行上时探测返回 `"unknown"`,绝不猜。
pub(crate) fn probe_model_rows(
    providers: &[crate::model_library::ModelProvider],
) -> Vec<ProbeModelRow> {
    let mut rows = Vec::new();
    for provider in providers {
        for model in &provider.models {
            let alias = crate::model_library::provider_model_alias(provider, model);
            let Ok(target) = resolve_model_target_from_providers(&alias, providers) else {
                continue;
            };
            rows.push(ProbeModelRow {
                labels: alias_candidates(&alias, Some(&target)),
                alias,
            });
        }
    }
    rows
}

/// 两个候选都定位不到 → 该 picker 没有这个目标。
pub(crate) fn alias_candidates(alias: &str, target: Option<&ModelTarget>) -> Vec<String> {
    let trimmed = alias.trim();
    let mut out = Vec::new();
    let mut push = |value: &str| {
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        // 2026-10-30(review M4):候选标签会被**打进 picker 的搜索框**
        // (`RuntimeKey::Text`),而自定义显示名是自由文本 —— 控制字符 /
        // 不可见双向字符原样打进去等于给 TUI 一个注入口。模型库写盘漏斗
        // 不校验 display_name(改那层会让存量条目存不下去),所以在**进
        // TUI 之前**这一道拦:不安全标签直接丢弃,候选空了就走
        // `unsupported`(fail-closed,零按键)。
        if !is_safe_picker_label(value) {
            return;
        }
        if !out.iter().any(|existing| existing == value) {
            out.push(value.to_string());
        }
    };
    match target {
        Some(target) => {
            // 自定义显示名会**整条替换**行上的文字 —— 它是那一行唯一的锚点,
            // 必须排在最前(否则模型 id / provider 名在行上根本不存在)。
            if let Some(display_name) = target.display_name.as_deref() {
                push(display_name);
            }
            push(&target.display);
        }
        None => {
            // 旧口径(只供显式 legacy / test / live 会话):别名尾段(slug)、
            // 完整别名。
            if let Some((_, tail)) = trimmed.rsplit_once('/') {
                push(tail);
            }
            push(trimmed);
        }
    }
    out
}

/// `open_picker` 失败收尾的**零正文结构诊断**(固定短码闭集)。
///
/// 现场需要的只是四个布尔 —— 命令正文是否还在屏上(仍留在 composer)、
/// 标题 evidence 是否出现、footer 是否出现、picker 锚点是否出现过。
/// **只做包含匹配,绝不输出行内容、正文或键值**;输出只有预定义 token,
/// 不改变任何判据。
pub(crate) fn picker_tail_tokens(
    screen: &str,
    command_text: Option<&str>,
    evidence: &[&str],
    footer: &[&str],
    anchors_present: bool,
) -> Vec<&'static str> {
    let mut out = Vec::with_capacity(4);
    match command_text {
        // 与重发判定同一谓词:命令正文还在屏上 = Enter 被 TUI 吞掉。
        Some(text) if screen.lines().any(|line| token_contains(line, text)) => {
            out.push("picker_tail_body_present");
        }
        Some(_) => out.push("picker_tail_body_consumed"),
        // 没有 Text 键(不是命令正文形态):不臆造 present/consumed。
        None => out.push("picker_tail_body_unknown"),
    }
    // 标题 / footer 用与 `discover_region` 完全相同的匹配口径(大小写无关
    // 的普通包含),避免「诊断说在、区域判据说不在」的第二种口径。
    let contains_any = |needles: &[&str]| {
        needles.iter().any(|needle| {
            let needle = needle.to_lowercase();
            screen
                .lines()
                .any(|line| line.to_lowercase().contains(&needle))
        })
    };
    out.push(if contains_any(evidence) {
        "picker_tail_title_present"
    } else {
        "picker_tail_title_missing"
    });
    out.push(if contains_any(footer) {
        "picker_tail_footer_present"
    } else {
        "picker_tail_footer_missing"
    });
    out.push(if anchors_present {
        "picker_tail_anchors_present"
    } else {
        "picker_tail_anchors_absent"
    });
    out
}

/// 在画面里定位目标标签所在的行(限定在 picker 区域里)。
///
/// - 所有候选合计一个命中行都没有 → `unsupported`(该 picker 不提供这个目标);
/// - 所有候选合计命中多行 → `unsupported`(无法全局唯一定位,宁可不按)。
///   同一行被多个候选命中仍算唯一。
///
/// `exclude` 是小写子串黑名单(命中即跳过该行)—— 例如 Claude 的
/// 「Default (recommended)」那行说明里带着网关别名,它是「新会话默认
/// 模型」而不是某个模型的标识行。
pub(crate) fn locate_row(
    screen: &str,
    labels: &[String],
    exclude: &[&str],
    region: PickerRegion,
) -> Result<RowMatch, FieldError> {
    let mut hits: Vec<RowMatch> = Vec::new();
    for label in labels {
        for (index, line) in region.lines(screen) {
            let lower = line.to_lowercase();
            if exclude.iter().any(|e| lower.contains(*e)) {
                continue;
            }
            if token_contains(line, label) && !hits.iter().any(|hit| hit.index == index) {
                hits.push(RowMatch {
                    index,
                    label: label.clone(),
                });
            }
        }
    }
    if hits.len() == 1 {
        return Ok(hits.remove(0));
    }
    Err(FieldError::unsupported())
}

/// 行首(去掉缩进后)是否以某个焦点标记开头。
pub(crate) fn line_starts_with_marker(line: &str, markers: &[&str]) -> bool {
    let trimmed = line.trim_start();
    markers.iter().any(|m| trimmed.starts_with(m))
}

/// 画面里是否有**行首**焦点标记。
///
/// 不是整屏子串 —— 正文 / 代码 / 回放里出现的 `❯` 不算焦点标记
/// (拿它当「picker 还开着」的证据会误判:回放里一句「按 ❯ 选择」就
/// 能把清理判成失败,后面的字段全被无辜拦下)。
pub(crate) fn screen_has_focus_marker(screen: &str, markers: &[&str]) -> bool {
    screen
        .lines()
        .any(|line| line_starts_with_marker(line, markers))
}

/// 画面里是否有**行首**标题锚点(大小写不敏感)。
///
/// 标题锚点必须落在**行首**:Claude 空闲状态行里的 `High effort
/// (default)` 是正文,不是 picker 的标题行(`Effort`)。
pub(crate) fn screen_has_title_anchor(screen: &str, titles: &[&str]) -> bool {
    screen.lines().any(|line| {
        let trimmed = line.trim_start().to_lowercase();
        titles.iter().any(|title| {
            let title = title.trim().to_lowercase();
            !title.is_empty() && trimmed.starts_with(&title)
        })
    })
}

/// 行首是否带焦点标记(实测:Claude / Kimi 的 picker 用 `❯`)。
pub(crate) fn has_focus_marker(line: &str, markers: &[&str]) -> bool {
    let trimmed = line.trim_start();
    markers
        .iter()
        .any(|m| trimmed.starts_with(m) && !trimmed[m.len()..].trim().is_empty())
}

/// 画面里带焦点标记的行号(没有 → None = picker 失步或该 picker 无焦点
/// 标记)。
pub(crate) fn focused_row(screen: &str, markers: &[&str], region: PickerRegion) -> Option<usize> {
    region
        .lines(screen)
        .find(|(_, line)| has_focus_marker(line, markers))
        .map(|(index, _)| index)
}

/// 焦点标记所在槽位之后的**内容起始列**(字符列)。
///
/// picker 把焦点画在固定宽度的槽位里(`❯ ` / `  `),所以焦点行与普通行
/// 的内容起始列相同 —— 用它把「结果行」与「标题 / 说明 / 页脚」区分开。
pub(crate) fn content_column(line: &str, markers: &[&str]) -> Option<usize> {
    let chars: Vec<char> = line.chars().collect();
    let start = chars.iter().position(|c| !c.is_whitespace())?;
    for marker in markers {
        let marker_chars: Vec<char> = marker.chars().collect();
        if chars[start..].starts_with(&marker_chars[..]) {
            let mut column = start + marker_chars.len();
            while column < chars.len() && chars[column] == ' ' {
                column += 1;
            }
            return Some(column);
        }
    }
    Some(start)
}

/// 区域里的「结果行」= 内容起始列与焦点行一致的非空行。
///
/// 用来判定「过滤后是不是只剩一个可选结果」—— 标题 / 说明 / 分组头 /
/// 「N more」提示的缩进都与结果行不同,不会混进来。
pub(crate) fn result_rows(
    screen: &str,
    markers: &[&str],
    region: PickerRegion,
    column: usize,
) -> Vec<usize> {
    region
        .lines(screen)
        .filter(|(_, line)| {
            !line.trim().is_empty() && content_column(line, markers) == Some(column)
        })
        .map(|(index, _)| index)
        .collect()
}

/// 行里是否带「当前值」标记(实测:Claude 模型行用 `✔`、OpenCode 用 `●`)。
pub(crate) fn has_current_marker(line: &str, markers: &[&str]) -> bool {
    markers.iter().any(|m| line.contains(m))
}

/// 「/ 命令菜单」证据(per-adapter opt-in)。
///
/// Kimi Code 收到 `/model` 正文后会把命令菜单**重绘**出来:旧帧是
/// composer 里的命令正文,新帧才是菜单(实测 2026-11-11 真机帧,run
/// c859c47adb65 的同一 pane):
///
/// ```text
///  │   → model            Switch LLM model          │
///  │     secondary-model  Configure the             │
/// ```
///
/// 开 picker 的 Enter **必须**基于新帧发:旧帧证明不了 Enter 会落在哪条
/// 命令上,提交时还会被写闸按「屏幕已变」拒掉。
#[derive(Debug, Clone, Copy)]
pub(crate) struct CommandMenuEvidence {
    /// 菜单里被高亮的那一行带的标记(实测 `→`)。
    pub highlight: &'static str,
    /// 高亮行必须带的命令名(实测 `model`;小写)。
    pub command: &'static str,
}

/// 一帧是否证明「同一个 `/` 命令菜单」+「唯一高亮行就是目标命令」。
///
/// 判据(全部来自**同一帧**):
/// - 高亮标记**有且只有一处**(两处 → 歧义,证明不了);
/// - 高亮标记**后面紧跟**目标命令(标记落在别的命令上 → 证明不了)。
///
/// 命令回显(composer 里的 `/model`)证明不了:它没有高亮标记。
pub(crate) fn command_menu_proven(screen: &str, menu: &CommandMenuEvidence) -> bool {
    let mut highlighted: Option<String> = None;
    for line in screen.lines() {
        let Some(command) = highlighted_command(line, menu.highlight) else {
            continue;
        };
        if highlighted.is_some() {
            // 高亮出现两处 → 歧义 → 证明不了(宁可不按)。
            return false;
        }
        highlighted = Some(command);
    }
    highlighted.as_deref() == Some(menu.command)
}

/// 高亮标记之后**紧跟**的命令名(小写);标记不在行内 → `None`。
fn highlighted_command(line: &str, highlight: &str) -> Option<String> {
    let position = line.find(highlight)? + highlight.len();
    let rest = line[position..].trim_start();
    let token: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
    if token.is_empty() {
        return None;
    }
    Some(token.to_lowercase())
}

/// 打开序列 → (正文键, 提交键)。
///
/// 形态:**恰好一个** `Text` + **最后一个** `Enter`。形态不符 → `None`
/// (调用方 fail closed —— 不猜「哪一键才是选菜单的那一下」)。
fn split_command_keys(keys: &[RuntimeKey]) -> Option<(RuntimeKey, RuntimeKey)> {
    let (last, rest) = keys.split_last()?;
    if !matches!(last, RuntimeKey::Enter) {
        return None;
    }
    if rest.len() != 1 {
        return None;
    }
    match rest.first() {
        Some(RuntimeKey::Text(_)) => Some((rest[0].clone(), RuntimeKey::Enter)),
        _ => None,
    }
}

/// 选择器型字段的执行计划(数据层:每家 agent 一份)。
#[derive(Debug, Clone)]
pub(crate) struct PickerSpec {
    /// **页脚整行缺失时**用弹层底部分隔线当下界(窄终端截断页脚)。
    ///
    /// 这是 per-adapter 的**显式 opt-in**:只有拿到真实窄终端帧证明的适配器
    /// 才允许开(独立审查 I4:共享开启会截掉 Codex/OpenCode 的目标行)。
    pub separator_when_footer_missing: bool,
    /// 打开 picker 的按键序列(例如 `/model` + Enter)。
    pub open: Vec<RuntimeKey>,
    /// 提交键。
    ///
    /// **Claude 用 `Char('s')`、Kimi 用 `Alt('s')`** —— 实测两家的页脚都
    /// 写明「s to use this session only」/「Alt+S session-only」,而
    /// `Enter` 会把选择写成**新会话默认值**(全局副作用)。
    pub commit: RuntimeKey,
    /// 目标标签候选(按优先级排列)。
    pub labels: Vec<String>,
    /// 排除行(小写子串)。
    pub exclude: Vec<&'static str>,
    /// 焦点标记(行首);空 = 该 picker 不提供焦点标记(焦点无法用纯文本
    /// 表达 → 一律不提交,见 [`focus_picker_row`]）。
    pub focus_markers: Vec<&'static str>,
    /// picker 的原生标题(实测文案)—— 区域发现的**证据**;证据缺失 =
    /// 没看到原生选择器 → `unsupported`,绝不退回整屏匹配。
    pub evidence: &'static [&'static str],
    /// picker 的原生页脚提示(实测文案)—— 区域的下界 + **独立**证据。
    pub footer: &'static [&'static str],
    /// 清理证明用的焦点标记(独立证据)。
    ///
    /// 空 = 该 agent 的**输入框也用同样的标记**(实测 Claude 的 composer
    /// 提示符就是 `❯`),整屏查会误判 → 该家只靠页脚证明。
    pub close_markers: Vec<&'static str>,
    /// 是否支持「输入过滤」兜底(目标不在可见区时用)。
    pub filterable: bool,
    /// 「/ 命令菜单」证据(per-adapter opt-in)。
    ///
    /// 声明了它 = 该 agent 的打开序列是「正文 → `/` 命令菜单 → Enter」:
    /// Enter 必须基于**一帧证明菜单**的新鲜画面发(旧帧是正文回显,证明
    /// 不了焦点,提交时还会被写闸按「屏幕已变」拒掉)。空 = 该 agent 没有
    /// 命令菜单这一层,沿用既有形态。
    pub command_menu: Option<CommandMenuEvidence>,
}

/// 在 picker 里把焦点落到目标行(不提交 —— 提交与核验由调用方决定)。
///
/// 三条硬纪律:
/// 1. **区域发现失败即 unsupported** —— 没有原生 picker 的证据就绝不
///    拿 composer / 回放里的文字当选择器行;
/// 2. **焦点必须能用纯文本表达** —— 没有焦点标记的 picker(OpenCode 的
///    对话框把焦点画成背景色)一律不提交:没法证明 Enter 会落在哪一行;
/// 3. **过滤必须真的收窄到唯一结果** —— 「有任何一行消失」不算数(输入
///    回显消失也算),必须「结果行只剩一行」且「焦点就在那一行」。
/// `wait_for_content = false` 是共享默认(画面已就绪);Kimi 模型传 true,
/// 首屏可能只画标题/页脚(内容行后到),先等**任意内容行**(焦点行)就绪,
/// 再定位/过滤 —— 目标在折叠区时不能要求目标行先出现(那会把首屏外目标
/// 误判成 unsupported)。
pub(crate) fn focus_picker_row(
    drv: &mut Driver,
    spec: &PickerSpec,
    wait_for_content: bool,
) -> Result<RowMatch, FieldError> {
    focus_picker_row_with(drv, spec, wait_for_content)
}

/// Kimi 模型专用:先等内容行就绪再定位/过滤。
pub(crate) fn focus_picker_row_with_content_wait(
    drv: &mut Driver,
    spec: &PickerSpec,
) -> Result<RowMatch, FieldError> {
    focus_picker_row(drv, spec, true)
}

fn focus_picker_row_with(
    drv: &mut Driver,
    spec: &PickerSpec,
    wait_for_content: bool,
) -> Result<RowMatch, FieldError> {
    // 焦点标记是硬前提(焦点无法用纯文本表达 → 不提交):连 picker 都不开。
    if spec.focus_markers.is_empty() {
        return Err(FieldError::unsupported());
    }
    let screen = drv.open_picker(
        &spec.open,
        spec.evidence,
        spec.footer,
        &spec.close_markers,
        spec.separator_when_footer_missing,
        spec.command_menu.as_ref(),
    )?;
    // 记下**实际看到过**的锚点 —— 闭合证明的依据(见 [`Driver::observe_picker_anchors`])。
    drv.observe_picker_anchors(&screen);
    // 内容行后到的首屏:先等任意焦点行出现,再定位/过滤。只读、有界;
    // 不要求目标行可见 —— 首屏外目标仍交给下面的过滤兜底。
    let screen = if wait_for_content {
        drv.wait_for_ready(&screen, |frame| picker_has_content_rows(frame, spec))?
    } else {
        screen
    };
    let region = discover_region(
        &screen,
        spec.evidence,
        spec.footer,
        spec.separator_when_footer_missing,
    )
    .ok_or_else(|| {
        crate::verify_trace::log_driver_gate("driver_region_not_found");
        FieldError::unsupported()
    })?;
    // 目标行先在可见区里找;找不到(可能在折叠区)才走过滤兜底 ——
    // **过滤后的画面必须继续传给导航**(用过滤前的旧画面会永远定位失败)。
    let (screen, filtered) = match locate_row(&screen, &spec.labels, &spec.exclude, region) {
        Ok(_) => (screen, None),
        Err(err) => {
            crate::verify_trace::log_driver_gate("driver_row_not_found");
            if !spec.filterable {
                return Err(err);
            }
            // **传入已经拿到的 picker 画面**(2026-10-30 最终评审
            // IMPORTANT 1):重新「观察一次」只会等到超时 —— 真实会话的
            // `read_screen_within` 只在画面**变化**时返回,稳定的 picker
            // 画面永远等不到变化 → 单步超时 → 字段误判失败。
            let (frame, matched) = filter_to_target(drv, spec, region, &screen)?;
            (frame, Some(matched))
        }
    };
    // 过滤契约已经证明「唯一目标 + 焦点就在它身上」—— 不能再对过滤后的
    // 整区域跑 `locate_row`:搜索框回显(`Search: <label>`)会命中同一标签,
    // 被当成第二行(真实 run b7d8dd2ba305 的 Kimi 首屏外目标)。
    if let Some(matched) = filtered {
        return Ok(matched);
    }
    navigate_to_target(drv, spec, &screen)
}

/// picker 是否已经画出**任意内容行**(焦点行)。
///
/// 只用于「内容行后到」的有界等待;不要求目标行可见 —— 首屏外目标仍走
/// 过滤兜底。标题/页脚先到、选项行后到的原生帧在这里返回 false。
pub(crate) fn picker_has_content_rows(screen: &str, spec: &PickerSpec) -> bool {
    let Some(region) = discover_region(
        screen,
        spec.evidence,
        spec.footer,
        spec.separator_when_footer_missing,
    ) else {
        return false;
    };
    focused_row(screen, &spec.focus_markers, region).is_some()
}

/// 过滤兜底:输入目标标签 → 要求「结果行恰好剩一行」且「焦点就在那一行」。
///
/// - 过滤没让结果行变少 → **no-op filter** → 不提交;
/// - 结果行还剩多行(含「目标 + 另一个结果」)→ 歧义 → 不提交;
/// - 焦点不在这唯一结果上 → 不提交。
fn filter_to_target(
    drv: &mut Driver,
    spec: &PickerSpec,
    region: PickerRegion,
    screen: &str,
) -> Result<(String, RowMatch), FieldError> {
    // 画面由调用方传入(打开 picker 时已经读到的那一帧)—— **不再观察
    // 一次**:稳定画面观察不到变化 → 真实会话会等满单步时限再报超时
    // (2026-10-30 最终评审 IMPORTANT 1)。
    let focused = focused_row(screen, &spec.focus_markers, region).ok_or_else(|| {
        // 有区域但还没有焦点行 = 内容行没画出来 / 读不到 —— 不是数据层
        // 结论(2026-11-17 run b7d8dd2ba305:首屏只画标题/页脚)。
        crate::verify_trace::log_driver_gate("filter_focus_missing_initial");
        FieldError::verify_failed()
    })?;
    // 焦点行必须非空:`content_column` 取不到内容起始列 = 整行空白
    // (聚焦到一行空行说明画面没渲染出选项)。2026-10-30 review M1:算出来
    // 的列号本身没有消费方(模型校验改用 picker 行级「current 标记」证据),
    // 只保留这道闸 —— 语义不变,不再留一个没人用的绑定。
    if content_column(
        screen.lines().nth(focused).unwrap_or_default(),
        &spec.focus_markers,
    )
    .is_none()
    {
        crate::verify_trace::log_driver_gate("filter_content_column_missing_initial");
        return Err(FieldError::verify_failed());
    }
    // 过滤前的结果行只作参考(不再拿「总数是否变少」当判据 —— 见下面)。
    // 用目标标签本身当过滤词(别名候选里已经算好的那一个)。
    // 过滤词:优先用「当前可见的行里能命中」的那个候选;都不命中时用
    // 第一个候选(模型 id)—— 目标本来就不在可见区(在折叠区里),过滤
    // 正是把它捞出来的手段。
    let label = spec
        .labels
        .iter()
        .find(|label| {
            region
                .lines(screen)
                .any(|(_, line)| token_contains(line, label))
        })
        .or_else(|| spec.labels.first())
        .cloned()
        .ok_or_else(|| {
            crate::verify_trace::log_driver_gate("filter_label_missing");
            FieldError::unsupported()
        })?;
    let after = drv
        .press(RuntimeKey::Text(label.clone()))
        .inspect_err(|_| {
            crate::verify_trace::log_driver_gate("filter_press_failed");
        })?;
    let region = discover_region(
        &after,
        spec.evidence,
        spec.footer,
        spec.separator_when_footer_missing,
    )
    .ok_or_else(|| {
        // 过滤后的帧丢了 picker 区域 = 读不到 / 过渡帧,不是数据层结论。
        crate::verify_trace::log_driver_gate("filter_region_missing_after");
        FieldError::verify_failed()
    })?;
    let focused = focused_row(&after, &spec.focus_markers, region)
        // 过滤后没有焦点行 = 列表被清空 = 这个 picker 没有这个目标。
        .ok_or_else(|| {
            crate::verify_trace::log_driver_gate("filter_focus_missing_after");
            FieldError::unsupported()
        })?;
    let column = content_column(
        after.lines().nth(focused).unwrap_or_default(),
        &spec.focus_markers,
    )
    .ok_or_else(|| {
        crate::verify_trace::log_driver_gate("filter_content_column_missing_after");
        FieldError::verify_failed()
    })?;
    let after_rows = result_rows(&after, &spec.focus_markers, region, column);
    if after_rows.is_empty() {
        // 过滤把列表清空了 → 这个 picker 根本没有这个目标。
        crate::verify_trace::log_driver_gate("filter_rows_empty");
        return Err(FieldError::unsupported());
    }
    // 判据 =「**匹配目标标签的行**是否唯一,且焦点就在它身上」。
    //
    // 刻意**不**用「结果行总数是否变少」当判据(2026-10-30 真机验收):
    // 真实 Kimi 布局里,可见区本来可能只有目标之外的少数几行 —— 过滤
    // 前后**结果行总数**不变(1 → 1),按总数判「没收窄」会把真过滤误杀
    // 成失败(而真机上恰恰是这个形态:目标在折叠区,可见区只有别的行)。
    //
    // 「过滤是 no-op」(输入被回显、列表没动)依然被挡住:那时匹配目标
    // 标签的行数为 0。
    let matching: Vec<usize> = after_rows
        .iter()
        .copied()
        .filter(|index| token_contains(after.lines().nth(*index).unwrap_or_default(), &label))
        .collect();
    if matching.len() != 1 || matching[0] != focused {
        crate::verify_trace::log_driver_gate("filter_not_unique");
        return Err(FieldError::verify_failed());
    }
    // 目标行必须唯一落在**结果行**上。搜索框会回显过滤词
    // (`Search: <完整锚点>`),整区域 `locate_row` 会把回显当成第二行 ——
    // 真实 run b7d8dd2ba305 的 Kimi 首屏外目标正是被这一步挡住
    // (`filter_locate_after`)。只扫 `after_rows`(与焦点同一内容列):
    // 搜索回显 / 计数行 / 页脚都不参与。
    let mut matched: Option<String> = None;
    let mut hit_rows: Vec<usize> = Vec::new();
    for index in after_rows.iter().copied() {
        let line = after.lines().nth(index).unwrap_or_default();
        let lower = line.to_lowercase();
        if spec.exclude.iter().any(|token| lower.contains(*token)) {
            continue;
        }
        if let Some(label) = spec.labels.iter().find(|label| token_contains(line, label)) {
            hit_rows.push(index);
            if matched.is_none() {
                matched = Some((*label).clone());
            }
        }
    }
    hit_rows.sort_unstable();
    hit_rows.dedup();
    if hit_rows.len() != 1 || hit_rows[0] != focused {
        crate::verify_trace::log_driver_gate("filter_locate_after");
        return Err(FieldError::verify_failed());
    }
    // 返回**过滤后的画面 + 命中行** —— 调用方不再对整区域重新定位。
    Ok((
        after,
        RowMatch {
            index: focused,
            label: matched.unwrap_or_default(),
        },
    ))
}

/// 按焦点标记把焦点移到目标行(每步重读画面、重定位目标行)。
pub(crate) fn navigate_to_target(
    drv: &mut Driver,
    spec: &PickerSpec,
    screen: &str,
) -> Result<RowMatch, FieldError> {
    let mut screen = screen.to_string();
    for _ in 0..RUNTIME_MAX_STEPS {
        let region = discover_region(
            &screen,
            spec.evidence,
            spec.footer,
            spec.separator_when_footer_missing,
        )
        .ok_or_else(FieldError::verify_failed)?;
        let target = locate_row(&screen, &spec.labels, &spec.exclude, region)
            .map_err(|_| FieldError::verify_failed())?;
        let focused = focused_row(&screen, &spec.focus_markers, region)
            .ok_or_else(FieldError::verify_failed)?;
        if focused == target.index {
            return Ok(target);
        }
        let key = if focused < target.index {
            RuntimeKey::Down
        } else {
            RuntimeKey::Up
        };
        screen = drv.press(key)?;
    }
    Err(FieldError::verify_failed())
}

/// 按固定顺序(模型 → 思考 → Permission)执行补丁,逐字段结算。
///
/// 部分成功不回滚(spec §8):已核验生效的字段进 `applied`,失败的字段
/// 进 `failed`;**不宣称整批失败,也不回滚已生效的字段**。
///
/// 失败后若可能残留 picker → 尽力发一次 Escape;**Escape 之后必须读到
/// 一屏能证明 picker 已经关掉的画面**才继续下一个字段 —— 关不掉就停手,
/// 并把**没有执行**的字段显式标成失败(不假装它们跑过)。
pub(crate) fn apply_in_order(
    session: &mut dyn RuntimeSession,
    agent_id: &str,
    patch: &RuntimeConfigPatch,
    mut run_field: impl FnMut(&mut Driver, RuntimeConfigField, &str) -> Result<(), FieldError>,
) -> RuntimeConfigOutcome {
    let mut outcome = RuntimeConfigOutcome::default();
    let mut drv = Driver::new(session, agent_id);
    let requested = patch.requested();
    let mut index = 0usize;
    while index < requested.len() {
        let (field, value) = requested[index].clone();
        drv.begin_field(requested.len() - index);
        let result = if drv.field_remaining().is_zero() {
            Err(FieldError::verify_failed())
        } else {
            run_field(&mut drv, field, &value)
        };
        match result {
            Ok(()) => outcome.applied.push(field),
            Err(err) => {
                outcome.failed.push(RuntimeFieldFailure {
                    field,
                    code: err.code.to_string(),
                    evidence: err.evidence,
                });
                if err.code == RUNTIME_ERR_INSTANCE_CHANGED {
                    // 实例已换:旧意图作废,不再往新实例里写。
                    break;
                }
            }
        }
        // 字段结束后:picker 必须已经被证明关掉了 —— 否则**不许**让下一个
        // 字段往还开着的 picker 里打字(提交被忽略时尤其会踩到)。
        if drv.picker_open() && !close_picker(&mut drv) {
            // 关不掉 → 停手,后面的字段**没有执行** → 显式失败。
            for (pending_field, _) in requested.iter().skip(index + 1) {
                outcome.failed.push(RuntimeFieldFailure {
                    field: *pending_field,
                    code: FieldError::cleanup_failed().code.to_string(),
                    evidence: None,
                });
            }
            break;
        }
        index += 1;
    }
    outcome.status = drv.verified_status().unwrap_or_default();
    outcome
}

/// 关闭可能残留的 picker:发 Escape,然后读一屏确认 picker 真的没了。
///
/// 闭合证明有两条腿:
/// 1. **锚点全没了** —— 声明的独立证据(页脚 / 行首焦点标记)不在屏上,
///    并且(观测到过的)标题锚点也不在屏上。**纯否定**的证明(只查
///    「声明的证据不在了」)在文案漂移时是空证 —— 所以正向的标题锚点
///    也要一起查(见 [`Driver::picker_anchors_present`]);
/// 2. **兜底** —— 什么都没观测到(标题与独立证据都没认出来 = 这个
///    版本根本没有这个控件 / 弹层压根没渲染)时,保留 round 3 的能力级
///    兜底:「没有独立证据」= 没有 picker。
///
/// 返回 false = 没关干净或读屏失败 → 调用方必须停手。
pub(crate) fn close_picker(drv: &mut Driver) -> bool {
    // **直接用 Escape 那一帧**(2026-10-30 最终评审 IMPORTANT 1):
    // 旧实现把 Escape 返回的画面丢掉、再「观察一次」—— 真实会话里
    // picker 已经关了、画面稳定不变 → 观察必然等满单步时限 → 报超时 →
    // 判成「没关干净」→ 后续字段全被无辜拦下。
    //
    // Escape 之后画面若真的变了(picker 关掉了),`press` 返回的就是
    // 关闭后的那一帧;若没变(Escape 被忽略),`press` 直接报超时 ——
    // 同样判成没关干净。
    let screen = match drv.press(RuntimeKey::Escape) {
        Ok(screen) => screen,
        // 读屏失败 / 画面没变 → 证明不了 → 判成没关干净。
        Err(_) => return false,
    };
    // 还有锚点在屏上 → 没关干净。
    if drv.picker_anchors_present(&screen) {
        return false;
    }
    // 什么都没留下 → picker 已经不在了(可能压根没开起来)。
    drv.picker_open = false;
    drv.session.confirm_native_picker_closed(&screen);
    true
}

/// 状态栏观测值与目标值是否一致(大小写不敏感;枚举值按空白折叠)。
///
/// **逐字相等**这一种口径:2026-10-30(review M1)此前还有第二种
/// 「观测值含目标 token」的模式,模型校验改用 picker 行级「current 标记」
/// 证据后已无调用方(死代码)—— 模型别名比对照旧走
/// [`token_contains`](crate::agents::runtime_config) 的 token 边界口径,
/// 不经这里。
pub(crate) fn status_matches(observed: &str, target: &str) -> bool {
    // 枚举值:分隔符归一(`never_ask` ≡ `never ask`)。
    let normalize = |value: &str| value.trim().to_lowercase().replace(['-', '_'], " ");
    normalize(observed) == normalize(target)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) fn kimi_picker_screens_for_input_phase() -> (String, String) {
    tests::kimi_picker_screens_for_input_phase()
}
