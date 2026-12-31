//! isolated-test 验收的进程内存 secret 后端、完整身份闸与 boot fail-closed 校验。
//! 语义(设计 §8.2 修订):
//! - KAYA_VERIFY_MANIFEST env 不存在(普通 dev / 单测)→ OS keyring 后端,行为与今天一致;
//! - env 存在且六条件全过 → 进程内存后端;
//! - env 存在但任一条件不符 → boot 校验 Err,setup 拒绝启动,零 secret I/O,
//!   **绝不回退 Keyring**(回退会把 synthetic 凭据写进用户钥匙串);
//! - 防御纵深:即便绕过 boot 校验,active_secrets_backend 在「env 存在但身份
//!   非法」时也只能选 FailClosed(全操作 Err),不能选 Keyring。
use std::collections::HashMap;
use std::sync::Mutex;

use crate::secret_tauri::SecretsBackend;

#[derive(Default)]
pub(crate) struct InMemorySecretsBackend {
    store: Mutex<HashMap<(String, String), String>>,
}

impl SecretsBackend for InMemorySecretsBackend {
    fn vault_lock_root(&self) -> Result<Option<std::path::PathBuf>, String> {
        Ok(None) // 单进程内存态,无需跨进程锁
    }
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        Ok(self
            .store
            .lock()
            .unwrap()
            .get(&(service.into(), account.into()))
            .cloned())
    }
    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
        self.store
            .lock()
            .unwrap()
            .insert((service.into(), account.into()), value.into());
        Ok(())
    }
    fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        self.store
            .lock()
            .unwrap()
            .remove(&(service.into(), account.into()));
        Ok(())
    }
}

/// 防御纵深后端:任何操作都返回 Err,绝不落盘、绝不进 Keychain。
pub(crate) struct FailClosedSecretsBackend;

impl SecretsBackend for FailClosedSecretsBackend {
    fn vault_lock_root(&self) -> Result<Option<std::path::PathBuf>, String> {
        Err("isolation_invalid: fail-closed secrets backend".into())
    }
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Err("isolation_invalid: fail-closed secrets backend".into())
    }
    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Err("isolation_invalid: fail-closed secrets backend".into())
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Err("isolation_invalid: fail-closed secrets backend".into())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ManifestSecretsBackend {
    #[default]
    InMemory,
    /// 显式持久化隔离验证模式：仅在完整 macOS debug isolated-test 身份闸 + staging 12 位
    /// dev profile namespace 成立时启用，仅访问 `com.kaya.byok.dev.<profile>` / `vault`，
    /// 绝不触碰正式版 `com.kaya.byok`。
    ProfileKeyring,
}

#[derive(Clone, Debug)]
pub(crate) struct ManifestSummary {
    pub run_id: String,
    pub home: std::path::PathBuf,
    pub secrets_backend: ManifestSecretsBackend,
}

#[derive(Clone, Debug)]
pub(crate) struct BackendIdentityGate {
    pub debug_build: bool,
    pub feature_enabled: bool,
    /// KAYA_VERIFY_MANIFEST env 是否 present(区分「普通 dev」与「验收 run」)
    pub manifest_env_present: bool,
    /// 隔离验收只支持 macOS 真机(Windows Legacy 分支绕过 SecretsBackend,
    /// 会触碰真实 OS 凭据存储;非 macOS 必须在该 I/O 之前拒绝)。
    pub platform_supported: bool,
    pub staging: bool,
    pub profile: Option<String>,
    pub env_profile: Option<String>,
    pub manifest: Option<ManifestSummary>,
    pub home: Option<std::path::PathBuf>,
}

