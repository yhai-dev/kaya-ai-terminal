//! Per-tab history file I/O helpers. Used by the Tauri commands in
//! `src-tauri/src/history_tauri.rs` and (eventually) the kaya-cli.
//!
//! All `*_impl` functions are pure (no Tauri State, no global
//! mutable state) so they can be unit-tested with `tempfile::tempdir`.
//! The Tauri commands are thin wrappers that delegate to these.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use crate::pty::env::get_home_dir;

/// Validate a tab_id to prevent path traversal in `history_path_for_tab`.
/// Today the frontend always generates UUIDs via `crypto.randomUUID()`, but
/// the Tauri command surface is a public IPC boundary — defense in depth.
///
/// Returns true iff `s` is non-empty, ≤ 64 chars, and contains only
/// `[A-Za-z0-9_-]`. This accepts the standard UUID format
/// (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`) and the project's `tab_xxx`
/// IDs, but rejects `..`, `/`, shell metacharacters, etc.
pub fn is_valid_tab_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Set file mode to 0o600 (owner read/write only). History files routinely
/// contain shell-typed credentials (mysql -pPwd, redis AUTH, psql heredocs);
/// world-readable 0o644 is a leak on shared hosts. This helper is a no-op
/// on non-Unix platforms (where the concept doesn't apply).
///
/// Round-111 review C3: returns `Result<(), String>` (instead of swallowing
/// errors with `let _ =`) so a failed chmod (sandbox, read-only mount,
/// iCloud-synced dir with APFS racing on metadata) propagates back to the
/// caller. The caller (`write_history_impl` / `append_tab_to_global_impl`)
/// returns the error to the Tauri IPC, which surfaces it as a user-visible
/// error rather than a silent privacy leak.
#[cfg(unix)]
fn set_owner_only_permissions(path: &PathBuf) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| {
        format!(
            "set_owner_only_permissions({}): metadata failed: {e}",
            path.display()
        )
    })?;
    let mut perms = meta.permissions();
    perms.set_mode(0o600);
    std::fs::set_permissions(path, perms).map_err(|e| {
        format!(
            "set_owner_only_permissions({}): chmod 0o600 failed: {e}",
            path.display()
        )
    })
}

#[cfg(not(unix))]
fn set_owner_only_permissions(_path: &PathBuf) -> Result<(), String> {
    Ok(())
}

/// Returns the absolute path to `~/.kaya/history/`. Caller is
/// responsible for creating the directory (helpers below do so).
pub fn history_dir() -> PathBuf {
    // home 单点解析(Windows 移植 Phase 1a);两者都未设时退回空
    // PathBuf(join 出相对路径,与签名调整前的 unset-HOME 行为一致)。
    get_home_dir()
        .unwrap_or_default()
        .join(".kaya")
        .join("history")
}

/// Returns the absolute path to a tab's HISTFILE.
pub fn history_path_for_tab(tab_id: &str) -> PathBuf {
    history_dir().join(format!("{}.history", tab_id))
}

/// 全局历史文件的绝对路径。
///
/// Unix:用户自己的 `~/.zsh_history` —— 刻意用这个固定文件名而不是读
/// 用户的 $HISTFILE,因为我们的 per-session `.zshrc` 在用户 `.zshrc`
/// 之前 source,那行 HISTFILE 跑时 $HISTFILE 可能还是 zsh 编译内置默认;
/// 硬编码路径与我们的 `.zshrc` 写入目标一致(见 `install_session_zshrc`)。
///
/// Windows(2026-09-11 M3):pwsh 没有 `~/.zsh_history` 语义,改用 kaya
/// 自管的 `~/.kaya/history/global.history`,避免创建无人读的 `.zsh_history`
/// 或把 PSReadLine 行合并进用户真实 zsh 历史。
///
/// 该文件名也是 `prune_history_orphans` 的豁免名 —— 它落在 history 目录内,
/// stem `global` 又是合法 tab_id,不豁免就会被孤儿清理当已关 tab 删掉
/// (2026-09-11 review 修复)。
pub const GLOBAL_HISTORY_FILENAME: &str = "global.history";

pub fn global_history_path() -> PathBuf {
    // 2026-09-11(M3):Windows 的 shell 是 pwsh,没有 `~/.zsh_history` 语义。
    // 旧实现无条件用 `~/.zsh_history`,Windows 上既会创建一个没人读的
    // 杂散文件,又会把 PSReadLine 格式的行合并进去(若用户另装了 zsh
    // 会污染其真实历史)。Windows 改用 kaya 自管的全局历史文件,seed /
    // merge 逻辑不变(PSReadLine 的 per-tab `HistorySavePath` 仍是每 tab
    // 的来源)。
    if cfg!(windows) {
        history_dir().join(GLOBAL_HISTORY_FILENAME)
    } else {
        get_home_dir().unwrap_or_default().join(".zsh_history")
    }
}

