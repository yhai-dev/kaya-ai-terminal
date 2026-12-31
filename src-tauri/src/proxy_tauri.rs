use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use kaya_core::net::proxy::{
    current_resolved, install, install_loading, AppProxyConfig, ProxyProtocol, ResolvedProxyConfig,
    ADVANCED_PROXY_PROTOCOLS,
};
use kaya_core::net::proxy_io::{
    load_proxy_config_at, load_proxy_config_with_compat_at, proxy_config_path, save_proxy_config_at,
};
use kaya_core::net::proxy_reqwest::{build_reqwest12_with, build_reqwest13_with};
use tauri::State;

use crate::auth_region::Region;
use crate::auth_tauri::AuthState;
use crate::secret_tauri::{
    secret_delete_sync, secret_get_sync, secret_set_sync, PROXY_HTTPS_PASSWORD_KEY,
    PROXY_HTTP_PASSWORD_KEY, PROXY_PASSWORD_KEY, PROXY_SOCKS5_PASSWORD_KEY,
};

/// 同进程内完整保存事务串行化，避免读写旧密码与回滚交错。
static PROXY_SAVE_LOCK: parking_lot::Mutex<()> = parking_lot::const_mutex(());

/// 设置页读取密码存在性的锁等待上限：写 keychain 的命令可能卡在系统 ACL
/// 提示期间一直持 `SECRET_BLOB_LOCK`，不能让它把设置页困在「正在读取」。
/// 超时按「未知」返回（保存时由 Rust 再判定）。
const PASSWORD_PRESENCE_TIMEOUT: Duration = Duration::from_secs(2);

/// 最多一个底层 Keychain 读取在途。超时只丢弃结果,不重复创建卡死线程;
/// 工作线程不持代理文件锁/保存锁,显式关闭代理仍可完成。
#[derive(Default)]
struct SecretReadFlight(Arc<AtomicBool>);
static PASSWORD_READ: LazyLock<SecretReadFlight> = LazyLock::new(SecretReadFlight::default);

impl SecretReadFlight {
    fn run<T: Send + 'static>(
        &self,
        timeout: Duration,
        action: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, String> {
        if timeout.is_zero() {
            return Err("proxy credential read timed out".into());
        }
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "proxy credential read already in progress".to_string())?;
        let busy = self.0.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            struct Release(Arc<AtomicBool>);
            impl Drop for Release {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _release = Release(busy);
            let _ = tx.send(action());
        });
        rx.recv_timeout(timeout)
            .map_err(|_| "proxy credential read timed out".to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CredentialSlot {
    Legacy,
    Http,
    Https,
    Socks5,
}

fn advanced_slot(protocol: ProxyProtocol) -> CredentialSlot {
    match protocol {
        ProxyProtocol::Http => CredentialSlot::Http,
        ProxyProtocol::Https => CredentialSlot::Https,
        ProxyProtocol::Socks5 => CredentialSlot::Socks5,
    }
}

fn credential_key(slot: CredentialSlot) -> &'static str {
    match slot {
        CredentialSlot::Legacy => PROXY_PASSWORD_KEY,
        CredentialSlot::Http => PROXY_HTTP_PASSWORD_KEY,
        CredentialSlot::Https => PROXY_HTTPS_PASSWORD_KEY,
        CredentialSlot::Socks5 => PROXY_SOCKS5_PASSWORD_KEY,
    }
}

fn required_credential_slots(config: &AppProxyConfig) -> Vec<CredentialSlot> {
    if !config.enabled {
        return Vec::new();
    }
    if !config.per_protocol {
        return config
            .auth_enabled
            .then_some(CredentialSlot::Legacy)
            .into_iter()
            .collect();
    }
    ADVANCED_PROXY_PROTOCOLS
        .into_iter()
        .filter(|protocol| {
            let endpoint = config.endpoint(*protocol);
            endpoint.enabled && endpoint.auth_enabled
        })
        .map(advanced_slot)
        .collect()
}

/// 设置页只读取当前模式可能用到的凭据槽位,避免每次开页都触发无关
/// Keychain 读取;高级模式不读遗留单端点槽位。
fn presence_slots(config: &AppProxyConfig) -> Vec<CredentialSlot> {
    if !config.per_protocol {
        return vec![CredentialSlot::Legacy];
    }
    ADVANCED_PROXY_PROTOCOLS
        .into_iter()
        .filter(|protocol| config.endpoint(*protocol).auth_enabled)
        .map(advanced_slot)
        .collect()
}

/// 标记既是崩溃保护也是快照版本。密码修改前落pending;整笔成功或确认
/// 回滚后再落新版本。文件无密码;损坏/读失败一律fail-closed。
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialCommit {
    revision: String,
    pending: bool,
}

fn credential_path(path: &Path) -> PathBuf {
    path.with_extension("pending.json")
}

