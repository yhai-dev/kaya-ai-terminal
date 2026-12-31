//! 内置模型目录拉取命令(model picker,2026-09-28;
//! 内置模型目录接口契约)。
//!
//! 薄壳:token 注入与 401 force-refresh 重放照抄 usage_tauri.rs 模式,
//! 目录解析与错误分类在 kaya-core `yunhou_models`(可离线测试)。
//!
//! 限流(E4):/chat/models 与 /chat 共用限流桶(10/s burst 20)——
//! 本命令不做缓存,缓存 TTL 与失败退避在前端 chatModels.ts;Rust 侧只
//! 保证失败形态结构化(前端据此决定退避 / 隐藏选择器 / 走登录流程)。
//!
//! 可观测性(2026-09-28,staging 联调排查缺口):前端失败路径是静默的
//! (退避 + 隐藏 picker),不留下任何痕迹 —— 「picker 为什么没出现」
//! 无从下手。本命令每次调用写一条 app_log(tag "models",event
//! "chat_models_list"):status + 目录条数 + 能力分布 + 固定失败分类
//! (如 malformed_body = 拿到了 HTML SPA 页面,即路由不存在 / 指错域)。
//! 模型 id / provider 与原始错误正文都不进日志。

use std::sync::Arc;

use serde::Serialize;
use tauri::Manager;

use crate::auth_tauri::{builtin_chat_token_for_principal, ChatPrincipal};
use kaya_core::llm::yunhou_models::{fetch_chat_models_with_authority, ChatModelsError};

