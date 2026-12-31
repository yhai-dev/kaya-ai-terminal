//! 网关存储层(Phase 1 Task 1):config / token.key / token-map / owner 四份
//! 小文件的读写与权限纪律。
//!
//! 落盘纪律与仓库既有域一致:
//! - 目录经 `data_root::create_dir_all_0700` 建(Unix 0o700);
//! - 文件复用 `memory::store::write_atomic_0600`(同目录 .tmp → fsync →
//!   rename 原子写,OpenOptions 创建期 0o600 + fchmod 收紧,与
//!   audit/io.rs:149-166 同款纪律);
//! - 展示与应用构造的读取容错。启动监听时严格校验签名钥和用户令牌表。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// 默认监听端口:避开 15721 / 3456 / 8787 / 11434 等常见本地端口。
pub const DEFAULT_PORT: u16 = 19737;
/// 入站占位 token 前缀(形态校验见 `is_placeholder`)。
pub const PLACEHOLDER_PREFIX: &str = "kayagw_";
/// 流式空闲看门狗默认值(2026-10-20 批次一 §6.1,spec §7.2):上游响应流
/// 帧间隔上限(秒)—— 超过此时长仍未收到任何字节即中止读取并向 agent 发
/// 协议终结信号(替代无限挂死)。SSE 流可能整体分钟级,但**帧间隔**正常
/// 只有百毫秒级,120s 远超真实慢流;调小只影响挂死恢复速度。
pub const DEFAULT_STREAM_IDLE_TIMEOUT_SECS: u64 = 120;

fn default_port() -> u16 {
    DEFAULT_PORT
}

/// 网关配置(`~/.kaya/gateway/config.json`)。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GatewayConfig {
    /// 外部客户端访问许可，兼作旧版的监听开关。默认只允许内部能力。
    #[serde(default)]
    pub enabled: bool,
    /// 桌面内部监听意图。常驻网关模式下默认开启，缺失或遗留 `Some(false)` 在迁移与启动时收敛为 `Some(true)`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_enabled: Option<bool>,
    #[serde(default = "default_port")]
    pub port: u16,
    /// agent_id → 入站占位 token(kayagw_<agent_id>_<16 alnum>)。
    #[serde(default)]
    pub tokens: BTreeMap<String, String>,
    /// D1/§16-E2(2026-10-14 严格边界改义):claude-code 不由 kaya 托管
    /// (排除)—— 路由不投影(build_route_snapshot 跳过),配置期望态 =
    /// Revoke(撤除 kaya 标记键,不动用户自有配置)。字段保留仅为配置兼容。
    #[serde(default)]
    pub claude_direct: bool,
    /// §16-E1:未知路径 strict 拒绝(独立开关,默认 false = 透传 + warn)。
    #[serde(default)]
    pub strict_unknown: bool,
    /// 网关 scrub 档位(2026-10-14 复审 Important-4 收口):前端档位名
    /// (strict | balanced | aggressive)持久化 —— 此前档位只在壳层内存
    /// (构造即 Strict 默认),前端仅变更时推送,重启后网关恒回 Strict。
    /// None = 从未设置 → 构造期回退网关默认档 **Rust Minimal**(只自动
    /// 改写明确 secret,PII 不自动改写;前端档位名为 `strict`,与 Rust
    /// 枚举语义相反 —— 见 `ScrubLevel::frontend_name_to_scrub_level`)。
    #[serde(default)]
    pub scrub_level: Option<String>,
    /// 网关档位解耦标志(2026-10-22):解耦前网关档位不是独立设置 ——
    /// boot 与「通用」tab 保存都把聊天档 `store.scrubLevel` 推给网关
    /// (网关面板只是只读镜像),故一切早于本字段的 `scrub_level` 持久值
    /// 都是推档 artifact,**没有任何用户显式选择过网关档位**。首个含本
    /// 字段的版本在 init 把 `scrub_level` 一次性改写为当前默认档并置
    /// 本标志;此后 `scrub_level` 是网关独立设置(SettingsGateway
    /// select 直改,不再跟随聊天档;用户输入 guard 固定 aggressive,工具输出默认 aggressive
    /// 且可在通用页调整)。
    ///
    /// **本字段是「迁移跑过没有」的第一判据,但不是唯一判据**(2026-10-24
    /// 台账 #88 补版本戳):旧版二进制的 serde 反序列化会**丢弃未知字段**
    /// (本字段在旧 struct 里不存在),旧版一旦写回 config(任一 `set_flags` /
    /// 启停 / 惰性签发 token)就不会把它写回去 —— 单靠布尔标志,「新版 →
    /// 降级运行过且写过 config → 再升回新版」会重跑一次性迁移,把用户显式
    /// 选过的网关档位(典型 `aggressive`)冲回 `balanced`。
    ///
    /// 补的版本戳**不能放进 config.json**:旧版会连它一起丢弃,判据照样
    /// 失效。版本戳落在**旧版不会碰的独立文件**里(见
    /// [`MigrationState`] / `load_migration_state`),它跨「降级 → 升级」
    /// 存活;本字段与之**互补**:标志说「这份文件是新版写的」,版本戳说
    /// 「迁移至少在这台机器上跑过一次」。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrub_level_decoupled: Option<bool>,
    /// 流式空闲看门狗(2026-10-20 批次一 §6.1,spec §7.2):None = 缺省
    /// [`DEFAULT_STREAM_IDLE_TIMEOUT_SECS`];持久化与 `scrub_level` 同机制,
    /// `gateway_set_flags` 更新后经重推快照对**新连接**生效(既有在途连接
    /// 不中断 —— handler 全程持本次请求的快照代)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_timeout_secs: Option<u64>,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            app_enabled: None,
            port: DEFAULT_PORT,
            tokens: BTreeMap::new(),
            claude_direct: false,
            strict_unknown: false,
            scrub_level: None,
            scrub_level_decoupled: None,
            stream_idle_timeout_secs: None,
        }
    }
}

