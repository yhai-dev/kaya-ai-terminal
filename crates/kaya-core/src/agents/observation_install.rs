//! 独立生命周期观测安装管理器。只接收后端解析的目标；检查不产生写入。
//! 配置写入与 consent 分开：完成 read-back 后才公开 enabled，撤销先 fence。
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use super::observation::adapters::known_good_versions;
use super::observation::adapters::{ADAPTER_SCHEMA_V2, EVENT_CONTRACT_REVISION};
use crate::llm::policy::OsFlavor;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ObservationCompatibility {
    Experimental,
    PlatformUnsupported,
    /// 尚未检测到安装；冷缓存不得开放启用或能力。
    VersionUnknown,
    AgentNotDetected,
}

/// 只按平台、adapter descriptor 与安装存在性决定实验接入；CLI 版本仅诊断。
pub fn compatibility_for(
    os: OsFlavor,
    agent: &str,
    installed: Option<bool>,
) -> ObservationCompatibility {
    if !os.is_macos() {
        ObservationCompatibility::PlatformUnsupported
    } else if installed == Some(false) || super::observation::adapters::descriptor(agent).is_err() {
        ObservationCompatibility::AgentNotDetected
    } else if installed.is_none() {
        ObservationCompatibility::VersionUnknown
    } else {
        ObservationCompatibility::Experimental
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ObservationTarget {
    pub target_id: String,
    pub agent_id: String,
    pub agent_version: String,
    pub config_location: String,
    config_path: PathBuf,
    kaya_home: PathBuf,
}
#[derive(Debug, Clone)]
pub struct HelperArtifact {
    pub source_path: PathBuf,
    pub sha256: String,
    pub version: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ObservationInstallState {
    NotEnabled,
    Installed,
    Conflict,
    NeedsRepair,
    Unsupported,
}
#[derive(Debug, Clone, Serialize)]
pub struct ObservationInstallStatus {
    pub target_id: String,
    pub agent_id: String,
    pub agent_version: String,
    pub config_location: String,
    pub revision: String,
    pub state: ObservationInstallState,
    pub support: String,
    pub compatibility: ObservationCompatibility,
    pub known_good_versions: Vec<&'static str>,
    pub historical_target: bool,
    pub can_enable: bool,
    pub reason_code: Option<String>,
    pub helper_path: Option<String>,
    pub capabilities: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservationConsent {
    pub installation_id: String,
    pub target_id: String,
    pub agent_id: String,
    /// 安装时诊断版本；不再参与接收资格。
    pub agent_version: String,
    /// v1 manifest 缺省为 1；只有 v2 协议同意可接收 v2 事件。
    #[serde(default = "legacy_adapter_schema")]
    pub adapter_schema: u32,
    /// v1 manifest 缺省为 0。
    #[serde(default)]
    pub contract_revision: u32,
    pub revision: u64,
    pub helper_path: PathBuf,
    pub helper_sha256: String,
}
fn legacy_adapter_schema() -> u32 {
    1
}
impl ObservationConsent {
    pub fn is_v2(&self) -> bool {
        self.adapter_schema == ADAPTER_SCHEMA_V2
            && self.contract_revision == EVENT_CONTRACT_REVISION
    }
}
pub struct ObservationInstaller {
    kaya_home: PathBuf,
    helper: Option<HelperArtifact>,
    validator: Option<Arc<dyn ConfigValidator>>,
}
#[path = "observation_install/compatibility.rs"]
mod compatibility;
#[path = "observation_install/configuration.rs"]
mod configuration;
#[path = "observation_install/files.rs"]
mod files;
#[path = "observation_install/migration.rs"]
mod migration;
#[path = "observation_install/validation.rs"]
mod validation;
pub use compatibility::{
    read_installation_evidence, EvidenceBudget, EvidenceRead, InstallationEvidence, IntegrityCache,
    EVIDENCE_BUDGET_BYTES,
};
use configuration::OwnedEntry;
use files::{hash, read, read_json, write_json};
pub use validation::{
    requires_official_validator, ConfigValidator, OfficialConfigValidator, VALIDATOR_UNAVAILABLE,
};

/// 新安装 manifest 使用 v2；读取兼容 1/2，旧版本不自动改盘。
const SCHEMA: u32 = 2;
const LEGACY_SCHEMA: u32 = 1;
/// Owner 记录格式未变，保留 1 以兼容现有安装（v1 安装仍可检测/撤销）。
const OWNER_SCHEMA: u32 = 1;
fn schema_supported(schema: u32) -> bool {
    schema == LEGACY_SCHEMA || schema == SCHEMA
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    schema: u32,
    config_path: PathBuf,
    consent: ObservationConsent,
    enabled: bool,
    conflict: bool,
    entries: Vec<OwnedEntry>,
    artifact: Option<OwnedFile>,
    pending: Option<Pending>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OwnedFile {
    path: PathBuf,
    sha256: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Pending {
    steps: Vec<PendingStep>,
    previous_entries: Vec<OwnedEntry>,
    previous_artifact: Option<OwnedFile>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingStep {
    path: PathBuf,
    before_hash: Option<String>,
    after_hash: Option<String>,
    backup: Option<PathBuf>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Owner {
    schema: u32,
    target_id: String,
    profile: String,
}
struct Change {
    path: PathBuf,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
}

impl ObservationTarget {
    /// config_base 由 Rust 安装检测/配置解析器提供，绝不来自前端路径。
    pub fn resolve(
        agent_id: &str,
        agent_version: &str,
        config_base: &Path,
        kaya_home: &Path,
    ) -> Result<Self, String> {
        let claude_config = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        let xdg_config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        Self::resolve_with_config_dirs(
            agent_id,
            agent_version,
            config_base,
            kaya_home,
            claude_config.as_deref(),
            xdg_config.as_deref(),
        )
    }
    // 测试显式注入，不读写进程环境，避免并行 HOME/配置根测试影响目标。
    fn resolve_with_config_dirs(
        agent_id: &str,
        agent_version: &str,
        config_base: &Path,
        kaya_home: &Path,
        claude_config_dir: Option<&Path>,
        xdg_config_home: Option<&Path>,
    ) -> Result<Self, String> {
        if !matches!(agent_id, "claude-code" | "codex" | "kimi-code" | "opencode") {
            return Err("observation_unknown_agent".into());
        }
        if agent_version.len() > 64
            || !agent_version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        {
            return Err("observation_invalid_version".into());
        }
        let base = files::normalized(config_base)?;
        let kaya_home = files::normalized(kaya_home)?;
        let config_path = match agent_id {
            "claude-code" => {
                if let Some(dir) = claude_config_dir {
                    files::normalized(dir)?.join("settings.json")
                } else {
                    base.join(".claude/settings.json")
                }
            }
            "codex" => base.join("hooks.json"),
            // kimi-code 的 config_base 是配置目录本体(agent_home 解析
            // KIMI_CODE_HOME 或 ~/.kimi-code;官方:配置文件是
            // `$KIMI_CODE_HOME/config.toml`)。
            "kimi-code" => base.join("config.toml"),
            "opencode" => xdg_config_home
                .map_or_else(|| Ok(base.join(".config")), files::normalized)?
                .join("opencode/plugins/kaya-observation.js"),
            _ => unreachable!(),
        };
        let target_id = hash(
            format!(
                "{agent_id}\0{}\0{}",
                config_path.display(),
                kaya_home.display()
            )
            .as_bytes(),
        );
        Ok(Self {
            target_id,
            agent_id: agent_id.into(),
            agent_version: agent_version.into(),
            config_location: config_path.display().to_string(),
            config_path,
            kaya_home,
        })
    }
    fn owner_path(&self) -> PathBuf {
        self.config_path.with_file_name(format!(
            "{}.kaya-observation-owner.json",
            self.config_path.file_name().unwrap().to_string_lossy()
        ))
    }
    fn owner(&self) -> Owner {
        Owner {
            schema: OWNER_SCHEMA,
            target_id: self.target_id.clone(),
            profile: hash(self.kaya_home.to_string_lossy().as_bytes()),
        }
    }
}
impl ObservationInstaller {
    pub fn new(kaya_home: &Path, helper: Option<HelperArtifact>) -> Self {
        Self {
            kaya_home: kaya_home.into(),
            helper,
            validator: None,
        }
    }
    /// 测试注入假校验器；生产由命令层在 Kimi 有精确入口时注入官方实现。
    /// 未注入时 Kimi 安装 fail-closed，非 Kimi 不需要校验器。
    pub fn with_config_validator(mut self, validator: Arc<dyn ConfigValidator>) -> Self {
        self.validator = Some(validator);
        self
    }
    /// 生产接线测试：确认命令层确实注入了官方校验器（不暴露校验器本身）。
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn has_config_validator(&self) -> bool {
        self.validator.is_some()
    }
    fn root(&self) -> Result<PathBuf, String> {
        Ok(files::normalized(&self.kaya_home)?.join("agent-observation"))
    }
    fn manifest_path(&self, t: &ObservationTarget) -> Result<PathBuf, String> {
        Ok(self
            .root()?
            .join("installations")
            .join(format!("{}.json", t.target_id)))
    }
    fn validate_target(&self, t: &ObservationTarget) -> Result<(), String> {
        if files::normalized(&self.kaya_home)? != t.kaya_home {
            return Err("observation_wrong_profile".into());
        }
        files::validate_path(&t.config_path)?;
        Ok(())
    }
    fn manifest(&self, t: &ObservationTarget) -> Result<Option<Manifest>, String> {
        let m: Option<Manifest> = read_json(&self.manifest_path(t)?)?;
        if m.as_ref().is_some_and(|m| {
            !schema_supported(m.schema)
                || m.consent.target_id != t.target_id
                || m.consent.agent_id != t.agent_id
        }) {
            return Err("observation_manifest_invalid".into());
        }
        Ok(m)
    }
    fn owned(&self, t: &ObservationTarget) -> Result<bool, String> {
        Ok(read_json::<Owner>(&t.owner_path())?.is_none_or(|owner| owner == t.owner()))
    }
    fn status(
        &self,
        t: &ObservationTarget,
        m: Option<&Manifest>,
        state: ObservationInstallState,
        reason: Option<&str>,
    ) -> ObservationInstallStatus {
        let supported = configuration::supported(&t.agent_id);
        ObservationInstallStatus {
            target_id: t.target_id.clone(),
            agent_id: t.agent_id.clone(),
            agent_version: t.agent_version.clone(),
            config_location: t.config_location.clone(),
            revision: m.map_or(0, |m| m.consent.revision).to_string(),
            state,
            support: if supported {
                "experimental"
            } else {
                "unsupported"
            }
            .into(),
            compatibility: compatibility_for(OsFlavor::current(), &t.agent_id, Some(true)),
            known_good_versions: known_good_versions(&t.agent_id).to_vec(),
            historical_target: false,
            can_enable: supported
                && self
                    .helper
                    .as_ref()
                    .is_some_and(|h| h.source_path.is_file()),
            reason_code: reason.map(Into::into),
            helper_path: m.map(|m| m.consent.helper_path.display().to_string()),
            capabilities: configuration::display_capabilities(&t.agent_id),
        }
    }
    /// 保留已安装的精确旧配置目标，环境变更后仍可检测/清理原安装。
    pub fn installed_targets(&self) -> Result<Vec<ObservationTarget>, String> {
        let root = self.root()?.join("installations");
        let entries = match std::fs::read_dir(root) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(_) => return Err("observation_manifest_unavailable".into()),
        };
        let mut result = Vec::new();
        for entry in entries {
            let path = entry
                .map_err(|_| "observation_manifest_unavailable")?
                .path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            if result.len() >= 128 {
                return Err("observation_installation_limit".into());
            }
            let m: Manifest = read_json(&path)?.ok_or("observation_manifest_unavailable")?;
            if !schema_supported(m.schema) {
                return Err("observation_manifest_invalid".into());
            }
            let t = ObservationTarget {
                target_id: m.consent.target_id,
                agent_id: m.consent.agent_id,
                agent_version: m.consent.agent_version,
                config_location: m.config_path.display().to_string(),
                config_path: m.config_path,
                kaya_home: files::normalized(&self.kaya_home)?,
            };
            let expected = hash(
                format!(
                    "{}\0{}\0{}",
                    t.agent_id,
                    t.config_path.display(),
                    t.kaya_home.display()
                )
                .as_bytes(),
            );
            if expected != t.target_id {
                return Err("observation_manifest_invalid".into());
            }
            result.push(t);
        }
        Ok(result)
    }
    pub fn inspect(&self, t: &ObservationTarget) -> Result<ObservationInstallStatus, String> {
        self.validate_target(t)?;
        let m = self.manifest(t)?;
        if !self.owned(t)? {
            return Ok(self.status(
                t,
                m.as_ref(),
                ObservationInstallState::Conflict,
                Some("observation_other_profile"),
            ));
        }
        if let Some(m) = &m {
            if m.conflict {
                return Ok(self.status(
                    t,
                    Some(m),
                    ObservationInstallState::Conflict,
                    Some("observation_external_edit"),
                ));
            }
            if m.pending.is_some() {
                return Ok(self.status(
                    t,
                    Some(m),
                    ObservationInstallState::NeedsRepair,
                    Some("observation_pending_recovery"),
                ));
            }
            if m.enabled {
                // v1 安装继续限制自动写，但不能发布 v2 采集事实；只能显式修复迁移。
                if !m.consent.is_v2() {
                    return Ok(self.status(
                        t,
                        Some(m),
                        ObservationInstallState::NeedsRepair,
                        Some("observation_protocol_upgrade_required"),
                    ));
                }
                if !self.integrity(m)? {
                    return Ok(self.status(
                        t,
                        Some(m),
                        ObservationInstallState::NeedsRepair,
                        Some("observation_integrity_changed"),
                    ));
                }
                if self
                    .helper
                    .as_ref()
                    .is_some_and(|helper| helper.sha256 != m.consent.helper_sha256)
                {
                    return Ok(self.status(
                        t,
                        Some(m),
                        ObservationInstallState::NeedsRepair,
                        Some("observation_helper_update_available"),
                    ));
                }
                return Ok(self.status(
                    t,
                    Some(m),
                    ObservationInstallState::Installed,
                    Some(if t.agent_id == "codex" {
                        "observation_waiting_trust_or_event"
                    } else {
                        "observation_waiting_new_session"
                    }),
                ));
            }
        }
        if !configuration::supported(&t.agent_id) {
            return Ok(self.status(
                t,
                m.as_ref(),
                ObservationInstallState::Unsupported,
                Some("observation_unsupported_version_or_platform"),
            ));
        }
        let reason = if migration::has_legacy(t)? {
            Some("observation_legacy_component")
        } else if self
            .helper
            .as_ref()
            .is_none_or(|helper| !helper.source_path.is_file())
        {
            Some("observation_helper_unavailable")
        } else {
            None
        };
        Ok(self.status(t, m.as_ref(), ObservationInstallState::NotEnabled, reason))
    }
    fn integrity(&self, m: &Manifest) -> Result<bool, String> {
        if files::read_helper(&m.consent.helper_path)?
            .is_none_or(|b| hash(&b) != m.consent.helper_sha256)
        {
            return Ok(false);
        }
        for entry in &m.entries {
            let bytes = read(&entry.path)?;
            let doc = configuration::parse(&entry.path, bytes.as_deref())?;
            if !configuration::contains(&doc, entry) {
                return Ok(false);
            }
        }
        if let Some(a) = &m.artifact {
            if read(&a.path)?.is_none_or(|b| hash(&b) != a.sha256) {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn next_revision(m: Option<&Manifest>, expected: &str) -> Result<u64, String> {
        let current = m.map_or(0, |m| m.consent.revision);
        if expected != current.to_string() {
            return Err("observation_stale_revision".into());
        }
        current
            .checked_add(1)
            .ok_or_else(|| "observation_revision_exhausted".into())
    }
    fn helper(&self) -> Result<(PathBuf, Vec<u8>, String), String> {
        let artifact = self
            .helper
            .as_ref()
            .ok_or("observation_helper_unavailable")?;
        if artifact.version.is_empty()
            || artifact.version.len() > 64
            || !artifact
                .version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        {
            return Err("observation_helper_invalid".into());
        }
        let bytes =
            files::read_helper(&artifact.source_path)?.ok_or("observation_helper_unavailable")?;
        if hash(&bytes) != artifact.sha256 {
            return Err("observation_helper_hash_mismatch".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::metadata(&artifact.source_path)
                .map_err(|_| "observation_helper_unavailable")?
                .permissions()
                .mode()
                & 0o111
                == 0
            {
                return Err("observation_helper_not_executable".into());
            }
        }
        let path = self
            .root()?
            .join("bin")
            .join(format!("{}-{}", artifact.version, &artifact.sha256[..16]))
            .join(if cfg!(windows) {
                "kaya-agent-observer.exe"
            } else {
                "kaya-agent-observer"
            });
        Ok((path, bytes, artifact.sha256.clone()))
    }
    fn lock_paths(
        &self,
        t: &ObservationTarget,
    ) -> Result<Vec<super::config_lock::ConfigPathGuard>, String> {
        files::mkdir(&self.root()?)?;
        let mut paths = migration::paths(t);
        paths.push(t.config_path.clone());
        paths.push(self.manifest_path(t)?);
        paths.sort();
        paths.dedup();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        paths
            .iter()
            .map(|p| super::config_lock::acquire_until(p, deadline))
            .collect()
    }
    pub fn enable(
        &self,
        t: &ObservationTarget,
        expected_revision: &str,
    ) -> Result<ObservationInstallStatus, String> {
        self.install(t, expected_revision)
    }
    pub fn repair(
        &self,
        t: &ObservationTarget,
        expected_revision: &str,
    ) -> Result<ObservationInstallStatus, String> {
        self.install(t, expected_revision)
    }
    fn install(
        &self,
        t: &ObservationTarget,
        expected_revision: &str,
    ) -> Result<ObservationInstallStatus, String> {
        self.validate_target(t)?;
        if !configuration::supported(&t.agent_id) {
            return Err("observation_unsupported_version_or_platform".into());
        }
        // 官方校验器不可用的预检必须早于任何配置 / helper 写入。
        self.require_validator(t)?;
        let (helper_path, helper_bytes, helper_sha256) = self.helper()?;
        let _locks = self.lock_paths(t)?;
        self.validate_target(t)?;
        if !self.owned(t)? {
            return Err("observation_other_profile".into());
        }
        let old = self.manifest(t)?;
        let revision = Self::next_revision(old.as_ref(), expected_revision)?;
        if old.as_ref().is_some_and(|m| m.pending.is_some()) {
            self.recover_locked(t)?;
            return Err("observation_recovered_refresh_required".into());
        }
        let consent = ObservationConsent {
            installation_id: old
                .as_ref()
                .map(|m| m.consent.installation_id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            target_id: t.target_id.clone(),
            agent_id: t.agent_id.clone(),
            agent_version: t.agent_version.clone(),
            adapter_schema: ADAPTER_SCHEMA_V2,
            contract_revision: EVENT_CONTRACT_REVISION,
            revision,
            helper_path,
            helper_sha256,
        };
        let mut changes = migration::prepare(t)?;
        let before = read(&t.config_path)?;
        let mut entries = Vec::new();
        let mut artifact = None;
        let after = if t.agent_id == "opencode" {
            if let Some(bytes) = &before {
                if !old
                    .as_ref()
                    .and_then(|m| m.artifact.as_ref())
                    .is_some_and(|a| a.sha256 == hash(bytes))
                {
                    return Err("observation_external_edit".into());
                }
            }
            let bytes = configuration::plugin(t, &consent, &self.root()?.join("collector.json"))?;
            artifact = Some(OwnedFile {
                path: t.config_path.clone(),
                sha256: hash(&bytes),
            });
            bytes
        } else {
            let mut doc = configuration::parse(&t.config_path, before.as_deref())?;
            migration::remove_legacy_entries(t, &mut doc)?;
            if let Some(old) = old.as_ref().filter(|_| before.is_some()) {
                for entry in &old.entries {
                    if configuration::remove(&mut doc, entry, &old.consent)?
                        == configuration::Removal::Conflict
                    {
                        return Err("observation_external_edit".into());
                    }
                }
            }
            entries = configuration::entries(t, &consent, &self.root()?.join("collector.json"));
            for entry in &entries {
                configuration::add(&mut doc, entry)?;
            }
            configuration::encode(&t.config_path, &doc)?
        };
        changes.push(Change {
            path: t.config_path.clone(),
            before,
            after: Some(after),
        });
        let mut m = Manifest {
            schema: SCHEMA,
            config_path: t.config_path.clone(),
            consent,
            enabled: false,
            conflict: false,
            entries,
            artifact,
            pending: None,
        };
        self.prepare_transaction(t, &mut m, &changes)?;
        // 另 profile 只有同锁内明确转移才可能取得此目标；普通 enable 不接管。
        write_json(&t.owner_path(), &t.owner())?;
        let mut created_helper = false;
        let result: Result<(), String> = (|| {
            files::mkdir(m.consent.helper_path.parent().unwrap())?;
            match files::read_helper(&m.consent.helper_path)? {
                Some(existing) if existing == helper_bytes => {}
                Some(_) => return Err("observation_helper_hash_mismatch".into()),
                None => {
                    files::exclusive(&m.consent.helper_path, &helper_bytes, true)?;
                    created_helper = true;
                }
            }
            for change in &changes {
                files::replace(
                    &change.path,
                    change.before.as_deref(),
                    change.after.as_deref(),
                )?;
            }
            if !self.integrity(&m)? {
                return Err("observation_readback_failed".into());
            }
            // 配置 read-back 已通过、manifest 尚未 enabled：真实官方校验失败只回滚本次事务。
            self.validate_config(t)?;
            Ok(())
        })();
        if let Err(error) = result {
            if error == validation::VALIDATION_FAILED {
                self.rollback_validation_failure(
                    t,
                    created_helper,
                    &m.consent.helper_path,
                    &helper_bytes,
                );
            } else {
                let _ = self.recover_locked(t);
            }
            return Err(error);
        }
        m.pending = None;
        m.enabled = true;
        write_json(&self.manifest_path(t)?, &m)?;
        self.inspect(t)
    }
    /// 官方校验器缺失时的零写入预检：Kimi fail-closed，其余 Agent 不需要校验器。
    fn require_validator(&self, t: &ObservationTarget) -> Result<(), String> {
        if validation::requires_official_validator(&t.agent_id) && self.validator.is_none() {
            return Err(validation::VALIDATOR_UNAVAILABLE.to_owned());
        }
        Ok(())
    }
    /// 真实校验在 read-back 之后、enabled 提交之前；失败按本次事务回滚。
    /// 注入的校验器对所有 Agent 生效（测试用）；生产只为 Kimi 注入。
    fn validate_config(&self, t: &ObservationTarget) -> Result<(), String> {
        let Some(validator) = self.validator.as_ref() else {
            return Ok(());
        };
        validator
            .validate(t, validation::VALIDATION_TIMEOUT)
            .map_err(|_| validation::VALIDATION_FAILED.to_owned())
    }
    /// 先按现有 pending 恢复；只有恢复成功且 helper 确由本次事务新建时才删除。
    /// 已有 helper、哈希不符或恢复冲突一律保留。
    fn rollback_validation_failure(
        &self,
        t: &ObservationTarget,
        created_helper: bool,
        helper_path: &Path,
        helper_bytes: &[u8],
    ) {
        if self.recover_locked(t).is_err() {
            return;
        }
        if !created_helper {
            return;
        }
        if self.manifest(t).ok().flatten().is_none_or(|m| m.conflict) {
            return;
        }
        // 注意：files::replace 的读回走 4MiB 配置读限（MAX_FILE），超过该大小的
        // helper 只会被保留、不会删除；这是刻意的保守方向，见 task-4 Minor。
        let Ok(Some(current)) = files::read_helper(helper_path) else {
            return;
        };
        if current != helper_bytes {
            return;
        }
        let _ = files::replace(helper_path, Some(&current), None);
    }
    fn prepare_transaction(
        &self,
        t: &ObservationTarget,
        m: &mut Manifest,
        changes: &[Change],
    ) -> Result<(), String> {
        let dir = self.root()?.join("backups");
        files::mkdir(&dir)?;
        let mut steps = Vec::new();
        for change in changes {
            let backup = if let Some(before) = &change.before {
                let path = dir.join(format!("{}.bak", uuid::Uuid::new_v4()));
                files::exclusive(&path, before, false)?;
                Some(path)
            } else {
                None
            };
            steps.push(PendingStep {
                path: change.path.clone(),
                before_hash: change.before.as_deref().map(hash),
                after_hash: change.after.as_deref().map(hash),
                backup,
            });
        }
        let previous = self.manifest(t)?;
        m.pending = Some(Pending {
            steps,
            previous_entries: previous
                .as_ref()
                .map(|m| m.entries.clone())
                .unwrap_or_default(),
            previous_artifact: previous.and_then(|m| m.artifact),
        });
        write_json(&self.manifest_path(t)?, m)
    }
    /// 仅恢复未完成事务；不重放事件，不为旧 Hook 补建 enabled 同意。
    pub fn recover(&self, t: &ObservationTarget) -> Result<ObservationInstallStatus, String> {
        self.validate_target(t)?;
        let _locks = self.lock_paths(t)?;
        self.recover_locked(t)?;
        self.inspect(t)
    }
    fn recover_locked(&self, t: &ObservationTarget) -> Result<(), String> {
        let Some(mut m) = self.manifest(t)? else {
            return Ok(());
        };
        let Some(pending) = m.pending.clone() else {
            return Ok(());
        };
        m.enabled = false;
        write_json(&self.manifest_path(t)?, &m)?;
        let mut conflict = false;
        for step in pending.steps.iter().rev() {
            let current = read(&step.path)?;
            let current_hash = current.as_deref().map(hash);
            if current_hash == step.before_hash {
                continue;
            }
            if current_hash != step.after_hash {
                conflict = true;
                continue;
            }
            let old = step.backup.as_ref().map(|p| read(p)).transpose()?.flatten();
            if old.as_deref().map(hash) != step.before_hash {
                conflict = true;
                continue;
            }
            if files::replace(&step.path, current.as_deref(), old.as_deref()).is_err() {
                conflict = true;
            }
        }
        m.conflict = conflict;
        if !conflict {
            m.pending = None;
            m.entries = pending.previous_entries;
            m.artifact = pending.previous_artifact;
            if m.entries.is_empty() && m.artifact.is_none() {
                self.release_owner(t)?;
            }
        }
        write_json(&self.manifest_path(t)?, &m)
    }
    fn release_owner(&self, t: &ObservationTarget) -> Result<(), String> {
        if read_json::<Owner>(&t.owner_path())?.as_ref() == Some(&t.owner()) {
            let bytes = read(&t.owner_path())?;
            files::replace(&t.owner_path(), bytes.as_deref(), None)?;
        }
        Ok(())
    }
    pub fn disable(
        &self,
        t: &ObservationTarget,
        expected_revision: &str,
    ) -> Result<ObservationInstallStatus, String> {
        self.validate_target(t)?;
        let _locks = self.lock_paths(t)?;
        if !self.owned(t)? {
            return Err("observation_other_profile".into());
        }
        let Some(mut m) = self.manifest(t)? else {
            Self::next_revision(None, expected_revision)?;
            return self.inspect(t);
        };
        m.consent.revision = Self::next_revision(Some(&m), expected_revision)?;
        m.enabled = false;
        // 必须先耐久撤销；配置清理失败也不能让 Collector 接收旧 revision。
        write_json(&self.manifest_path(t)?, &m)?;
        if m.pending.is_some() {
            self.recover_locked(t)?;
            return self.inspect(t);
        }
        let before = read(&t.config_path)?;
        let mut conflict = false;
        let mut remaining_entries = Vec::new();
        let after = if let Some(artifact) = &m.artifact {
            if before.as_deref().map(hash).as_ref() == Some(&artifact.sha256) {
                None
            } else {
                conflict = before.is_some();
                before.clone()
            }
        } else {
            let mut doc = configuration::parse(&t.config_path, before.as_deref())?;
            for entry in &m.entries {
                if configuration::remove(&mut doc, entry, &m.consent)?
                    == configuration::Removal::Conflict
                {
                    conflict = true;
                    remaining_entries.push(entry.clone());
                }
            }
            if before.is_some() {
                Some(configuration::encode(&t.config_path, &doc)?)
            } else {
                None
            }
        };
        let changes = vec![Change {
            path: t.config_path.clone(),
            before,
            after,
        }];
        self.prepare_transaction(t, &mut m, &changes)?;
        for change in &changes {
            files::replace(
                &change.path,
                change.before.as_deref(),
                change.after.as_deref(),
            )?;
        }
        m.pending = None;
        m.conflict = conflict;
        m.entries = remaining_entries;
        if !conflict {
            m.artifact = None;
            self.release_owner(t)?;
        }
        write_json(&self.manifest_path(t)?, &m)?;
        self.inspect(t)
    }
}
/// Collector 每次接收及发布前读取此同意投影。pending/disabled 从不放行。
/// 失败必须停止接收；不把无法读取当成空的「已授权」集合。
pub fn load_enabled_consent(kaya_home: &Path) -> Result<Vec<ObservationConsent>, String> {
    let root = files::normalized(kaya_home)?.join("agent-observation/installations");
    let entries = match std::fs::read_dir(&root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(_) => return Err("observation_manifest_unavailable".into()),
    };
    let mut result = Vec::new();
    let mut count = 0;
    for entry in entries {
        let entry = entry.map_err(|_| "observation_manifest_unavailable")?;
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        count += 1;
        if count > 128 {
            return Err("observation_installation_limit".into());
        }
        let m: Manifest = read_json(&path)?.ok_or("observation_manifest_unavailable")?;
        if !schema_supported(m.schema) {
            return Err("observation_manifest_invalid".into());
        }
        if m.enabled && !m.conflict && m.pending.is_none() {
            result.push(m.consent);
        }
    }
    Ok(result)
}
#[cfg(all(test, target_os = "macos"))]
#[path = "observation_install/tests.rs"]
mod tests;
