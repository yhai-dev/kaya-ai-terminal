//! Native Kaya Chat 与辅助 LLM 入口的统一本地网关出口（P1b Task 3）。
//!
//! 所有 Native Kaya Chat（模型库 BYOK / Ollama / Legacy BYOK / 内置 `/chat`）
//! 及辅助调用（compact / decide / extract / IM / remote）统一通过本模块
//! 解析路由、等待 boot 对账收敛、检查本地网关活跃状态（fail-closed，绝不直连），
//! 并在每次 `stream_chat` 期间按可信调用目的签发短期 `kayacp_` grant，
//! 区分主聊天、辅助调用、IM 和记忆，在流结束或丢弃时经 RAII guard 立即撤销。

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures::Stream;
use tauri::{AppHandle, Manager};

use kaya_core::gateway::consumer_capability::{
    BuiltinChatAuthorization, ConsumerGrantRequest, ConsumerInstallError, ConsumerKind,
    NativeChatSendGate,
};
use kaya_core::gateway::pipeline::{Protocol, BUILTIN_CHAT_PROVIDER_ID};
use kaya_core::gateway::state::{EntryRoute, GatewayState, RouteAuth};
use kaya_core::llm::client::{ChatRequest, LLMClient, LlmError};
use kaya_core::llm::openai_compatible::OpenAiCompatibleProvider;
use kaya_core::llm::provider::{wait_abort_true, PreSendCheck};
use kaya_core::llm::types::StreamEvent;
#[cfg(test)]
use kaya_core::llm::yunhou_chat::TokenRefresher;
use kaya_core::llm::yunhou_chat::YunhouChatProvider;
use kaya_core::net::proxy::{with_send_authority, SendGate};

use crate::auth_region::{users_base, Region};
#[cfg(test)]
use crate::auth_tauri::AuthState;
use crate::auth_tauri::{builtin_chat_token_for_principal, ChatPrincipal};
use crate::gateway_tauri::GatewayTauriState;
use crate::provider_chat::{read_library_send_authority, ChatTarget};

/// `NativeKayaChat` consumer grant 生命周期上限（15 分钟，与 core 硬顶一致）。
pub(crate) const NATIVE_CHAT_GRANT_TTL_SECS: u64 = 900;
/// 等待启动期 `gateway_boot` 对账完成的最长阻塞时间。
const BOOT_SETTLE_WAIT: Duration = Duration::from_secs(3);

/// Native Kaya Chat / 辅助调用的路由规格输入。
#[derive(Clone)]
pub(crate) enum NativeChatRouteSpec {
    /// 模型库 provider（`provider_id` + `model`）。
    Library { provider_id: String, model: String },
    /// 内置 yunhou `/chat` 代理（走网关受控内部路由 `/_kaya/builtin/chat`）。
    Builtin {
        region: Region,
        staging: bool,
        builtin_model: Option<String>,
    },
    /// Legacy BYOK（`provider_id == None`，显式 `base_url` + `api_key` + `model`，含本地 Ollama）。
    LegacyByok {
        base_url: String,
        api_key: String,
        model: String,
    },
}

impl fmt::Debug for NativeChatRouteSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Library { provider_id, model } => f
                .debug_struct("NativeChatRouteSpec::Library")
                .field("provider_id", provider_id)
                .field("model", model)
                .finish(),
            Self::Builtin {
                region,
                staging,
                builtin_model,
            } => f
                .debug_struct("NativeChatRouteSpec::Builtin")
                .field("region", region)
                .field("staging", staging)
                .field("builtin_model", builtin_model)
                .finish(),
            Self::LegacyByok {
                base_url,
                api_key,
                model,
            } => f
                .debug_struct("NativeChatRouteSpec::LegacyByok")
                .field("base_url", base_url)
                .field(
                    "api_key",
                    &if api_key.trim().is_empty() {
                        "<empty>"
                    } else {
                        "<redacted>"
                    },
                )
                .field("model", model)
                .finish(),
        }
    }
}

/// 统一解析后的网关聊天客户端结果。
pub(crate) struct ResolvedNativeGatewayChat {
    /// 逻辑目标元数据（供 trace、debug capture、用量身份展示；`Library` 为 `Some`，其余 `None`）。
    pub target: Option<ChatTarget>,
    /// 真实上游 base URL（仅供 trace / debug capture；实际 HTTP 流量走本地网关）。
    pub base_url: String,
    /// 每次 `stream_chat` 现签发并 RAII 撤销对应用途 `kayacp_` grant 的客户端。
    pub client: Arc<dyn LLMClient>,
    builtin_refresher: Option<BuiltinTokenRefresher>,
}

impl ResolvedNativeGatewayChat {
    #[cfg(test)]
    pub(crate) fn for_test(client: Arc<dyn LLMClient>, base_url: impl Into<String>) -> Self {
        Self {
            target: None,
            base_url: base_url.into(),
            client,
            builtin_refresher: None,
        }
    }

    pub(crate) async fn prefetch_builtin_token(
        &self,
        abort: tokio::sync::watch::Receiver<bool>,
    ) -> Result<String, String> {
        let refresh = self
            .builtin_refresher
            .as_ref()
            .ok_or("builtin_refresher_unavailable")?;
        refresh(false, Some(abort_send_authority(abort))).await
    }
}

impl fmt::Debug for ResolvedNativeGatewayChat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedNativeGatewayChat")
            .field("target", &self.target)
            .field("base_url", &self.base_url)
            .field("client", &"<client>")
            .finish()
    }
}

type NativeGatewayRecovery = Arc<
    dyn Fn() -> Pin<Box<dyn std::future::Future<Output = Result<SocketAddr, String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
struct NativeGatewayHandle {
    core: GatewayState,
    home: PathBuf,
    live_port: Arc<AtomicU16>,
    recovery: Option<NativeGatewayRecovery>,
}

impl NativeGatewayHandle {
    fn from_state(gateway: &GatewayTauriState) -> Self {
        Self {
            core: gateway.core.clone(),
            home: gateway.home_dir().to_path_buf(),
            live_port: gateway.live_port_mirror(),
            recovery: None,
        }
    }

    fn from_state_with_recovery(
        gateway: &GatewayTauriState,
        recovery: Option<NativeGatewayRecovery>,
    ) -> Self {
        Self {
            recovery,
            ..Self::from_state(gateway)
        }
    }

    fn live_endpoint(&self) -> Option<SocketAddr> {
        let port = self.live_port.load(Ordering::SeqCst);
        (port != 0).then(|| SocketAddr::from(([127, 0, 0, 1], port)))
    }

    async fn ensure_live_endpoint(&self) -> Result<SocketAddr, String> {
        if let Some(endpoint) = self.live_endpoint() {
            return Ok(endpoint);
        }
        match self.recovery.as_ref() {
            Some(recovery) => recovery().await,
            None => Err("gateway_unavailable".to_string()),
        }
    }
}

fn app_gateway_recovery<R: tauri::Runtime>(app: &AppHandle<R>) -> NativeGatewayRecovery {
    let app = app.clone();
    Arc::new(move || {
        let app = app.clone();
        Box::pin(async move { ensure_gateway_ready_with_app(&app).await })
    })
}

#[derive(Clone)]
enum GatewayRouteMode {
    Library(ChatTarget),
    Builtin {
        users_base: String,
        builtin_model: Option<String>,
        refresher: BuiltinTokenRefresher,
    },
    LegacyByok {
        base_url: String,
        api_key: String,
        model: String,
    },
}

struct GatewayBackedChatClient {
    handle: NativeGatewayHandle,
    mode: GatewayRouteMode,
    model_history_key: String,
    conversation_id: Option<String>,
    consumer_kind: ConsumerKind,
    send_checks: GatewaySendChecks,
    #[cfg(test)]
    last_token_key: Arc<parking_lot::Mutex<Option<String>>>,
}

#[derive(Default)]
pub(crate) struct GatewaySendChecks {
    pub gate: Option<Arc<NativeChatSendGate>>,
    #[cfg(test)]
    pub before_send: Option<kaya_core::llm::provider::PreSendHook>,
}

pub(crate) type BuiltinTokenRefresher = Arc<
    dyn Fn(bool, Option<SendGate>) -> futures::future::BoxFuture<'static, Result<String, String>>
        + Send
        + Sync,
>;

pub(crate) fn abort_send_authority(abort: tokio::sync::watch::Receiver<bool>) -> SendGate {
    Arc::new(move |send| {
        let cancelled = abort.borrow();
        if *cancelled {
            return false;
        }
        send();
        true
    })
}

pub(crate) fn principal_send_authority<R: tauri::Runtime>(
    app: &AppHandle<R>,
    principal: Arc<ChatPrincipal>,
) -> SendGate {
    let app = app.clone();
    Arc::new(move |send| principal.with_current(&app.state(), send))
}

