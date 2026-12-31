//! Token 用量统计(2026-10-21,spec: docs/superpowers/specs/2026-10-21-token-usage-and-gateway-privacy-stats-design.md)。
//!
//! 用量事件落盘 `~/.kaya/usage/events-YYYY-MM-DD.jsonl`(UTC 日期切文件,
//! 0o600),180 天滚动。隐私口径:只记计数与模型标识,零内容。周/月聚合
//! 在前端(src/lib/usageStats.ts)做,本模块只出日粒度。
//!
//! 降级口径(spec §3.4 / §3.6):写入失败、JSONL 坏行都只留 **warn 级
//! app_log**(错误类别 / 行号 / 文件日期),零内容 —— 绝不阻塞聊天 /
//! 网关转发主路径,也不进审计流。
//!
//! **落盘成功通知(2026-10-26)**:进程级 listener 注册表
//! (`add_persisted_event_listener` / `remove_persisted_event_listener` /
//! `notify_persisted_event`)。`JsonlUsageRecorder` **写成功后**才通知
//! (写失败不通知);回调跑在 blocking 写线程里 ⇒ 必须非阻塞、panic 被
//! 吞(桌面侧只做「递增代际 + 唤醒上传 worker」,见
//! `src-tauri/src/usage_upload_tauri.rs`)。CLI 从不注册 ⇒ 零影响。

use chrono::{NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const USAGE_KEEP_DAYS: u32 = 180;

/// app_log tag(短标识,须匹配 `^[A-Za-z0-9_-]+$`)。
const APP_LOG_TAG: &str = "usage-stats";

/// `~/.kaya/usage` —— 用量事件目录(**单一路径源**)。
///
/// Task 4 / 5 / 6 统一调它,不再各拼 `root.join("usage")`。
/// HOME 缺失(最小化容器环境)时返回 None,由调用方决定降级。
pub fn usage_dir() -> Option<PathBuf> {
    crate::data_root::kaya_root().map(|root| usage_dir_at(&root))
}

/// 用量目录 = 数据根下的 `usage` 子目录(纯函数,便于确定性测试)。
///
/// 路径推导单独成函数:测试不必改 HOME(改 HOME 在本仓要抢
/// `history::io::HOME_ENV_LOCK` 共享锁,自造私有锁会与
/// `history::io::tests` 的 HomeGuard 竞态 —— 本仓已因此翻过车两次)。
pub fn usage_dir_at(root: &Path) -> PathBuf {
    root.join("usage")
}

/// 写一条 warn 级 app_log(只记错误类别 / 计数 / 行号,零内容)。
///
/// 诊断通道写失败静默:app_log 本身是旁路,不能让记账 / 查询失败。
fn warn_app_log(log_dir: &Path, payload: serde_json::Value) {
    let _ = crate::app_log::io::append_line_in_blocking(log_dir, APP_LOG_TAG, "warn", payload);
}

/// 写失败只记错误类别(`io::ErrorKind`),不记路径 / 事件内容。
fn io_error_category(e: &std::io::Error) -> String {
    format!("{:?}", e.kind())
}

/// 新事件的明确部署来源；独立 CLI 默认仅本地，不能冒认云部署。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageDeployment {
    Cn,
    Intl,
    Local,
}
impl UsageDeployment {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Intl => "intl",
            Self::Local => "local",
        }
    }
}

/// JSONL 文件中不得进入当前授权窗口的字节区间（半开）。
/// 只记录本地落盘位置，不包含事件正文，也不进入云端桶。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct EventByteRange {
    pub start: u64,
    pub end: u64,
    /// 拍摄区间时的文件身份；删除重建后不得沿用旧偏移。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct EventFileWatermark {
    pub file_id: String,
    pub offset: u64,
}

/// 文件替换时仍开放的云端桶；该文件在此时间范围内不得产生不完整累计值。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct EventBucketExclusion {
    pub bucket_start: chrono::DateTime<chrono::Utc>,
    pub bucket_end: chrono::DateTime<chrono::Utc>,
}

/// 落后时钟事件首次归正的本地记录；桶时间固定，后续同步不得再次改桶。
///
/// `start`..`end` 是**半开**字节区间,两种形态都合法:
/// - **精确区间**:一条事件行的字节区间(旧形态);
/// - **合并 span**:同 `file_id`、同 `bucket_start` 且**字节相邻**的多条
///   归正合并成的区间(落盘状态的无损合并,见
///   `usage_upload::merge_clock_corrections`)—— 命中判定是「区间**覆盖**
///   本行字节区间」,旧的精确区间同样命中(向后兼容)。
///
/// 同一文件被删除重建后,旧 `file_id` 的记录**永远不可能**再命中 ⇒ 属于
/// 「死记录」;但它仍是「同名替换」的持续证据(聚合侧据此把重建后的整个
/// 文件判成「被替换」⇒ 该文件的既有内容按已计数处理、不重新归属)⇒
/// **不得**在授权 / 显式历史等边界提前退休:退休会让重建文件的既有内容
/// 被重新聚合并可能用更小的累计值覆盖云端既有值。死记录随 §11 重绑
/// 流程清掉(整轮同步成功后按当前文件身份重绑)；文件缺失退休仍走既有路径。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct EventClockCorrection {
    pub start: u64,
    pub end: u64,
    pub file_id: String,
    pub bucket_start: chrono::DateTime<chrono::Utc>,
}

/// 返回当前打开文件的操作系统身份；查询失败必须由调用方按读取失败处理。
///
/// Windows 的卷序列号与文件索引只能稳定地从文件句柄查询，不能使用
/// `MetadataExt` 中尚未稳定的 `windows_by_handle` 接口。
pub fn event_file_id(file: &std::fs::File) -> std::io::Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        return Ok(format!("{}:{}", metadata.dev(), metadata.ino()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };

        let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        // SAFETY: `file` 保证句柄在调用期间有效；`info` 指向足够容纳
        // `BY_HANDLE_FILE_INFORMATION` 的可写内存，成功后方可读取。
        let succeeded =
            unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, info.as_mut_ptr()) };
        if succeeded == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `GetFileInformationByHandle` 成功时已完整初始化 `info`。
        let info = unsafe { info.assume_init() };
        let file_index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        return Ok(format!("{}:{file_index}", info.dwVolumeSerialNumber));
    }
    #[cfg(not(any(unix, windows)))]
    {
        let metadata = file.metadata()?;
        Ok(format!("{:?}:{}", metadata.created().ok(), metadata.len()))
    }
}

