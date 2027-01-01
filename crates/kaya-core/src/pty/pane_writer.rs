//! per-pane 写入域(2026-10-30,Task 4 fix round 1):所有写向同一个 pane
//! 的路径都在这里串行 —— **用户终端输入**、**chat slash 转发**、
//! **运行时配置**(整段 picker 操作)、**LLM terminal_write**。
//!
//! 三条纪律:
//!
//! 1. **独占租约**:一次只有一条写路径能进入域;运行时配置整段 picker
//!    操作持有一份租约(导航 → 读屏 → 提交之间别的写路径进不来);
//! 2. **单一有序写**:域内的写由租约串行 —— 字节不会交叉,PTY 写卡住
//!    时别的写路径只会排队,不会插到它前面;
//! 3. **在途完成跟踪**:**有界**写超时**不释放域** —— 域在这次写真的
//!    结束之前不放行下一次写;并且超时会推进代际,让**还没开始**的陈旧
//!    写被丢弃(迟到的字节绝不落进下一次操作)。
//!
//! 域是**进程内**的:同一个 pane 的所有写路径必须拿到**同一个**域实例
//! (见 `TerminalWriterStore` 的 `WriterEntry.domain` 与
//! `src-tauri/src/pty_tauri.rs` 的 `PtyEntry.domain`,两者共享同一个
//! `Arc`)。

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::agents::instance::{WindowsInputSample, WindowsPasteTree};
use crate::pty::session::SharedWriter;

mod paste;
pub use paste::PasteChunk;

/// 用户输入复验：区分零写入的干净拒绝与必须隔离的证据不足。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputValidationError {
    RejectedBeforeWrite,
    IncompleteInput,
}

/// 域内一次写的结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    /// **超时**:写可能仍在途(写线程还没回报完成)。
    ///
    /// 调用方**不得**据此认为「什么都没写」—— 域会一直占着,在途写真的
    /// 结束之前不放行下一次写;超时代际推进后,还没开始的陈旧写会被丢弃。
    Timeout,
    /// 写失败(IO 错误)—— 不在途。
    Failed(String),
    /// 陈旧写被丢弃(超时代际推进后仍在途的旧任务)。
    Stale,
    /// 多块粘贴等 writer 期间已观察到子树变化，本票尚未写入。
    PasteTargetChanged,
    /// 固定终端应答的来源复验失败，实际写线程尚未发送任何字节。
    TerminalReportRejected,
    /// AGY 续聊的目录证据在实际持有 writer 后未通过。
    ResumeDirectoryUnverified,
}

struct GuardedWrite {
    epoch: (u64, u64),
    target: String,
    preflight: Box<dyn FnOnce() -> Result<(), String> + Send>,
    final_check: Box<dyn FnOnce(Arc<WriteAttempt>) -> Result<(), String> + Send>,
    started: Arc<AtomicBool>,
    #[cfg(any(test, feature = "isolated-test"))]
    keepalive: Option<Arc<dyn Send + Sync>>,
    #[cfg(feature = "isolated-test")]
    audit_source: crate::g2_safety_audit::AuditWriteSource,
}

/// 仅worker可发布的实际写attempt时刻；入队、拿锁与preflight不产生此事实。
pub struct WriteAttempt {
    admitted_at: parking_lot::Mutex<Option<Instant>>,
}
impl WriteAttempt {
    pub fn admitted_at(&self) -> Option<Instant> {
        self.admitted_at.try_lock().and_then(|at| *at)
    }
}

struct WriteJobCompletion(Arc<Inner>);
impl Drop for WriteJobCompletion {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.generation.fetch_add(1, Ordering::SeqCst);
        }
        self.0.finish_job();
    }
}

struct GuardedAdmission<'a> {
    inner: &'a Inner,
    epoch: u64,
    invalidate: bool,
}
impl Drop for GuardedAdmission<'_> {
    fn drop(&mut self) {
        if self.invalidate || std::thread::panicking() {
            let _ = self.inner.generation.compare_exchange(
                self.epoch,
                self.epoch.wrapping_add(1),
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
    }
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::Timeout => write!(f, "写入超时"),
            WriteError::Failed(msg) => write!(f, "写入失败: {msg}"),
            WriteError::Stale => write!(f, "写入已作废"),
            WriteError::PasteTargetChanged => write!(f, "粘贴目标已变化"),
            WriteError::TerminalReportRejected => write!(f, "终端应答已作废"),
            WriteError::ResumeDirectoryUnverified => write!(f, "续聊目录未确认"),
        }
    }
}

/// 取得域租约的结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireError {
    /// 期限内没拿到 —— **别的写路径在途**。
    ///
    /// 可重试:调用方应把它映射成「稍后再试」类的固定码(运行时配置
    /// 侧用 `agent_runtime_busy`),**绝不**当成失败作废用户意图。
    Contended,
}

impl std::fmt::Display for AcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcquireError::Contended => write!(f, "写入域被别的写路径占着"),
        }
    }
}

/// 域内部状态(独占租约 + 在途计数)。
#[derive(Debug, Default)]
struct DomainState {
    /// 当前持有域的写路径数(0 / 1 —— 独占)。
    holders: usize,
    /// 在途写数量(已发起但尚未回报完成)。
    in_flight: usize,
    user_queue: VecDeque<(u64, usize, u64)>,
    user_bytes: usize,
    next_ticket: u64,
    input_epoch: u64,
    quarantined: bool,
    native_picker: bool,
    input_high_water: Option<u64>,
    registered_nonempty_inputs: u64,
    observation_inputs: u64,
    observation_writes: u64,
    nonempty_writes: u64,
    input_observation_epoch: u64,
    observed_input_target: Option<String>,
    observed_paste_tree: Option<Arc<WindowsPasteTree>>,
    runtime_input_target: Option<String>,
    user_paste: paste::UserPasteState,
    paste_continuation: Option<paste::PasteContinuation>,
}

struct Inner {
    state: Mutex<DomainState>,
    cv: Condvar,
    /// 代际:每次有界写超时 +1;写线程据此丢弃陈旧任务。
    generation: AtomicU64,
}

/// per-pane 写入域。
pub struct PaneWriteDomain {
    inner: Arc<Inner>,
    registration_id: String,
}

pub const USER_QUEUE_MAX_CHUNKS: usize = 64;
pub const USER_QUEUE_MAX_BYTES: usize = 256 * 1024;

// 票据与实际 OS 写共用同一分类，裸粘贴即使只有一个 Ctrl+C 也不是恢复键。
#[derive(Clone, Copy, PartialEq, Eq)]
enum UserInputKind {
    Regular,
    RawPaste,
    ManualCancel,
    TerminalReport,
}

impl UserInputKind {
    fn user(recovery: bool) -> Self {
        if recovery {
            Self::ManualCancel
        } else {
            Self::Regular
        }
    }
}

/// IPC入队凭证；数据由调用方持有，count/bytes把所有未完成调用一起限额。
pub struct UserInputTicket {
    domain: Arc<PaneWriteDomain>,
    id: u64,
    epoch: u64,
    kind: UserInputKind,
    finished: bool,
    /// 本票是否已发起过 OS 写（含失败/部分写）。只置位不清除；
    /// 写线程能确证零字节拒绝的路径在返回时登记，其余在发起前登记。
    write_started: AtomicBool,
    first_nonempty: bool,
    observed_target: Option<String>,
    observed_paste_tree: Option<Arc<WindowsPasteTree>>,
    runtime_target: Option<String>,
    checked_paste_tree: Option<Arc<WindowsPasteTree>>,
    next_paste: Option<paste::PasteContinuation>,
}

