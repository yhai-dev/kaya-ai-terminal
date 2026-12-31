// crates/kaya-core/src/pty/writer_store.rs
//
//! tab_id → PTY 写入句柄 + 前台进程探测 fd,供 LLM 的 terminal_write
//! 工具(P1, 2026-08-16)按 tab 寻址写入。与 history store 同模式:
//! kaya-core 定义,src-tauri 在 create_shell_session 注册、
//! close_shell_session 注销(EOF 路径由前端 closeTab 收口到同一命令,
//! 本 store 自身不感知 EOF)。不出进程、不落盘。

use std::collections::HashMap;
#[cfg(unix)]
use std::os::fd::{AsFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::session::SharedWriter;

/// 前台进程探测句柄的跨平台抽象(Windows 移植 Phase 0, 2026-08-24)。
///
/// unix:dup 自 PTY master 的 fd —— `tcgetpgrp` 查前台进程组用(终端
/// 属性,dup fd 与原 fd 结果一致)。OwnedFd 随条目 drop 自动关闭。
///
/// 非 unix(Windows):ConPTY 无 POSIX fd 可 dup,也没有前台进程组
/// 概念。句柄改为**持有该 tab 会话 shell(pwsh / powershell / git-bash)
/// 子进程的 pid**(create_shell_session 注册时从 portable-pty 的
/// Child::process_id() 取;2026-08-26 起)——agents/running.rs 用
/// 「该 shell 的进程树子树中存在白名单 CLI」近似 unix 的前台识别。
/// pid 不可得时存 None → 识别走 Unavailable,terminal_write 白名单
/// 校验 fail-closed 拒绝(识别失败 = 拒绝写入,spec §4.3 不变)。
#[cfg(unix)]
pub struct FgDetectFd {
    fd: OwnedFd,
    shell_pid: Option<u32>,
    /// 区分真实 OS PTY master fd 与测试占位 `/dev/null` fd，避免对占位 fd 执行 `ioctl(FIONREAD)`。
    #[cfg(any(test, feature = "test-helpers"))]
    is_test_dummy: bool,
}

#[cfg(unix)]
impl FgDetectFd {
    pub fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.fd.as_fd()
    }
    pub fn try_clone(&self) -> Option<Self> {
        self.fd.try_clone().ok().map(|fd| Self {
            fd,
            shell_pid: self.shell_pid,
            #[cfg(any(test, feature = "test-helpers"))]
            is_test_dummy: self.is_test_dummy,
        })
    }
    pub fn from_owned(fd: OwnedFd) -> Self {
        Self {
            fd,
            shell_pid: None,
            #[cfg(any(test, feature = "test-helpers"))]
            is_test_dummy: false,
        }
    }
    pub fn from_owned_with_shell_pid(fd: OwnedFd, shell_pid: Option<u32>) -> Self {
        Self {
            fd,
            shell_pid,
            #[cfg(any(test, feature = "test-helpers"))]
            is_test_dummy: false,
        }
    }
    pub fn shell_pid(&self) -> Option<u32> {
        self.shell_pid
    }
    /// 是否为真实 OS PTY master 句柄（而非 `for_test()` 打开的 `/dev/null` 占位 fd）。
    pub fn is_real_pty_fd(&self) -> bool {
        #[cfg(any(test, feature = "test-helpers"))]
        {
            !self.is_test_dummy
        }
        #[cfg(not(any(test, feature = "test-helpers")))]
        {
            true
        }
    }
    /// 测试构造:不碰 tcgetpgrp,/dev/null 的 fd 顶位即可。
    /// `test-helpers` feature:src-tauri 的 dev-dep 经它跨 crate
    /// 使用(#[cfg(test)] 只覆盖本 crate 测试,跨 crate 不可见)。
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn for_test() -> Self {
        Self {
            fd: std::fs::File::open("/dev/null").unwrap().into(),
            shell_pid: None,
            is_test_dummy: true,
        }
    }
}

#[cfg(not(unix))]
#[derive(Clone, Copy)]
pub struct FgDetectFd {
    shell_pid: Option<u32>,
    #[cfg(any(test, feature = "test-helpers"))]
    is_test_dummy: bool,
}

#[cfg(not(unix))]
impl FgDetectFd {
    /// 生产构造:会话 shell 子进程 pid(portable-pty Child::process_id();
    /// pid 不可得 → None,识别链 fail-closed)。
    pub fn from_shell_pid(pid: Option<u32>) -> Self {
        Self {
            shell_pid: pid,
            #[cfg(any(test, feature = "test-helpers"))]
            is_test_dummy: false,
        }
    }
    /// 子树根 pid:running.rs / driving_roster 的 Windows 识别入口。
    pub fn shell_pid(&self) -> Option<u32> {
        self.shell_pid
    }
    /// 是否为真实 OS PTY 句柄（而非 `for_test()` 构造的测试占位）。
    pub fn is_real_pty_fd(&self) -> bool {
        #[cfg(any(test, feature = "test-helpers"))]
        {
            !self.is_test_dummy
        }
        #[cfg(not(any(test, feature = "test-helpers")))]
        {
            true
        }
    }
    pub fn try_clone(&self) -> Option<Self> {
        Some(*self)
    }
    /// 测试构造:无 pid 形态(识别走 Unavailable 分支;同 unix 侧,
    /// 经 test-helpers feature 暴露给跨 crate 测试)。
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn for_test() -> Self {
        Self {
            shell_pid: None,
            is_test_dummy: true,
        }
    }
}

pub struct WriterEntry {
    pub writer: SharedWriter,
    pub alive: Arc<AtomicBool>,
    /// 前台探测句柄:unix 上是 dup 自 PTY master 的 fd,Windows 上是
    /// 会话 shell 子进程 pid(见 FgDetectFd 头注释)。
    pub fg_fd: FgDetectFd,
    /// **per-pane 写入域**(2026-10-30,Task 4 fix round 1):同一个 pane 的
    /// 所有写路径(用户终端输入 / chat 转发 / 运行时配置 / LLM
    /// terminal_write)必须拿到**同一个**域实例 —— 否则两条路径会交叉往
    /// 同一个 PTY 输入行打字(运行时配置的 picker 导航与提交之间被插进
    /// 半截命令)。
    ///
    /// 与 `src-tauri/src/pty_tauri.rs` 的 `PtyEntry.domain` 共享同一个
    /// `Arc`(会话创建时一起建)。
    pub domain: Arc<crate::pty::pane_writer::PaneWriteDomain>,
}

