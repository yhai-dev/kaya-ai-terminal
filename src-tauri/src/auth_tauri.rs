//! Round-137 (kaya 登录/订阅接入): 系统浏览器 OAuth + OS scheme 唤起。
//!
//! 流程:
//! 1. frontend 调 `auth_start_wechat` → tauri-plugin-opener 弹系统浏览器
//!    打开账号服务端 `/auth/wechat/redirect`(微信扫码)
//! 2. 扫码完成 → 账号服务端 → https bridge 页(官网托管)
//!    → 浏览器跳 `kaya://auth/wechat-callback#token=...` → OS 唤起 kaya
//! 3. `register_deep_link_handler` parse fragment(不可信)→ 先 `/auth/refresh`
//!    验证 + rotate → 新 token 写 keychain → snapshot 生效 → emit `auth:logged-in`
//!
//! 详见 `docs/superpowers/specs/2026-07-30-kaya-yunhou-oauth-integration-design.md`

use crate::auth_deep_link::{
    is_billing_callback_url, is_github_callback_url, is_google_callback_url,
    is_wechat_callback_url, parse_oauth_fragment, redact_deep_link_for_log, FragmentOutcome,
};
use crate::auth_refresh::RefreshError;
#[cfg(any(not(feature = "mock-auth"), feature = "isolated-test"))]
use crate::auth_refresh::{
    classify_refresh_http_status, map_refresh_data_to_snapshot, RefreshEnvelope,
};
use crate::auth_region::{
    app_id, desktop_scheme, normalize_auth_provider, staging_oauth_bridge_configured, users_base,
    website_base, Region,
};
use crate::auth_state::{EntitlementSnapshot, Plan, Status};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use tauri::async_runtime::Mutex as AsyncMutex;
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tauri_plugin_opener::OpenerExt;
use tokio::sync::RwLock;

// keychain service 与 staging/region 共用**同一信号**(review 修复 + intl):
// 现在统一放在 `auth_region::keychain_service(region, staging)`,cn 值逐字
// 保留(`com.kaya.auth` / `com.kaya.dev.auth`),intl 用 `com.kaya.intl.auth`
// / `com.kaya.intl.dev.auth`。dev/staging/prod/cn/intl 隔离行为不变。
// secret_tauri.rs 复用同一 namespace。
//
// 2026-10-21 统一条目:登录令牌(refresh_token / access_token 两个
// account 名)的存储与清理全部收敛进 secret_tauri(Unified = vault 字段,
// Legacy = variant service 单条目),本模块不再直接碰 keyring。

/// Process-global auth state. lifecycle:
/// - `new()`: 启动时 empty
/// - `auth_complete_callback` / deep-link handler: 写入 snapshot + tokens
/// - `auth_logout` / refresh 401: 清空
/// - 1h 后台 task: 刷新 last_verified 和 snapshot(含 rotation 写回)
pub struct AuthState {
    pub snapshot: Arc<RwLock<Option<EntitlementSnapshot>>>,
    coordination_revoke: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    remote_revoke: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    codex_revoke: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    pub last_verified: Arc<RwLock<Option<chrono::DateTime<chrono::Utc>>>>,
    /// op 序列化锁(Task 7 quality review):logout / boot / background / 手动
    /// check / paste-callback / deep-link 的「fetch + 写回/清理」临界区全部
    /// 互斥,关闭三类并发 bug —— ① logout 与 in-flight refresh 的僵尸重登录
    /// (refresh 的 apply 晚于 logout 的 clear_tokens,把新 token 写回);
    /// ② compare 与 clear 之间的插入窗口;③ 手动 check 与 background tick
    /// 双发 /auth/refresh(严格 rotate 服务端下第二个请求 401 可能触发
    /// family revoke)。获取点在外层,apply_* helper 内部不拿锁(防嵌套死锁)。
    /// 锁序恒定:op_lock → snapshot/last_verified,无反向路径。
    pub op_lock: AsyncMutex<()>,
    /// staging 开关 —— `auth_start_wechat` 按 args 写入,boot/background
    /// refresh 读出。默认值:`AuthState::new(cfg!(debug_assertions))` 给
    /// unit test 用;真实 setup 闭包里覆盖成
    /// `auth_region::staging_from_identifier(identifier)`
    /// (round-137 review-6:dev .app → staging,prod .app → prod;
    /// code-review round:intl 线同样覆盖,见 auth_region.rs)。
    pub staging: AtomicBool,
    /// region 开关(cn | intl):boot 时由 bundle identifier 一次性写入,
    /// 任何 command 不得覆盖(与 staging 不同,staging 会被 auth_start_* 覆写)。
    /// 0=Cn,1=Intl(见 auth_region::Region::as_u8)。
    pub region: AtomicU8,
    /// boot 刷新链是否已到终态(round-5 review 修复,pull 式落定信号):
    /// `refresh_with_backoff` 在 `refresh_once` 返回 true(成功 / NoEntry /
    /// 401 / Fatal,皆为「不再重试」的终态)时置 true;网络错误退避重试
    /// 期间保持 false(与「断网时 ChatAuthGate 保持占位」的已声明取舍
    /// 一致,见 ChatAuthGate.tsx)。Tauri 事件无 replay:真未登录时 boot
    /// NoEntry 秒级完成(2026-10-06 起先经 NO_ENTRY_CONFIRM_DELAYS_MS
    /// 短延迟重读确认,防 updater 替换后 Gatekeeper 评估窗口的瞬时 miss
    /// 误登出),`auth:logged-out` 几乎必然早于前端
    /// subscribeAuthEvents 注册而丢失,前端 init() 的 resolve-null 又
    /// 刻意不置 settled —— `auth_get_snapshot` 在 snapshot=None 且本
    /// 标志为 true 时重发一次 logged-out(幂等),让真未登录用户冷启动
    /// 后 ChatAuthGate 落定到登录按钮,不再挂最长 1h 的占位。
    pub boot_refresh_done: AtomicBool,
    /// CSRF 缓解(spec §8):`auth_start_wechat` 写入当前时刻,deep-link
    /// handler 取出(take)并检查 TTL;外部跳转(无 pending 或已过期)时
    /// 额外 emit `auth:login-external` 警告事件。
    /// review 修复:带 10min TTL(`PENDING_LOGIN_TTL_SECS`)——用户点了登录
    /// 但放弃扫码后,标记若永久有效,攻击者之后诱导的恶意 deep link 会被
    /// 误判为 kaya 主动发起,警告失效。
    pub pending_login_since: parking_lot::Mutex<Option<std::time::Instant>>,
    /// CSRF / provider 关联:记录 `auth_start_*` 发起登录的时刻与 provider
    /// (`"wechat"` / `"github"` / `"google"`),以及用于 paste-token 兜底的
    /// provider 提示(同样遵循 `PENDING_LOGIN_TTL_SECS`)。
    pub pending_login_provider: parking_lot::Mutex<Option<(std::time::Instant, &'static str)>>,
    /// Intl 持久化的最近登录 provider(`"github"` / `"google"`),由
    /// `auth-provider.json` 在 boot 加载并在成功登录/识别后写入、登出或
    /// 会话清理时删除。CN 始终使用 `"wechat"`。
    pub persisted_provider: parking_lot::Mutex<Option<String>>,
    /// deep-link dedup(spec §11.2):同一 fragment 60s 内只处理一次
    /// (dev mode secondary instance 会双触发)。
    /// review 修复:单槽改小表(上限 `FRAGMENT_DEDUP_MAX_ENTRIES`),防
    /// A-B-A 交替绕过;容量封顶防外部垃圾 fragment 撑内存。
    pub recent_fragments: parking_lot::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    /// 已消费 fragment 指纹的持久化表(review 修复,60s 内存窗口之外的
    /// 第二道去重):浏览器恢复残留的 wechat-callback 标签页会重放已
    /// rotate 的死 token,触发服务端 RevokeFamilyByUserApp 把整个 family
    /// 踢下线。这里存 fragment 的 SHA-256 指纹 + 消费时间(7 天 TTL,
    /// 上限 `PERSISTED_FRAGMENT_MAX_ENTRIES` 条),启动时从 app data
    /// 目录加载(见 lib.rs setup 闭包最开头的
    /// `load_consumed_fragments_into_state`),命中即拒处理。
    /// 只存指纹不落原文(fragment 含 token,脱敏原则同
    /// `redact_deep_link_for_log`)。
    pub consumed_fragments: parking_lot::Mutex<Vec<ConsumedFragment>>,
    /// billing callback 节流(review 修复):`kaya://billing/callback`
    /// 任何网页都能唤起,不节流会被反复触发造成 rotate churn(严格
    /// rotation 端点,高频调用有 family revoke 风险)。窗口
    /// (`BILLING_CALLBACK_THROTTLE_SECS`)内只放行一次完整刷新,
    /// 与 wechat fragment dedup 同一思路。
    pub last_billing_refresh: parking_lot::Mutex<Option<std::time::Instant>>,
    /// 进程启动时刻(round-3 review 修复):`upgrade_baseline_snapshot` 的
    /// 「fresh 快照按 None 基线」规则只在 boot 上下文(uptime 小于
    /// `BOOT_BASELINE_UPTIME_SECS`)启用 —— 长驻进程里该规则会让伪造的
    /// billing 唤起弹出假「支付成功」toast(见该常量注释)。在
    /// `AuthState::new`(lib.rs builder `.manage()`)时落时间戳,等同
    /// 进程启动;不用 lazy static —— 首次访问才初始化会把 uptime 重置
    /// 为 0,长驻进程的首次 billing 唤起反而落回 boot 窗口。
    pub boot_at: std::time::Instant,
    /// round-138:内置 chat 的 access_token 短 TTL 缓存
    /// `(获取时刻, access_token)`。JWT TTL 15min,缓存 10min 留 5min
    /// 余量 —— 高频对话(每分钟多条)不再每轮都打 `/auth/refresh`、
    /// rotate、两次 keychain 写;刷新频率从每轮一次降到每 10min 一次
    /// (与 background tick 同量级)。缓存只存内存,进程重启即失效
    /// (下次 refresh 重新获取)。元组第 3/4 项是获取时的 region / staging
    /// 环境 —— 切换后旧环境 token 不命中,避免拿 A 环境 token 打 B 环境
    /// /chat(401 一次后自愈,直接 miss 更干净)。
    pub chat_token_cache: parking_lot::Mutex<Option<(std::time::Instant, String, Region, bool)>>,
    /// keychain 写失败时未落盘的 rotate 后新 refresh_token(2026-08-04
    /// review P1):`apply_refresh_success` 在 store_tokens 失败时记录 ——
    /// 服务端已把旧 rt rotate 死,keychain 里留的旧值下次 refresh 会 401
    /// 并触发 `RevokeFamilyByUserApp`(把 web 端也踢下线),compare-then-clear
    /// 又会把已登录用户误登出(round-138 的 10min chat refresh 把该窗口从
    /// 1h 缩到几分钟)。`apply_refresh_unauthorized` / `chat_access_token`
    /// 的 401 / NoEntry 分支优先用它重写 keychain 恢复会话,而不是 logout。
    /// 只存内存(进程重启即丢,重启后走正常登录链)。
    pub unpersisted_rt: parking_lot::Mutex<Option<String>>,
    /// 连续 keychain 读失败(Deny / 锁定等临时故障)计数(2026-08-04
    /// review):退避重试每轮都会再触发一次 keychain 弹窗,且 boot 永不
    /// 落定 → ChatAuthGate 卡占位。连续达到 `KEYCHAIN_READ_FAIL_SETTLE_THRESHOLD`
    /// 后按终态落定(见 refresh_once Err 分支)。成功读取 / NoEntry 时清零。
    pub keychain_read_fail_streak: AtomicU8,
    /// boot / 后台 refresh 退避耗尽的「离线重试中」标志(2026-08-31 W4
    /// review 修复):`refresh_with_backoff` 在 NETWORK_RETRY_BACKOFF_SECS
    /// 全部失败(网络类错误)后置位 + emit `auth:refresh-offline` —— 此前
    /// 耗尽后 `boot_refresh_done` 保持 false 且无任何信号,snapshot 最长
    /// 1h 为 None,ChatAuthGate 无声卡占位。任一 refresh 成功路径
    /// (`apply_refresh_success`)或终态落定(`mark_boot_refresh_done`)
    /// 清标志;`auth_get_snapshot` 在本标志置位且 snapshot=None、boot 未
    /// 终态时重发一次 offline 事件(pull 式兜底,与 logged-out 重发同型,
    /// 防 emit 早于前端 subscribeAuthEvents 注册而丢失)。
    /// `auth_logout` 也清本标志(R1 修复,logout=会话终结,离线重试语义
    /// 随之失效;否则 stuck-true,见 auth_logout 注释)。
    pub refresh_offline: AtomicBool,
    /// 登录代际(2026-08-31 R1 review 修复):deep-link 登录 retry loop 的
    /// 取消/去重基准。deep-link Tokens 分支入口、`auth_logout` 与
    /// `auth_complete_callback`(paste-token,R2 补)各 bump 一次;retry
    /// loop 每次拿到 op_lock 后先比对自己启动时的代际快照,变了即静默
    /// 退出 —— 关闭三类事故:
    /// ① 退避期间(最长 ~31min)用户 logout,下一次重试成功会把 token
    ///    写回 keychain + emit logged-in(登出后被静默登回);
    /// ② 退避期间重新扫码起第二条并存 loop,后到者覆盖先到者 token;
    /// ③ 退避期间用户走 Settings paste-token 兜底登录成功,旧 loop 醒后
    ///    照样 apply,把新登录静默覆盖回扫码账号(R2 补的正是这条)。
    /// 用 SeqCst:loop 侧在 op_lock 临界区内读,但 bump 点(logout 开头)
    /// 在锁外,不提供跨锁 happens-before,直接上最强序省心(u64 单调,
    /// 不回绕)。
    pub login_generation: AtomicU64,
    /// 账号代际（#18）：登出（`None`）或账号 / provider 变化时在 `snapshot` 写锁内单调递增，
    /// 供飞书跨机授权审批与自动续跑路径在临界区与发送前守卫内线性化识别登出/切号。
    pub account_epoch: Arc<AtomicU64>,
    snapshot_provider_confirmed: AtomicBool,
    builtin_auth_lock: parking_lot::Mutex<()>,
    builtin_environment_epoch: AtomicU64,
    builtin_paid_epoch: AtomicU64,
}

/// `Instant` 无 `Default` 实现(该 impl 未稳定,不能 derive),手写:
/// 其余字段与类型默认一致,仅 `boot_at` 取构造时刻。
impl Default for AuthState {
    fn default() -> Self {
        Self {
            snapshot: Arc::new(RwLock::new(None)),
            coordination_revoke: std::sync::OnceLock::new(),
            remote_revoke: std::sync::OnceLock::new(),
            codex_revoke: std::sync::OnceLock::new(),
            last_verified: Arc::new(RwLock::new(None)),
            op_lock: AsyncMutex::new(()),
            staging: AtomicBool::new(false),
            region: AtomicU8::new(crate::auth_region::Region::Cn.as_u8()),
            boot_refresh_done: AtomicBool::new(false),
            pending_login_since: parking_lot::Mutex::new(None),
            pending_login_provider: parking_lot::Mutex::new(None),
            persisted_provider: parking_lot::Mutex::new(None),
            recent_fragments: parking_lot::Mutex::new(std::collections::HashMap::new()),
            consumed_fragments: parking_lot::Mutex::new(Vec::new()),
            last_billing_refresh: parking_lot::Mutex::new(None),
            chat_token_cache: parking_lot::Mutex::new(None),
            unpersisted_rt: parking_lot::Mutex::new(None),
            keychain_read_fail_streak: AtomicU8::new(0),
            refresh_offline: AtomicBool::new(false),
            login_generation: AtomicU64::new(0),
            account_epoch: Arc::new(AtomicU64::new(0)),
            snapshot_provider_confirmed: AtomicBool::new(true),
            builtin_auth_lock: parking_lot::Mutex::new(()),
            builtin_environment_epoch: AtomicU64::new(0),
            builtin_paid_epoch: AtomicU64::new(0),
            boot_at: std::time::Instant::now(),
        }
    }
}

impl AuthState {
    pub(crate) fn set_coordination_revoker(&self, revoke: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.coordination_revoke.set(revoke);
    }

    pub(crate) fn set_remote_revoker(&self, revoke: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.remote_revoke.set(revoke);
    }

    pub(crate) fn set_codex_revoker(&self, revoke: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.codex_revoke.set(revoke);
    }

    pub fn account_epoch(&self) -> Arc<AtomicU64> {
        self.account_epoch.clone()
    }

    #[cfg(test)]
    pub(crate) fn bump_account_epoch_for_test(&self) -> u64 {
        self.account_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    #[cfg(test)]
    pub(crate) fn change_staging_for_test(&self, staging: bool) -> bool {
        self.change_staging(staging)
    }

    pub(crate) async fn replace_snapshot(&self, next: Option<EntitlementSnapshot>) {
        self.replace_snapshot_with_confirmation(next, true).await;
    }

    pub(crate) async fn replace_snapshot_with_confirmation(
        &self,
        next: Option<EntitlementSnapshot>,
        next_provider_confirmed: bool,
    ) {
        let mut current = self.snapshot.write().await;
        let prev_confirmed = self.snapshot_provider_confirmed.load(Ordering::SeqCst);
        if current
            .as_ref()
            .is_some_and(EntitlementSnapshot::has_paid_access)
            != next
                .as_ref()
                .is_some_and(EntitlementSnapshot::has_paid_access)
        {
            self.builtin_paid_epoch.fetch_add(1, Ordering::SeqCst);
        }
        // Intl 升级或离线恢复时，在 `/user/identities` 尚未完成前先按默认 "github" 入态；
        // 后续首次确证为同一 user_id 的真实 provider 时属于展示回填，不按换号撤权。
        let is_same_user_intl_backfill =
            current
                .as_ref()
                .zip(next.as_ref())
                .is_some_and(|(old, new)| {
                    old.user_id == new.user_id
                        && !prev_confirmed
                        && next_provider_confirmed
                        && old.provider == crate::auth_region::oauth_provider(Region::Intl)
                        && matches!(new.provider.as_str(), "google" | "github")
                });
        let changed_user = current
            .as_ref()
            .zip(next.as_ref())
            .is_some_and(|(old, new)| {
                old.user_id != new.user_id
                    || (!is_same_user_intl_backfill && old.provider != new.provider)
            });
        // 协调 Coding 与跨机中继均为登录门:登出(None)或账号/provider 变化时立即撤权并停机清态;
        // 同账号订阅状态变化(expired / cancelled)不撤 Coding 授权。
        if changed_user || next.is_none() {
            // 持快照写锁推进账号代际并撤权：等待中的旧开启或飞书远端授权审批不能在登出/切号后抢先放行。
            // 后续重新登录即使从未触发Gate，也没有旧Coding授权可继承。
            self.account_epoch.fetch_add(1, Ordering::SeqCst);
            *self.chat_token_cache.lock() = None;
            if let Some(revoke) = self.coordination_revoke.get() {
                revoke();
            }
            if let Some(revoke) = self.remote_revoke.get() {
                revoke();
            }
            if let Some(revoke) = self.codex_revoke.get() {
                revoke();
            }
        }
        self.snapshot_provider_confirmed.store(
            if next.is_some() {
                next_provider_confirmed
            } else {
                true
            },
            Ordering::SeqCst,
        );
        *current = next;
    }

    pub fn new(staging: bool) -> Self {
        Self {
            staging: AtomicBool::new(staging),
            ..Default::default()
        }
    }

    pub fn region(&self) -> crate::auth_region::Region {
        crate::auth_region::Region::from_u8(self.region.load(Ordering::Relaxed))
    }

    /// 登录代际 +1 并返回新值(2026-08-31 R1):deep-link Tokens 分支入口、
    /// `auth_logout` 与 `auth_complete_callback`(paste-token,R2 补)共用。
    /// 在途的 deep-link retry loop 拿旧代际比对失败即静默退出(语义见
    /// `login_generation` 字段注释)。
    pub fn bump_login_generation(&self) -> u64 {
        let _guard = self.builtin_auth_lock.lock();
        self.login_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn change_staging(&self, staging: bool) -> bool {
        let _guard = self.builtin_auth_lock.lock();
        let old = self.staging.swap(staging, Ordering::Relaxed);
        if old != staging {
            self.builtin_environment_epoch
                .fetch_add(1, Ordering::SeqCst);
        }
        old
    }
}

/// 网关聊天在入口固定账号与认证环境，内置聊天另固定付费代际。
pub(crate) struct ChatPrincipal {
    pub(crate) region: Region,
    pub(crate) staging: bool,
    account_epoch: u64,
    login_generation: u64,
    environment_epoch: u64,
    paid_epoch: Option<u64>,
    user_id: String,
    provider: String,
    provider_confirmed: bool,
}

impl std::fmt::Debug for ChatPrincipal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatPrincipal").finish_non_exhaustive()
    }
}

const BUILTIN_PRINCIPAL_CHANGED: &str = "entitlement: builtin chat authorization changed";
const CHAT_SEND_REVOKED: &str = "gateway_chat_authorization_changed";

impl ChatPrincipal {
    /// 镜像按本机账号和部署隔离，重启后同一账号仍可复用。
    pub(crate) fn mirror_account_scope(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::new()
            .chain_update([self.region as u8, self.staging as u8])
            .chain_update((self.provider.len() as u64).to_be_bytes())
            .chain_update(&self.provider)
            .chain_update(&self.user_id)
            .finalize()
            .into()
    }

    /// 只用于判断是否需要换进程和网关授权，不参与 Codex Home 命名。
    pub(crate) fn codex_login_generation(&self) -> [u64; 3] {
        [
            self.account_epoch,
            self.login_generation,
            self.environment_epoch,
        ]
    }

    pub(crate) async fn capture(state: &AuthState, builtin: bool) -> Result<Self, String> {
        if builtin {
            return Self::capture_paid(state, "builtin_chat").await;
        }
        Self::capture_inner(state, None).await
    }

    /// 捕获登录身份并强制执行付费/7天试用门禁（绑定 `paid_epoch`，失权即同步撤权）。
    pub(crate) async fn capture_paid(state: &AuthState, feature: &str) -> Result<Self, String> {
        Self::capture_inner(state, Some(feature)).await
    }

    async fn capture_inner(state: &AuthState, paid_feature: Option<&str>) -> Result<Self, String> {
        let snapshot = state.snapshot.read().await;
        let _guard = state.builtin_auth_lock.lock();
        if let Some(reason) = login_gate_reason(snapshot.as_ref()) {
            return Err(reason);
        }
        if let Some(feature) = paid_feature {
            if let Some(reason) = paid_gate_reason(snapshot.as_ref(), feature) {
                return Err(reason);
            }
        }
        let principal = snapshot
            .as_ref()
            .filter(|snap| !snap.user_id.trim().is_empty() && !snap.provider.trim().is_empty())
            .ok_or(CHAT_SEND_REVOKED)?;
        Ok(Self {
            region: state.region(),
            staging: state.staging.load(Ordering::Relaxed),
            account_epoch: state.account_epoch.load(Ordering::SeqCst),
            login_generation: state.login_generation.load(Ordering::SeqCst),
            environment_epoch: state.builtin_environment_epoch.load(Ordering::SeqCst),
            paid_epoch: paid_feature
                .is_some()
                .then(|| state.builtin_paid_epoch.load(Ordering::SeqCst)),
            user_id: principal.user_id.clone(),
            provider: principal.provider.clone(),
            provider_confirmed: state.snapshot_provider_confirmed.load(Ordering::SeqCst),
        })
    }

    pub(crate) fn check_builtin_environment(
        &self,
        region: Region,
        staging: bool,
    ) -> Result<(), String> {
        if self.paid_epoch.is_some() && self.region == region && self.staging == staging {
            Ok(())
        } else {
            Err(BUILTIN_PRINCIPAL_CHANGED.into())
        }
    }

    fn is_same_user(&self, snapshot: &EntitlementSnapshot) -> bool {
        if snapshot.user_id != self.user_id {
            return false;
        }
        if snapshot.provider == self.provider {
            return true;
        }
        !self.provider_confirmed
            && self.region == Region::Intl
            && self.provider == crate::auth_region::oauth_provider(Region::Intl)
            && matches!(snapshot.provider.as_str(), "google" | "github")
    }

    async fn owns_refresh_account(&self, state: &AuthState) -> bool {
        let snapshot = state.snapshot.read().await;
        state.account_epoch.load(Ordering::SeqCst) == self.account_epoch
            && snapshot
                .as_ref()
                .is_some_and(|snap| self.is_same_user(snap))
    }

    fn matches_current_snapshot(
        &self,
        state: &AuthState,
        snapshot: Option<&EntitlementSnapshot>,
    ) -> bool {
        state.region() == self.region
            && state.staging.load(Ordering::Relaxed) == self.staging
            && state.account_epoch.load(Ordering::SeqCst) == self.account_epoch
            && state.login_generation.load(Ordering::SeqCst) == self.login_generation
            && state.builtin_environment_epoch.load(Ordering::SeqCst) == self.environment_epoch
            && snapshot.is_some_and(|snap| {
                self.is_same_user(snap)
                    && self.paid_epoch.is_none_or(|paid_epoch| {
                        state.builtin_paid_epoch.load(Ordering::SeqCst) == paid_epoch
                            && snap.has_paid_access()
                    })
            })
    }

    pub(crate) fn with_current(&self, state: &AuthState, step: &mut dyn FnMut()) -> bool {
        let Ok(snapshot) = state.snapshot.try_read() else {
            return false;
        };
        let _guard = state.builtin_auth_lock.lock();
        if !self.matches_current_snapshot(state, snapshot.as_ref()) {
            return false;
        }
        step();
        true
    }

    /// 授权守卫:同时持有 snapshot 读锁与 `builtin_auth_lock`。guard 存活
    /// 期间 `snapshot.write()` 无法改账号 / 权益快照,`bump_login_generation`
    /// / `change_staging` 也无法改登录代际 / 环境代际。`create_with_guard`
    /// 的 G 在同步提交临界区内持有;该临界区不得跨 `.await`（parking_lot
    /// 守卫不是 Send）。
    pub(crate) fn lock_current<'a>(
        &self,
        state: &'a AuthState,
    ) -> Option<ChatAuthorizationGuard<'a>> {
        let snapshot = state.snapshot.try_read().ok()?;
        let auth = state.builtin_auth_lock.lock();
        if !self.matches_current_snapshot(state, snapshot.as_ref()) {
            return None;
        }
        Some(ChatAuthorizationGuard {
            _snapshot: snapshot,
            _auth: auth,
        })
    }
}

pub(crate) struct ChatAuthorizationGuard<'a> {
    _snapshot: tokio::sync::RwLockReadGuard<'a, Option<EntitlementSnapshot>>,
    _auth: parking_lot::MutexGuard<'a, ()>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AuthStartWechatArgs {
    pub staging: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AuthOpenPricingArgs {
    pub plan: Option<String>,
    pub staging: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AuthOpenConsoleArgs {
    pub staging: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AuthCompleteCallbackArgs {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub provider: Option<String>,
}

// ============ token 存储（OS keychain） ============

const STAGING_ORIGIN_RT_PREFIX: &str = "kaya-origin-rt-v1:";

#[derive(Serialize, Deserialize)]
struct OriginBoundRefreshToken {
    origin: String,
    rt: String,
}

fn encode_persisted_refresh_token(
    staging: bool,
    origin: &str,
    refresh: &str,
) -> Result<String, String> {
    if !staging {
        return Ok(refresh.to_string());
    }
    let canonical = crate::auth_region::canonical_origin(origin)
        .ok_or_else(|| format!("invalid staging users origin: {origin}"))?;
    let payload = serde_json::to_string(&OriginBoundRefreshToken {
        origin: canonical,
        rt: refresh.to_string(),
    })
    .map_err(|e| format!("encode origin-bound refresh token: {e}"))?;
    Ok(format!("{STAGING_ORIGIN_RT_PREFIX}{payload}"))
}

fn parse_origin_bound_refresh_token(stored: &str) -> Option<(String, String)> {
    let parsed: OriginBoundRefreshToken =
        serde_json::from_str(stored.strip_prefix(STAGING_ORIGIN_RT_PREFIX)?).ok()?;
    let origin = crate::auth_region::canonical_origin(&parsed.origin)?;
    (!parsed.rt.is_empty()).then_some((origin, parsed.rt))
}

fn decode_persisted_refresh_token(
    staging: bool,
    expected_origin: &str,
    stored: &str,
) -> Option<String> {
    if !staging {
        return Some(stored.to_string());
    }
    let expected = crate::auth_region::canonical_origin(expected_origin)?;
    let (stored_origin, rt) = parse_origin_bound_refresh_token(stored)?;
    (stored_origin == expected).then_some(rt)
}

fn is_foreign_origin_persisted_token(stored: &str, current_origin: &str) -> bool {
    let Some(expected) = crate::auth_region::canonical_origin(current_origin) else {
        return false;
    };
    matches!(parse_origin_bound_refresh_token(stored), Some((origin, _)) if origin != expected)
}

fn effective_users_base(region: Region, staging: bool) -> String {
    #[cfg(test)]
    if staging {
        if let Some(custom) = staging_tests::test_staging_users_base() {
            return custom;
        }
    }
    users_base(region, staging).to_string()
}

fn raw_auth_token_load(region: Region, staging: bool) -> Result<Option<String>, String> {
    #[cfg(test)]
    if let Some(res) = staging_tests::try_raw_load(region, staging) {
        return res;
    }
    crate::secret_tauri::auth_token_load(region, staging)
}

fn raw_auth_token_store(region: Region, staging: bool, value: &str) -> Result<(), String> {
    #[cfg(test)]
    if let Some(res) = staging_tests::try_raw_store(region, staging, value) {
        return res;
    }
    crate::secret_tauri::auth_token_store(region, staging, value)
}

fn raw_auth_token_clear(region: Region, staging: bool) -> Result<(), String> {
    #[cfg(test)]
    if let Some(res) = staging_tests::try_raw_clear(region, staging) {
        return res;
    }
    crate::secret_tauri::auth_token_clear(region, staging)
}

fn raw_auth_token_clear_if_matches(
    region: Region,
    staging: bool,
    expected: &str,
) -> Result<bool, String> {
    #[cfg(test)]
    if let Some(res) = staging_tests::try_raw_clear_if_matches(region, staging, expected) {
        return res;
    }
    crate::secret_tauri::auth_token_clear_if_matches(region, staging, expected)
}

fn store_tokens(region: Region, staging: bool, refresh: &str) -> Result<(), String> {
    // 2026-10-21 统一条目:存储收敛进 secret_tauri;staging 额外绑定规范化账号服务 origin,
    // 防止同 Worktree 切换编译期 origin 后自动跨源重放刷新令牌。
    let origin = effective_users_base(region, staging);
    let encoded = encode_persisted_refresh_token(staging, &origin, refresh)?;
    raw_auth_token_store(region, staging, &encoded)
}

/// 返回 `keyring::Error` 而非 String(review 修复):调用方必须能区分
/// `NoEntry`(真未登录或 staging origin 不匹配/无法确认)与其他错误(keychain 锁定 / 临时故障)。
fn load_refresh_token(region: Region, staging: bool) -> Result<String, keyring::Error> {
    let origin = effective_users_base(region, staging);
    match raw_auth_token_load(region, staging) {
        Ok(Some(raw)) => {
            decode_persisted_refresh_token(staging, &origin, &raw).ok_or(keyring::Error::NoEntry)
        }
        Ok(None) => Err(keyring::Error::NoEntry),
        Err(e) => Err(keyring::Error::NoStorageAccess(e.into())),
    }
}

fn clear_tokens(region: Region, staging: bool) -> Result<(), String> {
    if staging {
        let origin = effective_users_base(region, staging);
        if let Ok(Some(raw)) = raw_auth_token_load(region, staging) {
            if is_foreign_origin_persisted_token(&raw, &origin) {
                return Ok(());
            }
        }
    }
    raw_auth_token_clear(region, staging)
}

// ============ keychain 调用的 spawn_blocking 包装(2026-08-10 perf review) ============
//
// keyring crate 走 macOS Security framework 同步 API:正常 ms 级,但
// dev build 的 ad-hoc 签名每次重编都变,keychain item 的 trusted-app
// ACL 失效会弹系统授权/解锁对话框 —— 用户不点就一直阻塞。同步调用
// 若直接在 tokio worker 线程上跑,阻塞期间该 worker 停摆;持 op_lock
// 的场景(refresh_once / chat_access_token / logout 等)还会让所有
// auth 操作跟着排队。统一经 spawn_blocking 把 keychain I/O 移到
// blocking 线程池;op_lock 粒度不变(锁内 await spawn_blocking 是
// 允许的,阻塞的只是 blocking 线程,不占 runtime worker)。
async fn store_tokens_async(region: Region, staging: bool, refresh: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || store_tokens(region, staging, &refresh))
        .await
        .map_err(|e| format!("keychain store join: {e}"))?
}

async fn load_refresh_token_async(region: Region, staging: bool) -> Result<String, keyring::Error> {
    tokio::task::spawn_blocking(move || load_refresh_token(region, staging))
        .await
        .unwrap_or_else(|e| {
            // JoinError 只可能是 blocking 闭包 panic / runtime 关闭 ——
            // 归并为 NoStorageAccess(非 NoEntry),调用方按「keychain
            // 临时故障」分支处理,不会误判成未登录。
            Err(keyring::Error::NoStorageAccess(Box::new(
                std::io::Error::new(std::io::ErrorKind::Other, e),
            )))
        })
}

async fn clear_tokens_async(region: Region, staging: bool) -> Result<(), String> {
    tokio::task::spawn_blocking(move || clear_tokens(region, staging))
        .await
        .map_err(|e| format!("keychain clear join: {e}"))?
}

/// 401 清理的 compare-then-clear 包装(2026-10-21 统一条目):只有当前存
/// 的仍是那个被拒的死 token 才清;Unified 布局下 read-compare-write 在
/// 同一把 SECRET_BLOB_LOCK 内完成,进程内无 TOCTOU 窗口。
async fn clear_tokens_if_matches_async(
    region: Region,
    staging: bool,
    rejected: String,
) -> Result<bool, String> {
    let origin = effective_users_base(region, staging);
    let expected = encode_persisted_refresh_token(staging, &origin, &rejected)?;
    tokio::task::spawn_blocking(move || raw_auth_token_clear_if_matches(region, staging, &expected))
        .await
        .map_err(|e| format!("keychain clear-if-matches join: {e}"))?
}

// ============ entitlement fetch（经 /auth/refresh,带 mock fallback） ============

/// Round-137: 调账号服务端 `POST /auth/refresh` 验证 + rotate token。
///
/// 返回 `(snapshot, new_access_token, new_refresh_token)` —— rotate 后的新
/// token **必须**由调用方写回 keychain(顺序约定:先落盘,后生效)。
///
/// 错误分流(spec §7.1):401 → `RefreshError::Unauthorized`(零重试,调用方
/// 清 keychain + logged-out);429/5xx/网络 → `RefreshError::Network`(可退避)。
#[cfg(test)]
async fn fetch_user_via_refresh(
    refresh_token: &str,
    region: Region,
    staging: bool,
) -> Result<(EntitlementSnapshot, String, String), RefreshError> {
    fetch_user_via_refresh_with_provider(
        refresh_token,
        region,
        staging,
        crate::auth_region::oauth_provider(region),
    )
    .await
}

async fn fetch_user_via_refresh_with_provider(
    refresh_token: &str,
    region: Region,
    staging: bool,
    provider: &'static str,
) -> Result<(EntitlementSnapshot, String, String), RefreshError> {
    fetch_user_via_refresh_for_scope(
        refresh_token,
        region,
        staging,
        provider,
        kaya_core::net::proxy::ProxyScope::Account,
        None,
    )
    .await
}

#[cfg(feature = "mock-auth")]
fn is_mock_refresh_token(refresh_token: &str) -> bool {
    refresh_token.starts_with("rt_") && refresh_token.len() <= 24
}

#[cfg(feature = "mock-auth")]
fn should_use_live_refresh_under_mock_auth(profile_keyring: bool, refresh_token: &str) -> bool {
    profile_keyring && !is_mock_refresh_token(refresh_token)
}

async fn fetch_user_via_refresh_for_scope(
    refresh_token: &str,
    region: Region,
    staging: bool,
    provider: &'static str,
    scope: kaya_core::net::proxy::ProxyScope,
    authority: Option<&kaya_core::net::proxy::SendGate>,
) -> Result<(EntitlementSnapshot, String, String), RefreshError> {
    #[cfg(feature = "mock-auth")]
    {
        let use_live = {
            #[cfg(feature = "isolated-test")]
            {
                should_use_live_refresh_under_mock_auth(
                    crate::isolated_test::is_profile_keyring_mode(),
                    refresh_token,
                )
            }
            #[cfg(not(feature = "isolated-test"))]
            {
                false
            }
        };
        if !use_live {
            // mock 无 rotation:refresh_token 原样回传,access_token 给占位值。
            // ⚠️ 占位 token 会被 chat_token_cache 缓存并在 builtin 模式下真打
            // yunhouai.com/chat → 401(显示"登录已过期")—— mock-auth 是 dev/
            // dogfood 专用 build(不打真网),此行为是已知的 mock 语义,勿在
            // 生产 build 使用该 feature。
            let _ = (staging, region, scope);
            if authority.is_some_and(|authority| !authority(&mut || {})) {
                return Err(RefreshError::Network(CHAT_SEND_REVOKED.into()));
            }
            let mut snap = fetch_entitlement_mock(refresh_token);
            snap.provider = provider.to_string();
            return Ok((snap, "mock_access".to_string(), refresh_token.to_string()));
        }
    }
    #[cfg(any(not(feature = "mock-auth"), feature = "isolated-test"))]
    {
        let origin = effective_users_base(region, staging);
        let url = format!("{}/auth/refresh", origin.trim_end_matches('/'));
        fetch_user_via_refresh_at(
            &url,
            refresh_token,
            region,
            staging,
            provider,
            scope,
            authority,
        )
        .await
    }
    #[cfg(all(feature = "mock-auth", not(feature = "isolated-test")))]
    {
        unreachable!("mock-auth without isolated-test always returns in mock branch")
    }
}

#[cfg(any(not(feature = "mock-auth"), feature = "isolated-test"))]
async fn fetch_user_via_refresh_at(
    url: &str,
    refresh_token: &str,
    region: Region,
    staging: bool,
    provider: &'static str,
    scope: kaya_core::net::proxy::ProxyScope,
    authority: Option<&kaya_core::net::proxy::SendGate>,
) -> Result<(EntitlementSnapshot, String, String), RefreshError> {
    let resp = post_auth_refresh(url, refresh_token, region, scope, authority).await?;
    if !resp.status().is_success() {
        return Err(classify_refresh_http_status(resp.status().as_u16()));
    }
    let env: RefreshEnvelope = resp
        .json()
        .await
        .map_err(|e| RefreshError::Network(e.to_string()))?;
    // envelope 业务码:HTTP 200 但 code 非零 = 服务端业务错误,data 可能
    // 缺字段 —— 按网络类错误处理(可退避,不动 keychain)。
    if env.code != 0 {
        return Err(RefreshError::Network(format!(
            "refresh envelope code={}",
            env.code
        )));
    }
    // 诊断:服务端原始 subscription payload 落 app_log(无 token / 无 PII,
    // 符合 app_log B-3 payload 契约)——「设置 → App 日志」可直接读。
    // 这是定位 has_access=false 根因(服务端 plan.apps 配置 / 环境错配
    // vs 客户端映射)的唯一证据来源;写失败静默,不影响 refresh。
    {
        let sub_dbg = env.data.subscription.as_ref().map(|s| {
            (
                s.plan_id.clone(),
                s.has_access,
                s.expires_at.map(|d| d.to_rfc3339()),
            )
        });
        eprintln!("[auth] refresh server payload: region={region:?} staging={staging} subscription={sub_dbg:?}");
        let (plan_id, has_access, expires_at) = match &sub_dbg {
            Some((p, h, e)) => (
                serde_json::json!(p),
                serde_json::json!(h),
                e.as_ref()
                    .map_or(serde_json::Value::Null, |v| serde_json::json!(v)),
            ),
            None => (
                serde_json::Value::Null,
                serde_json::Value::Null,
                serde_json::Value::Null,
            ),
        };
        let _ = kaya_core::app_log::io::append_line(
            "auth-refresh",
            "info",
            serde_json::json!({
                "region": format!("{region:?}"),
                "staging": staging,
                "provider": provider,
                "plan_id": plan_id,
                "has_access": has_access,
                "expires_at": expires_at,
            }),
        )
        .await;
    }
    let snap = map_refresh_data_to_snapshot(&env.data, provider);
    Ok((snap, env.data.access_token, env.data.refresh_token))
}

#[cfg(any(not(feature = "mock-auth"), feature = "isolated-test"))]
async fn post_auth_refresh(
    url: &str,
    refresh_token: &str,
    region: Region,
    scope: kaya_core::net::proxy::ProxyScope,
    authority: Option<&kaya_core::net::proxy::SendGate>,
) -> Result<reqwest::Response, RefreshError> {
    use kaya_core::net::proxy_reqwest::{
        build_reqwest12_with_generation, send_with_authority, GuardedSendError,
    };
    let mut builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10));
    if authority.is_some() {
        builder = builder
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
    }
    let (client, generation) = build_reqwest12_with_generation(scope, builder).map_err(|_| {
        RefreshError::Network(kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.into())
    })?;
    let request = client.post(url).json(&serde_json::json!({
        "refresh_token": refresh_token,
        "app_id": app_id(region),
    }));
    send_with_authority(request, generation, authority)
        .await
        .map_err(|err| {
            RefreshError::Network(match err {
                GuardedSendError::Authorization => CHAT_SEND_REVOKED.into(),
                GuardedSendError::ProxyChanged => {
                    kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.into()
                }
                GuardedSendError::Transport(err) => err.without_url().to_string(),
            })
        })
}

