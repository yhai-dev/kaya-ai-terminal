//! 安装器唯一的配置完整性证据出口。
//!
//! Collector 与安装器共用这里的语义：真实 `Manifest` 必填字段、`enabled` /
//! `conflict` / `pending` 状态、schema / target / consent 校验、
//! `configuration::parse` / `contains` 以及 `files` 的路径与稳定读取规则。
//! Collector 不得再复制 slot / path / 哈希规则。
use super::{
    configuration::{self, OwnedEntry},
    files, schema_supported, Manifest, ObservationConsent,
};
use crate::agents::observation::adapters::{ADAPTER_SCHEMA_V2, EVENT_CONTRACT_REVISION};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

/// 有界哈希缓存容量；只缓存「稳定元数据下已算出的哈希」。
pub const MAX_CACHE_ENTRIES: usize = 16;

/// 一轮扫描 / 单次事件可读取的配置证据总预算。按元数据先拒绝，不在读完后才发现超限。
pub const EVIDENCE_BUDGET_BYTES: u64 = 128 * 1024 * 1024;

/// 单调递减的读取预算。只统计真正要读的字节；缓存命中不占预算。
#[derive(Debug, Clone, Copy)]
pub struct EvidenceBudget {
    remaining: u64,
}
impl EvidenceBudget {
    pub fn new(limit: u64) -> Self {
        Self { remaining: limit }
    }
    pub fn remaining(&self) -> u64 {
        self.remaining
    }
    fn reserve(&mut self, len: u64) -> bool {
        if len > self.remaining {
            return false;
        }
        self.remaining -= len;
        true
    }
}

/// 清单与当前磁盘配置的一致证据。全部值来自真实 manifest 与稳定读取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationEvidence {
    pub target_id: String,
    pub installation_id: String,
    pub agent_id: String,
    pub adapter_schema: u32,
    pub contract_revision: u32,
    pub revision: u64,
    /// 空字符串表示尚未取得清单证据（仅用于首次不可读时的保守占位）。
    pub entries_digest: String,
    pub artifact: Option<(PathBuf, String)>,
    pub helper_path: PathBuf,
    pub helper_sha256: String,
}
impl InstallationEvidence {
    pub fn is_v2(&self) -> bool {
        self.adapter_schema == ADAPTER_SCHEMA_V2
            && self.contract_revision == EVENT_CONTRACT_REVISION
    }
    /// 仅用于「清单瞬时不可读时新建绑定」的保守占位；与真实证据必然不等，
    /// 因此首次成功读取会被当作变化并推进 epoch，而不是被当成健康。
    pub fn from_consent(consent: &ObservationConsent) -> Self {
        Self {
            target_id: consent.target_id.clone(),
            installation_id: consent.installation_id.clone(),
            agent_id: consent.agent_id.clone(),
            adapter_schema: consent.adapter_schema,
            contract_revision: consent.contract_revision,
            revision: consent.revision,
            entries_digest: String::new(),
            artifact: None,
            helper_path: consent.helper_path.clone(),
            helper_sha256: consent.helper_sha256.clone(),
        }
    }
}

/// 证据读取结论。`Conflict` 只用于真实完整性/契约冲突；瞬时 IO / 空文件 /
/// 解析失败一律 `Unreadable`，绝不升级为持久冲突。冲突时仍携带权威清单证据
/// （若清单本身可解释），供 Collector 记录以免人工 resume 后重复推进 epoch。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceRead {
    Intact(InstallationEvidence),
    Conflict(Option<InstallationEvidence>),
    Unreadable,
}

/// 稳定文件元数据：长度、mtime 与 inode 共同决定哈希缓存是否可复用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub modified: Option<SystemTime>,
    pub identity: u64,
}