/// 末检 writer 身份的三态判定(见 [`TerminalWriterStore::current_writer_state`])。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentWriterState {
    /// 逐字 + 逐指针相同,且条目存活 —— 可以写。
    Current,
    /// 条目被换 / 被删 / 已死 —— 终局 fail-closed,绝不重试。
    Different,
    /// store 锁这一刻被占用,**判不出** —— 瞬态资源竞争,可有界重验;
    /// 重验拿到锁后仍按同一 ptr 比较裁决,语义一个不变。
    Contended,
}

struct WriterStoreInner {
    entries: HashMap<String, WriterEntry>,
    /// 速率窗口:tab_id → 最近一分钟内的写入时间戳。
    rate: HashMap<String, Vec<Instant>>,
    /// 授权请求去重:(tab_id, agent_id, pid) → 最近一次发授权请求的时刻。
    /// 拒绝/卡片过期没有回到 kaya-core 的回调(src-tauri 的
    /// control_grant_respond allow=false 不落任何记录),由 TTL 兜底解除;
    /// 授权落定与 tab 关闭分别走 clear_pending_grant_request / remove。
    /// 键含 agent_id(2026-10-09 review round-2 MINOR-2):批准门
    /// `is_grant_request_pending` 按完整键判定,防止「借 agent A 的
    /// pending 批准 agent B」。
    pending: HashMap<(String, String, i32), Instant>,
}

/// 同时绑定感知安装范围与耐久暂停版本，末端只读取原子计数。
#[derive(Clone, Debug)]
pub struct AutomaticWriteCheck {
    publication: Arc<std::sync::atomic::AtomicU64>,
    revision: u64,
    scope: Option<crate::agents::observation::AutomaticContinuationCheck>,
}
impl AutomaticWriteCheck {
    pub fn is_current(&self) -> bool {
        self.publication.load(std::sync::atomic::Ordering::SeqCst) == self.revision
            && self.scope.as_ref().is_none_or(|scope| scope.is_current())
    }
}

/// 与 TerminalHistoryStore 同构的共享 store。struct 封装(而非
/// Arc 别名)是为了把速率窗口与 entries 收进同一把锁。
#[derive(Clone)]
pub struct TerminalWriterStore {
    inner: Arc<Mutex<WriterStoreInner>>,
    automatic_fence: Arc<
        parking_lot::RwLock<Option<Arc<crate::agents::observation::AutomaticContinuationFence>>>,
    >,
    observation_required: Arc<parking_lot::RwLock<Result<std::collections::HashSet<String>, ()>>>,
    observation_publication: Arc<std::sync::atomic::AtomicU64>,
    observation_binding:
        Arc<parking_lot::RwLock<Option<Arc<dyn Fn(&str, &str, &str) -> bool + Send + Sync>>>>,
}

impl TerminalWriterStore {
    /// 桌面启动恢复后、开放写入口之前安装；与真实 writer 生命周期独立。
    pub fn set_automatic_continuation_fence(
        &self,
        fence: Arc<crate::agents::observation::AutomaticContinuationFence>,
    ) {
        *self.automatic_fence.write() = Some(fence);
    }

    pub fn set_observation_binding_validator(
        &self,
        validator: Arc<dyn Fn(&str, &str, &str) -> bool + Send + Sync>,
    ) {
        *self.observation_binding.write() = Some(validator);
    }

    /// 在可等待的 native 复验阶段调用，不能放到最后原子 admission 中。
    pub fn verify_observation_binding(
        &self,
        tab: &str,
        generation: &str,
        domain: &crate::pty::pane_writer::PaneWriteDomain,
        agent: &str,
    ) -> bool {
        let Some(required) = self.observation_required.try_read() else {
            return false;
        };
        let Ok(required) = required.as_ref() else {
            return false;
        };
        if !required.contains(agent) {
            return true;
        }
        let callback = self
            .observation_binding
            .try_read()
            .and_then(|value| value.clone());
        callback.is_some_and(|callback| callback(tab, generation, domain.registration_id()))
    }

