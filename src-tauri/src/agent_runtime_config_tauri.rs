//! 运行中 Agent 实例级运行时配置 —— Tauri 命令壳与真实 PTY 会话
//! (2026-10-29,spec docs/superpowers/specs/2026-10-29-agent-runtime-config-design.md §6/§7;
//! 2026-10-30 Task 4 fix round 1:写入域统一 / 实例身份 / 已验证状态逐字段)。
//!
//! 三层职责:
//!
//! - **命令壳** [`agent_runtime_config_apply`]:IPC 入口(顶层参数
//!   camelCase、内层 struct 字段 snake_case),做值校验、生产核验通道
//!   闸、每 pane 单飞,并把已验证状态写回 registry、扇出到既有
//!   `tui:interaction` 链;
//! - **真实会话** [`PtyRuntimeSession`]:把 `RuntimeSession` 的抽象落到
//!   真实 tab —— 身份 / 空闲在**写入域内重采当前画面**裁决,写入 /
//!   读屏 / 状态读都有**在途硬上限**;
//! - **生产核验通道表** [`production_verified_fields`]:哪些字段在生产上
//!   拿得到生效证据 —— 拿不到的一律字段级 `unsupported`,绝不凭任意
//!   屏幕文字宣称生效。
//!
//! **写入域**(`kaya_core::pty::PaneWriteDomain`):同一个 pane 的所有写
//! 路径(用户终端输入 / chat slash 转发 / 运行时配置 / LLM terminal_write)
//! 共用一把 per-pane 域 —— 运行时配置整段 picker 操作(导航 → 读屏 →
//! 提交)持有一份租约,期间别的写路径进不来,字节不交叉。
//!
//! **实例身份**(`kaya_core::agents::instance`):前台进程 id + 启动时间。
//! 「同 agent 换实例」(旧 Claude Code 退出、另一个顶上)agent_id 不变,
//! 但实例代号必变 —— 每次写入与每次核验前都复核。
//!
//! **隐私**:app_log 只记 `{tab_id, agent_id, fields, result}`(元数据),
//! 不记模型别名、思考档位、Permission 取值,更不记选择器正文或终端内容。
//!
//! **边界**:不改全局 binding、不写全局配置、不重启、不 `/reload`、
//! 不碰 keychain、不扩大远程控制面(远程仍是只读)。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tauri::{Emitter, Manager};

use kaya_core::agents::catalog::{load_catalog, Catalog};
use kaya_core::agents::instance::{foreground_instance, process_started_at, InstanceIdentity};
use kaya_core::agents::running::{FgMatch, ProcRow};
use kaya_core::agents::state_registry::{self, AgentRunState, AgentStateRegistry};
use kaya_core::coordination::engine::CoordinationEngine;
use kaya_core::coordination::model::{AgentInstanceKey, SchedulingAuthority};
use kaya_core::coordination::runtime_config::{RuntimeConfigLease, RuntimeConfigSettlement};
use kaya_core::llm::driving_roster;
use kaya_core::llm::scrub::ScrubLevel;
use kaya_core::pty::interaction_watch::{AgentUiStatus, InteractionWatcher};
use kaya_core::pty::pane_writer::{PaneWriteDomain, PaneWriteGuard, WriteError};
use kaya_core::pty::screen::StyledRuntimeScreen;
use kaya_core::pty::screen_frame::ScreenFrame;
use kaya_core::pty::session::SharedWriter;
use kaya_core::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};
use kaya_core::pty::TerminalHistoryStore;

use crate::agent_runtime::{
    encode_runtime_key, execute_runtime_patch, RuntimeExecutionGuard, RuntimeExecutions,
    RuntimeKey, RuntimeSession, RuntimeSessionState, RUNTIME_SESSION_ERR_GONE,
    RUNTIME_SESSION_ERR_UNAVAILABLE,
};
use kaya_core::agents::runtime_config::{
    normalize_runtime_patch, ModelTarget, RuntimeConfigField, RuntimeConfigOutcome,
    RuntimeConfigPatch, RuntimeFieldFailure, RUNTIME_ERR_BUSY, RUNTIME_ERR_INSTANCE_CHANGED,
    RUNTIME_ERR_INVALID_VALUE, RUNTIME_ERR_NOT_IDLE, RUNTIME_ERR_UNSUPPORTED,
    RUNTIME_ERR_VERIFY_FAILED, RUNTIME_ERR_WAITING,
};

/// 状态栏解析用的尾部行数(与 watcher 的 `TAIL_LINES` 同口径:审批弹窗
/// 与状态行都在尾部;整屏解析会把历史回放里的同名行当状态栏)。
const RUNTIME_TAIL_LINES: usize = 15;

/// **在途写入**的硬上限(spec §6.2「有界总时长」+ Task 4 硬要求)。
///
/// 写入经写入域的有界写:超时即中止本次执行(不再发后续按键)。域在这次
/// 在途写真的结束之前**不放行**下一次写 —— 迟到的字节绝不落进下一次
/// 操作(见 `kaya_core::pty::PaneWriteDomain`)。
const RUNTIME_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// 画面读取的硬上限(一次读:取锁 → 渲染)。瞬时超时**可重试**,不当成
/// 「实例已换」。
const RUNTIME_SCREEN_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// 画面轮询间隔(`read_screen_within` 的单步等待实现)。
const RUNTIME_SCREEN_POLL: Duration = Duration::from_millis(40);

/// 画面变化后的沉降等待(TUI 分几帧把弹层画出来时,返回第一帧会把
/// 「半张 picker」交给适配器)。
const RUNTIME_SCREEN_SETTLE: Duration = Duration::from_millis(60);

/// 身份**瞬时不可得**时的有界重试窗口(域外)**上界**。
///
/// 域外复核要**两次**前台采样(每次 fork 一次 `ps -axo` + proc_pidinfo):
/// 真机上单次观察可超过旧的固定 400ms(run 79f413117ff7 的
/// `identity_observation_window_exceeded`)→ 固定窗口会**系统性拒绝**
/// 本可完成的复核。
///
/// 窗口不是固定值:取**当前操作剩余预算的一半**、上限 1s(见
/// [`identity_window_for`])—— 既给得起一次完整观察,又给「取域 → 逐键写
/// → 写后核验」留一半;**绝不超出剩余预算**,也不延长 operation /
/// request deadline。
const RUNTIME_IDENTITY_RETRY_WINDOW_MAX: Duration = Duration::from_secs(1);

/// 一次身份采样的**观察**。
///
/// 「采样期间读到的身份」**全部保留**:只留最后一次会把「中途换过实例」
/// 洗掉(旧许可被复用)。读不到前台身份 / 读不到启动时间 → 读不到
/// (瞬时,**不是**实例已换)。
#[derive(Debug, Clone, Default)]
struct IdentityObservation {
    /// 采样期间读到的身份(按读出顺序;重复的会去重)。
    seen: Vec<(String, InstanceIdentity)>,
    /// 两次采样读到**同一个**身份(稳定)。
    settled: bool,
    /// 读不到时的**具体原因**(固定短码;settled 时为 `None`)。
    ///
    /// 只用于零正文诊断:现场一眼看出「读不到」卡在哪一步,而不是靠猜。
    unavailable: Option<&'static str>,
}

/// 「这一刻读不到」的具体原因(固定短码闭集;零正文)。
///
/// 全部都是**瞬时**的(可重试),与「真实更换」严格分开。
const IDENTITY_READ_GATE_BUSY: &str = "read_gate_busy";
const IDENTITY_PGID_UNREADABLE: &str = "identity_pgid_unreadable";
const IDENTITY_FOREGROUND_CHANGED: &str = "identity_foreground_changed";
const IDENTITY_AGENT_UNMATCHED: &str = "identity_agent_unmatched";
const IDENTITY_START_TIME_UNREADABLE: &str = "identity_start_time_unreadable";
const IDENTITY_UNSTABLE: &str = "identity_unstable";
const IDENTITY_UNREADABLE: &str = "identity_unreadable";

/// 身份观察**超出窗口**的固定短码。
///
/// 与「读不到前台」「认不出 agent」「读闸被占」分开:这一类是**观察本身
/// 没在窗口内完成**(期限已到 / 读闸排队超时)。真机上一次观察要两次
/// `ps -axo` 采样,高负载下会顶到窗口。只用于**诊断**(零正文),
/// **不改任何预算**。
const IDENTITY_OBSERVATION_WINDOW_EXCEEDED: &str = "identity_observation_window_exceeded";

impl IdentityObservation {
    /// 稳定读到的身份(两次一致);不稳定 / 没读到 → `None`。
    fn stable_identity(&self) -> Option<(String, InstanceIdentity)> {
        if !self.settled {
            return None;
        }
        self.seen.first().cloned()
    }

    /// 采样期间是否读到过**与目标不同**的实例。
    fn saw_other_instance(&self, expected: &InstanceIdentity) -> bool {
        self.seen.iter().any(|(_, instance)| instance != expected)
    }

    /// 采样期间是否读到过**非预期**的 agent。
    fn saw_other_agent(&self, expected_agent: &str) -> bool {
        self.seen.iter().any(|(agent, _)| agent != expected_agent)
    }
}

/// 身份复核的结论。
enum IdentityVerdict {
    /// 身份与目标**连续且一致**(可以继续)。
    Match,
    /// 真实更换 / 退出(零写入,旧许可作废)。
    Changed(String),
    /// 这一刻读不到(瞬时;零写入,可重试)。
    Unavailable(String),
}

/// 复核实例身份:**瞬时不可得**与**真实更换**必须分开(2026-11-11)。
///
/// - 只有身份与目标**完全一致**且采样**稳定**才返回 [`IdentityVerdict::Match`];
/// - 采样期间读到过**别的**身份(不同 agent / 不同实例)→
///   [`IdentityVerdict::Changed`](真实更换,旧许可作废,零写入);
/// - 读不到 / 采样不稳定 → [`IdentityVerdict::Unavailable`](瞬时):在
///   **同一个绝对期限**内有界重试,窗口耗尽才放弃(fail-closed)。
///
/// 绝不按时间先后猜「实例是不是换了」:只有**读到的身份**能证明更换。
fn verify_instance_identity(
    reader: &RuntimeIdentityReader,
    deadline: Instant,
    expected: &InstanceIdentity,
    expected_agent: &str,
) -> IdentityVerdict {
    loop {
        let observation = match reader.observation(deadline) {
            Ok(observation) => observation,
            Err(error) => {
                if !error.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) {
                    // 实例没了 / 换了 agent → 真实更换,不重试。
                    return IdentityVerdict::Changed(error);
                }
                if !wait_transient_retry(deadline) {
                    return IdentityVerdict::Unavailable(error);
                }
                continue;
            }
        };
        if observation.saw_other_agent(expected_agent) || observation.saw_other_instance(expected) {
            // 采样期间读到过别的身份 → 真实更换:旧许可作废,零写入。
            return IdentityVerdict::Changed(RUNTIME_ERR_INSTANCE_CHANGED.to_string());
        }
        if observation.settled {
            return IdentityVerdict::Match;
        }
        // 读到的身份与目标一致,但采样**不稳定**(前台在变)→ 这一刻不能
        // 确认连续性 → 瞬时,重试。
        let reason = observation.unavailable.unwrap_or(IDENTITY_UNSTABLE);
        if !wait_transient_retry(deadline) {
            return IdentityVerdict::Unavailable(format!(
                "{RUNTIME_SESSION_ERR_UNAVAILABLE}{reason}"
            ));
        }
    }
}

/// 瞬时重试的等待:在**同一个绝对期限**内轮询一次。
///
/// 返回 false = 预算耗尽 → 调用方收敛成 fail-closed(零写入)。
/// 绝不越出字段 / 操作预算,也不无限重试。
fn wait_transient_retry(deadline: Instant) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return false;
    }
    std::thread::sleep(remaining.min(RUNTIME_SCREEN_POLL));
    Instant::now() < deadline
}

/// 瞬时错误串里的**具体原因**短码(闭集);不是已知原因 → `None`。
///
/// 错误串形态:`runtime_session_unavailable:<原因短码>`。
fn unavailable_reason(error: &str) -> Option<&'static str> {
    let reason = error.strip_prefix(RUNTIME_SESSION_ERR_UNAVAILABLE)?;
    match reason {
        IDENTITY_READ_GATE_BUSY => Some(IDENTITY_READ_GATE_BUSY),
        IDENTITY_PGID_UNREADABLE => Some(IDENTITY_PGID_UNREADABLE),
        IDENTITY_FOREGROUND_CHANGED => Some(IDENTITY_FOREGROUND_CHANGED),
        IDENTITY_AGENT_UNMATCHED => Some(IDENTITY_AGENT_UNMATCHED),
        IDENTITY_START_TIME_UNREADABLE => Some(IDENTITY_START_TIME_UNREADABLE),
        IDENTITY_UNSTABLE => Some(IDENTITY_UNSTABLE),
        IDENTITY_UNREADABLE => Some(IDENTITY_UNREADABLE),
        IDENTITY_OBSERVATION_WINDOW_EXCEEDED => Some(IDENTITY_OBSERVATION_WINDOW_EXCEEDED),
        _ => None,
    }
}

/// 身份观察的「读不到」错误 → **具体**短码。
///
/// 笼统的「画面暂不可读」在身份观察里只有一种含义:**观察没在窗口内
/// 完成**(期限已到 / 读闸排队超时)→ 归到固定短码
/// [`IDENTITY_OBSERVATION_WINDOW_EXCEEDED`];其余(读闸被占 / 前台读不到 /
/// 采样不稳定 / 认不出 agent / 读不到启动时间)各有自己的短码,不动。
/// 零正文:只换短码,不引入任何自由文本。
fn identity_observation_error(error: String) -> String {
    if error.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) && unavailable_reason(&error).is_none() {
        return format!("{RUNTIME_SESSION_ERR_UNAVAILABLE}{IDENTITY_OBSERVATION_WINDOW_EXCEEDED}");
    }
    error
}

/// 「暂不可得」→ 写入闸短码:**具体原因优先**,闭集之外回落到笼统码。
///
/// 闭集与域外诊断共用同一套(`unavailable_reason`)—— 不得凭空造码,
/// 也不得把具体原因压成笼统的 `identity_unavailable`(M1:decisive 日志
/// 必须能一眼定位卡在哪一步)。
fn identity_unavailable_reason(error: &str) -> &'static str {
    unavailable_reason(error).unwrap_or("identity_unavailable")
}

/// 写域内**共享**的身份子预算**上界**。
///
/// 两次身份复核共用一个绝对期限:身份最多吃掉写预算的三分之二,
/// receipt / 续跑许可 / 帧复核 / 真正的写入**至少**留三分之一。
const RUNTIME_IDENTITY_SUB_BUDGET_MAX: Duration = Duration::from_millis(1200);

/// 写域内的**共享**身份子预算 = f(**剩余写 deadline**)。
///
/// - **2/3**:身份复核最多吃掉写预算的三分之二;
/// - 上界 [`RUNTIME_IDENTITY_SUB_BUDGET_MAX`]:不得把整个写预算拖进身份复核;
/// - 剩余不足时**不超过剩余**;
/// - **绝不超出**原 2s 写 deadline(它只是剩余预算的一个子集)。
///
/// 两次身份复核**共享**这一个期限(见 [`in_domain_identity_deadline`]):
/// 各自 remaining/2 会让两次各吃一半 → 合计吃光整个写预算。
///
/// 纯函数(便于回归):时间基准由调用方给,不依赖墙钟。
fn in_domain_identity_window_for(remaining: Duration) -> Duration {
    (remaining * 2 / 3)
        .min(RUNTIME_IDENTITY_SUB_BUDGET_MAX)
        .min(remaining)
}

/// 写域内两次身份复核**共享**的**绝对期限**。
///
/// 反复重试**不得**延长总预算:这里的期限是绝对时刻,且永远不晚于
/// 写闸自己的 deadline。第二次复核只能用第一次之后的**残额**。
fn in_domain_identity_deadline(write_deadline: Instant) -> Instant {
    let remaining = write_deadline.saturating_duration_since(Instant::now());
    Instant::now() + in_domain_identity_window_for(remaining)
}

/// **域外**身份复核重试窗口 = f(剩余操作预算):**一半**,上限 1s。
///
/// - 一半:既给得起一次完整观察(两次 `ps -axo` 采样),又把另一半留给
///   「取写域 → 逐键写 → 写后核验」;
/// - 上限 1s:不得把一次复核拖成长;
/// - **绝不超出剩余预算**(`remaining / 2 ≤ remaining`):剩余不足时按剩余;
///   剩余为 0 → 0(不得凭空给窗口);
/// - **不用固定 1s 取代剩余预算**,也**不延长** operation / request deadline。
///
/// 纯函数(便于回归):时间基准由调用方给,不依赖墙钟。
fn identity_window_for(remaining: Duration) -> Duration {
    (remaining / 2).min(RUNTIME_IDENTITY_RETRY_WINDOW_MAX)
}

/// 原实例 pid 是否**已被 OS 明确证明不存在**。
///
/// unix:`kill(pid, 0)` —— 0 = 活着;`-1` 且 `ESRCH` = **死了**;其它错误
/// (`EPERM` 等)= **未知**,保守按「没死」处理(读不到 ≠ 死了)。
/// windows:进程快照里没有该 pid = 死了(快照本身失败 = 未知)。
#[cfg(unix)]
fn os_instance_dead(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY:signal 0 不投递任何信号,只做存在性/权限检查。
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return false;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(windows)]
fn os_instance_dead(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rows = kaya_core::agents::running::process_snapshot();
    // 快照为空 = 读不到 = 未知,不是死亡证据。
    !rows.is_empty() && !rows.iter().any(|row| row.pid == pid)
}

#[cfg(not(any(unix, windows)))]
fn os_instance_dead(_pid: i32) -> bool {
    false
}

/// 注册表是否仍指向**本实例**(没有换代证据)。
///
/// 条目缺失 / agent 不符 / 代号已换代 → 不是本实例(别人的生死不能
/// 拿来判本实例退出);尚未对账(没有代号)= 没有换代证据 → 仍算本实例。
fn registry_points_to_instance(
    registry: &AgentStateRegistry,
    pane: &str,
    agent: &str,
    generation: &str,
) -> bool {
    let Some(map) = registry.try_lock() else {
        // 读不到注册表 = 未知,不是退出证据。
        return false;
    };
    let Some(entry) = map.get(pane) else {
        return false;
    };
    if entry.agent_id != agent {
        return false;
    }
    match entry.observed_instance_generation.as_deref() {
        Some(observed) => observed == generation,
        None => true,
    }
}

/// 「原实例已退出」的**明确证据**:OS 证明原 pid 已死 **且** 注册表仍
/// 指向本实例。
///
/// 两条都要成立:缺一条都只是「未知」——**识别不确定 ≠ 退出证据**
/// (项目不变量)。未知一律保持 Busy / 暂不可得 + 零写入。
fn instance_death_proven(
    registry: &AgentStateRegistry,
    pane: &str,
    agent: &str,
    generation: &str,
    pid: i32,
    death: &dyn Fn(i32) -> bool,
) -> bool {
    death(pid) && registry_points_to_instance(registry, pane, agent, generation)
}

/// 请求从IPC入口起共享45s期限，包含取域等待、字段与清理；字段最多30s。
use crate::agent_runtime::RUNTIME_EXECUTION_BUDGET;

/// 阻塞的只读OS/配置采样单飞，超时不累积线程，迟到结果没有发布通道。
#[derive(Default)]
struct RuntimeReadGate {
    active: AtomicBool,
}

impl RuntimeReadGate {
    fn run_until<T: Send + 'static>(
        self: &Arc<Self>,
        deadline: Instant,
        read: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, String> {
        if Instant::now() >= deadline {
            return Err(ScreenError::Unavailable.into_message());
        }
        if self
            .active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            // 读闸被别的读占用(单飞):这一刻**读不到**,但不是采样失败
            // —— 固定短码让现场一眼看出是「排队」而不是「采样失败」。
            return Err(format!(
                "{RUNTIME_SESSION_ERR_UNAVAILABLE}{IDENTITY_READ_GATE_BUSY}"
            ));
        }
        let gate = self.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("kaya-runtime-read".into())
            .spawn(move || {
                // panic或正常退出都释放单飞；迟到结果仅能发往已丢弃的receiver。
                struct Release(Arc<RuntimeReadGate>);
                impl Drop for Release {
                    fn drop(&mut self) {
                        self.0.active.store(false, Ordering::SeqCst);
                    }
                }
                let _release = Release(gate);
                if Instant::now() < deadline {
                    let value = read();
                    drop(_release);
                    if Instant::now() < deadline {
                        let _ = tx.send(value);
                    }
                }
            });
        if spawned.is_err() {
            self.active.store(false, Ordering::SeqCst);
            return Err(ScreenError::Unavailable.into_message());
        }
        let result = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| ScreenError::Unavailable.into_message())?;
        render_within_deadline(deadline).map_err(ScreenError::into_message)?;
        Ok(result)
    }
}

fn runtime_read_gate() -> Arc<RuntimeReadGate> {
    static GATE: std::sync::OnceLock<Arc<RuntimeReadGate>> = std::sync::OnceLock::new();
    GATE.get_or_init(|| Arc::new(RuntimeReadGate::default()))
        .clone()
}

/// 异步入口也只等同一绝对期限；阻塞池排队不能在过期后启动读取。
async fn runtime_read_async_until<T: Send + 'static>(
    deadline: Instant,
    gate: Arc<RuntimeReadGate>,
    read: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let job = tauri::async_runtime::spawn_blocking(move || gate.run_until(deadline, read));
    let result = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), job)
        .await
        .map_err(|_| ScreenError::Unavailable.into_message())?
        .map_err(|_| ScreenError::Unavailable.into_message())??;
    render_within_deadline(deadline).map_err(ScreenError::into_message)?;
    Ok(result)
}

async fn preload_runtime_catalog_until(
    deadline: Instant,
    gate: Arc<RuntimeReadGate>,
    read: impl FnOnce() -> Catalog + Send + 'static,
) -> Result<Catalog, String> {
    runtime_read_async_until(deadline, gate, read).await
}

// ============================================================================
// 生产核验通道(哪些字段拿得到生效证据)
// ============================================================================

/// 生产**可核验**字段(数据层)。
///
/// 判据 = 该字段的生效证据在生产上拿不拿得到(spec §7「每个字段都必须
/// 有以下至少一种证据」):
///
/// - **claude-code**:模型 / 思考用 picker 自身的屏幕证据(当前值标记
///   `✔` / slider 刻度),Permission 用状态栏 → 三项都可核验;
/// - **kimi-code**:模型重开picker核当前行;思考档位同样**重开 `/effort`
///   picker** 读当前档位(2026-11-06 隔离复核:2.5.0 的 footer 只在模型
///   声明了思考能力时才渲染 `thinking:` 段,状态栏不是可靠来源);
///   Permission 用 `/permission` picker + 状态栏核验(2026-11-06 隔离环境
///   Kimi Code 2.5.0 三实例验收:A 改、**与 A 并发运行**的 B 不变、全新
///   默认 HOME 的 C 仍是默认、配置清单差异只落在日志·缓存白名单内且无
///   任何默认值写入 → session-only 成立);当前状态是 **Plan** 时字段级
///   unsupported、零按键;
/// - **opencode**:模型**已支持**(2026-11-06 隔离环境 OpenCode 1.19.5 真机
///   证据):`/models` 对话框的行焦点是**背景色**,所以模型字段走**样式帧**
///   证据(同一把网格锁内读出的正文 + 逐格背景 + resize 代际)—— 目标行
///   由**完整行锚点**(`provider 名 (模型 id)`)唯一定位,提交前必须确认
///   弹层里**唯一**的 focused-row 背景落在目标行上(`●` 是**当前模型**
///   标记,不是焦点);目标不在可见区时用对话框自带的 `Search` 框把它
///   捞进来。核验读新鲜状态栏的模型段(完整行锚点),不足时重开对话框读
///   目标行的当前标记。三实例 session-only 验收(A 改、**与 A 并发运行**
///   的 B 不变、全新默认 HOME 的 C 仍是默认、`opencode.json` 逐字未变)
///   → session-only 成立;思考 / Permission 靠状态栏 → 可核验;
/// - **codex**:**模型与思考强度已支持**(2026-11-06 隔离环境 codex-cli
///   0.166.0 真机证据):
///   - 模型:当前会话直参 `/model <已校验的 kaya/<slug> 别名>`,提交后以
///     **新鲜 `/status`** 的模型值(必须逐字等于目录里的完整行锚点
///     `provider 名 (模型 id)`)核验;不足时重开 `/model` picker 读目标行的
///     当前标记 `(current)`。命令回显与历史 transcript 都不是证据;
///   - 思考强度:当前会话直参 `/model --reasoning=<档位>`(**模型不变**,
///     只改 reasoning effort),以**新鲜 `/status`** 里 `Model:` 行尾部的
///     `(reasoning <档位>, …)` 后缀核验(状态栏不可靠:catalog 的 codex
///     `status_patterns` 只解析 model);该版本 `/status` 不展示时才重开
///     `/model` picker 读当前档位标记。目标受**两道闸**约束:数据层声明的
///     Codex 闭集(闭集外 → 零写入的字段级 unsupported)与**当前模型的目录
///     能力**(codex 自己拒不支持的档位 → 字段级 unsupported,绝不替换成
///     别的档位);
///   - 三实例 session-only 验收(隔离环境,两个字段各自验收):A 改、
///     **与 A 并发运行**的 B 不变、全新默认 HOME 的 C 仍是默认、配置清单
///     **零差异**且无任何默认模型 / 默认档位写入,并且 codex 自己写出
///     `for this session only` 转写;
///   - Permission:0.167.0 起走 thread-scoped 闭集直参
///     `/permissions :workspace --reviewer=user` 与 `/permissions :read-only`。
///     旧 picker 会写全局 reviewer 且在非 Windows 过滤 Read Only，不再用于提交；
///     新鲜 `/status` 与只读 picker 当前项仍须复核，三实例与往返均已验收。
///
/// 不在表里的字段在生产上一律字段级 `agent_runtime_unsupported`:
/// 命令不执行、不写盘、不宣称生效(前端按「该能力不可用」展示,不是
/// 可重试的失败)。
fn production_verified_fields(agent_id: &str) -> &'static [RuntimeConfigField] {
    match agent_id {
        "claude-code" => &[
            RuntimeConfigField::Model,
            RuntimeConfigField::Thinking,
            RuntimeConfigField::Permission,
        ],
        "kimi-code" => &[
            RuntimeConfigField::Model,
            RuntimeConfigField::Thinking,
            RuntimeConfigField::Permission,
        ],
        "opencode" => &[
            RuntimeConfigField::Model,
            RuntimeConfigField::Thinking,
            RuntimeConfigField::Permission,
        ],
        // codex:模型 / 思考有 0.166.0 证据；Permission 有 0.167.0 的
        // thread-scoped 直参、三实例与往返证据，均含新鲜 /status 核验。
        "codex" => &[
            RuntimeConfigField::Model,
            RuntimeConfigField::Thinking,
            RuntimeConfigField::Permission,
        ],
        _ => &[],
    }
}

