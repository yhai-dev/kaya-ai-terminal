use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

#[derive(
    Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "lowercase")]
pub enum ProxyProtocol {
    #[default]
    Http,
    Https,
    Socks5,
}

pub const ADVANCED_PROXY_PROTOCOLS: [ProxyProtocol; 3] = [
    ProxyProtocol::Http,
    ProxyProtocol::Https,
    ProxyProtocol::Socks5,
];

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProxyScope {
    Models,
    Gateway,
    Account,
    Usage,
    Search,
    Channels,
    Remote,
    Updates,
}

/// 在许可仍有效的同步作用域内执行一次发送步。检查与发送步之间不得让出调度。
pub type SendGate = Arc<dyn Fn(&mut dyn FnMut()) -> bool + Send + Sync>;

pub fn with_send_authority<T>(gate: Option<&SendGate>, send: impl FnOnce() -> T) -> Option<T> {
    let Some(gate) = gate else {
        return Some(send());
    };
    let mut send = Some(send);
    let mut result = None;
    if gate(&mut || {
        if let Some(send) = send.take() {
            result = Some(send());
        }
    }) {
        result
    } else {
        None
    }
}

/// 外层等待者离开即撤销尚未提交的发送许可，已提交的凭据事务可以自行落定。
pub struct SendWaiter(watch::Sender<bool>);

impl SendWaiter {
    pub fn new() -> (Self, SendGate) {
        let (closed, live) = watch::channel(false);
        let authority: SendGate = Arc::new(move |send| {
            let closed = live.borrow();
            if *closed {
                return false;
            }
            send();
            true
        });
        (Self(closed), authority)
    }
}

impl Drop for SendWaiter {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyEndpointConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub auth_enabled: bool,
    pub username: String,
}

impl Default for ProxyEndpointConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: 8080,
            auth_enabled: false,
            username: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyTargetScheme {
    Http,
    Https,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct AppProxyConfig {
    pub enabled: bool,
    pub protocol: ProxyProtocol,
    pub host: String,
    pub port: u16,
    pub auth_enabled: bool,
    pub username: String,
    pub bypass: Vec<String>,
    /// 显式直连的应用出口；空列表保持旧配置的全代理行为。
    pub direct_scopes: Vec<ProxyScope>,
    /// 默认 false 保留旧单端点配置；true 时按目标协议选择下方端点。
    pub per_protocol: bool,
    pub http: ProxyEndpointConfig,
    pub https: ProxyEndpointConfig,
    pub socks5: ProxyEndpointConfig,
}

impl Default for AppProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            protocol: ProxyProtocol::Http,
            host: String::new(),
            port: 8080,
            auth_enabled: false,
            username: String::new(),
            bypass: Vec::new(),
            direct_scopes: Vec::new(),
            per_protocol: false,
            http: ProxyEndpointConfig::default(),
            https: ProxyEndpointConfig::default(),
            socks5: ProxyEndpointConfig::default(),
        }
    }
}

impl AppProxyConfig {
    pub fn uses_proxy(&self, scope: ProxyScope) -> bool {
        self.enabled && !self.direct_scopes.contains(&scope)
    }

    pub fn endpoint(&self, protocol: ProxyProtocol) -> &ProxyEndpointConfig {
        match protocol {
            ProxyProtocol::Http => &self.http,
            ProxyProtocol::Https => &self.https,
            ProxyProtocol::Socks5 => &self.socks5,
        }
    }

    /// 运行态兼容加载:逐条忽略非法 legacy bypass 条目,保留合法条目。
    ///
    /// 2026-11-04(#172):旧版可能已把 URL / 端口 / 路径 / 下划线 / 非 ASCII
    /// 等形态写进 bypass。加载期整份拒绝会让运行态变成 Unavailable ——
    /// 除显式 `direct_scopes` 外的所有出口一起断网,一条历史遗留条目升级
    /// 即断网。
    ///
    /// 兼容口径:
    /// - 非法条目**整体丢弃**,绝不解释成更宽的直连例外(丢弃只让该目标
    ///   回到代理路径,方向安全);
    /// - 合法条目原样保留,匹配语义不变;
    /// - 只产出运行态副本,盘上用户配置不被改写(保存路径仍严格校验)。
    pub fn runtime_compat(mut self) -> (Self, LegacyBypassCompat) {
        let before = self.bypass.len();
        self.bypass.retain(|entry| usable_bypass_entry(entry));
        let ignored = before - self.bypass.len();
        (self, LegacyBypassCompat { ignored })
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.bypass.iter().any(|entry| entry.trim().is_empty()) {
            return Err("proxy bypass entries must not be blank".into());
        }
        if self.bypass.iter().any(|entry| entry.contains('*')) {
            return Err("proxy bypass entries must not contain wildcards".into());
        }
        if self.bypass.iter().any(|entry| !valid_bypass_entry(entry)) {
            return Err(
                "proxy bypass entries must be hostnames, IP addresses, or valid CIDRs".into(),
            );
        }
        if !self.enabled {
            return Ok(());
        }
        if self.per_protocol {
            for protocol in ADVANCED_PROXY_PROTOCOLS {
                let endpoint = self.endpoint(protocol);
                if endpoint.enabled {
                    validate_endpoint(
                        &endpoint.host,
                        endpoint.port,
                        endpoint.auth_enabled,
                        &endpoint.username,
                    )?;
                }
            }
            // reqwest 在没有匹配 proxy 时会直连，因此至少要有端点为两类目标
            // 提供出口；选择阶段会依次尝试专用端点、SOCKS5、另一类端点。
            if !self.http.enabled && !self.https.enabled && !self.socks5.enabled {
                return Err("advanced proxy mode requires at least one endpoint".into());
            }
            return Ok(());
        }
        validate_endpoint(&self.host, self.port, self.auth_enabled, &self.username)
    }
}

/// 运行态兼容加载的零内容报告:只带被忽略的条目数,不含任何原始条目。
///
/// 内网主机名本身是敏感信息,日志与错误里只能出现「忽略了几条」这类
/// 零内容定位信息。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LegacyBypassCompat {
    /// 被忽略的非法 legacy bypass 条目数。
    pub ignored: usize,
}

