// Audit trail IO — pure (no Tauri) functions that read / write
// per-session JSONL event files under `<base_dir>/<sessionId>/`.
//
// The original module lived in `src-tauri/src/audit.rs`; the
// `#[tauri::command]`-decorated wrappers (audit_append_event /
// audit_list_sessions / audit_read_session / audit_write_report) are
// now thin shims in `src-tauri/src/audit_tauri.rs` that resolve the
// base_dir and delegate to the `pub` functions in this file.
//
// `SessionMeta` is `Serialize` (the Tauri command serializes it for
// the JS wire) but lives here so the data shape is owned by the
// core crate, not by the Tauri command layer.
//
// `Args` structs (e.g. `AuditAppendEventArgs`) are intentionally NOT
// defined here — the wire shape is JS-facing and must stay in the
// Tauri command module so the `tauri-wrappers.test.ts` tripwire
// keeps locking the same JSON keys.

use chrono::Local;
use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const DEFAULT_AUDIT_KEEP_DAYS: u32 = 90;

/// `~/.kaya/audit` — all session audit data root.
///
/// `pub` so the Tauri command wrapper and the kaya-cli binary can
/// call it directly. Tests inject a tempdir via the `base_dir`
/// parameter on the IO functions instead of using this helper.
pub fn audit_base_dir() -> PathBuf {
    // Same convention as `config::default_config_path` / `repl::history_path`:
    // home 走单点 `pty::env::get_home_dir`(Windows 移植 Phase 1a:$HOME →
    // %USERPROFILE%)。Fallback to `.` matches the pre-unification behavior
    // for the edge case of an unset HOME (effectively never happens on
    // macOS/Linux dev machines).
    crate::pty::env::get_home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".kaya")
        .join("audit")
}

/// `<base_dir>/<session_id>` — session directory.
pub fn session_dir_in(base_dir: &Path, session_id: &str) -> PathBuf {
    base_dir.join(session_id)
}

/// Validate a `session_id` before using it as a filesystem path
/// component. Round-15 fix: previously a JS-side IPC call could
/// pass any string (including `"../../etc/passwd"`) and the audit /
/// debug IO would happily `Path::join` and `create_dir_all` it,
/// writing JSONL events outside the intended root. This guard
/// enforces a single-segment, non-dot, non-empty, length-bounded id
/// shape that matches the UUID-derived ids produced by
/// `startNewChatSession` (`s_<32 hex chars>`, ~34 chars) and the
/// debug ids (`d_<uuid>`, similar shape).
///
/// Returns `Ok(())` on a safe id, `Err(reason)` on rejection. The
/// rejection message is user-safe to surface to the UI (no
/// filesystem paths leak).
///
/// Blast-radius note (round-15 audit): a malicious devtools call
/// could previously write arbitrary files anywhere on the user's
/// filesystem reachable by `~/.kaya/`. This guard
/// confines the IO to the intended audit/debug roots.
pub fn validate_session_id(session_id: &str) -> Result<(), String> {
    if session_id.is_empty() {
        return Err("session_id must not be empty".into());
    }
    if session_id.len() > 128 {
        return Err(format!(
            "session_id too long ({} chars, max 128)",
            session_id.len()
        ));
    }
    if session_id.contains('/') || session_id.contains('\\') || session_id.contains('\0') {
        return Err("session_id must not contain path separators or NUL".into());
    }
    if session_id == "." || session_id == ".." || session_id.starts_with('.') {
        return Err("session_id must not be '.' or '..' or start with '.'".into());
    }
    Ok(())
}

#[derive(Serialize)]
pub struct SessionMeta {
    pub session_id: String,
    pub started_at: i64,
    pub last_event_at: i64,
    pub file_count: usize,
    pub total_events: usize,
    pub user_inputs: usize,
    pub tool_call_decided: usize,
    pub tool_call_blocked: usize,
    pub redacted_items: usize,
    pub is_open: bool,
}

/// review 修复(perf):`append_event_to_dir` 原来每条事件都
/// `fs::create_dir_all(&dir)` 全路径 stat 一遍。session 目录在进程内
/// 是稳定的(base_dir/session_id),按完整路径缓存一次性确认即可 —
/// 测试注入的不同 base_dir 各自独立成 key,互不干扰。create_dir_all
/// 幂等,并发 miss 最多重复一次 syscall,无害。
static ENSURED_EVENT_DIRS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<PathBuf>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

fn ensure_event_dir(dir: &Path) -> Result<(), String> {
    let mut ensured = ENSURED_EVENT_DIRS.lock().unwrap_or_else(|e| e.into_inner());
    if ensured.contains(dir) {
        return Ok(());
    }
    // v3.0.7 安全审计 V1:审计目录含会话内全部 LLM 事件,新建目录
    // 必须 0o700(umask 022 默认 0755,同机其它用户可遍历),既有
    // 0755 目录顺手收紧。Windows 语义不变(Unix-only mode)。
    crate::data_root::create_dir_all_0700(dir)?;
    ensured.insert(dir.to_path_buf());
    Ok(())
}

fn audit_event_date(name: &str) -> Option<chrono::NaiveDate> {
    let date = name.strip_prefix("events-")?.strip_suffix(".jsonl")?;
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
}

fn is_event_file(entry: &fs::DirEntry) -> bool {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    name.starts_with("events-")
        && name.ends_with(".jsonl")
        && entry.file_type().is_ok_and(|kind| kind.is_file())
}

fn scan_event_file(entry: &fs::DirEntry, mut visit: impl FnMut(&str)) {
    let Ok(file) = fs::File::open(entry.path()) else {
        return;
    };
    let mut reader = BufReader::new(file);
    let mut bytes = Vec::new();
    // 编码错误只影响当前行。真正的 I/O 错误可能无法推进文件游标，
    // 此时结束当前文件，避免阻塞线程不断重读同一错误。
    while let Ok(1..) = reader.read_until(b'\n', &mut bytes) {
        if let Ok(line) = std::str::from_utf8(&bytes) {
            visit(line);
        }
        bytes.clear();
    }
}