/// 按生产核验通道拆分补丁:可核验的进 `executable`,其余进字段级
/// `unsupported` 失败列表(**不执行、不写盘**)。
fn split_by_verified_channels(
    agent_id: &str,
    patch: &RuntimeConfigPatch,
) -> (RuntimeConfigPatch, Vec<RuntimeFieldFailure>) {
    let verified = production_verified_fields(agent_id);
    let mut executable = RuntimeConfigPatch::default();
    let mut failures = Vec::new();
    for (field, value) in patch.requested() {
        if verified.contains(&field) {
            match field {
                RuntimeConfigField::Model => executable.model = Some(value),
                RuntimeConfigField::Thinking => executable.thinking = Some(value),
                RuntimeConfigField::Permission => executable.permission = Some(value),
            }
        } else {
            failures.push(RuntimeFieldFailure {
                field,
                code: RUNTIME_ERR_UNSUPPORTED.to_string(),
                evidence: None,
            });
        }
    }
    (executable, failures)
}

// ============================================================================
// 真实 PTY 会话
// ============================================================================

/// 画面读取失败的两种形态(2026-10-30,Task 4 fix round 1)。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ScreenError {
    /// pane 真没了(tab 不存在 / PTY 已关)→ 实例已换,旧意图作废。
    Gone,
    /// **瞬时**不可用(锁超时 / 渲染超时)→ 可重试。
    Unavailable,
}

struct RuntimeScreenSample {
    text: String,
    frame: ScreenFrame,
}

/// 样式帧采样:样式帧本体 + **同一帧**的折叠正文。
///
/// 折叠正文是写入门复核用的那一份(与纯文本读路径同款);样式帧里的
/// 正文不折叠空行(行号 == 屏幕行号),供样式路径按行读正文。
struct StyledScreenSample {
    styled: StyledRuntimeScreen,
    collapsed_text: String,
    frame: ScreenFrame,
}

impl ScreenError {
    /// 转成会话错误串(瞬时形态带固定前缀,由写入前闸映射成可重试码)。
    fn into_message(self) -> String {
        match self {
            // 带固定前缀:驱动据此把「实例没了」与「瞬时不可用」分开
            // (前者 = instance_changed,后者 = 可重试的 verify_failed)。
            ScreenError::Gone => format!("{RUNTIME_SESSION_ERR_GONE}该 tab 已不存在"),
            ScreenError::Unavailable => {
                format!("{RUNTIME_SESSION_ERR_UNAVAILABLE}画面暂不可读")
            }
        }
    }
}

/// 状态裁决里的失败处置:**pane 真没了** → `Exited`(实例已换,旧意图
/// 作废);**瞬时不可用** → `Busy`(不是空闲 —— 宁可少写一次,也不误判成
/// 空闲往忙碌的 agent 里打字)。
fn screen_error_verdict(err: &ScreenError) -> RuntimeSessionState {
    match err {
        ScreenError::Gone => RuntimeSessionState::Exited,
        ScreenError::Unavailable => RuntimeSessionState::Busy,
    }
}

/// 单步等待里的失败处置:`Gone` → 错误(映射成 instance_changed —— 实例
/// 真没了);`Unavailable` → 单步超时(`Ok(None)`,可重试,不当实例已换)。
/// 渲染后复核期限:全屏渲染要拷贝 rows×cols,**可能超预算** —— 超了就算
/// 「这一次没赶上」(瞬时不可用,可重试),不返回陈旧画面。
fn render_within_deadline(deadline: Instant) -> Result<(), ScreenError> {
    if Instant::now() >= deadline {
        return Err(ScreenError::Unavailable);
    }
    Ok(())
}

/// 一次前台采样:身份 + 实例进程。
///
/// 两者必须来自**同一份进程快照** —— 分两次采样会出现「身份是 A、实例
/// 是 B」的撕裂(两次采样之间前台换了)。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ForegroundSample {
    /// 前台 agent 身份(ps 快照识别)。
    agent_id: Option<String>,
    /// 实例进程 id(unix:前台进程组;windows:匹配到的 CLI 进程)。
    instance_pid: Option<i32>,
}

/// 一次前台读数:**同一份进程表**里解释出的 before/after 两份读数。
///
/// 进程表**只读一次**(unix 一次 `ps -axo`);前台进程组仍在表读取的前后各
/// 采一次,两份读数都用这张表解释。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ForegroundReadings {
    /// 表读取**之前**的前台进程组解析出的读数。
    before: ForegroundSample,
    /// 表读取**之后**的前台进程组解析出的读数。
    after: ForegroundSample,
}

/// 用**同一份进程表**解释一个前台进程组 → 身份 + 实例进程。
///
/// - `pgid`:该次前台进程组采样(读不到 → 固定短码,零正文);
/// - `rows`:同一份进程快照(身份与实例都从它派生);
/// - `subtree`:windows 的进程树匹配语义(unix = false)。
///
/// 该前台进程组若指向**表里不存在**的进程(它在表读取之后才启动),
/// 这里就**认不出**前台是谁 —— 调用方必须当「读不到」处理,
/// **绝不能**退回另一侧读数的旧身份。
fn foreground_from_rows(
    pgid: Option<i32>,
    rows: &[kaya_core::agents::running::ProcRow],
    catalog: &Catalog,
    subtree: bool,
    shell_pid: Option<i32>,
) -> Result<ForegroundSample, String> {
    let Some(pgid) = pgid else {
        // 取不到前台进程组 —— 同样是**读不到**。
        return Err(IDENTITY_PGID_UNREADABLE.to_string());
    };
    let agent = match kaya_core::agents::running::match_foreground_verbose_in_pty(
        subtree,
        Some(pgid),
        rows,
        catalog,
        shell_pid,
    ) {
        FgMatch::Agent(agent) => Some(agent),
        _ => None,
    };
    // 实例进程:unix = 前台进程组(leader pid);windows = 匹配到的 CLI
    // 进程 pid(恒定的会话 shell pid 认不出「同 agent 换实例」)。
    let instance_pid = if subtree {
        agent.as_ref().map(|a| a.pid)
    } else {
        Some(pgid)
    };
    Ok(ForegroundSample {
        agent_id: agent.map(|a| a.agent_id),
        instance_pid,
    })
}

/// 一次前台读数:**进程表只读一次**,前台进程组采样**两次**。
///
/// - `pgid`:前台进程组采样源(调用**两次**:表读取之前 / 之后);
/// - `snapshot`:进程表读取(调用**一次**);
/// - 两份读数都用这张表解释:after 的前台进程组若指向表里**不存在**的
///   进程,那份读数就是**读不到**(Unknown)—— 绝不复用 before 的旧身份;
/// - before/after 命中不同 agent 或不同实例 → 上层判「实例已换」(Changed)。
fn foreground_readings(
    mut pgid: impl FnMut() -> Option<i32>,
    snapshot: impl FnOnce() -> Vec<ProcRow>,
    catalog: &Catalog,
    subtree: bool,
    shell_pid: Option<i32>,
) -> Result<ForegroundReadings, String> {
    let pgid_before = pgid();
    let rows = snapshot();
    let pgid_after = pgid();
    let before = foreground_from_rows(pgid_before, &rows, catalog, subtree, shell_pid)?;
    let after = foreground_from_rows(pgid_after, &rows, catalog, subtree, shell_pid)?;
    Ok(ForegroundReadings { before, after })
}

/// 执行模型字段前重新读取当前网关与绑定；队列保存时的目录可能已经过期。
fn live_model_route_ready<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    agent_id: &str,
    alias: &str,
) -> bool {
    let gateway = app.state::<crate::gateway_tauri::GatewayTauriState>();
    let status = crate::gateway_tauri::status_of(&gateway);
    let Some(path) = crate::model_library::store_path().ok() else {
        return false;
    };
    let Some(store) = crate::model_library::load_library(&path).ok() else {
        return false;
    };
    let Some(providers) = crate::model_library::providers_of(&store).ok() else {
        return false;
    };
    let via_gateway = crate::model_library::bindings_detail_of(&store)
        .get(agent_id)
        .is_some_and(|binding| binding.via_gateway == Some(true));
    let Some(row) = status.catalog.iter().find(|row| row.alias == alias) else {
        return false;
    };
    let Some(provider) = providers.iter().find(|p| p.id == row.provider_id) else {
        return false;
    };
    // 目录快照可能晚于用户直接删除 Keychain 条目；API Key 再读一次。
    // OAuth 的 key_present 键位恒为空，仍以路由凭据快照为准。
    // keyless 判定只认**该模型在该 agent 精确协议下的实际路由 URL**
    // (`gateway_protocol_slice` 单一口径,含 responses_via_chat 的
    // Chat 改写),不受同 provider 其它切片的本地地址影响。
    let Some(model) = provider.models.iter().find(|m| m.id == row.model_id) else {
        return false;
    };
    // 2026-11-21 Task 3:Codex 分支的快照代际复验 —— 保存刚落库、网关
    // 快照仍旧时,实际路由仍按旧快照走;此时不得按新库切片判免 key。
    // 用实际快照的精确别名路由复核 provider/model/URL/adapter 一致。
    if agent_id == "codex"
        && !live_route_matches_library(agent_id, alias, provider, model, &gateway.core.snapshot())
    {
        return false;
    }
    let local_keyless = runtime_route_local_keyless(agent_id, provider, model);
    let key_present = if provider.auth_kind.as_deref() == Some("oauth") || local_keyless {
        true
    } else {
        let auth = app.state::<crate::auth_tauri::AuthState>();
        let mut keys = crate::model_library::KeychainStore {
            region: auth.region(),
            staging: auth.staging.load(Ordering::Relaxed),
        };
        crate::model_library::entry_key_present(&provider.id, &mut keys) == Some(true)
    };
    let protocol_ready = match crate::agent_model_sync::projection_protocol_for(agent_id) {
        Some(kaya_core::gateway::pipeline::Protocol::Anthropic) => row.anthropic,
        Some(kaya_core::gateway::pipeline::Protocol::OpenAiChat) => row.openai_chat,
        Some(kaya_core::gateway::pipeline::Protocol::OpenAiResponses) => row.openai_responses,
        Some(kaya_core::gateway::pipeline::Protocol::BuiltinChat) | None => false,
    };
    model_route_ready(
        status.enabled,
        status.running,
        via_gateway,
        row.enabled && row.credential_ready,
        protocol_ready,
        key_present,
    )
}

fn model_route_ready(
    enabled: bool,
    running: bool,
    via_gateway: bool,
    row_ready: bool,
    protocol_ready: bool,
    key_present: bool,
) -> bool {
    enabled && running && via_gateway && row_ready && protocol_ready && key_present
}

/// 免 key 判定的选路版(2026-11-21 Responses→Chat):用
/// `gateway_protocol_slice` 取该模型在该 agent 精确协议下的**实际**出站
/// URL,只有这个 URL 落在本机回环时才免 key —— 同 provider 其它切片
/// (如被 `responses_via_chat` 改写的 Chat 端点、原生 Responses 端点)的
/// 本地 / 远程地址不得互相借免 key。
fn runtime_route_local_keyless(
    agent_id: &str,
    provider: &crate::model_library::ModelProvider,
    model: &crate::model_library::ProviderModel,
) -> bool {
    crate::agent_model_sync::projection_protocol_for(agent_id)
        .and_then(|protocol| {
            crate::agent_model_sync::gateway_protocol_slice(provider, model, protocol)
        })
        .is_some_and(|slice| kaya_core::llm::openai_compatible::is_local_base_url(slice.base_url))
}

/// Codex 的快照代际复验(2026-11-21 Task 3):用网关**实际快照**的精确
/// 别名路由(`resolve_alias_route`,Bound 仍使用实际绑定路由)复核库
/// 计算的 provider / model / URL / adapter 全部一致;任何不符或无可
/// 相符路由保守拒绝 —— 防止保存刚落库、快照仍旧的混合代际窗口让
/// 实际仍走旧远端路由的请求借到新本地切片的免 key。其他 agent 不受
/// 此分支约束(返回 true)。
fn live_route_matches_library(
    agent_id: &str,
    alias: &str,
    provider: &crate::model_library::ModelProvider,
    model: &crate::model_library::ProviderModel,
    snapshot: &kaya_core::gateway::state::RouteSnapshot,
) -> bool {
    if agent_id != "codex" {
        return true;
    }
    let Some(protocol) = crate::agent_model_sync::projection_protocol_for(agent_id) else {
        return false;
    };
    let Some(bound) = snapshot.routes.get(agent_id) else {
        return false;
    };
    // 调用方传的是完整 `kaya/<slug>` 别名(模型库 DTO 原样);这里**不得**
    // 再拼前缀,否则合成体变成 `kaya/kaya/<slug>`、精确别名路由全部不命中,
    // 会把已运行 Codex 的模型切换全拒。serde 构造保留别名原值。
    let body = serde_json::json!({ "model": alias }).to_string();
    let route = match kaya_core::gateway::pipeline::resolve_alias_route(
        bound,
        &snapshot.catalog,
        body.as_bytes(),
        protocol,
    ) {
        kaya_core::gateway::pipeline::AliasResolution::Bound => bound.clone(),
        kaya_core::gateway::pipeline::AliasResolution::Catalog(route) => route,
        _ => return false,
    };
    let Some(slice) = crate::agent_model_sync::gateway_protocol_slice(provider, model, protocol)
    else {
        return false;
    };
    route.provider_id == provider.id
        && route.model == model.id
        && route.base_url.trim() == slice.base_url.trim()
        && route.adapter == slice.adapter
}

fn observed_model_alias(
    providers: &[crate::model_library::ModelProvider],
    observed: &str,
) -> Option<String> {
    let mut aliases: Vec<String> = providers
        .iter()
        .flat_map(|provider| {
            provider.models.iter().filter_map(move |model| {
                let display = crate::agent_model_sync::provider_model_display(provider, &model.id);
                let matches = std::iter::once(&display)
                    .chain(model.display_name.as_ref())
                    .any(|anchor| {
                        observed == anchor || observed.starts_with(&format!("{anchor} "))
                    });
                matches.then(|| crate::model_library::provider_model_alias(provider, model))
            })
        })
        .collect();
    aliases.sort();
    aliases.dedup();
    (aliases.len() == 1).then(|| aliases.remove(0))
}

fn resolve_runtime_thinking_efforts(
    providers: &[crate::model_library::ModelProvider],
    bindings: &std::collections::BTreeMap<String, crate::model_library::Binding>,
    selected_alias: Option<&str>,
    agent_id: &str,
    observed_model: Option<&str>,
) -> Result<Option<Vec<String>>, String> {
    let unsupported = || RUNTIME_ERR_UNSUPPORTED.to_string();
    let alias = match selected_alias {
        Some(alias) => alias.to_string(),
        None => match observed_model.and_then(|observed| observed_model_alias(providers, observed))
        {
            Some(alias) => alias,
            None => {
                let binding = bindings.get(agent_id).ok_or_else(unsupported)?;
                let provider = providers
                    .iter()
                    .find(|provider| provider.id == binding.provider_id)
                    .ok_or_else(unsupported)?;
                let model_id = binding.model_id.as_deref().ok_or_else(unsupported)?;
                let model = provider
                    .models
                    .iter()
                    .find(|model| model.id == model_id)
                    .ok_or_else(unsupported)?;
                crate::model_library::provider_model_alias(provider, model)
            }
        },
    };
    let target = crate::agent_runtime::resolve_model_target_from_providers(&alias, providers)?;
    let observed = observed_model.ok_or_else(unsupported)?;
    let anchor = target.display.trim();
    if anchor.is_empty() || observed != anchor && !observed.starts_with(&format!("{anchor} ")) {
        return Err(unsupported());
    }
    let provider = providers
        .iter()
        .find(|provider| provider.id == target.provider_id)
        .ok_or_else(unsupported)?;
    let model = provider
        .models
        .iter()
        .find(|model| model.id == target.model_id)
        .ok_or_else(unsupported)?;
    let mut efforts: Vec<String> = crate::model_library::effective_thinking_efforts_with_catalog(
        model,
        crate::model_discovery::catalog_provider_for(provider),
    )
    .into_iter()
    .map(|effort| effort.trim().to_lowercase())
    .filter(|effort| crate::agent_config::agent_effort_allowed("opencode", effort))
    .collect();
    efforts.sort();
    efforts.dedup();
    if efforts.is_empty() {
        return Err(unsupported());
    }
    Ok(Some(efforts))
}

/// 真实 PTY 会话:把 `RuntimeSession` 的抽象落到某个 tab 上。
///
/// 三条纪律:
///
/// 1. **写入域内复验**:身份 / 存活 / 空闲的裁决都在 pane 的写入域内
///    **重采当前画面**得出,不复用 watcher 的陈旧缓存 —— 前端的 idle
///    事件只是提示,写入授权只在这里产生;
/// 2. **在途有界**:写入、读屏、状态读都有硬上限,PTY 卡住不会把整个
///    执行挂死;
/// 3. **零副作用**:只发结构化按键,不碰全局配置、不重启、不 `/reload`。
pub struct PtyRuntimeSession<R: tauri::Runtime = tauri::Wry> {
    app: tauri::AppHandle<R>,
    tab_id: String,
    /// 期望的前台身份(调用方指定);不一致即视为实例已换。
    expected_agent_id: String,
    /// PTY 写入句柄。
    writer: SharedWriter,
    /// per-pane 写入域(与用户终端输入 / chat 转发 / LLM terminal_write
    /// 共用同一把)。
    domain: Arc<PaneWriteDomain>,
    /// pane 存活标志。
    alive: Arc<AtomicBool>,
    /// 画面采集源。
    history: kaya_core::pty::TerminalHistoryStore,
    /// 前台识别源。
    writers: kaya_core::pty::TerminalWriterStore,
    catalog: Catalog,
    watcher: InteractionWatcher,
    /// 运行中 agent 状态注册表(读 watcher 的忙闲裁决)。
    state_registry: AgentStateRegistry,
    /// 最近一次观察到的前台身份(缓存;`agent_id()` 返回它)。
    observed_agent_id: String,
    /// 本次执行中已成功切换的模型；其它请求由新鲜状态栏锚点唯一反查，绑定仅兜底。
    selected_model_alias: Option<String>,
    /// 执行开始时的**实例身份**(进程 id + 启动时间)。
    instance: InstanceIdentity,
    /// 上一次读到的完整画面(判定「画面变了没有」)。
    last_screen: String,
    /// 与最近一次纯文本 `last_screen` 同锁采样的真实观察帧（供关闭核验复用）。
    last_frame: Option<ScreenFrame>,
    /// 上一次读到的**样式帧**(焦点证据路径的「画面变了没有」判定)。
    ///
    /// 纯文本在**焦点移动**时可能一个字都不变(焦点只是背景色),所以
    /// 样式路径必须拿样式帧自己比。
    last_styled_screen: Option<StyledRuntimeScreen>,
    /// 轮询基线可跨字段保留，但只有最近的样式读取才约束本次按键。
    last_screen_was_styled: bool,
    /// 最近一次写入闸拒绝的**固定短码**(零正文诊断;只用于排查与单测断言)。
    last_write_gate_reason: Option<&'static str>,
    /// 写入闸诊断短码槽(会话级):域内只**记**,落盘在写尝试之后补记。
    write_gate_reason: WriteGateReason,
    /// 单测专用:域内(持 pane writer 锁)观察到的诊断**落盘**次数 ——
    /// M1 回归:诊断不得在写域内落盘。
    #[cfg(test)]
    write_gate_logs_in_domain: Arc<std::sync::atomic::AtomicUsize>,
    /// 单测专用:让接下来 N 次读屏**瞬时不可用**(模拟 PTY 刚吐出一帧时
    /// dispatcher 持着 entry 锁)。计数归零后恢复正常读屏。
    #[cfg(test)]
    transient_screen_failures: std::sync::atomic::AtomicUsize,
    /// 最近一次 `read_screen_within` 的 `Ok(None)` 是否由**瞬时不可用 /
    /// 身份观察等待耗尽**造成(每次读取开始清零;真「没变化」保持 false)。
    last_read_transient: std::sync::atomic::AtomicBool,
    /// 在途写入超时后置位:本次执行不再发任何按键。
    poisoned: bool,
    /// 上一次写尝试是否是**零字节的写闸拒绝**(可走瞬态重读重试)。
    /// `Timeout` / `Stale` / 实际 IO 失败一律 false —— 即使上一轮的短码
    /// 看起来是瞬态的,也绝不重发。
    last_write_retry_safe: bool,
    explicit_user_action: bool,
    continuation_check: Option<kaya_core::pty::writer_store::AutomaticWriteCheck>,
    request_deadline: Instant,
    operation_deadline: Instant,
    read_gate: Arc<RuntimeReadGate>,
    coordination: Option<RuntimeCoordination>,
    config_write_started: bool,
    config_input_started: Arc<AtomicBool>,
    native_input_evidence: Arc<parking_lot::Mutex<NativeInputEvidence>>,
    native_picker_open: Arc<AtomicBool>,
    config_writes_completed: bool,
    #[cfg(test)]
    read_hooks: Option<RuntimeReadHooks>,
    /// 单测专用:末检 writer 身份判定的注入点(默认 None = 走生产判定
    /// [`TerminalWriterStore::current_writer_state`]);让测试确定性复现
    /// 「store 锁瞬时争用」与「真实换 writer」两类现场,不必真抢全局锁。
    #[cfg(test)]
    writer_check_hook: Option<WriterCheckHook>,
    /// 单测专用:一次性强制写结果(`source_not_ready` / `write_timeout` /
    /// `write_failed`),用于确定性验证「可重试闭集」与「Timeout/IO 绝不
    /// 重发」;生产不存在。
    #[cfg(test)]
    forced_write_gate_once: Option<&'static str>,
}

#[cfg(test)]
type WriterCheckHook = std::sync::Arc<
    dyn Fn(
            &kaya_core::pty::TerminalWriterStore,
            &str,
            &Arc<PaneWriteDomain>,
            &SharedWriter,
        ) -> kaya_core::pty::CurrentWriterState
        + Send
        + Sync,
>;

#[derive(Default)]
struct NativeInputEvidence {
    picker: Option<(Vec<&'static str>, Vec<&'static str>)>,
    echo: Option<kaya_core::pty::pending_input::PendingInputEcho>,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    started: Option<Instant>,
    attempt: Option<Arc<kaya_core::pty::pane_writer::WriteAttempt>>,
}

