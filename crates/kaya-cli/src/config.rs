use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

// SSoT:run_shell 上界与 kaya-core 的 `clamp_run_shell_caps` 共用同一组
// 常量 —— CLI 在这里拒绝超限值,桌面端(src-tauri 读 config.toml)用同一
// clamp 压回界内,两侧的 RunShellTool 永远拿到一致的值。
use kaya_core::llm::tools::run_shell::{MAX_OUTPUT_CAP_BYTES, MAX_TIMEOUT_SECS};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config parse error in {path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("config validation error: {0}")]
    Invalid(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_model: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub thinking: Option<bool>,
    #[serde(default)]
    pub scrub_level: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct RunShellConfig {
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub output_cap_bytes: Option<u64>,
    #[serde(default)]
    pub shell: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FileConfig {
    #[serde(default)]
    pub llm: LlmConfig,
    #[serde(default)]
    pub run_shell: RunShellConfig,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub path: PathBuf,
    pub llm: LlmConfig,
    pub run_shell: RunShellConfig,
}

impl Config {
    pub fn load(path: Option<&Path>) -> Result<Self, ConfigError> {
        let resolved = match path {
            Some(p) => p.to_path_buf(),
            None => default_config_path()?,
        };
        let file: FileConfig = if resolved.exists() {
            // review 修复(privacy):config.toml 含明文 llm.api_key ——
            // 旧版本按 umask 写成 0644 的既有文件,加载时顺手修正为
            // 0o600(新写入走 atomic_write,创建即 0o600)。
            tighten_config_permissions(&resolved);
            let text = std::fs::read_to_string(&resolved)?;
            toml::from_str(&text).map_err(|e| ConfigError::Parse {
                path: resolved.clone(),
                message: e.message().to_string(),
            })?
        } else {
            FileConfig::default()
        };
        validate(&file)?;
        let llm = LlmConfig {
            model: Some(
                file.llm
                    .model
                    .clone()
                    // Aligned with the desktop app's v13-migration
                    // default (was `deepseek-chat` until round-9). The
                    // CLI and the Tauri app now agree out of the box,
                    // so a user who switches between them doesn't see
                    // a different model pick up their conversation
                    // history.
                    .unwrap_or_else(|| "deepseek-v4-flash".to_string()),
            ),
            ..file.llm
        };
        Ok(Config {
            path: resolved,
            llm,
            run_shell: file.run_shell,
        })
    }

    pub fn path() -> Result<PathBuf, ConfigError> {
        Ok(default_config_dir()?.join("config.toml"))
    }

    pub fn set(path: &Path, dotted: &str, value: &str) -> Result<(), ConfigError> {
        let mut file: FileConfig = if path.exists() {
            toml::from_str(&std::fs::read_to_string(path)?).map_err(|e| ConfigError::Parse {
                path: path.to_path_buf(),
                message: e.message().to_string(),
            })?
        } else {
            FileConfig::default()
        };
        apply_set(&mut file, dotted, value).map_err(ConfigError::Invalid)?;
        // Validate the post-write state so a typo'd scrub_level /
        // out-of-range timeout is caught at the `config set` site
        // rather than at the next `kaya` launch. (Pre-round-52 the
        // load-time validate() was the only guard; `set` slipped bad
        // values onto disk and the user only found out on next boot.)
        validate(&file)?;
        let serialized = toml::to_string(&file).map_err(|e| ConfigError::Invalid(e.to_string()))?;
        atomic_write(path, &serialized)?;
        Ok(())
    }

    /// Atomically update the `[llm]` section in one read-modify-validate-
    /// write cycle. Fields in `new_llm` that are `None` preserve the
    /// on-disk value (the wizard uses this to make "Enter" mean "skip
    /// this field" instead of "overwrite with the default"). Returns
    /// the effective `LlmConfig` after the merge so callers can show
    /// the user what actually landed.
    ///
    /// Replaces the wizard's prior pattern of six sequential
    /// `Config::set` calls — which both rewrote the file six times and
    /// skipped `validate()` entirely.
    pub fn replace_llm(path: &Path, new_llm: &LlmConfig) -> Result<LlmConfig, ConfigError> {
        let mut file: FileConfig = if path.exists() {
            toml::from_str(&std::fs::read_to_string(path)?).map_err(|e| ConfigError::Parse {
                path: path.to_path_buf(),
                message: e.message().to_string(),
            })?
        } else {
            FileConfig::default()
        };
        merge_llm(&mut file.llm, new_llm);
        validate(&file)?;
        let serialized = toml::to_string(&file).map_err(|e| ConfigError::Invalid(e.to_string()))?;
        atomic_write(path, &serialized)?;
        Ok(file.llm)
    }

    pub fn unset(path: &Path, dotted: &str) -> Result<(), ConfigError> {
        let mut file: FileConfig = if path.exists() {
            toml::from_str(&std::fs::read_to_string(path)?).map_err(|e| ConfigError::Parse {
                path: path.to_path_buf(),
                message: e.message().to_string(),
            })?
        } else {
            return Ok(());
        };
        apply_unset(&mut file, dotted);
        let serialized = toml::to_string(&file).map_err(|e| ConfigError::Invalid(e.to_string()))?;
        atomic_write(path, &serialized)?;
        Ok(())
    }
}

fn validate(file: &FileConfig) -> Result<(), ConfigError> {
    if let Some(k) = &file.llm.api_key {
        if k.is_empty() {
            return Err(ConfigError::Invalid("llm.api_key must not be empty".into()));
        }
    }
    if let Some(level) = &file.llm.scrub_level {
        // Round-5 fix (2026-06-23): align with `ScrubLevel::frontend_name_to_scrub_level`
        // (crates/kaya-core/src/llm/scrub.rs) and the desktop Settings UI which use
        // the names "aggressive" / "balanced" / "strict". The previous
        // `minimal|balanced|strict` set accepted a value the scrubber does NOT
        // recognize (it falls into the `_ => Balanced` arm) AND rejected
        // "aggressive" — the most-secure scrub level — so a TOML config
        // requesting the strictest scrubbing failed validation outright.
        if !matches!(level.as_str(), "aggressive" | "balanced" | "strict") {
            return Err(ConfigError::Invalid(format!(
                "llm.scrub_level must be one of aggressive|balanced|strict (per \
                 ScrubLevel::frontend_name_to_scrub_level), got {:?}",
                level
            )));
        }
    }
    if let Some(t) = file.run_shell.timeout_secs {
        if t == 0 || t > MAX_TIMEOUT_SECS {
            return Err(ConfigError::Invalid(format!(
                "run_shell.timeout_secs must be 1..={MAX_TIMEOUT_SECS}, got {}",
                t
            )));
        }
    }
    if let Some(c) = file.run_shell.output_cap_bytes {
        if c == 0 || c > MAX_OUTPUT_CAP_BYTES {
            return Err(ConfigError::Invalid(format!(
                "run_shell.output_cap_bytes must be 1..={MAX_OUTPUT_CAP_BYTES}, got {}",
                c
            )));
        }
    }
    Ok(())
}

fn apply_set(file: &mut FileConfig, dotted: &str, value: &str) -> Result<(), String> {
    let mut parts = dotted.split('.');
    let head = parts.next().ok_or("empty key")?;
    let tail: Vec<&str> = parts.collect();
    match (head, tail.as_slice()) {
        ("llm", ["api_key"]) => file.llm.api_key = Some(value.into()),
        ("llm", ["model"]) => file.llm.model = Some(value.into()),
        ("llm", ["reasoning_model"]) => file.llm.reasoning_model = Some(value.into()),
        ("llm", ["base_url"]) => file.llm.base_url = Some(value.into()),
        ("llm", ["thinking"]) => {
            file.llm.thinking =
                Some(value.parse().map_err(|_| {
                    format!("llm.thinking must be 'true' or 'false', got {:?}", value)
                })?)
        }
        ("llm", ["scrub_level"]) => file.llm.scrub_level = Some(value.into()),
        ("run_shell", ["cwd"]) => file.run_shell.cwd = Some(value.into()),
        ("run_shell", ["timeout_secs"]) => {
            file.run_shell.timeout_secs = Some(value.parse().map_err(|_| {
                format!(
                    "run_shell.timeout_secs must be a positive integer, got {:?}",
                    value
                )
            })?)
        }
        ("run_shell", ["output_cap_bytes"]) => {
            file.run_shell.output_cap_bytes = Some(value.parse().map_err(|_| {
                format!(
                    "run_shell.output_cap_bytes must be a positive integer, got {:?}",
                    value
                )
            })?)
        }
        ("run_shell", ["shell"]) => file.run_shell.shell = Some(value.into()),
        _ => return Err(format!("unknown key {:?}", dotted)),
    }
    Ok(())
}

fn apply_unset(file: &mut FileConfig, dotted: &str) {
    match dotted {
        "llm.api_key" => file.llm.api_key = None,
        "llm.model" => file.llm.model = None,
        "llm.reasoning_model" => file.llm.reasoning_model = None,
        "llm.base_url" => file.llm.base_url = None,
        "llm.thinking" => file.llm.thinking = None,
        "llm.scrub_level" => file.llm.scrub_level = None,
        "run_shell.cwd" => file.run_shell.cwd = None,
        "run_shell.timeout_secs" => file.run_shell.timeout_secs = None,
        "run_shell.output_cap_bytes" => file.run_shell.output_cap_bytes = None,
        "run_shell.shell" => file.run_shell.shell = None,
        _ => {} // unknown key — no-op, matches `config unset` semantics
    }
}

/// Resolve the default config dir without touching the filesystem.
/// Used by `Config::path()` (the `kaya where` CLI subcommand prints
/// this without creating anything on disk).
fn default_config_dir() -> Result<PathBuf, ConfigError> {
    // home 走单点 `kaya_core::pty::env::get_home_dir`(Windows 移植
    // Phase 1a:$HOME → %USERPROFILE%);两者都未设才报错。
    let home = kaya_core::pty::env::get_home_dir()
        .ok_or_else(|| ConfigError::Invalid("HOME is not set; cannot resolve ~/.kaya/".into()))?;
    Ok(home.join(".kaya"))
}

/// Resolve the default config file location AND ensure the parent dir
/// exists on disk.
///
/// Unified across platforms to `$HOME/.kaya/config.toml` (the
/// same directory that already hosts `audit/` / `conversations/` /
/// `debug/`). Previously the CLI followed XDG / macOS conventions
/// (`~/.config/kaya/config.toml` / `~/Library/Application
/// Support/kaya/config.toml`), which split the user's config across
/// two paths on every machine — the data was always in
/// `~/.kaya/`, the config was elsewhere. The 2026-06-22
/// unification puts everything under one tree, matching the desktop
/// app's `~/.kaya/` trust root and keeping the dev loop
/// ("one place to look") intact.
///
/// Trade-off: this is no longer XDG-compliant on Linux or
/// macOS-conventional on macOS. Acceptable for a dev tool — see
/// `~/.cargo/` / `~/.rustup/` / `~/.docker/` for similar patterns.
/// The test `default_load_resolves_to_home_kaya_config`
/// in `tests/config.rs` locks the path so a future "let's go back to
/// XDG" PR fails loudly.
fn default_config_path() -> Result<PathBuf, ConfigError> {
    let dir = default_config_dir()?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join("config.toml"))
}

fn atomic_write(path: &Path, contents: &str) -> Result<(), ConfigError> {
    use std::io::Write;
    let tmp = path.with_extension("toml.tmp");
    // Write the temp file, fsync it, then rename. The fsync closes
    // the durability window between `rename` and the OS flushing the
    // new inode — without it, a power loss right after the rename
    // can lose the new config (the rename already atomically swapped
    // the directory entry). The desktop app's audit JSONL writer
    // uses the same pattern in `crates/kaya-core/src/audit/io.rs`.
    {
        // review 修复(privacy):config.toml 含明文 llm.api_key,tmp 文件
        // 创建时必须 0o600 —— File::create 跟随 umask(macOS 默认 0644)。
        // rename 保留 inode,tmp 的 mode 即最终 config.toml 的 mode。
        // 参照 kaya-core history/io.rs round-119 的 OpenOptionsExt::mode 模式。
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(contents.as_bytes())?;
            f.sync_all()?;
        }
        #[cfg(not(unix))]
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(contents.as_bytes())?;
            f.sync_all()?;
        }
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// unix:既有 config.toml 权限位带 group/other 就 chmod 0o600。
/// best-effort —— chmod 失败(只读挂载等)只警告,不让配置文件
/// 变成"读都读不了"(加载主流程仍有自己的权限错误路径)。
#[cfg(unix)]
fn tighten_config_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return,
    };
    if meta.permissions().mode() & 0o077 != 0 {
        let mut perms = meta.permissions();
        perms.set_mode(0o600);
        if let Err(e) = std::fs::set_permissions(path, perms) {
            eprintln!("[config] chmod 0o600({}) failed: {e}", path.display());
        }
    }
}