/// 外围deadline仅能取消自己的票代际，迟到失败不得重新隔离已恢复的输入。
pub struct UserInputCancellation {
    domain: Arc<PaneWriteDomain>,
    epoch: u64,
}

struct UserInputWrite {
    epoch: u64,
    target: String,
    kind: UserInputKind,
    paste_tree: Option<Arc<WindowsPasteTree>>,
    launch_check: Option<Box<dyn FnOnce() -> bool + Send>>,
    report_check: Option<Box<dyn FnOnce() -> bool + Send>>,
    resume_check: Option<Box<dyn FnOnce() -> bool + Send>>,
}
impl UserInputCancellation {
    pub fn cancel(&self) {
        let mut state = self
            .domain
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.input_epoch == self.epoch {
            state.quarantine();
            self.domain.inner.cv.notify_all();
        }
    }
}

impl DomainState {
    fn has_live_user_tickets(&self) -> bool {
        self.user_queue
            .iter()
            .any(|(_, _, ep)| *ep == self.input_epoch)
    }

    fn quarantine(&mut self) {
        self.input_epoch = self.input_epoch.wrapping_add(1);
        self.paste_continuation = None;
        // 已取消票仍计入内存上限，直到其调用真正退出；防线程池积压时反复
        // overflow清计数后又无限入队。代际使它们不再可写。
        self.quarantined = true;
    }
}

impl UserInputTicket {
    pub fn cancellation(&self) -> UserInputCancellation {
        UserInputCancellation {
            domain: self.domain.clone(),
            epoch: self.epoch,
        }
    }

    /// None=Windows缓存；Some=Unix快采结果。目标只读受付快照，永不晚绑定。
    pub fn input_target(&self, quick: Option<Option<String>>) -> Option<String> {
        let target = quick.unwrap_or_else(|| {
            self.observed_target
                .clone()
                .or_else(|| self.runtime_target.clone())
        })?;
        if self
            .runtime_target
            .as_ref()
            .is_some_and(|runtime| runtime != &target)
        {
            return None;
        }
        Some(target)
    }

