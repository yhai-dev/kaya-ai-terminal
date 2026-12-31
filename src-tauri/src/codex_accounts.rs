//! 桌面 Chat 每次换登录身份都收回旧进程和凭据，同一数据根始终共用一个 Home。只读监督保留原有临时宿主。
use super::*;
use crate::auth_tauri::{AuthState, ChatPrincipal};

#[derive(Default)]
pub(super) struct AccountHosts {
    active: Mutex<Option<([u64; 3], Arc<CodexRuntimeHost>, Option<PrewarmSharedSpec>)>>,
    // 只固定宿主校验过的规范路径。账号切换不换根；擦除代际每次仍在磁盘锁内读取。
    control_root: std::sync::OnceLock<PathBuf>,
    switching: tokio::sync::Mutex<()>,
    retiring: Mutex<Vec<Arc<CodexRuntimeHost>>>,
    closing: std::sync::atomic::AtomicBool,
}

impl AccountHosts {
    pub(super) fn current(&self) -> Option<Arc<CodexRuntimeHost>> {
        self.active.lock().as_ref().map(|(_, host, _)| host.clone())
    }

    /// 原子校验 `host` 仍为当前活动账号宿主后再登记预热规格，彻底阻断旧账号迟到写入覆盖新账号缓存。
    pub(super) fn remember_prewarm(
        &self,
        host: &Arc<CodexRuntimeHost>,
        spec: PrewarmSharedSpec,
        overwrite: bool,
    ) -> bool {
        let mut active = self.active.lock();
        let Some((_, cur, slot)) = active.as_mut() else {
            return false;
        };
        if !Arc::ptr_eq(cur, host) {
            return false;
        }
        if overwrite || (slot.is_none() && cur.confirmed_main_prewarm_spec().is_none()) {
            *slot = Some(spec);
            true
        } else {
            false
        }
    }

    pub(super) fn current_prewarm(&self) -> Option<(Arc<CodexRuntimeHost>, PrewarmSharedSpec)> {
        if self.is_closing() {
            return None;
        }
        let active = self.active.lock();
        let (_, host, startup_spec) = active.as_ref()?;
        let spec = host
            .confirmed_main_prewarm_spec()
            .or_else(|| startup_spec.clone())?;
        Some((host.clone(), spec))
    }

    pub(super) fn control_root(&self) -> Option<&Path> {
        self.control_root.get().map(PathBuf::as_path)
    }

    /// 登录、冷启动交接和后台回收都由同一入口校验桌面控制目录。创建空池不启动模型。
    async fn open_desktop(
        &self,
        template: &Arc<CodexRuntimeHost>,
        home: &Path,
    ) -> Result<Arc<CodexRuntimeHost>, String> {
        let base = template.clone();
        let root = home.join(".kaya");
        let host = tokio::task::spawn_blocking(move || base.for_desktop(root))
            .await
            .map_err(|_| "codex_runtime:launch_failed".to_owned())?
            .map_err(|e| format!("codex_runtime:{}", e.code()))?;
        let control = host
            .desktop_memory_root()
            .ok_or("codex_runtime:system_config_unverified")?;
        if self
            .control_root
            .get_or_init(|| control.to_owned())
            .as_path()
            != control
        {
            return Err("codex_runtime:system_config_unverified".into());
        }
        Ok(Arc::new(host))
    }

    /// 无登录时只借用桌面磁盘路径和清理能力，不登记为活动账号，也不复用其进程池。
    pub(super) async fn desktop_for_control(
        &self,
        template: &Arc<CodexRuntimeHost>,
        home: &Path,
    ) -> Result<Arc<CodexRuntimeHost>, String> {
        let _guard = self.switching.lock().await;
        if self.closing.load(std::sync::atomic::Ordering::Acquire) {
            return Err("codex_runtime:route_revoked".into());
        }
        if let Some(host) = self.current() {
            return Ok(host);
        }
        self.open_desktop(template, home).await
    }