/// Read the full content of a tab's HISTFILE. Returns Ok(empty
/// string) if the file doesn't exist (fresh tab).
pub fn read_history_impl(tab_id: &str) -> Result<String, String> {
    if !is_valid_tab_id(tab_id) {
        return Err(format!("invalid tab_id: {tab_id:?}"));
    }
    let path = history_path_for_tab(tab_id);
    match fs::read(&path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("read({}) failed: {e}", path.display())),
    }
}

/// Hard ceiling on the `content` payload accepted by `write_history_impl`.
/// Defense in depth (round-114 security review follow-up #1): this IPC
/// is not currently called from any production caller — `install_session_zshrc`
/// writes HISTFILE indirectly via zsh, not via this IPC — but a future or
/// compromised frontend could pass a multi-hundred-MiB string and fill
/// the user's disk. Real HISTFILE content is zsh command lines
/// (HISTSIZE=50000 × ~80 bytes/line = ~4 MiB worst case), so 10 MiB
/// gives 2.5× headroom while refusing pathological payloads.
pub const WRITE_HISTORY_MAX_BYTES: usize = 10 * 1024 * 1024;

/// Write content to a tab's HISTFILE, overwriting any existing file.
/// Creates the parent directory if missing. Idempotent — caller can
/// call multiple times to "reset" the file.
pub fn write_history_impl(tab_id: &str, content: &str) -> Result<(), String> {
    if !is_valid_tab_id(tab_id) {
        return Err(format!("invalid tab_id: {tab_id:?}"));
    }
    // Round-114 security review follow-up #1: reject oversize payloads
    // before they touch the filesystem. `content.len()` is the BYTE
    // length (Rust strings are UTF-8 byte buffers); this matches what
    // `fs::write` would actually write. The check fires BEFORE
    // `create_dir_all` so a malicious caller can't even create the
    // parent directory tree with an oversize payload.
    if content.len() > WRITE_HISTORY_MAX_BYTES {
        return Err(format!(
            "write_history({tab_id:?}): content {} bytes exceeds WRITE_HISTORY_MAX_BYTES={}",
            content.len(),
            WRITE_HISTORY_MAX_BYTES
        ));
    }
    let path = history_path_for_tab(tab_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all({}) failed: {e}", parent.display()))?;
    }
    // Round-119 review CRITICAL #1 (privacy): create the file with
    // mode 0o600 atomically via `OpenOptions::mode()` instead of
    // `fs::write` + post-hoc `chmod`. The old flow had a TOCTOU
    // race: if `set_owner_only_permissions` failed (iCloud-synced
    // dir, APFS racing, sandbox), the file lingered on disk with
    // the process umask (typically 0o644), exposing typed credentials
    // to other users on the system. With `mode(0o600)` set at
    // `open` time, the kernel atomically creates the file with
    // owner-only rw — there's no intermediate state visible to
    // other processes. The post-hoc `set_owner_only_permissions`
    // call below is kept as a defense-in-depth: it would correct
    // any pre-existing file (e.g. one written by an older
    // round-118 binary) that may have been left at the wrong
    // mode, and on non-unix platforms `OpenOptionsExt::mode` is
    // unavailable so we fall back to the chmod path.
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true).mode(0o600);
        let mut f = opts
            .open(&path)
            .map_err(|e| format!("open({}) failed: {e}", path.display()))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("write_all({}) failed: {e}", path.display()))?;
        f.flush()
            .map_err(|e| format!("flush({}) failed: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&path, content).map_err(|e| format!("write({}) failed: {e}", path.display()))?;
    }
    set_owner_only_permissions(&path)?;
    Ok(())
}

/// 读取全局历史文件(`global_history_path()`;Unix 为 `~/.zsh_history`,
/// Windows 为 `~/.kaya/history/global.history`)并写入
/// `~/.kaya/history/<tab_id>.history`。
/// If the global file doesn't exist (fresh install), creates an empty
/// tab HISTFILE. Creates the parent directory if missing.
///
/// Round-119 review CRITICAL #1 (perf): this function used to
/// unconditionally `fs::read` global and `fs::write` the per-tab
/// file on every call. With N persisted tabs at boot, that's
/// N×O(file_size) reads + writes + 200 MiB of heap churn for a
/// 50-tab user. Both call sites (App.tsx boot IIFE; terminalTabs.ts
/// ⌘T path) only invoke this when the per-tab HISTFILE either
/// doesn't exist (clean post-close restart) or is stale
/// (force-quit; but post-round-119 INC_APPEND_HISTORY +
/// SHARE_HISTORY means any in-HISTFILE commands are already
/// flushed to global, so overwriting them is correct). So we
/// short-circuit when the per-tab file exists — the byte content
/// matches global by construction.
pub fn copy_global_to_tab_impl(tab_id: &str) -> Result<(), String> {
    if !is_valid_tab_id(tab_id) {
        return Err(format!("invalid tab_id: {tab_id:?}"));
    }
    let tab_path = history_path_for_tab(tab_id);
    if tab_path.exists() {
        return Ok(());
    }
    let global = global_history_path();
    let content = match fs::read(&global) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(format!("read({}) failed: {e}", global.display()));
        }
    };
    write_history_impl(tab_id, &content)
}