struct RuntimeKeyFrame {
    echo: Option<kaya_core::pty::pending_input::PendingInputEcho>,
    grid: Arc<parking_lot::Mutex<kaya_core::pty::screen::ScreenGrid>>,
    resize: u64,
    fingerprint: String,
    styled: Option<StyledRuntimeScreen>,
    receipt: Option<kaya_core::coordination::work_store::GateReceipt>,
}

/// 逐键写入闸的**原帧比较**。
///
/// 返回 `Err(短码)` 时,短码就是**哪一项比较**失败(闭集,固定 ASCII):
/// - `frame_unavailable` —— 原帧句柄/网格取不到(锁竞争 / pane 没了);
/// - `grid_replaced` —— 网格句柄被换(PTY 换代);
/// - `resize_changed` —— 尺寸代际变了;
/// - `fingerprint_changed` —— 正文 / 光标指纹变了(TUI 又画了一帧);
/// - `styled_frame_changed` —— 逐格样式帧变了(焦点/背景变了)。
///
/// 短码只用于**零正文诊断**(app_log + 单测可见),不参与判定语义。
/// 写入闸拒绝的**零正文**诊断短码槽(会话内,单测可见)。
///
/// 只存**固定短码**(闭集),不存终端正文、样式正文、键值或任何自由文本。
#[derive(Debug, Default)]
struct WriteGateTrace {
    /// 最后一个短码(单测断言用)。
    last: Option<&'static str>,
    /// **域内**记录、待域外补记 app_log 的短码(有界)。
    pending: Vec<&'static str>,
    /// **域内**记录、待域外补记的**观察**短码(不是拒绝;有界)。
    ///
    /// 与 `pending` 分开:观察不得覆盖「最近一次拒绝原因」。
    observations: Vec<&'static str>,
    /// 各步的**顺序**轨迹(零正文固定短码;有界)。
    ///
    /// 用途:让「写前最后一项证据」可被回归锁定 —— 末检里的 frame 复核
    /// 必须排在许可/身份/来源核对**之后**、OS 写入之前(否则它与写入之间
    /// 还夹着一次 DB 读取,TUI 在那段时间重画就等于按旧帧写入)。
    /// 只存固定短码,不存任何正文;每次写尝试重置(不跨回合)。
    steps: Vec<&'static str>,
    /// 已落盘(补记)的诊断条数 —— M1 回归断言「域内不得落盘」。
    emitted: usize,
}

/// 写入闸步骤轨迹的固定短码(零正文;只用于顺序诊断)。
const STEP_IDENTITY: &str = "identity";
#[cfg(test)]
const STEP_IDENTITY_RECHECK: &str = "identity_recheck";
#[cfg(test)]
const STEP_COORDINATION: &str = "coordination";
#[cfg(test)]
const STEP_WRITE_DEADLINE: &str = "write_deadline";
const STEP_SCREEN_READ: &str = "screen_read";
const STEP_FRAME_PREPARE: &str = "frame_prepare";
const STEP_SOURCE_READY: &str = "source_ready";
const STEP_RECEIPT_RE_DECIDED: &str = "receipt_re_decided";
const STEP_CONTINUATION: &str = "continuation";
const STEP_FRAME_CHECK: &str = "frame_check";

/// 步骤轨迹的上限(防止异常路径把内存撑大)。
const WRITE_GATE_STEPS_MAX: usize = 16;

type WriteGateReason = Arc<std::sync::Mutex<WriteGateTrace>>;

/// 域内待补记的短码上限(防止异常路径把内存撑大)。
const WRITE_GATE_PENDING_MAX: usize = 8;

/// 记下写入闸拒绝的短码(**域外**调用):既进 app_log(现场可读),也留在
/// 会话槽里(单测可断言)。
fn record_write_gate(slot: &WriteGateReason, reason: &'static str) {
    if let Ok(mut current) = slot.lock() {
        current.last = Some(reason);
        current.emitted += 1;
    }
    crate::verify_trace::log_write_gate(reason);
}

/// 记下写入闸拒绝的短码(**域内**调用):只进会话槽与待补记队列,
/// **不做** app_log 落盘。
///
/// 写入域的 in-flight 点持着 pane writer 锁:在里面做同步文件写
/// (`append_line_blocking`)会把写域的临界区拖长(别的 pane 的输入在
/// 排队)。诊断不该在写域里有那个权力 —— 落盘由写尝试结束后的
/// [`flush_write_gate_logs`] 补记(短码不丢、顺序不乱)。
fn note_write_gate(slot: &WriteGateReason, reason: &'static str) {
    if let Ok(mut current) = slot.lock() {
        current.last = Some(reason);
        if current.pending.len() < WRITE_GATE_PENDING_MAX {
            current.pending.push(reason);
        }
    }
}

/// 记下一步的**顺序**短码(域内/域外皆可):只进会话槽,**不落盘**。
///
/// 零正文:固定短码闭集。这条轨迹只回答「写前最后一项证据是哪一步」,
/// 不参与判定语义(判定仍由各步自己的判据决定)。
fn trace_write_step(slot: &WriteGateReason, step: &'static str) {
    if let Ok(mut current) = slot.lock() {
        if current.steps.len() < WRITE_GATE_STEPS_MAX {
            current.steps.push(step);
        }
    }
}

/// 记下写入闸的**观察**短码(**域内**调用):只进待补记队列,
/// **不做** app_log 落盘,也不覆盖「最近一次拒绝原因」。
///
/// 观察不是拒绝(例如「协调回执过期后在末检重新裁决」)—— 走驱动层诊断
/// 通道,免得被读成「写入被拒」。
fn note_write_gate_observation(slot: &WriteGateReason, code: &'static str) {
    if let Ok(mut current) = slot.lock() {
        if current.observations.len() < WRITE_GATE_PENDING_MAX {
            current.observations.push(code);
        }
    }
}

/// 域外补记:把域内记下的短码按顺序落 app_log。
///
/// 短码一个不丢;补记发生在**写尝试之后**(写域已释放),所以不跨回合、
/// 也不在写域内做 I/O。
fn flush_write_gate_logs(slot: &WriteGateReason) {
    let (pending, observations) = match slot.lock() {
        Ok(mut current) => {
            let pending = std::mem::take(&mut current.pending);
            let observations = std::mem::take(&mut current.observations);
            current.emitted += pending.len() + observations.len();
            (pending, observations)
        }
        Err(_) => return,
    };
    for reason in pending {
        crate::verify_trace::log_write_gate(reason);
    }
    for code in observations {
        crate::verify_trace::log_driver_gate(code);
    }
}

/// 身份采样失败 → 写入闸的固定短码。
///
/// 「暂不可得」与「真实更换」必须分开(2026-11-11):前者是可重试的
/// `identity_unavailable`(带**具体原因**短码),后者才是 `instance_changed`。
fn write_gate_reason_for(error: &str) -> &'static str {
    if error.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) {
        identity_unavailable_reason(error)
    } else {
        "instance_changed"
    }
}

/// 写闸拒绝短码里的「瞬态可重读重试」闭集(Task 6J fix round 2 +
/// 6P fix round 2 + 6R):三类短码重读一帧即可安全重试 —— 完整门禁在
/// 新帧上重跑,被拒的尝试依旧零字节:
/// - TUI 又画了一帧(正文 / 光标指纹变、屏幕自上次读以来变了、逐格
///   样式帧变了);
/// - `frame_unavailable` —— 帧锁瞬时争用 / 帧句柄瞬时不可得
///   (controller run 84f3bc85db0a 实证:全矩阵负载下 watcher 帧快照
///   持有 grid 锁,逐键写闸的一次性 try_lock 撞锁)。锁争用是瞬态资源
///   竞争,重试轮之间的帧重读**阻塞取锁**,既等到锁释放、又在新鲜帧上
///   重跑完整写闸;其中「pane 真没了」的分支由重读的确定性错误传播
///   (重读自带身份 / 存活复核),不会把消失重试成成功。
/// - `writer_store_contended` —— writer store 全局锁瞬时争用,这一刻
///   **判不出** writer 身份(Task 6R,run 205aeb32e8b9 实证:同一写尝试
///   内域内身份双复核全过、窗口内零 session 变化,唯独末检 try_lock
///   撞锁)。「判不出」不是「已更换」:重试轮重跑完整写闸后由同一 ptr
///   比较裁决 —— 确证不同仍落 `writer_mismatch` 终局,真实换代由重试
///   轮自己的域内身份复核拦截,一个不放行。
/// 身份 / 协调 / 授权 / 预算 / 写域 / 输入代际 / **网格更换(PTY 换代)** /
/// resize 代际 / **`writer_mismatch`(确证的 writer 更换)**等一律**不重试**
/// (fail-closed:那些不是「又画了一帧」或「这一刻判不出」,而是证据面
/// 本身失效或环境变了)。
fn is_transient_repaint_gate(reason: Option<&'static str>) -> bool {
    matches!(
        reason,
        Some("fingerprint_changed")
            | Some("screen_changed_since_read")
            | Some("styled_frame_changed")
            | Some("frame_unavailable")
            | Some("writer_store_contended")
            // 协调写闸的**明确 preflight 零写**拒绝(来源 / 回执尚未就绪:
            // `source_not_ready`)。它不是实例变化、也不是已发出的 OS 写:
            // 重读一帧后在同一绝对期限内重跑完整写闸即可;实例换代 /
            // writer_mismatch / 非零写结果仍不在此闭集(fail-closed)。
            | Some("source_not_ready")
    )
}

/// 本次写尝试是否**零字节的写闸拒绝**(可与瞬态重读重试组合):
/// 只有写闸自己的固定码(`verify_failed` / 瞬时不可得)算;
/// `WriteError::Timeout`、`Stale` 与其它 `Failed`(实际 IO 失败)一律 false。
fn zero_byte_gate_rejection(outcome: &Result<(), WriteError>) -> bool {
    matches!(
        outcome,
        Err(WriteError::Failed(message))
            if message == RUNTIME_ERR_VERIFY_FAILED
                || message.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE)
    )
}

fn runtime_key_frame_current(
    history: &TerminalHistoryStore,
    pane: &str,
    frame: &RuntimeKeyFrame,
) -> Result<(), &'static str> {
    let current = history.try_lock().map_err(|_| "frame_unavailable")?;
    let entry = current.get(pane).ok_or("frame_unavailable")?.clone();
    drop(current);
    let entry = entry.try_lock().map_err(|_| "frame_unavailable")?;
    let grid = entry.live_grid_handle().ok_or("frame_unavailable")?;
    drop(entry);
    if !Arc::ptr_eq(&grid, &frame.grid) {
        return Err("grid_replaced");
    }
    let mut current = grid.try_lock().ok_or("frame_unavailable")?;
    if current.resize_generation() != frame.resize {
        return Err("resize_changed");
    }
    if current
        .input_snapshot()
        .observation_fingerprint(frame.resize)
        != frame.fingerprint
    {
        return Err("fingerprint_changed");
    }
    if frame
        .styled
        .as_ref()
        .is_some_and(|expected| current.styled_snapshot() != *expected)
    {
        return Err("styled_frame_changed");
    }
    Ok(())
}

// 定位区间不是 picker 身份：按 Agent 核验标题/页脚声明及原生焦点/档位结构。
fn owned_native_picker_frame(
    agent: &str,
    screen: &str,
    styled: Option<&StyledRuntimeScreen>,
    titles: &[&str],
    footers: &[&str],
) -> bool {
    match agent {
        "opencode" => {
            let declared_model = titles.contains(&"Select model") && footers.contains(&"ctrl+f");
            let declared_variant = titles.contains(&"Select variant");
            return (declared_model || declared_variant)
                && styled.is_some_and(crate::agent_runtime::owned_opencode_model_picker_frame);
        }
        "codex" => return owned_codex_picker_frame(screen, titles, footers),
        "claude-code"
            if !titles.is_empty()
                && titles
                    .iter()
                    .all(|title| matches!(*title, "Select model" | "Effort"))
                && footers == ["Esc to cancel"] => {}
        "kimi-code"
            if !titles.is_empty()
                && titles.iter().all(|title| {
                    matches!(
                        *title,
                        "Select a model" | "Select thinking effort" | "Select permission mode"
                    )
                })
                && footers == ["Esc cancel"] => {}
        _ => return false,
    }
    let lines: Vec<_> = screen.lines().map(str::trim).collect();
    let Some(start) = lines.iter().position(|line| {
        titles.iter().any(|title| {
            line.eq_ignore_ascii_case(title)
                || (*title == "Select a model"
                    && line
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .eq_ignore_ascii_case("Select a model (type to search)"))
        })
    }) else {
        return false;
    };
    let Some(end) = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, line)| {
            footers
                .iter()
                .any(|footer| !footer.is_empty() && line.contains(footer))
        })
        .map(|(i, _)| i)
    else {
        return false;
    };
    // Kimi v2.4.0 把提示行放在标题下方；它仍是独立证据，实际行区止于底部分隔线。
    let end = if end <= start + 2
        && titles.iter().any(|title| {
            title.eq_ignore_ascii_case("Select a model")
                || title.eq_ignore_ascii_case("Select thinking effort")
        }) {
        let Some(separator) = lines
            .iter()
            .enumerate()
            .skip(end + 1)
            .find(|(_, line)| line.chars().count() >= 20 && line.chars().all(|ch| ch == '─'))
            .map(|(index, _)| index)
        else {
            return false;
        };
        separator
    } else {
        end
    };
    let body = &lines[start + 1..end];
    let effort = titles
        .iter()
        .any(|title| title.to_lowercase().contains("effort"));
    if effort {
        let levels = ["off", "low", "medium", "high", "xhigh", "max", "auto"];
        (body.iter().any(|line| line.contains('▲'))
            && body.iter().any(|line| {
                line.split_whitespace()
                    .any(|word| levels.contains(&word.to_lowercase().as_str()))
            }))
            || body.iter().any(|line| {
                levels
                    .iter()
                    .any(|level| line.to_lowercase().contains(&format!("[ {level} ]")))
            })
    } else {
        body.iter().any(|line| {
            line.strip_prefix('❯')
                .is_some_and(|rest| !rest.trim().is_empty())
        })
    }
}

fn owned_codex_picker_frame(screen: &str, titles: &[&str], footers: &[&str]) -> bool {
    const FOOTER: &str = "enter select · esc back";
    let lines: Vec<_> = screen.lines().map(str::trim).collect();
    let Some(start) = lines.iter().rposition(|line| {
        matches!(
            *line,
            "Select Model and Effort" | "Update Model Permissions"
        ) && titles.contains(line)
    }) else {
        return false;
    };
    if !footers.contains(&FOOTER) {
        return false;
    }
    let Some(end) = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(index, line)| (*line == FOOTER).then_some(index))
    else {
        return false;
    };
    let mut focus_count = 0;
    let mut indices = std::collections::HashSet::new();
    for line in &lines[start + 1..end] {
        let focused = line.starts_with('›');
        let content = line.strip_prefix('›').unwrap_or(line).trim_start();
        let Some((index, label)) = content.split_once(". ") else {
            if focused {
                return false;
            }
            continue;
        };
        if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
            if focused {
                return false;
            }
            continue;
        }
        let Ok(index) = index.parse::<usize>() else {
            return false;
        };
        if index == 0 || !indices.insert(index) || label.trim().is_empty() {
            return false;
        }
        if lines[start] == "Update Model Permissions" {
            let labels = [
                "Ask for approval",
                "Approve for me",
                "Full Access",
                "Read Only",
            ];
            let Some(expected) = labels.get(index - 1) else {
                return false;
            };
            let Some(suffix) = label.strip_prefix(expected) else {
                return false;
            };
            if !suffix.is_empty()
                && !suffix.starts_with("  ")
                && !suffix.starts_with(" (current)")
                && !suffix.starts_with(" (disabled)")
                && !suffix.starts_with(" (disabled: ")
            {
                return false;
            }
        }
        focus_count += usize::from(focused);
    }
    focus_count == 1 && !indices.is_empty()
}

struct RuntimeCoordination {
    engine: CoordinationEngine,
    target: AgentInstanceKey,
    lease: Option<RuntimeConfigLease>,
    authority: SchedulingAuthority,
    writer_epoch: u64,
    _owned_phase: Option<kaya_core::coordination::input_phase::OwnedInputPhaseLease>,
    runtime: tokio::runtime::Handle,
}

#[derive(Clone)]
struct RuntimeKeyPermission {
    engine: CoordinationEngine,
    target: AgentInstanceKey,
    lease: Option<RuntimeConfigLease>,
    authority: SchedulingAuthority,
    writer_epoch: u64,
    runtime: tokio::runtime::Handle,
}
impl RuntimeCoordination {
    fn key_permission(&self) -> RuntimeKeyPermission {
        RuntimeKeyPermission {
            engine: self.engine.clone(),
            target: self.target.clone(),
            lease: self.lease.clone(),
            authority: self.authority,
            writer_epoch: self.writer_epoch,
            runtime: self.runtime.clone(),
        }
    }
}
impl RuntimeKeyPermission {
    fn check(
        &self,
        registry: &AgentStateRegistry,
    ) -> Result<kaya_core::coordination::work_store::GateReceipt, String> {
        match &self.lease {
            Some(lease) => self
                .runtime
                .block_on(
                    self.engine
                        .check_runtime_config_gate(lease.clone(), registry),
                )
                .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_owned()),
            None => {
                if self.authority != SchedulingAuthority::Legacy {
                    return Err(RUNTIME_ERR_VERIFY_FAILED.into());
                }
                self.runtime
                    .block_on(self.engine.check_legacy_runtime_config_gate(
                        self.writer_epoch,
                        self.target.clone(),
                        registry,
                    ))
                    .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_owned())
            }
        }
    }
}

#[derive(Clone)]
struct RuntimeIdentityReader {
    gate: Arc<RuntimeReadGate>,
    writers: kaya_core::pty::TerminalWriterStore,
    pane: String,
    catalog: Catalog,
    #[cfg(test)]
    hooks: Option<RuntimeReadHooks>,
}
impl RuntimeIdentityReader {
    /// 采样当前前台身份(**保留采样期间读到的全部身份**)。
    ///
    /// 「暂不可得」与「真实更换」必须分开:
    /// - 读不到前台身份 / 读不到启动时间 / 采样期间前台在变 → **瞬时**;
    /// - 读到身份但与目标不同 → **真实更换**(由**带目标**的调用方判定)。
    ///
    /// 所以这里**不**把「agent 不是预期的那个」提前变成错误 —— 那属于
    /// 「真实更换」的判定,必须由带目标的调用方做。
    fn observation(&self, deadline: Instant) -> Result<IdentityObservation, String> {
        let writers = self.writers.clone();
        let pane = self.pane.clone();
        let catalog = self.catalog.clone();
        #[cfg(test)]
        let hooks = self.hooks.clone();
        self.gate
            .run_until(deadline, move || {
                #[cfg(test)]
                if let Some(hooks) = hooks {
                    return complete_foreground_identity(
                        deadline,
                        || (hooks.foreground)(),
                        |pid| (hooks.identity)(pid),
                    );
                }
                complete_foreground_identity(
                    deadline,
                    || sample_foreground_process(&writers, &pane, &catalog),
                    instance_identity_for_pid,
                )
            })
            .map_err(identity_observation_error)?
    }
}

fn runtime_key_source_ready(
    registry: &AgentStateRegistry,
    pane: &str,
    agent: &str,
    generation: &str,
    receipt: &kaya_core::coordination::work_store::GateReceipt,
    coordinated: bool,
) -> Result<(), &'static str> {
    // **瞬时就绪**与**持久不匹配**必须分开:只有前者可以按瞬态重读重试,
    // 后者(实例 / 代号 / cwd / pane 已换)重试会掩盖真实换代,甚至给新
    // cwd 重新签发许可。`source_not_ready` = 注册表锁瞬时争用 / 安全观察
    // 尚未就绪;`source_mismatch` = 持久不匹配,一律 fail-closed。
    let current = registry.try_lock().ok_or("source_not_ready")?;
    let entry = current.get(pane).ok_or("source_mismatch")?;
    if entry.agent_id != agent
        || !entry.observed_instance_checked
        || entry.observed_instance_generation.as_deref() != Some(generation)
        || entry.state == AgentRunState::Exited
        || !receipt.matches_cwd(entry)
    {
        return Err("source_mismatch");
    }
    if coordinated
        && (!entry.try_safety_observation_ready()
            || current
                .values()
                .any(|entry| !entry.try_safety_observation_ready()))
    {
        return Err("source_not_ready");
    }
    Ok(())
}

#[cfg(test)]
#[derive(Clone)]
struct RuntimeReadHooks {
    /// 一次前台读数(**同一份进程表**解释出的 before/after 两份读数)。
    foreground: Arc<dyn Fn() -> Result<ForegroundReadings, String> + Send + Sync>,
    identity: Arc<dyn Fn(i32) -> InstanceIdentity + Send + Sync>,
    /// 测试钩子:该 pid 是否**已被 OS 明确证明不存在**(true = 死)。
    ///
    /// 生产路径没有这个钩子:死亡证据由 `os_instance_dead` 直接问 OS。
    death: Arc<dyn Fn(i32) -> bool + Send + Sync>,
}