/// 网关一直复用同一审计会话。按天淘汰其中的旧事件文件，不受会话最新日期影响。
fn rotate_gateway_events_once(dir: &Path, today: chrono::NaiveDate) {
    static LAST: std::sync::Mutex<Option<(PathBuf, chrono::NaiveDate)>> =
        std::sync::Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|error| error.into_inner());
        if last
            .as_ref()
            .is_some_and(|(path, day)| path == dir && *day == today)
        {
            return;
        }
        *last = Some((dir.to_owned(), today));
    }
    if let Ok(files) = fs::read_dir(dir) {
        for file in files.flatten() {
            let expired = file
                .file_name()
                .to_str()
                .and_then(audit_event_date)
                .is_some_and(|day| (today - day).num_days() >= i64::from(DEFAULT_AUDIT_KEEP_DAYS));
            if expired && file.file_type().is_ok_and(|kind| kind.is_file()) {
                let _ = fs::remove_file(file.path());
            }
        }
    }
}

/// Append a single event (already-serialized `serde_json::Value`) to
/// `<base_dir>/<session_id>/events-<today>.jsonl`.
///
/// `session_id` and `event` are pulled out of the `args` field by
/// the Tauri command wrapper — the IO fn takes them as plain
/// parameters so the core crate never sees the wire-shape struct.
///
/// fs I/O is dispatched to `tokio::task::spawn_blocking` so the
/// Tauri runtime's main thread doesn't block on disk. The serde
/// serialize step is left in the async context — pure CPU, < 16 KB
/// per event, cheaper than scheduling to the blocking pool.
pub async fn append_event_to_dir(
    base_dir: PathBuf,
    session_id: String,
    event: serde_json::Value,
) -> Result<(), String> {
    append_event_to_dir_with_write_guard(base_dir, session_id, event, ()).await
}

/// 调用方的写入额度或轮次随阻塞 I/O 持有，取消等待方不会提前归还。
pub(crate) async fn append_event_to_dir_with_write_guard(
    base_dir: PathBuf,
    session_id: String,
    event: serde_json::Value,
    write_guard: impl Send + 'static,
) -> Result<(), String> {
    validate_session_id(&session_id)?;
    let dir = base_dir.join(&session_id);
    let today = Local::now().date_naive();
    let path = dir.join(format!("events-{today}.jsonl"));
    let line = serde_json::to_string(&event).map_err(|e| e.to_string())?;
    let is_gateway = session_id == "gateway";
    // 固定网关会话在检查尾行到实际写完期间串行持票。等待在异步侧，
    // 取消调用也不会提前释放已交给写盘 worker 的票。
    static GATEWAY_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let gateway_write = if is_gateway {
        Some(GATEWAY_WRITE.lock().await)
    } else {
        None
    };
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let _gateway_write = gateway_write;
        let _write_guard = write_guard;
        ensure_event_dir(&dir)?;
        // v3.0.7 安全审计 V1(privacy):审计 JSONL 记录会话内全部用户
        // 输入与工具决策,创建时必须 0o600 —— macOS umask 022 默认
        // 0644,同机其它用户可读。参照 pty_tauri.rs::open_scrollback_file
        // 与 history/io.rs round-119 CRITICAL #1:OpenOptionsExt::mode
        // 在 open 时原子生效,无 TOCTOU 窗口;既有 0644 文件(旧版本
        // 落盘)在首次追加前经 fd 级 fchmod 收紧,不受路径竞争影响。
        let mut opts = OpenOptions::new();
        opts.create(true).append(true).read(is_gateway);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&path)
            .or_else(|error| {
                // 用户清理或 boot 淘汰目录后，进程内目录缓存可能还存在。
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(error);
                }
                crate::data_root::create_dir_all_0700(&dir).map_err(std::io::Error::other)?;
                opts.open(&path)
            })
            .map_err(|e| e.to_string())?;
        if is_gateway {
            rotate_gateway_events_once(&dir, today);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = file.metadata().map_err(|e| e.to_string())?;
            if meta.permissions().mode() & 0o777 != 0o600 {
                let mut perms = meta.permissions();
                perms.set_mode(0o600);
                file.set_permissions(perms).map_err(|e| e.to_string())?;
            }
        }
        // review 修复:单次 `write_all("line\n")`,不用 `writeln!(...)`。
        // std 的 write_fmt 对 format_args(「数据」+ 字面 `\n`)分两次
        // write(2);两个并发 spawn_blocking 对同一 O_APPEND 文件追加时,
        // 两任务的「数据+换行」可交错成 `lineAlineB\n\n` —— 读侧
        // serde_json::from_str 失败整行 skip,审计事件静默丢失。
        // 常规文件单次 write 对 O_APPEND 是原子追加,一次 syscall 完成。
        let mut out = line;
        out.push('\n');
        if is_gateway && file.metadata().map_err(|e| e.to_string())?.len() > 0 {
            file.seek(SeekFrom::End(-1)).map_err(|e| e.to_string())?;
            let mut tail = [0];
            file.read_exact(&mut tail).map_err(|e| e.to_string())?;
            if tail[0] != b'\n' {
                out.insert(0, '\n');
            }
        }
        file.write_all(out.as_bytes()).map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| format!("audit spawn_blocking join error: {}", e))?
}

/// `list_sessions_in` 的轻量事件投影(review 修复,perf):原来对
/// 全量 JSONL 逐行做完整 `serde_json::Value` parse(text/message 等
/// 大字段全部建树),只为聚合 ts/kind/decision/redactions.count。
/// 改为只含所需字段的 struct deserialize —— serde 对未声明字段走
/// `ignored_any`,不构建 Value 树,N 天 retention × 几 MB JSONL 的
/// CPU 开销显著下降。
///
/// 行为对齐说明:字段缺失时 `#[serde(default)]` 与旧代码的
/// `as_i64()/as_str().unwrap_or(…)` 等价;唯一差异是「合法 JSON 但
/// 字段类型错误」的行(如 `ts` 是字符串、标量行 `42`)旧代码会计入
/// total 而新代码 parse 失败整行 skip —— 审计事件写入侧恒为类型正确
/// 的对象,该差异只影响已损坏数据,可接受。
#[derive(serde::Deserialize)]
struct SessionEventLite {
    #[serde(default)]
    ts: i64,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    decision: Option<String>,
    #[serde(default)]
    redactions: Option<Vec<RedactionLite>>,
}

#[derive(serde::Deserialize)]
struct RedactionLite {
    #[serde(default)]
    count: u64,
}

