//! Tauri command wrappers around `kaya_core::history::io::*`.
//!
//! All commands follow the project's `{ args: { ... } }` shape with
//! snake_case field names (see CLAUDE.md "Tauri command call shape").
//! Wire-format regressions are caught by `tauri-wrappers.test.ts`.

use serde::{Deserialize, Serialize};

use kaya_core::pty::get_home_dir as core_get_home_dir;

use kaya_core::history::{
    append_tab_to_global_impl, copy_global_to_tab_impl, delete_history_impl,
    prune_history_orphans_impl_with_preserve, read_history_impl, write_history_impl,
};

#[derive(Deserialize)]
pub struct HistoryArgs {
    pub tab_id: String,
}

#[derive(Deserialize)]
pub struct WriteHistoryArgs {
    pub tab_id: String,
    pub content: String,
}

#[derive(Deserialize)]
pub struct PruneHistoryOrphansArgs {
    /// Tab IDs to KEEP. Any `<tab_id>.history` file in the history
    /// dir whose id is NOT in this list gets deleted.
    #[serde(default)]
    pub keep_tab_ids: Vec<String>,
    /// Tab IDs whose HISTFILE must be PRESERVED even though the
    /// tab itself is no longer in the keep list. Round-120
    /// self-review F1 fix: when `append_history_to_global` rejects
    /// inside `closeTab` (transient ENOSPC, iCloud-synced dir lock,
    /// etc), the merge didn't land. The tab is removed from the
    /// store so the user sees a clean strip, but the HISTFILE must
    /// stay on disk for a future boot to retry — otherwise the
    /// user's commands are silently lost across restarts. The
    /// frontend persists a `failedMergeTabIds` set in localStorage
    /// and passes it here; prune skips any id in either list.
    #[serde(default)]
    pub preserve_tab_ids: Vec<String>,
}