/// mock 用的 entitlement 构造器(原 `fetch_entitlement_mock` 改名保留,
/// 现在基于 refresh_token 后缀分派)。
#[cfg(feature = "mock-auth")]
fn fetch_entitlement_mock(refresh_token: &str) -> EntitlementSnapshot {
    // 基于 token 后 4 位返回不同 entitlement:
    // "xpir" → expired;"paid" → monthly active;其他 → trial active
    let now = chrono::Utc::now();
    let epoch = chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap();
    let suffix = refresh_token.chars().rev().take(4).collect::<String>();
    match suffix.as_str() {
        s if s.contains("xpir") => EntitlementSnapshot {
            user_id: "usr_mock".into(),
            provider: "wechat".into(),
            nickname: Some("mock user".into()),
            email: Some("mock@example.com".into()),
            plan: crate::auth_state::Plan::Monthly,
            status: crate::auth_state::Status::Expired,
            has_access: false,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: Some(epoch),
            verified_at: now,
        },
        s if s.contains("paid") => EntitlementSnapshot {
            user_id: "usr_mock".into(),
            provider: "wechat".into(),
            nickname: Some("mock user".into()),
            email: Some("mock@example.com".into()),
            plan: crate::auth_state::Plan::Monthly,
            status: crate::auth_state::Status::Active,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: Some(crate::auth_refresh::never_expires_sentinel()),
            verified_at: now,
        },
        _ => EntitlementSnapshot {
            user_id: "usr_mock".into(),
            provider: "wechat".into(),
            nickname: Some("mock user".into()),
            email: Some("mock@example.com".into()),
            plan: crate::auth_state::Plan::Trial,
            status: crate::auth_state::Status::Active,
            has_access: true,
            trial_started_at: Some(epoch),
            trial_expires_at: Some(crate::auth_refresh::never_expires_sentinel()),
            subscription_expires_at: None,
            verified_at: now,
        },
    }
}

// ============ Tauri commands ============

/// 两级门禁(2026-08-25 建立,2026-11-09 收敛为「登录 + 两类付费来源」,
/// spec: docs/superpowers/specs/2026-08-25-two-tier-entitlement-gating-design.md):
/// - 登录门 `require_login`:保护全部登录级功能 —— BYOK chat、coding 模式、
///   IM 渠道(BYOK / 库路由)登录即可全功能(订阅 expired / cancelled
///   不影响)。
/// - 付费门 `require_paid_access`:需有效订阅(trial active 视为付费级,
///   沿用 has_access 语义)的两类来源 —— 内置云模型(builtin_chat)与
///   经 yunhou 服务器中转的 Remote 访问 / 设备间 peer relay(feature=
///   "remote",含 ensure_running_for_peer 的付费复查)。
///
/// 返回 Err 文本统一以 `entitlement:` 前缀开头(前端 runAgent grep 区分):
/// - snapshot=None → "entitlement: not logged in"
/// - snapshot 有但 `!has_paid_access()` → "entitlement: subscription required (feature=…)"
///
/// 前端软门(ChatAuthGate 等)只是 UI;这里的 gate 在 IPC 入口挡住,
/// devtools / raw IPC 都过不去。判定用内存缓存快照(1h 后台刷新 +
/// boot 立即 fetch),接受取消订阅后 ≤1h 延迟(同 round-130 决策)。
///
/// 不 gate:`llm_abort` / `llm_last_persist_error` / `llm_persist_drops` /
/// PTY / audit / history / settings(同 round-130 决策)。
pub async fn require_login(state: &State<'_, AuthState>) -> Result<(), String> {
    let snap = state.snapshot.read().await;
    match login_gate_reason(snap.as_ref()) {
        Some(reason) => Err(reason),
        None => Ok(()),
    }
}

pub async fn require_paid_access(
    state: &State<'_, AuthState>,
    feature: &str,
) -> Result<(), String> {
    match paid_gate_reason_current(&state.snapshot, feature).await {
        Some(reason) => Err(reason),
        None => Ok(()),
    }
}

/// 不持 `State` 的付费判定入口(2026-09-06):IPC 命令之外的后台 task
/// 拿不到 `State<'_, AuthState>`,直接传快照 Arc;判定仍收敛在
/// paid_gate_reason,不双写。当前调用方:require_paid_access 本体;
/// 登录判定走 login_gate_reason_current(对偶)。
pub(crate) async fn paid_gate_reason_current(
    snapshot: &Arc<RwLock<Option<EntitlementSnapshot>>>,
    feature: &str,
) -> Option<String> {
    let snap = snapshot.read().await;
    paid_gate_reason(snap.as_ref(), feature)
}

/// 不持 `State` 的登录判定入口(2026-11-09,与 paid_gate_reason_current
/// 对偶):登录看门狗只关心「登出」(snapshot=None),订阅 expired /
/// cancelled 不算丢失(BYOK 登录即全功能)。
pub(crate) async fn login_gate_reason_current(
    snapshot: &Arc<RwLock<Option<EntitlementSnapshot>>>,
) -> Option<String> {
    let snap = snapshot.read().await;
    login_gate_reason(snap.as_ref())
}

/// 纯函数实现(State 在单测里难构造,判定逻辑抽出来直接测)。
fn login_gate_reason(snap: Option<&EntitlementSnapshot>) -> Option<String> {
    if snap.is_none() {
        return Some("entitlement: not logged in".to_string());
    }
    None
}

fn paid_gate_reason(snap: Option<&EntitlementSnapshot>, feature: &str) -> Option<String> {
    match snap {
        None => Some("entitlement: not logged in".to_string()),
        Some(s) if s.has_paid_access() => None,
        Some(s) => Some(format!(
            "entitlement: subscription required (feature={feature}, plan={:?}, status={:?})",
            s.plan, s.status
        )),
    }
}

/// bridge 页 URL —— 必须是账号服务端 `callback_urls` 白名单里的精确 entry
/// (exact match),staging / prod 各一条。跨团队部署见 spec §5.3 / §14.1。
///
/// ⚠️ prod 必须用 `www.` 前缀,不能复用 users_base/website_base 的裸域:
/// 微信开放平台「网站应用 → 授权回调域」注册的是 `www.yunhouai.com`
/// (官网主站域名)。裸域 `yunhouai.com` 虽然 301 到 www,但微信
/// 对 redirect_uri 做**精确域名匹配、不跟随 301**,裸域会在 qrconnect 页
/// 直接报「redirect_uri 参数错误」(2026-08-04 v1.2.0 线上事故;实测三个
/// 域名对比:仅 `www.yunhouai.com/auth/kaya-bridge` 返回正常扫码页)。
/// 授权回调域每应用只能配一个,不能改成裸域(会弄坏官网现有
/// 的 www 微信登录),所以 kaya 侧迁就微信,白名单里加 www 条目。
fn kaya_bridge_url(region: Region, staging: bool) -> String {
    // bridge 页靠 hostname 决定唤起生产还是开发版 scheme;
    // staging=true 时的浏览器 OAuth 入口另由 staging_oauth_bridge_configured 门禁保护。
    format!("{}/auth/kaya-bridge", website_base(region, staging))
}

/// 收银台落地页 URL —— 经 website `/auth/login?next=/billing/checkout…`
/// 中转(cn/intl 同构)。
///
/// website 端 `/billing/checkout` 为客户端路由,冷启动直达返回 404,因此经
/// `/auth/login?next=<encoded>` 中转:已登录立即 replace 跳转,未登录登录
/// 后续跳 —— 与收银台自身的登录回跳链路完全同构。
///
/// `source=kaya` 让 BillingCheckoutPage stash 回跳标记,支付完成后
/// `kaya(-intl|-dev)://billing/callback` 即时刷新才发得出;带 plan 直达
/// 收银台,不带 plan 页面 stash 后弹回 `/#pricing`(用户再自选 plan)。
fn pricing_url(region: Region, staging: bool, plan: Option<&str>) -> String {
    let base = website_base(region, staging);
    let next = match plan {
        // plan 是前端 IPC 入参,只放行 website 认识的两个值 —— 不 encode
        // 直接拼,含 `#`/`&` 的值会把 source=kaya 顶进 fragment / 注入
        // 多余 query,静默废掉支付完成的 billing callback 即时刷新。
        Some(p @ ("monthly" | "yearly")) => {
            format!("/billing/checkout?plan={p}&source=kaya")
        }
        _ => "/billing/checkout?source=kaya".to_string(),
    };
    // next 必须整体 percent-encode:website 登录页用 URLSearchParams 读
    // `next`,不 encode 的话 `&source=kaya` 会被解析成顶层兄弟参数而丢失。
    format!("{base}/auth/login?next={}", urlencoding::encode(&next))
}

/// 网页版用户中心 URL(订阅管理 / 订单历史)。
fn console_url(region: Region, staging: bool) -> String {
    format!("{}/console", website_base(region, staging))
}

fn build_wechat_redirect_url(staging: bool) -> String {
    // ⚠️ 2026-07-31 review 修订:desktop_scheme query 在 OAuth 标准下
    // **不会被账号服务端透传到阶段 2**(/auth/kaya-bridge#token=...)——
    // redirect_uri 是精确匹配,微信只往 redirect_uri 追加 code&state,
    // 顶层兄弟 query 在 302 链中丢失。dev build OAuth 依赖编译期配置的
    // 独立 staging bridge hostname fallback 唤起 kaya-dev://;未配置时由
    // start_oauth_flow 在 open_url 前 fail-closed 拦截,避免误唤起生产版。
    // 保留 desktop_scheme query 字段作为 defensive 信号。
    format!(
        "{}/auth/wechat/redirect?app_id=yunhou-website&redirect_uri={}&desktop_scheme={}",
        users_base(Region::Cn, staging),
        urlencoding::encode(&kaya_bridge_url(Region::Cn, staging)),
        desktop_scheme(Region::Cn, staging),
    )
}

/// intl GitHub OAuth 起点:users 直连 + bridge 页 + `kaya-intl` scheme。
fn build_github_redirect_url(staging: bool) -> String {
    // intl-only。`desktop_scheme` query 与 cn 一样是 defensive-only:
    // OAuth 标准下不会透传到阶段 2,实际唤起靠 intl bridge 页 hostname
    // fallback(生产域 → kaya-intl://,独立 staging 域 → kaya-intl-dev://);
    // 未配置独立 staging 域时由 start_oauth_flow fail-closed 拦截。
    format!(
        "{}/auth/github/redirect?app_id=intl-website&redirect_uri={}&desktop_scheme={}",
        users_base(Region::Intl, staging),
        urlencoding::encode(&kaya_bridge_url(Region::Intl, staging)),
        desktop_scheme(Region::Intl, staging),
    )
}

/// intl Google OAuth 独立桥接页 URL(不含尾斜杠):桌面端无 `sessionStorage`
/// 上下文,`/auth/kaya-bridge/google` 让桥接页无状态识别 Google 通道。
fn kaya_google_bridge_url(staging: bool) -> String {
    format!(
        "{}/auth/kaya-bridge/google",
        website_base(Region::Intl, staging)
    )
}

/// intl Google OAuth 起点:users 直连 + `/auth/kaya-bridge/google` + `kaya-intl` scheme。
fn build_google_redirect_url(staging: bool) -> String {
    format!(
        "{}/auth/google/redirect?app_id=intl-website&redirect_uri={}&desktop_scheme={}",
        users_base(Region::Intl, staging),
        urlencoding::encode(&kaya_google_bridge_url(staging)),
        desktop_scheme(Region::Intl, staging),
    )
}

fn check_oauth_launch_preconditions(
    state_region: Region,
    required_region: Region,
    staging: bool,
    staging_bridge_configured: bool,
    cmd_name: &str,
) -> Result<(), String> {
    // code-review round 防御性守卫:region 误调跨区登录入口时直接拒绝。
    // 前端 REGION 分派是唯一闸门,这里兜底 —— 错配只会在没做任何坏事前
    // 失败(open_url 前拒绝,不动 staging / pending_login)。
    if state_region != required_region {
        let region_tag = match required_region {
            Region::Cn => "cn",
            Region::Intl => "intl",
        };
        return Err(format!("{cmd_name} is {region_tag}-only (region mismatch)"));
    }
    if staging && !staging_bridge_configured {
        let (users_env, website_env) = match required_region {
            Region::Cn => ("KAYA_STAGING_USERS_BASE", "KAYA_STAGING_WEBSITE_BASE"),
            Region::Intl => (
                "KAYA_STAGING_INTL_USERS_BASE",
                "KAYA_STAGING_INTL_WEBSITE_BASE",
            ),
        };
        let scheme = desktop_scheme(required_region, true);
        return Err(format!(
            "staging_oauth_unconfigured: {cmd_name} requires compile-time {users_env} and {website_env} \
             (distinct from production hosts) so the OAuth bridge redirects back to {scheme}://; \
             for local dev without a staging server, use manual token paste (Settings -> Account -> Advanced), \
             build with --features mock-auth, or use a production-identifier build"
        ));
    }
    Ok(())
}

/// cn / intl 登录命令共用的 browser OAuth 启动壳(region 守卫 + staging bridge 隔离守卫 + CSRF 标记 + staging 回滚)。
#[allow(clippy::too_many_arguments)]
fn start_oauth_flow_with_bridge_configured<R: Runtime>(
    app: &AppHandle<R>,
    args: AuthStartWechatArgs,
    state: &State<'_, AuthState>,
    required_region: Region,
    cmd_name: &str,
    provider: &'static str,
    url: String,
    staging_bridge_configured: bool,
) -> Result<(), String> {
    check_oauth_launch_preconditions(
        state.region(),
        required_region,
        args.staging,
        staging_bridge_configured,
        cmd_name,
    )?;
    // staging 写入 AuthState —— 后续 deep-link refresh / boot / background
    // refresh 全部从这里读,不允许任何调用点硬编码(spec §6.5)。
    // swap 记住旧值:open_url 失败时必须回滚(review 修复)。
    let prev_staging = state.change_staging(args.staging);
    // CSRF 标记(spec §8):本次登录是 kaya 主动发起的(带 10min TTL)
    let now = std::time::Instant::now();
    *state.pending_login_since.lock() = Some(now);
    *state.pending_login_provider.lock() = Some((now, provider));
    if let Err(e) = app.opener().open_url(url, None::<&str>) {
        // open_url 失败 → 登录实际未发起,armed 标记与 staging 覆写必须一并回滚。
        *state.pending_login_since.lock() = None;
        *state.pending_login_provider.lock() = None;
        state.change_staging(prev_staging);
        return Err(format!("open_url: {e}"));
    }
    Ok(())
}

fn start_oauth_flow<R: Runtime>(
    app: &AppHandle<R>,
    args: AuthStartWechatArgs,
    state: &State<'_, AuthState>,
    required_region: Region,
    cmd_name: &str,
    provider: &'static str,
    url: String,
) -> Result<(), String> {
    start_oauth_flow_with_bridge_configured(
        app,
        args,
        state,
        required_region,
        cmd_name,
        provider,
        url,
        staging_oauth_bridge_configured(required_region),
    )
}

/// 唤起系统浏览器走 OAuth(微信扫码 → bridge 页 → OS scheme 唤起 kaya)。
/// Round-137 改:不再开内嵌 webview(spec §0 dogfood 失败),
/// 改 tauri-plugin-opener 弹系统浏览器。
#[tauri::command]
pub async fn auth_start_wechat<R: Runtime>(
    app: AppHandle<R>,
    args: AuthStartWechatArgs,
    state: State<'_, AuthState>,
) -> Result<(), String> {
    let url = build_wechat_redirect_url(args.staging);
    start_oauth_flow(
        &app,
        args,
        &state,
        Region::Cn,
        "auth_start_wechat",
        "wechat",
        url,
    )
}

/// intl 版登录入口:GitHub OAuth(系统浏览器 → bridge → kaya-intl://)。
/// 复用 `AuthStartWechatArgs { staging }` wire shape,不新增 args struct。
#[tauri::command]
pub async fn auth_start_github<R: Runtime>(
    app: AppHandle<R>,
    args: AuthStartWechatArgs,
    state: State<'_, AuthState>,
) -> Result<(), String> {
    let url = build_github_redirect_url(args.staging);
    start_oauth_flow(
        &app,
        args,
        &state,
        Region::Intl,
        "auth_start_github",
        "github",
        url,
    )
}

/// intl 版登录入口:Google OAuth(系统浏览器 → /auth/kaya-bridge/google → kaya-intl://auth/google-callback)。
/// 复用 `AuthStartWechatArgs { staging }` wire shape,不新增 args struct。
#[tauri::command]
pub async fn auth_start_google<R: Runtime>(
    app: AppHandle<R>,
    args: AuthStartWechatArgs,
    state: State<'_, AuthState>,
) -> Result<(), String> {
    let url = build_google_redirect_url(args.staging);
    start_oauth_flow(
        &app,
        args,
        &state,
        Region::Intl,
        "auth_start_google",
        "google",
        url,
    )
}

/// 打开支付 / 续费页(系统浏览器,不再内嵌 webview)。
///
/// 落地页经 `/auth/login?next=/billing/checkout…` 中转(原因见
/// pricing_url 注释:website 服务器对 /billing/checkout 无 SPA
/// fallback,冷启动直达会 404):`args.plan` 有值直达收银台
/// (`?plan=<plan>&source=kaya`);无值只带 `?source=kaya`,页面
/// stash 回跳标记后弹回 `/#pricing` 让用户自选 plan。`source=kaya` 是
/// 支付完成后 deep-link 即时刷新的前提 —— 未登录用户经网站登录续跑下单
/// 时 sessionStorage 标记随 tab 存活,不受影响。
///
/// 支付完成后的同步三条路:website paid → `kaya(-intl|-dev)://billing/callback`
/// deep link 即时刷新(见 handle_billing_callback);窗口 focus 补刷;
/// 1h 后台 refresh 兜底(spec §4)。
#[tauri::command]
pub async fn auth_open_pricing<R: Runtime>(
    app: AppHandle<R>,
    args: AuthOpenPricingArgs,
    state: State<'_, AuthState>,
) -> Result<(), String> {
    app.opener()
        .open_url(
            pricing_url(state.region(), args.staging, args.plan.as_deref()),
            None::<&str>,
        )
        .map_err(|e| format!("open_url: {e}"))
}

/// 打开网页版用户中心(系统浏览器)—— 订阅管理 / 订单历史都在 `/console`。
#[tauri::command]
pub async fn auth_open_console<R: Runtime>(
    app: AppHandle<R>,
    args: AuthOpenConsoleArgs,
    state: State<'_, AuthState>,
) -> Result<(), String> {
    app.opener()
        .open_url(console_url(state.region(), args.staging), None::<&str>)
        .map_err(|e| format!("open_url: {e}"))
}

/// paste-token 兜底入口(Settings → 账户 → 高级)调这个 command 完成登录。
///
/// Round-137 顺序约定(spec §6.5):**先验证,后落盘;先落盘,后生效**。
/// args.access_token 不再使用(refresh 会签发新 token),仅为 wire 兼容保留。
///
/// 失败处理:
/// - 401(token 无效/已 revoke):清 keychain + snapshot,emit auth:login-failed
/// - 网络错误:不动 keychain,emit auth:login-failed
#[tauri::command]
pub async fn auth_complete_callback<R: Runtime>(
    app: AppHandle<R>,
    args: AuthCompleteCallbackArgs,
    state: State<'_, AuthState>,
) -> Result<EntitlementSnapshot, String> {
    // access_token 仅为 wire 兼容保留;rotate 出的新 token 才落 keychain。
    let _ = &args.access_token;
    // 2026-08-31 R2 review 修复:paste-token 也是一次新登录尝试,bump 登录
    // 代际作废旧 deep-link retry loop(与 logout / deep-link Tokens 分支
    // 同理)—— 否则扫码 loop 退避期间用户改走这里的 paste-token 兜底登录
    // 成功,旧 loop 醒后代际未 bump 照样 apply,把新登录静默覆盖回扫码
    // 账号(R1 代际修复要关的正是这类事故,paste 路径此前漏网)。必须在
    // 取 op_lock **之前** bump(同 logout:loop 拿到锁后先比对代际,本
    // 命令等锁期间 loop 的本次尝试照样能发现自己已作废、静默退出)。
    state.bump_login_generation();
    // 全程持有 op_lock:与 background refresh / logout 互斥。
    let _op_guard = state.op_lock.lock().await;
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let prev_user_id = state
        .snapshot
        .read()
        .await
        .as_ref()
        .map(|s| s.user_id.clone());
    let known_provider = match parse_intl_provider_arg(region, args.provider.as_deref()) {
        IntlProviderArg::Explicit(p) => Some(p),
        IntlProviderArg::AutoDetect => None,
        IntlProviderArg::Unspecified => peek_fresh_pending_login_provider(&state),
    };
    let initial_provider = normalize_auth_provider(region, known_provider);
    match fetch_user_via_refresh_with_provider(
        &args.refresh_token,
        region,
        staging,
        initial_provider,
    )
    .await
    {
        Ok((mut snap, new_at, new_rt)) => {
            let same_user = prev_user_id.as_deref() == Some(snap.user_id.as_str());
            let existing_persisted = state.persisted_provider.lock().clone();
            let preferred_for_identities = if same_user {
                existing_persisted.as_deref()
            } else {
                None
            };
            let need_identities = region == Region::Intl && known_provider.is_none();
            // 严格 rotation 后立即将 new_rt 写回 keychain，不因最长 5s 的 best-effort
            // `/user/identities` 查询而推迟新 refresh_token 落盘。
            let (stored, identities_provider) = if need_identities {
                tokio::join!(
                    store_tokens_async(region, staging, new_rt.clone()),
                    fetch_intl_provider_from_identities(&new_at, staging, preferred_for_identities)
                )
            } else {
                (
                    store_tokens_async(region, staging, new_rt.clone()).await,
                    None,
                )
            };
            let action = decide_callback_provider_action(
                region,
                known_provider,
                identities_provider,
                same_user,
                existing_persisted.as_deref(),
            );
            let provider_confirmed = match action {
                CallbackProviderAction::Confirmed(p) | CallbackProviderAction::KeepSameUser(p) => {
                    snap.provider = p.to_string();
                    true
                }
                CallbackProviderAction::UnconfirmedClearStale => {
                    snap.provider = normalize_auth_provider(region, None).to_string();
                    false
                }
                CallbackProviderAction::UnconfirmedNoop => region == Region::Cn,
            };
            let persisted = apply_refresh_success_prestored(
                &state,
                &snap,
                &new_at,
                &new_rt,
                region,
                staging,
                provider_confirmed,
                stored,
            )
            .await;
            match action {
                CallbackProviderAction::Confirmed(p) => {
                    persist_auth_provider_with_disk(&app, &state, region, p, persisted);
                }
                CallbackProviderAction::UnconfirmedClearStale => {
                    clear_persisted_provider_state_with_disk(&app, &state, persisted);
                }
                CallbackProviderAction::KeepSameUser(_)
                | CallbackProviderAction::UnconfirmedNoop => {}
            }
            if !persisted {
                // 2026-08-04 review:登录显示成功但 token 没落盘(Deny / 锁定)
                // —— 重启后必然登出,用户需要提前知道,emit warning 让前端
                // toast(自动 refresh 路径不提示,靠 unpersisted_rt 自愈)。
                let _ = app.emit("auth:login-warning", ());
            }
            // 登录成功,清掉 CSRF 标记(review 修复:残留标记会让之后的
            // 外部 deep link 被误判为 kaya 主动发起,警告失效)。
            // 注:不在此清 chat token 缓存 —— apply_refresh_success 已写
            // 新 token 到缓存(登录前旧缓存被覆盖),再清反而把新 token 清掉。
            *state.pending_login_since.lock() = None;
            *state.pending_login_provider.lock() = None;
            // emit 失败不 return Err:token 已落 keychain、snapshot 已生效,
            // emit 只影响事件通知;invoke 返回值才是前端的真信号。
            // 返回 Err 会让前端误 toast "token 无效"。
            if let Err(e) = app.emit("auth:logged-in", &snap) {
                eprintln!("[auth] emit auth:logged-in failed (login already applied): {e}");
            }
            Ok(snap)
        }
        Err(e) => {
            if e == RefreshError::Unauthorized {
                // 本路径是**登录尝试**(paste-token 换账号),与
                // `apply_refresh_unauthorized`(已建立会话 token 死亡:清
                // keychain + snapshot + emit logged-out)语义不同 —— 这里只
                // compare-then-clear keychain,不动 snapshot、不 emit
                // logged-out(两者共用 `should_clear_keychain_on_401` 判定)。
                //
                // compare-then-clear:只有 keychain 里的还是同一个死 token 才清。
                // 并发场景(粘贴的同时 deep-link 已 rotate 成功)下 keychain
                // 已是新 token,不能误清 —— 清了下次启动静默登出。
                let stored = load_refresh_token_async(region, staging).await.ok();
                if should_clear_keychain_on_401(stored, &args.refresh_token) {
                    let _ =
                        clear_tokens_if_matches_async(region, staging, args.refresh_token.clone())
                            .await;
                }
                // 401 时 snapshot 也不清:paste-token 是「重新登录」动作,用户
                // 预期切换账号;若此时已登录账号 A(snapshot=A),粘贴账号 B 的
                // token 401,清掉 snapshot=A 会把 A 的登录态误抹。保留旧
                // snapshot + emit login-failed(前端 toast)更友好 —— 旧会话
                // 不受影响,用户可重试或继续用 A。
            }
            let _ = app.emit("auth:login-failed", e.to_string());
            // 2026-08-31 R2 review 修复:登录尝试终态失败 = 登录有定论,
            // 「离线重试中」语义随之失效 —— 清 refresh_offline(幂等)。
            // 否则「boot 退避耗尽(offline=true)→ paste-token 登录失败 →
            // webview reload」后 auth_get_snapshot 会经 should_reemit_offline
            // 重发 auth:refresh-offline,误显「后台重试中」(前端同一事件
            // 已清 offlineRetrying,两侧对齐)。401 时服务端可达,离线标志
            // 更是必然陈旧。
            state.refresh_offline.store(false, Ordering::Relaxed);
            // 复审修复(2026-08-16):失败路径同样清 pending_login_since CSRF 标记 ——
            // 登录失败意味着没有 CSRF 合法的深链在途;保留 pending_login_provider
            // 线索(10min TTL,并在成功/logout/下次 auth_start_* 重置),避免首次
            // 粘贴失败重试时丢失刚发起的 Google/GitHub 登录方式提示。
            *state.pending_login_since.lock() = None;
            Err(e.to_string())
        }
    }
}

/// `apply_refresh_success_with_confirmation` 的完整结果。
/// `persisted` 保持原有 bool 语义（refresh_token 已落盘）；`applied` 表示
/// snapshot 已为当前账号 / 环境提交。账号或环境在 store await 期间切换时
/// 早退为 false，调用方不得把这种结果当作已生效的权益变化发布。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RefreshApplyOutcome {
    persisted: bool,
    applied: bool,
    changed: bool,
}

/// 权益字段是否实质变化（忽略每次 refresh 都会推进的 `verified_at`）。
/// 仅时间戳变化不发布 `auth:entitlement-updated`：前端按 `verified_at`
/// 判定权益变化并强刷目录，会在目录 401 → 换票成功 → 事件 → 强刷之间
/// 形成无界循环。
pub(crate) fn entitlement_changed(
    before: Option<&EntitlementSnapshot>,
    after: &EntitlementSnapshot,
) -> bool {
    let Some(before) = before else { return true };
    before.user_id != after.user_id
        || before.provider != after.provider
        || before.plan != after.plan
        || before.status != after.status
        || before.has_access != after.has_access
        || before.trial_started_at != after.trial_started_at
        || before.trial_expires_at != after.trial_expires_at
        || before.subscription_expires_at != after.subscription_expires_at
}

/// 顺序约定第 2/3 步:rotate 新 token 先落 keychain,再让 snapshot 生效。
/// keychain 写失败不阻断登录(内存 snapshot 本次进程可用,下周期重试),
/// 但 log 必须不含 token。
///
/// 返回 bool:true = refresh_token 已落盘;false = 写盘失败(未落盘,
/// `unpersisted_rt` 已记录恢复用)。登录路径(auth_complete_callback /
/// deep-link)据此决定是否 emit `auth:login-warning` —— 登录显示成功但
/// token 没落盘,重启后必然登出,用户需要提前知道;自动路径(background
/// tick / billing)不提示,靠 unpersisted_rt 自愈。
///
/// `staging` 由调用方透传(与本次 fetch 所用环境同一值),不在此处重读
/// `state.staging`:auth_start_wechat 不持 op_lock,理论上可在 fetch 与
/// 落盘之间翻转 staging —— 重读会把 A 环境签发的 token 写进 B 环境的
/// keychain namespace,下次启动跨环境 refresh → 401 → 误登出。
async fn apply_refresh_success(
    state: &State<'_, AuthState>,
    snap: &EntitlementSnapshot,
    new_access_token: &str,
    new_refresh_token: &str,
    region: Region,
    staging: bool,
) -> bool {
    apply_refresh_success_with_confirmation(
        state,
        snap,
        new_access_token,
        new_refresh_token,
        region,
        staging,
        true,
        None,
        async |token| store_tokens_async(region, staging, token).await,
    )
    .await
    .persisted
}

async fn apply_refresh_success_prestored(
    state: &AuthState,
    snap: &EntitlementSnapshot,
    new_access_token: &str,
    new_refresh_token: &str,
    region: Region,
    staging: bool,
    provider_confirmed: bool,
    stored: Result<(), String>,
) -> bool {
    apply_refresh_success_with_confirmation(
        state,
        snap,
        new_access_token,
        new_refresh_token,
        region,
        staging,
        provider_confirmed,
        None,
        async |_| stored,
    )
    .await
    .persisted
}

#[cfg(test)]
async fn apply_refresh_success_with(
    state: &AuthState,
    snap: &EntitlementSnapshot,
    new_access_token: &str,
    new_refresh_token: &str,
    region: Region,
    staging: bool,
    principal: Option<&ChatPrincipal>,
    store: impl AsyncFnOnce(String) -> Result<(), String>,
) -> RefreshApplyOutcome {
    apply_refresh_success_with_confirmation(
        state,
        snap,
        new_access_token,
        new_refresh_token,
        region,
        staging,
        true,
        principal,
        store,
    )
    .await
}

