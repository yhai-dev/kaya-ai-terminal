//! Codex Agent Runtime 桌面壳（P1a Task 6）：
//! - 托管 `CodexRuntimeState`（内含 `CodexRuntimeHost`、受控 sidecar 解析器与幂等退出闸）；
//! - 可用性与模型列表不返回会话内容。显式记忆查询仅返回脱敏摘要与已核实的状态。
//! - 默认从终端运行环境定位系统 Codex，IPC 不透传通用 App Server RPC、原始配置或密钥。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{Manager, State};

use kaya_core::chat_runtime::codex_host::{
    CodexRuntimeHost, GatewayConsumerBridge, IdleMaintenanceReport, PrewarmSharedSpec,
    IDLE_DOMAIN_REAP_AFTER, MAX_ACTIVE_DOMAINS,
};
use kaya_core::chat_runtime::codex_launch::{
    platform_isolation_supported, resolve_system_codex, verify_sidecar_binary,
    verify_system_codex_with_metadata, PINNED_SIDECAR_VERSION,
};
use kaya_core::chat_runtime::compatibility::{
    evaluate_codex_model_compatibility, ModelCompatibilityInput, ModelCompatibilityStatus,
};
use kaya_core::chat_runtime::handoff::{guard_handoff_summary_text, HandoffSummary};
use kaya_core::chat_runtime::{ChatRuntimeKind, RuntimeError};
use kaya_core::gateway::pipeline::Protocol;
use kaya_core::gateway::state::{AdapterKind, CatalogEntry, EntryRoute, RouteSnapshot};
use kaya_core::llm::state::LLMState;

use crate::gateway_tauri::GatewayTauriState;
use crate::model_library;

/// 超过此时间报告回收尚未确认，但仍等待实际收敛。
const EXIT_SHUTDOWN_WARNING: Duration = Duration::from_secs(3);
/// 空闲隔离域自动回收任务的检查间隔。
const IDLE_REAP_INTERVAL: Duration = Duration::from_secs(60);
/// 内存中最多保留的待交接摘要条数（仅驻留内存、绝不落盘，超出后淘汰最旧条目）。
const PENDING_HANDOFF_CAP: usize = 64;

/// 解析后的 Codex 回合目标路由（含网关别名与适配标记，供 `llm_commands` 消费）。
#[derive(Clone, Debug)]
pub struct ResolvedCodexRoute {
    pub provider_id: String,
    pub model_id: String,
    pub wire_model: String,
    pub protocol: Protocol,
    pub route: EntryRoute,
    pub route_revision: u64,
    pub is_limited_adapter: bool,
}

/// Codex 运行时可用性状态 DTO（与 `CodexAvailability` 逐字对齐，零路径零密钥）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexRuntimeStatusWire {
    pub available: bool,
    pub reason_code: String,
    pub platform_supported: bool,
    pub sidecar_verified: bool,
    pub gateway_running: bool,
    pub active_domains: usize,
    pub max_domains: usize,
    pub pinned_version: String,
    #[serde(default)]
    pub native_capabilities_enabled: bool,
}

/// 模型在 Codex 运行时下的兼容性投影 DTO（零密钥零端点）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexModelCompatibilityWire {
    pub provider_id: String,
    pub model_id: String,
    pub is_builtin: bool,
    pub status: ModelCompatibilityStatus,
    pub reason_code: String,
    pub usable_in_codex: bool,
}

/// 回合边界切换入参（Controller Ruling #4：严格 snake_case + `deny_unknown_fields`）。
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareSwitchArgs {
    #[serde(default)]
    pub old_conversation_id: Option<String>,
    pub target_runtime: ChatRuntimeKind,
    #[serde(default)]
    pub carry_summary: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareSwitchWireArgs {
    #[serde(default)]
    pub old_conversation_id: Option<String>,
    pub target_runtime: ChatRuntimeKind,
    #[serde(default)]
    pub carry_summary: bool,
    #[serde(default)]
    pub target_model: Option<SwitchTargetModel>,
    #[serde(default)]
    pub validate_only: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchTargetModel {
    pub builtin: bool,
    pub provider_id: Option<String>,
    pub model_id: String,
}

/// 回合边界切换结果（Controller Ruling #4：严格 snake_case；`Debug` 脱敏，绝不打印摘要正文）。
#[derive(Clone, Serialize, PartialEq, Eq)]
pub struct PrepareSwitchResult {
    pub conversation_id: String,
    pub handoff_summary: Option<String>,
    pub handoff_id: Option<String>,
    pub summary_redactions: usize,
}

#[derive(Clone)]
pub(crate) struct PendingHandoff {
    pub id: String,
    pub summary: HandoffSummary,
    pub erasure_epoch: u64,
    scope: kaya_core::memory::types::MemoryScope,
    conversation_id: String,
    claimed_turn_id: Option<String>,
    delivered: bool,
}

impl std::fmt::Debug for PendingHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingHandoff")
            .field("summary", &self.summary)
            .field("delivered", &self.delivered)
            .finish_non_exhaustive()
    }
}

pub(crate) type PendingHandoffs = Arc<Mutex<VecDeque<PendingHandoff>>>;

impl std::fmt::Debug for PrepareSwitchResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrepareSwitchResult")
            .field("conversation_id", &self.conversation_id)
            .field(
                "handoff_summary",
                &self.handoff_summary.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "handoff_summary_len",
                &self.handoff_summary.as_ref().map(String::len),
            )
            .field("summary_redactions", &self.summary_redactions)
            .finish()
    }
}

/// 已通过 SHA-256 核验的 sidecar 文件元数据指纹：仅用于加速重复状态查询，
/// 系统 Codex 冷启动时重新核验实际执行镜像的摘要与代码签名。
#[derive(Clone, Debug, PartialEq, Eq)]
struct SidecarFileStamp {
    canonical_path: PathBuf,
    len: u64,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mtime: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
}

impl SidecarFileStamp {
    fn capture(path: &Path) -> Result<Self, RuntimeError> {
        let canonical_path =
            std::fs::canonicalize(path).map_err(|_| RuntimeError::SidecarMissing)?;
        let meta = std::fs::metadata(&canonical_path).map_err(|_| RuntimeError::SidecarMissing)?;
        Self::from_metadata(canonical_path, &meta)
    }

    fn from_metadata(
        canonical_path: PathBuf,
        meta: &std::fs::Metadata,
    ) -> Result<Self, RuntimeError> {
        if !meta.is_file() {
            return Err(RuntimeError::SidecarMissing);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(Self {
                canonical_path,
                len: meta.len(),
                dev: meta.dev(),
                ino: meta.ino(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {
                canonical_path,
                len: meta.len(),
                modified: meta.modified().ok(),
            })
        }
    }
}

fn verify_system_installation(
    verified: &Mutex<Option<(SidecarFileStamp, String)>>,
) -> Result<String, RuntimeError> {
    verify_system_installation_with(verified, resolve_system_codex, |path| {
        verify_system_codex_with_metadata(path).map(|(version, _, metadata)| (version, metadata))
    })
}

fn verify_system_installation_with(
    verified: &Mutex<Option<(SidecarFileStamp, String)>>,
    mut resolve: impl FnMut() -> Result<PathBuf, RuntimeError>,
    mut verify: impl FnMut(&Path) -> Result<(String, std::fs::Metadata), RuntimeError>,
) -> Result<String, RuntimeError> {
    for _ in 0..2 {
        let stamp = resolve().and_then(|path| SidecarFileStamp::capture(&path));
        {
            let mut cache = verified.lock();
            if let (Ok(stamp), Some((previous, version))) = (&stamp, cache.as_ref()) {
                if previous == stamp {
                    return Ok(version.clone());
                }
            }
            *cache = None;
        }
        let stamp = stamp?;
        let measured = verify(&stamp.canonical_path);
        let current = resolve().and_then(|path| SidecarFileStamp::capture(&path));
        if current.as_ref().is_ok_and(|current| current == &stamp) {
            let (version, metadata) = measured?;
            let measured_stamp =
                SidecarFileStamp::from_metadata(stamp.canonical_path.clone(), &metadata)?;
            if measured_stamp == stamp {
                *verified.lock() = Some((stamp, version.clone()));
                return Ok(version);
            }
        }
        // 升级或卸载发生在摘要校验期间。从当前入口重新取一次完整证据。
    }
    Err(RuntimeError::LaunchFailed)
}

/// 按固定优先级装配零内容运行时状态：
/// `platform_unsupported` > sidecar 校验失败码 > `gateway_unavailable` > `ready`。
fn build_runtime_status(
    platform_supported: bool,
    sidecar_check: Result<(), RuntimeError>,
    gateway_running: bool,
    active_domains: usize,
    native_capabilities_enabled: bool,
) -> CodexRuntimeStatusWire {
    let sidecar_verified = platform_supported && sidecar_check.is_ok();
    let (available, reason_code) = if !platform_supported {
        (false, RuntimeError::PlatformUnsupported.code())
    } else if let Err(err) = sidecar_check {
        (false, err.code())
    } else if !gateway_running {
        (false, RuntimeError::GatewayUnavailable.code())
    } else {
        (true, "ready")
    };
    CodexRuntimeStatusWire {
        available,
        reason_code: reason_code.to_string(),
        platform_supported,
        sidecar_verified,
        gateway_running,
        active_domains,
        max_domains: MAX_ACTIVE_DOMAINS,
        pinned_version: PINNED_SIDECAR_VERSION.to_string(),
        native_capabilities_enabled,
    }
}

fn route_credential_ready(route: &EntryRoute) -> bool {
    let has_key = route
        .api_key
        .as_deref()
        .map(str::trim)
        .is_some_and(|k| !k.is_empty());
    has_key || kaya_core::llm::openai_compatible::is_local_base_url(&route.base_url)
}

fn catalog_entry_credential_ready(entry: &CatalogEntry) -> bool {
    if let Some(responses) = entry.routes.get(&Protocol::OpenAiResponses) {
        route_credential_ready(responses)
    } else {
        entry.routes.values().any(route_credential_ready)
    }
}

fn slices_and_cred_from_catalog(
    entry: &CatalogEntry,
) -> (bool, Option<AdapterKind>, bool, bool, Option<&str>) {
    let cred = catalog_entry_credential_ready(entry);
    if let Some(responses) = entry.routes.get(&Protocol::OpenAiResponses) {
        (
            responses.adapter.is_none(),
            responses.adapter,
            false,
            cred,
            Some(responses.base_url.as_str()),
        )
    } else {
        let has_anthropic_only = entry.routes.contains_key(&Protocol::Anthropic)
            && !entry.routes.contains_key(&Protocol::OpenAiChat);
        (false, None, has_anthropic_only, cred, None)
    }
}

/// 离线（或快照尚未推送）时按与 `gateway_tauri::expand_catalog_rows` 相同的协议规则
/// 从模型库配置投影 Responses / ResponsesToChat / Anthropic-only 切片。
/// 本地免 key 取决于实际承载 `OpenAiResponses` 的端点。
fn slices_from_library<'a>(
    provider: &'a model_library::ModelProvider,
    model: &model_library::ProviderModel,
) -> (bool, Option<AdapterKind>, bool, bool, Option<&'a str>) {
    use crate::agent_model_sync::gateway_protocol_slice;

    let responses = gateway_protocol_slice(provider, model, Protocol::OpenAiResponses);
    let has_native_responses = responses.is_some_and(|slice| slice.adapter.is_none());
    let responses_adapter = responses.and_then(|slice| slice.adapter);
    let has_anthropic_only = responses.is_none()
        && gateway_protocol_slice(provider, model, Protocol::OpenAiChat).is_none()
        && gateway_protocol_slice(provider, model, Protocol::Anthropic).is_some();
    let responses_base_url = responses.map(|slice| slice.base_url);
    let responses_base_url_is_local =
        responses_base_url.is_some_and(kaya_core::llm::openai_compatible::is_local_base_url);

    (
        has_native_responses,
        responses_adapter,
        has_anthropic_only,
        responses_base_url_is_local,
        responses_base_url,
    )
}

fn offline_credential_ready(
    provider: &model_library::ModelProvider,
    responses_base_url_is_local: bool,
) -> bool {
    if responses_base_url_is_local {
        return true;
    }
    if model_library::provider_auth_kind(provider) == "oauth" {
        return !crate::provider_auth::auth_runtime().is_expired(&provider.id)
            && crate::provider_auth::oauth_endpoints_allowlisted(provider);
    }
    // 网关关闭时，同步命令不触碰 OS keychain（避免阻塞 UI 或触发 ACL 弹窗）；
    // 真实回合启动仍经由 `resolve_turn_route` 对实时网关快照执行 fail-closed 凭据核验。
    true
}

#[cfg(test)]
type SidecarVerifierFn = Arc<dyn Fn(&Path) -> Result<String, RuntimeError> + Send + Sync>;

fn verify_sidecar_blocking(
    sidecar_binary: Option<&Path>,
    verified_stamp: &Mutex<Option<SidecarFileStamp>>,
    #[cfg(test)] custom_verifier: Option<&SidecarVerifierFn>,
) -> Result<(), RuntimeError> {
    let Some(path) = sidecar_binary else {
        *verified_stamp.lock() = None;
        return Err(RuntimeError::SidecarMissing);
    };

    let stamp = match SidecarFileStamp::capture(path) {
        Ok(stamp) => stamp,
        Err(err) => {
            *verified_stamp.lock() = None;
            return Err(err);
        }
    };

    if verified_stamp.lock().as_ref() == Some(&stamp) {
        return Ok(());
    }

    #[cfg(test)]
    let verified = match custom_verifier {
        Some(verifier) => verifier(&stamp.canonical_path),
        None => verify_sidecar_binary(&stamp.canonical_path),
    };
    #[cfg(not(test))]
    let verified = verify_sidecar_binary(&stamp.canonical_path);

    match verified {
        Ok(_) => {
            *verified_stamp.lock() = Some(stamp);
            Ok(())
        }
        Err(err) => {
            *verified_stamp.lock() = None;
            Err(err)
        }
    }
}

fn compute_model_compatibility(
    home: &Path,
    gateway_running: bool,
    snap: Option<Arc<RouteSnapshot>>,
) -> Vec<CodexModelCompatibilityWire> {
    let mut out = Vec::new();

    // 首位恒为 Built-in Chat 条目（经本地网关 ResponsesToChat 适配到云猴 /chat）。
    let builtin = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
        provider_id: "builtin",
        preset_id: None,
        responses_base_url: None,
        model_id: "",
        is_builtin: true,
        upstream_flavor: None,
        enabled: true,
        credential_ready: true,
        has_native_responses: false,
        responses_adapter: Some(AdapterKind::ResponsesToChat),
        has_anthropic_only: false,
    });
    out.push(CodexModelCompatibilityWire {
        provider_id: "builtin".to_string(),
        model_id: String::new(),
        is_builtin: true,
        status: builtin.status,
        reason_code: builtin.reason_code.to_string(),
        usable_in_codex: builtin.usable_in_codex,
    });

    let store_path = home.join(".kaya").join("model-library.json");
    let providers = model_library::load_library(&store_path)
        .and_then(|store| model_library::providers_of(&store))
        .unwrap_or_default();

    for provider in &providers {
        let preset_flavor = model_library::provider_upstream_flavor(provider);
        for model in &provider.models {
            let key = format!("{}:{}", provider.id, model.id);
            let catalog_entry = snap.as_ref().and_then(|s| s.catalog.get(&key));
            let upstream_flavor = preset_flavor.or_else(|| {
                catalog_entry
                    .and_then(|entry| entry.routes.values().find_map(|r| r.upstream_flavor))
            });

            let (
                has_native_responses,
                responses_adapter,
                has_anthropic_only,
                credential_ready,
                responses_base_url,
            ) = if gateway_running {
                if let Some(entry) = catalog_entry {
                    slices_and_cred_from_catalog(entry)
                } else {
                    let (native, adapter, anth_only, _responses_local, base_url) =
                        slices_from_library(provider, model);
                    // 网关运行中但该模型缺席于实时快照（如 keychain 失败被跳过或
                    // 快照尚未同步）：具备可用切片的模型一律 fail-closed 判未就绪，
                    // 确保在线兼容矩阵绝不领先于 `resolve_turn_route` 放行。
                    let has_any_slice = native || adapter.is_some() || anth_only;
                    (native, adapter, anth_only, !has_any_slice, base_url)
                }
            } else {
                let (native, adapter, anth_only, responses_local, base_url) =
                    slices_from_library(provider, model);
                let cred = offline_credential_ready(provider, responses_local);
                (native, adapter, anth_only, cred, base_url)
            };

            let compat = evaluate_codex_model_compatibility(&ModelCompatibilityInput {
                provider_id: &provider.id,
                preset_id: provider.preset_id.as_deref(),
                responses_base_url,
                model_id: &model.id,
                is_builtin: false,
                upstream_flavor,
                enabled: model.enabled,
                credential_ready,
                has_native_responses,
                responses_adapter,
                has_anthropic_only,
            });
            out.push(CodexModelCompatibilityWire {
                provider_id: provider.id.clone(),
                model_id: model.id.clone(),
                is_builtin: false,
                status: compat.status,
                reason_code: compat.reason_code.to_string(),
                usable_in_codex: compat.usable_in_codex,
            });
        }
    }

    out
}

#[path = "codex_accounts.rs"]
mod accounts;
#[cfg(test)]
#[path = "codex_prewarm_test.rs"]
mod prewarm_test;

fn handle_idle_maintenance_report(
    accounts: &accounts::AccountHosts,
    verified_system: &Mutex<Option<(SidecarFileStamp, String)>>,
    report: IdleMaintenanceReport,
) -> Option<(Arc<CodexRuntimeHost>, PrewarmSharedSpec)> {
    if report.main_recycled_for_upgrade || report.main_reclaimed_unhealthy {
        *verified_system.lock() = None;
    }
    report
        .main_recycled_for_upgrade
        .then(|| accounts.current_prewarm())
        .flatten()
}

/// Tauri 托管的 Codex 运行时壳状态。
pub struct CodexRuntimeState {
    home: PathBuf,
    system_codex: bool,
    /// 启动期一次性解析并注入 `CodexRuntimeHost` 的私有 sidecar 路径（单一事实源，
    /// 避免状态校验与真正 spawn 出现路径分叉）。
    sidecar_binary: Option<PathBuf>,
    host: Arc<CodexRuntimeHost>,
    accounts: Arc<accounts::AccountHosts>,
    verified_stamp: Arc<Mutex<Option<SidecarFileStamp>>>,
    verified_system: Arc<Mutex<Option<(SidecarFileStamp, String)>>>,
    /// 单飞串行化并发 sidecar 哈希校验，避免预热/多次点击并发重复读取 300+ MiB 二进制。
    verify_in_flight: Arc<tokio::sync::Mutex<()>>,
    /// 切换运行时产生的待消费交接摘要（仅驻留内存、上限 `PENDING_HANDOFF_CAP`、
    /// `HandoffSummary` 的 `Debug` 实现已脱敏正文、绝不落盘），用于连续切换时接力保留摘要。
    pending_handoffs: PendingHandoffs,
    exit_shutdown_result: Mutex<Option<bool>>,
    #[cfg(all(feature = "isolated-test", target_os = "macos"))]
    exit_test_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    #[cfg(test)]
    force_verified_for_test: bool,
    #[cfg(test)]
    sidecar_verifier_for_test: Option<SidecarVerifierFn>,
}

impl CodexRuntimeState {
    pub fn new(home: PathBuf, gateway: Arc<dyn GatewayConsumerBridge>) -> Self {
        let runtime = home.join(".kaya/codex-runtime");
        let host = CodexRuntimeHost::new_system_codex(
            runtime.join("system-domains"),
            runtime.join("chat/memory"),
            gateway,
        );
        Self::from_host(home, host, true, None)
    }

    /// 隔离退出验证和协议测试只允许显式传入冻结样本，不探测应用资源。
    #[cfg(any(test, all(feature = "isolated-test", target_os = "macos")))]
    pub(crate) fn with_sidecar_override(
        home: PathBuf,
        _resource_dir: Option<PathBuf>,
        dev_override: Option<PathBuf>,
        gateway: Arc<dyn GatewayConsumerBridge>,
    ) -> Self {
        let domains_root = home.join(".kaya/codex-runtime/domains");
        let sidecar_binary = dev_override.filter(|path| path.exists());
        let host = CodexRuntimeHost::new(domains_root, sidecar_binary.clone(), gateway);
        Self::from_host(home, host, false, sidecar_binary)
    }