/// List all sessions under `base_dir`, scanning every
/// `events-*.jsonl` file (line-streamed) to aggregate per-session
/// metadata. `current_session_id` is used for the `is_open` flag —
/// a session is "open" when it matches the current id AND had a
/// write in the last 5 minutes.
///
/// Sorted by `last_event_at` descending so the freshest session
/// comes first.
pub fn list_sessions_in(
    base_dir: &Path,
    current_session_id: &str,
) -> Result<Vec<SessionMeta>, String> {
    if !base_dir.exists() {
        return Ok(vec![]);
    }
    let mut sessions = vec![];
    for entry in fs::read_dir(base_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let sid = entry.file_name().to_string_lossy().to_string();
        let sdir = entry.path();
        let mut total = 0usize;
        let mut user_inputs = 0usize;
        let mut tool_call_decided = 0usize;
        let mut tool_call_blocked = 0usize;
        let mut redacted_items = 0usize;
        let mut started_at = i64::MAX;
        let mut last_event_at = 0i64;
        let mut file_count = 0usize;
        // 保留期清理可能已删掉刚列出的会话目录，其它会话仍可读。
        let files = match fs::read_dir(&sdir) {
            Ok(files) => files,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        for f in files.flatten().filter(is_event_file) {
            file_count += 1;
            scan_event_file(&f, |line| {
                if let Ok(ev) = serde_json::from_str::<SessionEventLite>(line) {
                    total += 1;
                    let ts = ev.ts;
                    if ts < started_at {
                        started_at = ts;
                    }
                    if ts > last_event_at {
                        last_event_at = ts;
                    }
                    // E45b:redactions 累加与 kind 无关 —— user-input 事件
                    // 同样携带 redactions 字段(写入侧 src/lib/llm.ts,
                    // 「已脱敏」badge 的数据源),只在 tool-call-completed
                    // 分支累加会漏掉用户输入的脱敏计数,卡片摘要(redacted_
                    // items)与评估报告(auditEval.ts 两种都计)口径分裂。
                    // 隐含契约(v2.3.3 review R1):前端 auditEval.ts 只计
                    // tool-call-completed / user-input 两种 kind —— 本侧
                    // kind 无关累加,若将来有第三种事件 kind 携带
                    // redactions,两侧需同步放宽前端过滤,否则口径再次分裂。
                    if let Some(redactions) = &ev.redactions {
                        for r in redactions {
                            redacted_items += r.count as usize;
                        }
                    }
                    match ev.kind.as_deref() {
                        Some("user-input") => user_inputs += 1,
                        Some("tool-call-decided") => {
                            tool_call_decided += 1;
                            if ev.decision.as_deref() == Some("deny") {
                                tool_call_blocked += 1;
                            }
                        }
                        _ => {}
                    }
                }
            });
        }
        if total == 0 {
            continue;
        }
        let is_open = sid == current_session_id
            && (Local::now().timestamp_millis() - last_event_at) < 300_000;
        sessions.push(SessionMeta {
            session_id: sid,
            started_at: if started_at == i64::MAX {
                0
            } else {
                started_at
            },
            last_event_at,
            file_count,
            total_events: total,
            user_inputs,
            tool_call_decided,
            tool_call_blocked,
            redacted_items,
            is_open,
        });
    }
    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_event_at));
    Ok(sessions)
}

/// Read every event from a single session, sorted by file name
/// (which is `events-YYYY-MM-DD.jsonl` so chronological order is
/// preserved). Returns an empty Vec when the session dir is missing.
pub fn read_session_in(
    base_dir: &Path,
    session_id: &str,
) -> Result<Vec<serde_json::Value>, String> {
    validate_session_id(session_id)?;
    let sdir = session_dir_in(base_dir, session_id);
    let files = match fs::read_dir(sdir) {
        Ok(files) => files,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error.to_string()),
    };
    let mut events = vec![];
    let mut files: Vec<_> = files.flatten().filter(is_event_file).collect();
    files.sort_by_key(|e| e.file_name());
    for f in files {
        scan_event_file(&f, |line| {
            if let Ok(ev) = serde_json::from_str(line) {
                events.push(ev);
            }
        });
    }
    Ok(events)
}

/// Write a pretty-printed report JSON to
/// `<base_dir>/<session_id>/reports/<timestamp>.json`. The
/// `session_id` and `report` payload are passed in directly so the
/// core fn never sees the wire-shape `Args` struct.
pub fn write_report_in(
    base_dir: &Path,
    session_id: &str,
    report: serde_json::Value,
) -> Result<(), String> {
    validate_session_id(session_id)?;
    let reports_dir = session_dir_in(base_dir, session_id).join("reports");
    // v3.0.7 安全审计 V1:目录创建走 0o700 统一入口(同 ensure_event_dir)。
    crate::data_root::create_dir_all_0700(&reports_dir)?;
    // 复审修复(2026-08-16):文件名加毫秒 —— 秒级时间戳在同一秒内写两份
    // 报告会互相覆盖(fs::write 截断写入),用户快速连点"保存报告"时前一份
    // 静默丢失。
    let ts = Local::now().format("%Y%m%dT%H%M%S%.3f").to_string();
    let path = reports_dir.join(format!("{}.json", ts));
    let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    // v3.0.7 安全审计 V1(privacy):报告含审计评估结果,裸 fs::write
    // 跟随 umask 落 0644。改为 OpenOptions 创建期 0o600 + 既有文件
    // 收紧,与 events JSONL 同口径。
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if meta.permissions().mode() & 0o777 != 0o600 {
            let mut perms = meta.permissions();
            perms.set_mode(0o600);
            file.set_permissions(perms).map_err(|e| e.to_string())?;
        }
    }
    file.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
    Ok(())
}