/// 保存前拒绝 NoProxy 不会按用户意图解释的 URL、端口与非法网段。
/// 与匹配入口使用相同归一化；不把条目原文写进错误。
fn valid_bypass_entry(entry: &str) -> bool {
    let trimmed = entry.trim();
    if trimmed.contains(['[', ']']) {
        return trimmed
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .is_some_and(|s| s.parse::<std::net::Ipv6Addr>().is_ok());
    }
    let entry = normalize_bypass_host(entry);
    if let Some((base, prefix)) = entry.split_once('/') {
        if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let (Ok(base), Ok(prefix)) = (base.parse::<IpAddr>(), prefix.parse::<u8>()) else {
            return false;
        };
        return match base {
            IpAddr::V4(_) => prefix <= 32,
            IpAddr::V6(_) => prefix <= 128,
        };
    }
    if entry.parse::<IpAddr>().is_ok() {
        return true;
    }
    let host = entry.strip_prefix('.').unwrap_or(&entry);
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    // 类似 IPv4 的拼写不能退化为域名，避免保存后无法匹配目标 IP。
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// 条目能否安全用于匹配(保存校验与运行态兼容共用同一口径)。
///
/// 空白与通配符在 `validate` 里有各自的错误文案,但在运行态兼容加载里
/// 一律按「不可用」处理 —— 通配符尤其不能被当成更宽的直连例外。
fn usable_bypass_entry(entry: &str) -> bool {
    let trimmed = entry.trim();
    if trimmed.is_empty() || trimmed.contains('*') {
        return false;
    }
    valid_bypass_entry(entry)
}

fn validate_endpoint(
    host: &str,
    port: u16,
    auth_enabled: bool,
    username: &str,
) -> Result<(), String> {
    if auth_enabled && username.trim().is_empty() {
        return Err("proxy username must not be blank when auth is enabled".into());
    }
    if host.trim().is_empty() {
        return Err("proxy host must not be blank when proxy is enabled".into());
    }
    if host.contains("://") || host.chars().any(|ch| matches!(ch, '/' | '?' | '#' | '@')) {
        return Err(
            "proxy host must not contain a URL, path, query, fragment, or user info".into(),
        );
    }
    if port == 0 {
        return Err("proxy port must not be zero when proxy is enabled".into());
    }
    Ok(())
}

/// 隐式 bypass:回环地址与 localhost 永不走代理。reqwest adapter
/// (`NoProxy`)与 WebSocket 连接器共用这一份事实源,避免两侧漂移把本机
/// 流量泄漏给代理。
pub(crate) const IMPLICIT_BYPASS: [&str; 3] = ["localhost", "127.0.0.0/8", "::1"];

/// 生成代理 bypass 条目(隐式规则在前,用户条目归一化后追加)。
///
/// reqwest adapter 补齐域名的 FQDN 等价条目后交给 `NoProxy`；WebSocket
/// 侧用同一事实源匹配。去掉方括号让 hyper-util 能按裸 IPv6 解析。
pub(crate) fn bypass_entries(config: &AppProxyConfig) -> Vec<String> {
    let mut entries: Vec<String> = IMPLICIT_BYPASS
        .iter()
        .map(|entry| (*entry).to_string())
        .collect();
    entries.extend(
        config
            .bypass
            .iter()
            .map(|entry| normalize_bypass_host(entry))
            .filter(|entry| !entry.is_empty()),
    );
    entries
}

/// WebSocket 目标 host 是否绕过代理；reqwest adapter 用同源条目构造
/// `NoProxy`，补齐域名尾点形态以保持相同匹配语义:
/// - IP host 只匹配 IP / CIDR 条目,域名条目不会误命中;
/// - 域名条目(可带前导点)同时匹配自身与所有子域。
pub(crate) fn host_bypasses_proxy(host: &str, config: &AppProxyConfig) -> bool {
    let host = normalize_bypass_host(host);
    if host.is_empty() {
        return false;
    }
    let host_ip = host.parse::<IpAddr>().ok();
    bypass_entries(config)
        .iter()
        .any(|entry| bypass_entry_matches(&host, host_ip, entry))
}

fn normalize_bypass_host(host: &str) -> String {
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    let host = host.to_ascii_lowercase();
    // 仅域名规范单个根尾点；IP、CIDR 与数字点分形态保持原语义，不能把
    // `127.0.0.1.` / `10.0.0.0/8.` 意外变成另一种合法条目。
    let domain_like =
        !host.contains([':', '/']) && !host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if domain_like {
        host.strip_suffix('.').unwrap_or(&host).to_string()
    } else {
        host
    }
}

fn bypass_entry_matches(host: &str, host_ip: Option<IpAddr>, entry: &str) -> bool {
    if let Some(host_ip) = host_ip {
        return ip_entry_matches(host_ip, entry);
    }
    // 与 hyper-util 一致:`.example.com` 与 `example.com` 等价,并且都
    // 匹配子域;子域边界必须是真的点,`notexample.com` 不算命中。
    let suffix = entry.strip_prefix('.').unwrap_or(entry);
    if suffix.is_empty() {
        return false;
    }
    host == suffix
        || (host.len() > suffix.len()
            && host.ends_with(suffix)
            && host.as_bytes()[host.len() - suffix.len() - 1] == b'.')
}

fn ip_entry_matches(host: IpAddr, entry: &str) -> bool {
    if let Some((base, prefix)) = entry.split_once('/') {
        let (Ok(base), Ok(prefix)) = (base.parse::<IpAddr>(), prefix.parse::<u8>()) else {
            return false;
        };
        return match (base, host) {
            (IpAddr::V4(base), IpAddr::V4(host)) if prefix <= 32 => {
                prefix_matches(&base.octets(), &host.octets(), prefix)
            }
            (IpAddr::V6(base), IpAddr::V6(host)) if prefix <= 128 => {
                prefix_matches(&base.octets(), &host.octets(), prefix)
            }
            _ => false,
        };
    }
    entry
        .parse::<IpAddr>()
        .map(|entry| entry == host)
        .unwrap_or(false)
}

fn prefix_matches(base: &[u8], host: &[u8], prefix: u8) -> bool {
    let full_bytes = usize::from(prefix / 8);
    let remaining_bits = prefix % 8;
    if base[..full_bytes] != host[..full_bytes] {
        return false;
    }
    if remaining_bits == 0 {
        return true;
    }
    let mask = 0xff_u8 << (8 - remaining_bits);
    (base[full_bytes] & mask) == (host[full_bytes] & mask)
}

/// 代理 host 归一化:去掉可选方括号并校验非法字符,IPv6 返回标准裸地址。
/// reqwest URL 与 WebSocket 连接器共用这一份校验,内嵌端口 / `%` / `\`
/// 等形态不会再拖到 DNS/TLS 阶段才失败。
pub(crate) fn normalize_proxy_host(host: &str) -> Result<String, String> {
    if host.is_empty()
        || host.chars().any(|ch| {
            ch.is_whitespace()
                || ch.is_control()
                || matches!(ch, '/' | '\\' | '?' | '#' | '@' | '%')
        })
    {
        return Err("proxy host contains forbidden characters".into());
    }

    // IPv6 由标准库解析，再用调用方需要的裸地址形式返回；不手工切分地址与端口。
    if let Some(rest) = host.strip_prefix('[') {
        let Some(address) = rest.strip_suffix(']') else {
            return Err("proxy bracketed IPv6 address is invalid".into());
        };
        let address = address
            .parse::<Ipv6Addr>()
            .map_err(|_| "proxy bracketed IPv6 address is invalid".to_string())?;
        return Ok(address.to_string());
    }
    if host.contains(['[', ']']) {
        return Err("proxy host has unmatched brackets".into());
    }
    if host.contains(':') {
        let address = host
            .parse::<Ipv6Addr>()
            .map_err(|_| "proxy hostname must not embed a port".to_string())?;
        return Ok(address.to_string());
    }

    // 纯数字/点形式若并非合法 IPv4，不允许 Url 把它宽松归一化成别的地址。
    if host.chars().all(|ch| ch.is_ascii_digit() || ch == '.') && host.parse::<Ipv4Addr>().is_err()
    {
        return Err("proxy IPv4 address is invalid".into());
    }
    if !host
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err("proxy hostname contains invalid characters".into());
    }
    Ok(host.to_string())
}

