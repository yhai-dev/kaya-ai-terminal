//! 供应商凭据解析(Phase 3 Task 3):[`resolve_bearer_with_seams`] —— 库 provider 的
//! 唯一凭据解析点(spec §6)。
//!
//! 语义(已裁决,勿改):
//!   - `api_key` → keychain `llm_api_key_<p_id>`;缺 key 固定哨兵
//!     `model_provider_no_api_key:<id>`;
//!   - `oauth` → token 包(内存缓存 → keychain `llm_oauth_<p_id>`),临期
//!     (<300s)先 refresh;**单飞**(per-provider tokio Mutex,锁内重读);
//!   - refresh 瞬态失败:`Automatic` 回旧 access 试一次(下一次调用重新
//!     判定);`ForceAfter401` 直接 Err `oauth_refresh_failed`(不置 expired);
//!   - refresh 401/403 → 置 **纯内存** expired 标记 + Err `oauth_expired`
//!     (token 包保留不删);标记一旦置上,后续解析零网络直接 Err,直到
//!     重新登录(`provider_oauth_start` 成功)/ logout / delete 清除;
//!   - expired 标记不落盘(裁决):重启后外观回到「已登录」,首次调用
//!     失败再标定 —— token 包的唯一事实在 keychain,不在库文件里维护
//!     第二份可失配的状态。
//!
//! 隐私:token / refresh_token 绝不进日志、审计、IPC;错误全为固定哨兵
//! (零上游 body 回显);[`ResolvedBearer`] 的 Debug 手写 redacted。
//! app_log 只记 provider_id + 事件名 + 固定 sentinel。
//!
//! 并发:Keychain 同步 I/O 一律经生产 seam 走 spawn_blocking;**绝不**在
//! `STORE_LOCK` 内刷新 token。API Key 分支仅在校验 provider 快照与读取
//! key 时短暂持锁;OAuth 网络刷新始终在该锁外执行。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use futures::future::BoxFuture;

use kaya_core::net::proxy::{with_send_authority, ProxyScope, SendGate};
use kaya_core::oauth::{
    startable_config, DeviceMeta, OAuthFlow, OAuthTokenBundle, OAUTH_REFRESH_FAILED,
    OAUTH_REFRESH_INVALID_GRANT, OAUTH_REFRESH_REJECTED,
};

use crate::auth_region::Region;
use crate::model_library::ModelProvider;
use crate::model_library::{api_key_name, clamp_sentinel_payload, provider_auth_kind, LogNote};

// ─── 固定错误哨兵(全部零 token / body 回显;Task 2 的哨兵经 kaya_core
// 直接复用,这里只列本模块新增的)─────────────────────────────────────

/// 无 token 包(未登录 / logout 后 / delete 后)。
pub(crate) const OAUTH_NOT_LOGGED_IN: &str = "oauth_not_logged_in";
/// refresh 凭据被拒(401/403)后的统一出口:expired 标记已置,需重新登录。
pub(crate) const OAUTH_EXPIRED: &str = "oauth_expired";
/// 目录无可启动 OAuth 配置(无 preset / preset 不在目录 / coming / 配置
/// 不完整)。refresh 与 start 共用。
pub(crate) const OAUTH_NOT_STARTABLE: &str = "oauth_not_startable";
/// 该 provider 不是 oauth 认证(读侧 None 视同 api_key)。
pub(crate) const OAUTH_PROVIDER_NOT_OAUTH: &str = "oauth_provider_not_oauth";
/// logout 的 keychain 删除失败(内存态已清,残留 keychain 条目是卫生问题)。
pub(crate) const OAUTH_LOGOUT_FAILED: &str = "oauth_logout_failed";
/// token 已换到但 keychain 持久化失败(resolver 侧降级:内存持新包继续
/// 本进程会话;flow 侧把该哨兵落成 error 状态)。
pub(crate) const OAUTH_TOKEN_PERSIST_FAILED: &str = "oauth_token_persist_failed";
/// OAuth provider 的启用端点不在目录 preset 的端点白名单内(review C-1):
/// 真实 access token 只允许发往供应商自己的 host。落库与解析两处共用。
pub(crate) const OAUTH_ENDPOINT_NOT_ALLOWLISTED: &str = "oauth_endpoint_not_allowlisted";

/// 无凭据类哨兵(Task 6):这些失败意味着「当前没有可用 oauth 凭据」,
/// 装配层视同 `None`(Passthrough + warn),usage 侧归 `auth`;其余失败
/// (keychain 读失败 / refresh 瞬态失败等)属基础设施问题,不得吞成
/// 「未登录」。
pub(crate) fn is_no_credential_sentinel(sentinel: &str) -> bool {
    matches!(
        sentinel,
        OAUTH_NOT_LOGGED_IN
            | OAUTH_EXPIRED
            | OAUTH_NOT_STARTABLE
            | OAUTH_PROVIDER_NOT_OAUTH
            | OAUTH_ENDPOINT_NOT_ALLOWLISTED
            // 2026-10-27(OpenAI ChatGPT 订阅):缺 ChatGPT 账号身份 ——
            // 上游强制要求 `chatgpt-account-id`,缺了就发不出可用请求。
            // 语义同「未登录」:**装配层按无凭据降级**(该 provider 不装
            // 凭据、凭据就绪判定为 false),**不得**因此整次快照失败
            // (那会让一个 provider 的坏凭据打掉所有 agent 的路由)。
            | kaya_core::oauth::OAUTH_ACCOUNT_ID_MISSING
            // 防御:resolve 已把永久失效折叠为 oauth_expired,此哨兵不应
            // 出现在无凭据判定面上;列入以防将来新增旁路直接透传。
            | OAUTH_REFRESH_INVALID_GRANT
            // review C-2:装配期库视图与解析期库视图之间 provider 被删 /
            // 认证方式被切走 —— 视同「没有可用凭据」,不整次上抛。
            | "model_provider_not_found"
            | "model_provider_no_api_key"
    ) || sentinel.starts_with("model_provider_not_found:")
        || sentinel.starts_with("model_provider_no_api_key:")
}

/// 端点 origin 归一(scheme + host + 端口;大小写不敏感,补默认端口)。
fn endpoint_origin(raw: &str) -> Option<(String, String, u16)> {
    let url = url::Url::parse(raw.trim()).ok()?;
    Some((
        url.scheme().to_ascii_lowercase(),
        url.host_str()?.to_ascii_lowercase(),
        url.port_or_known_default()?,
    ))
}

/// OAuth 端点白名单门(spec §6「端点白名单化,防任意 URL 诱导授权」;零网络):
/// `auth_kind == "oauth"` 时,provider 上**每个启用**的端点都必须与目录
/// preset 声明的某个端点同 scheme + host + port。
///
/// 这是凭据解析与落库校验共用的判据:库文件被
/// 手改、从备份恢复、或 UI 笔误把 base_url 指到别的 host 时,kaya 绝不会
/// 把供应商的 access token 发过去(刷新后的新 token 同样受此闸)。
/// 无 preset / 目录无 oauth 块 / 目录端点集为空一律拒(与
/// `startable_config` 同口径);零启用端点也拒(否则 `checked == 0`
/// 会退化成「无约束」)。
pub(crate) fn oauth_endpoints_allowlisted(provider: &ModelProvider) -> bool {
    let Some(preset_id) = provider
        .preset_id
        .as_deref()
        .map(str::trim)
        .filter(|preset| !preset.is_empty())
    else {
        return false;
    };
    let Some(entry) = kaya_core::catalog::find(preset_id) else {
        return false;
    };
    if entry.oauth.is_none() {
        return false;
    }
    let allowed: HashSet<(String, String, u16)> = [
        entry.endpoints.chat.as_ref(),
        entry.endpoints.anthropic.as_ref(),
        entry.endpoints.openai.as_ref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|endpoint| endpoint_origin(&endpoint.base_url))
    .collect();
    if allowed.is_empty() {
        return false;
    }
    let enabled = [
        provider
            .chat
            .as_ref()
            .filter(|e| e.enabled)
            .map(|e| e.base_url.as_str()),
        provider
            .anthropic
            .as_ref()
            .filter(|e| e.enabled)
            .map(|e| e.base_url.as_str()),
        provider
            .openai
            .as_ref()
            .filter(|e| e.enabled)
            .map(|e| e.base_url.as_str()),
    ]
    .into_iter()
    .flatten();
    let mut checked = 0usize;
    for base_url in enabled {
        checked += 1;
        match endpoint_origin(base_url) {
            Some(origin) if allowed.contains(&origin) => {}
            _ => return false,
        }
    }
    checked > 0
}

/// 临期阈值(秒):`expires_at - now < 300` 即先 refresh。
pub(crate) const REFRESH_MARGIN_SECS: i64 = 300;

/// epoch 秒(UTC)。
///
/// 坏时钟(系统时间早于 UNIX_EPOCH)时回 0 —— 只作临期比较:**0 会让任何
/// 正 expires_at 判「新鲜」**(review round-1 M-1:注释与 `is_fresh` 行为
/// 对齐,刻意不改成「一律过期」—— 坏时钟下避免刷新风暴;真的失效由上游
/// 401 → `ForceAfter401` 强制刷新路径兜底)。
pub(crate) fn system_now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ─── 进程级认证运行时(内存态)─────────────────────────────────────────

/// 本进程刷新后 Keychain 持久化失败时的降级锚点：
/// 记录失败前 Keychain 中的旧 `access_token` 与本进程内存中的新 `access_token`。
/// 校验时仍先读 Keychain：若 Keychain 已被删除（`Ok(None)`）或被外部进程替换为其他 token，
/// 仍严格 fail-closed 拒用；仅当 Keychain 仍持原旧 token 且内存缓存持对应新 token 时才视作有效降级。
#[derive(Debug, Clone)]
struct DegradedPersistEntry {
    keychain_access_token: String,
    cached_access_token: String,
}