/// v2.1.10 review R2(L-2):audit 保留期清理 —— 删除「最新事件日期」早于
/// `keep_days` 天的整个 session 目录(含 events-*.jsonl 与 reports/)。
///
/// 背景:`~/.kaya/audit/<session>/events-YYYY-MM-DD.jsonl` 逐日逐会话
/// 增长且此前无任何清理,重度用户一年可积数百 MB。参照 app_log 的
/// `rotate` 模式(按文件名内嵌日期定龄,不依赖 mtime —— mtime 会被
/// 备份/同步工具改写,文件名日期是写入侧的唯一权威时间戳)。
///
/// 定龄规则:session 目录内所有 `events-YYYY-MM-DD.jsonl` 文件名里的
/// 【最新】日期(session 可能跨多天,用最新日期才符合「保留最近 N 天
/// 活动」的语义)。目录内没有任何可解析日期的 events 文件(空目录 /
/// 只有 reports/)→ fail-safe 跳过不删。未来日期(时钟偏移)→ 不动。
/// 单个目录删除失败不阻塞整体,记 stderr 后继续,下轮 boot 重试。
///
/// `keep_days = 0` 关闭清理。返回删除的 session 目录数。
pub fn prune_old_sessions_in(base_dir: &Path, keep_days: u32) -> Result<usize, String> {
    prune_old_sessions_at(base_dir, keep_days, Local::now().date_naive())
}