/// 代理 URL 的 authority 形式(IPv6 带方括号)。
pub(crate) fn proxy_authority(host: &str) -> Result<String, String> {
    let host = normalize_proxy_host(host)?;
    if host.parse::<Ipv6Addr>().is_ok() {
        Ok(format!("[{host}]"))
    } else {
        Ok(host)
    }
}

pub struct ResolvedProxyEndpoint<'a> {
    pub protocol: ProxyProtocol,
    pub endpoint: ProxyEndpointConfig,
    pub password: Option<&'a str>,
}

#[derive(Clone)]
pub struct ResolvedProxyConfig {
    config: AppProxyConfig,
    /// 单端点认证密码仅存在于运行时；disabled 或未启用认证时为 None。
    password: Option<String>,
    /// 高级模式每个端点独立的运行时密码；绝不序列化或进入公开快照。
    advanced_passwords: BTreeMap<ProxyProtocol, String>,
    /// 与该Ready快照一并发布的非秘密持久化来源版本;CLI/显式候选为None。
    source_revision: Option<String>,
}

impl ResolvedProxyConfig {
    pub fn config(&self) -> &AppProxyConfig {
        &self.config
    }

    pub fn password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    pub fn source_revision(&self) -> Option<&str> {
        self.source_revision.as_deref()
    }

    /// 壳层提交/启动确认持久化快照后附加来源;与config/password同一锁发布。
    pub fn with_source_revision(mut self, revision: String) -> Self {
        self.source_revision = Some(revision);
        self
    }

    pub fn new(config: AppProxyConfig, password: Option<String>) -> Result<Self, String> {
        Self::new_with_passwords(config, password, BTreeMap::new())
    }

    pub fn new_with_passwords(
        config: AppProxyConfig,
        password: Option<String>,
        mut advanced_passwords: BTreeMap<ProxyProtocol, String>,
    ) -> Result<Self, String> {
        config.validate()?;
        let password = if config.enabled && !config.per_protocol && config.auth_enabled {
            if password.as_deref().unwrap_or("").is_empty() {
                return Err("proxy password must not be empty when proxy auth is enabled".into());
            }
            password
        } else {
            None
        };
        if config.enabled && config.per_protocol {
            for protocol in ADVANCED_PROXY_PROTOCOLS {
                let endpoint = config.endpoint(protocol);
                if endpoint.enabled && endpoint.auth_enabled {
                    if advanced_passwords
                        .get(&protocol)
                        .is_none_or(|password| password.is_empty())
                    {
                        return Err(
                            "advanced proxy password must not be empty when auth is enabled".into(),
                        );
                    }
                } else {
                    advanced_passwords.remove(&protocol);
                }
            }
        } else {
            advanced_passwords.clear();
        }
        Ok(Self {
            config,
            password,
            advanced_passwords,
            source_revision: None,
        })
    }

    fn legacy_endpoint(&self) -> ProxyEndpointConfig {
        ProxyEndpointConfig {
            enabled: true,
            host: self.config.host.clone(),
            port: self.config.port,
            auth_enabled: self.config.auth_enabled,
            username: self.config.username.clone(),
        }
    }

    pub fn single_endpoint(&self) -> Result<ResolvedProxyEndpoint<'_>, String> {
        if self.config.per_protocol {
            return Err("single proxy URL requested for per-protocol configuration".into());
        }
        Ok(ResolvedProxyEndpoint {
            protocol: self.config.protocol,
            endpoint: self.legacy_endpoint(),
            password: self.password(),
        })
    }

    pub fn endpoint_for_protocol(
        &self,
        protocol: ProxyProtocol,
    ) -> Option<ResolvedProxyEndpoint<'_>> {
        if !self.config.enabled || !self.config.per_protocol {
            return None;
        }
        let endpoint = self.config.endpoint(protocol);
        endpoint.enabled.then(|| ResolvedProxyEndpoint {
            protocol,
            endpoint: endpoint.clone(),
            password: self.advanced_passwords.get(&protocol).map(String::as_str),
        })
    }

    pub fn endpoint_for_target(
        &self,
        target: ProxyTargetScheme,
    ) -> Result<ResolvedProxyEndpoint<'_>, String> {
        if !self.config.enabled {
            return Err("proxy endpoint requested while proxy is disabled".into());
        }
        if !self.config.per_protocol {
            return self.single_endpoint();
        }
        match target {
            ProxyTargetScheme::Http => self
                .endpoint_for_protocol(ProxyProtocol::Http)
                .or_else(|| self.endpoint_for_protocol(ProxyProtocol::Socks5))
                // 最后才借用另一类端点：HTTP 代理经 CONNECT 可承载 HTTPS，
                // HTTPS 代理也能转发普通 HTTP。
                .or_else(|| self.endpoint_for_protocol(ProxyProtocol::Https)),
            ProxyTargetScheme::Https => self
                .endpoint_for_protocol(ProxyProtocol::Https)
                .or_else(|| self.endpoint_for_protocol(ProxyProtocol::Socks5))
                .or_else(|| self.endpoint_for_protocol(ProxyProtocol::Http)),
        }
        .ok_or_else(|| "no proxy endpoint covers the target protocol".into())
    }
}

impl fmt::Debug for ResolvedProxyConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 密码与认证草稿都可能敏感，调试输出统一只保留占位符。
        formatter.write_str("[REDACTED]")
    }
}

enum ProxyRuntimeState {
    Loading,
    Ready(ResolvedProxyConfig),
    Unavailable {
        message: String,
        /// 仅启动快照通过语义校验且复核未变时，才可保留这些显式直连范围。
        direct_scopes: Vec<ProxyScope>,
    },
}