    fn from_host(
        home: PathBuf,
        host: CodexRuntimeHost,
        system_codex: bool,
        sidecar_binary: Option<PathBuf>,
    ) -> Self {
        Self {
            home,
            system_codex,
            sidecar_binary,
            host: Arc::new(host),
            accounts: Arc::default(),
            verified_stamp: Arc::new(Mutex::new(None)),
            verified_system: Arc::new(Mutex::new(None)),
            verify_in_flight: Arc::new(tokio::sync::Mutex::new(())),
            pending_handoffs: Arc::new(Mutex::new(VecDeque::new())),
            exit_shutdown_result: Mutex::new(None),
            #[cfg(all(feature = "isolated-test", target_os = "macos"))]
            exit_test_gate: Mutex::new(None),
            #[cfg(test)]
            force_verified_for_test: false,
            #[cfg(test)]
            sidecar_verifier_for_test: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_verified_sidecar_for_test(
        home: PathBuf,
        gateway: Arc<dyn GatewayConsumerBridge>,
    ) -> Self {
        let mut state = Self::with_sidecar_override(home, None, None, gateway);
        state.force_verified_for_test = true;
        state
    }

    #[cfg(test)]
    pub(crate) fn set_sidecar_verifier_for_test(&mut self, verifier: SidecarVerifierFn) {
        self.sidecar_verifier_for_test = Some(verifier);
    }

    /// 供 `llm_commands` / `compact_tauri` 驱动回合、中断与上下文压缩。
    pub fn host(&self) -> Arc<CodexRuntimeHost> {
        Arc::clone(&self.host)
    }

    pub(crate) fn spawn_background_prewarm(&self) {
        if self.system_codex && platform_isolation_supported() {
            if let Some((active, spec)) = self.accounts.current_prewarm() {
                tauri::async_runtime::spawn(async move {
                    let _ = active.prewarm_shared_session(spec).await;
                });
            }
        }
    }

    pub(crate) async fn prepare_startup_prewarm_once(
        &self,
        gw: &GatewayTauriState,
        auth: &crate::auth_tauri::AuthState,
        send_authority: impl FnOnce(
            Arc<crate::auth_tauri::ChatPrincipal>,
        ) -> kaya_core::net::proxy::SendGate,
    ) -> Option<(Arc<CodexRuntimeHost>, PrewarmSharedSpec)> {
        use kaya_core::memory::scope::{GLOBAL_SCOPE_KEY, UNBOUND_SCOPE_KEY};
        if !self.system_codex
            || self.accounts.is_closing()
            || gw.live_endpoint().is_none()
            || self
                .accounts
                .current()
                .is_some_and(|h| h.active_domain_count() > 0)
        {
            return None;
        }
        let principal = Arc::new(
            crate::auth_tauri::ChatPrincipal::capture_paid(auth, "chat")
                .await
                .ok()?,
        );
        let m = self
            .model_compatibility_async(gw)
            .await
            .ok()?
            .into_iter()
            .find(|m| !m.is_builtin && m.usable_in_codex)?;
        let r = self
            .resolve_turn_route_with_settle(gw, &m.provider_id, &m.model_id, async {})
            .await
            .ok()?;
        let host = self.desktop_host_for_login(auth, &principal).await.ok()?;
        let root = host.desktop_memory_root()?;
        let read_epochs = || -> Option<Vec<(String, Option<u64>)>> {
            Some(vec![
                (
                    GLOBAL_SCOPE_KEY.to_owned(),
                    Some(crate::llm_commands::read_memory_authority_epoch(
                        root,
                        GLOBAL_SCOPE_KEY,
                    )?),
                ),
                (
                    UNBOUND_SCOPE_KEY.to_owned(),
                    Some(crate::llm_commands::read_memory_authority_epoch(
                        root,
                        UNBOUND_SCOPE_KEY,
                    )?),
                ),
            ])
        };
        let epochs = read_epochs()?;
        for (k, e) in &epochs {
            host.observe_memory_authority_epoch(k, *e).await;
        }
        let proof = host
            .memory_thread_proof("__prewarm__", &epochs)
            .filter(|_| read_epochs() == Some(epochs))?;
        let spec = PrewarmSharedSpec {
            provider_id: r.provider_id,
            model_id: r.model_id,
            wire_model: r.wire_model,
            protocol: r.protocol,
            route: r.route,
            route_revision: r.route_revision,
            builtin_auth: None,
            paid_authority: Some(send_authority(principal)),
            memory_proof: proof,
        };
        if !self.accounts.remember_prewarm(&host, spec.clone(), false) {
            return None;
        }
        Some((host, spec))
    }

    /// 系统 Codex 安装/升级/卸载后即时刷新：清空验签缓存、优雅回收空闲主槽（不打断在途回合）并重预热验签与热进程。
    pub(crate) async fn on_system_codex_changed(&self) {
        if !self.system_codex || !platform_isolation_supported() {
            return;
        }
        *self.verified_system.lock() = None;
        if let Some(chat_host) = self.accounts.current() {
            chat_host.recycle_idle_main_for_system_codex_change().await;
        }
        self.spawn_sidecar_prewarm();
        self.spawn_background_prewarm();
    }

    /// 启动空闲隔离域维护任务：每 `IDLE_REAP_INTERVAL` 回收空闲非主槽并保活续期系统主槽；
    /// 检测到系统 Codex 升级/失活时清空验签缓存并优雅回收空闲主槽（升级后自动后台重预热）；仅持弱引用。
    pub fn spawn_idle_reaper(
        &self,
        projects: Option<kaya_core::coordination::project::ProjectRegistry>,
    ) {
        if !platform_isolation_supported() {
            return;
        }
        let weak = Arc::downgrade(&self.host);
        let accounts = Arc::downgrade(&self.accounts);
        let verified_system = Arc::downgrade(&self.verified_system);
        let home = self.home.clone();
        let projects = projects.filter(|_| self.host.uses_persistent_system_homes());
        tauri::async_runtime::spawn(async move {
            let mut retired_projects = std::collections::HashMap::new();
            loop {
                {
                    let (Some(host), Some(accounts)) = (weak.upgrade(), accounts.upgrade()) else {
                        break;
                    };
                    let desktop = if host.uses_persistent_system_homes() {
                        match accounts.maintain_desktop_once(&host, &home).await {
                            Ok((chat, report)) => {
                                if let Some(v) = verified_system.upgrade() {
                                    if let Some((active, spec)) =
                                        handle_idle_maintenance_report(&accounts, &v, report)
                                    {
                                        tauri::async_runtime::spawn(async move {
                                            let _ = active.prewarm_shared_session(spec).await;
                                        });
                                    }
                                }
                                Some(chat)
                            }
                            Err(_) => {
                                eprintln!(
                                    "[codex-runtime] desktop cleanup unavailable; will retry"
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if let (Some(projects), Some(chat)) = (&projects, &desktop) {
                        if let Ok(revocations) = projects.codex_home_revocations().await {
                            for (id, revision) in revocations {
                                if retired_projects.get(&id).is_none_or(|&old| old < revision)
                                    && host.retire_revoked_project_homes(&id, revision).await
                                    && chat.retire_revoked_project_homes(&id, revision).await
                                {
                                    retired_projects.insert(id, revision);
                                }
                            }
                        }
                    }
                    host.reap_idle_domains(IDLE_DOMAIN_REAP_AFTER).await;
                }
                tokio::time::sleep(IDLE_REAP_INTERVAL).await;
            }
        });
    }

    /// 启动后后台静默预拉起共享主槽（零 LLM 请求、零外部网络请求）：等待网关与本地登录态就绪后按首个可用 BYOK 路由预热。
    pub fn spawn_startup_prewarm(app: tauri::AppHandle) {
        if !platform_isolation_supported()
            || !app
                .try_state::<CodexRuntimeState>()
                .is_some_and(|s| s.system_codex)
        {
            return;
        }
        tauri::async_runtime::spawn(async move {
            let (Some(codex), Some(gw), Some(auth)) = (
                app.try_state::<CodexRuntimeState>(),
                app.try_state::<GatewayTauriState>(),
                app.try_state::<crate::auth_tauri::AuthState>(),
            ) else {
                return;
            };
            for _ in 0..12 {
                if codex.accounts.is_closing() || codex.accounts.current_prewarm().is_some() {
                    return;
                }
                if let Some((host, spec)) = codex
                    .prepare_startup_prewarm_once(&gw, &auth, |p| {
                        crate::native_gateway_chat::principal_send_authority(&app, p)
                    })
                    .await
                {
                    let _ = host.prewarm_shared_session(spec).await;
                    return;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    /// 启动期后台只读预热 `verified_stamp`（零触网、不拉起 sidecar）：
    /// 让首次点开「决策与执行」或首回合路由门禁直接命中缓存；不支持的平台或无 sidecar 时不启动。
    pub fn spawn_sidecar_prewarm(&self) {
        if !platform_isolation_supported() {
            return;
        }
        let path = self.sidecar_binary.clone();
        let system = self.system_codex;
        if !system && path.is_none() {
            return;
        }
        let verified_stamp = Arc::clone(&self.verified_stamp);
        let verified_system = Arc::clone(&self.verified_system);
        let verify_in_flight = Arc::clone(&self.verify_in_flight);
        #[cfg(test)]
        let custom_verifier = self.sidecar_verifier_for_test.clone();
        tauri::async_runtime::spawn(async move {
            let guard = verify_in_flight.lock_owned().await;
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                if system {
                    return verify_system_installation(&verified_system).map(|_| ());
                }
                verify_sidecar_blocking(
                    path.as_deref(),
                    &verified_stamp,
                    #[cfg(test)]
                    custom_verifier.as_ref(),
                )
            })
            .await;
        });
    }

    #[cfg(test)]
    pub async fn prewarm_sidecar_once(&self) {
        if platform_isolation_supported() && self.sidecar_binary.is_some() {
            let _ = self.verify_sidecar_async().await;
        }
    }

    #[cfg(test)]
    fn verify_sidecar(&self) -> Result<(), RuntimeError> {
        if self.force_verified_for_test {
            return Ok(());
        }
        verify_sidecar_blocking(
            self.sidecar_binary.as_deref(),
            &self.verified_stamp,
            self.sidecar_verifier_for_test.as_ref(),
        )
    }

    async fn verify_sidecar_async(&self) -> Result<String, RuntimeError> {
        #[cfg(test)]
        if self.force_verified_for_test {
            return Ok(PINNED_SIDECAR_VERSION.to_owned());
        }

        let guard = Arc::clone(&self.verify_in_flight).lock_owned().await;
        let path = self.sidecar_binary.clone();
        let system_codex = self.system_codex;
        let verified_stamp = Arc::clone(&self.verified_stamp);
        let verified_system = Arc::clone(&self.verified_system);
        #[cfg(test)]
        let custom_verifier = self.sidecar_verifier_for_test.clone();

        tokio::task::spawn_blocking(move || {
            // 调用方取消时阻塞任务仍可能完成。由任务自己持锁，防止晚到的摘要覆盖新结果。
            let _guard = guard;
            if system_codex {
                return verify_system_installation(&verified_system);
            }
            verify_sidecar_blocking(
                path.as_deref(),
                &verified_stamp,
                #[cfg(test)]
                custom_verifier.as_ref(),
            )
            .map(|_| PINNED_SIDECAR_VERSION.to_owned())
        })
        .await
        .map_err(|_| RuntimeError::InternalError)?
    }

    /// 安装任务只检查 Chat 能否使用实际选中的系统程序，不启动 App Server。
    pub(crate) async fn installed_system_codex_error(&self) -> Option<&'static str> {
        if !self.system_codex || !platform_isolation_supported() {
            return None;
        }
        self.verify_sidecar_async()
            .await
            .err()
            .map(RuntimeError::code)
    }

    #[cfg(test)]
    pub fn status(&self, gw: &GatewayTauriState) -> CodexRuntimeStatusWire {
        let platform_supported = platform_isolation_supported();
        let gateway_running = gw.live_endpoint().is_some();
        let sidecar_check = if platform_supported {
            self.verify_sidecar()
        } else {
            Err(RuntimeError::PlatformUnsupported)
        };
        build_runtime_status(
            platform_supported,
            sidecar_check,
            gateway_running,
            self.host.active_domain_count()
                + self
                    .accounts
                    .current()
                    .map_or(0, |h| h.active_domain_count()),
            self.host.native_capabilities_enabled(),
        )
    }

    pub async fn status_async(&self, gw: &GatewayTauriState) -> CodexRuntimeStatusWire {
        let platform_supported = platform_isolation_supported();
        let verified_version = if platform_supported {
            self.verify_sidecar_async().await
        } else {
            Err(RuntimeError::PlatformUnsupported)
        };
        let gateway_running = gw.live_endpoint().is_some();
        let mut status = build_runtime_status(
            platform_supported,
            verified_version.as_ref().map(|_| ()).map_err(|err| *err),
            gateway_running,
            self.host.active_domain_count()
                + self
                    .accounts
                    .current()
                    .map_or(0, |h| h.active_domain_count()),
            self.host.native_capabilities_enabled(),
        );
        if self.system_codex {
            status.pinned_version = verified_version.unwrap_or_default();
        }
        status
    }

    #[cfg(test)]
    pub fn model_compatibility(&self, gw: &GatewayTauriState) -> Vec<CodexModelCompatibilityWire> {
        let gateway_running = gw.live_endpoint().is_some();
        // 严格对齐网关 §19：仅在本进程持有活跃监听时读取内存路由快照，
        // 停机后绝不消费可能已陈旧的 `snap.catalog`。
        let snap = gateway_running.then(|| gw.core.snapshot());
        compute_model_compatibility(&self.home, gateway_running, snap)
    }

    pub async fn model_compatibility_async(
        &self,
        gw: &GatewayTauriState,
    ) -> Result<Vec<CodexModelCompatibilityWire>, String> {
        let gateway_running = gw.live_endpoint().is_some();
        // 严格对齐网关 §19：仅在本进程持有活跃监听时读取内存路由快照，
        // 停机后绝不消费可能已陈旧的 `snap.catalog`。
        let snap = gateway_running.then(|| gw.core.snapshot());
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || {
            compute_model_compatibility(&home, gateway_running, snap)
        })
        .await
        .map_err(|_| format!("codex_runtime:{}", RuntimeError::InternalError.code()))
    }

    /// 供 `llm_commands` 在进入 Codex 回合前执行全量 fail-closed 路由门禁与别名解析。
    #[cfg(test)]
    pub async fn resolve_turn_route(
        &self,
        gw: &GatewayTauriState,
        provider_id: &str,
        model_id: &str,
    ) -> Result<ResolvedCodexRoute, String> {
        self.resolve_turn_route_with_settle(
            gw,
            provider_id,
            model_id,
            gw.wait_for_boot_settle(Duration::from_secs(3)),
        )
        .await
    }

    pub(crate) async fn resolve_turn_route_with_settle<F>(
        &self,
        gw: &GatewayTauriState,
        provider_id: &str,
        model_id: &str,
        wait_for_settle: F,
    ) -> Result<ResolvedCodexRoute, String>
    where
        F: std::future::Future<Output = ()>,
    {
        if !platform_isolation_supported() {
            return Err(format!(
                "codex_runtime:{}",
                RuntimeError::PlatformUnsupported.code()
            ));
        }
        self.verify_sidecar_async()
            .await
            .map_err(|err| format!("codex_runtime:{}", err.code()))?;
        Self::resolve_model_route(gw, provider_id, model_id, wait_for_settle).await
    }

    pub(crate) async fn resolve_builtin_turn_route_with_settle<F>(
        &self,
        gw: &GatewayTauriState,
        region: crate::auth_region::Region,
        staging: bool,
        builtin_model: &str,
        wait_for_settle: F,
    ) -> Result<ResolvedCodexRoute, String>
    where
        F: std::future::Future<Output = ()>,
    {
        if !platform_isolation_supported() {
            return Err(format!(
                "codex_runtime:{}",
                RuntimeError::PlatformUnsupported.code()
            ));
        }
        self.verify_sidecar_async()
            .await
            .map_err(|err| format!("codex_runtime:{}", err.code()))?;
        Self::resolve_builtin_model_route(gw, region, staging, builtin_model, wait_for_settle).await
    }

    /// 内置云猴模型路由解析：只校验本地网关就绪与监听权柄，构造 `Protocol::OpenAiResponses + AdapterKind::ResponsesToChat`
    /// 指向 `{users_base}/chat`，不读取 `model-library.json`，也不在切换阶段触发 JWT 网络刷新。
    pub(crate) async fn resolve_builtin_model_route(
        gw: &GatewayTauriState,
        region: crate::auth_region::Region,
        staging: bool,
        builtin_model: &str,
        wait_for_settle: impl std::future::Future<Output = ()>,
    ) -> Result<ResolvedCodexRoute, String> {
        let normalized_model = builtin_model.trim();
        if !normalized_model.is_empty()
            && !kaya_core::llm::yunhou_models::is_valid_builtin_model_id(normalized_model)
        {
            return Err("codex_runtime:invalid_builtin_model".to_string());
        }
        wait_for_settle.await;
        if gw.live_endpoint().is_none() {
            if let Some(variant) = gw.blocking_owner_variant() {
                return Err(format!("gateway_owner_blocked:{variant}"));
            }
            return Err(format!(
                "codex_runtime:{}",
                RuntimeError::GatewayUnavailable.code()
            ));
        }
        let route_id = format!(
            "builtin:{}",
            if normalized_model.is_empty() {
                "default"
            } else {
                normalized_model
            }
        );
        let route = EntryRoute {
            base_url: crate::auth_region::users_base(region, staging).to_string(),
            model: normalized_model.to_string(),
            api_key: None,
            auth: kaya_core::gateway::state::RouteAuth::Bearer,
            oauth_bearer: true,
            oauth_preset_id: None,
            provider_id: kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID.to_string(),
            protocol: Some(Protocol::OpenAiResponses),
            adapter: Some(AdapterKind::ResponsesToChat),
            route_id,
            alias: "builtin".to_string(),
            extra_headers: Vec::new(),
            session_fallback: None,
            account_id: None,
            upstream_flavor: None,
        };
        let wire_model = route.alias_full();
        let route_revision = gw.core.snapshot_revision();
        Ok(ResolvedCodexRoute {
            provider_id: kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID.to_string(),
            model_id: normalized_model.to_string(),
            wire_model,
            protocol: Protocol::OpenAiResponses,
            route,
            route_revision,
            is_limited_adapter: true,
        })
    }

    /// 模型选择只校验网关和路由。CLI 缺失时仍可选择兼容模型，首次发送才引导安装。
    async fn resolve_model_route(
        gw: &GatewayTauriState,
        provider_id: &str,
        model_id: &str,
        wait_for_settle: impl std::future::Future<Output = ()>,
    ) -> Result<ResolvedCodexRoute, String> {
        wait_for_settle.await;
        if gw.live_endpoint().is_none() {
            if let Some(variant) = gw.blocking_owner_variant() {
                return Err(format!("gateway_owner_blocked:{variant}"));
            }
            return Err(format!(
                "codex_runtime:{}",
                RuntimeError::GatewayUnavailable.code()
            ));
        }

        let provider_id = provider_id.trim();
        if provider_id.is_empty() {
            return Err("codex_runtime:provider_required".to_string());
        }
        let model_id = model_id.trim();
        if model_id.is_empty() {
            return Err(format!(
                "codex_runtime:{}",
                RuntimeError::ModelUnsupported.code()
            ));
        }

        let (route, route_revision) = gw
            .resolve_consumer_route(provider_id, model_id, Protocol::OpenAiResponses)
            .map_err(|code| format!("codex_runtime:{code}"))?;
        if !matches!(route.adapter, None | Some(AdapterKind::ResponsesToChat)) {
            return Err(format!(
                "codex_runtime:{}",
                RuntimeError::ModelUnsupported.code()
            ));
        }
        if route.alias.trim().is_empty() {
            return Err(format!(
                "codex_runtime:{}",
                RuntimeError::ModelUnsupported.code()
            ));
        }

        let wire_model = route.alias_full();
        let is_limited_adapter = route.adapter.is_some();
        Ok(ResolvedCodexRoute {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            wire_model,
            protocol: Protocol::OpenAiResponses,
            route,
            route_revision,
            is_limited_adapter,
        })
    }

    /// 会话中止或明确放弃时清除原会话的待交接摘要。
    pub fn clear_pending_handoff(&self, conversation_id: &str) {
        let id = conversation_id.trim();
        if id.is_empty() {
            return;
        }
        let mut queue = self.pending_handoffs.lock();
        if let Some(entry) = queue.iter().find(|entry| entry.conversation_id == id) {
            let handoff_id = entry.id.clone();
            queue.retain(|entry| entry.id != handoff_id);
        }
    }

    /// 同一队列临界区撤销精确领取并发布停止。后继回合见到停止后只能读取撤销后的队列。
    pub(crate) fn cancel_claimed_handoff(
        &self,
        cancellations: &kaya_core::llm::state::DesktopChatCancellations,
        conversation_id: &str,
        turn_id: &str,
    ) {
        let mut queue = self.pending_handoffs.lock();
        queue.retain(|entry| {
            !(entry.conversation_id == conversation_id
                && entry.claimed_turn_id.as_deref() == Some(turn_id))
        });
        cancellations.cancel(conversation_id, Some(turn_id));
    }

    /// 固定锁序：持久擦除代际共享锁 → 本进程队列锁。锁内不等待会话、宿主或网络。
    fn with_current_handoffs<T>(
        &self,
        apply: impl FnOnce(u64, &mut VecDeque<PendingHandoff>) -> T,
    ) -> Result<T, String> {
        let locked = |epoch| {
            let mut queue = self.pending_handoffs.lock();
            queue.retain(|entry| entry.erasure_epoch == epoch);
            apply(epoch, &mut queue)
        };
        if !self.system_codex {
            // 冻结协议样本没有共享 Home。
            return Ok(locked(0));
        }
        // 目录、锁或代际不可核实时不能把读取失败当作没有待交接内容。
        self.accounts
            .control_root()
            .and_then(|root| kaya_core::llm::conversation::with_current_handoff_epoch(root, locked))
            .ok_or_else(|| "codex_runtime:system_config_unverified".to_owned())
    }

    async fn clear_shared_memory(&self, host: &CodexRuntimeHost) -> Result<(), String> {
        let result = accounts::clear_shared_memory(host).await;
        // 即使原生 Home 尚待回收，已提交的擦除也立即生效。保留清理期间签发的新代摘要。
        if self.with_current_handoffs(|_, _| ()).is_err() {
            self.pending_handoffs.lock().clear();
        }
        result
    }

    pub(crate) fn store_pending_handoff(
        &self,
        conversation_id: String,
        summary: HandoffSummary,
        scope: kaya_core::memory::types::MemoryScope,
        erasure_epoch: u64,
        inherited: Option<(&str, String)>,
    ) -> Result<Option<String>, String> {
        self.with_current_handoffs(|current, queue| {
            if current != erasure_epoch {
                return None;
            }
            let id = match inherited {
                Some((origin, id)) => {
                    // 切换签发期间可能已有旧会话的接纳回执；迁移不能复活已消费摘要。
                    queue
                        .iter()
                        .any(|entry| entry.conversation_id == origin && entry.id == id)
                        .then_some(id)?
                }
                None => uuid::Uuid::new_v4().simple().to_string(),
            };
            queue.retain(|entry| entry.conversation_id != conversation_id && entry.id != id);
            while queue.len() >= PENDING_HANDOFF_CAP {
                queue.pop_front();
            }
            queue.push_back(PendingHandoff {
                id: id.clone(),
                summary,
                erasure_epoch,
                scope,
                conversation_id,
                claimed_turn_id: None,
                delivered: false,
            });
            Some(id)
        })
    }

    #[cfg(test)]
    pub(crate) fn pending_handoff(
        &self,
        conversation_id: &str,
    ) -> Option<(PendingHandoff, PendingHandoffs)> {
        self.pending_handoffs
            .lock()
            .iter()
            .find(|entry| entry.conversation_id == conversation_id)
            .cloned()
            .map(|entry| (entry, self.pending_handoffs.clone()))
    }

    #[cfg(test)]
    pub(crate) fn handoff_claimed(&self, conversation_id: &str) -> bool {
        self.pending_handoffs.lock().iter().any(|entry| {
            entry.conversation_id == conversation_id && entry.claimed_turn_id.is_some()
        })
    }

    pub(crate) fn check_pending_handoff(
        &self,
        id: &str,
        scope: Option<&kaya_core::memory::types::MemoryScope>,
        discard: bool,
    ) -> bool {
        let has = |q: &VecDeque<PendingHandoff>| q.iter().any(|e| e.conversation_id == id);
        if !has(&self.pending_handoffs.lock()) {
            return false;
        }
        self.with_current_handoffs(|_, q| {
            if discard {
                q.retain(|e| !(e.conversation_id == id && Some(&e.scope) != scope));
                false
            } else {
                q.iter()
                    .find(|e| e.conversation_id == id)
                    .is_some_and(|e| Some(&e.scope) == scope)
            }
        })
        .unwrap_or(!discard)
    }
    pub(crate) fn claim_handoff(
        &self,
        conversation_id: &str,
        turn_id: &str,
        scope: Option<&kaya_core::memory::types::MemoryScope>,
        abort: &tokio::sync::watch::Receiver<bool>,
    ) -> Option<(PendingHandoff, PendingHandoffs)> {
        // 普通消息没有交接时不触碰文件系统。释放队列锁后再按正式锁序复查。
        if self.pending_handoffs.lock().is_empty() {
            return None;
        }
        self.with_current_handoffs(|_, queue| {
            let index = queue
                .iter()
                .position(|entry| entry.conversation_id == conversation_id)?;
            // 持队列锁时复核取消状态。watch 读守卫将取消发布与领取线性化，
            // 停止方同持队列锁撤销精确领取后发布停止，无需抢占后继预检票。
            let cancelled = abort.borrow();
            if *cancelled {
                if queue[index].claimed_turn_id.is_none() {
                    queue.remove(index);
                }
                return None;
            }
            if Some(&queue[index].scope) != scope {
                queue.remove(index);
                return None;
            }
            let entry = &mut queue[index];
            entry.claimed_turn_id = Some(turn_id.into());
            entry.delivered = false;
            Some((entry.clone(), self.pending_handoffs.clone()))
        })
        .ok()?
    }

    pub(crate) fn accept_handoff(
        queue: &PendingHandoffs,
        conversation_id: &str,
        handoff_id: &str,
        turn_id: &str,
    ) -> bool {
        let mut queue = queue.lock();
        let Some(entry) = queue.iter_mut().find(|entry| {
            entry.conversation_id == conversation_id
                && entry.id == handoff_id
                && entry.claimed_turn_id.as_deref() == Some(turn_id)
        }) else {
            return false;
        };
        !std::mem::replace(&mut entry.delivered, true)
    }

    pub(crate) fn commit_handoff(
        queue: &PendingHandoffs,
        conversation_id: &str,
        handoff_id: &str,
        turn_id: &str,
    ) {
        queue.lock().retain(|entry| {
            !(entry.conversation_id == conversation_id
                && entry.id == handoff_id
                && entry.claimed_turn_id.as_deref() == Some(turn_id)
                && entry.delivered)
        });
    }

    /// 无授权闸的切换(仅测试夹具使用;生产入口一律走
    /// [`Self::prepare_switch_gated`] 并传入付费门)。
    #[cfg(test)]
    pub async fn prepare_switch(
        &self,
        llm_state: &LLMState,
        args: PrepareSwitchArgs,
    ) -> Result<PrepareSwitchResult, String> {
        self.prepare_switch_gated(llm_state, args, || Some(()))
            .await
    }

    /// 带授权闸的切换:所有敏感动作以**同一份**发起时的付费身份为准
    /// (`ChatPrincipal::lock_current`,调用方捕获并传入 `authorized`)——
    /// 等待期间换号、失权都不会让旧请求继续完成。旧会话绑定只在一切
    /// await 准备结束后、提交边界上失效;复核失败时原会话仍完好可用。
    pub async fn prepare_switch_gated<G>(
        &self,
        llm_state: &LLMState,
        args: PrepareSwitchArgs,
        mut authorized: impl FnMut() -> Option<G>,
    ) -> Result<PrepareSwitchResult, String> {
        // 跨供应商选择新模型时在非流式回合边界签发新会话并解绑旧线程。
        let _target_runtime = args.target_runtime;
        let old_id = args
            .old_conversation_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());

        let mut next_handoff = None;
        let mut inherited_id = None;
        let mut retire_old: Option<&str> = None;
        // 旧会话启动锁持到提交边界:失效前其他起点不得插队。
        let mut start_guard: Option<tokio::sync::OwnedMutexGuard<()>> = None;

        if let Some(old_id) = old_id {
            if authorized().is_none() {
                return Err(SWITCH_PRINCIPAL_CHANGED.into());
            }
            start_guard = Some(llm_state.lock_desktop_chat_start(old_id).await);
            // 等锁期间可能换号 / 失权:拿到锁后立刻按原身份复核。
            if authorized().is_none() {
                return Err(SWITCH_PRINCIPAL_CHANGED.into());
            }
            if llm_state.abort_flags.lock().await.contains_key(old_id)
                || llm_state.desktop_chat_cancellations.has_turn(old_id)
            {
                return Err(format!(
                    "codex_runtime:{}",
                    RuntimeError::TurnInProgress.code()
                ));
            }
            if args.carry_summary {
                // 冷启动切换可以早于首次登录和后台回收，不得从模板的旧工作区取代际。
                if self.system_codex && self.accounts.control_root().is_none() {
                    self.accounts
                        .desktop_for_control(&self.host, &self.home)
                        .await?;
                }
                let (epoch, source) = self.with_current_handoffs(|epoch, queue| {
                    (
                        epoch,
                        queue
                            .iter()
                            .find(|entry| entry.conversation_id == old_id)
                            .cloned(),
                    )
                })?;
                if let Some(carried) = source {
                    let carried_summary = carried.summary;
                    // 纵深防御：连续切换接力前重新经 Strict 脱敏与 8 KiB 截断。
                    if let Some(mut re_guarded) = guard_handoff_summary_text(&carried_summary.text)
                    {
                        re_guarded.redactions = carried_summary
                            .redactions
                            .saturating_add(re_guarded.redactions);
                        re_guarded.truncated |= carried_summary.truncated;
                        re_guarded.message_count = carried_summary.message_count;
                        next_handoff = Some((re_guarded, carried.scope, epoch));
                        inherited_id = Some((old_id, carried.id));
                    }
                } else {
                    next_handoff = llm_state
                        .conversations
                        .handoff_summary_at_epoch(old_id, epoch)
                        .await
                        .map(|(summary, scope)| (summary, scope, epoch));
                }
            }
            retire_old = Some(old_id);
        }

        // 提交边界:所有 await 准备都已完成。最终授权复核、交接写入与旧
        // 绑定失效放在同一个同步临界区(仍持 `inner` / `insertion_order`
        // 写锁与授权守卫),之后才做新会话插入与容量淘汰。守卫不通过或
        // 交接准备失败都零副作用 —— 不会出现「切换返回失败、旧历史却
        // 已被淘汰」。
        let mut committed_handoff: Option<(String, String, usize)> = None;
        let conversation_id = match llm_state
            .conversations
            .create_with_guard_commit(
                |_| authorized(),
                |conversation_id, _authorization| -> Result<(), String> {
                    if let Some((summary, scope, epoch)) = next_handoff.take() {
                        let text = summary.text.clone();
                        let redactions = summary.redactions;
                        if let Some(id) = self.store_pending_handoff(
                            conversation_id.to_string(),
                            summary,
                            scope,
                            epoch,
                            inherited_id.take(),
                        )? {
                            committed_handoff = Some((text, id, redactions));
                        }
                    }
                    if let Some(old_id) = retire_old {
                        if !args.carry_summary {
                            self.clear_pending_handoff(old_id);
                        }
                        self.current_chat_host().invalidate_conversation_now(old_id);
                    }
                    Ok(())
                },
            )
            .await?
        {
            Some(id) => id,
            None => return Err(SWITCH_PRINCIPAL_CHANGED.into()),
        };
        let (handoff_summary, handoff_id, summary_redactions) = match committed_handoff {
            Some((text, id, redactions)) => (Some(text), Some(id), redactions),
            None => (None, None, 0),
        };
        drop(start_guard);
        Ok(PrepareSwitchResult {
            conversation_id,
            handoff_summary,
            handoff_id,
            summary_redactions,
        })
    }

    pub async fn shutdown(&self) -> bool {
        self.pending_handoffs.lock().clear();
        #[cfg(all(feature = "isolated-test", target_os = "macos"))]
        let exit_test_gate = self.exit_test_gate.lock().take();
        #[cfg(all(feature = "isolated-test", target_os = "macos"))]
        let exit_test_gated = exit_test_gate.is_some();
        #[cfg(all(feature = "isolated-test", target_os = "macos"))]
        if let Some(gate) = exit_test_gate {
            use std::io::Write;
            println!("shutdown-waiting");
            let _ = std::io::stdout().flush();
            if gate.await.is_err() {
                return false;
            }
        }
        let account_confirmed = self.accounts.shutdown().await;
        let confirmed = self.host.shutdown_all_confirmed().await && account_confirmed;
        #[cfg(all(feature = "isolated-test", target_os = "macos"))]
        if exit_test_gated {
            use std::io::Write;
            println!("shutdown-completed");
            let _ = std::io::stdout().flush();
        }
        confirmed
    }

    #[cfg(all(feature = "isolated-test", target_os = "macos"))]
    pub(crate) fn set_exit_test_gate(&self, gate: tokio::sync::oneshot::Receiver<()>) {
        *self.exit_test_gate.lock() = Some(gate);
    }

    #[cfg(all(feature = "isolated-test", target_os = "macos"))]
    pub(crate) async fn start_exit_test_sidecar(
        &self,
    ) -> Result<kaya_core::process::identity::ProcessIdentity, RuntimeError> {
        self.host.start_isolated_exit_test_sidecar().await
    }

    pub async fn shutdown_idle_domains(&self) -> Result<(), String> {
        if platform_isolation_supported() {
            self.host.shutdown_idle_domains().await;
            if let Some(chat) = self.accounts.current() {
                chat.shutdown_idle_domains().await;
            }
        }
        Ok(())
    }

    pub(crate) fn shutdown_blocking(&self) -> bool {
        let mut result = self.exit_shutdown_result.lock();
        if let Some(confirmed) = *result {
            return confirmed;
        }
        let confirmed = run_shutdown_until_complete(|| self.shutdown(), EXIT_SHUTDOWN_WARNING);
        if !confirmed {
            eprintln!("[codex-runtime] exit shutdown: process tree reclamation unconfirmed");
        }
        *result = Some(confirmed);
        confirmed
    }
}

/// 退出前等待实际完成；超时仅报告未知状态，绝不丢弃仍在运行的回收任务。
fn run_shutdown_until_complete<F, Fut>(make_future: F, warning: Duration) -> bool
where
    F: FnOnce() -> Fut + Send,
    Fut: std::future::Future<Output = bool> + Send,
{
    let wait = async move {
        let future = make_future();
        tokio::pin!(future);
        tokio::select! {
            result = &mut future => result,
            _ = tokio::time::sleep(warning) => {
                eprintln!("[codex-runtime] exit shutdown: timed out waiting; reclamation unknown, still waiting");
                future.await
            }
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(wait))
        }
        Ok(_) => std::thread::scope(|scope| {
            scope
                .spawn(move || tauri::async_runtime::block_on(wait))
                .join()
                .unwrap_or(false)
        }),
        Err(_) => tauri::async_runtime::block_on(wait),
    }
}

/// 在任意调用上下文（非 tokio 线程、多线程 runtime 或单线程 runtime）中执行有界停机，
/// 确保退出钩子永不因嵌套 `block_on` 或在 runtime 外构造 timer 而 panic，也永不被异常子进程无限挂死。
#[cfg(test)]
fn run_bounded_shutdown_async<F, Fut>(make_future: F, timeout: Duration) -> bool
where
    F: FnOnce() -> Fut + Send,
    Fut: std::future::Future<Output = ()> + Send,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                handle.block_on(async move {
                    tokio::time::timeout(timeout, make_future()).await.is_ok()
                })
            })
        }
        Ok(_) => std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    tauri::async_runtime::block_on(async move {
                        tokio::time::timeout(timeout, make_future()).await.is_ok()
                    })
                })
                .join()
                .unwrap_or(false)
        }),
        Err(_) => tauri::async_runtime::block_on(async move {
            tokio::time::timeout(timeout, make_future()).await.is_ok()
        }),
    }
}

