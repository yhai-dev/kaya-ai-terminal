//! 协议兼容性零内容事件:只记录字段定位、命中类别和降级决策。
//!
//! 结构上不保存原文、令牌、真值、消息体或上游错误正文。事件只写本机
//! `~/.kaya/gateway/compatibility-events.jsonl`,通过 request_id 与请求
//! 事件关联;不进 app_log、审计、LLM 上下文或网络。保留窗口 30 天，
//! 最多 5000 条、32 MiB。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

pub const COMPATIBILITY_EVENT_SCHEMA_VERSION: u16 = 1;
pub const COMPATIBILITY_EVENTS_FILE_NAME: &str = "compatibility-events.jsonl";
pub const COMPATIBILITY_KEEP_DAYS: u32 = 30;
pub const COMPATIBILITY_MAX_EVENTS: u64 = 5000;
pub const COMPATIBILITY_EVICT_BATCH: u64 = 500;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CompatibilityEvent {
    pub schema_version: u16,
    pub request_id: String,
    pub ts: String,
    pub app_version: String,
    pub rule_version: String,
    pub agent: String,
    pub route_entry: String,
    pub protocol: String,
    pub field_path: String,
    pub content_kind: String,
    pub category: String,
    pub action: String,
    pub decision_reason: String,
    pub fallback_decision: String,
    pub retry_outcome: String,
}

#[derive(Clone, Copy, Debug)]
pub struct CompatibilityLogLimits {
    pub max_events: u64,
    pub evict_batch: u64,
}

impl Default for CompatibilityLogLimits {
    fn default() -> Self {
        Self {
            max_events: COMPATIBILITY_MAX_EVENTS,
            evict_batch: COMPATIBILITY_EVICT_BATCH,
        }
    }
}

#[cfg(test)]
fn events_file(dir: &Path) -> PathBuf {
    dir.join(COMPATIBILITY_EVENTS_FILE_NAME)
}

fn lock() -> &'static std::sync::Mutex<()> {
    static L: std::sync::Mutex<()> = std::sync::Mutex::new(());
    &L
}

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

fn read_events(dir: &Path) -> io::Result<Vec<CompatibilityEvent>> {
    let Some(log) = super::jsonl::BoundLog::open(dir, COMPATIBILITY_EVENTS_FILE_NAME, false)?
    else {
        return Ok(Vec::new());
    };
    read_bound_events(&log)
}

fn read_bound_events(log: &super::jsonl::BoundLog) -> io::Result<Vec<CompatibilityEvent>> {
    let now = chrono::Utc::now();
    super::jsonl::read_event_records(
        log,
        COMPATIBILITY_MAX_EVENTS,
        |event: &CompatibilityEvent| !is_expired(&event.ts, now),
    )
}

fn is_expired(ts: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|t| (now - t.with_timezone(&chrono::Utc)).num_days() > COMPATIBILITY_KEEP_DAYS as i64)
        .unwrap_or(false)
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

pub fn append(dir: &Path, event: &CompatibilityEvent) -> io::Result<()> {
    append_with_limits(dir, event, CompatibilityLogLimits::default())
}

/// 后台写入沿用请求开始时的全量清除代次。
pub fn append_at_generation(
    dir: &Path,
    event: &CompatibilityEvent,
    generation: u64,
) -> io::Result<()> {
    append_event(
        dir,
        event,
        CompatibilityLogLimits::default(),
        Some(generation),
    )
}

pub fn append_with_limits(
    dir: &Path,
    event: &CompatibilityEvent,
    limits: CompatibilityLogLimits,
) -> io::Result<()> {
    append_event(dir, event, limits, None)
}

fn append_event(
    dir: &Path,
    event: &CompatibilityEvent,
    limits: CompatibilityLogLimits,
    generation: Option<u64>,
) -> io::Result<()> {
    let _guard = lock().lock().unwrap_or_else(|e| e.into_inner());
    if generation
        .is_some_and(|expected| !super::privacy_log::accepts_write_generation(dir, expected))
    {
        return Ok(());
    }
    let log = super::jsonl::BoundLog::open(dir, COMPATIBILITY_EVENTS_FILE_NAME, true)?
        .expect("write directory exists");
    let identity = log.identity();
    let now = chrono::Utc::now();
    match super::jsonl::append_event_record(
        &log,
        event,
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
            invalidate_count_cache(dir);
            Err(error)
        }
    }
}

pub fn events(dir: &Path) -> io::Result<Vec<CompatibilityEvent>> {
    let _guard = lock().lock().unwrap_or_else(|e| e.into_inner());
    read_events(dir)
}