/// 单条用量事件(一行 JSONL;source = "chat" | "gateway";agent =
/// "chat" | "cli" | <agent_id>;provider_id = "p_xxxxxxxx" | "builtin" |
/// "cli";内置默认模型 model_id = "default")。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageEvent {
    /// 旧事件缺失时保持兼容；未知新标记在云聚合中拒绝，本机查询仍保留。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<String>,
    pub ts: String, // RFC3339 UTC
    pub source: String,
    pub agent: String,
    pub provider_id: String,
    pub model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u32>,
}

/// 记账 sink(注入 agent loop;实现可做文件 I/O 或测试探针)。
pub trait UsageRecorder: Send + Sync + 'static {
    fn record(&self, ev: &UsageEvent);
}

/// 「用量事件已**成功落盘**」监听器(进程级注册表;桌面注册一次)。
///
/// 回调**带事件身份**(`&UsageEvent`):source / agent / provider_id /
/// model_id + token 计数。**只在本进程内传递** —— 不进前端、不进日志、
/// 不进云端上传内容(上传面仍只有聚合桶)。
///
/// ⚠ 回调在 **blocking 写线程**里**同步**执行 ⇒ 必须非阻塞、极短。
/// 仍应避免 panic;注册表与实例级调用点都以 `catch_unwind` 兜底隔离,
/// panic 不影响记账主路径与其它监听器(见
/// `notify_persisted_event`)。桌面侧注册的实现只做「递增代际 +
/// 唤醒后台 worker」,绝不触碰 IO / 网络 / 锁。
pub type PersistedEventListener = Arc<dyn Fn(&UsageEvent) + Send + Sync>;

/// 监听器 id(注销用)。
pub type PersistedEventListenerId = u64;

/// 进程级监听器注册表(懒初始化;无监听器时通知是零开销空操作)。
static PERSISTED_EVENT_LISTENERS: OnceLock<
    Mutex<Vec<(PersistedEventListenerId, PersistedEventListener)>>,
> = OnceLock::new();

/// 监听器 id 分配器。
static NEXT_LISTENER_ID: AtomicU64 = AtomicU64::new(1);

fn persisted_event_listeners(
) -> &'static Mutex<Vec<(PersistedEventListenerId, PersistedEventListener)>> {
    PERSISTED_EVENT_LISTENERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 注册「用量事件已成功落盘」监听器(进程级),返回 id。
///
/// 桌面在 setup 注册一次(监听器只持引擎的 `Weak`,不拖住引擎);CLI 从不
/// 注册 ⇒ 零影响。多路注册互不干扰(测试并行安全:每个监听器独立
/// 注销)。
pub fn add_persisted_event_listener(listener: PersistedEventListener) -> PersistedEventListenerId {
    let id = NEXT_LISTENER_ID.fetch_add(1, Ordering::Relaxed);
    persisted_event_listeners()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((id, listener));
    id
}

/// 注销监听器(幂等;未知 id 直接忽略)。
pub fn remove_persisted_event_listener(id: PersistedEventListenerId) {
    persisted_event_listeners()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(existing, _)| *existing != id);
}

/// 通知所有监听器「有用量事件已成功落盘」(带事件身份)。
///
/// 只在**写成功**后调用(写失败不通知)。无监听器 ⇒ 直接返回。
/// 监听器 panic 被吞掉(不得带走写线程 —— 记账是旁路,不能因为通知
/// 出问题就毁掉一次已成功的落盘)。
pub fn notify_persisted_event(ev: &UsageEvent) {
    let listeners: Vec<PersistedEventListener> = {
        let guard = persisted_event_listeners()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.iter().map(|(_, l)| l.clone()).collect()
    };
    for listener in listeners {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(ev)));
    }
}

/// JSONL 落盘实现;写失败降级为 warn 级 app_log(spec §3.4)——
/// 用量统计是旁路,绝不影响聊天 / 转发主路径(只留痕,不抛错)。
#[derive(Clone)]
pub struct JsonlUsageRecorder {
    dir: PathBuf,
    /// app_log 落盘目录;生产用 `app_log_dir()`,测试注入 tempdir
    /// (避免单测写开发者真实的 `~/.kaya/logs`)。
    log_dir: PathBuf,
    /// **实例级**落盘成功监听器(优先于进程级注册表)。
    ///
    /// 给了实例监听器 ⇒ **不再**调用进程级监听器(测试隔离:实例计数
    /// 不受其它测试的持久化影响)。生产用 `new`(⇒ 走进程级注册表)。
    listener: Option<PersistedEventListener>,
}

impl JsonlUsageRecorder {
    pub fn new(dir: PathBuf) -> Self {
        Self::with_log_dir(dir, crate::app_log::io::app_log_dir())
    }

    pub(crate) fn with_log_dir(dir: PathBuf, log_dir: PathBuf) -> Self {
        Self {
            dir,
            log_dir,
            listener: None,
        }
    }

    /// 测试专用:注入**实例级**落盘成功监听器(不碰进程级注册表 ⇒ 与
    /// 其它测试并行也互不干扰)。
    #[cfg(test)]
    pub(crate) fn with_listener(
        dir: PathBuf,
        log_dir: PathBuf,
        listener: PersistedEventListener,
    ) -> Self {
        Self {
            dir,
            log_dir,
            listener: Some(listener),
        }
    }

    /// 同步完成滚动、写入和通知。网关写入队列已在阻塞线程持有名额。
    pub(crate) fn record_blocking(&self, ev: &UsageEvent) {
        rotate_once_per_day(&self.dir);
        match append_event(&self.dir, ev) {
            Ok(()) => match &self.listener {
                Some(listener) => {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(ev)));
                }
                None => notify_persisted_event(ev),
            },
            Err(error) => warn_app_log(
                &self.log_dir,
                serde_json::json!({ "error": io_error_category(&error) }),
            ),
        }
    }
}