/// 有界哈希缓存。内部锁只覆盖查表 / 插入；文件读取（可能 128MiB）在锁外。
#[derive(Debug, Clone, Default)]
pub struct IntegrityCache {
    entries: Arc<parking_lot::Mutex<BTreeMap<PathBuf, (FileStamp, String)>>>,
}
impl IntegrityCache {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }
    fn lookup(&self, path: &Path, stamp: FileStamp) -> Option<String> {
        let entries = self.entries.lock();
        entries
            .get(path)
            .filter(|(cached, _)| *cached == stamp)
            .map(|(_, digest)| digest.clone())
    }
    fn store(&self, path: &Path, stamp: FileStamp, digest: String) {
        let mut entries = self.entries.lock();
        if entries.len() >= MAX_CACHE_ENTRIES && !entries.contains_key(path) {
            if let Some(oldest) = entries.keys().next().cloned() {
                entries.remove(&oldest);
            }
        }
        entries.insert(path.to_owned(), (stamp, digest));
    }
    /// 稳定元数据未变时复用已验证哈希；需要读取时先按元数据预留预算。
    /// `Ok(None)` = 文件不存在；`Err(())` = 不可读 / 预算不足（绝不等于冲突）。
    fn hash(&self, path: &Path, budget: &mut EvidenceBudget) -> Result<Option<String>, ()> {
        let stamp = file_stamp(path);
        if let Some(stamp) = stamp {
            // Windows 尚无真实文件身份:同 len + mtime 不能证明未替换,
            // 必须重算内容哈希;Unix 才允许复用稳定身份缓存。
            if stamp.identity != 0 {
                if let Some(digest) = self.lookup(path, stamp) {
                    return Ok(Some(digest));
                }
            }
            if !budget.reserve(stamp.len) {
                return Err(());
            }
        }
        let bytes = match files::read_helper(path) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(None),
            Err(_) => return Err(()),
        };
        let digest = files::hash(&bytes);
        if let Some(stamp) = stamp.filter(|stamp| stamp.identity != 0) {
            self.store(path, stamp, digest.clone());
        }
        Ok(Some(digest))
    }
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    #[cfg(not(unix))]
    let identity = 0;
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        identity,
    })
}

fn entries_digest(entries: &[OwnedEntry]) -> String {
    let mut rows = entries
        .iter()
        .map(|entry| {
            serde_json::to_string(&serde_json::json!({
                "path": entry.path,
                "slot": entry.slot,
                "value": entry.value,
            }))
            .unwrap_or_default()
        })
        .collect::<Vec<_>>();
    rows.sort();
    files::hash(rows.join("\n").as_bytes())
}