/// 把 `~/.kaya/history/<tab_id>.history` 的内容追加到全局历史
/// (`global_history_path()`;Unix `~/.zsh_history`,Windows
/// `~/.kaya/history/global.history`),跳过已存在的行(byte-exact 匹配)。
/// 对同一内容重复调用幂等。
///
/// This handles the "tab close → reopen → close" case: the second
/// close would otherwise re-append the same commands. zsh history
/// lines include timestamps, so byte-exact match works as long as
/// the tab's HISTFILE wasn't rewritten between the two closes.
pub fn append_tab_to_global_impl(tab_id: &str) -> Result<(), String> {
    let _lock = MERGE_LOCK.lock();
    if !is_valid_tab_id(tab_id) {
        return Err(format!("invalid tab_id: {tab_id:?}"));
    }
    let tab_path = history_path_for_tab(tab_id);
    let tab_content = match fs::read(&tab_path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("read({}) failed: {e}", tab_path.display())),
    };
    let global_path = global_history_path();
    let existing = match fs::read(&global_path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("read({}) failed: {e}", global_path.display())),
    };

    // round-115: build the dedup HashSet from `existing.lines()`. The
    // eager read is intentional — the alternative (BufReader::lines())
    // would allocate 50k+ String per line vs the eager path's single
    // allocation. The 4 MiB peak for HISTSIZE=50000 fits in any modern
    // machine's RAM, so we trade a one-shot alloc for fewer total allocs.
    //
    // Known bottleneck (PROGRESS.md P2-backlog): for power users with
    // HISTSIZE=1M or larger, the read+hash cycle takes 1-3s and blocks
    // the close path. A future round should add a sidecar offset file
    // (`~/.kaya/history/merged-<tab_id>.offset`) that records the byte
    // offset of the last successful merge per tab, so subsequent merges
    // only read+dedup the new tail. Until then, accept the freeze as a
    // known cost of the round-111 C7 awaiting change.
    let existing_lines: std::collections::HashSet<&str> = existing.lines().collect();

    let new_lines: Vec<&str> = tab_content
        .lines()
        .filter(|line| !existing_lines.contains(line))
        .collect();

    if new_lines.is_empty() {
        return Ok(());
    }

    if let Some(parent) = global_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all({}) failed: {e}", parent.display()))?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&global_path)
        .map_err(|e| format!("open({}) failed: {e}", global_path.display()))?;
    let needs_leading_nl = !existing.is_empty() && !existing.ends_with('\n');
    if needs_leading_nl {
        file.write_all(b"\n")
            .map_err(|e| format!("write failed: {e}"))?;
    }
    for line in &new_lines {
        file.write_all(line.as_bytes())
            .map_err(|e| format!("write failed: {e}"))?;
        file.write_all(b"\n")
            .map_err(|e| format!("write failed: {e}"))?;
    }
    file.flush().map_err(|e| format!("flush failed: {e}"))?;
    // review 修复:【不】对用户自己的 `~/.zsh_history` 强制 chmod 0o600。
    // 那是用户文件 —— 刻意设过 0640/0644(组共享 / dotfiles 同步)会被
    // 静默覆盖;若是符号链接(dotfiles 管理常见),set_permissions 跟随链接
    // 修改目标。自有文件(~/.kaya/history/ 下)的 0o600 保护在
    // `write_history_impl`(line 168)里做,这里是用户 home 的文件,只追加
    // 不碰 mode。
    Ok(())
}