impl UsageRecorder for JsonlUsageRecorder {
    fn record(&self, ev: &UsageEvent) {
        // 2026-10-22:记账是同步文件 I/O,必须离开 async executor 线程 ——
        // 聊天路径(`agent.rs` 的 Finish 分支)直接在本任务上调 `record`,
        // 磁盘抖动会拖住主聊天任务(网关路径早已 spawn_blocking,两处口径
        // 不一致)。统一在这里 offload:有 tokio runtime 时走
        // `spawn_blocking`,**没有 runtime**(单测 / 非 async 调用方)就地
        // 同步写 —— `Handle::try_current()` 兜住,绝不 panic。
        //
        // 顺序不保证:两条事件并行落盘时行序可能与产生序不同(ts 字段在,
        // 聚合按日读全文件,不受影响)。`append_event` 检查残缺尾行，将
        // 分隔符和新事件一起追加；读侧逐行跳过残缺的旧事件。
        //
        // 已知取舍:进程被硬退出(如 CLI 的 SIGTERM 走 `process::exit`)
        // 时,在途的最后一条事件可能丢失 —— 只影响统计少一行,无隐私
        // 后果;正常退出(tokio Runtime drop)会等待 blocking 任务完成。
        let ev = ev.clone();
        let recorder = self.clone();
        let write = move || recorder.record_blocking(&ev);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(write);
            }
            Err(_) => write(),
        }
    }
}

/// 每日首次写入滚动一次(进程内存标记:load → 不等 → store 三步即可,
/// rotate 幂等,竞态最坏多滚一次,无需严格单飞)。
fn rotate_once_per_day(dir: &Path) {
    static LAST_ROTATE_DAY: AtomicU64 = AtomicU64::new(0);
    let Ok(today_n) = chrono::Utc::now()
        .format("%Y%m%d")
        .to_string()
        .parse::<u64>()
    else {
        return;
    };
    if LAST_ROTATE_DAY.load(Ordering::Relaxed) != today_n {
        LAST_ROTATE_DAY.store(today_n, Ordering::Relaxed);
        let _ = rotate(dir, USAGE_KEEP_DAYS);
    }
}

/// agent loop 侧的记账上下文(Task 4 装配进 run_chat_loop)。
#[derive(Clone)]
pub struct UsageMeter {
    pub deployment: UsageDeployment,
    pub recorder: Arc<dyn UsageRecorder>,
    pub source: String,
    pub agent: String,
    pub provider_id: String,
    pub model_id: String,
}

impl UsageMeter {
    /// 全 None = 上游没给用量,不记账(不造数)。
    pub fn record_usage(&self, u: &crate::llm::types::Usage) {
        if u.prompt_tokens.is_none() && u.completion_tokens.is_none() && u.total_tokens.is_none() {
            return;
        }
        self.recorder.record(&UsageEvent {
            deployment: Some(self.deployment.as_str().to_string()),
            ts: Utc::now().to_rfc3339(),
            source: self.source.clone(),
            agent: self.agent.clone(),
            provider_id: self.provider_id.clone(),
            model_id: self.model_id.clone(),
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            total_tokens: u.total_tokens,
        });
    }
}

/// 事件所在日文件(ts 是 RFC3339;解析失败退回当天 UTC)。
fn day_file(dir: &Path, ts: &str) -> PathBuf {
    let date = chrono::DateTime::parse_from_rfc3339(ts)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|_| Utc::now().format("%Y-%m-%d").to_string());
    dir.join(format!("events-{date}.jsonl"))
}

pub fn append_event(dir: &Path, ev: &UsageEvent) -> io::Result<()> {
    // 用量统计是旁路。目录权限收紧失败后仍尝试打开文件。
    let _ = crate::data_root::create_dir_all_0700(dir);
    let mut line = vec![b'\n'];
    serde_json::to_writer(&mut line, ev).map_err(io::Error::other)?;
    line.push(b'\n');

    // 本进程从读取尾字节到追加期间串行。O_APPEND 下分隔符和记录一起写，
    // 既有文件、原始记录字节和上传偏移位置均保留。
    static WRITE: Mutex<()> = Mutex::new(());
    let _guard = WRITE.lock().unwrap_or_else(|error| error.into_inner());
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(day_file(dir, &ev.ts))?;
    let mut tail = [b'\n'];
    if file.metadata()?.len() != 0 {
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut tail)?;
    }
    file.write_all(&line[usize::from(tail[0] == b'\n')..])
}

/// 本机统计与上传共享物理行上限。超限行剩余部分不分配内存，仍报告
/// 精确的消耗字节数以供上传排除范围及水位计算。
const MAX_EVENT_LINE_BYTES: usize = 1024 * 1024;

pub(crate) enum EventLineRead {
    Eof,
    Line(usize),
    TooLong(usize),
}

pub(crate) fn read_event_line(
    reader: &mut impl BufRead,
    raw: &mut Vec<u8>,
) -> io::Result<EventLineRead> {
    raw.clear();
    let read = reader
        .by_ref()
        .take(MAX_EVENT_LINE_BYTES as u64 + 1)
        .read_until(b'\n', raw)?;
    if read == 0 {
        return Ok(EventLineRead::Eof);
    }
    if read <= MAX_EVENT_LINE_BYTES {
        return Ok(EventLineRead::Line(read));
    }
    let remaining = if raw.ends_with(b"\n") {
        0
    } else {
        reader.skip_until(b'\n')?
    };
    Ok(EventLineRead::TooLong(read + remaining))
}

/// 滚动删除 keep_days 天前的日文件(keep_days = 0 禁用)。文件名
/// 日期前缀解析,非本命名文件不动。
///
/// 保留窗口口径 `age >= keep_days`(与 `app_log::io::rotate_at` 一致):
/// 正好 keep_days 天的文件**滚掉**,窗口内(< keep_days)保留。
pub fn rotate(dir: &Path, keep_days: u32) -> Result<usize, String> {
    rotate_at(dir, keep_days, chrono::Utc::now().date_naive())
}