    pub(super) fn is_closing(&self) -> bool {
        self.closing.load(std::sync::atomic::Ordering::Acquire)
    }

    /// 周期维护桌面宿主：回收非主槽空闲域，同时保活续期主槽并在系统 Codex 升级时优雅回收。
    pub(super) async fn maintain_desktop_once(
        &self,
        template: &Arc<CodexRuntimeHost>,
        home: &Path,
    ) -> Result<(Arc<CodexRuntimeHost>, IdleMaintenanceReport), String> {
        let desktop = self.desktop_for_control(template, home).await?;
        let report = desktop.maintain_idle_domains(IDLE_DOMAIN_REAP_AFTER).await;
        Ok((desktop, report))
    }

    /// 启动即执行一次，之后每轮都从持久代际和回执恢复未完成的擦除。
    #[cfg(test)]
    pub(super) async fn reap_desktop_once(
        &self,
        template: &Arc<CodexRuntimeHost>,
        home: &Path,
    ) -> Result<Arc<CodexRuntimeHost>, String> {
        self.maintain_desktop_once(template, home)
            .await
            .map(|(desktop, _)| desktop)
    }

    fn revoke(self: &Arc<Self>) {
        let host = {
            let mut active = self.active.lock();
            let Some((_, host, _)) = active.take() else {
                return;
            };
            host.revoke_account();
            self.retiring.lock().push(host.clone());
            host
        };
        let pool = self.clone();
        tauri::async_runtime::spawn(async move {
            if host.shutdown_all_confirmed().await {
                pool.retiring.lock().retain(|old| !Arc::ptr_eq(old, &host));
            }
        });
    }

    async fn drain(&self) -> Result<(), String> {
        let pending = self.retiring.lock().clone();
        for old in pending {
            if !old.shutdown_all_confirmed().await {
                return Err("codex_runtime:reclaim_unconfirmed".into());
            }
        }
        Ok(())
    }

    pub(super) async fn shutdown(&self) -> bool {
        let _guard = self.switching.lock().await;
        self.closing
            .store(true, std::sync::atomic::Ordering::Release);
        let host = self.active.lock().take();
        let mut confirmed = true;
        if let Some((_, host, _)) = host {
            confirmed = host.shutdown_all_confirmed().await;
        }
        self.drain().await.is_ok() && confirmed
    }
}

impl CodexRuntimeState {
    pub(crate) fn attach_account_revoker(&self, auth: &AuthState) {
        let accounts = self.accounts.clone();
        let handoffs = self.pending_handoffs.clone();
        auth.set_codex_revoker(Arc::new(move || {
            handoffs.lock().clear();
            accounts.revoke();
        }));
    }

    /// 中断和撤权可直接读取当前宿主，不需要也不能创建新宿主。
    pub(crate) fn current_chat_host(&self) -> Arc<CodexRuntimeHost> {
        self.accounts.current().unwrap_or_else(|| self.host())
    }

    pub(crate) async fn desktop_host_for_login(
        &self,
        auth: &AuthState,
        owner: &ChatPrincipal,
    ) -> Result<Arc<CodexRuntimeHost>, String> {
        if !self.system_codex {
            return Ok(self.host());
        }
        let _guard = self.accounts.switching.lock().await;
        let changed = || "codex_runtime:route_revoked".to_owned();
        if self
            .accounts
            .closing
            .load(std::sync::atomic::Ordering::Acquire)
            || !owner.with_current(auth, &mut || {})
        {
            return Err(changed());
        }
        let login = owner.codex_login_generation();
        if let Some((key, host, _)) = self.accounts.active.lock().as_ref() {
            if *key == login {
                return Ok(host.clone());
            }
        }
        self.accounts.revoke();
        self.accounts.drain().await?;
        let host = self.accounts.open_desktop(&self.host, &self.home).await?;
        // 崩溃恢复先补做持久删除，不以任何模型请求唤醒学习。
        host.reap_idle_domains(Duration::ZERO).await;
        if !owner.with_current(auth, &mut || {
            *self.accounts.active.lock() = Some((login, host.clone(), None));
        }) {
            return Err(changed());
        }
        Ok(host)
    }
}

