use kaya_core::pty::replay::{
    project_scrollback, replay_dimensions_supported, ReplayProjection, REPLAY_TEXT_CAP_BYTES,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, LazyLock, Mutex};
use uuid::Uuid;

const REPLAY_SOURCE_CAP_BYTES: usize = 10 * 1024 * 1024;
const REPLAY_ENTRY_CAP: usize = 32;
const REPLAY_ENTRY_TTL: std::time::Duration = std::time::Duration::from_secs(300);

struct ReplayEntry {
    source: Option<Arc<Vec<u8>>>,
    projected: Option<Arc<ReplayProjection>>,
    rows: Option<u16>,
    cols: Option<u16>,
    truncated: bool,
    created_at: std::time::Instant,
}

static SCROLLBACK_REPLAYS: LazyLock<Mutex<HashMap<String, Arc<Mutex<ReplayEntry>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
static PROJECTION_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static FORCE_PROJECTION_PANIC: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
struct ProjectionTestGate {
    entered: std::sync::Barrier,
    resume: std::sync::Barrier,
}

#[cfg(test)]
static PROJECTION_TEST_GATE: LazyLock<Mutex<Option<Arc<ProjectionTestGate>>>> =
    LazyLock::new(|| Mutex::new(None));

#[derive(Serialize)]
pub struct PrepareScrollbackReplayResult {
    pub replay_id: Option<String>,
    pub truncated: bool,
}

#[derive(Deserialize)]
pub struct PrepareScrollbackReplayArgs {
    pub tab_id: String,
}

fn prepare_scrollback_replay_at(
    log_dir: &std::path::Path,
    tab_id: &str,
) -> Result<PrepareScrollbackReplayResult, String> {
    prepare_scrollback_replay_at_with_now(log_dir, tab_id, std::time::Instant::now())
}

fn prepare_scrollback_replay_at_with_now(
    log_dir: &std::path::Path,
    tab_id: &str,
    now: std::time::Instant,
) -> Result<PrepareScrollbackReplayResult, String> {
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return Err(format!(
            "prepare_scrollback_replay: invalid tab_id {tab_id:?} (must match ^[A-Za-z0-9_-]{{1,64}}$)"
        ));
    }
    let path = log_dir.join(format!("{tab_id}.log"));
    let mut file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PrepareScrollbackReplayResult {
                replay_id: None,
                truncated: false,
            });
        }
        Err(error) => return Err(format!("open({}) failed: {error}", path.display())),
    };
    let len = file
        .metadata()
        .map_err(|error| format!("metadata({}) failed: {error}", path.display()))?
        .len();
    let truncated = len > REPLAY_SOURCE_CAP_BYTES as u64;
    if truncated {
        file.seek(SeekFrom::End(-(REPLAY_SOURCE_CAP_BYTES as i64)))
            .map_err(|error| format!("seek({}) failed: {error}", path.display()))?;
    }
    let mut source = Vec::with_capacity((len.min(REPLAY_SOURCE_CAP_BYTES as u64)) as usize);
    file.take(REPLAY_SOURCE_CAP_BYTES as u64)
        .read_to_end(&mut source)
        .map_err(|error| format!("read({}) failed: {error}", path.display()))?;
    if source.is_empty() {
        return Ok(PrepareScrollbackReplayResult {
            replay_id: None,
            truncated,
        });
    }

    let entry = Arc::new(Mutex::new(ReplayEntry {
        source: Some(Arc::new(source)),
        projected: None,
        rows: None,
        cols: None,
        truncated,
        created_at: now,
    }));
    let mut replays = SCROLLBACK_REPLAYS.lock().unwrap_or_else(|e| e.into_inner());
    replays.retain(|_, existing| match existing.try_lock() {
        Ok(state) => now.saturating_duration_since(state.created_at) < REPLAY_ENTRY_TTL,
        Err(_) => true,
    });
    if replays.len() >= REPLAY_ENTRY_CAP {
        return Err("prepare_scrollback_replay: replay capacity reached".to_string());
    }
    let mut replay_id = Uuid::new_v4().to_string();
    while replays.contains_key(&replay_id) {
        replay_id = Uuid::new_v4().to_string();
    }
    replays.insert(replay_id.clone(), entry);
    Ok(PrepareScrollbackReplayResult {
        replay_id: Some(replay_id),
        truncated,
    })
}

