//! 零内容请求事件流(2026-10-26 Task 5,spec §10.2)。
//!
//! 与 `privacy_log`(准敏感明细,含原文 / 令牌)不同,本模块只记**结构化
//! 计数与维度标识**:请求 id / 时间 / agent / 路由 / 协议 / 改写字段数 /
//! 类别计数 / 既有占位符与媒体保真计数 / 恢复计数 / 结局 / 上游状态码。
//! **绝不携带原文、令牌、完整字段路径或消息体**(`RequestEvent` 结构上
//! 无内容字段,wire 键由测试锁死)——与「审计零内容」同源的不变量,
//! 明细绝不出本机。
//!
//! 落盘:`~/.kaya/gateway/request-events.jsonl`(单文件 append-only,
//! 0o600)。保留窗口 30 天，最多 20000 条、32 MiB。满额时批量淘汰
//! 最旧记录，重写时物理清除过期行。
//! 与 privacy_log 用独立的锁与 per-dir 计数缓存,互不惊扰。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};

/// 动作决策规则版本(单一来源):PrivacyRecord.rule_version 与请求事件共用,
/// 规则语义变化时 bump 以便按版本过滤旧结论。
pub const RULE_VERSION: &str = "gateway-privacy-actions-v3";

/// 请求事件 wire schema 版本。
pub const REQUEST_EVENT_SCHEMA_VERSION: u16 = 1;

/// 事件文件名(单一来源)。
pub const REQUEST_EVENTS_FILE_NAME: &str = "request-events.jsonl";

/// 保留窗口:超 30 天的事件读取侧不可见,淘汰重写时物理清除。
pub const REQUEST_KEEP_DAYS: u32 = 30;
/// 事件条数上限。
pub const REQUEST_MAX_EVENTS: u64 = 20000;
/// 满额时批量淘汰的条数(淘汰最旧一批,给后续追加留出整批余量)。
pub const REQUEST_EVICT_BATCH: u64 = 1000;

/// 淘汰参数(测试注入小常量;生产用 `Default`)。
#[derive(Clone, Copy, Debug)]
pub struct RequestLogLimits {
    pub max_events: u64,
    pub evict_batch: u64,
}

impl Default for RequestLogLimits {
    fn default() -> Self {
        Self {
            max_events: REQUEST_MAX_EVENTS,
            evict_batch: REQUEST_EVICT_BATCH,
        }
    }
}

/// 请求 id:uuid v4(全局唯一,无进程内序号碰撞问题)。
pub fn new_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// 协议标签(单一来源):入站协议 → 事件 / 明细里的协议维度字符串。
pub fn protocol_label(protocol: crate::gateway::pipeline::Protocol) -> &'static str {
    use crate::gateway::pipeline::Protocol::*;
    match protocol {
        Anthropic => "anthropic",
        OpenAiChat => "openai-chat",
        OpenAiResponses => "openai-responses",
        BuiltinChat => "builtin_chat",
    }
}

/// 一条请求事件(零内容):字段即全部 wire 键,新增字段前先过隐私口径。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RequestEvent {
    pub schema_version: u16,
    pub request_id: String,
    /// RFC3339 UTC(毫秒精度)。
    pub ts: String,
    pub app_version: String,
    pub rule_version: String,
    pub agent: String,
    /// 实际路由的 `<provider_id>:<model_id>`。
    pub route_entry: String,
    /// 入站协议(`protocol_label`)。
    pub protocol: String,
    pub stream: bool,
    /// 被改写(令牌化 / 重建)的**唯一字段路径**计数(同字段多命中只计 1;
    /// 空路径的命中每个单独计 1)。
    pub transformed_fields: u64,
    /// 类别 → 命中次数(零内容:只有类别名与计数)。
    pub category_counts: BTreeMap<String, u64>,
    /// 请求内被保护的既有占位符段数。
    pub existing_placeholders: u64,
    /// 逐字节保真的内联媒体字段数。
    pub media_preserved: u64,
    /// 精确媒体校验失败被拒的字段数(首个失败即拒整个请求,故实际恒为 0/1)。
    pub media_rejected: u64,
    /// 入站响应流里精确还原的令牌次数。
    pub restored_exact: u64,
    /// 结局(固定短码,单一来源 = `server.rs::request_outcome`):
    /// `completed` / `upstream_error` / `client_aborted` / `media_rejected` /
    /// `tokenize_rejected` / `no_credential`(路由缺可用凭据 —— 2026-10-27
    /// 起 ChatGPT 订阅缺账号身份时请求零上游)/ `internal_error`(网关侧
    /// 失败:适配请求转换失败、非流式读上游 / 构造响应失败等,均已可达)。
    pub outcome: String,
    /// 上游 HTTP 状态码(请求未到达上游时为 None)。
    pub upstream_status: Option<u16>,
    /// 旧事件没有阶段计时。字段都是本机时间偏移、计数或固定标签。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<RequestTiming>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RequestTiming {
    pub request_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    pub upstream_attempts: u32,
    pub upstream_headers_ms: u64,
    pub total_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_refresh_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokenizer_wait_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_attempt_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_upstream_body_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_downstream_body_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

