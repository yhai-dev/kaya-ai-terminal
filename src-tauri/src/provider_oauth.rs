//! 供应商 OAuth flow 命令与生命周期(Phase 3 Task 3)。
//!
//! 四个命令(`#[tauri::command]`;顶层参数 JS 传 providerId → Rust 收
//! provider_id):`provider_oauth_start` / `_status` / `_cancel` / `_logout`。
//! flow 状态是**纯内存**注册表(`~/.kaya/` 与 keychain 都不落 flow):
//! 进程终止即消失(「exit」语义 = 任务随之消失;写入是单次 keychain set,
//! 原子,无需额外钩子 —— 以 generation / abort 路径覆盖)。
//!
//! 流状态机([`FlowState`]):`Pending{user_code, verification_url,
//! expires_at, device_code(不进 wire)} | Denied | Expired | Error{sentinel}`;
//! 终态粘滞到下次 start / cancel / logout。status 派生:
//!   - entry Pending → `pending`(+code/url);
//!   - entry 终态 → 对应 state;
//!   - 无 entry:bundle 存在(内存 → keychain)?(expired 标记 → `expired`
//!     / 否则 `authorized`):(expired 标记 → `expired` / 否则 `idle`)。
//!
//! generation / abort(cancel / logout / delete / start-supersede):旧任务
//! 的写回一律经 generation 核对 —— 写 token **前**核(Pending + 同代),
//! 写**后**二次核(失配 → best-effort 删刚写的 token)。abort 是提前量,
//! generation 是硬闸。
//!
//! 隐私:device_code / token 绝不进 wire、日志、审计;app_log 只记
//! provider_id + 事件名 + 固定 sentinel(零上游 body 回显)。
//!
//! 跨进程互斥(Task 1 遗留)裁决:**Phase 3 不实现** —— `oauth_lock` 已
//! 进程内串行;dev / prod 交错 = fail-closed / last-writer-wins 已在
//! secret_tauri 文档化;owner.json 先例是服务互斥,凭据存储复刻成本高、
//! 收益低。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::future::BoxFuture;
use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use kaya_core::oauth::{
    authorization_extra_params, begin_browser_authorization, begin_device_authorization,
    exchange_authorization_code, generate_device_id, run_device_poll, startable_config,
    BrowserLoopback, DeviceAuthorization, DeviceMeta, DevicePoll, OAuthConfig, OAuthFlow,
    OAuthTokenBundle, OAUTH_BROWSER_DENIED, OAUTH_BROWSER_TIMEOUT, OAUTH_INVALID_RESPONSE,
    OPENAI_SCOPE, POLL_DEADLINE,
};

use crate::auth_region::Region;
use crate::auth_tauri::AuthState;
use crate::gateway_tauri::GatewayTauriState;
use crate::model_library::{
    agent_base_home, clamp_sentinel_payload, legacy_path, log_notes, provider_auth_kind,
    run_library_op_with_mode, store_path, KeychainStore, LibraryOp, LogNote,
    ModelLibraryUpsertOutcome, ModelProvider,
};
use crate::provider_auth::{
    auth_runtime, run_credential_transaction, system_now_epoch_secs, AuthRuntime,
    OAUTH_LOGOUT_FAILED, OAUTH_NOT_STARTABLE, OAUTH_PROVIDER_NOT_OAUTH, OAUTH_TOKEN_PERSIST_FAILED,
};

// ─── Wire DTO(内层 snake_case;**绝不含 device_code / token**)─────────

/// start 的返回:只有上屏内容(user_code / verification_url)与节奏参数。
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct ProviderOAuthFlowWire {
    pub provider_id: String,
    /// 恒 "pending"(start 成功即 pending;后续状态走 status 命令)。
    pub state: String,
    pub user_code: String,
    pub verification_url: String,
    pub expires_in_secs: u64,
    pub interval_secs: u64,
}

/// status 的返回:`state` 六值(idle / pending / authorized / denied /
/// expired / error);`error` 是固定 sentinel,绝不回显上游内容。
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct ProviderOAuthStatusWire {
    pub provider_id: String,
    pub state: String,
    pub user_code: Option<String>,
    pub verification_url: Option<String>,
    pub error: Option<String>,
}

/// [`DeviceAuthorization`] → flow wire(唯一出口;device_code 结构上不在
/// wire 类型里,`{:?}` 也 redacted)。
pub(crate) fn flow_wire(
    provider_id: &str,
    authorization: &DeviceAuthorization,
) -> ProviderOAuthFlowWire {
    ProviderOAuthFlowWire {
        provider_id: provider_id.to_string(),
        state: "pending".to_string(),
        user_code: authorization.user_code.clone(),
        verification_url: authorization.verification_url.clone(),
        expires_in_secs: authorization.expires_in_secs,
        interval_secs: authorization.interval_secs,
    }
}

/// status 派生(纯函数;裁决口径见模块头)。
pub(crate) fn status_wire(
    provider_id: &str,
    view: Option<&FlowView>,
    bundle_present: bool,
    expired: bool,
) -> ProviderOAuthStatusWire {
    let (state, user_code, verification_url, error) = match view {
        // 进行中的 flow 优先(pending 是用户正在看的流程)。
        Some(FlowView::Pending {
            user_code,
            verification_url,
        }) => (
            "pending",
            // 浏览器 flow(2026-10-27)没有对照码 —— 空串归一为 None,
            // 前端据此**不渲染**复制行(不是渲染一个空框)。
            (!user_code.is_empty()).then(|| user_code.clone()),
            Some(verification_url.clone()),
            None,
        ),
        // review Important:已有可用登录态时,**上一次 flow 的终态**不得把
        // UI 打成「未登录 / 已过期」—— 用户点「重新登录」后关掉浏览器
        // (15 分钟后 poll 判 Expired)会让一个 token 完全有效的 provider
        // 显示过期,并把「退出登录」(销毁性)摆到用户面前。
        _ if bundle_present && !expired => ("authorized", None, None, None),
        Some(FlowView::Denied) => ("denied", None, None, None),
        Some(FlowView::Expired) => ("expired", None, None, None),
        Some(FlowView::Error { sentinel }) => ("error", None, None, Some(sentinel.clone())),
        None if expired => ("expired", None, None, None),
        None => ("idle", None, None, None),
    };
    ProviderOAuthStatusWire {
        provider_id: provider_id.to_string(),
        state: state.to_string(),
        user_code,
        verification_url,
        error,
    }
}

// ─── flow 注册表(纯内存)───────────────────────────────────────────────

/// flow entry 状态。终态粘滞到下次 start / cancel / logout。
#[derive(Clone, PartialEq)]
pub(crate) enum FlowState {
    Pending {
        user_code: String,
        verification_url: String,
        /// epoch 秒(begin 时刻 + `expires_in`);poll 任务的 deadline 由它
        /// 换算:min(expires_at - now, POLL_DEADLINE)。
        expires_at: i64,
        /// 轮询凭据(敏感):绝不进 wire / 日志;poll 任务启动时经
        /// [`FlowRegistry::pending_flow`] 取走(entry 被清 / 换代即退出)。
        device_code: String,
    },
    Denied,
    Expired,
    Error {
        sentinel: String,
    },
}

/// 手写 redacted Debug(绝不 derive):device_code 是轮询凭据,任何
/// `{:?}` 输出不得含它;`verification_url` 只留 `scheme://host/path`
///(2026-10-28 第八轮 review:browser flow 的授权 URL query 带 state /
/// code_challenge —— 见 kaya-core 的 `debug_safe_url`)。wire / 内存里的
/// 真实 URL 不变。
impl std::fmt::Debug for FlowState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlowState::Pending {
                user_code,
                verification_url,
                expires_at,
                device_code: _,
            } => f
                .debug_struct("Pending")
                .field("user_code", user_code)
                .field(
                    "verification_url",
                    &kaya_core::oauth::debug_safe_url(verification_url),
                )
                .field("expires_at", expires_at)
                .field("device_code", &"<redacted>")
                .finish(),
            FlowState::Denied => f.write_str("Denied"),
            FlowState::Expired => f.write_str("Expired"),
            FlowState::Error { sentinel } => {
                f.debug_struct("Error").field("sentinel", sentinel).finish()
            }
        }
    }
}

/// status 派生用的 entry 视图(**刻意不含 device_code** —— 即使误用也不会
/// 把轮询凭据带上 wire)。
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FlowView {
    Pending {
        user_code: String,
        verification_url: String,
    },
    Denied,
    Expired,
    Error {
        sentinel: String,
    },
}

struct FlowEntry {
    generation: u64,
    state: FlowState,
    abort: Option<tauri::async_runtime::JoinHandle<()>>,
}

/// flow 注册表:provider_id → entry + 全局单调 generation。
///
/// generation 从 **begin 之前**就登记到 `start_generations`:cancel /
/// logout / delete 即使没有 Pending entry 也会撤销该代登记,迟到 begin
/// 因此不能安装 Pending / 启动轮询。entry 自身的 generation 继续作为
/// token 写回硬闸;两张表只保存代际与内存 flow,不落盘。
pub(crate) struct FlowRegistry {
    entries: Mutex<HashMap<String, FlowEntry>>,
    start_generations: Mutex<HashMap<String, u64>>,
    next_generation: AtomicU64,
}

impl FlowRegistry {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            start_generations: Mutex::new(HashMap::new()),
            next_generation: AtomicU64::new(0),
        }
    }

    fn allocate_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// start 的首次 await 之前登记代际;不碰既有 Pending(校验失败的 start
    /// 不杀在途 flow 的既有语义不变)。
    pub(crate) fn begin_start(&self, provider_id: &str) -> u64 {
        let generation = self.allocate_generation();
        self.start_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider_id.to_string(), generation);
        generation
    }

    pub(crate) fn is_start_current(&self, provider_id: &str, generation: u64) -> bool {
        self.start_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(provider_id)
            == Some(&generation)
    }

    /// start 失败时放弃自己的 begin 代际;只删同代记录,不碰更新 start,
    /// 也不恢复更早已失效的代际。既有 Pending 不受影响。
    pub(crate) fn abandon_start(&self, provider_id: &str, generation: u64) {
        let mut generations = self
            .start_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if generations.get(provider_id) == Some(&generation) {
            generations.remove(provider_id);
        }
    }

    /// 校验通过后取代既有 Pending,但保留本次 begin 代际。`None` = 本次
    /// start 已被 cancel / logout / delete / 更新 start 淘汰。
    pub(crate) fn supersede_pending(&self, provider_id: &str, generation: u64) -> Option<bool> {
        let generations = self
            .start_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if generations.get(provider_id) != Some(&generation) {
            return None;
        }
        // 锁序恒为 start_generations → entries;clear / install 同序。
        let removed = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(provider_id);
        let had_pending = removed.is_some();
        if let Some(handle) = removed.and_then(|entry| entry.abort) {
            handle.abort();
        }
        Some(had_pending)
    }

    /// begin 返回后的最终安装闸:只有当前 begin 代际可写 Pending。
    /// 检查与替换在同两把锁内完成,cancel 无法从中间穿过。
    pub(crate) fn install_pending_if_current(
        &self,
        provider_id: &str,
        generation: u64,
        state: FlowState,
    ) -> bool {
        let generations = self
            .start_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if generations.get(provider_id) != Some(&generation) {
            return false;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let old = entries.insert(
            provider_id.to_string(),
            FlowEntry {
                generation,
                state,
                abort: None,
            },
        );
        if let Some(handle) = old.and_then(|entry| entry.abort) {
            handle.abort();
        }
        true
    }

    /// 单元测试的直接 Pending 构造入口;生产 start 必须先走 begin 代际。
    #[cfg(test)]
    pub(crate) fn install_pending(&self, provider_id: &str, state: FlowState) -> u64 {
        let generation = self.begin_start(provider_id);
        assert!(self.supersede_pending(provider_id, generation).is_some());
        assert!(self.install_pending_if_current(provider_id, generation, state));
        generation
    }

    /// 回填 poll 任务的 abort handle。登记后到回填前的窗口里 cancel 只清
    /// entry(任务经 generation 核对自然退出);entry 已不在 / 已换代时
    /// 直接 abort,不留无人认领的轮询任务。
    pub(crate) fn attach_abort(
        &self,
        provider_id: &str,
        generation: u64,
        handle: tauri::async_runtime::JoinHandle<()>,
    ) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        match entries.get_mut(provider_id) {
            Some(entry) if entry.generation == generation => entry.abort = Some(handle),
            _ => handle.abort(),
        }
    }

    /// 撤销 begin 代际 + 移除 entry + abort 旧任务。即使 begin 尚未产生
    /// entry,删除其代际登记也会让迟到安装失败;返回值只表示是否真的
    /// 移除了 Pending(幂等)。
    pub(crate) fn clear(&self, provider_id: &str) -> bool {
        let mut generations = self
            .start_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        generations.remove(provider_id);
        // generation guard 持续到 entry 移除完成,防新 start 从中间插入后
        // 被本次 clear 误删(锁序恒为 start_generations → entries)。
        let removed = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(provider_id);
        match removed {
            Some(entry) => {
                if let Some(handle) = entry.abort {
                    handle.abort();
                }
                true
            }
            None => false,
        }
    }

    /// poll 任务启动时取 Pending 的 (device_code, expires_at)。entry 已被
    /// 清 / 换代 → None,任务立即退出(不发起轮询)。
    pub(crate) fn pending_flow(&self, provider_id: &str, generation: u64) -> Option<(String, i64)> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        match entries.get(provider_id) {
            Some(FlowEntry {
                generation: current,
                state:
                    FlowState::Pending {
                        device_code,
                        expires_at,
                        ..
                    },
                ..
            }) if *current == generation => Some((device_code.clone(), *expires_at)),
            _ => None,
        }
    }

    /// 写回前的核对:entry 存在 && generation 匹配 && state == Pending。
    pub(crate) fn is_current_pending(&self, provider_id: &str, generation: u64) -> bool {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        matches!(
            entries.get(provider_id),
            Some(FlowEntry {
                generation: current,
                state: FlowState::Pending { .. },
                ..
            }) if *current == generation
        )
    }

    /// 写终态(仅当前 generation 的 Pending 可写;迟到结果丢弃)。返回是否写入。
    pub(crate) fn set_terminal(
        &self,
        provider_id: &str,
        generation: u64,
        state: FlowState,
    ) -> bool {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        match entries.get_mut(provider_id) {
            Some(entry)
                if entry.generation == generation
                    && matches!(entry.state, FlowState::Pending { .. }) =>
            {
                entry.state = state;
                true
            }
            _ => false,
        }
    }

    /// 授权成功:移除 entry(status 派生回落到 bundle 存在 → authorized)。
    pub(crate) fn complete(&self, provider_id: &str, generation: u64) -> bool {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let current = entries.get(provider_id).is_some_and(|entry| {
            entry.generation == generation && matches!(entry.state, FlowState::Pending { .. })
        });
        if current {
            entries.remove(provider_id);
        }
        current
    }

    /// status 派生用视图。
    pub(crate) fn snapshot(&self, provider_id: &str) -> Option<FlowView> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.get(provider_id).map(|entry| match &entry.state {
            FlowState::Pending {
                user_code,
                verification_url,
                ..
            } => FlowView::Pending {
                user_code: user_code.clone(),
                verification_url: verification_url.clone(),
            },
            FlowState::Denied => FlowView::Denied,
            FlowState::Expired => FlowView::Expired,
            FlowState::Error { sentinel } => FlowView::Error {
                sentinel: sentinel.clone(),
            },
        })
    }
}