async fn apply_refresh_success_with_confirmation(
    state: &AuthState,
    snap: &EntitlementSnapshot,
    new_access_token: &str,
    new_refresh_token: &str,
    region: Region,
    staging: bool,
    provider_confirmed: bool,
    principal: Option<&ChatPrincipal>,
    store: impl AsyncFnOnce(String) -> Result<(), String>,
) -> RefreshApplyOutcome {
    let stored = store(new_refresh_token.to_string()).await;
    if let Some(principal) = principal {
        // 原命名空间仍须写回。当前环境或账号已切换时，不发布旧环境的实时投影。
        if !principal.owns_refresh_account(state).await
            || state.region() != region
            || state.staging.load(Ordering::Relaxed) != staging
        {
            return RefreshApplyOutcome {
                persisted: stored.is_ok(),
                applied: false,
                changed: false,
            };
        }
    }
    let persisted = match stored {
        Ok(()) => {
            // 写盘成功:任何先前未落盘的 rotate 遗愿已结算。
            *state.unpersisted_rt.lock() = None;
            true
        }
        Err(e) => {
            // 写盘失败(dev ad-hoc ACL 弹窗 / keychain 锁定 / iCloud 抖动):
            // 服务端已把旧 refresh_token rotate 死 —— keychain 里留的旧值
            // 下次 refresh 会 401 并触发 RevokeFamilyByUserApp(把 web 端也
            // 踢下线),compare-then-clear 又会把用户误登出。记下未落盘的
            // 新 rt:后续 401 / NoEntry 时用它重写 keychain 恢复会话,而
            // 不是清 keychain + logout(见 apply_refresh_unauthorized 的
            // recovery 分支)。只 log 不含 token。
            eprintln!("[auth] keychain write failed (tokens redacted): {e}");
            *state.unpersisted_rt.lock() = Some(new_refresh_token.to_string());
            false
        }
    };
    // review minor #4:refresh 端到端成功 = keychain 可用(读通 + 网络通)——
    // 重置连续读失败计数,防「成功读取后残留计数,下次一次失败即误判落定」。
    state.keychain_read_fail_streak.store(0, Ordering::Relaxed);
    // 2026-08-31 W4:refresh 成功 = 网络已恢复,清掉退避耗尽置位的
    // 「离线重试中」标志(幂等;手动 check / deep-link 登录成功也走这里,
    // 不经过 mark_boot_refresh_done)。
    state.refresh_offline.store(false, Ordering::Relaxed);
    let previous = state.snapshot.read().await.clone();
    let changed = entitlement_changed(previous.as_ref(), snap);
    state
        .replace_snapshot_with_confirmation(Some(snap.clone()), provider_confirmed)
        .await;
    *state.last_verified.write().await = Some(snap.verified_at);
    // round-138:统一写 chat token 缓存(与 chat_access_token 同源)——
    // background tick / check / callback / llm_chat 等所有 refresh 成功
    // 路径都让缓存持有最新签发的 token,避免「rotate 后旧 token 被吊销
    // 而缓存仍持有旧值」的窗口。chat_access_token 的缓存写改为经此路径,
    // 不再各自重复写。
    *state.chat_token_cache.lock() = Some((
        std::time::Instant::now(),
        new_access_token.to_string(),
        region,
        staging,
    ));
    RefreshApplyOutcome {
        persisted,
        applied: true,
        changed,
    }
}

/// compare-then-clear 的纯判定:只有 keychain 当前存的仍是那个 401 的死
/// token 才允许清。进程内并发已由 `AuthState::op_lock` 序列化,本判定保留
/// 作**跨进程**防御(best-effort):dev build 与 prod .app 共享同一
/// keychain service,两个进程的 op_lock 互不可见,dev 侧 401 在飞时
/// prod 侧可能已 rotate 成新 token,误清会让 prod 下次启动静默登出。
/// stored=None(其他路径先清了)同样不清。
///
/// ⚠️ 残留风险(已知,注释措辞按 review 修正,勿当成严格保证):
/// keyring 没有 CAS 原语,load → compare → clear 不是原子操作,跨进程
/// TOCTOU 窗口无法彻底消除 —— compare 通过后、clear 落盘前另一进程刚好
/// rotate 写入新 token 时,clear 仍会把新 token 一起删掉(后果是下次
/// 启动静默登出,重新登录即可恢复,不会误清别人)。窗口毫秒级且需
/// 跨进程并发 rotate 才触发,keyring crate 无原子 API 可关,接受残留。
fn should_clear_keychain_on_401(stored: Option<String>, failed: &str) -> bool {
    stored.as_deref() == Some(failed)
}

/// keychain 写失败 recovery 判定(纯函数):401 的 token 是我们上一轮 rotate
/// 后「未落盘」的旧值(unpersisted_rt 里持有更新版本)时,应重写恢复而非
/// compare-clear logout。`unpersisted == failed` 说明 401 的正是未落盘的新
/// rt(它自己死了)→ 不恢复,走正常清理。
fn should_recover_unpersisted_rt(unpersisted: Option<&str>, failed: &str) -> bool {
    match unpersisted {
        Some(new_rt) => new_rt != failed,
        None => false,
    }
}

/// keychain 读失败(Deny / 锁定等临时故障)连续发生时的落定阈值(2026-08-04
/// review):退避重试期间每轮都会再触发一次 keychain 弹窗,且
/// `boot_refresh_done` 永不置位 → ChatAuthGate 卡占位、主界面无前进入口。
/// 连续达到本阈值后按终态落定(终止退避;boot 场景落定到登录按钮),
/// 不再无限占位 + 弹窗风暴。成功读取 / NoEntry 时计数清零。
const KEYCHAIN_READ_FAIL_SETTLE_THRESHOLD: u8 = 2;

/// 纯判定:连续 keychain 读失败计数是否达到落定阈值。
fn should_settle_keychain_denied(streak: u8, threshold: u8) -> bool {
    streak >= threshold
}

/// 方案 A 落定契约(2026-08-04):keychain 连续 Deny 达阈值后**无条件**按
/// NoEntry 落定(清 snapshot + emit logged-out + 置 boot_refresh_done)——
/// 与是否有旧 snapshot 无关(参数仅为显式标注语义)。防回退成「有 snapshot
/// 就保留(方案 B)」。
fn settle_emits_logged_out_on_keychain_denied(_snapshot_present: bool) -> bool {
    true
}

/// 401 清理时 keychain 读结果的映射(纯函数):读成功 → 原值交给 compare;
/// NoEntry → None(无条目可比,跳过);读被拒 / 锁定等临时故障 → 按
/// 「keychain 里就是死 token」保守处理(Some(failed)),否则 401 + 读被拒
/// 会永久卡在「会话已更新,请重试」循环(见 apply_refresh_unauthorized 注释)。
fn stored_for_unauthorized_compare(
    read: Result<String, keyring::Error>,
    failed: &str,
) -> Option<String> {
    match read {
        Ok(t) => Some(t),
        Err(keyring::Error::NoEntry) => None,
        Err(e) => {
            eprintln!("[auth] 401 cleanup keychain read failed, treating as dead token: {e}");
            Some(failed.to_string())
        }
    }
}

/// 401 清理时 keychain 读是否「被拒 / 锁定等临时故障」(纯函数,review minor
/// #3):true → `apply_refresh_unauthorized` 跳过 unpersisted 重写与
/// clear_tokens(keychain 不可访问,写/删必然再弹窗且几乎必被拒)。仅非
/// NoEntry 的 Err 算 denied;Ok / NoEntry 不算。抽出锁该 gate 防重构误删。
fn is_keychain_read_denied(read: &Result<String, keyring::Error>) -> bool {
    matches!(read, Err(e) if !matches!(e, keyring::Error::NoEntry))
}

/// NoEntry 二次确认的重读间隔(毫秒)(2026-10-06 修复)。事故背景:updater
/// 原地替换 .app 后自动重启,Gatekeeper/securityd 正在评估新二进制的代码
/// 身份,评估窗口内(实测启动后 ~4s)syspolicyd 完成评估前 legacy
/// `SecKeychainFindGenericPassword` 对**已存在**的条目返回
/// errSecItemNotFound —— 条目从未被删(钥匙串 mdat 随 rotation 正常推进),
/// 是瞬时 miss。此前单次 NoEntry 直接按「真未登录」落定(no_entry_cleanup),
/// 把已登录用户误登出。现在命中 NoEntry 先按本表短延迟重读确认,全部仍
/// NoEntry 才落定。代价:真未登录用户 boot 落定延迟本表总和(≈4s)——
/// round-4 毫秒级落定的初衷是登录按钮及时出现,4s 仍在「即时」量级。
const NO_ENTRY_CONFIRM_DELAYS_MS: [u64; 2] = [1000, 3000];

/// NoEntry 二次确认的结果(refresh_once NoEntry 分支据此分流)。
#[derive(Debug)]
enum NoEntryConfirm {
    /// 重读拿到了 token(瞬时 miss 已过去)—— 按正常 refresh 继续。
    Recovered(String),
    /// 全部重读仍 NoEntry —— 真未登录,按既定 no_entry_cleanup 落定。
    Confirmed,
    /// 重读遇到非 NoEntry 错误(锁定 / 被拒)—— 不能当未登录落定(那是把
    /// keychain 故障误判),调用方走退避重试,下个周期再判。
    Inconclusive,
}

/// NoEntry 二次确认核心(读操作与延迟注入,测试用脚本化闭包驱动):
/// 依次按 `delays_ms` sleep 后重读;任一次 Ok 即 Recovered(不再消耗后续
/// 重读);非 NoEntry 错误立即 Inconclusive(不再重读,防弹窗风暴);全部
/// NoEntry 才 Confirmed。
async fn confirm_no_entry_with<F, Fut>(delays_ms: &[u64], read: &mut F) -> NoEntryConfirm
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<String, keyring::Error>>,
{
    for ms in delays_ms {
        tokio::time::sleep(std::time::Duration::from_millis(*ms)).await;
        match read().await {
            Ok(t) => return NoEntryConfirm::Recovered(t),
            Err(keyring::Error::NoEntry) => continue,
            Err(e) => {
                eprintln!(
                    "[auth] no-entry confirm read hit non-NoEntry error, treating as inconclusive: {e}"
                );
                return NoEntryConfirm::Inconclusive;
            }
        }
    }
    NoEntryConfirm::Confirmed
}

/// 生产包装:对真实 keychain 按 NO_ENTRY_CONFIRM_DELAYS_MS 做 NoEntry
/// 二次确认。
async fn confirm_no_entry(region: Region, staging: bool) -> NoEntryConfirm {
    let mut read = || load_refresh_token_async(region, staging);
    #[cfg(test)]
    let delays: &[u64] = if staging_tests::has_test_raw_store() {
        &[]
    } else {
        &NO_ENTRY_CONFIRM_DELAYS_MS
    };
    #[cfg(not(test))]
    let delays: &[u64] = &NO_ENTRY_CONFIRM_DELAYS_MS;
    confirm_no_entry_with(delays, &mut read).await
}

/// 401 统一处理(已建立会话路径:boot / background / 手动 refresh):
/// compare-then-clear 清 keychain + 清 snapshot + emit logged-out。零重试
/// —— 重放 revoked token 会触发账号服务端 family revoke。
///
/// 并发加固:若 keychain 里的 token 已被并发路径 rotate 成新 token(有
/// op_lock 后只剩跨进程场景),说明 401 的只是旧 token,新会话是有效的
/// —— 整条清理都跳过(连 snapshot / emit 也不动,否则会把新会话的 UI
/// 误登出),下个周期 refresh 会自愈 snapshot。
///
/// ⚠️ best-effort,非严格保证(review 修正措辞):跨进程场景下
/// load → compare → clear 存在 TOCTOU 残留窗口(keyring 无 CAS,见
/// `should_clear_keychain_on_401` 注释),无法彻底消除;窗口内被误清
/// 的后果是下次启动静默登出(可重新登录恢复),方向是 fail-safe。
///
/// 返回 true = 会话已终结(in-memory 清理 + emit logged-out;**keychain 清理
/// 可能因读被拒而跳过**,见 read_denied 分支 —— 死 token 残留到下次 keychain
/// 可用时由 NoEntry/401 自愈);false = 并发 rotate,跳过。调用方
/// (auth_check_entitlement)据此决定是报 session-expired 还是回当前
/// snapshot。
///
/// 与 `auth_complete_callback` 的 401 语义差异:`auth_complete_callback`
/// 是**登录尝试**(paste-token 换账号),401 只 compare-clear keychain,
/// 不动 snapshot(保留旧会话);本函数是**已建立会话**的 token 死亡,
/// 需要清 snapshot + emit logged-out 让 UI 进入未登录态。
///
/// `staging` 由调用方透传(与本次 fetch 所用环境同一值),不在此处重读
/// `state.staging` —— 与 `apply_refresh_success` 同一规则(round-3
/// review 修复):fetch 用 A 环境、401 清理时若 `auth_start_wechat` 刚
/// 翻转 staging,重读会读 B 环境 keychain → compare 不等 → 跳过清理
/// → A 环境死 token 残留(下次启动重放死 token,401 循环)。
/// 401 会话终结/幸免事件落 app_log(2026-08-23,prod 部署事故排查教训):
/// 此前只有 clear_tokens **失败**才记日志,成功清理与并发幸免只 eprintln
/// (安装版 .app 不可见)—— 用户被静默登出后「为什么被登出」零线索。
/// B-3 契约:只记 region/staging/outcome,不含 token / PII。
async fn log_unauthorized_outcome(region: Region, staging: bool, outcome: &str, level: &str) {
    let _ = kaya_core::app_log::io::append_line(
        "auth-unauthorized",
        level,
        serde_json::json!({
            "region": format!("{region:?}"),
            "staging": staging,
            "outcome": outcome,
        }),
    )
    .await;
}

async fn apply_refresh_unauthorized<R: Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AuthState>,
    failed_refresh_token: &str,
    region: Region,
    staging: bool,
) -> bool {
    // 2026-08-04 review:读被拒(Deny / 锁定)时不能当作 None(stored=None →
    // compare 不等 → 跳过清理 → 死 token + 旧 snapshot 残留,用户卡在
    // 「会话已更新,请重试」循环)。区分读结果:读成功/NoEntry → 走
    // compare-then-clear;读被拒 → 保守按死 token 处理,但**跳过写/删**
    // (见下方 read_denied 分支)。
    let read = load_refresh_token_async(region, staging).await;
    let read_denied = is_keychain_read_denied(&read);
    let stored = stored_for_unauthorized_compare(read, failed_refresh_token);
    if !should_clear_keychain_on_401(stored, failed_refresh_token) {
        eprintln!(
            "[auth] keychain already rotated by concurrent path, skipping unauthorized cleanup"
        );
        log_unauthorized_outcome(region, staging, "skipped_concurrent_rotate", "info").await;
        // review round-1:并发 rotate 场景不动 keychain / snapshot(新会话
        // 有效),但本进程的 chat_token_cache 仍属于旧 family —— 与
        // 「keychain 已被别人 rotate」的事实天然脱节,留着会让下次 chat
        // 继续拿旧 family 的 access_token(若服务端 rotate 连带吊销
        // access token → 401 死循环)。清掉让下次走 refresh 换新 JWT。
        *state.chat_token_cache.lock() = None;
        return false;
    }
    // 2026-08-04 review(minor #5):401 + 读被拒时跳过 unpersisted 重写与
    // clear_tokens —— keychain 已不可访问,写/删必然再触发弹窗且几乎必被拒,
    // 一次 401 处理会连弹多个对话框;直接走 in-memory 清理 + logged-out
    // (终态相同,死 token 残留到下次 keychain 可用时由 NoEntry/401 自愈)。
    if !read_denied {
        // keychain 写失败 recovery(见 apply_refresh_success 的 unpersisted_rt):
        // 401 的 token 是我们上一轮 rotate 之后遗留的旧值(写盘失败)而非真会话
        // 死亡 —— 重写未落盘的新 rt 恢复,而不是清 keychain + logout(那会触发
        // 「已登录用户被误登出 + web 端 family revoke」)。
        let unpersisted = state.unpersisted_rt.lock().clone();
        if let Some(new_rt) = unpersisted {
            if should_recover_unpersisted_rt(Some(&new_rt), failed_refresh_token)
                && store_tokens_async(region, staging, new_rt.clone())
                    .await
                    .is_ok()
            {
                *state.unpersisted_rt.lock() = None;
                // 不落地 chat_token_cache:它是旧 access token 的缓存,下轮
                // refresh 会拿新 rt 换新 access。清掉走完整 refresh 链。
                *state.chat_token_cache.lock() = None;
                eprintln!(
                    "[auth] recovered: re-persisted unpersisted rotated refresh_token after 401 (skipping logout)"
                );
                log_unauthorized_outcome(region, staging, "recovered_unpersisted_rt", "info").await;
                return false;
            }
            // 重写失败或 unpersisted 本身就是死的:清掉标记走下方正常清理
            // (logout 是 fail-safe 兜底,别让死 token 无限触发 family revoke)。
            *state.unpersisted_rt.lock() = None;
        }
        // 2026-08-04 review:clear_tokens 被拒(Deny / 锁定)会留下死 token ——
        // 记 app_log(下次启动重放该 token 会再 401,但至少可追踪,不再静默)。
        // 2026-08-23:成功路径同样记(此前静默,是「为什么被登出」的关键线索)。
        // 2026-10-21 统一条目:清理改 compare-then-clear —— 只清「仍是那个被
        // 拒的死 token」的现场;Ok(false) = 并发路径已 rotate 成新 token(读
        // 到 clear 之间的窗口),无需清也不报错,与 Ok(true) 同按成功处理。
        match clear_tokens_if_matches_async(region, staging, failed_refresh_token.to_string()).await
        {
            Err(e) => {
                eprintln!(
                    "[auth] unauthorized cleanup clear_tokens failed (dead token may remain): {e}"
                );
                let _ = kaya_core::app_log::io::append_line(
                    "auth-unauthorized",
                    "warn",
                    serde_json::json!({ "clear_tokens": "failed" }),
                )
                .await;
            }
            Ok(cleared) => {
                // Ok(false) = 读到 clear 之间的窗口内并发路径已 rotate 成新
                // token(实际未清),与「已清」分开记,事故排查不被误导
                // (2026-10-22 终审 Minor 4)。
                log_unauthorized_outcome(
                    region,
                    staging,
                    if cleared {
                        "cleared"
                    } else {
                        "cleared_noop_rotated"
                    },
                    "info",
                )
                .await;
            }
        }
    } else {
        eprintln!("[auth] 401 cleanup: keychain read denied — skipping write/delete, in-memory cleanup only");
        log_unauthorized_outcome(region, staging, "cleared_in_memory_only", "warn").await;
    }
    state.replace_snapshot(None).await;
    *state.last_verified.write().await = None;
    clear_persisted_provider_state(app, state);
    // review R3 W4(2026-09-01):401 = 服务端可达,refresh_offline(离线
    // 重试中)必然陈旧;会话清理落定处一并清掉 —— 否则 auth_check_entitlement
    // / chat_access_token / billing 三个不经 mark_boot_refresh_done 的
    // 调用点会让 offline 标志残留,reload 后误显「后台重试中」占位。
    state.refresh_offline.store(false, Ordering::Relaxed);
    // round-138:清 chat token 缓存 —— 否则死 token 会在 10min TTL 内
    // 反复命中,用户重试都拿已失效的 access_token。
    *state.chat_token_cache.lock() = None;
    // recovery 已判定失败/不适用:unpersisted_rt 一并清掉(会话终结)。
    *state.unpersisted_rt.lock() = None;
    let _ = app.emit("auth:logged-out", ());
    true
}

/// 网络错误的退避间隔(spec §7.1):1h 周期内最多 5 次,指数增长。
/// 2026-08-31 W4:deep-link 登录(`handle_deep_link_url` Tokens 分支)的
/// 网络类失败重试复用同一序列,总时长约束由
/// `network_retry_backoff_schedule_is_bounded` 测试锁死。
const NETWORK_RETRY_BACKOFF_SECS: [u64; 5] = [60, 120, 240, 480, 960];

/// boot / background / 手动 refresh 共用的单轮逻辑。
///
/// - 成功:rotation 写回 keychain + snapshot + emit `auth:entitlement-updated`
/// - 401:清 keychain + snapshot + emit `auth:logged-out`(零重试)
/// - NoEntry(无 token):先经 `confirm_no_entry` 短延迟重读确认(2026-10-06,
///   防 updater 替换后 Gatekeeper 评估窗口的瞬时 miss),确认仍无 token 才
///   清 snapshot + emit `auth:logged-out` 后返回 true(真未登录,终止退避
///   链;round-4 新增 emit,round-5 补清快照与日志,见分支内注释);重读
///   被拒/锁定时返回 false 走退避(不把 keychain 故障误判成未登录)
/// - 429/5xx/网络:log 后返回 false(调用方按退避表重试)
/// - 其他非 2xx(Fatal):log 后返回 true(**不重试** —— 重试即重放
///   同一 refresh_token;也不清 keychain,401 才是 token 死亡唯一信号)
///
/// 返回 true = 成功或终态(401/Fatal,都不该再重试);false = 可重试。
///
/// 全程持有 `op_lock`(load → fetch → apply 临界区互斥)。
async fn refresh_once<R: Runtime>(app: &AppHandle<R>, label: &str) -> bool {
    let state: State<'_, AuthState> = app.state();
    let _op_guard = state.op_lock.lock().await;
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let refresh = match load_refresh_token_async(region, staging).await {
        Ok(t) => {
            // 读取成功 = keychain 可用,连续失败计数清零。
            state.keychain_read_fail_streak.store(0, Ordering::Relaxed);
            t
        }
        // NoEntry = 真未登录:不用刷也不用重试(返回 true 终止退避链)。
        // round-4 review 修复:return 前 emit `auth:logged-out` —— 前端
        // ChatAuthGate 靠它把 settled 翻 true(区分「boot refresh 还在
        // 飞」与「真未登录」,否则冷启动登录门闪现/占位不落定,见
        // auth.ts settled 与 ChatAuthGate.tsx 注释)。对后台 1h tick 语义
        // 同样成立:keychain token 在 app 外被删时,清掉前端陈旧的已登录
        // UI。本来就没 token,不需要 compare-then-clear(401 路径才要防
        // 并发 rotate 误清新会话)。
        // round-5 review 修复:emit 前同步清 snapshot / last_verified,
        // 与 401 路径(apply_refresh_unauthorized)对齐 —— 两条「会话
        // 终结」路径必须对称。否则用户在 OS keychain 手动删条目后,每轮
        // tick 都走 NoEntry(永不 401、永不清快照),后端硬门
        // require_login 在进程存活期内按缓存快照继续放行
        // chat(最长到 subscription_expires_at)。安全性:NoEntry 是
        // 确定性「条目不存在」,keychain 临时故障走下方 Err(e) 重试
        // 分支,不受影响。
        // 2026-10-06 修订:NoEntry 不再是「单次命中即落定」—— updater 原地
        // 替换 .app 后 Gatekeeper/securityd 评估新二进制代码身份的窗口内,
        // keychain 读会对已存在条目瞬时返回 errSecItemNotFound。落定前先经
        // confirm_no_entry 短延迟重读确认(见 NO_ENTRY_CONFIRM_DELAYS_MS
        // 事故注释),全部重读仍 NoEntry 才按真未登录清理。
        // 2026-08-04 review:NoEntry 命中先清零连续失败计数。
        Err(keyring::Error::NoEntry) => {
            state.keychain_read_fail_streak.store(0, Ordering::Relaxed);
            // 2026-08-04 review:先尝试 unpersisted_rt recovery —— 上一轮
            // rotate 后 keychain 写失败(写被拒 / 抖动)会留下未落盘的新 rt,
            // 而 keychain 里的旧 token 已被服务端 rotate 死。直接清 snapshot
            // + logged-out 会把刚登录的用户误登出(round-7 的 10s 宽限只防
            // 竞态窗口,1h tick 或 10min chat refresh 之后照样清)。重写成功
            // 则用新 rt 继续 refresh,与 chat_access_token 的 NoEntry recovery
            // 同一策略。
            let unpersisted = state.unpersisted_rt.lock().clone();
            if let Some(new_rt) = unpersisted {
                if store_tokens_async(region, staging, new_rt.clone())
                    .await
                    .is_ok()
                {
                    *state.unpersisted_rt.lock() = None;
                    eprintln!(
                        "[auth] {label} refresh: recovered unpersisted rotated rt on NoEntry"
                    );
                    new_rt
                } else {
                    *state.unpersisted_rt.lock() = None;
                    eprintln!(
                        "[auth] {label} refresh: unpersisted rt re-write failed, falling back to no-entry handling"
                    );
                    return no_entry_cleanup(app, &state, label, region, staging).await;
                }
            } else {
                // 2026-10-06 修复:NoEntry 二次确认 —— updater 原地替换 .app
                // 后 Gatekeeper 评估窗口内 keychain 读会对已存在条目瞬时返回
                // errSecItemNotFound,单次命中即落定会误登出(见
                // NO_ENTRY_CONFIRM_DELAYS_MS)。Recovered 即按正常 refresh
                // 继续;Inconclusive(重读被拒/锁定)返回 false 走退避重试,
                // 不把 keychain 故障误判成未登录。
                match confirm_no_entry(region, staging).await {
                    NoEntryConfirm::Recovered(t) => t,
                    NoEntryConfirm::Confirmed => {
                        return no_entry_cleanup(app, &state, label, region, staging).await;
                    }
                    NoEntryConfirm::Inconclusive => return false,
                }
            }
        }
        // review 修复:其他 keychain 错误(锁定/临时故障)不能再当
        // 「没登录」静默 return true —— 那会把已登录用户挡在 chat 硬门
        // 外直到下个 1h 周期。记日志并返回 false,走退避表重试。
        // 2026-08-04 review:连续失败达到阈值后按终态落定(见
        // KEYCHAIN_READ_FAIL_SETTLE_THRESHOLD / should_settle_keychain_denied),
        // 不再无限占位 + 弹窗风暴。
        Err(e) => {
            // saturating_add 防 u8 溢出(review minor #4:长时间后台拒绝
            // 会在 ~255 处环绕归零,绕过阈值)。
            let _ = state.keychain_read_fail_streak.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |c| Some(c.saturating_add(1)),
            );
            let streak = state.keychain_read_fail_streak.load(Ordering::Relaxed);
            if should_settle_keychain_denied(streak, KEYCHAIN_READ_FAIL_SETTLE_THRESHOLD) {
                eprintln!(
                    "[auth] {label} refresh keychain read denied {streak}x — settling to terminal state"
                );
                // 2026-08-04 方案 A:**无条件**按 NoEntry 语义落定(与是否有
                // 旧 snapshot 无关)—— 清 snapshot + emit logged-out + 置
                // boot_refresh_done。已登录用户 Deny 两次会被误落定成未登录,
                // 但立刻看到登录按钮 + 后台周期可能自愈;好过「已登录却长时间
                // settled=false 无限占位(AccountChip / ChatAuthGate 同时空
                // 占位)」。`settle_emits_logged_out_on_keychain_denied` 锁该
                // 契约,防回退成方案 B(有 snapshot 就保留)。
                // review minor #10:settle_emits_* 契约是 snapshot 无关(恒
                // true),不再 clone 整个 snapshot 喂被忽略的参数 —— 读 is_some
                // 即可。review minor #7:落定是「为什么我被登出」的最关键支持
                // 线索,记 app_log(其余新失败路径 logout/401 都有 app_log)。
                if settle_emits_logged_out_on_keychain_denied(state.snapshot.read().await.is_some())
                {
                    state.replace_snapshot(None).await;
                    *state.last_verified.write().await = None;
                    *state.chat_token_cache.lock() = None;
                    *state.unpersisted_rt.lock() = None;
                    let _ = kaya_core::app_log::io::append_line(
                        "auth-settle",
                        "warn",
                        serde_json::json!({ "reason": "keychain_read_denied", "streak": streak }),
                    )
                    .await;
                    let _ = app.emit("auth:logged-out", ());
                }
                return true;
            }
            eprintln!("[auth] {label} refresh keychain read failed (will retry per backoff): {e}");
            return false;
        }
    };
    let existing_persisted = state.persisted_provider.lock().clone();
    let provider = normalize_auth_provider(region, existing_persisted.as_deref());
    match fetch_user_via_refresh_with_provider(&refresh, region, staging, provider).await {
        Ok((snap, new_at, new_rt)) => {
            let snap = complete_session_refresh(
                app,
                &state,
                snap,
                &new_at,
                &new_rt,
                region,
                staging,
                existing_persisted.as_deref(),
            )
            .await;
            eprintln!(
                "[auth] {label} refresh OK: region={region:?} staging={staging} plan={:?} status={:?}",
                snap.plan, snap.status
            );
            let _ = app.emit("auth:entitlement-updated", &snap);
            true
        }
        Err(RefreshError::Unauthorized) => {
            eprintln!(
                "[auth] {label} refresh 401 — staging={staging} token dead, attempting cleanup (may skip if concurrently rotated)"
            );
            apply_refresh_unauthorized(app, &state, &refresh, region, staging).await;
            true
        }
        Err(RefreshError::Network(e)) => {
            eprintln!(
                "[auth] {label} refresh network error (will retry per backoff): staging={staging} {e}"
            );
            false
        }
        Err(RefreshError::Fatal(e)) => {
            // 白名单外 status(400/403/404/…):不重试(重试 = 重放同一
            // refresh_token)、不清 keychain,等下个周期自愈。
            eprintln!(
                "[auth] {label} refresh rejected (no retry, keychain kept): staging={staging} {e}"
            );
            true
        }
    }
}

/// NoEntry 分支的统一清理(2026-08-04 review 提取,refresh_once 与 NoEntry
/// recovery 失败路径共用):round-7 宽限(快照极近)时跳过清理防抢登录态;
/// 否则清 snapshot / last_verified / unpersisted_rt + emit logged-out。
/// 返回 true(NoEntry 是终态,终止退避链)。
async fn no_entry_cleanup<R: Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AuthState>,
    label: &str,
    region: Region,
    staging: bool,
) -> bool {
    // round-7 review 修复:冷启动竞态下 deep-link 登录成功但 store_tokens
    // 失败时,apply_refresh_success 已把 snapshot 落内存;后续 boot/
    // background NoEntry 命中若直接清 snapshot + emit logged-out,会把
    // 刚生效的登录态抢走(用户视角:「登录成功→被登出」)。当前 snapshot
    // 极近(数秒内)说明是这种情况,跳过清理,留给下个 tick 自行判定;
    // 否则按既定清理 + emit(防「keychain 外部删条目后永不清快照」的硬门
    // 失效场景)。
    let snap = state.snapshot.read().await.clone();
    if should_skip_clear_on_no_entry(snap.as_ref(), chrono::Utc::now()) {
        eprintln!(
            "[auth] {label} refresh: no token in keychain but snapshot was set within {RECENT_SNAPSHOT_GRACE_SECS}s — skipping clear to avoid stealing a just-applied session (keychain write may have failed; will retry next tick)"
        );
        return true;
    }
    state.replace_snapshot(None).await;
    *state.last_verified.write().await = None;
    *state.unpersisted_rt.lock() = None;
    clear_persisted_provider_state(app, state);
    eprintln!(
        "[auth] {label} refresh: no token in keychain — cleared cached snapshot, emitting logged-out"
    );
    // 2026-08-23:NoEntry 落定同样落 app_log(与 401 路径对称)—— 此前
    // 静默,token 在进程外死亡(401 清理后 / 外部删条目)时每个 tick 走
    // 这里,是「为什么被登出」排查链上唯一可见的重复信号。
    // 2026-10-06:payload 补 region/staging(与 auth-unauthorized 同
    // 口径)—— 多环境部署下缺这两字段无法定位是哪条环境线的会话。
    let _ = kaya_core::app_log::io::append_line(
        "auth-settle",
        "info",
        serde_json::json!({
            "reason": "no_entry",
            "label": label,
            "region": format!("{region:?}"),
            "staging": staging,
        }),
    )
    .await;
    let _ = app.emit("auth:logged-out", ());
    true
}

/// refresh_once + 网络错误时按 NETWORK_RETRY_BACKOFF_SECS 退避重试
/// (60+120+240+480+960 ≈ 31min)。boot / 周期 tick 共用:boot 网络抖动
/// 按退避表重试,不会把 snapshot=None 锁到下一个 1h 周期。每次重试独立
/// 获取 op_lock,sleep 期间不持锁(logout / 手动 check 可插入)。
///
/// round-5 review 修复:refresh_once 返回 true(成功 / NoEntry / 401 /
/// Fatal,皆为终态)时置 `boot_refresh_done` —— 前端 settled 的 pull 式
/// 落定信号(auth_get_snapshot 据此重发 logged-out,见该命令注释)。
/// 网络错误退避重试期间保持 false:此时无法区分「已登录但断网」与
/// 「真未登录」,重发会把断网用户误落定(与「断网时 ChatAuthGate 保持
/// 占位」的取舍一致);5 次退避全部失败同样保持 false,等下个 1h 周期。
/// background tick 重复置位无害(幂等 true)。
async fn refresh_with_backoff<R: Runtime>(app: &AppHandle<R>, label: &str) {
    if refresh_once(app, label).await {
        mark_boot_refresh_done(app);
        return;
    }
    for secs in NETWORK_RETRY_BACKOFF_SECS {
        tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
        if refresh_once(app, label).await {
            mark_boot_refresh_done(app);
            return;
        }
    }
    // 2026-08-31 review 修复(W4):退避全部耗尽(网络类错误)—— 此前
    // 耗尽后 boot_refresh_done 保持 false 且无任何对外信号,snapshot
    // 最长 1h 为 None,ChatAuthGate 无声卡占位。这里置 refresh_offline
    // + emit `auth:refresh-offline`,前端据此显示「网络异常,后台重试
    // 中」+ 手动重试按钮(触发 auth_check_entitlement);1h tick 与
    // focus 补刷新自愈路径不变,任一路径成功经 apply_refresh_success /
    // mark_boot_refresh_done 清标志。
    let state: State<'_, AuthState> = app.state();
    state.refresh_offline.store(true, Ordering::Relaxed);
    eprintln!("[auth] {label} refresh backoff exhausted — offline, background retry continues");
    let _ = app.emit("auth:refresh-offline", ());
}

/// 置 `boot_refresh_done` 终态标志(round-5)。置位时机见
/// `refresh_with_backoff` 注释 —— 只在 refresh_once 返回 true 时调用。
fn mark_boot_refresh_done<R: Runtime>(app: &AppHandle<R>) {
    let state: State<'_, AuthState> = app.state();
    state.boot_refresh_done.store(true, Ordering::Relaxed);
    // 2026-08-31 W4:终态到达 = 退避链已结束,清掉耗尽置位的 offline
    // 标志(幂等;401/NoEntry/Fatal 落定同样经过这里)。
    state.refresh_offline.store(false, Ordering::Relaxed);
}

/// 强制刷新 entitlement（用户手动点「刷新订阅」按钮）。
/// 全程持有 `op_lock`,与 background tick / logout 互斥(防双发 rotate)。
#[tauri::command]
pub async fn auth_check_entitlement<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AuthState>,
) -> Result<EntitlementSnapshot, String> {
    let _op_guard = state.op_lock.lock().await;
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let refresh = load_refresh_token_async(region, staging)
        .await
        .map_err(|e| format!("keychain get refresh: {e}"))?;
    let existing_persisted = state.persisted_provider.lock().clone();
    let provider = normalize_auth_provider(region, existing_persisted.as_deref());
    match fetch_user_via_refresh_with_provider(&refresh, region, staging, provider).await {
        Ok((snap, new_at, new_rt)) => {
            let snap = complete_session_refresh(
                &app,
                &state,
                snap,
                &new_at,
                &new_rt,
                region,
                staging,
                existing_persisted.as_deref(),
            )
            .await;
            // emit 失败不 return Err(与 auth_complete_callback 对齐):token
            // 已落 keychain、snapshot 已生效,invoke 返回值才是前端的真信号。
            if let Err(e) = app.emit("auth:entitlement-updated", &snap) {
                eprintln!(
                    "[auth] emit auth:entitlement-updated failed (refresh already applied): {e}"
                );
            }
            Ok(snap)
        }
        Err(RefreshError::Unauthorized) => {
            if apply_refresh_unauthorized(&app, &state, &refresh, region, staging).await {
                // 真清理了 —— 会话已死。不带 `entitlement:` 前缀:该前缀是
                // 后端硬门(require_login / require_paid_access)的 grep 契约,这里不是
                // 硬门错误,误用前缀会让前端误进硬门分支。
                Err("session expired, please log in again".to_string())
            } else {
                // 并发路径已 rotate(跨进程场景):旧 token 死了但新会话
                // 有效,回当前 snapshot 而非误报 session expired。
                match state.snapshot.read().await.clone() {
                    Some(snap) => Ok(snap),
                    None => Err("session expired, please log in again".to_string()),
                }
            }
        }
        // 429/5xx/网络(可退避)与白名单外 status(Fatal,不可重试)对
        // 手动 check 都同样向上报错 —— 区别只在自动路径(refresh_once)
        // 的重试策略,这里没有重试循环。
        Err(RefreshError::Network(e) | RefreshError::Fatal(e)) => Err(e),
    }
}

/// `auth_get_snapshot` 是否重发 `auth:logged-out` 的纯判定(round-5
/// review 修复):仅在「无缓存快照」且「boot 刷新链已到终态」时重发。
/// 有 snapshot 时前端本就有登录态,重发会误清;boot 未终态(网络错误
/// 退避中)时无法区分断网与真未登录,重发会把断网的已登录用户误落定
/// 成未登录。
fn should_reemit_logged_out(snapshot_is_none: bool, boot_refresh_done: bool) -> bool {
    snapshot_is_none && boot_refresh_done
}

/// `auth_get_snapshot` 是否重发 `auth:refresh-offline` 的纯判定(2026-08-31
/// W4,与 should_reemit_logged_out 同型):仅在「无缓存快照」且「boot 链
/// 未到终态」且「退避耗尽标志已置位」时重发。Tauri 事件无 replay ——
/// 耗尽时刻的 emit 可能因 webview reload / 重建而丢失,前端重新 init
/// 走 auth_get_snapshot 时这里补发一次。有 snapshot 时 offline 标志对
/// UI 无意义(gate 已放行),不重发。
fn should_reemit_offline(snapshot_is_none: bool, boot_refresh_done: bool, offline: bool) -> bool {
    snapshot_is_none && !boot_refresh_done && offline
}

