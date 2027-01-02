//! Tauri command wrappers around the PTY runtime in `kaya_core::pty`.
//!
//! The core crate owns the data shapes (`PtySession`, `Chunk`,
//! `configure_pty_command`, `run_dispatcher`, `ensure_alive`,
//! `get_home_dir`, `probe_env`, `resolve_yh_cwd`) and the dispatcher
//! loop. This module owns:
//!
//! - `PtyState` — the `tauri::State` container holding the live
//!   `Vec<PtySession>` indexed by id.
//! - The PTY-session `#[tauri::command]` entry points the JS frontend
//!   invokes:
//!   `delete_scrollback` /
//!   `create_shell_session` / `close_shell_session` / `write_to_shell` /
//!   `resize_shell` / `validate_dir` / `validate_shell_path` /
//!   `resolve_effective_shell` / `get_home_dir` / `probe_env` /
//!   `set_scrollback_persistence`
//!   (另有 coding 模式的 `control_grant_*` / `agent_config_edit_respond`
//!   等授权命令,不走 PTY 生命周期,见下文各自注释)。
//!   (The per-chunk `append_scrollback` command is gone — scrollback
//!   appends now happen on the dispatcher thread inside
//!   `create_shell_session`, where the bytes already exist, instead of
//!   the frontend round-tripping every chunk back over IPC.)
//! - The wire-shape `Args` structs the frontend sends
//!   (`CreateSessionArgs`, `WriteToShellArgs`, `ResizeShellArgs`,
//!   `ValidateDirArgs`, `ValidateShellPathArgs`,
//!   `ResolveEffectiveShellArgs`).
//!
//! Originally everything lived in `src-tauri/src/pty.rs`; the runtime
//! primitives moved to `kaya_core::pty` (Task 4 of the kaya-cli
//! refactor) so the future CLI binary can also use the same code
//! path — the CLI just closes a different `on_emit` callback over the
//! dispatcher.

#[cfg(any(windows, test))]
use kaya_core::agents::instance::WindowsInputSample;
use kaya_core::pty::agy_status::{AgyDisplay, AgyOscFilter, AgyQueryIdentity};
use kaya_core::pty::pane_writer::{InputValidationError, PasteChunk, UserInputTicket};
use kaya_core::pty::{
    configure_pty_command, ensure_alive, get_home_dir as core_get_home_dir,
    probe_env as core_probe_env, run_dispatcher_gated, PtySession, TerminalHistoryEntry,
    TerminalHistoryStore,
};
// `run_dispatcher`(无背压形态)仅测试消费者使用(legacy dispatcher 行为锁)。
#[cfg(test)]
use kaya_core::pty::run_dispatcher;
// M-perf-1(v2.1.10):ShellOutputPayload.data 的 base64 编码入口
// (`general_purpose::STANDARD.encode` 方法来自 Engine trait)。
use base64::Engine as _;
use parking_lot::Mutex;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use tauri::{AppHandle, Emitter, State};
use uuid::Uuid;

/// dispatcher只向创建时捕获的本session history发布。重连替换map后，
/// 旧回调仍持旧Arc，绝不按tab晚绑定新grid；不依赖alive检查的时序。
struct SessionHistoryOutput {
    entry: Arc<std::sync::Mutex<TerminalHistoryEntry>>,
}

impl SessionHistoryOutput {
    fn register(
        store: &TerminalHistoryStore,
        tab_id: &str,
        alive: Arc<AtomicBool>,
        rows: u16,
        cols: u16,
    ) -> Option<Self> {
        let mut entry = TerminalHistoryEntry::new(alive);
        entry.set_size(rows, cols);
        let entry = Arc::new(std::sync::Mutex::new(entry));
        store.lock().ok()?.insert(tab_id.to_string(), entry.clone());
        Some(Self { entry })
    }

    fn feed(&self, chunk: &[u8]) -> Option<kaya_core::pty::ScreenPanic> {
        // 不持map锁跑vt100；毒化仍取内层，维持原best-effort语义。
        self.entry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .feed(chunk)
    }
}

/// round-89: cap on per-tab scrollback log size. When a write would
/// push the file over this, we truncate to ~75% (keep recent
/// ~7.5MB) and append the new chunk on top. Keeps disk usage bounded
/// per tab without losing recent context.
pub(crate) const SCROLLBACK_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
const SCROLLBACK_LOG_KEEP_BYTES: u64 = (SCROLLBACK_LOG_MAX_BYTES * 3) / 4;

/// 用户输入排队最多50s，覆盖原生配置的共享45s期限；超时隔离余下输入，
/// 不把缺损命令继续提交。按键成功仅在实际写完后确认。
const USER_WRITE_DOMAIN_WAIT: std::time::Duration = std::time::Duration::from_secs(50);

/// 域竞争的**稳定错误码**(2026-10-30 review I2)。
///
/// 前端据此区分两种语义完全不同的失败:
/// - 本码 = 「输入未完整送达」→ 必须给用户**可见**
///   提示(静默丢弃会让用户看到「敲了键完全没反应」,与终端卡死无法
///   区分);
/// - 其它错误 = PTY 真断了之类 → 走既有的断连处置。
///
/// 前缀式匹配(错误串 = `<code>:<文案>`),文案可随时改,码不许改。
pub(crate) const USER_WRITE_DOMAIN_BUSY_CODE: &str = "write_domain_busy";

/// 域竞争的固定错误文案(无用户原文)。
pub(crate) const USER_WRITE_DOMAIN_BUSY: &str =
    "输入未完整送达；请按 Ctrl+C 取消当前输入或任务后重试";

/// round-89: compute the on-disk path for a tab's scrollback log.
/// Always returns `<home>/.kaya/terminal/<tabId>.log`. Used by
/// append/prepare/delete. Pure function — no I/O, no Tauri State.
pub(crate) fn scrollback_path_for_tab(tab_id: &str) -> std::path::PathBuf {
    // home 单点解析(Windows 移植 Phase 1a);解析不到保持空 PathBuf
    // (join 出相对路径,与签名调整前的 unset-HOME 行为一致)。
    core_get_home_dir()
        .unwrap_or_default()
        .join(".kaya")
        .join("terminal")
        .join(format!("{}.log", tab_id))
}

/// review 修复(perf):scrollback append 是每 chunk 一次的热路径,
/// 原来每个 append 都 `create_dir_all` 全路径 stat 一遍父目录。
/// 目录路径只由 HOME 决定(进程内不变),按路径缓存一次性确认即可。
/// 不用裸 AtomicBool:测试会切 HOME(HomeGuard),路径变了必须重新
/// create,所以缓存值是「上次确保过的目录路径」而不是一个 flag。
/// create_dir_all 本身幂等,并发 miss 最多重复一次 syscall,无害。
static SCROLLBACK_DIR_ENSURED: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

fn ensure_scrollback_dir(parent: &std::path::Path) -> Result<(), String> {
    {
        let cached = SCROLLBACK_DIR_ENSURED
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cached.as_deref() == Some(parent) {
            return Ok(());
        }
    }
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("create_dir_all({}) failed: {e}", parent.display()))?;
    let mut cached = SCROLLBACK_DIR_ENSURED
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *cached = Some(parent.to_path_buf());
    Ok(())
}

/// v2.1.10 review R2(L-1):per-tab scrollback 句柄缓存条目。
/// `written` = 建柄时的文件长度(一次 fstat 种子)+ 本进程经该句柄
/// 累计写入的字节数,替代原来每 chunk 一次的 `fs::metadata` 长度检查;
/// rotation 截断写回后由 `rotate_scrollback_log` 重置,tab 删除时由
/// `delete_scrollback_impl` 驱逐整个条目。
struct ScrollbackFile {
    file: std::fs::File,
    written: u64,
    monotonic_total: u64,
    file_start_offset: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScrollbackOffsetState {
    file_start_offset: u64,
    monotonic_total: u64,
}

/// v2.1.10 review R2(L-1):句柄缓存,按完整路径 key(不按 tab_id ——
/// 测试会切 HOME(HomeGuard),同 tab_id 不同 HOME 是不同路径,天然隔离;
/// 生产里路径与 tab_id 一一对应)。锁序:SCROLLBACK_APPEND_LOCK → 本锁
/// (append / delete / rotation 写回同向;本锁后再取 SCROLLBACK_OFFSETS,无反向路径)。
static SCROLLBACK_FILES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, ScrollbackFile>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 每 tab 滚动日志单调累计字节位置与当前文件起始偏移表（跨轮转连续，跨代基线隔离依赖）。
static SCROLLBACK_OFFSETS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, ScrollbackOffsetState>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 单个 PTY 会话的滚动日志通道状态（C1 跨代隔离核心）。
///
/// 以 `owner_id = input_domain.registration_id()` 作为会话级唯一身份：
/// - `reader` 在剥离 OSC 7501 后、送入 `chunks_tx` 前累加 `enqueued_bytes`，
///   并用 `reader_busy_seq`（奇忙偶闲 seqlock）与 `stall_epoch` / `last_stall_enqueued_bytes`
///   暴露内核读取与 channel 背压阻塞态；
/// - `dispatcher` 在 `SCROLLBACK_APPEND_LOCK` 内落盘并推进 `flushed_bytes`（即使
///   `scrollback_enabled == false` 亦推进），同锁原子提升 `PendingFence -> Established`；
/// - 重连 / 关闭 / 删除会将旧 pipe 置 `closed = true`，迟到输出零落盘。
pub(crate) struct ScrollbackSessionPipe {
    pub(crate) tab_id: String,
    pub(crate) path: std::path::PathBuf,
    pub(crate) owner_id: String,
    enqueued_bytes: std::sync::atomic::AtomicU64,
    flushed_bytes: std::sync::atomic::AtomicU64,
    reader_busy_seq: std::sync::atomic::AtomicU64,
    stall_epoch: std::sync::atomic::AtomicU64,
    last_stall_enqueued_bytes: std::sync::atomic::AtomicU64,
    closed: AtomicBool,
    #[cfg(test)]
    stall_wait: (std::sync::Mutex<u64>, std::sync::Condvar),
}

impl ScrollbackSessionPipe {
    pub(crate) fn new(tab_id: String, owner_id: String) -> Self {
        let path = scrollback_path_for_tab(&tab_id);
        Self {
            tab_id,
            path,
            owner_id,
            enqueued_bytes: std::sync::atomic::AtomicU64::new(0),
            flushed_bytes: std::sync::atomic::AtomicU64::new(0),
            reader_busy_seq: std::sync::atomic::AtomicU64::new(0),
            stall_epoch: std::sync::atomic::AtomicU64::new(0),
            last_stall_enqueued_bytes: std::sync::atomic::AtomicU64::new(0),
            closed: AtomicBool::new(false),
            #[cfg(test)]
            stall_wait: (std::sync::Mutex::new(0), std::sync::Condvar::new()),
        }
    }

    pub(crate) fn begin_reader_busy(&self) {
        self.reader_busy_seq.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn end_reader_busy(&self) {
        self.reader_busy_seq.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn record_enqueued(&self, len: u64) -> u64 {
        self.enqueued_bytes
            .fetch_add(len, Ordering::SeqCst)
            .saturating_add(len)
    }

    pub(crate) fn note_stall_begin(&self, enqueued: u64) {
        let next = self
            .stall_epoch
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        self.last_stall_enqueued_bytes
            .fetch_max(enqueued, Ordering::SeqCst);
        #[cfg(test)]
        {
            let mut g = self.stall_wait.0.lock().unwrap_or_else(|e| e.into_inner());
            *g = next;
            self.stall_wait.1.notify_all();
        }
        #[cfg(not(test))]
        let _ = next;
    }

    pub(crate) fn note_stall_end(&self, enqueued: u64) {
        self.last_stall_enqueued_bytes
            .fetch_max(enqueued, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn wait_for_stall_epoch(&self, target: u64, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut g = self.stall_wait.0.lock().unwrap_or_else(|e| e.into_inner());
        while *g < target {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            g = self
                .stall_wait
                .1
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn flushed_bytes(&self) -> u64 {
        self.flushed_bytes.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn reader_busy_seq(&self) -> u64 {
        self.reader_busy_seq.load(Ordering::SeqCst)
    }
}

/// RAII 守卫：进入时立即 `begin_reader_busy()`，退出任意分支（`Ok(0)` / `Err` / `break` /
/// `continue` / panic）均在 `Drop` 中精确 `end_reader_busy()`，确保 `reader_busy_seq`
/// 永不滞留奇数态。
struct ReaderBusyGuard<'a>(&'a ScrollbackSessionPipe);

impl<'a> ReaderBusyGuard<'a> {
    fn enter(pipe: &'a ScrollbackSessionPipe) -> Self {
        pipe.begin_reader_busy();
        Self(pipe)
    }
}

impl Drop for ReaderBusyGuard<'_> {
    fn drop(&mut self) {
        self.0.end_reader_busy();
    }
}

#[cfg(unix)]
fn dup_reader_poll_fd(master: &dyn portable_pty::MasterPty) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let raw = master.as_raw_fd()?;
    // SAFETY: `raw` 为已打开的有效 PTY master fd，`F_DUPFD_CLOEXEC` 返回新 fd 或 -1；
    // 校验非负后立即交由 `OwnedFd` 独占管理。
    let duped = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
    if duped < 0 {
        return None;
    }
    // SAFETY: `duped >= 0` 是刚分配的独立文件描述符。
    Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(duped) })
}

/// 在调用 `begin_reader_busy()` 与 `reader.read()` 之前阻塞等待 PTY master fd 可读
/// （或对端关闭产生 HUP / ERR），从而把 `begin_reader_busy()` 提前到 `read(2)` 抽空内核缓冲之前，
/// 消除 `read()` -> `begin_reader_busy()` 之间的抢占漏窗。
/// 返回 `false` 表示 fd 已失效（`POLLNVAL`）或不可恢复的 `poll` 错误，调用方应退出循环。
#[cfg(unix)]
fn wait_pty_master_readable(fd: std::os::fd::BorrowedFd<'_>) -> bool {
    use std::os::fd::AsRawFd;
    let raw_fd = fd.as_raw_fd();
    loop {
        let mut pfd = libc::pollfd {
            fd: raw_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` 指向合法单元素栈结构，timeout=-1 阻塞等待可读或 HUP/ERR/NVAL。
        let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return false;
        }
        if rc == 0 {
            continue;
        }
        if (pfd.revents & libc::POLLNVAL) != 0 {
            return false;
        }
        return true;
    }
}

/// reader 在已持 `ReaderBusyGuard`（`reader_busy_seq` 为奇数）时推送剥离后输出块：
/// 累加 `enqueued_bytes` → `try_send`；若通道满则记 `stall_epoch` 并阻塞 `send`，
/// 完成后更新 `last_stall_enqueued_bytes`。`end_reader_busy()` 由外层 `ReaderBusyGuard`
/// 或 `send_chunk_after_reader_busy` 负责。返回 `false` 表示下游已断开。
fn send_chunk_while_reader_busy(
    pipe: &ScrollbackSessionPipe,
    chunks_tx: &mpsc::SyncSender<Vec<u8>>,
    output: Vec<u8>,
) -> bool {
    if output.is_empty() {
        return true;
    }
    let new_enqueued = pipe.record_enqueued(output.len() as u64);
    match chunks_tx.try_send(output) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(output)) => {
            pipe.note_stall_begin(new_enqueued);
            let send_ok = chunks_tx.send(output).is_ok();
            if send_ok {
                pipe.note_stall_end(new_enqueued);
            }
            send_ok
        }
        Err(mpsc::TrySendError::Disconnected(_)) => false,
    }
}

/// reader 在已置 `begin_reader_busy()` 后推送剥离后输出块并在返回前将 `reader_busy_seq` 翻回偶数。
/// 返回 `false` 表示下游已断开，reader 应退出循环。
#[cfg(test)]
pub(crate) fn send_chunk_after_reader_busy(
    pipe: &ScrollbackSessionPipe,
    chunks_tx: &mpsc::SyncSender<Vec<u8>>,
    output: Vec<u8>,
) -> bool {
    let send_ok = send_chunk_while_reader_busy(pipe, chunks_tx, output);
    pipe.end_reader_busy();
    send_ok
}

/// 滚动基线三态状态机（仅 `Established` 对外暴露为 `Some(offset)`，其余态均 fail-closed）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum BaselineState {
    /// reader 正忙、曾受背压且尚未冲刷，或缺少 PTY 内核读缓冲的排空证明。
    AwaitingDrain { observed_stall_epoch: u64 },
    /// reader 空闲且内核已排空，但 `flushed_bytes < enqueued_bytes`（旧字节仍在 channel /
    /// coalescer / `ledger.reserve()` / `app.emit` 在途），等待 dispatcher 冲刷过 `fence_bytes`
    /// 后在 `SCROLLBACK_APPEND_LOCK` 内原子提升为 `Established`。
    PendingFence { fence_bytes: u64 },
    /// 已确立的精确单调字节基线（同一 `(owner_id, generation)` 绝不被后续 tick 覆盖）。
    Established { offset: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GenerationBaselineEntry {
    owner_id: Option<String>,
    state: BaselineState,
}

/// 每 tab 当前活跃的 `ScrollbackSessionPipe`，按完整路径 key（兼容测试切 HOME）。
/// 严格单向锁序：
/// `SCROLLBACK_APPEND_LOCK -> SCROLLBACK_TOMBSTONES -> SCROLLBACK_FILES -> SCROLLBACK_OFFSETS -> ACTIVE_SCROLLBACK_PIPES -> GENERATION_SCROLLBACK_BASELINES`。
/// 绝不在持有 `SCROLLBACK_APPEND_LOCK` 时获取 `TerminalWriterStore` / `TerminalHistoryStore` /
/// `PtyState::sessions` / `ParserCreditLedger` / `AgentStateRegistry`。
static ACTIVE_SCROLLBACK_PIPES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Arc<ScrollbackSessionPipe>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// `(scrollback_path_for_tab, generation)` -> 带会话归属的三态滚动基线表。
static GENERATION_SCROLLBACK_BASELINES: std::sync::LazyLock<
    parking_lot::Mutex<
        std::collections::HashMap<(std::path::PathBuf, String), GenerationBaselineEntry>,
    >,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// 原子读取某 `(tab_id, owner_id, generation)` 基线之后滚动日志的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GenerationScrollbackRead {
    /// 基线未建立（缺失 / `AwaitingDrain` / `PendingFence` / owner 不匹配 / 已墓碑）。
    NoBaseline,
    /// 基线已建立，返回基线之后（按上限裁剪尾部）的原始文本及是否发生截断。
    Content { raw: String, truncated: bool },
}

/// 在 `SCROLLBACK_APPEND_LOCK` 内登记新会话的活跃 scrollback pipe：
/// 1. 若同 path 存在上一代 pipe，标记其 `closed = true` 使迟到输出零落盘；
/// 2. 清理同 path 上不属于本 `owner_id` 的旧代基线。
pub(crate) fn register_active_scrollback_pipe(pipe: Arc<ScrollbackSessionPipe>) {
    let _guard = SCROLLBACK_APPEND_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let path = pipe.path.clone();
    let owner_id = pipe.owner_id.clone();
    {
        let mut pipes = ACTIVE_SCROLLBACK_PIPES
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = pipes.insert(path.clone(), pipe) {
            if prev.owner_id != owner_id {
                prev.closed.store(true, Ordering::SeqCst);
            }
        }
    }
    {
        let mut baselines = GENERATION_SCROLLBACK_BASELINES.lock();
        baselines.retain(|(p, _), entry| {
            p != &path || entry.owner_id.as_deref() == Some(owner_id.as_str())
        });
    }
}

/// 在已持有 `SCROLLBACK_APPEND_LOCK` 时读取指定路径的当前单调累计字节总数。
fn current_monotonic_total_locked(path: &std::path::Path) -> u64 {
    if let Some(sf) = SCROLLBACK_FILES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
    {
        return sf.monotonic_total;
    }
    let mut offsets = SCROLLBACK_OFFSETS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(state) = offsets.get(path) {
        return state.monotonic_total;
    }
    let disk_len = std::fs::symlink_metadata(path)
        .ok()
        .filter(|m| !m.file_type().is_symlink() && m.is_file())
        .map(|m| m.len())
        .unwrap_or(0);
    offsets.insert(
        path.to_path_buf(),
        ScrollbackOffsetState {
            file_start_offset: 0,
            monotonic_total: disk_len,
        },
    );
    disk_len
}

/// 在已持有 `SCROLLBACK_APPEND_LOCK` 时将 `data` 写入 `path`，返回 `(新 monotonic_total, over_cap)`。
fn write_scrollback_bytes_locked(
    path: &std::path::Path,
    data: &[u8],
) -> Result<(u64, bool), String> {
    use std::io::Write;

    let mut cache = SCROLLBACK_FILES.lock().unwrap_or_else(|e| e.into_inner());
    let entry = match cache.entry(path.to_path_buf()) {
        std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
        std::collections::hash_map::Entry::Vacant(v) => v.insert(open_scrollback_file(path)?),
    };
    match entry.file.write_all(data) {
        Ok(()) => {
            entry.written += data.len() as u64;
            entry.monotonic_total = entry.monotonic_total.saturating_add(data.len() as u64);
            SCROLLBACK_OFFSETS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    path.to_path_buf(),
                    ScrollbackOffsetState {
                        file_start_offset: entry.file_start_offset,
                        monotonic_total: entry.monotonic_total,
                    },
                );
            let over_cap = entry.written > SCROLLBACK_LOG_MAX_BYTES;
            Ok((entry.monotonic_total, over_cap))
        }
        Err(e) => {
            // fail-safe:fd 失效(文件被外部删除/替换)或磁盘错误 ——
            // 丢弃缓存句柄,下次 append 重建(重走权限检查 + 计数种子)。
            cache.remove(path);
            Err(format!("write_all failed: {e}"))
        }
    }
}

/// 会话级 scrollback 追加入口（替代 dispatcher 中的裸 `append_scrollback_impl`）：
/// - 在 `SCROLLBACK_APPEND_LOCK` 内核验 `pipe.owner_id` 仍为当前活跃会话（否则零落盘）；
/// - 写盘（仅 `scrollback_enabled == true`）成功后推进 `pipe.flushed_bytes`（禁用时亦推进）；
/// - 若 `write_all` 失败则不推进 `flushed_bytes` 且绝不提升 `PendingFence`；
/// - 若 `new_flushed >= fence_bytes`，在同锁内按精确字节边界原子提升 `PendingFence -> Established`
///   （兼容合帧跨越 `fence_bytes` 的情形）。
pub(crate) fn append_scrollback_for_session(
    pipe: &ScrollbackSessionPipe,
    data: &[u8],
    scrollback_enabled: bool,
) -> Result<(), String> {
    if !kaya_core::history::io::is_valid_tab_id(&pipe.tab_id) {
        return Err(format!(
            "append_scrollback: invalid tab_id {:?} (must match ^[A-Za-z0-9_-]{{1,64}}$)",
            pipe.tab_id
        ));
    }

    let over_cap = {
        let _guard = SCROLLBACK_APPEND_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        if pipe.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        if SCROLLBACK_TOMBSTONES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&pipe.tab_id)
        {
            return Ok(());
        }
        let is_active = ACTIVE_SCROLLBACK_PIPES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pipe.path)
            .is_some_and(|cur| cur.owner_id == pipe.owner_id);
        if !is_active {
            return Ok(());
        }

        let prev_flushed = pipe.flushed_bytes.load(Ordering::SeqCst);
        let disk_before = current_monotonic_total_locked(&pipe.path);

        let (wrote_to_disk, disk_after, over_cap) = if scrollback_enabled && !data.is_empty() {
            if let Some(parent) = pipe.path.parent() {
                ensure_scrollback_dir(parent)?;
            }
            let (after, over) = write_scrollback_bytes_locked(&pipe.path, data)?;
            (true, after, over)
        } else {
            (false, disk_before, false)
        };

        let new_flushed = prev_flushed.saturating_add(data.len() as u64);
        pipe.flushed_bytes.store(new_flushed, Ordering::SeqCst);

        {
            let mut baselines = GENERATION_SCROLLBACK_BASELINES.lock();
            for ((p, _gen), entry) in baselines.iter_mut() {
                if p == &pipe.path && entry.owner_id.as_deref() == Some(pipe.owner_id.as_str()) {
                    if let BaselineState::PendingFence { fence_bytes } = entry.state {
                        if new_flushed >= fence_bytes {
                            let offset = if wrote_to_disk {
                                disk_before.saturating_add(fence_bytes.saturating_sub(prev_flushed))
                            } else {
                                disk_after
                            };
                            entry.state = BaselineState::Established { offset };
                        }
                    }
                }
            }
        }

        over_cap
    };

    if over_cap {
        schedule_rotation(pipe.path.clone());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KernelDrainCheck {
    ConfirmedZero,
    NotDrained,
    Unavailable,
}

fn check_kernel_pty_drain(fg_fd: Option<&kaya_core::pty::FgDetectFd>) -> KernelDrainCheck {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let Some(fd) = fg_fd.filter(|fd| fd.is_real_pty_fd()) else {
            return KernelDrainCheck::Unavailable;
        };
        let raw_fd = fd.as_fd().as_raw_fd();
        let mut unread: libc::c_int = 0;
        // 注意 macOS XNU 内核差异（实测 `bsd/kern/tty_pty.c`）：
        // - macOS 上对 PTY master fd 调 `FIONREAD` 返回的是 slave 输入队列（主端写入等待子进程读的字节），
        //   对子进程写往主端的未读输出恒返回 0，而对未消费的键盘输入恒返回 >0；
        //   主端真正待读的输出缓冲字节数由 `TIOCOUTQ` 报告。
        // - Linux 上对 PTY master fd 的待读输出字节数由 `FIONREAD` 报告。
        // 两端均再叠加非阻塞 `poll(POLLIN, 0)` 复核可读 / HUP / ERR 状态，任一异常一律 fail-closed。
        #[cfg(target_os = "macos")]
        let ioctl_req = libc::TIOCOUTQ;
        #[cfg(not(target_os = "macos"))]
        let ioctl_req = libc::FIONREAD;
        // SAFETY: `raw_fd` 为已校验的真实 Unix PTY master 描述符，ioctl 仅写入一个 `c_int`。
        let rc = unsafe { libc::ioctl(raw_fd, ioctl_req, &mut unread) };
        if rc != 0 || unread != 0 {
            return KernelDrainCheck::NotDrained;
        }
        let mut pfd = libc::pollfd {
            fd: raw_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` 指向合法单元素栈结构，timeout=0 非阻塞探测可读与 HUP/ERR。
        let poll_rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if poll_rc == 0 && pfd.revents == 0 {
            KernelDrainCheck::ConfirmedZero
        } else {
            KernelDrainCheck::NotDrained
        }
    }
    #[cfg(not(unix))]
    {
        let _ = fg_fd;
        KernelDrainCheck::Unavailable
    }
}

/// 在 `SCROLLBACK_APPEND_LOCK` 下协调记录 `(tab_id, owner_id, generation)` 的滚动日志基线：
/// - 先检查墓碑，已关闭 tab 绝不插入基线；
/// - 存在活跃 `ScrollbackSessionPipe` 时走 `AwaitingDrain -> PendingFence -> Established` 三态机；
///   `PendingFence` 的 `fence_bytes` 与 `Established` 的 `offset` 对同一 `(owner_id, generation)`
///   永不被后续 tick 覆盖或推进；
/// - 不存在活跃 pipe（纯合成测试）时直接建立 `Established { offset }` 保持向后兼容。
pub(crate) fn record_generation_scrollback_baseline_for_session(
    tab_id: &str,
    owner_id: Option<&str>,
    generation: &str,
    fg_fd: Option<&kaya_core::pty::FgDetectFd>,
) {
    if !kaya_core::history::io::is_valid_tab_id(tab_id)
        || !kaya_core::remote::peer_protocol::is_valid_peer_generation(generation)
    {
        return;
    }
    let path = scrollback_path_for_tab(tab_id);
    if hosted_tauri::record_hosted_scrollback_baseline(tab_id, &path, owner_id, generation, fg_fd) {
        return;
    }
    let _guard = SCROLLBACK_APPEND_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if SCROLLBACK_TOMBSTONES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(tab_id)
    {
        return;
    }

    let disk_total = current_monotonic_total_locked(&path);
    let active_pipe = ACTIVE_SCROLLBACK_PIPES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&path)
        .cloned();

    let mut baselines = GENERATION_SCROLLBACK_BASELINES.lock();
    let key = (path.clone(), generation.to_owned());

    let Some(pipe) = active_pipe else {
        // 无活跃 pipe（合成测试路径）：保持直接 Established 语义。
        let target_owner = owner_id.map(str::to_owned);
        baselines.retain(|(p, g), e| p != &path || (g == generation && e.owner_id == target_owner));
        if let Some(existing) = baselines.get(&key) {
            if matches!(existing.state, BaselineState::Established { .. }) {
                return;
            }
        }
        baselines.insert(
            key,
            GenerationBaselineEntry {
                owner_id: target_owner,
                state: BaselineState::Established { offset: disk_total },
            },
        );
        return;
    };

    if pipe.closed.load(Ordering::SeqCst) {
        return;
    }
    let Some(oid) = owner_id else {
        // 存在活跃会话 pipe 时绝不允许 owner_id=None 通配认领，fail-closed 直接跳过。
        return;
    };
    if pipe.owner_id != oid {
        // 过期会话观测绝不覆盖当前活跃会话的基线。
        return;
    }
    let effective_owner = Some(pipe.owner_id.clone());
    baselines.retain(|(p, g), e| p != &path || (g == generation && e.owner_id == effective_owner));

    let prev_state = baselines.get(&key).map(|e| e.state.clone());
    match prev_state {
        Some(BaselineState::Established { .. }) | Some(BaselineState::PendingFence { .. }) => {
            // Established 永不覆写；PendingFence 的 fence_bytes 绝不被后续 tick 推进。
            return;
        }
        _ => {}
    }

    // seqlock 快照：将内核未读检查夹在 seq1 / seq2 之间，任一变化均判 reader 忙并 fail-closed。
    let seq1 = pipe.reader_busy_seq.load(Ordering::SeqCst);
    let stall1 = pipe.stall_epoch.load(Ordering::SeqCst);
    let last_stall_enq = pipe.last_stall_enqueued_bytes.load(Ordering::SeqCst);
    let enqueued = pipe.enqueued_bytes.load(Ordering::SeqCst);
    let flushed = pipe.flushed_bytes.load(Ordering::SeqCst);
    let kernel_check = check_kernel_pty_drain(fg_fd);
    let stall2 = pipe.stall_epoch.load(Ordering::SeqCst);
    let seq2 = pipe.reader_busy_seq.load(Ordering::SeqCst);

    let reader_busy = (seq1 & 1) != 0 || (seq2 & 1) != 0 || seq1 != seq2;
    let stall_changed_now = stall1 != stall2;
    let stall_changed_since_prev = matches!(
        prev_state,
        Some(BaselineState::AwaitingDrain {
            observed_stall_epoch,
        }) if observed_stall_epoch != stall2
    );
    let below_stall_watermark = flushed < last_stall_enq;

    // reader 计数仅覆盖已经入队的字节。必须证明内核读缓冲已空，才能为当前代次建立基线。
    let next_state = if reader_busy
        || stall_changed_now
        || stall_changed_since_prev
        || below_stall_watermark
        || kernel_check != KernelDrainCheck::ConfirmedZero
    {
        BaselineState::AwaitingDrain {
            observed_stall_epoch: stall2,
        }
    } else if flushed < enqueued {
        BaselineState::PendingFence {
            fence_bytes: enqueued,
        }
    } else {
        BaselineState::Established { offset: disk_total }
    };

    baselines.insert(
        key,
        GenerationBaselineEntry {
            owner_id: effective_owner,
            state: next_state,
        },
    );
}

/// 仅当基线处于 `Established { offset }` 时返回 `Some(offset)`；`AwaitingDrain` /
/// `PendingFence` / 缺失一律返回 `None`（fail-closed）。
#[cfg(test)]
pub(crate) fn generation_scrollback_baseline(tab_id: &str, generation: &str) -> Option<u64> {
    if !kaya_core::history::io::is_valid_tab_id(tab_id)
        || !kaya_core::remote::peer_protocol::is_valid_peer_generation(generation)
    {
        return None;
    }
    let path = scrollback_path_for_tab(tab_id);
    match GENERATION_SCROLLBACK_BASELINES
        .lock()
        .get(&(path, generation.to_owned()))
    {
        Some(GenerationBaselineEntry {
            state: BaselineState::Established { offset },
            ..
        }) => Some(*offset),
        _ => None,
    }
}

/// 无条件清理某 tab 的全部代次基线（仅用于 tab 彻底关闭 / 删除日志）。
#[cfg(test)]
pub(crate) fn clear_generation_scrollback_baseline(tab_id: &str) {
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return;
    }
    let _guard = SCROLLBACK_APPEND_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let path = scrollback_path_for_tab(tab_id);
    GENERATION_SCROLLBACK_BASELINES
        .lock()
        .retain(|(p, _), _| p != &path);
}

/// 仅当基线的 `(owner_id, generation)` 与预期匹配时才清除基线，
/// 防止旧会话或旧实例异步退出时误删同 tab 新会话 / 新实例的基线。
pub(crate) fn clear_generation_scrollback_baseline_for_owner(
    tab_id: &str,
    expected_owner: Option<&str>,
    expected_generation: &str,
) {
    if !kaya_core::history::io::is_valid_tab_id(tab_id)
        || !kaya_core::remote::peer_protocol::is_valid_peer_generation(expected_generation)
    {
        return;
    }
    let path = scrollback_path_for_tab(tab_id);
    let norm = hosted_tauri::normalize_scrollback_key(&path);
    let _guard = SCROLLBACK_APPEND_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let has_active_pipe = ACTIVE_SCROLLBACK_PIPES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&path)
        || hosted_tauri::has_active_hosted_scrollback_norm(&norm);
    let mut baselines = GENERATION_SCROLLBACK_BASELINES.lock();
    let key = (path, expected_generation.to_owned());
    let should_remove = match (baselines.get(&key), expected_owner) {
        (Some(entry), Some(owner)) => entry.owner_id.as_deref() == Some(owner),
        (Some(entry), None) => entry.owner_id.is_none() || !has_active_pipe,
        (None, _) => false,
    };
    if should_remove {
        baselines.remove(&key);
    }
}

/// 会话关闭 / 启动超时退役路径：在 `SCROLLBACK_APPEND_LOCK` 内按 `owner_id` 精准退役
/// 活跃 pipe 与对应基线；仅当 `clear_unowned_baselines == true`（该 tab 无替换会话）时
/// 才一并清理无主合成基线。
pub(crate) fn retire_scrollback_session(
    tab_id: &str,
    owner_id: &str,
    clear_unowned_baselines: bool,
) {
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return;
    }
    let _guard = SCROLLBACK_APPEND_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let path = scrollback_path_for_tab(tab_id);
    {
        let mut pipes = ACTIVE_SCROLLBACK_PIPES
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let matches = pipes
            .get(&path)
            .is_some_and(|active| active.owner_id == owner_id);
        if matches {
            if let Some(removed) = pipes.remove(&path) {
                removed.closed.store(true, Ordering::SeqCst);
            }
        }
    }
    {
        let mut baselines = GENERATION_SCROLLBACK_BASELINES.lock();
        baselines.retain(|(p, _), entry| {
            if p != &path {
                return true;
            }
            match entry.owner_id.as_deref() {
                Some(entry_owner) => entry_owner != owner_id,
                None => !clear_unowned_baselines,
            }
        });
    }
}

/// 托管会话接管该 tab 时，在 `SCROLLBACK_APPEND_LOCK` 内退役并驱逐进程内滚动日志缓存与管道。
pub(super) fn evict_in_process_scrollback_for_tab(tab_id: &str) {
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return;
    }
    let _g = SCROLLBACK_APPEND_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let p = scrollback_path_for_tab(tab_id);
    SCROLLBACK_FILES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&p);
    SCROLLBACK_OFFSETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&p);
    if let Some(old) = ACTIVE_SCROLLBACK_PIPES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&p)
    {
        old.closed.store(true, Ordering::SeqCst);
    }
    GENERATION_SCROLLBACK_BASELINES
        .lock()
        .retain(|(k, _), _| k != &p);
}

/// v2.1.10 review R2(L-1):scrollback 句柄建立 —— 每个 (进程, log 路径)
/// 只跑一次:open + 0o600 权限检查/修正 + 读现有长度作 written 计数种子。
/// 原先这些检查随每个 chunk 的 open 重复执行,现在收敛到这里。
fn open_scrollback_file(path: &std::path::Path) -> Result<ScrollbackFile, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    // review 修复(privacy):scrollback 记录终端全量输出(含回显的
    // 命令行密码),创建时必须 0o600 —— macOS umask 022 默认给 0644,
    // 同机其它用户可读。参照 history/io.rs round-119 CRITICAL #1:
    // OpenOptionsExt::mode 在 open 时原子生效,无 TOCTOU 窗口。
    // 同时加 O_NOFOLLOW | O_CLOEXEC（Unix）与 FILE_FLAG_OPEN_REPARSE_POINT（Windows），
    // 防止符号链接 / junction 替换导致向任意文件追加日志。
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT：打开链接本身，由下方 metadata 拒绝。
        opts.custom_flags(0x0020_0000);
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("open({}) failed: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("fstat({}) failed: {e}", path.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(format!(
                "open({}) failed: scrollback path is a reparse point",
                path.display()
            ));
        }
    }
    if !meta.is_file() {
        return Err(format!(
            "open({}) failed: scrollback path is not a regular file",
            path.display()
        ));
    }
    // review 修复(privacy):OpenOptionsExt::mode 只作用于新建文件 ——
    // 旧版本已按 umask 写成 0644 的既有 log 需要顺手修正为 0o600。
    // 必须在首次 append 写入【之前】做:否则升级后的第一个 chunk 仍以
    // 旧宽权限落盘。fstat / fchmod 都用已打开的 fd,无额外路径解析
    // (也不受路径替换/symlink 竞争影响)。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o777 != 0o600 {
            let mut perms = meta.permissions();
            perms.set_mode(0o600);
            file.set_permissions(perms)
                .map_err(|e| format!("fchmod 0o600({}) failed: {e}", path.display()))?;
        }
    }
    let written = meta.len();
    let mut offsets = SCROLLBACK_OFFSETS.lock().unwrap_or_else(|e| e.into_inner());
    let state = if let Some(prev) = offsets.get(path).copied() {
        ScrollbackOffsetState {
            file_start_offset: prev.file_start_offset,
            monotonic_total: prev
                .monotonic_total
                .max(prev.file_start_offset.saturating_add(written)),
        }
    } else {
        ScrollbackOffsetState {
            file_start_offset: 0,
            monotonic_total: written,
        }
    };
    offsets.insert(path.to_path_buf(), state);
    Ok(ScrollbackFile {
        file,
        written,
        monotonic_total: state.monotonic_total,
        file_start_offset: state.file_start_offset,
    })
}

/// round-89: pure helper (no Tauri State) — append raw bytes to a
/// tab's scrollback log. Creates `~/.kaya/terminal/` if missing.
/// When the file is over SCROLLBACK_LOG_MAX_BYTES after the append,
/// truncate to the last SCROLLBACK_LOG_KEEP_BYTES (keep recent
/// content).
///
/// Exposed as `pub(crate)` so the dispatcher path in
/// `create_shell_session` (which appends each output chunk directly,
/// replacing the old per-chunk `append_scrollback` IPC command)
/// delegates to it; this keeps the file logic unit-testable without
/// an AppHandle.
///
/// round-114 (P0-D): drop the per-chunk `file.flush()`. The flush
/// syscall is fsync-equivalent for the file data — under sustained
/// scrollback writes (`cat large.log` → ~256 chunks/sec × N tabs)
/// this blocked the Tauri IPC thread on APFS / iCloud-synced disks
/// for 0.5–2ms per chunk. We rely on the OS's lazy page-cache flush
/// for durability — the trade-off is that a hard app crash within
/// a few seconds of the last append can lose up to one OS page (4 KiB)
/// of scrollback. Scrollback is a UX feature, not a correctness one,
/// so the trade-off is accepted.
///
/// round-114 (P1-8): rotation coalesce. Without the guard below, a
/// burst of N appends that all push the file past the cap spawned N
/// concurrent rotation threads — each reading 7.5MB and writing back.
/// The `ROTATING` set deduplicates: while a rotation is in-flight for
/// a path, additional appends that would trigger another one skip the
/// spawn. The trailing chunks see a smaller file (because the
/// in-flight rotation truncated to KEEP_BYTES), so the cap check at
/// the bottom of this function naturally schedules a follow-up.
#[cfg(test)]
pub(crate) fn append_scrollback_impl(tab_id: &str, data: &[u8]) -> Result<(), String> {
    // Path-traversal gate: tab_id crosses a public IPC surface and is
    // interpolated into the log path by `scrollback_path_for_tab`.
    // Same validator as `kaya_core::history::io` (history files) and
    // `install_session_zshrc` (round-82) — reject anything outside
    // ^[A-Za-z0-9_-]{1,64}$ before touching the filesystem.
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return Err(format!(
            "append_scrollback: invalid tab_id {tab_id:?} (must match ^[A-Za-z0-9_-]{{1,64}}$)"
        ));
    }

    // 整段 tombstone 检查 + 写盘 + 偏移推进在 SCROLLBACK_APPEND_LOCK 下原子完成，
    // 与 delete_scrollback_impl / rotate_scrollback_log / scrollback_monotonic_offset /
    // read_scrollback_after_baseline 严格串行，彻底闭合基线读写与轮转间的交错窗口。
    let (path, over_cap) = {
        let _guard = SCROLLBACK_APPEND_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Tombstone 检查(review round-1):tab 已关闭时迟到 append 直接
        // 丢弃,不 recreate 已删除的 log 文件。
        if SCROLLBACK_TOMBSTONES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(tab_id)
        {
            return Ok(());
        }

        let path = scrollback_path_for_tab(tab_id);
        if let Some(parent) = path.parent() {
            ensure_scrollback_dir(parent)?;
        }
        // v2.1.10 review R2(L-1):per-tab 缓存 File 句柄 + 自维护 written 计数。
        // 原来每个 chunk 一次 append 做 open+fstat(权限)+write+close+
        // fs::metadata(长度)共 5 个 syscall;现在句柄建立时一次性做
        // open+权限检查/修正+长度种子,稳态每 chunk 只剩 write(2) 一个
        // syscall。句柄是 O_APPEND,rotation 的原位截断写回保持同一 inode,
        // 不影响后续 append 落点(总是 EOF)。
        // round-114 (P0-D): deliberately NOT calling `file.flush()`
        // here. See the doc-comment block above.
        let (_, over_cap) = write_scrollback_bytes_locked(&path, data)?;
        (path, over_cap)
    };
    // Rotation check — only when significantly over cap (amortized
    // cost; reads + rewrites the whole file but only fires when the
    // cap is breached, which is rare).
    //
    // round-114 (P1-8): deduplicate concurrent rotations of the
    // same file via the module-level `ROTATING` set.
    //
    // v2.1.10 R2:cap 判定用自维护 written 计数替代每 chunk 的
    // fs::metadata。计数只会【高估】(文件被外部截短时触发一次"多余"
    // rotation,rotation 读真实文件自我纠正 —— 见 rotate_scrollback_log
    // 的计数重置),不会低估到丢 cap,fail-safe 方向正确。
    if over_cap {
        schedule_rotation(path);
    }
    Ok(())
}

/// round-114 (P1-8): set of scrollback paths that currently have an
/// in-flight rotation thread. While a path is in this set, additional
/// appends skip re-spawning (they'll see a smaller file post-rotation
/// and naturally schedule a follow-up if still over cap).
///
/// `LazyLock` is used because `HashSet::new()` is not `const`; the
/// underlying mutex is initialized on first call to `schedule_rotation`.
static ROTATING: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

#[cfg(test)]
pub(crate) fn wait_for_scrollback_rotation_idle(timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if ROTATING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// round-114 (P1-8) panic-safety: RAII guard that removes `path` from
/// the `ROTATING` set on `Drop`. Without this, a panic inside
/// `rotate_scrollback_log` (e.g., the `&bytes[keep_from as usize..]`
/// slice panics if the file shrinks between `metadata()` and
/// `read()`) leaves the path in `ROTATING` forever, blocking all
/// future rotations for that tab and letting the scrollback grow
/// unbounded past `SCROLLBACK_LOG_MAX_BYTES` until app restart.
///
/// Recovering from a poisoned `ROTATING` mutex (another thread
/// panicked while holding it) is similarly important — we use
/// `unwrap_or_else(|e| e.into_inner())` to clear the poison and
/// proceed rather than crashing the IPC thread.
struct RotatingGuard(std::path::PathBuf);

impl Drop for RotatingGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = ROTATING.lock() {
            set.remove(&self.0);
        } else {
            // Mutex was poisoned by a previous panic. Clear it so
            // future rotations aren't blocked forever.
            let mut set = ROTATING.lock().unwrap_or_else(|e| e.into_inner());
            set.remove(&self.0);
        }
    }
}

fn schedule_rotation(path: std::path::PathBuf) {
    let should_spawn = {
        let mut set = ROTATING.lock().unwrap_or_else(|e| e.into_inner());
        set.insert(path.clone())
    };
    if !should_spawn {
        return; // another rotation is already in flight for this path
    }
    let guard = RotatingGuard(path.clone());
    std::thread::spawn(move || {
        rotate_scrollback_log(&path);
        // Explicit drop to make the release order obvious; also
        // runs if the closure panics, since the guard is moved
        // into the thread's stack frame.
        drop(guard);
    });
}

/// Round-91 (PTY H4): rotation 拆出来的 helper。在 background thread
/// 里跑,不阻塞 Tauri IPC。失败 silent(rotation 是 best-effort,
/// append path 不应该因为 rotation 失败而失败)。日志只在 DEV mode
/// 打。
///
/// 整段轮转（墓碑检查 + O_NOFOLLOW 打开 + fstat + seek 尾读 + 同 inode 原位写回与
/// 截断 + 精确字节算术更新偏移）原子运行在 `SCROLLBACK_APPEND_LOCK` 内，杜绝轮转与
/// 并发 append / baseline 记录交错导致的旧日志越界泄露或新日志丢失。
fn rotate_scrollback_log(path: &std::path::Path) {
    use std::io::{Seek, Write};

    let _guard = SCROLLBACK_APPEND_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tab_id = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tombstoned = SCROLLBACK_TOMBSTONES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&tab_id);
    if tombstoned {
        return; // tab 已关闭 —— 放弃这次 rotation,不重建
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT：打开链接本身，由下方 metadata 拒绝。
        opts.custom_flags(0x0020_0000);
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // 文件已被外部删除:驱逐缓存句柄,避免后续 append 持续写已 unlink 的孤儿 fd。
            SCROLLBACK_FILES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(path);
            return;
        }
        Err(e) => {
            if cfg!(debug_assertions) {
                eprintln!("[YH-PTY] round-91: rotation open failed: {e}");
            }
            return;
        }
    };

    let meta = match file.metadata() {
        Ok(m) => m,
        Err(e) => {
            if cfg!(debug_assertions) {
                eprintln!("[YH-PTY] round-91: rotation fstat failed: {e}");
            }
            return;
        }
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return;
        }
    }
    if !meta.is_file() {
        return;
    }
    let disk_len = meta.len();
    if disk_len <= SCROLLBACK_LOG_KEEP_BYTES {
        // 文件已在 KEEP 线以内:同步缓存 written 计数避免重复调度空转。
        if let Some(sf) = SCROLLBACK_FILES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(path)
        {
            sf.written = disk_len;
        }
        return;
    }

    let discard = disk_len - SCROLLBACK_LOG_KEEP_BYTES;
    if let Err(e) = file.seek(std::io::SeekFrom::Start(discard)) {
        if cfg!(debug_assertions) {
            eprintln!("[YH-PTY] round-91: rotation seek tail failed: {e}");
        }
        return;
    }
    let mut kept = vec![0u8; SCROLLBACK_LOG_KEEP_BYTES as usize];
    if let Err(e) = file.read_exact(&mut kept) {
        if cfg!(debug_assertions) {
            eprintln!("[YH-PTY] round-91: rotation read tail failed: {e}");
        }
        return;
    }

    // 原位覆写并截断同一已打开 fd，保持 inode 不变，使 SCROLLBACK_FILES 缓存的 O_APPEND fd 继续有效。
    if let Err(e) = file
        .seek(std::io::SeekFrom::Start(0))
        .and_then(|_| file.write_all(&kept))
        .and_then(|()| file.set_len(kept.len() as u64))
    {
        if cfg!(debug_assertions) {
            eprintln!("[YH-PTY] round-91: rotation in-place write failed: {e}");
        }
        return;
    }

    let kept_len = kept.len() as u64;
    let mut files = SCROLLBACK_FILES.lock().unwrap_or_else(|e| e.into_inner());
    let mut offsets = SCROLLBACK_OFFSETS.lock().unwrap_or_else(|e| e.into_inner());
    let next_state = if let Some(sf) = files.get_mut(path) {
        let prev_file_start_offset = sf.file_start_offset;
        let prev_monotonic_total = sf.monotonic_total;
        let old_end = prev_file_start_offset.saturating_add(disk_len);
        let next_file_start = prev_file_start_offset.saturating_add(discard);
        let next_monotonic = prev_monotonic_total.max(old_end);
        sf.written = kept_len;
        sf.file_start_offset = next_file_start;
        sf.monotonic_total = next_monotonic;
        ScrollbackOffsetState {
            file_start_offset: next_file_start,
            monotonic_total: next_monotonic,
        }
    } else {
        let prev = offsets.get(path).copied().unwrap_or(ScrollbackOffsetState {
            file_start_offset: 0,
            monotonic_total: disk_len,
        });
        let old_end = prev.file_start_offset.saturating_add(disk_len);
        let next_file_start = prev.file_start_offset.saturating_add(discard);
        let next_monotonic = prev.monotonic_total.max(old_end);
        ScrollbackOffsetState {
            file_start_offset: next_file_start,
            monotonic_total: next_monotonic,
        }
    };
    offsets.insert(path.to_path_buf(), next_state);
}

/// round-139: serializes scrollback appends against each other and
/// against delete. History: appends used to arrive via a SYNC
/// `append_scrollback` command — Tauri runs sync commands on the MAIN
/// thread, so every PTY output chunk (the frontend appended one per
/// chunk) cost the main thread an open(2) + write(2) + metadata
/// syscall. Under streaming full-repaint TUIs (e.g. Reasonix) that
/// storm starved the then-sync `write_to_shell` keystroke command,
/// delaying echo by tens to hundreds of ms — the user-visible symptom
/// was the cursor jumping left/right and typed characters appearing
/// "out of order" (late echo replayed against the TUI's per-frame
/// input-box repaints).
///
/// Current shape: appends run on each session's DISPATCHER thread
/// (the frontend no longer round-trips chunks; the per-chunk command
/// was first made async in round-139, then removed entirely when the
/// append moved into `create_shell_session`'s dispatcher closure).
/// Dispatcher threads of different tabs run concurrently, and
/// `delete_scrollback_impl` runs on the main thread, so this global
/// mutex keeps each tab's append sequence from interleaving
/// mid-`write_all` and (review round-2) closes the tombstone TOCTOU
/// against delete. A rare swap between two back-to-back chunks only
/// affects the on-disk replay log, never the live terminal.
static SCROLLBACK_APPEND_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// review round-1:tombstone 防孤儿文件。`delete_scrollback`(sync,主
/// 线程)与 dispatcher 线程上尚未执行的 append 竞争时,append 在
/// delete 之后执行会把已关闭 tab 的 log 文件 recreate 出来 —— 孤儿
/// 文件,重启后不再被读但永久残留磁盘。delete 时把 tab_id 记入墓碑,
/// append 入口跳过。进程内存态,重启即清:持久化 tab 在下次启动复用
/// 同一 tabId 不受影响。新 tab 恒为一次性 UUID,墓碑永不误伤活
/// tab;体量随 close 次数增长(每条约 60 字节,万次级 close 也只
/// ~600KB),实际可忽略。
///
/// ⚠️ 墓碑 insert 与文件 remove 必须在 SCROLLBACK_APPEND_LOCK 下
/// 执行(见 delete_scrollback_impl)—— 否则 append 的 contains 检查
/// 与 delete 之间存在 TOCTOU(review round-2)。
static SCROLLBACK_TOMBSTONES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// round-89: pure helper — delete a tab's scrollback log. Idempotent:
/// missing file is not an error. Called when the user closes the
/// tab (closeTab in frontend → deleteScrollback invoke).
pub(crate) fn delete_scrollback_impl(tab_id: &str) -> Result<(), String> {
    // Path-traversal gate — same validator as append/prepare (see
    // append_scrollback_impl). Runs BEFORE the tombstone insert so an
    // invalid id neither touches the filesystem nor poisons the
    // tombstone set.
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return Err(format!(
            "delete_scrollback: invalid tab_id {tab_id:?} (must match ^[A-Za-z0-9_-]{{1,64}}$)"
        ));
    }
    let path = scrollback_path_for_tab(tab_id);
    let (unlink_local, _hosted_gate) = hosted_tauri::begin_delete_hosted_scrollback(&path)?;
    // review round-2:与 append 共用同一把 SCROLLBACK_APPEND_LOCK,消除
    // 「append 检查墓碑(不存在)→ delete 立碑+删文件 → append 继续
    // create」的 TOCTOU 交错。锁序单向(APPEND → TOMBSTONES),无死锁。
    // delete 是每 tab 一次的低频操作;持锁方除 append 的一次
    // open+write(亚毫秒)外还有 rotation 的 ~7.5MB fs::write
    // (round-3,数十~数百 ms,需 >10MB 文件 + rotation in-flight +
    // 恰好此刻 closeTab 三重叠加)—— 可接受,不会重现 round-139 的
    // per-chunk 主线程饥饿。
    let _guard = SCROLLBACK_APPEND_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // 先立墓碑再删文件(review round-1):任何在本调用之后执行的
    // 迟到 append 都被墓碑拦下,不会 recreate 孤儿文件。
    SCROLLBACK_TOMBSTONES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(tab_id.to_string());
    // v2.1.10 review R2(L-1):先驱逐缓存句柄再删文件 —— Windows 上持有
    // 打开句柄时 remove_file 会 ACCESS_DENIED;unix 上不驱逐则后续(墓碑
    // 生效前的)append 会继续写已 unlink 的 fd,计数也失去意义。
    SCROLLBACK_FILES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&path);
    SCROLLBACK_OFFSETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&path);
    // 在同一 SCROLLBACK_APPEND_LOCK 内按锁序清理活跃 pipe 与代次基线，杜绝删盘后窗口竞态。
    if let Some(old_pipe) = ACTIVE_SCROLLBACK_PIPES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&path)
    {
        old_pipe.closed.store(true, Ordering::SeqCst);
    }
    GENERATION_SCROLLBACK_BASELINES
        .lock()
        .retain(|(p, _), _| p != &path);
    if !unlink_local {
        return Ok(());
    }
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove_file({}) failed: {e}", path.display())),
    }
}

/// 返回指定 tab 当前滚动日志的单调累计写入字节偏移。
#[cfg(test)]
pub(crate) fn scrollback_monotonic_offset(tab_id: &str) -> u64 {
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return 0;
    }
    let _guard = SCROLLBACK_APPEND_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if SCROLLBACK_TOMBSTONES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(tab_id)
    {
        return 0;
    }
    let path = scrollback_path_for_tab(tab_id);
    current_monotonic_total_locked(&path)
}

/// 在已持有 `SCROLLBACK_APPEND_LOCK` 时读取指定路径在 `baseline` 之后的新增字节。
fn read_scrollback_after_offset_locked(
    path: &std::path::Path,
    baseline: u64,
    max_raw_bytes: usize,
) -> Result<(String, bool), String> {
    use std::io::Seek;

    let file_start_offset = {
        let files = SCROLLBACK_FILES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sf) = files.get(path) {
            sf.file_start_offset
        } else {
            SCROLLBACK_OFFSETS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(path)
                .map(|s| s.file_start_offset)
                .unwrap_or(0)
        }
    };

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT：打开链接本身，由下方 metadata 拒绝。
        opts.custom_flags(0x0020_0000);
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((String::new(), false));
        }
        Err(e) => return Err(format!("open({}) failed: {e}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("fstat({}) failed: {e}", path.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err("scrollback path is a reparse point".into());
        }
    }
    if !meta.is_file() {
        return Err("scrollback path is not a regular file".into());
    }
    let disk_len = meta.len();
    let in_file_start = baseline.saturating_sub(file_start_offset);
    if in_file_start >= disk_len {
        return Ok((String::new(), false));
    }
    let available = disk_len - in_file_start;
    let cap = (max_raw_bytes.max(1)) as u64;
    let read_from = if available > cap {
        disk_len - cap
    } else {
        in_file_start
    };
    let rotated_after_baseline = file_start_offset > baseline;
    let truncated = rotated_after_baseline || read_from > in_file_start;
    file.seek(std::io::SeekFrom::Start(read_from))
        .map_err(|e| format!("seek({}) failed: {e}", path.display()))?;
    let mut buf = Vec::with_capacity((disk_len - read_from).min(cap) as usize);
    file.read_to_end(&mut buf)
        .map_err(|e| format!("read({}) failed: {e}", path.display()))?;
    let slice = if truncated {
        let mut skip = 0;
        while skip < buf.len() && skip < 3 && (buf[skip] & 0b1100_0000) == 0b1000_0000 {
            skip += 1;
        }
        &buf[skip..]
    } else {
        &buf[..]
    };
    Ok((String::from_utf8_lossy(slice).into_owned(), truncated))
}

/// 在 `SCROLLBACK_APPEND_LOCK` 内原子校验墓碑、活跃会话归属、`Established` 基线并读取
/// 基线之后的滚动日志尾部，供远程 `PeerReadOp::Report` 使用。
pub(crate) fn read_scrollback_for_generation(
    tab_id: &str,
    expected_owner: Option<&str>,
    generation: &str,
    max_raw_bytes: usize,
) -> Result<GenerationScrollbackRead, String> {
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return Err(format!("read_scrollback: invalid tab_id {tab_id:?}"));
    }
    if !kaya_core::remote::peer_protocol::is_valid_peer_generation(generation) {
        return Ok(GenerationScrollbackRead::NoBaseline);
    }
    let path = scrollback_path_for_tab(tab_id);
    if let Some(res) = hosted_tauri::read_hosted_scrollback_for_generation(
        tab_id,
        &path,
        expected_owner,
        generation,
        max_raw_bytes,
    ) {
        return res;
    }
    let _guard = SCROLLBACK_APPEND_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if SCROLLBACK_TOMBSTONES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(tab_id)
    {
        return Ok(GenerationScrollbackRead::NoBaseline);
    }
    let active_pipe = ACTIVE_SCROLLBACK_PIPES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&path)
        .cloned();
    if let Some(ref pipe) = active_pipe {
        if pipe.closed.load(Ordering::SeqCst) {
            return Ok(GenerationScrollbackRead::NoBaseline);
        }
        if let Some(oid) = expected_owner {
            if pipe.owner_id != oid {
                return Ok(GenerationScrollbackRead::NoBaseline);
            }
        }
    }
    let has_active_pipe = active_pipe.is_some();
    let baseline_offset = {
        let baselines = GENERATION_SCROLLBACK_BASELINES.lock();
        match baselines.get(&(path.clone(), generation.to_owned())) {
            Some(GenerationBaselineEntry {
                owner_id,
                state: BaselineState::Established { offset },
            }) => {
                let owner_ok = match expected_owner {
                    Some(oid) => {
                        owner_id.as_deref() == Some(oid) || (owner_id.is_none() && !has_active_pipe)
                    }
                    None => true,
                };
                if owner_ok {
                    Some(*offset)
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    let Some(offset) = baseline_offset else {
        return Ok(GenerationScrollbackRead::NoBaseline);
    };
    let (raw, truncated) = read_scrollback_after_offset_locked(&path, offset, max_raw_bytes)?;
    Ok(GenerationScrollbackRead::Content { raw, truncated })
}

/// 严格按 `(pane_id, generation)` 首次观测时的 `baseline_offset` 之后的新增字节读取滚动日志。
/// 缺失基线（`None`）或基线后无新增字节时 fail-closed 返回空文本与 `truncated = false`。
#[cfg(test)]
pub(crate) fn read_scrollback_after_baseline(
    tab_id: &str,
    baseline_offset: Option<u64>,
    max_raw_bytes: usize,
) -> Result<(String, bool), String> {
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return Err(format!("read_scrollback: invalid tab_id {tab_id:?}"));
    }
    let Some(baseline) = baseline_offset else {
        return Ok((String::new(), false));
    };
    let _guard = SCROLLBACK_APPEND_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if SCROLLBACK_TOMBSTONES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(tab_id)
    {
        return Ok((String::new(), false));
    }
    let path = scrollback_path_for_tab(tab_id);
    read_scrollback_after_offset_locked(&path, baseline, max_raw_bytes)
}

#[derive(Deserialize)]
pub struct DeleteScrollbackArgs {
    pub tab_id: String,
}

#[tauri::command]
pub async fn delete_scrollback(args: DeleteScrollbackArgs) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || delete_scrollback_impl(&args.tab_id))
        .await
        .map_err(|e| format!("delete_scrollback join error: {e}"))?
}

/// Settings → 终端 → "保留终端滚动历史" toggle. Scrollback appends run
/// on each session's dispatcher thread (see `create_shell_session`);
/// this flips the per-session flag for all LIVE sessions so a
/// mid-session toggle takes effect immediately — the old frontend
/// per-chunk append consulted the store per chunk, same immediacy.
/// New sessions take their initial value from
/// `CreateSessionArgs.scrollback_persistence`.
#[tauri::command]
pub fn set_scrollback_persistence(state: State<'_, PtyState>, enabled: bool) -> Result<(), String> {
    {
        let sessions = state.sessions.lock();
        for entry in sessions.iter().filter(|e| e.hosted_pane_id.is_none()) {
            entry.scrollback_enabled.store(enabled, Ordering::SeqCst);
        }
    }
    state.hosted().set_scrollback_persistence_all(enabled);
    Ok(())
}

/// Task 6:`shell_output_ack` 的一条 contiguous 范围(wire 形态)。
/// 所有数值均为十进制字符串 —— 前端不换算、不 clamp,原样透传,
/// 解析失败即结构性 malformed(Err,零释放)。
#[derive(Deserialize)]
pub struct ShellOutputAckRangeWire {
    pub start_seq: String,
    pub end_seq: String,
    pub raw_bytes: String,
}

/// Task 6:`shell_output_ack` inner args(snake_case serde 字段名原样)。
#[derive(Deserialize)]
pub struct ShellOutputAckArgs {
    pub session_id: String,
    pub consumer_id: String,
    pub ranges: Vec<ShellOutputAckRangeWire>,
}

/// ACK wire 解析的固定短码。这些值会随 IPC 错误回到调用方,因此
/// **只回固定短码**,不回显本机调用方传入的 seq / 字节数字符串
/// (零内容诊断惯例)。
const ACK_MALFORMED_START_SEQ: &str = "ack_malformed_start_seq";
const ACK_MALFORMED_END_SEQ: &str = "ack_malformed_end_seq";
const ACK_MALFORMED_RAW_BYTES: &str = "ack_malformed_raw_bytes";

fn parse_ack_ranges_wire(
    ranges: &[ShellOutputAckRangeWire],
) -> Result<Vec<kaya_core::pty::parser_credit::AckRange>, String> {
    ranges
        .iter()
        .map(|r| {
            let start_seq = r
                .start_seq
                .parse::<u64>()
                .map_err(|_| ACK_MALFORMED_START_SEQ.to_string())?;
            let end_seq = r
                .end_seq
                .parse::<u64>()
                .map_err(|_| ACK_MALFORMED_END_SEQ.to_string())?;
            let raw_bytes = r
                .raw_bytes
                .parse::<u64>()
                .map_err(|_| ACK_MALFORMED_RAW_BYTES.to_string())?;
            Ok(kaya_core::pty::parser_credit::AckRange {
                start_seq,
                end_seq,
                raw_bytes,
            })
        })
        .collect()
}

/// Task 6(2026-11-12):前端 parser 按精确范围归还 PTY 输出信用。
///
/// 语义(权威台账在 PtyState.parser_ledger,整单原子):
/// - consumer 不匹配 / duplicate / stale / 未知会话 / **seq 不在账 /
///   partially present** → `Ok` **零释放**(重连竞争的正常形态,不是
///   错误:旧 consumer 的迟到 ACK、reset 已归还的 seq、以及范围内的
///   一帧已被别的 ACK 先归还,都在这一类);
/// - 结构性 malformed → `Err`,同样整单零释放(可见诊断;固定短码,
///   不回显调用方传入的数值),两类来源:
///   - wire 解析(`parse_ack_ranges_wire`):`ack_malformed_start_seq` /
///     `ack_malformed_end_seq` / `ack_malformed_raw_bytes`;
///   - 台账校验(`parser_credit`):`start_seq == 0`、`end < start`、
///     单 range 超 `ACK_RANGE_MAX_FRAMES` 帧、整单 range 条数 / 总帧数
///     超每会话帧预算、字节和不符;
/// - 全部校验通过才释放对应信用并唤醒等待的 dispatcher。
///
/// 「seq 不在账」的错误边界在 `parser_credit::ParserCreditLedger::ack`:
/// 存在性首缺即返回 `Ok(AckReceipt::zero())`,只有形状 / 字节和不符
/// 才是 `Err`。前端命中结构性短码后按精确 session 失败关闭(见
/// `src/lib/terminalTabs.ts` 的 `PARSER_ACK_STRUCTURAL_CODES`)。
#[tauri::command]
pub fn shell_output_ack(
    state: State<'_, PtyState>,
    args: ShellOutputAckArgs,
) -> Result<(), String> {
    let ranges = parse_ack_ranges_wire(&args.ranges)?;
    let receipt = state
        .parser_ledger
        .ack(&args.session_id, &args.consumer_id, &ranges)?;
    if receipt.released_frames > 0 || receipt.released_bytes > 0 {
        state.hosted().note_credit_released(
            &args.session_id,
            receipt.released_frames,
            receipt.released_bytes,
        );
    }
    state.hosted().notify_gui_consumer_ready(&args.session_id);
    Ok(())
}

#[derive(Serialize)]
pub struct ShellOutputResetReceipt {
    /// reset 持锁时已分配的最大 seq;未知会话为 null(前端本地 lease 全清)。
    pub reset_watermark: Option<String>,
}

/// Task 6(2026-11-12):consumer 重载/首帧认领。整会话清账(信用恰好
/// 归还一次)、设定当前 consumer、唤醒等待者;seq 永不复位。同
/// consumer 重复调用幂等;新 consumer 使旧 consumer 的 ACK 失配。
/// 返回持锁清账水位,前端据此保留 reset 后新帧的 lease;未知会话
/// 返回 null watermark,幂等清理前端本地状态。
#[tauri::command]
pub fn shell_output_reset(
    state: State<'_, PtyState>,
    args: ShellOutputResetArgs,
) -> Result<ShellOutputResetReceipt, String> {
    let outcome = state
        .parser_ledger
        .reset(&args.session_id, &args.consumer_id);
    let reset_watermark = match outcome {
        kaya_core::pty::parser_credit::ResetOutcome::Released {
            bytes,
            frames,
            through_seq,
        } => {
            if frames > 0 || bytes > 0 {
                state
                    .hosted()
                    .note_credit_released(&args.session_id, frames, bytes);
            }
            state.hosted().notify_gui_consumer_ready(&args.session_id);
            Some(through_seq.to_string())
        }
        kaya_core::pty::parser_credit::ResetOutcome::UnknownSession => None,
    };
    Ok(ShellOutputResetReceipt { reset_watermark })
}

/// Task 6:`shell_output_reset` inner args(snake_case serde 字段名原样)。
#[derive(Deserialize)]
pub struct ShellOutputResetArgs {
    pub session_id: String,
    pub consumer_id: String,
}

/// Payload emitted on the `shell:output` event for every chunk /
/// EOF. The frontend xterm listens to it (raw bytes re-rendered into
/// the terminal) and the LLM observer is gone — LLM moved to
/// independent subprocess execution in `kaya_core::llm::tools::
/// run_shell`, so the only consumer is xterm.
///
/// Round-105: `data` carries raw PTY bytes (not a lossy-decoded
/// `String`). A 4096-byte PTY read can split a multi-byte UTF-8
/// sequence (Claude Code's box-drawing banner, CJK glyphs, etc.)
/// across the chunk boundary; the previous `String::from_utf8_lossy`
/// on each chunk turned the first part of the split into U+FFFD and
/// made the original codepoint unrecoverable downstream. xterm.js's
/// own `Utf8ToUtf32` decoder keeps an `interim` buffer for split
/// multi-byte sequences, so handing it raw bytes is the right shape.
///
/// M-perf-1(v2.1.10 review 修复):`data` 的 wire 形态从 `Vec<u8>`
/// (Tauri 事件走 JSON 序列化,`Vec<u8>` 变成数字数组,热路径 ~3.5x
/// 膨胀;单个合帧事件可达 ~1MB JSON 文本,WebView 主线程
/// 「JSON.parse 10 万级数字 → 逐元素转 Uint8Array」两次拷贝,每事件
/// 约 5–15ms)改为 base64 字符串(膨胀降到 1.33x,JSON.parse 开销
/// 大幅降低)。不选 Tauri ipc Channel(二进制零拷贝)的取舍:改动面
/// 最小 —— emit 点 / 前端消费点 / e2e shim 三处同改即可,Channel 要
/// 重写 listen 订阅模型,收益/风险比不划算。
#[derive(Serialize, Clone)]
struct ShellOutputPayload {
    session_id: String,
    /// "stdout" | "error" | "eof" | "agy_query"
    kind: String,
    /// base64 编码的原始 PTY 字节(见上方 M-perf-1 注释)。
    data: String,
    /// Task 6(parser credit):data 帧的每会话单调序号与原始字节数,
    /// 均为十进制字符串;EOF/control 帧两字段缺席(无数据信用)。
    /// 前端 parser 完成(onParsed)后经 `shell_output_ack` 按精确范围
    /// 归还;详见 kaya-core `pty::parser_credit`。
    #[serde(skip_serializing_if = "Option::is_none")]
    seq: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_bytes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agy_query: Option<AgyQueryIdentity>,
}

/// Round-91 (PTY C1+C3): Tauri-side wrapper around a [`PtySession`]
/// that tracks the per-session resources needing cleanup at
/// `close_shell_session`:
///   - `zdotdir`: round-82 写入的 per-session `/tmp/kaya-<uuid>/`
///     目录,close 时必须 `remove_dir_all`(否则 leak 到 macOS reboot)
///   - `child`: round-7+ portable-pty `Box<dyn Child + Send>`,close
///     时显式 `child.kill()`(让 SIGHUP-resistant 子进程也能终止)
///   - `session`: kaya-core 的 `PtySession`(master + writer + alive)
///   - `scrollback_enabled`: per-session scrollback-persistence flag
///     (Settings toggle), shared with the dispatcher thread's append
///     path; `set_scrollback_persistence` flips it for live sessions
///
/// 这层 wrapper 不动 kaya-core 里的 PtySession(那是 Tauri-free 的数据
/// shape,kaya-cli 也用),只把 Tauri 侧的 cleanup 责任留在这里。
#[path = "pty_tauri/agent_launch.rs"]
pub(crate) mod agent_launch;
use agent_launch::AgentLaunchIdentity;
#[path = "pty_tauri/agy_resume.rs"]
mod agy_resume;
#[path = "pty_tauri/agy_status.rs"]
pub(crate) mod agy_status;
#[path = "pty_tauri/hosted.rs"]
pub(crate) mod hosted;
#[path = "pty_tauri/hosted_attach.rs"]
pub(crate) mod hosted_attach;
#[cfg(unix)]
#[path = "pty_tauri/hosted_create.rs"]
pub(crate) mod hosted_create;
#[path = "pty_tauri/hosted_credit.rs"]
pub(crate) mod hosted_credit;
#[path = "pty_tauri/hosted_events.rs"]
pub(crate) mod hosted_events;
#[cfg(unix)]
#[path = "pty_tauri/hosted_lifecycle.rs"]
pub(crate) mod hosted_lifecycle;
#[cfg(unix)]
#[path = "pty_tauri/hosted_reattach.rs"]
pub(crate) mod hosted_reattach;
#[cfg(unix)]
#[path = "pty_tauri/hosted_reconcile.rs"]
pub(crate) mod hosted_reconcile;
#[path = "pty_tauri/hosted_scrollback.rs"]
pub(crate) mod hosted_scrollback;
#[path = "pty_tauri/hosted_snapshot.rs"]
pub(crate) mod hosted_snapshot;
#[path = "pty_tauri/hosted_tauri.rs"]
pub(crate) mod hosted_tauri;
#[path = "pty_tauri/hosted_ui.rs"]
pub(crate) mod hosted_ui;

struct PtyEntry {
    launch: Option<agent_launch::LaunchRecord>,
    session: PtySession,
    agy_display: Arc<Mutex<AgyDisplay>>,
    /// Task 2 (2026-08-09, terminal_read): 保存 CreateSessionArgs.tab_id,
    /// close_shell_session / EOF 按 session_id 触发时用它回查并删除
    /// TerminalHistoryStore 里的条目。None = legacy 会话(不进 LLM 视野)。
    tab_id: Option<String>,
    /// Dispatcher 线程的 scrollback append 每个 chunk 都读这个 flag;
    /// 初始值来自 CreateSessionArgs.scrollback_persistence(前端在
    /// create 时快照 store 值),之后由 set_scrollback_persistence
    /// 命令随用户 toggle 翻转。
    scrollback_enabled: Arc<AtomicBool>,
    /// `Option` 是因为 child kill 一次后置 None 防 double-kill(从 Mutex
    /// 拿走的 box dyn Child 没 Clone,只能 move 一次)。
    child: Mutex<Option<Box<dyn portable_pty::Child + Send>>>,
    /// round-82 写的 per-session ZDOTDIR(`/tmp/kaya-<uuid>/.zshrc`
    /// 所在的目录)。None 表示旧版本 client(没走 round-82 路径,
    /// 不需要清)。Mutex 包裹是 close_shell_session 路径想 drop
    /// 整个 entry 的时候已经 move 走了,需要 take() 出来。
    /// Windows 移植 Phase 2:PowerShell 会话时承载同一 temp 目录
    /// (`<temp>/kaya-<uuid>/init.ps1` 所在),清理路径不变。
    zdotdir: Mutex<Option<std::path::PathBuf>>,
    /// **per-pane 写入域**(2026-10-30,Task 4 fix round 1):同一个 pane 的
    /// 所有写路径(用户终端输入 / chat 转发 / 运行时配置 / LLM
    /// terminal_write)共享**同一个**域 —— 交叉写会让运行时配置的 picker
    /// 导航与提交之间被插进半截命令。
    ///
    /// 与 `TerminalWriterStore` 里的 `WriterEntry.domain` 是同一个
    /// `Arc`(会话创建时一起建,见 `make_writer_entry`)。
    domain: std::sync::Arc<kaya_core::pty::PaneWriteDomain>,
    hosted_shell_pid: Option<u32>,
    hosted_pane_id: Option<String>,
    #[cfg(unix)]
    hosted_fg_fd: Option<kaya_core::pty::FgDetectFd>,
}

/// WriterEntry 构造(cfg 分流,2026-08-26 Windows 前台识别)。
/// unix:dup master fd 供 tcgetpgrp 前台进程探测;dup 失败 → None
/// (该 tab 不进 LLM 写入视野)。
#[cfg(unix)]
fn make_writer_entry(e: &PtyEntry) -> Option<kaya_core::pty::WriterEntry> {
    let fg_fd = if e.hosted_pane_id.is_some() {
        e.hosted_fg_fd
            .as_ref()
            .and_then(kaya_core::pty::FgDetectFd::try_clone)
    } else {
        let shell_pid = e.child.lock().as_ref().and_then(|child| child.process_id());
        kaya_core::pty::dup_master_fd_for_shell(e.session.master.as_ref(), shell_pid)
    };
    fg_fd.map(|fg_fd| kaya_core::pty::WriterEntry {
        writer: e.session.writer.clone(),
        alive: e.session.alive.clone(),
        fg_fd,
        // 同一个 pane 的写入域(与用户终端输入那条路径共享)。
        domain: e.domain.clone(),
    })
}

/// 非 unix(Windows):ConPTY 无 fd 可 dup,从会话 shell 子进程取
/// pid 构造 FgDetectFd(子树匹配识别,见 running.rs);**总是**注册
/// WriterEntry,pid 不可得时 from_shell_pid(None) → detect
/// Unavailable fail-closed,速率预算/授权卡片路径与 unix 注册语义一致。
#[cfg(not(unix))]
fn make_writer_entry(e: &PtyEntry) -> Option<kaya_core::pty::WriterEntry> {
    let pid = if e.hosted_pane_id.is_some() {
        e.hosted_shell_pid
    } else {
        e.child.lock().as_ref().and_then(|c| c.process_id())
    };
    Some(kaya_core::pty::WriterEntry {
        writer: e.session.writer.clone(),
        alive: e.session.alive.clone(),
        fg_fd: kaya_core::pty::FgDetectFd::from_shell_pid(pid),
        // 同一个 pane 的写入域(与用户终端输入那条路径共享)。
        domain: e.domain.clone(),
    })
}

/// Tauri-side state container. The Tauri builder registers one
/// `PtyState` per app instance via `app.manage(PtyState::new(...))`
/// in `lib.rs::run`. Commands reach it through
/// `State<'_, PtyState>`.
#[derive(Default)]
pub struct PtyState {
    sessions: Mutex<Vec<PtyEntry>>,
    /// 成功观察新启动实例时置位，由 watcher 合并消费。
    launch_scan_hint: Arc<AtomicBool>,
    observation_feed: parking_lot::RwLock<
        Option<Arc<crate::agent_observation_commands::feed::AgentObservationFeed>>,
    >,
    /// #13: `session_id -> 该会话注册进 terminal_history 时的 entry Arc`。
    /// 延迟关闭旧 session 时仅按 `Arc::ptr_eq` 精准摘除，绝不误删重连新会话的 history entry。
    session_histories:
        Mutex<std::collections::HashMap<String, Arc<std::sync::Mutex<TerminalHistoryEntry>>>>,
    /// Windows PowerShell 会话创建时写入 `init.ps1` 的 AGY 续聊命令（含 `\r`），
    /// 防止运行时覆盖变更后调用建 tab 时固化的旧命令。
    baked_agy_resume_commands: Mutex<std::collections::HashMap<String, Option<String>>>,
    /// Task 2 (2026-08-09): shared with LLMState (reader side) and the
    /// set_tab_cwd command (cwd writer). Created once in lib.rs::run,
    /// Arc-cloned into every consumer.
    pub terminal_history: TerminalHistoryStore,
    /// P1 (2026-08-16): terminal_write 的按 tab 写入通道与授权表。
    pub terminal_writers: kaya_core::pty::TerminalWriterStore,
    pub control_grants: kaya_core::llm::control_grants::ControlGrantStore,
    /// P2-F1 (2026-08-17): agent_config edit 的按 (conversation, agent)
    /// 授权表(agent_config_edit_respond 回写,LLMState 的工具消费)。
    pub config_edit_grants: kaya_core::llm::config_edit_grants::ConfigEditGrantStore,
    /// Task 6 (2026-11-12): PTY 输出 parser credit 共享台账。dispatcher
    /// 线程 emit 前原子预留(per session 512KiB/1024 帧 + global
    /// 16MiB/16384 帧),前端经 shell_output_ack / shell_output_reset
    /// 归还/重认领;close/EOF/emit 失败清账并唤醒。等待只发生在
    /// dispatcher 工作线程,绝不在 Tauri UI 线程。
    pub parser_ledger: std::sync::Arc<kaya_core::pty::parser_credit::ParserCreditLedger>,
    #[allow(dead_code)]
    pub(crate) live_snapshots: Arc<hosted_snapshot::LiveAttachSnapshotStore>,
    hosted: parking_lot::RwLock<Arc<hosted::HostedRuntime>>,
    /// 串行化托管 `PtyEntry` 本地注册/轮换/移除（绝不跨 UDS RPC 持有；严格位于
    /// `core.inner` / `sessions` / `terminal_*` / `SCROLLBACK_APPEND_LOCK` 之上）。
    #[allow(dead_code)]
    pub(crate) hosted_entries_lock: Mutex<()>,
    /// 串行化 `pty_host_shutdown_all` 异步前扫 -> 宿主停机 -> 后扫，防止并发调用早返回或误杀新会话。
    pub(crate) hosted_shutdown_gate: tokio::sync::Mutex<()>,
    #[cfg(windows)]
    input_identity_wake: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    input_probe_override: Option<Arc<dyn Fn(u64) -> Option<String> + Send + Sync>>,
    #[cfg(all(test, unix))]
    input_sample_override: Option<InputSampleOverride>,
    #[cfg(test)]
    force_input_fd_missing: AtomicBool,
    #[cfg(test)]
    catalog_override: Option<kaya_core::agents::catalog::Catalog>,
    #[cfg(test)]
    enforce_baked_agy_resume_for_test: AtomicBool,
}

#[cfg(all(test, unix))]
type InputSampleOverride = Arc<
    dyn Fn(u64, bool) -> Option<(kaya_core::agents::instance::InstanceIdentity, bool)>
        + Send
        + Sync,
>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PtyObservationIdentity {
    pub session_id: String,
    pub writer_registration: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PtyObservationMissing {
    SessionMissing,
    SessionAmbiguous,
    SessionDead,
    StoreUnavailable,
    StoreDifferent,
}

impl PtyState {
    pub(crate) fn launch_scan_hint(&self) -> Arc<AtomicBool> {
        self.launch_scan_hint.clone()
    }

    pub(crate) fn attach_observation_feed(
        &self,
        feed: Arc<crate::agent_observation_commands::feed::AgentObservationFeed>,
    ) {
        *self.observation_feed.write() = Some(feed);
    }

    fn begin_observation_source_update(
        &self,
    ) -> Option<crate::agent_observation_commands::feed::FeedSourceUpdate> {
        self.observation_feed
            .read()
            .as_ref()
            .map(|feed| feed.begin_source_update())
    }

    /// 同一只读检查为原有 Option 入口和隔离诊断提供结果。
    pub(crate) fn observation_identity_checked(
        &self,
        pane_id: &str,
    ) -> Result<PtyObservationIdentity, PtyObservationMissing> {
        use kaya_core::pty::writer_store::CurrentWriterState;
        let sessions = self.sessions.lock();
        let mut matches = sessions
            .iter()
            .filter(|entry| entry.tab_id.as_deref() == Some(pane_id));
        let entry = matches
            .next()
            .ok_or(PtyObservationMissing::SessionMissing)?;
        if matches.next().is_some() {
            return Err(PtyObservationMissing::SessionAmbiguous);
        }
        if !entry.session.alive.load(Ordering::SeqCst) {
            return Err(PtyObservationMissing::SessionDead);
        }
        match self.terminal_writers.current_writer_state(
            pane_id,
            &entry.domain,
            &entry.session.writer,
        ) {
            CurrentWriterState::Current => {}
            CurrentWriterState::Contended => return Err(PtyObservationMissing::StoreUnavailable),
            CurrentWriterState::Different => return Err(PtyObservationMissing::StoreDifferent),
        }
        Ok(PtyObservationIdentity {
            session_id: entry.session.id.clone(),
            writer_registration: entry.domain.registration_id().to_owned(),
        })
    }

    /// 隔离验收末检不得在写域短锁内等待 sessions 或 writer store。
    #[cfg(feature = "isolated-test")]
    pub(crate) fn try_observation_identity(&self, pane_id: &str) -> Option<PtyObservationIdentity> {
        let sessions = self.sessions.try_lock()?;
        let mut entries = sessions
            .iter()
            .filter(|entry| entry.tab_id.as_deref() == Some(pane_id));
        let entry = entries.next()?;
        if entries.next().is_some()
            || !entry.session.alive.load(Ordering::SeqCst)
            || !self.terminal_writers.matches_current_writer(
                pane_id,
                &entry.domain,
                &entry.session.writer,
            )
        {
            return None;
        }
        Some(PtyObservationIdentity {
            session_id: entry.session.id.clone(),
            writer_registration: entry.domain.registration_id().to_owned(),
        })
    }

    pub(crate) fn hosted(&self) -> Arc<hosted::HostedRuntime> {
        Arc::clone(&self.hosted.read())
    }

    #[allow(dead_code)]
    pub(crate) fn install_hosted_runtime(&self, rt: hosted::HostedRuntime) {
        let prev = std::mem::replace(&mut *self.hosted.write(), Arc::new(rt));
        drop(prev);
    }

    #[allow(dead_code)]
    pub(crate) fn hosted_live_pane_ids(&self) -> Vec<String> {
        self.hosted().live_pane_ids()
    }

    #[allow(dead_code)]
    pub(crate) fn detach_hosted_clients(&self) {
        self.hosted().detach_all_clients();
    }

    pub(crate) fn heal_hosted_on_focus(&self) {
        self.hosted().heal_on_window_focus();
    }

    /// 只读身份快照；必须仍是 writer store 中同一活域和 writer。
    pub(crate) fn observation_identity(&self, pane_id: &str) -> Option<PtyObservationIdentity> {
        self.observation_identity_checked(pane_id).ok()
    }
}

impl PtyState {
    pub fn new(
        terminal_history: TerminalHistoryStore,
        terminal_writers: kaya_core::pty::TerminalWriterStore,
        control_grants: kaya_core::llm::control_grants::ControlGrantStore,
        config_edit_grants: kaya_core::llm::config_edit_grants::ConfigEditGrantStore,
    ) -> Self {
        Self {
            sessions: Mutex::new(Vec::new()),
            launch_scan_hint: Arc::new(AtomicBool::new(false)),
            observation_feed: Default::default(),
            session_histories: Mutex::new(std::collections::HashMap::new()),
            baked_agy_resume_commands: Mutex::new(std::collections::HashMap::new()),
            terminal_history,
            terminal_writers,
            control_grants,
            config_edit_grants,
            parser_ledger: std::sync::Arc::new(
                kaya_core::pty::parser_credit::ParserCreditLedger::production(),
            ),
            live_snapshots: Arc::new(hosted_snapshot::LiveAttachSnapshotStore::new()),
            hosted: parking_lot::RwLock::new(Arc::new(hosted::HostedRuntime::disabled())),
            hosted_entries_lock: Mutex::new(()),
            hosted_shutdown_gate: tokio::sync::Mutex::new(()),
            #[cfg(windows)]
            input_identity_wake: Arc::new(tokio::sync::Notify::new()),
            #[cfg(test)]
            input_probe_override: None,
            #[cfg(all(test, unix))]
            input_sample_override: None,
            #[cfg(test)]
            force_input_fd_missing: AtomicBool::new(false),
            #[cfg(test)]
            catalog_override: None,
            #[cfg(test)]
            enforce_baked_agy_resume_for_test: AtomicBool::new(false),
        }
    }
}

#[cfg(any(windows, test))]
type InputIdentitySnapshot = (
    Arc<kaya_core::pty::PaneWriteDomain>,
    u64,
    Arc<AtomicBool>,
    Option<kaya_core::pty::FgDetectFd>,
);

#[cfg(any(windows, test))]
fn input_identity_snapshots(state: &PtyState) -> Vec<InputIdentitySnapshot> {
    state
        .sessions
        .try_lock()
        .map(|sessions| {
            sessions
                .iter()
                .map(|entry| {
                    (
                        entry.domain.clone(),
                        entry.domain.begin_input_observation(),
                        entry.session.alive.clone(),
                        input_fd(entry),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// ConPTY输入身份专用常驻采样：不依赖Agent检测开关/屏幕/慢档，包含普通shell。
#[cfg(windows)]
pub fn spawn_input_identity_watcher(app: AppHandle) {
    use tauri::Manager;
    let wake = app.state::<PtyState>().input_identity_wake.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            let snapshots = input_identity_snapshots(&app.state::<PtyState>());
            // 单飞：底层OS读取若卡住，不再派发第二批或持中央锁等待。
            let _ = tauri::async_runtime::spawn_blocking(move || {
                let catalog = kaya_core::agents::catalog::load_catalog();
                for (domain, epoch, alive, fd) in snapshots {
                    let sample = fd.and_then(|fd| {
                        if !alive.load(Ordering::SeqCst) {
                            return None;
                        }
                        let sample = WindowsInputSample::stable(|| {
                            kaya_core::agents::instance::windows_input_sample_for_fd(
                                &fd, &catalog, true,
                            )
                        })?;
                        alive.load(Ordering::SeqCst).then_some(sample)
                    });
                    // 直接发布到采样时的domain Arc；旧会话结果不能污染新PTY。
                    domain.publish_windows_input_observation(epoch, sample);
                }
            })
            .await;
            tokio::select! { _ = wake.notified() => {}, _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {} }
        }
    });
}

#[derive(Deserialize)]
pub struct CreateSessionArgs {
    pub launch: Option<AgentLaunchIdentity>,
    pub shell: Option<String>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    /// Locked root cwd that the LLM `probe_env` should report as the
    /// user's working boundary. Defaults to `~/.kaya` if None
    /// (matches the pre-existing probe_env default).
    pub cwd: Option<String>,
    /// Round-111: per-tab history isolation. Used as the basename
    /// for `~/.kaya/history/<tab_id>.history` (the per-session
    /// HISTFILE). When None, falls back to "default" — single-tab
    /// legacy behavior. Frontend should always pass the tab's UUID.
    ///
    /// Also keys the on-disk scrollback log
    /// (`~/.kaya/terminal/<tab_id>.log`) that the dispatcher thread
    /// appends to. When None, scrollback persistence is skipped for
    /// the session (there is no per-tab path to key on).
    pub tab_id: Option<String>,
    /// Snapshot of the frontend `scrollbackPersistence` setting at
    /// session-creation time (Settings → 终端 → 保留终端滚动历史).
    /// The dispatcher thread appends output chunks to the scrollback
    /// log only while the per-session flag is true;
    /// `set_scrollback_persistence` flips it for live sessions when
    /// the user toggles the setting. Defaults to true (matches the
    /// store default).
    pub scrollback_persistence: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSessionResult {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reattached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_snapshot_id: Option<String>,
}

impl CreateSessionResult {
    pub(crate) fn cold(session_id: String) -> Self {
        Self {
            session_id,
            reattached: false,
            live_snapshot_id: None,
        }
    }
}

/// Round-127: inject the boot-time user-env snapshot (see
/// `kaya_core::pty::env::inherited_env`) into the user-facing PTY's
/// `CommandBuilder`. Split out of `create_shell_session` so the
/// injection contract is unit-testable without a Tauri `AppHandle`
/// (`round_127_tests`).
///
/// `ZDOTDIR` is intentionally skipped: kaya sets it per-call to the
/// per-session dir (round-82's per-session .zshrc mount — hook
/// installation, HISTFILE, OSC 7 cwd all depend on it), overriding
/// whatever the user's login shell exports.
///
/// The PTY is the user's own terminal — they already see all their
/// env (they can type `env` and read it), so round-70's value-level
/// scrub (applied to the LLM `run_shell` subprocess) does NOT apply
/// here. The user is the consumer. `CommandBuilder::env` is a
/// BTreeMap insert (last write wins), so this call overwrites the
/// fallbacks `configure_pty_command` wrote earlier in the sequence;
/// the forced `TERM=xterm-256color` written AFTER this call remains
/// the final authority (see the ordering contract comment at the
/// call site).
fn apply_inherited_env(
    cmd: &mut CommandBuilder,
    inherited: &std::collections::HashMap<String, String>,
) {
    for (k, v) in inherited.iter() {
        if k == "ZDOTDIR" {
            continue;
        }
        cmd.env(k.as_str(), v.as_str());
    }
}

/// Bound (in chunks) on the reader → dispatcher channel. Each chunk
/// is at most the reader's 64 KiB buffer, so 64 chunks ≈ 4 MiB
/// worst-case in-flight per tab. The channel used to be unbounded:
/// sustained output faster than the dispatcher drains (streaming TUI
/// redraws, `cat huge.log`) queued Vecs without limit and grew memory
/// unboundedly. With a bounded channel the reader thread blocks in
/// `send` once full, the kernel PTY buffer then fills, and the child
/// naturally pauses in write(2) — backpressure instead of unbounded
/// queueing. Sized well above the dispatcher's per-iteration drain
/// (it merges everything queued up to COALESCE_MAX_BYTES = 256 KiB,
/// i.e. 4 chunks, plus quiet-window follow-ups) so normal bursts
/// never stall the reader.
const CHUNKS_CHANNEL_BOUND: usize = 64;

/// Task 4 (2026-11-12, PTY startup rollback): spawn 成功 → PtyEntry 注册
/// 完成之间的「直接子进程 + per-session init 目录」所有权守卫。
///
/// 背景:`create_shell_session` 在 `spawn_command` 成功之后、`sessions`
/// 注册之前还有 `take_writer` / `try_clone_reader` 两个可失败点。这两处
/// 早期返回时,子进程已经拉起、init 目录已经写盘,而 PtyEntry 还没进
/// registry —— `close_shell_session` 的 kill/wait/remove_dir_all 清理
/// 永远不会到达,此前只剩「OS 句柄关闭可能间接结束 shell」这种
/// 非确定性收尾。本守卫把契约显式化:
///
/// - [`SpawnedOwnership::rollback`] 只由注册前的失败路径调用,顺序
///   kill → wait → remove_dir_all,各恰好一次;清理失败只在 rollback
///   线程内记录(dev eprintln),不替换调用方保留并返回的原始创建错误。
/// - [`SpawnedOwnership::disarm`] 只在注册(push PtyEntry)时调用,
///   所有权一次性移交给 entry;守卫按值消费,之后不存在第二次清理
///   (正常 close 路径由 `close_shell_session` 独家负责,不会双重清理)。
/// - 阻塞的 `child.wait()` 在独立工作线程执行(与
///   `finish_new_session_identity` 失败清理的 `thread::spawn` 同一
///   形状),不在 IPC 线程上 reap。调用方丢弃 JoinHandle 即
///   fire-and-forget;测试可 join 以确定性确认回收完成。
struct SpawnedOwnership<C> {
    child: Option<C>,
    init_dir: Option<std::path::PathBuf>,
}

/// 直接子进程的最小启动清理面。生产类型经下方
/// `impl StartupChild for Box<dyn portable_pty::Child + Send>` 委托给
/// portable-pty;测试可实现本 trait 注入计数 Mock,锁定「kill / wait
/// 各恰好一次」。
trait StartupChild {
    fn kill(&mut self) -> std::io::Result<()>;
    fn wait(&mut self) -> std::io::Result<()>;
}

impl StartupChild for Box<dyn portable_pty::Child + Send> {
    fn kill(&mut self) -> std::io::Result<()> {
        use portable_pty::ChildKiller;
        ChildKiller::kill(&mut **self)
    }
    fn wait(&mut self) -> std::io::Result<()> {
        use portable_pty::Child;
        Child::wait(&mut **self).map(|_| ())
    }
}

impl<C> SpawnedOwnership<C> {
    fn new(child: C, init_dir: std::path::PathBuf) -> Self {
        Self {
            child: Some(child),
            init_dir: Some(init_dir),
        }
    }

    /// 注册成功:所有权一次性移交给 PtyEntry,守卫不再持有任何资源。
    fn disarm(mut self) -> (C, std::path::PathBuf) {
        let child = self
            .child
            .take()
            .expect("SpawnedOwnership::disarm requires armed ownership (child already taken)");
        let init_dir = self
            .init_dir
            .take()
            .expect("SpawnedOwnership::disarm requires armed ownership (init_dir already taken)");
        (child, init_dir)
    }
}

impl<C: StartupChild + Send + 'static> SpawnedOwnership<C> {
    /// 注册前失败的回滚:kill → wait → 删 init 目录,各恰好一次。
    /// 任何一步失败都只记录、继续后续步骤,绝不 panic —— 调用方手里的
    /// 原始创建错误永远优先。阻塞的 wait 在本函数派生的工作线程执行。
    fn rollback(mut self) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            if let Some(mut child) = self.child.take() {
                let kill_result = child.kill();
                #[cfg(test)]
                startup_rollback_observed::KILL.fetch_add(1, Ordering::SeqCst);
                if let Err(e) = kill_result {
                    if cfg!(debug_assertions) {
                        eprintln!("[YH-PTY] task-4 startup rollback: child kill failed: {e}");
                    }
                }
                let wait_result = child.wait();
                #[cfg(test)]
                startup_rollback_observed::WAIT.fetch_add(1, Ordering::SeqCst);
                if let Err(e) = wait_result {
                    if cfg!(debug_assertions) {
                        eprintln!("[YH-PTY] task-4 startup rollback: child wait failed: {e}");
                    }
                }
            }
            if let Some(dir) = self.init_dir.take() {
                let remove_result = std::fs::remove_dir_all(&dir);
                #[cfg(test)]
                startup_rollback_observed::REMOVE_DIR.fetch_add(1, Ordering::SeqCst);
                if let Err(e) = remove_result {
                    if cfg!(debug_assertions) {
                        eprintln!(
                            "[YH-PTY] task-4 startup rollback: remove_dir_all({}) failed: {e}",
                            dir.display()
                        );
                    }
                }
            }
        })
    }
}

/// Task 4 测试观测点(仅 cfg(test)):记录 rollback 各清理步骤的实际
/// 执行次数。集成测试据此断言「每个注入路径 kill / wait / 删目录各
/// 恰好一次」——不依赖进程外部可观测性(创建失败路径上 master 句柄
/// 立即关闭,SIGHUP 与子进程启动存在时序竞争,子进程状态观测不确定;
/// 计数是确定性的)。生产构建整体编译消失。
#[cfg(test)]
pub(crate) mod startup_rollback_observed {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    pub static KILL: AtomicUsize = AtomicUsize::new(0);
    pub static WAIT: AtomicUsize = AtomicUsize::new(0);
    pub static REMOVE_DIR: AtomicUsize = AtomicUsize::new(0);

    /// 本进程创建过的 per-session init 目录,按**创建线程**登记。
    /// 回滚测试据此按精确路径断言「没有泄漏」—— 之前扫描
    /// `std::env::temp_dir()` 做集合差,会被同机其它 kaya 进程(或
    /// 并行测试)新建的合法会话目录干扰。
    pub static INIT_DIRS: Mutex<Vec<(std::thread::ThreadId, std::path::PathBuf)>> =
        Mutex::new(Vec::new());
}

/// Task 4 测试缝:登记本次 create 生成的 per-session init 目录,供
/// 回滚测试按精确路径断言。生产构建为空函数。
#[cfg(test)]
fn record_session_init_dir(dir: &std::path::Path) {
    startup_rollback_observed::INIT_DIRS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((std::thread::current().id(), dir.to_path_buf()));
}

#[cfg(not(test))]
fn record_session_init_dir(_dir: &std::path::Path) {}

/// Task 4 测试缝:生产构建(及 `cfg(not(test))` 的调用点)恒为 None;
/// 测试置位 `startup_fault_injection` 后,在 spawn 成功、注册之前
/// 确定性地让指定交接步失败,用于验证所有权回滚行为。
#[derive(Debug, Clone, Copy)]
enum StartupHandoffStep {
    TakeWriter,
    CloneReader,
}

#[cfg(not(test))]
fn startup_handoff_inject(_step: StartupHandoffStep) -> Option<String> {
    None
}

#[cfg(test)]
fn startup_handoff_inject(step: StartupHandoffStep) -> Option<String> {
    use std::sync::atomic::Ordering;
    let flag = match step {
        StartupHandoffStep::TakeWriter => &startup_fault_injection::TAKE_WRITER_FAIL,
        StartupHandoffStep::CloneReader => &startup_fault_injection::CLONE_READER_FAIL,
    };
    if flag.swap(false, Ordering::SeqCst) {
        let what = match step {
            StartupHandoffStep::TakeWriter => "take_writer",
            StartupHandoffStep::CloneReader => "clone_reader",
        };
        Some(format!("{what} failed: injected fault (task-4 test seam)"))
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) mod startup_fault_injection {
    use std::sync::atomic::AtomicBool;

    /// 一次性语义:swap 取走即自动复位,测试间不串扰。
    pub static TAKE_WRITER_FAIL: AtomicBool = AtomicBool::new(false);
    pub static CLONE_READER_FAIL: AtomicBool = AtomicBool::new(false);
}

#[tauri::command]
pub fn create_shell_session<R: tauri::Runtime>(
    state: State<'_, PtyState>,
    app: AppHandle<R>,
    args: CreateSessionArgs,
) -> Result<CreateSessionResult, String> {
    let pty_system = native_pty_system();
    // Round-100 (2026-07-09): log the actual cols/rows we receive so
    // debugging "PTY was 200x50 in a 185-col pane" is one eprintln away.
    // Pre-round-100, the App.tsx boot path called this WITHOUT cols/rows,
    // hitting the 200x50 fallback — Claude Code (or any TUI reading
    // `process.stdout.columns` at startup) would format for 200 cols and
    // then wrap visibly when mount-fit resized to 185. Round-100 moves the
    // boot path into the D1 path (Terminal.tsx::mount effect passes
    // measured cols/rows), so this fallback should only fire if a future
    // caller regresses. The log makes that regression loud.
    let cols = args.cols.unwrap_or(200);
    let rows = args.rows.unwrap_or(50);
    if cfg!(debug_assertions) {
        eprintln!(
            "[YH-PTY] create_shell_session: cols={} rows={} (fallback={}x{})",
            cols,
            rows,
            if args.cols.is_some() { "no" } else { "yes" },
            if args.rows.is_some() { "no" } else { "yes" },
        );
    }
    // isolated-test(2026-11-10,Task 3):验收 run 的 PTY 必须先过 Seatbelt
    // 探针闸 —— 探针失败零 PTY(零 Agent)。policy 按「实际网关端口 +
    // fixture 端口 + install roots」重新生成并复验,缓存 key 不含全局
    // 布尔。普通 dev(KAYA_VERIFY_MANIFEST 未设)/ 无 feature 构建编译
    // 缺席,零行为变化。
    #[cfg(all(target_os = "macos", feature = "isolated-test"))]
    let sandbox_policy = {
        if std::env::var("KAYA_VERIFY_MANIFEST").is_err() {
            None // 普通 dev:不启用桌面沙箱
        } else {
            use tauri::Manager;
            let run_root = crate::isolated_test::current_manifest_dir()
                .ok_or_else(|| "sandbox_unavailable: manifest missing".to_string())?;
            let (gateway_port, fixture_port) = crate::gateway_tauri::current_runtime_ports(&app)
                .ok_or_else(|| "sandbox_unavailable: gateway_not_ready".to_string())?;
            let install_roots = crate::isolated_test::manifest_install_roots()
                .ok_or_else(|| "sandbox_unavailable: install_roots missing".to_string())?;
            let run_id = crate::isolated_test::manifest_run_id()
                .ok_or_else(|| "sandbox_unavailable: run id missing".to_string())?;
            let observer_socket = app
                .state::<Arc<crate::agent_observation_commands::AgentObservationState>>()
                .isolated_socket(&run_root);
            Some(crate::isolated_pty_sandbox::ensure_pty_sandbox(
                &run_root,
                &run_id,
                (gateway_port, fixture_port),
                &install_roots,
                observer_socket
                    .as_ref()
                    .map(|(path, epoch)| (path.as_path(), epoch.as_str())),
            )?)
        }
    };

    #[cfg(all(target_os = "macos", feature = "isolated-test"))]
    let sandbox_active = sandbox_policy.is_some();
    #[cfg(not(all(target_os = "macos", feature = "isolated-test")))]
    let sandbox_active = false;
    if !sandbox_active {
        if let Some(res) =
            hosted_tauri::try_create_or_attach_hosted_session(&state, &app, &args, cols, rows)
        {
            return res;
        }
    }

    let pair = pty_system
        .openpty(PtySize {
            // round-99 (D1 follow-up): the App boot path used to fall
            // back to 120x40 here, which left Claude Code's /help
            // formatted for 120 cols in a 177-col pane. The Terminal
            // mount effect (called for ⌘T) now measures the pane and
            // passes the correct cols/rows — but App boot still calls
            // this command directly for persisted tabs, before any
            // Terminal has mounted, so we can't measure there yet.
            // Bump the fallback to 200x50 to match the typical kaya
            // pane width; the ResizeObserver in Terminal.tsx fires
            // within a few frames of mount and resizeShell()s to the
            // exact dimensions. TUIs that read `process.stdout.columns`
            // BEFORE the resize (a few hundred ms window) see 200
            // cols instead of 120 — a 60% smaller formatting error
            // than before, in the direction of "slightly too wide"
            // (which is less visible than "way too narrow").
            //
            // round-100 (2026-07-09): boot path now also goes through D1,
            // so this fallback should only fire on regression. The
            // eprintln above (debug builds) surfaces a regression loudly.
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("openpty failed: {e}"))?;

    // Round-7 (2026-06-23): use the canonical `resolve_shell()` from
    // `kaya_core::pty::*` instead of inlining `std::env::var("SHELL")
    // .unwrap_or(...)`. The old inline form returned `Ok("")` when the
    // parent shell exported `SHELL=""` (common in some CI runners and
    // minimal containers, or a stray `export SHELL=` in `.zshrc`),
    // which made `CommandBuilder::new("")` fail with "exec format
    // error" — the user-facing xterm never spawned and the chat UI
    // sat forever with "shell disconnected". `resolve_shell()` falls
    // through to `/bin/zsh` then `/bin/bash` for the empty case
    // (its fallback chain is the same one the LLM `run_shell` tool
    // uses in `lib.rs::setup` — review 2026-08-25 Minor-1:lockstep
    // 收窄为「兜底链共享」;requested 的裁决本路径走
    // resolve_session_shell,run_shell 不接前端值、仍直接用
    // resolve_shell,两侧不再是同一 helper)。
    //
    // 2026-08-25 hotfix(Windows 安装版「shell 连不上,重连也不行」):
    // 前端 persisted store 的默认 shell 是硬编码 "/bin/zsh"(macOS 语义),
    // Windows fresh install 上原样采用必 spawn 失败。改走
    // `resolve_session_shell`:unix 语义不变(requested 优先);Windows
    // 上 requested 必须是 Win32 绝对路径且文件存在才采用,否则落
    // resolve_shell() 兜底链($SHELL 校验 → pwsh → powershell)。
    let shell = kaya_core::pty::resolve_session_shell(args.shell);

    // Windows 移植 Phase 2(2026-08-24):按 resolved shell 的文件名分派
    // spawn 形态(is_powershell_name,与 run_shell 的 shell_exec_args
    // 同一判定函数,两侧不会漂移)。
    //
    // - PowerShell(pwsh.exe / powershell.exe):per-tab init.ps1 +
    //   `-NoExit -NoLogo -File <init.ps1>`。这是 round-82 ZDOTDIR/.zshrc
    //   机制的 PowerShell 对应物 —— zsh 没有 -File 语义(ZDOTDIR 是
    //   zsh 特有的启动文件重定向),PowerShell 没有 ZDOTDIR(启动脚本
    //   用 -File 显式传入),机制不同但职责一一对应,逐项对应关系见
    //   `render_session_init_ps1` 的模板注释。init.ps1 在交互会话
    //   建立前执行,对应 zshrc 在 zle 激活前 source 的时序特性。
    // - bash(unix `/bin/bash` 与 Windows git-bash 的 `bash.exe`):
    //   `--rcfile` 路径(2026-09-11 M5)—— bash 忽略 ZDOTDIR,旧实现下
    //   git-bash 拿不到 per-tab 历史 / sentinel / OSC7。详见
    //   `render_session_bashrc`。
    // - 其他 unix shell(zsh / sh / fish…):走原 round-82 ZDOTDIR 路径
    //   (仅 zsh 会真正 source ZDOTDIR/.zshrc;sh/fish 本就不读它,与
    //   迁移前行为一致)。
    let tab_id_for_init = args.tab_id.as_deref().unwrap_or("default");
    let (mut cmd, init_dir, baked_agy_resume_command) =
        if kaya_core::pty::is_powershell_name(&shell) {
            let agy_resume_command = resume_catalog(&state).antigravity_resume_command();
            let (dir, baked) = install_session_init_ps1_with_agy_resume(
                tab_id_for_init,
                agy_resume_command.as_deref(),
            )
            .map_err(|e| format!("Phase-2 install_session_init_ps1 failed: {e}"))?;
            let mut cmd = CommandBuilder::new(&shell);
            // -NoExit:init.ps1 跑完后保持交互会话(对应 zsh 的 -i);
            // -NoLogo:不印版权 banner(新 tab 无噪声,对应 round-82 的
            // 「init 无可见输出」不变量);-File:执行 per-tab init 脚本。
            // -ExecutionPolicy Bypass:Windows 客户端默认执行策略
            // (Restricted)拒绝执行任何 .ps1,不带则会话启动即失败;
            // 脚本是 kaya 生成在 per-session 私有目录的受信生成物,不扩大
            // 攻击面。
            // 不传 -NoProfile —— init.ps1 内部自行 dot-source 用户 $PROFILE
            // (用户预期环境/alias/conda 与原生终端一致,PTY 语义关键不变量),
            // 且加载顺序必须在 kaya 覆写 prompt 之前,见模板注释。
            cmd.arg("-NoExit");
            cmd.arg("-NoLogo");
            cmd.arg("-ExecutionPolicy");
            cmd.arg("Bypass");
            cmd.arg("-File");
            cmd.arg(dir.join("init.ps1").to_string_lossy().into_owned());
            (cmd, dir, baked)
        } else if kaya_core::pty::is_bash_name(&shell) {
            // 2026-09-11(M5):git-bash / bash。bash 忽略 ZDOTDIR,旧实现让
            // git-bash 拿不到 per-tab 历史 / OSC sentinel / OSC7。改用
            // `--rcfile`(实测仅非 login 交互态生效,故 `-i` 不带 `-l`;用户
            // 环境快照已由 kaya 注入,~/.bashrc 在 rcfile 内 source)。
            let dir = install_session_bashrc(tab_id_for_init)
                .map_err(|e| format!("install_session_bashrc failed: {e}"))?;
            let mut cmd = CommandBuilder::new(&shell);
            cmd.arg("--rcfile");
            cmd.arg(dir.join("kaya-rc.bash").to_string_lossy().into_owned());
            cmd.arg("-i");
            (cmd, dir, None)
        } else {
            // round-82 (2026-07-07): user reported that new-tab init noise
            // was STILL visible after the round-80 kernel ECHO-off fix.
            // Root cause: zsh's zle line editor echoes every char of
            // incoming stdin back to the PTY for the user to see — that
            // echo is at the APPLICATION layer (zsh writes to PTY slave
            // itself), NOT the kernel line discipline, so clearing ECHO
            // in tcsetattr doesn't help. The pre-round-82 init bytes
            // (`cd "..."` + `preexec() {...}; precmd() {...}`) were being
            // written via `writeToShell` AFTER zsh entered zle mode, so
            // zle painted them as visible noise.
            //
            // Verified empirically: `zsh -c '<install hooks>; zsh -l'` does
            // NOT propagate the function table — `zsh -c` is a fresh shell
            // with no carryover. So a child `zsh -l` doesn't see the
            // hooks.
            //
            // The fix that actually works (verified by running
            // `ZDOTDIR=/tmp/kaya-<sid> zsh -i -l -c 'type preexec'`):
            // write a per-session `.zshrc` to a private dir and set
            // `ZDOTDIR` so zsh sources it during interactive login startup.
            // The hook installation runs during zsh's startup phase, BEFORE
            // zle activates — so no zle echo. The hooks are available
            // when zle first runs and emits the prompt.
            let zdotdir_path = install_session_zshrc(tab_id_for_init)
                .map_err(|e| format!("round-82 install_session_zshrc failed: {e}"))?;

            // Launch the user-facing interactive login shell. -i + -l
            // makes zsh source $ZDOTDIR/.zshrc (which installs the hooks
            // and then sources $HOME/.zshrc), and -l makes it a login
            // shell so .zprofile / .zlogin also load.
            let mut cmd = CommandBuilder::new(&shell);
            cmd.env("ZDOTDIR", &zdotdir_path);
            cmd.arg("-i");
            cmd.arg("-l");
            (cmd, zdotdir_path, None)
        };

    // isolated-test(2026-11-10,Task 3):run 模式下把 shell argv **in-place**
    // 包进 sandbox-env(只换 argv,不动 env/cwd)。此刻 init 脚本参数已
    // 构造完毕,zsh 分支写入的 ZDOTDIR(per-session .zshrc / OSC7 / 历史 /
    // busy-idle 证据)已随 builder 存在 —— in-place 替换全部保留;后续
    // configure / 注入的 env/cwd 也照常落在包装上。sandbox-exec 启动后
    // 即 exec 目标,父进程视角进程身份不变(父进程侧回归测试锁定)。
    #[cfg(all(target_os = "macos", feature = "isolated-test"))]
    if let Some(policy) = sandbox_policy {
        crate::isolated_pty_sandbox::wrap_shell_in_sandbox(&mut cmd, &policy);
    }

    // Round-127 (2026-07-18, user-reported tmux scroll regression):
    // Tauri .app launched via Finder / `open` inherits launchd's
    // minimal env (PATH=/usr/bin:/bin:/usr/sbin:/sbin, no TERM, no
    // LANG, no brew/nvm). tmux needs TERM=xterm-256color to look up
    // terminfo and enable SGR mouse + scroll. Round-70 captures
    // the user's full env at boot for the LLM `run_shell` subprocess
    // but kept it private to `LLMState::env_snapshot`; this block
    // shares the same boot snapshot with the user-facing PTY so the
    // shell tab sees brew / nvm / TERM too.
    //
    // `inherited_env()` returns `None` if `capture_user_env` failed
    // at boot (graceful degradation) or if a test/CI path called
    // `create_shell_session` before boot. The PTY then keeps
    // launchd-only env (pre-round-127 behavior) — not a panic.
    //
    // The PTY is the user's own terminal — they already see all
    // their env (they can type `env` and read it), so the value-
    // level scrub round-70 applies to the LLM `run_shell` tool
    // does NOT apply here. The user is the consumer.
    //
    // `ZDOTDIR` is intentionally skipped (kaya sets it per-call
    // to the per-session dir, overriding whatever the user had —
    // this is the per-session .zshrc mount that round-82 introduced
    // to make hook installation silent).
    //
    // `TERM` is forced to xterm-256color as the FINAL env write of
    // this whole sequence (after `configure_pty_command` AND the
    // inherited-env injection — portable-pty `CommandBuilder::env`
    // is a BTreeMap insert, last write wins), so it is the true
    // authority regardless of what the user's env or the kaya
    // process env says. tmux needs this specific terminfo entry to
    // recognize SGR mouse (1006) + scroll (1011/1015/1049).
    //
    // ORDERING CONTRACT (review 2026-07-20 E-1/F-1; locked by
    // `round_127_tests`): `configure_pty_command` runs BEFORE the
    // inherited-env injection. It writes kaya-process-env-derived
    // FALLBACKS (TERM / LC_ALL / LANG / LC_CTYPE / YUNHOU_TERMINAL
    // / YH_CWD); the injection then overwrites TERM/locale with the
    // user's REAL login-shell values (round-127's stated goal —
    // e.g. `LANG=zh_CN.UTF-8`), and the explicit `TERM` set after
    // the injection is the final word. Pre-fix the order was
    // reversed: `configure_pty_command` ran last and silently
    // clobbered the injected locale back to the `en_US.UTF-8`
    // fallback (round-127 locale inheritance was dead code) and,
    // in `npm run tauri:dev`, replaced the forced TERM with the
    // dev terminal's own TERM value.
    configure_pty_command(&mut cmd, args.cwd.as_deref());
    if let Some(inherited) = kaya_core::pty::env::inherited_env() {
        apply_inherited_env(&mut cmd, &inherited);
    }
    // W1.2(2026-08-25):新开 tab 的 PTY 同样用注册表现读 PATH 补充
    // boot 快照 —— 用户装完 Node 后新开终端立即可用,无需重启 app。
    // 2026-09-07(env 三端一致性 P1):合成收敛到
    // `agents::detect::windows_child_path` 单点 helper,与 run_shell
    // 同一语义 —— 快照(上方 apply_inherited_env 已写入)为 primary,
    // 注册表 extras + npm 动态 prefix(W3.4)追加;此前本处是「注册表
    // 整体覆盖快照」,从定制终端启动 kaya 时进程 PATH 的额外条目被丢。
    // 快照查找必须经 `path_entry_case_insensitive`(review D1):
    // Windows 进程环境块里该键约定为 `Path`,大小写敏感的
    // `HashMap::get("PATH")` 在真机 Windows 上静默 miss,会让「快照
    // primary」合成整体失效。
    // 非 Windows 恒 None，进入下方平台分支。
    let snap = kaya_core::pty::env::inherited_env().and_then(|env| {
        kaya_core::pty::env::path_entry_case_insensitive(&env)
            .map(|(k, v)| (k.to_string(), v.to_string()))
    });
    match kaya_core::agents::detect::windows_child_path(snap.as_ref().map(|(_, v)| v.as_str())) {
        Some(p) => {
            // 按快照里的原始键名回写(Windows 上通常是 `Path`)—— 与
            // apply_inherited_env 写入的是同一个键;portable-pty 0.9.0
            // `EnvEntry::map_key` 在 Windows 下 to_lowercase 去重
            // (cmdbuilder.rs:29),原键回写在该语义与未来任何语义下都不
            // 会产生 `Path`/`PATH` 双键并存的 env block。
            cmd.env(snap.as_ref().map(|(k, _)| k.as_str()).unwrap_or("PATH"), p);
        }
        None => {
            // 非 Windows 恒 None(走上方 apply_inherited_env,正常
            // 路径)。Windows 上 None = 注册表 PATH 现读失败,新 tab
            // 回落 boot 快照 PATH(OnceLock 冻结)—— 落一条 warn 级
            // app_log 供排查(2026-10-10,洞 B 配套)。
            #[cfg(windows)]
            warn_registry_path_unreadable();
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                cmd.env_remove("KAYA_MANAGED_CODEX_BIN");
                if let Some(bin) = kaya_core::agents::detect::installed_managed_codex_bin_dir() {
                    cmd.env("PATH", kaya_core::agents::detect::runtime_path());
                    if kaya_core::pty::is_bash_name(&shell)
                        || std::path::Path::new(&shell)
                            .file_name()
                            .is_some_and(|name| name == "zsh")
                    {
                        cmd.env("KAYA_MANAGED_CODEX_BIN", bin);
                    }
                }
            }
        }
    }
    // Windows 移植 Phase 2:TERM 是 unix terminfo 概念(tmux 查
    // terminfo 开 SGR mouse + scroll),ConPTY / PowerShell 不读它;
    // launchd 无 TERM 的病根在 Windows 也不存在(GUI 进程从 Explorer
    // 继承完整用户环境)。仅 unix 保留这条「最终裁决」写入;语句文本
    // 保持原样 —— round_127_tests 有源码级 tripwire 锁定它。
    #[cfg(unix)]
    cmd.env("TERM", "xterm-256color");
    // Set the process cwd directly. zsh inherits it on startup —
    // no `cd` builtin needed (which would re-introduce noise
    // because zle is active by the time the user types it).
    if let Some(cwd) = args.cwd.as_deref() {
        let resolved = kaya_core::pty::resolve_yh_cwd(Some(cwd));
        cmd.cwd(resolved);
    }

    // Round-115 (2026-07-12) fix: REMOVED `configure_pty_no_echo` call.
    //
    // Background: round-80 (2026-07-07) added `configure_pty_no_echo`
    // to suppress new-tab init noise (cwd anchor + OSC 0/2/7 hooks)
    // being echoed back by the kernel line discipline. Round-82
    // (same day) moved those init writes to a per-session ZDOTDIR
    // .zshrc, which sources at zsh startup BEFORE zle activates — so
    // the noise is no longer emitted and the round-80 suppression is
    // obsolete. The round-80 commit message explicitly said "round-80's
    // trailing `stty echo\n` is no longer needed because we never write
    // to a brand-new PTY that was started with ECHO off" — i.e. the
    // entire disable-then-re-enable dance is obsolete.
    //
    // The round-82 author removed the trailing `stty echo\n` write but
    // left the `configure_pty_no_echo` call in place. As a result, kernel
    // TTY ECHO is off for the entire session lifetime. zsh's zle does
    // render typed input at the application layer (verified empirically
    // with `zsh -i -l` master-read capture), but on macOS 13 Ventura +
    // WKWebView Tauri + xterm.js 6.0.0 the zle-rendered output is not
    // visible to the user — the symptom is identical to a real ECHO-off
    // terminal: shell shows only a cursor, typed chars don't display,
    // cursor doesn't move, but commands execute (input still flows).
    // Running `reset` (which sends `stty sane` and re-enables ECHO)
    // recovers normal display — the canonical TTY-ECHO-off signature.
    //
    // Online evidence (independent of kaya):
    //   - Stack Overflow #1301887: "Standard Input is not displayed as
    //     I type" — `stty -echo` matches user symptom verbatim, fix is
    //     `stty echo`
    //   - Ask Ubuntu #171449: "Shell does not show typed in commands,
    //     'reset' works" — same root cause
    //   - Cockpit #16568 (macOS 12 Monterey Safari): "characters fail
    //     to register, but the ENTER 'works'" — same shape, WKWebView-
    //     adjacent bug
    //
    // Fix: don't call `configure_pty_no_echo` at all. The function
    // stays in `kaya_core::pty::configure` (cargo tests still cover the
    // kernel-level c_lflag invariants), but the production call site
    // is gone. Kernel ECHO defaults to ON for every new PTY, matching
    // normal-terminal behavior on every macOS / Linux distribution
    // the Tauri app runs on.
    //
    // The `configure_pty_no_echo` function is intentionally kept
    // (rather than removed) so the kernel-c_lflag tests still run —
    // they lock the contract that the function CAN disable ECHO if a
    // future code path needs to suppress init-time noise again.

    let child = match pair.slave.spawn_command(cmd) {
        Ok(child) => child,
        Err(e) => {
            // review 2026-08-24 Minor-4:spawn 失败时 per-session 目录
            // (init.ps1 / .zshrc 所在的 <temp>/kaya-<uuid>)没有任何
            // PtyEntry 持有,close_shell_session 的 remove_dir_all 清理
            // 时机永不到达 —— 直接回收,防 temp 目录泄漏。zsh zdotdir
            // 与 ps1 两分支同构,一并清理(会话未建立,目录仅 kaya
            // 引用,删除不影响任何既有行为)。
            let _ = std::fs::remove_dir_all(&init_dir);
            return Err(format!("spawn shell failed: {e}"));
        }
    };
    drop(pair.slave);

    let session_id = Uuid::new_v4().to_string();
    // Task 4: spawn 成功即接管直接子进程 + init 目录所有权;注册
    // (disarm)之前任何交接失败都必须回滚(kill → wait → 删目录),
    // 并原样返回原始创建错误。
    let child: Box<dyn portable_pty::Child + Send> = child;
    let startup_ownership = SpawnedOwnership::new(child, init_dir);
    let writer = match startup_handoff_inject(StartupHandoffStep::TakeWriter) {
        Some(injected) => Err(injected),
        None => pair
            .master
            .take_writer()
            .map_err(|e| format!("take_writer failed: {e}")),
    };
    let writer = match writer {
        Ok(w) => w,
        Err(e) => {
            // 回滚失败只在 rollback 线程内记录,原始错误原样返回。
            let _ = startup_ownership.rollback();
            return Err(e);
        }
    };
    let reader = match startup_handoff_inject(StartupHandoffStep::CloneReader) {
        Some(injected) => Err(injected),
        None => pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("clone_reader failed: {e}")),
    };
    let mut reader = match reader {
        Ok(r) => r,
        Err(e) => {
            let _ = startup_ownership.rollback();
            return Err(e);
        }
    };

    // chunks: reader -> dispatcher (bounded — see CHUNKS_CHANNEL_BOUND)
    let (chunks_tx, chunks_rx) = mpsc::sync_channel::<Vec<u8>>(CHUNKS_CHANNEL_BOUND);
    // 会话 liveness:dispatcher EOF 时翻 false,前端 handler 拒绝写入
    let alive = Arc::new(AtomicBool::new(true));
    let agy_display = Arc::new(Mutex::new(AgyDisplay::default()));
    // C1 / #13: 在拉起 reader / dispatcher 之前创建会话级写入域，
    // 以 `input_domain.registration_id()` 作为全链路唯一 `owner_id`。
    let input_domain = kaya_core::pty::PaneWriteDomain::new();

    // Scrollback persistence runs INSIDE the dispatcher thread below:
    // the bytes already exist there, so appending directly eliminates
    // the old per-chunk frontend round-trip (chunk → `shell:output`
    // event → JS → `append_scrollback` IPC → open/write/close per
    // chunk — the same bytes crossing IPC twice). `tab_id` keys the
    // log path (~/.kaya/terminal/<tab_id>.log); a missing or invalid
    // tab_id (legacy callers / would-be path traversal) disables
    // persistence for the session — append_scrollback_for_session re-checks
    // the id on every call regardless.
    let scrollback_tab_id = args
        .tab_id
        .as_deref()
        .filter(|id| kaya_core::history::io::is_valid_tab_id(id))
        .map(str::to_string);
    let scrollback_enabled = Arc::new(AtomicBool::new(args.scrollback_persistence.unwrap_or(true)));
    let scrollback_pipe = scrollback_tab_id.as_ref().map(|tab_id| {
        let pipe = Arc::new(ScrollbackSessionPipe::new(
            tab_id.clone(),
            input_domain.registration_id().to_owned(),
        ));
        register_active_scrollback_pipe(pipe.clone());
        pipe
    });

    // Task 2 (2026-08-09, terminal_read): register this tab in the shared
    // history store. Sessions without a valid tab_id stay invisible to the
    // LLM (legacy callers).
    let history_tab_id = scrollback_tab_id.clone();
    let history_output = history_tab_id.as_deref().and_then(|tab_id| {
        SessionHistoryOutput::register(&state.terminal_history, tab_id, alive.clone(), rows, cols)
    });
    let session_history_entry = history_output.as_ref().map(|o| o.entry.clone());
    // PtyEntry.tab_id 也用 validate 后的值(scrollback_tab_id 下面会 move
    // 进 dispatcher 闭包,这里先 clone 出来)。
    let entry_tab_id = scrollback_tab_id.clone();

    // Task 6:会话台账登记(dispatcher emit 前预留 parser credit;
    // close/EOF/emit 失败清账,见 parser_credit 模块注释)。
    state.parser_ledger.register_session(&session_id);

    // —— dispatcher 线程 ——
    //
    // 关闭路径(无 leak):
    //   master 在 close_shell_session 里被 `retain(|s| s.id != id)` 移出 Vec → drop →
    //   PTY slave EOF → reader 拿到 0 → reader 主动 drop chunks_tx →
    //   dispatcher 收到 `Disconnected` → emit "shell:output" kind="eof" → alive=false → break。
    let app_d = app.clone();
    let sid_d = session_id.clone();
    let alive_d = alive.clone();
    let scrollback_enabled_d = scrollback_enabled.clone();
    let scrollback_pipe_d = scrollback_pipe.clone();
    let history_tab_id_d = history_tab_id.clone();
    let ledger_d = state.parser_ledger.clone();
    thread::spawn(move || {
        run_dispatcher_gated(
            chunks_rx,
            alive_d,
            kaya_core::pty::dispatcher::CreditGate::Ledger(ledger_d, sid_d.clone()),
            |chunk, kind, credit| {
                // 开发版只记录合帧后的输出时间、会话、类型与字节数。
                #[cfg(debug_assertions)]
                eprintln!(
                    "[YH-PTY] emit t={}ms session={} kind={} bytes={}",
                    diag_ts_ms(),
                    sid_d,
                    kind,
                    chunk.len()
                );
                // Task 6: emit 失败 = 取消该帧预留 + 关会话闸 + 唤醒等待者
                //(由 gated dispatcher 执行),这里只上报零内容诊断,不
                // spin / 不重试。
                let emit_result = app_d.emit(
                    "shell:output",
                    ShellOutputPayload {
                        session_id: sid_d.clone(),
                        kind: kind.to_string(),
                        // Round-105: emit the raw PTY bytes (base64 as of
                        // M-perf-1 / v2.1.10 — see ShellOutputPayload). The
                        // frontend decodes to Uint8Array and passes it to
                        // xterm.write. xterm's own Utf8ToUtf32 decoder
                        // reassembles split multi-byte sequences across
                        // chunks; doing String::from_utf8_lossy per chunk
                        // here would turn the leading bytes of a split
                        // codepoint (e.g. U+2500 = E2 94 80 in Claude
                        // Code's banner) into U+FFFD and lose the original.
                        data: base64::engine::general_purpose::STANDARD.encode(chunk),
                        // Task 6: 帧 credit 元数据(十进制字符串);
                        // EOF/control 帧 credit=None → 字段缺席。
                        seq: credit.map(|c| c.seq.to_string()),
                        raw_bytes: credit.map(|c| c.raw_bytes.to_string()),
                        agy_query: None,
                    },
                );
                if let Err(e) = emit_result {
                    if cfg!(debug_assertions) {
                        eprintln!(
                            "[YH-PTY] emit failed, closing parser credit gate: session={} err={}",
                            sid_d, e
                        );
                    }
                    return Err(());
                }
                // Scrollback append — AFTER the emit so disk latency never
                // delays the live render. Runs on this dispatcher thread
                // (not the main thread, not an IPC handler), via
                // append_scrollback_for_session so flushed_bytes & PendingFence
                // stay exact even when scrollback_enabled is false, and
                // superseded sessions drop late chunks with zero disk write.
                if kind == "stdout" {
                    if let Some(pipe) = scrollback_pipe_d.as_deref() {
                        let enabled = scrollback_enabled_d.load(Ordering::SeqCst);
                        if let Err(e) = append_scrollback_for_session(pipe, chunk, enabled) {
                            if cfg!(debug_assertions) {
                                eprintln!(
                                    "[YH-PTY] scrollback append failed for tab {}: {e}",
                                    pipe.tab_id
                                );
                            }
                        }
                    }
                }
                // Task 2 (2026-08-09): feed the LLM-facing cleaned history. Same
                // thread, after scrollback — in-memory O(chunk) only. Best-effort:
                // a poisoned lock must not kill the dispatcher.
                if kind == "stdout" {
                    if let Some(tab_id) = history_tab_id_d.as_deref() {
                        if let Some(output) = &history_output {
                            if let Some(panic) = output.feed(chunk) {
                                note_screen_panic(tab_id, panic);
                            }
                        }
                    }
                }
                Ok(())
            },
        );
    });

    // —— reader 线程:独占读 PTY ——
    //
    // round-114 (P1-9): bump the read buffer from 4 KiB to 64 KiB.
    // The PTY kernel buffer on macOS is typically 16+ KiB, so a
    // single 64 KiB read fills almost completely. Pre-fix, every
    // 4 KiB chunk triggered: an allocation (`buf[..n].to_vec()`),
    // a channel send, and a downstream dispatcher round-trip —
    // totaling ~256 cycles/sec per tab for 1 MiB/s output. With
    // 64 KiB reads that's ~16 cycles/sec per tab (16× reduction
    // in channel-send + Vec-alloc overhead), which compounds
    // across N tabs.
    //
    // Trade-off: each chunk may now carry multiple ANSI escape
    // sequences worth of bytes, but the OSC 7 scanner / xterm
    // writer both already operate byte-by-byte — they handle
    // arbitrary-size chunks.
    //
    // The channel is a bounded `sync_channel` (CHUNKS_CHANNEL_BOUND):
    // `send` BLOCKS when the dispatcher falls behind, which is the
    // intended backpressure (kernel PTY buffer fills → child pauses
    // in write(2)); `Err` still means the dispatcher side is gone
    // (EOF / session teardown) and is handled by the same `break`.
    let agy_display_reader = agy_display.clone();
    let alive_reader = alive.clone();
    let writers_reader = state.terminal_writers.clone();
    let tab_reader = history_tab_id.clone();
    let app_reader = app.clone();
    let sid_reader = session_id.clone();
    let scrollback_pipe_r = scrollback_pipe.clone();
    #[cfg(unix)]
    let reader_poll_fd = scrollback_pipe
        .as_ref()
        .and_then(|_| dup_reader_poll_fd(pair.master.as_ref()));
    thread::spawn(move || {
        #[cfg(unix)]
        use std::os::fd::AsFd;

        let mut buf = [0u8; 64 * 1024];
        let mut agy_osc = AgyOscFilter::default();
        loop {
            let mut busy_guard: Option<ReaderBusyGuard<'_>> = None;
            #[cfg(unix)]
            if let Some(poll_fd) = reader_poll_fd.as_ref() {
                if !wait_pty_master_readable(poll_fd.as_fd()) {
                    break;
                }
                // 先于 read(2) 抽空内核 PTY 缓冲将 reader_busy_seq 翻奇；
                // RAII 守卫保证 Ok(0)/Err/break/continue/panic 均精确翻回偶数。
                busy_guard = scrollback_pipe_r.as_deref().map(ReaderBusyGuard::enter);
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if busy_guard.is_none() {
                        busy_guard = scrollback_pipe_r.as_deref().map(ReaderBusyGuard::enter);
                    }
                    // 先窄化 OSC 7501，使自由字段不会进入 live output、
                    // scrollback 或 terminal_read，也不改变前端的 ACK 字节口径。
                    let (output, report) = agy_osc.strip_with_candidate(&buf[..n], || {
                        agy_status::sample_candidate(
                            &writers_reader,
                            tab_reader.as_deref()?,
                            &alive_reader,
                        )
                    });
                    let query = agy_osc.take_query();
                    if report.is_some() || query.is_some() {
                        let reply = {
                            let mut status = agy_display_reader.lock();
                            if let Some(report) = report {
                                status.record(report);
                            }
                            query.and_then(|origin| status.register_query(origin))
                        };
                        if let Some(query) = reply {
                            // 只发原 session 的控制帧，早于同块可能紧随的 DA 查询。
                            let _ = app_reader.emit(
                                "shell:output",
                                ShellOutputPayload {
                                    session_id: sid_reader.clone(),
                                    kind: "agy_query".into(),
                                    data: String::new(),
                                    seq: None,
                                    raw_bytes: None,
                                    agy_query: Some(query),
                                },
                            );
                        }
                    }
                    if let Some(pipe) = scrollback_pipe_r.as_deref() {
                        if !send_chunk_while_reader_busy(pipe, &chunks_tx, output) {
                            break;
                        }
                    } else if !output.is_empty() && chunks_tx.send(output).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
            drop(busy_guard);
        }
        drop(chunks_tx);
    });

    #[cfg(feature = "isolated-test")]
    let writer: Box<dyn std::io::Write + Send> =
        Box::new(kaya_core::g2_safety_audit::AuditPtyWriter::new(
            writer,
            input_domain.registration_id().to_string(),
            session_id.clone(),
            entry_tab_id.clone(),
        ));
    if let Some(hist_entry) = session_history_entry {
        state
            .session_histories
            .lock()
            .insert(session_id.clone(), hist_entry);
    }
    state
        .baked_agy_resume_commands
        .lock()
        .insert(session_id.clone(), baked_agy_resume_command);
    // Task 4: 注册即移交所有权,守卫解除(按值消费,之后不存在第二
    // 次清理;正常 close 由 close_shell_session 独家负责)。
    let (child, init_dir) = startup_ownership.disarm();
    let observation_update = state.begin_observation_source_update();
    let _hosted_el = state.hosted_entries_lock.lock();
    if let Some(tab_id) = entry_tab_id.as_deref() {
        hosted_tauri::prune_placeholder_hosted_entries_locked(&state, tab_id);
    }
    state.sessions.lock().push(PtyEntry {
        launch: args.launch.and_then(agent_launch::Attempt::prepare),
        agy_display,
        session: PtySession {
            id: session_id.clone(),
            master: pair.master,
            // SharedWriter (Arc<Mutex<Box<dyn Write>>>) — write_to_shell
            // clones the handle out from under the global sessions lock
            // and writes AFTER dropping it; see session.rs::SharedWriter.
            writer: Arc::new(Mutex::new(writer)),
            alive,
        },
        tab_id: entry_tab_id,
        scrollback_enabled,
        // Round-91 (PTY C3): 把 child 存进 entry 而不是 `let _child = ...`
        // 让 close_shell_session 能 `child.kill()` 主动终止 SIGHUP-resistant
        // 子进程。Old code 依赖 drop(master) 触发 SIGHUP,某些 nohup
        // / daemon 子进程会忽略 SIGHUP 继续跑。
        child: Mutex::new(Some(child)),
        // Round-91 (PTY C1): zdotdir 也要进 entry,close 时清。
        // Windows 移植 Phase 2:字段同时承载 PowerShell 路径的 init.ps1
        // 所在目录(同为 temp_dir 下的 per-tab kaya-<uuid>/),close 清理
        // 时机与 zshrc 完全一致(close_shell_session remove_dir_all)。
        zdotdir: Mutex::new(Some(init_dir)),
        // per-pane 写入域(2026-10-30):与 writer store 里那条同源 ——
        // 用户终端输入与 LLM terminal_write 必须经同一把域。
        domain: input_domain.clone(),
        hosted_shell_pid: None,
        hosted_pane_id: None,
        #[cfg(unix)]
        hosted_fg_fd: None,
    });
    drop(_hosted_el);
    if let Some(update) = observation_update {
        update.finish(vec![]);
    }

    // Windows首样本就绪前不暴露session_id或注册写通道。共享watcher单飞，
    // 等待不持sessions锁；超时只摘本次真实session，不按tab删除新代资源。
    #[cfg(windows)]
    {
        state.input_identity_wake.notify_one();
        finish_new_session_identity(
            &state,
            &session_id,
            &input_domain,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )?;
    }

    // P1 (2026-08-16): 注册 terminal_write 的写入通道。dup master fd
    // 供 tcgetpgrp 前台进程探测;dup 失败(非 unix/资源耗尽)则该 tab
    // 不进 LLM 写入视野,与 legacy tab_id=None 的处理同级(best-effort)。
    //
    // 2026-08-26(Windows 前台识别):cfg 分流 —— unix 走 dup_master_fd
    // 原样(dup 失败不注册);windows 无 fd 可 dup,改为从会话 shell
    // 子进程取 pid 构造 FgDetectFd(子树匹配识别,见 running.rs),
    // 并且**总是注册** WriterEntry:pid 不可得时 from_shell_pid(None),
    // detect 走 Unavailable fail-closed,速率预算/授权卡片路径与 unix
    // 保持注册语义一致。
    #[cfg(not(windows))]
    if let Some(tab_id) = history_tab_id.as_deref() {
        let observation_update = state.begin_observation_source_update();
        // 一次短锁内完成 dup/取 pid + 句柄 clone(锁内零 IO;dup 与
        // process_id 都是廉价 syscall/字段读)。
        let writer_entry = {
            let sessions = state.sessions.lock();
            sessions
                .iter()
                .find(|e| e.session.id == session_id)
                .and_then(make_writer_entry)
        };
        if let Some(entry) = writer_entry {
            state.terminal_writers.insert(tab_id.to_string(), entry);
        }
        if let Some(update) = observation_update {
            update.finish(vec![]);
        }
    }

    #[cfg(windows)]
    state.input_identity_wake.notify_one();
    Ok(CreateSessionResult::cold(session_id))
}

fn has_live_session_for_tab(sessions: &Mutex<Vec<PtyEntry>>, tab_id: &str) -> bool {
    sessions
        .lock()
        .iter()
        .any(|other| other.tab_id.as_deref() == Some(tab_id))
}

/// 按会话身份精准回收已移出 `sessions` 的关联资源（#13）：
/// 绝不误删重连后同一 `tab_id` 上新会话的 history、writer、control_grant、
/// 活跃 scrollback pipe 或代次基线；每步清理前均现场复核 `sessions` 与 `terminal_writers`，
/// 消除释放 `sessions` 锁后的替换竞态（TOCTOU）。
fn cleanup_removed_session_resources(
    state: &PtyState,
    tab_id: &str,
    owner_id: &str,
    domain: &Arc<kaya_core::pty::PaneWriteDomain>,
    writer: &kaya_core::pty::session::SharedWriter,
    removed_hist: Option<&Arc<std::sync::Mutex<TerminalHistoryEntry>>>,
) {
    // 1) terminal_history: 绝不持 map 锁去 lock 内层 TerminalHistoryEntry，
    //    也绝不反向持 map 锁去取 sessions 锁（resize_shell 锁序为 sessions -> terminal_history）；
    //    仅当当前表项与本 session 注册的 Arc 指针一致，或合成条目无 hist 记录且
    //    现场在 sessions 锁内确认该 tab 已无活跃会话与在位 writer 时才移除。
    match removed_hist {
        Some(expected) => {
            if let Ok(mut g) = state.terminal_history.lock() {
                if g.get(tab_id).is_some_and(|cur| Arc::ptr_eq(cur, expected)) {
                    g.remove(tab_id);
                }
            }
        }
        None => {
            let sessions = state.sessions.lock();
            let has_live = sessions
                .iter()
                .any(|other| other.tab_id.as_deref() == Some(tab_id));
            if !has_live && state.terminal_writers.handles(tab_id).is_none() {
                if let Ok(mut g) = state.terminal_history.lock() {
                    g.remove(tab_id);
                }
            }
        }
    }
    // 2) terminal_writers: 仅当 domain 与 writer 指针均匹配时注销。
    let writer_removed = state
        .terminal_writers
        .remove_if_matches(tab_id, domain, writer);
    // 3) control_grants: 仅当实际移除了当前 writer，或现场在 sessions 锁内确认该 tab
    //    既无活跃会话也无在位 writer 时撤销，防止释放 sessions 锁后误撤新会话 S2 授权。
    if writer_removed {
        kaya_core::llm::control_grants::revoke(&state.control_grants, tab_id);
    } else {
        let sessions = state.sessions.lock();
        let has_live = sessions
            .iter()
            .any(|other| other.tab_id.as_deref() == Some(tab_id));
        if !has_live && state.terminal_writers.handles(tab_id).is_none() {
            kaya_core::llm::control_grants::revoke(&state.control_grants, tab_id);
        }
    }
    // 4) scrollback pipe 与代次基线: 在 SCROLLBACK_APPEND_LOCK 内按 owner_id 精准退役；
    //    注意在 sessions 锁外复核后再进入 SCROLLBACK_APPEND_LOCK，严守单向锁序。
    let clear_unowned = !has_live_session_for_tab(&state.sessions, tab_id)
        && state.terminal_writers.handles(tab_id).is_none();
    retire_scrollback_session(tab_id, owner_id, clear_unowned);
}

#[cfg(any(windows, test))]
fn finish_new_session_identity(
    state: &PtyState,
    session_id: &str,
    domain: &Arc<kaya_core::pty::PaneWriteDomain>,
    deadline: std::time::Instant,
) -> Result<(), String> {
    let ready = domain.wait_input_identity(deadline);
    let observation_update = state.begin_observation_source_update();
    let removed = {
        let mut sessions = state.sessions.lock();
        let index = sessions
            .iter()
            .position(|entry| entry.session.id == session_id && Arc::ptr_eq(&entry.domain, domain));
        match index {
            Some(index) if ready && sessions[index].session.alive.load(Ordering::SeqCst) => {
                let entry = &sessions[index];
                if let Some(tab_id) = &entry.tab_id {
                    if let Some(writer) = make_writer_entry(entry) {
                        state.terminal_writers.insert(tab_id.clone(), writer);
                    }
                }
                if let Some(update) = observation_update {
                    update.finish(vec![]);
                }
                return Ok(());
            }
            Some(index) => Some(sessions.remove(index)),
            None => None,
        }
    };
    if let Some(update) = observation_update {
        update.finish(vec![]);
    }
    state.parser_ledger.close_session(session_id);
    let removed_hist = state.session_histories.lock().remove(session_id);
    state.baked_agy_resume_commands.lock().remove(session_id);
    if let Some(entry) = removed {
        entry.session.alive.store(false, Ordering::SeqCst);
        if let Some(tab_id) = entry.tab_id.as_deref() {
            cleanup_removed_session_resources(
                state,
                tab_id,
                entry.domain.registration_id(),
                &entry.domain,
                &entry.session.writer,
                removed_hist.as_ref(),
            );
        }
        // 不在IPC上等待可能卡住的child reap；entry已从所有采样入口摘除。
        std::thread::spawn(move || {
            let mut child = entry.child.lock().take();
            if let Some(child) = child.as_mut() {
                let _ = child.kill();
            }
            if let Some(dir) = entry.zdotdir.lock().take() {
                let _ = std::fs::remove_dir_all(dir);
            }
            if let Some(mut child) = child {
                let _ = child.wait();
            }
        });
    }
    Err("shell_input_identity_not_ready".to_string())
}

// B 工作流复审(2026-08-16):顶层 `session_id` 参数必须显式
// rename_all = "snake_case" —— tauri-macros 2.x 默认把顶层参数
// wire 键转 camelCase(`sessionId`),前端 tauri.ts::closeShellSession
// 发的是 `{ session_id }`。此前该断线被 terminalTabs.ts 的
// `.catch(() => {})` 完全吞掉:每次关 tab 都不清 PtyEntry —— zsh
// 子进程不 kill、PTY master FD 不关、/tmp/kaya-<uuid>/ zdotdir 不删,
// 直到 app 退出才由 OS 回收。回归锁见 close_shell_session_ipc_tests。
#[tauri::command(rename_all = "snake_case")]
pub async fn close_shell_session(
    state: State<'_, PtyState>,
    session_id: String,
) -> Result<(), String> {
    // Round-91 (PTY C1+C3): 显式 cleanup zdotdir + kill child,不要
    // 依赖 drop(master) 触发 SIGHUP。retain 把目标 entry drop 之前
    // 先 take 出 child + zdotdir,跑完清理再 retain 掉。
    type CleanupPair = (
        Option<Box<dyn portable_pty::Child + Send>>,
        Option<std::path::PathBuf>,
    );
    struct RemovedSessionMeta {
        tab_id: String,
        owner_id: String,
        domain: Arc<kaya_core::pty::PaneWriteDomain>,
        writer: kaya_core::pty::session::SharedWriter,
    }
    // Scope the parking_lot MutexGuard so it does NOT span the
    // `await` below — parking_lot's guard is `!Send` and Tauri's
    // `#[tauri::command]` async fn requires the future to be
    // `Send`. The `let mut sessions` binding would otherwise be
    // "live" for Send analysis even after `drop(sessions)`. Inner
    // block ends the binding before we enter the await loop.
    let mut to_cleanup: Vec<CleanupPair> = Vec::new();
    // Task 2 (2026-08-09, terminal_read): retain 时顺手拿出该 session 的
    // tab_id 与身份信息,guard 释放后按身份精准清理关联资源(EOF 路径
    // 由前端 closeTab 最终也走此命令,无需单独处理)。
    // Task 6: 无论会话是否仍在注册表(legacy / emit 失败路径),close
    // 都清其 parser credit 台账 —— 精确归还全部未消费信用并唤醒
    // 等待者;幂等,不影响其它会话。
    let unmatched_hosted = match hosted_tauri::prepare_close_hosted_session(&state, &session_id) {
        hosted_tauri::HostedClosePrep::FallthroughInProcess { unmatched_hosted } => {
            unmatched_hosted
        }
        prep => {
            hosted_tauri::finish_close_hosted(&state, &session_id, prep).await;
            return Ok(());
        }
    };
    let mut raced_hosted = false;
    let mut removed_meta: Option<RemovedSessionMeta> = None;
    let observation_update = state.begin_observation_source_update();
    {
        let mut sessions = state.sessions.lock();
        sessions.retain(|entry| {
            if entry.session.id == session_id {
                if entry.hosted_pane_id.is_some() {
                    raced_hosted = true;
                    return true;
                }
                let child = entry.child.lock().take();
                let zdot = entry.zdotdir.lock().take();
                to_cleanup.push((child, zdot));
                if let Some(tab_id) = entry.tab_id.clone() {
                    removed_meta = Some(RemovedSessionMeta {
                        tab_id,
                        owner_id: entry.domain.registration_id().to_owned(),
                        domain: entry.domain.clone(),
                        writer: entry.session.writer.clone(),
                    });
                }
                false
            } else {
                true
            }
        });
    } // sessions guard dropped here
    if raced_hosted {
        if let Some(update) = observation_update {
            update.finish(vec![]);
        }
        let prep = hosted_tauri::prepare_close_hosted_session(&state, &session_id);
        hosted_tauri::finish_close_hosted(&state, &session_id, prep).await;
        return Ok(());
    }
    state.parser_ledger.close_session(&session_id);
    let removed_hist = state.session_histories.lock().remove(&session_id);
    state.baked_agy_resume_commands.lock().remove(&session_id);
    if let Some(meta) = removed_meta {
        cleanup_removed_session_resources(
            &state,
            &meta.tab_id,
            &meta.owner_id,
            &meta.domain,
            &meta.writer,
            removed_hist.as_ref(),
        );
    }
    if let Some(update) = observation_update {
        update.finish(vec![]);
    }
    if to_cleanup.is_empty() && unmatched_hosted.is_some() {
        hosted_tauri::finish_close_hosted(
            &state,
            &session_id,
            hosted_tauri::HostedClosePrep::FallthroughInProcess { unmatched_hosted },
        )
        .await;
    }
    for (child_opt, zdot_opt) in to_cleanup {
        if let Some(mut c) = child_opt {
            // 显式 kill —— SIGHUP-resistant 子进程(nohup / daemon)
            // 也会被 SIGKILL 终止。
            //
            // Round-119 (history restart fix #6): portable-pty's
            // `Child::wait` is blocking (reads from the kernel reaper
            // fd via SIGCHLD). The IPC MUST await the child reap
            // BEFORE returning — otherwise the JS-side
            // `await appendTabHistoryToGlobal` (called from closeTab
            // right after this IPC resolves) may read the HISTFILE
            // while zsh is still in its SIGHUP handler and hasn't
            // finished flushing. The race is timing-dependent (fast
            // SSDs hide it, slow disks / iCloud-synced dirs expose
            // it), and the worst-case outcome is silent loss of the
            // last few commands. Round-119 review (#4): the previous
            // `spawn_blocking(|| c.wait())` was fire-and-forget —
            // `spawn_blocking` only SCHEDULES the wait on a worker
            // thread, the IPC handler returns to JS in microseconds
            // regardless. The fix is to make `close_shell_session`
            // `async` (Tauri 2 supports async commands) and `await`
            // the JoinHandle so the IPC only resolves after the
            // kernel reaps the child. While waiting, the Tauri
            // dispatcher thread is free to serve other IPCs.
            let _ = c.kill();
            tauri::async_runtime::spawn_blocking(move || {
                let _ = c.wait();
            })
            .await
            .map_err(|e| format!("close_shell_session: child wait join error: {e}"))?;
        }
        if let Some(z) = zdot_opt {
            if let Err(e) = std::fs::remove_dir_all(&z) {
                eprintln!(
                    "[YH-PTY] round-91: remove_dir_all({}) failed: {e}",
                    z.display()
                );
            }
        }
    }
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn detach_shell_ui(state: State<'_, PtyState>, session_id: String) -> Result<(), String> {
    hosted_tauri::detach_shell_ui_impl(&state, &session_id).await
}

#[tauri::command]
pub fn read_live_attach_snapshot(
    state: State<'_, PtyState>,
    args: hosted_snapshot::ReadLiveAttachSnapshotArgs,
) -> Result<hosted_snapshot::LiveAttachChunk, String> {
    state
        .live_snapshots
        .read_chunk(&args.snapshot_id, args.offset)
}

#[tauri::command]
pub fn discard_live_attach_snapshot(
    state: State<'_, PtyState>,
    args: hosted_snapshot::DiscardLiveAttachSnapshotArgs,
) -> Result<(), String> {
    let _ = state.live_snapshots.discard(&args.snapshot_id);
    Ok(())
}

#[tauri::command]
pub fn pty_host_status(state: State<'_, PtyState>) -> hosted_snapshot::PtyHostStatusDto {
    state.hosted().status_dto()
}

#[tauri::command]
pub async fn pty_host_shutdown_all(state: State<'_, PtyState>) -> Result<u32, String> {
    hosted_tauri::pty_host_shutdown_all_impl(&state).await
}

#[tauri::command]
pub async fn pty_host_retry_connect(
    state: State<'_, PtyState>,
) -> Result<hosted_snapshot::PtyHostStatusDto, String> {
    hosted_tauri::pty_host_retry_connect_impl(&state).await
}

/// 启动期按平台与上线围栏初始化托管 PTY 运行时并执行 Phase-1 静默后端附着（零 `SIGWINCH`）。
/// `HOSTED_PTY_ROLLOUT_ENABLED == false`、非 macOS 或隔离验收（`KAYA_VERIFY_MANIFEST`）时严格返回 `false`。
pub(crate) fn init_hosted_pty_at_boot(
    state: &PtyState,
    home: &std::path::Path,
    tmp_root: &std::path::Path,
    resource_dir: Option<std::path::PathBuf>,
    rollout_override: Option<bool>,
    verify_manifest_present: bool,
) -> bool {
    init_hosted_pty_at_boot_with_artifact(
        state,
        home,
        tmp_root,
        || crate::pty_host_client::resolve_pty_host_artifact(resource_dir),
        rollout_override,
        verify_manifest_present,
    )
}

pub(crate) fn init_hosted_pty_at_boot_with_artifact(
    state: &PtyState,
    home: &std::path::Path,
    tmp_root: &std::path::Path,
    resolve_artifact: impl FnOnce() -> Option<crate::pty_host_client::PtyHostArtifact>,
    rollout_override: Option<bool>,
    verify_manifest_present: bool,
) -> bool {
    if !crate::pty_host_client::pty_host_runtime_allowed(rollout_override, verify_manifest_present)
    {
        return false;
    }
    #[cfg(unix)]
    {
        let paths = crate::pty_host_client::manager::PtyHostPaths::for_home(home, tmp_root);
        let artifact = resolve_artifact();
        let rt = hosted::HostedRuntime::new_enabled(
            paths,
            artifact,
            env!("CARGO_PKG_VERSION").to_owned(),
        );
        state.install_hosted_runtime(rt);
        let catalog = resume_catalog(state);
        let attached = state.hosted().backend_attach_surviving_sessions(&catalog);
        hosted_tauri::install_boot_attached_entries(state, attached);
        true
    }
    #[cfg(not(unix))]
    {
        let _ = (state, home, tmp_root, resolve_artifact);
        false
    }
}

#[derive(Clone)]
struct InputReceipt {
    launch: Option<agent_launch::LaunchRecord>,
    agy_display: Arc<Mutex<AgyDisplay>>,
    writer: kaya_core::pty::session::SharedWriter,
    domain: std::sync::Arc<kaya_core::pty::PaneWriteDomain>,
    alive: Arc<AtomicBool>,
    tab_id: Option<String>,
    fd: Arc<kaya_core::pty::FgDetectFd>,
    shell_pid: Option<u32>,
    #[cfg(windows)]
    init_dir: Option<std::path::PathBuf>,
    baked_agy_resume_command: Option<String>,
}

enum InputReceiptError {
    Busy(Option<std::sync::Arc<kaya_core::pty::PaneWriteDomain>>),
    Missing,
}

impl std::fmt::Debug for InputReceiptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(_) => formatter.write_str("Busy"),
            Self::Missing => formatter.write_str("Missing"),
        }
    }
}

fn input_receipt(state: &PtyState, session_id: &str) -> Result<InputReceipt, InputReceiptError> {
    let sessions = state
        .sessions
        .try_lock()
        .ok_or(InputReceiptError::Busy(None))?;
    let entry = sessions
        .iter()
        .find(|entry| entry.session.id == session_id)
        .ok_or(InputReceiptError::Missing)?;
    let shell_pid = if entry.hosted_pane_id.is_some() {
        entry.hosted_shell_pid
    } else {
        entry
            .child
            .try_lock()
            .and_then(|child| child.as_ref().and_then(|process| process.process_id()))
    };
    let fd = input_fd_for_receipt(&state, entry)
        .ok_or_else(|| InputReceiptError::Busy(Some(entry.domain.clone())))?;
    let baked_agy_resume_command = state
        .baked_agy_resume_commands
        .try_lock()
        .ok_or_else(|| InputReceiptError::Busy(Some(entry.domain.clone())))?
        .get(session_id)
        .cloned()
        .flatten();
    Ok(InputReceipt {
        launch: entry.launch.clone(),
        agy_display: entry.agy_display.clone(),
        writer: entry.session.writer.clone(),
        domain: entry.domain.clone(),
        alive: entry.session.alive.clone(),
        tab_id: entry.tab_id.clone(),
        fd: Arc::new(fd),
        shell_pid,
        #[cfg(windows)]
        init_dir: entry.zdotdir.try_lock().and_then(|path| path.clone()),
        baked_agy_resume_command,
    })
}

fn resume_shell_command(command: &str) -> bool {
    let base = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let lower = base.to_ascii_lowercase();
    matches!(
        lower.strip_suffix(".exe").unwrap_or(&lower),
        "sh" | "bash" | "zsh" | "pwsh" | "powershell"
    )
}

fn shell_subtree_idle(root_pid: i32, rows: &[kaya_core::agents::running::ProcRow]) -> bool {
    let Some(root) = rows.iter().find(|row| row.pid == root_pid) else {
        return false;
    };
    if !root
        .tokens
        .first()
        .is_some_and(|command| resume_shell_command(command))
    {
        return false;
    }
    let mut descendants = std::collections::BTreeSet::from([root_pid]);
    loop {
        let previous = descendants.len();
        let added: Vec<i32> = rows
            .iter()
            .filter(|row| descendants.contains(&row.ppid))
            .map(|row| row.pid)
            .collect();
        descendants.extend(added);
        if descendants.len() == previous {
            return descendants.len() == 1;
        }
    }
}

fn shell_is_idle(
    fd: &kaya_core::pty::FgDetectFd,
    shell_pid: Option<u32>,
    rows: &[kaya_core::agents::running::ProcRow],
) -> bool {
    let Some(shell_pid) = shell_pid else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: fd 在调用期间保持有效的 PTY master 描述符，不转移所有权。
        let foreground = unsafe { libc::tcgetpgrp(fd.as_fd().as_raw_fd()) };
        foreground >= 0
            && foreground == shell_pid as i32
            && shell_subtree_idle(shell_pid as i32, rows)
    }
    #[cfg(not(unix))]
    {
        shell_subtree_idle(shell_pid as i32, rows)
    }
}

/// 独立 shell truth / 复验：同一真实 PTY 前后台 shell 且无后代，
/// 以前后非零 OS 身份与 writer 登记绑定，不消费或修改任何输入。
#[cfg(all(feature = "isolated-test", target_os = "macos"))]
pub(crate) fn verify_idle_shell_identity(
    state: &PtyState,
    pane: &str,
    session: &str,
) -> Option<crate::verify_cold_negative::ProcessIdentity> {
    let before_pty = state.observation_identity(pane)?;
    if before_pty.session_id != session {
        return None;
    }
    let receipt = input_receipt(state, session).ok()?;
    if receipt.tab_id.as_deref() != Some(pane) || !receipt.alive.load(Ordering::SeqCst) {
        return None;
    }
    let shell_pid = i32::try_from(receipt.shell_pid?).ok()?;
    let before = kaya_core::agents::instance::foreground_instance_for_fd(&receipt.fd)?;
    if before.pid != shell_pid || before.pid <= 0 || before.started_at == 0 {
        return None;
    }
    let rows = kaya_core::llm::driving_roster::ps_snapshot();
    if !shell_is_idle(&receipt.fd, receipt.shell_pid, &rows) {
        return None;
    }
    let after = kaya_core::agents::instance::foreground_instance_for_fd(&receipt.fd)?;
    let after_pty = state.observation_identity(pane)?;
    if before != after || before_pty != after_pty || !receipt.alive.load(Ordering::SeqCst) {
        return None;
    }
    Some(crate::verify_cold_negative::ProcessIdentity {
        pid: before.pid,
        started_at: before.started_at,
    })
}

#[derive(Deserialize)]
pub struct ShellInputIdleArgs {
    pub tab_id: String,
    pub session_id: String,
}

#[tauri::command]
pub async fn shell_input_idle(
    state: State<'_, PtyState>,
    args: ShellInputIdleArgs,
) -> Result<bool, String> {
    let Ok(receipt) = input_receipt(&state, &args.session_id) else {
        return Ok(false);
    };
    if receipt.tab_id.as_deref() != Some(args.tab_id.as_str())
        || !receipt.alive.load(Ordering::SeqCst)
    {
        return Ok(false);
    }
    tauri::async_runtime::spawn_blocking(move || {
        shell_is_idle(
            &receipt.fd,
            receipt.shell_pid,
            &kaya_core::llm::driving_roster::ps_snapshot(),
        )
    })
    .await
    .map_err(|_| "join_failed".to_string())
}

#[derive(Deserialize)]
pub struct WriteToShellArgs {
    pub launch: Option<AgentLaunchIdentity>,
    agy_query: Option<AgyQueryIdentity>,
    #[serde(default)]
    pub terminal_report: bool,
    pub session_id: String,
    pub data: String,
    #[serde(default)]
    pub manual_cancel: bool,
    #[serde(default)]
    raw_paste: bool,
    paste_chunk: Option<PasteChunk>,
    pub input_sequence: String,
    #[serde(default)]
    pub require_shell_idle: bool,
    agy_resume_cwd: Option<String>,
    input_source: Option<TerminalInputSource>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TerminalInputSource {
    DirectUi,
    XtermReply,
}

/// 单次输入上限64 KiB；超限可能丢失已有输入的中段，须隔离整批，
/// 不能让后续Enter提交缺损前缀。累计容量另由domain的64票/256 KiB约束。
const MAX_WRITE_BYTES: usize = 64 * 1024;

/// dev-only输出dispatch时间戳；输入正文不进入诊断日志。
#[cfg(debug_assertions)]
fn diag_ts_ms() -> u128 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    EPOCH
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis()
}

#[derive(Clone, serde::Serialize)]
pub struct UserInputResult {
    code: &'static str,
    high_water: Option<String>,
    /// 2026-11-16(#187,向后兼容的可选位):**回包时该域的隔离态 / 本次
    /// 恢复路径**。同一条 `write_domain_busy` wire code 覆盖两种恢复路径,
    /// 前端只能靠这一位说出准确文案。
    ///
    /// - `Some(true)` = 回包时输入域处于隔离态:后续输入会被拒绝,必须
    ///   由**独立人工 Ctrl+C**(或真实 PTY 换代)解除;
    /// - `Some(false)` = 回包时输入域未隔离:本次是「已确认前台换实例」的
    ///   干净拒绝或跨 UID 自动应答被丢弃，零写入，后续输入可继续;
    /// - `None` **不上 wire** = 成功回包、`session_disconnected`(断连不是
    ///   恢复路径判决,即使手上有域也不带)或没有可隔离的域(`Busy(None)`)
    ///   —— 旧前端与旧后端都退守既有保守文案(把两种解释都写出来)。
    ///
    /// 取值是**读域状态**得到的,不是「本次是否新增隔离」:干净拒绝不会
    /// 清除既有隔离,这种回包必须如实报 `true`。错误码、隔离的解除条件与
    /// 写入语义都不因这一位改变。
    #[serde(skip_serializing_if = "Option::is_none")]
    quarantine: Option<bool>,
}

fn input_reply(
    domain: Option<&kaya_core::pty::PaneWriteDomain>,
    code: &'static str,
    quarantine: Option<bool>,
) -> UserInputResult {
    UserInputResult {
        code,
        high_water: domain
            .and_then(|domain| domain.input_high_water())
            .map(|value| value.to_string()),
        quarantine,
    }
}

/// 失败回包的隔离位:**回包时该域的真实隔离态**(2026-11-16,#187 review I1)。
///
/// 不能按「本次是否新增隔离」给值:「干净拒绝」(已确认前台换实例)只说明
/// 本次零写入、没新增隔离,域此前可能已被隔离 —— 那时用户仍需要独立手动
/// Ctrl+C,报 `false` 会让他「直接重试」而输入继续被拒绝。因此这里只读
/// 域状态。`None` 域(没有可隔离对象)= 无判决点,不上 wire。
fn isolation_flag(domain: Option<&kaya_core::pty::PaneWriteDomain>) -> Option<bool> {
    domain.map(|domain| domain.is_quarantined())
}

/// 失败恢复位的**唯一 wire 出口**(2026-11-16,#187 review)。
///
/// - 成功回包(`written`)不是失败判决 → 不上 wire;
/// - `session_disconnected` 是断连语义,不是恢复路径判决:即使调用点手上
///   还有域(会话条目仍在、只是 `alive` 已置 false,且域已被隔离),也一律
///   `None` —— 与 AGENTS.md 的「成功 / `session_disconnected` / 无判决点都
///   不上 wire」一致,前端对该码也不使用此位;
/// - 其余失败(含 `write_domain_busy` 的干净拒绝与真隔离)→ 回包时该域的
///   真实隔离态。
fn recovery_flag(
    code: &'static str,
    domain: Option<&kaya_core::pty::PaneWriteDomain>,
) -> Option<bool> {
    if code == INPUT_WRITTEN_CODE || code == SESSION_DISCONNECTED_CODE {
        return None;
    }
    isolation_flag(domain)
}

/// 同步受付只做有限元数据与分票；真实完成经Channel回报，绝不把受理当写入。
#[tauri::command]
pub fn write_to_shell(
    state: State<'_, PtyState>,
    args: WriteToShellArgs,
    completion: tauri::ipc::Channel<UserInputResult>,
) {
    let deadline = std::time::Instant::now() + USER_WRITE_DOMAIN_WAIT;
    let receipt = match input_receipt(&state, &args.session_id) {
        Ok(receipt) => receipt,
        Err(InputReceiptError::Missing) => {
            let _ = completion.send(input_reply(
                None,
                SESSION_DISCONNECTED_CODE,
                recovery_flag(SESSION_DISCONNECTED_CODE, None),
            ));
            return;
        }
        Err(InputReceiptError::Busy(domain)) => {
            if let Some(ref domain) = domain {
                domain.quarantine_user_input();
            }
            // 无可隔离域(Busy(None))时没有判决点:回 None,前端保留保守
            // 文案,而不是声称「已隔离」。
            let _ = completion.send(input_reply(
                domain.as_deref(),
                USER_WRITE_DOMAIN_BUSY_CODE,
                recovery_flag(USER_WRITE_DOMAIN_BUSY_CODE, domain.as_deref()),
            ));
            return;
        }
    };
    let domain = &receipt.domain;
    let sequence = args
        .input_sequence
        .parse::<u64>()
        .ok()
        .filter(|value| value.to_string() == args.input_sequence);
    let Some(sequence) = sequence else {
        domain.quarantine_user_input();
        let _ = completion.send(input_reply(
            Some(&domain),
            USER_WRITE_DOMAIN_BUSY_CODE,
            recovery_flag(USER_WRITE_DOMAIN_BUSY_CODE, Some(&domain)),
        ));
        return;
    };
    // 与后端同一锁验证seq并分票；此行之前没有ps/sysinfo/库/域等待。
    let marked_paste = args.raw_paste || args.paste_chunk.is_some();
    let recovery = args.manual_cancel
        && !marked_paste
        && args.data.as_bytes() == b"\x03"
        && args.input_source != Some(TerminalInputSource::XtermReply)
        && !args.terminal_report
        && !args.require_shell_idle
        && args.agy_resume_cwd.is_none()
        && args.launch.is_none();
    let agy_reply = args.agy_query.is_some()
        || (args.data == kaya_core::pty::agy_status::TERMINAL_REPLY
            && (args.terminal_report
                || args.input_source == Some(TerminalInputSource::XtermReply)));
    let ticket = if args.raw_paste {
        domain.enqueue_raw_paste(args.data.len(), sequence)
    } else if agy_reply
        || (args.terminal_report
            && args.launch.is_none()
            && !args.manual_cancel
            && !args.require_shell_idle
            && agent_launch::is_terminal_report(&args.data))
    {
        domain.enqueue_terminal_report(args.data.len(), sequence)
    } else {
        domain.enqueue_user_sequenced(args.data.len(), recovery, sequence)
    };
    let Ok(mut ticket) = ticket else {
        let _ = completion.send(input_reply(
            Some(&domain),
            USER_WRITE_DOMAIN_BUSY_CODE,
            recovery_flag(USER_WRITE_DOMAIN_BUSY_CODE, Some(&domain)),
        ));
        return;
    };
    // 标记只属于直接粘贴。矛盾来源也先按普通输入登记序号，不能取得恢复权限。
    if marked_paste
        && (args.input_source != Some(TerminalInputSource::DirectUi)
            || args.data.is_empty()
            || args.manual_cancel
            || args.terminal_report
            || args.require_shell_idle
            || args.launch.is_some()
            || args.agy_resume_cwd.is_some()
            || agy_reply)
    {
        ticket.finish(false);
        let code = USER_WRITE_DOMAIN_BUSY_CODE;
        let _ = completion.send(input_reply(
            Some(domain),
            code,
            recovery_flag(code, Some(domain)),
        ));
        return;
    }
    let catalog =
        (args.agy_resume_cwd.is_some() || args.require_shell_idle).then(|| resume_catalog(&state));
    let expected_agy_resume = catalog.as_ref().and_then(agy_resume::expected_command);
    let agy_resume = args.agy_resume_cwd.is_some()
        || (args.require_shell_idle
            && is_agy_resume_command_data(
                &args.data,
                catalog.as_ref(),
                expected_agy_resume.as_deref(),
            ));
    #[cfg(windows)]
    let baked_agy_resume_mismatch = !agy_resume::windows_baked_command_matches(
        expected_agy_resume.as_deref(),
        receipt.baked_agy_resume_command.as_deref(),
    );
    #[cfg(not(windows))]
    let baked_agy_resume_mismatch = {
        #[cfg(test)]
        {
            state
                .enforce_baked_agy_resume_for_test
                .load(Ordering::SeqCst)
                && !agy_resume::windows_baked_command_matches(
                    expected_agy_resume.as_deref(),
                    receipt.baked_agy_resume_command.as_deref(),
                )
        }
        #[cfg(not(test))]
        {
            false
        }
    };
    if agy_resume
        && (args.agy_resume_cwd.is_none()
            || !args.require_shell_idle
            || expected_agy_resume.as_deref() != Some(args.data.as_str())
            || baked_agy_resume_mismatch
            || args.manual_cancel
            || args.launch.is_some()
            || args.input_source.is_some()
            || args.terminal_report
            || agy_reply)
    {
        ticket.finish_rejected_without_quarantine();
        let code = USER_WRITE_DOMAIN_BUSY_CODE;
        let _ = completion.send(input_reply(
            Some(domain),
            code,
            recovery_flag(code, Some(domain)),
        ));
        return;
    }
    if agy_reply {
        agy_status::deliver_reply(
            &state, receipt, ticket, args, completion, sequence, deadline,
        );
        return;
    }
    if let Some(identity) = args.launch {
        let record = receipt.launch.clone();
        let valid = !args.manual_cancel
            && !args.require_shell_idle
            && args.data.len() <= MAX_WRITE_BYTES
            && receipt.alive.load(Ordering::SeqCst)
            && ticket.first_nonempty()
            && receipt.tab_id.is_some()
            && record
                .as_ref()
                .is_some_and(|record| record.lock().register(&identity));
        if !valid {
            ticket.finish_rejected_without_quarantine();
            let _ = completion.send(input_reply(
                Some(domain),
                agent_launch::NOT_SENT,
                isolation_flag(Some(domain)),
            ));
            return;
        }
        let record = record.unwrap();
        let pane = receipt.tab_id.clone().unwrap();
        let writers = state.terminal_writers.clone();
        let launch_scan_hint = state.launch_scan_hint();
        let reply_domain = domain.clone();
        let cancellation = ticket.cancellation();
        #[cfg(unix)]
        let expected = ticket.input_target(Some(stable_unix_input_identity(|| {
            kaya_core::agents::instance::foreground_instance_for_fd(&receipt.fd)
        })));
        #[cfg(not(unix))]
        let expected = ticket.input_target(None);
        tauri::async_runtime::spawn(async move {
            let task = tauri::async_runtime::spawn_blocking(move || {
                #[cfg(not(test))]
                let catalog = kaya_core::agents::catalog::load_catalog();
                #[cfg(test)]
                let catalog = kaya_core::agents::catalog::load_catalog_from(None);
                let valid = expected.is_some()
                    && identity.permits(&catalog, args.data.as_bytes())
                    && agent_launch::current_pane(&writers, &pane, &receipt.domain, &receipt.alive);
                if !valid {
                    ticket.finish_rejected_without_quarantine();
                    return agent_launch::NOT_SENT;
                }
                let expected = expected.unwrap();
                let Ok(_lease) = ticket.acquire_until(deadline) else {
                    return USER_WRITE_DOMAIN_BUSY_CODE;
                };
                let recheck = receipt.clone();
                let catalog_for_check = catalog.clone();
                let pane_for_check = pane.clone();
                let writers_for_check = writers.clone();
                let shell = expected.clone();
                let result = ticket.write_initial_launch(
                    &receipt.writer,
                    args.data.as_bytes(),
                    deadline,
                    &expected,
                    move || {
                        if !agent_launch::stable_original_shell(
                            &recheck,
                            &shell,
                            &catalog_for_check,
                        ) || !agent_launch::current_pane(
                            &writers_for_check,
                            &pane_for_check,
                            &recheck.domain,
                            &recheck.alive,
                        ) {
                            return false;
                        }
                        kaya_core::remote::peer_agent_access::waiting_tickets()
                            .try_lock()
                            .is_ok_and(|mut tickets| {
                                tickets.retire_for_input(&pane_for_check, Some(&shell));
                                true
                            })
                    },
                );
                match result {
                    Ok(()) => {
                        ticket.finish(true);
                        agent_launch::observe(
                            record,
                            pane,
                            receipt,
                            writers,
                            catalog,
                            launch_scan_hint,
                        );
                        INPUT_WRITTEN_CODE
                    }
                    Err(kaya_core::pty::pane_writer::WriteError::Failed(code))
                        if code == agent_launch::NOT_SENT =>
                    {
                        ticket.finish_rejected_without_quarantine();
                        agent_launch::NOT_SENT
                    }
                    Err(_) => {
                        ticket.finish(false);
                        USER_WRITE_DOMAIN_BUSY_CODE
                    }
                }
            });
            let code = match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), task)
                .await
            {
                Ok(Ok(code)) => code,
                _ => {
                    cancellation.cancel();
                    USER_WRITE_DOMAIN_BUSY_CODE
                }
            };
            let _ = completion.send(input_reply(
                Some(&reply_domain),
                code,
                recovery_flag(code, Some(&reply_domain)),
            ));
        });
        return;
    }
    let InputReceipt {
        writer,
        domain,
        alive,
        tab_id,
        fd,
        shell_pid,
        #[cfg(windows)]
        init_dir,
        baked_agy_resume_command,
        ..
    } = receipt;
    if args.data.len() > MAX_WRITE_BYTES || !alive.load(Ordering::SeqCst) {
        domain.quarantine_user_input();
        let code = if alive.load(Ordering::SeqCst) {
            USER_WRITE_DOMAIN_BUSY_CODE
        } else {
            SESSION_DISCONNECTED_CODE
        };
        // 断连不携带恢复位(即使域刚被隔离):它描述会话状态,不是恢复
        // 路径判决;`recovery_flag` 统一裁决。
        let _ = completion.send(input_reply(
            Some(&domain),
            code,
            recovery_flag(code, Some(&domain)),
        ));
        return;
    }
    // Unix 的受付和持域复验共用同一来源。旧 wire 与程序命令严格采样；
    // xterm 自动应答能观察 EPERM 回退，仅用于确认零写入丢弃。
    #[cfg(all(unix, any(test, target_os = "macos")))]
    let direct_ui = args.input_source == Some(TerminalInputSource::DirectUi)
        && !args.require_shell_idle
        && !args.terminal_report
        && (!args.manual_cancel || recovery);
    #[cfg(unix)]
    let xterm_reply = args.input_source == Some(TerminalInputSource::XtermReply)
        && !args.manual_cancel
        && !args.require_shell_idle;
    #[cfg(all(unix, any(test, target_os = "macos")))]
    let allow_fallback = direct_ui || xterm_reply;
    #[cfg(all(test, unix))]
    let input_sample_override = state.input_sample_override.clone();
    #[cfg(unix)]
    let probe = move |fd: &kaya_core::pty::FgDetectFd| {
        let sample = || {
            #[cfg(test)]
            if let Some(sample) = input_sample_override.as_ref() {
                return sample(sequence, allow_fallback);
            }
            #[cfg(target_os = "macos")]
            if allow_fallback {
                return kaya_core::agents::instance::local_terminal_input_instance_for_fd(fd);
            }
            kaya_core::agents::instance::foreground_instance_for_fd(fd)
                .map(|identity| (identity, false))
        };
        stable_local_input_target(sample, xterm_reply)
    };
    // 分票后 Unix 快采两次；Windows 只读受付时封存的域缓存。
    #[cfg(unix)]
    let expected = match probe(&fd) {
        Ok(target) => ticket.input_target(Some(Some(target))),
        Err(InputValidationError::RejectedBeforeWrite) => {
            ticket.finish_rejected_without_quarantine();
            let code = USER_WRITE_DOMAIN_BUSY_CODE;
            let _ = completion.send(input_reply(
                Some(&domain),
                code,
                recovery_flag(code, Some(&domain)),
            ));
            return;
        }
        Err(InputValidationError::IncompleteInput) => None,
    };
    #[cfg(not(unix))]
    let expected = ticket.input_target(None);
    let Some(expected) = expected else {
        domain.quarantine_user_input();
        let _ = completion.send(input_reply(
            Some(&domain),
            USER_WRITE_DOMAIN_BUSY_CODE,
            recovery_flag(USER_WRITE_DOMAIN_BUSY_CODE, Some(&domain)),
        ));
        return;
    };
    let writers = state.terminal_writers.clone();
    #[cfg(test)]
    let probe_override = state.input_probe_override.clone();
    let cancellation = ticket.cancellation();
    let reply_domain = domain.clone();
    tauri::async_runtime::spawn(async move {
        let task = tauri::async_runtime::spawn_blocking(move || {
            if let Some(cwd) = args.agy_resume_cwd {
                let Some(expected_command) = expected_agy_resume.as_deref() else {
                    ticket.finish_rejected_without_quarantine();
                    return Err(InputDeliveryError::RejectedBeforeWrite);
                };
                let directory = agy_resume::Directory::new(
                    &cwd,
                    #[cfg(windows)]
                    init_dir.as_deref(),
                );
                let Some(directory) = directory else {
                    ticket.finish_rejected_without_quarantine();
                    return Err(InputDeliveryError::RejectedBeforeWrite);
                };
                let Some(command) =
                    directory.command(expected_command, baked_agy_resume_command.as_deref())
                else {
                    ticket.finish_rejected_without_quarantine();
                    return Err(InputDeliveryError::RejectedBeforeWrite);
                };
                let command = command.into_owned();
                let identity = expected.clone();
                let pane = tab_id.clone();
                return deliver_agy_resume(
                    ticket,
                    &writer,
                    command.as_bytes(),
                    deadline,
                    &expected,
                    tab_id.as_deref(),
                    move || {
                        let Some(pane) = pane.as_deref() else {
                            return false;
                        };
                        agent_launch::current_pane(&writers, pane, &domain, &alive)
                            && shell_is_idle(
                                &fd,
                                shell_pid,
                                &kaya_core::llm::driving_roster::ps_snapshot(),
                            )
                            && directory.matches(&fd, shell_pid, &identity)
                    },
                );
            }
            #[cfg(all(not(unix), not(test)))]
            let catalog = kaya_core::agents::catalog::load_catalog();
            #[cfg(all(not(unix), test))]
            let catalog = kaya_core::agents::catalog::load_catalog_from(None);
            deliver_registered_input(
                ticket,
                &writer,
                args.data.as_bytes(),
                deadline,
                &expected,
                tab_id.as_deref(),
                args.paste_chunk,
                |_ticket| {
                    let same_pane = tab_id.as_deref().is_none_or(|id| {
                        writers
                            .write_domain(id)
                            .is_some_and(|(current, _, _, _)| Arc::ptr_eq(&current, &domain))
                    });
                    if !alive.load(Ordering::SeqCst) || !same_pane {
                        return Err(InputValidationError::IncompleteInput);
                    }
                    #[cfg(test)]
                    if let Some(probe) = probe_override.as_ref() {
                        return probe(sequence).ok_or(InputValidationError::IncompleteInput);
                    }
                    #[cfg(unix)]
                    {
                        probe(&fd)
                    }
                    #[cfg(windows)]
                    {
                        let multi = args.paste_chunk.is_some();
                        windows_input_target(_ticket, multi, || {
                            kaya_core::agents::instance::windows_input_sample_for_fd(
                                &fd, &catalog, multi,
                            )
                        })
                    }
                    #[cfg(not(any(unix, windows)))]
                    Err(InputValidationError::IncompleteInput)
                },
                || {
                    !args.require_shell_idle
                        || shell_is_idle(
                            &fd,
                            shell_pid,
                            &kaya_core::llm::driving_roster::ps_snapshot(),
                        )
                },
                args.require_shell_idle,
            )
        });
        // 最外层 IPC 边界:唯一的 wire code / 隔离裁决点
        // (`classify_dispatch_outcome`)。内层 Busy、timeout 与 join 失败都会
        // 走到 `cancellation.cancel()`；已确认的零写入拒绝保留域状态。
        let (code, needs_quarantine) = classify_dispatch_outcome(
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), task).await,
        );
        if needs_quarantine {
            cancellation.cancel();
        }
        // 成功回包不带恢复位(它不是失败判决);失败回包报告**回包时**该域
        // 的真实隔离态 —— 干净拒绝本身不新增隔离,但域此前可能已被隔离,
        // 那种情况仍需要独立手动 Ctrl+C(#187 review I1/I2)。
        let quarantine = recovery_flag(code, Some(&reply_domain));
        let _ = completion.send(input_reply(Some(&reply_domain), code, quarantine));
    });
}

fn is_agy_resume_command_data(
    data: &str,
    catalog: Option<&kaya_core::agents::catalog::Catalog>,
    expected_agy_resume: Option<&str>,
) -> bool {
    if data == "agy -c\r" || expected_agy_resume.is_some_and(|expected| data == expected) {
        return true;
    }
    let trimmed = data.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\r' | '\n'));
    if trimmed == "agy -c" {
        return true;
    }
    let Some(entry) = catalog.and_then(|cat| {
        cat.agents
            .iter()
            .find(|entry| entry.id == kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID)
    }) else {
        return false;
    };
    entry.effective_commands().into_iter().any(|cmd| {
        data.strip_suffix(" -c\r") == Some(cmd)
            || trimmed.strip_suffix(" -c").map(str::trim_end) == Some(cmd)
    })
}

fn resume_catalog(state: &PtyState) -> kaya_core::agents::catalog::Catalog {
    #[cfg(test)]
    if let Some(catalog) = state.catalog_override.as_ref() {
        return catalog.clone();
    }
    #[cfg(test)]
    {
        let _ = state;
        kaya_core::agents::catalog::load_catalog_from(None)
    }
    #[cfg(not(test))]
    {
        let _ = state;
        kaya_core::agents::catalog::load_catalog()
    }
}

fn input_fd_for_receipt(state: &PtyState, entry: &PtyEntry) -> Option<kaya_core::pty::FgDetectFd> {
    #[cfg(test)]
    if state.force_input_fd_missing.load(Ordering::SeqCst) {
        return None;
    }
    let _ = state;
    input_fd(entry)
}

#[cfg(any(not(unix), test))]
fn resolve_non_unix_input_pid(entry: &PtyEntry) -> Option<Option<u32>> {
    if entry.hosted_pane_id.is_some() {
        Some(entry.hosted_shell_pid)
    } else {
        Some(entry.child.try_lock()?.as_ref()?.process_id())
    }
}

fn input_fd(entry: &PtyEntry) -> Option<kaya_core::pty::FgDetectFd> {
    #[cfg(unix)]
    {
        if entry.hosted_pane_id.is_some() {
            entry
                .hosted_fg_fd
                .as_ref()
                .and_then(kaya_core::pty::FgDetectFd::try_clone)
        } else {
            kaya_core::pty::dup_master_fd(entry.session.master.as_ref())
        }
    }
    #[cfg(not(unix))]
    {
        Some(kaya_core::pty::FgDetectFd::from_shell_pid(
            resolve_non_unix_input_pid(entry)?,
        ))
    }
}

#[cfg(all(test, unix))]
fn fast_input_identity(fd: &kaya_core::pty::FgDetectFd) -> Option<String> {
    stable_unix_input_identity(|| kaya_core::agents::instance::foreground_instance_for_fd(fd))
}

#[cfg(any(windows, test))]
fn windows_input_target(
    ticket: &UserInputTicket,
    multi: bool,
    sample: impl FnMut() -> Option<WindowsInputSample>,
) -> Result<String, InputValidationError> {
    let current =
        WindowsInputSample::stable(sample).ok_or(InputValidationError::IncompleteInput)?;
    if multi {
        let (Some(expected), Some(actual)) =
            (ticket.windows_paste_tree(), current.paste_tree.as_ref())
        else {
            return Err(InputValidationError::IncompleteInput);
        };
        if expected != actual {
            return Err(InputValidationError::RejectedBeforeWrite);
        }
    }
    Ok(current.target.generation())
}

#[cfg(unix)]
fn stable_local_input_target(
    mut sample: impl FnMut() -> Option<(kaya_core::agents::instance::InstanceIdentity, bool)>,
    xterm_reply: bool,
) -> Result<String, InputValidationError> {
    let Some((before, before_fallback)) = sample() else {
        return Err(InputValidationError::IncompleteInput);
    };
    let Some((after, after_fallback)) = sample() else {
        return Err(InputValidationError::IncompleteInput);
    };
    if before != after || after.pid <= 0 || after.started_at == 0 {
        return Err(InputValidationError::IncompleteInput);
    }
    if xterm_reply && (before_fallback || after_fallback) {
        return Err(InputValidationError::RejectedBeforeWrite);
    }
    Ok(after.generation())
}

#[cfg(unix)]
fn stable_unix_input_identity(
    mut probe: impl FnMut() -> Option<kaya_core::agents::instance::InstanceIdentity>,
) -> Option<String> {
    let before = probe()?;
    let after = probe()?;
    (before == after && after.started_at != 0).then(|| after.generation())
}

/// 输入投递失败的内部分类(2026-11-15 #184 收口)。
///
/// 内部只比较枚举;wire code 只在最外层 IPC 边界(`write_to_shell` 的
/// 回包)生成,且与既有字符串逐字一致(wire 不变)。此前用字符串
/// sentinel 精确比较,任何给返回值加后缀的改动都会静默退化成
/// 「需要 Ctrl+C 的保守隔离」分支。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputDeliveryError {
    /// 已确认前台换实例或跨 UID 自动应答:本票零写入，后续输入可继续。
    RejectedBeforeWrite,
    /// 未确认(身份不可得 / 非 idle / 域超时 / 写失败):保守隔离。
    Busy,
}

impl InputDeliveryError {
    /// 唯一生成 wire code 的位置。`RejectedBeforeWrite` 与 `Busy`
    /// 共用同一个既有 code(前端契约不变;恢复路径的差别由回包里的
    /// 可选 `quarantine` 位表达),区别只在是否隔离。
    fn wire_code(self) -> &'static str {
        USER_WRITE_DOMAIN_BUSY_CODE
    }
}

/// 内部诊断文案(不进 wire)。保留既有 `code:文案` 形状,便于本地排查。
impl std::fmt::Display for InputDeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RejectedBeforeWrite => f.write_str("input_rejected_before_write"),
            Self::Busy => write!(f, "{USER_WRITE_DOMAIN_BUSY_CODE}:{USER_WRITE_DOMAIN_BUSY}"),
        }
    }
}

/// 输入真实写完的 wire code(成功回包)。`quarantine` 是失败恢复位,成功
/// 回包不得携带它。
const INPUT_WRITTEN_CODE: &str = "written";

/// 断连 wire code。它是会话状态而不是恢复路径判决,回包同样不携带
/// `quarantine`(即使调用点手上还有已隔离的域)。
const SESSION_DISCONNECTED_CODE: &str = "session_disconnected";

/// 内层投递结果 → (wire code, 是否需要**外层**隔离)。
///
/// 已确认前台换实例或跨 UID 自动应答是零写入拒绝，后续输入仍可继续。
/// `Busy`(身份不可得 / 非 idle / 域争用 / 写失败)一律要求隔离
/// —— 外层不假设内层已经自己 quarantine 过(域代际变化、票已结束等
/// 情况下内层收口可能不再生效),围栏宁可多一道。
fn classify_delivery(result: Result<(), InputDeliveryError>) -> (&'static str, bool) {
    match result {
        Ok(()) => (INPUT_WRITTEN_CODE, false),
        Err(error @ InputDeliveryError::RejectedBeforeWrite) => (error.wire_code(), false),
        Err(InputDeliveryError::Busy) => (InputDeliveryError::Busy.wire_code(), true),
    }
}

/// 最外层分类:唯一的 wire code / 隔离裁决点。
///
/// - 内层 `Ok` → `written`,不隔离;
/// - 内层 `RejectedBeforeWrite` → busy code,**不隔离**(干净拒绝);
/// - 内层 `Busy`(acquire / write / validation IncompleteInput)→ 隔离;
/// - timeout / join 失败(panic、取消)→ 隔离 —— 任务可能仍横在域里。
///
/// join 错误类型对泛型开放:生产走 `tauri::async_runtime` 的包装错误,
/// 测试用 tokio 的 `JoinError`,两者都只表达「任务没有正常返回」。
fn classify_dispatch_outcome<E>(
    outcome: Result<Result<Result<(), InputDeliveryError>, E>, tokio::time::error::Elapsed>,
) -> (&'static str, bool) {
    match outcome {
        Ok(Ok(inner)) => classify_delivery(inner),
        Ok(Err(_)) | Err(_) => (InputDeliveryError::Busy.wire_code(), true),
    }
}

impl From<InputValidationError> for InputDeliveryError {
    fn from(error: InputValidationError) -> Self {
        match error {
            InputValidationError::RejectedBeforeWrite => Self::RejectedBeforeWrite,
            InputValidationError::IncompleteInput => Self::Busy,
        }
    }
}

fn check_registered_input_target(
    expected: &str,
    current: impl FnOnce() -> Result<String, InputValidationError>,
    shell_idle: bool,
) -> Result<(), InputValidationError> {
    if !shell_idle {
        return Err(InputValidationError::IncompleteInput);
    }
    if current()? == expected {
        Ok(())
    } else {
        Err(InputValidationError::RejectedBeforeWrite)
    }
}

fn finish_input_rejection(
    ticket: &mut kaya_core::pty::pane_writer::UserInputTicket,
    error: InputValidationError,
) {
    match error {
        InputValidationError::RejectedBeforeWrite => {
            ticket.finish_rejected_without_quarantine();
        }
        InputValidationError::IncompleteInput => ticket.finish(false),
    }
}

fn deliver_agy_resume(
    mut ticket: kaya_core::pty::pane_writer::UserInputTicket,
    writer: &kaya_core::pty::session::SharedWriter,
    bytes: &[u8],
    deadline: std::time::Instant,
    expected: &str,
    tab_id: Option<&str>,
    check: impl Fn() -> bool + Send + Sync + 'static,
) -> Result<(), InputDeliveryError> {
    use kaya_core::pty::pane_writer::WriteError;

    let _lease = ticket
        .acquire_until(deadline)
        .map_err(|_| InputDeliveryError::Busy)?;
    let check = Arc::new(check);
    let before_clear = Arc::clone(&check);
    match ticket.write_checked_resume(writer, b"\x03", deadline, expected, move || before_clear()) {
        Err(WriteError::ResumeDirectoryUnverified) => {
            ticket.finish_rejected_without_quarantine();
            return Err(InputDeliveryError::RejectedBeforeWrite);
        }
        Err(_) => {
            ticket.finish(false);
            return Err(InputDeliveryError::Busy);
        }
        Ok(()) => {}
    }
    std::thread::sleep(
        kaya_core::llm::tools::terminal_write::SUBMIT_KEY_DELAY
            .min(deadline.saturating_duration_since(std::time::Instant::now())),
    );
    if let Some(tab) = tab_id {
        kaya_core::remote::peer_agent_access::waiting_tickets()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retire_for_input(tab, Some(expected));
    }
    let result = ticket.write_checked_resume(writer, bytes, deadline, expected, move || check());
    ticket.finish(result.is_ok());
    result.map_err(|_| InputDeliveryError::Busy)
}

/// expected来自受付，慢worker只核验；第一轮慢采样也不能改变FIFO票序。
#[allow(clippy::too_many_arguments)]
fn deliver_registered_input(
    mut ticket: kaya_core::pty::pane_writer::UserInputTicket,
    writer: &kaya_core::pty::session::SharedWriter,
    bytes: &[u8],
    deadline: std::time::Instant,
    expected: &str,
    tab_id: Option<&str>,
    paste_chunk: Option<PasteChunk>,
    mut current: impl FnMut(&UserInputTicket) -> Result<String, InputValidationError>,
    mut shell_idle: impl FnMut() -> bool,
    cancel_pending_input: bool,
) -> Result<(), InputDeliveryError> {
    let mut validate = |ticket: &UserInputTicket| {
        check_registered_input_target(expected, || current(ticket), shell_idle())
    };
    if let Err(error) = validate(&ticket) {
        finish_input_rejection(&mut ticket, error);
        return Err(error.into());
    }
    deliver_user_input_validated(ticket, expected, writer, bytes, deadline, |ticket| {
        validate(ticket)?;
        if let Some(chunk) = paste_chunk {
            ticket.check_paste_chunk(chunk, expected)?;
        }
        if cancel_pending_input {
            ticket
                .write_until(writer, b"\x03", deadline, expected)
                .map_err(|_| InputValidationError::IncompleteInput)?;
            std::thread::sleep(
                kaya_core::llm::tools::terminal_write::SUBMIT_KEY_DELAY
                    .min(deadline.saturating_duration_since(std::time::Instant::now())),
            );
            // 已发清理键后不再是零写入，任何失败都继续隔离整批。
            validate(ticket).map_err(|_| InputValidationError::IncompleteInput)?;
        }
        // 人工按键可能直接回答/取消菜单。只在受付目标复验通过且已持有
        // 同一 pane 写域后撤票；不等 watcher 观察短暂的 resolved 边沿。
        if !bytes.is_empty() {
            if let Some(tab) = tab_id {
                kaya_core::remote::peer_agent_access::waiting_tickets()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .retire_for_input(tab, Some(expected));
            }
        }
        Ok(())
    })
}

#[cfg(test)]
fn deliver_user_input(
    ticket: kaya_core::pty::pane_writer::UserInputTicket,
    expected: &str,
    writer: &kaya_core::pty::session::SharedWriter,
    bytes: &[u8],
    deadline: std::time::Instant,
    validate: impl FnOnce() -> Result<(), InputValidationError>,
) -> Result<(), InputDeliveryError> {
    deliver_user_input_validated(ticket, expected, writer, bytes, deadline, |_| validate())
}

fn deliver_user_input_validated(
    mut ticket: kaya_core::pty::pane_writer::UserInputTicket,
    expected: &str,
    writer: &kaya_core::pty::session::SharedWriter,
    bytes: &[u8],
    deadline: std::time::Instant,
    validate: impl FnOnce(
        &mut kaya_core::pty::pane_writer::UserInputTicket,
    ) -> Result<(), InputValidationError>,
) -> Result<(), InputDeliveryError> {
    let _lease = ticket
        .acquire_until(deadline)
        .map_err(|_| InputDeliveryError::Busy)?;
    if let Err(error) = validate(&mut ticket) {
        finish_input_rejection(&mut ticket, error);
        return Err(error.into());
    }
    // 恢复标记只允许发给已通过受付和持域复验的同一实例。
    let result = ticket.write_until(writer, bytes, deadline, expected);
    if matches!(result, Err(kaya_core::pty::WriteError::PasteTargetChanged)) {
        ticket.finish_rejected_without_quarantine();
        return Err(InputDeliveryError::RejectedBeforeWrite);
    }
    ticket.finish(result.is_ok());
    result.map_err(|_| InputDeliveryError::Busy)
}

#[cfg(test)]
fn validate_user_input_target(
    alive: bool,
    same_pane: bool,
    expected: &str,
    current: Option<&str>,
) -> Result<(), InputValidationError> {
    if !alive || !same_pane {
        return Err(InputValidationError::IncompleteInput);
    }
    check_registered_input_target(
        expected,
        || {
            current
                .map(str::to_owned)
                .ok_or(InputValidationError::IncompleteInput)
        },
        true,
    )
}

#[derive(Deserialize)]
pub struct ResizeShellArgs {
    pub session_id: String,
    pub cols: u16,
    pub rows: u16,
}

/// ioctl 成功不等于尺寸已生效；只有读回一致才让前端确认。
#[derive(Debug)]
struct ResizeVerificationError {
    message: String,
    stage: &'static str,
    actual_size: Option<PtySize>,
}

fn resize_pty_verified(
    requested: PtySize,
    resize: impl FnOnce(PtySize) -> Result<(), String>,
    read_size: impl FnOnce() -> Result<PtySize, String>,
) -> Result<PtySize, ResizeVerificationError> {
    resize(requested).map_err(|message| ResizeVerificationError {
        message,
        stage: "resize",
        actual_size: None,
    })?;
    let actual = read_size().map_err(|message| ResizeVerificationError {
        message,
        stage: "readback",
        actual_size: None,
    })?;
    if actual.cols != requested.cols || actual.rows != requested.rows {
        return Err(ResizeVerificationError {
            message: "PTY resize readback mismatch".into(),
            stage: "mismatch",
            actual_size: Some(actual),
        });
    }
    Ok(actual)
}

#[cfg(test)]
mod resize_verification_tests {
    use super::*;
    fn size(cols: u16, rows: u16) -> PtySize {
        PtySize {
            cols,
            rows,
            pixel_width: 0,
            pixel_height: 0,
        }
    }
    #[test]
    fn rejects_a_successful_ioctl_with_a_different_readback() {
        assert!(resize_pty_verified(size(45, 41), |_| Ok(()), || Ok(size(43, 41))).is_err());
    }
    #[test]
    fn retains_the_actual_mismatched_size_for_metadata() {
        let error = resize_pty_verified(size(45, 41), |_| Ok(()), || Ok(size(43, 40))).unwrap_err();
        assert_eq!(error.stage, "mismatch");
        let actual = error.actual_size.unwrap();
        assert_eq!((actual.cols, actual.rows), (43, 40));
    }
    #[test]
    fn requires_a_successful_readback() {
        assert!(
            resize_pty_verified(size(45, 41), |_| Ok(()), || Err("read failed".into())).is_err()
        );
        assert!(resize_pty_verified(size(45, 41), |_| Ok(()), || Ok(size(45, 41))).is_ok());
    }
    #[test]
    fn does_not_read_after_resize_failure() {
        assert!(resize_pty_verified(
            size(45, 41),
            |_| Err("resize failed".into()),
            || panic!("must not read")
        )
        .is_err());
    }
}

#[tauri::command]
pub fn resize_shell(state: State<'_, PtyState>, args: ResizeShellArgs) -> Result<(), String> {
    // Stays a SYNC command deliberately: `master.resize` is a cheap
    // TIOCSWINSZ ioctl (no blocking IO, unlike write_to_shell's
    // write_all), so the main-thread cost is sub-µs and there is no
    // stall-the-IPC hazard to justify spawn_blocking.
    // Round-100 (2026-07-09): log the resize so we can spot a regression
    // where mount-fit is firing with cols < pane width / char-width (which
    // would mean TUIs format for too few cols and wrap).
    if cfg!(debug_assertions) {
        // 复审修复(2026-08-16):`&args.session_id[..8]` 是字节切片,
        // 防御性改为 get()(session_id 正常是 ASCII UUID,但命令接受
        // 任意 IPC 输入,多字节首字符会 panic)。
        eprintln!(
            "[YH-PTY] resize_shell: cols={} rows={} sid={}",
            args.cols,
            args.rows,
            args.session_id.get(..8).unwrap_or(&args.session_id)
        );
    }
    if let Some(res) = hosted_tauri::resize_hosted_session_off_lock(&state, &args) {
        return res;
    }
    let mut sessions = state.sessions.lock();
    let entry = sessions
        .iter_mut()
        .find(|e| e.session.id == args.session_id)
        .ok_or_else(|| format!("session not found: {}", args.session_id))?;
    if entry.hosted_pane_id.is_some() {
        drop(sessions);
        return hosted_tauri::resize_hosted_session_off_lock(&state, &args)
            .unwrap_or_else(|| Err(format!("session not found: {}", args.session_id)));
    }
    ensure_alive(&entry.session.alive)?;
    let requested = PtySize {
        rows: args.rows,
        cols: args.cols,
        pixel_width: 0,
        pixel_height: 0,
    };
    let result = resize_pty_verified(
        requested,
        |size| {
            entry
                .session
                .master
                .resize(size)
                .map_err(|e| format!("resize failed: {e}"))
        },
        || {
            entry
                .session
                .master
                .get_size()
                .map_err(|e| format!("resize readback failed: {e}"))
        },
    );
    // 元数据日志异步写，不阻塞同步命令，也不记录终端内容或错误原文。
    let actual = match &result {
        Ok(size) => Some(*size),
        Err(error) => error.actual_size,
    };
    let payload = serde_json::json!({
        "session_id": args.session_id,
        "requested_cols": args.cols, "requested_rows": args.rows,
        "actual_cols": actual.map(|s| s.cols),
        "actual_rows": actual.map(|s| s.rows),
        "error_stage": result.as_ref().err().map(|e| e.stage),
        "result": if result.is_ok() { "confirmed" } else { "failed" },
    });
    let level = if result.is_ok() { "debug" } else { "warn" };
    tauri::async_runtime::spawn(async move {
        let _ = kaya_core::app_log::io::append_line("pty-resize", level, payload).await;
    });
    result.map_err(|error| error.message)?;
    // P0 (2026-08-16): resize 同步到 alt-screen 快照网格,让 TUI
    // 快照按真实面板尺寸渲染。entry.tab_id 已在手,无需前端补传。
    if let Some(tab_id) = entry.tab_id.as_deref() {
        // 锁序不变量(2026-10-04,C3):map 锁只取 entry 句柄,
        // set_size 在 map 锁外的 entry 锁内做。
        if let Some(h) = kaya_core::pty::get_history_entry(&state.terminal_history, tab_id) {
            if let Some(panic) = h
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_size(args.rows, args.cols)
            {
                note_screen_panic(tab_id, panic);
            }
        }
    }
    Ok(())
}

/// 2026-09-11(vt100 #28 事故):把被 ScreenGrid 兜住的 vt100 panic 落
/// app_log 供事后取证。payload 只有 op / tab / 尺寸 / panic 文本 ——
/// 是 vt100 的内部越界信息,不含终端内容(app_log payload 契约)。
/// fire-and-forget:诊断日志绝不能反过来影响 dispatcher。
pub(crate) fn note_screen_panic(tab_id: &str, panic: kaya_core::pty::ScreenPanic) {
    let payload = screen_panic_payload(tab_id, &panic);
    // 调用方可能正持 history store / writer 锁(dispatcher、watcher、
    // agent command),这里的任何 panic 都会把原始事故原样带回来
    // (毒化锁)。runtime 未初始化 / 关闭期的 spawn panic 一并兜住 ——
    // 日志可以丢,锁不能毒。
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tauri::async_runtime::spawn(async move {
            let _ = kaya_core::app_log::io::append_line("screen", "error", payload).await;
        });
    }));
}

/// panic 日志的 payload 形状(pure,单测锁定 JSONL 契约)。
fn screen_panic_payload(tab_id: &str, panic: &kaya_core::pty::ScreenPanic) -> serde_json::Value {
    serde_json::json!({
        "event": "vt100_panic",
        "op": panic.op,
        "tab": tab_id,
        "message": panic.message,
        "rows": panic.rows,
        "cols": panic.cols,
    })
}

/// Windows 注册表 PATH 现读失败的 warn 级 app_log(2026-10-10,洞 B
/// 配套):windows_child_path 返回 None 时新 tab 回落 boot 快照 PATH
/// (OnceLock 冻结),此前静默无日志。与 note_screen_panic 同款
/// fire-and-forget 形态:create_shell_session 是同步命令,日志可丢,
/// 建 tab 路径绝不能被诊断日志影响。
#[cfg(windows)]
fn warn_registry_path_unreadable() {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tauri::async_runtime::spawn(async move {
            let _ = kaya_core::app_log::io::append_line(
                "registry_path",
                "warn",
                serde_json::json!({ "event": "registry_path_unreadable", "caller": "create_shell_session" }),
            )
            .await;
        });
    }));
}

#[cfg(test)]
mod screen_panic_payload_tests {
    use super::screen_panic_payload;
    use kaya_core::pty::ScreenPanic;

    /// 2026-09-11 review:JSONL 形状契约 —— payload 只含诊断元数据
    /// (app_log 契约),panic 文本来自 vt100 的越界/断言,不含终端内容。
    #[test]
    fn payload_carries_op_tab_size_and_message_only() {
        let p = screen_panic_payload(
            "tab-9",
            &ScreenPanic {
                op: "feed",
                message: "index out of bounds: the len is 1 but the index is 1".into(),
                rows: 52,
                cols: 109,
            },
        );
        assert_eq!(p["event"], "vt100_panic");
        assert_eq!(p["op"], "feed");
        assert_eq!(p["tab"], "tab-9");
        assert_eq!(p["rows"], 52);
        assert_eq!(p["cols"], 109);
        assert!(p["message"]
            .as_str()
            .unwrap()
            .contains("index out of bounds"));
        assert_eq!(p.as_object().unwrap().len(), 6, "payload 只应有 6 个键");
    }
}

// =====================================================================
// validate_dir —— UI 在用户改 cwd 时调,确认路径存在/是目录/可写
// =====================================================================

#[derive(Deserialize)]
pub struct ValidateDirArgs {
    pub path: String,
}

#[derive(Serialize)]
pub struct ValidateDirResult {
    pub exists: bool,
    pub is_dir: bool,
    pub writable: bool,
}

/// Pure helper backing both the `validate_dir` Tauri command and the
/// `set_tab_cwd` history command. Splits the validation logic out of
/// the `#[tauri::command]` so it can be unit-tested without an
/// `AppHandle` and reused across multiple IPC surfaces.
pub(crate) fn validate_dir_inner(path: &str) -> ValidateDirResult {
    let path = std::path::Path::new(path);
    // review 修复(security):不再往目标目录写 `.yh-write-probe-<uuid>`
    // 再删 —— 前端可传任意路径,probe 对只读挂载 / 审计敏感的目录有
    // 创建+删除文件的副作用。改为 metadata() + access(2)/权限位判断。
    match std::fs::metadata(path) {
        Ok(meta) => {
            let is_dir = meta.is_dir();
            let writable = if is_dir { dir_writable(path) } else { false };
            ValidateDirResult {
                exists: true,
                is_dir,
                writable,
            }
        }
        Err(_) => ValidateDirResult {
            exists: false,
            is_dir: false,
            writable: false,
        },
    }
}

/// unix:用 access(2) W_OK 问内核当前进程能否写该目录(含 ACL /
/// 属主 / root 语义),比纯权限位判断准确 —— root-owned 0755 目录
/// 不会被误报为可写。
#[cfg(unix)]
fn dir_writable(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let c_path = match std::ffi::CString::new(path.as_os_str().as_bytes()) {
        Ok(p) => p,
        Err(_) => return false, // 路径含 NUL —— 保守判不可写
    };
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
}

/// 非 unix:无 access(2),退化为权限位近似(readonly 只在
/// owner/group/other 全无写位时 true)。
#[cfg(not(unix))]
fn dir_writable(path: &std::path::Path) -> bool {
    std::fs::metadata(path)
        .map(|m| !m.permissions().readonly())
        .unwrap_or(false)
}

#[tauri::command]
pub fn validate_dir(args: ValidateDirArgs) -> ValidateDirResult {
    validate_dir_inner(&args.path)
}

#[cfg(test)]
mod validate_dir_tests {
    //! review 修复(security)回归锁:validate_dir 不再写
    //! `.yh-write-probe-<uuid>` probe 文件(前端可传任意路径,probe
    //! 有创建+删除副作用),改 metadata + access(2)/权限位判断。
    //! 返回结构(exists/is_dir/writable)对前端契约不变。
    use super::validate_dir_inner;

    fn fresh_temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("kaya-vd-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_dir_reports_existing_writable_dir() {
        let dir = fresh_temp_dir("ok");
        let r = validate_dir_inner(dir.to_str().unwrap());
        assert!(r.exists, "tempdir must exist");
        assert!(r.is_dir, "tempdir must be a dir");
        assert!(r.writable, "tempdir must be writable");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_dir_reports_missing_path() {
        let r = validate_dir_inner("/nonexistent/kaya-vd-should-not-exist-9f3a2b");
        assert!(!r.exists);
        assert!(!r.is_dir);
        assert!(!r.writable);
    }

    #[test]
    fn validate_dir_reports_file_as_not_dir() {
        let dir = fresh_temp_dir("file");
        let file = dir.join("a-file.txt");
        std::fs::write(&file, b"x").unwrap();
        let r = validate_dir_inner(file.to_str().unwrap());
        assert!(r.exists, "file exists");
        assert!(!r.is_dir, "file is not a dir");
        assert!(!r.writable, "non-dir is never writable-as-dir");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// probe 移除的行为锁:调用前后目录内容必须完全不变 ——
    /// 旧实现会短暂创建 `.yh-write-probe-<uuid>` 再删。
    #[test]
    fn validate_dir_leaves_directory_untouched() {
        let dir = fresh_temp_dir("untouched");
        std::fs::write(dir.join("keep.txt"), b"keep").unwrap();
        let before: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let r = validate_dir_inner(dir.to_str().unwrap());
        assert!(r.writable);
        let after: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(before, after, "validate_dir must not create/remove files");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// unix:只读目录(0o555)必须判为不可写 —— access(2) W_OK 路径。
    /// root 下 access 几乎总成功,跳过(root 语义本来就"可写")。
    #[cfg(unix)]
    #[test]
    fn validate_dir_readonly_dir_not_writable() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = fresh_temp_dir("ro");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = validate_dir_inner(dir.to_str().unwrap());
        assert!(r.exists && r.is_dir);
        assert!(!r.writable, "0o555 dir must not be writable for non-root");
        // 恢复可写以便清理。
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// =====================================================================
// validate_shell_path —— 设置页 Shell 路径保存前校验(2026-09-18,E38)
// =====================================================================
//
// 背景:Settings → 通用 → Shell 路径此前保存零校验 —— 填
// `/definitely/not/a/shell` 保存后下一次 create_shell_session 拿该路径
// spawn PTY 失败,tab 直接变 Disconnected、输入禁用,全程无提示。本命令
// 只做纯校验(无任何 PTY 副作用):非空 + 绝对路径(Windows 按 Win32
// 绝对口径,与裁决一致)+ 存在 + 是普通文件 + unix 下当前用户可执行
// (`access(2) X_OK`;Windows 没有 unix 可执行位语义,存在且是文件即放行)。
//
// 刻意**不**触碰 kaya-core 的 `resolve_session_shell` —— 它是纯透传
// (crates/kaya-core/src/pty/env.rs 有测试锁定该行为),PTY 启动路径的
// 语义不变;校验只发生在「用户往设置里写新路径」这一刻。

#[derive(Deserialize)]
pub struct ValidateShellPathArgs {
    pub path: String,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct ValidateShellPathResult {
    pub ok: bool,
    /// 失败类别,前端据此选 i18n 文案(settings.json 的
    /// `shell.pathInvalid*`):
    /// `"empty"` / `"not_absolute"` / `"not_found"` / `"not_file"` /
    /// `"not_executable"`。`ok = true` 时不序列化(None)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'static str>,
}

/// `validate_shell_path` 的纯函数主体。flavor 显式传参(与 kaya-core
/// policy 的 `*_for(flavor)` 惯例一致):Windows 分支可在 macOS host 上
/// 单测,不靠 `cfg!(windows)`。
pub(crate) fn validate_shell_path_inner(
    path: &str,
    flavor: kaya_core::llm::policy::OsFlavor,
) -> ValidateShellPathResult {
    fn err(error: &'static str) -> ValidateShellPathResult {
        ValidateShellPathResult {
            ok: false,
            error: Some(error),
        }
    }
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return err("empty");
    }
    // v2.3.3 review 批次2-2a(2026-09-18):必须是绝对路径,且在存在性
    // 检查**之前**判。此前相对路径若恰好相对进程 CWD 存在会被放行,但
    // 实际 spawn 口径不一致 —— Windows 裁决(`shell_env_acceptable_windows`)
    // 要求 Win32 绝对路径,unix spawn 按 child cwd 解析,校验放行的值
    // 启动时照样失败。Windows flavor 复用 kaya-core `is_win32_absolute_path`
    // 口径(盘符绝对 / UNC;MSYS 形态拒),unix 用 `Path::is_absolute`。
    let p = std::path::Path::new(trimmed);
    let absolute = if flavor.is_windows() {
        kaya_core::pty::is_win32_absolute_path(trimmed)
    } else {
        p.is_absolute()
    };
    if !absolute {
        return err("not_absolute");
    }
    let meta = match std::fs::metadata(trimmed) {
        Ok(m) => m,
        Err(_) => return err("not_found"),
    };
    // 目录不是可启动的 shell(把 cwd 填进 Shell 路径是常见手滑)。
    if !meta.is_file() {
        return err("not_file");
    }
    // unix:当前用户必须真的可执行 —— `libc::access(path, X_OK)` 走内核
    // 口径(对齐同文件 `dir_writable` 的 `libc::access W_OK` 先例),纯
    // 权限位 `mode() & 0o111` 会放行「有 exec 位但当前用户不在该位组」
    // 的文件(v2.3.3 review 批次2-2b)。Windows 没有 unix 可执行位语义,
    // 存在 + 是文件即放行。整块 cfg(unix):Windows 编译目标上 flavor 恒为
    // Windows,分支不会走到;测试只在 unix host 上用显式 flavor 跑。
    #[cfg(unix)]
    if !flavor.is_windows() {
        use std::os::unix::ffi::OsStrExt;
        let exec_ok = std::ffi::CString::new(p.as_os_str().as_bytes())
            .map(|c| unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0)
            .unwrap_or(false);
        if !exec_ok {
            return err("not_executable");
        }
    }
    ValidateShellPathResult {
        ok: true,
        error: None,
    }
}

#[tauri::command]
pub fn validate_shell_path(args: ValidateShellPathArgs) -> ValidateShellPathResult {
    validate_shell_path_inner(&args.path, kaya_core::llm::policy::OsFlavor::current())
}

#[cfg(test)]
mod validate_shell_path_tests {
    //! E38(2026-09-18):Shell 路径保存前校验。逻辑测试直接打
    //! `validate_shell_path_inner`(显式 flavor,Windows 分支可在 macOS
    //! host 覆盖);wire 反序列化测试对齐 `chat_args_deserializes_js_payload`
    //! 先例(Args 无 serde rename,JS 必须发 snake_case)。
    use super::{validate_shell_path_inner, ValidateShellPathArgs};
    use kaya_core::llm::policy::OsFlavor;

    /// 前端 `src/lib/tauri.ts::validateShellPath` 的 wire 形状锁:
    /// `{ args: { path } }`,snake_case,无 camelCase 转换。
    #[test]
    fn validate_shell_path_args_deserializes_js_payload() {
        let parsed: ValidateShellPathArgs = serde_json::from_str(r#"{"path":"/bin/zsh"}"#)
            .expect("snake_case JS payload must deserialize");
        assert_eq!(parsed.path, "/bin/zsh");
    }

    #[test]
    fn empty_or_blank_path_is_rejected() {
        for p in ["", "   ", "\t"] {
            let r = validate_shell_path_inner(p, OsFlavor::Macos);
            assert!(!r.ok, "blank path {p:?} must be rejected");
            assert_eq!(r.error, Some("empty"));
        }
    }

    #[test]
    fn missing_path_reports_not_found() {
        // 必须按当前平台取「绝对但不存在」的路径:Windows 上 POSIX 形态
        // 会先撞绝对路径校验(not_absolute,CI windows leg 2026-09-18
        // 首跑实证),拿不到 not_found。
        let missing = if OsFlavor::current().is_windows() {
            r"C:\definitely\not\a\shell.exe".to_string()
        } else {
            "/definitely/not/a/shell".to_string()
        };
        let r = validate_shell_path_inner(&missing, OsFlavor::current());
        assert!(!r.ok);
        assert_eq!(r.error, Some("not_found"));
    }

    #[test]
    fn directory_reports_not_file() {
        let dir = std::env::temp_dir();
        let r = validate_shell_path_inner(dir.to_str().unwrap(), OsFlavor::current());
        assert!(!r.ok, "a directory is not a launchable shell");
        assert_eq!(r.error, Some("not_file"));
    }

    #[cfg(unix)]
    #[test]
    fn real_shell_is_accepted_on_unix() {
        // /bin/sh 在所有 unix CI runner(macos + ubuntu)上必然存在且可执行。
        let r = validate_shell_path_inner("/bin/sh", OsFlavor::Macos);
        assert_eq!(
            r,
            super::ValidateShellPathResult {
                ok: true,
                error: None
            },
            "/bin/sh must pass"
        );
    }

    /// unix:存在但无可执行位的普通文件 → not_executable;同一文件按
    /// Windows flavor 走绝对路径校验( POSIX 路径不是 Win32 绝对形态 →
    /// not_absolute,v2.3.3 review R1 批次2-2a 与裁决对齐)。
    /// Windows flavor 的「跳过 exec 检查」分支无法在本机用真实文件端到端
    /// 覆盖(需要 Win32 绝对形态且真实存在的路径)——unix host 上 flavor
    /// 纯函数模式只能覆盖到平台无关的前置检查;exec 跳过由 cfg(unix) 门控
    /// 的静态结构保证。
    #[cfg(unix)]
    #[test]
    fn non_executable_file_rejected_on_unix_and_windows_flavor_requires_win32_absolute() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kaya-vsp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("not-a-shell");
        std::fs::write(&file, b"#!/bin/false\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

        let p = file.to_str().unwrap();
        let r = validate_shell_path_inner(p, OsFlavor::Macos);
        assert!(!r.ok);
        assert_eq!(r.error, Some("not_executable"));
        let r = validate_shell_path_inner(p, OsFlavor::Linux);
        assert!(!r.ok);
        assert_eq!(r.error, Some("not_executable"));
        // POSIX 路径按 Windows flavor 判:不是 Win32 绝对形态 → not_absolute。
        let r = validate_shell_path_inner(p, OsFlavor::Windows);
        assert!(!r.ok);
        assert_eq!(r.error, Some("not_absolute"));
        // Win32 绝对形态(POSIX host 上不存在)→ 过了绝对路径检查,落在
        // not_found:锁定「绝对路径校验先于存在性检查」的顺序与口径。
        let r = validate_shell_path_inner(
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            OsFlavor::Windows,
        );
        assert!(!r.ok);
        assert_eq!(r.error, Some("not_found"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 路径前后空白按 trim 后判定(与前端 input 直传习惯一致)。
    #[cfg(unix)]
    #[test]
    fn surrounding_whitespace_is_trimmed() {
        let r = validate_shell_path_inner("  /bin/sh  ", OsFlavor::Macos);
        assert!(r.ok);
    }

    /// 必须是绝对路径(v2.3.3 review R1 批次2-2a):相对路径即便相对
    /// 进程 CWD 存在也拒(与 spawn 裁决对齐 —— unix spawn 按 child cwd
    /// 解析、Windows 裁决要求 Win32 绝对形态)。cargo test 的 CWD 是
    /// src-tauri 目录,「Cargo.toml」必然存在,测的是纯校验语义。
    #[cfg(unix)]
    #[test]
    fn relative_path_rejected_as_not_absolute() {
        let r = validate_shell_path_inner("Cargo.toml", OsFlavor::Macos);
        assert!(!r.ok);
        assert_eq!(r.error, Some("not_absolute"));
        // 空串仍走 empty(与前端「空 = 恢复默认,不校验」分流前的 Rust 口径)。
        let r = validate_shell_path_inner("", OsFlavor::Macos);
        assert!(!r.ok);
        assert_eq!(r.error, Some("empty"));
    }
}

// =====================================================================
// resolve_effective_shell —— boot 调和用:返回 create_shell_session 对
// 给定 shell 配置的实际裁决值(2026-09-18,W01/SET-001)
// =====================================================================
//
// 背景:前端 persisted store 的默认 shell 是硬编码 "/bin/zsh"(macOS
// 语义)。Windows 上 create_shell_session 经 `resolve_session_shell`
// 拒收该值并落 pwsh/powershell 兜底链 —— 终端本身能跑,但 Settings →
// 通用 显示的仍是失效的 "/bin/zsh",与实际 PTY 不一致,用户无从确认
// 真实 shell。本命令把 create_shell_session 的同一条裁决函数暴露给
// 前端:boot 时调和一次 store,设置页显示与实际 spawn 自此一致。
// unix 上非空 requested 恒被采用(返回值 == 入参),不会误改写用户配置;
// Windows 上仅当 persisted 值会被兜底链拒收时才返回不同值(该值本就
// 无法 spawn,改写是自愈而非覆盖有效配置)。blank(空/纯空白)请求在
// R1 起返回兜底链具体路径 —— 前端对 blank store 值跳过调和(blank =
// 「用系统默认」的合法语义,见 App.tsx boot IIFE 注释)。

#[derive(Deserialize)]
pub struct ResolveEffectiveShellArgs {
    /// 前端 persisted 的 shell 配置;None / 空串 = 未配置(走平台兜底链)。
    pub shell: Option<String>,
}

#[tauri::command]
pub fn resolve_effective_shell(args: ResolveEffectiveShellArgs) -> String {
    kaya_core::pty::resolve_session_shell(args.shell)
}

#[cfg(test)]
mod resolve_effective_shell_tests {
    //! W01(2026-09-18):wire 形状锁,对齐
    //! `validate_shell_path_args_deserializes_js_payload` 先例
    //! (Args 无 serde rename,JS 必须发 snake_case)。
    use super::ResolveEffectiveShellArgs;

    #[test]
    fn resolve_effective_shell_args_deserializes_js_payload() {
        let parsed: ResolveEffectiveShellArgs = serde_json::from_str(r#"{"shell":"/bin/zsh"}"#)
            .expect("snake_case JS payload must deserialize");
        assert_eq!(parsed.shell.as_deref(), Some("/bin/zsh"));
        let parsed: ResolveEffectiveShellArgs =
            serde_json::from_str(r#"{"shell":null}"#).expect("null shell must deserialize");
        assert!(parsed.shell.is_none());
    }
}

#[tauri::command]
pub fn get_home_dir() -> String {
    // 浏览器/Vite 跑的时候 process.env 是 undefined(spec A 需要绝对 cwd,默认 ~/.kaya 必须展开)
    // home 单点解析(Windows 移植 Phase 1a:$HOME → %USERPROFILE%);
    // 解析不到返回空串(历史契约 —— 前端把空串当「无 home,用默认」)。
    core_get_home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 查询环境核心身份(供前端 `probe_env` tool 调用)。
/// 不走 PTY,不起 session;调一次性 zsh -c 跑内联脚本,把 stdout 原文返出去。
/// 任何字段拿不到写 `<unknown>`,不抛错(让 LLM 知道这是 Linux / 容器)。
///
/// Delegates to `kaya_core::pty::env::probe_env` (the pure helper
/// moved there in Task 2 of the kaya-cli refactor). The thin
/// Tauri-flavored wrapper just re-exposes it as a Tauri command.
#[tauri::command]
pub fn probe_env() -> Result<String, String> {
    core_probe_env()
}

// =====================================================================
// P1 (2026-08-16) control grant —— chat 控制 tab 的授权回写/撤销/查询
// =====================================================================

#[derive(serde::Serialize)]
pub struct ControlGrantInfo {
    pub tab_id: String,
    pub agent_id: String,
    pub pid: i32,
    pub granted_at: i64,
}

/// 前端授权 dialog 的回写。allow=false 时不落任何记录(等同拒绝)。
/// rename_all = "snake_case":tauri-macros 2.x 默认把顶层参数 wire 键
/// rename 成 camelCase,而前端 wrapper 遵循仓库约定发显式 snake_case
/// 键(tab_id/agent_id)——不压住默认行为,生产会 `missing required
/// key tabId` reject。wire-shape 锁测试:tauri-wrappers.test.ts。
#[tauri::command(rename_all = "snake_case")]
pub fn control_grant_respond<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, PtyState>,
    tab_id: String,
    agent_id: String,
    pid: i32,
    allow: bool,
) -> Result<(), String> {
    if !kaya_core::history::io::is_valid_tab_id(&tab_id) {
        return Err(format!("control_grant_respond: invalid tab_id {tab_id:?}"));
    }
    if allow {
        // v3.0.7 安全审计 V4:批准必须有对应的待决授权请求(状态机
        // 约束)。本命令可被 WebView 内任意 JS 直调,此前无 pending 也
        // 能直接置 grant —— 注入脚本可静默拿到 terminal_write 授权。
        // 幂等例外:同 (tab, agent, pid) 已授权时重复批准直接 Ok
        // (双击/卡片竞态;grant 语义不变)。
        // IM 卡片批准(channel_tauri 的 GrantDecision::TerminalWrite)与
        // 云中继远程批准(remote/inbound)直接调 control_grants::grant、
        // 自带卡片指纹 TTL 校验,不经本命令,不受此约束影响;它们的
        // pending 登记点与桌面一致(terminal_write 被拒路径 /
        // control_grant_request 都会 mark_grant_request_pending)。
        if !kaya_core::llm::control_grants::is_granted(
            &state.control_grants,
            &tab_id,
            &agent_id,
            pid,
        ) && !kaya_core::pty::writer_store::is_grant_request_pending(
            &state.terminal_writers,
            &tab_id,
            &agent_id,
            pid,
        ) {
            return Err(format!(
                "control_grant_respond: no pending grant request for tab {tab_id:?} agent {agent_id:?} pid {pid}"
            ));
        }
        kaya_core::llm::control_grants::grant(
            &state.control_grants,
            &tab_id,
            agent_id.clone(),
            pid,
        );
    }
    // 授权落定(allow 与 deny 都算)必须清掉 terminal_write 侧的待决
    // 去重标记:否则 deny 后模型 120s TTL 内无法重新发起授权请求
    // (review 2026-08-17 遗留修复)。
    kaya_core::pty::writer_store::clear_grant_request_pending(
        &state.terminal_writers,
        &tab_id,
        &agent_id,
        pid,
    );
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(())
}

/// 2026-09-22(spec 2026-09-22-todolist-decision-chain-design §6.1):
/// 前端主动发起 terminal_write 授权请求(队列派发顺带授权)。复用
/// tui_control_grant_requested 卡片管线 —— 与 terminal_write 回合内被拒
/// 发出的事件同形状,前端 handleControlGrantRequest 是唯一渲染入口。
/// conversation_id 置空:卡片不绑定任何回合,前端事件闸对空
/// conversation_id 不拦截。已授权 / 同 (tab, pid) 待决中幂等(不发卡)。
/// detect(ps 快照)是阻塞活,与 terminal_write 同先例放 spawn_blocking。
/// 泛型 runtime(同 usage_report_beats 先例):mock IPC 测试用 MockRuntime。
///
/// 返回三态(2026-09-23,发版 review M-1′):"emitted"(卡已发出)/
/// "already_pending"(同 (tab, pid) 待决中,未重复发卡)/
/// "already_granted"(Rust 侧已授权)。区分是必要的:IM 渠道卡片批准
/// (channel_tauri)与云中继远程批准(remote/inbound)直接写 Rust 授权态、
/// 不经过前端镜像,镜像 stale 时前端靠 already_granted 自愈镜像并重走
/// 派发 —— 统一 Ok(()) 会让前端误以为「卡已发出」空等,派发软死锁。
#[tauri::command(rename_all = "snake_case")]
pub async fn control_grant_request<R: tauri::Runtime>(
    app: AppHandle<R>,
    state: State<'_, PtyState>,
    tab_id: String,
) -> Result<String, String> {
    if !kaya_core::history::io::is_valid_tab_id(&tab_id) {
        return Err(format!("control_grant_request: invalid tab_id {tab_id:?}"));
    }
    let Some((_writer, alive, fg_fd)) = state.terminal_writers.handles(&tab_id) else {
        return Err(format!("control_grant_request: unknown tab_id {tab_id:?}"));
    };
    if !alive.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(format!(
            "control_grant_request: tab {tab_id:?} 的 PTY 已关闭"
        ));
    }
    let outcome = tokio::task::spawn_blocking(move || {
        use kaya_core::agents::running::{foreground_agent_outcome, DetectOutcome};
        let catalog = kaya_core::agents::catalog::load_catalog();
        match foreground_agent_outcome(&fg_fd, &catalog) {
            DetectOutcome::Agent(agent)
                if !catalog.supports_programmatic_input(&agent.agent_id) =>
            {
                Err(crate::interaction_watch_tauri::AGENT_INPUT_UNSUPPORTED.to_owned())
            }
            outcome => Ok(outcome),
        }
    })
    .await
    .map_err(|e| format!("control_grant_request: detect join failed: {e}"))??;
    let agent = match outcome {
        kaya_core::agents::running::DetectOutcome::Agent(a) => a,
        kaya_core::agents::running::DetectOutcome::NoAgent => {
            return Err("control_grant_request: 该 tab 前台未运行受支持的 AI CLI".to_string());
        }
        kaya_core::agents::running::DetectOutcome::Unavailable => {
            return Err("control_grant_request: 前台进程识别不可用,已 fail-closed".to_string());
        }
    };
    // 已授权:不重复发卡;IM / Remote 可能刚落定授权,仍需唤醒调度。
    if kaya_core::llm::control_grants::is_granted(
        &state.control_grants,
        &tab_id,
        &agent.agent_id,
        agent.pid,
    ) {
        crate::coordination_scheduler_tauri::request_tick(app);
        return Ok("already_granted".to_string());
    }
    // 与 terminal_write 共用同一份待决去重标记;批准/拒绝后
    // control_grant_respond 会清。
    if kaya_core::pty::writer_store::mark_grant_request_pending(
        &state.terminal_writers,
        &tab_id,
        &agent.agent_id,
        agent.pid,
    ) {
        if let Err(e) = app.emit(
            "llm",
            kaya_core::llm::events::LlmEvent::TuiControlGrantRequested {
                conversation_id: String::new(),
                tab_id: tab_id.clone(),
                agent_id: agent.agent_id.clone(),
                pid: agent.pid,
                ts: chrono::Utc::now().timestamp_millis(),
                grant_id: None,
                device_id: None,
                device_name: None,
                generation: None,
                preview: None,
            },
        ) {
            // 2026-09-22(评审遗留,Task 8):emit 失败时待决去重标记已落下,
            // 卡片永远到不了前端,标记要等 TTL 才自愈 —— 先回滚再返回 Err,
            // 否则用户此后一段时间无法再发起授权请求。(emit 失败在 mock
            // IPC 下难以构造,此分支无直接测试覆盖。)
            kaya_core::pty::writer_store::clear_grant_request_pending(
                &state.terminal_writers,
                &tab_id,
                &agent.agent_id,
                agent.pid,
            );
            return Err(format!("control_grant_request: emit failed: {e}"));
        }
        let _ = kaya_core::app_log::io::append_line(
            "terminal_write",
            "info",
            serde_json::json!({ "event": "grant_requested", "source": "control_grant_request", "tab_id": tab_id, "agent_id": agent.agent_id, "pid": agent.pid }),
        )
        .await;
        return Ok("emitted".to_string());
    }
    Ok("already_pending".to_string())
}

// =====================================================================
// P2-F1 (2026-08-17) agent_config edit 授权 —— 前端卡片的回写
// =====================================================================

/// 前端 agent_config edit 授权卡片的回写。授权绑定 (conversation_id,
/// agent_id) + 批准的顶层键集(round-2 review, 2026-08-17):用户批准的
/// 是卡片上列出的键,不是「任意 patch」——`keys` 即卡片上展示的、本次
/// 批准的顶层键;之后 patch 顶层键超出该集合时工具会重新出卡询问。
/// 新聊天会话 = 新 conversation_id = 必须重新询问。
/// allow=false 时不落任何记录(等同拒绝);allow/deny 都清掉待决去重
/// 标记,让模型的下一次尝试能立即重新发请求(同 control_grant_respond
/// 的修复)。conversation_id 只作 map 键(不碰文件路径),但仍拒绝空值
/// 与超长值,防止异常调用方把 map 撑爆;keys 同样校验(数量/单键长度
/// 上限、非空、禁 hooks),防异常调用方撑大授权集或塞进拒绝键。
#[tauri::command(rename_all = "snake_case")]
pub fn agent_config_edit_respond(
    state: State<'_, PtyState>,
    conversation_id: String,
    agent_id: String,
    allow: bool,
    keys: Vec<String>,
) -> Result<(), String> {
    if conversation_id.trim().is_empty() || conversation_id.len() > 128 {
        return Err(format!(
            "agent_config_edit_respond: invalid conversation_id {conversation_id:?}"
        ));
    }
    if !kaya_core::agents::config::SUPPORTED_CONFIG_AGENTS.contains(&agent_id.as_str()) {
        return Err(format!(
            "agent_config_edit_respond: unsupported agent_id {agent_id:?}"
        ));
    }
    // keys 校验:JSON object 的顶层键数量实际是个位数,64 已是宽松上限;
    // 单键长度对齐 conversation_id 的防御上限。
    if keys.len() > 64 {
        return Err(format!(
            "agent_config_edit_respond: too many keys ({})",
            keys.len()
        ));
    }
    if let Some(k) = keys.iter().find(|k| k.trim().is_empty() || k.len() > 128) {
        return Err(format!("agent_config_edit_respond: invalid key {k:?}"));
    }
    // 执行/提权类顶层键在任何路径都不可经授权放行(按 agent 区分,
    // v2.1.10 review R2;工具层与 apply_patch 还有两道拒绝兜底;这里拒绝
    // 是防异常调用方往授权集里塞拒绝键)。
    if let Some(k) = keys.iter().find(|k| {
        kaya_core::agents::config::denied_patch_top_level_keys(&agent_id)
            .iter()
            .any(|d| k.eq_ignore_ascii_case(d))
    }) {
        return Err(format!("agent_config_edit_respond: denied key {k:?}"));
    }
    // 模型身份键(2026-09-10 §3.5)**有意不在这里接**:它们在工具层授权闸
    // 之前就被 `denied_model_identity_keys` 整次拒绝,永远不会进到授权集合里
    // (本命令校验的正是前端上来的「已批准键集合」)—— 在这里再拒一次既不
    // 可达,又会改变安全闸的语义边界(那类键的文案指向模型库,与这里的
    // 执行 / 提权类拒绝是两回事)。
    use kaya_core::llm::config_edit_grants as ceg;
    if allow {
        ceg::grant(&state.config_edit_grants, &conversation_id, &agent_id, keys);
    }
    ceg::clear_edit_request_pending(&state.config_edit_grants, &conversation_id, &agent_id);
    Ok(())
}

// 同 control_grant_respond:压住 tauri-macros 的 camelCase 默认,保 snake_case wire。
#[tauri::command(rename_all = "snake_case")]
pub fn control_grant_revoke<R: tauri::Runtime>(
    state: State<'_, PtyState>,
    tab_id: String,
    app: tauri::AppHandle<R>,
) -> Result<(), String> {
    kaya_core::llm::control_grants::revoke(&state.control_grants, &tab_id);
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(())
}

// 无参数 command,与上面两个保持同一显式约定,避免日后加参数时踩默认值。
#[tauri::command(rename_all = "snake_case")]
pub fn control_grant_list(state: State<'_, PtyState>) -> Result<Vec<ControlGrantInfo>, String> {
    let g = state.control_grants.lock().map_err(|e| e.to_string())?;
    Ok(g.iter()
        .map(|(tab_id, x)| ControlGrantInfo {
            tab_id: tab_id.clone(),
            agent_id: x.agent_id.clone(),
            pid: x.pid,
            granted_at: x.granted_at,
        })
        .collect())
}

// ─── round-82 init file installation ──────────────────────────────────────
//
// Writes a per-session zsh startup file that installs the OSC 0/2
// title hooks (preexec / precmd) before chaining into the user's
// normal `~/.zshrc`. The file is written to a private per-session
// dir under `/tmp/kaya-<uuid>/.zshrc` and the caller sets
// `ZDOTDIR` to that dir so zsh sources it during interactive
// login startup.
//
// Why a per-session ZDOTDIR:
//   - Avoids mutating the user's `~/.zshrc` (a permanent on-disk
//     change that would persist after the app quits).
//   - Avoids collisions between concurrent sessions (each tab has
//     its own ZDOTDIR so multi-tab sessions don't trample each
//     other's hook installations).
//   - Cleans up on close_shell_session via the per-session drop.
//
// Verified empirically: `ZDOTDIR=/tmp/kaya-test zsh -i -l -c
// 'type preexec'` reports `preexec is a shell function from
// /tmp/kaya-test/.zshrc` — so the chain works.
//
// The hooks are defined BEFORE `source $HOME/.zshrc` so a user
// .zshrc that also defines preexec / precmd wins (and replaces
// ours). This matches the principle of least surprise — a user's
// own customization overrides ours.
fn session_zshrc_base_for(run_root: Option<&std::path::Path>) -> std::path::PathBuf {
    run_root
        .map(|root| root.join("zdotdirs"))
        .unwrap_or_else(std::env::temp_dir)
}

// 用户启动文件可以重设 PATH。保留最终顺序，只在末尾补回托管 Codex。
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const MANAGED_CODEX_PATH_INIT: &str = r#"if [ -n "${KAYA_MANAGED_CODEX_BIN:-}" ]; then
  case ":${PATH-}:" in
    *":$KAYA_MANAGED_CODEX_BIN:"*) ;;
    *) export PATH="${PATH:+$PATH:}$KAYA_MANAGED_CODEX_BIN" 2>/dev/null || : ;;
  esac
fi
unset KAYA_MANAGED_CODEX_BIN
"#;
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
const MANAGED_CODEX_PATH_INIT: &str = "";

fn install_session_zshrc(tab_id: &str) -> Result<std::path::PathBuf, String> {
    use std::fs;
    use std::path::PathBuf;

    // Round-111 review: tab_id comes from a public Tauri IPC surface
    // (`create_shell_session.args.tab_id`) and is interpolated into a
    // shell-script template via format!() below. The same validator
    // that guards every other history/file impl protects us here too —
    // reject shell metacharacters (`"; touch /tmp/pwn; #` would otherwise
    // close the HISTFILE assignment and execute arbitrary code via
    // zshrc sourcing).
    //
    // The default fallback ("default") is alphanumeric-only, so it
    // passes. The single-shim path (pre-round-111) and the round-111
    // multi-tab path both feed through here.
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return Err(format!(
            "install_session_zshrc: invalid tab_id {tab_id:?} (must match ^[A-Za-z0-9_-]{{1,64}}$)"
        ));
    }

    // 普通运行仍用系统临时目录;isolated run 放进 Seatbelt 可读的 run root,
    // 否则 zsh 无法 source per-session .zshrc,OSC 7 与历史钩子会静默缺失。
    #[cfg(all(target_os = "macos", feature = "isolated-test"))]
    let zshrc_base =
        session_zshrc_base_for(crate::isolated_test::current_manifest_dir().as_deref());
    #[cfg(not(all(target_os = "macos", feature = "isolated-test")))]
    let zshrc_base = session_zshrc_base_for(None);
    let dir: PathBuf = zshrc_base.join(format!("kaya-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir)
        .map_err(|e| format!("create_dir_all({}) failed: {e}", dir.display()))?;
    record_session_init_dir(&dir);
    let zshrc_path = dir.join(".zshrc");
    // Round-111 review C4: the HISTFILE line below references
    // `$HOME/.kaya/history/<tab_id>.history`. zsh silently disables
    // history append when the parent directory does not exist on
    // first command. The `copy_global_to_tab` IPC that creates that
    // dir runs *after* spawn (fire-and-forget from `createTab`), so
    // racing the .zshrc source is brittle on first creation. Create
    // the dir here (sync, before spawn) so the first write wins.
    let history_dir = kaya_core::history::io::history_dir();
    fs::create_dir_all(&history_dir)
        .map_err(|e| format!("create_dir_all({}) failed: {e}", history_dir.display()))?;
    let content = format!(
        r#"# kaya per-session zsh startup (round-82, extended round-89 + round-111,
# round-118 for DEC 2026 capability declaration).
#
# This file is generated by create_shell_session in pty_tauri.rs
# and removed when the tab is closed. It is sourced by zsh BEFORE
# ~/.zshrc (which it then sources itself) so the user can override
# our hook definitions in their own .zshrc.
#
# Round-118 (v1.1.6): DEC 2026 (Synchronized Output) capability.
# xterm.js 6.0.0's `setMode` switch has a `case 2026` arm that
# flips decPrivateModes.synchronizedOutput to true when it sees
# CSI ? 2026 h (verified at node_modules/@xterm/xterm/lib/xterm.js
# byte ~181172). Its `requestMode` arm responds to a probe with
# `\e[?2026;1$y` or `\e[?2026;2$y` based on that flag's current value (byte
# ~183460: `2026===_?u(i.synchronizedOutput)` where u=e?1:2).
# Default-off means TUIs probing see RESET (value 2) and refuse
# to use sync output → Ink-based apps like Claude Code fall back
# to `\r + \e[K` per-region redraws which destroys the multi-line
# "fold" rendering.
#
# Round-118 fix (round-118 review pass found the original `\e[?2026;1$y`
# DECRPSS response was inert: xterm.js's CSI parser has no handler
# for `final:"y"` so the bytes were silently discarded and never
# reached the TUI): proactively SET the mode with CSI ? 2026 h.
# Subsequent TUI probes will truthfully get `\e[?2026;1$y` and
# adopt sync output. TUIs that don't use sync output are unaffected
# (sync output is a no-op without explicit BSU/ESU wrapping).
printf '\e[?2026h'
# DEC 2004 由 ZLE 或前台程序自行开关。启动时提前打开会让用户
# .zshrc 里的密码提示收到额外的括号粘贴标记。

# Round-89: command history persistence. Without explicit settings,
# zsh's built-in default HISTSIZE=30 means only the last 30 commands
# survive across app restarts (even though ~/.zsh_history is preserved
# on disk). These defaults are sourced BEFORE ~/.zshrc so the user's
# own HISTSIZE/SAVEHIST (if set) takes precedence — matching the
# "user customization wins" principle used for preexec/precmd below.
HISTSIZE=50000
SAVEHIST=50000
# Round-111: per-tab HISTFILE so each tab has its own command history
# (↑ in tab A only sees tab A's commands, not tab B's). The
# tab_id comes from create_shell_session's args — UUID per tab,
# stable across reboots. The new-tab path copies ~/.zsh_history into
# this file as the starting snapshot (see copy_global_to_tab_impl).
HISTFILE="$HOME/.kaya/history/{tab_id}.history"
# Round-119: incremental history flush. Without INC_APPEND_HISTORY,
# zsh only writes HISTFILE on shell exit. If the user force-quits
# kaya (`kill -9`, Activity Monitor → Force Quit, kernel panic,
# power loss), the shell never gets to exit cleanly and the per-tab
# HISTFILE on disk is stale or empty — `appendTabHistoryToGlobal`
# (called from `closeTab` on ⌘W) then has nothing to merge into
# `~/.zsh_history`. INC_APPEND_HISTORY flushes after every command
# (~1 fsync/cmd worst case).
setopt INC_APPEND_HISTORY
# Round-132 (v1.1.11, user-reported 2026-07-22: "权限申请在 claude code
# 编程时太频繁"): turn OFF SHARE_HISTORY. Round-118 注释里说
# "matches macOS Terminal.app" 是错的 — Terminal.app 单进程单 shell
# session, kaya 多 tab = 多 PTY 进程,每个 PTY 已经有独立 HISTFILE
# (round-111 per-tab design), SHARE_HISTORY 唯一副作用是让 zsh 在
# source 时读全局 ~/.zsh_history (in iCloud Documents 下 = 1 次 macOS
# TCC 检查 per tab spawn). 5 个 tab 启动 = 5 次 TCC check → 0 次
# (per-tab HISTFILE 在 ~/.kaya/history/, trusted root, 不触发 TCC).
#
# User escape hatch: 想要旧行为(跨 PTY 共享 history) 在 ~/.zshrc 末加
# `setopt SHARE_HISTORY` — 我们 unsetopt 在 source 用户 rc 之前,
# 用户的 setopt 会覆盖我们的 unset, TCC 弹窗责任由用户自己承担.
unsetopt SHARE_HISTORY
# Force reload of persisted history into this shell's ring. fc -RI
# is the zsh builtin equivalent of `history -r` (read HISTFILE);
# errors are swallowed because HISTFILE may not exist yet on a fresh
# install. Combined with round-119's App.tsx boot seed
# (`copyGlobalHistoryToTab` for every persisted tab BEFORE Terminal.tsx
# spawns the PTY), the HISTFILE is guaranteed to exist when zsh sources
# this line — so the `2>/dev/null` fallback path rarely fires
# post-round-119. This makes `↑` recall and `history` see commands from
# the previous app session even though the underlying zsh process is
# new.
fc -RI 2>/dev/null || history -r 2>/dev/null

# Round-111: cwd capture via OSC 7. Both precmd AND chpwd emit the
# escape so a freshly-spawned tab with no prompt-yet still gets its
# initial cwd captured the moment the user runs their first command.
# The OSC 7 sentinel + path is byte-scanned by the frontend's
# Osc7Scanner (mirrors crates/kaya-core/src/osc7/parser.rs).
chpwd_functions+=(emit_osc7_cwd)
precmd() {{
  print -n "\e]0;zsh\a"
  # Round-136 (2026-07-28, user report "有的 tab 光标闪有的不闪"):
  # vim/tmux 启动时发 \e[?12l 主动关光标闪烁 (xterm.js setMode case 12
  # 直接翻 options.cursorBlink); 进程被 kill / detach 时无人恢复 →
  # 回到 shell 后该 tab 光标永久静止 (实测用户 log ?12l×484 vs ?12h×3)。
  # 每个 prompt 恢复一次 blink:shell prompt 恒为闪烁光标,TUI 运行期间
  # 的静止光标不受影响 (precmd 只在 prompt 前跑)。用户若要静止光标可在
  # 自己的 rc 里 precmd_functions+=(...) 重新关掉 (hook 链在我们之后,
  # user customization wins)。
  print -n "\e[?12h"
  emit_osc7_cwd
}}
emit_osc7_cwd() {{
  print -n "\e]7;file://${{HOST}}${{PWD}}\a"
}}

# Round-82: preexec title hook.
preexec() {{ print -n "\e]2;${{1%% *}}\a"; }}

# Round-136 (2026-07-28, user report "切回 tab 多出几个 %"): zsh 的
# PROMPT_SP 在每个 prompt 前输出 反白 `%` + 填满到右边界的空格 + `\r \r`
# (partial-line 保护)。这套自擦除序列依赖 zsh winsize == xterm 实际宽度;
# scrollback replay 按当前 pane 宽度重放旧宽度时代的字节时,填充空格
# 提前换行,`\r \r` 擦除落空,反白 `%` 被永久烧进 xterm buffer(实测
# 同一 tab log 里 winsize 在 117→215→54 跳变 —— 拖分屏/开关 Chat 面板/
# 最大化窗口都会改变 winsize)。保留 PROMPT_SP 的换行保护,只把可见标记
# 置空 —— 实测 macOS zsh 5.9:PROMPT_EOL_MARK="" 抑制标记且不回落到
# "%"(非 null 不走默认值);宽度错配时最多留不可见空行。
# 在 source 用户 rc 之前设置,用户可自行覆盖回来(user customization
# wins,与 preexec/precmd 同原则)。
PROMPT_EOL_MARK=""

# Chain into the user's normal rc files. Errors here are
# intentionally swallowed (the user may not have a .zshrc).
source "$HOME/.zshrc" 2>/dev/null
{managed_codex_path}
"#,
        tab_id = tab_id,
        managed_codex_path = MANAGED_CODEX_PATH_INIT,
    );
    fs::write(&zshrc_path, content)
        .map_err(|e| format!("write {} failed: {e}", zshrc_path.display()))?;
    Ok(dir)
}

#[cfg(test)]
mod zdotdir_tests {
    #[test]
    fn isolated_zdotdir_stays_inside_the_readable_run_root() {
        let root = std::path::Path::new("/tmp/kaya-isolated-run");
        assert_eq!(
            super::session_zshrc_base_for(Some(root)),
            root.join("zdotdirs")
        );
        assert_eq!(super::session_zshrc_base_for(None), std::env::temp_dir());
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn user_profiles_can_reset_path_without_hiding_the_managed_codex() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        let _lock = crate::HOME_LOCK.lock();
        let home = tempfile::tempdir().unwrap();
        let managed = home.path().join("managed codex");
        let external = home.path().join("external codex");
        fs::create_dir(&managed).unwrap();
        fs::create_dir(&external).unwrap();
        let make_codex = |bin: &std::path::Path| {
            let path = bin.join("codex");
            fs::write(&path, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        };
        let managed_codex = make_codex(&managed);
        let profile = "export PATH=\"$KAYA_TEST_EXTERNAL_BIN:/usr/bin:/bin\"\n";
        for name in [".zshrc", ".bashrc"] {
            fs::write(home.path().join(name), profile).unwrap();
        }
        let zsh_init = super::install_session_zshrc("test-managed-codex-path").unwrap();
        let bash_init = home.path().join("bashrc");
        fs::write(
            &bash_init,
            super::render_session_bashrc("test-managed-codex-path"),
        )
        .unwrap();

        let resolve = |shell: &str| {
            let mut cmd = Command::new(shell);
            if shell == "/bin/zsh" {
                cmd.arg("-l").env("ZDOTDIR", &zsh_init);
            } else {
                cmd.arg("--rcfile").arg(&bash_init);
            }
            let output = cmd
                .args([
                    "-i",
                    "-c",
                    "command -v codex && test -z \"${KAYA_MANAGED_CODEX_BIN+x}\"",
                ])
                .env("HOME", home.path())
                .env("KAYA_MANAGED_CODEX_BIN", &managed)
                .env("KAYA_TEST_EXTERNAL_BIN", &external)
                .env("PATH", &managed)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{shell}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        for shell in ["/bin/zsh", "/bin/bash"] {
            assert!(resolve(shell).ends_with(&format!("{}\n", managed_codex.display())));
        }
        let external_codex = make_codex(&external);
        for shell in ["/bin/zsh", "/bin/bash"] {
            assert!(resolve(shell).ends_with(&format!("{}\n", external_codex.display())));
        }
        fs::remove_dir_all(zsh_init).unwrap();
    }
}

/// 渲染 per-tab `kaya-rc.bash`(git-bash / bash,2026-09-11 M5)。纯函数,
/// macOS host 可单测。以 `bash --rcfile <this> -i`(非 login)启动 —— 实测
/// bash 只在非 login 交互态认 `--rcfile`(-il 下不 source)。启动前 kaya
/// 已注入用户环境快照(PATH 等),本文件再 source 用户 `~/.bashrc`。
///
/// 提供与 zshrc / init.ps1 对齐的内容:
///   1. per-tab HISTFILE + 即时追加(zsh INC_APPEND_HISTORY 的对应物);
///   2. OSC 0 终端标题更新;
///   3. OSC 7 cwd(前端 Osc7Scanner 跟踪 cwd);
///   4. 每个 prompt 恢复光标闪烁(zsh round-136 的对应物 —— vim/tmux 发
///      `?12l` 关掉后无人复位,回到 shell 光标永久静止)。
///   5. DEC 2026 同步输出。
///
/// DEC 2004 由 Readline 或前台程序自行开关，
/// 旧版 Bash 不会在启动 ssh 前撤销外部强加的括号粘贴模式。
fn render_session_bashrc(tab_id: &str) -> String {
    format!(
        r#"# kaya per-session bash startup (2026-09-11, git-bash M5)
#
# 由 pty_tauri.rs::install_session_bashrc 生成,tab 关闭时随 per-session
# 目录一并删除(与 .zshrc / init.ps1 同机制)。以 `bash --rcfile <this> -i`
# 启动(非 login ---- bash 只在非 login 交互态认 --rcfile)。
printf '\033[?2026h'

HISTSIZE=50000
HISTFILESIZE=50000
HISTFILE="$HOME/.kaya/history/{tab_id}.history"
# 即时追加(对应 zsh INC_APPEND_HISTORY),防强杀丢历史。
shopt -s histappend 2>/dev/null || true
# 已读入历史:bash 在跑完 rcfile 后会自动从 HISTFILE 载入,这里【不要】
# 再 `history -r` —— 实测会把手动读入与自动载入叠加,每条历史出现两次
# (zsh 的 fc -RI 是要手动读,不能照搬)。见 2026-09-11 review。

# OSC 0 终端标题 + OSC 7 cwd,每 prompt 前发一次;
# 并恢复光标闪烁(vim/tmux 退出后无人复位 ?12l,对应 zsh round-136)。
# git-bash(MSYS/MINGW)的 $PWD 是 MSYS 形态(/c/Users/…),前端
# normalizeOsc7Path 只还原 /C:/ 盘符形态,发 /c/... 会被判非法 →
# validate_tab_cwd 每 prompt 回退 $HOME 并打通知。用 `pwd -W` 取盘符形态
# (C:/Users/…)再补前导 `/`(得 /C:/...,前端还原)。
_kaya_emit_osc7() {{
  local _kaya_p="$PWD"
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) _kaya_p="/$(pwd -W 2>/dev/null || printf '%s' "$PWD")" ;;
  esac
  printf '\033]7;file://%s%s\007' "$HOSTNAME" "$_kaya_p"
}}
_kaya_precmd() {{ printf '\033]0;bash\007\033[?12h'; _kaya_emit_osc7; }}
PROMPT_COMMAND="_kaya_precmd${{PROMPT_COMMAND:+; $PROMPT_COMMAND}}"

# 链入用户 rc(用户自定义覆盖我们的定义,user wins)。
source "$HOME/.bashrc" 2>/dev/null
{managed_codex_path}
"#,
        tab_id = tab_id,
        managed_codex_path = MANAGED_CODEX_PATH_INIT,
    )
}

/// 写 per-tab `kaya-rc.bash` 到 `<temp>/kaya-<uuid>/`,返回该目录(存进
/// PtyEntry.zdotdir,关闭时 remove_dir_all 清理)。
fn install_session_bashrc(tab_id: &str) -> Result<std::path::PathBuf, String> {
    use std::fs;
    use std::path::PathBuf;
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return Err(format!(
            "install_session_bashrc: invalid tab_id {tab_id:?} (must match ^[A-Za-z0-9_-]{{1,64}}$)"
        ));
    }
    let dir: PathBuf = std::env::temp_dir().join(format!("kaya-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir)
        .map_err(|e| format!("create_dir_all({}) failed: {e}", dir.display()))?;
    record_session_init_dir(&dir);
    // 与 zshrc 同理:HISTFILE 的父目录必须先存在,bash 才会写。
    let history_dir = kaya_core::history::io::history_dir();
    fs::create_dir_all(&history_dir)
        .map_err(|e| format!("create_dir_all({}) failed: {e}", history_dir.display()))?;
    let rc_path = dir.join("kaya-rc.bash");
    fs::write(&rc_path, render_session_bashrc(tab_id))
        .map_err(|e| format!("write {} failed: {e}", rc_path.display()))?;
    Ok(dir)
}

// ─── Windows 移植 Phase 2:per-session PowerShell init.ps1 ─────────────────
//
// `install_session_zshrc` 的 PowerShell 对应物(2026-08-24)。zsh 用
// ZDOTDIR 重定向启动文件;PowerShell 没有等价机制,改用
// `powershell.exe -NoExit -NoLogo -ExecutionPolicy Bypass -File <init.ps1>`
// 显式执行 per-tab 初始化脚本 —— 脚本在交互会话建立前跑完,对应 zshrc
// 在 zle 激活前 source 的时序特性(init 无可见噪声的不变量同源)。
//
// 目录与清理机制完全复用 round-82:per-session 唯一目录
// `<temp>/kaya-<uuid>/` 里放 `init.ps1`,目录路径存进 PtyEntry.zdotdir
// 字段,close_shell_session 的 remove_dir_all 清理时机与 zshrc 一致。
//
// `-ExecutionPolicy Bypass` 必须带:Windows 客户端默认执行策略
// (Restricted)会拒绝执行任何 .ps1 文件,不带则会话启动即失败。
// 脚本由 kaya 自己生成在 per-session 私有目录,内容与 zshrc 模板同为
// 受信生成物,绕过策略不扩大攻击面(与 zshrc 不经过任何签名检查同理)。

/// 渲染 per-tab init.ps1 的内容。纯函数(无 I/O),Windows-only 路径的
/// 模板正确性因此能在 macOS host 上单测锁定(Phase 2 纪律:能抽纯函数
/// 就抽纯函数)。占位符用 `__KAYA_*__` + replace,不用 format! —— 模板
/// 里 PowerShell 的 `{}` 脚本块与 format! 占位符语法冲突。
///
/// `history_dir` / `history_path` 插进单引号 PS 字符串,`'` 按
/// PowerShell 规则双写转义。tab_id 已过 is_valid_tab_id 校验
/// (^[A-Za-z0-9_-]{1,64}$),history 路径的用户名部分理论上可含 `'`,
/// 与 zshrc 模板的 tab_id 插值同一防护层。
#[cfg(test)]
fn render_session_init_ps1(history_dir: &str, history_path: &str) -> String {
    render_session_init_ps1_with_agy_resume(history_dir, history_path, Some("agy -c"))
}

fn sanitize_agy_resume_command(agy_resume_command: Option<&str>) -> Option<String> {
    let cmd = agy_resume_command?.trim();
    if cmd.is_empty() || cmd.len() > 4096 || cmd.chars().any(char::is_control) {
        return None;
    }
    let mut parts = cmd.split_ascii_whitespace();
    let exe = parts.next()?;
    if !kaya_core::agents::catalog::is_safe_executable_token(exe) || exe.starts_with('-') {
        return None;
    }
    let mut tokens = vec![exe];
    for arg in parts {
        if !arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-=".contains(&b))
        {
            return None;
        }
        tokens.push(arg);
    }
    Some(tokens.join(" "))
}

fn render_session_init_ps1_with_agy_resume(
    history_dir: &str,
    history_path: &str,
    agy_resume_command: Option<&str>,
) -> String {
    let esc = |s: &str| s.replace('\'', "''");
    let sanitized = sanitize_agy_resume_command(agy_resume_command);
    let agy_resume_body = sanitized.as_deref().unwrap_or("# agy resume disabled");
    let template = r#"# kaya per-session PowerShell startup(Windows 移植 Phase 2, 2026-08-24)
#
# 本文件由 pty_tauri.rs::create_shell_session 生成(install_session_init_ps1),
# tab 关闭时随 per-session 目录一并删除(与 zsh 版 .zshrc 同机制)。
# 经 `powershell.exe -NoExit -NoLogo -File <本文件>` 启动:脚本在交互
# 会话建立前执行,对应 zsh 在 zle 激活前 source $ZDOTDIR/.zshrc 的时序。
#
# 与 zshrc 模板的职责对应关系:
#   zsh precmd 的 \e]0;zsh\a sentinel   → 下方 prompt 函数的 \e]0;pwsh\a
#   zsh precmd 的 \e[?12h(光标 blink) → prompt 函数同款
#   zsh emit_osc7_cwd(OSC 7 cwd)      → prompt 函数的 file:///C:/ 发射
#   zsh preexec 的 \e]2;<首词>\a 标题   → 下方 Enter keyhandler
#   HISTFILE per-tab(round-111)       → Set-PSReadLineOption -HistorySavePath
#   INC_APPEND_HISTORY(round-119)     → -HistorySaveStyle SaveIncrementally
#   fc -RI(跨会话增量读)             → 无直接等价,首版不做(PSReadLine
#                                       启动时自动读 HistorySavePath 全量)
#   bracketed paste(round-120)        → ConPTY/PSReadLine 默认支持,无需处理
#   PROMPT_EOL_MARK(round-136)        → PowerShell 无 PROMPT_SP 概念,不适用
#   LC_ALL/LANG/LC_CTYPE 注入          → 下方 [Console] UTF-8 三行
#   source $HOME/.zshrc                → 下方 dot-source $PROFILE
#   (zsh 无对应,2026-10-10)           → 下方 Sync-KayaPath 会话内 PATH 同步

# 控制台 UTF-8:Windows 没有 LC_* locale 概念;Windows PowerShell 5.1
# 默认按系统 ANSI codepage 编解码,中文输出/输入会乱码。对应 macOS 侧
# configure_pty_command 的 LC_ALL/LANG/LC_CTYPE=UTF-8 注入。
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
[Console]::InputEncoding = [System.Text.Encoding]::UTF8
$OutputEncoding = [System.Text.Encoding]::UTF8
# 读侧默认编码(W1.4, 2026-08-28):PS 5.1 的 Get-Content 等 -Encoding
# 默认 Default(系统 ANSI codepage),读无 BOM UTF-8 文件在字符串层即乱码,
# 下游救不回;会话级拉成 UTF-8。pwsh 7 默认已是 UTF-8,本行是无害 no-op。
# 与 run_shell 的 -Command prelude(env.rs shell_exec_args W1.4)同语义。
$PSDefaultParameterValues['*:Encoding'] = 'utf8'

# per-tab 历史落盘(对应 round-111 per-tab HISTFILE)。SaveIncrementally
# 对应 round-119 INC_APPEND_HISTORY(每条命令后立即 flush,防强杀丢历史)。
# try/catch:旧版 PSReadLine 无 HistorySaveStyle 参数时降级,不阻塞会话。
if (-not (Test-Path '__KAYA_HISTORY_DIR__')) {
    New-Item -ItemType Directory -Force -Path '__KAYA_HISTORY_DIR__' | Out-Null
}
try {
    Set-PSReadLineOption -HistorySavePath '__KAYA_HISTORY_PATH__' -HistorySaveStyle SaveIncrementally
} catch {}

# 加载用户 $PROFILE(对应 zsh `-l` + zshrc 末尾 `source $HOME/.zshrc`):
# 用户预期环境/alias/conda 与原生终端一致,这是 PTY 语义关键不变量。
# 顺序:必须在 kaya 覆写 prompt 之前 —— 用户 profile 常自带 prompt
# (oh-my-posh 等),PowerShell 的 prompt 是单一全局函数,后定义者赢,
# kaya 的 prompt 必须收尾,否则 OSC 7 cwd 跟踪与 scrollback sentinel
# 全部失效(功能不变量,不是装饰)。这与 zsh「hook 先定义、用户 rc
# 可覆盖」原则相反,差异理由:zsh hook 是函数链(precmd_functions)
# 天然可叠加;PowerShell prompt 无法叠加。用户要自定义 prompt,可在
# $PROFILE 里自行包一层 kaya 的(首版不处理,待真机验证后跟进)。
if (Test-Path $PROFILE) {
    . $PROFILE
}

# 会话内 PATH 同步(2026-10-10,winget 新装软件要新开 tab 的修复):
# PTY 子进程 env 在建 tab 时定型,winget 等安装器只写注册表 PATH +
# 广播 WM_SETTINGCHANGE,已打开的会话收不到 —— 每个 prompt 从注册表
# 现读 Machine/User PATH([Environment]::GetEnvironmentVariable 读
# REG_EXPAND_SZ 会按当前进程 env 展开),把当前 $env:Path 缺失的段
# 追加到尾部。语义是非破坏式「只追加缺失段」:会话内用户手动
# prepend/append 的条目一律保留,已有的段(小写比对)跳过。
# 已知取舍(2026-10-10 review round-1 Minor):「只追加缺失段」无法
# 区分「用户故意从会话 PATH 里删了某段」与「建 tab 时就缺」——
# 前者会在下个 prompt 被注册表段重新追加;要剔除某段请改注册表
# 或新开 tab,不要当 bug 报。
# 注册表读是亚毫秒级;任何失败静默跳过,绝不影响 prompt 本身。
# 已知边界(2026-10-11 发版 review 记录):REG_EXPAND_SZ 的 %VAR% 展开
# 用的是本 tab 进程 env(建 tab 时定型的快照)—— tab 打开后才创建的
# 注册表变量若被新增的 Path 段引用,展开时查不到,追加进来的段会保留
# 字面 %VAR%(死段,新开 tab 才解)。与上方「只追加缺失段」取舍同类,
# 不当 bug 报。
function global:Sync-KayaPath {
    try {
        $seen = @{}
        foreach ($seg in ($env:Path -split ';')) {
            if ($seg) { $seen[$seg.ToLower()] = $true }
        }
        $missing = @()
        foreach ($src in @([Environment]::GetEnvironmentVariable('Path', 'Machine'), [Environment]::GetEnvironmentVariable('Path', 'User'))) {
            if (-not $src) { continue }
            foreach ($seg in ($src -split ';')) {
                if ($seg -and -not $seen.ContainsKey($seg.ToLower())) {
                    $seen[$seg.ToLower()] = $true
                    $missing += $seg
                }
            }
        }
        if ($missing.Count -gt 0) {
            $env:Path = $env:Path + ';' + ($missing -join ';')
        }
    } catch {}
}

# 会话启动先同步一次(此后每个 prompt 还会再跑,见 global:prompt)。
# 位置在 $PROFILE dot-source 之后:用户 profile 改过的 PATH 也参与
# 去重,不会被注册表段重复追加。
Sync-KayaPath

# 每个 PTY 单独保留一个定长目录证明，避免把项目路径拼入续聊输入。
# PowerShell 的 FileSystem runspace 位置与 Win32 进程 cwd 分开维护。
$global:KayaAgyResumeProofPath = [IO.Path]::Combine($PSScriptRoot, 'agy-resume.cwd')
$global:KayaAgyResumeProofSalt = [IO.Path]::GetFileName($PSScriptRoot)
function global:Get-KayaAgyResumeDirectoryProof {
    try {
        $loc = $executionContext.SessionState.Path.CurrentLocation
        if ($loc.Provider.Name -ne 'FileSystem' -or $loc.ProviderPath -notmatch '^[A-Za-z]:[\\/]') { return }
        $current = $loc.ProviderPath.Replace('\', '/')
        # NativeCommandProcessor 会对 WorkingDirectory 再做 wildcard unescape。
        $native = [System.Management.Automation.WildcardPattern]::Unescape($current)
        if ($current -cne $native -or ![IO.Directory]::Exists($current)) { return }
        $sha = [Security.Cryptography.SHA256]::Create()
        try {
            $utf8 = [Text.UTF8Encoding]::new($false, $true)
            $bytes = $utf8.GetBytes($global:KayaAgyResumeProofSalt + [char]0 + $current)
            return [BitConverter]::ToString($sha.ComputeHash($bytes)).Replace('-', '').ToLowerInvariant()
        } finally {
            $sha.Dispose()
        }
    } catch {}
}

function global:Invoke-KayaAgyDirectoryResume([string] $Proof) {
    # 键已交给 PowerShell，实际运行前再次使用同一 runspace 的目录。
    if ($Proof -cmatch '^[0-9a-f]{64}$' -and (Get-KayaAgyResumeDirectoryProof) -ceq $Proof) {
        __KAYA_AGY_RESUME_COMMAND__
    }
}

# Enter keyhandler:对应 zsh preexec 的 OSC 2 标题(`\e]2;<首词>\a`)。
# PowerShell 没有 preexec hook 概念,PSReadLine keyhandler 是等价物。
# 位置(review 2026-08-24 Minor-1):必须在 $PROFILE dot-source 之后
# 安装 —— 与「kaya prompt 必须收尾」同原则,PSReadLine keyhandler 同
# 样是后定义者赢,用户 profile 若覆写 Enter handler 会把 kaya 的
# OSC 2 块边界打掉。
try {
    Set-PSReadLineKeyHandler -Key Enter -ScriptBlock {
        try { [IO.File]::Delete($global:KayaAgyResumeProofPath) } catch {}
        $line = $null
        $cursor = $null
        [Microsoft.PowerShell.PSConsoleReadLine]::GetBufferState([ref]$line, [ref]$cursor)
        if ($line) {
            $first = ($line.Trim() -split '\s+')[0]
            if ($first) {
                [Console]::Write([char]27 + ']2;' + $first + [char]7)
            }
        }
        [Microsoft.PowerShell.PSConsoleReadLine]::AcceptLine()
    }
} catch {}

# kaya prompt:更新 OSC 0 标题 + 恢复光标 blink + OSC 7 cwd,
# 再返回简洁提示符。对应 zsh precmd 的全部职责。
function global:prompt {
    # PATH 会话内同步(2026-10-10):winget 新装的软件对当前 tab
    # 立即可见,无需新开 tab;非破坏式只追加缺失段,见 Sync-KayaPath
    # 定义处注释。
    Sync-KayaPath
    try {
        [IO.File]::WriteAllText($global:KayaAgyResumeProofPath, [string](Get-KayaAgyResumeDirectoryProof))
    } catch {}
    # OSC 0:对应 zsh precmd 的 `print -n "\e]0;zsh\a"`,更新标题。
    [Console]::Write([char]27 + ']0;pwsh' + [char]7)
    # 光标 blink 恢复:对应 zsh precmd 的 \e[?12h(vim/TUI 退出后光标
    # 可能停在 ?12l 静止态,每个 prompt 恢复一次,见 round-136)。
    [Console]::Write([char]27 + '[?12h')
    # OSC 7 cwd:对应 zsh emit_osc7_cwd 的 `\e]7;file://${HOST}${PWD}\a`。
    # Windows 契约(osc7/parser.rs 与 osc7Scanner.ts 两侧解析同步):
    #   file:///<drive>:/<path> —— 空 host;反斜杠归一为 `/`;
    #   每个路径段按 [uri]::EscapeDataString percent-encode(空格 → %20,
    #   非 ASCII → UTF-8 %XX);盘符段(C:)原样不编码。
    # 仅 FileSystem 盘符路径发射;UNC(\\server\share)与其他 provider
    # (注册表 HKCU: 等)跳过 —— 与 trusted-root 的 UNC deny 对齐,
    # parser 侧对 `//` 开头同样一律拒。
    # try/catch(review 2026-08-24 Important-4):非 FileSystem provider
    # (如 `cd HKCU:\`)下 `.ProviderPath` 抛 RuntimeException,prompt
    # 函数不兜住会让每个 prompt 都打印错误 —— 与模板内其他防御块一致,
    # 失败时静默跳过本次 OSC 7 发射($p 保持 $null,提示符退化为
    # `PS >`,功能不受影响)。
    try {
        $loc = $executionContext.SessionState.Path.CurrentLocation
        $p = $loc.ProviderPath
        if ($p -match '^[A-Za-z]:') {
            $drive = $p.Substring(0, 2)
            $rest = ''
            if ($p.Length -gt 2) {
                $rest = ($p.Substring(2) -replace '\\', '/')
            }
            $enc = ($rest.Split('/') | ForEach-Object { [uri]::EscapeDataString($_) }) -join '/'
            [Console]::Write([char]27 + ']7;file:///' + $drive + $enc + [char]7)
        }
    } catch {}
    # 简洁提示符:PowerShell 默认形态。scrollback 清洗按 sentinel 锚定,
    # 不解析 prompt 内容,此字符串可自由调整。
    "PS $p$('>' * ($nestedPromptLevel + 1)) "
}
"#;
    template
        .replace("__KAYA_HISTORY_DIR__", &esc(history_dir))
        .replace("__KAYA_HISTORY_PATH__", &esc(history_path))
        .replace("__KAYA_AGY_RESUME_COMMAND__", agy_resume_body)
}

/// 写 per-session `init.ps1` 到私有目录,返回目录路径(供 spawn
/// `-File` 引用 + PtyEntry 清理)。与 `install_session_zshrc` 同构:
/// tab_id 校验、history 目录预建(round-111 C4 同款竞态防护)、
/// temp 下 per-session 唯一目录。全平台编译(纯 std fs)以便 macOS
/// host 跑单测;生产只在 is_powershell_name 分支调用(Windows)。
fn install_session_init_ps1(tab_id: &str) -> Result<std::path::PathBuf, String> {
    #[cfg(not(test))]
    let agy_resume_command =
        kaya_core::agents::catalog::load_catalog().antigravity_resume_command();
    #[cfg(test)]
    let agy_resume_command =
        kaya_core::agents::catalog::load_catalog_from(None).antigravity_resume_command();
    install_session_init_ps1_with_agy_resume(tab_id, agy_resume_command.as_deref())
        .map(|(dir, _)| dir)
}

fn install_session_init_ps1_with_agy_resume(
    tab_id: &str,
    agy_resume_command: Option<&str>,
) -> Result<(std::path::PathBuf, Option<String>), String> {
    use std::fs;
    use std::path::PathBuf;

    // 与 install_session_zshrc 同一防护(round-111 review):tab_id 来自
    // 公开 IPC,最终插进脚本模板 —— 必须拒绝 shell/PS 元字符。
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return Err(format!(
            "install_session_init_ps1: invalid tab_id {tab_id:?} (must match ^[A-Za-z0-9_-]{{1,64}}$)"
        ));
    }

    let dir: PathBuf = std::env::temp_dir().join(format!("kaya-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir)
        .map_err(|e| format!("create_dir_all({}) failed: {e}", dir.display()))?;
    record_session_init_dir(&dir);
    let ps1_path = dir.join("init.ps1");
    // round-111 C4 同款:PSReadLine 的 HistorySavePath 父目录必须在会话
    // 启动前存在(模板里也有 New-Item 兜底,这里是同步预建双保险,
    // 与 zshrc 路径的 fs::create_dir_all 对齐)。
    let history_dir = kaya_core::history::io::history_dir();
    fs::create_dir_all(&history_dir)
        .map_err(|e| format!("create_dir_all({}) failed: {e}", history_dir.display()))?;
    let history_path = kaya_core::history::io::history_path_for_tab(tab_id);
    let baked = sanitize_agy_resume_command(agy_resume_command).map(|cmd| format!("{cmd}\r"));
    let content = render_session_init_ps1_with_agy_resume(
        &history_dir.to_string_lossy(),
        &history_path.to_string_lossy(),
        agy_resume_command,
    );
    // review 2026-08-24 Important-1:写入时前置 UTF-8 BOM —— Windows
    // PowerShell 5.1(powershell.exe 兜底分支)对无 BOM 的 .ps1 按系统
    // ANSI codepage(GBK 等)解码;模板含 CJK 注释,插值路径还可含非
    // ASCII 用户名,误读会让 HistorySavePath 拿到乱码路径,per-tab
    // 历史静默失效。pwsh 7 与 PS 5.1 都按 BOM 正确识别 UTF-8。
    fs::write(&ps1_path, format!("\u{feff}{content}"))
        .map_err(|e| format!("write {} failed: {e}", ps1_path.display()))?;
    Ok((dir, baked))
}

// ─── Windows 移植 Phase 2:init.ps1 单测(macOS host 可跑)─────────────────
//
// Windows-only 的 spawn / ConPTY 行为无法本机验证(待真机),但模板
// 渲染与文件安装是纯函数 + std fs,在 macOS 上直接测。
#[cfg(test)]
mod phase2_init_ps1_tests {
    use super::{
        install_session_bashrc, install_session_init_ps1, render_session_bashrc,
        render_session_init_ps1,
    };
    use std::fs;

    #[test]
    fn render_bashrc_emits_bash_title_and_cwd_sentinels() {
        // bash rcfile 通过 OSC 0 更新终端标题,并另发 OSC 7 cwd。
        let s = render_session_bashrc("tab1");
        assert!(
            s.contains(r"\033]0;bash\007"),
            "bash rcfile 必须发射 OSC 0 bash sentinel; got: {s:?}"
        );
        assert!(
            s.contains(r"\033]7;file://"),
            "bash rcfile 必须发射 OSC 7 cwd; got: {s:?}"
        );
        // 2026-09-11 review:git-bash 的 $PWD 是 /c/... MSYS 形态,必须用
        // `pwd -W` 转盘符形态,否则前端 cwd 校验每 prompt 回退 $HOME。
        assert!(
            s.contains("pwd -W") && s.contains("MINGW*|MSYS*|CYGWIN*"),
            "bash rcfile 必须对 MSYS/MINGW 用 pwd -W 取盘符路径; got: {s:?}"
        );
        assert!(
            s.contains("HISTFILE=\"$HOME/.kaya/history/tab1.history\""),
            "bash rcfile 必须指向 per-tab HISTFILE; got: {s:?}"
        );
        assert!(
            s.contains("source \"$HOME/.bashrc\""),
            "bash rcfile 必须链入用户 ~/.bashrc; got: {s:?}"
        );
    }

    #[test]
    fn install_bashrc_rejects_invalid_tab_id_and_writes_rcfile() {
        assert!(install_session_bashrc("../evil").is_err());
        let dir = install_session_bashrc("tab-1").expect("install bashrc");
        let rc = dir.join("kaya-rc.bash");
        assert!(rc.is_file(), "kaya-rc.bash not written: {rc:?}");
        assert!(fs::read_to_string(&rc).unwrap().contains("HISTFILE="));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_inits_ps1_emits_pwsh_title_and_cwd_sentinels() {
        // 模板 prompt 函数用 [char]27 + ']0;pwsh' + [char]7 更新标题,
        // 并单独发射 OSC 7 cwd。
        let s = render_session_init_ps1(
            "C:/Users/t/.kaya/history",
            "C:/Users/t/.kaya/history/tab1.history",
        );
        assert!(
            s.contains("']0;pwsh'"),
            "init.ps1 prompt 必须发射 pwsh OSC 0 sentinel; got: {s:?}"
        );
        assert!(
            s.contains("']7;file:///'"),
            "init.ps1 prompt 必须发射 file:/// 形式的 OSC 7; got: {s:?}"
        );
    }

    #[test]
    fn render_init_ps1_interpolates_history_paths() {
        let s = render_session_init_ps1(
            "C:/Users/t/.kaya/history",
            "C:/Users/t/.kaya/history/abc-123.history",
        );
        assert!(
            s.contains("-HistorySavePath 'C:/Users/t/.kaya/history/abc-123.history'"),
            "HistorySavePath 必须指向 per-tab 历史文件; got: {s:?}"
        );
        assert!(
            s.contains("Test-Path 'C:/Users/t/.kaya/history'"),
            "模板必须含 history 目录的 Test-Path 预建; got: {s:?}"
        );
        assert!(
            s.contains("SaveIncrementally"),
            "历史必须增量落盘(对应 INC_APPEND_HISTORY); got: {s:?}"
        );
        // 占位符必须全部被替换
        assert!(!s.contains("__KAYA_"), "存在未替换的占位符: {s:?}");
    }

    #[test]
    fn render_init_ps1_sets_utf8_default_encoding_for_file_reads() {
        // W1.4(2026-08-28):shell 解析落到 powershell.exe 5.1 的 tab 里,
        // 用户直接 Get-Content 一个无 BOM 的 UTF-8 文件会按系统 ANSI
        // codepage(中文 Windows GBK)解码出「鍏ㄥ灚」式乱码 —— 读侧
        // 默认编码必须在会话级拉成 UTF-8,与 run_shell prelude(W1.4,
        // env.rs shell_exec_args)同语义。pwsh 7 默认已是 UTF-8,此行
        // 对它是无害 no-op。
        let s = render_session_init_ps1("d", "p");
        assert!(
            s.contains("$PSDefaultParameterValues['*:Encoding'] = 'utf8'"),
            "init.ps1 必须把 PS 5.1 的 -Encoding 读默认拉成 UTF-8; got: {s:?}"
        );
    }

    #[test]
    fn render_init_ps1_escapes_single_quotes_in_paths() {
        // 用户名含 `'`(如 O'Brien)时,插值进单引号 PS 字符串必须双写
        // 转义,否则模板被提前闭合并注入任意 PowerShell。
        let s = render_session_init_ps1(
            "C:/Users/o'brien/.kaya/history",
            "C:/Users/o'brien/.kaya/history/t.history",
        );
        assert!(s.contains("'C:/Users/o''brien/.kaya/history'"));
        assert!(!s.contains("'C:/Users/o'brien"));
    }

    #[test]
    fn render_init_ps1_dot_sources_profile_before_prompt_override() {
        // 顺序契约:$PROFILE dot-source 必须出现在 `function global:prompt`
        // 之前(kaya prompt 收尾,否则 OSC 7 / sentinel 全失效)。
        let s = render_session_init_ps1("d", "p");
        let profile_idx = s.find(". $PROFILE").expect("profile dot-source");
        let prompt_idx = s.find("function global:prompt").expect("prompt override");
        assert!(
            profile_idx < prompt_idx,
            "$PROFILE 必须在 kaya 覆写 prompt 之前加载"
        );
    }

    #[test]
    fn render_init_ps1_keyhandler_installed_after_profile_dot_source() {
        // Minor-1(review 2026-08-24):Enter keyhandler(OSC 2 块边界)
        // 必须在 $PROFILE dot-source 之后安装 —— PSReadLine keyhandler
        // 与 prompt 同为后定义者赢,用户 profile 若覆写 Enter handler
        // 会把先装的 kaya handler 打掉,scrollback 清洗的块边界静默
        // 失效。顺序契约:profile < keyhandler < prompt 覆写。
        let s = render_session_init_ps1("d", "p");
        let profile_idx = s.find(". $PROFILE").expect("profile dot-source");
        let keyhandler_idx = s
            .find("Set-PSReadLineKeyHandler -Key Enter")
            .expect("Enter keyhandler");
        let prompt_idx = s.find("function global:prompt").expect("prompt override");
        assert!(
            profile_idx < keyhandler_idx && keyhandler_idx < prompt_idx,
            "Enter keyhandler 必须在 $PROFILE 之后、kaya prompt 覆写之前安装"
        );
    }

    #[test]
    fn render_init_ps1_osc7_wrapped_in_try_catch() {
        // Important-4(review 2026-08-24):非 FileSystem provider
        // (`cd HKCU:\`)下 `.ProviderPath` 抛 RuntimeException,prompt
        // 函数不兜住会让每个 prompt 都打印错误。OSC 7 段必须包在
        // try {} catch {} 里(与模板内其他防御块一致)。
        let s = render_session_init_ps1("d", "p");
        let provider_idx = s.find("$p = $loc.ProviderPath").expect("ProviderPath read");
        // ProviderPath 读取之前最近一次 try { 必须比最近一次 } catch {}
        // 更近(即读取点在 try 块内)。
        let try_before = s[..provider_idx].rfind("try {").expect("try block");
        let catch_before = s[..provider_idx].rfind("} catch {}");
        assert!(
            catch_before.is_none_or(|c| try_before > c),
            ".ProviderPath 必须位于 try 块内"
        );
        let catch_after = s[provider_idx..]
            .find("} catch {}")
            .expect("OSC 7 段后必须有 catch");
        let osc7_emit = s[provider_idx..].find("']7;file:///'").expect("OSC 7 emit");
        assert!(
            osc7_emit < catch_after,
            "OSC 7 发射必须在 catch 之前(同在 try 块内)"
        );
    }

    #[test]
    fn install_session_init_ps1_writes_utf8_bom() {
        // Important-1(review 2026-08-24):Windows PowerShell 5.1 对无
        // BOM 的 .ps1 按系统 ANSI codepage 解码,模板含 CJK 注释、非
        // ASCII 用户名的插值路径会被误读 —— 文件必须以 UTF-8 BOM
        // (EF BB BF)开头,pwsh 7 / PS 5.1 都按 BOM 识别。
        let _lock = crate::HOME_LOCK.lock();
        let dir = install_session_init_ps1("bom-tab-id").expect("install_session_init_ps1");
        let bytes = fs::read(dir.join("init.ps1")).expect("read init.ps1");
        assert!(
            bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
            "init.ps1 必须以 UTF-8 BOM 开头; got: {:02X?}",
            &bytes[..bytes.len().min(3)]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_session_init_ps1_creates_dir_and_init_file() {
        // HOME_LOCK:install 内部经 history_dir() 读 HOME,与
        // round_82_tests 同一竞态防护。
        let _lock = crate::HOME_LOCK.lock();
        let dir = install_session_init_ps1("test-tab-id").expect("install_session_init_ps1");
        assert!(dir.is_dir(), "init dir not created: {dir:?}");
        let ps1 = dir.join("init.ps1");
        assert!(ps1.is_file(), "init.ps1 not written: {ps1:?}");
        let content = fs::read_to_string(&ps1).expect("read init.ps1");
        assert!(
            content.contains("function global:prompt"),
            "init.ps1 必须覆写全局 prompt; got: {content:?}"
        );
        assert!(
            content.contains("test-tab-id.history"),
            "init.ps1 必须引用 per-tab 历史文件; got: {content:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_session_init_ps1_rejects_invalid_tab_id() {
        // 与 install_session_zshrc 同一防护:tab_id 插进脚本模板,
        // 拒绝 PS 元字符/路径逃逸。
        let r = install_session_init_ps1("'; touch /tmp/pwn; #");
        assert!(r.is_err(), "invalid tab_id must be rejected");
        let r = install_session_init_ps1("../escape");
        assert!(r.is_err(), "path traversal tab_id must be rejected");
    }

    #[test]
    fn render_init_ps1_syncs_path_every_prompt() {
        // 2026-10-10(winget 新装软件要新开 tab 的修复):PTY 子进程
        // env 在建 tab 时定型,已打开 tab 永不刷新 —— 模板必须在每个
        // prompt 从注册表把缺失 PATH 段补进 $env:Path。锁三处:函数
        // 定义、会话启动首跑、prompt 内调用;外加非破坏式语义锁
        // (只追加,绝不清空重建 $env:Path)。
        let s = render_session_init_ps1("d", "p");
        let def_idx = s
            .find("function global:Sync-KayaPath")
            .expect("Sync-KayaPath 函数定义缺失");
        let prompt_idx = s.find("function global:prompt").expect("prompt override");
        assert!(
            def_idx < prompt_idx,
            "Sync-KayaPath 定义必须先于 kaya prompt(prompt 内要调用)"
        );
        // 会话启动首跑:定义之后、prompt 定义之前有一次裸调用(且在
        // $PROFILE dot-source 之后,用户 profile 改的 PATH 参与去重)。
        let between = &s[def_idx..prompt_idx];
        assert!(
            between.contains("\nSync-KayaPath"),
            "会话启动时必须裸调用一次 Sync-KayaPath; got: {between:?}"
        );
        let profile_idx = s.find(". $PROFILE").expect("profile dot-source");
        assert!(
            profile_idx < def_idx,
            "Sync-KayaPath 定义/首跑必须在 $PROFILE dot-source 之后"
        );
        // prompt 体内每个 prompt 调用一次。
        let prompt_body = &s[prompt_idx..];
        assert!(
            prompt_body.contains("Sync-KayaPath"),
            "global:prompt 必须调用 Sync-KayaPath(每 prompt 同步 PATH)"
        );
        // 非破坏式语义锁:只把缺失段追加到尾部,绝不清空重建
        // $env:Path(那会丢掉用户在会话内手动加的条目)。
        assert!(
            s.contains("$env:Path = $env:Path + ';'"),
            "Sync-KayaPath 必须是非破坏式「只追加缺失段」; got: {s:?}"
        );
        assert!(
            !s.contains("$env:Path = ($"),
            "Sync-KayaPath 不得重建 $env:Path(破坏式)"
        );
    }
}

// ─── round-82 unit tests ──────────────────────────────────────────────────
//
// Verified-by-execution tests (we ran them with `bash` shell
// before writing the code) confirm that:
//   1. `ZDOTDIR=/path zsh -i -l -c 'type preexec'` reports
//      `preexec is a shell function from /path/.zshrc`.
//   2. The .zshrc contents are silent (no stdout noise during
//      interactive startup) when only function definitions + a
//      `source $HOME/.zshrc` line are present.
//   3. `zsh -c "<defs>; zsh -l"` does NOT propagate the function
//      table (this is the bug the round-82 ZDOTDIR approach fixes
//      — we kept the verification around as a regression test).
#[cfg(test)]
mod round_82_tests {
    use std::fs;
    // 仅 zsh spawn 测试(#[cfg(unix)])使用;Windows 无 zsh。
    #[cfg(unix)]
    use std::process::Command;

    use super::install_session_zshrc;

    /// Helper: run a shell command and return (stdout, stderr,
    /// exit_status). 仅 unix:zsh 在 Windows 上不存在,对应测试
    /// 已 cfg(unix) 门控(2026-08-25 Windows CI 修复)。
    #[cfg(unix)]
    fn run(cmd: &str, args: &[&str]) -> (String, String, i32) {
        let out = Command::new(cmd).args(args).output();
        match out {
            Ok(o) => {
                let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&o.stderr).into_owned();
                (stdout, stderr, o.status.code().unwrap_or(-1))
            }
            Err(e) => (String::new(), format!("spawn failed: {e}"), -1),
        }
    }

    #[test]
    fn install_session_zshrc_creates_dir_and_dot_zshrc() {
        // Round-119 review: this test calls `install_session_zshrc`,
        // which reads HOME via `core_get_home_dir` and
        // `kaya_core::history::io::history_dir()` mid-call (to
        // pre-create the per-user history dir, round-111 C4 fix).
        // Without the shared `HOME_LOCK`, a parallel test in another
        // module (`history_tauri::tests`, `round_89_tests`) can swap
        // HOME underneath us — observed as `create_dir_all` failing
        // with `os error 22 (EINVAL)` because the parent path's tmp
        // dir was already cleaned up. Take the shared lock so HOME
        // is stable for the entire function call.
        let _lock = crate::HOME_LOCK.lock();
        let dir = install_session_zshrc("test-tab-id").expect("install_session_zshrc");
        assert!(dir.is_dir(), "zdotdir not created: {dir:?}");
        let zshrc = dir.join(".zshrc");
        assert!(zshrc.is_file(), ".zshrc not written: {zshrc:?}");
        let content = fs::read_to_string(&zshrc).expect("read .zshrc");
        assert!(
            content.contains("preexec()"),
            ".zshrc must define preexec; got: {content:?}"
        );
        assert!(
            content.contains("precmd()"),
            ".zshrc must define precmd; got: {content:?}"
        );
        // Cleanup so the test doesn't litter /tmp.
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_session_zshrc_content_is_silent_at_source_time() {
        // No top-level `echo` or other stdout-producing commands in
        // the generated .zshrc. The function definitions themselves
        // don't print; only the user's own .zshrc might (out of
        // our control). Multi-line function bodies are skipped via
        // brace-depth tracking — `print -n` inside precmd() (added
        // round-111) is harmless because it only fires on prompt
        // rendering, not at zshrc source time.
        let _lock = crate::HOME_LOCK.lock();
        let dir = install_session_zshrc("test-tab-id").expect("install_session_zshrc");
        let zshrc = dir.join(".zshrc");
        let content = fs::read_to_string(&zshrc).expect("read .zshrc");
        let mut brace_depth: usize = 0;
        for line in content.lines() {
            let trimmed = line.trim_start();
            let opens = trimmed.matches('{').count();
            let closes = trimmed.matches('}').count();
            // Only assert "no top-level stdout noise" when we're at
            // depth 0 — i.e. outside any function/control block.
            if brace_depth == 0 {
                assert!(
                    !trimmed.starts_with("echo "),
                    ".zshrc must not contain top-level `echo` (would print \
                     during zsh startup and be visible to the user); got: {line:?}"
                );
                // Block `print` (zsh builtin) — writes plain text to
                // stdout and would surface in scrollback. Allow `printf`
                // only when its argument is a single-quoted escape
                // sequence (consumed by the terminal as CSI / OSC control
                // bytes, invisible to the user as text). This exempts
                // the round-118 DEC 2026 capability declaration
                // (`printf '\e[?2026h'`) and any future escape-only
                // printfs (OSC 7 cwd, OSC 0 title). Reject any printf
                // with mixed escape+text or unquoted args — the
                // strictness bias keeps a future plain-text printf from
                // silently dropping into the user's scrollback.
                let bytes = trimmed.as_bytes();
                let is_zsh_print = trimmed.starts_with("print")
                    && bytes.len() > 5
                    && (bytes[5] == b' ' || bytes[5] == b'\t');
                assert!(
                    !is_zsh_print,
                    ".zshrc must not contain top-level zsh `print` builtin; got: {line:?}"
                );
                if trimmed.starts_with("printf") {
                    let is_escape_only_printf = trimmed.starts_with("printf '")
                        && trimmed.ends_with('\'')
                        && !trimmed.contains('$');
                    assert!(
                        is_escape_only_printf,
                        ".zshrc top-level `printf` must be a single-quoted escape \
                         sequence (rounds 89/111 OSC 7 + round 118 DEC 2026); \
                         got: {line:?}"
                    );
                }
            }
            brace_depth += opens;
            brace_depth = brace_depth.saturating_sub(closes);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_session_zshrc_does_not_reintroduce_stty_or_cd_builtin() {
        // The hooks are function definitions; we do NOT emit a `cd`
        // (cwd is set on the process via CommandBuilder::cwd()) and
        // we do NOT emit any `stty` (kernel ECHO off is owned by
        // configure_pty_no_echo).
        let _lock = crate::HOME_LOCK.lock();
        let dir = install_session_zshrc("test-tab-id").expect("install_session_zshrc");
        let zshrc = dir.join(".zshrc");
        let content = fs::read_to_string(&zshrc).expect("read .zshrc");
        assert!(
            !content.contains("cd "),
            ".zshrc must not contain `cd` — process cwd is set via \
             CommandBuilder::cwd() before spawn; got: {content:?}"
        );
        assert!(
            !content.contains("stty"),
            ".zshrc must not contain `stty` — kernel ECHO off is \
             owned by configure_pty_no_echo; got: {content:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// End-to-end: spawn zsh with the generated ZDOTDIR and
    /// confirm the hooks are visible to the user-facing shell.
    /// This is the most important test in this module — it
    /// reproduces the user-facing round-82 contract on real
    /// hardware (no mocking).
    /// unix-only(2026-08-25):spawn 真 zsh,Windows 无 zsh;Windows
    /// 等价链路(per-tab init.ps1)由 phase2_init_ps1 测试覆盖。
    #[cfg(unix)]
    #[test]
    fn zsh_interactive_login_with_zdotdir_exposes_preexec() {
        let dir = install_session_zshrc("test-tab-id").expect("install_session_zshrc");
        let (stdout, stderr, code) = run("zsh", &["-i", "-l", "-c", "type preexec"]);
        // We can't easily pass ZDOTDIR into Command without
        // env() — so use a shell wrapper. The simpler check is
        // to just spawn zsh in a way that picks up our dir via
        // ZDOTDIR env. We use the bash `-c` wrapper for the
        // env-var passing.
        let (stdout2, stderr2, code2) = run(
            "bash",
            &[
                "-c",
                &format!("ZDOTDIR={} zsh -i -l -c 'type preexec'", dir.display()),
            ],
        );
        assert_eq!(code2, 0, "zsh failed: stderr={stderr2:?}");
        assert!(
            stdout2.contains("preexec is a shell function"),
            "preexec must be visible to user-facing zsh; got: {stdout2:?}"
        );
        assert!(
            stdout2.contains(dir.to_str().unwrap()),
            "preexec must be loaded from the session ZDOTDIR; got: {stdout2:?}"
        );
        // Suppress unused warnings for the unused vars above —
        // the test only needs the ZDOTDIR-using path, but the
        // first invocation documents the failure mode we'd see
        // without ZDOTDIR.
        let _ = (stdout, stderr, code);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Regression guard for the approach we tried FIRST and
    /// rejected: `zsh -c "<defs>; zsh -l"`. Verified empirically
    /// to NOT propagate the function table (zsh -c is a fresh
    /// shell with no carryover). If a future round-83 author
    /// considers going back to this approach, this test
    /// documents why it doesn't work.
    /// unix-only(2026-08-25):spawn 真 zsh,Windows 无 zsh。
    #[cfg(unix)]
    #[test]
    fn zsh_c_does_not_propagate_function_table_to_child() {
        // Spawn a parent zsh -c that defines a function, then
        // execs a child zsh. The child must NOT see the function.
        // Exit code: child `type f` fails with status 1 (function
        // not found) — that's the GOOD outcome for this test.
        let script = r#"
            f() { echo in-f; }
            zsh -c 'type f' 2>&1
        "#;
        let (stdout, _stderr, code) = run("zsh", &["-c", script]);
        // code == 1 is the expected outcome — the child shell
        // exited with `type: f: not found`. If code were 0, it
        // would mean the function DID propagate, and the round-82
        // approach would be unnecessary.
        assert_eq!(
            code, 1,
            "child zsh must exit non-zero (function not found) — \
             a 0 would mean the function propagated and the ZDOTDIR \
             approach is unnecessary; got code={code} stdout={stdout:?}"
        );
        assert!(
            stdout.contains("not found"),
            "child zsh output must say 'not found'; got: {stdout:?}"
        );
    }
}

// ─── round-89 unit tests ──────────────────────────────────────────────────
//
// Persist terminal scrollback across app restart by appending every
// `shell:output` chunk to a per-tab log file at
// `~/.kaya/terminal/<tabId>.log`. The 3 pure helpers below
// (`scrollback_path_for_tab`, `append_scrollback_impl`,
// `delete_scrollback_impl`) are tested
// directly here; the Tauri command wrappers around them are
// trivial pass-throughs and exercised by the frontend wire-shape
// tests instead.
#[cfg(test)]
mod round_89_tests {
    use std::fs;

    use super::scrollback_path_for_tab;

    /// round-89 test helper: set $HOME to a fresh tempdir for the
    /// duration of the test (returned guard restores HOME on drop).
    /// Avoids touching the real ~/.kaya. Tests that mutate HOME MUST
    /// hold `crate::HOME_LOCK` first — `cargo test` runs tests in
    /// parallel and `core_get_home_dir` reads HOME on each call, so
    /// without serialization a parallel test changing HOME would
    /// corrupt this test's assertion. The lock is shared across the
    /// `src-tauri` crate (round-119 review: per-module locks were
    /// independent, allowing `install_session_zshrc` callers in
    /// `round_82_tests` — which read HOME without any lock — to
    /// observe transient HOME values set by sibling test modules).
    /// See `src-tauri/src/lib.rs::HOME_LOCK` for the shared static.
    use crate::HOME_LOCK;
    struct HomeGuard {
        previous: Option<String>,
        // Windows 上 get_home_dir 是 USERPROFILE 优先,单钉 HOME 在 Windows
        // runner 是 no-op——双钉(2026-08-25)。
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp = std::env::temp_dir().join(format!("kaya-r89-test-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            // SAFETY: we restore HOME on drop; parallel tests use
            // disjoint tmp dirs so concurrent writes don't collide.
            std::env::set_var("HOME", &tmp);
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            std::env::set_var("USERPROFILE", &tmp);
            Self {
                previous,
                previous_userprofile,
                tmp,
            }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
            let _ = fs::remove_dir_all(&self.tmp);
        }
    }

    /// Path-traversal gate: append/delete scrollback both reject a
    /// tab_id outside ^[A-Za-z0-9_-]{1,64}$ BEFORE touching the
    /// filesystem. Same validator as history io + install_session_zshrc.
    /// No HOME guard needed — the rejection happens before any path is
    /// computed.
    #[test]
    fn scrollback_impls_reject_invalid_tab_id() {
        for bad in ["../foo", "/etc/passwd", "", "a/b", "a b", "a$b"] {
            let a = super::append_scrollback_impl(bad, b"x");
            assert!(a.is_err(), "append must reject {bad:?}");
            let d = super::delete_scrollback_impl(bad);
            assert!(d.is_err(), "delete must reject {bad:?}");
        }
    }

    /// Invalid tab_id must not create a file outside ~/.kaya/terminal
    /// (the traversal hole this gate closes: `../../tmp/pwn` used to
    /// interpolate straight into the log path).
    #[test]
    fn append_scrollback_invalid_tab_id_writes_nothing() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let r = super::append_scrollback_impl("../escaped", b"pwned");
        assert!(r.is_err());
        let escaped = scrollback_path_for_tab("../escaped");
        assert!(
            !escaped.exists(),
            "traversal tab_id must not produce a file at {}",
            escaped.display()
        );
    }

    #[test]
    fn append_scrollback_writes_bytes_to_per_tab_log() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let tab_id = "tab-test-001";
        super::append_scrollback_impl(tab_id, b"hello world").unwrap();
        super::append_scrollback_impl(tab_id, b"\nsecond chunk").unwrap();
        let path = scrollback_path_for_tab(tab_id);
        let content = fs::read(&path).unwrap();
        assert_eq!(content, b"hello world\nsecond chunk");
    }

    #[test]
    fn append_scrollback_creates_parent_dir_if_missing() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        // Don't pre-create ~/.kaya/terminal — verify it gets made.
        super::append_scrollback_impl("tab-x", b"x").unwrap();
        assert!(scrollback_path_for_tab("tab-x").exists());
    }

    /// review 修复(privacy)回归锁:scrollback log 创建时必须 0o600 ——
    /// 记录终端全量输出(含回显的命令行密码),不能落 umask 默认 0644。
    /// 同 history/io.rs round-119 CRITICAL #1 的回归测试思路。
    #[cfg(unix)]
    #[test]
    fn append_scrollback_creates_log_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        super::append_scrollback_impl("tab-600", b"echo password").unwrap();
        let mode = fs::metadata(scrollback_path_for_tab("tab-600"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "scrollback log must be 0o600 (was 0o{mode:o}) — it records full \
             terminal output including echoed passwords"
        );
    }

    /// review 修复(privacy)回归锁:旧版本已按 umask 写成 0644 的既有
    /// log,append 时必须被修正为 0o600(OpenOptionsExt::mode 只管新建)。
    #[cfg(unix)]
    #[test]
    fn append_scrollback_tightens_wide_permissions_on_existing_log() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let tab_id = "tab-wide";
        let path = scrollback_path_for_tab(tab_id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"old chunk").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        super::append_scrollback_impl(tab_id, b"+new").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "pre-existing 0644 scrollback log must be tightened to 0o600 (was 0o{mode:o})"
        );
        // 内容不受影响(修正权限不能丢数据)。
        assert_eq!(fs::read(&path).unwrap(), b"old chunk+new");
    }

    #[test]
    fn append_scrollback_rotates_when_over_10mb() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let tab_id = "tab-big";
        // Write 11MB in 1MB chunks.
        let chunk = vec![b'x'; 1024 * 1024];
        for _ in 0..11 {
            super::append_scrollback_impl(tab_id, &chunk).unwrap();
        }
        // Round-91 (PTY H4): rotation 现在在 background thread 跑
        // (避免阻塞 Tauri command thread)。等最多 5 秒直到
        // rotation 完成 — thread spawn 之后 IPC 立即返回,这里
        // poll 文件大小等它收尾。
        let path = scrollback_path_for_tab(tab_id);
        let start = std::time::Instant::now();
        loop {
            let meta = fs::metadata(&path).unwrap();
            if meta.len() <= 10 * 1024 * 1024 {
                break;
            }
            if start.elapsed() > std::time::Duration::from_secs(5) {
                panic!(
                    "rotation didn't complete in 5s; file is still {} bytes",
                    meta.len()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let meta = fs::metadata(&path).unwrap();
        // After rotation, file should be ≤ 10MB (cap is checked post-write).
        assert!(
            meta.len() <= 10 * 1024 * 1024,
            "expected ≤ 10MB after rotation, got {} bytes",
            meta.len()
        );
        // Should still contain SOME 'x' bytes (the recent ones).
        let tail = fs::read(&path).unwrap();
        assert!(!tail.is_empty());
        assert!(tail.iter().all(|&b| b == b'x'));
    }

    /// v2.1.10 review R2(L-1):rotation 截断写回后,缓存的 written 计数
    /// 必须重置为 KEEP 水位(否则后续 append 立刻又超 cap,触发空转
    /// rotation 风暴);且缓存的 O_APPEND 句柄在截断后仍然有效,新 chunk
    /// 精确追加到新 EOF。
    #[test]
    fn append_scrollback_counter_resets_after_rotation() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let tab_id = "tab-rot-counter";
        // Write 11MB in 1MB chunks → 触发一次 rotation。
        let chunk = vec![b'x'; 1024 * 1024];
        for _ in 0..11 {
            super::append_scrollback_impl(tab_id, &chunk).unwrap();
        }
        let path = scrollback_path_for_tab(tab_id);
        // 等 rotation 线程收尾:ROTATING 集合清空 = 截断写回已完成。
        // (不能按文件大小轮询 —— fs::write 的截断写回过程中文件会瞬时
        // 经过 ≤10MB 的中间大小,捕到中间态会让后续精确断言差几个字节。)
        let start = std::time::Instant::now();
        loop {
            let rotating = super::ROTATING
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&path);
            if !rotating {
                break;
            }
            if start.elapsed() > std::time::Duration::from_secs(5) {
                panic!("rotation didn't complete in 5s");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let post_rotation_len = fs::metadata(&path).unwrap().len();
        assert_eq!(
            post_rotation_len,
            super::SCROLLBACK_LOG_KEEP_BYTES,
            "rotation must truncate to exactly KEEP_BYTES"
        );
        // rotation 后缓存句柄继续服务:新 chunk 精确追加(计数与磁盘一致)。
        // ("tail-marker" 是 11 字节。)
        super::append_scrollback_impl(tab_id, b"tail-marker").unwrap();
        let len_after = fs::metadata(&path).unwrap().len();
        assert_eq!(
            len_after,
            post_rotation_len + 11,
            "post-rotation append must land exactly at the truncated EOF \
             (counter reset + cached fd still valid)"
        );
        let content = fs::read(&path).unwrap();
        assert!(
            content.ends_with(b"tail-marker"),
            "appended chunk must be at the tail after rotation"
        );
        // 计数已重置:再写一小段不会误判超 cap 触发 rotation(文件大小
        // 精确增长,无 rotation 参与)。若计数未重置,这次 append 会立刻
        // 又 schedule rotation,1MB 以下的文件会被反复截断重写 —— 用
        // 「文件尾部仍是刚写的内容且大小精确」间接锁定。
        super::append_scrollback_impl(tab_id, b"+more").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            post_rotation_len + 11 + 5
        );
    }

    #[test]
    fn shell_output_payload_preserves_raw_split_utf8_bytes() {
        // tests 子模块不继承外层的 `use base64::Engine as _;`,方法调用需要
        // trait 在作用域内。
        use base64::Engine as _;
        // Round-105 regression: live PTY output must stay byte-faithful.
        // Claude Code draws box borders with 3-byte UTF-8 codepoints such as
        // U+2500 (E2 94 80). PTY reads can split that sequence across chunks.
        // If the shell:output payload lossy-decodes each chunk into a String,
        // the first chunk becomes U+FFFD and xterm can never reconstruct the
        // border character.
        //
        // M-perf-1(v2.1.10):wire 形态从 JSON 数字数组改为 base64 字符串,
        // 字节保真不变量不变 —— 断言序列化结果是 base64 且解码往返无损。
        let split_box_drawing_prefix = vec![0xE2, 0x94];
        let payload = super::ShellOutputPayload {
            session_id: "s".to_string(),
            kind: "stdout".to_string(),
            data: base64::engine::general_purpose::STANDARD.encode(&split_box_drawing_prefix),
            // Task 6: data 帧携带十进制字符串 credit 元数据。
            seq: Some("1".to_string()),
            raw_bytes: Some("2".to_string()),
            agy_query: None,
        };
        let value = serde_json::to_value(&payload).expect("serialize payload");
        assert_eq!(
            value.get("data"),
            Some(&serde_json::json!("4pQ=")),
            "shell:output data must serialize as base64 (v2.1.10), not a JSON number array"
        );
        let decoded = base64::engine::general_purpose::STANDARD
            .decode("4pQ=")
            .expect("base64 decode");
        assert_eq!(
            decoded, split_box_drawing_prefix,
            "base64 round-trip must preserve raw bytes exactly"
        );
    }

    #[test]
    fn delete_scrollback_removes_the_log_file() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        super::append_scrollback_impl("tab-d", b"to-be-deleted").unwrap();
        let path = scrollback_path_for_tab("tab-d");
        assert!(path.exists());
        super::delete_scrollback_impl("tab-d").unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn delete_scrollback_on_missing_file_is_noop() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        // No panic, no error.
        super::delete_scrollback_impl("never-existed").unwrap();
    }

    #[test]
    fn append_after_delete_is_tombstoned_and_does_not_recreate_file() {
        // review round-1:closeTab → deleteScrollback 与 in-flight 迟到
        // append 竞争时,append 不得 recreate 已关闭 tab 的 log 文件
        // (孤儿文件)。delete 立墓碑,后续 append 静默丢弃。
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        super::append_scrollback_impl("tab-tomb", b"before-close").unwrap();
        super::delete_scrollback_impl("tab-tomb").unwrap();
        // 迟到 append:返回 Ok(fire-and-forget 调用方无感),但文件不得
        // 被 recreate。
        super::append_scrollback_impl("tab-tomb", b"late-chunk").unwrap();
        assert!(!scrollback_path_for_tab("tab-tomb").exists());
    }

    #[test]
    fn rotation_does_not_rewrite_tombstoned_tab_file() {
        // review round-3:rotation 线程在锁外跑 read,期间 tab 被
        // close(delete 立碑)后,写回不得 truncate/重建已关闭 tab 的
        // 文件。模拟交错:先立碑(delete),再手动重建文件(假装
        // rotation read 时文件还在),rotation 写回必须被墓碑拦下。
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        super::delete_scrollback_impl("tab-rot-tomb").unwrap();
        let path = scrollback_path_for_tab("tab-rot-tomb");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // 内容必须超过 KEEP_BYTES,否则 rotation 写回的是全文,
        // "未重写"与"重写全文"无法区分(测试 vacuous)。
        let mut content = vec![b'a'; super::SCROLLBACK_LOG_KEEP_BYTES as usize];
        content.extend_from_slice(&vec![b'b'; 128]);
        std::fs::write(&path, &content).unwrap();
        super::rotate_scrollback_log(&path);
        // 墓碑生效:文件保持原样(未被 truncate 到尾部 7.5MB+128 的
        // 后缀)。若无墓碑,rotation 会把它截成 128 个 'b'。
        assert_eq!(
            std::fs::read(&path).unwrap().len(),
            content.len(),
            "tombstoned tab's file must not be rewritten by a late rotation"
        );
    }

    /// 回归锁（#17a）：整段 `rotate_scrollback_log` 与 `append_scrollback_impl` 共享
    /// `SCROLLBACK_APPEND_LOCK` 并用真实文件算术更新偏移；在轮转、记录新实例基线、
    /// 以及基线后持续 append 并发交错时，基线前旧日志绝不越界泄露，基线后新日志完整保留。
    #[test]
    fn atomic_scrollback_rotation_preserves_post_baseline_and_never_leaks_pre_baseline() {
        use std::sync::{Arc, Barrier};

        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let tab_id = "tab-rot-baseline-race";
        let path = scrollback_path_for_tab(tab_id);

        // 先写入超过 SCROLLBACK_LOG_KEEP_BYTES（但不超 MAX_BYTES，避免自动后台轮转干扰）的基线前旧日志。
        let pre_line = b"OLD-SECRET-PRE-BASELINE-0123456789abcdef\n";
        let mut pre_block = Vec::with_capacity(1024 * 1024);
        while pre_block.len() + pre_line.len() <= 1024 * 1024 {
            pre_block.extend_from_slice(pre_line);
        }
        // 写入 ~9 MiB (> 7.5 MiB KEEP, < 10 MiB MAX)
        for _ in 0..9 {
            super::append_scrollback_impl(tab_id, &pre_block).unwrap();
        }
        let disk_before = fs::metadata(&path).unwrap().len();
        assert!(disk_before > super::SCROLLBACK_LOG_KEEP_BYTES);
        assert!(disk_before < super::SCROLLBACK_LOG_MAX_BYTES);

        // 多轮并发交错：线程 A 反复触发 rotate_scrollback_log，线程 B 在同一起跑线上记录新基线
        // 并连续 append 基线后新日志（同时把文件推过 MAX_BYTES 触发真实后台轮转）。
        let barrier = Arc::new(Barrier::new(2));
        let path_rot = path.clone();
        let b_rot = barrier.clone();
        let rot_handle = std::thread::spawn(move || {
            b_rot.wait();
            for _ in 0..4 {
                super::rotate_scrollback_log(&path_rot);
            }
        });

        barrier.wait();
        let baseline = super::scrollback_monotonic_offset(tab_id);
        let mut expected_new = String::new();
        for i in 0..32 {
            let line = format!("NEW-GEN-POST-BASELINE-{i:02}\n");
            super::append_scrollback_impl(tab_id, line.as_bytes()).unwrap();
            expected_new.push_str(&line);
        }
        rot_handle.join().unwrap();

        // 额外再触发一次超过 MAX_BYTES 的写入与显式轮转，覆盖多次轮转后的算术连续性。
        let tail_pad = format!("NEW-GEN-AFTER-FIRST-ROT-{}\n", "z".repeat(4096));
        for _ in 0..4 {
            super::append_scrollback_impl(tab_id, tail_pad.as_bytes()).unwrap();
            expected_new.push_str(&tail_pad);
        }
        // 显式补写超过 KEEP_BYTES 的纯新输出并再做一次轮转（确保基线仍在保留窗口内）
        let extra = b"NEW-GEN-FINAL-MARKER\n";
        super::append_scrollback_impl(tab_id, extra).unwrap();
        expected_new.push_str("NEW-GEN-FINAL-MARKER\n");
        super::rotate_scrollback_log(&path);

        // 等待可能由 append 调度的后台轮转收尾
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while super::ROTATING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&path)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "background rotation timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let (text, truncated) =
            super::read_scrollback_after_baseline(tab_id, Some(baseline), 1024 * 1024).unwrap();
        assert!(
            !truncated,
            "基线后新日志远小于 KEEP_BYTES 与 max_raw_bytes，不应被截断"
        );
        assert!(
            !text.contains("OLD-SECRET-PRE-BASELINE"),
            "基线前旧日志绝不能在轮转交错后越界泄露到新基线之后"
        );
        assert_eq!(
            text, expected_new,
            "基线后追加的全部新日志必须在并发轮转后完整无损保留"
        );

        super::delete_scrollback_impl(tab_id).unwrap();
    }

    /// 回归锁（#10 P2）：前端关闭 tab 走 `delete_scrollback_impl` 与 `close_shell_session` 时，
    /// 必须立即无条件清理该 tab 的 `GENERATION_SCROLLBACK_BASELINES`，同时不误删其它活 tab 基线。
    #[test]
    fn tab_close_delete_scrollback_and_close_shell_session_clear_generation_baseline() {
        use parking_lot::Mutex;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use tauri::Manager;

        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let tab_del = "tab-close-del";
        let tab_session = "tab-close-sess";
        let tab_other = "tab-still-alive";
        crate::interaction_watch_tauri::record_generation_scrollback_baseline(tab_del, "1:1");
        crate::interaction_watch_tauri::record_generation_scrollback_baseline(tab_session, "2:1");
        crate::interaction_watch_tauri::record_generation_scrollback_baseline(tab_other, "3:1");

        assert!(
            crate::interaction_watch_tauri::generation_scrollback_baseline(tab_del, "1:1")
                .is_some()
        );
        assert!(
            crate::interaction_watch_tauri::generation_scrollback_baseline(tab_session, "2:1")
                .is_some()
        );
        assert!(
            crate::interaction_watch_tauri::generation_scrollback_baseline(tab_other, "3:1")
                .is_some()
        );

        // 1. delete_scrollback_impl 清理被关闭 tab 的基线，保留其余 tab。
        super::delete_scrollback_impl(tab_del).unwrap();
        assert!(
            crate::interaction_watch_tauri::generation_scrollback_baseline(tab_del, "1:1")
                .is_none(),
            "delete_scrollback_impl 必须清理该 tab 的滚动基线"
        );
        assert!(
            crate::interaction_watch_tauri::generation_scrollback_baseline(tab_session, "2:1")
                .is_some()
        );
        assert!(
            crate::interaction_watch_tauri::generation_scrollback_baseline(tab_other, "3:1")
                .is_some()
        );

        // 2. close_shell_session 同样清理被关闭会话对应 tab 的基线，保留其余 tab。
        let state = super::PtyState::default();
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let writer = pair.master.take_writer().unwrap();
        state.sessions.lock().push(super::PtyEntry {
            launch: None,
            agy_display: Default::default(),
            session: super::PtySession {
                id: "sess-close-1".into(),
                master: pair.master,
                writer: Arc::new(Mutex::new(writer)),
                alive: Arc::new(AtomicBool::new(true)),
            },
            tab_id: Some(tab_session.into()),
            scrollback_enabled: Arc::new(AtomicBool::new(false)),
            child: Mutex::new(None),
            zdotdir: Mutex::new(None),
            domain: kaya_core::pty::PaneWriteDomain::new(),
            hosted_shell_pid: None,
            hosted_pane_id: None,
            #[cfg(unix)]
            hosted_fg_fd: None,
        });
        let app = tauri::test::mock_app();
        app.manage(state);
        tauri::async_runtime::block_on(super::close_shell_session(
            app.state::<super::PtyState>(),
            "sess-close-1".into(),
        ))
        .unwrap();

        assert!(
            crate::interaction_watch_tauri::generation_scrollback_baseline(tab_session, "2:1")
                .is_none(),
            "close_shell_session 必须清理所关闭 tab 的滚动基线"
        );
        assert!(
            crate::interaction_watch_tauri::generation_scrollback_baseline(tab_other, "3:1")
                .is_some(),
            "未关闭的 tab 基线不得被误删"
        );
        crate::interaction_watch_tauri::clear_generation_scrollback_baseline(tab_other);
    }

    fn idle_pty_for_scrollback_test() -> Option<(portable_pty::PtyPair, kaya_core::pty::FgDetectFd)>
    {
        #[cfg(unix)]
        {
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let fd = kaya_core::pty::dup_master_fd(pair.master.as_ref()).unwrap();
            Some((pair, fd))
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// 回归锁（C1-a）：真实 `ParserCreditLedger` (32B / 1 frame) + `run_dispatcher_gated` +
    /// `ScrollbackSessionPipe`。信用耗尽导致 chunk 2 卡在 `ledger.reserve()`、chunk 3 滞留
    /// `chunks_rx` 时记录 `gen-2` 基线：必须进入 `PendingFence` 返回 `NoBaseline`（零旧字节泄露）；
    /// 归还信用冲刷完 chunks 2 & 3 后自动原子提升到精确分界线，report 为空；随后写入
    /// `GEN2_NEW_OUTPUT\n` 仅返回该行。
    #[cfg(unix)]
    #[test]
    fn c1_pending_fence_blocks_old_bytes_stalled_in_parser_credit_and_chunks_rx() {
        use kaya_core::pty::dispatcher::CreditGate;
        use kaya_core::pty::parser_credit::{AckRange, CreditBudgets, ParserCreditLedger};
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;
        use std::sync::Arc;
        use std::time::Duration;

        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let tab_id = "tab-c1-credit-stall";
        let owner_id = "owner-c1-1";
        let sid = "sess-c1-1";
        let gen_2 = "200:2";

        let pipe = Arc::new(super::ScrollbackSessionPipe::new(
            tab_id.to_owned(),
            owner_id.to_owned(),
        ));
        super::register_active_scrollback_pipe(pipe.clone());

        let ledger = Arc::new(ParserCreditLedger::new(CreditBudgets {
            per_session_bytes: 32,
            per_session_frames: 1,
            global_bytes: 64,
            global_frames: 2,
        }));
        ledger.register_session(sid);
        ledger.reset(sid, "consumer-1");

        let (chunks_tx, chunks_rx) = mpsc::sync_channel::<Vec<u8>>(8);
        let (flushed_tx, flushed_rx) = mpsc::channel::<(u64, u64)>();
        let alive = Arc::new(AtomicBool::new(true));
        let pipe_d = pipe.clone();
        let ledger_d = ledger.clone();
        let alive_d = alive.clone();

        let dispatcher = std::thread::spawn(move || {
            super::run_dispatcher_gated(
                chunks_rx,
                alive_d,
                CreditGate::Ledger(ledger_d, sid.to_owned()),
                |chunk, kind, credit| {
                    if kind == "stdout" {
                        super::append_scrollback_for_session(&pipe_d, chunk, true).unwrap();
                        let c = credit.expect("stdout 必须携带 FrameCredit");
                        flushed_tx.send((c.seq, c.raw_bytes)).unwrap();
                    }
                    Ok(())
                },
            )
        });

        // 1. 发送 chunk 1 (16B) 占满 1-frame 预算并确认落盘。
        let chunk1 = b"GEN1_FIRST_LINE\n";
        pipe.begin_reader_busy();
        assert!(super::send_chunk_after_reader_busy(
            &pipe,
            &chunks_tx,
            chunk1.to_vec()
        ));
        let (seq1, bytes1) = flushed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("chunk 1 必须落盘");
        assert_eq!((seq1, bytes1), (1, chunk1.len() as u64));

        // 2. 发送 chunk 2，等待确定性地卡在 ledger.reserve() 上。
        let waits_before = ledger.reserve_wait_count();
        let chunk2 = b"GEN1_SECRET_2\n";
        pipe.begin_reader_busy();
        assert!(super::send_chunk_after_reader_busy(
            &pipe,
            &chunks_tx,
            chunk2.to_vec()
        ));
        assert!(
            ledger.wait_for_reserve_waits(waits_before + 1, Duration::from_secs(5)),
            "chunk 2 必须确定性阻塞在 ledger.reserve()"
        );

        // 3. 发送 chunk 3 滞留在 chunks_rx 中。
        let chunk3 = b"GEN1_SECRET_3\n";
        pipe.begin_reader_busy();
        assert!(super::send_chunk_after_reader_busy(
            &pipe,
            &chunks_tx,
            chunk3.to_vec()
        ));

        // 4. 内核读缓冲已排空，chunks 2 & 3 仍在用户态队列中，进入 PendingFence。
        let (_idle_pty_pair, idle_fg_fd) = idle_pty_for_scrollback_test().unwrap();

        super::record_generation_scrollback_baseline_for_session(
            tab_id,
            Some(owner_id),
            gen_2,
            Some(&idle_fg_fd),
        );
        assert!(
            super::generation_scrollback_baseline(tab_id, gen_2).is_none(),
            "PendingFence/AwaitingDrain 期间不得对外暴露基线偏移"
        );
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), gen_2, 4096).unwrap(),
            super::GenerationScrollbackRead::NoBaseline,
            "PendingFence/AwaitingDrain 期间读取必须返回 NoBaseline（零旧字节泄露）"
        );

        // 5. 归还 seq 1 信用并逐帧 ACK，使 chunks 2 & 3 全部落盘并触发原子提升。
        ledger
            .ack(
                sid,
                "consumer-1",
                &[AckRange {
                    start_seq: seq1,
                    end_seq: seq1,
                    raw_bytes: bytes1,
                }],
            )
            .unwrap();
        let expected_old_total = (chunk1.len() + chunk2.len() + chunk3.len()) as u64;
        while pipe.flushed_bytes() < expected_old_total {
            let (seq, raw_bytes) = flushed_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("等待 chunks 2 & 3 落盘");
            ledger
                .ack(
                    sid,
                    "consumer-1",
                    &[AckRange {
                        start_seq: seq,
                        end_seq: seq,
                        raw_bytes,
                    }],
                )
                .unwrap();
        }
        // 6. 提升完成后基线恰好越过 chunks 2 & 3，此时 report 为空、零旧 secret。
        assert_eq!(
            super::generation_scrollback_baseline(tab_id, gen_2),
            Some(expected_old_total)
        );
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), gen_2, 4096).unwrap(),
            super::GenerationScrollbackRead::Content {
                raw: String::new(),
                truncated: false,
            }
        );

        // 7. 写入 gen-2 新输出：必须精确只返回 GEN2_NEW_OUTPUT\n。
        let chunk4 = b"GEN2_NEW_OUTPUT\n";
        pipe.begin_reader_busy();
        assert!(super::send_chunk_after_reader_busy(
            &pipe,
            &chunks_tx,
            chunk4.to_vec()
        ));
        let (seq4, bytes4) = flushed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("chunk 4 必须落盘");
        ledger
            .ack(
                sid,
                "consumer-1",
                &[AckRange {
                    start_seq: seq4,
                    end_seq: seq4,
                    raw_bytes: bytes4,
                }],
            )
            .unwrap();
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), gen_2, 4096).unwrap(),
            super::GenerationScrollbackRead::Content {
                raw: "GEN2_NEW_OUTPUT\n".to_owned(),
                truncated: false,
            }
        );

        drop(chunks_tx);
        dispatcher.join().unwrap();
        super::delete_scrollback_impl(tab_id).unwrap();
    }

    /// 回归锁（C1-b）：dispatcher 合帧跨越 `PendingFence` 边界（`GEN1_OLD` + `GEN2_EARLY`
    /// 合并为同一帧写入）时，基线必须落在精确的 `fence_bytes` 字节边界，仅返回 `GEN2_EARLY`；
    /// 同时验证 `PendingFence` 不被后续 watcher tick 推进，且 `scrollback_enabled=false` 时也能正常提升。
    #[cfg(unix)]
    #[test]
    fn c1_coalesced_frame_straddling_fence_returns_only_gen2_early_bytes() {
        use std::sync::Arc;

        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let _idle_pty_pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let idle_fg_fd = kaya_core::pty::dup_master_fd(_idle_pty_pair.master.as_ref()).unwrap();

        // 1) 正常落盘路径：合帧跨越 fence_bytes。
        let tab_id = "tab-c1-coalesce";
        let owner_id = "owner-c1-coalesce";
        let gen_2 = "210:2";
        let pipe = Arc::new(super::ScrollbackSessionPipe::new(
            tab_id.to_owned(),
            owner_id.to_owned(),
        ));
        super::register_active_scrollback_pipe(pipe.clone());

        let pre = b"PRE_LOG\n";
        pipe.record_enqueued(pre.len() as u64);
        super::append_scrollback_for_session(&pipe, pre, true).unwrap();

        let gen1_old = b"GEN1_OLD";
        let gen2_early = b"GEN2_EARLY";
        // gen-1 旧字节已入队未冲刷，记录 gen-2 基线 -> PendingFence { fence_bytes = pre + gen1_old }。
        pipe.record_enqueued(gen1_old.len() as u64);
        super::record_generation_scrollback_baseline_for_session(
            tab_id,
            Some(owner_id),
            gen_2,
            Some(&idle_fg_fd),
        );
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), gen_2, 4096).unwrap(),
            super::GenerationScrollbackRead::NoBaseline
        );

        // gen-2 早期字节随后入队，再次触发 watcher tick 绝不得推进已有 fence_bytes！
        pipe.record_enqueued(gen2_early.len() as u64);
        super::record_generation_scrollback_baseline_for_session(
            tab_id,
            Some(owner_id),
            gen_2,
            Some(&idle_fg_fd),
        );

        // dispatcher 把 GEN1_OLD + GEN2_EARLY 合为一帧落盘。
        let mut coalesced = Vec::new();
        coalesced.extend_from_slice(gen1_old);
        coalesced.extend_from_slice(gen2_early);
        super::append_scrollback_for_session(&pipe, &coalesced, true).unwrap();

        assert_eq!(
            super::generation_scrollback_baseline(tab_id, gen_2),
            Some((pre.len() + gen1_old.len()) as u64)
        );
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), gen_2, 4096).unwrap(),
            super::GenerationScrollbackRead::Content {
                raw: "GEN2_EARLY".to_owned(),
                truncated: false,
            }
        );
        super::delete_scrollback_impl(tab_id).unwrap();

        // 2) scrollback_enabled=false 路径：flushed_bytes 仍推进并提升 PendingFence，
        //    后续重新开启持久化时可立即记录新输出。
        let tab_disabled = "tab-c1-disabled";
        let owner_disabled = "owner-c1-disabled";
        let pipe2 = Arc::new(super::ScrollbackSessionPipe::new(
            tab_disabled.to_owned(),
            owner_disabled.to_owned(),
        ));
        super::register_active_scrollback_pipe(pipe2.clone());
        pipe2.record_enqueued(8);
        super::record_generation_scrollback_baseline_for_session(
            tab_disabled,
            Some(owner_disabled),
            gen_2,
            Some(&idle_fg_fd),
        );
        assert!(super::generation_scrollback_baseline(tab_disabled, gen_2).is_none());
        super::append_scrollback_for_session(&pipe2, b"OLD_SKIP", false).unwrap();
        assert_eq!(
            super::generation_scrollback_baseline(tab_disabled, gen_2),
            Some(0)
        );
        pipe2.record_enqueued(9);
        super::append_scrollback_for_session(&pipe2, b"RE_ENABLE", true).unwrap();
        assert_eq!(
            super::read_scrollback_for_generation(tab_disabled, Some(owner_disabled), gen_2, 4096)
                .unwrap(),
            super::GenerationScrollbackRead::Content {
                raw: "RE_ENABLE".to_owned(),
                truncated: false,
            }
        );
        super::delete_scrollback_impl(tab_disabled).unwrap();
    }

    /// 回归锁（C1-c）：reader 阻塞在满 `sync_channel(1)` 上触发 `AwaitingDrain`，
    /// 阻塞期间与排空确认前均零泄露；排空确认后才确立基线且只暴露新输出。
    /// Unix 下额外覆盖真实 PTY master fd 的 ioctl 排空核验。
    #[test]
    fn c1_reader_stall_on_full_channel_enters_awaiting_drain_with_zero_leak() {
        use std::sync::mpsc;
        use std::sync::Arc;
        use std::time::Duration;

        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let tab_id = "tab-c1-reader-stall";
        let owner_id = "owner-c1-stall";
        let gen_2 = "220:2";
        let pipe = Arc::new(super::ScrollbackSessionPipe::new(
            tab_id.to_owned(),
            owner_id.to_owned(),
        ));
        super::register_active_scrollback_pipe(pipe.clone());

        let (chunks_tx, chunks_rx) = mpsc::sync_channel::<Vec<u8>>(1);
        // 先占满容量为 1 的 channel。
        pipe.begin_reader_busy();
        assert!(super::send_chunk_after_reader_busy(
            &pipe,
            &chunks_tx,
            b"GEN1_FILL_SLOT\n".to_vec()
        ));

        // 启动模拟 reader 线程发送第二块，必然命中 Full -> stall_epoch=1 并阻塞在 send()。
        let pipe_r = pipe.clone();
        let tx_r = chunks_tx.clone();
        let reader_thread = std::thread::spawn(move || {
            pipe_r.begin_reader_busy();
            assert!(super::send_chunk_after_reader_busy(
                &pipe_r,
                &tx_r,
                b"GEN1_STALLED_SECRET\n".to_vec()
            ));
        });
        assert!(
            pipe.wait_for_stall_epoch(1, Duration::from_secs(5)),
            "reader 必须确定性命中 Full 并推进 stall_epoch"
        );

        // 1. 阻塞期间进入 AwaitingDrain，即使内核读缓冲已排空。
        let idle_pty = idle_pty_for_scrollback_test();
        let fg_fd = idle_pty.as_ref().map(|(_, fd)| fd);
        super::record_generation_scrollback_baseline_for_session(
            tab_id,
            Some(owner_id),
            gen_2,
            fg_fd,
        );
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), gen_2, 4096).unwrap(),
            super::GenerationScrollbackRead::NoBaseline
        );

        // 2. 消费并落盘两块旧数据，等待 reader 解除阻塞退出。
        let first = chunks_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        super::append_scrollback_for_session(&pipe, &first, true).unwrap();
        let second = chunks_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        super::append_scrollback_for_session(&pipe, &second, true).unwrap();
        reader_thread.join().unwrap();

        // 3. 确认内核读缓冲排空后建立基线。缺少证明的平台继续返回 NoBaseline。
        super::record_generation_scrollback_baseline_for_session(
            tab_id,
            Some(owner_id),
            gen_2,
            fg_fd,
        );
        let report = |raw: &str| match fg_fd {
            Some(_) => super::GenerationScrollbackRead::Content {
                raw: raw.to_owned(),
                truncated: false,
            },
            None => super::GenerationScrollbackRead::NoBaseline,
        };
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), gen_2, 4096).unwrap(),
            report("")
        );

        // 4. 写入新代输出，已建立的基线只开放新输出。
        pipe.begin_reader_busy();
        assert!(super::send_chunk_after_reader_busy(
            &pipe,
            &chunks_tx,
            b"GEN2_POST_DRAIN\n".to_vec()
        ));
        let third = chunks_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        super::append_scrollback_for_session(&pipe, &third, true).unwrap();
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), gen_2, 4096).unwrap(),
            report("GEN2_POST_DRAIN\n")
        );
        super::delete_scrollback_impl(tab_id).unwrap();

        // 6. Unix 真实 PTY fd 的内核未读缓冲校验（macOS 用 TIOCOUTQ + poll，Linux 用 FIONREAD + poll）：
        //    内核缓冲非空时 fail-closed，读空后单 tick 放行，且未消费的 master->slave 输入不得误堵。
        #[cfg(unix)]
        {
            use std::io::{Read, Write};
            use std::os::fd::AsRawFd;

            let tab_pty = "tab-c1-fionread";
            let owner_pty = "owner-c1-fionread";
            let gen_pty = "221:2";
            let pipe_pty = Arc::new(super::ScrollbackSessionPipe::new(
                tab_pty.to_owned(),
                owner_pty.to_owned(),
            ));
            super::register_active_scrollback_pipe(pipe_pty.clone());

            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let fg_fd = kaya_core::pty::dup_master_fd(pair.master.as_ref()).unwrap();
            assert!(fg_fd.is_real_pty_fd());
            let mut master_reader = pair.master.try_clone_reader().unwrap();
            let mut master_writer = pair.master.take_writer().unwrap();
            // 内核 PTY 默认开启 ECHO：向 master 写入后内核立即回显到 master 读缓冲，
            // 同时在 slave 输入队列留下未消费输入（顺带验证 macOS 不会因未消费 stdin 假阻塞）。
            master_writer.write_all(b"UNREAD_KERNEL_SECRET\n").unwrap();
            master_writer.flush().unwrap();

            #[cfg(target_os = "macos")]
            let unread_ioctl = libc::TIOCOUTQ;
            #[cfg(not(target_os = "macos"))]
            let unread_ioctl = libc::FIONREAD;

            let mut unread_before: libc::c_int = 0;
            let rc_before =
                unsafe { libc::ioctl(fg_fd.as_fd().as_raw_fd(), unread_ioctl, &mut unread_before) };
            assert_eq!(rc_before, 0);
            assert!(
                unread_before > 0,
                "内核 PTY 主端读缓冲应有未读字节，实得 {unread_before}"
            );

            // 内核 PTY master 缓冲尚有未读字节 -> 必须停留在 AwaitingDrain。
            super::record_generation_scrollback_baseline_for_session(
                tab_pty,
                Some(owner_pty),
                gen_pty,
                Some(&fg_fd),
            );
            assert_eq!(
                super::read_scrollback_for_generation(tab_pty, Some(owner_pty), gen_pty, 4096)
                    .unwrap(),
                super::GenerationScrollbackRead::NoBaseline,
                "内核 PTY 仍有未读字节时必须拦住基线建立"
            );

            // 仅读取内核主端读缓冲报告的精确未读字节并冲刷进 pipe，绝不阻塞等 EOF。
            let mut drained = Vec::new();
            loop {
                let mut unread: libc::c_int = 0;
                let rc =
                    unsafe { libc::ioctl(fg_fd.as_fd().as_raw_fd(), unread_ioctl, &mut unread) };
                assert_eq!(rc, 0);
                if unread <= 0 {
                    break;
                }
                let mut buf = vec![0u8; unread as usize];
                let n = master_reader.read(&mut buf).unwrap();
                assert!(n > 0);
                drained.extend_from_slice(&buf[..n]);
            }
            assert!(!drained.is_empty());
            pipe_pty.record_enqueued(drained.len() as u64);
            super::append_scrollback_for_session(&pipe_pty, &drained, true).unwrap();

            // 此时主端读缓冲为空（即使 slave 输入队列仍有未消费 stdin）-> 单 tick 即确认排空并建立基线。
            super::record_generation_scrollback_baseline_for_session(
                tab_pty,
                Some(owner_pty),
                gen_pty,
                Some(&fg_fd),
            );
            assert_eq!(
                super::read_scrollback_for_generation(tab_pty, Some(owner_pty), gen_pty, 4096)
                    .unwrap(),
                super::GenerationScrollbackRead::Content {
                    raw: String::new(),
                    truncated: false,
                }
            );
            super::delete_scrollback_impl(tab_pty).unwrap();
        }
    }

    /// 回归锁（C1-d）：同 tab 重连为新会话 `S2` 后，旧会话 `S1` 的迟到 dispatcher flush
    /// 必须被直接丢弃（零字节写入 `<tab_id>.log`），绝不污染磁盘日志或 `S2` 远程报告。
    #[test]
    fn c1_superseded_session_late_flush_drops_with_zero_disk_write() {
        use std::sync::Arc;

        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let tab_id = "tab-c1-superseded";
        let owner_s1 = "owner-s1";
        let owner_s2 = "owner-s2";
        let gen_s1 = "301:1";
        let gen_s2 = "302:2";
        let idle_pty = idle_pty_for_scrollback_test();
        let fg_fd = idle_pty.as_ref().map(|(_, fd)| fd);
        let report = |raw: &str| match fg_fd {
            Some(_) => super::GenerationScrollbackRead::Content {
                raw: raw.to_owned(),
                truncated: false,
            },
            None => super::GenerationScrollbackRead::NoBaseline,
        };

        let pipe_s1 = Arc::new(super::ScrollbackSessionPipe::new(
            tab_id.to_owned(),
            owner_s1.to_owned(),
        ));
        super::register_active_scrollback_pipe(pipe_s1.clone());
        pipe_s1.record_enqueued(10);
        super::append_scrollback_for_session(&pipe_s1, b"S1_BEFORE\n", true).unwrap();
        super::record_generation_scrollback_baseline_for_session(
            tab_id,
            Some(owner_s1),
            gen_s1,
            fg_fd,
        );
        assert_eq!(
            super::generation_scrollback_baseline(tab_id, gen_s1),
            fg_fd.map(|_| 10)
        );

        // 重连注册新会话 S2：S1 pipe 立即置 closed，S1 基线清除。
        let pipe_s2 = Arc::new(super::ScrollbackSessionPipe::new(
            tab_id.to_owned(),
            owner_s2.to_owned(),
        ));
        super::register_active_scrollback_pipe(pipe_s2.clone());
        assert!(pipe_s1.is_closed());
        assert!(super::generation_scrollback_baseline(tab_id, gen_s1).is_none());

        super::record_generation_scrollback_baseline_for_session(
            tab_id,
            Some(owner_s2),
            gen_s2,
            fg_fd,
        );
        let log_path = super::scrollback_path_for_tab(tab_id);
        let len_before = fs::metadata(&log_path).unwrap().len();

        // S1 迟到 flush 必须静默丢弃且零落盘。
        super::append_scrollback_for_session(&pipe_s1, b"S1_LATE_SECRET_LEAK\n", true).unwrap();
        let raw_on_disk = fs::read_to_string(&log_path).unwrap();
        assert_eq!(raw_on_disk.len() as u64, len_before);
        assert!(!raw_on_disk.contains("S1_LATE_SECRET_LEAK"));
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_s2), gen_s2, 4096).unwrap(),
            report("")
        );

        // S2 自身新输出正常落盘。
        pipe_s2.record_enqueued(9);
        super::append_scrollback_for_session(&pipe_s2, b"S2_FRESH\n", true).unwrap();
        assert!(fs::read_to_string(&log_path)
            .unwrap()
            .ends_with("S2_FRESH\n"));
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_s2), gen_s2, 4096).unwrap(),
            report("S2_FRESH\n")
        );
        super::delete_scrollback_impl(tab_id).unwrap();
    }

    /// 回归锁（#13）：同 tab 交错 `S1` -> 重连 `S2` -> 延迟 `close_shell_session(S1)`
    /// 必须完整保留 `S2` 的基线、`terminal_history`、`terminal_writers`、`control_grants`
    /// 与活跃 scrollback pipe；随后 `close_shell_session(S2)` 才将它们全部清理。
    /// 同时验证仅靠 `owner_id` 失配也能独立保护 `S2` 基线。
    #[test]
    fn issue_13_delayed_close_of_old_session_preserves_replacement_session_resources() {
        use parking_lot::Mutex;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use tauri::Manager;

        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let tab_id = "tab-reconnect-race-13";
        let state = super::PtyState::default();

        let spawn_stub_session = |state: &super::PtyState,
                                  sid: &str|
         -> (
            Arc<kaya_core::pty::PaneWriteDomain>,
            kaya_core::pty::session::SharedWriter,
            Arc<std::sync::Mutex<super::TerminalHistoryEntry>>,
            Arc<super::ScrollbackSessionPipe>,
        ) {
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let writer_raw = pair.master.take_writer().unwrap();
            let writer: kaya_core::pty::session::SharedWriter = Arc::new(Mutex::new(writer_raw));
            let alive = Arc::new(AtomicBool::new(true));
            let domain = kaya_core::pty::PaneWriteDomain::new();
            let pipe = Arc::new(super::ScrollbackSessionPipe::new(
                tab_id.to_owned(),
                domain.registration_id().to_owned(),
            ));
            super::register_active_scrollback_pipe(pipe.clone());
            let hist_out = super::SessionHistoryOutput::register(
                &state.terminal_history,
                tab_id,
                alive.clone(),
                24,
                80,
            )
            .unwrap();
            let hist_arc = hist_out.entry.clone();
            state
                .session_histories
                .lock()
                .insert(sid.to_owned(), hist_arc.clone());
            state.terminal_writers.insert(
                tab_id.to_owned(),
                kaya_core::pty::WriterEntry {
                    writer: writer.clone(),
                    alive: alive.clone(),
                    fg_fd: kaya_core::pty::FgDetectFd::for_test(),
                    domain: domain.clone(),
                },
            );
            state.sessions.lock().push(super::PtyEntry {
                launch: None,
                agy_display: Default::default(),
                session: super::PtySession {
                    id: sid.to_owned(),
                    master: pair.master,
                    writer: writer.clone(),
                    alive,
                },
                tab_id: Some(tab_id.to_owned()),
                scrollback_enabled: Arc::new(AtomicBool::new(true)),
                child: Mutex::new(None),
                zdotdir: Mutex::new(None),
                domain: domain.clone(),
                hosted_shell_pid: None,
                hosted_pane_id: None,
                #[cfg(unix)]
                hosted_fg_fd: None,
            });
            (domain, writer, hist_arc, pipe)
        };

        // 1. 建立 S1，再重连建立 S2 覆盖同 tab。
        let (domain_1, _writer_1, _hist_1, pipe_1) = spawn_stub_session(&state, "sess-old-1");
        let (domain_2, writer_2, hist_2, pipe_2) = spawn_stub_session(&state, "sess-new-2");
        assert!(pipe_1.is_closed());
        assert!(!pipe_2.is_closed());

        let owner_1 = domain_1.registration_id().to_owned();
        let owner_2 = domain_2.registration_id().to_owned();
        let gen_2 = "500:2";
        let idle_pty = idle_pty_for_scrollback_test();
        let fg_fd = idle_pty.as_ref().map(|(_, fd)| fd);
        super::record_generation_scrollback_baseline_for_session(
            tab_id,
            Some(&owner_2),
            gen_2,
            fg_fd,
        );
        let expected_baseline = fg_fd.map(|_| 0);
        kaya_core::llm::control_grants::grant(
            &state.control_grants,
            tab_id,
            "claude-code".to_string(),
            500,
        );

        let app = tauri::test::mock_app();
        app.manage(state);

        // 2. 延迟关闭旧会话 S1：S2 的全部资源必须完好无损。
        tauri::async_runtime::block_on(super::close_shell_session(
            app.state::<super::PtyState>(),
            "sess-old-1".into(),
        ))
        .unwrap();

        let pty = app.state::<super::PtyState>();
        assert_eq!(
            super::generation_scrollback_baseline(tab_id, gen_2),
            expected_baseline,
            "旧会话延迟关闭绝不能清除新会话 S2 的滚动基线"
        );
        let cur_hist = kaya_core::pty::get_history_entry(&pty.terminal_history, tab_id)
            .expect("S2 history 必须保留");
        assert!(Arc::ptr_eq(&cur_hist, &hist_2));
        assert!(
            pty.terminal_writers
                .matches_current_writer(tab_id, &domain_2, &writer_2),
            "S2 writer 必须保留"
        );
        assert!(
            kaya_core::llm::control_grants::is_granted(
                &pty.control_grants,
                tab_id,
                "claude-code",
                500
            ),
            "S2 control grant 必须保留"
        );
        assert!(!pipe_2.is_closed(), "S2 活跃 scrollback pipe 必须保留");
        pipe_2.record_enqueued(11);
        super::append_scrollback_for_session(&pipe_2, b"S2_STILL_OK", true).unwrap();
        let log_path = super::scrollback_path_for_tab(tab_id);
        assert_eq!(fs::read(&log_path).unwrap(), b"S2_STILL_OK");
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(&owner_2), gen_2, 4096).unwrap(),
            match expected_baseline {
                Some(_) => super::GenerationScrollbackRead::Content {
                    raw: "S2_STILL_OK".to_owned(),
                    truncated: false,
                },
                None => super::GenerationScrollbackRead::NoBaseline,
            }
        );

        // 3. 即使 has_replacement_session=false（clear_unowned_baselines=true），
        //    仅凭 owner_id 失配也必须保护 S2 的基线与 pipe。
        super::retire_scrollback_session(tab_id, &owner_1, true);
        super::clear_generation_scrollback_baseline_for_owner(tab_id, Some(&owner_1), gen_2);
        assert_eq!(
            super::generation_scrollback_baseline(tab_id, gen_2),
            expected_baseline,
            "owner_id 失配单独就能保护 S2 基线"
        );
        assert!(!pipe_2.is_closed());

        // 4. 关闭 S2 本身：所有关联资源应被彻底清理。
        tauri::async_runtime::block_on(super::close_shell_session(
            app.state::<super::PtyState>(),
            "sess-new-2".into(),
        ))
        .unwrap();

        assert!(super::generation_scrollback_baseline(tab_id, gen_2).is_none());
        assert!(kaya_core::pty::get_history_entry(&pty.terminal_history, tab_id).is_none());
        assert!(pty.terminal_writers.handles(tab_id).is_none());
        assert!(!kaya_core::llm::control_grants::is_granted(
            &pty.control_grants,
            tab_id,
            "claude-code",
            500
        ));
        assert!(pipe_2.is_closed());

        super::delete_scrollback_impl(tab_id).unwrap();
    }

    /// 回归锁（P1-2）：存在活跃 `ScrollbackSessionPipe` 时，传入 `owner_id = None`
    /// 绝不得通配认领 `pipe.owner_id` 或建立任何基线，必须严格 fail-closed。
    #[test]
    fn p1_2_active_pipe_rejects_none_owner_id_without_adopting_pipe_owner() {
        use std::sync::Arc;

        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let tab_id = "tab-p1-2-none-owner";
        let owner_id = "owner-active-p1-2";
        let gen_id = "610:1";

        let pipe = Arc::new(super::ScrollbackSessionPipe::new(
            tab_id.to_owned(),
            owner_id.to_owned(),
        ));
        super::register_active_scrollback_pipe(pipe.clone());

        pipe.record_enqueued(10);
        super::append_scrollback_for_session(&pipe, b"PRE_OWNER\n", true).unwrap();

        let idle_pty = idle_pty_for_scrollback_test();
        let fg_fd = idle_pty.as_ref().map(|(_, fd)| fd);

        // 无论 fg_fd 是否可用、无论调用多少 tick，owner_id=None 都绝不得记录或认领活跃 pipe。
        for _ in 0..3 {
            super::record_generation_scrollback_baseline_for_session(tab_id, None, gen_id, None);
            super::record_generation_scrollback_baseline_for_session(tab_id, None, gen_id, fg_fd);
        }
        assert!(
            super::generation_scrollback_baseline(tab_id, gen_id).is_none(),
            "活跃 pipe 存在时 owner_id=None 绝不得建立基线"
        );
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), gen_id, 4096).unwrap(),
            super::GenerationScrollbackRead::NoBaseline,
            "活跃 pipe 存在时 owner_id=None 绝不得认领 pipe.owner_id"
        );
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, None, gen_id, 4096).unwrap(),
            super::GenerationScrollbackRead::NoBaseline
        );

        // 匹配 owner 且能证实内核读缓冲为空时，正常建立基线。
        super::record_generation_scrollback_baseline_for_session(
            tab_id,
            Some(owner_id),
            gen_id,
            fg_fd,
        );
        assert_eq!(
            super::generation_scrollback_baseline(tab_id, gen_id),
            fg_fd.map(|_| 10)
        );

        super::delete_scrollback_impl(tab_id).unwrap();
    }

    #[test]
    fn generation_scrollback_requires_kernel_drain_proof() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let tab_id = "tab-generation-drain-proof";
        let owner_id = "owner-generation-drain-proof";
        let generation = "620:2";
        let pipe = std::sync::Arc::new(super::ScrollbackSessionPipe::new(
            tab_id.to_owned(),
            owner_id.to_owned(),
        ));
        super::register_active_scrollback_pipe(pipe.clone());

        // 旧输出尚未进入 reader 的计数。即便连续观测到空闲，也无法证明内核管道已读空。
        for _ in 0..3 {
            super::record_generation_scrollback_baseline_for_session(
                tab_id,
                Some(owner_id),
                generation,
                None,
            );
        }
        let delayed_output = b"PREVIOUS_AGENT_OUTPUT\n";
        pipe.record_enqueued(delayed_output.len() as u64);
        super::append_scrollback_for_session(&pipe, delayed_output, true).unwrap();

        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), generation, 4096)
                .unwrap(),
            super::GenerationScrollbackRead::NoBaseline
        );
        assert_eq!(
            super::generation_scrollback_baseline(tab_id, generation),
            None
        );

        super::delete_scrollback_impl(tab_id).unwrap();
    }

    /// 回归锁（P1-3 Unix reader handoff）：在调用 `reader.read()` 抽空内核 PTY master 缓冲之前
    /// 先 `wait_pty_master_readable` + `ReaderBusyGuard::enter`，保证即使在 `read()` 返回后、
    /// `send_chunk_while_reader_busy` 入队前被抢占（此时内核缓冲已 `ConfirmedZero`），
    /// `reader_busy_seq` 仍为奇数而拦住过早基线建立；同时 `Ok(0)` / `Err` 路径下守卫自动将
    /// `reader_busy_seq` 翻回偶数。
    #[cfg(unix)]
    #[test]
    fn p1_3_unix_reader_poll_marks_busy_before_read_and_guard_restores_on_eof_or_err() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::fd::AsFd;
        use std::sync::{mpsc, Arc};

        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let tab_id = "tab-p1-3-unix-handoff";
        let owner_id = "owner-p1-3-unix-handoff";
        let gen_2 = "630:2";
        let pipe = Arc::new(super::ScrollbackSessionPipe::new(
            tab_id.to_owned(),
            owner_id.to_owned(),
        ));
        super::register_active_scrollback_pipe(pipe.clone());

        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let poll_fd = super::dup_reader_poll_fd(pair.master.as_ref()).unwrap();
        let fg_fd = kaya_core::pty::dup_master_fd(pair.master.as_ref()).unwrap();
        let mut master_reader = BufReader::new(pair.master.try_clone_reader().unwrap());
        let mut master_writer = pair.master.take_writer().unwrap();

        master_writer.write_all(b"GEN1_HANDOFF_SECRET\n").unwrap();
        master_writer.flush().unwrap();

        // 1. poll 确认可读后、read(2) 之前即进入 ReaderBusyGuard（seq 变奇）。
        assert!(super::wait_pty_master_readable(poll_fd.as_fd()));
        let guard = super::ReaderBusyGuard::enter(&pipe);
        assert_eq!(pipe.reader_busy_seq() & 1, 1, "read(2) 前 seq 必须已是奇数");

        // 2. 回显可被 PTY 拆成多次 read(2)。等整行到齐再模拟入队前的抢占窗口。
        let mut echoed_line = Vec::new();
        master_reader.read_until(b'\n', &mut echoed_line).unwrap();
        assert!(echoed_line.starts_with(b"GEN1_HANDOFF_SECRET"));
        assert!(echoed_line.ends_with(b"\n"));
        assert_eq!(
            super::check_kernel_pty_drain(Some(&fg_fd)),
            super::KernelDrainCheck::ConfirmedZero,
            "read(2) 已抽空内核缓冲，模拟抢占窗口"
        );

        // 此时内核已空且 enqueued==flushed==0，但因 seq 为奇数，watcher 必须 fail-closed！
        super::record_generation_scrollback_baseline_for_session(
            tab_id,
            Some(owner_id),
            gen_2,
            Some(&fg_fd),
        );
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), gen_2, 4096).unwrap(),
            super::GenerationScrollbackRead::NoBaseline,
            "read(2) 与入队之间的抢占窗口绝不得提前建立基线导致 gen-1 字节泄露"
        );

        // 3. 入队后释放 guard，seq 恢复偶数，dispatcher 落盘后才确立基线且零泄露。
        let (chunks_tx, chunks_rx) = mpsc::sync_channel::<Vec<u8>>(4);
        assert!(super::send_chunk_while_reader_busy(
            &pipe,
            &chunks_tx,
            echoed_line
        ));
        drop(guard);
        assert_eq!(pipe.reader_busy_seq() & 1, 0, "guard 释放后 seq 必须回偶数");

        let received = chunks_rx.recv().unwrap();
        super::append_scrollback_for_session(&pipe, &received, true).unwrap();
        super::record_generation_scrollback_baseline_for_session(
            tab_id,
            Some(owner_id),
            gen_2,
            Some(&fg_fd),
        );
        assert_eq!(
            super::read_scrollback_for_generation(tab_id, Some(owner_id), gen_2, 4096).unwrap(),
            super::GenerationScrollbackRead::Content {
                raw: String::new(),
                truncated: false,
            }
        );

        // 4. EOF / Err 退出路径：关闭 slave 触发 HUP，进入 guard 后 read 返回 Ok(0)/Err，
        //    守卫析构必须把 reader_busy_seq 精确翻回偶数。
        // 保留 master_writer 至断言结束。它析构时写入的换行和 VEOF 在
        // slave 尚有副本时可能被回显，导致本次 poll 读到数据而非 HUP。
        drop(pair.slave);
        assert!(super::wait_pty_master_readable(poll_fd.as_fd()));
        {
            let _eof_guard = super::ReaderBusyGuard::enter(&pipe);
            assert_eq!(pipe.reader_busy_seq() & 1, 1);
            let mut buf = [0u8; 4096];
            let res = master_reader.read(&mut buf);
            assert!(
                matches!(res, Ok(0) | Err(_)),
                "关闭 slave 后 read 应返回 Ok(0) 或 Err，实得 {res:?}"
            );
        }
        assert_eq!(
            pipe.reader_busy_seq() & 1,
            0,
            "Ok(0)/Err 退出路径下 ReaderBusyGuard 必须恢复偶数 seq"
        );
        drop(master_writer);

        super::delete_scrollback_impl(tab_id).unwrap();
    }

    /// 回归锁（P1-4 / #13 TOCTOU）：`S1` 移出 `sessions` 时 `S2` 尚未存在（旧快照
    /// `has_replacement_session` 曾为 `false`），随后 `S2` 在 `cleanup_removed_session_resources`
    /// 执行前注册了 writer + `control_grants`（或注册进 `sessions`）：`S1` 的清理必须现场复核
    /// `sessions` 与 `terminal_writers`，完整保留 `S2` 的 `control_grants`、writer、history 与无主基线。
    #[test]
    fn p1_4_cleanup_rechecks_live_session_and_writer_preventing_toctou_wipe() {
        use parking_lot::Mutex;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let tab_id = "tab-p1-4-toctou";
        let state = super::PtyState::default();

        let make_writer_pair = || {
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let raw = pair.master.take_writer().unwrap();
            let writer: kaya_core::pty::session::SharedWriter = Arc::new(Mutex::new(raw));
            let alive = Arc::new(AtomicBool::new(true));
            let domain = kaya_core::pty::PaneWriteDomain::new();
            (pair, writer, alive, domain)
        };

        // 1. S1 曾经存在并已被移出 state.sessions（模拟释放 sessions 锁时 S2 尚未出现）。
        let (_pair_1, writer_1, _alive_1, domain_1) = make_writer_pair();
        let owner_1 = domain_1.registration_id().to_owned();

        // 2. 在 S1 的 cleanup_removed_session_resources 跑之前，S2 抢先注册了 writer、
        //    control_grants、terminal_history 与一条合成无主基线（甚至此时 sessions 里还没有 S2）。
        let (pair_2, writer_2, alive_2, domain_2) = make_writer_pair();
        let owner_2 = domain_2.registration_id().to_owned();
        let hist_2 = super::SessionHistoryOutput::register(
            &state.terminal_history,
            tab_id,
            alive_2.clone(),
            24,
            80,
        )
        .unwrap()
        .entry;
        state.terminal_writers.insert(
            tab_id.to_owned(),
            kaya_core::pty::WriterEntry {
                writer: writer_2.clone(),
                alive: alive_2.clone(),
                fg_fd: kaya_core::pty::FgDetectFd::for_test(),
                domain: domain_2.clone(),
            },
        );
        kaya_core::llm::control_grants::grant(
            &state.control_grants,
            tab_id,
            "claude-code".to_string(),
            701,
        );
        super::record_generation_scrollback_baseline_for_session(tab_id, None, "701:1", None);
        assert!(super::generation_scrollback_baseline(tab_id, "701:1").is_some());

        // 3. 运行 S1 的清理（removed_hist=None 同步覆盖无 hist 记录分支）：
        //    S2 的 writer、control_grants、history 与无主基线必须全部幸存。
        super::cleanup_removed_session_resources(
            &state, tab_id, &owner_1, &domain_1, &writer_1, None,
        );
        assert!(
            state
                .terminal_writers
                .matches_current_writer(tab_id, &domain_2, &writer_2),
            "S1 延迟清理绝不得破坏 S2 已注册的 writer"
        );
        assert!(
            kaya_core::llm::control_grants::is_granted(
                &state.control_grants,
                tab_id,
                "claude-code",
                701
            ),
            "S1 延迟清理绝不得在 TOCTOU 窗口内撤销 S2 的 control_grants"
        );
        let cur_hist = kaya_core::pty::get_history_entry(&state.terminal_history, tab_id)
            .expect("S1 延迟清理绝不得在 removed_hist=None 时抹掉 S2 的 history");
        assert!(Arc::ptr_eq(&cur_hist, &hist_2));
        assert!(
            super::generation_scrollback_baseline(tab_id, "701:1").is_some(),
            "存在在位 writer 时 S1 清理不得误清无主基线"
        );

        // 4. 镜像情形：S2 已推入 state.sessions 但尚未注册 writer（如 Windows 身份等待窗口），
        //    S1 清理同样必须保留 S2 的 control_grants、history 与无主基线。
        assert!(state
            .terminal_writers
            .remove_if_matches(tab_id, &domain_2, &writer_2));
        state.sessions.lock().push(super::PtyEntry {
            launch: None,
            agy_display: Default::default(),
            session: super::PtySession {
                id: "sess-s2-toctou".into(),
                master: pair_2.master,
                writer: writer_2.clone(),
                alive: alive_2,
            },
            tab_id: Some(tab_id.to_owned()),
            scrollback_enabled: Arc::new(AtomicBool::new(true)),
            child: Mutex::new(None),
            zdotdir: Mutex::new(None),
            domain: domain_2.clone(),
            hosted_shell_pid: None,
            hosted_pane_id: None,
            #[cfg(unix)]
            hosted_fg_fd: None,
        });
        super::cleanup_removed_session_resources(
            &state, tab_id, &owner_1, &domain_1, &writer_1, None,
        );
        assert!(
            kaya_core::llm::control_grants::is_granted(
                &state.control_grants,
                tab_id,
                "claude-code",
                701
            ),
            "S2 已在 sessions 中时 S1 清理绝不得撤销 S2 的 control_grants"
        );
        assert!(kaya_core::pty::get_history_entry(&state.terminal_history, tab_id).is_some());
        assert!(super::generation_scrollback_baseline(tab_id, "701:1").is_some());

        // 5. 当 S2 也移出 sessions 且无 writer 后，S2 清理才会彻底回收全部资源。
        state.sessions.lock().clear();
        super::cleanup_removed_session_resources(
            &state,
            tab_id,
            &owner_2,
            &domain_2,
            &writer_2,
            Some(&hist_2),
        );
        assert!(!kaya_core::llm::control_grants::is_granted(
            &state.control_grants,
            tab_id,
            "claude-code",
            701
        ));
        assert!(kaya_core::pty::get_history_entry(&state.terminal_history, tab_id).is_none());
        assert!(super::generation_scrollback_baseline(tab_id, "701:1").is_none());

        super::delete_scrollback_impl(tab_id).unwrap();
    }

    // ─── round-89 zsh history persistence ─────────────────────────────
    //
    // Per-session .zshrc must set HISTSIZE/SAVEHIST defaults so
    // command history survives across app restarts even when the
    // user has no ~/.zshrc (zsh's built-in default HISTSIZE=30
    // loses everything beyond the last 30 commands). We also need
    // a history reload command (fc -RI) so the new shell's
    // in-memory ring pulls from ~/.zsh_history on startup.

    #[test]
    fn install_session_zshrc_sets_history_defaults_round_89() {
        let _lock = HOME_LOCK.lock();
        let dir = super::install_session_zshrc("test-tab-id").expect("install_session_zshrc");
        let zshrc = dir.join(".zshrc");
        let content = fs::read_to_string(&zshrc).expect("read .zshrc");
        assert!(
            content.contains("HISTSIZE="),
            ".zshrc must set HISTSIZE for command history persistence; got: {content:?}"
        );
        assert!(
            content.contains("SAVEHIST="),
            ".zshrc must set SAVEHIST; got: {content:?}"
        );
        // The history reload must be present so a fresh shell pulls
        // ~/.zsh_history into its in-memory ring.
        assert!(
            content.contains("fc -RI") || content.contains("history -r"),
            ".zshrc must reload history from disk; got: {content:?}"
        );
        // Round-119: incremental flush after every command so a
        // force-quit / SIGKILL doesn't lose more than the current
        // line. (Round-132 deliberately drops SHARE_HISTORY —
        // kaya is multi-PTY with per-tab HISTFILE so the read-side
        // benefit of SHARE_HISTORY is moot, and on iCloud-sync'd
        // users it triggered per-tab macOS TCC prompts.)
        assert!(
            content.contains("INC_APPEND_HISTORY"),
            ".zshrc must setopt INC_APPEND_HISTORY so a hard quit doesn't lose history; got: {content:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // ─── round-111 per-tab history + cwd OSC 7 ──────────────────────
    //
    // Phase 1 (cwd) + phase 2 (per-tab history) of the round-111
    // feature rely on install_session_zshrc emitting:
    //   1. HISTFILE="$HOME/.kaya/history/<tab_id>.history"
    //      so each tab has its own ↑-recall buffer.
    //   2. chwnd_functions+=(emit_osc7_cwd) + precmd() emits
    //      "\e]7;file://${HOST}${PWD}\a"
    //      so the frontend Osc7Scanner can keep tab.cwd in sync
    //      with the shell's actual $PWD after every cd/pushd.
    //
    // The two tests below lock the string-level invariants so
    // future refactors of the format!() body can't silently drop
    // either feature.

    #[test]
    fn install_session_zshrc_writes_per_tab_histfile_round_111() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let dir = super::install_session_zshrc("tab-xyz-789").expect("install_session_zshrc");
        let zshrc = dir.join(".zshrc");
        let content = fs::read_to_string(&zshrc).expect("read .zshrc");
        assert!(
            content.contains(r#"HISTFILE="$HOME/.kaya/history/tab-xyz-789.history""#),
            ".zshrc must write HISTFILE to per-tab path; got: {content:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_session_zshrc_emits_osc7_in_precmd_round_111() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let dir = super::install_session_zshrc("tab-osc7").expect("install_session_zshrc");
        let zshrc = dir.join(".zshrc");
        let content = fs::read_to_string(&zshrc).expect("read .zshrc");
        assert!(
            content.contains(r#"chpwd_functions+=(emit_osc7_cwd)"#),
            "chwnd_functions must include emit_osc7_cwd; got: {content:?}"
        );
        // OSC 7 escape prefix — the byte sequence the frontend
        // Osc7Scanner looks for in shell:output chunks.
        assert!(
            content.contains(r#"\e]7;file://"#),
            "emit_osc7_cwd must output OSC 7 prefix; got: {content:?}"
        );
        assert!(
            content.contains("emit_osc7_cwd"),
            "precmd must call emit_osc7_cwd; got: {content:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // ─── round-118 DEC 2026 capability declaration ───────────────────
    //
    // Claude Code (built on Ink) probes the terminal for DEC 2026
    // (Synchronized Output) support at startup. xterm.js 6.0.0's
    // requestMode arm responds to the probe (`\e[?2026$ p`) with
    // `\e[?2026;{1|2}$y` based on decPrivateModes.synchronizedOutput
    // (verified at node_modules/@xterm/xterm/lib/xterm.js byte
    // ~183460: `2026===_?u(i.synchronizedOutput)` where u=e?1:2).
    // The flag defaults to false, so out-of-the-box the probe gets
    // RESET (value 2) and Claude Code refuses to use sync output
    // → falls back to `\r + \e[K` per-region redraws which destroy
    // the multi-line "fold" rendering for tool calls and progress
    // spinners. Terminal.app handles the probe natively (CoreTerm
    // is query-aware) so Claude Code uses sync output there.
    //
    // Round-118 fix (round-118 review pass found the original
    // `\e[?2026;1$y` DECRPSS *response* was inert — xterm.js's CSI
    // parser has no `final:"y"` handler so the bytes were silently
    // discarded and never reached the TUI): proactively SET the
    // mode with CSI ? 2026 h so the flag flips to true inside
    // xterm.js. Subsequent TUI probes then truthfully get
    // `\e[?2026;1$y` and adopt sync output. TUIs that don't use
    // sync output are unaffected (the mode is a no-op without
    // explicit BSU/ESU wrapping).
    //
    // This test locks the string-level invariant so a future refactor
    // of the format!() body can't silently drop the declaration.
    // Empirical verification (does Claude Code actually use sync
    // output as a result?) requires running Claude Code in both
    // kaya and Terminal.app and comparing — out of scope for cargo
    // tests; tracked in the round-118 follow-up issues doc.

    #[test]
    fn install_session_zshrc_advertises_dec_2026_via_set_round_118() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let dir = super::install_session_zshrc("tab-dec2026").expect("install_session_zshrc");
        let zshrc = dir.join(".zshrc");
        let content = fs::read_to_string(&zshrc).expect("read .zshrc");
        // CSI ? 2026 h (DEC 2026 SET — flips xterm.js's
        // decPrivateModes.synchronizedOutput to true via the
        // setModePrivate switch case at byte ~181172:
        //   `case 2026: decPrivateModes.synchronizedOutput = !0`)
        // Format string literal:
        //   \e     = ESC
        //   [      = CSI introducer
        //   ?      = DEC private prefix
        //   2026   = mode number
        //   h      = DECSET (final)
        assert!(
            content.contains(r"printf '\e[?2026h'"),
            ".zshrc must proactively DECSET 2026 so xterm.js flips synchronizedOutput; got: {content:?}"
        );
        // Must appear BEFORE the user .zshrc source so a user's own
        // .zshrc that conditionally clears the response can't strip
        // it (none realistically do this, but the ordering matters
        // for any user that inspects the bytes Claude Code receives).
        let printf_pos = content.find(r"printf '\e[?2026h'").unwrap();
        let source_pos = content.find(r#"source "$HOME/.zshrc""#).unwrap();
        assert!(
            printf_pos < source_pos,
            "DEC 2026 declaration must fire before user's .zshrc is sourced; printf at {printf_pos}, source at {source_pos}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // 在用户 rc 请求密码之前不能替 shell 声明 DEC 2004。直接运行生成脚本，
    // 不加载真实用户配置，也不依赖交互行编辑器恰好在命令前复位该模式。
    #[cfg(target_os = "macos")]
    #[test]
    fn session_rc_does_not_force_bracketed_paste() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let home = tempfile::tempdir().unwrap();
        let zdir = super::install_session_zshrc("paste-test").unwrap();
        let bashrc = home.path().join("kaya-rc.bash");
        fs::write(&bashrc, super::render_session_bashrc("paste-test")).unwrap();
        for (shell, flags, rc, profile) in [
            ("/bin/zsh", "-df", zdir.join(".zshrc"), ".zshrc"),
            ("/bin/bash", "--noprofile", bashrc, ".bashrc"),
        ] {
            fs::write(home.path().join(profile), "printf 'prompt-ready'\n").unwrap();
            let output = std::process::Command::new(shell)
                .arg(flags)
                .arg(rc)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", home.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{shell} 启动失败：{}",
                output.status
            );
            // source 返回后还有 PATH 初始化和标题钩子，用户 rc 的标记不一定在末尾。
            let marker = b"prompt-ready";
            let ready = output
                .stdout
                .windows(marker.len())
                .position(|w| w == marker)
                .unwrap_or_else(|| panic!("{shell} 未执行用户启动脚本"));
            let enable = b"\x1b[?2004h";
            assert!(
                !output.stdout[..ready]
                    .windows(enable.len())
                    .any(|w| w == enable),
                "{shell} 在用户启动脚本前强行打开了括号粘贴"
            );
        }
        let _ = fs::remove_dir_all(zdir);
    }
}

// ─── round-115 user report (2026-07-12): ECHO off regression lock ───────
//
// Test user reported "shell only shows cursor, input chars don't display,
// cursor doesn't move, but commands execute; reset fixes it" on macOS 13
// Ventura. Root cause: round-80 (2026-07-07) added `configure_pty_no_echo`
// to suppress new-tab init noise. Round-82 moved init writes to ZDOTDIR
// .zshrc so the noise is no longer emitted, BUT the round-82 author
// removed only the trailing `stty echo\n` re-enable — the kernel-ECHO
// disable stayed in place. Result: every new PTY session had kernel ECHO
// off permanently. zsh's zle does render typed input at the application
// layer, but on macOS 13 + WKWebView Tauri + xterm.js 6.0.0 the rendered
// output is not visible to the user. `reset` (which sends `stty sane`)
// re-enables ECHO and recovers normal display — the canonical TTY-ECHO-off
// signature.
//
// Fix: `create_shell_session` no longer calls `configure_pty_no_echo`.
// The PTY starts with kernel-default ECHO on (cooked mode). Both the
// production spawn path (with ZDOTDIR-installed hooks) and the kernel
// line discipline work correctly.
//
// These tests lock the invariant from two angles:
//   1. After the same PTY setup as `create_shell_session` (but WITHOUT
//      the now-removed `configure_pty_no_echo` call), the kernel c_lflag
//      ECHO bit is still set.
//   2. End-to-end: bytes written to the PTY master are echoed back
//      through master-read (kernel ECHO on), so user-typed chars are
//      visible to xterm without depending on zle's application-layer
//      render path (which the user's macOS 13 + WKWebView + xterm.js
//      environment was swallowing).
//
// If a future change reintroduces `configure_pty_no_echo` in
// `create_shell_session`, the source-code grep test (below) catches it
// at compile time, and the runtime c_lflag test catches it at the
// actual kernel layer.
#[cfg(test)]
mod round_132_tests {
    use std::fs;

    use super::install_session_zshrc;

    /// Round-132 (v1.1.11): closing SHARE_HISTORY eliminates the
    /// per-tab-spawn read of `~/.zsh_history` (in iCloud Documents
    /// users this is 1 macOS TCC check per tab — multiplied across
    /// 5 persisted tabs at boot that's 5 redundant TCC prompts).
    /// This lock test asserts the .zshrc template does not EXECUTE
    /// `setopt ... SHARE_HISTORY` on any non-comment line. (The
    /// `unsetopt SHARE_HISTORY` line is fine and expected — that's
    /// the fix itself; we only forbid re-activating the option.)
    #[test]
    fn install_session_zshrc_does_not_setopt_share_history() {
        let dir = install_session_zshrc("test-tab-r132").expect("install_session_zshrc");
        let content = fs::read_to_string(dir.join(".zshrc")).expect("read .zshrc");
        for (lineno, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            // Skip comment lines and blank lines — the template
            // legitimately references `SHARE_HISTORY` in round-132's
            // explanation comment.
            if trimmed.starts_with('#') || trimmed.is_empty() {
                continue;
            }
            // Tokens split on whitespace — bare `setopt` (without
            // `unset` prefix) is the only "activating" form. Stray
            // `unsetopt SHARE_HISTORY` is the round-132 fix and
            // must remain. (Cargo test runs on macOS / Linux;
            // `setopt` is a stable zsh builtin name across both
            // — no platform split needed.)
            let mut tokens = trimmed.split_whitespace();
            let first = tokens.next().unwrap_or("");
            let has_setopt_share = first == "setopt" && tokens.any(|t| t.contains("SHARE_HISTORY"));
            assert!(
                !has_setopt_share,
                "round-132: non-comment line {} must not `setopt SHARE_HISTORY` \
                 (only `unsetopt SHARE_HISTORY` is allowed).\n  \
                 offending line: {:?}\n\
                 user-reported 2026-07-22: '权限申请太频繁，尤其 claude code 编程时'",
                lineno + 1,
                line
            );
        }
        // INC_APPEND_HISTORY must stay — round-119 atomic-flush contract.
        assert!(
            content.lines().any(|l| !l.trim_start().starts_with('#')
                && l.contains("setopt")
                && l.contains("INC_APPEND_HISTORY")),
            "round-132: INC_APPEND_HISTORY must remain (round-119 contract — \
             atomic per-cmd flush into HISTFILE so force-quit doesn't lose history)"
        );
    }

    /// Round-132 companion lock: per-tab HISTFILE + fc -RI still wired
    /// up. Without these, removing SHARE_HISTORY would leave the tab
    /// with no history at all (SHARE_HISTORY was the only reason
    /// sibling-history reads could populate the ring). The contract
    /// is: each tab reads ITS OWN `.kaya/history/<tab_id>.history`,
    /// never the global one.
    #[test]
    fn install_session_zshrc_keeps_per_tab_histfile_and_fc_ri() {
        let dir = install_session_zshrc("test-tab-r132").expect("install_session_zshrc");
        let content = fs::read_to_string(dir.join(".zshrc")).expect("read .zshrc");
        assert!(
            content.contains("HISTFILE="),
            "HISTFILE assignment required (round-111 contract)"
        );
        assert!(
            content.contains(".kaya/history/test-tab-r132.history"),
            "per-tab HISTFILE path must be expanded from the tab_id arg"
        );
        assert!(
            content.contains("fc -RI") || content.contains("history -r"),
            "round-111: zsh must reload per-tab HISTFILE into the ring so ↑ works \
             across app restarts (INC_APPEND_HISTORY alone doesn't auto-load on start)"
        );
    }
}

#[cfg(test)]
mod round_115_tests {
    use portable_pty::{native_pty_system, PtySize};
    use std::io::{Read, Write};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    /// Source-code tripwire: the production call site in
    /// `create_shell_session` must NOT call `configure_pty_no_echo(`.
    /// We match the function-CALL syntax (with the opening `(`)
    /// rather than just the symbol name — comments that REFERENCE
    /// `configure_pty_no_echo` (like the round-115 fix comment
    /// explaining why we removed the call) are allowed and shouldn't
    /// trip the test.
    ///
    /// Allowlist: `configure_pty_no_echo` IS allowed in this module
    /// (the cargo tests in `configure.rs` still exercise it directly).
    /// We only forbid it inside `create_shell_session`'s body.
    #[test]
    fn create_shell_session_does_not_call_configure_pty_no_echo() {
        let src = include_str!("pty_tauri.rs");

        // Locate the create_shell_session function body. We walk the
        // file line-by-line to find the fn declaration and track
        // brace depth to know where it ends. Crude but reliable — no
        // external parser dependency for a single tripwire test.
        let fn_start = src
            .find("fn create_shell_session<")
            .expect("create_shell_session not found in source — file renamed?");

        // Find the opening `{` of the function body. It may be on the
        // same line as `fn create_shell_session(...) -> ... {` or a
        // later line — search forward for the first `{` that follows
        // the `fn ... -> Result<...>` declaration.
        let body_open = src[fn_start..]
            .find('{')
            .map(|o| fn_start + o)
            .expect("create_shell_session opening brace not found");
        let mut depth = 0;
        let mut body_end = body_open;
        for (i, b) in src[body_open..].bytes().enumerate() {
            if b == b'{' {
                depth += 1;
            } else if b == b'}' {
                depth -= 1;
                if depth == 0 {
                    body_end = body_open + i;
                    break;
                }
            }
        }
        let body = &src[body_open..=body_end];

        // Match function-call syntax `configure_pty_no_echo(` rather
        // than the bare symbol — comments and docstrings that REFERENCE
        // the symbol don't trip the test, only actual call sites do.
        assert!(
            !body.contains("configure_pty_no_echo("),
            "round-115 fix regression: `create_shell_session` must NOT \
             CALL `configure_pty_no_echo(...)` — round-82 made init \
             writes silent via ZDOTDIR, so the round-80 kernel ECHO \
             disable is obsolete. Leaving it in leaves kernel ECHO off \
             permanently, which on macOS 13 + WKWebView Tauri + \
             xterm.js 6.0.0 produces 'shell only shows cursor, typed \
             chars invisible, but commands execute; reset fixes it' — \
             see round-115 report. Function body:\n{body}"
        );
    }

    /// Runtime kernel-layer test: a PTY opened the way
    /// `create_shell_session` opens it (without the now-removed
    /// `configure_pty_no_echo` call) must have kernel ECHO on. This is
    /// the actual user-visible symptom — independent of zle's
    /// application-layer render — and locks the fix's contract at the
    /// termios(3) level.
    ///
    /// `nix` is transitively available through `portable-pty`'s own
    /// dependency tree, so we can read c_lflag via the same accessor
    /// the production `configure_pty_no_echo` uses.
    ///
    /// unix-only(Windows 移植 Phase 0, 2026-08-24):nix termios 是
    /// unix-only dev-dep;Windows ConPTY 无 c_lflag 概念。
    #[cfg(unix)]
    #[test]
    fn pty_opened_for_create_shell_session_has_kernel_echo_on() {
        use nix::sys::termios::LocalFlags;

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        let termios = pair.master.get_termios().expect("get_termios");
        let echo_on = termios.local_flags.contains(LocalFlags::ECHO);
        assert!(
            echo_on,
            "round-115 fix contract: kernel ECHO must be ON after \
             create_shell_session's PTY setup. If a future change \
             re-adds `configure_pty_no_echo`, this test catches it at \
             the kernel layer (the source-code tripwire above catches \
             it at the call site). Got local_flags={:?}",
            termios.local_flags
        );
    }

    /// End-to-end regression: bytes written to the PTY master MUST be
    /// echoed back through master-read (kernel ECHO on). This is the
    /// exact user-visible symptom — without this, the typed chars
    /// would not appear in xterm regardless of zle's behavior.
    ///
    /// Mechanism: spawn `/bin/cat` in the slave (`cat` reads stdin,
    /// writes stdout, so master-read sees ECHO'd input + cat's stdin→
    /// stdout copy). With ECHO ON, master-read sees the marker TWICE
    /// (kernel echo + cat copy); with ECHO OFF, only ONCE.
    ///
    /// We assert count >= 2 here because that proves kernel ECHO is
    /// active — the round-80 bug had count == 1 (ECHO off suppressed
    /// the second copy). If a future change reintroduces
    /// `configure_pty_no_echo`, this test fails.
    ///
    /// unix-only(Windows 移植 Phase 0, 2026-08-24):同上,nix termios
    /// 与 `/bin/cat` 都是 unix 前提。
    #[cfg(unix)]
    #[test]
    fn pty_in_create_shell_session_path_echoes_written_bytes() {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        // Skip on platforms where kernel-default ECHO is already off
        // (rare; the bug doesn't apply).
        use nix::sys::termios::LocalFlags;
        let initial = pair.master.get_termios().expect("get_termios");
        if !initial.local_flags.contains(LocalFlags::ECHO) {
            eprintln!("[round-115] skipping: kernel-default ECHO already off");
            return;
        }

        let cmd = portable_pty::CommandBuilder::new("/bin/cat");
        let child = pair.slave.spawn_command(cmd).expect("spawn cat");
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().expect("clone reader");
        let mut writer = pair.master.take_writer().expect("take writer");

        let marker = b"MKR115REGRESSION01";
        let marker_with_lf = b"MKR115REGRESSION01\n";

        // Give cat time to exec before writing (cat is <50ms on macOS).
        thread::sleep(Duration::from_millis(200));
        writer.write_all(marker_with_lf).expect("write marker");
        writer.flush().expect("flush marker");

        // Spawn a read thread so we're already blocked in `read()`
        // when bytes land. Send each read's bytes on the channel.
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let reader_thread = thread::spawn(move || {
            let mut r = reader;
            let mut tmp = [0u8; 256];
            for _ in 0..2 {
                match r.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(tmp[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        drop(writer);

        let first = rx.recv_timeout(Duration::from_secs(3)).unwrap_or_default();
        let second = rx
            .recv_timeout(Duration::from_millis(500))
            .unwrap_or_default();
        let _ = reader_thread;
        drop(child);

        let mut buf = first;
        buf.extend_from_slice(&second);

        let count: usize = buf.windows(marker.len()).filter(|w| *w == marker).count();
        let out = String::from_utf8_lossy(&buf);
        assert!(
            count >= 2,
            "round-115 fix contract: post-create_shell_session PTY must \
             echo written bytes through master-read (kernel ECHO ON). \
             Count={count} (expected >=2: kernel echo + cat stdin→stdout). \
             If count == 1, ECHO is off — the round-115 user symptom is back. \
             Got output: {out:?}"
        );
    }

    /// Sanity test for the source-code tripwire: the function actually
    /// exists in the file we're checking. If someone deletes /
    /// renames `create_shell_session`, the tripwire above panics with
    /// a "function not found" message that points to the rename —
    /// this test makes sure THAT message itself isn't a silent
    /// regression (e.g. someone changing the function name AND
    /// forgetting to update the tripwire).
    #[test]
    fn create_shell_session_function_exists() {
        let src = include_str!("pty_tauri.rs");
        assert!(
            src.contains("fn create_shell_session<"),
            "create_shell_session not found in pty_tauri.rs — \
             if you renamed the function, update the round-115 \
             regression test accordingly"
        );
    }
}

// Tests originally in `src-tauri/src/pty.rs::tests` (20 total) were
// split across `kaya_core::pty::dispatcher::tests` (3 tests,
// `run_dispatcher`), `kaya_core::pty::session::tests` (2 tests,
// `ensure_alive`), `kaya_core::pty::configure::tests` (7 tests,
// `configure_pty_command`), and `kaya_core::pty::env::tests`
// (8 tests for `resolve_yh_cwd` + `probe_env` — the
// `get_home_dir_returns_home_env_var` test in env.rs was added in
// Task 2 alongside the move of the function itself, bringing the
// pty::env total to 9).
// The Tauri-flavored command handlers (`create_shell_session` /
// `close_shell_session` / `write_to_shell` / `resize_shell` /
// `validate_dir` / `get_home_dir` / `probe_env`) are not
// unit-tested here — they were not unit-tested in the pre-move
// `src-tauri/src/pty.rs` either, since they require a Tauri
// `AppHandle` to call `app.emit`. The dispatcher indirection was
// specifically designed to keep that boundary testable without
// Tauri.

#[cfg(test)]
mod round_127_tests {
    //! Round-127 env-injection regression locks (review 2026-07-20,
    //! findings E-1/F-1). Pre-fix the entire +42-line injection block
    //! in `create_shell_session` had ZERO regression coverage:
    //!
    //! - the injection itself (user env reaching the PTY child)
    //! - the `ZDOTDIR` skip (per-session .zshrc mount must survive —
    //!   round-82 hooks / round-89 HISTFILE / round-111 OSC 7 all
    //!   hang off it)
    //! - the env-write ordering: `configure_pty_command` (kaya
    //!   process-env fallbacks) must run BEFORE the injection (user's
    //!   real values win), and the forced `TERM=xterm-256color` must
    //!   be the LAST env write (tmux SGR mouse guarantee). Pre-fix
    //!   `configure_pty_command` ran last and silently clobbered the
    //!   injected locale (dead code) and — under `npm run tauri:dev`
    //!   — the forced TERM.
    //!
    //! Unit-level via portable-pty 0.9 `CommandBuilder::get_env`
    //! (the child-env contract is portable-pty's; round_82_tests
    //! already prove a `cmd.env` value reaches a real zsh child).
    use super::*;
    use portable_pty::CommandBuilder;
    use std::collections::HashMap;
    use std::ffi::OsStr;

    /// Serializes process-env mutation in this test binary (mirrors
    /// kaya-core `pty::configure::tests::ENV_LOCK`; separate test
    /// binaries are separate processes, so no shared lock needed).
    static ENV_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    /// RAII env restore — mirrors kaya-core `configure::tests::EnvGuard`.
    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }
    impl EnvGuard {
        fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
            let saved = vars
                .iter()
                .map(|(k, v)| {
                    let prev = std::env::var(k).ok();
                    match v {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                    (*k, prev)
                })
                .collect();
            Self { saved }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in self.saved.drain(..) {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn apply_inherited_env_injects_user_env_and_skips_zdotdir() {
        let mut cmd = CommandBuilder::new("zsh");
        // Per-session mount (round-82) is set first, as in production.
        cmd.env("ZDOTDIR", "/tmp/kaya-session-xyz");

        let mut inherited: HashMap<String, String> = HashMap::new();
        inherited.insert("ZDOTDIR".into(), "/Users/someone/evil-zdotdir".into());
        inherited.insert("PATH".into(), "/opt/homebrew/bin:/usr/bin".into());
        inherited.insert("LANG".into(), "zh_CN.UTF-8".into());

        apply_inherited_env(&mut cmd, &inherited);

        assert_eq!(
            cmd.get_env("ZDOTDIR"),
            Some(OsStr::new("/tmp/kaya-session-xyz")),
            "the user's exported ZDOTDIR must NOT clobber the per-session \
             mount — round-82 hooks / HISTFILE / OSC 7 depend on it"
        );
        assert_eq!(
            cmd.get_env("PATH"),
            Some(OsStr::new("/opt/homebrew/bin:/usr/bin")),
            "brew/nvm PATH must reach the PTY child (the tmux-scroll fix)"
        );
        assert_eq!(
            cmd.get_env("LANG"),
            Some(OsStr::new("zh_CN.UTF-8")),
            "user's real locale must be injected"
        );
    }

    #[test]
    fn env_ordering_configure_then_inject_then_term_force() {
        // Full production env-write sequence of create_shell_session,
        // with the kaya PROCESS env pinned to values that would leak
        // through if the ordering regressed: TERM=tmux-256color (a dev
        // terminal's TERM) and LANG=en_US.UTF-8 (configure's fallback
        // source). Correct ordering ⇒ forced xterm-256color wins for
        // TERM and the INJECTED zh_CN.UTF-8 wins for LANG.
        let _lock = ENV_LOCK.lock();
        let _guard = EnvGuard::set(&[
            ("TERM", Some("tmux-256color")),
            ("LANG", Some("en_US.UTF-8")),
            ("LC_ALL", None),
        ]);

        let mut cmd = CommandBuilder::new("zsh");
        cmd.env("ZDOTDIR", "/tmp/kaya-s");
        // 1. fallbacks from kaya process env
        kaya_core::pty::configure::configure_pty_command(&mut cmd, None);
        // 2. user's real values overwrite the fallbacks
        let mut inherited: HashMap<String, String> = HashMap::new();
        inherited.insert("LANG".into(), "zh_CN.UTF-8".into());
        inherited.insert("TERM".into(), "iterm2-ghostty".into());
        apply_inherited_env(&mut cmd, &inherited);
        // 3. final authority
        cmd.env("TERM", "xterm-256color");

        assert_eq!(
            cmd.get_env("TERM"),
            Some(OsStr::new("xterm-256color")),
            "the forced TERM must be the final authority (tmux SGR mouse); \
             neither kaya's process TERM nor the inherited TERM may win"
        );
        assert_eq!(
            cmd.get_env("LANG"),
            Some(OsStr::new("zh_CN.UTF-8")),
            "the user's real locale must win over configure_pty_command's \
             en_US.UTF-8 fallback (round-127's stated goal — pre-fix this \
             was dead code because configure ran LAST)"
        );
        assert_eq!(
            cmd.get_env("YUNHOU_TERMINAL"),
            Some(OsStr::new("1")),
            "configure's marker must survive (inherited env doesn't carry it)"
        );
    }

    /// Source-code tripwire (round-115 pattern): the semantic test
    /// above proves ordering X yields the right child env; THIS test
    /// proves `create_shell_session` actually USES ordering X —
    /// `configure_pty_command` BEFORE `apply_inherited_env` BEFORE
    /// the forced `TERM=xterm-256color` write. Without it, a future
    /// refactor could reorder the production calls while every
    /// semantic test stayed green (that is exactly how the E-1
    /// regression — configure silently clobbering the injected
    /// locale — shipped unnoticed).
    #[test]
    fn create_shell_session_env_write_order_tripwire() {
        let src = include_str!("pty_tauri.rs");
        let configure_at = src
            .find("configure_pty_command(&mut cmd, args.cwd.as_deref());")
            .expect("configure_pty_command call missing from create_shell_session");
        let inject_at = src
            .find("apply_inherited_env(&mut cmd, &inherited);")
            .expect("apply_inherited_env call missing from create_shell_session");
        let term_at = src
            .find("cmd.env(\"TERM\", \"xterm-256color\");")
            .expect("forced TERM write missing from create_shell_session");
        assert!(
            configure_at < inject_at,
            "configure_pty_command must run BEFORE the inherited-env \
             injection (its TERM/locale are FALLBACKS the user's real \
             values overwrite — review E-1)"
        );
        assert!(
            inject_at < term_at,
            "the forced TERM=xterm-256color must be the LAST env write \
             (tmux SGR mouse guarantee — review E-1/F-1)"
        );
    }

    /// Source-code tripwire (isolated-test, 2026-11-10): every
    /// verification PTY must pass the Seatbelt probe gate BEFORE
    /// `openpty` —— probe failure means zero PTY creation (设计 §8.3
    /// 修订:探针失败零 Agent,同样适用于桌面 PTY)。Without this the
    /// gate could be moved after PTY creation (or dropped) while all
    /// behavioral tests stayed green. 匹配范围:函数体头部到第一个
    /// `openpty` 为止(与下方 round-115 tripwire 同风格的自匹配规避)。
    #[test]
    fn create_shell_session_sandbox_gate_tripwire() {
        let src = include_str!("pty_tauri.rs");
        let body = src
            .split("pub fn create_shell_session<")
            .nth(1)
            .expect("fn exists");
        let head = body.split("openpty").next().expect("body");
        assert!(
            head.contains("ensure_pty_sandbox"),
            "create_shell_session 必须在 openpty 前过沙箱闸(探针失败零 PTY)"
        );
    }

    /// Source-code tripwire (Task 3 review #1, Critical): the sandbox wrap
    /// must be an **in-place argv swap** (`wrap_shell_in_sandbox(&mut cmd, …)`)
    /// positioned AFTER the shell-branch construction (the zsh branch has
    /// already written `cmd.env("ZDOTDIR", …)` — a rebuild-style wrap that
    /// recreates the CommandBuilder silently drops it, killing per-session
    /// .zshrc / OSC7 / history / busy-idle evidence) and BEFORE
    /// `configure_pty_command` (all subsequent env/cwd writes must land on
    /// the wrapped builder). A rebuild-style `cmd = …wrap_shell_in_sandbox(cmd…)`
    /// or a wrap moved after the env writes fails this tripwire.
    #[test]
    fn create_shell_session_sandbox_wrap_order_tripwire() {
        let src = include_str!("pty_tauri.rs");
        let prod = src
            .split("pub fn create_shell_session<")
            .nth(1)
            .and_then(|body| body.split("pub async fn close_shell_session(").next())
            .expect("pty_tauri.rs must have the production create session function");
        let wrap_at = prod
            .find("wrap_shell_in_sandbox(&mut cmd,")
            .expect("in-place wrap_shell_in_sandbox(&mut cmd, …) call missing");
        let rebuild_at = prod.find("= crate::isolated_pty_sandbox::wrap_shell_in_sandbox(cmd,");
        assert!(
            rebuild_at.is_none(),
            "sandbox wrap must mutate cmd in place; a rebuild-style \
             `cmd = wrap_shell_in_sandbox(cmd, …)` drops env/cwd already \
             written by the shell branch (ZDOTDIR regression)"
        );
        let zdotdir_at = prod
            .find("cmd.env(\"ZDOTDIR\", &zdotdir_path);")
            .expect("zsh branch ZDOTDIR write missing");
        let configure_at = prod
            .find("configure_pty_command(&mut cmd, args.cwd.as_deref());")
            .expect("configure_pty_command call missing");
        assert!(
            zdotdir_at < wrap_at,
            "sandbox wrap must run AFTER the shell branch construction \
             (ZDOTDIR is written inside the branch; wrapping earlier would \
             still work via in-place swap, but the ordering documents and \
             locks the dependency)"
        );
        assert!(
            wrap_at < configure_at,
            "sandbox wrap must run BEFORE configure_pty_command so all \
             subsequent env/cwd writes land on the wrapped builder"
        );
    }

    /// W3.4(2026-08-28)+ review D1(2026-09-07)source tripwire
    /// (round-115 include_str! 模式):新开 tab 的 PATH 合成必须走
    /// `windows_child_path` 单点 helper(prefix 合流由 kaya-core helper
    /// 拥有,本处锁 src-tauri 接线:PTY 必须调 helper 而不是回到旧的
    /// 「注册表覆盖快照」散装合成),且快照查找必须经
    /// `path_entry_case_insensitive` —— `HashMap::get("PATH")` 在真机
    /// Windows(键名约定为 `Path`)静默 miss,会让「快照 primary」
    /// 合成整体失效而全部测试仍绿。合成语义由 kaya-core 的
    /// windows_child_path_with 纯函数测试锁。
    /// 搜索范围限定在 create/close 命令之间的生产代码 —— 规避同类
    /// tripwire 匹配到测试自身字符串字面量的自匹配缺陷。
    #[test]
    fn pty_path_uses_windows_child_path_helper_tripwire() {
        let src = include_str!("pty_tauri.rs");
        let prod = src
            .split("pub fn create_shell_session<")
            .nth(1)
            .and_then(|body| body.split("pub async fn close_shell_session(").next())
            .expect("pty_tauri.rs must have the production create session function");
        assert!(
            prod.contains("kaya_core::agents::detect::windows_child_path("),
            "create_shell_session must compose the child PATH via \
             agents::detect::windows_child_path (snapshot-primary + registry \
             extras + npm dynamic prefix, shared with run_shell) — wiring \
             drift here silently forks the PTY PATH from the LLM PATH again"
        );
        assert!(
            prod.contains("kaya_core::pty::env::path_entry_case_insensitive("),
            "create_shell_session must look up the snapshot PATH via \
             path_entry_case_insensitive — HashMap::get(\"PATH\") misses \
             the canonical 'Path' key on real Windows and silently voids \
             the snapshot-primary merge (review D1, 2026-09-07). NOTE: the \
             literal must stay call-shaped (fully-qualified + open paren) — \
             a bare-name literal also matches the comment above the call \
             site and the tripwire goes vacuous (round-2 review M1)"
        );
    }

    /// F-2 (review 2026-07-20): "boot path forgets to call
    /// `set_inherited_env` → no Rust test fails" was an identified
    /// coverage hole — kaya-core's OnceLock test cannot see the
    /// src-tauri wiring. Source tripwire on the boot call (same
    /// round-115 include_str! pattern).
    ///
    /// round-2 F-6 hardening: match the real CALL shape on a
    /// non-comment line — the naive `contains("set_inherited_env(")`
    /// stayed green if someone deleted the call but left any comment
    /// mentioning the symbol (there are several in env.rs / lib.rs).
    #[test]
    fn boot_path_calls_set_inherited_env() {
        let src = include_str!("lib.rs");
        let has_call = src.lines().any(|l| {
            let t = l.trim_start();
            !t.starts_with("//") && t.contains("set_inherited_env(Arc::new(")
        });
        assert!(
            has_call,
            "lib.rs::setup must populate the inherited-env cache at boot via a \
             real (non-comment) `set_inherited_env(Arc::new(…))` call — without \
             it create_shell_session falls back to launchd's minimal env and \
             the round-127 tmux-scroll fix regresses"
        );
    }
}

// ─── round-136 (2026-07-28) PROMPT_SP eol-mark 治理 ─────────────────────────
//
// 用户报告:"长时间运行,切回这个窗口时有时候多出几个 % 符号"。
//
// 根因(实测 ~/.kaya/terminal/<tab>.log):zsh 的 PROMPT_SP(partial-line
// 保护)在每个 prompt 前无条件输出
//   `\e[1m\e[7m%\e[27m\e[1m\e[0m` + <填满到右边界的空格> + `\r \r`
// 这套"自擦除"序列依赖 zsh winsize == xterm 实际宽度:空格恰好填到最后一
// 列进入 deferred-wrap,`\r` 回列 0,紧跟的空格把 `%` 抹掉(不可见);只有
// 上一行输出没换行时填充中途换行,`%` 才保留(正当用途)。
// 实测同一个 tab 的 log 里 zsh winsize 在 117 → 215 → 54 → 117 之间跳变
// (用户拖分屏 / 开关 Chat 面板 / 最大化窗口)。scrollback replay 按**当前**
// pane 宽度重放**旧宽度时代**的字节时,214 个填充空格在 117 列处提前换行,
// `\r \r` 的擦除落空 → 反白 `%` 变成永久可见 cell("多出几个 %")。
//
// 修复:`install_session_zshrc` 模板加 `PROMPT_EOL_MARK=""`(在 source 用户
// rc 之前,用户可覆盖)—— 实测 macOS zsh 5.9:空串抑制标记且不回落到
// "%",PROMPT_SP 的换行保护保留,宽度错配时最多留不可见空行。
#[cfg(test)]
mod round_136_tests {
    use std::fs;

    use crate::HOME_LOCK;

    #[test]
    fn install_session_zshrc_sets_empty_prompt_eol_mark_before_user_rc() {
        // Fix 1 tripwire:模板必须在 `source "$HOME/.zshrc"` 之前把
        // PROMPT_EOL_MARK 置空(用户 rc 后 source,可自行覆盖回来 ——
        // 与 preexec/precmd 的 "user customization wins" 原则一致)。
        let _lock = HOME_LOCK.lock();
        let dir = super::install_session_zshrc("test-tab-r136").expect("install_session_zshrc");
        let content = fs::read_to_string(dir.join(".zshrc")).expect("read .zshrc");
        let mark_pos = content
            .lines()
            .position(|l| l.trim() == "PROMPT_EOL_MARK=\"\"")
            .expect("template must set PROMPT_EOL_MARK=\"\" on a non-comment line");
        let source_pos = content
            .lines()
            .position(|l| l.contains("source \"$HOME/.zshrc\""))
            .expect("template must source the user rc");
        assert!(
            mark_pos < source_pos,
            "PROMPT_EOL_MARK=\"\" must come BEFORE `source \"$HOME/.zshrc\"` so the \
             user's own rc can override it (user customization wins)"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_session_zshrc_precmd_restores_cursor_blink() {
        // Q2 活 session 自愈锁:precmd 必须在每个 prompt 前发 `\e[?12h`
        // (恢复 vim/tmux 被 kill 残留的 blink-off),且保留 round-82 的
        // OSC 0 标题更新。
        let _lock = HOME_LOCK.lock();
        let dir = super::install_session_zshrc("test-tab-r136b").expect("install_session_zshrc");
        let content = fs::read_to_string(dir.join(".zshrc")).expect("read .zshrc");
        assert!(
            content.contains("print -n \"\\e]0;zsh\\a\""),
            "round-82 OSC 0 sentinel must stay byte-identical; got: {content:?}"
        );
        // 限定在 precmd 函数体内(注释里提到 ?12h 不算)。
        let precmd_start = content
            .find("precmd()")
            .expect("precmd function must exist");
        let precmd_body = &content[precmd_start..];
        let precmd_end = precmd_body
            .find("\n}")
            .expect("precmd body end (generated file has a single `}`)");
        let body = &precmd_body[..precmd_end];
        assert!(
            body.contains("print -n \"\\e[?12h\""),
            "precmd must emit \\e[?12h per prompt (round-136 live-session blink \
             restore); got precmd body: {body:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

// =====================================================================
// P2-9 (2026-08-16): control_grant_* 的真 IPC 测试
// =====================================================================
//
// 此前这三个 command 只有两层测试:前端 wrapper 的 mock 锁
// (vitest, invoke 是假的)和 Rust 侧函数级单测(不走 invoke 管线)。
// 「mock 全绿、生产 wire 断线」是盲区——P1 final-fix 的 C-1
// (tauri-macros 默认 camelCase wire 键)正是这类问题。这里用
// MockRuntime + get_ipc_response 走真 invoke 管线,锁:
//   1. snake_case body 能 deserialize 并完成 grant → list → revoke 全程;
//   2. camelCase body 必须 reject(rename_all = "snake_case" 回归锁);
//   3. 非法 tab_id 在 IPC 层同样被拒。
#[cfg(test)]
mod control_grant_ipc_tests {
    use super::{
        agent_config_edit_respond, control_grant_list, control_grant_request,
        control_grant_respond, control_grant_revoke, PtyState,
    };
    use tauri::Manager as _; // webview.state::<PtyState>()

    fn control_grant_ipc_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .manage(PtyState::default())
            .invoke_handler(tauri::generate_handler![
                control_grant_respond,
                control_grant_revoke,
                control_grant_list,
                control_grant_request,
                agent_config_edit_respond
            ])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("build mock app")
    }

    fn ipc_request(cmd: &str, body: serde_json::Value) -> tauri::webview::InvokeRequest {
        tauri::webview::InvokeRequest {
            cmd: cmd.to_string(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            // Windows CI 修复(2026-08-25):Windows 上 tauri 自定义协议
            // 实际走 http://tauri.localhost(wry 不支持自定义 scheme
            // 注册,见 tauri manager::tauri_protocol_url)。硬编码
            // tauri://localhost 在 Windows 会被 is_local_url 判成
            // remote origin → invoke.acl 为 None → mock app 无 app
            // ACL manifest 时拒绝为 "not allowed. Plugin not found",
            // 6 个「期望成功」的 IPC 测试仅 Windows 假失败。macOS 语义
            // 不变(tauri://localhost 即本机协议 URL)。
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: tauri::ipc::InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.to_string(),
        }
    }

    fn grant_list_values(
        webview: &tauri::WebviewWindow<tauri::test::MockRuntime>,
    ) -> Vec<serde_json::Value> {
        let res = tauri::test::get_ipc_response(
            webview,
            ipc_request("control_grant_list", serde_json::json!({})),
        )
        .expect("control_grant_list over IPC");
        res.deserialize::<serde_json::Value>()
            .expect("list payload is json")
            .as_array()
            .expect("list payload is array")
            .clone()
    }

    #[test]
    fn control_grant_commands_work_over_real_ipc_snake_case() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let state = webview.state::<PtyState>();

        // respond(allow=true, snake_case wire 键)→ Ok
        // v3.0.7 安全审计 V4:批准需先有待决授权请求(生产路径里
        // terminal_write 被拒 / control_grant_request 都会先 mark)。
        assert!(kaya_core::pty::writer_store::mark_grant_request_pending(
            &state.terminal_writers,
            "tab-1",
            "claude-code",
            8152
        ));
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_respond",
                serde_json::json!({
                    "tab_id": "tab-1",
                    "agent_id": "claude-code",
                    "pid": 8152,
                    "allow": true,
                }),
            ),
        );
        assert!(res.is_ok(), "snake_case body 必须被接受: {res:?}");

        // list → 恰好一条,响应字段同样 snake_case
        let grants = grant_list_values(&webview);
        assert_eq!(grants.len(), 1, "{grants:?}");
        assert_eq!(grants[0]["tab_id"], "tab-1");
        assert_eq!(grants[0]["agent_id"], "claude-code");
        assert_eq!(grants[0]["pid"], 8152);
        assert!(grants[0].get("granted_at").is_some());
        assert!(
            grants[0].get("tabId").is_none(),
            "camelCase leak: {grants:?}"
        );

        // revoke → list 空
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_revoke",
                serde_json::json!({ "tab_id": "tab-1" }),
            ),
        );
        assert!(res.is_ok(), "{res:?}");
        assert!(grant_list_values(&webview).is_empty(), "revoke 后应为空");

        // respond allow=false 不落记录(等同拒绝)
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_respond",
                serde_json::json!({
                    "tab_id": "tab-2",
                    "agent_id": "kimi-code",
                    "pid": 9200,
                    "allow": false,
                }),
            ),
        );
        assert!(res.is_ok(), "{res:?}");
        assert!(
            grant_list_values(&webview).is_empty(),
            "allow=false 不得落记录"
        );
    }

    #[test]
    fn control_grant_respond_rejects_camel_case_body_over_ipc() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        // tauri-macros 默认把顶层参数 wire 键 rename 成 camelCase;
        // rename_all = "snake_case" 压住后,camelCase body 必须 reject。
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_respond",
                serde_json::json!({
                    "tabId": "tab-1",
                    "agentId": "claude-code",
                    "pid": 8152,
                    "allow": true,
                }),
            ),
        );
        assert!(res.is_err(), "camelCase body 必须 reject(rename_all 锁)");
        assert!(
            grant_list_values(&webview).is_empty(),
            "reject 后不得有副作用"
        );
    }

    #[test]
    fn control_grant_respond_rejects_invalid_tab_id_over_ipc() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_respond",
                serde_json::json!({
                    "tab_id": "../etc",
                    "agent_id": "claude-code",
                    "pid": 8152,
                    "allow": true,
                }),
            ),
        );
        let err = res.expect_err("非法 tab_id 必须 reject");
        assert!(
            err.to_string().contains("invalid tab_id"),
            "错误应说明 invalid tab_id: {err}"
        );
    }

    #[test]
    fn control_grant_respond_clears_pending_on_allow_and_deny() {
        // review 2026-08-17 遗留修复:deny 也要清 terminal_write 侧的
        // 待决去重标记,否则模型 120s TTL 内无法重新发起授权请求。
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let state = webview.state::<PtyState>();
        for allow in [false, true] {
            // 上一轮末尾的验证性 mark 会重新置位 pending,先清再标。
            kaya_core::pty::writer_store::clear_grant_request_pending(
                &state.terminal_writers,
                "tab-1",
                "claude-code",
                8152,
            );
            assert!(kaya_core::pty::writer_store::mark_grant_request_pending(
                &state.terminal_writers,
                "tab-1",
                "claude-code",
                8152
            ));
            let res = tauri::test::get_ipc_response(
                &webview,
                ipc_request(
                    "control_grant_respond",
                    serde_json::json!({
                        "tab_id": "tab-1",
                        "agent_id": "claude-code",
                        "pid": 8152,
                        "allow": allow,
                    }),
                ),
            );
            assert!(res.is_ok(), "allow={allow}: {res:?}");
            assert!(
                kaya_core::pty::writer_store::mark_grant_request_pending(
                    &state.terminal_writers,
                    "tab-1",
                    "claude-code",
                    8152
                ),
                "allow={allow} 落定后 pending 必须已清(可立即重新请求)"
            );
        }
    }

    // ─── v3.0.7 安全审计 V4:批准必须有待决授权请求 ─────────────────────

    /// 无 pending 的 allow=true 必须 reject 且不写 grant —— IPC 命令
    /// 可被 WebView 内任意 JS 直调,无状态机约束时注入脚本可静默拿到
    /// terminal_write 授权。
    #[test]
    fn control_grant_respond_allow_without_pending_rejected() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_respond",
                serde_json::json!({
                    "tab_id": "tab-nopend",
                    "agent_id": "claude-code",
                    "pid": 8152,
                    "allow": true,
                }),
            ),
        );
        let err = res.expect_err("无 pending 的批准必须 reject");
        assert!(
            err.to_string().contains("no pending grant request"),
            "错误应说明无 pending: {err}"
        );
        assert!(
            grant_list_values(&webview).is_empty(),
            "reject 后不得写入授权"
        );
    }

    /// 有 pending 的 allow=true → Ok 且授权落定。
    #[test]
    fn control_grant_respond_allow_with_pending_grants() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let state = webview.state::<PtyState>();
        assert!(kaya_core::pty::writer_store::mark_grant_request_pending(
            &state.terminal_writers,
            "tab-p",
            "claude-code",
            8152
        ));
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_respond",
                serde_json::json!({
                    "tab_id": "tab-p",
                    "agent_id": "claude-code",
                    "pid": 8152,
                    "allow": true,
                }),
            ),
        );
        assert!(res.is_ok(), "有 pending 的批准必须成功: {res:?}");
        assert!(kaya_core::llm::control_grants::is_granted(
            &state.control_grants,
            "tab-p",
            "claude-code",
            8152
        ));
    }

    /// 2026-10-09 review round-2 MINOR-2:pending 键含 agent_id ——
    /// 借 agent A 的待决请求批准 agent B 必须 reject 且不写授权。
    #[test]
    fn control_grant_respond_allow_with_other_agents_pending_rejected() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let state = webview.state::<PtyState>();
        // claude-code 的卡片待决中……
        assert!(kaya_core::pty::writer_store::mark_grant_request_pending(
            &state.terminal_writers,
            "tab-x",
            "claude-code",
            8152
        ));
        // ……注入 JS 用 agent_id="kimi-code" 调批准:必须拒。
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_respond",
                serde_json::json!({
                    "tab_id": "tab-x",
                    "agent_id": "kimi-code",
                    "pid": 8152,
                    "allow": true,
                }),
            ),
        );
        let err = res.expect_err("借他人 pending 的批准必须 reject");
        assert!(
            err.to_string().contains("no pending grant request"),
            "错误应说明无 pending: {err}"
        );
        assert!(
            grant_list_values(&webview).is_empty(),
            "reject 后不得写入授权"
        );
        // claude-code 本人的 pending 不受影响(错误批准不清他人的待决)。
        assert!(kaya_core::pty::writer_store::is_grant_request_pending(
            &state.terminal_writers,
            "tab-x",
            "claude-code",
            8152
        ));
    }

    /// 幂等:已授权同 (tab, agent, pid) 的重复批准(pending 已清)
    /// 仍 Ok —— 双击/卡片竞态不得报错。
    #[test]
    fn control_grant_respond_allow_idempotent_when_already_granted() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let state = webview.state::<PtyState>();
        kaya_core::llm::control_grants::grant(
            &state.control_grants,
            "tab-dup",
            "claude-code".to_string(),
            8152,
        );
        // 无 pending(已清)但已授权 → 幂等 Ok
        assert!(!kaya_core::pty::writer_store::is_grant_request_pending(
            &state.terminal_writers,
            "tab-dup",
            "claude-code",
            8152
        ));
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_respond",
                serde_json::json!({
                    "tab_id": "tab-dup",
                    "agent_id": "claude-code",
                    "pid": 8152,
                    "allow": true,
                }),
            ),
        );
        assert!(res.is_ok(), "已授权的重复批准必须幂等 Ok: {res:?}");
    }

    /// deny 不写任何授权状态,无 pending 也 Ok(拒绝是安全方向,
    /// 无需状态机约束;且迟到/重复拒绝不得报错)。
    #[test]
    fn control_grant_respond_deny_without_pending_ok() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_respond",
                serde_json::json!({
                    "tab_id": "tab-deny",
                    "agent_id": "claude-code",
                    "pid": 8152,
                    "allow": false,
                }),
            ),
        );
        assert!(res.is_ok(), "deny 不受 pending 门约束: {res:?}");
        assert!(grant_list_values(&webview).is_empty(), "deny 不落授权");
    }

    // ─── P2-F1 (2026-08-17): agent_config_edit_respond 的 wire 锁 ───────

    #[test]
    fn agent_config_edit_respond_works_over_real_ipc_snake_case() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let state = webview.state::<PtyState>();

        // allow=true → 授权落定,且清掉待决标记
        assert!(
            kaya_core::llm::config_edit_grants::mark_edit_request_pending(
                &state.config_edit_grants,
                "conv-1",
                "claude-code"
            )
        );
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_config_edit_respond",
                serde_json::json!({
                    "conversation_id": "conv-1",
                    "agent_id": "claude-code",
                    "allow": true,
                    "keys": ["model"],
                }),
            ),
        );
        assert!(res.is_ok(), "snake_case body 必须被接受: {res:?}");
        assert!(kaya_core::llm::config_edit_grants::is_granted(
            &state.config_edit_grants,
            "conv-1",
            "claude-code"
        ));
        // 授权绑定批准的顶层键集(round-2):批准的键放行,未批准的键不覆盖
        assert!(kaya_core::llm::config_edit_grants::covers(
            &state.config_edit_grants,
            "conv-1",
            "claude-code",
            &["model".to_string()]
        ));
        assert!(!kaya_core::llm::config_edit_grants::covers(
            &state.config_edit_grants,
            "conv-1",
            "claude-code",
            &["env".to_string()]
        ));
        // 授权绑定会话:别的 conversation 不受影响
        assert!(!kaya_core::llm::config_edit_grants::is_granted(
            &state.config_edit_grants,
            "conv-2",
            "claude-code"
        ));
        // pending 已清:可立即重新请求
        assert!(
            kaya_core::llm::config_edit_grants::mark_edit_request_pending(
                &state.config_edit_grants,
                "conv-1",
                "claude-code"
            )
        );

        // allow=false → 不落授权记录,但同样清 pending(deny 后下一次
        // 尝试可立即重新发请求)。
        assert!(
            kaya_core::llm::config_edit_grants::mark_edit_request_pending(
                &state.config_edit_grants,
                "conv-2",
                "kimi-code"
            )
        );
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_config_edit_respond",
                serde_json::json!({
                    "conversation_id": "conv-2",
                    "agent_id": "kimi-code",
                    "allow": false,
                    "keys": ["model"],
                }),
            ),
        );
        assert!(res.is_ok(), "{res:?}");
        assert!(!kaya_core::llm::config_edit_grants::is_granted(
            &state.config_edit_grants,
            "conv-2",
            "kimi-code"
        ));
        assert!(
            kaya_core::llm::config_edit_grants::mark_edit_request_pending(
                &state.config_edit_grants,
                "conv-2",
                "kimi-code"
            )
        );
    }

    #[test]
    fn agent_config_edit_respond_rejects_camel_case_body_over_ipc() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        // rename_all = "snake_case" 压住 tauri-macros 的 camelCase 默认,
        // camelCase body 必须 reject(同 control_grant_respond 的锁)。
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_config_edit_respond",
                serde_json::json!({
                    "conversationId": "conv-1",
                    "agentId": "claude-code",
                    "allow": true,
                    "keys": ["model"],
                }),
            ),
        );
        assert!(res.is_err(), "camelCase body 必须 reject(rename_all 锁)");
        let state = webview.state::<PtyState>();
        assert!(
            !kaya_core::llm::config_edit_grants::is_granted(
                &state.config_edit_grants,
                "conv-1",
                "claude-code"
            ),
            "reject 后不得有副作用"
        );
    }

    #[test]
    fn agent_config_edit_respond_rejects_invalid_args_over_ipc() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        for body in [
            serde_json::json!({"conversation_id": "", "agent_id": "claude-code", "allow": true, "keys": ["model"]}),
            serde_json::json!({"conversation_id": "conv-1", "agent_id": "unknown-agent", "allow": true, "keys": ["model"]}),
            // keys 校验(round-2):空键 / 拒绝键 hooks(大小写不敏感)/ 超数量上限
            serde_json::json!({"conversation_id": "conv-1", "agent_id": "claude-code", "allow": true, "keys": [""]}),
            serde_json::json!({"conversation_id": "conv-1", "agent_id": "claude-code", "allow": true, "keys": ["Hooks"]}),
            // v2.1.10 review R2:新拒键(按 agent)同样不可经授权放行
            serde_json::json!({"conversation_id": "conv-1", "agent_id": "claude-code", "allow": true, "keys": ["permissions"]}),
            serde_json::json!({"conversation_id": "conv-1", "agent_id": "opencode", "allow": true, "keys": ["mcp"]}),
            serde_json::json!({"conversation_id": "conv-1", "agent_id": "claude-code", "allow": true,
                "keys": (0..65).map(|i| format!("k{i}")).collect::<Vec<_>>()}),
            // 缺 keys 字段(旧 wire 形状)也必须 reject——授权不再是无键集 blanket
            serde_json::json!({"conversation_id": "conv-1", "agent_id": "claude-code", "allow": true}),
            // 长度上限(round-3 补锁):单键 >128 字符 / conversation_id >128 字符
            serde_json::json!({"conversation_id": "conv-1", "agent_id": "claude-code", "allow": true,
                "keys": ["k".repeat(129)]}),
            serde_json::json!({"conversation_id": "c".repeat(129), "agent_id": "claude-code", "allow": true,
                "keys": ["model"]}),
        ] {
            let res = tauri::test::get_ipc_response(
                &webview,
                ipc_request("agent_config_edit_respond", body),
            );
            assert!(res.is_err(), "非法参数必须 reject: {res:?}");
        }
        // 全部被拒,不得有任何授权副作用
        let state = webview.state::<PtyState>();
        assert!(!kaya_core::llm::config_edit_grants::is_granted(
            &state.config_edit_grants,
            "conv-1",
            "claude-code"
        ));
    }

    // ─── 2026-09-22(spec §6.1): control_grant_request 的 wire 锁 ───────

    #[test]
    fn control_grant_request_already_granted_wakes_scheduler() {
        let source = include_str!("pty_tauri.rs");
        let return_line = source
            .lines()
            .position(|line| line.trim() == "return Ok(\"already_granted\".to_string());")
            .expect("already_granted return must exist");
        assert_eq!(
            source.lines().nth(return_line - 1).map(str::trim),
            Some("crate::coordination_scheduler_tauri::request_tick(app);"),
            "IM / Remote 授权后的桌面自愈必须唤醒调度"
        );
    }

    #[test]
    fn control_grant_request_rejects_invalid_tab_id_over_ipc() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_request",
                serde_json::json!({ "tab_id": "../etc" }),
            ),
        );
        let err = res.expect_err("非法 tab_id 必须 reject");
        assert!(err.to_string().contains("invalid tab_id"), "{err}");
    }

    #[test]
    fn control_grant_request_rejects_unknown_tab_over_ipc() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_request",
                serde_json::json!({ "tab_id": "tab-1" }),
            ),
        );
        let err = res.expect_err("无 PTY 的 tab 必须 reject");
        assert!(err.to_string().contains("unknown tab_id"), "{err}");
    }

    #[test]
    fn control_grant_request_rejects_camel_case_body_over_ipc() {
        let app = control_grant_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "control_grant_request",
                serde_json::json!({ "tabId": "tab-1" }),
            ),
        );
        assert!(
            res.is_err(),
            "camelCase body 必须 reject(rename_all 回归锁)"
        );
    }
}

// =====================================================================
// B 工作流复审(2026-08-16): close_shell_session 的 wire 键回归锁。
//
// 背景:close_shell_session 的 Rust 签名是顶层 `session_id: String`
// 参数,没有 rename_all —— tauri-macros 2.x 默认把顶层参数 wire 键
// 转成 camelCase(`sessionId`)。前端 tauri.ts::closeShellSession 发的是
// `{ session_id }`。此前该断线被 terminalTabs.ts 的 `.catch(() => {})`
// 完全吞掉:每次关 tab 都不清 PtyEntry —— zsh 子进程不 kill、PTY master
// FD 不关、/tmp/kaya-<uuid>/ zdotdir 不删,直到 app 退出才由 OS 回收。
// 修复 = 给 command 加 rename_all = "snake_case",下面两个测试锁:
//   1. snake_case body 必须被接受(修复生效);
//   2. camelCase body 必须 reject(否则前端会静默失败)。
#[cfg(test)]
mod close_shell_session_ipc_tests {
    use super::{close_shell_session, PtyState};

    fn close_shell_session_ipc_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .manage(PtyState::default())
            .invoke_handler(tauri::generate_handler![close_shell_session])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("build mock app")
    }

    fn ipc_request(cmd: &str, body: serde_json::Value) -> tauri::webview::InvokeRequest {
        tauri::webview::InvokeRequest {
            cmd: cmd.to_string(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            // 同 control_grant_ipc_tests::ipc_request 的 Windows 注释:
            // Windows 的本机协议 URL 是 http://tauri.localhost,硬编码
            // tauri://localhost 会被判成 remote origin 遭 ACL 拒绝。
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: tauri::ipc::InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.to_string(),
        }
    }

    #[test]
    fn close_shell_session_accepts_snake_case_body_over_real_ipc() {
        let app = close_shell_session_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        // 前端 tauri.ts 发送的形状:顶层 snake_case `session_id`。
        // 对不存在的 session,命令应正常返回 Ok(空清理)—— wire 形状
        // 对了才走得到函数体;wire 断线(默认 camelCase)会在这里 reject。
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "close_shell_session",
                serde_json::json!({ "session_id": "s_ghost" }),
            ),
        );
        assert!(
            res.is_ok(),
            "snake_case body 必须被 close_shell_session 接受(需要 rename_all = \"snake_case\"): {res:?}"
        );
    }

    #[test]
    fn close_shell_session_rejects_camel_case_body_over_ipc() {
        let app = close_shell_session_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "close_shell_session",
                serde_json::json!({ "sessionId": "s_ghost" }),
            ),
        );
        assert!(
            res.is_err(),
            "camelCase body 必须 reject(rename_all 锁): {res:?}"
        );
    }
}

#[cfg(test)]
mod user_input_queue_tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, Instant};
    struct Recorder(Arc<Mutex<Vec<u8>>>);
    impl Write for Recorder {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn pending_identity_session(
        state: &PtyState,
        id: &str,
        domain: Arc<kaya_core::pty::PaneWriteDomain>,
    ) {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let writer = pair.master.take_writer().unwrap();
        state.sessions.lock().push(PtyEntry {
            launch: None,
            agy_display: Default::default(),
            session: PtySession {
                id: id.into(),
                master: pair.master,
                writer: Arc::new(Mutex::new(writer)),
                alive: Arc::new(AtomicBool::new(true)),
            },
            tab_id: Some("same-tab".into()),
            scrollback_enabled: Arc::new(AtomicBool::new(false)),
            child: Mutex::new(None),
            zdotdir: Mutex::new(None),
            domain,
            hosted_shell_pid: None,
            hosted_pane_id: None,
            #[cfg(unix)]
            hosted_fg_fd: None,
        });
    }

    #[test]
    fn timed_out_dispatcher_cannot_feed_replacement_history_or_runtime_grid() {
        let state = PtyState::default();
        let old_domain = kaya_core::pty::PaneWriteDomain::new();
        pending_identity_session(&state, "old-output", old_domain.clone());
        let old_alive = state.sessions.lock()[0].session.alive.clone();
        let old_output = SessionHistoryOutput::register(
            &state.terminal_history,
            "same-tab",
            old_alive.clone(),
            24,
            80,
        )
        .unwrap();
        let (chunks, input) = mpsc::sync_channel(1);
        let (held, holding) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let worker = thread::spawn(move || {
            run_dispatcher(input, old_alive, |chunk, kind| {
                if kind == "stdout" {
                    held.send(()).unwrap();
                    released.recv().unwrap();
                    assert!(old_output.feed(chunk).is_none());
                }
            });
        });
        chunks.send(b"STALE A\r\n".to_vec()).unwrap();
        drop(chunks);
        holding.recv_timeout(Duration::from_secs(2)).unwrap();
        // 真正走首样本timeout清理；A的回调已经开始，但尚未发布。
        assert!(
            finish_new_session_identity(&state, "old-output", &old_domain, Instant::now()).is_err()
        );
        let fresh_domain = kaya_core::pty::PaneWriteDomain::new();
        pending_identity_session(&state, "fresh-output", fresh_domain.clone());
        let fresh_alive = state.sessions.lock()[0].session.alive.clone();
        let fresh_output = SessionHistoryOutput::register(
            &state.terminal_history,
            "same-tab",
            fresh_alive.clone(),
            24,
            80,
        )
        .unwrap();
        assert!(fresh_output.feed(b"B READY\r\n").is_none());
        let entry = kaya_core::pty::get_history_entry(&state.terminal_history, "same-tab").unwrap();
        let before_history = entry.lock().unwrap().buf_snapshot();
        // runtime/interaction消费的真实grid句柄和快照，不用独立镜像。
        let grid = entry.lock().unwrap().live_grid_handle().unwrap();
        let before = grid.lock().snapshot();
        let before_resize = grid.lock().resize_generation();
        release.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(entry.lock().unwrap().buf_snapshot(), before_history);
        let after = grid.lock().snapshot();
        assert_eq!(
            (
                after.text,
                after.cursor_row,
                after.cursor_col,
                after.rows,
                after.cols
            ),
            (
                before.text,
                before.cursor_row,
                before.cursor_col,
                before.rows,
                before.cols
            )
        );
        assert_eq!(grid.lock().resize_generation(), before_resize);
        assert!(fresh_alive.load(Ordering::SeqCst));
        assert!(Arc::ptr_eq(
            &entry,
            &kaya_core::pty::get_history_entry(&state.terminal_history, "same-tab").unwrap()
        ));
        assert!(fresh_output.feed(b"B NEXT\r\n").is_none());
        assert!(entry.lock().unwrap().buf_snapshot().contains("B NEXT"));
        assert!(grid.lock().snapshot().text.contains("B NEXT"));
    }

    #[test]
    fn pty_identity_timeout_invalidates_inflight_observation_capture() {
        use crate::agent_observation_commands::feed::{
            AgentObservationFeed, ObservationFeedValue, SampleOutcome,
        };
        let state = PtyState::default();
        let feed = Arc::new(AgentObservationFeed::new("epoch"));
        state.attach_observation_feed(feed.clone());
        let domain = kaya_core::pty::PaneWriteDomain::new();
        pending_identity_session(&state, "timed-out-feed", domain.clone());
        let result = feed.sample_with(|| {
            assert!(
                finish_new_session_identity(&state, "timed-out-feed", &domain, Instant::now())
                    .is_err()
            );
            ObservationFeedValue {
                initialized: true,
                instances: vec![],
            }
        });
        assert_eq!(result, SampleOutcome::Stale);
        assert!(!feed.snapshot().value.initialized);
    }

    #[test]
    fn readiness_timeout_closes_parser_credit_session() {
        let state = PtyState::default();
        let domain = kaya_core::pty::PaneWriteDomain::new();
        pending_identity_session(&state, "timed-out", domain.clone());
        state.parser_ledger.register_session("timed-out");

        assert!(finish_new_session_identity(&state, "timed-out", &domain, Instant::now()).is_err());
        assert!(!state
            .parser_ledger
            .snapshot()
            .sessions
            .contains_key("timed-out"));
    }

    #[test]
    fn readiness_timeout_removes_only_its_session_and_late_sample_cannot_ready_replacement() {
        let state = PtyState::default();
        let old = kaya_core::pty::PaneWriteDomain::new();
        let fresh = kaya_core::pty::PaneWriteDomain::new();
        pending_identity_session(&state, "old", old.clone());
        pending_identity_session(&state, "new", fresh.clone());
        assert!(finish_new_session_identity(&state, "old", &old, Instant::now()).is_err());
        assert_eq!(
            state
                .sessions
                .lock()
                .iter()
                .map(|s| s.session.id.clone())
                .collect::<Vec<_>>(),
            ["new"]
        );
        old.publish_input_observation(old.begin_input_observation(), Some("old".into()));
        assert!(!fresh.wait_input_identity(Instant::now()));
        fresh.publish_input_observation(fresh.begin_input_observation(), Some("new".into()));
        assert!(finish_new_session_identity(&state, "new", &fresh, Instant::now()).is_ok());
    }

    #[test]
    fn initial_command_waits_for_first_identity_and_writes_once() {
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer: kaya_core::pty::session::SharedWriter =
            Arc::new(Mutex::new(Box::new(Recorder(sink.clone()))));
        let state = PtyState::default();
        pending_identity_session(&state, "initial", domain.clone());
        state.sessions.lock()[0].tab_id = None;
        // 新entry无tab/writer注册仍进入生产watcher采样入口。
        let snapshots = input_identity_snapshots(&state);
        assert_eq!(snapshots.len(), 1);
        assert!(Arc::ptr_eq(&snapshots[0].0, &domain));
        let epoch = snapshots[0].1;
        std::thread::scope(|scope| {
            let (done, result) = std::sync::mpsc::channel();
            let domain = &domain;
            let state = &state;
            scope.spawn(move || {
                finish_new_session_identity(
                    state,
                    "initial",
                    domain,
                    Instant::now() + Duration::from_secs(2),
                )
                .unwrap();
                let ticket = domain.enqueue_user_sequenced(6, false, 0).unwrap();
                assert_eq!(ticket.input_target(None).as_deref(), Some("shell:1"));
                deliver_user_input(
                    ticket,
                    "shell:1",
                    &writer,
                    b"agent\r",
                    Instant::now() + Duration::from_secs(1),
                    || Ok(()),
                )
                .unwrap();
                done.send(()).unwrap();
            });
            assert!(result.recv_timeout(Duration::from_millis(30)).is_err());
            assert!(sink.lock().is_empty());
            domain.publish_input_observation(epoch, Some("shell:1".into()));
            result.recv_timeout(Duration::from_secs(1)).unwrap();
        });
        assert_eq!(&*sink.lock(), b"agent\r");
    }

    #[test]
    fn readiness_timeout_old_domain_and_quarantine_are_not_readiness() {
        let old = kaya_core::pty::PaneWriteDomain::new();
        let fresh = kaya_core::pty::PaneWriteDomain::new();
        old.publish_input_observation(old.begin_input_observation(), Some("old".into()));
        assert!(!fresh.wait_input_identity(Instant::now() + Duration::from_millis(5)));
        fresh.quarantine_user_input();
        fresh.publish_input_observation(fresh.begin_input_observation(), Some("fresh".into()));
        assert!(!fresh.wait_input_identity(Instant::now() + Duration::from_millis(5)));
        assert!(fresh.enqueue_user(1, false).is_err());
    }

    #[test]
    fn queued_text_and_cancel_revalidate_closed_replaced_domain_or_unknown_target() {
        for (alive, same_pane, current) in [
            (false, true, Some("1:1")),
            (true, false, Some("1:1")),
            (true, true, None),
        ] {
            for recovery in [false, true] {
                let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
                let sink = Arc::new(Mutex::new(Vec::new()));
                let writer: kaya_core::pty::session::SharedWriter =
                    Arc::new(Mutex::new(Box::new(Recorder(sink.clone()))));
                let ticket = domain.enqueue_user(1, recovery).unwrap();
                let result = deliver_user_input(
                    ticket,
                    "1:1",
                    &writer,
                    if recovery { b"\x03" } else { b"\r" },
                    Instant::now() + Duration::from_secs(1),
                    || validate_user_input_target(alive, same_pane, "1:1", current),
                );
                assert_eq!(result.unwrap_err(), InputDeliveryError::Busy);
                assert!(sink.lock().is_empty());
                assert!(domain.enqueue_user(1, false).is_err());
            }
        }
    }

    /// 外层分类直接回归(主审阻塞项):`write_to_shell` 的 wire code 与
    /// 隔离裁决全部由 `classify_dispatch_outcome` 决定 —— **只有**已确认
    /// 前台换实例是干净拒绝;内层 Busy(acquire / write / validation
    /// IncompleteInput)与 timeout / join 失败都必须隔离(会调
    /// `cancellation.cancel()`),且 wire code 与既有契约逐字一致。
    #[tokio::test]
    async fn outer_dispatch_classification_only_spares_confirmed_foreground_change() {
        let busy = USER_WRITE_DOMAIN_BUSY_CODE;
        let ok_inner: Result<Result<(), InputDeliveryError>, tokio::task::JoinError> = Ok(Ok(()));
        let foreground: Result<Result<(), InputDeliveryError>, tokio::task::JoinError> =
            Ok(Err(InputDeliveryError::RejectedBeforeWrite));
        let busy_inner: Result<Result<(), InputDeliveryError>, tokio::task::JoinError> =
            Ok(Err(InputDeliveryError::Busy));

        // 成功:written,不隔离。
        assert_eq!(
            classify_dispatch_outcome(
                tokio::time::timeout(Duration::from_secs(1), async move { ok_inner }).await
            ),
            ("written", false)
        );
        // 干净拒绝:busy code(wire 不变),不隔离。
        assert_eq!(
            classify_dispatch_outcome(
                tokio::time::timeout(Duration::from_secs(1), async move { foreground }).await
            ),
            (busy, false)
        );
        // Busy(acquire / write / validation IncompleteInput):必须隔离。
        assert_eq!(
            classify_dispatch_outcome(
                tokio::time::timeout(Duration::from_secs(1), async move { busy_inner }).await
            ),
            (busy, true)
        );
        // timeout:任务可能仍横在写域里 → 必须隔离。
        assert_eq!(
            classify_dispatch_outcome(
                tokio::time::timeout(
                    Duration::ZERO,
                    std::future::pending::<
                        Result<Result<(), InputDeliveryError>, tokio::task::JoinError>,
                    >(),
                )
                .await
            ),
            (busy, true)
        );
        // join 失败(任务 panic / 取消)→ 必须隔离。
        let join_failure = tokio::task::spawn_blocking(|| -> Result<(), InputDeliveryError> {
            panic!("synthetic join failure")
        })
        .await;
        assert!(join_failure.is_err(), "构造 join 失败");
        assert_eq!(classify_dispatch_outcome(Ok(join_failure)), (busy, true));

        // 内层错误映射本身也逐条锁定(validation → 枚举 → 分类)。
        for (validation, expected) in [
            (InputValidationError::RejectedBeforeWrite, (busy, false)),
            (InputValidationError::IncompleteInput, (busy, true)),
        ] {
            assert_eq!(
                classify_delivery(Err(InputDeliveryError::from(validation))),
                expected
            );
        }
    }

    /// 2026-11-16 #187:同一条 `write_domain_busy` wire code 覆盖两种恢复
    /// 路径,可选的 `quarantine` 位是让前端说出准确文案的唯一依据。
    ///
    /// - `Some(false)`:回包时域未隔离(干净拒绝,可直接重试);
    /// - `Some(true)` :回包时域处于隔离态(需要独立人工 Ctrl+C);
    /// - `None` 不上 wire:成功回包 / 无判决点,前端退守既有保守文案。
    ///
    /// 错误码与 `high_water` 形状不变,因此旧前端不受影响。
    #[test]
    fn user_input_result_wire_carries_optional_quarantine_flag() {
        let clean = input_reply(None, USER_WRITE_DOMAIN_BUSY_CODE, Some(false));
        let value = serde_json::to_value(&clean).unwrap();
        assert_eq!(
            value["code"],
            serde_json::json!(USER_WRITE_DOMAIN_BUSY_CODE)
        );
        assert_eq!(value["quarantine"], serde_json::json!(false));
        assert!(value["high_water"].is_null());

        let isolated = input_reply(None, USER_WRITE_DOMAIN_BUSY_CODE, Some(true));
        assert_eq!(
            serde_json::to_value(&isolated).unwrap()["quarantine"],
            serde_json::json!(true)
        );

        // 成功回包不是失败判决:不得携带恢复位。
        let written = input_reply(None, INPUT_WRITTEN_CODE, None);
        let written_value = serde_json::to_value(&written).unwrap();
        assert_eq!(written_value["code"], serde_json::json!("written"));
        assert!(written_value.get("quarantine").is_none());

        // 无判决点(session_disconnected / Busy(None))同样缺席。
        let disconnected = input_reply(
            None,
            SESSION_DISCONNECTED_CODE,
            recovery_flag(SESSION_DISCONNECTED_CODE, None),
        );
        assert!(serde_json::to_value(&disconnected)
            .unwrap()
            .get("quarantine")
            .is_none());
        assert_eq!(isolation_flag(None), None);

        // 恢复位的 wire 策略表:会话断连不是恢复路径判决 —— 即使手上还有
        // 已隔离的域也不带位;busy 才报回包时真实隔离态。
        let domain = kaya_core::pty::PaneWriteDomain::new();
        domain.quarantine_user_input();
        assert_eq!(
            recovery_flag(SESSION_DISCONNECTED_CODE, Some(&domain)),
            None
        );
        assert_eq!(recovery_flag(INPUT_WRITTEN_CODE, Some(&domain)), None);
        assert_eq!(
            recovery_flag(USER_WRITE_DOMAIN_BUSY_CODE, Some(&domain)),
            Some(true)
        );
        assert_eq!(recovery_flag(USER_WRITE_DOMAIN_BUSY_CODE, None), None);
    }

    /// #184 复审:目标分类平台无关表驱动(此前只有 Unix 集成测试覆盖)。
    /// 四分支 + **idle 优先**:不满足 idle 时不读身份,也不把
    /// 「换实例」误判成干净拒绝。
    #[test]
    fn registered_input_target_classification_is_table_driven() {
        for (shell_idle, current, expected, note) in [
            (true, Some("shell:1"), Ok(()), "同实例 + idle"),
            (
                true,
                Some("shell:2"),
                Err(InputValidationError::RejectedBeforeWrite),
                "换实例 + idle = 干净拒绝(不隔离)",
            ),
            (
                true,
                None,
                Err(InputValidationError::IncompleteInput),
                "未知身份 + idle = 保守拒绝",
            ),
            (
                false,
                Some("shell:2"),
                Err(InputValidationError::IncompleteInput),
                "换实例但非 idle:idle 优先于实例比较",
            ),
            (
                false,
                Some("shell:1"),
                Err(InputValidationError::IncompleteInput),
                "同实例但非 idle",
            ),
        ] {
            assert_eq!(
                check_registered_input_target(
                    "shell:1",
                    || current
                        .map(str::to_owned)
                        .ok_or(InputValidationError::IncompleteInput),
                    shell_idle
                ),
                expected,
                "{note}"
            );
        }
        // idle 不满足时不得再读身份(省掉一次前台探测,也避免把
        // 不稳定采样当成「换实例」)。
        let mut probes = 0;
        assert_eq!(
            check_registered_input_target(
                "shell:1",
                || {
                    probes += 1;
                    Ok("shell:2".into())
                },
                false
            ),
            Err(InputValidationError::IncompleteInput)
        );
        assert_eq!(probes, 0, "非 idle 时不得读取前台身份");
    }

    #[test]
    fn queued_text_and_cancel_revalidate_foreground_change_does_not_quarantine() {
        for recovery in [false, true] {
            let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
            let sink = Arc::new(Mutex::new(Vec::new()));
            let writer: kaya_core::pty::session::SharedWriter =
                Arc::new(Mutex::new(Box::new(Recorder(sink.clone()))));
            let ticket = domain.enqueue_user(1, recovery).unwrap();
            let result = deliver_user_input(
                ticket,
                "1:1",
                &writer,
                if recovery { b"\x03" } else { b"\r" },
                Instant::now() + Duration::from_secs(1),
                || validate_user_input_target(true, true, "1:1", Some("1:2")),
            );
            assert_eq!(result.unwrap_err(), InputDeliveryError::RejectedBeforeWrite);
            assert!(sink.lock().is_empty());

            let retry = domain.enqueue_user(1, false).unwrap();
            deliver_user_input(
                retry,
                "1:1",
                &writer,
                b"ok\r",
                Instant::now() + Duration::from_secs(1),
                || Ok(()),
            )
            .unwrap();
            assert_eq!(&*sink.lock(), b"ok\r");
        }
    }

    #[test]
    fn overflow_release_enter_never_delivers_damaged_input_then_manual_cancel_recovers() {
        let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer: kaya_core::pty::session::SharedWriter =
            Arc::new(Mutex::new(Box::new(Recorder(sink.clone()))));
        let prefix_sent = domain.enqueue_user(2, false).unwrap();
        deliver_user_input(
            prefix_sent,
            "1:1",
            &writer,
            b"ec",
            Instant::now() + Duration::from_secs(1),
            || Ok(()),
        )
        .unwrap();
        let lease = domain.acquire().unwrap();
        let mut prefix = domain
            .enqueue_user(kaya_core::pty::pane_writer::USER_QUEUE_MAX_BYTES, false)
            .unwrap();
        assert!(domain.enqueue_user(1, false).is_err());
        drop(lease);
        assert!(prefix
            .acquire_until(Instant::now() + Duration::from_secs(1))
            .is_err());
        drop(prefix);
        assert!(domain.enqueue_user(1, false).is_err()); // subsequent Enter
        let cancel = domain.enqueue_user(1, true).unwrap();
        deliver_user_input(
            cancel,
            "1:1",
            &writer,
            b"\x03",
            Instant::now() + Duration::from_secs(1),
            || Ok(()),
        )
        .unwrap();
        let retry = domain.enqueue_user(3, false).unwrap();
        deliver_user_input(
            retry,
            "1:1",
            &writer,
            b"ok\r",
            Instant::now() + Duration::from_secs(1),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(&*sink.lock(), b"ec\x03ok\r");
    }
}

#[cfg(test)]
mod resume_idle_tests {
    use super::*;
    use tauri::Manager;

    fn process_row_named(
        pid: i32,
        ppid: i32,
        command: &str,
    ) -> kaya_core::agents::running::ProcRow {
        kaya_core::agents::running::ProcRow {
            pid,
            ppid,
            tokens: vec![command.into()],
            shim_tokens: Vec::new(),
            script_segments: Vec::new(),
            native_command: None,
        }
    }

    fn process_row(pid: i32, ppid: i32) -> kaya_core::agents::running::ProcRow {
        process_row_named(pid, ppid, "pwsh")
    }

    #[test]
    fn shell_idle_args_use_snake_case() {
        let args: ShellInputIdleArgs = serde_json::from_value(serde_json::json!({
            "tab_id": "pane-1",
            "session_id": "session-1"
        }))
        .unwrap();
        assert_eq!(args.tab_id, "pane-1");
        assert_eq!(args.session_id, "session-1");
    }

    #[tokio::test]
    async fn unknown_session_is_not_idle() {
        let app = tauri::test::mock_app();
        app.manage(PtyState::default());
        let idle = shell_input_idle(
            app.state(),
            ShellInputIdleArgs {
                tab_id: "pane-1".into(),
                session_id: "missing".into(),
            },
        )
        .await
        .unwrap();
        assert!(!idle);
    }

    #[test]
    fn windows_idle_requires_root_and_no_descendants() {
        assert!(shell_subtree_idle(
            100,
            &[process_row(100, 1), process_row(200, 1)]
        ));
        assert!(!shell_subtree_idle(
            100,
            &[process_row(100, 1), process_row(200, 100)]
        ));
        assert!(!shell_subtree_idle(100, &[process_row(200, 1)]));
        assert!(!shell_subtree_idle(
            100,
            &[
                process_row(100, 1),
                process_row(200, 100),
                process_row(300, 200),
                process_row(400, 300),
            ]
        ));
        assert!(shell_subtree_idle(
            100,
            &[
                process_row(100, 1),
                process_row(200, 300),
                process_row(300, 200),
            ]
        ));
        assert!(!shell_subtree_idle(
            100,
            &[process_row_named(100, 1, "sleep")]
        ));
    }

    #[test]
    fn required_idle_is_checked_inside_registered_input_delivery() {
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let sink = Arc::new(Mutex::new(std::io::Cursor::<Vec<u8>>::new(Vec::new())));
        let writer: kaya_core::pty::session::SharedWriter =
            Arc::new(Mutex::new(Box::new(std::io::Cursor::new(Vec::new()))));
        let ticket = domain.enqueue_user(4, false).unwrap();
        let expected = ticket.input_target(Some(Some("shell:1".into()))).unwrap();
        let mut shell_checks = 0;
        let result = deliver_registered_input(
            ticket,
            &writer,
            b"vim\r",
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            &expected,
            None,
            None,
            |_| Ok(expected.clone()),
            || {
                shell_checks += 1;
                shell_checks == 1
            },
            false,
        );
        assert!(result.is_err());
        assert_eq!(shell_checks, 2);
        assert!(sink.lock().get_ref().is_empty());
    }

    struct InputRecorder(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for InputRecorder {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn resume_input_rechecks_idle_after_cancelling_pending_line() {
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer: kaya_core::pty::session::SharedWriter =
            Arc::new(Mutex::new(Box::new(InputRecorder(sink.clone()))));
        let ticket = domain.enqueue_user(7, false).unwrap();
        let expected = ticket.input_target(Some(Some("shell:1".into()))).unwrap();
        let mut shell_checks = 0;
        let result = deliver_registered_input(
            ticket,
            &writer,
            b"resume\r",
            std::time::Instant::now() + std::time::Duration::from_secs(2),
            &expected,
            None,
            None,
            |_| Ok(expected.clone()),
            || {
                shell_checks += 1;
                shell_checks != 3
            },
            true,
        );
        assert!(result.is_err());
        assert_eq!(shell_checks, 3);
        assert_eq!(&*sink.lock(), b"\x03");
    }

    struct FailingInputRecorder(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for FailingInputRecorder {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Err(std::io::Error::other("synthetic resume cancel failure"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn resume_cancel_write_failure_never_delivers_command() {
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let writer: kaya_core::pty::session::SharedWriter =
            Arc::new(Mutex::new(Box::new(FailingInputRecorder(attempts.clone()))));
        let ticket = domain.enqueue_user(7, false).unwrap();
        let expected = ticket.input_target(Some(Some("shell:1".into()))).unwrap();
        let mut shell_checks = 0;
        let result = deliver_registered_input(
            ticket,
            &writer,
            b"resume\r",
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            &expected,
            None,
            None,
            |_| Ok(expected.clone()),
            || {
                shell_checks += 1;
                true
            },
            true,
        );
        assert!(result.is_err());
        assert_eq!(shell_checks, 2);
        assert_eq!(&*attempts.lock(), b"\x03");
    }

    #[cfg(any(unix, windows))]
    struct RealShell {
        app: tauri::App<tauri::test::MockRuntime>,
        output: Arc<Mutex<Vec<u8>>>,
        identity: Arc<Mutex<Option<String>>>,
        reader: Option<std::thread::JoinHandle<()>>,
        reader_done: Option<std::sync::mpsc::Receiver<()>>,
        _cwd: tempfile::TempDir,
    }

    #[cfg(any(unix, windows))]
    impl Drop for RealShell {
        fn drop(&mut self) {
            let state = self.app.state::<PtyState>();
            let entries: Vec<_> = state.sessions.lock().drain(..).collect();
            for entry in entries {
                entry.session.alive.store(false, Ordering::SeqCst);
                if let Some(tab_id) = entry.tab_id.as_deref() {
                    state.terminal_writers.remove(tab_id);
                }
                #[cfg(unix)]
                if let Some(fg_pgrp) = kaya_core::pty::dup_master_fd(entry.session.master.as_ref())
                    .and_then(|fd| {
                        use std::os::fd::AsRawFd;
                        let pgrp = unsafe { libc::tcgetpgrp(fd.as_fd().as_raw_fd()) };
                        (pgrp > 0).then_some(pgrp)
                    })
                {
                    unsafe {
                        libc::kill(-fg_pgrp, libc::SIGKILL);
                    }
                }
                if let Some(mut child) = entry.child.lock().take() {
                    #[cfg(unix)]
                    let pid = child
                        .process_id()
                        .and_then(|p| i32::try_from(p).ok())
                        .filter(|p| *p > 0);
                    let _ = child.kill();
                    #[cfg(unix)]
                    if let Some(pid) = pid {
                        unsafe {
                            libc::kill(-pid, libc::SIGKILL);
                        }
                    }
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while matches!(child.try_wait(), Ok(None))
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
                drop(entry);
            }
            state.terminal_writers.remove("real-shell-tab");
            if let (Some(reader), Some(done_rx)) = (self.reader.take(), self.reader_done.take()) {
                let _ = done_rx.recv_timeout(std::time::Duration::from_secs(5));
                if reader.is_finished() {
                    let _ = reader.join();
                }
            }
        }
    }

    #[cfg(any(unix, windows))]
    fn spawn_real_shell(session_id: &str) -> RealShell {
        spawn_real_shell_with_catalog(session_id, None)
    }

    #[cfg(any(unix, windows))]
    fn spawn_real_shell_with_catalog(
        session_id: &str,
        catalog_override: Option<kaya_core::agents::catalog::Catalog>,
    ) -> RealShell {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let cwd = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        #[cfg(unix)]
        {
            command.arg("-i");
            command.env("ENV", "/dev/null");
            command.env("PS1", "$ ");
        }
        #[cfg(windows)]
        let mut command = portable_pty::CommandBuilder::new("powershell.exe");
        #[cfg(windows)]
        command.args(["-NoExit", "-NoLogo", "-NoProfile"]);
        // 显式指定由 RealShell 持有的独立目录，避免 portable-pty 回退到
        // 进程级 $HOME 而与并发修改 HOME 的测试（如 hosted_tauri_test）发生
        // 临时目录被提前删除的竞态导致 canonicalize 返回 ENOENT。
        command.cwd(cwd.path());
        command.env("TERM", "xterm");
        let child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let master = pair.master;
        let writer = Arc::new(Mutex::new(master.take_writer().unwrap()));
        let mut reader = master.try_clone_reader().unwrap();
        let reader_writer = writer.clone();
        let output = Arc::new(Mutex::new(Vec::new()));
        let reader_output = output.clone();
        let (reader_done_tx, reader_done_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let reader_handle = std::thread::spawn(move || {
            struct DoneGuard(std::sync::mpsc::SyncSender<()>);
            impl Drop for DoneGuard {
                fn drop(&mut self) {
                    let _ = self.0.try_send(());
                }
            }
            let _done = DoneGuard(reader_done_tx);
            let mut buffer = [0; 4096];
            let mut query = Vec::with_capacity(4);
            loop {
                match std::io::Read::read(&mut reader, &mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let mut output = reader_output.lock();
                        output.extend_from_slice(&buffer[..count]);
                        let overflow = output.len().saturating_sub(64 * 1024);
                        if overflow > 0 {
                            output.drain(..overflow);
                        }
                        drop(output);
                        for byte in &buffer[..count] {
                            query.push(*byte);
                            if query.ends_with(b"\x1b[6n") {
                                let mut writer = reader_writer.lock();
                                if std::io::Write::write_all(&mut *writer, b"\x1b[1;1R")
                                    .and_then(|_| std::io::Write::flush(&mut *writer))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            if query.len() == 4 {
                                query.remove(0);
                            }
                        }
                    }
                }
            }
        });
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let identity = Arc::new(Mutex::new(None));
        let state = PtyState {
            input_probe_override: Some({
                let identity = identity.clone();
                Arc::new(move |_| identity.lock().clone())
            }),
            catalog_override,
            ..Default::default()
        };
        let entry = PtyEntry {
            launch: None,
            agy_display: Default::default(),
            session: PtySession {
                id: session_id.into(),
                master,
                writer,
                alive: Arc::new(AtomicBool::new(true)),
            },
            tab_id: Some("real-shell-tab".into()),
            scrollback_enabled: Arc::new(AtomicBool::new(false)),
            child: Mutex::new(Some(child)),
            zdotdir: Mutex::new(None),
            domain,
            hosted_shell_pid: None,
            hosted_pane_id: None,
            #[cfg(unix)]
            hosted_fg_fd: None,
        };
        let writer_entry = make_writer_entry(&entry).unwrap();
        state
            .terminal_writers
            .insert("real-shell-tab".into(), writer_entry);
        state.sessions.lock().push(entry);
        let app = tauri::test::mock_app();
        app.manage(state);
        RealShell {
            app,
            output,
            identity,
            reader: Some(reader_handle),
            reader_done: Some(reader_done_rx),
            _cwd: cwd,
        }
    }

    #[cfg(any(unix, windows))]
    fn wait_for_shell_idle(receipt: &InputReceipt, expected: bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if shell_is_idle(
                &receipt.fd,
                receipt.shell_pid,
                &kaya_core::llm::driving_roster::ps_snapshot(),
            ) == expected
            {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[cfg(any(unix, windows))]
    fn write_to_real_shell(receipt: &InputReceipt, command: &[u8]) {
        use std::io::Write as _;
        let mut writer = receipt.writer.lock();
        writer.write_all(command).unwrap();
        writer.flush().unwrap();
    }

    #[cfg(any(unix, windows))]
    fn wait_for_real_shell_output(shell: &RealShell, marker: &[u8]) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if shell
                .output
                .lock()
                .windows(marker.len())
                .any(|window| window == marker)
            {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[cfg(all(feature = "isolated-test", any(unix, windows)))]
    #[test]
    fn isolated_observation_identity_reasons_keep_option_semantics() {
        let shell = spawn_real_shell("diagnostic-session");
        let pty = shell.app.state::<PtyState>();
        assert_eq!(
            pty.observation_identity_checked("missing"),
            Err(PtyObservationMissing::SessionMissing)
        );
        assert_eq!(
            pty.observation_identity_checked("real-shell-tab").ok(),
            pty.observation_identity("real-shell-tab")
        );
        assert_eq!(
            pty.try_observation_identity("real-shell-tab"),
            pty.observation_identity("real-shell-tab")
        );
        {
            let _held = pty.sessions.lock();
            assert!(pty.try_observation_identity("real-shell-tab").is_none());
        }
        pty.terminal_writers.with_locked_inner_for_test(|| {
            assert!(pty.try_observation_identity("real-shell-tab").is_none());
            assert_eq!(
                pty.observation_identity_checked("real-shell-tab"),
                Err(PtyObservationMissing::StoreUnavailable)
            );
            assert!(pty.observation_identity("real-shell-tab").is_none());
        });
        let alive = pty.sessions.lock()[0].session.alive.clone();
        alive.store(false, Ordering::SeqCst);
        assert_eq!(
            pty.observation_identity_checked("real-shell-tab"),
            Err(PtyObservationMissing::SessionDead)
        );
        assert!(pty.observation_identity("real-shell-tab").is_none());
        assert!(pty.try_observation_identity("real-shell-tab").is_none());
        alive.store(true, Ordering::SeqCst);
        pty.terminal_writers.remove("real-shell-tab");
        assert_eq!(
            pty.observation_identity_checked("real-shell-tab"),
            Err(PtyObservationMissing::StoreDifferent)
        );
        assert!(pty.observation_identity("real-shell-tab").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn real_pty_close_between_production_sample_and_publish_rejects_old_anchor() {
        use crate::agent_observation_commands::{feed::SampleOutcome, AgentObservationState};
        use kaya_core::agents::{
            catalog::load_catalog_from,
            observation::screen::InputState,
            state_projection::ScreenActivity,
            state_registry::{self, AgentRunState, ScreenObservationUpdate},
        };
        use kaya_core::pty::interaction_watch::ScreenObservation;

        let shell = spawn_real_shell("observation-sample-old");
        let pty = shell.app.state::<PtyState>();
        let receipt = input_receipt(pty.inner(), "observation-sample-old").unwrap();
        assert!(wait_for_shell_idle(&receipt, true));
        let identity = kaya_core::agents::instance::foreground_instance_for_fd(&receipt.fd)
            .filter(|identity| identity.started_at != 0)
            .expect("real foreground identity");
        let generation = identity.generation();
        let writer = pty.observation_identity("real-shell-tab").unwrap();
        let registry = state_registry::new_agent_state_registry();
        state_registry::seed(
            &registry,
            "real-shell-tab",
            "codex",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        state_registry::reconcile_observed_instance(
            &registry,
            "real-shell-tab",
            "codex",
            Some(&generation),
        );
        state_registry::replace_screen_observations(
            &registry,
            [(
                "real-shell-tab".into(),
                ScreenObservationUpdate {
                    agent_id: "codex".into(),
                    instance_generation: Some(generation),
                    writer_epoch: Some(writer.writer_registration),
                    observation: ScreenObservation {
                        activity: ScreenActivity::Active,
                        input_state: InputState::Unknown,
                        captured_at: std::time::Instant::now(),
                        frame_fingerprint: "real-pty-frame".into(),
                        resize_generation: 0,
                    },
                },
            )]
            .into(),
        );
        let observation =
            AgentObservationState::with_root(std::path::PathBuf::new(), &pty.terminal_writers);
        observation.start("device".into(), pty.terminal_writers.clone(), registry);
        let feed = observation.observation_feed();
        pty.attach_observation_feed(feed.clone());
        let catalog = load_catalog_from(None);
        let outcome = feed.sample_with(|| {
            let candidate = observation.sample_for_feed(pty.inner(), &catalog);
            let anchored = candidate.instances[0]
                .anchor
                .as_ref()
                .expect("current PTY anchor");
            assert_eq!(anchored.pty.session_id, "observation-sample-old");
            tauri::async_runtime::block_on(close_shell_session(
                shell.app.state::<PtyState>(),
                "observation-sample-old".into(),
            ))
            .unwrap();
            candidate
        });
        assert_eq!(outcome, SampleOutcome::Stale);
        assert!(!feed.snapshot().value.initialized);
        let after = observation.sample_for_feed(pty.inner(), &catalog);
        assert!(after.instances[0].anchor.is_none());
        assert!(after.instances[0].projection.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn agy_resume_requires_the_real_shell_directory_and_refuses_legacy_unbound_resume() {
        let session = "agy-resume-directory";
        let state = spawn_real_shell(session);
        let receipt = input_receipt(state.app.state::<PtyState>().inner(), session).unwrap();
        assert!(wait_for_shell_idle(&receipt, true));
        *state.identity.lock() = fast_input_identity(&receipt.fd);
        write_to_real_shell(
            &receipt,
            b"agy() { echo AGY_\"TEST_RAN\"; }; echo AGY_\"TEST_READY\"\r",
        );
        assert!(wait_for_real_shell_output(&state, b"AGY_TEST_READY"));
        let other = tempfile::tempdir().unwrap();
        let shell_cwd = kaya_core::agents::instance::process_cwd(
            kaya_core::agents::instance::foreground_instance_for_fd(&receipt.fd).unwrap(),
        )
        .unwrap();
        for (sequence, cwd, expected) in [
            (
                "0",
                Some(other.path().to_str().unwrap()),
                "write_domain_busy",
            ),
            ("1", None, "write_domain_busy"),
            ("2", Some(shell_cwd.as_str()), "written"),
        ] {
            let (tx, rx) = std::sync::mpsc::channel();
            let completion = tauri::ipc::Channel::new(move |body| {
                let tauri::ipc::InvokeResponseBody::Json(body) = body else {
                    panic!("fixed JSON reply required")
                };
                let value: serde_json::Value = serde_json::from_str(&body).unwrap();
                tx.send(value).unwrap();
                Ok(())
            });
            let mut args = serde_json::json!({
                "session_id": session,
                "data": "agy -c\r",
                "input_sequence": sequence,
                "require_shell_idle": true,
            });
            if let Some(cwd) = cwd {
                args["agy_resume_cwd"] = cwd.into();
            }
            write_to_shell(
                state.app.state::<PtyState>(),
                serde_json::from_value(args).unwrap(),
                completion,
            );
            let reply = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            assert_eq!(reply["code"], expected);
            if expected == "write_domain_busy" {
                assert_eq!(reply["quarantine"], false);
            }
        }
        assert!(wait_for_real_shell_output(&state, b"AGY_TEST_RAN"));
    }

    #[test]
    fn agy_resume_writes_only_while_both_directory_checks_pass() {
        for (eligible_before_clear, eligible_after_clear, expected_bytes, quarantine) in [
            (true, true, b"\x03agy -c\r".as_slice(), false),
            (false, true, b"".as_slice(), false),
            (true, false, b"\x03".as_slice(), true),
        ] {
            let domain = kaya_core::pty::PaneWriteDomain::new();
            let sink = Arc::new(Mutex::new(Vec::new()));
            let writer: kaya_core::pty::session::SharedWriter =
                Arc::new(Mutex::new(Box::new(InputRecorder(sink.clone()))));
            let callback_writer = writer.clone();
            let ticket = domain.enqueue_user(7, false).unwrap();
            let expected = ticket.input_target(Some(Some("shell:1".into()))).unwrap();
            let checks = AtomicBool::new(false);
            let result = deliver_agy_resume(
                ticket,
                &writer,
                b"agy -c\r",
                std::time::Instant::now() + std::time::Duration::from_secs(2),
                &expected,
                None,
                move || {
                    assert!(callback_writer.try_lock().is_none());
                    if checks.swap(true, Ordering::SeqCst) {
                        eligible_after_clear
                    } else {
                        eligible_before_clear
                    }
                },
            );
            assert_eq!(
                result.is_ok(),
                eligible_before_clear && eligible_after_clear
            );
            assert_eq!(&*sink.lock(), expected_bytes);
            assert_eq!(domain.is_quarantined(), quarantine);
        }
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn resume_does_not_execute_unsubmitted_shell_input() {
        let state = spawn_real_shell("real-resume-draft");
        let receipt =
            input_receipt(state.app.state::<PtyState>().inner(), "real-resume-draft").unwrap();
        assert!(wait_for_shell_idle(&receipt, true));
        let identity = {
            #[cfg(unix)]
            {
                fast_input_identity(&receipt.fd).unwrap()
            }
            #[cfg(windows)]
            {
                kaya_core::agents::instance::input_instance_for_fd(
                    &receipt.fd,
                    &kaya_core::agents::catalog::load_catalog_from(None),
                )
                .unwrap()
                .generation()
            }
        };
        let observation_epoch = receipt.domain.begin_input_observation();
        receipt
            .domain
            .publish_input_observation(observation_epoch, Some(identity.clone()));
        *state.identity.lock() = Some(identity);
        write_to_real_shell(&receipt, b"echo DRAFT_\"SHOULD_NOT_RUN\"");
        assert!(wait_for_real_shell_output(
            &state,
            b"DRAFT_\"SHOULD_NOT_RUN\""
        ));
        let (tx, rx) = std::sync::mpsc::channel();
        let completion = tauri::ipc::Channel::new(move |body| {
            let tauri::ipc::InvokeResponseBody::Json(body) = body else {
                panic!("fixed JSON reply required")
            };
            let value: serde_json::Value = serde_json::from_str(&body).unwrap();
            tx.send(value["code"].as_str().unwrap().to_string())
                .unwrap();
            Ok(())
        });
        write_to_shell(
            state.app.state::<PtyState>(),
            WriteToShellArgs {
                launch: None,
                agy_query: None,
                terminal_report: false,
                session_id: "real-resume-draft".into(),
                data: "echo RESUME_\"OK\"\r".into(),
                manual_cancel: false,
                input_sequence: "0".into(),
                require_shell_idle: true,
                agy_resume_cwd: None,
                input_source: None,
                raw_paste: false,
                paste_chunk: None,
            },
            completion,
        );
        let code =
            tokio::task::spawn_blocking(move || rx.recv_timeout(std::time::Duration::from_secs(5)))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(code, "written");
        assert!(wait_for_real_shell_output(&state, b"RESUME_OK"));
        assert!(!state
            .output
            .lock()
            .windows(b"DRAFT_SHOULD_NOT_RUN".len())
            .any(|window| window == b"DRAFT_SHOULD_NOT_RUN"));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn real_pty_tracks_external_foreground_process() {
        let state = spawn_real_shell("real-idle");
        let receipt = input_receipt(state.app.state::<PtyState>().inner(), "real-idle").unwrap();
        assert!(wait_for_shell_idle(&receipt, true));
        #[cfg(unix)]
        let command = b"sleep 2\r".as_slice();
        #[cfg(windows)]
        let command = b"cmd.exe /c \"ping -n 3 127.0.0.1 >nul\"\r".as_slice();
        write_to_real_shell(&receipt, command);
        assert!(wait_for_shell_idle(&receipt, false));
        assert!(wait_for_shell_idle(&receipt, true));
    }

    #[cfg(unix)]
    #[test]
    fn exec_replacing_shell_is_not_idle() {
        let state = spawn_real_shell("real-exec");
        let receipt = input_receipt(state.app.state::<PtyState>().inner(), "real-exec").unwrap();
        assert!(wait_for_shell_idle(&receipt, true));
        write_to_real_shell(&receipt, b"exec sleep 2\r");
        assert!(wait_for_shell_idle(&receipt, false));
    }

    #[cfg(unix)]
    #[test]
    fn job_control_disabled_foreground_child_is_not_idle() {
        let state = spawn_real_shell("real-no-job-control");
        let receipt =
            input_receipt(state.app.state::<PtyState>().inner(), "real-no-job-control").unwrap();
        assert!(wait_for_shell_idle(&receipt, true));
        write_to_real_shell(&receipt, b"set +m; sleep 2\r");
        assert!(wait_for_shell_idle(&receipt, false));
        assert!(wait_for_shell_idle(&receipt, true));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn overridden_agy_resume_command_uses_catalog_binary() {
        let home = tempfile::tempdir().unwrap();
        let mut overrides = kaya_core::agents::overrides::AgentOverrides::default();
        kaya_core::agents::overrides::set_commands(
            &mut overrides,
            kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID,
            vec!["my-agy".into()],
        )
        .unwrap();
        kaya_core::agents::overrides::save_overrides(home.path(), &overrides).unwrap();
        let catalog = kaya_core::agents::catalog::load_catalog_with(None, Some(home.path()));

        let ps1 = super::render_session_init_ps1_with_agy_resume(
            "d",
            "p",
            catalog.antigravity_resume_command().as_deref(),
        );
        assert!(ps1.contains("my-agy -c"));
        assert!(!ps1.contains("\n        agy -c\n"));
        assert!(
            super::render_session_init_ps1_with_agy_resume("d", "p", Some("agy; evil"))
                .contains("# agy resume disabled")
        );
        let injected_nl = super::render_session_init_ps1_with_agy_resume(
            "d",
            "p",
            Some("agy -c\nStart-Process calc"),
        );
        assert!(injected_nl.contains("# agy resume disabled"));
        assert!(!injected_nl.contains("Start-Process"));
        let normalized =
            super::render_session_init_ps1_with_agy_resume("d", "p", Some("  agy   -c  "));
        assert!(normalized.contains("\n        agy -c\n"));

        let state = spawn_real_shell_with_catalog("real-agy-override", Some(catalog));
        let receipt =
            input_receipt(state.app.state::<PtyState>().inner(), "real-agy-override").unwrap();
        assert!(wait_for_shell_idle(&receipt, true));
        let identity = fast_input_identity(&receipt.fd).unwrap();
        let epoch = receipt.domain.begin_input_observation();
        receipt
            .domain
            .publish_input_observation(epoch, Some(identity.clone()));
        *state.identity.lock() = Some(identity);

        let cwd = kaya_core::agents::instance::process_cwd(
            kaya_core::agents::instance::foreground_instance_for_fd(&receipt.fd).unwrap(),
        )
        .unwrap();

        let send = |seq: &str, data: &str| {
            let (tx, rx) = std::sync::mpsc::channel();
            let completion = tauri::ipc::Channel::new(move |body| {
                let tauri::ipc::InvokeResponseBody::Json(body) = body else {
                    panic!("fixed JSON reply required")
                };
                tx.send(serde_json::from_str::<serde_json::Value>(&body).unwrap())
                    .unwrap();
                Ok(())
            });
            write_to_shell(
                state.app.state::<PtyState>(),
                WriteToShellArgs {
                    launch: None,
                    agy_query: None,
                    terminal_report: false,
                    session_id: "real-agy-override".into(),
                    data: data.into(),
                    manual_cancel: false,
                    input_sequence: seq.into(),
                    require_shell_idle: true,
                    agy_resume_cwd: Some(cwd.clone()),
                    input_source: None,
                    raw_paste: false,
                    paste_chunk: None,
                },
                completion,
            );
            rx
        };

        // 覆盖后旧的硬编码 `agy -c\r` 必须被拒，且不得隔离写域
        let rejected = send("0", "agy -c\r")
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        assert_eq!(rejected["code"], USER_WRITE_DOMAIN_BUSY_CODE);
        assert_eq!(rejected["quarantine"], serde_json::json!(false));

        // 使用后端 catalog 覆盖的 `my-agy -c\r` 必须成功发送
        let accepted_rx = send("1", "my-agy -c\r");
        let accepted = tokio::task::spawn_blocking(move || {
            accepted_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(accepted["code"], INPUT_WRITTEN_CODE);
        assert!(wait_for_real_shell_output(&state, b"my-agy -c"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_resume_rejects_unbound_default_and_effective_commands_when_overridden_or_disabled()
    {
        let mut catalog = kaya_core::agents::catalog::load_catalog_from(None);
        catalog
            .agents
            .iter_mut()
            .find(|entry| entry.id == kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID)
            .unwrap()
            .extra_commands = vec!["my-agy".into()];
        let state = spawn_real_shell_with_catalog("real-agy-unbound-override", Some(catalog));
        let receipt = input_receipt(
            state.app.state::<PtyState>().inner(),
            "real-agy-unbound-override",
        )
        .unwrap();
        assert!(wait_for_shell_idle(&receipt, true));
        *state.identity.lock() = fast_input_identity(&receipt.fd);

        let send_unbound = |seq: &str, data: &str| {
            let (tx, rx) = std::sync::mpsc::channel();
            let completion = tauri::ipc::Channel::new(move |body| {
                let tauri::ipc::InvokeResponseBody::Json(body) = body else {
                    panic!("fixed JSON reply required")
                };
                tx.send(serde_json::from_str::<serde_json::Value>(&body).unwrap())
                    .unwrap();
                Ok(())
            });
            write_to_shell(
                state.app.state::<PtyState>(),
                WriteToShellArgs {
                    launch: None,
                    agy_query: None,
                    terminal_report: false,
                    session_id: "real-agy-unbound-override".into(),
                    data: data.into(),
                    manual_cancel: false,
                    input_sequence: seq.into(),
                    require_shell_idle: true,
                    agy_resume_cwd: None,
                    input_source: None,
                    raw_paste: false,
                    paste_chunk: None,
                },
                completion,
            );
            rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap()
        };

        // 即使 expected_agy_resume 已覆盖为 `my-agy -c\r`，未绑定目录的 `agy -c\r` 与
        // `my-agy -c\r` 都必须 fail-closed 拒绝，绝不允许退化为普通 require_shell_idle 写入。
        for (seq, cmd) in [("0", "agy -c\r"), ("1", "my-agy -c\r"), ("2", "agy -c\n")] {
            let reply = send_unbound(seq, cmd);
            assert_eq!(reply["code"], USER_WRITE_DOMAIN_BUSY_CODE);
            assert_eq!(reply["quarantine"], serde_json::json!(false));
        }

        // 当 override 不合法导致 expected_agy_resume == None 时，`agy -c\r` 同样必须拒绝。
        let mut disabled_catalog = kaya_core::agents::catalog::load_catalog_from(None);
        disabled_catalog
            .agents
            .iter_mut()
            .find(|entry| entry.id == kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID)
            .unwrap()
            .extra_commands = vec!["sh -c whoami".into()];
        let disabled_state =
            spawn_real_shell_with_catalog("real-agy-unbound-disabled", Some(disabled_catalog));
        let disabled_receipt = input_receipt(
            disabled_state.app.state::<PtyState>().inner(),
            "real-agy-unbound-disabled",
        )
        .unwrap();
        assert!(wait_for_shell_idle(&disabled_receipt, true));
        *disabled_state.identity.lock() = fast_input_identity(&disabled_receipt.fd);

        let (tx, rx) = std::sync::mpsc::channel();
        let completion = tauri::ipc::Channel::new(move |body| {
            let tauri::ipc::InvokeResponseBody::Json(body) = body else {
                panic!("fixed JSON reply required")
            };
            tx.send(serde_json::from_str::<serde_json::Value>(&body).unwrap())
                .unwrap();
            Ok(())
        });
        write_to_shell(
            disabled_state.app.state::<PtyState>(),
            WriteToShellArgs {
                launch: None,
                agy_query: None,
                terminal_report: false,
                session_id: "real-agy-unbound-disabled".into(),
                data: "agy -c\r".into(),
                manual_cancel: false,
                input_sequence: "0".into(),
                require_shell_idle: true,
                agy_resume_cwd: None,
                input_source: None,
                raw_paste: false,
                paste_chunk: None,
            },
            completion,
        );
        let disabled_reply = rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        assert_eq!(disabled_reply["code"], USER_WRITE_DOMAIN_BUSY_CODE);
        assert_eq!(disabled_reply["quarantine"], serde_json::json!(false));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_resume_rejects_when_baked_windows_command_drifts_from_expected() {
        let mut catalog = kaya_core::agents::catalog::load_catalog_from(None);
        catalog
            .agents
            .iter_mut()
            .find(|entry| entry.id == kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID)
            .unwrap()
            .extra_commands = vec!["my-agy".into()];
        let state = spawn_real_shell_with_catalog("real-agy-baked-drift", Some(catalog));
        {
            let pty_state = state.app.state::<PtyState>();
            pty_state
                .enforce_baked_agy_resume_for_test
                .store(true, Ordering::SeqCst);
            // 模拟建 tab 时固化进 init.ps1 的旧命令 `agy -c\r`，与当前 catalog 的 `my-agy -c\r` 不一致。
            pty_state
                .baked_agy_resume_commands
                .lock()
                .insert("real-agy-baked-drift".into(), Some("agy -c\r".into()));
        }
        let receipt = input_receipt(
            state.app.state::<PtyState>().inner(),
            "real-agy-baked-drift",
        )
        .unwrap();
        assert!(wait_for_shell_idle(&receipt, true));
        *state.identity.lock() = fast_input_identity(&receipt.fd);
        let cwd = kaya_core::agents::instance::process_cwd(
            kaya_core::agents::instance::foreground_instance_for_fd(&receipt.fd).unwrap(),
        )
        .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let completion = tauri::ipc::Channel::new(move |body| {
            let tauri::ipc::InvokeResponseBody::Json(body) = body else {
                panic!("fixed JSON reply required")
            };
            tx.send(serde_json::from_str::<serde_json::Value>(&body).unwrap())
                .unwrap();
            Ok(())
        });
        write_to_shell(
            state.app.state::<PtyState>(),
            WriteToShellArgs {
                launch: None,
                agy_query: None,
                terminal_report: false,
                session_id: "real-agy-baked-drift".into(),
                data: "my-agy -c\r".into(),
                manual_cancel: false,
                input_sequence: "0".into(),
                require_shell_idle: true,
                agy_resume_cwd: Some(cwd),
                input_source: None,
                raw_paste: false,
                paste_chunk: None,
            },
            completion,
        );
        let reply = rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        assert_eq!(reply["code"], USER_WRITE_DOMAIN_BUSY_CODE);
        assert_eq!(reply["quarantine"], serde_json::json!(false));
    }
}

#[cfg(test)]
mod user_cancel_failure_test {
    use super::*;
    use std::io::Write;
    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("fake broken writer"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn manual_cancel_io_failure_keeps_quarantine() {
        let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
        assert!(domain
            .enqueue_user(kaya_core::pty::pane_writer::USER_QUEUE_MAX_BYTES + 1, false)
            .is_err());
        let ticket = domain.enqueue_user(1, true).unwrap();
        let writer: kaya_core::pty::session::SharedWriter = Arc::new(Mutex::new(Box::new(Broken)));
        assert!(deliver_user_input(
            ticket,
            "1:1",
            &writer,
            b"\x03",
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            || Ok(())
        )
        .is_err());
        assert!(domain.enqueue_user(1, false).is_err());
        assert!(domain.acquire().is_err());
    }
}

#[cfg(all(test, unix))]
#[path = "pty_tauri/input_delivery_tests.rs"]
mod input_delivery_tests;

#[cfg(test)]
mod windows_paste_tests;

// ─── Task 4 (2026-11-12, PTY startup rollback) ────────────────────────────
//
// `create_shell_session` 在 `spawn_command` 成功之后、`sessions` 注册
// 之前还有 `take_writer` / `try_clone_reader` 两个可失败点。注册前的
// 早期返回必须回滚直接子进程(kill + wait)与 per-session init 目录
// (remove_dir_all),并保留原始创建错误。这里的测试分三层:
//
// 1. 纯所有权测试(MockChild 计数):kill / wait / 目录删除各恰好一次,
//    disarm 零清理 —— 平台无关,macOS host 直接跑。
// 2. unix 集成测试(合成 shell 脚本夹具 + `startup_fault_injection`
//    测试缝):真实走 create 路径,注入两种失败,断言原始错误保留、
//    registry 无条目、直接子进程被 kill+reap、init 目录被删。
// 3. 源码 tripwire:锁 create 函数体内的接线形状(两个失败臂都回滚、
//    disarm 先于注册),守卫代码位于平台 cfg 分流之上,Windows 构建
//    同样受其约束(Windows 真机验证不在本任务,见 task-4-report)。
#[cfg(test)]
mod task_4_startup_rollback_tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tauri::Manager;

    use crate::HOME_LOCK;

    /// 串行化「会推进 `startup_rollback_observed` 计数」的用例(纯所有权
    /// 单测与注入集成测试):计数是全局的,而 cargo 同进程并行跑测试,
    /// 不持锁并行执行会让 delta 断言互相污染。
    static OBSERVED_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 与 `round_89_tests::HomeGuard` 同型的 HOME 双钉守卫(HOME +
    /// USERPROFILE 都钉到 tempdir,Drop 恢复并清理)——本模块独立
    /// 副本,避免跨模块引用私有类型。凡读 HOME 的测试必须先持
    /// `HOME_LOCK`(串行化并行测试的 HOME 变更)。
    struct HomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp = std::env::temp_dir().join(format!("kaya-t4-home-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            std::env::set_var("HOME", &tmp);
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            std::env::set_var("USERPROFILE", &tmp);
            Self {
                previous,
                previous_userprofile,
                tmp,
            }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
            let _ = fs::remove_dir_all(&self.tmp);
        }
    }

    /// 一次性注入夹具:置位目标 flag;Drop 时两个 flag 都清零,防
    /// panic 路径残留串扰后续测试。
    struct InjectGuard;

    impl InjectGuard {
        fn take_writer() -> Self {
            startup_fault_injection::TAKE_WRITER_FAIL.store(true, Ordering::SeqCst);
            Self
        }
        fn clone_reader() -> Self {
            startup_fault_injection::CLONE_READER_FAIL.store(true, Ordering::SeqCst);
            Self
        }
    }

    impl Drop for InjectGuard {
        fn drop(&mut self) {
            startup_fault_injection::TAKE_WRITER_FAIL.store(false, Ordering::SeqCst);
            startup_fault_injection::CLONE_READER_FAIL.store(false, Ordering::SeqCst);
        }
    }

    /// 计数 Mock:替代 portable-pty Child 参与所有权回滚,锁定
    /// 「kill / wait 各恰好一次」。无需实现 portable_pty::Child
    /// (其 Downcast 超特质需要额外依赖),实现本地 `StartupChild` 即可。
    #[derive(Debug)]
    struct MockChild {
        kills: Arc<AtomicUsize>,
        waits: Arc<AtomicUsize>,
        fail_kill: bool,
        fail_wait: bool,
    }

    impl StartupChild for MockChild {
        fn kill(&mut self) -> std::io::Result<()> {
            self.kills.fetch_add(1, Ordering::SeqCst);
            if self.fail_kill {
                Err(std::io::Error::other("mock kill failure"))
            } else {
                Ok(())
            }
        }
        fn wait(&mut self) -> std::io::Result<()> {
            self.waits.fetch_add(1, Ordering::SeqCst);
            if self.fail_wait {
                Err(std::io::Error::other("mock wait failure"))
            } else {
                Ok(())
            }
        }
    }

    fn temp_fixture_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kaya-t4-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // ── 纯所有权测试(平台无关,macOS host 直跑) ──────────────────────

    #[test]
    fn rollback_kills_waits_and_removes_init_dir_exactly_once() {
        let _observed = OBSERVED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let kills = Arc::new(AtomicUsize::new(0));
        let waits = Arc::new(AtomicUsize::new(0));
        let init_dir = temp_fixture_dir("rollback");
        fs::write(init_dir.join(".zshrc"), b"# fixture").unwrap();

        let guard = SpawnedOwnership::new(
            MockChild {
                kills: kills.clone(),
                waits: waits.clone(),
                fail_kill: false,
                fail_wait: false,
            },
            init_dir.clone(),
        );
        guard
            .rollback()
            .join()
            .expect("rollback 工作线程必须正常结束");

        assert_eq!(kills.load(Ordering::SeqCst), 1, "kill 必须恰好一次");
        assert_eq!(waits.load(Ordering::SeqCst), 1, "wait 必须恰好一次");
        assert!(!init_dir.exists(), "init 目录必须被 remove_dir_all 删除");
    }

    #[test]
    fn rollback_observes_cleanup_failures_without_panicking() {
        let _observed = OBSERVED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // kill / wait / remove_dir_all 全部失败的极端情况:每一步都只
        // 被「记录」并继续,不回 panic、不提前退出 —— 调用方手里的
        // 原始创建错误永远优先(创建路径上的断言见 unix 集成测试)。
        let kills = Arc::new(AtomicUsize::new(0));
        let waits = Arc::new(AtomicUsize::new(0));
        let init_dir = temp_fixture_dir("rollback-fail");
        fs::write(init_dir.join("init.ps1"), b"# fixture").unwrap();
        // 整个目录替换成同名普通文件:remove_dir_all 必失败。
        fs::remove_dir_all(&init_dir).unwrap();
        fs::write(&init_dir, b"i am a regular file").unwrap();

        let guard = SpawnedOwnership::new(
            MockChild {
                kills: kills.clone(),
                waits: waits.clone(),
                fail_kill: true,
                fail_wait: true,
            },
            init_dir.clone(),
        );
        guard
            .rollback()
            .join()
            .expect("清理全失败时 rollback 线程仍必须正常结束");

        assert_eq!(kills.load(Ordering::SeqCst), 1, "kill 失败也只尝试一次");
        assert_eq!(waits.load(Ordering::SeqCst), 1, "wait 失败也只尝试一次");
        assert!(init_dir.is_file(), "清理失败不得误删用户文件");
    }

    #[test]
    fn disarm_transfers_ownership_without_any_cleanup() {
        let kills = Arc::new(AtomicUsize::new(0));
        let waits = Arc::new(AtomicUsize::new(0));
        let init_dir = temp_fixture_dir("disarm");
        fs::write(init_dir.join(".zshrc"), b"# fixture").unwrap();

        let guard = SpawnedOwnership::new(
            MockChild {
                kills: kills.clone(),
                waits: waits.clone(),
                fail_kill: false,
                fail_wait: false,
            },
            init_dir.clone(),
        );
        let (child, dir) = guard.disarm();
        drop(child);

        assert_eq!(kills.load(Ordering::SeqCst), 0, "disarm 不得 kill");
        assert_eq!(waits.load(Ordering::SeqCst), 0, "disarm 不得 wait");
        assert!(
            dir.exists(),
            "disarm 不得删除 init 目录(所有权已移交 entry)"
        );
    }

    /// 接线 tripwire:守卫构造早于两处交接,两个失败臂都回滚,
    /// disarm 先于注册 push。平台无关代码位于 cfg(windows) 分流
    /// 之前,Windows 构建同样受此形状约束(真机验证不在本任务)。
    #[test]
    fn startup_rollback_wiring_tripwire() {
        let src =
            fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/pty_tauri.rs")).unwrap();
        let create_body = src
            .split("pub fn create_shell_session<")
            .nth(1)
            .and_then(|body| body.split("fn finish_new_session_identity(").next())
            .expect("create_shell_session body must be present");

        assert_eq!(
            create_body.matches("startup_ownership.rollback()").count(),
            2,
            "take_writer 与 try_clone_reader 两个失败臂都必须触发回滚"
        );
        let disarm_pos = create_body
            .find("startup_ownership.disarm()")
            .expect("注册路径必须 disarm(移交所有权)");
        let push_pos = create_body
            .find("state.sessions.lock().push(PtyEntry")
            .expect("注册 push 必须存在");
        assert!(
            disarm_pos < push_pos,
            "disarm(所有权移交)必须发生在 sessions 注册之前"
        );
        let first_inject = create_body
            .find("startup_handoff_inject(StartupHandoffStep::TakeWriter)")
            .expect("take_writer 交接必须经测试缝");
        let guard_pos = create_body
            .find("SpawnedOwnership::new(child, init_dir)")
            .expect("守卫必须在创建路径上构造");
        assert!(
            guard_pos < first_inject,
            "守卫(所有权接管)必须早于第一处交接失败点"
        );
    }

    // ── unix 集成测试:真实 create 路径 + 注入失败 ───────────────────

    /// 合成「shell」夹具:可执行 sh 脚本,文件名避开 is_bash_name /
    /// is_powershell_name 分派,走 ZDOTDIR 分支。脚本记录自身 pid 与
    /// $ZDOTDIR 后 `exec sleep 600`,使测试能确认:子进程确实 spawn
    /// 了、回滚后确实被 kill+reap、init 目录确实被删。
    #[cfg(unix)]
    struct FakeShellFixture {
        tmp: PathBuf,
        shell: PathBuf,
        pidfile: PathBuf,
    }

    #[cfg(unix)]
    fn make_fake_shell_fixture(tag: &str) -> FakeShellFixture {
        use std::os::unix::fs::PermissionsExt;
        let tmp = temp_fixture_dir(tag);
        let shell = tmp.join("kayat4shell");
        let pidfile = tmp.join("child.pid");
        // 合成「shell」:忽略 SIGHUP(trap '' 的 SIG_IGN 跨 exec 保留),
        // 使 master 句柄随创建失败关闭后子进程仍确定性地存活 —— 成功
        // 路径可观测「创建不 kill、close 才 kill」的完整生命周期(失败
        // 路径的子进程外部状态有 SIGHUP 时序竞争,由 rollback 计数与
        // init 目录扫描做确定性断言,见 assert_rollback_after_injected_failure)。
        let script = format!(
            "#!/bin/sh\ntrap '' HUP\necho $$ > \"{}\"\nexec sleep 600\n",
            pidfile.display()
        );
        fs::write(&shell, script).unwrap();
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
        FakeShellFixture {
            tmp,
            shell,
            pidfile,
        }
    }

    /// 轮询直到 pid 退出(kill(pid, None) 返回 ESRCH)。僵尸被 reap 后
    /// 同样 ESRCH,与 rollback 的 kill+wait 语义对齐。
    #[cfg(unix)]
    fn wait_for_pid_exit(pid: u32) -> bool {
        use nix::errno::Errno;
        use nix::sys::signal::kill;
        use nix::unistd::Pid;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if matches!(kill(Pid::from_raw(pid as i32), None), Err(Errno::ESRCH)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    fn poll_read_u32(path: &PathBuf) -> Option<u32> {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    }

    /// 取走本线程登记过的 per-session init 目录(精确身份,不扫描
    /// 全机 temp)。单线程跑 suite 时线程 id 会复用,所以调用方在
    /// create 前也 drain 一次。
    #[cfg(unix)]
    fn take_thread_session_init_dirs() -> Vec<PathBuf> {
        let me = std::thread::current().id();
        let mut dirs = startup_rollback_observed::INIT_DIRS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mine: Vec<PathBuf> = dirs
            .iter()
            .filter(|(thread, _)| *thread == me)
            .map(|(_, path)| path.clone())
            .collect();
        dirs.retain(|(thread, _)| *thread != me);
        mine
    }

    /// 注入失败后的统一断言:原始错误保留、registry 无条目、直接子
    /// 进程被 kill+reap、init 目录被删除。`arm` 在 HOME_LOCK 临界区内
    /// 才置位注入 flag —— 模块内测试并行跑,置位必须与 create 调用
    /// 串行化,否则兄弟用例会消费到本用例的 flag(一次性 swap 语义
    /// 只在「set→create」整体持锁时才有隔离性)。
    ///
    /// init 目录的断言走 [`record_session_init_dir`] 登记的**精确
    /// 路径**(由本线程 create 生成),不再扫描 `std::env::temp_dir()`
    /// 做集合差 —— 后者会被同机其它 kaya 进程新建的合法会话目录干扰。
    #[cfg(unix)]
    fn assert_rollback_after_injected_failure(
        tag: &str,
        expected_err_prefix: &str,
        arm: fn() -> InjectGuard,
    ) {
        let _lock = HOME_LOCK.lock();
        let _observed = OBSERVED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _inject = arm();
        let _home = HomeGuard::new();
        let kills_before = startup_rollback_observed::KILL.load(Ordering::SeqCst);
        let waits_before = startup_rollback_observed::WAIT.load(Ordering::SeqCst);
        let removes_before = startup_rollback_observed::REMOVE_DIR.load(Ordering::SeqCst);
        // 清掉本线程可能残留的登记(单线程跑 suite 时线程 id 会复用)。
        let _ = take_thread_session_init_dirs();
        let fixture = make_fake_shell_fixture(tag);
        let app = tauri::test::mock_app();
        app.manage(PtyState::default());

        let result = create_shell_session(
            app.state::<PtyState>(),
            app.handle().clone(),
            CreateSessionArgs {
                launch: None,
                shell: Some(fixture.shell.to_string_lossy().into_owned()),
                cols: Some(80),
                rows: Some(24),
                cwd: None,
                tab_id: Some("task4-tab".to_string()),
                scrollback_persistence: Some(false),
            },
        );
        // 1. 原始创建错误必须原样返回(清理即使失败也不得替换它)。
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("注入的失败必须让创建返回错误"),
        };
        assert!(
            err.contains(expected_err_prefix),
            "必须返回原始创建错误(未被清理结果替换): got {err:?}"
        );

        // 2. sessions registry 不得增加条目。
        assert!(
            app.state::<PtyState>().sessions.lock().is_empty(),
            "失败后 sessions registry 不得有条目"
        );

        // 3. 回滚计数:kill / wait / 删目录各恰好 +1(rollback 在独立
        //    工作线程,轮询至观测到;master 关闭的 SIGHUP 时序竞争使
        //    子进程外部状态观测不确定,计数是确定性证据)。
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (k, w, r) = (
                startup_rollback_observed::KILL.load(Ordering::SeqCst),
                startup_rollback_observed::WAIT.load(Ordering::SeqCst),
                startup_rollback_observed::REMOVE_DIR.load(Ordering::SeqCst),
            );
            if k >= kills_before + 1 && w >= waits_before + 1 && r >= removes_before + 1 {
                break;
            }
            if Instant::now() >= deadline {
                panic!(
                    "回滚步骤必须各执行一次: kill {}→{} wait {}→{} remove_dir {}→{}",
                    kills_before, k, waits_before, w, removes_before, r
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        // 4. init 目录不得泄漏:只看本次 create 登记的精确路径
        //    (REMOVE_DIR 计数已在 remove_dir_all 返回后 +1,因此这里
        //    不需要轮询吸收并发创建)。
        let created = take_thread_session_init_dirs();
        assert_eq!(
            created.len(),
            1,
            "注入用例必须恰好登记一个 per-session init 目录: {created:?}"
        );
        for dir in &created {
            assert!(
                !dir.exists(),
                "回滚必须删除 init 目录(残留即泄漏): {}",
                dir.display()
            );
        }

        let _ = fs::remove_dir_all(&fixture.tmp);
    }

    #[cfg(unix)]
    #[test]
    fn injected_take_writer_failure_rolls_back_direct_child_and_init_dir() {
        assert_rollback_after_injected_failure(
            "take-writer",
            "take_writer failed:",
            InjectGuard::take_writer,
        );
    }

    #[cfg(unix)]
    #[test]
    fn injected_clone_reader_failure_rolls_back_direct_child_and_init_dir() {
        assert_rollback_after_injected_failure(
            "clone-reader",
            "clone_reader failed:",
            InjectGuard::clone_reader,
        );
    }

    /// 成功创建不得触发回滚;之后的正常 close 由 close_shell_session
    /// 独家清理同一所有权,不得双重清理。
    #[cfg(unix)]
    #[test]
    fn successful_create_disarms_and_close_cleans_the_same_ownership_once() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let fixture = make_fake_shell_fixture("ok");
        let app = tauri::test::mock_app();
        app.manage(PtyState::default());

        let created = create_shell_session(
            app.state::<PtyState>(),
            app.handle().clone(),
            CreateSessionArgs {
                launch: None,
                shell: Some(fixture.shell.to_string_lossy().into_owned()),
                cols: Some(80),
                rows: Some(24),
                cwd: None,
                tab_id: Some("task4-ok".to_string()),
                scrollback_persistence: Some(false),
            },
        )
        .expect("无注入时创建必须成功");

        let state = app.state::<PtyState>();
        assert_eq!(state.sessions.lock().len(), 1);
        let init_dir = state.sessions.lock()[0]
            .zdotdir
            .lock()
            .clone()
            .expect("entry 必须持有 init 目录所有权");
        assert!(init_dir.exists(), "成功创建后 init 目录必须存在");

        // 直接子进程应活着(创建成功,无任何回滚)。
        let mut pid = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            pid = poll_read_u32(&fixture.pidfile);
            if pid.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let pid = pid.expect("合成 shell 必须已 spawn");
        assert!(!pid_has_exited(pid), "成功创建不得 kill 直接子进程");

        tauri::async_runtime::block_on(close_shell_session(
            app.state::<PtyState>(),
            created.session_id,
        ))
        .expect("close 必须成功");

        assert!(state.sessions.lock().is_empty());
        assert!(
            !init_dir.exists(),
            "close 必须清理 init 目录(同一所有权,恰好一次)"
        );
        assert!(wait_for_pid_exit(pid), "close 必须 kill+reap 直接子进程");
        assert_eq!(
            state.sessions.lock().len(),
            0,
            "close 后不得残留 registry 条目"
        );

        let _ = fs::remove_dir_all(&fixture.tmp);
    }

    /// 单次探测 pid 是否已退出(不轮询)。
    #[cfg(unix)]
    fn pid_has_exited(pid: u32) -> bool {
        use nix::errno::Errno;
        use nix::sys::signal::kill;
        use nix::unistd::Pid;
        matches!(kill(Pid::from_raw(pid as i32), None), Err(Errno::ESRCH))
    }
}

// ─── Task 6 (2026-11-12): parser credit —— wire / IPC / 生命周期锁 ─────────
//
// 锁定:① shell:output payload 的 seq/raw_bytes 以十进制字符串上 wire,
// EOF/control 缺席;② shell_output_ack / shell_output_reset 的 inner
// snake_case args 与十进制字符串校验(malformed → Err 零释放);
// ③ close_shell_session 清会话台账(信用精确归还,唤醒等待者);
// ④ malformed ACK 不释放任何信用。capabilities tripwire 由既有
// capabilities 测试锁定(本任务零 capability 变更)。
#[cfg(test)]
mod parser_credit_ipc_tests {
    use super::{shell_output_ack, shell_output_reset, PtyState, ShellOutputPayload};
    use kaya_core::pty::parser_credit::ReserveOutcome;
    use std::sync::Arc;
    use tauri::Manager;

    fn ipc_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .manage(PtyState::default())
            .invoke_handler(tauri::generate_handler![
                shell_output_ack,
                shell_output_reset
            ])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("build mock app")
    }

    fn ipc_request(cmd: &str, body: serde_json::Value) -> tauri::webview::InvokeRequest {
        tauri::webview::InvokeRequest {
            cmd: cmd.to_string(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: tauri::ipc::InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.to_string(),
        }
    }

    /// ① data 帧:seq/raw_bytes 为十进制字符串;eof 帧两字段缺席。
    #[test]
    fn payload_wire_carries_decimal_seq_and_raw_bytes_only_on_data_frames() {
        use base64::Engine as _;
        let data_payload = ShellOutputPayload {
            session_id: "s1".to_string(),
            kind: "stdout".to_string(),
            data: base64::engine::general_purpose::STANDARD.encode(b"xy"),
            seq: Some("7".to_string()),
            raw_bytes: Some("2".to_string()),
            agy_query: None,
        };
        let value = serde_json::to_value(&data_payload).expect("serialize");
        assert_eq!(value.get("seq"), Some(&serde_json::json!("7")));
        assert_eq!(value.get("raw_bytes"), Some(&serde_json::json!("2")));
        let eof_payload = ShellOutputPayload {
            session_id: "s1".to_string(),
            kind: "eof".to_string(),
            data: String::new(),
            seq: None,
            raw_bytes: None,
            agy_query: None,
        };
        let value = serde_json::to_value(&eof_payload).expect("serialize");
        assert!(
            value.get("seq").is_none() && value.get("raw_bytes").is_none(),
            "EOF/control 不得携带数据信用字段: {value}"
        );
    }

    /// ② reset:inner snake_case args;返回清账水位;未知会话幂等 Ok。
    #[test]
    fn reset_returns_watermark_and_unknown_session_is_idempotent() {
        let app = ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let body = serde_json::json!({
            "args": { "session_id": "s_ghost", "consumer_id": "c1" }
        });
        for _ in 0..2 {
            let receipt = tauri::test::get_ipc_response(
                &webview,
                ipc_request("shell_output_reset", body.clone()),
            )
            .expect("reset(未知会话)必须幂等 Ok")
            .deserialize::<serde_json::Value>()
            .expect("reset receipt JSON");
            assert_eq!(receipt["reset_watermark"], serde_json::Value::Null);
        }

        {
            let state = app.state::<PtyState>();
            state.parser_ledger.register_session("s1");
            assert_eq!(
                state.parser_ledger.reserve("s1", 10),
                ReserveOutcome::Reserved(1)
            );
            assert_eq!(
                state.parser_ledger.reserve("s1", 10),
                ReserveOutcome::Reserved(2)
            );
        }
        let receipt = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "shell_output_reset",
                serde_json::json!({
                    "args": { "session_id": "s1", "consumer_id": "c1" }
                }),
            ),
        )
        .expect("reset(已登记会话) Ok")
        .deserialize::<serde_json::Value>()
        .expect("reset receipt JSON");
        assert_eq!(receipt["reset_watermark"], serde_json::json!("2"));
        assert_eq!(
            app.state::<PtyState>()
                .parser_ledger
                .snapshot()
                .global_bytes,
            0
        );
    }

    /// ② ack:inner snake_case args;未知会话 Ok 零释放。
    #[test]
    fn ack_accepts_snake_case_and_releases_nothing_for_unknown_sessions() {
        let app = ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "shell_output_ack",
                serde_json::json!({
                    "args": {
                        "session_id": "s_ghost",
                        "consumer_id": "c1",
                        "ranges": [
                            { "start_seq": "1", "end_seq": "1", "raw_bytes": "10" }
                        ]
                    }
                }),
            ),
        );
        assert!(res.is_ok(), "ack(未知会话)必须 Ok 零释放: {res:?}");
    }

    /// ② malformed 十进制值 → Err 且零释放;错误是**固定短码**,
    /// 不回显本机调用方传入的 seq / 字节数字符串。
    #[test]
    fn ack_rejects_malformed_decimal_strings_over_ipc() {
        let app = ipc_app();
        // 播种会话(unknown session 对任何可解析值都是 Ok 零释放,
        // 无法区分形状 malformed —— 形状校验必须在已登记会话上验证)。
        {
            let state = app.state::<PtyState>();
            state.parser_ledger.register_session("s1");
            state.parser_ledger.reset("s1", "c1");
        }
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        for (bad, expected_code) in [
            (
                serde_json::json!({"start_seq":"abc","end_seq":"1","raw_bytes":"1"}),
                "ack_malformed_start_seq",
            ),
            (
                serde_json::json!({"start_seq":"1","end_seq":"1.5","raw_bytes":"1"}),
                "ack_malformed_end_seq",
            ),
            (
                serde_json::json!({"start_seq":"1","end_seq":"1","raw_bytes":""}),
                "ack_malformed_raw_bytes",
            ),
            (
                serde_json::json!({"start_seq":"-1","end_seq":"1","raw_bytes":"1"}),
                "ack_malformed_start_seq",
            ),
            // T6 fix1:start_seq=0(seq 从 1 起)必须 reject(ledger 侧
            // 结构性 malformed,零释放)。
            (
                serde_json::json!({"start_seq":"0","end_seq":"1","raw_bytes":"1"}),
                "ack_range_start_zero",
            ),
            // T6 fix1:巨大 range(wrap/panic 案例)必须 reject。
            (
                serde_json::json!({"start_seq":"0","end_seq":"18446744073709551615","raw_bytes":"1"}),
                "ack_range_start_zero",
            ),
        ] {
            let error = tauri::test::get_ipc_response(
                &webview,
                ipc_request(
                    "shell_output_ack",
                    serde_json::json!({
                        "args": {
                            "session_id": "s1",
                            "consumer_id": "c1",
                            "ranges": [bad]
                        }
                    }),
                ),
            )
            .expect_err("malformed ACK range 必须 reject(零释放)");
            let text = error.as_str().unwrap_or_default();
            assert!(
                text.contains(expected_code),
                "必须返回固定短码 {expected_code}: {text:?}"
            );
            // 零内容诊断:错误串里不得出现调用方传入的数值原样。
            for raw in ["abc", "1.5", "18446744073709551615", "-1"] {
                assert!(!text.contains(raw), "错误不得回显输入 {raw:?}: {text:?}");
            }
        }
        assert_eq!(
            app.state::<PtyState>()
                .parser_ledger
                .snapshot()
                .global_bytes,
            0,
            "全部 malformed 都必须零释放"
        );
    }

    /// ① 整单 range 条数超预算(生产 1024)→ Err 固定短码且零释放。
    /// 单 range ≤1024 帧之外,整单条数 / 总帧数也必须有闸,否则本机
    /// crafted IPC 可放大全局 Mutex 的持锁时间。
    #[test]
    fn ack_rejects_whole_batch_over_range_budget_over_ipc() {
        let app = ipc_app();
        {
            let state = app.state::<PtyState>();
            state.parser_ledger.register_session("s1");
            state.parser_ledger.reset("s1", "c1");
            assert_eq!(
                state.parser_ledger.reserve("s1", 4),
                ReserveOutcome::Reserved(1)
            );
        }
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let ranges: Vec<serde_json::Value> = (1..=1025)
            .map(|seq| {
                serde_json::json!({
                    "start_seq": seq.to_string(),
                    "end_seq": seq.to_string(),
                    "raw_bytes": "4"
                })
            })
            .collect();
        let error = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "shell_output_ack",
                serde_json::json!({
                    "args": { "session_id": "s1", "consumer_id": "c1", "ranges": ranges }
                }),
            ),
        )
        .expect_err("整单超 range 条数预算必须 reject");
        assert_eq!(error.as_str(), Some("ack_batch_too_many_ranges"));
        assert_eq!(
            app.state::<PtyState>()
                .parser_ledger
                .snapshot()
                .global_bytes,
            4,
            "超预算整单零释放"
        );
        // 正常单 range 仍然精确释放(闸不影响合法形态)。
        let ok = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "shell_output_ack",
                serde_json::json!({
                    "args": {
                        "session_id": "s1",
                        "consumer_id": "c1",
                        "ranges": [
                            { "start_seq": "1", "end_seq": "1", "raw_bytes": "4" }
                        ]
                    }
                }),
            ),
        );
        assert!(ok.is_ok(), "合法 ACK 必须放行: {ok:?}");
        assert_eq!(
            app.state::<PtyState>()
                .parser_ledger
                .snapshot()
                .global_bytes,
            0
        );
    }

    /// ③④ seeded 会话:ACK 精确释放 / 错误字节和零释放 / 旧 consumer
    /// 零释放。经 app.state 播种台账(与生产同一把 PtyState.ledger)。
    #[test]
    fn ack_semantics_against_seeded_ledger() {
        let app = ipc_app();
        let ledger = {
            let state = app.state::<PtyState>();
            state.parser_ledger.clone()
        };
        ledger.register_session("s1");
        ledger.reset("s1", "c1");
        for bytes in [10u64, 20, 5] {
            assert!(matches!(
                ledger.reserve("s1", bytes),
                ReserveOutcome::Reserved(_)
            ));
        }
        assert_eq!(ledger.snapshot().global_bytes, 35);

        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");

        // 旧 consumer:Ok 零释放。
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "shell_output_ack",
                serde_json::json!({
                    "args": {
                        "session_id": "s1",
                        "consumer_id": "c-old",
                        "ranges": [
                            { "start_seq": "1", "end_seq": "1", "raw_bytes": "10" }
                        ]
                    }
                }),
            ),
        );
        assert!(res.is_ok());
        assert_eq!(
            ledger.snapshot().global_bytes,
            35,
            "wrong consumer releases nothing"
        );

        // 错误字节和:Err 零释放。
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "shell_output_ack",
                serde_json::json!({
                    "args": {
                        "session_id": "s1",
                        "consumer_id": "c1",
                        "ranges": [
                            { "start_seq": "1", "end_seq": "2", "raw_bytes": "999" }
                        ]
                    }
                }),
            ),
        );
        assert!(res.is_err());
        assert_eq!(
            ledger.snapshot().global_bytes,
            35,
            "wrong byte sum releases nothing"
        );

        // 正确范围:精确释放。
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "shell_output_ack",
                serde_json::json!({
                    "args": {
                        "session_id": "s1",
                        "consumer_id": "c1",
                        "ranges": [
                            { "start_seq": "1", "end_seq": "2", "raw_bytes": "30" }
                        ]
                    }
                }),
            ),
        );
        assert!(res.is_ok());
        assert_eq!(ledger.snapshot().global_bytes, 5);
        assert_eq!(ledger.snapshot().sessions["s1"].outstanding_frames, 1);
    }

    /// PtyState::default 的生产台账必须是批准的**具体数值**:
    /// per session 512 KiB / 1024 帧,global 16 MiB / 16384 帧。
    /// 只查 Arc 身份 / 类型锁不住预算(常量改错不会被发现),所以从
    /// 台账快照读回预算再逐值断言。
    #[test]
    fn pty_state_default_ledger_uses_production_budgets() {
        let app = ipc_app();
        let state = app.state::<PtyState>();
        assert!(Arc::ptr_eq(
            &state.parser_ledger,
            &app.state::<PtyState>().parser_ledger
        ));
        let budgets = state.parser_ledger.snapshot().budgets;
        assert_eq!(budgets.per_session_bytes, 512 * 1024);
        assert_eq!(budgets.per_session_frames, 1024);
        assert_eq!(budgets.global_bytes, 16 * 1024 * 1024);
        assert_eq!(budgets.global_frames, 16384);
        assert_eq!(
            budgets,
            kaya_core::pty::parser_credit::CreditBudgets::PRODUCTION
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_scrollback_file_rejects_symlink_with_o_nofollow() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("victim.txt");
        std::fs::write(&target, b"original").unwrap();
        let link = dir.path().join("tab-symlink.log");
        symlink(&target, &link).unwrap();

        let err = super::open_scrollback_file(&link)
            .err()
            .expect("open_scrollback_file 必须以 O_NOFOLLOW 拒绝符号链接");
        assert!(err.contains("open("), "{err}");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"original",
            "符号链接目标不得被修改"
        );
    }
}