#[derive(Deserialize)]
pub struct SetTabCwdArgs {
    pub cwd: String,
    /// Task 3 (2026-08-09, terminal_read): when present, the validated
    /// cwd is recorded into the TerminalHistoryStore entry for this
    /// tab so the LLM terminal_read tool can show per-tab cwd.
    /// Optional: round-111 review C13 had REMOVED tab_id from this
    /// command because it was then a pure validator with no state —
    /// it returns now with a real consumer.
    #[serde(default)]
    pub tab_id: Option<String>,
    /// 2026-10-04(P2-①):OSC 7 payload 的 host 字段(前端 scanner
    /// 解析带出)。Some 时过 `osc7_host_acceptable` 白名单(空 /
    /// localhost / 本机 hostname),伪造 host 的 cwd 更新直接拒;
    /// None = 旧调用方,不校验(向后兼容)。
    #[serde(default)]
    pub host: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct SetTabCwdResult {
    /// The final cwd to persist in the store. Equals `args.cwd` when
    /// the directory exists, or `$HOME` when it was deleted between
    /// sessions.
    pub cwd: String,
    /// True when we fell back to $HOME (vs. accepting the input cwd).
    /// Frontend uses this to render a one-line notice in the terminal.
    pub fell_back: bool,
    pub original_cwd: String,
}

// review 修复(perf):以下命令原本全是 sync,在主线程跑磁盘 I/O。
// append_history_to_global 在多 tab 合并时对 ~/.zsh_history 做 N 次
// 全量读+hash,1M 行用户卡 1-3s;read/write/copy/delete/prune 同理。
// 全部改 async + spawn_blocking,参照 audit_tauri.rs 的
// audit_list_sessions 模式。Tauri 命令从 sync 改 async 对前端
// invoke 透明(都是 Promise),前端调用点不需要改。

#[tauri::command]
pub async fn read_history(args: HistoryArgs) -> Result<String, String> {
    tokio::task::spawn_blocking(move || read_history_impl(&args.tab_id))
        .await
        .map_err(|e| format!("read_history join error: {e}"))?
}

#[tauri::command]
pub async fn write_history(args: WriteHistoryArgs) -> Result<(), String> {
    tokio::task::spawn_blocking(move || write_history_impl(&args.tab_id, &args.content))
        .await
        .map_err(|e| format!("write_history join error: {e}"))?
}

#[tauri::command]
pub async fn copy_global_to_tab(args: HistoryArgs) -> Result<(), String> {
    tokio::task::spawn_blocking(move || copy_global_to_tab_impl(&args.tab_id))
        .await
        .map_err(|e| format!("copy_global_to_tab join error: {e}"))?
}

#[tauri::command]
pub async fn append_history_to_global(args: HistoryArgs) -> Result<(), String> {
    tokio::task::spawn_blocking(move || append_tab_to_global_impl(&args.tab_id))
        .await
        .map_err(|e| format!("append_history_to_global join error: {e}"))?
}

#[tauri::command]
pub async fn delete_history(args: HistoryArgs) -> Result<(), String> {
    tokio::task::spawn_blocking(move || delete_history_impl(&args.tab_id))
        .await
        .map_err(|e| format!("delete_history join error: {e}"))?
}

/// Boot-time orphan cleanup. Called once from App.tsx's boot IIFE
/// after `terminal.tabs[]` is rehydrated. Deletes every
/// `~/.kaya/history/<id>.history` file whose id is not in
/// `keep_tab_ids`. Round-113 (2026-07-12): catches the case where
/// the user closed a tab (closeTab called append_history_to_global)
/// but the app quit before the inline `delete_history` call finished
/// — leaving an orphan `.history` file behind. Best-effort; missing
/// files are not errors.
/// 将前端传入的 `preserve_tab_ids` 与托管 PTY 存活 `live_pane_ids` 求并集，
/// 防止启动期尚未完成孤儿领养的托管窗格 `.history` 被误删。
pub(crate) fn prune_history_orphans_with_live_panes(
    keep_tab_ids: &[String],
    preserve_tab_ids: &[String],
    live_pane_ids: &[String],
) -> Result<usize, String> {
    let mut preserve = Vec::with_capacity(preserve_tab_ids.len() + live_pane_ids.len());
    preserve.extend_from_slice(preserve_tab_ids);
    preserve.extend_from_slice(live_pane_ids);
    prune_history_orphans_impl_with_preserve(keep_tab_ids, &preserve)
}

#[tauri::command]
pub async fn prune_history_orphans(
    pty_state: tauri::State<'_, crate::pty_tauri::PtyState>,
    args: PruneHistoryOrphansArgs,
) -> Result<usize, String> {
    // Round-120 self-review F1 fix: when closeTab's
    // append_history_to_global rejects (transient ENOSPC,
    // iCloud-synced dir lock, etc), the HISTFILE must NOT be
    // deleted by closeTab's follow-up deleteHistory call AND
    // must NOT be pruned by this boot-time sweep. The JS side
    // persists the failed-merge tab_ids in localStorage and
    // passes them as `preserve_tab_ids`. We union that with
    // `pty_state.hosted_live_pane_ids()` so surviving hosted
    // panes are never pruned before orphan adoption finishes.
    let live_panes = pty_state.hosted_live_pane_ids();
    tokio::task::spawn_blocking(move || {
        prune_history_orphans_with_live_panes(
            &args.keep_tab_ids,
            &args.preserve_tab_ids,
            &live_panes,
        )
    })
    .await
    .map_err(|e| format!("prune_history_orphans join error: {e}"))?
}

/// Validates `args.cwd` against the filesystem and returns either the
/// input path (if it exists and is a directory) or the home directory
/// (fallback). Centralizes the fallback logic so the OSC 7 scanner
/// can call it once per cwd update instead of duplicating the
/// validate-then-fallback dance in TypeScript.
///
/// Round-111 review C11: pre-review code used `validate_dir_inner`
/// which performs a UUID write+delete probe to check writability —
/// 4 syscalls on every `cd` (which fires OSC 7 -> set_tab_cwd on
/// every prompt). The writability field was computed but never read
/// (the branch only checks `exists && is_dir`), so the probe was pure
/// overhead. Replaced with two stat calls (exists + is_dir) using
/// a single `metadata()` follow-up.
///
/// Round-114 security review follow-up #3: clamp the input length
/// before touching the filesystem. A malicious OSC 7 payload (or a
/// compromised frontend) could send a multi-MiB `cwd` string; the
/// `Path::new(&args.cwd).metadata()` syscall is bounded by the kernel
/// path-length limit (`PATH_MAX = 1024` on macOS), but a 1 GiB string
/// still costs O(n) in `Path::new` (which scans for NUL terminator)
/// and copies into the kernel path buffer before the syscall fails.
/// Real OSC 7 paths are < 4 KiB (PATH_MAX + headroom); the cap
/// matches that ceiling so a pathological input bails before any
/// kernel round-trip.
pub const SET_TAB_CWD_MAX_BYTES: usize = 4 * 1024;

/// Task 3 (2026-08-09): best-effort cwd recording. No-op when tab_id
/// is absent (legacy caller) or unknown (tab already closed — do NOT
/// insert: a ghost entry would make the LLM see a dead tab).
pub(crate) fn record_tab_cwd(
    store: &kaya_core::pty::TerminalHistoryStore,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    tab_id: &Option<String>,
    validated_cwd: &str,
) {
    let Some(tab_id) = tab_id.as_deref() else {
        return;
    };
    if !kaya_core::history::io::is_valid_tab_id(tab_id) {
        return;
    }
    // 锁序不变量(2026-10-04,C3):map 锁只取 entry 句柄,set_cwd 在
    // map 锁外的 entry 锁内做;毒化/缺失静默跳过(best-effort)。
    let Some(entry) = kaya_core::pty::get_history_entry(store, tab_id) else {
        return;
    };
    if let Ok(mut guard) = entry.lock() {
        if guard.cwd() != Some(validated_cwd) {
            // 锁序 history entry → registry，与原生采样发布一致。任何实际
            // 变化先撤掉旧执行范围，然后将新值留在本机 history。
            kaya_core::agents::state_registry::invalidate_observed_cwd(registry, tab_id);
            guard.set_cwd(validated_cwd.to_string());
        }
    };
}

/// Filesystem validation for `set_tab_cwd` (split out from the Tauri
/// command in Task 3 so the existing validate/fallback tests can call
/// it directly without constructing a `tauri::State`). 2026-10-04 P2-①
/// 后生产路径只剩 `validate_tab_cwd_with_host`,本函数仅剩测试调用方。
#[cfg(test)]
pub(crate) fn validate_tab_cwd(cwd: &str) -> Result<SetTabCwdResult, String> {
    validate_tab_cwd_with_host(cwd, None)
}

/// 2026-10-04(P2-①):带 OSC 7 host 校验的变体。host 为 Some 且不
/// 可信(非空 / 非 localhost / 非本机 hostname)时直接拒 —— 前台
/// 程序可伪造 `file://fake-host/...` 牵引 cwd 显示与新 pane 继承目录
/// (显示层欺骗;路径存在性校验不变,照常跑)。Err 文案固定不回显
/// host(攻击者控制的字符串不进日志/错误链)。
pub(crate) fn validate_tab_cwd_with_host(
    cwd: &str,
    host: Option<&str>,
) -> Result<SetTabCwdResult, String> {
    if let Some(h) = host {
        // 2026-10-04(独立评审 I4):hostname 随网络/DHCP 漂移,缓存值
        // mismatch 时先重读一次自愈(fresh 命中即放行并更新缓存),
        // 仍不命中才拒 —— 避免换网络后 cwd 跟踪被误拒到重启。
        if !kaya_core::osc7::osc7_host_acceptable(h, kaya_core::osc7::machine_hostname().as_deref())
        {
            let fresh = kaya_core::osc7::refresh_machine_hostname();
            if !kaya_core::osc7::osc7_host_acceptable(h, fresh.as_deref()) {
                return Err("set_tab_cwd: untrusted osc7 host".to_string());
            }
        }
    }
    // Round-114 security review follow-up #3: reject oversize paths
    // BEFORE any filesystem syscall. We compute `is_acceptable_dir`
    // from the (possibly-empty) input regardless — `Path::new` on an
    // empty string is well-defined and falls through to the home
    // fallback — so the only input we actively reject is one that
    // would cost O(n) to copy into a kernel path buffer.
    if cwd.len() > SET_TAB_CWD_MAX_BYTES {
        return Err(format!(
            "set_tab_cwd: cwd {} bytes exceeds SET_TAB_CWD_MAX_BYTES={}",
            cwd.len(),
            SET_TAB_CWD_MAX_BYTES
        ));
    }
    let is_acceptable_dir = std::path::Path::new(cwd)
        .metadata()
        .map(|m| m.is_dir())
        .unwrap_or(false);
    let final_cwd = if is_acceptable_dir {
        cwd.to_string()
    } else {
        // home 单点解析(Windows 移植 Phase 1a);解析不到保持空串
        // (与签名调整前的 unset-HOME 行为一致)。
        core_get_home_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let fell_back = final_cwd != cwd;
    Ok(SetTabCwdResult {
        cwd: final_cwd,
        fell_back,
        original_cwd: cwd.to_string(),
    })
}

#[tauri::command]
pub async fn set_tab_cwd(
    args: SetTabCwdArgs,
    store: tauri::State<'_, kaya_core::pty::TerminalHistoryStore>,
    registry: tauri::State<'_, kaya_core::agents::state_registry::AgentStateRegistry>,
) -> Result<SetTabCwdResult, String> {
    // review 修复(perf):每个 shell prompt(OSC 7)都触发一次本命令,
    // 原来 sync 在主线程做 metadata() stat —— cwd 在网络盘
    // (SMB/NFS/iCloud)上可卡 UI。改 async + spawn_blocking,参照
    // audit_tauri.rs 模式;同步实现保留在 validate_tab_cwd 便于单测。
    let store = store.inner().clone();
    let registry = registry.inner().clone();
    tokio::task::spawn_blocking(move || {
        let result = validate_tab_cwd_with_host(&args.cwd, args.host.as_deref())?;
        // OSC 7 到达 WebView / IPC 时前台进程可能已切换，只更新本机 PTY。
        record_tab_cwd(&store, &registry, &args.tab_id, &result.cwd);
        Ok(result)
    })
    .await
    .map_err(|e| format!("set_tab_cwd join error: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    // Round-119 review: the per-module `HOME_LOCK` constants in
    // `pty_tauri::round_89_tests` and here were independent mutexes —
    // `cargo test --workspace --lib` runs both in parallel, and a
    // test in this module that holds this module's lock could still
    // observe a sibling module's test mutating HOME. The shared
    // `crate::HOME_LOCK` (defined in `src-tauri/src/lib.rs`)
    // serializes ALL HOME mutations across the entire `src-tauri`
    // crate. See `lib.rs::HOME_LOCK` for the full rationale.
    use crate::HOME_LOCK;

    struct HomeGuard {
        previous: Option<String>,
        // Windows 上 get_home_dir 是 USERPROFILE 优先,单钉 HOME 在 Windows
        // runner 是 no-op——双钉(2026-08-25)。
        previous_userprofile: Option<String>,
        _tmp: std::path::PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp =
                std::env::temp_dir().join(format!("kaya-setcwd-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            std::env::set_var("HOME", &tmp);
            let previous_userprofile = std::env::var("USERPROFILE").ok();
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
            let _ = std::fs::remove_dir_all(&self._tmp);
        }
    }

    #[test]
    fn set_tab_cwd_returns_input_when_dir_exists() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let home = std::env::var("HOME").unwrap();
        let sub = format!("{}/myapp", home);
        std::fs::create_dir(&sub).unwrap();
        let result = validate_tab_cwd(&sub).unwrap();
        assert_eq!(result.cwd, sub);
        assert!(!result.fell_back);
    }

    #[test]
    fn set_tab_cwd_falls_back_to_home_when_dir_deleted() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let home = std::env::var("HOME").unwrap();
        let deleted = format!("{}/never-existed", home);
        let result = validate_tab_cwd(&deleted).unwrap();
        assert_eq!(result.cwd, home);
        assert!(result.fell_back);
        assert!(!result.original_cwd.is_empty());
    }

    // Round-114 security review follow-up #3: set_tab_cwd must reject
    // oversize paths BEFORE any filesystem syscall. The IPC surface
    // is publicly callable from any frontend code; a malicious OSC 7
    // payload or compromised page could send a multi-MiB `cwd` string
    // and burn CPU on `Path::new` + kernel path-buffer copy before
    // the syscall fails. The cap (4 KiB) is 4× PATH_MAX so any real
    // OS path passes.
    #[test]
    fn set_tab_cwd_rejects_oversize_path() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let oversize = "/".to_string() + &"a".repeat(SET_TAB_CWD_MAX_BYTES);
        let result = validate_tab_cwd(&oversize);
        match result {
            Err(err) => assert!(
                err.contains("exceeds SET_TAB_CWD_MAX_BYTES"),
                "unexpected error message: {err}"
            ),
            Ok(_) => panic!("expected oversize cwd to be rejected, got Ok"),
        }
    }

    #[test]
    fn set_tab_cwd_accepts_path_at_size_cap() {
        // Boundary case: exactly SET_TAB_CWD_MAX_BYTES bytes is OK.
        // Off-by-one regression guard — pre-fix the check was strict
        // `<` and would have rejected the cap itself.
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let home = std::env::var("HOME").unwrap();
        let at_cap = format!(
            "{}/{}",
            home,
            "a".repeat(SET_TAB_CWD_MAX_BYTES.saturating_sub(home.len() + 1))
        );
        // The constructed path may not exist (it's synthetic) but the
        // size check must fire FIRST — the call should return Ok with
        // a fell_back result, not an error.
        let result = validate_tab_cwd(&at_cap).unwrap();
        assert!(result.fell_back);
    }

    // 2026-10-04(P2-①):OSC 7 host 白名单 —— 伪造 host 的 cwd 更新
    // 直接拒(Err,固定文案不回显 host);空 / localhost / 本机
    // hostname 放行;host 缺省(None)保持旧语义不校验。
    #[test]
    fn set_tab_cwd_rejects_forged_osc7_host() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let home = std::env::var("HOME").unwrap();
        // 伪造 host:路径本身存在($HOME)也必须拒。
        let r = validate_tab_cwd_with_host(&home, Some("evil.example.com"));
        assert_eq!(
            r.unwrap_err(),
            "set_tab_cwd: untrusted osc7 host",
            "forged host must be rejected even with a real path"
        );
        // 可信 host 三形态放行(路径存在 → 原样接受)。
        let machine = kaya_core::osc7::machine_hostname();
        for h in [Some(""), Some("localhost"), machine.as_deref()] {
            let r = validate_tab_cwd_with_host(&home, h)
                .unwrap_or_else(|e| panic!("trusted host {h:?} must pass: {e}"));
            assert_eq!(r.cwd, home);
            assert!(!r.fell_back);
        }
        // host 缺省 = 旧调用方语义,不校验。
        let r = validate_tab_cwd(&home).unwrap();
        assert_eq!(r.cwd, home);
    }

    #[test]
    fn set_tab_cwd_records_cwd_into_history_store_when_tab_id_given() {
        let store = kaya_core::pty::new_terminal_history_store();
        store.lock().unwrap().insert(
            "tab-1".to_string(),
            std::sync::Arc::new(std::sync::Mutex::new(
                kaya_core::pty::TerminalHistoryEntry::new(std::sync::Arc::new(
                    std::sync::atomic::AtomicBool::new(true),
                )),
            )),
        );
        let args = SetTabCwdArgs {
            cwd: "/tmp".to_string(),
            tab_id: Some("tab-1".to_string()),
            host: None,
        };
        // 命令本体拆出的纯函数(见 Step 2)
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        record_tab_cwd(&store, &registry, &args.tab_id, "/tmp");
        let entry = kaya_core::pty::get_history_entry(&store, "tab-1").unwrap();
        let cwd = entry.lock().unwrap().cwd().map(str::to_string);
        assert_eq!(cwd.as_deref(), Some("/tmp"));
    }

    #[tokio::test]
    async fn unconfirmed_tab_cwd_stays_local_before_watcher_exit() {
        use kaya_core::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed, update_observed_cwd,
            AgentRunState,
        };
        use kaya_core::remote::peer_access::{
            save_peer_access, PeerAccessConfig, PeerDevicePolicy, PEER_ACCESS_SCHEMA_VERSION,
        };
        use kaya_core::remote::peer_protocol::{
            PeerAccessMode, PeerAgentEventKind, PeerFrameV2, PeerHelloV2, PEER_PROTOCOL_VERSION,
        };
        use kaya_core::remote::peer_registry::PeerRegistry;
        use kaya_core::remote::peer_sender::{with_agent_event_for_tab, PeerAgentSink, PeerSender};
        use tauri::Manager;

        #[derive(Default)]
        struct RecordingSinkSender(std::sync::Mutex<Vec<(String, PeerFrameV2)>>);
        impl PeerSender for RecordingSinkSender {
            fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
                self.0
                    .lock()
                    .unwrap()
                    .push((target_device_id.to_owned(), frame));
            }
        }