#[cfg(test)]
fn events_file(dir: &Path) -> PathBuf {
    dir.join(REQUEST_EVENTS_FILE_NAME)
}

/// append / 淘汰重写 / 清除 / 读共用一把锁(独立于 privacy_log 的锁)。
fn lock() -> &'static std::sync::Mutex<()> {
    static L: std::sync::Mutex<()> = std::sync::Mutex::new(());
    &L
}

#[cfg(test)]
pub(super) fn hold_writer_for_test() -> std::sync::MutexGuard<'static, ()> {
    lock().lock().unwrap_or_else(|e| e.into_inner())
}

/// 事件数缓存 **per-dir**(与 privacy_log 同款隔离理由:测试并行 + tempdir)。
fn count_cache() -> &'static std::sync::Mutex<
    HashMap<
        PathBuf,
        (
            super::jsonl::DirectoryIdentity,
            super::jsonl::FileStamp,
            u64,
        ),
    >,
> {
    static C: std::sync::LazyLock<
        std::sync::Mutex<
            HashMap<
                PathBuf,
                (
                    super::jsonl::DirectoryIdentity,
                    super::jsonl::FileStamp,
                    u64,
                ),
            >,
        >,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
    &C
}

fn cached_count(
    dir: &Path,
    identity: &super::jsonl::DirectoryIdentity,
) -> Option<(u64, super::jsonl::FileStamp)> {
    count_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(dir)
        .and_then(|(cached, stamp, count)| {
            cached.same_as(identity).then(|| (*count, stamp.clone()))
        })
}

fn set_count(
    dir: &Path,
    identity: super::jsonl::DirectoryIdentity,
    stamp: super::jsonl::FileStamp,
    count: u64,
) {
    let mut cache = count_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 64 && !cache.contains_key(dir) {
        cache.clear();
    }
    cache.insert(dir.to_path_buf(), (identity, stamp, count));
}

pub(super) fn invalidate_count_cache(dir: &Path) {
    count_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(dir);
}

fn read_events(dir: &Path) -> io::Result<Vec<RequestEvent>> {
    let Some(log) = super::jsonl::BoundLog::open(dir, REQUEST_EVENTS_FILE_NAME, false)? else {
        return Ok(Vec::new());
    };
    read_bound_events(&log)
}

fn read_bound_events(log: &super::jsonl::BoundLog) -> io::Result<Vec<RequestEvent>> {
    let now = chrono::Utc::now();
    super::jsonl::read_event_records(log, REQUEST_MAX_EVENTS, |event: &RequestEvent| {
        !is_expired(&event.ts, now)
    })
}

/// ts 是否超保留窗。解析失败保守视为未过期(与 privacy_log 同口径:本仓
/// 写入的 ts 恒为 RFC3339,解析失败只可能来自被外部改写的文件)。
fn is_expired(ts: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|t| (now - t.with_timezone(&chrono::Utc)).num_days() > REQUEST_KEEP_DAYS as i64)
        .unwrap_or(false)
}

/// 追加一条事件(生产上限)。
pub fn append(dir: &Path, ev: &RequestEvent) -> io::Result<()> {
    append_with_limits(dir, ev, RequestLogLimits::default())
}

/// 后台写入沿用请求开始时的全量清除代次。
pub fn append_at_generation(dir: &Path, ev: &RequestEvent, generation: u64) -> io::Result<()> {
    append_event(dir, ev, RequestLogLimits::default(), Some(generation))
}

/// 追加一条事件;写入前按需批量淘汰(满额时淘汰最旧一批 + 顺手清过期行,
/// 整文件原子重写)。
pub fn append_with_limits(
    dir: &Path,
    ev: &RequestEvent,
    limits: RequestLogLimits,
) -> io::Result<()> {
    append_event(dir, ev, limits, None)
}