#[cfg(test)]
fn run_bounded_shutdown(host: Arc<CodexRuntimeHost>, timeout: Duration) -> bool {
    run_bounded_shutdown_async(|| host.shutdown_all(), timeout)
}

/// 应用退出幂等停机钩子（`RunEvent::Exit` 与 `app_exit_after_merge` 共用）。
pub fn shutdown_on_exit<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(state) = app.try_state::<CodexRuntimeState>() {
        let _ = state.shutdown_blocking();
    }
}

#[derive(Serialize)]
pub struct SharedMemoryWire {
    cleanup_pending: bool,
    live: Option<kaya_core::chat_runtime::codex_host::SharedMemorySnapshot>,
    read_error: Option<&'static str>,
}

#[tauri::command]
pub async fn codex_shared_memory(
    include_summary: bool,
    state: State<'_, CodexRuntimeState>,
    auth: State<'_, crate::auth_tauri::AuthState>,
) -> Result<SharedMemoryWire, String> {
    use kaya_core::llm::scrub::{scrub_text, ScrubLevel};
    let owner = crate::auth_tauri::ChatPrincipal::capture(&auth, false).await?;
    let host = state.desktop_host_for_login(&auth, &owner).await?;
    let cleanup_pending =
        host.system_home_cleanup_pending(kaya_core::memory::scope::GLOBAL_SCOPE_KEY);
    let (mut live, read_error) = if include_summary && !cleanup_pending {
        match host.shared_memory_snapshot().await {
            Ok(value) => (value, None),
            Err(err) => (None, Some(err.code())),
        }
    } else {
        (None, None)
    };
    if let Some(status) = &mut live {
        status.summary = status
            .summary
            .take()
            .map(|s| scrub_text(&s, ScrubLevel::Strict).text);
    }
    if !owner.with_current(&auth, &mut || {}) {
        return Err("codex_runtime:route_revoked".into());
    }
    Ok(SharedMemoryWire {
        cleanup_pending,
        live,
        read_error,
    })
}

#[tauri::command]
pub async fn codex_clear_shared_memory(
    state: State<'_, CodexRuntimeState>,
    auth: State<'_, crate::auth_tauri::AuthState>,
) -> Result<(), String> {
    let owner = crate::auth_tauri::ChatPrincipal::capture(&auth, false).await?;
    let host = state.desktop_host_for_login(&auth, &owner).await?;
    state.clear_shared_memory(&host).await
}

#[tauri::command]
pub async fn codex_runtime_status(
    state: State<'_, CodexRuntimeState>,
    gateway: State<'_, GatewayTauriState>,
) -> Result<CodexRuntimeStatusWire, String> {
    Ok(state.status_async(&gateway).await)
}

#[tauri::command]
pub async fn codex_runtime_model_compatibility(
    state: State<'_, CodexRuntimeState>,
    gateway: State<'_, GatewayTauriState>,
) -> Result<Vec<CodexModelCompatibilityWire>, String> {
    state.model_compatibility_async(&gateway).await
}

pub(crate) fn is_builtin_provider_alias(provider_id: &str) -> bool {
    let trimmed = provider_id.trim();
    trimmed.eq_ignore_ascii_case("builtin")
        || trimmed == kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID
}

/// 原付费身份在等待期间被换号 / 失权 / 换环境时的固定拒绝文案。
pub(crate) const SWITCH_PRINCIPAL_CHANGED: &str = "entitlement: chat authorization changed";

pub(crate) async fn codex_runtime_prepare_switch_with_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &CodexRuntimeState,
    llm_state: &LLMState,
    auth_state: &crate::auth_tauri::AuthState,
    gateway: &GatewayTauriState,
    args: PrepareSwitchWireArgs,
) -> Result<PrepareSwitchResult, String> {
    if args.target_runtime != ChatRuntimeKind::Codex {
        return Err("codex_runtime:invalid_runtime".into());
    }
    let target_model = args
        .target_model
        .as_ref()
        .ok_or("codex_runtime:provider_required")?;
    let target_builtin = target_model.builtin
        || target_model
            .provider_id
            .as_deref()
            .is_some_and(is_builtin_provider_alias);
    let target_provider_id = if target_builtin {
        None
    } else {
        Some(
            target_model
                .provider_id
                .clone()
                .ok_or("codex_runtime:provider_required")?,
        )
    };
    let target_model_id = target_model.model_id.clone();
    // 非纯预检会签发新会话并可能读取 / 提交交接摘要:与 `llm_new_conversation`
    // 同口径强制付费门。必须在**第一个网关 await 之前**捕获同一份付费
    // 身份,否则等待期间换到另一个付费账号会拿到新账号的 principal。
    let principal = if args.validate_only {
        None
    } else {
        Some(crate::auth_tauri::ChatPrincipal::capture_paid(auth_state, "chat").await?)
    };
    let recover_gateway = || async {
        let _ = crate::gateway_tauri::recover_app_gateway_for_consumer(
            app,
            "codex_runtime_prepare_switch",
        )
        .await;
    };
    {
        if target_builtin {
            let region = auth_state.region();
            let staging = auth_state
                .staging
                .load(std::sync::atomic::Ordering::Relaxed);
            CodexRuntimeState::resolve_builtin_model_route(
                gateway,
                region,
                staging,
                &target_model_id,
                recover_gateway(),
            )
            .await?;
        } else {
            let provider_id = target_provider_id
                .as_deref()
                .ok_or("codex_runtime:provider_required")?;
            CodexRuntimeState::resolve_model_route(
                gateway,
                provider_id,
                &target_model_id,
                recover_gateway(),
            )
            .await?;
        }
    }
    if args.validate_only {
        return Ok(PrepareSwitchResult {
            conversation_id: args.old_conversation_id.unwrap_or_default(),
            handoff_summary: None,
            handoff_id: None,
            summary_redactions: 0,
        });
    }
    let principal =
        principal.expect("non-validate switch captured its paid principal before awaits");
    state
        .prepare_switch_gated(
            llm_state,
            PrepareSwitchArgs {
                old_conversation_id: args.old_conversation_id,
                target_runtime: args.target_runtime,
                carry_summary: args.carry_summary,
            },
            || principal.lock_current(auth_state),
        )
        .await
}