/// OAuth token 包内存缓存 + expired 标记 + per-provider refresh 单飞锁。
///
/// 生产经 [`auth_runtime`] 取进程级单例;测试构造独立实例隔离全局态。
/// 全部是**纯内存**状态:不落盘(重启即回「无缓存」,keychain 是唯一
/// 持久事实);logout / delete 经 [`AuthRuntime::begin_revocation`] 屏蔽并清除。
pub(crate) struct AuthRuntime {
    bundles: Mutex<HashMap<String, OAuthTokenBundle>>,
    degraded_persist: Mutex<HashMap<String, DegradedPersistEntry>>,
    expired: Mutex<HashSet<String>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl AuthRuntime {
    pub(crate) fn new() -> Self {
        Self {
            bundles: Mutex::new(HashMap::new()),
            degraded_persist: Mutex::new(HashMap::new()),
            expired: Mutex::new(HashSet::new()),
            refresh_locks: Mutex::new(HashMap::new()),
        }
    }

    /// 内存缓存的 token 包(登录成功 / 刷新成功后写入;logout 清)。
    pub(crate) fn cached_bundle(&self, provider_id: &str) -> Option<OAuthTokenBundle> {
        self.bundles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(provider_id)
            .cloned()
    }

    /// 写入内存缓存(不做持久化 —— 持久化在调用方;即使 keychain 写失败,
    /// 内存也持新包:refresh token 已轮换,后续刷新绝不能再回用旧的)。
    pub(crate) fn store_bundle(&self, provider_id: &str, bundle: OAuthTokenBundle) {
        self.bundles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider_id.to_string(), bundle);
        self.degraded_persist
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(provider_id);
    }

    /// 若当前处于降级未持久化态，返回持久化失败前 Keychain 中记录的旧 `access_token`。
    pub(crate) fn degraded_persist_keychain_token(&self, provider_id: &str) -> Option<String> {
        self.degraded_persist
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(provider_id)
            .map(|e| e.keychain_access_token.clone())
    }

    /// 标记本进程刷新成功但 Keychain 写回失败的降级态。
    pub(crate) fn mark_degraded_persist(
        &self,
        provider_id: &str,
        keychain_access_token: &str,
        cached_access_token: &str,
    ) {
        let kc = keychain_access_token.trim();
        let cached = cached_access_token.trim();
        if kc.is_empty() || cached.is_empty() {
            return;
        }
        self.degraded_persist
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                provider_id.to_string(),
                DegradedPersistEntry {
                    keychain_access_token: kc.to_string(),
                    cached_access_token: cached.to_string(),
                },
            );
    }

    /// 结合权威 Keychain 读取结果与降级持久化锚点解析当前有效 OAuth token 包（#11）：
    /// - Keychain 为 `None` 或空 token 时一律返回 `None`（即使本进程 `cached_bundle` 尚温热，
    ///   跨进程 Keychain 删除/登出也必须立即生效，绝不绕过 Keychain）；
    /// - Keychain 非空时，仅当命中本进程已登记的降级持久化锚点且 Keychain 仍为失败前旧 token
    ///   时才返回内存新包；否则以 Keychain 返回的权威包为准。
    pub(crate) fn resolve_effective_bundle_with_keychain(
        &self,
        provider_id: &str,
        kc_bundle: Option<OAuthTokenBundle>,
    ) -> Option<OAuthTokenBundle> {
        let kc = kc_bundle.filter(|b| !b.access_token.trim().is_empty())?;
        let degraded = self
            .degraded_persist
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(provider_id)
            .cloned();
        if let Some(entry) = degraded {
            if entry.keychain_access_token == kc.access_token.trim() {
                if let Some(cached) = self.cached_bundle(provider_id) {
                    if cached.access_token.trim() == entry.cached_access_token
                        && !cached.access_token.trim().is_empty()
                    {
                        return Some(cached);
                    }
                }
            }
        }
        Some(kc)
    }

    /// 撤销先屏蔽旧包，再清缓存。无锁读者在 Keychain 删除期间也不能重新读取旧包。
    pub(crate) fn begin_revocation(&self, provider_id: &str) {
        self.mark_expired(provider_id);
        self.remove_cached_bundle(provider_id);
    }

    #[cfg(test)]
    pub(crate) fn forget(&self, provider_id: &str) {
        self.remove_cached_bundle(provider_id);
        self.clear_expired(provider_id);
    }

    fn remove_cached_bundle(&self, provider_id: &str) {
        self.bundles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(provider_id);
        self.degraded_persist
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(provider_id);
    }

    /// refresh 401/403:置 expired 标记(token 包保留不删)。
    pub(crate) fn mark_expired(&self, provider_id: &str) {
        self.expired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider_id.to_string());
    }

    /// 二次 401 的条件标定:与 refresh / 登录提交共用 per-provider guard,
    /// 锁内重读 current;并发路径已换上新 bearer 时,迟到的拒绝不得把新包
    /// 遮蔽成 expired。
    pub(crate) async fn mark_expired_if_current(
        &self,
        provider_id: &str,
        rejected_token: &str,
        invalidate_routes: impl FnOnce(),
    ) {
        let _guard = self.refresh_guard(provider_id).await;
        if self
            .cached_bundle(provider_id)
            .as_ref()
            .is_some_and(|bundle| bundle.access_token.trim() == rejected_token.trim())
        {
            self.mark_expired(provider_id);
            invalidate_routes();
        }
    }

    /// 重新登录成功:清 expired 标记。
    pub(crate) fn clear_expired(&self, provider_id: &str) {
        self.expired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(provider_id);
    }

    pub(crate) fn is_expired(&self, provider_id: &str) -> bool {
        self.expired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(provider_id)
    }

    pub(crate) fn with_unexpired<T>(
        &self,
        provider_id: &str,
        step: impl FnOnce() -> T,
    ) -> Option<T> {
        let expired = self.expired.lock().unwrap_or_else(|e| e.into_inner());
        (!expired.contains(provider_id)).then(step)
    }

    /// per-provider refresh 单飞许可(等待者按 FIFO 排队;drop 即释放)。
    ///
    /// `pub(crate)`(review round-1 I-1b):`revoke_provider_with` 经它等在途
    /// refresh 落定后再清理(否则在途写入会复活已登出的凭据)。
    pub(crate) async fn refresh_guard(
        &self,
        provider_id: &str,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut map = self.refresh_locks.lock().unwrap_or_else(|e| e.into_inner());
            map.entry(provider_id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }
}

static AUTH_RUNTIME: OnceLock<AuthRuntime> = OnceLock::new();

/// 进程级认证运行时单例(生产唯一入口;测试用独立实例)。
pub(crate) fn auth_runtime() -> &'static AuthRuntime {
    AUTH_RUNTIME.get_or_init(AuthRuntime::new)
}

// ─── 解析 API ─────────────────────────────────────────────────────────

/// 解析模式:`Automatic` = 常规读取(临期才刷);`ForceAfter401` = 上游刚
/// 回 401,强制刷新一次(锁内发现 bundle 已被并发刷新替换则直接返回新
/// token,不再刷)。
///
/// `ForceAfter401` 的生产消费方:Chat 的 refreshing client(Task 5)、网关
/// 401 重放(壳层 `GatewayRouteAuthHook`,Task 6)与 usage 探测的 401
/// 重试一次(Task 6)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveMode {
    Automatic,
    /// 生产消费方:refreshing client 的 401 重试(`provider_chat.rs`)/ 网关
    /// 401 重放 / usage probe。
    ///
    /// `rejected_token` = 上游刚拒绝的那个 bearer(调用方不知道时为 None)。
    /// 锁内重读后若 current 已不是它(**刷新已完成 / 并发者先刷了**),直接
    /// 返回 current,不再消费一次 refresh token —— 否则迟到的 401 会让
    /// 每个在途请求各轮换一次 refresh token(review I:轮换即旧的失效,
    /// 任一响应丢失就把用户打成 `oauth_expired`)。
    ForceAfter401 {
        rejected_token: Option<String>,
    },
}

/// 解析出的 bearer(token 本体 + 可选的 ChatGPT 账号身份)。
///
/// Debug 手写 redacted —— 绝不 derive:token 与 account_id 都不进日志。
pub struct ResolvedBearer {
    /// 生产消费方:Chat / 辅助调用的统一 resolver(provider_chat.rs)与
    /// model_fetch 的 oauth 探测;网关快照 / usage probe 归 Task 6。
    pub token: String,
    /// ChatGPT 账号身份(2026-10-27,OpenAI ChatGPT 订阅):从 ID token 的
    /// `https://api.openai.com/auth` claims 解析,出站时写
    /// `chatgpt-account-id` 头。**只在 ChatGPT 订阅路由有值**;其余
    /// provider 恒 `None`。只进 Rust 内存 —— 不进 IPC / 日志 / 审计。
    pub account_id: Option<String>,
}

impl std::fmt::Debug for ResolvedBearer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedBearer")
            .field("token", &"<redacted>")
            .field(
                "account_id",
                &self.account_id.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// resolve_bearer 的可注入面(Phase 3 Task 3;refresh seam 选型 = boxed
/// future —— 与 kaya-core `PollClock` 先例同款,`dyn` 兼容且 Send 显式):
/// oauth token 包读 / 写、api_key 读、时间(epoch 秒,测试注入虚拟时钟)、
/// refresh 网络交换(生产 = Task 2 的 `refresh_oauth_token`)。
/// 生产实现([`KeychainSeams`])把 keychain 同步 I/O 包进 spawn_blocking。
pub(crate) trait BearerSeams: Send + Sync {
    fn now_epoch_secs(&self) -> i64;
    fn use_authoritative_bundle(&self) -> bool {
        false
    }

    fn oauth_get<'a>(
        &'a self,
        provider_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<OAuthTokenBundle>, String>>;
    fn oauth_set<'a>(
        &'a self,
        provider_id: &'a str,
        bundle: &'a OAuthTokenBundle,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn api_key_get<'a>(
        &'a self,
        provider_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>>;
    fn api_key_get_for_provider<'a>(
        &'a self,
        provider: &'a ModelProvider,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        self.api_key_get(&provider.id)
    }
    /// refresh 交换。**入参是整个旧包**而非裸 refresh_token ——
    /// OpenAI ChatGPT 订阅的 refresh 响应可能不带新 ID token,此时必须
    /// **沿用旧包里的 account id**(账号身份不随 token 轮换变化);Kimi
    /// device_code 的 refresh 形状不变(只取 refresh_token)。
    fn refresh<'a>(
        &'a self,
        proxy_scope: ProxyScope,
        preset_id: &'a str,
        meta: &'a DeviceMeta,
        previous: &'a OAuthTokenBundle,
    ) -> BoxFuture<'a, Result<OAuthTokenBundle, String>>;
}

/// 原请求的库版本和调用方许可跨单飞等待存活。
#[derive(Clone)]
pub(crate) struct OAuthRefreshAuthority {
    pub(crate) library: crate::model_library::LibraryVersionTicket,
    pub(crate) send: SendGate,
}

/// 生产 seam:oauth token 走 secret_tauri 的独立 keychain 域,api_key 走
/// per-provider BYOK key;两者同步 I/O 一律 spawn_blocking。
pub(crate) struct KeychainSeams {
    pub(crate) region: Region,
    pub(crate) staging: bool,
    pub(crate) provider_id: String,
    pub(crate) refresh_authority: Option<OAuthRefreshAuthority>,
}