/// 拉取结果。全部失败形态走 Ok(status != "ok") 单路径返回 —— picker
/// 是辅助 UI,失败不该以 invoke reject 的形式打断聊天面板;Err 只留给
/// 结构性问题(当前无:token 获取失败也归到 "unauthorized")。
#[derive(Debug, Serialize)]
pub struct ChatModelsResponse {
    /// "ok" | "unauthorized" | "forbidden" | "not_enabled" | "rate_limited" | "unavailable"
    ///
    /// 语义(契约 §2.1 + E6 预警):
    /// - unauthorized:401(重放后仍 401)/ token 获取失败 → 登录态处理;
    /// - forbidden:403 无订阅(legacy 口径;R7 gateway 接管后无计费账号
    ///   会变 200 + 空数组,前端 predicate 已把两种形态并案);
    /// - not_enabled:404 chat 未启用 → 隐藏选择器;
    /// - rate_limited:429(带 retry_after_secs)→ 前端退避;
    /// - unavailable:网络 / 5xx / 解析失败 → 前端退避留陈旧缓存。
    pub status: String,
    pub models: Vec<ChatModelWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct ChatModelWire {
    pub id: String,
    pub display_name: String,
    pub provider: String,
    #[serde(rename = "default")]
    pub is_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

fn empty(status: &str) -> ChatModelsResponse {
    ChatModelsResponse {
        status: status.to_string(),
        models: vec![],
        retry_after_secs: None,
    }
}

fn models_client() -> Result<(reqwest::Client, u64), String> {
    // 应用级代理(2026-10-30):每次命令调用按当前代理运行态构造,
    // 代理设置变更无需重启生效;未启用代理时显式 Direct,运行态不可用
    // → Err(fail closed)。这是低频调用,不保留进程级 client 缓存。
    // 返回值同时带构造时的代理运行代次,供实际首次提交前复核。
    // 授权只覆盖第一次提交;关闭自动重定向与重试,避免重发绕过授权闸。
    kaya_core::net::proxy_reqwest::build_reqwest12_with_generation(
        kaya_core::net::proxy::ProxyScope::Models,
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never()),
    )
}

/// GET /chat/models:拉当前用户套餐可用的内置模型目录。
/// 认证 / base URL 与 POST /chat 完全同源(users_base + chat_access_token)。
#[tauri::command]
pub async fn chat_models_list<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    auth_state: tauri::State<'_, crate::auth_tauri::AuthState>,
) -> Result<ChatModelsResponse, String> {
    // 目录属于发起请求时的付费身份。入口捕获一次 principal,首次取票、
    // 401 强刷与重放都绑定它:换号、退出或失权后 with_current 会拒绝旧
    // 请求继续,不能拿新账号的 refresh token 轮换或重放。
    let principal = match ChatPrincipal::capture_paid(&auth_state, "chat").await {
        Ok(principal) => Arc::new(principal),
        Err(_) => {
            log_outcome("unauthorized", 0, Some("token_fetch_failed"), &[]).await;
            return Ok(empty("unauthorized"));
        }
    };
    // 目录目标地址也属于这一份身份快照:用捕获时的 region / staging 派生,
    // 不再独立读取运行时环境,避免地址与凭据来自两个时点。
    let base = crate::auth_region::users_base(principal.region, principal.staging);
    let authority: kaya_core::net::proxy::SendGate = {
        let app = app.clone();
        let principal = principal.clone();
        Arc::new(move |send| principal.with_current(&app.state(), send))
    };
    let token = match builtin_chat_token_for_principal(
        &app,
        principal.clone(),
        None,
        kaya_core::net::proxy::ProxyScope::Models,
        authority.clone(),
    )
    .await
    {
        Ok(t) => t,
        Err(_) => {
            log_outcome("unauthorized", 0, Some("token_fetch_failed"), &[]).await;
            return Ok(empty("unauthorized"));
        }
    };
    if !principal.with_current(&auth_state, &mut || {}) {
        log_outcome("unauthorized", 0, Some("token_fetch_failed"), &[]).await;
        return Ok(empty("unauthorized"));
    }
    // 代理运行态不可用 → 既有 unavailable 失败路径;固定文案,绝不回显
    // 本地配置 / 代理凭据细节。每次新请求(含401刷新后重放)重新读取当前代理设置。
    let (client, generation) = match models_client() {
        Ok(client) => client,
        Err(_) => {
            log_outcome("unavailable", 0, Some("proxy_unavailable"), &[]).await;
            return Ok(empty("unavailable"));
        }
    };
    let mut result =
        fetch_chat_models_with_authority(&client, base, &token, generation, &authority).await;
    // 401 → 强制 refresh(绕过 10min 缓存)重放一次(W5 同款,与
    // yunhou_chat stream_chat / usage_report_beats 同模式)。
    if matches!(result, Err(ChatModelsError::Unauthorized)) {
        match builtin_chat_token_for_principal(
            &app,
            principal.clone(),
            Some(token.clone()),
            kaya_core::net::proxy::ProxyScope::Models,
            authority.clone(),
        )
        .await
        {
            Ok(fresh) => {
                if !principal.with_current(&auth_state, &mut || {}) {
                    log_outcome("unauthorized", 0, Some("token_refresh_failed"), &[]).await;
                    return Ok(empty("unauthorized"));
                }
                let (client, generation) = match models_client() {
                    Ok(client) => client,
                    Err(_) => return Ok(empty("unavailable")),
                };
                result =
                    fetch_chat_models_with_authority(&client, base, &fresh, generation, &authority)
                        .await;
            }
            Err(_) => {
                log_outcome("unauthorized", 0, Some("token_refresh_failed"), &[]).await;
                return Ok(empty("unauthorized"));
            }
        }
    }

    // detail 只带固定错误分类:原始错误正文可含上游响应片段或凭据,绝不进日志。
    let (resp, detail): (ChatModelsResponse, Option<&'static str>) = match result {
        Ok(models) => (
            ChatModelsResponse {
                status: "ok".to_string(),
                retry_after_secs: None,
                models: models
                    .into_iter()
                    .map(|m| ChatModelWire {
                        id: m.id,
                        display_name: m.display_name,
                        provider: m.provider,
                        is_default: m.is_default,
                        supports_vision: m.supports_vision,
                        supports_reasoning: m.supports_reasoning,
                        context_window: m.context_window,
                        max_output_tokens: m.max_output_tokens,
                    })
                    .collect(),
            },
            None,
        ),
        Err(ChatModelsError::Unauthorized) => {
            (empty("unauthorized"), Some("unauthorized_after_refresh"))
        }
        Err(ChatModelsError::Forbidden) => (empty("forbidden"), None),
        Err(ChatModelsError::NotEnabled) => (empty("not_enabled"), None),
        Err(ChatModelsError::RateLimited(retry_after)) => (
            ChatModelsResponse {
                status: "rate_limited".to_string(),
                models: vec![],
                retry_after_secs: retry_after.map(|d| d.as_secs()),
            },
            None,
        ),
        Err(ChatModelsError::Network(e)) => {
            (empty("unavailable"), Some(network_error_category(&e)))
        }
        Err(ChatModelsError::AuthorizationRevoked) => {
            (empty("unauthorized"), Some("authorization_revoked"))
        }
    };
    Ok(finalize_chat_models_response(&principal, &auth_state, resp, detail).await)
}