/// round-114 (P0-E): module-wide merge lock. See `append_tab_to_global_impl`
/// for the race this closes — two concurrent merges (round-111 C6 +
/// `mergeAllAliveTabHistory`'s `Promise.allSettled` fan-out) would each
/// independently read the global history and dedup-append, leading
/// to duplicate entries in `~/.zsh_history`.
///
/// `parking_lot::Mutex::new(())` is a const fn so the static is
/// initialized at module load — no lazy / first-call indirection.
static MERGE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Process-wide test mutex for HOME-mutation tests, shared with
/// `llm::agent::tests` (which also overrides HOME for debug-capture
/// tempdirs). `pty::env::ENV_LOCK` re-exports this same mutex:
/// `std::env::set_var("HOME", …)` is process-global, and a private
/// per-module lock does not coordinate across modules — a history
/// test's HomeGuard could save/restore HOME while an agent test had
/// swapped it, producing NotFound failures when the tempdir was
/// cleaned up mid-flight.
#[cfg(test)]
pub(crate) static HOME_ENV_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Delete a tab's HISTFILE. Idempotent — missing file is not an error.
pub fn delete_history_impl(tab_id: &str) -> Result<(), String> {
    if !is_valid_tab_id(tab_id) {
        return Err(format!("invalid tab_id: {tab_id:?}"));
    }
    let path = history_path_for_tab(tab_id);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove_file({}) failed: {e}", path.display())),
    }
}

/// Delete every `~/.kaya/history/<id>.history` file whose `id` is NOT
/// in `keep_tab_ids`. Round-113 (2026-07-12): boot-time orphan prune.
///
/// Pre-fix this IPC didn't exist. The flow was:
///   1. User closes tab → closeTab calls append_history_to_global
///   2. closeTab DOES NOT delete the per-tab HISTFILE (pre-round-113)
///   3. If the user quits the app between step 1 and a hypothetical
///      delete, the per-tab file stays on disk forever.
///
/// closeTab now also calls delete_history inline (round-113 fix), so
/// this prune is the crash-recovery safety net for the close →
/// delete race. Any file in `~/.kaya/history/*.history` whose id is
/// not in the current `terminal.tabs[]` after rehydrate is an orphan
/// (the tab was closed before app quit) and gets removed.
///
/// Returns the count of files deleted (for log diagnostics).
pub fn prune_history_orphans_impl(keep_tab_ids: &[String]) -> Result<usize, String> {
    prune_history_orphans_impl_with_preserve(keep_tab_ids, &[])
}