fn is_valid_dev_profile_id(profile: &str) -> bool {
    profile.len() == 12
        && profile
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

pub(crate) fn in_memory_backend_allowed(g: &BackendIdentityGate) -> bool {
    if !(g.debug_build && g.feature_enabled && g.manifest_env_present && g.platform_supported) {
        return false;
    }
    let (Some(profile), Some(env_profile), Some(manifest), Some(home)) =
        (&g.profile, &g.env_profile, &g.manifest, &g.home)
    else {
        return false;
    };
    if !(profile == env_profile && manifest.run_id == *profile && manifest.home == *home) {
        return false;
    }
    if manifest.secrets_backend == ManifestSecretsBackend::ProfileKeyring
        && !(g.staging && is_valid_dev_profile_id(profile))
    {
        return false;
    }
    true
}

#[cfg_attr(not(feature = "isolated-test"), allow(dead_code))]
pub(crate) fn validate_isolated_test_runtime_for(g: &BackendIdentityGate) -> Result<(), String> {
    if !g.manifest_env_present {
        return Ok(()); // 普通 dev / 单测:不启用内存后端,也不拦启动
    }
    if !g.platform_supported {
        return Err("isolation_invalid: unsupported_platform".into());
    }
    if !g.debug_build {
        return Err("isolation_invalid: release build cannot run isolated-test".into());
    }
    if !g.feature_enabled {
        return Err("isolation_invalid: feature isolated-test not enabled".into());
    }
    let (Some(profile), Some(env_profile), Some(manifest), Some(home)) =
        (&g.profile, &g.env_profile, &g.manifest, &g.home)
    else {
        return Err("isolation_invalid: incomplete run identity".into());
    };
    if profile != env_profile {
        return Err("isolation_invalid: KAYA_DEV_PROFILE_ID mismatch".into());
    }
    if manifest.run_id != *profile {
        return Err("isolation_invalid: manifest run_id mismatch".into());
    }
    if manifest.home != *home {
        return Err("isolation_invalid: manifest home mismatch".into());
    }
    if manifest.secrets_backend == ManifestSecretsBackend::ProfileKeyring {
        if !g.staging {
            return Err("isolation_invalid: profile_keyring requires staging dev profile".into());
        }
        if !is_valid_dev_profile_id(profile) {
            return Err(
                "isolation_invalid: profile_keyring requires 12-char dev profile id".into(),
            );
        }
    }
    Ok(())
}

#[cfg_attr(not(feature = "isolated-test"), allow(dead_code))]
pub(crate) fn validate_isolated_test_runtime_at_boot() -> Result<(), String> {
    validate_isolated_test_runtime_for(&current_gate())
}

fn parse_manifest_summary(path: &std::path::Path) -> Option<ManifestSummary> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if value.get("format_version")?.as_u64()? != 1 {
        return None;
    }
    if value.get("mode")?.as_str()? != "run" {
        return None;
    }
    let secrets_backend = match value.get("secrets_backend") {
        None => ManifestSecretsBackend::InMemory,
        Some(v) => match v.as_str()? {
            "in_memory" => ManifestSecretsBackend::InMemory,
            "profile_keyring" => ManifestSecretsBackend::ProfileKeyring,
            _ => return None,
        },
    };
    let run_id = value.get("run_id")?.as_str()?.to_string();
    let home = std::path::PathBuf::from(value.get("dirs")?.get("home")?.as_str()?);
    Some(ManifestSummary {
        run_id,
        home,
        secrets_backend,
    })
}

#[allow(dead_code)] // Task 3 消费;当前仅 manifest_install_roots 使用
fn parse_manifest_value(path: &std::path::Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if value.get("format_version")?.as_u64()? != 1 {
        return None;
    }
    if value.get("mode")?.as_str()? != "run" {
        return None;
    }
    Some(value)
}

/// Task 3 沙箱闸消费的清单读取;解析失败一律 None。
#[allow(dead_code)]
pub(crate) fn current_manifest_dir() -> Option<std::path::PathBuf> {
    std::env::var("KAYA_VERIFY_MANIFEST")
        .ok()
        .map(std::path::PathBuf::from)
        .and_then(|p| p.parent().map(|parent| parent.to_path_buf()))
}

/// verify_trace(Task 2)消费:scope run_id 必须与 manifest run id 逐字相等。
pub(crate) fn manifest_run_id() -> Option<String> {
    std::env::var("KAYA_VERIFY_MANIFEST")
        .ok()
        .map(std::path::PathBuf::from)
        .and_then(|p| parse_manifest_summary(&p))
        .map(|m| m.run_id)
}

