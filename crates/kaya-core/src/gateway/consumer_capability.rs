//! 同源 consumer grant 与生产网关准入(Task 3;设计 §5)。
//!
//! consumer 是与普通外部 Agent 占位 token(`kayagw_*`)**完全分离**的凭据
//! 命名空间:初始 consumer 仅为资格验证中的 Codex sidecar,不开放 UI、
//! Tauri IPC 或通用注册接口。每个 grant 绑定高熵短期 token(SHA-256 key
//! 索引,快照只存 hash)、精确进程身份(PID + 启动时间)、随机不透明 scope、
//! 完整 `(provider_id, model_id, protocol, alias)`、路由快照 revision 与
//! consumer 类型。grant 与其 scope 路由必须在**同一个原子路由快照**内,
//! 快照替换递增 revision 并清除旧 consumer —— 两条 token 命名空间互不回落。
//!
//! 准入顺序(设计 §5.3):token 辨认 → consumer 核验(过期/endpoint/
//! socket 属主/进程身份/scope 路由/完整路由身份/revision)→ 既有路径与
//! 别名闸 → 预算预留 → 上游。所有拒绝都在 body / 预算 / 上游之前,只返回
//! 固定零内容错误码,不含 token、正文、完整地址或本机路径。

use std::collections::HashSet;
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{compiler_fence, AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::gateway::pipeline::Protocol;
use crate::gateway::state::EntryRoute;
use crate::llm::client::LlmError;
use crate::llm::provider::PreSendCheck;
use crate::net::proxy::ProxyScope;
use crate::process::identity::{ProcessIdentity, ProcessIdentityError};

/// 生产 consumer 能力 token 前缀:与外部 CLI 占位 token(`kayagw_`)及
/// P0 资格验证前缀(`kayap0_`)严格隔离,互不回落。
pub const PROD_CAPABILITY_PREFIX: &str = "kayacp_";
/// 生产 consumer grant 允许的最大 TTL(15 分钟,fail-closed 硬顶)。
pub const MAX_CONSUMER_TTL_SECS: u64 = 900;
/// 生产能力 token 前缀后的小写十六进制字符长度(32 字节 = 256 bit 熵)。
const PROD_CAPABILITY_HEX_LEN: usize = 64;

/// consumer 类型闭集:显式区分生产运行时与 P0 资格验证,禁止冒充外部 CLI。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsumerKind {
    CodexMainChat,
    CodexSupervisor,
    NativeKayaChat,
    NativeAux,
    NativeIm(crate::channels::ChannelKind),
    #[cfg(any(test, feature = "qualification"))]
    CodexSidecar,
}

impl ConsumerKind {
    /// 业务范围由进程授权类型决定，不能由回环请求声明。
    pub const fn proxy_scope(self) -> ProxyScope {
        match self {
            Self::NativeKayaChat | Self::NativeAux | Self::NativeIm(_) => ProxyScope::Models,
            _ => ProxyScope::Gateway,
        }
    }

    /// 用量记账、隐私日志与 app_log 归属的静态标签:绝不泄露随机
    /// `scope_id` UUID,也绝不冒充外部 CLI 的 `"codex"`。
    pub const fn agent_label(self) -> &'static str {
        match self {
            ConsumerKind::CodexMainChat => "kaya_codex_chat",
            ConsumerKind::CodexSupervisor => "kaya_codex_supervisor",
            ConsumerKind::NativeKayaChat => "kaya_native_chat",
            ConsumerKind::NativeAux => "kaya_native_aux",
            ConsumerKind::NativeIm(kind) => match kind {
                crate::channels::ChannelKind::Feishu => "feishu",
                crate::channels::ChannelKind::Wecom => "wecom",
                crate::channels::ChannelKind::Slack => "slack",
                crate::channels::ChannelKind::Remote => "remote",
            },
            #[cfg(any(test, feature = "qualification"))]
            ConsumerKind::CodexSidecar => "kaya_codex_qualification",
        }
    }
}

/// 内存态短期 consumer 能力 token:释放时按 volatile 清零底层字节,
/// `Debug` 固定输出 `<redacted>`,不实现 `Display` / `Serialize`。
pub struct ZeroizingToken {
    inner: String,
}

impl ZeroizingToken {
    pub(crate) fn new(token: String) -> Self {
        Self { inner: token }
    }

    pub fn as_str(&self) -> &str {
        &self.inner
    }
}

