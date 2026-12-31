//! 桌面 /compact 只压缩原生 Codex 线程，保留 Kaya 显示历史，不触发第二条记忆巩固链。

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::State;

use kaya_core::chat_runtime::ChatRuntimeKind;
use kaya_core::llm::compact;
use kaya_core::llm::locale::Locale;
use kaya_core::llm::state::LLMState;

use crate::auth_tauri::AuthState;

#[async_trait::async_trait]
pub(crate) trait CodexCompactHost: Send + Sync {
    async fn has_conversation(&self, conversation_id: &str) -> bool;
    async fn compact_conversation(
        &self,
        conversation_id: &str,
        expected_route: (&str, &str),
        abort_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Result<
        kaya_core::chat_runtime::codex_host::CodexCompactResult,
        kaya_core::chat_runtime::RuntimeError,
    >;
    async fn compact_conversation_detailed(
        &self,
        conversation_id: &str,
        expected_route: (&str, &str),
        abort_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Result<
        kaya_core::chat_runtime::codex_host::CodexCompactResult,
        (kaya_core::chat_runtime::RuntimeError, Option<String>),
    > {
        self.compact_conversation(conversation_id, expected_route, abort_rx)
            .await
            .map_err(|err| (err, None))
    }
    /// 上游 Codex 线程已推进但本地保全或 CAS 提交失败时失效热绑定，防止下轮使用分叉状态。
    async fn invalidate_conversation(&self, _conversation_id: &str) {}
}

#[async_trait::async_trait]
impl CodexCompactHost for kaya_core::chat_runtime::codex_host::CodexRuntimeHost {
    async fn has_conversation(&self, conversation_id: &str) -> bool {
        kaya_core::chat_runtime::codex_host::CodexRuntimeHost::has_conversation(
            self,
            conversation_id,
        )
        .await
    }

    async fn compact_conversation(
        &self,
        conversation_id: &str,
        expected_route: (&str, &str),
        abort_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Result<
        kaya_core::chat_runtime::codex_host::CodexCompactResult,
        kaya_core::chat_runtime::RuntimeError,
    > {
        kaya_core::chat_runtime::codex_host::CodexRuntimeHost::compact_conversation(
            self,
            conversation_id,
            expected_route,
            abort_rx,
        )
        .await
    }

    async fn compact_conversation_detailed(
        &self,
        conversation_id: &str,
        expected_route: (&str, &str),
        abort_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Result<
        kaya_core::chat_runtime::codex_host::CodexCompactResult,
        (kaya_core::chat_runtime::RuntimeError, Option<String>),
    > {
        kaya_core::chat_runtime::codex_host::CodexRuntimeHost::compact_conversation_detailed(
            self,
            conversation_id,
            expected_route,
            abort_rx,
        )
        .await
    }

    async fn invalidate_conversation(&self, conversation_id: &str) {
        kaya_core::chat_runtime::codex_host::CodexRuntimeHost::invalidate_conversation(
            self,
            conversation_id,
        )
        .await;
    }
}

async fn release_owned_abort_flag(
    state: &LLMState,
    conversation_id: &str,
    my_sender: &Arc<tokio::sync::watch::Sender<bool>>,
) {
    let mut flags = state.abort_flags.lock().await;
    if flags
        .get(conversation_id)
        .is_some_and(|s| Arc::ptr_eq(s, my_sender))
    {
        flags.remove(conversation_id);
    }
}

/// 若会话当前绑定在活跃 Codex 隔离域线程上，则在 `lock_desktop_chat_start` +
/// `abort_flags`（带 `Arc::ptr_eq` RAII 守卫）保护下委托给 `CodexRuntimeHost` 执行
/// `thread/compact/start`。无热绑定返回 `Ok(None)`，生产分流将其映射为 Codex 错误。
#[cfg(test)]
pub(crate) async fn try_compact_codex_conversation(
    state: &LLMState,
    codex_host: &dyn CodexCompactHost,
    conversation_id: &str,
    locale: Locale,
) -> Result<Option<CompactResult>, String> {
    compact_bound_codex_thread(
        state,
        codex_host,
        &CompactArgs {
            conversation_id: conversation_id.to_string(),
            runtime: ChatRuntimeKind::Codex,
            builtin_model: None,
            options: CompactOptions {
                model: String::new(),
                provider_id: None,
                use_builtin_chat: false,
                builtin_model: None,
                locale,
            },
        },
    )
    .await
}

async fn compact_bound_codex_thread(
    state: &LLMState,
    codex_host: &dyn CodexCompactHost,
    args: &CompactArgs,
) -> Result<Option<CompactResult>, String> {
    let conversation_id = args.conversation_id.as_str();
    let (_abort_flag_guard, my_sender, abort_rx, base_revision) = {
        let _start_guard = state.lock_desktop_chat_start(conversation_id).await;
        if state.abort_flags.lock().await.contains_key(conversation_id) {
            return Err("conversation_busy".into());
        }
        if !codex_host.has_conversation(conversation_id).await {
            return Ok(None);
        }
        let base_revision = state.conversations.revision(conversation_id).await;
        // 在仍持 `start_guard` 时登记本压缩任务的 abort_flag 并保持 `abort_rx` 全程存活，
        // 随后释放 `start_guard`，使并发 `codex_runtime_prepare_switch` / `llm_compact_conversation`
        // 立刻观测到忙态，同时 `llm_abort` 发出的取消信号实时送达。
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let my_sender = Arc::new(abort_tx);
        state
            .abort_flags
            .lock()
            .await
            .insert(conversation_id.to_string(), my_sender.clone());
        let guard = kaya_core::llm::agent::AbortFlagGuard::new(
            state.abort_flags.clone(),
            conversation_id.to_string(),
            my_sender.clone(),
        );
        (guard, my_sender, abort_rx, base_revision)
    };

    let expected_route = match expected_compact_route(args) {
        Ok(route) => route,
        Err(err) => {
            release_owned_abort_flag(state, conversation_id, &my_sender).await;
            drop(_abort_flag_guard);
            return Err(err);
        }
    };
    let compact_out = match codex_host
        .compact_conversation_detailed(conversation_id, expected_route, abort_rx.clone())
        .await
    {
        Ok(out) => out,
        Err((err, builtin_rejection)) => {
            release_owned_abort_flag(state, conversation_id, &my_sender).await;
            drop(_abort_flag_guard);
            if let Some(rejection) = builtin_rejection {
                return Err(rejection);
            }
            return Err(format!("codex_runtime:{}", err.code()));
        }
    };

    let summary = compact_out.summary.trim().to_string();
    let check_authority = || {
        if compact_out
            .memory_authority()
            .is_some_and(|authority| !authority.is_current(conversation_id))
        {
            Err("codex_runtime:route_revoked".to_owned())
        } else {
            Ok(None)
        }
    };
    let summary_msg_opt = if summary.is_empty() {
        None
    } else {
        Some(compact::summary_message(&summary, args.options.locale))
    };
    // 上游原生线程保留自己的历史和记忆来源。这里只提交 Kaya 的压缩投影。
    // 落摘要（含空摘要收敛）全过程持 `lock_desktop_chat_start` 与 `abort_flags`：
    // 严格遵守全局锁序 `lock_desktop_chat_start` -> `abort_flags` -> `conversations`，
    // 将中止信号发布、所有权复查、`apply_compaction_with_authority` 与 `abort_flags` 摘除线性化。
    let commit_res: Result<Option<usize>, String> = {
        let _finish_guard = state.lock_desktop_chat_start(conversation_id).await;
        let mut flags = state.abort_flags.lock().await;
        let (is_owner, is_aborted) = match flags.get(conversation_id) {
            Some(s) if Arc::ptr_eq(s, &my_sender) => (true, *s.borrow() || *abort_rx.borrow()),
            _ => (false, false),
        };
        if !is_owner {
            drop(flags);
            drop(_abort_flag_guard);
            Err("conversation_busy".into())
        } else if is_aborted {
            flags.remove(conversation_id);
            drop(flags);
            drop(_abort_flag_guard);
            Err("codex_runtime:interrupted".into())
        } else {
            let res = match summary_msg_opt {
                None => check_authority(),
                Some(summary_msg) => match base_revision {
                    Some(expected_rev) => match state
                        .conversations
                        .apply_compaction_with_authority(
                            conversation_id,
                            expected_rev,
                            summary_msg,
                            compact_out.memory_authority(),
                        )
                        .await
                    {
                        Ok(snap) => Ok(Some(snap)),
                        Err(kaya_core::llm::conversation::CompactionConflictError::NotFound) => {
                            check_authority()
                        }
                        Err(err) => Err(err.code().to_string()),
                    },
                    None => {
                        // 启动压缩时本地 store 尚无该会话；若期间被带外创建并写入，拒绝覆盖。
                        if state
                            .conversations
                            .revision(conversation_id)
                            .await
                            .is_some()
                        {
                            Err("conversation_modified_during_compaction".into())
                        } else {
                            check_authority()
                        }
                    }
                },
            };
            // 落盘提交完成后、释放 `_finish_guard` 之前在同一把 `abort_flags` 锁内同步摘除标志
            //（防止并发调用方刚拿到 `start_guard` 看到陈旧标志）。
            flags.remove(conversation_id);
            drop(flags);
            drop(_abort_flag_guard);
            res
        }
    };
    let committed = match commit_res {
        Ok(committed) => committed,
        Err(err) => {
            codex_host.invalidate_conversation(conversation_id).await;
            return Err(err);
        }
    };

    if summary.is_empty() {
        return Ok(Some(CompactResult {
            summary,
            dropped_messages: 0,
        }));
    }
    let dropped_messages = committed
        .filter(|&n| n > 0)
        .unwrap_or(compact_out.dropped_messages);

    Ok(Some(CompactResult {
        summary,
        dropped_messages,
    }))
}

#[derive(Deserialize)]
pub struct CompactOptions {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub use_builtin_chat: bool,
    #[serde(default)]
    pub builtin_model: Option<String>,
    #[serde(default)]
    pub locale: Locale,
}

#[derive(Deserialize)]
pub struct CompactArgs {
    pub conversation_id: String,
    /// 生产入口只接纳显式 Codex，旧 wire 缺省值会被拒绝。
    #[serde(default)]
    pub runtime: ChatRuntimeKind,
    #[serde(default)]
    pub builtin_model: Option<String>,
    pub options: CompactOptions,
}

fn compact_is_builtin(args: &CompactArgs) -> bool {
    args.options.use_builtin_chat
        || args
            .options
            .provider_id
            .as_deref()
            .is_some_and(crate::codex_runtime_tauri::is_builtin_provider_alias)
}

fn expected_compact_route(args: &CompactArgs) -> Result<(&str, &str), String> {
    if compact_is_builtin(args) {
        let model = crate::llm_commands::normalize_requested_builtin_model(
            args.options.use_builtin_chat,
            args.options.builtin_model.as_deref(),
            args.builtin_model.as_deref(),
            &args.options.model,
        );
        if !model.is_empty() && !kaya_core::llm::yunhou_models::is_valid_builtin_model_id(model) {
            return Err("codex_runtime:invalid_builtin_model".to_string());
        }
        Ok((
            kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID,
            model,
        ))
    } else {
        Ok((
            args.options
                .provider_id
                .as_deref()
                .unwrap_or_default()
                .trim(),
            args.options.model.trim(),
        ))
    }
}

/// `llm_compact_conversation` 返回摘要正文与 Kaya 历史删除数。
/// Codex 仅在内部压缩时返回空摘要、零删除，保留本地历史作为换线程交接来源。
#[derive(Debug, Serialize, PartialEq)]
pub struct CompactResult {
    pub summary: String,
    pub dropped_messages: usize,
}

async fn check_compact_gate(
    auth_state: &AuthState,
    use_builtin_chat: bool,
) -> Result<Arc<crate::auth_tauri::ChatPrincipal>, String> {
    let feature = if use_builtin_chat {
        "builtin_chat"
    } else {
        "chat"
    };
    crate::auth_tauri::ChatPrincipal::capture_paid(auth_state, feature)
        .await
        .map(Arc::new)
}

/// 压缩入口的按需网关自愈:与普通聊天预检同一条恢复链。恢复可能等待
/// 异步启动,期间账号 / 权益可能已变,恢复前后都必须用原 principal 复核。
async fn recover_compact_gateway<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    auth_state: &AuthState,
    principal: &crate::auth_tauri::ChatPrincipal,
) -> Result<(), String> {
    if !principal.with_current(auth_state, &mut || {}) {
        return Err(crate::codex_runtime_tauri::SWITCH_PRINCIPAL_CHANGED.into());
    }
    match crate::gateway_tauri::recover_app_gateway_for_consumer(app, "llm_compact_conversation")
        .await
    {
        Ok(_) => {}
        Err(err) if err.starts_with("gateway_owner_blocked:") => return Err(err),
        Err(_) => return Err("codex_runtime:gateway_unavailable".into()),
    }
    if !principal.with_current(auth_state, &mut || {}) {
        return Err(crate::codex_runtime_tauri::SWITCH_PRINCIPAL_CHANGED.into());
    }
    Ok(())
}

pub(crate) async fn llm_compact_conversation_with_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &LLMState,
    auth_state: &AuthState,
    codex_runtime: &crate::codex_runtime_tauri::CodexRuntimeState,
    args: CompactArgs,
) -> Result<CompactResult, String> {
    if args.runtime != ChatRuntimeKind::Codex {
        return Err("codex_runtime:invalid_runtime".into());
    }
    let principal = check_compact_gate(auth_state, compact_is_builtin(&args)).await?;
    recover_compact_gateway(app, auth_state, &principal).await?;
    let host = codex_runtime
        .desktop_host_for_login(auth_state, &principal)
        .await?;
    if !principal.with_current(auth_state, &mut || {}) {
        return Err(crate::codex_runtime_tauri::SWITCH_PRINCIPAL_CHANGED.into());
    }
    compact_bound_codex_thread(state, host.as_ref(), &args)
        .await?
        .ok_or_else(|| "codex_runtime:compact_unbound".to_string())
}

#[tauri::command]
pub async fn llm_compact_conversation(
    app: tauri::AppHandle,
    state: State<'_, LLMState>,
    auth_state: State<'_, AuthState>,
    codex_runtime: State<'_, crate::codex_runtime_tauri::CodexRuntimeState>,
    args: CompactArgs,
) -> Result<CompactResult, String> {
    llm_compact_conversation_with_app(&app, &state, &auth_state, &codex_runtime, args).await
}

#[cfg(test)]
async fn dispatch_compact(
    state: &LLMState,
    codex_host: &dyn CodexCompactHost,
    args: &CompactArgs,
    native: impl AsyncFnOnce() -> Result<CompactResult, String>,
) -> Result<CompactResult, String> {
    if args.runtime == ChatRuntimeKind::Codex {
        return compact_bound_codex_thread(state, codex_host, args)
            .await?
            .ok_or_else(|| "codex_runtime:compact_unbound".to_string());
    }
    if state
        .abort_flags
        .lock()
        .await
        .contains_key(&args.conversation_id)
    {
        return Err("conversation_busy".into());
    }
    native().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_state::{EntitlementSnapshot, Plan, Status};
    use tauri::Manager;

    // ─── wire 形状 tripwire(snake_case,仿 chat_args_rejects_camel_case_payload)───

    #[test]
    fn compact_args_deserialize_snake_case_and_reject_camel_case() {
        let a: CompactArgs = serde_json::from_str(
            r#"{"conversation_id":"c_1","options":{"model":"m","api_key":"k","base_url":"https://x/v1","use_builtin_chat":false,"locale":"zh-CN"}}"#,
        )
        .unwrap();
        assert_eq!(a.conversation_id, "c_1");
        assert_eq!(a.options.model, "m");
        // 可选字段缺省(locale → ZhCn,use_builtin_chat → false)。
        let a: CompactArgs = serde_json::from_str(
            r#"{"conversation_id":"c_1","options":{"model":"m","api_key":"k"}}"#,
        )
        .unwrap();
        assert_eq!(a.options.locale, Locale::ZhCn);
        // camelCase tripwire:conversationId 不得被识别(缺必填字段 → Err)。
        let res: Result<CompactArgs, _> = serde_json::from_str(
            r#"{"conversationId":"c_1","options":{"model":"m","api_key":"k"}}"#,
        );
        assert!(res.is_err(), "camelCase payload must NOT deserialize");
    }

    /// Phase 3 Task 5:库 provider 路由 —— provider_id(snake_case)进
    /// CompactOptions;缺省 None(旧路径逐字不变)。
    #[test]
    fn compact_args_accepts_provider_id() {
        let a: CompactArgs = serde_json::from_str(
            r#"{"conversation_id":"c_1","options":{"model":"kimi-for-coding","provider_id":"p_00000001","use_builtin_chat":false,"locale":"zh-CN"}}"#,
        )
        .unwrap();
        assert_eq!(a.options.provider_id.as_deref(), Some("p_00000001"));

        let a: CompactArgs = serde_json::from_str(
            r#"{"conversation_id":"c_1","options":{"model":"m","api_key":"k"}}"#,
        )
        .unwrap();
        assert!(a.options.provider_id.is_none(), "缺省必须 None");

        // camelCase tripwire:providerId 不得被识别。
        let a: CompactArgs = serde_json::from_str(
            r#"{"conversation_id":"c_1","options":{"model":"m","api_key":"k","providerId":"p_1"}}"#,
        )
        .unwrap();
        assert!(a.options.provider_id.is_none());
    }

    // ─── 压缩权限校验───

    fn gate_snapshot(plan: Plan, status: Status) -> EntitlementSnapshot {
        let now = chrono::Utc::now();
        EntitlementSnapshot {
            user_id: "usr_compact_gate".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan,
            status,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: Some(now + chrono::Duration::days(5)),
            subscription_expires_at: Some(now + chrono::Duration::days(5)),
            verified_at: now,
        }
    }

    struct RoutingHost {
        bound: bool,
        polls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl CodexCompactHost for RoutingHost {
        async fn has_conversation(&self, _: &str) -> bool {
            self.polls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.bound
        }

        async fn compact_conversation(
            &self,
            _: &str,
            expected_route: (&str, &str),
            _: tokio::sync::watch::Receiver<bool>,
        ) -> Result<
            kaya_core::chat_runtime::codex_host::CodexCompactResult,
            kaya_core::chat_runtime::RuntimeError,
        > {
            assert_eq!(expected_route, ("p_fixture", "stub"));
            Err(kaya_core::chat_runtime::RuntimeError::RouteRevoked)
        }
    }

    #[tokio::test]
    async fn compact_codex_without_binding_never_resolves_native_client() {
        assert_explicit_compact_route(
            "codex",
            false,
            Err("codex_runtime:compact_unbound"),
            0,
            0,
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn compact_explicit_native_ignores_stale_codex_binding() {
        assert_explicit_compact_route("kaya", true, Ok("native"), 1, 1, 0).await;
    }

    #[tokio::test]
    async fn compact_revoked_codex_route_never_resolves_native_client() {
        assert_explicit_compact_route("codex", true, Err("codex_runtime:route_revoked"), 0, 0, 1)
            .await;
    }

    async fn assert_explicit_compact_route(
        runtime: &str,
        bound: bool,
        expected: Result<&str, &str>,
        resolutions: usize,
        requests: usize,
        codex_polls: usize,
    ) {
        use std::{cell::Cell, sync::atomic::Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let state = make_compact_test_state(tmp.path());
        let id = state.conversations.create().await;
        let before = state.conversations.revision(&id).await;
        let args: CompactArgs = serde_json::from_value(serde_json::json!({
            "conversation_id": id, "runtime": runtime, "options": { "provider_id": "p_fixture", "model": "stub" }
        }))
        .unwrap();
        let host = RoutingHost {
            bound,
            polls: Default::default(),
        };
        let native_resolutions = Cell::new(0);
        let native_requests = Cell::new(0);
        let result = dispatch_compact(&state, &host, &args, async || {
            native_resolutions.set(native_resolutions.get() + 1);
            native_requests.set(native_requests.get() + 1);
            Ok(CompactResult {
                summary: "native".into(),
                dropped_messages: 1,
            })
        })
        .await;
        assert_eq!(native_resolutions.get(), resolutions, "{result:?}");
        assert_eq!(native_requests.get(), requests);
        assert_eq!(host.polls.load(Ordering::Relaxed), codex_polls);
        assert_eq!(
            result
                .as_ref()
                .map(|r| r.summary.as_str())
                .map_err(String::as_str),
            expected
        );
        assert_eq!(state.conversations.revision(&id).await, before);
    }

    #[tokio::test]
    async fn compact_gate_anonymous_rejected_at_login_gate() {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let auth = app.state::<AuthState>();
        for builtin in [false, true] {
            let err = check_compact_gate(&auth, builtin)
                .await
                .expect_err("未登录必须被拒");
            assert_eq!(err, "entitlement: not logged in", "got: {err}");
        }
    }

    #[tokio::test]
    async fn compact_gate_builtin_unpaid_hard_error() {
        // 与自动巩固的 skipped_paid_gate 软跳过不同:/compact 是显式用户
        // 动作,内置无付费 → 硬 Err(entitlement: 前缀,前端映射引导文案)。
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Expired));
        let auth = app.state::<AuthState>();
        let err = check_compact_gate(&auth, true)
            .await
            .expect_err("内置无付费必须硬拒");
        assert!(err.starts_with("entitlement:"), "got: {err}");
        // 桌面 Chat 压缩统一受付费/试用门禁保护：过期时内置与自备模型均硬拒。
        let byok_err = check_compact_gate(&auth, false)
            .await
            .expect_err("桌面自备模型无付费压缩必须硬拒");
        assert!(byok_err.starts_with("entitlement:"), "got: {byok_err}");
        // 付费 + 内置/自备:放行。
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Monthly, Status::Active));
        assert!(check_compact_gate(&auth, true).await.is_ok());
        assert!(check_compact_gate(&auth, false).await.is_ok());
    }

    #[tokio::test]
    async fn compact_args_parses_builtin_model_and_enforces_paid_gate_for_all_models() {
        let args: CompactArgs = serde_json::from_str(
            r#"{"conversation_id":"c_b","runtime":"codex","builtin_model":"kimi-k2","options":{"model":"","use_builtin_chat":true,"locale":"zh-CN"}}"#,
        )
        .expect("CompactArgs must parse use_builtin_chat + builtin_model");
        assert!(args.options.use_builtin_chat);
        assert_eq!(
            expected_compact_route(&args).expect("valid builtin model"),
            (
                kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID,
                "kimi-k2"
            )
        );

        // AA3: provider_id="builtin" + use_builtin_chat=false (no builtin_model) normalizes options.model identically to Chat
        let alias_args: CompactArgs = serde_json::from_str(
            r#"{"conversation_id":"c_alias","runtime":"codex","options":{"provider_id":"builtin","model":"kimi-k2","use_builtin_chat":false,"locale":"zh-CN"}}"#,
        )
        .expect("CompactArgs provider alias");
        assert_eq!(
            expected_compact_route(&alias_args).expect("alias builtin route"),
            (
                kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID,
                "kimi-k2"
            )
        );

        // Residual legacy BYOK options.model with use_builtin_chat=true and no builtin_model stays follow-default ""
        let default_args: CompactArgs = serde_json::from_str(
            r#"{"conversation_id":"c_def","runtime":"codex","options":{"model":"deepseek-chat","use_builtin_chat":true,"locale":"zh-CN"}}"#,
        )
        .expect("CompactArgs default builtin");
        assert_eq!(
            expected_compact_route(&default_args).expect("default builtin route"),
            (kaya_core::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID, "")
        );

        // AA8: credential-shaped builtin model ID is rejected fail-closed without echoing raw secret
        let secret_args: CompactArgs = serde_json::from_str(
            r#"{"conversation_id":"c_sec","runtime":"codex","builtin_model":"sk-live-1234567890abcdef123456","options":{"model":"","use_builtin_chat":true,"locale":"zh-CN"}}"#,
        )
        .expect("CompactArgs secret builtin");
        assert_eq!(
            expected_compact_route(&secret_args).expect_err("secret model id must fail"),
            "codex_runtime:invalid_builtin_model"
        );

        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        *app.state::<AuthState>().snapshot.write().await =
            Some(gate_snapshot(Plan::Trial, Status::Expired));
        let auth = app.state::<AuthState>();
        let byok_err = check_compact_gate(&auth, false)
            .await
            .expect_err("expired BYOK desktop compact must be rejected");
        assert!(
            byok_err.starts_with("entitlement: subscription required"),
            "got: {byok_err}"
        );
        assert!(byok_err.contains("feature=chat"), "got: {byok_err}");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn compact_routes_codex_conversation_to_codex_host_and_rejects_busy() {
        use kaya_core::chat_runtime::codex_host::CodexCompactResult;
        use kaya_core::chat_runtime::{ChatRuntimeKind, RuntimeError};
        use kaya_core::llm::conversation::ConversationStore;
        use kaya_core::llm::policy::PolicyContext;
        use kaya_core::llm::scrub::ScrubLevel;
        use kaya_core::llm::search_config::SearchProvidersConfig;
        use kaya_core::llm::tool_registry::ToolRegistry;
        use kaya_core::llm::types::{Message, Role};
        use kaya_core::pty::{TerminalHistoryStore, TerminalWriterStore};
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        use tokio::sync::Notify;

        struct MockCodexCompactHost {
            bound_conv: String,
            calls: AtomicUsize,
            entered: Arc<Notify>,
            release: Arc<Notify>,
            result: parking_lot::Mutex<Result<CodexCompactResult, RuntimeError>>,
        }

        #[async_trait::async_trait]
        impl CodexCompactHost for MockCodexCompactHost {
            async fn has_conversation(&self, conversation_id: &str) -> bool {
                conversation_id == self.bound_conv
            }

            async fn compact_conversation(
                &self,
                _conversation_id: &str,
                _: (&str, &str),
                _abort_rx: tokio::sync::watch::Receiver<bool>,
            ) -> Result<CodexCompactResult, RuntimeError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_one();
                self.release.notified().await;
                self.result.lock().clone()
            }
        }

        let make_state = |home: &std::path::Path| -> LLMState {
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
        };

        tokio::time::timeout(Duration::from_secs(5), async {
            let _home_lock = crate::HOME_LOCK.lock();
            let _home_guard = crate::app_log_tauri::HomeGuard::new();
            let tmp = tempfile::tempdir().expect("tempdir");
            let state = Arc::new(make_state(tmp.path()));
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.t7.compact".into(),
            );
            let codex_runtime =
                crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                    tmp.path().to_path_buf(),
                    gw.consumer_bridge(),
                );

            let codex_conv = state.conversations.create().await;
            let native_conv = state.conversations.create().await;
            for (role, text) in [(Role::User, "hi"), (Role::Assistant, "hello")] {
                let mid = format!("m_{}", uuid::Uuid::new_v4().simple());
                state
                    .conversations
                    .append_message(
                        &codex_conv,
                        Message {
                            turn_identity: None,
                            id: mid,
                            role,
                            content: text.to_string(),
                            reasoning: None,
                            tool_calls: None,
                            tool_call_id: None,
                            images: vec![],
                            created_at: 1,
                        },
                    )
                    .await;
            }

            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let mock_host = Arc::new(MockCodexCompactHost {
                bound_conv: codex_conv.clone(),
                calls: AtomicUsize::new(0),
                entered: entered.clone(),
                release: release.clone(),
                result: parking_lot::Mutex::new(Ok(CodexCompactResult::new(
                    "Compacted Codex context.".to_string(),
                    2,
                ))),
            });

            // 1. Native Kaya 会话（has_conversation == false）不走 Codex 压缩，返回 Ok(None)。
            let native_res = try_compact_codex_conversation(
                &state,
                mock_host.as_ref(),
                &native_conv,
                Locale::En,
            )
            .await
            .expect("native conv should fall through cleanly");
            assert_eq!(native_res, None);
            assert_eq!(mock_host.calls.load(Ordering::SeqCst), 0);

            // 2. 已有在途回合的 Codex 会话必须 fail-closed 返回 conversation_busy。
            let (busy_tx, _busy_rx) = tokio::sync::watch::channel(false);
            state
                .abort_flags
                .lock()
                .await
                .insert(codex_conv.clone(), Arc::new(busy_tx));
            let busy_err =
                try_compact_codex_conversation(&state, mock_host.as_ref(), &codex_conv, Locale::En)
                    .await
                    .expect_err("busy codex conv must reject compaction");
            assert_eq!(busy_err, "conversation_busy");
            assert_eq!(mock_host.calls.load(Ordering::SeqCst), 0);
            state.abort_flags.lock().await.remove(&codex_conv);

            // 3. 空闲 Codex 会话在压缩期间持有 abort_flag，并发 prepare_switch 与并发 compact 均被拒。
            let state_bg = Arc::clone(&state);
            let host_bg = Arc::clone(&mock_host);
            let conv_bg = codex_conv.clone();
            let compact_task = tokio::spawn(async move {
                try_compact_codex_conversation(&state_bg, host_bg.as_ref(), &conv_bg, Locale::En)
                    .await
            });
            entered.notified().await;

            assert!(
                state.abort_flags.lock().await.contains_key(&codex_conv),
                "abort_flags must stay registered while Codex compaction is in flight"
            );
            let switch_err = codex_runtime
                .prepare_switch(
                    &state,
                    crate::codex_runtime_tauri::PrepareSwitchArgs {
                        old_conversation_id: Some(codex_conv.clone()),
                        target_runtime: ChatRuntimeKind::Kaya,
                        carry_summary: false,
                    },
                )
                .await
                .expect_err("prepare_switch must reject while Codex compaction is in progress");
            assert_eq!(switch_err, "codex_runtime:turn_in_progress");

            let concurrent_compact_err =
                try_compact_codex_conversation(&state, mock_host.as_ref(), &codex_conv, Locale::En)
                    .await
                    .expect_err("concurrent compact must reject with conversation_busy");
            assert_eq!(concurrent_compact_err, "conversation_busy");

            release.notify_one();
            let compacted = compact_task
                .await
                .expect("compact task join")
                .expect("codex compact should succeed")
                .expect("codex compact must return Some(CompactResult)");
            assert_eq!(compacted.summary, "Compacted Codex context.");
            assert_eq!(compacted.dropped_messages, 2);
            assert!(
                !state.abort_flags.lock().await.contains_key(&codex_conv),
                "RAII AbortFlagGuard must clean up abort_flags after Codex compaction"
            );
            let store_msgs = state.conversations.messages(&codex_conv).await;
            assert_eq!(store_msgs.len(), 1);
            assert!(store_msgs[0].content.contains("Compacted Codex context."));

            // Codex 0.169.0 在真实本地压缩时不发摘要正文，Kaya 历史仍可用于换线程交接。
            *mock_host.result.lock() = Ok(CodexCompactResult::new(String::new(), 0));
            release.notify_one();
            let runtime_only =
                try_compact_codex_conversation(&state, mock_host.as_ref(), &codex_conv, Locale::En)
                    .await
                    .unwrap()
                    .unwrap();
            assert!(runtime_only.summary.is_empty());
            assert_eq!(runtime_only.dropped_messages, 0);
            assert_eq!(
                state.conversations.messages(&codex_conv).await[0].id,
                store_msgs[0].id
            );
            assert!(!state.abort_flags.lock().await.contains_key(&codex_conv));

            // 4. CodexRuntimeHost 返回错误时映射为 `codex_runtime:<code>` 且仍清干净 abort_flags。
            let saved_revision = state.conversations.revision(&codex_conv).await;
            for failure in [RuntimeError::RouteRevoked, RuntimeError::ProtocolError] {
                *mock_host.result.lock() = Err(failure);
                release.notify_one();
                let err_res = try_compact_codex_conversation(
                    &state,
                    mock_host.as_ref(),
                    &codex_conv,
                    Locale::En,
                )
                .await
                .expect_err("host error must propagate with codex_runtime: prefix");
                assert_eq!(err_res, format!("codex_runtime:{}", failure.code()));
                assert_eq!(
                    state.conversations.revision(&codex_conv).await,
                    saved_revision
                );
                assert!(!state.abort_flags.lock().await.contains_key(&codex_conv));
            }

            // 5. 真实 CodexRuntimeHost（未绑定会话）同样安全返回 Ok(None)。
            let real_host = codex_runtime.host();
            let real_res = try_compact_codex_conversation(
                &state,
                real_host.as_ref(),
                &native_conv,
                Locale::En,
            )
            .await
            .expect("real host unbound conv must fall through");
            assert_eq!(real_res, None);
        })
        .await
        .expect("compact_routes_codex_conversation_to_codex_host_and_rejects_busy timed out");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn compact_finish_phase_serializes_still_owner_and_apply_compaction_under_start_lock() {
        use kaya_core::chat_runtime::codex_host::CodexCompactResult;
        use kaya_core::chat_runtime::RuntimeError;
        use kaya_core::llm::conversation::ConversationStore;
        use kaya_core::llm::policy::PolicyContext;
        use kaya_core::llm::scrub::ScrubLevel;
        use kaya_core::llm::search_config::SearchProvidersConfig;
        use kaya_core::llm::tool_registry::ToolRegistry;
        use kaya_core::llm::types::{Message, Role};
        use kaya_core::pty::{TerminalHistoryStore, TerminalWriterStore};
        use std::collections::HashMap;
        use std::time::Duration;
        use tokio::sync::Notify;

        struct GateCompactHost {
            bound_conv: String,
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl CodexCompactHost for GateCompactHost {
            async fn has_conversation(&self, conversation_id: &str) -> bool {
                conversation_id == self.bound_conv
            }

            async fn compact_conversation(
                &self,
                _conversation_id: &str,
                _: (&str, &str),
                _abort_rx: tokio::sync::watch::Receiver<bool>,
            ) -> Result<CodexCompactResult, RuntimeError> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(CodexCompactResult::new(
                    "Stale compact summary".to_string(),
                    2,
                ))
            }
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            let _home_lock = crate::HOME_LOCK.lock();
            let _home_guard = crate::app_log_tauri::HomeGuard::new();
            let tmp = tempfile::tempdir().expect("tempdir");
            let home_str = tmp.path().to_string_lossy().into_owned();
            let trusted = format!("{home_str}/.kaya");
            let state = Arc::new(LLMState::new(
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
            ));

            let conv_id = state.conversations.create().await;
            state
                .conversations
                .append_message(
                    &conv_id,
                    Message {
                        turn_identity: None,
                        id: "m_old_1".into(),
                        role: Role::User,
                        content: "old question".into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        images: vec![],
                        created_at: 1,
                    },
                )
                .await;

            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let host = Arc::new(GateCompactHost {
                bound_conv: conv_id.clone(),
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            });

            let state_bg = Arc::clone(&state);
            let host_bg = Arc::clone(&host);
            let conv_bg = conv_id.clone();
            let compact_task = tokio::spawn(async move {
                try_compact_codex_conversation(&state_bg, host_bg.as_ref(), &conv_bg, Locale::En)
                    .await
            });
            entered.notified().await;

            // 在 compact_conversation 返回前抢先持有 `lock_desktop_chat_start`，
            // 验证收尾阶段必须等待该锁，不能在 `still_owner` 与 `apply_compaction` 间发生竞态。
            let start_guard = state.lock_desktop_chat_start(&conv_id).await;
            release.notify_one();
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(
                !compact_task.is_finished(),
                "finish phase must wait for lock_desktop_chat_start before applying compaction"
            );

            // 模拟新回合在 start_guard 保护下接管 abort_flags 并写入新消息：
            let (new_tx, _new_rx) = tokio::sync::watch::channel(false);
            let new_sender = Arc::new(new_tx);
            state
                .abort_flags
                .lock()
                .await
                .insert(conv_id.clone(), new_sender.clone());
            state
                .conversations
                .append_message(
                    &conv_id,
                    Message {
                        turn_identity: None,
                        id: "m_new_turn_1".into(),
                        role: Role::User,
                        content: "new concurrent user message".into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        images: vec![],
                        created_at: 2,
                    },
                )
                .await;
            drop(start_guard);

            let res = compact_task.await.expect("compact task join");
            assert_eq!(
                res.expect_err("takeover during finish lock must abort compaction"),
                "conversation_busy"
            );

            // 新消息必须完好保留，不得被陈旧摘要覆盖，且新回合的 abort_flag 未被误删。
            let msgs = state.conversations.messages(&conv_id).await;
            assert_eq!(msgs.len(), 2);
            assert_eq!(msgs[1].content, "new concurrent user message");
            assert!(state
                .abort_flags
                .lock()
                .await
                .get(&conv_id)
                .is_some_and(|s| Arc::ptr_eq(s, &new_sender)));
        })
        .await
        .expect("compact finish serialization test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn try_compact_codex_conversation_clears_abort_flag_before_releasing_finish_lock() {
        use kaya_core::chat_runtime::codex_host::CodexCompactResult;
        use kaya_core::chat_runtime::RuntimeError;
        use kaya_core::llm::conversation::ConversationStore;
        use kaya_core::llm::policy::PolicyContext;
        use kaya_core::llm::scrub::ScrubLevel;
        use kaya_core::llm::search_config::SearchProvidersConfig;
        use kaya_core::llm::tool_registry::ToolRegistry;
        use kaya_core::llm::types::{Message, Role};
        use kaya_core::pty::{TerminalHistoryStore, TerminalWriterStore};
        use std::collections::HashMap;
        use std::time::Duration;

        struct ImmediateCompactHost {
            bound_conv: String,
        }

        #[async_trait::async_trait]
        impl CodexCompactHost for ImmediateCompactHost {
            async fn has_conversation(&self, conversation_id: &str) -> bool {
                conversation_id == self.bound_conv
            }

            async fn compact_conversation(
                &self,
                _conversation_id: &str,
                _: (&str, &str),
                _abort_rx: tokio::sync::watch::Receiver<bool>,
            ) -> Result<CodexCompactResult, RuntimeError> {
                Ok(CodexCompactResult::new("compacted summary".into(), 1))
            }
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            let _home_lock = crate::HOME_LOCK.lock();
            let _home_guard = crate::app_log_tauri::HomeGuard::new();
            let tmp = tempfile::tempdir().expect("tempdir");
            let home_str = tmp.path().to_string_lossy().into_owned();
            let trusted = format!("{home_str}/.kaya");
            let state = Arc::new(LLMState::new(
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
            ));

            let conv_id = state.conversations.create().await;
            state
                .conversations
                .append_message(
                    &conv_id,
                    Message {
                        turn_identity: None,
                        id: "m_cmp_1".into(),
                        role: Role::User,
                        content: "older turn".into(),
                        reasoning: None,
                        tool_calls: None,
                        tool_call_id: None,
                        images: vec![],
                        created_at: 1,
                    },
                )
                .await;


            let host = Arc::new(ImmediateCompactHost {
                bound_conv: conv_id.clone(),
            });

            let state_bg = Arc::clone(&state);
            let host_bg = Arc::clone(&host);
            let conv_bg = conv_id.clone();
            let compact_task = tokio::spawn(async move {
                try_compact_codex_conversation(&state_bg, host_bg.as_ref(), &conv_bg, Locale::En)
                    .await
            });

            // 等压缩摘要落入 conversations 后，紧接着抢 lock_desktop_chat_start：
            // 此时 _finish_guard 已释放，abort_flags 绝不可残留陈旧标志。
            loop {
                let msgs = state.conversations.messages(&conv_id).await;
                if msgs.len() == 1 && msgs[0].id.starts_with("m_compact_") {
                    break;
                }
                tokio::task::yield_now().await;
            }
            let _start_guard = state.lock_desktop_chat_start(&conv_id).await;
            assert!(
                !state.abort_flags.lock().await.contains_key(&conv_id),
                "concurrent caller acquiring lock_desktop_chat_start must never observe a stale abort_flag after compaction commits"
            );
            drop(_start_guard);

            let res = compact_task
                .await
                .expect("compact task join")
                .expect("compact result")
                .expect("codex branch");
            assert_eq!(res.summary, "compacted summary");
        })
        .await
        .expect("compact abort_flag release ordering test timed out");
    }