fn initial_runtime_state() -> ProxyRuntimeState {
    ProxyRuntimeState::Loading
}

static PROXY_STATE: LazyLock<RwLock<ProxyRuntimeState>> =
    LazyLock::new(|| RwLock::new(initial_runtime_state()));
static PROXY_GENERATION: AtomicU64 = AtomicU64::new(0);
static PROXY_CHANGES: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

fn publish(state: ProxyRuntimeState) {
    // 写锁覆盖整个发布顺序，避免并发发布时状态、代次和通知交错。
    let mut current = PROXY_STATE.write();
    *current = state;
    let next_generation = PROXY_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    PROXY_CHANGES.send_replace(next_generation);
}

pub fn install(config: ResolvedProxyConfig) {
    publish(ProxyRuntimeState::Ready(config));
}

pub fn install_loading() {
    publish(ProxyRuntimeState::Loading);
}

pub fn install_unavailable(message: String) {
    install_unavailable_with_direct_scopes(message, Vec::new());
}

pub fn install_unavailable_with_direct_scopes(message: String, direct_scopes: Vec<ProxyScope>) {
    publish(ProxyRuntimeState::Unavailable {
        message,
        direct_scopes,
    });
}

/// 启动读取完成的条件发布。用户已保存新配置时,迟到启动结果必须丢弃。
pub fn finish_loading_if_current(
    expected: u64,
    result: Result<ResolvedProxyConfig, String>,
) -> bool {
    finish_loading_with_direct_scopes_if_current(expected, result, Vec::new())
}

pub fn finish_loading_with_direct_scopes_if_current(
    expected: u64,
    result: Result<ResolvedProxyConfig, String>,
    direct_scopes: Vec<ProxyScope>,
) -> bool {
    let mut current = PROXY_STATE.write();
    if PROXY_GENERATION.load(Ordering::SeqCst) != expected {
        return false;
    }
    *current = match result {
        Ok(config) => ProxyRuntimeState::Ready(config),
        Err(error) => ProxyRuntimeState::Unavailable {
            message: error,
            direct_scopes,
        },
    };
    let next = PROXY_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    PROXY_CHANGES.send_replace(next);
    true
}

pub fn generation() -> u64 {
    PROXY_GENERATION.load(Ordering::SeqCst)
}

pub fn subscribe_proxy_changes() -> watch::Receiver<u64> {
    PROXY_CHANGES.subscribe()
}

pub fn subscribe_proxy_changes_since(used_generation: u64) -> (bool, watch::Receiver<u64>) {
    // 先订阅再读当前代次，覆盖订阅前已发布、但调用方尚未观察到的更新。
    let receiver = subscribe_proxy_changes();
    let current_generation = *receiver.borrow();
    (current_generation != used_generation, receiver)
}

pub fn current_resolved() -> Result<ResolvedProxyConfig, String> {
    match &*PROXY_STATE.read() {
        ProxyRuntimeState::Loading => Err("proxy configuration is loading".into()),
        ProxyRuntimeState::Ready(config) => Ok(config.clone()),
        // 未声明范围的旧出口保持全量 fail closed。
        ProxyRuntimeState::Unavailable { message, .. } => Err(message.clone()),
    }
}

pub fn current_resolved_for_scope(scope: ProxyScope) -> Result<ResolvedProxyConfig, String> {
    current_resolved_with_generation(scope).map(|(resolved, _)| resolved)
}

pub(crate) fn current_resolved_with_generation(
    scope: ProxyScope,
) -> Result<(ResolvedProxyConfig, u64), String> {
    let state = PROXY_STATE.read();
    let resolved = match &*state {
        ProxyRuntimeState::Loading => Err("proxy configuration is loading".into()),
        ProxyRuntimeState::Ready(config) if config.config.uses_proxy(scope) => Ok(config.clone()),
        ProxyRuntimeState::Ready(_) => Ok(direct_resolved()),
        ProxyRuntimeState::Unavailable { direct_scopes, .. } if direct_scopes.contains(&scope) => {
            Ok(direct_resolved())
        }
        ProxyRuntimeState::Unavailable { message, .. } => Err(message.clone()),
    }?;
    Ok((resolved, generation()))
}

/// 与代理发布排序，只在首次 poll 持读锁。已交给传输的请求可以完成。
pub(crate) fn with_current_generation<T>(expected: u64, send: impl FnOnce() -> T) -> Option<T> {
    let _state = PROXY_STATE.read();
    (generation() == expected).then(send)
}

pub fn current_public() -> Result<AppProxyConfig, String> {
    match &*PROXY_STATE.read() {
        ProxyRuntimeState::Loading => Err("proxy configuration is loading".into()),
        ProxyRuntimeState::Ready(resolved) => Ok(resolved.config.clone()),
        ProxyRuntimeState::Unavailable { message, .. } => Err(message.clone()),
    }
}

fn direct_resolved() -> ResolvedProxyConfig {
    ResolvedProxyConfig::new(AppProxyConfig::default(), None)
        .expect("default disabled proxy config must be valid")
}

pub fn install_direct_for_cli() {
    install(direct_resolved());
}

/// 测试进程尚未发布过运行态(generation == 0)时的防御性Direct初始化。
///
/// 仅供stability helper的冷启动路径;生命周期guard的初始化/归位必须
/// 走 [`install_direct_for_cli`] 发布新代次,使跨用例的旧client缓存失效。
#[cfg(test)]
pub(crate) fn install_direct_silently_for_tests() {
    let mut current = PROXY_STATE.write();
    *current = ProxyRuntimeState::Ready(
        ResolvedProxyConfig::new(AppProxyConfig::default(), None)
            .expect("default disabled proxy config must be valid"),
    );
}

/// 代理运行态不可用时的用户可见文案。绝不拼接原始错误:配置错误可能带
/// 本机路径 / 用户名 / keychain 文案,provider 错误会进聊天 UI 与审计。
pub const PROXY_UNAVAILABLE_USER_MESSAGE: &str =
    "proxy unavailable: check proxy settings in the app";

#[cfg(test)]
mod tests {
    use super::*;

    use crate::net::proxy_test_support::ProxyRuntimeTestGuard;

    fn valid_socks5_config() -> AppProxyConfig {
        AppProxyConfig {
            enabled: true,
            protocol: ProxyProtocol::Socks5,
            host: "proxy.internal".into(),
            port: 1080,
            auth_enabled: true,
            username: "alice".into(),
            bypass: vec!["localhost".into(), ".internal.example".into()],
            direct_scopes: Vec::new(),
            ..AppProxyConfig::default()
        }
    }