#[tauri::command]
pub async fn prepare_scrollback_replay(
    args: PrepareScrollbackReplayArgs,
) -> Result<PrepareScrollbackReplayResult, String> {
    tokio::task::spawn_blocking(move || {
        if !kaya_core::history::io::is_valid_tab_id(&args.tab_id) {
            return Err(format!(
                "prepare_scrollback_replay: invalid tab_id {:?} (must match ^[A-Za-z0-9_-]{{1,64}}$)",
                args.tab_id
            ));
        }
        let path = crate::pty_tauri::scrollback_path_for_tab(&args.tab_id);
        let log_dir = path
            .parent()
            .ok_or_else(|| "prepare_scrollback_replay: scrollback path has no parent".to_string())?;
        prepare_scrollback_replay_at(log_dir, &args.tab_id)
    })
    .await
    .map_err(|error| format!("prepare_scrollback_replay join error: {error}"))?
}

#[derive(Serialize)]
pub struct ScrollbackChunk {
    pub data: String,
    pub next_offset: u64,
    pub done: bool,
    pub degraded: bool,
}

#[derive(Deserialize)]
pub struct ReadScrollbackChunkArgs {
    pub replay_id: String,
    pub offset: u64,
    pub rows: u16,
    pub cols: u16,
}

fn project_source(source: Arc<Vec<u8>>, rows: u16, cols: u16) -> Arc<ReplayProjection> {
    #[cfg(test)]
    {
        PROJECTION_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let gate = PROJECTION_TEST_GATE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(gate) = gate {
            gate.entered.wait();
            gate.resume.wait();
        }
    }
    let projected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(test)]
        if FORCE_PROJECTION_PANIC.load(std::sync::atomic::Ordering::SeqCst) {
            panic!("forced scrollback projection panic");
        }
        project_scrollback(rows, cols, [source.as_slice()])
    }))
    .unwrap_or_else(|_| ReplayProjection {
        text: String::new(),
        degraded: true,
    });
    Arc::new(projected)
}

fn read_scrollback_chunk_with_limit(
    replay_id: &str,
    offset: u64,
    rows: u16,
    cols: u16,
    chunk_limit: usize,
) -> Result<ScrollbackChunk, String> {
    if !replay_dimensions_supported(rows, cols) {
        return Err("read_scrollback_chunk: unsupported replay dimensions".to_string());
    }
    let entry = SCROLLBACK_REPLAYS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(replay_id)
        .cloned()
        .ok_or_else(|| "read_scrollback_chunk: unknown or released replay_id".to_string())?;
    let (chunk, done) = {
        let mut state = entry.lock().unwrap_or_else(|e| e.into_inner());
        if state.rows.is_some_and(|fixed| fixed != rows)
            || state.cols.is_some_and(|fixed| fixed != cols)
        {
            return Err("read_scrollback_chunk: replay dimensions changed".to_string());
        }
        if state.projected.is_none() {
            let source = state
                .source
                .take()
                .ok_or_else(|| "read_scrollback_chunk: replay source unavailable".to_string())?;
            state.rows = Some(rows);
            state.cols = Some(cols);
            state.projected = Some(project_source(source, rows, cols));
        }
        let projection = state
            .projected
            .as_ref()
            .expect("projection installed")
            .clone();
        let text = &projection.text;
        let total = text.len();
        if offset > total as u64 {
            return Err(format!(
                "read_scrollback_chunk: offset {offset} exceeds projected length {total}"
            ));
        }
        let start = offset as usize;
        if !text.is_char_boundary(start) {
            return Err(format!(
                "read_scrollback_chunk: offset {offset} is not a char boundary"
            ));
        }
        let mut end = start.saturating_add(chunk_limit.max(1)).min(total);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == start && start < total {
            return Err(
                "read_scrollback_chunk: chunk limit is smaller than one character".to_string(),
            );
        }
        let done = end >= total;
        (
            ScrollbackChunk {
                data: text[start..end].to_string(),
                next_offset: end as u64,
                done,
                degraded: state.truncated || projection.degraded,
            },
            done,
        )
    };
    if done {
        let mut replays = SCROLLBACK_REPLAYS.lock().unwrap_or_else(|e| e.into_inner());
        if replays
            .get(replay_id)
            .is_some_and(|current| Arc::ptr_eq(current, &entry))
        {
            replays.remove(replay_id);
        }
    }
    Ok(chunk)
}

fn read_scrollback_chunk_impl(
    replay_id: &str,
    offset: u64,
    rows: u16,
    cols: u16,
) -> Result<ScrollbackChunk, String> {
    read_scrollback_chunk_with_limit(replay_id, offset, rows, cols, REPLAY_TEXT_CAP_BYTES)
}