/// round-7 review:NoEntry 清理的「近期 snapshot 宽限」窗口(秒)。
/// 见 refresh_once NoEntry 分支注释。
const RECENT_SNAPSHOT_GRACE_SECS: i64 = 10;

/// round-7 review 纯函数:判断 NoEntry 命中时是否应跳过清理 snapshot。
/// 仅在 snapshot 非 None 且 verified_at 距今 ≤ `RECENT_SNAPSHOT_GRACE_SECS`
/// 时返回 true,避免抢走刚 apply 的登录态(典型场景:deep-link 登录
/// 成功但 store_tokens 失败 → 后续 NoEntry 命中)。无 snapshot 或 snapshot
/// 陈旧时返回 false —— 后者保证「keychain 外部删条目后永不清理」的安全
/// 兜底仍生效。
fn should_skip_clear_on_no_entry(
    snap: Option<&EntitlementSnapshot>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    snap.map(|s| (now - s.verified_at).num_seconds().abs() <= RECENT_SNAPSHOT_GRACE_SECS)
        .unwrap_or(false)
}

/// 内置 chat(yunhou `/chat` 代理)用的 access_token 获取口。
///
/// 不读 keychain 里存的老 access_token —— JWT 只有 15 分钟 TTL,而
/// background refresh 周期是 1h,存的值大概率已过期。这里每次调用都
/// 走一遍 `/auth/refresh`(持 op_lock,与 background tick / logout / 手动
/// check 互斥,防双发 rotate 触发 family revoke),拿到新鲜 token 后
/// 同步把新 snapshot / 新 token 落位(`apply_refresh_success`),顺带让
/// entitlement 缓存保持新鲜。
///
/// 与 `auth_check_entitlement` 共享错误语义:401 → compare-then-clear
/// 清理 + `entitlement:` 前缀错误(前端 runAgent grep 该前缀弹登录引导);
/// Network / Fatal → 原样上抛。
///
/// `force`(W5,2026-08-25):false = 常规路径(走 10min 内存缓存);
/// true = 绕过缓存强制 /auth/refresh —— 401 重放路径专用(服务端黑名单/
/// suspend 提前作废 JWT 时,缓存里的 token 已死,缓存窗口内每轮都 401,
/// 必须拿新签发的 token)。refresh 成功后照常写缓存(下次常规调用受益);
/// force 除跳过缓存命中外无其他副作用差异(refresh 本身与常规 miss 路径
/// 完全同构,持 op_lock 防并发 rotate)。
pub(crate) async fn chat_access_token_for_scope<R: Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AuthState>,
    staging: bool,
    force: bool,
    scope: kaya_core::net::proxy::ProxyScope,
) -> Result<String, String> {
    chat_access_token_typed_for_scope(app, state, staging, force, scope)
        .await
        .map_err(|fail| fail.text)
}

/// `chat_access_token` 的失败**类别**(不外泄上游原文)。
///
/// 上游 / keychain 的原始错误串可能带路径、用户内容或服务端内部信息,
/// **绝不能**直接展示给用户或写进日志 / 状态 DTO。消费方(如云端用量
/// 上传器)只按类别决定行为:
///
/// - [`Self::Unauthorized`]:会话失效 / 未登录 / 订阅过期 ⇒ 等下一次登录
///   态变化再试(不必停自动重试);
/// - [`Self::Network`]:网络 / 传输层失败 / 超时 / keychain 临时故障 ⇒
///   可重试(退避阶梯);
/// - [`Self::Permanent`]:其它本地永久错误 ⇒ 不可重试。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatTokenErrorKind {
    /// 需要重新登录(会话失效 / 未登录 / 订阅过期)。
    Unauthorized,
    /// 网络 / 传输层失败 / 超时 / 临时本地故障(可重试)。
    Network,
    /// 其它本地永久错误(不可重试)。
    Permanent,
}

/// 类型化的取 token 失败 = 类别 + 原文。
///
/// 原文只在本机内部流转(与既有 `chat_access_token` 的错误串一致);
/// 面向用户的表面**只允许**用 [`ChatTokenErrorKind`]。
#[derive(Clone, Debug)]
pub struct ChatTokenFailure {
    /// 失败类别(消费方按它决定重试策略)。
    pub kind: ChatTokenErrorKind,
    /// 原始错误文本(**只留在本机**,不外泄)。
    pub text: String,
}

impl ChatTokenFailure {
    fn new(kind: ChatTokenErrorKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }
}

/// [`chat_access_token_for_scope`] 的类型化变体(错误带类别)。
///
/// 语义与 `chat_access_token` 逐字相同(同一份实现),只是失败时额外给
/// 出类别 —— 让「后台旁路任务」(如云端用量上传器)能区分「网络抖动」
/// 与「会话失效」,而不是把所有失败一律当成永久错误停掉自动重试。
/// 各业务发起的令牌刷新跟随该业务出口范围。
pub(crate) async fn chat_access_token_typed_for_scope<R: Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AuthState>,
    staging: bool,
    force: bool,
    scope: kaya_core::net::proxy::ProxyScope,
) -> Result<String, ChatTokenFailure> {
    chat_access_token_checked(app, state, staging, force, scope, None).await
}

pub(crate) async fn builtin_chat_token_for_principal<R: Runtime>(
    app: &AppHandle<R>,
    principal: Arc<ChatPrincipal>,
    rejected: Option<String>,
    scope: kaya_core::net::proxy::ProxyScope,
    authority: kaya_core::net::proxy::SendGate,
) -> Result<String, String> {
    let app = app.clone();
    let (waiter, live) = kaya_core::net::proxy::SendWaiter::new();
    let authority: kaya_core::net::proxy::SendGate = Arc::new(move |send| {
        kaya_core::net::proxy::with_send_authority(Some(&live), || authority(send)).unwrap_or(false)
    });
    let result = tokio::spawn(async move {
        chat_access_token_checked(
            &app,
            &app.state(),
            principal.staging,
            rejected.is_some(),
            scope,
            Some((&principal, rejected.as_deref(), &authority)),
        )
        .await
        .map_err(|failure| failure.text)
    })
    .await
    .map_err(|_| CHAT_SEND_REVOKED.to_string())?;
    drop(waiter);
    result
}

async fn chat_access_token_checked<R: Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AuthState>,
    staging: bool,
    force: bool,
    scope: kaya_core::net::proxy::ProxyScope,
    binding: Option<(
        &ChatPrincipal,
        Option<&str>,
        &kaya_core::net::proxy::SendGate,
    )>,
) -> Result<String, ChatTokenFailure> {
    let region = state.region();
    let validate_binding = || {
        if binding.is_none_or(|(principal, _, _)| principal.with_current(state, &mut || {})) {
            Ok(())
        } else {
            Err(ChatTokenFailure::new(
                ChatTokenErrorKind::Unauthorized,
                BUILTIN_PRINCIPAL_CHANGED,
            ))
        }
    };
    // round-138:短 TTL 缓存 —— 高频对话不每轮 refresh+rotate(每轮两次
    // keychain 写 + 一次服务端 rotate,频率放大几十倍)。JWT TTL 15min,
    // 缓存 10min 留 5min 余量。缓存命中不持 op_lock(纯内存读);
    // 过期才走 refresh(持 op_lock 防并发 rotate)。
    // 注意:缓存期间 entitlement 快照不再每轮刷新 —— 入口硬门
    // (require_login / require_paid_access)仍读缓存快照,判定延迟
    // ≤10min(与既有 1h 后台周期同一量级,可接受)。
    //
    // 命中条件 = TTL 未过 **且 JWT exp 未到**(`jwt_exp_unix` 只读 payload
    // 不验签):若服务端把 access TTL 缩到 ≤10min,缓存内 token 会在 TTL
    // 内自然失效,命中会拿到死 token 反复 401 —— exp 检查让缓存与
    // 服务端实际 TTL 联动。服务端黑名单/suspend 使已签发 JWT 提前失效
    // 的场景无法用 exp 判断,残留窗口 ≤10min 后自愈(下次 refresh 401
    // → apply_refresh_unauthorized 清缓存 + 引导重新登录)。
    const CHAT_TOKEN_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(600);
    // force(401 重放路径)跳过缓存命中检查 —— 缓存里的正是刚被拒的死 token。
    let cached_token = || {
        if let Some((at, cached, cached_region, cached_staging)) =
            state.chat_token_cache.lock().as_ref()
        {
            if *cached_region == region
                && *cached_staging == staging
                && at.elapsed() < CHAT_TOKEN_CACHE_TTL
                && !jwt_expired(cached)
                && (!force
                    || binding
                        .and_then(|(_, rejected, _)| rejected)
                        .is_some_and(|rejected| rejected != cached))
            {
                return Some(cached.clone());
            }
        }
        None
    };
    if binding.is_none() {
        if let Some(cached) = cached_token() {
            return Ok(cached);
        }
    }

    let _op_guard = state.op_lock.lock().await;
    // double-check:缓存过期瞬间两个并发 llm_chat 同时 miss,第一个拿到
    // op_lock refresh 完成写缓存后,第二个不重查会再打一次 refresh(后果
    // 仅多一次 rotate,op_lock 已保证无同 rt 并发重放 —— 但重查是免费的)。
    // force 时同样跳过(重查命中的仍是死 token,直接走 refresh)。
    validate_binding()?;
    let send_authority = binding.map(|(_, _, authority)| authority);
    if send_authority.is_some_and(|authority| !authority(&mut || {})) {
        return Err(ChatTokenFailure::new(
            ChatTokenErrorKind::Network,
            CHAT_SEND_REVOKED,
        ));
    }
    if let Some(cached) = cached_token() {
        validate_binding()?;
        return Ok(cached);
    }
    // 前缀 `entitlement:` 是前端 runAgent 的 grep 契约(弹登录引导 toast):
    // 快照可能仍有效(require_login 放行了)但 keychain 已被
    // 外部清理(手动清 keychain / 另一实例 logout)—— 此时 refresh 拿
    // 不到 token,必须让前端引导重新登录,否则用户看到裸 keychain 错误。
    //
    // staging 由调用方透传(llm_chat 已读一次构造 base_url)——与
    // apply_refresh_success 的既有惯例一致,避免函数内二次读取在
    // dev/prod 切换瞬间与 base_url 来源错位。
    let stored = load_refresh_token_async(region, staging).await;
    validate_binding()?;
    let refresh = match stored {
        Ok(t) => t,
        Err(keyring::Error::NoEntry) => {
            // keychain 无条目。按优先级:
            // ① 上一轮 rotate 未落盘(unpersisted_rt)且能重写 → 恢复会话,
            //    用新 rt 继续 refresh(store_tokens 写失败的竞态自愈);
            // ② snapshot 刚被本进程 apply(10s 宽限,round-7 规则)→ 不清,
            //    返回「会话已更新,请重试」(下次 refresh 会重写 keychain);
            // ③ 否则真未登录 / keychain 被外部清理 → 清 snapshot + emit
            //    logged-out,让 ChatAuthGate 落定未登录(与 refresh_once
            //    NoEntry 分支对称 —— 不清的话「UI 显示已登录但 chat 被挡」
            //    的半登录态最长挂 1h)。
            // 2026-10-07 review 修复:③ 落定前先过 confirm_no_entry 二次确认
            // (与 refresh_once 2026-10-06 修复同型)—— updater 原地替换 .app
            // 后 Gatekeeper 评估窗口内 keychain 读对已存在条目瞬时返回
            // errSecItemNotFound;boot 时 channel/remote auto-start 也会调本
            // 函数,单次命中即清会把已登录用户误登出。Recovered → 用重读到的
            // token 继续正常 refresh;Inconclusive(重读被拒/锁定)→ 瞬时
            // 错误上抛(不带 entitlement: 前缀,不清状态、不弹登录引导)。
            let unpersisted = state.unpersisted_rt.lock().clone();
            if let Some(new_rt) = unpersisted {
                if store_tokens_async(region, staging, new_rt.clone())
                    .await
                    .is_ok()
                {
                    *state.unpersisted_rt.lock() = None;
                    eprintln!("[auth] chat_access_token: recovered unpersisted rt on NoEntry");
                    new_rt
                } else {
                    *state.unpersisted_rt.lock() = None;
                    eprintln!(
                        "[auth] chat_access_token: unpersisted rt re-write failed, falling back to no-entry handling"
                    );
                    return Err(ChatTokenFailure::new(
                        ChatTokenErrorKind::Unauthorized,
                        format!(
                            "entitlement: {}",
                            handle_chat_access_no_entry(app, state).await
                        ),
                    ));
                }
            } else {
                match confirm_no_entry(region, staging).await {
                    NoEntryConfirm::Recovered(t) => t,
                    NoEntryConfirm::Confirmed => {
                        return Err(ChatTokenFailure::new(
                            ChatTokenErrorKind::Unauthorized,
                            format!(
                                "entitlement: {}",
                                handle_chat_access_no_entry(app, state).await
                            ),
                        ));
                    }
                    NoEntryConfirm::Inconclusive => {
                        return Err(ChatTokenFailure::new(
                            ChatTokenErrorKind::Network,
                            "keychain get refresh (transient): no-entry confirm inconclusive"
                                .to_string(),
                        ));
                    }
                }
            }
        }
        Err(e) => {
            // keychain 临时故障(锁定 / ACL)—— 不是「未登录」。不带
            // entitlement: 前缀,走普通错误路径,不清状态、不弹登录引导
            // (load_refresh_token 的文档契约:调用方必须区分 NoEntry 与
            // 临时故障,refresh_once 已遵守,这里对齐)。
            // 类别 = **临时**(可重试):keychain 锁定 / ACL 故障常是暂时的。
            return Err(ChatTokenFailure::new(
                ChatTokenErrorKind::Network,
                format!("keychain get refresh (transient): {e}"),
            ));
        }
    };
    validate_binding()?;
    // 捕获于实际持钥匙串读后，避免已撤销的令牌在 HTTP 构造期排队后发出。
    let credential_authority: Option<kaya_core::net::proxy::SendGate> =
        if let Some(authority) = send_authority {
            let checked_refresh = refresh.clone();
            let ticket = tokio::task::spawn_blocking(move || {
                let ticket = crate::secret_tauri::capture_credential_version_ticket();
                load_refresh_token(region, staging)
                    .ok()
                    .filter(|stored| *stored == checked_refresh && ticket.is_current())
                    .map(|_| ticket)
            })
            .await
            .ok()
            .flatten()
            .ok_or_else(|| ChatTokenFailure::new(ChatTokenErrorKind::Network, CHAT_SEND_REVOKED))?;
            let authority = authority.clone();
            Some(Arc::new(move |send: &mut dyn FnMut()| {
                kaya_core::net::proxy::with_send_authority(Some(&authority), || {
                    ticket.try_with_current(send).is_some()
                })
                .unwrap_or(false)
            }))
        } else {
            None
        };
    let stored_provider = state.persisted_provider.lock().clone();
    let provider = normalize_auth_provider(
        region,
        stored_provider
            .as_deref()
            .or_else(|| binding.map(|(principal, _, _)| principal.provider.as_str())),
    );
    let provider_confirmed = region == Region::Cn
        || stored_provider.is_some()
        || binding.is_some_and(|(principal, _, _)| principal.provider_confirmed);
    let refreshed = fetch_user_via_refresh_for_scope(
        &refresh,
        region,
        staging,
        provider,
        scope,
        credential_authority.as_ref(),
    )
    .await;
    match refreshed {
        Ok(rotated) => {
            settle_chat_refresh(
                app,
                state,
                binding.map(|(principal, _, _)| principal),
                send_authority,
                rotated,
                async |snap, access, refresh| {
                    apply_refresh_success_with_confirmation(
                        state,
                        snap,
                        access,
                        refresh,
                        region,
                        staging,
                        provider_confirmed,
                        binding.map(|(principal, _, _)| principal),
                        async |token| store_tokens_async(region, staging, token).await,
                    )
                    .await
                },
            )
            .await
        }
        Err(e) => {
            validate_binding()?;
            decide_chat_access_error(app, state, &refresh, region, staging, e).await
        }
    }
}

/// 对已收到的成功换票响应执行凭据事务，调用方继续持原 op_lock。
async fn settle_chat_refresh<R: Runtime>(
    app: &AppHandle<R>,
    state: &AuthState,
    principal: Option<&ChatPrincipal>,
    authority: Option<&kaya_core::net::proxy::SendGate>,
    (snap, new_at, new_rt): (EntitlementSnapshot, String, String),
    apply: impl AsyncFnOnce(&EntitlementSnapshot, &str, &str) -> RefreshApplyOutcome,
) -> Result<String, ChatTokenFailure> {
    let validate = || {
        if principal.is_none_or(|principal| principal.with_current(state, &mut || {})) {
            Ok(())
        } else {
            Err(ChatTokenFailure::new(
                ChatTokenErrorKind::Unauthorized,
                BUILTIN_PRINCIPAL_CHANGED,
            ))
        }
    };
    if let Some(principal) = principal {
        if !principal.is_same_user(&snap) || !principal.owns_refresh_account(state).await {
            return Err(ChatTokenFailure::new(
                ChatTokenErrorKind::Unauthorized,
                BUILTIN_PRINCIPAL_CHANGED,
            ));
        }
    }
    // 已消费的 refresh token 先落定。新的登录请求可以撤用户回合的票，
    // 但其凭据写入仍须排在本事务的 op_lock 之后。

    let allowed = snap.has_paid_access();
    let outcome = apply(&snap, &new_at, &new_rt).await;
    // 内置换票提交的 snapshot 也可能是失权（目录 401 强刷发现提前到期）。
    // 即便下面要返回 entitlement: 错误，也先发布已提交的权益事实，让前端
    // 门禁立即锁定；账号 / 环境已切换的早退（applied=false）不得发布旧快照。
    // 只有权益字段实质变化（changed）才发：目录 401 强刷成功后每次都会推进
    // verified_at，若只按时间戳也发事件，前端会把当次事件当作权益变化再次
    // refresh(true)，形成无界循环。
    if outcome.applied && outcome.changed {
        let _ = app.emit("auth:entitlement-updated", &snap);
    }
    if !allowed {
        return Err(ChatTokenFailure::new(
            ChatTokenErrorKind::Unauthorized,
            format!(
                "entitlement: subscription expired (plan={:?}, status={:?})",
                snap.plan, snap.status
            ),
        ));
    }
    validate()?;
    if authority.is_some_and(|gate| !gate(&mut || {})) {
        return Err(ChatTokenFailure::new(
            ChatTokenErrorKind::Network,
            CHAT_SEND_REVOKED,
        ));
    }
    Ok(new_at)
}

/// chat_access_token 的 keychain-NoEntry 兜底(纯副作用集中在函数尾部便于
/// 阅读):返回 `entitlement:` 前缀之后的部分(调用方拼前缀)。返回
/// "not logged in"(清 snapshot + emit logged-out)或
/// "session rotated, please retry"(snapshot 刚 apply,不清)。
/// 2026-10-07 起调用方只在 confirm_no_entry == Confirmed(或 unpersisted
/// 重写失败)后才走到这里 —— 单次瞬时 NoEntry 不再直接落定。
async fn handle_chat_access_no_entry<R: Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AuthState>,
) -> String {
    let snap = state.snapshot.read().await.clone();
    if should_skip_clear_on_no_entry(snap.as_ref(), chrono::Utc::now()) {
        eprintln!(
            "[auth] chat_access_token NoEntry but snapshot was set within {RECENT_SNAPSHOT_GRACE_SECS}s — skipping clear"
        );
        return "session rotated, please retry".to_string();
    }
    state.replace_snapshot(None).await;
    *state.last_verified.write().await = None;
    *state.chat_token_cache.lock() = None;
    *state.unpersisted_rt.lock() = None;
    clear_persisted_provider_state(app, state);
    let _ = app.emit("auth:logged-out", ());
    "not logged in".to_string()
}

/// `RefreshError` → [`ChatTokenErrorKind`]:类别映射(纯函数,可单测)。
///
/// - `Unauthorized`(401 / token 已死)⇒ 需要重新登录;
/// - `Network`(429 / 5xx / 超时 / 网络)⇒ **可重试**;
/// - `Fatal`(白名单外 status,原样重放有 family revoke 风险)⇒ 不可重试。
fn chat_token_error_kind(err: &RefreshError) -> ChatTokenErrorKind {
    match err {
        RefreshError::Unauthorized => ChatTokenErrorKind::Unauthorized,
        RefreshError::Network(_) => ChatTokenErrorKind::Network,
        RefreshError::Fatal(_) => ChatTokenErrorKind::Permanent,
    }
}

/// chat_access_token 的错误决策(独立成纯逻辑层便于单测,锁与副作用在
/// 调用方/本函数内执行)。返回 `entitlement:` 前缀的 Err 文本 —— 该前缀
/// 是前端 runAgent 的 grep 契约(llm.ts),写错会让登录引导失效。
///
/// 同时给出**类别**:401 ⇒ 需要重新登录;网络 ⇒ 可重试;其它非 2xx
/// (Fatal)⇒ 本地永久错误(不可重试)。
async fn decide_chat_access_error<R: Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AuthState>,
    refresh: &str,
    region: Region,
    staging: bool,
    err: RefreshError,
) -> Result<String, ChatTokenFailure> {
    let kind = chat_token_error_kind(&err);
    match err {
        RefreshError::Unauthorized => {
            let cleaned = apply_refresh_unauthorized(app, state, refresh, region, staging).await;
            Err(ChatTokenFailure::new(kind, chat_access_error_text(cleaned)))
        }
        RefreshError::Network(e) | RefreshError::Fatal(e) => Err(ChatTokenFailure::new(kind, e)),
    }
}

/// 401 决策的纯文本生成。`entitlement:` 前缀是前端 runAgent(llm.ts)的
/// grep 契约:匹配则弹登录引导 toast —— 独立成纯函数锁住契约,避免
/// Tauri State 依赖导致无法单测。
fn chat_access_error_text(cleaned: bool) -> String {
    if cleaned {
        "entitlement: session expired, please log in again".to_string()
    } else {
        "entitlement: session rotated, please retry".to_string()
    }
}

/// 缓存命中时的 JWT 粗过期判断(读 payload 的 `exp`,**不验证签名**)。
/// 返回 true = 已过期或接近过期(提前 60s 判过期)。
/// 提前而非推后:本地时钟比服务端慢时,刚过期的 token 会被本地判为
/// "还有效" → 命中缓存拿死 token → 401 → 每轮多一次 refresh 循环;
/// 提前 60s 判过期让缓存主动放弃临近过期的 token,时钟偏差边缘不
/// 触发死 token 复用(代价是边缘多 refresh 一次,refresh 有 10min 缓存)。
/// 解码失败(非 JWT / payload 非 JSON / 无 exp)视为未过期 —— 交给
/// 服务端判定,缓存 10min TTL 兜底。
fn jwt_expired(token: &str) -> bool {
    let Some(exp) = jwt_exp_unix(token) else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    exp < now + 60
}

/// 只读 JWT payload 的 `exp`(Unix 秒)。手写 base64url 解码(payload 是
/// base64url 编码的 JSON,无 padding)—— 不引入 base64 依赖,只解码不
/// 验签,长度与内容边界由 serde_json 解析兜底。
fn jwt_exp_unix(token: &str) -> Option<i64> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let payload = token.split('.').nth(1)?;
    let mut bits: u32 = 0;
    let mut nbits = 0;
    let mut out = Vec::with_capacity(payload.len() * 3 / 4);
    for &c in payload.as_bytes() {
        let v = ALPHABET.iter().position(|&a| a == c)? as u32;
        bits = (bits << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((bits >> nbits) as u8);
        }
    }
    let v: serde_json::Value = serde_json::from_slice(&out).ok()?;
    v.get("exp").and_then(|e| e.as_i64())
}

/// 读当前缓存的 snapshot（不重新拉，用于 LLM 调用前 5min 验证时快速判断）
///
/// round-5 review 修复(pull 式落定信号):snapshot 为 None 且
/// `boot_refresh_done` 已置位时,返回前重发一次 `auth:logged-out`。
/// Tauri 事件无 replay —— 真未登录用户冷启动时 boot refresh 的 NoEntry
/// 毫秒级完成,logged-out 几乎必然早于前端 subscribeAuthEvents 注册而
/// 丢失,前端 init() 的 resolve-null 又刻意不置 settled,ChatAuthGate
/// 占位会挂到下个 1h tick 才落定。App.tsx 保证 subscribe 先于 init,
/// 此处重发必然被听到;已订阅场景重复 logged-out 对前端幂等无害
/// (handler 只是再写一次 null + settled=true)。
#[tauri::command]
pub async fn auth_get_snapshot<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AuthState>,
) -> Result<Option<EntitlementSnapshot>, String> {
    let snap = state.snapshot.read().await.clone();
    let boot_done = state.boot_refresh_done.load(Ordering::Relaxed);
    if should_reemit_logged_out(snap.is_none(), boot_done) {
        let _ = app.emit("auth:logged-out", ());
    } else if should_reemit_offline(
        snap.is_none(),
        boot_done,
        state.refresh_offline.load(Ordering::Relaxed),
    ) {
        // 2026-08-31 W4:pull 式补发「离线重试中」(与 logged-out 重发同型)
        // —— 前端 webview reload 后重新 init 时不丢离线指示。
        let _ = app.emit("auth:refresh-offline", ());
    }
    Ok(snap)
}

/// 清内置 chat 的 access_token 缓存(round-138)。前端在收到 /chat 401
/// 类错误(「登录已过期或无效」)时调用 —— provider 侧的 401 不会回流到
/// `chat_access_token`(那是 refresh 阶段),不清缓存的话死 token 会在
/// 10min TTL 内反复命中,用户重试循环拿死 token。清空后下次 llm_chat
/// 缓存 miss → 走 refresh 拿新 token(仍失败则走登录引导)。
#[tauri::command]
pub fn auth_clear_chat_token_cache(state: State<'_, AuthState>) {
    *state.chat_token_cache.lock() = None;
}

/// 登出。先清 state → 服务端撤销 refresh_token(幂等,失败忽略)→ 清 keychain。
/// 顺序依据:服务端撤销失败无害(session 有 TTL),本地清干净就登出成功。
#[tauri::command]
pub async fn auth_logout<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AuthState>,
) -> Result<(), String> {
    // 2026-08-31 R1 review 修复:bump 登录代际 —— 作废旧 deep-link 登录的
    // retry loop(退避最长 ~31min,期间 logout 后下一次重试成功会把 token
    // 写回 keychain + emit logged-in = 登出后被静默登回)。必须在取 op_lock
    // **之前** bump:retry loop 拿到锁后先比对代际,logout 等锁期间 loop 的
    // 本次尝试照样能发现自己已作废、静默退出。
    state.bump_login_generation();
    // 全程持有 op_lock:与 in-flight refresh / check / callback 互斥 ——
    // 否则 refresh 的 apply 可能晚于下面的 clear_tokens,把新 token 写回
    // keychain(僵尸重登录)。
    let _op_guard = state.op_lock.lock().await;
    state.replace_snapshot(None).await;
    *state.last_verified.write().await = None;
    *state.pending_login_since.lock() = None;
    *state.pending_login_provider.lock() = None;
    clear_persisted_provider_state(&app, &state);
    // 2026-08-31 R1 review 修复:logout = 会话终结,离线重试语义随之失效 ——
    // 清 refresh_offline。否则「退避耗尽(offline=true)→ logout → webview
    // reload」后,auth_get_snapshot 会经 should_reemit_offline 给真未登录
    // 用户重发 auth:refresh-offline,永久卡在「后台重试中」占位。
    state.refresh_offline.store(false, Ordering::Relaxed);
    // round-138:logout 同样清 chat token 缓存 —— 当前被
    // require_login 硬门兜住(snapshot=None → 入口即拒,死
    // token 不会发出),但清理点完备性要求与 login/401 路径一致,防
    // 未来判定变化后残留死 token。
    *state.chat_token_cache.lock() = None;
    // 未落盘 rotate 遗愿一并清掉(会话终结)。
    *state.unpersisted_rt.lock() = None;
    // staging 只读一次、两处复用(round-3 review 修复):下方 5s 网络
    // await 两侧若各读一次,`auth_start_wechat` 在 await 窗口内翻转
    // staging 会造成「服务端撤销打 A 环境、clear_tokens 清 B 环境
    // namespace」的错配(A 死 token 残留)。await 前读一次,撤销与
    // 清理钉死同一环境(与 apply_refresh_* 的「staging 按参透传」同一
    // 规则)。mock-auth build 不打真网, staging 仍被下方 clear_tokens
    // 消费,无 unused 警告。
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    // 服务端撤销(账号服务端 /auth/logout 幂等:token 不存在也返回 200)。
    // mock-auth build 不打真网(整个 feature 的语义就是"不真连账号服务端")。
    // 2026-08-04 review:读被拒(Deny / 锁定)时撤销被跳过 —— token 仍有效 =
    // logout 部分失败,记 app_log(不再静默;否则下次启动自动重新登录)。
    #[cfg(not(feature = "mock-auth"))]
    {
        match load_refresh_token_async(region, staging).await {
            Ok(refresh) => {
                let origin = effective_users_base(region, staging);
                let url = format!("{}/auth/logout", origin.trim_end_matches('/'));
                // 应用级代理(2026-10-30):走代理感知构造器;代理运行态
                // 不可用时跳过服务端撤销并记**零内容** warn(不静默直连,
                // 也不把 URL / 用户名 / 密码 / 路径写进日志)。
                match kaya_core::net::proxy_reqwest::build_reqwest12_for(
                    kaya_core::net::proxy::ProxyScope::Account,
                    reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)),
                ) {
                    Ok(client) => {
                        let _ = client
                            .post(&url)
                            .json(&serde_json::json!({ "refresh_token": refresh }))
                            .send()
                            .await;
                    }
                    Err(_) => {
                        let _ = kaya_core::app_log::io::append_line(
                            "auth-logout",
                            "warn",
                            serde_json::json!({
                                "event": "proxy_unavailable",
                                "context": "logout_revoke"
                            }),
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                eprintln!("[auth] logout: keychain read failed, server revoke skipped: {e}");
                let _ = kaya_core::app_log::io::append_line(
                    "auth-logout",
                    "warn",
                    serde_json::json!({ "server_revoke": "skipped" }),
                )
                .await;
            }
        }
    }
    // 2026-08-04 review:先 emit logged-out(state 已清,前端必须收到事件清
    // snapshot),再处理 clear_tokens。emit 失败(webview 死,近乎不可达)也
    // 仍尝试 clear_tokens —— 「本地清干净就登出成功」的契约不依赖 emit;
    // 两个错误合并返回(此前 emit 失败会 return,跳过 clear_tokens 留下有效
    // token = 假登出方向)。
    let emit_err = app.emit("auth:logged-out", ()).err();
    if let Err(e) = clear_tokens_async(region, staging).await {
        // 部分失败:token 残留 keychain(可能仍有效)→ 下次启动可能重新登录。
        // 返回 Err 让前端 toast(loginErrorKey 命中 logoutPartial 分支)。
        let msg = format!("keychain delete failed during logout (tokens redacted): {e}");
        eprintln!("[auth] logout {msg}");
        let _ = kaya_core::app_log::io::append_line(
            "auth-logout",
            "warn",
            serde_json::json!({ "clear_tokens": "failed" }),
        )
        .await;
        return Err(match emit_err {
            Some(em) => format!("{msg}; emit logged-out also failed: {em}"),
            None => msg,
        });
    }
    if let Some(em) = emit_err {
        return Err(em.to_string());
    }
    Ok(())
}

/// 启动后台 1h 周期刷新 task。call once in lib.rs::setup()。
/// 每个周期调 refresh_with_backoff:401 零重试(已在 refresh_once 里清
/// keychain + logged-out),网络错误按退避表重试(本周期内最多 5 次)。
pub fn spawn_background_refresh<R: Runtime>(app: AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
        // tokio::time::interval 首次 tick **立即**返回(不是等一个 period)——
        // 先消费掉它,否则 boot 时本 task 与 spawn_initial_entitlement_fetch
        // 会双发 refresh;boot 的立即刷新由 spawn_initial 独占。
        // (op_lock 已让双发无害,但省一次冗余 rotate + 服务端日志噪音。)
        interval.tick().await;
        loop {
            interval.tick().await;
            refresh_with_backoff(&app, "background").await;
        }
    });
}

/// Round-137: 启动立即 refresh(rotation 写回 + 401 清 keychain)。
/// 网络错误同样按退避表重试(~31min)—— 单次尝试会把 boot 网络抖动的
/// 用户锁在 snapshot=None 直到下一个 1h 周期,chat 被硬门挡死。
///
/// 背景(round-130):原设计是"frontend 主动调 auth_check_entitlement 初始化
/// snapshot"——但 frontend 实际并没调,导致 snapshot 启动后 1h 内永远是
/// None,llm_chat 被 entitlement 硬门挡死。修法:启动立即 refresh 也放
/// backend。
pub fn spawn_initial_entitlement_fetch<R: Runtime>(app: AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        refresh_with_backoff(&app, "initial").await;
    });
}

/// deep-link dedup 窗口(spec §11.2):dev mode secondary instance 会双触发。
const FRAGMENT_DEDUP_SECS: u64 = 60;

/// dedup 表容量上限(review 修复):外部垃圾 fragment 不撑内存;
/// 满时淘汰最老 entry。
const FRAGMENT_DEDUP_MAX_ENTRIES: usize = 32;

/// CSRF pending 标记 TTL(review 修复):用户点了登录但放弃扫码后,
/// 标记超期视为 external —— 否则攻击者之后诱导的 deep link 会被误判为
/// kaya 主动发起,`auth:login-external` 警告失效。
const PENDING_LOGIN_TTL_SECS: u64 = 600;

/// 同一 fragment 60s 内只处理一次。纯函数,方便单测。
/// 小表(上限 FRAGMENT_DEDUP_MAX_ENTRIES)防 A-B-A 交替绕过单槽。
fn should_process_fragment(
    recent: &mut std::collections::HashMap<String, std::time::Instant>,
    fragment: &str,
) -> bool {
    should_process_fragment_at(recent, fragment, std::time::Instant::now())
}

/// 与 should_process_fragment 同语义,now 由调用方注入——测试用未来
/// 时刻模拟窗口过期:Windows 上 Instant 以开机为原点,冷启动机器
/// (uptime < 60s)做 Instant::now() - 60s 会下溢 panic(2026-09-28
/// 无影云电脑 CI 在 kaya-core 同款三例实测),测试不能靠「构造过去」。
fn should_process_fragment_at(
    recent: &mut std::collections::HashMap<String, std::time::Instant>,
    fragment: &str,
    now: std::time::Instant,
) -> bool {
    if let Some(at) = recent.get(fragment) {
        if now.saturating_duration_since(*at) < std::time::Duration::from_secs(FRAGMENT_DEDUP_SECS)
        {
            return false;
        }
    }
    if recent.len() >= FRAGMENT_DEDUP_MAX_ENTRIES && !recent.contains_key(fragment) {
        // 满且是新 fragment:淘汰最老 entry
        if let Some(oldest) = recent
            .iter()
            .max_by_key(|(_, at)| now.saturating_duration_since(**at))
            .map(|(k, _)| k.clone())
        {
            recent.remove(&oldest);
        }
    }
    recent.insert(fragment.to_string(), now);
    true
}

// ============ 深链 refresh 速率闸(review 修复) ============
//
// 攻击面:任意网页可构造 `kaya://auth/wechat-callback#refresh_token=ATK`
// 唤起已运行实例。两道 dedup 闸(60s 内存表 32 条 + 7 天持久化表 256 条)
// 都按「同一 fragment 值」去重 —— 攻击者给 fragment 追加不同参数
// (`&x=1`,`&x=2`,… 指纹对整串 fragment 做 SHA-256)即可逐条绕过去重,
// 每次 spawn 一个执行真实 `POST /auth/refresh`(攻击者可控 token)的 task,
// 满表时淘汰最老条目,持续换值即可无界触发对认证服务的请求
// (网络放大 / 服务端 DoS)。
//
// 缓解:进程级速率闸 —— 60s 窗口内最多处理 MAX 个 Tokens 变体。按
// 「数量」去重,换 fragment 值绕不过;正常用户登录(扫码一次 / 粘贴一次)
// 远低于上限,不受影响。超限直接丢弃(记录 eprintln)。
const DEEP_LINK_REFRESH_MAX_PER_WINDOW: u32 = 8;
const DEEP_LINK_REFRESH_WINDOW_SECS: u64 = 60;
static DEEP_LINK_REFRESH_WINDOW: parking_lot::Mutex<Option<(u64, u32)>> =
    parking_lot::Mutex::new(None);