#[tauri::command]
pub async fn codex_runtime_prepare_switch(
    app: tauri::AppHandle,
    state: State<'_, CodexRuntimeState>,
    llm_state: State<'_, LLMState>,
    auth_state: State<'_, crate::auth_tauri::AuthState>,
    gateway: State<'_, GatewayTauriState>,
    args: PrepareSwitchWireArgs,
) -> Result<PrepareSwitchResult, String> {
    codex_runtime_prepare_switch_with_app(&app, &state, &llm_state, &auth_state, &gateway, args)
        .await
}

#[tauri::command]
pub async fn codex_runtime_shutdown_idle(
    state: State<'_, CodexRuntimeState>,
) -> Result<(), String> {
    state.shutdown_idle_domains().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Duration;

    use kaya_core::chat_runtime::CodexAvailability;
    use kaya_core::gateway::config;
    use kaya_core::gateway::consumer_capability::{issue_production_token, ConsumerKind};
    use kaya_core::gateway::state::{CatalogEntry, RouteAuth, RouteSnapshot};
    use kaya_core::llm::conversation::ConversationStore;
    use kaya_core::llm::policy::PolicyContext;
    use kaya_core::llm::scrub::ScrubLevel;
    use kaya_core::llm::search_config::SearchProvidersConfig;
    use kaya_core::llm::tool_registry::ToolRegistry;
    use kaya_core::llm::types::{ImageAttachment, Message, Role, ToolCall, ToolCallStatus};
    use kaya_core::process::identity::ProcessIdentity;
    use kaya_core::pty::{TerminalHistoryStore, TerminalWriterStore};

    const ASYNC_TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn make_llm_state(home: &Path) -> LLMState {
        let home_str = home.to_string_lossy().into_owned();
        let trusted = format!("{home_str}/.kaya");
        LLMState::new(
            ConversationStore::new(),
            ToolRegistry::new(),
            Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
            trusted.clone(),
            home_str.clone(),
            Arc::new(parking_lot::RwLock::new(SearchProvidersConfig::default())),
            None,
            PolicyContext {
                home: home_str.clone(),
                cwd: trusted,
                trusted_root: format!("{home_str}/.kaya"),
                restrict_sensitive_reads: false,
            },
            home_str,
            "/bin/zsh".to_string(),
            30,
            65536,
            Arc::new(HashMap::new()),
            TerminalHistoryStore::default(),
            TerminalWriterStore::new(),
            kaya_core::llm::control_grants::new_control_grant_store(),
            kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
        )
    }

    fn make_message(role: Role, content: &str) -> Message {
        Message {
            turn_identity: None,
            id: format!("m_{}", uuid::Uuid::new_v4().simple()),
            role,
            content: content.to_string(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            images: Vec::new(),
            created_at: 1,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn runtime_status_reports_exact_fail_closed_reason_code() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw =
                GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.status".into());

            // 1. 缺失 sidecar 二进制 -> sidecar_missing。
            let missing_path = tmp.path().join("missing-codex-app-server");
            let state_missing = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(missing_path),
                gw.consumer_bridge(),
            );
            let s_missing = state_missing.status(&gw);
            assert!(!s_missing.available);
            assert!(!s_missing.sidecar_verified);
            assert!(!s_missing.gateway_running);
            assert_eq!(s_missing.active_domains, 0);
            assert_eq!(s_missing.max_domains, MAX_ACTIVE_DOMAINS);
            assert_eq!(s_missing.pinned_version, PINNED_SIDECAR_VERSION);
            if platform_isolation_supported() {
                assert_eq!(s_missing.reason_code, "sidecar_missing");
                assert!(s_missing.platform_supported);
            } else {
                assert_eq!(s_missing.reason_code, "platform_unsupported");
                assert!(!s_missing.platform_supported);
            }

            // 2. 篡改 / 非钉死哈希二进制 -> sidecar_hash_mismatch。
            let tampered = tmp.path().join("tampered-codex-app-server");
            std::fs::write(&tampered, b"official-or-tampered-binary").expect("write tampered");
            let state_tampered = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tampered),
                gw.consumer_bridge(),
            );
            let s_tampered = state_tampered.status(&gw);
            assert!(!s_tampered.available);
            assert!(!s_tampered.sidecar_verified);
            if platform_isolation_supported() {
                assert_eq!(s_tampered.reason_code, "sidecar_hash_mismatch");
            } else {
                assert_eq!(s_tampered.reason_code, "platform_unsupported");
            }

            // 3. 校验非受支持平台优先级最高（纯函数全平台确定性覆盖）。
            let s_unsupported = build_runtime_status(false, Ok(()), true, 0, false);
            assert!(!s_unsupported.available);
            assert!(!s_unsupported.platform_supported);
            assert!(!s_unsupported.sidecar_verified);
            assert!(s_unsupported.gateway_running);
            assert_eq!(s_unsupported.reason_code, "platform_unsupported");

            // 4. 已验证 sidecar + 网关未运行 -> gateway_unavailable；
            //    启动网关监听后 -> ready。
            let state_verified = CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().to_path_buf(),
                gw.consumer_bridge(),
            );
            let s_gw_off = state_verified.status(&gw);
            if platform_isolation_supported() {
                assert!(!s_gw_off.available);
                assert!(s_gw_off.platform_supported);
                assert!(s_gw_off.sidecar_verified);
                assert!(!s_gw_off.gateway_running);
                assert_eq!(s_gw_off.reason_code, "gateway_unavailable");
            }

            gw.start_live_listener_for_test()
                .await
                .expect("start gateway test listener");
            let s_ready = state_verified.status(&gw);
            if platform_isolation_supported() {
                assert!(s_ready.available);
                assert!(s_ready.platform_supported);
                assert!(s_ready.sidecar_verified);
                assert!(s_ready.gateway_running);
                assert_eq!(s_ready.reason_code, "ready");
                assert_eq!(s_ready.pinned_version, PINNED_SIDECAR_VERSION);
            }
            gw.stop_live_listener_for_test().await;

            // 停机后立刻回落 gateway_unavailable。
            let s_after_stop = state_verified.status(&gw);
            if platform_isolation_supported() {
                assert!(!s_after_stop.available);
                assert!(!s_after_stop.gateway_running);
                assert_eq!(s_after_stop.reason_code, "gateway_unavailable");
            }
        })
        .await
        .expect("runtime_status test must complete within timeout");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_compatibility_marks_builtin_chatgpt_anthropic_responses_to_chat_and_deepseek() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let kaya_dir = tmp.path().join(".kaya");
            std::fs::create_dir_all(&kaya_dir).expect("mkdir .kaya");

            std::fs::write(
                kaya_dir.join("model-library.json"),
                serde_json::json!({
                    "version": 2,
                    "providers": [
                        {
                            "id": "p_deepseek",
                            "name": "DeepSeek",
                            "openai": {
                                "base_url": "https://api.deepseek.com/v1",
                                "wire": "responses",
                                "enabled": true
                            },
                            "models": [
                                { "id": "deepseek-v4.1-flash", "enabled": true },
                                { "id": "deepseek-disabled", "enabled": false }
                            ]
                        },
                        {
                            "id": "p_chatgpt",
                            "name": "ChatGPT",
                            "preset_id": "openai-chatgpt",
                            "auth_kind": "oauth",
                            "openai": {
                                "base_url": "https://chatgpt.com/backend-api/codex",
                                "wire": "responses",
                                "enabled": true
                            },
                            "models": [
                                { "id": "gpt-5.4", "enabled": true }
                            ]
                        },
                        {
                            "id": "p_anthropic",
                            "name": "Anthropic",
                            "anthropic": {
                                "base_url": "https://api.anthropic.com",
                                "enabled": true
                            },
                            "models": [
                                { "id": "claude-sonnet-4-5", "enabled": true }
                            ]
                        },
                        {
                            "id": "p_compat",
                            "name": "OpenAI Compat",
                            "openai": {
                                "base_url": "https://compat.example.com/v1",
                                "wire": "chat",
                                "enabled": true
                            },
                            "models": [
                                { "id": "qwen-max", "enabled": true }
                            ]
                        },
                        {
                            "id": "p_unverified",
                            "name": "Native Responses Other",
                            "openai": {
                                "base_url": "https://api.openai.com/v1",
                                "wire": "both",
                                "enabled": true
                            },
                            "models": [
                                { "id": "gpt-5.4-mini", "enabled": true }
                            ]
                        }
                    ]
                })
                .to_string(),
            )
            .expect("write model-library.json");

            let gw =
                GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.compat".into());
            let state = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tmp.path().join("unused-sidecar")),
                gw.consumer_bridge(),
            );

            // 场景 A：网关未启动（snap.catalog 为空）时仍须准确投影各模型兼容状态。
            let offline = state.model_compatibility(&gw);
            assert_eq!(
                offline.first(),
                Some(&CodexModelCompatibilityWire {
                    provider_id: "builtin".to_string(),
                    model_id: String::new(),
                    is_builtin: true,
                    status: ModelCompatibilityStatus::Limited,
                    reason_code: "adapter_responses_to_chat".to_string(),
                    usable_in_codex: true,
                }),
                "first entry must always be builtin limited-usable"
            );

            let find = |rows: &[CodexModelCompatibilityWire], pid: &str, mid: &str| {
                rows.iter()
                    .find(|r| r.provider_id == pid && r.model_id == mid)
                    .unwrap_or_else(|| panic!("missing compatibility entry {pid}:{mid}"))
                    .clone()
            };

            let ds_off = find(&offline, "p_deepseek", "deepseek-v4.1-flash");
            assert_eq!(ds_off.status, ModelCompatibilityStatus::Verified);
            assert_eq!(ds_off.reason_code, "verified_native_responses");
            assert!(ds_off.usable_in_codex);

            let ds_disabled = find(&offline, "p_deepseek", "deepseek-disabled");
            assert_eq!(ds_disabled.status, ModelCompatibilityStatus::Unsupported);
            assert_eq!(ds_disabled.reason_code, "model_disabled");
            assert!(!ds_disabled.usable_in_codex);

            let chatgpt_off = find(&offline, "p_chatgpt", "gpt-5.4");
            assert_eq!(chatgpt_off.status, ModelCompatibilityStatus::Unsupported);
            assert_eq!(chatgpt_off.reason_code, "chatgpt_subscription_unqualified");
            assert!(!chatgpt_off.usable_in_codex);

            let anth_off = find(&offline, "p_anthropic", "claude-sonnet-4-5");
            assert_eq!(anth_off.status, ModelCompatibilityStatus::Unsupported);
            assert_eq!(anth_off.reason_code, "anthropic_only_unsupported");
            assert!(!anth_off.usable_in_codex);

            let compat_off = find(&offline, "p_compat", "qwen-max");
            assert_eq!(compat_off.status, ModelCompatibilityStatus::Limited);
            assert_eq!(compat_off.reason_code, "adapter_responses_to_chat");
            assert!(compat_off.usable_in_codex);

            let unverified_off = find(&offline, "p_unverified", "gpt-5.4-mini");
            assert_eq!(unverified_off.status, ModelCompatibilityStatus::Unverified);
            assert_eq!(unverified_off.reason_code, "unverified_responses_model");
            assert!(unverified_off.usable_in_codex);

            // 场景 B：网关运行中且持有实时路由快照（含缺凭据模型）时精准反映凭据与切片。
            gw.start_live_listener_for_test()
                .await
                .expect("start gateway test listener");
            let mut catalog = HashMap::new();
            catalog.insert(
                "p_deepseek:deepseek-v4.1-flash".to_string(),
                CatalogEntry {
                    provider_id: "p_deepseek".to_string(),
                    model_id: "deepseek-v4.1-flash".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://api.deepseek.com/v1".to_string(),
                            model: "deepseek-v4.1-flash".to_string(),
                            api_key: Some("sk-live-deepseek".to_string()),
                            auth: RouteAuth::Bearer,
                            provider_id: "p_deepseek".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            adapter: None,
                            route_id: "p_deepseek:deepseek-v4.1-flash".to_string(),
                            alias: "deepseek".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..CatalogEntry::default()
                },
            );
            catalog.insert(
                "p_compat:qwen-max".to_string(),
                CatalogEntry {
                    provider_id: "p_compat".to_string(),
                    model_id: "qwen-max".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://compat.example.com/v1".to_string(),
                            model: "qwen-max".to_string(),
                            api_key: Some("sk-live-compat".to_string()),
                            auth: RouteAuth::Bearer,
                            provider_id: "p_compat".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            adapter: Some(AdapterKind::ResponsesToChat),
                            route_id: "p_compat:qwen-max".to_string(),
                            alias: "compat".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..CatalogEntry::default()
                },
            );
            catalog.insert(
                "p_unverified:gpt-5.4-mini".to_string(),
                CatalogEntry {
                    provider_id: "p_unverified".to_string(),
                    model_id: "gpt-5.4-mini".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://api.openai.com/v1".to_string(),
                            model: "gpt-5.4-mini".to_string(),
                            api_key: None,
                            auth: RouteAuth::Passthrough,
                            provider_id: "p_unverified".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            adapter: None,
                            route_id: "p_unverified:gpt-5.4-mini".to_string(),
                            alias: "unverified".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..CatalogEntry::default()
                },
            );
            catalog.insert(
                "p_anthropic:claude-sonnet-4-5".to_string(),
                CatalogEntry {
                    provider_id: "p_anthropic".to_string(),
                    model_id: "claude-sonnet-4-5".to_string(),
                    routes: [(
                        Protocol::Anthropic,
                        EntryRoute {
                            base_url: "https://api.anthropic.com".to_string(),
                            model: "claude-sonnet-4-5".to_string(),
                            api_key: Some("sk-ant-live".to_string()),
                            auth: RouteAuth::XApiKey,
                            provider_id: "p_anthropic".to_string(),
                            protocol: Some(Protocol::Anthropic),
                            adapter: None,
                            route_id: "p_anthropic:claude-sonnet-4-5".to_string(),
                            alias: "anth".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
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

            let online = state.model_compatibility(&gw);
            assert_eq!(
                find(&online, "p_deepseek", "deepseek-v4.1-flash").status,
                ModelCompatibilityStatus::Verified
            );
            assert_eq!(
                find(&online, "p_compat", "qwen-max").status,
                ModelCompatibilityStatus::Limited
            );
            let missing_cred = find(&online, "p_unverified", "gpt-5.4-mini");
            assert_eq!(missing_cred.status, ModelCompatibilityStatus::Unsupported);
            assert_eq!(missing_cred.reason_code, "credential_missing");
            assert!(!missing_cred.usable_in_codex);
            assert_eq!(
                find(&online, "p_anthropic", "claude-sonnet-4-5").reason_code,
                "anthropic_only_unsupported"
            );
            assert_eq!(
                find(&online, "p_chatgpt", "gpt-5.4").reason_code,
                "chatgpt_subscription_unqualified"
            );

            gw.stop_live_listener_for_test().await;
        })
        .await
        .expect("model_compatibility test must complete within timeout");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_switch_rejects_busy_conversation_and_produces_scrubbed_summary_when_idle() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw =
                GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.switch".into());
            let state = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tmp.path().join("missing-sidecar")),
                gw.consumer_bridge(),
            );
            let llm_state = make_llm_state(tmp.path());
            let old_conv = llm_state.conversations.create().await;

            // 构造包含敏感凭据、隐藏 reasoning、工具输出与图片的历史消息。
            let secret_key = "sk-proj-AAAABBBBCCCCDDDDEEEEFFFF11112222";
            let secret_email = "switch-secret@example.com";
            let mut user_msg = make_message(
                Role::User,
                &format!("请排查部署问题，旧 key 为 {secret_key}"),
            );
            user_msg.images.push(ImageAttachment {
                mime: "image/png".to_string(),
                data_base64: "RAW_IMAGE_DATA_MUST_NOT_LEAK".to_string(),
            });
            let mut assistant_msg = make_message(
                Role::Assistant,
                &format!("已定位问题，联系 {secret_email} 确认。"),
            );
            assistant_msg.reasoning = Some("SECRET_REASONING_MUST_NOT_LEAK".to_string());
            assistant_msg.tool_calls = Some(vec![ToolCall {
                id: "tc_1".to_string(),
                name: "run_shell".to_string(),
                args: serde_json::json!({"command": "env"}),
                status: ToolCallStatus::Done,
                output: Some("RAW_TOOL_OUTPUT_MUST_NOT_LEAK".to_string()),
                output_full: Some("RAW_TOOL_FULL_MUST_NOT_LEAK".to_string()),
                output_truncated: Some(false),
                redactions: None,
                error: None,
                started_at: 1,
                finished_at: Some(2),
            }]);
            let tool_msg = make_message(Role::Tool, "ROLE_TOOL_BODY_MUST_NOT_LEAK");

            append_visible_fixture(
                &llm_state,
                &old_conv,
                make_message(Role::System, "SYS_MUST_NOT_LEAK"),
            )
            .await;
            append_visible_fixture(&llm_state, &old_conv, user_msg).await;
            append_visible_fixture(&llm_state, &old_conv, assistant_msg).await;
            append_visible_fixture(&llm_state, &old_conv, tool_msg).await;

            llm_state
                .conversations
                .append_message(&old_conv, make_message(Role::User, "LEGACY_PRIVATE_ROW"))
                .await;
            llm_state
                .conversations
                .append_message(
                    &old_conv,
                    make_message(Role::Assistant, "HIDDEN_INLINE_ANSWER"),
                )
                .await;

            // 1. 当旧会话存在活跃 abort_flag（回合进行中）时必须 fail-closed 拒绝。
            let (tx, _rx) = tokio::sync::watch::channel(false);
            llm_state
                .abort_flags
                .lock()
                .await
                .insert(old_conv.clone(), Arc::new(tx));

            let busy_err = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(old_conv.clone()),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .expect_err("busy conversation must fail closed");
            assert_eq!(busy_err, "codex_runtime:turn_in_progress");

            // 2. 清除在途标志后，carry_summary=true 返回新会话 id 与严格脱敏的可见摘要。
            llm_state.abort_flags.lock().await.remove(&old_conv);
            let switched = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(old_conv.clone()),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .expect("idle switch should succeed");
            assert!(switched.conversation_id.starts_with("c_"));
            assert_ne!(switched.conversation_id, old_conv);
            assert!(switched.summary_redactions >= 2);
            let summary = switched
                .handoff_summary
                .expect("carry_summary=true should produce guarded summary");
            assert!(summary.contains("User: "));
            assert!(summary.contains("Assistant: "));
            assert!(!summary.contains("LEGACY_PRIVATE_ROW"));
            assert!(!summary.contains("HIDDEN_INLINE_ANSWER"));
            assert!(!summary.contains(secret_key));
            assert!(!summary.contains(secret_email));
            assert!(!summary.contains("SECRET_REASONING_MUST_NOT_LEAK"));
            assert!(!summary.contains("RAW_TOOL_OUTPUT_MUST_NOT_LEAK"));
            assert!(!summary.contains("RAW_TOOL_FULL_MUST_NOT_LEAK"));
            assert!(!summary.contains("ROLE_TOOL_BODY_MUST_NOT_LEAK"));
            assert!(!summary.contains("SYS_MUST_NOT_LEAK"));
            assert!(!summary.contains("RAW_IMAGE_DATA_MUST_NOT_LEAK"));

            // 3. carry_summary=false 不携带摘要，summary_redactions 为 0。
            let switched_no_summary = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(old_conv),
                        target_runtime: ChatRuntimeKind::Kaya,
                        carry_summary: false,
                    },
                )
                .await
                .expect("switch without summary should succeed");
            assert!(switched_no_summary.conversation_id.starts_with("c_"));
            assert_eq!(switched_no_summary.handoff_summary, None);
            assert_eq!(switched_no_summary.summary_redactions, 0);
        })
        .await
        .expect("prepare_switch test must complete within timeout");
    }

    #[test]
    fn wire_dtos_enforce_snake_case_and_match_codex_availability() {
        // Controller Ruling #4: PrepareSwitchArgs 拒绝 camelCase / 未知字段。
        assert!(
            serde_json::from_str::<PrepareSwitchArgs>(
                r#"{"oldConversationId":"c_1","targetRuntime":"codex","carrySummary":true}"#
            )
            .is_err(),
            "camelCase PrepareSwitchArgs must be rejected"
        );
        assert!(
            serde_json::from_str::<PrepareSwitchArgs>(
                r#"{"target_runtime":"codex","extra_field":1}"#
            )
            .is_err(),
            "unknown fields must be rejected"
        );
        let parsed: PrepareSwitchArgs = serde_json::from_str(
            r#"{"old_conversation_id":"c_abc","target_runtime":"codex","carry_summary":true}"#,
        )
        .expect("snake_case PrepareSwitchArgs must deserialize");
        assert_eq!(parsed.old_conversation_id.as_deref(), Some("c_abc"));
        assert_eq!(parsed.target_runtime, ChatRuntimeKind::Codex);
        assert!(parsed.carry_summary);

        let minimal: PrepareSwitchArgs =
            serde_json::from_str(r#"{"target_runtime":"kaya"}"#).expect("defaults must apply");
        assert_eq!(minimal.old_conversation_id, None);
        assert_eq!(minimal.target_runtime, ChatRuntimeKind::Kaya);
        assert!(!minimal.carry_summary);

        let result = PrepareSwitchResult {
            conversation_id: "c_1234".to_string(),
            handoff_summary: Some("User: hi".to_string()),
            handoff_id: Some("test-handoff-id".into()),
            summary_redactions: 1,
        };
        let result_json = serde_json::to_value(&result).unwrap();
        assert_eq!(result_json["conversation_id"], "c_1234");
        assert_eq!(result_json["handoff_summary"], "User: hi");
        assert_eq!(result_json["summary_redactions"], 1);

        // CodexRuntimeStatusWire 与 kaya_core::chat_runtime::CodexAvailability 字段逐字同形。
        let wire = CodexRuntimeStatusWire {
            available: true,
            reason_code: "ready".to_string(),
            platform_supported: true,
            sidecar_verified: true,
            gateway_running: true,
            active_domains: 1,
            max_domains: MAX_ACTIVE_DOMAINS,
            pinned_version: PINNED_SIDECAR_VERSION.to_string(),
            native_capabilities_enabled: false,
        };
        let wire_json = serde_json::to_string(&wire).unwrap();
        let core_avail: CodexAvailability = serde_json::from_str(&wire_json)
            .expect("status wire must deserialize as CodexAvailability");
        assert_eq!(core_avail.available, wire.available);
        assert_eq!(core_avail.reason_code, wire.reason_code);
        assert_eq!(core_avail.platform_supported, wire.platform_supported);
        assert_eq!(core_avail.sidecar_verified, wire.sidecar_verified);
        assert_eq!(core_avail.gateway_running, wire.gateway_running);
        assert_eq!(core_avail.active_domains, wire.active_domains);
        assert_eq!(core_avail.max_domains, wire.max_domains);
        assert_eq!(core_avail.pinned_version, wire.pinned_version);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resolve_turn_route_fails_closed_and_formats_kaya_alias() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.route".into());
            let state = CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().to_path_buf(),
                gw.consumer_bridge(),
            );

            // 网关未启动 -> fail-closed。
            let err_off = state
                .resolve_turn_route(&gw, "p_ds", "deepseek-v4.1-flash")
                .await
                .expect_err("must fail when gateway stopped");
            if platform_isolation_supported() {
                assert_eq!(err_off, "codex_runtime:gateway_unavailable");
            } else {
                assert_eq!(err_off, "codex_runtime:platform_unsupported");
            }

            if !platform_isolation_supported() {
                return;
            }

            let endpoint = gw
                .start_live_listener_for_test()
                .await
                .expect("start gateway test listener");

            // 顺带验证同源 consumer_bridge 准确同步实时端点、revision 与 grant 签发/撤销。
            let bridge = gw.consumer_bridge();
            assert_eq!(bridge.live_endpoint(), Some(endpoint));

            let mut catalog = HashMap::new();
            catalog.insert(
                "p_ds:deepseek-v4.1-flash".to_string(),
                CatalogEntry {
                    provider_id: "p_ds".to_string(),
                    model_id: "deepseek-v4.1-flash".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://api.deepseek.com/v1".to_string(),
                            model: "deepseek-v4.1-flash".to_string(),
                            api_key: Some("sk-secret".to_string()),
                            auth: RouteAuth::Bearer,
                            provider_id: "p_ds".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            adapter: None,
                            route_id: "p_ds:deepseek-v4.1-flash".to_string(),
                            alias: "deepseek-v4-1".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..CatalogEntry::default()
                },
            );
            catalog.insert(
                "p_compat:qwen-max".to_string(),
                CatalogEntry {
                    provider_id: "p_compat".to_string(),
                    model_id: "qwen-max".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://compat.example.com/v1".to_string(),
                            model: "qwen-max".to_string(),
                            api_key: Some("sk-compat".to_string()),
                            auth: RouteAuth::Bearer,
                            provider_id: "p_compat".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            adapter: Some(AdapterKind::ResponsesToChat),
                            route_id: "p_compat:qwen-max".to_string(),
                            alias: "qwen-compat".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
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

            let native = state
                .resolve_turn_route(&gw, "p_ds", "deepseek-v4.1-flash")
                .await
                .expect("native responses route must resolve");
            assert_eq!(native.provider_id, "p_ds");
            assert_eq!(native.model_id, "deepseek-v4.1-flash");
            assert_eq!(native.wire_model, "kaya/deepseek-v4-1");
            assert_eq!(native.protocol, Protocol::OpenAiResponses);
            assert_eq!(native.route_revision, gw.core.snapshot_revision());
            assert!(!native.is_limited_adapter);

            // 验证 bridge 签发预签发 token 并在停机后立即可见 live_endpoint == None。
            let token = issue_production_token();
            let issued = bridge
                .install_grant_with_token(
                    token,
                    ConsumerKind::CodexMainChat,
                    ProcessIdentity {
                        pid: 9901,
                        started_at: 12345,
                    },
                    native.route.clone(),
                    native.route_revision,
                    300,
                )
                .expect("bridge grant install must succeed");
            assert_eq!(issued.revision, native.route_revision);
            bridge.revoke_grant(&issued.token_key);

            let adapted = state
                .resolve_turn_route(&gw, "p_compat", "qwen-max")
                .await
                .expect("adapted ResponsesToChat route must resolve");
            assert_eq!(adapted.wire_model, "kaya/qwen-compat");
            assert!(adapted.is_limited_adapter);

            gw.stop_live_listener_for_test().await;
            assert_eq!(bridge.live_endpoint(), None);
        })
        .await
        .expect("resolve_turn_route test must complete within timeout");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_on_exit_is_idempotent_and_safe_across_runtime_contexts() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.exit".into());
            let app = tauri::test::mock_app();
            app.manage(CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tmp.path().join("missing")),
                gw.consumer_bridge(),
            ));

            // 1. 在 current_thread tokio runtime 内调用同步 shutdown_on_exit 绝不 panic 且幂等。
            assert!(
                run_bounded_shutdown(
                    app.state::<CodexRuntimeState>().host(),
                    EXIT_SHUTDOWN_WARNING,
                ),
                "current_thread bounded shutdown must complete cleanly without panicking"
            );
            shutdown_on_exit(app.handle());
            shutdown_on_exit(app.handle());
            assert!(
                *app.state::<CodexRuntimeState>().exit_shutdown_result.lock() == Some(true),
                "exit_shutdown_done must be set after shutdown_on_exit"
            );

            // 2. 在非 tokio 线程上调用同样安全完成。
            let tmp2 = tempfile::tempdir().expect("tempdir");
            let gw2 =
                GatewayTauriState::new(tmp2.path().to_path_buf(), "com.kaya.test.exit2".into());
            let state_sync = CodexRuntimeState::with_sidecar_override(
                tmp2.path().to_path_buf(),
                None,
                Some(tmp2.path().join("missing")),
                gw2.consumer_bridge(),
            );
            std::thread::spawn(move || {
                assert!(
                    run_bounded_shutdown(state_sync.host(), EXIT_SHUTDOWN_WARNING),
                    "non-tokio thread bounded shutdown must complete cleanly"
                );
                state_sync.shutdown_blocking();
                state_sync.shutdown_blocking();
            })
            .join()
            .expect("sync thread shutdown must not panic");
        })
        .await
        .expect("shutdown test must complete within timeout");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_on_exit_is_safe_inside_multi_thread_tokio_runtime() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw =
                GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.exit.mt".into());
            let state = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tmp.path().join("missing")),
                gw.consumer_bridge(),
            );
            assert!(
                run_bounded_shutdown(state.host(), EXIT_SHUTDOWN_WARNING),
                "multi_thread bounded shutdown must complete cleanly"
            );
            state.shutdown_blocking();
            state.shutdown_blocking();
            assert!(*state.exit_shutdown_result.lock() == Some(true));
        })
        .await
        .expect("multi_thread shutdown test must complete within timeout");
    }

    #[test]
    fn exit_waits_past_warning_for_real_shutdown_completion() {
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = run_shutdown_until_complete(
                || async move { release_rx.await.is_ok() },
                Duration::from_millis(20),
            );
            done_tx.send(result).unwrap();
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_err());
        release_tx.send(()).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        thread.join().unwrap();
    }

    #[test]
    fn run_bounded_shutdown_timeout_preserves_background_teardown_across_current_and_multi_thread()
    {
        async fn verify_in_current_runtime(label: &str) {
            let (release_tx, mut release_rx) = tokio::sync::watch::channel(false);
            let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
            let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
            let dropped_before_finish = Arc::new(AtomicBool::new(false));
            let finished = Arc::new(AtomicBool::new(false));

            let dropped_flag = Arc::clone(&dropped_before_finish);
            let finished_flag = Arc::clone(&finished);

            let completed_in_time = run_bounded_shutdown_async(
                move || async move {
                    let handle = tokio::runtime::Handle::current();
                    let (wait_tx, wait_rx) = tokio::sync::oneshot::channel::<()>();
                    handle.spawn(async move {
                        struct AbortDetect {
                            dropped_before_finish: Arc<AtomicBool>,
                            armed: bool,
                        }
                        impl Drop for AbortDetect {
                            fn drop(&mut self) {
                                if self.armed {
                                    self.dropped_before_finish.store(true, Ordering::SeqCst);
                                }
                            }
                        }
                        let mut guard = AbortDetect {
                            dropped_before_finish: dropped_flag,
                            armed: true,
                        };
                        let _ = started_tx.send(());
                        while !*release_rx.borrow() {
                            if release_rx.changed().await.is_err() {
                                break;
                            }
                        }
                        finished_flag.store(true, Ordering::SeqCst);
                        guard.armed = false;
                        let _ = done_tx.send(());
                        let _ = wait_tx.send(());
                    });
                    let _ = wait_rx.await;
                },
                Duration::from_millis(30),
            );

            assert!(
                !completed_in_time,
                "{label}: outer shutdown must hit bounded timeout while teardown is blocked"
            );
            tokio::time::timeout(Duration::from_secs(2), started_rx)
                .await
                .expect("started_rx must not time out")
                .expect("background teardown task must have started");
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(
                !dropped_before_finish.load(Ordering::SeqCst),
                "{label}: background teardown task must survive outer timeout without being aborted"
            );
            assert!(
                !finished.load(Ordering::SeqCst),
                "{label}: background teardown should still be waiting on release gate"
            );

            release_tx.send_replace(true);
            tokio::time::timeout(Duration::from_secs(2), done_rx)
                .await
                .expect("background teardown must finish after gate release")
                .expect("background teardown must complete rather than drop");
            assert!(finished.load(Ordering::SeqCst));
            assert!(!dropped_before_finish.load(Ordering::SeqCst));
        }

        let ct = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current_thread runtime");
        ct.block_on(verify_in_current_runtime("current_thread"));

        let mt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build multi_thread runtime");
        mt.block_on(verify_in_current_runtime("multi_thread"));
    }

    #[test]
    fn codex_runtime_commands_and_exit_hooks_are_wired_in_lib_rs() {
        let src = include_str!("lib.rs");
        for tail in [
            "status",
            "model_compatibility",
            "prepare_switch",
            "shutdown_idle",
        ] {
            let entry = format!("{}{}{}", "codex_runtime_tauri::codex_runtime_", tail, ",");
            assert!(
                src.contains(&entry),
                "codex_runtime_{tail} must be registered in invoke_handler!"
            );
        }
        let exit_hook = format!("{}{}", "codex_runtime_tauri::", "shutdown_on_exit");
        assert!(
            src.matches(&exit_hook).count() >= 2,
            "shutdown_on_exit must be wired in both RunEvent::Exit and app_exit_after_merge"
        );
        let command = src
            .split("pub async fn app_exit_after_merge(")
            .nth(1)
            .unwrap();
        let shutdown = command
            .find("codex_runtime_tauri::shutdown_on_exit(&app)")
            .unwrap();
        let writeback = command
            .find("gateway_tauri::gateway_writeback_on_exit(&app)")
            .unwrap();
        let exit = command.find("app.exit(0)").unwrap();
        assert!(
            shutdown < writeback && writeback < exit,
            "actual exit command must wait for shutdown before gateway writeback and app.exit"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_compatibility_ignores_stale_snapshot_after_gateway_stops() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let kaya_dir = tmp.path().join(".kaya");
            std::fs::create_dir_all(&kaya_dir).expect("mkdir .kaya");
            std::fs::write(
                kaya_dir.join("model-library.json"),
                serde_json::json!({
                    "version": 2,
                    "providers": [
                        {
                            "id": "p_ds",
                            "name": "DeepSeek",
                            "openai": {
                                "base_url": "https://api.deepseek.com/v1",
                                "wire": "responses",
                                "enabled": true
                            },
                            "models": [{ "id": "deepseek-v4.1-flash", "enabled": true }]
                        },
                        {
                            "id": "p_plain",
                            "name": "Plain Responses",
                            "openai": {
                                "base_url": "https://api.openai.com/v1",
                                "wire": "responses",
                                "enabled": true
                            },
                            "models": [{ "id": "gpt-5.4-mini", "enabled": true }]
                        }
                    ]
                })
                .to_string(),
            )
            .expect("write model-library.json");

            let gw =
                GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.stale-stop".into());
            let state = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tmp.path().join("missing")),
                gw.consumer_bridge(),
            );

            // 启动网关并注入一条缺凭据记录 + 一条带 ChatgptResponses 上游形态的历史快照。
            gw.start_live_listener_for_test()
                .await
                .expect("start gateway test listener");
            let mut catalog = HashMap::new();
            catalog.insert(
                "p_ds:deepseek-v4.1-flash".to_string(),
                CatalogEntry {
                    provider_id: "p_ds".to_string(),
                    model_id: "deepseek-v4.1-flash".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://api.deepseek.com/v1".to_string(),
                            model: "deepseek-v4.1-flash".to_string(),
                            api_key: None,
                            auth: RouteAuth::Passthrough,
                            provider_id: "p_ds".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            adapter: None,
                            route_id: "p_ds:deepseek-v4.1-flash".to_string(),
                            alias: "ds".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..CatalogEntry::default()
                },
            );
            catalog.insert(
                "p_plain:gpt-5.4-mini".to_string(),
                CatalogEntry {
                    provider_id: "p_plain".to_string(),
                    model_id: "gpt-5.4-mini".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://api.openai.com/v1".to_string(),
                            model: "gpt-5.4-mini".to_string(),
                            api_key: Some("sk-old".to_string()),
                            auth: RouteAuth::Bearer,
                            provider_id: "p_plain".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            adapter: None,
                            route_id: "p_plain:gpt-5.4-mini".to_string(),
                            alias: "plain".to_string(),
                            upstream_flavor: Some(
                                kaya_core::catalog::UpstreamFlavor::ChatgptResponses,
                            ),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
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

            // 在线时看到快照里的缺凭据与 ChatGPT flavor。
            let online = state.model_compatibility(&gw);
            let ds_on = online
                .iter()
                .find(|r| r.provider_id == "p_ds")
                .expect("p_ds online");
            assert_eq!(ds_on.reason_code, "credential_missing");
            let plain_on = online
                .iter()
                .find(|r| r.provider_id == "p_plain")
                .expect("p_plain online");
            assert_eq!(plain_on.reason_code, "chatgpt_subscription_unqualified");

            // 停止网关（注意 disable_listener 不清空 gw.core 的旧 RouteSnapshot）：
            // 停机后必须严格忽略陈旧快照，按最新库配置离线投影（§19）。
            gw.stop_live_listener_for_test().await;
            assert!(
                !gw.core.snapshot().catalog.is_empty(),
                "precondition: gw.core retains stale snapshot after stop"
            );

            let after_stop = state.model_compatibility(&gw);
            let ds_off = after_stop
                .iter()
                .find(|r| r.provider_id == "p_ds")
                .expect("p_ds after stop");
            assert_eq!(ds_off.status, ModelCompatibilityStatus::Verified);
            assert_eq!(ds_off.reason_code, "verified_native_responses");
            assert!(ds_off.usable_in_codex);

            let plain_off = after_stop
                .iter()
                .find(|r| r.provider_id == "p_plain")
                .expect("p_plain after stop");
            assert_eq!(plain_off.status, ModelCompatibilityStatus::Unverified);
            assert_eq!(plain_off.reason_code, "unverified_responses_model");
            assert!(plain_off.usable_in_codex);
        })
        .await
        .expect("stale snapshot test must complete within timeout");
    }

    #[test]
    fn model_compatibility_does_not_leak_local_flag_from_anthropic_or_shadowed_chat() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let kaya_dir = tmp.path().join(".kaya");
        std::fs::create_dir_all(&kaya_dir).expect("mkdir .kaya");
        std::fs::write(
            kaya_dir.join("model-library.json"),
            serde_json::json!({
                "version": 2,
                "providers": [
                    {
                        "id": "p_oauth_local_anth",
                        "name": "Remote OpenAI + Local Anthropic",
                        "auth_kind": "oauth",
                        "openai": {
                            "base_url": "https://api.deepseek.com/v1",
                            "wire": "responses",
                            "enabled": true
                        },
                        "anthropic": {
                            "base_url": "http://127.0.0.1:11434",
                            "enabled": true
                        },
                        "models": [{ "id": "deepseek-v4.1-flash", "enabled": true }]
                    },
                    {
                        "id": "p_oauth_shadowed_chat",
                        "name": "Remote OpenAI Chat + Shadowed Local Chat",
                        "auth_kind": "oauth",
                        "openai": {
                            "base_url": "https://compat.example.com/v1",
                            "wire": "chat",
                            "enabled": true
                        },
                        "chat": {
                            "base_url": "http://127.0.0.1:11434/v1",
                            "thinking": "auto",
                            "enabled": true
                        },
                        "models": [{ "id": "qwen-max", "enabled": true }]
                    },
                    {
                        "id": "p_local_chat_override",
                        "name": "Remote Responses + Local Chat",
                        "auth_kind": "oauth",
                        "openai": {
                            "base_url": "https://api.deepseek.com/v1",
                            "wire": "responses",
                            "enabled": true
                        },
                        "chat": {
                            "base_url": "http://127.0.0.1:11434/v1",
                            "thinking": "auto",
                            "enabled": true
                        },
                        "models": [{ "id": "llama-local", "enabled": true, "responses_via_chat": true }]
                    }
                ]
            })
            .to_string(),
        )
        .expect("write model-library.json");

        let gw =
            GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.local-leak".into());
        let state = CodexRuntimeState::with_sidecar_override(
            tmp.path().to_path_buf(),
            None,
            Some(tmp.path().join("missing")),
            gw.consumer_bridge(),
        );

        let rows = state.model_compatibility(&gw);
        let find = |pid: &str| {
            rows.iter()
                .find(|r| r.provider_id == pid)
                .unwrap_or_else(|| panic!("missing {pid}"))
                .clone()
        };

        // 两个远程 openai provider 无目录 OAuth allowlist：不得因本地 anthropic 或
        // 被 openai 遮蔽的本地 chat fallback 误判为本地免 key，必须返回 credential_missing。
        let anth_leak = find("p_oauth_local_anth");
        assert_eq!(anth_leak.status, ModelCompatibilityStatus::Unsupported);
        assert_eq!(anth_leak.reason_code, "credential_missing");
        assert!(!anth_leak.usable_in_codex);

        let chat_leak = find("p_oauth_shadowed_chat");
        assert_eq!(chat_leak.status, ModelCompatibilityStatus::Unsupported);
        assert_eq!(chat_leak.reason_code, "credential_missing");
        assert!(!chat_leak.usable_in_codex);

        // 显式走 Chat 时由本地端点承载 ResponsesToChat 切片，按本地免 key 放行。
        let local_chat = find("p_local_chat_override");
        assert_eq!(local_chat.status, ModelCompatibilityStatus::Limited);
        assert_eq!(local_chat.reason_code, "adapter_responses_to_chat");
        assert!(local_chat.usable_in_codex);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_compatibility_fails_closed_online_when_catalog_empty_or_entry_missing() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let kaya_dir = tmp.path().join(".kaya");
            std::fs::create_dir_all(&kaya_dir).expect("mkdir .kaya");
            std::fs::write(
                kaya_dir.join("model-library.json"),
                serde_json::json!({
                    "version": 2,
                    "providers": [
                        {
                            "id": "p_remote",
                            "name": "DeepSeek",
                            "openai": {
                                "base_url": "https://api.deepseek.com/v1",
                                "wire": "responses",
                                "enabled": true
                            },
                            "models": [{ "id": "deepseek-v4.1-flash", "enabled": true }]
                        },
                        {
                            "id": "p_local",
                            "name": "Local Ollama",
                            "openai": {
                                "base_url": "http://127.0.0.1:11434/v1",
                                "wire": "responses",
                                "enabled": true
                            },
                            "models": [{ "id": "qwen-local", "enabled": true }]
                        },
                        {
                            "id": "p_no_endpoint",
                            "name": "No Endpoint",
                            "models": [{ "id": "orphan-model", "enabled": true }]
                        }
                    ]
                })
                .to_string(),
            )
            .expect("write model-library.json");

            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.online-empty".into(),
            );
            let state = CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().to_path_buf(),
                gw.consumer_bridge(),
            );

            // 启动网关监听但保持 snap.catalog 为空（模拟 catalog_key_skipped 或快照未同步）。
            gw.start_live_listener_for_test()
                .await
                .expect("start gateway test listener");
            assert!(gw.core.snapshot().catalog.is_empty());

            let online = state.model_compatibility(&gw);
            let find = |pid: &str| {
                online
                    .iter()
                    .find(|r| r.provider_id == pid)
                    .unwrap_or_else(|| panic!("missing {pid}"))
                    .clone()
            };

            // 无论远程还是本地，只要在线且缺席于 snap.catalog，都必须 fail-closed（不可用），
            // 与 resolve_turn_route 拒绝保持一致，绝不放行成 usable_in_codex = true。
            let remote = find("p_remote");
            assert_eq!(remote.status, ModelCompatibilityStatus::Unsupported);
            assert_eq!(remote.reason_code, "credential_missing");
            assert!(!remote.usable_in_codex);

            let local = find("p_local");
            assert_eq!(local.status, ModelCompatibilityStatus::Unsupported);
            assert_eq!(local.reason_code, "credential_missing");
            assert!(!local.usable_in_codex);

            let orphan = find("p_no_endpoint");
            assert_eq!(orphan.status, ModelCompatibilityStatus::Unsupported);
            assert_eq!(orphan.reason_code, "no_responses_route");
            assert!(!orphan.usable_in_codex);

            if platform_isolation_supported() {
                assert!(state
                    .resolve_turn_route(&gw, "p_remote", "deepseek-v4.1-flash")
                    .await
                    .is_err());
                assert!(state
                    .resolve_turn_route(&gw, "p_local", "qwen-local")
                    .await
                    .is_err());
            }

            gw.stop_live_listener_for_test().await;
        })
        .await
        .expect("online empty catalog test must complete within timeout");
    }

    #[test]
    fn verify_sidecar_uses_startup_resolved_single_source_of_truth() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let gw = GatewayTauriState::new(
            tmp.path().to_path_buf(),
            "com.kaya.test.sidecar-ssot".into(),
        );

        // 场景 A：启动期目标路径不存在（host 拿到 None）→ 事后创建文件也不得使 status 漂移。
        let res_dir_a = tmp.path().join("res-a");
        let late_override = tmp.path().join("late-sidecar");
        let state_none = CodexRuntimeState::with_sidecar_override(
            tmp.path().to_path_buf(),
            Some(res_dir_a.clone()),
            Some(late_override.clone()),
            gw.consumer_bridge(),
        );
        assert!(state_none.sidecar_binary.is_none());

        std::fs::write(&late_override, b"late-tampered").expect("write late override");
        let bundled_a = res_dir_a.join("codex-app-server").join("codex-app-server");
        std::fs::create_dir_all(bundled_a.parent().unwrap()).expect("mkdir res-a");
        std::fs::write(&bundled_a, b"late-bundled").expect("write late bundled");

        let s_none = state_none.status(&gw);
        if platform_isolation_supported() {
            assert_eq!(s_none.reason_code, "sidecar_missing");
            assert!(!s_none.sidecar_verified);
        } else {
            assert_eq!(s_none.reason_code, "platform_unsupported");
        }

        let no_override = CodexRuntimeState::with_sidecar_override(
            tmp.path().to_path_buf(),
            Some(res_dir_a.clone()),
            None,
            gw.consumer_bridge(),
        );
        assert!(
            no_override.sidecar_binary.is_none(),
            "已有包资源不能成为程序入口"
        );
        // 场景 B：启动期锁定候选路径后，若 resource_dir 事后冒出另一文件，
        // 仍校验启动期锁定的单一路径；而锁定文件本身被移除时立即失效为 sidecar_missing。
        let latched_path = tmp.path().join("latched-sidecar");
        std::fs::write(&latched_path, b"initial-bad-bytes").expect("write latched");
        let state_latched = CodexRuntimeState::with_sidecar_override(
            tmp.path().to_path_buf(),
            Some(res_dir_a),
            Some(latched_path.clone()),
            gw.consumer_bridge(),
        );
        assert_eq!(
            state_latched.sidecar_binary.as_deref(),
            Some(latched_path.as_path())
        );
        if platform_isolation_supported() {
            assert_eq!(
                state_latched.status(&gw).reason_code,
                "sidecar_hash_mismatch"
            );
        }
        std::fs::remove_file(&latched_path).expect("remove latched");
        if platform_isolation_supported() {
            assert_eq!(state_latched.status(&gw).reason_code, "sidecar_missing");
        }
    }

    #[test]
    fn prepare_switch_result_debug_redacts_handoff_summary() {
        let some_res = PrepareSwitchResult {
            conversation_id: "c_dbg_1".to_string(),
            handoff_summary: Some("PRIVATE_SWITCH_SUMMARY_BODY".to_string()),
            handoff_id: Some("test-handoff-id".into()),
            summary_redactions: 3,
        };
        let some_dbg = format!("{some_res:?}");
        assert!(!some_dbg.contains("PRIVATE_SWITCH_SUMMARY_BODY"));
        assert!(some_dbg.contains("<redacted>"));
        assert!(some_dbg.contains("handoff_summary_len"));

        let none_res = PrepareSwitchResult {
            conversation_id: "c_dbg_2".to_string(),
            handoff_summary: None,
            handoff_id: None,
            summary_redactions: 0,
        };
        let none_dbg = format!("{none_res:?}");
        assert!(none_dbg.contains("handoff_summary: None"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resolve_turn_route_waits_for_boot_settle_and_preserves_gateway_owner_blocked() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            if !platform_isolation_supported() {
                return;
            }
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = std::sync::Arc::new(GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.r1_5_route".into(),
            ));
            let state = std::sync::Arc::new(CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().to_path_buf(),
                gw.consumer_bridge(),
            ));

            // 1. 模拟 boot 尚未收敛时，resolve_turn_route_with_settle 必须等待收敛完成再检查 live_endpoint。
            let (settle_tx, mut settle_rx) = tokio::sync::watch::channel(false);
            let gw_c = std::sync::Arc::clone(&gw);
            let state_c = std::sync::Arc::clone(&state);
            let waiter = tokio::spawn(async move {
                state_c
                    .resolve_turn_route_with_settle(
                        &gw_c,
                        "p_ds",
                        "deepseek-v4.1-flash",
                        async move {
                            while !*settle_rx.borrow_and_update() {
                                if settle_rx.changed().await.is_err() {
                                    break;
                                }
                            }
                        },
                    )
                    .await
            });
            tokio::task::yield_now().await;
            assert!(
                !waiter.is_finished(),
                "must wait for boot settle before checking endpoint"
            );

            gw.start_live_listener_for_test()
                .await
                .expect("start gateway listener");
            let mut catalog = HashMap::new();
            catalog.insert(
                "p_ds:deepseek-v4.1-flash".to_string(),
                CatalogEntry {
                    provider_id: "p_ds".to_string(),
                    model_id: "deepseek-v4.1-flash".to_string(),
                    routes: [(
                        Protocol::OpenAiResponses,
                        EntryRoute {
                            base_url: "https://api.deepseek.com/v1".to_string(),
                            model: "deepseek-v4.1-flash".to_string(),
                            api_key: Some("sk-secret".to_string()),
                            auth: RouteAuth::Bearer,
                            provider_id: "p_ds".to_string(),
                            protocol: Some(Protocol::OpenAiResponses),
                            adapter: None,
                            route_id: "p_ds:deepseek-v4.1-flash".to_string(),
                            alias: "ds".to_string(),
                            ..EntryRoute::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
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
            let _ = settle_tx.send(true);
            let resolved = waiter
                .await
                .expect("waiter join")
                .expect("route must resolve once boot settles");
            assert_eq!(resolved.wire_model, "kaya/ds");

            // 2. 停机且存在异 variant 活跃 owner 时，必须透传 gateway_owner_blocked:<variant>。
            gw.stop_live_listener_for_test().await;
            match config::claim_owner(tmp.path(), "com.kaya.other", 19739) {
                config::OwnerClaim::Acquired => {}
                other => panic!("unexpected owner claim: {other:?}"),
            }
            let err_blocked = state
                .resolve_turn_route(&gw, "p_ds", "deepseek-v4.1-flash")
                .await
                .expect_err("foreign owner must fail closed with gateway_owner_blocked");
            assert_eq!(err_blocked, "gateway_owner_blocked:com.kaya.other");
        })
        .await
        .expect("resolve_turn_route boot settle + owner blocked test timed out");
    }

    #[cfg(unix)]
    #[test]
    fn status_canonicalizes_symlink_consistent_with_for_domain() {
        use std::os::unix::fs::symlink;
        if !platform_isolation_supported() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let gw = GatewayTauriState::new(
            tmp.path().to_path_buf(),
            "com.kaya.test.symlink-status".into(),
        );

        let tampered_target = tmp.path().join("tampered-target");
        std::fs::write(&tampered_target, b"tampered-bytes").expect("write tampered target");
        let tampered_link = tmp.path().join("tampered-link");
        symlink(&tampered_target, &tampered_link).expect("symlink tampered");
        let state_tampered = CodexRuntimeState::with_sidecar_override(
            tmp.path().to_path_buf(),
            None,
            Some(tampered_link),
            gw.consumer_bridge(),
        );
        assert_eq!(
            state_tampered.status(&gw).reason_code,
            "sidecar_hash_mismatch"
        );

        let dangling_link = tmp.path().join("dangling-link");
        symlink(tmp.path().join("nonexistent"), &dangling_link).expect("symlink dangling");
        let state_dangling = CodexRuntimeState::with_sidecar_override(
            tmp.path().to_path_buf(),
            None,
            Some(dangling_link),
            gw.consumer_bridge(),
        );
        assert_eq!(state_dangling.status(&gw).reason_code, "sidecar_missing");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_idle_domains_completes_cleanly() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.shutdown-idle".into(),
            );
            let state = CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().to_path_buf(),
                gw.consumer_bridge(),
            );
            state
                .shutdown_idle_domains()
                .await
                .expect("shutdown_idle_domains must succeed cleanly");
        })
        .await
        .expect("shutdown_idle_domains test must complete within timeout");
    }

    #[test]
    fn codex_runtime_status_and_compat_commands_are_async() {
        fn assert_async_command<F, Fut, A, B, Out>(_: F)
        where
            F: Fn(A, B) -> Fut,
            Fut: std::future::Future<Output = Out>,
        {
        }
        assert_async_command(codex_runtime_status);
        assert_async_command(codex_runtime_model_compatibility);
    }

    #[cfg(unix)]
    #[test]
    fn system_installation_verification_follows_an_atomic_launcher_replacement() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let previous = root.join("version-a");
        let next = root.join("version-b");
        let launcher = root.join("codex");
        let replacement = root.join("next-launcher");
        std::fs::write(&previous, b"a").unwrap();
        std::fs::write(&next, b"bb").unwrap();
        symlink(&previous, &launcher).unwrap();
        symlink(&next, &replacement).unwrap();
        let cache = Mutex::new(None);
        let resolve = || std::fs::canonicalize(&launcher).map_err(|_| RuntimeError::SidecarMissing);
        let mut inspected = Vec::new();
        let version = verify_system_installation_with(&cache, resolve, |path| {
            let file = std::fs::File::open(path).unwrap();
            inspected.push(path.to_owned());
            if path == previous {
                std::fs::rename(&replacement, &launcher).unwrap();
                Ok(("fixture-a".into(), file.metadata().unwrap()))
            } else {
                Ok(("fixture-b".into(), file.metadata().unwrap()))
            }
        });
        assert_eq!(version, Ok("fixture-b".to_string()));
        assert_eq!(inspected, vec![previous, next.clone()]);
        assert_eq!(cache.lock().as_ref().unwrap().0.canonical_path, next);
        assert_eq!(
            verify_system_installation_with(&cache, resolve, |_| panic!(
                "unchanged file was rehashed"
            )),
            Ok("fixture-b".to_string())
        );
        std::fs::remove_file(&launcher).unwrap();
        assert_eq!(
            verify_system_installation_with(&cache, resolve, |_| panic!(
                "missing launcher was hashed"
            )),
            Err(RuntimeError::SidecarMissing)
        );
        assert!(cache.lock().is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn status_async_offloads_verification_and_deduplicates_concurrent_calls() {
        if !platform_isolation_supported() {
            return;
        }
        for cancel_first in [false, true] {
            tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
                let tmp = tempfile::tempdir().expect("tempdir");
                let sidecar_path = tmp.path().join("fake-sidecar");
                std::fs::write(&sidecar_path, b"sidecar-v1").expect("write sidecar");

                let gw = Arc::new(GatewayTauriState::new(
                    tmp.path().to_path_buf(),
                    "com.kaya.test.status-async".into(),
                ));

                let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
                let entered_tx = Arc::new(parking_lot::Mutex::new(Some(entered_tx)));
                let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
                let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

                let calls_hook = Arc::clone(&calls);
                let entered_hook = Arc::clone(&entered_tx);
                let release_hook = Arc::clone(&release_rx);
                let mut state = CodexRuntimeState::with_sidecar_override(
                    tmp.path().to_path_buf(),
                    None,
                    Some(sidecar_path.clone()),
                    gw.consumer_bridge(),
                );
                state.set_sidecar_verifier_for_test(Arc::new(move |_path: &Path| {
                    let n = calls_hook.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        if let Some(tx) = entered_hook.lock().take() {
                            let _ = tx.send(());
                        }
                        let _ = release_hook.lock().unwrap().recv();
                    }
                    Ok("verified".to_string())
                }));
                let state = Arc::new(state);

                let s1 = Arc::clone(&state);
                let g1 = Arc::clone(&gw);
                let t1 = tokio::spawn(async move { s1.status_async(&g1).await });

                // 若 verify_sidecar 阻塞在 current_thread 上，此处必死锁超时；
                // 收到 entered 信号证明校验已在独立阻塞线程运行，主/事件线程未卡住。
                tokio::time::timeout(Duration::from_secs(2), entered_rx)
                    .await
                    .expect("status_async must offload verification off current_thread")
                    .expect("entered channel");

                if cancel_first {
                    t1.abort();
                    tokio::task::yield_now().await;
                }

                let s2 = Arc::clone(&state);
                let g2 = Arc::clone(&gw);
                let t2 = tokio::spawn(async move { s2.status_async(&g2).await });

                tokio::time::sleep(Duration::from_millis(30)).await;
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    1,
                    "concurrent status_async calls must singleflight instead of double-hashing"
                );

                release_tx.send(()).expect("release verifier");
                let r1 = t1.await;
                let r2 = t2.await.expect("t2 join");
                if cancel_first {
                    assert!(r1.unwrap_err().is_cancelled());
                } else {
                    assert!(r1.unwrap().sidecar_verified);
                }
                assert!(r2.sidecar_verified);
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    1,
                    "second caller must hit cached verified_stamp after first completes"
                );

                // 磁盘文件内容变更后 stamp 失效，必须触发重新校验。
                std::fs::write(&sidecar_path, b"sidecar-v2-longer").expect("update sidecar");
                let r3 = state.status_async(&gw).await;
                assert!(r3.sidecar_verified);
                assert_eq!(calls.load(Ordering::SeqCst), 2);
            })
            .await
            .expect("status_async test must complete within timeout");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prewarm_populates_verified_stamp_for_instant_status_async() {
        if !platform_isolation_supported() {
            return;
        }
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let sidecar_path = tmp.path().join("prewarm-sidecar");
            std::fs::write(&sidecar_path, b"prewarm-bytes").expect("write sidecar");

            let gw =
                GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.prewarm".into());
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let calls_hook = Arc::clone(&calls);

            let mut state = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(sidecar_path),
                gw.consumer_bridge(),
            );
            state.set_sidecar_verifier_for_test(Arc::new(move |_path: &Path| {
                calls_hook.fetch_add(1, Ordering::SeqCst);
                Ok("verified".to_string())
            }));

            state.prewarm_sidecar_once().await;
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            let st = state.status_async(&gw).await;
            assert!(st.sidecar_verified);
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "status_async after prewarm must hit cache with zero extra hashing"
            );
        })
        .await
        .expect("prewarm test must complete within timeout");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_compatibility_async_matches_sync_projection() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.compat-async".into(),
            );
            let state = CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().to_path_buf(),
                gw.consumer_bridge(),
            );
            let sync_rows = state.model_compatibility(&gw);
            let async_rows = state
                .model_compatibility_async(&gw)
                .await
                .expect("model_compatibility_async must succeed");
            assert_eq!(async_rows, sync_rows);
            assert_eq!(async_rows[0].provider_id, "builtin");
        })
        .await
        .expect("model_compatibility_async test must complete within timeout");
    }

    async fn append_visible_fixture(
        llm: &LLMState,
        id: &str,
        message: kaya_core::llm::types::Message,
    ) {
        append_visible_at_epoch(llm, id, message, 0).await;
    }

    async fn append_visible_at_epoch(llm: &LLMState, id: &str, message: Message, epoch: u64) {
        let visible = message.content.clone();
        let turn = llm.conversations.for_codex_chat(&["source"]);
        turn.bind_handoff_erasure_epoch(epoch);
        assert!(
            turn.append_messages_with_scope_for_turn(
                id,
                vec![(message, Some(visible))],
                kaya_core::memory::types::MemoryScope::Unbound,
                None,
                || Some(()),
            )
            .await
        );
    }

    async fn desktop_handoff_state(home: &Path, gw: &GatewayTauriState) -> CodexRuntimeState {
        let runtime = CodexRuntimeState::new(home.into(), gw.consumer_bridge());
        runtime
            .accounts
            .desktop_for_control(&runtime.host, home)
            .await
            .unwrap();
        runtime
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prepare_switch_cold_start_checks_persisted_handoff_before_login_and_after_clear() {
        use kaya_core::memory::{lease::ScopeAuthorityStore, scope::GLOBAL_SCOPE_KEY};
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let gw = GatewayTauriState::new(home.into(), "com.kaya.test.cold-switch".into());
        let before = CodexRuntimeState::new(home.into(), gw.consumer_bridge());
        let desktop = before.host().for_desktop(home.join(".kaya")).unwrap();
        let root = desktop.desktop_memory_root().unwrap().to_owned();
        let history = home.join(".kaya/conversations");
        std::fs::create_dir_all(&history).unwrap();
        let mut llm = make_llm_state(home);
        llm.conversations = ConversationStore::new_persistent(history.clone()).await;
        let writer = llm.conversations.spawn_persistence_writer();
        let source = llm.conversations.create().await;
        append_visible_fixture(&llm, &source, make_message(Role::User, "before-clear")).await;
        let epoch = ScopeAuthorityStore::open_or_init(&root, GLOBAL_SCOPE_KEY)
            .unwrap()
            .advance(true)
            .unwrap()
            .native_home_erasure_epoch;
        append_visible_at_epoch(
            &llm,
            &source,
            make_message(Role::User, "after-clear"),
            epoch,
        )
        .await;
        drop(llm);
        writer.await.unwrap();
        drop(desktop);
        drop(before);

        // 真实模板尚无账号宿主，也没有等后台首次回收；直接从重启后的显示记录切换。
        let runtime = CodexRuntimeState::new(home.into(), gw.consumer_bridge());
        let mut llm = make_llm_state(home);
        llm.conversations = ConversationStore::new_persistent(history).await;
        let switch = |id: &str| PrepareSwitchArgs {
            old_conversation_id: Some(id.into()),
            target_runtime: ChatRuntimeKind::Codex,
            carry_summary: true,
        };
        let first = runtime.prepare_switch(&llm, switch(&source)).await.unwrap();
        assert_eq!(first.handoff_summary.as_deref(), Some("User: after-clear"));
        assert!(runtime.accounts.current().is_none());
        let lock = std::fs::File::open(
            root.join("scopes")
                .join(GLOBAL_SCOPE_KEY)
                .join("authority.lock"),
        )
        .unwrap();
        lock.try_lock().unwrap();
        assert_eq!(
            runtime
                .prepare_switch(&llm, switch(&first.conversation_id))
                .await
                .unwrap_err(),
            "codex_runtime:system_config_unverified"
        );
        lock.unlock().unwrap();
        let retry = runtime
            .prepare_switch(&llm, switch(&first.conversation_id))
            .await
            .unwrap();
        assert_eq!(retry.handoff_id, first.handoff_id);
        assert_eq!(retry.handoff_summary, first.handoff_summary);
        let control = runtime
            .accounts
            .desktop_for_control(&runtime.host, home)
            .await
            .unwrap();
        runtime.clear_shared_memory(&control).await.unwrap();
        assert!(runtime.pending_handoff(&retry.conversation_id).is_none());
        let cleared = runtime.prepare_switch(&llm, switch(&source)).await.unwrap();
        assert!(cleared.handoff_summary.is_none());
        assert_eq!(llm.conversations.messages(&source).await.len(), 2);
        assert!(runtime.accounts.current().is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_switch_preserves_handoff_across_consecutive_bidirectional_switches_and_never_persists(
    ) {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw_home = tmp.path().join("gw-home");
            std::fs::create_dir_all(&gw_home).expect("mkdir gw_home");
            let runtime_home = tmp.path().join("runtime-home");
            let gw = GatewayTauriState::new(gw_home, "com.kaya.test.switch-chain".into());
            let state = CodexRuntimeState::with_sidecar_override(
                runtime_home.clone(),
                None,
                Some(tmp.path().join("missing-sidecar")),
                gw.consumer_bridge(),
            );
            let llm_state = make_llm_state(&runtime_home);

            // 1. Kaya -> Codex -> Kaya -> Codex（3 跳连续切换，中间无普通回合）
            let secret_key = "sk-proj-AAAABBBBCCCCDDDDEEEEFFFF99998888";
            let c1 = llm_state.conversations.create().await;
            append_visible_fixture(
                &llm_state,
                &c1,
                make_message(
                    Role::User,
                    &format!("排查部署回滚步骤，旧 key {secret_key}"),
                ),
            )
            .await;
            append_visible_fixture(
                &llm_state,
                &c1,
                make_message(Role::Assistant, "已整理回滚清单。"),
            )
            .await;

            let hop1 = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(c1),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .expect("hop 1 Kaya -> Codex must succeed");
            let s1 = hop1
                .handoff_summary
                .clone()
                .expect("hop 1 must produce guarded summary");
            assert!(s1.contains("排查部署回滚步骤"));
            assert!(s1.contains("已整理回滚清单"));
            assert!(!s1.contains(secret_key));
            assert!(hop1.summary_redactions >= 1);
            assert!(llm_state
                .conversations
                .messages(&hop1.conversation_id)
                .await
                .is_empty());

            // pending_handoffs 的 Debug 输出必须脱敏正文。
            let queue_dbg = format!("{:?}", &*state.pending_handoffs.lock());
            assert!(!queue_dbg.contains("排查部署回滚步骤"));
            assert!(!queue_dbg.contains("已整理回滚清单"));
            assert!(queue_dbg.contains("<redacted>"));

            let hop2 = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(hop1.conversation_id),
                        target_runtime: ChatRuntimeKind::Kaya,
                        carry_summary: true,
                    },
                )
                .await
                .expect("hop 2 Codex -> Kaya without normal turn must succeed");
            assert_eq!(hop2.handoff_summary.as_deref(), Some(s1.as_str()));
            assert_eq!(hop2.summary_redactions, hop1.summary_redactions);

            let hop3 = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(hop2.conversation_id),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .expect("hop 3 Kaya -> Codex without normal turn must succeed");
            assert_eq!(hop3.handoff_summary.as_deref(), Some(s1.as_str()));
            assert_eq!(hop3.summary_redactions, hop1.summary_redactions);

            // 2. Codex -> Kaya -> Codex 反向连续切换（中间无普通回合）
            let codex_c1 = llm_state.conversations.create().await;
            append_visible_fixture(
                &llm_state,
                &codex_c1,
                make_message(Role::User, "分析 Codex 上下文日志"),
            )
            .await;
            append_visible_fixture(
                &llm_state,
                &codex_c1,
                make_message(Role::Assistant, "已定位异常行号。"),
            )
            .await;

            let rev_hop1 = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(codex_c1),
                        target_runtime: ChatRuntimeKind::Kaya,
                        carry_summary: true,
                    },
                )
                .await
                .expect("Codex -> Kaya must succeed");
            let s_rev = rev_hop1
                .handoff_summary
                .clone()
                .expect("Codex -> Kaya must produce summary");
            assert!(s_rev.contains("分析 Codex 上下文日志"));

            let rev_hop2 = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(rev_hop1.conversation_id),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .expect("Kaya -> Codex without normal turn must preserve summary");
            assert_eq!(rev_hop2.handoff_summary.as_deref(), Some(s_rev.as_str()));
            assert_eq!(rev_hop2.summary_redactions, rev_hop1.summary_redactions);

            // 3. 纯内存：整个连续切换流程不得在 runtime_home 磁盘写入任何文件，
            //    且重建状态后不会从磁盘恢复任何待交接摘要。
            assert!(
                !runtime_home.exists(),
                "pending_handoffs must never persist to disk under runtime_home"
            );
            let restarted = CodexRuntimeState::with_sidecar_override(
                runtime_home,
                None,
                Some(tmp.path().join("missing-sidecar")),
                gw.consumer_bridge(),
            );
            let after_restart = restarted
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(hop3.conversation_id),
                        target_runtime: ChatRuntimeKind::Kaya,
                        carry_summary: true,
                    },
                )
                .await
                .expect("switch on restarted state");
            assert_eq!(after_restart.handoff_summary, None);
            assert_eq!(after_restart.summary_redactions, 0);
        })
        .await
        .expect("consecutive switch chain test must complete within timeout");
    }

    #[tokio::test]
    async fn handoff_survives_partial_response_failure_until_retry_commits() {
        use kaya_core::memory::types::MemoryScope;
        let tmp = tempfile::tempdir().unwrap();
        let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.retry".into());
        let state = CodexRuntimeState::new(tmp.path().into(), gw.consumer_bridge());
        let llm_state = make_llm_state(tmp.path());
        let source = llm_state.conversations.create().await;
        append_visible_fixture(
            &llm_state,
            &source,
            make_message(kaya_core::llm::types::Role::User, "RETRY_ORIGINAL_SOURCE"),
        )
        .await;
        let prepared = state
            .prepare_switch(
                &llm_state,
                PrepareSwitchArgs {
                    old_conversation_id: Some(source),
                    target_runtime: ChatRuntimeKind::Codex,
                    carry_summary: true,
                },
            )
            .await
            .unwrap();
        let conversation = &prepared.conversation_id;
        let (first, queue) = state
            .claim_handoff(
                conversation,
                "first",
                Some(&MemoryScope::Unbound),
                &tokio::sync::watch::channel(false).1,
            )
            .unwrap();
        assert!(CodexRuntimeState::accept_handoff(
            &queue,
            conversation,
            &first.id,
            "first"
        ));
        let (retry, _) = state
            .claim_handoff(
                conversation,
                "retry",
                Some(&MemoryScope::Unbound),
                &tokio::sync::watch::channel(false).1,
            )
            .unwrap();
        assert_eq!(retry.summary.text, "User: RETRY_ORIGINAL_SOURCE");
        CodexRuntimeState::commit_handoff(&queue, conversation, &first.id, "first");
        assert!(state.pending_handoff(conversation).is_some());
        assert!(CodexRuntimeState::accept_handoff(
            &queue,
            conversation,
            &retry.id,
            "retry"
        ));
        CodexRuntimeState::commit_handoff(&queue, conversation, &retry.id, "retry");
        assert!(state
            .claim_handoff(
                conversation,
                "third",
                Some(&MemoryScope::Unbound),
                &tokio::sync::watch::channel(false).1
            )
            .is_none());
    }

    #[tokio::test]
    async fn explicit_stop_revokes_delivered_handoff_retry() {
        use kaya_core::memory::types::MemoryScope;
        let tmp = tempfile::tempdir().unwrap();
        let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.stop".into());
        let state = desktop_handoff_state(tmp.path(), &gw).await;
        let id = state
            .store_pending_handoff(
                "stopped".into(),
                guard_handoff_summary_text("User: original").unwrap(),
                MemoryScope::Unbound,
                0,
                None,
            )
            .unwrap()
            .unwrap();
        let (_, queue) = state
            .claim_handoff(
                "stopped",
                "first",
                Some(&MemoryScope::Unbound),
                &tokio::sync::watch::channel(false).1,
            )
            .unwrap();
        assert!(CodexRuntimeState::accept_handoff(
            &queue, "stopped", &id, "first"
        ));
        let cancellations = kaya_core::llm::state::DesktopChatCancellations::default();
        state.cancel_claimed_handoff(&cancellations, "stopped", "stale");
        assert!(state.pending_handoff("stopped").is_some());
        state.cancel_claimed_handoff(&cancellations, "stopped", "first");
        assert!(!CodexRuntimeState::accept_handoff(
            &queue, "stopped", &id, "first"
        ));
        CodexRuntimeState::commit_handoff(&queue, "stopped", &id, "first");
        assert!(state
            .claim_handoff(
                "stopped",
                "second",
                Some(&MemoryScope::Unbound),
                &tokio::sync::watch::channel(false).1
            )
            .is_none());
    }

    #[tokio::test]
    async fn prepared_handoff_rechecks_project_authority_at_actual_dispatch() {
        use kaya_core::memory::types::MemoryScope;
        let tmp = tempfile::tempdir().unwrap();
        let gw = GatewayTauriState::new(tmp.path().into(), "com.kaya.test.authority".into());
        let state = desktop_handoff_state(tmp.path(), &gw).await;
        let source = MemoryScope::Project("/project-a".into());
        let foreign = MemoryScope::Project("/project-b".into());
        for (conversation, target) in [
            ("same", Some(&source)),
            ("foreign", Some(&foreign)),
            ("revoked", None),
        ] {
            state
                .store_pending_handoff(
                    conversation.into(),
                    guard_handoff_summary_text("User: AUTHORIZED_SOURCE").unwrap(),
                    source.clone(),
                    0,
                    None,
                )
                .unwrap()
                .unwrap();
            let actual = state.claim_handoff(
                conversation,
                "turn",
                target,
                &tokio::sync::watch::channel(false).1,
            );
            assert_eq!(actual.is_some(), conversation == "same");
            if conversation != "same" {
                assert!(state.pending_handoff(conversation).is_none());
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_switch_carry_false_clear_pending_handoff_and_post_normal_turn_replacement() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.switch-clear".into(),
            );
            let state = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tmp.path().join("missing-sidecar")),
                gw.consumer_bridge(),
            );
            let llm_state = make_llm_state(tmp.path());

            // A. carry_summary=false 必须丢弃并清空接力摘要，后续 carry_summary=true 也不得复活。
            let c1 = llm_state.conversations.create().await;
            append_visible_fixture(
                &llm_state,
                &c1,
                make_message(Role::User, "CARRY_FALSE_SEED"),
            )
            .await;
            let c2 = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(c1),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .expect("initial carry switch");
            assert!(c2.handoff_summary.is_some());

            let c3 = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(c2.conversation_id),
                        target_runtime: ChatRuntimeKind::Kaya,
                        carry_summary: false,
                    },
                )
                .await
                .expect("carry_summary=false switch");
            assert_eq!(c3.handoff_summary, None);
            assert_eq!(c3.summary_redactions, 0);

            let c4 = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(c3.conversation_id),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .expect("subsequent carry_summary=true after drop");
            assert_eq!(c4.handoff_summary, None);
            assert_eq!(c4.summary_redactions, 0);

            // B. clear_pending_handoff 显式清除后，空会话切换返回 None。
            let ca = llm_state.conversations.create().await;
            append_visible_fixture(
                &llm_state,
                &ca,
                make_message(Role::User, "CLEAR_TARGET_SEED"),
            )
            .await;
            let cb = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(ca),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .expect("seed before clear");
            assert!(cb.handoff_summary.is_some());
            state.clear_pending_handoff(&cb.conversation_id);
            let cc = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(cb.conversation_id),
                        target_runtime: ChatRuntimeKind::Kaya,
                        carry_summary: true,
                    },
                )
                .await
                .expect("switch after clear_pending_handoff");
            assert_eq!(cc.handoff_summary, None);
            assert_eq!(cc.summary_redactions, 0);

            // C. 普通回合写入新消息后，再次切换必须以新消息摘要替换旧接力摘要。
            let cx = llm_state.conversations.create().await;
            append_visible_fixture(&llm_state, &cx, make_message(Role::User, "OLD_TOPIC_ALPHA"))
                .await;
            let cy = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(cx),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .expect("switch x -> y");
            assert!(cy
                .handoff_summary
                .as_deref()
                .is_some_and(|s| s.contains("OLD_TOPIC_ALPHA")));

            // 只有实际领取的用户回合在成功提交后才能消耗来源。
            let (pending, queue) = state
                .claim_handoff(
                    &cy.conversation_id,
                    "actual",
                    Some(&kaya_core::memory::types::MemoryScope::Unbound),
                    &tokio::sync::watch::channel(false).1,
                )
                .unwrap();
            for (conversation_id, handoff_id, turn_id) in [
                (cy.conversation_id.as_str(), "stale", "actual"),
                ("wrong-conversation", pending.id.as_str(), "actual"),
                (
                    cy.conversation_id.as_str(),
                    pending.id.as_str(),
                    "stale-turn",
                ),
            ] {
                assert!(!CodexRuntimeState::accept_handoff(
                    &queue,
                    conversation_id,
                    handoff_id,
                    turn_id
                ));
            }
            assert!(CodexRuntimeState::accept_handoff(
                &queue,
                &cy.conversation_id,
                &pending.id,
                "actual"
            ));
            CodexRuntimeState::commit_handoff(&queue, &cy.conversation_id, &pending.id, "actual");
            append_visible_fixture(
                &llm_state,
                &cy.conversation_id,
                make_message(Role::User, "NEW_TOPIC_BETA"),
            )
            .await;
            append_visible_fixture(
                &llm_state,
                &cy.conversation_id,
                make_message(Role::Assistant, "BETA_CONFIRMED"),
            )
            .await;

            let cz = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(cy.conversation_id),
                        target_runtime: ChatRuntimeKind::Kaya,
                        carry_summary: true,
                    },
                )
                .await
                .expect("switch y -> z after normal turn");
            let sz = cz
                .handoff_summary
                .expect("switch after normal turn must build fresh summary");
            assert!(sz.contains("NEW_TOPIC_BETA"));
            assert!(sz.contains("BETA_CONFIRMED"));
            assert!(!sz.contains("OLD_TOPIC_ALPHA"));

            // D. 自动或系统消息不消费另一真实回合尚未接纳的接力摘要。
            append_visible_fixture(
                &llm_state,
                &cz.conversation_id,
                make_message(Role::System, "SYSTEM_ONLY_ENTRY"),
            )
            .await;
            let cw = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(cz.conversation_id),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .expect("switch from system-only non-empty conv");
            assert_eq!(cw.handoff_summary.as_deref(), Some(sz.as_str()));

            // E. 回合进行中拒绝切换不得消耗待交接摘要；忙态解除后仍可接力。
            let cb_src = llm_state.conversations.create().await;
            append_visible_fixture(
                &llm_state,
                &cb_src,
                make_message(Role::User, "PRESERVE_ON_BUSY"),
            )
            .await;
            let cb_mid = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(cb_src),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: true,
                    },
                )
                .await
                .expect("seed busy test");
            let (tx, _rx) = tokio::sync::watch::channel(false);
            llm_state
                .abort_flags
                .lock()
                .await
                .insert(cb_mid.conversation_id.clone(), Arc::new(tx));
            let err = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(cb_mid.conversation_id.clone()),
                        target_runtime: ChatRuntimeKind::Kaya,
                        carry_summary: true,
                    },
                )
                .await
                .expect_err("busy switch must fail closed");
            assert_eq!(err, "codex_runtime:turn_in_progress");
            llm_state
                .abort_flags
                .lock()
                .await
                .remove(&cb_mid.conversation_id);
            let cb_after = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(cb_mid.conversation_id),
                        target_runtime: ChatRuntimeKind::Kaya,
                        carry_summary: true,
                    },
                )
                .await
                .expect("retry after idle must still carry summary");
            assert_eq!(cb_after.handoff_summary, cb_mid.handoff_summary);
        })
        .await
        .expect("carry false / clear / replacement test must complete within timeout");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pending_handoffs_enforces_fifo_cap_64_and_debug_redacts() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw =
                GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.switch-cap".into());
            let state = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tmp.path().join("missing-sidecar")),
                gw.consumer_bridge(),
            );
            let llm_state = make_llm_state(tmp.path());

            let total = PENDING_HANDOFF_CAP + 6;
            let mut issued_ids = Vec::with_capacity(total);
            for i in 0..total {
                let src = llm_state.conversations.create().await;
                append_visible_fixture(
                    &llm_state,
                    &src,
                    make_message(Role::User, &format!("CAP_MARKER_{i}")),
                )
                .await;
                let res = state
                    .prepare_switch(
                        &llm_state,
                        PrepareSwitchArgs {
                            old_conversation_id: Some(src),
                            target_runtime: ChatRuntimeKind::Codex,
                            carry_summary: true,
                        },
                    )
                    .await
                    .expect("cap switch must succeed");
                assert!(res.handoff_summary.is_some());
                issued_ids.push(res.conversation_id);
            }

            assert_eq!(state.pending_handoffs.lock().len(), PENDING_HANDOFF_CAP);
            let dbg = format!("{:?}", &*state.pending_handoffs.lock());
            assert!(!dbg.contains("CAP_MARKER_"));
            assert!(dbg.contains("<redacted>"));

            // 最旧 6 条已淘汰，无法再接力；最新条仍保留在队列中。
            for evicted_id in &issued_ids[..6] {
                let res = state
                    .prepare_switch(
                        &llm_state,
                        PrepareSwitchArgs {
                            old_conversation_id: Some(evicted_id.clone()),
                            target_runtime: ChatRuntimeKind::Kaya,
                            carry_summary: true,
                        },
                    )
                    .await
                    .expect("switch from evicted id");
                assert_eq!(res.handoff_summary, None);
            }

            let newest = state
                .prepare_switch(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(issued_ids[total - 1].clone()),
                        target_runtime: ChatRuntimeKind::Kaya,
                        carry_summary: true,
                    },
                )
                .await
                .expect("switch from newest retained id");
            assert!(newest
                .handoff_summary
                .as_deref()
                .is_some_and(|s| s.contains(&format!("CAP_MARKER_{}", total - 1))));
        })
        .await
        .expect("pending_handoffs cap test must complete within timeout");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_compatibility_same_model_across_providers_verifies_official_deepseek_only() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let kaya_dir = tmp.path().join(".kaya");
            std::fs::create_dir_all(&kaya_dir).expect("mkdir .kaya");
            std::fs::write(
                kaya_dir.join("model-library.json"),
                serde_json::json!({
                    "version": 2,
                    "providers": [
                        {
                            "id": "p_ds_official",
                            "name": "DeepSeek Official",
                            "preset_id": "deepseek",
                            "openai": {
                                "base_url": "https://api.deepseek.com/v1",
                                "wire": "responses",
                                "enabled": true
                            },
                            "models": [{ "id": "deepseek-v4.1-flash", "enabled": true }]
                        },
                        {
                            "id": "p_relay_same_model",
                            "name": "Third-party Relay",
                            "openai": {
                                "base_url": "https://relay.example.com/v1",
                                "wire": "responses",
                                "enabled": true
                            },
                            "models": [{ "id": "deepseek-v4.1-flash", "enabled": true }]
                        },
                        {
                            "id": "p_ds_overridden_url",
                            "name": "DeepSeek Custom Relay",
                            "preset_id": "deepseek",
                            "openai": {
                                "base_url": "https://proxy.example.com/v1",
                                "wire": "responses",
                                "enabled": true
                            },
                            "models": [{ "id": "deepseek-v4.1-flash", "enabled": true }]
                        },
                        {
                            "id": "p_openai_preset_ds_url",
                            "name": "Mismatched Preset",
                            "preset_id": "openai",
                            "openai": {
                                "base_url": "https://api.deepseek.com/v1",
                                "wire": "responses",
                                "enabled": true
                            },
                            "models": [{ "id": "deepseek-v4.1-flash", "enabled": true }]
                        }
                    ]
                })
                .to_string(),
            )
            .expect("write model-library.json");

            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.compat-cross-provider".into(),
            );
            let state = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tmp.path().join("unused-sidecar")),
                gw.consumer_bridge(),
            );

            let find = |rows: &[CodexModelCompatibilityWire], pid: &str| {
                rows.iter()
                    .find(|r| r.provider_id == pid && r.model_id == "deepseek-v4.1-flash")
                    .unwrap_or_else(|| panic!("missing entry for {pid}"))
                    .clone()
            };

            let offline = state.model_compatibility(&gw);
            assert_eq!(
                find(&offline, "p_ds_official").status,
                ModelCompatibilityStatus::Verified
            );
            assert_eq!(
                find(&offline, "p_relay_same_model").status,
                ModelCompatibilityStatus::Unverified
            );
            assert_eq!(
                find(&offline, "p_ds_overridden_url").status,
                ModelCompatibilityStatus::Unverified
            );
            assert_eq!(
                find(&offline, "p_openai_preset_ds_url").status,
                ModelCompatibilityStatus::Unverified
            );

            gw.start_live_listener_for_test()
                .await
                .expect("start gateway test listener");
            let mut catalog = HashMap::new();
            for (pid, url) in [
                ("p_ds_official", "https://api.deepseek.com/v1"),
                ("p_relay_same_model", "https://relay.example.com/v1"),
                ("p_ds_overridden_url", "https://proxy.example.com/v1"),
                ("p_openai_preset_ds_url", "https://api.deepseek.com/v1"),
            ] {
                catalog.insert(
                    format!("{pid}:deepseek-v4.1-flash"),
                    CatalogEntry {
                        provider_id: pid.to_string(),
                        model_id: "deepseek-v4.1-flash".to_string(),
                        routes: [(
                            Protocol::OpenAiResponses,
                            EntryRoute {
                                base_url: url.to_string(),
                                model: "deepseek-v4.1-flash".to_string(),
                                api_key: Some("sk-live".to_string()),
                                auth: RouteAuth::Bearer,
                                provider_id: pid.to_string(),
                                protocol: Some(Protocol::OpenAiResponses),
                                adapter: None,
                                route_id: format!("{pid}:deepseek-v4.1-flash"),
                                alias: "ds".to_string(),
                                ..EntryRoute::default()
                            },
                        )]
                        .into_iter()
                        .collect(),
                        ..CatalogEntry::default()
                    },
                );
            }
            gw.core.swap_snapshot(RouteSnapshot::assemble(
                HashMap::new(),
                HashMap::new(),
                catalog,
                ScrubLevel::Minimal,
                false,
                config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            ));

            let online = state.model_compatibility(&gw);
            assert_eq!(
                find(&online, "p_ds_official").status,
                ModelCompatibilityStatus::Verified
            );
            assert_eq!(
                find(&online, "p_relay_same_model").status,
                ModelCompatibilityStatus::Unverified
            );
            assert_eq!(
                find(&online, "p_ds_overridden_url").status,
                ModelCompatibilityStatus::Unverified
            );
            assert_eq!(
                find(&online, "p_openai_preset_ds_url").status,
                ModelCompatibilityStatus::Unverified
            );

            gw.stop_live_listener_for_test().await;
        })
        .await
        .expect("cross-provider same-model test timed out");
    }

    #[tokio::test]
    async fn resolve_builtin_model_route_builds_responses_to_chat_route_and_preserves_gateway_owner_blocked(
    ) {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let tmp = tempfile::tempdir().unwrap();
        let gw = GatewayTauriState::new(tmp.path().to_path_buf(), "com.kaya.test.builtin".into());

        // 网关未启动时返回 gateway_unavailable。
        let offline_err = CodexRuntimeState::resolve_builtin_model_route(
            &gw,
            crate::auth_region::Region::Cn,
            false,
            "",
            std::future::ready(()),
        )
        .await
        .expect_err("offline gateway must fail closed");
        assert_eq!(offline_err, "codex_runtime:gateway_unavailable");

        // 启动网关后分别测试跟随默认("")与显式内置模型("kimi-k2")。
        kaya_core::gateway::config::save_config(
            tmp.path(),
            &kaya_core::gateway::config::GatewayConfig {
                port: 0,
                ..kaya_core::gateway::config::GatewayConfig::default()
            },
        )
        .unwrap();
        gw.core.set_app_log(false);
        gw.core.set_audit(false);
        gw.core.set_usage(false);
        gw.core.set_privacy(false);
        gw.start_live_listener_for_test().await.unwrap();

        let default_route = CodexRuntimeState::resolve_builtin_model_route(
            &gw,
            crate::auth_region::Region::Cn,
            false,
            "   ",
            std::future::ready(()),
        )
        .await
        .expect("default builtin route must resolve");
        assert_eq!(
            default_route.provider_id,
            kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID
        );
        assert_eq!(default_route.model_id, "");
        assert_eq!(default_route.wire_model, "kaya/builtin");
        assert_eq!(default_route.protocol, Protocol::OpenAiResponses);
        assert!(default_route.is_limited_adapter);
        assert_eq!(default_route.route.route_id, "builtin:default");
        assert_eq!(default_route.route.alias, "builtin");
        assert_eq!(
            default_route.route.adapter,
            Some(AdapterKind::ResponsesToChat)
        );
        assert_eq!(default_route.route.auth, RouteAuth::Bearer);
        assert!(default_route.route.oauth_bearer);
        assert_eq!(
            default_route.route.base_url,
            crate::auth_region::users_base(crate::auth_region::Region::Cn, false)
        );

        let explicit_route = CodexRuntimeState::resolve_builtin_model_route(
            &gw,
            crate::auth_region::Region::Intl,
            true,
            " kimi-k2 ",
            std::future::ready(()),
        )
        .await
        .expect("explicit builtin route must resolve");
        assert_eq!(explicit_route.model_id, "kimi-k2");
        assert_eq!(explicit_route.route.model, "kimi-k2");
        assert_eq!(explicit_route.route.route_id, "builtin:kimi-k2");
        assert_eq!(
            explicit_route.route.base_url,
            crate::auth_region::users_base(crate::auth_region::Region::Intl, true)
        );

        gw.stop_live_listener_for_test().await;
        match kaya_core::gateway::config::claim_owner(tmp.path(), "com.kaya.other", 19739) {
            kaya_core::gateway::config::OwnerClaim::Acquired => {}
            other => panic!("unexpected owner claim: {other:?}"),
        }
        let owner_err = CodexRuntimeState::resolve_builtin_model_route(
            &gw,
            crate::auth_region::Region::Cn,
            false,
            "",
            std::future::ready(()),
        )
        .await
        .expect_err("foreign owner must fail closed with gateway_owner_blocked");
        assert_eq!(owner_err, "gateway_owner_blocked:com.kaya.other");
    }

    /// 非纯预检的模型切换会签发新会话并可能读取 / 提交交接摘要,必须与
    /// `llm_new_conversation` 同口径强制付费门:未登录直接拒绝。
    #[tokio::test]
    async fn prepare_switch_non_validate_requires_paid_access() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let tmp = tempfile::tempdir().unwrap();
        kaya_core::gateway::config::save_config(
            tmp.path(),
            &kaya_core::gateway::config::GatewayConfig {
                port: 0,
                ..kaya_core::gateway::config::GatewayConfig::default()
            },
        )
        .unwrap();
        let gw = GatewayTauriState::new(
            tmp.path().to_path_buf(),
            "com.kaya.test.prepare_switch_paid_gate".into(),
        );
        gw.core.set_app_log(false);
        gw.core.set_audit(false);
        gw.core.set_usage(false);
        gw.core.set_privacy(false);
        gw.start_live_listener_for_test().await.unwrap();

        let app = tauri::test::mock_app();
        app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().to_path_buf(),
            gw.consumer_bridge(),
        ));
        app.manage(make_llm_state(tmp.path()));
        app.manage(crate::auth_tauri::AuthState::new(false));
        app.manage(gw);

        let err = codex_runtime_prepare_switch_with_app(
            app.handle(),
            &app.state(),
            &app.state(),
            &app.state(),
            &app.state(),
            PrepareSwitchWireArgs {
                old_conversation_id: None,
                target_runtime: ChatRuntimeKind::Codex,
                target_model: Some(SwitchTargetModel {
                    builtin: true,
                    provider_id: None,
                    model_id: "kimi-k2".into(),
                }),
                carry_summary: false,
                validate_only: false,
            },
        )
        .await
        .expect_err("非纯预检的模型切换必须要求付费身份");
        assert!(
            err.starts_with("entitlement:"),
            "付费门错误必须以 entitlement: 开头, got: {err}"
        );

        app.state::<GatewayTauriState>()
            .stop_live_listener_for_test()
            .await;
    }

    /// B1/C5:切换必须绑定**发起时捕获的同一份**付费 principal —— 等待期间
    /// 换到另一个同样付费的账号,with_current 拒绝,且无新会话副作用。
    #[tokio::test(flavor = "current_thread")]
    async fn prepare_switch_gated_captured_principal_rejects_account_switch() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            use crate::auth_state::{EntitlementSnapshot, Plan, Status};

            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.switch.principal".into(),
            );
            let state = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tmp.path().join("missing-sidecar")),
                gw.consumer_bridge(),
            );
            let llm_state = make_llm_state(tmp.path());
            let paid = |user: &str| EntitlementSnapshot {
                user_id: user.into(),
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
            let auth = crate::auth_tauri::AuthState::new(false);
            *auth.snapshot.write().await = Some(paid("u1"));
            let principal = crate::auth_tauri::ChatPrincipal::capture_paid(&auth, "chat")
                .await
                .expect("paid capture");
            // 等待期间换到另一个同样付费的账号。
            *auth.snapshot.write().await = Some(paid("u2"));

            let err = state
                .prepare_switch_gated(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: None,
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: false,
                    },
                    || principal.lock_current(&auth),
                )
                .await
                .expect_err("换号后原 principal 必须被拒绝");
            assert_eq!(err, SWITCH_PRINCIPAL_CHANGED);
            assert!(
                llm_state.conversations.list_meta().await.is_empty(),
                "被拒绝的切换不得签发新会话"
            );
        })
        .await
        .expect("captured principal switch test must complete");
    }

    /// C5:最后一次守卫不通过时,提交边界之前的旧绑定失效不会发生 ——
    /// 不签发新会话,原会话绑定保留(失败后前端仍可继续用原模型)。
    #[tokio::test(flavor = "current_thread")]
    async fn prepare_switch_gated_last_gate_failure_leaves_no_commit_side_effects() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.switch.commit_gate".into(),
            );
            let state = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tmp.path().join("missing-sidecar")),
                gw.consumer_bridge(),
            );
            let llm_state = make_llm_state(tmp.path());
            let old = llm_state.conversations.create().await;

            let mut calls = 0;
            let err = state
                .prepare_switch_gated(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(old.clone()),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: false,
                    },
                    || {
                        calls += 1;
                        (calls < 3).then_some(())
                    },
                )
                .await
                .expect_err("提交边界的最后守卫失败必须拒绝");
            assert_eq!(calls, 3, "入口 / 等锁后 / 提交边界 共三次复核");
            assert_eq!(err, SWITCH_PRINCIPAL_CHANGED);
            assert_eq!(
                llm_state.conversations.list_meta().await.len(),
                1,
                "最后守卫失败不得留下新会话"
            );
        })
        .await
        .expect("commit gate switch test must complete");
    }

    /// B1-a:非纯预检的付费 principal 必须在第一个网关 await 之前捕获。
    /// 在 gateway boot 等待期间换成另一个同样付费的账号,旧请求也不能用
    /// 新账号的身份通过后面的 with_current 复核。
    #[tokio::test(flavor = "current_thread")]
    async fn prepare_switch_captures_principal_before_gateway_wait() {
        use crate::auth_state::{EntitlementSnapshot, Plan, Status};
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let _home_lock = crate::HOME_LOCK.lock();
            let _home_guard = crate::app_log_tauri::HomeGuard::new();
            let tmp = tempfile::tempdir().expect("tempdir");
            kaya_core::gateway::config::save_config(
                tmp.path(),
                &kaya_core::gateway::config::GatewayConfig {
                    port: 0,
                    ..kaya_core::gateway::config::GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.switch.gateway_wait".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);

            let app = tauri::test::mock_app();
            app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().to_path_buf(),
                gw.consumer_bridge(),
            ));
            app.manage(make_llm_state(tmp.path()));
            app.manage(crate::auth_tauri::AuthState::new(false));
            app.manage(gw);

            let paid = |user: &str| EntitlementSnapshot {
                user_id: user.into(),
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
            let runtime_state = app.state::<CodexRuntimeState>();
            let llm_state = app.state::<LLMState>();
            let auth = app.state::<crate::auth_tauri::AuthState>();
            let gateway_state = app.state::<GatewayTauriState>();
            auth.replace_snapshot(Some(paid("u1"))).await;
            gateway_state.set_boot_settled_for_test(false);

            let mut switching = Box::pin(codex_runtime_prepare_switch_with_app(
                app.handle(),
                &runtime_state,
                &llm_state,
                &auth,
                &gateway_state,
                PrepareSwitchWireArgs {
                    old_conversation_id: None,
                    target_runtime: ChatRuntimeKind::Codex,
                    target_model: Some(SwitchTargetModel {
                        builtin: true,
                        provider_id: None,
                        model_id: "kimi-k2".into(),
                    }),
                    carry_summary: false,
                    validate_only: false,
                },
            ));
            assert!(
                tokio::time::timeout(Duration::from_millis(25), &mut switching)
                    .await
                    .is_err(),
                "必须停在 gateway boot 等待窗口"
            );
            auth.replace_snapshot(Some(paid("u2"))).await;
            gateway_state.set_boot_settled_for_test(true);

            let err = switching
                .await
                .expect_err("网关等待期间换号后旧切换必须被拒绝");
            assert_eq!(err, SWITCH_PRINCIPAL_CHANGED);
            assert!(
                llm_state.conversations.list_meta().await.is_empty(),
                "换号后的旧请求不得签发新会话"
            );
            gateway_state.stop_live_listener_for_test().await;
        })
        .await
        .expect("gateway wait principal capture test must complete");
    }

    /// C5:容量已满时,最后一个提交守卫拒绝必须零副作用:原会话与磁盘
    /// 历史全部保留,既不插入空会话,也不淘汰最早一条持久会话。
    #[tokio::test(flavor = "current_thread")]
    async fn prepare_switch_final_gate_reject_at_capacity_preserves_history() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.switch.capacity_gate".into(),
            );
            let state = CodexRuntimeState::with_sidecar_override(
                tmp.path().to_path_buf(),
                None,
                Some(tmp.path().join("missing-sidecar")),
                gw.consumer_bridge(),
            );
            let convdir = tmp.path().join(".kaya/conversations");
            std::fs::create_dir_all(&convdir).unwrap();
            let mut llm_state = make_llm_state(tmp.path());
            llm_state.conversations = ConversationStore::new_persistent(convdir.clone()).await;
            let writer = llm_state.conversations.spawn_persistence_writer();
            let mut ids = Vec::new();
            for i in 0..50 {
                let id = llm_state.conversations.create().await;
                llm_state
                    .conversations
                    .append_message(&id, make_message(Role::User, &format!("HISTORY-{i}")))
                    .await;
                ids.push(id);
            }
            for id in &ids {
                let path = convdir.join(format!("{id}.json"));
                for _ in 0..200 {
                    if path.exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(path.exists(), "磁盘历史尚未写入: {id}");
            }
            assert_eq!(llm_state.conversations.list_meta().await.len(), 50);

            let oldest = ids[0].clone();
            let mut checks = 0;
            let err = state
                .prepare_switch_gated(
                    &llm_state,
                    PrepareSwitchArgs {
                        old_conversation_id: Some(oldest.clone()),
                        target_runtime: ChatRuntimeKind::Codex,
                        carry_summary: false,
                    },
                    || {
                        checks += 1;
                        // 入口 / 等锁后 / 提交守卫:第三次就是最终提交闸。
                        (checks < 3).then_some(())
                    },
                )
                .await
                .expect_err("最终提交守卫拒绝必须拒绝整个切换");
            assert_eq!(checks, 3, "入口 / 等锁后 / 提交守卫 共三次复核");
            assert_eq!(err, SWITCH_PRINCIPAL_CHANGED);
            let meta = llm_state.conversations.list_meta().await;
            assert_eq!(meta.len(), 50, "满容量拒绝不得淘汰旧会话或插入新会话");
            assert!(meta.iter().any(|entry| entry.id == oldest), "最早会话仍在");
            let history = llm_state.conversations.messages(&oldest).await;
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].content, "HISTORY-0");
            assert!(
                convdir.join(format!("{oldest}.json")).exists(),
                "被淘汰候选的磁盘历史必须保持完整"
            );
            let file_count = std::fs::read_dir(&convdir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
                .count();
            assert_eq!(file_count, 50, "不得留下新会话文件或删除旧文件");

            drop(llm_state);
            writer.await.unwrap();
        })
        .await
        .expect("capacity gate switch test must complete");
    }

    #[tokio::test]
    async fn prepare_switch_allows_builtin_model_route() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let tmp = tempfile::tempdir().unwrap();
        let gw = GatewayTauriState::new(
            tmp.path().to_path_buf(),
            "com.kaya.test.prepare_switch_builtin".into(),
        );
        kaya_core::gateway::config::save_config(
            tmp.path(),
            &kaya_core::gateway::config::GatewayConfig {
                port: 0,
                ..kaya_core::gateway::config::GatewayConfig::default()
            },
        )
        .unwrap();
        gw.core.set_app_log(false);
        gw.core.set_audit(false);
        gw.core.set_usage(false);
        gw.core.set_privacy(false);
        gw.start_live_listener_for_test().await.unwrap();

        let app = tauri::test::mock_app();
        app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().to_path_buf(),
            gw.consumer_bridge(),
        ));
        app.manage(make_llm_state(tmp.path()));
        app.manage(crate::auth_tauri::AuthState::new(false));
        app.manage(gw);

        let res = codex_runtime_prepare_switch_with_app(
            app.handle(),
            &app.state(),
            &app.state(),
            &app.state(),
            &app.state(),
            PrepareSwitchWireArgs {
                old_conversation_id: None,
                target_runtime: ChatRuntimeKind::Codex,
                target_model: Some(SwitchTargetModel {
                    builtin: true,
                    provider_id: None,
                    model_id: "kimi-k2".into(),
                }),
                carry_summary: false,
                validate_only: true,
            },
        )
        .await
        .expect("prepare_switch must allow built-in model route");
        assert_eq!(res.conversation_id, "");

        app.state::<GatewayTauriState>()
            .stop_live_listener_for_test()
            .await;
    }

    #[test]
    fn prepare_switch_recovers_stopped_gateway_and_preserves_owner_blocked() {
        use kaya_core::gateway::config::{self, GatewayConfig, OwnerClaim};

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
            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.prepare_switch_recover".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            assert!(gw.live_endpoint().is_none());

            let app = tauri::test::mock_app();
            app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().to_path_buf(),
                gw.consumer_bridge(),
            ));
            app.manage(make_llm_state(tmp.path()));
            app.manage(crate::auth_tauri::AuthState::new(false));
            app.manage(gw);

            let res = codex_runtime_prepare_switch_with_app(
                app.handle(),
                &app.state(),
                &app.state(),
                &app.state(),
                &app.state(),
                PrepareSwitchWireArgs {
                    old_conversation_id: None,
                    target_runtime: ChatRuntimeKind::Codex,
                    target_model: Some(SwitchTargetModel {
                        builtin: true,
                        provider_id: None,
                        model_id: "kimi-k2".into(),
                    }),
                    carry_summary: false,
                    validate_only: true,
                },
            )
            .await
            .expect("prepare_switch must recover stopped gateway on demand");
            assert_eq!(res.conversation_id, "");
            let gw_state = app.state::<GatewayTauriState>();
            assert!(gw_state.live_endpoint().is_some());

            gw_state.stop_live_listener_for_test().await;
            match config::claim_owner(tmp.path(), "com.kaya.other", 19742) {
                OwnerClaim::Acquired => {}
                other => panic!("unexpected owner claim: {other:?}"),
            }
            let err = codex_runtime_prepare_switch_with_app(
                app.handle(),
                &app.state(),
                &app.state(),
                &app.state(),
                &app.state(),
                PrepareSwitchWireArgs {
                    old_conversation_id: None,
                    target_runtime: ChatRuntimeKind::Codex,
                    target_model: Some(SwitchTargetModel {
                        builtin: true,
                        provider_id: None,
                        model_id: "kimi-k2".into(),
                    }),
                    carry_summary: false,
                    validate_only: true,
                },
            )
            .await
            .expect_err("foreign owner must fail closed");
            assert_eq!(err, "gateway_owner_blocked:com.kaya.other");
            assert!(gw_state.live_endpoint().is_none());
        });
    }
}