pub fn clear(dir: &Path) -> io::Result<usize> {
    let _guard = lock().lock().unwrap_or_else(|e| e.into_inner());
    let log = super::jsonl::BoundLog::open(dir, COMPATIBILITY_EVENTS_FILE_NAME, true)?
        .expect("write directory exists");
    clear_bound_locked(dir, &log)
}

pub(super) fn clear_in_directory(dir: &Path, root: &super::jsonl::BoundLog) -> io::Result<usize> {
    let _guard = lock().lock().unwrap_or_else(|e| e.into_inner());
    let log = root.sibling(COMPATIBILITY_EVENTS_FILE_NAME)?;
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

    #[cfg(unix)]
    #[test]
    fn replacement_directory_does_not_reuse_cached_count() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("gateway");
        let replacement = root.path().join("replacement");
        let limits = CompatibilityLogLimits {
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
            let limits = CompatibilityLogLimits {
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

    fn ts_days_ago(days: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::days(days))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn ev(id: &str, ts: &str) -> CompatibilityEvent {
        CompatibilityEvent {
            schema_version: COMPATIBILITY_EVENT_SCHEMA_VERSION,
            request_id: id.into(),
            ts: ts.into(),
            app_version: "test".into(),
            rule_version: crate::gateway::request_log::RULE_VERSION.into(),
            agent: "claude-code".into(),
            route_entry: "p:m".into(),
            protocol: "anthropic".into(),
            field_path: "/messages/0/content/0/thinking".into(),
            content_kind: "signed_thinking".into(),
            category: "aws-access-key".into(),
            action: "tokenized".into(),
            decision_reason: "named_secret_tokenized".into(),
            fallback_decision: "rejected_no_safe_fallback".into(),
            retry_outcome: "not_attempted".into(),
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn same_length_overwrite_with_restored_mtime_invalidates_count() {
        let dir = tempfile::tempdir().unwrap();
        let limits = CompatibilityLogLimits {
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
        assert!(events(dir.path()).is_err());
        let limits = CompatibilityLogLimits {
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

        let limits = CompatibilityLogLimits {
            max_events: 1,
            evict_batch: 1,
        };
        let assert_all_rejected = || {
            assert!(events(dir.path()).is_err());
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
    fn cleared_compatibility_log_excludes_queued_old_events() {
        let dir = tempfile::tempdir().unwrap();
        let ts = ts_days_ago(0);
        let old = crate::gateway::privacy_log::write_generation(dir.path());
        append_at_generation(dir.path(), &ev("before", &ts), old).unwrap();
        crate::gateway::privacy_log::clear(dir.path()).unwrap();
        clear(dir.path()).unwrap();
        let current = crate::gateway::privacy_log::write_generation(dir.path());
        append_at_generation(dir.path(), &ev("stale", &ts), old).unwrap();
        append_at_generation(dir.path(), &ev("fresh", &ts), current).unwrap();
        let records = events(dir.path()).unwrap();
        assert_eq!(
            records
                .iter()
                .map(|event| event.request_id.as_str())
                .collect::<Vec<_>>(),
            ["fresh"]
        );
    }

    #[test]
    fn append_preserves_valid_compatibility_events_after_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        let ts = ts_days_ago(0);
        let mut bytes = serde_json::to_vec(&ev("old", &ts)).unwrap();
        bytes.extend_from_slice(b"\n{\"request_id\":\"\xe2\x82");
        std::fs::write(events_file(dir.path()), bytes).unwrap();
        assert_eq!(events(dir.path()).unwrap()[0].request_id, "old");
        append(dir.path(), &ev("new", &ts)).unwrap();
        let events = events(dir.path()).unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.request_id.as_str())
                .collect::<Vec<_>>(),
            ["old", "new"]
        );
    }

    #[test]
    fn append_applies_the_physical_byte_limit_to_valid_escaped_events() {
        let dir = tempfile::tempdir().unwrap();
        let ts = ts_days_ago(0);
        let path = events_file(dir.path());
        let limit = super::super::jsonl::EVENT_LOG_MAX_BYTES as u64;
        let mut large = ev("large", &ts);
        large.route_entry = "\u{0001}".repeat(1024 * 1024);
        // Each route identifier is ~6 MiB on disk because of JSON escaping.
        for _ in 0..5 {
            append(dir.path(), &large).unwrap();
        }
        append(dir.path(), &ev("recent", &ts)).unwrap();
        append(dir.path(), &large).unwrap();

        assert!(std::fs::metadata(path).unwrap().len() <= limit);
        let records = events(dir.path()).unwrap();
        assert_eq!(records[records.len() - 2].request_id, "recent");
        assert_eq!(records.last().unwrap().request_id, "large");
    }

    #[test]
    fn wire_has_exact_zero_content_keys() {
        let text = serde_json::to_string(&ev("req-1", &ts_days_ago(0))).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let object = value.as_object().unwrap();
        assert_eq!(object.len(), 15, "{text}");
        for banned in [
            "original",
            "token",
            "truth",
            "body",
            "messages",
            "upstream_response",
        ] {
            assert!(!object.contains_key(banned), "{banned}: {text}");
        }
        let back: CompatibilityEvent = serde_json::from_str(&text).unwrap();
        assert_eq!(back.request_id, "req-1");
        assert_eq!(back.fallback_decision, "rejected_no_safe_fallback");
        assert_eq!(back.retry_outcome, "not_attempted");
    }

    #[test]
    fn batch_eviction_drops_oldest_batch() {
        let dir = tempfile::tempdir().unwrap();
        let limits = CompatibilityLogLimits {
            max_events: 20,
            evict_batch: 5,
        };
        let ts = ts_days_ago(0);
        for i in 0..20 {
            append_with_limits(dir.path(), &ev(&format!("e{i}"), &ts), limits).unwrap();
        }
        append_with_limits(dir.path(), &ev("e20", &ts), limits).unwrap();
        let got = events(dir.path()).unwrap();
        assert_eq!(got.len(), 16);
        assert_eq!(got[0].request_id, "e5");
        assert_eq!(got.last().unwrap().request_id, "e20");
    }

    #[test]
    fn count_io_failure_preserves_existing_log_path() {
        let dir = tempfile::tempdir().unwrap();
        let ts = ts_days_ago(0);
        let path = events_file(dir.path());
        std::fs::create_dir(&path).unwrap();
        let sentinel = path.join("existing");
        std::fs::write(&sentinel, b"unchanged").unwrap();

        let result = append(dir.path(), &ev("new", &ts));

        assert!(result.is_err(), "读取既有文件失败时不得继续追加");
        assert_eq!(std::fs::read(sentinel).unwrap(), b"unchanged");
    }

    #[test]
    fn count_failure_recovers_capacity_after_file_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let ts = ts_days_ago(0);
        let limits = CompatibilityLogLimits {
            max_events: 3,
            evict_batch: 1,
        };
        let valid = ["a", "b", "c"]
            .map(|id| serde_json::to_string(&ev(id, &ts)).unwrap() + "\n")
            .concat();
        let path = events_file(dir.path());
        std::fs::create_dir(&path).unwrap();
        assert!(append_with_limits(dir.path(), &ev("rejected", &ts), limits).is_err());

        // 模拟盘上文件恢复可读;失败的冷计数不能留下零缓存。
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(path, valid).unwrap();
        append_with_limits(dir.path(), &ev("new", &ts), limits).unwrap();

        let ids: Vec<_> = events(dir.path())
            .unwrap()
            .into_iter()
            .map(|event| event.request_id)
            .collect();
        assert_eq!(ids, ["b", "c", "new"]);
    }

    #[test]
    fn expired_events_are_invisible_and_physically_removed_on_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let limits = CompatibilityLogLimits {
            max_events: 20,
            evict_batch: 5,
        };
        append_with_limits(dir.path(), &ev("old", &ts_days_ago(31)), limits).unwrap();
        assert!(events(dir.path()).unwrap().is_empty());
        let ts = ts_days_ago(0);
        for i in 0..20 {
            append_with_limits(dir.path(), &ev(&format!("e{i}"), &ts), limits).unwrap();
        }
        let text =
            std::fs::read_to_string(dir.path().join(COMPATIBILITY_EVENTS_FILE_NAME)).unwrap();
        assert!(!text.contains("\"old\""));
    }

    #[test]
    fn clear_wipes_events_and_allows_new_appends() {
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), &ev("a", &ts_days_ago(0))).unwrap();
        append(dir.path(), &ev("b", &ts_days_ago(0))).unwrap();
        assert_eq!(clear(dir.path()).unwrap(), 2);
        assert!(events(dir.path()).unwrap().is_empty());
        append(dir.path(), &ev("c", &ts_days_ago(0))).unwrap();
        assert_eq!(events(dir.path()).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn writes_are_0600_and_cold_dirs_are_0700() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cold = dir.path().join("nested").join("gateway");
        append(&cold, &ev("a", &ts_days_ago(0))).unwrap();
        assert_eq!(
            cold.join(COMPATIBILITY_EVENTS_FILE_NAME)
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(cold.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        std::fs::set_permissions(&cold, std::fs::Permissions::from_mode(0o755)).unwrap();
        append(&cold, &ev("b", &ts_days_ago(0))).unwrap();
        assert_eq!(cold.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    }
}