static FLOWS: OnceLock<FlowRegistry> = OnceLock::new();

/// 进程级 flow 注册表单例(生产唯一入口;测试用独立实例)。
pub(crate) fn flows() -> &'static FlowRegistry {
    FLOWS.get_or_init(FlowRegistry::new)
}

// ─── token 写回面(poll 任务)──────────────────────────────────────────

/// [`FlowTokenStore::persist`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersistOutcome {
    /// 已写入 keychain。
    Written,
    /// 锁内闸拦下(entry 已被 cancel / logout / delete / supersede 换代):
    /// 零 keychain 写。
    Skipped,
}

/// [`FlowTokenStore::cleanup`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanupOutcome {
    /// 现值 == 本任务写入的包 → 已删。
    Deleted,
    /// 现值不是本包(更新的 flow 已写入 / 已被 revoke 清掉 / 无现值)→
    /// 不动。
    Kept,
    /// keychain 读 / 删失败 → 未完成(fail-safe 不误删;调用方 warn)。
    Failed,
}

/// poll 任务的 token 写回面(refresh seam 同款 boxed future —— 生产 =
/// keychain + spawn_blocking,测试注入内存 keychain)。
pub(crate) trait FlowTokenStore: Send + Sync {
    /// 持久化 token 包。`gate` 必须在 **oauth_lock 临界区内**调用(生产
    /// 实现如此):false = 已被换代 → [`PersistOutcome::Skipped`],零写入。
    /// 闸内核 generation 与 revoke / supersede 的「先 bump(flows.clear /
    /// install_pending)后碰 keychain」次序共同成立 —— 三种交错全部安全
    /// (I-1a):闸前 bump → 跳过;闸后 bump → 写落盘但随后的写后复核把
    /// 它条件删除;revoke 先取 oauth_lock → 闸在锁内后见 bump → 跳过。
    /// `gate` 需 `'static`(要被搬进 spawn_blocking)。
    fn persist<'a>(
        &'a self,
        provider_id: &'a str,
        bundle: &'a OAuthTokenBundle,
        gate: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> BoxFuture<'a, Result<PersistOutcome, String>>;
    /// 写后失配的**条件删除**:仅当 keychain 现值 == `expected`(access
    /// token 比对)才删 —— 防「cleanup 删掉更新的 flow 刚写的 token」;
    /// 全程在 oauth_lock 内。
    fn cleanup<'a>(
        &'a self,
        provider_id: &'a str,
        expected: &'a OAuthTokenBundle,
    ) -> BoxFuture<'a, CleanupOutcome>;
    /// 撤销:无条件删 token(登出 / 删除;调用方已持 refresh_guard,
    /// 见 [`revoke_provider_with`])。
    fn revoke<'a>(&'a self, provider_id: &'a str) -> BoxFuture<'a, Result<(), String>>;
}

/// 生产实现:注入 keychain(`Arc` 以过 spawn_blocking 的 `'static` 要求;
/// 生产:Unified(macOS)= `VaultOAuthKeychain`(vault 字段 + 旧独立条目
/// 惰性迁移),Legacy(Windows)= `KeyringOAuthKeychain` + 分代模式;测试 =
/// 内存 fake)+ 存储模式。所有 keychain 访问在 oauth_lock 内。
pub(crate) struct KeychainFlowStore {
    pub(crate) kc: Arc<dyn crate::secret_tauri::OAuthKeychain + Send + Sync>,
    pub(crate) mode: crate::secret_tauri::OAuthStorageMode,
}

impl KeychainFlowStore {
    /// 生产构造:Unified(macOS)= vault 后端;Legacy(Windows)= 共享命名
    /// 空间 keyring + 分代模式。
    pub(crate) fn production(region: Region, staging: bool) -> Self {
        match crate::secret_tauri::blob_layout() {
            crate::secret_tauri::BlobLayout::Unified => Self {
                kc: Arc::new(crate::secret_tauri::VaultOAuthKeychain {
                    be: crate::isolated_test::active_secrets_backend_arc(),
                    service: crate::secret_tauri::oauth_service(region, staging),
                    region,
                    staging,
                }),
                mode: crate::secret_tauri::OAuthStorageMode::Single,
            },
            crate::secret_tauri::BlobLayout::Legacy => Self {
                kc: Arc::new(crate::secret_tauri::KeyringOAuthKeychain {
                    service: crate::secret_tauri::oauth_service(region, staging),
                }),
                mode: crate::secret_tauri::storage_mode(),
            },
        }
    }
}

impl FlowTokenStore for KeychainFlowStore {
    fn persist<'a>(
        &'a self,
        provider_id: &'a str,
        bundle: &'a OAuthTokenBundle,
        gate: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> BoxFuture<'a, Result<PersistOutcome, String>> {
        let kc = self.kc.clone();
        let mode = self.mode;
        let id = provider_id.to_string();
        let bundle = bundle.clone();
        Box::pin(async move {
            tauri::async_runtime::spawn_blocking(move || {
                // 锁内闸(I-1a):与 revoke 的「先 bump 后碰 keychain」次序
                // 配合,见 trait 文档。
                let _lock = crate::secret_tauri::oauth_lock();
                if !gate() {
                    return Ok(PersistOutcome::Skipped);
                }
                crate::secret_tauri::oauth_token_set_with(kc.as_ref(), &id, mode, &bundle)
                    .map(|()| PersistOutcome::Written)
            })
            .await
            .map_err(|e| format!("oauth token persist join: {e}"))?
        })
    }

    fn cleanup<'a>(
        &'a self,
        provider_id: &'a str,
        expected: &'a OAuthTokenBundle,
    ) -> BoxFuture<'a, CleanupOutcome> {
        let kc = self.kc.clone();
        let mode = self.mode;
        let id = provider_id.to_string();
        let expected = expected.access_token.clone();
        Box::pin(async move {
            let outcome = tauri::async_runtime::spawn_blocking(move || {
                let _lock = crate::secret_tauri::oauth_lock();
                match crate::secret_tauri::oauth_token_get_with(kc.as_ref(), &id, mode) {
                    // 现值 == 本包 → 是本任务刚写的,删。
                    Ok(Some(current)) if current.access_token == expected => {
                        match crate::secret_tauri::oauth_token_delete_with(kc.as_ref(), &id, mode) {
                            Ok(()) => CleanupOutcome::Deleted,
                            Err(_) => CleanupOutcome::Failed,
                        }
                    }
                    // 现值不是本包(更新的 flow 写入)/ 无现值 → 不动。
                    Ok(_) => CleanupOutcome::Kept,
                    Err(_) => CleanupOutcome::Failed,
                }
            })
            .await;
            outcome.unwrap_or(CleanupOutcome::Failed)
        })
    }

    fn revoke<'a>(&'a self, provider_id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        let kc = self.kc.clone();
        let mode = self.mode;
        let id = provider_id.to_string();
        Box::pin(async move {
            tauri::async_runtime::spawn_blocking(move || {
                // 与 persist / cleanup 同锁域(分代写 / 删除的编排互斥)。
                let _lock = crate::secret_tauri::oauth_lock();
                crate::secret_tauri::oauth_token_delete_with(kc.as_ref(), &id, mode)
            })
            .await
            .map_err(|e| format!("oauth token revoke join: {e}"))?
        })
    }
}

/// [`commit_authorized`] 的结果(测试断言用)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitOutcome {
    Committed,
    /// 写前失配或锁内闸拦下(cancel / logout / delete / supersede 后的
    /// 迟到结果):零写入。
    Discarded,
    /// 写后失配:刚写的 token 已条件删除(仅当现值仍是本包)。
    Superseded,
    /// 持久化失败:entry 置 Error{oauth_token_persist_failed}(仍为当前时)。
    PersistFailed,
}

/// 一次 flow 写回提交的目标(打包散参数,免 clippy::too_many_arguments)。
#[derive(Clone, Copy)]
pub(crate) struct CommitTarget<'a> {
    pub(crate) flows: &'a FlowRegistry,
    pub(crate) runtime: &'a AuthRuntime,
    pub(crate) provider_id: &'a str,
    pub(crate) generation: u64,
    /// 登录提交**成功**后的触发点(Task 6):生产 = 库 List + 网关快照重推
    /// (让 oauth 登录后路由立即可用);测试注入计数 / 记录断言。
    pub(crate) post_commit: Option<&'a (dyn Fn() + Send + Sync)>,
}

/// poll 任务拿到 `DevicePoll::Done` 后的提交编排(生产与测试共用;持久化
/// 经注入的 [`FlowTokenStore`])。
///
/// **提交臂与 revoke 经同一把 per-provider refresh guard 串行化**
/// (controller round-1 裁决,残留窗口 3):commit 先持 → revoke 等在 guard
/// 上,commit 完成(缓存写 + entry 移除)后放锁,revoke 的 forget 清掉刚
/// 写的缓存 + keychain 删;revoke 先持 → commit 等,revoke 的 clear 落定
/// 后 commit 的写前复核见失配 → `Discarded`,**零缓存写**。锁序:
/// refresh_guard → oauth_lock(revoke 与 persist 同向),无环。
///
/// 闸序(Phase 3 Task 3 裁决 + review round-1 I-1a):
/// 1. 写前核 generation + state == Pending —— 失配直接丢弃;
/// 2. 持久化:oauth_lock **锁内**再核一次(锁内闸,`gate`)—— 失配 →
///    `Skipped` → 丢弃(零写入);**锁内闸与 guard 互补**:abort 会 drop
///    在途 future(guard 随之释放),闸是「任务已被 abort / 换代」场景的
///    兜底,guard 负责「与 revoke 的清理互斥」;
/// 3. 写后原子 `complete` 是提交线性化点 —— 失配则**条件删除**刚写的
///    token(仅当现值仍是本包;读 / 删失败只 warn,不误删更新的 token);
/// 4. `complete` 成功后:内存缓存持新包 + 清 expired 标记;此后 cancel
///    找不到 Pending,不会撤销已提交 token。
pub(crate) async fn commit_authorized<S: FlowTokenStore + ?Sized>(
    target: &CommitTarget<'_>,
    store: &S,
    bundle: OAuthTokenBundle,
    gate: Box<dyn Fn() -> bool + Send + Sync>,
    notes: &mut Vec<LogNote>,
) -> CommitOutcome {
    let CommitTarget {
        flows,
        runtime,
        provider_id,
        generation,
        post_commit,
    } = *target;
    // 与 revoke 互斥(见上;写前复核必须在拿到 guard 之后)。
    let _guard = runtime.refresh_guard(provider_id).await;
    if !flows.is_current_pending(provider_id, generation) {
        return CommitOutcome::Discarded;
    }
    match store.persist(provider_id, &bundle, gate).await {
        // 锁内闸拦下(bump 在闸前):零写入。
        Ok(PersistOutcome::Skipped) => return CommitOutcome::Discarded,
        Ok(PersistOutcome::Written) => {}
        Err(_) => {
            flows.set_terminal(
                provider_id,
                generation,
                FlowState::Error {
                    sentinel: OAUTH_TOKEN_PERSIST_FAILED.to_string(),
                },
            );
            return CommitOutcome::PersistFailed;
        }
    }
    #[cfg(test)]
    tests::run_before_complete_hook(provider_id);
    if !flows.complete(provider_id, generation) {
        // 写后失配(闸后 bump):条件删除 —— 现值仍是本包才删。
        if store.cleanup(provider_id, &bundle).await == CleanupOutcome::Failed {
            notes.push(LogNote::warn(serde_json::json!({
                "event": "oauth_token_cleanup_failed",
                "provider_id": provider_id,
                "sentinel": "oauth_token_cleanup_failed",
            })));
        }
        return CommitOutcome::Superseded;
    }
    runtime.store_bundle(provider_id, bundle);
    runtime.clear_expired(provider_id);
    // Task 6:登录成功触发点(与 logout 同款的库 List + 网关快照重推)。
    // 回调是同步注入面(生产实现内部 spawn 异步任务);放在状态写入之后,
    // 回调看到的一定是新凭据。
    if let Some(post) = post_commit {
        post();
    }
    CommitOutcome::Committed
}