/// 严格解析 `sandbox.install_roots`:必须是数组,每项都是非空绝对路径字符串;
/// 空数组合法(Task 4 稍后由 supervisor 填充)。任一不满足 → None。
fn install_roots_from_manifest(value: &serde_json::Value) -> Option<Vec<std::path::PathBuf>> {
    let entries = value.get("sandbox")?.get("install_roots")?.as_array()?;
    let mut roots = Vec::with_capacity(entries.len());
    for entry in entries {
        let raw = entry.as_str()?;
        if raw.is_empty() {
            return None;
        }
        let path = std::path::PathBuf::from(raw);
        if !path.is_absolute() {
            return None;
        }
        roots.push(path);
    }
    Some(roots)
}

#[allow(dead_code)] // Task 3 消费
pub(crate) fn manifest_install_roots() -> Option<Vec<std::path::PathBuf>> {
    std::env::var("KAYA_VERIFY_MANIFEST")
        .ok()
        .map(std::path::PathBuf::from)
        .and_then(|p| parse_manifest_value(&p))
        .and_then(|value| install_roots_from_manifest(&value))
}

pub(crate) fn current_gate() -> BackendIdentityGate {
    let (profile, staging) = crate::secret_tauri::dev_profile_snapshot();
    let manifest_env = std::env::var("KAYA_VERIFY_MANIFEST").ok();
    BackendIdentityGate {
        debug_build: cfg!(debug_assertions),
        feature_enabled: cfg!(feature = "isolated-test"),
        manifest_env_present: manifest_env.is_some(),
        platform_supported: cfg!(target_os = "macos"),
        staging,
        profile,
        env_profile: std::env::var("KAYA_DEV_PROFILE_ID").ok(),
        manifest: manifest_env
            .map(std::path::PathBuf::from)
            .and_then(|p| parse_manifest_summary(&p)),
        home: std::env::var("HOME").ok().map(std::path::PathBuf::from),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BackendChoice {
    Keyring,
    InMemory,
    FailClosed,
}

/// 纯选择逻辑(供 active_secrets_backend 与测试共用)。feature 关闭时恒
/// Keyring(即使误设 manifest env;boot 校验在无 feature 构建中编译缺席,
/// 不能靠 FailClosed 改变默认行为);feature 开启后 manifest env 存在时
/// Keyring 回退路径不可达 —— 只有在全门禁通过且显式选择 `ProfileKeyring` 时
/// 才启用隔离 dev Keychain namespace,其余非法身份一律落 FailClosed。
fn choice_for(g: &BackendIdentityGate) -> BackendChoice {
    if !g.feature_enabled {
        return BackendChoice::Keyring;
    }
    if !g.manifest_env_present {
        return BackendChoice::Keyring;
    }
    if !in_memory_backend_allowed(g) {
        return BackendChoice::FailClosed;
    }
    match g.manifest.as_ref().map(|m| m.secrets_backend) {
        Some(ManifestSecretsBackend::InMemory) => BackendChoice::InMemory,
        Some(ManifestSecretsBackend::ProfileKeyring) => BackendChoice::Keyring,
        None => BackendChoice::FailClosed,
    }
}

pub(crate) fn is_profile_keyring_gate(g: &BackendIdentityGate) -> bool {
    choice_for(g) == BackendChoice::Keyring
        && g.manifest_env_present
        && g.manifest.as_ref().map(|m| m.secrets_backend)
            == Some(ManifestSecretsBackend::ProfileKeyring)
}

#[cfg_attr(not(feature = "isolated-test"), allow(dead_code))]
pub(crate) fn is_profile_keyring_mode() -> bool {
    is_profile_keyring_gate(&current_gate())
}

static ACTIVE_BACKEND: std::sync::OnceLock<std::sync::Arc<dyn SecretsBackend + Send + Sync>> =
    std::sync::OnceLock::new();

fn select_active_backend() -> std::sync::Arc<dyn SecretsBackend + Send + Sync> {
    let gate = current_gate();
    match choice_for(&gate) {
        BackendChoice::Keyring => {
            if gate.manifest_env_present {
                eprintln!(
                    "[isolated-test] 持久化隔离 dev Keychain 后端启用(独立命名空间 com.kaya.byok.dev.<profile>)"
                );
            }
            std::sync::Arc::new(crate::secret_tauri::KeyringSecretsBackend)
        }
        BackendChoice::InMemory => {
            eprintln!("[isolated-test] 内存 secret 后端启用(完整身份闸通过)");
            std::sync::Arc::new(InMemorySecretsBackend::default())
        }
        BackendChoice::FailClosed => {
            eprintln!("[isolated-test] 身份闸未过且 boot 校验被绕过;fail-closed secrets backend");
            std::sync::Arc::new(FailClosedSecretsBackend)
        }
    }
}

/// 进程级一次选择,结果不可变:manifest env 存在 → InMemory(boot 校验已保证
/// 身份合法);env 存在但身份非法(boot 校验被绕过的防御纵深)→ FailClosed;
/// env 不存在 → OS keyring(与今天行为一致)。不存在「无效 run 回退
/// Keyring」的路径。
pub(crate) fn active_secrets_backend() -> &'static (dyn SecretsBackend + Send + Sync) {
    &**ACTIVE_BACKEND.get_or_init(select_active_backend)
}

/// Arc 形态出口(构造 VaultOAuthKeychain 等拥有型字段用);同一 OnceLock 选择。
pub(crate) fn active_secrets_backend_arc() -> std::sync::Arc<dyn SecretsBackend + Send + Sync> {
    ACTIVE_BACKEND.get_or_init(select_active_backend).clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn gate_all_true() -> BackendIdentityGate {
        BackendIdentityGate {
            debug_build: true,
            feature_enabled: true,
            manifest_env_present: true,
            platform_supported: true,
            staging: true,
            profile: Some("abc123def456".into()),
            env_profile: Some("abc123def456".into()),
            manifest: Some(ManifestSummary {
                run_id: "abc123def456".into(),
                home: PathBuf::from("/tmp/run/home"),
                secrets_backend: ManifestSecretsBackend::InMemory,
            }),
            home: Some(PathBuf::from("/tmp/run/home")),
        }
    }

    #[test]
    fn all_conditions_true_enables_in_memory_backend() {
        assert!(in_memory_backend_allowed(&gate_all_true()));
    }

    #[test]
    fn each_missing_condition_makes_gate_disallowed() {
        // 注意:这些情形在真实进程里由 validate_isolated_test_runtime_at_boot
        // 直接拒绝启动(manifest env 存在时绝不落 Keyring);纯函数只判允许性。
        let mut g = gate_all_true();
        g.debug_build = false;
        assert!(!in_memory_backend_allowed(&g)); // release 即使误开 feature 也拒绝
        let mut g = gate_all_true();
        g.feature_enabled = false;
        assert!(!in_memory_backend_allowed(&g)); // 普通 dev 单测不启用
        let mut g = gate_all_true();
        g.platform_supported = false; // 非 macOS 平台
        assert!(!in_memory_backend_allowed(&g));
        let mut g = gate_all_true();
        g.profile = None; // identifier 非 profile 形态
        assert!(!in_memory_backend_allowed(&g));
        let mut g = gate_all_true();
        g.env_profile = Some("zzz999zzz999".into()); // 与 identifier 不一致
        assert!(!in_memory_backend_allowed(&g));
        let mut g = gate_all_true();
        g.manifest = None; // 无运行清单
        assert!(!in_memory_backend_allowed(&g));
        let mut g = gate_all_true();
        g.manifest = Some(ManifestSummary {
            run_id: "zzz999zzz999".into(),
            home: PathBuf::from("/tmp/run/home"),
            secrets_backend: ManifestSecretsBackend::InMemory,
        });
        assert!(!in_memory_backend_allowed(&g)); // 清单 run id 与 identifier 不符
        let mut g = gate_all_true();
        g.home = Some(PathBuf::from("/other/home"));
        assert!(!in_memory_backend_allowed(&g)); // HOME 与清单不符
    }

    #[test]
    fn fail_closed_backend_errors_on_every_operation() {
        let be = FailClosedSecretsBackend;
        assert!(be.get("s", "a").is_err());
        assert!(be.set("s", "a", "v").is_err());
        assert!(be.delete("s", "a").is_err());
    }

    #[test]
    fn in_memory_backend_roundtrips_without_keychain() {
        let be = InMemorySecretsBackend::default();
        assert_eq!(be.get("com.kaya.byok", "vault"), Ok(None));
        be.set("com.kaya.byok", "vault", "secret-value").unwrap();
        assert_eq!(
            be.get("com.kaya.byok", "vault"),
            Ok(Some("secret-value".into()))
        );
        be.delete("com.kaya.byok", "vault").unwrap();
        assert_eq!(be.get("com.kaya.byok", "vault"), Ok(None));
    }

    #[test]
    fn boot_validation_ok_when_manifest_env_absent() {
        // 普通 dev / 单测:KAYA_VERIFY_MANIFEST env 未设置 → 放行(OS 后端)
        let mut g = gate_all_true();
        g.manifest_env_present = false;
        g.manifest = None;
        assert_eq!(validate_isolated_test_runtime_for(&g), Ok(()));
    }

    #[test]
    fn boot_validation_rejects_invalid_run_identity() {
        // manifest env 存在但任一条件不符 → Err(isolation_invalid: <条件>),
        // 由 setup 拒绝启动;不得放行到 Keyring 后端。
        for make in [
            |g: &mut BackendIdentityGate| g.platform_supported = false,
            |g: &mut BackendIdentityGate| g.debug_build = false,
            |g: &mut BackendIdentityGate| g.feature_enabled = false,
            |g: &mut BackendIdentityGate| g.profile = None,
            |g: &mut BackendIdentityGate| g.env_profile = Some("zzz999zzz999".into()),
            |g: &mut BackendIdentityGate| g.manifest = None, // env 在但清单不可解析
            |g: &mut BackendIdentityGate| g.home = Some(PathBuf::from("/other/home")),
        ] {
            let mut g = gate_all_true();
            make(&mut g);
            let err = validate_isolated_test_runtime_for(&g).unwrap_err();
            assert!(err.starts_with("isolation_invalid:"), "{err}");
        }
    }

    #[test]
    fn non_macos_platform_is_refused_before_any_secret_io() {
        // Windows Legacy 分支绕过 SecretsBackend、直通真实 OS 凭据存储;
        // 非 macOS 必须在任何 secret I/O 之前拒绝(unsupported_platform),
        // 且不能选择 InMemory 后端。
        let mut g = gate_all_true();
        g.platform_supported = false;
        let err = validate_isolated_test_runtime_for(&g).unwrap_err();
        assert_eq!(err, "isolation_invalid: unsupported_platform");
        assert!(!in_memory_backend_allowed(&g));
        assert_eq!(choice_for(&g), BackendChoice::FailClosed);
    }

    #[test]
    fn feature_disabled_keeps_keyring_even_with_manifest_env() {
        // 默认/无 feature 构建:boot 校验编译缺席,后端选择必须恒为 Keyring,
        // 即使误设 KAYA_VERIFY_MANIFEST 也不改变默认行为(不得 FailClosed)。
        let mut g = gate_all_true();
        g.feature_enabled = false;
        assert_eq!(choice_for(&g), BackendChoice::Keyring);
        // feature 开启时同样的误设才会被 boot 校验拦下。
        assert!(validate_isolated_test_runtime_for(&g).is_err());
    }

    #[test]
    fn invalid_run_never_selects_keyring_backend() {
        // 负向证明(feature 开启的前提):manifest env 存在且 feature 开启时,
        // active_secrets_backend 的 Keyring 分支不可达;任一条件不符的非法
        // run 只能落 FailClosed,绝不回退 Keyring(不触碰进程级 OnceLock,
        // 只验证同一纯选择逻辑)。feature 关闭的情形见
        // feature_disabled_keeps_keyring_even_with_manifest_env。
        let variants: Vec<BackendIdentityGate> = {
            let mut v: Vec<BackendIdentityGate> = Vec::new();
            let mut g = gate_all_true();
            g.platform_supported = false;
            v.push(g);
            let mut g = gate_all_true();
            g.debug_build = false;
            v.push(g);
            let mut g = gate_all_true();
            g.profile = None;
            v.push(g);
            let mut g = gate_all_true();
            g.env_profile = Some("zzz999zzz999".into());
            v.push(g);
            let mut g = gate_all_true();
            g.manifest = None;
            v.push(g);
            let mut g = gate_all_true();
            g.home = Some(PathBuf::from("/other/home"));
            v.push(g);
            v
        };
        for g in &variants {
            assert_eq!(choice_for(g), BackendChoice::FailClosed, "gate: {g:?}");
        }
        // env 不存在(普通 dev / 单测)→ Keyring,与今天行为一致。
        let mut g = gate_all_true();
        g.manifest_env_present = false;
        g.manifest = None;
        assert_eq!(choice_for(&g), BackendChoice::Keyring);
        // env 存在且六条件全过 → InMemory。
        assert_eq!(choice_for(&gate_all_true()), BackendChoice::InMemory);
    }

    #[test]
    fn profile_keyring_requires_full_identity_and_staging() {
        let mut g = gate_all_true();
        g.manifest.as_mut().unwrap().secrets_backend = ManifestSecretsBackend::ProfileKeyring;
        assert!(in_memory_backend_allowed(&g));
        assert_eq!(validate_isolated_test_runtime_for(&g), Ok(()));
        assert_eq!(choice_for(&g), BackendChoice::Keyring);
    }

    #[test]
    fn profile_keyring_rejects_non_staging_or_bad_profile_or_invalid_gate() {
        let mut g = gate_all_true();
        g.manifest.as_mut().unwrap().secrets_backend = ManifestSecretsBackend::ProfileKeyring;
        g.staging = false;
        assert!(!in_memory_backend_allowed(&g));
        assert_eq!(
            validate_isolated_test_runtime_for(&g),
            Err("isolation_invalid: profile_keyring requires staging dev profile".into())
        );
        assert_eq!(choice_for(&g), BackendChoice::FailClosed);

        let mut g = gate_all_true();
        g.manifest.as_mut().unwrap().secrets_backend = ManifestSecretsBackend::ProfileKeyring;
        g.profile = Some("BAD_PROFILE".into());
        g.env_profile = Some("BAD_PROFILE".into());
        g.manifest.as_mut().unwrap().run_id = "BAD_PROFILE".into();
        assert!(!in_memory_backend_allowed(&g));
        assert_eq!(
            validate_isolated_test_runtime_for(&g),
            Err("isolation_invalid: profile_keyring requires 12-char dev profile id".into())
        );
        assert_eq!(choice_for(&g), BackendChoice::FailClosed);

        let mut g = gate_all_true();
        g.manifest.as_mut().unwrap().secrets_backend = ManifestSecretsBackend::ProfileKeyring;
        g.home = Some(PathBuf::from("/other/home"));
        assert!(!in_memory_backend_allowed(&g));
        assert_eq!(
            validate_isolated_test_runtime_for(&g),
            Err("isolation_invalid: manifest home mismatch".into())
        );
        assert_eq!(choice_for(&g), BackendChoice::FailClosed);
    }

    #[test]
    fn parse_manifest_summary_validates_secrets_backend() {
        let temp = tempfile::tempdir().unwrap();
        let manifest_path = temp.path().join("runtime.json");

        std::fs::write(
            &manifest_path,
            serde_json::json!({
                "format_version": 1,
                "mode": "run",
                "run_id": "abc123def456",
                "dirs": { "home": "/tmp/run/home" }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            parse_manifest_summary(&manifest_path)
                .unwrap()
                .secrets_backend,
            ManifestSecretsBackend::InMemory
        );

        std::fs::write(
            &manifest_path,
            serde_json::json!({
                "format_version": 1,
                "mode": "run",
                "run_id": "abc123def456",
                "secrets_backend": "in_memory",
                "dirs": { "home": "/tmp/run/home" }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            parse_manifest_summary(&manifest_path)
                .unwrap()
                .secrets_backend,
            ManifestSecretsBackend::InMemory
        );

        std::fs::write(
            &manifest_path,
            serde_json::json!({
                "format_version": 1,
                "mode": "run",
                "run_id": "abc123def456",
                "secrets_backend": "profile_keyring",
                "dirs": { "home": "/tmp/run/home" }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            parse_manifest_summary(&manifest_path)
                .unwrap()
                .secrets_backend,
            ManifestSecretsBackend::ProfileKeyring
        );

        for invalid in [serde_json::json!("unknown"), serde_json::json!(123)] {
            std::fs::write(
                &manifest_path,
                serde_json::json!({
                    "format_version": 1,
                    "mode": "run",
                    "run_id": "abc123def456",
                    "secrets_backend": invalid,
                    "dirs": { "home": "/tmp/run/home" }
                })
                .to_string(),
            )
            .unwrap();
            assert!(parse_manifest_summary(&manifest_path).is_none());
        }
    }

    fn manifest_with_install_roots(entries_json: &str) -> serde_json::Value {
        let entries: serde_json::Value = serde_json::from_str(entries_json).unwrap();
        serde_json::json!({
            "format_version": 1,
            "mode": "run",
            "sandbox": { "install_roots": entries },
        })
    }

    #[test]
    fn install_roots_parser_accepts_only_absolute_non_empty_entries() {
        // 空数组合法(Task 4 稍后填充);每项必须是非空绝对路径字符串。
        assert_eq!(
            install_roots_from_manifest(&manifest_with_install_roots("[]")),
            Some(vec![])
        );
        // 正例用当前平台真实绝对路径(tempdir 夹具);Windows 上 `/tmp/...`
        // 并非绝对路径,硬编码 Unix 形态会把正例误判成拒绝(review #168)。
        let temp = tempfile::tempdir().unwrap();
        let root_a = temp.path().join("run").join("roots").join("a");
        let root_b = temp.path().join("run").join("roots").join("b");
        let entries = serde_json::to_string(&vec![
            root_a.to_string_lossy().into_owned(),
            root_b.to_string_lossy().into_owned(),
        ])
        .unwrap();
        assert_eq!(
            install_roots_from_manifest(&manifest_with_install_roots(&entries)),
            Some(vec![root_a, root_b]),
        );
        // 空字符串项 → None
        assert_eq!(
            install_roots_from_manifest(&manifest_with_install_roots("[\"\"]")),
            None
        );
        // 相对路径 → None
        assert_eq!(
            install_roots_from_manifest(&manifest_with_install_roots("[\"relative/path\"]")),
            None
        );
        // 非字符串项 → None
        assert_eq!(
            install_roots_from_manifest(&manifest_with_install_roots("[42]")),
            None
        );
        // 缺 sandbox / install_roots 字段 → None
        let no_sandbox: serde_json::Value =
            serde_json::json!({ "format_version": 1, "mode": "run" });
        assert_eq!(install_roots_from_manifest(&no_sandbox), None);
        // install_roots 非数组 → None
        let not_array = manifest_with_install_roots("\"/tmp/run/roots/a\"");
        assert_eq!(install_roots_from_manifest(&not_array), None);
    }

    // Task 5:验收观测的 Rust 侧红线 —— 只允许 feature 门控的零内容 stderr
    // 单行事件;**不得**新增任何 verify 观测 Tauri 命令(页面/控制协议之外
    // 的第二观测通道会绕过隐私审查)。路径以 CARGO_MANIFEST_DIR 锚定
    // (cargo test 的 cwd 是包根,brief 里的 "../src/..." 相对 cwd 会解析错)。
    #[test]
    fn is_profile_keyring_gate_matches_only_valid_profile_keyring_runs() {
        let g_mem = gate_all_true();
        assert!(!is_profile_keyring_gate(&g_mem));

        let mut g_pk = gate_all_true();
        g_pk.manifest.as_mut().unwrap().secrets_backend = ManifestSecretsBackend::ProfileKeyring;
        assert!(is_profile_keyring_gate(&g_pk));

        let mut g_non_staging = g_pk.clone();
        g_non_staging.staging = false;
        assert!(!is_profile_keyring_gate(&g_non_staging));

        let mut g_no_manifest = g_pk;
        g_no_manifest.manifest_env_present = false;
        g_no_manifest.manifest = None;
        assert!(!is_profile_keyring_gate(&g_no_manifest));
    }

    #[test]
    fn no_verify_observation_ipc_added() {
        let dir = env!("CARGO_MANIFEST_DIR");
        for path in [
            "src/lib.rs",
            "src/agent_runtime/mod.rs",
            "src/llm_commands.rs",
        ] {
            let src = std::fs::read_to_string(format!("{dir}/{path}")).unwrap_or_default();
            assert!(
                !src.contains("agent_runtime_verify_events"),
                "{path} must not register a verify observation command"
            );
        }
    }
}
