use super::*;
use crate::auth_state::{EntitlementSnapshot, Plan, Status};
use crate::auth_tauri::{AuthState, ChatPrincipal};

fn active_account(id: &str) -> EntitlementSnapshot {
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

fn write_test_byok_library(home: &Path) {
    let kaya_dir = home.join(".kaya");
    std::fs::create_dir_all(&kaya_dir).unwrap();
    std::fs::write(
        kaya_dir.join("model-library.json"),
        serde_json::json!({
            "version": 2,
            "providers": [
                {
                    "id": "p_openai",
                    "name": "OpenAI",
                    "openai": {
                        "base_url": "https://api.openai.com/v1",
                        "wire": "responses",
                        "enabled": true
                    },
                    "models": [
                        { "id": "gpt-5", "enabled": true }
                    ]
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
}

fn install_live_catalog_route(gw: &GatewayTauriState, provider_id: &str, model_id: &str) {
    use kaya_core::gateway::config;
    use kaya_core::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};
    use kaya_core::llm::scrub::ScrubLevel;
    use std::collections::HashMap;
    let route_id = format!("{provider_id}:{model_id}");
    let mut catalog = HashMap::new();
    catalog.insert(
        route_id.clone(),
        CatalogEntry {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            routes: [(
                Protocol::OpenAiResponses,
                EntryRoute {
                    base_url: "https://api.openai.com/v1".into(),
                    model: model_id.into(),
                    api_key: Some("sk-test-key".into()),
                    auth: RouteAuth::Bearer,
                    provider_id: provider_id.into(),
                    protocol: Some(Protocol::OpenAiResponses),
                    adapter: None,
                    route_id,
                    alias: "openai".into(),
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
}

fn dummy_send_gate() -> kaya_core::net::proxy::SendGate {
    Arc::new(|send| {
        send();
        true
    })
}

async fn make_desktop_proof(
    host: &CodexRuntimeHost,
    cid: &str,
) -> kaya_core::chat_runtime::codex_host::MemoryThreadProof {
    use kaya_core::memory::scope::{GLOBAL_SCOPE_KEY, UNBOUND_SCOPE_KEY};
    let root = host.desktop_memory_root().unwrap();
    let epochs: Vec<(String, Option<u64>)> = [GLOBAL_SCOPE_KEY, UNBOUND_SCOPE_KEY]
        .into_iter()
        .map(|k| {
            (
                k.to_owned(),
                Some(crate::llm_commands::read_memory_authority_epoch(root, k).unwrap()),
            )
        })
        .collect();
    for (k, e) in &epochs {
        host.observe_memory_authority_epoch(k, *e).await;
    }
    host.memory_thread_proof(cid, &epochs).unwrap()
}

fn make_spec_for(
    host_proof: kaya_core::chat_runtime::codex_host::MemoryThreadProof,
    model: &str,
) -> PrewarmSharedSpec {
    use kaya_core::gateway::state::RouteAuth;
    PrewarmSharedSpec {
        provider_id: "p_openai".into(),
        model_id: model.into(),
        wire_model: format!("p_openai/{model}"),
        protocol: Protocol::OpenAiResponses,
        route: EntryRoute {
            base_url: "https://api.openai.com/v1".into(),
            model: model.into(),
            api_key: Some(format!("sk-{model}")),
            auth: RouteAuth::Bearer,
            provider_id: "p_openai".into(),
            protocol: Some(Protocol::OpenAiResponses),
            adapter: None,
            route_id: format!("p_openai:{model}"),
            alias: "openai".into(),
            ..EntryRoute::default()
        },
        route_revision: 1,
        builtin_auth: None,
        paid_authority: Some(dummy_send_gate()),
        memory_proof: host_proof,
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[tokio::test]
async fn late_old_account_remember_cannot_overwrite_new_account_prewarm_target() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_owned();
    let auth = AuthState::new(false);
    let gw = GatewayTauriState::new(home.clone(), "com.kaya.test.prewarm-b3".into());
    let runtime = CodexRuntimeState::new(home, gw.consumer_bridge());
    runtime.attach_account_revoker(&auth);

    // 1. 账号 A 登录并登记预热目标。
    auth.replace_snapshot(Some(active_account("acct-a"))).await;
    let p_a = ChatPrincipal::capture_paid(&auth, "chat").await.unwrap();
    let host_a = runtime.desktop_host_for_login(&auth, &p_a).await.unwrap();
    let spec_a = make_spec_for(make_desktop_proof(&host_a, "conv-a").await, "model-a");
    assert!(runtime
        .accounts
        .remember_prewarm(&host_a, spec_a.clone(), false));
    assert_eq!(
        runtime.accounts.current_prewarm().unwrap().1.model_id,
        "model-a"
    );

    // 2. 切换至账号 B：A 被撤权、缓存清空，B 登记自己的目标。
    auth.replace_snapshot(Some(active_account("acct-b"))).await;
    assert!(runtime.accounts.current_prewarm().is_none());
    let p_b = ChatPrincipal::capture_paid(&auth, "chat").await.unwrap();
    let host_b = runtime.desktop_host_for_login(&auth, &p_b).await.unwrap();
    let spec_b = make_spec_for(make_desktop_proof(&host_b, "conv-b").await, "model-b");
    assert!(runtime.accounts.remember_prewarm(&host_b, spec_b, false));

    // 3. 账号 A 的迟到任务尝试回写旧 spec：必须被原子拒绝，且 B 的目标完好无损。
    assert!(
        !runtime.accounts.remember_prewarm(&host_a, spec_a, true),
        "stale account A late write must be rejected atomically"
    );
    let (cur_host, cur_spec) = runtime
        .accounts
        .current_prewarm()
        .expect("account B prewarm target must remain intact");
    assert!(Arc::ptr_eq(&cur_host, &host_b));
    assert_eq!(cur_spec.model_id, "model-b");
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[tokio::test]
async fn desktop_startup_prewarm_and_upgrade_reprewarm_respect_auth_gateway_and_shutdown() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_owned();
    write_test_byok_library(&home);

    let gw = GatewayTauriState::new(home.clone(), "com.kaya.test.prewarm-b4".into());
    kaya_core::gateway::config::save_config(
        &home,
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
    install_live_catalog_route(&gw, "p_openai", "gpt-5");

    let auth = AuthState::new(false);
    let mut runtime = CodexRuntimeState::new(home.clone(), gw.consumer_bridge());
    runtime.force_verified_for_test = true;
    runtime.attach_account_revoker(&auth);

    // 1. 网关未启动或未登录时，启动预热准入必须返回 None。
    assert!(runtime
        .prepare_startup_prewarm_once(&gw, &auth, |_| dummy_send_gate())
        .await
        .is_none());
    gw.start_live_listener_for_test().await.unwrap();
    assert!(runtime
        .prepare_startup_prewarm_once(&gw, &auth, |_| dummy_send_gate())
        .await
        .is_none());

    // 2. 登录且网关就绪后，启动预热成功产出主槽规格并写入活动账号缓存。
    auth.replace_snapshot(Some(active_account("acct-startup")))
        .await;
    let (host, spec) = runtime
        .prepare_startup_prewarm_once(&gw, &auth, |_| dummy_send_gate())
        .await
        .expect("startup prewarm must succeed once gateway and paid login are ready");
    assert_eq!(spec.provider_id, "p_openai");
    assert_eq!(spec.model_id, "gpt-5");
    assert!(runtime.accounts.current_prewarm().is_some());

    // 3. 模拟系统 Codex 升级回收报告：清空验签缓存并派发同一活动宿主重预热；失活报告仅清缓存不重预热。
    let fake_stamp = SidecarFileStamp::capture(&home.join(".kaya/model-library.json")).unwrap();
    *runtime.verified_system.lock() = Some((fake_stamp.clone(), "0.178.0".into()));
    let dispatch = handle_idle_maintenance_report(
        &runtime.accounts,
        &runtime.verified_system,
        IdleMaintenanceReport {
            main_recycled_for_upgrade: true,
            ..Default::default()
        },
    )
    .expect("upgrade recycle must trigger re-prewarm for active host");
    assert!(Arc::ptr_eq(&dispatch.0, &host));
    assert_eq!(dispatch.1.model_id, "gpt-5");
    assert!(
        runtime.verified_system.lock().is_none(),
        "upgrade recycle must invalidate verified_system cache"
    );

    *runtime.verified_system.lock() = Some((fake_stamp.clone(), "0.178.0".into()));
    assert!(
        handle_idle_maintenance_report(
            &runtime.accounts,
            &runtime.verified_system,
            IdleMaintenanceReport {
                main_reclaimed_unhealthy: true,
                ..Default::default()
            },
        )
        .is_none(),
        "unhealthy/uninstalled codex must not trigger re-prewarm"
    );
    assert!(runtime.verified_system.lock().is_none());

    // 4. 登出撤权或退出停机后，禁止重预热与启动预热。
    auth.replace_snapshot(None).await;
    assert!(
        handle_idle_maintenance_report(
            &runtime.accounts,
            &runtime.verified_system,
            IdleMaintenanceReport {
                main_recycled_for_upgrade: true,
                ..Default::default()
            },
        )
        .is_none(),
        "revoked account must not trigger re-prewarm"
    );
    assert!(runtime
        .prepare_startup_prewarm_once(&gw, &auth, |_| dummy_send_gate())
        .await
        .is_none());

    auth.replace_snapshot(Some(active_account("acct-closing")))
        .await;
    assert!(runtime.accounts.shutdown().await);
    assert!(
        runtime
            .prepare_startup_prewarm_once(&gw, &auth, |_| dummy_send_gate())
            .await
            .is_none(),
        "closing runtime must never launch startup prewarm"
    );
    gw.stop_live_listener_for_test().await;
}
