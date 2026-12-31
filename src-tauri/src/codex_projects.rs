//! Chat 的显式工作目录。前端只能选择已授予 Codex 的项目，目录与版本在宿主重新解析。
use kaya_core::coordination::{engine::CoordinationEngine, model::ProjectEnrollment};
use kaya_core::llm::state::LLMState;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatProject {
    pub project_id: String,
    pub revision: String,
    pub grant_revision: String,
    #[cfg(unix)]
    #[serde(default)]
    pub directory_id: String,
    pub canonical_root: String,
}

fn project_for_chat(engine: &CoordinationEngine, id: &str) -> Option<ChatProject> {
    let access = engine.project_access(id, "codex")?;
    let grant = access.grant?;
    let project = access.project;
    if project.device_id != engine.device_id()
        || project.enrollment != ProjectEnrollment::Enrolled
        || grant.project_id != id
        || grant.agent_id != "codex"
    {
        return None;
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let home = engine.configured_home()?.canonicalize().ok()?;
        if Path::new(&project.canonical_root).starts_with(kaya_core::agents::agent_host_root(&home))
            || !kaya_core::coordination::work_store::codex_grants::matches(&home, &project, &grant)
        {
            return None;
        }
    }
    Some(ChatProject {
        project_id: project.project_id,
        revision: project.revision.to_string(),
        grant_revision: grant.revision.to_string(),
        #[cfg(unix)]
        directory_id: kaya_core::memory::scope::codex_directory_id(Path::new(
            &project.canonical_root,
        ))?,
        canonical_root: project.canonical_root,
    })
}

#[tauri::command]
pub(crate) fn codex_chat_projects(state: tauri::State<'_, LLMState>) -> Vec<ChatProject> {
    let Some(engine) = &state.coordination else {
        return vec![];
    };
    let mut list: Vec<_> = engine
        .projects()
        .projects()
        .into_iter()
        .filter_map(|p| project_for_chat(engine, &p.project_id))
        .collect();
    list.sort_by(|a, b| a.canonical_root.cmp(&b.canonical_root));
    list
}

pub(crate) fn checked_project(
    engine: Option<&CoordinationEngine>,
    expected: &ChatProject,
) -> Result<String, String> {
    let invalid = || "codex_runtime:workspace_unavailable".to_owned();
    let engine = engine.ok_or_else(invalid)?;
    let current = project_for_chat(engine, &expected.project_id).ok_or_else(invalid)?;
    if &current != expected {
        return Err(invalid());
    }
    let path = Path::new(&current.canonical_root);
    let real = path.canonicalize().map_err(|_| invalid())?;
    if !real.is_dir()
        || real.parent().is_none()
        || real != path
        || !engine
            .projects()
            .enrolled_project_for_cwd(&real)
            .is_some_and(|p| {
                p.project_id == current.project_id && p.revision.to_string() == current.revision
            })
    {
        return Err(invalid());
    }
    Ok(current.canonical_root)
}

#[derive(Serialize)]
pub(crate) struct OpenedChat {
    #[serde(flatten)]
    pub(crate) history: kaya_core::llm::conversation::CodexHistory,
    pub(crate) resume_fingerprint: String,
}

pub(crate) async fn checked_chat_history(
    state: &LLMState,
    host: &kaya_core::chat_runtime::codex_host::CodexRuntimeHost,
    session_id: &str,
    route: &crate::codex_runtime_tauri::ResolvedCodexRoute,
    workspace: Option<&ChatProject>,
) -> Result<OpenedChat, String> {
    use kaya_core::memory::scope::{normalize_scope, ProjectHandoffPermit};
    use kaya_core::memory::types::MemoryScope;
    let permit = if let Some(workspace) = workspace {
        let root = checked_project(state.coordination.as_ref(), workspace)?;
        let registry = state
            .coordination
            .as_ref()
            .ok_or("codex_runtime:workspace_unavailable")?
            .projects();
        Some(
            ProjectHandoffPermit::capture(
                registry,
                &root,
                &normalize_scope(&MemoryScope::Project(root.clone())),
            )
            .ok_or("codex_runtime:workspace_unavailable")?,
        )
    } else {
        None
    };
    let history = host
        .open_chat_history(
            &state.conversations,
            session_id,
            &route.provider_id,
            &route.model_id,
            permit.as_ref(),
            &route.route,
        )
        .await
        .map_err(|_| "codex_runtime:session_unavailable")?;
    let resume_fingerprint = history
        .resume_fingerprint()
        .map_err(|_| "codex_runtime:session_unavailable")?;
    Ok(OpenedChat {
        history,
        resume_fingerprint,
    })
}