/// 清空仅推进擦除代际。新的持久对话继续使用 Codex 自动记忆。
pub(super) async fn clear_shared_memory(host: &CodexRuntimeHost) -> Result<(), String> {
    use kaya_core::memory::lease::ScopeAuthorityStore;
    use kaya_core::memory::scope::GLOBAL_SCOPE_KEY;
    let root = host
        .desktop_memory_root()
        .ok_or("codex_runtime:platform_unsupported")?
        .to_owned();
    let next = tokio::task::spawn_blocking(move || {
        ScopeAuthorityStore::open_or_init(&root, GLOBAL_SCOPE_KEY)?.advance(true)
    })
    .await
    .map_err(|_| "codex_runtime:internal_error")?
    .map_err(|err| err.to_string())?;
    host.invalidate_memory_scope(GLOBAL_SCOPE_KEY, next.thread_invalidation_epoch)
        .await;
    if host.system_home_cleanup_pending(GLOBAL_SCOPE_KEY) {
        return Err("scope_clear_incomplete".to_owned());
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tests {
    use super::*;
    use crate::auth_state::{EntitlementSnapshot, Plan, Status};
    use kaya_core::memory::lease::ScopeAuthorityStore;
    use kaya_core::memory::scope::GLOBAL_SCOPE_KEY;

    fn account(id: &str) -> EntitlementSnapshot {
        EntitlementSnapshot {
            user_id: id.into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: Plan::Monthly,
            status: Status::Active,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(3)),
            verified_at: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn cold_reaper_retries_shared_home_without_a_login_or_model() {
        use kaya_core::memory::shared::{MemoryOrigin, SharedTurnMemory};
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let profile = home.join(".kaya");
        let gateway = GatewayTauriState::new(home.into(), "com.kaya.test.cold-reap".into());
        let start = || CodexRuntimeState::new(home.into(), gateway.consumer_bridge());
        let before = start();
        let desktop = before.host().for_desktop(profile.clone()).unwrap();
        let control = desktop.desktop_memory_root().unwrap().to_owned();
        let receipt = control.join("domains/shared/memory-epochs.json");
        fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        fs::write(&receipt, r#"{"explicit-global":0}"#).unwrap();
        let native = profile.join("codex");
        fs::create_dir(&native).unwrap();
        fs::write(native.join("rollout"), "old").unwrap();
        let queue = control.join("pending");
        let old = SharedTurnMemory::capture(&profile, MemoryOrigin::Cli).unwrap();
        old.contribute_if("old", "answer", || true).unwrap();
        // 模拟独占配置目录的其他实例，以及清空已持久化、回收尚未开始就退出的进程。
        let lock = fs::File::open(&profile).unwrap();
        lock.try_lock().unwrap();
        ScopeAuthorityStore::open_or_init(&control, GLOBAL_SCOPE_KEY)
            .unwrap()
            .advance(true)
            .unwrap();
        drop(desktop);
        drop(before);

        let runtime = start();
        assert!(runtime.host().desktop_memory_root().is_none());
        let tick = || runtime.accounts.reap_desktop_once(&runtime.host, home);
        let blocked = tick().await.unwrap();
        assert!(blocked.system_home_cleanup_pending(GLOBAL_SCOPE_KEY));
        assert_eq!(blocked.active_domain_count(), 0);
        assert!(native.join("rollout").exists());
        assert_eq!(
            fs::read_to_string(&receipt).unwrap(),
            r#"{"explicit-global":0}"#
        );
        assert_eq!(fs::read_dir(&queue).unwrap().count(), 0);
        drop(blocked);

        lock.unlock().unwrap();
        let fresh = SharedTurnMemory::capture(&profile, MemoryOrigin::Im).unwrap();
        fresh.contribute_if("new", "answer", || true).unwrap();
        let retried = tick().await.unwrap();
        assert!(!retried.system_home_cleanup_pending(GLOBAL_SCOPE_KEY));
        assert_eq!(retried.active_domain_count(), 0);
        assert!(!native.exists());
        let epochs: serde_json::Value =
            serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(epochs[GLOBAL_SCOPE_KEY], 1);
        fs::create_dir(&native).unwrap();
        fs::write(native.join("rollout"), "new").unwrap();
        tick().await.unwrap();
        assert_eq!(fs::read_to_string(native.join("rollout")).unwrap(), "new");
        assert_eq!(fs::read_dir(&queue).unwrap().count(), 1);
        assert!(runtime.accounts.current().is_none());
        assert_eq!(runtime.host().active_domain_count(), 0);
    }

    #[tokio::test]
    async fn codex_login_change_retires_grant_and_preserves_local_memory_and_erasure() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_owned();
        let auth = AuthState::new(false);
        let gateway = GatewayTauriState::new(home.clone(), "com.kaya.test.shared-memory".into());
        let runtime = CodexRuntimeState::new(home.clone(), gateway.consumer_bridge());
        runtime.attach_account_revoker(&auth);
        auth.replace_snapshot(Some(account("synthetic-owner")))
            .await;
        let first = ChatPrincipal::capture(&auth, false).await.unwrap();
        let a = runtime.desktop_host_for_login(&auth, &first).await.unwrap();
        let again = runtime.desktop_host_for_login(&auth, &first).await.unwrap();
        assert!(Arc::ptr_eq(&a, &again));
        let first_root = a.desktop_memory_root().unwrap();
        assert!(!first_root.to_string_lossy().contains("synthetic-owner"));
        use kaya_core::memory::shared::{MemoryOrigin, SharedTurnMemory};
        let staged = SharedTurnMemory::capture(&home.join(".kaya"), MemoryOrigin::Cli).unwrap();
        staged
            .contribute_if("user text", "answer", || true)
            .unwrap();
        let pending = first_root.join("pending");
        let count = || std::fs::read_dir(&pending).unwrap().count();
        auth.replace_snapshot(Some(account("synthetic-peer"))).await;
        assert!(runtime.accounts.current().is_none());
        assert!(runtime.desktop_host_for_login(&auth, &first).await.is_err());
        let second = ChatPrincipal::capture(&auth, false).await.unwrap();
        let b = runtime
            .desktop_host_for_login(&auth, &second)
            .await
            .unwrap();
        let second_root = b.desktop_memory_root().unwrap();
        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(first_root, second_root);
        assert_eq!(count(), 1);
        clear_shared_memory(&b).await.unwrap();
        assert!(staged
            .contribute_if("stale user", "answer", || true)
            .is_err());
        assert_eq!(count(), 0);
        let epoch = |root: &Path| {
            ScopeAuthorityStore::read_existing(root, GLOBAL_SCOPE_KEY)
                .unwrap()
                .unwrap()
                .native_home_erasure_epoch
        };
        assert_eq!(epoch(first_root), epoch(second_root));
        assert!(epoch(second_root) > 0);
        auth.replace_snapshot(None).await;
        assert!(runtime.accounts.current().is_none());
        auth.replace_snapshot(Some(account("synthetic-owner")))
            .await;
        let returned = ChatPrincipal::capture(&auth, false).await.unwrap();
        let a2 = runtime
            .desktop_host_for_login(&auth, &returned)
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&a, &a2));
        assert_eq!(a2.desktop_memory_root(), Some(first_root));
        assert!(!first_root.join("config.json").exists());
        let fresh = SharedTurnMemory::capture(&home.join(".kaya"), MemoryOrigin::Im).unwrap();
        fresh.contribute_if("new", "answer", || true).unwrap();
        assert_eq!(count(), 1);
        assert!(runtime.shutdown().await);
    }
}