impl fmt::Debug for ZeroizingToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Drop for ZeroizingToken {
    fn drop(&mut self) {
        // SAFETY: 底层 Vec<u8> 全写 0 仍是合法 UTF-8(ASCII NUL);配合
        // volatile 写与编译器屏障避免死存储消除,不引入额外 crate 依赖。
        let bytes = unsafe { self.inner.as_bytes_mut() };
        for byte in bytes.iter_mut() {
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        compiler_fence(Ordering::SeqCst);
        self.inner.clear();
    }
}

/// grant 绑定的完整路由身份(逐字等于该 consumer 唯一 scope 路由的
/// provider / model / protocol / alias 投影;不接受客户端自报 scope)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsumerRouteIdentity {
    pub provider_id: String,
    pub model_id: String,
    pub protocol: Protocol,
    pub alias: String,
}

/// 生产 consumer grant 签发请求(输入校验全部 fail-closed)。
#[derive(Clone, Debug)]
pub struct ConsumerGrantRequest {
    pub kind: ConsumerKind,
    pub endpoint: SocketAddr,
    pub process: ProcessIdentity,
    pub route: EntryRoute,
    pub expected_revision: u64,
    pub ttl_secs: u64,
}

/// 阻塞准备验证库文件和凭据。返回的许可在首次 poll 只复核内存票，
/// 并与配合使用控制锁的写端排序。
pub struct ConsumerSendPermit {
    pub check: PreSendCheck,
    pub with_current: crate::net::proxy::SendGate,
}

pub type ConsumerRouteCheck = Arc<
    dyn Fn(&EntryRoute) -> futures::future::BoxFuture<'static, Result<ConsumerSendPermit, LlmError>>
        + Send
        + Sync,
>;

pub struct NativeChatSendGate {
    pub handoff_project: Option<crate::memory::scope::ProjectHandoffPermit>,
    pub session: PreSendCheck,
    pub authority: Option<crate::net::proxy::SendGate>,
    pub prepare_route: Option<ConsumerRouteCheck>,
    pub builtin: Option<Arc<BuiltinChatAuthorization>>,
}

pub type BuiltinChatRefresh = Arc<
    dyn Fn(
            String,
            crate::net::proxy::SendGate,
        ) -> futures::future::BoxFuture<'static, Result<String, String>>
        + Send
        + Sync,
>;
pub type BuiltinChatExpire = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BuiltinRequestAttribution {
    pub epoch: u64,
    pub claimed_turn_id: Option<String>,
}

struct ActiveBuiltinTurn {
    epoch: u64,
    thinking_enabled: bool,
    awaiting_binding: bool,
    expected_thread_id: Option<String>,
    bound_turn_id: Option<String>,
    retired_turn_ids: HashSet<String>,
    staged_rejections: std::collections::HashMap<String, String>,
}

/// 由壳层捕获原账号和认证环境，网关每次换票与外发都复验同一授权。
/// 同时持有每回合动态 `thinking_enabled` 标记（退出回合自动复位）与按请求归属及回合代际隔离的拒绝诊断槽。
pub struct BuiltinChatAuthorization {
    pub with_current: crate::net::proxy::SendGate,
    pub refresh: BuiltinChatRefresh,
    pub expire: BuiltinChatExpire,
    thinking_enabled: Arc<AtomicBool>,
    next_turn_epoch: AtomicU64,
    live_turn_epoch: Arc<AtomicU64>,
    current_turn_epoch: AtomicU64,
    active_turn: Arc<parking_lot::Mutex<Option<ActiveBuiltinTurn>>>,
    last_rejection: Arc<parking_lot::Mutex<Option<(u64, String)>>>,
}

/// 绑定单次用户主回合（或显式压缩回合）的 `thinking_enabled`、请求身份归属与回合代际生命周期守卫：
/// 离开作用域自动将 `thinking_enabled` 复位为 `false` 并解除当前活跃回合代际与线程/回合绑定，
/// 防止 Codex 后台记忆提炼或迟到的历史请求误继承思考开关或污染拒绝诊断槽。
pub struct BuiltinTurnGuard {
    epoch: u64,
    thinking_enabled: Arc<AtomicBool>,
    live_turn_epoch: Arc<AtomicU64>,
    active_turn: Arc<parking_lot::Mutex<Option<ActiveBuiltinTurn>>>,
    last_rejection: Arc<parking_lot::Mutex<Option<(u64, String)>>>,
}