    fn valid_advanced_config() -> AppProxyConfig {
        AppProxyConfig {
            enabled: true,
            per_protocol: true,
            http: ProxyEndpointConfig {
                enabled: true,
                host: "http-proxy.internal".into(),
                port: 8080,
                auth_enabled: true,
                username: "http-user".into(),
            },
            https: ProxyEndpointConfig {
                enabled: true,
                host: "https-proxy.internal".into(),
                port: 8443,
                auth_enabled: true,
                username: "https-user".into(),
            },
            ..AppProxyConfig::default()
        }
    }

    #[test]
    fn advanced_routes_use_distinct_endpoints_and_credentials() {
        let resolved = ResolvedProxyConfig::new_with_passwords(
            valid_advanced_config(),
            Some("legacy-must-not-leak".into()),
            BTreeMap::from([
                (ProxyProtocol::Http, "http-secret".into()),
                (ProxyProtocol::Https, "https-secret".into()),
            ]),
        )
        .unwrap();
        assert_eq!(resolved.password(), None);

        let http = resolved
            .endpoint_for_target(ProxyTargetScheme::Http)
            .unwrap();
        assert_eq!(http.protocol, ProxyProtocol::Http);
        assert_eq!(http.endpoint.host, "http-proxy.internal");
        assert_eq!(http.password, Some("http-secret"));
        let https = resolved
            .endpoint_for_target(ProxyTargetScheme::Https)
            .unwrap();
        assert_eq!(https.protocol, ProxyProtocol::Https);
        assert_eq!(https.endpoint.host, "https-proxy.internal");
        assert_eq!(https.password, Some("https-secret"));
        assert_eq!(format!("{resolved:?}"), "[REDACTED]");
    }

    #[test]
    fn advanced_http_proxy_covers_https_targets_with_connect_semantics() {
        let mut config = valid_advanced_config();
        config.https.enabled = false;
        let resolved = ResolvedProxyConfig::new_with_passwords(
            config,
            None,
            BTreeMap::from([(ProxyProtocol::Http, "http-secret".into())]),
        )
        .unwrap();

        let selected = resolved
            .endpoint_for_target(ProxyTargetScheme::Https)
            .unwrap();
        assert_eq!(selected.protocol, ProxyProtocol::Http);
        assert_eq!(selected.endpoint.host, "http-proxy.internal");
        assert_eq!(selected.password, Some("http-secret"));
    }

    #[test]
    fn advanced_socks5_is_the_shared_fallback_for_http_and_https() {
        let mut config = valid_advanced_config();
        config.http.enabled = false;
        config.https.enabled = false;
        config.socks5 = ProxyEndpointConfig {
            enabled: true,
            host: "socks.internal".into(),
            port: 1080,
            auth_enabled: true,
            username: "socks-user".into(),
        };
        let resolved = ResolvedProxyConfig::new_with_passwords(
            config,
            None,
            BTreeMap::from([(ProxyProtocol::Socks5, "socks-secret".into())]),
        )
        .unwrap();
        for target in [ProxyTargetScheme::Http, ProxyTargetScheme::Https] {
            let selected = resolved.endpoint_for_target(target).unwrap();
            assert_eq!(selected.protocol, ProxyProtocol::Socks5);
            assert_eq!(selected.endpoint.host, "socks.internal");
            assert_eq!(selected.password, Some("socks-secret"));
        }
    }

    #[test]
    fn advanced_mode_requires_at_least_one_endpoint_and_uses_last_resort_fallbacks() {
        let mut config = valid_advanced_config();
        config.http.enabled = false;
        config.https.enabled = false;
        assert!(config.validate().is_err(), "全禁用时没有出口");

        // 只有 HTTPS 端点：HTTP 目标最后借用 HTTPS 代理，不会直连。
        config.https.enabled = true;
        assert!(config.validate().is_ok());
        config.https.auth_enabled = false;
        assert_eq!(
            ResolvedProxyConfig::new(config.clone(), None)
                .unwrap()
                .endpoint_for_target(ProxyTargetScheme::Http)
                .unwrap()
                .protocol,
            ProxyProtocol::Https
        );

        // 只有 HTTP 端点：HTTPS 目标经其 CONNECT。
        let mut http_only = valid_advanced_config();
        http_only.https.enabled = false;
        http_only.http.auth_enabled = false;
        assert_eq!(
            ResolvedProxyConfig::new(http_only, None)
                .unwrap()
                .endpoint_for_target(ProxyTargetScheme::Https)
                .unwrap()
                .protocol,
            ProxyProtocol::Http
        );
    }

    #[test]
    fn advanced_enabled_auth_requires_the_matching_password_only() {
        assert!(ResolvedProxyConfig::new(valid_advanced_config(), None).is_err());
        let mut config = valid_advanced_config();
        config.https.auth_enabled = false;
        let resolved = ResolvedProxyConfig::new_with_passwords(
            config,
            None,
            BTreeMap::from([
                (ProxyProtocol::Http, "http-secret".into()),
                (ProxyProtocol::Https, "unused-secret".into()),
                (ProxyProtocol::Socks5, "inactive-secret".into()),
            ]),
        )
        .unwrap();
        assert_eq!(
            resolved
                .endpoint_for_target(ProxyTargetScheme::Http)
                .unwrap()
                .password,
            Some("http-secret")
        );
        assert_eq!(
            resolved
                .endpoint_for_target(ProxyTargetScheme::Https)
                .unwrap()
                .password,
            None
        );
        assert!(resolved
            .endpoint_for_protocol(ProxyProtocol::Socks5)
            .is_none());
    }

    #[test]
    fn default_config_is_disabled_http_draft() {
        let config = AppProxyConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.protocol, ProxyProtocol::Http);
        assert_eq!(config.host, "");
        assert_eq!(config.port, 8080);
        assert!(!config.auth_enabled);
        assert_eq!(config.username, "");
        assert!(config.bypass.is_empty());
        assert!(config.direct_scopes.is_empty());
        assert!(!config.per_protocol);
        assert!(!config.http.enabled);
        assert!(!config.https.enabled);
        assert!(!config.socks5.enabled);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn direct_scope_survives_proxy_failure_without_opening_other_scopes() {
        let _guard = ProxyRuntimeTestGuard::new();
        let mut config = valid_socks5_config();
        config.direct_scopes = vec![ProxyScope::Usage];
        install(ResolvedProxyConfig::new(config, Some("secret".into())).unwrap());

        assert!(
            !current_resolved_for_scope(ProxyScope::Usage)
                .unwrap()
                .config()
                .enabled
        );
        assert!(
            current_resolved_for_scope(ProxyScope::Models)
                .unwrap()
                .config()
                .enabled
        );

        install_unavailable_with_direct_scopes(
            "proxy credentials unavailable".into(),
            vec![ProxyScope::Usage],
        );
        assert!(
            !current_resolved_for_scope(ProxyScope::Usage)
                .unwrap()
                .config()
                .enabled
        );
        assert!(current_resolved_for_scope(ProxyScope::Models).is_err());
        assert!(current_resolved().is_err());

        install_unavailable("proxy configuration unreadable".into());
        assert!(current_resolved_for_scope(ProxyScope::Usage).is_err());
    }