/// poll 任务的入参(打包成 struct:9 个裸参数会触发
/// clippy::too_many_arguments;字段即 start 命令登记 flow 时的全部现场)。
struct PollTask {
    /// 登录提交成功后的库 List + 网关快照重推(Task 6)。
    app: AppHandle,
    flows: &'static FlowRegistry,
    runtime: &'static AuthRuntime,
    region: Region,
    staging: bool,
    provider_id: String,
    generation: u64,
    preset_id: String,
    meta: DeviceMeta,
    interval_secs: u64,
}

/// [`spawn_commit`] 的自有形态(参数打包 —— 8 个裸参数会触发
/// clippy::too_many_arguments;字段即提交臂需要的全部现场)。
struct CommitTargetOwned {
    provider_id: String,
    generation: u64,
}

/// token 提交臂(设备 flow 与浏览器 flow **共用**同一事务语义):
/// 写 keychain → 写内存缓存 → post-commit(库 List + 网关快照重推)。
///
/// 提交**不随 abort 取消** —— cancel / supersede 走 `handle.abort()`,若把
/// 它切在 persist 的 await 点,keychain 写仍会落盘,但写后条件删除 / 内存缓存
/// / post_commit 全部跳过 —— 凭据与网关快照分裂。是否真正落盘由 generation
/// 闸决定(cancel / supersede 已 bump generation → 闸拦下,Skipped 零写入)。
fn spawn_commit(
    app: AppHandle,
    flows: &'static FlowRegistry,
    runtime: &'static AuthRuntime,
    region: Region,
    staging: bool,
    target: CommitTargetOwned,
    bundle: OAuthTokenBundle,
) {
    let CommitTargetOwned {
        provider_id,
        generation,
    } = target;
    let gate: Box<dyn Fn() -> bool + Send + Sync> = {
        let gate_flows = flows;
        let gate_id = provider_id.clone();
        Box::new(move || gate_flows.is_current_pending(&gate_id, generation))
    };
    let commit_pid = provider_id.clone();
    tauri::async_runtime::spawn(async move {
        // 登录成功 → 库 List + 网关快照重推(与 logout 同款)。闭包
        // 同步(内部 spawn 异步任务):commit 不等待 I/O;失败只记
        // app_log,不影响登录结果。
        let post_pid = commit_pid.clone();
        let post_commit = move || {
            app.state::<GatewayTauriState>()
                .invalidate_oauth_routes(&post_pid);
            let app = app.clone();
            let pid = post_pid.clone();
            tauri::async_runtime::spawn(async move {
                match sync_library_after_credential_change(&app, region, staging).await {
                    Ok((_providers, warnings)) => {
                        for w in warnings {
                            log_notes(vec![LogNote::warn(serde_json::json!({
                                "event": "oauth_login_library_sync_warning",
                                "provider_id": pid.clone(),
                                "warning": w,
                            }))])
                            .await;
                        }
                    }
                    Err(e) => {
                        log_notes(vec![LogNote::warn(serde_json::json!({
                            "event": "oauth_login_library_sync_failed",
                            "provider_id": pid.clone(),
                            "message": e,
                        }))])
                        .await;
                    }
                }
            });
        };
        let target = CommitTarget {
            flows,
            runtime,
            provider_id: &commit_pid,
            generation,
            post_commit: Some(&post_commit),
        };
        let mut notes = Vec::new();
        let store = KeychainFlowStore::production(region, staging);
        commit_authorized(&target, &store, bundle, gate, &mut notes).await;
        log_notes(notes).await;
    });
}

/// poll 任务:设备授权轮询 → 终态回写 / token 提交。
///
/// deadline = min(entry 的 `expires_at - now`, [`POLL_DEADLINE`])(Task 2
/// 裁决口径的等价形态:begin 到任务启动的时间差也被计入,更精确)。
async fn run_poll_task(task: PollTask) {
    let PollTask {
        app,
        flows,
        runtime,
        region,
        staging,
        provider_id,
        generation,
        preset_id,
        meta,
        interval_secs,
    } = task;
    let Some((device_code, expires_at)) = flows.pending_flow(&provider_id, generation) else {
        return;
    };
    let Some(config) = startable_config(&preset_id) else {
        flows.set_terminal(
            &provider_id,
            generation,
            FlowState::Error {
                sentinel: OAUTH_NOT_STARTABLE.to_string(),
            },
        );
        return;
    };
    let remaining = (expires_at - system_now_epoch_secs()).max(0) as u64;
    let deadline = Duration::from_secs(remaining).min(POLL_DEADLINE);
    match run_device_poll(config, &meta, &device_code, interval_secs, deadline).await {
        Ok(DevicePoll::Done(bundle)) => {
            // review I:提交臂必须**不随 abort 取消**。cancel / supersede 走
            // `handle.abort()`,若把它切在 persist 的 await 点,keychain 写
            // 仍会落盘(detached blocking 写),但写后条件删除 / 内存缓存 /
            // post_commit 全部跳过 —— 凭据与网关快照分裂。把整个提交挪进
            // detached task:是否真正落盘仍由 generation 闸决定(cancel /
            // supersede 已 bump generation → 闸拦下,Skipped 零写入)。
            spawn_commit(
                app,
                flows,
                runtime,
                region,
                staging,
                CommitTargetOwned {
                    provider_id: provider_id.clone(),
                    generation,
                },
                bundle,
            );
        }
        Ok(DevicePoll::Denied) => {
            flows.set_terminal(&provider_id, generation, FlowState::Denied);
        }
        Ok(DevicePoll::Expired) => {
            flows.set_terminal(&provider_id, generation, FlowState::Expired);
        }
        // run_device_poll 契约上只返回终态;真出现非终态(Pending /
        // SlowDown)是上游 bug 的产物 —— 落固定哨兵终态,不留永久 Pending
        // (review round-1 M-2)。
        Ok(_) => {
            if flows.set_terminal(
                &provider_id,
                generation,
                FlowState::Error {
                    sentinel: OAUTH_INVALID_RESPONSE.to_string(),
                },
            ) {
                log_notes(vec![LogNote::warn(serde_json::json!({
                    "event": "oauth_flow_failed",
                    "provider_id": provider_id,
                    "sentinel": OAUTH_INVALID_RESPONSE,
                }))])
                .await;
            }
        }
        Err(sentinel) => {
            if flows.set_terminal(
                &provider_id,
                generation,
                FlowState::Error {
                    sentinel: sentinel.clone(),
                },
            ) {
                log_notes(vec![LogNote::warn(serde_json::json!({
                    "event": "oauth_flow_failed",
                    "provider_id": provider_id,
                    "sentinel": sentinel,
                }))])
                .await;
            }
        }
    }
}

// ─── 撤销(登出 / 删除)────────────────────────────────────────────────

/// 撤销一个 provider 的 OAuth 凭据(登出 / 删除共用的可注入核心;
/// review round-1 I-1b)。
///
/// **先取 per-provider refresh 单飞锁**:等在途 refresh 落定(其写入随即
/// 被本函数的清理抹掉)，再屏蔽旧凭据、作废网关快照、清 flow 和 Keychain。
/// 删除失败时保留屏蔽标记，直到下次成功登录或撤销。
///
/// 锁序(全局单方向,无环):refresh_guard → oauth_lock(keychain 访问)→
/// entries mutex(flows.clear);三把锁都不跨层回取。revoke 与写侧闸
/// (`KeychainFlowStore::persist`)共同依赖次序不变量「**先 bump
/// (flows.clear / install_pending)后碰 keychain**」—— 不得调换。
pub(crate) async fn revoke_provider_with<S: FlowTokenStore + ?Sized>(
    runtime: &AuthRuntime,
    flows: &FlowRegistry,
    store: &S,
    provider_id: &str,
    invalidate_routes: impl FnOnce(),
) -> Result<(), String> {
    let _guard = runtime.refresh_guard(provider_id).await;
    runtime.begin_revocation(provider_id);
    invalidate_routes();
    flows.clear(provider_id);
    store.revoke(provider_id).await?;
    runtime.clear_expired(provider_id);
    Ok(())
}

/// 生产薄壳:进程级 runtime / flow 注册表 + 真实 keychain(跨 variant
/// 共享命名空间 + 平台存储模式)。
async fn revoke_provider(
    app: &AppHandle,
    region: Region,
    staging: bool,
    provider_id: &str,
) -> Result<(), String> {
    let app = app.clone();
    let provider_id = provider_id.to_string();
    run_credential_transaction(async move {
        revoke_provider_with(
            auth_runtime(),
            flows(),
            &KeychainFlowStore::production(region, staging),
            &provider_id,
            || {
                app.state::<GatewayTauriState>()
                    .invalidate_oauth_routes(&provider_id)
            },
        )
        .await
    })
    .await
}

// ─── start 前置校验链 ─────────────────────────────────────────────────

/// start 前置校验链(纯函数,零网络):provider 存在 → auth_kind == oauth
/// (读侧 None 视同 api_key)→ preset_id → 目录可启动配置。返回 preset 与
/// 目录配置(client_id / 端点只在 Rust 侧消费)。
pub(crate) fn validate_start<'a>(
    providers: &'a [ModelProvider],
    provider_id: &str,
) -> Result<(&'a str, &'static OAuthConfig), String> {
    let provider = providers
        .iter()
        .find(|p| p.id == provider_id)
        .ok_or_else(|| {
            format!(
                "model_provider_not_found:{}",
                clamp_sentinel_payload(provider_id)
            )
        })?;
    if provider_auth_kind(provider) != "oauth" {
        return Err(OAUTH_PROVIDER_NOT_OAUTH.to_string());
    }
    let preset_id = provider
        .preset_id
        .as_deref()
        .map(str::trim)
        .filter(|preset| !preset.is_empty())
        .ok_or_else(|| OAUTH_NOT_STARTABLE.to_string())?;
    let config = startable_config(preset_id).ok_or_else(|| OAUTH_NOT_STARTABLE.to_string())?;
    // review C-1:端点白名单先于登录 —— 否则一次成功的授权会把真实 token
    // 交给用户可编辑的 base_url(解析侧有同一闸,这里提前给出可行动错误)。
    if !crate::provider_auth::oauth_endpoints_allowlisted(provider) {
        return Err(crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED.to_string());
    }
    Ok((preset_id, config))
}

/// begin 之后的**库复核**(2026-10-28 复审;device flow 与 browser flow
/// 共用同一段代码 —— 两处各写一遍必然漂移:browser flow 此前就漏了这一步)。
///
/// begin 是一次真实等待(设备码往返 / loopback 端口绑定):期间库可能已被
/// 删除、`auth_kind` 被切走、preset 被换掉,或用户已经取消 / 重新发起。
/// 安装 Pending 前重读并复验,任何漂移一律 `oauth_flow_superseded`(一次
/// 迟到的 begin 不得覆盖用户刚做的取消 / 删除 / 切换)。最终 install 还会再
/// 做一次原子代际核对,封住复核与安装之间的取消窗口。
async fn revalidate_after_begin(
    provider_id: &str,
    generation: u64,
    preset_id: &str,
) -> Result<(), String> {
    if !flows().is_start_current(provider_id, generation) {
        return Err(OAUTH_FLOW_SUPERSEDED.to_string());
    }
    let current_providers = crate::model_library::read_providers_async().await?;
    let (current_preset_id, _) = validate_start(&current_providers, provider_id)?;
    if current_preset_id != preset_id || !flows().is_start_current(provider_id, generation) {
        return Err(OAUTH_FLOW_SUPERSEDED.to_string());
    }
    Ok(())
}

// ─── 浏览器 PKCE flow(2026-10-27;OpenAI ChatGPT 订阅)─────────────────

/// 浏览器 flow 的开始(授权 Code + PKCE,本机 loopback 回调)。
///
/// 纪律:
///   - **不**把 authorization code / PKCE verifier / state 放进 wire DTO、
///     日志、审计或错误消息 —— wire 只有授权 URL(上屏,可交给系统浏览器)
///     与空 user_code(浏览器 flow 没有对照码);
///   - Pending entry 的 `device_code` 恒空(浏览器 flow 无设备码),用户码
///     恒空串(前端据此不渲染复制行);
///   - callback 等待最多 15 分钟(`CALLBACK_DEADLINE`);用户取消 / logout /
///     delete 会 abort 任务,loopback listener 随之关闭。
async fn start_browser_flow(
    app: AppHandle,
    region: Region,
    staging: bool,
    meta: DeviceMeta,
    target: BrowserStartTarget<'_>,
) -> Result<ProviderOAuthFlowWire, String> {
    let BrowserStartTarget {
        provider_id,
        generation,
        preset_id,
        config,
    } = target;
    // ① begin:绑 loopback 端口(1455 → 1457)+ 生成 PKCE / state + 组授权 URL。
    let session =
        begin_browser_authorization(config, &authorization_extra_params(), OPENAI_SCOPE).await?;
    let authorization_url = session.authorization_url().to_string();
    let redirect_uri = session.redirect_uri().to_string();
    let verifier = session.verifier().to_string();
    // ①' 安装 Pending 前重读库复核(2026-10-28 复审):begin 期间库可能已被
    // 删除 / 切 auth_kind / 换 preset,用户也可能已取消或重新发起 —— 与
    // device flow **共用**同一段复核,漂移一律 `oauth_flow_superseded`。
    // 出错即 return,session 随之 drop(loopback listener 关闭,不留后台监听)。
    revalidate_after_begin(provider_id, generation, preset_id).await?;
    // ② 安装 Pending(user_code 空串;verification_url = 授权 URL)。
    let expires_at = system_now_epoch_secs() + (15 * 60);
    if !flows().install_pending_if_current(
        provider_id,
        generation,
        FlowState::Pending {
            user_code: String::new(),
            verification_url: authorization_url.clone(),
            expires_at,
            // 浏览器 flow 没有设备码 —— 恒空串(绝不塞任何凭据)。
            device_code: String::new(),
        },
    ) {
        return Err(OAUTH_FLOW_SUPERSEDED.to_string());
    }
    // ③ spawn 回调任务:等 callback → 换 token → 提交(与设备 flow 同一
    // 提交事务)。
    let handle = tauri::async_runtime::spawn(run_browser_task(BrowserTask {
        app: app.clone(),
        flows: flows(),
        runtime: auth_runtime(),
        region,
        staging,
        provider_id: provider_id.to_string(),
        generation,
        preset_id: preset_id.to_string(),
        meta,
        session,
        redirect_uri,
        verifier,
    }));
    flows().attach_abort(provider_id, generation, handle);
    Ok(browser_flow_wire(provider_id, &authorization_url))
}