impl BuiltinTurnGuard {
    pub fn turn_epoch(&self) -> u64 {
        self.epoch
    }

    /// 绑定本次主回合/压缩回合允许归属的 Codex 线程 ID 与该线程上已退网的历史 turn_id 集合，
    /// 解除 `awaiting_binding` 门栓；跨线程请求或携带已退网 turn_id 的迟到请求在网关侧归属为 `epoch = 0`。
    pub fn bind_thread<I>(&self, thread_id: impl Into<String>, retired_turn_ids: I)
    where
        I: IntoIterator<Item = String>,
    {
        let mut guard = self.active_turn.lock();
        if let Some(active) = guard.as_mut().filter(|a| a.epoch == self.epoch) {
            active.expected_thread_id = Some(thread_id.into());
            active.retired_turn_ids = retired_turn_ids.into_iter().collect();
            active.staged_rejections.clear();
            active.awaiting_binding = false;
        }
    }

    /// 回填精确 `codex_turn_id`：此后仅匹配的请求可归属到本代际；同时仅将已暂存的该精确 `turn_id`
    /// 的首条拒绝晋升写入正式 `last_rejection` 槽，其余未经确认的暂存条目一律丢弃。
    pub fn bind_turn_id(&self, turn_id: impl Into<String>) {
        let tid = turn_id.into();
        let mut guard = self.active_turn.lock();
        let mut promoted = None;
        if let Some(active) = guard.as_mut().filter(|a| a.epoch == self.epoch) {
            promoted = active.staged_rejections.remove(&tid);
            active.staged_rejections.clear();
            active.bound_turn_id = Some(tid);
        }
        if let Some(sentinel) = promoted {
            if self.live_turn_epoch.load(Ordering::Acquire) == self.epoch {
                let mut rej = self.last_rejection.lock();
                if self.live_turn_epoch.load(Ordering::Acquire) == self.epoch
                    && rej.as_ref().is_none_or(|(ep, _)| *ep != self.epoch)
                {
                    *rej = Some((self.epoch, sentinel));
                }
            }
        }
    }

    /// 同一 Kaya 主回合内启动下一次 Codex attempt（如 `must_reply` 静默纠偏重试）前调用：
    /// 将上一 attempt 的 `bound_turn_id` 移入 `retired_turn_ids`，清空旧暂存与上一 attempt 残留拒绝，
    /// 使迟到的旧 attempt 请求立即失权，同时允许新 attempt 在 `turn/start` 返回前发起的首跳请求正常归属与暂存。
    pub fn begin_next_attempt(&self) {
        let mut guard = self.active_turn.lock();
        if let Some(active) = guard.as_mut().filter(|a| a.epoch == self.epoch) {
            if let Some(prev_tid) = active.bound_turn_id.take() {
                active.retired_turn_ids.insert(prev_tid);
            }
            active.staged_rejections.clear();
        }
        let mut rej = self.last_rejection.lock();
        if rej.as_ref().is_some_and(|(ep, _)| *ep == self.epoch) {
            *rej = None;
        }
    }
}

impl Drop for BuiltinTurnGuard {
    fn drop(&mut self) {
        self.thinking_enabled.store(false, Ordering::Release);
        let _ = self.live_turn_epoch.compare_exchange(
            self.epoch,
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        let mut guard = self.active_turn.lock();
        if guard.as_ref().is_some_and(|a| a.epoch == self.epoch) {
            *guard = None;
        }
    }
}

fn single_nonempty_header<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
    let mut iter = headers.get_all(name).iter();
    let first = iter.next()?.to_str().ok()?.trim();
    if first.is_empty() || iter.next().is_some() {
        return None;
    }
    Some(first)
}

fn parse_turn_metadata_object(raw: &str) -> Result<serde_json::Map<String, serde_json::Value>, ()> {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        _ => Err(()),
    }
}