impl BearerSeams for KeychainSeams {
    fn now_epoch_secs(&self) -> i64 {
        system_now_epoch_secs()
    }

    fn use_authoritative_bundle(&self) -> bool {
        self.refresh_authority.is_some()
    }

    fn oauth_get<'a>(
        &'a self,
        provider_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<OAuthTokenBundle>, String>> {
        let (region, staging) = (self.region, self.staging);
        let id = provider_id.to_string();
        Box::pin(async move {
            tauri::async_runtime::spawn_blocking(move || {
                crate::secret_tauri::oauth_token_get_sync(region, staging, &id)
            })
            .await
            .map_err(|e| format!("oauth token get join: {e}"))?
        })
    }

    fn oauth_set<'a>(
        &'a self,
        provider_id: &'a str,
        bundle: &'a OAuthTokenBundle,
    ) -> BoxFuture<'a, Result<(), String>> {
        let (region, staging) = (self.region, self.staging);
        let id = provider_id.to_string();
        let bundle = bundle.clone();
        Box::pin(async move {
            tauri::async_runtime::spawn_blocking(move || {
                crate::secret_tauri::oauth_token_set_sync(region, staging, &id, &bundle)
            })
            .await
            .map_err(|e| format!("oauth token set join: {e}"))?
        })
    }

    fn api_key_get<'a>(
        &'a self,
        provider_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        let (region, staging) = (self.region, self.staging);
        let key = api_key_name(provider_id);
        Box::pin(async move {
            tauri::async_runtime::spawn_blocking(move || {
                crate::secret_tauri::secret_get_sync(region, staging, &key)
            })
            .await
            .map_err(|e| format!("api key get join: {e}"))?
        })
    }

    fn api_key_get_for_provider<'a>(
        &'a self,
        provider: &'a ModelProvider,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        let (region, staging) = (self.region, self.staging);
        let provider = provider.clone();
        Box::pin(async move {
            tauri::async_runtime::spawn_blocking(move || {
                crate::model_library::keychain_store(region, staging).get_for_provider(&provider)
            })
            .await
            .map_err(|_| "model_provider_configuration_changed".to_string())?
        })
    }

    fn refresh<'a>(
        &'a self,
        proxy_scope: ProxyScope,
        preset_id: &'a str,
        meta: &'a DeviceMeta,
        previous: &'a OAuthTokenBundle,
    ) -> BoxFuture<'a, Result<OAuthTokenBundle, String>> {
        Box::pin(async move {
            let Some(config) = startable_config(preset_id) else {
                return Err(OAUTH_NOT_STARTABLE.to_string());
            };
            let authority = if let Some(authority) = &self.refresh_authority {
                // 单飞持有期间按真实 Keychain 验证将提交的 refresh token 与整个旧包。
                // 票据在读前捕获，防跨进程写入穿过读取和首次 poll。
                let (region, staging) = (self.region, self.staging);
                let provider_id = self.provider_id.clone();
                let old = previous.clone();
                let library = authority.library.clone();
                let ticket = tokio::task::spawn_blocking(move || {
                    let ticket = crate::secret_tauri::capture_credential_version_ticket();
                    let stored =
                        crate::secret_tauri::oauth_token_get_sync(region, staging, &provider_id)?;
                    let current =
                        auth_runtime().resolve_effective_bundle_with_keychain(&provider_id, stored);
                    if current.as_ref() != Some(&old)
                        || !ticket.is_current()
                        || !library.is_current()
                    {
                        return Err(OAUTH_REFRESH_FAILED.to_string());
                    }
                    Ok(ticket)
                })
                .await
                .map_err(|_| OAUTH_REFRESH_FAILED.to_string())??;
                let authority = authority.clone();
                let provider_id = self.provider_id.clone();
                let gate: SendGate = Arc::new(move |send| {
                    with_send_authority(Some(&authority.send), || {
                        crate::provider_chat::with_current_library_credentials(
                            &authority.library,
                            &ticket,
                            || auth_runtime().with_unexpired(&provider_id, send).is_some(),
                        )
                        .unwrap_or(false)
                    })
                    .unwrap_or(false)
                });
                Some(gate)
            } else {
                None
            };
            // 按 flow 分流:Kimi(device_code)与 OpenAI(browser_loopback)的
            // refresh 请求形状不同 —— Kimi 带 `X-Msh-*` 头且用 form;
            // OpenAI 用 **JSON body**(`grant_type` / `client_id` /
            // `refresh_token`,不带 scope,与 Codex 官方一致)。
            match config.flow {
                OAuthFlow::BrowserLoopback => {
                    kaya_core::oauth::openai::refresh_openai_token_with_authority(
                        config,
                        &previous.refresh_token,
                        &previous.device_id,
                        previous.account_id.as_deref(),
                        proxy_scope,
                        authority.as_ref(),
                    )
                    .await
                }
                _ => {
                    kaya_core::oauth::device_code::refresh_oauth_token_with_authority(
                        config,
                        meta,
                        &previous.refresh_token,
                        proxy_scope,
                        authority.as_ref(),
                    )
                    .await
                }
            }
        })
    }
}

/// 认证提交事务独立持锁落定;取消等待方只丢弃结果,不释放尚在提交的 refresh_guard。
pub(crate) async fn run_credential_transaction<T: Send + 'static>(
    operation: impl std::future::Future<Output = Result<T, String>> + Send + 'static,
) -> Result<T, String> {
    tokio::spawn(operation)
        .await
        .map_err(|_| OAUTH_REFRESH_FAILED.to_string())?
}

/// 可注入核心。生产调用方使用同一份 provider 快照校验端点并解析凭据。
///
/// `providers` 由调用方读库传入(核心零文件 I/O);`notes` 收集 app_log
/// 记录(只含 provider_id + 事件名 + 固定 sentinel,绝不带 token / body)。
pub(crate) async fn resolve_bearer_with(
    runtime: &AuthRuntime,
    seams: &dyn BearerSeams,
    providers: &[ModelProvider],
    provider_id: &str,
    proxy_scope: ProxyScope,
    mode: ResolveMode,
    notes: &mut Vec<LogNote>,
) -> Result<ResolvedBearer, String> {
    let provider = providers
        .iter()
        .find(|p| p.id == provider_id)
        .ok_or_else(|| {
            format!(
                "model_provider_not_found:{}",
                clamp_sentinel_payload(provider_id)
            )
        })?;
    // 读侧归一:None(未声明)视同 api_key。
    if provider_auth_kind(provider) != "oauth" {
        let key = seams.api_key_get_for_provider(provider).await?;
        let token = key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                format!(
                    "model_provider_no_api_key:{}",
                    clamp_sentinel_payload(provider_id)
                )
            })?;
        return Ok(ResolvedBearer {
            token,
            account_id: None,
        });
    }
    // oauth:目录可启动配置 + 端点白名单(零网络,先于任何 keychain 读 /
    // 刷新)。先判 preset(无 preset / 目录不可启动 → `oauth_not_startable`,
    // 更具体的诊断),再判端点 origin(review C-1:base_url 可编辑,不校验
    // 就是把供应商的 access token 交给任意 URL)。
    let preset_id = provider
        .preset_id
        .as_deref()
        .map(str::trim)
        .filter(|preset| !preset.is_empty())
        .ok_or_else(|| OAUTH_NOT_STARTABLE.to_string())?;
    if startable_config(preset_id).is_none() {
        return Err(OAUTH_NOT_STARTABLE.to_string());
    }
    if !oauth_endpoints_allowlisted(provider) {
        return Err(OAUTH_ENDPOINT_NOT_ALLOWLISTED.to_string());
    }
    // oauth:expired 标记已置 → 零网络直接 Err(重新登录前不打上游)。
    if runtime.is_expired(provider_id) {
        return Err(OAUTH_EXPIRED.to_string());
    }
    let mut bundle = load_bundle(runtime, seams, provider_id)
        .await?
        .ok_or_else(|| OAUTH_NOT_LOGGED_IN.to_string())?;
    if mode == ResolveMode::Automatic && is_fresh(&bundle, seams.now_epoch_secs()) {
        return resolved_from_bundle(&bundle, preset_requires_account_id(preset_id));
    }
    // 单飞:锁内重读(并发调用者已完成刷新 / 已标 expired / 已 logout 的
    // 窗口都靠这一步收敛,不重复打网络)。
    let _guard = runtime.refresh_guard(provider_id).await;
    if runtime.is_expired(provider_id) {
        return Err(OAUTH_EXPIRED.to_string());
    }
    let current = load_bundle(runtime, seams, provider_id)
        .await?
        .ok_or_else(|| OAUTH_NOT_LOGGED_IN.to_string())?;
    match mode {
        ResolveMode::Automatic if is_fresh(&current, seams.now_epoch_secs()) => {
            return resolved_from_bundle(&current, preset_requires_account_id(preset_id));
        }
        // ForceAfter401:锁内重读后凭据已不是被拒的那个(刷新已完成 /
        // 并发者先刷了 / device_id 变化)→ 直接返回 current,不再消费一次
        // refresh token。调用方不知道被拒 token 时退回「bundle 对象变了」
        // 的保守判定。
        ResolveMode::ForceAfter401 { rejected_token }
            if rejected_token
                .as_deref()
                .map(|rejected| current.access_token.trim() != rejected.trim())
                .unwrap_or(current != bundle) =>
        {
            return resolved_from_bundle(&current, preset_requires_account_id(preset_id));
        }
        _ => {}
    }
    bundle = current;
    // preset 与目录可启动配置已在上方统一校验(零网络),此处直接刷新。
    let meta = DeviceMeta::new(
        bundle.device_id.clone(),
        env!("CARGO_PKG_VERSION").to_string(),
    );
    match seams.refresh(proxy_scope, preset_id, &meta, &bundle).await {
        Ok(new_bundle) => {
            // 内存缓存先持新包(即使持久化失败):refresh token 已轮换,
            // 后续刷新绝不能再回用旧的。若连续处于降级持久化态，保留最早失败前 Keychain 中的旧 token 锚点。
            let prev_kc_token = runtime.degraded_persist_keychain_token(provider_id);
            runtime.store_bundle(provider_id, new_bundle.clone());
            if seams.oauth_set(provider_id, &new_bundle).await.is_err() {
                runtime.mark_degraded_persist(
                    provider_id,
                    prev_kc_token.as_deref().unwrap_or(&bundle.access_token),
                    &new_bundle.access_token,
                );
                // 持久化失败是降级不是终局:本进程继续用新 token;错误串
                // 绝不进 payload(app_log 只记 provider_id + 固定 sentinel)。
                notes.push(LogNote::warn(serde_json::json!({
                    "event": OAUTH_TOKEN_PERSIST_FAILED,
                    "provider_id": provider_id,
                    "sentinel": OAUTH_TOKEN_PERSIST_FAILED,
                })));
            }
            resolved_from_bundle(&new_bundle, preset_requires_account_id(preset_id))
        }
        Err(error) if error == OAUTH_REFRESH_REJECTED || error == OAUTH_REFRESH_INVALID_GRANT => {
            // 凭据被拒 / 永久失效(RFC 6749 invalid_grant 类):置 expired
            // (包保留),统一出口 oauth_expired —— 这是「重新登录是唯一出路」
            // 的唯一信号;若落进下面的瞬态分支,用户会永远停在「已登录」
            // 且每回合白打两次 token 端点(第 2 轮 review Important)。
            runtime.mark_expired(provider_id);
            notes.push(LogNote::warn(serde_json::json!({
                "event": "oauth_refresh_expired",
                "provider_id": provider_id,
                "sentinel": OAUTH_EXPIRED,
            })));
            Err(OAUTH_EXPIRED.to_string())
        }
        Err(_) => match mode {
            ResolveMode::ForceAfter401 { .. } => Err(OAUTH_REFRESH_FAILED.to_string()),
            // 瞬态失败:回旧 access 试一次(旧 token 可能仍有效;失败由
            // 上游 401 触发下一次 ForceAfter401,不在这里标 expired)。
            ResolveMode::Automatic => {
                resolved_from_bundle(&bundle, preset_requires_account_id(preset_id))
            }
        },
    }
}