pub fn rotate_at(dir: &Path, keep_days: u32, today: NaiveDate) -> Result<usize, String> {
    if keep_days == 0 || !dir.exists() {
        return Ok(0);
    }
    let mut removed = 0usize;
    let entries = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(date_str) = name
            .strip_prefix("events-")
            .and_then(|s| s.strip_suffix(".jsonl"))
        else {
            continue;
        };
        let Ok(date) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") else {
            continue;
        };
        // age 用 signed_duration_since 算(不做 `today - N 天` 的减法:
        // 那样在 today 贴近日期下界时会溢出 panic;这里改算差值,
        // 差值本身恒在 i64 内)。
        let age = today.signed_duration_since(date).num_days();
        if age < 0 {
            // 未来日期文件(时钟偏移 / 手动改名)不动。
            continue;
        }
        if age >= keep_days as i64 && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// 日粒度预聚合行(query_range 的输出;wire 直接序列化,snake_case)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageDayRow {
    pub date: String, // YYYY-MM-DD
    pub source: String,
    pub agent: String,
    pub provider_id: String,
    pub model_id: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub requests: u64,
}

/// 扫描 [from, to] 的日文件,按 日 × source × agent × provider × model 聚合;
/// 坏行跳过并计数 + warn 级 app_log(spec §3.6);total 缺失(或为 0)时
/// 按 prompt + completion 补。
pub fn query_range(dir: &Path, from: NaiveDate, to: NaiveDate) -> Vec<UsageDayRow> {
    query_range_in(dir, from, to, &crate::app_log::io::app_log_dir())
}

/// [`query_range`] 的可注入 app_log 目录版本(测试用 tempdir,避免碰 HOME)。
fn query_range_in(dir: &Path, from: NaiveDate, to: NaiveDate, log_dir: &Path) -> Vec<UsageDayRow> {
    let mut acc: BTreeMap<(String, String, String, String, String), UsageDayRow> = BTreeMap::new();
    let mut day = from;
    while day <= to {
        let date = day.format("%Y-%m-%d").to_string();
        let file = dir.join(format!("events-{date}.jsonl"));
        // 溢出保护:`to = 9999-12-31` 时 `day + 1 天` 会 panic(chrono 的
        // Add 溢出即 panic),改用 checked_add_signed;None = 已是最大
        // 日期,处理完这一天就收尾。
        let Some(next) = day.checked_add_signed(chrono::Duration::days(1)) else {
            accumulate_day(&date, &file, &mut acc, log_dir);
            break;
        };
        day = next;
        accumulate_day(&date, &file, &mut acc, log_dir);
    }
    acc.into_values().collect()
}