fn is_background_or_non_primary_codex_request(
    headers: &axum::http::HeaderMap,
    body: Option<&serde_json::Value>,
) -> bool {
    for bg_header in [
        "x-openai-subagent",
        "x-openai-memgen-request",
        "x-codex-parent-thread-id",
    ] {
        if headers.contains_key(bg_header) {
            return true;
        }
    }
    let client_meta = body
        .and_then(|v| v.get("client_metadata"))
        .and_then(serde_json::Value::as_object);
    if let Some(meta) = client_meta {
        for bg_key in [
            "x-openai-subagent",
            "x-codex-parent-thread-id",
            "parent_thread_id",
            "parent_turn_id",
        ] {
            if meta.get(bg_key).is_some_and(|v| !v.is_null()) {
                return true;
            }
        }
    }
    let mut meta_objs = Vec::with_capacity(2);
    if headers.contains_key("x-codex-turn-metadata") {
        let Some(raw) = single_nonempty_header(headers, "x-codex-turn-metadata") else {
            return true;
        };
        let Ok(obj) = parse_turn_metadata_object(raw) else {
            return true;
        };
        meta_objs.push(obj);
    }
    if let Some(raw_val) = client_meta.and_then(|m| m.get("x-codex-turn-metadata")) {
        if !raw_val.is_null() {
            let parsed = match raw_val {
                serde_json::Value::String(s) => parse_turn_metadata_object(s),
                serde_json::Value::Object(map) => Ok(map.clone()),
                _ => Err(()),
            };
            let Ok(obj) = parsed else {
                return true;
            };
            meta_objs.push(obj);
        }
    }
    for obj in &meta_objs {
        if let Some(kind) = obj.get("request_kind") {
            if kind.as_str() != Some("turn") {
                return true;
            }
        }
        if let Some(src) = obj.get("thread_source") {
            if !matches!(src.as_str(), Some("turn" | "user" | "compact")) {
                return true;
            }
        }
        if let Some(trig) = obj.get("turn_trigger") {
            if !matches!(trig.as_str(), Some("turn" | "user" | "compact")) {
                return true;
            }
        }
    }
    false
}

fn optional_single_header<'a>(
    headers: &'a axum::http::HeaderMap,
    name: &str,
) -> Result<Option<&'a str>, ()> {
    if !headers.contains_key(name) {
        return Ok(None);
    }
    single_nonempty_header(headers, name).map(Some).ok_or(())
}

fn optional_nonempty_json_field<'a>(
    map: Option<&'a serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> Result<Option<&'a str>, ()> {
    let Some(val) = map.and_then(|m| m.get(key)) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    val.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Some)
        .ok_or(())
}

fn unify_consistent_claims(claims: &[Option<&str>]) -> Result<Option<String>, ()> {
    let mut agreed: Option<&str> = None;
    for claim in claims.iter().flatten() {
        if let Some(prev) = agreed {
            if prev != *claim {
                return Err(());
            }
        } else {
            agreed = Some(*claim);
        }
    }
    Ok(agreed.map(str::to_string))
}

fn extract_codex_request_attribution(
    headers: &axum::http::HeaderMap,
    body: Option<&serde_json::Value>,
) -> Result<(Option<String>, Option<String>), ()> {
    let client_meta = match body.and_then(|v| v.get("client_metadata")) {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Object(map)) => Some(map),
        Some(_) => return Err(()),
    };
    let header_turn_meta = match optional_single_header(headers, "x-codex-turn-metadata")? {
        Some(raw) => Some(parse_turn_metadata_object(raw)?),
        None => None,
    };
    let canonical_turn_meta = match client_meta.and_then(|m| m.get("x-codex-turn-metadata")) {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(parse_turn_metadata_object(s)?),
        Some(serde_json::Value::Object(map)) => Some(map.clone()),
        Some(_) => return Err(()),
    };

    let thread_claims = [
        optional_nonempty_json_field(client_meta, "thread_id")?,
        optional_nonempty_json_field(canonical_turn_meta.as_ref(), "thread_id")?,
        optional_nonempty_json_field(client_meta, "session_id")?,
        optional_single_header(headers, "thread-id")?,
        optional_single_header(headers, "x-codex-thread-id")?,
        optional_nonempty_json_field(header_turn_meta.as_ref(), "thread_id")?,
        optional_single_header(headers, "session-id")?,
        optional_single_header(headers, "session_id")?,
    ];
    let thread_id = unify_consistent_claims(&thread_claims)?;

    let turn_claims = [
        optional_nonempty_json_field(client_meta, "turn_id")?,
        optional_nonempty_json_field(canonical_turn_meta.as_ref(), "turn_id")?,
        optional_nonempty_json_field(client_meta, "root_turn_id")?,
        optional_single_header(headers, "turn-id")?,
        optional_single_header(headers, "x-codex-turn-id")?,
        optional_nonempty_json_field(header_turn_meta.as_ref(), "turn_id")?,
    ];
    let turn_id = unify_consistent_claims(&turn_claims)?;

    Ok((thread_id, turn_id))
}