fn credential_stamp(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(credential_path(path)) {
        Ok(value) => {
            serde_json::from_str::<CredentialCommit>(&value)
                .map_err(|_| "proxy credential commit invalid".to_string())?;
            Ok(Some(value))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("proxy credential commit unreadable".into()),
    }
}

/// 版本只覆盖公开配置与不含密码的事务标记,不派生secret或secret hash。
fn snapshot_revision(config: &AppProxyConfig, stamp: Option<&str>) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(&(config, stamp))
        .map_err(|_| "proxy configuration revision invalid".to_string())?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

struct PersistedProxySnapshot {
    config: AppProxyConfig,
    revision: String,
    pending: bool,
    /// 兼容加载时被忽略的非法 legacy bypass 条目数(零内容:只带数量)。
    ///
    /// 旧版本可能把 URL / 端口 / 路径 / 下划线 / 非 ASCII 等形态写进
    /// bypass;运行态逐条忽略、保留合法条目(见 `AppProxyConfig::runtime_compat`)。
    /// 用户显式保存后按过滤后的列表整写,计数归零。
    legacy_bypass_ignored: usize,
}

impl PersistedProxySnapshot {
    fn new(config: AppProxyConfig, stamp: Option<&str>) -> Result<Self, String> {
        let pending = stamp
            .map(serde_json::from_str::<CredentialCommit>)
            .transpose()
            .map_err(|_| "proxy credential commit invalid".to_string())?
            .is_some_and(|commit| commit.pending);
        let revision = snapshot_revision(&config, stamp)?;
        Ok(Self {
            config,
            revision,
            pending,
            legacy_bypass_ignored: 0,
        })
    }
}

/// 调用方持proxy.lock,将config与marker作为同一来源快照读取。
fn load_persisted_snapshot_at(path: &Path) -> Result<PersistedProxySnapshot, String> {
    let (config, compat) = load_proxy_config_with_compat_at(path)?;
    let mut snapshot = PersistedProxySnapshot::new(config, credential_stamp(path)?.as_deref())?;
    snapshot.legacy_bypass_ignored = compat.ignored;
    Ok(snapshot)
}

fn write_credential_commit(path: &Path, pending: bool) -> Result<(), String> {
    let bytes = serde_json::to_vec(&CredentialCommit {
        revision: uuid::Uuid::new_v4().to_string(),
        pending,
    })
    .map_err(|_| "proxy credential commit invalid".to_string())?;
    kaya_core::net::proxy_io::write_proxy_atomic_0600(&credential_path(path), &bytes)
        .map_err(|_| "proxy credential commit write failed".to_string())
}

fn proxy_lock_path(home: &Path) -> PathBuf {
    home.join(".kaya").join("proxy.lock")
}

/// 启动等待跨进程保存锁的上限：正常保存远快于此；另一进程卡在 ACL
/// 弹窗时超时转为 Unavailable（fail-closed），而不是挂住整个 setup。
const BOOTSTRAP_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// 全 variant 共享 proxy.json 的跨进程写锁；不用于防恶意写入。
struct ProxyFileLock {
    inner: fd_lock::RwLock<File>,
}

impl ProxyFileLock {
    fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            kaya_core::data_root::create_dir_all_0700(parent)?;
        }
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(path)
            .map_err(|error| format!("open proxy lock {} failed: {error}", path.display()))?;
        Ok(Self {
            inner: fd_lock::RwLock::new(file),
        })
    }

    #[cfg(test)]
    fn write(&mut self) -> Result<fd_lock::RwLockWriteGuard<'_, File>, String> {
        self.inner
            .write()
            .map_err(|error| format!("acquire proxy lock failed: {error}"))
    }

    fn try_write(&mut self) -> std::io::Result<fd_lock::RwLockWriteGuard<'_, File>> {
        self.inner.try_write()
    }

    /// 启动路径专用：有限等待，避免另一进程卡在 keychain ACL 弹窗时把
    /// setup 线程无限挂住。超时按 fail-closed 处理，用户仍可在 Settings 修复。
    /// 锁 guard 只活在 `action` 内，不跨调用返回（guard 借用 lock，无法
    /// 与 lock 一起从循环里取出）。
    fn with_write_deadline<T>(
        path: &Path,
        timeout: Duration,
        action: impl FnOnce(&fd_lock::RwLockWriteGuard<'_, File>) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut lock = Self::open(path)?;
        let deadline = Instant::now() + timeout;
        loop {
            match lock.try_write() {
                Ok(guard) => return action(&guard),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(format!("acquire proxy lock failed: {error}")),
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "acquire proxy lock timed out after {}ms",
                    timeout.as_millis()
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdvancedProxyPasswordUpdates {
    pub http: Option<String>,
    pub https: Option<String>,
    pub socks5: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct AdvancedProxyPasswordPresence {
    pub http: Option<bool>,
    pub https: Option<bool>,
    pub socks5: Option<bool>,
}

/// 不派生 Debug / Serialize：密码只能经命令输入进入 Rust，不得回显或落日志。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxySetArgs {
    pub config: AppProxyConfig,
    pub password: Option<String>,
    #[serde(default)]
    pub clear_password: bool,
    #[serde(default)]
    pub expected_revision: Option<String>,
    #[serde(default)]
    pub strict_expected_revision: bool,
    #[serde(default)]
    pub advanced_passwords: AdvancedProxyPasswordUpdates,
    #[serde(default)]
    pub clear_advanced_passwords: Vec<ProxyProtocol>,
}

trait ProxyStorage {
    fn snapshot(&mut self) -> Result<PersistedProxySnapshot, String>;
    fn set_credentials_pending(&mut self, pending: bool) -> Result<(), String>;
    fn load_password(&mut self, slot: CredentialSlot) -> Result<Option<String>, String>;
    fn set_password(&mut self, slot: CredentialSlot, value: &str) -> Result<(), String>;
    fn delete_password(&mut self, slot: CredentialSlot) -> Result<(), String>;
    fn save_config(&mut self, config: &AppProxyConfig) -> Result<(), String>;
}

struct SystemProxyStorage {
    path: PathBuf,
    region: Region,
    staging: bool,
}

impl ProxyStorage for SystemProxyStorage {
    fn snapshot(&mut self) -> Result<PersistedProxySnapshot, String> {
        load_persisted_snapshot_at(&self.path)
    }
    fn set_credentials_pending(&mut self, pending: bool) -> Result<(), String> {
        write_credential_commit(&self.path, pending)
    }

    fn load_password(&mut self, slot: CredentialSlot) -> Result<Option<String>, String> {
        let (region, staging) = (self.region, self.staging);
        let key = credential_key(slot);
        PASSWORD_READ.run(PASSWORD_PRESENCE_TIMEOUT, move || {
            secret_get_sync(region, staging, key)
        })?
    }

    fn set_password(&mut self, slot: CredentialSlot, value: &str) -> Result<(), String> {
        secret_set_sync(self.region, self.staging, credential_key(slot), value)
    }

    fn delete_password(&mut self, slot: CredentialSlot) -> Result<(), String> {
        secret_delete_sync(self.region, self.staging, credential_key(slot))
    }

    fn save_config(&mut self, config: &AppProxyConfig) -> Result<(), String> {
        save_proxy_config_at(&self.path, config)
    }
}

enum PasswordChange {
    Keep,
    Set(String),
    Delete,
}

fn restore_password(
    storage: &mut dyn ProxyStorage,
    slot: CredentialSlot,
    old_password: Option<&str>,
) -> Result<(), String> {
    match old_password {
        Some(value) => storage.set_password(slot, value),
        None => storage.delete_password(slot),
    }
}

fn rollback_password_error(
    storage: &mut dyn ProxyStorage,
    old_passwords: &BTreeMap<CredentialSlot, Option<String>>,
    attempted: &[CredentialSlot],
    operation_error: String,
    was_pending: bool,
) -> String {
    let mut combined = operation_error;
    let mut rollback_failed = false;
    for slot in attempted.iter().rev() {
        let old = old_passwords.get(slot).and_then(|value| value.as_deref());
        if let Err(rollback_error) = restore_password(storage, *slot, old) {
            rollback_failed = true;
            combined = format!("{combined}; proxy password rollback failed: {rollback_error}");
        }
    }
    // 回滚失败可能留下旧端点与新密码，必须保持 pending，禁止重启后错投凭据。
    match storage.set_credentials_pending(was_pending || rollback_failed) {
        Ok(()) => combined,
        Err(_) => format!("{combined}; proxy credential commit recovery failed"),
    }
}

#[cfg(test)]
fn save_with(
    storage: &mut dyn ProxyStorage,
    args: ProxySetArgs,
) -> Result<ProxyConfigSnapshot, String> {
    let _save_guard = PROXY_SAVE_LOCK.lock();
    save_with_process_lock(storage, args)
}

fn save_with_file_lock(
    storage: &mut dyn ProxyStorage,
    args: ProxySetArgs,
    lock_path: &Path,
) -> Result<ProxyConfigSnapshot, String> {
    let _save_guard = PROXY_SAVE_LOCK.lock();
    ProxyFileLock::with_write_deadline(lock_path, BOOTSTRAP_LOCK_TIMEOUT, |_| {
        save_with_process_lock(storage, args)
    })
}

fn save_with_process_lock(
    storage: &mut dyn ProxyStorage,
    args: ProxySetArgs,
) -> Result<ProxyConfigSnapshot, String> {
    let ProxySetArgs {
        config,
        password,
        clear_password,
        expected_revision,
        strict_expected_revision,
        advanced_passwords,
        clear_advanced_passwords,
    } = args;
    let legacy_change = match (password, clear_password) {
        (Some(_), true) => {
            return Err("proxy password update and clear_password are ambiguous".into());
        }
        (Some(value), false) => PasswordChange::Set(value),
        (None, true) => PasswordChange::Delete,
        (None, false) => PasswordChange::Keep,
    };
    let AdvancedProxyPasswordUpdates {
        http,
        https,
        socks5,
    } = advanced_passwords;
    let mut changes = BTreeMap::from([(CredentialSlot::Legacy, legacy_change)]);
    for (protocol, password) in [
        (ProxyProtocol::Http, http),
        (ProxyProtocol::Https, https),
        (ProxyProtocol::Socks5, socks5),
    ] {
        let clear = clear_advanced_passwords.contains(&protocol);
        let change = match (password, clear) {
            (Some(_), true) => {
                return Err("advanced proxy password update and clear are ambiguous".into());
            }
            (Some(value), false) => PasswordChange::Set(value),
            (None, true) => PasswordChange::Delete,
            (None, false) => PasswordChange::Keep,
        };
        changes.insert(advanced_slot(protocol), change);
    }
    if config.per_protocol && !matches!(changes[&CredentialSlot::Legacy], PasswordChange::Keep) {
        return Err("legacy proxy credentials cannot change in per-protocol mode".into());
    }
    if !config.per_protocol
        && ADVANCED_PROXY_PROTOCOLS
            .into_iter()
            .any(|protocol| !matches!(changes[&advanced_slot(protocol)], PasswordChange::Keep))
    {
        return Err("advanced proxy credentials require per-protocol mode".into());
    }

    let required = required_credential_slots(&config);
    let required_keep = required
        .iter()
        .any(|slot| matches!(changes[slot], PasswordChange::Keep));
    let persisted = match storage.snapshot() {
        Ok(snapshot) => Some(snapshot),
        // 元数据坏/缺时,显式密码或清除可以重建绑定;无需凭据的关闭/
        // 未认证Keep也可修复,但先保留pending,不能授权未来认证复用。
        // strict_expected_revision 严格 CAS 模式禁止在来源不可确认时覆盖落盘。
        Err(_) if !required_keep && !strict_expected_revision => None,
        Err(error) => return Err(error),
    };
    let was_pending = persisted.as_ref().is_none_or(|snapshot| snapshot.pending);
    let source_matches = persisted.as_ref().is_some_and(|snapshot| {
        !snapshot.revision.is_empty()
            && expected_revision.as_deref() == Some(snapshot.revision.as_str())
    });
    if strict_expected_revision && (was_pending || !source_matches) {
        return Err("proxy_revision_mismatch".into());
    }
    if was_pending && required_keep {
        return Err(
            "proxy credential update interrupted: enter password again or disable proxy".into(),
        );
    }

    // 来源版本在同一文件锁内、Keychain读取之前验证。旧/缺版本不能把
    // 另一实例或部分提交的新密码重新绑定到旧草稿,同配置换密码也会换版本。
    if required_keep && !source_matches {
        return Err("proxy_credential_revision_mismatch".into());
    }
    let source_uncertain = was_pending || !source_matches;
    let has_explicit_change = changes
        .values()
        .any(|change| !matches!(change, PasswordChange::Keep));
    if source_uncertain && !required_keep && has_explicit_change {
        // 显式变更可修复来源；清除所有模式的其它 Keep，避免未来复用不确定密码。
        for (slot, change) in &mut changes {
            if !required.contains(slot) && matches!(change, PasswordChange::Keep) {
                *change = PasswordChange::Delete;
            }
        }
    }
    let uncertain_keep = source_uncertain
        && changes
            .values()
            .any(|change| matches!(change, PasswordChange::Keep));

    // 活跃端点的 Keep 需要旧密码构造 candidate；所有 Set/Delete 都需要旧值回滚。
    // 非活跃端点的 Keep 不读 keychain，关闭代理不被 keychain 故障卡住。
    let mutated: Vec<CredentialSlot> = changes
        .iter()
        .filter(|(_, change)| !matches!(change, PasswordChange::Keep))
        .map(|(slot, _)| *slot)
        .collect();
    let old_slots: BTreeSet<CredentialSlot> = mutated
        .iter()
        .copied()
        .chain(required.iter().copied())
        .collect();
    let mut old_passwords = BTreeMap::new();
    for slot in old_slots {
        old_passwords.insert(slot, storage.load_password(slot)?);
    }
    let candidate_password = |slot: CredentialSlot| match &changes[&slot] {
        PasswordChange::Keep => old_passwords.get(&slot).cloned().flatten(),
        PasswordChange::Set(value) => Some(value.clone()),
        PasswordChange::Delete => None,
    };
    let advanced_passwords = ADVANCED_PROXY_PROTOCOLS
        .into_iter()
        .filter_map(|protocol| {
            candidate_password(advanced_slot(protocol)).map(|password| (protocol, password))
        })
        .collect();
    let candidate = ResolvedProxyConfig::new_with_passwords(
        config,
        candidate_password(CredentialSlot::Legacy),
        advanced_passwords,
    )?;

    // 预检只读取 candidate，绝不临时 install；其他请求看不到部分状态。
    build_reqwest12_with(&candidate, reqwest::Client::builder())
        .map_err(|error| format!("proxy reqwest 0.12 preflight failed: {error}"))?;
    build_reqwest13_with(&candidate, reqwest_13::Client::builder())
        .map_err(|error| format!("proxy reqwest 0.13 preflight failed: {error}"))?;

    if !mutated.is_empty() || uncertain_keep {
        // stale来源仍可关闭,但必须先落pending;崩溃后也不能让未来enable
        // 把另一实例密码当成旧端点的可复用凭据。
        storage.set_credentials_pending(true)?;
    }
    let mut attempted = Vec::new();
    for slot in &mutated {
        // 先记录再写入：Keychain 可能已部分生效后报错，当前槽位也必须回滚。
        attempted.push(*slot);
        let result = match &changes[slot] {
            PasswordChange::Keep => unreachable!("mutated excludes Keep"),
            PasswordChange::Set(value) => storage.set_password(*slot, value),
            PasswordChange::Delete => storage.delete_password(*slot),
        };
        if let Err(error) = result {
            return Err(rollback_password_error(
                storage,
                &old_passwords,
                &attempted,
                error,
                was_pending,
            ));
        }
    }

    if let Err(save_error) = storage.save_config(candidate.config()) {
        if mutated.is_empty() {
            return Err(save_error);
        }
        return Err(rollback_password_error(
            storage,
            &old_passwords,
            &mutated,
            save_error,
            // 原子rename后目录fsync仍可能报错;无法确认盘上端点是旧是新。
            // 即使密码回滚成功也保留pending,避免新端点配回滚后的旧密码。
            true,
        ));
    }

    // final marker的rename也可能已生效后才fsync报错;磁盘/Keychain可能
    // 已提交而本进程仍旧Ready,必须阻断后续新请求,不能继续发布旧快照。
    let committed = storage
        .set_credentials_pending(uncertain_keep)
        .and_then(|()| storage.snapshot());
    let committed = match committed {
        Ok(snapshot)
            if snapshot.config == *candidate.config() && snapshot.pending == uncertain_keep =>
        {
            snapshot
        }
        Ok(_) => {
            kaya_core::net::proxy::install_unavailable(
                "proxy configuration commit uncertain".into(),
            );
            return Err("proxy configuration commit uncertain".into());
        }
        Err(error) => {
            kaya_core::net::proxy::install_unavailable("proxy credential commit uncertain".into());
            return Err(error);
        }
    };
    let presence = |slot: CredentialSlot| {
        old_passwords
            .contains_key(&slot)
            .then(|| match &changes[&slot] {
                PasswordChange::Keep => old_passwords[&slot].is_some(),
                PasswordChange::Set(_) => true,
                PasswordChange::Delete => false,
            })
    };
    let public = ProxyConfigSnapshot {
        config: candidate.config().clone(),
        has_password: presence(CredentialSlot::Legacy),
        advanced_has_password: AdvancedProxyPasswordPresence {
            http: presence(CredentialSlot::Http),
            https: presence(CredentialSlot::Https),
            socks5: presence(CredentialSlot::Socks5),
        },
        unavailable: None,
        revision: committed.revision.clone(),
        needs_apply: false,
        // 刚落盘的是严格校验过的配置(非法条目在保存期就被拒)→ 计数归零。
        legacy_bypass_ignored: 0,
    };
    install(candidate.with_source_revision(committed.revision));
    Ok(public)
}

/// Get/Set共用的脱敏快照。config/revision来自同一持久化来源,不含密码
/// 或secret hash;needs_apply与同一Ready快照中的source_revision比较。
/// has_password / advanced_has_password 只暴露存在性,None表示读取失败或保存无需读取凭据。
/// unavailable保留真实加载/运行态错误;来源不可确认时保留可修复草稿与
/// 空revision,认证Keep必拒,用户仍可显式重填密码或关闭代理。
#[derive(Debug, serde::Serialize)]
pub struct ProxyConfigSnapshot {
    pub config: AppProxyConfig,
    pub has_password: Option<bool>,
    pub advanced_has_password: AdvancedProxyPasswordPresence,
    pub unavailable: Option<String>,
    pub revision: String,
    pub needs_apply: bool,
    /// 兼容加载时被忽略的非法 legacy bypass 条目数。
    ///
    /// **零内容**:只有数量,绝不携带原始条目 / 主机名(内网主机名本身敏感)。
    /// 非零表示旧配置里的这些直连例外无法识别,已回到代理路径;用户显式
    /// 保存后按过滤后的列表整写,计数归零。
    pub legacy_bypass_ignored: usize,
}

/// 设置始终显示同一持久化来源快照;Ready可能来自另一版本,不能把
/// 旧runtime配置与新Keychain密码位拼接后当成“已应用”。
fn settings_snapshot(
    persisted: Result<PersistedProxySnapshot, String>,
    runtime: Result<ResolvedProxyConfig, String>,
    has_password: Option<bool>,
    advanced_has_password: AdvancedProxyPasswordPresence,
) -> ProxyConfigSnapshot {
    match persisted {
        Ok(persisted) => {
            let needs_apply = !runtime.as_ref().is_ok_and(|ready| {
                ready.config() == &persisted.config
                    && ready.source_revision() == Some(persisted.revision.as_str())
            });
            ProxyConfigSnapshot {
                config: persisted.config,
                has_password,
                advanced_has_password: advanced_has_password.clone(),
                unavailable: runtime.err(),
                revision: persisted.revision,
                needs_apply,
                legacy_bypass_ignored: persisted.legacy_bypass_ignored,
            }
        }
        Err(error) => ProxyConfigSnapshot {
            config: runtime
                .as_ref()
                .map(|ready| ready.config().clone())
                .unwrap_or_default(),
            has_password,
            advanced_has_password,
            unavailable: Some(error),
            // 来源不可读 → 无从得知被忽略了多少条(不猜)。
            legacy_bypass_ignored: 0,
            // 无法确认来源的草稿只允许显式密码/关闭修复;认证Keep会被拒绝。
            revision: String::new(),
            needs_apply: true,
        },
    }
}

#[tauri::command]
pub async fn proxy_config_get(state: State<'_, AuthState>) -> Result<ProxyConfigSnapshot, String> {
    let home = kaya_core::pty::env::get_home_dir()
        .ok_or_else(|| "cannot resolve home directory for proxy configuration".to_string())?;
    let path = proxy_config_path(&home);
    let region = state.region();
    let staging = state.staging.load(Ordering::Relaxed);
    tokio::task::spawn_blocking(move || {
        let deadline = Instant::now() + PASSWORD_PRESENCE_TIMEOUT;
        let persisted = ProxyFileLock::with_write_deadline(
            &proxy_lock_path(&home),
            PASSWORD_PRESENCE_TIMEOUT,
            |_| load_persisted_snapshot_at(&path),
        );
        let runtime = current_resolved();
        // Keychain有界读取不持代理文件锁;只读取当前配置可能用到的槽位,
        // 元数据不可读时保守读取全部。这里只返回存在性,真正复用密码
        // 始终由保存事务持锁校验来源版本,不会授权旧草稿读取新密码。
        let slots = match &persisted {
            Ok(snapshot) => presence_slots(&snapshot.config),
            Err(_) => vec![
                CredentialSlot::Legacy,
                CredentialSlot::Http,
                CredentialSlot::Https,
                CredentialSlot::Socks5,
            ],
        };
        let passwords = PASSWORD_READ
            .run(
                deadline.saturating_duration_since(Instant::now()),
                move || {
                    let mut values = BTreeMap::new();
                    for slot in slots {
                        values.insert(
                            slot,
                            secret_get_sync(region, staging, credential_key(slot))?,
                        );
                    }
                    Ok::<_, String>(values)
                },
            )
            .ok()
            .and_then(Result::ok);
        let (has_password, advanced_has_password) = match passwords {
            Some(values) => (
                values.get(&CredentialSlot::Legacy).map(Option::is_some),
                AdvancedProxyPasswordPresence {
                    http: values.get(&CredentialSlot::Http).map(Option::is_some),
                    https: values.get(&CredentialSlot::Https).map(Option::is_some),
                    socks5: values.get(&CredentialSlot::Socks5).map(Option::is_some),
                },
            ),
            None => (None, AdvancedProxyPasswordPresence::default()),
        };
        Ok(settings_snapshot(
            persisted,
            runtime,
            has_password,
            advanced_has_password,
        ))
    })
    .await
    .map_err(|error| format!("proxy config get join: {error}"))?
}

#[tauri::command]
pub async fn proxy_config_set(
    state: State<'_, AuthState>,
    args: ProxySetArgs,
) -> Result<ProxyConfigSnapshot, String> {
    let home = kaya_core::pty::env::get_home_dir()
        .ok_or_else(|| "cannot resolve home directory for proxy configuration".to_string())?;
    let region = state.region();
    let staging = state.staging.load(Ordering::Relaxed);
    tokio::task::spawn_blocking(move || {
        let mut storage = SystemProxyStorage {
            path: proxy_config_path(&home),
            region,
            staging,
        };
        save_with_file_lock(&mut storage, args, &proxy_lock_path(&home))
    })
    .await
    .map_err(|error| format!("proxy config set join: {error}"))?
}

/// 启动整个读取有界(含OS Keychain调用),Loading期间所有出口fail-closed。
/// disabled同步就绪;认证读取最多等待5s。超时的底层线程只送一次结果,
/// 从不发布运行态,也不持代理文件锁;用户关闭后迟到结果不能复活旧配置。
///
/// 返回被忽略的非法 legacy bypass 条目数(零内容,只带数量):旧盘含非法
/// 条目时逐条忽略、保留合法条目,不整体拒绝(整体拒绝会让运行态
/// Unavailable,除显式 direct_scopes 外的所有出口一起断网)。
pub fn bootstrap(home: &Path, region: Region, staging: bool) -> usize {
    let ignored = bootstrap_at(home, BOOTSTRAP_LOCK_TIMEOUT, move |slot, remaining| {
        let key = credential_key(slot);
        PASSWORD_READ.run(remaining, move || secret_get_sync(region, staging, key))?
    });
    if ignored > 0 {
        // 只记数量:内网主机名本身敏感,日志里不出现任何原始条目。
        kaya_core::app_log::io::append_line_blocking(
            "proxy",
            "warn",
            serde_json::json!({
                "event": "proxy.legacy_bypass_ignored",
                "ignored": ignored,
            }),
        );
    }
    ignored
}

fn bootstrap_at(
    home: &Path,
    timeout: Duration,
    mut load_password: impl FnMut(CredentialSlot, Duration) -> Result<Option<String>, String>,
) -> usize {
    install_loading();
    let expected = kaya_core::net::proxy::generation();
    let path = proxy_config_path(home);
    let lock_path = proxy_lock_path(home);
    let deadline = Instant::now() + timeout;
    let mut direct_scopes = Vec::new();
    let mut legacy_bypass_ignored = 0usize;
    let result = (|| {
        // config/commit只在文件锁内读;等待Keychain时释放所有代理锁。
        let (config, legacy_bypass, stamp) =
            ProxyFileLock::with_write_deadline(&lock_path, timeout, |_| {
                let (config, legacy_bypass) = load_proxy_config_with_compat_at(&path)?;
                let stamp = credential_stamp(&path).or_else(|error| {
                    if !required_credential_slots(&config).is_empty() {
                        Err(error)
                    } else {
                        Ok(None)
                    }
                })?;
                Ok((config, legacy_bypass, stamp))
            })?;
        legacy_bypass_ignored = legacy_bypass.ignored;
        config.validate()?;
        direct_scopes = config.direct_scopes.clone();
        let resolved = (|| {
            let required = required_credential_slots(&config);
            if !required.is_empty() {
                let pending = stamp
                    .as_ref()
                    .map(|value| {
                        serde_json::from_str::<CredentialCommit>(value).map(|commit| commit.pending)
                    })
                    .transpose()
                    .map_err(|_| "proxy credential commit invalid".to_string())?
                    .unwrap_or(false);
                if pending {
                    return Err("proxy credential update interrupted".into());
                }
            }
            let mut legacy_password = None;
            let mut advanced_passwords = BTreeMap::new();
            for slot in required {
                let password =
                    load_password(slot, deadline.saturating_duration_since(Instant::now()))?;
                match slot {
                    CredentialSlot::Legacy => legacy_password = password,
                    CredentialSlot::Http => {
                        advanced_passwords
                            .insert(ProxyProtocol::Http, password.unwrap_or_default());
                    }
                    CredentialSlot::Https => {
                        advanced_passwords
                            .insert(ProxyProtocol::Https, password.unwrap_or_default());
                    }
                    CredentialSlot::Socks5 => {
                        advanced_passwords
                            .insert(ProxyProtocol::Socks5, password.unwrap_or_default());
                    }
                }
            }
            ResolvedProxyConfig::new_with_passwords(
                config.clone(),
                legacy_password,
                advanced_passwords,
            )
        })();
        let verified = ProxyFileLock::with_write_deadline(
            &lock_path,
            deadline.saturating_duration_since(Instant::now()),
            |_| {
                // 包括同值覆盖:每次提交revision都会改变。跨进程保存后不得拼接旧快照。
                if load_proxy_config_at(&path)? != config
                    || credential_stamp(&path).or_else(|error| {
                        if !required_credential_slots(&config).is_empty() {
                            Err(error)
                        } else {
                            Ok(None)
                        }
                    })? != stamp
                {
                    return Err("proxy configuration changed during credential read".into());
                }
                let revision = snapshot_revision(&config, stamp.as_deref())?;
                if let Ok(resolved) = &resolved {
                    let resolved = resolved.clone().with_source_revision(revision);
                    kaya_core::net::proxy::finish_loading_if_current(expected, Ok(resolved));
                }
                Ok(())
            },
        );
        if let Err(error) = verified {
            // 第二份快照无法确认时，旧快照里的直连例外同样不可发布。
            direct_scopes.clear();
            return Err(error);
        }
        // 凭据读取/校验失败也要等快照复核完成后，才能保留其中的直连例外。
        resolved?;
        Ok(())
    })();
    if let Err(error) = result {
        kaya_core::net::proxy::finish_loading_with_direct_scopes_if_current(
            expected,
            Err(error),
            direct_scopes,
        );
    }
    legacy_bypass_ignored
}

#[cfg(test)]
fn bootstrap_with<L, P>(load_config: L, load_password: P)
where
    L: FnOnce() -> Result<AppProxyConfig, String>,
    P: FnOnce() -> Result<Option<String>, String>,
{
    install_loading();
    finish_bootstrap(load_bootstrap_snapshot(load_config, load_password));
}

#[cfg(test)]
fn load_bootstrap_snapshot<L, P>(
    load_config: L,
    load_password: P,
) -> Result<ResolvedProxyConfig, String>
where
    L: FnOnce() -> Result<AppProxyConfig, String>,
    P: FnOnce() -> Result<Option<String>, String>,
{
    let config = load_config()?;
    let password = if config.enabled && config.auth_enabled {
        load_password()?
    } else {
        None
    };
    ResolvedProxyConfig::new(config, password)
}

#[cfg(test)]
fn finish_bootstrap(result: Result<ResolvedProxyConfig, String>) {
    match result {
        Ok(resolved) => install(resolved),
        Err(error) => kaya_core::net::proxy::install_unavailable(error),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use kaya_core::net::proxy::{
        current_public, current_resolved, current_resolved_for_scope, generation, AppProxyConfig,
        ProxyEndpointConfig, ProxyProtocol, ProxyScope, ProxyTargetScheme,
    };
    use kaya_core::net::proxy_reqwest::{build_reqwest12, build_reqwest13};
    use serde_json::json;

    use super::*;

    /// 与其他需要构造出口 client 的 src-tauri 测试共用同一把运行时锁。
    struct RuntimeGuard {
        _guard: crate::test_support::ProxyRuntimeTestGuard,
    }

    impl RuntimeGuard {
        fn new() -> Self {
            Self {
                _guard: crate::test_support::ProxyRuntimeTestGuard::direct(),
            }
        }
    }

    #[derive(Default)]
    struct FakeStorage {
        config: AppProxyConfig,
        pending: bool,
        password: Option<String>,
        advanced_passwords: BTreeMap<ProxyProtocol, String>,
        load_password_calls: usize,
        snapshot_failures_remaining: usize,
        load_password_error: Option<String>,
        set_calls: usize,
        delete_calls: usize,
        save_attempts: usize,
        commit_calls: usize,
        apply_then_err_commit_on: Option<usize>,
        fail_set_on: Option<usize>,
        fail_delete_on: Option<usize>,
        apply_then_err_set_on: Option<usize>,
        apply_then_err_delete_on: Option<usize>,
        fail_save: bool,
        fail_save_after_write: bool,
        saved: Vec<AppProxyConfig>,
        generation_during_save: Option<u64>,
    }

    impl FakeStorage {
        fn with_password(mut self, password: &str) -> Self {
            self.password = Some(password.into());
            self
        }

        fn mutation_count(&self) -> usize {
            self.set_calls + self.delete_calls + self.save_attempts
        }
    }

    impl ProxyStorage for FakeStorage {
        fn snapshot(&mut self) -> Result<PersistedProxySnapshot, String> {
            if self.snapshot_failures_remaining != 0 {
                self.snapshot_failures_remaining -= 1;
                return Err("fake credential metadata unreadable".into());
            }
            let stamp = (self.commit_calls != 0 || self.pending).then(|| {
                serde_json::to_string(&CredentialCommit {
                    revision: self.commit_calls.to_string(),
                    pending: self.pending,
                })
                .unwrap()
            });
            PersistedProxySnapshot::new(self.config.clone(), stamp.as_deref())
        }
        fn set_credentials_pending(&mut self, pending: bool) -> Result<(), String> {
            self.commit_calls += 1;
            self.pending = pending;
            if self.apply_then_err_commit_on == Some(self.commit_calls) {
                return Err("fake credential marker directory sync failed".into());
            }
            Ok(())
        }

        fn load_password(&mut self, slot: CredentialSlot) -> Result<Option<String>, String> {
            self.load_password_calls += 1;
            match &self.load_password_error {
                Some(error) => Err(error.clone()),
                None => Ok(match slot {
                    CredentialSlot::Legacy => self.password.clone(),
                    CredentialSlot::Http => {
                        self.advanced_passwords.get(&ProxyProtocol::Http).cloned()
                    }
                    CredentialSlot::Https => {
                        self.advanced_passwords.get(&ProxyProtocol::Https).cloned()
                    }
                    CredentialSlot::Socks5 => {
                        self.advanced_passwords.get(&ProxyProtocol::Socks5).cloned()
                    }
                }),
            }
        }

        fn set_password(&mut self, slot: CredentialSlot, value: &str) -> Result<(), String> {
            self.set_calls += 1;
            if self.fail_set_on == Some(self.set_calls) {
                return Err("fake keychain set failed".into());
            }
            match slot {
                CredentialSlot::Legacy => self.password = Some(value.into()),
                CredentialSlot::Http => {
                    self.advanced_passwords
                        .insert(ProxyProtocol::Http, value.into());
                }
                CredentialSlot::Https => {
                    self.advanced_passwords
                        .insert(ProxyProtocol::Https, value.into());
                }
                CredentialSlot::Socks5 => {
                    self.advanced_passwords
                        .insert(ProxyProtocol::Socks5, value.into());
                }
            }
            if self.apply_then_err_set_on == Some(self.set_calls) {
                return Err("fake keychain set read-back failed".into());
            }
            Ok(())
        }

        fn delete_password(&mut self, slot: CredentialSlot) -> Result<(), String> {
            self.delete_calls += 1;
            if self.fail_delete_on == Some(self.delete_calls) {
                return Err("fake keychain delete failed".into());
            }
            match slot {
                CredentialSlot::Legacy => self.password = None,
                CredentialSlot::Http => {
                    self.advanced_passwords.remove(&ProxyProtocol::Http);
                }
                CredentialSlot::Https => {
                    self.advanced_passwords.remove(&ProxyProtocol::Https);
                }
                CredentialSlot::Socks5 => {
                    self.advanced_passwords.remove(&ProxyProtocol::Socks5);
                }
            }
            if self.apply_then_err_delete_on == Some(self.delete_calls) {
                return Err("fake keychain delete read-back failed".into());
            }
            Ok(())
        }

        fn save_config(&mut self, config: &AppProxyConfig) -> Result<(), String> {
            self.save_attempts += 1;
            self.generation_during_save = Some(generation());
            if self.fail_save {
                return Err("fake config write failed".into());
            }
            self.saved.push(config.clone());
            self.config = config.clone();
            if self.fail_save_after_write {
                return Err("fake config directory sync failed".into());
            }
            Ok(())
        }
    }

    fn authenticated_config() -> AppProxyConfig {
        AppProxyConfig {
            enabled: true,
            protocol: ProxyProtocol::Http,
            host: "proxy.internal".into(),
            port: 8080,
            auth_enabled: true,
            username: "alice".into(),
            bypass: vec!["localhost".into()],
            direct_scopes: Vec::new(),
            ..AppProxyConfig::default()
        }
    }

    fn args(config: AppProxyConfig, password: Option<&str>, clear_password: bool) -> ProxySetArgs {
        ProxySetArgs {
            config,
            password: password.map(str::to_string),
            clear_password,
            expected_revision: Some(snapshot_revision(&AppProxyConfig::default(), None).unwrap()),
            strict_expected_revision: false,
            advanced_passwords: AdvancedProxyPasswordUpdates::default(),
            clear_advanced_passwords: Vec::new(),
        }
    }

    fn advanced_config() -> AppProxyConfig {
        let endpoint = |host: &str, port: u16, username: &str| ProxyEndpointConfig {
            enabled: true,
            host: host.into(),
            port,
            auth_enabled: true,
            username: username.into(),
        };
        AppProxyConfig {
            enabled: true,
            per_protocol: true,
            http: endpoint("http.internal", 8080, "http-user"),
            https: endpoint("https.internal", 8443, "https-user"),
            ..AppProxyConfig::default()
        }
    }

    fn advanced_args(
        config: AppProxyConfig,
        passwords: &[(ProxyProtocol, &str)],
        revision: Option<String>,
    ) -> ProxySetArgs {
        let mut args = args(config, None, false);
        args.expected_revision = revision.or(args.expected_revision);
        for (protocol, password) in passwords {
            let target = match protocol {
                ProxyProtocol::Http => &mut args.advanced_passwords.http,
                ProxyProtocol::Https => &mut args.advanced_passwords.https,
                ProxyProtocol::Socks5 => &mut args.advanced_passwords.socks5,
            };
            *target = Some((*password).into());
        }
        args
    }

    #[test]
    fn presence_reads_only_slots_that_can_hold_credentials() {
        assert_eq!(
            presence_slots(&AppProxyConfig::default()),
            vec![CredentialSlot::Legacy]
        );
        assert_eq!(
            presence_slots(&authenticated_config()),
            vec![CredentialSlot::Legacy]
        );

        let mut advanced = advanced_config();
        advanced.socks5 = ProxyEndpointConfig {
            enabled: true,
            host: "socks.internal".into(),
            port: 1080,
            auth_enabled: true,
            username: "socks-user".into(),
        };
        assert_eq!(
            presence_slots(&advanced),
            vec![
                CredentialSlot::Http,
                CredentialSlot::Https,
                CredentialSlot::Socks5
            ]
        );
        advanced.https.auth_enabled = false;
        assert_eq!(
            presence_slots(&advanced),
            vec![CredentialSlot::Http, CredentialSlot::Socks5]
        );
    }

    #[test]
    fn advanced_and_legacy_credentials_cannot_mix_modes() {
        let _guard = RuntimeGuard::new();
        let before = generation();

        let mut mixed = args(authenticated_config(), None, false);
        mixed.advanced_passwords.http = Some("advanced-secret".into());
        let mut fake = FakeStorage::default().with_password("old-secret");
        let error = save_with(&mut fake, mixed).unwrap_err();
        assert!(error.contains("advanced proxy credentials require per-protocol mode"));
        assert_eq!(fake.mutation_count(), 0);

        let mut legacy_in_advanced = args(advanced_config(), Some("legacy-secret"), false);
        legacy_in_advanced.advanced_passwords.http = Some("http-secret".into());
        legacy_in_advanced.advanced_passwords.https = Some("https-secret".into());
        let error = save_with(&mut fake, legacy_in_advanced).unwrap_err();
        assert!(error.contains("legacy proxy credentials cannot change in per-protocol mode"));
        assert_eq!(fake.mutation_count(), 0);
        assert_eq!(generation(), before);
    }

    #[test]
    fn advanced_save_and_keep_use_independent_endpoint_passwords() {
        let _guard = RuntimeGuard::new();
        let mut fake = FakeStorage::default();
        let saved = save_with(
            &mut fake,
            advanced_args(
                advanced_config(),
                &[
                    (ProxyProtocol::Http, "http-secret"),
                    (ProxyProtocol::Https, "https-secret"),
                ],
                None,
            ),
        )
        .unwrap();
        assert_eq!(saved.has_password, None);
        assert_eq!(saved.advanced_has_password.http, Some(true));
        assert_eq!(saved.advanced_has_password.https, Some(true));
        assert_eq!(saved.advanced_has_password.socks5, None);
        assert_eq!(fake.password, None);
        assert_eq!(fake.advanced_passwords[&ProxyProtocol::Http], "http-secret");
        assert_eq!(
            fake.advanced_passwords[&ProxyProtocol::Https],
            "https-secret"
        );
        let runtime = current_resolved().unwrap();
        assert_eq!(
            runtime
                .endpoint_for_target(ProxyTargetScheme::Http)
                .unwrap()
                .password,
            Some("http-secret")
        );
        assert_eq!(
            runtime
                .endpoint_for_target(ProxyTargetScheme::Https)
                .unwrap()
                .password,
            Some("https-secret")
        );

        let mut edited = advanced_config();
        edited.http.host = "new-http.internal".into();
        let set_calls = fake.set_calls;
        let saved_again =
            save_with(&mut fake, advanced_args(edited, &[], Some(saved.revision))).unwrap();
        assert_eq!(fake.set_calls, set_calls, "Keep 不得重写钥匙串");
        assert_eq!(saved_again.advanced_has_password.http, Some(true));
        assert_eq!(saved_again.advanced_has_password.https, Some(true));
        assert_eq!(
            current_resolved()
                .unwrap()
                .endpoint_for_target(ProxyTargetScheme::Http)
                .unwrap()
                .password,
            Some("http-secret")
        );
        let serialized = serde_json::to_string(&saved_again).unwrap();
        assert!(!serialized.contains("http-secret"));
        assert!(!serialized.contains("https-secret"));
    }

    #[test]
    fn advanced_pending_recovery_only_needs_active_password_and_quarantines_other_slots() {
        let _guard = RuntimeGuard::new();
        let mut config = advanced_config();
        config.https.enabled = false;
        let mut fake = FakeStorage {
            config: config.clone(),
            pending: true,
            password: Some("uncertain-legacy".into()),
            ..FakeStorage::default()
        };
        fake.advanced_passwords = BTreeMap::from([
            (ProxyProtocol::Http, "uncertain-http".into()),
            (ProxyProtocol::Https, "uncertain-https".into()),
            (ProxyProtocol::Socks5, "uncertain-socks".into()),
        ]);
        let revision = fake.snapshot().unwrap().revision;

        let saved = save_with(
            &mut fake,
            advanced_args(
                config,
                &[(ProxyProtocol::Http, "confirmed-http")],
                Some(revision),
            ),
        )
        .unwrap();

        assert!(!fake.pending, "活跃密码重填后重启不得继续fail closed");
        assert_eq!(
            fake.advanced_passwords[&ProxyProtocol::Http],
            "confirmed-http"
        );
        assert!(!fake.advanced_passwords.contains_key(&ProxyProtocol::Https));
        assert!(!fake.advanced_passwords.contains_key(&ProxyProtocol::Socks5));
        assert_eq!(fake.password, None);
        assert_eq!(saved.advanced_has_password.http, Some(true));
        assert_eq!(saved.advanced_has_password.https, Some(false));
        assert_eq!(saved.advanced_has_password.socks5, Some(false));

        let mut reenable_https = saved.config.clone();
        reenable_https.https.enabled = true;
        assert!(
            save_with(
                &mut fake,
                advanced_args(reenable_https, &[], Some(saved.revision.clone())),
            )
            .is_err(),
            "未来启用端点不得复用已隔离的不确定密码"
        );

        let legacy = AppProxyConfig {
            enabled: true,
            per_protocol: false,
            protocol: ProxyProtocol::Http,
            host: "legacy.internal".into(),
            port: 8080,
            auth_enabled: true,
            username: "legacy-user".into(),
            ..saved.config.clone()
        };
        let mut keep_legacy = args(legacy, None, false);
        keep_legacy.expected_revision = Some(saved.revision);
        assert!(
            save_with(&mut fake, keep_legacy).is_err(),
            "高级模式恢复后不得复用legacy不确定密码"
        );
    }

    #[test]
    fn legacy_pending_recovery_quarantines_advanced_keep_slots() {
        let _guard = RuntimeGuard::new();
        let advanced = advanced_config();
        let mut fake = FakeStorage {
            config: advanced.clone(),
            pending: true,
            ..FakeStorage::default()
        };
        fake.advanced_passwords = BTreeMap::from([
            (ProxyProtocol::Http, "uncertain-http".into()),
            (ProxyProtocol::Https, "uncertain-https".into()),
        ]);
        let revision = fake.snapshot().unwrap().revision;
        let disabled_legacy = AppProxyConfig {
            enabled: false,
            per_protocol: false,
            ..advanced
        };
        let mut repair = args(disabled_legacy, None, true);
        repair.expected_revision = Some(revision);

        let saved = save_with(&mut fake, repair).unwrap();

        assert!(!fake.pending);
        assert!(fake.advanced_passwords.is_empty());
        let mut reenable_advanced = saved.config.clone();
        reenable_advanced.enabled = true;
        reenable_advanced.per_protocol = true;
        assert!(
            save_with(
                &mut fake,
                advanced_args(reenable_advanced, &[], Some(saved.revision)),
            )
            .is_err(),
            "legacy显式修复后不得复用高级模式的不确定Keep"
        );
    }

    #[test]
    fn advanced_second_password_failure_rolls_back_every_attempted_slot() {
        let _guard = RuntimeGuard::new();
        let mut fake = FakeStorage {
            apply_then_err_set_on: Some(2),
            ..FakeStorage::default()
        };
        fake.advanced_passwords = BTreeMap::from([
            (ProxyProtocol::Http, "old-http".into()),
            (ProxyProtocol::Https, "old-https".into()),
        ]);
        let before = generation();
        let error = save_with(
            &mut fake,
            advanced_args(
                advanced_config(),
                &[
                    (ProxyProtocol::Http, "new-http"),
                    (ProxyProtocol::Https, "new-https"),
                ],
                None,
            ),
        )
        .unwrap_err();

        assert!(error.contains("read-back failed"));
        assert_eq!(fake.advanced_passwords[&ProxyProtocol::Http], "old-http");
        assert_eq!(fake.advanced_passwords[&ProxyProtocol::Https], "old-https");
        assert!(fake.saved.is_empty());
        assert!(!fake.pending);
        assert_eq!(generation(), before);
        assert!(!current_resolved().unwrap().config().enabled);
    }

    #[test]
    fn advanced_bootstrap_loads_only_required_slots_and_preserves_scope_rules() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let path = proxy_config_path(dir.path());
        let mut config = advanced_config();
        config.direct_scopes = vec![ProxyScope::Usage];
        save_proxy_config_at(&path, &config).unwrap();
        write_credential_commit(&path, false).unwrap();
        let mut slots = Vec::new();
        bootstrap_at(dir.path(), Duration::from_secs(1), |slot, _| {
            slots.push(slot);
            Ok(Some(
                match slot {
                    CredentialSlot::Http => "boot-http",
                    CredentialSlot::Https => "boot-https",
                    _ => panic!("不得读取未使用凭据"),
                }
                .into(),
            ))
        });
        assert_eq!(slots, vec![CredentialSlot::Http, CredentialSlot::Https]);
        let runtime = current_resolved().unwrap();
        assert_eq!(
            runtime
                .endpoint_for_target(ProxyTargetScheme::Http)
                .unwrap()
                .password,
            Some("boot-http")
        );
        assert_eq!(
            runtime
                .endpoint_for_target(ProxyTargetScheme::Https)
                .unwrap()
                .password,
            Some("boot-https")
        );
        assert!(
            !current_resolved_for_scope(ProxyScope::Usage)
                .unwrap()
                .config()
                .enabled
        );
    }

    #[test]
    fn proxy_set_args_deserializes_snake_case_and_defaults() {
        let parsed: ProxySetArgs = serde_json::from_value(json!({
            "config": {"host": "proxy.internal"},
            "password": "secret"
        }))
        .unwrap();
        assert_eq!(parsed.config.host, "proxy.internal");
        assert_eq!(parsed.password.as_deref(), Some("secret"));
        assert!(!parsed.clear_password);

        let defaults: ProxySetArgs = serde_json::from_value(json!({"config": {}})).unwrap();
        assert_eq!(defaults.config, AppProxyConfig::default());
        assert_eq!(defaults.password, None);
        assert!(!defaults.clear_password);
        assert_eq!(defaults.expected_revision, None);
        assert!(!defaults.strict_expected_revision);
        let revised: ProxySetArgs = serde_json::from_value(json!({
            "config": {}, "expected_revision": "public-version", "strict_expected_revision": true
        }))
        .unwrap();
        assert_eq!(revised.expected_revision.as_deref(), Some("public-version"));
        assert!(revised.strict_expected_revision);
        assert!(serde_json::from_value::<ProxySetArgs>(json!({
            "config": {}, "strictExpectedRevision": true
        }))
        .is_err());
        assert!(serde_json::from_value::<ProxySetArgs>(json!({
            "config": {}, "expectedRevision": "wrong-wire"
        }))
        .is_err());

        assert!(serde_json::from_value::<ProxySetArgs>(json!({})).is_err());
        assert!(serde_json::from_value::<ProxySetArgs>(json!({
            "config": {},
            "clearPassword": true
        }))
        .is_err());
        assert!(serde_json::from_value::<ProxySetArgs>(json!({
            "config": {"authEnabled": true}
        }))
        .is_err());

        let advanced: ProxySetArgs = serde_json::from_value(json!({
            "config": {"per_protocol": true},
            "advanced_passwords": {"http": "http-secret"},
            "clear_advanced_passwords": ["https"]
        }))
        .unwrap();
        assert_eq!(
            advanced.advanced_passwords.http.as_deref(),
            Some("http-secret")
        );
        assert_eq!(advanced.advanced_passwords.https, None);
        assert_eq!(
            advanced.clear_advanced_passwords,
            vec![ProxyProtocol::Https]
        );
        assert!(serde_json::from_value::<ProxySetArgs>(json!({
            "config": {},
            "advancedPasswords": {"http": "wrong-wire"}
        }))
        .is_err());
    }

    #[test]
    fn config_snapshot_exposes_only_password_presence() {
        for has_password in [Some(true), Some(false), None] {
            for unavailable in [None, Some("proxy configuration is loading".to_string())] {
                let snapshot = ProxyConfigSnapshot {
                    config: authenticated_config(),
                    has_password,
                    advanced_has_password: AdvancedProxyPasswordPresence::default(),
                    unavailable,
                    revision: "public-source-version".into(),
                    needs_apply: false,
                    legacy_bypass_ignored: 0,
                };
                let value = serde_json::to_value(&snapshot).unwrap();
                let object = value.as_object().unwrap();
                assert_eq!(object.len(), 7);
                assert_eq!(object["config"].as_object().unwrap().len(), 12);
                assert_eq!(value["has_password"], json!(has_password));
                assert!(
                    value["config"].get("password").is_none(),
                    "快照不得包含密码字段: {value}"
                );
            }
        }
    }

    #[test]
    fn settings_snapshot_uses_persisted_version_and_reports_if_it_needs_apply() {
        let config = authenticated_config();
        let persisted = || PersistedProxySnapshot::new(config.clone(), None).unwrap();
        let revision = persisted().revision;
        let runtime = ResolvedProxyConfig::new(config.clone(), Some("secret".into()))
            .unwrap()
            .with_source_revision(revision.clone());
        let applied = settings_snapshot(
            Ok(persisted()),
            Ok(runtime.clone()),
            Some(true),
            AdvancedProxyPasswordPresence::default(),
        );
        assert_eq!(applied.config, config);
        assert_eq!(applied.revision, revision);
        assert!(!applied.needs_apply);
        assert_eq!(applied.unavailable, None);

        let mut b = config.clone();
        b.host = "persisted-B-proxy".into();
        let waiting = settings_snapshot(
            PersistedProxySnapshot::new(b.clone(), None),
            Ok(runtime),
            Some(true),
            AdvancedProxyPasswordPresence::default(),
        );
        assert_eq!(waiting.config, b, "设置应显示磁盘B,不能显示旧runtime A");
        assert!(waiting.needs_apply, "磁盘B不可误报已在本进程应用");
        assert_eq!(waiting.unavailable, None);

        let unavailable = settings_snapshot(
            Ok(persisted()),
            Err("runtime down".into()),
            None,
            AdvancedProxyPasswordPresence::default(),
        );
        assert_eq!(unavailable.config, config);
        assert!(unavailable.needs_apply);
        assert_eq!(unavailable.unavailable.as_deref(), Some("runtime down"));
        let corrupt = settings_snapshot(
            Err("bad proxy.json".into()),
            Err("runtime down".into()),
            None,
            AdvancedProxyPasswordPresence::default(),
        );
        assert_eq!(corrupt.config, AppProxyConfig::default());
        assert!(corrupt.revision.is_empty());
        assert!(corrupt.needs_apply);
        assert_eq!(corrupt.unavailable.as_deref(), Some("bad proxy.json"));
    }

    #[test]
    fn save_retains_existing_password_without_keychain_mutation() {
        let _guard = RuntimeGuard::new();
        let mut fake = FakeStorage::default().with_password("old-secret");
        let result = save_with(&mut fake, args(authenticated_config(), None, false)).unwrap();

        assert_eq!(fake.password.as_deref(), Some("old-secret"));
        assert_eq!(fake.set_calls, 0);
        assert_eq!(fake.delete_calls, 0);
        assert_eq!(fake.saved, vec![authenticated_config()]);
        assert_eq!(current_resolved().unwrap().password(), Some("old-secret"));
        assert_eq!(result.config, authenticated_config());
    }

    #[test]
    fn save_updates_password_and_never_serializes_it() {
        let _guard = RuntimeGuard::new();
        let mut fake = FakeStorage::default().with_password("old-secret");
        let result = save_with(
            &mut fake,
            args(authenticated_config(), Some("new-secret"), false),
        )
        .unwrap();

        assert_eq!(fake.password.as_deref(), Some("new-secret"));
        assert_eq!(fake.set_calls, 1);
        assert_eq!(fake.delete_calls, 0);
        assert_eq!(current_resolved().unwrap().password(), Some("new-secret"));
        let public = current_public().unwrap();
        assert_eq!(public, result.config);
        for serialized in [
            serde_json::to_string(&result.config).unwrap(),
            serde_json::to_string(&public).unwrap(),
            serde_json::to_string(&fake.saved[0]).unwrap(),
        ] {
            assert!(
                !serialized.contains("new-secret"),
                "密码不得序列化: {serialized}"
            );
            assert!(
                !serialized.contains("password"),
                "不得出现 password 字段: {serialized}"
            );
        }
    }

    #[test]
    fn save_clears_password_when_auth_is_not_in_use() {
        let _guard = RuntimeGuard::new();
        let mut config = authenticated_config();
        config.auth_enabled = false;
        config.username.clear();
        let mut fake = FakeStorage::default().with_password("old-secret");

        save_with(&mut fake, args(config, None, true)).unwrap();

        assert_eq!(fake.password, None);
        assert_eq!(fake.set_calls, 0);
        assert_eq!(fake.delete_calls, 1);
        assert_eq!(current_resolved().unwrap().password(), None);
    }

    #[test]
    fn save_rejects_password_update_and_clear_as_ambiguous() {
        let _guard = RuntimeGuard::new();
        let before = generation();
        let mut fake = FakeStorage::default().with_password("old-secret");
        let error = save_with(
            &mut fake,
            args(authenticated_config(), Some("new-secret"), true),
        )
        .unwrap_err();

        assert!(!error.contains("new-secret"));
        assert_eq!(fake.mutation_count(), 0);
        assert_eq!(fake.password.as_deref(), Some("old-secret"));
        assert_eq!(generation(), before);
    }

    #[test]
    fn save_rejects_enabled_auth_without_a_password() {
        let _guard = RuntimeGuard::new();
        let before = generation();
        let mut fake = FakeStorage::default();

        let error = save_with(&mut fake, args(authenticated_config(), None, false)).unwrap_err();

        assert!(error.contains("password"));
        assert_eq!(fake.mutation_count(), 0);
        assert_eq!(generation(), before);
    }

    #[test]
    fn save_direct_repairs_malformed_old_config_without_reading_it() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.json");
        std::fs::write(&path, "{not-json").unwrap();
        let mut storage = SystemProxyStorage {
            path: path.clone(),
            region: Region::Cn,
            staging: false,
        };

        save_with(&mut storage, args(AppProxyConfig::default(), None, false)).unwrap();

        assert_eq!(
            load_proxy_config_at(&path).unwrap(),
            AppProxyConfig::default()
        );
        assert_eq!(current_public().unwrap(), AppProxyConfig::default());
    }

    #[test]
    fn save_keep_does_not_read_keychain_when_auth_is_not_in_use() {
        let _guard = RuntimeGuard::new();
        let mut no_auth = authenticated_config();
        no_auth.auth_enabled = false;
        no_auth.username.clear();
        let disabled_auth_draft = AppProxyConfig {
            auth_enabled: true,
            ..AppProxyConfig::default()
        };

        for config in [AppProxyConfig::default(), no_auth, disabled_auth_draft] {
            let mut fake = FakeStorage {
                load_password_error: Some("keychain must not be read".into()),
                ..FakeStorage::default().with_password("unused-old-secret")
            };
            save_with(&mut fake, args(config.clone(), None, false)).unwrap();
            assert_eq!(fake.saved, vec![config]);
        }
    }

    #[test]
    fn save_set_apply_then_error_restores_old_some_password() {
        let _guard = RuntimeGuard::new();
        let before = generation();
        let mut fake = FakeStorage {
            apply_then_err_set_on: Some(1),
            ..FakeStorage::default().with_password("old-secret")
        };

        let error = save_with(
            &mut fake,
            args(authenticated_config(), Some("new-secret"), false),
        )
        .unwrap_err();

        assert!(error.contains("read-back"));
        assert!(!error.contains("new-secret"));
        assert!(!error.contains("old-secret"));
        assert_eq!(fake.set_calls, 2);
        assert_eq!(fake.password.as_deref(), Some("old-secret"));
        assert_eq!(fake.save_attempts, 0);
        assert_eq!(generation(), before);
    }

    #[test]
    fn save_set_apply_then_error_restores_old_none_password() {
        let _guard = RuntimeGuard::new();
        let mut fake = FakeStorage {
            apply_then_err_set_on: Some(1),
            ..FakeStorage::default()
        };

        save_with(
            &mut fake,
            args(authenticated_config(), Some("new-secret"), false),
        )
        .unwrap_err();

        assert_eq!(fake.delete_calls, 1);
        assert_eq!(fake.password, None);
        assert_eq!(fake.save_attempts, 0);
    }

    #[test]
    fn save_delete_apply_then_error_restores_old_some_password() {
        let _guard = RuntimeGuard::new();
        let mut config = authenticated_config();
        config.auth_enabled = false;
        config.username.clear();
        let mut fake = FakeStorage {
            apply_then_err_delete_on: Some(1),
            ..FakeStorage::default().with_password("old-secret")
        };

        save_with(&mut fake, args(config, None, true)).unwrap_err();

        assert_eq!(fake.set_calls, 1);
        assert_eq!(fake.password.as_deref(), Some("old-secret"));
        assert_eq!(fake.save_attempts, 0);
    }

    #[test]
    fn save_delete_apply_then_error_restores_old_none_password() {
        let _guard = RuntimeGuard::new();
        let mut config = authenticated_config();
        config.auth_enabled = false;
        config.username.clear();
        let mut fake = FakeStorage {
            apply_then_err_delete_on: Some(1),
            ..FakeStorage::default()
        };

        save_with(&mut fake, args(config, None, true)).unwrap_err();

        assert_eq!(fake.delete_calls, 2);
        assert_eq!(fake.password, None);
        assert_eq!(fake.save_attempts, 0);
    }

    #[test]
    fn save_apply_then_error_reports_rollback_failure_without_passwords() {
        let _guard = RuntimeGuard::new();
        let before = generation();
        let mut fake = FakeStorage {
            apply_then_err_set_on: Some(1),
            fail_delete_on: Some(1),
            ..FakeStorage::default()
        };

        let error = save_with(
            &mut fake,
            args(authenticated_config(), Some("new-secret"), false),
        )
        .unwrap_err();

        assert!(error.contains("read-back"));
        assert!(error.contains("rollback"));
        assert!(error.contains("delete failed"));
        assert!(!error.contains("new-secret"));
        assert_eq!(fake.save_attempts, 0);
        assert_eq!(generation(), before);
    }

    #[test]
    fn save_preflight_failure_has_no_mutation_or_runtime_publish() {
        let _guard = RuntimeGuard::new();
        let before = generation();
        let mut config = authenticated_config();
        config.auth_enabled = false;
        config.username.clear();
        config.host = "%".into();
        let mut fake = FakeStorage::default();

        let error = save_with(&mut fake, args(config, None, false)).unwrap_err();

        assert!(error.contains("proxy"));
        assert_eq!(fake.mutation_count(), 0);
        assert_eq!(generation(), before);
        assert_eq!(current_public().unwrap(), AppProxyConfig::default());
    }

    #[test]
    fn save_keychain_failure_does_not_write_file_or_publish() {
        let _guard = RuntimeGuard::new();
        let before = generation();
        let mut fake = FakeStorage {
            fail_set_on: Some(1),
            ..FakeStorage::default().with_password("old-secret")
        };

        let error = save_with(
            &mut fake,
            args(authenticated_config(), Some("new-secret"), false),
        )
        .unwrap_err();

        assert!(!error.contains("new-secret"));
        assert_eq!(fake.save_attempts, 0);
        assert_eq!(fake.password.as_deref(), Some("old-secret"));
        assert_eq!(generation(), before);
        assert_eq!(current_public().unwrap(), AppProxyConfig::default());
    }

    #[test]
    fn save_file_failure_restores_old_password_and_does_not_publish() {
        let _guard = RuntimeGuard::new();
        let before = generation();
        let mut fake = FakeStorage {
            fail_save: true,
            ..FakeStorage::default().with_password("old-secret")
        };

        let error = save_with(
            &mut fake,
            args(authenticated_config(), Some("new-secret"), false),
        )
        .unwrap_err();

        assert!(error.contains("fake config write failed"));
        assert!(!error.contains("new-secret"));
        assert_eq!(fake.set_calls, 2, "第二次 set 必须恢复旧密码");
        assert_eq!(fake.password.as_deref(), Some("old-secret"));
        assert_eq!(fake.saved, Vec::<AppProxyConfig>::new());
        assert_eq!(generation(), before);
        assert_eq!(current_public().unwrap(), AppProxyConfig::default());
    }

    #[test]
    fn save_file_failure_reports_sanitized_rollback_failure() {
        let _guard = RuntimeGuard::new();
        let before = generation();
        let mut fake = FakeStorage {
            fail_save: true,
            fail_set_on: Some(2),
            ..FakeStorage::default().with_password("old-secret")
        };

        let error = save_with(
            &mut fake,
            args(authenticated_config(), Some("new-secret"), false),
        )
        .unwrap_err();

        assert!(error.contains("rollback") || error.contains("回滚"));
        assert!(error.contains("fake keychain set failed"));
        assert!(!error.contains("new-secret"));
        assert!(!error.contains("old-secret"));
        assert_eq!(generation(), before);
        assert_eq!(current_public().unwrap(), AppProxyConfig::default());
    }

    #[test]
    fn failed_password_rollback_leaves_pending_and_rejects_keep() {
        let _guard = RuntimeGuard::new();
        let mut fake = FakeStorage {
            fail_save: true,
            fail_set_on: Some(2),
            ..FakeStorage::default().with_password("A-secret")
        };
        assert!(save_with(
            &mut fake,
            args(authenticated_config(), Some("B-secret"), false)
        )
        .is_err());
        assert!(fake.pending, "回滚失败必须持久保留凭据pending");
        fake.fail_save = false;
        assert!(
            save_with(&mut fake, args(authenticated_config(), None, false)).is_err(),
            "不得将B密码配旧端点"
        );
        assert!(save_with(
            &mut fake,
            args(authenticated_config(), Some("confirmed-secret"), false)
        )
        .is_ok());
        assert!(!fake.pending);
    }

    #[test]
    fn failed_keychain_write_and_rollback_leave_pending_and_reject_keep() {
        let _guard = RuntimeGuard::new();
        let mut fake = FakeStorage {
            apply_then_err_set_on: Some(1),
            fail_set_on: Some(2),
            ..FakeStorage::default().with_password("A-secret")
        };

        assert!(save_with(
            &mut fake,
            args(authenticated_config(), Some("B-secret"), false)
        )
        .is_err());
        assert!(fake.pending, "Keychain写入与回滚均失败时必须保留pending");
        assert_eq!(fake.password.as_deref(), Some("B-secret"));

        fake.apply_then_err_set_on = None;
        fake.fail_set_on = None;
        assert!(
            save_with(&mut fake, args(authenticated_config(), None, false)).is_err(),
            "旧端点不得复用未确认的新密码"
        );
        assert!(save_with(
            &mut fake,
            args(authenticated_config(), Some("confirmed-secret"), false)
        )
        .is_ok());
        assert!(!fake.pending);
    }

    #[test]
    fn config_commit_error_after_rename_keeps_credentials_pending_after_rollback() {
        let _guard = RuntimeGuard::new();
        let mut fake = FakeStorage {
            fail_save_after_write: true,
            ..FakeStorage::default().with_password("old-A-password")
        };
        let mut new_config = authenticated_config();
        new_config.host = "new-B-proxy".into();
        assert!(save_with(&mut fake, args(new_config, Some("new-B-password"), false)).is_err());
        assert_eq!(
            fake.config.host, "new-B-proxy",
            "模拟rename已提交但目录fsync报错"
        );
        assert_eq!(fake.password.as_deref(), Some("old-A-password"));
        assert!(fake.pending, "不可把新B端点与回滚后的旧A密码视为已提交");
        fake.fail_save_after_write = false;
        let config = fake.config.clone();
        assert!(save_with(&mut fake, args(config, None, false)).is_err());
    }

    #[test]
    fn final_marker_apply_then_error_cannot_rebind_new_password_to_old_draft() {
        let _guard = RuntimeGuard::new();
        let a = authenticated_config();
        let mut b = a.clone();
        b.host = "new-B-proxy".into();
        b.direct_scopes = vec![ProxyScope::Usage];
        install(ResolvedProxyConfig::new(a.clone(), Some("A-secret".into())).unwrap());
        let mut fake = FakeStorage {
            config: a.clone(),
            apply_then_err_commit_on: Some(2),
            ..FakeStorage::default().with_password("A-secret")
        };
        let mut stale = args(a.clone(), None, false);
        stale.expected_revision = Some(fake.snapshot().unwrap().revision);
        assert!(save_with(&mut fake, args(b.clone(), Some("B-secret"), false)).is_err());
        assert_eq!(fake.config, b);
        assert_eq!(fake.password.as_deref(), Some("B-secret"));
        assert!(!fake.pending, "模拟final marker rename(false)已生效后报错");
        let keep = save_with(&mut fake, stale);
        assert!(keep.is_err(), "旧A草稿不得把共享B密码重新绑定给A");
        assert!(
            current_resolved().is_err(),
            "最终提交不确定后新请求必须fail-closed"
        );
        assert!(build_reqwest12(reqwest::Client::builder()).is_err());
        assert!(build_reqwest13(reqwest_13::Client::builder()).is_err());
        assert!(
            kaya_core::net::proxy::current_resolved_for_scope(ProxyScope::Usage).is_err(),
            "提交不确定时不得激活候选配置里的直连范围"
        );
        let reopened = settings_snapshot(
            fake.snapshot(),
            current_resolved(),
            Some(true),
            AdvancedProxyPasswordPresence::default(),
        );
        assert_eq!(reopened.config, b);
        assert!(reopened.needs_apply);
        assert!(reopened.unavailable.is_some());
        let mut reapply = args(reopened.config, None, false);
        reapply.expected_revision = Some(reopened.revision);
        let applied = save_with(&mut fake, reapply).unwrap();
        assert!(!applied.needs_apply);
        assert!(applied.unavailable.is_none());
        assert_eq!(current_resolved().unwrap().config(), &b);
        assert!(
            !kaya_core::net::proxy::current_resolved_for_scope(ProxyScope::Usage)
                .unwrap()
                .config()
                .enabled
        );
        assert_eq!(current_resolved().unwrap().password(), Some("B-secret"));
    }

    #[test]
    fn other_instance_commit_rejects_keep_from_old_runtime_and_draft() {
        let _guard = RuntimeGuard::new();
        let a = authenticated_config();
        let mut b = a.clone();
        b.host = "other-instance-B-proxy".into();
        let old_runtime = ResolvedProxyConfig::new(a.clone(), Some("A-secret".into())).unwrap();
        let mut fake = FakeStorage {
            config: a.clone(),
            ..FakeStorage::default().with_password("A-secret")
        };
        let mut stale = args(a, None, false);
        stale.expected_revision = Some(fake.snapshot().unwrap().revision);
        save_with(&mut fake, args(b.clone(), Some("B-secret"), false)).unwrap();
        // 另一进程的publish不会改变本进程旧Ready;模拟恢复该独立内存快照。
        install(old_runtime);
        assert_eq!(fake.config, b);
        assert_eq!(fake.password.as_deref(), Some("B-secret"));
        assert!(
            save_with(&mut fake, stale).is_err(),
            "另一实例提交后旧草稿Keep不得读新密码给旧端点"
        );
        assert_eq!(current_resolved().unwrap().password(), Some("A-secret"));
    }

    #[test]
    fn stale_disabled_keep_must_not_make_new_password_reusable_for_old_endpoint() {
        let _guard = RuntimeGuard::new();
        let a = authenticated_config();
        let mut b = a.clone();
        b.host = "other-instance-B-proxy".into();
        let mut disabled_a = a.clone();
        disabled_a.enabled = false;
        let mut fake = FakeStorage {
            config: a.clone(),
            ..FakeStorage::default().with_password("A-secret")
        };
        let mut stale_disabled = args(disabled_a, None, false);
        stale_disabled.expected_revision = Some(fake.snapshot().unwrap().revision);
        save_with(&mut fake, args(b, Some("B-secret"), false)).unwrap();
        let disabled = save_with(&mut fake, stale_disabled).expect("旧草稿仍能显式关闭代理");
        assert!(fake.pending, "关闭前必须保留凭据来源不确定性");
        let mut enable = args(a, None, false);
        enable.expected_revision = Some(disabled.revision);
        assert!(
            save_with(&mut fake, enable).is_err(),
            "stale关闭不得清除凭据不确定性并在之后把B密码送给A"
        );
        assert!(!current_public().unwrap().enabled);
    }

    #[test]
    fn strict_expected_revision_rejects_stale_or_pending_no_auth_and_disabled_writes_under_lock() {
        let _guard = RuntimeGuard::new();
        let a = authenticated_config();
        let mut b = a.clone();
        b.host = "concurrent-user-B-proxy".into();
        let mut fake = FakeStorage {
            config: a.clone(),
            ..FakeStorage::default().with_password("A-secret")
        };
        let initial_rev = fake.snapshot().unwrap().revision;
        // 并发操作在 GET 与 SET 之间提交了新配置 B，推进持久化 revision。
        let committed_b = save_with(&mut fake, args(b.clone(), Some("B-secret"), false)).unwrap();
        assert_ne!(committed_b.revision, initial_rev);

        // 1) 无认证测试代理写入携带旧 expected_revision + strict_expected_revision=true：必须在持锁临界区拒绝且零落盘、零 pending 污染。
        let unauth_test = AppProxyConfig {
            enabled: true,
            protocol: ProxyProtocol::Http,
            host: "127.0.0.1".into(),
            port: 19999,
            auth_enabled: false,
            username: String::new(),
            per_protocol: false,
            bypass: Vec::new(),
            direct_scopes: Vec::new(),
            ..AppProxyConfig::default()
        };
        let mut stale_unauth = args(unauth_test.clone(), None, false);
        stale_unauth.expected_revision = Some(initial_rev.clone());
        stale_unauth.strict_expected_revision = true;
        assert_eq!(
            save_with(&mut fake, stale_unauth).unwrap_err(),
            "proxy_revision_mismatch"
        );
        assert_eq!(
            fake.config, b,
            "并发提交的配置 B 绝不得被陈旧无认证写入覆盖"
        );
        assert!(
            !fake.pending,
            "拒绝陈旧严格写入不得将凭据状态污染为 pending"
        );
        assert_eq!(fake.password.as_deref(), Some("B-secret"));

        // 2) 恢复关闭状态携带旧 expected_revision + strict_expected_revision=true：同样拒绝。
        let mut disabled = b.clone();
        disabled.enabled = false;
        let mut stale_disable = args(disabled.clone(), None, false);
        stale_disable.expected_revision = Some(initial_rev);
        stale_disable.strict_expected_revision = true;
        assert_eq!(
            save_with(&mut fake, stale_disable).unwrap_err(),
            "proxy_revision_mismatch"
        );
        assert_eq!(fake.config, b);
        assert!(!fake.pending);

        // 3) pending 状态或持久化元数据损坏时，strict_expected_revision=true 亦必须拒绝，不得盲目覆盖。
        fake.pending = true;
        let mut pending_strict = args(unauth_test.clone(), None, false);
        pending_strict.expected_revision = Some(committed_b.revision.clone());
        pending_strict.strict_expected_revision = true;
        assert_eq!(
            save_with(&mut fake, pending_strict).unwrap_err(),
            "proxy_revision_mismatch"
        );
        fake.pending = false;

        fake.snapshot_failures_remaining = 1;
        let mut unreadable_strict = args(unauth_test.clone(), None, false);
        unreadable_strict.expected_revision = Some(committed_b.revision.clone());
        unreadable_strict.strict_expected_revision = true;
        assert!(save_with(&mut fake, unreadable_strict).is_err());
        assert_eq!(fake.config, b);

        // 4) 携带精确匹配的最新 revision + strict_expected_revision=true 时正常保存并推进新 revision。
        let mut valid_strict = args(unauth_test.clone(), None, false);
        valid_strict.expected_revision = Some(committed_b.revision.clone());
        valid_strict.strict_expected_revision = true;
        let applied = save_with(&mut fake, valid_strict).unwrap();
        assert_eq!(applied.config, unauth_test);
        assert_ne!(applied.revision, committed_b.revision);
        assert!(!applied.needs_apply);
        assert!(applied.unavailable.is_none());
    }

    #[test]
    fn auth_keep_checks_revision_before_keychain_and_preserves_endpoint_edit_contract() {
        let _guard = RuntimeGuard::new();
        let a = authenticated_config();
        let mut fake = FakeStorage {
            config: a.clone(),
            load_password_error: Some("must not read a stale credential".into()),
            ..FakeStorage::default().with_password("legacy-A-secret")
        };
        // 无marker的legacy来源由config+None给出,不改密码格式或强制迁移Keychain。
        let legacy = fake.snapshot().unwrap().revision;
        for revision in [None, Some("stale-version".into())] {
            let mut stale = args(a.clone(), None, false);
            stale.expected_revision = revision;
            assert_eq!(
                save_with(&mut fake, stale).unwrap_err(),
                "proxy_credential_revision_mismatch"
            );
        }
        assert_eq!(fake.load_password_calls, 0);
        assert_eq!(fake.mutation_count(), 0);
        fake.load_password_error = None;
        let mut b = a;
        b.host = "explicitly-edited-B-proxy".into();
        b.protocol = ProxyProtocol::Https;
        b.username = "bob".into();
        let mut edited = args(b.clone(), None, false);
        edited.expected_revision = Some(legacy.clone());
        let saved = save_with(&mut fake, edited).unwrap();
        assert_eq!(saved.config, b);
        assert_eq!(saved.has_password, Some(true));
        assert_ne!(saved.revision, legacy);
        assert_eq!(fake.set_calls, 0, "合法来源的改端点空密码保留不改Keychain");
        assert_eq!(
            current_resolved().unwrap().password(),
            Some("legacy-A-secret")
        );
        let mut again = args(b, None, false);
        again.expected_revision = Some(saved.revision.clone());
        let twice = save_with(&mut fake, again).unwrap();
        assert_ne!(
            saved.revision, twice.revision,
            "成功响应必须回灌下一次保存的新版本"
        );
        assert_eq!(
            current_resolved().unwrap().source_revision(),
            Some(twice.revision.as_str())
        );
    }

    #[test]
    fn same_config_password_rotation_invalidates_old_revision_and_reports_needs_apply() {
        let _guard = RuntimeGuard::new();
        let a = authenticated_config();
        let mut fake = FakeStorage {
            config: a.clone(),
            ..FakeStorage::default().with_password("A-secret")
        };
        let old_revision = fake.snapshot().unwrap().revision;
        let old_runtime = ResolvedProxyConfig::new(a.clone(), Some("A-secret".into()))
            .unwrap()
            .with_source_revision(old_revision.clone());
        save_with(&mut fake, args(a.clone(), Some("B-secret"), false)).unwrap();
        install(old_runtime);
        let reopened = settings_snapshot(
            fake.snapshot(),
            current_resolved(),
            Some(true),
            AdvancedProxyPasswordPresence::default(),
        );
        assert_eq!(reopened.config, a);
        assert_ne!(reopened.revision, old_revision);
        assert!(
            reopened.needs_apply,
            "同配置新密码也不能误显示已在本实例应用"
        );
        let reads = fake.load_password_calls;
        let mut stale = args(a, None, false);
        stale.expected_revision = Some(old_revision);
        assert_eq!(
            save_with(&mut fake, stale).unwrap_err(),
            "proxy_credential_revision_mismatch"
        );
        assert_eq!(
            fake.load_password_calls, reads,
            "旧版本必须在Keychain读取之前拒绝"
        );
        let mut refreshed = args(reopened.config, None, false);
        refreshed.expected_revision = Some(reopened.revision);
        let applied = save_with(&mut fake, refreshed).unwrap();
        assert!(!applied.needs_apply);
        assert_eq!(current_resolved().unwrap().password(), Some("B-secret"));
    }

    #[test]
    fn explicit_password_or_delete_repairs_unverifiable_persisted_metadata() {
        let _guard = RuntimeGuard::new();
        for clear in [false, true] {
            let mut config = authenticated_config();
            config.auth_enabled = !clear;
            let mut fake = FakeStorage {
                snapshot_failures_remaining: 1,
                ..FakeStorage::default().with_password("unverified-old-secret")
            };
            let mut repair = args(config, (!clear).then_some("confirmed-secret"), clear);
            repair.expected_revision = None;
            let saved = save_with(&mut fake, repair).expect("显式密码/清除允许修复坏元数据");
            assert!(!fake.pending);
            assert_eq!(saved.has_password, Some(!clear));
            assert!(!saved.needs_apply);
        }
    }

    #[test]
    fn no_auth_keep_repairs_bad_metadata_without_reading_password_but_keeps_pending() {
        let _guard = RuntimeGuard::new();
        for enabled in [false, true] {
            let config = AppProxyConfig {
                enabled,
                ..authenticated_config()
            };
            let config = AppProxyConfig {
                auth_enabled: false,
                ..config
            };
            let mut fake = FakeStorage {
                snapshot_failures_remaining: 1,
                load_password_error: Some("keychain must not be read".into()),
                ..FakeStorage::default().with_password("unverified-secret")
            };
            let saved = save_with(&mut fake, args(config.clone(), None, false)).unwrap();
            assert_eq!(saved.config, config);
            assert_eq!(saved.has_password, None);
            assert!(fake.pending);
            assert_eq!(fake.load_password_calls, 0);
            assert_eq!(current_resolved().unwrap().password(), None);
        }
    }

    #[test]
    fn bootstrap_no_auth_uses_readable_marker_revision_and_ignores_bad_marker() {
        let _guard = RuntimeGuard::new();
        for (enabled, auth_enabled) in [(false, true), (true, false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = proxy_config_path(dir.path());
            let config = AppProxyConfig {
                enabled,
                auth_enabled,
                ..authenticated_config()
            };
            save_proxy_config_at(&path, &config).unwrap();
            write_credential_commit(&path, true).unwrap();
            bootstrap_at(dir.path(), Duration::from_secs(1), |_, _| {
                panic!("无认证不得读取Keychain")
            });
            let persisted = load_persisted_snapshot_at(&path).unwrap();
            let runtime = current_resolved().unwrap();
            assert_eq!(runtime.config(), &config);
            assert_eq!(runtime.source_revision(), Some(persisted.revision.as_str()));
            assert!(
                !settings_snapshot(
                    Ok(persisted),
                    Ok(runtime),
                    None,
                    AdvancedProxyPasswordPresence::default(),
                )
                .needs_apply
            );
            std::fs::write(credential_path(&path), "{bad-marker").unwrap();
            bootstrap_at(dir.path(), Duration::from_secs(1), |_, _| {
                panic!("坏marker不影响无凭据就绪")
            });
            assert_eq!(current_resolved().unwrap().config(), &config);
            assert_eq!(current_resolved().unwrap().password(), None);
        }
    }

    #[test]
    fn save_publishes_generation_only_after_all_storage_writes_succeed() {
        let _guard = RuntimeGuard::new();
        let before = generation();
        let mut fake = FakeStorage::default().with_password("old-secret");

        save_with(
            &mut fake,
            args(authenticated_config(), Some("new-secret"), false),
        )
        .unwrap();

        assert_eq!(fake.generation_during_save, Some(before));
        assert_eq!(generation(), before + 1);
    }

    #[test]
    fn bootstrap_missing_file_shape_installs_default_direct_without_password_read() {
        let _guard = RuntimeGuard::new();
        let password_reads = Cell::new(0);

        bootstrap_with(
            || Ok(AppProxyConfig::default()),
            || {
                password_reads.set(password_reads.get() + 1);
                Ok(None)
            },
        );

        assert_eq!(password_reads.get(), 0);
        assert_eq!(current_public().unwrap(), AppProxyConfig::default());
        build_reqwest12(reqwest::Client::builder()).unwrap();
        build_reqwest13(reqwest_13::Client::builder()).unwrap();
    }

    #[test]
    fn bootstrap_valid_auth_config_loads_password_and_installs_ready() {
        let _guard = RuntimeGuard::new();

        bootstrap_with(
            || Ok(authenticated_config()),
            || Ok(Some("boot-secret".into())),
        );

        assert_eq!(current_public().unwrap(), authenticated_config());
        assert_eq!(current_resolved().unwrap().password(), Some("boot-secret"));
    }

    #[test]
    fn bootstrap_keychain_failure_keeps_explicit_direct_scope_available() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let mut config = authenticated_config();
        config.direct_scopes = vec![ProxyScope::Usage];
        save_proxy_config_at(&proxy_config_path(dir.path()), &config).unwrap();

        bootstrap_at(dir.path(), Duration::from_secs(1), |_, _| {
            Err("keychain denied".into())
        });

        assert!(
            !kaya_core::net::proxy::current_resolved_for_scope(ProxyScope::Usage)
                .unwrap()
                .config()
                .enabled
        );
        assert!(kaya_core::net::proxy::current_resolved_for_scope(ProxyScope::Models).is_err());
        assert!(current_resolved().is_err());
    }

    /// 旧盘含非法 legacy bypass 条目时,boot 不得让全应用网络不可用。
    ///
    /// 2026-11-04(#172):旧版可能已把 URL / 端口 / 路径 / 下划线 / IDN 写进
    /// bypass。加载期整份拒绝 → 运行态 Unavailable → 除显式 direct_scopes
    /// 外的所有出口一起断网。运行态必须逐条忽略非法条目、保留合法条目。
    #[test]
    fn bootstrap_legacy_invalid_bypass_keeps_networking_and_drops_only_bad_entries() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let path = proxy_config_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{
              "enabled": true,
              "protocol": "http",
              "host": "proxy.internal",
              "port": 8080,
              "bypass": [
                "https://example.com",
                "example.com:443",
                "example.com/path",
                "my_host.internal",
                "例え.テスト",
                ".internal.example"
              ],
              "direct_scopes": [],
              "per_protocol": false,
              "http": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""},
              "https": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""},
              "socks5": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""}
            }"#,
        )
        .unwrap();
        let on_disk = std::fs::read(&path).unwrap();

        let ignored = bootstrap_at(dir.path(), Duration::from_secs(1), |_, _| Ok(None));

        // 只带数量的零内容报告:日志里不出现任何原始内网主机名。
        assert_eq!(ignored, 5, "非法条目必须逐条计数后忽略");
        // 其余网络不得因这一条历史遗留条目整体不可用。
        let resolved = current_resolved().expect("旧 bypass 不得让运行态整体不可用");
        assert!(resolved.config().enabled, "代理仍应生效");
        assert_eq!(
            resolved.config().bypass,
            vec![".internal.example".to_string()],
            "只保留合法条目,非法条目逐条丢弃"
        );
        assert!(build_reqwest12(reqwest::Client::builder()).is_ok());
        assert!(build_reqwest13(reqwest_13::Client::builder()).is_ok());
        // 盘上用户配置不被自动改写。
        assert_eq!(std::fs::read(&path).unwrap(), on_disk);
    }

    /// 旧盘非法 bypass 被兼容过滤后,设置快照透出**数量**(零内容)。
    ///
    /// 2026-11-04(#172 复审):只在 app_log 记数的话设置页看不到,用户以为
    /// 例外都生效了。快照只带条数 —— 绝不回显原始条目 / 内网主机名。
    #[test]
    fn legacy_bypass_ignored_count_is_exposed_without_raw_entries() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let path = proxy_config_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{
              "enabled": true,
              "protocol": "http",
              "host": "proxy.internal",
              "port": 8080,
              "bypass": [
                "https://legacy.example.com",
                "legacy.example.com:443",
                "legacy.example.com/path",
                "legacy_host.internal",
                "例え.テスト",
                ".keep.example.com"
              ],
              "direct_scopes": [],
              "per_protocol": false,
              "http": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""},
              "https": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""},
              "socks5": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""}
            }"#,
        )
        .unwrap();

        let persisted = load_persisted_snapshot_at(&path).unwrap();
        assert_eq!(persisted.legacy_bypass_ignored, 5, "只带条数");
        let snapshot = settings_snapshot(
            Ok(persisted),
            Err("runtime down".into()),
            None,
            AdvancedProxyPasswordPresence::default(),
        );
        assert_eq!(snapshot.legacy_bypass_ignored, 5);
        let json = serde_json::to_string(&snapshot).unwrap();
        for raw in [
            "legacy.example.com",
            "legacy_host.internal",
            "例え.テスト",
            "https://legacy.example.com",
        ] {
            assert!(
                !json.contains(raw),
                "快照不得回显被忽略的原始直连例外({raw}): {json}"
            );
        }
        // 合法条目仍在配置里(用户看得见自己还在生效的例外)。
        assert!(json.contains(".keep.example.com"), "{json}");
    }

    /// 用户显式保存按过滤后的列表整写 → 计数归零、盘上不再有非法条目。
    #[test]
    fn explicit_save_rewrites_filtered_bypass_and_clears_the_count() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let path = proxy_config_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{
              "enabled": false,
              "protocol": "http",
              "host": "",
              "port": 8080,
              "bypass": ["https://legacy.example.com", ".keep.example.com"],
              "direct_scopes": [],
              "per_protocol": false,
              "http": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""},
              "https": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""},
              "socks5": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""}
            }"#,
        )
        .unwrap();
        assert_eq!(
            load_persisted_snapshot_at(&path)
                .unwrap()
                .legacy_bypass_ignored,
            1
        );

        // 设置页读到的是过滤后的配置(非法条目已不在列表里)。
        let loaded = load_persisted_snapshot_at(&path).unwrap();
        assert_eq!(loaded.config.bypass, vec![".keep.example.com".to_string()]);

        // 用户显式保存 → 盘上按过滤后的列表整写,计数归零。
        let mut storage = SystemProxyStorage {
            path: path.clone(),
            region: Region::Cn,
            staging: false,
        };
        let saved = save_with(&mut storage, args(loaded.config.clone(), None, false)).unwrap();
        assert_eq!(saved.legacy_bypass_ignored, 0);
        assert_eq!(
            load_persisted_snapshot_at(&path)
                .unwrap()
                .legacy_bypass_ignored,
            0
        );
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            !on_disk.contains("legacy.example.com"),
            "显式保存后盘上不再保留非法直连例外: {on_disk}"
        );
    }

    #[test]
    fn bootstrap_corrupt_config_fails_closed_for_both_reqwest_versions() {
        let _guard = RuntimeGuard::new();

        bootstrap_with(
            || Err("corrupt proxy config".into()),
            || panic!("配置读取失败时不得访问 keychain"),
        );

        assert!(current_resolved().is_err());
        assert!(build_reqwest12(reqwest::Client::builder()).is_err());
        assert!(build_reqwest13(reqwest_13::Client::builder()).is_err());
    }

    #[test]
    fn bootstrap_disabled_auth_draft_is_direct_without_keychain() {
        let _guard = RuntimeGuard::new();
        let mut draft = authenticated_config();
        draft.enabled = false;
        let password_reads = Cell::new(0);

        bootstrap_with(
            || Ok(draft),
            || {
                password_reads.set(password_reads.get() + 1);
                Err("keychain denied".into())
            },
        );

        assert_eq!(password_reads.get(), 0);
        assert!(!current_public().unwrap().enabled);
        assert!(build_reqwest12(reqwest::Client::builder()).is_ok());
        assert!(build_reqwest13(reqwest_13::Client::builder()).is_ok());
    }

    #[test]
    fn interrupted_credential_commit_blocks_authenticated_boot_but_disabled_is_direct() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let path = proxy_config_path(dir.path());
        save_proxy_config_at(&path, &authenticated_config()).unwrap();
        // 模拟进程在更新B密码后、提交B配置前崩溃:盘上仍是A。
        write_credential_commit(&path, true).unwrap();
        bootstrap_at(dir.path(), Duration::from_secs(1), |_, _| {
            panic!("pending时不得把新密码发给旧端点")
        });
        assert!(current_resolved().is_err());
        let mut disabled = authenticated_config();
        disabled.enabled = false;
        save_proxy_config_at(&path, &disabled).unwrap();
        bootstrap_at(dir.path(), Duration::from_secs(1), |_, _| {
            panic!("disabled不得读Keychain")
        });
        assert!(!current_public().unwrap().enabled);
    }

    #[test]
    fn stalled_keychain_read_times_out_without_locking_disable_or_publishing_late() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let path = proxy_config_path(dir.path());
        save_proxy_config_at(&path, &authenticated_config()).unwrap();
        let flight = SecretReadFlight::default();
        let (release, waiting) = std::sync::mpsc::channel();
        let mut waiting = Some(waiting);
        bootstrap_at(dir.path(), Duration::from_millis(30), |_slot, timeout| {
            let waiting = waiting.take().unwrap();
            flight.run(timeout, move || {
                waiting.recv().unwrap();
                Ok(Some("late-secret".into()))
            })?
        });
        assert!(current_resolved().is_err());
        assert!(flight
            .run(Duration::from_millis(10), || panic!(
                "不可重复派无限读取线程"
            ))
            .is_err());
        // 设置页presence同一单飞闸立即返回未知。关闭只写配置,不取Keychain锁。
        let mut storage = SystemProxyStorage {
            path: path.clone(),
            region: Region::Cn,
            staging: false,
        };
        let disabled = save_with_file_lock(
            &mut storage,
            args(AppProxyConfig::default(), None, false),
            &proxy_lock_path(dir.path()),
        )
        .unwrap();
        assert!(!disabled.config.enabled);
        let committed_generation = generation();
        release.send(()).unwrap();
        // 旧worker没有publish权限;显式模拟迟到条件发布同样被代际闸拒绝。
        assert!(!kaya_core::net::proxy::finish_loading_if_current(
            committed_generation - 1,
            Ok(
                ResolvedProxyConfig::new(authenticated_config(), Some("late-secret".into()))
                    .unwrap()
            )
        ));
        assert_eq!(generation(), committed_generation);
        assert_eq!(load_proxy_config_at(&path).unwrap(), disabled.config);
        assert_eq!(current_public().unwrap(), disabled.config);
    }

    #[test]
    fn proxy_file_lock_is_exclusive_and_try_lock_recovers_after_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = proxy_lock_path(dir.path());
        assert_eq!(path, dir.path().join(".kaya").join("proxy.lock"));
        let mut first = ProxyFileLock::open(&path).unwrap();
        let guard = first.write().unwrap();
        let mut second = ProxyFileLock::open(&path).unwrap();

        assert!(second.try_write().is_err(), "同锁竞争必须 WouldBlock");
        drop(guard);
        let _acquired = second.try_write().unwrap();
    }

    #[test]
    fn bootstrap_lock_open_failure_installs_unavailable_before_password_read() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".kaya"), "file").unwrap();
        bootstrap_at(dir.path(), Duration::from_millis(50), |_, _| {
            panic!("锁打开失败不得读取password")
        });
        assert!(current_resolved().is_err());
    }

    #[test]
    fn bootstrap_lock_timeout_then_release_uses_latest_disk_snapshot() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let lock_path = proxy_lock_path(dir.path());
        let mut writer = ProxyFileLock::open(&lock_path).unwrap();
        let writer_guard = writer.write().unwrap();
        bootstrap_at(dir.path(), Duration::from_millis(30), |_, _| {
            panic!("锁超时不得读取password")
        });
        assert!(current_resolved().is_err());
        let mut new_config = authenticated_config();
        new_config.host = "new.proxy.internal".into();
        save_proxy_config_at(&proxy_config_path(dir.path()), &new_config).unwrap();
        drop(writer_guard);
        bootstrap_at(dir.path(), Duration::from_secs(1), |_, _| {
            Ok(Some("new-secret".into()))
        });
        assert_eq!(current_public().unwrap(), new_config);
        assert_eq!(current_resolved().unwrap().password(), Some("new-secret"));
    }

    #[test]
    fn bootstrap_rechecks_persisted_revision_after_credentials_return() {
        let _guard = RuntimeGuard::new();
        for credential in [
            Ok(Some("stale-secret".into())),
            Err("keychain denied after another instance saved".into()),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = proxy_config_path(dir.path());
            let mut config = authenticated_config();
            config.direct_scopes = vec![ProxyScope::Usage];
            save_proxy_config_at(&path, &config).unwrap();
            write_credential_commit(&path, false).unwrap();
            bootstrap_at(dir.path(), Duration::from_secs(1), |_, _| {
                // 即使端点配置同值,另一进程提交的新凭据revision也必须检测到。
                write_credential_commit(&path, false).unwrap();
                credential.clone()
            });
            assert!(current_resolved().is_err());
            assert!(
                kaya_core::net::proxy::current_resolved_for_scope(ProxyScope::Usage).is_err(),
                "第二份快照已变化时不得发布旧快照的直连范围"
            );
        }
    }

    #[test]
    fn bootstrap_advanced_auth_marker_recheck_error_fails_closed() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let path = proxy_config_path(dir.path());
        let mut config = advanced_config();
        config.direct_scopes = vec![ProxyScope::Usage];
        save_proxy_config_at(&path, &config).unwrap();

        bootstrap_at(dir.path(), Duration::from_secs(1), |_, _| {
            // 初次读取时 marker 不存在；Keychain 返回后让第二次读取失败。
            std::fs::create_dir_all(credential_path(&path)).unwrap();
            Ok(Some("advanced-secret".into()))
        });

        assert!(current_resolved().is_err());
        assert!(kaya_core::net::proxy::current_resolved_for_scope(ProxyScope::Usage).is_err());
    }

    #[test]
    fn bootstrap_semantically_invalid_config_does_not_activate_direct_scopes() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let path = proxy_config_path(dir.path());
        let mut config = authenticated_config();
        config.auth_enabled = false;
        config.direct_scopes = vec![ProxyScope::Models];
        save_proxy_config_at(&path, &config).unwrap();
        config.host.clear();
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();

        bootstrap_at(dir.path(), Duration::from_secs(1), |_, _| {
            panic!("语义校验失败不得读取 Keychain")
        });

        assert!(current_resolved().is_err());
        assert!(kaya_core::net::proxy::current_resolved_for_scope(ProxyScope::Models).is_err());
    }

    #[test]
    fn bootstrap_refuses_advanced_config_without_any_endpoint() {
        let _guard = RuntimeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let path = proxy_config_path(dir.path());
        let mut config = advanced_config();
        config.http.enabled = false;
        config.https.enabled = false;
        config.direct_scopes = vec![ProxyScope::Usage];
        // 绕过保存期校验,模拟手工编辑/旧版本写入的无出口配置。
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();

        bootstrap_at(dir.path(), Duration::from_secs(1), |_, _| {
            panic!("高级配置没有任何端点时不得读取 Keychain")
        });

        assert!(current_resolved().is_err());
        assert!(kaya_core::net::proxy::current_resolved_for_scope(ProxyScope::Usage).is_err());
    }

    #[test]
    fn bootstrap_source_has_real_fail_closed_pipeline_calls() {
        let source = include_str!("proxy_tauri.rs");
        let start = source
            .find("pub fn bootstrap(")
            .expect("bootstrap function");
        let pipeline = source[start..].split("#[cfg(test)]").next().unwrap();
        for call in [
            format!("{}{}", "install_", "loading("),
            format!("{}{}", "load_proxy_config_with_compat_", "at("),
            format!("{}{}", "secret_get_", "sync("),
            format!("{}{}", "ResolvedProxyConfig::", "new_with_passwords("),
            format!("{}{}", "finish_loading_with_direct_scopes_", "if_current("),
        ] {
            assert!(pipeline.contains(&call), "bootstrap 缺少真实调用 {call}");
        }
    }

    #[test]
    fn save_source_serializes_and_preflights_before_mutation() {
        let source = include_str!("proxy_tauri.rs");
        for call in [
            format!("{}{}", "PROXY_SAVE_LOCK.", "lock("),
            format!("{}{}", "build_reqwest12_", "with("),
            format!("{}{}", "build_reqwest13_", "with("),
        ] {
            assert!(source.contains(&call), "保存事务缺少 {call}");
        }
    }

    #[test]
    fn setup_bootstraps_proxy_before_any_network_client_and_registers_commands() {
        let source = include_str!("lib.rs");
        let setup = source
            .split(".setup(move |app| {")
            .nth(1)
            .expect("setup closure")
            .split(".invoke_handler")
            .next()
            .expect("setup body");
        let bootstrap = format!("{}{}", "proxy_tauri::", "bootstrap(");
        let bootstrap_at = setup
            .find(&bootstrap)
            .expect("setup 必须同步 bootstrap proxy");
        for namespace_store in ["state.staging.store(", "state.region.store("] {
            let at = setup.find(namespace_store).expect("namespace store");
            assert!(
                at < bootstrap_at,
                "proxy bootstrap 必须在 namespace 写入之后"
            );
        }
        for network_call in [
            "TavilyClient::new(",
            "spawn_initial_entitlement_fetch(",
            "spawn_background_refresh(",
            "spawn_channel_login_watchdog(",
            "spawn_remote_auth_watch(",
            "spawn_gateway_boot(",
            "UsageUploadState::production(",
            "spawn_usage_upload_worker(",
        ] {
            let at = setup
                .find(network_call)
                .unwrap_or_else(|| panic!("setup 缺少预期网络调用 {network_call}"));
            assert!(
                bootstrap_at < at,
                "proxy bootstrap 必须早于 {network_call}，不能留下 direct 窗口"
            );
        }
        for command in ["proxy_config_get,", "proxy_config_set,"] {
            assert!(source.contains(command), "invoke_handler 未注册 {command}");
        }
    }

    const PROXY_ENV_KEYS: [&str; 8] = [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
    ];

    /// Shell 隔离:保存（含校验 → keychain → 落盘 → install）全程只改
    /// 应用运行态,进程 env 逐键不变。用户 PTY / `run_shell` 的 env 快照
    /// 不经过这份配置。
    #[test]
    fn saving_proxy_config_never_touches_process_env() {
        let _guard = RuntimeGuard::new();
        let before = PROXY_ENV_KEYS.map(std::env::var_os);
        let mut fake = FakeStorage::default();
        save_with(
            &mut fake,
            args(authenticated_config(), Some("secret"), false),
        )
        .expect("save should succeed");
        assert_eq!(
            PROXY_ENV_KEYS.map(std::env::var_os),
            before,
            "保存代理配置不得写入进程 proxy env"
        );
    }

    /// source tripwire:命令层同样不得走「写 env / 给子进程注入 env /
    /// 改 shell profile」的形态。字面量用拼接形态,避免 include_str! 自匹配。
    #[test]
    fn proxy_command_layer_never_writes_shell_env() {
        let source = include_str!("proxy_tauri.rs");
        for baseline in [
            format!("{}{}", "pub fn boot", "strap("),
            format!("{}{}", "fn save", "_with("),
        ] {
            assert!(
                source.contains(&baseline),
                "tripwire 基线失效:proxy_tauri.rs 缺少 {baseline}"
            );
        }
        for forbidden in [
            format!("{}{}", "std::env::", "set_var("),
            format!("{}{}", "Command", "Builder"),
            format!("{}{}", "set_inherited_", "env("),
            format!("{}{}", "shell_", "profile"),
        ] {
            assert!(
                !source.contains(&forbidden),
                "proxy_tauri.rs 出现 Shell env 写入形态 {forbidden}:应用代理不得影响用户 Shell"
            );
        }
    }
}