pub(crate) fn bind_builtin_chat_for_principal<R: tauri::Runtime>(
    app: &AppHandle<R>,
    principal: Arc<ChatPrincipal>,
    kind: ConsumerKind,
    session: Option<SendGate>,
) -> (BuiltinTokenRefresher, Arc<BuiltinChatAuthorization>) {
    let scope = kind.proxy_scope();
    let account = principal_send_authority(app, principal.clone());
    let first_app = app.clone();
    let first_principal = principal.clone();
    let first_account = account.clone();
    let initial: BuiltinTokenRefresher = Arc::new(move |_, request_authority| {
        let app = first_app.clone();
        let principal = first_principal.clone();
        let account = first_account.clone();
        let session = session.clone();
        Box::pin(async move {
            let listener = app.state::<GatewayTauriState>().listener_send_authority()?;
            let authority: SendGate = Arc::new(move |send| {
                with_send_authority(Some(&listener), || {
                    with_send_authority(session.as_ref(), || {
                        with_send_authority(request_authority.as_ref(), || account(send))
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
                })
                .unwrap_or(false)
            });
            builtin_chat_token_for_principal(&app, principal, None, scope, authority).await
        })
    });
    let refresh_app = app.clone();
    let expire_app = app.clone();
    let authorization = Arc::new(BuiltinChatAuthorization::new(
        account,
        Arc::new(move |rejected, authority| {
            let app = refresh_app.clone();
            let principal = principal.clone();
            Box::pin(async move {
                builtin_chat_token_for_principal(&app, principal, Some(rejected), scope, authority)
                    .await
            })
        }),
        Arc::new(move |rejected| {
            crate::gateway_tauri::clear_builtin_chat_token_cache_if_matches(
                &expire_app.state(),
                rejected,
            );
        }),
    ));
    (initial, authorization)
}

#[cfg(test)]
fn synthetic_builtin_refresher(refresher: TokenRefresher) -> BuiltinTokenRefresher {
    Arc::new(move |force, _| refresher(force))
}

#[cfg(test)]
fn synthetic_builtin_authorization(
    refresher: BuiltinTokenRefresher,
) -> Arc<BuiltinChatAuthorization> {
    Arc::new(BuiltinChatAuthorization::new(
        Arc::new(|step| {
            step();
            true
        }),
        Arc::new(move |_, _| refresher(true, None)),
        Arc::new(|_| {}),
    ))
}

struct ConsumerGrantGuard {
    core: GatewayState,
    token_key: String,
}

impl Drop for ConsumerGrantGuard {
    fn drop(&mut self) {
        let _ = self.core.revoke_consumer(&self.token_key);
    }
}

struct GuardedStream {
    inner: Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>,
    _guard: ConsumerGrantGuard,
}

impl Stream for GuardedStream {
    type Item = Result<StreamEvent, LlmError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

/// 标准化并校验 `builtin_model`（trim 后空串归 `Ok(None)`；非法或疑似凭据形态一律拒绝且不回显原值）。
fn normalize_builtin_model(model: Option<&str>) -> Result<Option<String>, String> {
    let Some(trimmed) = model.map(str::trim).filter(|m| !m.is_empty()) else {
        return Ok(None);
    };
    if !kaya_core::llm::yunhou_models::is_valid_builtin_model_id(trimmed) {
        return Err("invalid_builtin_model".to_string());
    }
    Ok(Some(trimmed.to_string()))
}

/// 检查规范化后的 Legacy BYOK URL 是否指向 ChatGPT 订阅后端（fail-closed 拒绝）。
fn is_chatgpt_backend_url(normalized_base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(normalized_base_url) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    if host == "chatgpt.com" || host.ends_with(".chatgpt.com") {
        return true;
    }
    (host == "chat.openai.com" || host.ends_with(".chat.openai.com"))
        && url
            .path()
            .to_ascii_lowercase()
            .starts_with("/backend-api/codex")
}

const BUILTIN_PRINCIPAL_CHANGED: &str = "entitlement: builtin chat authorization changed";

/// 在单次同步授权临界区内统一复核会话、渠道/记忆授权及内置路由原付费身份，
/// 保持 `authority`（实例/会话叶锁）→ `builtin.with_current`（`snapshot.try_read` + `builtin_auth_lock`）
/// 的固定锁序，与网关出站 `with_native_send_authority` 完全一致，绝不重入同一把锁。
fn with_verified_request_gate<T>(
    gate: &NativeChatSendGate,
    step: impl FnOnce() -> T,
) -> Result<T, LlmError> {
    (gate.session)()?;
    let Some(inner) = with_send_authority(gate.authority.as_ref(), || {
        with_send_authority(gate.builtin.as_ref().map(|auth| &auth.with_current), step)
    }) else {
        return Err(LlmError::Api("gateway_chat_authorization_changed".into()));
    };
    inner.ok_or_else(|| LlmError::Api(BUILTIN_PRINCIPAL_CHANGED.into()))
}

/// 与 `yunhou_chat::map_refresh_error` 保持逐字一致的刷新错误分类契约：
/// `entitlement:` 与 `refresh rejected` 原文透传为 `LlmError::Api`，其余归为可重试网络错误。
fn map_builtin_refresh_error(e: String) -> LlmError {
    if e.starts_with("entitlement:") || e.starts_with("refresh rejected") {
        LlmError::Api(e)
    } else {
        kaya_core::llm::agent::_llm_trace("yunhou_chat.refresh_error", &e);
        LlmError::Network("登录态刷新失败:网络异常,请稍后重试".into())
    }
}

/// 等待启动期网关就绪并校验当前进程是否持有活跃监听器；未启动或被异 variant 占用时 fail-closed。
pub(crate) async fn ensure_gateway_ready(
    gateway: &GatewayTauriState,
) -> Result<SocketAddr, String> {
    gateway.wait_for_boot_settle(BOOT_SETTLE_WAIT).await;
    gateway.live_endpoint().ok_or_else(|| {
        gateway
            .blocking_owner_variant()
            .map(|variant| format!("gateway_owner_blocked:{variant}"))
            .unwrap_or_else(|| "gateway_unavailable".to_string())
    })
}

async fn ensure_gateway_ready_with_recovery<F, Fut>(recover: F) -> Result<SocketAddr, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<SocketAddr, String>>,
{
    match recover().await {
        Ok(endpoint) => Ok(endpoint),
        Err(err) if err.starts_with("gateway_owner_blocked:") => Err(err),
        Err(err) => {
            crate::gateway_tauri::log_gateway_on_demand_start_failed("native_gateway_chat", &err)
                .await;
            Err("gateway_unavailable".to_string())
        }
    }
}

/// 具备 `AppHandle` 的内部入口专用：先尝试按需拉起停机内部网关，
/// 透传 `gateway_owner_blocked:*`，其余非阻塞启动失败记日志并归口为 `"gateway_unavailable"`。
pub(crate) async fn ensure_gateway_ready_with_app<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Result<SocketAddr, String> {
    if app.try_state::<GatewayTauriState>().is_none() {
        return Err("gateway_unavailable".to_string());
    }
    ensure_gateway_ready_with_recovery(|| crate::gateway_tauri::ensure_app_gateway_running(app))
        .await
}

/// 合并一次快照推送结果：`SNAPSHOT_DISCARDED` 不视为基础设施失败（保留既有非丢弃错误），
/// `Ok(())` 清除先前错误，真实失败则覆盖记录。
pub(crate) fn update_push_error(
    prev: Option<String>,
    result: Result<(), String>,
) -> Option<String> {
    match result {
        Ok(()) => None,
        Err(err) if err == crate::gateway_tauri::SNAPSHOT_DISCARDED => prev,
        Err(err) => Some(err),
    }
}

/// Library 路由解析与补偿重试：首跳未就绪时推送快照并复检；若仍为
/// `"credential_missing"` 或 `"model_unsupported"`（含 `catalog_key_skipped`），
/// 调诊断回调（`ProxyScope::Models`）以返回精确哨兵或刷新 OAuth 后再推一次快照复检。
pub(crate) async fn resolve_library_route_with_recovery<PushFn, PushFut, CheckFn, CheckFut>(
    gateway: &GatewayTauriState,
    target: &ChatTarget,
    mut push_snapshot: PushFn,
    mut check_provider_chat: CheckFn,
) -> Result<EntryRoute, String>
where
    PushFn: FnMut() -> PushFut,
    PushFut: std::future::Future<Output = Result<(), String>>,
    CheckFn: FnMut() -> CheckFut,
    CheckFut: std::future::Future<Output = Result<(), String>>,
{
    let resolve = || {
        gateway
            .resolve_consumer_route(&target.provider_id, &target.model, Protocol::OpenAiChat)
            .and_then(|(route, revision)| {
                if library_route_matches(target, &route) {
                    Ok((route, revision))
                } else {
                    Err("model_unsupported".into())
                }
            })
    };
    match resolve() {
        Ok((route, _)) => Ok(route),
        Err(code) => {
            if code == "gateway_unavailable" || code == "chatgpt_subscription_unqualified" {
                return Err(code);
            }
            let mut push_err = update_push_error(None, push_snapshot().await);
            match resolve() {
                Ok((route, _)) => Ok(route),
                Err(second) if second == "credential_missing" || second == "model_unsupported" => {
                    check_provider_chat().await?;
                    push_err = update_push_error(push_err, push_snapshot().await);
                    match resolve() {
                        Ok((route, _)) => Ok(route),
                        Err(third) => Err(push_err.unwrap_or(third)),
                    }
                }
                Err(second) => Err(second),
            }
        }
    }
}

fn library_route_matches(target: &ChatTarget, route: &EntryRoute) -> bool {
    use kaya_core::llm::openai_compatible::normalize_base_url;

    route.provider_id == target.provider_id
        && route.model == target.model
        && route.protocol == Some(Protocol::OpenAiChat)
        && route.adapter.is_none()
        && normalize_base_url(&route.base_url) == normalize_base_url(&target.base_url)
}

struct NativeGatewayCaller {
    kind: ConsumerKind,
    principal: Arc<ChatPrincipal>,
    instance: Option<SendGate>,
    preflight: Option<SendGate>,
}

impl NativeGatewayCaller {
    fn new(kind: ConsumerKind, principal: Arc<ChatPrincipal>) -> Self {
        Self {
            kind,
            principal,
            instance: None,
            preflight: None,
        }
    }
}

/// 辅助调用和 IM 必须由可信调用点指定归属。
pub(crate) async fn resolve_native_aux_gateway_client<R: tauri::Runtime>(
    app: &AppHandle<R>,
    spec: NativeChatRouteSpec,
    conversation_id: Option<&str>,
    principal: Arc<ChatPrincipal>,
    turn_authority: Option<SendGate>,
) -> Result<ResolvedNativeGatewayChat, String> {
    let mut caller = NativeGatewayCaller::new(ConsumerKind::NativeAux, principal);
    caller.instance = turn_authority;
    resolve_native_gateway_client_opts_inner(app, spec, conversation_id, true, caller).await
}

pub(crate) async fn resolve_native_im_gateway_client<R: tauri::Runtime>(
    app: &AppHandle<R>,
    spec: NativeChatRouteSpec,
    kind: kaya_core::channels::ChannelKind,
    principal: Arc<ChatPrincipal>,
    instance: SendGate,
) -> Result<ResolvedNativeGatewayChat, String> {
    let mut caller = NativeGatewayCaller::new(ConsumerKind::NativeIm(kind), principal);
    caller.instance = Some(instance);
    resolve_native_gateway_client_opts_inner(app, spec, None, true, caller).await
}

/// 桌面回合沿用入口登录票。Builtin JWT 在回合槽登记后预取。
pub(crate) async fn resolve_native_gateway_client_opts<R: tauri::Runtime>(
    app: &AppHandle<R>,
    spec: NativeChatRouteSpec,
    conversation_id: Option<&str>,
    principal: Arc<ChatPrincipal>,
    abort: tokio::sync::watch::Receiver<bool>,
) -> Result<ResolvedNativeGatewayChat, String> {
    let mut caller = NativeGatewayCaller::new(ConsumerKind::NativeKayaChat, principal);
    caller.preflight = Some(abort_send_authority(abort));
    resolve_native_gateway_client_opts_inner(app, spec, conversation_id, false, caller).await
}

async fn resolve_native_gateway_client_opts_inner<R: tauri::Runtime>(
    app: &AppHandle<R>,
    spec: NativeChatRouteSpec,
    conversation_id: Option<&str>,
    prefetch_builtin: bool,
    caller: NativeGatewayCaller,
) -> Result<ResolvedNativeGatewayChat, String> {
    let NativeGatewayCaller {
        kind: consumer_kind,
        principal,
        instance,
        preflight,
    } = caller;
    let account = principal_send_authority(app, principal.clone());
    let authenticated: SendGate = {
        let account = account.clone();
        let instance = instance.clone();
        Arc::new(move |send| {
            with_send_authority(instance.as_ref(), || account(send)).unwrap_or(false)
        })
    };
    if !authenticated(&mut || {}) {
        return Err("gateway_chat_authorization_changed".into());
    }
    let gateway = app.state::<GatewayTauriState>();
    ensure_gateway_ready_with_app(app).await?;
    let gateway_recovery = app_gateway_recovery(app);

    match spec {
        NativeChatRouteSpec::Library { provider_id, model } => {
            let store_path = gateway.model_library_path();
            let (providers, library_ticket) =
                read_library_send_authority(store_path.clone()).await?;
            let target =
                crate::provider_chat::resolve_chat_target(&providers, &provider_id, &model)?;
            let provider = providers
                .iter()
                .find(|provider| provider.id == target.provider_id)
                .ok_or("gateway_library_target_changed")?;
            let is_oauth = crate::model_library::provider_auth_kind(provider) == "oauth";
            let preset = provider.preset_id.clone();
            let (region, staging) = (principal.region, principal.staging);
            let listener = gateway.listener_send_authority()?;
            let diagnostic: SendGate = {
                let authenticated = authenticated.clone();
                Arc::new(move |send| {
                    with_send_authority(Some(&listener), || {
                        with_send_authority(preflight.as_ref(), || authenticated(send))
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
                })
            };
            let route = resolve_library_route_with_recovery(
                &gateway,
                &target,
                || crate::gateway_tauri::push_route_snapshot_for_native_async(app),
                || {
                    crate::provider_chat::validate_provider_chat_target_for_scope(
                        &providers,
                        &target,
                        region,
                        staging,
                        consumer_kind.proxy_scope(),
                        crate::provider_auth::OAuthRefreshAuthority {
                            library: library_ticket.clone(),
                            send: diagnostic.clone(),
                        },
                    )
                },
            )
            .await?;
            let check = crate::provider_chat::build_library_send_check_factory(
                store_path,
                target.clone(),
                is_oauth,
                preset.clone().filter(|_| is_oauth),
                region,
                staging,
                "gateway_library_target_changed",
                None,
                #[cfg(test)]
                app.try_state::<crate::provider_chat::PostResolveKeyStoreFactory>()
                    .map(|keys| keys.inner().clone()),
                #[cfg(test)]
                None,
            );
            let prepare_route = {
                let target = target.clone();
                Arc::new(move |route: &EntryRoute| {
                    if !library_route_matches(&target, route)
                        || route.oauth_bearer != is_oauth
                        || (is_oauth && (preset.is_none() || route.oauth_preset_id != preset))
                    {
                        return Box::pin(async {
                            Err(LlmError::Api("gateway_library_target_changed".into()))
                        })
                            as futures::future::BoxFuture<'static, _>;
                    }
                    check(
                        route.api_key.clone().unwrap_or_default(),
                        Some(route.extra_headers.clone()),
                    )
                })
            };
            let client = Arc::new(GatewayBackedChatClient {
                handle: NativeGatewayHandle::from_state_with_recovery(
                    &gateway,
                    Some(gateway_recovery.clone()),
                ),
                model_history_key: format!(
                    "library\0{}\0{}\0{}",
                    target.provider_id, target.model, target.base_url
                ),
                mode: GatewayRouteMode::Library(target.clone()),
                conversation_id: conversation_id.map(str::to_string),
                consumer_kind,
                send_checks: GatewaySendChecks {
                    gate: Some(Arc::new(NativeChatSendGate {
                        handoff_project: None,
                        session: Arc::new(|| Ok(())),
                        authority: Some(authenticated),
                        prepare_route: Some(prepare_route),
                        builtin: None,
                    })),
                    ..Default::default()
                },
                #[cfg(test)]
                last_token_key: Arc::new(parking_lot::Mutex::new(None)),
            });
            Ok(ResolvedNativeGatewayChat {
                target: Some(target),
                base_url: route.base_url,
                client,
                builtin_refresher: None,
            })
        }
        NativeChatRouteSpec::Builtin {
            region,
            staging,
            builtin_model,
        } => {
            let builtin_model = normalize_builtin_model(builtin_model.as_deref())?;
            principal.check_builtin_environment(region, staging)?;
            let (refresher, authorization) =
                bind_builtin_chat_for_principal(app, principal, consumer_kind, instance.clone());
            if prefetch_builtin {
                // 在提交用户消息之前返回精确的登录和付费哨兵。
                refresher(false, preflight).await?;
            }
            resolve_native_gateway_client_with_state_inner(
                &gateway,
                NativeChatRouteSpec::Builtin {
                    region,
                    staging,
                    builtin_model,
                },
                Some(refresher),
                conversation_id,
                consumer_kind,
                Some(gateway_recovery.clone()),
                GatewaySendChecks {
                    gate: Some(Arc::new(NativeChatSendGate {
                        handoff_project: None,
                        authority: instance,
                        session: Arc::new(|| Ok(())),
                        prepare_route: None,
                        builtin: Some(authorization),
                    })),
                    ..Default::default()
                },
            )
            .await
        }
        legacy @ NativeChatRouteSpec::LegacyByok { .. } => {
            resolve_native_gateway_client_with_state_inner(
                &gateway,
                legacy,
                None,
                conversation_id,
                consumer_kind,
                Some(gateway_recovery.clone()),
                GatewaySendChecks {
                    gate: Some(Arc::new(NativeChatSendGate {
                        handoff_project: None,
                        session: Arc::new(|| Ok(())),
                        authority: Some(authenticated),
                        prepare_route: None,
                        builtin: None,
                    })),
                    ..Default::default()
                },
            )
            .await
        }
    }
}

#[cfg(test)]
/// 可测试接缝（不依赖 `AppHandle`）：与生产入口共用同一 `GatewayBackedChatClient`。
pub(crate) async fn resolve_native_gateway_client_with_state(
    gateway: &GatewayTauriState,
    spec: NativeChatRouteSpec,
    builtin_refresher: Option<TokenRefresher>,
    conversation_id: Option<&str>,
) -> Result<ResolvedNativeGatewayChat, String> {
    resolve_native_gateway_client_with_state_inner(
        gateway,
        spec,
        builtin_refresher.map(synthetic_builtin_refresher),
        conversation_id,
        ConsumerKind::NativeKayaChat,
        None,
        GatewaySendChecks::default(),
    )
    .await
}

#[cfg(test)]
pub(crate) async fn resolve_native_aux_gateway_client_with_state(
    gateway: &GatewayTauriState,
    spec: NativeChatRouteSpec,
    builtin_refresher: Option<TokenRefresher>,
    conversation_id: Option<&str>,
) -> Result<ResolvedNativeGatewayChat, String> {
    resolve_native_gateway_client_with_state_inner(
        gateway,
        spec,
        builtin_refresher.map(synthetic_builtin_refresher),
        conversation_id,
        ConsumerKind::NativeAux,
        None,
        GatewaySendChecks::default(),
    )
    .await
}

pub(crate) async fn resolve_native_remote_gateway_client(
    gateway: &GatewayTauriState,
    spec: NativeChatRouteSpec,
    builtin_refresher: Option<BuiltinTokenRefresher>,
    send_checks: GatewaySendChecks,
) -> Result<Arc<dyn LLMClient>, String> {
    resolve_native_gateway_client_with_state_inner(
        gateway,
        spec,
        builtin_refresher,
        None,
        ConsumerKind::NativeKayaChat,
        None,
        send_checks,
    )
    .await
    .map(|resolved| resolved.client)
}

async fn resolve_native_gateway_client_with_state_inner(
    gateway: &GatewayTauriState,
    spec: NativeChatRouteSpec,
    builtin_refresher: Option<BuiltinTokenRefresher>,
    conversation_id: Option<&str>,
    consumer_kind: ConsumerKind,
    recovery: Option<NativeGatewayRecovery>,
    send_checks: GatewaySendChecks,
) -> Result<ResolvedNativeGatewayChat, String> {
    let _endpoint = ensure_gateway_ready(gateway).await?;

    match spec {
        NativeChatRouteSpec::Library { provider_id, model } => {
            let (route, _rev) =
                gateway.resolve_consumer_route(&provider_id, &model, Protocol::OpenAiChat)?;
            let target = ChatTarget {
                provider_id: provider_id.clone(),
                model: model.clone(),
                base_url: route.base_url.clone(),
            };
            let client = Arc::new(GatewayBackedChatClient {
                handle: NativeGatewayHandle::from_state_with_recovery(gateway, recovery.clone()),
                model_history_key: format!(
                    "library\0{}\0{}\0{}",
                    target.provider_id, target.model, target.base_url
                ),
                mode: GatewayRouteMode::Library(target.clone()),
                conversation_id: conversation_id.map(str::to_string),
                consumer_kind,
                send_checks,
                #[cfg(test)]
                last_token_key: Arc::new(parking_lot::Mutex::new(None)),
            });
            Ok(ResolvedNativeGatewayChat {
                target: Some(target),
                base_url: route.base_url,
                client,
                builtin_refresher: None,
            })
        }
        NativeChatRouteSpec::Builtin {
            region,
            staging,
            builtin_model,
        } => {
            let builtin_model = normalize_builtin_model(builtin_model.as_deref())?;
            let users_base = users_base(region, staging).to_string();
            let refresher =
                builtin_refresher.ok_or_else(|| "builtin_refresher_unavailable".to_string())?;
            let client = Arc::new(GatewayBackedChatClient {
                handle: NativeGatewayHandle::from_state_with_recovery(gateway, recovery.clone()),
                model_history_key: format!("builtin\0{users_base}\0{builtin_model:?}"),
                mode: GatewayRouteMode::Builtin {
                    users_base: users_base.clone(),
                    builtin_model,
                    refresher: refresher.clone(),
                },
                conversation_id: conversation_id.map(str::to_string),
                consumer_kind,
                send_checks,
                #[cfg(test)]
                last_token_key: Arc::new(parking_lot::Mutex::new(None)),
            });
            Ok(ResolvedNativeGatewayChat {
                target: None,
                base_url: users_base,
                client,
                builtin_refresher: Some(refresher),
            })
        }
        NativeChatRouteSpec::LegacyByok {
            base_url,
            api_key,
            model,
        } => {
            let normalized = crate::llm_commands::resolve_byok_base_url(
                false,
                Some(&base_url),
                &model,
                Region::Cn,
                false,
            )?;
            if is_chatgpt_backend_url(&normalized) {
                return Err("chatgpt_subscription_unqualified".to_string());
            }
            let client = Arc::new(GatewayBackedChatClient {
                handle: NativeGatewayHandle::from_state_with_recovery(gateway, recovery),
                model_history_key: format!("legacy\0{normalized}\0{model}"),
                mode: GatewayRouteMode::LegacyByok {
                    base_url: normalized.clone(),
                    api_key,
                    model,
                },
                conversation_id: conversation_id.map(str::to_string),
                consumer_kind,
                send_checks,
                #[cfg(test)]
                last_token_key: Arc::new(parking_lot::Mutex::new(None)),
            });
            Ok(ResolvedNativeGatewayChat {
                target: None,
                base_url: normalized,
                client,
                builtin_refresher: None,
            })
        }
    }
}

#[async_trait]
impl LLMClient for GatewayBackedChatClient {
    fn model_history_key(&self) -> Option<&str> {
        Some(&self.model_history_key)
    }

    async fn stream_chat(
        &self,
        request: ChatRequest,
        abort: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError> {
        self.stream_chat_with_handoff(request, abort, None, None)
            .await
    }

    async fn stream_chat_with_handoff(
        &self,
        request: ChatRequest,
        mut abort: tokio::sync::watch::Receiver<bool>,
        handoff_project: Option<kaya_core::memory::scope::ProjectHandoffPermit>,
        memory: Option<Arc<kaya_core::memory::shared::SharedTurnMemory>>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError> {
        if *abort.borrow() {
            return Ok(crate::provider_chat::aborted_stream());
        }
        let builtin = self
            .send_checks
            .gate
            .as_ref()
            .and_then(|gate| gate.builtin.clone());
        #[cfg(test)]
        let builtin = builtin.or_else(|| match &self.mode {
            GatewayRouteMode::Builtin { refresher, .. } => {
                Some(synthetic_builtin_authorization(refresher.clone()))
            }
            _ => None,
        });
        let client_gate = self.send_checks.gate.as_ref();
        let session = client_gate.map(|gate| gate.session.clone());
        let authority = client_gate.and_then(|gate| gate.authority.clone());
        let abort_authority = abort_send_authority(abort.clone());
        let request_gate = Arc::new(NativeChatSendGate {
            handoff_project,
            session: Arc::new({
                let request_abort = abort.clone();
                move || {
                    if *request_abort.borrow() {
                        return Err(LlmError::Api("gateway_turn_aborted".into()));
                    }
                    session.as_ref().map_or(Ok(()), |check| check())
                }
            }),
            authority: Some(Arc::new({
                let abort_authority = abort_authority.clone();
                move |send| {
                    // 覆盖回环提交之后的上游请求和重试。每次提交都与清空互斥。
                    let mut submit = || {
                        with_send_authority(authority.as_ref(), || abort_authority(send))
                            .unwrap_or(false)
                    };
                    match &memory {
                        Some(proof) => proof.with_current_submission(submit).unwrap_or(false),
                        None => submit(),
                    }
                }
            })),
            prepare_route: client_gate.and_then(|gate| gate.prepare_route.clone()),
            builtin,
        });
        with_verified_request_gate(&request_gate, || {})?;
        let _initial_endpoint = self
            .handle
            .ensure_live_endpoint()
            .await
            .map_err(LlmError::Api)?;
        if *abort.borrow() {
            return Ok(crate::provider_chat::aborted_stream());
        }
        with_verified_request_gate(&request_gate, || {})?;
        let process = kaya_core::process::identity::current_process_identity()
            .map_err(|_| LlmError::Api("gateway_unavailable".into()))?;

        // Builtin 在重试循环外取一次 JWT，避免快照 RevisionDrift 重试触发多次 refresh。
        let builtin_jwt = match &self.mode {
            GatewayRouteMode::Builtin { refresher, .. } => tokio::select! {
                biased;
                _ = wait_abort_true(&mut abort) => return Ok(crate::provider_chat::aborted_stream()),
                jwt = refresher(false, Some(abort_authority)) => Some(jwt.map_err(map_builtin_refresh_error)?),
            },
            _ => None,
        };

        let mut installed = None;
        for attempt in 0..3 {
            let endpoint = self
                .handle
                .ensure_live_endpoint()
                .await
                .map_err(LlmError::Api)?;
            if *abort.borrow() {
                return Ok(crate::provider_chat::aborted_stream());
            }
            with_verified_request_gate(&request_gate, || {})?;

            let (route, expected_revision, logical_model) = match &self.mode {
                GatewayRouteMode::Library(target) => {
                    match GatewayTauriState::resolve_consumer_route_inner(
                        &self.handle.core,
                        &self.handle.home,
                        Some(endpoint),
                        &target.provider_id,
                        &target.model,
                        Protocol::OpenAiChat,
                    ) {
                        Ok((mut route, rev)) if library_route_matches(target, &route) => {
                            if route.alias.trim().is_empty() {
                                route.alias = route.provider_id.clone();
                            }
                            (route, rev, target.model.clone())
                        }
                        Err(code) if code == "gateway_unavailable" => {
                            return Err(LlmError::Api("gateway_unavailable".into()));
                        }
                        Err(code) if code == "chatgpt_subscription_unqualified" => {
                            return Err(LlmError::Api("chatgpt_subscription_unqualified".into()));
                        }
                        Ok(_) | Err(_) => {
                            return Err(LlmError::Api("gateway_route_revoked".into()));
                        }
                    }
                }
                GatewayRouteMode::Builtin {
                    users_base,
                    builtin_model,
                    ..
                } => {
                    let rev = self.handle.core.snapshot_revision();
                    let route = EntryRoute {
                        base_url: users_base.clone(),
                        model: builtin_model.clone().unwrap_or_default(),
                        api_key: builtin_jwt.clone(),
                        auth: RouteAuth::Bearer,
                        oauth_bearer: true,
                        provider_id: BUILTIN_CHAT_PROVIDER_ID.to_string(),
                        protocol: Some(Protocol::BuiltinChat),
                        route_id: format!(
                            "builtin:{}",
                            builtin_model.as_deref().unwrap_or("default")
                        ),
                        alias: "builtin".to_string(),
                        ..EntryRoute::default()
                    };
                    (route, rev, builtin_model.clone().unwrap_or_default())
                }
                GatewayRouteMode::LegacyByok {
                    base_url,
                    api_key,
                    model,
                } => {
                    let rev = self.handle.core.snapshot_revision();
                    let req_model = request.model.trim();
                    let effective_model = if req_model.is_empty() {
                        model.trim().to_string()
                    } else {
                        req_model.to_string()
                    };
                    let has_key = !api_key.trim().is_empty();
                    let auth = if has_key {
                        RouteAuth::Bearer
                    } else {
                        RouteAuth::Passthrough
                    };
                    let alias =
                        format!("custom-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
                    let route_id = format!(
                        "custom:{}",
                        if effective_model.is_empty() {
                            "default"
                        } else {
                            effective_model.as_str()
                        }
                    );
                    let route = EntryRoute {
                        base_url: base_url.clone(),
                        model: effective_model.clone(),
                        api_key: has_key.then(|| api_key.clone()),
                        auth,
                        oauth_bearer: false,
                        provider_id: "custom".to_string(),
                        protocol: Some(Protocol::OpenAiChat),
                        route_id,
                        alias,
                        ..EntryRoute::default()
                    };
                    (route, rev, effective_model)
                }
            };

            let route_check = if let Some(prepare) = request_gate.prepare_route.as_ref() {
                Some(tokio::select! {
                    biased;
                    _ = wait_abort_true(&mut abort) => return Ok(crate::provider_chat::aborted_stream()),
                    check = prepare(&route) => check?,
                })
            } else {
                None
            };

            let grant_request = ConsumerGrantRequest {
                kind: self.consumer_kind,
                endpoint,
                process,
                route: route.clone(),
                expected_revision,
                ttl_secs: NATIVE_CHAT_GRANT_TTL_SECS,
            };
            let install_res = with_verified_request_gate(&request_gate, || {
                self.handle
                    .core
                    .install_native_model_consumer(grant_request, Some(request_gate.clone()))
            })?;

            match install_res {
                Ok(issued) => {
                    installed = Some((endpoint, issued, route, logical_model, route_check));
                    break;
                }
                Err(ConsumerInstallError::RevisionDrift) if attempt < 2 => continue,
                Err(ConsumerInstallError::RevisionDrift) => {
                    return Err(LlmError::Api("gateway_route_revoked".into()));
                }
                Err(ConsumerInstallError::InvalidEndpoint) => {
                    return Err(LlmError::Api("gateway_unavailable".into()));
                }
                Err(ConsumerInstallError::ChatgptNotAllowed) => {
                    return Err(LlmError::Api("chatgpt_subscription_unqualified".into()));
                }
                Err(err) => {
                    return Err(LlmError::Api(err.code().to_string()));
                }
            }
        }

        let (endpoint, issued, route, logical_model, route_check) =
            installed.ok_or_else(|| LlmError::Api("gateway_route_revoked".into()))?;

        #[cfg(test)]
        {
            *self.last_token_key.lock() = Some(issued.token_key.clone());
        }

        let grant_guard = ConsumerGrantGuard {
            core: self.handle.core.clone(),
            token_key: issued.token_key,
        };
        let token = issued.token;
        let pre_send = Some(Arc::new(move || {
            (request_gate.session)()?;
            if let Some(route) = &route_check {
                (route.check)()?;
            }
            Ok(())
        }) as PreSendCheck);

        let inner: Arc<dyn LLMClient> = match &self.mode {
            GatewayRouteMode::Library(_) | GatewayRouteMode::LegacyByok { .. } => {
                let client = OpenAiCompatibleProvider::new_gateway(
                    token.as_str().to_string(),
                    format!("http://{endpoint}/v1"),
                    logical_model,
                    self.conversation_id.as_deref(),
                    route.base_url.clone(),
                    route.alias_full(),
                )
                .with_pre_send_check(pre_send);
                #[cfg(test)]
                let client = client.with_pre_send_hook(self.send_checks.before_send.clone());
                Arc::new(client)
            }
            GatewayRouteMode::Builtin { builtin_model, .. } => Arc::new(
                YunhouChatProvider::new_gateway(endpoint, token.as_str().to_string())
                    .with_model_selection(builtin_model.clone())
                    .with_pre_send_check(pre_send),
            ),
        };

        let inner_stream = inner.stream_chat(request, abort).await?;
        drop(token);
        drop(inner);

        Ok(Box::pin(GuardedStream {
            inner: inner_stream,
            _guard: grant_guard,
        }))
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[path = "native_gateway_chat/p1_real_sidecar.rs"]
mod p1_real_sidecar;

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;

    use futures::StreamExt;
    use wiremock::matchers::{header, method as wm_method, path as wm_path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use kaya_core::catalog::UpstreamFlavor;
    use kaya_core::gateway::config::{self, GatewayConfig, OwnerClaim};
    use kaya_core::gateway::state::{CatalogEntry, RouteSnapshot};
    use kaya_core::llm::scrub::ScrubLevel;

    fn dummy_request(model: &str) -> ChatRequest {
        ChatRequest::one_shot(model.to_string(), "hello".to_string(), Vec::new())
    }

    /// 独立子进程隔离：避免同进程其他并行测试（如 `peer_tauri` / `agent_observation_tauri`）
    /// 调用 `portable_pty::spawn_command`（`fork`→`exec`）在预 exec 窗口短暂继承本进程
    /// loopback TCP socket FD，导致网关 `find_socket_owner` 合法返回 `Ambiguous` 并触发
    /// `gateway_route_revoked`（同 `crates/kaya-core/src/process/identity.rs` 的子进程隔离策略）。
    fn isolate_live_gateway_test(test_name: &str) -> bool {
        crate::test_support::isolated_test(&format!("native_gateway_chat::tests::{test_name}"))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn task9_native_byok_cannot_send_after_logout_or_account_round_trip() {
        if isolate_live_gateway_test(
            "task9_native_byok_cannot_send_after_logout_or_account_round_trip",
        ) {
            return;
        }
        use crate::auth_state::{EntitlementSnapshot, Plan, Status};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let home = tempfile::tempdir().unwrap();
        config::save_config(
            home.path(),
            &GatewayConfig {
                port: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        app.manage(GatewayTauriState::new(
            home.path().into(),
            "com.kaya.test.native-authority".into(),
        ));
        let auth = app.state::<AuthState>();
        let gateway = app.state::<GatewayTauriState>();
        gateway.core.set_audit(false);
        gateway.core.set_app_log(false);
        gateway.core.set_usage(false);
        gateway.core.set_privacy(false);
        gateway.start_live_listener_for_test().await.unwrap();
        let upstream = MockServer::start().await;
        Mock::given(wm_path("/v1/chat/completions"))
            .respond_with(sse_response("authorized"))
            .mount(&upstream)
            .await;
        let account_a = EntitlementSnapshot {
            user_id: "fixture-a".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: Plan::Trial,
            status: Status::Expired,
            has_access: false,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: None,
            verified_at: chrono::Utc::now(),
        };
        auth.replace_snapshot(Some(account_a.clone())).await;
        let spec = NativeChatRouteSpec::LegacyByok {
            base_url: format!("{}/v1", upstream.uri()),
            api_key: "fixture-key".into(),
            model: "fixture".into(),
        };
        let (_abort, rx) = tokio::sync::watch::channel(false);
        let resolve = || async {
            let principal = Arc::new(ChatPrincipal::capture(&auth, false).await.unwrap());
            resolve_native_gateway_client_opts(
                app.handle(),
                spec.clone(),
                None,
                principal,
                rx.clone(),
            )
            .await
        };
        let first = resolve().await.unwrap();
        let mut account_b = account_a.clone();
        account_b.user_id = "fixture-b".into();
        auth.replace_snapshot(Some(account_b)).await;
        auth.replace_snapshot(Some(account_a)).await;
        if let Ok(mut stream) = first
            .client
            .stream_chat(dummy_request("fixture"), rx.clone())
            .await
        {
            while stream.next().await.is_some() {}
        }
        let after_round_trip = upstream.received_requests().await.unwrap().len();

        let fresh = resolve().await.unwrap();
        let mut stream = fresh
            .client
            .stream_chat(dummy_request("fixture"), rx.clone())
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        let after_current = upstream.received_requests().await.unwrap().len();
        auth.replace_snapshot(None).await;
        if let Ok(mut stream) = fresh.client.stream_chat(dummy_request("fixture"), rx).await {
            while stream.next().await.is_some() {}
        }
        let after_logout = upstream.received_requests().await.unwrap().len();
        assert_eq!(
            (after_round_trip, after_current, after_logout),
            (0, 1, 1),
            "A→B→A, unpaid BYOK, logout"
        );
        gateway.stop_live_listener_for_test().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn task9_native_library_rejects_read_failure_and_target_changes_with_stale_snapshot() {
        use crate::auth_state::{EntitlementSnapshot, Plan, Status};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let home = tempfile::tempdir().unwrap();
        config::save_config(
            home.path(),
            &GatewayConfig {
                port: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        app.manage(GatewayTauriState::new(
            home.path().into(),
            "com.kaya.test.native-authority".into(),
        ));
        let auth = app.state::<AuthState>();
        let gateway = app.state::<GatewayTauriState>();
        gateway.core.set_audit(false);
        gateway.core.set_app_log(false);
        gateway.core.set_usage(false);
        gateway.core.set_privacy(false);
        gateway.start_live_listener_for_test().await.unwrap();
        let upstream = MockServer::start().await;
        let replacement = MockServer::start().await;
        Mock::given(wm_path("/v1/chat/completions"))
            .respond_with(sse_response("authorized"))
            .mount(&upstream)
            .await;
        let account_a = EntitlementSnapshot {
            user_id: "fixture-a".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: Plan::Trial,
            status: Status::Expired,
            has_access: false,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: None,
            verified_at: chrono::Utc::now(),
        };
        auth.replace_snapshot(Some(account_a)).await;
        let (_abort, rx) = tokio::sync::watch::channel(false);
        let mut requests = Vec::new();
        let library_path = home.path().join(".kaya/model-library.json");
        let base_url = format!("{}/v1", upstream.uri());
        let library = serde_json::json!({
            "version": 2,
            "providers": [{
                "id": "p_fixture", "name": "Fixture",
                "chat": {"base_url": base_url, "model": "fixture", "thinking": "auto"},
                "models": [{"id": "fixture"}]
            }]
        });
        seed_catalog_snapshot(
            &gateway,
            "p_fixture",
            "fixture",
            base_url,
            Some("fixture-key".into()),
            false,
            None,
        );
        let mut moved = library.clone();
        moved["providers"][0]["chat"]["base_url"] = format!("{}/v1", replacement.uri()).into();
        for contents in [
            "{".to_string(),
            r#"{"version":2,"providers":[{"id":"p_fixture","name":"Fixture","models":[]}]}"#
                .to_string(),
            moved.to_string(),
        ] {
            std::fs::write(&library_path, library.to_string()).unwrap();
            let library_client = resolve_native_gateway_client_opts(
                app.handle(),
                NativeChatRouteSpec::Library {
                    provider_id: "p_fixture".into(),
                    model: "fixture".into(),
                },
                None,
                Arc::new(ChatPrincipal::capture(&auth, false).await.unwrap()),
                rx.clone(),
            )
            .await
            .unwrap();
            std::fs::write(&library_path, contents).unwrap();
            if let Ok(mut stream) = library_client
                .client
                .stream_chat(dummy_request("fixture"), rx.clone())
                .await
            {
                while stream.next().await.is_some() {}
            }
            requests.push(upstream.received_requests().await.unwrap().len());
        }
        assert_eq!(
            requests,
            vec![0, 0, 0],
            "library read failure, model deletion and endpoint change"
        );
        assert!(replacement.received_requests().await.unwrap().is_empty());
        gateway.stop_live_listener_for_test().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn task9_r1_saved_provider_headers_fence_stale_library_route() {
        if isolate_live_gateway_test("task9_r1_saved_provider_headers_fence_stale_library_route") {
            return;
        }
        use crate::auth_state::{EntitlementSnapshot, Plan, Status};
        use crate::model_library::KeyStore;

        struct FixtureKeys;
        impl KeyStore for FixtureKeys {
            fn get(&self, _: &str) -> Result<Option<String>, String> {
                Ok(Some("fixture-key".into()))
            }
            fn set(&mut self, _: &str, _: &str) -> Result<(), String> {
                unreachable!()
            }
            fn delete(&mut self, _: &str) -> Result<(), String> {
                unreachable!()
            }
        }
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let home = tempfile::tempdir().unwrap();
        config::save_config(
            home.path(),
            &GatewayConfig {
                port: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let app = tauri::test::mock_app();
        let keys: crate::provider_chat::PostResolveKeyStoreFactory =
            Arc::new(|| Box::new(FixtureKeys));
        app.manage(keys);
        app.manage(AuthState::new(false));
        app.manage(GatewayTauriState::new(
            home.path().into(),
            "com.kaya.test.header-authority".into(),
        ));
        let auth = app.state::<AuthState>();
        auth.replace_snapshot(Some(EntitlementSnapshot {
            user_id: "fixture".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: Plan::Trial,
            status: Status::Expired,
            has_access: false,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: None,
            verified_at: chrono::Utc::now(),
        }))
        .await;
        let gateway = app.state::<GatewayTauriState>();
        gateway.core.set_audit(false);
        gateway.core.set_app_log(false);
        gateway.core.set_usage(false);
        gateway.core.set_privacy(false);
        gateway.start_live_listener_for_test().await.unwrap();

        let upstream = MockServer::start().await;
        Mock::given(wm_path("/v1/chat/completions"))
            .respond_with(sse_response("fixture"))
            .mount(&upstream)
            .await;
        let url = format!("{}/v1", upstream.uri());
        let path = gateway.model_library_path();
        let publish = |tenant: &str| {
            let route = EntryRoute {
                protocol: Some(Protocol::OpenAiChat),
                base_url: url.clone(),
                provider_id: "p_fixture".into(),
                model: "fixture".into(),
                route_id: "p_fixture:fixture".into(),
                alias: "fixture".into(),
                api_key: Some("fixture-key".into()),
                auth: RouteAuth::Bearer,
                extra_headers: vec![("x-tenant".into(), tenant.into())],
                ..EntryRoute::default()
            };
            let mut catalog = HashMap::new();
            catalog.insert(
                "p_fixture:fixture".into(),
                CatalogEntry {
                    provider_id: "p_fixture".into(),
                    model_id: "fixture".into(),
                    routes: [(Protocol::OpenAiChat, route)].into_iter().collect(),
                    ..CatalogEntry::default()
                },
            );
            gateway.core.swap_snapshot(RouteSnapshot::assemble(
                HashMap::new(),
                HashMap::new(),
                catalog,
                ScrubLevel::Minimal,
                false,
                config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ));
        };
        let provider = |tenant: &str| {
            serde_json::json!({
                "version": 2,
                "providers": [{
                    "id": "p_fixture", "name": "Fixture",
                    "chat": {"base_url": url, "model": "fixture", "thinking": "auto"},
                    "extra_headers": {"x-tenant": tenant},
                    "models": [{"id": "fixture"}]
                }]
            })
        };
        std::fs::write(&path, provider("before").to_string()).unwrap();
        publish("before");
        let (_abort, rx) = tokio::sync::watch::channel(false);
        let client = resolve_native_gateway_client_opts(
            app.handle(),
            NativeChatRouteSpec::Library {
                provider_id: "p_fixture".into(),
                model: "fixture".into(),
            },
            None,
            Arc::new(ChatPrincipal::capture(&auth, false).await.unwrap()),
            rx.clone(),
        )
        .await
        .unwrap()
        .client;

        std::fs::write(&path, provider("after").to_string()).unwrap();
        if let Ok(mut stream) = client
            .stream_chat(dummy_request("fixture"), rx.clone())
            .await
        {
            while stream.next().await.is_some() {}
        }
        assert!(
            upstream.received_requests().await.unwrap().is_empty(),
            "stale tenant header reached upstream"
        );

        publish("after");
        let mut stream = client
            .stream_chat(dummy_request("fixture"), rx)
            .await
            .unwrap();
        while let Some(item) = stream.next().await {
            item.unwrap();
        }
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].headers["x-tenant"], "after");
        gateway.stop_live_listener_for_test().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn remote_route_rechecks_authority_after_loopback_and_sends_zero_upstream() {
        check_revocation_after_loopback(false).await;
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test(flavor = "current_thread")]
    async fn im_clear_after_loopback_sends_zero_upstream() {
        check_revocation_after_loopback(true).await;
    }

    async fn check_revocation_after_loopback(clear_memory: bool) {
        use kaya_core::gateway::consumer_capability::ConsumerRouteCheck;
        use kaya_core::memory::{
            lease::ScopeAuthorityStore,
            scope::GLOBAL_SCOPE_KEY,
            shared::{MemoryOrigin, SharedTurnMemory},
        };

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let home = tempfile::tempdir().unwrap();
        config::save_config(
            home.path(),
            &GatewayConfig {
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let gateway = GatewayTauriState::new(
            home.path().to_path_buf(),
            "com.kaya.test.remote-gate".into(),
        );
        gateway.core.set_audit(false);
        gateway.core.set_app_log(false);
        gateway.core.set_usage(false);
        gateway.core.set_privacy(false);
        gateway.start_live_listener_for_test().await.unwrap();
        let upstream = MockServer::start().await;
        let root = home.path().join(".kaya");
        let memory = clear_memory
            .then(|| Arc::new(SharedTurnMemory::capture(&root, MemoryOrigin::Im).unwrap()));
        let calls = Arc::new(AtomicUsize::new(0));
        let prepare_route: ConsumerRouteCheck = {
            let calls = calls.clone();
            Arc::new(move |_| {
                let index = calls.fetch_add(1, Ordering::SeqCst);
                let root = root.clone();
                Box::pin(async move {
                    // 第一次在本机网关登记，第二次在网关收到请求后、上游发送前。
                    if clear_memory && index == 1 {
                        ScopeAuthorityStore::open_or_init(
                            &kaya_core::agents::agent_host_root(root.parent().unwrap())
                                .join("codex-memory"),
                            GLOBAL_SCOPE_KEY,
                        )
                        .unwrap()
                        .advance(true)
                        .unwrap();
                    }
                    if index == 0 || clear_memory {
                        Ok(
                            kaya_core::gateway::consumer_capability::ConsumerSendPermit {
                                check: Arc::new(|| Ok(())),
                                with_current: Arc::new(|send| {
                                    send();
                                    true
                                }),
                            },
                        )
                    } else {
                        Err(LlmError::Api(
                            "remote_byok_config_changed_or_revoked".into(),
                        ))
                    }
                })
            })
        };
        let client = resolve_native_gateway_client_with_state_inner(
            &gateway,
            NativeChatRouteSpec::LegacyByok {
                base_url: format!("{}/v1", upstream.uri()),
                api_key: "test-key".into(),
                model: "test-model".into(),
            },
            None,
            None,
            if clear_memory {
                ConsumerKind::NativeIm(kaya_core::channels::ChannelKind::Feishu)
            } else {
                ConsumerKind::NativeKayaChat
            },
            None,
            GatewaySendChecks {
                gate: Some(Arc::new(NativeChatSendGate {
                    handoff_project: None,
                    authority: None,
                    builtin: None,
                    session: Arc::new(|| Ok(())),
                    prepare_route: Some(prepare_route),
                })),
                before_send: None,
            },
        )
        .await
        .unwrap();

        let (_abort, rx) = tokio::sync::watch::channel(false);
        if let Ok(mut stream) = client
            .client
            .stream_chat_with_handoff(dummy_request("test-model"), rx, None, memory)
            .await
        {
            assert!(matches!(stream.next().await, Some(Err(_))));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(upstream.received_requests().await.unwrap().is_empty());
        gateway.stop_live_listener_for_test().await;
    }

    fn seed_catalog_snapshot(
        gw: &GatewayTauriState,
        provider_id: &str,
        model_id: &str,
        base_url: String,
        api_key: Option<String>,
        oauth_bearer: bool,
        upstream_flavor: Option<UpstreamFlavor>,
    ) {
        let has_key = api_key.as_deref().is_some_and(|k| !k.trim().is_empty());
        let route = EntryRoute {
            base_url,
            model: model_id.to_string(),
            api_key,
            auth: if has_key {
                RouteAuth::Bearer
            } else {
                RouteAuth::Passthrough
            },
            oauth_bearer,
            oauth_preset_id: None,
            provider_id: provider_id.to_string(),
            protocol: Some(Protocol::OpenAiChat),
            adapter: None,
            route_id: format!("{provider_id}:{model_id}"),
            alias: model_id.to_string(),
            extra_headers: Vec::new(),
            session_fallback: None,
            account_id: None,
            upstream_flavor,
        };
        let mut catalog = HashMap::new();
        catalog.insert(
            format!("{provider_id}:{model_id}"),
            CatalogEntry {
                provider_id: provider_id.to_string(),
                model_id: model_id.to_string(),
                slug: Some(model_id.to_string()),
                routes: [(Protocol::OpenAiChat, route)].into_iter().collect(),
                ..CatalogEntry::default()
            },
        );
        gw.core.swap_snapshot(RouteSnapshot::assemble(
            HashMap::new(),
            HashMap::new(),
            catalog,
            ScrubLevel::Minimal,
            false,
            config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
        ));
    }

    fn sse_response(text: &str) -> ResponseTemplate {
        let body = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
             data: [DONE]\n\n"
        );
        ResponseTemplate::new(200)
            .insert_header("connection", "close")
            .set_body_raw(body, "text/event-stream")
    }

    #[test]
    fn debug_redacts_legacy_byok_api_key() {
        let spec = NativeChatRouteSpec::LegacyByok {
            base_url: "https://api.example.com/v1".into(),
            api_key: "sk-super-secret-value".into(),
            model: "gpt-4o".into(),
        };
        let rendered = format!("{spec:?}");
        assert!(!rendered.contains("sk-super-secret-value"));
        assert!(rendered.contains("<redacted>"));
    }

    #[tokio::test]
    async fn resolve_fails_closed_when_gateway_stopped_or_foreign_owned_with_zero_upstream() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream = MockServer::start().await;
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = hits.clone();
            Mock::given(wm_method("POST"))
                .respond_with(move |_: &wiremock::Request| {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    sse_response("never")
                })
                .mount(&upstream)
                .await;

            let tmp = tempfile::tempdir().unwrap();
            let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test".into());
            let refresher: TokenRefresher =
                Arc::new(|_| Box::pin(async { Ok("jwt-unused".to_string()) }));

            assert_eq!(
                resolve_native_gateway_client_with_state(
                    &gw,
                    NativeChatRouteSpec::Library {
                        provider_id: "p_ds".into(),
                        model: "deepseek-chat".into(),
                    },
                    None,
                    None,
                )
                .await
                .unwrap_err(),
                "gateway_unavailable"
            );
            assert_eq!(
                resolve_native_gateway_client_with_state(
                    &gw,
                    NativeChatRouteSpec::Builtin {
                        region: Region::Cn,
                        staging: false,
                        builtin_model: None,
                    },
                    Some(refresher.clone()),
                    None,
                )
                .await
                .unwrap_err(),
                "gateway_unavailable"
            );
            assert_eq!(
                resolve_native_gateway_client_with_state(
                    &gw,
                    NativeChatRouteSpec::LegacyByok {
                        base_url: format!("{}/v1", upstream.uri()),
                        api_key: "sk-test".into(),
                        model: "m1".into(),
                    },
                    None,
                    None,
                )
                .await
                .unwrap_err(),
                "gateway_unavailable"
            );

            // ForeignOwned 时返回 gateway_owner_blocked:<variant>。
            match config::claim_owner(tmp.path(), "com.kaya.other", 19737) {
                OwnerClaim::Acquired => {}
                other => panic!("unexpected claim: {other:?}"),
            }
            assert_eq!(
                resolve_native_gateway_client_with_state(
                    &gw,
                    NativeChatRouteSpec::LegacyByok {
                        base_url: format!("{}/v1", upstream.uri()),
                        api_key: "sk-test".into(),
                        model: "m1".into(),
                    },
                    None,
                    None,
                )
                .await
                .unwrap_err(),
                "gateway_owner_blocked:com.kaya.other"
            );
            assert_eq!(hits.load(Ordering::SeqCst), 0, "未启动/阻塞不得直连上游");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn library_byok_oauth_ollama_and_legacy_byok_forward_via_gateway_and_revoke_grants() {
        if isolate_live_gateway_test(
            "library_byok_oauth_ollama_and_legacy_byok_forward_via_gateway_and_revoke_grants",
        ) {
            return;
        }
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream = MockServer::start().await;
            Mock::given(wm_method("POST"))
                .and(wm_path("/v1/chat/completions"))
                .and(header("authorization", "Bearer sk-byok-real"))
                .respond_with(sse_response("byok-ok"))
                .mount(&upstream)
                .await;
            Mock::given(wm_method("POST"))
                .and(wm_path("/v1/chat/completions"))
                .and(header("authorization", "Bearer oauth-real"))
                .respond_with(sse_response("oauth-ok"))
                .mount(&upstream)
                .await;
            Mock::given(wm_method("POST"))
                .and(wm_path("/v1/chat/completions"))
                .respond_with(|req: &wiremock::Request| {
                    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    if body["model"] == "llama3.2" {
                        assert!(
                            req.headers.get("authorization").is_none(),
                            "本地免 key 路由不得带 Authorization"
                        );
                        sse_response("ollama-ok")
                    } else if body["model"] == "legacy-m" {
                        assert_eq!(
                            req.headers
                                .get("authorization")
                                .and_then(|v| v.to_str().ok()),
                            Some("Bearer sk-legacy-real")
                        );
                        sse_response("legacy-ok")
                    } else {
                        ResponseTemplate::new(400).insert_header("connection", "close")
                    }
                })
                .mount(&upstream)
                .await;

            let tmp = tempfile::tempdir().unwrap();
            config::save_config(
                tmp.path(),
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test".into());
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();

            // 1. Library API key
            seed_catalog_snapshot(
                &gw,
                "p_byok",
                "ds-v4",
                format!("{}/v1", upstream.uri()),
                Some("sk-byok-real".into()),
                false,
                None,
            );
            let resolved = resolve_native_gateway_client_with_state(
                &gw,
                NativeChatRouteSpec::Library {
                    provider_id: "p_byok".into(),
                    model: "ds-v4".into(),
                },
                None,
                Some("conv-1"),
            )
            .await
            .unwrap();
            assert_eq!(resolved.target.as_ref().unwrap().provider_id, "p_byok");
            let (_tx, rx) = tokio::sync::watch::channel(false);
            let mut stream = resolved
                .client
                .stream_chat(dummy_request("ds-v4"), rx.clone())
                .await
                .unwrap();
            let mut text = String::new();
            while let Some(ev) = stream.next().await {
                if let Ok(StreamEvent::TextDelta { delta, .. }) = ev {
                    text.push_str(&delta);
                }
            }
            assert_eq!(text, "byok-ok");
            drop(stream);
            assert!(!gw.core.revoke_consumer("nonexistent"), "sanity check");

            // 2. Library OAuth
            seed_catalog_snapshot(
                &gw,
                "p_oauth",
                "kimi-coding",
                format!("{}/v1", upstream.uri()),
                Some("oauth-real".into()),
                true,
                None,
            );
            let resolved_oauth = resolve_native_gateway_client_with_state(
                &gw,
                NativeChatRouteSpec::Library {
                    provider_id: "p_oauth".into(),
                    model: "kimi-coding".into(),
                },
                None,
                None,
            )
            .await
            .unwrap();
            let mut s_oauth = resolved_oauth
                .client
                .stream_chat(dummy_request("kimi-coding"), rx.clone())
                .await
                .unwrap();
            let mut oauth_text = String::new();
            while let Some(ev) = s_oauth.next().await {
                if let Ok(StreamEvent::TextDelta { delta, .. }) = ev {
                    oauth_text.push_str(&delta);
                }
            }
            assert_eq!(oauth_text, "oauth-ok");
            drop(s_oauth);

            // 3. Library local keyless Ollama (mocked via localhost upstream; is_local_base_url 为 true)
            seed_catalog_snapshot(
                &gw,
                "p_ollama",
                "llama3.2",
                format!("{}/v1", upstream.uri()),
                None,
                false,
                None,
            );
            let resolved_ollama = resolve_native_gateway_client_with_state(
                &gw,
                NativeChatRouteSpec::Library {
                    provider_id: "p_ollama".into(),
                    model: "llama3.2".into(),
                },
                None,
                None,
            )
            .await
            .unwrap();
            let mut s_ollama = resolved_ollama
                .client
                .stream_chat(dummy_request("llama3.2"), rx.clone())
                .await
                .unwrap();
            let mut ollama_text = String::new();
            while let Some(ev) = s_ollama.next().await {
                if let Ok(StreamEvent::TextDelta { delta, .. }) = ev {
                    ollama_text.push_str(&delta);
                }
            }
            assert_eq!(ollama_text, "ollama-ok");
            drop(s_ollama);

            // 4. LegacyByok
            let resolved_legacy = resolve_native_gateway_client_with_state(
                &gw,
                NativeChatRouteSpec::LegacyByok {
                    base_url: format!("{}/v1", upstream.uri()),
                    api_key: "sk-legacy-real".into(),
                    model: "legacy-m".into(),
                },
                None,
                None,
            )
            .await
            .unwrap();
            assert!(resolved_legacy.target.is_none());
            let mut s_legacy = resolved_legacy
                .client
                .stream_chat(dummy_request(""), rx)
                .await
                .unwrap();
            let mut legacy_text = String::new();
            while let Some(ev) = s_legacy.next().await {
                if let Ok(StreamEvent::TextDelta { delta, .. }) = ev {
                    legacy_text.push_str(&delta);
                }
            }
            assert_eq!(legacy_text, "legacy-ok");
            drop(s_legacy);

            gw.stop_live_listener_for_test().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn builtin_mode_default_and_explicit_model_forward_and_revoke_grant() {
        if isolate_live_gateway_test(
            "builtin_mode_default_and_explicit_model_forward_and_revoke_grant",
        ) {
            return;
        }
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream = MockServer::start().await;
            let seen_models = Arc::new(parking_lot::Mutex::new(Vec::<Option<String>>::new()));
            let seen_c = seen_models.clone();
            Mock::given(wm_method("POST"))
                .and(wm_path("/chat"))
                .and(header("authorization", "Bearer jwt-test-1"))
                .respond_with(move |req: &wiremock::Request| {
                    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    seen_c.lock().push(
                        body.get("model")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                    );
                    sse_response("builtin-ok")
                })
                .mount(&upstream)
                .await;

            let tmp = tempfile::tempdir().unwrap();
            config::save_config(
                tmp.path(),
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test".into());
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();

            let refresher: TokenRefresher =
                Arc::new(|_| Box::pin(async { Ok("jwt-test-1".to_string()) }));

            // 直接构造 Builtin 客户端指向 mock users_base（避免真实域名外发）。
            let handle = NativeGatewayHandle::from_state(&gw);
            let token_key_default = Arc::new(parking_lot::Mutex::new(None));
            let client_default = GatewayBackedChatClient {
                handle: handle.clone(),
                model_history_key: String::new(),
                mode: GatewayRouteMode::Builtin {
                    users_base: upstream.uri(),
                    builtin_model: None,
                    refresher: synthetic_builtin_refresher(refresher.clone()),
                },
                conversation_id: None,
                consumer_kind: ConsumerKind::NativeKayaChat,
                send_checks: GatewaySendChecks::default(),
                last_token_key: token_key_default.clone(),
            };
            let (_tx, rx) = tokio::sync::watch::channel(false);
            let mut s1 = client_default
                .stream_chat(dummy_request("ignored-by-default"), rx.clone())
                .await
                .unwrap();
            while let Some(ev) = s1.next().await {
                let _ = ev;
            }
            let key1 = token_key_default.lock().clone().unwrap();
            // 流仍存活时 grant 在台账中，drop 后立即被撤销。
            drop(s1);
            assert!(
                !gw.core.revoke_consumer(&key1),
                "流释放后 Builtin grant 必须已被自动撤销"
            );

            // 显式模型
            let token_key_explicit = Arc::new(parking_lot::Mutex::new(None));
            let client_explicit = GatewayBackedChatClient {
                handle,
                model_history_key: String::new(),
                mode: GatewayRouteMode::Builtin {
                    users_base: upstream.uri(),
                    builtin_model: Some("deepseek-v4-flash".into()),
                    refresher: synthetic_builtin_refresher(refresher),
                },
                conversation_id: None,
                consumer_kind: ConsumerKind::NativeKayaChat,
                send_checks: GatewaySendChecks::default(),
                last_token_key: token_key_explicit.clone(),
            };
            let mut s2 = client_explicit
                .stream_chat(dummy_request(""), rx)
                .await
                .unwrap();
            while let Some(ev) = s2.next().await {
                let _ = ev;
            }
            let key2 = token_key_explicit.lock().clone().unwrap();
            drop(s2);
            assert!(!gw.core.revoke_consumer(&key2));

            let recorded = seen_models.lock().clone();
            assert_eq!(recorded, vec![None, Some("deepseek-v4-flash".to_string())]);

            gw.stop_live_listener_for_test().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn mid_stream_stop_gateway_or_chatgpt_provider_fails_closed_zero_upstream() {
        if isolate_live_gateway_test(
            "mid_stream_stop_gateway_or_chatgpt_provider_fails_closed_zero_upstream",
        ) {
            return;
        }
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream = MockServer::start().await;
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = hits.clone();
            Mock::given(wm_method("POST"))
                .respond_with(move |_: &wiremock::Request| {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    sse_response("hop-1")
                })
                .mount(&upstream)
                .await;

            let tmp = tempfile::tempdir().unwrap();
            config::save_config(
                tmp.path(),
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test".into());
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();

            // ChatgptResponses provider 在 Library 与 LegacyByok 均拒绝且零上游。
            seed_catalog_snapshot(
                &gw,
                "p_cgpt",
                "gpt-5",
                "https://chatgpt.com/backend-api/codex".into(),
                Some("tok".into()),
                true,
                Some(UpstreamFlavor::ChatgptResponses),
            );
            assert_eq!(
                resolve_native_gateway_client_with_state(
                    &gw,
                    NativeChatRouteSpec::Library {
                        provider_id: "p_cgpt".into(),
                        model: "gpt-5".into(),
                    },
                    None,
                    None,
                )
                .await
                .unwrap_err(),
                "chatgpt_subscription_unqualified"
            );
            assert_eq!(
                resolve_native_gateway_client_with_state(
                    &gw,
                    NativeChatRouteSpec::LegacyByok {
                        base_url: "https://chatgpt.com/backend-api/codex".into(),
                        api_key: "tok".into(),
                        model: "gpt-5".into(),
                    },
                    None,
                    None,
                )
                .await
                .unwrap_err(),
                "chatgpt_subscription_unqualified"
            );

            // 解析有效的 Library client，先跑一跳成功，再停网关，下一跳必须立即 fail-closed。
            seed_catalog_snapshot(
                &gw,
                "p_ds",
                "ds-v4",
                format!("{}/v1", upstream.uri()),
                Some("sk-ds".into()),
                false,
                None,
            );
            let resolved = resolve_native_gateway_client_with_state(
                &gw,
                NativeChatRouteSpec::Library {
                    provider_id: "p_ds".into(),
                    model: "ds-v4".into(),
                },
                None,
                None,
            )
            .await
            .unwrap();
            let (_tx, rx) = tokio::sync::watch::channel(false);
            let mut s1 = resolved
                .client
                .stream_chat(dummy_request("ds-v4"), rx.clone())
                .await
                .unwrap();
            while let Some(ev) = s1.next().await {
                let _ = ev;
            }
            drop(s1);
            assert_eq!(hits.load(Ordering::SeqCst), 1);

            // 中途停掉网关。
            gw.stop_live_listener_for_test().await;
            let err = match resolved
                .client
                .stream_chat(dummy_request("ds-v4"), rx)
                .await
            {
                Ok(_) => panic!("停网关后下一跳必须 fail-closed"),
                Err(e) => e,
            };
            assert!(
                matches!(err, LlmError::Api(ref msg) if msg == "gateway_unavailable"),
                "unexpected err: {err:?}"
            );
            assert_eq!(hits.load(Ordering::SeqCst), 1, "停网关后不得直连上游");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn grant_is_immediately_revoked_when_stream_drops_or_errors() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream = MockServer::start().await;
            Mock::given(wm_method("POST"))
                .and(wm_path("/v1/chat/completions"))
                .respond_with(sse_response("ok"))
                .mount(&upstream)
                .await;

            let tmp = tempfile::tempdir().unwrap();
            config::save_config(
                tmp.path(),
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test".into());
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();

            seed_catalog_snapshot(
                &gw,
                "p_ds",
                "ds-v4",
                format!("{}/v1", upstream.uri()),
                Some("sk-ds".into()),
                false,
                None,
            );
            let token_key_slot = Arc::new(parking_lot::Mutex::new(None));
            let client = GatewayBackedChatClient {
                handle: NativeGatewayHandle::from_state(&gw),
                model_history_key: String::new(),
                mode: GatewayRouteMode::Library(ChatTarget {
                    provider_id: "p_ds".into(),
                    model: "ds-v4".into(),
                    base_url: format!("{}/v1", upstream.uri()),
                }),
                conversation_id: None,
                consumer_kind: ConsumerKind::NativeKayaChat,
                send_checks: GatewaySendChecks::default(),
                last_token_key: token_key_slot.clone(),
            };
            let (_tx, rx) = tokio::sync::watch::channel(false);
            let stream = client
                .stream_chat(dummy_request("ds-v4"), rx.clone())
                .await
                .unwrap();
            let key = token_key_slot.lock().clone().unwrap();
            // 不消费完直接 drop（模拟中止/丢弃），grant 仍必须立刻撤销。
            drop(stream);
            assert!(
                !gw.core.revoke_consumer(&key),
                "drop 未消费流后 grant 必须已自动撤销"
            );

            // 若快照在下一跳前被清空/换代，下一跳立即 fail-closed 返回 gateway_route_revoked。
            gw.core.swap_snapshot(RouteSnapshot::default());
            let err = match client.stream_chat(dummy_request("ds-v4"), rx).await {
                Ok(_) => panic!("路由摘除后必须 fail-closed"),
                Err(e) => e,
            };
            assert!(
                matches!(err, LlmError::Api(ref msg) if msg == "gateway_route_revoked"),
                "unexpected err: {err:?}"
            );

            gw.stop_live_listener_for_test().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn deferred_builtin_preflight_fails_closed_when_gateway_off_and_skips_refresher_until_stream_chat(
    ) {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        tokio::time::timeout(Duration::from_secs(15), async {
            let tmp = tempfile::tempdir().unwrap();
            config::save_config(
                tmp.path(),
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();

            // 1. resolve_native_gateway_client_with_state：网关未启动时 fail-closed 且不调用 refresher。
            let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test".into());
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_c = calls.clone();
            let refresher: TokenRefresher = Arc::new(move |_| {
                calls_c.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok("jwt-unused".to_string()) })
            });
            assert_eq!(
                resolve_native_gateway_client_with_state(
                    &gw,
                    NativeChatRouteSpec::Builtin {
                        region: Region::Cn,
                        staging: false,
                        builtin_model: Some("deepseek-v4-flash".into()),
                    },
                    Some(refresher.clone()),
                    Some("conv-deferred"),
                )
                .await
                .unwrap_err(),
                "gateway_unavailable"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 0);

            // 2. 启动网关后构造 Builtin 客户端：预检完成时仍不提前触发 refresher。
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            let _endpoint = gw.start_live_listener_for_test().await.unwrap();
            let resolved = resolve_native_gateway_client_with_state(
                &gw,
                NativeChatRouteSpec::Builtin {
                    region: Region::Cn,
                    staging: false,
                    builtin_model: Some("deepseek-v4-flash".into()),
                },
                Some(refresher),
                Some("conv-deferred"),
            )
            .await
            .expect("gateway on must build builtin client");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "deferred builtin preflight must not invoke refresher before stream_chat"
            );
            drop(resolved);

            gw.stop_live_listener_for_test().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn resolve_library_route_recovery_surfaces_sentinel_on_model_unsupported_catalog_skip() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let tmp = tempfile::tempdir().unwrap();
        config::save_config(
            tmp.path(),
            &GatewayConfig {
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.rec1".into());
        let _endpoint = gw.start_live_listener_for_test().await.unwrap();

        let push_calls = Arc::new(AtomicUsize::new(0));
        let check_calls = Arc::new(AtomicUsize::new(0));
        let err = resolve_library_route_with_recovery(
            &gw,
            &ChatTarget {
                provider_id: "p_skip".into(),
                model: "m_skip".into(),
                base_url: "https://api.example.com/v1".into(),
            },
            || {
                let push_calls = push_calls.clone();
                async move {
                    push_calls.fetch_add(1, Ordering::SeqCst);
                    // 模拟 catalog_key_skipped：push 本身返回 Ok，但目标模型未入目录。
                    Ok(())
                }
            },
            || {
                let check_calls = check_calls.clone();
                async move {
                    check_calls.fetch_add(1, Ordering::SeqCst);
                    Err("oauth_expired".to_string())
                }
            },
        )
        .await
        .expect_err("model_unsupported 必须触发诊断并暴露精确哨兵");
        assert_eq!(err, "oauth_expired");
        assert_eq!(push_calls.load(Ordering::SeqCst), 1);
        assert_eq!(check_calls.load(Ordering::SeqCst), 1);

        gw.stop_live_listener_for_test().await;
    }

    #[tokio::test]
    async fn resolve_library_route_recovery_runs_second_push_after_check_ok_and_recovers() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let tmp = tempfile::tempdir().unwrap();
        config::save_config(
            tmp.path(),
            &GatewayConfig {
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.rec2".into());
        let _endpoint = gw.start_live_listener_for_test().await.unwrap();

        let push_calls = Arc::new(AtomicUsize::new(0));
        let check_calls = Arc::new(AtomicUsize::new(0));
        let route = resolve_library_route_with_recovery(
            &gw,
            &ChatTarget {
                provider_id: "p_oauth".into(),
                model: "m_oauth".into(),
                base_url: "https://api.example.com/v1".into(),
            },
            || {
                let push_calls = push_calls.clone();
                let gw = &gw;
                async move {
                    let n = push_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        // 首次推送被并发代际作废（SNAPSHOT_DISCARDED）。
                        return Err(crate::gateway_tauri::SNAPSHOT_DISCARDED.to_string());
                    }
                    // 第二次推送（check_provider_chat 刷新 OAuth 后）写入有效路由。
                    seed_catalog_snapshot(
                        gw,
                        "p_oauth",
                        "m_oauth",
                        "https://api.example.com/v1".into(),
                        Some("oat-refreshed".into()),
                        true,
                        None,
                    );
                    Ok(())
                }
            },
            || {
                let check_calls = check_calls.clone();
                async move {
                    check_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .expect("check Ok 后二次推送应成功恢复路由");
        assert_eq!(route.provider_id, "p_oauth");
        assert_eq!(route.model, "m_oauth");
        assert_eq!(push_calls.load(Ordering::SeqCst), 2);
        assert_eq!(check_calls.load(Ordering::SeqCst), 1);

        gw.stop_live_listener_for_test().await;
    }

    #[tokio::test]
    async fn resolve_library_route_recovery_propagates_non_discarded_push_error() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let tmp = tempfile::tempdir().unwrap();
        config::save_config(
            tmp.path(),
            &GatewayConfig {
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.rec3".into());
        let _endpoint = gw.start_live_listener_for_test().await.unwrap();

        let push_calls = Arc::new(AtomicUsize::new(0));
        let err = resolve_library_route_with_recovery(
            &gw,
            &ChatTarget {
                provider_id: "p_err".into(),
                model: "m_err".into(),
                base_url: "https://api.example.com/v1".into(),
            },
            || {
                let push_calls = push_calls.clone();
                async move {
                    let n = push_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        Err("snapshot_push_io_failed".to_string())
                    } else {
                        Err(crate::gateway_tauri::SNAPSHOT_DISCARDED.to_string())
                    }
                }
            },
            || async { Ok(()) },
        )
        .await
        .expect_err("非丢弃快照推送错误在复检仍失败时不得被吞掉");
        assert_eq!(err, "snapshot_push_io_failed");
        assert_eq!(push_calls.load(Ordering::SeqCst), 2);

        gw.stop_live_listener_for_test().await;
    }

    #[test]
    fn ensure_gateway_ready_with_recovery_starts_stopped_listener_and_preserves_owner_blocked() {
        use crate::auth_state::{EntitlementSnapshot, Plan, Status};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home_guard = crate::app_log_tauri::HomeGuard::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        rt.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            config::save_config(
                tmp.path(),
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let app = tauri::test::mock_app();
            let auth_state = AuthState::new(false);
            *auth_state.snapshot.write().await = Some(EntitlementSnapshot {
                user_id: "usr_native_recover".into(),
                provider: "wechat".into(),
                nickname: None,
                email: None,
                plan: Plan::Monthly,
                status: Status::Active,
                has_access: true,
                trial_started_at: None,
                trial_expires_at: None,
                subscription_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(30)),
                verified_at: chrono::Utc::now(),
            });
            app.manage(auth_state);
            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.native_recovery".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            assert!(gw.live_endpoint().is_none());
            app.manage(gw);

            // 1. 抽象辅助函数在监听停止时拉起成功并返回端点。
            let ep1 = ensure_gateway_ready_with_recovery(|| {
                crate::gateway_tauri::ensure_app_gateway_running(app.handle())
            })
            .await
            .expect("ensure_gateway_ready_with_recovery must start stopped listener");
            assert!(ep1.port() > 0);
            let gw_state = app.state::<GatewayTauriState>();
            assert_eq!(gw_state.live_endpoint(), Some(ep1));

            // 2. resolve_native_gateway_client_opts（经过 resolve_native_gateway_client_opts_inner）在停机时按需自愈。
            gw_state.stop_live_listener_for_test().await;
            assert!(gw_state.live_endpoint().is_none());
            let principal = Arc::new(
                ChatPrincipal::capture(&app.state::<AuthState>(), true)
                    .await
                    .unwrap(),
            );
            let (_tx, rx) = tokio::sync::watch::channel(false);
            let resolved = resolve_native_gateway_client_opts(
                app.handle(),
                NativeChatRouteSpec::Builtin {
                    region: Region::Cn,
                    staging: false,
                    builtin_model: Some("kimi-k2".into()),
                },
                Some("conv_native_recover"),
                principal,
                rx,
            )
            .await
            .expect("resolve_native_gateway_client_opts must recover stopped listener");
            drop(resolved);
            assert!(gw_state.live_endpoint().is_some());

            // 3. gateway_owner_blocked:<variant> 原样返回，且真实 ForeignOwned 下不启动监听。
            let blocked = ensure_gateway_ready_with_recovery(|| async {
                Err("gateway_owner_blocked:kaya-cli".to_string())
            })
            .await
            .expect_err("owner blocked must propagate verbatim");
            assert_eq!(blocked, "gateway_owner_blocked:kaya-cli");

            gw_state.stop_live_listener_for_test().await;
            match config::claim_owner(tmp.path(), "com.kaya.other", 19741) {
                OwnerClaim::Acquired => {}
                other => panic!("unexpected owner claim: {other:?}"),
            }
            let app_blocked = ensure_gateway_ready_with_app(app.handle())
                .await
                .expect_err("foreign owner must fail closed");
            assert_eq!(app_blocked, "gateway_owner_blocked:com.kaya.other");
            assert!(gw_state.live_endpoint().is_none());

            // 4. 非阻塞启动错误记 app_log 后归口为 gateway_unavailable。
            let mapped =
                ensure_gateway_ready_with_recovery(|| async { Err("gateway_exiting".to_string()) })
                    .await
                    .expect_err("non-blocked recovery failure must map to gateway_unavailable");
            assert_eq!(mapped, "gateway_unavailable");

            let log_dir = kaya_core::app_log::io::app_log_dir();
            let mut logged_event = false;
            if log_dir.exists() {
                for entry in std::fs::read_dir(&log_dir).unwrap() {
                    let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
                    if text.contains("gateway_on_demand_start_failed")
                        && text.contains("gateway_exiting")
                    {
                        logged_event = true;
                        break;
                    }
                }
            }
            assert!(
                logged_event,
                "non-blocked start failure must log gateway_on_demand_start_failed"
            );
        });
    }

    #[test]
    fn reused_im_client_recovers_stopped_listener_and_fails_closed_on_owner_conflict() {
        if isolate_live_gateway_test(
            "reused_im_client_recovers_stopped_listener_and_fails_closed_on_owner_conflict",
        ) {
            return;
        }
        use crate::auth_state::{EntitlementSnapshot, Plan, Status};
        use std::sync::atomic::AtomicBool;

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home_guard = crate::app_log_tauri::HomeGuard::new();
        let temp_home = PathBuf::from(std::env::var("HOME").unwrap());
        assert!(crate::model_library::store_path()
            .unwrap()
            .starts_with(&temp_home));
        assert_eq!(crate::model_library::agent_base_home().unwrap(), temp_home);
        assert!(kaya_core::app_log::io::app_log_dir().starts_with(&temp_home));
        assert!(!crate::model_library::store_path().unwrap().exists());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        rt.block_on(async {
            let gw_home = temp_home.join("gw");
            std::fs::create_dir_all(&gw_home).unwrap();
            config::save_config(
                &gw_home,
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let app = tauri::test::mock_app();
            app.manage(AuthState::new(false));
            app.manage(GatewayTauriState::new(
                gw_home.clone(),
                "com.kaya.test.im-recovery".into(),
            ));
            let auth = app.state::<AuthState>();
            auth.replace_snapshot(Some(EntitlementSnapshot {
                user_id: "fixture-im".into(),
                provider: "wechat".into(),
                nickname: None,
                email: None,
                plan: Plan::Trial,
                status: Status::Expired,
                has_access: false,
                trial_started_at: None,
                trial_expires_at: None,
                subscription_expires_at: None,
                verified_at: chrono::Utc::now(),
            }))
            .await;
            let gateway = app.state::<GatewayTauriState>();
            gateway.core.set_app_log(false);
            gateway.core.set_audit(false);
            gateway.core.set_usage(false);
            gateway.core.set_privacy(false);
            gateway.start_live_listener_for_test().await.unwrap();

            let upstream = MockServer::start().await;
            Mock::given(wm_path("/v1/chat/completions"))
                .respond_with(sse_response("im-recovered"))
                .mount(&upstream)
                .await;

            let instance_live = Arc::new(AtomicBool::new(true));
            let instance_gate: SendGate = {
                let instance_live = instance_live.clone();
                Arc::new(move |send| {
                    if instance_live.load(Ordering::SeqCst) {
                        send();
                        true
                    } else {
                        false
                    }
                })
            };
            let principal = Arc::new(ChatPrincipal::capture(&auth, false).await.unwrap());
            let client = resolve_native_im_gateway_client(
                app.handle(),
                NativeChatRouteSpec::LegacyByok {
                    base_url: format!("{}/v1", upstream.uri()),
                    api_key: "fixture-key".into(),
                    model: "fixture".into(),
                },
                kaya_core::channels::ChannelKind::Feishu,
                principal.clone(),
                instance_gate,
            )
            .await
            .unwrap()
            .client;
            let (_abort, rx) = tokio::sync::watch::channel(false);

            let mut stream = client
                .stream_chat(dummy_request("fixture"), rx.clone())
                .await
                .unwrap();
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
            assert_eq!(upstream.received_requests().await.unwrap().len(), 1);

            // 同一个缓存 IM 客户端：停监听后下一次发送走统一恢复并重新成功。
            gateway.stop_live_listener_for_test().await;
            assert!(gateway.live_endpoint().is_none());
            let mut stream = client
                .stream_chat(dummy_request("fixture"), rx.clone())
                .await
                .expect("cached IM client must recover a stopped listener on next send");
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
            assert!(gateway.live_endpoint().is_some());
            assert_eq!(upstream.received_requests().await.unwrap().len(), 2);
            assert!(!crate::model_library::store_path().unwrap().exists());

            // 渠道实例已撤销：在恢复之前拒绝，不被恢复回调放行。
            gateway.stop_live_listener_for_test().await;
            instance_live.store(false, Ordering::SeqCst);
            let revoked = expect_llm_error(
                client
                    .stream_chat(dummy_request("fixture"), rx.clone())
                    .await,
                "revoked IM instance must fail closed",
            );
            assert!(
                matches!(revoked, LlmError::Api(ref m) if m == "gateway_chat_authorization_changed"),
                "unexpected error: {revoked:?}"
            );
            assert!(gateway.live_endpoint().is_none());
            assert_eq!(upstream.received_requests().await.unwrap().len(), 2);

            // 恢复失败：owner 被其他实例占用时透传 blocked，保持零直连。
            instance_live.store(true, Ordering::SeqCst);
            match config::claim_owner(&gw_home, "com.kaya.other", 19741) {
                OwnerClaim::Acquired => {}
                other => panic!("unexpected owner claim: {other:?}"),
            }
            let blocked = expect_llm_error(
                client
                    .stream_chat(dummy_request("fixture"), rx.clone())
                    .await,
                "foreign owner must fail closed",
            );
            assert!(
                matches!(blocked, LlmError::Api(ref m) if m == "gateway_owner_blocked:com.kaya.other"),
                "unexpected error: {blocked:?}"
            );
            assert!(gateway.live_endpoint().is_none());
            assert_eq!(upstream.received_requests().await.unwrap().len(), 2);

            // 退出状态与账号身份仍在恢复入口前校验，且诊断日志只落入临时 HOME。
            config::release_owner(&gw_home, "com.kaya.other").unwrap();
            let _ = gateway.mark_exiting_for_test();
            let exiting = expect_llm_error(
                client
                    .stream_chat(dummy_request("fixture"), rx.clone())
                    .await,
                "exiting gateway must fail closed",
            );
            assert!(
                matches!(exiting, LlmError::Api(ref m) if m == "gateway_unavailable"),
                "unexpected error: {exiting:?}"
            );
            assert_eq!(upstream.received_requests().await.unwrap().len(), 2);
            assert!(kaya_core::app_log::io::app_log_dir().starts_with(&temp_home));

            auth.replace_snapshot(None).await;
            let changed = expect_llm_error(
                client.stream_chat(dummy_request("fixture"), rx).await,
                "account change must fail closed",
            );
            assert!(
                matches!(changed, LlmError::Api(ref m) if m == "gateway_chat_authorization_changed"),
                "unexpected error: {changed:?}"
            );
            assert_eq!(upstream.received_requests().await.unwrap().len(), 2);
        });
    }

    #[test]
    fn reused_builtin_im_client_checks_paid_principal_before_and_after_recovery() {
        if isolate_live_gateway_test(
            "reused_builtin_im_client_checks_paid_principal_before_and_after_recovery",
        ) {
            return;
        }
        use crate::auth_state::{EntitlementSnapshot, Plan, Status};
        use std::sync::atomic::AtomicBool;

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home_guard = crate::app_log_tauri::HomeGuard::new();
        let temp_home = PathBuf::from(std::env::var("HOME").unwrap());
        assert!(crate::model_library::store_path()
            .unwrap()
            .starts_with(&temp_home));
        assert_eq!(crate::model_library::agent_base_home().unwrap(), temp_home);
        assert!(kaya_core::app_log::io::app_log_dir().starts_with(&temp_home));
        assert!(!crate::model_library::store_path().unwrap().exists());

        let paid_snapshot = |user_id: &str| EntitlementSnapshot {
            user_id: user_id.into(),
            provider: "wechat".into(),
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
        let expired_snapshot = |user_id: &str| EntitlementSnapshot {
            user_id: user_id.into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: Plan::Monthly,
            status: Status::Expired,
            has_access: false,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: Some(chrono::Utc::now() - chrono::Duration::days(1)),
            verified_at: chrono::Utc::now(),
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        rt.block_on(async {
            let gw_home = temp_home.join("gw-builtin");
            std::fs::create_dir_all(&gw_home).unwrap();
            config::save_config(
                &gw_home,
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let app = tauri::test::mock_app();
            app.manage(AuthState::new(false));
            app.manage(GatewayTauriState::new(
                gw_home,
                "com.kaya.test.builtin-im-recovery".into(),
            ));
            let auth = app.state::<AuthState>();
            auth.replace_snapshot(Some(paid_snapshot("usr_im_a"))).await;
            *auth.chat_token_cache.lock() = Some((
                std::time::Instant::now(),
                "jwt-builtin-im-a".into(),
                Region::Cn,
                false,
            ));
            let gateway = app.state::<GatewayTauriState>();
            gateway.core.set_app_log(false);
            gateway.core.set_audit(false);
            gateway.core.set_usage(false);
            gateway.core.set_privacy(false);
            gateway.start_live_listener_for_test().await.unwrap();

            let instance_live = Arc::new(AtomicBool::new(true));
            let instance_gate: SendGate = {
                let instance_live = instance_live.clone();
                Arc::new(move |send| {
                    if instance_live.load(Ordering::SeqCst) {
                        send();
                        true
                    } else {
                        false
                    }
                })
            };

            // 1. 真实生产入口 resolve_native_im_gateway_client（Builtin）：
            //    订阅失权或切换账号后，必须在拉起停机网关之前拒绝（零恢复副作用）。
            let principal_a = Arc::new(ChatPrincipal::capture(&auth, true).await.unwrap());
            let prod_client = resolve_native_im_gateway_client(
                app.handle(),
                NativeChatRouteSpec::Builtin {
                    region: Region::Cn,
                    staging: false,
                    builtin_model: Some("kimi-k2".into()),
                },
                kaya_core::channels::ChannelKind::Feishu,
                principal_a,
                instance_gate.clone(),
            )
            .await
            .unwrap()
            .client;
            let (_abort, rx) = tokio::sync::watch::channel(false);

            gateway.stop_live_listener_for_test().await;
            assert!(gateway.live_endpoint().is_none());
            *auth.snapshot.write().await = Some(expired_snapshot("usr_im_a"));
            let expired_err = expect_llm_error(
                prod_client.stream_chat(dummy_request(""), rx.clone()).await,
                "expired paid subscription must fail closed before gateway recovery",
            );
            assert!(
                matches!(
                    expired_err,
                    LlmError::Api(ref m) if m == "entitlement: builtin chat authorization changed"
                ),
                "unexpected error: {expired_err:?}"
            );
            assert!(
                gateway.live_endpoint().is_none(),
                "expired builtin IM client must not start stopped gateway listener"
            );

            auth.replace_snapshot(Some(paid_snapshot("usr_im_b"))).await;
            *auth.chat_token_cache.lock() = Some((
                std::time::Instant::now(),
                "jwt-builtin-im-b".into(),
                Region::Cn,
                false,
            ));
            let switched_err = expect_llm_error(
                prod_client.stream_chat(dummy_request(""), rx.clone()).await,
                "switched paid account must fail closed before gateway recovery",
            );
            assert!(
                matches!(
                    switched_err,
                    LlmError::Api(ref m) if m == "entitlement: builtin chat authorization changed"
                ),
                "unexpected error: {switched_err:?}"
            );
            assert!(
                gateway.live_endpoint().is_none(),
                "switched-account builtin IM client must not start stopped gateway listener"
            );

            // 2. 同构生产 Builtin 授权门 + 本地 MockServer + 可控延迟恢复：
            //    覆盖正常恢复转发，以及恢复等待期间失权 / 切号 / 渠道撤销的后置复核。
            let upstream = MockServer::start().await;
            Mock::given(wm_method("POST"))
                .and(wm_path("/chat"))
                .and(header("authorization", "Bearer jwt-builtin-im-a2"))
                .respond_with(sse_response("builtin-im-recovered"))
                .mount(&upstream)
                .await;

            auth.replace_snapshot(Some(paid_snapshot("usr_im_a"))).await;
            *auth.chat_token_cache.lock() = Some((
                std::time::Instant::now(),
                "jwt-builtin-im-a2".into(),
                Region::Cn,
                false,
            ));
            gateway.start_live_listener_for_test().await.unwrap();
            let principal_a2 = Arc::new(ChatPrincipal::capture(&auth, true).await.unwrap());
            let (base_refresher, authorization) = bind_builtin_chat_for_principal(
                app.handle(),
                principal_a2,
                ConsumerKind::NativeIm(kaya_core::channels::ChannelKind::Feishu),
                Some(instance_gate.clone()),
            );
            let refresher_calls = Arc::new(AtomicUsize::new(0));
            let refresher: BuiltinTokenRefresher = {
                let refresher_calls = refresher_calls.clone();
                Arc::new(move |force, gate| {
                    refresher_calls.fetch_add(1, Ordering::SeqCst);
                    base_refresher(force, gate)
                })
            };

            let hold_recovery = Arc::new(AtomicBool::new(false));
            let recovery_entered = Arc::new(tokio::sync::Notify::new());
            let recovery_release = Arc::new(tokio::sync::Notify::new());
            let recovery_calls = Arc::new(AtomicUsize::new(0));
            let recovery: NativeGatewayRecovery = {
                let app_handle = app.handle().clone();
                let hold_recovery = hold_recovery.clone();
                let recovery_entered = recovery_entered.clone();
                let recovery_release = recovery_release.clone();
                let recovery_calls = recovery_calls.clone();
                Arc::new(move || {
                    let app_handle = app_handle.clone();
                    let hold_recovery = hold_recovery.clone();
                    let recovery_entered = recovery_entered.clone();
                    let recovery_release = recovery_release.clone();
                    recovery_calls.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move {
                        if hold_recovery.load(Ordering::SeqCst) {
                            recovery_entered.notify_one();
                            recovery_release.notified().await;
                        }
                        ensure_gateway_ready_with_app(&app_handle).await
                    })
                })
            };

            let last_token_key = Arc::new(parking_lot::Mutex::new(None));
            let builtin_client = GatewayBackedChatClient {
                handle: NativeGatewayHandle::from_state_with_recovery(&gateway, Some(recovery)),
                model_history_key: String::new(),
                mode: GatewayRouteMode::Builtin {
                    users_base: upstream.uri(),
                    builtin_model: Some("kimi-k2".into()),
                    refresher,
                },
                conversation_id: None,
                consumer_kind: ConsumerKind::NativeIm(kaya_core::channels::ChannelKind::Feishu),
                send_checks: GatewaySendChecks {
                    gate: Some(Arc::new(NativeChatSendGate {
                        handoff_project: None,
                        authority: Some(instance_gate.clone()),
                        session: Arc::new(|| Ok(())),
                        prepare_route: None,
                        builtin: Some(authorization),
                    })),
                    ..Default::default()
                },
                last_token_key: last_token_key.clone(),
            };

            // (a) 停监听后正常恢复并通过本机网关命中 POST /chat。
            gateway.stop_live_listener_for_test().await;
            assert!(gateway.live_endpoint().is_none());
            let mut stream = builtin_client
                .stream_chat(dummy_request(""), rx.clone())
                .await
                .expect("paid builtin IM client must recover stopped listener");
            while let Some(ev) = stream.next().await {
                ev.unwrap();
            }
            drop(stream);
            assert!(gateway.live_endpoint().is_some());
            assert_eq!(recovery_calls.load(Ordering::SeqCst), 1);
            assert_eq!(refresher_calls.load(Ordering::SeqCst), 1);
            assert_eq!(upstream.received_requests().await.unwrap().len(), 1);

            // (b) 恢复等待期间原账号订阅失权：恢复返回后在取票与安装 grant 前立即拒绝。
            gateway.stop_live_listener_for_test().await;
            *last_token_key.lock() = None;
            hold_recovery.store(true, Ordering::SeqCst);
            let (mid_expire_res, ()) = tokio::join!(
                builtin_client.stream_chat(dummy_request(""), rx.clone()),
                async {
                    recovery_entered.notified().await;
                    *auth.snapshot.write().await = Some(expired_snapshot("usr_im_a"));
                    hold_recovery.store(false, Ordering::SeqCst);
                    recovery_release.notify_one();
                }
            );
            let mid_expire_err = expect_llm_error(
                mid_expire_res,
                "entitlement loss during gateway recovery must fail closed",
            );
            assert!(
                matches!(
                    mid_expire_err,
                    LlmError::Api(ref m) if m == "entitlement: builtin chat authorization changed"
                ),
                "unexpected error: {mid_expire_err:?}"
            );
            assert_eq!(recovery_calls.load(Ordering::SeqCst), 2);
            assert_eq!(
                refresher_calls.load(Ordering::SeqCst),
                1,
                "post-recovery principal check must reject before token refresher"
            );
            assert!(last_token_key.lock().is_none());
            assert_eq!(upstream.received_requests().await.unwrap().len(), 1);

            // (c) 恢复等待期间切换到另一付费账号：恢复返回后同样在取票与安装 grant 前拒绝。
            *auth.snapshot.write().await = Some(paid_snapshot("usr_im_a"));
            gateway.stop_live_listener_for_test().await;
            hold_recovery.store(true, Ordering::SeqCst);
            let (mid_switch_res, ()) = tokio::join!(
                builtin_client.stream_chat(dummy_request(""), rx.clone()),
                async {
                    recovery_entered.notified().await;
                    *auth.snapshot.write().await = Some(paid_snapshot("usr_im_b"));
                    hold_recovery.store(false, Ordering::SeqCst);
                    recovery_release.notify_one();
                }
            );
            let mid_switch_err = expect_llm_error(
                mid_switch_res,
                "account switch during gateway recovery must fail closed",
            );
            assert!(
                matches!(
                    mid_switch_err,
                    LlmError::Api(ref m) if m == "entitlement: builtin chat authorization changed"
                ),
                "unexpected error: {mid_switch_err:?}"
            );
            assert_eq!(recovery_calls.load(Ordering::SeqCst), 3);
            assert_eq!(refresher_calls.load(Ordering::SeqCst), 1);
            assert!(last_token_key.lock().is_none());
            assert_eq!(upstream.received_requests().await.unwrap().len(), 1);

            // (d) 恢复等待期间渠道实例撤销：恢复返回后在取票与安装 grant 前按实例撤销拒绝。
            *auth.snapshot.write().await = Some(paid_snapshot("usr_im_a"));
            gateway.stop_live_listener_for_test().await;
            hold_recovery.store(true, Ordering::SeqCst);
            let (mid_revoke_res, ()) =
                tokio::join!(builtin_client.stream_chat(dummy_request(""), rx), async {
                    recovery_entered.notified().await;
                    instance_live.store(false, Ordering::SeqCst);
                    hold_recovery.store(false, Ordering::SeqCst);
                    recovery_release.notify_one();
                });
            let mid_revoke_err = expect_llm_error(
                mid_revoke_res,
                "IM instance revocation during gateway recovery must fail closed",
            );
            assert!(
                matches!(
                    mid_revoke_err,
                    LlmError::Api(ref m) if m == "gateway_chat_authorization_changed"
                ),
                "unexpected error: {mid_revoke_err:?}"
            );
            assert_eq!(recovery_calls.load(Ordering::SeqCst), 4);
            assert_eq!(refresher_calls.load(Ordering::SeqCst), 1);
            assert!(last_token_key.lock().is_none());
            assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
            assert!(!crate::model_library::store_path().unwrap().exists());

            gateway.stop_live_listener_for_test().await;
        });
    }

    fn expect_llm_error<T>(result: Result<T, LlmError>, message: &str) -> LlmError {
        match result {
            Ok(_) => panic!("{message}"),
            Err(err) => err,
        }
    }
}