impl<R: tauri::Runtime> PtyRuntimeSession<R> {
    /// 构造会话(不采样 —— 采样由 [`PtyRuntimeSession::refresh`] 触发)。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        app: tauri::AppHandle<R>,
        tab_id: String,
        expected_agent_id: String,
        writer: SharedWriter,
        domain: Arc<PaneWriteDomain>,
        alive: Arc<AtomicBool>,
        history: kaya_core::pty::TerminalHistoryStore,
        writers: kaya_core::pty::TerminalWriterStore,
        catalog: Catalog,
        state_registry: AgentStateRegistry,
        request_deadline: Instant,
    ) -> Self {
        let (watcher, _warnings) = InteractionWatcher::new(&catalog);
        Self {
            app,
            tab_id,
            expected_agent_id,
            writer,
            domain,
            alive,
            history,
            writers,
            catalog,
            watcher,
            state_registry,
            observed_agent_id: String::new(),
            selected_model_alias: None,
            instance: InstanceIdentity {
                pid: 0,
                started_at: 0,
            },
            last_screen: String::new(),
            last_frame: None,
            last_styled_screen: None,
            last_screen_was_styled: false,
            last_write_gate_reason: None,
            write_gate_reason: Arc::new(std::sync::Mutex::new(WriteGateTrace::default())),
            #[cfg(test)]
            write_gate_logs_in_domain: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            transient_screen_failures: std::sync::atomic::AtomicUsize::new(0),
            last_read_transient: std::sync::atomic::AtomicBool::new(false),
            poisoned: false,
            last_write_retry_safe: false,
            explicit_user_action: false,
            continuation_check: None,
            request_deadline,
            operation_deadline: request_deadline,
            read_gate: runtime_read_gate(),
            coordination: None,
            config_write_started: false,
            config_input_started: Arc::new(AtomicBool::new(false)),
            native_input_evidence: Default::default(),
            native_picker_open: Arc::new(AtomicBool::new(false)),
            config_writes_completed: true,
            #[cfg(test)]
            read_hooks: None,
            #[cfg(test)]
            writer_check_hook: None,
            #[cfg(test)]
            forced_write_gate_once: None,
        }
    }

    fn operation_until(&self, limit: Duration) -> Instant {
        self.operation_deadline
            .min(self.request_deadline)
            .min(Instant::now() + limit)
    }

    /// transient 重试的等待:在**同一个绝对期限内**轮询一次。
    ///
    /// 返回 false = 预算已耗尽 → 调用方收敛成「这一步没等到画面」
    /// (fail-closed)。绝不越出字段 / 操作预算,也不无限重试。
    fn wait_for_transient_retry(&self, deadline: Instant) -> bool {
        wait_transient_retry(deadline)
    }

    fn check_deadline(&self) -> Result<(), String> {
        render_within_deadline(self.operation_deadline.min(self.request_deadline))
            .map_err(ScreenError::into_message)
    }

    /// 初始采样:前台身份 + **实例身份**(进程 id + 启动时间)。
    ///
    /// 必须在任何写入之前跑一次 —— `RuntimeSession::agent_id()` 返回的
    /// 是这里缓存的身份(缓存字段只能由 `&mut self` 的方法更新)。
    ///
    /// 失败 = 该 pane 当前没有可识别的前台 agent → 实例已换(旧意图
    /// 作废,绝不写进新实例)。
    /// 最近一次写入闸拒绝的固定短码(零正文;单测断言用)。
    #[cfg(test)]
    pub(crate) fn last_write_gate_reason(&self) -> Option<&'static str> {
        self.last_write_gate_reason
    }

    /// 域内(持 pane writer 锁)观察到的写入闸诊断**落盘**次数。
    ///
    /// M1 回归:诊断是同步文件写,不得在写域的 in-flight 点里做 —— 落盘
    /// 必须在写尝试之后补记。
    #[cfg(test)]
    pub(crate) fn write_gate_logs_in_domain(&self) -> usize {
        self.write_gate_logs_in_domain.load(Ordering::SeqCst)
    }

    /// 写入闸诊断已落盘的条数(域外补记后可见)。
    #[cfg(test)]
    pub(crate) fn write_gate_diagnostics_emitted(&self) -> usize {
        self.write_gate_reason
            .lock()
            .ok()
            .map(|trace| trace.emitted)
            .unwrap_or(0)
    }

    /// 写入闸各步的**顺序**轨迹(零正文固定短码;单测断言用)。
    ///
    /// 用途:锁定「写前最后一项证据」—— 末检里的 frame 复核必须排在
    /// 许可 / 身份 / 来源核对**之后**(N1)。
    #[cfg(test)]
    pub(crate) fn write_gate_steps(&self) -> Vec<&'static str> {
        self.write_gate_reason
            .lock()
            .ok()
            .map(|trace| trace.steps.clone())
            .unwrap_or_default()
    }

    pub fn refresh(&mut self) -> Result<(), String> {
        self.check_deadline()?;
        // 完整身份（包括可能阻塞的 started_at）在同一个只读单飞任务内
        // 采样并复验；worker 没有 session/写域发布权。
        let (agent, instance) = self.sample_foreground().map_err(|error| {
            if error.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) {
                RUNTIME_ERR_VERIFY_FAILED.to_string()
            } else {
                RUNTIME_ERR_INSTANCE_CHANGED.to_string()
            }
        })?;
        if agent != self.expected_agent_id {
            return Err(RUNTIME_ERR_INSTANCE_CHANGED.to_string());
        }
        if !self.catalog.supports_programmatic_input(&agent) {
            return Err(RUNTIME_ERR_UNSUPPORTED.to_owned());
        }
        // I/O 返回期间可能已替换 PTY；只接收当前域、存活且未过期的结果。
        if !self.alive.load(Ordering::SeqCst)
            || !self
                .writers
                .write_domain(&self.tab_id)
                .is_some_and(|(domain, _, alive, _)| {
                    Arc::ptr_eq(&domain, &self.domain) && alive.load(Ordering::SeqCst)
                })
        {
            return Err(RUNTIME_ERR_INSTANCE_CHANGED.to_string());
        }
        self.check_deadline()?;
        self.observed_agent_id = agent;
        self.instance = instance;
        self.domain.pin_runtime_input_target(instance.generation());
        Ok(())
    }

    /// 初始采样:前台身份 + **实例身份**(进程 id + 启动时间)。
    ///
    /// 读不到稳定身份 → **瞬时不可得**(可重试),不是「实例已换」——
    /// 后者会让前端把用户的待生效意图整条丢掉。
    fn sample_foreground(&self) -> Result<(String, InstanceIdentity), String> {
        let writers = self.writers.clone();
        let tab_id = self.tab_id.clone();
        let catalog = self.catalog.clone();
        let deadline = self.operation_deadline.min(self.request_deadline);
        #[cfg(test)]
        let hooks = self.read_hooks.clone();
        let observation = self.read_gate.run_until(deadline, move || {
            #[cfg(test)]
            if let Some(hooks) = hooks {
                return complete_foreground_identity(
                    deadline,
                    || (hooks.foreground)(),
                    |pid| (hooks.identity)(pid),
                );
            }
            complete_foreground_identity(
                deadline,
                || sample_foreground_process(&writers, &tab_id, &catalog),
                instance_identity_for_pid,
            )
        })??;
        let (agent, instance) = observation.stable_identity().ok_or_else(|| {
            // 读不到稳定身份 → 瞬时(带具体原因短码,零正文)。
            let reason = observation.unavailable.unwrap_or(IDENTITY_UNSTABLE);
            format!("{RUNTIME_SESSION_ERR_UNAVAILABLE}{reason}")
        })?;
        Ok((agent, instance))
    }

    /// 当前**实例身份**(进程 id + 启动时间)。
    ///
    /// unix:前台进程组 leader 的 pid + 它的启动时间(便宜的 syscall);
    /// Windows:进程树匹配到的 CLI 进程 pid + 它的启动时间(不再是恒定的
    /// 会话 shell pid —— 那样认不出「同 agent 换实例」)。
    fn identity_reader(&self) -> RuntimeIdentityReader {
        RuntimeIdentityReader {
            gate: self.read_gate.clone(),
            writers: self.writers.clone(),
            pane: self.tab_id.clone(),
            catalog: self.catalog.clone(),
            #[cfg(test)]
            hooks: self.read_hooks.clone(),
        }
    }

    /// 实例身份复核:**每次写入与每次核验前**都重新读一次当前身份 ——
    /// 同 agent 换实例(旧进程退出、另一个顶上)时身份代号必变。
    fn check_instance(&self) -> Result<(), String> {
        self.check_instance_until(self.identity_recheck_window())
    }

    /// 身份复核:**瞬时不可得**时在**同一个绝对期限**内有界重试。
    ///
    /// 「暂不可得」与「真实更换」必须分开(2026-11-11):
    /// - 真实更换 / 退出 → `agent_runtime_instance_changed`(零写入,
    ///   旧意图作废,**不重试**);
    /// - 持续未知 → 期限耗尽后报「暂不可得」(`runtime_session_unavailable:`,
    ///   零写入,**可重试** —— 报「实例已换」会让前端把用户的待生效意图
    ///   整条丢掉)。
    fn check_instance_until(&self, deadline: Instant) -> Result<(), String> {
        let reader = self.identity_reader();
        match verify_instance_identity(
            &reader,
            deadline.min(self.operation_deadline),
            &self.instance,
            &self.expected_agent_id,
        ) {
            IdentityVerdict::Match => Ok(()),
            IdentityVerdict::Changed(error) => {
                invalidate_unavailable_evidence(
                    &self.state_registry,
                    &self.tab_id,
                    &self.observed_agent_id,
                );
                Err(error)
            }
            IdentityVerdict::Unavailable(error) => {
                // 「读不到」**不是**退出证据(项目不变量「识别不确定 ≠ 退出
                // 证据」):只有 OS 明确证明**原 pid** 已死、且注册表仍指向
                // **本实例**,才允许收敛成「实例已换」(终局,前端丢弃待生效
                // 意图);其它未知一律保持「暂不可得」(可重试,零写入)。
                if self.instance_death_proven() {
                    crate::verify_trace::log_driver_gate("instance_death_proven");
                    return Err(invalidate_on_instance_change(
                        &self.state_registry,
                        &self.tab_id,
                        &self.observed_agent_id,
                    ));
                }
                crate::verify_trace::log_driver_gate("identity_transient_unavailable");
                // 「读不到」卡在哪一步(固定短码,零正文):让现场一眼看出
                // 是排队(读闸被占)、前台读不到、还是采样不稳定。
                if let Some(reason) = unavailable_reason(&error) {
                    crate::verify_trace::log_driver_gate(reason);
                }
                invalidate_unavailable_evidence(
                    &self.state_registry,
                    &self.tab_id,
                    &self.observed_agent_id,
                );
                Err(error)
            }
        }
    }

    /// 读 / 写 / 状态路径统一使用的**身份复核窗口**:以**绝对**
    /// `operation_deadline`(已被 request deadline 与字段 deadline 收紧)为
    /// 基准,而不是本步的 2s 读/写预算。
    ///
    /// 为什么不能沿用分步预算(2026-11-17):`read_screen_within` / `state` /
    /// 写闸在同一步里先读屏、再过协调闸,然后才复核身份;分步预算被这些
    /// 工作吃掉后,`identity_window(step_deadline)` 在检查开始时就会是 0 ——
    /// 真机 run b5c7f9667b30 / 14514df4d9c2 里
    /// `identity_transient_unavailable` 与
    /// `identity_observation_window_exceeded` **同一毫秒成对出现**(A 侧 8 个
    /// agent pane),而 C(2 pane)与稍后的 thinking 都成功。窗口仍然被
    /// operation / request deadline 与 1s 上限双重封顶;两次一致身份采样与
    /// 「未知即零写入」不变。
    fn identity_recheck_window(&self) -> Instant {
        self.identity_window(self.operation_deadline)
    }

    /// 身份复核的**有界重试窗口**:当前操作剩余预算的**一半**、上限 1s。
    ///
    /// - 域外复核要**两次**前台采样:真机上单次观察可能超过旧的固定
    ///   400ms(run 79f413117ff7 的 `identity_observation_window_exceeded`)
    ///   → 固定窗口会**系统性拒绝**本可完成的复核;
    /// - 取**剩余预算的一半**:既给得起一次完整观察,又把另一半留给
    ///   「取写域 → 逐键写 → 写后核验」;
    /// - **绝不超出剩余预算**(剩余不足时按剩余),**不延长** operation /
    ///   request deadline;
    /// - 窗口内**只重采身份**,不写任何字节;窗口耗尽 → 零写入、报「暂不可得」
    ///   (可重试),绝不报「实例已换」。
    fn identity_window(&self, deadline: Instant) -> Instant {
        let remaining = deadline.saturating_duration_since(Instant::now());
        Instant::now() + identity_window_for(remaining)
    }

    /// 「原实例 pid 是否已被 OS 明确证明不存在」的探针(测试可注入)。
    ///
    /// 生产直接问 OS;单测注入假探针,不依赖真机上有那个进程。
    fn instance_death_probe(&self) -> Arc<dyn Fn(i32) -> bool + Send + Sync> {
        #[cfg(test)]
        if let Some(hooks) = self.read_hooks.as_ref() {
            return hooks.death.clone();
        }
        Arc::new(os_instance_dead)
    }

    /// 「原实例已退出」的**明确证据**(OS 死亡 + 注册表仍指向本实例)。
    ///
    /// 缺任何一条都只是「未知」——未知 ≠ 退出证据。
    fn instance_death_proven(&self) -> bool {
        let death = self.instance_death_probe();
        instance_death_proven(
            &self.state_registry,
            &self.tab_id,
            &self.expected_agent_id,
            &self.instance.generation(),
            self.instance.pid,
            death.as_ref(),
        )
    }

    /// 有界读画面:一个绝对期限贯穿「取 history entry 锁 → 取网格锁 →
    /// 渲染」,每一步只用**剩余**时间。
    fn read_screen_until(&self, deadline: Instant) -> Result<String, ScreenError> {
        self.read_with_grid_until(deadline, |grid| grid.snapshot().text)
    }

    fn read_sample_until(&self, deadline: Instant) -> Result<RuntimeScreenSample, ScreenError> {
        self.read_with_grid_until(deadline, |grid| RuntimeScreenSample {
            text: grid.snapshot().text,
            frame: grid.observation_frame(Instant::now()),
        })
    }

    fn read_with_grid_until<T>(
        &self,
        deadline: Instant,
        read_grid: impl FnOnce(&mut kaya_core::pty::screen::ScreenGrid) -> T,
    ) -> Result<T, ScreenError> {
        self.try_read_with_grid_until(deadline, read_grid)
            .inspect_err(|_| {
                invalidate_unavailable_evidence(
                    &self.state_registry,
                    &self.tab_id,
                    &self.observed_agent_id,
                );
            })
    }

    fn lock_grid_until<T>(
        &self,
        deadline: Instant,
        read_grid: impl FnOnce(&mut kaya_core::pty::screen::ScreenGrid) -> T,
    ) -> Result<T, ScreenError> {
        render_within_deadline(deadline)?;
        let Some(entry) = kaya_core::pty::get_history_entry(&self.history, &self.tab_id) else {
            return Err(ScreenError::Gone);
        };
        // 外层 history 锁有界获取(dispatcher 卡住时不能把执行挂死)。
        let entry = match try_lock_entry(&entry, deadline) {
            Some(guard) => guard,
            None => return Err(ScreenError::Unavailable),
        };
        let Some(grid) = entry.live_grid_handle() else {
            return Err(ScreenError::Unavailable);
        };
        // 网格锁有界获取。
        let Some(mut grid) = try_lock_grid(&grid, deadline) else {
            return Err(ScreenError::Unavailable);
        };
        let value = read_grid(&mut grid);
        // 渲染可能超预算(全屏渲染要拷贝 rows×cols)—— 期限是硬的:超了
        // 就是「这一次没赶上」(瞬时不可用,可重试),不返回陈旧画面。
        render_within_deadline(deadline)?;
        Ok(value)
    }

    fn try_read_with_grid_until<T>(
        &self,
        deadline: Instant,
        read_grid: impl FnOnce(&mut kaya_core::pty::screen::ScreenGrid) -> T,
    ) -> Result<T, ScreenError> {
        let deadline = deadline
            .min(self.operation_deadline)
            .min(self.request_deadline);
        #[cfg(test)]
        {
            // 单测钩子:模拟「瞬时不可用」(PTY 刚吐出一帧时 dispatcher 正
            // 持着 entry 锁)。计数归零后恢复正常读屏;生产路径无此分支。
            if self
                .transient_screen_failures
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(ScreenError::Unavailable);
            }
        }
        self.lock_grid_until(deadline, read_grid)
    }

    /// 样式帧采样:**同一把网格锁**内读出正文 + 样式 + 真实观察帧(含 resize
    /// 代际、尺寸与光标),三份投影必然来自**同一帧**。
    ///
    /// **不**跨帧拼装:正文与样式来自不同渲染时刻的组合就是假证据。
    /// 折叠正文供写入门复核(与纯文本读路径同款),样式帧与真实 `ScreenFrame`
    /// 供样式路径与 picker 关闭核验消费。
    fn try_read_styled_until(&self, deadline: Instant) -> Result<StyledScreenSample, ScreenError> {
        let deadline = deadline
            .min(self.operation_deadline)
            .min(self.request_deadline);
        self.lock_grid_until(deadline, |grid| StyledScreenSample {
            collapsed_text: grid.snapshot().text,
            styled: grid.styled_snapshot(),
            frame: grid.observation_frame(Instant::now()),
        })
    }

    /// 只接受 watcher 多轮稳定后签发、与当前实例/帧/尺寸代际一致的证明。
    /// Idle 事件与 Busy 事件之间的旧状态不能放行已变化的画面；长期空闲
    /// 没有年龄门槛。resize 后由 watcher 重新稳定并替换内存证明。
    fn watcher_reports_idle(&self, tail: &str, resize_generation: u64) -> bool {
        state_registry::entry_snapshot(&self.state_registry, &self.tab_id).is_some_and(|entry| {
            runtime_idle_evidence_matches(
                &entry,
                &self.observed_agent_id,
                &self.instance.generation(),
                tail,
                resize_generation,
            )
        })
    }
}

fn runtime_idle_evidence_matches(
    entry: &state_registry::AgentInstanceState,
    agent: &str,
    generation: &str,
    tail: &str,
    resize: u64,
) -> bool {
    entry.state == AgentRunState::Idle
        && entry.agent_id == agent
        && entry
            .runtime_idle_proof
            .as_ref()
            .is_some_and(|proof| proof.matches(agent, generation, tail, resize))
}

/// 状态裁决的**纯函数**内核(2026-10-30 review I1/M3)。
///
/// 默认拒绝式判据:
/// - waiting 菜单在屏 → `Waiting`;
/// - 注册表**没报过 Idle** → `Busy`;
/// - 当前帧命中 idle_patterns 且未命中 busy_patterns → `Idle`;
/// - 其余 → `Busy`。
///
/// 抽成纯函数是为了能用**真实帧 fixture + 真实 catalog 正则**覆盖
/// 「Claude 干活时输入行仍在屏」这类形态(此前生产路径
/// `PtyRuntimeSession::state()` 零测试覆盖,只有 fake 会话替身)。
pub(crate) fn decide_runtime_state(
    agent_id: &str,
    frame: &ScreenFrame,
    watcher: &InteractionWatcher,
    registry_idle: bool,
) -> RuntimeSessionState {
    if watcher.is_waiting(agent_id, frame) {
        RuntimeSessionState::Waiting
    } else if registry_idle && watcher.is_idle(agent_id, frame) {
        RuntimeSessionState::Idle
    } else {
        RuntimeSessionState::Busy
    }
}