impl GatewayConfig {
    /// 内部监听默认常驻，保证内置对话与安全网关能力可用；
    /// `enabled` 专用于外部客户端与编程 Agent 访问授权。
    pub fn listener_enabled(&self) -> bool {
        self.app_enabled.unwrap_or(true)
    }
}

/// 网关存储目录:`<home>/.kaya/gateway/`。
fn gateway_dir(home: &Path) -> PathBuf {
    home.join(".kaya").join("gateway")
}

/// 0o700 建目录 + 0o600 原子写的统一出口。
fn write_secure(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        crate::data_root::create_dir_all_0700(parent)?;
    }
    crate::memory::store::write_atomic_0600(path, bytes)
        .map_err(|e| format!("write {} failed: {e}", path.display()))
}

/// 读 config;缺文件 / 损坏一律回退 Default(不报错)。
pub fn load_config(home: &Path) -> GatewayConfig {
    let path = gateway_dir(home).join("config.json");
    let Ok(bytes) = fs::read(&path) else {
        return GatewayConfig::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// 写 config(0o600 原子写)。
pub fn save_config(home: &Path, cfg: &GatewayConfig) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(cfg).map_err(|e| e.to_string())?;
    write_secure(&gateway_dir(home).join("config.json"), &bytes)
}

/// 「档位解耦」一次性迁移的版本号(2026-10-24,台账 2026-10-22 #88)。
///
/// 版本号单调递增:每引入一次**会改写用户可见设置**的一次性迁移就 +1,
/// 并把对应迁移登记进 [`MigrationState::version`]。判据是
/// `version >= 本迁移的版本号`。
pub const MIGRATION_SCRUB_LEVEL_DECOUPLED: u32 = 1;
/// PR 预发布曾用此版本自动开启旧版的外部访问开关。
pub const MIGRATION_LEGACY_SHARED_GATEWAY_DEFAULT_ON: u32 = 2;
/// 桌面内部监听默认开启，外部权限沿用迁移前已有选择。
pub const MIGRATION_CHAT_GATEWAY_DEFAULT_ON: u32 = 3;

/// 一次性迁移的完成状态(`~/.kaya/gateway/migrations.json`)。
///
/// **为什么不在 config.json 里放版本戳**:旧版二进制的 serde 反序列化会
/// **丢弃未知字段**,写回时也不再序列化 —— 任何加进 config.json 的新字段
/// 都会在「降级运行旧版且旧版写过 config」之后消失,新版照样认不出「这份
/// 文件被旧版写过」,版本戳形同虚设。独立文件是旧版**完全不会碰**的存储
/// 面(它只认 config.json / token.key / token-map.json / owner.json),
/// 因此能跨「降级 → 升级」存活。
///
/// 内容零用户数据(只有一个整数版本号),不涉及隐私面。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct MigrationState {
    /// 已完成的一次性迁移的最高版本号(0 = 一次都没跑过)。
    pub version: u32,
}

/// 迁移状态文件路径(`~/.kaya/gateway/migrations.json`)。
pub fn migration_state_path(home: &Path) -> PathBuf {
    gateway_dir(home).join("migrations.json")
}