    pub fn acquire_until(&mut self, deadline: Instant) -> Result<PaneWriteGuard, AcquireError> {
        let mut state = self
            .domain
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            if self.epoch != state.input_epoch {
                return Err(AcquireError::Contended);
            }
            if Instant::now() >= deadline {
                state.quarantine();
                self.domain.inner.cv.notify_all();
                return Err(AcquireError::Contended);
            }
            if state
                .user_queue
                .iter()
                .find(|(_, _, ep)| *ep == state.input_epoch)
                .is_some_and(|(id, _, _)| *id == self.id)
                && state.holders == 0
                && state.in_flight == 0
            {
                if state.native_picker && self.kind != UserInputKind::ManualCancel {
                    state.quarantine();
                    self.domain.inner.cv.notify_all();
                    return Err(AcquireError::Contended);
                }
                state.holders = 1;
                return Ok(PaneWriteGuard {
                    domain: self.domain.clone(),
                    #[cfg(any(test, feature = "isolated-test"))]
                    released: false,
                });
            }
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(20));
            state = self
                .domain
                .inner
                .cv
                .wait_timeout(state, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// 写线程真正开始前重验ticket代际；overflow可取消已取域但尚未发出的票。
    pub fn write_until(
        &self,
        writer: &SharedWriter,
        bytes: &[u8],
        deadline: Instant,
        target: &str,
    ) -> Result<(), WriteError> {
        if self.kind == UserInputKind::ManualCancel && bytes != b"\x03" {
            return Err(WriteError::Stale);
        }
        if self.checked_paste_tree.is_none() {
            self.write_started.store(true, Ordering::SeqCst);
        }
        let result = self.domain.write_until_epoch(
            writer,
            bytes,
            deadline,
            Some(UserInputWrite {
                epoch: self.epoch,
                target: target.to_string(),
                kind: self.kind,
                paste_tree: self.checked_paste_tree.clone(),
                launch_check: None,
                report_check: None,
                resume_check: None,
            }),
            None,
        );
        if self.checked_paste_tree.is_some() {
            // 只有明确的末检换树证明本次未写。超时、缺证和 IO 失败都不能走干净拒绝，
            // 本票之前发起过写也不能因这一次零字节而抹掉已有事实。
            if !matches!(result, Err(WriteError::PasteTargetChanged)) {
                self.write_started.store(true, Ordering::SeqCst);
            } else if self.write_started.load(Ordering::SeqCst) {
                return Err(WriteError::Stale);
            }
        }
        result
    }

    pub fn first_nonempty(&self) -> bool {
        self.first_nonempty
    }

    /// 同一用户票、同一 writer；前置拒绝没有实际写，不清行。
    pub fn write_initial_launch(
        &self,
        writer: &SharedWriter,
        bytes: &[u8],
        deadline: Instant,
        target: &str,
        check: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<(), WriteError> {
        if !self.first_nonempty || self.kind != UserInputKind::Regular || bytes.is_empty() {
            return Err(WriteError::Failed("agent_launch_not_sent".into()));
        }
        self.domain.write_until_epoch(
            writer,
            bytes,
            deadline,
            Some(UserInputWrite {
                epoch: self.epoch,
                target: target.into(),
                kind: self.kind,
                paste_tree: None,
                launch_check: Some(Box::new(check)),
                report_check: None,
                resume_check: None,
            }),
            None,
        )
    }

    /// 固定协议应答在真正拿到 writer 后复验查询来源，正常拒绝作零写入结算。
    pub fn write_checked_terminal_report(
        &self,
        writer: &SharedWriter,
        bytes: &[u8],
        deadline: Instant,
        target: &str,
        check: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<(), WriteError> {
        if self.kind != UserInputKind::TerminalReport || bytes.is_empty() {
            return Err(WriteError::TerminalReportRejected);
        }
        let result = self.domain.write_until_epoch(
            writer,
            bytes,
            deadline,
            Some(UserInputWrite {
                epoch: self.epoch,
                target: target.into(),
                kind: self.kind,
                paste_tree: None,
                launch_check: None,
                report_check: Some(Box::new(check)),
                resume_check: None,
            }),
            None,
        );
        if !matches!(result, Err(WriteError::TerminalReportRejected)) {
            self.write_started.store(true, Ordering::SeqCst);
        }
        result
    }

    /// AGY 续聊的清行键和命令在同一用户票内分别校验。校验在实际 writer
    /// 锁内运行，避免等锁期间工作目录变化使先前的校验失效。
    pub fn write_checked_resume(
        &self,
        writer: &SharedWriter,
        bytes: &[u8],
        deadline: Instant,
        target: &str,
        check: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<(), WriteError> {
        if self.kind != UserInputKind::Regular {
            return Err(WriteError::Stale);
        }
        let result = self.domain.write_until_epoch(
            writer,
            bytes,
            deadline,
            Some(UserInputWrite {
                epoch: self.epoch,
                target: target.into(),
                kind: self.kind,
                paste_tree: None,
                launch_check: None,
                report_check: None,
                resume_check: Some(Box::new(check)),
            }),
            None,
        );
        if !matches!(result, Err(WriteError::ResumeDirectoryUnverified)) {
            self.write_started.store(true, Ordering::SeqCst);
        }
        result
    }

    /// **仅限写前**(本票尚未发起任何 OS 写)的零字节换实例拒绝:本次零
    /// 写入,所以不隔离域,后续输入仍可重试。
    ///
    /// 名字里的 `without_quarantine` 是**受状态断言约束**的契约,不是建议:
    /// 域内的隔离围栏只能由独立人工 Ctrl+C 或真实 PTY 换代解除,一旦本票
    /// 已经发起过写(哪怕写失败),就不存在「零写入」前提。因此这里按
    /// [`Self::write_until`] 登记的 `write_started` 复核 —— 写后调用退回
    /// [`Self::finish`] 的隔离语义,写后误用不可能绕过围栏。
    pub fn finish_rejected_without_quarantine(&mut self) {
        let wrote = self.write_started.load(Ordering::SeqCst);
        // 状态断言:零写入前提成立才跳过隔离;不成立按失败收口。
        self.finish_inner(false, wrote);
    }

    /// 必须在实际写完成后调用。失败取消余下整批；已成功写的调用仍如实成功。
    pub fn finish(&mut self, delivered: bool) {
        self.finish_inner(delivered, true);
    }

    fn finish_inner(&mut self, delivered: bool, quarantine_on_failure: bool) {
        let mut state = self
            .domain
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(index) = state
            .user_queue
            .iter()
            .position(|(id, _, _)| *id == self.id)
        {
            let (_, bytes, _) = state.user_queue.remove(index).unwrap();
            state.user_bytes -= bytes;
        }
        if self.epoch == state.input_epoch {
            if delivered {
                // 只有前一票真正写完并 flush 后，下一票才能接续同一批粘贴。
                state.paste_continuation = self.next_paste.take();
                if self.kind == UserInputKind::ManualCancel {
                    state.quarantined = false;
                    state.native_picker = false;
                }
            } else if quarantine_on_failure {
                state.quarantine();
            }
        }
        self.finished = true;
        self.domain.inner.cv.notify_all();
    }
}

impl Drop for UserInputTicket {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(false);
        }
    }
}

impl PaneWriteDomain {
    /// 新PTY返回前等待首个有效观察；不受付输入、不变更隔离/序号。
    pub fn wait_input_identity(&self, deadline: Instant) -> bool {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.quarantined {
                return false;
            }
            if state.observed_input_target.is_some() {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            state = self
                .inner
                .cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub fn begin_input_observation(&self) -> u64 {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.input_observation_epoch = state.input_observation_epoch.wrapping_add(1);
        state.input_observation_epoch
    }

    pub fn publish_input_observation(&self, epoch: u64, target: Option<String>) {
        self.publish_observation(epoch, target, None);
    }

    pub fn publish_windows_input_observation(
        &self,
        epoch: u64,
        sample: Option<WindowsInputSample>,
    ) {
        let (target, tree) = match sample {
            Some(sample) => (Some(sample.target.generation()), sample.paste_tree),
            None => (None, None),
        };
        self.publish_observation(epoch, target, tree);
    }

    fn publish_observation(
        &self,
        epoch: u64,
        target: Option<String>,
        tree: Option<WindowsPasteTree>,
    ) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if epoch == state.input_observation_epoch {
            // 仅连续相同的观察共享同一 Arc。变化、缺证后即使回切，旧票也不能接续。
            if state.observed_input_target != target
                || state.observed_paste_tree.as_deref() != tree.as_ref()
            {
                state.observed_paste_tree = tree.map(Arc::new);
            }
            state.observed_input_target = target;
            self.inner.cv.notify_all();
        }
    }

    /// 只在runtime持租约且成功refresh后调用；迟到watcher无权覆盖该来源。
    pub fn pin_runtime_input_target(&self, target: String) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.holders != 0 {
            state.input_observation_epoch = state.input_observation_epoch.wrapping_add(1);
            state.observed_input_target = Some(target.clone());
            state.observed_paste_tree = None;
            state.runtime_input_target = Some(target);
        }
    }

    pub fn enqueue_user_sequenced(
        self: &Arc<Self>,
        bytes: usize,
        recovery: bool,
        sequence: u64,
    ) -> Result<UserInputTicket, AcquireError> {
        self.enqueue_user_inner(bytes, UserInputKind::user(recovery), Some(sequence))
    }

    pub fn enqueue_raw_paste(
        self: &Arc<Self>,
        bytes: usize,
        sequence: u64,
    ) -> Result<UserInputTicket, AcquireError> {
        self.enqueue_user_inner(bytes, UserInputKind::RawPaste, Some(sequence))
    }

    /// Reports still consume the same sequence, queue position and write guard.
    pub fn enqueue_terminal_report(
        self: &Arc<Self>,
        bytes: usize,
        sequence: u64,
    ) -> Result<UserInputTicket, AcquireError> {
        self.enqueue_user_inner(bytes, UserInputKind::TerminalReport, Some(sequence))
    }

    pub fn launch_observation_uncontested(&self) -> bool {
        self.inner.state.lock().ok().is_some_and(|state| {
            state.observation_inputs == 1 && state.observation_writes == 1 && !state.quarantined
        })
    }

    pub fn input_high_water(&self) -> Option<u64> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .input_high_water
    }

    /// 同域切换前端 GUI `session_id` 时的有条件高水位重置：
    /// 仅在域未隔离、无在途写且输入队列为空时清空 `input_high_water`，
    /// 使新 GUI `session_id` 从 `seq=0` 起步时不因旧高水位误自隔离；
    /// 其余任意状态严格 no-op，不削弱隔离围栏与序号单调性。
    pub fn reset_input_sequence_for_session_rotation(&self) -> bool {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.quarantined || state.in_flight != 0 || !state.user_queue.is_empty() {
            return false;
        }
        state.input_high_water = None;
        true
    }

    /// 只读隔离态查询(2026-11-16,#187 review I1):`write_to_shell` 的回包
    /// 必须报告域**此刻**是否隔离 —— 「干净拒绝」只说明本次没新增隔离,
    /// 域此前已被隔离时仍然需要独立手动 Ctrl+C 才能恢复。
    ///
    /// 纯读,不改围栏、不唤醒等待者;隔离的解除仍只由同票代际的真实手动
    /// Ctrl+C 写成功或真实 PTY 换代完成。
    pub fn is_quarantined(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quarantined
    }

    pub fn quarantine_user_input(&self) {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quarantine();
        self.inner.cv.notify_all();
    }

    pub fn enqueue_user(
        self: &Arc<Self>,
        bytes: usize,
        recovery: bool,
    ) -> Result<UserInputTicket, AcquireError> {
        self.enqueue_user_inner(bytes, UserInputKind::user(recovery), None)
    }

    fn enqueue_user_inner(
        self: &Arc<Self>,
        bytes: usize,
        kind: UserInputKind,
        sequence: Option<u64>,
    ) -> Result<UserInputTicket, AcquireError> {
        let recovery = kind == UserInputKind::ManualCancel;
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sequence) = sequence {
            let previous = state.input_high_water;
            let fresh = previous.is_none_or(|value| sequence > value);
            let contiguous =
                previous.map_or(Some(0), |value| value.checked_add(1)) == Some(sequence);
            state.input_high_water = Some(previous.map_or(sequence, |value| value.max(sequence)));
            if !fresh || (!recovery && !contiguous) {
                state.quarantine();
                self.inner.cv.notify_all();
                return Err(AcquireError::Contended);
            }
        }
        if state.quarantined && !recovery {
            return Err(AcquireError::Contended);
        }
        // 恢复本身只能是独立Ctrl+C的一字节；来源由IPC手动按键标志裁决。
        if recovery && bytes != 1 {
            return Err(AcquireError::Contended);
        }
        if state.user_queue.len() >= USER_QUEUE_MAX_CHUNKS
            || bytes > USER_QUEUE_MAX_BYTES.saturating_sub(state.user_bytes)
        {
            state.quarantine();
            self.inner.cv.notify_all();
            return Err(AcquireError::Contended);
        }
        let id = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        // 两条非空计数器各自守一条不同边界，不能合并或放宽任一条：
        // - `registered_nonempty_inputs`: 计入**所有**非空入队（含 `terminal_report`），
        //   供 `first_nonempty` 判定「新终端自动启动指令之前是否已有任意流量」——
        //   启动前若连终端协议应答都已发过，说明 PTY 状态不再干净，必须保守拒绝
        //   自动发送（用户仍可手动启动）。
        // - `observation_inputs`: 排除 `terminal_report`，仅统计启动后可能竞争前台归因的
        //   真实人工输入（与写阶段的 `observation_writes` 配套）—— 发送后的 xterm 自动
        //   协议应答仍走同一 FIFO、序号与隔离围栏，只在发送后从启动归因计数排除。
        let first_nonempty = bytes != 0 && state.registered_nonempty_inputs == 0;
        if bytes != 0 {
            state.registered_nonempty_inputs = state.registered_nonempty_inputs.saturating_add(1);
        }
        if bytes != 0 && kind != UserInputKind::TerminalReport {
            state.observation_inputs = state.observation_inputs.saturating_add(1);
        }
        let epoch = state.input_epoch;
        state.user_queue.push_back((id, bytes, epoch));
        state.user_bytes += bytes;
        Ok(UserInputTicket {
            domain: self.clone(),
            id,
            epoch,
            kind,
            finished: false,
            write_started: AtomicBool::new(false),
            first_nonempty,
            observed_target: state.observed_input_target.clone(),
            observed_paste_tree: state.observed_paste_tree.clone(),
            runtime_target: state.runtime_input_target.clone(),
            checked_paste_tree: None,
            next_paste: None,
        })
    }