impl BuiltinChatAuthorization {
    pub fn new(
        with_current: crate::net::proxy::SendGate,
        refresh: BuiltinChatRefresh,
        expire: BuiltinChatExpire,
    ) -> Self {
        Self {
            with_current,
            refresh,
            expire,
            thinking_enabled: Arc::new(AtomicBool::new(false)),
            next_turn_epoch: AtomicU64::new(0),
            live_turn_epoch: Arc::new(AtomicU64::new(0)),
            current_turn_epoch: AtomicU64::new(0),
            active_turn: Arc::new(parking_lot::Mutex::new(None)),
            last_rejection: Arc::new(parking_lot::Mutex::new(None)),
        }
    }

    /// 为独立槽位/预热进程创建独立回合状态实例，共享同一账号权柄与刷新器，绝不共享可变回合状态。
    pub fn with_fresh_turn_state(&self) -> Self {
        Self::new(
            Arc::clone(&self.with_current),
            Arc::clone(&self.refresh),
            Arc::clone(&self.expire),
        )
    }

    fn begin_turn_internal(
        &self,
        thinking_enabled: bool,
        awaiting_binding: bool,
    ) -> BuiltinTurnGuard {
        let epoch = self.next_turn_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut active = self.active_turn.lock();
            *active = Some(ActiveBuiltinTurn {
                epoch,
                thinking_enabled,
                awaiting_binding,
                expected_thread_id: None,
                bound_turn_id: None,
                retired_turn_ids: HashSet::new(),
                staged_rejections: std::collections::HashMap::new(),
            });
        }
        let mut guard = self.last_rejection.lock();
        *guard = None;
        self.current_turn_epoch.store(epoch, Ordering::Release);
        self.live_turn_epoch.store(epoch, Ordering::Release);
        drop(guard);
        self.thinking_enabled
            .store(thinking_enabled, Ordering::Release);
        BuiltinTurnGuard {
            epoch,
            thinking_enabled: Arc::clone(&self.thinking_enabled),
            live_turn_epoch: Arc::clone(&self.live_turn_epoch),
            active_turn: Arc::clone(&self.active_turn),
            last_rejection: Arc::clone(&self.last_rejection),
        }
    }

    /// 开启一次用户主回合：分配单调递增回合代际、清空旧拒绝诊断，并按本回合设置开启/关闭思考模式直到守卫释放。
    pub fn begin_turn(&self, thinking_enabled: bool) -> BuiltinTurnGuard {
        self.begin_turn_internal(thinking_enabled, false)
    }

    /// 开启要求严格线程/回合身份归属的主回合（生产 `CodexRuntimeHost` 使用）：
    /// 在 `bind_thread` 完成前不接纳任何无归属的网关请求写入拒绝诊断槽。
    pub fn begin_turn_requiring_attribution(&self, thinking_enabled: bool) -> BuiltinTurnGuard {
        self.begin_turn_internal(thinking_enabled, true)
    }

    pub fn active_turn_epoch(&self) -> u64 {
        self.live_turn_epoch.load(Ordering::Acquire)
    }

    pub fn thinking_enabled(&self) -> bool {
        self.thinking_enabled.load(Ordering::Acquire)
    }

    pub fn thinking_enabled_for_turn(&self, turn_epoch: u64) -> bool {
        if turn_epoch == 0 || self.live_turn_epoch.load(Ordering::Acquire) != turn_epoch {
            return false;
        }
        let guard = self.active_turn.lock();
        guard
            .as_ref()
            .is_some_and(|a| a.epoch == turn_epoch && a.thinking_enabled)
    }

    /// 核验入站 Codex 请求的原始身份归属并返回带精确 `claimed_turn_id` 的归属凭证
    ///（任何字段冲突、后台子代理/记忆请求、跨线程、已退网回合或空闲期一律返回 `epoch = 0`）。
    pub fn resolve_request_attribution(
        &self,
        headers: &axum::http::HeaderMap,
        body: Option<&serde_json::Value>,
    ) -> BuiltinRequestAttribution {
        let live = self.live_turn_epoch.load(Ordering::Acquire);
        if live == 0 || is_background_or_non_primary_codex_request(headers, body) {
            return BuiltinRequestAttribution::default();
        }
        let Ok((req_thread_id, req_turn_id)) = extract_codex_request_attribution(headers, body)
        else {
            return BuiltinRequestAttribution::default();
        };
        let guard = self.active_turn.lock();
        let Some(active) = guard.as_ref() else {
            return BuiltinRequestAttribution::default();
        };
        if active.epoch == 0
            || active.epoch != live
            || self.live_turn_epoch.load(Ordering::Acquire) != active.epoch
            || active.awaiting_binding
        {
            return BuiltinRequestAttribution::default();
        }
        if let Some(expected_tid) = active.expected_thread_id.as_deref() {
            if req_thread_id.as_deref() != Some(expected_tid) {
                return BuiltinRequestAttribution::default();
            }
            let Some(turn_id) = req_turn_id.as_deref() else {
                return BuiltinRequestAttribution::default();
            };
            if active.retired_turn_ids.contains(turn_id) {
                return BuiltinRequestAttribution::default();
            }
            if let Some(bound_tid) = active.bound_turn_id.as_deref() {
                if turn_id != bound_tid {
                    return BuiltinRequestAttribution::default();
                }
            }
        } else if let Some(turn_id) = req_turn_id.as_deref() {
            if active.retired_turn_ids.contains(turn_id) {
                return BuiltinRequestAttribution::default();
            }
            if let Some(bound_tid) = active.bound_turn_id.as_deref() {
                if turn_id != bound_tid {
                    return BuiltinRequestAttribution::default();
                }
            }
        } else if active.bound_turn_id.is_some() {
            return BuiltinRequestAttribution::default();
        }
        BuiltinRequestAttribution {
            epoch: active.epoch,
            claimed_turn_id: req_turn_id,
        }
    }

    pub fn resolve_request_turn_epoch(
        &self,
        headers: &axum::http::HeaderMap,
        body: Option<&serde_json::Value>,
    ) -> u64 {
        self.resolve_request_attribution(headers, body).epoch
    }

    /// 按入站请求归属记录拒绝诊断：
    /// - 若当前活跃回合已确认 `bound_turn_id`，仅当请求 `claimed_turn_id` 精确相等时按首条保留写入正式 `last_rejection`；
    /// - 若当前活跃回合已绑定线程但尚未回填真实 `bound_turn_id`（`turn/start` 或 `/compact` `TurnStarted` 前的窄窗口），
    ///   仅按 `claimed_turn_id` 暂存首条拒绝，绝不直接写入正式 `last_rejection` 槽，待宿主 `bind_turn_id` 确认真实 ID 时才晋升匹配项并丢弃无关项。
    pub fn record_rejection_for_request(
        &self,
        attribution: &BuiltinRequestAttribution,
        sentinel: String,
    ) -> bool {
        let turn_epoch = attribution.epoch;
        if turn_epoch == 0 || self.live_turn_epoch.load(Ordering::Acquire) != turn_epoch {
            return false;
        }
        let mut active_guard = self.active_turn.lock();
        let Some(active) = active_guard.as_mut() else {
            return false;
        };
        if active.epoch != turn_epoch
            || active.awaiting_binding
            || self.live_turn_epoch.load(Ordering::Acquire) != turn_epoch
        {
            return false;
        }
        if let Some(tid) = attribution.claimed_turn_id.as_deref() {
            if active.retired_turn_ids.contains(tid) {
                return false;
            }
        }
        if let Some(bound_tid) = active.bound_turn_id.as_deref() {
            if attribution.claimed_turn_id.as_deref() != Some(bound_tid) {
                return false;
            }
            let mut rej = self.last_rejection.lock();
            if self.live_turn_epoch.load(Ordering::Acquire) != turn_epoch {
                return false;
            }
            if rej.as_ref().is_none_or(|(ep, _)| *ep != turn_epoch) {
                *rej = Some((turn_epoch, sentinel));
                return true;
            }
            return false;
        }
        if active.expected_thread_id.is_some() {
            let Some(tid) = attribution.claimed_turn_id.as_ref() else {
                return false;
            };
            if active.staged_rejections.contains_key(tid) {
                return false;
            }
            if active.staged_rejections.len() >= 16 {
                return false;
            }
            active.staged_rejections.insert(tid.clone(), sentinel);
            return true;
        }
        drop(active_guard);
        self.record_rejection_if_empty_for_turn(turn_epoch, sentinel)
    }

    /// 统一采用同代际首条拒绝保留（first-rejection-wins）语义，避免后续刷新失败或重试噪声覆盖首个根因拒绝。
    pub fn record_rejection_for_turn(&self, turn_epoch: u64, sentinel: String) -> bool {
        self.record_rejection_if_empty_for_turn(turn_epoch, sentinel)
    }

    pub fn record_rejection_if_empty_for_turn(&self, turn_epoch: u64, sentinel: String) -> bool {
        if turn_epoch == 0 || self.live_turn_epoch.load(Ordering::Acquire) != turn_epoch {
            return false;
        }
        let mut guard = self.last_rejection.lock();
        if self.live_turn_epoch.load(Ordering::Acquire) != turn_epoch {
            return false;
        }
        if guard.as_ref().is_none_or(|(ep, _)| *ep != turn_epoch) {
            *guard = Some((turn_epoch, sentinel));
            true
        } else {
            false
        }
    }

    pub fn take_last_rejection_for_turn(&self, turn_epoch: u64) -> Option<String> {
        if turn_epoch == 0 {
            return None;
        }
        let mut guard = self.last_rejection.lock();
        if guard.as_ref().is_some_and(|(ep, _)| *ep == turn_epoch) {
            guard.take().map(|(_, sentinel)| sentinel)
        } else {
            None
        }
    }

    pub fn record_rejection(&self, sentinel: String) {
        let _ = self.record_rejection_if_empty_for_turn(self.active_turn_epoch(), sentinel);
    }

    pub fn record_rejection_if_empty(&self, sentinel: String) {
        let _ = self.record_rejection_if_empty_for_turn(self.active_turn_epoch(), sentinel);
    }

    pub fn take_last_rejection(&self) -> Option<String> {
        let epoch = self.current_turn_epoch.load(Ordering::Acquire);
        self.take_last_rejection_for_turn(epoch)
    }
}