/// 是否允许处理一个新的 token 类深链 fragment(速率闸)。
/// 纯函数逻辑抽出以便单测:窗口语义与 `should_process_fragment` 一致。
fn allow_deep_link_refresh(now_secs: u64, window: &mut Option<(u64, u32)>) -> bool {
    match *window {
        Some((start, count)) if now_secs.saturating_sub(start) < DEEP_LINK_REFRESH_WINDOW_SECS => {
            if count >= DEEP_LINK_REFRESH_MAX_PER_WINDOW {
                return false;
            }
            *window = Some((start, count + 1));
            true
        }
        _ => {
            // 窗口过期 / 首次 —— 重置窗口并放行
            *window = Some((now_secs, 1));
            true
        }
    }
}

#[cfg(test)]
fn reset_deep_link_refresh_window_for_test() {
    *DEEP_LINK_REFRESH_WINDOW.lock() = None;
}

// ============ 已消费 fragment 指纹持久化(review 修复) ============
//
// 背景:60s 内存窗口(`should_process_fragment`)挡不住「浏览器恢复残留
// 标签页」场景 —— 用户重启浏览器时恢复几小时/几天前的
// `kaya://auth/wechat-callback#refresh_token=OLD` 标签页,重放已 rotate
// 的死 token,触发账号服务端 `RevokeFamilyByUserApp` 把整个 family
// (含 web 端)踢下线。所以在内存窗口之外,把已消费 fragment 的指纹
// 持久化到 app data 目录的有界文件,命中即拒处理。

/// 持久化条目 TTL:超过 7 天的指纹视为可安全重用(服务端 refresh_token
/// family 早已整体过期),启动加载时丢弃。
const PERSISTED_FRAGMENT_TTL_SECS: u64 = 7 * 24 * 3600;

/// 持久化条目上限:超出时丢最旧。256 条指纹(hex 64 字符)约 20KB,
/// 文件天然有界;外部垃圾 fragment 刷爆也只会挤掉旧指纹,不会撑盘。
const PERSISTED_FRAGMENT_MAX_ENTRIES: usize = 256;

/// app data 目录下的持久化文件名。
const CONSUMED_FRAGMENTS_FILE: &str = "consumed-fragments.json";

/// 已消费 fragment 的持久化条目:SHA-256 指纹 + 消费时间(unix secs)。
/// 只存指纹,**不落 fragment 原文**(含 access/refresh token)——
/// 与 `redact_deep_link_for_log` 同一脱敏原则。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsumedFragment {
    fp: String,
    ts: u64,
}

/// fragment 原文 → SHA-256 hex 指纹。浏览器恢复标签页重放的是**逐字节
/// 相同**的 fragment,哈希即可精确命中,无需存原文。
fn fragment_fingerprint(fragment: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(fragment.as_bytes());
    format!("{digest:x}")
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// app data 目录解析失败(极罕见)→ None,调用方退回「仅 60s 内存窗口」
/// (best-effort,不阻断 deep-link 主流程)。
fn consumed_fragments_path<R: Runtime>(app: &AppHandle<R>) -> Option<std::path::PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|d| d.join(CONSUMED_FRAGMENTS_FILE))
}

/// 读 + 过滤持久化去重表(纯函数,方便单测):
/// 文件缺失/损坏 → 空表(损坏场景退回 60s 内存窗口,不阻断正常登录;
/// 这是已知 best-effort 取舍,损坏期间的重放风险由服务端 401 兜底);
/// 丢弃超 TTL 条目;按 ts 从新到旧截到上限。
fn read_consumed_fragments(path: &std::path::Path, now: u64) -> Vec<ConsumedFragment> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(mut entries) = serde_json::from_str::<Vec<ConsumedFragment>>(&text) else {
        eprintln!("[auth] consumed-fragments file corrupt, starting empty (60s in-memory dedup still active)");
        return Vec::new();
    };
    entries.retain(|e| now.saturating_sub(e.ts) < PERSISTED_FRAGMENT_TTL_SECS);
    entries.sort_by_key(|e| std::cmp::Reverse(e.ts));
    entries.truncate(PERSISTED_FRAGMENT_MAX_ENTRIES);
    entries
}

/// 整文件重写(256 条上限保证有界;无需原子写 —— 这是 best-effort 去重
/// 状态,写失败/半截文件下次启动按损坏处理退回内存窗口)。写失败只 log,
/// 不影响 deep-link 处理主流程。
fn write_consumed_fragments(path: &std::path::Path, entries: &[ConsumedFragment]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_string(entries) {
        Ok(text) => {
            if let Err(e) = std::fs::write(path, text) {
                eprintln!(
                    "[auth] persist consumed fragment failed (in-memory dedup still active): {e}"
                );
            }
        }
        Err(e) => eprintln!("[auth] serialize consumed fragments failed: {e}"),
    }
}

/// 第二道持久化闸的适用性判定(纯函数,方便单测):只有 parse 出 Tokens
/// 的 fragment 才进 7 天指纹表;Error/Invalid 只用 60s 内存窗口做 toast
/// 防抖,不落持久化(理由见 `handle_deep_link_url` 第二道闸注释)。
fn should_persist_fragment_fingerprint(outcome: &FragmentOutcome) -> bool {
    matches!(outcome, FragmentOutcome::Tokens { .. })
}

/// 持久化去重判定(纯函数,方便单测):指纹命中(未超 TTL)→ false;
/// 否则记录新条目并返回 true。顺手做 TTL 清理 + 上限淘汰(丢最旧),
/// 与 `read_consumed_fragments` 的过滤规则一致。
fn should_process_fragment_persisted(
    entries: &mut Vec<ConsumedFragment>,
    fp: &str,
    now: u64,
) -> bool {
    entries.retain(|e| now.saturating_sub(e.ts) < PERSISTED_FRAGMENT_TTL_SECS);
    if entries.iter().any(|e| e.fp == fp) {
        return false;
    }
    entries.push(ConsumedFragment {
        fp: fp.to_string(),
        ts: now,
    });
    if entries.len() > PERSISTED_FRAGMENT_MAX_ENTRIES {
        // 超上限:丢最旧(上限 256 条,线性找最小 ts 开销可忽略)。
        if let Some((oldest, _)) = entries.iter().enumerate().min_by_key(|(_, e)| e.ts) {
            entries.remove(oldest);
        }
    }
    true
}

/// 启动时从 app data 目录加载持久化去重表到 AuthState。
///
/// 调用点:lib.rs setup 闭包**最开头**(round-2 review 修复)——
/// single-instance 插件的 socket listener 在 plugin setup 阶段就已接受
/// 连接,setup 期间被 scheme 唤起转发的深链
/// (`forward_argv_deep_links` → `handle_deep_link_url`)会读这张表;
/// 若放在 setup 尾部(`ConversationStore::new_persistent` 的 block_on
/// 读盘之后),该窗口期内的转发深链会漏过这道 7 天去重闸。
/// setup 每进程只跑一次,加载只执行一次(且本身幂等:整表覆盖式赋值)。
pub fn load_consumed_fragments_into_state<R: Runtime>(app: &AppHandle<R>) {
    let Some(path) = consumed_fragments_path(app) else {
        return;
    };
    let entries = read_consumed_fragments(&path, now_unix_secs());
    if !entries.is_empty() {
        eprintln!(
            "[auth] loaded {} consumed fragment fingerprints",
            entries.len()
        );
    }
    let state: State<'_, AuthState> = app.state();
    *state.consumed_fragments.lock() = entries;
}

/// OAuth error code 白名单(review 修复 T4):fragment 里的 error 是攻击者
/// 可控文本,emit 给前端 toast 前必须收敛到固定集合 —— 前端按 code 映射
/// i18n key(`settings:account.loginError.<code>`),不在表里的归 `auth_failed`。
/// 集合与账号服务端错误原因枚举对齐。
fn whitelist_oauth_error_code(code: &str) -> &'static str {
    match code {
        "access_denied" => "access_denied",
        "app_not_found" => "app_not_found",
        "app_disabled" => "app_disabled",
        "user_not_found" => "user_not_found",
        "user_suspended" => "user_suspended",
        "wechat_upstream" => "wechat_upstream",
        "wechat_no_unionid" => "wechat_no_unionid",
        "google_upstream" => "google_upstream",
        _ => "auth_failed",
    }
}

/// 解析 OAuth 回调错误码(契约 §3.A/B):
/// - 上游错误(`#error=access_denied` 等)直接过白名单;
/// - 后端统一错误(`#error=auth_failed&reason=<reason>`)在 `error == "auth_failed"`
///   且 `description`(即 `reason`)非空时再查一次白名单,使 `google_upstream`、
///   `user_suspended` 等后端细分原因可精准映射到前端文案。
fn resolve_oauth_error_code(error: &str, description: &str) -> &'static str {
    let direct = whitelist_oauth_error_code(error);
    if direct != "auth_failed" {
        return direct;
    }
    if error == "auth_failed" && !description.is_empty() {
        return whitelist_oauth_error_code(description);
    }
    "auth_failed"
}

// ============ Intl 登录 provider 持久化 + /user/identities 兜底 ============

const AUTH_PROVIDER_FILE: &str = "auth-provider.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedAuthProvider {
    provider: String,
}

fn auth_provider_path<R: Runtime>(app: &AppHandle<R>) -> Option<std::path::PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|d| d.join(AUTH_PROVIDER_FILE))
}

fn read_persisted_auth_provider(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let parsed = serde_json::from_str::<PersistedAuthProvider>(&text).ok()?;
    match parsed.provider.as_str() {
        "google" | "github" => Some(parsed.provider),
        _ => None,
    }
}

fn write_persisted_auth_provider(path: &std::path::Path, provider: &str) {
    if !matches!(provider, "google" | "github") {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let payload = PersistedAuthProvider {
        provider: provider.to_string(),
    };
    if let Ok(text) = serde_json::to_string(&payload) {
        if let Err(e) = std::fs::write(path, text) {
            eprintln!("[auth] persist auth provider failed: {e}");
        }
    }
}

fn clear_persisted_auth_provider(path: &std::path::Path) {
    if let Err(e) = std::fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            eprintln!("[auth] clear auth provider file failed: {e}");
        }
    }
}

/// 启动时从 app data 目录加载 intl 最近登录 provider(`github` / `google`)。
/// 与 `load_consumed_fragments_into_state` 同在 setup 头部调用。
pub fn load_persisted_provider_into_state<R: Runtime>(app: &AppHandle<R>) {
    let state: State<'_, AuthState> = app.state();
    if state.region() != Region::Intl {
        return;
    }
    let loaded = auth_provider_path(app).and_then(|p| read_persisted_auth_provider(&p));
    *state.persisted_provider.lock() = loaded;
}

#[cfg_attr(not(test), allow(dead_code))]
fn persist_auth_provider<R: Runtime>(
    app: &AppHandle<R>,
    state: &AuthState,
    region: Region,
    provider: &str,
) {
    persist_auth_provider_with_disk(app, state, region, provider, true);
}

fn persist_auth_provider_with_disk<R: Runtime>(
    app: &AppHandle<R>,
    state: &AuthState,
    region: Region,
    provider: &str,
    write_disk: bool,
) {
    if region != Region::Intl {
        return;
    }
    let normalized = normalize_auth_provider(region, Some(provider));
    *state.persisted_provider.lock() = Some(normalized.to_string());
    if write_disk {
        if let Some(path) = auth_provider_path(app) {
            write_persisted_auth_provider(&path, normalized);
        }
    }
}

fn clear_persisted_provider_state<R: Runtime>(app: &AppHandle<R>, state: &AuthState) {
    clear_persisted_provider_state_with_disk(app, state, true);
}