/// 浏览器 flow 的 wire DTO(单一出口)。
///
/// 结构上**只有**授权 URL —— 没有 authorization code、没有 PKCE verifier、
/// 没有 state、更没有 token(这三个只在 Rust 内存里流转)。`user_code` 恒空
/// 串:浏览器 flow 没有对照码,前端据此不渲染复制行。
pub(crate) fn browser_flow_wire(
    provider_id: &str,
    authorization_url: &str,
) -> ProviderOAuthFlowWire {
    ProviderOAuthFlowWire {
        provider_id: provider_id.to_string(),
        state: "pending".to_string(),
        user_code: String::new(),
        verification_url: authorization_url.to_string(),
        expires_in_secs: 15 * 60,
        interval_secs: 0,
    }
}

/// 浏览器 flow 的开始现场(参数打包 —— 8 个裸参数会触发
/// clippy::too_many_arguments)。
struct BrowserStartTarget<'a> {
    provider_id: &'a str,
    generation: u64,
    preset_id: &'a str,
    config: &'static OAuthConfig,
}

/// 浏览器 flow 的运行现场。
struct BrowserTask {
    app: AppHandle,
    flows: &'static FlowRegistry,
    runtime: &'static AuthRuntime,
    region: Region,
    staging: bool,
    provider_id: String,
    generation: u64,
    preset_id: String,
    meta: DeviceMeta,
    /// 已绑定的 loopback 会话(等回调)。
    session: BrowserLoopback,
    /// 本次会话的 redirect_uri(换 token 时原样回传)。
    redirect_uri: String,
    /// 本次会话的 code_verifier(换 token 时用;敏感,绝不外泄)。
    verifier: String,
}

/// 浏览器 flow 任务:等 callback → 换 token → 提交。
async fn run_browser_task(task: BrowserTask) {
    let BrowserTask {
        app,
        flows,
        runtime,
        region,
        staging,
        provider_id,
        generation,
        preset_id,
        meta,
        session,
        redirect_uri,
        verifier,
    } = task;
    // ① 等回调(最多 15 分钟;取消 / logout / delete 会 abort 本任务)。
    let code = match session.await_code().await {
        Ok(code) => code,
        Err(sentinel) => {
            let terminal = match sentinel.as_str() {
                OAUTH_BROWSER_DENIED => FlowState::Denied,
                OAUTH_BROWSER_TIMEOUT => FlowState::Expired,
                _ => FlowState::Error { sentinel },
            };
            flows.set_terminal(&provider_id, generation, terminal);
            return;
        }
    };
    // ② 换 token(authorization_code + PKCE verifier)。
    let Some(config) = startable_config(&preset_id) else {
        flows.set_terminal(
            &provider_id,
            generation,
            FlowState::Error {
                sentinel: OAUTH_NOT_STARTABLE.to_string(),
            },
        );
        return;
    };
    let bundle =
        match exchange_authorization_code(config, &code, &verifier, &redirect_uri, &meta.device_id)
            .await
        {
            Ok(bundle) => bundle,
            Err(sentinel) => {
                flows.set_terminal(&provider_id, generation, FlowState::Error { sentinel });
                return;
            }
        };
    // ③ 提交(与设备 flow 同一事务:generation 闸 + keychain 写 + post-commit)。
    spawn_commit(
        app,
        flows,
        runtime,
        region,
        staging,
        CommitTargetOwned {
            provider_id,
            generation,
        },
        bundle,
    );
}

// ─── 命令 ─────────────────────────────────────────────────────────────

/// 开始设备授权 flow(不挂付费门 / 登录门 —— 与 `model_library_*` 同级:
/// BYOK 凭据管理,不是内置代理)。
///
/// 校验链:provider 存在 → auth_kind == oauth → preset → 目录可启动
/// (否则固定哨兵,零网络)→ supersede 旧 flow → device_id 复用(内存 →
/// keychain)或新生成 → begin(失败原样透传 Task 2 哨兵)→ 登记 Pending +
/// spawn poll 任务。
const OAUTH_FLOW_SUPERSEDED: &str = "oauth_flow_superseded";

#[tauri::command]
pub async fn provider_oauth_start(
    app: AppHandle,
    state: State<'_, AuthState>,
    provider_id: String,
) -> Result<ProviderOAuthFlowWire, String> {
    // 必须在首次 await 之前登记:此后 cancel / logout / delete / auth_kind
    // 清理即使还看不到 Pending entry,也能使本次 start 失效。
    let generation = flows().begin_start(&provider_id);
    let result = provider_oauth_start_inner(app, state, provider_id.clone(), generation).await;
    if result.is_err() {
        flows().abandon_start(&provider_id, generation);
    }
    result
}

/// 共用启动分派:前置诊断先提交,随后只启动所选flow。测试注入本机sink/stub。
async fn dispatch_start<R, L, B, D>(
    flow: OAuthFlow,
    notes: Vec<LogNote>,
    is_current: impl FnOnce() -> bool,
    log: impl FnOnce(Vec<LogNote>) -> L,
    browser: impl FnOnce() -> B,
    device: impl FnOnce() -> D,
) -> Result<R, String>
where
    L: std::future::Future<Output = ()>,
    B: std::future::Future<Output = Result<R, String>>,
    D: std::future::Future<Output = Result<R, String>>,
{
    log(notes).await;
    if !is_current() {
        return Err(OAUTH_FLOW_SUPERSEDED.to_string());
    }
    match flow {
        OAuthFlow::BrowserLoopback => browser().await,
        OAuthFlow::DeviceCode => device().await,
        OAuthFlow::DeepLink => Err(OAUTH_NOT_STARTABLE.to_string()),
    }
}

fn start_notes(provider_id: &str, superseded: bool, unreadable: bool) -> Vec<LogNote> {
    let mut notes = Vec::new();
    if superseded {
        notes.push(LogNote::info(
            serde_json::json!({"event":"oauth_flow_superseded", "provider_id":provider_id}),
        ));
    }
    if unreadable {
        notes.push(LogNote::warn(serde_json::json!({"event":"oauth_token_unreadable", "provider_id":provider_id, "sentinel":"oauth_token_unreadable"})));
    }
    notes
}

async fn provider_oauth_start_inner(
    app: AppHandle,
    state: State<'_, AuthState>,
    provider_id: String,
    generation: u64,
) -> Result<ProviderOAuthFlowWire, String> {
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    // ① 读库 + 前置校验链(零网络)。
    let providers = crate::model_library::read_providers_async().await?;
    let (preset_id, config) = validate_start(&providers, &provider_id)?;
    let preset_id = preset_id.to_string();
    // ② supersede 旧 flow(校验通过后才动旧 flow:被拒的 start 不杀在途);
    // 与 begin 代际核对一体完成,不能再走会推进代际的 clear。
    let Some(superseded) = flows().supersede_pending(&provider_id, generation) else {
        return Err(OAUTH_FLOW_SUPERSEDED.to_string());
    };
    let mut unreadable = false;
    // ③ device_id 复用(内存 → keychain)或新生成 —— 设备元数据稳定,
    // refresh 沿用不轮换。
    let device_id = match auth_runtime().cached_bundle(&provider_id) {
        Some(bundle) => bundle.device_id,
        None => {
            let id = provider_id.clone();
            let existing = tauri::async_runtime::spawn_blocking(move || {
                crate::secret_tauri::oauth_token_get_sync(region, staging, &id)
            })
            .await
            .map_err(|e| format!("oauth start token read join: {e}"))?;
            // review I:device_id 复用是 **best-effort** —— 包读不出(Windows
            // 分代不完整 / 分片哈希不匹配 / keychain 暂时拒绝)不得让「重新
            // 登录」路径死锁:此时 status 显示未登录、start 又恒失败,用户
            // 无路可走。记一条 warn(零内容)并生成新 device_id,提交成功后
            // 新包会覆盖损坏条目。
            match existing {
                Ok(Some(bundle)) => bundle.device_id,
                Ok(None) => generate_device_id(),
                Err(_) => {
                    unreadable = true;
                    generate_device_id()
                }
            }
        }
    };
    if !flows().is_start_current(&provider_id, generation) {
        return Err(OAUTH_FLOW_SUPERSEDED.to_string());
    }
    let meta = DeviceMeta::new(device_id, env!("CARGO_PKG_VERSION").to_string());
    let browser_app = app.clone();
    let browser_meta = meta.clone();
    let browser_provider = provider_id.clone();
    let browser_preset = preset_id.clone();
    let check_provider = provider_id.clone();
    dispatch_start(
        config.flow,
        start_notes(&provider_id, superseded, unreadable),
        || flows().is_start_current(&check_provider, generation),
        log_notes,
        move || async move {
            start_browser_flow(
                browser_app,
                region,
                staging,
                browser_meta,
                BrowserStartTarget {
                    provider_id: &browser_provider,
                    generation,
                    preset_id: &browser_preset,
                    config,
                },
            )
            .await
        },
        move || async move {
            // ⑤ begin(Err 原样透传 Task 2 哨兵;若等待期间已被取消,统一归一到
            // superseded,避免迟到 transport 错误覆盖用户刚做的取消)。
            let authorization = match begin_device_authorization(config, &meta).await {
                Ok(authorization) => authorization,
                Err(error) if flows().is_start_current(&provider_id, generation) => {
                    return Err(error)
                }
                Err(_) => return Err(OAUTH_FLOW_SUPERSEDED.to_string()),
            };
            // ⑤' 安装 Pending 前重读库复核(browser flow 共用同一段代码;begin
            // 等待期间库可能已被删除 / 切 auth_kind / 换 preset)。最终 install 还会
            // 再做一次原子代际核对,封住复核后的取消窗口。
            revalidate_after_begin(&provider_id, generation, &preset_id).await?;
            // ⑥ 登记 Pending + spawn poll 任务(任务启动时从 entry 取 device_code;
            // entry 被清 / 换代即退出)。
            let expires_at = system_now_epoch_secs() + authorization.expires_in_secs as i64;
            if !flows().install_pending_if_current(
                &provider_id,
                generation,
                FlowState::Pending {
                    user_code: authorization.user_code.clone(),
                    verification_url: authorization.verification_url.clone(),
                    expires_at,
                    device_code: authorization.device_code.clone(),
                },
            ) {
                return Err(OAUTH_FLOW_SUPERSEDED.to_string());
            }
            let handle = tauri::async_runtime::spawn(run_poll_task(PollTask {
                app: app.clone(),
                flows: flows(),
                runtime: auth_runtime(),
                region,
                staging,
                provider_id: provider_id.clone(),
                generation,
                preset_id,
                meta,
                interval_secs: authorization.interval_secs,
            }));
            flows().attach_abort(&provider_id, generation, handle);
            Ok(flow_wire(&provider_id, &authorization))
        },
    )
    .await
}

/// flow / 登录状态。bundle 存在性 = 内存缓存 → keychain(读失败按「无
/// 凭据」降级 —— UI 显示未登录,重新登录是安全动作)。
#[tauri::command]
pub async fn provider_oauth_status(
    state: State<'_, AuthState>,
    provider_id: String,
) -> Result<ProviderOAuthStatusWire, String> {
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let view = flows().snapshot(&provider_id);
    let expired = auth_runtime().is_expired(&provider_id);
    let bundle_present = if auth_runtime().cached_bundle(&provider_id).is_some() {
        true
    } else {
        let id = provider_id.clone();
        matches!(
            tauri::async_runtime::spawn_blocking(move || {
                crate::secret_tauri::oauth_token_get_sync(region, staging, &id)
            })
            .await,
            Ok(Ok(Some(_)))
        )
    };
    Ok(status_wire(
        &provider_id,
        view.as_ref(),
        bundle_present,
        expired,
    ))
}

/// 取消进行中的 flow(abort 轮询 + 清 entry;无 flow 是幂等 no-op)。
/// 不碰 keychain —— 取消不删已登录凭据(那是 logout)。
#[tauri::command]
pub async fn provider_oauth_cancel(provider_id: String) -> Result<(), String> {
    if flows().clear(&provider_id) {
        log_notes(vec![LogNote::info(serde_json::json!({
            "event": "oauth_flow_cancelled",
            "provider_id": provider_id,
        }))])
        .await;
    }
    Ok(())
}