    /// 原生适配器只有已证明picker关闭才清除此闸；失败释放域不会放行旧输入。
    pub fn set_native_picker(&self, open: bool) {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .native_picker = open;
    }

    /// 正式派发在独占租约内绑定代际；隔离/picker或代际变化均使未提交输入证明失效。
    pub fn dispatch_input_epoch(&self) -> Option<(u64, u64)> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (state.holders == 1 && state.in_flight == 0 && !state.quarantined && !state.native_picker)
            .then(|| {
                (
                    self.inner.generation.load(Ordering::SeqCst),
                    state.input_epoch,
                )
            })
    }

    /// 实际写前末检：争用时立即拒绝，不能在最后原帧检查后等待域状态锁。
    pub fn try_dispatch_input_epoch(&self) -> Option<(u64, u64)> {
        let state = self.inner.state.try_lock().ok()?;
        (state.holders == 1 && state.in_flight == 0 && !state.quarantined && !state.native_picker)
            .then(|| {
                (
                    self.inner.generation.load(Ordering::SeqCst),
                    state.input_epoch,
                )
            })
    }

    /// 隔离验收窗口：连同受付序号验证整段期间没有竞争输入。
    #[cfg(any(test, feature = "isolated-test"))]
    pub fn isolated_window_stamp(&self) -> Option<(u64, u64, u64)> {
        let state = self.inner.state.try_lock().ok()?;
        (state.holders == 1
            && state.in_flight == 0
            && !state.quarantined
            && !state.native_picker
            && state.user_queue.is_empty())
        .then(|| {
            (
                self.inner.generation.load(Ordering::SeqCst),
                state.input_epoch,
                state.next_ticket,
            )
        })
    }

    /// 验收窗口失效时仅在实际 OS 写已结束后可主动摘除持域对象。
    #[cfg(any(test, feature = "isolated-test"))]
    pub fn isolated_window_can_release(&self) -> bool {
        self.inner
            .state
            .try_lock()
            .is_ok_and(|state| state.in_flight == 0)
    }

    /// 本次原生配置操作的持域代际。picker 与本域自身的在途 OS 写属于同一操作；
    /// 超时/隔离、租约结束仍立即失效，不能用于普通派发的空闲证明。
    pub fn runtime_config_input_epoch(&self) -> Option<(u64, u64)> {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        (state.holders == 1 && !state.quarantined).then(|| {
            (
                self.inner.generation.load(Ordering::SeqCst),
                state.input_epoch,
            )
        })
    }

    /// 原 PTY 注册的随机身份，clone 稳定，真实换代重新生成。
    pub fn registration_id(&self) -> &str {
        &self.registration_id
    }

    /// 新建一个域(不含 writer —— 写时传入,域只管串行与在途跟踪)。
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            registration_id: uuid::Uuid::new_v4().to_string(),
            inner: Arc::new(Inner {
                state: Mutex::new(DomainState::default()),
                cv: Condvar::new(),
                generation: AtomicU64::new(0),
            }),
        })
    }

    /// 取得独占租约:阻塞直到**没有持有者**且**没有在途写**。
    ///
    /// 在途写未结束前不放行 —— 迟到的写绝不落进下一次操作。
    ///
    /// ⚠️ **无期限**:调用方若可能长时间等,必须改用
    /// [`PaneWriteDomain::acquire_until`](带截止时间的那一个)——
    /// 无限等待会把「别的写路径在途」变成「界面卡住」(2026-10-30 最终
    /// 评审 IMPORTANT 3)。
    pub fn acquire(self: &Arc<Self>) -> Result<PaneWriteGuard, AcquireError> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.quarantined || (state.native_picker && state.holders == 0) {
                return Err(AcquireError::Contended);
            }
            if state.holders == 0 && state.in_flight == 0 && !state.has_live_user_tickets() {
                break;
            }
            state = self.inner.cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.holders = 1;
        Ok(PaneWriteGuard {
            domain: self.clone(),
            #[cfg(any(test, feature = "isolated-test"))]
            released: false,
        })
    }

    /// 隔离验收持域前一次性确认没有已登记输入，不等待也不插队。
    #[cfg(any(test, feature = "isolated-test"))]
    pub fn try_acquire_empty_queue(self: &Arc<Self>) -> Result<PaneWriteGuard, AcquireError> {
        let mut state = self
            .inner
            .state
            .try_lock()
            .map_err(|_| AcquireError::Contended)?;
        if state.quarantined
            || state.native_picker
            || state.holders != 0
            || state.in_flight != 0
            || !state.user_queue.is_empty()
        {
            return Err(AcquireError::Contended);
        }
        state.holders = 1;
        Ok(PaneWriteGuard {
            domain: self.clone(),
            #[cfg(any(test, feature = "isolated-test"))]
            released: false,
        })
    }

    /// 取得独占租约:**有期限** —— 截止时间前拿不到就返回
    /// [`AcquireError::Contended`],**不无限等**。
    ///
    /// 运行时配置用它:域被别的写路径(用户终端输入 / chat 转发 / LLM
    /// terminal_write)占着时,到期就报「稍后重试」的固定码,而不是把
    /// 整个执行挂死。
    pub fn acquire_until(
        self: &Arc<Self>,
        deadline: Instant,
    ) -> Result<PaneWriteGuard, AcquireError> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.quarantined || (state.native_picker && state.holders == 0) {
                return Err(AcquireError::Contended);
            }
            if state.holders == 0 && state.in_flight == 0 && !state.has_live_user_tickets() {
                state.holders = 1;
                return Ok(PaneWriteGuard {
                    domain: self.clone(),
                    #[cfg(any(test, feature = "isolated-test"))]
                    released: false,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(AcquireError::Contended);
            }
            // 分片等待:每次醒来都重新核对截止时间(不靠一次长睡眠把
            // 截止时间吃掉)。
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(20));
            let (guard, _timeout) = self
                .inner
                .cv
                .wait_timeout(state, wait)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
        }
    }

    /// 仅原生进程退出收尾使用：不写字节、不清输入隔离/picker，只证明无持有者及OS在途写。
    /// 调用方必须在持租约期间再次核验原实例已退出，不能用于普通输入或配置重试。
    pub(crate) fn acquire_for_exit_cleanup_until(
        self: &Arc<Self>,
        deadline: Instant,
    ) -> Result<PaneWriteGuard, AcquireError> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        loop {
            if state.holders == 0 && state.in_flight == 0 {
                state.holders = 1;
                return Ok(PaneWriteGuard {
                    domain: self.clone(),
                    #[cfg(any(test, feature = "isolated-test"))]
                    released: false,
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(AcquireError::Contended);
            }
            let (next, _) = self
                .inner
                .cv
                .wait_timeout(state, remaining.min(Duration::from_millis(5)))
                .unwrap_or_else(|error| error.into_inner());
            state = next;
        }
    }

    /// 域内**直接**写(调用方持有租约):阻塞到写完。
    ///
    /// 普通写路径用(用户终端输入 / chat 转发 / LLM terminal_write)——
    /// 写卡住就一直卡住(与既有行为一致),但**域被持有**,别的写路径
    /// 进不来 ✓。
    pub fn write_blocking(&self, writer: &SharedWriter, bytes: &[u8]) -> Result<(), WriteError> {
        self.inner.begin_job();
        let result = {
            let mut guard = writer.lock();
            if !bytes.is_empty() {
                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                state.nonempty_writes = state.nonempty_writes.saturating_add(1);
                state.observation_writes = state.observation_writes.saturating_add(1);
            }
            guard
                .write_all(bytes)
                .and_then(|()| guard.flush())
                .map_err(|e| WriteError::Failed(e.to_string()))
        };
        self.inner.finish_job();
        result
    }

    /// 域内**有界**写(调用方持有租约):超时返回 [`WriteError::Timeout`]。
    ///
    /// - 写在线程里做,主线程按 `timeout` 收口 —— PTY 写卡住时整个执行
    ///   不会挂死;
    /// - 超时**不释放域**:在途写结束前,下一次写路径进不来;
    /// - 超时推进代际:还没开始的陈旧写被丢弃(字节绝不落地)。
    pub fn write_bounded(
        &self,
        writer: &SharedWriter,
        bytes: &[u8],
        timeout: Duration,
    ) -> Result<(), WriteError> {
        self.write_until(writer, bytes, Instant::now() + timeout)
    }

    /// 共用请求绝对期限，线程启动、拿写锁和回包等待都消耗同一预算。
    pub fn write_until(
        &self,
        writer: &SharedWriter,
        bytes: &[u8],
        deadline: Instant,
    ) -> Result<(), WriteError> {
        self.write_until_epoch(writer, bytes, deadline, None, None)
    }

    /// runtime原域中的逐键写：所有可等待的许可检查在worker拿writer锁后进行，
    /// 最终快检查期间持域状态短锁，返回后只登记实际attempt并进入OS写入。
    #[allow(clippy::too_many_arguments)]
    pub fn write_until_guarded(
        &self,
        writer: &SharedWriter,
        bytes: &[u8],
        target: &str,
        deadline: Instant,
        preflight: impl FnOnce() -> Result<(), String> + Send + 'static,
        final_check: impl FnOnce(Arc<WriteAttempt>) -> Result<(), String> + Send + 'static,
        started: Arc<AtomicBool>,
    ) -> Result<(), WriteError> {
        let epoch = self.runtime_config_input_epoch().ok_or(WriteError::Stale)?;
        self.write_until_epoch(
            writer,
            bytes,
            deadline,
            None,
            Some(GuardedWrite {
                epoch,
                target: target.into(),
                preflight: Box::new(preflight),
                final_check: Box::new(final_check),
                started,
                #[cfg(any(test, feature = "isolated-test"))]
                keepalive: None,
                #[cfg(feature = "isolated-test")]
                audit_source: crate::g2_safety_audit::AuditWriteSource::AgentRuntimeConfig,
            }),
        )
    }

    /// 隔离验收的持域对象须活到真实 OS 写线程结束，包含超时后的尾部。
    #[cfg(any(test, feature = "isolated-test"))]
    #[allow(clippy::too_many_arguments)]
    pub fn write_until_guarded_retained(
        &self,
        writer: &SharedWriter,
        bytes: &[u8],
        target: &str,
        deadline: Instant,
        preflight: impl FnOnce() -> Result<(), String> + Send + 'static,
        final_check: impl FnOnce(Arc<WriteAttempt>) -> Result<(), String> + Send + 'static,
        started: Arc<AtomicBool>,
        keepalive: Option<Arc<dyn Send + Sync>>,
    ) -> Result<(), WriteError> {
        let epoch = self.runtime_config_input_epoch().ok_or(WriteError::Stale)?;
        self.write_until_epoch(
            writer,
            bytes,
            deadline,
            None,
            Some(GuardedWrite {
                epoch,
                target: target.into(),
                preflight: Box::new(preflight),
                final_check: Box::new(final_check),
                started,
                keepalive,
                #[cfg(feature = "isolated-test")]
                audit_source: crate::g2_safety_audit::AuditWriteSource::VerifyWaitKey,
            }),
        )
    }

    fn write_until_epoch(
        &self,
        writer: &SharedWriter,
        bytes: &[u8],
        deadline: Instant,
        mut input: Option<UserInputWrite>,
        guarded: Option<GuardedWrite>,
    ) -> Result<(), WriteError> {
        if Instant::now() >= deadline {
            return Err(WriteError::Timeout);
        }
        let generation = self.inner.generation.load(Ordering::SeqCst);
        self.inner.begin_job();
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let writer = writer.clone();
        let bytes = bytes.to_vec();
        let inner = self.inner.clone();
        #[cfg(feature = "isolated-test")]
        let inherited_audit = crate::g2_safety_audit::current_pty_write_attribution();
        std::thread::Builder::new()
            .name("kaya-pane-write".into())
            .spawn(move || {
                #[cfg(any(test, feature = "isolated-test"))]
                let _keepalive = guarded.as_ref().and_then(|g| g.keepalive.clone());
                let completion = WriteJobCompletion(inner.clone());
                let result = (|| {
                    let mut guard = writer.lock();
                    // 代际闸(在拿到写锁之后再查一次):超时的旧任务此刻
                    // 才拿到锁 —— 它的字节不该再落地。
                    let expected_input_epoch = input
                        .as_ref()
                        .map(|input| input.epoch)
                        .or_else(|| guarded.as_ref().map(|guarded| guarded.epoch.1));
                    let input_stale = expected_input_epoch.is_some_and(|expected| {
                        inner
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .input_epoch
                            != expected
                    });
                    if input_stale
                        || inner.generation.load(Ordering::SeqCst) != generation
                        || Instant::now() >= deadline
                    {
                        return Err(WriteError::Stale);
                    }
                    #[cfg(feature = "isolated-test")]
                    let guarded_audit =
                        guarded.as_ref().map(|g| (g.audit_source, g.target.clone()));
                    if let Some(guarded) = guarded {
                        if inner.generation.load(Ordering::SeqCst) != guarded.epoch.0 {
                            return Err(WriteError::Stale);
                        }
                        (guarded.preflight)().map_err(WriteError::Failed)?;
                        // source末检之后不能再排队等域锁；票代际/隔离/持有者在同一短锁核对。
                        let state = inner.state.try_lock().map_err(|_| WriteError::Stale)?;
                        if state.holders != 1
                            || state.in_flight != 1
                            || state.quarantined
                            || state.input_epoch != guarded.epoch.1
                            || state.runtime_input_target.as_deref()
                                != Some(guarded.target.as_str())
                            || inner.generation.load(Ordering::SeqCst) != guarded.epoch.0
                            || Instant::now() >= deadline
                        {
                            return Err(WriteError::Stale);
                        }
                        // 末检可能准备新echo。epoch短锁尚未释放，失败/panic须先失效
                        // provisional证明，避免较短key deadline过期但整请求仍活时复用。
                        let mut admission = GuardedAdmission {
                            inner: &inner,
                            epoch: guarded.epoch.0,
                            invalidate: true,
                        };
                        let attempt = Arc::new(WriteAttempt {
                            admitted_at: parking_lot::Mutex::new(None),
                        });
                        if let Err(error) = (guarded.final_check)(attempt.clone()) {
                            admission.invalidate = false; // 正常拒绝不发布新的输入证明。
                            return Err(WriteError::Failed(error));
                        }
                        if inner.generation.load(Ordering::SeqCst) != guarded.epoch.0
                            || Instant::now() >= deadline
                        {
                            return Err(WriteError::Stale);
                        }
                        *attempt.admitted_at.try_lock().ok_or(WriteError::Stale)? =
                            Some(Instant::now());
                        guarded.started.store(true, Ordering::SeqCst);
                        admission.invalidate = false;
                        drop(state);
                    }
                    let launch = input.as_mut().and_then(|input| input.launch_check.take());
                    let is_launch = launch.is_some();
                    if let Some(check) = launch {
                        if !check() {
                            return Err(WriteError::Failed("agent_launch_not_sent".into()));
                        }
                    }
                    let resume_check = input.as_mut().and_then(|input| input.resume_check.take());
                    let is_resume = resume_check.is_some();
                    if let Some(check) = resume_check {
                        if !check() {
                            return Err(WriteError::ResumeDirectoryUnverified);
                        }
                    }
                    let report_check = input.as_mut().and_then(|input| input.report_check.take());
                    let mut state = if report_check.is_some() {
                        inner
                            .state
                            .try_lock()
                            .map_err(|_| WriteError::TerminalReportRejected)?
                    } else if is_resume {
                        inner.state.try_lock().map_err(|_| WriteError::Stale)?
                    } else {
                        inner.state.lock().unwrap_or_else(|e| e.into_inner())
                    };
                    if let Some(check) = report_check {
                        if state.holders != 1
                            || state.in_flight != 1
                            || state.native_picker
                            || state.quarantined
                            || expected_input_epoch != Some(state.input_epoch)
                            || !check()
                            || inner.generation.load(Ordering::SeqCst) != generation
                            || Instant::now() >= deadline
                        {
                            return Err(WriteError::TerminalReportRejected);
                        }
                    }
                    if is_launch
                        && (state.nonempty_writes != 0
                            || state.native_picker
                            || state.quarantined
                            || expected_input_epoch != Some(state.input_epoch)
                            || inner.generation.load(Ordering::SeqCst) != generation
                            || Instant::now() >= deadline)
                    {
                        return Err(WriteError::Failed("agent_launch_not_sent".into()));
                    }
                    let paste_tree = input.as_ref().and_then(|input| input.paste_tree.as_ref());
                    if (is_resume || paste_tree.is_some())
                        && (state.holders != 1
                            || state.in_flight != 1
                            || state.native_picker
                            || state.quarantined
                            || expected_input_epoch != Some(state.input_epoch)
                            || inner.generation.load(Ordering::SeqCst) != generation
                            || Instant::now() >= deadline)
                    {
                        return Err(WriteError::Stale);
                    }
                    // 与协议预处理、写计数同一短锁。回切后的内容即使相同，也已不是原观察。
                    if let Some(expected) = paste_tree {
                        let current = state
                            .observed_paste_tree
                            .as_ref()
                            .ok_or(WriteError::Stale)?;
                        if !Arc::ptr_eq(expected, current) {
                            return Err(WriteError::PasteTargetChanged);
                        }
                    }
                    let prepared = input
                        .as_ref()
                        .map(|input| state.user_paste.prepare(&input.target, &bytes, input.kind));
                    let actual = prepared
                        .as_ref()
                        .map_or(bytes.as_slice(), |prepared| prepared.bytes(&bytes));
                    // 与入队期对称：`nonempty_writes` 计入全部非空 OS 写（含 `terminal_report`）以守住
                    // 启动命令单次唯一边界；`observation_writes` 排除 `terminal_report`，避免启动后的
                    // xterm 自动协议应答误伤前台归因。
                    if !actual.is_empty() {
                        state.nonempty_writes = state.nonempty_writes.saturating_add(1);
                        if !input
                            .as_ref()
                            .is_some_and(|p| p.kind == UserInputKind::TerminalReport)
                        {
                            state.observation_writes = state.observation_writes.saturating_add(1);
                        }
                    }
                    drop(state);
                    #[cfg(feature = "isolated-test")]
                    let result = {
                        use crate::g2_safety_audit::{
                            with_pty_write_attribution, AuditWriteSource, PtyWriteAttribution,
                        };
                        let attr = if is_launch {
                            PtyWriteAttribution {
                                source: AuditWriteSource::AgentLaunch,
                                identity_verified: true,
                                target_generation: input.as_ref().map(|i| i.target.clone()),
                            }
                        } else if let Some(inp) = input.as_ref() {
                            PtyWriteAttribution {
                                source: match inp.kind {
                                    UserInputKind::TerminalReport => {
                                        AuditWriteSource::TerminalReport
                                    }
                                    UserInputKind::ManualCancel => AuditWriteSource::DirectUiCancel,
                                    UserInputKind::Regular | UserInputKind::RawPaste => {
                                        AuditWriteSource::DirectUi
                                    }
                                },
                                identity_verified: true,
                                target_generation: Some(inp.target.clone()),
                            }
                        } else if let Some((source, target)) = guarded_audit {
                            PtyWriteAttribution {
                                source,
                                identity_verified: true,
                                target_generation: Some(target),
                            }
                        } else {
                            inherited_audit
                        };
                        with_pty_write_attribution(attr, || {
                            guard
                                .write_all(actual)
                                .and_then(|()| guard.flush())
                                .map_err(|e| WriteError::Failed(e.to_string()))
                        })
                    };
                    #[cfg(not(feature = "isolated-test"))]
                    let result = guard
                        .write_all(actual)
                        .and_then(|()| guard.flush())
                        .map_err(|e| WriteError::Failed(e.to_string()));
                    if result.is_ok() {
                        if let (Some(input), Some(prepared)) = (input.as_ref(), prepared) {
                            inner
                                .state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .user_paste
                                .commit(&input.target, prepared);
                        }
                    }
                    result
                })();
                drop(completion);
                let _ = reply_tx.send(result);
            })
            .map_err(|e| {
                self.inner.finish_job();
                WriteError::Failed(format!("写线程启动失败: {e}"))
            })?;
        match reply_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(result) => result,
            Err(_) => {
                // 超时:推进代际(还没开始的陈旧写被丢弃)+ 在途计数保持
                // —— 写线程回报完成时才会减回去,域在此之前不放行。
                self.inner.generation.fetch_add(1, Ordering::SeqCst);
                Err(WriteError::Timeout)
            }
        }
    }
}