        let store = kaya_core::pty::new_terminal_history_store();
        let registry = new_agent_state_registry();
        let tab_id = "tab-1";
        let entry = std::sync::Arc::new(std::sync::Mutex::new(
            kaya_core::pty::TerminalHistoryEntry::new(std::sync::Arc::new(
                std::sync::atomic::AtomicBool::new(true),
            )),
        ));
        store.lock().unwrap().insert(tab_id.into(), entry.clone());
        seed(
            &registry,
            tab_id,
            "kimi-code",
            AgentRunState::Running,
            String::new(),
            Vec::new(),
            None,
        );
        reconcile_observed_instance(&registry, tab_id, "kimi-code", Some("42:1"));
        assert!(update_observed_cwd(
            &registry,
            tab_id,
            "kimi-code",
            "42:1",
            0,
            Some("/previous")
        ));
        assert_eq!(registry.lock()[tab_id].cwd.as_deref(), Some("/previous"));

        let access_dir = tempfile::tempdir().unwrap();
        let access_cfg = PeerAccessConfig {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: true,
            devices: [(
                "peer-1".into(),
                PeerDevicePolicy {
                    device_name: "peer-1".into(),
                    mode: PeerAccessMode::Observe,
                    agents: vec![],
                },
            )]
            .into(),
        };
        save_peer_access(access_dir.path(), &access_cfg).unwrap();
        let peers = PeerRegistry::new();
        peers.upsert_hello(
            "peer-1",
            &PeerHelloV2 {
                device_name: "peer-1".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            1,
        );
        let sender = std::sync::Arc::new(RecordingSinkSender::default());
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            "self-device".into(),
            registry.clone(),
            access_dir.path().to_path_buf(),
        );