/// 读迁移状态;缺文件 / 损坏 → version 0(= 一次都没跑过,走迁移)。
pub fn load_migration_state(home: &Path) -> MigrationState {
    let Ok(bytes) = fs::read(migration_state_path(home)) else {
        return MigrationState::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// 写迁移状态(0o600 原子写)。写盘失败由调用方按 best-effort 处置
/// (迁移判据退化为「下个版本再试」,不阻断构造)。
pub fn save_migration_state(home: &Path, state: &MigrationState) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    write_secure(&migration_state_path(home), &bytes)
}

/// HMAC 签名钥(`~/.kaya/gateway/token.key`):首启生成 32B 随机,
/// base64 落盘 0o600;两次调用同值。文件存在但损坏(解不出 32B)
/// 属异常状态,报错而非静默重生成 —— 静默换钥会让已签发的派生
/// token 全部失效且无任何痕迹。
pub fn token_key(home: &Path) -> Result<[u8; 32], String> {
    use base64::Engine as _;
    let path = gateway_dir(home).join("token.key");
    let mut existing = fs::read_to_string(&path);
    let _init_guard = if existing
        .as_ref()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        let guard = lock_owner(home)?;
        // 另一个实例可能已经生成并持久化签名钥。
        existing = fs::read_to_string(&path);
        Some(guard)
    } else {
        None
    };
    match existing {
        Ok(raw) => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(raw.trim())
                .map_err(|e| format!("token.key base64 损坏: {e}"))?;
            bytes
                .try_into()
                .map_err(|v: Vec<u8>| format!("token.key 长度异常: 期望 32B, 实际 {}B", v.len()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // 两个 uuid v4 拼 32 字节(uuid 是既有 dep,不引 rand)。
            let mut key = [0u8; 32];
            key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            write_secure(
                &path,
                base64::engine::general_purpose::STANDARD
                    .encode(key)
                    .as_bytes(),
            )?;
            Ok(key)
        }
        Err(e) => Err(format!("read token.key failed: {e}")),
    }
}

/// 读用户令牌映射(`~/.kaya/gateway/token-map.json`):[(真值, 令牌)]。
/// 缺文件 / 损坏 → 空表。
pub fn load_user_token_map(home: &Path) -> Vec<(String, String)> {
    load_user_token_map_checked(home).unwrap_or_default()
}

const TOKEN_MAP_LOAD_FAILED: &str = "gateway_token_map_load_failed";

/// 供启动监听和编辑器使用。只有令牌表文件确实缺失时才使用空表。
pub fn load_user_token_map_checked(home: &Path) -> Result<Vec<(String, String)>, String> {
    let path = gateway_dir(home).join("token-map.json");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && path
                    .symlink_metadata()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(Vec::new());
        }
        Err(_) => return Err(TOKEN_MAP_LOAD_FAILED.into()),
    };
    serde_json::from_slice(&bytes).map_err(|_| TOKEN_MAP_LOAD_FAILED.into())
}

/// 写用户令牌映射(0o600 原子写 —— 含真实凭证,权限必须收紧)。
pub fn save_user_token_map(home: &Path, map: &[(String, String)]) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(map).map_err(|e| e.to_string())?;
    write_secure(&gateway_dir(home).join("token-map.json"), &bytes)
}

/// 惰性签发 agent 入站占位 token:已存在则复用,否则生成
/// `kayagw_<agent_id>_<rand16>` 并记入 cfg(调用方负责 save)。
pub fn ensure_placeholder_token(cfg: &mut GatewayConfig, agent_id: &str) -> String {
    if let Some(tok) = cfg.tokens.get(agent_id) {
        return tok.clone();
    }
    let rand16 = &uuid::Uuid::new_v4().simple().to_string()[..16];
    let tok = format!("{PLACEHOLDER_PREFIX}{agent_id}_{rand16}");
    cfg.tokens.insert(agent_id.to_string(), tok.clone());
    tok
}

/// 占位 token 形态校验:kayagw_ 前缀。
pub fn is_placeholder(token: &str) -> bool {
    token.starts_with(PLACEHOLDER_PREFIX)
}

/// owner 锁文件(`~/.kaya/gateway/owner.json`):桌面 app 与 CLI 可能同时
/// 在线,谁先把默认端口占住谁当网关;另一方看到活 pid 即退让自己的
/// 监听(直连 fallback)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnerFile {
    pub variant: String,
    pub pid: u32,
    pub port: u16,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log_lease: Option<String>,
}

#[derive(Debug)]
pub enum OwnerClaim {
    Acquired,
    BlockedBy { variant: String, pid: u32 },
    Failed(String),
}