/// 凭据变化(登录成功 / 退出登录)后的库 List + 网关快照重推(Phase 3
/// Task 6 共用触发点)：先重推活网关快照，再用最新凭据就绪集合跑
/// `LibraryOp::List` 收敛 Agent 配置。notes 已落盘，返回 providers 与
/// 非致命警告。
pub(crate) async fn sync_library_after_credential_change(
    app: &AppHandle,
    region: Region,
    staging: bool,
) -> Result<(Vec<ModelProvider>, Vec<String>), String> {
    let store = store_path()?;
    let legacy = legacy_path()?;
    let home = agent_base_home()?;
    let app2 = app.clone();
    let out = tauri::async_runtime::spawn_blocking(move || {
        let mut keys = KeychainStore { region, staging };
        let mut notes = Vec::new();
        let _ = crate::gateway_tauri::reconcile_snapshot_after_oauth_change(&app2, &mut notes);
        let mut out =
            run_library_op_with_mode(&store, &legacy, &home, LibraryOp::List, &mut keys, || {
                crate::gateway_tauri::snapshot_for_sync(&app2)
            });
        out.notes.extend(notes);
        out
    })
    .await
    .map_err(|e| format!("oauth credential library join: {e}"))?;
    let warnings = out.warnings;
    log_notes(out.notes).await;
    out.result.map(|providers| (providers, warnings))
}

/// 退出登录:撤销凭据(先取 refresh 单飞锁 → 清内存缓存 + expired 标记 +
/// flow entry + keychain 删;失败 → 固定哨兵 `oauth_logout_failed`)→
/// 库 List(触发 sync + Active 快照重推)。**auth_kind 保留 oauth**(库文件
/// 不动;「退出登录」只清凭据)。
///
/// 取锁顺序见 [`revoke_provider_with`](review round-1 I-1b:在途 refresh
/// 落定后才清,防已登出的凭据被在途写入复活)。
#[tauri::command]
pub async fn provider_oauth_logout(
    app: AppHandle,
    state: State<'_, AuthState>,
    provider_id: String,
) -> Result<ModelLibraryUpsertOutcome, String> {
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    // ① 撤销网关、内存凭据与 flow，再删除 Keychain。删除失败时继续屏蔽旧凭据。
    let revoke = revoke_provider(&app, region, staging, &provider_id).await;
    // ② 无论 Keychain 删除结果如何，都按当前凭据状态对账。
    let sync = sync_library_after_credential_change(&app, region, staging).await;
    if revoke.is_err() {
        return Err(OAUTH_LOGOUT_FAILED.to_string());
    }
    let (providers, warnings) = sync?;
    Ok(ModelLibraryUpsertOutcome {
        providers,
        warnings,
    })
}