impl<R: tauri::Runtime> PtyRuntimeSession<R> {
    fn prepare_coordination(
        &mut self,
        engine: CoordinationEngine,
        admitted: SchedulingAuthority,
        admitted_writer_epoch: u64,
        patch_hash: String,
        fields: Vec<String>,
        runtime: tokio::runtime::Handle,
    ) -> Result<(), String> {
        let authority = runtime
            .block_on(engine.scheduling_authority())
            .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_owned())?;
        if authority.authority != admitted
            || authority.writer_epoch != admitted_writer_epoch
            || authority.tombstone
            || !matches!(
                admitted,
                SchedulingAuthority::Legacy | SchedulingAuthority::Coordination
            )
        {
            return Err(RUNTIME_ERR_VERIFY_FAILED.into());
        }
        let target = AgentInstanceKey {
            device_id: engine.device_id().into(),
            pane_id: self.tab_id.clone(),
            agent_id: self.expected_agent_id.clone(),
            generation: self.instance_generation(),
            native_session_id: None,
        };
        let lease = if admitted == SchedulingAuthority::Coordination {
            Some(
                runtime
                    .block_on(engine.begin_runtime_config(
                        target.clone(),
                        patch_hash,
                        fields,
                        &self.state_registry,
                    ))
                    .map_err(|_| RUNTIME_ERR_BUSY.to_owned())?,
            )
        } else {
            None
        };
        if let Some(lease) = &lease {
            kaya_core::coordination::runtime_config_exit::register_runtime_config_domain(
                lease,
                self.domain.clone(),
            );
        }
        let owned_phase = if let Some(lease) = &lease {
            let epoch = self
                .domain
                .runtime_config_input_epoch()
                .ok_or_else(|| RUNTIME_ERR_VERIFY_FAILED.to_owned())?;
            let target = lease.target.clone();
            let started = self.config_input_started.clone();
            let evidence = self.native_input_evidence.clone();
            let picker_open = self.native_picker_open.clone();
            let domain = self.domain.clone();
            let writer = self.writer.clone();
            let writers = self.writers.clone();
            let history = self.history.clone();
            let registry = self.state_registry.clone();
            let deadline = self.request_deadline;
            let watcher = InteractionWatcher::new(&self.catalog).0;
            let baseline =
                crate::coordination_tauri::read_owned_phase_screen(&history, &target.pane_id);
            let marker = kaya_core::coordination::input_phase::OwnedInputPhaseLease::new(
                lease.effect.effect_id.clone(),
                lease
                    .effect
                    .claim_id
                    .clone()
                    .ok_or_else(|| RUNTIME_ERR_VERIFY_FAILED.to_owned())?,
                lease
                    .effect
                    .claim_revision
                    .ok_or_else(|| RUNTIME_ERR_VERIFY_FAILED.to_owned())?,
                target.clone(),
                kaya_core::coordination::outbox::ExecutionOutboxKind::RuntimeConfig,
                &self.domain,
                epoch,
                move |observed_at, captured_at, frame_fingerprint| {
                    if !started.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        return false;
                    }
                    let Some((current_domain, current_writer, alive, _)) =
                        writers.write_domain(&target.pane_id)
                    else {
                        return false;
                    };
                    if !Arc::ptr_eq(&domain, &current_domain)
                        || !Arc::ptr_eq(&writer, &current_writer)
                        || !alive.load(Ordering::SeqCst)
                    {
                        return false;
                    }
                    let Some(entry) = state_registry::entry_snapshot(&registry, &target.pane_id)
                    else {
                        return false;
                    };
                    if entry.agent_id != target.agent_id
                        || !entry.observed_instance_checked
                        || !entry.safety_observation_continuous()
                        || entry.observed_instance_generation.as_deref()
                            != Some(target.generation.as_str())
                        || entry.state == AgentRunState::Exited
                    {
                        return false;
                    }
                    let Some((_, initial_raw, initial_grid, initial_resize)) = &baseline else {
                        return false;
                    };
                    let Some((screen, raw, grid, resize)) =
                        crate::coordination_tauri::read_owned_phase_screen(
                            &history,
                            &target.pane_id,
                        )
                    else {
                        return false;
                    };
                    // 只能解释同一原生原帧；消费时恢复picker/echo不能替旧Busy补证明。
                    if raw.observation_fingerprint(resize) != frame_fingerprint {
                        return false;
                    }
                    let frame = ScreenFrame::from_snapshot(&raw, resize, Instant::now());
                    if !Arc::ptr_eq(initial_grid, &grid)
                        || *initial_resize != resize
                        || watcher.has_busy_indicator(&target.agent_id, &frame)
                    {
                        return false;
                    }
                    let evidence = evidence.lock();
                    let Some(admitted_at) = evidence
                        .attempt
                        .as_ref()
                        .and_then(|attempt| attempt.admitted_at())
                    else {
                        return false;
                    };
                    if captured_at < admitted_at {
                        return false;
                    }
                    if evidence
                        .started_at
                        .is_some_and(|started| observed_at < started)
                        || evidence
                            .started
                            .is_some_and(|started| captured_at < started)
                    {
                        return false;
                    }
                    let own_baseline = !watcher.is_waiting(&target.agent_id, &frame)
                        && watcher.is_idle(&target.agent_id, &frame)
                        && initial_raw.observation_fingerprint(*initial_resize)
                            == frame_fingerprint;
                    // Resolved留下的Running只可解释逐字恢复的原空闲基线。
                    if entry.state == AgentRunState::Running {
                        return own_baseline;
                    }
                    let own_picker = picker_open.load(Ordering::SeqCst)
                        && evidence
                            .started
                            .is_none_or(|declared| admitted_at >= declared)
                        && evidence.picker.as_ref().is_some_and(|(title, footer)| {
                            let styled = if target.agent_id == "opencode" {
                                let Some(mut current) = grid.try_lock() else {
                                    return false;
                                };
                                if current.resize_generation() != resize
                                    || current.input_snapshot().observation_fingerprint(resize)
                                        != frame_fingerprint
                                {
                                    return false;
                                }
                                Some(current.styled_snapshot())
                            } else {
                                None
                            };
                            owned_native_picker_frame(
                                &target.agent_id,
                                &screen,
                                styled.as_ref(),
                                title,
                                footer,
                            )
                        });
                    own_picker
                        || (!watcher.is_waiting(&target.agent_id, &frame)
                            && (evidence
                                .echo
                                .as_ref()
                                .is_some_and(|echo| echo.matches(&raw))
                                || own_baseline))
                },
            );
            runtime
                .block_on(engine.store().register_owned_input_phase(marker.marker()))
                .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_owned())?;
            Some(marker)
        } else {
            None
        };
        self.coordination = Some(RuntimeCoordination {
            engine,
            target,
            lease,
            authority: admitted,
            writer_epoch: admitted_writer_epoch,
            _owned_phase: owned_phase,
            runtime,
        });
        self.check_coordination_gate()
    }

    fn check_coordination_gate(&self) -> Result<(), String> {
        let Some(context) = &self.coordination else {
            #[cfg(test)]
            return Ok(()); // 测试/live fixture独立构造，无生产IPC。
            #[cfg(not(test))]
            return Err(RUNTIME_ERR_VERIFY_FAILED.into());
        };
        context
            .key_permission()
            .check(&self.state_registry)
            .map(|_| ())
    }

    fn settle_coordination(&mut self, all_fields_applied: bool) -> Result<(), String> {
        let Some(mut context) = self.coordination.take() else {
            return Ok(());
        };
        let Some(lease) = context.lease.take() else {
            return Ok(());
        };
        if self.config_write_started {
            // 即使native关闭候选已经清闸，失败/提前退出也须保留到真实Claim结算。
            self.domain.set_native_picker(true);
        }
        let closing_capture = self.config_write_started.then(|| {
            state_registry::begin_safety_observation_capture_with_projects(
                &self.state_registry,
                &self.tab_id,
                context.engine.projects(),
            )
        });
        let identity_current = self.check_instance().is_ok();
        let closing = (identity_current && self.config_write_started)
            .then(|| {
                crate::coordination_tauri::read_owned_phase_captured_screen(
                    &self.history,
                    &self.tab_id,
                )
            })
            .flatten();
        let picker_closed = !self.config_write_started
            || closing.as_ref().is_some_and(|(_, raw, _, resize, _)| {
                let frame = ScreenFrame::from_snapshot(raw, *resize, Instant::now());
                self.watcher.is_idle(&self.observed_agent_id, &frame)
                    && !self.watcher.is_waiting(&self.observed_agent_id, &frame)
            });
        // 原生关闭核验也是一次真实原帧采样；phase必须保持有效直到history耐久消费。
        if let Some((_, raw, _, resize, captured_at)) = closing {
            if let Some(capture) = closing_capture {
                // related-frame 登记吃的是观察的身份字段(tab/agent/代际),
                // 帧由原相位快照组装(帧身份与该快照逐字一致,不二次渲染)。
                capture.publish_related_frame(
                    &kaya_core::pty::interaction_watch::TabObservation::from_frame(
                        self.tab_id.clone(),
                        Some(lease.target.agent_id.clone()),
                        kaya_core::pty::screen_frame::ScreenFrame::from_snapshot(
                            &raw,
                            resize,
                            captured_at,
                        ),
                        Some(lease.target.generation.clone()),
                        None,
                    ),
                    Some(captured_at),
                    Some(raw.observation_fingerprint(resize)),
                );
            }
        } else {
            drop(closing_capture);
        }
        let claim_id = lease.effect.claim_id.clone();
        let result = context
            .runtime
            .block_on(context.engine.settle_runtime_config(
                lease,
                RuntimeConfigSettlement {
                    writes_started: self.config_write_started,
                    writes_completed: self.config_writes_completed && !self.poisoned,
                    picker_closed,
                    identity_current,
                    all_fields_applied,
                },
                &self.state_registry,
            ))
            .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_owned());
        let released = result.is_ok()
            && claim_id.as_deref().is_some_and(|id| {
                context
                    .runtime
                    .block_on(context.engine.execution().claim(id))
                    .ok()
                    .flatten()
                    .is_some_and(|claim| !claim.is_held())
            });
        // 只有真实Claim结算后才能解除已写域的picker屏障；fence/未知不能释放排队输入。
        self.domain
            .set_native_picker(self.config_write_started && !released);
        if released {
            if let Some(id) = claim_id {
                kaya_core::coordination::runtime_config_exit::forget_released_runtime_config_domain(
                    &id,
                );
            }
        }
        result
    }

    fn write_key_once(&mut self, key: RuntimeKey) -> Result<(), String> {
        // 写入闸的**零正文诊断**:下面每一条拒绝路径都留一个固定短码
        // (`WriteGateTrace` 闭集),现场只看得到「哪一道闸」,看不到任何
        // 终端正文、样式正文、键值或自由文本。
        //
        // 槽是会话级的:每次写尝试**重置**(不跨回合;重试的每一轮各自
        // 重置 —— 成功的一轮不得残留上一轮的拒绝短码),域内只**记**,
        // 落盘在写尝试之后补记(诊断不得在写域内做 I/O;域内记下的短码
        // 在写结果未知时也照常补记,不因超时等不确定结局而丢失)。
        self.last_write_retry_safe = false;
        self.last_write_gate_reason = None;
        let gate_reason = self.write_gate_reason.clone();
        if let Ok(mut current) = gate_reason.lock() {
            *current = WriteGateTrace::default();
        }
        let head_reason = gate_reason.clone();
        #[cfg(test)]
        if let Some(forced) = self.forced_write_gate_once.take() {
            match forced {
                "source_not_ready" => {
                    record_write_gate(&head_reason, "source_not_ready");
                    self.last_write_gate_reason = Some("source_not_ready");
                    self.last_write_retry_safe = true;
                    return Err(RUNTIME_ERR_VERIFY_FAILED.to_string());
                }
                "write_timeout" => {
                    // 末轮短码**看起来**是瞬态的(故意让重试条件只差
                    // retry_safe 这一道);Timeout 必须拒绝重试。
                    record_write_gate(&head_reason, "source_not_ready");
                    self.last_write_gate_reason = Some("source_not_ready");
                    self.last_write_retry_safe = false;
                    return Err("写入超时".to_string());
                }
                "write_failed" => {
                    record_write_gate(&head_reason, "source_not_ready");
                    self.last_write_gate_reason = Some("source_not_ready");
                    self.last_write_retry_safe = false;
                    return Err("write failed: io".to_string());
                }
                _ => {}
            }
        }
        self.check_deadline().inspect_err(|_| {
            record_write_gate(&head_reason, "deadline_exceeded");
        })?;
        if self.poisoned {
            record_write_gate(&head_reason, "poisoned");
            return Err("上一次写入超时,本次执行中止".into());
        }
        if !self.alive.load(Ordering::SeqCst) {
            // PTY 已关 = 那个实例已经不在了 → 按「实例没了」分类。
            record_write_gate(&head_reason, "pty_gone");
            return Err(format!("{RUNTIME_SESSION_ERR_GONE}该 tab 的 PTY 已关闭"));
        }
        // 身份复核:**瞬时不可得**在写域外有界重试(不持锁);真实更换 /
        // 退出 / 持续未知 → 零写入。
        self.check_instance_until(self.identity_recheck_window())
            .inspect_err(|error| {
                record_write_gate(&head_reason, write_gate_reason_for(error));
            })?;
        #[cfg(test)]
        trace_write_step(&head_reason, STEP_IDENTITY_RECHECK);
        self.check_coordination_gate().inspect_err(|_| {
            record_write_gate(&head_reason, "coordination_gate_denied");
        })?;
        #[cfg(test)]
        trace_write_step(&head_reason, STEP_COORDINATION);
        self.check_instance_until(self.identity_recheck_window())
            .inspect_err(|error| {
                record_write_gate(&head_reason, write_gate_reason_for(error));
            })?;
        #[cfg(test)]
        trace_write_step(&head_reason, STEP_IDENTITY_RECHECK);
        // 写窗口**只在写前闸跑完之后**才起算(独立复审 2026-11-17):两次身份
        // 复核各可吃到近 1s,若 deadline 在此之前求值,真正的
        // `write_until_guarded` 会在**零字节**时直接落 `WriteError::Timeout`
        // → `poisoned` + `config_write_started`(用户被迫独立 Ctrl+C / 重连)。
        // 窗口仍由 operation / request deadline 与 2s 双重封顶,不延长任何
        // 既有预算;身份复核的 operation 基准也不回退(仍用
        // `operation_deadline`,不因这里晚算而放大)。
        let deadline = self.operation_until(RUNTIME_WRITE_TIMEOUT);
        // 写窗口起算点(step 轨迹,台账 259;cfg(test) 插桩,零正文):
        // 与 deadline 求值同一块,锁「写窗口在两次身份复核与协调闸之后才
        // 起算」(早于域内的帧读 / 末检)。测试走真实写路径读取顺序。
        #[cfg(test)]
        trace_write_step(&head_reason, STEP_WRITE_DEADLINE);
        render_within_deadline(deadline).map_err(|error| {
            record_write_gate(&head_reason, "render_failed");
            ScreenError::into_message(error)
        })?;
        if !self.explicit_user_action && self.continuation_check.is_none() {
            record_write_gate(&head_reason, "continuation_missing");
            return Err(kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED.into());
        }
        let continuation_check = self.continuation_check.clone();
        if continuation_check
            .as_ref()
            .is_some_and(|check| !check.is_current())
        {
            record_write_gate(&head_reason, "continuation_not_current");
            return Err(kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED.into());
        }
        let bytes = encode_runtime_key(&key);
        let typed = matches!(key, RuntimeKey::Text(_) | RuntimeKey::Char(_));
        let binding_writers = self.writers.clone();
        let binding_domain = self.domain.clone();
        let binding_tab = self.tab_id.clone();
        let binding_generation = self.instance.generation();
        let binding_agent = self.expected_agent_id.clone();
        let explicit_user_action = self.explicit_user_action;
        let identity = self.identity_reader();
        let expected = self.instance;
        let permission = self
            .coordination
            .as_ref()
            .map(RuntimeCoordination::key_permission);
        // 末检要能在回执过期时**重新裁决**一次许可(纯读):旧回执绝不复用。
        let final_permission = permission.clone();
        let coordinated = permission.as_ref().is_some_and(|permission| {
            permission.lease.is_some() && permission.authority == SchedulingAuthority::Coordination
        });
        let registry = self.state_registry.clone();
        let history = self.history.clone();
        let final_history = history.clone();
        let expected_screen = self.last_screen.clone();
        let expected_styled = self
            .last_screen_was_styled
            .then(|| self.last_styled_screen.clone())
            .flatten();
        let pane = self.tab_id.clone();
        let agent = self.expected_agent_id.clone();
        let generation = self.instance.generation();
        let candidate = Arc::new(parking_lot::Mutex::new(None));
        let prepared = candidate.clone();
        let body = bytes.clone();
        let prepare_gate_reason = gate_reason.clone();
        let final_gate_reason = gate_reason.clone();
        #[cfg(test)]
        let in_domain_logs = self.write_gate_logs_in_domain.clone();
        #[cfg(test)]
        let final_in_domain_logs = in_domain_logs.clone();
        let final_registry = registry.clone();
        let final_pane = pane.clone();
        let final_agent = agent.clone();
        let writers = self.writers.clone();
        let domain = self.domain.clone();
        let writer = self.writer.clone();
        let evidence = self.native_input_evidence.clone();
        // 单测专用:末检 writer 身份判定的注入点(默认 None = 生产判定)。
        // 让测试确定性复现「store 锁瞬时争用」而不必真去抢全局锁。
        #[cfg(test)]
        let writer_check_hook = self.writer_check_hook.clone();
        // 「原实例是否已被 OS 证明死亡」的探针(域内也要用同一份判据)。
        let death_probe = self.instance_death_probe();
        // 写入域的有界写:超时 → 本次执行中止(域在途写结束前不放行
        // 下一次写;超时代际推进后还没开始的陈旧写被丢弃)。
        let written = self.domain.write_until_guarded(
            &self.writer,
            &bytes,
            &self.instance.generation(),
            deadline,
            move || {
                let result = (|| -> Result<(), String> {
                    // 两次身份复核**共享**同一个绝对期限(子预算 = 剩余写
                    // deadline 的 2/3,上限 1.2s):各自 remaining/2 会让两次
                    // 各吃一半 → 合计吃光整个写预算。第二次只能用第一次
                    // 之后的残额;receipt / 续跑许可 / 帧复核 / 真正的写入
                    // 至少留三分之一。
                    let identity_deadline = in_domain_identity_deadline(deadline);
                    let verify_native = || {
                        trace_write_step(&prepare_gate_reason, STEP_IDENTITY);
                        if !explicit_user_action
                            && !binding_writers.verify_observation_binding(
                                &binding_tab,
                                &binding_generation,
                                &binding_domain,
                                &binding_agent,
                            )
                        {
                            note_write_gate(&prepare_gate_reason, "observation_binding_denied");
                            return Err(
                                kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED
                                    .into(),
                            );
                        }
                        // 身份复核:**瞬时不可得**与**真实更换**分开。两次复核
                        // 共用上面那个**共享**子预算期限(第二次只能用残额),
                        // 绝不超出写闸自己的 deadline,反复重试也不延长总预算。
                        match verify_instance_identity(
                            &identity,
                            identity_deadline,
                            &expected,
                            &binding_agent,
                        ) {
                            IdentityVerdict::Match => Ok(()),
                            IdentityVerdict::Changed(_) => {
                                note_write_gate(&prepare_gate_reason, "identity_changed");
                                Err(RUNTIME_ERR_INSTANCE_CHANGED.to_owned())
                            }
                            IdentityVerdict::Unavailable(error) => {
                                if instance_death_proven(
                                    &registry,
                                    &pane,
                                    &binding_agent,
                                    &binding_generation,
                                    expected.pid,
                                    death_probe.as_ref(),
                                ) {
                                    note_write_gate(&prepare_gate_reason, "instance_changed");
                                    invalidate_on_instance_change(&registry, &pane, &agent);
                                    return Err(RUNTIME_ERR_INSTANCE_CHANGED.to_owned());
                                }
                                invalidate_unavailable_evidence(&registry, &pane, &agent);
                                note_write_gate(
                                    &prepare_gate_reason,
                                    identity_unavailable_reason(&error),
                                );
                                Err(error)
                            }
                        }
                    };
                    verify_native()?;
                    let (screen, raw, grid, resize) =
                        crate::coordination_tauri::read_owned_phase_screen(&history, &pane)
                            .ok_or_else(|| {
                                note_write_gate(&prepare_gate_reason, "screen_unavailable");
                                RUNTIME_ERR_VERIFY_FAILED.to_owned()
                            })?;
                    trace_write_step(&prepare_gate_reason, STEP_SCREEN_READ);
                    // Driver据以决定本键的控件/焦点原帧不可被等待中新出现的稳定画面替代。
                    if expected_screen.is_empty() {
                        note_write_gate(&prepare_gate_reason, "expected_screen_empty");
                        return Err(RUNTIME_ERR_VERIFY_FAILED.into());
                    }
                    if screen != expected_screen {
                        // 原帧 ≠ 当前帧:TUI 在「Driver 取帧」与「写入当下」之间
                        // 又画了一帧(实测 Kimi 的 `/` 命令菜单)。只记固定短码,
                        // 不带任何正文(独立审查 fix round 3 的零正文诊断)。
                        note_write_gate(&prepare_gate_reason, "screen_changed_since_read");
                        return Err(RUNTIME_ERR_VERIFY_FAILED.into());
                    }
                    let echo = typed.then(|| {
                        kaya_core::pty::pending_input::PendingInputEcho::capture(
                            &agent, &raw, &body,
                        )
                    });
                    let mut frame = RuntimeKeyFrame {
                        echo,
                        grid,
                        resize,
                        fingerprint: raw.observation_fingerprint(resize),
                        styled: expected_styled,
                        receipt: None,
                    };
                    runtime_key_frame_current(&history, &pane, &frame).map_err(|reason| {
                        note_write_gate(&prepare_gate_reason, reason);
                        RUNTIME_ERR_VERIFY_FAILED.to_owned()
                    })?;
                    trace_write_step(&prepare_gate_reason, STEP_FRAME_PREPARE);
                    frame.receipt = if let Some(permission) = permission {
                        Some(permission.check(&registry).map_err(|_| {
                            note_write_gate(&prepare_gate_reason, "permission_gate_denied");
                            RUNTIME_ERR_VERIFY_FAILED.to_owned()
                        })?)
                    } else {
                        None
                    };
                    // actor排队期间OS实例也可能已换；回执在末检防授权撤销，此处保留真实双采样。
                    verify_native()?;
                    *prepared.lock() = Some(frame);
                    Ok(())
                })();
                // M1 回归:域内**不得**落盘诊断(此刻的落盘次数必须还是 0)。
                #[cfg(test)]
                if let Ok(trace) = prepare_gate_reason.lock() {
                    in_domain_logs.store(trace.emitted, Ordering::SeqCst);
                }
                result
            },
            move |attempt| {
                let result = (|| -> Result<(), String> {
                    // writer 身份末检:**确实不同**与**锁瞬时争用(判不出)**
                    // 分开(Task 6R,run 205aeb32e8b9 实证:全矩阵负载下
                    // store 全局 inner 锁被 watcher / 别的 pane 的访问瞬时
                    // 占用,一次性 try_lock 撞锁;同一写尝试内域内身份双复核
                    // 全部通过、窗口内零 session create/close、PTY 输出延续
                    // —— writer 真实未换,只是这一刻判不出)。锁争用按
                    // `writer_store_contended` 走有界重读重试(与
                    // `frame_unavailable` 同型:重试轮在新鲜帧上重跑完整
                    // 写闸,身份 / 协调 / 授权 / 写域一个没放宽);ptr 比较
                    // 确证不同 → `writer_mismatch` 依旧终局,fail-closed
                    // 绝不改判。真实换代由重试轮自己的域内身份复核拦截。
                    #[cfg(test)]
                    let writer_state = match writer_check_hook.as_ref() {
                        Some(hook) => hook(&writers, &final_pane, &domain, &writer),
                        None => writers.current_writer_state(&final_pane, &domain, &writer),
                    };
                    #[cfg(not(test))]
                    let writer_state = writers.current_writer_state(&final_pane, &domain, &writer);
                    match writer_state {
                        kaya_core::pty::CurrentWriterState::Current => {}
                        kaya_core::pty::CurrentWriterState::Contended => {
                            note_write_gate(&final_gate_reason, "writer_store_contended");
                            return Err(RUNTIME_ERR_VERIFY_FAILED.into());
                        }
                        kaya_core::pty::CurrentWriterState::Different => {
                            note_write_gate(&final_gate_reason, "writer_mismatch");
                            return Err(RUNTIME_ERR_VERIFY_FAILED.into());
                        }
                    }
                    let mut update = evidence.try_lock().ok_or_else(|| {
                        note_write_gate(&final_gate_reason, "evidence_locked");
                        RUNTIME_ERR_VERIFY_FAILED.to_owned()
                    })?;
                    let mut candidate = candidate.try_lock().ok_or_else(|| {
                        note_write_gate(&final_gate_reason, "candidate_locked");
                        RUNTIME_ERR_VERIFY_FAILED.to_owned()
                    })?;
                    let candidate = candidate.as_mut().ok_or_else(|| {
                        note_write_gate(&final_gate_reason, "candidate_missing");
                        RUNTIME_ERR_VERIFY_FAILED.to_owned()
                    })?;
                    // 顺序(N1):**许可 / 来源核对 / 续跑许可**全部排在**最终
                    // 帧复核之前**。最终帧复核(当前原帧 / 样式 / resize /
                    // grid / 指纹)必须是**写前最后一项证据** —— 否则它与
                    // OS 写入之间还夹着一次 DB 读取,TUI 在那段时间重画就
                    // 等于按旧帧写入(真机:Kimi 的 `/` 命令菜单)。
                    //
                    // 约束:许可仍在**写域内**裁决(绝不移到域外);旧回执
                    // **绝不复用**(作废就在此刻重新裁决);权限 / 实例 /
                    // 输入代际语义一律不动 —— 只是把「谁先谁后」倒过来。
                    if let Some(receipt) = candidate.receipt.clone() {
                        trace_write_step(&final_gate_reason, STEP_SOURCE_READY);
                        runtime_key_source_ready(
                            &final_registry,
                            &final_pane,
                            &final_agent,
                            &generation,
                            &receipt,
                            coordinated,
                        )
                        .map_err(|reason| {
                            note_write_gate(&final_gate_reason, reason);
                            RUNTIME_ERR_VERIFY_FAILED.to_owned()
                        })?;
                        if !receipt.is_current() {
                            // 协调库在「发许可 → 末检」之间被提交(watcher 的
                            // status_update 等)→ 旧回执作废。**绝不复用**旧回执:
                            // 此刻**重新裁决**一次许可(纯读,同一权威快照),并用
                            // 新回执重跑同一套 registry 侧核对;重新裁决失败、
                            // 或新回执也不再现行 → 仍然零写入。
                            trace_write_step(&final_gate_reason, STEP_RECEIPT_RE_DECIDED);
                            let fresh = match final_permission.as_ref() {
                                Some(permission) => {
                                    permission.check(&final_registry).inspect_err(|_error| {
                                        note_write_gate(&final_gate_reason, "receipt_not_current");
                                    })?
                                }
                                None => {
                                    // 没有许可通道就不可能有回执;防御性零写入。
                                    note_write_gate(&final_gate_reason, "receipt_not_current");
                                    return Err(RUNTIME_ERR_VERIFY_FAILED.into());
                                }
                            };
                            trace_write_step(&final_gate_reason, STEP_SOURCE_READY);
                            runtime_key_source_ready(
                                &final_registry,
                                &final_pane,
                                &final_agent,
                                &generation,
                                &fresh,
                                coordinated,
                            )
                            .map_err(|reason| {
                                note_write_gate(&final_gate_reason, reason);
                                RUNTIME_ERR_VERIFY_FAILED.to_owned()
                            })?;
                            if !fresh.is_current() {
                                note_write_gate(&final_gate_reason, "receipt_not_current");
                                return Err(RUNTIME_ERR_VERIFY_FAILED.into());
                            }
                            note_write_gate_observation(&final_gate_reason, "receipt_re_decided");
                            candidate.receipt = Some(fresh);
                        }
                    }
                    trace_write_step(&final_gate_reason, STEP_CONTINUATION);
                    if continuation_check
                        .as_ref()
                        .is_some_and(|check| !check.is_current())
                    {
                        note_write_gate(&final_gate_reason, "continuation_not_current");
                        return Err(
                            kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED.into(),
                        );
                    }
                    // 写前**最后**一项证据:当前原帧 / 样式 / resize / grid /
                    // 指纹。此后除真正的 OS 写入外,不再有 DB 读取、读屏或
                    // 授权动作。
                    trace_write_step(&final_gate_reason, STEP_FRAME_CHECK);
                    runtime_key_frame_current(&final_history, &final_pane, candidate).map_err(
                        |reason| {
                            note_write_gate(&final_gate_reason, reason);
                            RUNTIME_ERR_VERIFY_FAILED.to_owned()
                        },
                    )?;
                    // 仅在最终attempt许可通过后替换新回显；排队阶段沿用上一键的真实证明。
                    if typed {
                        update.echo = candidate.echo.take();
                    }
                    update.attempt = Some(attempt);
                    Ok(())
                })();
                // M1 回归:域内**不得**落盘诊断(此刻的落盘次数必须还是 0)。
                #[cfg(test)]
                if let Ok(trace) = final_gate_reason.lock() {
                    final_in_domain_logs.store(trace.emitted, Ordering::SeqCst);
                }
                result
            },
            self.config_input_started.clone(),
        );
        // 只有零字节的写闸拒绝才允许瞬态重读重试;Timeout / Stale /
        // 实际 IO 失败一律 false(即便上一轮短码看起来是瞬态的)。
        self.last_write_retry_safe = zero_byte_gate_rejection(&written);
        self.config_write_started |= self.config_input_started.load(Ordering::SeqCst)
            || matches!(written, Err(WriteError::Timeout));
        if written.is_err() {
            self.config_writes_completed = false;
        }
        // 域内记下的短码在这里**补记**落盘(写域已释放):诊断不在写域的
        // in-flight 点里做 I/O,短码一个不丢、顺序不乱。
        flush_write_gate_logs(&gate_reason);
        // 诊断短码留在会话里(单测可断言「是哪一项原帧比较失败」);
        // 只存固定短码,零正文。
        self.last_write_gate_reason = gate_reason.lock().ok().and_then(|current| current.last);
        match written {
            Ok(()) => Ok(()),
            Err(WriteError::Timeout) => {
                record_write_gate(&gate_reason, "write_timeout");
                self.poisoned = true;
                Err("写入超时".into())
            }
            Err(
                WriteError::Stale
                | WriteError::PasteTargetChanged
                | WriteError::TerminalReportRejected
                | WriteError::ResumeDirectoryUnverified,
            ) => {
                record_write_gate(&gate_reason, "write_stale");
                self.poisoned = true;
                Err("写入已作废".into())
            }
            Err(WriteError::Failed(msg)) if msg.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) => {
                // 瞬时不可得(身份暂不可得 / 画面暂不可读):可重试,
                // 不是实例已换 —— 短码已在域内记下,这里不再覆盖。
                Err(msg)
            }
            Err(WriteError::Failed(msg))
                if msg == RUNTIME_ERR_INSTANCE_CHANGED || msg == RUNTIME_ERR_VERIFY_FAILED =>
            {
                Err(msg)
            }
            Err(WriteError::Failed(msg)) => {
                record_write_gate(&gate_reason, "write_failed");
                Err(format!("write failed: {msg}"))
            }
        }
    }
}

impl<R: tauri::Runtime> Drop for PtyRuntimeSession<R> {
    fn drop(&mut self) {
        // 包含早期Err/超时/适配器panic：写入事实未知时只结算ambiguous并保留Claim。
        let _ = self.settle_coordination(false);
    }
}

impl<R: tauri::Runtime> RuntimeSession for PtyRuntimeSession<R> {
    fn agent_id(&self) -> &str {
        &self.observed_agent_id
    }

    /// 状态裁决:**在写入域内重采当前画面**得出(spec §6.1 闸 3/闸 4)。
    ///
    /// - waiting 菜单在屏 → `Waiting`;
    /// - watcher 未报过 Idle(注册表不是 `Idle`)→ `Busy`;
    /// - watcher 的稳定证明与当前实例/帧/尺寸代际一致，且命中 idle 判定
    ///   (且未命中 busy 否决项)→ `Idle`;
    /// - 其余(画面不像空闲帧)→ `Busy`。
    ///
    /// 宁可判成 Busy(前端保持待生效、等下一次 idle 边沿),也不误判成
    /// Idle 往忙碌的 agent 里打字(2026-10-30 review I1)。
    fn last_read_transient(&self) -> bool {
        self.last_read_transient.load(Ordering::SeqCst)
    }