impl fmt::Debug for NativeChatSendGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeChatSendGate").finish_non_exhaustive()
    }
}

/// 已签发的生产 consumer grant 凭据包:快照仅存 `token_key`(SHA-256 hex),
/// 原始 `token` 由调用方经 `ZeroizingToken` 持有并注入受控子进程环境。
#[derive(Debug)]
pub struct IssuedConsumerGrant {
    pub token_key: String,
    pub scope_id: String,
    pub revision: u64,
    pub expires_at: u64,
    pub alias: String,
    pub token: ZeroizingToken,
}

/// 生产 consumer grant 签发失败的零内容固定错误码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsumerInstallError {
    InvalidTtl,
    InvalidEndpoint,
    MissingProtocol,
    ChatgptNotAllowed,
    RevisionDrift,
    TokenShape,
    SupervisorBudgetRequired,
}

impl ConsumerInstallError {
    pub const fn code(self) -> &'static str {
        match self {
            ConsumerInstallError::InvalidTtl => "consumer_invalid_ttl",
            ConsumerInstallError::InvalidEndpoint => "consumer_invalid_endpoint",
            ConsumerInstallError::MissingProtocol => "consumer_missing_protocol",
            ConsumerInstallError::ChatgptNotAllowed => "chatgpt_subscription_unqualified",
            ConsumerInstallError::RevisionDrift => "consumer_revision_drift",
            ConsumerInstallError::TokenShape => "consumer_token_shape",
            ConsumerInstallError::SupervisorBudgetRequired => "supervisor_budget_required",
        }
    }
}