fn append_event(
    dir: &Path,
    ev: &RequestEvent,
    limits: RequestLogLimits,
    generation: Option<u64>,
) -> io::Result<()> {
    let _g = lock().lock().unwrap_or_else(|e| e.into_inner());
    if generation
        .is_some_and(|expected| !super::privacy_log::accepts_write_generation(dir, expected))
    {
        return Ok(());
    }
    // append 与淘汰重写共用此前置:冷目录与既有目录都收敛到 0o700,
    // 不能依赖 JSONL 内部的默认 umask 建目录。
    let log = super::jsonl::BoundLog::open(dir, REQUEST_EVENTS_FILE_NAME, true)?
        .expect("write directory exists");
    let identity = log.identity();
    let now = chrono::Utc::now();
    match super::jsonl::append_event_record(
        &log,
        ev,
        cached_count(dir, &identity),
        limits.max_events,
        limits.evict_batch,
        |event| !is_expired(&event.ts, now),
    ) {
        Ok((count, stamp)) => {
            if let Some(stamp) = stamp {
                set_count(dir, identity, stamp, count);
            } else {
                invalidate_count_cache(dir);
            }
            Ok(())
        }
        Err(error) => {
            // 写入可能留下完整 JSON 却缺少末尾换行，下次按盘面重新计数。
            invalidate_count_cache(dir);
            Err(error)
        }
    }
}

/// 过滤条件(查询 / 统计共用)。维度精确匹配;时间窗为闭开区间
/// `[since, until)`;边界解析失败 = 该侧不设限(与 privacy_log 读取侧
/// 同口径 —— 本模块没有删除路径,无需删除侧 fail-closed)。
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct RequestEventFilter {
    pub agent: Option<String>,
    pub route_entry: Option<String>,
    pub app_version: Option<String>,
    pub outcome: Option<String>,
    /// 媒体维度(2026-10-27 Task 7 fix round 1,spec §10.3):短码
    /// `preserved`(有逐字节保真的内联媒体)/ `rejected`(有精确媒体校验被拒
    /// 的字段)/ `none`(两者计数都为 0)。**未知短码匹配不到任何事件** ——
    /// 静默忽略会让「筛了却没生效」看起来像筛到了全部。
    pub media: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
}

impl RequestEventFilter {
    fn matches_dimensions(&self, e: &RequestEvent) -> bool {
        if let Some(v) = &self.agent {
            if &e.agent != v {
                return false;
            }
        }
        if let Some(v) = &self.route_entry {
            if &e.route_entry != v {
                return false;
            }
        }
        if let Some(v) = &self.app_version {
            if &e.app_version != v {
                return false;
            }
        }
        if let Some(v) = &self.outcome {
            if &e.outcome != v {
                return false;
            }
        }
        if let Some(v) = &self.media {
            let hit = match v.as_str() {
                "preserved" => e.media_preserved > 0,
                "rejected" => e.media_rejected > 0,
                "none" => e.media_preserved == 0 && e.media_rejected == 0,
                // 未知短码 fail-closed:匹配不到任何事件。
                _ => false,
            };
            if !hit {
                return false;
            }
        }
        true
    }

    fn in_window(&self, e: &RequestEvent) -> bool {
        if self.since.is_none() && self.until.is_none() {
            return true;
        }
        // 事件 ts 解析失败 → 保守计入(与 is_expired 同款口径)。
        let Some(ts) = parse_boundary(Some(e.ts.as_str())) else {
            return true;
        };
        if let Some(s) = parse_boundary(self.since.as_deref()) {
            if ts < s {
                return false;
            }
        }
        if let Some(u) = parse_boundary(self.until.as_deref()) {
            if ts >= u {
                return false;
            }
        }
        true
    }
}

fn parse_boundary(raw: Option<&str>) -> Option<chrono::DateTime<chrono::Utc>> {
    let s = raw.map(str::trim).filter(|s| !s.is_empty())?;
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&chrono::Utc))
}

/// 按过滤条件读出事件:维度过滤 + 时间窗 + 30 天过期过滤,返回文件顺序
/// (旧→新)。
pub fn events(dir: &Path, filter: &RequestEventFilter) -> io::Result<Vec<RequestEvent>> {
    let _g = lock().lock().unwrap_or_else(|e| e.into_inner());
    Ok(read_events(dir)?
        .into_iter()
        .filter(|e| filter.matches_dimensions(e) && filter.in_window(e))
        .collect())
}

/// 请求事件聚合统计(零内容:纯计数)。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RequestStats {
    /// 窗口内事件条数(含无命中请求 —— 分母必须反映真实流量)。
    pub total: u64,
    /// `transformed_fields > 0` 的事件数。
    pub transformed: u64,
    /// 上游状态码 ∈ [400, 499] 的事件数。
    pub upstream_4xx: u64,
    /// `restored_exact` 之和。
    pub restored_exact: u64,
}

/// 全量统计(无过滤)。
pub fn stats(dir: &Path) -> io::Result<RequestStats> {
    stats_filtered(dir, &RequestEventFilter::default())
}