    fn state(&self) -> RuntimeSessionState {
        if !self.alive.load(Ordering::SeqCst) {
            return RuntimeSessionState::Exited;
        }
        let deadline = self.operation_until(RUNTIME_SCREEN_READ_TIMEOUT);
        let sample = match self.read_sample_until(deadline) {
            Ok(sample) => sample,
            Err(err) => {
                // pane 真没了 → 实例已换(Exited);瞬时不可用 → 不是空闲。
                return screen_error_verdict(&err);
            }
        };
        if let Err(error) = self.check_instance_until(self.identity_recheck_window()) {
            return if error.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) {
                RuntimeSessionState::Busy
            } else {
                RuntimeSessionState::Exited
            };
        }
        let tail = tail_of(&sample.text, RUNTIME_TAIL_LINES);
        // 状态裁决消费同锁采集的真实观察帧(含真实尺寸与光标);registry_idle
        // 证明仍走 legacy tail 口径(RuntimeIdleProof 身份不变)。
        decide_runtime_state(
            self.observed_agent_id.as_str(),
            &sample.frame,
            &self.watcher,
            self.watcher_reports_idle(&tail, sample.frame.resize_generation),
        )
    }

    fn read_screen(&mut self) -> Result<String, String> {
        let deadline = self.operation_until(RUNTIME_SCREEN_READ_TIMEOUT);
        let sample = self
            .read_sample_until(deadline)
            .map_err(ScreenError::into_message)?;
        self.last_screen = sample.text.clone();
        self.last_frame = Some(sample.frame);
        self.last_screen_was_styled = false;
        Ok(sample.text)
    }

    /// 写一个结构化按键。
    ///
    /// 写前复核:存活 → **实例身份**(进程 id + 启动时间);写入本身**在途
    /// 有界**(超时即中止本次执行,不再发后续按键)。
    ///
    /// picker 自身也会产生 Busy；coordination 逐键检查只承认原帧的持域输入
    /// 证明，并保留完整权限、原生实例、控件画面与输入代际检查。所有可等待的
    /// 检查在实际 worker 内完成，末端以回执和无等待屏障收口后才开始 OS 写入。
    ///
    /// **瞬态重画 / 帧锁争用的有界重读重试**(Task 6J fix round 2 +
    /// 6P fix round 2,controller run a6f71233f78c / 84f3bc85db0a 实证):
    /// TUI 可能在「preflight → 末检」的 DB / 身份窗口里自发重画(claude
    /// 的延迟 tip / warmup 通知,现场 46 字节),全矩阵负载下 watcher
    /// 帧快照也可能持有 grid 锁、把逐键写闸的一次性 try_lock 撞成
    /// `frame_unavailable` —— 两道**零字节拒写**都会被直接升级成字段
    /// verify_failed。修复:只对**瞬态短码**(`fingerprint_changed` /
    /// `screen_changed_since_read` / `styled_frame_changed` /
    /// `frame_unavailable` / `writer_store_contended` /
    /// `source_not_ready`)做有界重试(初始 1
    /// 次 + 2 次重试):每一轮都重读一帧(把写闸比对的 expected 帧刷新到
    /// 当前帧,样式帧证据保
    /// 持样式重读;帧锁争用下重读阻塞取锁、天然等锁释放),并在**新鲜帧**
    /// 上重跑完整写闸 —— 写域 / 身份 / 协调 / 授权 / 帧指纹 / 样式 /
    /// resize / 代际一个没放宽,被拒的尝试依旧零字节;身份、网格更换
    /// (PTY 换代)、预算、授权、**确证的 `writer_mismatch`**、
    /// `source_mismatch`(实例 / 代号 / cwd 持久不匹配)等**非瞬态**短码
    /// 一律不重试(fail-closed)。另外只有**零字节的写闸拒绝**
    /// (`last_write_retry_safe`)才可重试:`WriteError::Timeout`、`Stale`
    /// 与实际 IO 失败即使末轮短码看起来是瞬态的,也绝不重发。
    /// `frame_unavailable` 里「pane 真没了」的分支由重试轮之间的帧重读
    /// 变成确定性错误(重读自带身份 / 存活复核),不会重试成成功;
    /// `writer_store_contended` 重试轮由域内身份复核 + 同一 ptr 比较
    /// 重新裁决,真实换代仍被拦截,确证不同仍落 `writer_mismatch` 终局。
    fn write_key(&mut self, key: RuntimeKey) -> Result<(), String> {
        const MAX_TRANSIENT_REPAINT_RETRIES: usize = 2;
        for attempt in 0..=MAX_TRANSIENT_REPAINT_RETRIES {
            match self.write_key_once(key.clone()) {
                Ok(()) => return Ok(()),
                Err(code) => {
                    if !is_transient_repaint_gate(self.last_write_gate_reason)
                        || !self.last_write_retry_safe
                        || attempt == MAX_TRANSIENT_REPAINT_RETRIES
                    {
                        return Err(code);
                    }
                    // 瞬态重画:重读一帧刷新 expected 帧后重试(原帧证据
                    // 是样式帧时重读样式帧,不丢样式锚)。读失败直接传播
                    // (读路径自带身份复核与有界重试)。
                    if self.last_screen_was_styled {
                        self.read_styled_screen()?;
                    } else {
                        self.read_screen()?;
                    }
                }
            }
        }
        unreachable!("write_key 的 for 循环必有返回")
    }

    /// 单次写尝试(完整写闸;瞬态重画的重试在 [`PtyRuntimeSession::write_key`])。

    /// 读回已验证的运行时状态(状态栏解析)。
    ///
    /// 只认**新鲜**的状态栏观测 —— 屏幕上出现同样的文字不算证据(可能
    /// 是输入回显或历史回放)。解析不到就是解析不到(返回 Err),绝不拿
    /// 任意屏幕文字凑一个「看起来对」的值。
    fn verified_status(&mut self) -> Result<AgentUiStatus, String> {
        self.check_deadline()?;
        // 核验前复核实例身份(同 agent 换实例 → 旧核验作废)。
        let deadline = self.operation_until(RUNTIME_SCREEN_READ_TIMEOUT);
        self.check_instance_until(self.identity_recheck_window())?;
        if !self.alive.load(Ordering::SeqCst) {
            return Err(format!("{RUNTIME_SESSION_ERR_GONE}该 tab 的 PTY 已关闭"));
        }
        let sample = self
            .read_sample_until(deadline)
            .map_err(ScreenError::into_message)?;
        self.last_screen = sample.text;
        self.last_frame = Some(sample.frame.clone());
        self.last_screen_was_styled = false;
        // Task 2:状态栏解析只消费底部状态栏区域(区域确立不了 = 不可读,
        // 绝不拿任意屏幕文字凑证据)。
        self.watcher
            .parse_ui_status(&self.observed_agent_id, &sample.frame)
            .ok_or_else(|| "状态栏不可读".to_string())
    }

    /// 读一份**样式帧**(正文 + 逐格背景 + resize 代际,同一次采样)。
    ///
    /// 生产会话**支持**样式:同一把网格锁内读出,正文与样式必然同帧。
    /// 取不到时返回 `Unavailable`(瞬时,可重试),**绝不**返回跨帧拼装的
    /// 正文 + 样式。
    fn read_styled_screen(&mut self) -> Result<Option<StyledRuntimeScreen>, String> {
        self.check_deadline()?;
        let deadline = self.operation_until(RUNTIME_SCREEN_READ_TIMEOUT);
        let sample = self
            .try_read_styled_until(deadline)
            .map_err(ScreenError::into_message)?;
        self.last_screen = sample.collapsed_text.clone();
        self.last_frame = Some(sample.frame);
        self.last_styled_screen = Some(sample.styled.clone());
        self.last_screen_was_styled = true;
        Ok(Some(sample.styled))
    }

    /// 在 `timeout` 内等**样式帧**变化并读回。
    ///
    /// 与纯文本路径同款(轮询 + 沉降一帧),但「变了没有」拿**样式帧**
    /// 自己比:纯文本在焦点移动时可能一个字都不变。
    ///
    /// `Ok(None)` = 时限内样式帧没有变化(单步超时)。
    fn read_styled_screen_within(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<StyledRuntimeScreen>, String> {
        let deadline = self.operation_until(timeout);
        // 与纯文本读同款:每次读取开始清零,避免旧标记污染下一次真边界。
        self.last_read_transient.store(false, Ordering::SeqCst);
        let mut saw_sample = false;
        loop {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            self.check_instance_until(self.identity_recheck_window())?;
            let sample = match self.try_read_styled_until(deadline) {
                Ok(sample) => {
                    saw_sample = true;
                    sample
                }
                // pane 真没了 → 错误(实例已换)。
                Err(ScreenError::Gone) => return Err(ScreenError::Gone.into_message()),
                // 瞬时不可用 → 这一步没等到(可重试),不当实例已换。
                Err(ScreenError::Unavailable) => {
                    if !saw_sample {
                        self.last_read_transient.store(true, Ordering::SeqCst);
                    }
                    return Ok(None);
                }
            };
            if self.last_styled_screen.as_ref() != Some(&sample.styled) {
                // 沉降一帧:TUI 常分几帧把弹层画出来,返回第一帧变化会把
                // 「半张 picker」交给适配器。
                let remaining = deadline.saturating_duration_since(Instant::now());
                let settle_sleep = remaining.min(RUNTIME_SCREEN_SETTLE);
                if !settle_sleep.is_zero() {
                    std::thread::sleep(settle_sleep);
                }
                let settled = match self.try_read_styled_until(deadline) {
                    Ok(settled) => settled,
                    Err(ScreenError::Gone) => return Err(ScreenError::Gone.into_message()),
                    Err(_) => sample,
                };
                self.last_screen = settled.collapsed_text.clone();
                self.last_frame = Some(settled.frame);
                self.last_styled_screen = Some(settled.styled.clone());
                self.last_screen_was_styled = true;
                return Ok(Some(settled.styled));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(remaining.min(RUNTIME_SCREEN_POLL));
        }
    }

    fn set_native_picker(&mut self, open: bool) {
        self.native_picker_open.store(open, Ordering::SeqCst);
        self.domain.set_native_picker(open);
    }

    fn declare_native_picker(&mut self, evidence: &[&'static str], footer: &[&'static str]) {
        let mut phase = self.native_input_evidence.lock();
        phase.picker = Some((evidence.to_vec(), footer.to_vec()));
        phase.started_at = Some(chrono::Utc::now());
        phase.started = Some(Instant::now());
    }

    fn confirm_native_picker_closed(&mut self, screen: &str) {
        // 原生锚点消失之外，再要求真实输入界面的正向形态；文案漂移时
        // 不能把排队prompt交给一个未知弹层。这里只确认当前帧，不复用旧Idle。
        // 必须使用真实网格渲染的 ScreenFrame（含真实尺寸与光标），绝不合成
        // rows=cols=0 的文本帧充当空闲证据；拿不到匹配的真实帧时 fail-closed。
        let cache_matches = if self.last_screen_was_styled {
            self.last_styled_screen
                .as_ref()
                .is_some_and(|styled| styled.text == screen)
        } else {
            self.last_screen == screen
        };
        let cached = cache_matches.then(|| self.last_frame.clone()).flatten();
        let frame = cached.or_else(|| {
            let deadline = self.operation_until(RUNTIME_SCREEN_READ_TIMEOUT);
            self.read_sample_until(deadline).ok().and_then(|sample| {
                (sample.text == screen || sample.frame.text == screen).then_some(sample.frame)
            })
        });
        let safe = frame.as_ref().is_some_and(|frame| {
            self.watcher.is_idle(&self.observed_agent_id, frame)
                && !self.watcher.is_waiting(&self.observed_agent_id, frame)
        });
        self.domain.set_native_picker(!safe);
    }

    fn execution_deadline(&self) -> Option<Instant> {
        Some(self.request_deadline)
    }

    fn constrain_operations_until(&mut self, deadline: Instant) {
        self.operation_deadline = deadline.min(self.request_deadline);
    }

    fn instance_generation(&self) -> String {
        self.instance.generation()
    }

    /// 别名 → 目录目标(本机模型库是权威目录)。
    ///
    /// 别名 ≠ 模型 id(slug 可能带 provider / 冲突后缀、同一模型 id 可能
    /// 跨 provider 重名)—— picker 的行用「provider 名 (模型 id)」标识,
    /// 所以定位那一行必须带 provider 与 model 两维(2026-10-30 最终评审
    /// IMPORTANT 2)。
    ///
    /// **fail-closed**:读不到库 / 库损坏 / 别名不在库里 → `Err`(固定
    /// `agent_runtime_unsupported`),适配器据此**零写入**地放弃模型字段。
    /// 绝不退回「按 slug / 完整别名模糊匹配」的旧口径 —— 那会把模型切到
    /// **别的 provider** 的同名模型上。
    fn model_target(&mut self, alias: &str) -> Result<Option<ModelTarget>, String> {
        self.check_deadline()?;
        let app = self.app.clone();
        let agent = self.observed_agent_id.clone();
        let alias = alias.to_string();
        let selected_alias = alias.clone();
        let target = self.read_gate.run_until(self.operation_deadline, move || {
            if !live_model_route_ready(&app, &agent, &alias) {
                return Err(RUNTIME_ERR_UNSUPPORTED.to_string());
            }
            crate::agent_runtime::resolve_model_target(&alias).map(Some)
        })?;
        if matches!(&target, Ok(Some(_))) {
            self.selected_model_alias = Some(selected_alias);
        }
        target
    }

    fn thinking_efforts(
        &mut self,
        observed_model: Option<&str>,
    ) -> Result<Option<Vec<String>>, String> {
        self.check_deadline()?;
        let selected_alias = self.selected_model_alias.clone();
        let observed_model = observed_model.map(str::to_string);
        let agent = self.observed_agent_id.clone();
        self.read_gate.run_until(self.operation_deadline, move || {
            let unsupported = || RUNTIME_ERR_UNSUPPORTED.to_string();
            let path = crate::model_library::store_path().map_err(|_| unsupported())?;
            let store = crate::model_library::load_library(&path).map_err(|_| unsupported())?;
            let providers =
                crate::model_library::providers_of(&store).map_err(|_| unsupported())?;
            let bindings = crate::model_library::bindings_detail_of(&store);
            resolve_runtime_thinking_efforts(
                &providers,
                &bindings,
                selected_alias.as_deref(),
                &agent,
                observed_model.as_deref(),
            )
        })?
    }

    /// 在 `timeout` 内等画面更新并读回最新画面。
    ///
    /// 超时内画面没变 → `Ok(None)`(单步超时:适配器据此放弃当前步骤,
    /// 不继续盲按)。实现是**轮询**:网格快照每 40ms 读一次,变了就
    /// 返回。
    ///
    /// 变化后再**沉降一帧**(再读一次):TUI 常常分几帧把弹层画出来,
    /// 返回第一帧变化会把「半张 picker」交给适配器 → 区域发现失败 →
    /// 字段误判失败。沉降一帧只多花 60ms,换来的是「看到的是稳定后的
    /// 画面」。
    fn read_screen_within(&mut self, timeout: Duration) -> Result<Option<String>, String> {
        let deadline = self.operation_until(timeout);
        // 每次都重置:上一次的瞬时标记绝不 sticky 到下一次真边界。
        self.last_read_transient.store(false, Ordering::SeqCst);
        // 本次读取里**是否真的读到过一帧**:只有「一次都没读到」的 None 才是
        // 瞬时耗尽;读到过帧、只是画面没变化(哪怕最后一次读正好撞上期限)
        // 仍是**真·无变化**,不能把边界误报成瞬时。
        let mut saw_screen = false;
        loop {
            // —— 身份复核 ——
            //
            // 换代 / 退出(`agent_runtime_instance_changed`)**照旧上抛**,
            // 绝不被当成「瞬时不可用」放行;只有**瞬时**读不到(前台采样
            // 或渲染超预算)才按 transient 重试 —— 重试在**同一个绝对期限**
            // 内(见 `check_instance_until`),这里只是把「这一步没等到」
            // 收敛成单步超时。
            if let Err(error) = self.check_instance_until(self.identity_recheck_window()) {
                if !error.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) {
                    return Err(error);
                }
                if !self.wait_for_transient_retry(deadline) {
                    // 身份观察等待耗尽 ≠ 画面没变化(只在本次一次帧都没读到
                    // 时才算瞬时;读到过帧后的期限竞争仍是真·没变化)。
                    if !saw_screen {
                        self.last_read_transient.store(true, Ordering::SeqCst);
                    }
                    return Ok(None);
                }
                continue;
            }
            // —— 画面 ——
            //
            // pane 真没了 → 错误(实例已换)。
            //
            // **瞬时**不可用(网格锁竞争 / 渲染超预算)→ **重试**:它不是
            // 「画面没变」,更不是「实例已换」。PTY 刚吐出一帧时 dispatcher
            // 正持着 entry 锁,读屏会瞬时拿不到 —— 实测那会让刚写完的
            // 提交键被误判成「这一步没等到画面」,整个字段零进展地失败。
            let screen = match self.read_screen_until(deadline) {
                Ok(screen) => {
                    saw_screen = true;
                    screen
                }
                Err(ScreenError::Gone) => return Err(ScreenError::Gone.into_message()),
                Err(ScreenError::Unavailable) => {
                    crate::verify_trace::log_driver_gate("screen_transient_unavailable");
                    if !self.wait_for_transient_retry(deadline) {
                        // 读屏瞬时不可用的等待耗尽 ≠ 画面没变化;但**读到过
                        // 帧**之后的期限竞争仍是真·没变化(见 saw_screen)。
                        if !saw_screen {
                            self.last_read_transient.store(true, Ordering::SeqCst);
                        }
                        return Ok(None);
                    }
                    continue;
                }
            };
            if screen != self.last_screen {
                // 沉降一帧:拿到这一帧之后的最新画面。**同一个绝对期限**
                // 贯穿读 / 沉降 —— 沉降只花「剩余」时间,不再另起预算
                // (否则单步总时长会被沉降吃掉一截)。
                let remaining = deadline.saturating_duration_since(Instant::now());
                let settle_sleep = remaining.min(RUNTIME_SCREEN_SETTLE);
                if !settle_sleep.is_zero() {
                    std::thread::sleep(settle_sleep);
                }
                let (settled, settled_frame) = match self.read_sample_until(deadline) {
                    Ok(settled) => (settled.text, Some(settled.frame)),
                    // pane 真没了 → 错误(实例已换);
                    // 瞬时不可用 → 用变化前的那一帧(下一步会再判)。
                    Err(ScreenError::Gone) => {
                        return Err(ScreenError::Gone.into_message());
                    }
                    Err(err) => {
                        let _ = err;
                        (screen, None)
                    }
                };
                self.last_screen = settled.clone();
                self.last_frame = settled_frame;
                self.last_screen_was_styled = false;
                return Ok(Some(settled));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            // 轮询睡眠封顶到「剩余」时间:单步总时长严格受同一个期限约束。
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(remaining.min(RUNTIME_SCREEN_POLL));
        }
    }
}

// ============================================================================
// 按键编码与有界辅助
// ============================================================================

/// 有界取 history entry 的锁(dispatcher 卡住时不能把执行挂死)。
fn try_lock_entry<'a>(
    entry: &'a std::sync::Mutex<kaya_core::pty::history::TerminalHistoryEntry>,
    deadline: Instant,
) -> Option<std::sync::MutexGuard<'a, kaya_core::pty::history::TerminalHistoryEntry>> {
    loop {
        match entry.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                return entry.lock().ok();
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

/// 有界获取网格锁(dispatcher 卡住时不能把执行挂死)。
fn try_lock_grid(
    grid: &Arc<parking_lot::Mutex<kaya_core::pty::screen::ScreenGrid>>,
    deadline: Instant,
) -> Option<parking_lot::MutexGuard<'_, kaya_core::pty::screen::ScreenGrid>> {
    loop {
        if let Some(guard) = grid.try_lock() {
            return Some(guard);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// 该 tab 此刻的前台进程组(unix `tcgetpgrp`;Windows 是会话 shell pid)。
fn foreground_pgid(writers: &kaya_core::pty::TerminalWriterStore, tab_id: &str) -> Option<i32> {
    driving_roster::foreground_pgids(writers, &[tab_id.to_string()])
        .into_iter()
        .next()
        .flatten()
}

/// 文本尾部 N 行(watcher 同口径)。
fn tail_of(text: &str, n: usize) -> String {
    kaya_core::pty::interaction_watch::runtime_screen_tail(text, n)
}

// ============================================================================
// 命令壳
// ============================================================================

/// 某个 pid 的实例身份(进程 id + 启动时间)—— **执行路径与只读读数共用
/// 这一处**,两边算出的代号必然可比(否则前端记下的号与执行时复核的号
/// 不是同一个数,闸就白设了)。
pub(crate) fn instance_identity_for_pid(pid: i32) -> InstanceIdentity {
    InstanceIdentity {
        pid,
        started_at: process_started_at(pid),
    }
}

/// 进程快照与前台组来自同一采样，执行/只读路径共用 PID 选择规则。
fn sample_foreground_process(
    writers: &kaya_core::pty::TerminalWriterStore,
    tab_id: &str,
    catalog: &Catalog,
) -> Result<ForegroundReadings, String> {
    let shell_pid = writers
        .handles(tab_id)
        .and_then(|(_, _, fd)| fd.shell_pid())
        .map(|pid| pid as i32);
    // 进程表**只读一次**;前台进程组在表读取的前后各采一次。
    foreground_readings(
        || foreground_pgid(writers, tab_id),
        driving_roster::ps_snapshot,
        catalog,
        cfg!(windows),
        shell_pid,
    )
}

/// 一次采样的读数:读到了身份,还是**读不到**(附原因)。
enum IdentityReading {
    /// 读到了前台身份与实例进程。
    Known(String, InstanceIdentity),
    /// **读不到**(固定原因短码):瞬时,不是实例已换。
    Unreadable(&'static str),
}

/// 必须整体运行在 RuntimeReadGate 内。启动时间读取也可能阻塞；读完后
/// 再核前台和完整身份，不能将旧 PID 的迟到结果绑定到替换后的实例。
///
/// **返回的是「观察」而不是单个身份**:采样期间读到的**全部**身份都要
/// 保留 —— 只留最后一次会把「中途换过实例」洗掉(旧许可被复用)。
/// 读不到前台身份 / 读不到启动时间 → 这一刻**读不到**(瞬时),不是
/// 「实例已换」。
fn complete_foreground_identity(
    deadline: Instant,
    mut foreground: impl FnMut() -> Result<ForegroundReadings, String>,
    mut identity: impl FnMut(i32) -> InstanceIdentity,
) -> Result<IdentityObservation, String> {
    // 一次观察:**进程表只读一次**(在 `foreground` 里),前台进程组采样
    // **两次**(before/after)—— 两份读数都由这一份表解释。
    render_within_deadline(deadline)
        .map_err(|error| identity_observation_error(ScreenError::into_message(error)))?;
    let readings = foreground().map_err(classify_foreground_error)?;
    render_within_deadline(deadline)
        .map_err(|error| identity_observation_error(ScreenError::into_message(error)))?;
    let mut reading = |sample: ForegroundSample| -> Result<IdentityReading, String> {
        let (Some(agent), Some(pid)) = (sample.agent_id, sample.instance_pid) else {
            // 这一刻认不出前台是谁 —— **读不到**(进程刚好在快照窗口里
            // 出现 / 消失),绝不当成「实例已换」。
            return Ok(IdentityReading::Unreadable(IDENTITY_AGENT_UNMATCHED));
        };
        // 启动时间**按 pid 重新读**(防 PID 复用):两侧各读一次。
        let instance = identity(pid);
        render_within_deadline(deadline)
            .map_err(|error| identity_observation_error(ScreenError::into_message(error)))?;
        if instance.started_at == 0 {
            // 启动时间读不到 —— 同样是**读不到**。
            return Ok(IdentityReading::Unreadable(IDENTITY_START_TIME_UNREADABLE));
        }
        Ok(IdentityReading::Known(agent, instance))
    };
    let before = reading(readings.before)?;
    render_within_deadline(deadline)
        .map_err(|error| identity_observation_error(ScreenError::into_message(error)))?;
    let after = reading(readings.after)?;
    render_within_deadline(deadline)
        .map_err(|error| identity_observation_error(ScreenError::into_message(error)))?;
    let settled = match (&before, &after) {
        (IdentityReading::Known(a1, i1), IdentityReading::Known(a2, i2)) => a1 == a2 && i1 == i2,
        _ => false,
    };
    let mut seen: Vec<(String, InstanceIdentity)> = Vec::new();
    for reading in [&before, &after] {
        if let IdentityReading::Known(agent, instance) = reading {
            let reading = (agent.clone(), *instance);
            if !seen.contains(&reading) {
                seen.push(reading);
            }
        }
    }
    let unavailable = match (&before, &after) {
        (IdentityReading::Known(..), IdentityReading::Known(..)) => None,
        (IdentityReading::Unreadable(reason), _) => Some(*reason),
        (_, IdentityReading::Unreadable(reason)) => Some(*reason),
    };
    Ok(IdentityObservation {
        seen,
        settled,
        unavailable,
    })
}

/// 前台采样错误的分类:**读不到**就是「这一刻不可得」。
///
/// 采样器只有两种失败:前台进程组读不到、采样期间前台在变 —— 两者都是
/// 「这一刻读不到稳定身份」(瞬时)。真正的实例更换由**与目标比对**得出,
/// 不由采样错误推出。
///
/// 采样器的失败用**固定短码**返回(零正文):诊断要能一眼看出「读不到」
/// 卡在哪一步,而不是靠猜。
fn classify_foreground_error(error: String) -> String {
    if error.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE)
        || error.starts_with(RUNTIME_SESSION_ERR_GONE)
    {
        return error;
    }
    let reason = match error.as_str() {
        IDENTITY_PGID_UNREADABLE => IDENTITY_PGID_UNREADABLE,
        IDENTITY_FOREGROUND_CHANGED => IDENTITY_FOREGROUND_CHANGED,
        _ => IDENTITY_UNREADABLE,
    };
    format!("{RUNTIME_SESSION_ERR_UNAVAILABLE}{reason}")
}

/// 执行与只读读数共用完整身份算法；调用方必须把整个函数放进单飞读闸。
pub(crate) fn sample_instance_info(
    writers: &kaya_core::pty::TerminalWriterStore,
    tab_id: &str,
    catalog: &Catalog,
    deadline: Instant,
) -> Result<AgentRuntimeInstanceInfo, String> {
    let observation = complete_foreground_identity(
        deadline,
        || sample_foreground_process(writers, tab_id, catalog),
        instance_identity_for_pid,
    )?;
    // 读不到稳定身份 → 瞬时不可得(调用方据此区分「读不到」与「已换」)。
    let (agent_id, instance) = observation.stable_identity().ok_or_else(|| {
        let reason = observation.unavailable.unwrap_or(IDENTITY_UNSTABLE);
        format!("{RUNTIME_SESSION_ERR_UNAVAILABLE}{reason}")
    })?;
    Ok(AgentRuntimeInstanceInfo {
        tab_id: tab_id.to_string(),
        agent_id,
        generation: instance.generation(),
    })
}

/// 隔离验收写入也必须复用运行时的有界单飞身份采样。
#[cfg(feature = "isolated-test")]
pub(crate) fn sample_instance_info_singleflight(
    writers: kaya_core::pty::TerminalWriterStore,
    tab_id: String,
    catalog: Catalog,
    deadline: Instant,
) -> Result<AgentRuntimeInstanceInfo, String> {
    runtime_read_gate().run_until(deadline, move || {
        sample_instance_info(&writers, &tab_id, &catalog, deadline)
    })?
}

/// 某个 tab 当前的前台实例读数(只读)。
#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentRuntimeInstanceInfo {
    pub tab_id: String,
    /// 当前前台 agent 身份(watcher 观察到的那一个)。
    pub agent_id: String,
    /// **实例代号**(不透明字符串,`<pid>:<started_at>`)。
    ///
    /// 「同一种 agent 的两个实例」在 agent_id 上分辨不出来 —— 前台 Kimi A
    /// 退出、另一个 Kimi B 顶上,agent_id 完全一样,但实例已经换了。
    /// 前端保存时记下这个代号,执行时由 [`agent_runtime_config_apply`]
    /// 复核:代号变了 = 用户编辑的那个实例已被顶替 → 旧意图零写入地作废。
    ///
    /// **刻意是字符串**:数字形态在真实系统上会溢出 u64(macOS 的启动时间
    /// 已移位过)或超出 JS 安全整数范围(经 IPC 往返被四舍五入 → 假
    /// 「实例已换」)。前端只做逐字比对。
    pub generation: String,
}

/// 只读:取某个 tab 当前的前台 agent 身份与**实例代号**。
///
/// 前端在打开弹窗时读一次,保存时把它交给后端;后端在**执行前**复核 ——
/// 前端的 instanceId 只是显示口径(同类型换实例时它未必变),**端到端的
/// 保护必须落在后端这道复核上**。
///
/// 零副作用:只采样,不碰 PTY、不按键。
#[tauri::command]
pub async fn agent_runtime_instance_get(
    pty: tauri::State<'_, crate::pty_tauri::PtyState>,
    tab_id: String,
) -> Result<AgentRuntimeInstanceInfo, String> {
    let deadline = Instant::now() + RUNTIME_EXECUTION_BUDGET;
    let writers = pty.terminal_writers.clone();
    let catalog =
        preload_runtime_catalog_until(deadline, runtime_read_gate(), load_catalog).await?;
    runtime_read_async_until(deadline, runtime_read_gate(), move || {
        sample_instance_info(&writers, &tab_id, &catalog, deadline)
    })
    .await?
}

/// 探测请求的闭集校验(纯函数,零副作用;命令壳与单测共用同一条口径)。
///
/// 窄边界:codex 只读 `thinking` / `permission`(`model` 在状态栏上,不开
/// 探测);claude-code 只读 `model`(Task 6J —— Claude 状态栏没有模型段,
/// 只读 picker 证据是前向基线与 fresh C 的唯一当轮真实来源)、
/// `thinking` / `permission`(Task 6K —— thinking 走 `/effort` slider
/// 只读探测,permission 是已核验状态栏的零按键只读投影);opencode 只读
/// `model`(Task 6L —— 状态栏模型段是完整行锚点形态、优先取用,`/models`
/// 的 `●` 只读探测是状态栏读不到时的兜底证据)。校验失败都是固定码,零
/// 正文。
fn validate_native_field_probe(agent_id: &str, field: &str) -> Result<RuntimeConfigField, String> {
    match (agent_id, field) {
        ("codex", "thinking") => Ok(RuntimeConfigField::Thinking),
        ("codex", "permission") => Ok(RuntimeConfigField::Permission),
        ("claude-code", "model") => Ok(RuntimeConfigField::Model),
        ("claude-code", "thinking") => Ok(RuntimeConfigField::Thinking),
        ("claude-code", "permission") => Ok(RuntimeConfigField::Permission),
        ("opencode", "model") => Ok(RuntimeConfigField::Model),
        // 已知 agent 的闭集外字段 = 调用方闭集违规(固定码,零正文)。
        ("codex", _) | ("claude-code", _) | ("opencode", _) => {
            Err(RUNTIME_ERR_INVALID_VALUE.to_string())
        }
        _ => Err(RUNTIME_ERR_UNSUPPORTED.to_string()),
    }
}

/// 只读原生探测的**结构化结果**(Task 6I fix round 4)。
///
/// **预期的探测失败**(身份 / 空闲 / 写域 / 读屏 / 核验 / 预算超时)一律
/// 走 `Ok` 通道:`{ value: null, error: <固定码> }` —— 不让异常对象跨
/// IPC / WebDriver 边界丢码(controller run 9d5c9ee2e623 的教训:拒绝值
/// 形态在边界上丢失,outward 只剩 read_only_failed)。两个字段恰一非空;
/// value 是闭集 token(含固定 `"unknown"`),error 是固定错误码;零正文。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NativeFieldProbeOutcome {
    pub value: Option<String>,
    pub error: Option<String>,
}

/// 探测执行结果 → 结构化 DTO(纯函数;命令壳与单测共用同一条口径)。
fn probe_outcome(result: Result<String, String>) -> NativeFieldProbeOutcome {
    match result {
        Ok(value) => NativeFieldProbeOutcome {
            value: Some(value),
            error: None,
        },
        Err(code) => NativeFieldProbeOutcome {
            value: None,
            error: Some(code),
        },
    }
}

/// 只读原生探测(Task 6I / 6J / 6K / 6L 桌面验收):对指定 pane 的会话发一次
/// **只读**交互,读出当前字段的**真实**闭集值(codex 发一次 `/status` 读
/// thinking / permission;claude-code 重开 `/model` picker 读「当前模型」
/// 行的 ✔ 反查目录别名、重开 `/effort` slider 读 `▲` 当前档位,permission
/// 是已核验状态栏的零按键只读投影;opencode 重开 `/models` 对话框读
/// 「当前模型」行的 `●` 反查探测行别名 —— 状态栏模型段读不到时的兜底)。
///
/// 这是这些字段的当轮真实基线 / fresh C 出厂默认的唯一证据来源
/// (它们不上状态栏,生产只读投影读不到会话当前值)。
///
/// 窄边界(**不是自由 IPC**):
/// - 只在 `isolated-test` feature 下可用;feature-off 一律固定码拒绝,
///   生产行为零变化;
/// - agent / 字段双闭集:codex 只读 `thinking` / `permission`;claude-code
///   只读 `model` / `thinking` / `permission`(Task 6J / 6K);opencode 只读
///   `model`(Task 6L);
/// - 返回值是结构化 DTO `{ value, error }`(恰一非空;value 是闭集 token,
///   error 是固定错误码),**预期的探测失败不走 Err 拒绝**(不跨边界丢码);
///   feature-off 与调用方闭集违规仍是 Err 拒绝(拒绝语义不变);
/// - 门槛与字段 apply 同款:写域 + per-pane 单飞 + 前台身份 + 实例代号
///   复核 + 空闲闸 + 逐键写闸(frame / fingerprint / resize / 样式帧)——
///   复用 `PtyRuntimeSession` / `Driver`,不建旁路;
/// - 探测不改任何配置(只发只读交互),因此不创建 config 写入的
///   coordination Effect / Claim;但每个键仍过 legacy 授权闸
///   (`check_legacy_runtime_config_gate`,与 apply 同一道),且只在
///   legacy 权威下可用(coordination 权威下的配置写许可对一次只读查询
///   没有意义;isolated 验收 run 恒为 legacy)。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn agent_runtime_native_field_probe<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    pty: tauri::State<'_, crate::pty_tauri::PtyState>,
    state_registry: tauri::State<'_, AgentStateRegistry>,
    executions: tauri::State<'_, Arc<RuntimeExecutions>>,
    tab_id: String,
    agent_id: String,
    field: String,
    expected_generation: Option<String>,
) -> Result<NativeFieldProbeOutcome, String> {
    // feature-off 与调用方闭集违规仍是 Err 拒绝(拒绝语义不变,生产行为
    // 零变化);**预期**的探测失败走 Ok 通道的结构化 DTO(见
    // [`NativeFieldProbeOutcome`]),不让异常对象跨 IPC / WebDriver 边界。
    if !cfg!(feature = "isolated-test") {
        return Err(RUNTIME_ERR_UNSUPPORTED.to_string());
    }
    let field = validate_native_field_probe(&agent_id, &field)?;
    Ok(probe_outcome(
        probe_native_field(
            app,
            pty,
            state_registry,
            executions,
            tab_id,
            agent_id,
            field,
            expected_generation,
        )
        .await,
    ))
}