/// 成功目录响应在最后一次异步等待之后、交回 IPC 之前还要核对原 principal。
/// `log_outcome` 会经 `spawn_blocking` 让出调度;等待期间换号、退出或失权时
/// 不能再把旧身份对应的目录作为成功响应返回。
async fn finalize_chat_models_response(
    principal: &ChatPrincipal,
    auth_state: &crate::auth_tauri::AuthState,
    resp: ChatModelsResponse,
    detail: Option<&'static str>,
) -> ChatModelsResponse {
    if resp.status == "ok" && !principal.with_current(auth_state, &mut || {}) {
        log_outcome("unauthorized", 0, Some("authorization_revoked"), &[]).await;
        return empty("unauthorized");
    }
    log_outcome(&resp.status, resp.models.len(), detail, &resp.models).await;
    if resp.status == "ok" && !principal.with_current(auth_state, &mut || {}) {
        return empty("unauthorized");
    }
    resp
}

/// 网络 / 5xx / 解析错误只留固定分类;原始 message 可能含上游响应片段,绝不进日志。
fn network_error_category(message: &str) -> &'static str {
    if message.starts_with("chat/models malformed body") {
        "malformed_body"
    } else if message.starts_with("chat/models HTTP ") {
        "http_status"
    } else if message.starts_with("chat/models envelope code=") {
        "envelope_code"
    } else if message.starts_with("chat/models request failed") {
        "request_failed"
    } else {
        "network_error"
    }
}

/// 目录日志只落结构化元数据:状态、数量与能力分布。模型 id / provider 等
/// 上游原始字符串不进 app_log(不能依赖前缀黑名单挡凭据)。
fn outcome_log_payload(
    status: &str,
    count: usize,
    detail: Option<&'static str>,
    models: &[ChatModelWire],
) -> serde_json::Value {
    serde_json::json!({
        "event": "chat_models_list",
        "status": status,
        "count": count,
        "detail": detail,
        "capabilities": {
            "vision_yes": models.iter().filter(|m| m.supports_vision == Some(true)).count(),
            "vision_no": models.iter().filter(|m| m.supports_vision == Some(false)).count(),
            "vision_unknown": models.iter().filter(|m| m.supports_vision.is_none()).count(),
            "reasoning_yes": models.iter().filter(|m| m.supports_reasoning == Some(true)).count(),
            "reasoning_no": models.iter().filter(|m| m.supports_reasoning == Some(false)).count(),
            "reasoning_unknown": models.iter().filter(|m| m.supports_reasoning.is_none()).count(),
            "context_window_known": models.iter().filter(|m| m.context_window.is_some()).count(),
            "max_output_tokens_known": models.iter().filter(|m| m.max_output_tokens.is_some()).count(),
            "default_count": models.iter().filter(|m| m.is_default).count(),
        },
    })
}

/// 每次调用落一条 app_log(tag "models";info = ok,warn = 其余)——
/// picker 隐藏的前端原因静默,这条日志是「目录拉到了什么」的唯一痕迹。
/// 写日志失败静默:日志不该影响命令结果(与 model_library 同款约定)。
async fn log_outcome(
    status: &str,
    count: usize,
    detail: Option<&'static str>,
    models: &[ChatModelWire],
) {
    let level = if status == "ok" { "info" } else { "warn" };
    let _ = kaya_core::app_log::io::append_line(
        "models",
        level,
        outcome_log_payload(status, count, detail, models),
    )
    .await;
    #[cfg(test)]
    AFTER_LOG_OUTCOME_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(test)]