fn lock_owner(home: &Path) -> Result<crate::agents::config_lock::ConfigPathGuard, String> {
    let dir = gateway_dir(home);
    crate::data_root::create_dir_all_0700(&dir)?;
    crate::agents::config_lock::acquire(&dir.join("owner.json"))
}

/// 共享设置写入与 owner 认领使用同一固定 inode，先判定归属再写盘。
pub fn with_owner_authority<T>(
    home: &Path,
    variant: &str,
    write: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let _owner = lock_owner(home)?;
    if let Some(owner) = blocking_owner(home, variant) {
        return Err(format!("gateway_owner_blocked:{}", owner.variant));
    }
    write()
}

/// 监听器的日志写票，脱离监听器调度的后台写盘也须沿用原票。
pub struct LogOwner {
    home: PathBuf,
    variant: String,
    lease: String,
}

impl LogOwner {
    /// 复验和追加/压实共用 owner 锁，停用释放、接管或清除不能插在中间。
    pub(super) fn write(&self, write: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<()> {
        let _owner = lock_owner(&self.home).map_err(std::io::Error::other)?;
        let path = gateway_dir(&self.home).join("owner.json");
        if read_owner(&path)?.is_some_and(|owner| {
            owner.pid == std::process::id()
                && owner.variant == self.variant
                && owner.log_lease.as_deref() == Some(self.lease.as_str())
        }) {
            write()?;
        }
        Ok(())
    }
}

/// 开始新监听时换票，即使上一次监听因停用失败保留了同一进程的标记。
pub fn begin_log_owner(home: &Path, variant: &str) -> Result<LogOwner, String> {
    let _guard = lock_owner(home)?;
    let dir = gateway_dir(home);
    let path = dir.join("owner.json");
    let mut owner = read_owner(&path)
        .map_err(|_| "owner_read_failed")?
        .filter(|owner| owner.variant == variant && owner.pid == std::process::id())
        .ok_or("gateway_owner_missing")?;
    let lease = uuid::Uuid::new_v4().to_string();
    owner.log_lease = Some(lease.clone());
    write_secure(
        &path,
        &serde_json::to_vec_pretty(&owner).map_err(|e| e.to_string())?,
    )?;

    // 中间的 owner 可能改过日志；新监听从盘面重新建立计数。
    super::privacy_log::invalidate_count_cache(&dir);
    super::request_log::invalidate_count_cache(&dir);
    super::compatibility_log::invalidate_count_cache(&dir);
    Ok(LogOwner {
        home: home.to_path_buf(),
        variant: variant.to_string(),
        lease,
    })
}

/// 检查存活归属、原子写入 owner 标记在同一跨进程事务中。
/// 同进程同 variant 可在监听就绪后写回实际端口。
pub fn claim_owner(home: &Path, variant: &str, port: u16) -> OwnerClaim {
    let _guard = match lock_owner(home) {
        Ok(guard) => guard,
        Err(error) => return OwnerClaim::Failed(error),
    };
    if let Some(owner) = blocking_owner(home, variant) {
        return OwnerClaim::BlockedBy {
            variant: owner.variant,
            pid: owner.pid,
        };
    }
    let owner = OwnerFile {
        variant: variant.to_string(),
        pid: std::process::id(),
        port,
        started_at: chrono::Local::now().to_rfc3339(),
        log_lease: current_owner(home)
            .filter(|owner| owner.variant == variant && owner.pid == std::process::id())
            .and_then(|owner| owner.log_lease),
    };
    match serde_json::to_vec_pretty(&owner)
        .map_err(|e| e.to_string())
        .and_then(|bytes| write_secure(&gateway_dir(home).join("owner.json"), &bytes))
    {
        Ok(()) => OwnerClaim::Acquired,
        Err(error) => OwnerClaim::Failed(error),
    }
}

/// 仅持有标记的进程和 variant 能释放 owner。一次短暂的共享事务不能
/// 让已停的网关继续阻塞接管；锁忙时在同一调用内再等一次。
pub fn release_owner(home: &Path, variant: &str) -> Result<(), String> {
    let _guard = match lock_owner(home) {
        Err(error) if error == "config_lock_busy" => lock_owner(home)?,
        result => result?,
    };
    let path = gateway_dir(home).join("owner.json");
    let owner = read_owner(&path).map_err(|_| "owner_read_failed")?;
    if owner.is_some_and(|owner| owner.variant == variant && owner.pid == std::process::id()) {
        match fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err("owner_remove_failed".into());
            }
            _ => {}
        }
    }
    Ok(())
}