/// 只读「runtime idle proof 重签状态」的结构化结果(Task 6N fix round 4)。
///
/// 只暴露**结构元数据**:`present`(注册表此刻是否持有与 dispatch
/// [`runtime_idle_evidence_matches`] 同源前置条件的 Idle 证明)+ 证明的
/// 全局单调签发序号 `sample_seq` + 采样年龄。零帧正文、零画面摘要、零
/// 实例代号 —— 指纹/代号/正文一律不出 Rust 内存。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RuntimeIdleProofStatus {
    pub present: bool,
    pub sample_seq: Option<u64>,
    pub sampled_at_elapsed_ms: Option<u64>,
}

/// 调用方 agent 闭集(与探测命令同一窄边界口径):只服务 codex 验收链。
fn validate_idle_proof_query(agent_id: &str) -> Result<(), String> {
    match agent_id {
        // codex:Task 6N 探测后保存前 settle(既有)。claude-code:Task 6P
        // fix round 5 fresh C 的 model/thinking 只读探测 not_idle 有界重试
        // (controller run 4fd33afac360 实证 preamble 期自发重画竞态)——
        // 固定用途,不扩展到其它 agent。
        "codex" | "claude-code" => Ok(()),
        _ => Err(RUNTIME_ERR_UNSUPPORTED.to_string()),
    }
}

/// 注册表条目 → DTO(纯函数;命令壳与单测共用同一条口径)。`present` 复用
/// dispatch 帧闸的前置条件(注册表状态 Idle + agent 一致 + 证明在场);
/// 帧/代号/resize 逐字匹配只能在拿到当前帧的 dispatch 侧做,这里刻意不碰。
fn idle_proof_status(
    entry: Option<&state_registry::AgentInstanceState>,
    agent_id: &str,
) -> RuntimeIdleProofStatus {
    let proof = entry
        .filter(|entry| entry.state == AgentRunState::Idle && entry.agent_id == agent_id)
        .and_then(|entry| entry.runtime_idle_proof.clone());
    RuntimeIdleProofStatus {
        present: proof.is_some(),
        sample_seq: proof.as_ref().map(|proof| proof.sample_seq()),
        sampled_at_elapsed_ms: proof
            .as_ref()
            .map(|proof| proof.sampled_age().as_millis() as u64),
    }
}

/// 只读查询常驻 watcher 签发的 runtime idle proof 重签状态(Task 6N fix
/// round 4):对指定 pane 回 `{ present, sample_seq, sampled_at_elapsed_ms }`。
///
/// 用途:只读探测(如 codex `/status`)改帧后、保存 dispatch 之前,验收
/// 链需要等**与 dispatch `watcher_reports_idle` 完全同源**的新 Idle 证明
/// —— 注册表证明由 watcher 每轮 poll 静默重签(controller run
/// eddaf8fb8c4c 实证:IdleStore 入列是迁移事件驱动、可陈旧一轮,与帧闸
/// 不同源,探测后首轮查询读到探测前入列 → dispatch not_idle → 队列等
/// 不到 store 边沿卡死)。全局单调 `sample_seq` 晚于探测后锚点 = 证明已
/// 按探测后的当前帧重签。
///
/// 窄边界(**不是自由 IPC**):
/// - 只在 `isolated-test` feature 下可用;feature-off 一律固定码拒绝,
///   生产行为零变化;
/// - agent 闭集 codex + claude-code(6P fix round 5:claude-code 只服务
///   fresh C 的 model/thinking 只读探测 not_idle 有界重试的「等证明
///   重签」);tab_id 之外无其它自由参数;
/// - 返回值只有结构元数据(见 [`RuntimeIdleProofStatus`]),证明的
///   指纹/实例代号/帧正文一律不暴露;只读,不进事件 wire、不落盘。
#[tauri::command]
pub async fn agent_runtime_idle_proof_now(
    state_registry: tauri::State<'_, AgentStateRegistry>,
    tab_id: String,
    agent_id: String,
) -> Result<RuntimeIdleProofStatus, String> {
    if !cfg!(feature = "isolated-test") {
        return Err(RUNTIME_ERR_UNSUPPORTED.to_string());
    }
    validate_idle_proof_query(&agent_id)?;
    let entry = state_registry::entry_snapshot(&state_registry, &tab_id);
    Ok(idle_proof_status(entry.as_ref(), &agent_id))
}

/// 探测执行体(命令壳 [`agent_runtime_native_field_probe`] 的内部实现)。
/// 门槛与字段 apply 同款(写域 / 单飞 / 身份 / 实例代号 / 空闲 / 逐键写闸),
/// 全部固定码失败经调用方映射成结构化 DTO 的 error 臂。
#[allow(clippy::too_many_arguments)]
async fn probe_native_field<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    pty: tauri::State<'_, crate::pty_tauri::PtyState>,
    state_registry: tauri::State<'_, AgentStateRegistry>,
    executions: tauri::State<'_, Arc<RuntimeExecutions>>,
    tab_id: String,
    agent_id: String,
    field: RuntimeConfigField,
    expected_generation: Option<String>,
) -> Result<String, String> {
    let request_deadline = Instant::now() + RUNTIME_EXECUTION_BUDGET;
    let Some((domain, writer, alive, _fg_fd)) = pty.terminal_writers.write_domain(&tab_id) else {
        return Err(RUNTIME_ERR_INSTANCE_CHANGED.to_string());
    };
    if !alive.load(Ordering::SeqCst) {
        return Err(RUNTIME_ERR_INSTANCE_CHANGED.to_string());
    }
    let coordination = app
        .try_state::<kaya_core::llm::state::LLMState>()
        .and_then(|state| state.coordination.clone())
        .ok_or_else(|| RUNTIME_ERR_VERIFY_FAILED.to_owned())?;
    let authority = coordination
        .scheduling_authority()
        .await
        .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_string())?;
    if authority.tombstone || authority.authority != SchedulingAuthority::Legacy {
        return Err(RUNTIME_ERR_VERIFY_FAILED.into());
    }
    let admitted_writer_epoch = authority.writer_epoch;
    let catalog =
        preload_runtime_catalog_until(request_deadline, runtime_read_gate(), load_catalog)
            .await
            .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_string())?;
    // claude / opencode 的 model 探测需要「当前标记行 → 别名」的反查目录
    // (与字段 apply 读同一份模型库;读失败 → verify_failed,不猜)。
    // codex 的探测不需要。
    let model_providers = if agent_id == "claude-code" || agent_id == "opencode" {
        Some(
            runtime_read_async_until(request_deadline, runtime_read_gate(), || {
                let path = crate::model_library::store_path()?;
                let store = crate::model_library::load_library(&path)?;
                crate::model_library::providers_of(&store)
            })
            .await
            .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_string())??,
        )
    } else {
        None
    };
    let coordination_runtime = tokio::runtime::Handle::current();
    let history = pty.terminal_history.clone();
    let writers = pty.terminal_writers.clone();
    let registry = state_registry.inner().clone();
    let execs = executions.inner().clone();
    let app_for_probe = app.clone();
    let exec_tab_id = tab_id.clone();
    let exec_agent_id = agent_id.clone();
    let probe_job = tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
        let (_exec_guard, _pane_guard) =
            acquire_execution_slots(&execs, &exec_tab_id, &domain, request_deadline)?;
        let mut session = PtyRuntimeSession::new(
            app_for_probe,
            exec_tab_id.clone(),
            exec_agent_id.clone(),
            writer,
            domain.clone(),
            alive,
            history,
            writers,
            catalog,
            registry.clone(),
            request_deadline,
        );
        session.explicit_user_action = true;
        if let Err(code) = session.refresh() {
            return Err(handle_refresh_failure(
                &registry,
                &exec_tab_id,
                &exec_agent_id,
                code,
            ));
        }
        // 期望实例代号闸(与 apply 同款):代号不符 → 零写入,旧意图作废。
        if let Err(code) = crate::agent_runtime::check_expected_generation(
            expected_generation.as_deref(),
            &session.instance_generation(),
        ) {
            invalidate_on_instance_change(&registry, &exec_tab_id, &exec_agent_id);
            return Err(code);
        }
        // 空闲闸(与 execute_runtime_patch 同款):非 idle 不按键。
        match session.state() {
            RuntimeSessionState::Idle => {}
            RuntimeSessionState::Busy => return Err(RUNTIME_ERR_NOT_IDLE.to_string()),
            RuntimeSessionState::Waiting => return Err(RUNTIME_ERR_WAITING.to_string()),
            RuntimeSessionState::Exited => return Err(RUNTIME_ERR_INSTANCE_CHANGED.to_string()),
        }
        // 存活闸:画面读不出来 = PTY 已关(瞬时不可用的分类与 apply 同款)。
        session.read_screen().map_err(|error| {
            if error.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) {
                RUNTIME_ERR_VERIFY_FAILED.to_string()
            } else {
                RUNTIME_ERR_INSTANCE_CHANGED.to_string()
            }
        })?;
        // legacy 写键授权闸(与 apply 的 write_key 内 coordination 检查同一道;
        // 只读探测不创建 config 写入的 Effect / Claim,lease 恒 None)。
        session.coordination = Some(RuntimeCoordination {
            target: AgentInstanceKey {
                device_id: coordination.device_id().into(),
                pane_id: exec_tab_id.clone(),
                agent_id: exec_agent_id.clone(),
                generation: session.instance_generation(),
                native_session_id: None,
            },
            engine: coordination,
            lease: None,
            authority: SchedulingAuthority::Legacy,
            writer_epoch: admitted_writer_epoch,
            _owned_phase: None,
            runtime: coordination_runtime,
        });
        let probe_result = match exec_agent_id.as_str() {
            "claude-code" => {
                let rows = crate::agent_runtime::probe_model_rows(
                    model_providers.as_deref().unwrap_or(&[]),
                );
                crate::agent_runtime::claude::probe_session_field(&mut session, field, &rows)
            }
            "opencode" => {
                let rows = crate::agent_runtime::probe_model_rows(
                    model_providers.as_deref().unwrap_or(&[]),
                );
                crate::agent_runtime::opencode::probe_session_field(&mut session, field, &rows)
            }
            _ => crate::agent_runtime::codex::probe_session_field(&mut session, field),
        };
        probe_result.map_err(|error| error.code.to_string())
    });
    tokio::time::timeout_at(tokio::time::Instant::from_std(request_deadline), probe_job)
        .await
        .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_string())?
        .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_string())?
}

/// 运行中 Agent 实例级运行时配置执行(spec §6)。
///
/// 顶层参数 camelCase(`tabId` / `agentId` / `changes`),内层 struct 字段
/// snake_case(`model` / `thinking` / `permission`)。
///
/// 返回逐字段结果:已核验生效的字段进 `applied`,失败的进 `failed`
/// (固定错误码,零内容)。命令级错误(实例已换 / 不空闲 / 等待决策 /
/// 同 pane 在途)以 `Err(固定码)` 抛出 —— 前端按码分类。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn agent_runtime_config_apply<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    pty: tauri::State<'_, crate::pty_tauri::PtyState>,
    state_registry: tauri::State<'_, AgentStateRegistry>,
    sink_registry: tauri::State<'_, Arc<crate::interaction_watch_tauri::AgentStatusSinkRegistry>>,
    executions: tauri::State<'_, Arc<RuntimeExecutions>>,
    tab_id: String,
    agent_id: String,
    changes: RuntimeConfigPatch,
    // 调用方(前端)保存时看到的**实例代号**。
    //
    // 代号是**闸**,不是配置值:执行前复核一次,不一致 → 旧意图作废、
    // **零写入**(`agent_runtime_instance_changed`)。自动入口必须携带代号，
    // 以便在首个等待前固定自动续接票；显式用户入口才兼容 `None`。
    expected_generation: Option<String>,
) -> Result<RuntimeConfigOutcome, String> {
    apply_runtime_config(
        app,
        pty,
        state_registry,
        sink_registry,
        executions,
        tab_id,
        agent_id,
        changes,
        expected_generation,
        false,
    )
    .await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn agent_runtime_config_apply_user<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    pty: tauri::State<'_, crate::pty_tauri::PtyState>,
    state_registry: tauri::State<'_, AgentStateRegistry>,
    sink_registry: tauri::State<'_, Arc<crate::interaction_watch_tauri::AgentStatusSinkRegistry>>,
    executions: tauri::State<'_, Arc<RuntimeExecutions>>,
    tab_id: String,
    agent_id: String,
    changes: RuntimeConfigPatch,
    // 调用方(前端)保存时看到的**实例代号**。
    //
    // 代号是**闸**,不是配置值:执行前复核一次,不一致 → 旧意图作废、
    // **零写入**(`agent_runtime_instance_changed`)。`None` = 老调用方
    // 没带代号 → 不加这道闸(兼容既有 API;生产弹窗必带)。
    expected_generation: Option<String>,
) -> Result<RuntimeConfigOutcome, String> {
    apply_runtime_config(
        app,
        pty,
        state_registry,
        sink_registry,
        executions,
        tab_id,
        agent_id,
        changes,
        expected_generation,
        true,
    )
    .await
}

fn admit_runtime_continuation(
    writers: &kaya_core::pty::TerminalWriterStore,
    tab_id: &str,
    expected_generation: Option<&str>,
    domain: &PaneWriteDomain,
    agent_id: &str,
    explicit_user_action: bool,
) -> Result<Option<kaya_core::pty::writer_store::AutomaticWriteCheck>, String> {
    if explicit_user_action {
        return Ok(None);
    }
    let generation = expected_generation.ok_or_else(|| RUNTIME_ERR_INSTANCE_CHANGED.to_owned())?;
    writers.automatic_continuation_check(tab_id, generation, domain, agent_id)
}