/// 按过滤条件的统计。
pub fn stats_filtered(dir: &Path, filter: &RequestEventFilter) -> io::Result<RequestStats> {
    let mut s = RequestStats::default();
    for e in events(dir, filter)? {
        s.total += 1;
        if e.transformed_fields > 0 {
            s.transformed += 1;
        }
        if e.upstream_status.is_some_and(|c| (400..=499).contains(&c)) {
            s.upstream_4xx += 1;
        }
        s.restored_exact += e.restored_exact;
    }
    Ok(s)
}

/// 全量清空:原子写空文件,返回被清除的事件数(读取口径,过期事件不计)。
/// 冷路径先按 0o700 建目录(与 privacy_log::clear 同款收口)。
pub fn clear(dir: &Path) -> io::Result<usize> {
    let _g = lock().lock().unwrap_or_else(|e| e.into_inner());
    let log = super::jsonl::BoundLog::open(dir, REQUEST_EVENTS_FILE_NAME, true)?
        .expect("write directory exists");
    clear_bound_locked(dir, &log)
}

pub(super) fn clear_in_directory(dir: &Path, root: &super::jsonl::BoundLog) -> io::Result<usize> {
    let _guard = lock().lock().unwrap_or_else(|e| e.into_inner());
    let log = root.sibling(REQUEST_EVENTS_FILE_NAME)?;
    clear_bound_locked(dir, &log)
}