impl fmt::Display for ConsumerInstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// 校验生产能力 token 形状:`kayacp_` + 64 字符小写 hex。
pub fn validate_production_token(token: &str) -> Result<(), ConsumerInstallError> {
    let Some(hex) = token.strip_prefix(PROD_CAPABILITY_PREFIX) else {
        return Err(ConsumerInstallError::TokenShape);
    };
    if hex.len() != PROD_CAPABILITY_HEX_LEN
        || !hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(ConsumerInstallError::TokenShape);
    }
    Ok(())
}

/// 签发新的生产能力 token(`kayacp_` + 两段 UUID v4 simple hex,零新依赖)。
/// 供调用方在启动受控 sidecar 前生成并注入子进程环境,随后在取得进程锚点
/// (`ProcessIdentity`)后通过 `GatewayState::install_consumer_with_token` 绑定。
pub fn issue_production_token() -> ZeroizingToken {
    use std::fmt::Write as _;

    let mut token = String::with_capacity(PROD_CAPABILITY_PREFIX.len() + PROD_CAPABILITY_HEX_LEN);
    token.push_str(PROD_CAPABILITY_PREFIX);
    let _ = write!(
        &mut token,
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    debug_assert!(validate_production_token(&token).is_ok());
    ZeroizingToken::new(token)
}

/// consumer grant:**不含 token 本体**(快照只存 `consumer_token_key` 的
/// SHA-256 hash);进程身份、scope、路由、revision 与 consumer 类型全部
/// 与快照同代核验。
#[derive(Clone, Debug)]
pub(crate) struct ConsumerGrant {
    /// 随机不透明 scope 标识(UUID;不由 model / path / header 推导)。
    pub(crate) scope_id: String,
    /// 精确本地端点(已接受连接的 local 必须逐字等于它)。
    pub(crate) endpoint: SocketAddr,
    /// 登记的进程身份(PID + 启动时间逐字匹配,防 PID 复用)。
    pub(crate) process: ProcessIdentity,
    pub(crate) route: ConsumerRouteIdentity,
    pub(crate) kind: ConsumerKind,
    /// 过期时间(unix 秒);`now >= expires_at` 即拒绝。
    pub(crate) expires_at: u64,
    /// 签发时的快照 revision;与当前快照 revision 不一致即拒绝。
    pub(crate) revision: u64,
}

/// consumer token 的命名空间索引:64 字符小写 SHA-256 hex。
/// token 本体绝不进快照 / 日志 / 审计 / 证据。
pub(crate) fn consumer_token_key(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// 生成随机不透明 scope id(UUID v4);不从 model / path / header 推导。
pub(crate) fn new_scope_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// 当前 unix 秒(expiry 判定与 grant 签发共用同一时钟口径)。
pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 已接受连接保留的地址对:local = 网关监听地址,peer = 客户端地址。
/// `find_socket_owner(peer, local)` 按客户端 socket 的 laddr/faddr 四元组
/// 找唯一属主进程。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AcceptedConnection {
    pub(crate) local: SocketAddr,
    pub(crate) peer: SocketAddr,
}

/// consumer 准入拒绝:固定零内容哨兵,不带任何细节。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConsumerRejection {
    Denied,
}