/// Injectable-`now` variant(同 app_log `rotate_at` 的理由):测试传固定
/// `today`,避免「构造 fixture 与清理扫描跨过午夜」的边界抖动。
pub fn prune_old_sessions_at(
    base_dir: &Path,
    keep_days: u32,
    today: chrono::NaiveDate,
) -> Result<usize, String> {
    if keep_days == 0 {
        return Ok(0);
    }
    if !base_dir.exists() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for entry in fs::read_dir(base_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let sdir = entry.path();
        let mut newest: Option<chrono::NaiveDate> = None;
        let files = match fs::read_dir(&sdir) {
            Ok(f) => f,
            Err(_) => continue, // 单个目录读失败不阻塞整体(同 list_sessions_in)
        };
        for f in files.flatten() {
            let name = f.file_name().to_string_lossy().to_string();
            let Some(d) = audit_event_date(&name) else {
                continue;
            };
            newest = Some(newest.map_or(d, |n| n.max(d)));
        }
        let Some(newest) = newest else {
            continue; // 无可定龄的 events 文件 → fail-safe 不删
        };
        let age = today.signed_duration_since(newest).num_days();
        if age < 0 {
            continue; // 未来日期(时钟偏移 / 手动改名)—— 不动
        }
        if age as u32 >= keep_days {
            if let Err(e) = fs::remove_dir_all(&sdir) {
                eprintln!(
                    "[YH-AUDIT] prune: remove_dir_all({}) failed: {e}",
                    sdir.display()
                );
                continue;
            }
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gateway_audit_prunes_old_days_while_current_session_stays_active() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("gateway");
        fs::create_dir(&dir).unwrap();
        let today = Local::now().date_naive();
        let oldest = dir.join(format!("events-{}.jsonl", today - chrono::Days::new(90)));
        let recent = dir.join(format!("events-{}.jsonl", today - chrono::Days::new(89)));
        let report = dir.join("report.json");
        for path in [&oldest, &recent, &report] {
            fs::write(path, b"{}\n").unwrap();
        }
        append_event_to_dir(base.path().into(), "gateway".into(), serde_json::json!({}))
            .await
            .unwrap();

        assert!(!oldest.exists());
        assert!(recent.exists());
        assert!(report.exists());
        assert!(dir.join(format!("events-{today}.jsonl")).exists());
    }

    #[tokio::test]
    async fn audit_append_recovers_removed_directory_after_cache_warmup() {
        let base = tempfile::tempdir().unwrap();
        let sid = "gateway".to_string();
        let event = serde_json::json!({});
        append_event_to_dir(base.path().into(), sid.clone(), event.clone())
            .await
            .unwrap();
        let dir = base.path().join(&sid);
        fs::remove_dir_all(&dir).unwrap();

        append_event_to_dir(base.path().into(), sid, event)
            .await
            .unwrap();
        assert!(dir.exists());
    }

    #[tokio::test]
    async fn gateway_audit_append_preserves_new_records_after_unfinished_tail() {
        let today = Local::now().date_naive();
        for (old, expected) in [
            (b"{\"ts\":1}".as_slice(), vec![1, 2, 3]),
            (b"{\"ts\":\"\xf0\x9f".as_slice(), vec![2, 3]),
        ] {
            let base = tempfile::tempdir().unwrap();
            let dir = session_dir_in(base.path(), "gateway");
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join(format!("events-{today}.jsonl")), old).unwrap();

            let append = |ts| {
                append_event_to_dir(
                    base.path().into(),
                    "gateway".into(),
                    serde_json::json!({"ts": ts}),
                )
            };
            let (first, second) = tokio::join!(append(2), append(3));
            first.unwrap();
            second.unwrap();

            let mut timestamps: Vec<_> = read_session_in(base.path(), "gateway")
                .unwrap()
                .into_iter()
                .map(|event| event["ts"].as_i64().unwrap())
                .collect();
            timestamps.sort_unstable();
            assert_eq!(timestamps, expected);
        }
    }

    /// happy path:`append_event_to_dir` 把单条 event 写成 1 行 JSONL 到
    /// `<base_dir>/<sid>/events-<today>.jsonl`。
    ///
    /// 用 `tempfile::tempdir()` 隔离 fs 副作用,不污染用户 ~/.kaya。
    /// 这是仓库首个 `#[tokio::test]`,后续 audit 路径的并发/错误测试
    /// 照这个 pattern 加即可。
    #[tokio::test]
    async fn audit_append_event_writes_jsonl_line() {
        let temp = tempfile::tempdir().expect("tempdir");
        let event = serde_json::json!({
            "kind": "user-input",
            "ts": 1_700_000_000_000_i64,
            "sessionId": "s_test1234",
            "text": "你好"
        });
        append_event_to_dir(
            temp.path().to_path_buf(),
            "s_test1234".to_string(),
            event.clone(),
        )
        .await
        .expect("write should succeed");

        let today = Local::now().format("%Y-%m-%d").to_string();
        let path = temp
            .path()
            .join("s_test1234")
            .join(format!("events-{}.jsonl", today));
        let content = fs::read_to_string(&path).expect("read jsonl");
        let lines: Vec<_> = content.lines().collect();
        assert_eq!(lines.len(), 1, "should be exactly 1 line");
        let parsed: serde_json::Value = serde_json::from_str(lines[0]).expect("parse jsonl line");
        assert_eq!(parsed, event, "roundtrip should equal");
    }

    /// 同 session 多次 append → 多行 JSONL,顺序保留。
    /// 验证 `OpenOptions::append(true)` 的 OS 级 atomicity 没被 async 改造打破。
    #[tokio::test]
    async fn audit_append_event_appends_multiple_lines() {
        let temp = tempfile::tempdir().expect("tempdir");
        for i in 0..3 {
            append_event_to_dir(
                temp.path().to_path_buf(),
                "s_multi".to_string(),
                serde_json::json!({
                    "kind": "reasoning-chunk",
                    "ts": i,
                    "sessionId": "s_multi",
                    "messageId": "m1",
                    "delta": format!("chunk-{}", i),
                    "deltaLength": 7
                }),
            )
            .await
            .expect("write");
        }
        let today = Local::now().format("%Y-%m-%d").to_string();
        let path = temp
            .path()
            .join("s_multi")
            .join(format!("events-{}.jsonl", today));
        let content = fs::read_to_string(&path).expect("read");
        let lines: Vec<_> = content.lines().collect();
        assert_eq!(lines.len(), 3);
        for (i, line) in lines.iter().enumerate() {
            let parsed: serde_json::Value = serde_json::from_str(line).expect("parse");
            assert_eq!(parsed["ts"], i as i64);
            assert_eq!(parsed["delta"], format!("chunk-{}", i));
        }
    }

    // ─── v3.0.7 安全审计 V1:audit 文件/目录权限(0o600 / 0o700)────────────
    // 先例:app_log/io.rs round-126、debug/io.rs、conversation.rs。
    // unix-only:mode 位断言是 unix 语义(Windows 分支不动)。

    /// 新建 events JSONL 必须 0o600 —— 审计记录会话内全部用户输入与
    /// 工具决策,umask 022 默认 0644 是同机其它用户可读泄漏。
    #[cfg(unix)]
    #[tokio::test]
    async fn append_event_creates_file_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("tempdir");
        append_event_to_dir(
            temp.path().to_path_buf(),
            "s_mode600".to_string(),
            serde_json::json!({"kind": "user-input", "ts": 1}),
        )
        .await
        .expect("append");
        let today = Local::now().format("%Y-%m-%d").to_string();
        let path = temp
            .path()
            .join("s_mode600")
            .join(format!("events-{}.jsonl", today));
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "audit events file must be 0o600 (was 0o{mode:o})"
        );
        // session 目录同样收紧到 0o700(目录遍历防护)。
        let dir_mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            dir_mode, 0o700,
            "session dir must be 0o700 (was 0o{dir_mode:o})"
        );
    }

    /// 旧版本按 umask 落盘的 0644 events 文件,升级后首次追加时必须
    /// 被 fd 级 fchmod 收紧到 0o600(照 open_scrollback_file 先例)。
    #[cfg(unix)]
    #[tokio::test]
    async fn append_event_tightens_existing_0644_file() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let sdir = temp.path().join("s_legacy");
        std::fs::create_dir_all(&sdir).unwrap();
        let today = Local::now().format("%Y-%m-%d").to_string();
        let path = sdir.join(format!("events-{}.jsonl", today));
        std::fs::write(&path, "{\"kind\":\"user-input\",\"ts\":1}\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        append_event_to_dir(
            temp.path().to_path_buf(),
            "s_legacy".to_string(),
            serde_json::json!({"kind": "user-input", "ts": 2}),
        )
        .await
        .expect("append");

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "existing 0644 audit file must be tightened to 0o600 (was 0o{mode:o})"
        );
        // 追加行为本身不破:两行都在。
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 2);
    }

    /// 评估报告同样必须 0o600(裸 fs::write 曾跟随 umask 落 0644)。
    #[cfg(unix)]
    #[test]
    fn write_report_creates_file_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        write_report_in(
            temp.path(),
            "s_report_mode",
            serde_json::json!({"kind": "deterministic_replay"}),
        )
        .expect("write report");
        let reports = temp.path().join("s_report_mode").join("reports");
        let entry = std::fs::read_dir(&reports)
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.path().extension().map(|x| x == "json").unwrap_or(false))
            .expect("one report file");
        let mode = fs::metadata(entry.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "report file must be 0o600 (was 0o{mode:o})");
        let dir_mode = fs::metadata(&reports).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            dir_mode, 0o700,
            "reports dir must be 0o700 (was 0o{dir_mode:o})"
        );
    }

    /// Round-15 regression: `validate_session_id` is the gate that
    /// keeps devtools / future IPC consumers from writing audit JSONL
    /// outside `<base_dir>/<session_id>/`. Lock the rejection cases
    /// so a future PR that loosens the validator (e.g. to accept
    /// `..` for "compat with legacy sessions") fails loudly.
    #[test]
    fn validate_session_id_accepts_safe_uuids() {
        // Realistic shapes — chat session ids (`s_<32 hex>`), debug
        // session ids (`d_<uuid>`), test fixtures.
        assert!(validate_session_id("s_abc123").is_ok());
        assert!(validate_session_id("s_e2e_current").is_ok());
        assert!(validate_session_id("d_1234567890abcdef").is_ok());
        // 128 chars max — boundary
        let max_id = "s_".to_string() + &"a".repeat(126);
        assert!(validate_session_id(&max_id).is_ok());
    }

    #[test]
    fn validate_session_id_rejects_path_traversal() {
        assert!(validate_session_id("").is_err());
        assert!(validate_session_id(".").is_err());
        assert!(validate_session_id("..").is_err());
        assert!(validate_session_id(".hidden").is_err());
        assert!(validate_session_id("../foo").is_err());
        assert!(validate_session_id("foo/../bar").is_err());
        assert!(validate_session_id("foo/bar").is_err());
        assert!(validate_session_id("foo\\bar").is_err());
        assert!(validate_session_id("foo\0bar").is_err());
        // 129 chars — over the cap
        let over_id = "s_".to_string() + &"a".repeat(127);
        assert!(validate_session_id(&over_id).is_err());
    }

    /// Round-15 regression: `append_event_to_dir` must reject
    /// path-traversal session_ids BEFORE touching the filesystem.
    /// Pre-fix, a `session_id = "../../etc"` would have created
    /// `<base_dir>/../../etc/events-<today>.jsonl` (an attacker-
    /// controlled file on the user's machine).
    #[tokio::test]
    async fn append_event_to_dir_rejects_path_traversal_session_id() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let r = append_event_to_dir(
            base.clone(),
            "../../etc/evil".to_string(),
            serde_json::json!({"kind": "session-start"}),
        )
        .await;
        assert!(r.is_err(), "path-traversal session_id should be rejected");
        // Sanity: nothing was created outside the base dir.
        // tempdir parent is auto-cleaned but `evil` should NOT exist
        // as a sibling of the tempdir either.
        let outside = temp.path().with_extension("evil");
        assert!(!outside.exists());
    }

    /// Round-17 regression: `write_report_in` (the Evaluate-persistence
    /// path the user clicks in Settings → Audit) had no direct
    /// cargo test — it was only exercised indirectly via the e2e
    /// shim stub. Lock the behavior: writes a pretty-printed JSON
    /// report under `<base_dir>/<session_id>/reports/<ts>.json`,
    /// validates the session_id first, and creates the reports
    /// subdirectory on demand. Without this test the
    /// `audit_write_report` Tauri command could silently regress
    /// (e.g. a future PR drops the `serde_json::to_string_pretty`
    /// and the report lands as `null`).
    #[test]
    fn write_report_in_writes_pretty_json_under_reports_dir() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let r = write_report_in(
            &base,
            "s_eval_test",
            serde_json::json!({
                "kind": "deterministic_replay",
                "findings": ["all-good"],
            }),
        );
        assert!(r.is_ok(), "write_report_in should succeed: {:?}", r);
        let reports = base.join("s_eval_test").join("reports");
        assert!(reports.is_dir(), "reports/ subdirectory should exist");
        // Exactly one .json file (the report we just wrote).
        let entries: Vec<_> = std::fs::read_dir(&reports)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().map(|x| x == "json").unwrap_or(false))
            .collect();
        assert_eq!(entries.len(), 1, "exactly one report file expected");
        // Read it back and confirm the payload is what we sent.
        let report_text = std::fs::read_to_string(entries[0].path()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&report_text).unwrap();
        assert_eq!(parsed["kind"], "deterministic_replay");
        assert_eq!(parsed["findings"][0], "all-good");
        // Pretty-printed (multi-line, has indentation) — not the
        // one-liner compact form that `serde_json::to_string`
        // would produce.
        assert!(
            report_text.contains('\n'),
            "report should be pretty-printed (multi-line); got: {report_text}"
        );
    }

    /// Round-17 regression: `write_report_in` must reject
    /// path-traversal session_ids BEFORE creating any directory.
    /// Mirrors the round-15 `append_event_to_dir` regression test.
    #[test]
    fn write_report_in_rejects_path_traversal_session_id() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let r = write_report_in(
            &base,
            "../etc/evil",
            serde_json::json!({"kind": "smuggled"}),
        );
        assert!(r.is_err(), "path-traversal session_id should be rejected");
        // Nothing should be created anywhere — no reports dir
        // outside base, no smuggled file.
        let outside = temp.path().with_extension("evil");
        assert!(!outside.exists());
    }

    // ─── list_sessions_in / read_session_in 补缺 ───────────────────────────

    /// 直接构造几个 session 的事件 JSONL,跑 list_sessions_in 校验聚合 stats。
    /// 这是 Settings → Audit 面板列表渲染的数据源,需要确保聚合正确。
    #[test]
    fn list_sessions_in_aggregates_stats_per_session() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();

        // session_A: 1 个 user-input(带 3 个 redactions —— E45b:
        //            user-input 事件也携带 redactions,聚合必须计入)+
        //            1 个 tool-call-decided(allow)+ 1 tool-call-completed
        //            含 2 个 redactions。
        let sid_a = "s_session_a";
        let sdir_a = session_dir_in(&base, sid_a);
        std::fs::create_dir_all(&sdir_a).unwrap();
        let today = Local::now().format("%Y-%m-%d").to_string();
        let log_a = sdir_a.join(format!("events-{}.jsonl", today));
        std::fs::write(
            &log_a,
            format!(
                "{}\n{}\n{}\n",
                r#"{"kind":"user-input","ts":1000,"sessionId":"s_session_a","redactions":[{"category":"api_key","count":2},{"category":"email","count":1}]}"#,
                r#"{"kind":"tool-call-decided","ts":1100,"sessionId":"s_session_a","decision":"allow","stage":"policy"}"#,
                r#"{"kind":"tool-call-completed","ts":1200,"sessionId":"s_session_a","redactions":[{"category":"api_key","count":2}]}"#,
            ),
        )
        .unwrap();

        // session_B: 1 个 tool-call-decided(deny)
        let sid_b = "s_session_b";
        let sdir_b = session_dir_in(&base, sid_b);
        std::fs::create_dir_all(&sdir_b).unwrap();
        let log_b = sdir_b.join(format!("events-{}.jsonl", today));
        std::fs::write(
            &log_b,
            r#"{"kind":"tool-call-decided","ts":5000,"sessionId":"s_session_b","decision":"deny","stage":"safety"}"#,
        )
        .unwrap();

        // 跑 list_sessions_in(不传 current_session_id → 没有 is_open session)
        let sessions = list_sessions_in(&base, "s_other").expect("list");
        assert_eq!(sessions.len(), 2, "two sessions expected");

        // 按 last_event_at 倒序:B (ts=5000) 在前,A (ts=1200) 在后
        assert_eq!(sessions[0].session_id, sid_b);
        assert_eq!(sessions[1].session_id, sid_a);

        let a = &sessions[1];
        assert_eq!(a.total_events, 3);
        assert_eq!(a.user_inputs, 1);
        assert_eq!(a.tool_call_decided, 1);
        assert_eq!(a.tool_call_blocked, 0); // decision=allow → 不算 blocked
                                            // E45b:2(tool-call-completed)+ 3(user-input)= 5 —— user-input
                                            // 的 redactions 必须计入,漏算会让卡片摘要比「已脱敏」badge 少。
        assert_eq!(a.redacted_items, 5);
        assert_eq!(a.started_at, 1000);
        assert_eq!(a.last_event_at, 1200);

        let b = &sessions[0];
        assert_eq!(b.total_events, 1);
        assert_eq!(b.tool_call_decided, 1);
        assert_eq!(b.tool_call_blocked, 1); // decision=deny → blocked
        assert_eq!(b.last_event_at, 5000);

        // 没有 is_open session → 都 false
        assert!(!a.is_open);
        assert!(!b.is_open);
    }

    /// T12(model-gateway Phase 1):第三种带 categories 的事件 kind
    /// (`gateway-scrub`)必须被 SessionEventLite 容忍 —— kind 是
    /// `Option<String>`,未知 kind 落入聚合的 `_` 分支;`categories` 与
    /// `redactions` 是不同字段,绝不混入 redacted_items(口径与前端
    /// auditEval.ts 一致:只认 tool-call-completed / user-input 的
    /// redactions 桶,两侧同步)。
    #[test]
    fn list_sessions_in_tolerates_gateway_scrub_kind() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let sdir = session_dir_in(&base, "gateway");
        std::fs::create_dir_all(&sdir).unwrap();
        let today = Local::now().format("%Y-%m-%d").to_string();
        std::fs::write(
            sdir.join(format!("events-{}.jsonl", today)),
            "{\"kind\":\"gateway-scrub\",\"ts\":1000,\"sessionId\":\"gateway\",\"agent\":\"kimi-code\",\"path\":\"/v1/chat/completions\",\"categories\":[{\"category\":\"deepseek-key\",\"count\":2}],\"bytes\":128,\"action\":\"tokenized\"}\n",
        )
        .unwrap();
        let sessions = list_sessions_in(&base, "x").expect("list");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "gateway");
        assert_eq!(sessions[0].total_events, 1);
        assert_eq!(sessions[0].started_at, 1000);
        // categories 桶不计入 redacted_items(两侧口径同步的关键)。
        assert_eq!(sessions[0].redacted_items, 0);
        assert_eq!(sessions[0].user_inputs, 0);
    }

    #[test]
    fn list_sessions_in_returns_empty_when_base_dir_missing() {
        let temp = tempfile::tempdir().unwrap();
        // base_dir 不存在 → 直接返回空
        let non_existent = temp.path().join("does_not_exist");
        let r = list_sessions_in(&non_existent, "x").expect("empty");
        assert!(r.is_empty());
    }

    #[test]
    fn list_sessions_in_skips_files_not_matching_events_jsonl() {
        // session_dir 里除了 events-*.jsonl 还有 random.txt,验证被过滤掉。
        // 这里用空 events file 而不是 "{}" —— "{}" 会算成 1 个 empty event
        // (serde_json::from_str OK 但字段都缺),total = 1。改成空行让 total = 0。
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let sdir = session_dir_in(&base, "s_extra");
        std::fs::create_dir_all(&sdir).unwrap();
        let today = Local::now().format("%Y-%m-%d").to_string();
        // 写一个匹配的 events 文件(空) + 一个 readme.txt + 一个 notes.jsonl
        // (events-.jsonl 前缀过滤掉 notes-,.jsonl 后缀过滤掉 readme.txt)。
        std::fs::write(sdir.join(format!("events-{}.jsonl", today)), "").unwrap();
        std::fs::write(sdir.join("readme.txt"), "ignore me").unwrap();
        std::fs::write(sdir.join("notes.jsonl"), "ignore me").unwrap();

        // 空 events-{today}.jsonl → 内层 line loop 0 次 → total=0 → 整个 session skip。
        let r = list_sessions_in(&base, "x").expect("list");
        assert!(r.is_empty(), "session with 0 events gets skipped");
    }

    #[test]
    fn list_sessions_in_is_open_window() {
        // current_session_id 命中且 last_event_at 在 5 分钟内 → is_open=true
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let sdir = session_dir_in(&base, "s_open");
        std::fs::create_dir_all(&sdir).unwrap();
        let now = Local::now().timestamp_millis();
        let today = Local::now().format("%Y-%m-%d").to_string();
        std::fs::write(
            sdir.join(format!("events-{}.jsonl", today)),
            format!(r#"{{"kind":"user-input","ts":{}}}"#, now),
        )
        .unwrap();
        let sessions = list_sessions_in(&base, "s_open").unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(
            sessions[0].is_open,
            "matching current_session_id + recent ts → open"
        );
    }

    #[test]
    fn list_sessions_in_tolerates_bad_files_inside_session() {
        // session 里有一个 events file 是坏 json + 一个好 json → list 不崩。
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let sdir = session_dir_in(&base, "s_mixed");
        std::fs::create_dir_all(&sdir).unwrap();
        let today = Local::now().format("%Y-%m-%d").to_string();
        std::fs::write(
            sdir.join(format!("events-{}.jsonl", today)),
            "not-valid-json\n{\"kind\":\"user-input\",\"ts\":42,\"sessionId\":\"s_mixed\"}\n",
        )
        .unwrap();
        let sessions = list_sessions_in(&base, "x").expect("list");
        assert_eq!(sessions.len(), 1);
        // bad line 被 skip,valid line 计入 total=1
        assert_eq!(sessions[0].total_events, 1);
        assert_eq!(sessions[0].user_inputs, 1);
    }

    #[test]
    fn audit_readers_skip_unreadable_event_entries_and_invalid_utf8() {
        let base = tempfile::tempdir().unwrap();
        let dir = session_dir_in(base.path(), "gateway");
        fs::create_dir_all(dir.join("events-2025-01-01.jsonl")).unwrap();
        fs::write(
            dir.join("events-2025-01-02.jsonl"),
            b"{\"kind\":\"user-input\",\"ts\":1}\n\xff\n{\"kind\":\"user-input\",\"ts\":2}",
        )
        .unwrap();

        let path = base.path().to_owned();
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let sessions = list_sessions_in(&path, "").unwrap();
            let events = read_session_in(&path, "gateway").unwrap();
            send.send((sessions[0].total_events, events)).unwrap();
        });
        let (total, events) = receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("无法读取的日志文件不能阻塞相邻事件");
        worker.join().unwrap();
        assert_eq!(total, 2);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["ts"], 1);
        assert_eq!(events[1]["ts"], 2);
    }

    /// read_session_in: 返回所有 events(按文件名排序,文件名按日期序所以也就
    /// 按时间序)。
    #[test]
    fn read_session_in_returns_all_events_in_order() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let sdir = session_dir_in(&base, "s_readback");
        std::fs::create_dir_all(&sdir).unwrap();
        // 写两个日期文件 + 一条非 events-* 的文件。
        std::fs::write(
            sdir.join("events-2025-01-01.jsonl"),
            "{\"kind\":\"user-input\",\"ts\":100}\n{\"kind\":\"user-input\",\"ts\":200}\n",
        )
        .unwrap();
        std::fs::write(
            sdir.join("events-2025-01-02.jsonl"),
            "{\"kind\":\"user-input\",\"ts\":300}\n",
        )
        .unwrap();
        std::fs::write(sdir.join("other.txt"), "ignored").unwrap();
        let events = read_session_in(&base, "s_readback").expect("read");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["ts"], 100);
        assert_eq!(events[1]["ts"], 200);
        assert_eq!(events[2]["ts"], 300);
    }

    /// read_session_in: session 目录不存在 → Ok(vec![]),不报错
    #[test]
    fn read_session_in_returns_empty_for_missing_session() {
        let temp = tempfile::tempdir().unwrap();
        let r = read_session_in(temp.path(), "s_never_existed").expect("read");
        assert!(r.is_empty());
    }

    /// read_session_in: session_id path-traversal → Err
    #[test]
    fn read_session_in_rejects_path_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let r = read_session_in(temp.path(), "../etc");
        assert!(r.is_err());
    }

    /// list_sessions_in: 把 session_id 转 spec 但传非 events-* 文件名,确保
    /// only_events_prefix 过滤工作。
    #[test]
    fn list_sessions_in_skips_non_matching_filenames() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let sdir = session_dir_in(&base, "s_filt");
        std::fs::create_dir_all(&sdir).unwrap();
        let today = Local::now().format("%Y-%m-%d").to_string();
        // 一个匹配文件 + 一个前缀不对(notes-) → 应被过滤
        std::fs::write(
            sdir.join(format!("events-{}.jsonl", today)),
            "{\"kind\":\"user-input\",\"ts\":1}\n",
        )
        .unwrap();
        std::fs::write(sdir.join("notes-2025-01-01.jsonl"), "ignore").unwrap();
        // 只 events- prefix + .jsonl suffix 的文件被纳入。
        let s = list_sessions_in(&base, "x").expect("list");
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].file_count, 1);
        assert_eq!(s[0].total_events, 1);
    }

    /// session directory 但不是 directory(file) → 不被当成 session
    #[test]
    fn list_sessions_in_skips_regular_files_at_top_level() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        // 在 base 里建一个文件("not_a_session")—— 不是 dir → skip
        std::fs::write(base.join("random.txt"), "ignore").unwrap();
        let r = list_sessions_in(&base, "x").expect("list");
        assert!(r.is_empty());
    }

    // ─── v2.1.10 review R2(L-2):prune_old_sessions 保留期 ─────────────────

    /// 构造一个带指定事件日期的 session 目录。
    fn seed_session(base: &Path, sid: &str, event_dates: &[&str]) {
        let sdir = session_dir_in(base, sid);
        std::fs::create_dir_all(&sdir).unwrap();
        for d in event_dates {
            std::fs::write(
                sdir.join(format!("events-{d}.jsonl")),
                "{\"kind\":\"user-input\",\"ts\":1}\n",
            )
            .unwrap();
        }
    }

    #[test]
    fn prune_old_sessions_deletes_stale_keeps_recent() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
        seed_session(&base, "s_old", &["2026-05-01"]); // 122 天前 → 删
        seed_session(&base, "s_recent", &["2026-08-30"]); // 1 天前 → 留
                                                          // 跨天 session:最旧文件超期但最新文件在保留期内 → 按最新日期留。
        seed_session(&base, "s_spanning", &["2026-01-01", "2026-08-25"]);
        let removed = prune_old_sessions_at(&base, 90, today).expect("prune");
        assert_eq!(removed, 1);
        assert!(!session_dir_in(&base, "s_old").exists());
        assert!(session_dir_in(&base, "s_recent").exists());
        assert!(
            session_dir_in(&base, "s_spanning").exists(),
            "session with any in-window event must be kept (age = newest event)"
        );
    }

    #[test]
    fn prune_old_sessions_boundary_exactly_keep_days() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
        // age == keep_days(恰好 90 天)→ 删(与 app_log rotate 的 >= 语义对齐)
        seed_session(&base, "s_edge_old", &["2026-06-02"]);
        // age == keep_days - 1(89 天)→ 留
        seed_session(&base, "s_edge_new", &["2026-06-03"]);
        let removed = prune_old_sessions_at(&base, 90, today).expect("prune");
        assert_eq!(removed, 1);
        assert!(!session_dir_in(&base, "s_edge_old").exists());
        assert!(session_dir_in(&base, "s_edge_new").exists());
    }

    #[test]
    fn prune_old_sessions_skips_undatable_and_future_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
        // 只有 reports/(无可解析 events 文件)→ fail-safe 不删
        let sdir = session_dir_in(&base, "s_reports_only");
        std::fs::create_dir_all(sdir.join("reports")).unwrap();
        std::fs::write(sdir.join("reports").join("r.json"), "{}").unwrap();
        // 未来日期(时钟偏移)→ 不动
        seed_session(&base, "s_future", &["2027-01-01"]);
        // 非目录顶层条目 → skip
        std::fs::write(base.join("stray.txt"), "ignore").unwrap();
        let removed = prune_old_sessions_at(&base, 90, today).expect("prune");
        assert_eq!(removed, 0);
        assert!(session_dir_in(&base, "s_reports_only").exists());
        assert!(session_dir_in(&base, "s_future").exists());
        assert!(base.join("stray.txt").exists());
    }

    #[test]
    fn prune_old_sessions_zero_keep_days_disables() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
        seed_session(&base, "s_ancient", &["2020-01-01"]);
        let removed = prune_old_sessions_at(&base, 0, today).expect("prune");
        assert_eq!(removed, 0);
        assert!(session_dir_in(&base, "s_ancient").exists());
    }

    #[test]
    fn prune_old_sessions_missing_base_dir_is_noop() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("does_not_exist");
        let removed = prune_old_sessions_at(
            &missing,
            90,
            chrono::NaiveDate::from_ymd_opt(2026, 8, 31).unwrap(),
        )
        .expect("prune");
        assert_eq!(removed, 0);
    }
}