fn clear_bound_locked(dir: &Path, log: &super::jsonl::BoundLog) -> io::Result<usize> {
    let count = read_bound_events(log)?.len();
    log.clear()?;
    invalidate_count_cache(dir);
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[cfg(unix)]
    #[test]
    fn replacement_directory_does_not_reuse_cached_count() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("gateway");
        let replacement = root.path().join("replacement");
        let limits = RequestLogLimits {
            max_events: 2,
            evict_batch: 1,
        };
        append_with_limits(&dir, &ev("old", &ts_days_ago(0)), limits).unwrap();
        append_with_limits(&replacement, &ev("one", &ts_days_ago(0)), limits).unwrap();
        append_with_limits(&replacement, &ev("two", &ts_days_ago(0)), limits).unwrap();
        std::fs::rename(&dir, root.path().join("prior")).unwrap();
        std::fs::rename(&replacement, &dir).unwrap();
        append_with_limits(&dir, &ev("three", &ts_days_ago(0)), limits).unwrap();
        let ids: Vec<_> = read_events(&dir)
            .unwrap()
            .into_iter()
            .map(|event| event.request_id)
            .collect();
        assert_eq!(ids, ["two", "three"]);
    }

    #[test]
    fn external_file_edits_and_replacement_invalidate_count() {
        for replace in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let limits = RequestLogLimits {
                max_events: 2,
                evict_batch: 1,
            };
            let ts = ts_days_ago(0);
            append_with_limits(dir.path(), &ev("old", &ts), limits).unwrap();
            let path = events_file(dir.path());
            let replacement = dir.path().join("replacement");
            let target = if replace { &replacement } else { &path };
            if replace {
                super::super::jsonl::append_records(target, &[ev("one", &ts), ev("two", &ts)])
                    .unwrap();
                std::fs::rename(target, &path).unwrap();
            } else {
                super::super::jsonl::append_records(target, &[ev("two", &ts)]).unwrap();
            }
            append_with_limits(dir.path(), &ev("three", &ts), limits).unwrap();
            let ids: Vec<_> = read_events(dir.path())
                .unwrap()
                .into_iter()
                .map(|event| event.request_id)
                .collect();
            assert_eq!(ids, ["two", "three"], "replace={replace}");
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn same_length_overwrite_with_restored_mtime_invalidates_count() {
        let dir = tempfile::tempdir().unwrap();
        let limits = RequestLogLimits {
            max_events: 3,
            evict_batch: 1,
        };
        let ts = ts_days_ago(0);
        let path = events_file(dir.path());
        let mut first = serde_json::to_vec(&ev("old", &ts)).unwrap();
        first.extend(std::iter::repeat_n(b' ', 4096));
        first.push(b'\n');
        std::fs::write(&path, first).unwrap();
        append_with_limits(dir.path(), &ev("cached", &ts), limits).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let before_stamp = super::super::jsonl::test_file_stamp(&path);
        super::super::jsonl::wait_for_change_time_tick(dir.path(), &path);
        let mut replacement = Vec::new();
        for id in ["one", "two", "three"] {
            serde_json::to_writer(&mut replacement, &ev(id, &ts)).unwrap();
            replacement.push(b'\n');
        }
        assert!(replacement.len() < metadata.len() as usize);
        replacement.resize(metadata.len() as usize, b' ');
        std::fs::write(&path, &replacement).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(metadata.modified().unwrap()))
            .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            metadata.modified().unwrap()
        );
        let after_stamp = super::super::jsonl::test_file_stamp(&path);
        super::super::jsonl::assert_stamp_differs_only_by_change_time(&before_stamp, &after_stamp);
        drop((before_stamp, after_stamp));
        append_with_limits(dir.path(), &ev("four", &ts), limits).unwrap();
        let ids: Vec<_> = read_events(dir.path())
            .unwrap()
            .into_iter()
            .map(|event| event.request_id)
            .collect();
        assert_eq!(ids, ["two", "three", "four"]);
    }

    /// 近期 ts(相对当前时刻,无绝对墙钟阈值)。
    fn ts_days_ago(days: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::days(days))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    /// 最小无命中 completed 事件(维度可覆写)。
    fn ev(id: &str, ts: &str) -> RequestEvent {
        RequestEvent {
            schema_version: REQUEST_EVENT_SCHEMA_VERSION,
            request_id: id.into(),
            ts: ts.into(),
            app_version: "3.2.1".into(),
            rule_version: RULE_VERSION.into(),
            agent: "claude-code".into(),
            route_entry: "p_a:m1".into(),
            protocol: "anthropic".into(),
            stream: true,
            transformed_fields: 0,
            category_counts: Default::default(),
            existing_placeholders: 0,
            media_preserved: 0,
            media_rejected: 0,
            restored_exact: 0,
            outcome: "completed".into(),
            upstream_status: Some(200),
            timing: None,
        }
    }

    fn events(dir: &Path, filter: &RequestEventFilter) -> Vec<RequestEvent> {
        super::events(dir, filter).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn symlink_log_rejects_query_quota_append_and_clear() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let path = events_file(dir.path());
        let target = dir.path().join("target");
        let old = ev("old", &ts_days_ago(0));
        let bytes = serde_json::to_vec(&old).unwrap();
        std::fs::write(&target, &bytes).unwrap();
        symlink(&target, &path).unwrap();
        assert!(super::events(dir.path(), &RequestEventFilter::default()).is_err());
        let limits = RequestLogLimits {
            max_events: 1,
            evict_batch: 1,
        };
        assert!(append_with_limits(dir.path(), &ev("new", &ts_days_ago(0)), limits).is_err());
        assert!(clear(dir.path()).is_err());
        assert!(std::fs::symlink_metadata(path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(target).unwrap(), bytes);
    }

    #[cfg(windows)]
    #[test]
    fn windows_reparse_log_rejects_query_quota_append_and_clear() {
        use super::super::jsonl::{create_junction, is_reparse_point, try_create_file_symlink};

        let dir = tempfile::tempdir().unwrap();
        let path = events_file(dir.path());
        let target_dir = dir.path().join("target-dir");
        std::fs::create_dir(&target_dir).unwrap();
        let sentinel = target_dir.join("sentinel");
        std::fs::write(&sentinel, b"outside").unwrap();
        create_junction(&target_dir, &path);

        let limits = RequestLogLimits {
            max_events: 1,
            evict_batch: 1,
        };
        let assert_all_rejected = || {
            assert!(super::events(dir.path(), &RequestEventFilter::default()).is_err());
            assert!(stats(dir.path()).is_err());
            assert!(append_with_limits(dir.path(), &ev("new", &ts_days_ago(0)), limits).is_err());
            assert!(clear(dir.path()).is_err());
        };

        assert_all_rejected();
        assert!(is_reparse_point(&path));
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"outside");

        // 悬空 junction 同样不得被误当成缺失日志。
        std::fs::remove_dir_all(&target_dir).unwrap();
        assert_all_rejected();
        assert!(is_reparse_point(&path));
        assert!(!target_dir.exists());
        std::fs::remove_dir(&path).unwrap();

        let target_file = dir.path().join("target");
        let old = ev("old", &ts_days_ago(0));
        let bytes = serde_json::to_vec(&old).unwrap();
        std::fs::write(&target_file, &bytes).unwrap();
        if try_create_file_symlink(&target_file, &path) {
            assert_all_rejected();
            assert!(is_reparse_point(&path));
            assert_eq!(std::fs::read(&target_file).unwrap(), bytes);
            std::fs::remove_file(&path).unwrap();

            let missing = dir.path().join("missing");
            assert!(try_create_file_symlink(&missing, &path));
            assert_all_rejected();
            assert!(is_reparse_point(&path));
            assert!(!missing.exists());
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn rule_version_is_the_fixed_actions_v3_constant() {
        assert_eq!(RULE_VERSION, "gateway-privacy-actions-v3");
    }

    #[test]
    fn request_event_wire_has_no_content_keys() {
        // 零内容硬不变量(spec §10.2):序列化后顶层键不得含原文 / 令牌 /
        // 完整字段路径 / 消息体。先解析成 Value 再查键 —— 不对整段 JSON
        // 搜 "token"(合法类别名 `user-token` 会误命中)。
        let mut e = ev("r1", &ts_days_ago(0));
        e.transformed_fields = 2;
        e.category_counts.insert("user-token".into(), 1); // 合法类别名,含 "token" 子串
        e.category_counts.insert("email".into(), 1);
        let text = serde_json::to_string(&e).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let obj = v.as_object().unwrap();
        for banned in ["original", "token", "field_path", "messages", "body"] {
            assert!(!obj.contains_key(banned), "顶层键不得含 {banned}: {text}");
        }
        // 往返:反序列化回同一形状。
        let back: RequestEvent = serde_json::from_str(&text).unwrap();
        assert_eq!(back.request_id, "r1");
        assert_eq!(back.category_counts.get("user-token"), Some(&1));
        assert!(back.timing.is_none(), "历史请求事件缺少计时仍可读");

        e.timing = Some(RequestTiming {
            adapter: Some("responses_to_chat".into()),
            total_ms: 17,
            ..Default::default()
        });
        let new = serde_json::to_value(&e).unwrap();
        assert_eq!(new["timing"]["total_ms"], 17);
        assert!(new["timing"].get("reasoning_tokens").is_none());
    }

    #[test]
    fn new_request_id_is_unique_and_uuid_shaped() {
        let a = new_request_id();
        let b = new_request_id();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36, "uuid v4 标准形态: {a}");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
    }

    #[test]
    fn no_hit_request_still_counts_in_stats_denominator() {
        let dir = tempfile::tempdir().unwrap();
        // 无命中请求(transformed_fields = 0)也要产生事件与统计分母。
        append(dir.path(), &ev("r1", &ts_days_ago(0))).unwrap();
        let s = stats(dir.path()).unwrap();
        assert_eq!(s.total, 1, "无命中请求计入 total 分母");
        assert_eq!(s.transformed, 0);
        assert_eq!(s.upstream_4xx, 0);
        assert_eq!(s.restored_exact, 0);

        let mut e2 = ev("r2", &ts_days_ago(0));
        e2.transformed_fields = 3;
        e2.restored_exact = 2;
        e2.upstream_status = Some(429);
        append(dir.path(), &e2).unwrap();
        let mut e3 = ev("r3", &ts_days_ago(0));
        e3.transformed_fields = 1;
        e3.restored_exact = 1;
        e3.upstream_status = Some(400);
        e3.outcome = "upstream_error".into();
        append(dir.path(), &e3).unwrap();
        let s = stats(dir.path()).unwrap();
        assert_eq!(s.total, 3);
        assert_eq!(s.transformed, 2);
        assert_eq!(s.upstream_4xx, 2, "400 与 429 都算 4xx");
        assert_eq!(s.restored_exact, 3);
    }

    #[test]
    fn events_filter_matches_dimensions_and_half_open_window() {
        let dir = tempfile::tempdir().unwrap();
        // 固定日期 fixture 会随保留窗口(REQUEST_KEEP_DAYS)漂移而失效;
        // 统一锚定当前 UTC 时刻,样本取最近 3 / 2 / 1 天(远离 30 天边缘)。
        let now = chrono::Utc::now();
        let ts = |days: i64| {
            (now - chrono::Duration::days(days))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let mut a = ev("a", &ts(3));
        a.agent = "claude-code".into();
        a.app_version = "3.2.0".into();
        append(dir.path(), &a).unwrap();
        let mut b = ev("b", &ts(2));
        b.agent = "kimi-code".into();
        b.outcome = "upstream_error".into();
        append(dir.path(), &b).unwrap();
        let c = ev("c", &ts(1));
        append(dir.path(), &c).unwrap();

        let f = RequestEventFilter {
            agent: Some("kimi-code".into()),
            ..Default::default()
        };
        let got = events(dir.path(), &f);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].request_id, "b");

        let f = RequestEventFilter {
            outcome: Some("upstream_error".into()),
            ..Default::default()
        };
        assert_eq!(events(dir.path(), &f).len(), 1);
        let f = RequestEventFilter {
            app_version: Some("3.2.0".into()),
            ..Default::default()
        };
        assert_eq!(events(dir.path(), &f)[0].request_id, "a");
        let f = RequestEventFilter {
            route_entry: Some("p_a:m9".into()),
            ..Default::default()
        };
        assert!(events(dir.path(), &f).is_empty());

        // [since, until):since 含、until 不含(与 privacy_log 同口径);
        // 边界复用 b、c 的精确写入时间串。
        let f = RequestEventFilter {
            since: Some(ts(2)),
            until: Some(ts(1)),
            ..Default::default()
        };
        let got = events(dir.path(), &f);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].request_id, "b");
    }

    /// 媒体维度(2026-10-27 Task 7 fix round 1,spec §10.3「媒体保留 / 媒体
    /// 拒绝」筛选):`preserved` / `rejected` 看各自计数 > 0,`none` = 两者都为
    /// 0;未知短码**匹配不到任何事件**(fail-closed —— 静默忽略会让「筛了却
    /// 没生效」看起来像筛到了全部)。统计口径与列表同源。
    #[test]
    fn media_filter_matches_preserved_rejected_and_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut preserved = ev("p", &ts_days_ago(0));
        preserved.media_preserved = 2;
        append(dir.path(), &preserved).unwrap();
        let mut rejected = ev("r", &ts_days_ago(0));
        rejected.media_rejected = 1;
        append(dir.path(), &rejected).unwrap();
        // 同时有保留与拒绝的请求:两个维度都能筛到它。
        let mut both = ev("b", &ts_days_ago(0));
        both.media_preserved = 1;
        both.media_rejected = 1;
        append(dir.path(), &both).unwrap();
        append(dir.path(), &ev("n", &ts_days_ago(0))).unwrap();

        let picked = |code: &str| -> Vec<String> {
            events(
                dir.path(),
                &RequestEventFilter {
                    media: Some(code.into()),
                    ..Default::default()
                },
            )
            .into_iter()
            .map(|e| e.request_id)
            .collect()
        };
        assert_eq!(picked("preserved"), vec!["p".to_string(), "b".to_string()]);
        assert_eq!(picked("rejected"), vec!["r".to_string(), "b".to_string()]);
        assert_eq!(picked("none"), vec!["n".to_string()]);
        assert!(picked("bogus").is_empty(), "未知短码 fail-closed");

        // 不设媒体条件 = 不设限。
        assert_eq!(events(dir.path(), &RequestEventFilter::default()).len(), 4);

        // 指标与列表同源:同一筛选下 total 必须等于事件条数。
        let only_preserved = RequestEventFilter {
            media: Some("preserved".into()),
            ..Default::default()
        };
        assert_eq!(
            stats_filtered(dir.path(), &only_preserved).unwrap().total,
            2
        );
    }

    #[test]
    fn batch_eviction_drops_oldest_batch_when_full() {
        // 测试常量 MAX=20 / BATCH=5(生产 20000 / 1000):满 20 后批量淘汰
        // 最旧 5 条再追加,避免每个请求都整文件重写。
        let dir = tempfile::tempdir().unwrap();
        let limits = RequestLogLimits {
            max_events: 20,
            evict_batch: 5,
        };
        let ts = ts_days_ago(0);
        for i in 0..20 {
            append_with_limits(dir.path(), &ev(&format!("e{i}"), &ts), limits).unwrap();
        }
        assert_eq!(events(dir.path(), &RequestEventFilter::default()).len(), 20);

        // 第 21 条触发批量淘汰:最旧 5 条(e0..e4)出列,不是只淘汰 1 条。
        append_with_limits(dir.path(), &ev("e20", &ts), limits).unwrap();
        let got = events(dir.path(), &RequestEventFilter::default());
        assert_eq!(got.len(), 16, "批量淘汰 5 条后追加 1 条: {got:?}");
        assert_eq!(got[0].request_id, "e5", "最旧一批被淘汰");
        assert_eq!(got.last().unwrap().request_id, "e20");

        // 淘汰后的 4 条追加不再触发重写(批量的意义:留出整批余量)。
        for i in 21..25 {
            append_with_limits(dir.path(), &ev(&format!("e{i}"), &ts), limits).unwrap();
        }
        let got = events(dir.path(), &RequestEventFilter::default());
        assert_eq!(got.len(), 20);
        assert_eq!(got[0].request_id, "e5", "余量内追加不得再淘汰");

        // 再次满额 → 再批量淘汰最旧 5 条。
        append_with_limits(dir.path(), &ev("e25", &ts), limits).unwrap();
        let got = events(dir.path(), &RequestEventFilter::default());
        assert_eq!(got.len(), 16);
        assert_eq!(got[0].request_id, "e10");
    }

    #[test]
    fn expired_events_filtered_on_read_and_dropped_on_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let limits = RequestLogLimits {
            max_events: 20,
            evict_batch: 5,
        };
        // 31 天前 = 超 30 天保留窗(相对当前时刻推导,无墙钟阈值)。
        append_with_limits(dir.path(), &ev("old", &ts_days_ago(31)), limits).unwrap();
        append_with_limits(dir.path(), &ev("new", &ts_days_ago(0)), limits).unwrap();
        let got = events(dir.path(), &RequestEventFilter::default());
        assert_eq!(got.len(), 1, "过期事件读取侧不可见");
        assert_eq!(stats(dir.path()).unwrap().total, 1);

        // 淘汰重写顺手物理清除过期行:填满触发一次批量淘汰。
        let ts = ts_days_ago(0);
        for i in 0..20 {
            append_with_limits(dir.path(), &ev(&format!("f{i}"), &ts), limits).unwrap();
        }
        let text = std::fs::read_to_string(dir.path().join(REQUEST_EVENTS_FILE_NAME)).unwrap();
        assert!(!text.contains("\"old\""), "过期行在重写时物理清除: {text}");
    }

    #[test]
    fn clear_wipes_events_and_reports_count() {
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), &ev("r1", &ts_days_ago(0))).unwrap();
        append(dir.path(), &ev("r2", &ts_days_ago(0))).unwrap();
        let n = clear(dir.path()).unwrap();
        assert_eq!(n, 2);
        assert!(events(dir.path(), &RequestEventFilter::default()).is_empty());
        assert_eq!(stats(dir.path()).unwrap().total, 0);
        // 清空后仍可继续写。
        append(dir.path(), &ev("r3", &ts_days_ago(0))).unwrap();
        assert_eq!(stats(dir.path()).unwrap().total, 1);
    }

    #[cfg(unix)]
    #[test]
    fn writes_are_0600_and_cold_dirs_are_0700() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cold = dir.path().join("nested").join("cold-gateway");
        append(&cold, &ev("r1", &ts_days_ago(0))).unwrap();
        let mode = cold
            .join(REQUEST_EVENTS_FILE_NAME)
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "事件文件必须 0o600");
        assert_eq!(
            cold.metadata().unwrap().permissions().mode() & 0o777,
            0o700,
            "冷 append 必须递归创建并收紧目录"
        );

        std::fs::set_permissions(&cold, std::fs::Permissions::from_mode(0o755)).unwrap();
        append(&cold, &ev("r2", &ts_days_ago(0))).unwrap();
        assert_eq!(
            cold.metadata().unwrap().permissions().mode() & 0o777,
            0o700,
            "追加时必须纠正既有目录的过宽权限"
        );

        let cold_clear = dir.path().join("cold-clear");
        assert_eq!(clear(&cold_clear).unwrap(), 0);
        assert_eq!(
            cold_clear.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    #[test]
    fn cleared_request_log_excludes_queued_old_events() {
        let dir = tempfile::tempdir().unwrap();
        let ts = ts_days_ago(0);
        let old = crate::gateway::privacy_log::write_generation(dir.path());
        append_at_generation(dir.path(), &ev("before", &ts), old).unwrap();
        crate::gateway::privacy_log::clear(dir.path()).unwrap();
        clear(dir.path()).unwrap();
        let current = crate::gateway::privacy_log::write_generation(dir.path());
        append_at_generation(dir.path(), &ev("stale", &ts), old).unwrap();
        append_at_generation(dir.path(), &ev("fresh", &ts), current).unwrap();
        let records = super::events(dir.path(), &RequestEventFilter::default()).unwrap();
        assert_eq!(
            records
                .iter()
                .map(|event| event.request_id.as_str())
                .collect::<Vec<_>>(),
            ["fresh"]
        );
    }

    #[test]
    fn append_preserves_valid_events_around_torn_and_unterminated_lines() {
        let ts = ts_days_ago(0);
        for torn in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut bytes = serde_json::to_vec(&ev("old", &ts)).unwrap();
            if torn {
                bytes.extend_from_slice(b"\n{\"request_id\":\"\xe2\x82");
            }
            std::fs::write(events_file(dir.path()), bytes).unwrap();
            let filter = RequestEventFilter::default();
            assert_eq!(
                super::events(dir.path(), &filter).unwrap()[0].request_id,
                "old"
            );
            append(dir.path(), &ev("new", &ts)).unwrap();
            let events = super::events(dir.path(), &filter).unwrap();
            assert_eq!(
                events
                    .iter()
                    .map(|e| e.request_id.as_str())
                    .collect::<Vec<_>>(),
                ["old", "new"]
            );
        }
    }

    #[test]
    fn append_compacts_an_over_budget_legacy_file_below_the_row_limit() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let ts = ts_days_ago(0);
        let path = events_file(dir.path());
        let limit = super::super::jsonl::EVENT_LOG_MAX_BYTES as u64;
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(limit + 1).unwrap();
        drop(file);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"\n").unwrap();
        serde_json::to_writer(&mut file, &ev("old", &ts)).unwrap();
        drop(file);

        append(dir.path(), &ev("new", &ts)).unwrap();

        assert!(std::fs::metadata(&path).unwrap().len() <= limit);
        let records = super::events(dir.path(), &RequestEventFilter::default()).unwrap();
        assert_eq!(
            records
                .iter()
                .map(|record| record.request_id.as_str())
                .collect::<Vec<_>>(),
            ["old", "new"]
        );
    }
}