fn read_owner(path: &Path) -> std::io::Result<Option<OwnerFile>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// 当前 owner;无文件 / 损坏 → None(损坏按「无人认领」处理,与
/// load_config 的容错纪律一致,claim 时会覆写)。
pub fn current_owner(home: &Path) -> Option<OwnerFile> {
    read_owner(&gateway_dir(home).join("owner.json"))
        .ok()
        .flatten()
}

/// 状态展示用(T9 壳层 get_status 的 `blocked_by`):owner 被**活着的**
/// 异 variant 持有时返回该 owner(§14.5「开关置灰 + tooltip」的数据源)。
/// 与 `claim_owner` 的 BlockedBy 判定同语义,但**无副作用**(不写
/// owner.json、不清理 stale)—— 纯观测入口。
pub fn blocking_owner(home: &Path, variant: &str) -> Option<OwnerFile> {
    let owner = current_owner(home)?;
    ((owner.variant != variant || owner.pid != std::process::id()) && pid_alive(owner.pid))
        .then_some(owner)
}

/// pid 存活检测。unix:kill(pid, 0) 语义 —— ESUCCESS / EPERM = 活,
/// ESRCH = 死,其余错误保守按活处理(避免误判 stale 导致双实例同占
/// 端口)。windows:sysinfo 进程快照查找(与 agents/running.rs 同款
/// 最小刷新)。
#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None) {
        Ok(()) => true,
        Err(nix::errno::Errno::ESRCH) => false,
        Err(_) => true,
    }
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, RefreshKind, System};
    let sys = System::new_with_specifics(
        RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing()),
    );
    sys.process(Pid::from_u32(pid)).is_some()
}