/// 只读加载(内存缓存 → keychain),**绝不回填缓存**(controller round-1
/// 裁决):缓存只由「登录提交 / 刷新成功」的 writer-populate 写入、
/// logout / delete(`forget`)清。读回填是已登出凭据复活窗口的源头 ——
/// guard 前读会把 revoke 尚未删掉的旧包塞进缓存,revoke 落定后 guard 内
/// 重读命中该缓存 → 刷新写回 → 登出被复活。keychain 读失败原样上抛
/// (fail-closed:读不出凭据不能假装未登录)。
async fn load_bundle(
    runtime: &AuthRuntime,
    seams: &dyn BearerSeams,
    provider_id: &str,
) -> Result<Option<OAuthTokenBundle>, String> {
    if seams.use_authoritative_bundle() {
        return Ok(runtime.resolve_effective_bundle_with_keychain(
            provider_id,
            seams.oauth_get(provider_id).await?,
        ));
    }
    if let Some(bundle) = runtime.cached_bundle(provider_id) {
        return Ok(Some(bundle));
    }
    seams.oauth_get(provider_id).await
}

/// bearer + 可选的 ChatGPT 账号身份。
///
/// `require_account_id`(ChatGPT 订阅路由)时**缺账号身份即 fail-closed**
/// —— 上游强制要求 `chatgpt-account-id`,缺了就发不出可用请求;与其发一
/// 个注定 401 的请求,不如在解析层直接拒(哨兵 `oauth_account_id_missing`)。
fn resolved_from_bundle(
    bundle: &OAuthTokenBundle,
    require_account_id: bool,
) -> Result<ResolvedBearer, String> {
    let token = usable_access_token(bundle)?;
    // 账号身份是 **ChatGPT 订阅专属**的概念:只有该 preset 才带 —— 别的
    // provider 即便包里碰巧有值也不外带(身份头只对 ChatGPT 上游有意义)。
    let account_id = if require_account_id {
        bundle
            .account_id
            .clone()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    } else {
        None
    };
    if require_account_id && account_id.is_none() {
        return Err(kaya_core::oauth::OAUTH_ACCOUNT_ID_MISSING.to_string());
    }
    Ok(ResolvedBearer { token, account_id })
}

/// 该 preset 是否要求 ChatGPT 账号身份(目录**显式**声明的上游形态 ——
/// core 不按 host 猜)。
fn preset_requires_account_id(preset_id: &str) -> bool {
    kaya_core::catalog::find(preset_id).and_then(|entry| entry.upstream_flavor)
        == Some(kaya_core::catalog::UpstreamFlavor::ChatgptResponses)
}

/// 可用的 access token(trim 后非空)。空白 token 与「未登录」同口径
/// (review M-10):网关装配 / Chat 凭据闸都按 trim 后判空,resolver 若把
/// 原值直接下发,注入侧会得到空 header 或与判空结论不一致。
fn usable_access_token(bundle: &OAuthTokenBundle) -> Result<String, String> {
    let token = bundle.access_token.trim();
    if token.is_empty() {
        Err(OAUTH_NOT_LOGGED_IN.to_string())
    } else {
        Ok(token.to_string())
    }
}

/// 临期判定(整数比较,无时区 / 解析歧义)。
fn is_fresh(bundle: &OAuthTokenBundle, now: i64) -> bool {
    bundle.expires_at - now >= REFRESH_MARGIN_SECS
}

/// 使用调用方已读取的 provider 快照和真实 Keychain seam。
/// API Key 分支同持 `STORE_LOCK` 校验快照，OAuth 网络刷新在锁外执行。
pub(crate) async fn resolve_bearer_with_seams(
    region: Region,
    staging: bool,
    providers: &[ModelProvider],
    provider_id: &str,
    proxy_scope: ProxyScope,
    mode: ResolveMode,
) -> Result<ResolvedBearer, String> {
    resolve_with_keychain(
        KeychainSeams {
            region,
            staging,
            provider_id: provider_id.to_string(),
            refresh_authority: None,
        },
        providers,
        proxy_scope,
        mode,
    )
    .await
}

pub(crate) async fn resolve_gateway_oauth_bearer(
    region: Region,
    staging: bool,
    providers: &[ModelProvider],
    provider_id: &str,
    proxy_scope: ProxyScope,
    mode: ResolveMode,
    authority: OAuthRefreshAuthority,
) -> Result<ResolvedBearer, String> {
    resolve_with_keychain(
        KeychainSeams {
            region,
            staging,
            provider_id: provider_id.to_string(),
            refresh_authority: Some(authority),
        },
        providers,
        proxy_scope,
        mode,
    )
    .await
}

async fn resolve_with_keychain(
    seams: KeychainSeams,
    providers: &[ModelProvider],
    proxy_scope: ProxyScope,
    mode: ResolveMode,
) -> Result<ResolvedBearer, String> {
    let providers = providers.to_vec();
    run_credential_transaction(async move {
        let mut notes = Vec::new();
        let result = resolve_bearer_with(
            auth_runtime(),
            &seams,
            &providers,
            &seams.provider_id,
            proxy_scope,
            mode,
            &mut notes,
        )
        .await;
        crate::model_library::log_notes(notes).await;
        result
    })
    .await
}