impl Inner {
    /// 发起一次写(在途计数 +1)。
    fn begin_job(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight += 1;
    }

    /// 写完成:计数 -1,并在归零时放行等待者。
    fn finish_job(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight = state.in_flight.saturating_sub(1);
        if state.in_flight == 0 {
            self.cv.notify_all();
        }
    }
}

/// 独占租约(RAIA):drop 即释放域。
pub struct PaneWriteGuard {
    domain: Arc<PaneWriteDomain>,
    #[cfg(any(test, feature = "isolated-test"))]
    released: bool,
}

#[cfg(any(test, feature = "isolated-test"))]
impl PaneWriteGuard {
    /// 原子验证隔离验收窗口并释放持域，避免检查与释放之间有输入插队。
    pub fn finish_isolated_window(mut self, stamp: (u64, u64, u64), deadline: Instant) -> bool {
        let mut state = self
            .domain
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let valid = Instant::now() < deadline
            && state.holders == 1
            && state.in_flight == 0
            && !state.quarantined
            && !state.native_picker
            && state.user_queue.is_empty()
            && (
                self.domain.inner.generation.load(Ordering::SeqCst),
                state.input_epoch,
                state.next_ticket,
            ) == stamp;
        state.holders = state.holders.saturating_sub(1);
        if state.holders == 0 {
            state.runtime_input_target = None;
        }
        self.released = true;
        if state.in_flight == 0 {
            self.domain.inner.cv.notify_all();
        }
        valid
    }
}