#[cfg(not(any(unix, windows)))]
fn pid_alive(_pid: u32) -> bool {
    // 无探测手段的平台按「死」处理:允许接管,与 fail-open 的启动
    // 语义一致(最坏情况是 bind 端口冲突时报错退出,可诊断)。
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trip_and_perms() {
        let t = tempfile::tempdir().unwrap();
        let mut cfg = GatewayConfig::default();
        cfg.enabled = true;
        let tok = ensure_placeholder_token(&mut cfg, "kimi-code");
        assert!(tok.starts_with("kayagw_kimi-code_"));
        save_config(t.path(), &cfg).unwrap();
        let back = load_config(t.path());
        assert_eq!(back, cfg);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(t.path().join(".kaya/gateway/config.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn corrupt_config_falls_back_to_default() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".kaya/gateway");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), b"\xff\xfe not json {{{").unwrap();
        assert_eq!(load_config(t.path()), GatewayConfig::default());
    }

    /// 复审 Important-4(2026-10-14):scrub_level 持久化 —— 旧版 config
    /// (无该字段)反序列化为 None(serde default 向后兼容),写读后
    /// round-trip 保持。
    #[test]
    fn scrub_level_field_is_backward_compatible() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".kaya/gateway");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), r#"{"enabled":true,"port":19737}"#).unwrap();
        let cfg = load_config(t.path());
        assert!(cfg.enabled);
        assert_eq!(cfg.scrub_level, None, "旧 config 无字段 → None");
        let mut cfg = GatewayConfig::default();
        cfg.scrub_level = Some("balanced".to_string());
        save_config(t.path(), &cfg).unwrap();
        assert_eq!(
            load_config(t.path()).scrub_level.as_deref(),
            Some("balanced")
        );
    }

    /// 2026-10-20 批次一(§7.2):stream_idle_timeout_secs 持久化 ——
    /// 旧版 config(无该字段)反序列化为 None(serde default 向后兼容),
    /// 写读 round-trip 保持。
    #[test]
    fn stream_idle_timeout_field_is_backward_compatible() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".kaya/gateway");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), r#"{"enabled":true,"port":19737}"#).unwrap();
        let cfg = load_config(t.path());
        assert!(cfg.enabled);
        assert_eq!(
            cfg.stream_idle_timeout_secs, None,
            "旧 config 无字段 → None"
        );
        let mut cfg = GatewayConfig::default();
        assert_eq!(cfg.stream_idle_timeout_secs, None);
        assert_eq!(DEFAULT_STREAM_IDLE_TIMEOUT_SECS, 120);
        cfg.stream_idle_timeout_secs = Some(300);
        save_config(t.path(), &cfg).unwrap();
        assert_eq!(load_config(t.path()).stream_idle_timeout_secs, Some(300));
        // 缺省不写盘(None 时字段不出现在 JSON 里 —— 旧版读回不受影响)。
        let none_cfg = GatewayConfig {
            enabled: true,
            ..GatewayConfig::default()
        };
        save_config(t.path(), &none_cfg).unwrap();
        let raw = std::fs::read_to_string(dir.join("config.json")).unwrap();
        assert!(
            !raw.contains("stream_idle_timeout_secs"),
            "None 字段不得落盘: {raw}"
        );
    }

    #[test]
    fn owner_stale_pid_is_taken_over() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".kaya/gateway");
        std::fs::create_dir_all(&dir).unwrap();
        // 手写一个 owner.json,pid 填必然不存在的 4194303
        std::fs::write(
            dir.join("owner.json"),
            r#"{"variant":"kaya","pid":4194303,"port":19737,"started_at":"2026-10-13T00:00:00+00:00"}"#,
        )
        .unwrap();
        // stale pid → 接管
        match claim_owner(t.path(), "kaya", 19737) {
            OwnerClaim::Acquired => {}
            other => panic!("stale pid must be taken over, got {other:?}"),
        }
        // 再 claim 同 variant → Acquired
        match claim_owner(t.path(), "kaya", 19737) {
            OwnerClaim::Acquired => {}
            other => panic!("same variant re-claim must succeed, got {other:?}"),
        }
        // 另一 variant → BlockedBy
        match claim_owner(t.path(), "kaya-cli", 19737) {
            OwnerClaim::BlockedBy { variant, .. } => assert_eq!(variant, "kaya"),
            other => panic!("other variant must be blocked, got {other:?}"),
        }
    }

    #[test]
    fn owner_claim_requires_durable_marker() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".kaya/gateway");
        std::fs::create_dir_all(dir.join("owner.json.tmp")).unwrap();
        assert!(
            !matches!(claim_owner(t.path(), "kaya", 19737), OwnerClaim::Acquired),
            "未能持久化 owner 时不能开始监听"
        );
        assert!(current_owner(t.path()).is_none());
    }

    #[test]
    fn log_owner_stops_writes_after_release_and_listener_restart() {
        let app_home = tempfile::tempdir().unwrap();
        let home = app_home.path();
        assert!(matches!(
            claim_owner(home, "kaya", 19737),
            OwnerClaim::Acquired
        ));
        let old = begin_log_owner(home, "kaya").unwrap();
        assert!(matches!(
            claim_owner(home, "kaya", 19738),
            OwnerClaim::Acquired
        ));
        let path = gateway_dir(home).join("synthetic-log");
        old.write(|| fs::write(&path, b"prior owner")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"prior owner");

        release_owner(home, "kaya").unwrap();
        assert!(matches!(
            claim_owner(home, "successor", 19737),
            OwnerClaim::Acquired
        ));
        with_owner_authority(home, "successor", || {
            fs::write(&path, b"").map_err(|error| error.to_string())
        })
        .unwrap();
        old.write(|| fs::write(&path, b"late write")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"");

        release_owner(home, "successor").unwrap();
        old.write(|| fs::write(&path, b"late write")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"");

        assert!(matches!(
            claim_owner(home, "kaya", 19737),
            OwnerClaim::Acquired
        ));
        let restarted = begin_log_owner(home, "kaya").unwrap();
        restarted
            .write(|| fs::write(&path, b"current owner"))
            .unwrap();
        old.write(|| fs::write(&path, b"late write")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"current owner");

        // 失败的停用可留下同一 PID 的旧标记。新的监听世代仍须使旧写票失效。
        let replacement = begin_log_owner(home, "kaya").unwrap();
        replacement
            .write(|| fs::write(&path, b"replacement"))
            .unwrap();
        restarted.write(|| fs::write(&path, b"late write")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
    }

    #[test]
    fn log_owner_holds_authority_until_the_write_completes() {
        let app_home = tempfile::tempdir().unwrap();
        let home = app_home.path();
        assert!(matches!(
            claim_owner(home, "kaya", 19737),
            OwnerClaim::Acquired
        ));
        let lease = begin_log_owner(home, "kaya").unwrap();
        let owner_path = gateway_dir(home).join("owner.json");
        lease
            .write(|| {
                let error = std::thread::scope(|threads| {
                    threads
                        .spawn(|| {
                            crate::agents::config_lock::acquire_until(
                                &owner_path,
                                std::time::Instant::now(),
                            )
                            .err()
                        })
                        .join()
                        .unwrap()
                });
                assert_eq!(error.as_deref(), Some("config_lock_busy"));
                Ok(())
            })
            .unwrap();
        release_owner(home, "kaya").unwrap();
        assert!(current_owner(home).is_none());
    }

    #[test]
    fn competing_owner_claims_are_serialized() {
        let t = tempfile::tempdir().unwrap();
        let start = std::sync::Barrier::new(2);
        let claims = std::thread::scope(|threads| {
            let claim = |variant| {
                start.wait();
                claim_owner(t.path(), variant, 19737)
            };
            let first = threads.spawn(move || claim("kaya"));
            let second = threads.spawn(move || claim("kaya-dev"));
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(
            claims
                .iter()
                .filter(|claim| matches!(claim, OwnerClaim::Acquired))
                .count(),
            1
        );
        let owner = current_owner(t.path()).unwrap();
        assert!(claims.iter().any(|claim| matches!(claim, OwnerClaim::BlockedBy { variant, .. } if *variant == owner.variant)));
    }

    #[cfg(unix)]
    #[test]
    fn another_live_pid_cannot_renew_or_release_same_variant_owner() {
        let t = tempfile::tempdir().unwrap();
        let pid = nix::unistd::getppid().as_raw() as u32;
        let owner = OwnerFile {
            variant: "kaya".into(),
            pid,
            port: 19737,
            started_at: "legacy".into(),
            log_lease: None,
        };
        write_secure(
            &gateway_dir(t.path()).join("owner.json"),
            &serde_json::to_vec(&owner).unwrap(),
        )
        .unwrap();
        assert!(
            matches!(claim_owner(t.path(), "kaya", 19738), OwnerClaim::BlockedBy { pid: blocked, .. } if blocked == pid)
        );
        release_owner(t.path(), "kaya").unwrap();
        assert_eq!(current_owner(t.path()).unwrap().port, 19737);
    }

    #[test]
    fn blocking_owner_observes_live_foreign_variant_only() {
        let t = tempfile::tempdir().unwrap();
        // 无 owner → None
        assert!(blocking_owner(t.path(), "kaya").is_none());
        // 本 variant 持有 → None(自己不算阻塞)
        match claim_owner(t.path(), "kaya", 19737) {
            OwnerClaim::Acquired => {}
            other => panic!("first claim must succeed, got {other:?}"),
        }
        assert!(blocking_owner(t.path(), "kaya").is_none());
        // 活着的异 variant(本进程 pid)→ Some
        let owner = blocking_owner(t.path(), "kaya-cli").expect("live foreign variant blocks");
        assert_eq!(owner.variant, "kaya");
        // stale pid 的异 variant → None(与 claim 的接管语义一致)
        let dir = t.path().join(".kaya/gateway");
        std::fs::write(
            dir.join("owner.json"),
            r#"{"variant":"kaya-old","pid":4194303,"port":19737,"started_at":"2026-10-13T00:00:00+00:00"}"#,
        )
        .unwrap();
        assert!(blocking_owner(t.path(), "kaya-cli").is_none());
    }

    #[test]
    fn token_key_stable_and_0600() {
        let t = tempfile::tempdir().unwrap();
        let k1 = token_key(t.path()).unwrap();
        let k2 = token_key(t.path()).unwrap();
        assert_eq!(k1, k2, "两次调用必须同值");
        assert_eq!(k1.len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(t.path().join(".kaya/gateway/token.key"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn concurrent_boot_reads_the_same_first_token_key() {
        let t = tempfile::tempdir().unwrap();
        let start = std::sync::Barrier::new(2);
        let (first, second) = std::thread::scope(|threads| {
            let load = || {
                start.wait();
                token_key(t.path()).unwrap()
            };
            let first = threads.spawn(load);
            let second = threads.spawn(load);
            (first.join().unwrap(), second.join().unwrap())
        });
        assert!(first == second, "两个调用应读取同一把签名钥");
        assert!(
            first == token_key(t.path()).unwrap(),
            "两次读取与盘上密钥一致"
        );
    }

    #[test]
    fn user_token_map_round_trip() {
        let t = tempfile::tempdir().unwrap();
        assert!(load_user_token_map(t.path()).is_empty());
        let map = vec![
            ("sk-real-secret-1".to_string(), "kayagw_tok_aaa".to_string()),
            ("sk-real-secret-2".to_string(), "kayagw_tok_bbb".to_string()),
        ];
        save_user_token_map(t.path(), &map).unwrap();
        assert_eq!(load_user_token_map(t.path()), map);
        // 损坏文件 → 空表(不报错,与 load_config 同纪律)
        std::fs::write(t.path().join(".kaya/gateway/token-map.json"), b"garbage").unwrap();
        assert!(load_user_token_map(t.path()).is_empty());
    }

    #[test]
    fn placeholder_token_is_lazy_and_stable() {
        let mut cfg = GatewayConfig::default();
        let t1 = ensure_placeholder_token(&mut cfg, "claude-code");
        let t2 = ensure_placeholder_token(&mut cfg, "claude-code");
        assert_eq!(t1, t2, "同 agent 重复签发必须复用既有 token");
        assert!(is_placeholder(&t1));
        assert!(!is_placeholder("sk-real-key"));
    }

    #[test]
    fn release_owner_only_releases_own_variant() {
        let t = tempfile::tempdir().unwrap();
        match claim_owner(t.path(), "kaya", 19737) {
            OwnerClaim::Acquired => {}
            other => panic!("first claim must succeed, got {other:?}"),
        }
        release_owner(t.path(), "kaya-cli").unwrap();
        assert!(current_owner(t.path()).is_some(), "他人 release 不得生效");
        release_owner(t.path(), "kaya").unwrap();
        assert!(current_owner(t.path()).is_none());
    }

    #[test]
    fn release_owner_survives_transient_lock_contention() {
        let t = tempfile::tempdir().unwrap();
        assert!(matches!(
            claim_owner(t.path(), "kaya", 19737),
            OwnerClaim::Acquired
        ));
        let guard = lock_owner(t.path()).unwrap();
        let (started, release_started) = std::sync::mpsc::channel();
        std::thread::scope(|threads| {
            let cleanup = threads.spawn(|| {
                started.send(()).unwrap();
                release_owner(t.path(), "kaya")
            });
            release_started.recv().unwrap();
            // 超过普通共享配置事务的 2s 锁等待，随后模拟对端提交完成。
            std::thread::sleep(std::time::Duration::from_secs(3));
            drop(guard);
            cleanup.join().unwrap().unwrap();
        });
        assert!(matches!(
            claim_owner(t.path(), "successor", 19737),
            OwnerClaim::Acquired
        ));
    }

    /// 迁移版本戳(2026-10-24,台账 2026-10-22 #88):缺文件 / 损坏 → 版本 0
    /// (= 一次都没跑过 → 走迁移);写后读回一致;权限 0o600。
    #[test]
    fn migration_state_round_trip_and_tolerant_read() {
        let t = tempfile::tempdir().unwrap();
        // 缺文件 → version 0。
        assert_eq!(load_migration_state(t.path()).version, 0);
        // 写 → 读回。
        let state = MigrationState {
            version: MIGRATION_SCRUB_LEVEL_DECOUPLED,
        };
        save_migration_state(t.path(), &state).unwrap();
        assert_eq!(load_migration_state(t.path()), state);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(migration_state_path(t.path()))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // 损坏 → 回退 version 0(不报错,与 load_config 同纪律)。
        std::fs::write(migration_state_path(t.path()), b"garbage").unwrap();
        assert_eq!(load_migration_state(t.path()).version, 0);
    }

    /// 迁移版本戳文件必须**独立于 config.json**:旧版二进制不认识
    /// config.json 里的新字段(会丢弃),但它压根不碰这个文件 —— 版本戳
    /// 因此能跨「降级运行旧版 → 升回新版」存活(判据的核心)。
    #[test]
    fn migration_state_lives_outside_config_json() {
        let t = tempfile::tempdir().unwrap();
        save_migration_state(
            t.path(),
            &MigrationState {
                version: MIGRATION_SCRUB_LEVEL_DECOUPLED,
            },
        )
        .unwrap();
        // 模拟旧版二进制写回 config.json(只认旧字段 → 新字段被丢弃)。
        let mut legacy = GatewayConfig::default();
        legacy.scrub_level = Some("aggressive".to_string());
        legacy.scrub_level_decoupled = None;
        save_config(t.path(), &legacy).unwrap();
        // config.json 里标志没了,版本戳还在 → 新版认得出「迁移跑过了」。
        assert_eq!(load_config(t.path()).scrub_level_decoupled, None);
        assert_eq!(
            load_migration_state(t.path()).version,
            MIGRATION_SCRUB_LEVEL_DECOUPLED
        );
    }

    #[test]
    fn scoped_gateway_migration_constant_and_round_trip() {
        assert_eq!(MIGRATION_LEGACY_SHARED_GATEWAY_DEFAULT_ON, 2);
        assert_eq!(MIGRATION_CHAT_GATEWAY_DEFAULT_ON, 3);
        assert!(!GatewayConfig::default().enabled);
        let t = tempfile::tempdir().unwrap();
        let state = MigrationState {
            version: MIGRATION_CHAT_GATEWAY_DEFAULT_ON,
        };
        save_migration_state(t.path(), &state).unwrap();
        assert_eq!(load_migration_state(t.path()), state);
    }

    #[test]
    fn listener_enabled_defaults_to_true_when_app_enabled_missing() {
        let cfg = GatewayConfig::default();
        assert!(cfg.listener_enabled());
        assert!(!cfg.enabled);
    }
}