    #[test]
    fn socks5_auth_and_bypass_config_is_valid() {
        let config = valid_socks5_config();
        assert!(config.validate().is_ok());
        let resolved = ResolvedProxyConfig::new(config.clone(), Some("secret".into())).unwrap();
        assert_eq!(resolved.config(), &config);
        assert_eq!(resolved.password(), Some("secret"));
    }

    #[test]
    fn url_shaped_or_credential_hosts_are_rejected_when_enabled() {
        for host in [
            "http://proxy.internal",
            "proxy.internal/path",
            "proxy.internal?query=1",
            "proxy.internal#fragment",
            "user@proxy.internal",
        ] {
            let mut config = valid_socks5_config();
            config.host = host.into();
            assert!(config.validate().is_err(), "host 应被拒绝: {host}");
        }
    }

    #[test]
    fn enabled_config_requires_nonblank_host_and_nonzero_port() {
        let mut config = valid_socks5_config();
        config.host = " \t".into();
        assert!(config.validate().is_err());

        let mut config = valid_socks5_config();
        config.port = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn enabled_auth_requires_nonblank_username() {
        let mut config = valid_socks5_config();
        config.username = " \t".into();
        assert!(config.validate().is_err());
    }

    #[test]
    fn enabled_auth_requires_nonempty_password() {
        for password in [None, Some(String::new())] {
            assert!(ResolvedProxyConfig::new(valid_socks5_config(), password).is_err());
        }
    }

    #[test]
    fn nonempty_password_is_cleared_when_auth_is_not_in_use() {
        let mut disabled = valid_socks5_config();
        disabled.enabled = false;
        let resolved = ResolvedProxyConfig::new(disabled, Some("secret".into())).unwrap();
        assert!(resolved.password().is_none());

        let mut no_auth = valid_socks5_config();
        no_auth.auth_enabled = false;
        let resolved = ResolvedProxyConfig::new(no_auth, Some("secret".into())).unwrap();
        assert!(resolved.password().is_none());
    }

    #[test]
    fn disabled_empty_draft_is_valid() {
        let config = AppProxyConfig {
            host: String::new(),
            port: 0,
            ..AppProxyConfig::default()
        };
        assert!(config.validate().is_ok());
        assert!(ResolvedProxyConfig::new(config, None).is_ok());
    }

    #[test]
    fn disabled_incomplete_url_draft_is_valid() {
        let config = AppProxyConfig {
            host: "http://draft.internal/path".into(),
            port: 0,
            ..AppProxyConfig::default()
        };
        assert!(config.validate().is_ok());
        assert!(ResolvedProxyConfig::new(config, None).is_ok());
    }

    #[test]
    fn disabled_auth_blank_draft_is_valid() {
        let config = AppProxyConfig {
            auth_enabled: true,
            ..AppProxyConfig::default()
        };
        assert!(config.validate().is_ok());
        for password in [None, Some(String::new())] {
            assert!(ResolvedProxyConfig::new(config.clone(), password).is_ok());
        }
    }

    #[test]
    fn blank_bypass_entries_are_rejected_even_when_disabled() {
        let config = AppProxyConfig {
            bypass: vec!["localhost".into(), " \t".into()],
            ..AppProxyConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn wildcard_bypass_entries_are_rejected_by_shared_validation() {
        for entry in ["*", "*.internal", "internal.*", "foo*bar"] {
            for enabled in [false, true] {
                let mut config = valid_socks5_config();
                config.enabled = enabled;
                config.bypass = vec![entry.into()];
                assert!(
                    config.validate().is_err(),
                    "通配符 bypass 应被拒绝: enabled={enabled}, entry={entry}"
                );
                assert!(ResolvedProxyConfig::new(config, Some("secret".into())).is_err());
            }
        }
    }

    #[test]
    fn malformed_bypass_entries_are_rejected_before_client_construction() {
        for entry in [
            "https://example.com",
            "example.com/path",
            "user@example.com",
            "example.com:443",
            "[::1]:443",
            "example.com?x",
            "example.com#x",
            "example.com,other.test",
            "bad host",
            "example..com",
            "-bad.test",
            "bad-.test",
            ".",
            "999.1.1.1",
            "10.0.0.0/33",
            "::/129",
            "example.com/24",
            "10.0.0.0/-1",
            "10.0.0.0/+1",
            "10.0.0.0/8/1",
            "[not-ip]",
        ] {
            for enabled in [false, true] {
                let mut config = valid_socks5_config();
                config.enabled = enabled;
                config.bypass = vec![entry.into()];
                assert!(config.validate().is_err(), "非法 bypass 被接受: {entry}");
                assert!(ResolvedProxyConfig::new(config, Some("secret".into())).is_err());
            }
        }
    }

    #[test]
    fn supported_bypass_entry_shapes_remain_valid() {
        let mut config = valid_socks5_config();
        config.bypass = vec![
            "example.com".into(),
            ".internal.example".into(),
            "127.0.0.1".into(),
            "2001:db8::1".into(),
            "[2001:db8::1]".into(),
            "10.0.0.0/8".into(),
            "2001:db8::/32".into(),
        ];
        assert!(config.validate().is_ok());
        assert!(ResolvedProxyConfig::new(config, Some("secret".into())).is_ok());
    }

    #[test]
    fn trailing_dot_bypass_entries_match_domains_without_changing_ip_semantics() {
        for entry in ["example.com.", ".example.com."] {
            let mut config = valid_socks5_config();
            config.bypass = vec![entry.into()];
            assert!(config.validate().is_ok(), "合法 FQDN 尾点应被接受: {entry}");
            assert!(
                bypass_entries(&config).contains(&entry.trim_end_matches('.').to_string()),
                "NoProxy 与 WS matcher 必须共用去尾点条目: {entry}"
            );
            for host in [
                "example.com",
                "example.com.",
                "service.example.com",
                "service.example.com.",
            ] {
                assert!(host_bypasses_proxy(host, &config), "{entry} 应命中 {host}");
            }
            for host in [
                "notexample.com",
                "example.com.evil",
                "service.notexample.com",
            ] {
                assert!(
                    !host_bypasses_proxy(host, &config),
                    "{entry} 不得命中 {host}"
                );
            }
        }

        let mut config = valid_socks5_config();
        config.bypass = vec!["10.0.0.0/8".into(), "127.0.0.1".into(), "::1".into()];
        for host in ["10.0.0.1.", "127.0.0.1.", "::1."] {
            assert!(
                !host_bypasses_proxy(host, &config),
                "IP/CIDR 不把尾点当 FQDN 归一化: {host}"
            );
        }
        config.bypass = vec!["10.0.0.0/8.".into(), "127.0.0.1.".into(), "::1.".into()];
        assert!(config.validate().is_err(), "IP/CIDR 尾点仍须按原语义拒绝");
    }

    #[test]
    fn resolved_debug_only_prints_redacted_placeholder() {
        let resolved =
            ResolvedProxyConfig::new(valid_socks5_config(), Some("super-secret".into())).unwrap();
        let debug = format!("{resolved:?}");
        assert_eq!(debug, "[REDACTED]");
        assert!(!debug.contains("super-secret"));
        assert!(!debug.contains("alice"));
    }

    #[test]
    fn serde_empty_and_partial_objects_use_defaults() {
        let empty: AppProxyConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, AppProxyConfig::default());

        let partial: AppProxyConfig = serde_json::from_str(r#"{"host":"proxy.internal"}"#).unwrap();
        assert_eq!(
            partial,
            AppProxyConfig {
                host: "proxy.internal".into(),
                ..AppProxyConfig::default()
            }
        );
    }

    #[test]
    fn serde_http_and_https_protocols_are_lowercase() {
        for (protocol, expected) in [
            (ProxyProtocol::Http, "http"),
            (ProxyProtocol::Https, "https"),
        ] {
            let json = serde_json::to_string(&protocol).unwrap();
            assert_eq!(json, format!("\"{expected}\""));
            assert_eq!(
                serde_json::from_str::<ProxyProtocol>(&json).unwrap(),
                protocol
            );
        }
    }

    #[test]
    fn serde_uses_lowercase_protocol_and_rejects_unknown_fields() {
        let json = serde_json::to_string(&valid_socks5_config()).unwrap();
        assert!(json.contains("\"protocol\":\"socks5\""));
        let decoded: AppProxyConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, valid_socks5_config());

        let unknown = json.replace("\"enabled\":true", "\"enabled\":true,\"unexpected\":1");
        assert!(serde_json::from_str::<AppProxyConfig>(&unknown).is_err());
    }

    #[test]
    fn initial_runtime_state_constructor_is_loading() {
        // 直接验证静态初值构造，不依赖各测试对进程内全局状态的访问顺序。
        assert!(matches!(
            initial_runtime_state(),
            ProxyRuntimeState::Loading
        ));
    }

    #[test]
    fn unavailable_and_loading_fail_closed() {
        let _guard = ProxyRuntimeTestGuard::new();
        install_unavailable("proxy unavailable".into());
        assert_eq!(current_resolved().unwrap_err(), "proxy unavailable");
        assert!(current_public().is_err());

        install_loading();
        assert!(current_resolved().is_err());
        assert!(current_public().is_err());
    }

    #[test]
    fn generation_increases_monotonically_on_every_publish() {
        let _guard = ProxyRuntimeTestGuard::new();
        install_loading();
        let initial = generation();
        install_unavailable("first".into());
        let first = generation();
        install_loading();
        let second = generation();
        install_direct_for_cli();
        let third = generation();

        assert!(first > initial);
        assert!(second > first);
        assert!(third > second);
        assert_eq!(first, initial + 1);
        assert_eq!(second, first + 1);
        assert_eq!(third, second + 1);
    }

    #[test]
    fn concurrent_publish_does_not_interleave_state_generation_and_notification() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Barrier;

        const THREADS: usize = 8;
        const PUBLISHES_PER_THREAD: usize = 32;

        let _guard = ProxyRuntimeTestGuard::new();
        install_direct_for_cli();
        let receiver = subscribe_proxy_changes();
        let initial_generation = generation();
        let barrier = Barrier::new(THREADS + 1);
        let finished = AtomicUsize::new(0);

        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    let resolved =
                        ResolvedProxyConfig::new(AppProxyConfig::default(), None).unwrap();
                    barrier.wait();
                    for _ in 0..PUBLISHES_PER_THREAD {
                        install(resolved.clone());
                    }
                    finished.fetch_add(1, Ordering::Release);
                });
            }

            barrier.wait();
            while finished.load(Ordering::Acquire) < THREADS {
                // publish 持有状态写锁直到 generation 与 watch 都更新完；读锁内三者必须一致。
                let state = PROXY_STATE.read();
                assert!(matches!(*state, ProxyRuntimeState::Ready(_)));
                assert_eq!(generation(), *receiver.borrow());
            }
        });

        let expected = initial_generation + (THREADS * PUBLISHES_PER_THREAD) as u64;
        assert_eq!(generation(), expected);
        assert_eq!(*receiver.borrow(), expected);
        assert_eq!(current_public().unwrap(), AppProxyConfig::default());
    }

    #[test]
    fn watch_receiver_observes_install_after_subscribing() {
        let _guard = ProxyRuntimeTestGuard::new();
        install_loading();
        let mut receiver = subscribe_proxy_changes();
        let previous = generation();

        install_direct_for_cli();

        assert!(receiver.has_changed().unwrap());
        assert_eq!(*receiver.borrow_and_update(), generation());
        assert!(*receiver.borrow() > previous);
    }

    #[test]
    fn late_subscriber_reports_missed_generation_and_observes_next_publish() {
        let _guard = ProxyRuntimeTestGuard::new();
        install_direct_for_cli();
        let connected_generation = generation();
        let (immediate, _) = subscribe_proxy_changes_since(connected_generation);
        assert!(!immediate);

        install_loading();
        let missed_generation = generation();
        assert_eq!(missed_generation, connected_generation + 1);

        let (immediate, mut receiver) = subscribe_proxy_changes_since(connected_generation);
        assert!(immediate);
        assert_eq!(*receiver.borrow_and_update(), missed_generation);

        install_unavailable("next".into());
        assert!(receiver.has_changed().unwrap());
        assert_eq!(*receiver.borrow_and_update(), missed_generation + 1);
    }

    #[test]
    fn ready_state_returns_independent_resolved_and_public_clones() {
        let _guard = ProxyRuntimeTestGuard::new();
        let config = valid_socks5_config();
        install(ResolvedProxyConfig::new(config.clone(), Some("secret".into())).unwrap());

        let first = current_resolved().unwrap();
        let second = current_resolved().unwrap();
        let mut detached_config = first.config().clone();
        detached_config.host = "changed.internal".into();

        assert_eq!(first.config(), &config);
        assert_eq!(second.config(), &config);
        assert_eq!(second.password(), Some("secret"));
        assert_eq!(current_resolved().unwrap().config(), &config);
        assert_eq!(current_public().unwrap(), config);
    }

    #[test]
    fn cli_direct_install_uses_disabled_default() {
        let _guard = ProxyRuntimeTestGuard::new();
        install_direct_for_cli();
        let resolved = current_resolved().unwrap();
        assert_eq!(resolved.config(), &AppProxyConfig::default());
        assert!(resolved.password().is_none());
    }

    #[test]
    fn bypass_matching_covers_loopback_domains_and_cidrs() {
        let mut config = AppProxyConfig {
            enabled: true,
            ..AppProxyConfig::default()
        };
        config.bypass = vec![
            ".internal.example".into(),
            "exact.example".into(),
            "10.0.0.0/8".into(),
        ];

        for host in [
            "localhost",
            "127.0.0.1",
            "127.8.9.10",
            "::1",
            "service.internal.example",
            "internal.example",
            "exact.example",
            "sub.exact.example",
            "10.20.30.40",
        ] {
            assert!(host_bypasses_proxy(host, &config), "{host} 应绕过代理");
        }
        for host in ["target.test", "notexact.example", "11.0.0.1", "8.8.8.8"] {
            assert!(!host_bypasses_proxy(host, &config), "{host} 不应绕过代理");
        }

        // 非 IP 的 CIDR 条目 / 越界前缀不得误伤。
        assert!(!host_bypasses_proxy("target.test", &config));
        config.bypass = vec!["10.0.0.0/99".into()];
        assert!(!host_bypasses_proxy("10.0.0.1", &config));
    }

    #[test]
    fn implicit_bypass_entries_are_the_single_source_of_truth() {
        let config = AppProxyConfig::default();
        assert_eq!(
            bypass_entries(&config),
            vec!["localhost", "127.0.0.0/8", "::1"]
        );

        // 整个 127/8 与 localhost 的子域都必须直连(修复 WS/reqwest 漂移)。
        for host in [
            "localhost",
            "LOCALHOST",
            "foo.localhost",
            "127.0.0.1",
            "127.0.0.2",
            "127.255.255.254",
            "[::1]",
            "::1",
        ] {
            assert!(host_bypasses_proxy(host, &config), "{host} 应绕过代理");
        }
        for host in [
            "localhost.example.com",
            "notlocalhost",
            "128.0.0.1",
            "::2",
            "target.test",
        ] {
            assert!(!host_bypasses_proxy(host, &config), "{host} 不应绕过代理");
        }
    }

    #[test]
    fn ws_and_reqwest_bypass_decisions_share_the_same_entries() {
        let config = AppProxyConfig {
            bypass: vec![".internal".into(), "target.test".into()],
            ..AppProxyConfig::default()
        };

        // reqwest 侧把这份列表 join 后交给 hyper-util;WS 侧直接调用 matcher。
        // 两个历史漂移点必须在同一份条目下得到一致的 bypass 结论。
        let entries = bypass_entries(&config);
        assert!(entries.contains(&"127.0.0.0/8".to_string()));
        assert!(entries.contains(&"localhost".to_string()));
        for host in ["127.0.0.2", "foo.localhost", "target.test", "svc.internal"] {
            assert!(
                host_bypasses_proxy(host, &config),
                "{host} 必须在两侧一致命中 bypass"
            );
        }
        // 子域边界必须是真的点,不能因为 `localhost` 条目误伤相似域名。
        assert!(!host_bypasses_proxy("localhost.evil.example", &config));
        assert!(!host_bypasses_proxy("notinternal", &config));
    }

    #[test]
    fn proxy_host_normalization_is_shared_between_adapters() {
        assert_eq!(
            normalize_proxy_host("proxy.internal").unwrap(),
            "proxy.internal"
        );
        assert_eq!(normalize_proxy_host("127.0.0.1").unwrap(), "127.0.0.1");
        assert_eq!(normalize_proxy_host("::1").unwrap(), "::1");
        assert_eq!(
            normalize_proxy_host("[2001:db8::1]").unwrap(),
            "2001:db8::1"
        );
        assert_eq!(proxy_authority("[2001:db8::1]").unwrap(), "[2001:db8::1]");
        assert_eq!(proxy_authority("::1").unwrap(), "[::1]");
        assert_eq!(proxy_authority("proxy.internal").unwrap(), "proxy.internal");

        for host in [
            "proxy internal",
            "proxy\tinternal",
            "proxy\\internal",
            "proxy%2einternal",
            "proxy.internal:8080",
            "proxy.internal/path",
            "user@proxy.internal",
            "[::1",
            "::1]",
            "[::1]:8080",
            "[not-an-ip]",
        ] {
            assert!(
                normalize_proxy_host(host).is_err(),
                "{host} 应被共享主机校验拒绝"
            );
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

    /// Shell 隔离:应用代理只改应用进程内的出站路由,进程 env 必须逐键
    /// 不变。用户 PTY 与 `run_shell` 的 env 快照来自用户自己(login
    /// shell 捕获 + 用户 export),应用设置不得注入/覆盖/清空。
    #[test]
    fn installing_proxy_never_touches_process_env() {
        let snapshot = || PROXY_ENV_KEYS.map(std::env::var_os);
        let before = snapshot();
        let _guard = ProxyRuntimeTestGuard::new();
        install(ResolvedProxyConfig::new(valid_socks5_config(), Some("secret".into())).unwrap());
        assert_eq!(snapshot(), before, "install 不得写入进程 proxy env");
        install(
            ResolvedProxyConfig::new(AppProxyConfig::default(), None)
                .expect("disabled config is valid"),
        );
        assert_eq!(snapshot(), before, "关闭代理也不得写入进程 proxy env");
    }

    /// source tripwire:代理层只允许改「本进程的出站 client 路由」。
    /// 任何写进程 env、给子进程注入 env、或改 shell profile 的调用形态
    /// 都会把应用代理泄进用户 Shell,必须当场打红。字面量用拼接形态,
    /// 避免 include_str! 自匹配。
    #[test]
    fn proxy_modules_never_write_shell_env() {
        let core = include_str!("proxy.rs");
        assert!(
            core.contains(&format!("{}{}", "fn install", "(")),
            "tripwire 基线失效:net/proxy.rs 缺少 install 出口"
        );
        for (name, source) in [
            ("net/proxy.rs", core),
            ("net/proxy_reqwest.rs", include_str!("proxy_reqwest.rs")),
            ("net/proxy_ws.rs", include_str!("proxy_ws.rs")),
        ] {
            for forbidden in [
                format!("{}{}", "std::env::", "set_var("),
                format!("{}{}", "Command", "Builder"),
                format!("{}{}", "set_inherited_", "env("),
                format!("{}{}", "shell_", "profile"),
            ] {
                assert!(
                    !source.contains(&forbidden),
                    "{name} 出现 Shell env 写入形态 {forbidden}:应用代理不得影响用户 Shell"
                );
            }
        }
    }
}