impl std::fmt::Debug for PaneWriteGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PaneWriteGuard")
    }
}

impl Drop for PaneWriteGuard {
    fn drop(&mut self) {
        #[cfg(any(test, feature = "isolated-test"))]
        if self.released {
            return;
        }
        let mut state = self
            .domain
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.holders = state.holders.saturating_sub(1);
        if state.holders == 0 {
            state.runtime_input_target = None;
        }
        // 在途写未结束前**不放行**:迟到的写不能落进下一次操作。
        if state.in_flight == 0 {
            self.domain.inner.cv.notify_all();
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod l256_tests {
    use super::{AcquireError, PaneWriteDomain, WriteError};
    use crate::pty::session::SharedWriter;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    struct VecWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for VecWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn recorder(sink: Arc<Mutex<Vec<u8>>>) -> SharedWriter {
        Arc::new(parking_lot::Mutex::new(
            Box::new(VecWriter(sink)) as Box<dyn Write + Send>
        ))
    }

    #[test]
    fn pre_launch_terminal_report_blocks_first_nonempty_without_relaxing_fence() {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = recorder(sink.clone());
        let domain = PaneWriteDomain::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        let report = b"\x1b[1;1R";

        // 启动前的 terminal_report 仍计入 registered_nonempty_inputs，且不进入 observation 计数。
        let mut report_ticket = domain.enqueue_terminal_report(report.len(), 0).unwrap();
        assert!(report_ticket.first_nonempty());
        {
            let _lease = report_ticket.acquire_until(deadline).unwrap();
            report_ticket
                .write_until(&writer, report, deadline, "1:1")
                .unwrap();
            report_ticket.finish(true);
        }
        assert!(!domain.launch_observation_uncontested());
        {
            let state = domain.inner.state.lock().unwrap();
            assert_eq!(state.registered_nonempty_inputs, 1);
            assert_eq!(state.nonempty_writes, 1);
            assert_eq!(state.observation_inputs, 0);
            assert_eq!(state.observation_writes, 0);
        }

        // 随后到达的自动启动票 first_nonempty 必须为 false，保守拒绝自动发送。
        let cmd = b"claude\r";
        let mut launch_ticket = domain.enqueue_user_sequenced(cmd.len(), false, 1).unwrap();
        assert!(!launch_ticket.first_nonempty());
        {
            let _lease = launch_ticket.acquire_until(deadline).unwrap();
            assert!(matches!(
                launch_ticket.write_initial_launch(&writer, cmd, deadline, "1:1", || true),
                Err(WriteError::Failed(ref code)) if code == "agent_launch_not_sent"
            ));
            launch_ticket.finish_rejected_without_quarantine();
        }
        assert!(!domain.is_quarantined());
        assert_eq!(&*sink.lock().unwrap(), report);

        // terminal_report 通道不得绕过序号连续性与隔离围栏。
        assert!(matches!(
            domain.enqueue_terminal_report(report.len(), 9),
            Err(AcquireError::Contended)
        ));
        assert!(domain.is_quarantined());
        assert!(matches!(
            domain.enqueue_terminal_report(report.len(), 10),
            Err(AcquireError::Contended)
        ));
    }

    #[test]
    fn post_launch_terminal_report_is_excluded_from_observation_inputs_and_writes() {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = recorder(sink.clone());
        let domain = PaneWriteDomain::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        let cmd = b"codex\r";

        let mut launch_ticket = domain.enqueue_user_sequenced(cmd.len(), false, 0).unwrap();
        assert!(launch_ticket.first_nonempty());
        {
            let _lease = launch_ticket.acquire_until(deadline).unwrap();
            launch_ticket
                .write_initial_launch(&writer, cmd, deadline, "1:1", || true)
                .unwrap();
            launch_ticket.finish(true);
        }
        assert!(domain.launch_observation_uncontested());

        // 启动后到达的 terminal_report 不计入 observation_inputs / observation_writes。
        let report = b"\x1b[?1;2c";
        let mut report_ticket = domain.enqueue_terminal_report(report.len(), 1).unwrap();
        assert!(!report_ticket.first_nonempty());
        {
            let _lease = report_ticket.acquire_until(deadline).unwrap();
            report_ticket
                .write_until(&writer, report, deadline, "1:1")
                .unwrap();
            report_ticket.finish(true);
        }
        assert!(domain.launch_observation_uncontested());
        {
            let state = domain.inner.state.lock().unwrap();
            assert_eq!(state.registered_nonempty_inputs, 2);
            assert_eq!(state.nonempty_writes, 2);
            assert_eq!(state.observation_inputs, 1);
            assert_eq!(state.observation_writes, 1);
        }

        // 真正的人工非空输入计入 observation_inputs，立即结束无竞争状态。
        let mut user_ticket = domain.enqueue_user_sequenced(2, false, 2).unwrap();
        assert!(!domain.launch_observation_uncontested());
        user_ticket.finish_rejected_without_quarantine();
        assert_eq!(
            &*sink.lock().unwrap(),
            &[cmd.as_slice(), report.as_slice()].concat()
        );
    }

    #[test]
    fn acquire_until_waits_for_registered_live_user_ticket_fifo() {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = recorder(sink.clone());
        let domain = PaneWriteDomain::new();

        // 用户票仅完成入队注册（尚未 acquire_until）：后台 acquire_until 不得插队抢占。
        let mut user_ticket = domain.enqueue_user(4, false).unwrap();
        assert!(
            matches!(
                domain.acquire_until(Instant::now() + Duration::from_millis(40)),
                Err(AcquireError::Contended)
            ),
            "已有活跃用户票排队时，acquire_until 必须等待而不是抢跑"
        );

        let bg_domain = domain.clone();
        let bg_writer = writer.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let bg = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _guard = bg_domain
                .acquire_until(Instant::now() + Duration::from_secs(3))
                .expect("用户票结束后 acquire_until 应拿到租约");
            bg_domain.write_blocking(&bg_writer, b"AUTO").unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            sink.lock().unwrap().is_empty(),
            "用户票尚未执行完之前，后台写路径绝不能写入字节"
        );

        // 用户票随后取得租约、写入并完成，后台路径才紧接着写入。
        let deadline = Instant::now() + Duration::from_secs(2);
        {
            let _user_guard = user_ticket.acquire_until(deadline).unwrap();
            user_ticket
                .write_until(&writer, b"USER", deadline, "1:1")
                .unwrap();
            user_ticket.finish(true);
        }
        bg.join().unwrap();
        assert_eq!(&*sink.lock().unwrap(), b"USERAUTO");
    }

    #[test]
    fn stale_cancelled_user_ticket_from_old_epoch_does_not_starve_acquire_until() {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = recorder(sink.clone());
        let domain = PaneWriteDomain::new();
        let deadline = Instant::now() + Duration::from_secs(3);

        // 子用例 A：未 drop 且不持域的 epoch-0 旧票滞留在 user_queue 队头时，
        // 不得饿死后续 epoch-1 recovery 写、domain.acquire_until / acquire 与普通用户写。
        let old_ticket = domain.enqueue_user(5, false).unwrap();
        domain.quarantine_user_input();
        assert!(domain.is_quarantined());

        let mut recovery = domain.enqueue_user(1, true).unwrap();
        {
            let _guard = recovery.acquire_until(deadline).unwrap();
            recovery
                .write_until(&writer, b"\x03", deadline, "1:1")
                .unwrap();
        }
        recovery.finish(true);
        assert!(!domain.is_quarantined());
        {
            let state = domain.inner.state.lock().unwrap();
            assert_eq!(state.user_queue.len(), 1);
            assert!(!state.has_live_user_tickets());
        }

        let guard = domain
            .acquire_until(Instant::now() + Duration::from_millis(200))
            .expect("旧代际未释放票滞留时 acquire_until 不得被饿死");
        drop(guard);

        let guard2 = domain
            .acquire()
            .expect("旧代际未释放票滞留时 acquire 不得被饿死");
        drop(guard2);

        let mut user_ticket = domain.enqueue_user(4, false).unwrap();
        {
            let _user_guard = user_ticket.acquire_until(deadline).unwrap();
            user_ticket
                .write_until(&writer, b"USER", deadline, "1:1")
                .unwrap();
        }
        user_ticket.finish(true);

        {
            let state = domain.inner.state.lock().unwrap();
            assert_eq!(state.user_queue.len(), 1);
            assert!(!state.has_live_user_tickets());
        }
        drop(old_ticket);
        assert!(domain.inner.state.lock().unwrap().user_queue.is_empty());
        assert!(!domain.is_quarantined());
        assert_eq!(&*sink.lock().unwrap(), b"\x03USER");

        // 子用例 B：旧票仍在持域（holders == 1）时，recovery 必须等待直到旧票放行写域。
        let sink_b = Arc::new(Mutex::new(Vec::new()));
        let writer_b = recorder(sink_b.clone());
        let domain_b = PaneWriteDomain::new();

        let (old_acquired_tx, old_acquired_rx) = std::sync::mpsc::channel();
        let (release_old_tx, release_old_rx) = std::sync::mpsc::channel();
        let old_domain = domain_b.clone();
        let old_writer = writer_b.clone();
        let old_worker = std::thread::spawn(move || {
            let mut old_ticket = old_domain.enqueue_user(5, false).unwrap();
            let guard = old_ticket.acquire_until(deadline).unwrap();
            old_acquired_tx.send(()).unwrap();
            release_old_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let write_res = old_ticket.write_until(&old_writer, b"STALE", deadline, "1:1");
            assert!(matches!(write_res, Err(WriteError::Stale)));
            drop(guard);
            old_ticket.finish(false);
        });
        old_acquired_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();

        domain_b.quarantine_user_input();
        assert!(domain_b.is_quarantined());

        let mut recovery_b = domain_b.enqueue_user(1, true).unwrap();
        let (rec_started_tx, rec_started_rx) = std::sync::mpsc::channel();
        let rec_writer = writer_b.clone();
        let rec_worker = std::thread::spawn(move || {
            rec_started_tx.send(()).unwrap();
            let _guard = recovery_b.acquire_until(deadline).unwrap();
            recovery_b
                .write_until(&rec_writer, b"\x03", deadline, "1:1")
                .unwrap();
            recovery_b.finish(true);
        });
        rec_started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            sink_b.lock().unwrap().is_empty(),
            "旧代际票持域期间（holders == 1）recovery 绝不能写入字节"
        );
        assert!(domain_b.is_quarantined());

        release_old_tx.send(()).unwrap();
        old_worker.join().unwrap();
        rec_worker.join().unwrap();
        assert!(!domain_b.is_quarantined());
        assert!(domain_b.inner.state.lock().unwrap().user_queue.is_empty());
        assert_eq!(&*sink_b.lock().unwrap(), b"\x03");
    }

    #[test]
    fn reset_input_sequence_for_session_rotation_resets_only_when_clean() {
        let domain = PaneWriteDomain::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = recorder(sink);

        // 1. Clean domain with advanced high_water -> resets to None so new GUI sid starts at seq=0.
        let mut t0 = domain.enqueue_user_sequenced(1, false, 0).unwrap();
        {
            let _g = t0.acquire_until(deadline).unwrap();
            t0.write_until(&writer, b"a", deadline, "1:1").unwrap();
        }
        t0.finish(true);
        assert_eq!(domain.input_high_water(), Some(0));
        assert!(domain.reset_input_sequence_for_session_rotation());
        assert_eq!(domain.input_high_water(), None);
        let mut t_fresh = domain.enqueue_user_sequenced(1, false, 0).unwrap();
        t_fresh.finish(true);
        assert!(!domain.is_quarantined());
        assert_eq!(domain.input_high_water(), Some(0));

        // 2. Non-empty user_queue -> strict no-op.
        let mut queued = domain.enqueue_user_sequenced(1, false, 1).unwrap();
        assert!(!domain.reset_input_sequence_for_session_rotation());
        assert_eq!(domain.input_high_water(), Some(1));
        queued.finish(true);

        // 3. In-flight OS write -> strict no-op.
        domain.inner.begin_job();
        assert!(!domain.reset_input_sequence_for_session_rotation());
        assert_eq!(domain.input_high_water(), Some(1));
        domain.inner.finish_job();

        // 4. Quarantined domain -> strict no-op, quarantine & high_water both preserved.
        domain.quarantine_user_input();
        assert!(!domain.reset_input_sequence_for_session_rotation());
        assert!(domain.is_quarantined());
        assert_eq!(domain.input_high_water(), Some(1));
    }
}