    /// 同一锁覆盖 consent 读取与发布，避免不同 Agent 的并发安装回填旧快照。
    /// 读取前撤销旧票；读取失败暂拒整个 profile 的自动输入。
    pub fn refresh_observation_required_agents(
        &self,
        refresh: impl FnOnce() -> Result<Vec<String>, ()>,
    ) {
        let mut current = self.observation_required.write();
        self.observation_publication
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *current = refresh().map(|agents| agents.into_iter().collect());
        self.observation_publication
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// 感知安装/配置证据变化时原子推进发布代际：正文前、CR 前与补发前的
    /// 旧 `AutomaticWriteCheck` 全部失效；不改变「当前是否要求感知」。
    pub fn invalidate_observation_publication(&self) {
        self.observation_publication
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// 仅否决自动操作；调用方仍须完成原身份、授权、Claim 与写域检查。
    pub fn automatic_continuation_check(
        &self,
        tab_id: &str,
        generation: &str,
        domain: &crate::pty::pane_writer::PaneWriteDomain,
        agent_id: &str,
    ) -> Result<Option<AutomaticWriteCheck>, String> {
        let denied = || crate::agents::observation::AUTOMATIC_CONTINUATION_PAUSED.to_owned();
        // 代际采样必须早于 Stable 复核：验证期间可能有另一线程把绑定推进为
        // Checking 并 fetch_add；只读「验证后」的新代际会签出一张本应失效的票。
        let revision = self
            .observation_publication
            .load(std::sync::atomic::Ordering::SeqCst);
        if !self.verify_observation_binding(tab_id, generation, domain, agent_id) {
            return Err(denied());
        }
        let required = self.observation_required.try_read().ok_or_else(denied)?;
        let required = required.as_ref().map_err(|_| denied())?.contains(agent_id);
        if self
            .observation_publication
            .load(std::sync::atomic::Ordering::SeqCst)
            != revision
        {
            return Err(denied());
        }
        let fence = self.automatic_fence.try_read().ok_or_else(denied)?;
        let scope = fence
            .as_ref()
            .map(|fence| {
                fence
                    .check_for_target_required(
                        tab_id,
                        generation,
                        domain.registration_id(),
                        required,
                    )
                    .map_err(|_| denied())
            })
            .transpose()?;
        if required && scope.is_none() {
            return Err(denied());
        }
        let check = AutomaticWriteCheck {
            publication: self.observation_publication.clone(),
            revision,
            scope,
        };
        if !check.is_current() {
            return Err(denied());
        }
        Ok(Some(check))
    }
    /// 最后一次写前只复验内存身份；不等待store锁，也不dup原生fd。
    pub fn try_matches_current_writer(
        &self,
        tab_id: &str,
        domain: &Arc<crate::pty::pane_writer::PaneWriteDomain>,
        writer: &SharedWriter,
    ) -> Option<bool> {
        let current = self.inner.try_lock().ok()?;
        Some(current.entries.get(tab_id).is_some_and(|entry| {
            Arc::ptr_eq(&entry.domain, domain)
                && Arc::ptr_eq(&entry.writer, writer)
                && entry.alive.load(std::sync::atomic::Ordering::SeqCst)
        }))
    }
    pub fn matches_current_writer(
        &self,
        tab_id: &str,
        domain: &Arc<crate::pty::pane_writer::PaneWriteDomain>,
        writer: &SharedWriter,
    ) -> bool {
        self.try_matches_current_writer(tab_id, domain, writer) == Some(true)
    }

    /// 隔离验收末检：只比较当前存活写域，不等待锁或复制系统句柄。
    #[cfg(any(test, feature = "isolated-test"))]
    pub fn try_matches_domain(
        &self,
        tab_id: &str,
        domain: &Arc<crate::pty::pane_writer::PaneWriteDomain>,
    ) -> bool {
        self.inner.try_lock().ok().is_some_and(|state| {
            state.entries.get(tab_id).is_some_and(|entry| {
                Arc::ptr_eq(&entry.domain, domain)
                    && entry.alive.load(std::sync::atomic::Ordering::SeqCst)
            })
        })
    }

    /// 末检 writer 身份的**三态**判定:当前 / 确实不同 / 锁瞬时争用(未知)。
    ///
    /// store 的全局 `inner` 锁覆盖**所有** pane 的条目,一次性 `try_lock`
    /// 在全矩阵负载下会被 watcher / 别的 pane 的访问瞬时撞锁(与
    /// `frame_unavailable` 同型的资源竞争,run 205aeb32e8b9 实证:同一
    /// 写尝试内域内身份双复核全部通过、窗口内零 session create/close,
    /// 唯独这次 try_lock 没拿到锁)。「这一刻判不出」必须与「writer 已换」
    /// 分开:后者是终局 fail-closed,前者只是瞬态资源竞争,调用方可有界
    /// 重验(ptr 比较的判定语义一个不变)。
    pub fn current_writer_state(
        &self,
        tab_id: &str,
        domain: &Arc<crate::pty::pane_writer::PaneWriteDomain>,
        writer: &SharedWriter,
    ) -> CurrentWriterState {
        let Ok(current) = self.inner.try_lock() else {
            return CurrentWriterState::Contended;
        };
        match current.entries.get(tab_id) {
            Some(entry)
                if Arc::ptr_eq(&entry.domain, domain)
                    && Arc::ptr_eq(&entry.writer, writer)
                    && entry.alive.load(std::sync::atomic::Ordering::SeqCst) =>
            {
                CurrentWriterState::Current
            }
            _ => CurrentWriterState::Different,
        }
    }
    /// 测试构造：在 store 全局 `inner` 锁内执行回调（构造 writer store 锁暂忙场景）。
    /// `test-helpers` feature 让 src-tauri 的跨 crate 测试也能使用
    /// （`#[cfg(test)]` 只覆盖本 crate 测试，跨 crate 不可见）。
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn with_locked_inner_for_test<R>(&self, check: impl FnOnce() -> R) -> R {
        let _guard = self.inner.lock().unwrap();
        check()
    }
    pub fn new() -> Self {
        Self {
            automatic_fence: Default::default(),
            observation_required: Arc::new(parking_lot::RwLock::new(Ok(Default::default()))),
            observation_publication: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            observation_binding: Default::default(),
            inner: Arc::new(Mutex::new(WriterStoreInner {
                entries: HashMap::new(),
                rate: HashMap::new(),
                pending: HashMap::new(),
            })),
        }
    }
    /// src-tauri create 路径注册。
    pub fn insert(&self, tab_id: String, entry: WriterEntry) {
        if let Ok(mut g) = self.inner.lock() {
            g.entries.insert(tab_id, entry);
        }
    }
    /// close_shell_session 注销(连带清速率窗口与待决授权请求;EOF 由
    /// 前端 closeTab 收口到同一命令,这里不单独监听子进程退出)。
    pub fn remove(&self, tab_id: &str) {
        if let Ok(mut g) = self.inner.lock() {
            g.entries.remove(tab_id);
            g.rate.remove(tab_id);
            g.pending.retain(|(id, _, _), _| id != tab_id);
        }
    }
    /// 仅当当前注册的 `WriterEntry` 与给定 `(domain, writer)` 为同一实例（`Arc::ptr_eq`）时
    /// 才注销并清理其速率窗口与待决授权请求，防止旧 session 迟到关闭误删重连新会话的写入通道。
    pub fn remove_if_matches(
        &self,
        tab_id: &str,
        domain: &Arc<crate::pty::pane_writer::PaneWriteDomain>,
        writer: &SharedWriter,
    ) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        let matches = g.entries.get(tab_id).is_some_and(|entry| {
            Arc::ptr_eq(&entry.domain, domain) && Arc::ptr_eq(&entry.writer, writer)
        });
        if !matches {
            return false;
        }
        g.entries.remove(tab_id);
        g.rate.remove(tab_id);
        g.pending.retain(|(id, _, _), _| id != tab_id);
        true
    }
    /// 工具读路径:一次短锁取出写入所需句柄(writer/fd 都是 Arc/
    /// try_clone,锁内零 IO)。tab 不存在 → None。
    pub fn handles(&self, tab_id: &str) -> Option<(SharedWriter, Arc<AtomicBool>, FgDetectFd)> {
        let g = self.inner.lock().ok()?;
        let e = g.entries.get(tab_id)?;
        Some((e.writer.clone(), e.alive.clone(), e.fg_fd.try_clone()?))
    }

    /// 写入域 + 句柄(写路径用):同一个 pane 的所有写路径经它串行。
    ///
    /// tab 不存在 → None(写路径 fail-closed)。
    pub fn write_domain(
        &self,
        tab_id: &str,
    ) -> Option<(
        Arc<crate::pty::pane_writer::PaneWriteDomain>,
        SharedWriter,
        Arc<AtomicBool>,
        FgDetectFd,
    )> {
        let g = self.inner.lock().ok()?;
        let e = g.entries.get(tab_id)?;
        Some((
            e.domain.clone(),
            e.writer.clone(),
            e.alive.clone(),
            e.fg_fd.try_clone()?,
        ))
    }

    /// 只读采样锚。网格和 writer 必须仍属于同一存活 PTY，不能从同名 pane 重取身份。
    pub fn observation_writer_epoch(
        &self,
        tab_id: &str,
        grid_alive: &Arc<AtomicBool>,
    ) -> Option<String> {
        let state = self.inner.lock().ok()?;
        let entry = state.entries.get(tab_id)?;
        (Arc::ptr_eq(&entry.alive, grid_alive) && entry.alive.load(Ordering::Acquire))
            .then(|| entry.domain.registration_id().to_owned())
    }
    /// tab 清单(供 unknown-tab 错误信息)。
    pub fn tab_ids(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .inner
            .lock()
            .map(|g| g.entries.keys().cloned().collect())
            .unwrap_or_default();
        v.sort();
        v
    }
}

impl Default for TerminalWriterStore {
    fn default() -> Self {
        Self::new()
    }
}

/// unix:dup master 的 raw fd(portable-pty 0.9 `MasterPty::as_raw_fd`,
/// unix 下 Some)。dup 失败 → None(该 tab 不进 LLM 写入视野)。
/// 非 unix 侧无此函数:ConPTY 无 fd 可 dup,Windows 注册路径改为
/// 从会话 child 的 process_id 构造 FgDetectFd(src-tauri pty_tauri.rs
/// create 路径 cfg 分流,2026-08-26)。
#[cfg(unix)]
pub fn dup_master_fd(master: &dyn portable_pty::MasterPty) -> Option<FgDetectFd> {
    dup_master_fd_for_shell(master, None)
}

#[cfg(unix)]
pub fn dup_master_fd_for_shell(
    master: &dyn portable_pty::MasterPty,
    shell_pid: Option<u32>,
) -> Option<FgDetectFd> {
    let raw: RawFd = master.as_raw_fd()?;
    // SAFETY: dup 返回新 fd 或 -1;检查后用 OwnedFd 接管。
    let duped = unsafe { libc::dup(raw) };
    if duped < 0 {
        return None;
    }
    Some(FgDetectFd::from_owned_with_shell_pid(
        unsafe { OwnedFd::from_raw_fd(duped) },
        shell_pid,
    ))
}

/// 滑动窗口速率限制:同一 tab 一分钟内最多 max_per_min 次。
/// tab 不存在 → false。判定与入账同语义,但分两次锁调用——仅供
/// 「判定后必定写入」的旧调用点;terminal_write 用下面的
/// check_write_budget + record_write(失败写不烧额度)。
pub fn check_and_record_write(store: &TerminalWriterStore, tab_id: &str, max_per_min: u32) -> bool {
    if check_write_budget(store, tab_id, max_per_min) {
        record_write(store, tab_id);
        true
    } else {
        false
    }
}

/// 只判定不入账:tab 存在且最近 60 秒窗口内已记账写入 < max_per_min。
/// 失败的写入不得消耗额度(review 2026-08-17),所以预算检查与记账分离,
/// record_write 只在写入成功后调用。代价:check 与 record 分两次锁,
/// 对同一 tab 的并发已授权写入不再原子,极端并发下可能略超 max_per_min
/// ——速率限制本就是软上限,可接受。
pub fn check_write_budget(store: &TerminalWriterStore, tab_id: &str, max_per_min: u32) -> bool {
    check_write_budget_at(store, tab_id, max_per_min, Instant::now())
}

/// 与 check_write_budget 同语义,now 由调用方注入——测试用未来时刻
/// 模拟窗口过期:Windows 上 Instant 以开机为原点,冷启动机器
/// (uptime < 60s)做 Instant::now() - 60s 会下溢 panic
/// (2026-09-28 无影云电脑 CI 实测),测试不能靠「构造过去」。
fn check_write_budget_at(
    store: &TerminalWriterStore,
    tab_id: &str,
    max_per_min: u32,
    now: Instant,
) -> bool {
    let Ok(mut g) = store.inner.lock() else {
        return false;
    };
    if !g.entries.contains_key(tab_id) {
        return false;
    }
    let win = g.rate.entry(tab_id.to_string()).or_default();
    win.retain(|t| now.saturating_duration_since(*t) < Duration::from_secs(60));
    win.len() < max_per_min as usize
}

/// 写入成功后记一笔。tab 已被注销(写入期间关闭)→ 不记,避免给
/// 已 remove 的 tab 重建孤儿窗口。
pub fn record_write(store: &TerminalWriterStore, tab_id: &str) {
    let Ok(mut g) = store.inner.lock() else {
        return;
    };
    if !g.entries.contains_key(tab_id) {
        return;
    }
    g.rate
        .entry(tab_id.to_string())
        .or_default()
        .push(Instant::now());
}

/// 授权请求待决 TTL:拒绝/卡片过期无回调,超过此时长视为已解除,
/// 下一次未授权写入允许重新发请求。
pub const PENDING_GRANT_REQUEST_TTL: Duration = Duration::from_secs(120);

/// 授权请求去重:同 (tab_id, agent_id, pid) 已有 TTL 内未落定的请求 →
/// false(调用方不再重复发事件/记日志);否则记录此刻并返回 true。
/// 锁失败返回 true:宁可多发一次事件,不静默吞掉用户该看到的请求。
pub fn mark_grant_request_pending(
    store: &TerminalWriterStore,
    tab_id: &str,
    agent_id: &str,
    pid: i32,
) -> bool {
    mark_grant_request_pending_at(store, tab_id, agent_id, pid, Instant::now())
}

/// 与 mark_grant_request_pending 同语义,now 由调用方注入(测试用
/// 未来时刻模拟 TTL 过期,原因同 check_write_budget_at)。
fn mark_grant_request_pending_at(
    store: &TerminalWriterStore,
    tab_id: &str,
    agent_id: &str,
    pid: i32,
    now: Instant,
) -> bool {
    let Ok(mut g) = store.inner.lock() else {
        return true;
    };
    // 顺手清理超 TTL 的过期条目(2026-09-19):TTL 此前只影响去重判定,
    // 过期条目仍留在表里,长会话下 pending 表单调增长。清理不改变命运
    // —— 过期条目在下面的判定里本就视同不存在(走 `_` 分支重新 insert
    // 并返回 true),拒绝/卡片过期无回调的兜底解除语义不变。
    g.pending
        .retain(|_, t| now.saturating_duration_since(*t) < PENDING_GRANT_REQUEST_TTL);
    let key = (tab_id.to_string(), agent_id.to_string(), pid);
    match g.pending.get(&key) {
        Some(t) if now.saturating_duration_since(*t) < PENDING_GRANT_REQUEST_TTL => false,
        _ => {
            g.pending.insert(key, now);
            true
        }
    }
}

/// 判定 since 之后该 tab 是否有成功写入(2026-08-25,IM 卡片授权的
/// 延迟补回合用:识别「在途回合已自行消费授权」→ 不再补回合)。
/// 复用速率窗口的记账;窗口条目 60s 后才被惰性清理,本函数不主动清理,
/// 延迟补回合的等待上限(120s)内记录仍可读。锁失败 → false(不补,
/// grant 已在 store,用户下一条消息自然吃到,与超时的兜底一致)。
pub fn has_write_since(store: &TerminalWriterStore, tab_id: &str, since: Instant) -> bool {
    let Ok(g) = store.inner.lock() else {
        return false;
    };
    g.rate
        .get(tab_id)
        .is_some_and(|win| win.iter().any(|t| *t > since))
}

/// 授权落定(terminal_write 确认 is_granted)后清掉待决标记:
/// 之后授权被撤销时,再次未授权写入可重新发起请求。
pub fn clear_grant_request_pending(
    store: &TerminalWriterStore,
    tab_id: &str,
    agent_id: &str,
    pid: i32,
) {
    if let Ok(mut g) = store.inner.lock() {
        g.pending
            .remove(&(tab_id.to_string(), agent_id.to_string(), pid));
    }
}

/// 该 (tab_id, agent_id, pid) 是否存在授权请求待决记录(v3.0.7 安全
/// 审计 V4:`control_grant_respond` 批准门 —— IPC 命令可被 WebView 内
/// 任意 JS 直调,无 pending 直接置 grant 会让注入脚本静默拿到
/// terminal_write 授权)。
///
/// 键含 agent_id(2026-10-09 review round-2 MINOR-2):批准时必须存在
/// **同一 agent** 的待决请求 —— 否则「agent A 的卡片还挂着,注入 JS
/// 用 agent_id=B 调 control_grant_respond」即可绕过用户对 B 的授权。
///
/// 只看存在性、**不看 TTL**:用户可能在卡片上停留超过 120s TTL 才
/// 点批准,过期条目在下一次 mark 前仍留在表里,这种迟到批准是合法
/// 的;条目缺失(从未请求 / 落定后已清 / tab 已注销)才判无 pending。
/// 锁失败 → false(fail-closed,授权闸宁可误拒)。
pub fn is_grant_request_pending(
    store: &TerminalWriterStore,
    tab_id: &str,
    agent_id: &str,
    pid: i32,
) -> bool {
    store
        .inner
        .lock()
        .map(|g| {
            g.pending
                .contains_key(&(tab_id.to_string(), agent_id.to_string(), pid))
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    #[test]
    fn observation_refresh_serializes_read_and_publish_and_revokes_old_tickets() {
        let store = TerminalWriterStore::new();
        let domain = crate::pty::pane_writer::PaneWriteDomain::new();
        let old = store
            .automatic_continuation_check("tab", "1:2", &domain, "codex")
            .unwrap()
            .unwrap();
        store.refresh_observation_required_agents(|| {
            assert!(!old.is_current(), "读盘前必须撤销已有自动输入票");
            assert!(
                store.observation_required.try_write().is_none(),
                "同一锁须覆盖配置读取，不能预读后再排队发布"
            );
            assert!(!store.verify_observation_binding("tab", "1:2", &domain, "codex"));
            Ok(vec!["claude-code".into(), "codex".into()])
        });
        for agent in ["claude-code", "codex"] {
            assert!(
                store
                    .automatic_continuation_check("tab", "1:2", &domain, agent)
                    .is_err(),
                "无 Collector 时，已启用的每家 Agent 都必须拒绝自动输入"
            );
        }
        store.refresh_observation_required_agents(|| Err(()));
        assert!(store
            .automatic_continuation_check("tab", "1:2", &domain, "kimi-code")
            .is_err());
    }

    #[test]
    fn observation_publication_invalidation_revokes_body_cr_and_resend_tickets() {
        use crate::agents::observation::{
            AutomaticContinuationFence, FenceReason, InitialScopeState, ScopeIdentity,
        };
        let temp = tempfile::tempdir().unwrap();
        let store = TerminalWriterStore::new();
        let domain = crate::pty::pane_writer::PaneWriteDomain::new();
        let fence = Arc::new(AutomaticContinuationFence::load(
            temp.path().join("scopes.json"),
            "epoch",
        ));
        store.set_automatic_continuation_fence(fence.clone());
        store.set_observation_binding_validator(Arc::new(|_, _, _| true));
        store.refresh_observation_required_agents(|| Ok(vec!["codex".into()]));
        assert!(store
            .automatic_continuation_check("tab", "1:2", &domain, "codex")
            .is_err());
        fence
            .register(
                ScopeIdentity::new(
                    "d",
                    "b",
                    "i",
                    1,
                    2,
                    "tab",
                    "1:2",
                    &domain.registration_id(),
                    &domain.registration_id(),
                )
                .unwrap(),
                InitialScopeState::Open,
            )
            .unwrap();
        let ticket = store
            .automatic_continuation_check("tab", "1:2", &domain, "codex")
            .unwrap()
            .unwrap();
        assert!(ticket.is_current());
        store.invalidate_observation_publication();
        assert!(!ticket.is_current(), "正文 / CR / 补发前的旧票必须同时失效");
        // 新票在新代际签发，且不改变当前的自动写要求。
        assert!(store
            .automatic_continuation_check("tab", "1:2", &domain, "codex")
            .unwrap()
            .unwrap()
            .is_current());
        fence
            .pause(&fence.snapshots()[0].scope_id, FenceReason::NativeInterrupt)
            .unwrap();
        assert!(store
            .automatic_continuation_check("tab", "1:2", &domain, "codex")
            .is_err());
    }

    /// 发布代际的采样必须早于 Stable 复核：验证回调在内部推进 publication 时，
    /// 结果票必须已过期，不能凭「验证后」的新代际重新签出。
    #[test]
    fn publication_bumped_inside_stable_verification_cannot_mint_a_current_ticket() {
        use crate::agents::observation::{
            AutomaticContinuationFence, InitialScopeState, ScopeIdentity,
        };
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(TerminalWriterStore::new());
        let domain = crate::pty::pane_writer::PaneWriteDomain::new();
        let fence = Arc::new(AutomaticContinuationFence::load(
            temp.path().join("scopes.json"),
            "epoch",
        ));
        store.set_automatic_continuation_fence(fence.clone());
        fence
            .register(
                ScopeIdentity::new(
                    "d",
                    "b",
                    "i",
                    1,
                    2,
                    "tab",
                    "1:2",
                    &domain.registration_id(),
                    &domain.registration_id(),
                )
                .unwrap(),
                InitialScopeState::Open,
            )
            .unwrap();
        let racer = store.clone();
        store.set_observation_binding_validator(Arc::new(move |_, _, _| {
            // 模拟「验证通过的同时，另一线程把绑定推进为 Checking」。
            racer.invalidate_observation_publication();
            true
        }));
        store.refresh_observation_required_agents(|| Ok(vec!["codex".into()]));
        assert!(
            store
                .automatic_continuation_check("tab", "1:2", &domain, "codex")
                .is_err(),
            "验证期间推进的发布代际必须使结果票失效"
        );
        // 负向对照：验证不推进代际时仍正常签票。
        store.set_observation_binding_validator(Arc::new(|_, _, _| true));
        assert!(store
            .automatic_continuation_check("tab", "1:2", &domain, "codex")
            .unwrap()
            .unwrap()
            .is_current());
    }

    /// 可读回的 writer:字节进共享 buffer,测试可断言真实落盘内容。
    #[derive(Clone, Default)]
    struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn as_shared_writer(&self) -> SharedWriter {
            Arc::new(parking_lot::Mutex::new(
                Box::new(self.clone()) as Box<dyn Write + Send>
            ))
        }
        fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn writer_handle() -> SharedWriter {
        // SharedWriter = Arc<parking_lot::Mutex<Box<dyn Write + Send>>>:
        // brief 草稿写的是 std::sync::Mutex,与真实类型别名不符,此处按
        // parking_lot 修正(lock() 直接返回 guard,无 unwrap)。
        Arc::new(parking_lot::Mutex::new(
            Box::new(Vec::<u8>::new()) as Box<dyn Write + Send>
        ))
    }

    fn dev_null_fd() -> FgDetectFd {
        // 测试不碰 tcgetpgrp,/dev/null(unix)/ 单元占位(非 unix)顶位即可
        FgDetectFd::for_test()
    }

    #[test]
    fn insert_handles_remove_lifecycle() {
        let store = TerminalWriterStore::new();
        store.insert(
            "tab-1".to_string(),
            WriterEntry {
                writer: writer_handle(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let (w, alive, _fd) = store.handles("tab-1").expect("handles");
        assert!(alive.load(std::sync::atomic::Ordering::SeqCst));
        w.lock().write_all(b"hi").unwrap();
        store.remove("tab-1");
        assert!(store.handles("tab-1").is_none());
        assert!(store.tab_ids().is_empty());
    }

    #[test]
    fn rate_limiter_allows_then_denies() {
        let store = TerminalWriterStore::new();
        for tab in ["tab-1", "tab-2"] {
            store.insert(
                tab.to_string(),
                WriterEntry {
                    writer: writer_handle(),
                    alive: Arc::new(AtomicBool::new(true)),
                    fg_fd: dev_null_fd(),
                    domain: crate::pty::pane_writer::PaneWriteDomain::new(),
                },
            );
        }
        assert!(check_and_record_write(&store, "tab-1", 3));
        assert!(check_and_record_write(&store, "tab-1", 3));
        assert!(check_and_record_write(&store, "tab-1", 3));
        assert!(
            !check_and_record_write(&store, "tab-1", 3),
            "第 4 次超过限额"
        );
        assert!(
            check_and_record_write(&store, "tab-2", 3),
            "限额按 tab 隔离"
        );
        assert!(
            !check_and_record_write(&store, "ghost", 3),
            "不存在的 tab 拒绝"
        );
    }

    /// 滑窗时间语义:窗口是「最近 60 秒」的滑动窗口,60 秒前的记录在
    /// 下一次判定时被剔除,不再占额度。
    #[test]
    fn rate_window_prunes_entries_older_than_60s() {
        let store = TerminalWriterStore::new();
        store.insert(
            "tab-1".to_string(),
            WriterEntry {
                writer: writer_handle(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        // 预置一条记录,再用「61 秒后」的注入时刻判定——Windows 上
        // Instant 以开机为原点,冷启动机器(uptime < 61s)做
        // Instant::now() - 61s 会下溢 panic(2026-09-28 无影云电脑
        // CI 实测),测试构造未来时刻而不是过去时刻。
        let t0 = Instant::now();
        store
            .inner
            .lock()
            .unwrap()
            .rate
            .insert("tab-1".to_string(), vec![t0]);
        assert!(
            check_write_budget_at(&store, "tab-1", 1, t0 + Duration::from_secs(61)),
            "61s 前的记录应被滑窗剔除,不占额度"
        );
        assert!(
            check_and_record_write(&store, "tab-1", 1),
            "剔除后首次写入照常放行并入账"
        );
        assert!(
            !check_and_record_write(&store, "tab-1", 1),
            "刚写入的新记录仍在窗口内,第二次应被拒"
        );
    }

    /// has_write_since(2026-08-25,延迟补回合的消费检测):since 之后有
    /// 成功写入 → true;之前的写入 / 无写入 / 未知 tab → false。
    #[test]
    fn has_write_since_matches_only_writes_after_instant() {
        let store = TerminalWriterStore::new();
        store.insert(
            "tab-1".to_string(),
            WriterEntry {
                writer: writer_handle(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let t0 = Instant::now();
        assert!(!has_write_since(&store, "tab-1", t0), "尚无写入");
        assert!(!has_write_since(&store, "ghost", t0), "未知 tab");
        record_write(&store, "tab-1");
        assert!(has_write_since(&store, "tab-1", t0), "t0 后的写入命中");
        let t1 = Instant::now();
        assert!(
            !has_write_since(&store, "tab-1", t1),
            "t1 之后无新写入(决议后的旧写入不算消费)"
        );
    }

    /// 重复 insert 语义锁:同 tab 重新注册(如 session 重建)替换写入
    /// 句柄,但**不清**速率窗口——重建不能用来绕过每分钟限额。
    #[test]
    fn duplicate_insert_replaces_entry_and_keeps_rate_window() {
        let store = TerminalWriterStore::new();
        let first = SharedBuf::default();
        store.insert(
            "tab-1".to_string(),
            WriterEntry {
                writer: first.as_shared_writer(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        assert!(check_and_record_write(&store, "tab-1", 1));
        assert!(!check_and_record_write(&store, "tab-1", 1), "限额 1 已打满");

        let second = SharedBuf::default();
        store.insert(
            "tab-1".to_string(),
            WriterEntry {
                writer: second.as_shared_writer(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let (w, ..) = store.handles("tab-1").expect("handles");
        w.lock().write_all(b"x").unwrap();
        assert_eq!(second.bytes(), b"x", "重新 insert 后句柄应指向新 writer");
        assert!(first.bytes().is_empty(), "旧 writer 不应再收到字节");
        assert!(
            !check_and_record_write(&store, "tab-1", 1),
            "重复 insert 不得重置速率窗口"
        );
    }

    /// 写字节流读回:经 handles() 拿到的 SharedWriter 写出的字节必须
    /// 原样落到下游(此前只断言「不报错」,从未验证字节真的到达)。
    #[test]
    fn written_bytes_land_in_underlying_writer() {
        let buf = SharedBuf::default();
        let store = TerminalWriterStore::new();
        store.insert(
            "tab-1".to_string(),
            WriterEntry {
                writer: buf.as_shared_writer(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        let (w, ..) = store.handles("tab-1").expect("handles");
        w.lock().write_all(b"ls -la\r").unwrap();
        w.lock().flush().unwrap();
        assert_eq!(buf.bytes(), b"ls -la\r");
    }

    /// 失败写不烧额度(review 2026-08-17)的 store 侧语义:
    /// check_write_budget 只判定不入账,record_write 才记账。
    #[test]
    fn check_budget_alone_does_not_consume_quota() {
        let store = TerminalWriterStore::new();
        store.insert(
            "tab-1".to_string(),
            WriterEntry {
                writer: writer_handle(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        for _ in 0..5 {
            assert!(
                check_write_budget(&store, "tab-1", 1),
                "只查不记,永不占额度"
            );
        }
        record_write(&store, "tab-1");
        assert!(!check_write_budget(&store, "tab-1", 1), "入账后才占额度");
    }

    /// record_write 不给已注销的 tab 重建孤儿速率窗口。
    #[test]
    fn record_write_after_remove_is_noop() {
        let store = TerminalWriterStore::new();
        store.insert(
            "tab-1".to_string(),
            WriterEntry {
                writer: writer_handle(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        store.remove("tab-1");
        record_write(&store, "tab-1");
        assert!(store.inner.lock().unwrap().rate.is_empty());
    }

    /// 授权请求去重:同 (tab, agent, pid) 待决期间抑制重复;落定清理后可
    /// 重新请求;超 TTL 的旧条目兜底解除(拒绝/过期无回调路径)。
    #[test]
    fn pending_grant_request_dedup_clear_and_ttl() {
        let store = TerminalWriterStore::new();
        store.insert(
            "tab-1".to_string(),
            WriterEntry {
                writer: writer_handle(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        assert!(mark_grant_request_pending(
            &store,
            "tab-1",
            "claude-code",
            8152
        ));
        assert!(
            !mark_grant_request_pending(&store, "tab-1", "claude-code", 8152),
            "待决期间抑制重复"
        );
        assert!(
            mark_grant_request_pending(&store, "tab-1", "claude-code", 9000),
            "不同 pid 互不影响"
        );
        assert!(
            mark_grant_request_pending(&store, "tab-2", "claude-code", 8152),
            "不同 tab 互不影响"
        );
        assert!(
            mark_grant_request_pending(&store, "tab-1", "kimi-code", 8152),
            "不同 agent 互不影响(2026-10-09 round-2 MINOR-2:键含 agent_id)"
        );
        clear_grant_request_pending(&store, "tab-1", "claude-code", 8152);
        assert!(
            mark_grant_request_pending(&store, "tab-1", "claude-code", 8152),
            "落定清理后可重新请求"
        );
        // TTL 兜底:(tab-1, claude-code, 9000) 在 121 秒后重新放行——注入
        // 未来时刻而不是构造过去时刻(Windows 冷启动下溢,同 rate_window 测试)。
        clear_grant_request_pending(&store, "tab-1", "claude-code", 9000);
        let t0 = Instant::now();
        assert!(mark_grant_request_pending_at(
            &store,
            "tab-1",
            "claude-code",
            9000,
            t0
        ));
        assert!(
            mark_grant_request_pending_at(
                &store,
                "tab-1",
                "claude-code",
                9000,
                t0 + PENDING_GRANT_REQUEST_TTL + Duration::from_secs(1)
            ),
            "超 TTL 的旧请求不再抑制"
        );
    }

    /// tab 关闭(remove)连带清掉该 tab 的待决授权请求。
    #[test]
    fn remove_tab_clears_pending_requests() {
        let store = TerminalWriterStore::new();
        store.insert(
            "tab-1".to_string(),
            WriterEntry {
                writer: writer_handle(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        assert!(mark_grant_request_pending(
            &store,
            "tab-1",
            "claude-code",
            8152
        ));
        store.remove("tab-1");
        assert!(
            store.inner.lock().unwrap().pending.is_empty(),
            "remove 必须清待决请求"
        );
    }

    /// v3.0.7 安全审计 V4:`is_grant_request_pending` 是
    /// control_grant_respond 的批准门 —— mark 后 true、clear 后
    /// false、tab 注销后 false、不同 (tab, agent, pid) 互不影响。
    #[test]
    fn is_grant_request_pending_tracks_mark_clear_remove() {
        let store = TerminalWriterStore::new();
        store.insert(
            "tab-1".to_string(),
            WriterEntry {
                writer: writer_handle(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        assert!(!is_grant_request_pending(
            &store,
            "tab-1",
            "claude-code",
            8152
        ));
        assert!(mark_grant_request_pending(
            &store,
            "tab-1",
            "claude-code",
            8152
        ));
        assert!(is_grant_request_pending(
            &store,
            "tab-1",
            "claude-code",
            8152
        ));
        assert!(
            !is_grant_request_pending(&store, "tab-1", "claude-code", 9000),
            "不同 pid 互不影响"
        );
        assert!(
            !is_grant_request_pending(&store, "tab-2", "claude-code", 8152),
            "不同 tab 互不影响"
        );
        assert!(
            !is_grant_request_pending(&store, "tab-1", "kimi-code", 8152),
            "不同 agent 互不影响(借 claude-code 的 pending 批 kimi-code 必须拒)"
        );
        clear_grant_request_pending(&store, "tab-1", "claude-code", 8152);
        assert!(
            !is_grant_request_pending(&store, "tab-1", "claude-code", 8152),
            "落定清理后不再 pending"
        );
        assert!(mark_grant_request_pending(
            &store,
            "tab-1",
            "claude-code",
            8152
        ));
        store.remove("tab-1");
        assert!(
            !is_grant_request_pending(&store, "tab-1", "claude-code", 8152),
            "tab 注销后不再 pending"
        );
    }

    /// mark 时顺手清理超 TTL 条目(2026-09-19):过期条目被真正从表中
    /// 删除(此前只被判定忽略、留在表里),pending 表不随时间单调增长;
    /// 未过期条目保留,去重判定语义不变。
    #[test]
    fn mark_grant_request_pending_prunes_expired_entries() {
        let store = TerminalWriterStore::new();
        // 同样注入未来时刻:tab-old 在 t0 入账,判定时刻取 t0+121s
        // → 过期被清;tab-new 在判定时刻入账 → 保留。
        let t0 = Instant::now();
        let future = t0 + PENDING_GRANT_REQUEST_TTL + Duration::from_secs(1);
        {
            let mut g = store.inner.lock().unwrap();
            g.pending
                .insert(("tab-old".to_string(), "claude-code".to_string(), 1), t0);
            g.pending.insert(
                ("tab-new".to_string(), "claude-code".to_string(), 2),
                future,
            );
        }
        assert!(mark_grant_request_pending_at(
            &store,
            "tab-1",
            "claude-code",
            3,
            future
        ));
        let g = store.inner.lock().unwrap();
        assert!(
            !g.pending
                .contains_key(&("tab-old".to_string(), "claude-code".to_string(), 1)),
            "过期条目应被清理"
        );
        assert!(
            g.pending
                .contains_key(&("tab-new".to_string(), "claude-code".to_string(), 2)),
            "未过期条目保留"
        );
        assert!(
            g.pending
                .contains_key(&("tab-1".to_string(), "claude-code".to_string(), 3)),
            "本次 mark 照常入账"
        );
    }

    #[test]
    fn remove_if_matches_only_removes_exact_domain_and_writer_instance() {
        let store = TerminalWriterStore::new();
        let d1 = crate::pty::pane_writer::PaneWriteDomain::new();
        let w1 = writer_handle();
        let d2 = crate::pty::pane_writer::PaneWriteDomain::new();
        let w2 = writer_handle();

        store.insert(
            "tab-r".to_string(),
            WriterEntry {
                writer: w2.clone(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dev_null_fd(),
                domain: d2.clone(),
            },
        );
        record_write(&store, "tab-r");
        assert!(mark_grant_request_pending(
            &store,
            "tab-r",
            "claude-code",
            42
        ));

        // 旧会话 (d1, w1) 或仅匹配一半都不能误删新会话 (d2, w2) 及速率/授权表。
        assert!(!store.remove_if_matches("tab-r", &d1, &w1));
        assert!(!store.remove_if_matches("tab-r", &d2, &w1));
        assert!(!store.remove_if_matches("tab-r", &d1, &w2));
        assert!(store.matches_current_writer("tab-r", &d2, &w2));
        assert!(is_grant_request_pending(&store, "tab-r", "claude-code", 42));

        // 匹配当前实例 (d2, w2) 时精准移除并清理速率/授权表。
        assert!(store.remove_if_matches("tab-r", &d2, &w2));
        assert!(store.handles("tab-r").is_none());
        assert!(!is_grant_request_pending(
            &store,
            "tab-r",
            "claude-code",
            42
        ));
        // 再次调用幂等返回 false。
        assert!(!store.remove_if_matches("tab-r", &d2, &w2));
    }

    #[cfg(unix)]
    #[test]
    fn fg_detect_fd_distinguishes_test_dummy_from_real_fd() {
        let dummy = FgDetectFd::for_test();
        assert!(!dummy.is_real_pty_fd());
        assert!(!dummy.try_clone().unwrap().is_real_pty_fd());

        let file = std::fs::File::open("/dev/null").unwrap();
        let real = FgDetectFd::from_owned(file.into());
        assert!(real.is_real_pty_fd());
        assert!(real.try_clone().unwrap().is_real_pty_fd());
    }

    #[cfg(not(unix))]
    #[test]
    fn fg_detect_fd_distinguishes_test_dummy_from_real_fd() {
        let dummy = FgDetectFd::for_test();
        assert!(!dummy.is_real_pty_fd());
        assert!(!dummy.try_clone().unwrap().is_real_pty_fd());

        let real_none = FgDetectFd::from_shell_pid(None);
        assert!(real_none.is_real_pty_fd());
        assert_eq!(real_none.shell_pid(), None);
        assert!(real_none.try_clone().unwrap().is_real_pty_fd());

        let real_some = FgDetectFd::from_shell_pid(Some(42));
        assert!(real_some.is_real_pty_fd());
        assert_eq!(real_some.shell_pid(), Some(42));
    }
}