#[tauri::command]
pub async fn read_scrollback_chunk(
    args: ReadScrollbackChunkArgs,
) -> Result<ScrollbackChunk, String> {
    tokio::task::spawn_blocking(move || {
        read_scrollback_chunk_impl(&args.replay_id, args.offset, args.rows, args.cols)
    })
    .await
    .map_err(|error| format!("read_scrollback_chunk join error: {error}"))?
}

#[derive(Deserialize)]
pub struct DiscardScrollbackReplayArgs {
    pub replay_id: String,
}

fn discard_scrollback_replay_impl(replay_id: &str) {
    SCROLLBACK_REPLAYS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(replay_id);
}

#[tauri::command]
pub fn discard_scrollback_replay(args: DiscardScrollbackReplayArgs) {
    discard_scrollback_replay_impl(&args.replay_id);
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use super::*;

    struct TestGuard {
        _home: parking_lot::MutexGuard<'static, ()>,
    }

    impl TestGuard {
        fn new() -> Self {
            let home = crate::HOME_LOCK.lock();
            SCROLLBACK_REPLAYS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            PROJECTION_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
            FORCE_PROJECTION_PANIC.store(false, std::sync::atomic::Ordering::SeqCst);
            *PROJECTION_TEST_GATE
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            Self { _home: home }
        }
    }

    impl Drop for TestGuard {
        fn drop(&mut self) {
            SCROLLBACK_REPLAYS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            *PROJECTION_TEST_GATE
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    fn prepare(dir: &std::path::Path, tab_id: &str) -> String {
        prepare_scrollback_replay_at(dir, tab_id)
            .unwrap()
            .replay_id
            .expect("non-empty history")
    }

    #[test]
    fn snapshot_does_not_include_later_session_bytes_and_is_released() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pane-1.log"), b"old\r\n").unwrap();
        let prepared = prepare_scrollback_replay_at(dir.path(), "pane-1").unwrap();
        let id = prepared.replay_id.expect("non-empty history");
        std::fs::write(dir.path().join("pane-1.log"), b"old\r\nnew-prompt").unwrap();
        let chunk = read_scrollback_chunk_impl(&id, 0, 24, 80).unwrap();
        assert!(chunk.data.contains("old"));
        assert!(!chunk.data.contains("new-prompt"));
        assert!(chunk.done);
        assert!(read_scrollback_chunk_impl(&id, chunk.next_offset, 24, 80).is_err());
        assert!(!SCROLLBACK_REPLAYS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&id));
    }

    #[test]
    fn missing_and_empty_logs_return_null_and_invalid_tabs_are_rejected() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let missing = prepare_scrollback_replay_at(dir.path(), "missing").unwrap();
        assert_eq!(missing.replay_id, None);
        assert!(!missing.truncated);
        std::fs::write(dir.path().join("empty.log"), b"").unwrap();
        let empty = prepare_scrollback_replay_at(dir.path(), "empty").unwrap();
        assert_eq!(empty.replay_id, None);
        assert!(!empty.truncated);
        for bad in ["../foo", "/etc/passwd", "", "a/b", "a b", "a$b"] {
            assert!(prepare_scrollback_replay_at(dir.path(), bad).is_err());
        }
        assert!(SCROLLBACK_REPLAYS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
    }

    #[test]
    fn over_cap_prepare_reads_only_the_tail_and_marks_chunks_degraded() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = b"OLD_START".to_vec();
        bytes.resize(REPLAY_SOURCE_CAP_BYTES, b'\r');
        bytes.extend_from_slice(b"\rTAIL\r\n\r\n");
        std::fs::write(dir.path().join("large.log"), bytes).unwrap();
        let prepared = prepare_scrollback_replay_at(dir.path(), "large").unwrap();
        assert!(prepared.truncated);
        let id = prepared.replay_id.unwrap();
        let entry = SCROLLBACK_REPLAYS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .unwrap()
            .clone();
        assert_eq!(
            entry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .source
                .as_ref()
                .unwrap()
                .len(),
            REPLAY_SOURCE_CAP_BYTES
        );
        let chunk = read_scrollback_chunk_impl(&id, 0, 24, 80).unwrap();
        assert!(chunk.degraded);
        assert!(
            !entry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .projected
                .as_ref()
                .unwrap()
                .degraded
        );
        assert!(!chunk.data.contains("OLD_START"));
        assert_eq!(chunk.data, "TAIL");
    }

    #[test]
    fn capacity_fails_new_prepare_without_evicting_active_entries() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let mut ids = Vec::new();
        for n in 0..REPLAY_ENTRY_CAP {
            let tab = format!("pane-{n}");
            std::fs::write(
                dir.path().join(format!("{tab}.log")),
                format!("content-{n}"),
            )
            .unwrap();
            ids.push(prepare(dir.path(), &tab));
        }
        std::fs::write(dir.path().join("overflow.log"), b"overflow").unwrap();
        assert!(prepare_scrollback_replay_at(dir.path(), "overflow").is_err());
        let first = read_scrollback_chunk_impl(&ids[0], 0, 24, 80).unwrap();
        assert_eq!(first.data, "content-0");
        assert_eq!(
            SCROLLBACK_REPLAYS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            REPLAY_ENTRY_CAP - 1
        );
    }

    #[test]
    fn discard_is_idempotent_and_invalidates_reads() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pane.log"), b"content").unwrap();
        let id = prepare(dir.path(), "pane");
        discard_scrollback_replay_impl(&id);
        discard_scrollback_replay_impl(&id);
        assert!(read_scrollback_chunk_impl(&id, 0, 24, 80).is_err());
    }

    #[test]
    fn repeated_chunks_reuse_projection_and_release_source_immediately() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pane.log"), b"abcd").unwrap();
        let id = prepare(dir.path(), "pane");
        let first = read_scrollback_chunk_with_limit(&id, 0, 24, 80, 2).unwrap();
        assert_eq!(first.data, "ab");
        assert_eq!(first.next_offset, 2);
        assert!(!first.done);
        assert_eq!(
            PROJECTION_CALLS.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let entry = SCROLLBACK_REPLAYS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .unwrap()
            .clone();
        assert!(entry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .source
            .is_none());
        let repeated = read_scrollback_chunk_with_limit(&id, 0, 24, 80, 2).unwrap();
        assert_eq!(repeated.data, "ab");
        assert_eq!(
            PROJECTION_CALLS.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let last = read_scrollback_chunk_with_limit(&id, 2, 24, 80, 2).unwrap();
        assert_eq!(last.data, "cd");
        assert!(last.done);
    }

    #[test]
    fn invalid_offsets_utf8_boundaries_and_dimension_changes_are_rejected() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pane.log"), "你ab".as_bytes()).unwrap();
        let id = prepare(dir.path(), "pane");
        assert!(read_scrollback_chunk_impl(&id, 99, 24, 80).is_err());
        assert!(read_scrollback_chunk_impl(&id, 1, 24, 80).is_err());
        assert!(read_scrollback_chunk_impl(&id, 0, 25, 80).is_err());
        assert!(read_scrollback_chunk_impl(&id, 0, 24, 81).is_err());
        let chunk = read_scrollback_chunk_impl(&id, 0, 24, 80).unwrap();
        assert_eq!(chunk.data, "你ab");
        assert!(chunk.done);
    }

    #[test]
    fn offset_at_end_completes_but_offset_past_end_is_invalid() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pane.log"), b"abc").unwrap();
        let id = prepare(dir.path(), "pane");
        assert!(read_scrollback_chunk_impl(&id, 4, 24, 80).is_err());
        let chunk = read_scrollback_chunk_impl(&id, 3, 24, 80).unwrap();
        assert_eq!(chunk.data, "");
        assert_eq!(chunk.next_offset, 3);
        assert!(chunk.done);
        assert!(read_scrollback_chunk_impl(&id, 3, 24, 80).is_err());
    }

    #[test]
    fn maximum_dimensions_are_rejected_before_projection() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pane.log"), b"content").unwrap();
        let id = prepare(dir.path(), "pane");
        FORCE_PROJECTION_PANIC.store(true, std::sync::atomic::Ordering::SeqCst);
        let result = read_scrollback_chunk_impl(&id, 0, u16::MAX, u16::MAX);
        FORCE_PROJECTION_PANIC.store(false, std::sync::atomic::Ordering::SeqCst);
        let Err(error) = result else {
            panic!("unsupported replay dimensions were accepted");
        };
        assert_eq!(
            error,
            "read_scrollback_chunk: unsupported replay dimensions"
        );
        assert_eq!(
            PROJECTION_CALLS.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[test]
    fn excessive_visible_grid_is_rejected_before_projection() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pane.log"), b"content").unwrap();
        let id = prepare(dir.path(), "pane");
        FORCE_PROJECTION_PANIC.store(true, std::sync::atomic::Ordering::SeqCst);
        let result = read_scrollback_chunk_impl(&id, 0, 1000, 1000);
        FORCE_PROJECTION_PANIC.store(false, std::sync::atomic::Ordering::SeqCst);
        let Err(error) = result else {
            panic!("unsupported replay dimensions were accepted");
        };
        assert_eq!(
            error,
            "read_scrollback_chunk: unsupported replay dimensions"
        );
        assert_eq!(
            PROJECTION_CALLS.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[test]
    fn projection_panic_returns_degraded_instead_of_unwinding() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pane.log"), b"content").unwrap();
        let id = prepare(dir.path(), "pane");
        FORCE_PROJECTION_PANIC.store(true, std::sync::atomic::Ordering::SeqCst);
        let chunk = read_scrollback_chunk_impl(&id, 0, 24, 80).unwrap();
        FORCE_PROJECTION_PANIC.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(chunk.data, "");
        assert!(chunk.done);
        assert!(chunk.degraded);
    }

    #[test]
    fn discard_during_projection_does_not_reinsert_entry() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pane.log"), b"content").unwrap();
        let id = prepare(dir.path(), "pane");
        let gate = Arc::new(ProjectionTestGate {
            entered: Barrier::new(2),
            resume: Barrier::new(2),
        });
        *PROJECTION_TEST_GATE
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(gate.clone());
        let reader_id = id.clone();
        let reader =
            std::thread::spawn(move || read_scrollback_chunk_impl(&reader_id, 0, 24, 80).unwrap());
        gate.entered.wait();
        discard_scrollback_replay_impl(&id);
        gate.resume.wait();
        let chunk = reader.join().unwrap();
        assert_eq!(chunk.data, "content");
        assert!(chunk.done);
        assert!(!SCROLLBACK_REPLAYS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&id));
        assert!(read_scrollback_chunk_impl(&id, 0, 24, 80).is_err());
    }

    #[test]
    fn wire_args_deserialize_snake_case_payloads() {
        let prepare: PrepareScrollbackReplayArgs =
            serde_json::from_str(r#"{"tab_id":"pane-1"}"#).unwrap();
        assert_eq!(prepare.tab_id, "pane-1");
        let read: ReadScrollbackChunkArgs =
            serde_json::from_str(r#"{"replay_id":"replay-1","offset":2,"rows":24,"cols":80}"#)
                .unwrap();
        assert_eq!(read.replay_id, "replay-1");
        assert_eq!(read.offset, 2);
        assert_eq!(read.rows, 24);
        assert_eq!(read.cols, 80);
        let discard: DiscardScrollbackReplayArgs =
            serde_json::from_str(r#"{"replay_id":"replay-1"}"#).unwrap();
        assert_eq!(discard.replay_id, "replay-1");
    }

    #[test]
    fn ttl_expired_entries_are_pruned_before_capacity_check() {
        let _guard = TestGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let t0 = std::time::Instant::now();
        let mut expired_ids = Vec::new();
        for n in 0..(REPLAY_ENTRY_CAP - 1) {
            let tab = format!("expired-{n}");
            std::fs::write(
                dir.path().join(format!("{tab}.log")),
                format!("expired-{n}"),
            )
            .unwrap();
            let id = prepare_scrollback_replay_at_with_now(dir.path(), &tab, t0)
                .unwrap()
                .replay_id
                .unwrap();
            expired_ids.push(id);
        }
        std::fs::write(dir.path().join("fresh.log"), b"fresh-content").unwrap();
        let fresh_at = t0 + std::time::Duration::from_secs(200);
        let fresh_id = prepare_scrollback_replay_at_with_now(dir.path(), "fresh", fresh_at)
            .unwrap()
            .replay_id
            .unwrap();

        // TTL 未过期前满 32 项仍拒绝新 prepare
        std::fs::write(dir.path().join("next.log"), b"next-content").unwrap();
        assert!(prepare_scrollback_replay_at_with_now(
            dir.path(),
            "next",
            t0 + std::time::Duration::from_secs(250)
        )
        .is_err());

        // 超过 REPLAY_ENTRY_TTL 后只淘汰过期未读条目，保留未过期条目并允许新 prepare
        let after_ttl = t0 + REPLAY_ENTRY_TTL + std::time::Duration::from_secs(1);
        let next_id = prepare_scrollback_replay_at_with_now(dir.path(), "next", after_ttl)
            .unwrap()
            .replay_id
            .unwrap();
        assert!(read_scrollback_chunk_impl(&expired_ids[0], 0, 24, 80).is_err());
        assert_eq!(
            read_scrollback_chunk_impl(&fresh_id, 0, 24, 80)
                .unwrap()
                .data,
            "fresh-content"
        );
        assert_eq!(
            read_scrollback_chunk_impl(&next_id, 0, 24, 80)
                .unwrap()
                .data,
            "next-content"
        );
    }
}