        // 正向基线：set_tab_cwd 前驱动 PeerAgentSink StatusUpdate，必须发出已确认的 `/previous`
        sink.push_tab_status(tab_id);
        let before_frames = std::mem::take(&mut *sender.0.lock().unwrap());
        assert!(
            before_frames.iter().any(|(dev, f)| {
                dev == "peer-1"
                    && matches!(
                        f,
                        PeerFrameV2::AgentEvent(ev)
                            if ev.event_kind == PeerAgentEventKind::StatusUpdate
                                && ev.cwd.as_deref() == Some("/previous")
                    )
            }),
            "set_tab_cwd 前 StatusUpdate 必须向外发送 /previous: {before_frames:?}"
        );

        let app = tauri::test::mock_builder()
            .manage(store)
            .manage(registry.clone())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let private = tempfile::tempdir().unwrap();
        let private_cwd = private.path().to_str().unwrap();
        set_tab_cwd(
            SetTabCwdArgs {
                tab_id: Some(tab_id.into()),
                cwd: private_cwd.to_owned(),
                host: Some("localhost".into()),
            },
            app.state(),
            app.state(),
        )
        .await
        .unwrap();
        assert_eq!(entry.lock().unwrap().cwd(), Some(private_cwd));
        assert!(
            registry.lock()[tab_id].cwd.is_none(),
            "旧目录回执应立即失效"
        );
        let hello = with_agent_event_for_tab(&registry, tab_id, &access_cfg, "peer-1", |frame| {
            frame.cwd.clone()
        });
        assert_eq!(hello, Some(Some(String::new())));