#[cfg(not(unix))]
fn tighten_config_permissions(_path: &Path) {}

/// Copy `Some(_)` fields from `new` into `existing`. `None` fields in
/// `new` keep whatever is already in `existing` — this is the contract
/// that lets the wizard's "Enter to skip" semantics preserve a user's
/// previously-tuned config.
fn merge_llm(existing: &mut LlmConfig, new: &LlmConfig) {
    if new.api_key.is_some() {
        existing.api_key = new.api_key.clone();
    }
    if new.model.is_some() {
        existing.model = new.model.clone();
    }
    if new.reasoning_model.is_some() {
        existing.reasoning_model = new.reasoning_model.clone();
    }
    if new.base_url.is_some() {
        existing.base_url = new.base_url.clone();
    }
    if new.thinking.is_some() {
        existing.thinking = new.thinking;
    }
    if new.scrub_level.is_some() {
        existing.scrub_level = new.scrub_level.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    // ─── validate() ────────────────────────────────────────────

    fn empty_file() -> FileConfig {
        FileConfig::default()
    }

    #[test]
    fn validate_accepts_empty_defaults() {
        let f = empty_file();
        assert!(validate(&f).is_ok());
    }

    #[test]
    fn validate_accepts_non_empty_api_key() {
        let mut f = empty_file();
        f.llm.api_key = Some("sk-abc".into());
        assert!(validate(&f).is_ok());
    }

    #[test]
    fn validate_rejects_empty_api_key() {
        let mut f = empty_file();
        f.llm.api_key = Some("".into());
        let r = validate(&f);
        assert!(matches!(r, Err(ConfigError::Invalid(m)) if m.contains("must not be empty")));
    }

    #[test]
    fn validate_accepts_known_scrub_level() {
        for lvl in ["aggressive", "balanced", "strict"] {
            let mut f = empty_file();
            f.llm.scrub_level = Some(lvl.into());
            assert!(validate(&f).is_ok(), "level {lvl} should pass");
        }
    }

    #[test]
    fn validate_rejects_unknown_scrub_level() {
        let mut f = empty_file();
        f.llm.scrub_level = Some("minimal".into()); // legacy name 不接受
        let r = validate(&f);
        assert!(matches!(r, Err(ConfigError::Invalid(m)) if m.contains("scrub_level")));
    }

    #[test]
    fn validate_timeout_secs_zero_is_rejected() {
        let mut f = empty_file();
        f.run_shell.timeout_secs = Some(0);
        assert!(matches!(validate(&f), Err(ConfigError::Invalid(_))));
    }

    #[test]
    fn validate_timeout_secs_above_60_is_rejected() {
        let mut f = empty_file();
        f.run_shell.timeout_secs = Some(61);
        assert!(matches!(validate(&f), Err(ConfigError::Invalid(_))));
    }

    #[test]
    fn validate_timeout_secs_boundary_values() {
        let mut f = empty_file();
        f.run_shell.timeout_secs = Some(1);
        assert!(validate(&f).is_ok(), "1 is the lower bound");
        f.run_shell.timeout_secs = Some(60);
        assert!(validate(&f).is_ok(), "60 is the upper bound");
    }

    #[test]
    fn validate_output_cap_zero_is_rejected() {
        let mut f = empty_file();
        f.run_shell.output_cap_bytes = Some(0);
        assert!(matches!(validate(&f), Err(ConfigError::Invalid(_))));
    }

    #[test]
    fn validate_output_cap_above_1mb_is_rejected() {
        let mut f = empty_file();
        f.run_shell.output_cap_bytes = Some(1_048_577);
        assert!(matches!(validate(&f), Err(ConfigError::Invalid(_))));
    }

    #[test]
    fn validate_output_cap_boundary_values() {
        let mut f = empty_file();
        f.run_shell.output_cap_bytes = Some(1);
        assert!(validate(&f).is_ok(), "1 is the lower bound");
        f.run_shell.output_cap_bytes = Some(1_048_576);
        assert!(validate(&f).is_ok(), "1MB is the upper bound");
    }

    // ─── apply_set() ───────────────────────────────────────────

    #[test]
    fn apply_set_llm_api_key() {
        let mut f = empty_file();
        apply_set(&mut f, "llm.api_key", "sk-test").unwrap();
        assert_eq!(f.llm.api_key.as_deref(), Some("sk-test"));
    }

    #[test]
    fn apply_set_thinking_parses_bool() {
        let mut f = empty_file();
        apply_set(&mut f, "llm.thinking", "true").unwrap();
        assert_eq!(f.llm.thinking, Some(true));

        apply_set(&mut f, "llm.thinking", "false").unwrap();
        assert_eq!(f.llm.thinking, Some(false));
    }

    #[test]
    fn apply_set_thinking_invalid_value_rejected() {
        let mut f = empty_file();
        let r = apply_set(&mut f, "llm.thinking", "yes");
        assert!(r.is_err());
    }

    #[test]
    fn apply_set_timeout_secs_parses_int() {
        let mut f = empty_file();
        apply_set(&mut f, "run_shell.timeout_secs", "12").unwrap();
        assert_eq!(f.run_shell.timeout_secs, Some(12));
    }

    #[test]
    fn apply_set_timeout_secs_non_int_rejected() {
        let mut f = empty_file();
        let r = apply_set(&mut f, "run_shell.timeout_secs", "abc");
        assert!(r.is_err());
    }

    #[test]
    fn apply_set_unknown_key_rejected() {
        let mut f = empty_file();
        let r = apply_set(&mut f, "wat", "value");
        assert!(r.is_err());
    }

    #[test]
    fn apply_set_empty_key_rejected() {
        let mut f = empty_file();
        let r = apply_set(&mut f, "", "value");
        assert!(r.is_err());
    }

    #[test]
    fn apply_set_all_known_keys_round_trip() {
        let mut f = empty_file();
        type IsSetCheck = fn(&FileConfig) -> bool;
        let pairs: &[(&str, &str, IsSetCheck)] = &[
            ("llm.api_key", "k", |f| f.llm.api_key.is_some()),
            ("llm.model", "m", |f| f.llm.model.is_some()),
            ("llm.reasoning_model", "rm", |f| {
                f.llm.reasoning_model.is_some()
            }),
            ("llm.base_url", "bu", |f| f.llm.base_url.is_some()),
            ("llm.scrub_level", "aggressive", |f| {
                f.llm.scrub_level.is_some()
            }),
            ("run_shell.cwd", "/tmp", |f| f.run_shell.cwd.is_some()),
            ("run_shell.output_cap_bytes", "1024", |f| {
                f.run_shell.output_cap_bytes.is_some()
            }),
            ("run_shell.shell", "/bin/zsh", |f| {
                f.run_shell.shell.is_some()
            }),
        ];
        for (k, v, check) in pairs {
            apply_set(&mut f, k, v).unwrap();
            assert!(check(&f), "after setting {k} the field should be set");
        }
    }

    // ─── apply_unset() ─────────────────────────────────────────

    #[test]
    fn apply_unset_clears_llm_api_key() {
        let mut f = empty_file();
        f.llm.api_key = Some("sk-test".into());
        apply_unset(&mut f, "llm.api_key");
        assert!(f.llm.api_key.is_none());
    }

    #[test]
    fn apply_unset_clears_run_shell_cwd() {
        let mut f = empty_file();
        f.run_shell.cwd = Some("/tmp".into());
        apply_unset(&mut f, "run_shell.cwd");
        assert!(f.run_shell.cwd.is_none());
    }

    #[test]
    fn apply_unset_unknown_key_is_noop() {
        let mut f = empty_file();
        apply_unset(&mut f, "wat.no.such.key"); // 不存在
        assert!(f.llm.api_key.is_none());
    }

    #[test]
    fn apply_unset_all_keys() {
        let mut f = FileConfig {
            llm: LlmConfig {
                api_key: Some("k".into()),
                model: Some("m".into()),
                reasoning_model: Some("rm".into()),
                base_url: Some("bu".into()),
                thinking: Some(true),
                scrub_level: Some("aggressive".into()),
            },
            run_shell: RunShellConfig {
                cwd: Some("/tmp".into()),
                timeout_secs: Some(8),
                output_cap_bytes: Some(1024),
                shell: Some("/bin/zsh".into()),
            },
        };
        for k in [
            "llm.api_key",
            "llm.model",
            "llm.reasoning_model",
            "llm.base_url",
            "llm.thinking",
            "llm.scrub_level",
            "run_shell.cwd",
            "run_shell.timeout_secs",
            "run_shell.output_cap_bytes",
            "run_shell.shell",
        ] {
            apply_unset(&mut f, k);
        }
        assert!(f.llm.api_key.is_none());
        assert!(f.llm.model.is_none());
        assert!(f.run_shell.cwd.is_none());
    }

    // ─── Config::set / Config::unset 公共 API ──────────────────

    #[test]
    fn config_set_writes_valid_toml() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("c.toml");
        Config::set(&p, "llm.api_key", "sk-abc").unwrap();
        Config::set(&p, "llm.scrub_level", "aggressive").unwrap();
        // 重新 load 验两边都持久化了
        let loaded = Config::load(Some(&p)).unwrap();
        assert_eq!(loaded.llm.api_key.as_deref(), Some("sk-abc"));
        assert_eq!(loaded.llm.scrub_level.as_deref(), Some("aggressive"));
    }

    #[test]
    fn config_set_validates_before_writing() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("c.toml");
        // timeout_secs=0 → validate 拒绝 → 不应写盘
        let r = Config::set(&p, "run_shell.timeout_secs", "0");
        assert!(r.is_err());
        assert!(!p.exists(), "invalid value should not touch the filesystem");
    }

    #[test]
    fn config_unset_clears_field() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("c.toml");
        Config::set(&p, "llm.api_key", "sk-abc").unwrap();
        Config::unset(&p, "llm.api_key").unwrap();
        let loaded = Config::load(Some(&p)).unwrap();
        assert!(loaded.llm.api_key.is_none());
    }

    #[test]
    fn config_unset_unknown_key_is_ok() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("c.toml");
        // 不存在的 key 也应 no-op(不报错)—— 让 round-9 的 bash 脚本兜底。
        Config::unset(&p, "wat.disposable.key").unwrap();
    }

    // ─── Config::load ──────────────────────────────────────────

    #[test]
    fn config_load_from_missing_file_uses_defaults() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("never-existed.toml");
        let c = Config::load(Some(&p)).unwrap();
        assert!(c.llm.api_key.is_none());
        // `model` 在 load 时被填 default (deepseek-v4-flash)
        assert_eq!(c.llm.model.as_deref(), Some("deepseek-v4-flash"));
    }

    #[test]
    fn config_load_from_existing_file_overrides_model_default() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("c.toml");
        std::fs::write(&p, "[llm]\nmodel = \"gpt-4\"\napi_key = \"sk-x\"\n").unwrap();
        let c = Config::load(Some(&p)).unwrap();
        assert_eq!(c.llm.model.as_deref(), Some("gpt-4"));
        assert_eq!(c.llm.api_key.as_deref(), Some("sk-x"));
    }

    #[test]
    fn config_load_rejects_invalid_scrub_level() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("c.toml");
        std::fs::write(&p, "[llm]\nscrub_level = \"minimal\"\n").unwrap();
        // minimal 不在 {aggressive, balanced, strict} → Invalid
        let r = Config::load(Some(&p));
        assert!(matches!(r, Err(ConfigError::Invalid(_))));
    }

    #[test]
    fn config_load_rejects_invalid_timeout() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("c.toml");
        std::fs::write(&p, "[run_shell]\ntimeout_secs = 999\n").unwrap();
        let r = Config::load(Some(&p));
        assert!(matches!(r, Err(ConfigError::Invalid(_))));
    }

    // ─── review 修复(privacy):config.toml 0o600 ─────────────────

    /// atomic_write 落盘的 config.toml 必须 0o600 —— 文件含明文
    /// llm.api_key,umask 默认 0644 会让同机其它用户可读。
    #[cfg(unix)]
    #[test]
    fn atomic_write_creates_config_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("c.toml");
        Config::set(&p, "llm.api_key", "sk-secret").unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "config.toml must be 0o600 (was 0o{mode:o}) — it holds a plaintext api_key"
        );
    }

    /// 旧版本按 umask 写成 0644 的既有 config.toml,加载时必须被
    /// 顺手修正为 0o600(加载本身不因此报错)。
    #[cfg(unix)]
    #[test]
    fn config_load_tightens_wide_permissions_to_0600() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("c.toml");
        std::fs::write(&p, "[llm]\napi_key = \"sk-x\"\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let c = Config::load(Some(&p)).unwrap();
        assert_eq!(c.llm.api_key.as_deref(), Some("sk-x"));
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "pre-existing 0644 config.toml must be tightened to 0o600 on load (was 0o{mode:o})"
        );
    }

    // ─── merge_llm ─────────────────────────────────────────────

    #[test]
    fn merge_llm_only_overrides_some() {
        let mut existing = LlmConfig {
            api_key: Some("old-key".into()),
            model: Some("old-model".into()),
            reasoning_model: Some("old-r".into()),
            base_url: Some("https://old.example".into()),
            thinking: Some(false),
            scrub_level: Some("aggressive".into()),
        };
        let new = LlmConfig {
            api_key: Some("new-key".into()),
            model: None,           // 不覆盖
            reasoning_model: None, // 不覆盖
            base_url: None,
            thinking: Some(true), // 覆盖
            scrub_level: None,
        };
        merge_llm(&mut existing, &new);
        assert_eq!(existing.api_key.as_deref(), Some("new-key"));
        assert_eq!(existing.model.as_deref(), Some("old-model"));
        assert_eq!(existing.reasoning_model.as_deref(), Some("old-r"));
        assert_eq!(existing.base_url.as_deref(), Some("https://old.example"));
        assert_eq!(existing.thinking, Some(true));
        assert_eq!(existing.scrub_level.as_deref(), Some("aggressive"));
    }

    // ─── round-trip via toml ───────────────────────────────────

    #[test]
    fn fileconfig_round_trips_via_toml() {
        let orig = FileConfig {
            llm: LlmConfig {
                api_key: Some("k".into()),
                model: Some("m".into()),
                reasoning_model: Some("rm".into()),
                base_url: Some("bu".into()),
                thinking: Some(true),
                scrub_level: Some("aggressive".into()),
            },
            run_shell: RunShellConfig {
                cwd: Some("/tmp".into()),
                timeout_secs: Some(8),
                output_cap_bytes: Some(102400),
                shell: Some("/bin/zsh".into()),
            },
        };
        let s = toml::to_string(&orig).expect("serialize");
        let parsed: FileConfig = toml::from_str(&s).expect("parse");
        assert_eq!(parsed.llm.api_key, orig.llm.api_key);
        assert_eq!(parsed.run_shell.timeout_secs, orig.run_shell.timeout_secs);
        assert_eq!(parsed.run_shell.shell, orig.run_shell.shell);
    }

    // ─── helpers 仅用于 audit-readability,确认某些 import 不被无意移除 ──

    #[test]
    fn _hashmap_for_future_use_compiles() {
        // 没意义的占位 test,但强引用 std::collections::HashMap,确认
        // future reader 删除 import 时会编译失败。
        let _m: HashMap<String, String> = HashMap::new();
    }
}