fn clear_persisted_provider_state_with_disk<R: Runtime>(
    app: &AppHandle<R>,
    state: &AuthState,
    clear_disk: bool,
) {
    *state.persisted_provider.lock() = None;
    if clear_disk {
        if let Some(path) = auth_provider_path(app) {
            clear_persisted_auth_provider(&path);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntlProviderArg {
    Explicit(&'static str),
    AutoDetect,
    Unspecified,
}

/// 解析手动粘贴回调参数里的 `provider`:
/// - CN 恒返回 `Unspecified`
/// - Intl 下 `"google"` / `"github"` 返回 `Explicit`
/// - Intl 下 `"auto"` 返回 `AutoDetect`（跳过 `pending_login_provider` 直接走自动识别）
fn parse_intl_provider_arg(region: Region, raw: Option<&str>) -> IntlProviderArg {
    if region != Region::Intl {
        return IntlProviderArg::Unspecified;
    }
    match raw {
        Some("google") => IntlProviderArg::Explicit("google"),
        Some("github") => IntlProviderArg::Explicit("github"),
        Some("auto") => IntlProviderArg::AutoDetect,
        _ => IntlProviderArg::Unspecified,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallbackProviderAction {
    Confirmed(&'static str),
    KeepSameUser(&'static str),
    UnconfirmedClearStale,
    UnconfirmedNoop,
}

/// 决策 `auth_complete_callback` 换票成功后的 Intl provider 与持久化动作：
/// - `known_provider` 或 `/user/identities` 确证 → `Confirmed`（更新快照与磁盘）
/// - 均未确证且为同一账号（`same_user`）→ 沿用原有已持久化 provider（不重写盘）
/// - 均未确证且非同账号（换号 / 未知旧账号）但残留旧 `persisted_provider` → 清理陈旧状态
fn decide_callback_provider_action(
    region: Region,
    known_provider: Option<&'static str>,
    identities_provider: Option<&'static str>,
    same_user: bool,
    existing_persisted: Option<&str>,
) -> CallbackProviderAction {
    if region != Region::Intl {
        return CallbackProviderAction::UnconfirmedNoop;
    }
    if let Some(provider) = known_provider.or(identities_provider) {
        return CallbackProviderAction::Confirmed(provider);
    }
    if same_user {
        if let Some(prev) = match existing_persisted {
            Some("google") => Some("google"),
            Some("github") => Some("github"),
            _ => None,
        } {
            return CallbackProviderAction::KeepSameUser(prev);
        }
    }
    if existing_persisted.is_some() {
        CallbackProviderAction::UnconfirmedClearStale
    } else {
        CallbackProviderAction::UnconfirmedNoop
    }
}

/// 统一完成已登录会话的刷新落地（`refresh_once` / `auth_check_entitlement` / `handle_billing_callback`）：
/// 1. 立即持久化 rotate 出的 `new_rt`（若缺省 Intl provider 则与 `/user/identities` 并发 `tokio::join!`）；
/// 2. 通过 `provider_confirmed` 标志防止首次未确证默认 `"github"` 回填真值时误触发换号撤权；
/// 3. 仅在 Keychain 写入成功后落盘 `auth-provider.json`。
async fn complete_session_refresh<R: Runtime>(
    app: &AppHandle<R>,
    state: &State<'_, AuthState>,
    mut snap: EntitlementSnapshot,
    new_at: &str,
    new_rt: &str,
    region: Region,
    staging: bool,
    existing_persisted: Option<&str>,
) -> EntitlementSnapshot {
    let need_identities = region == Region::Intl && existing_persisted.is_none();
    let (stored, identities_provider) = if need_identities {
        tokio::join!(
            store_tokens_async(region, staging, new_rt.to_string()),
            fetch_intl_provider_from_identities(new_at, staging, None)
        )
    } else {
        (
            store_tokens_async(region, staging, new_rt.to_string()).await,
            None,
        )
    };
    if let Some(resolved) = identities_provider {
        snap.provider = resolved.to_string();
    }
    let provider_confirmed =
        region == Region::Cn || existing_persisted.is_some() || identities_provider.is_some();
    let persisted = apply_refresh_success_prestored(
        state,
        &snap,
        new_at,
        new_rt,
        region,
        staging,
        provider_confirmed,
        stored,
    )
    .await;
    if let Some(resolved) = identities_provider {
        persist_auth_provider_with_disk(app, state, region, resolved, persisted);
    }
    snap
}

/// 非破坏性读取近期发起登录的 provider 提示(不立即 `.take()`),使手动
/// 粘贴令牌兜底在首次失败重试时仍能保留本次发起的 Google/GitHub 线索。
fn peek_fresh_pending_login_provider(state: &AuthState) -> Option<&'static str> {
    state
        .pending_login_provider
        .lock()
        .as_ref()
        .and_then(|&(t, provider)| {
            (t.elapsed() < std::time::Duration::from_secs(PENDING_LOGIN_TTL_SECS))
                .then_some(provider)
        })
}

#[cfg(any(not(feature = "mock-auth"), feature = "isolated-test"))]
#[derive(Debug, Deserialize)]
struct IdentitiesEnvelope {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    data: Vec<IdentityItem>,
}

#[cfg(any(not(feature = "mock-auth"), feature = "isolated-test"))]
#[derive(Debug, Deserialize)]
struct IdentityItem {
    provider: String,
}

/// 从 `/user/identities` 返回的 provider 列表挑选 intl 展示用 provider(纯函数):
/// - 只保留 `"google"` / `"github"`(去重并保序);
/// - 若 `preferred` 在列表中则优先沿用(防止同邮箱合并账号时跳变);
/// - 否则取首个(单身份账号可精确识别,未记录偏好的已合并账号给出确定值);
/// - 列表无 intl provider 时返回 `None`。
#[allow(dead_code)]
fn select_intl_provider_from_identities(
    providers: &[String],
    preferred: Option<&str>,
) -> Option<&'static str> {
    let mut filtered: Vec<&'static str> = Vec::new();
    for raw in providers {
        let p = match raw.as_str() {
            "google" => "google",
            "github" => "github",
            _ => continue,
        };
        if !filtered.contains(&p) {
            filtered.push(p);
        }
    }
    if let Some(pref) = preferred {
        if let Some(&hit) = filtered.iter().find(|&&p| p == pref) {
            return Some(hit);
        }
    }
    filtered.first().copied()
}

#[cfg(any(not(feature = "mock-auth"), feature = "isolated-test"))]
async fn fetch_intl_provider_from_identities_at(
    url: &str,
    access_token: &str,
    preferred: Option<&str>,
) -> Option<&'static str> {
    let client = kaya_core::net::proxy_reqwest::build_reqwest12_for(
        kaya_core::net::proxy::ProxyScope::Account,
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none()),
    )
    .ok()?;
    let resp = client
        .get(url)
        .bearer_auth(access_token)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let env: IdentitiesEnvelope = resp.json().await.ok()?;
    if env.code != 0 {
        return None;
    }
    let providers: Vec<String> = env.data.into_iter().map(|i| i.provider).collect();
    select_intl_provider_from_identities(&providers, preferred)
}

/// best-effort 查询 `GET /user/identities`:仅在 intl 且本地缺少可靠 provider
/// 线索(paste-token 无 pending 或升级后首次 boot 缺少 `auth-provider.json`)时调用。
/// 任何错误/超时静默返回 `None`,绝不阻断登录或刷新流程,也不输出 token/PII。
async fn fetch_intl_provider_from_identities(
    access_token: &str,
    staging: bool,
    preferred: Option<&str>,
) -> Option<&'static str> {
    #[cfg(feature = "mock-auth")]
    {
        let live = {
            #[cfg(feature = "isolated-test")]
            {
                crate::isolated_test::is_profile_keyring_mode() && !access_token.is_empty()
            }
            #[cfg(not(feature = "isolated-test"))]
            {
                false
            }
        };
        if !live {
            let _ = (access_token, staging, preferred);
            return None;
        }
    }
    #[cfg(any(not(feature = "mock-auth"), feature = "isolated-test"))]
    {
        let url = format!("{}/user/identities", users_base(Region::Intl, staging));
        fetch_intl_provider_from_identities_at(&url, access_token, preferred).await
    }
    #[cfg(all(feature = "mock-auth", not(feature = "isolated-test")))]
    {
        unreachable!("mock-auth without isolated-test returns early")
    }
}

/// Round-137: 注册 OS scheme handler —— `kaya://auth/wechat-callback`。
///
/// 流程(spec §5 架构图):parse fragment(redact log)→ error 路径 emit
/// login-failed → token 路径 spawn「refresh 验证 + rotate(网络类错误按
/// NETWORK_RETRY_BACKOFF_SECS 退避重试,2026-08-31 W4)→ 写 keychain →
/// snapshot → emit auth:logged-in」。
///
/// 冷启动兜底:app 未运行时被 scheme 唤起,open-url AppleEvent 可能早于
/// listener 注册,注册后再查一次 `get_current()` 补处理。
pub fn register_deep_link_handler<R: Runtime>(app: AppHandle<R>) {
    use tauri_plugin_deep_link::DeepLinkExt;

    // 注意:持久化 consumed-fragments 去重表不在这里加载 —— 已移到
    // lib.rs setup 闭包最开头(见 `load_consumed_fragments_into_state`
    // 注释:single-instance socket listener 在 plugin setup 阶段就接受
    // 连接,加载必须早于任何转发深链可能到达的时刻)。

    // on_open_url 的 move 闭包会拿走所有权 —— 后面 get_current() 还要用 app,
    // 先 clone 一份。
    let app_for_listener = app.clone();
    app.deep_link().on_open_url(move |event| {
        let app = app_for_listener.clone();
        for url in event.urls() {
            handle_deep_link_url(&app, url);
        }
    });

    match app.deep_link().get_current() {
        Ok(Some(urls)) => {
            for url in urls {
                handle_deep_link_url(&app, url);
            }
        }
        Ok(None) => {}
        // 不 log URL 内容(fragment 含 token,spec §8)
        Err(e) => eprintln!("[auth] deep_link get_current failed: {e}"),
    }
}

/// deep-link 登录的重试判定(2026-08-31 W4,纯函数锁语义):仅网络类
/// 错误可退避重试;401(Unauthorized)与 Fatal(白名单外 status)立即
/// 失败 —— 重试 = 原样重放同一 refresh_token,在严格 rotation 端点上
/// 与重放攻击同形(family revoke 风险,auth_refresh.rs 文件头注释)。
fn deep_link_login_should_retry(err: &RefreshError) -> bool {
    matches!(err, RefreshError::Network(_))
}

/// deep-link retry loop 的代际校验(2026-08-31 R1,纯函数锁语义):
/// 当前代际 ≠ loop 启动时快照的代际 → 本 loop 已被 logout / 更新的登录
/// 尝试取代,必须静默退出(不发 login-failed 也不 apply)。
fn login_generation_stale(current: u64, mine: u64) -> bool {
    current != mine
}

/// 消费 CSRF pending 标记并判定 deep link 是否来自外部(未由本次 kaya 主动发起,
/// 或回调 provider 与当前发起的登录方式不一致)。
fn consume_pending_login_is_external(state: &AuthState, callback_provider: &str) -> bool {
    let ttl = std::time::Duration::from_secs(PENDING_LOGIN_TTL_SECS);
    let pending = state.pending_login_since.lock().take();
    let pending_provider = state.pending_login_provider.lock().take();
    let since_fresh = matches!(pending, Some(t) if t.elapsed() < ttl);
    let provider_ok = match pending_provider {
        Some((t, p)) => t.elapsed() < ttl && p == callback_provider,
        // 兼容仅置 pending_login_since 的直接单测路径。
        None => true,
    };
    !(since_fresh && provider_ok)
}

fn handle_deep_link_url<R: Runtime>(app: &AppHandle<R>, url: url::Url) {
    // ⚠️ 永不 log 完整 URL —— fragment 含 access_token + refresh_token(spec §8)
    eprintln!(
        "[auth] deep link received: {}",
        redact_deep_link_for_log(&url)
    );
    // 支付完成回跳(官网收银台 paid 后唤起)—— 即时刷新
    // entitlement,不等 focus 补刷 / 1h 周期。
    if is_billing_callback_url(&url) {
        handle_billing_callback(app);
        return;
    }
    let callback_provider = if is_wechat_callback_url(&url) {
        "wechat"
    } else if is_github_callback_url(&url) {
        "github"
    } else if is_google_callback_url(&url) {
        "google"
    } else {
        return;
    };
    // scheme 与安装的 region 交叉校验(belt-and-braces):`kaya://*` 只能由
    // cn 构建处理,`kaya-intl://*` 只能由 intl 构建处理。OS scheme 路由
    // 本来就按 app 的 Info.plist 声明分发,错配仅可能出现在 argv 转发等
    // 极端场景 —— 这里显式拒绝,不进入 refresh 管线(避免 intl keychain
    // 清理路径误动)。
    // ⚠️ 此处读 state.region() 与 staging 共享同一个已接受的 boot 前
    // micro-gap:setup 闭包第一行才写入 region,此前默认 Cn —— 该窗口内
    // 的 intl 深链会被拒(不可重试),亚毫秒级、仅 argv 转发可达,接受。
    let region = app.state::<AuthState>().region();
    if (callback_provider == "wechat" && region != Region::Cn)
        || (callback_provider != "wechat" && region != Region::Intl)
    {
        // code-review round:log 带上 scheme/host(fragment 之外的内容都是
        // 脱敏安全的),让被拒的深链可诊断 —— 之前只打「mismatch, rejected」
        // 无从判断是哪个 URL 错了。
        eprintln!(
            "[auth] deep link scheme/region mismatch, rejected: scheme={} host={:?}",
            url.scheme(),
            url.host_str(),
        );
        return;
    }
    // wechat、github 与 google 共用同一 fragment 处理管线;region 由
    // identifier 已在 boot 写入 AuthState,callback_provider 决定展示与持久化。

    let fragment = url.fragment().unwrap_or("").to_string();

    // dedup 第一道闸:60s 内存窗口(dev secondary instance 双触发)。
    // error/invalid fragment 也只走这道(toast 防抖),不进持久化表 ——
    // 第二道闸在 parse 之后、只对 Tokens 变体生效,见下方注释。
    {
        let state: State<'_, AuthState> = app.state();
        let mut recent = state.recent_fragments.lock();
        if !should_process_fragment(&mut recent, &fragment) {
            eprintln!("[auth] duplicate deep link fragment within 60s, skipped");
            return;
        }
    }

    // CSRF 标记消费(spec §8):pending 不存在、超 TTL 或 provider 不一致说明
    // 不是本次 kaya 主动发起的登录(外部跳转),额外 emit 警告事件让前端 toast
    // 「请确认账号」。
    //
    // 注意:外部垃圾 deep link 也会消耗掉 pending_login,使用户紧接着的
    // 真正回调被误标 external —— 这是 fail-safe 方向(警告只会多不会少),
    // 有意为之,勿"修复"。
    let external = {
        let state: State<'_, AuthState> = app.state();
        consume_pending_login_is_external(&state, callback_provider)
    };

    let outcome = parse_oauth_fragment(&fragment);

    // dedup 第二道闸:持久化指纹表(7 天 TTL,review 修复:防浏览器恢复
    // 残留标签页重放已 rotate 的死 token → 服务端 family revoke)。
    //
    // 只对 Tokens 变体生效(round-2 review 修复:闸从 parse 前移到这里)——
    // error/invalid fragment 不落 7 天表,否则:
    // ① 同一错误(如 #error=access_denied)7 天内再次发生时事件被静默吞掉,
    //    用户重新登录零反馈;
    // ② 任意网页可连发 256+ 垃圾 fragment 把合法 token 指纹挤出上限。
    // error/invalid 只用上面的 60s 内存窗口做 toast 防抖。
    //
    // 注意:此闸在 CSRF pending take 之后 —— 7 天表命中的重放(60s+ 后)
    // 会消耗 pending 标记,使用户紧接着的真正回调被误标 external。方向是
    // fail-safe(警告只会多不会少),与上方 pending take 注释的取舍一致。
    if should_persist_fragment_fingerprint(&outcome) {
        let state: State<'_, AuthState> = app.state();
        let mut consumed = state.consumed_fragments.lock();
        let fp = fragment_fingerprint(&fragment);
        if !should_process_fragment_persisted(&mut consumed, &fp, now_unix_secs()) {
            eprintln!("[auth] deep link fragment already consumed (persisted), skipped");
            return;
        }
        // 接受即记录(不等 refresh 结果):无论验证成败,该 fragment 携带的
        // token 一经使用即视为已消费,重放一律拒。写失败只影响持久层,
        // 内存表本轮仍生效。
        if let Some(path) = consumed_fragments_path(app) {
            write_consumed_fragments(&path, &consumed);
        }
    }

    match outcome {
        FragmentOutcome::Error { error, description } => {
            // error / description 都是 fragment 里的攻击者可控文本
            // (任何网页都能诱导用户点 kaya://...#error=...)。
            // description 只进(消毒后的)dev log,emit 只发白名单内的
            // 固定 code —— 前端按 code 映射 i18n key,钓鱼文案进不了 toast
            // (review 修复 T4)。code 无条件记(白名单 drift 排查依据),
            // description 只在非空时记(review nit)。
            eprintln!(
                "[auth] oauth error fragment: code={}{}",
                crate::auth_deep_link::sanitize_log_key(&error),
                if description.is_empty() {
                    String::new()
                } else {
                    format!(
                        " desc={}",
                        crate::auth_deep_link::sanitize_log_key(&description)
                    )
                }
            );
            let _ = app.emit(
                "auth:login-failed",
                resolve_oauth_error_code(&error, &description),
            );
            // review R3 W4(2026-09-01):登录有定论(终态失败)→
            // 「离线重试中」语义失效,清 refresh_offline,与 deep-link
            // retry loop 终态失败、paste 失败两处对齐 —— 否则 webview
            // reload 后 auth_get_snapshot 会重发 auth:refresh-offline,
            // 误显「后台重试中」占位。
            app.state::<AuthState>()
                .refresh_offline
                .store(false, Ordering::Relaxed);
        }
        FragmentOutcome::Invalid(msg) => {
            eprintln!("[auth] deep link invalid fragment");
            let _ = app.emit("auth:login-failed", msg);
            // 同上:终态失败清 refresh_offline(幂等)。
            app.state::<AuthState>()
                .refresh_offline
                .store(false, Ordering::Relaxed);
        }
        FragmentOutcome::Tokens { refresh_token, .. } => {
            // review 修复:深链 refresh 速率闸 —— 攻击者换 fragment 值可
            // 绕过 dedup 指纹表无限触发真实 refresh 请求(网络放大)。
            // 正常登录(扫码/粘贴)一次一个 fragment,远低于上限。
            {
                let now_s = now_unix_secs();
                let mut window = DEEP_LINK_REFRESH_WINDOW.lock();
                if !allow_deep_link_refresh(now_s, &mut window) {
                    drop(window);
                    eprintln!(
                        "[auth] deep link refresh rate limit ({DEEP_LINK_REFRESH_MAX_PER_WINDOW}/{}s) hit, dropping",
                        DEEP_LINK_REFRESH_WINDOW_SECS
                    );
                    return;
                }
            }
            if external {
                let _ = app.emit("auth:login-external", ());
            }
            let app_clone = app.clone();
            // 2026-08-31 R1 review 修复:每次新登录尝试 bump 登录代际,作
            // 下方 retry loop 的取消/去重基准 —— 在途的旧 loop(上一次扫码
            // 的退避重试)拿到 op_lock 后比对失败即静默退出,后到 loop 不再
            // 与先到者并存、互不覆盖 token。放在速率闸通过之后:被闸丢弃的
            // fragment 不 bump(否则会把在途 loop 杀掉又不补新 loop)。
            let my_generation = app.state::<AuthState>().bump_login_generation();
            tauri::async_runtime::spawn(async move {
                // 2026-08-31 review 修复(W4):网络类错误(429/5xx/超时/连接
                // 失败,分类语义见 auth_refresh.rs::classify_refresh_http_status)
                // 按 NETWORK_RETRY_BACKOFF_SECS 同款退避重试 —— 此前单次
                // fetch_user_via_refresh 失败后 fragment 已被 dedup「接受即
                // 记录」消费、后台周期又无 token 可救,弱网首次登录只能重新
                // 扫码。dedup 语义不变(重试发生在本进程内,不经 dedup,
                // fragment 不因此可重放);全部退避失败才 emit
                // auth:login-failed;退避期间每次重试前 emit
                // auth:login-retrying,前端据此显示「登录重试中」。
                // 401 / Fatal 仍立即失败(零重试 —— 重试 = 原样重放同一
                // refresh_token,在严格 rotation 端点上与重放攻击同形,有
                // family revoke 风险,auth_refresh.rs 文件头注释)。
                //
                // ⚠️ 不变量(勿改):每次尝试独立获取 op_lock、sleep(退避)
                // 期间不持锁(与 refresh_with_backoff 同语义)—— logout /
                // 手动 check / 1h tick 才能插入;下方代际校验的及时性也依赖
                // 这一插入性(改成全程持锁 = logout 被 loop 卡住最长 ~31min,
                // 且代际作废永不生效)。
                let mut backoff = NETWORK_RETRY_BACKOFF_SECS.iter();
                loop {
                    enum Step {
                        Done,
                        Retry,
                    }
                    let step = {
                        let state: State<'_, AuthState> = app_clone.state();
                        // 全程持有 op_lock(仅本次尝试):与 background
                        // refresh / logout / paste 互斥。
                        let _op_guard = state.op_lock.lock().await;
                        // R1 代际校验:拿到锁后第一件事。退避期间用户 logout
                        // 或重新扫码都会 bump login_generation → 本 loop 已
                        // 作废:静默退出(不发 login-failed 也不 apply ——
                        // 否则登出后被静默登回 / 旧 loop 覆盖新登录 token)。
                        if login_generation_stale(
                            state.login_generation.load(Ordering::SeqCst),
                            my_generation,
                        ) {
                            eprintln!(
                                "[auth] deep link login superseded (logout or newer login attempt), aborting retry loop"
                            );
                            break;
                        }
                        let staging = state.staging.load(Ordering::Relaxed);
                        let region = state.region();
                        // ① 先验证(refresh 会 rotate;401 → 丢弃,不落地)
                        match fetch_user_via_refresh_with_provider(
                            &refresh_token,
                            region,
                            staging,
                            callback_provider,
                        )
                        .await
                        {
                            Ok((snap, new_at, new_rt)) => {
                                // ② 先落盘 refresh_token 并生效，再在 Keychain 写入成功时持久化 provider
                                let persisted = apply_refresh_success(
                                    &state, &snap, &new_at, &new_rt, region, staging,
                                )
                                .await;
                                persist_auth_provider_with_disk(
                                    &app_clone,
                                    &state,
                                    region,
                                    callback_provider,
                                    persisted,
                                );
                                if !persisted {
                                    // 2026-08-04 review:登录显示成功但 token 没落盘
                                    // (Deny / 锁定)→ 重启后必然登出,emit warning。
                                    let _ = app_clone.emit("auth:login-warning", ());
                                }
                                let _ = app_clone.emit("auth:logged-in", &snap);
                                Step::Done
                            }
                            // 网络类且退避表未耗尽 → 放锁退避后重试(W4)
                            Err(e) if deep_link_login_should_retry(&e) && backoff.len() > 0 => {
                                eprintln!(
                                    "[auth] deep link refresh network error (retry in {}s, {} retries left): {e}",
                                    backoff.as_slice()[0],
                                    backoff.len(),
                                );
                                Step::Retry
                            }
                            // 401 / Fatal 立即失败;网络类退避耗尽也落这里
                            // (backoff.len()==0)→ login-failed。
                            Err(e) => {
                                eprintln!("[auth] deep link refresh failed: {e}");
                                let _ = app_clone.emit("auth:login-failed", e.to_string());
                                // 2026-08-31 R2 review 修复:终态失败 = 登录
                                // 有定论、retry loop 已结束,「离线重试中」
                                // 语义失效 —— 清 refresh_offline(幂等),
                                // 防 webview reload 后经 should_reemit_offline
                                // 重发 auth:refresh-offline 误显「后台重试中」
                                // (与 auth_complete_callback 失败路径同款)。
                                state.refresh_offline.store(false, Ordering::Relaxed);
                                Step::Done
                            }
                        }
                    };
                    match step {
                        Step::Done => break,
                        Step::Retry => {
                            let secs = backoff.next().copied().unwrap_or(60);
                            // 退避期间通知前端「登录重试中」(toast 有去重,
                            // 重复 emit 只重置既有 toast 的消失计时)。
                            let _ = app_clone.emit("auth:login-retrying", ());
                            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
                        }
                    }
                }
            });
        }
    }
}

/// single-instance 回调入口(review 修复):Windows/Linux 上被 scheme
/// 唤起的第二进程会立即退出,其 argv 由 tauri-plugin-single-instance
/// 转发到已运行实例(lib.rs 注册处)。这里只挑出 kaya:// 深链 URL 转给
/// `handle_deep_link_url` —— 与 on_open_url 完全同一套 dedup / CSRF /
/// refresh 管线;argv 其余项(可执行路径、cwd、非 kaya 参数)忽略。
/// macOS 上同样会被调到(2.4.3 的 macOS 实现是 /tmp Unix socket 转发,
/// 第二进程 connect 成功后由插件 exit(0),见 lib.rs 注册处注释)。
pub fn forward_argv_deep_links<R: Runtime>(app: &AppHandle<R>, argv: &[String]) {
    for arg in argv {
        let Ok(url) = url::Url::parse(arg) else {
            continue;
        };
        if is_wechat_callback_url(&url)
            || is_github_callback_url(&url)
            || is_google_callback_url(&url)
            || is_billing_callback_url(&url)
        {
            handle_deep_link_url(app, url);
        }
    }
}

/// billing callback 节流窗口(review 修复):`kaya://billing/callback`
/// 任何网页都能唤起,不节流会被反复触发造成 rotate churn(严格
/// rotation 端点,高频打它有 family revoke 风险)。窗口内只放行一次
/// 完整刷新,重复唤起直接忽略 —— 与 wechat fragment dedup 同一思路。
const BILLING_CALLBACK_THROTTLE_SECS: u64 = 60;

/// 节流判定(纯函数,方便单测):距上次放行 ≥ 窗口 → 放行并记录时刻;
/// 窗口内 → 忽略。接受时先落时间戳(刷新执行前),并发连发只放行一次。
fn should_run_billing_refresh(last: &mut Option<std::time::Instant>) -> bool {
    let now = std::time::Instant::now();
    if let Some(t) = *last {
        if now.duration_since(t) < std::time::Duration::from_secs(BILLING_CALLBACK_THROTTLE_SECS) {
            return false;
        }
    }
    *last = Some(now);
    true
}

/// 「升级性」变化判定(review 修复,纯函数):billing callback 的 query
/// 不可信(任何网页可伪造 `?status=paid` 唤起 scheme),`billing:paid`
/// toast 必须只由服务端 refresh 后的**真实 entitlement 变化**驱动:
/// - free/trial → paid(monthly/yearly)
/// - monthly → yearly(同样要求新 status 是 paid active —— 伪造/未生效
///   支付,refresh 返回 plan_id=yearly 但 has_access=false / status 非
///   active 时,也骗不出 toast)
/// - cancelled/expired → active(付费 plan 的续费/恢复)
/// - 无旧快照(本地无缓存)→ 新拿到付费 active 视为升级(首次购买)
/// 其余(续期同 plan、降级、无变化)只 emit `entitlement-updated`。
fn is_entitlement_upgrade(old: Option<&EntitlementSnapshot>, new: &EntitlementSnapshot) -> bool {
    let new_is_paid_active = new.plan != Plan::Trial && new.status == Status::Active;
    match old {
        // free/trial → paid
        Some(o) if o.plan == Plan::Trial && new_is_paid_active => true,
        // monthly → yearly(新 status 校验与其他分支一致,见 doc 注释)
        Some(o) if o.plan == Plan::Monthly && new.plan == Plan::Yearly && new_is_paid_active => {
            true
        }
        // cancelled/expired → active(限付费 plan:trial 的状态翻转与支付无关)
        Some(o) if o.status != Status::Active && new_is_paid_active => true,
        // 无旧快照 → 新拿到付费 active(首次购买)
        None if new_is_paid_active => true,
        _ => false,
    }
}

/// billing 回调旧快照的「boot 新鲜度」阈值(round-2 review 修复):冷启动
/// 由 `kaya://billing/callback` 唤起时,`spawn_initial_entitlement_fetch`
/// 的 boot refresh 与本回调竞争 op_lock —— 若 boot 先把支付后的新快照
/// 应用进来,本回调读到的 old_snap 已是支付后状态,`is_entitlement_upgrade`
/// 判 false → 「支付成功」toast 丢失,而这恰是最该弹 toast 的场景。
/// verified_at 距今 ≤ 本阈值的快照视为「boot refresh 刚应用的」,按 None
/// 处理(走「无旧快照 → 付费 active」分支)。
///
/// round-3 review 修复:本规则**只在 boot 上下文启用**(uptime <
/// `BOOT_BASELINE_UPTIME_SECS`)。原实现对长驻进程同样生效 —— 付费
/// active 用户在任意 refresh 后 30s 内,恶意网页伪造
/// `kaya://billing/callback` 会把基线当 None → 走「无旧快照 → 付费
/// active」分支 → 弹出**假**「支付成功」toast。限定 boot 窗口后,长驻
/// 进程的新鲜快照原样做基线(同 plan active → active 无升级),伪造
/// 唤起骗不出 toast;冷启动竞争场景(scheme 唤起进程,deep link 到达时
/// uptime 秒级)不受影响。
const BOOT_SNAPSHOT_FRESH_SECS: i64 = 30;

/// 「fresh 快照按 None 基线」规则的 boot 窗口(round-3 review 修复):
/// 进程 uptime 小于本阈值才启用该规则。取 60s:冷启动链路
/// (进程拉起 → setup → boot refresh 抢 op_lock → deep link 分发)
/// 秒级完成,60s 裕量足够;而「刚手动/后台 refresh 完就支付」的合法
/// 长驻场景 uptime 远超本阈值,不再被误当 None 基线。
///
/// round-4 review 残余风险声明(接受的取舍,不修复):boot 窗口内,已
/// 付费用户在 app 未运行时点击恶意网页的 `kaya://billing/callback`
/// 冷启动 kaya,仍会弹一次**假**「支付成功」toast —— billing handler
/// 先抢 op_lock 时 snapshot 本为 None,None→paid 判升级;boot refresh
/// 先应用时快照 fresh 且 uptime < 本阈值,基线同样按 None 判升级。
/// 这是 round-2「冷启动竞态下不丢真 toast」的固有镜像:客户端冷启动
/// 无可信基线(snapshot 按设计不落盘),真伪冷启动唤起不可区分。影响
/// 仅 UI 误导一次,entitlement 以服务端为准。根治需持久化基线快照,
/// 与本模块「不落盘」设计冲突,不破例。
const BOOT_BASELINE_UPTIME_SECS: u64 = 60;

/// billing 回调的升级判定基线(纯函数,方便单测):仅在 **boot 上下文**
/// (uptime < `BOOT_BASELINE_UPTIME_SECS`)且 verified_at 距今
/// ≤ `BOOT_SNAPSHOT_FRESH_SECS` 时,快照按 None 处理(理由见两个常量
/// 注释);其余原样返回。verified_at 在未来(负差值)同样视为 fresh。
fn upgrade_baseline_snapshot(
    snap: Option<EntitlementSnapshot>,
    now: chrono::DateTime<chrono::Utc>,
    uptime: std::time::Duration,
) -> Option<EntitlementSnapshot> {
    match snap {
        Some(s)
            if uptime < std::time::Duration::from_secs(BOOT_BASELINE_UPTIME_SECS)
                && (now - s.verified_at).num_seconds() <= BOOT_SNAPSHOT_FRESH_SECS =>
        {
            None
        }
        other => other,
    }
}

/// `kaya://billing/callback?status=paid&order_id=...` —— 网页端支付完成后的唤起。
///
/// query 里的 status / order_id 是不可信输入(任何网页都能唤起 scheme),
/// 只当"该刷新了"的信号;entitlement 唯一权威仍是 `/auth/refresh` 响应
/// (与 fragment 不解析 has_access / user_id 同一原则)。
///
/// review 修复两道闸:
/// - 节流(`BILLING_CALLBACK_THROTTLE_SECS`):窗口内重复唤起直接忽略,
///   防恶意网页反复唤起造成 rotate churn。
/// - `billing:paid` 门控(`is_entitlement_upgrade`):refresh 前记录旧
///   snapshot 的 plan/status,仅当刷新后发生实际「升级性」变化才 emit
///   `billing:paid` toast,否则只 emit `entitlement-updated` —— 伪造的
///   「支付成功」唤起骗不出 toast。
///
/// refresh 错误处置(round-3 review 修复):
/// - 401(Unauthorized)= token 死亡,与模块内其余「已建立会话」路径
///   (refresh_once / auth_check_entitlement)一致走
///   `apply_refresh_unauthorized` 统一清理(compare-then-clear 已防并发
///   误清;清 snapshot + emit logged-out)—— 否则死 token + 旧 snapshot
///   残留到下个 1h 周期。
/// - 其余(Network / Fatal)静默 —— focus 补刷 / 1h 周期自愈,不用错误
///   打断用户(支付已在网页侧完成,这里只是同步)。
fn handle_billing_callback<R: Runtime>(app: &AppHandle<R>) {
    let app_clone = app.clone();
    tauri::async_runtime::spawn(async move {
        let state: State<'_, AuthState> = app_clone.state();
        // 节流先判(op_lock 之前):窗口内的重复唤起不排队等锁,直接忽略。
        {
            let mut last = state.last_billing_refresh.lock();
            if !should_run_billing_refresh(&mut last) {
                eprintln!("[auth] billing callback throttled (< 60s since last), skipped");
                return;
            }
        }
        // 与 manual refresh / background tick / logout 互斥(防双发 rotate)。
        let _op_guard = state.op_lock.lock().await;
        let staging = state.staging.load(Ordering::Relaxed);
        let region = state.region();
        // 未登录(本地无 refresh token)时无可刷新,静默忽略。
        // 任何 keychain 读取错误都按「无可刷新」处理: billing 唤起只是
        // 同步信号,focus 补刷 / 1h 周期会带着完整错误处理再来。
        let refresh = match load_refresh_token_async(region, staging).await {
            Ok(r) => r,
            Err(_) => return,
        };
        // refresh 前记录旧 snapshot:`billing:paid` 只由真实「升级性」
        // 变化驱动(query 里的 status=paid 不可信)。
        //
        // round-2 review 修复:冷启动由本 scheme 唤起时,boot refresh
        // (spawn_initial_entitlement_fetch)可能已先把支付后的新快照应用
        // 进来 —— 那时读到的「旧快照」其实是支付后状态,直接做基线会让
        // is_entitlement_upgrade 判 false、丢「支付成功」toast。
        // verified_at 距今 ≤ 30s 的快照按 None 处理(见
        // `upgrade_baseline_snapshot` / `BOOT_SNAPSHOT_FRESH_SECS` 注释)。
        //
        // round-3 review 修复:该规则限定 boot 上下文 —— uptime ≥ 60s 的
        // 长驻进程不再把新鲜快照当 None(伪造唤起骗不出假 toast),见
        // `BOOT_BASELINE_UPTIME_SECS` 注释。
        let old_snap = upgrade_baseline_snapshot(
            state.snapshot.read().await.clone(),
            chrono::Utc::now(),
            state.boot_at.elapsed(),
        );
        let existing_persisted = state.persisted_provider.lock().clone();
        let provider = normalize_auth_provider(region, existing_persisted.as_deref());
        match fetch_user_via_refresh_with_provider(&refresh, region, staging, provider).await {
            Ok((snap, new_at, new_rt)) => {
                let snap = complete_session_refresh(
                    &app_clone,
                    &state,
                    snap,
                    &new_at,
                    &new_rt,
                    region,
                    staging,
                    existing_persisted.as_deref(),
                )
                .await;
                let _ = app_clone.emit("auth:entitlement-updated", &snap);
                if is_entitlement_upgrade(old_snap.as_ref(), &snap) {
                    let _ = app_clone.emit("billing:paid", ());
                }
            }
            // 401 = token 死亡:走统一清理(见 fn doc)。compare-then-clear
            // 判定 keychain 已被并发 rotate 时会整体跳过,不会误清新会话。
            Err(e) if billing_refresh_error_needs_cleanup(&e) => {
                eprintln!("[auth] billing callback refresh 401 — token dead, attempting cleanup");
                apply_refresh_unauthorized(&app_clone, &state, &refresh, region, staging).await;
            }
            Err(e) => {
                eprintln!("[auth] billing callback refresh failed: {e}");
            }
        }
    });
}

/// billing callback refresh 错误的处置判定(round-3 review 修复,纯函数):
/// `Unauthorized`(token 死亡)= true → 走 `apply_refresh_unauthorized`
/// 统一清理(与 refresh_once / auth_check_entitlement 同一路径);
/// `Network` / `Fatal` = false → 静默,focus 补刷 / 1h 周期自愈
/// (支付已在网页侧完成,这里只是同步,不用错误打断用户)。
fn billing_refresh_error_needs_cleanup(e: &RefreshError) -> bool {
    matches!(e, RefreshError::Unauthorized)
}

#[cfg(test)]
#[path = "auth_tauri_staging_test.rs"]
mod staging_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// intl: AuthState.region 默认 cn,setter 经 AtomicU8 回读。
    #[test]
    fn auth_state_region_defaults_to_cn_and_setter_roundtrips() {
        let s = AuthState::new(false);
        assert_eq!(s.region(), crate::auth_region::Region::Cn);
        s.region.store(
            crate::auth_region::Region::Intl.as_u8(),
            std::sync::atomic::Ordering::Relaxed,
        );
        assert_eq!(s.region(), crate::auth_region::Region::Intl);
    }

    /// Round-137 wire tripwire: JS 端必须发 snake_case。
    /// round-130 latent bug —— TS 端发的是 camelCase { accessToken, refreshToken },
    /// 真机 serde 必拒(paste-token 兜底链路是断的,vitest mock 抓不到)。
    /// 跟 llm_commands.rs 的 chat_args_rejects_camel_case_payload 一个性质。
    #[test]
    fn auth_complete_callback_args_deserializes_snake_case() {
        let args: AuthCompleteCallbackArgs =
            serde_json::from_str(r#"{"access_token":"at","refresh_token":"rt"}"#).unwrap();
        assert_eq!(args.access_token, "at");
        assert_eq!(args.refresh_token, "rt");
        assert_eq!(args.provider, None);
    }

    #[test]
    fn auth_complete_callback_args_deserializes_optional_provider() {
        let legacy: AuthCompleteCallbackArgs =
            serde_json::from_str(r#"{"access_token":"at","refresh_token":"rt"}"#).unwrap();
        assert_eq!(legacy.provider, None);

        let google: AuthCompleteCallbackArgs = serde_json::from_str(
            r#"{"access_token":"at","refresh_token":"rt","provider":"google"}"#,
        )
        .unwrap();
        assert_eq!(google.access_token, "at");
        assert_eq!(google.refresh_token, "rt");
        assert_eq!(google.provider.as_deref(), Some("google"));

        let bad = serde_json::from_str::<AuthCompleteCallbackArgs>(
            r#"{"accessToken":"at","refreshToken":"rt","provider":"google"}"#,
        );
        assert!(bad.is_err(), "camelCase payload must fail deserialization");
    }

    #[test]
    fn auth_complete_callback_args_rejects_camel_case() {
        let r = serde_json::from_str::<AuthCompleteCallbackArgs>(
            r#"{"accessToken":"at","refreshToken":"rt"}"#,
        );
        assert!(r.is_err(), "camelCase payload must fail deserialization");
    }

    // ---- 2026-08-25 两级门禁:登录门 / 付费门纯函数用例 ----

    fn gate_test_snapshot(plan: Plan, status: Status, expires_in_days: i64) -> EntitlementSnapshot {
        EntitlementSnapshot {
            user_id: "usr_gate".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan,
            status,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(expires_in_days)),
            subscription_expires_at: Some(
                chrono::Utc::now() + chrono::Duration::days(expires_in_days),
            ),
            verified_at: chrono::Utc::now(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn builtin_chat_principal_expires_on_paid_loss_and_environment_round_trip() {
        let state = AuthState::new(false);
        let paid = gate_test_snapshot(Plan::Monthly, Status::Active, 3);
        state.replace_snapshot(Some(paid.clone())).await;
        let principal = ChatPrincipal::capture(&state, true).await.unwrap();
        assert!(principal.with_current(&state, &mut || {}));

        let mut unpaid = paid.clone();
        unpaid.status = Status::Expired;
        state.replace_snapshot(Some(unpaid)).await;
        assert!(!principal.with_current(&state, &mut || panic!("paid access expired")));
        state.replace_snapshot(Some(paid.clone())).await;
        assert!(!principal.with_current(&state, &mut || panic!(
            "renewal must not resurrect this authorization"
        )));
        let principal = ChatPrincipal::capture(&state, true).await.unwrap();

        state.change_staging(true);
        state.change_staging(false);
        assert!(
            !principal.with_current(&state, &mut || panic!("authentication environment changed"))
        );
        let principal = ChatPrincipal::capture(&state, true).await.unwrap();
        state.replace_snapshot(None).await;
        state.replace_snapshot(Some(paid)).await;
        assert!(!principal.with_current(&state, &mut || panic!(
            "logout invalidates even the same account"
        )));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lock_current_guard_blocks_login_and_environment_epoch_changes_until_drop() {
        use std::sync::Arc;
        use std::time::Duration;

        let state = Arc::new(AuthState::new(false));
        state
            .replace_snapshot(Some(gate_test_snapshot(Plan::Monthly, Status::Active, 3)))
            .await;
        let principal = ChatPrincipal::capture(&state, true).await.unwrap();

        let guard = principal
            .lock_current(&state)
            .expect("current principal has guard");
        let thread_state = Arc::clone(&state);
        let (tx, rx) = std::sync::mpsc::channel();
        let login_bump = std::thread::spawn(move || {
            thread_state.bump_login_generation();
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "lock_current 的守卫持有期间 login_generation 不得变化"
        );
        drop(guard);
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());
        login_bump.join().unwrap();

        let principal = ChatPrincipal::capture(&state, true).await.unwrap();
        let guard = principal
            .lock_current(&state)
            .expect("re-captured principal has guard");
        let thread_state = Arc::clone(&state);
        let (tx, rx) = std::sync::mpsc::channel();
        let env_change = std::thread::spawn(move || {
            thread_state.change_staging(true);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "lock_current 的守卫持有期间环境代际不得变化"
        );
        drop(guard);
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());
        env_change.join().unwrap();
    }

    #[cfg(not(feature = "mock-auth"))]
    #[tokio::test(flavor = "current_thread")]
    async fn task9_builtin_post_rechecks_original_listener_at_first_poll() {
        use kaya_core::net::proxy::ProxyScope;
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let fixture = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&fixture)
            .await;
        let state = kaya_core::gateway::state::GatewayState::new(
            kaya_core::gateway::tokenize::Tokenizer::new([9; 32], vec![]),
        );
        let listener = kaya_core::gateway::server::serve(state.clone(), 0)
            .await
            .unwrap();
        listener.retire();
        let replacement = kaya_core::gateway::server::serve(state, 0).await.unwrap();
        let retired = listener.internal_send_authority();
        let url = format!("{}/auth/refresh", fixture.uri());
        let result = post_auth_refresh(
            &url,
            "fixture-refresh",
            Region::Cn,
            ProxyScope::Models,
            Some(&retired),
        )
        .await;
        assert!(fixture.received_requests().await.unwrap().is_empty());
        assert!(result.is_err());

        let current = replacement.internal_send_authority();
        assert!(post_auth_refresh(
            &url,
            "fixture-refresh",
            Region::Cn,
            ProxyScope::Models,
            Some(&current)
        )
        .await
        .unwrap()
        .status()
        .is_success());
        assert_eq!(fixture.received_requests().await.unwrap().len(), 1);
        replacement.stop().await;
        listener.stop().await;
    }

    #[cfg(not(feature = "mock-auth"))]
    #[tokio::test(flavor = "current_thread")]
    async fn task9_r1_builtin_rotation_settles_after_login_generation_changes() {
        use kaya_core::net::proxy::{ProxyScope, SendGate};
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let auth = app.state::<AuthState>();
        auth.replace_snapshot(Some(gate_test_snapshot(Plan::Monthly, Status::Active, 3)))
            .await;
        let principal = Arc::new(ChatPrincipal::capture(&auth, true).await.unwrap());
        let _transaction = auth.op_lock.lock().await;
        let fixture = MockServer::start().await;
        let handle = app.handle().clone();
        Mock::given(method("POST")).and(path("/auth/refresh")).respond_with(move |_: &wiremock::Request| {
            // 新登录请求先作废发送票，再等待原换票事务的 op_lock。
            handle.state::<AuthState>().bump_login_generation();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {"access_token": "fixture-new-at", "refresh_token": "fixture-new-rt",
                    "user": {"id": "usr_gate"}, "subscription": {"plan_id":"monthly",
                        "has_access": true, "expires_at": chrono::Utc::now() + chrono::Duration::days(3)}}
            }))
        }).mount(&fixture).await;
        let gate: SendGate = Arc::new({
            let principal = principal.clone();
            let app = app.handle().clone();
            move |send| principal.with_current(&app.state(), send)
        });
        let rotated = fetch_user_via_refresh_at(
            &format!("{}/auth/refresh", fixture.uri()),
            "fixture-old-rt",
            Region::Cn,
            false,
            "wechat",
            ProxyScope::Models,
            Some(&gate),
        )
        .await
        .unwrap();
        let mut stored_rt = "fixture-old-rt".to_string();
        let result = settle_chat_refresh(
            app.handle(),
            &auth,
            Some(&principal),
            Some(&gate),
            rotated,
            async |snap, at, rt| {
                apply_refresh_success_with(
                    &auth,
                    snap,
                    at,
                    rt,
                    Region::Cn,
                    false,
                    Some(&principal),
                    async |token| {
                        stored_rt = token;
                        Ok(())
                    },
                )
                .await
            },
        )
        .await;
        assert_eq!(fixture.received_requests().await.unwrap().len(), 1);
        assert_eq!(result.unwrap_err().text, BUILTIN_PRINCIPAL_CHANGED);
        assert_eq!(stored_rt, "fixture-new-rt");
        assert_eq!(
            auth.chat_token_cache.lock().as_ref().unwrap().1,
            "fixture-new-at"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settle_chat_refresh_emits_entitlement_updated_when_refresh_revokes_access() {
        use tauri::Listener;

        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let auth = app.state::<AuthState>();
        auth.replace_snapshot(Some(gate_test_snapshot(Plan::Monthly, Status::Active, 3)))
            .await;
        let principal = Arc::new(ChatPrincipal::capture(&auth, true).await.unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = seen.clone();
        let _unlisten = app.listen("auth:entitlement-updated", move |event| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(event.payload()).unwrap());
        });
        let mut expired = gate_test_snapshot(Plan::Monthly, Status::Expired, 3);
        expired.has_access = false;

        let result = settle_chat_refresh(
            app.handle(),
            &auth,
            Some(&principal),
            None,
            (
                expired.clone(),
                "fixture-new-at".into(),
                "fixture-new-rt".into(),
            ),
            async |snap, at, rt| {
                apply_refresh_success_with_confirmation(
                    &auth,
                    snap,
                    at,
                    rt,
                    Region::Cn,
                    false,
                    true,
                    Some(&principal),
                    async |_| Ok(()),
                )
                .await
            },
        )
        .await;

        assert!(result
            .unwrap_err()
            .text
            .starts_with("entitlement: subscription expired"));
        let got = seen.lock().unwrap();
        assert_eq!(got.len(), 1, "失权 snapshot 已提交时必须发布一次");
        assert_eq!(got[0]["has_access"], false);
        assert_eq!(got[0]["status"], "expired");
        assert_eq!(
            auth.snapshot.read().await.as_ref().unwrap().status,
            Status::Expired
        );
    }

    /// 目录 401 强刷成功后返回同一权益（只有 verified_at 推进）时不得再发
    /// auth:entitlement-updated：前端会把 verified_at 变化当权益变化再
    /// refresh(true)，从而无限重复 401 → 换票 → 事件。
    #[tokio::test(flavor = "current_thread")]
    async fn settle_chat_refresh_same_entitlement_does_not_emit_after_401_replay() {
        use tauri::Listener;

        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let auth = app.state::<AuthState>();
        // 真实 map_refresh_data_to_snapshot 路径：expires_at:null 的永久有效
        // 订阅两次映射必须得到同一稳定哨兵（不能是 now+100 年的动态日期）。
        let response = r#"{"code":0,"data":{"access_token":"at-old","refresh_token":"rt-old","user":{"id":"usr_gate","nickname":null,"email":null},"subscription":{"plan_id":"monthly","has_access":true,"expires_at":null}}}"#;
        let envelope: crate::auth_refresh::RefreshEnvelope =
            serde_json::from_str(response).unwrap();
        let current = crate::auth_refresh::map_refresh_data_to_snapshot(&envelope.data, "wechat");
        assert!(current.has_paid_access());
        auth.replace_snapshot(Some(current.clone())).await;
        let principal = Arc::new(ChatPrincipal::capture(&auth, true).await.unwrap());
        let events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = events.clone();
        let _unlisten = app.listen("auth:entitlement-updated", move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let envelope2: crate::auth_refresh::RefreshEnvelope =
            serde_json::from_str(response).unwrap();
        let reverified =
            crate::auth_refresh::map_refresh_data_to_snapshot(&envelope2.data, "wechat");
        assert_eq!(
            current.subscription_expires_at,
            reverified.subscription_expires_at
        );

        let result = settle_chat_refresh(
            app.handle(),
            &auth,
            Some(&principal),
            None,
            (reverified, "fixture-new-at".into(), "fixture-new-rt".into()),
            async |snap, at, rt| {
                apply_refresh_success_with_confirmation(
                    &auth,
                    snap,
                    at,
                    rt,
                    Region::Cn,
                    false,
                    true,
                    Some(&principal),
                    async |_| Ok(()),
                )
                .await
            },
        )
        .await;

        assert_eq!(result.unwrap(), "fixture-new-at");
        assert_eq!(
            events.load(Ordering::SeqCst),
            0,
            "同一 expires_at:null 响应的再次映射不得发布权益事件（否则目录 401 强刷形成无界循环）"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settle_chat_refresh_stale_account_does_not_publish_entitlement() {
        use tauri::Listener;

        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let auth = app.state::<AuthState>();
        auth.replace_snapshot(Some(gate_test_snapshot(Plan::Monthly, Status::Active, 3)))
            .await;
        let principal = Arc::new(ChatPrincipal::capture(&auth, true).await.unwrap());
        let events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = events.clone();
        let _unlisten = app.listen("auth:entitlement-updated", move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let mut replacement = gate_test_snapshot(Plan::Monthly, Status::Active, 3);
        replacement.user_id = "usr_replacement".into();
        let rotated = gate_test_snapshot(Plan::Monthly, Status::Active, 3);

        let result = settle_chat_refresh(
            app.handle(),
            &auth,
            Some(&principal),
            None,
            (rotated, "fixture-new-at".into(), "fixture-new-rt".into()),
            async |snap, at, rt| {
                apply_refresh_success_with_confirmation(
                    &auth,
                    snap,
                    at,
                    rt,
                    Region::Cn,
                    false,
                    true,
                    Some(&principal),
                    async |_| {
                        // store_tokens await 期间账号已切换到 replacement。
                        auth.replace_snapshot(Some(replacement.clone())).await;
                        Ok(())
                    },
                )
                .await
            },
        )
        .await;

        assert_eq!(result.unwrap_err().text, BUILTIN_PRINCIPAL_CHANGED);
        assert_eq!(
            events.load(Ordering::SeqCst),
            0,
            "迟到换票未提交到当前账号时不得发布旧权益快照"
        );
        assert_eq!(
            auth.snapshot.read().await.as_ref().unwrap().user_id,
            "usr_replacement"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queued_builtin_chat_token_refresh_cannot_use_replacement_account() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let auth = app.state::<AuthState>();
        let mut paid = gate_test_snapshot(Plan::Monthly, Status::Active, 3);
        auth.replace_snapshot(Some(paid.clone())).await;
        let principal = ChatPrincipal::capture(&auth, true).await.unwrap();
        let lock = auth.op_lock.lock().await;
        let token = builtin_chat_token_for_principal(
            app.handle(),
            Arc::new(principal),
            Some("jwt-old".into()),
            kaya_core::net::proxy::ProxyScope::Models,
            Arc::new(|send| {
                send();
                true
            }),
        );
        tokio::pin!(token);
        assert!(futures::poll!(&mut token).is_pending());
        paid.user_id = "replacement".into();
        auth.replace_snapshot(Some(paid)).await;
        *auth.chat_token_cache.lock() = Some((
            std::time::Instant::now(),
            "jwt-new".into(),
            Region::Cn,
            false,
        ));
        drop(lock);
        assert_eq!(token.await, Err(BUILTIN_PRINCIPAL_CHANGED.into()));
        assert_eq!(
            auth.chat_token_cache
                .lock()
                .as_ref()
                .map(|entry| entry.1.as_str()),
            Some("jwt-new")
        );
    }

    #[test]
    fn login_gate_allows_any_logged_in_snapshot() {
        let s = gate_test_snapshot(Plan::Trial, Status::Expired, 5);
        assert!(login_gate_reason(Some(&s)).is_none());
    }

    #[test]
    fn login_gate_rejects_anonymous() {
        assert_eq!(
            login_gate_reason(None).as_deref(),
            Some("entitlement: not logged in")
        );
    }

    #[test]
    fn paid_gate_rejects_anonymous_as_not_logged_in() {
        assert_eq!(
            paid_gate_reason(None, "builtin_chat").as_deref(),
            Some("entitlement: not logged in")
        );
    }

    #[test]
    fn paid_gate_rejects_expired_with_feature_and_entitlement_prefix() {
        let s = gate_test_snapshot(Plan::Monthly, Status::Expired, 5);
        let reason = paid_gate_reason(Some(&s), "builtin_chat").expect("must deny");
        assert!(
            reason.starts_with("entitlement: subscription required"),
            "got: {reason}"
        );
        assert!(reason.contains("feature=builtin_chat"), "got: {reason}");
    }

    /// Wire 格式精确串 tripwire(2026-09-06 review R2):前端
    /// `src/lib/auth.ts::entitlementFriendlyText` 按 "entitlement: " 前缀 +
    /// `/feature=(\w+)/` 解析本格式 —— 改格式(含分隔符 / 字段序 / 大小写)
    /// 必须 Rust + TS 同 PR,本用例让单边改动在 cargo test 阶段即红。
    #[test]
    fn paid_gate_reason_wire_format_exact_tripwire() {
        let s = gate_test_snapshot(Plan::Monthly, Status::Expired, 5);
        assert_eq!(
            paid_gate_reason(Some(&s), "builtin_chat").as_deref(),
            Some(
                "entitlement: subscription required (feature=builtin_chat, plan=Monthly, status=Expired)"
            )
        );
        // 前端分流依赖的全部 feature 名必须能被 /\w+/ 完整匹配(无 `-` 等)。
        // 2026-11-09 起生产付费来源收敛为 builtin_chat + remote,示例串不
        // 再用 coding_mode(避免暗示它仍是付费 feature)。
        for feature in ["builtin_chat", "remote"] {
            assert!(
                feature.chars().all(|c| c.is_alphanumeric() || c == '_'),
                "feature name must be \\w-only for the frontend regex: {feature}"
            );
        }
    }

    #[test]
    fn paid_gate_allows_trial_active_and_paying_active() {
        let trial = gate_test_snapshot(Plan::Trial, Status::Active, 5);
        assert!(paid_gate_reason(Some(&trial), "remote").is_none());
        let monthly = gate_test_snapshot(Plan::Monthly, Status::Active, 5);
        assert!(paid_gate_reason(Some(&monthly), "remote").is_none());
    }

    #[test]
    fn paid_gate_rejects_cancelled() {
        let s = gate_test_snapshot(Plan::Yearly, Status::Cancelled, 5);
        assert!(paid_gate_reason(Some(&s), "remote").is_some());
    }

    /// Round-138: chat_access_token 401 决策文本的 `entitlement:` 前缀
    /// 是前端 runAgent(llm.ts)的 grep 契约 —— 写错(拼写/大小写/缺前缀)
    /// 会让登录引导 toast 静默失效。纯函数单测锁住两条路径。
    #[test]
    fn chat_access_error_text_locks_entitlement_prefix_contract() {
        let expired = chat_access_error_text(true);
        let rotated = chat_access_error_text(false);
        // 前缀契约:runAgent grep "entitlement:" 弹登录引导。
        assert!(expired.starts_with("entitlement:"), "got: {expired}");
        assert!(rotated.starts_with("entitlement:"), "got: {rotated}");
        // 两条路径文本可区分(UI 提示不同)。
        assert!(expired.contains("session expired"));
        assert!(rotated.contains("session rotated"));
        assert_ne!(expired, rotated);
    }

    /// token 失败的**类别**必须被保留(旁路任务据此决定重试策略):
    /// 401 ⇒ 重新登录;网络 ⇒ 可重试;其它 ⇒ 永久。
    #[test]
    fn chat_token_error_kind_preserves_retry_semantics() {
        assert_eq!(
            chat_token_error_kind(&RefreshError::Unauthorized),
            ChatTokenErrorKind::Unauthorized,
            "401 ⇒ 需要重新登录"
        );
        assert_eq!(
            chat_token_error_kind(&RefreshError::Network("timeout".into())),
            ChatTokenErrorKind::Network,
            "网络 / 超时 ⇒ 可重试"
        );
        assert_eq!(
            chat_token_error_kind(&RefreshError::Fatal("403".into())),
            ChatTokenErrorKind::Permanent,
            "白名单外 status ⇒ 不可重试"
        );
    }

    /// Round-138: chat_token_cache 命中时的 JWT exp 粗判断。
    /// 服务端把 access TTL 缩到 ≤10min 时,缓存内 token 会在 TTL 内
    /// 自然失效 —— jwt_expired 让缓存与服务端实际 TTL 联动。
    #[test]
    fn jwt_expired_reads_payload_exp_without_signature() {
        // exp = 2033-01-01(远未来)→ 未过期。
        let future = "eyJhbGciOiJSUzI1NiJ9.eyJ1c2VyX2lkIjoidS0xIiwiZXhwIjoyMDAwMDAwMDAwfQ.abc";
        assert!(!jwt_expired(future), "远未来 exp 不应判过期");

        // exp = 2000-01-01(过去)→ 已过期。
        let past = "eyJhbGciOiJSUzI1NiJ9.eyJ1c2VyX2lkIjoidS0xIiwiZXhwIjoxMjM0NTY3ODAwfQ.abc";
        assert!(jwt_expired(past), "过去 exp 应判过期");

        // 边界:提前 60s 判过期 —— exp 距今 ≤60s 的 token 视为已过期
        // (本地时钟比服务端慢时,刚过期 token 会被本地判为还有效 →
        // 命中死 token → 401 循环;提前判过期主动放弃临近过期的 token)。
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let soon = make_jwt_with_exp(now + 30);
        assert!(jwt_expired(&soon), "还剩 30s 应提前判过期");
        let later = make_jwt_with_exp(now + 120);
        assert!(!jwt_expired(&later), "还剩 2min 不应判过期");

        // 非 JWT / payload 非 JSON / 无 exp → 未过期(交给服务端判定)。
        assert!(!jwt_expired("not-a-jwt"));
        assert!(!jwt_expired("a.b.c"));
        let no_exp = "eyJhbGciOiJSUzI1NiJ9.eyJ1c2VyX2lkIjoidS0xIn0.abc";
        assert!(!jwt_expired(no_exp));
    }

    /// 构造 payload 为 `{"exp":N}` 的合法三段式 JWT(header/signature
    /// 用固定占位,不验签 —— jwt_expired 只读 exp)。
    fn make_jwt_with_exp(exp: i64) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        fn b64url(b: &[u8]) -> String {
            let mut out = String::new();
            for chunk in b.chunks(3) {
                let mut n: u32 = (chunk[0] as u32) << 16;
                if chunk.len() > 1 {
                    n |= (chunk[1] as u32) << 8;
                }
                if chunk.len() > 2 {
                    n |= chunk[2] as u32;
                }
                out.push(ALPHABET[(n >> 18) as usize & 63] as char);
                out.push(ALPHABET[(n >> 12) as usize & 63] as char);
                if chunk.len() > 1 {
                    out.push(ALPHABET[(n >> 6) as usize & 63] as char);
                }
                if chunk.len() > 2 {
                    out.push(ALPHABET[n as usize & 63] as char);
                }
            }
            out
        }
        let payload = format!("{{\"exp\":{exp}}}");
        format!("eyJhbGciOiJSUzI1NiJ9.{}.sig", b64url(payload.as_bytes()))
    }

    #[test]
    fn should_clear_keychain_on_401_only_when_stored_token_is_the_dead_one() {
        // keychain 里仍是同一个死 token → 清
        assert!(should_clear_keychain_on_401(
            Some("rt_dead".to_string()),
            "rt_dead"
        ));
        // keychain 已被并发路径 rotate 成新 token → 不清(清了下次启动静默登出)
        assert!(!should_clear_keychain_on_401(
            Some("rt_new".to_string()),
            "rt_dead"
        ));
        // keychain 已无 token(其他路径先清了)→ 不清
        assert!(!should_clear_keychain_on_401(None, "rt_dead"));
    }

    #[test]
    fn should_recover_unpersisted_rt_only_when_newer_than_the_failed_token() {
        // 2026-08-04 review P1:keychain 写失败后,401 的 token 是我们 rotate
        // 掉的旧值、unpersisted_rt 持有更新版本 → 重写恢复(不清 keychain /
        // logout,避免误登出 + web 端 family revoke)。
        assert!(should_recover_unpersisted_rt(
            Some("rt_rotated_new"),
            "rt_old_dead"
        ));
        // unpersisted 不存在(无 rotate 遗愿)→ 不恢复,走正常 compare-clear。
        assert!(!should_recover_unpersisted_rt(None, "rt_old_dead"));
        // 401 的正是未落盘的新 rt(它自己死了)→ 不恢复,走正常清理。
        assert!(!should_recover_unpersisted_rt(
            Some("rt_dead_new"),
            "rt_dead_new"
        ));
    }

    #[test]
    fn should_settle_keychain_denied_at_threshold() {
        // 2026-08-04 review:连续 Deny/锁定的退避重试会弹窗风暴 + 卡占位,
        // 达到阈值即按终态落定(不再无限重试)。
        assert!(!should_settle_keychain_denied(
            0,
            KEYCHAIN_READ_FAIL_SETTLE_THRESHOLD
        ));
        assert!(!should_settle_keychain_denied(
            1,
            KEYCHAIN_READ_FAIL_SETTLE_THRESHOLD
        ));
        assert!(should_settle_keychain_denied(
            2,
            KEYCHAIN_READ_FAIL_SETTLE_THRESHOLD
        ));
        assert!(should_settle_keychain_denied(
            5,
            KEYCHAIN_READ_FAIL_SETTLE_THRESHOLD
        ));
    }

    #[test]
    fn stored_for_unauthorized_compare_treats_read_failure_as_dead_token() {
        // 2026-08-04 review:401 清理时 keychain 读被拒(PlatformFailure)若被
        // 当作 None → compare 不等 → 跳过清理 → 死 token + 旧 snapshot 残留,
        // 用户卡在「会话已更新,请重试」循环。读失败应保守按死 token 清理。
        assert_eq!(
            stored_for_unauthorized_compare(Ok("rt_new".into()), "rt_failed"),
            Some("rt_new".to_string())
        );
        // NoEntry = 真无条目,无可 compare,返回 None(保留 skip 语义)。
        assert_eq!(
            stored_for_unauthorized_compare(Err(keyring::Error::NoEntry), "rt_failed"),
            None
        );
        // 读被拒(Deny / 锁定)→ 按「keychain 里就是死 token」保守清理。
        assert_eq!(
            stored_for_unauthorized_compare(
                Err(keyring::Error::PlatformFailure(Box::new(
                    std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "user denied keychain access"
                    )
                ))),
                "rt_failed"
            ),
            Some("rt_failed".to_string())
        );
    }

    #[test]
    fn keychain_denied_settle_emits_logged_out_regardless_of_snapshot() {
        // 2026-08-04 方案 A:keychain 连续 Deny 达阈值后**无条件**按 NoEntry
        // 落定(清 snapshot + emit logged-out + 置 boot_refresh_done)。
        // 已登录用户 Deny 两次会被误落定成未登录,但立刻看到登录按钮 +
        // 后台周期可能自愈 —— 比「已登录却长时间 settled=false 无限占位
        // (AccountChip / ChatAuthGate 同时空占位)」更好。纯函数锁该契约,
        // 防回退成「有 snapshot 就保留(方案 B)」。
        assert!(settle_emits_logged_out_on_keychain_denied(false));
        assert!(settle_emits_logged_out_on_keychain_denied(true));
    }

    #[test]
    fn is_keychain_read_denied_only_for_non_noentry_errors() {
        // review minor #3:锁 read_denied gate(apply_refresh_unauthorized 的
        // 跳写/删分支)—— Ok / NoEntry 不算 denied;仅非 NoEntry 的 Err 算。
        assert!(!is_keychain_read_denied(&Ok("rt".into())));
        assert!(!is_keychain_read_denied(&Err(keyring::Error::NoEntry)));
        assert!(is_keychain_read_denied(&Err(
            keyring::Error::PlatformFailure(Box::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied"
            )))
        )));
        assert!(is_keychain_read_denied(&Err(
            keyring::Error::NoStorageAccess(Box::new(std::io::Error::new(
                std::io::ErrorKind::Other,
                "locked"
            )))
        )));
    }

    // ─── 2026-10-06 修复:NoEntry 瞬时 miss 二次确认 ─────────────────────
    // 事故:updater 原地替换 .app 后自动重启,Gatekeeper/securityd 正在评估
    // 新二进制的代码身份,窗口内(启动后 ~4s)legacy keychain 读对已存在
    // 条目返回 errSecItemNotFound —— 单次 NoEntry 直接落定把已登录用户
    // 误登出。命中 NoEntry 必须短延迟重读确认,全部仍 NoEntry 才按真未登录
    // 落定。以下测试用脚本化 read 闭包驱动纯逻辑(生产闭包 =
    // load_refresh_token_async)。

    /// 脚本读结果(keyring::Error 无 Clone,用自有枚举表达脚本再映射)。
    enum ScriptedRead {
        Ok(&'static str),
        NoEntry,
        Locked,
    }

    /// 按脚本依次返回读结果的闭包(超界后重复最后一个结果)。
    fn scripted_reads(
        script: Vec<ScriptedRead>,
    ) -> impl FnMut() -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, keyring::Error>>>,
    > {
        let mut idx = 0usize;
        move || {
            let item = script
                .get(idx)
                .unwrap_or_else(|| script.last().expect("script 非空"));
            idx += 1;
            let r = match item {
                ScriptedRead::Ok(t) => std::result::Result::Ok(t.to_string()),
                ScriptedRead::NoEntry => Err(keyring::Error::NoEntry),
                ScriptedRead::Locked => Err(keyring::Error::NoStorageAccess(Box::new(
                    std::io::Error::new(std::io::ErrorKind::Other, "locked"),
                ))),
            };
            Box::pin(async move { r })
        }
    }

    #[tokio::test]
    async fn no_entry_confirm_recovers_when_later_read_succeeds() {
        // 瞬时 miss:第一次重读仍 NoEntry(GK 评估窗口未过),第二次拿到
        // token —— 必须按 Recovered 恢复,不得落定登出。
        let mut reads = scripted_reads(vec![
            ScriptedRead::NoEntry,
            ScriptedRead::Ok("rt_recovered"),
        ]);
        let outcome = confirm_no_entry_with(&[0, 0], &mut reads).await;
        match outcome {
            NoEntryConfirm::Recovered(t) => assert_eq!(t, "rt_recovered"),
            other => panic!("瞬时 miss 后读到 token 应 Recovered,实际: {other:?}"),
        }
    }

    #[tokio::test]
    async fn no_entry_confirm_confirmed_only_after_all_reads_miss() {
        // 真未登录:每次重读都 NoEntry —— 重读次数必须打满(不得提前落定),
        // 最终 Confirmed。
        let mut reads = scripted_reads(vec![ScriptedRead::NoEntry]);
        let outcome = confirm_no_entry_with(&[0, 0], &mut reads).await;
        assert!(
            matches!(outcome, NoEntryConfirm::Confirmed),
            "全部重读仍 NoEntry 才允许 Confirmed,实际: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn no_entry_confirm_inconclusive_on_denied_stops() {
        // 重读遇到非 NoEntry 错误(锁定/被拒)—— 不能当 Confirmed 落定
        // (那是把 keychain 故障误判成未登录),也不能当 Recovered 继续;
        // 返回 Inconclusive 让调用方走退避重试,且不再继续重读(弹窗风暴)。
        let mut reads = scripted_reads(vec![ScriptedRead::Locked]);
        let outcome = confirm_no_entry_with(&[0, 0], &mut reads).await;
        assert!(
            matches!(outcome, NoEntryConfirm::Inconclusive),
            "重读被拒必须 Inconclusive,实际: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn no_entry_confirm_first_read_success_recovers_immediately() {
        // 首次重读即成功(窗口极短)—— 立即 Recovered,不再消耗后续重读。
        let calls = std::cell::Cell::new(0usize);
        let mut reads = || {
            calls.set(calls.get() + 1);
            Box::pin(async move { Ok::<String, keyring::Error>("rt".to_string()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<String, keyring::Error>>>,
                >
        };
        let outcome = confirm_no_entry_with(&[0, 0], &mut reads).await;
        assert!(matches!(outcome, NoEntryConfirm::Recovered(_)));
        assert_eq!(calls.get(), 1, "首次重读成功不应再发起后续重读");
    }

    #[test]
    fn network_retry_backoff_schedule_is_bounded() {
        // spec §7.1:网络错误指数退避,1h 周期内最多 5 次
        assert_eq!(NETWORK_RETRY_BACKOFF_SECS.len(), 5);
        let total: u64 = NETWORK_RETRY_BACKOFF_SECS.iter().sum();
        assert!(total < 3600, "backoff total {total}s must fit in 1h cycle");
        // 指数增长
        for w in NETWORK_RETRY_BACKOFF_SECS.windows(2) {
            assert!(w[1] >= w[0]);
        }
    }

    #[test]
    fn cn_users_and_website_base_keep_legacy_values() {
        assert_eq!(users_base(Region::Cn, false), "https://www.yunhouai.com");
        assert_eq!(website_base(Region::Cn, false), "https://www.yunhouai.com");
        if option_env!("KAYA_STAGING_USERS_BASE").is_none() {
            assert_eq!(users_base(Region::Cn, true), "https://www.yunhouai.com");
        }
        if option_env!("KAYA_STAGING_WEBSITE_BASE").is_none() {
            assert_eq!(website_base(Region::Cn, true), "https://www.yunhouai.com");
        }
    }

    #[test]
    fn pricing_url_lands_on_checkout_with_kaya_source() {
        // 落地 URL 经 /auth/login?next=<encoded> 中转:已登录立即 replace
        // 跳收银台,未登录登录后续跳(tripwire:source=kaya 不能丢,丢了
        // 支付完成的 kaya(-intl)://billing/callback 即时刷新不会触发)。
        let cn_stg = website_base(Region::Cn, true);
        let intl_stg = website_base(Region::Intl, true);
        assert_eq!(
            pricing_url(Region::Cn, true, Some("monthly")),
            format!(
                "{cn_stg}/auth/login?next=%2Fbilling%2Fcheckout%3Fplan%3Dmonthly%26source%3Dkaya"
            )
        );
        assert_eq!(
            pricing_url(Region::Cn, false, Some("yearly")),
            "https://www.yunhouai.com/auth/login?next=%2Fbilling%2Fcheckout%3Fplan%3Dyearly%26source%3Dkaya"
        );
        assert_eq!(
            pricing_url(Region::Intl, false, None),
            "https://yhai.dev/auth/login?next=%2Fbilling%2Fcheckout%3Fsource%3Dkaya"
        );
        assert_eq!(
            pricing_url(Region::Intl, true, None),
            format!("{intl_stg}/auth/login?next=%2Fbilling%2Fcheckout%3Fsource%3Dkaya")
        );
        // 全矩阵补齐:intl 带 plan / cn 无 plan。
        assert_eq!(
            pricing_url(Region::Intl, false, Some("yearly")),
            "https://yhai.dev/auth/login?next=%2Fbilling%2Fcheckout%3Fplan%3Dyearly%26source%3Dkaya"
        );
        assert_eq!(
            pricing_url(Region::Cn, false, None),
            "https://www.yunhouai.com/auth/login?next=%2Fbilling%2Fcheckout%3Fsource%3Dkaya"
        );
        // plan 是 IPC 入参,只放行 website 认识的两个值;其他(含 `#`/`&`
        // 注入尝试)降级为无 plan 落地 —— 否则 `source=kaya` 可能被顶进
        // fragment,支付完成的 deep-link 即时刷新静默丢失。
        assert_eq!(
            pricing_url(Region::Intl, false, Some("trial")),
            "https://yhai.dev/auth/login?next=%2Fbilling%2Fcheckout%3Fsource%3Dkaya"
        );
        assert_eq!(
            pricing_url(Region::Intl, false, Some("monthly#x")),
            "https://yhai.dev/auth/login?next=%2Fbilling%2Fcheckout%3Fsource%3Dkaya"
        );
    }

    #[test]
    fn console_url_points_at_user_console() {
        assert_eq!(
            console_url(Region::Cn, true),
            format!("{}/console", website_base(Region::Cn, true))
        );
        assert_eq!(
            console_url(Region::Cn, false),
            "https://www.yunhouai.com/console"
        );
        assert_eq!(
            console_url(Region::Intl, true),
            format!("{}/console", website_base(Region::Intl, true))
        );
        assert_eq!(console_url(Region::Intl, false), "https://yhai.dev/console");
    }

    #[test]
    fn kaya_bridge_url_follows_staging() {
        assert_eq!(
            kaya_bridge_url(Region::Cn, true),
            format!("{}/auth/kaya-bridge", website_base(Region::Cn, true))
        );
        assert_eq!(
            kaya_bridge_url(Region::Cn, false),
            // prod 的 www 前缀由 users/website_base 的 cn 分支保证(301 →
            // reqwest POST 变 GET + 微信授权回调域精确匹配,tripwire)。
            "https://www.yunhouai.com/auth/kaya-bridge"
        );
        assert_eq!(
            kaya_bridge_url(Region::Intl, true),
            format!("{}/auth/kaya-bridge", website_base(Region::Intl, true))
        );
        assert_eq!(
            kaya_bridge_url(Region::Intl, false),
            "https://yhai.dev/auth/kaya-bridge"
        );
    }

    #[test]
    fn wechat_redirect_url_contains_app_id_and_encoded_bridge() {
        let url = build_wechat_redirect_url(false);
        assert!(
            url.starts_with("https://www.yunhouai.com/auth/wechat/redirect?"),
            "url: {url}"
        );
        assert!(url.contains("app_id=yunhou-website"), "url: {url}");
        // bridge URL 必须 percent-encoded —— 里面是合法 query 值。
        // prod bridge 用 www 域(users_base/website_base 的 cn 分支保证,
        // 微信授权回调域精确匹配)。
        assert!(
            url.contains("redirect_uri=https%3A%2F%2Fwww.yunhouai.com%2Fauth%2Fkaya-bridge"),
            "url: {url}"
        );
    }

    #[test]
    fn wechat_redirect_url_carries_desktop_scheme_for_bridge_page() {
        // 2026-07-31 review 修订:此测试只验证 kaya 端**发出了**
        // desktop_scheme 信号(契约的最弱保证)。bridge 页阶段 2 是否真
        // 收到该信号,取决于账号服务端是否透传 query —— 当前不透传,
        // bridge 靠 hostname fallback 工作(见 build_wechat_redirect_url
        // 注释)。该测试**不**证明端到端 dev build OAuth 一定能唤起,只
        // 锁定 kaya 端的契约意图,留作未来账号服务端透传时立即生效。
        let prod = build_wechat_redirect_url(false);
        assert!(
            prod.contains("&desktop_scheme=kaya"),
            "prod url must carry desktop_scheme=kaya: {prod}"
        );
        let stg = build_wechat_redirect_url(true);
        assert!(
            stg.contains("&desktop_scheme=kaya-dev"),
            "staging url must carry desktop_scheme=kaya-dev: {stg}"
        );
    }

    #[test]
    fn github_redirect_url_uses_intl_contract() {
        let url = build_github_redirect_url(false);
        assert!(
            url.starts_with("https://api.yhai.dev/auth/github/redirect?"),
            "url: {url}"
        );
        assert!(url.contains("app_id=intl-website"), "url: {url}");
        assert!(
            url.contains("redirect_uri=https%3A%2F%2Fyhai.dev%2Fauth%2Fkaya-bridge"),
            "url: {url}"
        );
        assert!(url.contains("desktop_scheme=kaya-intl"), "url: {url}");
        let staging = build_github_redirect_url(true);
        let expected_users = users_base(Region::Intl, true);
        let bridge_url = kaya_bridge_url(Region::Intl, true);
        let expected_bridge = urlencoding::encode(&bridge_url);
        assert!(
            staging.starts_with(&format!("{expected_users}/auth/github/redirect?")),
            "url: {staging}"
        );
        assert!(
            staging.contains(&format!("redirect_uri={expected_bridge}")),
            "url: {staging}"
        );
        assert!(
            staging.contains("desktop_scheme=kaya-intl-dev"),
            "url: {staging}"
        );
    }

    #[test]
    fn google_redirect_url_uses_intl_contract() {
        let url = build_google_redirect_url(false);
        assert_eq!(
            url,
            "https://api.yhai.dev/auth/google/redirect?app_id=intl-website&redirect_uri=https%3A%2F%2Fyhai.dev%2Fauth%2Fkaya-bridge%2Fgoogle&desktop_scheme=kaya-intl"
        );
        let staging = build_google_redirect_url(true);
        let expected_users = users_base(Region::Intl, true);
        let google_bridge = kaya_google_bridge_url(true);
        let expected_bridge = urlencoding::encode(&google_bridge);
        assert_eq!(
            staging,
            format!("{expected_users}/auth/google/redirect?app_id=intl-website&redirect_uri={expected_bridge}&desktop_scheme=kaya-intl-dev")
        );
    }

    #[test]
    fn resolve_oauth_error_code_handles_upstream_and_backend_reasons() {
        assert_eq!(
            resolve_oauth_error_code("access_denied", "user cancelled"),
            "access_denied"
        );
        assert_eq!(
            resolve_oauth_error_code("auth_failed", "google_upstream"),
            "google_upstream"
        );
        assert_eq!(
            resolve_oauth_error_code("auth_failed", "user_suspended"),
            "user_suspended"
        );
        assert_eq!(
            resolve_oauth_error_code("auth_failed", "app_disabled"),
            "app_disabled"
        );
        assert_eq!(
            resolve_oauth_error_code("auth_failed", "evil_injected_reason"),
            "auth_failed"
        );
        assert_eq!(
            resolve_oauth_error_code("evil", "user_suspended"),
            "auth_failed"
        );
    }

    #[test]
    fn persisted_auth_provider_roundtrip_and_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AUTH_PROVIDER_FILE);
        assert_eq!(read_persisted_auth_provider(&path), None);

        write_persisted_auth_provider(&path, "google");
        assert_eq!(
            read_persisted_auth_provider(&path).as_deref(),
            Some("google")
        );

        write_persisted_auth_provider(&path, "github");
        assert_eq!(
            read_persisted_auth_provider(&path).as_deref(),
            Some("github")
        );

        // 未知 / 非 intl 值不得写入或读出
        write_persisted_auth_provider(&path, "wechat");
        assert_eq!(
            read_persisted_auth_provider(&path).as_deref(),
            Some("github")
        );
        std::fs::write(&path, r#"{"provider":"wechat"}"#).unwrap();
        assert_eq!(read_persisted_auth_provider(&path), None);
        std::fs::write(&path, "{not-json").unwrap();
        assert_eq!(read_persisted_auth_provider(&path), None);

        clear_persisted_auth_provider(&path);
        assert!(!path.exists());
        clear_persisted_auth_provider(&path); // 幂等
    }

    #[test]
    fn select_intl_provider_from_identities_rules() {
        let empty: Vec<String> = vec![];
        assert_eq!(select_intl_provider_from_identities(&empty, None), None);

        let wechat_only = vec!["wechat".to_string()];
        assert_eq!(
            select_intl_provider_from_identities(&wechat_only, Some("google")),
            None
        );

        let single_google = vec!["google".to_string()];
        assert_eq!(
            select_intl_provider_from_identities(&single_google, Some("github")),
            Some("google")
        );

        let merged = vec!["github".to_string(), "google".to_string()];
        assert_eq!(
            select_intl_provider_from_identities(&merged, Some("google")),
            Some("google")
        );
        assert_eq!(
            select_intl_provider_from_identities(&merged, Some("github")),
            Some("github")
        );
        assert_eq!(
            select_intl_provider_from_identities(&merged, None),
            Some("github")
        );
    }

    #[test]
    fn parse_intl_provider_arg_rules() {
        assert_eq!(
            parse_intl_provider_arg(Region::Cn, Some("google")),
            IntlProviderArg::Unspecified
        );
        assert_eq!(
            parse_intl_provider_arg(Region::Cn, Some("github")),
            IntlProviderArg::Unspecified
        );
        assert_eq!(
            parse_intl_provider_arg(Region::Cn, Some("auto")),
            IntlProviderArg::Unspecified
        );
        assert_eq!(
            parse_intl_provider_arg(Region::Intl, None),
            IntlProviderArg::Unspecified
        );
        assert_eq!(
            parse_intl_provider_arg(Region::Intl, Some("wechat")),
            IntlProviderArg::Unspecified
        );
        assert_eq!(
            parse_intl_provider_arg(Region::Intl, Some("unknown")),
            IntlProviderArg::Unspecified
        );
        assert_eq!(
            parse_intl_provider_arg(Region::Intl, Some("auto")),
            IntlProviderArg::AutoDetect
        );
        assert_eq!(
            parse_intl_provider_arg(Region::Intl, Some("google")),
            IntlProviderArg::Explicit("google")
        );
        assert_eq!(
            parse_intl_provider_arg(Region::Intl, Some("github")),
            IntlProviderArg::Explicit("github")
        );
    }

    #[test]
    fn peek_fresh_pending_login_provider_preserves_hint_across_retries() {
        let state = AuthState::new(true);
        assert_eq!(peek_fresh_pending_login_provider(&state), None);

        *state.pending_login_provider.lock() = Some((std::time::Instant::now(), "google"));
        assert_eq!(peek_fresh_pending_login_provider(&state), Some("google"));
        assert_eq!(peek_fresh_pending_login_provider(&state), Some("google"));
    }

    #[tokio::test]
    async fn auth_start_google_rejects_cn_region() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let err = auth_start_google(
            app.handle().clone(),
            AuthStartWechatArgs { staging: false },
            app.state::<AuthState>(),
        )
        .await
        .expect_err("cn build must reject auth_start_google");
        assert!(err.contains("intl-only"), "err: {err}");
    }

    #[cfg(feature = "mock-auth")]
    #[tokio::test]
    async fn mock_refresh_returns_snapshot_and_passthrough_refresh_token() {
        // 输入 "rt_diap":mock 分派是 `chars().rev().take(4)`(rev-take-4 quirk,
        // round-130 pre-existing 保留行为)—— "rt_diap" 反转后 take(4)="paid",
        // 命中 monthly active 分支。直写 "rt_paid_xxxx" 反而会落 trial 默认分支。
        let (snap, _at, rt) = fetch_user_via_refresh("rt_diap", Region::Cn, true)
            .await
            .unwrap();
        assert_eq!(snap.plan, crate::auth_state::Plan::Monthly);
        assert!(snap.has_paid_access());
        assert_eq!(rt, "rt_diap"); // mock 无 rotation,原样回传
    }

    #[cfg(feature = "mock-auth")]
    #[test]
    fn should_use_live_refresh_under_mock_auth_only_for_non_mock_profile_keyring() {
        assert!(!should_use_live_refresh_under_mock_auth(
            false,
            "eyJhbGciOiJIUzI1NiJ9.real.token"
        ));
        assert!(!should_use_live_refresh_under_mock_auth(true, "rt_diap"));
        assert!(!should_use_live_refresh_under_mock_auth(true, "rt_xpir"));
        assert!(should_use_live_refresh_under_mock_auth(
            true,
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.real_staging_refresh_token"
        ));
    }

    #[test]
    fn fragment_dedup_first_seen_accepted() {
        let mut recent = std::collections::HashMap::new();
        assert!(should_process_fragment(&mut recent, "frag_a"));
        // 同 fragment 60s 内 → 拒
        assert!(!should_process_fragment(&mut recent, "frag_a"));
        // 不同 fragment → 收
        assert!(should_process_fragment(&mut recent, "frag_b"));
        assert!(!should_process_fragment(&mut recent, "frag_b"));
        // A-B-A 交替(review 修复):第二个 A 仍在 60s 窗口内 → 仍拒
        assert!(should_process_fragment(&mut recent, "frag_c"));
        assert!(!should_process_fragment(&mut recent, "frag_a"));
    }

    #[test]
    fn fragment_dedup_evicts_oldest_when_full() {
        let mut recent = std::collections::HashMap::new();
        for i in 0..FRAGMENT_DEDUP_MAX_ENTRIES {
            assert!(should_process_fragment(&mut recent, &format!("frag_{i}")));
        }
        assert_eq!(recent.len(), FRAGMENT_DEDUP_MAX_ENTRIES);
        // 新 fragment 触发淘汰最老,表不超限
        assert!(should_process_fragment(&mut recent, "frag_new"));
        assert!(recent.len() <= FRAGMENT_DEDUP_MAX_ENTRIES);
        // 已存在的 fragment 在窗口内仍拒(即使表满)
        assert!(!should_process_fragment(&mut recent, "frag_new"));
    }

    #[test]
    fn pending_login_ttl_expired_counts_as_external() {
        // 刚 arm → 非 external;超 TTL → external。逻辑与 handle_deep_link_url
        // 的 matches! 判定一致,这里锁 TTL 语义本身。
        let fresh = Some(std::time::Instant::now());
        assert!(
            matches!(fresh, Some(t) if t.elapsed() < std::time::Duration::from_secs(PENDING_LOGIN_TTL_SECS))
        );
        // 2026-08-28(Windows CI 修复):stale 夹具改用 checked_sub ——
        // Windows 的 Instant 纪元是开机时刻,CI runner 全新 VM 开机
        // 不足 601s 时 `now() - 601s` 直接 underflow panic
        // (overflow when subtracting duration from instant)。物理上
        // 无法构造「开机之前」的 Instant,该场景下 stale 断言跳过;
        // 其余平台/正常 uptime 机器上照常锁 TTL 语义。
        if let Some(stale_t) = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(PENDING_LOGIN_TTL_SECS + 1))
        {
            let stale = Some(stale_t);
            assert!(
                !matches!(stale, Some(t) if t.elapsed() < std::time::Duration::from_secs(PENDING_LOGIN_TTL_SECS))
            );
        }
        let none: Option<std::time::Instant> = None;
        assert!(
            !matches!(none, Some(t) if t.elapsed() < std::time::Duration::from_secs(PENDING_LOGIN_TTL_SECS))
        );
    }

    // ─── review 修复:持久化 fragment 去重(item:浏览器恢复残留标签页重放) ───

    #[test]
    fn fragment_fingerprint_is_sha256_hex_and_hides_raw_token() {
        let frag = "token=SECRET_AT&refresh_token=SECRET_RT";
        let fp = fragment_fingerprint(frag);
        // SHA-256 hex = 64 字符;指纹绝不包含 token 原文(脱敏契约)
        assert_eq!(fp.len(), 64);
        assert!(fp.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!fp.contains("SECRET"));
        // 确定性:同 fragment 同指纹(浏览器恢复标签页是逐字节重放);
        // 不同 fragment 不同指纹
        assert_eq!(fp, fragment_fingerprint(frag));
        assert_ne!(
            fp,
            fragment_fingerprint("token=OTHER&refresh_token=SECRET_RT")
        );
    }

    #[test]
    fn persisted_fragment_dedup_rejects_replay_and_expires() {
        let now = now_unix_secs();
        let mut entries = Vec::new();
        let fp = fragment_fingerprint("token=a&refresh_token=b");
        // 首次消费 → 收
        assert!(should_process_fragment_persisted(&mut entries, &fp, now));
        // 60s 内存窗口之后的重放(1h 后,浏览器恢复残留标签页场景)→ 仍拒
        assert!(!should_process_fragment_persisted(
            &mut entries,
            &fp,
            now + 3600
        ));
        // 超 7 天 TTL → 旧指纹被清理,同指纹可再处理(family 早已过期)
        let later = now + PERSISTED_FRAGMENT_TTL_SECS + 1;
        assert!(should_process_fragment_persisted(&mut entries, &fp, later));
    }

    #[test]
    fn persisted_fragment_dedup_caps_entries() {
        let now = now_unix_secs();
        let mut entries = Vec::new();
        for i in 0..(PERSISTED_FRAGMENT_MAX_ENTRIES + 10) {
            assert!(should_process_fragment_persisted(
                &mut entries,
                &format!("fp_{i}"),
                now + i as u64
            ));
        }
        // 条数封顶;淘汰的是最旧的一批(外部垃圾 fragment 刷不爆文件)
        assert_eq!(entries.len(), PERSISTED_FRAGMENT_MAX_ENTRIES);
        assert!(!entries.iter().any(|e| e.fp == "fp_0"));
        let newest = format!("fp_{}", PERSISTED_FRAGMENT_MAX_ENTRIES + 9);
        assert!(entries.iter().any(|e| e.fp == newest));
    }

    #[test]
    fn read_consumed_fragments_roundtrip_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONSUMED_FRAGMENTS_FILE);
        let now = now_unix_secs();
        let entries = vec![
            ConsumedFragment {
                fp: "fresh".into(),
                ts: now,
            },
            ConsumedFragment {
                fp: "stale".into(),
                ts: now - PERSISTED_FRAGMENT_TTL_SECS,
            },
        ];
        write_consumed_fragments(&path, &entries);
        // write/read roundtrip 保真;超 TTL 的 "stale" 启动加载即丢弃
        let loaded = read_consumed_fragments(&path, now);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].fp, "fresh");
        // 缺失文件 → 空表(首次运行)
        let missing = dir.path().join("missing.json");
        assert!(read_consumed_fragments(&missing, now).is_empty());
        // 损坏文件 → 空表(退回 60s 内存窗口,不阻断正常登录)
        std::fs::write(&path, "{not json").unwrap();
        assert!(read_consumed_fragments(&path, now).is_empty());
    }

    // ─── round-2 review 修复:持久化闸移到 parse 之后,只对 Tokens 变体生效 ───

    #[test]
    fn only_tokens_outcome_is_fingerprinted_for_persisted_dedup() {
        // Tokens → 进 7 天指纹表
        assert!(should_persist_fragment_fingerprint(&parse_oauth_fragment(
            "token=at&refresh_token=rt"
        )));
        // Error / Invalid → 只走 60s 内存窗口,不落持久化表
        assert!(!should_persist_fragment_fingerprint(&parse_oauth_fragment(
            "error=access_denied&error_description=x"
        )));
        assert!(!should_persist_fragment_fingerprint(&parse_oauth_fragment(
            ""
        )));
        assert!(!should_persist_fragment_fingerprint(&parse_oauth_fragment(
            "token=at_only"
        )));
    }

    #[test]
    fn error_fragment_resend_after_memory_window_still_passes_both_gates() {
        // 管线纯数据复演(handle_deep_link_url 的两道闸顺序):
        // 同一 error fragment 第一次放行(60s 窗口),parse 后是 Error 变体
        // → 不落 7 天指纹表;60s+ 后重发 → 内存窗口已过期再次放行,持久化
        // 表也从未记录它 → 两道闸都过,错误事件正常再次 emit(用户重新
        // 登录不会零反馈)。
        let mut recent = std::collections::HashMap::new();
        let mut consumed: Vec<ConsumedFragment> = Vec::new();
        let frag = "error=access_denied&error_description=user%20cancelled";
        // 第一次:60s 窗口放行;Error 变体不进持久化表(consumed 保持空)
        assert!(should_process_fragment(&mut recent, frag));
        let outcome = parse_oauth_fragment(frag);
        assert!(matches!(outcome, FragmentOutcome::Error { .. }));
        assert!(!should_persist_fragment_fingerprint(&outcome));
        // 60s+ 后重发:以注入的未来时刻模拟窗口过期(不构造过去时刻
        // ——Windows 的 Instant 以开机为原点,冷启动机器上
        // now() - 61s 会下溢 panic,2026-09-28 无影云电脑 CI 实测)。
        let t0 = std::time::Instant::now();
        recent.insert(frag.to_string(), t0);
        assert!(
            should_process_fragment_at(
                &mut recent,
                frag,
                t0 + std::time::Duration::from_secs(FRAGMENT_DEDUP_SECS + 1)
            ),
            "60s+ 后同 error fragment 必须再次放行"
        );
        // 持久化表从未记录 error 指纹 → 若(错误地)查表也不会拦;
        // 这里顺手验证 7 天表对它是「首见」语义
        let fp = fragment_fingerprint(frag);
        assert!(should_process_fragment_persisted(
            &mut consumed,
            &fp,
            now_unix_secs()
        ));
    }

    #[test]
    fn tokens_fragment_replay_still_blocked_by_persisted_gate() {
        // Tokens 变体仍过 7 天闸:第一次消费落指纹;60s 内存窗口早已过期
        // (1h 后,浏览器恢复残留标签页场景)的重放 → 持久化表命中,拒。
        let frag = "token=at_x&refresh_token=rt_x";
        let outcome = parse_oauth_fragment(frag);
        assert!(matches!(outcome, FragmentOutcome::Tokens { .. }));
        assert!(should_persist_fragment_fingerprint(&outcome));
        let mut consumed = Vec::new();
        let fp = fragment_fingerprint(frag);
        let now = now_unix_secs();
        assert!(should_process_fragment_persisted(&mut consumed, &fp, now));
        assert!(!should_process_fragment_persisted(
            &mut consumed,
            &fp,
            now + 3600
        ));
    }

    // ─── review 修复:深链 refresh 速率闸 ───

    #[test]
    fn deep_link_refresh_rate_limit_blocks_beyond_window_cap() {
        // 攻击者换 fragment 值逐个触发:窗口内前 MAX 个放行,之后拒。
        let mut window: Option<(u64, u32)> = None;
        for i in 1..=DEEP_LINK_REFRESH_MAX_PER_WINDOW {
            assert!(
                allow_deep_link_refresh(1000 + i as u64, &mut window),
                "第 {i} 个必须在窗口内放行"
            );
        }
        // 窗口内第 MAX+1 个 → 拒(网络放大被截断)
        assert!(!allow_deep_link_refresh(
            1000 + DEEP_LINK_REFRESH_MAX_PER_WINDOW as u64 + 1,
            &mut window
        ));
        // 窗口过期后重置 → 恢复放行
        assert!(allow_deep_link_refresh(
            1000 + DEEP_LINK_REFRESH_WINDOW_SECS + 1,
            &mut window
        ));
    }

    #[test]
    fn deep_link_refresh_rate_limit_window_rolls_over() {
        // 窗口边界:时间推进一个窗口后,计数重置(不再因旧窗口计数被拒)。
        let mut window: Option<(u64, u32)> = None;
        assert!(allow_deep_link_refresh(0, &mut window));
        assert!(allow_deep_link_refresh(1, &mut window));
        // 60s 窗口内连续触发到上限
        for i in 2..DEEP_LINK_REFRESH_MAX_PER_WINDOW {
            assert!(allow_deep_link_refresh(1 + i as u64, &mut window));
        }
        assert!(!allow_deep_link_refresh(30, &mut window));
        // 新窗口(> 60s 后)→ 放行
        assert!(allow_deep_link_refresh(100, &mut window));
    }

    #[test]
    fn deep_link_refresh_rate_limit_is_resettable_for_tests() {
        reset_deep_link_refresh_window_for_test();
        let mut window: Option<(u64, u32)> = None;
        assert!(allow_deep_link_refresh(5, &mut window));
        assert!(allow_deep_link_refresh(6, &mut window));
    }

    // ─── review 修复:billing callback 节流 + billing:paid 门控 ───

    #[test]
    fn billing_throttle_allows_once_per_window() {
        let mut last = None;
        // 首次放行
        assert!(should_run_billing_refresh(&mut last));
        // 窗口内重复唤起(恶意网页连发)→ 忽略
        assert!(!should_run_billing_refresh(&mut last));
        // 窗口外 → 再放行(手动构造 61s 前的时间戳)
        last = Some(
            std::time::Instant::now()
                - std::time::Duration::from_secs(BILLING_CALLBACK_THROTTLE_SECS + 1),
        );
        assert!(should_run_billing_refresh(&mut last));
    }

    fn snap(plan: Plan, status: Status) -> EntitlementSnapshot {
        EntitlementSnapshot {
            user_id: "u".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan,
            status,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: None,
            verified_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn billing_paid_only_on_real_upgrade() {
        // free/trial → paid:emit
        assert!(is_entitlement_upgrade(
            Some(&snap(Plan::Trial, Status::Active)),
            &snap(Plan::Monthly, Status::Active)
        ));
        // monthly → yearly:emit
        assert!(is_entitlement_upgrade(
            Some(&snap(Plan::Monthly, Status::Active)),
            &snap(Plan::Yearly, Status::Active)
        ));
        // cancelled/expired → active(付费 plan 续费/恢复):emit
        assert!(is_entitlement_upgrade(
            Some(&snap(Plan::Monthly, Status::Cancelled)),
            &snap(Plan::Monthly, Status::Active)
        ));
        assert!(is_entitlement_upgrade(
            Some(&snap(Plan::Yearly, Status::Expired)),
            &snap(Plan::Yearly, Status::Active)
        ));
        // 无旧快照 → 新拿到付费 active(首次购买):emit
        assert!(is_entitlement_upgrade(
            None,
            &snap(Plan::Monthly, Status::Active)
        ));
        // 同 plan 续期(无升级):不 emit —— 伪造 ?status=paid 的唤起骗不出 toast
        assert!(!is_entitlement_upgrade(
            Some(&snap(Plan::Monthly, Status::Active)),
            &snap(Plan::Monthly, Status::Active)
        ));
        // trial 内状态翻转(与支付无关):不 emit
        assert!(!is_entitlement_upgrade(
            Some(&snap(Plan::Trial, Status::Expired)),
            &snap(Plan::Trial, Status::Active)
        ));
        // 无旧快照但新 snapshot 非付费:不 emit
        assert!(!is_entitlement_upgrade(
            None,
            &snap(Plan::Trial, Status::Active)
        ));
        // yearly → monthly(降级):不 emit
        assert!(!is_entitlement_upgrade(
            Some(&snap(Plan::Yearly, Status::Active)),
            &snap(Plan::Monthly, Status::Active)
        ));
        // trial → paid 但新 status 非 active(支付未生效):不 emit
        assert!(!is_entitlement_upgrade(
            Some(&snap(Plan::Trial, Status::Active)),
            &snap(Plan::Monthly, Status::Expired)
        ));
        // monthly → yearly 但新 status 非 active(round-2 review 修复:
        // 伪造/未生效支付,refresh 返回 plan_id=yearly 但 has_access=false /
        // status 非 active)—— 与其他分支一致要求 new_is_paid_active:不 emit
        assert!(!is_entitlement_upgrade(
            Some(&snap(Plan::Monthly, Status::Active)),
            &snap(Plan::Yearly, Status::Cancelled)
        ));
        assert!(!is_entitlement_upgrade(
            Some(&snap(Plan::Monthly, Status::Active)),
            &snap(Plan::Yearly, Status::Expired)
        ));
    }

    // ─── round-2 review 修复:billing 冷启动竞争(boot refresh 先应用新快照) ───

    #[test]
    fn billing_baseline_treats_boot_fresh_snapshot_as_none() {
        let now = chrono::Utc::now();
        // boot 上下文(uptime 远小于 60s 窗口,scheme 冷启动唤起秒级到达)。
        let boot_uptime = std::time::Duration::ZERO;
        // boot refresh 刚应用的快照(verified_at = now,即便内容已是支付后
        // 的 yearly active)→ 按 None 基线处理 → 走「无旧快照 → 付费 active」
        // 分支,「支付成功」toast 不丢
        let fresh = snap(Plan::Yearly, Status::Active);
        let baseline = upgrade_baseline_snapshot(Some(fresh), now, boot_uptime);
        assert!(baseline.is_none());
        assert!(is_entitlement_upgrade(
            baseline.as_ref(),
            &snap(Plan::Yearly, Status::Active)
        ));
        // 阈值边界内(29s 前)同样按 fresh 处理
        let mut within = snap(Plan::Monthly, Status::Active);
        within.verified_at = now - chrono::Duration::seconds(BOOT_SNAPSHOT_FRESH_SECS - 1);
        assert!(upgrade_baseline_snapshot(Some(within), now, boot_uptime).is_none());
        // 超阈值(31s 前验证)的是可信旧状态 → 原样保留做基线
        let mut stale = snap(Plan::Monthly, Status::Active);
        stale.verified_at = now - chrono::Duration::seconds(BOOT_SNAPSHOT_FRESH_SECS + 1);
        let baseline = upgrade_baseline_snapshot(Some(stale), now, boot_uptime);
        assert!(baseline.is_some());
        // 长驻场景不受影响:monthly active 续期 monthly active → 仍不弹 toast
        assert!(!is_entitlement_upgrade(
            baseline.as_ref(),
            &snap(Plan::Monthly, Status::Active)
        ));
        // None 原样返回 None
        assert!(upgrade_baseline_snapshot(None, now, boot_uptime).is_none());
    }

    // ─── round-3 review 修复:fresh-baseline-as-None 规则限定 boot 上下文 ───

    #[test]
    fn billing_baseline_kept_for_long_running_process() {
        // 长驻进程(uptime 超 BOOT_BASELINE_UPTIME_SECS)+ 新鲜快照
        // (手动/后台 refresh 刚应用)→ 基线**不**被丢弃。原实现对长驻
        // 进程同样启用 fresh-as-None:付费 active 用户在任意 refresh 后
        // 30s 内,恶意网页伪造 kaya://billing/callback 会把基线当 None
        // → 走「无旧快照 → 付费 active」分支弹出假「支付成功」toast。
        let now = chrono::Utc::now();
        let uptime = std::time::Duration::from_secs(BOOT_BASELINE_UPTIME_SECS + 1);
        let fresh = snap(Plan::Monthly, Status::Active);
        let baseline = upgrade_baseline_snapshot(Some(fresh), now, uptime);
        assert!(baseline.is_some(), "长驻进程的新鲜快照必须保留做基线");
        // 基线保留后:同 plan active → active 无升级,伪造唤起骗不出 toast
        assert!(!is_entitlement_upgrade(
            baseline.as_ref(),
            &snap(Plan::Monthly, Status::Active)
        ));
        // 窗口边界:uptime 恰好等于阈值同样视为已出 boot 窗口
        let edge = std::time::Duration::from_secs(BOOT_BASELINE_UPTIME_SECS);
        assert!(
            upgrade_baseline_snapshot(Some(snap(Plan::Monthly, Status::Active)), now, edge)
                .is_some()
        );
    }

    // ─── round-3 review 修复:billing callback 401 走统一清理,不静默 ───

    #[test]
    fn billing_refresh_401_routes_to_unauthorized_cleanup() {
        // 401(token 死亡)→ true:handle_billing_callback 走
        // apply_refresh_unauthorized(compare-then-clear + 清 snapshot +
        // emit logged-out),与 refresh_once / auth_check_entitlement 同一
        // 路径 —— 否则死 token + 旧 snapshot 残留到下个 1h 周期。
        assert!(billing_refresh_error_needs_cleanup(
            &RefreshError::Unauthorized
        ));
        // 网络抖动 / 白名单外 status → false:静默,focus 补刷 / 1h 周期
        // 自愈(支付已在网页侧完成,不用错误打断用户)。
        assert!(!billing_refresh_error_needs_cleanup(
            &RefreshError::Network("boom".into())
        ));
        assert!(!billing_refresh_error_needs_cleanup(&RefreshError::Fatal(
            "boom".into()
        )));
    }

    // ─── round-5 review 修复:boot_refresh_done pull 式落定信号 ───
    //
    // refresh_with_backoff 的置位时机(终态才置、退避期间不置)与
    // auth_get_snapshot 的重发 emit 依赖 AppHandle / Tauri State,无
    // Tauri test harness 不可测;这里锁死的是它们的纯判定与初始条件。

    #[test]
    fn boot_refresh_done_defaults_false() {
        // 构造(boot 链未跑)时必须为 false —— 否则 init() 的首次
        // auth_get_snapshot 会在 boot refresh 还在飞(网络退避中)时
        // 误重发 logged-out,把断网的已登录用户误落定成未登录。
        let state = AuthState::default();
        assert!(!state.boot_refresh_done.load(Ordering::Relaxed));
        let state = AuthState::new(true);
        assert!(!state.boot_refresh_done.load(Ordering::Relaxed));
    }

    #[test]
    fn logged_out_reemit_only_when_no_snapshot_and_boot_done() {
        // 真值表锁死重发条件(见 should_reemit_logged_out 注释):
        // 只有 snapshot=None 且 boot 链终态才重发;其余三种组合误发
        // 都有实际危害(误清登录态 / 误落定断网用户)。
        assert!(should_reemit_logged_out(true, true));
        assert!(!should_reemit_logged_out(false, true));
        assert!(!should_reemit_logged_out(true, false));
        assert!(!should_reemit_logged_out(false, false));
    }

    // ─── 2026-08-31 W4 review 修复:退避耗尽的离线指示 + deep-link 重试 ───

    #[test]
    fn refresh_offline_defaults_false() {
        // 与 boot_refresh_done 同理:构造时必须为 false,否则 init() 的首次
        // auth_get_snapshot 会在 boot refresh 还在飞时误重发
        // auth:refresh-offline(误报「网络异常」)。
        let state = AuthState::default();
        assert!(!state.refresh_offline.load(Ordering::Relaxed));
        let state = AuthState::new(true);
        assert!(!state.refresh_offline.load(Ordering::Relaxed));
    }

    #[test]
    fn offline_reemit_truth_table() {
        // 真值表锁死重发条件(见 should_reemit_offline 注释):
        // 只有 snapshot=None 且 boot 未终态且 offline 标志置位才重发。
        assert!(should_reemit_offline(true, false, true));
        assert!(!should_reemit_offline(false, false, true)); // 有 snapshot:gate 已放行
        assert!(!should_reemit_offline(true, true, true)); // 已终态:走 logged-out 重发
        assert!(!should_reemit_offline(true, false, false)); // 退避中:未耗尽不喊离线
    }

    #[test]
    fn deep_link_login_retries_only_network_errors() {
        // W4 重试分类锁:仅 Network(429/5xx/超时/连接失败)可退避;
        // 401 / Fatal 立即失败(重试 = 重放同一 refresh_token,family
        // revoke 风险,auth_refresh.rs 文件头注释)。
        assert!(deep_link_login_should_retry(&RefreshError::Network(
            "boom".into()
        )));
        assert!(!deep_link_login_should_retry(&RefreshError::Unauthorized));
        assert!(!deep_link_login_should_retry(&RefreshError::Fatal(
            "boom".into()
        )));
    }

    // ─── 2026-08-31 R1 review 修复:登录代际(logout / 重新扫码作废旧 retry loop) ───

    #[test]
    fn login_generation_defaults_zero_and_bumps_monotonic() {
        // 构造为 0;bump 单调递增且返回新值(deep-link Tokens 分支入口与
        // auth_logout 各 bump 一次的公共原语)。
        let state = AuthState::default();
        assert_eq!(state.login_generation.load(Ordering::SeqCst), 0);
        let g1 = state.bump_login_generation();
        let g2 = state.bump_login_generation();
        assert_eq!(g1, 1);
        assert_eq!(g2, 2);
        assert_eq!(state.login_generation.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn login_generation_stale_truth_table() {
        // 真值表锁死 loop 退出条件:代际一致 → 继续;不一致(logout /
        // 更新的登录尝试已 bump)→ 静默退出。
        assert!(!login_generation_stale(3, 3));
        assert!(login_generation_stale(4, 3)); // 被取代
        assert!(login_generation_stale(2, 3)); // 理论不可达(单调),仍按作废处理
    }

    /// R1 合并场景测试:logout 必须 ① 清 refresh_offline(stuck-true 修复)
    /// ② bump login_generation(作废旧 deep-link retry loop)。走完真实
    /// auth_logout(mock keychain 空 → 服务端撤销跳过 + clear_tokens 幂等
    /// Ok),logout 后 snapshot pull 的 offline 重发条件随之不成立
    /// (refresh_offline=false,真值表见 offline_reemit_truth_table)。
    #[tokio::test]
    async fn logout_clears_refresh_offline_and_bumps_generation() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        ensure_mock_keychain();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let state = app.state::<AuthState>();
        // 前置:退避耗尽后的 stuck 状态(offline=true)+ 已登录 snapshot
        state.refresh_offline.store(true, Ordering::Relaxed);
        *state.snapshot.write().await = Some(snap_with_verified_at(60));
        let g0 = state.login_generation.load(Ordering::SeqCst);

        auth_logout(app.handle().clone(), state)
            .await
            .expect("空 mock keychain 下 logout 应成功(NoEntry 幂等)");

        // State 是所有权参数,重新取一份继续断言。
        let state = app.state::<AuthState>();
        // ① 离线标志已清:webview reload 后 auth_get_snapshot 不再重发
        //    auth:refresh-offline(should_reemit_offline 第三参为 false)。
        assert!(!state.refresh_offline.load(Ordering::Relaxed));
        // ② 代际已 bump:在途 deep-link retry loop 下次拿到 op_lock 即退出。
        assert!(
            state.login_generation.load(Ordering::SeqCst) > g0,
            "logout 必须 bump login_generation"
        );
        // 会话态已清(既有契约,顺带防回归)
        assert!(state.snapshot.read().await.is_none());

        // logout 后 snapshot pull:返回 None 且 offline 重发判定不成立
        let snap = auth_get_snapshot(app.handle().clone(), app.state::<AuthState>())
            .await
            .expect("auth_get_snapshot 不应失败");
        assert!(snap.is_none());
        assert!(!should_reemit_offline(
            true,
            state.boot_refresh_done.load(Ordering::Relaxed),
            state.refresh_offline.load(Ordering::Relaxed),
        ));
    }

    /// R3 W4(2026-09-01):invalid / error fragment 的 login-failed emit 点
    /// 同样清 refresh_offline —— 否则「退避耗尽(offline=true)→ 重新扫码
    /// 遇到坏 fragment」后,webview reload 的 auth_get_snapshot 会重发
    /// auth:refresh-offline,误显「后台重试中」占位。
    #[tokio::test]
    async fn invalid_deep_link_fragment_clears_refresh_offline() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let state = app.state::<AuthState>();
        state.refresh_offline.store(true, Ordering::Relaxed);

        // 合法 wechat 回调形态 + 垃圾 fragment → FragmentOutcome::Invalid。
        let url = url::Url::parse("kaya://auth/wechat-callback#garbage").unwrap();
        handle_deep_link_url(app.handle(), url);

        assert!(
            !state.refresh_offline.load(Ordering::Relaxed),
            "login-failed 终态必须清 refresh_offline"
        );
    }

    /// R3 W4 对称用例:error fragment(用户拒绝授权等)同样清
    /// refresh_offline(与 Invalid 分支同构,防单点回归)。
    #[tokio::test]
    async fn error_deep_link_fragment_clears_refresh_offline() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let state = app.state::<AuthState>();
        state.refresh_offline.store(true, Ordering::Relaxed);

        let url = url::Url::parse("kaya://auth/wechat-callback#error=access_denied").unwrap();
        handle_deep_link_url(app.handle(), url);

        assert!(
            !state.refresh_offline.load(Ordering::Relaxed),
            "login-failed 终态必须清 refresh_offline"
        );
    }

    // ─── round-7 review 修复:NoEntry 清理的近期 snapshot 宽限 ───
    //
    // 冷启动 deep-link 登录成功但 store_tokens 失败时,apply_refresh_success
    // 已把 snapshot 落内存;后续 NoEntry 命中若直接清 snapshot + emit
    // logged-out,会把刚生效的登录态抢走。宽限窗口内跳过清理,留给下个
    // tick 自行判定;陈旧或无 snapshot 时仍按既定清理(防硬门失效)。

    fn snap_with_verified_at(secs_ago: i64) -> EntitlementSnapshot {
        EntitlementSnapshot {
            user_id: "u".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: Plan::Monthly,
            status: Status::Active,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: None,
            verified_at: chrono::Utc::now() - chrono::Duration::seconds(secs_ago),
        }
    }

    #[test]
    fn no_entry_skips_clear_for_recent_snapshot() {
        let now = chrono::Utc::now();
        // 窗口内(典型 apply_refresh_success 刚落内存)→ 跳过清理
        assert!(should_skip_clear_on_no_entry(
            Some(&snap_with_verified_at(0)),
            now
        ));
        assert!(should_skip_clear_on_no_entry(
            Some(&snap_with_verified_at(RECENT_SNAPSHOT_GRACE_SECS)),
            now
        ));
        // 时钟微小偏差(snapshot 在 now 之后)也按宽限处理(num_seconds().abs)
        let future = EntitlementSnapshot {
            verified_at: now + chrono::Duration::seconds(3),
            ..snap_with_verified_at(0)
        };
        assert!(should_skip_clear_on_no_entry(Some(&future), now));
    }

    #[test]
    fn no_entry_clears_for_stale_or_missing_snapshot() {
        // 窗口外 → 按既定清理(防 keychain 外部删条目后永不清的硬门失效)
        let snap = snap_with_verified_at(RECENT_SNAPSHOT_GRACE_SECS + 1);
        let now = chrono::Utc::now();
        assert!(!should_skip_clear_on_no_entry(Some(&snap), now));
        // 无 snapshot → 清理是 no-op,但必须返回 false 让分支正常 emit
        assert!(!should_skip_clear_on_no_entry(None, now));
    }

    // ─── 2026-08-23:会话终结路径的 app_log 观测 ───────────────────────────
    // 背景:prod 环境一次部署事故导致 refresh_token 401,用户被静默登出 ——
    // 401 成功清理与 NoEntry 落定两条路径此前只 eprintln(安装版 .app 不可见),
    // app_log 零线索,「为什么被登出」无法事后排查。这两个测试锁死:两条路径
    // 必须落 app_log(B-3 契约:region/staging/outcome,不含 token)。

    /// 测试进程级 mock keychain(只装一次):401/NoEntry 路径要真实读写
    /// keychain,真 macOS keychain 会弹授权框且 CI 无头环境不可用。
    /// keyring 3.6 的 mock 模块无 feature 门控,进程内内存存储。
    fn ensure_mock_keychain() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            keyring::set_default_credential_builder(keyring::mock::default_credential_builder());
        });
    }

    /// 读 temp HOME 下 app_log JSONL 全部行(HomeGuard 已把 HOME 切走)。
    fn read_app_log_lines() -> Vec<String> {
        let dir = kaya_core::app_log::io::app_log_dir();
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("app-") && name.ends_with(".jsonl") {
                if let Ok(content) = std::fs::read_to_string(e.path()) {
                    lines.extend(content.lines().map(|l| l.to_string()));
                }
            }
        }
        lines
    }

    #[tokio::test]
    async fn unauthorized_concurrent_rotate_skip_writes_app_log() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        ensure_mock_keychain();
        // keyring mock 是 per-Entry 内存存储(文档明言 no persistence other
        // than in the entry itself),无法跨 Entry 预置「keychain 持有死
        // token」—— 空 keychain(NoEntry)→ compare 不通过 → 并发幸免分支,
        // 这条是 mock 下唯一可达的端到端路径;「cleared」主路径的日志
        // payload 由下方 helper 级测试锁定。
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let state = app.state::<AuthState>();
        // 预置旧 family 的 chat token 缓存:幸免分支必须清掉(防 401 死循环)
        *state.chat_token_cache.lock() = Some((
            std::time::Instant::now(),
            "at_old_family".to_string(),
            crate::auth_region::Region::Cn,
            false,
        ));

        let cleaned = apply_refresh_unauthorized(
            &app.handle(),
            &state,
            "rt_dead",
            crate::auth_region::Region::Cn,
            false,
        )
        .await;

        assert!(!cleaned, "keychain 无此 token → 并发幸免,返回 false");
        assert!(state.chat_token_cache.lock().is_none());
        let lines = read_app_log_lines();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("\"tag\":\"auth-unauthorized\"")
                    && l.contains("skipped_concurrent_rotate")),
            "并发幸免分支必须落 app_log,实际: {lines:?}"
        );
        // B-3:payload 不含 token
        assert!(
            !lines.iter().any(|l| l.contains("rt_dead")),
            "app_log 不得含 token: {lines:?}"
        );
    }

    #[tokio::test]
    async fn unauthorized_cleared_outcome_log_payload_shape() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        // 「cleared」主路径与幸免路径共用同一个 helper —— 锁 payload 形状
        // (region/staging/outcome 三字段,无 token),grep 契约与
        // 「设置 → App 日志」的可读性都靠它。
        log_unauthorized_outcome(crate::auth_region::Region::Cn, false, "cleared", "info").await;
        let lines = read_app_log_lines();
        let hit = lines
            .iter()
            .find(|l| l.contains("\"tag\":\"auth-unauthorized\"") && l.contains("cleared"));
        let hit = hit.unwrap_or_else(|| panic!("cleared 日志缺失: {lines:?}"));
        assert!(hit.contains("\"region\":\"Cn\""), "payload: {hit}");
        assert!(hit.contains("\"staging\":false"), "payload: {hit}");
        assert!(hit.contains("\"outcome\":\"cleared\""), "payload: {hit}");
    }

    #[tokio::test]
    async fn no_entry_cleanup_writes_app_log() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        ensure_mock_keychain();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let state = app.state::<AuthState>();
        // snapshot 是 1h 前的(远超 10s 宽限)→ 真清理 + emit + 落日志
        *state.snapshot.write().await = Some(snap_with_verified_at(3600));

        let done = no_entry_cleanup(
            &app.handle(),
            &state,
            "background",
            crate::auth_region::Region::Intl,
            true,
        )
        .await;

        assert!(done);
        assert!(state.snapshot.read().await.is_none());
        let lines = read_app_log_lines();
        let hit = lines
            .iter()
            .find(|l| l.contains("\"tag\":\"auth-settle\"") && l.contains("no_entry"));
        let hit = hit.unwrap_or_else(|| panic!("NoEntry 落定必须落 app_log,实际: {lines:?}"));
        // 2026-10-06 排障教训:payload 必须带 region/staging(与
        // auth-unauthorized 日志同口径)—— 缺了这两字段,多环境部署下
        // 「为什么被登出」无法定位是哪条环境线的会话。
        assert!(hit.contains("\"region\":\"Intl\""), "payload: {hit}");
        assert!(hit.contains("\"staging\":true"), "payload: {hit}");
    }

    /// 回归锁（#18）：`AuthState::replace_snapshot` 仅在账号 / provider 切换或登出（`None`）时
    /// 持 `snapshot` 写锁递增 `account_epoch`（且先于 revoker 回调可见）；
    /// 首次登录（`None -> Some(u1)`）与同账号订阅刷新不得误递增 `account_epoch`。
    #[tokio::test]
    async fn replace_snapshot_tracks_account_epoch_on_switch_and_logout_only() {
        let state = AuthState::new(false);
        let shared_epoch = state.account_epoch();
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 0);

        let observed_at_revoke = Arc::new(parking_lot::Mutex::new(Vec::<u64>::new()));
        let obs_clone = observed_at_revoke.clone();
        let epoch_in_revoke = shared_epoch.clone();
        state.set_remote_revoker(Arc::new(move || {
            obs_clone
                .lock()
                .push(epoch_in_revoke.load(Ordering::SeqCst));
        }));

        let make_snap =
            |user_id: &str, provider: &str, plan: Plan, status: Status| EntitlementSnapshot {
                user_id: user_id.into(),
                provider: provider.into(),
                nickname: None,
                email: None,
                plan,
                status,
                has_access: true,
                trial_started_at: None,
                trial_expires_at: None,
                subscription_expires_at: None,
                verified_at: chrono::Utc::now(),
            };

        // 1. 首次登录（None -> Some(u1)）：不递增 account_epoch，不触发撤权。
        state
            .replace_snapshot(Some(make_snap(
                "u1",
                "wechat",
                Plan::Monthly,
                Status::Active,
            )))
            .await;
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 0);
        assert!(observed_at_revoke.lock().is_empty());

        // 2. 同账号订阅刷新（Active -> Expired / Cancelled / Yearly）：不递增 account_epoch。
        state
            .replace_snapshot(Some(make_snap(
                "u1",
                "wechat",
                Plan::Monthly,
                Status::Expired,
            )))
            .await;
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 0);
        state
            .replace_snapshot(Some(make_snap(
                "u1",
                "wechat",
                Plan::Yearly,
                Status::Active,
            )))
            .await;
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 0);
        assert!(observed_at_revoke.lock().is_empty());

        // 3. 账号切换（u1 -> u2）：递增至 1，且 revoker 回调内即可见到新代际 1。
        state
            .replace_snapshot(Some(make_snap(
                "u2",
                "wechat",
                Plan::Monthly,
                Status::Active,
            )))
            .await;
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 1);
        assert_eq!(*observed_at_revoke.lock(), vec![1]);

        // 4. 同 user_id 切换 provider（wechat -> github）：递增至 2。
        state
            .replace_snapshot(Some(make_snap(
                "u2",
                "github",
                Plan::Monthly,
                Status::Active,
            )))
            .await;
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 2);
        assert_eq!(*observed_at_revoke.lock(), vec![1, 2]);

        // 5. 登出（Some(u2) -> None）：递增至 3，revoker 可见 3。
        state.replace_snapshot(None).await;
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 3);
        assert_eq!(*observed_at_revoke.lock(), vec![1, 2, 3]);

        // 6. 测试辅助递增器单调递增。
        assert_eq!(state.bump_account_epoch_for_test(), 4);
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 4);
    }

    #[cfg(not(feature = "mock-auth"))]
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_intl_provider_from_identities_at_routes_through_configured_proxy() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let proxy = crate::test_support::spawn_recording_http_proxy(
            r#"{"code":0,"data":[{"provider":"google"}]}"#.to_string(),
        )
        .await;
        let config = kaya_core::net::proxy::ResolvedProxyConfig::new(
            kaya_core::net::proxy::AppProxyConfig {
                enabled: true,
                protocol: kaya_core::net::proxy::ProxyProtocol::Http,
                host: "127.0.0.1".into(),
                port: proxy.addr.port(),
                auth_enabled: false,
                username: String::new(),
                bypass: Vec::new(),
                direct_scopes: Vec::new(),
                ..kaya_core::net::proxy::AppProxyConfig::default()
            },
            None,
        )
        .unwrap();
        _proxy.install(config);

        let got = fetch_intl_provider_from_identities_at(
            "http://identities.invalid/user/identities",
            "fixture-at",
            None,
        )
        .await;

        assert_eq!(got, Some("google"));
        assert_eq!(proxy.hits(), 1);
        let reqs = proxy.requests();
        assert_eq!(reqs.len(), 1);
        let raw = reqs[0].to_ascii_lowercase();
        assert!(
            raw.contains("get http://identities.invalid/user/identities"),
            "unexpected proxy request: {}",
            reqs[0]
        );
        assert!(
            raw.contains("authorization: bearer fixture-at"),
            "missing bearer header in proxy request: {}",
            reqs[0]
        );
    }

    #[cfg(not(feature = "mock-auth"))]
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_intl_provider_from_identities_at_fails_closed_when_proxy_unavailable() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::unavailable();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/identities"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"code":0,"data":[{"provider":"google"}]}"#),
            )
            .mount(&server)
            .await;

        let got = fetch_intl_provider_from_identities_at(
            &format!("{}/user/identities", server.uri()),
            "fixture-at",
            None,
        )
        .await;
        assert_eq!(got, None);
        assert!(server.received_requests().await.unwrap().is_empty());

        let got_invalid = fetch_intl_provider_from_identities_at(
            "http://identities.invalid/user/identities",
            "fixture-at",
            None,
        )
        .await;
        assert_eq!(got_invalid, None);
    }

    #[test]
    fn consume_pending_login_is_external_checks_provider_mismatch() {
        let state = AuthState::new(false);
        let now = std::time::Instant::now();

        // 1. provider 一致且未过期 → 非 external,并清空两项 pending 标记
        *state.pending_login_since.lock() = Some(now);
        *state.pending_login_provider.lock() = Some((now, "google"));
        assert!(!consume_pending_login_is_external(&state, "google"));
        assert!(state.pending_login_since.lock().is_none());
        assert!(state.pending_login_provider.lock().is_none());

        // 2. provider 不一致(如发起 google 登录却收到 github 回调)→ 判 external
        *state.pending_login_since.lock() = Some(now);
        *state.pending_login_provider.lock() = Some((now, "google"));
        assert!(consume_pending_login_is_external(&state, "github"));
        assert!(state.pending_login_since.lock().is_none());
        assert!(state.pending_login_provider.lock().is_none());

        // 3. 无 pending → 判 external
        assert!(consume_pending_login_is_external(&state, "google"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_deep_link_url_emits_external_on_pending_provider_mismatch() {
        use std::sync::atomic::AtomicBool;
        use tauri::Listener;

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::unavailable();
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        reset_deep_link_refresh_window_for_test();

        let app = tauri::test::mock_app();
        let state = AuthState::new(false);
        state.region.store(Region::Intl.as_u8(), Ordering::Relaxed);
        app.manage(state);

        let observed_external = Arc::new(AtomicBool::new(false));
        let flag = observed_external.clone();
        let _unlisten = app.listen("auth:login-external", move |_| {
            flag.store(true, Ordering::SeqCst);
        });

        let state = app.state::<AuthState>();
        // 预先持有 op_lock,再在放锁前 bump_login_generation,保证后台 spawned
        // retry loop 在获锁瞬间立即退出、不向测试作用域外逃逸请求。
        let op_guard = state.op_lock.lock().await;
        let now = std::time::Instant::now();
        *state.pending_login_since.lock() = Some(now);
        *state.pending_login_provider.lock() = Some((now, "google"));

        let mismatch_url =
            url::Url::parse("kaya-intl://auth/github-callback#token=at_1&refresh_token=rt_1")
                .unwrap();
        handle_deep_link_url(app.handle(), mismatch_url);
        state.bump_login_generation();
        assert!(
            observed_external.load(Ordering::SeqCst),
            "pending google + github callback 必须 emit auth:login-external"
        );

        // 对照基线:pending google + google callback 不得触发 external 告警
        observed_external.store(false, Ordering::SeqCst);
        let now2 = std::time::Instant::now();
        *state.pending_login_since.lock() = Some(now2);
        *state.pending_login_provider.lock() = Some((now2, "google"));
        let match_url =
            url::Url::parse("kaya-intl://auth/google-callback#token=at_2&refresh_token=rt_2")
                .unwrap();
        handle_deep_link_url(app.handle(), match_url);
        state.bump_login_generation();
        drop(op_guard);
        assert!(
            !observed_external.load(Ordering::SeqCst),
            "pending google + google callback 不得 emit auth:login-external"
        );
    }

    #[tokio::test]
    async fn persist_auth_provider_loads_at_boot_and_clears_on_logout() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        ensure_mock_keychain();

        let app = tauri::test::mock_app();
        let state = AuthState::new(false);
        state.region.store(Region::Intl.as_u8(), Ordering::Relaxed);
        app.manage(state);

        // 先模拟一次确认 Google 登录落盘
        persist_auth_provider(
            app.handle(),
            &app.state::<AuthState>(),
            Region::Intl,
            "google",
        );
        let file = auth_provider_path(app.handle()).unwrap();
        assert_eq!(
            read_persisted_auth_provider(&file).as_deref(),
            Some("google")
        );

        // 清空内存模拟重启后 boot 加载
        *app.state::<AuthState>().persisted_provider.lock() = None;
        load_persisted_provider_into_state(app.handle());
        assert_eq!(
            app.state::<AuthState>()
                .persisted_provider
                .lock()
                .as_deref(),
            Some("google")
        );

        // auth_logout 必须同步清空内存与磁盘 auth-provider.json
        auth_logout(app.handle().clone(), app.state::<AuthState>())
            .await
            .expect("logout 应成功");
        assert!(app.state::<AuthState>().persisted_provider.lock().is_none());
        assert!(!file.exists(), "logout 后 auth-provider.json 必须删除");
    }

    #[test]
    fn decide_callback_provider_action_matrix() {
        assert_eq!(
            decide_callback_provider_action(
                Region::Cn,
                Some("wechat"),
                Some("google"),
                false,
                Some("google")
            ),
            CallbackProviderAction::UnconfirmedNoop
        );
        assert_eq!(
            decide_callback_provider_action(
                Region::Intl,
                Some("google"),
                None,
                false,
                Some("github")
            ),
            CallbackProviderAction::Confirmed("google")
        );
        assert_eq!(
            decide_callback_provider_action(
                Region::Intl,
                None,
                Some("google"),
                false,
                Some("github")
            ),
            CallbackProviderAction::Confirmed("google")
        );
        assert_eq!(
            decide_callback_provider_action(Region::Intl, None, None, true, Some("google")),
            CallbackProviderAction::KeepSameUser("google")
        );
        assert_eq!(
            decide_callback_provider_action(Region::Intl, None, None, false, Some("google")),
            CallbackProviderAction::UnconfirmedClearStale
        );
        assert_eq!(
            decide_callback_provider_action(Region::Intl, None, None, false, None),
            CallbackProviderAction::UnconfirmedNoop
        );
    }

    #[tokio::test]
    async fn replace_snapshot_allows_single_same_user_intl_backfill_without_revoking() {
        use std::sync::atomic::AtomicU32;

        let state = AuthState::new(false);
        state.region.store(Region::Intl.as_u8(), Ordering::Relaxed);
        let shared_epoch = state.account_epoch();
        let revokes = Arc::new(AtomicU32::new(0));
        let revokes_clone = revokes.clone();
        state.set_coordination_revoker(Arc::new(move || {
            revokes_clone.fetch_add(1, Ordering::SeqCst);
        }));

        let make_snap = |user_id: &str, provider: &str| EntitlementSnapshot {
            user_id: user_id.into(),
            provider: provider.into(),
            nickname: None,
            email: None,
            plan: Plan::Monthly,
            status: Status::Active,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(30)),
            verified_at: chrono::Utc::now(),
        };

        // 1. 离线/升级未确证状态先按默认 "github" 入态
        state
            .replace_snapshot_with_confirmation(Some(make_snap("u1", "github")), false)
            .await;
        let principal = ChatPrincipal::capture(&state, true).await.unwrap();
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 0);
        assert_eq!(revokes.load(Ordering::SeqCst), 0);

        // 2. 同 user_id 首次从 /user/identities 回填 "google" → 不得误判换号或撤权
        state
            .replace_snapshot_with_confirmation(Some(make_snap("u1", "google")), true)
            .await;
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 0);
        assert_eq!(revokes.load(Ordering::SeqCst), 0);
        assert!(
            principal.with_current(&state, &mut || {}),
            "未确证回填同账号真实 provider 不得使原 ChatPrincipal 失效"
        );

        // 3. 已确证后再从 "google" 切回 "github"（同 user_id）→ 必须递增代际并撤权
        state
            .replace_snapshot_with_confirmation(Some(make_snap("u1", "github")), true)
            .await;
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 1);
        assert_eq!(revokes.load(Ordering::SeqCst), 1);

        // 4. 即使处于未确证状态，切换不同 user_id（u1 -> u2）→ 必须递增代际并撤权
        state
            .replace_snapshot_with_confirmation(Some(make_snap("u1", "github")), false)
            .await;
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 1);
        state
            .replace_snapshot_with_confirmation(Some(make_snap("u2", "google")), true)
            .await;
        assert_eq!(shared_epoch.load(Ordering::SeqCst), 2);
        assert_eq!(revokes.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn persist_auth_provider_with_disk_skips_disk_when_keychain_unpersisted() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();

        let app = tauri::test::mock_app();
        let state = AuthState::new(false);
        state.region.store(Region::Intl.as_u8(), Ordering::Relaxed);
        app.manage(state);
        let file = auth_provider_path(app.handle()).unwrap();

        // Keychain 写失败时（write_disk = false）：只更新内存，不写磁盘 auth-provider.json
        persist_auth_provider_with_disk(
            app.handle(),
            &app.state::<AuthState>(),
            Region::Intl,
            "google",
            false,
        );
        assert_eq!(
            app.state::<AuthState>()
                .persisted_provider
                .lock()
                .as_deref(),
            Some("google")
        );
        assert!(!file.exists());

        // 磁盘已有旧值，Keychain 写失败（clear_disk = false）：清空内存但保留磁盘文件
        persist_auth_provider_with_disk(
            app.handle(),
            &app.state::<AuthState>(),
            Region::Intl,
            "github",
            true,
        );
        assert!(file.exists());
        clear_persisted_provider_state_with_disk(app.handle(), &app.state::<AuthState>(), false);
        assert!(app.state::<AuthState>().persisted_provider.lock().is_none());
        assert_eq!(
            read_persisted_auth_provider(&file).as_deref(),
            Some("github")
        );
    }

    #[tokio::test]
    async fn capture_paid_rejects_expired_user_with_feature_tag() {
        let state = AuthState::new(false);
        *state.snapshot.write().await = Some(EntitlementSnapshot {
            user_id: "usr_paid_test".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: Plan::Trial,
            status: Status::Expired,
            has_access: false,
            trial_started_at: None,
            trial_expires_at: Some(chrono::Utc::now() - chrono::Duration::days(1)),
            subscription_expires_at: None,
            verified_at: chrono::Utc::now(),
        });
        for feature in ["chat", "builtin_chat"] {
            let err = ChatPrincipal::capture_paid(&state, feature)
                .await
                .expect_err("expired user must fail capture_paid");
            assert!(
                err.starts_with("entitlement: subscription required"),
                "got: {err}"
            );
            assert!(err.contains(&format!("feature={feature}")), "got: {err}");
        }

        // 有效 7 天试用放行且绑定 paid_epoch。
        *state.snapshot.write().await = Some(EntitlementSnapshot {
            user_id: "usr_paid_test".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: Plan::Trial,
            status: Status::Active,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(5)),
            subscription_expires_at: None,
            verified_at: chrono::Utc::now(),
        });
        let principal = ChatPrincipal::capture_paid(&state, "chat")
            .await
            .expect("active trial must pass capture_paid");
        assert!(principal.with_current(&state, &mut || {}));
    }
}