/// Round-120 self-review F1 fix: variant of prune that also keeps
/// HISTFILEs in `preserve_tab_ids` (tab IDs whose `append_history_to_global`
/// failed during closeTab). The JS side persists the failed-merge set
/// across reloads; this preserves the HISTFILE so a future boot can
/// retry the merge (e.g. after the transient ENOSPC clears).
pub fn prune_history_orphans_impl_with_preserve(
    keep_tab_ids: &[String],
    preserve_tab_ids: &[String],
) -> Result<usize, String> {
    let dir = history_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // history dir doesn't exist yet — fresh install, nothing
            // to prune. Return 0 deletes rather than an error.
            return Ok(0);
        }
        Err(e) => return Err(format!("read_dir({}) failed: {e}", dir.display())),
    };

    let mut keep: std::collections::HashSet<&str> =
        keep_tab_ids.iter().map(|s| s.as_str()).collect();
    // Round-120 F1 fix: also keep tab_ids that the JS side flagged
    // for preservation (their merge failed during closeTab and we
    // want to retry on a future boot). union semantics: anything in
    // either set survives.
    for id in preserve_tab_ids {
        keep.insert(id.as_str());
    }

    let mut deleted = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        // 2026-09-11 review 修复(Windows):全局历史文件就落在本目录里,
        // 其 stem `global` 是合法 tab_id,会被当成已关 tab 的 HISTFILE 删掉
        // —— 每次启动都会抹掉已关 tab 合并进来、只存在于全局文件里的历史。
        // 按文件名豁免(Unix 的全局文件在 home 目录,这里永不命中,零影响)。
        if name_str == GLOBAL_HISTORY_FILENAME {
            continue;
        }
        // Expecting `<tab_id>.history`. Anything else in the dir
        // (future format, partial writes, user-placed files) is left
        // alone — we don't recognize it as a tab history file.
        let Some(stem) = name_str.strip_suffix(".history") else {
            continue;
        };
        // Validate the stem looks like a tab_id. If not, leave it
        // alone — could be a partial write or future format.
        if !is_valid_tab_id(stem) {
            continue;
        }
        if keep.contains(stem) {
            continue;
        }
        // Orphan — delete. Errors are logged but don't abort the
        // whole pass; we want best-effort cleanup of as many orphans
        // as possible.
        if let Err(e) = fs::remove_file(entry.path()) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "[prune_history_orphans] remove_file({}) failed: {e}",
                    entry.path().display()
                );
            }
            continue;
        }
        deleted += 1;
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shared with `llm::agent::tests` (see HOME_ENV_LOCK at module
    // level) — a private lock here raced agent tests that also
    // override HOME.
    use super::HOME_ENV_LOCK as HOME_LOCK;

    /// 写全局历史文件。Windows 下 `global_history_path()` 落在
    /// `history_dir()` 内(2026-09-11 M3),测试直接 `fs::write` 会在目录尚未
    /// 创建时失败 —— windows-latest 上 4 个用例正是这样挂的。先确保父目录存在。
    fn write_global_history(content: &str) {
        fs::create_dir_all(history_dir()).unwrap();
        fs::write(global_history_path(), content).unwrap();
    }

    /// Test-only helper: set $HOME to a tempdir. Returns a guard
    /// that restores HOME + cleans up the tempdir on drop.
    ///
    /// Windows CI 修复(2026-08-25):同时把 USERPROFILE 钉到同一
    /// tempdir —— get_home_dir 在 Windows 上 USERPROFILE 优先,只改
    /// HOME 会让测试读写 runner 的真实用户目录(各用例结果依赖
    /// 真实目录内容,prune 类断言直接挂,还有误删风险)。Unix 上
    /// USERPROFILE 只是 HOME 缺失时的 fallback,同值无害。
    struct HomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        _tmp: PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp = std::env::temp_dir().join(format!("kaya-hist-test-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            std::env::set_var("HOME", &tmp);
            std::env::set_var("USERPROFILE", &tmp);
            Self {
                previous,
                previous_userprofile,
                _tmp: tmp,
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
            let _ = fs::remove_dir_all(&self._tmp);
        }
    }

    #[test]
    fn history_dir_returns_kaya_history_path() {
        let dir = history_dir();
        assert!(dir.ends_with(".kaya/history"));
    }

    #[test]
    fn history_path_for_tab_appends_tab_id_and_extension() {
        let path = history_path_for_tab("abc-123");
        // Windows CI 修复(2026-08-25):按 Path 组件比较后缀,不做
        // 字符串 ends_with —— Windows 上路径分隔符是 `\`,字符串
        // 比较 `/` 形态必挂;Path::ends_with 逐组件匹配,两平台一致。
        assert!(path.ends_with(std::path::Path::new(".kaya/history/abc-123.history")));
    }

    #[test]
    fn read_history_impl_returns_empty_when_file_missing() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let content = read_history_impl("nonexistent").unwrap();
        assert_eq!(content, "");
    }

    #[test]
    fn write_then_read_roundtrips_content() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_history_impl("tab-rw", ": 1700000000:0;ls\n").unwrap();
        let content = read_history_impl("tab-rw").unwrap();
        assert_eq!(content, ": 1700000000:0;ls\n");
    }

    #[test]
    fn write_history_impl_creates_parent_dir() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_history_impl("tab-cd", "x").unwrap();
        assert!(history_dir().is_dir());
    }

    #[test]
    fn write_history_impl_overwrites_existing() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_history_impl("tab-ow", "first").unwrap();
        write_history_impl("tab-ow", "second").unwrap();
        let content = read_history_impl("tab-ow").unwrap();
        assert_eq!(content, "second");
    }

    /// Round-119 review CRITICAL #1: the per-tab HISTFILE MUST be
    /// created with mode 0o600 atomically (no TOCTOU window where a
    /// leaked default-umask file exposes typed credentials). The
    /// `set_owner_only_permissions` post-call is defense-in-depth
    /// for any pre-round-119 file; the atomic 0o600 happens at
    /// `OpenOptions::mode` time. Regression guard: if a future
    /// refactor switches back to `fs::write` + post-hoc chmod,
    /// this assertion fails on the umask-leaked state.
    #[cfg(unix)]
    #[test]
    fn write_history_impl_creates_file_with_mode_0600_atomically() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_history_impl("tab-600", "secret").unwrap();
        let path = history_path_for_tab("tab-600");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "per-tab HISTFILE must be 0o600 (was 0o{:o}); the round-119 \
             review caught a TOCTOU race where post-hoc chmod could fail \
             and leave the file at the process umask (typically 0o644) — \
             see PRIVACY.md layer 3 + PR `fix(history): close restart-path \
             history loss across 4 layers`",
            mode
        );
    }

    #[test]
    fn copy_global_to_tab_impl_copies_when_global_exists() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_global_history(": 1:0;cmd\n");
        copy_global_to_tab_impl("tab-copy").unwrap();
        let content = read_history_impl("tab-copy").unwrap();
        assert_eq!(content, ": 1:0;cmd\n");
    }

    #[test]
    fn copy_global_to_tab_impl_creates_empty_when_global_missing() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        copy_global_to_tab_impl("tab-empty").unwrap();
        let content = read_history_impl("tab-empty").unwrap();
        assert_eq!(content, "");
    }

    /// Round-119 review CRITICAL #1 (perf): if the per-tab HISTFILE
    /// already exists, `copy_global_to_tab_impl` MUST be a no-op
    /// (return Ok early) so the boot IIFE doesn't do N redundant
    /// `fs::read(~/.zsh_history)` calls. The skip is safe because
    /// round-119's INC_APPEND_HISTORY + SHARE_HISTORY guarantees
    /// the per-tab HISTFILE's commands are already in global —
    /// re-writing would just write the same content back. The
    /// stale App.tsx comment "no-op when per-tab HISTFILE exists"
    /// was wrong pre-round-119 (the Rust side did read+write
    /// unconditionally); the Rust impl is now actually the
    /// short-circuit the comment claimed.
    #[test]
    fn copy_global_to_tab_impl_is_noop_when_tab_history_already_exists() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let tab_id = "tab-pre-exists";
        // Pre-seed the per-tab HISTFILE with distinctive content
        // (NOT the same as global). If the impl reads+overwrites,
        // the content would change.
        let pre = ": 1:0;pre-existing-tab-content\n";
        write_history_impl(tab_id, pre).unwrap();
        // Write different content to global. The impl should NOT
        // read global at all (the per-tab file exists).
        write_global_history(": 9999:0;global-cmd\n");
        copy_global_to_tab_impl(tab_id).unwrap();
        // The per-tab content must be UNCHANGED — the impl skipped.
        let after = read_history_impl(tab_id).unwrap();
        assert_eq!(
            after, pre,
            "per-tab HISTFILE must not be overwritten when it exists"
        );
    }

    #[test]
    fn append_tab_to_global_impl_appends_lines() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_global_history(": 1:0;old\n");
        write_history_impl("tab-app", ": 2:0;new\n").unwrap();
        append_tab_to_global_impl("tab-app").unwrap();
        let content = fs::read_to_string(global_history_path()).unwrap();
        assert!(content.contains(": 1:0;old"));
        assert!(content.contains(": 2:0;new"));
    }

    #[test]
    fn append_tab_to_global_impl_skips_duplicate_lines() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_global_history(": 1:0;cmd\n");
        write_history_impl("tab-dup", ": 1:0;cmd\n").unwrap();
        append_tab_to_global_impl("tab-dup").unwrap();
        let content = fs::read_to_string(global_history_path()).unwrap();
        assert_eq!(content.matches(": 1:0;cmd").count(), 1);
    }

    #[test]
    fn append_tab_to_global_impl_noop_when_tab_missing() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_global_history(": 1:0;existing\n");
        append_tab_to_global_impl("never-existed").unwrap();
        let content = fs::read_to_string(global_history_path()).unwrap();
        assert_eq!(content, ": 1:0;existing\n");
    }

    #[test]
    fn delete_history_impl_removes_file() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_history_impl("tab-del", "x").unwrap();
        assert!(history_path_for_tab("tab-del").exists());
        delete_history_impl("tab-del").unwrap();
        assert!(!history_path_for_tab("tab-del").exists());
    }

    // round-114 (P0-E) regression test: the round-111 C6
    // `mergeAllAliveTabHistory` fans out N parallel Rust tasks
    // (`Promise.allSettled`); each task used to read+dedup+write
    // ~/.zsh_history independently. Pre-fix, two concurrent
    // append_tab_to_global_impl calls with overlapping lines would
    // each consider their own lines "new" and write duplicates.
    //
    // The test spawns two threads, each appending a partial-overlap
    // set of lines, and asserts the resulting `~/.zsh_history`
    // contains each unique line exactly once. Pre-fix the assertion
    // would fail with two copies of "shared" lines.
    #[test]
    fn append_tab_to_global_impl_concurrent_calls_produce_no_duplicates() {
        use std::sync::Arc;
        use std::sync::Barrier;
        use std::thread;

        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        // Two tabs with overlapping lines so the dedup actually
        // matters (the pre-fix code would still write duplicates
        // when each task's snapshot didn't include the other's
        // in-flight appends).
        write_history_impl("tab-a", ": 1:0;a\n: 2:0;shared\n").unwrap();
        write_history_impl("tab-b", ": 3:0;b\n: 4:0;shared\n").unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let b1 = Arc::clone(&barrier);
        let b2 = Arc::clone(&barrier);
        let h1 = thread::spawn(move || {
            b1.wait();
            append_tab_to_global_impl("tab-a")
        });
        let h2 = thread::spawn(move || {
            b2.wait();
            append_tab_to_global_impl("tab-b")
        });
        h1.join().unwrap().unwrap();
        h2.join().unwrap().unwrap();

        let content = fs::read_to_string(global_history_path()).unwrap();
        // Each unique line must appear exactly once.
        for line in [": 1:0;a", ": 2:0;shared", ": 3:0;b", ": 4:0;shared"] {
            assert_eq!(
                content.matches(line).count(),
                1,
                "line {:?} appears multiple times — concurrency race not serialized. content:\n{}",
                line,
                content
            );
        }
    }

    #[test]
    fn delete_history_impl_is_idempotent() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        delete_history_impl("never-existed").unwrap();
    }

    // ─── Round-113: prune_history_orphans_impl ────────────────────────
    //
    // Boot-time orphan cleanup. Deletes `~/.kaya/history/<id>.history`
    // files whose id is NOT in `keep_tab_ids`. Closes the disk leak
    // where every closed tab left its per-tab HISTFILE on disk
    // forever. Companion to the inline `delete_history` call in
    // closeTab — covers the close → quit race.

    #[test]
    fn prune_history_orphans_impl_removes_only_unlisted_files() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        // Three tabs: tab-a and tab-b should survive (in keep list);
        // tab-orphan should be removed (not in keep list).
        write_history_impl("tab-a", "alive-a\n").unwrap();
        write_history_impl("tab-b", "alive-b\n").unwrap();
        write_history_impl("tab-orphan", "stale\n").unwrap();
        assert!(history_path_for_tab("tab-a").exists());
        assert!(history_path_for_tab("tab-b").exists());
        assert!(history_path_for_tab("tab-orphan").exists());

        let keep: Vec<String> = vec!["tab-a".into(), "tab-b".into()];
        let deleted = prune_history_orphans_impl(&keep).unwrap();

        assert_eq!(deleted, 1);
        assert!(history_path_for_tab("tab-a").exists(), "tab-a must survive");
        assert!(history_path_for_tab("tab-b").exists(), "tab-b must survive");
        assert!(
            !history_path_for_tab("tab-orphan").exists(),
            "tab-orphan must be gone"
        );
    }

    #[test]
    fn prune_history_orphans_impl_empty_keep_list_deletes_everything() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_history_impl("tab-x", "x").unwrap();
        write_history_impl("tab-y", "y").unwrap();
        let deleted = prune_history_orphans_impl(&[]).unwrap();
        assert_eq!(deleted, 2);
        assert!(!history_path_for_tab("tab-x").exists());
        assert!(!history_path_for_tab("tab-y").exists());
    }

    #[test]
    fn prune_history_orphans_impl_returns_zero_when_dir_missing() {
        // Fresh install — ~/.kaya/history/ doesn't exist yet.
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        // Don't create any files. The history dir itself doesn't
        // exist until a tab writes its first history line.
        let deleted = prune_history_orphans_impl(&[]).unwrap();
        assert_eq!(deleted, 0);
    }

    #[test]
    fn prune_history_orphans_impl_ignores_files_with_unknown_suffix() {
        // Files that don't match `<tab_id>.history` are left alone —
        // could be user-placed files, partial writes, or future
        // format variants.
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_history_impl("tab-keep", "x").unwrap();
        // Drop a foreign file with a different suffix.
        let foreign = history_dir().join("not-a-tab-history.txt");
        fs::write(&foreign, "user data").unwrap();
        // Drop a file that LOOKS like a history file but has an
        // invalid tab_id (path traversal attempt). Should NOT be
        // touched by the prune — invalid tab_ids bypass the
        // !is_valid_tab_id guard and stay on disk.
        let evil = history_dir().join("..slashdot.history");
        fs::write(&evil, "x").unwrap();
        // For this test, is_valid_tab_id("..slashdot") returns false
        // (it contains ".."), so the prune will leave it. Good —
        // we don't want prune_history_orphans deleting things it
        // can't recognize as legitimate tab history files.

        let keep: Vec<String> = vec!["tab-keep".into()];
        let deleted = prune_history_orphans_impl(&keep).unwrap();
        assert_eq!(deleted, 0); // no orphans in this setup
        assert!(history_path_for_tab("tab-keep").exists());
        assert!(foreign.exists(), "foreign suffix file must not be deleted");
        assert!(
            evil.exists(),
            "invalid-tab_id file must not be deleted by prune"
        );
    }

    #[test]
    fn prune_history_orphans_preserves_global_history_file() {
        // 2026-09-11 review 修复(Windows):`global.history` 与 per-tab HISTFILE
        // 同目录,stem `global` 是合法 tab_id。若被孤儿清理删掉,已关 tab 合并
        // 进全局、只此一份的历史每次启动就没了。用空 keep 跑(最激进的删除)
        // 断言全局文件存活。
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let global = history_dir().join(GLOBAL_HISTORY_FILENAME);
        fs::create_dir_all(history_dir()).unwrap();
        fs::write(&global, ": 1:0;merged-from-closed-tab\n").unwrap();
        write_history_impl("tab-orphan", "stale\n").unwrap();

        let deleted = prune_history_orphans_impl(&[]).unwrap();

        assert_eq!(deleted, 1, "only the orphan tab HISTFILE should be deleted");
        assert!(
            global.exists(),
            "global history file must survive orphan pruning"
        );
        assert!(!history_path_for_tab("tab-orphan").exists());
    }

    #[test]
    fn prune_history_orphans_impl_with_preserve_keeps_failed_merge_files() {
        // Round-120 F1 lock-in: when closeTab's append_history_to_global
        // fails, the JS side persists the tab_id in localStorage and
        // passes it as `preserve_tab_ids` to the boot prune. The
        // HISTFILE must survive even though the tab is no longer in
        // the live `terminal.tabs[]` (and therefore not in keep).
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_history_impl("tab-merged-good", "x").unwrap();
        write_history_impl("tab-merged-failed", "y").unwrap();
        // Simulate boot state: keep has only the alive tab,
        // preserve has the failed-merge tab whose HISTFILE must
        // NOT be deleted by the sweep.
        let keep: Vec<String> = vec!["tab-merged-good".into()];
        let preserve: Vec<String> = vec!["tab-merged-failed".into()];
        let deleted = prune_history_orphans_impl_with_preserve(&keep, &preserve).unwrap();
        assert_eq!(deleted, 0);
        assert!(history_path_for_tab("tab-merged-good").exists());
        // The crucial assertion: failed-merge HISTFILE survives
        // even though it's NOT in `keep`. Pre-fix this file would
        // be deleted on next boot, silently losing the user's
        // commands.
        assert!(
            history_path_for_tab("tab-merged-failed").exists(),
            "failed-merge HISTFILE must be preserved via preserve_tab_ids"
        );
    }

    #[test]
    fn prune_history_orphans_impl_keeps_files_for_tabs_in_keep_list() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        write_history_impl("tab-keep-1", "x").unwrap();
        write_history_impl("tab-keep-2", "y").unwrap();
        let keep: Vec<String> = vec![
            "tab-keep-1".into(),
            "tab-keep-2".into(),
            "tab-missing".into(), // not on disk — no-op
        ];
        let deleted = prune_history_orphans_impl(&keep).unwrap();
        assert_eq!(deleted, 0);
        assert!(history_path_for_tab("tab-keep-1").exists());
        assert!(history_path_for_tab("tab-keep-2").exists());
    }

    #[test]
    fn is_valid_tab_id_accepts_uuid() {
        assert!(is_valid_tab_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(is_valid_tab_id("tab_abc123"));
        assert!(is_valid_tab_id("a-b-c"));
    }

    #[test]
    fn is_valid_tab_id_rejects_path_traversal() {
        assert!(!is_valid_tab_id("../foo"));
        assert!(!is_valid_tab_id("/etc/passwd"));
        assert!(!is_valid_tab_id(""));
        assert!(!is_valid_tab_id("a/b"));
        assert!(!is_valid_tab_id("a b"));
        assert!(!is_valid_tab_id("a$b"));
        // > 64 chars
        assert!(!is_valid_tab_id(&"a".repeat(65)));
    }

    #[test]
    fn write_history_impl_rejects_invalid_tab_id() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let result = write_history_impl("../escape", "x");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("invalid tab_id"));
    }

    // Round-114 security review follow-up #1: write_history_impl must
    // reject oversize payloads before they touch the filesystem. The
    // IPC surface is publicly callable from any frontend code; a
    // compromised page could otherwise write hundreds of MiB and fill
    // the user's disk. The cap (10 MiB) is 2.5× above the realistic
    // HISTFILE worst case (HISTSIZE=50000 × ~80 bytes/line ≈ 4 MiB).
    #[test]
    fn write_history_impl_rejects_oversize_content() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        // content.len() must exceed the cap; use a string that's
        // exactly 1 byte over so the test would fail with
        // off-by-one boundary drift in either direction.
        let oversize = "x".repeat(WRITE_HISTORY_MAX_BYTES + 1);
        let result = write_history_impl("tab-oversize", &oversize);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("exceeds WRITE_HISTORY_MAX_BYTES"),
            "unexpected error message: {err}"
        );
        // The file must NOT have been created — the size check fires
        // before fs::write.
        assert!(!history_path_for_tab("tab-oversize").exists());
    }

    #[test]
    fn write_history_impl_accepts_content_at_size_cap() {
        // Boundary case: exactly WRITE_HISTORY_MAX_BYTES bytes is OK.
        // Off-by-one regression guard — pre-fix the check was strict
        // `<` and would have rejected the cap itself.
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let at_cap = "x".repeat(WRITE_HISTORY_MAX_BYTES);
        write_history_impl("tab-at-cap", &at_cap)
            .expect("content at WRITE_HISTORY_MAX_BYTES should be accepted");
        assert!(history_path_for_tab("tab-at-cap").exists());
    }
}