    fn make_compact_test_state(home: &std::path::Path) -> LLMState {
        use kaya_core::llm::conversation::ConversationStore;
        use kaya_core::llm::policy::PolicyContext;
        use kaya_core::llm::scrub::ScrubLevel;
        use kaya_core::llm::search_config::SearchProvidersConfig;
        use kaya_core::llm::tool_registry::ToolRegistry;
        use kaya_core::pty::{TerminalHistoryStore, TerminalWriterStore};
        use std::collections::HashMap;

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
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn compact_codex_real_abort_cancels_wait_and_rejects_both_non_empty_and_empty_summary() {
        use kaya_core::chat_runtime::codex_host::CodexCompactResult;
        use kaya_core::chat_runtime::RuntimeError;
        use kaya_core::llm::types::{Message, Role};
        use std::time::Duration;
        use tokio::sync::Notify;

        struct AbortAwareCodexCompactHost {
            bound_conv: String,
            entered: Arc<Notify>,
            release: Arc<Notify>,
            observe_abort_inline: bool,
            summary: String,
        }

        #[async_trait::async_trait]
        impl CodexCompactHost for AbortAwareCodexCompactHost {
            async fn has_conversation(&self, conversation_id: &str) -> bool {
                conversation_id == self.bound_conv
            }

            async fn compact_conversation(
                &self,
                _conversation_id: &str,
                _: (&str, &str),
                mut abort_rx: tokio::sync::watch::Receiver<bool>,
            ) -> Result<CodexCompactResult, RuntimeError> {
                self.entered.notify_one();
                if self.observe_abort_inline {
                    tokio::select! {
                        biased;
                        _ = async {
                            if *abort_rx.borrow() {
                                return;
                            }
                            while abort_rx.changed().await.is_ok() {
                                if *abort_rx.borrow() {
                                    return;
                                }
                            }
                            std::future::pending::<()>().await;
                        } => return Err(RuntimeError::Interrupted),
                        _ = self.release.notified() => {}
                    }
                } else {
                    self.release.notified().await;
                }
                Ok(CodexCompactResult::new(
                    self.summary.clone(),
                    if self.summary.is_empty() { 0 } else { 2 },
                ))
            }
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            let _home_lock = crate::HOME_LOCK.lock();
            let _home_guard = crate::app_log_tauri::HomeGuard::new();
            let tmp = tempfile::tempdir().expect("tempdir");
            let state = Arc::new(make_compact_test_state(tmp.path()));
            let gw = crate::gateway_tauri::GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.compact.codex.abort".into(),
            );
            let codex_runtime =
                crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                    tmp.path().to_path_buf(),
                    gw.consumer_bridge(),
                );

            let conv_id = state.conversations.create().await;
            for (role, text) in [(Role::User, "q"), (Role::Assistant, "a")] {
                state
                    .conversations
                    .append_message(
                        &conv_id,
                        Message {
                            turn_identity: None,
                            id: format!("m_{}", uuid::Uuid::new_v4().simple()),
                            role,
                            content: text.into(),
                            reasoning: None,
                            tool_calls: None,
                            tool_call_id: None,
                            images: vec![],
                            created_at: 1,
                        },
                    )
                    .await;
            }
            let rev_initial = state.conversations.revision(&conv_id).await.unwrap();

            // 1. Codex /compact 等待中经真实 abort_conversation_inner 取消：abort_rx 立刻唤醒并返回 interrupted。
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let host_wait = Arc::new(AbortAwareCodexCompactHost {
                bound_conv: conv_id.clone(),
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                observe_abort_inline: true,
                summary: "Never returned".into(),
            });
            let state_bg = Arc::clone(&state);
            let conv_bg = conv_id.clone();
            let task1 = tokio::spawn(async move {
                try_compact_codex_conversation(&state_bg, host_wait.as_ref(), &conv_bg, Locale::En)
                    .await
            });
            entered.notified().await;
            crate::llm_commands::abort_conversation_inner(&state, &codex_runtime, &conv_id)
                .await
                .unwrap();
            let err1 = task1
                .await
                .unwrap()
                .expect_err("aborted codex compact wait must return Err");
            assert_eq!(err1, "codex_runtime:interrupted");
            assert_eq!(
                state.conversations.revision(&conv_id).await,
                Some(rev_initial)
            );
            assert!(!state.abort_flags.lock().await.contains_key(&conv_id));

            // 2. Codex 返回非空摘要但在提交锁前已被真实 abort_conversation_inner 中止：零提交 + interrupted。
            let entered2 = Arc::new(Notify::new());
            let release2 = Arc::new(Notify::new());
            let host_nonempty = Arc::new(AbortAwareCodexCompactHost {
                bound_conv: conv_id.clone(),
                entered: Arc::clone(&entered2),
                release: Arc::clone(&release2),
                observe_abort_inline: false,
                summary: "Should not commit".into(),
            });
            let state_bg = Arc::clone(&state);
            let conv_bg = conv_id.clone();
            let task2 = tokio::spawn(async move {
                try_compact_codex_conversation(
                    &state_bg,
                    host_nonempty.as_ref(),
                    &conv_bg,
                    Locale::En,
                )
                .await
            });
            entered2.notified().await;
            let start_guard = state.lock_desktop_chat_start(&conv_id).await;
            release2.notify_one();
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            crate::llm_commands::abort_conversation_inner(&state, &codex_runtime, &conv_id)
                .await
                .unwrap();
            drop(start_guard);
            let err2 = task2
                .await
                .unwrap()
                .expect_err("aborted non-empty codex compact must fail before commit");
            assert_eq!(err2, "codex_runtime:interrupted");
            assert_eq!(
                state.conversations.revision(&conv_id).await,
                Some(rev_initial)
            );
            assert_eq!(state.conversations.messages(&conv_id).await.len(), 2);
            assert!(!state.abort_flags.lock().await.contains_key(&conv_id));

            // 3. Codex 返回空摘要但已被真实 abort_conversation_inner 中止：绝不可返回 Ok(Some(empty))，
            //    必须经同一 _finish_guard + abort_flags 校验返回 Err("codex_runtime:interrupted")！
            let entered3 = Arc::new(Notify::new());
            let release3 = Arc::new(Notify::new());
            let host_empty = Arc::new(AbortAwareCodexCompactHost {
                bound_conv: conv_id.clone(),
                entered: Arc::clone(&entered3),
                release: Arc::clone(&release3),
                observe_abort_inline: false,
                summary: String::new(),
            });
            let state_bg = Arc::clone(&state);
            let conv_bg = conv_id.clone();
            let task3 = tokio::spawn(async move {
                try_compact_codex_conversation(&state_bg, host_empty.as_ref(), &conv_bg, Locale::En)
                    .await
            });
            entered3.notified().await;
            let start_guard3 = state.lock_desktop_chat_start(&conv_id).await;
            release3.notify_one();
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            crate::llm_commands::abort_conversation_inner(&state, &codex_runtime, &conv_id)
                .await
                .unwrap();
            drop(start_guard3);
            let err3 = task3
                .await
                .unwrap()
                .expect_err("aborted empty-summary codex compact must NOT return Ok(Some(empty))");
            assert_eq!(err3, "codex_runtime:interrupted");
            assert_eq!(
                state.conversations.revision(&conv_id).await,
                Some(rev_initial)
            );
            assert!(!state.abort_flags.lock().await.contains_key(&conv_id));
        })
        .await
        .expect("compact_codex_real_abort test timed out");
    }

    #[tokio::test]
    async fn compact_codex_surfaces_builtin_rejection_sentinel_over_protocol_error() {
        struct BuiltinRejectingCompactHost {
            bound_conv: String,
        }

        #[async_trait::async_trait]
        impl CodexCompactHost for BuiltinRejectingCompactHost {
            async fn has_conversation(&self, conversation_id: &str) -> bool {
                conversation_id == self.bound_conv
            }

            async fn compact_conversation(
                &self,
                _conversation_id: &str,
                _expected_route: (&str, &str),
                _abort_rx: tokio::sync::watch::Receiver<bool>,
            ) -> Result<
                kaya_core::chat_runtime::codex_host::CodexCompactResult,
                kaya_core::chat_runtime::RuntimeError,
            > {
                Err(kaya_core::chat_runtime::RuntimeError::ProtocolError)
            }

            async fn compact_conversation_detailed(
                &self,
                _conversation_id: &str,
                _expected_route: (&str, &str),
                _abort_rx: tokio::sync::watch::Receiver<bool>,
            ) -> Result<
                kaya_core::chat_runtime::codex_host::CodexCompactResult,
                (kaya_core::chat_runtime::RuntimeError, Option<String>),
            > {
                Err((
                    kaya_core::chat_runtime::RuntimeError::ProtocolError,
                    Some("builtin_model_rejected:unknown_model".into()),
                ))
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let state = make_compact_test_state(tmp.path());
        let conv_id = state.conversations.create().await;
        let host = BuiltinRejectingCompactHost {
            bound_conv: conv_id.clone(),
        };
        let err = try_compact_codex_conversation(&state, &host, &conv_id, Locale::ZhCn)
            .await
            .expect_err("compact must return builtin rejection sentinel");
        assert_eq!(err, "builtin_model_rejected:unknown_model");
        assert!(!state.abort_flags.lock().await.contains_key(&conv_id));
    }

    #[test]
    fn compact_with_app_recovers_stopped_gateway_and_preserves_owner_blocked() {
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
                "com.kaya.test.compact.gateway_recover".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            assert!(gw.live_endpoint().is_none());

            let auth = AuthState::new(false);
            *auth.snapshot.write().await = Some(gate_snapshot(Plan::Monthly, Status::Active));
            let app = tauri::test::mock_app();
            app.manage(make_compact_test_state(tmp.path()));
            app.manage(
                crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                    tmp.path().to_path_buf(),
                    gw.consumer_bridge(),
                ),
            );
            app.manage(auth);
            app.manage(gw);

            let args = || CompactArgs {
                conversation_id: "conv_missing_compact".into(),
                runtime: ChatRuntimeKind::Codex,
                builtin_model: None,
                options: CompactOptions {
                    model: "stub".into(),
                    provider_id: Some("p_fixture".into()),
                    use_builtin_chat: false,
                    builtin_model: None,
                    locale: Locale::En,
                },
            };

            let err = llm_compact_conversation_with_app(
                app.handle(),
                &app.state(),
                &app.state(),
                &app.state(),
                args(),
            )
            .await
            .expect_err("missing compact conversation must fail after recovery");
            assert_eq!(err, "codex_runtime:compact_unbound");
            let gw_state = app.state::<crate::gateway_tauri::GatewayTauriState>();
            assert!(
                gw_state.live_endpoint().is_some(),
                "compact must recover the stopped gateway listener"
            );

            gw_state.stop_live_listener_for_test().await;
            assert!(gw_state.live_endpoint().is_none());
            match config::claim_owner(tmp.path(), "com.kaya.other", 19743) {
                OwnerClaim::Acquired => {}
                other => panic!("unexpected owner claim: {other:?}"),
            }
            let blocked = llm_compact_conversation_with_app(
                app.handle(),
                &app.state(),
                &app.state(),
                &app.state(),
                args(),
            )
            .await
            .expect_err("foreign owner must fail closed");
            assert_eq!(blocked, "gateway_owner_blocked:com.kaya.other");
            assert!(gw_state.live_endpoint().is_none());
        });
    }

    #[test]
    fn compact_gateway_recovery_failure_is_gateway_unavailable() {
        use kaya_core::gateway::config::{self, GatewayConfig};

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
                "com.kaya.test.compact.gateway_recover_failure".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            let auth = AuthState::new(false);
            *auth.snapshot.write().await = Some(gate_snapshot(Plan::Monthly, Status::Active));
            let app = tauri::test::mock_app();
            app.manage(make_compact_test_state(tmp.path()));
            app.manage(
                crate::codex_runtime_tauri::CodexRuntimeState::with_verified_sidecar_for_test(
                    tmp.path().to_path_buf(),
                    gw.consumer_bridge(),
                ),
            );
            app.manage(auth);
            app.manage(gw);
            let args = || CompactArgs {
                conversation_id: "conv_missing_compact".into(),
                runtime: ChatRuntimeKind::Codex,
                builtin_model: None,
                options: CompactOptions {
                    model: "stub".into(),
                    provider_id: Some("p_fixture".into()),
                    use_builtin_chat: false,
                    builtin_model: None,
                    locale: Locale::En,
                },
            };
            let first = llm_compact_conversation_with_app(
                app.handle(),
                &app.state(),
                &app.state(),
                &app.state(),
                args(),
            )
            .await
            .expect_err("missing compact conversation must fail after recovery");
            assert_eq!(first, "codex_runtime:compact_unbound");
            let gw_state = app.state::<crate::gateway_tauri::GatewayTauriState>();
            assert!(gw_state.live_endpoint().is_some(), "listener recovered");
            gw_state.stop_live_listener_for_test().await;
            gw_state.mark_exiting_for_test();
            let err = llm_compact_conversation_with_app(
                app.handle(),
                &app.state(),
                &app.state(),
                &app.state(),
                args(),
            )
            .await
            .expect_err("gateway start failure must stay fail-closed");
            assert_eq!(err, "codex_runtime:gateway_unavailable");
            assert!(gw_state.live_endpoint().is_none());
        });
    }
}
