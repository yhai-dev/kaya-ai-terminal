// kaya 数据根目录权限(~/.kaya 及已知子目录)—— 创建期 0o700 +
// boot 收紧。
//
// 背景(v3.0.7 安全审计 V1):此前全仓库没有任何一处给 ~/.kaya 目录
// 本身设权限 —— `fs::create_dir_all` 跟随 umask(macOS 默认 022)
// 落成 0755,同机其它用户可遍历目录名 / 读未收紧的子文件。文件侧各
// 域早已收敛(audit 之外的 JSONL / 会话存档都是 0o600 原子写 +
// 既有文件 fchmod 收紧,见 history/io.rs round-119、conversation.rs、
// debug/io.rs、pty_tauri.rs::open_scrollback_file),目录侧缺位。
//
// 本模块是目录权限的**统一入口**:
//   - `create_dir_all_0700` —— 各域创建 `~/.kaya` 下的目录时用它
//     (Unix 下 DirBuilder mode 0o700 对新建组件原子生效,无 umask
//     窗口;已存在的组件顺手收紧到 0o700)。
//   - `ensure_secure_root_at` —— boot 时一次性调用:建根 + 已知
//     子目录(0700),并把既有 0755 目录收紧到 0700。文件一律不碰
//     (文件权限由各自域的写路径负责)。
//
// Windows 不动:0o700 / 0o600 语义是 Unix-only(Windows ACL 模型下
// 用户目录本来就只有本人可访问),所有 mode 操作都 `#[cfg(unix)]` 守护。

use std::fs;
use std::path::{Path, PathBuf};

/// kaya 数据根下已知的子目录(boot 收紧清单)。新增持久化域时加入。
pub const KNOWN_SUBDIRS: &[&str] = &[
    "agents",
    "agent-state",
    "agent-config-snapshots",
    "agent-tune",
    "agent-observation",
    "agent-runtimes",
    "audit",
    "channels",
    "codex",
    "codex-runtime",
    "coordination",
    "conversations",
    "debug",
    "docs",
    "gateway",
    "history",
    "logs",
    "memory",
    "remote",
    "terminal",
    "tmp-images",
    "vault-locks",
    "usage",
];

/// `~/.kaya` —— 数据根。home 走单点 `pty::env::get_home_dir`
/// (Windows 移植 Phase 1a:$HOME → %USERPROFILE%)。
///
/// 2026-10-09 review 修复(agent-16 MINOR):HOME 缺失时**不再**
/// fallback 到 `./.kaya` —— 那会在调用方当时的 CWD 下建目录并
/// chmod(CLI 在任意目录启动都会落一个 `.kaya`,且收紧的是无关
/// 目录),返回 None 由 `ensure_secure_root` 跳过。
pub fn kaya_root() -> Option<PathBuf> {
    crate::pty::env::get_home_dir().map(|h| h.join(".kaya"))
}

/// 递归创建目录,Unix 下新建组件一律 0o700(DirBuilder mode 对
/// 全部新建组件原子生效,无 umask 窗口);叶子目录若已存在且权限
/// 过宽(≠0o700)顺手收紧。
///
/// 刻意只收紧叶子、**不向上走祖先链**:调用方传入的路径祖先可能
/// 越过 kaya 数据根(如 tempdir 甚至 `$HOME` 本身),无边界上爬会
/// 误 chmod 用户主目录。既有祖先目录的收紧由 `ensure_secure_root_at`
/// 对根 + 已知子目录显式逐个点名负责。
pub fn create_dir_all_0700(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::fs::PermissionsExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(path)
            .map_err(|e| format!("create_dir_all({}) failed: {e}", path.display()))?;
        let meta =
            fs::metadata(path).map_err(|e| format!("stat({}) failed: {e}", path.display()))?;
        if meta.is_dir() && meta.permissions().mode() & 0o777 != 0o700 {
            let mut perms = meta.permissions();
            perms.set_mode(0o700);
            fs::set_permissions(path, perms)
                .map_err(|e| format!("chmod 0o700({}) failed: {e}", path.display()))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
            .map_err(|e| format!("create_dir_all({}) failed: {e}", path.display()))
    }
}