thread_local! {
    static AFTER_LOG_OUTCOME_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(
        id: &str,
        provider: &str,
        default: bool,
        vision: Option<bool>,
        reasoning: Option<bool>,
    ) -> ChatModelWire {
        ChatModelWire {
            id: id.into(),
            display_name: id.into(),
            provider: provider.into(),
            is_default: default,
            supports_vision: vision,
            supports_reasoning: reasoning,
            context_window: None,
            max_output_tokens: None,
        }
    }

    /// 目录日志不序列化任何模型标识 / provider / 显示名:即使上游把各式
    /// 凭据前缀或嵌入式凭据塞进 id / provider,也不会落 app_log。
    #[test]
    fn outcome_log_payload_never_serializes_model_identifiers() {
        let models = vec![
            model(
                "vendor:sk-example-placeholder",
                "ghp_EXAMPLE_PLACEHOLDER",
                true,
                Some(true),
                Some(false),
            ),
            model(
                "token_EXAMPLE_PLACEHOLDER",
                "Bearer abcdef",
                false,
                None,
                None,
            ),
            model(
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSJ9.sig",
                "provider",
                false,
                Some(false),
                Some(true),
            ),
        ];
        let v = outcome_log_payload("ok", models.len(), None, &models);
        let text = serde_json::to_string(&v).unwrap();
        for needle in [
            "sk-Zwco", "ghp_", "token_", "eyJ", "vendor:", "Bearer", "provider",
        ] {
            assert!(
                !text.contains(needle),
                "log payload leaked {needle}: {text}"
            );
        }
        assert!(v.get("models").is_none());
        assert_eq!(v["count"], 3);
        assert_eq!(v["capabilities"]["vision_yes"], 1);
        assert_eq!(v["capabilities"]["vision_no"], 1);
        assert_eq!(v["capabilities"]["vision_unknown"], 1);
        assert_eq!(v["capabilities"]["reasoning_yes"], 1);
        assert_eq!(v["capabilities"]["reasoning_no"], 1);
        assert_eq!(v["capabilities"]["reasoning_unknown"], 1);
        assert_eq!(v["capabilities"]["default_count"], 1);
    }

    #[test]
    fn network_error_category_never_echoes_raw_error_text() {
        assert_eq!(
            network_error_category("chat/models malformed body: token=sk-live-abcdef"),
            "malformed_body"
        );
        assert_eq!(
            network_error_category("chat/models HTTP 500"),
            "http_status"
        );
        assert_eq!(
            network_error_category("chat/models envelope code=403"),
            "envelope_code"
        );
        assert_eq!(
            network_error_category("chat/models request failed: ghp_secret"),
            "request_failed"
        );
        assert_eq!(network_error_category("bearer eyJ-secret"), "network_error");
        assert_eq!(
            outcome_log_payload("unavailable", 0, Some("token_fetch_failed"), &[])["detail"],
            "token_fetch_failed"
        );
    }

    /// wire tripwire:前端消费 snake_case 字段;`default` 键名是服务端
    /// 契约(§2.1),序列化必须保留原名(Rust 侧叫 is_default)。
    #[test]
    fn response_serializes_server_field_names() {
        let resp = ChatModelsResponse {
            status: "ok".to_string(),
            models: vec![
                ChatModelWire {
                    id: "kimi-k2".into(),
                    display_name: "Kimi K2".into(),
                    provider: "moonshot".into(),
                    is_default: true,
                    supports_vision: None,
                    supports_reasoning: None,
                    context_window: None,
                    max_output_tokens: None,
                },
                ChatModelWire {
                    id: "gpt-4o".into(),
                    display_name: "GPT-4o".into(),
                    provider: "openai".into(),
                    is_default: false,
                    supports_vision: Some(true),
                    supports_reasoning: Some(false),
                    context_window: Some(128000),
                    max_output_tokens: Some(16384),
                },
            ],
            retry_after_secs: None,
        };
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["status"], "ok");
        assert_eq!(v["models"][0]["id"], "kimi-k2");
        assert_eq!(v["models"][0]["display_name"], "Kimi K2");
        assert_eq!(v["models"][0]["provider"], "moonshot");
        assert_eq!(v["models"][0]["default"], true);
        assert!(v["models"][0].get("supports_vision").is_none());
        assert_eq!(v["models"][1]["supports_vision"], true);
        assert_eq!(v["models"][1]["supports_reasoning"], false);
        assert_eq!(v["models"][1]["context_window"], 128000);
        assert_eq!(v["models"][1]["max_output_tokens"], 16384);
        // retry_after_secs 为 None 时整键省略(skip_serializing_if)。
        assert!(v.get("retry_after_secs").is_none(), "got: {v}");
    }

    #[test]
    fn error_statuses_serialize_with_empty_models() {
        for status in ["unauthorized", "forbidden", "not_enabled", "unavailable"] {
            let v = serde_json::to_value(empty(status)).unwrap();
            assert_eq!(v["status"], status);
            assert_eq!(v["models"], serde_json::json!([]));
        }
        let v = serde_json::to_value(ChatModelsResponse {
            status: "rate_limited".to_string(),
            models: vec![],
            retry_after_secs: Some(7),
        })
        .unwrap();
        assert_eq!(v["retry_after_secs"], 7);
    }

    fn paid_snapshot(user_id: &str) -> crate::auth_state::EntitlementSnapshot {
        crate::auth_state::EntitlementSnapshot {
            user_id: user_id.into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: crate::auth_state::Plan::Monthly,
            status: crate::auth_state::Status::Active,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(3)),
            verified_at: chrono::Utc::now(),
        }
    }

    /// SEC-01: 401 强刷排队拿锁期间换号，旧目录请求不得拿 B 的凭据轮换/重放。
    #[tokio::test(flavor = "current_thread")]
    async fn chat_models_replay_rejects_replacement_account_without_rotation() {
        let app = tauri::test::mock_app();
        app.manage(crate::auth_tauri::AuthState::new(false));
        let auth = app.state::<crate::auth_tauri::AuthState>();
        auth.replace_snapshot(Some(paid_snapshot("usr_a"))).await;
        let principal = Arc::new(ChatPrincipal::capture_paid(&auth, "chat").await.unwrap());
        let authority: kaya_core::net::proxy::SendGate = {
            let app = app.handle().clone();
            let principal = principal.clone();
            Arc::new(move |send| principal.with_current(&app.state(), send))
        };
        let lock = auth.op_lock.lock().await;
        let replay = builtin_chat_token_for_principal(
            &app.handle(),
            principal.clone(),
            Some("jwt-old".into()),
            kaya_core::net::proxy::ProxyScope::Models,
            authority,
        );
        tokio::pin!(replay);
        assert!(futures::poll!(&mut replay).is_pending());
        auth.replace_snapshot(Some(paid_snapshot("usr_b"))).await;
        *auth.chat_token_cache.lock() = Some((
            std::time::Instant::now(),
            "jwt-b".into(),
            crate::auth_region::Region::Cn,
            false,
        ));
        drop(lock);
        assert!(replay.await.is_err());
        assert_eq!(
            auth.chat_token_cache
                .lock()
                .as_ref()
                .map(|entry| entry.1.as_str()),
            Some("jwt-b")
        );
    }

    fn test_authority<R: tauri::Runtime>(
        app: &tauri::AppHandle<R>,
        principal: &Arc<ChatPrincipal>,
    ) -> kaya_core::net::proxy::SendGate {
        let app = app.clone();
        let principal = principal.clone();
        Arc::new(move |send| principal.with_current(&app.state(), send))
    }

    /// 取票成功、with_current 已通过之后才发生身份变化:第一次目录 GET 的
    /// 首次提交必须被发送闸拦下,不能把旧 JWT 交给 HTTP。
    #[tokio::test(flavor = "current_thread")]
    async fn chat_models_first_send_gate_rejects_identity_change_after_token() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0, "data": { "models": [] }
            })))
            .mount(&server)
            .await;
        let app = tauri::test::mock_app();
        app.manage(crate::auth_tauri::AuthState::new(false));
        let auth = app.state::<crate::auth_tauri::AuthState>();
        auth.replace_snapshot(Some(paid_snapshot("usr_a"))).await;
        *auth.chat_token_cache.lock() = Some((
            std::time::Instant::now(),
            "jwt-a".into(),
            crate::auth_region::Region::Cn,
            false,
        ));
        let principal = Arc::new(ChatPrincipal::capture_paid(&auth, "chat").await.unwrap());
        let authority = test_authority(&app.handle(), &principal);
        let token = builtin_chat_token_for_principal(
            &app.handle(),
            principal.clone(),
            None,
            kaya_core::net::proxy::ProxyScope::Models,
            authority.clone(),
        )
        .await
        .expect("cached token");
        assert_eq!(token, "jwt-a");
        auth.bump_account_epoch_for_test();
        let (client, generation) = models_client().expect("direct client");
        let err = fetch_chat_models_with_authority(
            &client,
            &server.uri(),
            &token,
            generation,
            &authority,
        )
        .await
        .expect_err("identity changed before first HTTP submit");
        assert_eq!(err, ChatModelsError::AuthorizationRevoked);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "gate must stop before the first HTTP submit"
        );
    }

    /// 401 重放走同一条发送闸:第一次 GET 正常收到 401 后身份变化,
    /// 第二次 GET 的首次提交必须被拦下,不能重放到上游。
    #[tokio::test(flavor = "current_thread")]
    async fn chat_models_replay_send_gate_rejects_identity_change_before_second_get() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let app = tauri::test::mock_app();
        app.manage(crate::auth_tauri::AuthState::new(false));
        let auth = app.state::<crate::auth_tauri::AuthState>();
        auth.replace_snapshot(Some(paid_snapshot("usr_a"))).await;
        let principal = Arc::new(ChatPrincipal::capture_paid(&auth, "chat").await.unwrap());
        let authority = test_authority(&app.handle(), &principal);
        let (client, generation) = models_client().expect("direct client");
        let first = fetch_chat_models_with_authority(
            &client,
            &server.uri(),
            "jwt-old",
            generation,
            &authority,
        )
        .await
        .expect_err("first GET is 401");
        assert_eq!(first, ChatModelsError::Unauthorized);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        auth.bump_account_epoch_for_test();
        let second = fetch_chat_models_with_authority(
            &client,
            &server.uri(),
            "jwt-fresh",
            generation,
            &authority,
        )
        .await
        .expect_err("identity changed before replay submit");
        assert_eq!(second, ChatModelsError::AuthorizationRevoked);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "revoked replay must not reach the upstream"
        );
    }

    /// 成功响应在最后一个 await（app_log 的 spawn_blocking）之后仍要复核身份:
    /// 日志等待期间换号/失权时不能把旧目录作为 status:ok 返回 IPC。
    #[tokio::test(flavor = "current_thread")]
    async fn chat_models_success_rechecks_identity_after_log_await() {
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let app = tauri::test::mock_app();
        app.manage(crate::auth_tauri::AuthState::new(false));
        let auth = app.state::<crate::auth_tauri::AuthState>();
        auth.replace_snapshot(Some(paid_snapshot("usr_a"))).await;
        let principal = Arc::new(ChatPrincipal::capture_paid(&auth, "chat").await.unwrap());
        let handle = app.handle().clone();
        AFTER_LOG_OUTCOME_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                handle
                    .state::<crate::auth_tauri::AuthState>()
                    .bump_account_epoch_for_test();
            }));
        });
        let resp = ChatModelsResponse {
            status: "ok".to_string(),
            models: vec![model("m", "p", true, None, None)],
            retry_after_secs: None,
        };
        let out = finalize_chat_models_response(&principal, &auth, resp, None).await;
        assert_eq!(out.status, "unauthorized");
        assert!(out.models.is_empty());
        // 该 hook 已被取走;确保本线程不残留。
        AFTER_LOG_OUTCOME_HOOK.with(|slot| assert!(slot.borrow().is_none()));
    }
}