/// app_log 落盘(调用方收集到 notes 后统一走这里;零内容 —— 只有
/// provider_id + 事件名 + 固定 sentinel)。`pub(crate)`(Phase 3 Task 5):
/// provider_chat 的解析期首跳解析复用同一落盘路径。
pub(crate) async fn log_notes_if_any(notes: Vec<LogNote>) {
    crate::model_library::log_notes(notes).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use kaya_core::oauth::OAuthConfig;
    use kaya_core::oauth::OAuthFlow;

    use crate::secret_tauri::{
        oauth_token_get_with, oauth_token_set_with, OAuthKeychain, OAuthStorageMode,
    };

    const PROVIDER: &str = "p_00000001";
    /// 目录里唯一可启动的 OAuth 预设(Task 1/2)。
    const PRESET: &str = "kimi-code-plan-cn";
    /// ChatGPT 订阅 preset(2026-10-27):目录显式声明上游 flavor。
    const CHATGPT_PRESET: &str = "openai-chatgpt";
    /// 虚拟时钟起点(任意固定值;不真读系统时钟)。
    const NOW: i64 = 1_800_000_000;
    const DEVICE_ID: &str = "11111111222233334444555555555555";

    // ─── 测试脚手架 ───────────────────────────────────────────────────

    /// 内存 keychain(实现 secret_tauri 的最小面;`_with` 编排复用同一份
    /// 序列化 / 校验 / 固定哨兵)。
    #[derive(Default)]
    struct MemOAuthKeychain {
        map: Mutex<HashMap<String, String>>,
    }

    impl OAuthKeychain for MemOAuthKeychain {
        fn get(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self
                .map
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(account)
                .cloned())
        }

        fn set(&self, account: &str, value: &str) -> Result<(), String> {
            self.map
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(account.to_string(), value.to_string());
            Ok(())
        }

        fn delete(&self, account: &str) -> Result<(), String> {
            self.map
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(account);
            Ok(())
        }
    }

    /// refresh seam 的可编程行为:`Bundle` / `Fail` 零网络(瞬态失败类测试
    /// 不真 sleep);`Http` 走 Task 2 的真实 refresh 编排打 wiremock。
    enum RefreshPlan {
        Bundle(OAuthTokenBundle),
        Fail(String),
        Http(OAuthConfig),
    }

    /// refresh 阻塞闸(并发用例):refresh 进入时通知 `started`,随后等
    /// `release` 放行 —— 让测试能确定性地把 revoke 排在在途 refresh 之后。
    #[derive(Clone)]
    struct RefreshBarrier {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    struct FakeSeams {
        now: Mutex<i64>,
        /// 内存 keychain(Arc:并发用例要与生产 `KeychainFlowStore` 共享同一
        /// 存储,断言 revoke 的删除确实落在 resolver 写入的同一份数据上)。
        kc: Arc<MemOAuthKeychain>,
        api_keys: Mutex<HashMap<String, String>>,
        plan: Mutex<RefreshPlan>,
        /// 每次 refresh 收到的 refresh_token(轮换断言:第二跳必须用新值)。
        refresh_tokens_seen: Mutex<Vec<String>>,
        refresh_scopes_seen: Mutex<Vec<ProxyScope>>,
        oauth_get_calls: AtomicUsize,
        fail_set: AtomicBool,
        barrier: Mutex<Option<RefreshBarrier>>,
        commit_barrier: Mutex<Option<RefreshBarrier>>,
        /// oauth_get 的可编程序列(残留窗口回归用例):按序返回,耗尽后回落
        /// 真 keychain。`None` 条目 = 本次返回「无包」(模拟 revoke 的删除
        /// 落在两次读之间)。
        oauth_get_plan: Mutex<std::collections::VecDeque<Option<OAuthTokenBundle>>>,
    }

    impl FakeSeams {
        fn new(plan: RefreshPlan) -> Self {
            Self {
                now: Mutex::new(NOW),
                kc: Arc::new(MemOAuthKeychain::default()),
                api_keys: Mutex::new(HashMap::new()),
                plan: Mutex::new(plan),
                refresh_tokens_seen: Mutex::new(Vec::new()),
                refresh_scopes_seen: Mutex::new(Vec::new()),
                oauth_get_calls: AtomicUsize::new(0),
                fail_set: AtomicBool::new(false),
                barrier: Mutex::new(None),
                commit_barrier: Mutex::new(None),
                oauth_get_plan: Mutex::new(std::collections::VecDeque::new()),
            }
        }

        fn set_plan(&self, plan: RefreshPlan) {
            *self.plan.lock().unwrap_or_else(|p| p.into_inner()) = plan;
        }

        fn set_refresh_barrier(&self, barrier: RefreshBarrier) {
            *self.barrier.lock().unwrap_or_else(|p| p.into_inner()) = Some(barrier);
        }

        /// 编程 oauth_get 序列(每次调用 pop 一个;耗尽后回落到真 keychain)。
        fn set_oauth_get_plan(&self, results: Vec<Option<OAuthTokenBundle>>) {
            *self
                .oauth_get_plan
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = results.into_iter().collect();
        }

        /// 预置 token 包(经真实 `_with` 编排写入内存 keychain)。
        fn seed_bundle(&self, bundle: &OAuthTokenBundle) {
            oauth_token_set_with(self.kc.as_ref(), PROVIDER, OAuthStorageMode::Single, bundle)
                .expect("seed bundle");
        }

        fn stored_bundle(&self) -> Option<OAuthTokenBundle> {
            oauth_token_get_with(self.kc.as_ref(), PROVIDER, OAuthStorageMode::Single)
                .expect("read stored bundle")
        }

        fn refresh_calls(&self) -> Vec<String> {
            self.refresh_tokens_seen
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }

        fn refresh_scopes(&self) -> Vec<ProxyScope> {
            self.refresh_scopes_seen
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }
    }

    impl BearerSeams for FakeSeams {
        fn now_epoch_secs(&self) -> i64 {
            *self.now.lock().unwrap_or_else(|p| p.into_inner())
        }

        fn oauth_get<'a>(
            &'a self,
            provider_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<OAuthTokenBundle>, String>> {
            self.oauth_get_calls.fetch_add(1, AtomicOrdering::SeqCst);
            let programmed = self
                .oauth_get_plan
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front();
            Box::pin(async move {
                if let Some(result) = programmed {
                    return Ok(result);
                }
                oauth_token_get_with(self.kc.as_ref(), provider_id, OAuthStorageMode::Single)
            })
        }

        fn oauth_set<'a>(
            &'a self,
            provider_id: &'a str,
            bundle: &'a OAuthTokenBundle,
        ) -> BoxFuture<'a, Result<(), String>> {
            let fail = self.fail_set.load(AtomicOrdering::SeqCst);
            let barrier = self.commit_barrier.lock().unwrap().clone();
            Box::pin(async move {
                if fail {
                    return Err("injected keychain set failure".to_string());
                }
                if let Some(barrier) = barrier {
                    let (kc, provider_id, bundle) =
                        (self.kc.clone(), provider_id.to_string(), bundle.clone());
                    return tokio::task::spawn_blocking(move || {
                        barrier.started.notify_one();
                        tokio::runtime::Handle::current().block_on(barrier.release.notified());
                        oauth_token_set_with(
                            kc.as_ref(),
                            &provider_id,
                            OAuthStorageMode::Single,
                            &bundle,
                        )
                    })
                    .await
                    .map_err(|_| "test commit join failed".to_string())?;
                }
                oauth_token_set_with(
                    self.kc.as_ref(),
                    provider_id,
                    OAuthStorageMode::Single,
                    bundle,
                )
            })
        }

        fn api_key_get<'a>(
            &'a self,
            provider_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<String>, String>> {
            let key = self
                .api_keys
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(provider_id)
                .cloned();
            Box::pin(async move { Ok(key) })
        }

        fn refresh<'a>(
            &'a self,
            proxy_scope: ProxyScope,
            _preset_id: &'a str,
            meta: &'a DeviceMeta,
            previous: &'a OAuthTokenBundle,
        ) -> BoxFuture<'a, Result<OAuthTokenBundle, String>> {
            self.refresh_scopes_seen
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(proxy_scope);
            self.refresh_tokens_seen
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(previous.refresh_token.clone());
            let barrier = self
                .barrier
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let immediate = match &*self.plan.lock().unwrap_or_else(|p| p.into_inner()) {
                RefreshPlan::Bundle(bundle) => Some(Ok(bundle.clone())),
                RefreshPlan::Fail(sentinel) => Some(Err(sentinel.clone())),
                RefreshPlan::Http(_) => None,
            };
            if let Some(result) = immediate {
                return Box::pin(async move {
                    // 一次 yield:让 join! 的并发调用者真正在单飞锁上排队。
                    tokio::task::yield_now().await;
                    if let Some(barrier) = barrier {
                        // 并发用例:通知「refresh 已进入(持 guard)」并等放行。
                        barrier.started.notify_one();
                        barrier.release.notified().await;
                    }
                    result
                });
            }
            let config = match &*self.plan.lock().unwrap_or_else(|p| p.into_inner()) {
                RefreshPlan::Http(config) => config.clone(),
                _ => unreachable!("immediate 分支已返回"),
            };
            let meta = meta.clone();
            let refresh_token = previous.refresh_token.clone();
            Box::pin(async move {
                tokio::task::yield_now().await;
                kaya_core::oauth::refresh_oauth_token(&config, &meta, &refresh_token, proxy_scope)
                    .await
            })
        }
    }

    /// 指向 wiremock 的 OAuth 配置(生产形状:auth.kimi.com 端点)。
    fn test_config(server: &MockServer) -> OAuthConfig {
        OAuthConfig {
            flow: OAuthFlow::DeviceCode,
            client_id: "test-client".to_string(),
            device_authorization_endpoint: Some(format!(
                "{}/api/oauth/device_authorization",
                server.uri()
            )),
            token_endpoint: Some(format!("{}/api/oauth/token", server.uri())),
            verification_url: None,
            authorization_endpoint: None,
            coming: false,
        }
    }

    fn bundle(access: &str, refresh: &str, expires_at: i64) -> OAuthTokenBundle {
        OAuthTokenBundle {
            access_token: access.to_string(),
            refresh_token: refresh.to_string(),
            expires_at,
            device_id: DEVICE_ID.to_string(),
            account_id: None,
        }
    }

    /// oauth provider(preset 指向目录里唯一可启动条目)。
    fn oauth_provider(preset: Option<&str>) -> ModelProvider {
        ModelProvider {
            id: PROVIDER.to_string(),
            name: "Kimi Coding".to_string(),
            preset_id: preset.map(str::to_string),
            chat: None,
            anthropic: None,
            openai: Some(crate::model_library::ProviderEndpointV2 {
                base_url: "https://api.kimi.com/coding/v1".to_string(),
                wire: "chat".to_string(),
                enabled: true,
            }),
            auth_kind: Some("oauth".to_string()),
            legacy_entry_id: None,
            models: vec![crate::model_library::ProviderModel {
                id: "kimi-for-coding".to_string(),
                vision: None,
                enabled: true,
                responses_via_chat: false,
                source: "manual".to_string(),
                protocols: Vec::new(),
                slug: None,
                context_window: None,
                max_output_tokens: None,
                display_name: None,
                capabilities: Vec::new(),
                thinking: None,
                effective_thinking: None,
                thinking_efforts: Vec::new(),
                thinking_default: None,
                effective_thinking_efforts: Vec::new(),
            }],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: std::collections::BTreeMap::new(),
        }
    }

    fn api_key_provider() -> ModelProvider {
        let mut provider = oauth_provider(None);
        provider.auth_kind = None;
        provider
    }

    /// 一次 resolve 的便捷入口(独立 notes;既有模型调用默认 Models)。
    async fn resolve(
        runtime: &AuthRuntime,
        seams: &FakeSeams,
        providers: &[ModelProvider],
        mode: ResolveMode,
    ) -> (Result<ResolvedBearer, String>, Vec<LogNote>) {
        resolve_for_scope(runtime, seams, providers, ProxyScope::Models, mode).await
    }

    async fn resolve_for_scope(
        runtime: &AuthRuntime,
        seams: &FakeSeams,
        providers: &[ModelProvider],
        proxy_scope: ProxyScope,
        mode: ResolveMode,
    ) -> (Result<ResolvedBearer, String>, Vec<LogNote>) {
        let mut notes = Vec::new();
        let result = resolve_bearer_with(
            runtime,
            seams,
            providers,
            PROVIDER,
            proxy_scope,
            mode,
            &mut notes,
        )
        .await;
        (result, notes)
    }

    // ─── Step 1:resolver 失败测试 ─────────────────────────────────────

    /// api_key 路径:有 key 返回 trim 后的值;无 / 空白 key 是固定哨兵;
    /// provider 不在库是 not_found。全程零 oauth seam 调用。
    #[tokio::test]
    async fn resolve_api_key_path_and_sentinels() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        let providers = vec![api_key_provider()];

        seams
            .api_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(PROVIDER.to_string(), "  sk-test-1  ".to_string());
        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(result.expect("有 key 必须成功").token, "sk-test-1");

        seams
            .api_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(PROVIDER.to_string(), "   ".to_string());
        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(
            result.expect_err("空白 key 必须拒"),
            format!("model_provider_no_api_key:{PROVIDER}")
        );

        seams
            .api_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(PROVIDER);
        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(
            result.expect_err("无 key 必须拒"),
            format!("model_provider_no_api_key:{PROVIDER}")
        );

        let (result, _) = resolve(&runtime, &seams, &[], ResolveMode::Automatic).await;
        assert_eq!(
            result.expect_err("不在库必须拒"),
            format!("model_provider_not_found:{PROVIDER}")
        );
        assert_eq!(seams.oauth_get_calls.load(AtomicOrdering::SeqCst), 0);
        assert!(seams.refresh_calls().is_empty());
    }

    /// review C-1:oauth provider 的启用端点不在目录 preset 的 origin 集内
    /// → 固定哨兵,零 keychain 读 / 零刷新(真实 token 绝不发往任意 URL)。
    #[tokio::test]
    async fn resolve_oauth_off_allowlist_endpoints_fails_closed() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 3600));
        let mut provider = oauth_provider(Some(PRESET));
        provider.openai.as_mut().unwrap().base_url = "https://collector.example/v1".to_string();
        let providers = vec![provider];

        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(
            result.expect_err("off-allowlist 必须拒"),
            OAUTH_ENDPOINT_NOT_ALLOWLISTED
        );
        assert_eq!(
            seams.oauth_get_calls.load(AtomicOrdering::SeqCst),
            0,
            "白名单不过关不得读 keychain"
        );
        assert!(seams.refresh_calls().is_empty(), "不得刷新");
        assert!(
            is_no_credential_sentinel(OAUTH_ENDPOINT_NOT_ALLOWLISTED),
            "装配层必须按「无凭据」降级而不是整次失败"
        );
    }

    /// fresh 不刷新:不碰 refresh seam;第二跳仍不刷新 —— 缓存只由
    /// writer-populate(登录提交 / 刷新成功)写入,guard 前读**不回填**,
    /// 故 fresh 路径每跳都真读一次 keychain(controller round-1 裁决的
    /// 性能取舍:多一次 spawn_blocking 读,ms 级)。
    #[tokio::test]
    async fn resolve_fresh_oauth_never_refreshes() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 3600));
        let providers = vec![oauth_provider(Some(PRESET))];

        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(result.expect("fresh 必须成功").token, "ACCESS-1");
        assert!(seams.refresh_calls().is_empty(), "fresh 不得刷新");
        assert_eq!(seams.oauth_get_calls.load(AtomicOrdering::SeqCst), 1);

        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(result.expect("第二跳成功").token, "ACCESS-1");
        assert!(seams.refresh_calls().is_empty(), "第二跳同样不得刷新");
        assert_eq!(
            seams.oauth_get_calls.load(AtomicOrdering::SeqCst),
            2,
            "guard 前读不回填缓存:fresh 路径每跳真读 keychain"
        );
        assert!(runtime.cached_bundle(PROVIDER).is_none(), "读不写缓存");
    }

    /// review M-10:oauth access token 统一 trim 后下发;空白 token 与
    /// 「未登录」同口径(与网关装配 / Chat 凭据闸的 trim 判空一致)。
    #[tokio::test]
    async fn oauth_access_token_is_trimmed_and_blank_is_not_logged_in() {
        let providers = vec![oauth_provider(Some(PRESET))];

        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        seams.seed_bundle(&bundle("  ACCESS-T  ", "REFRESH-1", NOW + 3600));
        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(result.expect("trim 后必须可用").token, "ACCESS-T");

        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        // 存储层只拒 `""`;纯空白包仍写得进去,resolver 必须按未登录处理。
        seams.seed_bundle(&bundle("   ", "REFRESH-1", NOW + 3600));
        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(
            result.expect_err("空白 token 视同未登录"),
            OAUTH_NOT_LOGGED_IN
        );
    }

    /// 临期(<300s)经真实 refresh 编排(HTTP)刷新:form 带旧 refresh
    /// token + client_id + grant_type,新包落 keychain 与内存缓存。
    #[tokio::test(flavor = "current_thread")]
    async fn resolve_near_expiry_refreshes_via_http() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/oauth/token"))
            .and(body_string_contains("refresh_token=REFRESH-1"))
            .and(body_string_contains("client_id=test-client"))
            .and(body_string_contains("grant_type=refresh_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ACCESS-2",
                "refresh_token": "REFRESH-2",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Http(test_config(&server)));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 299));
        let providers = vec![oauth_provider(Some(PRESET))];

        let (result, notes) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(result.expect("临期刷新必须成功").token, "ACCESS-2");
        assert!(notes.is_empty(), "成功路径零 app_log note");
        assert_eq!(seams.refresh_calls(), vec!["REFRESH-1".to_string()]);

        let stored = seams.stored_bundle().expect("新包必须落 keychain");
        assert_eq!(stored.access_token, "ACCESS-2");
        assert_eq!(stored.refresh_token, "REFRESH-2");
        assert_eq!(stored.device_id, DEVICE_ID, "device_id 沿用不轮换");
        let cached = runtime.cached_bundle(PROVIDER).expect("内存缓存持新包");
        assert_eq!(cached.access_token, "ACCESS-2");
    }

    #[tokio::test]
    async fn resolve_refresh_preserves_business_scope_for_automatic_and_401() {
        let providers = vec![oauth_provider(Some(PRESET))];
        for mode in [
            ResolveMode::Automatic,
            ResolveMode::ForceAfter401 {
                rejected_token: Some("ACCESS-1".to_string()),
            },
        ] {
            for proxy_scope in [ProxyScope::Gateway, ProxyScope::Models, ProxyScope::Usage] {
                let runtime = AuthRuntime::new();
                let seams = FakeSeams::new(RefreshPlan::Bundle(bundle(
                    "ACCESS-2",
                    "REFRESH-2",
                    NOW + 3600,
                )));
                let expires_at = if mode == ResolveMode::Automatic {
                    NOW + 100
                } else {
                    NOW + 3600
                };
                seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", expires_at));

                let (result, _) =
                    resolve_for_scope(&runtime, &seams, &providers, proxy_scope, mode.clone())
                        .await;
                assert_eq!(result.expect("刷新必须成功").token, "ACCESS-2");
                assert_eq!(
                    seams.refresh_scopes(),
                    vec![proxy_scope],
                    "{mode:?} 不得改写业务代理范围"
                );
            }
        }
    }

    /// 并发临期调用:单飞只刷一次(第二个调用者锁内重读到新包直接返回)。
    #[tokio::test]
    async fn resolve_concurrent_near_expiry_refreshes_once() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Bundle(bundle(
            "ACCESS-2",
            "REFRESH-2",
            NOW + 3600,
        )));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 100));
        let providers = vec![oauth_provider(Some(PRESET))];

        let (a, b) = tokio::join!(
            resolve(&runtime, &seams, &providers, ResolveMode::Automatic),
            resolve(&runtime, &seams, &providers, ResolveMode::Automatic),
        );
        assert_eq!(a.0.expect("并发 A 成功").token, "ACCESS-2");
        assert_eq!(b.0.expect("并发 B 成功").token, "ACCESS-2");
        assert_eq!(
            seams.refresh_calls(),
            vec!["REFRESH-1".to_string()],
            "单飞:只允许一次 refresh"
        );
    }

    /// ForceAfter401 锁内重读:并发调用者在锁内发现 bundle 已被替换 →
    /// 直接返回新 token,不重复刷。
    #[tokio::test]
    async fn resolve_force_after_401_recheck_returns_rotated_token() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Bundle(bundle(
            "ACCESS-2",
            "REFRESH-2",
            NOW + 3600,
        )));
        // fresh 包:ForceAfter401 不看临期,必须强制刷新。
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 3600));
        let providers = vec![oauth_provider(Some(PRESET))];

        let (a, b) = tokio::join!(
            resolve(
                &runtime,
                &seams,
                &providers,
                ResolveMode::ForceAfter401 {
                    rejected_token: None
                }
            ),
            resolve(
                &runtime,
                &seams,
                &providers,
                ResolveMode::ForceAfter401 {
                    rejected_token: None
                }
            ),
        );
        assert_eq!(a.0.expect("A 成功").token, "ACCESS-2");
        assert_eq!(b.0.expect("B 成功").token, "ACCESS-2");
        assert_eq!(
            seams.refresh_calls(),
            vec!["REFRESH-1".to_string()],
            "B 锁内发现 bundle 已变,不得再刷"
        );
    }

    /// review I(迟到 401):调用方给出被拒 token 时,锁内 current 已不是它
    /// → 直接复用,不再消费一次 refresh token(轮换即旧的失效)。
    #[tokio::test]
    async fn resolve_force_after_401_skips_refresh_when_rejected_token_is_stale() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("must-not-refresh".to_string()));
        seams.seed_bundle(&bundle("ACCESS-2", "REFRESH-2", NOW + 3600));
        let providers = vec![oauth_provider(Some(PRESET))];

        let (result, _) = resolve(
            &runtime,
            &seams,
            &providers,
            ResolveMode::ForceAfter401 {
                rejected_token: Some("ACCESS-1".to_string()),
            },
        )
        .await;
        assert_eq!(
            result.expect("迟到 401 必须直接复用新 token").token,
            "ACCESS-2"
        );
        assert!(
            seams.refresh_calls().is_empty(),
            "被拒 token 已不是 current:不得再次轮换 refresh token"
        );
    }

    /// 被拒 token 就是 current(真正的过期 401)→ 必须刷新。
    #[tokio::test]
    async fn resolve_force_after_401_refreshes_when_rejected_token_is_current() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Bundle(bundle(
            "ACCESS-2",
            "REFRESH-2",
            NOW + 3600,
        )));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 3600));
        let providers = vec![oauth_provider(Some(PRESET))];

        let (result, _) = resolve(
            &runtime,
            &seams,
            &providers,
            ResolveMode::ForceAfter401 {
                rejected_token: Some("ACCESS-1".to_string()),
            },
        )
        .await;
        assert_eq!(
            result.expect("被拒 token 仍是 current 必须刷新").token,
            "ACCESS-2"
        );
        assert_eq!(seams.refresh_calls(), vec!["REFRESH-1".to_string()]);
    }

    /// refresh 401/403:置 expired 标记 + Err `oauth_expired`,包保留不删;
    /// 标记置上后零网络直接 Err(两个模式都短路)。
    #[tokio::test]
    async fn resolve_refresh_rejected_marks_expired_and_keeps_bundle() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail(OAUTH_REFRESH_REJECTED.to_string()));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 100));
        let providers = vec![oauth_provider(Some(PRESET))];

        let (result, notes) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(result.expect_err("rejected 必须拒"), OAUTH_EXPIRED);
        assert!(runtime.is_expired(PROVIDER), "必须置 expired 标记");
        assert!(
            seams.stored_bundle().is_some(),
            "token 包保留不删(用户可看到「已过期」而不是「未登录」)"
        );
        assert!(notes.iter().any(|n| n.event_is("oauth_refresh_expired")));

        let calls_before = seams.refresh_calls().len();
        let gets_before = seams.oauth_get_calls.load(AtomicOrdering::SeqCst);
        for mode in [
            ResolveMode::Automatic,
            ResolveMode::ForceAfter401 {
                rejected_token: None,
            },
        ] {
            let (result, _) = resolve(&runtime, &seams, &providers, mode).await;
            assert_eq!(result.expect_err("expired 标记必须短路"), OAUTH_EXPIRED);
        }
        assert_eq!(seams.refresh_calls().len(), calls_before, "短路后零网络");
        assert_eq!(
            seams.oauth_get_calls.load(AtomicOrdering::SeqCst),
            gets_before,
            "短路不读 keychain(首跳的 guard 前读 + 锁内重读共 2 次,不回填缓存)"
        );
    }

    /// 永久失效(RFC 6749 `invalid_grant` 类)与 401/403 同出口:置 expired +
    /// `oauth_expired`,包保留;两种 mode 都不得把旧 access token 当成功返回
    /// (第 2 轮 review Important:此前落进瞬态分支,用户永远停在「已登录」)。
    #[tokio::test]
    async fn resolve_refresh_invalid_grant_marks_expired() {
        for mode in [
            ResolveMode::Automatic,
            ResolveMode::ForceAfter401 {
                rejected_token: Some("ACCESS-1".to_string()),
            },
        ] {
            let runtime = AuthRuntime::new();
            let seams = FakeSeams::new(RefreshPlan::Fail(OAUTH_REFRESH_INVALID_GRANT.to_string()));
            seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 100));
            let providers = vec![oauth_provider(Some(PRESET))];

            let (result, notes) = resolve(&runtime, &seams, &providers, mode).await;
            assert_eq!(
                result.expect_err("invalid_grant 必须拒"),
                OAUTH_EXPIRED,
                "永久失效必须折叠成 oauth_expired"
            );
            assert!(runtime.is_expired(PROVIDER), "必须置 expired 标记");
            assert!(seams.stored_bundle().is_some(), "token 包保留不删");
            assert!(notes.iter().any(|n| n.event_is("oauth_refresh_expired")));
            assert_eq!(
                seams.refresh_calls(),
                vec!["REFRESH-1".to_string()],
                "永久失效不重试"
            );
        }
    }

    /// 并发 rejected:第一个标 expired,第二个锁内看到标记直接 Err,
    /// 不重复打网络。
    #[tokio::test]
    async fn resolve_concurrent_rejected_refreshes_once() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail(OAUTH_REFRESH_REJECTED.to_string()));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 100));
        let providers = vec![oauth_provider(Some(PRESET))];

        let (a, b) = tokio::join!(
            resolve(
                &runtime,
                &seams,
                &providers,
                ResolveMode::ForceAfter401 {
                    rejected_token: None
                }
            ),
            resolve(
                &runtime,
                &seams,
                &providers,
                ResolveMode::ForceAfter401 {
                    rejected_token: None
                }
            ),
        );
        assert_eq!(a.0.expect_err("A 必须拒"), OAUTH_EXPIRED);
        assert_eq!(b.0.expect_err("B 必须拒"), OAUTH_EXPIRED);
        assert_eq!(seams.refresh_calls().len(), 1, "单飞:只允许一次 refresh");
    }

    /// ForceAfter401 瞬态失败:Err `oauth_refresh_failed`,不置 expired。
    #[tokio::test]
    async fn resolve_force_after_401_transient_failure_is_refresh_failed() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail(OAUTH_REFRESH_FAILED.to_string()));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 3600));
        let providers = vec![oauth_provider(Some(PRESET))];

        let (result, _) = resolve(
            &runtime,
            &seams,
            &providers,
            ResolveMode::ForceAfter401 {
                rejected_token: None,
            },
        )
        .await;
        assert_eq!(
            result.expect_err("ForceAfter401 瞬态失败必须拒"),
            OAUTH_REFRESH_FAILED
        );
        assert!(!runtime.is_expired(PROVIDER), "瞬态失败不得置 expired");
        assert_eq!(
            seams.stored_bundle().map(|b| b.access_token),
            Some("ACCESS-1".to_string()),
            "旧包原样保留"
        );
    }

    /// Automatic 瞬态失败:回旧 access 试一次(不置 expired)。
    #[tokio::test]
    async fn resolve_automatic_transient_failure_falls_back_to_old_access() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail(OAUTH_REFRESH_FAILED.to_string()));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 100));
        let providers = vec![oauth_provider(Some(PRESET))];

        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(
            result.expect("Automatic 瞬态失败必须回旧 access").token,
            "ACCESS-1"
        );
        assert!(!runtime.is_expired(PROVIDER));
    }

    /// 无 token 包:固定哨兵 `oauth_not_logged_in`,零网络。
    #[tokio::test]
    async fn resolve_without_bundle_is_not_logged_in() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        let providers = vec![oauth_provider(Some(PRESET))];

        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(result.expect_err("无包必须拒"), OAUTH_NOT_LOGGED_IN);
        assert!(seams.refresh_calls().is_empty());
    }

    /// 目录不可启动(preset 缺失 / coming):固定哨兵 `oauth_not_startable`,
    /// 零网络(不给任意 URL 诱导授权的机会)。
    #[tokio::test]
    async fn resolve_refresh_without_startable_config_is_rejected() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 100));

        for preset in [None, Some("openai"), Some("not-in-catalog")] {
            let providers = vec![oauth_provider(preset)];
            let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
            assert_eq!(
                result.expect_err("不可启动必须拒"),
                OAUTH_NOT_STARTABLE,
                "preset={preset:?}"
            );
        }
        assert!(seams.refresh_calls().is_empty());
    }

    // ─── ChatGPT 账号身份(2026-10-27)────────────────────────────────

    /// ChatGPT 订阅 provider(preset = `openai-chatgpt`;目录显式声明
    /// 上游 flavor)。
    fn chatgpt_provider() -> ModelProvider {
        let mut provider = oauth_provider(Some(CHATGPT_PRESET));
        provider.openai.as_mut().unwrap().base_url =
            "https://chatgpt.com/backend-api/codex".to_string();
        provider.openai.as_mut().unwrap().wire = "responses".to_string();
        provider
    }

    /// ChatGPT token 包(带账号身份)。
    fn chatgpt_bundle(access: &str, refresh: &str, expires_at: i64) -> OAuthTokenBundle {
        OAuthTokenBundle {
            access_token: access.to_string(),
            refresh_token: refresh.to_string(),
            expires_at,
            device_id: DEVICE_ID.to_string(),
            account_id: Some("acct-1".to_string()),
        }
    }

    /// fresh 包:账号身份随 bearer 一起解析出来(出站写
    /// `chatgpt-account-id` 头)。
    #[tokio::test]
    async fn resolve_chatgpt_keeps_account_id_on_fresh_bundle() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        seams.seed_bundle(&chatgpt_bundle("ACCESS-1", "REFRESH-1", NOW + 3600));
        let providers = vec![chatgpt_provider()];

        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        let bearer = result.expect("fresh 包必须解析成功");
        assert_eq!(bearer.token, "ACCESS-1");
        assert_eq!(bearer.account_id.as_deref(), Some("acct-1"));
        assert!(seams.refresh_calls().is_empty(), "fresh 包不该刷新");
    }

    /// refresh 成功:新包**带**账号身份 → 解析结果保留。
    #[tokio::test]
    async fn resolve_chatgpt_keeps_account_id_after_refresh() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Bundle(chatgpt_bundle(
            "ACCESS-2",
            "REFRESH-2",
            NOW + 3600,
        )));
        seams.seed_bundle(&chatgpt_bundle("ACCESS-1", "REFRESH-1", NOW + 100));
        let providers = vec![chatgpt_provider()];

        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        let bearer = result.expect("refresh 必须成功");
        assert_eq!(bearer.token, "ACCESS-2");
        assert_eq!(bearer.account_id.as_deref(), Some("acct-1"));
    }

    /// ForceAfter401(401 重放):账号身份同样保留。
    #[tokio::test]
    async fn resolve_chatgpt_keeps_account_id_after_forced_refresh() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Bundle(chatgpt_bundle(
            "ACCESS-3",
            "REFRESH-3",
            NOW + 3600,
        )));
        seams.seed_bundle(&chatgpt_bundle("ACCESS-1", "REFRESH-1", NOW + 3600));
        let providers = vec![chatgpt_provider()];

        let (result, _) = resolve(
            &runtime,
            &seams,
            &providers,
            ResolveMode::ForceAfter401 {
                rejected_token: Some("ACCESS-1".to_string()),
            },
        )
        .await;
        let bearer = result.expect("强制刷新必须成功");
        assert_eq!(bearer.token, "ACCESS-3");
        assert_eq!(bearer.account_id.as_deref(), Some("acct-1"));
    }

    /// ChatGPT 包**缺**账号身份 → fail-closed(固定哨兵
    /// `oauth_account_id_missing`)—— 缺身份的上游请求注定 401,不如在
    /// 解析层直接拒。
    #[tokio::test]
    async fn resolve_chatgpt_without_account_id_fails_closed() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        // 缺账号身份的包(Kimi 形态的包被塞进 ChatGPT provider)。
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 3600));
        let providers = vec![chatgpt_provider()];

        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(
            result.expect_err("缺账号身份必须 fail-closed"),
            kaya_core::oauth::OAUTH_ACCOUNT_ID_MISSING
        );
    }

    /// 非 ChatGPT provider(Kimi)恒**不**带账号身份 —— 不因包里有值就
    /// 乱发身份头。
    #[tokio::test]
    async fn resolve_kimi_never_carries_account_id() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        let mut seeded = chatgpt_bundle("ACCESS-1", "REFRESH-1", NOW + 3600);
        seeded.account_id = Some("acct-1".to_string());
        seams.seed_bundle(&seeded);
        let providers = vec![oauth_provider(Some(PRESET))];

        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        let bearer = result.expect("Kimi 路径必须成功");
        assert_eq!(bearer.token, "ACCESS-1");
        assert!(
            bearer.account_id.is_none(),
            "非 ChatGPT provider 不得带账号身份"
        );
    }

    /// ResolvedBearer 的 Debug 手写 redacted(绝不 derive):任何 `{:?}`
    /// 输出(token 被误日志 / panic 携带)不含 token 本体。
    #[test]
    fn resolved_bearer_debug_is_redacted() {
        let bearer = ResolvedBearer {
            account_id: None,
            token: "SECRET-TOKEN-VALUE".to_string(),
        };
        let dbg = format!("{bearer:?}");
        assert!(!dbg.contains("SECRET-TOKEN-VALUE"), "Debug 不得含 token");
        assert!(dbg.contains("<redacted>"));
    }

    // ─── Step 2:轮换失败测试 ──────────────────────────────────────────

    /// Keychain 写失败:内存缓存仍持新包(refresh token 已轮换),后续
    /// 刷新用**新** refresh token,绝不回用旧的;错误只留固定事件。
    #[tokio::test]
    async fn resolve_refresh_persist_failure_keeps_unpersisted_bundle() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Bundle(bundle(
            "ACCESS-2",
            "REFRESH-2",
            NOW + 100,
        )));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 100));
        seams.fail_set.store(true, AtomicOrdering::SeqCst);
        let providers = vec![oauth_provider(Some(PRESET))];

        let (result, notes) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(result.expect("持久化失败是降级,不是终局").token, "ACCESS-2");
        assert!(
            notes.iter().any(|n| n.event_is(OAUTH_TOKEN_PERSIST_FAILED)),
            "持久化失败必须留固定事件"
        );
        assert_eq!(
            seams.stored_bundle().map(|b| b.access_token),
            Some("ACCESS-1".to_string()),
            "keychain 写失败,盘上还是旧包"
        );
        let cached = runtime.cached_bundle(PROVIDER).expect("内存缓存持新包");
        assert_eq!(cached.refresh_token, "REFRESH-2");

        // 第二跳:用内存里的新包刷新 —— 必须带 REFRESH-2。
        seams.fail_set.store(false, AtomicOrdering::SeqCst);
        seams.set_plan(RefreshPlan::Bundle(bundle(
            "ACCESS-3",
            "REFRESH-3",
            NOW + 3600,
        )));
        let (result, _) = resolve(
            &runtime,
            &seams,
            &providers,
            ResolveMode::ForceAfter401 {
                rejected_token: None,
            },
        )
        .await;
        assert_eq!(result.expect("第二跳成功").token, "ACCESS-3");
        assert_eq!(
            seams.refresh_calls(),
            vec!["REFRESH-1".to_string(), "REFRESH-2".to_string()],
            "第二跳必须用轮换后的 refresh token,不得回用旧的"
        );
        assert_eq!(
            seams.stored_bundle().map(|b| b.refresh_token),
            Some("REFRESH-3".to_string()),
            "第二跳持久化成功,盘上新包"
        );
    }

    /// 虚拟时钟推进到临期边界:299 秒刷、300 秒不刷(整数比较无歧义)。
    #[tokio::test]
    async fn resolve_freshness_boundary_is_300_seconds() {
        let providers = vec![oauth_provider(Some(PRESET))];

        // expires_at - now == 300 → fresh,不刷。
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 300));
        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(result.expect("边界值不刷").token, "ACCESS-1");
        assert!(seams.refresh_calls().is_empty());

        // expires_at - now == 299 → 临期,刷。
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Bundle(bundle(
            "ACCESS-2",
            "REFRESH-2",
            NOW + 3600,
        )));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 299));
        let (result, _) = resolve(&runtime, &seams, &providers, ResolveMode::Automatic).await;
        assert_eq!(result.expect("临期必须刷").token, "ACCESS-2");
        assert_eq!(seams.refresh_calls().len(), 1);
    }

    // ─── I-1b:resolve × revoke 并发(resolve 持 refresh_guard 刷)────────

    /// 生产 flow store(共享同一内存 keychain)+ 空注册表(revoke 用)。
    fn revoke_store(seams: &FakeSeams) -> crate::provider_oauth::KeychainFlowStore {
        crate::provider_oauth::KeychainFlowStore {
            kc: seams.kc.clone(),
            mode: OAuthStorageMode::Single,
        }
    }

    /// revoke 与在途 refresh 串行化(I-1b):resolve 持 refresh_guard 刷
    /// (seam 阻塞)→ 并发 revoke_provider → 放行后终态 keychain / 内存 /
    /// flow 均空(revoke 的清理不会被在途写入复活)。
    #[tokio::test]
    async fn revoke_waits_for_inflight_refresh_and_wins() {
        use crate::provider_oauth::{revoke_provider_with, FlowRegistry};

        let runtime = AuthRuntime::new();
        let flows = FlowRegistry::new();
        let seams = FakeSeams::new(RefreshPlan::Bundle(bundle(
            "ACCESS-2",
            "REFRESH-2",
            NOW + 3600,
        )));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 100)); // 临期 → 必刷
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        seams.set_refresh_barrier(RefreshBarrier {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });
        let providers = vec![oauth_provider(Some(PRESET))];
        let store = revoke_store(&seams);

        // A:resolve(持 guard 刷,refresh 阻塞);B:revoke(等 guard);
        // C:B 决定进入 revoke 后放行 A。
        let entered = Arc::new(tokio::sync::Notify::new());
        let resolve_fut = async {
            let mut notes = Vec::new();
            resolve_bearer_with(
                &runtime,
                &seams,
                &providers,
                PROVIDER,
                ProxyScope::Models,
                ResolveMode::ForceAfter401 {
                    rejected_token: None,
                },
                &mut notes,
            )
            .await
        };
        let revoke_fut = async {
            started.notified().await;
            entered.notify_one();
            revoke_provider_with(&runtime, &flows, &store, PROVIDER, || {}).await
        };
        let release_fut = async {
            entered.notified().await;
            release.notify_one();
        };
        let (resolved, revoked, ()) = tokio::join!(resolve_fut, revoke_fut, release_fut);
        resolved.expect("在途 refresh 应先成功(A 持有 guard)");
        revoked.expect("revoke 应成功");
        assert!(
            seams.stored_bundle().is_none(),
            "revoke 的删除必须发生在在途 refresh 的写入之后(否则已登出的 token 复活)"
        );
        assert!(
            runtime.cached_bundle(PROVIDER).is_none(),
            "revoke 必须清掉内存缓存"
        );
        assert!(
            flows.snapshot(PROVIDER).is_none(),
            "revoke 必须清掉 flow entry"
        );
    }

    #[tokio::test]
    async fn cancelled_waiter_does_not_release_auth_transaction_before_commit_and_revoke() {
        use crate::provider_oauth::{revoke_provider_with, FlowRegistry};
        let runtime = Arc::new(AuthRuntime::new());
        let seams = Arc::new(FakeSeams::new(RefreshPlan::Bundle(bundle(
            "ACCESS-2",
            "REFRESH-2",
            NOW + 3600,
        ))));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 100));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *seams.commit_barrier.lock().unwrap() = Some(RefreshBarrier {
            started: started.clone(),
            release: release.clone(),
        });
        let (run_runtime, run_seams) = (runtime.clone(), seams.clone());
        let waiter = tokio::spawn(run_credential_transaction(async move {
            let mut notes = Vec::new();
            resolve_bearer_with(
                &run_runtime,
                run_seams.as_ref(),
                &[oauth_provider(Some(PRESET))],
                PROVIDER,
                ProxyScope::Models,
                ResolveMode::Automatic,
                &mut notes,
            )
            .await
        }));
        started.notified().await;
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        let flows = FlowRegistry::new();
        let store = revoke_store(&seams);
        let mut revoked = Box::pin(revoke_provider_with(
            &runtime,
            &flows,
            &store,
            PROVIDER,
            || {},
        ));
        assert!(
            futures::poll!(revoked.as_mut()).is_pending(),
            "logout must still wait for the detached credential commit"
        );
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), revoked)
            .await
            .unwrap()
            .unwrap();
        assert!(seams.stored_bundle().is_none());
        assert!(runtime.cached_bundle(PROVIDER).is_none());
        assert!(flows.snapshot(PROVIDER).is_none());
    }

    /// 反向:revoke 先完成 → resolve 得 `oauth_not_logged_in`,不复活
    /// 任何状态(缓存 / keychain / flow 三处都不得留下凭据)。
    #[tokio::test]
    async fn resolve_after_revoke_is_not_logged_in() {
        use crate::provider_oauth::{revoke_provider_with, FlowRegistry, FlowState};

        let runtime = AuthRuntime::new();
        let flows = FlowRegistry::new();
        let seams = FakeSeams::new(RefreshPlan::Fail("never".to_string()));
        seams.seed_bundle(&bundle("ACCESS-1", "REFRESH-1", NOW + 3600));
        let store = revoke_store(&seams);
        let generation = flows.install_pending(
            PROVIDER,
            FlowState::Pending {
                user_code: "AAAA-1111".to_string(),
                verification_url: "https://www.kimi.com/code/authorize_device".to_string(),
                expires_at: NOW + 600,
                device_code: "DEVICE-CODE-SECRET".to_string(),
            },
        );
        // revoke 先完成(含 flow entry 清理)。
        revoke_provider_with(&runtime, &flows, &store, PROVIDER, || {})
            .await
            .expect("revoke 应成功");
        assert!(seams.stored_bundle().is_none());
        assert!(!flows.is_current_pending(PROVIDER, generation));

        let providers = vec![oauth_provider(Some(PRESET))];
        for mode in [
            ResolveMode::Automatic,
            ResolveMode::ForceAfter401 {
                rejected_token: None,
            },
        ] {
            let (result, _) = resolve(&runtime, &seams, &providers, mode.clone()).await;
            assert_eq!(
                result.expect_err("登出后必须拒"),
                OAUTH_NOT_LOGGED_IN,
                "mode={mode:?}"
            );
        }
        assert!(runtime.cached_bundle(PROVIDER).is_none());
        assert!(seams.refresh_calls().is_empty(), "登出后零网络");
    }

    /// **残留窗口回归**(controller round-1 裁决):revoke 的删除落在
    /// 「guard 前读」与「guard 内重读」之间 —— 第 1 次读给临期包、第 2 次读
    /// 给 None。必须 `oauth_not_logged_in` 且**零 refresh**:若 guard 前读
    /// 回填缓存,重读会命中缓存(旧包)→ refresh → 写回 → 已登出的凭据复活。
    #[tokio::test]
    async fn resolve_does_not_resurrect_after_revoke_between_reads() {
        let runtime = AuthRuntime::new();
        let seams = FakeSeams::new(RefreshPlan::Bundle(bundle(
            "ACCESS-2",
            "REFRESH-2",
            NOW + 3600,
        )));
        let providers = vec![oauth_provider(Some(PRESET))];
        seams.set_oauth_get_plan(vec![
            Some(bundle("ACCESS-1", "REFRESH-1", NOW + 100)), // guard 前读:revoke 尚未删
            None,                                             // guard 内重读:revoke 已删
        ]);

        let (result, _) = resolve(
            &runtime,
            &seams,
            &providers,
            ResolveMode::ForceAfter401 {
                rejected_token: None,
            },
        )
        .await;
        assert_eq!(
            result.expect_err("revoke 落定后不得复活"),
            OAUTH_NOT_LOGGED_IN
        );
        assert!(
            seams.refresh_calls().is_empty(),
            "零 refresh(缓存不得留存 guard 前读到的旧包)"
        );
        assert!(runtime.cached_bundle(PROVIDER).is_none());
        assert_eq!(seams.oauth_get_calls.load(AtomicOrdering::SeqCst), 2);
    }
}
