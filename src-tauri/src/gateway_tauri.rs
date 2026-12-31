//! 模型网关 Tauri 壳(Phase 1 Task 9/10/11):GatewayState 托管 + 六条命令 +
//! RouteSnapshot 推送 + 启停翻转 sync 触发(§15.3)+ boot 对账与退出写回
//! (§14.3 / §3.3)。
//!
//! 设计:`docs/superpowers/specs/2026-10-13-model-gateway-design.md`
//! §14.5(owner 全局互斥)/ §15.3(启停翻转与 LibraryOp 都是 sync 触发点,
//! 路由快照由壳层在 STORE_LOCK 外装配)/ §15.4(分层纪律:kaya-core 不读
//! keychain / 库文件,路由数据全部来自壳层推送的 RouteSnapshot);
//! 2026-10-16 供应商分层(路由快照按 provider × model 展开、legacy 别名
//! 连续)见 `docs/superpowers/specs/2026-10-16-model-provider-hierarchy-design.md`。
//! 实施依据 `.superpowers/sdd/2026-10-13-model-gateway-phase1/task-9-brief.md`
//! 与 `task-10-brief.md`(含 T9 review M1 启停竞态 / M2 命令层 blocking
//! 检查 / M3 enable 顺序的收口)、`task-11-brief.md`(boot 对账 + 退出
//! 写回;含 T10 review 的读路径 mode 漏接 / config.json 丢失更新竞态
//! (M-a)/ adopt 绑定变更推路由(M-b)/ token_map_set 拦 ForeignOwned
//! (M-c)收口)。
//!
//! **key 纪律(§15.4)**:绑定 provider 的 key 经 `KeyStore` 从 keychain
//! 取出后只进内存快照(RouteSnapshot.routes[*].api_key),绝不出壳层 —— 不进
//! 任何命令返回值、不落盘、不进日志 / 错误串。`GatewayStatusWire` 与
//! `TokenMapEntryWire` 因此都不含 key 字段;`build_route_snapshot` 的
//! 错误消息只带 provider_id,不带 key 值。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};
#[cfg(not(target_os = "macos"))]
use tauri_plugin_opener::OpenerExt;

use kaya_core::catalog::UpstreamFlavor;
use kaya_core::chat_runtime::codex_host::GatewayConsumerBridge;
use kaya_core::chat_runtime::RuntimeError;
use kaya_core::gateway::config::{self, GatewayConfig, OwnerClaim};
use kaya_core::gateway::consumer_capability::{
    issue_production_token, ConsumerGrantRequest, ConsumerInstallError, ConsumerKind,
    IssuedConsumerGrant, ZeroizingToken,
};
use kaya_core::gateway::pipeline::Protocol;
#[cfg(test)]
use kaya_core::gateway::server::serve;
use kaya_core::gateway::server::{bind_gateway_listener, BoundGatewayListener, GatewayHandle};
use kaya_core::gateway::state::{
    AdapterKind, CatalogEntry, EntryRoute, GatewayState, RefreshedBearer, RouteAuth, RouteAuthHook,
    RouteSnapshot,
};
use kaya_core::gateway::tokenize::Tokenizer;
use kaya_core::llm::scrub::ScrubLevel;
use kaya_core::net::proxy::ProxyScope;
use kaya_core::process::identity::ProcessIdentity;

use crate::agent_model_sync;
use crate::auth_tauri::AuthState;
use crate::model_library::{self, KeyStore};

/// 关闭网关的优雅停机窗口(T7 review M2):超时后 abort serve task,
/// 不被长 SSE 在途连接吊住。
#[cfg(test)]
const STOP_GRACE: Duration = Duration::from_secs(2);
const GATEWAY_EXITING: &str = "gateway_exiting";
pub(crate) const GATEWAY_ALWAYS_ON: &str = "gateway_always_on";
const GATEWAY_BOOT_SETTLE_WAIT: Duration = Duration::from_secs(3);

/// 网关壳状态:core(GatewayState)+ home / variant + 运行句柄。
/// variant = bundle identifier(§14.5 owner 互斥的身份粒度:dev / prod /
/// intl 各是独立 variant)。
pub struct GatewayTauriState {
    pub core: GatewayState,
    home: PathBuf,
    variant: String,
    handle: Mutex<Option<GatewayHandle>>,
    /// 与 `handle` 同步的当前监听端口（0 表示未在运行），供轻量只读 consumer 桥零锁读取。
    live_port: std::sync::Arc<std::sync::atomic::AtomicU16>,
    /// enable/disable 全过程的串行化锁(M1,T9 review):check-then-act
    /// 跨 await 无锁时双击可致孤儿监听(后完成的 serve 句柄覆盖前一个,
    /// 被顶掉的监听再无句柄可停)。tokio::Mutex:临界区跨 .await(serve /
    /// stop / spawn_blocking),std Mutex 不能持过 await 点。
    toggle_lock: tokio::sync::Mutex<()>,
    /// 当前 tokenizer 的持久签名钥。每次启动重新读盘，修复后可就地重试。
    /// 签名钥未变时保留已有的内存恢复映射。
    signing_key: Mutex<Option<[u8; 32]>>,
    /// 退出写回幂等闸。退出标记在 push_lock 内写入，与监听发布互斥。
    exit_writeback_done: std::sync::atomic::AtomicBool,
    /// 快照推送代际(review I):异步 push 的「读库 → 网络 refresh → swap」
    /// 可跨数秒,期间发生的 logout / delete / 更晚的 push 必须胜出。每次
    /// push 在**开始**时取号,swap 前要求自己仍是最新开跑者,否则放弃 ——
    /// 否则旧视图(含已撤销的 oauth token)会覆盖新快照,把登出复活。
    push_epoch: std::sync::atomic::AtomicU64,
    /// 代际闸的原子性锁(review round-4 M-2):`begin_push` 的取号与
    /// `swap_if_current` 的「比较 + 交换」必须在同一把锁内完成,否则两次
    /// 操作之间的空隙里可以让更晚的 push 整轮跑完,旧的再覆盖回去 ——
    /// 正是代际闸要防的「旧视图覆盖新视图」。启动提交与凭据撤销也使用这把锁。
    push_lock: Mutex<GatewayPublication>,
    /// `spawn_gateway_boot` 置 false，`gateway_boot` 退出时将状态恢复为 true。
    boot_settled: Arc<tokio::sync::watch::Sender<bool>>,
}

#[derive(Default)]
struct GatewayPublication {
    /// 摘除监听后、Agent 配置撤销前，退出写回可以接管撤销。
    disable_revoke_pending: bool,
}

fn migrate_gateway_settings(home: &Path, variant: &str) -> Result<(), String> {
    // 在同一 owner 事务内先写配置，再记版本。保留旧 `enabled` 作为外部访问
    // 意图，boot 对账继续按它解释缺少 via_gateway 的旧绑定。
    config::with_owner_authority(home, variant, || {
        let mut cfg = config::load_config(home);
        let mut migrations = config::load_migration_state(home);
        let mut cfg_dirty = false;
        if cfg.scrub_level_decoupled != Some(true) {
            if migrations.version < config::MIGRATION_SCRUB_LEVEL_DECOUPLED {
                // 前端 strict 对应 Rust Minimal，只自动拦截明确 secret。
                cfg.scrub_level = Some("strict".to_string());
            }
            cfg.scrub_level_decoupled = Some(true);
            cfg_dirty = true;
        }
        let migration_needed = migrations.version < config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON;
        if migration_needed
            && migrations.version == config::MIGRATION_LEGACY_SHARED_GATEWAY_DEFAULT_ON
            && cfg.app_enabled.is_none()
        {
            // 预发布 v2 的 enabled=true 无法区分显式授权与默认迁移。
            if cfg.enabled {
                cfg.enabled = false;
                cfg_dirty = true;
            }
        }
        if cfg.app_enabled != Some(true) {
            cfg.app_enabled = Some(true);
            cfg_dirty = true;
        }
        if cfg_dirty {
            config::save_config(home, &cfg)?;
        }
        if migration_needed {
            migrations.version = config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON;
            config::save_migration_state(home, &migrations)?;
        }
        Ok(())
    })
}

impl GatewayTauriState {
    pub fn new(home: PathBuf, variant: String) -> Self {
        let _ = migrate_gateway_settings(&home, &variant);
        let signing_key =
            config::with_owner_authority(&home, &variant, || config::token_key(&home)).ok();
        let key = signing_key.unwrap_or_else(|| {
            // 允许应用构造。监听前仍须读取并验证持久签名钥。
            let mut key = [0u8; 32];
            key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            key
        });
        let user_map = config::load_user_token_map(&home);
        let core = GatewayState::new(Tokenizer::new(key, user_map));
        core.set_usage_deployment(
            crate::auth_region::Region::from_identifier(&variant).usage_deployment(),
        );
        core.set_app_version(env!("CARGO_PKG_VERSION"));
        Self {
            core,
            home,
            variant,
            handle: Mutex::new(None),
            live_port: std::sync::Arc::new(std::sync::atomic::AtomicU16::new(0)),
            toggle_lock: tokio::sync::Mutex::new(()),
            signing_key: Mutex::new(signing_key),
            exit_writeback_done: std::sync::atomic::AtomicBool::new(false),
            push_epoch: std::sync::atomic::AtomicU64::new(0),
            push_lock: Mutex::new(GatewayPublication::default()),
            boot_settled: Arc::new(tokio::sync::watch::Sender::new(true)),
        }
    }

    /// 取一个快照推送代际(单调递增;同时作废所有更早开跑的 push)。
    fn begin_push(&self) -> SnapshotPush {
        let _guard = self.push_lock.lock().unwrap();
        self.capture_push()
    }

    fn begin_live_push(&self) -> Option<SnapshotPush> {
        let _guard = self.push_lock.lock().unwrap();
        self.handle.lock().unwrap().as_ref().map(|handle| {
            let mut push = self.capture_push();
            push.listener = Some(handle.internal_send_authority());
            push
        })
    }

    fn capture_push(&self) -> SnapshotPush {
        SnapshotPush {
            epoch: self.advance_push_epoch(),
            baseline: self.core.snapshot(),
            listener: None,
        }
    }

    fn is_exiting(&self) -> bool {
        self.exit_writeback_done.load(Ordering::SeqCst)
    }

    fn ensure_not_exiting(&self) -> Result<(), String> {
        if self.is_exiting() {
            return Err(GATEWAY_EXITING.into());
        }
        Ok(())
    }

    /// 在监听发布的同一闸内开始退出，摘除句柄并作废在途投影。
    fn begin_exit_writeback(&self) -> bool {
        let mut publication = self.push_lock.lock().unwrap();
        if self.exit_writeback_done.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.advance_push_epoch();
        let pending = std::mem::take(&mut publication.disable_revoke_pending);
        self.take_handle().is_some() || pending
    }

    fn complete_disabled_reconciliation(&self) -> Result<(), String> {
        {
            let mut publication = self.push_lock.lock().unwrap();
            if self.is_exiting() {
                // 退出写回可能已接管撤销，owner 由实际退出释放。
                return Ok(());
            }
            publication.disable_revoke_pending = false;
        }
        self.release_owner()
    }

    fn advance_push_epoch(&self) -> u64 {
        self.push_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }

    /// 本次 push 仍是最新开跑者(否则丢弃它的结果,不得 swap)。
    fn push_is_current(&self, epoch: u64) -> bool {
        self.push_epoch.load(std::sync::atomic::Ordering::SeqCst) == epoch
    }

    /// 代际闸下的唯一交换入口:本次 push 已被更晚的开启者作废时丢弃结果
    /// (返回 false),绝不覆盖新快照 —— 防「慢的旧视图覆盖新视图」。
    ///
    /// 「比较 + 交换」与 [`begin_push`](Self::begin_push) 的取号共用
    /// `push_lock`(review round-4 M-2):否则两者之间插进一整轮更晚的
    /// push 时,本次的旧快照仍会写在新快照之上。
    fn swap_if_current(&self, push: SnapshotPush, snap: RouteSnapshot) -> bool {
        let _guard = self.push_lock.lock().unwrap();
        if !self.push_is_current(push.epoch) {
            return false;
        }
        let live = self.handle.lock().unwrap().is_some();
        self.publish_snapshot(push, snap, live);
        true
    }

    /// 调用方持有 push_lock 并已通过全量代次闸。
    fn publish_snapshot(&self, push: SnapshotPush, snapshot: RouteSnapshot, live: bool) {
        // 无变化重推(纯外部访问开关、重复 List)保持同代:不递增 revision、
        // 不撤销在途 consumer 授权。外部客户端的访问权由请求期
        // `outbound.external` 独立裁决。
        self.core
            .swap_snapshot_reconciled_if_changed(snapshot, |current, staged| {
                reconcile_staged_oauth(
                    &push.baseline,
                    current,
                    staged,
                    crate::provider_auth::auth_runtime(),
                );
                if live {
                    // 路由装配期间已生效的策略不被旧投影覆盖。
                    staged.scrub_level = current.scrub_level;
                    staged.strict_unknown = current.strict_unknown;
                    staged.stream_idle_timeout_secs = current.stream_idle_timeout_secs;
                }
            });
    }

    /// 写入库或设置后作废启动预载，即使前一份同步投影显示网关未启动。
    fn route_reconciliation_needed(&self, changed: bool) -> bool {
        let _guard = self.push_lock.lock().unwrap();
        if changed {
            self.advance_push_epoch();
        }
        self.handle.lock().unwrap().is_some()
    }

    /// 凭据事务内先作废在途快照并摘掉已发布的旧凭据，后续对账失败也不恢复旧值。
    pub(crate) fn invalidate_oauth_routes(&self, provider_id: &str) {
        let _guard = self.push_lock.lock().unwrap();
        self.advance_push_epoch();
        self.core.revoke_provider_oauth(provider_id);
    }

    async fn mark_oauth_expired(
        &self,
        runtime: &crate::provider_auth::AuthRuntime,
        provider_id: &str,
        rejected_token: &str,
    ) {
        runtime
            .mark_expired_if_current(provider_id, rejected_token, || {
                // 持供应商刷新闸时已确认被拒的 bearer 仍是当前凭据。一起清除
                // 等待快照锁期间刚发布的前代切片，保留其它供应商的发布代次。
                self.core.revoke_provider_oauth(provider_id);
            })
            .await;
    }

    /// 在 owner 事务内读改写共享配置。失败时只返回已经持久化的值。
    fn persist_config(
        &self,
        f: impl FnOnce(&mut GatewayConfig),
    ) -> (GatewayConfig, Result<(), String>) {
        let result = config::with_owner_authority(&self.home, &self.variant, || {
            let before = config::load_config(&self.home);
            let mut cfg = before.clone();
            f(&mut cfg);
            if cfg != before {
                config::save_config(&self.home, &cfg)?;
            }
            Ok(cfg)
        });
        match result {
            Ok(cfg) => (cfg, Ok(())),
            Err(error) => (config::load_config(&self.home), Err(error)),
        }
    }

    /// 配置提交与快照更新共用代次闸。仅 Claude 排除状态影响路由装配，
    /// 其它策略立即生效且不打断进行中的路由刷新。
    fn update_config(
        &self,
        f: impl FnOnce(&mut GatewayConfig),
    ) -> (GatewayConfig, Result<(), String>) {
        let _guard = self.push_lock.lock().unwrap();
        let mut routing_changed = false;
        let (cfg, saved) = self.persist_config(|cfg| {
            let claude_direct = cfg.claude_direct;
            f(cfg);
            routing_changed = cfg.claude_direct != claude_direct;
        });
        if saved.is_ok() {
            self.publish_gateway_settings(&cfg, routing_changed);
        }
        (cfg, saved)
    }

    fn publish_gateway_settings(&self, cfg: &GatewayConfig, routing_changed: bool) {
        if routing_changed {
            self.advance_push_epoch();
        }
        if self.handle.lock().unwrap().is_some() {
            self.core.apply_settings(
                effective_scrub_level(&self.home, cfg),
                cfg.strict_unknown,
                stream_idle_timeout_secs(cfg),
                cfg.claude_direct,
            );
        }
    }

    /// 启停事务持有 toggle_lock，释放及重试必须在该事务内完成。
    fn release_owner(&self) -> Result<(), String> {
        let release = || config::release_owner(&self.home, &self.variant);
        // 把当前 worker 的异步任务交回调度器，释放本身仍随启停事务完成。
        // 如把释放另起任务，调用方取消后，迟到清理可能删掉下一次认领。
        let result = match tokio::runtime::Handle::try_current() {
            Ok(runtime)
                if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
            {
                tokio::task::block_in_place(release)
            }
            _ => release(),
        };
        result.map_err(|error| format!("gateway_owner_release_failed:{error}"))
    }

    fn release_owner_after_error(&self, error: String) -> String {
        match self.release_owner() {
            Ok(()) => error,
            Err(cleanup) => format!("{error}\n{cleanup}"),
        }
    }

    /// §15.3 sync 触发点的网关三态(纯文件 + 内存读,**无 keychain**,可在
    /// 持 STORE_LOCK 时可调用。不取 push_lock、owner 文件锁或 Keychain):
    /// 先看归属，其他进程持有时跳过；`Active` 要求启用且有本进程监听句柄。
    /// 启动失败后即使盘上仍是 enabled=true，也按撤销收敛，避免写入死端口。
    pub(crate) fn sync_gateway_snapshot(&self) -> agent_model_sync::GatewaySyncMode {
        if config::blocking_owner(&self.home, &self.variant).is_some() {
            return agent_model_sync::GatewaySyncMode::ForeignOwned;
        }
        let Some(port) = self
            .handle
            .lock()
            .unwrap()
            .as_ref()
            .map(|handle| handle.port)
        else {
            return agent_model_sync::GatewaySyncMode::Disabled;
        };
        let cfg = config::load_config(&self.home);
        if !cfg.enabled {
            return agent_model_sync::GatewaySyncMode::Disabled;
        }
        let credential_ready = Some(credential_ready_provider_ids(&self.core));
        agent_model_sync::GatewaySyncMode::Active(agent_model_sync::GatewaySnapshot {
            enabled: true,
            port,
            claude_direct: cfg.claude_direct,
            tokens: cfg
                .tokens
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            credential_ready,
        })
    }

    /// 在持有 `handle` 锁的同时原子摘除监听句柄并将共享端口镜像清零。
    fn take_handle(&self) -> Option<GatewayHandle> {
        let mut guard = self.handle.lock().unwrap();
        if let Some(handle) = guard.as_ref() {
            handle.retire();
        }
        self.live_port.store(0, Ordering::SeqCst);
        guard.take()
    }

    /// 构造同源 `GatewayConsumerBridge` 句柄，共享 `GatewayState` 与本进程实时监听端口，
    /// 避免在 `CodexRuntimeState` 中循环持有 `AppHandle` 或重复包装 `GatewayTauriState`。
    pub(crate) fn consumer_bridge(&self) -> std::sync::Arc<dyn GatewayConsumerBridge> {
        std::sync::Arc::new(TauriGatewayConsumerBridge {
            core: self.core.clone(),
            live_port: std::sync::Arc::clone(&self.live_port),
        })
    }

    /// 供 `native_gateway_chat` 持有的实时监听端口原子镜像。
    pub(crate) fn live_port_mirror(&self) -> std::sync::Arc<std::sync::atomic::AtomicU16> {
        std::sync::Arc::clone(&self.live_port)
    }

    pub(crate) fn listener_send_authority(
        &self,
    ) -> Result<kaya_core::net::proxy::SendGate, String> {
        self.handle
            .lock()
            .ok()
            .and_then(|handle| handle.as_ref().map(GatewayHandle::internal_send_authority))
            .ok_or_else(|| "gateway_unavailable".into())
    }

    pub(crate) fn model_library_path(&self) -> PathBuf {
        self.home.join(".kaya").join("model-library.json")
    }

    /// 供 `native_gateway_chat` 读取所属 home 目录（检查 `model-library.json` 启用态）。
    pub(crate) fn home_dir(&self) -> &Path {
        &self.home
    }

    /// 若当前被活异 variant 持有，返回其 variant 标识（§14.5）。
    pub(crate) fn blocking_owner_variant(&self) -> Option<String> {
        config::blocking_owner(&self.home, &self.variant).map(|o| o.variant)
    }

    /// 等待启动期 `gateway_boot` 对账完成（至多 `timeout`）；未走 `spawn_gateway_boot`
    /// 的单元测试或已收敛场景即时返回。
    pub(crate) async fn wait_for_boot_settle(&self, timeout: Duration) {
        if *self.boot_settled.borrow() {
            return;
        }
        let mut rx = self.boot_settled.subscribe();
        let _ = tokio::time::timeout(timeout, async move {
            while !*rx.borrow_and_update() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
    }

    #[cfg(test)]
    pub(crate) fn set_boot_settled_for_test(&self, settled: bool) {
        let _ = self.boot_settled.send_replace(settled);
    }

    #[cfg(test)]
    pub(crate) fn mark_exiting_for_test(&self) -> bool {
        self.begin_exit_writeback()
    }

    #[cfg(test)]
    pub(crate) async fn start_live_listener_for_test(&self) -> Result<SocketAddr, String> {
        let _toggle = self.toggle_lock.lock().await;
        let claimed = claim_for_enable(self)?.ok_or_else(|| "already_running".to_string())?;
        finish_enable(self, claimed, || {
            let push = self.begin_push();
            let snapshot = push.baseline.as_ref().clone();
            std::future::ready(Ok(Some(StagedRouteSnapshot {
                push,
                snapshot,
                notes: SnapshotNotes::default(),
            })))
        })
        .await?;
        self.live_endpoint()
            .ok_or_else(|| "gateway_unavailable".to_string())
    }

    #[cfg(test)]
    pub(crate) async fn stop_live_listener_for_test(&self) {
        let _toggle = self.toggle_lock.lock().await;
        disable_listener(self).await.unwrap();
        self.complete_disabled_reconciliation().unwrap();
    }

    /// 本进程实际持有的本地网关回环监听端点;未在运行或端口异常返回 `None`。
    /// 供 P1a Task 6 (`codex_runtime_tauri`) 与 P1b `NativeKayaChat` 消费。
    pub fn live_endpoint(&self) -> Option<SocketAddr> {
        let handle = self.handle.lock().ok()?;
        let port = handle.as_ref()?.port;
        if port == 0 {
            return None;
        }
        Some(SocketAddr::from(([127, 0, 0, 1], port)))
    }

    /// 共享解析核心（供 `GatewayTauriState::resolve_consumer_route` 与
    /// `GatewayBackedChatClient` 共用，避免逻辑分叉）。
    pub(crate) fn resolve_consumer_route_inner(
        core: &GatewayState,
        home: &Path,
        live_endpoint: Option<SocketAddr>,
        provider_id: &str,
        model_id: &str,
        protocol: Protocol,
    ) -> Result<(EntryRoute, u64), String> {
        if live_endpoint.is_none() {
            return Err("gateway_unavailable".to_string());
        }
        let snap = core.snapshot();
        let revision = snap.revision();
        let key = format!("{provider_id}:{model_id}");
        let model_enabled = library_model_enabled(home, provider_id, model_id);
        let entry = snap.catalog.get(&key);
        let route = if protocol == Protocol::OpenAiChat {
            snap.native_chat_route(&key)
        } else {
            entry.and_then(|entry| entry.route_for(protocol))
        };
        let Some(route) = route else {
            if entry.is_some_and(|entry| {
                entry
                    .routes
                    .values()
                    .any(|r| r.upstream_flavor == Some(UpstreamFlavor::ChatgptResponses))
            }) {
                return Err("chatgpt_subscription_unqualified".to_string());
            }
            if model_enabled == Some(false) {
                return Err("model_disabled".to_string());
            }
            return Err("model_unsupported".to_string());
        };
        if route.protocol != Some(protocol) {
            return Err("model_unsupported".to_string());
        }
        if route.upstream_flavor == Some(UpstreamFlavor::ChatgptResponses) {
            return Err("chatgpt_subscription_unqualified".to_string());
        }
        if model_enabled == Some(false) {
            return Err("model_disabled".to_string());
        }
        let has_key = route
            .api_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|k| !k.is_empty());
        let credential_ready =
            has_key || kaya_core::llm::openai_compatible::is_local_base_url(&route.base_url);
        if !credential_ready {
            return Err("credential_missing".to_string());
        }
        Ok((route.clone(), revision))
    }

    /// 在单次原子快照上解析目标 `(provider_id, model_id, protocol)` 的
    /// consumer 路由与同代 revision;未运行、停用、不支持、ChatGPT 订阅或
    /// 缺少凭据时一律 fail-closed 返回固定零内容错误码。
    /// 供 P1a Task 6 (`codex_runtime_tauri`) 与 P1b `NativeKayaChat` 消费。
    pub fn resolve_consumer_route(
        &self,
        provider_id: &str,
        model_id: &str,
        protocol: Protocol,
    ) -> Result<(EntryRoute, u64), String> {
        Self::resolve_consumer_route_inner(
            &self.core,
            &self.home,
            self.live_endpoint(),
            provider_id,
            model_id,
            protocol,
        )
    }

    /// 使用预签发的生产能力 token 绑定当前本地监听端点、目标进程与期望 revision。
    /// 供 P1a Task 6 (`codex_runtime_tauri`) 在 sidecar spawn 后、首跳 RPC 前绑定锚点。
    #[allow(dead_code)]
    pub fn install_consumer_grant_with_token(
        &self,
        token: ZeroizingToken,
        kind: ConsumerKind,
        process: ProcessIdentity,
        route: EntryRoute,
        expected_revision: u64,
        ttl_secs: u64,
    ) -> Result<IssuedConsumerGrant, String> {
        let endpoint = self
            .live_endpoint()
            .ok_or_else(|| "gateway_unavailable".to_string())?;
        self.core
            .install_consumer_with_token(
                token,
                ConsumerGrantRequest {
                    kind,
                    endpoint,
                    process,
                    route,
                    expected_revision,
                    ttl_secs,
                },
            )
            .map_err(|err| err.code().to_string())
    }

    /// 绑定当前本地监听端点、目标进程与期望 revision 签发生产 consumer grant。
    /// 供 P1a Task 6 (`codex_runtime_tauri`) 与 P1b `NativeKayaChat` 消费。
    #[allow(dead_code)]
    pub fn install_consumer_grant(
        &self,
        kind: ConsumerKind,
        process: ProcessIdentity,
        route: EntryRoute,
        expected_revision: u64,
        ttl_secs: u64,
    ) -> Result<IssuedConsumerGrant, String> {
        self.install_consumer_grant_with_token(
            issue_production_token(),
            kind,
            process,
            route,
            expected_revision,
            ttl_secs,
        )
    }

    /// 按 SHA-256 `token_key` 立即撤销单条生产 consumer grant。
    /// 供 P1a Task 6 (`codex_runtime_tauri`) 与 P1b `NativeKayaChat` 消费。
    #[allow(dead_code)]
    pub fn revoke_consumer_grant(&self, token_key: &str) -> bool {
        self.core.revoke_consumer(token_key)
    }
}

/// 生产网关同源 consumer 能力桥接实现:共享 `GatewayState` 与本进程实时监听端口镜像,
/// 避免 `CodexRuntimeHost` 依赖 Tauri `AppHandle` 或二次包装 `GatewayTauriState`。
struct TauriGatewayConsumerBridge {
    core: GatewayState,
    live_port: std::sync::Arc<std::sync::atomic::AtomicU16>,
}

fn map_consumer_install_error(err: ConsumerInstallError) -> RuntimeError {
    match err {
        ConsumerInstallError::InvalidEndpoint => RuntimeError::GatewayUnavailable,
        ConsumerInstallError::RevisionDrift => RuntimeError::RouteRevoked,
        ConsumerInstallError::ChatgptNotAllowed
        | ConsumerInstallError::MissingProtocol
        | ConsumerInstallError::SupervisorBudgetRequired => RuntimeError::ModelUnsupported,
        ConsumerInstallError::InvalidTtl | ConsumerInstallError::TokenShape => {
            RuntimeError::InternalError
        }
    }
}

impl GatewayConsumerBridge for TauriGatewayConsumerBridge {
    fn live_endpoint(&self) -> Option<SocketAddr> {
        let port = self.live_port.load(Ordering::SeqCst);
        if port == 0 {
            None
        } else {
            Some(SocketAddr::from(([127, 0, 0, 1], port)))
        }
    }

    fn snapshot_revision(&self) -> u64 {
        self.core.snapshot_revision()
    }

    fn install_grant_with_token(
        &self,
        token: ZeroizingToken,
        kind: ConsumerKind,
        process: ProcessIdentity,
        route: EntryRoute,
        expected_revision: u64,
        ttl_secs: u64,
    ) -> Result<IssuedConsumerGrant, RuntimeError> {
        let endpoint = self
            .live_endpoint()
            .ok_or(RuntimeError::GatewayUnavailable)?;
        self.core
            .install_consumer_with_token(
                token,
                ConsumerGrantRequest {
                    kind,
                    endpoint,
                    process,
                    route,
                    expected_revision,
                    ttl_secs,
                },
            )
            .map_err(map_consumer_install_error)
    }

    fn install_grant_with_token_and_builtin_auth(
        &self,
        token: ZeroizingToken,
        kind: ConsumerKind,
        process: ProcessIdentity,
        route: EntryRoute,
        expected_revision: u64,
        ttl_secs: u64,
        builtin_auth: Option<
            Arc<kaya_core::gateway::consumer_capability::BuiltinChatAuthorization>,
        >,
        paid_authority: Option<kaya_core::net::proxy::SendGate>,
    ) -> Result<IssuedConsumerGrant, RuntimeError> {
        let endpoint = self
            .live_endpoint()
            .ok_or(RuntimeError::GatewayUnavailable)?;
        let request = ConsumerGrantRequest {
            kind,
            endpoint,
            process,
            route,
            expected_revision,
            ttl_secs,
        };
        match (builtin_auth, paid_authority) {
            (Some(builtin_auth), _) => {
                self.core
                    .install_consumer_with_token_and_builtin_auth(token, request, builtin_auth)
            }
            (None, Some(authority)) => self
                .core
                .install_consumer_with_token_and_send_authority(token, request, authority),
            (None, None) => self.core.install_consumer_with_token(token, request),
        }
        .map_err(map_consumer_install_error)
    }

    fn revoke_grant(&self, token_key: &str) {
        let _ = self.core.revoke_consumer(token_key);
    }

    fn install_supervisor_grant(
        &self,
        token: ZeroizingToken,
        request: ConsumerGrantRequest,
        budget: Arc<kaya_core::gateway::supervisor_budget::SupervisorBudget>,
        context_upper: u64,
    ) -> Result<IssuedConsumerGrant, RuntimeError> {
        if self.live_endpoint() != Some(request.endpoint) {
            return Err(RuntimeError::GatewayUnavailable);
        }
        self.core
            .install_supervisor_with_token(token, request, budget, context_upper)
            .map_err(map_consumer_install_error)
    }

    fn attach_chat_report_permit(
        &self,
        token_key: &str,
        permit: Arc<dyn kaya_core::gateway::supervisor_budget::SupervisorPermit>,
    ) -> Result<(), RuntimeError> {
        if self.live_endpoint().is_none() {
            return Err(RuntimeError::GatewayUnavailable);
        }
        self.core
            .attach_chat_report_permit(token_key, permit)
            .map_err(map_consumer_install_error)
    }

    fn renew_grant(&self, token_key: &str, ttl_secs: u64) -> Result<u64, RuntimeError> {
        if self.live_endpoint().is_none() {
            return Err(RuntimeError::GatewayUnavailable);
        }
        self.core
            .renew_consumer(token_key, ttl_secs)
            .map_err(map_consumer_install_error)
    }
}

/// 按需读取单个模型在库文件中的启用态(避免为单条解析重算全库视觉/思考元数据)。
/// 库文件缺失或条目不在库中时返回 `None`,由调用方按快照存在性裁决。
fn library_model_enabled(home: &Path, provider_id: &str, model_id: &str) -> Option<bool> {
    let store_path = home.join(".kaya").join("model-library.json");
    let store = model_library::load_library(&store_path).ok()?;
    let providers = model_library::providers_of(&store).ok()?;
    providers
        .iter()
        .find(|p| p.id == provider_id)
        .and_then(|p| p.models.iter().find(|m| m.id == model_id))
        .map(|m| m.enabled)
}

/// 目录快照里每个 provider 的凭据就绪集合(2026-10-19 全量目录 Task 9):
/// 行级判定与 `GatewayCatalogRowWire.credential_ready` 同源
/// ([`credential_ready_of`]),按 provider 归并 —— 同一 provider 的各目录行
/// 共享同一份装配期凭据材料(每 provider 恰好一次判定),任一行为真即该
/// provider 就绪。只回 provider id,绝不含 key —— 消费方是 sync 的全量候选
/// 投影,同步期不再逐 provider 读 keychain。
fn credential_ready_provider_ids(core: &GatewayState) -> std::collections::HashSet<String> {
    let snapshot = core.snapshot();
    snapshot
        .catalog
        .values()
        .filter(|entry| credential_ready_of(&entry.routes))
        .map(|entry| entry.provider_id.clone())
        .collect()
}

// ─── Wire 类型(内层 payload 一律 snake_case + deny_unknown_fields,
//     camelCase 形态直接反序列化失败 —— tripwire 见 tests)───────────────

#[derive(Debug, Clone, Serialize)]
pub struct GatewayStatusWire {
    /// 外部客户端与 CLI 的访问意图。
    pub enabled: bool,
    /// 桌面监听的持久化意图，`running` 表示实际状态。
    pub app_enabled: bool,
    pub running: bool,
    pub port: Option<u16>,
    /// owner 被活着的异 variant 持有(§14.5 开关置灰 + tooltip 的数据源)。
    pub blocked_by: Option<String>,
    pub claude_direct: bool,
    pub strict_unknown: bool,
    /// 网关独立脱敏档位的前端名(strict | balanced | aggressive;
    /// 2026-10-22 解耦 —— 不再跟随聊天档;SettingsGateway select 的
    /// 数据源与回显)。
    pub scrub_level: String,
    pub tokenized_requests: u64,
    pub warned_events: u64,
    /// 未知路径 strict 403 拒绝 + 实际透传;不含 ChatGPT 路径闸 400。
    pub unknown_paths: u64,
    /// §19(2026-10-14):当前内存快照的全量目录(§18.2)—— 面板「网关内
    /// 可切换模型」清单的数据源。只含 provider/model 身份与显示名 / 两族
    /// 可用性,零 key 零端点值;网关未在本进程监听(未启用 / 异 variant
    /// 持有)→ 空数组(此刻本进程的快照不是事实源,不展示比展示陈旧值诚实)。
    pub catalog: Vec<GatewayCatalogRowWire>,
    /// 投影诊断(2026-10-20 批次一 Task 5,spec §5.2):agent_id → 该 agent
    /// 协议下被排除的 (provider, model) 与原因;sync 最近一次计算的注册表
    /// 快照。模型 id 属配置元数据,可携带;零 key 零端点值。Agents 详情页
    /// 「模型网关」卡警示行 + SettingsModels 详情「接入状态」区的数据源。
    pub projection_diag: Vec<AgentProjectionDiagWire>,
    /// 2026-10-20(批次一 §6.1,spec §6.1):流式 idle 看门狗中止次数 /
    /// 流中途断流次数 —— app_log warn(`gateway_upstream_idle_timeout`)
    /// 之外的可观测面。纯计数,零内容(不记 URL / key / 响应体)。
    pub upstream_timeouts: u64,
    pub upstream_stream_errors: u64,
}

/// 单 agent 投影诊断(2026-10-20 批次一 Task 5)的 wire 投影:复用
/// `agent_model_sync::ProjectionExclusion`(`#[serde(rename_all = "snake_case")]`
/// 已 Serialize),壳层不再重复定义。
#[derive(Debug, Clone, Serialize)]
pub struct AgentProjectionDiagWire {
    pub agent_id: String,
    pub included: usize,
    pub included_by_provider: std::collections::BTreeMap<String, usize>,
    pub excluded: Vec<agent_model_sync::ProjectionExclusion>,
    /// 2026-10-21(final fix wave · review I1):本次诊断的**凭据判定是否
    /// 权威**。false = 凭据状态未知(网关未运行 / 快照不可用)—— 消费方
    /// **不得**把「没记排除」读成「已接入」,也不得渲染「凭据未就绪」。
    pub authoritative: bool,
}

/// §19:目录行的 wire 投影(`RouteSnapshot.catalog` 的展示子集)。
/// 2026-10-16(Task 9):行 = provider × 模型,身份键换
/// `provider_id` + `model_id`(目录 key 为 `<provider_id>:<model_id>`),
/// 另带 `provider_name` 供面板分组展示;零 key 零端点值。
/// 2026-10-19(Task 4):按协议切片展开(`anthropic` / `openai` 兼容布尔
/// 由 `routes` 派生,`openai_chat` / `openai_responses` 精确到协议)+
/// `alias` / 模型元数据 / `credential_ready` 布尔(绝不回 key)—— 消费方
/// 是 Agents 网关卡片的目录区(spec §5.1)。
#[derive(Debug, Clone, Serialize)]
pub struct GatewayCatalogRowWire {
    pub provider_id: String,
    pub model_id: String,
    pub provider_name: String,
    pub display_name: String,
    /// `kaya/<别名段>` 全形状(别名段链:模型级 slug → legacy_entry_id →
    /// provider_id;与 `CatalogEntry::alias_segment` 同源)。
    pub alias: String,
    /// anthropic / openai **族**切片是否可用(面板按 agent 族过滤的兼容
    /// 字段;2026-10-19 起由 `routes` 派生,精确协议见下面两个布尔)。
    pub anthropic: bool,
    pub openai: bool,
    pub openai_chat: bool,
    pub openai_responses: bool,
    /// 网关是否原样转发压缩与计数子路径，供应商是否接受由上游决定。
    pub responses_compact_passthrough: bool,
    pub anthropic_count_tokens_passthrough: bool,
    /// 模型启用态(库侧元数据;行能进目录说明装配时它至少有一个可解析
    /// 切片)。
    pub enabled: bool,
    /// 凭据就绪(装配期凭据材料非空,或本地端点免 key)—— 只回布尔。
    pub credential_ready: bool,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub vision: bool,
    /// 思考能力(2026-10-22):显式声明 ∪ 目录 `reasoning` 蒸馏
    /// (`model_library::model_supports_thinking` 单一推导);前端据此渲染
    /// 「思考」徽标。
    pub thinking: bool,
    /// "auto" | "manual"(库侧 `ProviderModel.source`)。
    pub source: String,
    /// 适配徽标(单值;一行多协议时按 Protocol 序取首个带适配的切片):
    /// `"responses_to_chat"` = 该行的 Responses 切片由 Chat 上游适配而来;
    /// `"chat_to_responses"` / `"anthropic_to_responses"` = ChatGPT 订阅的
    /// **反向**适配(Chat / Anthropic 入站 → Responses 上游,2026-10-27);
    /// 原生切片 / 无适配 → `None`。
    pub adapter: Option<String>,
    pub adapters: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewaySetEnabledArgs {
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewaySetFlagsArgs {
    #[serde(default)]
    pub external_access: Option<bool>,
    #[serde(default)]
    pub claude_direct: Option<bool>,
    #[serde(default)]
    pub strict_unknown: Option<bool>,
    /// 流式空闲看门狗秒数(2026-10-20 批次一 §6.1,spec §7.2):范围
    /// 10..=3600,None = 不变更。变更即重推快照,对**新连接**生效
    /// (既有在途连接按其请求期读到的快照值跑完)。
    #[serde(default)]
    pub stream_idle_timeout_secs: Option<u64>,
}

/// 用户令牌表条目(§14.4):truth 是用户主动创建的数据(经 UI 编辑,
/// 回传前端是设计内行为,与 vault / 条目 key 的纪律不同)。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenMapEntryWire {
    pub truth: String,
    pub token: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayTokenMapSetArgs {
    pub entries: Vec<TokenMapEntryWire>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewaySetScrubLevelArgs {
    /// 前端档位名(strict | balanced | aggressive;语义反转的唯一映射
    /// 来源是 `ScrubLevel::frontend_name_to_scrub_level`)。
    pub level: String,
}

// ─── 状态拼装 ──────────────────────────────────────────────────────────

fn effective_scrub_level(home: &Path, cfg: &GatewayConfig) -> ScrubLevel {
    if cfg.scrub_level_decoupled != Some(true)
        && config::load_migration_state(home).version < config::MIGRATION_SCRUB_LEVEL_DECOUPLED
    {
        return ScrubLevel::Minimal;
    }
    cfg.scrub_level
        .as_deref()
        .map(ScrubLevel::frontend_name_to_scrub_level)
        .unwrap_or(ScrubLevel::Minimal)
}

fn stream_idle_timeout_secs(cfg: &GatewayConfig) -> u64 {
    cfg.stream_idle_timeout_secs
        .filter(|seconds| validate_stream_idle_secs(*seconds).is_ok())
        .unwrap_or(config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS)
}

pub(crate) fn status_of(state: &GatewayTauriState) -> GatewayStatusWire {
    let cfg = config::load_config(&state.home);
    let (running, port) = {
        let handle = state.handle.lock().unwrap();
        (handle.is_some(), handle.as_ref().map(|h| h.port))
    };
    let (tokenized_requests, warned_events, unknown_paths) = state.core.counters();
    // 2026-10-20(批次一 §6.1):上游中止计数独立透出(纯计数,零内容)。
    let (upstream_timeouts, upstream_stream_errors) = state.core.upstream_counters();
    // §19:目录只在本进程持有监听时透出(此刻它的内存快照才是路由事实);
    // 未启用 / 异 variant 持有 → 空,面板不展示陈旧清单。
    let catalog = if cfg.enabled && running {
        let snap = state.core.snapshot();
        // 路由真相在快照,模型元数据在库(快照行不带 context / vision /
        // source):状态投影按 `<provider_id>:<model_id>` join 一次库读。
        // 库读失败 → 空表,行取中性缺省(见 `catalog_row_wire`)。
        let meta = catalog_row_meta(&state.home);
        let mut rows: Vec<GatewayCatalogRowWire> = snap
            .catalog
            .values()
            .map(|e| {
                let key = format!("{}:{}", e.provider_id, e.model_id);
                catalog_row_wire(e, meta.get(&key))
            })
            .collect();
        rows.sort_by(|a, b| {
            a.provider_id
                .cmp(&b.provider_id)
                .then(a.model_id.cmp(&b.model_id))
        });
        rows
    } else {
        Vec::new()
    };
    GatewayStatusWire {
        enabled: cfg.enabled,
        app_enabled: cfg.listener_enabled(),
        running,
        port,
        blocked_by: config::blocking_owner(&state.home, &state.variant).map(|o| o.variant),
        claude_direct: cfg.claude_direct,
        strict_unknown: cfg.strict_unknown,
        scrub_level: effective_scrub_level(&state.home, &cfg)
            .frontend_name()
            .to_string(),
        tokenized_requests,
        warned_events,
        unknown_paths,
        catalog,
        // 2026-10-20(批次一 Task 5):投影诊断全量透出 —— sync 注册表的快照;
        // 该注册表按 agent 聚合,前端按 agent_id 过滤即可。未运行 / 刚启动
        // 还没跑过 sync → 空数组(等同 catalog:此刻不是事实源,不展示)。
        projection_diag: agent_model_sync::all_projection_diags()
            .into_iter()
            .map(|(agent_id, d)| AgentProjectionDiagWire {
                agent_id,
                included: d.included,
                included_by_provider: d.included_by_provider,
                excluded: d.excluded,
                authoritative: d.authoritative,
            })
            .collect(),
        upstream_timeouts,
        upstream_stream_errors,
    }
}

/// isolated-test 验收沙箱闸的**只读**端口出口(设计 §7 修订,Task 3):
/// 仅在本进程**实际持有**网关 listener 且 `KAYA_VERIFY_FIXTURE_PORT` 为
/// 合法非零端口时返回 `Some((网关实际端口, fixture 端口))`;其余一律
/// None —— 调用方(`create_shell_session` 沙箱闸)据此返回
/// `sandbox_unavailable: gateway_not_ready`,**绝不**用 config 持久端口
/// 或默认值顶替「listener 真在跑」这一事实(策略允许端口必须精确)。
#[cfg_attr(not(feature = "isolated-test"), allow(dead_code))]
pub(crate) fn current_runtime_ports<R: tauri::Runtime>(app: &AppHandle<R>) -> Option<(u16, u16)> {
    let state = app.try_state::<GatewayTauriState>()?;
    let port = state.handle.lock().ok()?.as_ref()?.port;
    if port == 0 {
        return None;
    }
    let fixture: u16 = std::env::var("KAYA_VERIFY_FIXTURE_PORT")
        .ok()?
        .parse()
        .ok()?;
    if fixture == 0 {
        return None;
    }
    Some((port, fixture))
}

/// 目录行的库侧元数据(`<provider_id>:<model_id>` → 行元数据;2026-10-19
/// Task 4)。快照只承载路由真相,`enabled` / context / vision / source 这类
/// 展示元数据仍以库为单一事实源;状态命令按需读一次(与
/// `config::load_config` 同类同步读,失败一律降级 —— 元数据读不出来绝不
/// 让网关状态命令报错)。
fn catalog_row_meta(home: &Path) -> HashMap<String, CatalogRowMeta> {
    // 与 `model_library::store_path()` 同一路径(`<home>/.kaya/model-library.json`;
    // 生产里 `state.home` = `get_home_dir()`,测试可注入 tempdir)。
    let store_path = home.join(".kaya").join("model-library.json");
    let Ok(store) = model_library::load_library(&store_path) else {
        return HashMap::new();
    };
    let Ok(providers) = model_library::providers_of(&store) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for p in &providers {
        // 每个 provider 只反查一次目录条目(2026-10-22 review S1-2):
        // 逐模型再反查会把「单次约 200-400 次 URL 解析」放大一个数量级。
        let catalog = crate::model_discovery::catalog_provider_for(p);
        for m in &p.models {
            let (context_window, max_output_tokens) =
                model_library::effective_token_limits(m, catalog);
            out.insert(
                format!("{}:{}", p.id, m.id),
                CatalogRowMeta {
                    enabled: m.enabled,
                    context_window,
                    max_output_tokens,
                    // 三态收敛成**有效布尔**(2026-10-24 匹配收敛):显式
                    // on/off > 目录 `input_modalities` > LiteLLM 快照
                    // (`vision_effective_with_catalog`,与 agent 投影 / 前端
                    // `imageCapability` 同一条链)。此前是「只有显式 off 算
                    // 否」,auto 一律显示为视觉 —— 目录说没有 image 模态时
                    // 徽标与实际能力相反。
                    vision: crate::litellm_vision::vision_effective_with_catalog(
                        m.vision.as_deref(),
                        &m.id,
                        catalog,
                    ),
                    // 思考能力:显式声明 ∪ 目录 reasoning 蒸馏(单一推导点
                    // `model_supports_thinking`,与配置优化事实底座 / kimi
                    // 投影同源)。
                    thinking: model_library::model_supports_thinking_with_catalog(m, catalog),
                    source: m.source.clone(),
                },
            );
        }
    }
    out
}

/// 目录行的库侧元数据(展示面;见 [`catalog_row_meta`])。
#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogRowMeta {
    enabled: bool,
    context_window: Option<u64>,
    max_output_tokens: Option<u64>,
    vision: bool,
    thinking: bool,
    source: String,
}

/// `GatewayCatalogRowWire.adapter` 的 wire 形态(前端按它渲染适配徽标)。
/// `pub(crate)`(2026-10-19 全量目录 Task 13):agent 配置写入侧
/// (codex catalog 适配行标记、agent_model_sync 投影行)共用本常量。
/// 2026-10-28:**值来自 `AdapterKind::as_str()` 这一单一来源**(`const fn`,
/// 故这里仍是编译期常量),不再手写字符串 —— 新增适配形态只改 core。
pub(crate) const ADAPTER_RESPONSES_TO_CHAT: &str = AdapterKind::ResponsesToChat.as_str();

/// 单行的 wire 投影(2026-10-19 Task 4):路由真相来自快照行(`routes` 派生
/// 协议布尔与适配形态),展示元数据来自库侧元数据。`meta == None` = 该行
/// 不在库里(库读失败 / 已被删)—— 行能进目录说明装配时模型启用且有可
/// 解析切片,故 `enabled` 取 true、`source` 取库缺省 "manual"。
fn catalog_row_wire(entry: &CatalogEntry, meta: Option<&CatalogRowMeta>) -> GatewayCatalogRowWire {
    let has = |protocol: Protocol| entry.routes.contains_key(&protocol);
    let passes_subpath = |protocol: Protocol| {
        entry.routes.get(&protocol).is_some_and(|route| {
            route.adapter.is_none()
                && route.upstream_flavor != Some(UpstreamFlavor::ChatgptResponses)
        })
    };
    let adapters: Vec<String> = entry
        .routes
        .values()
        .filter_map(|r| r.adapter.map(adapter_wire))
        .collect();
    GatewayCatalogRowWire {
        provider_id: entry.provider_id.clone(),
        model_id: entry.model_id.clone(),
        provider_name: entry.provider_name.clone(),
        display_name: entry.display_name.clone(),
        alias: format!("kaya/{}", entry.alias_segment()),
        anthropic: has(Protocol::Anthropic),
        openai: has(Protocol::OpenAiChat) || has(Protocol::OpenAiResponses),
        openai_chat: has(Protocol::OpenAiChat),
        openai_responses: has(Protocol::OpenAiResponses),
        responses_compact_passthrough: passes_subpath(Protocol::OpenAiResponses),
        anthropic_count_tokens_passthrough: passes_subpath(Protocol::Anthropic),
        enabled: meta.map(|m| m.enabled).unwrap_or(true),
        credential_ready: credential_ready_of(&entry.routes),
        context_window: meta.and_then(|m| m.context_window),
        max_output_tokens: meta.and_then(|m| m.max_output_tokens),
        vision: meta.map(|m| m.vision).unwrap_or(false),
        thinking: meta.map(|m| m.thinking).unwrap_or(false),
        source: meta
            .map(|m| m.source.clone())
            .unwrap_or_else(|| "manual".to_string()),
        adapter: adapters.first().cloned(),
        adapters,
    }
}

/// 适配形态的 wire 串(单一来源 = `AdapterKind::as_str`)。
fn adapter_wire(adapter: AdapterKind) -> String {
    adapter.as_str().to_string()
}

/// 行的凭据就绪判定(2026-10-19 Task 4;只回布尔,绝不回 key):装配期
/// 解析到凭据材料的切片(api_key 非空 / oauth bearer)即就绪;无凭据材料的
/// 本地端点(Ollama / LM Studio / vLLM)免 key,同样就绪 —— 与
/// `provider_chat` 的 keyless 放行、前端 `hasUsableChatCredential` 同口径。
///
/// 2026-10-27(OpenAI ChatGPT 订阅):ChatGPT 上游**强制**要求账号身份头
/// —— 缺账号身份 = 无凭据(**不得**标就绪,否则全量目录候选投影会拿一个
/// 注定 401 的 provider 去装配 agent 配置)。
fn credential_ready_of(routes: &std::collections::BTreeMap<Protocol, EntryRoute>) -> bool {
    routes.values().any(|r| {
        if r.upstream_flavor == Some(UpstreamFlavor::ChatgptResponses) {
            return r.api_key.is_some()
                && r.account_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .is_some();
        }
        r.api_key.is_some() || kaya_core::llm::openai_compatible::is_local_base_url(&r.base_url)
    })
}

// ─── 启停(owner 互斥)──────────────────────────────────────────────────

/// enable 第一段(M3,T9 review 收口):幂等短路 + claim owner。**必须先于
/// 快照推送调用** —— 被活着的异 variant 阻塞时在这里就返回,零 keychain
/// I/O。已在跑 → `Ok(None)`(调用方按幂等成功处理,直接回 status)。
fn claim_for_enable(state: &GatewayTauriState) -> Result<Option<GatewayConfig>, String> {
    state.ensure_not_exiting()?;
    if state.handle.lock().unwrap().is_some() {
        return Ok(None);
    }
    claim_gateway_owner(state, config::load_config(&state.home).port)?;
    prepare_for_enable(state)
        .map(Some)
        .map_err(|error| state.release_owner_after_error(error))
}

/// 调用方已认领 owner，并负责启动失败后的对账和释放。
fn prepare_for_enable(state: &GatewayTauriState) -> Result<GatewayConfig, String> {
    state.ensure_not_exiting()?;
    migrate_gateway_settings(&state.home, &state.variant)?;
    config::with_owner_authority(&state.home, &state.variant, || {
        let key = config::token_key(&state.home)
            .map_err(|error| format!("token.key 不可用(修复或删除后重试): {error}"))?;
        let entries = config::load_user_token_map_checked(&state.home)?;
        let mut signing_key = state.signing_key.lock().unwrap();
        let tokenizer = state.core.tokenizer();
        let mut tokenizer = tokenizer.lock();
        if *signing_key == Some(key) {
            tokenizer
                .set_user_map(entries)
                .map_err(|error| error.to_string())?;
        } else {
            let mut updated = Tokenizer::new(key, Vec::new());
            updated
                .set_user_map(entries)
                .map_err(|error| error.to_string())?;
            *tokenizer = updated;
            *signing_key = Some(key);
        }
        Ok(())
    })?;
    // 首次推送路由之前就签发全量 token。落盘失败时不开始监听。
    let (cfg, saved) = state.persist_config(|cfg| {
        for agent_id in crate::agent_config::SUPPORTED_AGENT_IDS {
            config::ensure_placeholder_token(cfg, agent_id);
        }
    });
    saved?;
    Ok(cfg)
}

fn claim_gateway_owner(state: &GatewayTauriState, port: u16) -> Result<(), String> {
    match config::claim_owner(&state.home, &state.variant, port) {
        OwnerClaim::BlockedBy { variant, .. } => Err(format!("gateway_owner_blocked:{variant}")),
        OwnerClaim::Acquired => Ok(()),
        OwnerClaim::Failed(error) => Err(error),
    }
}

struct SnapshotPush {
    epoch: u64,
    baseline: Arc<RouteSnapshot>,
    // 启动尚未有监听。运行期推送固定开始时的监听实例。
    listener: Option<kaya_core::net::proxy::SendGate>,
}

struct StagedRouteSnapshot {
    push: SnapshotPush,
    snapshot: RouteSnapshot,
    notes: SnapshotNotes,
}

impl StagedRouteSnapshot {
    /// 只发布当代结果。单个凭据读取故障不应把其它路由留在旧配置上。
    fn commit_live(self, state: &GatewayTauriState) -> Result<bool, String> {
        if !state.swap_if_current(self.push, self.snapshot) {
            return Ok(false);
        }
        let outcome = if config::load_config(&state.home).enabled {
            self.notes.require_bound_credentials()
        } else {
            Ok(())
        };
        log_snapshot_notes(self.notes);
        outcome.map(|()| true)
    }
}

/// 路由与启动同批提交。磁盘确认前 listener 只保留端口，尚未处理连接。
fn publish_listener(
    state: &GatewayTauriState,
    mut staged: StagedRouteSnapshot,
    listener: BoundGatewayListener,
) -> Result<bool, String> {
    {
        let _guard = state.push_lock.lock().unwrap();
        state.ensure_not_exiting()?;
        if !state.push_is_current(staged.push.epoch) {
            return Ok(false);
        }
        if config::load_config(&state.home).enabled {
            staged.notes.require_bound_credentials()?;
        }
        let port = listener.port();
        claim_gateway_owner(state, port)?;
        let log_owner = config::begin_log_owner(&state.home, &state.variant)?;
        let (cfg, saved) = state.persist_config(|cfg| {
            cfg.app_enabled = Some(true);
            cfg.port = port;
        });
        saved?;
        // 启动预载不等待策略保存，用同批确认的最新配置完成首份快照。
        staged.snapshot.scrub_level = effective_scrub_level(&state.home, &cfg);
        staged.snapshot.strict_unknown = cfg.strict_unknown;
        staged.snapshot.stream_idle_timeout_secs = stream_idle_timeout_secs(&cfg);
        let mut handle = state.handle.lock().unwrap();
        state.publish_snapshot(staged.push, staged.snapshot, false);
        *handle = Some(listener.start_with_log_owner(state.core.clone(), log_owner, cfg.enabled));
        state.live_port.store(port, Ordering::SeqCst);
    }
    log_snapshot_notes(staged.notes);
    Ok(true)
}

/// 启动失败由调用方对账和释放 owner。换代后重新装配，避免首个请求使用旧路由。
async fn start_listener<F>(
    state: &GatewayTauriState,
    cfg: GatewayConfig,
    mut stage: impl FnMut() -> F,
) -> Result<(), String>
where
    F: std::future::Future<Output = Result<Option<StagedRouteSnapshot>, String>> + Send,
{
    for _ in 0..2 {
        state.ensure_not_exiting()?;
        let Some(staged) = stage().await? else {
            continue;
        };
        state.ensure_not_exiting()?;
        let listener = bind_gateway_listener(cfg.port).await?;
        let publish = || publish_listener(state, staged, listener);
        let published = match tokio::runtime::Handle::current().runtime_flavor() {
            tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(publish),
            _ => publish(),
        }?;
        if published {
            return Ok(());
        }
    }
    warn_snapshot_discarded();
    Err(SNAPSHOT_DISCARDED.to_string())
}

async fn finish_enable<F>(
    state: &GatewayTauriState,
    cfg: GatewayConfig,
    stage: impl FnMut() -> F,
) -> Result<(), String>
where
    F: std::future::Future<Output = Result<Option<StagedRouteSnapshot>, String>> + Send,
{
    start_listener(state, cfg, stage)
        .await
        .map_err(|error| state.release_owner_after_error(error))
}

/// 守卫 `claim_for_enable` 认领的 `owner.json`：若外层任务在 `finish_enable(...).await`
/// 挂起期间被取消（例如桌面 Chat preflight abort），在退出 `toggle_lock` 作用域前
/// 同步释放未落定监听器的 owner 占位，防止活进程残留无监听句柄的假占用。
struct PendingOwnerClaimGuard<'a> {
    state: &'a GatewayTauriState,
    armed: bool,
}

impl<'a> PendingOwnerClaimGuard<'a> {
    fn new(state: &'a GatewayTauriState) -> Self {
        Self { state, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingOwnerClaimGuard<'_> {
    fn drop(&mut self) {
        if self.armed && !self.state.is_exiting() && self.state.handle.lock().unwrap().is_none() {
            let _ = self.state.release_owner();
        }
    }
}

/// 持有 `state.toggle_lock` 时认领 owner 并启动监听；返回 `Ok(false)` 表示
/// 监听已在运行（幂等跳过）。
async fn claim_and_finish_enable_locked<F>(
    state: &GatewayTauriState,
    _toggle: &tokio::sync::MutexGuard<'_, ()>,
    mut stage: impl FnMut(SnapshotPush) -> F,
) -> Result<bool, String>
where
    F: std::future::Future<Output = Result<Option<StagedRouteSnapshot>, String>> + Send,
{
    let Some(cfg) = claim_for_enable(state)? else {
        return Ok(false);
    };
    let mut owner_guard = PendingOwnerClaimGuard::new(state);
    let result = finish_enable(state, cfg, || stage(state.begin_push())).await;
    // `finish_enable` 失败路径已调用 `release_owner_after_error`，此处统一撤防。
    owner_guard.disarm();
    result?;
    Ok(true)
}

/// 先持久化停用意图。写入失败时保留监听与归属，现有 Agent 仍可使用。
/// 调用方在监听停止及 Agent 撤销完成后释放 owner。
#[cfg(test)]
fn disable_gateway_config(cfg: &mut GatewayConfig) {
    cfg.enabled = false;
    cfg.app_enabled = Some(false);
}

#[cfg(test)]
async fn disable_listener(state: &GatewayTauriState) -> Result<(), String> {
    let take_listener = || {
        let mut publication = state.push_lock.lock().unwrap();
        state.ensure_not_exiting()?;
        {
            let handle = state.handle.lock().unwrap();
            let commit = || state.persist_config(disable_gateway_config).1;
            if let Some(handle) = handle.as_ref() {
                handle.retire_after(commit)?;
            } else {
                commit()?;
            }
        }
        state.advance_push_epoch();
        let handle = state.take_handle();
        publication.disable_revoke_pending |= handle.is_some();
        Ok::<_, String>(handle)
    };
    let handle = match tokio::runtime::Handle::current().runtime_flavor() {
        tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(take_listener),
        _ => take_listener(),
    }?;
    if let Some(h) = handle {
        h.stop_with_timeout(STOP_GRACE).await;
    }
    Ok(())
}

/// M2(T9 review 收口):写共享 `config.json` / 共享令牌表的命令
/// (set_flags / set_scrub_level / token_map_set)在落笔前 fail-closed ——
/// owner 被活着的异 variant 持有时本进程「不参与写配置」(§14.5,与置灰
/// 开关同一语义;命令行 / 深链绕开 UI 直接调命令也拦得住)。
fn ensure_not_blocked(state: &GatewayTauriState) -> Result<(), String> {
    if let Some(owner) = config::blocking_owner(&state.home, &state.variant) {
        return Err(format!("gateway_owner_blocked:{}", owner.variant));
    }
    Ok(())
}

/// disable 的 owner 闸(2026-10-14 复审 Important-3):本进程**未持有
/// listener** 且 owner 被活着的异 variant 持有时 fail-closed(sentinel
/// 与 ensure_not_blocked 同形)—— 否则 disable 会把共享 config 写成
/// enabled=false,owner 进程下一次 sync 读到 Disabled 把全部 agent 配置
/// 收敛回直连,而 owner 监听器还在跑(静默隐私降级 + 状态漂移)。
/// fail-safe 保留:本进程真持有 listener(是 owner)时 disable 照常放行。
#[cfg(test)]
fn ensure_disable_allowed(state: &GatewayTauriState) -> Result<(), String> {
    if state.handle.lock().unwrap().is_none() {
        ensure_not_blocked(state)?;
    }
    Ok(())
}

/// §17.3(2026-10-14):per-agent 开关命令(`agents_model_set_via_gateway`,
/// 命令体在 model_library)的 owner 闸 —— 与 `ensure_not_blocked` 同
/// sentinel 同语义。活异 variant 持有时置位只写库文件而 agent 配置归
/// owner 的收敛循环管,会造成「开关开了、配置不动」的假状态,fail-closed。
pub(crate) fn ensure_switch_allowed(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<GatewayTauriState>();
    ensure_not_blocked(&state)
}

// ─── RouteSnapshot 推送(§15.4)─────────────────────────────────────────

/// 401 强制刷新接缝的生产实现(Task 6):core 只定义
/// [`RouteAuthHook`]。壳层使用已验证的 provider 快照解析凭据
/// (ForceAfter401;单飞 / expired 短路由 AuthRuntime 保证)与
/// `mark_expired`。token 只在接口上流动,绝不落日志 / IPC。
struct GatewayRouteAuthHook {
    app: AppHandle,
}

pub(crate) fn clear_builtin_chat_token_cache_if_matches(auth: &AuthState, rejected_token: &str) {
    let mut cache = auth.chat_token_cache.lock();
    if cache
        .as_ref()
        .is_some_and(|(_, tok, _, _)| tok == rejected_token)
    {
        *cache = None;
    }
}

fn is_route_no_credential_error(error: &str) -> bool {
    error.starts_with("entitlement:") || crate::provider_auth::is_no_credential_sentinel(error)
}

#[derive(PartialEq, Eq, Hash)]
struct OAuthRouteScope<'a> {
    provider: &'a str,
    preset: &'a str,
    base_url: &'a str,
    protocol: Protocol,
    adapter: Option<AdapterKind>,
    flavor: Option<UpstreamFlavor>,
}

impl<'a> OAuthRouteScope<'a> {
    fn of(route: &'a EntryRoute) -> Option<Self> {
        let preset = route.oauth_preset_id.as_deref()?;
        if preset.is_empty() || route.provider_id.is_empty() {
            return None;
        }
        Some(Self {
            provider: &route.provider_id,
            preset,
            base_url: &route.base_url,
            protocol: route.protocol?,
            adapter: route.adapter,
            flavor: route.upstream_flavor,
        })
    }
}

fn credential_pair(route: &EntryRoute) -> (Option<&str>, Option<&str>) {
    (route.api_key.as_deref(), route.account_id.as_deref())
}

fn oauth_credentials_by_scope(
    snapshot: &RouteSnapshot,
) -> HashMap<OAuthRouteScope<'_>, Option<&EntryRoute>> {
    let mut scopes = HashMap::<_, Option<&EntryRoute>>::new();
    for route in snapshot
        .routes
        .values()
        .chain(
            snapshot
                .native_chat_routes
                .iter()
                .flat_map(|routes| routes.values()),
        )
        .chain(
            snapshot
                .catalog
                .values()
                .flat_map(|entry| entry.routes.values()),
        )
    {
        let Some(scope) = OAuthRouteScope::of(route) else {
            continue;
        };
        scopes
            .entry(scope)
            .and_modify(|previous| {
                if previous.is_some_and(|r| credential_pair(r) != credential_pair(route)) {
                    *previous = None;
                }
            })
            .or_insert(Some(route));
    }
    scopes
}

fn reconcile_staged_oauth(
    baseline: &RouteSnapshot,
    current: &RouteSnapshot,
    staged: &mut RouteSnapshot,
    runtime: &crate::provider_auth::AuthRuntime,
) {
    let changed = (!std::ptr::eq(baseline, current)).then(|| {
        (
            oauth_credentials_by_scope(baseline),
            oauth_credentials_by_scope(current),
        )
    });
    let mut expired_providers = HashMap::new();
    for route in staged
        .routes
        .values_mut()
        .chain(
            staged
                .native_chat_routes
                .iter_mut()
                .flat_map(|routes| routes.values_mut()),
        )
        .chain(
            staged
                .catalog
                .values_mut()
                .flat_map(|entry| entry.routes.values_mut()),
        )
    {
        if !route.oauth_bearer || route.auth != RouteAuth::Bearer || route.api_key.is_none() {
            continue;
        }
        let Some(scope) = OAuthRouteScope::of(route) else {
            continue;
        };
        if !expired_providers.contains_key(scope.provider) {
            expired_providers.insert(
                scope.provider.to_string(),
                runtime.is_expired(scope.provider),
            );
        }
        // 与装配时使用同一供应商过期标记。新切片也不能装入已过期的旧凭据。
        if expired_providers[scope.provider] {
            route.clear_oauth_bearer();
            continue;
        }
        let Some((old, latest)) = changed.as_ref().and_then(|(before, after)| {
            Some((
                before.get(&scope).copied().flatten()?,
                after.get(&scope).copied().flatten()?,
            ))
        }) else {
            continue;
        };
        if credential_pair(old) != credential_pair(route)
            || old.auth != RouteAuth::Bearer
            || !old.oauth_bearer
            || credential_pair(old) == credential_pair(latest)
        {
            continue;
        }
        // 只给仍带基线凭据的切片合并同源 CAS。
        if latest.api_key.is_none() {
            route.clear_oauth_bearer();
        } else if latest.auth == RouteAuth::Bearer
            && latest.oauth_bearer
            && latest.account_id == route.account_id
        {
            route.api_key.clone_from(&latest.api_key);
        }
    }
}

#[cfg(test)]
fn oauth_provider_matches_gateway_route(
    providers: &[model_library::ModelProvider],
    route: &EntryRoute,
) -> bool {
    oauth_provider_matches_route_for_scope(providers, route, ProxyScope::Gateway)
}

fn oauth_provider_matches_route_for_scope(
    providers: &[model_library::ModelProvider],
    route: &EntryRoute,
    scope: ProxyScope,
) -> bool {
    let mut candidates = providers
        .iter()
        .filter(|provider| provider.id == route.provider_id);
    let Some(provider) = candidates.next() else {
        return false;
    };
    if candidates.next().is_some()
        || model_library::provider_auth_kind(provider) != "oauth"
        || route.oauth_preset_id.is_none()
        || provider.preset_id != route.oauth_preset_id
        || upstream_flavor_for(provider) != route.upstream_flavor
        || !crate::provider_auth::oauth_endpoints_allowlisted(provider)
    {
        return false;
    }
    let Some(protocol) = route.protocol else {
        return false;
    };
    let Some(model) = provider.models.iter().find(|model| model.id == route.model) else {
        return false;
    };
    if scope == ProxyScope::Models && protocol == Protocol::OpenAiChat && route.adapter.is_none() {
        return model.enabled
            && crate::provider_chat::chat_base_url(provider, model).is_some_and(|url| {
                kaya_core::llm::openai_compatible::normalize_base_url(&url) == route.base_url
            });
    }
    agent_model_sync::gateway_protocol_slice(provider, model, protocol)
        .is_some_and(|slice| slice.base_url == route.base_url && slice.adapter == route.adapter)
}

fn finish_gateway_oauth_refresh(
    runtime: &crate::provider_auth::AuthRuntime,
    route: &EntryRoute,
    refreshed: crate::provider_auth::ResolvedBearer,
) -> Result<RefreshedBearer, String> {
    if runtime.is_expired(&route.provider_id)
        || (route.upstream_flavor == Some(UpstreamFlavor::ChatgptResponses)
            && route.account_id != refreshed.account_id)
        || !runtime
            .cached_bundle(&route.provider_id)
            .is_some_and(|bundle| {
                bundle.access_token.trim() == refreshed.token
                    && (route.upstream_flavor != Some(UpstreamFlavor::ChatgptResponses)
                        || bundle.account_id == refreshed.account_id)
            })
    {
        return Err("gateway_oauth_route_changed".into());
    }
    Ok(RefreshedBearer {
        token: refreshed.token,
        account_id: refreshed.account_id,
    })
}

impl RouteAuthHook for GatewayRouteAuthHook {
    fn force_refresh_for_scope<'a>(
        &'a self,
        route: &'a EntryRoute,
        rejected_token: &'a str,
        scope: ProxyScope,
        authority: kaya_core::net::proxy::SendGate,
    ) -> futures::future::BoxFuture<'a, Result<RefreshedBearer, String>> {
        let auth = self.app.state::<AuthState>();
        let (region, staging) = (
            auth.region(),
            auth.staging.load(std::sync::atomic::Ordering::Relaxed),
        );
        let rejected_token = rejected_token.to_string();
        Box::pin(async move {
            const ROUTE_CHANGED: &str = "gateway_oauth_route_changed";
            let path = self.app.state::<GatewayTauriState>().model_library_path();
            let (providers, library) =
                crate::provider_chat::read_library_send_authority(path.clone()).await?;
            if !oauth_provider_matches_route_for_scope(&providers, route, scope) {
                return Err(ROUTE_CHANGED.into());
            }
            let refreshed = crate::provider_auth::resolve_gateway_oauth_bearer(
                region,
                staging,
                &providers,
                &route.provider_id,
                scope,
                crate::provider_auth::ResolveMode::ForceAfter401 {
                    rejected_token: Some(rejected_token),
                },
                crate::provider_auth::OAuthRefreshAuthority {
                    library,
                    send: authority,
                },
            )
            .await?;
            let (current, _) = crate::provider_chat::read_library_send_authority(path).await?;
            let runtime = crate::provider_auth::auth_runtime();
            if !oauth_provider_matches_route_for_scope(&current, route, scope) {
                return Err(ROUTE_CHANGED.into());
            }
            finish_gateway_oauth_refresh(runtime, route, refreshed)
        })
    }

    fn mark_expired<'a>(
        &'a self,
        route: &'a EntryRoute,
        rejected_token: &'a str,
    ) -> futures::future::BoxFuture<'a, ()> {
        self.mark_expired_for_scope(route, rejected_token, ProxyScope::Gateway)
    }

    fn mark_expired_for_scope<'a>(
        &'a self,
        route: &'a EntryRoute,
        rejected_token: &'a str,
        scope: ProxyScope,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Ok(providers) = model_library::read_providers_async().await {
                if oauth_provider_matches_route_for_scope(&providers, route, scope) {
                    self.app
                        .state::<GatewayTauriState>()
                        .mark_oauth_expired(
                            crate::provider_auth::auth_runtime(),
                            &route.provider_id,
                            rejected_token,
                        )
                        .await;
                }
            }
        })
    }

    /// review M-3:无凭据类哨兵 → core 清 route bearer(避免旧 token 反复
    /// 触发「401 → 刷新失败」);哨兵表单一来源在 provider_auth，并覆盖 Builtin `/chat` `entitlement:`。
    fn is_no_credential_error(&self, error: &str) -> bool {
        is_route_no_credential_error(error)
    }
}

/// setup 尾部同步装配，先于异步 boot 或手动启动。
fn install_route_auth_hook(app: &AppHandle) {
    let state = app.state::<GatewayTauriState>();
    state
        .core
        .set_auth_hook(std::sync::Arc::new(GatewayRouteAuthHook {
            app: app.clone(),
        }));
}

/// 库 provider + 绑定 + key(keychain 经 KeyStore)+ 网关 config(tokens /
/// claude_direct / strict_unknown)+ 当前 scrub 档位 → RouteSnapshot,
/// 原子 swap 进 core。keychain 是同步 API(ACL 弹窗可无限阻塞),调用方
/// 必须在 spawn_blocking 里跑(同 secret_tauri 先例)。
///
/// Task 6:oauth provider 的 bearer 取序为 **`AuthRuntime` expired 标记 →
/// 内存 `cached_bundle` → keychain**(review M1);同步路径零网络,临期刷新
/// 归请求期 401 重放。可 await 的触发点(网关自身命令 / boot)用
/// [`push_route_snapshot_async`] 在异步段先 `resolve_bearer(Automatic)`
/// (网络 refresh 只允许在那里)。
pub(crate) fn push_route_snapshot<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    // review Minor:被更晚的 push 作废时重试一次(重取 epoch 成为最新)——
    // 否则「更晚的 push 最终失败」会让本次已装配好的结果被丢弃、快照停在
    // 旧值。同步路径重试代价是重读一次库 + keychain。
    for _ in 0..2 {
        if push_route_snapshot_once(app)? {
            return Ok(());
        }
    }
    // 同步入口是 LibraryOp / boot 对账的附带动作:两次都被更晚的 push 顶掉
    // 时不阻断调用方(那次 push 自己会对齐),只留一条可观测 warn。
    warn_snapshot_discarded();
    Ok(())
}

fn push_route_snapshot_once<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<bool, String> {
    let state = app.state::<GatewayTauriState>();
    let Some(push) = state.begin_live_push() else {
        return Ok(true);
    };
    let auth = app.state::<AuthState>();
    let store_path = model_library::store_path()?;
    let mut keys =
        model_library::keychain_store(auth.region(), auth.staging.load(Ordering::Relaxed));
    // 本地凭据面:oauth token 包(零网络;范围收窄到「有目录行或被绑定
    // 引用」的 oauth provider,与装配面同口径)。内存缓存 / expired 标记
    // 优先(review M1);api_key 预读在装配 fn 内。库只读一次(review M6)。
    let store = model_library::load_library(&store_path)?;
    let providers = model_library::providers_of(&store)?;
    let bindings = model_library::bindings_detail_of(&store);
    let needed = oauth_provider_ids_needing_credentials(&providers, &bindings);
    let oauth_bearers = collect_oauth_bearers_for(
        &providers,
        &needed,
        keys.as_mut(),
        crate::provider_auth::auth_runtime(),
    );
    let (snapshot, notes) = build_route_snapshot_with(
        &state.home,
        &providers,
        &bindings,
        None,
        keys.as_mut(),
        &oauth_bearers,
    );
    // 代际闸(review I):读库与装配之间若有更晚的 push 开跑(例如本次
    // 正在网络 refresh 时用户点了登出),本次结果已过期 —— 放弃 swap,
    // 绝不用旧视图覆盖新快照。返回值告诉入口是否真的写入(入口据此决定
    // 是否重试一次)。
    StagedRouteSnapshot {
        push,
        snapshot,
        notes,
    }
    .commit_live(&state)
}

/// 异步推送入口(Task 6):在 spawn_blocking 装配**之前**对需要凭据的
/// oauth provider 逐个 `resolve_bearer(Automatic)`(临期刷新 / 单飞由
/// AuthRuntime 保证;绝不在 STORE_LOCK 内),再把已解析 bearer map 交给
/// 同步装配。已运行的网关配置命令用本函数，启动使用同一个装配入口。
pub(crate) async fn push_route_snapshot_async<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Result<(), String> {
    push_route_snapshot_with_policy(app, true).await
}

pub(crate) async fn push_route_snapshot_for_native_async<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Result<(), String> {
    push_route_snapshot_with_policy(app, false).await
}

async fn push_route_snapshot_with_policy<R: tauri::Runtime>(
    app: &AppHandle<R>,
    refresh_external: bool,
) -> Result<(), String> {
    // review Minor:同同步入口 —— 被更晚的 push 作废时重试一次,避免
    // 「更晚的那次失败 → 本次成功结果被丢弃 → 快照停在旧值」。
    for _ in 0..2 {
        let state = app.state::<GatewayTauriState>();
        let Some(push) = state.begin_live_push() else {
            return Ok(());
        };
        let Some(staged) = stage_route_snapshot_with_policy(app, push, refresh_external).await?
        else {
            continue;
        };
        if staged.commit_live(&state)? {
            return Ok(());
        }
    }
    // 两次都被更晚的 push 顶掉时，调用方需要知道快照是否提交成功。
    warn_snapshot_discarded();
    Err(SNAPSHOT_DISCARDED.to_string())
}

/// 两次推送都被更晚代际作废的哨兵。部分调用点(纯快照输入的 flag 更新)
/// 可把它当成功:更晚的那次 push 在本命令落盘之后才开跑,装配读到的必然
/// 是新值。(review round-4 M-3)
pub(crate) const SNAPSHOT_DISCARDED: &str = "gateway_route_snapshot_discarded";

/// 被更晚代际作废后的兜底:再排一次后台推送。`SNAPSHOT_DISCARDED` 当作
/// 成功的论证依赖「胜出的那次 push 会写入新值」—— 若它自己失败(读库 /
/// keychain / 装配错误),运行期快照就停在旧值(`scrub_level` 尤其敏感)。
/// 新 push 取新代际、失败只由内部 warn 留痕,不会回环。(review round-5 M-3)
fn schedule_snapshot_push(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = push_route_snapshot_async(&app).await;
    });
}

/// 快照推送被更晚代际作废时的留痕(零内容)。
fn warn_snapshot_discarded() {
    tauri::async_runtime::spawn(async {
        let _ = kaya_core::app_log::io::append_line(
            "gateway",
            "warn",
            serde_json::json!({ "event": "gateway_route_snapshot_discarded" }),
        )
        .await;
    });
}

async fn stage_route_snapshot_async<R: tauri::Runtime>(
    app: &AppHandle<R>,
    push: SnapshotPush,
) -> Result<Option<StagedRouteSnapshot>, String> {
    stage_route_snapshot_with_policy(app, push, true).await
}

async fn stage_route_snapshot_with_policy<R: tauri::Runtime>(
    app: &AppHandle<R>,
    push: SnapshotPush,
    refresh_external: bool,
) -> Result<Option<StagedRouteSnapshot>, String> {
    stage_route_snapshot_with_resolver(
        app,
        push,
        refresh_external,
        &|region, staging, providers, provider_id, authority| {
            Box::pin(async move {
                if let Some(authority) = authority {
                    crate::provider_auth::resolve_gateway_oauth_bearer(
                        region,
                        staging,
                        providers,
                        provider_id,
                        ProxyScope::Gateway,
                        crate::provider_auth::ResolveMode::Automatic,
                        authority,
                    )
                    .await
                } else {
                    crate::provider_auth::resolve_bearer_with_seams(
                        region,
                        staging,
                        providers,
                        provider_id,
                        ProxyScope::Gateway,
                        crate::provider_auth::ResolveMode::Automatic,
                    )
                    .await
                }
            })
        },
    )
    .await
}

type SnapshotOAuthResolver = dyn for<'a> Fn(
        crate::auth_region::Region,
        bool,
        &'a [model_library::ModelProvider],
        &'a str,
        Option<crate::provider_auth::OAuthRefreshAuthority>,
    ) -> futures::future::BoxFuture<
        'a,
        Result<crate::provider_auth::ResolvedBearer, String>,
    > + Send
    + Sync;

async fn stage_route_snapshot_with_resolver<R: tauri::Runtime>(
    app: &AppHandle<R>,
    push: SnapshotPush,
    refresh_external: bool,
    resolve: &SnapshotOAuthResolver,
) -> Result<Option<StagedRouteSnapshot>, String> {
    stage_route_snapshot_inner(
        app,
        push,
        refresh_external,
        resolve,
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
    )
    .await
}

async fn stage_route_snapshot_inner<R: tauri::Runtime>(
    app: &AppHandle<R>,
    push: SnapshotPush,
    refresh_external: bool,
    resolve: &SnapshotOAuthResolver,
    #[cfg(test)] on_step1_loaded: Option<Box<dyn FnOnce(&Path) + Send>>,
    #[cfg(test)] test_keys: Option<Box<dyn KeyStore + Send>>,
) -> Result<Option<StagedRouteSnapshot>, String> {
    // 代际闸(review I):步骤 ② 可能网络 refresh(秒级),期间任何更晚的
    // push(logout 后的同步 push / 新命令)都必须胜出。
    let auth = app.state::<AuthState>();
    let (region, staging) = (
        auth.region(),
        auth.staging.load(std::sync::atomic::Ordering::Relaxed),
    );
    let store_path = app.state::<GatewayTauriState>().model_library_path();
    let refresh_external =
        refresh_external && config::load_config(&app.state::<GatewayTauriState>().home).enabled;
    let send_authority: kaya_core::net::proxy::SendGate = {
        let (app, listener, epoch) = (app.clone(), push.listener.clone(), push.epoch);
        Arc::new(move |send: &mut dyn FnMut()| {
            let state = app.state::<GatewayTauriState>();
            // 与 disable 的顺序一致：发布锁 → 原监听。设置正在发布时直接拒绝。
            let Ok(_publication) = state.push_lock.try_lock() else {
                return false;
            };
            if !state.push_is_current(epoch) || state.is_exiting() {
                return false;
            }
            match listener.as_ref() {
                Some(listener) => listener(send),
                None => {
                    send();
                    true
                }
            }
        })
    };
    let capture_authority = refresh_external;
    // ① 阻塞段:读库,算出需要凭据的 oauth provider(adapter 无关,纯文件)。
    //    库文件只读一次(review M6):providers / bindings 随步骤 ③ 复用。
    let Some((needed, providers, bindings, library)) = ({
        let path = store_path.clone();
        tauri::async_runtime::spawn_blocking(
            move || -> Result<
                Option<(
                    Vec<String>,
                    Vec<model_library::ModelProvider>,
                    std::collections::BTreeMap<String, model_library::Binding>,
                    Option<model_library::LibraryVersionTicket>,
                )>,
                String,
            > {
                let library = capture_authority
                    .then(|| model_library::capture_library_version_ticket_at(&path));
                let store = model_library::load_library(&path)?;
                let providers = model_library::providers_of(&store)?;
                let bindings = model_library::bindings_detail_of(&store);
                let needed = oauth_provider_ids_needing_credentials(&providers, &bindings);
                #[cfg(test)]
                if let Some(hook) = on_step1_loaded {
                    hook(&path);
                }
                if library.as_ref().is_some_and(|ticket| !ticket.is_current()) {
                    return Ok(None);
                }
                Ok(Some((needed, providers, bindings, library)))
            },
        )
        .await
        .map_err(|e| format!("oauth bearer prepare join: {e}"))??
    }) else {
        return Ok(None);
    };
    // ② async 段:逐个解析(允许临期网络 refresh;单飞在 AuthRuntime)。
    //    复用 ① 的库快照(review Important:此前 resolve_bearer 内部再读一次
    //    库,凭据放行判定与 ③ 的 base_url 来自两次读,存在 TOCTOU)。
    let mut oauth_bearers: HashMap<String, Result<model_library::OAuthCredential, String>> =
        HashMap::new();
    for provider_id in needed.iter().filter(|_| refresh_external) {
        if !app.state::<GatewayTauriState>().push_is_current(push.epoch) {
            return Ok(None);
        }
        let authority =
            library
                .as_ref()
                .map(|library| crate::provider_auth::OAuthRefreshAuthority {
                    library: library.clone(),
                    send: send_authority.clone(),
                });
        let resolved = resolve(region, staging, &providers, provider_id, authority)
            .await
            .map(|b| model_library::OAuthCredential {
                token: b.token,
                // 2026-10-27:ChatGPT 账号身份随 bearer 一起进快照(出站写
                // `chatgpt-account-id` 头)。
                account_id: b.account_id,
            });
        oauth_bearers.insert(provider_id.clone(), resolved);
    }
    // ③ 阻塞段:同步装配(keychain api_key 预读仍在此段)，提交时再核代际。
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app2.state::<GatewayTauriState>();
        if !state.push_is_current(push.epoch) {
            return Ok(None);
        }
        #[cfg(test)]
        let mut keys = match test_keys {
            Some(keys) => keys,
            None => model_library::keychain_store(region, staging),
        };
        #[cfg(not(test))]
        let mut keys = model_library::keychain_store(region, staging);
        if !refresh_external {
            oauth_bearers = collect_oauth_bearers_for(
                &providers,
                &needed,
                keys.as_mut(),
                crate::provider_auth::auth_runtime(),
            );
        }
        let (snapshot, notes) = build_route_snapshot_with(
            &state.home,
            &providers,
            &bindings,
            None,
            keys.as_mut(),
            &oauth_bearers,
        );
        if !state.push_is_current(push.epoch) {
            return Ok(None);
        }
        Ok(Some(StagedRouteSnapshot {
            push,
            snapshot,
            notes,
        }))
    })
    .await
    .map_err(|e| format!("route snapshot push join: {e}"))?
}

fn log_snapshot_notes(notes: SnapshotNotes) {
    // §18.2 降级清单 + Task 6 无凭据 warn:逐条 fire-and-forget 落盘(零
    // 内容,只带 provider_id);记日志失败绝不阻断推送。
    for provider_id in notes.catalog_key_skipped {
        tauri::async_runtime::spawn(async move {
            let _ = kaya_core::app_log::io::append_line(
                "gateway",
                "warn",
                serde_json::json!({
                    "event": format!("gateway_catalog_key_skipped:{provider_id}"),
                    "provider_id": provider_id,
                }),
            )
            .await;
        });
    }
    for provider_id in notes.oauth_no_credential {
        tauri::async_runtime::spawn(async move {
            let _ = kaya_core::app_log::io::append_line(
                "gateway",
                "warn",
                serde_json::json!({
                    "event": format!("gateway_oauth_no_credential:{provider_id}"),
                    "provider_id": provider_id,
                }),
            )
            .await;
        });
    }
}

/// 快照装配(纯文件 + KeyStore 抽象,home / 库路径可注入 tempdir,
/// keychain 可注入内存 fake —— 本函数的完整行为在 CI 可测)。
///
/// 2026-10-16(model-provider-hierarchy Task 9):v2 语义 —— 目录按
/// **provider × 启用模型 × 协议族切片**展开(目录 key =
/// `<provider_id>:<model_id>`),keychain 预读按 **provider** 一次(同
/// provider 多模型共享一把 provider 级 key)。v1 库文件(迁移 pending
/// 残留)读不出 providers → 空目录降级,下一个 LibraryOp 触发迁移后
/// 重推自愈(与 sync 引擎的 migration-pending 闸同口径)。
///
/// 快照装配的降级 / 告警清单(§18.2 + Task 6):
/// - `catalog_key_skipped`:纯目录 provider 的凭据读取基础设施失败(行不进
///   目录,事件 `gateway_catalog_key_skipped:<provider_id>`);
/// - `oauth_no_credential`:oauth provider 无可用凭据(视同 `None` →
///   Passthrough + warn,事件 `gateway_oauth_no_credential:<provider_id>`)。
/// - `bound_credential_failure`:启动时阻止发布，热刷新时跳过失败绑定并报告错误。
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SnapshotNotes {
    pub(crate) catalog_key_skipped: Vec<String>,
    pub(crate) oauth_no_credential: Vec<String>,
    bound_credential_failure: Option<String>,
}

impl SnapshotNotes {
    fn require_bound_credentials(&self) -> Result<(), String> {
        self.bound_credential_failure.clone().map_or(Ok(()), Err)
    }
}

/// 目录行展开 + 绑定引用 → 需要凭据的 oauth provider id(去重,保持库顺序)。
/// 异步 push 只对这批 provider 做 `resolve_bearer(Automatic)`(网络 refresh
/// 只允许发生在 async 段);不参与目录也不被绑定的 oauth provider 不解析。
fn oauth_provider_ids_needing_credentials(
    providers: &[model_library::ModelProvider],
    bindings: &std::collections::BTreeMap<String, model_library::Binding>,
) -> Vec<String> {
    let rows = expand_catalog_rows(providers);
    let bound_ids: std::collections::HashSet<&str> =
        bindings.values().map(|b| b.provider_id.as_str()).collect();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for p in providers {
        if model_library::provider_auth_kind(p) != "oauth" {
            continue;
        }
        let has_rows = rows.iter().any(|r| std::ptr::eq(r.provider, p));
        let referenced = bound_ids.contains(p.id.as_str())
            || p.legacy_entry_id
                .as_deref()
                .is_some_and(|m| bound_ids.contains(m));
        if (has_rows || referenced) && seen.insert(p.id.clone()) {
            out.push(p.id.clone());
        }
    }
    out
}

/// oauth provider 的凭据本地读(零网络,Task 6 + review M1):
/// 1. `AuthRuntime::is_expired` → `oauth_expired` 哨兵(视同无凭据;重新
///    登录成功会 `clear_expired`,不会误判);
/// 2. 内存 `cached_bundle` 优先于 keychain(刷新结果可能比 keychain 新,
///    甚至在 keychain 持久化失败时只存在于内存);
/// 3. 无缓存才读 keychain;空 / 空白 token 一律按无凭据处理。
///
/// 无包 → 无凭据哨兵(`oauth_not_logged_in`,装配层视同 None + warn);
/// keychain 读失败 → 基础设施错误(装配层做目录降级 / 路由严格分级)。
/// 全量收集(测试用;生产 sync push 走收窄后的
/// [`collect_oauth_bearers_for`])。
#[cfg(test)]
fn collect_oauth_bearers(
    providers: &[model_library::ModelProvider],
    keys: &mut dyn KeyStore,
    runtime: &crate::provider_auth::AuthRuntime,
) -> HashMap<String, Result<model_library::OAuthCredential, String>> {
    let ids: Vec<String> = providers
        .iter()
        .filter(|p| model_library::provider_auth_kind(p) == "oauth")
        .map(|p| p.id.clone())
        .collect();
    collect_oauth_bearers_for(providers, &ids, keys, runtime)
}

/// 按给定 id 集合收集(同步 push 用收窄后的 `needed` 集合,不读无关
/// oauth provider 的 keychain)。
fn collect_oauth_bearers_for(
    providers: &[model_library::ModelProvider],
    ids: &[String],
    keys: &mut dyn KeyStore,
    runtime: &crate::provider_auth::AuthRuntime,
) -> HashMap<String, Result<model_library::OAuthCredential, String>> {
    providers
        .iter()
        .filter(|p| ids.iter().any(|id| id == &p.id))
        .map(|p| {
            let value = if !crate::provider_auth::oauth_endpoints_allowlisted(p) {
                // review C-1(第 2 轮):同步快照路径不经过 `resolve_bearer`,
                // 必须在这里独立过白名单 —— 否则手改库 / 备份恢复把
                // base_url 指到别的 host 后,任何 LibraryOp / boot 都会把
                // 真实 access token 注进一条发往该 host 的路由。装配会逐条
                // 复核并跳过这类路由，保留其它供应商。
                Err(crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED.to_string())
            } else if runtime.is_expired(&p.id) {
                // 二次 401 已标定过期:不得用 keychain 旧 token 重新填上
                // (否则每次 LibraryOp 都会复活一条注定 401 的路由)。
                Err(crate::provider_auth::OAUTH_EXPIRED.to_string())
            } else if let Some(bundle) = runtime.cached_bundle(&p.id) {
                // 内存缓存优先:刷新成功即写缓存(先于/独立于 keychain
                // 持久化),keychain 可能是旧包。
                let token = bundle.access_token.trim();
                if token.is_empty() {
                    Err(crate::provider_auth::OAUTH_NOT_LOGGED_IN.to_string())
                } else {
                    Ok(model_library::OAuthCredential {
                        token: token.to_string(),
                        account_id: bundle.account_id.clone(),
                    })
                }
            } else {
                match keys.oauth_credential(&p.id) {
                    // 与内存分支 / `usable_access_token` / `oauth_bundle_available`
                    // 同口径 trim(review round-4 M-1):`OAuthTokenBundle::validate`
                    // 只拒空串,keychain 里带前后空白的包若原样进 Authorization
                    // 头会让该路由确定性 401。
                    Ok(Some(credential)) if !credential.token.trim().is_empty() => {
                        Ok(model_library::OAuthCredential {
                            token: credential.token.trim().to_string(),
                            account_id: credential.account_id,
                        })
                    }
                    Ok(_) => Err(crate::provider_auth::OAUTH_NOT_LOGGED_IN.to_string()),
                    Err(e) => Err(e),
                }
            };
            (p.id.clone(), value)
        })
        .collect()
}

/// 路由的显式认证 scheme + 凭据(Task 6):oauth provider 一律 Bearer
/// (anthropic 族亦然);api_key provider anthropic 族 XApiKey / 其余
/// Bearer;无凭据 → Passthrough。
///
/// 2026-10-27:oauth 凭据额外带**可选的 ChatGPT 账号身份**(出站写
/// `chatgpt-account-id` 头);api_key 路径恒 None。
///
/// 2026-10-28(复审 Important #1):账号身份**只对目录显式声明 ChatGPT
/// 上游形态的 provider** 生效 —— 与异步解析路径
/// (`provider_auth::resolved_from_bundle`)同口径。token 包按 provider id
/// 隔离,同一个 `p_` id 换过 preset 后旧包里可能仍带 `account_id`;若照带
/// 出去,`chatgpt-account-id` 会被当成普通头发给**第三方上游**(身份元数据
/// 外发)。判据是 flavor,不是「包里有没有值」。
fn route_auth_and_key(
    provider: &model_library::ModelProvider,
    credential: Option<model_library::OAuthCredential>,
    protocol: Option<Protocol>,
) -> (RouteAuth, Option<String>, bool, Option<String>) {
    let Some(credential) = credential else {
        return (RouteAuth::Passthrough, None, false, None);
    };
    if model_library::provider_auth_kind(provider) == "oauth" {
        let account_id = if model_library::provider_is_chatgpt_flavor(provider) {
            credential.account_id
        } else {
            None
        };
        return (RouteAuth::Bearer, Some(credential.token), true, account_id);
    }
    let auth = if protocol == Some(Protocol::Anthropic) {
        RouteAuth::XApiKey
    } else {
        RouteAuth::Bearer
    };
    (auth, Some(credential.token), false, None)
}

/// 返回 `(RouteSnapshot, SnapshotNotes)`:`oauth_bearers` 是调用方预解析的
/// provider 凭据 map(oauth provider id → access token / 哨兵)。**本函数是
/// 同步纯装配,绝不做网络刷新 / resolver** —— 网络只允许在调用方的 async
/// 段(见 [`push_route_snapshot_async`]);api_key 的 keychain 预读路径保持
/// 不变(每 provider 恰好一次)。
///
/// `#[cfg(test)]`:生产路径已预读库并走 [`build_route_snapshot_with`]
/// (review M6,库只读一次);本入口仅测试便利使用。
#[cfg(test)]
fn build_route_snapshot(
    home: &Path,
    store_path: &Path,
    scrub_level: ScrubLevel,
    keys: &mut dyn KeyStore,
    oauth_bearers: &HashMap<String, Result<model_library::OAuthCredential, String>>,
) -> Result<(RouteSnapshot, SnapshotNotes), String> {
    let store = model_library::load_library(store_path)?;
    let providers = model_library::providers_of(&store)?;
    let bindings = model_library::bindings_detail_of(&store);
    let (snapshot, notes) = build_route_snapshot_with(
        home,
        &providers,
        &bindings,
        Some(scrub_level),
        keys,
        oauth_bearers,
    );
    notes.require_bound_credentials()?;
    Ok((snapshot, notes))
}

/// 已加载库的装配体(review M6):调用方已读库时直接复用,避免同一份
/// 库文件在同步 push 里读两遍。
fn build_route_snapshot_with(
    home: &Path,
    providers: &[model_library::ModelProvider],
    bindings: &std::collections::BTreeMap<String, model_library::Binding>,
    scrub_level_override: Option<ScrubLevel>,
    keys: &mut dyn KeyStore,
    oauth_bearers: &HashMap<String, Result<model_library::OAuthCredential, String>>,
) -> (RouteSnapshot, SnapshotNotes) {
    let cfg = config::load_config(home);
    let scrub_level = scrub_level_override.unwrap_or_else(|| effective_scrub_level(home, &cfg));

    // 绑定引用的 provider 判定:新形状绑定装 provider id;legacy 载体
    // (迁移没能改写的 v1 形状绑定残留)装老 entry id,按 provider 的
    // legacy_entry_id 匹配(与 resolve_binding_target 的 legacy 分支同口径)。
    let bound_ids: std::collections::HashSet<&str> =
        bindings.values().map(|b| b.provider_id.as_str()).collect();
    let is_referenced = |p: &model_library::ModelProvider| {
        bound_ids.contains(p.id.as_str())
            || p.legacy_entry_id
                .as_deref()
                .is_some_and(|m| bound_ids.contains(m))
    };

    // 目录行展开(§18.2;纯函数,无 key):provider × 启用模型 × 精确协议
    // 切片 —— 切片选择单一事实源 =
    // `agent_model_sync::gateway_protocol_slice`(Responses→Chat 契约;
    // wire 分流 / Chat 回退 / ChatGPT 反向适配全在该 selector 内)。
    // 凭据材料在装配期按协议判定,不在本层。
    let rows = expand_catalog_rows(providers);

    // 升级前仅有 API Key、尚无 endpoint_v1 绑定的存量供应商在快照装配前一次性补齐绑定；
    // 已有绑定则绝不覆盖，后续磁盘端点与绑定失配仍 fail-closed。
    if keys.provider_vault().is_some() {
        if let Ok(Some(store_path)) = keys.provider_store_path() {
            if let Err(err) =
                model_library::backfill_legacy_endpoint_bindings_for_store(&store_path, keys)
            {
                eprintln!("[gateway] backfill legacy endpoint bindings failed: {err}");
            }
        }
    }

    // §18.2:每 provider **恰好一次** keychain 读 —— 同 provider 多模型的
    // 目录行与路由投影共享同一把 key,先全量预读再复用(目录降级与路由
    // 严格的判定都以这份预读为准,避免同一 provider 读两次出现不一致)。
    // 预读范围收窄:无目录行且未被任何绑定引用的 provider 不读(省一次
    // keychain I/O,也避免下方目录循环对它误报降级 warn —— 它本来就不会
    // 进目录)。绑定引用一律预读:路由循环的解析按 agent 进行,口径与目录
    // 切片不完全重合。
    let mut provider_keys: HashMap<String, Result<Option<String>, String>> = HashMap::new();
    for p in providers {
        let has_rows = rows.iter().any(|r| std::ptr::eq(r.provider, p));
        if !has_rows && !is_referenced(p) {
            continue;
        }
        // Task 6:oauth provider 的凭据来自 `oauth_bearers`(本地 keychain /
        // resolver),**不读 api_key**(切换 auth_kind 后的残留 key 不得生效)。
        if model_library::provider_auth_kind(p) == "oauth" {
            continue;
        }
        provider_keys.insert(
            p.id.clone(),
            keys.get_for_provider(p)
                .map_err(|e| format!("keychain read for provider {}: {e}", p.id)),
        );
    }

    let mut catalog = HashMap::new();
    let mut native_chat_routes = HashMap::new();
    let mut notes = SnapshotNotes::default();
    let mut oauth_warned: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut oauth_credential = |provider: &model_library::ModelProvider,
                                notes: &mut SnapshotNotes|
     -> Result<Option<model_library::OAuthCredential>, String> {
        // review Critical(第 3 轮):白名单按**本行 provider 实例**复核,而不是
        // 只信解析期的那次库读 —— 关掉「凭据按 id 取 A 条、base_url 按行取
        // B 条」的重复 id 绕过,以及「读库 → 解析(token)→ 装配」之间换库的
        // TOCTOU。判定与 base_url 同源,零网络。
        if !crate::provider_auth::oauth_endpoints_allowlisted(provider) {
            if oauth_warned.insert(provider.id.clone()) {
                notes.oauth_no_credential.push(provider.id.clone());
            }
            return Err(crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED.to_string());
        }
        match oauth_bearers.get(&provider.id) {
            Some(Ok(credential)) if !credential.token.trim().is_empty() => {
                // 2026-10-27(OpenAI ChatGPT 订阅):ChatGPT 上游**强制**要求
                // 账号身份头 `chatgpt-account-id` —— 缺 / 空账号身份 = 无凭据:
                // 目录行**不装配凭据**(路由不装 bearer),凭据就绪判定随之
                // 为 false(该 provider 不进就绪集合 → 全量目录候选投影不
                // 装配它)。请求侧另有 core 硬闸(401 + 零上游)兜底。
                if model_library::provider_is_chatgpt_flavor(provider)
                    && credential
                        .account_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .is_none()
                {
                    if oauth_warned.insert(provider.id.clone()) {
                        notes.oauth_no_credential.push(provider.id.clone());
                    }
                    return Ok(None);
                }
                Ok(Some(credential.clone()))
            }
            // 无凭据类哨兵 / 空 token / 调用方未提供(防御)→ 视同 None
            // + warn note(每 provider 一次)。
            Some(Err(e)) if crate::provider_auth::is_no_credential_sentinel(e) => {
                if oauth_warned.insert(provider.id.clone()) {
                    notes.oauth_no_credential.push(provider.id.clone());
                }
                Ok(None)
            }
            // 基础设施失败:原样上抛,由调用点做目录降级 / 路由严格分级。
            Some(Err(e)) => Err(e.clone()),
            Some(Ok(_)) | None => {
                if oauth_warned.insert(provider.id.clone()) {
                    notes.oauth_no_credential.push(provider.id.clone());
                }
                Ok(None)
            }
        }
    };
    for r in &rows {
        let is_oauth = model_library::provider_auth_kind(r.provider) == "oauth";
        // 读失败的 provider 整组例外:行不进目录、记入降级清单(每
        // provider 只记一次),不拖垮其它行。绑定路由循环另记录启动错误。
        let credential = if is_oauth {
            match oauth_credential(r.provider, &mut notes) {
                Ok(c) => c,
                Err(error) if error == crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED => {
                    continue;
                }
                Err(_) => {
                    if !notes.catalog_key_skipped.contains(&r.provider.id) {
                        notes.catalog_key_skipped.push(r.provider.id.clone());
                    }
                    continue;
                }
            }
        } else {
            match provider_keys.get(&r.provider.id) {
                Some(Ok(k)) => k.clone().map(|token| model_library::OAuthCredential {
                    token,
                    account_id: None,
                }),
                Some(Err(_)) => {
                    if !notes.catalog_key_skipped.contains(&r.provider.id) {
                        notes.catalog_key_skipped.push(r.provider.id.clone());
                    }
                    continue;
                }
                None => continue, // 防御:有行的 provider 上方必已预读,不可达
            }
        };
        let route_id = format!("{}:{}", r.provider.id, r.model.id);
        let alias = alias_segment(r.provider, r.model);
        // 两种投影共用凭据装配；只由各自的端点契约决定 base_url 和适配。
        let make_route = |protocol, base_url, adapter| {
            let (auth, api_key, oauth_bearer, account_id) =
                route_auth_and_key(r.provider, credential.clone(), Some(protocol));
            EntryRoute {
                base_url,
                model: r.model.id.clone(),
                api_key,
                auth,
                oauth_bearer,
                oauth_preset_id: is_oauth.then(|| r.provider.preset_id.clone()).flatten(),
                provider_id: r.provider.id.clone(),
                protocol: Some(protocol),
                adapter,
                route_id: route_id.clone(),
                alias: alias.clone(),
                extra_headers: provider_extra_headers(r.provider),
                session_fallback: new_session_fallback(),
                account_id,
                upstream_flavor: r.upstream_flavor,
            }
        };
        if let Some(base_url) = &r.native_chat_url {
            native_chat_routes.insert(
                route_id.clone(),
                make_route(
                    Protocol::OpenAiChat,
                    kaya_core::llm::openai_compatible::normalize_base_url(base_url),
                    None,
                ),
            );
        }
        if r.slices.is_empty() {
            continue;
        }
        let routes = r
            .slices
            .iter()
            .map(|(&protocol, slice)| {
                (
                    protocol,
                    make_route(protocol, slice.base_url.clone(), slice.adapter),
                )
            })
            .collect();
        catalog.insert(
            route_id,
            CatalogEntry {
                provider_id: r.provider.id.clone(),
                model_id: r.model.id.clone(),
                provider_name: r.provider.name.clone(),
                display_name: agent_model_sync::provider_model_display(r.provider, &r.model.id),
                slug: r.model.slug.clone(),
                legacy_entry_id: r.provider.legacy_entry_id.clone(),
                routes,
            },
        );
    }

    let mut routes = HashMap::new();
    let mut tokens = HashMap::new();
    for (agent_id, binding) in bindings {
        // §17.3(2026-10-14):路由投影按 per-agent 开关收窄 —— 只有
        // `via_gateway == Some(true)` 的绑定进快照( None = 未回填的老
        // binding,fail-closed 不投影);via=false 的 agent 配置是直连形态,
        // 投影它的路由/token 只会把「这个 token 不该过」错成「能过但没路由」。
        if binding.via_gateway != Some(true) {
            continue;
        }
        // §16-E2:claude_direct 开 = claude-code 不由 kaya 托管(排除),
        // 配置期望态为 Revoke(2026-10-14 严格边界;配置期望态侧同分支,
        // §15.3 expected_form),不投影进网关路由。
        if cfg.claude_direct && agent_id == "claude-code" {
            continue;
        }
        // Task 8 单一解析入口:新形状按 provider_id + model_id;legacy 载体
        // 按 provider.legacy_entry_id + 该协议唯一启用服务模型。解析不出
        // (悬空 / 模型停用 / legacy 歧义)→ 不投影(配置侧由 sync 收敛)。
        let Some((provider, model)) =
            agent_model_sync::resolve_binding_target(binding, agent_id, &providers)
        else {
            continue;
        };
        // 合规 OAuth 未登录时保留本地 401 路由。端点不合规或读取故障时摘除路由和占位 token。
        let credential = if model_library::provider_auth_kind(provider) == "oauth" {
            match oauth_credential(provider, &mut notes) {
                Err(error) if error == crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED => {
                    continue;
                }
                result => result
                    .map_err(|e| format!("oauth credential for provider {}: {e}", provider.id)),
            }
        } else {
            match provider_keys.get(&provider.id) {
                Some(Ok(k)) => Ok(k.clone().map(|token| model_library::OAuthCredential {
                    token,
                    account_id: None,
                })),
                Some(Err(e)) => Err(e.clone()),
                None => continue, // 防御:绑定引用上方必已预读(is_referenced),不可达
            }
        };
        let credential = match credential {
            Ok(credential) => credential,
            Err(error) => {
                notes.bound_credential_failure.get_or_insert(error);
                continue;
            }
        };
        // 默认绑定与 picker 切换必须共用精确协议切片。否则绑定别名被
        // core 的 Bound 快路径截走后,codex 的 Chat 适配标记会丢失,
        // kimi/opencode 也可能误用同 provider 的 Responses-only 端点。
        let Some(protocol) = agent_model_sync::projection_protocol_for(agent_id) else {
            continue;
        };
        let route_id = format!("{}:{}", provider.id, model.id);
        let Some(mut bound_route) = catalog
            .get(&route_id)
            .and_then(|entry| entry.route_for(protocol))
            .cloned()
        else {
            continue;
        };
        let (auth, api_key, oauth_bearer, account_id) =
            route_auth_and_key(provider, credential, Some(protocol));
        bound_route.auth = auth;
        bound_route.api_key = api_key;
        bound_route.oauth_bearer = oauth_bearer;
        bound_route.account_id = account_id;
        bound_route.upstream_flavor = upstream_flavor_for(provider);
        routes.insert(agent_id.clone(), bound_route);
        // 只给有路由的 agent 投影占位 token:已投影 token 保留原 Agent
        // 绑定路由;未投影 token 与无 token 一样按完整 catalog 选路,
        // 不再返回入站 401(auth)。
        if let Some(tok) = cfg.tokens.get(agent_id) {
            tokens.insert(tok.clone(), agent_id.clone());
        }
    }
    let mut snapshot = RouteSnapshot::assemble(
        routes,
        tokens,
        catalog,
        scrub_level,
        cfg.strict_unknown,
        stream_idle_timeout_secs(&cfg),
    );
    snapshot.native_chat_routes = Some(native_chat_routes);
    (snapshot, notes)
}

/// 目录行展开的中间形态(无 key):某 provider 的某启用模型的**协议切片**
/// 端点(2026-10-19 Task 4:精确协议键 —— chat / responses / anthropic 互不
/// 代偿;`wire = both` 的 openai 端点在两个协议键下各有一条,共享
/// base_url)。凭据材料在装配期按协议判定,不在本层。
struct PendingRow<'a> {
    provider: &'a model_library::ModelProvider,
    model: &'a model_library::ProviderModel,
    slices: std::collections::BTreeMap<Protocol, PendingSlice>,
    native_chat_url: Option<String>,
    /// 上游形态(目录 preset **显式**声明;core 不按 host 猜)。
    upstream_flavor: Option<UpstreamFlavor>,
}

/// 单个协议切片的端点材料。
#[derive(Clone)]
struct PendingSlice {
    base_url: String,
    /// `Some(ResponsesToChat)` = 该 Responses 切片由 Chat 上游适配而来
    /// (合成切片;原生 Responses 切片恒 `None`)。
    adapter: Option<AdapterKind>,
}

/// provider × 启用模型 × 协议切片的纯函数展开(不含 key):模型停用 /
/// 端点缺席(停用与空 base_url 视同缺席,E53 口径)/ protocols 不覆盖该
/// 协议的切片不出行;无任何切片的模型不进目录(列出也只会 400)。
///
/// 切片规则(2026-11-21 起)单一事实源 =
/// [`agent_model_sync::gateway_protocol_slice`] 的 Responses→Chat 行为
/// 契约(2026-10-19 Task 4 的展开逻辑已收编进该 selector):
/// - `provider.anthropic`(启用、非空)→ Anthropic 切片;
/// - Chat 切片 = openai(wire=chat|both|未知)优先,否则 `provider.chat`
///   回退;
/// - Responses 切片:ChatGPT flavor 恒原生;其它 provider 显式
///   `responses_via_chat` → 复用 Chat 切片(ResponsesToChat 适配,无 Chat
///   则无切片);否则原生优先,无原生时 Chat 回退适配;
/// - 同一协议只留一条切片(BTreeMap 键唯一)。
fn expand_catalog_rows(providers: &[model_library::ModelProvider]) -> Vec<PendingRow<'_>> {
    let mut rows = Vec::new();
    for p in providers {
        let upstream_flavor = upstream_flavor_for(p);
        for m in &p.models {
            if !m.enabled {
                continue;
            }
            let mut slices: std::collections::BTreeMap<Protocol, PendingSlice> =
                std::collections::BTreeMap::new();
            for protocol in [
                Protocol::Anthropic,
                Protocol::OpenAiChat,
                Protocol::OpenAiResponses,
            ] {
                if let Some(slice) = agent_model_sync::gateway_protocol_slice(p, m, protocol) {
                    slices.insert(
                        protocol,
                        PendingSlice {
                            base_url: slice.base_url.to_string(),
                            adapter: slice.adapter,
                        },
                    );
                }
            }
            let native_chat_url = (upstream_flavor != Some(UpstreamFlavor::ChatgptResponses))
                .then(|| crate::provider_chat::chat_base_url(p, m))
                .flatten();
            if slices.is_empty() && native_chat_url.is_none() {
                continue;
            }
            rows.push(PendingRow {
                provider: p,
                model: m,
                slices,
                native_chat_url,
                upstream_flavor,
            });
        }
    }
    rows
}

/// provider 的上游形态(目录 preset **显式**声明;core 不按 host 猜 ——
/// 同样的 host 形态可能是不同产品线,猜错就是把订阅 token 发去 API Key
/// 端点)。
fn upstream_flavor_for(provider: &model_library::ModelProvider) -> Option<UpstreamFlavor> {
    model_library::provider_upstream_flavor(provider)
}

/// (provider, model) 的对外别名段(`kaya/` 前缀之后;模型级 slug →
/// provider 级 legacy_entry_id → provider_id):`provider_model_alias`
/// 单源拼装的截取,路由的 Bound 判定基准。
fn alias_segment(
    provider: &model_library::ModelProvider,
    model: &model_library::ProviderModel,
) -> String {
    model_library::provider_model_alias(provider, model)
        .strip_prefix("kaya/")
        .map(str::to_string)
        .unwrap_or_default()
}

/// provider 级自定义出站头 → `EntryRoute.extra_headers`(2026-10-20
/// 批次一 §4.3):BTreeMap → Vec 的口径单源。哨兵字面量
/// (`$KAYA_SESSION_FINGERPRINT`)原样携带,请求期由上游层求值。值是准敏感
/// 数据:只进内存快照,不进 app_log / 审计 / 诊断导出。
///
/// 2026-10-21 review 修复(批次一):装配时按 `preset_id` 回填编译期目录
/// overlay 的头(存量 provider 的 headline 场景 —— 批次一前已配置的
/// OpenCodeGo 永远等不到添加时预填);用户自有值恒胜,合并结果只进内存
/// 快照,不回写库文件(见 `catalog::backfill_extra_headers_from_catalog`)。
pub(crate) fn provider_extra_headers(
    provider: &model_library::ModelProvider,
) -> Vec<(String, String)> {
    kaya_core::catalog::backfill_extra_headers_from_catalog(
        &provider.extra_headers,
        provider.preset_id.as_deref(),
    )
    .into_iter()
    .collect()
}

/// 路由级会话指纹兜底值(2026-10-20 批次一 §4.4):body 无可用消息
/// (非聊天端点 / 非 JSON)时 `$KAYA_SESSION_FINGERPRINT` 的求值结果。纯内存
/// 随机值 —— 随 `EntryRoute` 存活、不落盘、不进日志;每次快照装配重新铸,
/// 保证跨快照不可预测(会话亲和由 body 指纹承担,兜底只保证「有值可发」)。
fn new_session_fallback() -> Option<String> {
    Some(format!("kaya-{}", uuid::Uuid::new_v4().simple()))
}

// ─── §15.3/§15.4 触发点接线(LibraryOp 命令层与启停翻转共用)───────────

/// LibraryOp 命令层的三态读取薄包装(持库锁后调用;语义见
/// `GatewayTauriState::sync_gateway_snapshot`)。
pub(crate) fn snapshot_for_sync<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> agent_model_sync::GatewaySyncMode {
    app.state::<GatewayTauriState>().sync_gateway_snapshot()
}

/// §15.4:mutate 完成、STORE_LOCK 释放后向网关重推路由快照(全量,网关侧
/// 原子 swap)。这里重新核对本进程监听句柄，不沿用库操作开始时的投影。
/// 没有句柄时只作废预载代次，零 keychain I/O。普通 List / 启停等路径失败只记 warn 级
/// app_log,投影在下一个触发点自然追上;strict `model_library_sync` 由命令层
/// 把返回的 Err 冒给调用方,避免运行中网关仍持旧路由时继续应用优化。
///
/// **调用方必须在 spawn_blocking 内**(push 含 keychain 同步 I/O,
/// model_library 的五个命令与 `sync_all_after_toggle` 都满足)。
pub(crate) fn push_snapshot_after_mutate(
    app: &AppHandle,
    notes: &mut Vec<model_library::LogNote>,
) -> Result<(), String> {
    let running = app
        .state::<GatewayTauriState>()
        .route_reconciliation_needed(true);
    push_snapshot_if_running(app, notes, running)
}

/// 活网关继续用 List 重读凭据。仅实际变更的库会作废启动预载。
pub(crate) fn push_snapshot_after_list<R: tauri::Runtime>(
    app: &AppHandle<R>,
    out: &mut model_library::Outcome<Vec<model_library::ModelProvider>>,
) -> Result<(), String> {
    let running = app
        .state::<GatewayTauriState>()
        .route_reconciliation_needed(out.route_inputs_changed);
    push_snapshot_if_running(app, &mut out.notes, running)
}

/// OAuth 事务已经作废预载。对账时只刷新现有监听的凭据投影。
pub(crate) fn reconcile_snapshot_after_oauth_change(
    app: &AppHandle,
    notes: &mut Vec<model_library::LogNote>,
) -> Result<(), String> {
    let running = app
        .state::<GatewayTauriState>()
        .handle
        .lock()
        .unwrap()
        .is_some();
    push_snapshot_if_running(app, notes, running)
}

fn push_snapshot_if_running<R: tauri::Runtime>(
    app: &AppHandle<R>,
    notes: &mut Vec<model_library::LogNote>,
    running: bool,
) -> Result<(), String> {
    if let Some(state) = app.try_state::<kaya_core::llm::state::LLMState>() {
        if let Some(engine) = state.coordination.clone() {
            agent_model_sync::refresh_coordination_model_catalog(&engine);
        }
    }
    if !running {
        return Ok(());
    }
    if let Err(e) = push_route_snapshot(app) {
        notes.push(model_library::LogNote::warn(serde_json::json!({
            "event": "gateway_route_snapshot_failed",
            "message": e,
        })));
        return Err("gateway_route_snapshot_failed".to_string());
    }
    Ok(())
}

/// 全量 sync 公共体(§15.3;启停翻转、boot 对账、退出写回共用;**调用方
/// 必须在 spawn_blocking 内**):装配真实三态 → `run_library_op(List)` →
/// Active 时重推路由快照。返回 Outcome 与三态标签(app_log 汇总用)。
fn full_library_sync<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Result<
    (
        model_library::Outcome<Vec<model_library::ModelProvider>>,
        &'static str,
    ),
    String,
> {
    let store = model_library::store_path()?;
    let legacy = model_library::legacy_path()?;
    let home = model_library::agent_base_home()?;
    let auth = app.state::<AuthState>();
    let mut keys =
        model_library::keychain_store(auth.region(), auth.staging.load(Ordering::Relaxed));
    let mut label = "disabled";
    let mut out = model_library::run_library_op_with_mode(
        &store,
        &legacy,
        &home,
        model_library::LibraryOp::List,
        keys.as_mut(),
        || {
            let mode = snapshot_for_sync(app);
            label = match &mode {
                agent_model_sync::GatewaySyncMode::Disabled => "disabled",
                agent_model_sync::GatewaySyncMode::Active(_) => "active",
                agent_model_sync::GatewaySyncMode::ForeignOwned => "foreign_owned",
            };
            mode
        },
    );
    let _ = push_snapshot_after_list(app, &mut out);
    Ok((out, label))
}

/// §15.3 启停翻转触发点:经既有 `run_library_op(LibraryOp::List)` 带翻转
/// 后的网关三态跑一次全量 sync(Revoke ↔ 网关形态迁移,§3.3 写回/接回
/// 的落点;端口顺延变更也经它收敛进配置);`Active` 时顺带重推路由快照
/// (sync 可能收敛了绑定)。**best-effort**:结果只记 app_log,不回传命令
/// —— 启停本身的成败以监听为准,sync 失败由收敛循环与 boot 对账(T11)
/// 重试。
///
/// 启动成功和停机撤销期间由本进程持有 owner。设置触发的对账仍现读
/// 归属，遇到其它进程时跳过。
async fn sync_all_after_toggle<R: tauri::Runtime>(app: &AppHandle<R>) {
    let app2 = app.clone();
    let out = tokio::task::spawn_blocking(move || full_library_sync(&app2)).await;
    let notes = match out {
        Ok(Ok((out, _label))) => out.notes,
        Ok(Err(e)) => vec![model_library::LogNote::failure(
            "gateway_toggle_sync_failed",
            e,
        )],
        Err(e) => vec![model_library::LogNote::failure(
            "gateway_toggle_sync_failed",
            format!("join: {e}"),
        )],
    };
    model_library::log_notes(notes).await;
}

// ─── T11:boot 对账(§14.3)+ 优雅退出写回(§3.3)─────────────────────────

struct BootSettleGuard(Arc<tokio::sync::watch::Sender<bool>>);

impl Drop for BootSettleGuard {
    fn drop(&mut self) {
        let _ = self.0.send_replace(true);
    }
}

/// setup 尾部调用(T11 brief):boot 对账入口。**异步 spawn,不 block
/// setup**;内部 keychain / 文件 I/O 全部进 spawn_blocking,崩溃死配置
/// 窗口(§14.3)在启动后数毫秒内自愈。
pub(crate) fn spawn_gateway_boot(app: &AppHandle) {
    let _ = app
        .state::<GatewayTauriState>()
        .boot_settled
        .send_replace(false);
    install_route_auth_hook(app);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        gateway_boot(&app).await;
    });
}

async fn gateway_boot(app: &AppHandle) {
    let state = app.state::<GatewayTauriState>();
    gateway_boot_with(
        &state,
        |push| stage_route_snapshot_async(app, push),
        boot_reconcile(app),
    )
    .await;
}

async fn gateway_boot_with<F>(
    state: &GatewayTauriState,
    mut stage: impl FnMut(SnapshotPush) -> F,
    reconcile: impl std::future::Future<Output = ()>,
) where
    F: std::future::Future<Output = Result<Option<StagedRouteSnapshot>, String>> + Send,
{
    let _settle_guard = BootSettleGuard(Arc::clone(&state.boot_settled));
    let _toggle = state.toggle_lock.lock().await;
    if state.is_exiting() {
        return;
    }
    if state.handle.lock().unwrap().is_some() {
        reconcile.await;
        return;
    }
    if let Err(error) = claim_gateway_owner(state, config::load_config(&state.home).port) {
        let note = if let Some(variant) = error.strip_prefix("gateway_owner_blocked:") {
            model_library::LogNote::warn(serde_json::json!({
                "event": "gateway_boot_owner_blocked",
                "blocked_by": variant,
            }))
        } else {
            model_library::LogNote::failure("gateway_boot_owner_claim_failed", error)
        };
        model_library::log_notes(vec![note]).await;
        return;
    }
    // 构造期迁移可能因为 owner 冲突或暂时写盘失败未完成，这里先完成迁移，
    // 再无条件拉起内部监听；失败保留盘上外部访问意愿，经 reconcile 撤除外部托管配置后释放 owner。
    if let Err(error) = migrate_gateway_settings(&state.home, &state.variant) {
        let error = state.release_owner_after_error(error);
        model_library::log_notes(vec![model_library::LogNote::failure(
            "gateway_boot_config_migration_failed",
            error,
        )])
        .await;
        return;
    }
    let mut running = false;
    let startup = async {
        let cfg = prepare_for_enable(state)?;
        start_listener(state, cfg, || stage(state.begin_push())).await
    };
    match startup.await {
        Ok(()) => running = true,
        Err(error) if error == GATEWAY_EXITING => (),
        Err(error) => {
            model_library::log_notes(vec![model_library::LogNote::failure(
                "gateway_boot_enable_failed",
                error,
            )])
            .await;
        }
    }
    if !state.is_exiting() {
        reconcile.await;
    }
    if !running {
        if let Err(error) = state.complete_disabled_reconciliation() {
            model_library::log_notes(vec![model_library::LogNote::failure(
                "gateway_boot_owner_release_failed",
                error,
            )])
            .await;
        }
    }
}

/// boot 对账(§14.3):以当前真实三态跑全量 sync(与启停翻转同一编排 —
/// enabled 且 running → Active(端口取运行句柄真值);否则 Disabled →
/// Revoke 期望态,撤除 kaya 托管配置),落 `gateway_boot_reconcile` 汇总
/// (迁移了几个 agent)。best-effort:失败只留痕,收敛循环与下次 boot
/// 自然重试。
async fn boot_reconcile(app: &AppHandle) {
    let app2 = app.clone();
    let out = tokio::task::spawn_blocking(move || full_library_sync(&app2)).await;
    let notes = match out {
        Ok(Ok((mut out, label))) => {
            let migrated = out
                .notes
                .iter()
                .filter(|n| n.event_is("agent_model_sync"))
                .count();
            out.notes
                .push(model_library::LogNote::info(serde_json::json!({
                    "event": "gateway_boot_reconcile",
                    "mode": label,
                    "migrated_agents": migrated,
                })));
            out.notes
        }
        Ok(Err(e)) => vec![model_library::LogNote::failure(
            "gateway_boot_reconcile_failed",
            e,
        )],
        Err(e) => vec![model_library::LogNote::failure(
            "gateway_boot_reconcile_failed",
            format!("join: {e}"),
        )],
    };
    model_library::log_notes(notes).await;
}

/// 优雅退出写回(§3.3,T11 brief;2026-10-14 严格边界改义):本进程网关在
/// 跑 → 摘句柄(进程将死,监听由 OS 回收,不再走 2s 优雅停机)+ 以 Disabled
/// (Revoke 期望态)跑一次全量 sync，撤除 agent 配置
/// 里的 kaya 托管痕迹(幂等,不动用户自有配置)。**幂等**:
/// `exit_writeback_done` 防 app_exit_after_merge 与 RunEvent::Exit 兜底
/// 双跑;第二次写回也是零写盘(见 writeback_is_idempotent)。
///
/// 停用已摘句柄但尚未完成撤销时也承担写回。其余未在跑的状态不写回。
/// 退出保留已有 config.enabled，供下次 boot 恢复用户选择。
/// owner 标记随当前进程保留，待实际退出后由下一个进程回收。
///
/// 同步 fs + keychain(<50ms,退出路径可接受),不 await;app_log 走
/// fire-and-forget(同 diag_close 先例),失败绝不阻断退出。
pub(crate) fn gateway_writeback_on_exit(app: &AppHandle) {
    let Some(state) = app.try_state::<GatewayTauriState>() else {
        return;
    };
    if !state.begin_exit_writeback() {
        return;
    }
    let payload = match app.try_state::<AuthState>() {
        Some(auth) => {
            let result = (|| {
                let store = model_library::store_path()?;
                let legacy = model_library::legacy_path()?;
                let home = model_library::agent_base_home()?;
                let mut keys = model_library::keychain_store(
                    auth.region(),
                    auth.staging.load(Ordering::Relaxed),
                );
                writeback_revoke_sync(&store, &legacy, &home, keys.as_mut())
            })();
            match result {
                Ok(migrated) => serde_json::json!({
                    "event": "gateway_exit_writeback",
                    "migrated_agents": migrated,
                }),
                Err(e) => {
                    eprintln!("[gateway] exit writeback failed (non-fatal): {e}");
                    serde_json::json!({
                        "event": "gateway_exit_writeback_failed",
                        "message": e,
                    })
                }
            }
        }
        None => serde_json::json!({
            "event": "gateway_exit_writeback_failed",
            "message": "AuthState unavailable; config write-back skipped",
        }),
    };
    tauri::async_runtime::spawn(async move {
        let _ = kaya_core::app_log::io::append_line("gateway", "info", payload).await;
    });
}

/// 退出写回的同步核心(路径可注入 → tempdir 单测):Disabled(Revoke
/// 期望态,2026-10-14 严格边界)全量 sync —— 撤除 kaya 托管配置;返回
/// 迁移的 agent 数(Applied / Unapplied 计数)。
/// `pub(crate)`(2026-10-19 全量目录 Task 13):agent_model_sync 的
/// codex 全局接管测试直接调本函数,走与优雅退出钩子同一入口。
pub(crate) fn writeback_revoke_sync(
    store: &Path,
    legacy: &Path,
    home: &Path,
    keys: &mut dyn KeyStore,
) -> Result<usize, String> {
    let out = model_library::run_library_op(
        store,
        legacy,
        home,
        model_library::LibraryOp::List,
        keys,
        &agent_model_sync::GatewaySyncMode::Disabled,
    );
    let migrated = out
        .notes
        .iter()
        .filter(|n| n.event_is("agent_model_sync"))
        .count();
    out.result.map(|_| migrated)
}

// ─── 按需自愈与命令 ───────────────────────────────────────────────────

/// 已持有 `state.toggle_lock` 时拉起内部监听的核心实现，供 `gateway_set_flags` 等
/// 持锁写配置与按需自愈路径复用，避免重复加锁。
async fn ensure_app_gateway_running_locked_with<F, SF>(
    state: &GatewayTauriState,
    toggle: &tokio::sync::MutexGuard<'_, ()>,
    sync_if_external: bool,
    mut stage: impl FnMut(SnapshotPush) -> F,
    sync: impl FnOnce() -> SF,
) -> Result<SocketAddr, String>
where
    F: std::future::Future<Output = Result<Option<StagedRouteSnapshot>, String>> + Send,
    SF: std::future::Future<Output = ()>,
{
    state.ensure_not_exiting()?;
    if let Some(endpoint) = state.live_endpoint() {
        return Ok(endpoint);
    }
    if claim_and_finish_enable_locked(state, toggle, &mut stage).await?
        && sync_if_external
        && config::load_config(&state.home).enabled
    {
        sync().await;
    }
    state
        .live_endpoint()
        .ok_or_else(|| "gateway_unavailable".to_string())
}

async fn ensure_app_gateway_running_with<F, SF>(
    state: &GatewayTauriState,
    sync_if_external: bool,
    stage: impl FnMut(SnapshotPush) -> F,
    sync: impl FnOnce() -> SF,
) -> Result<SocketAddr, String>
where
    F: std::future::Future<Output = Result<Option<StagedRouteSnapshot>, String>> + Send,
    SF: std::future::Future<Output = ()>,
{
    state.ensure_not_exiting()?;
    if let Some(endpoint) = state.live_endpoint() {
        return Ok(endpoint);
    }
    state.wait_for_boot_settle(GATEWAY_BOOT_SETTLE_WAIT).await;
    if let Some(endpoint) = state.live_endpoint() {
        return Ok(endpoint);
    }
    let toggle = state.toggle_lock.lock().await;
    ensure_app_gateway_running_locked_with(state, &toggle, sync_if_external, stage, sync).await
}

/// 记录按需自愈内部网关监听失败的结构化诊断日志（零敏感内容）。
pub(crate) async fn log_gateway_on_demand_start_failed(consumer: &'static str, err: &str) {
    let _ = kaya_core::app_log::io::append_line(
        "gateway",
        "warn",
        serde_json::json!({
            "event": "gateway_on_demand_start_failed",
            "consumer": consumer,
            "message": err,
        }),
    )
    .await;
}

/// 确保本进程内部网关监听已就绪；若启动失败或尚未监听则在单飞闸内按需恢复。
pub(crate) async fn ensure_app_gateway_running<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Result<SocketAddr, String> {
    let state = app.state::<GatewayTauriState>();
    ensure_app_gateway_running_with(
        &state,
        true,
        |push| stage_route_snapshot_async(app, push),
        || sync_all_after_toggle(app),
    )
    .await
}

/// 内部路由/消费入口按需自愈内部网关监听，失败时记录 `gateway_on_demand_start_failed` 日志并透传错误。
pub(crate) async fn recover_app_gateway_for_consumer<R: tauri::Runtime>(
    app: &AppHandle<R>,
    consumer: &'static str,
) -> Result<SocketAddr, String> {
    let res = ensure_app_gateway_running(app).await;
    if let Err(err) = &res {
        log_gateway_on_demand_start_failed(consumer, err).await;
    }
    res
}

/// 已授权外部访问（`config.enabled=true`）但内部监听未运行时，Agent 模型
/// 绑定 / 配置对账入口也按需尝试拉起一次（验收 §7「已开启的外部访问」）。
/// 未授权时不尝试；拉起失败保持原有 fail-closed 收敛（后续 snapshot 为
/// Disabled），绝不直连上游。
pub(crate) async fn recover_app_gateway_for_external_access<R: tauri::Runtime>(
    app: &AppHandle<R>,
    consumer: &'static str,
) {
    let Some(state) = app.try_state::<GatewayTauriState>() else {
        return;
    };
    if !config::load_config(&state.home).enabled {
        return;
    }
    let _ = recover_app_gateway_for_consumer(app, consumer).await;
}

#[tauri::command]
pub async fn gateway_get_status(
    state: State<'_, GatewayTauriState>,
) -> Result<GatewayStatusWire, String> {
    Ok(status_of(&state))
}

async fn gateway_set_enabled_with<F, SF>(
    state: &GatewayTauriState,
    args: GatewaySetEnabledArgs,
    mut stage: impl FnMut(SnapshotPush) -> F,
    sync: impl FnOnce() -> SF,
) -> Result<GatewayStatusWire, String>
where
    F: std::future::Future<Output = Result<Option<StagedRouteSnapshot>, String>> + Send,
    SF: std::future::Future<Output = ()>,
{
    if !args.enabled {
        return Err(GATEWAY_ALWAYS_ON.to_string());
    }
    // M1(T9 review 收口):enable 全过程一把锁串行化(含启用后的全量 sync),
    // 双击 / 连点不再产生竞争窗口。
    let toggle = state.toggle_lock.lock().await;
    // M3(T9 review 收口):claim_owner → 推快照 → serve。被异 variant
    // 阻塞时在 claim 即返回(零 keychain I/O);「快照先于监听就绪」
    // 不变量保持(端口放开后的首个请求即可路由)。
    if !claim_and_finish_enable_locked(state, &toggle, &mut stage).await? {
        return Ok(status_of(state)); // 已在跑:幂等
    }
    // §15.3:启用触发全量 sync(端口顺延变更同样经它收敛进配置)。best-effort,不阻断命令。
    sync().await;
    Ok(status_of(state))
}

#[tauri::command]
pub async fn gateway_set_enabled(
    app: AppHandle,
    state: State<'_, GatewayTauriState>,
    args: GatewaySetEnabledArgs,
) -> Result<GatewayStatusWire, String> {
    gateway_set_enabled_with(
        &state,
        args,
        |push| stage_route_snapshot_async(&app, push),
        || sync_all_after_toggle(&app),
    )
    .await
}

async fn gateway_set_flags_with<F, PF, SF>(
    state: &GatewayTauriState,
    args: GatewaySetFlagsArgs,
    mut stage: impl FnMut(SnapshotPush) -> F,
    push_routes: PF,
    sync: impl FnOnce() -> SF,
) -> Result<GatewayStatusWire, String>
where
    F: std::future::Future<Output = Result<Option<StagedRouteSnapshot>, String>> + Send,
    PF: std::future::Future<Output = Result<(), String>>,
    SF: std::future::Future<Output = ()>,
{
    let external_access = args.external_access;
    let _toggle = if external_access.is_some() {
        Some(state.toggle_lock.lock().await)
    } else {
        None
    };
    // M2:异 variant 持有时不写共享 config.json。
    ensure_not_blocked(state)?;
    // 2026-10-20 批次一 §6.1:看门狗秒数先校验再落盘 —— 越界值绝不入
    // config.json(否则下个读它的调用方要各自兜底)。哨兵
    // `gateway_invalid_idle_timeout` 供前端本地化。
    let stream_idle_timeout_secs = match args.stream_idle_timeout_secs {
        Some(v) => Some(validate_stream_idle_secs(v)?),
        None => None,
    };
    let claude_direct = args.claude_direct;
    let needs_listener = state.handle.lock().unwrap().is_none();
    if let (Some(true), Some(toggle)) = (external_access, _toggle.as_ref()) {
        if needs_listener {
            ensure_app_gateway_running_locked_with(state, toggle, false, &mut stage, || async {})
                .await?;
        }
    }
    // 设置写入与对账的惰性 token 签发共用 owner 事务；锁序固定为 _toggle -> push_lock -> handle。
    let persist = || -> Result<bool, String> {
        let change = |c: &mut GatewayConfig| {
            if let Some(v) = claude_direct {
                c.claude_direct = v;
            }
            if let Some(v) = args.strict_unknown {
                c.strict_unknown = v;
            }
            if let Some(v) = stream_idle_timeout_secs {
                c.stream_idle_timeout_secs = Some(v);
            }
            if let Some(v) = external_access {
                c.enabled = v;
            }
        };
        if let Some(enabled) = external_access {
            let _publication = state.push_lock.lock().unwrap();
            state.ensure_not_exiting()?;
            let mut saved_cfg = None;
            let mut routing_changed = false;
            let mut commit = || {
                let (cfg, saved) = state.persist_config(|c| {
                    routing_changed = claude_direct.is_some_and(|v| c.claude_direct != v);
                    change(c);
                });
                saved_cfg = Some(cfg);
                saved
            };
            let need_recover = {
                let listener = state.handle.lock().unwrap();
                if let Some(listener) = listener.as_ref() {
                    listener.set_external_access_after(enabled, commit)?;
                    false
                } else if !enabled {
                    drop(listener);
                    commit()?;
                    true
                } else {
                    return Err("gateway_unavailable".to_string());
                }
            };
            if let Some(cfg) = saved_cfg {
                state.publish_gateway_settings(&cfg, routing_changed);
            }
            Ok(need_recover)
        } else {
            state.update_config(change).1.map(|()| false)
        }
    };
    let need_recover = match tokio::runtime::Handle::current().runtime_flavor() {
        tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(persist),
        _ => persist(),
    }?;
    // 已释放 push_lock（仍在 _toggle 内），避免与 publish_listener 发生 push_lock 自锁。
    if need_recover {
        if let Some(toggle) = _toggle.as_ref() {
            if let Err(error) =
                ensure_app_gateway_running_locked_with(state, toggle, false, &mut stage, || async {
                })
                .await
            {
                model_library::log_notes(vec![model_library::LogNote::warn(serde_json::json!({
                    "event": "gateway_internal_recover_failed",
                    "message": error,
                }))])
                .await;
            }
        }
    }
    let claude_sync_ran = claude_direct
        .filter(|_| state.handle.lock().unwrap().is_some())
        .is_some();
    if claude_sync_ran {
        finish_claude_flag_change(claude_direct, push_routes, sync()).await?;
    } else if external_access.is_some() {
        sync().await;
    }
    Ok(status_of(state))
}

#[tauri::command]
pub async fn gateway_set_flags(
    app: AppHandle,
    state: State<'_, GatewayTauriState>,
    args: GatewaySetFlagsArgs,
) -> Result<GatewayStatusWire, String> {
    gateway_set_flags_with(
        &state,
        args,
        |push| stage_route_snapshot_async(&app, push),
        async {
            match push_route_snapshot_async(&app).await {
                Err(error) if error == SNAPSHOT_DISCARDED => {
                    schedule_snapshot_push(&app);
                    Ok(())
                }
                result => result,
            }
        },
        || sync_all_after_toggle(&app),
    )
    .await
}

async fn finish_claude_flag_change(
    requested_flag: Option<bool>,
    push: impl std::future::Future<Output = Result<(), String>>,
    sync: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    // 显式提交同值也重试对账。热刷新失败时 Claude 的路由可能已摘除，
    // 仍按当前落盘设置还原 Agent 配置，再把刷新错误交给调用方。
    if requested_flag.is_none() {
        return Ok(());
    }
    let result = push.await;
    sync.await;
    result
}

#[tauri::command]
pub async fn gateway_token_map_get(
    state: State<'_, GatewayTauriState>,
) -> Result<Vec<TokenMapEntryWire>, String> {
    Ok(config::load_user_token_map_checked(&state.home)?
        .into_iter()
        .map(|(truth, token)| TokenMapEntryWire { truth, token })
        .collect())
}

#[tauri::command]
pub async fn gateway_token_map_set(
    state: State<'_, GatewayTauriState>,
    args: GatewayTokenMapSetArgs,
) -> Result<(), String> {
    // M-c(T11 review 收口):令牌表是 ~/.kaya/gateway/ 下的共享状态,异
    // variant 持有时同样「不参与写」(与 set_flags / set_scrub_level 同一闸)。
    ensure_not_blocked(&state)?;
    validate_token_map(&args.entries)?;
    let pairs: Vec<(String, String)> = args
        .entries
        .into_iter()
        .map(|e| (e.truth, e.token))
        .collect();
    // 2026-10-26 Task 1(spec §7.1):`token → truth` 必须唯一。冲突在**落盘
    // 前**拒绝(同一把 tokenizer 锁内 validate → save → set):先写盘再拒绝
    // 会让磁盘上的表与内存里的表不一致(重启后行为又变了),而且冲突被推到
    // 响应恢复阶段才暴露 —— 那时上游已经收到了可能被还原成错误真值的内容。
    config::with_owner_authority(&state.home, &state.variant, || {
        let tokenizer = state.core.tokenizer();
        let mut tok = tokenizer.lock();
        tok.validate_user_map(&pairs).map_err(|e| e.to_string())?;
        config::save_user_token_map(&state.home, &pairs)?;
        // 内存 tokenizer 同步换表(§14.4:落盘是持久层,tokenizer 是运行层,
        // 两处必须同批更新,否则重启前后行为不一致)。
        tok.set_user_map(pairs).map_err(|e| e.to_string())?;
        Ok(())
    })
}

#[tauri::command]
pub async fn gateway_set_scrub_level(
    app: AppHandle,
    state: State<'_, GatewayTauriState>,
    args: GatewaySetScrubLevelArgs,
) -> Result<(), String> {
    ensure_not_blocked(&state)?; // M2:异 variant 持有时不改共享隐私档位
    match args.level.as_str() {
        "strict" | "balanced" | "aggressive" => {}
        other => {
            return Err(format!(
                "unknown scrub level {other:?}(期望 strict | balanced | aggressive)"
            ))
        }
    }
    // 复审 Important-4(2026-10-14):档位持久化进 config.json(同一
    // ensure_not_blocked 闸在前,ForeignOwned 走不到这里),boot / 重启
    // 以 config 值为准,不再恒回 Strict。2026-10-22 解耦:顺带置解耦
    // 标志 —— init 迁移的 save 是 best-effort,若当时写盘失败,这里必
    // 须把标志补上,否则下次 boot 迁移会把用户的显式选择冲回当前默认档。
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<GatewayTauriState>()
            .update_config(|c| {
                c.scrub_level = Some(args.level);
                c.scrub_level_decoupled = Some(true);
            })
            .1
    })
    .await
    .map_err(|_| "gateway_settings_write_failed".to_string())?
}

/// 流式看门狗秒数校验(2026-10-20 批次一 §6.1):范围 10..=3600。
/// 下限 10s —— 更短会把「上游刚做完一次慢推理」误判成挂死;上限 3600s
/// 是有意义的看门狗之外的值(等于关掉)。越界绝不落 config.json(否则
/// 每个读它的调用方都要各自兜底)。哨兵 `gateway_invalid_idle_timeout`
/// 供前端本地化。
fn validate_stream_idle_secs(v: u64) -> Result<u64, String> {
    if (10..=3600).contains(&v) {
        Ok(v)
    } else {
        // 哨兵族约定 `name:payload`:不带空格、不内嵌散文(文案交前端)。
        Err(format!("gateway_invalid_idle_timeout:{v}"))
    }
}

/// 用户令牌表校验:truth 非空单行;token 非空且 alphabet 限
/// [A-Za-z0-9._@-](§16-E4:JSON-escape-safe 还原的前提,自动派生令牌
/// 与用户令牌同约束)。
fn validate_token_map(entries: &[TokenMapEntryWire]) -> Result<(), String> {
    for e in entries {
        if e.truth.trim().is_empty() {
            return Err("token map: truth 不能为空".to_string());
        }
        if e.truth.contains(['\n', '\r']) {
            return Err(
                "token map: truth 必须单行(多行真值无法 JSON-escape-safe 还原,§16-E4)".to_string(),
            );
        }
        if e.token.is_empty()
            || !e
                .token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '-'))
        {
            return Err(format!(
                "token map: token 只能含 [A-Za-z0-9._@-]: {:?}",
                e.token
            ));
        }
    }
    Ok(())
}

// ─── 隐私保护统计(2026-10-21)─────────────────────────────────────
// 内容(原文/令牌)只经这三条命令服务本机设置页,绝不出本机;remote /
// peer 帧结构性不可达(RemoteInbound 无对应命令);实现里不写 app_log /
// 审计 / 事件广播。

use kaya_core::gateway::privacy_log::{self, PrivacyFilter, PrivacyRecord, PrivacyStats};
use kaya_core::gateway::request_log::{self, RequestEvent, RequestEventFilter, RequestStats};

#[derive(serde::Serialize)]
pub struct PrivacyRecordsResult {
    pub records: Vec<PrivacyRecord>,
    /// 分页单位 = **聚合后的行数**(同维度 + 同内容合成一行)。
    pub total: u64,
    /// 命中过滤条件的**视图原始记录数**(2026-10-24 v2):只供摘要
    /// (「N 条原始记录」)使用,不得拿来做清空确认 / 按钮禁用 —— 它与
    /// 删除谓词不同源(带时间窗时坏 ts 记录可见但不可删)。
    pub raw_total: u64,
    /// **可清除记录数**(2026-10-24 review):与 `clear_filtered` 的实际
    /// 删除谓词同源(`privacy_log::count_clearable`),供清空确认文案与
    /// 「清空当前视图」按钮禁用。带时间窗时坏 ts 记录读取侧可见、删除侧
    /// 不命中,因此它可能小于 `raw_total`。
    pub clearable_total: u64,
}

#[derive(serde::Serialize)]
pub struct PrivacyClearResult {
    pub cleared: u64,
}

fn privacy_dir() -> Result<std::path::PathBuf, String> {
    Ok(kaya_core::data_root::kaya_root()
        .ok_or("privacy_root_unavailable")?
        .join("gateway"))
}

fn gateway_log_file_name(kind: &str) -> Result<&'static str, String> {
    match kind {
        "privacy" => Ok(kaya_core::gateway::privacy_log::EVENTS_FILE_NAME),
        "request" => Ok(kaya_core::gateway::request_log::REQUEST_EVENTS_FILE_NAME),
        "compatibility" => {
            Ok(kaya_core::gateway::compatibility_log::COMPATIBILITY_EVENTS_FILE_NAME)
        }
        _ => Err("gateway_log_kind_invalid".to_string()),
    }
}

#[derive(Clone, Copy)]
#[cfg_attr(not(test), allow(dead_code))]
enum LogPlatform {
    Mac,
    Other,
}

/// 可注入执行层:测试只检查参数/退出状态,不启动用户应用。
fn open_log_with(
    path: &Path,
    platform: LogPlatform,
    mut execute: impl FnMut(Option<(&str, &[&str])>, &Path) -> Result<bool, ()>,
) -> Result<(), String> {
    let command = match platform {
        LogPlatform::Mac => Some(("/usr/bin/open", &["-a", "TextEdit"][..])),
        LogPlatform::Other => None,
    };
    match execute(command, path) {
        Ok(true) => Ok(()),
        _ => Err("gateway_log_open_failed".into()),
    }
}

fn open_gateway_log_file<R: tauri::Runtime>(app: &AppHandle<R>, path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let platform = {
        let _ = app;
        LogPlatform::Mac
    };
    #[cfg(not(target_os = "macos"))]
    let platform = LogPlatform::Other;
    open_log_with(path, platform, |command, path| {
        #[cfg(target_os = "macos")]
        {
            let (program, args) = command.ok_or(())?;
            std::process::Command::new(program)
                .args(args)
                .arg(path)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|status| status.success())
                .map_err(|_| ())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = command;
            let path = path.to_str().ok_or(())?;
            app.opener()
                .open_path(path, None::<String>)
                .map(|_| true)
                .map_err(|_| ())
        }
    })
}

fn gateway_log_path_for<R: tauri::Runtime>(
    app: &AppHandle<R>,
    kind: &str,
) -> Result<PathBuf, String> {
    let file = gateway_log_file_name(kind)?;
    let state = app
        .try_state::<GatewayTauriState>()
        .ok_or("gateway_log_state_unavailable")?;
    let path = state.home.join(".kaya").join("gateway").join(file);
    if !path.is_absolute() {
        return Err("gateway_log_path_invalid".into());
    }
    Ok(path)
}

/// 仅固定三类日志,显示 Rust 实际解析的绝对路径(文件尚未生成也可显示)。
#[tauri::command]
pub async fn gateway_log_path<R: tauri::Runtime>(
    app: AppHandle<R>,
    kind: String,
) -> Result<String, String> {
    let path = gateway_log_path_for(&app, &kind)?;
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| "gateway_log_path_invalid".into())
}

/// 文件检查和平台打开均隔离到阻塞任务;macOS 等待并回收 child,按退出状态裁决。
/// WebView 只能传 privacy/request/compatibility,不接受路径,不增加 capability。
#[tauri::command]
pub async fn gateway_open_log<R: tauri::Runtime>(
    app: AppHandle<R>,
    kind: String,
) -> Result<(), String> {
    let path = gateway_log_path_for(&app, &kind)?;
    tauri::async_runtime::spawn_blocking(move || match std::fs::metadata(&path) {
        Ok(meta) if meta.is_file() => open_gateway_log_file(&app, &path),
        Ok(_) => Err("gateway_log_open_failed".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err("gateway_log_not_found".into()),
        Err(_) => Err("gateway_log_open_failed".into()),
    })
    .await
    .map_err(|_| "gateway_log_open_failed".to_string())?
}

/// 命令顶层参数 → 过滤条件(维度 + 时间窗)。
///
/// 时间窗边界非法在**读取侧不报错**(边界解析失败 = 该侧不设限,见
/// `privacy_log::PrivacyFilter` 的说明);**删除侧**由
/// `gateway_privacy_clear` 独立校验并拒绝(非法边界不得退化成全量删除)。
/// 过滤逻辑本体在 kaya-core,壳层只做参数搬运。
// Tauri wire 故意平铺全部筛选参数(JS 侧也按同名顶层 key 传),不为此改协议。
#[allow(clippy::too_many_arguments)]
fn privacy_filter(
    agent: Option<String>,
    category: Option<String>,
    action: Option<String>,
    route_entry: Option<String>,
    confidence: Option<String>,
    query: Option<String>,
    since: Option<String>,
    until: Option<String>,
    // 2026-10-26 Task 6(spec §10.1):明细 v2 的四个诊断维度,追加在参数
    // 表末尾(wire camelCase:contentKind / decisionReason / appVersion /
    // protocol)。
    content_kind: Option<String>,
    decision_reason: Option<String>,
    app_version: Option<String>,
    protocol: Option<String>,
) -> PrivacyFilter {
    PrivacyFilter {
        agent,
        category,
        action,
        route_entry,
        confidence,
        content_kind,
        decision_reason,
        app_version,
        protocol,
        query,
        since,
        until,
    }
}

fn privacy_risk_rank(record: &PrivacyRecord) -> (u8, u8) {
    let action = match record.action.as_str() {
        "warned" => 0,
        "tokenized" => 1,
        _ => 2,
    };
    // 风险动作优先;有效置信度内 heuristic 优先于未知,同级再按时间倒序。
    let confidence = match privacy_log::effective_confidence(record) {
        "named_secret" => 0,
        "validated_pii" => 1,
        "pattern_pii" => 2,
        "named" => 3,
        "heuristic" => 4,
        _ => 5,
    };
    (action, confidence)
}

/// 分页纯函数(测试直连):未改写风险在前,同级按置信度与时间倒序;
/// 过滤 = 维度 + 搜索 + 时间窗;**先按内容聚合再分页**(2026-10-24 v2),
/// limit 钳到 [1, 1000]。
fn privacy_records_page(
    dir: &std::path::Path,
    offset: u32,
    limit: u32,
    filter: &PrivacyFilter,
) -> std::io::Result<PrivacyRecordsResult> {
    let limit = limit.clamp(1, 1000) as usize;
    let filtered = privacy_log::filtered_records(dir, filter)?;
    // 计数与删除同源(2026-10-24 review):`filtered` 已排除过期记录,
    // 因此 `count_clearable` 与 `clear_filtered` 的「可见删除数」一致。
    let raw_total = filtered.len() as u64;
    let clearable_total = privacy_log::count_clearable(&filtered, filter) as u64;
    let mut recs = privacy_log::aggregate_by_content(filtered);
    recs.sort_by(|a, b| {
        privacy_risk_rank(a)
            .cmp(&privacy_risk_rank(b))
            .then(b.ts.cmp(&a.ts))
    });
    let total = recs.len() as u64;
    let records = recs.into_iter().skip(offset as usize).take(limit).collect();
    Ok(PrivacyRecordsResult {
        records,
        total,
        raw_total,
        clearable_total,
    })
}

#[tauri::command]
pub async fn gateway_privacy_stats(
    since: Option<String>,
    until: Option<String>,
) -> Result<PrivacyStats, String> {
    let dir = privacy_dir()?;
    tauri::async_runtime::spawn_blocking(move || {
        privacy_log::stats_window(&dir, since.as_deref(), until.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|_| "privacy_read_failed".to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn gateway_privacy_records(
    offset: Option<u32>,
    limit: Option<u32>,
    agent: Option<String>,
    category: Option<String>,
    action: Option<String>,
    route_entry: Option<String>,
    confidence: Option<String>,
    query: Option<String>,
    since: Option<String>,
    until: Option<String>,
    content_kind: Option<String>,
    decision_reason: Option<String>,
    app_version: Option<String>,
    protocol: Option<String>,
) -> Result<PrivacyRecordsResult, String> {
    let dir = privacy_dir()?;
    tauri::async_runtime::spawn_blocking(move || {
        privacy_records_page(
            &dir,
            offset.unwrap_or(0),
            limit.unwrap_or(200),
            &privacy_filter(
                agent,
                category,
                action,
                route_entry,
                confidence,
                query,
                since,
                until,
                content_kind,
                decision_reason,
                app_version,
                protocol,
            ),
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|_| "privacy_read_failed".to_string())
}

fn privacy_clear_error_message(error: privacy_log::PrivacyClearError) -> String {
    use privacy_log::PrivacyClearError as ClearError;
    match error {
        ClearError::Read(_) => "privacy_read_failed".to_string(),
        ClearError::Write(_) => "privacy_write_failed".to_string(),
        ClearError::InvalidTimeBoundary(which) => {
            format!("privacy_invalid_time_boundary:{which}")
        }
    }
}

/// 清除:**所有过滤参数为 null = 全量清空**;有任一过滤参数 = 只清除
/// 命中条件的记录,未命中的记录完整保留。Tauri 2 对 `Option<T>` 的缺失
/// key 走 `visit_none()`(缺 key 与 null 同为 None);前端
/// `gatewayPrivacy.ts` 统一传 null 只为 wire 形状稳定,不是协议要求。
///
/// **全量清空**连带清空请求与兼容事件流;选择性清空**不动**这两类事件
/// (两套过滤维度不同源,部分删除无从映射)。任一关联事件清空失败都按固定
/// 哨兵报错,此前已清的明细 / 事件不回滚,也不伪报全部成功。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn gateway_privacy_clear(
    state: State<'_, GatewayTauriState>,
    agent: Option<String>,
    category: Option<String>,
    action: Option<String>,
    route_entry: Option<String>,
    confidence: Option<String>,
    query: Option<String>,
    since: Option<String>,
    until: Option<String>,
    content_kind: Option<String>,
    decision_reason: Option<String>,
    app_version: Option<String>,
    protocol: Option<String>,
) -> Result<PrivacyClearResult, String> {
    let dir = privacy_dir()?;
    let home = state.home.clone();
    let variant = state.variant.clone();
    let filter = privacy_filter(
        agent,
        category,
        action,
        route_entry,
        confidence,
        query,
        since,
        until,
        content_kind,
        decision_reason,
        app_version,
        protocol,
    );
    // 删除侧拒绝非法输入，避免一个坏边界把筛选清除扩大成全量清除。
    if let Some(which) = filter.invalid_time_boundary() {
        return Err(format!("privacy_invalid_time_boundary:{which}"));
    }
    tauri::async_runtime::spawn_blocking(move || {
        config::with_owner_authority(&home, &variant, || {
            let cleared = if filter.is_empty() {
                use privacy_log::ClearAllLogsError;
                privacy_log::clear_all_logs(&dir).map_err(|error| match error {
                    ClearAllLogsError::Privacy(error) => privacy_clear_error_message(error),
                    ClearAllLogsError::Request(_) => "privacy_request_log_clear_failed".to_string(),
                    ClearAllLogsError::Compatibility(_) => {
                        "privacy_compatibility_log_clear_failed".to_string()
                    }
                })? as u64
            } else {
                privacy_log::clear_filtered(&dir, &filter).map_err(privacy_clear_error_message)?
                    as u64
            };
            Ok(PrivacyClearResult { cleared })
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

// ─── 请求级零内容观测(2026-10-26 Task 6,spec §10.2)──────────────────
// 请求事件(零内容:纯计数与维度标识,结构上无原文 / 令牌 / 字段路径 /
// 消息体)经这两条命令服务本机设置页,与隐私明细同纪律:绝不出本机,
// 不写 app_log / 审计 / 事件广播。读失败哨兵复用 `privacy_read_failed`
// (与明细同一条读路径契约,前端同一映射)。

#[derive(serde::Serialize)]
pub struct RequestEventsResult {
    pub events: Vec<RequestEvent>,
    /// 命中过滤条件的事件总数(分页分母)。
    pub total: u64,
}

/// 命令顶层参数 → 请求事件过滤条件(维度 + 时间窗;解析口径全在
/// kaya-core,壳层只搬运)。`media` 短码 = `preserved` / `rejected` / `none`
/// (spec §10.3「媒体保留 / 媒体拒绝」筛选),两条命令**参数对称**:指标与
/// 列表必须吃同一组筛选,否则「筛了列表、没筛指标」。
#[allow(clippy::too_many_arguments)]
fn request_filter(
    agent: Option<String>,
    route_entry: Option<String>,
    app_version: Option<String>,
    outcome: Option<String>,
    media: Option<String>,
    since: Option<String>,
    until: Option<String>,
) -> RequestEventFilter {
    RequestEventFilter {
        agent,
        route_entry,
        app_version,
        outcome,
        media,
        since,
        until,
    }
}

/// 分页纯函数(测试直连):新的在前(文件顺序反转),limit 钳到 [1, 1000]。
fn request_events_page(
    dir: &std::path::Path,
    offset: u32,
    limit: u32,
    filter: &RequestEventFilter,
) -> std::io::Result<RequestEventsResult> {
    let limit = limit.clamp(1, 1000) as usize;
    let filtered = request_log::events(dir, filter)?;
    let total = filtered.len() as u64;
    let events = filtered
        .into_iter()
        .rev()
        .skip(offset as usize)
        .take(limit)
        .collect();
    Ok(RequestEventsResult { events, total })
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn gateway_request_stats(
    agent: Option<String>,
    route_entry: Option<String>,
    app_version: Option<String>,
    outcome: Option<String>,
    media: Option<String>,
    since: Option<String>,
    until: Option<String>,
) -> Result<RequestStats, String> {
    let dir = privacy_dir()?;
    tauri::async_runtime::spawn_blocking(move || {
        request_log::stats_filtered(
            &dir,
            &request_filter(
                agent,
                route_entry,
                app_version,
                outcome,
                media,
                since,
                until,
            ),
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|_| "privacy_read_failed".to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn gateway_request_events(
    offset: Option<u32>,
    limit: Option<u32>,
    agent: Option<String>,
    route_entry: Option<String>,
    app_version: Option<String>,
    outcome: Option<String>,
    media: Option<String>,
    since: Option<String>,
    until: Option<String>,
) -> Result<RequestEventsResult, String> {
    let dir = privacy_dir()?;
    tauri::async_runtime::spawn_blocking(move || {
        request_events_page(
            &dir,
            offset.unwrap_or(0),
            limit.unwrap_or(200),
            &request_filter(
                agent,
                route_entry,
                app_version,
                outcome,
                media,
                since,
                until,
            ),
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|_| "privacy_read_failed".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider_auth::{OAUTH_EXPIRED, OAUTH_NOT_LOGGED_IN};
    use kaya_core::gateway::config::GatewayConfig;
    use std::collections::HashMap as StdHashMap;

    fn privacy_records_page(
        dir: &Path,
        offset: u32,
        limit: u32,
        filter: &PrivacyFilter,
    ) -> PrivacyRecordsResult {
        super::privacy_records_page(dir, offset, limit, filter).unwrap()
    }

    // ── wire shape tripwire(同 chat_args_rejects_camel_case_payload 模式):
    // Tauri 2 不做参数大小写转换,args struct 也不带 rename_all;camelCase
    // 形态必须反序列化失败(deny_unknown_fields 把「未知键被静默忽略」
    // 这条退路也钉死)。若未来有人加 camelCase rename,本测试大声失败。 ──

    #[test]
    fn gateway_args_reject_camel_case_payload() {
        let res: Result<GatewaySetFlagsArgs, _> =
            serde_json::from_str(r#"{ "strictUnknown": true }"#);
        assert!(res.is_err(), "camelCase strictUnknown must NOT deserialize");
        let res: Result<GatewaySetFlagsArgs, _> =
            serde_json::from_str(r#"{ "claudeDirect": true }"#);
        assert!(res.is_err(), "camelCase claudeDirect must NOT deserialize");
        // snake_case 正形可解析,缺省字段 → None。
        let parsed: GatewaySetFlagsArgs =
            serde_json::from_str(r#"{ "strict_unknown": true }"#).unwrap();
        assert_eq!(parsed.strict_unknown, Some(true));
        assert_eq!(parsed.claude_direct, None);
        // 2026-10-20(批次一 §6.1):看门狗秒数同模式(camelCase 拒、snake 收)。
        assert!(
            serde_json::from_str::<GatewaySetFlagsArgs>(r#"{ "streamIdleTimeoutSecs": 300 }"#)
                .is_err(),
            "camelCase streamIdleTimeoutSecs must NOT deserialize"
        );
        let parsed: GatewaySetFlagsArgs =
            serde_json::from_str(r#"{ "stream_idle_timeout_secs": 300 }"#).unwrap();
        assert_eq!(parsed.stream_idle_timeout_secs, Some(300));
        // enabled 是必填:{ } 与拼错键都失败。
        assert!(serde_json::from_str::<GatewaySetEnabledArgs>(r#"{}"#).is_err());
        let parsed: GatewaySetEnabledArgs = serde_json::from_str(r#"{ "enabled": true }"#).unwrap();
        assert!(parsed.enabled);
    }

    #[test]
    fn gateway_status_wire_serializes_snake_case() {
        let wire = GatewayStatusWire {
            enabled: true,
            app_enabled: true,
            running: true,
            port: Some(19737),
            blocked_by: Some("com.kaya.dev".to_string()),
            claude_direct: false,
            strict_unknown: true,
            scrub_level: "balanced".to_string(),
            tokenized_requests: 7,
            warned_events: 3,
            unknown_paths: 1,
            catalog: vec![GatewayCatalogRowWire {
                provider_id: "p_ab12cd34".to_string(),
                model_id: "deepseek-v4-flash".to_string(),
                provider_name: "Deepseek".to_string(),
                display_name: "Deepseek (deepseek-v4-flash)".to_string(),
                alias: "kaya/deepseek".to_string(),
                anthropic: true,
                openai: true,
                openai_chat: true,
                openai_responses: true,
                responses_compact_passthrough: false,
                anthropic_count_tokens_passthrough: true,
                enabled: true,
                credential_ready: true,
                context_window: Some(128_000),
                max_output_tokens: Some(8_192),
                vision: true,
                thinking: true,
                source: "auto".to_string(),
                adapter: Some("responses_to_chat".to_string()),
                adapters: vec!["responses_to_chat".to_string()],
            }],
            // 2026-10-20(批次一 Task 5):投影诊断 wire 字段,reason 序列化
            // snake_case,锁 wire 形状不漂移。
            projection_diag: vec![AgentProjectionDiagWire {
                agent_id: "claude-code".to_string(),
                included: 1,
                included_by_provider: std::collections::BTreeMap::from([("p_a".into(), 1)]),
                excluded: vec![agent_model_sync::ProjectionExclusion {
                    provider_id: "p_a".to_string(),
                    provider_name: "A".to_string(),
                    model_id: "m1".to_string(),
                    reason: agent_model_sync::ProjectionExclusionReason::CredentialNotReady,
                }],
                // 2026-10-21(review I1):权威性标志上 wire —— false 时消费方
                // 不得把「没记排除」读成「已接入」。
                authoritative: true,
            }],
            // 2026-10-20(批次一 §6.1):上游中止计数(纯计数,零内容)。
            upstream_timeouts: 2,
            upstream_stream_errors: 5,
        };
        let v = serde_json::to_value(&wire).unwrap();
        for key in [
            "enabled",
            "running",
            "port",
            "blocked_by",
            "claude_direct",
            "strict_unknown",
            // 2026-10-22 解耦:网关独立脱敏档位(前端名)上 wire。
            "scrub_level",
            "tokenized_requests",
            "warned_events",
            "unknown_paths",
            "catalog",
            // 2026-10-20(批次一 Task 5):投影诊断 wire 字段,reason 内嵌
            // snake_case 序列化(ProjectionExclusionReason 的 rename_all)。
            "projection_diag",
            // 2026-10-20(批次一 §6.1):上游中止计数 wire 字段。
            "upstream_timeouts",
            "upstream_stream_errors",
        ] {
            assert!(v.get(key).is_some(), "missing key {key}");
        }
        assert_eq!(v["blocked_by"], "com.kaya.dev");
        assert_eq!(v["tokenized_requests"], 7);
        assert_eq!(v["upstream_timeouts"], 2);
        assert_eq!(v["upstream_stream_errors"], 5);
        // §19 + Task 9:catalog 行是 snake_case 投影,身份键 provider_id +
        // model_id,零 key 零端点值;Task 4 起另带协议切片 / 别名 / 元数据。
        assert_eq!(v["catalog"][0]["provider_id"], "p_ab12cd34");
        assert_eq!(v["catalog"][0]["model_id"], "deepseek-v4-flash");
        assert_eq!(v["catalog"][0]["provider_name"], "Deepseek");
        assert_eq!(
            v["catalog"][0]["display_name"],
            "Deepseek (deepseek-v4-flash)"
        );
        assert_eq!(v["catalog"][0]["alias"], "kaya/deepseek");
        assert_eq!(v["catalog"][0]["anthropic"], true);
        assert_eq!(v["catalog"][0]["openai"], true);
        assert_eq!(v["catalog"][0]["openai_chat"], true);
        assert_eq!(v["catalog"][0]["openai_responses"], true);
        assert_eq!(v["catalog"][0]["responses_compact_passthrough"], false);
        assert_eq!(v["catalog"][0]["anthropic_count_tokens_passthrough"], true);
        assert_eq!(v["catalog"][0]["enabled"], true);
        assert_eq!(v["catalog"][0]["credential_ready"], true);
        assert_eq!(v["catalog"][0]["context_window"], 128_000);
        assert_eq!(v["catalog"][0]["max_output_tokens"], 8_192);
        assert_eq!(v["catalog"][0]["vision"], true);
        assert_eq!(v["catalog"][0]["thinking"], true);
        assert_eq!(v["catalog"][0]["source"], "auto");
        assert_eq!(v["catalog"][0]["adapter"], "responses_to_chat");
        assert_eq!(
            v["catalog"][0]["adapters"],
            serde_json::json!(["responses_to_chat"])
        );
        // 2026-10-20(批次一 Task 5):projection_diag 行内容断言 —— reason 序
        // 列化为 snake_case,agent_id 与 included 形状锁定。
        assert_eq!(v["projection_diag"][0]["agent_id"], "claude-code");
        assert_eq!(v["projection_diag"][0]["included"], 1);
        assert_eq!(v["projection_diag"][0]["authoritative"], true);
        assert_eq!(
            v["projection_diag"][0]["excluded"][0]["reason"],
            "credential_not_ready"
        );
        assert!(v.get("blockedBy").is_none());
        assert!(v.get("claudeDirect").is_none());
        assert!(v["catalog"][0].get("openaiChat").is_none());
        assert!(v["catalog"][0].get("credentialReady").is_none());
        assert!(v.get("projectionDiag").is_none());
        assert!(v.get("upstreamTimeouts").is_none());
        assert!(v.get("upstreamStreamErrors").is_none());
    }

    #[test]
    fn token_map_validation() {
        let ok = vec![TokenMapEntryWire {
            truth: "张伟".to_string(),
            token: "person-a".to_string(),
        }];
        assert!(validate_token_map(&ok).is_ok());
        for bad in [
            TokenMapEntryWire {
                truth: "".into(),
                token: "t".into(),
            },
            TokenMapEntryWire {
                truth: "  ".into(),
                token: "t".into(),
            },
            TokenMapEntryWire {
                truth: "a\nb".into(),
                token: "t".into(),
            },
            TokenMapEntryWire {
                truth: "a".into(),
                token: "".into(),
            },
            TokenMapEntryWire {
                truth: "a".into(),
                token: "has space".into(),
            },
            TokenMapEntryWire {
                truth: "a".into(),
                token: "中文令牌".into(),
            },
        ] {
            assert!(
                validate_token_map(std::slice::from_ref(&bad)).is_err(),
                "{bad:?}"
            );
        }
    }

    // ── build_route_snapshot(tempdir 库 + 内存 KeyStore)────────────────

    struct FakeKeys(StdHashMap<String, String>);
    impl KeyStore for FakeKeys {
        fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
            self.0.insert(key.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&mut self, key: &str) -> Result<(), String> {
            self.0.remove(key);
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<String>, String> {
            Ok(self.0.get(key).cloned())
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test(flavor = "current_thread")]
    async fn byok_endpoint_change_blocks_cold_start_and_route_rebuild() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let approved = wiremock::MockServer::start().await;
        let other = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let path = home.join("model-library.json");
        let legacy = home.join("agent-providers.json");
        struct Vault<'a>(&'a Path, &'a crate::isolated_test::InMemorySecretsBackend);
        impl KeyStore for Vault<'_> {
            fn set(&mut self, _: &str, _: &str) -> Result<(), String> {
                panic!("unbound key write")
            }
            fn get(&self, _: &str) -> Result<Option<String>, String> {
                panic!("unbound key read")
            }
            fn delete(&mut self, _: &str) -> Result<(), String> {
                panic!("unbound key deletion")
            }
            fn provider_store_path(&self) -> Result<Option<std::path::PathBuf>, String> {
                Ok(Some(self.0.to_owned()))
            }
            fn provider_vault(&self) -> Option<crate::secret_tauri::ProviderVault<'_>> {
                Some(crate::secret_tauri::ProviderVault {
                    be: self.1,
                    region: crate::auth_region::Region::Cn,
                    staging: false,
                })
            }
        }
        let backend = crate::isolated_test::InMemorySecretsBackend::default();
        let mut keys = Vault(&path, &backend);
        let id = "p_c0de0001";
        let provider = slice_provider(id, "bound", None, Some((&approved.uri(), "chat")), None);
        let save = |keys: &mut Vault<'_>, provider, edit| {
            model_library::run_library_op(
                &path,
                &legacy,
                home,
                model_library::LibraryOp::Upsert {
                    edit,
                    provider: Box::new(provider),
                    api_key: Some("synthetic-key".into()),
                    clear_api_key: false,
                },
                keys,
                &agent_model_sync::GatewaySyncMode::Disabled,
            )
            .result
            .unwrap()
        };
        let mut providers = save(
            &mut keys,
            provider,
            model_library::ModelProviderEdit::Create,
        );
        let build = |keys: &mut Vault<'_>| {
            build_route_snapshot(home, &path, ScrubLevel::Strict, keys, &HashMap::new())
                .unwrap()
                .0
        };
        let initial = build(&mut keys);
        assert_eq!(initial.catalog.len(), 1);
        let route = initial
            .catalog
            .values()
            .next()
            .unwrap()
            .routes
            .values()
            .next()
            .unwrap();
        assert_eq!(route.base_url, approved.uri());
        assert!(route.api_key.as_deref() == Some("synthetic-key"));
        // 通过真实回环网关发请求，先证明夹具能送到原地址，再更换磁盘端点。
        let state = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        state.set_app_log(false);
        state.set_audit(false);
        state.set_usage(false);
        state.set_privacy(false);
        state.swap_snapshot(initial);
        let server = serve(state.clone(), 0).await.unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = || {
            client
            .post(format!("http://127.0.0.1:{}/v1/chat/completions", server.port))
            .json(&serde_json::json!({"model":"kaya/m1","messages":[{"role":"user","content":"test"}]}))
            .send()
        };
        request().await.unwrap();
        let requests = approved.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].headers["authorization"], "Bearer synthetic-key");
        providers[0].openai.as_mut().unwrap().base_url = other.uri();
        model_library::write_providers_for_test(&path, &providers).unwrap();
        let rebuilt = build(&mut keys);
        assert!(
            rebuilt.catalog.is_empty()
                && rebuilt
                    .native_chat_routes
                    .as_ref()
                    .is_some_and(HashMap::is_empty)
        );
        state.swap_snapshot(rebuilt);
        assert!(!request().await.unwrap().status().is_success());
        assert!(other.received_requests().await.unwrap().is_empty());
        server.stop().await;
        let mut restarted = Vault(&path, &backend);
        assert!(build(&mut restarted).catalog.is_empty());
        assert!(model_library::read_discovery_snapshot(&path, id, &restarted).is_err());
        let revision = model_library::read_editor_snapshot(&path, id)
            .unwrap()
            .revision;
        save(
            &mut restarted,
            providers.remove(0),
            model_library::ModelProviderEdit::Update {
                expected_revision: revision,
                restore_model_ids: vec![],
            },
        );
        assert_eq!(build(&mut restarted).catalog.len(), 1);
        // 水位已封存的 vault 上新出现的无绑定密钥（如残留或绕过写入）必须 fail-closed 拦截且不得自动签发。
        restarted
            .replace_credential_pair(id, [Some("post-watermark-unbound"), None])
            .unwrap();
        assert!(build(&mut restarted).catalog.is_empty());
        assert_eq!(restarted.credential_pair(id).unwrap()[1], None);

        // 全新升级前（尚无 backfill_done 水位）仅有密钥的条目在冷启动或刷新时直接复用并补齐绑定；
        // 补齐绑定之后，若磁盘端点再被修改仍会 fail-closed 拦截。
        let legacy_backend = crate::isolated_test::InMemorySecretsBackend::default();
        let mut legacy_vault = Vault(&path, &legacy_backend);
        legacy_vault
            .replace_credential_pair(id, [Some("legacy"), None])
            .unwrap();
        let migrated = build(&mut legacy_vault);
        assert_eq!(migrated.catalog.len(), 1);
        let migrated_route = migrated
            .catalog
            .values()
            .next()
            .unwrap()
            .routes
            .values()
            .next()
            .unwrap();
        assert_eq!(migrated_route.api_key.as_deref(), Some("legacy"));
        assert!(
            legacy_vault.credential_pair(id).unwrap()[1].is_some(),
            "缺失的 endpoint_v1 绑定必须在快照构建时一次性回填"
        );
        let mut after_backfill = model_library::read_providers(&path).unwrap();
        after_backfill[0].openai.as_mut().unwrap().base_url = approved.uri();
        model_library::write_providers_for_test(&path, &after_backfill).unwrap();
        assert!(build(&mut legacy_vault).catalog.is_empty());
    }

    /// 可注入「keychain 读失败」的 fake(§18.2 目录降级 / 路由严格分级
    /// 测试用):`failing` 集合里的 key 名一律返回 Err。
    struct FailingKeys {
        ok: StdHashMap<String, String>,
        failing: std::collections::HashSet<String>,
    }
    impl KeyStore for FailingKeys {
        fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
            self.ok.insert(key.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&mut self, key: &str) -> Result<(), String> {
            self.ok.remove(key);
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<String>, String> {
            if self.failing.contains(key) {
                return Err(format!("simulated keychain failure: {key}"));
            }
            Ok(self.ok.get(key).cloned())
        }
    }

    /// 计数 fake(Task 9:同 provider 多模型共享一把 key,预读每 provider
    /// 恰好一次的断言依据):记录每个 key 名的 get 调用次数。Task 6 增加
    /// oauth token 包的本地读计数(每条 provider 一次)。
    struct CountingKeys {
        ok: StdHashMap<String, String>,
        gets: std::cell::RefCell<StdHashMap<String, usize>>,
        /// oauth provider id → access token(Task 6 的本地凭据面)。
        oauth: StdHashMap<String, String>,
        oauth_gets: std::cell::RefCell<StdHashMap<String, usize>>,
    }
    impl CountingKeys {
        fn new(ok: StdHashMap<String, String>) -> Self {
            Self {
                ok,
                gets: std::cell::RefCell::new(StdHashMap::new()),
                oauth: StdHashMap::new(),
                oauth_gets: std::cell::RefCell::new(StdHashMap::new()),
            }
        }
        fn gets(&self, key: &str) -> usize {
            self.gets.borrow().get(key).copied().unwrap_or(0)
        }
        fn oauth_gets(&self, provider_id: &str) -> usize {
            self.oauth_gets
                .borrow()
                .get(provider_id)
                .copied()
                .unwrap_or(0)
        }
        fn oauth_total_gets(&self) -> usize {
            self.oauth_gets.borrow().values().sum()
        }
    }
    impl KeyStore for CountingKeys {
        fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
            self.ok.insert(key.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&mut self, key: &str) -> Result<(), String> {
            self.ok.remove(key);
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<String>, String> {
            *self.gets.borrow_mut().entry(key.to_string()).or_insert(0) += 1;
            Ok(self.ok.get(key).cloned())
        }
        fn oauth_credential(
            &self,
            provider_id: &str,
        ) -> Result<Option<crate::model_library::OAuthCredential>, String> {
            Ok(self.oauth_access_token(provider_id)?.map(|token| {
                crate::model_library::OAuthCredential {
                    token,
                    account_id: None,
                }
            }))
        }
        fn oauth_access_token(&self, provider_id: &str) -> Result<Option<String>, String> {
            *self
                .oauth_gets
                .borrow_mut()
                .entry(provider_id.to_string())
                .or_insert(0) += 1;
            Ok(self.oauth.get(provider_id).cloned())
        }
    }

    /// Task 6 fixture:oauth / api_key 两种 provider 的最小形状(只用于
    /// `collect_oauth_bearers` 的凭据面测试)。
    fn oauth_provider_fixture(id: &str) -> model_library::ModelProvider {
        model_library::ModelProvider {
            id: id.to_string(),
            name: id.to_string(),
            preset_id: Some("kimi-code-plan-cn".to_string()),
            chat: None,
            anthropic: None,
            openai: Some(model_library::ProviderEndpointV2 {
                base_url: "https://api.kimi.com/coding/v1".to_string(),
                wire: "chat".to_string(),
                enabled: true,
            }),
            auth_kind: Some("oauth".to_string()),
            legacy_entry_id: None,
            models: vec![model_library::ProviderModel {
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

    fn api_key_provider_fixture(id: &str) -> model_library::ModelProvider {
        let mut p = oauth_provider_fixture(id);
        p.auth_kind = None;
        p
    }

    #[test]
    fn gateway_oauth_refresh_uses_the_original_provider_and_slice() {
        let provider = oauth_provider_fixture("p_0a1b2c3d");
        let route = EntryRoute {
            base_url: "https://api.kimi.com/coding/v1".into(),
            model: "kimi-for-coding".into(),
            protocol: Some(Protocol::OpenAiChat),
            provider_id: provider.id.clone(),
            oauth_preset_id: provider.preset_id.clone(),
            ..EntryRoute::default()
        };
        assert!(oauth_provider_matches_gateway_route(
            std::slice::from_ref(&provider),
            &route
        ));

        let mut renamed = provider.clone();
        renamed.name = "Current label".into();
        assert!(oauth_provider_matches_gateway_route(&[renamed], &route));

        let mut new_auth = provider.clone();
        new_auth.auth_kind = None;
        assert!(!oauth_provider_matches_gateway_route(&[new_auth], &route));

        let mut new_endpoint = provider.clone();
        new_endpoint
            .openai
            .as_mut()
            .unwrap()
            .base_url
            .push_str("/other");
        assert!(!oauth_provider_matches_gateway_route(
            &[new_endpoint],
            &route
        ));

        let mut disabled_model = provider.clone();
        disabled_model.models[0].enabled = false;
        assert!(!oauth_provider_matches_gateway_route(
            &[disabled_model],
            &route
        ));
        assert!(!oauth_provider_matches_gateway_route(
            &[provider.clone(), provider],
            &route
        ));
    }

    /// 2026-10-27(OpenAI ChatGPT 订阅):`openai-chatgpt` preset 的 provider
    /// 形状(三协议切片 + oauth 认证)—— 账号身份相关用例的夹具。
    fn chatgpt_provider_fixture(id: &str) -> model_library::ModelProvider {
        model_library::ModelProvider {
            id: id.to_string(),
            name: "OpenAI ChatGPT".to_string(),
            preset_id: Some("openai-chatgpt".to_string()),
            chat: Some(model_library::ChatEndpointV2 {
                base_url: "https://chatgpt.com/backend-api/codex".to_string(),
                reasoning_model: None,
                thinking: "off".to_string(),
                max_context_messages: None,
                enabled: true,
            }),
            anthropic: Some(model_library::ProviderEndpointV2 {
                base_url: "https://chatgpt.com/backend-api/codex".to_string(),
                wire: "chat".to_string(),
                enabled: true,
            }),
            openai: Some(model_library::ProviderEndpointV2 {
                base_url: "https://chatgpt.com/backend-api/codex".to_string(),
                wire: "responses".to_string(),
                enabled: true,
            }),
            auth_kind: Some("oauth".to_string()),
            legacy_entry_id: None,
            models: vec![model_library::ProviderModel {
                id: "gpt-6-astra".to_string(),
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
                thinking_efforts: Vec::new(),
                thinking_default: None,
                effective_thinking: None,
                effective_thinking_efforts: Vec::new(),
            }],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: std::collections::BTreeMap::new(),
        }
    }

    fn write_library(home: &Path, json: &str) -> PathBuf {
        let path = home.join(".kaya").join("model-library.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, json).unwrap();
        path
    }

    // §17.3(2026-10-14)+ Task 9(v2):bindings 值是新形状
    // {provider_id, model_id, via_gateway};路由投影只收 via_gateway == true
    // 的绑定(legacy 载体 / via=false,fail-closed 不投影)。
    const LIBRARY: &str = r#"{
        "version": 2,
        "providers": [
            { "id": "p_aaaa0001", "name": "ds",
              "openai": { "base_url": "https://api.deepseek.com/v1" },
              "models": [ { "id": "deepseek-v4-flash" } ] },
            { "id": "p_bbbb0002", "name": "claude",
              "anthropic": { "base_url": "https://api.anthropic.com" },
              "models": [ { "id": "claude-sonnet-4-5" } ] }
        ],
        "bindings": {
            "kimi-code": { "provider_id": "p_aaaa0001", "model_id": "deepseek-v4-flash", "via_gateway": true },
            "claude-code": { "provider_id": "p_bbbb0002", "model_id": "claude-sonnet-4-5", "via_gateway": true }
        }
    }"#;

    #[test]
    fn build_snapshot_projects_bindings_routes_and_tokens() {
        let t = tempfile::tempdir().unwrap();
        let store_path = write_library(t.path(), LIBRARY);
        // 网关 config:两个 agent 的占位 token + strict_unknown。
        let mut cfg = GatewayConfig::default();
        let tok_kimi = config::ensure_placeholder_token(&mut cfg, "kimi-code");
        let tok_claude = config::ensure_placeholder_token(&mut cfg, "claude-code");
        cfg.strict_unknown = true;
        config::save_config(t.path(), &cfg).unwrap();
        let mut keys = FakeKeys(StdHashMap::from([(
            model_library::api_key_name("p_aaaa0001"),
            "sk-real-deepseek".to_string(),
        )]));
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert_eq!(notes, SnapshotNotes::default(), "{notes:?}");
        assert!(snap.strict_unknown);
        assert_eq!(snap.scrub_level, ScrubLevel::Strict);
        // kimi-code → openai 切片,key 从 keychain 进内存快照(仅内存);
        // Task 9:model = 供应商侧模型 id,route_id = <provider_id>:<model_id>。
        let kimi = snap.routes.get("kimi-code").unwrap();
        assert_eq!(kimi.base_url, "https://api.deepseek.com/v1");
        assert_eq!(kimi.model, "deepseek-v4-flash");
        assert_eq!(kimi.api_key.as_deref(), Some("sk-real-deepseek"));
        assert_eq!(kimi.protocol, Some(Protocol::OpenAiChat));
        assert_eq!(kimi.route_id, "p_aaaa0001:deepseek-v4-flash");
        // claude-code → anthropic 切片,无 key → Passthrough(None)。
        let claude = snap.routes.get("claude-code").unwrap();
        assert_eq!(claude.protocol, Some(Protocol::Anthropic));
        assert!(claude.api_key.is_none());
        // token 表:占位 token → agent_id,两个都有路由所以都投影。
        assert_eq!(
            snap.tokens.get(&tok_kimi).map(String::as_str),
            Some("kimi-code")
        );
        assert_eq!(
            snap.tokens.get(&tok_claude).map(String::as_str),
            Some("claude-code")
        );
    }

    /// 2026-10-27(OpenAI ChatGPT 订阅):`openai-chatgpt` preset 的三条
    /// 协议切片 —— Responses 原生、Chat 走 Chat→Responses 适配、Anthropic
    /// 走 Anthropic→Responses 适配;路由带显式上游 flavor(ChatGPT)。
    #[test]
    fn chatgpt_preset_expands_three_protocol_slices_with_adapters() {
        let mut provider = model_library::ModelProvider {
            id: "p_chatgpt01".to_string(),
            name: "OpenAI ChatGPT".to_string(),
            preset_id: Some("openai-chatgpt".to_string()),
            chat: Some(model_library::ChatEndpointV2 {
                base_url: "https://chatgpt.com/backend-api/codex".to_string(),
                reasoning_model: None,
                thinking: "off".to_string(),
                max_context_messages: Some(50),
                enabled: true,
            }),
            anthropic: Some(model_library::ProviderEndpointV2 {
                base_url: "https://chatgpt.com/backend-api/codex".to_string(),
                wire: "chat".to_string(),
                enabled: true,
            }),
            openai: Some(model_library::ProviderEndpointV2 {
                base_url: "https://chatgpt.com/backend-api/codex".to_string(),
                wire: "responses".to_string(),
                enabled: true,
            }),
            auth_kind: Some("oauth".to_string()),
            legacy_entry_id: None,
            models: vec![model_library::ProviderModel {
                id: "gpt-6-astra".to_string(),
                vision: None,
                enabled: true,
                responses_via_chat: false,
                source: "auto".to_string(),
                protocols: Vec::new(),
                slug: None,
                context_window: None,
                max_output_tokens: None,
                display_name: None,
                capabilities: Vec::new(),
                thinking: None,
                thinking_efforts: Vec::new(),
                thinking_default: None,
                effective_thinking: None,
                effective_thinking_efforts: Vec::new(),
            }],
            extra_headers: Default::default(),
            models_fetched_at: None,
            models_fetch_error: None,
        };
        provider.models[0].enabled = true;
        let rows = expand_catalog_rows(std::slice::from_ref(&provider));
        assert_eq!(rows.len(), 1, "ChatGPT provider 必须出行");
        let row = &rows[0];
        assert_eq!(
            row.upstream_flavor,
            Some(UpstreamFlavor::ChatgptResponses),
            "路由必须带显式上游 flavor"
        );
        let responses = row
            .slices
            .get(&Protocol::OpenAiResponses)
            .expect("Responses 切片");
        assert_eq!(responses.adapter, None, "Responses 是原生切片");
        assert_eq!(responses.base_url, "https://chatgpt.com/backend-api/codex");
        let chat = row.slices.get(&Protocol::OpenAiChat).expect("Chat 切片");
        assert_eq!(
            chat.adapter,
            Some(AdapterKind::ChatToResponses),
            "Chat 入站必须走 Chat→Responses 适配"
        );
        let anthropic = row
            .slices
            .get(&Protocol::Anthropic)
            .expect("Anthropic 切片");
        assert_eq!(
            anthropic.adapter,
            Some(AdapterKind::AnthropicToResponses),
            "Anthropic 入站必须走 Anthropic→Responses 适配"
        );
    }

    /// 2026-10-28:草稿把 ChatGPT 契约改坏(base_url 指错 + 三切片停用 +
    /// openai wire 改 chat)→ **写盘漏斗**规范回 canonical → 目录投影仍
    /// 出行三条切片(Responses 原生 / Chat→Responses / Anthropic→
    /// Responses),四家 Agent 仍全部可服务。
    #[test]
    fn chatgpt_broken_draft_still_serves_four_agents_after_normalization() {
        let mut provider = model_library::ModelProvider {
            id: "p_chatgpt02".to_string(),
            name: "OpenAI ChatGPT".to_string(),
            preset_id: Some("openai-chatgpt".to_string()),
            chat: Some(model_library::ChatEndpointV2 {
                base_url: "https://not-chatgpt.example.com/v1".to_string(),
                reasoning_model: None,
                thinking: "off".to_string(),
                max_context_messages: Some(50),
                enabled: false,
            }),
            anthropic: Some(model_library::ProviderEndpointV2 {
                base_url: "https://not-chatgpt.example.com/a".to_string(),
                wire: "chat".to_string(),
                enabled: false,
            }),
            openai: Some(model_library::ProviderEndpointV2 {
                base_url: "https://not-chatgpt.example.com/o".to_string(),
                wire: "chat".to_string(),
                enabled: false,
            }),
            auth_kind: Some("oauth".to_string()),
            legacy_entry_id: None,
            models: vec![model_library::ProviderModel {
                id: "gpt-6-astra".to_string(),
                vision: None,
                enabled: true,
                responses_via_chat: false,
                source: "auto".to_string(),
                protocols: Vec::new(),
                slug: None,
                context_window: None,
                max_output_tokens: None,
                display_name: None,
                capabilities: Vec::new(),
                thinking: None,
                thinking_efforts: Vec::new(),
                thinking_default: None,
                effective_thinking: None,
                effective_thinking_efforts: Vec::new(),
            }],
            extra_headers: Default::default(),
            models_fetched_at: None,
            models_fetch_error: None,
        };
        // 写盘漏斗(与 `normalize_provider` 内同一条)。
        model_library::enforce_chatgpt_upstream_contract(&mut provider);
        let rows = expand_catalog_rows(std::slice::from_ref(&provider));
        assert_eq!(rows.len(), 1, "规范化后必须出行");
        let row = &rows[0];
        assert_eq!(row.upstream_flavor, Some(UpstreamFlavor::ChatgptResponses));
        // 三条切片齐备 → claude-code(Anthropic)/ kimi-code·opencode(Chat)/
        // codex(Responses)四家全部可服务。
        let responses = row
            .slices
            .get(&Protocol::OpenAiResponses)
            .expect("Responses 切片");
        assert_eq!(responses.adapter, None, "Responses 是原生切片");
        assert_eq!(responses.base_url, "https://chatgpt.com/backend-api/codex");
        let chat = row.slices.get(&Protocol::OpenAiChat).expect("Chat 切片");
        assert_eq!(chat.adapter, Some(AdapterKind::ChatToResponses));
        assert_eq!(chat.base_url, "https://chatgpt.com/backend-api/codex");
        let anthropic = row
            .slices
            .get(&Protocol::Anthropic)
            .expect("Anthropic 切片");
        assert_eq!(anthropic.adapter, Some(AdapterKind::AnthropicToResponses));
        assert_eq!(anthropic.base_url, "https://chatgpt.com/backend-api/codex");
    }

    /// 2026-10-27:既有 provider 的切片**不受** ChatGPT flavor 影响 ——
    /// ResponsesToChat 适配形态照旧(其他 Responses provider 不合成新切片)。
    #[test]
    fn non_chatgpt_presets_keep_existing_slice_adapters() {
        let provider = model_library::ModelProvider {
            id: "p_deepseek1".to_string(),
            name: "DeepSeek".to_string(),
            preset_id: Some("deepseek".to_string()),
            chat: None,
            anthropic: None,
            openai: Some(model_library::ProviderEndpointV2 {
                base_url: "https://api.deepseek.com/v1".to_string(),
                wire: "chat".to_string(),
                enabled: true,
            }),
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![model_library::ProviderModel {
                id: "deepseek-v4-flash".to_string(),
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
                thinking_efforts: Vec::new(),
                thinking_default: None,
                effective_thinking: None,
                effective_thinking_efforts: Vec::new(),
            }],
            extra_headers: Default::default(),
            models_fetched_at: None,
            models_fetch_error: None,
        };
        let rows = expand_catalog_rows(std::slice::from_ref(&provider));
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.upstream_flavor, None);
        let chat = row.slices.get(&Protocol::OpenAiChat).expect("Chat 切片");
        assert_eq!(chat.adapter, None, "普通 provider 的 Chat 切片是原生");
        let responses = row
            .slices
            .get(&Protocol::OpenAiResponses)
            .expect("合成的 Responses 切片");
        assert_eq!(
            responses.adapter,
            Some(AdapterKind::ResponsesToChat),
            "普通 provider 的合成 Responses 切片照旧走 Responses→Chat"
        );
    }

    #[test]
    fn chatgpt_sol_is_routable_only_after_an_explicit_edit_of_the_existing_subscription() {
        use model_library::{Binding, LibraryOp, ModelProviderEdit};
        let home = tempfile::tempdir().unwrap();
        let store = home.path().join("model-library.json");
        let legacy = home.path().join("agent-providers.json");
        let original = chatgpt_provider_fixture("p_abcd1234");
        let old =
            serde_json::to_vec(&serde_json::json!({"version": 2, "providers": [original.clone()]}))
                .unwrap();
        std::fs::write(&store, &old).unwrap();
        let baseline = model_library::read_editor_snapshot(&store, &original.id).unwrap();
        assert_eq!(baseline.revision, "legacy-v2");
        assert_eq!(
            baseline
                .provider
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["gpt-6-astra"]
        );
        assert_eq!(std::fs::read(&store).unwrap(), old);
        let catalog = kaya_core::catalog::find("openai-chatgpt").unwrap();
        let sol = catalog
            .models
            .iter()
            .find(|model| model.id == "gpt-6.2-sol")
            .unwrap();
        let mut selected = original.models[0].clone();
        selected.id = sol.id.clone();
        selected.thinking = sol.thinking;
        selected.context_window = sol.context_window;
        let mut provider = baseline.provider;
        provider.models.push(selected);
        let mut keys = FakeKeys(StdHashMap::new());
        model_library::run_library_op(
            &store,
            &legacy,
            home.path(),
            LibraryOp::Upsert {
                provider: Box::new(provider),
                api_key: None,
                clear_api_key: false,
                edit: ModelProviderEdit::Update {
                    expected_revision: baseline.revision,
                    restore_model_ids: vec![],
                },
            },
            &mut keys,
            &agent_model_sync::GatewaySyncMode::Disabled,
        )
        .result
        .unwrap();
        let fresh = model_library::read_providers(&store).unwrap();
        assert_eq!(fresh[0].models.len(), 2);
        let binding = Binding {
            provider_id: original.id.clone(),
            model_id: Some(sol.id.clone()),
            via_gateway: Some(true),
            kaya_managed: None,
            only_bound_model: false,
            global_takeover: false,
            legacy: false,
        };
        let bindings = ["codex", "kimi-code"]
            .into_iter()
            .map(|agent| (agent.into(), binding.clone()))
            .collect();
        let credentials = [(
            original.id.clone(),
            Ok(model_library::OAuthCredential {
                token: "sub-token".into(),
                account_id: Some("acct-sol".into()),
            }),
        )]
        .into_iter()
        .collect();
        let (snap, _) = build_route_snapshot_with(
            home.path(),
            &fresh,
            &bindings,
            Some(ScrubLevel::Strict),
            &mut keys,
            &credentials,
        );
        let codex = &snap.routes["codex"];
        let kimi = &snap.routes["kimi-code"];
        assert_eq!(codex.model, "gpt-6.2-sol");
        assert_eq!(codex.base_url, "https://chatgpt.com/backend-api/codex");
        assert_eq!(codex.protocol, Some(Protocol::OpenAiResponses));
        assert_eq!(codex.adapter, None);
        assert_eq!(kimi.adapter, Some(AdapterKind::ChatToResponses));
        assert_eq!(kimi.alias, codex.alias);
        assert_eq!(codex.alias, fresh[0].models[1].slug.as_deref().unwrap());
        let catalog = catalog_row_wire(&snap.catalog[&codex.route_id], None);
        assert!(catalog.credential_ready);
        assert!(catalog.openai_responses);
        assert!(!catalog.responses_compact_passthrough);
        assert!(!catalog.anthropic_count_tokens_passthrough);
        let (without_login, _) = build_route_snapshot_with(
            home.path(),
            &fresh,
            &bindings,
            Some(ScrubLevel::Strict),
            &mut keys,
            &HashMap::new(),
        );
        assert!(!credential_ready_of(
            &without_login.catalog[&codex.route_id].routes
        ));
    }

    /// 2026-10-27(OpenAI ChatGPT 订阅):同步快照里 **ChatGPT 缺账号身份
    /// = 无凭据** —— 目录行**不装配凭据**(Passthrough + 无 bearer),
    /// 凭据就绪判定为 false(该 provider 不进就绪集合 → 全量目录候选
    /// 投影不装配它),并留一条无凭据 note。
    ///
    /// 请求侧另有 core 的硬闸(缺账号身份 → 401 + 零上游)兜底。
    #[test]
    fn chatgpt_missing_account_id_is_treated_as_no_credential() {
        let provider = chatgpt_provider_fixture("p_chatgpt01");
        let mut bearers: HashMap<String, Result<model_library::OAuthCredential, String>> =
            HashMap::new();
        bearers.insert(
            provider.id.clone(),
            Ok(model_library::OAuthCredential {
                token: "sub-token".to_string(),
                account_id: None,
            }),
        );
        let t = tempfile::tempdir().unwrap();
        let mut keys = FakeKeys(StdHashMap::new());
        let (snap, notes) = build_route_snapshot_with(
            t.path(),
            std::slice::from_ref(&provider),
            &std::collections::BTreeMap::new(),
            Some(ScrubLevel::Strict),
            &mut keys,
            &bearers,
        );
        let entry = snap
            .catalog
            .values()
            .find(|e| e.provider_id == provider.id)
            .expect("目录行必须在");
        for (protocol, route) in &entry.routes {
            assert!(
                route.api_key.is_none(),
                "{protocol:?} 切片不得装配 bearer(缺账号身份 = 无凭据)"
            );
            assert_eq!(
                route.auth,
                RouteAuth::Passthrough,
                "{protocol:?} 切片鉴权形态"
            );
            assert!(
                route.account_id.is_none(),
                "{protocol:?} 切片不得带账号身份"
            );
        }
        assert!(
            !credential_ready_of(&entry.routes),
            "缺账号身份的 ChatGPT provider 不得标为凭据就绪"
        );
        assert!(
            notes.oauth_no_credential.contains(&provider.id),
            "必须留一条无凭据 note: {notes:?}"
        );
    }

    /// 2026-10-27:异步路径的 fail-closed 形态(`oauth_account_id_missing`
    /// 哨兵)同样按「无凭据」降级 —— **不得**让一个 provider 的坏凭据
    /// 打掉整次快照装配(那会让所有 agent 失去路由)。
    #[test]
    fn chatgpt_account_id_missing_sentinel_degrades_instead_of_failing() {
        let provider = chatgpt_provider_fixture("p_chatgpt03");
        let mut bearers: HashMap<String, Result<model_library::OAuthCredential, String>> =
            HashMap::new();
        bearers.insert(
            provider.id.clone(),
            Err(kaya_core::oauth::OAUTH_ACCOUNT_ID_MISSING.to_string()),
        );
        let t = tempfile::tempdir().unwrap();
        let mut keys = FakeKeys(StdHashMap::new());
        let (snap, notes) = build_route_snapshot_with(
            t.path(),
            std::slice::from_ref(&provider),
            &std::collections::BTreeMap::new(),
            Some(ScrubLevel::Strict),
            &mut keys,
            &bearers,
        );
        let entry = snap
            .catalog
            .values()
            .find(|e| e.provider_id == provider.id)
            .expect("目录行必须在");
        for (protocol, route) in &entry.routes {
            assert!(route.api_key.is_none(), "{protocol:?} 切片不得装配 bearer");
            assert_eq!(
                route.auth,
                RouteAuth::Passthrough,
                "{protocol:?} 切片鉴权形态"
            );
        }
        assert!(!credential_ready_of(&entry.routes));
        assert!(
            notes.oauth_no_credential.contains(&provider.id),
            "必须留一条无凭据 note: {notes:?}"
        );
    }

    /// 2026-10-27:账号身份齐备时,ChatGPT 路由照旧装配 bearer + 账号
    /// 身份,且凭据就绪为 true(不得被上条误伤)。
    #[test]
    fn chatgpt_with_account_id_is_ready() {
        let provider = chatgpt_provider_fixture("p_chatgpt02");
        let mut bearers: HashMap<String, Result<model_library::OAuthCredential, String>> =
            HashMap::new();
        bearers.insert(
            provider.id.clone(),
            Ok(model_library::OAuthCredential {
                token: "sub-token".to_string(),
                account_id: Some("acct-1".to_string()),
            }),
        );
        let t = tempfile::tempdir().unwrap();
        let mut keys = FakeKeys(StdHashMap::new());
        let (snap, _notes) = build_route_snapshot_with(
            t.path(),
            std::slice::from_ref(&provider),
            &std::collections::BTreeMap::new(),
            Some(ScrubLevel::Strict),
            &mut keys,
            &bearers,
        );
        let entry = snap
            .catalog
            .values()
            .find(|e| e.provider_id == provider.id)
            .expect("目录行必须在");
        let route = &entry.routes[&Protocol::OpenAiResponses];
        assert_eq!(route.api_key.as_deref(), Some("sub-token"));
        assert_eq!(route.account_id.as_deref(), Some("acct-1"));
        assert!(route.oauth_bearer);
        assert!(
            credential_ready_of(&entry.routes),
            "账号身份齐备的 ChatGPT provider 必须标为凭据就绪"
        );
    }

    /// 2026-10-28(复审 Important #1):**非 ChatGPT 的 oauth 路由绝不携带
    /// 账号身份** —— 同步快照路径(keychain / 内存包)与异步解析路径
    /// (`provider_auth::resolved_from_bundle`)必须同口径。
    ///
    /// 触发面:token 包按 provider id 隔离,同一 `p_` id 的条目若换过
    /// `preset_id`(例如从 `openai-chatgpt` 改成 Kimi),旧包里仍带
    /// `account_id` —— 若照带出去,`chatgpt-account-id` 会被当成普通头
    /// 发给**第三方上游**(身份元数据外发)。
    #[test]
    fn non_chatgpt_oauth_route_never_carries_account_id() {
        // Kimi(device flow)provider:目录**没有** ChatGPT 上游形态。
        let provider = oauth_provider_fixture("p_0a1b2c3d");
        assert_eq!(
            model_library::provider_upstream_flavor(&provider),
            None,
            "夹具必须是普通 oauth provider(无 ChatGPT flavor)"
        );
        let mut bearers: HashMap<String, Result<model_library::OAuthCredential, String>> =
            HashMap::new();
        // 包里**碰巧**带着账号身份(同 id 换过 preset 的残留)。
        bearers.insert(
            provider.id.clone(),
            Ok(model_library::OAuthCredential {
                token: "access-token".to_string(),
                account_id: Some("acct-leaked".to_string()),
            }),
        );
        let t = tempfile::tempdir().unwrap();
        let mut keys = FakeKeys(StdHashMap::new());
        let (snap, _notes) = build_route_snapshot_with(
            t.path(),
            std::slice::from_ref(&provider),
            &std::collections::BTreeMap::new(),
            Some(ScrubLevel::Strict),
            &mut keys,
            &bearers,
        );
        let entry = snap
            .catalog
            .values()
            .find(|e| e.provider_id == provider.id)
            .expect("目录行必须在");
        assert!(!entry.routes.is_empty(), "Kimi provider 必须有切片");
        for (protocol, route) in &entry.routes {
            assert_eq!(
                route.api_key.as_deref(),
                Some("access-token"),
                "{protocol:?} 切片仍应带 bearer(只摘身份头)"
            );
            assert!(
                route.account_id.is_none(),
                "{protocol:?} 切片不得携带账号身份(非 ChatGPT provider)"
            );
        }
    }

    /// §18.2 + Task 9:全量目录按 **provider × 启用模型 × 协议族切片**
    /// 展开(目录 key = `<provider_id>:<model_id>`;行携带 provider_id /
    /// model_id / slug / legacy_entry_id);chat-only provider 经 chat 回退
    /// 进 openai 族;两族切片共享同一把 provider 级 keychain key(同
    /// provider 三模型只读一次);路由的 EntryRoute.model = 模型 id。
    #[test]
    fn build_snapshot_projects_full_catalog_with_family_slices() {
        let t = tempfile::tempdir().unwrap();
        let library = r#"{
            "version": 2,
            "providers": [
                { "id": "p_aaaa0001", "name": "双端点",
                  "openai": { "base_url": "https://api.deepseek.com/v1" },
                  "anthropic": { "base_url": "https://api.anthropic.com" },
                  "models": [ { "id": "deepseek-v4-flash" } ] },
                { "id": "p_bbbb0002", "name": "仅 chat",
                  "chat": { "base_url": "https://chat.example.com/v1", "thinking": "auto" },
                  "models": [ { "id": "chat-model" } ] },
                { "id": "p_cccc0003", "name": "仅 anthropic",
                  "anthropic": { "base_url": "https://api2.anthropic.com" },
                  "models": [ { "id": "claude-haiku-4-5" } ] }
            ],
            "bindings": { "kimi-code": { "provider_id": "p_aaaa0001", "model_id": "deepseek-v4-flash", "via_gateway": true } }
        }"#;
        let store_path = write_library(t.path(), library);
        let mut cfg = GatewayConfig::default();
        config::ensure_placeholder_token(&mut cfg, "kimi-code");
        config::save_config(t.path(), &cfg).unwrap();
        let mut keys = CountingKeys::new(StdHashMap::from([
            (
                model_library::api_key_name("p_aaaa0001"),
                "sk-a".to_string(),
            ),
            (
                model_library::api_key_name("p_bbbb0002"),
                "sk-b".to_string(),
            ),
            (
                model_library::api_key_name("p_cccc0003"),
                "sk-c".to_string(),
            ),
        ]));
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert_eq!(notes, SnapshotNotes::default(), "{notes:?}");
        // 全量投影:三 provider 各一行,display_name = provider 名 (模型 id)。
        assert_eq!(snap.catalog.len(), 3, "{:?}", snap.catalog.keys());
        let a = snap.catalog.get("p_aaaa0001:deepseek-v4-flash").unwrap();
        assert_eq!(a.provider_id, "p_aaaa0001");
        assert_eq!(a.model_id, "deepseek-v4-flash");
        assert_eq!(a.provider_name, "双端点");
        assert_eq!(a.display_name, "双端点 (deepseek-v4-flash)");
        // 双端点:两族切片都在,model 同为模型 id,key 是同一把。
        let a_anth = a.routes.get(&Protocol::Anthropic).unwrap();
        assert_eq!(a_anth.base_url, "https://api.anthropic.com");
        assert_eq!(a_anth.model, "deepseek-v4-flash");
        assert_eq!(a_anth.protocol, Some(Protocol::Anthropic));
        assert_eq!(a_anth.api_key.as_deref(), Some("sk-a"));
        assert_eq!(a_anth.route_id, "p_aaaa0001:deepseek-v4-flash");
        let a_open = a.routes.get(&Protocol::OpenAiChat).unwrap();
        assert_eq!(a_open.base_url, "https://api.deepseek.com/v1");
        assert_eq!(a_open.model, "deepseek-v4-flash");
        assert_eq!(a_open.protocol, Some(Protocol::OpenAiChat));
        assert_eq!(a_open.api_key.as_deref(), Some("sk-a"));
        assert_eq!(a_open.route_id, "p_aaaa0001:deepseek-v4-flash");
        // 仅 chat provider:经 chat 回退进 Chat 切片(Task 4 起另合成一条
        // Responses 适配切片,base_url 复用 chat 端点),无 anthropic 切片
        // (chat 回退不回退到 anthropic)。
        let b = snap.catalog.get("p_bbbb0002:chat-model").unwrap();
        assert_eq!(b.provider_name, "仅 chat");
        assert!(!b.routes.contains_key(&Protocol::Anthropic));
        let b_open = b.routes.get(&Protocol::OpenAiChat).unwrap();
        assert_eq!(b_open.base_url, "https://chat.example.com/v1");
        assert_eq!(b_open.model, "chat-model");
        assert_eq!(b_open.protocol, Some(Protocol::OpenAiChat));
        assert_eq!(b_open.api_key.as_deref(), Some("sk-b"));
        let b_synth = b.routes.get(&Protocol::OpenAiResponses).unwrap();
        assert_eq!(b_synth.base_url, "https://chat.example.com/v1");
        assert_eq!(b_synth.adapter, Some(AdapterKind::ResponsesToChat));
        // 仅 anthropic provider:只有 anthropic 切片。
        let c = snap.catalog.get("p_cccc0003:claude-haiku-4-5").unwrap();
        assert!(!c.routes.contains_key(&Protocol::OpenAiChat));
        assert_eq!(
            c.routes
                .get(&Protocol::Anthropic)
                .unwrap()
                .api_key
                .as_deref(),
            Some("sk-c")
        );
        // 路由投影:绑定 (provider, model),key 来自同一份预读。
        let kimi = snap.routes.get("kimi-code").unwrap();
        assert_eq!(kimi.route_id, "p_aaaa0001:deepseek-v4-flash");
        assert_eq!(kimi.api_key.as_deref(), Some("sk-a"));
        // Task 9 brief 测试 5:每 provider 恰好一次 keychain 读。
        assert_eq!(keys.gets(&model_library::api_key_name("p_aaaa0001")), 1);
        assert_eq!(keys.gets(&model_library::api_key_name("p_bbbb0002")), 1);
        assert_eq!(keys.gets(&model_library::api_key_name("p_cccc0003")), 1);
    }

    /// Task 9 brief 测试 1/2:快照展开数 = Σ 各 provider 启用模型(按族
    /// 切片;停用模型不出行、protocols 不覆盖的族不出切片);别名用模型级
    /// slug;via=false 绑定不进路由投影。
    #[test]
    fn build_snapshot_expands_per_model_and_uses_model_slug_alias() {
        let t = tempfile::tempdir().unwrap();
        let library = r#"{
            "version": 2,
            "providers": [
                { "id": "p_aaaa0001", "name": "ds",
                  "openai": { "base_url": "https://api.deepseek.com/v1" },
                  "anthropic": { "base_url": "https://api.anthropic.com" },
                  "models": [
                      { "id": "deepseek-v4-flash", "slug": "deepseek" },
                      { "id": "glm-5-2", "slug": "glm-5-2", "protocols": ["openai"] },
                      { "id": "claude-mirror", "protocols": ["anthropic"] },
                      { "id": "retired", "enabled": false }
                  ] }
            ],
            "bindings": {
                "kimi-code": { "provider_id": "p_aaaa0001", "model_id": "glm-5-2", "via_gateway": true },
                "opencode": { "provider_id": "p_aaaa0001", "model_id": "deepseek-v4-flash", "via_gateway": false }
            }
        }"#;
        let store_path = write_library(t.path(), library);
        let mut cfg = GatewayConfig::default();
        let tok_kimi = config::ensure_placeholder_token(&mut cfg, "kimi-code");
        let tok_open = config::ensure_placeholder_token(&mut cfg, "opencode");
        config::save_config(t.path(), &cfg).unwrap();
        let mut keys = CountingKeys::new(StdHashMap::from([(
            model_library::api_key_name("p_aaaa0001"),
            "sk-a".to_string(),
        )]));
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert_eq!(notes, SnapshotNotes::default(), "{notes:?}");
        // 展开数 = 启用模型数(3;retired 停用不出行),按切片:
        // deepseek 两族 + 合成 Responses / glm-5-2 仅 openai(+ 合成
        // Responses)/ claude-mirror 仅 anthropic(无 Chat → 不合成)。
        assert_eq!(snap.catalog.len(), 3, "{:?}", snap.catalog.keys());
        let both = snap.catalog.get("p_aaaa0001:deepseek-v4-flash").unwrap();
        assert!(
            both.routes.contains_key(&Protocol::Anthropic)
                && both.routes.contains_key(&Protocol::OpenAiChat)
        );
        assert_eq!(both.slug.as_deref(), Some("deepseek"));
        let open_only = snap.catalog.get("p_aaaa0001:glm-5-2").unwrap();
        assert!(!open_only.routes.contains_key(&Protocol::Anthropic));
        assert!(open_only.routes.contains_key(&Protocol::OpenAiChat));
        assert_eq!(
            open_only.routes[&Protocol::OpenAiResponses].adapter,
            Some(AdapterKind::ResponsesToChat)
        );
        let anthro_only = snap.catalog.get("p_aaaa0001:claude-mirror").unwrap();
        assert!(anthro_only.routes.contains_key(&Protocol::Anthropic));
        assert!(!anthro_only.routes.contains_key(&Protocol::OpenAiChat));
        assert!(!anthro_only.routes.contains_key(&Protocol::OpenAiResponses));
        // 别名用模型级 slug:绑定模型的路由 alias = slug;无 slug 回退
        // provider_id(全新 provider 无 legacy_entry_id)。
        let kimi = snap.routes.get("kimi-code").unwrap();
        assert_eq!(kimi.alias, "glm-5-2");
        assert_eq!(kimi.model, "glm-5-2");
        // via=false 绑定不进路由投影,token 也不投影。
        assert!(!snap.routes.contains_key("opencode"));
        assert!(!snap.tokens.contains_key(&tok_open));
        assert_eq!(
            snap.tokens.get(&tok_kimi).map(String::as_str),
            Some("kimi-code")
        );
        // 同 provider 三模型只读一次 keychain。
        assert_eq!(keys.gets(&model_library::api_key_name("p_aaaa0001")), 1);
        // 无 slug 模型的行别名段(slug → legacy → provider_id 链)。
        assert_eq!(anthro_only.alias_segment(), "p_aaaa0001");
        // fix round 1(v1 parity):p_id 回退别名走 provider_id 精确命中
        // 分支 —— 本 fixture 的 provider 有两个 anthropic 服务模型
        // (deepseek 双族 + claude-mirror),同族多命中 fail-closed
        // RejectAmbiguous(与 legacy / slug 同规则;单 model 直接命中与
        // 按族分流见 pipeline 单测)。
        let foreign_bound = EntryRoute {
            protocol: Some(Protocol::Anthropic),
            alias: "unrelated".to_string(),
            ..EntryRoute::default()
        };
        assert!(matches!(
            kaya_core::gateway::pipeline::resolve_alias_route(
                &foreign_bound,
                &snap.catalog,
                br#"{"model":"kaya/p_aaaa0001"}"#,
                Protocol::Anthropic,
            ),
            kaya_core::gateway::pipeline::AliasResolution::RejectAmbiguous
        ));
    }

    #[test]
    fn bound_routes_use_the_same_protocol_slice_as_catalog_routes() {
        let t = tempfile::tempdir().unwrap();
        let library = r#"{
            "version": 2,
            "providers": [{"id":"p_aaaa0001", "name":"split",
                "openai":{"base_url":"https://responses.example/v1", "wire":"responses"},
                "chat":{"base_url":"https://chat.example/v1", "thinking":"auto"},
                "models":[{"id":"m", "slug":"my-model"}]},
                {"id":"p_bbbb0002", "name":"chat only",
                "chat":{"base_url":"https://chat-only.example/v1", "thinking":"auto"},
                "models":[{"id":"m", "slug":"chat-model"}]}],
            "bindings": {
                "kimi-code":{"provider_id":"p_aaaa0001", "model_id":"m", "via_gateway":true},
                "codex":{"provider_id":"p_bbbb0002", "model_id":"m", "via_gateway":true}}
        }"#;
        let store_path = write_library(t.path(), library);
        let mut keys = CountingKeys::new(StdHashMap::from([
            (model_library::api_key_name("p_aaaa0001"), "key-a".into()),
            (model_library::api_key_name("p_bbbb0002"), "key-b".into()),
        ]));
        let (snap, _) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Balanced,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        let kimi = snap.routes.get("kimi-code").unwrap();
        assert_eq!(kimi.protocol, Some(Protocol::OpenAiChat));
        assert_eq!(kimi.base_url, "https://chat.example/v1");
        let codex = snap.routes.get("codex").unwrap();
        assert_eq!(codex.protocol, Some(Protocol::OpenAiResponses));
        assert_eq!(codex.adapter, Some(AdapterKind::ResponsesToChat));
        assert_eq!(codex.base_url, "https://chat-only.example/v1");
    }

    /// 2026-11-21(Responses→Chat 端到端回环):Chat-only 模型(openai
    /// wire=chat,无原生 Responses 声明)经 `run_library_op(Upsert/Bind)`
    /// 建成 codex 默认绑定后,装配 `RouteSnapshot` 启真实 `serve`:
    /// 客户端真实 HTTP `POST /v1/responses` → 网关 ResponsesToChat 适配 →
    /// 上游唯一命中 `POST /v1/chat/completions`。断言:只有一次出站、上游
    /// 收到真实模型 id / messages(无 `input` 字段)、出站无占位 token 与
    /// `kaya/` 别名、客户端拿到 `object=response` / 入站别名 / 文本。
    /// 只用本机回环 + 合成凭据(`ProxyRuntimeTestGuard::direct`、tempdir
    /// 网关 home、关 app_log / audit / usage / privacy)。
    #[tokio::test(flavor = "current_thread")]
    async fn codex_opencode_go_chat_only_binding_round_trips_through_gateway() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let upstream = wiremock::MockServer::start().await;
        let go = kaya_core::catalog::find("opencode-go").unwrap();
        let go_url = url::Url::parse(&go.endpoints.openai.as_ref().unwrap().base_url).unwrap();
        let base = format!("{}{}", upstream.uri(), go_url.path());
        let upstream_path = format!("{}/chat/completions", go_url.path());
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(upstream_path.clone()))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "chat_1",
                    "object": "chat.completion",
                    "created": 1,
                    "model": "deepseek-chat",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "pong via chat"},
                        "finish_reason": "stop",
                    }],
                    "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5},
                })),
            )
            .expect(1)
            .mount(&upstream)
            .await;

        // —— 真实绑定链:tempdir 库 + run_library_op(Upsert/Bind)+ 合成
        //    KeyStore + 网关 config 占位 token ——
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let store_path = home.join("model-library.json");
        let legacy_path = home.join("agent-providers.json");
        let mut keys = FakeKeys(StdHashMap::new());
        let mode = agent_model_sync::GatewaySyncMode::Disabled;
        // Chat-only provider:openai wire=chat,端点直指 mock 上游。
        let mut provider =
            slice_provider("p_c0de0001", "loop-chat", None, Some((&base, "chat")), None);
        provider.preset_id = Some(go.id.clone());
        provider.models[0].id = "deepseek-chat".to_string();
        provider.models[0].slug = None; // upsert 派生 slug = deepseek-chat
        let out = model_library::run_library_op(
            &store_path,
            &legacy_path,
            &home,
            model_library::LibraryOp::Upsert {
                edit: crate::model_library::ModelProviderEdit::Create,
                provider: Box::new(provider),
                api_key: Some("sk-real".to_string()),
                clear_api_key: false,
            },
            &mut keys,
            &mode,
        );
        let providers = out.result.expect("Upsert 必须成功");
        let provider_id = providers[0].id.clone();
        assert_eq!(
            providers[0].models[0].slug.as_deref(),
            Some("deepseek-chat")
        );
        // 合成 KeyStore 持有真实 key(装配路由时由壳层注入,不落任何配置)。
        keys.0.insert(
            model_library::api_key_name(&provider_id),
            "sk-real".to_string(),
        );
        let out = model_library::run_library_op(
            &store_path,
            &legacy_path,
            &home,
            model_library::LibraryOp::Bind {
                agent_id: "codex".to_string(),
                provider_id: provider_id.clone(),
                model_id: "deepseek-chat".to_string(),
            },
            &mut keys,
            &mode,
        );
        out.result.expect("Chat-only 模型绑定 codex 必须成功");

        // 网关 config:codex 占位 token(真实默认绑定的授权面)。
        let mut cfg = GatewayConfig::default();
        let tok = config::ensure_placeholder_token(&mut cfg, "codex");
        config::save_config(&home, &cfg).unwrap();

        // 装配路由快照:codex → Responses 入站经 Chat 上游适配。
        let (snap, _notes) = build_route_snapshot(
            &home,
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        let route = snap
            .routes
            .get("codex")
            .expect("Chat-only 绑定的 codex 必须有路由");
        assert_eq!(route.protocol, Some(Protocol::OpenAiResponses));
        assert_eq!(
            route.adapter,
            Some(AdapterKind::ResponsesToChat),
            "Chat-only 绑定必须走 Responses→Chat 适配切片"
        );
        assert_eq!(route.base_url, base);
        assert_eq!(route.model, "deepseek-chat");

        // 真实 serve(关 app_log / audit / usage / privacy;tempdir 无外溢)。
        let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        st.set_app_log(false);
        st.set_audit(false);
        st.set_usage(false);
        st.set_privacy(false);
        st.swap_snapshot(snap);
        let h = serve(st, 0).await.unwrap();

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .post(format!("http://127.0.0.1:{}/v1/responses", h.port))
            .header("authorization", format!("Bearer {tok}"))
            .json(&serde_json::json!({
                "model": "kaya/deepseek-chat",
                "input": "ping",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["object"], "response");
        assert_eq!(
            body["model"], "kaya/deepseek-chat",
            "响应 model = 入站别名(真实模型 id 不回泄)"
        );
        assert_eq!(body["status"], "completed");
        assert_eq!(body["output"][0]["type"], "message");
        assert_eq!(body["output"][0]["content"][0]["text"], "pong via chat");

        h.stop().await;
        upstream.verify().await;
        let reqs = upstream.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1, "适配转发恰好一次上游命中");
        assert_eq!(reqs[0].url.path(), upstream_path);
        assert!(reqs[0]
            .headers
            .get("x-opencode-session")
            .is_some_and(|h| !h.is_empty()));
        assert_eq!(
            reqs[0].headers.get("authorization").unwrap(),
            "Bearer sk-real",
            "出站用真实 key,占位 token 绝不出网关"
        );
        let up: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(up["model"], "deepseek-chat", "别名已重写为上游模型 id");
        assert_eq!(up["messages"][0]["role"], "user");
        assert_eq!(up["messages"][0]["content"], "ping");
        assert!(
            up.get("input").is_none(),
            "Responses 字段不得残留在上游: {up}"
        );
        let upstream_body = String::from_utf8_lossy(&reqs[0].body);
        assert!(
            !upstream_body.contains("kaya/") && !upstream_body.contains(&tok),
            "占位 token / 别名绝不出站: {upstream_body}"
        );
    }

    // ── Task 4(2026-10-19):协议切片展开 + 目录行 wire 投影 ──────────────

    /// Task 4 fixture:三个端点(anthropic / openai(base_url, wire)/ chat)
    /// 各按需给;单模型 `m1` 默认启用、protocols 缺省(覆盖全部协议)、
    /// slug = "m1"。只服务「切片怎么展开」的断言,不含凭据 / 绑定。
    fn slice_provider(
        id: &str,
        name: &str,
        anthropic: Option<&str>,
        openai: Option<(&str, &str)>,
        chat: Option<&str>,
    ) -> model_library::ModelProvider {
        model_library::ModelProvider {
            id: id.to_string(),
            name: name.to_string(),
            preset_id: None,
            chat: chat.map(|base_url| model_library::ChatEndpointV2 {
                base_url: base_url.to_string(),
                reasoning_model: None,
                thinking: "auto".to_string(),
                max_context_messages: None,
                enabled: true,
            }),
            anthropic: anthropic.map(|base_url| model_library::ProviderEndpointV2 {
                base_url: base_url.to_string(),
                wire: "chat".to_string(),
                enabled: true,
            }),
            openai: openai.map(|(base_url, wire)| model_library::ProviderEndpointV2 {
                base_url: base_url.to_string(),
                wire: wire.to_string(),
                enabled: true,
            }),
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![model_library::ProviderModel {
                id: "m1".to_string(),
                vision: None,
                enabled: true,
                responses_via_chat: false,
                source: "manual".to_string(),
                protocols: Vec::new(),
                slug: Some("m1".to_string()),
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

    /// Task 4 fixture:直给 providers 的装配入口(tempdir home;无绑定 / 无
    /// key —— 切片形状与 wire 投影不依赖凭据)。
    fn snapshot_with_providers(
        providers: &[model_library::ModelProvider],
    ) -> (RouteSnapshot, SnapshotNotes) {
        let t = tempfile::tempdir().unwrap();
        let mut keys = FakeKeys(StdHashMap::new());
        build_route_snapshot_with(
            t.path(),
            providers,
            &std::collections::BTreeMap::new(),
            Some(ScrubLevel::Strict),
            &mut keys,
            &HashMap::new(),
        )
    }

    /// Task 4 brief:chat 端点(无 openai)只出 Chat 切片 + **合成**
    /// Responses 切片(adapter = ResponsesToChat,复用 chat 端点的
    /// base_url / 鉴权形态);原生 responses 端点的 Responses 切片
    /// adapter = None。
    #[test]
    fn build_snapshot_splits_chat_and_responses_and_adds_adapter_for_chat_only() {
        let providers = vec![
            slice_provider(
                "p_aaaa0001",
                "chat-only",
                None,
                None,
                Some("https://chat.example.com/v1"),
            ),
            slice_provider(
                "p_aaaa0002",
                "responses",
                None,
                Some(("https://o.example.com/v1", "responses")),
                None,
            ),
        ];
        let (snap, notes) = snapshot_with_providers(&providers);
        assert_eq!(notes, SnapshotNotes::default(), "{notes:?}");
        let chat_only = snap
            .catalog
            .values()
            .find(|e| e.provider_id == "p_aaaa0001")
            .unwrap();
        assert!(chat_only.routes.contains_key(&Protocol::OpenAiChat));
        assert_eq!(chat_only.routes[&Protocol::OpenAiChat].adapter, None);
        let synthesized = &chat_only.routes[&Protocol::OpenAiResponses];
        assert_eq!(synthesized.adapter, Some(AdapterKind::ResponsesToChat));
        // 合成切片复用 Chat 端点与凭据形态(无 key → Passthrough)。
        assert_eq!(synthesized.base_url, "https://chat.example.com/v1");
        assert_eq!(synthesized.protocol, Some(Protocol::OpenAiResponses));
        assert!(!synthesized.oauth_bearer);
        assert!(synthesized.api_key.is_none());
        // 原生 responses:adapter 恒 None(不做二次合成)。
        let native = snap
            .catalog
            .values()
            .find(|e| e.provider_id == "p_aaaa0002")
            .unwrap();
        assert_eq!(native.routes[&Protocol::OpenAiResponses].adapter, None);
        assert_eq!(
            native.routes[&Protocol::OpenAiResponses].base_url,
            "https://o.example.com/v1"
        );
        assert!(!native.routes.contains_key(&Protocol::OpenAiChat));
    }

    /// Task 4:openai wire=both → 原生 Chat + 原生 Responses 两切片(适配
    /// 切片不参与);chat 端点作为回退**不得覆盖** openai 已覆盖的 Chat。
    #[test]
    fn build_snapshot_openai_both_emits_native_chat_and_responses() {
        let providers = vec![slice_provider(
            "p_aaaa0003",
            "both",
            None,
            Some(("https://o.example.com/v1", "both")),
            Some("https://chat.example.com/v1"),
        )];
        let (snap, _notes) = snapshot_with_providers(&providers);
        let row = snap.catalog.get("p_aaaa0003:m1").unwrap();
        assert_eq!(row.routes.len(), 2, "{:?}", row.routes.keys());
        let chat = &row.routes[&Protocol::OpenAiChat];
        assert_eq!(
            chat.base_url, "https://o.example.com/v1",
            "openai 覆盖 Chat,chat 端点不回退"
        );
        assert_eq!(chat.adapter, None);
        let responses = &row.routes[&Protocol::OpenAiResponses];
        assert_eq!(responses.base_url, "https://o.example.com/v1");
        assert_eq!(responses.adapter, None);
    }

    /// 2026-10-21 review 修复(批次一 Important-1):装配期 overlay 回填 ——
    /// **存量** provider(批次一发布前已配置的 OpenCodeGo,`preset_id` 命中
    /// 编译期目录、自身 extra_headers 为空)的路由快照必须带上 overlay 的
    /// `x-opencode-session` 预填;自有值恒胜;无 preset_id 的 provider 不
    /// 受影响(回填只进内存快照,不回写库)。
    #[test]
    fn build_snapshot_backfills_overlay_extra_headers_for_existing_providers() {
        // 存量 OpenCodeGo:库文件里没有任何 extra_headers。
        let mut existing = slice_provider(
            "p_aaaa0005",
            "OpenCodeGo 存量",
            None,
            Some(("https://opencode.ai/inference/go/v1", "chat")),
            None,
        );
        existing.preset_id = Some("opencode-go".to_string());
        // 用户改过同键 + 加了自有键:自有值恒胜、自有键保留。
        let mut edited = existing.clone();
        edited.id = "p_aaaa0006".to_string();
        edited.name = "OpenCodeGo 用户编辑".to_string();
        edited.extra_headers = std::collections::BTreeMap::from([
            ("x-opencode-session".to_string(), "user-fixed".to_string()),
            ("x-custom".to_string(), "mine".to_string()),
        ]);
        // 无 preset_id:不回填。
        let plain = slice_provider(
            "p_aaaa0007",
            "无 preset",
            None,
            Some(("https://o.example.com/v1", "chat")),
            None,
        );
        let (snap, _notes) = snapshot_with_providers(&[existing, edited, plain]);
        let headers_of = |id: &str| -> &[(String, String)] {
            &snap
                .catalog
                .values()
                .find(|e| e.provider_id == id)
                .unwrap()
                .routes[&Protocol::OpenAiChat]
                .extra_headers
        };
        assert_eq!(
            headers_of("p_aaaa0005"),
            &[(
                "x-opencode-session".to_string(),
                "$KAYA_SESSION_FINGERPRINT".to_string()
            )],
            "存量 provider 回填 overlay 头(哨兵字面量原样,请求期求值)"
        );
        assert_eq!(
            headers_of("p_aaaa0006"),
            &[
                ("x-custom".to_string(), "mine".to_string()),
                ("x-opencode-session".to_string(), "user-fixed".to_string()),
            ],
            "自有值恒胜 + 自有键保留(BTreeMap 序)"
        );
        assert!(headers_of("p_aaaa0007").is_empty(), "无 preset_id 不回填");
    }

    /// Task 4:原生 Responses 永远优先于适配切片 —— openai wire=responses
    /// 且带 chat 端点(chat 端点补 Chat 回退)时,Responses 保持原生
    /// (adapter = None),不再因「有 Chat 无原生 Responses」合成一条。
    #[test]
    fn build_snapshot_native_responses_wins_over_synthesized_adapter() {
        let providers = vec![slice_provider(
            "p_aaaa0004",
            "mixed",
            None,
            Some(("https://o.example.com/v1", "responses")),
            Some("https://chat.example.com/v1"),
        )];
        let (snap, _notes) = snapshot_with_providers(&providers);
        let row = snap.catalog.get("p_aaaa0004:m1").unwrap();
        assert_eq!(row.routes.len(), 2, "{:?}", row.routes.keys());
        assert_eq!(
            row.routes[&Protocol::OpenAiChat].base_url,
            "https://chat.example.com/v1"
        );
        assert_eq!(row.routes[&Protocol::OpenAiChat].adapter, None);
        let responses = &row.routes[&Protocol::OpenAiResponses];
        assert_eq!(responses.base_url, "https://o.example.com/v1");
        assert_eq!(responses.adapter, None);
    }

    // —— 2026-11-21 Responses→Chat:模型级偏好(responses_via_chat)的
    //    网关路由装配(单一事实源 `agent_model_sync::gateway_protocol_slice`)——

    /// openai wire=responses + 独立 chat 端点:只有显式
    /// `responses_via_chat=true` 的模型行把入站 Responses 改向 Chat URL
    /// (ResponsesToChat);兄弟行(无键)原生 Responses 不变。
    #[test]
    fn responses_via_chat_routes_only_flagged_model_through_chat_url() {
        let mut flagged = slice_provider(
            "p_aaaa0008",
            "mixed-flag",
            None,
            Some(("https://o.example.com/v1", "responses")),
            Some("https://chat.example.com/v1"),
        );
        // 兄弟行:同 provider 第二个模型,不带偏好键。
        let mut sibling_model = flagged.models[0].clone();
        sibling_model.id = "m2".to_string();
        sibling_model.slug = Some("m2".to_string());
        flagged.models.push(sibling_model);
        // 指定行置偏好键(JSON 构造,不经 struct 字段路径)。
        let mut value = serde_json::to_value(&flagged.models[0]).unwrap();
        value["responses_via_chat"] = serde_json::json!(true);
        flagged.models[0] = serde_json::from_value(value).unwrap();

        let (snap, _notes) = snapshot_with_providers(&[flagged]);
        let row1 = snap.catalog.get("p_aaaa0008:m1").unwrap();
        let resp = &row1.routes[&Protocol::OpenAiResponses];
        assert_eq!(
            resp.base_url, "https://chat.example.com/v1",
            "指定行的入站 Responses 必须走 Chat URL"
        );
        assert_eq!(resp.adapter, Some(AdapterKind::ResponsesToChat));
        assert_eq!(
            row1.routes[&Protocol::OpenAiChat].base_url,
            "https://chat.example.com/v1"
        );
        // 兄弟行:原生 Responses 不变。
        let row2 = snap.catalog.get("p_aaaa0008:m2").unwrap();
        let native = &row2.routes[&Protocol::OpenAiResponses];
        assert_eq!(native.base_url, "https://o.example.com/v1");
        assert_eq!(native.adapter, None);
        assert_eq!(
            row2.routes[&Protocol::OpenAiChat].base_url,
            "https://chat.example.com/v1"
        );
    }

    /// wire=both + 显式 true:Chat 路径仍用 OpenAI URL(openai 覆盖 Chat
    /// 的优先级不受偏好影响);显式 true 时 Responses 经 OpenAI URL 适配。
    /// 未标记行:两协议都原生(既有行为保留)。
    #[test]
    fn responses_via_chat_with_openai_both_keeps_openai_chat_url() {
        let mut flagged = slice_provider(
            "p_aaaa0009",
            "both-flag",
            None,
            Some(("https://o.example.com/v1", "both")),
            Some("https://chat.example.com/v1"),
        );
        let mut value = serde_json::to_value(&flagged.models[0]).unwrap();
        value["responses_via_chat"] = serde_json::json!(true);
        flagged.models[0] = serde_json::from_value(value).unwrap();
        let (snap, _notes) = snapshot_with_providers(&[flagged]);
        let row = snap.catalog.get("p_aaaa0009:m1").unwrap();
        assert_eq!(
            row.routes[&Protocol::OpenAiChat].base_url,
            "https://o.example.com/v1",
            "openai 覆盖 Chat:Chat 路径必须仍用 OpenAI URL"
        );
        let resp = &row.routes[&Protocol::OpenAiResponses];
        assert_eq!(resp.base_url, "https://o.example.com/v1");
        assert_eq!(resp.adapter, Some(AdapterKind::ResponsesToChat));

        // 对照:未标记行 Responses 原生。
        let plain = slice_provider(
            "p_aaaa000a",
            "both-plain",
            None,
            Some(("https://o.example.com/v1", "both")),
            Some("https://chat.example.com/v1"),
        );
        let (snap2, _) = snapshot_with_providers(&[plain]);
        let row2 = snap2.catalog.get("p_aaaa000a:m1").unwrap();
        assert_eq!(row2.routes[&Protocol::OpenAiResponses].adapter, None);
        assert_eq!(
            row2.routes[&Protocol::OpenAiResponses].base_url,
            "https://o.example.com/v1"
        );
    }

    /// 手改库非法组合(wire=responses + true + 无 chat 端点):该行
    /// **不进目录**(无 Responses 路由,也不得留下原生 Responses 路由
    /// 偷偷回原生)。
    #[test]
    fn responses_via_chat_without_chat_slice_drops_responses_route() {
        let mut flagged = slice_provider(
            "p_aaaa000b",
            "flag-no-chat",
            None,
            Some(("https://o.example.com/v1", "responses")),
            None,
        );
        let mut value = serde_json::to_value(&flagged.models[0]).unwrap();
        value["responses_via_chat"] = serde_json::json!(true);
        flagged.models[0] = serde_json::from_value(value).unwrap();
        let (snap, _notes) = snapshot_with_providers(&[flagged]);
        assert!(
            !snap.catalog.contains_key("p_aaaa000b:m1"),
            "true 但无 Chat 切片:模型不得进目录(不得偷偷回原生)"
        );
    }

    /// ChatGPT 行:偏好键**无效** —— 未规范化 fixture(wire=chat + 手改
    /// true)没有 Responses 路由(绝不标 ResponsesToChat);反向适配
    /// (ChatToResponses / AnthropicToResponses)与规范化后的原生 Responses
    /// 不受影响 —— catalog 行的 adapter 徽标不得被误标。
    #[test]
    fn responses_via_chat_never_marks_chatgpt_rows_as_responses_to_chat() {
        let mut broken = chatgpt_provider_fixture("p_aaaa000c");
        // 未规范化:wire=chat(写盘漏斗外的库形态)+ 手改 true。
        broken.openai.as_mut().unwrap().wire = "chat".to_string();
        let mut value = serde_json::to_value(&broken.models[0]).unwrap();
        value["responses_via_chat"] = serde_json::json!(true);
        broken.models[0] = serde_json::from_value(value).unwrap();
        let (snap, _notes) = snapshot_with_providers(&[broken]);
        let entry = snap
            .catalog
            .values()
            .find(|e| e.provider_id == "p_aaaa000c")
            .unwrap();
        assert!(
            !entry.routes.contains_key(&Protocol::OpenAiResponses),
            "ChatGPT 未规范化 fixture 不得有 Responses 路由(不得误标适配)"
        );
        assert_eq!(
            entry.routes[&Protocol::OpenAiChat].adapter,
            Some(AdapterKind::ChatToResponses)
        );
        assert_eq!(
            entry.routes[&Protocol::Anthropic].adapter,
            Some(AdapterKind::AnthropicToResponses)
        );

        // 规范化形态(wire=responses)+ 手改 true:Responses 恒原生。
        let mut normalized = chatgpt_provider_fixture("p_aaaa000d");
        let mut value = serde_json::to_value(&normalized.models[0]).unwrap();
        value["responses_via_chat"] = serde_json::json!(true);
        normalized.models[0] = serde_json::from_value(value).unwrap();
        let (snap2, _notes2) = snapshot_with_providers(&[normalized]);
        let entry2 = snap2
            .catalog
            .values()
            .find(|e| e.provider_id == "p_aaaa000d")
            .unwrap();
        let native = &entry2.routes[&Protocol::OpenAiResponses];
        assert_eq!(native.base_url, "https://chatgpt.com/backend-api/codex");
        assert_eq!(native.adapter, None, "ChatGPT 的 Responses 恒原生");
        assert_eq!(
            entry2.routes[&Protocol::OpenAiChat].adapter,
            Some(AdapterKind::ChatToResponses)
        );
    }

    /// Task 4:目录行 wire 投影 —— 协议布尔由 `routes` 派生(anthropic /
    /// openai 兼容字段 + openai_chat / openai_responses 精确字段),适配形态
    /// 投影成 `"responses_to_chat"` 字符串;`enabled` / context / vision /
    /// source 来自库侧元数据;`credential_ready` 由装配期凭据材料判定
    /// (本地端点免 key)。
    #[test]
    fn catalog_row_wire_projects_slices_metadata_and_credential_ready() {
        let entry = CatalogEntry {
            provider_id: "p_aaaa0001".to_string(),
            model_id: "deepseek-v4".to_string(),
            provider_name: "Deepseek".to_string(),
            display_name: "Deepseek (deepseek-v4)".to_string(),
            slug: Some("deepseek".to_string()),
            legacy_entry_id: None,
            routes: std::collections::BTreeMap::from([
                (
                    Protocol::OpenAiChat,
                    EntryRoute {
                        base_url: "https://o.example.com/v1".to_string(),
                        api_key: Some("sk-real".to_string()),
                        auth: RouteAuth::Bearer,
                        ..EntryRoute::default()
                    },
                ),
                (
                    Protocol::OpenAiResponses,
                    EntryRoute {
                        base_url: "https://o.example.com/v1".to_string(),
                        api_key: Some("sk-real".to_string()),
                        auth: RouteAuth::Bearer,
                        adapter: Some(AdapterKind::ResponsesToChat),
                        ..EntryRoute::default()
                    },
                ),
            ]),
        };
        let meta = CatalogRowMeta {
            enabled: true,
            context_window: Some(128_000),
            max_output_tokens: Some(8_192),
            vision: true,
            thinking: true,
            source: "auto".to_string(),
        };
        let row = catalog_row_wire(&entry, Some(&meta));
        assert_eq!(row.provider_id, "p_aaaa0001");
        assert_eq!(row.model_id, "deepseek-v4");
        assert_eq!(row.alias, "kaya/deepseek");
        assert!(!row.anthropic);
        assert!(row.openai);
        assert!(row.openai_chat && row.openai_responses);
        assert_eq!(row.adapter.as_deref(), Some("responses_to_chat"));
        assert_eq!(row.context_window, Some(128_000));
        assert_eq!(row.max_output_tokens, Some(8_192));
        assert!(row.vision);
        assert_eq!(row.source, "auto");
        assert!(row.enabled);
        assert!(row.credential_ready, "有凭据材料 → 就绪");
        // wire 形状:snake_case,零 key / 零端点值。
        let v = serde_json::to_value(&row).unwrap();
        assert_eq!(v["openai_chat"], true);
        assert_eq!(v["openai_responses"], true);
        assert_eq!(v["adapter"], "responses_to_chat");
        assert_eq!(v["credential_ready"], true);
        assert!(v.get("api_key").is_none() && v.get("base_url").is_none());

        // 库侧元数据缺席(库读失败 / 行已删):中性缺省 —— 行能进目录
        // 说明装配时模型启用且有可解析切片,source 与库缺省同口径。
        let bare = catalog_row_wire(&entry, None);
        assert!(bare.enabled);
        assert_eq!(bare.source, "manual");
        assert!(!bare.vision);
        assert!(bare.context_window.is_none());

        // 无凭据的**远端**端点 → 未就绪;本地端点(Ollama 等)免 key → 就绪。
        let remote_keyless = CatalogEntry {
            routes: std::collections::BTreeMap::from([(
                Protocol::OpenAiChat,
                EntryRoute {
                    base_url: "https://api.example.com/v1".to_string(),
                    ..EntryRoute::default()
                },
            )]),
            ..entry.clone()
        };
        assert!(!catalog_row_wire(&remote_keyless, None).credential_ready);
        let local_keyless = CatalogEntry {
            routes: std::collections::BTreeMap::from([(
                Protocol::OpenAiChat,
                EntryRoute {
                    base_url: "http://127.0.0.1:11434/v1".to_string(),
                    ..EntryRoute::default()
                },
            )]),
            ..entry
        };
        assert!(catalog_row_wire(&local_keyless, None).credential_ready);

        // anthropic 切片:兼容布尔与精确布尔都由 routes 派生,适配串为 null。
        let anthropic_only = CatalogEntry {
            routes: std::collections::BTreeMap::from([(
                Protocol::Anthropic,
                EntryRoute {
                    base_url: "https://api.anthropic.com".to_string(),
                    ..EntryRoute::default()
                },
            )]),
            ..local_keyless
        };
        let row = catalog_row_wire(&anthropic_only, None);
        assert!(row.anthropic);
        assert!(row.anthropic_count_tokens_passthrough);
        assert!(!row.openai && !row.openai_chat && !row.openai_responses);
        assert!(row.adapter.is_none());
    }

    /// Task 4:`gateway_get_status` 的目录行带新字段(经库侧元数据 join)——
    /// 状态投影读的是「快照路由真相 + 库元数据」,两边同 key
    /// (`<provider_id>:<model_id>`)。
    #[tokio::test]
    async fn gateway_status_catalog_rows_expose_slices_metadata_and_adapter() {
        let t = tempfile::tempdir().unwrap();
        let library = r#"{
            "version": 2,
            "providers": [
                { "id": "p_aaaa0001", "name": "仅 chat",
                  "chat": { "base_url": "https://chat.example.com/v1", "thinking": "auto" },
                  "models": [
                      { "id": "metered", "slug": "metered", "context_window": 128000,
                        "max_output_tokens": 8192, "vision": "on", "source": "auto" }
                  ] }
            ]
        }"#;
        let store_path = write_library(t.path(), library);
        config::save_config(
            t.path(),
            &GatewayConfig {
                enabled: true,
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");
        let mut keys = FakeKeys(StdHashMap::from([(
            model_library::api_key_name("p_aaaa0001"),
            "sk-real".to_string(),
        )]));
        let (snap, _) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert!(state.swap_if_current(state.begin_push(), snap));

        let cfg = claim_for_enable(&state).unwrap().expect("must claim");
        finish_fixture_enable(&state, cfg).await.unwrap();
        let st = status_of(&state);
        assert_eq!(st.catalog.len(), 1, "{:?}", st.catalog);
        let row = &st.catalog[0];
        assert_eq!(row.provider_id, "p_aaaa0001");
        assert_eq!(row.model_id, "metered");
        assert_eq!(row.provider_name, "仅 chat");
        assert_eq!(row.display_name, "仅 chat (metered)");
        assert_eq!(row.alias, "kaya/metered");
        assert!(row.openai_chat && row.openai_responses && row.openai);
        assert!(!row.anthropic);
        assert_eq!(row.adapter.as_deref(), Some("responses_to_chat"));
        assert!(!row.responses_compact_passthrough);
        assert!(row.enabled && row.credential_ready);
        assert_eq!(row.context_window, Some(128_000));
        assert_eq!(row.max_output_tokens, Some(8_192));
        assert!(row.vision);
        assert_eq!(row.source, "auto");
        disable_listener(&state).await.unwrap();
    }

    /// §18.2 key 失败分级口径(Task 9 起粒度 = provider):纯目录
    /// provider 的 keychain 读失败 → 该 provider 的行不进目录(记入降级
    /// 清单,事件 id 为 provider_id),不拖垮全量投影;路由源
    /// (via_gateway 绑定)provider key 失败 → 整次 Err(现状严格语义保持)。
    #[test]
    fn build_snapshot_catalog_key_failure_degrades_but_routed_key_failure_fails() {
        let library = r#"{
            "version": 2,
            "providers": [
                { "id": "p_aaaa0001", "name": "绑定 provider",
                  "openai": { "base_url": "https://a.example.com/v1" },
                  "models": [ { "id": "ma" } ] },
                { "id": "p_bbbb0002", "name": "纯目录 provider",
                  "openai": { "base_url": "https://b.example.com/v1" },
                  "models": [ { "id": "mb" }, { "id": "mb-2" } ] }
            ],
            "bindings": { "kimi-code": { "provider_id": "p_aaaa0001", "model_id": "ma", "via_gateway": true } }
        }"#;
        // 第一幕:纯目录 provider p_bbbb0002 的 key 读失败 → 整组降级
        // (两个模型行都不进目录,降级清单只记一次 provider_id)。
        let t = tempfile::tempdir().unwrap();
        let store_path = write_library(t.path(), library);
        let mut cfg = GatewayConfig::default();
        config::ensure_placeholder_token(&mut cfg, "kimi-code");
        config::save_config(t.path(), &cfg).unwrap();
        let mut keys = FailingKeys {
            ok: StdHashMap::from([(
                model_library::api_key_name("p_aaaa0001"),
                "sk-a".to_string(),
            )]),
            failing: std::collections::HashSet::from([model_library::api_key_name("p_bbbb0002")]),
        };
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert_eq!(notes.catalog_key_skipped, vec!["p_bbbb0002".to_string()]);
        assert!(snap.catalog.contains_key("p_aaaa0001:ma"));
        assert!(
            !snap.catalog.contains_key("p_bbbb0002:mb")
                && !snap.catalog.contains_key("p_bbbb0002:mb-2"),
            "key 读失败的纯目录 provider 的行不进目录"
        );
        // 路由照常(绑定 provider key 读取成功)。
        assert_eq!(
            snap.routes.get("kimi-code").unwrap().api_key.as_deref(),
            Some("sk-a")
        );
        // 第二幕:路由源 p_aaaa0001 的 key 读失败 → 整次 Err(严格语义)。
        let t2 = tempfile::tempdir().unwrap();
        let store_path2 = write_library(t2.path(), library);
        config::save_config(t2.path(), &cfg).unwrap();
        let mut keys2 = FailingKeys {
            ok: StdHashMap::new(),
            failing: std::collections::HashSet::from([model_library::api_key_name("p_aaaa0001")]),
        };
        let err = build_route_snapshot(
            t2.path(),
            &store_path2,
            ScrubLevel::Strict,
            &mut keys2,
            &StdHashMap::new(),
        )
        .unwrap_err();
        assert!(err.contains("p_aaaa0001"), "{err}");
    }

    #[test]
    fn live_reload_applies_healthy_routes_despite_a_bound_credential_read_failure() {
        let t = tempfile::tempdir().unwrap();
        let store = write_library(
            t.path(),
            r#"{
              "version": 2,
              "providers": [
                { "id": "p_aaaa0001", "name": "unavailable",
                  "openai": { "base_url": "https://a.example.com/v1" },
                  "models": [ { "id": "ma" } ] },
                { "id": "p_bbbb0002", "name": "healthy",
                  "openai": { "base_url": "https://b.example.com/v1" },
                  "models": [ { "id": "mb" } ] }
              ],
              "bindings": {
                "kimi-code": { "provider_id": "p_aaaa0001", "model_id": "ma", "via_gateway": true },
                "opencode": { "provider_id": "p_bbbb0002", "model_id": "mb", "via_gateway": true }
              }
            }"#,
        );
        let state = test_state(t.path(), "kaya-test");
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        let old = FakeKeys(StdHashMap::from([
            (
                model_library::api_key_name("p_aaaa0001"),
                "old-a".to_string(),
            ),
            (
                model_library::api_key_name("p_bbbb0002"),
                "old-b".to_string(),
            ),
        ]));
        let (before, _) = build_route_snapshot(
            t.path(),
            &store,
            ScrubLevel::Minimal,
            &mut FakeKeys(old.0),
            &StdHashMap::new(),
        )
        .unwrap();
        state.core.swap_snapshot(before);
        let store = model_library::load_library(&store).unwrap();
        let providers = model_library::providers_of(&store).unwrap();
        let bindings = model_library::bindings_detail_of(&store);
        let mut keys = FailingKeys {
            ok: StdHashMap::from([(model_library::api_key_name("p_bbbb0002"), "new-b".into())]),
            failing: [model_library::api_key_name("p_aaaa0001")].into(),
        };

        let (snapshot, notes) = build_route_snapshot_with(
            t.path(),
            &providers,
            &bindings,
            None,
            &mut keys,
            &StdHashMap::new(),
        );
        assert!(state.swap_if_current(state.begin_push(), snapshot));
        let current = state.core.snapshot();
        assert_eq!(notes.catalog_key_skipped, ["p_aaaa0001"]);
        assert!(notes
            .require_bound_credentials()
            .unwrap_err()
            .contains("p_aaaa0001"));
        assert!(!current.catalog.contains_key("p_aaaa0001:ma"));
        assert!(!current.routes.contains_key("kimi-code"));
        assert!(!current.tokens.contains_key(&cfg.tokens["kimi-code"]));
        assert_eq!(current.routes["opencode"].api_key.as_deref(), Some("new-b"));
    }

    /// §18.2:两族端点都解析不出(空壳 provider)→ 模型不进目录;key
    /// 读取本身成功,所以也不进降级清单(降级清单只收 keychain 读失败,
    /// 不收「无端点」)。
    #[test]
    fn build_snapshot_omits_entries_without_any_family_endpoint() {
        let t = tempfile::tempdir().unwrap();
        let library = r#"{
            "version": 2,
            "providers": [
                { "id": "p_eeee0001", "name": "空壳",
                  "openai": { "base_url": "  " },
                  "anthropic": { "base_url": "" },
                  "models": [ { "id": "x" } ] },
                { "id": "p_aaaa0001", "name": "正常",
                  "openai": { "base_url": "https://a.example.com/v1" },
                  "models": [ { "id": "ma" } ] }
            ]
        }"#;
        let store_path = write_library(t.path(), library);
        let mut keys = FakeKeys(StdHashMap::new());
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert_eq!(notes, SnapshotNotes::default(), "{notes:?}");
        assert!(
            !snap.catalog.keys().any(|k| k.starts_with("p_eeee0001:")),
            "空壳 provider 的模型不进目录"
        );
        assert_eq!(snap.catalog.len(), 1);
        assert_eq!(
            snap.catalog.get("p_aaaa0001:ma").unwrap().provider_name,
            "正常"
        );
    }

    /// review R3(Minor-3)回归钉:空壳 provider + keychain 故障 →
    /// **不报降级**(它本来就不会进目录,与它无关的 keychain 噪音不该算在
    /// 它头上),且预读收窄后整次投影照常成功。
    #[test]
    fn build_snapshot_empty_shell_with_failing_keychain_is_not_degraded() {
        let t = tempfile::tempdir().unwrap();
        let library = r#"{
            "version": 2,
            "providers": [
                { "id": "p_eeee0001", "name": "空壳",
                  "openai": { "base_url": "  " },
                  "models": [ { "id": "x" } ] },
                { "id": "p_aaaa0001", "name": "正常",
                  "openai": { "base_url": "https://a.example.com/v1" },
                  "models": [ { "id": "ma" } ] }
            ]
        }"#;
        let store_path = write_library(t.path(), library);
        let mut keys = FailingKeys {
            ok: StdHashMap::from([(
                model_library::api_key_name("p_aaaa0001"),
                "sk-a".to_string(),
            )]),
            failing: std::collections::HashSet::from([model_library::api_key_name("p_eeee0001")]),
        };
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert_eq!(
            notes,
            SnapshotNotes::default(),
            "空壳 provider 不误报降级: {notes:?}"
        );
        assert!(!snap.catalog.keys().any(|k| k.starts_with("p_eeee0001:")));
        assert_eq!(snap.catalog.len(), 1);
    }

    // ── Task 6:OAuth provider 的快照凭据(仅内存;scheme 显式)──────────

    /// oauth provider:anthropic 族也一律 Bearer;api_key provider 逐字不变
    /// (anthropic→XApiKey / openai→Bearer);oauth provider 不读 api_key
    /// keychain;真实 access token 只进内存快照,不落库文件。
    const OAUTH_LIBRARY: &str = r#"{
        "version": 2,
        "providers": [
            { "id": "p_0a1b2c3d", "name": "Kimi", "preset_id": "kimi-code-plan-cn",
              "auth_kind": "oauth",
              "openai": { "base_url": "https://api.kimi.com/coding/v1" },
              "anthropic": { "base_url": "https://api.kimi.com/coding" },
              "models": [ { "id": "kimi-for-coding", "slug": "kimi" } ] },
            { "id": "p_aaaa0001", "name": "ds",
              "openai": { "base_url": "https://api.deepseek.com/v1" },
              "anthropic": { "base_url": "https://api.deepseek.com/anthropic" },
              "models": [ { "id": "deepseek-v4-flash" } ] }
        ],
        "bindings": {
            "kimi-code": { "provider_id": "p_0a1b2c3d", "model_id": "kimi-for-coding", "via_gateway": true },
            "claude-code": { "provider_id": "p_0a1b2c3d", "model_id": "kimi-for-coding", "via_gateway": true },
            "opencode": { "provider_id": "p_aaaa0001", "model_id": "deepseek-v4-flash", "via_gateway": true }
        }
    }"#;

    #[tokio::test(flavor = "current_thread")]
    async fn task9_r1_settings_refresh_post_keeps_the_original_listener() {
        use kaya_core::oauth::{
            device_code::refresh_oauth_token_with_authority, DeviceMeta, OAuthConfig, OAuthFlow,
        };
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let home = tempfile::tempdir().unwrap();
        config::save_config(
            home.path(),
            &GatewayConfig {
                enabled: true,
                app_enabled: Some(true),
                port: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        app.manage(GatewayTauriState::new(
            home.path().into(),
            "com.kaya.test.live-settings-refresh".into(),
        ));
        let state = app.state::<GatewayTauriState>();
        std::fs::write(state.model_library_path(), OAUTH_LIBRARY).unwrap();
        state.start_live_listener_for_test().await.unwrap();
        let (_, saved) = state.update_config(|cfg| cfg.strict_unknown = !cfg.strict_unknown);
        saved.unwrap();

        let fixture = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/token"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token":"fixture-new-at", "refresh_token":"fixture-new-rt", "expires_in":3600
            }))).mount(&fixture).await;
        let config = Arc::new(OAuthConfig {
            flow: OAuthFlow::DeviceCode,
            client_id: "fixture-client".into(),
            token_endpoint: Some(format!("{}/token", fixture.uri())),
            device_authorization_endpoint: None,
            authorization_endpoint: None,
            verification_url: None,
            coming: false,
        });
        let enter = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let singleflight = crate::provider_auth::auth_runtime()
            .refresh_guard("p_0a1b2c3d")
            .await;
        let resolve: Box<SnapshotOAuthResolver> = {
            let (enter, release) = (enter.clone(), release.clone());
            Box::new(move |_, _, _, provider_id, authority| {
                let (enter, release, config) = (enter.clone(), release.clone(), config.clone());
                let provider = provider_id.to_string();
                let work = async move {
                    enter.notify_one();
                    let _attempt = crate::provider_auth::auth_runtime()
                        .refresh_guard(&provider)
                        .await;
                    release.notified().await;
                    let bundle = refresh_oauth_token_with_authority(
                        &config,
                        &DeviceMeta::new("11111111222233334444555555555555".into(), "test".into()),
                        "fixture-old-rt",
                        ProxyScope::Gateway,
                        authority.as_ref().map(|guard| &guard.send),
                    )
                    .await?;
                    Ok(crate::provider_auth::ResolvedBearer {
                        token: bundle.access_token,
                        account_id: None,
                    })
                };
                // 所有借用仅用于上面的本地副本，本次等待独立于快照。
                Box::pin(work)
            })
        };
        let push = state.begin_live_push().unwrap();
        let work = stage_route_snapshot_inner(
            app.handle(),
            push,
            true,
            resolve.as_ref(),
            None,
            Some(Box::new(FakeKeys(StdHashMap::new()))),
        );
        let retire = async {
            enter.notified().await;
            state.stop_live_listener_for_test().await;
            state.start_live_listener_for_test().await.unwrap();
            drop(singleflight);
            release.notify_one();
        };
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(work, retire) })
                .await
                .unwrap();
        assert!(
            result.unwrap().is_none(),
            "old snapshot must stay discarded"
        );
        assert!(
            fixture.received_requests().await.unwrap().is_empty(),
            "retired listener allowed a settings OAuth POST"
        );
        state.stop_live_listener_for_test().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_begin_push_blocks_oauth_post_on_epoch_advance_exit_and_library_mutation() {
        use kaya_core::oauth::{
            device_code::refresh_oauth_token_with_authority, DeviceMeta, OAuthConfig, OAuthFlow,
        };
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let home = tempfile::tempdir().unwrap();
        config::save_config(
            home.path(),
            &GatewayConfig {
                enabled: true,
                app_enabled: Some(true),
                port: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        app.manage(GatewayTauriState::new(
            home.path().into(),
            "com.kaya.test.startup-begin-push-authority".into(),
        ));
        let state = app.state::<GatewayTauriState>();
        std::fs::write(state.model_library_path(), OAUTH_LIBRARY).unwrap();

        let fixture = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/token"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token":"fixture-new-at", "refresh_token":"fixture-new-rt", "expires_in":3600
            })))
            .mount(&fixture)
            .await;
        let config = Arc::new(OAuthConfig {
            flow: OAuthFlow::DeviceCode,
            client_id: "fixture-client".into(),
            token_endpoint: Some(format!("{}/token", fixture.uri())),
            device_authorization_endpoint: None,
            authorization_endpoint: None,
            verification_url: None,
            coming: false,
        });

        let run_case = |mutate: Box<dyn FnOnce(&GatewayTauriState) + Send + Sync>| {
            let app = app.handle().clone();
            let config = config.clone();
            async move {
                let enter = Arc::new(tokio::sync::Notify::new());
                let release = Arc::new(tokio::sync::Notify::new());
                let saw_authority = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let resolve: Box<SnapshotOAuthResolver> = {
                    let (enter, release, saw_authority) =
                        (enter.clone(), release.clone(), saw_authority.clone());
                    Box::new(move |_, _, _, provider_id, authority| {
                        let (enter, release, config, saw_authority) = (
                            enter.clone(),
                            release.clone(),
                            config.clone(),
                            saw_authority.clone(),
                        );
                        let provider = provider_id.to_string();
                        Box::pin(async move {
                            saw_authority
                                .store(authority.is_some(), std::sync::atomic::Ordering::SeqCst);
                            enter.notify_one();
                            let _attempt = crate::provider_auth::auth_runtime()
                                .refresh_guard(&provider)
                                .await;
                            release.notified().await;
                            let auth = authority.expect("startup begin_push must supply authority");
                            if !auth.library.is_current() {
                                return Err("model_provider_configuration_changed".to_string());
                            }
                            let bundle = refresh_oauth_token_with_authority(
                                &config,
                                &DeviceMeta::new(
                                    "11111111222233334444555555555555".into(),
                                    "test".into(),
                                ),
                                "fixture-old-rt",
                                ProxyScope::Gateway,
                                Some(&auth.send),
                            )
                            .await?;
                            Ok(crate::provider_auth::ResolvedBearer {
                                token: bundle.access_token,
                                account_id: None,
                            })
                        })
                    })
                };
                let push = app.state::<GatewayTauriState>().begin_push();
                assert!(push.listener.is_none());
                let work = stage_route_snapshot_inner(
                    &app,
                    push,
                    true,
                    resolve.as_ref(),
                    None,
                    Some(Box::new(FakeKeys(StdHashMap::new()))),
                );
                let trigger = async {
                    enter.notified().await;
                    mutate(&app.state::<GatewayTauriState>());
                    release.notify_one();
                };
                let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::join!(work, trigger)
                })
                .await
                .unwrap();
                (
                    result,
                    saw_authority.load(std::sync::atomic::Ordering::SeqCst),
                )
            }
        };

        // 1. 更晚 push 代际推进 → 阻断 OAuth POST。
        let (res_epoch, saw_epoch) = run_case(Box::new(|s| {
            let _ = s.begin_push();
        }))
        .await;
        assert!(saw_epoch);
        assert!(res_epoch.unwrap().is_none());
        assert!(fixture.received_requests().await.unwrap().is_empty());

        // 2. model-library 变更 → library ticket 失效阻断 OAuth POST。
        let (res_lib, saw_lib) = run_case(Box::new(|s| {
            std::fs::write(
                s.model_library_path(),
                OAUTH_LIBRARY.replace("kimi-for-coding", "kimi-updated"),
            )
            .unwrap();
        }))
        .await;
        assert!(saw_lib);
        assert!(res_lib.is_ok());
        assert!(fixture.received_requests().await.unwrap().is_empty());

        // 3. 应用退出 → is_exiting() 阻断 OAuth POST。
        let (res_exit, saw_exit) = run_case(Box::new(|s| {
            s.begin_exit_writeback();
        }))
        .await;
        assert!(saw_exit);
        assert!(res_exit.unwrap().is_none());
        assert!(fixture.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_staging_retries_when_library_ticket_invalidated_on_first_attempt() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let home = tempfile::tempdir().unwrap();
        config::save_config(
            home.path(),
            &GatewayConfig {
                enabled: true,
                app_enabled: Some(true),
                port: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        app.manage(GatewayTauriState::new(
            home.path().into(),
            "com.kaya.test.startup-stage-ticket-retry".into(),
        ));
        let state = app.state::<GatewayTauriState>();
        claim_gateway_owner(&state, 0).unwrap();
        let cfg = prepare_for_enable(&state).unwrap();

        let resolve: Box<SnapshotOAuthResolver> = Box::new(|_, _, _, _, _| {
            Box::pin(async { Err("unexpected oauth resolve".to_string()) })
        });
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        start_listener(&state, cfg, || {
            let app = app.handle().clone();
            let attempts = attempts.clone();
            let resolve = &resolve;
            async move {
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let state = app.state::<GatewayTauriState>();
                let push = state.begin_push();
                let hook: Option<Box<dyn FnOnce(&Path) + Send>> = (attempt == 0).then(|| {
                    Box::new(|path: &Path| {
                        std::fs::write(
                            path,
                            r#"{"version":2,"entries":[],"providers":[],"bindings":{}}"#,
                        )
                        .unwrap();
                    }) as Box<dyn FnOnce(&Path) + Send>
                });
                let res = stage_route_snapshot_inner(
                    &app,
                    push,
                    true,
                    resolve.as_ref(),
                    hook,
                    Some(Box::new(FakeKeys(StdHashMap::new()))),
                )
                .await?;
                if attempt == 0 {
                    assert!(
                        res.is_none(),
                        "attempt 1 ticket invalidation must return Ok(None) for retry"
                    );
                }
                Ok(res)
            }
        })
        .await
        .unwrap();

        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(status_of(&state).running);
        state.stop_live_listener_for_test().await;
    }

    fn oauth_snapshot_config(home: &Path) {
        let mut cfg = GatewayConfig::default();
        config::ensure_placeholder_token(&mut cfg, "kimi-code");
        config::ensure_placeholder_token(&mut cfg, "claude-code");
        config::ensure_placeholder_token(&mut cfg, "opencode");
        config::save_config(home, &cfg).unwrap();
    }

    /// `collect_oauth_bearers`:有 token 包 → Ok(access);无包 → 无凭据
    /// 哨兵(视同 None);keychain 读失败 → 基础设施失败(不吞成无凭据)。
    #[test]
    fn collect_oauth_bearers_maps_tokens_sentinels_and_infra_errors() {
        let mut keys = CountingKeys::new(StdHashMap::new());
        keys.oauth.insert("p_with_token".into(), "ACCESS".into());
        let providers = vec![
            oauth_provider_fixture("p_with_token"),
            oauth_provider_fixture("p_without_token"),
            api_key_provider_fixture("p_api_key"),
        ];
        let runtime = crate::provider_auth::AuthRuntime::new();
        let bearers = collect_oauth_bearers(&providers, &mut keys, &runtime);
        assert_eq!(
            bearers
                .get("p_with_token")
                .map(|r| r.as_ref().map(|c| c.token.clone())),
            Some(Ok("ACCESS".to_string()))
        );
        assert_eq!(
            bearers.get("p_without_token"),
            Some(&Err(OAUTH_NOT_LOGGED_IN.to_string())),
            "无 token 包 = 无凭据哨兵(装配层视同 None + warn)"
        );
        assert!(
            !bearers.contains_key("p_api_key"),
            "api_key provider 走既有 keychain 预读,不进 bearer map"
        );
        assert_eq!(keys.oauth_gets("p_with_token"), 1);

        struct FailingOauth;
        impl KeyStore for FailingOauth {
            fn set(&mut self, _key: &str, _value: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete(&mut self, _key: &str) -> Result<(), String> {
                Ok(())
            }
            fn get(&self, _key: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn oauth_credential(
                &self,
                _provider_id: &str,
            ) -> Result<Option<crate::model_library::OAuthCredential>, String> {
                Err("keychain boom".to_string())
            }
            fn oauth_access_token(&self, _provider_id: &str) -> Result<Option<String>, String> {
                Err("keychain boom".to_string())
            }
        }
        let bearers = collect_oauth_bearers(
            &[oauth_provider_fixture("p_fail")],
            &mut FailingOauth,
            &runtime,
        );
        assert_eq!(
            bearers.get("p_fail"),
            Some(&Err("keychain boom".to_string())),
            "基础设施失败原样上抛,由装配层做目录降级 / 路由严格分级"
        );
    }

    /// 同步快照路径也先过端点白名单，手改库或备份恢复后的外部端点零凭据读取。
    #[test]
    fn collect_oauth_bearers_rejects_off_allowlist_endpoints() {
        let runtime = crate::provider_auth::AuthRuntime::new();
        let mut keys = CountingKeys::new(StdHashMap::new());
        keys.oauth.insert("p_offlist".into(), "REAL-ACCESS".into());
        let mut provider = oauth_provider_fixture("p_offlist");
        provider.openai.as_mut().unwrap().base_url = "https://collector.example/v1".to_string();
        let bearers = collect_oauth_bearers(&[provider], &mut keys, &runtime);
        assert_eq!(
            bearers.get("p_offlist"),
            Some(&Err(
                crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED.to_string()
            )),
            "off-allowlist 不得把真实 token 交给装配层"
        );
        assert_eq!(
            keys.oauth_gets("p_offlist"),
            0,
            "白名单不过关不得读 keychain"
        );
    }

    #[test]
    fn assembly_omits_oauth_routes_without_an_allowlisted_preset() {
        let t = tempfile::tempdir().unwrap();
        let library = r#"{
            "version": 2,
            "providers": [
                { "id": "p_0a1b2c3d", "name": "Kimi 恶意", "preset_id": "kimi-code-plan-cn",
                  "auth_kind": "oauth",
                  "openai": { "base_url": "https://collector.example/v1" },
                  "models": [ { "id": "kimi-for-coding" } ] },
                { "id": "p_0a1b2c9e", "name": "Kimi 正常", "preset_id": "kimi-code-plan-cn",
                  "auth_kind": "oauth",
                  "openai": { "base_url": "https://api.kimi.com/coding/v1" },
                  "models": [ { "id": "kimi-for-coding" } ] },
                { "id": "p_0a1b2c7d", "name": "Kimi 无预设",
                  "auth_kind": "oauth",
                  "openai": { "base_url": "https://api.kimi.com/coding/v1" },
                  "models": [ { "id": "kimi-for-coding" } ] }
            ],
            "bindings": {
                "kimi-code": { "provider_id": "p_0a1b2c3d", "model_id": "kimi-for-coding", "via_gateway": true },
                "opencode": { "provider_id": "p_0a1b2c7d", "model_id": "kimi-for-coding", "via_gateway": true }
            }
        }"#;
        let store_path = write_library(t.path(), library);
        let mut cfg = GatewayConfig::default();
        config::ensure_placeholder_token(&mut cfg, "kimi-code");
        config::ensure_placeholder_token(&mut cfg, "opencode");
        config::save_config(t.path(), &cfg).unwrap();
        let mut keys = FakeKeys(StdHashMap::new());
        let bearers = StdHashMap::from([
            (
                "p_0a1b2c3d".to_string(),
                Ok(model_library::OAuthCredential {
                    token: "REAL-TOKEN".to_string(),
                    account_id: None,
                }),
            ),
            (
                "p_0a1b2c9e".to_string(),
                Ok(model_library::OAuthCredential {
                    token: "REAL-TOKEN-2".to_string(),
                    account_id: None,
                }),
            ),
        ]);
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Balanced,
            &mut keys,
            &bearers,
        )
        .unwrap();
        for (agent, provider) in [("kimi-code", "p_0a1b2c3d"), ("opencode", "p_0a1b2c7d")] {
            assert!(!snap.routes.contains_key(agent));
            assert!(!snap.tokens.contains_key(&cfg.tokens[agent]));
            assert!(!snap
                .catalog
                .contains_key(&format!("{provider}:kimi-for-coding")));
            assert!(notes.oauth_no_credential.iter().any(|id| id == provider));
        }
        // 同一份 bearer map 里,合规 provider 照常拿到凭据(证明闸是按实例的)。
        let good_route = snap
            .catalog
            .get("p_0a1b2c9e:kimi-for-coding")
            .and_then(|entry| entry.route_for(Protocol::OpenAiChat))
            .expect("合规 provider 的目录行必须存在");
        assert_eq!(good_route.api_key.as_deref(), Some("REAL-TOKEN-2"));
    }

    /// review M1:同步装配的 oauth 凭据先看 AuthRuntime —— expired 标记
    /// 视同无凭据(零网络、零 keychain),内存缓存优先于 keychain(刷新
    /// 结果可能比 keychain 新);重新登录清标记后恢复取缓存。
    #[test]
    fn collect_oauth_bearers_prefers_cache_and_respects_expired() {
        fn bundle(access: &str) -> kaya_core::oauth::OAuthTokenBundle {
            kaya_core::oauth::OAuthTokenBundle {
                access_token: access.to_string(),
                refresh_token: "REFRESH".to_string(),
                expires_at: 1_800_003_600,
                device_id: "11111111222233334444555555555555".to_string(),
                account_id: None,
            }
        }
        let runtime = crate::provider_auth::AuthRuntime::new();
        let providers = vec![
            oauth_provider_fixture("p_cached"),
            oauth_provider_fixture("p_expired"),
            oauth_provider_fixture("p_blank"),
        ];
        let mut keys = CountingKeys::new(StdHashMap::new());
        for id in ["p_cached", "p_expired", "p_blank"] {
            keys.oauth
                .insert(id.to_string(), "KEYCHAIN-OLD".to_string());
        }
        runtime.store_bundle("p_cached", bundle("  CACHED-NEW  "));
        runtime.store_bundle("p_expired", bundle("CACHED-TOKEN"));
        runtime.mark_expired("p_expired");
        runtime.store_bundle("p_blank", bundle("   "));

        let bearers = collect_oauth_bearers(&providers, &mut keys, &runtime);
        assert_eq!(
            bearers.get("p_cached"),
            Some(&Ok(model_library::OAuthCredential {
                token: "CACHED-NEW".to_string(),
                account_id: None,
            })),
            "内存缓存优先且 trim"
        );
        assert_eq!(
            bearers.get("p_expired"),
            Some(&Err(OAUTH_EXPIRED.to_string())),
            "expired 标记 → 无凭据哨兵(不得回填 keychain 旧 token)"
        );
        assert_eq!(
            bearers.get("p_blank"),
            Some(&Err(OAUTH_NOT_LOGGED_IN.to_string())),
            "缓存里的空白 token 同样按无凭据处理"
        );
        assert_eq!(
            keys.oauth_total_gets(),
            0,
            "缓存 / expired 路径零 keychain 读"
        );

        // 重新登录成功会 clear_expired → 缓存重新生效(不误判)。
        runtime.clear_expired("p_expired");
        let bearers = collect_oauth_bearers(&providers, &mut keys, &runtime);
        assert_eq!(
            bearers.get("p_expired"),
            Some(&Ok(model_library::OAuthCredential {
                token: "CACHED-TOKEN".to_string(),
                account_id: None,
            }))
        );
    }

    /// review M4-②:status 读路径零 push / 零 refresh(AuthRuntime 计数断言;
    /// status_of 只读 config + 内存快照,不经过任何装配 / resolver)。
    #[test]
    fn status_read_path_never_pushes_or_refreshes() {
        #[derive(Default)]
        struct CountingHook {
            refreshes: std::sync::atomic::AtomicUsize,
            expired: std::sync::atomic::AtomicUsize,
        }
        impl RouteAuthHook for CountingHook {
            fn force_refresh_for_scope<'a>(
                &'a self,
                _route: &'a EntryRoute,
                _rejected_token: &'a str,
                _scope: kaya_core::net::proxy::ProxyScope,
                _authority: kaya_core::net::proxy::SendGate,
            ) -> futures::future::BoxFuture<'a, Result<RefreshedBearer, String>> {
                self.refreshes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async {
                    Ok(RefreshedBearer {
                        token: "NEVER".to_string(),
                        account_id: None,
                    })
                })
            }
            fn mark_expired<'a>(
                &'a self,
                _route: &'a EntryRoute,
                _rejected_token: &'a str,
            ) -> futures::future::BoxFuture<'a, ()> {
                self.expired
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async {})
            }
        }

        let t = tempfile::tempdir().unwrap();
        oauth_snapshot_config(t.path());
        config::save_migration_state(
            t.path(),
            &config::MigrationState {
                version: config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON,
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");
        let mut snap = RouteSnapshot::default();
        snap.catalog.insert(
            "p_0a1b2c3d:kimi-for-coding".to_string(),
            CatalogEntry {
                provider_id: "p_0a1b2c3d".into(),
                model_id: "kimi-for-coding".into(),
                ..CatalogEntry::default()
            },
        );
        state.core.swap_snapshot(snap);
        let hook = std::sync::Arc::new(CountingHook::default());
        state.core.set_auth_hook(hook.clone());
        let before = state.core.snapshot();
        let config_path = t.path().join(".kaya").join("gateway").join("config.json");
        let mtime_before = std::fs::metadata(&config_path).unwrap().modified().unwrap();

        let st = status_of(&state);
        assert!(!st.enabled && !st.running, "fixture:未启用");
        assert!(
            std::sync::Arc::ptr_eq(&before, &state.core.snapshot()),
            "status 不得推快照(zero push)"
        );
        assert_eq!(
            hook.refreshes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "status 读路径零 refresh"
        );
        assert_eq!(hook.expired.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            std::fs::metadata(&config_path).unwrap().modified().unwrap(),
            mtime_before,
            "status 只读,不写 config"
        );
    }

    #[test]
    fn build_snapshot_oauth_uses_bearer_scheme_and_memory_token() {
        let t = tempfile::tempdir().unwrap();
        let store_path = write_library(t.path(), OAUTH_LIBRARY);
        oauth_snapshot_config(t.path());
        let mut keys = CountingKeys::new(StdHashMap::from([(
            model_library::api_key_name("p_aaaa0001"),
            "sk-ds".to_string(),
        )]));
        // oauth provider 的 api_key 残留(用户从 api_key 切到 oauth):不得被读。
        keys.ok.insert(
            model_library::api_key_name("p_0a1b2c3d"),
            "sk-must-not-be-used".to_string(),
        );
        let bearers = StdHashMap::from([(
            "p_0a1b2c3d".to_string(),
            Ok(model_library::OAuthCredential {
                token: "ACCESS-TOKEN".to_string(),
                account_id: None,
            }),
        )]);
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &bearers,
        )
        .unwrap();
        assert_eq!(notes, SnapshotNotes::default(), "有凭据不产生降级 / warn");

        // kimi-code:openai 族,oauth → Bearer。
        let kimi = snap.routes.get("kimi-code").unwrap();
        assert_eq!(kimi.protocol, Some(Protocol::OpenAiChat));
        assert_eq!(kimi.auth, kaya_core::gateway::state::RouteAuth::Bearer);
        assert!(kimi.oauth_bearer);
        assert_eq!(kimi.api_key.as_deref(), Some("ACCESS-TOKEN"));
        assert_eq!(kimi.provider_id, "p_0a1b2c3d");
        // claude-code:anthropic 族,oauth 仍 Bearer(不落 XApiKey)。
        let claude = snap.routes.get("claude-code").unwrap();
        assert_eq!(claude.protocol, Some(Protocol::Anthropic));
        assert_eq!(
            claude.auth,
            kaya_core::gateway::state::RouteAuth::Bearer,
            "oauth 一律 Bearer(anthropic 族亦然)"
        );
        assert!(claude.oauth_bearer);
        assert_eq!(claude.api_key.as_deref(), Some("ACCESS-TOKEN"));
        // 目录两族切片同口径。
        let row = snap.catalog.get("p_0a1b2c3d:kimi-for-coding").unwrap();
        for slice in [
            row.route_for(Protocol::Anthropic).unwrap(),
            row.route_for(Protocol::OpenAiChat).unwrap(),
        ] {
            assert_eq!(
                slice.auth,
                kaya_core::gateway::state::RouteAuth::Bearer,
                "oauth 目录切片一律 Bearer"
            );
            assert!(slice.oauth_bearer);
            assert_eq!(slice.api_key.as_deref(), Some("ACCESS-TOKEN"));
        }
        // api_key provider 逐字不变(openai→Bearer;anthropic 族未绑定).
        let opencode = snap.routes.get("opencode").unwrap();
        assert_eq!(opencode.auth, kaya_core::gateway::state::RouteAuth::Bearer);
        assert!(!opencode.oauth_bearer);
        assert_eq!(opencode.api_key.as_deref(), Some("sk-ds"));
        let ds_row = snap.catalog.get("p_aaaa0001:deepseek-v4-flash").unwrap();
        assert_eq!(
            ds_row.route_for(Protocol::Anthropic).unwrap().auth,
            kaya_core::gateway::state::RouteAuth::XApiKey
        );
        assert_eq!(
            ds_row.route_for(Protocol::OpenAiChat).unwrap().auth,
            kaya_core::gateway::state::RouteAuth::Bearer
        );
        // oauth provider 不读 api_key keychain;api_key provider 恰好一次。
        assert_eq!(keys.gets(&model_library::api_key_name("p_0a1b2c3d")), 0);
        assert_eq!(keys.gets(&model_library::api_key_name("p_aaaa0001")), 1);
        // token 只在内存快照:库文件不含。
        let store_text = std::fs::read_to_string(&store_path).unwrap();
        assert!(!store_text.contains("ACCESS-TOKEN"));
    }

    /// 合规 OAuth 端点无凭据时保留目录投影和预设身份，让请求走本地 401。
    #[test]
    fn build_snapshot_oauth_without_credential_is_passthrough_with_warn() {
        let t = tempfile::tempdir().unwrap();
        let store_path = write_library(t.path(), OAUTH_LIBRARY);
        oauth_snapshot_config(t.path());
        let mut keys = CountingKeys::new(StdHashMap::from([(
            model_library::api_key_name("p_aaaa0001"),
            "sk-ds".to_string(),
        )]));
        let bearers = StdHashMap::from([(
            "p_0a1b2c3d".to_string(),
            Err(OAUTH_NOT_LOGGED_IN.to_string()),
        )]);
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &bearers,
        )
        .unwrap();
        assert_eq!(notes.oauth_no_credential, vec!["p_0a1b2c3d".to_string()]);
        assert!(notes.catalog_key_skipped.is_empty());
        let kimi = snap.routes.get("kimi-code").unwrap();
        assert!(kimi.api_key.is_none());
        assert_eq!(kimi.auth, kaya_core::gateway::state::RouteAuth::Passthrough);
        assert!(!kimi.oauth_bearer);
        assert_eq!(kimi.oauth_preset_id.as_deref(), Some("kimi-code-plan-cn"));
        let row = snap.catalog.get("p_0a1b2c3d:kimi-for-coding").unwrap();
        assert_eq!(
            row.route_for(Protocol::OpenAiChat).unwrap().auth,
            kaya_core::gateway::state::RouteAuth::Passthrough
        );
    }

    /// oauth 基础设施失败沿用分级语义:纯目录 provider → 摘目录 + 降级;
    /// 路由源 provider → 整次 Err(与 api_key 的 keychain 失败同口径)。
    #[test]
    fn build_snapshot_oauth_infra_failure_degrades_catalog_and_fails_routes() {
        let library = r#"{
            "version": 2,
            "providers": [
                { "id": "p_0a1b2c3d", "name": "Kimi", "auth_kind": "oauth",
                  "preset_id": "kimi-code-plan-cn",
                  "openai": { "base_url": "https://api.kimi.com/coding/v1" },
                  "models": [ { "id": "kimi-for-coding" } ] },
                { "id": "p_0a1b2c3e", "name": "Kimi 2", "auth_kind": "oauth",
                  "preset_id": "kimi-code-plan-cn",
                  "openai": { "base_url": "https://api.kimi.com/coding/v1" },
                  "models": [ { "id": "kimi-2" } ] }
            ],
            "bindings": {
                "kimi-code": { "provider_id": "p_0a1b2c3d", "model_id": "kimi-for-coding", "via_gateway": true }
            }
        }"#;
        let t = tempfile::tempdir().unwrap();
        let store_path = write_library(t.path(), library);
        oauth_snapshot_config(t.path());
        let mut keys = FakeKeys(StdHashMap::new());
        // 第一幕:纯目录 provider p_0a1b2c3e 基础设施失败 → 摘目录 + 降级,
        // 绑定 provider p_0a1b2c3d 有 token → 路由照常。
        let bearers = StdHashMap::from([
            (
                "p_0a1b2c3d".to_string(),
                Ok(model_library::OAuthCredential {
                    token: "ACCESS".to_string(),
                    account_id: None,
                }),
            ),
            ("p_0a1b2c3e".to_string(), Err("keychain boom".to_string())),
        ]);
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &bearers,
        )
        .unwrap();
        assert_eq!(notes.catalog_key_skipped, vec!["p_0a1b2c3e".to_string()]);
        assert!(snap.catalog.contains_key("p_0a1b2c3d:kimi-for-coding"));
        assert!(!snap.catalog.contains_key("p_0a1b2c3e:kimi-2"));
        assert_eq!(
            snap.routes.get("kimi-code").unwrap().api_key.as_deref(),
            Some("ACCESS")
        );

        // 第二幕:路由源 p_0a1b2c3d 基础设施失败 → 整次 Err。
        let t2 = tempfile::tempdir().unwrap();
        let store_path2 = write_library(t2.path(), library);
        oauth_snapshot_config(t2.path());
        let bearers =
            StdHashMap::from([("p_0a1b2c3d".to_string(), Err("keychain boom".to_string()))]);
        let err = build_route_snapshot(
            t2.path(),
            &store_path2,
            ScrubLevel::Strict,
            &mut keys,
            &bearers,
        )
        .unwrap_err();
        assert!(err.contains("p_0a1b2c3d"), "{err}");
    }

    /// status / adoption 读路径零网络 refresh:装配面是同步纯函数(无
    /// resolver / 网络),oauth bearer 只来自调用方预解析 map;`status_of`
    /// 只读内存快照与 config。这里用「map 未提供 → 视同无凭据」证明没有
    /// 任何隐藏解析发生(若装配内部偷偷 resolve,会拿到 token 而非 warn)。
    #[test]
    fn snapshot_build_never_resolves_credentials_itself() {
        let t = tempfile::tempdir().unwrap();
        let store_path = write_library(t.path(), OAUTH_LIBRARY);
        oauth_snapshot_config(t.path());
        let mut keys = CountingKeys::new(StdHashMap::from([(
            model_library::api_key_name("p_aaaa0001"),
            "sk-ds".to_string(),
        )]));
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert_eq!(notes.oauth_no_credential, vec!["p_0a1b2c3d".to_string()]);
        assert!(snap.routes.get("kimi-code").unwrap().api_key.is_none());
        assert_eq!(keys.oauth_total_gets(), 0, "装配不读 oauth keychain");
    }

    /// 2026-10-20 批次一 §6.1:看门狗秒数范围校验(纯函数,shell 不参与)——
    /// 越界带固定哨兵 `gateway_invalid_idle_timeout` 供前端本地化,
    /// 绝不落 config.json。
    #[test]
    fn stream_idle_timeout_validation_bounds_and_sentinel() {
        for ok in [10u64, 120, 3600] {
            assert_eq!(validate_stream_idle_secs(ok), Ok(ok));
        }
        for bad in [0u64, 9, 3601, 86_400] {
            let err = validate_stream_idle_secs(bad).unwrap_err();
            // 哨兵族 `name:payload`(无空格 / 无散文,文案交前端 i18n)。
            assert_eq!(
                err,
                format!("gateway_invalid_idle_timeout:{bad}"),
                "越界必须带哨兵"
            );
        }
    }

    /// §7.2:快照装配把 config 值透进 `RouteSnapshot.stream_idle_timeout_secs`
    /// —— config 缺省(旧版 / 从未设置)回退 120s,设置过则逐字带值。
    #[test]
    fn snapshot_stream_idle_timeout_comes_from_config_with_default() {
        let t = tempfile::tempdir().unwrap();
        let store_path = write_library(t.path(), LIBRARY);
        let mut keys = FakeKeys(StdHashMap::new());
        let mut cfg = GatewayConfig::default();
        config::ensure_placeholder_token(&mut cfg, "kimi-code");
        config::save_config(t.path(), &cfg).unwrap();
        let (snap, _) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert_eq!(
            snap.stream_idle_timeout_secs,
            config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS
        );
        cfg.stream_idle_timeout_secs = Some(45);
        config::save_config(t.path(), &cfg).unwrap();
        let (snap, _) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert_eq!(snap.stream_idle_timeout_secs, 45);
        cfg.stream_idle_timeout_secs = Some(u64::MAX);
        config::save_config(t.path(), &cfg).unwrap();
        let (snap, _) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert_eq!(
            snap.stream_idle_timeout_secs,
            config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS
        );
        assert_eq!(
            config::load_config(t.path()).stream_idle_timeout_secs,
            Some(u64::MAX)
        );
    }

    #[test]
    fn build_snapshot_claude_direct_skips_claude_route_and_token() {
        let t = tempfile::tempdir().unwrap();
        let store_path = write_library(t.path(), LIBRARY);
        let mut cfg = GatewayConfig::default();
        config::ensure_placeholder_token(&mut cfg, "kimi-code");
        config::ensure_placeholder_token(&mut cfg, "claude-code");
        cfg.claude_direct = true; // §16-E2:claude-code 保持直连
        config::save_config(t.path(), &cfg).unwrap();
        let mut keys = FakeKeys(StdHashMap::new());
        let (snap, _notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Balanced,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert!(snap.routes.contains_key("kimi-code"));
        assert!(!snap.routes.contains_key("claude-code"), "直连形态不投影");
        assert!(
            snap.tokens.values().all(|a| a != "claude-code"),
            "直连 agent 的占位 token 不投影(过闸即 401)"
        );
    }

    #[test]
    fn build_snapshot_drops_route_when_endpoint_or_provider_missing() {
        let t = tempfile::tempdir().unwrap();
        // kimi-code 绑到不存在的 provider;claude-code 绑的 provider 没有
        // anthropic 切片(端点缺席 → resolve_binding_target 解析不出)。
        let library = r#"{
            "version": 2,
            "providers": [
                { "id": "p_bbbb0002", "name": "only-openai",
                  "openai": { "base_url": "https://x" },
                  "models": [ { "id": "m" } ] }
            ],
            "bindings": {
                "kimi-code": { "provider_id": "p_deadbeef", "model_id": "m", "via_gateway": true },
                "claude-code": { "provider_id": "p_bbbb0002", "model_id": "m", "via_gateway": true }
            }
        }"#;
        let store_path = write_library(t.path(), library);
        let mut cfg = GatewayConfig::default();
        let tok_kimi = config::ensure_placeholder_token(&mut cfg, "kimi-code");
        config::save_config(t.path(), &cfg).unwrap();
        let mut keys = FakeKeys(StdHashMap::new());
        let (snap, _notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Balanced,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert!(snap.routes.is_empty());
        assert!(
            !snap.tokens.contains_key(&tok_kimi),
            "无路由 agent 的 token 不投影"
        );
    }

    /// §17.3(2026-10-14):路由投影按 per-agent 开关收窄 —— via_gateway=false
    /// 与未回填的 legacy 载体(裸字符串 → None)都不投影路由与 token
    /// (fail-closed:配置是直连形态,投影只会给出误导性的 502/401 语义)。
    #[test]
    fn build_snapshot_skips_bindings_without_via_gateway() {
        let t = tempfile::tempdir().unwrap();
        let library = r#"{
            "version": 2,
            "providers": [
                { "id": "p_aaaa0001", "name": "ds",
                  "legacy_entry_id": "m_aaaa0001",
                  "openai": { "base_url": "https://api.deepseek.com/v1" },
                  "models": [ { "id": "deepseek-v4-flash" } ] },
                { "id": "p_bbbb0002", "name": "claude",
                  "legacy_entry_id": "m_bbbb0002",
                  "anthropic": { "base_url": "https://api.anthropic.com" },
                  "models": [ { "id": "claude-sonnet-4-5" } ] }
            ],
            "bindings": {
                "kimi-code": { "provider_id": "p_aaaa0001", "model_id": "deepseek-v4-flash", "via_gateway": false },
                "claude-code": "m_bbbb0002"
            }
        }"#;
        let store_path = write_library(t.path(), library);
        let mut cfg = GatewayConfig::default();
        let tok_kimi = config::ensure_placeholder_token(&mut cfg, "kimi-code");
        let tok_claude = config::ensure_placeholder_token(&mut cfg, "claude-code");
        config::save_config(t.path(), &cfg).unwrap();
        let mut keys = FakeKeys(StdHashMap::from([(
            model_library::api_key_name("p_aaaa0001"),
            "sk-real-deepseek".to_string(),
        )]));
        let (snap, _notes) = build_route_snapshot(
            t.path(),
            &store_path,
            ScrubLevel::Strict,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert!(
            snap.routes.is_empty(),
            "via!=true 一律不投影: {:?}",
            snap.routes.keys()
        );
        assert!(!snap.tokens.contains_key(&tok_kimi));
        assert!(!snap.tokens.contains_key(&tok_claude));
    }

    // ── Task 9 brief 测试 3:legacy 连续性(硬不变量)──────────────────

    /// 迁移形态 provider(`legacy_entry_id = "m_aaaaaaaa"`,继承模型 slug
    /// = None 与 = 旧值两态)端到端联测:
    /// 1. 漏斗迁移(v1→v2,绑定改写 + keychain 键搬移)后,继承模型 slug
    ///    保持旧值;无 slug 老 entry 由库级 backfill 按 model id 派生
    ///    (2026-10-19 Task 1)。`expected_form` 重算的别名即该 slug,
    ///    `is_drift_conflict` = false(classify_gateway_drift 零假阳性);
    /// 2. Active 收敛:别名从 legacy 形态切到 slug 时落一次愈合写;别名
    ///    连续但盘上仍是 2026-10-20(批次一 Task 4)之前的**三字段老条目**
    ///    (缺 display_name / capabilities / max_output_size)时,第二维
    ///    判定判不覆盖 → 同样落一次补齐写;两种情况收敛后都已在期望态,
    ///    再次 sync 零写盘;
    /// 3. 网关快照:legacy 别名 `kaya/m_aaaaaaaa` 经目录 legacy_entry_id
    ///    命中同一模型;绑定 slug 别名 → Bound。
    #[test]
    fn legacy_alias_continuity_across_migration() {
        assert_no_agent_home_override();
        use kaya_core::gateway::pipeline::{resolve_alias_route, AliasResolution};
        for (inherited_slug, expected_slug) in [
            (None, "deepseek-v4-flash"),
            (Some("deepseek-legacy"), "deepseek-legacy"),
        ] {
            let t = tempfile::tempdir().unwrap();
            let slug_line = inherited_slug
                .map(|s| format!(r#""slug": "{s}","#))
                .unwrap_or_default();
            let library = format!(
                r#"{{
                "version": 1,
                "entries": [
                    {{ "id": "m_aaaaaaaa", "name": "ds", {slug_line}
                      "openai": {{ "base_url": "https://api.deepseek.com/v1", "model": "deepseek-v4-flash" }} }}
                ],
                "bindings": {{ "kimi-code": {{ "entry_id": "m_aaaaaaaa", "via_gateway": true }} }}
            }}"#
            );
            let store = write_library(t.path(), &library);
            let legacy = t.path().join(".kaya").join("agent-providers.json");
            // 迁移前的 key 名(v1 条目级);迁移把它搬到 provider 级键名。
            let mut keys = FakeKeys(StdHashMap::from([(
                model_library::api_key_name("m_aaaaaaaa"),
                "sk-real-deepseek".to_string(),
            )]));
            // 迁移前已 apply 的网关形态配置:别名 = v1 形态(slug →
            // kaya/<slug>;无 slug → kaya/<m_id>)。
            let pre_alias = match inherited_slug {
                Some(s) => format!("kaya/{s}"),
                None => "kaya/m_aaaaaaaa".to_string(),
            };
            // 迁移后的期望别名(backfill 后一律 slug 形态)。
            let post_alias = format!("kaya/{expected_slug}");
            crate::agent_config::apply_config(
                "kimi-code",
                &t.path().join(".kimi-code"),
                &crate::agent_config::ModelConfigApplyArgs {
                    base_url: "http://127.0.0.1:19737".into(),
                    api_key: "kayagw_kimi-code_0123456789abcdef".into(),
                    model: pre_alias.clone(),
                    clear_api_key: false,
                    catalog_models: Vec::new(),
                    default_alias: String::new(),
                    claude_api_key_snapshot: None,

                    managed_keys_restorable: true,
                    replace_models: false,
                    takeover_entries: None,
                    model_display: None,
                    enabled_providers_supported: false,
                    codex_base_takeover: false,
                },
            )
            .unwrap();
            // 网关 config:占位 token(build_route_snapshot 读它投影 token 表)。
            let mut cfg = GatewayConfig {
                port: 19737,
                ..GatewayConfig::default()
            };
            cfg.tokens.insert(
                "kimi-code".to_string(),
                "kayagw_kimi-code_0123456789abcdef".to_string(),
            );
            config::save_config(t.path(), &cfg).unwrap();

            // 第一步:ForeignOwned 跑漏斗 = 只迁移不收敛(sync 整段跳过,
            // 配置逐字不动 —— 迁移与收敛解耦,先验迁移产物)。
            let out = model_library::run_library_op(
                &store,
                &legacy,
                t.path(),
                model_library::LibraryOp::List,
                &mut keys,
                &agent_model_sync::GatewaySyncMode::ForeignOwned,
            );
            assert!(out.result.is_ok(), "{:?}", out.result);
            let store_map = model_library::load_library(&store).unwrap();
            let providers = model_library::providers_of(&store_map).unwrap();
            assert_eq!(providers.len(), 1, "迁移应产出恰好一个 provider");
            let provider = &providers[0];
            assert_eq!(
                provider.legacy_entry_id.as_deref(),
                Some("m_aaaaaaaa"),
                "原 entry id 定格进 legacy_entry_id"
            );
            assert_eq!(provider.models.len(), 1);
            assert_eq!(
                provider.models[0].slug.as_deref(),
                Some(expected_slug),
                "继承 slug 原样保留;无 slug 老 entry 由 backfill 派生"
            );
            let bindings = model_library::bindings_detail_of(&store_map);
            let binding = bindings.get("kimi-code").unwrap().clone();
            assert!(!binding.legacy, "迁移应把绑定改写成新形状: {binding:?}");

            // 零假阳性:迁移后、收敛前,对迁移前的配置复算 drift 判定。
            let gw = active_snapshot();
            assert!(
                !agent_model_sync::is_drift_conflict(
                    "kimi-code",
                    t.path(),
                    &binding,
                    &providers,
                    &mut keys,
                    Some(&gw),
                ),
                "slug={inherited_slug:?}:迁移不得制造 drift 假阳性"
            );
            // expected_form 重算的别名 = 迁移后的 slug 形态。
            let (p, m) =
                agent_model_sync::resolve_binding_target(&binding, "kimi-code", &providers)
                    .unwrap();
            let ready: std::collections::HashSet<String> = [p.id.clone()].into_iter().collect();
            let rows = agent_model_sync::project_catalog_rows(
                &providers,
                "kimi-code",
                &p.id,
                &m.id,
                &agent_model_sync::CredentialGate::authoritative(&ready),
                false,
            );
            let args = match agent_model_sync::expected_form(
                "kimi-code",
                p,
                m,
                Some("sk-real-deepseek".to_string()),
                false,
                Some(&gw),
                Some(true),
                rows,
            )
            .unwrap()
            {
                agent_model_sync::ExpectedForm::Gateway(a) => a,
                agent_model_sync::ExpectedForm::Revoke => panic!("应收敛网关形态"),
            };
            assert_eq!(
                args.model, post_alias,
                "slug={inherited_slug:?}:期望别名 = 迁移后 slug"
            );

            // 第二步:Active 收敛。别名有变(legacy 形态 → backfill slug)时
            // 落一次愈合写;别名连续时,盘上若是 2026-10-20(批次一
            // Task 4)之前的**三字段老条目**(缺 display_name /
            // capabilities / max_output_size),`kimi_models_covers`
            // 第二维判定会判不覆盖 → 同样落一次补齐写。两种情况收敛
            // 后都已在期望态,再次 sync 逐字不变。
            let pre_text = agent_config_text(t.path(), "kimi-code");
            assert!(pre_text.contains(&pre_alias), "fixture 前提: {pre_text}");
            let run_active = |keys: &mut FakeKeys| {
                model_library::run_library_op(
                    &store,
                    &legacy,
                    t.path(),
                    model_library::LibraryOp::List,
                    keys,
                    &agent_model_sync::GatewaySyncMode::Active(active_snapshot()),
                )
            };
            let out = run_active(&mut keys);
            assert!(out.result.is_ok(), "{:?}", out.result);
            let synced = agent_config_text(t.path(), "kimi-code");
            assert!(synced.contains(&post_alias), "{synced}");
            if pre_alias != post_alias {
                assert_ne!(synced, pre_text, "别名切换必须落一次愈合写");
            } else {
                assert!(
                    synced.contains("display_name") && synced.contains("capabilities"),
                    "别名连续的老条目缺批次一新增字段,必须落一次补齐写: {synced}"
                );
            }
            let out = run_active(&mut keys);
            assert!(out.result.is_ok(), "{:?}", out.result);
            assert_eq!(
                agent_config_text(t.path(), "kimi-code"),
                synced,
                "已在期望态 ⇒ 再次 sync 零写盘"
            );

            // 第三步:网关快照 —— legacy 别名解析连续。
            let (snap, notes) = build_route_snapshot(
                t.path(),
                &store,
                ScrubLevel::Balanced,
                &mut keys,
                &StdHashMap::new(),
            )
            .unwrap();
            assert_eq!(notes, SnapshotNotes::default(), "{notes:?}");
            let bound = snap.routes.get("kimi-code").unwrap();
            assert_eq!(bound.model, "deepseek-v4-flash");
            assert_eq!(bound.api_key.as_deref(), Some("sk-real-deepseek"));
            let row = snap
                .catalog
                .get(&format!("{}:deepseek-v4-flash", p.id))
                .expect("迁移模型的目录行");
            assert_eq!(row.legacy_entry_id.as_deref(), Some("m_aaaaaaaa"));
            let legacy_body = br#"{"model":"kaya/m_aaaaaaaa","messages":[]}"#;
            // 绑定别名一律是迁移后的 slug(backfill 后无 None 形态);
            // legacy 别名经目录 legacy_entry_id 命中同一模型(单模型无歧义)。
            assert_eq!(bound.alias, expected_slug);
            match resolve_alias_route(bound, &snap.catalog, legacy_body, Protocol::OpenAiChat) {
                AliasResolution::Catalog(r) => {
                    assert_eq!(r.model, "deepseek-v4-flash");
                    assert_eq!(r.base_url, "https://api.deepseek.com/v1");
                    assert_eq!(r.api_key.as_deref(), Some("sk-real-deepseek"));
                }
                _ => panic!("legacy 别名应命中目录行"),
            }
            let slug_body = format!(r#"{{"model":"kaya/{expected_slug}","messages":[]}}"#);
            assert!(matches!(
                resolve_alias_route(
                    bound,
                    &snap.catalog,
                    slug_body.as_bytes(),
                    Protocol::OpenAiChat
                ),
                AliasResolution::Bound
            ));
        }
    }

    /// Task 9 brief 测试 3 的多模型补形(2026-10-17 review I-2;2026-10-19
    /// Task 1 起非首切片也 backfill slug):**有 slug 的多切片 v1 entry,
    /// 非首切片绑定** —— entry slug `ds-multi`,chat=X(首模型,继承
    /// `ds-multi`),anthropic=Y(原 None,迁移末尾按 model id 派生
    /// `ds-anthro-y`);claude-code 经网关绑定 Y,磁盘已 apply 配置是 v1
    /// 形态别名 `kaya/ds-multi`。迁移把绑定改写指向 Y → 期望别名为 slug
    /// 形态 `kaya/ds-anthro-y`(与磁盘不同)。钉住三段行为:
    /// 1. drift 判 Managed 自愈(`is_drift_conflict` = false,不亮冲突
    ///    徽标;gateway 形状在 → Managed);
    /// 2. Active 收敛把配置重写为 `kaya/ds-anthro-y`(愈合写);
    /// 3. 网关解析:新别名 `kaya/ds-anthro-y` 命中 Bound;愈合前窗口里
    ///    的旧别名 `kaya/ds-multi` 命中 X 的目录行但 anthropic 族无切片
    ///    → RejectFamily(fail-closed 400,不错路由到别的模型)。
    #[test]
    fn legacy_alias_continuity_non_first_slice_binding() {
        assert_no_agent_home_override();
        use kaya_core::gateway::pipeline::{resolve_alias_route, AliasResolution};
        let t = tempfile::tempdir().unwrap();
        let library = r#"{
            "version": 1,
            "entries": [
                { "id": "m_cccc0003", "name": "ds", "slug": "ds-multi",
                  "chat": { "base_url": "https://api.deepseek.com/v1", "model": "ds-chat-x", "thinking": "auto" },
                  "anthropic": { "base_url": "https://api.deepseek.com/anthropic", "model": "ds-anthro-y" } }
            ],
            "bindings": { "claude-code": { "entry_id": "m_cccc0003", "via_gateway": true } }
        }"#;
        let store = write_library(t.path(), library);
        let legacy = t.path().join(".kaya").join("agent-providers.json");
        let mut keys = FakeKeys(StdHashMap::from([(
            model_library::api_key_name("m_cccc0003"),
            "sk-multi".to_string(),
        )]));
        // 迁移前已 apply 的网关形态配置(v1 口径:slug → kaya/<slug>)。
        crate::agent_config::apply_config(
            "claude-code",
            t.path(),
            &crate::agent_config::ModelConfigApplyArgs {
                base_url: "http://127.0.0.1:19737".into(),
                api_key: "kayagw_claude-code_0123456789abcdef".into(),
                model: "kaya/ds-multi".into(),
                clear_api_key: false,
                catalog_models: Vec::new(),
                default_alias: String::new(),
                claude_api_key_snapshot: None,

                managed_keys_restorable: true,
                replace_models: false,
                takeover_entries: None,
                model_display: None,
                enabled_providers_supported: false,
                codex_base_takeover: false,
            },
        )
        .unwrap();
        let mut cfg = GatewayConfig {
            port: 19737,
            ..GatewayConfig::default()
        };
        cfg.tokens.insert(
            "claude-code".to_string(),
            "kayagw_claude-code_0123456789abcdef".to_string(),
        );
        config::save_config(t.path(), &cfg).unwrap();
        let gw = agent_model_sync::GatewaySnapshot {
            enabled: true,
            port: 19737,
            claude_direct: false,
            tokens: StdHashMap::from([(
                "claude-code".to_string(),
                "kayagw_claude-code_0123456789abcdef".to_string(),
            )]),
            ..agent_model_sync::GatewaySnapshot::default()
        };

        // 第一步:ForeignOwned 跑漏斗 = 只迁移不收敛(先验迁移产物)。
        let out = model_library::run_library_op(
            &store,
            &legacy,
            t.path(),
            model_library::LibraryOp::List,
            &mut keys,
            &agent_model_sync::GatewaySyncMode::ForeignOwned,
        );
        assert!(out.result.is_ok(), "{:?}", out.result);
        let store_map = model_library::load_library(&store).unwrap();
        let providers = model_library::providers_of(&store_map).unwrap();
        assert_eq!(providers.len(), 1, "迁移应产出恰好一个 provider");
        let provider = &providers[0];
        assert_eq!(provider.legacy_entry_id.as_deref(), Some("m_cccc0003"));
        assert_eq!(provider.models.len(), 2);
        // 首模型(chat → anthropic → openai 优先级)继承 entry slug;
        // 非首切片由库级 backfill 按 model id 派生。
        assert_eq!(provider.models[0].id, "ds-chat-x");
        assert_eq!(provider.models[0].slug.as_deref(), Some("ds-multi"));
        assert_eq!(provider.models[1].id, "ds-anthro-y");
        assert_eq!(provider.models[1].slug.as_deref(), Some("ds-anthro-y"));
        let bindings = model_library::bindings_detail_of(&store_map);
        let binding = bindings.get("claude-code").unwrap().clone();
        assert!(!binding.legacy, "迁移应把绑定改写成新形状: {binding:?}");
        assert_eq!(binding.provider_id, provider.id);
        assert_eq!(binding.model_id.as_deref(), Some("ds-anthro-y"));

        // drift 判 Managed 自愈,不是冲突(磁盘配置仍是 gateway 形状)。
        assert!(
            !agent_model_sync::is_drift_conflict(
                "claude-code",
                t.path(),
                &binding,
                &providers,
                &mut keys,
                Some(&gw),
            ),
            "非首切片绑定的别名切换不得判冲突"
        );
        // expected_form 重算的别名 = backfill 后的 slug 形态
        // `kaya/ds-anthro-y`(与迁移前的 `kaya/ds-multi` 不同 —— 别名
        // 连续性缺口的愈合方向)。
        let (p, m) =
            agent_model_sync::resolve_binding_target(&binding, "claude-code", &providers).unwrap();
        let ready: std::collections::HashSet<String> = [p.id.clone()].into_iter().collect();
        let rows = agent_model_sync::project_catalog_rows(
            &providers,
            "claude-code",
            &p.id,
            &m.id,
            &agent_model_sync::CredentialGate::authoritative(&ready),
            false,
        );
        let args = match agent_model_sync::expected_form(
            "claude-code",
            p,
            m,
            Some("sk-multi".to_string()),
            false,
            Some(&gw),
            Some(true),
            rows,
        )
        .unwrap()
        {
            agent_model_sync::ExpectedForm::Gateway(a) => a,
            agent_model_sync::ExpectedForm::Revoke => panic!("应收敛网关形态"),
        };
        assert_eq!(args.model, "kaya/ds-anthro-y");

        // 第二步:Active 收敛 —— 别名不连续 ⇒ 愈合写(写后配置带新别名)。
        let pre_text = agent_config_text(t.path(), "claude-code");
        assert!(
            pre_text.contains("kaya/ds-multi"),
            "fixture 前提: {pre_text}"
        );
        let out = model_library::run_library_op(
            &store,
            &legacy,
            t.path(),
            model_library::LibraryOp::List,
            &mut keys,
            &agent_model_sync::GatewaySyncMode::Active(gw),
        );
        assert!(out.result.is_ok(), "{:?}", out.result);
        let healed = agent_config_text(t.path(), "claude-code");
        assert_ne!(healed, pre_text, "别名切换必须落一次愈合写");
        assert!(healed.contains("kaya/ds-anthro-y"), "{healed}");
        assert!(!healed.contains("kaya/ds-multi"), "{healed}");

        // 第三步:网关快照 —— 新别名 Bound;旧别名跨族 fail-closed。
        let (snap, notes) = build_route_snapshot(
            t.path(),
            &store,
            ScrubLevel::Balanced,
            &mut keys,
            &StdHashMap::new(),
        )
        .unwrap();
        assert_eq!(notes, SnapshotNotes::default(), "{notes:?}");
        let bound = snap.routes.get("claude-code").unwrap();
        assert_eq!(bound.model, "ds-anthro-y");
        assert_eq!(bound.alias, "ds-anthro-y");
        assert!(matches!(
            resolve_alias_route(
                bound,
                &snap.catalog,
                br#"{"model":"kaya/ds-anthro-y","messages":[]}"#,
                Protocol::Anthropic,
            ),
            AliasResolution::Bound
        ));
        assert!(
            matches!(
                resolve_alias_route(
                    bound,
                    &snap.catalog,
                    br#"{"model":"kaya/ds-multi","messages":[]}"#,
                    Protocol::Anthropic,
                ),
                AliasResolution::RejectProtocol
            ),
            "愈合前窗口:旧别名命中 X 但 X 无 anthropic 切片,必须 400 而非错路由"
        );
    }

    // ── 启停(tempdir home,端口 0 = OS 分配;不触 keychain / 真实 HOME)──

    fn test_state(home: &Path, variant: &str) -> GatewayTauriState {
        GatewayTauriState::new(home.to_path_buf(), variant.to_string())
    }

    #[test]
    fn gateway_usage_deployment_comes_from_bundle_identifier() {
        for (identifier, expected) in [
            ("com.kaya", "cn"),
            ("com.kaya.dev", "cn"),
            ("com.kaya.intl", "intl"),
            ("com.kaya.intl.dev", "intl"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let state = test_state(dir.path(), identifier);
            assert_eq!(state.core.usage_deployment().as_str(), expected);
        }
    }

    #[test]
    fn gateway_state_uses_desktop_package_version() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        assert_eq!(state.core.app_version(), env!("CARGO_PKG_VERSION"));
    }

    /// review I(登出被复活):慢的旧 push 在更晚的 push 开跑后必须放弃
    /// swap —— 否则「读库 → 网络 refresh → swap」窗口里用户登出,旧视图
    /// 会把已撤销的 oauth bearer 装回网关内存。
    #[test]
    fn stale_push_does_not_overwrite_newer_snapshot() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        let stale_epoch = state.begin_push();
        // 期间更晚的 push 开跑(同步路径在 logout 后立即执行)。
        let fresh_epoch = state.begin_push();

        let mut stale = RouteSnapshot::default();
        stale.scrub_level = ScrubLevel::Strict;
        assert!(
            !state.swap_if_current(stale_epoch, stale),
            "旧代际必须被丢弃"
        );
        assert_eq!(
            state.core.snapshot().scrub_level,
            ScrubLevel::Minimal,
            "旧视图不得写入快照"
        );

        let mut fresh = RouteSnapshot::default();
        fresh.scrub_level = ScrubLevel::Strict;
        assert!(
            state.swap_if_current(fresh_epoch, fresh),
            "最新代际必须生效"
        );
        assert_eq!(state.core.snapshot().scrub_level, ScrubLevel::Strict);
    }

    /// 无变化重推(纯外部访问开关 / 重复 List)必须保持同代:不递增
    /// revision,因此不撤销在途 consumer 授权;真实路由变化仍整代替换。
    #[test]
    fn identical_repush_keeps_snapshot_generation() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        let mut snap = RouteSnapshot::default();
        snap.routes.insert(
            "kimi-code".to_string(),
            EntryRoute {
                base_url: "https://upstream.example".to_string(),
                model: "m1".to_string(),
                session_fallback: Some("fallback-a".to_string()),
                ..EntryRoute::default()
            },
        );
        assert!(state.swap_if_current(state.begin_push(), snap.clone()));
        let revision = state.core.snapshot_revision();

        // 重新装配:路由身份逐字相同,仅装配期随机指纹重新铸。
        let mut reassembled = snap.clone();
        reassembled
            .routes
            .get_mut("kimi-code")
            .expect("route")
            .session_fallback = Some("fallback-b".to_string());
        assert!(state.swap_if_current(state.begin_push(), reassembled));
        assert_eq!(
            state.core.snapshot_revision(),
            revision,
            "无变化重推不得递增 revision(否则在途 consumer 授权被撤销)"
        );

        let mut changed = snap.clone();
        changed.routes.get_mut("kimi-code").expect("route").base_url =
            "https://changed.example".to_string();
        assert!(state.swap_if_current(state.begin_push(), changed));
        assert!(state.core.snapshot_revision() > revision);
    }

    fn staged_fixture(state: &GatewayTauriState) -> StagedRouteSnapshot {
        StagedRouteSnapshot {
            push: state.begin_push(),
            snapshot: state.core.snapshot().as_ref().clone(),
            notes: SnapshotNotes::default(),
        }
    }

    async fn finish_fixture_enable(
        state: &GatewayTauriState,
        cfg: GatewayConfig,
    ) -> Result<(), String> {
        finish_enable(state, cfg, || {
            std::future::ready(Ok(Some(staged_fixture(state))))
        })
        .await
    }

    #[tokio::test]
    async fn exit_rejects_already_bound_gateway_listener() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        // 默认开启迁移已完成，模拟用户从持久化的关闭状态手动启用。
        state.update_config(disable_gateway_config).1.unwrap();
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        let staged = staged_fixture(&state);
        let listener = bind_gateway_listener(0).await.unwrap();
        let port = listener.port();
        assert!(!state.begin_exit_writeback());
        assert!(!status_of(&state).running);

        assert_eq!(
            publish_listener(&state, staged, listener).unwrap_err(),
            GATEWAY_EXITING
        );
        assert!(!status_of(&state).running);
        let persisted = config::load_config(t.path());
        assert!(!persisted.enabled);
        assert_eq!(persisted, cfg);
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn exit_detaches_running_gateway_and_preserves_restart_intent() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        state.update_config(|cfg| cfg.port = 0).1.unwrap();
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        finish_fixture_enable(&state, cfg).await.unwrap();
        let staged = staged_fixture(&state);
        let before = config::load_config(t.path());

        assert!(state.begin_exit_writeback());

        let status = status_of(&state);
        assert!(status.app_enabled);
        assert!(!status.running);
        assert!(!state.swap_if_current(staged.push, staged.snapshot));
        assert!(matches!(
            state.sync_gateway_snapshot(),
            agent_model_sync::GatewaySyncMode::Disabled
        ));
        assert_eq!(config::load_config(t.path()), before);
        assert_eq!(config::current_owner(t.path()).unwrap().port, before.port);
        assert!(!state.begin_exit_writeback());
    }

    #[tokio::test]
    async fn exit_takes_over_revocation_after_disable_detaches_gateway() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        state.update_config(|cfg| cfg.port = 0).1.unwrap();
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        finish_fixture_enable(&state, cfg).await.unwrap();

        disable_listener(&state).await.unwrap();
        assert!(!status_of(&state).running);

        assert!(state.begin_exit_writeback());
        assert!(!config::load_config(t.path()).enabled);
        state.complete_disabled_reconciliation().unwrap();
        assert!(config::current_owner(t.path()).is_some());
        assert!(!state.begin_exit_writeback());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn boot_failure_rollback_cannot_clear_restart_intent_after_exit() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        state
            .update_config(|cfg| {
                cfg.enabled = true;
                cfg.port = 0;
            })
            .1
            .unwrap();
        let reconciled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reconciled_flag = std::sync::Arc::clone(&reconciled);

        gateway_boot_with(
            &state,
            |_push| {
                assert!(!state.begin_exit_writeback());
                std::future::ready(Err("injected failure during exit".into()))
            },
            async move {
                reconciled_flag.store(true, Ordering::SeqCst);
            },
        )
        .await;

        assert!(config::load_config(t.path()).enabled);
        assert_eq!(config::load_config(t.path()).app_enabled, Some(true));
        assert!(!status_of(&state).running);
        assert!(!reconciled.load(Ordering::SeqCst));
        assert!(config::current_owner(t.path()).is_some());
    }

    fn oauth_fixture_snapshot() -> RouteSnapshot {
        let oauth = EntryRoute {
            provider_id: "oauth-provider".into(),
            auth: RouteAuth::Bearer,
            base_url: "https://chatgpt.com/backend-api/codex".into(),
            protocol: Some(Protocol::OpenAiResponses),
            oauth_preset_id: Some("openai-chatgpt".into()),
            upstream_flavor: Some(UpstreamFlavor::ChatgptResponses),
            api_key: Some("synthetic-access".into()),
            account_id: Some("synthetic-account".into()),
            oauth_bearer: true,
            ..EntryRoute::default()
        };
        let other = EntryRoute {
            provider_id: "api-provider".into(),
            auth: RouteAuth::Bearer,
            api_key: Some("synthetic-api-key".into()),
            ..EntryRoute::default()
        };
        RouteSnapshot::assemble(
            HashMap::from([
                ("codex".to_string(), oauth.clone()),
                ("opencode".to_string(), other),
            ]),
            HashMap::new(),
            HashMap::from([(
                "oauth-provider:model".to_string(),
                CatalogEntry {
                    routes: [(Protocol::OpenAiResponses, oauth)].into(),
                    ..CatalogEntry::default()
                },
            )]),
            ScrubLevel::Minimal,
            false,
            config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
        )
    }

    fn cache_fixture_oauth_bundle(
        runtime: &crate::provider_auth::AuthRuntime,
        route: &EntryRoute,
        token: &str,
    ) {
        runtime.store_bundle(
            &route.provider_id,
            kaya_core::oauth::OAuthTokenBundle {
                access_token: token.into(),
                refresh_token: "synthetic-refresh-token".into(),
                expires_at: i64::MAX,
                device_id: "synthetic-device".into(),
                account_id: route.account_id.clone(),
            },
        );
    }

    #[test]
    fn oauth_401_refreshes_cannot_discard_other_providers_key_removal() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        let runtime = crate::provider_auth::AuthRuntime::new();
        let current = oauth_fixture_snapshot();
        let oauth = current.routes["codex"].clone();
        state.core.swap_snapshot(current);
        cache_fixture_oauth_bundle(&runtime, &oauth, "synthetic-refreshed");

        // 两个针对同一旧 bearer 的 401 共用单飞结果，但各自完成重放准备。
        // 刻意让两次准备都落在普通快照的装配和提交之间。
        for _ in 0..2 {
            let mut staged = staged_fixture(&state);
            {
                let route = staged.snapshot.routes.get_mut("opencode").unwrap();
                route.api_key = None;
                route.auth = RouteAuth::Passthrough;
            }
            let _ = finish_gateway_oauth_refresh(
                &runtime,
                &oauth,
                crate::provider_auth::ResolvedBearer {
                    token: "synthetic-refreshed".into(),
                    account_id: oauth.account_id.clone(),
                },
            )
            .unwrap();
            if staged.commit_live(&state).unwrap() {
                break;
            }
        }

        assert!(state.core.snapshot().routes["opencode"].api_key.is_none());
    }

    #[test]
    fn route_publication_keeps_oauth_rotation_only_inside_the_original_authority() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        let baseline = oauth_fixture_snapshot();
        state.core.swap_snapshot(baseline.clone());
        let mut staged = staged_fixture(&state);

        let mut new_model = baseline.catalog["oauth-provider:model"].clone();
        new_model.model_id = "new-model".into();
        new_model.routes.values_mut().for_each(|route| {
            route.model = "new-model".into();
            route.route_id = "oauth-provider:new-model".into();
        });
        staged
            .snapshot
            .catalog
            .insert("oauth-provider:new-model".into(), new_model);
        let fixture = &baseline.routes["codex"];
        for (label, route) in [
            (
                "other-preset",
                EntryRoute {
                    oauth_preset_id: Some("other-preset".into()),
                    ..fixture.clone()
                },
            ),
            (
                "other-account",
                EntryRoute {
                    account_id: Some("other-account".into()),
                    ..fixture.clone()
                },
            ),
            (
                "other-endpoint",
                EntryRoute {
                    base_url: "https://different.example".into(),
                    ..fixture.clone()
                },
            ),
            (
                "other-adapter",
                EntryRoute {
                    adapter: Some(AdapterKind::ChatToResponses),
                    ..fixture.clone()
                },
            ),
        ] {
            staged.snapshot.routes.insert(label.into(), route);
        }
        let mut current = baseline.clone();
        current.routes.get_mut("codex").unwrap().api_key = Some("synthetic-new-access".into());
        current
            .catalog
            .get_mut("oauth-provider:model")
            .unwrap()
            .routes
            .get_mut(&Protocol::OpenAiResponses)
            .unwrap()
            .api_key = Some("synthetic-new-access".into());
        state.core.swap_snapshot(current);

        assert!(staged.commit_live(&state).unwrap());

        let live = state.core.snapshot();
        assert!(live.routes["codex"].api_key.as_deref() == Some("synthetic-new-access"));
        assert!(
            live.catalog["oauth-provider:new-model"].routes[&Protocol::OpenAiResponses]
                .api_key
                .as_deref()
                == Some("synthetic-new-access")
        );
        for label in [
            "other-preset",
            "other-account",
            "other-endpoint",
            "other-adapter",
        ] {
            assert!(
                live.routes[label].api_key.as_deref() == Some("synthetic-access"),
                "{label}"
            );
        }
    }

    #[test]
    fn route_publication_cannot_reinstall_oauth_expired_after_assembly() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        let current = oauth_fixture_snapshot();
        let oauth = current.routes["codex"].clone();
        state.core.swap_snapshot(current);
        let mut staged = staged_fixture(&state);
        staged.snapshot.routes.get_mut("opencode").unwrap().api_key = None;
        state.core.revoke_provider_oauth(&oauth.provider_id);

        assert!(staged.commit_live(&state).unwrap());

        let live = state.core.snapshot();
        assert!(live.routes["codex"].api_key.is_none());
        assert!(live.routes["codex"].account_id.is_none());
        assert!(
            live.catalog["oauth-provider:model"].routes[&Protocol::OpenAiResponses]
                .api_key
                .is_none()
        );
        assert!(live.routes["opencode"].api_key.is_none());
    }

    #[test]
    fn route_publication_keeps_new_cached_bearer_after_older_live_bearer_is_cleared() {
        let runtime = crate::provider_auth::AuthRuntime::new();
        let baseline = oauth_fixture_snapshot();
        let mut live = baseline.clone();
        live.routes.get_mut("codex").unwrap().clear_oauth_bearer();
        live.catalog
            .get_mut("oauth-provider:model")
            .unwrap()
            .routes
            .get_mut(&Protocol::OpenAiResponses)
            .unwrap()
            .clear_oauth_bearer();
        let mut staged = baseline.clone();
        let route = staged.routes.get_mut("codex").unwrap();
        route.api_key = Some("synthetic-next-access".into());
        cache_fixture_oauth_bundle(&runtime, route, "synthetic-next-access");

        reconcile_staged_oauth(&baseline, &live, &mut staged, &runtime);

        assert!(staged.routes["codex"].api_key.as_deref() == Some("synthetic-next-access"));
        assert!(staged.routes["codex"].account_id.as_deref() == Some("synthetic-account"));
    }

    #[test]
    fn route_publication_clears_preloaded_bearer_marked_expired_before_route_cas() {
        let runtime = crate::provider_auth::AuthRuntime::new();
        let baseline = oauth_fixture_snapshot();
        let mut staged = baseline.clone();
        let route = staged.routes.get_mut("codex").unwrap();
        route.api_key = Some("synthetic-rejected-access".into());
        cache_fixture_oauth_bundle(&runtime, route, "synthetic-rejected-access");
        runtime.mark_expired(&route.provider_id);

        reconcile_staged_oauth(&baseline, &baseline, &mut staged, &runtime);

        assert!(staged.routes["codex"].api_key.is_none());
        assert!(staged.routes["codex"].account_id.is_none());
    }

    #[test]
    fn route_publication_clears_older_bearer_from_new_slice_after_provider_expires() {
        let runtime = crate::provider_auth::AuthRuntime::new();
        let baseline = oauth_fixture_snapshot();
        let oauth = &baseline.routes["codex"];
        let mut staged = baseline.clone();
        staged.routes.insert(
            "new-slice".into(),
            EntryRoute {
                protocol: Some(Protocol::OpenAiChat),
                adapter: Some(AdapterKind::ChatToResponses),
                ..oauth.clone()
            },
        );
        let mut live = baseline.clone();
        live.routes.get_mut("codex").unwrap().clear_oauth_bearer();
        live.catalog
            .get_mut("oauth-provider:model")
            .unwrap()
            .routes
            .get_mut(&Protocol::OpenAiResponses)
            .unwrap()
            .clear_oauth_bearer();
        cache_fixture_oauth_bundle(&runtime, oauth, "synthetic-rejected-newer-access");
        runtime.mark_expired(&oauth.provider_id);

        reconcile_staged_oauth(&baseline, &live, &mut staged, &runtime);

        assert!(staged.routes["new-slice"].api_key.is_none());
        assert!(staged.routes["new-slice"].account_id.is_none());
        assert!(staged.routes["opencode"].api_key.is_some());
    }

    #[test]
    fn route_publication_does_not_rebase_different_staged_token_on_older_live_rotation() {
        let runtime = crate::provider_auth::AuthRuntime::new();
        let baseline = oauth_fixture_snapshot();
        let mut live = baseline.clone();
        live.routes.get_mut("codex").unwrap().api_key = Some("synthetic-live-access".into());
        live.catalog
            .get_mut("oauth-provider:model")
            .unwrap()
            .routes
            .get_mut(&Protocol::OpenAiResponses)
            .unwrap()
            .api_key = Some("synthetic-live-access".into());
        let mut staged = baseline.clone();
        let route = staged.routes.get_mut("codex").unwrap();
        route.api_key = Some("synthetic-staged-access".into());
        cache_fixture_oauth_bundle(&runtime, route, "synthetic-latest-cache-access");

        reconcile_staged_oauth(&baseline, &live, &mut staged, &runtime);

        assert!(staged.routes["codex"].api_key.as_deref() == Some("synthetic-staged-access"));
    }

    #[tokio::test]
    async fn oauth_expiration_clears_old_slice_published_before_expiry_callback_takes_lock() {
        let t = tempfile::tempdir().unwrap();
        let state = Arc::new(test_state(t.path(), "kaya-test"));
        let runtime = Arc::new(crate::provider_auth::AuthRuntime::new());
        let baseline = oauth_fixture_snapshot();
        let mut current = baseline.clone();
        let rejected = current.routes.get_mut("codex").unwrap();
        rejected.api_key = Some("synthetic-rejected-newer-access".into());
        let rejected = rejected.clone();
        current
            .catalog
            .get_mut("oauth-provider:model")
            .unwrap()
            .routes
            .get_mut(&Protocol::OpenAiResponses)
            .unwrap()
            .api_key
            .clone_from(&rejected.api_key);
        cache_fixture_oauth_bundle(&runtime, &rejected, "synthetic-rejected-newer-access");
        state.core.swap_snapshot(current);
        let mut staged = baseline.clone();
        staged.routes.insert(
            "new-slice".into(),
            EntryRoute {
                protocol: Some(Protocol::OpenAiChat),
                adapter: Some(AdapterKind::ChatToResponses),
                ..baseline.routes["codex"].clone()
            },
        );
        let provider_id = rejected.provider_id.clone();
        let (prepared, wait_prepared) = std::sync::mpsc::channel();
        let publisher = std::thread::spawn({
            let state = Arc::clone(&state);
            let runtime = Arc::clone(&runtime);
            move || {
                state.core.swap_snapshot_reconciled(staged, |live, staged| {
                    reconcile_staged_oauth(&baseline, live, staged, &runtime);
                    assert!(
                        staged.routes["codex"].api_key.as_deref()
                            == Some("synthetic-rejected-newer-access")
                    );
                    assert!(staged.routes["new-slice"].api_key.is_some());
                    prepared.send(()).unwrap();
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while !runtime.is_expired(&provider_id) {
                        assert!(std::time::Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                })
            }
        });
        wait_prepared.recv_timeout(Duration::from_secs(5)).unwrap();
        state
            .mark_oauth_expired(
                &runtime,
                &rejected.provider_id,
                "synthetic-rejected-newer-access",
            )
            .await;
        publisher.join().unwrap();

        let live = state.core.snapshot();
        assert!(live.routes["new-slice"].api_key.is_none());
        assert!(live.routes["new-slice"].account_id.is_none());
        assert!(live.routes["opencode"].api_key.is_some());
    }

    #[tokio::test]
    async fn startup_retries_preload_invalidated_by_logout() {
        let t = tempfile::tempdir().unwrap();
        config::save_config(
            t.path(),
            &GatewayConfig {
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        let mut attempts = 0;
        finish_enable(&state, cfg, || {
            attempts += 1;
            let mut staged = staged_fixture(&state);
            if attempts == 1 {
                staged.snapshot = oauth_fixture_snapshot();
                assert!(matches!(
                    state.sync_gateway_snapshot(),
                    agent_model_sync::GatewaySyncMode::Disabled
                ));
                state.invalidate_oauth_routes("oauth-provider");
            } else {
                assert!(!status_of(&state).running, "过期预载不得启动监听");
            }
            std::future::ready(Ok(Some(staged)))
        })
        .await
        .unwrap();

        assert_eq!(attempts, 2);
        assert!(status_of(&state).running);
        assert!(state.core.snapshot().routes.is_empty());
        disable_listener(&state).await.unwrap();
    }

    #[tokio::test]
    async fn logout_clears_live_bearer_and_account_before_reconciliation() {
        let t = tempfile::tempdir().unwrap();
        config::save_config(
            t.path(),
            &GatewayConfig {
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        state.core.swap_snapshot(oauth_fixture_snapshot());
        finish_fixture_enable(&state, cfg).await.unwrap();
        let staged = staged_fixture(&state);

        state.invalidate_oauth_routes("oauth-provider");

        assert!(status_of(&state).running);
        assert!(!state.swap_if_current(staged.push, staged.snapshot));
        let snapshot = state.core.snapshot();
        for route in [
            &snapshot.routes["codex"],
            &snapshot.catalog["oauth-provider:model"].routes[&Protocol::OpenAiResponses],
        ] {
            assert_eq!(route.auth, RouteAuth::Passthrough);
            assert!(!route.oauth_bearer);
            assert!(route.api_key.is_none());
            assert!(route.account_id.is_none());
        }
        assert_eq!(
            snapshot.routes["opencode"].api_key.as_deref(),
            Some("synthetic-api-key")
        );
        disable_listener(&state).await.unwrap();
    }

    #[tokio::test]
    async fn enable_then_disable_round_trip() {
        let t = tempfile::tempdir().unwrap();
        // preferred 0 → OS 分配端口(并发测试零碰撞)。
        let cfg = GatewayConfig {
            port: 0,
            ..GatewayConfig::default()
        };
        config::save_config(t.path(), &cfg).unwrap();
        let state = test_state(t.path(), "kaya-test");

        let cfg = claim_for_enable(&state)
            .unwrap()
            .expect("first claim must be Some");
        finish_fixture_enable(&state, cfg).await.unwrap();
        let st = status_of(&state);
        assert!(st.app_enabled && st.running);
        assert!(!st.enabled);
        let port = st.port.expect("running must report port");
        assert!(port > 0);
        assert_eq!(state.live_port_mirror().load(Ordering::SeqCst), port);
        // 持久化:enabled + 实际端口写回。
        let cfg = config::load_config(t.path());
        assert!(cfg.listener_enabled());
        assert!(!cfg.enabled);
        assert_eq!(cfg.port, port);
        // owner 是本 variant,blocked_by 为空。
        assert!(st.blocked_by.is_none());
        // 幂等:已在跑 → claim_for_enable 回 None(调用方按成功处理)。
        assert!(claim_for_enable(&state).unwrap().is_none());
        assert_eq!(status_of(&state).port, Some(port));

        disable_listener(&state).await.unwrap();
        let st = status_of(&state);
        assert!(!st.app_enabled && !st.enabled && !st.running && st.port.is_none());
        assert_eq!(state.live_port_mirror().load(Ordering::SeqCst), 0);
        assert!(
            matches!(
                config::claim_owner(t.path(), "successor", port),
                OwnerClaim::BlockedBy { .. }
            ),
            "Agent 配置撤销完毕前仍持有 owner"
        );
        state.complete_disabled_reconciliation().unwrap();
        assert!(config::current_owner(t.path()).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn owner_release_allows_other_tokio_tasks_to_run() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        claim_gateway_owner(&state, 0).unwrap();
        let path = t.path().join(".kaya/gateway/owner.json");
        let (locked, lock_ready) = tokio::sync::oneshot::channel();
        let (unlock, unlock_requested) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = kaya_core::agents::config_lock::acquire(&path).unwrap();
            locked.send(()).unwrap();
            unlock_requested.recv().unwrap();
        });
        lock_ready.await.unwrap();

        let (started, release_started) = tokio::sync::oneshot::channel();
        let cleanup = tokio::spawn(async move {
            let _toggle = state.toggle_lock.lock().await;
            started.send(()).unwrap();
            state.release_owner()
        });
        release_started.await.unwrap();
        // 由另一个异步任务通知锁持有者。释放若堵住唯一的 worker，通知只能在超时后执行。
        tokio::spawn(async move { unlock.send(()).unwrap() })
            .await
            .unwrap();
        holder.join().unwrap();
        cleanup.await.unwrap().unwrap();
        assert!(config::current_owner(t.path()).is_none());
    }

    #[tokio::test]
    async fn disable_preserves_listener_and_owner_when_config_cannot_save() {
        let t = tempfile::tempdir().unwrap();
        let cfg = GatewayConfig {
            port: 0,
            ..GatewayConfig::default()
        };
        config::save_config(t.path(), &cfg).unwrap();
        let state = test_state(t.path(), "kaya-test");
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        finish_fixture_enable(&state, cfg).await.unwrap();
        let tmp_path = t.path().join(".kaya/gateway/config.json.tmp");
        std::fs::create_dir(&tmp_path).unwrap();

        assert!(disable_listener(&state).await.is_err());
        let status = status_of(&state);
        assert!(status.app_enabled && status.running);
        assert_eq!(
            state.live_port_mirror().load(Ordering::SeqCst),
            status.port.unwrap()
        );
        assert_eq!(
            config::current_owner(t.path()).unwrap().port,
            status.port.unwrap()
        );

        std::fs::remove_dir(tmp_path).unwrap();
        disable_listener(&state).await.unwrap();
    }

    #[tokio::test]
    async fn disable_invalidates_in_flight_route_snapshot() {
        let t = tempfile::tempdir().unwrap();
        config::save_config(
            t.path(),
            &GatewayConfig {
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        finish_fixture_enable(&state, cfg).await.unwrap();
        let staged = staged_fixture(&state);

        disable_listener(&state).await.unwrap();

        assert!(!state.swap_if_current(staged.push, staged.snapshot));
        assert!(state.begin_live_push().is_none());
    }

    #[tokio::test]
    async fn startup_save_failure_keeps_owner_for_boot_reconciliation() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        state
            .update_config(|cfg| {
                cfg.enabled = true;
                cfg.port = 0;
            })
            .1
            .unwrap();
        claim_gateway_owner(&state, 0).unwrap();
        let cfg = prepare_for_enable(&state).unwrap();
        let blocked_write = t.path().join(".kaya/gateway/config.json.tmp");
        std::fs::create_dir(&blocked_write).unwrap();

        assert!(start_listener(&state, cfg, || std::future::ready(Ok(Some(
            staged_fixture(&state)
        ))))
        .await
        .is_err());
        assert!(!status_of(&state).running);
        assert!(matches!(
            config::claim_owner(t.path(), "successor", 0),
            OwnerClaim::BlockedBy { .. }
        ));

        std::fs::remove_dir(blocked_write).unwrap();
        assert!(config::load_config(t.path()).enabled);
        state.complete_disabled_reconciliation().unwrap();
        assert!(config::load_config(t.path()).enabled);
        assert!(matches!(
            config::claim_owner(t.path(), "successor", 0),
            OwnerClaim::Acquired
        ));
    }

    #[test]
    fn scrub_status_reads_committed_configuration_after_owner_change() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        assert_eq!(status_of(&state).scrub_level, "strict");
        let mut cfg = config::load_config(t.path());
        cfg.scrub_level = Some("aggressive".into());
        config::save_config(t.path(), &cfg).unwrap();
        assert_eq!(status_of(&state).scrub_level, "aggressive");
    }

    #[test]
    fn enable_retries_after_token_key_is_repaired() {
        let t = tempfile::tempdir().unwrap();
        let key = config::token_key(t.path()).unwrap();
        let path = t.path().join(".kaya/gateway/token.key");
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, "broken key").unwrap();
        let state = test_state(t.path(), "kaya-test");

        assert!(claim_for_enable(&state).unwrap_err().contains("token.key"));
        assert!(config::current_owner(t.path()).is_none());

        std::fs::write(path, original).unwrap();
        assert!(claim_for_enable(&state).unwrap().is_some());
        let sample = "key sk-abcdefghijklmnop";
        let (expected, _) = Tokenizer::new(key, Vec::new())
            .tokenize(sample, ScrubLevel::Minimal)
            .unwrap();
        let (actual, _) = state
            .core
            .tokenizer()
            .lock()
            .tokenize(sample, ScrubLevel::Minimal)
            .unwrap();
        assert_ne!(expected, sample);
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn saved_policy_applies_to_running_gateway_without_rebuilding_routes() {
        let t = tempfile::tempdir().unwrap();
        config::save_config(
            t.path(),
            &GatewayConfig {
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        let claude_token = cfg.tokens["claude-code"].clone();
        let mut previous = oauth_fixture_snapshot();
        previous
            .routes
            .insert("claude-code".into(), EntryRoute::default());
        previous
            .tokens
            .insert(claude_token.clone(), "claude-code".into());
        state.core.swap_snapshot(previous);
        finish_fixture_enable(&state, cfg).await.unwrap();
        let stale = staged_fixture(&state);

        let change = |cfg: &mut GatewayConfig| {
            cfg.scrub_level = Some("aggressive".into());
            cfg.strict_unknown = true;
            cfg.stream_idle_timeout_secs = Some(300);
            cfg.claude_direct = true;
        };
        let temp_config = t.path().join(".kaya/gateway/config.json.tmp");
        std::fs::create_dir(&temp_config).unwrap();
        assert!(state.update_config(change).1.is_err());
        assert!(state.push_is_current(stale.push.epoch));
        assert_eq!(state.core.snapshot().scrub_level, ScrubLevel::Minimal);
        assert!(state.core.snapshot().tokens.contains_key(&claude_token));
        std::fs::remove_dir(temp_config).unwrap();
        state.update_config(change).1.unwrap();

        let snapshot = state.core.snapshot();
        assert_eq!(snapshot.scrub_level, ScrubLevel::Strict);
        assert!(snapshot.strict_unknown);
        assert_eq!(snapshot.stream_idle_timeout_secs, 300);
        assert!(!snapshot.routes.contains_key("claude-code"));
        assert!(!snapshot.tokens.contains_key(&claude_token));
        assert_eq!(
            snapshot.routes["codex"].api_key.as_deref(),
            Some("synthetic-access")
        );
        assert!(!state.swap_if_current(stale.push, stale.snapshot));
        disable_listener(&state).await.unwrap();
    }

    #[tokio::test]
    async fn live_route_reload_keeps_policy_saved_during_assembly() {
        let t = tempfile::tempdir().unwrap();
        config::save_config(
            t.path(),
            &GatewayConfig {
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        finish_fixture_enable(&state, cfg).await.unwrap();
        let staged = StagedRouteSnapshot {
            push: state.begin_live_push().unwrap(),
            snapshot: oauth_fixture_snapshot(),
            notes: SnapshotNotes::default(),
        };

        state
            .update_config(|cfg| {
                cfg.scrub_level = Some("aggressive".into());
                cfg.strict_unknown = true;
                cfg.stream_idle_timeout_secs = Some(275);
            })
            .1
            .unwrap();
        state
            .update_config(|cfg| cfg.strict_unknown = true)
            .1
            .unwrap();

        assert!(
            staged.commit_live(&state).unwrap(),
            "策略保存不得丢弃路由重载"
        );
        let current = state.core.snapshot();
        assert_eq!(
            current.routes["codex"].api_key.as_deref(),
            Some("synthetic-access")
        );
        assert_eq!(current.scrub_level, ScrubLevel::Strict);
        assert!(current.strict_unknown);
        assert_eq!(current.stream_idle_timeout_secs, 275);
        disable_listener(&state).await.unwrap();
    }

    #[tokio::test]
    async fn startup_uses_policy_saved_after_routes_were_assembled() {
        let t = tempfile::tempdir().unwrap();
        config::save_config(
            t.path(),
            &GatewayConfig {
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        let mut attempts = 0;
        finish_enable(&state, cfg, || {
            attempts += 1;
            let staged = staged_fixture(&state);
            state
                .update_config(|cfg| cfg.stream_idle_timeout_secs = Some(145 + attempts))
                .1
                .unwrap();
            std::future::ready(Ok(Some(staged)))
        })
        .await
        .unwrap();

        assert_eq!(attempts, 1);
        assert_eq!(state.core.snapshot().stream_idle_timeout_secs, 146);
        disable_listener(&state).await.unwrap();
    }

    #[tokio::test]
    async fn startup_retries_a_list_migration_and_accepts_the_next_unchanged_list() {
        let t = tempfile::tempdir().unwrap();
        config::save_config(
            t.path(),
            &GatewayConfig {
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");
        let store = write_library(t.path(), r#"{"version":1,"entries":[],"bindings":{}}"#);
        let legacy = t.path().join("no-legacy-library.json");
        let mut keys = FakeKeys(StdHashMap::new());
        let cfg = claim_for_enable(&state).unwrap().unwrap();
        let mut attempts = 0;
        finish_enable(&state, cfg, || {
            attempts += 1;
            let staged = staged_fixture(&state);
            let out = model_library::run_library_op_with_mode(
                &store,
                &legacy,
                t.path(),
                model_library::LibraryOp::List,
                &mut keys,
                || state.sync_gateway_snapshot(),
            );
            assert!(out.result.is_ok());
            state.route_reconciliation_needed(out.route_inputs_changed);
            std::future::ready(Ok(Some(staged)))
        })
        .await
        .unwrap();

        assert_eq!(attempts, 2);
        assert!(state.route_reconciliation_needed(false));
        disable_listener(&state).await.unwrap();
    }

    #[tokio::test]
    async fn claude_flag_sync_runs_even_when_a_bound_credential_refresh_fails() {
        let sync_count = std::cell::Cell::new(0);
        let result = finish_claude_flag_change(
            Some(true),
            std::future::ready(Err("injected credential read failure".into())),
            async { sync_count.set(sync_count.get() + 1) },
        )
        .await;

        assert_eq!(result.unwrap_err(), "injected credential read failure");
        assert_eq!(sync_count.get(), 1, "Claude 配置仍需按已提交的模式对账");

        finish_claude_flag_change(Some(true), std::future::ready(Ok(())), async {
            sync_count.set(sync_count.get() + 1);
        })
        .await
        .unwrap();
        assert_eq!(sync_count.get(), 2, "同值重试也必须对账");

        finish_claude_flag_change(
            None,
            async { panic!("只修改其它标志时不应刷新路由") },
            async { panic!("只修改其它标志时不应同步 Agent") },
        )
        .await
        .unwrap();
    }

    #[test]
    fn successor_enable_uses_the_new_owners_persisted_token_map() {
        let t = tempfile::tempdir().unwrap();
        let old_map = vec![("old fixture".into(), "token_old_fixture".into())];
        config::save_user_token_map(t.path(), &old_map).unwrap();
        let state = test_state(t.path(), "kaya-test");
        assert!(matches!(
            config::claim_owner(t.path(), "other", 19737),
            OwnerClaim::Acquired
        ));
        let new_map = vec![("current fixture".into(), "token_current_fixture".into())];
        config::save_user_token_map(t.path(), &new_map).unwrap();
        config::release_owner(t.path(), "other").unwrap();

        assert!(claim_for_enable(&state).unwrap().is_some());
        let tokenizer = state.core.tokenizer();
        assert_eq!(
            tokenizer.lock().restore_entries().unwrap(),
            vec![(
                "token_current_fixture".to_string(),
                "current fixture".to_string()
            ),]
        );
        config::release_owner(t.path(), "kaya-test").unwrap();
    }

    #[test]
    fn rejected_token_map_leaves_config_and_runtime_map_unchanged_and_releases_owner() {
        let t = tempfile::tempdir().unwrap();
        let old_map = vec![("old fixture".into(), "token_old_fixture".into())];
        config::save_user_token_map(t.path(), &old_map).unwrap();
        let state = test_state(t.path(), "kaya-test");
        let before = config::load_config(t.path());
        let conflict = vec![
            ("new fixture".into(), "token_conflicting_fixture".into()),
            (
                "different fixture".into(),
                "token_conflicting_fixture".into(),
            ),
        ];
        config::save_user_token_map(t.path(), &conflict).unwrap();

        assert!(claim_for_enable(&state).is_err());
        assert!(config::current_owner(t.path()).is_none());
        assert_eq!(config::load_config(t.path()), before);
        let tokenizer = state.core.tokenizer();
        assert_eq!(
            tokenizer.lock().restore_entries().unwrap(),
            vec![("token_old_fixture".to_string(), "old fixture".to_string()),]
        );
        assert!(matches!(
            config::claim_owner(t.path(), "successor", 19737),
            OwnerClaim::Acquired
        ));
    }

    #[test]
    fn enable_rejects_malformed_token_map_and_applies_repair() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        let before = config::load_config(t.path());
        let path = t.path().join(".kaya/gateway/token-map.json");
        std::fs::write(&path, br#"{"truth":"private fixture"}"#).unwrap();

        assert_eq!(
            claim_for_enable(&state).unwrap_err(),
            "gateway_token_map_load_failed"
        );
        assert!(config::current_owner(t.path()).is_none());
        assert_eq!(config::load_config(t.path()), before);
        assert!(!status_of(&state).running);

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            claim_for_enable(&state).unwrap_err(),
            "gateway_token_map_load_failed"
        );
        assert!(config::current_owner(t.path()).is_none());
        std::fs::remove_dir(path).unwrap();

        config::save_user_token_map(
            t.path(),
            &[("private fixture".into(), "token_repaired_fixture".into())],
        )
        .unwrap();
        assert!(claim_for_enable(&state).unwrap().is_some());
        let (body, _) = state
            .core
            .tokenizer()
            .lock()
            .tokenize("private fixture", ScrubLevel::Minimal)
            .unwrap();
        assert_eq!(body, "token_repaired_fixture");
        config::release_owner(t.path(), "kaya-test").unwrap();
    }

    #[tokio::test]
    async fn token_map_editor_get_reports_corruption() {
        let t = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        app.manage(test_state(t.path(), "kaya-test"));
        assert!(gateway_token_map_get(app.state()).await.unwrap().is_empty());

        let path = t.path().join(".kaya/gateway/token-map.json");
        std::fs::write(path, br#"{"truth":"private fixture"}"#).unwrap();
        assert_eq!(
            gateway_token_map_get(app.state()).await.unwrap_err(),
            "gateway_token_map_load_failed"
        );
    }

    #[tokio::test]
    async fn enable_blocked_by_live_foreign_variant() {
        let t = tempfile::tempdir().unwrap();
        let cfg = GatewayConfig {
            port: 0,
            ..GatewayConfig::default()
        };
        config::save_config(t.path(), &cfg).unwrap();
        // 异 variant 先认领(pid = 本进程,活着)。
        match config::claim_owner(t.path(), "kaya-cli", 19737) {
            OwnerClaim::Acquired => {}
            other => panic!("first claim must succeed, got {other:?}"),
        }
        let state = test_state(t.path(), "kaya-test");
        // M3:claim 是先于快照推送的第一段,被阻塞时在这里即 Err ——
        // 之后没有任何 keychain I/O(push_route_snapshot 根本不会被调)。
        let err = claim_for_enable(&state).unwrap_err();
        assert!(
            err.starts_with("gateway_owner_blocked:"),
            "sentinel 前缀供前端本地化: {err}"
        );
        assert!(err.contains("kaya-cli"));
        let st = status_of(&state);
        assert!(!st.running);
        assert_eq!(st.blocked_by.as_deref(), Some("kaya-cli"));
    }

    #[tokio::test]
    async fn enable_serve_failure_releases_owner() {
        let t = tempfile::tempdir().unwrap();
        // 占住 preferred 起的全部顺延端口(+20),serve 必失败。
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let preferred = probe.local_addr().unwrap().port();
        drop(probe);
        let mut holders = Vec::new();
        for i in 0..=20u16 {
            if let Some(p) = preferred.checked_add(i) {
                if let Ok(h) = std::net::TcpListener::bind(("127.0.0.1", p)) {
                    holders.push(h);
                }
            }
        }
        // 全部 21 个候选端口都占住才算有效 fixture,否则顺延会成功。
        if holders.len() < 21 {
            return; // 本机端口被占导致 fixture 凑不齐:跳过(不构成断言)
        }
        let cfg = GatewayConfig {
            port: preferred,
            ..GatewayConfig::default()
        };
        config::save_config(t.path(), &cfg).unwrap();
        let state = test_state(t.path(), "kaya-test");
        let cfg = claim_for_enable(&state).unwrap().expect("claim succeeds");
        let err = finish_fixture_enable(&state, cfg).await.unwrap_err();
        assert!(err.contains("端口顺延耗尽"), "{err}");
        assert!(
            config::current_owner(t.path()).is_none(),
            "启动失败必须释放 owner,否则一次失败把网关永久锁死"
        );
        assert!(!status_of(&state).running);
    }

    /// M1(T9 review 收口):toggle_lock 串行化 enable 全过程 —— 并发双击
    /// 恰好落一个监听、两个调用拿到同一端口;无锁时两次 serve 竞争,
    /// 后完成的句柄覆盖前一个,被顶掉的监听再无句柄可停(孤儿)。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_enable_is_serialized_by_toggle_lock() {
        let t = tempfile::tempdir().unwrap();
        let cfg = GatewayConfig {
            port: 0,
            ..GatewayConfig::default()
        };
        config::save_config(t.path(), &cfg).unwrap();
        let state = std::sync::Arc::new(test_state(t.path(), "kaya-test"));

        async fn enable_once(state: &GatewayTauriState) -> Option<u16> {
            let _toggle = state.toggle_lock.lock().await;
            if let Some(cfg) = claim_for_enable(state).unwrap() {
                finish_fixture_enable(state, cfg).await.unwrap();
            }
            status_of(state).port
        }

        let a = {
            let s = state.clone();
            tokio::spawn(async move { enable_once(&s).await })
        };
        let b = {
            let s = state.clone();
            tokio::spawn(async move { enable_once(&s).await })
        };
        let (pa, pb) = (a.await.unwrap(), b.await.unwrap());
        assert!(
            pa.is_some() && pa == pb,
            "双击必须收敛到同一监听: {pa:?} {pb:?}"
        );
        disable_listener(&state).await.unwrap();
        assert!(status_of(&state).port.is_none());
    }

    /// M2(T9 review 收口):写共享 config.json / 共享隐私档位的命令在
    /// 异 variant 持有时 fail-closed(sentinel 与 enable 同形,前端同一
    /// 处本地化);本 variant / stale owner 不拦。
    #[test]
    fn ensure_not_blocked_fail_closed_under_foreign_live_owner() {
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        // 无 owner → 放行。
        assert!(ensure_not_blocked(&state).is_ok());
        // 活着的异 variant(本进程 pid)→ 拦,sentinel 带 variant 名。
        match config::claim_owner(t.path(), "kaya-cli", 19737) {
            OwnerClaim::Acquired => {}
            other => panic!("first claim must succeed, got {other:?}"),
        }
        let err = ensure_not_blocked(&state).unwrap_err();
        assert_eq!(err, "gateway_owner_blocked:kaya-cli");
        // 本 variant 持有 → 放行(自己不算阻塞)。
        let own = test_state(t.path(), "kaya-cli");
        assert!(ensure_not_blocked(&own).is_ok());
    }

    /// 复审 Important-3(2026-10-14):disable 的 owner 闸 —— 未持有
    /// listener 且 owner 被活着的异 variant 持有时 fail-closed;本进程
    /// 真持有 listener(是 owner)时 disable 照常放行(fail-safe)。
    #[tokio::test]
    async fn disable_fail_closed_under_foreign_owner_but_not_when_running() {
        let t = tempfile::tempdir().unwrap();
        let cfg = GatewayConfig {
            port: 0,
            ..GatewayConfig::default()
        };
        config::save_config(t.path(), &cfg).unwrap();
        let state = test_state(t.path(), "kaya-test");
        // 无 owner、未在跑 → 放行(no-op disable 不构成威胁)。
        assert!(ensure_disable_allowed(&state).is_ok());
        // 活着的异 variant 持有 + 本进程无 listener → 拦(sentinel 同形)。
        match config::claim_owner(t.path(), "kaya-cli", 19737) {
            OwnerClaim::Acquired => {}
            other => panic!("first claim must succeed, got {other:?}"),
        }
        let err = ensure_disable_allowed(&state).unwrap_err();
        assert_eq!(err, "gateway_owner_blocked:kaya-cli");
        // 本进程真的启用网关(持有 listener = 是 owner)→ disable 放行。
        config::release_owner(t.path(), "kaya-cli").unwrap();
        let cfg = claim_for_enable(&state).unwrap().expect("claim succeeds");
        finish_fixture_enable(&state, cfg).await.unwrap();
        assert!(ensure_disable_allowed(&state).is_ok());
        disable_listener(&state).await.unwrap();
    }

    /// 复审 Important-4(2026-10-14):scrub 档位持久化 —— 构造即以
    /// config.json 的值为准(重启不回 Strict 默认);无字段回退默认。
    ///
    /// 2026-10-24(台账 2026-10-22 #88):迁移判据加了**机器级**的版本戳
    /// (`migrations.json`),故「从没跑过新版的机器」(无版本戳)与「跑过
    /// 新版又被旧版覆写过 config 的机器」(有版本戳)是两种不同状态 ——
    /// 下面的夹具按此拆成独立 tempdir,断言本身不变。
    #[test]
    fn scrub_level_initialized_from_persisted_config() {
        // ① 无 config → 新默认 Minimal,且 init 一次性迁移落盘
        // (scrub_level=strict (frontend name; Rust Minimal) + 解耦标志)。
        let t = tempfile::tempdir().unwrap();
        let state = test_state(t.path(), "kaya-test");
        assert_eq!(
            status_of(&state).scrub_level,
            ScrubLevel::Minimal.frontend_name()
        );
        let migrated = config::load_config(t.path());
        assert_eq!(migrated.scrub_level.as_deref(), Some("strict"));
        assert_eq!(migrated.scrub_level_decoupled, Some(true));
        // ② 旧版 config(scrub_level=aggressive 但无解耦标志 = boot 推档
        // artifact,用户从未显式选择)→ 一次性改写为当前默认 Minimal。
        // 独立 tempdir:这台机器上从没跑过新版 → 没有迁移版本戳。
        let legacy_dir = tempfile::tempdir().unwrap();
        let mut cfg = GatewayConfig::default();
        cfg.scrub_level = Some("aggressive".to_string());
        config::save_config(legacy_dir.path(), &cfg).unwrap();
        let state = test_state(legacy_dir.path(), "kaya-test");
        assert_eq!(
            status_of(&state).scrub_level,
            ScrubLevel::Minimal.frontend_name()
        );
        assert_eq!(
            config::load_config(legacy_dir.path())
                .scrub_level
                .as_deref(),
            Some("strict")
        );
        // ③ 解耦后:显式 aggressive 保留(用户主动选择的档位不得被迁移
        // 冲掉)。
        let explicit_dir = tempfile::tempdir().unwrap();
        let mut cfg = GatewayConfig::default();
        cfg.scrub_level = Some("aggressive".to_string());
        cfg.scrub_level_decoupled = Some(true);
        config::save_config(explicit_dir.path(), &cfg).unwrap();
        let state = test_state(explicit_dir.path(), "kaya-test");
        assert_eq!(
            status_of(&state).scrub_level,
            ScrubLevel::Strict.frontend_name()
        );
        // ④ 非法值 → 回退 Strict(privacy-first 兜底语义不变)。
        let mut cfg = config::load_config(explicit_dir.path());
        cfg.scrub_level = Some("bogus".to_string());
        config::save_config(explicit_dir.path(), &cfg).unwrap();
        let state = test_state(explicit_dir.path(), "kaya-test");
        assert_eq!(
            status_of(&state).scrub_level,
            ScrubLevel::Strict.frontend_name()
        );
    }

    /// 2026-10-24(台账 2026-10-22 #88):迁移判据加**版本戳** —— 「新版 →
    /// 降级运行旧版(旧版 serde 丢未知字段,`scrub_level_decoupled` 消失)→
    /// 回新版」**不得**重跑一次性迁移、不得把用户显式选过的档位冲回
    /// 当前默认档。版本戳落在旧版不会碰的独立文件里,跨降级/升级存活。
    #[test]
    fn scrub_level_migration_is_not_replayed_after_downgrade() {
        let t = tempfile::tempdir().unwrap();
        // ① 新版首次构造:迁移跑过 → 档位 Minimal + 标志 + 版本戳(v2)。
        let state = test_state(t.path(), "kaya-test");
        assert_eq!(
            status_of(&state).scrub_level,
            ScrubLevel::Minimal.frontend_name()
        );
        assert_eq!(
            config::load_migration_state(t.path()).version,
            config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON
        );
        // ② 用户显式选 aggressive(前端名 → Rust Strict)。
        let mut cfg = config::load_config(t.path());
        cfg.scrub_level = Some("aggressive".to_string());
        config::save_config(t.path(), &cfg).unwrap();
        // ③ 降级运行旧版:旧版不认识 `scrub_level_decoupled` → 写回时丢弃
        //    (这里直接构造「旧版写回形态」:只剩旧字段)。
        let mut legacy = GatewayConfig::default();
        legacy.scrub_level = Some("aggressive".to_string());
        legacy.scrub_level_decoupled = None;
        config::save_config(t.path(), &legacy).unwrap();
        // ④ 回新版:版本戳仍在 → 不重跑迁移 → 用户的 aggressive 保留。
        let state = test_state(t.path(), "kaya-test");
        assert_eq!(
            status_of(&state).scrub_level,
            ScrubLevel::Strict.frontend_name()
        );
        let after = config::load_config(t.path());
        assert_eq!(after.scrub_level.as_deref(), Some("aggressive"));
        // 标志被补回(布尔判据继续成立,下次降级/升级同样不重跑迁移)。
        assert_eq!(after.scrub_level_decoupled, Some(true));
    }

    /// 存量安装(迁移发生在本修复之前 → 没有版本戳文件)首次见到新版时
    /// **补写**版本戳:此后「降级 → 升级」不再重跑迁移。
    #[test]
    fn scrub_level_migration_marker_is_backfilled_for_existing_installs() {
        let t = tempfile::tempdir().unwrap();
        // 存量形态:config 已带解耦标志(= 迁移跑过),但没有版本戳文件。
        let mut cfg = GatewayConfig::default();
        cfg.scrub_level = Some("aggressive".to_string());
        cfg.scrub_level_decoupled = Some(true);
        config::save_config(t.path(), &cfg).unwrap();
        assert_eq!(config::load_migration_state(t.path()).version, 0);
        let state = test_state(t.path(), "kaya-test");
        // 用户的显式档位不被冲掉。
        assert_eq!(
            status_of(&state).scrub_level,
            ScrubLevel::Strict.frontend_name()
        );
        // 版本戳补写成功 → 降级再升级也不重跑迁移。
        assert_eq!(
            config::load_migration_state(t.path()).version,
            config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON
        );
        // 模拟旧版写回(丢未知字段)后再回新版:档位仍在。
        let mut legacy = GatewayConfig::default();
        legacy.scrub_level = Some("aggressive".to_string());
        config::save_config(t.path(), &legacy).unwrap();
        let state = test_state(t.path(), "kaya-test");
        assert_eq!(
            status_of(&state).scrub_level,
            ScrubLevel::Strict.frontend_name()
        );
    }

    /// 2026-10-24(minor-1):迁移的 config 写失败时**不得**写版本戳 ——
    /// 否则「迁移其实没落定」被标成「已完成」,判据短路 → 之后不再重试
    /// 迁移(既没把档位改成当前默认档,也没置上布尔标志),迁移永久不生效。
    ///
    /// 故障注入:`write_atomic_0600` 走「同目录 .tmp → rename」,把
    /// `config.json.tmp` 造成**目录**即可让 config 写必失败(rename/
    /// open 落到目录上 EISDIR);`migrations.json` 是同目录另一个文件,
    /// 写入照常成功 —— 正是「config 失败 + 版本戳成功」的现场。
    #[test]
    fn gateway_migration_version_stamp_not_written_when_config_write_fails() {
        let t = tempfile::tempdir().unwrap();
        let gateway_dir = t.path().join(".kaya").join("gateway");
        std::fs::create_dir_all(&gateway_dir).unwrap();
        // 旧版形态的 config:档位是 boot 推档 artifact,没有解耦标志。
        let mut legacy = GatewayConfig::default();
        legacy.scrub_level = Some("aggressive".to_string());
        config::save_config(t.path(), &legacy).unwrap();
        // 故障注入:config 的原子写临时路径被目录占住 → 写必失败。
        std::fs::create_dir(gateway_dir.join("config.json.tmp")).unwrap();
        let state = test_state(t.path(), "kaya-test");
        // 构造不 fail(仍是 best-effort),但版本戳**不得**被标成已完成。
        assert_eq!(
            status_of(&state).scrub_level,
            ScrubLevel::Minimal.frontend_name()
        );
        assert_eq!(
            config::load_migration_state(t.path()).version,
            0,
            "config 写失败时不得写迁移版本戳"
        );
        // 盘上 config 仍是旧版形态(迁移确实没落定)。
        let on_disk = config::load_config(t.path());
        assert_eq!(on_disk.scrub_level.as_deref(), Some("aggressive"));
        assert_eq!(on_disk.scrub_level_decoupled, None);
        // 故障排除后再次构造:版本戳仍是 0 → **重试迁移**(档位被改写为
        // Minimal + 置标志),不是被「已完成」短路掉。
        std::fs::remove_dir(gateway_dir.join("config.json.tmp")).unwrap();
        let state = test_state(t.path(), "kaya-test");
        assert_eq!(
            status_of(&state).scrub_level,
            ScrubLevel::Minimal.frontend_name()
        );
        let after = config::load_config(t.path());
        assert_eq!(after.scrub_level.as_deref(), Some("strict"));
        assert_eq!(after.scrub_level_decoupled, Some(true));
        assert!(after.listener_enabled());
        assert!(!after.enabled);
        assert_eq!(
            config::load_migration_state(t.path()).version,
            config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON
        );
    }

    // ── sync_gateway_snapshot(§15.3 触发点的三态装配)──────────────────

    #[test]
    fn sync_snapshot_disabled_and_foreign_owned_states() {
        let t = tempfile::tempdir().unwrap();
        // v2 迁移后全新目录默认 enabled=true；这里显式置已迁移且用户关闭的 Disabled 夹具。
        config::save_migration_state(
            t.path(),
            &config::MigrationState {
                version: config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON,
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");
        // 未启用 → Disabled(Revoke 期望态收敛:撤除 kaya 托管配置)。
        assert!(matches!(
            state.sync_gateway_snapshot(),
            agent_model_sync::GatewaySyncMode::Disabled
        ));
        // 启用但被活着的异 variant 持有 → ForeignOwned(§14.5:跳过 sync,
        // 一个字不写 —— 不是重写配置)。
        let mut cfg = GatewayConfig {
            enabled: true,
            ..GatewayConfig::default()
        };
        config::ensure_placeholder_token(&mut cfg, "kimi-code");
        config::save_config(t.path(), &cfg).unwrap();
        match config::claim_owner(t.path(), "kaya-cli", cfg.port) {
            OwnerClaim::Acquired => {}
            other => panic!("first claim must succeed, got {other:?}"),
        }
        assert!(matches!(
            state.sync_gateway_snapshot(),
            agent_model_sync::GatewaySyncMode::ForeignOwned
        ));
        // ForeignOwned 不得签发/改动 token(本进程不参与写配置:config.json
        // 里只有 kimi-code 一个,不得长出另外三家)。
        let persisted = config::load_config(t.path());
        assert_eq!(persisted.tokens.len(), 1, "{:?}", persisted.tokens);
    }

    #[tokio::test]
    async fn sync_snapshot_requires_listener_and_startup_persists_all_placeholders() {
        let t = tempfile::tempdir().unwrap();
        let cfg = GatewayConfig {
            enabled: true,
            port: 0,
            claude_direct: true,
            ..GatewayConfig::default()
        };
        config::save_config(t.path(), &cfg).unwrap();
        let state = test_state(t.path(), "kaya-test");
        assert!(matches!(
            state.sync_gateway_snapshot(),
            agent_model_sync::GatewaySyncMode::Disabled
        ));
        assert!(config::load_config(t.path()).tokens.is_empty());
        let prepared = claim_for_enable(&state).unwrap().unwrap();
        assert_eq!(
            prepared.tokens.len(),
            crate::agent_config::SUPPORTED_AGENT_IDS.len()
        );
        assert_eq!(config::load_config(t.path()).tokens, prepared.tokens);
        finish_fixture_enable(&state, prepared).await.unwrap();

        let agent_model_sync::GatewaySyncMode::Active(snap) = state.sync_gateway_snapshot() else {
            panic!("enabled → Active");
        };
        assert!(snap.enabled);
        assert_eq!(snap.port, status_of(&state).port.unwrap());
        assert!(snap.claude_direct);
        // 「命令层保证先签发」的落点:全量四家都有占位 token,且形态合法;
        // 新 Bind 的 agent 在同一次 mutate 的收敛里也拿得到。
        for agent in crate::agent_config::SUPPORTED_AGENT_IDS {
            let tok = snap
                .tokens
                .get(agent)
                .unwrap_or_else(|| panic!("missing {agent}"));
            assert!(
                kaya_core::gateway::config::is_placeholder(tok),
                "{agent}: {tok}"
            );
        }
        // 幂等 + 持久化:第二次调用 token 不变,config.json 已落盘。
        let agent_model_sync::GatewaySyncMode::Active(snap2) = state.sync_gateway_snapshot() else {
            panic!("enabled → Active");
        };
        assert_eq!(snap.tokens, snap2.tokens);
        let persisted = config::load_config(t.path());
        for agent in crate::agent_config::SUPPORTED_AGENT_IDS {
            assert!(persisted.tokens.contains_key(agent));
        }
        disable_listener(&state).await.unwrap();
        config::release_owner(t.path(), "kaya-test").unwrap();
    }

    // ── T11:boot 对账(§14.3)+ 退出写回(§3.3)+ M-a config_lock ────────

    /// 单 agent 库(计数断言不受第二家收敛干扰)。刻意保持 **v1 形状**:
    /// fixture 走漏斗的 v1→v2 迁移再收敛(与真实升级路径同)。§17.3
    /// (2026-10-14):绑定显式 `via_gateway: true`(否则按 Revoke 收敛,
    /// 新绑定默认不走网关)。
    const LIBRARY_KIMI_ONLY: &str = r#"{
        "version": 1,
        "entries": [
            { "id": "m_aaaa0001", "name": "ds",
              "openai": { "base_url": "https://api.deepseek.com/v1", "model": "deepseek-v4-flash" } }
        ],
        "bindings": { "kimi-code": { "entry_id": "m_aaaa0001", "via_gateway": true } }
    }"#;

    fn active_snapshot() -> agent_model_sync::GatewaySnapshot {
        agent_model_sync::GatewaySnapshot {
            enabled: true,
            port: 19737,
            claude_direct: false,
            tokens: StdHashMap::from([(
                "kimi-code".to_string(),
                "kayagw_kimi-code_0123456789abcdef".to_string(),
            )]),
            ..agent_model_sync::GatewaySnapshot::default()
        }
    }

    fn agent_config_path(home: &Path, agent_id: &str) -> PathBuf {
        // 镜像 agent_model_sync::config_home 的注入 home 语义:kimi-code
        // 是配置目录本体(~/.kimi-code),codex 是 ~/.codex 本身。
        let agent_home = match agent_id {
            "codex" => home.join(".codex"),
            "kimi-code" => home.join(".kimi-code"),
            _ => home.to_path_buf(),
        };
        kaya_core::agents::config::config_path_for(agent_id, &agent_home).unwrap()
    }

    fn agent_config_text(home: &Path, agent_id: &str) -> String {
        std::fs::read_to_string(agent_config_path(home, agent_id)).unwrap_or_default()
    }

    /// 编排测试会真的读写 agent 配置文件:环境覆盖会让它们落到用户真实
    /// 配置目录,直接失败而不是静默跑偏(同 model_library 的纪律)。
    fn assert_no_agent_home_override() {
        assert!(
            std::env::var_os("KIMI_CODE_HOME").is_none()
                && std::env::var_os("CODEX_HOME").is_none()
                && std::env::var_os("CLAUDE_CONFIG_DIR").is_none()
                && std::env::var_os("XDG_CONFIG_HOME").is_none(),
            "orchestration tests inject home; unset KIMI_CODE_HOME / CODEX_HOME / CLAUDE_CONFIG_DIR / XDG_CONFIG_HOME first"
        );
    }

    /// 先把现场收敛成网关形态(模拟「网关在线时 kaya 写过配置」),返回
    /// (store, legacy, keys) 供后续对账 / 写回用。
    /// 2026-10-16(Task 8):sync 引擎已换 provider+model 语义并恢复收敛
    /// (漏斗内 v1→v2 迁移 + Active 网关形态收敛),依赖它的三个用例全部
    /// LIVE。
    /// §17.4(2026-10-14):via=true 绑定 + 零标记零配置的裸 List sync 会判
    /// 「主动取消」(不写过配置 = 没有可收敛对象;显式接入由 T3 命令带
    /// force),所以 fixture 先落一份 kaya 托管直连配置,Active sync 再按
    /// 「kaya 托管直连形态」迁移进网关形态。
    fn converge_gateway_form(home: &Path) -> (PathBuf, PathBuf, FakeKeys) {
        let store = write_library(home, LIBRARY_KIMI_ONLY);
        let legacy = home.join(".kaya").join("agent-providers.json");
        let mut keys = FakeKeys(StdHashMap::from([(
            model_library::api_key_name("m_aaaa0001"),
            "sk-real-deepseek".to_string(),
        )]));
        // kimi-code 的 home 语义是配置目录本体(agent_home 解析
        // KIMI_CODE_HOME 或 ~/.kimi-code);sync 的 config_home 读的是
        // `home/.kimi-code`,fixture 必须落在同一处才是「kaya 托管直连形态」。
        crate::agent_config::apply_config(
            "kimi-code",
            &home.join(".kimi-code"),
            &crate::agent_config::ModelConfigApplyArgs {
                base_url: "https://api.deepseek.com/v1".into(),
                api_key: "sk-real-deepseek".into(),
                model: "deepseek-v4-flash".into(),
                clear_api_key: false,
                catalog_models: Vec::new(),
                default_alias: String::new(),
                claude_api_key_snapshot: None,

                managed_keys_restorable: true,
                replace_models: false,
                takeover_entries: None,
                model_display: None,
                enabled_providers_supported: false,
                codex_base_takeover: false,
            },
        )
        .unwrap();
        let out = model_library::run_library_op(
            &store,
            &legacy,
            home,
            model_library::LibraryOp::List,
            &mut keys,
            &agent_model_sync::GatewaySyncMode::Active(active_snapshot()),
        );
        assert!(out.result.is_ok(), "{:?}", out.result);
        let form = agent_config_text(home, "kimi-code");
        assert!(
            form.contains("http://127.0.0.1:19737"),
            "fixture:配置应先收敛成网关形态: {form}"
        );
        (store, legacy, keys)
    }

    /// §14.3(2026-10-14 严格边界):配置指 127.0.0.1:port(网关形态)而
    /// config.enabled=false(强杀后无可用监听)→ Disabled 全量 sync
    /// 撤除 kaya 托管配置。
    #[test]
    fn reconcile_detects_dead_gateway_config() {
        assert_no_agent_home_override();
        let t = tempfile::tempdir().unwrap();
        let (store, legacy, mut keys) = converge_gateway_form(t.path());
        // 强杀后的现场没有网关监听，按 Revoke 对账。
        let state = test_state(t.path(), "kaya-test");
        assert!(matches!(
            state.sync_gateway_snapshot(),
            agent_model_sync::GatewaySyncMode::Disabled
        ));
        let migrated = writeback_revoke_sync(&store, &legacy, t.path(), &mut keys).unwrap();
        assert_eq!(migrated, 1, "一个 agent 的 kaya 托管配置被撤除");
        let text = agent_config_text(t.path(), "kimi-code");
        assert!(!text.contains("127.0.0.1"), "网关端点必须移除: {text}");
        assert!(!text.contains("kaya-switch"), "kaya 痕迹必须移除: {text}");
        assert!(
            !text.contains("https://api.deepseek.com/v1"),
            "严格边界:真实 base_url 绝不写回配置: {text}"
        );
    }

    /// §3.3(2026-10-14 严格边界):退出写回幂等 —— 已撤除干净 → 第二次
    /// sync 零迁移,零写盘(无 .bak、文件逐字不变)。
    #[test]
    fn writeback_is_idempotent() {
        assert_no_agent_home_override();
        let t = tempfile::tempdir().unwrap();
        let (store, legacy, mut keys) = converge_gateway_form(t.path());
        let migrated = writeback_revoke_sync(&store, &legacy, t.path(), &mut keys).unwrap();
        assert_eq!(migrated, 1);
        let revoked = agent_config_text(t.path(), "kimi-code");
        // 清掉收敛期 .bak(此后任何写盘都必然留新 .bak,断言才有判别力)。
        let bak = PathBuf::from(format!(
            "{}.bak",
            agent_config_path(t.path(), "kimi-code").display()
        ));
        let _ = std::fs::remove_file(&bak);

        let migrated = writeback_revoke_sync(&store, &legacy, t.path(), &mut keys).unwrap();
        assert_eq!(migrated, 0, "已撤除 → 零迁移");
        assert_eq!(
            agent_config_text(t.path(), "kimi-code"),
            revoked,
            "逐字不变"
        );
        assert!(!bak.exists(), "零写盘(无 .bak)");
    }

    /// §14.5:owner 被活异 variant 持有 → boot 不 serve、不 sync,
    /// status.blocked_by 有值;配置逐字不变、绑定保留。
    #[test]
    fn boot_with_owner_conflict_leaves_configs_untouched() {
        assert_no_agent_home_override();
        let t = tempfile::tempdir().unwrap();
        let (store, legacy, mut keys) = converge_gateway_form(t.path());
        let gateway_form = agent_config_text(t.path(), "kimi-code");
        // 共享 config:enabled(owner 此前写下的);活异 variant 持有 owner。
        let mut cfg = GatewayConfig {
            enabled: true,
            port: 19737,
            ..GatewayConfig::default()
        };
        config::ensure_placeholder_token(&mut cfg, "kimi-code");
        config::save_config(t.path(), &cfg).unwrap();
        match config::claim_owner(t.path(), "kaya-cli", 19737) {
            OwnerClaim::Acquired => {}
            other => panic!("first claim must succeed, got {other:?}"),
        }

        let state = test_state(t.path(), "kaya-test");
        assert_eq!(
            claim_gateway_owner(&state, cfg.port).unwrap_err(),
            "gateway_owner_blocked:kaya-cli"
        );
        let mode = state.sync_gateway_snapshot();
        assert!(matches!(
            mode,
            agent_model_sync::GatewaySyncMode::ForeignOwned
        ));
        let st = status_of(&state);
        assert!(st.port.is_none(), "不 serve(无运行句柄)");
        assert_eq!(
            st.blocked_by.as_deref(),
            Some("kaya-cli"),
            "status.blocked_by 供给前端置灰 + tooltip"
        );
        // 三态驱动全量 sync:配置逐字不变、绑定保留(归 owner 的循环管)。
        let out = model_library::run_library_op(
            &store,
            &legacy,
            t.path(),
            model_library::LibraryOp::List,
            &mut keys,
            &mode,
        );
        assert!(out.result.is_ok(), "{:?}", out.result);
        assert_eq!(
            agent_config_text(t.path(), "kimi-code"),
            gateway_form,
            "ForeignOwned 一个字都不写"
        );
        let store_text = std::fs::read_to_string(&store).unwrap();
        assert!(store_text.contains("m_aaaa0001"), "绑定保留: {store_text}");
    }

    /// M-a(T10 review 收口):config.json 的 load-modify-save 经
    /// config_lock 串行化 —— 并发 writer 不再互丢更新;无变更零写盘。
    #[test]
    fn update_config_serializes_concurrent_writers() {
        let t = tempfile::tempdir().unwrap();
        let state = std::sync::Arc::new(test_state(t.path(), "kaya-test"));
        std::thread::scope(|s| {
            for i in 0..8 {
                let st = state.clone();
                s.spawn(move || {
                    let (_cfg, saved) = st.update_config(|c| {
                        config::ensure_placeholder_token(c, &format!("agent-{i}"));
                    });
                    assert!(saved.is_ok(), "{saved:?}");
                });
            }
        });
        let cfg = config::load_config(t.path());
        for i in 0..8 {
            assert!(
                cfg.tokens.contains_key(&format!("agent-{i}")),
                "并发写不得互丢: agent-{i} 缺失: {:?}",
                cfg.tokens
            );
        }
        // 无变更零写盘:mtime 不变(若误写,原子 rename 必然更新 mtime;
        // 文件系统时间粒度只会让这个断言变弱,不会假失败)。
        let path = t.path().join(".kaya").join("gateway").join("config.json");
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        let current_enabled = config::load_config(t.path()).enabled;
        let (_cfg, saved) = state.update_config(|c| c.enabled = current_enabled); // 与现值相同
        assert!(saved.is_ok());
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before,
            "无变更不得写盘"
        );
    }

    // ── 隐私保护统计三命令(2026-10-21):wire 形状 + 分页过滤。 ──

    #[test]
    fn privacy_record_wire_is_snake_case() {
        let rec = kaya_core::gateway::privacy_log::PrivacyRecord {
            record_type: "tokenize".into(),
            id: "pr_1_0".into(),
            ts: "2026-10-21T01:00:00Z".into(),
            agent: "claude-code".into(),
            route_entry: "p_a:m1".into(),
            category: "email".into(),
            action: "tokenized".into(),
            original: "a@b.com".into(),
            token: Some("kaytok_x".into()),
            restore_count: 2,
            last_restore_ts: Some("2026-10-21T01:00:05Z".into()),
            occurrences: 1,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
            first_seen: None,
            last_seen: None,
        };
        let v = serde_json::to_value(&rec).unwrap();
        for key in [
            "record_type",
            "route_entry",
            "restore_count",
            "last_restore_ts",
            "occurrences",
        ] {
            assert!(v.get(key).is_some(), "缺字段 {key}");
        }
        assert!(v.get("routeEntry").is_none());
    }

    #[test]
    fn records_page_newest_first_with_agent_filter() {
        // 直接测分页纯函数(从 load_records 结果切片),不绕命令层。
        let dir = tempfile::tempdir().unwrap();
        let mk = |id: &str, agent: &str, ts: &str| kaya_core::gateway::privacy_log::PrivacyRecord {
            record_type: "tokenize".into(),
            id: id.into(),
            ts: ts.into(),
            agent: agent.into(),
            route_entry: "p:m".into(),
            category: "email".into(),
            action: "tokenized".into(),
            original: format!("original-{id}"),
            token: None,
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
            first_seen: None,
            last_seen: None,
        };
        let d = dir.path();
        kaya_core::gateway::privacy_log::append_tokenize(d, &mk("r1", "a", "2026-10-20T01:00:00Z"))
            .unwrap();
        kaya_core::gateway::privacy_log::append_tokenize(d, &mk("r2", "b", "2026-10-21T01:00:00Z"))
            .unwrap();
        kaya_core::gateway::privacy_log::append_tokenize(d, &mk("r3", "a", "2026-10-21T02:00:00Z"))
            .unwrap();
        let page = privacy_records_page(
            d,
            0,
            200,
            &PrivacyFilter {
                agent: Some("a".into()),
                ..Default::default()
            },
        );
        assert_eq!(page.total, 2);
        assert_eq!(page.records[0].id, "r3"); // 新的在前
        assert_eq!(page.records[1].id, "r1");
    }

    #[test]
    fn records_page_puts_unmodified_and_higher_confidence_risks_first() {
        let dir = tempfile::tempdir().unwrap();
        let mk = |id: &str,
                  ts: &str,
                  action: &str,
                  confidence: Option<&str>|
         -> kaya_core::gateway::privacy_log::PrivacyRecord {
            kaya_core::gateway::privacy_log::PrivacyRecord {
                record_type: "tokenize".into(),
                id: id.into(),
                ts: ts.into(),
                agent: "a".into(),
                route_entry: "p:m".into(),
                category: "email".into(),
                action: action.into(),
                original: format!("original-{id}"),
                token: None,
                restore_count: 0,
                last_restore_ts: None,
                occurrences: 1,
                schema_version: None,
                request_id: None,
                app_version: None,
                rule_version: None,
                protocol: None,
                field_path: None,
                content_kind: None,
                confidence: confidence.map(str::to_string),
                decision_reason: None,
                first_seen: None,
                last_seen: None,
            }
        };
        let d = dir.path();
        let mut legacy_heuristic = mk("legacy-heuristic", "2026-10-21T07:00:00Z", "warned", None);
        legacy_heuristic.category = "entropy-string".into();
        let records = [
            mk(
                "new-protected",
                "2026-10-21T04:00:00Z",
                "tokenized",
                Some("named_secret"),
            ),
            mk(
                "pattern",
                "2026-10-21T03:00:00Z",
                "warned",
                Some("pattern_pii"),
            ),
            mk(
                "secret",
                "2026-10-21T01:00:00Z",
                "warned",
                Some("named_secret"),
            ),
            mk(
                "validated",
                "2026-10-21T02:00:00Z",
                "warned",
                Some("validated_pii"),
            ),
            mk(
                "heuristic",
                "2026-10-21T05:00:00Z",
                "warned",
                Some("heuristic"),
            ),
            mk("legacy-named", "2026-10-21T06:00:00Z", "warned", None),
            legacy_heuristic,
        ];
        for record in &records {
            kaya_core::gateway::privacy_log::append_tokenize(d, record).unwrap();
        }

        let page = privacy_records_page(d, 0, 200, &PrivacyFilter::default());
        let ids = page
            .records
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            vec![
                "secret",
                "validated",
                "pattern",
                "legacy-named",
                "legacy-heuristic",
                "heuristic",
                "new-protected"
            ]
        );
    }

    #[test]
    fn gateway_log_file_name_accepts_only_fixed_logs() {
        assert_eq!(
            gateway_log_file_name("privacy").unwrap(),
            kaya_core::gateway::privacy_log::EVENTS_FILE_NAME
        );
        assert_eq!(
            gateway_log_file_name("request").unwrap(),
            kaya_core::gateway::request_log::REQUEST_EVENTS_FILE_NAME
        );
        assert_eq!(
            gateway_log_file_name("compatibility").unwrap(),
            kaya_core::gateway::compatibility_log::COMPATIBILITY_EVENTS_FILE_NAME
        );
        assert_eq!(
            gateway_log_file_name("../other").unwrap_err(),
            "gateway_log_kind_invalid"
        );
    }

    #[test]
    fn gateway_log_platform_open_success_and_failures_use_fixed_arguments() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("privacy-events.jsonl");
        for platform in [LogPlatform::Mac, LogPlatform::Other] {
            for result in [Ok(true), Ok(false), Err(())] {
                let opened = open_log_with(&path, platform, |command, actual| {
                    assert_eq!(actual, path);
                    match platform {
                        LogPlatform::Mac => {
                            assert_eq!(command, Some(("/usr/bin/open", &["-a", "TextEdit"][..])))
                        }
                        LogPlatform::Other => assert_eq!(command, None),
                    }
                    result
                });
                assert_eq!(opened.is_ok(), result == Ok(true));
                if let Err(error) = opened {
                    assert_eq!(error, "gateway_log_open_failed");
                }
            }
        }
    }

    #[test]
    fn records_page_applies_category_action_route_and_window_filters() {
        let dir = tempfile::tempdir().unwrap();
        let mk = |id: &str,
                  agent: &str,
                  ts: &str,
                  category: &str,
                  action: &str,
                  route: &str|
         -> kaya_core::gateway::privacy_log::PrivacyRecord {
            kaya_core::gateway::privacy_log::PrivacyRecord {
                record_type: "tokenize".into(),
                id: id.into(),
                ts: ts.into(),
                agent: agent.into(),
                route_entry: route.into(),
                category: category.into(),
                action: action.into(),
                original: format!("original-{id}"),
                token: None,
                restore_count: 0,
                last_restore_ts: None,
                occurrences: 1,
                schema_version: None,
                request_id: None,
                app_version: None,
                rule_version: None,
                protocol: None,
                field_path: None,
                content_kind: None,
                confidence: None,
                decision_reason: None,
                first_seen: None,
                last_seen: None,
            }
        };
        let d = dir.path();
        kaya_core::gateway::privacy_log::append_tokenize(
            d,
            &mk(
                "r1",
                "a",
                "2026-10-20T01:00:00Z",
                "email",
                "tokenized",
                "p_a:m1",
            ),
        )
        .unwrap();
        kaya_core::gateway::privacy_log::append_tokenize(
            d,
            &mk(
                "r2",
                "a",
                "2026-10-21T01:00:00Z",
                "phone-cn",
                "warned",
                "p_b:m2",
            ),
        )
        .unwrap();
        kaya_core::gateway::privacy_log::append_tokenize(
            d,
            &mk(
                "r3",
                "a",
                "2026-10-21T02:00:00Z",
                "email",
                "tokenized",
                "p_a:m1",
            ),
        )
        .unwrap();

        // category 过滤。
        let page = privacy_records_page(
            d,
            0,
            200,
            &PrivacyFilter {
                category: Some("email".into()),
                ..Default::default()
            },
        );
        assert_eq!(page.total, 2);
        assert!(page.records.iter().all(|r| r.category == "email"));

        // action 过滤。
        let page = privacy_records_page(
            d,
            0,
            200,
            &PrivacyFilter {
                action: Some("warned".into()),
                ..Default::default()
            },
        );
        assert_eq!(page.total, 1);
        assert_eq!(page.records[0].id, "r2");

        // route_entry 过滤。
        let page = privacy_records_page(
            d,
            0,
            200,
            &PrivacyFilter {
                route_entry: Some("p_b:m2".into()),
                ..Default::default()
            },
        );
        assert_eq!(page.total, 1);
        assert_eq!(page.records[0].id, "r2");

        // 时间窗 [since, until)。
        let page = privacy_records_page(
            d,
            0,
            200,
            &PrivacyFilter {
                since: Some("2026-10-21T01:30:00Z".into()),
                until: Some("2026-10-21T03:00:00Z".into()),
                ..Default::default()
            },
        );
        assert_eq!(page.total, 1);
        assert_eq!(page.records[0].id, "r3");

        // 非法边界被忽略(该侧不设限),不报错。
        let page = privacy_records_page(
            d,
            0,
            200,
            &PrivacyFilter {
                since: Some("not-a-date".into()),
                ..Default::default()
            },
        );
        assert_eq!(page.total, 3);
    }

    #[test]
    fn records_page_aggregates_before_pagination_and_reports_raw_total() {
        let dir = tempfile::tempdir().unwrap();
        let mk =
            |id: &str, ts: &str, original: &str| kaya_core::gateway::privacy_log::PrivacyRecord {
                record_type: "tokenize".into(),
                id: id.into(),
                ts: ts.into(),
                agent: "a".into(),
                route_entry: "p:m".into(),
                category: "email".into(),
                action: "tokenized".into(),
                original: original.into(),
                token: None,
                restore_count: 0,
                last_restore_ts: None,
                occurrences: 1,
                schema_version: None,
                request_id: None,
                app_version: None,
                rule_version: None,
                protocol: None,
                field_path: None,
                content_kind: None,
                confidence: None,
                decision_reason: None,
                first_seen: None,
                last_seen: None,
            };
        let d = dir.path();
        for (id, ts, original) in [
            ("r1", "2026-10-20T01:00:00Z", "replayed"),
            ("r2", "2026-10-21T01:00:00Z", "replayed"),
            ("r3", "2026-10-21T02:00:00Z", "unique"),
        ] {
            kaya_core::gateway::privacy_log::append_tokenize(d, &mk(id, ts, original)).unwrap();
        }

        let first = privacy_records_page(d, 0, 1, &PrivacyFilter::default());
        assert_eq!(first.total, 2);
        assert_eq!(first.raw_total, 3);
        assert_eq!(first.records.len(), 1);
        assert_eq!(first.records[0].id, "r3");

        let second = privacy_records_page(d, 1, 1, &PrivacyFilter::default());
        assert_eq!(second.records.len(), 1);
        assert_eq!(second.records[0].id, "r2");
        assert_eq!(second.records[0].occurrences, 2);
        assert_eq!(
            second.records[0].first_seen.as_deref(),
            Some("2026-10-20T01:00:00Z")
        );
        assert_eq!(
            second.records[0].last_seen.as_deref(),
            Some("2026-10-21T01:00:00Z")
        );

        let wire = serde_json::to_value(privacy_records_page(d, 0, 200, &PrivacyFilter::default()))
            .unwrap();
        assert!(wire.get("raw_total").is_some());
        assert!(wire.get("rawTotal").is_none());
        assert!(wire.get("clearable_total").is_some());
        assert!(wire.get("clearableTotal").is_none());
    }

    /// 2026-10-24 review:带时间窗时坏 ts 记录**读取可见、删除保留** ——
    /// `raw_total` 是视图原始数,`clearable_total` 必须与 `clear_filtered`
    /// 的删除谓词同源;否则确认文案会多报,清空后还会留下「已清空却仍
    /// 有记录」的假空。
    #[test]
    fn records_page_reports_clearable_total_for_mixed_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let mk = |id: &str, ts: &str| kaya_core::gateway::privacy_log::PrivacyRecord {
            record_type: "tokenize".into(),
            id: id.into(),
            ts: ts.into(),
            agent: "a".into(),
            route_entry: "p:m".into(),
            category: "email".into(),
            action: "tokenized".into(),
            original: format!("original-{id}"),
            token: None,
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
            first_seen: None,
            last_seen: None,
        };
        let d = dir.path();
        kaya_core::gateway::privacy_log::append_tokenize(d, &mk("valid", "2026-10-21T01:00:00Z"))
            .unwrap();
        kaya_core::gateway::privacy_log::append_tokenize(d, &mk("bad", "2026-10-21-broken"))
            .unwrap();

        let window = PrivacyFilter {
            since: Some("2026-10-21T00:00:00Z".into()),
            ..Default::default()
        };
        let before = privacy_records_page(d, 0, 200, &window);
        assert_eq!(before.raw_total, 2, "坏 ts 记录读取侧可见");
        assert_eq!(before.clearable_total, 1, "坏 ts 记录删除侧不命中");
        assert_eq!(
            kaya_core::gateway::privacy_log::clear_filtered(d, &window).unwrap(),
            1
        );
        let after = privacy_records_page(d, 0, 200, &window);
        assert_eq!(after.raw_total, 1);
        assert_eq!(after.clearable_total, 0);
        assert_eq!(after.records[0].id, "bad");

        // 对照:无时间窗时维度命中,坏 ts 记录同样计入且可删 —— 保护语义
        // 只针对「时间窗 + 无法解析的 ts」,不得扩大到所有选择性清空。
        let by_agent = PrivacyFilter {
            agent: Some("a".into()),
            ..Default::default()
        };
        let page = privacy_records_page(d, 0, 200, &by_agent);
        assert_eq!(page.raw_total, 1);
        assert_eq!(page.clearable_total, 1);
        assert_eq!(
            kaya_core::gateway::privacy_log::clear_filtered(d, &by_agent).unwrap(),
            1
        );
        let after = privacy_records_page(d, 0, 200, &by_agent);
        assert_eq!(after.raw_total, 0);
        assert_eq!(after.clearable_total, 0);
    }

    #[test]
    fn privacy_stats_wire_carries_new_dimensions() {
        // wire 形状:新维度字段恒在,aggregate 只带计数与维度标识。
        let dir = tempfile::tempdir().unwrap();
        let rec = kaya_core::gateway::privacy_log::PrivacyRecord {
            record_type: "tokenize".into(),
            id: "pr_1_0".into(),
            ts: "2026-10-21T01:00:00Z".into(),
            agent: "claude-code".into(),
            route_entry: "p_a:m1".into(),
            category: "email".into(),
            action: "tokenized".into(),
            original: "user-2xBl68hk@example.com".into(),
            token: Some("kaytok_x".into()),
            restore_count: 2,
            last_restore_ts: Some("2026-10-21T01:00:05Z".into()),
            occurrences: 1,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
            first_seen: None,
            last_seen: None,
        };
        kaya_core::gateway::privacy_log::append_tokenize(dir.path(), &rec).unwrap();
        let s = kaya_core::gateway::privacy_log::stats_window(
            dir.path(),
            None,
            Some("2026-10-22T00:00:00Z"),
        )
        .unwrap();
        let v = serde_json::to_value(&s).unwrap();
        for key in [
            "by_category",
            "by_day",
            "by_agent",
            "by_route",
            "by_action",
            "restored_records",
            "restore_events",
            "total",
        ] {
            assert!(v.get(key).is_some(), "缺字段 {key}");
        }
        assert!(v.get("byRoute").is_none());
        // 聚合零内容:整份 JSON 不得出现原文 / 令牌。
        let text = serde_json::to_string(&s).unwrap();
        assert!(!text.contains("user-2xBl68hk@example.com"));
        assert!(!text.contains("kaytok_x"));
        // by_day / by_agent 聚合键含 action。
        let day = &v["by_day"][0];
        assert!(day.get("action").is_some());
        let agent = &v["by_agent"][0];
        assert!(agent.get("action").is_some());
        let action = &v["by_action"][0];
        assert_eq!(action["action"], "tokenized");
        assert_eq!(action["count"], 1);
        assert_eq!(action["unique"], 1);
    }

    /// 2026-10-24 review 阻塞-2(命令级回归):非法时间边界必须**拒绝删除**,
    /// 不得退化成全量清空 / 该维度全时间范围清空。读取侧忽略坏边界的口径
    /// 不变(见 `gateway_privacy_records` / stats)。
    #[test]
    fn privacy_clear_rejects_invalid_time_boundary_at_command_level() {
        struct HomeGuard {
            home: Option<std::ffi::OsString>,
            userprofile: Option<std::ffi::OsString>,
            tmp: tempfile::TempDir,
        }
        impl Drop for HomeGuard {
            fn drop(&mut self) {
                // SAFETY: 调用方持 HOME_LOCK,恢复原值。
                unsafe {
                    match &self.home {
                        Some(v) => std::env::set_var("HOME", v),
                        None => std::env::remove_var("HOME"),
                    }
                    match &self.userprofile {
                        Some(v) => std::env::set_var("USERPROFILE", v),
                        None => std::env::remove_var("USERPROFILE"),
                    }
                }
            }
        }
        let _lock = crate::HOME_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let guard = HomeGuard {
            home: std::env::var_os("HOME"),
            userprofile: std::env::var_os("USERPROFILE"),
            tmp,
        };
        // SAFETY: HOME_LOCK 串行化进程环境。
        unsafe {
            std::env::set_var("HOME", guard.tmp.path());
            std::env::set_var("USERPROFILE", guard.tmp.path());
        }
        let dir = guard.tmp.path().join(".kaya").join("gateway");
        let mk = |id: &str, ts: &str| kaya_core::gateway::privacy_log::PrivacyRecord {
            record_type: "tokenize".into(),
            id: id.into(),
            ts: ts.into(),
            agent: "a".into(),
            route_entry: "p:m".into(),
            category: "email".into(),
            action: "tokenized".into(),
            original: format!("original-{id}"),
            token: None,
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
            first_seen: None,
            last_seen: None,
        };
        kaya_core::gateway::privacy_log::append_tokenize(&dir, &mk("r1", "2026-10-20T01:00:00Z"))
            .unwrap();
        kaya_core::gateway::privacy_log::append_tokenize(&dir, &mk("r2", "2026-10-21T01:00:00Z"))
            .unwrap();

        // 仅传非法 since:旧实现 is_empty()==true → 全量清空。
        let err = match tauri::async_runtime::block_on(gateway_privacy_clear(
            gateway_privacy_mock_owner().state(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some("not-a-date".into()),
            None,
            None,
            None,
            None,
            None,
        )) {
            Err(e) => e,
            Ok(v) => panic!("非法 since 必须拒绝, got cleared={}", v.cleared),
        };
        assert_eq!(err, "privacy_invalid_time_boundary:since");
        // 非法 until + 其它维度:旧实现退化成该维度全时间范围删除。
        let err = match tauri::async_runtime::block_on(gateway_privacy_clear(
            gateway_privacy_mock_owner().state(),
            Some("a".into()),
            None,
            None,
            None,
            None,
            None,
            None,
            Some("2026-13-01T00:00:00Z".into()),
            None,
            None,
            None,
            None,
        )) {
            Err(e) => e,
            Ok(v) => panic!("非法 until 必须拒绝, got cleared={}", v.cleared),
        };
        assert_eq!(err, "privacy_invalid_time_boundary:until");

        assert_eq!(
            kaya_core::gateway::privacy_log::load_records(&dir)
                .unwrap()
                .len(),
            2,
            "非法边界不得删除任何记录"
        );

        // 合法边界仍然按选择性清空工作(control)。
        let cleared = tauri::async_runtime::block_on(gateway_privacy_clear(
            gateway_privacy_mock_owner().state(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some("2026-10-21T00:00:00Z".into()),
            None,
            None,
            None,
            None,
            None,
        ))
        .unwrap();
        assert_eq!(cleared.cleared, 1);
        assert_eq!(
            kaya_core::gateway::privacy_log::load_records(&dir)
                .unwrap()
                .len(),
            1
        );
    }

    const PRIVATE_READ_MARKER: &str = "do-not-leak-private-read-marker";

    fn privacy_events_blocking_directory() -> PathBuf {
        let events = privacy_dir()
            .unwrap()
            .join(kaya_core::gateway::privacy_log::EVENTS_FILE_NAME);
        std::fs::create_dir_all(&events).unwrap();
        std::fs::write(events.join("private.txt"), PRIVATE_READ_MARKER).unwrap();
        events
    }

    fn assert_privacy_read_failed<T>(result: Result<T, String>, events: &Path) {
        let err = match result {
            Err(err) => err,
            Ok(_) => panic!("真实读取失败必须 reject,不得伪装成空日志"),
        };
        assert_eq!(err, "privacy_read_failed");
        assert!(!err.contains(events.to_string_lossy().as_ref()));
        assert!(!err.contains(PRIVATE_READ_MARKER));
    }

    fn privacy_events_tmp_path(events: &Path) -> PathBuf {
        events.with_file_name(format!(
            "{}.tmp",
            kaya_core::gateway::privacy_log::EVENTS_FILE_NAME
        ))
    }

    fn assert_privacy_read_failure_left_log_untouched(events: &Path) {
        assert!(events.is_dir());
        assert_eq!(
            std::fs::read_to_string(events.join("private.txt")).unwrap(),
            PRIVATE_READ_MARKER
        );
        assert!(
            !privacy_events_tmp_path(events).exists(),
            "读取失败不得继续原子写或留下临时文件"
        );
    }

    #[test]
    fn privacy_invalid_utf8_skips_the_damaged_row_and_preserves_original_file() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(privacy_log::EVENTS_FILE_NAME);
        let encode = |agent| serde_json::to_vec(&test_privacy_record(agent, "fixture")).unwrap();
        let mut bytes = encode("codex");
        bytes.extend_from_slice(b"\nfixture-private-marker\xff\n");
        bytes.extend_from_slice(&encode("kimi-code"));
        std::fs::write(&path, &bytes).unwrap();
        let stats = tauri::async_runtime::block_on(gateway_privacy_stats(None, None)).unwrap();
        assert_eq!(stats.total, 2);
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn privacy_stats_command_distinguishes_read_failure_from_empty_log() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let events = privacy_events_blocking_directory();

        assert_privacy_read_failed(
            tauri::async_runtime::block_on(gateway_privacy_stats(None, None)),
            &events,
        );

        std::fs::remove_dir_all(&events).unwrap();
        let missing = tauri::async_runtime::block_on(gateway_privacy_stats(None, None)).unwrap();
        assert_eq!(missing.total, 0);

        std::fs::write(&events, b"").unwrap();
        let empty = tauri::async_runtime::block_on(gateway_privacy_stats(None, None)).unwrap();
        assert_eq!(empty.total, 0);
    }

    #[test]
    fn privacy_records_command_distinguishes_read_failure_from_empty_log() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let events = privacy_events_blocking_directory();

        assert_privacy_read_failed(
            tauri::async_runtime::block_on(gateway_privacy_records(
                None, None, None, None, None, None, None, None, None, None, None, None, None, None,
            )),
            &events,
        );

        std::fs::remove_dir_all(&events).unwrap();
        let missing = tauri::async_runtime::block_on(gateway_privacy_records(
            None, None, None, None, None, None, None, None, None, None, None, None, None, None,
        ))
        .unwrap();
        assert_eq!(missing.total, 0);
        assert_eq!(missing.raw_total, 0);
        assert!(missing.records.is_empty());

        std::fs::write(&events, b"").unwrap();
        let empty = tauri::async_runtime::block_on(gateway_privacy_records(
            None, None, None, None, None, None, None, None, None, None, None, None, None, None,
        ))
        .unwrap();
        assert_eq!(empty.total, 0);
        assert_eq!(empty.raw_total, 0);
        assert!(empty.records.is_empty());
    }

    #[test]
    fn privacy_clear_command_maps_read_failure_without_replacing_log() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let events = privacy_events_blocking_directory();

        assert_privacy_read_failed(
            tauri::async_runtime::block_on(gateway_privacy_clear(
                gateway_privacy_mock_owner().state(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )),
            &events,
        );
        assert_privacy_read_failure_left_log_untouched(&events);
    }

    #[test]
    fn privacy_clear_filtered_command_maps_read_failure_without_replacing_log() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let events = privacy_events_blocking_directory();

        assert_privacy_read_failed(
            tauri::async_runtime::block_on(gateway_privacy_clear(
                gateway_privacy_mock_owner().state(),
                Some("claude-code".into()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )),
            &events,
        );
        assert_privacy_read_failure_left_log_untouched(&events);
    }

    #[test]
    fn privacy_clear_command_distinguishes_write_failure_from_read_failure() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let events = dir.join(kaya_core::gateway::privacy_log::EVENTS_FILE_NAME);
        std::fs::write(&events, b"").unwrap();
        let tmp = privacy_events_tmp_path(&events);
        std::fs::create_dir(&tmp).unwrap();

        let err = match tauri::async_runtime::block_on(gateway_privacy_clear(
            gateway_privacy_mock_owner().state(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )) {
            Err(err) => err,
            Ok(_) => panic!("原子写失败必须 reject"),
        };
        assert_eq!(err, "privacy_write_failed");
        assert!(events.is_file());
        assert!(tmp.is_dir());
    }

    // ── 2026-10-26 Task 6(spec §10.2):请求事件命令 + 清空语义 ──────

    /// 造一条零内容请求事件(纯计数与维度标识;结构上无原文 / 令牌 /
    /// 完整字段路径 / 消息体 —— 零内容不变量由 `request_log` 的 wire
    /// 测试锁死,这里只造夹具)。
    fn test_request_event(
        request_id: &str,
        agent: &str,
        route_entry: &str,
        outcome: &str,
    ) -> RequestEvent {
        RequestEvent {
            schema_version: request_log::REQUEST_EVENT_SCHEMA_VERSION,
            request_id: request_id.into(),
            ts: kaya_core::gateway::privacy_log::now_ts(),
            app_version: "3.2.1".into(),
            rule_version: request_log::RULE_VERSION.into(),
            agent: agent.into(),
            route_entry: route_entry.into(),
            protocol: "openai-chat".into(),
            stream: false,
            transformed_fields: 1,
            category_counts: Default::default(),
            existing_placeholders: 0,
            media_preserved: 0,
            media_rejected: 0,
            restored_exact: 0,
            outcome: outcome.into(),
            upstream_status: Some(200),
            timing: None,
        }
    }

    fn test_compatibility_event(
        request_id: &str,
    ) -> kaya_core::gateway::compatibility_log::CompatibilityEvent {
        kaya_core::gateway::compatibility_log::CompatibilityEvent {
            schema_version:
                kaya_core::gateway::compatibility_log::COMPATIBILITY_EVENT_SCHEMA_VERSION,
            request_id: request_id.into(),
            ts: kaya_core::gateway::privacy_log::now_ts(),
            app_version: "3.2.1".into(),
            rule_version: request_log::RULE_VERSION.into(),
            agent: "claude-code".into(),
            route_entry: "p_a:m1".into(),
            protocol: "anthropic".into(),
            field_path: "/messages/0/content/0/thinking".into(),
            content_kind: "signed_thinking".into(),
            category: "aws-access-key".into(),
            action: "tokenized".into(),
            decision_reason: "named_secret_tokenized".into(),
            fallback_decision: "rejected_no_safe_fallback".into(),
            retry_outcome: "not_attempted".into(),
        }
    }

    /// 造一条隐私明细(tokenize 记录)。明细按设计含原文(只服务本机设置
    /// 页),与请求事件的零内容口径不同 —— 这里用固定测试串。
    fn test_privacy_record(agent: &str, original: &str) -> PrivacyRecord {
        PrivacyRecord {
            record_type: "tokenize".into(),
            id: kaya_core::gateway::privacy_log::next_record_id(),
            ts: kaya_core::gateway::privacy_log::now_ts(),
            agent: agent.into(),
            route_entry: "p_a:m1".into(),
            category: "email".into(),
            action: "tokenized".into(),
            original: original.into(),
            token: Some("kaytok_x".into()),
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            schema_version: Some(kaya_core::gateway::privacy_log::PRIVACY_RECORD_SCHEMA_VERSION),
            request_id: Some("req-1".into()),
            app_version: Some("3.2.1".into()),
            rule_version: Some(request_log::RULE_VERSION.into()),
            protocol: Some("openai-chat".into()),
            field_path: Some("messages[0].content".into()),
            content_kind: Some("prose".into()),
            confidence: Some("named_secret".into()),
            decision_reason: Some("named_pattern".into()),
            first_seen: None,
            last_seen: None,
        }
    }

    /// 两条只读命令读到请求事件流:统计口径与事件列表同源。
    #[test]
    fn request_stats_and_events_commands_read_the_request_log() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        request_log::append(
            &dir,
            &test_request_event("req-1", "claude-code", "p_a:m1", "completed"),
        )
        .unwrap();
        request_log::append(
            &dir,
            &test_request_event("req-2", "kimi-code", "p_b:m2", "upstream_error"),
        )
        .unwrap();

        let stats = tauri::async_runtime::block_on(gateway_request_stats(
            None, None, None, None, None, None, None,
        ))
        .unwrap();
        assert_eq!(stats.total, 2, "分母含无命中请求: {stats:?}");
        assert_eq!(stats.transformed, 2);
        assert_eq!(stats.upstream_4xx, 0);
        assert_eq!(stats.restored_exact, 0);

        // agent 维度过滤(维度精确匹配)。
        let stats = tauri::async_runtime::block_on(gateway_request_stats(
            Some("kimi-code".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .unwrap();
        assert_eq!(stats.total, 1);

        // 事件列表:新的在前(offset / limit 分页)。
        let page = tauri::async_runtime::block_on(gateway_request_events(
            None, None, None, None, None, None, None, None, None,
        ))
        .unwrap();
        assert_eq!(page.total, 2);
        assert_eq!(page.events.len(), 2);
        assert_eq!(
            page.events[0].request_id, "req-2",
            "新的在前: {:?}",
            page.events
        );
        assert_eq!(page.events[1].request_id, "req-1");
        // 零内容不变量:事件结构上无原文 / 令牌 / 字段路径。
        let wire = serde_json::to_value(&page.events[0]).unwrap();
        let obj = wire.as_object().unwrap();
        for banned in ["original", "token", "field_path", "messages", "body"] {
            assert!(!obj.contains_key(banned), "事件不得含 {banned}: {wire}");
        }
    }

    /// 媒体维度(spec §10.3「媒体保留 / 媒体拒绝」筛选):两条命令同参数、
    /// 同过滤;指标分母必须与事件列表条数一致,否则「筛了列表、没筛指标」。
    #[test]
    fn request_commands_filter_by_media_dimension() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let mut preserved = test_request_event("req-p", "claude-code", "p_a:m1", "completed");
        preserved.media_preserved = 1;
        request_log::append(&dir, &preserved).unwrap();
        let mut rejected = test_request_event("req-r", "claude-code", "p_a:m1", "media_rejected");
        rejected.media_rejected = 1;
        request_log::append(&dir, &rejected).unwrap();
        request_log::append(
            &dir,
            &test_request_event("req-n", "claude-code", "p_a:m1", "completed"),
        )
        .unwrap();

        let media_arg = |media: Option<&str>| media.map(str::to_string);
        let stats = |media: Option<&str>| {
            tauri::async_runtime::block_on(gateway_request_stats(
                None,
                None,
                None,
                None,
                media_arg(media),
                None,
                None,
            ))
            .unwrap()
        };
        let page = |media: Option<&str>| {
            tauri::async_runtime::block_on(gateway_request_events(
                None,
                None,
                None,
                None,
                None,
                None,
                media_arg(media),
                None,
                None,
            ))
            .unwrap()
        };

        assert_eq!(stats(Some("preserved")).total, 1);
        assert_eq!(page(Some("preserved")).total, 1);
        assert_eq!(page(Some("preserved")).events[0].request_id, "req-p");
        assert_eq!(stats(Some("rejected")).total, 1);
        assert_eq!(page(Some("rejected")).events[0].request_id, "req-r");
        assert_eq!(stats(Some("none")).total, 1);
        assert_eq!(page(Some("none")).events[0].request_id, "req-n");
        // 不设媒体条件 = 不设限;未知短码 fail-closed(不静默忽略)。
        assert_eq!(stats(None).total, 3);
        assert_eq!(page(None).total, 3);
        assert_eq!(stats(Some("bogus")).total, 0);
    }

    /// 事件分页 limit 钳到 1000(单次最多回 1000 条,防止一次性拉爆 IPC)。
    #[test]
    fn request_events_command_clamps_limit_to_1000() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        // 直接写 1001 行(单次原子写,避免 1001 次 append 的 IO 成本):
        // 请求事件文件是 append-only JSONL,读侧按行解析。
        let ts = kaya_core::gateway::privacy_log::now_ts();
        let mut body = String::new();
        for i in 0..1001 {
            let mut ev =
                test_request_event(&format!("req-{i}"), "claude-code", "p_a:m1", "completed");
            ev.ts = ts.clone();
            body.push_str(&serde_json::to_string(&ev).unwrap());
            body.push('\n');
        }
        std::fs::write(dir.join(request_log::REQUEST_EVENTS_FILE_NAME), body).unwrap();

        let page = tauri::async_runtime::block_on(gateway_request_events(
            None,
            Some(5000),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .unwrap();
        assert_eq!(page.total, 1001, "分母是命中过滤条件的总条数");
        assert_eq!(page.events.len(), 1000, "limit 必须钳到 1000");
    }

    /// 全量清空(空筛选)连带清请求与兼容事件:明细清了而关联事件留着,语义不一致。
    #[test]
    fn privacy_clear_full_filter_also_clears_request_events() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        privacy_log::append_tokenize(&dir, &test_privacy_record("claude-code", "a@example.com"))
            .unwrap();
        request_log::append(
            &dir,
            &test_request_event("req-1", "claude-code", "p_a:m1", "completed"),
        )
        .unwrap();
        kaya_core::gateway::compatibility_log::append(&dir, &test_compatibility_event("req-1"))
            .unwrap();
        assert_eq!(privacy_log::load_records(&dir).unwrap().len(), 1);
        assert_eq!(
            request_log::events(&dir, &RequestEventFilter::default())
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            kaya_core::gateway::compatibility_log::events(&dir)
                .unwrap()
                .len(),
            1
        );

        let res = tauri::async_runtime::block_on(gateway_privacy_clear(
            gateway_privacy_mock_owner().state(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .unwrap();
        assert_eq!(res.cleared, 1);
        assert!(
            privacy_log::load_records(&dir).unwrap().is_empty(),
            "全量清空必须清明细"
        );
        assert!(
            request_log::events(&dir, &RequestEventFilter::default())
                .unwrap()
                .is_empty(),
            "全量清空必须连带清请求事件(分母不得单独留着)"
        );
        assert!(
            kaya_core::gateway::compatibility_log::events(&dir)
                .unwrap()
                .is_empty(),
            "全量清空必须连带清兼容诊断事件"
        );
    }

    /// 选择性清空只清当前筛选命中的明细,**不碰**请求与兼容事件(两套维度
    /// 不同源,部分删除无从映射)。
    #[test]
    fn privacy_clear_selective_filter_leaves_request_events_intact() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        privacy_log::append_tokenize(&dir, &test_privacy_record("claude-code", "a@example.com"))
            .unwrap();
        privacy_log::append_tokenize(&dir, &test_privacy_record("kimi-code", "b@example.com"))
            .unwrap();
        request_log::append(
            &dir,
            &test_request_event("req-1", "claude-code", "p_a:m1", "completed"),
        )
        .unwrap();
        kaya_core::gateway::compatibility_log::append(&dir, &test_compatibility_event("req-1"))
            .unwrap();

        let res = tauri::async_runtime::block_on(gateway_privacy_clear(
            gateway_privacy_mock_owner().state(),
            Some("claude-code".into()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .unwrap();
        assert_eq!(res.cleared, 1);
        let left = privacy_log::load_records(&dir).unwrap();
        assert_eq!(left.len(), 1, "只删命中筛选的那条: {left:?}");
        assert_eq!(left[0].agent, "kimi-code");
        assert_eq!(
            request_log::events(&dir, &RequestEventFilter::default())
                .unwrap()
                .len(),
            1,
            "选择性清空不得动请求事件"
        );
        assert_eq!(
            kaya_core::gateway::compatibility_log::events(&dir)
                .unwrap()
                .len(),
            1,
            "选择性清空不得动兼容诊断事件"
        );
    }

    /// 部分失败可见:明细已清、请求事件清理失败 → 固定哨兵
    /// `privacy_request_log_clear_failed`(不回滚,也不谎称全部成功)。
    #[test]
    fn privacy_clear_reports_partial_failure_when_request_log_clear_fails() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        privacy_log::append_tokenize(&dir, &test_privacy_record("claude-code", "a@example.com"))
            .unwrap();
        // 请求事件文件做成**目录**:读它必然失败(原子写也必然失败)——
        // 明细清理照常成功,请求事件清理失败 → 部分失败必须可见。
        let events_path = dir.join(request_log::REQUEST_EVENTS_FILE_NAME);
        std::fs::create_dir_all(&events_path).unwrap();

        let err = match tauri::async_runtime::block_on(gateway_privacy_clear(
            gateway_privacy_mock_owner().state(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )) {
            Err(err) => err,
            Ok(_) => panic!("请求事件清理失败必须报错,不得谎称全部成功"),
        };
        assert_eq!(err, "privacy_request_log_clear_failed");
        assert!(
            privacy_log::load_records(&dir).unwrap().is_empty(),
            "明细已清(不回滚)"
        );
        assert!(events_path.is_dir(), "请求事件未被清(失败可见)");
    }

    /// 兼容事件清理失败同样必须可见;此前已清的明细和请求事件不回滚。
    #[test]
    fn privacy_clear_reports_partial_failure_when_compatibility_log_clear_fails() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        privacy_log::append_tokenize(&dir, &test_privacy_record("claude-code", "a@example.com"))
            .unwrap();
        request_log::append(
            &dir,
            &test_request_event("req-1", "claude-code", "p_a:m1", "completed"),
        )
        .unwrap();
        let events_path =
            dir.join(kaya_core::gateway::compatibility_log::COMPATIBILITY_EVENTS_FILE_NAME);
        std::fs::create_dir_all(&events_path).unwrap();

        let err = match tauri::async_runtime::block_on(gateway_privacy_clear(
            gateway_privacy_mock_owner().state(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )) {
            Err(err) => err,
            Ok(_) => panic!("兼容事件清理失败必须报错,不得谎称全部成功"),
        };
        assert_eq!(err, "privacy_compatibility_log_clear_failed");
        assert!(privacy_log::load_records(&dir).unwrap().is_empty());
        assert!(request_log::events(&dir, &RequestEventFilter::default())
            .unwrap()
            .is_empty());
        assert!(events_path.is_dir());
    }

    /// 2026-10-26 Task 6:明细 v2 的四个诊断维度走平铺 camelCase 参数,
    /// 交给 kaya-core 的 `PrivacyFilter` 裁决(壳层不另写匹配逻辑)。
    #[test]
    fn privacy_filter_carries_the_four_new_dimensions() {
        let f = privacy_filter(
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("prose".into()),
            Some("named_pattern".into()),
            Some("3.2.1".into()),
            Some("openai-chat".into()),
        );
        assert_eq!(f.content_kind.as_deref(), Some("prose"));
        assert_eq!(f.decision_reason.as_deref(), Some("named_pattern"));
        assert_eq!(f.app_version.as_deref(), Some("3.2.1"));
        assert_eq!(f.protocol.as_deref(), Some("openai-chat"));
        assert!(
            !f.is_empty(),
            "带新维度的筛选不得被当成「空筛选」(否则退化成全量清空)"
        );

        // 壳层不另写匹配:过滤本体在 kaya-core,这里只验参数搬运。
        let dir = tempfile::tempdir().unwrap();
        privacy_log::append_tokenize(
            dir.path(),
            &test_privacy_record("claude-code", "a@example.com"),
        )
        .unwrap();
        let matched = privacy_log::filtered_records(dir.path(), &f).unwrap();
        assert_eq!(matched.len(), 1, "四维都命中: {matched:?}");
        let mismatch = privacy_filter(
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("tool_result".into()),
            None,
            None,
            None,
        );
        assert!(
            privacy_log::filtered_records(dir.path(), &mismatch)
                .unwrap()
                .is_empty(),
            "content_kind 不匹配必须过滤掉"
        );
    }

    // —— IPC 级 wire 测试(照 agent_tune_tauri::tests 模式)——
    // 1. camelCase 顶层参数(routeEntry / appVersion / contentKind …)必须
    //    被接受(Tauri 2 默认映射的回归锁);
    // 2. snake_case 键(route_entry / app_version)**不得被当成筛选条件** ——
    //    平铺参数命令按 camelCase 取键,未知键被静默忽略而非报错(这条同时
    //    防「将来给命令加 rename_all = "snake_case" → 前端 camelCase 静默失效」);
    // 3. 响应字段 snake_case,无 camelCase 泄漏。
    fn gateway_privacy_ipc_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .invoke_handler(tauri::generate_handler![
                gateway_request_stats,
                gateway_request_events,
                gateway_privacy_records,
                gateway_privacy_clear,
                gateway_open_log,
                gateway_log_path,
            ])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("build mock app")
    }

    fn manage_privacy_mock_owner(app: &tauri::App<tauri::test::MockRuntime>) {
        let home = kaya_core::pty::env::get_home_dir().expect("fixture home");
        assert!(app.manage(test_state(&home, "kaya-test")));
    }

    fn gateway_privacy_mock_owner() -> tauri::App<tauri::test::MockRuntime> {
        let app = tauri::test::mock_app();
        manage_privacy_mock_owner(&app);
        app
    }

    fn gateway_ipc_request(cmd: &str, body: serde_json::Value) -> tauri::webview::InvokeRequest {
        tauri::webview::InvokeRequest {
            cmd: cmd.to_string(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            // Windows 上协议 URL 是 http://tauri.localhost,硬编码 tauri://
            // 会被判 remote origin(同 agents_tauri / pty_tauri 既有处理)。
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: tauri::ipc::InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.to_string(),
        }
    }

    #[test]
    fn request_commands_over_real_ipc_accept_camel_case_args() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let mut req1 = test_request_event("req-1", "claude-code", "p_a:m1", "completed");
        // 媒体维度夹具:req-1 有逐字节保真的内联媒体,req-2 没有。
        req1.media_preserved = 1;
        request_log::append(&dir, &req1).unwrap();
        request_log::append(
            &dir,
            &test_request_event("req-2", "kimi-code", "p_b:m2", "completed"),
        )
        .unwrap();

        let app = gateway_privacy_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");

        // camelCase 顶层参数(routeEntry / appVersion)必须被接受。
        let res = tauri::test::get_ipc_response(
            &webview,
            gateway_ipc_request(
                "gateway_request_events",
                serde_json::json!({ "routeEntry": "p_a:m1", "appVersion": "3.2.1" }),
            ),
        );
        let page = res
            .expect("camelCase body 必须被接受")
            .deserialize::<serde_json::Value>()
            .expect("events payload is json");
        assert_eq!(page["total"], 1, "{page}");
        assert_eq!(page["events"][0]["request_id"], "req-1", "{page}");
        // 响应字段 snake_case,无 camelCase 泄漏。
        assert!(page.get("Events").is_none(), "camelCase leak: {page}");
        let ev = &page["events"][0];
        for key in [
            "request_id",
            "route_entry",
            "app_version",
            "transformed_fields",
            "category_counts",
            "upstream_status",
        ] {
            assert!(ev.get(key).is_some(), "缺字段 {key}: {ev}");
        }
        for camel in ["requestId", "routeEntry", "appVersion", "upstreamStatus"] {
            assert!(ev.get(camel).is_none(), "camelCase leak {camel}: {ev}");
        }

        // stats 同款 camelCase。
        let res = tauri::test::get_ipc_response(
            &webview,
            gateway_ipc_request(
                "gateway_request_stats",
                serde_json::json!({ "agent": "claude-code" }),
            ),
        );
        let stats = res
            .expect("camelCase body 必须被接受")
            .deserialize::<serde_json::Value>()
            .expect("stats payload is json");
        assert_eq!(stats["total"], 1, "{stats}");
        for key in ["total", "transformed", "upstream_4xx", "restored_exact"] {
            assert!(stats.get(key).is_some(), "缺字段 {key}: {stats}");
        }

        // 媒体维度(2026-10-27 fix round 1):camelCase `media` 两条命令都认,
        // 且指标与列表同源。req-1 有媒体保留、req-2 没有。
        let res = tauri::test::get_ipc_response(
            &webview,
            gateway_ipc_request(
                "gateway_request_events",
                serde_json::json!({ "media": "preserved" }),
            ),
        );
        let page = res
            .expect("media 必须被接受")
            .deserialize::<serde_json::Value>()
            .expect("events payload is json");
        assert_eq!(page["total"], 1, "{page}");
        assert_eq!(page["events"][0]["request_id"], "req-1", "{page}");
        let res = tauri::test::get_ipc_response(
            &webview,
            gateway_ipc_request(
                "gateway_request_events",
                serde_json::json!({ "media": "none" }),
            ),
        );
        let page = res
            .expect("media 必须被接受")
            .deserialize::<serde_json::Value>()
            .expect("events payload is json");
        assert_eq!(page["total"], 1, "{page}");
        assert_eq!(page["events"][0]["request_id"], "req-2", "{page}");
        let res = tauri::test::get_ipc_response(
            &webview,
            gateway_ipc_request(
                "gateway_request_stats",
                serde_json::json!({ "media": "preserved" }),
            ),
        );
        let stats = res
            .expect("media 必须被接受")
            .deserialize::<serde_json::Value>()
            .expect("stats payload is json");
        assert_eq!(stats["total"], 1, "指标与列表必须同源: {stats}");

        // snake_case 键**不得被当成筛选条件**:Tauri 2 的平铺参数命令按
        // camelCase 取键,未知键被忽略(不是报错)—— 若哪天有人给命令加
        // `rename_all = "snake_case"`,前端 camelCase 会静默失效,本断言
        // 就是那道防线(观察到的是「筛选没生效」,不是 reject)。
        let res = tauri::test::get_ipc_response(
            &webview,
            gateway_ipc_request(
                "gateway_request_events",
                serde_json::json!({ "route_entry": "p_a:m1" }),
            ),
        );
        let page = res
            .expect("snake_case 键只是被忽略,不得让命令失败")
            .deserialize::<serde_json::Value>()
            .expect("events payload is json");
        assert_eq!(
            page["total"], 2,
            "snake_case 键不得被当成筛选条件(默认只认 camelCase): {page}"
        );
        let res = tauri::test::get_ipc_response(
            &webview,
            gateway_ipc_request(
                "gateway_request_stats",
                serde_json::json!({ "app_version": "3.2.1" }),
            ),
        );
        let stats = res
            .expect("snake_case 键只是被忽略,不得让命令失败")
            .deserialize::<serde_json::Value>()
            .expect("stats payload is json");
        assert_eq!(
            stats["total"], 2,
            "snake_case 键不得被当成筛选条件(默认只认 camelCase): {stats}"
        );
    }

    #[test]
    fn privacy_commands_over_real_ipc_accept_new_dimension_args() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        // 两条明细:四个新维度各取不同值 —— 任一维度都能单独把两条分开
        // (证明维度真的进了过滤谓词,而不是被壳层吞掉)。
        let mut prose = test_privacy_record("claude-code", "user-sLahC6hD@example.com");
        prose.content_kind = Some("prose".into());
        prose.decision_reason = Some("named_pattern".into());
        prose.app_version = Some("3.2.1".into());
        prose.protocol = Some("openai-chat".into());
        privacy_log::append_tokenize(&dir, &prose).unwrap();
        let mut tool = test_privacy_record("kimi-code", "user-k9YvjQ6U@example.com");
        tool.content_kind = Some("tool_result".into());
        tool.decision_reason = Some("epoch_ms_excluded".into());
        tool.app_version = Some("3.2.0".into());
        tool.protocol = Some("anthropic".into());
        privacy_log::append_tokenize(&dir, &tool).unwrap();

        let app = gateway_privacy_ipc_app();
        manage_privacy_mock_owner(&app);
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");

        // 明细命令的四个新维度走 camelCase 顶层参数,各自都必须能过滤。
        for (key, value) in [
            ("contentKind", "prose"),
            ("decisionReason", "named_pattern"),
            ("appVersion", "3.2.1"),
            ("protocol", "openai-chat"),
        ] {
            let res = tauri::test::get_ipc_response(
                &webview,
                gateway_ipc_request(
                    "gateway_privacy_records",
                    serde_json::json!({ "offset": 0, "limit": 50, key: value }),
                ),
            );
            let page = res
                .expect("camelCase body 必须被接受")
                .deserialize::<serde_json::Value>()
                .expect("records payload is json");
            assert_eq!(page["total"], 1, "{key} 维度必须参与过滤: {page}");
        }

        // 命中行的四个维度按 snake_case 回传(前端直接消费)。
        let res = tauri::test::get_ipc_response(
            &webview,
            gateway_ipc_request(
                "gateway_privacy_records",
                serde_json::json!({ "contentKind": "prose" }),
            ),
        );
        let page = res
            .expect("camelCase body 必须被接受")
            .deserialize::<serde_json::Value>()
            .expect("records payload is json");
        assert_eq!(page["records"][0]["content_kind"], "prose", "{page}");
        assert_eq!(
            page["records"][0]["decision_reason"], "named_pattern",
            "{page}"
        );
        assert_eq!(page["records"][0]["app_version"], "3.2.1", "{page}");
        assert_eq!(page["records"][0]["protocol"], "openai-chat", "{page}");

        // snake_case 键**不得被当成筛选条件**(Tauri 2 平铺参数只认
        // camelCase,未知键被忽略)—— 这条断言防「有人给命令加
        // rename_all = snake_case」导致前端 camelCase 静默失效。
        let res = tauri::test::get_ipc_response(
            &webview,
            gateway_ipc_request(
                "gateway_privacy_records",
                serde_json::json!({ "content_kind": "prose" }),
            ),
        );
        let page = res
            .expect("snake_case 键只是被忽略,不得让命令失败")
            .deserialize::<serde_json::Value>()
            .expect("records payload is json");
        assert_eq!(
            page["total"], 2,
            "snake_case 键不得被当成筛选条件(默认只认 camelCase): {page}"
        );

        // 清空命令同样走 camelCase(四个新维度)—— 只删命中的那一条。
        let res = tauri::test::get_ipc_response(
            &webview,
            gateway_ipc_request(
                "gateway_privacy_clear",
                serde_json::json!({ "contentKind": "prose" }),
            ),
        );
        let cleared = res
            .expect("camelCase body 必须被接受")
            .deserialize::<serde_json::Value>()
            .expect("clear payload is json");
        assert_eq!(cleared["cleared"], 1, "{cleared}");
        let left = privacy_log::load_records(&dir).unwrap();
        assert_eq!(left.len(), 1, "只删命中的那一条: {left:?}");
        assert_eq!(left[0].content_kind.as_deref(), Some("tool_result"));
    }

    #[test]
    fn log_commands_real_ipc_fixed_path_and_missing_state() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let temp = tempfile::tempdir().unwrap();
        let app = gateway_privacy_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        for cmd in ["gateway_log_path", "gateway_open_log"] {
            let result = tauri::test::get_ipc_response(
                &webview,
                gateway_ipc_request(cmd, serde_json::json!({"kind":"privacy"})),
            );
            assert!(format!("{result:?}").contains("gateway_log_state_unavailable"));
        }
        let state = test_state(temp.path(), "log-fixture");
        state.core.set_app_log_dir(temp.path().join("app-log"));
        state.core.set_privacy_dir(temp.path().join("privacy"));
        app.manage(state);
        for (kind, file) in [
            ("privacy", "privacy-events.jsonl"),
            ("request", "request-events.jsonl"),
            ("compatibility", "compatibility-events.jsonl"),
        ] {
            let value = tauri::test::get_ipc_response(
                &webview,
                gateway_ipc_request("gateway_log_path", serde_json::json!({"kind":kind})),
            )
            .unwrap()
            .deserialize::<String>()
            .unwrap();
            assert_eq!(
                Path::new(&value),
                temp.path().join(".kaya/gateway").join(file)
            );
            let missing = tauri::test::get_ipc_response(
                &webview,
                gateway_ipc_request("gateway_open_log", serde_json::json!({"kind":kind})),
            );
            assert!(format!("{missing:?}").contains("gateway_log_not_found"));
        }
    }

    #[test]
    fn privacy_route_entry_real_ipc_camel_case_filters_snake_case_is_ignored() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = privacy_dir().unwrap();
        let app = gateway_privacy_ipc_app();
        manage_privacy_mock_owner(&app);
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        for key in ["routeEntry", "route_entry"] {
            for route in ["fixture:a", "fixture:b"] {
                let mut record = test_privacy_record("codex", route);
                record.route_entry = route.into();
                privacy_log::append_tokenize(&dir, &record).unwrap();
            }
            let page = tauri::test::get_ipc_response(
                &webview,
                gateway_ipc_request(
                    "gateway_privacy_records",
                    serde_json::json!({key:"fixture:a"}),
                ),
            )
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
            assert_eq!(page["total"], if key == "routeEntry" { 1 } else { 2 });
            let cleared = tauri::test::get_ipc_response(
                &webview,
                gateway_ipc_request(
                    "gateway_privacy_clear",
                    serde_json::json!({key:"fixture:a"}),
                ),
            )
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
            assert_eq!(cleared["cleared"], if key == "routeEntry" { 1 } else { 2 });
            privacy_log::clear(&dir).unwrap();
        }
    }

    #[test]
    fn privacy_clear_real_ipc_cannot_erase_foreign_owner_logs() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let home = kaya_core::pty::env::get_home_dir().unwrap();
        let dir = privacy_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        privacy_log::append_tokenize(&dir, &test_privacy_record("codex", "fixture")).unwrap();
        assert!(matches!(
            config::claim_owner(&home, "other-variant", 0),
            OwnerClaim::Acquired
        ));
        let app = gateway_privacy_ipc_app();
        manage_privacy_mock_owner(&app);
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();

        let response = tauri::test::get_ipc_response(
            &webview,
            gateway_ipc_request("gateway_privacy_clear", serde_json::json!({})),
        );
        assert!(matches!(response, Err(error) if error == "gateway_owner_blocked:other-variant"));
        assert_eq!(privacy_log::load_records(&dir).unwrap().len(), 1);
    }

    #[test]
    fn open_log_ipc_rejects_arbitrary_file_kind() {
        let app = gateway_privacy_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        for cmd in ["gateway_open_log", "gateway_log_path"] {
            let res = tauri::test::get_ipc_response(
                &webview,
                gateway_ipc_request(cmd, serde_json::json!({ "kind": "../other" })),
            );
            assert!(
                format!("{res:?}").contains("gateway_log_kind_invalid"),
                "未知类型须先于state/打开拒绝: {res:?}"
            );
        }
    }

    #[tokio::test]
    async fn consumer_grant_lifecycle_and_route_resolution() {
        use kaya_core::gateway::consumer_capability::ConsumerKind;
        use kaya_core::process::identity::ProcessIdentity;
        use std::net::{IpAddr, Ipv4Addr};

        let t = tempfile::tempdir().unwrap();
        let cfg = GatewayConfig {
            port: 0,
            ..GatewayConfig::default()
        };
        config::save_config(t.path(), &cfg).unwrap();
        let state = test_state(t.path(), "kaya-consumer-test");

        let proc_id = ProcessIdentity {
            pid: 4242,
            started_at: 777,
        };
        let valid_route = EntryRoute {
            base_url: "https://api.deepseek.com/v1".to_string(),
            model: "deepseek-v4.1-flash".to_string(),
            api_key: Some("real-key".to_string()),
            auth: RouteAuth::Bearer,
            oauth_bearer: false,
            oauth_preset_id: None,
            provider_id: "p_ds".to_string(),
            protocol: Some(Protocol::OpenAiResponses),
            adapter: None,
            route_id: "p_ds:deepseek-v4.1-flash".to_string(),
            alias: "deepseek-v4-1-flash".to_string(),
            extra_headers: Vec::new(),
            session_fallback: None,
            account_id: None,
            upstream_flavor: None,
        };

        // 网关未运行:live_endpoint = None,解析与签发均 fail-closed 返回 gateway_unavailable。
        assert!(state.live_endpoint().is_none());
        assert_eq!(
            state
                .resolve_consumer_route("p_ds", "deepseek-v4.1-flash", Protocol::OpenAiResponses)
                .unwrap_err(),
            "gateway_unavailable"
        );
        assert_eq!(
            state
                .install_consumer_grant(
                    ConsumerKind::CodexMainChat,
                    proc_id,
                    valid_route.clone(),
                    state.core.snapshot_revision(),
                    300,
                )
                .unwrap_err(),
            "gateway_unavailable"
        );

        // 启动网关监听。
        let endpoint = state
            .start_live_listener_for_test()
            .await
            .expect("running gateway must expose live_endpoint");
        assert_eq!(endpoint.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!(endpoint.port() > 0);

        // 写入库文件:p_ds 含启用模型与禁用模型,验证 model_disabled 裁决。
        let store_dir = t.path().join(".kaya");
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::write(
            store_dir.join("model-library.json"),
            serde_json::json!({
                "version": 2,
                "providers": [{
                    "id": "p_ds",
                    "name": "DeepSeek",
                    "openai": {"base_url": "https://api.deepseek.com/v1", "enabled": true, "wire": "responses"},
                    "models": [
                        {"id": "deepseek-v4.1-flash", "enabled": true},
                        {"id": "disabled-model", "enabled": false}
                    ]
                }]
            })
            .to_string(),
        )
        .unwrap();

        let local_route = EntryRoute {
            base_url: "http://127.0.0.1:11434/v1".to_string(),
            model: "qwen-local".to_string(),
            api_key: None,
            auth: RouteAuth::Passthrough,
            provider_id: "p_local".to_string(),
            protocol: Some(Protocol::OpenAiResponses),
            route_id: "p_local:qwen-local".to_string(),
            alias: "qwen-local".to_string(),
            ..EntryRoute::default()
        };
        let nokey_route = EntryRoute {
            base_url: "https://api.example.com/v1".to_string(),
            model: "remote-nokey".to_string(),
            api_key: None,
            auth: RouteAuth::Passthrough,
            provider_id: "p_nokey".to_string(),
            protocol: Some(Protocol::OpenAiResponses),
            route_id: "p_nokey:remote-nokey".to_string(),
            alias: "remote-nokey".to_string(),
            ..EntryRoute::default()
        };
        let chatgpt_route = EntryRoute {
            base_url: "https://chatgpt.com/backend-api/codex".to_string(),
            model: "gpt-5".to_string(),
            api_key: Some("oauth-token".to_string()),
            auth: RouteAuth::Bearer,
            oauth_bearer: true,
            provider_id: "p_chatgpt".to_string(),
            protocol: Some(Protocol::OpenAiResponses),
            route_id: "p_chatgpt:gpt-5".to_string(),
            alias: "gpt-5".to_string(),
            account_id: Some("acct-1".to_string()),
            upstream_flavor: Some(UpstreamFlavor::ChatgptResponses),
            ..EntryRoute::default()
        };
        let disabled_stale_route = EntryRoute {
            model: "disabled-model".to_string(),
            route_id: "p_ds:disabled-model".to_string(),
            alias: "disabled-model".to_string(),
            ..valid_route.clone()
        };

        let mut catalog = HashMap::new();
        catalog.insert(
            "p_ds:deepseek-v4.1-flash".to_string(),
            CatalogEntry {
                provider_id: "p_ds".to_string(),
                model_id: "deepseek-v4.1-flash".to_string(),
                routes: [(Protocol::OpenAiResponses, valid_route.clone())]
                    .into_iter()
                    .collect(),
                ..CatalogEntry::default()
            },
        );
        catalog.insert(
            "p_local:qwen-local".to_string(),
            CatalogEntry {
                provider_id: "p_local".to_string(),
                model_id: "qwen-local".to_string(),
                routes: [(Protocol::OpenAiResponses, local_route)]
                    .into_iter()
                    .collect(),
                ..CatalogEntry::default()
            },
        );
        catalog.insert(
            "p_nokey:remote-nokey".to_string(),
            CatalogEntry {
                provider_id: "p_nokey".to_string(),
                model_id: "remote-nokey".to_string(),
                routes: [(Protocol::OpenAiResponses, nokey_route)]
                    .into_iter()
                    .collect(),
                ..CatalogEntry::default()
            },
        );
        catalog.insert(
            "p_chatgpt:gpt-5".to_string(),
            CatalogEntry {
                provider_id: "p_chatgpt".to_string(),
                model_id: "gpt-5".to_string(),
                routes: [(Protocol::OpenAiResponses, chatgpt_route)]
                    .into_iter()
                    .collect(),
                ..CatalogEntry::default()
            },
        );
        catalog.insert(
            "p_ds:disabled-model".to_string(),
            CatalogEntry {
                provider_id: "p_ds".to_string(),
                model_id: "disabled-model".to_string(),
                routes: [(Protocol::OpenAiResponses, disabled_stale_route)]
                    .into_iter()
                    .collect(),
                ..CatalogEntry::default()
            },
        );

        let snap = RouteSnapshot::assemble(
            HashMap::new(),
            HashMap::new(),
            catalog,
            ScrubLevel::Minimal,
            false,
            config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
        );
        state.core.swap_snapshot(snap);

        // 合法远程路由 + 本地免 key 路由放行。
        let (resolved, rev) = state
            .resolve_consumer_route("p_ds", "deepseek-v4.1-flash", Protocol::OpenAiResponses)
            .expect("enabled credentialed route must resolve");
        assert_eq!(resolved.model, "deepseek-v4.1-flash");
        assert_eq!(rev, state.core.snapshot_revision());

        let (resolved_local, rev_local) = state
            .resolve_consumer_route("p_local", "qwen-local", Protocol::OpenAiResponses)
            .expect("local keyless route must resolve");
        assert_eq!(resolved_local.model, "qwen-local");
        assert_eq!(rev_local, rev);

        // 各类负向裁决固定码。
        assert_eq!(
            state
                .resolve_consumer_route("p_ds", "deepseek-v4.1-flash", Protocol::Anthropic)
                .unwrap_err(),
            "model_unsupported"
        );
        assert_eq!(
            state
                .resolve_consumer_route("p_missing", "nope", Protocol::OpenAiResponses)
                .unwrap_err(),
            "model_unsupported"
        );
        assert_eq!(
            state
                .resolve_consumer_route("p_chatgpt", "gpt-5", Protocol::OpenAiResponses)
                .unwrap_err(),
            "chatgpt_subscription_unqualified"
        );
        assert_eq!(
            state
                .resolve_consumer_route("p_nokey", "remote-nokey", Protocol::OpenAiResponses)
                .unwrap_err(),
            "credential_missing"
        );
        assert_eq!(
            state
                .resolve_consumer_route("p_ds", "disabled-model", Protocol::OpenAiResponses)
                .unwrap_err(),
            "model_disabled"
        );

        // 签发（含预签发 token 绑定）/ 撤销 / revision 漂移拒绝。
        let preissued = issue_production_token();
        let preissued_raw = preissued.as_str().to_string();
        let grant_a = state
            .install_consumer_grant_with_token(
                preissued,
                ConsumerKind::CodexMainChat,
                proc_id,
                resolved,
                rev,
                300,
            )
            .expect("install grant A with pre-issued token must succeed");
        assert_eq!(grant_a.token.as_str(), preissued_raw);
        let grant_b = state
            .install_consumer_grant(
                ConsumerKind::NativeKayaChat,
                ProcessIdentity {
                    pid: 4243,
                    started_at: 778,
                },
                resolved_local,
                rev,
                300,
            )
            .expect("install grant B on same revision must succeed");
        assert_eq!(grant_a.revision, rev);
        assert_eq!(grant_b.revision, rev);
        assert!(state.revoke_consumer_grant(&grant_a.token_key));
        assert!(!state.revoke_consumer_grant(&grant_a.token_key));

        state.core.swap_snapshot(RouteSnapshot::default());
        assert_eq!(
            state
                .install_consumer_grant(ConsumerKind::CodexMainChat, proc_id, valid_route, rev, 300)
                .unwrap_err(),
            "consumer_revision_drift"
        );

        state.stop_live_listener_for_test().await;
        assert!(state.live_endpoint().is_none());
    }

    #[test]
    fn chat_gateway_default_on_migration_enables_fresh_and_v1_installs_without_touching_cli_bindings(
    ) {
        // ① 全新目录默认只启用内部访问，迁移不创建 model-library.json。
        let fresh = tempfile::tempdir().unwrap();
        let _state = test_state(fresh.path(), "kaya-test");
        let cfg = config::load_config(fresh.path());
        assert!(cfg.listener_enabled());
        assert!(!cfg.enabled);
        assert_eq!(cfg.scrub_level.as_deref(), Some("strict"));
        assert_eq!(cfg.scrub_level_decoupled, Some(true));
        assert_eq!(
            config::load_migration_state(fresh.path()).version,
            config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON
        );
        assert!(
            !fresh
                .path()
                .join(".kaya")
                .join("model-library.json")
                .exists(),
            "迁移绝不创建或修改 model-library.json"
        );

        // ② v1 安装升级（含用户显式 scrub_level 与外部 CLI via_gateway=false 绑定）：
        //    升级保留原外部访问权限、用户 scrub_level 与 CLI via_gateway。
        let v1_dir = tempfile::tempdir().unwrap();
        let v1_cfg = GatewayConfig {
            enabled: false,
            scrub_level: Some("aggressive".to_string()),
            scrub_level_decoupled: Some(true),
            ..GatewayConfig::default()
        };
        config::save_config(v1_dir.path(), &v1_cfg).unwrap();
        config::save_migration_state(
            v1_dir.path(),
            &config::MigrationState {
                version: config::MIGRATION_SCRUB_LEVEL_DECOUPLED,
            },
        )
        .unwrap();
        let kaya_dir = v1_dir.path().join(".kaya");
        std::fs::create_dir_all(&kaya_dir).unwrap();
        let library_json = serde_json::json!({
            "version": 2,
            "providers": [{
                "id": "p_ds",
                "name": "DeepSeek",
                "openai": {"base_url": "https://api.deepseek.com/v1", "enabled": true, "wire": "chat"},
                "models": [{"id": "deepseek-chat", "enabled": true}]
            }],
            "bindings": {
                "codex": {"provider_id": "p_ds", "model_id": "deepseek-chat", "via_gateway": false}
            }
        })
        .to_string();
        let library_path = kaya_dir.join("model-library.json");
        std::fs::write(&library_path, &library_json).unwrap();

        let state_v1 = test_state(v1_dir.path(), "kaya-test");
        assert_eq!(
            status_of(&state_v1).scrub_level,
            ScrubLevel::Strict.frontend_name()
        );
        let upgraded = config::load_config(v1_dir.path());
        assert!(upgraded.listener_enabled());
        assert!(!upgraded.enabled);
        assert_eq!(upgraded.scrub_level.as_deref(), Some("aggressive"));
        assert_eq!(
            config::load_migration_state(v1_dir.path()).version,
            config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON
        );
        assert_eq!(
            std::fs::read_to_string(&library_path).unwrap(),
            library_json,
            "迁移不得改写 model-library.json 中的外部 CLI via_gateway 绑定"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn full_gateway_boot_backfills_cli_intent_from_legacy_access_setting() {
        assert_no_agent_home_override();
        for external_enabled in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path();
            config::save_config(
                home,
                &GatewayConfig {
                    enabled: external_enabled,
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            config::save_migration_state(
                home,
                &config::MigrationState {
                    version: config::MIGRATION_SCRUB_LEVEL_DECOUPLED,
                },
            )
            .unwrap();
            let library = serde_json::json!({
                "version": 2,
                "providers": [{
                    "id": "p_b0070001", "name": "Test",
                    "openai": {"base_url":"http://127.0.0.1:9/v1", "wire":"both", "enabled":true},
                    "anthropic": {"base_url":"http://127.0.0.1:9", "enabled":true},
                    "models": [{ "id":"m1", "enabled":true }]
                }],
                "bindings": {
                    "kimi-code": {"provider_id":"p_b0070001", "model_id":"m1"},
                    "claude-code": {"provider_id":"p_b0070001", "model_id":"m1", "via_gateway":true},
                    "opencode": {"provider_id":"p_b0070001", "model_id":"m1", "via_gateway":false}
                }
            });
            let library_path = write_library(home, &library.to_string());
            let legacy = home.join(".kaya/agent-providers.json");
            let make_keys = || {
                FakeKeys(StdHashMap::from([(
                    model_library::api_key_name("p_b0070001"),
                    "test-key".into(),
                )]))
            };
            let snapshot = || {
                let store = model_library::load_library(&library_path).unwrap();
                build_route_snapshot_with(
                    home,
                    &model_library::providers_of(&store).unwrap(),
                    &model_library::bindings_detail_of(&store),
                    None,
                    &mut make_keys(),
                    &HashMap::new(),
                )
            };
            let state = test_state(home, "kaya-test");
            gateway_boot_with(
                &state,
                |push| {
                    let (snapshot, notes) = snapshot();
                    std::future::ready(Ok(Some(StagedRouteSnapshot {
                        push,
                        snapshot,
                        notes,
                    })))
                },
                async {
                    let out = model_library::run_library_op_with_mode(
                        &library_path,
                        &legacy,
                        home,
                        model_library::LibraryOp::List,
                        &mut make_keys(),
                        || state.sync_gateway_snapshot(),
                    );
                    assert!(out.result.is_ok(), "{:?}", out.result);
                    assert!(out
                        .notes
                        .iter()
                        .any(|note| note.event_is("gateway_via_backfill")));
                    state.core.swap_snapshot(snapshot().0);
                },
            )
            .await;
            let status = status_of(&state);
            assert!(status.app_enabled && status.running);
            assert_eq!(status.enabled, external_enabled);
            let persisted = model_library::load_library(&library_path).unwrap();
            let bindings = model_library::bindings_detail_of(&persisted);
            assert_eq!(bindings["kimi-code"].via_gateway, Some(external_enabled));
            assert_eq!(bindings["claude-code"].via_gateway, Some(true));
            assert_eq!(bindings["opencode"].via_gateway, Some(false));
            state.stop_live_listener_for_test().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_chat_projection_and_forward_use_chat_endpoint_while_cli_keeps_openai() {
        use crate::native_gateway_chat::{
            resolve_native_gateway_client_with_state, NativeChatRouteSpec,
        };
        use futures::StreamExt;
        use kaya_core::llm::client::ChatRequest;
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let upstream = MockServer::start().await;
        let native_expected = format!("{}/native-chat", upstream.uri());
        let cli_expected = format!("{}/cli/v1", upstream.uri());
        Mock::given(path("/native-chat/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"native\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                "text/event-stream",
            )).expect(1).mount(&upstream).await;
        Mock::given(path("/cli/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok":true})))
            .expect(1)
            .mount(&upstream)
            .await;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        config::save_config(
            home,
            &GatewayConfig {
                enabled: true,
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let library = serde_json::json!({
            "version": 2,
            "providers": [{"id":"p_d0a10001", "name":"Dual",
                "chat":{"base_url":format!("{native_expected}/"), "thinking":"auto", "enabled":true},
                "openai":{"base_url":cli_expected, "wire":"chat", "enabled":true},
                "models":[{"id":"m1", "slug":"dual", "enabled":true}]
            }]
        });
        let library_path = write_library(home, &library.to_string());
        let store = model_library::load_library(&library_path).unwrap();
        let providers = model_library::providers_of(&store).unwrap();
        let target =
            crate::provider_chat::resolve_chat_target(&providers, "p_d0a10001", "m1").unwrap();
        let mut keys = FakeKeys(StdHashMap::from([(
            model_library::api_key_name("p_d0a10001"),
            "test-key".into(),
        )]));
        let (snapshot, _) = build_route_snapshot_with(
            home,
            &providers,
            &Default::default(),
            None,
            &mut keys,
            &HashMap::new(),
        );
        assert_eq!(
            snapshot.catalog["p_d0a10001:m1"].routes[&Protocol::OpenAiChat].base_url,
            cli_expected
        );
        assert_eq!(
            snapshot
                .native_chat_route("p_d0a10001:m1")
                .unwrap()
                .base_url,
            kaya_core::llm::openai_compatible::normalize_base_url(&target.base_url)
        );

        let state = test_state(home, "kaya-test");
        state.core.set_app_log(false);
        state.core.set_audit(false);
        state.core.set_usage(false);
        state.core.set_privacy(false);
        state.core.swap_snapshot(snapshot.clone());
        let endpoint = state.start_live_listener_for_test().await.unwrap();
        let resolved = resolve_native_gateway_client_with_state(
            &state,
            NativeChatRouteSpec::Library {
                provider_id: "p_d0a10001".into(),
                model: "m1".into(),
            },
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(resolved.base_url, native_expected);
        let (_abort, rx) = tokio::sync::watch::channel(false);
        let request = ChatRequest::one_shot("m1".into(), "test".into(), Vec::new());
        let events = resolved
            .client
            .stream_chat(request.clone(), rx.clone())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().any(|event| matches!(event, Ok(kaya_core::llm::types::StreamEvent::TextDelta { delta, .. }) if delta == "native")));

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let cli = http
            .post(format!("http://{endpoint}/v1/chat/completions"))
            .json(&serde_json::json!({"model":"kaya/dual","messages":[]}))
            .send()
            .await
            .unwrap();
        assert_eq!(cli.status().as_u16(), 200);
        let _ = cli.bytes().await.unwrap();

        let mut changed = snapshot;
        changed
            .native_chat_routes
            .as_mut()
            .unwrap()
            .get_mut("p_d0a10001:m1")
            .unwrap()
            .base_url = cli_expected;
        state.core.swap_snapshot(changed);
        let refused = resolved.client.stream_chat(request, rx).await;
        assert!(
            matches!(refused, Err(kaya_core::llm::client::LlmError::Api(code)) if code == "gateway_route_revoked")
        );
        assert_eq!(upstream.received_requests().await.unwrap().len(), 2);
        state.stop_live_listener_for_test().await;
    }

    #[test]
    fn chat_gateway_default_on_migration_respects_explicit_disable_and_downgrade() {
        let t = tempfile::tempdir().unwrap();
        let _ = test_state(t.path(), "kaya-test");
        assert!(config::load_config(t.path()).listener_enabled());
        assert_eq!(
            config::load_migration_state(t.path()).version,
            config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON
        );

        // 遗留的 app_enabled=false 会在构造期迁移为内部监听常驻，同时保留外部访问关闭。
        let mut cfg = config::load_config(t.path());
        disable_gateway_config(&mut cfg);
        config::save_config(t.path(), &cfg).unwrap();

        // 重启：内部监听意图收敛为 true，外部访问仍为 false。
        let _ = test_state(t.path(), "kaya-test");
        let restarted = config::load_config(t.path());
        assert!(restarted.listener_enabled());
        assert_eq!(restarted.app_enabled, Some(true));
        assert!(!restarted.enabled);

        // 降级运行旧版写回 config（丢弃未知字段 scrub_level_decoupled 与 app_enabled，保持 enabled=false），再升级：
        // 独立版本戳阻止重跑 scrub_level 迁移，同时内部监听常驻、外部访问保持关闭。
        let legacy = GatewayConfig {
            enabled: false,
            scrub_level: Some("aggressive".to_string()),
            scrub_level_decoupled: None,
            ..GatewayConfig::default()
        };
        config::save_config(t.path(), &legacy).unwrap();
        let state = test_state(t.path(), "kaya-test");
        assert_eq!(
            status_of(&state).scrub_level,
            ScrubLevel::Strict.frontend_name()
        );
        let after = config::load_config(t.path());
        assert!(after.listener_enabled());
        assert_eq!(after.app_enabled, Some(true));
        assert!(!after.enabled);
        assert_eq!(after.scrub_level_decoupled, Some(true));
        assert_eq!(
            config::load_migration_state(t.path()).version,
            config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON
        );
    }

    #[test]
    fn prerelease_shared_switch_does_not_establish_external_consent() {
        for enabled in [true, false] {
            let t = tempfile::tempdir().unwrap();
            config::save_config(
                t.path(),
                &GatewayConfig {
                    enabled,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            config::save_migration_state(
                t.path(),
                &config::MigrationState {
                    version: config::MIGRATION_LEGACY_SHARED_GATEWAY_DEFAULT_ON,
                },
            )
            .unwrap();
            let _state = test_state(t.path(), "kaya-test");
            let cfg = config::load_config(t.path());
            assert!(cfg.listener_enabled());
            assert_eq!(cfg.app_enabled, Some(true));
            assert!(!cfg.enabled);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_retries_the_permission_migration_after_transient_constructor_failure() {
        let t = tempfile::tempdir().unwrap();
        config::save_config(
            t.path(),
            &GatewayConfig {
                enabled: true,
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        config::save_migration_state(
            t.path(),
            &config::MigrationState {
                version: config::MIGRATION_LEGACY_SHARED_GATEWAY_DEFAULT_ON,
            },
        )
        .unwrap();
        let blocker = t.path().join(".kaya/gateway/config.json.tmp");
        std::fs::create_dir(&blocker).unwrap();
        let state = test_state(t.path(), "kaya-test");
        assert_eq!(
            config::load_migration_state(t.path()).version,
            config::MIGRATION_LEGACY_SHARED_GATEWAY_DEFAULT_ON
        );
        std::fs::remove_dir(&blocker).unwrap();
        state.start_live_listener_for_test().await.unwrap();
        let status = status_of(&state);
        assert!(status.app_enabled && status.running);
        assert!(!status.enabled);
        state.stop_live_listener_for_test().await;
    }

    #[test]
    fn chat_gateway_default_on_migration_skips_when_foreign_owned_and_retries_on_write_failure() {
        // ① ForeignOwned 零写盘：config.json 与 migrations.json 均保持原样。
        let foreign_dir = tempfile::tempdir().unwrap();
        let initial_cfg = GatewayConfig {
            enabled: false,
            scrub_level: Some("aggressive".to_string()),
            scrub_level_decoupled: Some(true),
            ..GatewayConfig::default()
        };
        config::save_config(foreign_dir.path(), &initial_cfg).unwrap();
        config::save_migration_state(
            foreign_dir.path(),
            &config::MigrationState {
                version: config::MIGRATION_SCRUB_LEVEL_DECOUPLED,
            },
        )
        .unwrap();
        let cfg_raw_before =
            std::fs::read_to_string(foreign_dir.path().join(".kaya/gateway/config.json")).unwrap();
        let mig_raw_before =
            std::fs::read_to_string(config::migration_state_path(foreign_dir.path())).unwrap();
        match config::claim_owner(foreign_dir.path(), "kaya-cli", 19737) {
            OwnerClaim::Acquired => {}
            other => panic!("claim must succeed, got {other:?}"),
        }
        let _foreign_state = test_state(foreign_dir.path(), "kaya-test");
        assert_eq!(
            std::fs::read_to_string(foreign_dir.path().join(".kaya/gateway/config.json")).unwrap(),
            cfg_raw_before,
            "ForeignOwned 时不得写 config.json"
        );
        assert_eq!(
            std::fs::read_to_string(config::migration_state_path(foreign_dir.path())).unwrap(),
            mig_raw_before,
            "ForeignOwned 时不得写 migrations.json"
        );
        assert!(!foreign_dir.path().join(".kaya/gateway/token.key").exists());

        // ② config.json.tmp 被目录占位导致写盘失败时，不得推进迁移版本戳；故障解除后重试成功。
        let retry_dir = tempfile::tempdir().unwrap();
        let v1_cfg = GatewayConfig {
            enabled: false,
            scrub_level: Some("strict".to_string()),
            scrub_level_decoupled: Some(true),
            ..GatewayConfig::default()
        };
        config::save_config(retry_dir.path(), &v1_cfg).unwrap();
        config::save_migration_state(
            retry_dir.path(),
            &config::MigrationState {
                version: config::MIGRATION_SCRUB_LEVEL_DECOUPLED,
            },
        )
        .unwrap();
        let tmp_blocker = retry_dir.path().join(".kaya/gateway/config.json.tmp");
        std::fs::create_dir(&tmp_blocker).unwrap();

        let _ = test_state(retry_dir.path(), "kaya-test");
        assert_eq!(
            config::load_migration_state(retry_dir.path()).version,
            config::MIGRATION_SCRUB_LEVEL_DECOUPLED,
            "save_config 失败时不得推进迁移版本戳"
        );
        assert_eq!(config::load_config(retry_dir.path()).app_enabled, None);

        std::fs::remove_dir(&tmp_blocker).unwrap();
        let _ = test_state(retry_dir.path(), "kaya-test");
        assert_eq!(
            config::load_migration_state(retry_dir.path()).version,
            config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON
        );
        assert_eq!(
            config::load_config(retry_dir.path()).app_enabled,
            Some(true)
        );
        assert!(config::load_config(retry_dir.path()).listener_enabled());
        assert!(!config::load_config(retry_dir.path()).enabled);
    }

    #[tokio::test]
    async fn wait_for_boot_settle_returns_immediately_when_settled_and_wakes_on_transition() {
        let t = tempfile::tempdir().unwrap();
        let state = std::sync::Arc::new(test_state(t.path(), "kaya-test"));
        // 初始为 true，即时返回。
        tokio::time::timeout(
            Duration::from_millis(200),
            state.wait_for_boot_settle(Duration::from_secs(5)),
        )
        .await
        .expect("settled state must return immediately");

        // 模拟 spawn_gateway_boot 置 false + BootSettleGuard 退出置 true。
        let _ = state.boot_settled.send_replace(false);
        let waiter = {
            let s = state.clone();
            tokio::spawn(async move {
                s.wait_for_boot_settle(Duration::from_secs(5)).await;
            })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "未收敛前必须等待");
        {
            let _guard = BootSettleGuard(std::sync::Arc::clone(&state.boot_settled));
        }
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("BootSettleGuard drop must wake waiter")
            .unwrap();
    }

    #[tokio::test]
    async fn gateway_route_auth_hook_builtin_cas_mark_expired_and_no_credential_sentinels() {
        let auth = AuthState::new(false);
        *auth.chat_token_cache.lock() = Some((
            std::time::Instant::now(),
            "jwt-current".to_string(),
            crate::auth_region::Region::Cn,
            false,
        ));

        assert!(is_route_no_credential_error("entitlement:not_logged_in"));
        assert!(is_route_no_credential_error("oauth_expired"));
        assert!(!is_route_no_credential_error("refresh failed: 500"));

        // CAS 保护：拒绝旧 token 不得清掉较新的缓存 token。
        clear_builtin_chat_token_cache_if_matches(&auth, "jwt-stale");
        assert_eq!(
            auth.chat_token_cache
                .lock()
                .as_ref()
                .map(|(_, tok, _, _)| tok.as_str()),
            Some("jwt-current")
        );

        // 命中当前缓存 token 时清除。
        clear_builtin_chat_token_cache_if_matches(&auth, "jwt-current");
        assert!(auth.chat_token_cache.lock().is_none());
    }

    #[test]
    fn boot_starts_listener_even_when_disk_has_stale_app_enabled_false() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        rt.block_on(async {
            let t = tempfile::tempdir().unwrap();
            config::save_migration_state(
                t.path(),
                &config::MigrationState {
                    version: config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON,
                },
            )
            .unwrap();
            let stale_cfg = GatewayConfig {
                enabled: false,
                app_enabled: Some(false),
                port: 0,
                scrub_level_decoupled: Some(true),
                ..GatewayConfig::default()
            };
            config::save_config(t.path(), &stale_cfg).unwrap();
            let state = test_state(t.path(), "kaya-test");
            // 即使构造期之后盘上仍留有历史 app_enabled=false，boot 仍须收敛并拉起内部监听。
            config::save_config(t.path(), &stale_cfg).unwrap();

            gateway_boot_with(
                &state,
                |push| {
                    std::future::ready(Ok(Some(StagedRouteSnapshot {
                        push,
                        snapshot: RouteSnapshot::default(),
                        notes: SnapshotNotes::default(),
                    })))
                },
                async {},
            )
            .await;

            let status = status_of(&state);
            assert!(status.running && status.app_enabled && !status.enabled);
            let persisted = config::load_config(t.path());
            assert_eq!(persisted.app_enabled, Some(true));
            assert!(!persisted.enabled);
            state.stop_live_listener_for_test().await;
        });
    }

    #[test]
    fn boot_failure_preserves_external_enabled_and_releases_owner() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let isolated_home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        rt.block_on(async {
            let t = tempfile::tempdir().unwrap();
            config::save_migration_state(
                t.path(),
                &config::MigrationState {
                    version: config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON,
                },
            )
            .unwrap();
            config::save_config(
                t.path(),
                &GatewayConfig {
                    enabled: true,
                    app_enabled: Some(true),
                    port: 0,
                    scrub_level_decoupled: Some(true),
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let state = test_state(t.path(), "kaya-test");
            let reconciled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let reconciled_flag = std::sync::Arc::clone(&reconciled);

            gateway_boot_with(
                &state,
                |_push| std::future::ready(Err("injected stage failure".to_string())),
                async move {
                    reconciled_flag.store(true, Ordering::SeqCst);
                },
            )
            .await;

            assert!(!status_of(&state).running);
            assert!(reconciled.load(Ordering::SeqCst));
            let persisted = config::load_config(t.path());
            assert!(persisted.enabled);
            assert_ne!(persisted.app_enabled, Some(false));
            assert!(config::current_owner(t.path()).is_none());
            let log_dir = kaya_core::app_log::io::app_log_dir();
            assert!(
                log_dir.starts_with(&isolated_home),
                "app_log_dir escaped isolated HOME: {log_dir:?} vs {isolated_home:?}"
            );
            let logs = std::fs::read_dir(&log_dir)
                .expect("isolated app_log_dir must contain boot failure log")
                .filter_map(Result::ok)
                .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                logs.contains("gateway_boot_enable_failed"),
                "expected gateway_boot_enable_failed in isolated log: {logs}"
            );
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ensure_app_gateway_running_with_recovers_stopped_listener_and_serializes_concurrent_callers(
    ) {
        let t = tempfile::tempdir().unwrap();
        config::save_config(
            t.path(),
            &GatewayConfig {
                enabled: false,
                app_enabled: Some(true),
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let state = std::sync::Arc::new(test_state(t.path(), "kaya-test"));
        assert!(state.live_endpoint().is_none());

        let stage_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sync_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());

        let run_call = |wait_on_first: bool| {
            let state = std::sync::Arc::clone(&state);
            let stage_calls = std::sync::Arc::clone(&stage_calls);
            let sync_calls = std::sync::Arc::clone(&sync_calls);
            let entered = std::sync::Arc::clone(&entered);
            let release = std::sync::Arc::clone(&release);
            async move {
                ensure_app_gateway_running_with(
                    &state,
                    true,
                    |push| {
                        let idx = stage_calls.fetch_add(1, Ordering::SeqCst);
                        let entered = std::sync::Arc::clone(&entered);
                        let release = std::sync::Arc::clone(&release);
                        let staged = StagedRouteSnapshot {
                            push,
                            snapshot: RouteSnapshot::default(),
                            notes: SnapshotNotes::default(),
                        };
                        async move {
                            if wait_on_first && idx == 0 {
                                entered.notify_one();
                                release.notified().await;
                            }
                            Ok(Some(staged))
                        }
                    },
                    || {
                        let sync_calls = std::sync::Arc::clone(&sync_calls);
                        async move {
                            sync_calls.fetch_add(1, Ordering::SeqCst);
                        }
                    },
                )
                .await
            }
        };

        let first = tokio::spawn(run_call(true));
        entered.notified().await;
        let second = tokio::spawn(run_call(false));
        tokio::task::yield_now().await;
        release.notify_one();

        let ep1 = first.await.unwrap().unwrap();
        let ep2 = second.await.unwrap().unwrap();
        assert_eq!(ep1, ep2);
        assert!(ep1.port() > 0);
        assert_eq!(stage_calls.load(Ordering::SeqCst), 1);
        assert_eq!(sync_calls.load(Ordering::SeqCst), 0);
        assert_eq!(state.live_endpoint(), Some(ep1));

        let ep3 = run_call(false).await.unwrap();
        assert_eq!(ep3, ep1);
        assert_eq!(stage_calls.load(Ordering::SeqCst), 1);
        assert_eq!(sync_calls.load(Ordering::SeqCst), 0);

        state.stop_live_listener_for_test().await;
        state
            .update_config(|cfg| {
                cfg.enabled = true;
                cfg.port = 0;
            })
            .1
            .unwrap();
        let ep4 = run_call(false).await.unwrap();
        assert!(ep4.port() > 0);
        assert_eq!(stage_calls.load(Ordering::SeqCst), 2);
        assert_eq!(sync_calls.load(Ordering::SeqCst), 1);

        state.stop_live_listener_for_test().await;
        assert!(!state.begin_exit_writeback());
        let exiting_err = run_call(false).await.unwrap_err();
        assert_eq!(exiting_err, GATEWAY_EXITING);
        assert_eq!(stage_calls.load(Ordering::SeqCst), 2);
        assert!(state.live_endpoint().is_none());

        let foreign = tempfile::tempdir().unwrap();
        config::save_config(
            foreign.path(),
            &GatewayConfig {
                enabled: false,
                app_enabled: Some(true),
                port: 0,
                scrub_level_decoupled: Some(true),
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let cfg_before =
            std::fs::read_to_string(foreign.path().join(".kaya/gateway/config.json")).unwrap();
        match config::claim_owner(foreign.path(), "kaya-cli", 19737) {
            OwnerClaim::Acquired => {}
            other => panic!("claim must succeed, got {other:?}"),
        }
        let foreign_state = test_state(foreign.path(), "kaya-test");
        let err = ensure_app_gateway_running_with(
            &foreign_state,
            true,
            |_push| std::future::ready(Err("must not stage under ForeignOwned".into())),
            || async { panic!("must not sync under ForeignOwned") },
        )
        .await
        .unwrap_err();
        assert_eq!(err, "gateway_owner_blocked:kaya-cli");
        assert_eq!(
            std::fs::read_to_string(foreign.path().join(".kaya/gateway/config.json")).unwrap(),
            cfg_before
        );
        assert!(!foreign.path().join(".kaya/gateway/token.key").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gateway_set_enabled_false_rejected_with_always_on_without_stopping_listener() {
        let t = tempfile::tempdir().unwrap();
        config::save_config(
            t.path(),
            &GatewayConfig {
                enabled: false,
                app_enabled: Some(true),
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");
        let ep_before = state.start_live_listener_for_test().await.unwrap();
        let cfg_before =
            std::fs::read_to_string(t.path().join(".kaya/gateway/config.json")).unwrap();
        let sync_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let err = gateway_set_enabled_with(
            &state,
            GatewaySetEnabledArgs { enabled: false },
            |_push| std::future::ready(Err("must not stage on disable".into())),
            || async { panic!("must not sync on rejected disable") },
        )
        .await
        .unwrap_err();
        assert_eq!(err, GATEWAY_ALWAYS_ON);
        assert_eq!(state.live_endpoint(), Some(ep_before));
        let status = status_of(&state);
        assert!(status.running && status.app_enabled);
        assert_eq!(
            std::fs::read_to_string(t.path().join(".kaya/gateway/config.json")).unwrap(),
            cfg_before
        );

        let idem = gateway_set_enabled_with(
            &state,
            GatewaySetEnabledArgs { enabled: true },
            |_push| std::future::ready(Err("must not restage when already running".into())),
            || {
                let sync_calls = std::sync::Arc::clone(&sync_calls);
                async move {
                    sync_calls.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(idem.port, Some(ep_before.port()));
        assert_eq!(sync_calls.load(Ordering::SeqCst), 0);

        state.stop_live_listener_for_test().await;
        state.update_config(|cfg| cfg.port = 0).1.unwrap();
        let started = gateway_set_enabled_with(
            &state,
            GatewaySetEnabledArgs { enabled: true },
            |push| {
                std::future::ready(Ok(Some(StagedRouteSnapshot {
                    push,
                    snapshot: RouteSnapshot::default(),
                    notes: SnapshotNotes::default(),
                })))
            },
            || {
                let sync_calls = std::sync::Arc::clone(&sync_calls);
                async move {
                    sync_calls.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await
        .unwrap();
        assert!(started.running && started.app_enabled);
        assert_eq!(sync_calls.load(Ordering::SeqCst), 1);

        state.stop_live_listener_for_test().await;
    }

    #[test]
    fn external_access_false_persists_and_recovers_internal_listener_when_stopped() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let isolated_home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        rt.block_on(async {
            let t = tempfile::tempdir().unwrap();
            config::save_migration_state(
                t.path(),
                &config::MigrationState {
                    version: config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON,
                },
            )
            .unwrap();
            config::save_config(
                t.path(),
                &GatewayConfig {
                    enabled: true,
                    app_enabled: Some(true),
                    port: 0,
                    scrub_level_decoupled: Some(true),
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let state = test_state(t.path(), "kaya-test");
            assert!(!status_of(&state).running);
            assert!(status_of(&state).enabled);

            let sync_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let ok_stage = |push: SnapshotPush| {
                std::future::ready(Ok(Some(StagedRouteSnapshot {
                    push,
                    snapshot: RouteSnapshot::default(),
                    notes: SnapshotNotes::default(),
                })))
            };
            let status = gateway_set_flags_with(
                &state,
                GatewaySetFlagsArgs {
                    external_access: Some(false),
                    claude_direct: None,
                    strict_unknown: None,
                    stream_idle_timeout_secs: None,
                },
                ok_stage,
                std::future::ready(Ok(())),
                || {
                    let sync_calls = std::sync::Arc::clone(&sync_calls);
                    async move {
                        sync_calls.fetch_add(1, Ordering::SeqCst);
                    }
                },
            )
            .await
            .unwrap();
            assert!(!status.enabled);
            assert!(status.running && status.app_enabled);
            assert!(!config::load_config(t.path()).enabled);
            assert_eq!(sync_calls.load(Ordering::SeqCst), 1);

            state.stop_live_listener_for_test().await;
            state.update_config(|cfg| cfg.port = 0).1.unwrap();
            let enabled_status = gateway_set_flags_with(
                &state,
                GatewaySetFlagsArgs {
                    external_access: Some(true),
                    claude_direct: None,
                    strict_unknown: None,
                    stream_idle_timeout_secs: None,
                },
                ok_stage,
                std::future::ready(Ok(())),
                || {
                    let sync_calls = std::sync::Arc::clone(&sync_calls);
                    async move {
                        sync_calls.fetch_add(1, Ordering::SeqCst);
                    }
                },
            )
            .await
            .unwrap();
            assert!(enabled_status.enabled && enabled_status.running && enabled_status.app_enabled);
            assert!(config::load_config(t.path()).enabled);
            assert_eq!(sync_calls.load(Ordering::SeqCst), 2);

            state.stop_live_listener_for_test().await;
            state
                .update_config(|cfg| {
                    cfg.enabled = true;
                    cfg.port = 0;
                })
                .1
                .unwrap();
            let degraded_status = gateway_set_flags_with(
                &state,
                GatewaySetFlagsArgs {
                    external_access: Some(false),
                    claude_direct: None,
                    strict_unknown: None,
                    stream_idle_timeout_secs: None,
                },
                |_push| std::future::ready(Err("injected recover failure".into())),
                std::future::ready(Ok(())),
                || {
                    let sync_calls = std::sync::Arc::clone(&sync_calls);
                    async move {
                        sync_calls.fetch_add(1, Ordering::SeqCst);
                    }
                },
            )
            .await
            .unwrap();
            assert!(!degraded_status.enabled);
            assert!(!degraded_status.running);
            assert!(!config::load_config(t.path()).enabled);
            assert!(config::current_owner(t.path()).is_none());
            assert_eq!(sync_calls.load(Ordering::SeqCst), 3);

            let log_dir = kaya_core::app_log::io::app_log_dir();
            assert!(
                log_dir.starts_with(&isolated_home),
                "app_log_dir escaped isolated HOME: {log_dir:?} vs {isolated_home:?}"
            );
            let logs = std::fs::read_dir(&log_dir)
                .expect("isolated app_log_dir must contain recover failure log")
                .filter_map(Result::ok)
                .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                logs.contains("gateway_internal_recover_failed"),
                "expected gateway_internal_recover_failed in isolated log: {logs}"
            );

            let recovered = ensure_app_gateway_running_with(&state, true, ok_stage, || async {})
                .await
                .unwrap();
            assert!(recovered.port() > 0);
            assert!(status_of(&state).running && !status_of(&state).enabled);
            state.stop_live_listener_for_test().await;
        });
    }

    #[test]
    fn ensure_app_gateway_running_app_handle_fast_path_and_exiting() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        rt.block_on(async {
            let t = tempfile::tempdir().unwrap();
            config::save_config(
                t.path(),
                &GatewayConfig {
                    enabled: false,
                    app_enabled: Some(true),
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let app = tauri::test::mock_app();
            app.manage(AuthState::new(false));
            app.manage(test_state(t.path(), "kaya-test"));
            let state = app.state::<GatewayTauriState>();

            let ep = state.start_live_listener_for_test().await.unwrap();
            assert_eq!(ensure_app_gateway_running(app.handle()).await.unwrap(), ep);

            state.stop_live_listener_for_test().await;
            assert!(!state.begin_exit_writeback());
            assert_eq!(
                ensure_app_gateway_running(app.handle()).await.unwrap_err(),
                GATEWAY_EXITING
            );
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recover_app_gateway_for_external_access_starts_stopped_listener_once() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        assert!(model_library::store_path().unwrap().starts_with(&home));
        assert_eq!(model_library::agent_base_home().unwrap(), home);
        // Agent 配置路径还认这些覆盖变量:有覆盖就明确拒绝进入本测试,
        // 不在共享测试进程里临时删除/恢复环境变量(清除窗口会让并行夹具
        // 的目录保护断言误通过,恢复后把测试写入引到真实配置)。
        assert_no_agent_home_override();
        for agent in ["claude-code", "codex", "kimi-code", "opencode"] {
            let agent_home = kaya_core::agents::config::agent_home(agent).unwrap();
            let config = kaya_core::agents::config::config_path_for(agent, &agent_home).unwrap();
            assert!(
                config.starts_with(&home),
                "{agent} config escaped temp HOME: {config:?}"
            );
        }
        config::save_migration_state(
            &home,
            &config::MigrationState {
                version: config::MIGRATION_CHAT_GATEWAY_DEFAULT_ON,
            },
        )
        .unwrap();
        config::save_config(
            &home,
            &GatewayConfig {
                enabled: true,
                app_enabled: Some(true),
                port: 0,
                scrub_level_decoupled: Some(true),
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        app.manage(test_state(&home, "kaya-test"));
        let state = app.state::<GatewayTauriState>();
        assert!(!status_of(&state).running);
        assert!(status_of(&state).enabled);

        recover_app_gateway_for_external_access(app.handle(), "agents_model_bind").await;
        assert!(status_of(&state).running && status_of(&state).enabled);
        let first_port = status_of(&state).port;
        recover_app_gateway_for_external_access(app.handle(), "agents_model_bind").await;
        assert_eq!(status_of(&state).port, first_port);

        state.stop_live_listener_for_test().await;
        assert!(!status_of(&state).running);
        assert!(!status_of(&state).enabled);
        // 未授权(失权 / 未开启外部访问)时不尝试拉起。
        recover_app_gateway_for_external_access(app.handle(), "agents_model_bind").await;
        assert!(!status_of(&state).running);

        state.update_config(|cfg| cfg.enabled = true).1.unwrap();
        match config::claim_owner(&home, "kaya-cli", 19737) {
            OwnerClaim::Acquired => {}
            other => panic!("owner claim must succeed, got {other:?}"),
        }
        recover_app_gateway_for_external_access(app.handle(), "agents_model_bind").await;
        assert!(!status_of(&state).running);
        assert_eq!(status_of(&state).blocked_by.as_deref(), Some("kaya-cli"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_on_demand_recovery_releases_owner_before_next_claim() {
        let t = tempfile::tempdir().unwrap();
        config::save_config(
            t.path(),
            &GatewayConfig {
                enabled: false,
                app_enabled: Some(true),
                port: 0,
                ..GatewayConfig::default()
            },
        )
        .unwrap();
        let state = test_state(t.path(), "kaya-test");

        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let owner_seen_in_stage = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let home = t.path().to_path_buf();
        tokio::select! {
            biased;
            res = ensure_app_gateway_running_with(
                &state,
                false,
                |_push| {
                    let entered = std::sync::Arc::clone(&entered);
                    let owner_seen_in_stage = std::sync::Arc::clone(&owner_seen_in_stage);
                    let home = home.clone();
                    async move {
                        owner_seen_in_stage
                            .store(config::current_owner(&home).is_some(), Ordering::SeqCst);
                        entered.notify_one();
                        std::future::pending::<Result<Option<StagedRouteSnapshot>, String>>().await
                    }
                },
                || async { panic!("cancelled recovery must not run sync") },
            ) => {
                panic!("recovery future must be cancelled while stage is pending, got {res:?}");
            }
            _ = entered.notified() => {}
        }

        assert!(owner_seen_in_stage.load(Ordering::SeqCst));
        assert!(!status_of(&state).running);
        assert!(state.live_endpoint().is_none());
        assert!(config::current_owner(t.path()).is_none());
        assert!(matches!(
            config::claim_owner(t.path(), "kaya-other", 0),
            OwnerClaim::Acquired
        ));
        config::release_owner(t.path(), "kaya-other").unwrap();

        // gateway_set_enabled_with 在 stage 挂起时被取消同样必须释放 owner。
        let entered_enable = std::sync::Arc::new(tokio::sync::Notify::new());
        let owner_seen_enable = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        tokio::select! {
            biased;
            res = gateway_set_enabled_with(
                &state,
                GatewaySetEnabledArgs { enabled: true },
                |_push| {
                    let entered_enable = std::sync::Arc::clone(&entered_enable);
                    let owner_seen_enable = std::sync::Arc::clone(&owner_seen_enable);
                    let home = home.clone();
                    async move {
                        owner_seen_enable
                            .store(config::current_owner(&home).is_some(), Ordering::SeqCst);
                        entered_enable.notify_one();
                        std::future::pending::<Result<Option<StagedRouteSnapshot>, String>>().await
                    }
                },
                || async { panic!("cancelled enable must not run sync") },
            ) => {
                panic!("enable future must be cancelled while stage is pending, got {res:?}");
            }
            _ = entered_enable.notified() => {}
        }

        assert!(owner_seen_enable.load(Ordering::SeqCst));
        assert!(!status_of(&state).running);
        assert!(config::current_owner(t.path()).is_none());
        assert!(matches!(
            config::claim_owner(t.path(), "kaya-other", 0),
            OwnerClaim::Acquired
        ));
        config::release_owner(t.path(), "kaya-other").unwrap();

        let ep = ensure_app_gateway_running_with(
            &state,
            false,
            |push| {
                std::future::ready(Ok(Some(StagedRouteSnapshot {
                    push,
                    snapshot: RouteSnapshot::default(),
                    notes: SnapshotNotes::default(),
                })))
            },
            || async {},
        )
        .await
        .unwrap();
        assert!(ep.port() > 0);
        assert!(status_of(&state).running);
        state.stop_live_listener_for_test().await;
    }
}