/// 纯核验函数:OS 属主解析由调用方注入(`owner`),无 OS 的单元测试可覆盖
/// 全部负向组合。任一不符固定 `Denied`,不区分原因(零内容纪律)。
pub(crate) fn verify(
    grant: &ConsumerGrant,
    scope_route: Option<&EntryRoute>,
    snapshot_revision: u64,
    connection: Option<AcceptedConnection>,
    owner: Result<ProcessIdentity, ProcessIdentityError>,
    now: u64,
) -> Result<(), ConsumerRejection> {
    // 所有受支持 ConsumerKind 走同一 fail-closed 核验链。
    match grant.kind {
        ConsumerKind::CodexMainChat
        | ConsumerKind::CodexSupervisor
        | ConsumerKind::NativeKayaChat
        | ConsumerKind::NativeAux
        | ConsumerKind::NativeIm(_) => {}
        #[cfg(any(test, feature = "qualification"))]
        ConsumerKind::CodexSidecar => {}
    }
    if now >= grant.expires_at {
        return Err(ConsumerRejection::Denied);
    }
    // 已接受连接:local 必须逐字等于 grant 登记的精确端点。
    let Some(connection) = connection else {
        return Err(ConsumerRejection::Denied);
    };
    if connection.local != grant.endpoint {
        return Err(ConsumerRejection::Denied);
    }
    // socket→PID+start-time 的唯一属主必须等于登记的进程身份;
    // unknown / multiple / 平台不支持一律 fail-closed。
    let owner = owner.map_err(|_| ConsumerRejection::Denied)?;
    if owner != grant.process {
        return Err(ConsumerRejection::Denied);
    }
    // revision 必须与当前同源快照一致(快照替换已使旧 grant 失效)。
    if grant.revision != snapshot_revision {
        return Err(ConsumerRejection::Denied);
    }
    // scope 路由必须存在于同一份快照,且完整路由身份逐字一致。
    let Some(route) = scope_route else {
        return Err(ConsumerRejection::Denied);
    };
    if route.provider_id != grant.route.provider_id
        || route.model != grant.route.model_id
        || route.protocol != Some(grant.route.protocol)
        || route.alias != grant.route.alias
    {
        return Err(ConsumerRejection::Denied);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