        // 反向断言：set_tab_cwd 后未确认目录期间驱动 PeerAgentSink StatusUpdate，
        // 既不得残留旧 `/previous`，也不得泄漏未确认的 `private_cwd`
        sink.push_tab_status(tab_id);
        let after_frames = std::mem::take(&mut *sender.0.lock().unwrap());
        let status_updates: Vec<_> = after_frames
            .iter()
            .filter_map(|(dev, f)| match f {
                PeerFrameV2::AgentEvent(ev)
                    if dev == "peer-1" && ev.event_kind == PeerAgentEventKind::StatusUpdate =>
                {
                    Some(ev)
                }
                _ => None,
            })
            .collect();
        assert!(
            !status_updates.is_empty(),
            "set_tab_cwd 后仍应发出清除旧 cwd 的 StatusUpdate: {after_frames:?}"
        );
        for ev in status_updates {
            assert_ne!(
                ev.cwd.as_deref(),
                Some("/previous"),
                "StatusUpdate 不得残留陈旧 /previous"
            );
            assert_ne!(
                ev.cwd.as_deref(),
                Some(private_cwd),
                "StatusUpdate 不得泄漏未确认的 private_cwd"
            );
            assert_eq!(ev.cwd.as_deref(), Some(""));
        }
    }

    #[test]
    fn set_tab_cwd_without_tab_id_or_unknown_tab_is_noop() {
        let store = kaya_core::pty::new_terminal_history_store();
        let registry = kaya_core::agents::state_registry::new_agent_state_registry();
        record_tab_cwd(&store, &registry, &None, "/tmp"); // 不 panic
        record_tab_cwd(&store, &registry, &Some("ghost".to_string()), "/tmp"); // 不插入新条目
        assert!(store.lock().unwrap().is_empty());
    }

    // ─── Command wrappers (2026-08-16 coverage) ─────────────────────────────
    //
    // The #[tauri::command] fns are plain async fns — callable directly
    // without a Tauri runtime. HOME is redirected to a tempdir so the
    // kaya_core history impls (which resolve $HOME/.kaya/history per call)
    // stay out of the user's real history.

    #[tokio::test]
    async fn history_command_wrappers_roundtrip() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        // write → read back
        write_history(WriteHistoryArgs {
            tab_id: "tab-w".into(),
            content: "echo hi\n".into(),
        })
        .await
        .expect("write_history must succeed");
        let out = read_history(HistoryArgs {
            tab_id: "tab-w".into(),
        })
        .await
        .expect("read_history must succeed");
        assert!(out.contains("echo hi"), "got: {out}");

        // 重写覆盖
        write_history(WriteHistoryArgs {
            tab_id: "tab-w".into(),
            content: "echo bye\n".into(),
        })
        .await
        .expect("second write must succeed");
        let out2 = read_history(HistoryArgs {
            tab_id: "tab-w".into(),
        })
        .await
        .expect("second read must succeed");
        assert!(out2.contains("echo bye"), "got: {out2}");
        assert!(!out2.contains("echo hi"), "write must replace, got: {out2}");
    }

    #[tokio::test]
    async fn delete_and_append_history_wrappers_run() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();

        // delete on a missing history is not an error
        delete_history(HistoryArgs {
            tab_id: "tab-del".into(),
        })
        .await
        .expect("delete missing must be a no-op");

        write_history(WriteHistoryArgs {
            tab_id: "tab-del".into(),
            content: "ls -la\n".into(),
        })
        .await
        .expect("seed history");
        // append merges tab history into the global ~/.zsh_history; the
        // global file may not exist, but the command must not panic.
        let _ = append_history_to_global(HistoryArgs {
            tab_id: "tab-del".into(),
        })
        .await;
        // copy global → tab must also just run.
        let _ = copy_global_to_tab(HistoryArgs {
            tab_id: "tab-del".into(),
        })
        .await;
        // delete now that it exists
        delete_history(HistoryArgs {
            tab_id: "tab-del".into(),
        })
        .await
        .expect("delete existing must succeed");
    }

    #[tokio::test]
    async fn prune_history_orphans_keeps_and_deletes() {
        use tauri::Manager;
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let home = std::env::var("HOME").unwrap();
        let hist_dir = std::path::Path::new(&home).join(".kaya").join("history");
        std::fs::create_dir_all(&hist_dir).unwrap();
        std::fs::write(hist_dir.join("keep-me.history"), "x\n").unwrap();
        std::fs::write(hist_dir.join("orphan.history"), "y\n").unwrap();
        std::fs::write(hist_dir.join("preserve.history"), "z\n").unwrap();
        std::fs::write(hist_dir.join("hosted-live.history"), "h\n").unwrap();

        // Pure helper preserves hosted live_pane_ids even when omitted from keep/preserve lists.
        let deleted_pure = prune_history_orphans_with_live_panes(
            &["keep-me".into()],
            &["preserve".into()],
            &["hosted-live".into()],
        )
        .expect("pure prune must succeed");
        assert_eq!(deleted_pure, 1, "only orphan should be deleted");
        assert!(hist_dir.join("keep-me.history").exists());
        assert!(hist_dir.join("preserve.history").exists());
        assert!(hist_dir.join("hosted-live.history").exists());
        assert!(!hist_dir.join("orphan.history").exists());

        // Tauri command wrapper runs with managed PtyState and removes non-live orphan.
        std::fs::write(hist_dir.join("orphan2.history"), "y2\n").unwrap();
        let app = tauri::test::mock_app();
        app.manage(crate::pty_tauri::PtyState::default());
        let deleted = prune_history_orphans(
            app.state::<crate::pty_tauri::PtyState>(),
            PruneHistoryOrphansArgs {
                keep_tab_ids: vec!["keep-me".into(), "hosted-live".into()],
                preserve_tab_ids: vec!["preserve".into()],
            },
        )
        .await
        .expect("prune command must succeed");
        assert_eq!(deleted, 1, "only orphan2 should be deleted");
        assert!(!hist_dir.join("orphan2.history").exists());
    }
}