/// boot 收紧:确保 `~/.kaya` 根与全部已知子目录存在且为 0o700
/// (Unix)。best-effort 聚合错误 —— 单个子目录失败不阻断其余,
/// 错误合并返回由调用方记日志(不阻断 app 启动)。
///
/// 只碰目录,不碰文件:文件权限由各域写路径(append/open 时的
/// fchmod 收紧)负责,boot 全量扫文件成本与收益不匹配。
pub fn ensure_secure_root_at(root: &Path) -> Result<(), String> {
    let mut errors: Vec<String> = Vec::new();
    if let Err(e) = create_dir_all_0700(root) {
        errors.push(e);
    }
    for sub in KNOWN_SUBDIRS {
        let dir = root.join(sub);
        // 只收紧已存在的子目录;不主动预建 —— 空壳目录会误导
        // 「该域已启用」的探测逻辑(如 channels 配置存在性检查)。
        if dir.is_dir() {
            if let Err(e) = create_dir_all_0700(&dir) {
                errors.push(e);
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// 生产入口:对真实 `~/.kaya` 跑 boot 收紧。
///
/// HOME 缺失(HOME / USERPROFILE 均未设,如最小化容器环境)时跳过
/// 收紧返回 Ok —— 「没有可收紧的根」不是错误,与模块 best-effort
/// 风格一致;旧实现的 `./.kaya` fallback 会在 CWD 误建目录(见
/// `kaya_root` 注释)。
pub fn ensure_secure_root() -> Result<(), String> {
    let Some(root) = kaya_root() else {
        return Ok(());
    };
    ensure_secure_root_at(&root)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 新建路径全链路 0o700(根 + 中间组件 + 叶子)。
    #[cfg(unix)]
    #[test]
    fn create_dir_all_0700_creates_chain_with_mode_0700() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let leaf = temp.path().join(".kaya").join("audit").join("s_x");
        create_dir_all_0700(&leaf).unwrap();
        for dir in [
            temp.path().join(".kaya"),
            temp.path().join(".kaya").join("audit"),
            leaf,
        ] {
            let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode,
                0o700,
                "{} must be 0700 (was 0o{mode:o})",
                dir.display()
            );
        }
    }

    /// 既有 0755 目录被收紧到 0o700;目录内文件不受影响。
    #[cfg(unix)]
    #[test]
    fn ensure_secure_root_tightens_existing_0755_dirs_only() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(".kaya");
        let audit = root.join("audit");
        fs::create_dir_all(&audit).unwrap();
        // 模拟旧版本 umask 022 产物:目录 0755、文件 0644。
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&audit, fs::Permissions::from_mode(0o755)).unwrap();
        let file = audit.join("events-2026-01-01.jsonl");
        fs::write(&file, "{}\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();

        ensure_secure_root_at(&root).unwrap();

        let root_mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        let audit_mode = fs::metadata(&audit).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(root_mode, 0o700, "root must be tightened to 0700");
        assert_eq!(audit_mode, 0o700, "known subdir must be tightened to 0700");
        assert_eq!(
            file_mode, 0o644,
            "files are owned by their domain writers — boot sweep must not touch them"
        );
    }

    /// 不存在的已知子目录不被预建(空壳目录会误导「该域已启用」探测)。
    #[cfg(unix)]
    #[test]
    fn ensure_secure_root_does_not_precreate_missing_subdirs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(".kaya");
        ensure_secure_root_at(&root).unwrap();
        assert!(root.is_dir(), "root itself is always created");
        for sub in KNOWN_SUBDIRS {
            assert!(
                !root.join(sub).exists(),
                "missing subdir {sub} must not be pre-created"
            );
        }
    }

    /// `~/.kaya/codex-runtime` 缺失时不预建，已存在且权限过宽(0o755)时
    /// boot 收紧到 0o700 且不修改内部文件权限。
    #[cfg(unix)]
    #[test]
    fn ensure_secure_root_tightens_codex_runtime_without_precreating() {
        use std::os::unix::fs::PermissionsExt;
        assert!(KNOWN_SUBDIRS.contains(&"codex-runtime"));

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(".kaya");
        let codex_runtime = root.join("codex-runtime");

        ensure_secure_root_at(&root).unwrap();
        assert!(
            !codex_runtime.exists(),
            "missing codex-runtime must not be pre-created"
        );

        let domain_dir = codex_runtime.join("domains").join("d1");
        fs::create_dir_all(&domain_dir).unwrap();
        fs::set_permissions(&codex_runtime, fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = domain_dir.join("config.toml");
        fs::write(&cfg, "model = \"x\"\n").unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o644)).unwrap();

        ensure_secure_root_at(&root).unwrap();

        let dir_mode = fs::metadata(&codex_runtime).unwrap().permissions().mode() & 0o777;
        let cfg_mode = fs::metadata(&cfg).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "codex-runtime must be tightened to 0700");
        assert_eq!(
            cfg_mode, 0o644,
            "boot sweep must not alter existing files under codex-runtime"
        );
    }

    /// 2026-10-09 review 修复(agent-16 MINOR):HOME / USERPROFILE 均
    /// 缺失时(CLI 在最小化容器环境的路径)`ensure_secure_root` 跳过
    /// 收紧返回 Ok,**不**在调用方 CWD 下落 `./.kaya`(旧 fallback 会
    /// 在任意启动目录误建目录)。env 变更走 pty::env::ENV_LOCK 与
    /// get_home_dir 既有测试互斥。
    #[test]
    fn ensure_secure_root_skips_when_home_unset() {
        let _guard = crate::pty::env::ENV_LOCK.lock();
        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");
        // SAFETY: env mutation is serialized by ENV_LOCK.
        unsafe {
            std::env::remove_var("HOME");
            std::env::remove_var("USERPROFILE");
        }
        let result = ensure_secure_root();
        // SAFETY: restore before asserting so a failed assert doesn't
        // leak the unset state into other tests sharing this process.
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match prev_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
        assert!(
            result.is_ok(),
            "HOME 缺失应跳过收紧返回 Ok, got: {result:?}"
        );
        assert!(
            !std::path::Path::new("./.kaya").exists(),
            "不得在 CWD 下落 ./.kaya(旧 fallback 行为)"
        );
    }
}