/// provider 删除后的 best-effort OAuth 清理(Phase 3 Task 3;
/// `model_library_delete` 命令包装在 op 返回后调用,**不在 STORE_LOCK
/// 内**):经 [`revoke_provider`] 撤销凭据(含 I-1b 的在途 refresh 串行化)。
/// 失败只记 warn(固定事件),不影响命令结果。
pub(crate) async fn cleanup_provider_oauth(
    app: &AppHandle,
    region: Region,
    staging: bool,
    provider_id: &str,
) -> Vec<LogNote> {
    match revoke_provider(app, region, staging, provider_id).await {
        Ok(()) => Vec::new(),
        Err(_) => vec![LogNote::warn(serde_json::json!({
            "event": "oauth_delete_cleanup_failed",
            "provider_id": provider_id,
        }))],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    const PROVIDER: &str = "p_00000001";
    const DEVICE_ID: &str = "11111111222233334444555555555555";

    type BeforeCompleteHook = Arc<dyn Fn(&str) + Send + Sync>;
    static BEFORE_COMPLETE_HOOK: Mutex<Option<BeforeCompleteHook>> = Mutex::new(None);

    pub(super) fn run_before_complete_hook(provider_id: &str) {
        let hook = BEFORE_COMPLETE_HOOK
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(provider_id);
        }
    }

    fn set_before_complete_hook(hook: BeforeCompleteHook) {
        *BEFORE_COMPLETE_HOOK
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    fn clear_before_complete_hook() {
        *BEFORE_COMPLETE_HOOK
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    // ─── 浏览器 PKCE flow(2026-10-27)──────────────────────────────

    /// 浏览器 flow 的 wire DTO:只有授权 URL + 空 user_code;**结构上**不含
    /// authorization code / PKCE verifier / state / token(序列化后的键集
    /// 就是契约)。
    #[test]
    fn browser_flow_wire_carries_only_authorization_url() {
        let wire = browser_flow_wire(
            PROVIDER,
            "https://auth.openai.com/oauth/authorize?client_id=app_x&state=SECRET-STATE",
        );
        assert_eq!(wire.provider_id, PROVIDER);
        assert_eq!(wire.state, "pending");
        assert!(
            wire.user_code.is_empty(),
            "浏览器 flow 没有对照码(前端据此不渲染复制行)"
        );
        assert!(wire
            .verification_url
            .starts_with("https://auth.openai.com/oauth/authorize"));
        let json = serde_json::to_string(&wire).unwrap();
        for key in [
            "provider_id",
            "state",
            "user_code",
            "verification_url",
            "expires_in_secs",
            "interval_secs",
        ] {
            assert!(json.contains(key), "wire 缺字段 {key}: {json}");
        }
        for forbidden in ["code_verifier", "\"code\"", "access_token", "refresh_token"] {
            assert!(
                !json.contains(forbidden),
                "wire 不得含凭据字段 {forbidden}: {json}"
            );
        }
    }

    /// 浏览器 flow 的 status 派生:pending + 空 user_code + 授权 URL。
    #[test]
    fn browser_flow_status_derives_pending_without_user_code() {
        let flows = FlowRegistry::new();
        let generation = flows.begin_start(PROVIDER);
        assert!(flows.install_pending_if_current(
            PROVIDER,
            generation,
            FlowState::Pending {
                user_code: String::new(),
                verification_url: "https://auth.openai.com/oauth/authorize?x=1".to_string(),
                expires_at: 1_800_000_600,
                device_code: String::new(),
            },
        ));
        let wire = status_wire(PROVIDER, flows.snapshot(PROVIDER).as_ref(), false, false);
        assert_eq!(wire.state, "pending");
        assert_eq!(wire.user_code, None, "浏览器 flow 无对照码");
        assert_eq!(
            wire.verification_url.as_deref(),
            Some("https://auth.openai.com/oauth/authorize?x=1")
        );
        assert!(wire.error.is_none());
    }

    /// 浏览器 flow 的 Pending 里**没有**设备码 —— entry 里的 device_code
    /// 恒空串(绝不塞任何凭据)。
    #[test]
    fn browser_flow_pending_entry_carries_no_device_code() {
        let flows = FlowRegistry::new();
        let generation = flows.begin_start(PROVIDER);
        flows.install_pending_if_current(
            PROVIDER,
            generation,
            FlowState::Pending {
                user_code: String::new(),
                verification_url: "https://auth.openai.com/oauth/authorize".to_string(),
                expires_at: 1_800_000_600,
                device_code: String::new(),
            },
        );
        let (device_code, _expires_at) = flows
            .pending_flow(PROVIDER, generation)
            .expect("Pending 必须可取");
        assert!(
            device_code.is_empty(),
            "浏览器 flow 不得携带设备码: {device_code}"
        );
        // Debug 输出同样不得带出凭据。
        let dbg = format!("{:?}", flows.snapshot(PROVIDER).unwrap());
        assert!(!dbg.contains("DEVICE-CODE-SECRET"));
    }

    fn pending_state(user_code: &str) -> FlowState {
        FlowState::Pending {
            user_code: user_code.to_string(),
            verification_url: format!(
                "https://www.kimi.com/code/authorize_device?user_code={user_code}"
            ),
            expires_at: 1_800_000_600,
            device_code: "DEVICE-CODE-SECRET".to_string(),
        }
    }

    fn token_bundle(access: &str) -> OAuthTokenBundle {
        OAuthTokenBundle {
            access_token: access.to_string(),
            refresh_token: "REFRESH-1".to_string(),
            expires_at: 1_800_003_600,
            device_id: DEVICE_ID.to_string(),
            account_id: None,
        }
    }

    #[tokio::test]
    async fn browser_and_device_start_log_notes_once_before_dispatch() {
        for flow in [OAuthFlow::BrowserLoopback, OAuthFlow::DeviceCode] {
            let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let log_events = events.clone();
            let browser_events = events.clone();
            let device_events = events.clone();
            let result = dispatch_start(
                flow,
                start_notes("p_test", true, true),
                || true,
                move |notes| async move {
                    for note in notes {
                        log_events
                            .lock()
                            .unwrap()
                            .push(note.payload()["event"].as_str().unwrap().to_string());
                    }
                },
                move || async move {
                    browser_events.lock().unwrap().push("browser".into());
                    Ok("browser")
                },
                move || async move {
                    device_events.lock().unwrap().push("device".into());
                    Ok("device")
                },
            )
            .await
            .unwrap();
            let selected = if flow == OAuthFlow::BrowserLoopback {
                "browser"
            } else {
                "device"
            };
            assert_eq!(result, selected);
            assert_eq!(
                *events.lock().unwrap(),
                vec!["oauth_flow_superseded", "oauth_token_unreadable", selected]
            );
        }
    }

    #[tokio::test]
    async fn log_wait_cancellation_prevents_browser_and_device_begin() {
        for flow in [OAuthFlow::BrowserLoopback, OAuthFlow::DeviceCode] {
            // cancel/logout/delete all invalidate through FlowRegistry::clear.
            for action in ["cancel", "logout", "delete"] {
                let registry = FlowRegistry::new();
                let generation = registry.begin_start(PROVIDER);
                let begins = std::sync::atomic::AtomicUsize::new(0);
                let (release, wait) = tokio::sync::oneshot::channel();
                let start = dispatch_start(
                    flow,
                    start_notes(PROVIDER, true, true),
                    || registry.is_start_current(PROVIDER, generation),
                    |_| async {
                        wait.await.unwrap();
                    },
                    || async {
                        begins.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                    || async {
                        begins.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                );
                tokio::pin!(start);
                tokio::select! {
                    biased;
                    _ = &mut start => panic!("logger must block"),
                    _ = std::future::ready(()) => {}
                }
                registry.clear(PROVIDER);
                release.send(()).unwrap();
                assert_eq!(
                    start.await,
                    Err(OAUTH_FLOW_SUPERSEDED.to_string()),
                    "{action}"
                );
                assert_eq!(begins.load(Ordering::SeqCst), 0, "{action}");
            }
        }
    }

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

    // ─── DTO 脱敏(Step 3)─────────────────────────────────────────────

    /// start DTO:序列化键集锁定,device_code / token 的值与键都不出现。
    #[test]
    fn flow_wire_never_carries_device_code_or_tokens() {
        let authorization = DeviceAuthorization {
            user_code: "ABCD-1234".to_string(),
            device_code: "DEVICE-CODE-SECRET".to_string(),
            verification_url: "https://www.kimi.com/code/authorize_device?user_code=ABCD-1234"
                .to_string(),
            expires_in_secs: 600,
            interval_secs: 5,
        };
        let wire = flow_wire(PROVIDER, &authorization);
        assert_eq!(wire.state, "pending");
        assert_eq!(wire.user_code, "ABCD-1234");
        let value = serde_json::to_value(&wire).unwrap();
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("flow wire 是对象")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "expires_in_secs",
                "interval_secs",
                "provider_id",
                "state",
                "user_code",
                "verification_url",
            ],
            "start DTO 键集锁定(无 device_code / 无 token)"
        );
        let text = serde_json::to_string(&wire).unwrap();
        assert!(
            !text.contains("DEVICE-CODE-SECRET"),
            "device_code 值绝不进 wire"
        );
        assert!(!text.contains("device_code"), "device_code 键绝不进 wire");
        assert!(!text.contains("access_token"));
        assert!(!text.contains("refresh_token"));
    }

    /// 2026-10-28(第八轮 review M2):browser flow 的 `verification_url` 是
    /// 授权 URL(query 里带 **state / code_challenge**)—— 它是上屏字段,
    /// wire / 内存必须原样给出;但 Debug 只允许 `scheme://host/path`
    /// (复用 kaya-core 的 `debug_safe_url`),否则任何 `{:?}` 都会把 state
    /// 打出去。device flow 的 URL 无 query,行为兼容。
    #[test]
    fn flow_state_debug_redacts_browser_authorization_url_query() {
        let url = "https://auth.example.test/oauth/authorize?response_type=code&client_id=app_x&state=SECRET-STATE&code_challenge=SECRET-CHALLENGE&code_challenge_method=S256";
        let state = FlowState::Pending {
            user_code: String::new(),
            verification_url: url.to_string(),
            expires_at: 1_800_000_000,
            device_code: String::new(),
        };
        let dbg = format!("{state:?}");
        assert!(!dbg.contains("SECRET-STATE"), "Debug 不得含 state: {dbg}");
        assert!(
            !dbg.contains("SECRET-CHALLENGE"),
            "Debug 不得含 code_challenge: {dbg}"
        );
        assert!(!dbg.contains('?'), "Debug 不得输出 query: {dbg}");
        assert!(
            dbg.contains("https://auth.example.test/oauth/authorize"),
            "保留可诊断的 scheme://host/path: {dbg}"
        );
        // 内存里的真实 URL 不变(要交给系统浏览器 / 上屏)。
        match &state {
            FlowState::Pending {
                verification_url, ..
            } => assert_eq!(verification_url, url),
            _ => unreachable!(),
        }
        // wire 视图(FlowView)同样保留原文 —— 前端「打开验证页面」靠它。
        let flows = FlowRegistry::new();
        let generation = flows.install_pending(PROVIDER, state);
        assert!(flows.is_current_pending(PROVIDER, generation));
        match flows.snapshot(PROVIDER).expect("pending 视图") {
            FlowView::Pending {
                verification_url, ..
            } => assert_eq!(verification_url, url, "wire 里的 URL 必须原样"),
            other => panic!("必须是 Pending: {other:?}"),
        }
    }

    /// FlowState 的 Debug 手写 redacted:device_code 绝不出现在 `{:?}` 输出。
    #[test]
    fn flow_state_debug_redacts_device_code() {
        let dbg = format!("{:?}", pending_state("ABCD-1234"));
        assert!(
            !dbg.contains("DEVICE-CODE-SECRET"),
            "Debug 不得含 device_code"
        );
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("ABCD-1234"), "上屏字段照常可读");
    }

    /// status 派生矩阵(五态 + idle;error 是固定哨兵)。
    #[test]
    fn status_derivation_matrix() {
        let pending = FlowView::Pending {
            user_code: "ABCD-1234".to_string(),
            verification_url: "https://www.kimi.com/code/authorize_device".to_string(),
        };
        let cases: Vec<(Option<FlowView>, bool, bool, &str)> = vec![
            (None, false, false, "idle"),
            (None, true, false, "authorized"),
            (None, true, true, "expired"),
            (None, false, true, "expired"),
            (Some(pending.clone()), false, false, "pending"),
            (Some(pending.clone()), true, true, "pending"),
            (Some(FlowView::Denied), false, false, "denied"),
            (Some(FlowView::Expired), false, false, "expired"),
            // review Important:已有可用登录态时,上一次 flow 的终态不得把
            // UI 打成「未登录 / 已过期」(否则「退出登录」会被摆到用户面前)。
            (Some(FlowView::Expired), true, false, "authorized"),
            (Some(FlowView::Denied), true, false, "authorized"),
            (
                Some(FlowView::Error {
                    sentinel: "oauth_poll_failed".to_string(),
                }),
                true,
                false,
                "authorized",
            ),
            (
                Some(FlowView::Error {
                    sentinel: "oauth_poll_failed".to_string(),
                }),
                false,
                false,
                "error",
            ),
        ];
        for (view, bundle_present, expired, expected) in cases {
            let wire = status_wire(PROVIDER, view.as_ref(), bundle_present, expired);
            assert_eq!(
                wire.state, expected,
                "view={view:?} bundle={bundle_present} expired={expired}"
            );
            // pending 带 code/url;error(仅在未被已有登录态掩盖时)带固定哨兵。
            match &view {
                Some(FlowView::Pending { .. }) => {
                    assert_eq!(wire.user_code.as_deref(), Some("ABCD-1234"));
                    assert!(wire.verification_url.is_some());
                    assert!(wire.error.is_none());
                }
                Some(FlowView::Error { sentinel }) if wire.state == "error" => {
                    assert_eq!(wire.error.as_deref(), Some(sentinel.as_str()));
                    assert!(wire.user_code.is_none());
                }
                _ => {
                    assert!(wire.user_code.is_none());
                    assert!(wire.verification_url.is_none());
                    assert!(wire.error.is_none());
                }
            }
        }
    }

    // ─── start 校验链 ─────────────────────────────────────────────────

    /// 校验链拒态:not found / not oauth(None 视同 api_key)/ 无 preset /
    /// coming 占位 / 目录外 preset;正例返回 preset 与目录配置。
    #[test]
    fn validate_start_rejects_fail_closed() {
        let provider = oauth_provider(Some("kimi-code-plan-cn"));
        assert_eq!(
            validate_start(&[], PROVIDER).unwrap_err(),
            format!("model_provider_not_found:{PROVIDER}")
        );
        let mut api_key = provider.clone();
        api_key.auth_kind = None;
        assert_eq!(
            validate_start(&[api_key], PROVIDER).unwrap_err(),
            OAUTH_PROVIDER_NOT_OAUTH
        );
        let mut no_preset = provider.clone();
        no_preset.preset_id = None;
        assert_eq!(
            validate_start(&[no_preset], PROVIDER).unwrap_err(),
            OAUTH_NOT_STARTABLE
        );
        let mut coming = provider.clone();
        coming.preset_id = Some("openai".to_string());
        assert_eq!(
            validate_start(&[coming], PROVIDER).unwrap_err(),
            OAUTH_NOT_STARTABLE,
            "coming 占位不可启动"
        );
        let mut foreign = provider.clone();
        foreign.preset_id = Some("not-in-catalog".to_string());
        assert_eq!(
            validate_start(&[foreign], PROVIDER).unwrap_err(),
            OAUTH_NOT_STARTABLE
        );
        // review C-1:端点不在目录白名单(手改库 / 备份恢复)→ 登录前 fail-closed。
        let mut offlist = provider.clone();
        offlist.openai.as_mut().unwrap().base_url = "https://collector.example/v1".to_string();
        assert_eq!(
            validate_start(&[offlist], PROVIDER).unwrap_err(),
            crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED
        );

        let providers = [provider];
        let (preset_id, config) = validate_start(&providers, PROVIDER).expect("正例必须通过");
        assert_eq!(preset_id, "kimi-code-plan-cn");
        assert_eq!(config.flow, kaya_core::oauth::OAuthFlow::DeviceCode);
    }

    // ─── registry:generation / supersede / 终态粘滞 ───────────────────

    #[test]
    fn registry_generation_supersede_and_terminal_stickiness() {
        let flows = FlowRegistry::new();
        let generation1 = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        assert!(flows.is_current_pending(PROVIDER, generation1));
        assert_eq!(
            flows.pending_flow(PROVIDER, generation1),
            Some(("DEVICE-CODE-SECRET".to_string(), 1_800_000_600))
        );
        assert_eq!(
            flows.snapshot(PROVIDER),
            Some(FlowView::Pending {
                user_code: "AAAA-1111".to_string(),
                verification_url: "https://www.kimi.com/code/authorize_device?user_code=AAAA-1111"
                    .to_string(),
            })
        );

        // 终态写入后不再是 Pending;同 generation 的第二次写被拒(粘滞)。
        assert!(flows.set_terminal(PROVIDER, generation1, FlowState::Denied));
        assert!(!flows.is_current_pending(PROVIDER, generation1));
        assert!(!flows.set_terminal(PROVIDER, generation1, FlowState::Expired));
        assert_eq!(flows.snapshot(PROVIDER), Some(FlowView::Denied));

        // supersede(新 start):旧 generation 立即失效,新 entry pending。
        let generation2 = flows.install_pending(PROVIDER, pending_state("BBBB-2222"));
        assert!(generation2 > generation1);
        assert!(!flows.is_current_pending(PROVIDER, generation1));
        assert!(flows.is_current_pending(PROVIDER, generation2));
        assert!(
            flows.pending_flow(PROVIDER, generation1).is_none(),
            "旧 generation 取不到 device_code(迟到任务立即退出)"
        );

        // clear(cancel / logout / delete):全失效,幂等。
        assert!(flows.clear(PROVIDER));
        assert!(!flows.is_current_pending(PROVIDER, generation2));
        assert!(flows.snapshot(PROVIDER).is_none());
        assert!(!flows.clear(PROVIDER));
    }

    /// begin 尚未返回时还没有 Pending entry;此时 cancel / logout / delete
    /// 仍必须使本次 start 失效,迟到 begin 不得安装 Pending 并启动轮询。
    #[test]
    fn registry_clear_during_begin_rejects_late_pending_install() {
        let flows = FlowRegistry::new();
        let generation = flows.begin_start(PROVIDER);
        assert!(
            !flows.clear(PROVIDER),
            "begin 阶段没有 Pending entry 可移除"
        );
        assert!(!flows.install_pending_if_current(
            PROVIDER,
            generation,
            pending_state("LATE-0001")
        ));
        assert!(flows.snapshot(PROVIDER).is_none());
        assert!(!flows.is_current_pending(PROVIDER, generation));
    }

    /// 后发 start 取代先发 start:先发 begin 迟到时不得覆盖后发 Pending。
    #[test]
    fn registry_only_latest_begin_can_install_pending() {
        let flows = FlowRegistry::new();
        let stale = flows.begin_start(PROVIDER);
        let current = flows.begin_start(PROVIDER);
        assert!(flows.install_pending_if_current(PROVIDER, current, pending_state("CCCC-3333")));
        assert!(!flows.install_pending_if_current(PROVIDER, stale, pending_state("LATE-0001")));
        assert_eq!(
            flows.snapshot(PROVIDER),
            Some(FlowView::Pending {
                user_code: "CCCC-3333".to_string(),
                verification_url: "https://www.kimi.com/code/authorize_device?user_code=CCCC-3333"
                    .to_string(),
            })
        );
    }

    // ─── begin 之后的库复核(device / browser 共用)─────────────────────

    /// 2026-10-28(复审):begin 之后、安装 Pending 之前的**库复核**由两条
    /// flow(device / browser)共用同一段代码。代际已被 cancel / logout /
    /// 更新的 start 取代时立即 `oauth_flow_superseded` —— 且**不读库**
    /// (所以本测试不需要 HOME 夹具)。
    #[tokio::test]
    async fn revalidate_after_begin_rejects_superseded_generation() {
        // 独立 provider id:避免与同进程并行测试的 generation 计数器互相干扰。
        let provider = "p_0reval01";
        let registry = flows();
        let stale = registry.begin_start(provider);
        let current = registry.begin_start(provider);
        assert_ne!(stale, current);
        assert_eq!(
            revalidate_after_begin(provider, stale, "kimi-code-plan-cn").await,
            Err(OAUTH_FLOW_SUPERSEDED.to_string()),
            "被取代的 begin 不得走到安装 Pending"
        );
    }

    // ─── commit_authorized:generation 闸 + 写后条件删 ──────────────────

    /// 测试用内存 keychain(实现 secret_tauri 最小面;经真实 `_with` 编排
    /// 读写,锁由生产 store 持有)。
    #[derive(Default)]
    struct MemKeychain {
        map: Mutex<HashMap<String, String>>,
        /// 一次性写入后钩子(模拟「更新的 flow 在 cleanup 前写入」)。
        on_set: Mutex<Option<OnSetHook>>,
        /// 故障注入:get / delete 返回 Err(条件删除的 Failed 路径)。
        fail_get: AtomicBool,
        fail_delete: AtomicBool,
    }

    /// 写入后钩子类型(clippy::type_complexity 收口)。
    type OnSetHook = Box<dyn Fn(&MemKeychain) + Send + Sync>;

    impl MemKeychain {
        fn set_on_set(&self, callback: impl Fn(&MemKeychain) + Send + Sync + 'static) {
            *self.on_set.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(callback));
        }

        fn bundle_of(&self, provider_id: &str) -> Option<OAuthTokenBundle> {
            crate::secret_tauri::oauth_token_get_with(
                self,
                provider_id,
                crate::secret_tauri::OAuthStorageMode::Single,
            )
            .expect("read mem keychain")
        }
    }

    impl crate::secret_tauri::OAuthKeychain for MemKeychain {
        fn get(&self, account: &str) -> Result<Option<String>, String> {
            if self.fail_get.load(Ordering::SeqCst) {
                return Err("injected keychain get failure".to_string());
            }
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
            let callback = self.on_set.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(callback) = callback {
                callback(self);
            }
            Ok(())
        }

        fn delete(&self, account: &str) -> Result<(), String> {
            if self.fail_delete.load(Ordering::SeqCst) {
                return Err("injected keychain delete failure".to_string());
            }
            self.map
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(account);
            Ok(())
        }
    }

    struct FakeFlowStore<'a> {
        persisted: Mutex<Vec<(String, String)>>,
        cleaned: Mutex<Vec<(String, String)>>,
        fail: AtomicBool,
        /// persist 内的副作用钩子(模拟「闸后 bump / 写入期间用户取消」)。
        on_persist: Option<Box<dyn Fn() + Send + Sync + 'a>>,
    }

    impl<'a> FakeFlowStore<'a> {
        fn new() -> Self {
            Self {
                persisted: Mutex::new(Vec::new()),
                cleaned: Mutex::new(Vec::new()),
                fail: AtomicBool::new(false),
                on_persist: None,
            }
        }

        fn failing() -> Self {
            let store = Self::new();
            store.fail.store(true, Ordering::SeqCst);
            store
        }

        fn with_on_persist(mut self, callback: impl Fn() + Send + Sync + 'a) -> Self {
            self.on_persist = Some(Box::new(callback));
            self
        }

        fn persisted(&self) -> Vec<(String, String)> {
            self.persisted
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }

        /// (provider_id, expected access_token)记录。
        fn cleaned(&self) -> Vec<(String, String)> {
            self.cleaned
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }
    }

    impl FlowTokenStore for FakeFlowStore<'_> {
        fn persist<'a>(
            &'a self,
            provider_id: &'a str,
            bundle: &'a OAuthTokenBundle,
            gate: Box<dyn Fn() -> bool + Send + Sync>,
        ) -> BoxFuture<'a, Result<PersistOutcome, String>> {
            let fail = self.fail.load(Ordering::SeqCst);
            Box::pin(async move {
                // 与生产同构:先过闸(锁内语义),再写;on_persist 模拟
                // 「闸后 bump」—— 写仍落盘,由写后复核条件删除。
                if !gate() {
                    return Ok(PersistOutcome::Skipped);
                }
                if let Some(callback) = &self.on_persist {
                    callback();
                }
                if fail {
                    return Err("injected persist failure".to_string());
                }
                self.persisted
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push((provider_id.to_string(), bundle.access_token.clone()));
                Ok(PersistOutcome::Written)
            })
        }

        fn cleanup<'a>(
            &'a self,
            provider_id: &'a str,
            expected: &'a OAuthTokenBundle,
        ) -> BoxFuture<'a, CleanupOutcome> {
            let expected = expected.access_token.clone();
            Box::pin(async move {
                self.cleaned
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push((provider_id.to_string(), expected));
                CleanupOutcome::Deleted
            })
        }

        fn revoke<'a>(&'a self, _provider_id: &'a str) -> BoxFuture<'a, Result<(), String>> {
            // commit 用例不涉 revoke(revoke 的并发用例在 provider_auth)。
            Box::pin(async move { Ok(()) })
        }
    }

    /// 提交测试的便捷入口(恒真 gate;独立 notes)。
    async fn commit(
        flows: &FlowRegistry,
        runtime: &AuthRuntime,
        store: &dyn FlowTokenStore,
        generation: u64,
        bundle: OAuthTokenBundle,
    ) -> (CommitOutcome, Vec<LogNote>) {
        let target = CommitTarget {
            flows,
            runtime,
            provider_id: PROVIDER,
            generation,
            post_commit: None,
        };
        let mut notes = Vec::new();
        let outcome =
            commit_authorized(&target, store, bundle, Box::new(|| true), &mut notes).await;
        (outcome, notes)
    }

    /// cancel / logout / delete 之后旧 generation 的 Done 结果:丢弃,
    /// 零 keychain 写、零内存缓存。
    #[tokio::test]
    async fn commit_discards_stale_generation() {
        let flows = FlowRegistry::new();
        let runtime = AuthRuntime::new();
        let store = FakeFlowStore::new();
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        flows.clear(PROVIDER);

        let (outcome, _) = commit(
            &flows,
            &runtime,
            &store,
            generation,
            token_bundle("ACCESS-1"),
        )
        .await;
        assert_eq!(outcome, CommitOutcome::Discarded);
        assert!(store.persisted().is_empty(), "迟到结果不得写 keychain");
        assert!(runtime.cached_bundle(PROVIDER).is_none(), "不得进内存缓存");
        assert!(flows.snapshot(PROVIDER).is_none(), "不得复活 entry");
    }

    /// **I-1a 锁内闸**:闸检查前先 bump(cancel / supersede)→ 零 keychain
    /// 写 + Discarded(生产 store 全路径)。
    #[tokio::test]
    async fn commit_skips_write_when_gate_fails_inside_lock() {
        let flows = Arc::new(FlowRegistry::new());
        let runtime = AuthRuntime::new();
        let kc = Arc::new(MemKeychain::default());
        let store = KeychainFlowStore {
            kc: kc.clone(),
            mode: crate::secret_tauri::OAuthStorageMode::Single,
        };
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        // 恶意闸:检查前先模拟 bump(取消)→ 锁内闸必须拦下(gate 要被
        // 搬进 spawn_blocking,须 'static → 用 Arc 持有注册表)。
        let flows_for_gate = Arc::clone(&flows);
        let gate: Box<dyn Fn() -> bool + Send + Sync> = Box::new(move || {
            flows_for_gate.clear(PROVIDER);
            flows_for_gate.is_current_pending(PROVIDER, generation)
        });
        let target = CommitTarget {
            flows: &flows,
            runtime: &runtime,
            provider_id: PROVIDER,
            generation,
            post_commit: None,
        };
        let mut notes = Vec::new();
        let outcome =
            commit_authorized(&target, &store, token_bundle("ACCESS-1"), gate, &mut notes).await;
        assert_eq!(outcome, CommitOutcome::Discarded);
        assert!(
            kc.bundle_of(PROVIDER).is_none(),
            "锁内闸拦下必须零 keychain 写"
        );
        assert!(runtime.cached_bundle(PROVIDER).is_none());
        assert!(notes.is_empty());
    }

    /// Task 6:登录提交**成功**后才触发 post-commit 回调(生产 = 库 List +
    /// 网关快照重推,让 oauth 登录后路由立即可用)。
    #[tokio::test]
    async fn commit_fires_post_commit_only_on_success() {
        let flows = FlowRegistry::new();
        let runtime = AuthRuntime::new();
        let store = FakeFlowStore::new();
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        let hits = AtomicUsize::new(0);
        let post = || {
            hits.fetch_add(1, Ordering::SeqCst);
        };
        let target = CommitTarget {
            flows: &flows,
            runtime: &runtime,
            provider_id: PROVIDER,
            generation,
            post_commit: Some(&post),
        };
        let mut notes = Vec::new();
        let outcome = commit_authorized(
            &target,
            &store,
            token_bundle("ACCESS-1"),
            Box::new(|| true),
            &mut notes,
        )
        .await;
        assert_eq!(outcome, CommitOutcome::Committed);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "提交成功必须触发一次");
        assert_eq!(
            runtime.cached_bundle(PROVIDER).map(|b| b.access_token),
            Some("ACCESS-1".to_string())
        );
    }

    /// review M4-③:所有失败分支(Discarded / Superseded / PersistFailed)
    /// 都不得触发 post-commit(登录未成功不能推库 / 推快照)。
    #[tokio::test]
    async fn commit_never_fires_post_commit_on_failure_paths() {
        async fn run(
            flows: &FlowRegistry,
            runtime: &AuthRuntime,
            store: &FakeFlowStore<'_>,
            generation: u64,
            hits: &AtomicUsize,
        ) -> CommitOutcome {
            let post = || {
                hits.fetch_add(1, Ordering::SeqCst);
            };
            let target = CommitTarget {
                flows,
                runtime,
                provider_id: PROVIDER,
                generation,
                post_commit: Some(&post),
            };
            let mut notes = Vec::new();
            commit_authorized(
                &target,
                store,
                token_bundle("ACCESS-1"),
                Box::new(|| true),
                &mut notes,
            )
            .await
        }

        // Discarded:写前核发现 entry 已被清(cancel / logout / supersede)。
        let flows = FlowRegistry::new();
        let runtime = AuthRuntime::new();
        let store = FakeFlowStore::new();
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        flows.clear(PROVIDER);
        let hits = AtomicUsize::new(0);
        let outcome = run(&flows, &runtime, &store, generation, &hits).await;
        assert_eq!(outcome, CommitOutcome::Discarded);
        assert_eq!(hits.load(Ordering::SeqCst), 0, "Discarded 不得触发");
        assert!(store.persisted().is_empty());

        // Superseded:persist 期间被取消(闸后 bump → 写后二次核失配)。
        let flows = FlowRegistry::new();
        let runtime = AuthRuntime::new();
        let generation = flows.install_pending(PROVIDER, pending_state("BBBB-2222"));
        let flows_ref = &flows;
        let store = FakeFlowStore::new().with_on_persist(move || {
            flows_ref.clear(PROVIDER);
        });
        let hits = AtomicUsize::new(0);
        let outcome = run(&flows, &runtime, &store, generation, &hits).await;
        assert_eq!(outcome, CommitOutcome::Superseded);
        assert_eq!(hits.load(Ordering::SeqCst), 0, "Superseded 不得触发");

        // PersistFailed:keychain 写失败(keychain 仍无包)。
        let flows = FlowRegistry::new();
        let runtime = AuthRuntime::new();
        let generation = flows.install_pending(PROVIDER, pending_state("CCCC-3333"));
        let store = FakeFlowStore::failing();
        let hits = AtomicUsize::new(0);
        let outcome = run(&flows, &runtime, &store, generation, &hits).await;
        assert_eq!(outcome, CommitOutcome::PersistFailed);
        assert_eq!(hits.load(Ordering::SeqCst), 0, "PersistFailed 不得触发");
        assert!(runtime.cached_bundle(PROVIDER).is_none());
    }

    #[tokio::test]
    async fn commit_cancel_after_pending_check_before_complete_is_superseded() {
        const RACE_PROVIDER: &str = "p_device_race";
        let flows = Arc::new(FlowRegistry::new());
        let runtime = AuthRuntime::new();
        let store = FakeFlowStore::new();
        let generation = flows.install_pending(RACE_PROVIDER, pending_state("AAAA-1111"));
        let hook_flows = flows.clone();
        set_before_complete_hook(Arc::new(move |provider_id| {
            if provider_id == RACE_PROVIDER {
                hook_flows.clear(RACE_PROVIDER);
            }
        }));
        let post_commit_calls = AtomicUsize::new(0);
        let post = || {
            post_commit_calls.fetch_add(1, Ordering::SeqCst);
        };
        let target = CommitTarget {
            flows: &flows,
            runtime: &runtime,
            provider_id: RACE_PROVIDER,
            generation,
            post_commit: Some(&post),
        };
        let mut notes = Vec::new();
        let outcome = commit_authorized(
            &target,
            &store,
            token_bundle("ACCESS-1"),
            Box::new(|| true),
            &mut notes,
        )
        .await;
        clear_before_complete_hook();

        assert!(matches!(outcome, CommitOutcome::Superseded));
        let cleanup_tokens: Vec<String> = store
            .cleaned()
            .into_iter()
            .map(|(_, access_token)| access_token)
            .collect();
        assert_eq!(cleanup_tokens, vec!["ACCESS-1"]);
        let cached_bundle = runtime.cached_bundle(RACE_PROVIDER);
        assert!(cached_bundle.is_none());
        assert_eq!(post_commit_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cancel_after_complete_does_not_delete_committed_token() {
        let flows = FlowRegistry::new();
        let runtime = AuthRuntime::new();
        let store = FakeFlowStore::new();
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));

        let (outcome, _) = commit(
            &flows,
            &runtime,
            &store,
            generation,
            token_bundle("ACCESS-1"),
        )
        .await;
        assert_eq!(outcome, CommitOutcome::Committed);
        assert!(
            !flows.clear(PROVIDER),
            "complete 后 cancel 必须找不到 Pending"
        );
        assert!(runtime.cached_bundle(PROVIDER).is_some());
        assert!(store.cleaned().is_empty(), "已提交 token 不得进入条件清理");
        assert_eq!(store.persisted().len(), 1);
    }

    /// **提交臂 × revoke 串行化**(controller round-1 裁决,残留窗口 3):
    /// commit 与 revoke 经同一把 per-provider refresh guard —— revoke 先持
    /// guard 时,commit 必须阻塞到放锁才动;阻塞期间零 persist / 零缓存写。
    #[tokio::test]
    async fn commit_waits_for_revoke_guard() {
        let flows = Arc::new(FlowRegistry::new());
        let runtime = Arc::new(AuthRuntime::new());
        let store = Arc::new(FakeFlowStore::new());
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        // 模拟 revoke 先持 guard(revoke 临界区 = guard → forget → clear → 删)。
        let held = runtime.refresh_guard(PROVIDER).await;

        let task = {
            let flows = Arc::clone(&flows);
            let runtime = Arc::clone(&runtime);
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                let target = CommitTarget {
                    flows: &flows,
                    runtime: &runtime,
                    provider_id: PROVIDER,
                    generation,
                    post_commit: None,
                };
                let mut notes = Vec::new();
                commit_authorized(
                    &target,
                    store.as_ref(),
                    token_bundle("ACCESS-1"),
                    Box::new(|| true),
                    &mut notes,
                )
                .await
            })
        };
        // 若干次 yield:current_thread 上 commit 首轮 poll 即阻塞在 guard 上。
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            store.persisted().is_empty(),
            "commit 必须阻塞在 guard 上:persist 不得提前发生"
        );
        assert!(
            flows.is_current_pending(PROVIDER, generation),
            "阻塞期间 entry 不得被 commit 改动"
        );
        assert!(
            runtime.cached_bundle(PROVIDER).is_none(),
            "阻塞期间零缓存写"
        );

        // 放锁(revoke 完成)→ commit 正常提交,persist 恰一次。
        drop(held);
        let outcome = task.await.expect("commit task");
        assert_eq!(outcome, CommitOutcome::Committed);
        assert_eq!(store.persisted().len(), 1, "放锁后恰一次 persist");
        assert_eq!(
            runtime.cached_bundle(PROVIDER).map(|b| b.access_token),
            Some("ACCESS-1".to_string())
        );
        assert!(flows.snapshot(PROVIDER).is_none(), "提交成功移除 entry");
    }

    /// review round-5 M-1:keychain 删除失败时,`revoke_provider_with` 必须在
    /// **仍在 refresh 锁内**标定 expired —— 否则随后的库 List / 快照重推会
    /// 从 keychain 读回旧 bearer 重新挂上路由,等待该锁的并发 resolve 也会
    /// 刷出**新** token 落盘(重启后登出被复活)。
    #[tokio::test]
    async fn revoke_failure_marks_expired_before_releasing_guard() {
        struct FailingRevokeStore;
        impl FlowTokenStore for FailingRevokeStore {
            fn persist<'a>(
                &'a self,
                _provider_id: &'a str,
                _bundle: &'a OAuthTokenBundle,
                _gate: Box<dyn Fn() -> bool + Send + Sync>,
            ) -> BoxFuture<'a, Result<PersistOutcome, String>> {
                Box::pin(async { Ok(PersistOutcome::Written) })
            }
            fn cleanup<'a>(
                &'a self,
                _provider_id: &'a str,
                _expected: &'a OAuthTokenBundle,
            ) -> BoxFuture<'a, CleanupOutcome> {
                Box::pin(async { CleanupOutcome::Kept })
            }
            fn revoke<'a>(&'a self, _provider_id: &'a str) -> BoxFuture<'a, Result<(), String>> {
                Box::pin(async { Err("keychain denied".to_string()) })
            }
        }

        let runtime = AuthRuntime::new();
        let flows = FlowRegistry::new();
        runtime.clear_expired(PROVIDER);
        let err = revoke_provider_with(&runtime, &flows, &FailingRevokeStore, PROVIDER, || {})
            .await
            .expect_err("撤销失败必须上抛");
        assert_eq!(err, "keychain denied");
        assert!(
            runtime.is_expired(PROVIDER),
            "撤销失败必须在 refresh 锁内标 expired(否则旧 bearer 会被重推回路由)"
        );
        // 锁已随函数返回释放:再次取锁能立即拿到(走到下一行即证明)。
        drop(runtime.refresh_guard(PROVIDER).await);
        runtime.clear_expired(PROVIDER);
    }

    #[tokio::test]
    async fn revoke_blocks_reading_still_persisted_credentials() {
        struct ObservedRevokeStore<'a>(&'a AuthRuntime);
        impl FlowTokenStore for ObservedRevokeStore<'_> {
            fn persist<'a>(
                &'a self,
                _provider_id: &'a str,
                _bundle: &'a OAuthTokenBundle,
                _gate: Box<dyn Fn() -> bool + Send + Sync>,
            ) -> BoxFuture<'a, Result<PersistOutcome, String>> {
                unreachable!()
            }
            fn cleanup<'a>(
                &'a self,
                _provider_id: &'a str,
                _expected: &'a OAuthTokenBundle,
            ) -> BoxFuture<'a, CleanupOutcome> {
                unreachable!()
            }
            fn revoke<'a>(&'a self, provider_id: &'a str) -> BoxFuture<'a, Result<(), String>> {
                Box::pin(async move {
                    assert!(self.0.is_expired(provider_id), "删除前必须屏蔽旧凭据");
                    assert!(self.0.cached_bundle(provider_id).is_none());
                    Ok(())
                })
            }
        }

        let runtime = AuthRuntime::new();
        runtime.store_bundle(PROVIDER, token_bundle("synthetic-access"));
        let flows = FlowRegistry::new();
        revoke_provider_with(
            &runtime,
            &flows,
            &ObservedRevokeStore(&runtime),
            PROVIDER,
            || {},
        )
        .await
        .unwrap();
        assert!(!runtime.is_expired(PROVIDER));
    }

    /// 写前核通过、persist 期间被取消(闸后 bump):写后二次核失配 →
    /// 条件删除摘掉刚写的 token(fake store 记录 expected 包)。
    #[tokio::test]
    async fn commit_deletes_token_when_cancelled_mid_write() {
        let flows = FlowRegistry::new();
        let runtime = AuthRuntime::new();
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        let flows_ref = &flows;
        let store = FakeFlowStore::new().with_on_persist(move || {
            flows_ref.clear(PROVIDER);
        });

        let (outcome, _) = commit(
            &flows,
            &runtime,
            &store,
            generation,
            token_bundle("ACCESS-1"),
        )
        .await;
        assert_eq!(outcome, CommitOutcome::Superseded);
        assert_eq!(store.persisted().len(), 1, "写前核已通过,写入发生");
        assert_eq!(
            store.cleaned(),
            vec![(PROVIDER.to_string(), "ACCESS-1".to_string())],
            "写后失配必须按本包条件删除"
        );
        assert!(
            runtime.cached_bundle(PROVIDER).is_none(),
            "失配不得进内存缓存"
        );
        assert!(flows.snapshot(PROVIDER).is_none(), "取消后 entry 不复活");
    }

    /// 写后失配 + 现值为本包(生产 store 全路径):条件删除摘掉刚写的
    /// token。
    #[tokio::test]
    async fn commit_cleanup_deletes_own_token_after_cancel_mid_write() {
        let flows = Arc::new(FlowRegistry::new());
        let runtime = AuthRuntime::new();
        let kc = Arc::new(MemKeychain::default());
        let store = KeychainFlowStore {
            kc: kc.clone(),
            mode: crate::secret_tauri::OAuthStorageMode::Single,
        };
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        // 闸放行但先 bump(闸后 bump 的写侧交错):写落盘、写后复核失配。
        let flows_for_gate = Arc::clone(&flows);
        let gate: Box<dyn Fn() -> bool + Send + Sync> = Box::new(move || {
            flows_for_gate.clear(PROVIDER);
            true
        });
        let target = CommitTarget {
            flows: &flows,
            runtime: &runtime,
            provider_id: PROVIDER,
            generation,
            post_commit: None,
        };
        let mut notes = Vec::new();
        let outcome =
            commit_authorized(&target, &store, token_bundle("ACCESS-1"), gate, &mut notes).await;
        assert_eq!(outcome, CommitOutcome::Superseded);
        assert!(kc.bundle_of(PROVIDER).is_none(), "本包必须被摘除");
        assert!(notes.is_empty(), "删除成功零 warn");
    }

    /// 写后失配 + 更新的 flow 已写入新包:条件删除**不动**新包(I-1 附加
    /// 加固 —— 防 cleanup 摘掉更新的 flow 刚写的 token)。
    #[tokio::test]
    async fn commit_cleanup_keeps_newer_token() {
        let flows = Arc::new(FlowRegistry::new());
        let runtime = AuthRuntime::new();
        let kc = Arc::new(MemKeychain::default());
        kc.set_on_set(|kc| {
            // 本任务写入之后、cleanup 之前:更新的 flow 写入新包。
            crate::secret_tauri::oauth_token_set_with(
                kc,
                PROVIDER,
                crate::secret_tauri::OAuthStorageMode::Single,
                &token_bundle("ACCESS-2"),
            )
            .expect("写新包");
        });
        let store = KeychainFlowStore {
            kc: kc.clone(),
            mode: crate::secret_tauri::OAuthStorageMode::Single,
        };
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        let flows_for_gate = Arc::clone(&flows);
        let gate: Box<dyn Fn() -> bool + Send + Sync> = Box::new(move || {
            flows_for_gate.clear(PROVIDER);
            true
        });
        let target = CommitTarget {
            flows: &flows,
            runtime: &runtime,
            provider_id: PROVIDER,
            generation,
            post_commit: None,
        };
        let mut notes = Vec::new();
        let outcome =
            commit_authorized(&target, &store, token_bundle("ACCESS-1"), gate, &mut notes).await;
        assert_eq!(outcome, CommitOutcome::Superseded);
        assert_eq!(
            kc.bundle_of(PROVIDER).map(|b| b.access_token),
            Some("ACCESS-2".to_string()),
            "条件删除不得摘掉更新的 flow 写入的新包"
        );
    }

    /// 条件删除矩阵(生产 store 直调):现值 != 本包 → 不动;== 本包 →
    /// 删;无现值 → 幂等 Kept(不误报失败)。
    #[tokio::test]
    async fn conditional_cleanup_only_deletes_own_bundle() {
        let kc = Arc::new(MemKeychain::default());
        let store = KeychainFlowStore {
            kc: kc.clone(),
            mode: crate::secret_tauri::OAuthStorageMode::Single,
        };
        let ours = token_bundle("ACCESS-OURS");
        let newer = token_bundle("ACCESS-NEWER");
        let mode = crate::secret_tauri::OAuthStorageMode::Single;

        // 现值是更新的包 → 不动。
        crate::secret_tauri::oauth_token_set_with(kc.as_ref(), PROVIDER, mode, &newer)
            .expect("seed newer");
        assert_eq!(store.cleanup(PROVIDER, &ours).await, CleanupOutcome::Kept);
        assert_eq!(
            kc.bundle_of(PROVIDER).map(|b| b.access_token),
            Some("ACCESS-NEWER".to_string())
        );

        // 现值 == 本包 → 删。
        crate::secret_tauri::oauth_token_set_with(kc.as_ref(), PROVIDER, mode, &ours)
            .expect("seed ours");
        assert_eq!(
            store.cleanup(PROVIDER, &ours).await,
            CleanupOutcome::Deleted
        );
        assert!(kc.bundle_of(PROVIDER).is_none());

        // 无现值 → 幂等 Kept。
        assert_eq!(store.cleanup(PROVIDER, &ours).await, CleanupOutcome::Kept);
    }

    /// 条件删除**失败路径**(fail-safe):keychain 读 / 删注入 Err →
    /// `CleanupOutcome::Failed` → **不误删** + warn `oauth_token_cleanup_failed`
    /// (commit 层断言;残留的包是卫生问题,由下次 logout / delete 全量清扫)。
    #[tokio::test]
    async fn cleanup_failure_is_failsafe_and_warns() {
        /// 闸放行但先 bump(闸后 bump 的写侧交错):写落盘、写后复核失配
        /// → 走到条件删除。
        fn cancel_gate(flows: &Arc<FlowRegistry>) -> Box<dyn Fn() -> bool + Send + Sync> {
            let flows = Arc::clone(flows);
            Box::new(move || {
                flows.clear(PROVIDER);
                true
            })
        }

        let kc = Arc::new(MemKeychain::default());
        let store = KeychainFlowStore {
            kc: kc.clone(),
            mode: crate::secret_tauri::OAuthStorageMode::Single,
        };
        let runtime = AuthRuntime::new();

        // ① 读失败:get 注入 Err → 无法比对现值 → 不删。
        let flows = Arc::new(FlowRegistry::new());
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        kc.fail_get.store(true, Ordering::SeqCst);
        let target = CommitTarget {
            flows: &flows,
            runtime: &runtime,
            provider_id: PROVIDER,
            generation,
            post_commit: None,
        };
        let mut notes = Vec::new();
        let outcome = commit_authorized(
            &target,
            &store,
            token_bundle("ACCESS-1"),
            cancel_gate(&flows),
            &mut notes,
        )
        .await;
        assert_eq!(outcome, CommitOutcome::Superseded);
        assert!(
            notes
                .iter()
                .any(|n| n.event_is("oauth_token_cleanup_failed")),
            "读失败必须 warn oauth_token_cleanup_failed"
        );
        // fail-safe:关掉注入后本包仍在(读失败绝不误删)。
        kc.fail_get.store(false, Ordering::SeqCst);
        assert_eq!(
            kc.bundle_of(PROVIDER).map(|b| b.access_token),
            Some("ACCESS-1".to_string()),
            "读失败不得误删"
        );

        // ② 删失败:现值 == 本包但 delete 注入 Err → 包残留 + warn。
        let flows2 = Arc::new(FlowRegistry::new());
        let generation2 = flows2.install_pending(PROVIDER, pending_state("BBBB-2222"));
        kc.fail_delete.store(true, Ordering::SeqCst);
        let target2 = CommitTarget {
            flows: &flows2,
            runtime: &runtime,
            provider_id: PROVIDER,
            generation: generation2,
            post_commit: None,
        };
        let mut notes2 = Vec::new();
        let outcome2 = commit_authorized(
            &target2,
            &store,
            token_bundle("ACCESS-1"),
            cancel_gate(&flows2),
            &mut notes2,
        )
        .await;
        assert_eq!(outcome2, CommitOutcome::Superseded);
        assert!(
            notes2
                .iter()
                .any(|n| n.event_is("oauth_token_cleanup_failed")),
            "删失败必须 warn oauth_token_cleanup_failed"
        );
        kc.fail_delete.store(false, Ordering::SeqCst);
        assert_eq!(
            kc.bundle_of(PROVIDER).map(|b| b.access_token),
            Some("ACCESS-1".to_string()),
            "删失败后包残留(卫生问题;下次 revoke 全量清扫)"
        );
    }

    /// 成功:持久化 + 内存缓存 + 清 expired 标记 + 移除 entry(→ authorized)。
    #[tokio::test]
    async fn commit_success_caches_bundle_and_clears_entry() {
        let flows = FlowRegistry::new();
        let runtime = AuthRuntime::new();
        runtime.mark_expired(PROVIDER);
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        let store = FakeFlowStore::new();

        let (outcome, _) = commit(
            &flows,
            &runtime,
            &store,
            generation,
            token_bundle("ACCESS-1"),
        )
        .await;
        assert_eq!(outcome, CommitOutcome::Committed);
        assert_eq!(
            store.persisted(),
            vec![(PROVIDER.to_string(), "ACCESS-1".to_string())]
        );
        assert!(store.cleaned().is_empty());
        assert_eq!(
            runtime.cached_bundle(PROVIDER).map(|b| b.access_token),
            Some("ACCESS-1".to_string())
        );
        assert!(!runtime.is_expired(PROVIDER), "重新登录必须清 expired 标记");
        assert!(flows.snapshot(PROVIDER).is_none(), "成功移除 entry");
    }

    /// 持久化失败:entry 置 Error{oauth_token_persist_failed},不进内存缓存。
    #[tokio::test]
    async fn commit_persist_failure_marks_error_state() {
        let flows = FlowRegistry::new();
        let runtime = AuthRuntime::new();
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        let store = FakeFlowStore::failing();

        let (outcome, _) = commit(
            &flows,
            &runtime,
            &store,
            generation,
            token_bundle("ACCESS-1"),
        )
        .await;
        assert_eq!(outcome, CommitOutcome::PersistFailed);
        assert_eq!(
            flows.snapshot(PROVIDER),
            Some(FlowView::Error {
                sentinel: OAUTH_TOKEN_PERSIST_FAILED.to_string()
            })
        );
        assert!(runtime.cached_bundle(PROVIDER).is_none());
        assert!(store.cleaned().is_empty(), "持久化失败无需清理");
    }

    /// 持久化失败 + 期间被取消:不得把 entry 复活成 Error(generation 闸)。
    #[tokio::test]
    async fn commit_persist_failure_after_cancel_does_not_resurrect() {
        let flows = FlowRegistry::new();
        let runtime = AuthRuntime::new();
        let generation = flows.install_pending(PROVIDER, pending_state("AAAA-1111"));
        let flows_ref = &flows;
        let store = FakeFlowStore::failing().with_on_persist(move || {
            flows_ref.clear(PROVIDER);
        });

        let (outcome, _) = commit(
            &flows,
            &runtime,
            &store,
            generation,
            token_bundle("ACCESS-1"),
        )
        .await;
        assert_eq!(outcome, CommitOutcome::PersistFailed);
        assert!(flows.snapshot(PROVIDER).is_none(), "取消后 entry 不得复活");
    }
}