fn map_open_session_route_err(err: String) -> String {
    if err.starts_with("gateway_owner_blocked:") || err == "codex_runtime:gateway_unavailable" {
        err
    } else {
        "codex_runtime:session_unavailable".to_string()
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn codex_open_session_with_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &LLMState,
    runtime: &crate::codex_runtime_tauri::CodexRuntimeState,
    auth: &crate::auth_tauri::AuthState,
    gateway: &crate::gateway_tauri::GatewayTauriState,
    session_id: String,
    provider_id: String,
    model_id: String,
    workspace: Option<ChatProject>,
) -> Result<OpenedChat, String> {
    let principal = crate::auth_tauri::ChatPrincipal::capture(auth, false).await?;
    let host = runtime.desktop_host_for_login(auth, &principal).await?;
    let recover_gateway = || async {
        let _ =
            crate::gateway_tauri::recover_app_gateway_for_consumer(app, "codex_open_session").await;
    };
    let route = if crate::codex_runtime_tauri::is_builtin_provider_alias(&provider_id) {
        runtime
            .resolve_builtin_turn_route_with_settle(
                gateway,
                principal.region,
                principal.staging,
                &model_id,
                recover_gateway(),
            )
            .await
            .map_err(map_open_session_route_err)?
    } else {
        runtime
            .resolve_turn_route_with_settle(gateway, &provider_id, &model_id, recover_gateway())
            .await
            .map_err(map_open_session_route_err)?
    };
    let selected =
        checked_chat_history(state, &host, &session_id, &route, workspace.as_ref()).await?;
    let history = &selected.history;
    if state
        .abort_flags
        .lock()
        .await
        .contains_key(&history.conversation_id)
        || state
            .desktop_chat_cancellations
            .has_turn(&history.conversation_id)
    {
        return Err("codex_runtime:turn_in_progress".into());
    }
    if gateway.core.snapshot_revision() != route.route_revision || gateway.live_endpoint().is_none()
    {
        return Err("codex_runtime:session_unavailable".into());
    }
    if !principal.with_current(auth, &mut || {}) {
        return Err("codex_runtime:route_revoked".into());
    }
    Ok(selected)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn codex_open_session(
    app: tauri::AppHandle,
    state: tauri::State<'_, LLMState>,
    runtime: tauri::State<'_, crate::codex_runtime_tauri::CodexRuntimeState>,
    auth: tauri::State<'_, crate::auth_tauri::AuthState>,
    gateway: tauri::State<'_, crate::gateway_tauri::GatewayTauriState>,
    session_id: String,
    provider_id: String,
    model_id: String,
    workspace: Option<ChatProject>,
) -> Result<OpenedChat, String> {
    codex_open_session_with_app(
        &app,
        &state,
        &runtime,
        &auth,
        &gateway,
        session_id,
        provider_id,
        model_id,
        workspace,
    )
    .await
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn host_programs_are_not_selectable_chat_projects() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let (engine, actor) = CoordinationEngine::spawn(
            home.join(".kaya/coordination/work.sqlite3"),
            "dev-test".into(),
        )
        .unwrap();
        engine.configure_home(&home);
        for (dir, selectable) in [(".kaya/work", true), (".kaya-host/agents.d", false)] {
            let path = home.join(dir);
            std::fs::create_dir_all(&path).unwrap();
            let meta = engine.ensure_project(&path).await.unwrap();
            let access = engine
                .enroll_project(meta.clone(), "codex", meta.revision, None, false, vec![])
                .await
                .unwrap();
            assert!(access.grant.is_some());
            assert_eq!(
                project_for_chat(&engine, &meta.project_id).is_some(),
                selectable,
                "{dir}"
            );
            if selectable {
                let original = project_for_chat(&engine, &meta.project_id).unwrap();
                assert!(checked_project(Some(&engine), &original).is_ok());
                std::fs::rename(&path, home.join("old")).unwrap();
                std::fs::create_dir(&path).unwrap();
                assert!(
                    checked_project(Some(&engine), &original).is_err(),
                    "同一路径的另一份目录不能沿用原选择"
                );
            }
        }
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn restoring_chat_writable_project_database_cannot_restore_revoked_codex_grant() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let path = home.join("repo");
        std::fs::create_dir(&path).unwrap();
        let db = home.join(".kaya/coordination/work.sqlite3");
        let backup = home.join("backup");
        let (engine, actor) = CoordinationEngine::spawn(db.clone(), "dev-test".into()).unwrap();
        engine.configure_home(&home);
        let project = engine.ensure_project(&path).await.unwrap();
        let access = engine
            .enroll_project(
                project.clone(),
                "codex",
                project.revision,
                None,
                false,
                vec![],
            )
            .await
            .unwrap();
        let original = project_for_chat(&engine, &project.project_id).unwrap();
        actor.shutdown().await.unwrap();
        std::fs::copy(&db, &backup).unwrap();
        let (engine, actor) = CoordinationEngine::spawn(db.clone(), "dev-test".into()).unwrap();
        engine.configure_home(&home);
        engine.recover().await.unwrap();
        assert!(checked_project(Some(&engine), &original).is_ok());
        engine
            .revoke_project_access(
                &project.project_id,
                "codex",
                access.project.revision,
                access.grant.unwrap().revision,
            )
            .await
            .unwrap();
        actor.shutdown().await.unwrap();
        std::fs::copy(&backup, &db).unwrap();
        let (engine, actor) = CoordinationEngine::spawn(db, "dev-test".into()).unwrap();
        engine.configure_home(&home);
        engine.recover().await.unwrap();
        assert!(engine
            .project_access_grant(&project.project_id, "codex")
            .is_some());
        assert!(checked_project(Some(&engine), &original).is_err());
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn codex_open_session_recognizes_builtin_provider_route() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        assert!(crate::codex_runtime_tauri::is_builtin_provider_alias(
            "builtin"
        ));
        assert!(crate::codex_runtime_tauri::is_builtin_provider_alias(
            kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID
        ));
        assert!(!crate::codex_runtime_tauri::is_builtin_provider_alias(
            "p_openai"
        ));

        let tmp = tempfile::tempdir().unwrap();
        let gw = crate::gateway_tauri::GatewayTauriState::new(
            tmp.path().to_path_buf(),
            "com.kaya.test.open_session_builtin".into(),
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

        let runtime = crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
            tmp.path().to_path_buf(),
            gw.consumer_bridge(),
        );
        let route = runtime
            .resolve_builtin_turn_route_with_settle(
                &gw,
                crate::auth_region::Region::Cn,
                false,
                "kimi-k2",
                std::future::ready(()),
            )
            .await
            .expect("codex_open_session builtin route must resolve");
        assert_eq!(
            route.provider_id,
            kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID
        );
        assert_eq!(route.model_id, "kimi-k2");
        assert_eq!(route.wire_model, "kaya/builtin");
        assert!(route.is_limited_adapter);

        gw.stop_live_listener_for_test().await;
    }
}

#[cfg(test)]
mod gateway_recovery_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tauri::Manager;

    fn make_test_llm_state(home: &Path) -> LLMState {
        let home_str = home.to_string_lossy().into_owned();
        let trusted = format!("{home_str}/.kaya");
        LLMState::new(
            kaya_core::llm::conversation::ConversationStore::new(),
            kaya_core::llm::tool_registry::ToolRegistry::new(),
            Arc::new(tokio::sync::Mutex::new(
                kaya_core::llm::scrub::ScrubLevel::Balanced,
            )),
            trusted.clone(),
            home_str.clone(),
            Arc::new(parking_lot::RwLock::new(
                kaya_core::llm::search_config::SearchProvidersConfig::default(),
            )),
            None,
            kaya_core::llm::policy::PolicyContext {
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
            kaya_core::pty::TerminalHistoryStore::default(),
            kaya_core::pty::TerminalWriterStore::new(),
            kaya_core::llm::control_grants::new_control_grant_store(),
            kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
        )
    }

    #[test]
    fn codex_open_session_recovers_stopped_gateway_and_preserves_owner_blocked() {
        use crate::auth_state::{EntitlementSnapshot, Plan, Status};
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
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.open_session_recover".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            assert!(gw.live_endpoint().is_none());

            let auth = crate::auth_tauri::AuthState::new(false);
            *auth.snapshot.write().await = Some(EntitlementSnapshot {
                user_id: "usr_open_session".into(),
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

            let app = tauri::test::mock_app();
            app.manage(make_test_llm_state(tmp.path()));
            app.manage(
                crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                    tmp.path().to_path_buf(),
                    gw.consumer_bridge(),
                ),
            );
            app.manage(auth);
            app.manage(gw);

            // 会话不存在时，会在路由自愈完成后才进入 open_chat_history 返回 session_unavailable；
            // 关键不变量：此前停机的网关监听已被拉起。
            let err = codex_open_session_with_app(
                app.handle(),
                &app.state(),
                &app.state(),
                &app.state(),
                &app.state(),
                "missing-session".into(),
                "builtin".into(),
                "kimi-k2".into(),
                None,
            )
            .await
            .err()
            .expect("missing session must fail after route recovery");
            assert_eq!(err, "codex_runtime:session_unavailable");
            let gw_state = app.state::<crate::gateway_tauri::GatewayTauriState>();
            assert!(
                gw_state.live_endpoint().is_some(),
                "codex_open_session must recover stopped gateway listener"
            );

            gw_state.stop_live_listener_for_test().await;
            match config::claim_owner(tmp.path(), "com.kaya.other", 19743) {
                OwnerClaim::Acquired => {}
                other => panic!("unexpected owner claim: {other:?}"),
            }
            let blocked = codex_open_session_with_app(
                app.handle(),
                &app.state(),
                &app.state(),
                &app.state(),
                &app.state(),
                "missing-session".into(),
                "builtin".into(),
                "kimi-k2".into(),
                None,
            )
            .await
            .err()
            .expect("foreign owner must fail closed");
            assert_eq!(blocked, "gateway_owner_blocked:com.kaya.other");
            assert!(gw_state.live_endpoint().is_none());
        });
    }
}