/// 单个日文件的累加:坏行跳过并计数(spec §3.6 记行号 + 文件日期)。
fn accumulate_day(
    file_date: &str,
    file: &Path,
    acc: &mut BTreeMap<(String, String, String, String, String), UsageDayRow>,
    log_dir: &Path,
) {
    let Ok(file) = std::fs::File::open(file) else {
        return;
    };
    let mut reader = BufReader::new(file);
    let mut raw = Vec::new();
    let mut line_number = 0;
    let mut bad_lines = 0;
    let mut line_numbers = Vec::new();
    const MAX_REPORTED_LINES: usize = 32;
    loop {
        let event = match read_event_line(&mut reader, &mut raw) {
            Ok(EventLineRead::Line(_)) => std::str::from_utf8(&raw)
                .ok()
                .and_then(|line| serde_json::from_str::<UsageEvent>(line).ok()),
            Ok(EventLineRead::TooLong(_)) => None,
            Ok(EventLineRead::Eof) | Err(_) => break,
        };
        line_number += 1;
        let Some(ev) = event else {
            bad_lines += 1;
            if line_numbers.len() < MAX_REPORTED_LINES {
                line_numbers.push(line_number);
            }
            continue;
        };
        let date = chrono::DateTime::parse_from_rfc3339(&ev.ts)
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_default();
        if date.is_empty() {
            continue;
        }
        let p = ev.prompt_tokens.unwrap_or(0) as u64;
        let c = ev.completion_tokens.unwrap_or(0) as u64;
        // total 缺失 **或为 0** 时按 prompt + completion 补:rig 路径把
        // 上游 `total_tokens: 0` 原样映射成 Some(0),不兜底会静默错账
        // (总额显示 0)。归属在聚合侧 —— 不改上游映射(Task 1)。
        let t = ev
            .total_tokens
            .filter(|t| *t > 0)
            .map(|v| v as u64)
            .unwrap_or(p + c);
        let key = (
            date.clone(),
            ev.source.clone(),
            ev.agent.clone(),
            ev.provider_id.clone(),
            ev.model_id.clone(),
        );
        let row = acc.entry(key.clone()).or_insert_with(|| UsageDayRow {
            date,
            source: ev.source.clone(),
            agent: ev.agent.clone(),
            provider_id: ev.provider_id.clone(),
            model_id: ev.model_id.clone(),
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            requests: 0,
        });
        row.prompt_tokens += p;
        row.completion_tokens += c;
        row.total_tokens += t;
        row.requests += 1;
    }
    if bad_lines != 0 {
        // spec §3.6:坏行计数 + warn(app_log 只记行号与文件日期,零内容)。
        // 行号列表封顶 32 条,坏行极多时只记总数(避免日志膨胀)。
        warn_app_log(
            log_dir,
            serde_json::json!({
                "date": file_date,
                "bad_lines": bad_lines,
                "line_numbers": line_numbers,
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(ts: &str, agent: &str, provider: &str, model: &str, p: u32, c: u32) -> UsageEvent {
        UsageEvent {
            deployment: None,
            ts: ts.into(),
            source: "chat".into(),
            agent: agent.into(),
            provider_id: provider.into(),
            model_id: model.into(),
            prompt_tokens: Some(p),
            completion_tokens: Some(c),
            total_tokens: Some(p + c),
        }
    }

    /// 读回 app_log 目录下所有行的拼接文本(断言 warn 留痕用)。
    fn read_app_log(log_dir: &Path) -> String {
        let mut out = String::new();
        let Ok(entries) = std::fs::read_dir(log_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            if let Ok(text) = std::fs::read_to_string(entry.path()) {
                out.push_str(&text);
            }
        }
        out
    }

    #[test]
    fn event_file_id_is_stable_for_file_and_distinct_between_files() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.jsonl");
        let second = dir.path().join("second.jsonl");
        std::fs::write(&first, b"same-length").unwrap();
        std::fs::write(&second, b"same-length").unwrap();

        let first_id = event_file_id(&std::fs::File::open(&first).unwrap()).unwrap();
        assert_eq!(
            first_id,
            event_file_id(&std::fs::File::open(&first).unwrap()).unwrap(),
            "重新打开同一文件必须得到相同身份"
        );
        assert_ne!(
            first_id,
            event_file_id(&std::fs::File::open(&second).unwrap()).unwrap(),
            "不同文件即使长度相同也不得共享身份"
        );
    }

    #[test]
    fn append_and_query_aggregates_by_day_agent_provider_model() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        append_event(d, &ev("2026-10-20T01:00:00Z", "chat", "p_aaa", "m1", 10, 5)).unwrap();
        append_event(d, &ev("2026-10-20T02:00:00Z", "chat", "p_aaa", "m1", 20, 6)).unwrap();
        append_event(
            d,
            &ev("2026-10-20T03:00:00Z", "claude-code", "p_aaa", "m1", 7, 3),
        )
        .unwrap();
        append_event(d, &ev("2026-10-21T01:00:00Z", "chat", "p_bbb", "m2", 1, 1)).unwrap();
        let rows = query_range(
            d,
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 21).unwrap(),
        );
        assert_eq!(rows.len(), 3);
        let r0 = rows
            .iter()
            .find(|r| r.agent == "chat" && r.date == "2026-10-20")
            .unwrap();
        assert_eq!(r0.prompt_tokens, 30);
        assert_eq!(r0.completion_tokens, 11);
        assert_eq!(r0.total_tokens, 41);
        assert_eq!(r0.requests, 2);
    }

    #[test]
    fn query_skips_corrupt_lines() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // 注入 tempdir 作为 app_log 目录:坏行会触发 warn 留痕,单测
        // 不写开发者真实的 ~/.kaya/logs(app_log::io 的既有纪律)。
        let log_dir = d.join("logs");
        append_event(d, &ev("2026-10-20T01:00:00Z", "chat", "p_aaa", "m1", 1, 1)).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(d.join("events-2026-10-20.jsonl"))
            .unwrap()
            .write_all(b"{corrupt\n")
            .unwrap();
        let rows = query_range_in(
            d,
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            &log_dir,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].requests, 1);
    }

    #[test]
    fn append_after_torn_usage_record_preserves_the_next_event() {
        let dir = tempfile::tempdir().unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
        let path = dir.path().join("events-2026-10-20.jsonl");
        std::fs::write(&path, b"{\"ts\":").unwrap();
        append_event(
            dir.path(),
            &ev("2026-10-20T01:00:00Z", "codex", "provider", "model", 12, 4),
        )
        .unwrap();
        let rows = query_range_in(dir.path(), day, day, &dir.path().join("logs"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].total_tokens, 16);
        assert_eq!(rows[0].requests, 1);
    }

    #[test]
    fn invalid_utf8_usage_row_preserves_events_before_and_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
        let path = dir.path().join("events-2026-10-20.jsonl");
        let log_dir = dir.path().join("logs");
        let event = ev("2026-10-20T01:00:00Z", "codex", "provider", "model", 8, 3);
        append_event(dir.path(), &event).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(b"\xff\n")
            .unwrap();
        append_event(dir.path(), &event).unwrap();
        let rows = query_range_in(dir.path(), day, day, &log_dir);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].total_tokens, 22);
        assert_eq!(rows[0].requests, 2);
        let diagnostic = read_app_log(&log_dir);
        assert!(diagnostic.contains("\"bad_lines\":1"));
        assert!(diagnostic.contains("\"line_numbers\":[2]"));
    }

    #[test]
    fn rotate_deletes_files_older_than_keep_days() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        append_event(d, &ev("2026-04-01T00:00:00Z", "chat", "p", "m", 1, 1)).unwrap();
        append_event(d, &ev("2026-10-01T00:00:00Z", "chat", "p", "m", 1, 1)).unwrap();
        let removed = rotate_at(d, 180, NaiveDate::from_ymd_opt(2026, 10, 21).unwrap()).unwrap();
        assert_eq!(removed, 1);
        assert!(!d.join("events-2026-04-01.jsonl").exists());
        assert!(d.join("events-2026-10-01.jsonl").exists());
    }

    #[test]
    fn total_falls_back_to_prompt_plus_completion() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let mut e = ev("2026-10-20T01:00:00Z", "chat", "p", "m", 4, 6);
        e.total_tokens = None;
        append_event(d, &e).unwrap();
        let rows = query_range(
            d,
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
        );
        assert_eq!(rows[0].total_tokens, 10);
    }

    #[test]
    fn usage_meter_records_only_when_usage_present() {
        struct Spy(std::sync::Mutex<Vec<UsageEvent>>);
        impl UsageRecorder for Spy {
            fn record(&self, ev: &UsageEvent) {
                self.0.lock().unwrap().push(ev.clone());
            }
        }
        let spy = std::sync::Arc::new(Spy(std::sync::Mutex::new(vec![])));
        let meter = UsageMeter {
            deployment: UsageDeployment::Local,
            recorder: spy.clone(),
            source: "chat".into(),
            agent: "chat".into(),
            provider_id: "builtin".into(),
            model_id: "default".into(),
        };
        meter.record_usage(&crate::llm::types::Usage {
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
        });
        assert!(spy.0.lock().unwrap().is_empty()); // 全 None 不记账
        meter.record_usage(&crate::llm::types::Usage {
            prompt_tokens: Some(3),
            completion_tokens: Some(2),
            total_tokens: Some(5),
        });
        assert_eq!(spy.0.lock().unwrap().len(), 1);
        assert_eq!(
            spy.0.lock().unwrap()[0].deployment.as_deref(),
            Some("local")
        );
    }

    // ── I1:total 为 Some(0) 时也按 prompt + completion 兜底 ──────────────

    /// rig 路径把上游 `total_tokens: 0` 原样映射成 `Some(0)`;不兜底
    /// 会让总额静默显示 0(而 prompt / completion 非零)。
    #[test]
    fn zero_total_falls_back_to_prompt_plus_completion() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let mut e = ev("2026-10-20T01:00:00Z", "chat", "p", "m", 4, 6);
        e.total_tokens = Some(0);
        append_event(d, &e).unwrap();
        let rows = query_range(
            d,
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
        );
        assert_eq!(rows[0].prompt_tokens, 4);
        assert_eq!(rows[0].completion_tokens, 6);
        assert_eq!(
            rows[0].total_tokens, 10,
            "total=0 必须兜底为 prompt+completion"
        );
    }

    // ── I3:聚合 key 五维钉死 ────────────────────────────────────────────

    /// 同日同 agent 同 model,只差 provider_id → 两行(不合并)。
    #[test]
    fn query_separates_rows_differing_only_by_provider() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        append_event(d, &ev("2026-10-20T01:00:00Z", "chat", "p_aaa", "m1", 10, 5)).unwrap();
        append_event(d, &ev("2026-10-20T02:00:00Z", "chat", "p_bbb", "m1", 7, 3)).unwrap();
        let rows = query_range(
            d,
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
        );
        assert_eq!(rows.len(), 2, "provider_id 是聚合 key 的一维");
        let a = rows.iter().find(|r| r.provider_id == "p_aaa").unwrap();
        let b = rows.iter().find(|r| r.provider_id == "p_bbb").unwrap();
        assert_eq!(a.total_tokens, 15);
        assert_eq!(b.total_tokens, 10);
        assert_eq!(a.requests, 1);
        assert_eq!(b.requests, 1);
    }

    /// 同日同 agent 同 provider 同 model,只差 source → 两行(不合并)。
    #[test]
    fn query_separates_rows_differing_only_by_source() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        append_event(d, &ev("2026-10-20T01:00:00Z", "chat", "p_aaa", "m1", 10, 5)).unwrap();
        let mut gw = ev("2026-10-20T02:00:00Z", "chat", "p_aaa", "m1", 7, 3);
        gw.source = "gateway".into();
        append_event(d, &gw).unwrap();
        let rows = query_range(
            d,
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
        );
        assert_eq!(rows.len(), 2, "source 是聚合 key 的一维");
        let c = rows.iter().find(|r| r.source == "chat").unwrap();
        let g = rows.iter().find(|r| r.source == "gateway").unwrap();
        assert_eq!(c.total_tokens, 15);
        assert_eq!(g.total_tokens, 10);
        assert_eq!(c.requests, 1);
        assert_eq!(g.requests, 1);
    }

    // ── I2:warn 降级留痕 ────────────────────────────────────────────────

    /// 写失败 → warn 级 app_log(只记错误类别,零内容:不记路径 /
    /// 事件内容)。用「父路径是普通文件」制造必然的写失败。
    ///
    /// ⚠️ 必须是 `#[test]`(**无** tokio runtime):`record` 在无 runtime 时
    /// 就地同步写,断言才能立刻读 app_log。改成 `#[tokio::test]` 会走
    /// `spawn_blocking`,这条断言就变成「异步未落定即读」的 flake。
    #[test]
    fn recorder_write_failure_logs_warn_without_content() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        // blocker 是文件 → blocker/usage 建不出来 → 写必然失败。
        let bad_dir = blocker.join("usage");
        let log_dir = dir.path().join("logs");
        let recorder = JsonlUsageRecorder::with_log_dir(bad_dir, log_dir.clone());
        recorder.record(&ev("2026-10-20T01:00:00Z", "chat", "p_aaa", "m1", 1, 1));
        let text = read_app_log(&log_dir);
        assert!(
            text.contains("\"tag\":\"usage-stats\""),
            "缺 app_log tag: {text}"
        );
        assert!(text.contains("\"level\":\"warn\""), "缺 warn 级别: {text}");
        assert!(text.contains("\"error\":"), "缺错误类别: {text}");
        assert!(!text.contains("p_aaa"), "app_log 不得含事件内容: {text}");
        assert!(!text.contains("blocker"), "app_log 不得含路径: {text}");
    }

    /// 坏行 → 计数 + warn 级 app_log(行号 + 文件日期,零内容)。
    #[test]
    fn query_bad_lines_log_warn_with_line_numbers_and_file_date() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let log_dir = d.join("logs");
        append_event(d, &ev("2026-10-20T01:00:00Z", "chat", "p_aaa", "m1", 1, 1)).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(d.join("events-2026-10-20.jsonl"))
            .unwrap()
            .write_all(b"{corrupt\n")
            .unwrap();
        query_range_in(
            d,
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
            &log_dir,
        );
        let text = read_app_log(&log_dir);
        assert!(
            text.contains("\"tag\":\"usage-stats\""),
            "缺 app_log tag: {text}"
        );
        assert!(text.contains("\"level\":\"warn\""), "缺 warn 级别: {text}");
        assert!(
            text.contains("\"date\":\"2026-10-20\""),
            "缺文件日期: {text}"
        );
        assert!(text.contains("\"bad_lines\":1"), "缺坏行计数: {text}");
        assert!(text.contains("\"line_numbers\":[2]"), "缺坏行行号: {text}");
        assert!(!text.contains("p_aaa"), "app_log 不得含事件内容: {text}");
    }

    // ── 落盘成功通知(2026-10-26:近实时云端上传的触发源)───────────────

    /// 本测试专用事件身份(source + provider + model 三元组唯一)。
    ///
    /// 通知**带事件身份** ⇒ 测试只统计**自己**那类事件 ⇒ 兄弟测试的
    /// 并行落盘不会把计数抬高(否则「≥1」式断言会误报绿)。
    const LISTENER_SOURCE: &str = "test-persisted-listener";
    const LISTENER_PROVIDER: &str = "p_listener01";
    const LISTENER_MODEL: &str = "m_listener01";

    /// panic 隔离测试的**独立**身份(2026-10-26 发版 review):两个进程级
    /// 测试共用同一身份时,一方发出的事件会同时命中双方的计数 listener,
    /// 并行执行下期望 1 实测 2 ⇒ 随机红。各用各的三元组,保留并行能力。
    const PANIC_SOURCE: &str = "test-persisted-listener-panic";
    const PANIC_PROVIDER: &str = "p_listener02";
    const PANIC_MODEL: &str = "m_listener02";

    /// 带唯一身份的一条用量事件。
    fn listener_ev(ts: &str) -> UsageEvent {
        identity_ev(ts, LISTENER_SOURCE, LISTENER_PROVIDER, LISTENER_MODEL)
    }

    /// panic 测试身份的事件。
    fn listener_panic_ev(ts: &str) -> UsageEvent {
        identity_ev(ts, PANIC_SOURCE, PANIC_PROVIDER, PANIC_MODEL)
    }

    fn identity_ev(ts: &str, source: &str, provider: &str, model: &str) -> UsageEvent {
        UsageEvent {
            deployment: None,
            ts: ts.into(),
            source: source.into(),
            agent: "listener-test".into(),
            provider_id: provider.into(),
            model_id: model.into(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
            total_tokens: Some(2),
        }
    }

    /// 只统计本测试身份的事件的计数器(listener)。
    fn identity_listener(counter: &Arc<std::sync::atomic::AtomicUsize>) -> PersistedEventListener {
        identity_listener_for(LISTENER_SOURCE, LISTENER_PROVIDER, LISTENER_MODEL, counter)
    }

    /// 只统计 panic 测试身份的事件的计数器(listener)。
    fn panic_identity_listener(
        counter: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> PersistedEventListener {
        identity_listener_for(PANIC_SOURCE, PANIC_PROVIDER, PANIC_MODEL, counter)
    }

    fn identity_listener_for(
        source: &'static str,
        provider: &'static str,
        model: &'static str,
        counter: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> PersistedEventListener {
        let c = counter.clone();
        Arc::new(move |ev: &UsageEvent| {
            if ev.source == source && ev.provider_id == provider && ev.model_id == model {
                c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        })
    }

    /// 落盘**成功** ⇒ 通知一次(通知带事件身份);写失败 ⇒ **不**通知。
    ///
    /// 用**实例级** listener(不碰进程级注册表)⇒ 与其它测试并行也互不
    /// 干扰(进程级注册表是全局状态,并行测试会互相串扰)。
    ///
    /// 必须是 `#[test]`(**无** tokio runtime):`record` 在无 runtime 时
    /// 就地同步写,断言才能立刻读计数器(同 `recorder_write_failure…` 的
    /// 纪律)。
    #[test]
    fn recorder_notifies_listener_only_after_successful_persist() {
        let dir = tempfile::tempdir().unwrap();
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recorder = JsonlUsageRecorder::with_listener(
            dir.path().join("usage"),
            dir.path().join("logs"),
            identity_listener(&counter),
        );
        recorder.record(&listener_ev("2026-10-20T01:00:00Z"));
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "落盘成功必须通知一次"
        );

        // 写失败(父路径是普通文件)⇒ **不得**通知。
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let counter2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bad = JsonlUsageRecorder::with_listener(
            blocker.join("usage"),
            dir.path().join("logs"),
            identity_listener(&counter2),
        );
        bad.record(&listener_ev("2026-10-20T02:00:00Z"));
        assert_eq!(
            counter2.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "写失败不得通知(只通知**成功落盘**的事件)"
        );
    }

    /// 进程级注册表:默认构造的 recorder(桌面聊天 / 网关两条路径都用它)
    /// 落盘成功后必须通知已注册的 listener。
    ///
    /// 断言用**精确计数**:listener 只统计本测试的**唯一身份**事件 ⇒
    /// 兄弟测试的并行落盘不会把计数抬高(「≥1」式断言会误报绿)。
    #[test]
    fn process_level_listener_is_notified_by_default_recorder() {
        let dir = tempfile::tempdir().unwrap();
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let id = add_persisted_event_listener(identity_listener(&counter));
        // 兜底:即使断言 panic 也不把 listener 泄漏给其它测试。
        let _guard = ListenerGuard(id);

        let recorder = JsonlUsageRecorder::new(dir.path().join("usage"));
        recorder.record(&listener_ev("2026-10-20T01:00:00Z"));
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "默认 recorder 落盘成功必须通知进程级 listener(且带事件身份)"
        );
    }

    /// 测试守卫:Drop 时注销自己注册的 listener(不泄漏给其它测试)。
    struct ListenerGuard(u64);
    impl Drop for ListenerGuard {
        fn drop(&mut self) {
            remove_persisted_event_listener(self.0);
        }
    }

    /// 监听器 panic 被 `catch_unwind` 兜底隔离:panic 不带走写线程,
    /// 不影响落盘主路径与其余监听器(实例级)。
    #[test]
    fn instance_listener_panic_does_not_break_persist() {
        let dir = tempfile::tempdir().unwrap();
        let panicking: PersistedEventListener = Arc::new(|_: &UsageEvent| {
            panic!("监听器 panic 必须被隔离");
        });
        let recorder = JsonlUsageRecorder::with_listener(
            dir.path().join("usage"),
            dir.path().join("logs"),
            panicking,
        );
        recorder.record(&listener_ev("2026-10-20T01:00:00Z"));
        assert!(
            dir.path()
                .join("usage")
                .join("events-2026-10-20.jsonl")
                .exists(),
            "listener panic 不得影响已成功的落盘"
        );
    }

    /// 进程级注册表:排在前面的 listener panic,后面的 listener 仍被
    /// 调用,且 `notify_persisted_event` 正常返回。
    #[test]
    fn process_level_listener_panic_does_not_block_other_listeners() {
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let panicking: PersistedEventListener = Arc::new(|_: &UsageEvent| {
            panic!("监听器 panic 必须被隔离");
        });
        let panic_id = add_persisted_event_listener(panicking);
        let _panic_guard = ListenerGuard(panic_id);
        let count_id = add_persisted_event_listener(panic_identity_listener(&counter));
        let _count_guard = ListenerGuard(count_id);

        notify_persisted_event(&listener_panic_ev("2026-10-20T01:00:00Z"));
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "前面的 listener panic 不得挡住后面的 listener"
        );
    }

    // ── M1:rotate 保留窗口口径 age >= keep_days ─────────────────────────

    /// 正好 keep_days 天的文件滚掉,窗口内(< keep_days)保留。
    #[test]
    fn rotate_uses_age_gte_keep_days_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let today = NaiveDate::from_ymd_opt(2026, 10, 21).unwrap();
        let exactly = today - chrono::Duration::days(180);
        let inside = today - chrono::Duration::days(179);
        append_event(
            d,
            &ev(
                &format!("{}T00:00:00Z", exactly.format("%Y-%m-%d")),
                "chat",
                "p",
                "m",
                1,
                1,
            ),
        )
        .unwrap();
        append_event(
            d,
            &ev(
                &format!("{}T00:00:00Z", inside.format("%Y-%m-%d")),
                "chat",
                "p",
                "m",
                1,
                1,
            ),
        )
        .unwrap();
        let removed = rotate_at(d, 180, today).unwrap();
        assert_eq!(removed, 1, "正好 keep_days 的文件应滚掉");
        assert!(!d
            .join(format!("events-{}.jsonl", exactly.format("%Y-%m-%d")))
            .exists());
        assert!(d
            .join(format!("events-{}.jsonl", inside.format("%Y-%m-%d")))
            .exists());
    }

    /// 未来日期文件(时钟偏移 / 手动改名)不动。
    #[test]
    fn rotate_keeps_future_dated_files() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let today = NaiveDate::from_ymd_opt(2026, 10, 21).unwrap();
        let future = today + chrono::Duration::days(3);
        append_event(
            d,
            &ev(
                &format!("{}T00:00:00Z", future.format("%Y-%m-%d")),
                "chat",
                "p",
                "m",
                1,
                1,
            ),
        )
        .unwrap();
        let removed = rotate_at(d, 180, today).unwrap();
        assert_eq!(removed, 0);
        assert!(d
            .join(format!("events-{}.jsonl", future.format("%Y-%m-%d")))
            .exists());
    }

    // ── M2:落盘权限(unix-only) ──────────────────────────────────────────

    /// 日文件 0o600、用量目录 0o700(spec §3.4 落盘纪律)。
    #[cfg(unix)]
    #[test]
    fn usage_files_are_0600_and_dir_is_0700() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // 用子目录:目录由本模块创建(create_dir_all_0700),不是 tempfile。
        let d = dir.path().join("usage");
        append_event(&d, &ev("2026-10-20T01:00:00Z", "chat", "p", "m", 1, 1)).unwrap();
        let file_mode = std::fs::metadata(d.join("events-2026-10-20.jsonl"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let dir_mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "日文件必须是 0600");
        assert_eq!(dir_mode, 0o700, "用量目录必须是 0700");
    }

    // ── M4:日期溢出保护 ─────────────────────────────────────────────────

    /// `to = 9999-12-31` 时循环不能再「+1 天」(chrono 的 Add 溢出即
    /// panic),checked_add 兜底后正常返回。
    #[test]
    fn query_range_handles_max_date_without_panic() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let rows = query_range(
            d,
            NaiveDate::from_ymd_opt(9999, 12, 30).unwrap(),
            NaiveDate::from_ymd_opt(9999, 12, 31).unwrap(),
        );
        assert!(rows.is_empty());
    }

    /// `from > to` 时不扫任何文件。
    #[test]
    fn query_range_with_inverted_range_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        append_event(d, &ev("2026-10-20T01:00:00Z", "chat", "p", "m", 1, 1)).unwrap();
        let rows = query_range(
            d,
            NaiveDate::from_ymd_opt(2026, 10, 21).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 20).unwrap(),
        );
        assert!(rows.is_empty());
    }

    // ── M7:单一路径源 ───────────────────────────────────────────────────

    /// `usage_dir_at(root)` = `root/usage`(纯函数,确定性断言)。
    ///
    /// 刻意**不改 HOME**:本仓改 HOME 必须抢 `history::io::HOME_ENV_LOCK`
    /// 共享锁,自造私有锁会与
    /// `history::io::tests` 的 HomeGuard 竞态 —— 那边保存/恢复 HOME 的
    /// 同时本模块换掉 HOME,tempdir 被提前删 → NotFound flake(本仓已因此
    /// 翻过车两次,见 `llm/agent.rs` 的 HOME_ENV_LOCK 注释)。
    #[test]
    fn usage_dir_at_joins_usage_subdir() {
        assert_eq!(
            usage_dir_at(Path::new("/tmp/kaya-root-x")),
            Path::new("/tmp/kaya-root-x/usage")
        );
        // 不同数据根 → 不同用量目录(不塌成同一路径)。
        assert_ne!(
            usage_dir_at(Path::new("/tmp/kaya-root-x")),
            usage_dir_at(Path::new("/tmp/kaya-root-y"))
        );
    }

    /// `usage_dir()` = `~/.kaya/usage`;HOME 缺失时返回 None(弱断言:
    /// 不改 env,只断言「有值时以 usage 结尾」)。
    #[test]
    fn usage_dir_ends_with_usage_when_available() {
        if let Some(dir) = usage_dir() {
            assert!(
                dir.ends_with("usage"),
                "usage_dir 应指向 usage 子目录: {dir:?}"
            );
            assert!(
                dir.parent().is_some_and(|p| p.ends_with(".kaya")),
                "usage_dir 父目录应是 .kaya: {dir:?}"
            );
        }
    }
}