/// 读取精确 `<target_id>.json` 清单并校验当前磁盘配置。
///
/// `installation_id` 只用于与调用方已绑定的 consent 对照：清单被重装替换时
/// 返回新安装的完整证据（Collector 会把它识别为变化），而不是扫描无关文件。
pub fn read_installation_evidence(
    kaya_home: &Path,
    target_id: &str,
    installation_id: &str,
    agent_id: &str,
    cache: &IntegrityCache,
    budget: &mut EvidenceBudget,
) -> EvidenceRead {
    let root = match files::normalized(kaya_home) {
        Ok(root) => root,
        Err(_) => return EvidenceRead::Unreadable,
    };
    let manifest_path = root
        .join("agent-observation")
        .join("installations")
        .join(format!("{target_id}.json"));
    let Some(manifest_len) = file_stamp(&manifest_path).map(|stamp| stamp.len) else {
        // 采集中的绑定看不到自己的清单：瞬时不可读，保持可重试 Checking。
        return EvidenceRead::Unreadable;
    };
    if !budget.reserve(manifest_len) {
        return EvidenceRead::Unreadable;
    }
    let manifest: Manifest = match files::read_json(&manifest_path) {
        Ok(Some(manifest)) => manifest,
        Ok(None) | Err(_) => return EvidenceRead::Unreadable,
    };
    if !schema_supported(manifest.schema)
        || manifest.consent.target_id != target_id
        || manifest.consent.agent_id != agent_id
    {
        return EvidenceRead::Conflict(None);
    }
    // pending 事务中 / 已禁用：绝不当作健康证据。
    if manifest.pending.is_some() || !manifest.enabled {
        return EvidenceRead::Unreadable;
    }
    let consent = &manifest.consent;
    let evidence = InstallationEvidence {
        target_id: consent.target_id.clone(),
        installation_id: consent.installation_id.clone(),
        agent_id: consent.agent_id.clone(),
        adapter_schema: consent.adapter_schema,
        contract_revision: consent.contract_revision,
        revision: consent.revision,
        entries_digest: entries_digest(&manifest.entries),
        artifact: manifest
            .artifact
            .as_ref()
            .map(|artifact| (artifact.path.clone(), artifact.sha256.clone())),
        helper_path: consent.helper_path.clone(),
        helper_sha256: consent.helper_sha256.clone(),
    };
    if manifest.conflict {
        return EvidenceRead::Conflict(Some(evidence));
    }
    for entry in &manifest.entries {
        let Some(len) = file_stamp(&entry.path).map(|stamp| stamp.len) else {
            // 配置文件缺失 = 真实安装内容缺失，fail closed；其他元数据错误
            // （权限 / 链接 / 非普通文件）按不可读处理。
            return if entry.path.exists() {
                EvidenceRead::Unreadable
            } else {
                EvidenceRead::Conflict(Some(evidence))
            };
        };
        // 空文件是写入中 / 瞬时清空：可重试，绝不升级为持久冲突。
        if len == 0 {
            return EvidenceRead::Unreadable;
        }
        if !budget.reserve(len) {
            return EvidenceRead::Unreadable;
        }
        let bytes = match files::read(&entry.path) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return EvidenceRead::Conflict(Some(evidence)),
            Err(_) => return EvidenceRead::Unreadable,
        };
        if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
            return EvidenceRead::Unreadable;
        }
        let document = match configuration::parse(&entry.path, Some(&bytes)) {
            Ok(document) => document,
            // 写入中 / 瞬时损坏：可重试，不制造持久冲突。
            Err(_) => return EvidenceRead::Unreadable,
        };
        if !configuration::contains(&document, entry) {
            return EvidenceRead::Conflict(Some(evidence));
        }
    }
    if let Some((path, sha256)) = &evidence.artifact {
        match cache.hash(path, budget) {
            Ok(Some(actual)) if actual == *sha256 => {}
            Ok(Some(_)) => return EvidenceRead::Conflict(Some(evidence)),
            Ok(None) => return EvidenceRead::Conflict(Some(evidence)),
            Err(()) => return EvidenceRead::Unreadable,
        }
    }
    match cache.hash(&evidence.helper_path, budget) {
        Ok(Some(actual)) if actual == evidence.helper_sha256 => {}
        Ok(Some(_)) => return EvidenceRead::Conflict(Some(evidence)),
        Ok(None) => return EvidenceRead::Conflict(Some(evidence)),
        Err(()) => return EvidenceRead::Unreadable,
    }
    // 清单里的 installation 已被替换也是「证据变化」，交给 Collector 比较；
    // 空 id 只是调用方错误，按不可读处理。
    if installation_id.is_empty() {
        return EvidenceRead::Unreadable;
    }
    EvidenceRead::Intact(evidence)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget() -> EvidenceBudget {
        EvidenceBudget::new(EVIDENCE_BUDGET_BYTES)
    }

    /// Windows 上 `File::open` 得到只读句柄,`set_modified` 需要写属性访问权
    /// (OS error 5 / PermissionDenied);显式以写方式打开再设置时间。Unix 可复用
    /// 「同长度同 mtime + inode」缓存;无真实身份的 Windows 仍逐次重算哈希。
    fn set_modified(path: &Path, time: SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn integrity_cache_reuses_only_stable_file_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("helper");
        std::fs::write(&path, b"aaaa").unwrap();
        let original = std::fs::metadata(&path).unwrap().modified().unwrap();
        let cache = IntegrityCache::new();
        let mut budget = budget();
        let first = cache.hash(&path, &mut budget).unwrap().unwrap();
        assert_eq!(first, files::hash(b"aaaa"));
        #[cfg(unix)]
        {
            assert_eq!(cache.len(), 1);
            // 同长度、同 mtime 的内容变化：稳定元数据未变，按设计复用缓存。
            std::fs::write(&path, b"bbbb").unwrap();
            set_modified(&path, original);
            assert_eq!(cache.hash(&path, &mut budget).unwrap().unwrap(), first);
            // 元数据变化后才重新读取真实内容。
            set_modified(&path, original + std::time::Duration::from_secs(5));
            let updated = cache.hash(&path, &mut budget).unwrap().unwrap();
            assert_ne!(updated, first);
            assert_eq!(updated, files::hash(b"bbbb"));
        }
        #[cfg(not(unix))]
        {
            assert_eq!(cache.len(), 0);
            // Windows 尚无真实文件身份(identity=0):同长度同 mtime 覆盖也必须立即重算。
            std::fs::write(&path, b"bbbb").unwrap();
            set_modified(&path, original);
            let recomputed = cache.hash(&path, &mut budget).unwrap().unwrap();
            assert_ne!(recomputed, first);
            assert_eq!(recomputed, files::hash(b"bbbb"));
            assert_eq!(cache.len(), 0);
        }
        assert!(matches!(
            cache.hash(&temp.path().join("missing"), &mut budget),
            Ok(None)
        ));
    }

    /// 预算必须在读取前按元数据判定；超额是 Unreadable，不是 Conflict。
    #[test]
    fn budget_exhaustion_is_unreadable_and_never_reads() {
        let temp = tempfile::tempdir().unwrap();
        let helper = temp.path().join("helper");
        std::fs::write(&helper, vec![0u8; 4096]).unwrap();
        let cache = IntegrityCache::new();
        let mut budget = EvidenceBudget::new(0);
        assert!(cache.hash(&helper, &mut budget).is_err());
        assert_eq!(cache.len(), 0, "预算拒绝时不得读取或缓存");
        // 元数据存在但不符预算 → 不可读；缺文件仍区分 Ok(None)。
        assert!(matches!(
            cache.hash(&temp.path().join("missing"), &mut budget),
            Ok(None)
        ));
    }

    fn write_fixture(root: &Path) -> (ObservationConsent, PathBuf, PathBuf, IntegrityCache) {
        // 与读取方一致:证据读取先 canonicalize 根目录(Windows 上是 verbatim
        // 路径),夹具用同一种形式写盘,避免 8.3 短名 / 前缀形态差异掩盖真实
        // 读取路径。
        let root = std::fs::canonicalize(root).unwrap();
        let config = root.join("hooks.json");
        let value = serde_json::json!({"command": "kaya-agent-observer --event SessionStart"});
        std::fs::write(
            &config,
            serde_json::to_vec(&serde_json::json!({"kaya": {"observation": [value]}})).unwrap(),
        )
        .unwrap();
        let helper = root.join("helper");
        std::fs::write(&helper, b"kaya-agent-observer").unwrap();
        let consent = ObservationConsent {
            installation_id: "install".into(),
            target_id: "target".into(),
            agent_id: "codex".into(),
            agent_version: "0.166.0".into(),
            adapter_schema: ADAPTER_SCHEMA_V2,
            contract_revision: EVENT_CONTRACT_REVISION,
            revision: 1,
            helper_path: helper.clone(),
            helper_sha256: files::hash(&std::fs::read(&helper).unwrap()),
        };
        let installations = root.join("agent-observation/installations");
        std::fs::create_dir_all(&installations).unwrap();
        let manifest = installations.join("target.json");
        std::fs::write(
            &manifest,
            serde_json::to_vec(&serde_json::json!({
                "schema": 2,
                "config_path": config,
                "consent": consent,
                "enabled": true,
                "conflict": false,
                "entries": [{ "path": config, "slot": ["kaya", "observation"], "value": value }],
                "artifact": null,
                "pending": null
            }))
            .unwrap(),
        )
        .unwrap();
        // 权限位只是 Unix 夹具的卫生设置：这两个用例只消费文件内容，因此
        // Windows 上跳过而不整模块裁掉覆盖（Windows CI 编译的就是本文件）。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        (consent, config, helper, IntegrityCache::new())
    }

    /// 基线:完整夹具必须真正读出 `Intact` 证据,而不是一直早期 `Unreadable`。
    /// Windows 上没有 macOS 那套安装夹具覆盖这条读取路径,这条断言把
    /// 「夹具能否进入证据读取」与下面空 / 缺失 / 篡改分支分开。
    #[test]
    fn intact_fixture_reaches_authoritative_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let (_consent, _config, _helper, _cache) = write_fixture(temp.path());
        match read_installation_evidence(
            temp.path(),
            "target",
            "install",
            "codex",
            &IntegrityCache::new(),
            &mut budget(),
        ) {
            EvidenceRead::Intact(evidence) => {
                assert_eq!(evidence.target_id, "target");
                assert_eq!(evidence.installation_id, "install");
                assert_eq!(evidence.agent_id, "codex");
                assert!(!evidence.entries_digest.is_empty());
            }
            other => panic!("完整夹具必须读出 Intact 证据(而非早期 Unreadable): {other:?}"),
        }
    }

    #[test]
    fn empty_owned_config_is_unreadable_but_absent_file_is_conflict() {
        let temp = tempfile::tempdir().unwrap();
        let (_consent, config, _helper, cache) = write_fixture(temp.path());
        // 先证明夹具本身可读出完整证据,再让「空 / 缺失」分支落到真正的
        // 配置读取判定上(否则两种结果都可能被早期 Unreadable 吞掉)。
        assert!(
            matches!(
                read_installation_evidence(
                    temp.path(),
                    "target",
                    "install",
                    "codex",
                    &IntegrityCache::new(),
                    &mut budget()
                ),
                EvidenceRead::Intact(_)
            ),
            "前置:完整夹具必须是 Intact"
        );
        std::fs::write(&config, b"").unwrap();
        assert_eq!(
            read_installation_evidence(
                temp.path(),
                "target",
                "install",
                "codex",
                &cache,
                &mut budget()
            ),
            EvidenceRead::Unreadable,
            "空配置文件是瞬时不可读，不是持久冲突"
        );
        std::fs::write(&config, b"   \n").unwrap();
        assert_eq!(
            read_installation_evidence(
                temp.path(),
                "target",
                "install",
                "codex",
                &cache,
                &mut budget()
            ),
            EvidenceRead::Unreadable,
            "纯空白同样按空文件处理"
        );
        std::fs::remove_file(&config).unwrap();
        assert!(
            matches!(
                read_installation_evidence(
                    temp.path(),
                    "target",
                    "install",
                    "codex",
                    &cache,
                    &mut budget()
                ),
                EvidenceRead::Conflict(Some(_))
            ),
            "真正缺失的 owned 文件仍是失败关闭的冲突"
        );
    }

    #[test]
    fn conflict_still_carries_authoritative_manifest_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let (_consent, config, helper, cache) = write_fixture(temp.path());
        // 前置基线:篡改前必须读出 Intact,证明下面的 Conflict 来自哈希比对
        // 而不是早期读取失败。
        assert!(
            matches!(
                read_installation_evidence(
                    temp.path(),
                    "target",
                    "install",
                    "codex",
                    &IntegrityCache::new(),
                    &mut budget()
                ),
                EvidenceRead::Intact(_)
            ),
            "前置:篡改前的夹具必须是 Intact"
        );
        let mut bytes = std::fs::read(&helper).unwrap();
        bytes.extend_from_slice(b"-tampered");
        std::fs::write(&helper, bytes).unwrap();
        let read = read_installation_evidence(
            temp.path(),
            "target",
            "install",
            "codex",
            &cache,
            &mut budget(),
        );
        match read {
            EvidenceRead::Conflict(Some(evidence)) => {
                assert_eq!(evidence.revision, 1);
                assert!(!evidence.entries_digest.is_empty());
            }
            other => panic!("helper 哈希不符必须携带权威证据冲突: {other:?}"),
        }
        // 配置文件缺失同样携带证据。
        std::fs::remove_file(&config).unwrap();
        assert!(matches!(
            read_installation_evidence(
                temp.path(),
                "target",
                "install",
                "codex",
                &cache,
                &mut budget()
            ),
            EvidenceRead::Conflict(Some(_))
        ));
    }
}