#[allow(clippy::too_many_arguments)]
async fn apply_runtime_config<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    pty: tauri::State<'_, crate::pty_tauri::PtyState>,
    state_registry: tauri::State<'_, AgentStateRegistry>,
    sink_registry: tauri::State<'_, Arc<crate::interaction_watch_tauri::AgentStatusSinkRegistry>>,
    executions: tauri::State<'_, Arc<RuntimeExecutions>>,
    tab_id: String,
    agent_id: String,
    changes: RuntimeConfigPatch,
    // 调用方(前端)保存时看到的**实例代号**。
    //
    // 代号是**闸**,不是配置值:执行前复核一次,不一致 → 旧意图作废、
    // **零写入**(`agent_runtime_instance_changed`)。自动入口必须携带代号；
    // `explicit_user_action` 的显式用户入口才兼容缺省代号。
    expected_generation: Option<String>,
    explicit_user_action: bool,
) -> Result<RuntimeConfigOutcome, String> {
    let request_deadline = Instant::now() + RUNTIME_EXECUTION_BUDGET;
    // Task 2(设计 §6.2):入口固定 verify context 快照 —— 本次执行的
    // runtime_apply_begin / 逐字段结局 / log_apply 全部盖这一个快照,
    // 后续动作的 scope 更新不串改本次归属;provider 未登记时恒 None。
    let entry_scope = crate::verify_trace::entry_context();
    let requested_fields_at_entry: Vec<String> = changes
        .requested()
        .into_iter()
        .map(|(field, _)| format!("{field:?}").to_lowercase())
        .collect();
    log_verify_event(
        request_deadline,
        serde_json::json!({
            "event": "runtime_apply_begin",
            "tab_id": tab_id,
            "agent_id": agent_id,
            "fields": requested_fields_at_entry,
        }),
        &entry_scope,
    )
    .await;
    // 1) 值校验(纯函数,零副作用):非法值 / 未声明控制面的 agent 直接拒。
    let normalized = match normalize_runtime_patch(&agent_id, &changes) {
        Ok(patch) => patch,
        Err(code) => {
            log_apply(
                request_deadline,
                &tab_id,
                &agent_id,
                &[],
                "rejected",
                Some(&code),
                &entry_scope,
            )
            .await;
            return Err(code);
        }
    };
    // 2) 生产核验通道闸:拿不到生效证据的字段不执行(字段级 unsupported)。
    let (executable, mut failures) = split_by_verified_channels(&agent_id, &normalized);
    let requested_fields: Vec<String> = normalized
        .requested()
        .into_iter()
        .map(|(field, _)| format!("{field:?}").to_lowercase())
        .collect();
    if executable.requested().is_empty() {
        // 全部字段都没有核验通道 → 零写入,只回字段级失败。
        let outcome = RuntimeConfigOutcome {
            applied: Vec::new(),
            failed: failures,
            status: AgentUiStatus::default(),
        };
        log_apply_field_outcomes(
            request_deadline,
            &tab_id,
            &agent_id,
            &normalized,
            &outcome,
            &entry_scope,
        )
        .await;
        log_apply(
            request_deadline,
            &tab_id,
            &agent_id,
            &requested_fields,
            "unsupported",
            None,
            &entry_scope,
        )
        .await;
        return Ok(outcome);
    }
    // 自动请求必须在首个异步/写域等待之前固定原实例的不可续期检查票。
    // 显式用户配置是独立入口；自动旧调用缺少精确实例代号时不能晚签票。
    let Some((domain, writer, alive, _fg_fd)) = pty.terminal_writers.write_domain(&tab_id) else {
        log_apply(
            request_deadline,
            &tab_id,
            &agent_id,
            &requested_fields,
            "failed",
            Some("no_tab"),
            &entry_scope,
        )
        .await;
        return Err(RUNTIME_ERR_INSTANCE_CHANGED.to_string());
    };
    if !alive.load(Ordering::SeqCst) {
        log_apply(
            request_deadline,
            &tab_id,
            &agent_id,
            &requested_fields,
            "failed",
            Some("dead_pty"),
            &entry_scope,
        )
        .await;
        return Err(RUNTIME_ERR_INSTANCE_CHANGED.to_string());
    }
    let continuation_check = admit_runtime_continuation(
        &pty.terminal_writers,
        &tab_id,
        expected_generation.as_deref(),
        &domain,
        &agent_id,
        explicit_user_action,
    )?;
    let coordination = app
        .try_state::<kaya_core::llm::state::LLMState>()
        .and_then(|state| state.coordination.clone())
        .ok_or_else(|| RUNTIME_ERR_VERIFY_FAILED.to_owned())?;
    let authority = coordination
        .scheduling_authority()
        .await
        .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_owned())?;
    if authority.tombstone
        || !matches!(
            authority.authority,
            SchedulingAuthority::Legacy | SchedulingAuthority::Coordination
        )
    {
        return Err(RUNTIME_ERR_VERIFY_FAILED.into());
    }
    let admitted_authority = authority.authority;
    let admitted_writer_epoch = authority.writer_epoch;
    let patch_hash = kaya_core::coordination::capabilities::stable_hash(&(&agent_id, &executable));
    let config_fields = executable
        .requested()
        .into_iter()
        .map(|(field, _)| format!("{field:?}").to_lowercase())
        .collect::<Vec<_>>();
    let coordination_runtime = tokio::runtime::Handle::current();
    let history = pty.terminal_history.clone();
    let writers = pty.terminal_writers.clone();
    // 扇出前的前台复核要用(命令层自己再采一次实例身份)。
    let writers_for_emit = writers.clone();
    let registry = state_registry.inner().clone();
    let registry_for_emit = registry.clone();
    let execs = executions.inner().clone();
    let exec_tab_id = tab_id.clone();
    let exec_agent_id = agent_id.clone();
    let exec_patch = executable.clone();
    let catalog =
        preload_runtime_catalog_until(request_deadline, runtime_read_gate(), load_catalog)
            .await
            .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_string())?;
    let catalog_for_emit = catalog.clone();
    let app_for_exec = app.clone();
    // 4) 执行:写入域 + 每 pane 单飞 + 写入前硬门槛(在真实会话里)。
    //    阻塞活(ps 采样 / 读屏 / PTY 写)整体搬进 spawn_blocking。
    let execution_job = tauri::async_runtime::spawn_blocking(
        move || -> Result<(RuntimeConfigOutcome, bool, Option<String>), String> {
            // 单飞 + 写入域(2026-10-30 最终评审 IMPORTANT 3)。
            //
            // 顺序**刻意**如此:单飞先行(不等待,已在途就立刻 busy)→
            // 再**有界**地取写入域。反过来(先等域)会让第二次调用无限期
            // 等在域上 —— 「已经在途」变成「界面卡住」。
            let (_exec_guard, _pane_guard) =
                acquire_execution_slots(&execs, &exec_tab_id, &domain, request_deadline)?;
            let mut session = PtyRuntimeSession::new(
                app_for_exec,
                exec_tab_id.clone(),
                exec_agent_id.clone(),
                writer,
                domain.clone(),
                alive,
                history,
                writers,
                catalog,
                registry.clone(),
                request_deadline,
            );
            session.explicit_user_action = explicit_user_action;
            session.continuation_check = continuation_check;
            // 初始采样(身份 + 实例代号):身份不符即刻作废旧意图,
            // **并清掉旧实例的核验事实**(同一 pane 上旧实例留下的
            // 状态是假事实)。
            if let Err(code) = session.refresh() {
                return Err(handle_refresh_failure(
                    &registry,
                    &exec_tab_id,
                    &exec_agent_id,
                    code,
                ));
            }
            // **期望实例代号闸**(Task 5 fix round 1):调用方保存时记下的
            // 代号与此刻的实例不符 → 用户编辑的那个实例已经被同类型的
            // 另一个顶替 → 旧意图作废。闸只读代号、不按键 → **零写入**。
            if let Err(code) = crate::agent_runtime::check_expected_generation(
                expected_generation.as_deref(),
                &session.instance_generation(),
            ) {
                invalidate_on_instance_change(&registry, &exec_tab_id, &exec_agent_id);
                return Err(code);
            }
            session.prepare_coordination(
                coordination,
                admitted_authority,
                admitted_writer_epoch,
                patch_hash,
                config_fields,
                coordination_runtime,
            )?;
            let mut outcome = match execute_runtime_patch(&mut session, &exec_agent_id, &exec_patch)
            {
                Ok(outcome) => outcome,
                Err(code) => {
                    // 只有「实例已换」才作废旧核验事实(not_idle / waiting /
                    // busy 都是**同一个**实例的暂时状态,事实仍然有效)。
                    if code == RUNTIME_ERR_INSTANCE_CHANGED {
                        invalidate_on_instance_change(&registry, &exec_tab_id, &exec_agent_id);
                    }
                    return Err(code);
                }
            };
            session.operation_deadline = request_deadline;
            session.settle_coordination(outcome.failed.is_empty())?;
            // 5) 已核验字段并入 outcome.status 并写回 registry:Claude 的
            //    模型 / 思考证据在 picker 里(状态栏没有模型段)—— 不并入的
            //    话,那份核验过的事实永远到不了 registry(卡片显示不出模型)。
            let generation = session.instance_generation();
            // 字段结束后的只读发布复核只吃请求剩余预算。未知不等于换实例，
            // 不能因超时误报Exited；缺少当前证据则清已核验字段，不删roster。
            session.operation_deadline = request_deadline;
            if let Err(code) = session.check_instance() {
                if code.starts_with(RUNTIME_SESSION_ERR_UNAVAILABLE) {
                    invalidate_unavailable_evidence(&registry, &exec_tab_id, &exec_agent_id);
                    outcome.failed.append(&mut failures);
                    return Ok((outcome, false, None));
                }
                invalidate_on_instance_change(&registry, &exec_tab_id, &exec_agent_id);
                return Err(code);
            }
            let recorded = match record_verified_outcome(
                &mut outcome,
                &exec_patch,
                &registry,
                &exec_tab_id,
                &exec_agent_id,
                true,
                Some(generation.clone()),
            ) {
                Ok(recorded) => recorded,
                Err(code) => {
                    // 实例被换 → 旧实例的核验事实整体作废(同 agent 换实例:
                    // 那份核验描述的是旧实例)。
                    invalidate_on_instance_change(&registry, &exec_tab_id, &exec_agent_id);
                    return Err(code);
                }
            };
            outcome.failed.append(&mut failures);
            Ok((outcome, recorded, Some(generation)))
        },
    );
    let executed = tokio::time::timeout_at(
        tokio::time::Instant::from_std(request_deadline),
        execution_job,
    )
    .await
    .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_string())?
    .map_err(|_| RUNTIME_ERR_VERIFY_FAILED.to_string())?;
    // 执行级错误(不空闲 / 等待决策 / 实例已换 / 同 pane 在途):固定码
    // 原样抛给前端(前端按码分类:保持待生效 / 作废 / 可见错误),
    // 日志只记码,不记画面。
    let (outcome, recorded, generation) = match executed {
        Ok(triple) => triple,
        Err(code) => {
            log_apply(
                request_deadline,
                &tab_id,
                &agent_id,
                &requested_fields,
                "rejected",
                Some(&code),
                &entry_scope,
            )
            .await;
            return Err(code);
        }
    };
    // 7) 状态扇出:已验证字段经既有 `tui:interaction` / registry 链刷新
    //    前端与快照(不新增第二份 Agent 列表)。
    if recorded {
        // 扇出前**再复核一次前台**:执行期间 agent 可能被换掉 —— 此刻
        // 不是同一个实例,就不发这份状态(前端会等下一次真实证据)。
        let emit_tab = tab_id.clone();
        let sampled = runtime_read_async_until(request_deadline, runtime_read_gate(), move || {
            foreground_instance(&writers_for_emit, &emit_tab, &catalog_for_emit)
        })
        .await
        .ok();
        if sampled.is_none() {
            invalidate_unavailable_evidence(&registry_for_emit, &tab_id, &agent_id);
        }
        let foreground_ok = sampled.as_ref().is_some_and(|instance| {
            instance.is_some_and(|now| Some(now.generation()) == generation)
        });
        // 一致 → 扇出;不一致 → **作废旧核验事实**(不只是压住这一次
        // 扇出:那份事实属于旧实例,留在 registry 里就是假状态)。
        if sampled.is_some()
            && prepare_verified_fanout(
                &registry_for_emit,
                &tab_id,
                &agent_id,
                generation.as_deref(),
                foreground_ok,
            )
        {
            emit_verified_status(
                request_deadline,
                &app,
                &sink_registry,
                &registry_for_emit,
                &tab_id,
                &agent_id,
                generation.as_deref(),
            );
        }
    }
    // 8) 日志:只记元数据(字段名 + 结果 + 固定码),不记取值与画面。
    log_apply_field_outcomes(
        request_deadline,
        &tab_id,
        &agent_id,
        &normalized,
        &outcome,
        &entry_scope,
    )
    .await;
    let result = if outcome.failed.is_empty() {
        "applied"
    } else if outcome.applied.is_empty() {
        "failed"
    } else {
        "partial"
    };
    log_apply(
        request_deadline,
        &tab_id,
        &agent_id,
        &requested_fields,
        result,
        None,
        &entry_scope,
    )
    .await;
    Ok(outcome)
}

/// 单飞 + 有界写入域(2026-10-30 最终评审 IMPORTANT 3)。
///
/// - **单飞先行**(`RuntimeExecutions::acquire`):同一 pane 的另一次执行
///   在途时**立刻**返回 `agent_runtime_busy` —— 不等待、不排队。
/// - **写入域有界**(`PaneWriteDomain::acquire_until`):域被别的写路径
///   占着时,到期返回同一个固定的可重试码 —— 绝不无限等。
///
/// 返回的守卫按 drop 顺序释放:Rust 按元组**声明顺序**析构 —— 单飞先放、
/// 写入域最后放(域持有到本次执行的最后一刻,下一次执行拿不到它就不会
/// 与本次交叉写)。2026-10-30 review M5:此前注释写的是反的。
fn acquire_execution_slots<'a>(
    executions: &'a RuntimeExecutions,
    pane_id: &str,
    domain: &Arc<PaneWriteDomain>,
    deadline: Instant,
) -> Result<(RuntimeExecutionGuard<'a>, PaneWriteGuard), String> {
    if Instant::now() >= deadline {
        return Err(RUNTIME_ERR_BUSY.to_string());
    }
    let exec_guard = executions.acquire(pane_id)?;
    let pane_guard = match domain.acquire_until(deadline) {
        Ok(guard) => guard,
        // 域被别的写路径占着 → 固定的可重试竞争码(前端保持待生效)。
        Err(_) => return Err(RUNTIME_ERR_BUSY.to_string()),
    };
    Ok((exec_guard, pane_guard))
}

/// 「实例变了」的**统一处置**:作废当前 pane 的已验证运行时状态 +
/// 返回固定码。
///
/// refresh / 执行 / 最终记录 / 扇出复核 **四条路径共用**它 ——
/// 任何一处发现「不是同一个实例」,旧实例的核验事实都必须从 registry
/// 里清掉。只压住一次扇出是不够的:那份假事实会继续留在卡片上,直到
/// 下一次同 agent 的状态更新碰巧覆盖它(而 Claude 的模型段在状态栏上
/// 根本不渲染 → 永远等不到)。
fn invalidate_unavailable_evidence(registry: &AgentStateRegistry, tab_id: &str, agent_id: &str) {
    state_registry::clear_verified_runtime_status(registry, tab_id, Some(agent_id));
}

fn invalidate_on_instance_change(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
) -> String {
    state_registry::clear_verified_runtime_status(registry, tab_id, Some(agent_id));
    RUNTIME_ERR_INSTANCE_CHANGED.to_string()
}

/// **早期采样失败**的处置:作废旧实例的核验事实 + 返回原错误码。
///
/// 与其它三条路径共用 [`invalidate_on_instance_change`] —— 早期失败
/// (前台不是预期 agent / 实例已换)同样意味着「registry 里那份核验事实
/// 属于别的实例」,必须清掉。
fn handle_refresh_failure(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    code: String,
) -> String {
    invalidate_on_instance_change(registry, tab_id, agent_id);
    code
}

/// 执行后的回灌核心(命令壳与单测共用同一条路径):
///
/// 1. 已核验生效的字段并入 `outcome.status`(状态栏没这一段时用本次
///    请求并核验通过的目标值 —— Claude 的模型 / 思考证据只在 picker 里);
/// 2. 实例没换、且条目不是 Exited 时写回 registry(来源优先级:
///    屏幕 > 已验证 > 模型库绑定兜底)。
///
/// 返回是否真的写进了 registry。
fn record_verified_outcome(
    outcome: &mut RuntimeConfigOutcome,
    patch: &RuntimeConfigPatch,
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    instance_still_same: bool,
    generation: Option<String>,
) -> Result<bool, String> {
    // **身份先查**:实例在执行期间被换 → 旧意图作废(前端按
    // `instance_changed` 丢弃待生效意图),而且**不改 outcome** ——
    // 目标值是**旧实例**的目标,不是当前事实,合进去就是假状态。
    if !instance_still_same {
        return Err(RUNTIME_ERR_INSTANCE_CHANGED.to_string());
    }
    let verified = merge_verified_values(outcome, patch);
    outcome.status = verified.clone();
    if outcome.applied.is_empty() {
        return Ok(false); // 没有字段核验通过 → 没有事实
    }
    // 代号一并带进 registry:同一个 agent 换实例时,旧实例的核验事实
    // 整体作废(新实例的核验值只属于新实例)。
    Ok(state_registry::record_verified_runtime_status(
        registry, tab_id, agent_id, generation, verified,
    ))
}

/// 已核验生效的字段 → 状态值(状态栏有值就用状态栏的,没有就用本次
/// **请求并核验通过**的目标值)。
///
/// Claude 的模型 / 思考证据只在 picker 里(状态栏根本没有这两段)——
/// 没有这一步,那份核验过的事实到不了 registry,卡片显示不出模型。
fn merge_verified_values(
    outcome: &RuntimeConfigOutcome,
    patch: &RuntimeConfigPatch,
) -> AgentUiStatus {
    let mut status = outcome.status.clone();
    for field in &outcome.applied {
        match field {
            RuntimeConfigField::Model => {
                if status.model.is_none() {
                    status.model = patch.model.clone();
                }
            }
            RuntimeConfigField::Thinking => {
                if status.thinking.is_none() {
                    status.thinking = patch.thinking.clone();
                }
            }
            RuntimeConfigField::Permission => {
                if status.permission.is_none() {
                    status.permission = patch.permission.clone();
                }
            }
        }
    }
    status
}

/// 把已验证的运行时状态扇出到既有 `tui:interaction` / registry 链。
///
/// 前端与快照共用同一份状态(spec §7「不新增第二份 Agent 列表」):
/// - `app.emit("tui:interaction", …)` → 前端侧栏卡片刷新;
/// - `sink_registry.emit(…)` → 常驻状态注册表(桌面快照 / 远程卡片)。
///
/// 扇出前**复核**:条目还在、不是 Exited、身份没变 —— 否则不发陈旧状态。
fn emit_verified_status<R: tauri::Runtime>(
    deadline: Instant,
    app: &tauri::AppHandle<R>,
    sink_registry: &crate::interaction_watch_tauri::AgentStatusSinkRegistry,
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    expected_generation: Option<&str>,
) {
    publish_runtime_status(
        deadline,
        registry,
        tab_id,
        agent_id,
        expected_generation,
        |payload| {
            let _ = app.emit("tui:interaction", payload.clone());
            sink_registry.emit(&payload);
        },
    );
}

fn publish_runtime_status(
    deadline: Instant,
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    expected_generation: Option<&str>,
    publish: impl FnOnce(TuiInteractionPayload),
) {
    if Instant::now() >= deadline
        || !verified_status_publishable(registry, tab_id, agent_id, expected_generation)
    {
        return;
    }
    let merged = crate::interaction_watch_tauri::finalize_ui_status_for_registry(
        agent_id,
        tab_id,
        registry,
        ScrubLevel::Strict,
    );
    if merged.is_empty()
        || Instant::now() >= deadline
        || !verified_status_publishable(registry, tab_id, agent_id, expected_generation)
    {
        return;
    }
    publish(TuiInteractionPayload {
        kind: "status_update",
        status: Some(merged),
        tab_id: tab_id.to_string(),
        agent_id: agent_id.to_string(),
        excerpt: String::new(),
        options: Vec::new(),
    });
}

/// 扇出前的复核:这份已验证状态此刻还该发吗?
///
/// - 条目存在、非 Exited、身份一致;
/// - **代号一致**:已验证状态必须属于**当前这个实例** —— 同一 agent 换
///   实例后,旧实例的核验事实是假事实,不得再发出去。
fn verified_status_publishable(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    expected_generation: Option<&str>,
) -> bool {
    let Some(entry) = state_registry::entry_snapshot(registry, tab_id) else {
        return false;
    };
    if entry.state == AgentRunState::Exited || entry.agent_id != agent_id {
        return false;
    }
    if let Some(generation) = expected_generation {
        // 必须**恰好**是这次实例的代号 —— 「没记录过代号」也不算数
        // (那份状态不知道属于哪个实例,不能当成当前实例的事实)。
        if entry.verified_runtime_generation.as_deref() != Some(generation) {
            return false;
        }
    }
    true
}

/// 扇出前的处置:一致 → 可扇出;不一致 → **作废旧核验事实**。
///
/// 「不一致」= registry 里记录的代号不是这次实例的代号,或现场再采的
/// 前台代号对不上 —— 两种都说明那份状态属于**别的实例**,必须从
/// registry 里清掉(只压住这一次扇出不够:假事实会留在卡片上)。
fn prepare_verified_fanout(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    generation: Option<&str>,
    foreground_ok: bool,
) -> bool {
    let publishable =
        foreground_ok && verified_status_publishable(registry, tab_id, agent_id, generation);
    if !publishable {
        invalidate_on_instance_change(registry, tab_id, agent_id);
    }
    publishable
}

/// app_log:只记 `{tab_id, agent_id, fields, result}`(元数据)。
/// `scope` 是 apply 入口固定的 verify context 快照(异步写不读当前
/// provider,后续动作的 scope 更新不串改本次归属;未登记时 None)。
async fn log_apply(
    deadline: Instant,
    tab_id: &str,
    agent_id: &str,
    fields: &[String],
    result: &str,
    error: Option<&str>,
    scope: &Option<kaya_core::app_log::context::VerifyContext>,
) {
    let mut payload = serde_json::json!({
        "event": "apply",
        "tab_id": tab_id,
        "agent_id": agent_id,
        "fields": fields,
        "result": result,
    });
    if let Some(code) = error {
        payload["error"] = serde_json::Value::String(code.to_string());
    }
    log_verify_event(deadline, payload, scope).await;
}

/// Task 2(设计 §6.2):逐字段结局 —— 每字段一行 `runtime_apply_field`,
/// 记字段名、闭集目标值(thinking/permission 为声明枚举;model 为已校验
/// 别名)与固定结果码(applied / failed + 固定 error 码)。值经
/// `normalize_runtime_patch` 归一,单行长已由别名/枚举校验约束。
async fn log_apply_field_outcomes(
    deadline: Instant,
    tab_id: &str,
    agent_id: &str,
    patch: &RuntimeConfigPatch,
    outcome: &RuntimeConfigOutcome,
    scope: &Option<kaya_core::app_log::context::VerifyContext>,
) {
    for payload in apply_field_event_payloads(tab_id, agent_id, patch, outcome) {
        log_verify_event(deadline, payload, scope).await;
    }
}

fn apply_field_event_payloads(
    tab_id: &str,
    agent_id: &str,
    patch: &RuntimeConfigPatch,
    outcome: &RuntimeConfigOutcome,
) -> Vec<serde_json::Value> {
    patch
        .requested()
        .into_iter()
        .map(|(field, target)| {
            let name = format!("{field:?}").to_lowercase();
            let failure = outcome.failed.iter().find(|f| f.field == field);
            let mut payload = serde_json::json!({
                "event": "runtime_apply_field",
                "tab_id": tab_id,
                "agent_id": agent_id,
                "field": name,
                "target": target,
                "result": if failure.is_some() { "failed" } else { "applied" },
            });
            if let Some(f) = failure {
                payload["error"] = serde_json::Value::String(f.code.clone());
            }
            payload
        })
        .collect()
}

/// app_log 诊断写的统一出口(与 log_apply 同一有界单飞闸):
/// 显式 `with_scope` 固定快照,provider 未登记时行形状与生产一致。
async fn log_verify_event(
    deadline: Instant,
    payload: serde_json::Value,
    scope: &Option<kaya_core::app_log::context::VerifyContext>,
) {
    let scope = scope.clone();
    static LOG_GATE: std::sync::OnceLock<Arc<RuntimeReadGate>> = std::sync::OnceLock::new();
    let gate = LOG_GATE
        .get_or_init(|| Arc::new(RuntimeReadGate::default()))
        .clone();
    wait_runtime_log_until(deadline, gate, move || {
        let dir = kaya_core::app_log::io::app_log_dir();
        let _ = kaya_core::app_log::io::append_line_in_blocking_with_scope(
            &dir,
            "agent_runtime_config",
            "info",
            payload,
            scope.as_ref(),
        );
    })
    .await;
}

/// 日志有独立单飞，避免诊断磁盘卡住后不断累积写任务；不占读取名额。
async fn wait_runtime_log_until(
    deadline: Instant,
    gate: Arc<RuntimeReadGate>,
    write: impl FnOnce() + Send + 'static,
) {
    if Instant::now() >= deadline {
        return;
    }
    // 只捕获诊断 payload；超时丢弃等待，不更改已经结算的字段结果。
    // 与读取复用有界单飞机制，但使用独立 gate；真正写完才释放。
    let _ = runtime_read_async_until(deadline, gate, write).await;
}

#[cfg(test)]
mod tests;
