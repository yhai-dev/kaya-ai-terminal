//! 统一 LLM client 解析路径(Phase 3 Task 5):`provider_id` → 库解析
//! endpoint + 凭据 → 组装 [`LLMClient`]。
//!
//! 语义(已裁决,勿改 —— brief D1):
//!   - `provider_id = None` → **旧路径逐字不变**(内置走 yunhou;BYOK 走
//!     wire 的 api_key + base_url,空 base_url fail-closed);
//!   - `provider_id = Some(id)` → **完全忽略 wire 的 api_key 与 base_url**
//!     (防御纵深:伪造值不得影响解析目标):
//!     - a. 读库(不经 `STORE_LOCK`;锁内不刷新 token 是既定裁决);
//!       provider 不存在 → `model_provider_not_found:<id>`;
//!     - b. model 必须 ∈ provider.models 且 enabled → 否则
//!       `model_provider_chat_model_unavailable:<id>:<model>`;
//!     - c. endpoint = **chat → openai** 首个 enabled、base_url trim 非空
//!       且被该 model 的 protocols 覆盖的切片(**不含 anthropic** —— 本
//!       客户端说 OpenAI wire;与前端 `providerModelToProfile` /
//!       `remote_config.rs` 同口径);都不可用 →
//!       `model_provider_chat_no_endpoint:<id>`;
//!     - d. 凭据一律走 `resolve_bearer`(api_key 与 oauth 统一;api_key
//!       经 keychain 由 Rust 直读 —— **wire 不再携带 api_key**);
//!     - e. 客户端 = [`RefreshingLlmClient`] 包 `OpenAiCompatibleProvider`
//!       (仅 OAuth 401 → 强制刷新 + 重放一次;API Key 401 原样透传)。
//!
//! 隐私:token / api_key 只在 Rust 内存,绝不进日志、审计、IPC、debug
//! dump;错误全为固定哨兵(零上游 body 回显)。

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use futures::future::BoxFuture;

use kaya_core::gateway::consumer_capability::ConsumerSendPermit;
use kaya_core::llm::client::LlmError;
#[cfg(test)]
use kaya_core::llm::client::{ChatRequest, LLMClient};
#[cfg(test)]
use kaya_core::llm::openai_compatible::OpenAiCompatibleProvider;
use kaya_core::llm::provider::PreSendCheck;
#[cfg(test)]
use kaya_core::llm::provider::{wait_abort_true, PreSendHook};
use kaya_core::llm::types::StreamEvent;
use kaya_core::oauth::refreshing_client::ChatCredentialResolver;
#[cfg(test)]
use kaya_core::oauth::refreshing_client::PostResolveCheckFactory;
#[cfg(test)]
use kaya_core::oauth::refreshing_client::{
    CheckedInnerClientFactory, InnerClientFactory, RefreshingLlmClient,
};

use crate::auth_region::Region;
use crate::model_library::{
    clamp_sentinel_payload, model_protocol_covers, provider_auth_kind, ModelProvider, ProviderModel,
};
use crate::provider_auth::{self, BearerSeams, KeychainSeams, ResolveMode};

// ─── 固定错误哨兵(全部零 token / body 回显;provider / model id 经
// `clamp_sentinel_payload` 夹取后插值)──────────────────────────────

/// 库 provider 无「Chat 可用端点」(chat 与 openai 切片都不 enabled /
/// trim 后空,或目标模型不覆盖这两族)。与既有
/// `model_provider_no_endpoint:<protocol>`(agent 绑定校验用)刻意区分:
/// 那条的 payload 是协议名,本条的 payload 是 provider id。
pub(crate) const CHAT_NO_ENDPOINT: &str = "model_provider_chat_no_endpoint";
/// 目标模型不在 provider.models 里 / 被停用(两条路一个出口 —— 对用户
/// 而言都是「这个模型现在用不了」;id 已带在 payload 里可定位)。
pub(crate) const CHAT_MODEL_UNAVAILABLE: &str = "model_provider_chat_model_unavailable";

/// 解析出的 Chat 目标(端点 + 模型 + 归属 provider)。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ChatTarget {
    pub provider_id: String,
    pub model: String,
    pub base_url: String,
}

/// 「Chat 消费协议」的端点解析(chat → openai;不含 anthropic;停用 /
/// trim 空切片视同缺席)。候选切片还必须被目标模型的 protocols 覆盖,
/// 与前端 `providerModelToProfile` / `remote_config.rs` 同口径。
pub(crate) fn chat_base_url(provider: &ModelProvider, model: &ProviderModel) -> Option<String> {
    let chat = provider
        .chat
        .as_ref()
        .filter(|c| c.enabled && model_protocol_covers(model, "chat"))
        .map(|c| c.base_url.trim())
        .filter(|u| !u.is_empty());
    if let Some(url) = chat {
        return Some(url.to_string());
    }
    provider
        .openai
        .as_ref()
        .filter(|e| {
            e.enabled && e.wire.trim() != "responses" && model_protocol_covers(model, "openai")
        })
        .map(|e| e.base_url.trim())
        .filter(|u| !u.is_empty())
        .map(str::to_string)
}

/// 纯解析核心(零 I/O):provider 查找 + 模型可用性校验 + 协议感知端点选择。
pub(crate) fn resolve_chat_target(
    providers: &[ModelProvider],
    provider_id: &str,
    model: &str,
) -> Result<ChatTarget, String> {
    let provider = providers
        .iter()
        .find(|p| p.id == provider_id)
        .ok_or_else(|| {
            format!(
                "model_provider_not_found:{}",
                clamp_sentinel_payload(provider_id)
            )
        })?;
    // 2026-10-27(OpenAI ChatGPT 订阅):`openai-chatgpt` preset **不是**
    // kaya 内置 Chat 的合法目标 —— kaya 自身说 Chat Completions(rig),
    // ChatGPT backend 只说 Responses(且强制账号身份头)。故这类 provider
    // 一律按「无 Chat 可用端点」处理(零网络、零凭据读取)。
    if crate::model_library::provider_is_chatgpt_flavor(provider) {
        return Err(format!(
            "{}:{}",
            CHAT_NO_ENDPOINT,
            clamp_sentinel_payload(provider_id)
        ));
    }
    let model_id = model.trim();
    let selected_model = provider
        .models
        .iter()
        .find(|m| model_available(m, model_id))
        .ok_or_else(|| {
            format!(
                "{}:{}:{}",
                CHAT_MODEL_UNAVAILABLE,
                clamp_sentinel_payload(provider_id),
                clamp_sentinel_payload(model_id)
            )
        })?;
    let base_url = chat_base_url(provider, selected_model).ok_or_else(|| {
        format!(
            "{}:{}",
            CHAT_NO_ENDPOINT,
            clamp_sentinel_payload(provider_id)
        )
    })?;
    Ok(ChatTarget {
        provider_id: provider.id.clone(),
        model: model_id.to_string(),
        base_url,
    })
}

/// 模型可用 = id 精确匹配(trim 后)+ enabled。
fn model_available(model: &ProviderModel, model_id: &str) -> bool {
    model.enabled && model.id.trim() == model_id
}

// ─── 凭据解析面(refreshing client 的生产实现)────────────────────────

/// 库 provider 的凭据解析器:每次 resolve 走
/// [`provider_auth::resolve_bearer_with`](api_key 与 oauth 统一),
/// `force_refresh` 映射 `ResolveMode`。
///
/// 持构造期 provider 快照;API key 读取在同一库锁内核对快照仍有效。
/// 长活 IM 等辅助 client 每次 stream 重建解析,避免旧端点复用新 key。
pub(crate) struct ProviderChatResolver {
    providers: Vec<ModelProvider>,
    seams: Arc<dyn BearerSeams>,
    provider_id: String,
    /// review M-6:仅 oauth provider 的「重试后仍 401」才置 expired 标记;
    /// api_key 路由 401 只说明 key 失效,不能污染 OAuth 纯内存态。
    is_oauth: bool,
    /// 本地端点(Ollama / LM Studio / vLLM)的 api_key provider 免 key:
    /// `resolve_bearer` 的 `model_provider_no_api_key:<id>` 在这里按空
    /// bearer 处理,与前端凭据闸 / 模型发现的无 key 探测同口径。
    keyless_ok: bool,
    /// OAuth 刷新的代理出口作用域（默认 `Models`；网关哨兵诊断等传入 `Gateway`）。
    proxy_scope: kaya_core::net::proxy::ProxyScope,
}

impl ChatCredentialResolver for ProviderChatResolver {
    fn refreshable(&self) -> bool {
        self.is_oauth
    }

    fn resolve<'a>(&'a self, rejected: Option<&'a str>) -> BoxFuture<'a, Result<String, String>> {
        // 每跳都走完整解析(裁决 D2「正常跳 resolve(None)」;临期判定在
        // resolve_bearer 内,新鲜 token 的 keychain 读是 ms 级)。**不缓存
        // 上一跳的 bearer** —— 长活 client(IM)可能跨小时才首用,缓存值
        // 可能已过期(靠 401 重放兜底会白打一次上游)。
        let mode = match rejected {
            // 上游刚拒了这个 bearer:强制刷新一次并把它带进 resolver(锁内
            // 发现 current 已不是它就复用,迟到的 401 不再重复轮换)。
            Some(token) => ResolveMode::ForceAfter401 {
                rejected_token: Some(token.to_string()),
            },
            None => ResolveMode::Automatic,
        };
        let (providers, seams, provider_id, keyless_ok, is_oauth, proxy_scope) = (
            self.providers.clone(),
            self.seams.clone(),
            self.provider_id.clone(),
            self.keyless_ok,
            self.is_oauth,
            self.proxy_scope,
        );
        let operation = async move {
            // M6(review round-2):错误路径的 notes 也要落盘 —— 与
            // provider_auth::resolve_bearer 同款「先收 result、后 log、再
            // 传播」(此前 `.await?` 直接上抛,note 被丢)。
            let mut notes = Vec::new();
            let result = provider_auth::resolve_bearer_with(
                provider_auth::auth_runtime(),
                seams.as_ref(),
                &providers,
                &provider_id,
                proxy_scope,
                mode,
                &mut notes,
            )
            .await;
            provider_auth::log_notes_if_any(notes).await;
            match result {
                Ok(bearer) => Ok(bearer.token),
                // 本地端点无 key 是正常形态(空 bearer,与 legacy BYOK
                // 路径把空 api_key 交给 provider 的行为一致)。
                Err(error) if keyless_ok && error.starts_with("model_provider_no_api_key:") => {
                    Ok(String::new())
                }
                Err(error) => Err(error),
            }
        };
        Box::pin(async move {
            if is_oauth {
                // 已开始的刷新/提交事务独立持 refresh_guard 到存储落定。
                // 丢弃 JoinHandle 的等待不会取消事务;logout 仍须排在提交之后。
                provider_auth::run_credential_transaction(operation).await
            } else {
                operation.await
            }
        })
    }

    fn mark_rejected<'a>(&'a self, rejected_token: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // 重试后仍 401:仅 oauth 且 current 仍是第二跳 bearer 时置纯内存
            // expired 标记;并发写入的新凭据不得被迟到 401 遮蔽。
            if self.is_oauth {
                provider_auth::auth_runtime()
                    .mark_expired_if_current(&self.provider_id, rejected_token, || {})
                    .await;
            }
        })
    }
}

/// 按次解析出的 `(ChatTarget, is_oauth)` 构造每跳 `resolve` 后新鲜度末检工厂的构造器。
#[cfg(test)]
pub(crate) type PostResolveFactoryBuilder =
    Arc<dyn Fn(&ChatTarget, bool) -> PostResolveCheckFactory + Send + Sync + 'static>;

#[cfg(test)]
pub(crate) type PostResolveKeyStoreFactory =
    Arc<dyn Fn() -> Box<dyn crate::model_library::KeyStore + Send> + Send + Sync>;

#[cfg(test)]
pub(crate) type PostResolveOAuthLookup = Arc<
    dyn Fn(Region, bool, &str) -> Result<Option<kaya_core::oauth::OAuthTokenBundle>, String>
        + Send
        + Sync,
>;

fn capture_credential_ticket_for_library_store(
    store_path: &Path,
) -> crate::secret_tauri::CredentialVersionTicket {
    #[cfg(test)]
    {
        if let Some(parent) = store_path.parent() {
            return crate::secret_tauri::capture_credential_version_ticket_at(
                &parent.join("vault-locks"),
            );
        }
    }
    let _ = store_path;
    crate::secret_tauri::capture_credential_version_ticket()
}

/// 权威库、目标与版本票来自同一次阻塞读取。
pub(crate) async fn read_library_send_authority(
    store_path: PathBuf,
) -> Result<
    (
        Vec<ModelProvider>,
        crate::model_library::LibraryVersionTicket,
    ),
    String,
> {
    tokio::task::spawn_blocking(move || {
        let ticket = crate::model_library::capture_library_version_ticket_at(&store_path);
        let providers = crate::model_library::read_providers(&store_path)?;
        if !ticket.is_current() {
            return Err("model_provider_configuration_changed".into());
        }
        Ok((providers, ticket))
    })
    .await
    .map_err(|_| "model_library_read_failed".to_string())?
}

type LibrarySendCheckFactory = Arc<
    dyn Fn(
            String,
            Option<Vec<(String, String)>>,
        ) -> BoxFuture<'static, Result<ConsumerSendPermit, LlmError>>
        + Send
        + Sync,
>;

/// 构造库 provider 的每跳 `resolve` 后新鲜度末检工厂（#11）：
/// - 在 `resolver.resolve(...)` 完成（含 OAuth 主动刷新或 401 强制刷新与 Keychain 落盘）**之后**运行；
/// - 捕获当跳新鲜 `(LibraryVersionTicket, CredentialVersionTicket)`，并复核目标 provider、模型、
///   端点、认证类型与当前有效凭据仍与本次解析一致；若在 resolve 前或期间被删改/撤销，立即 fail-closed；
/// - 阻塞读取文件指纹，首次 poll 只使用准备好的控制锁与版本票。
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_library_send_check_factory(
    store_path: PathBuf,
    target: ChatTarget,
    is_oauth: bool,
    oauth_preset: Option<String>,
    region: Region,
    staging: bool,
    error_code: &'static str,
    on_invalidate: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)] key_store_factory: Option<PostResolveKeyStoreFactory>,
    #[cfg(test)] oauth_lookup: Option<PostResolveOAuthLookup>,
) -> LibrarySendCheckFactory {
    Arc::new(move |bearer, headers| {
        let store_path = store_path.clone();
        let target = target.clone();
        let oauth_preset = oauth_preset.clone();
        let provider_id = target.provider_id.clone();
        let on_invalidate = on_invalidate.clone();
        #[cfg(test)]
        let key_store_factory = key_store_factory.clone();
        #[cfg(test)]
        let oauth_lookup = oauth_lookup.clone();
        Box::pin(async move {
            let on_invalidate_err = on_invalidate.clone();
            let captured = tokio::task::spawn_blocking(
                move || -> Result<
                    (
                        crate::model_library::LibraryVersionTicket,
                        crate::secret_tauri::CredentialVersionTicket,
                    ),
                    String,
                > {
                    let library_ticket =
                        crate::model_library::capture_library_version_ticket_at(&store_path);
                    let credential_ticket = capture_credential_ticket_for_library_store(&store_path);
                    let providers = crate::model_library::read_providers(&store_path)
                        .map_err(|e| format!("model_library_read_failed: {e}"))?;
                    let current_target =
                        resolve_chat_target(&providers, &target.provider_id, &target.model)?;
                    if current_target != target {
                        return Err("library_target_changed".to_string());
                    }
                    let provider = providers
                        .iter()
                        .find(|p| p.id == target.provider_id)
                        .ok_or_else(|| "provider_not_found".to_string())?;
                    if headers.as_ref().is_some_and(|expected| {
                        crate::gateway_tauri::provider_extra_headers(provider) != *expected
                    }) {
                        return Err("library_provider_headers_changed".into());
                    }
                    let current_is_oauth = provider_auth_kind(provider) == "oauth";
                    if current_is_oauth != is_oauth {
                        return Err("provider_auth_kind_changed".to_string());
                    }
                    if is_oauth {
                        if oauth_preset.as_ref().is_some_and(|preset| provider.preset_id.as_ref() != Some(preset))
                            || !provider_auth::oauth_endpoints_allowlisted(provider)
                        {
                            return Err(provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED.to_string());
                        }
                        let runtime = provider_auth::auth_runtime();
                        if runtime.is_expired(&target.provider_id) {
                            return Err(provider_auth::OAUTH_EXPIRED.to_string());
                        }
                        // #11：每次均向权威 Keychain 读取 OAuth 凭据（绝不因本进程 `cached_bundle` 温热而短路），
                        // 确保跨进程 Keychain 删除/替换立即阻断发包；仅在明确命中本进程降级持久化锚点且
                        // Keychain 仍持原旧 token 时才接受对应内存新包。
                        #[cfg(test)]
                        let looked = match &oauth_lookup {
                            Some(f) => f(region, staging, &target.provider_id),
                            None => crate::secret_tauri::oauth_token_get_sync(
                                region,
                                staging,
                                &target.provider_id,
                            ),
                        };
                        #[cfg(not(test))]
                        let looked = crate::secret_tauri::oauth_token_get_sync(
                            region,
                            staging,
                            &target.provider_id,
                        );
                        let kc_bundle = looked?;
                        let Some(bundle) = runtime
                            .resolve_effective_bundle_with_keychain(&target.provider_id, kc_bundle)
                        else {
                            return Err(provider_auth::OAUTH_NOT_LOGGED_IN.to_string());
                        };
                        if bundle.access_token.trim() != bearer.trim() {
                            return Err("oauth_bearer_changed".to_string());
                        }
                    } else {
                        #[cfg(test)]
                        let keys = match &key_store_factory {
                            Some(f) => f(),
                            None => crate::model_library::keychain_store(region, staging),
                        };
                        #[cfg(not(test))]
                        let keys = crate::model_library::keychain_store(region, staging);
                        match keys.get_for_provider(provider)? {
                            Some(k) if !k.trim().is_empty() => {
                                if k.trim() != bearer.trim() {
                                    return Err("api_key_changed".to_string());
                                }
                            }
                            _ if bearer.trim().is_empty()
                                && kaya_core::llm::openai_compatible::is_local_base_url(
                                    &target.base_url,
                                ) => {}
                            _ => return Err("api_key_missing_or_revoked".to_string()),
                        }
                    }
                    if !library_ticket.is_current() || !credential_ticket.is_current() {
                        return Err("version_ticket_changed".to_string());
                    }
                    Ok((library_ticket, credential_ticket))
                },
            )
            .await;

            let Ok(Ok((library_ticket, credential_ticket))) = captured else {
                if let Some(ref inv) = on_invalidate_err {
                    inv();
                }
                return Err(LlmError::Api(error_code.into()));
            };
            let check: PreSendCheck = {
                let library = library_ticket.clone();
                let credential = credential_ticket.clone();
                let provider_id = provider_id.clone();
                Arc::new(move || {
                    if !library.is_version_current()
                        || !credential.is_current()
                        || (is_oauth && provider_auth::auth_runtime().is_expired(&provider_id))
                    {
                        if let Some(ref inv) = on_invalidate {
                            inv();
                        }
                        return Err(LlmError::Api(error_code.into()));
                    }
                    Ok(())
                })
            };
            let with_current = Arc::new(move |send: &mut dyn FnMut()| {
                with_current_library_credentials(&library_ticket, &credential_ticket, || {
                    if is_oauth {
                        provider_auth::auth_runtime()
                            .with_unexpired(&provider_id, send)
                            .is_some()
                    } else {
                        send();
                        true
                    }
                })
                .unwrap_or(false)
            });
            Ok(ConsumerSendPermit {
                check,
                with_current,
            })
        })
    })
}

/// 实际交付时只试取已打开的控制锁，锁序固定为模型库 → 凭据。
pub(crate) fn with_current_library_credentials<T>(
    library: &crate::model_library::LibraryVersionTicket,
    credential: &crate::secret_tauri::CredentialVersionTicket,
    step: impl FnOnce() -> T,
) -> Option<T> {
    library
        .try_with_current(|| credential.try_with_current(step))
        .flatten()
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn build_library_post_resolve_check_factory(
    store_path: PathBuf,
    target: ChatTarget,
    is_oauth: bool,
    oauth_preset: Option<String>,
    region: Region,
    staging: bool,
    error_code: &'static str,
    on_invalidate: Option<Arc<dyn Fn() + Send + Sync>>,
    key_store_factory: Option<PostResolveKeyStoreFactory>,
    oauth_lookup: Option<PostResolveOAuthLookup>,
) -> PostResolveCheckFactory {
    let prepare = build_library_send_check_factory(
        store_path,
        target,
        is_oauth,
        oauth_preset,
        region,
        staging,
        error_code,
        on_invalidate,
        key_store_factory,
        oauth_lookup,
    );
    Arc::new(move |bearer| {
        let permit = prepare(bearer, None);
        Box::pin(async move { permit.await.map(|permit| permit.check) })
    })
}

/// 组装库 provider 的 client(唯一构造形态):inner =
/// `OpenAiCompatibleProvider::new_for_conversation(bearer, base_url, model,
/// conversation_id)`(OpenCode 的 session 头按 conversation 跨回合稳定;
/// `None` / 空 id 回退随机 session)。测试用 `factory_override` 记录实际 bearer。
#[cfg(test)]
pub(crate) fn build_provider_client(
    target: &ChatTarget,
    resolver: Arc<dyn ChatCredentialResolver>,
    factory_override: Option<InnerClientFactory>,
    conversation_id: Option<&str>,
) -> Arc<dyn LLMClient> {
    build_provider_client_with_pre_send_check(
        target,
        resolver,
        factory_override,
        conversation_id,
        None,
    )
}

/// 带可选发包前末检的 client 组装入口（测试兼容壳）。
#[cfg(test)]
pub(crate) fn build_provider_client_with_pre_send_check(
    target: &ChatTarget,
    resolver: Arc<dyn ChatCredentialResolver>,
    factory_override: Option<InnerClientFactory>,
    conversation_id: Option<&str>,
    pre_send_check: Option<PreSendCheck>,
) -> Arc<dyn LLMClient> {
    build_provider_client_with_checks(
        target,
        resolver,
        factory_override,
        conversation_id,
        pre_send_check,
        None,
        None,
    )
}

/// 带会话/SPA 级 `pre_send_check` 与每跳 `post_resolve_check_factory` 的 client 组装入口：
/// 通过 `RefreshingLlmClient::new_with_checked_factory` 把每跳组合后的 `hop_check` 下传至内层
/// `OpenAiCompatibleProvider`。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_provider_client_with_checks(
    target: &ChatTarget,
    resolver: Arc<dyn ChatCredentialResolver>,
    factory_override: Option<InnerClientFactory>,
    conversation_id: Option<&str>,
    pre_send_check: Option<PreSendCheck>,
    post_resolve_check_factory: Option<PostResolveCheckFactory>,
    #[cfg(test)] pre_send_hook: Option<PreSendHook>,
) -> Arc<dyn LLMClient> {
    let factory: CheckedInnerClientFactory = match factory_override {
        Some(factory) => Arc::new(move |bearer, _hop_check| factory(bearer)),
        None => {
            let (base_url, model, conversation_id) = (
                target.base_url.clone(),
                target.model.clone(),
                conversation_id.unwrap_or("").to_string(),
            );
            #[cfg(test)]
            let hook_for_inner = pre_send_hook;
            Arc::new(move |bearer, hop_check| {
                let provider = OpenAiCompatibleProvider::new_for_conversation(
                    bearer,
                    base_url.clone(),
                    model.clone(),
                    &conversation_id,
                )
                .with_pre_send_check(hop_check);
                #[cfg(test)]
                let provider = provider.with_pre_send_hook(hook_for_inner.clone());
                Arc::new(provider)
            })
        }
    };
    Arc::new(
        RefreshingLlmClient::new_with_checked_factory(factory, resolver)
            .with_pre_send_check(pre_send_check)
            .with_post_resolve_check_factory(post_resolve_check_factory),
    )
}

// ─── 统一入口(唯一解析路径)──────────────────────────────────────────

/// provider 路由的解析结果:目标(端点 / 模型)+ 组装好的 client。
///
/// `target` 供调用方做 trace / debug capture 展示(库端点比 wire 的
/// 空 base_url 更有排障价值);client 是唯一消费实体。
#[cfg(test)]
pub(crate) struct ResolvedProviderChat {
    pub target: ChatTarget,
    pub client: Arc<dyn LLMClient>,
}

/// 手写 Debug(同 `ResolvedBearer` 的 redaction 先例):client 只标存在性
/// —— `dyn LLMClient` 无 Debug,且错误路径的 `expect_err` 会打印整结构,
/// 不该把内部句柄暴露进 panic 文本。
#[cfg(test)]
impl std::fmt::Debug for ResolvedProviderChat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedProviderChat")
            .field("target", &self.target)
            .field("client", &"<client>")
            .finish()
    }
}

/// 复用选择 Chat 端点时的同一份库快照，按可信业务作用域检查凭据。
pub(crate) async fn validate_provider_chat_target_for_scope(
    providers: &[ModelProvider],
    target: &ChatTarget,
    region: Region,
    staging: bool,
    scope: kaya_core::net::proxy::ProxyScope,
    authority: provider_auth::OAuthRefreshAuthority,
) -> Result<(), String> {
    provider_chat_credentials(
        providers,
        target,
        KeychainSeams {
            region,
            staging,
            provider_id: target.provider_id.clone(),
            refresh_authority: Some(authority),
        },
        scope,
    )
    .resolve(None)
    .await
    .map(|_| ())
}

fn provider_chat_credentials<S: BearerSeams + 'static>(
    providers: &[ModelProvider],
    target: &ChatTarget,
    seams: S,
    proxy_scope: kaya_core::net::proxy::ProxyScope,
) -> ProviderChatResolver {
    let is_oauth = providers
        .iter()
        .find(|provider| provider.id == target.provider_id)
        .is_some_and(|provider| provider_auth_kind(provider) == "oauth");
    // Ollama 等本地端点按现有可用性规则允许空 bearer。
    let keyless_ok =
        !is_oauth && kaya_core::llm::openai_compatible::is_local_base_url(&target.base_url);
    ProviderChatResolver {
        providers: providers.to_vec(),
        seams: Arc::new(seams),
        provider_id: target.provider_id.clone(),
        is_oauth,
        keyless_ok,
        proxy_scope,
    }
}

pub(crate) type ProviderStream =
    Pin<Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>>;

pub(crate) fn aborted_stream() -> ProviderStream {
    kaya_core::llm::provider::aborted_stream()
}

#[cfg(test)]
type CurrentProviderResolver = Arc<
    dyn Fn(String, Option<PreSendCheck>) -> BoxFuture<'static, Result<Arc<dyn LLMClient>, String>>
        + Send
        + Sync,
>;

/// IM / remote 等长活调用方每回合重读模型库;同一实例的 OpenCode 会话指纹保持稳定。
#[cfg(test)]
pub(crate) struct CurrentProviderClient {
    session_id: String,
    resolve: CurrentProviderResolver,
    pre_send_check: Option<PreSendCheck>,
}

#[cfg(test)]
impl CurrentProviderClient {
    /// 注入发包前同步末检闭包，并在每次解析时向下透传给解析得到的内层 client。
    pub fn with_pre_send_check(mut self, check: Option<PreSendCheck>) -> Self {
        self.pre_send_check = check;
        self
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl LLMClient for CurrentProviderClient {
    async fn stream_chat(
        &self,
        request: ChatRequest,
        abort: tokio::sync::watch::Receiver<bool>,
    ) -> Result<ProviderStream, LlmError> {
        if *abort.borrow() {
            return Ok(aborted_stream());
        }
        if let Some(check) = &self.pre_send_check {
            check()?;
        }
        // 解析阶段（读库 / keychain / OAuth 刷新）实时响应 abort；
        // OAuth 刷新本体已由 ProviderChatResolver 放入独立 spawn 事务，丢弃等待不破坏轮换持久性。
        let mut abort_watch = abort.clone();
        let client = tokio::select! {
            biased;
            _ = wait_abort_true(&mut abort_watch) => {
                return Ok(aborted_stream());
            }
            res = (self.resolve)(self.session_id.clone(), self.pre_send_check.clone()) => {
                res.map_err(LlmError::Api)?
            }
        };
        if *abort.borrow() {
            return Ok(aborted_stream());
        }
        if let Some(check) = &self.pre_send_check {
            check()?;
        }
        let mut abort_watch = abort.clone();
        tokio::select! {
            biased;
            _ = wait_abort_true(&mut abort_watch) => {
                Ok(aborted_stream())
            }
            res = client.stream_chat(request, abort) => res,
        }
    }
}

/// 测试使用可注入的模型库与凭据存储，复用实际凭据解析逻辑。
/// `providers` 由调用方读库传入(核心零文件 I/O),`seams` 由调用方注入
/// (测试用 fake 断言「实际请求用了哪个 bearer」,不碰 keychain)。seam
/// 按值传入后由 resolver 持有(跨 await 复用同一实例)。
#[cfg(test)]
pub(crate) async fn resolve_provider_chat_with<S: BearerSeams + 'static>(
    providers: &[ModelProvider],
    provider_id: &str,
    model: &str,
    seams: S,
    factory_override: Option<InnerClientFactory>,
    conversation_id: Option<&str>,
) -> Result<ResolvedProviderChat, String> {
    resolve_provider_chat_for_scope_with(
        providers,
        provider_id,
        model,
        seams,
        factory_override,
        conversation_id,
        kaya_core::net::proxy::ProxyScope::Models,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn resolve_provider_chat_for_scope_with<S: BearerSeams + 'static>(
    providers: &[ModelProvider],
    provider_id: &str,
    model: &str,
    seams: S,
    factory_override: Option<InnerClientFactory>,
    conversation_id: Option<&str>,
    proxy_scope: kaya_core::net::proxy::ProxyScope,
) -> Result<ResolvedProviderChat, String> {
    resolve_provider_chat_with_options(
        providers,
        provider_id,
        model,
        seams,
        factory_override,
        conversation_id,
        proxy_scope,
        None,
        None,
        #[cfg(test)]
        None,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn resolve_provider_chat_with_options<S: BearerSeams + 'static>(
    providers: &[ModelProvider],
    provider_id: &str,
    model: &str,
    seams: S,
    factory_override: Option<InnerClientFactory>,
    conversation_id: Option<&str>,
    proxy_scope: kaya_core::net::proxy::ProxyScope,
    pre_send_check: Option<PreSendCheck>,
    post_resolve_builder: Option<PostResolveFactoryBuilder>,
    #[cfg(test)] pre_send_hook: Option<PreSendHook>,
) -> Result<ResolvedProviderChat, String> {
    let target = resolve_chat_target(providers, provider_id, model)?;
    let resolver = Arc::new(provider_chat_credentials(
        providers,
        &target,
        seams,
        proxy_scope,
    ));
    resolver.resolve(None).await?;
    let post_resolve_check_factory = post_resolve_builder
        .as_ref()
        .map(|builder| builder(&target, resolver.is_oauth));
    Ok(ResolvedProviderChat {
        target: target.clone(),
        client: build_provider_client_with_checks(
            &target,
            resolver,
            factory_override,
            conversation_id,
            pre_send_check,
            post_resolve_check_factory,
            #[cfg(test)]
            pre_send_hook,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::sync::Mutex;

    use futures::StreamExt;

    use kaya_core::llm::client::{ChatRequest, LlmError};
    use kaya_core::llm::types::{FinishReason, StreamEvent};
    use kaya_core::oauth::{DeviceMeta, OAuthTokenBundle};

    use crate::model_library::{ChatEndpointV2, ProviderEndpointV2};
    use crate::secret_tauri::{
        oauth_token_get_with, oauth_token_set_with, OAuthKeychain, OAuthStorageMode,
    };

    const PROVIDER: &str = "p_00000001";
    const MODEL: &str = "kimi-for-coding";
    const NOW: i64 = 1_800_000_000;

    #[tokio::test]
    async fn long_lived_client_resolves_current_destination_each_stream_with_stable_session() {
        struct RecordInner {
            pair: (String, String),
            sent: Arc<Mutex<Vec<(String, String)>>>,
        }
        #[async_trait::async_trait]
        impl LLMClient for RecordInner {
            async fn stream_chat(
                &self,
                _request: ChatRequest,
                _abort: tokio::sync::watch::Receiver<bool>,
            ) -> Result<
                std::pin::Pin<
                    Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>,
                >,
                LlmError,
            > {
                self.sent.lock().unwrap().push(self.pair.clone());
                Ok(Box::pin(futures::stream::empty()))
            }
        }
        let current = Arc::new(Mutex::new((
            "https://a.example/v1".to_string(),
            "key-a".to_string(),
        )));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sessions = Arc::new(Mutex::new(Vec::new()));
        let resolve: CurrentProviderResolver = {
            let (current, sent, sessions) = (current.clone(), sent.clone(), sessions.clone());
            Arc::new(move |session, _pre_send_check| {
                let pair = current.lock().unwrap().clone();
                sessions.lock().unwrap().push(session);
                let inner: Arc<dyn LLMClient> = Arc::new(RecordInner {
                    pair,
                    sent: sent.clone(),
                });
                Box::pin(async move { Ok(inner) })
            })
        };
        let client = CurrentProviderClient {
            session_id: "stable-session".into(),
            resolve,
            pre_send_check: None,
        };
        let request = || ChatRequest {
            model: MODEL.into(),
            messages: vec![],
            tools: vec![],
            reasoning_model: None,
            thinking_enabled: false,
        };
        let (_tx, rx) = tokio::sync::watch::channel(false);
        client
            .stream_chat(request(), rx.clone())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        *current.lock().unwrap() = ("https://b.example/v1".into(), "key-b".into());
        client
            .stream_chat(request(), rx)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            *sent.lock().unwrap(),
            vec![
                ("https://a.example/v1".into(), "key-a".into()),
                ("https://b.example/v1".into(), "key-b".into())
            ]
        );
        assert_eq!(
            *sessions.lock().unwrap(),
            vec!["stable-session", "stable-session"]
        );
    }

    #[derive(Default)]
    struct MemKeychain {
        map: Mutex<HashMap<String, String>>,
    }

    impl OAuthKeychain for MemKeychain {
        fn get(&self, account: &str) -> Result<Option<String>, String> {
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
            Ok(())
        }

        fn delete(&self, account: &str) -> Result<(), String> {
            self.map
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(account);
            Ok(())
        }
    }

    /// 可编程 seam:api_key 内存表 + oauth token 包走真实 `_with` 编排
    /// (内存 keychain)。`Clone` = 共享同一份内存态(Arc 语义)。
    #[derive(Clone)]
    struct FakeSeams {
        kc: Arc<MemKeychain>,
        api_keys: Arc<Mutex<HashMap<String, String>>>,
        /// refresh 调用次数(断言「未临期不刷 / api_key 路径零网络」)。
        refresh_calls: Arc<std::sync::atomic::AtomicUsize>,
        /// refresh 返回的错误(默认「不该被调用」哨兵;M6 用例注入
        /// `OAUTH_REFRESH_REJECTED` 触发 note)。
        refresh_error: Arc<Mutex<Option<String>>>,
        /// 成功刷新时返回的下一包(竞态用例需要真实 resolver 完成 A→B)。
        refresh_bundle: Arc<Mutex<Option<OAuthTokenBundle>>>,
    }

    impl FakeSeams {
        fn new() -> Self {
            Self {
                kc: Arc::new(MemKeychain::default()),
                api_keys: Arc::new(Mutex::new(HashMap::new())),
                refresh_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                refresh_error: Arc::new(Mutex::new(None)),
                refresh_bundle: Arc::new(Mutex::new(None)),
            }
        }

        fn set_refresh_error(&self, error: Option<&str>) {
            *self.refresh_error.lock().unwrap_or_else(|p| p.into_inner()) =
                error.map(str::to_string);
        }

        fn set_refresh_bundle(&self, bundle: OAuthTokenBundle) {
            *self
                .refresh_bundle
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(bundle);
        }

        fn set_api_key(&self, provider_id: &str, key: &str) {
            self.api_keys
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(provider_id.to_string(), key.to_string());
        }

        fn seed_bundle(&self, provider_id: &str, bundle: &OAuthTokenBundle) {
            oauth_token_set_with(
                self.kc.as_ref(),
                provider_id,
                OAuthStorageMode::Single,
                bundle,
            )
            .expect("seed bundle");
        }
    }

    impl BearerSeams for FakeSeams {
        fn now_epoch_secs(&self) -> i64 {
            NOW
        }

        fn oauth_get<'a>(
            &'a self,
            provider_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<OAuthTokenBundle>, String>> {
            Box::pin(async move {
                oauth_token_get_with(self.kc.as_ref(), provider_id, OAuthStorageMode::Single)
            })
        }

        fn oauth_set<'a>(
            &'a self,
            provider_id: &'a str,
            bundle: &'a OAuthTokenBundle,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                oauth_token_set_with(
                    self.kc.as_ref(),
                    provider_id,
                    OAuthStorageMode::Single,
                    bundle,
                )
            })
        }

        fn api_key_get<'a>(
            &'a self,
            provider_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<String>, String>> {
            let key = self
                .api_keys
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(provider_id)
                .cloned();
            Box::pin(async move { Ok(key) })
        }

        fn refresh<'a>(
            &'a self,
            _proxy_scope: kaya_core::net::proxy::ProxyScope,
            _preset_id: &'a str,
            _meta: &'a DeviceMeta,
            _previous: &'a OAuthTokenBundle,
        ) -> BoxFuture<'a, Result<OAuthTokenBundle, String>> {
            self.refresh_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let error = self
                .refresh_error
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
                .unwrap_or_else(|| "unexpected refresh".to_string());
            let bundle = self
                .refresh_bundle
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            Box::pin(async move {
                if let Some(bundle) = bundle {
                    Ok(bundle)
                } else {
                    Err(error)
                }
            })
        }
    }

    fn provider(auth_kind: Option<&str>) -> ModelProvider {
        ModelProvider {
            id: PROVIDER.to_string(),
            name: "Kimi Coding".to_string(),
            // oauth 必须带目录 preset(端点白名单门按 preset 取目录端点集;
            // 见 provider_auth::oauth_endpoints_allowlisted)。
            preset_id: (auth_kind == Some("oauth")).then(|| "kimi-code-plan-cn".to_string()),
            chat: None,
            anthropic: None,
            openai: Some(ProviderEndpointV2 {
                base_url: "https://api.kimi.com/coding/v1".to_string(),
                wire: "chat".to_string(),
                enabled: true,
            }),
            auth_kind: auth_kind.map(str::to_string),
            legacy_entry_id: None,
            models: vec![ProviderModel {
                id: MODEL.to_string(),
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

    fn chat_ep(base_url: &str, enabled: bool) -> ChatEndpointV2 {
        ChatEndpointV2 {
            base_url: base_url.to_string(),
            reasoning_model: None,
            thinking: "auto".to_string(),
            max_context_messages: None,
            enabled,
        }
    }

    fn openai_ep(base_url: &str, enabled: bool) -> ProviderEndpointV2 {
        ProviderEndpointV2 {
            base_url: base_url.to_string(),
            wire: "chat".to_string(),
            enabled,
        }
    }

    /// 最小 inner client(吐一个 Finish 收场);bearer 由 factory 记录,
    /// 本结构不持有它(避免凭据在测试替身里多留一份)。
    struct RecordingClient;

    #[async_trait::async_trait]
    impl LLMClient for RecordingClient {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            _abort: tokio::sync::watch::Receiver<bool>,
        ) -> Result<
            std::pin::Pin<Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>>,
            LlmError,
        > {
            Ok(Box::pin(futures::stream::iter(vec![Ok(
                StreamEvent::Finish {
                    message_id: "m_1".to_string(),
                    finish_reason: FinishReason::Stop,
                    usage: None,
                },
            )])))
        }
    }

    /// 记录 factory:记下每次构造收到的 bearer,返回 RecordingClient。
    fn recording_factory(seen: Arc<Mutex<Vec<String>>>) -> InnerClientFactory {
        Arc::new(move |bearer| {
            seen.lock().unwrap().push(bearer);
            Arc::new(RecordingClient) as Arc<dyn LLMClient>
        })
    }

    /// 驱动一次 stream_chat(收集全部 item)。
    async fn drive(client: &Arc<dyn LLMClient>) -> Vec<Result<StreamEvent, LlmError>> {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let request = ChatRequest {
            model: MODEL.to_string(),
            messages: vec![],
            tools: vec![],
            reasoning_model: None,
            thinking_enabled: false,
        };
        let stream = client
            .stream_chat(request, rx)
            .await
            .expect("stream 必须打开");
        stream.collect().await
    }

    /// 等 pump 任务落定(与 refreshing_client 测试同款:消费端 collect
    /// 返回只代表 channel 关闭,任务尾部副作用可能还差一次调度)。
    async fn wait_until(label: &str, mut predicate: impl FnMut() -> bool) {
        for _ in 0..100 {
            if predicate() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("pump 任务未在迭代上限内落定: {label}");
    }

    /// 测试薄壳，仅取解析后的 client。
    async fn resolve_client_with<S: BearerSeams + 'static>(
        providers: &[ModelProvider],
        provider_id: &str,
        model: &str,
        seams: S,
        factory_override: Option<InnerClientFactory>,
    ) -> Result<Arc<dyn LLMClient>, String> {
        Ok(
            resolve_provider_chat_with(
                providers,
                provider_id,
                model,
                seams,
                factory_override,
                None,
            )
            .await?
            .client,
        )
    }

    /// 解析并驱动一次,返回(inner 收到的 bearer 序列, 事件序列)。
    async fn resolve_and_drive(
        providers: &[ModelProvider],
        seams: &FakeSeams,
    ) -> (Vec<String>, Vec<Result<StreamEvent, LlmError>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let client = resolve_client_with(
            providers,
            PROVIDER,
            MODEL,
            seams.clone(),
            Some(recording_factory(seen.clone())),
        )
        .await
        .expect("解析必须成功");
        let items = drive(&client).await;
        // 消费端 collect 返回只代表 channel 关闭:factory 的调用可能还差
        // 一次调度(与 refreshing_client 测试同款落定等待)。
        wait_until("factory 落定", || !seen.lock().unwrap().is_empty()).await;
        let bearers = seen.lock().unwrap().clone();
        (bearers, items)
    }

    // ─── Step 1/3:解析矩阵 ────────────────────────────────────────────

    /// provider 不存在 → `model_provider_not_found:<id>`(零网络)。
    #[test]
    fn missing_provider_is_not_found_sentinel() {
        let err = resolve_chat_target(&[], PROVIDER, MODEL).unwrap_err();
        assert_eq!(err, format!("model_provider_not_found:{PROVIDER}"));
    }

    /// 端点选择矩阵:chat 优先;chat 缺失 / 停用 / trim 空 → openai;
    /// **anthropic 永不入选**(本客户端说 OpenAI wire)。
    #[test]
    fn endpoint_selection_matrix() {
        // chat 存在 → chat 胜。
        let mut p = provider(None);
        p.chat = Some(chat_ep("https://chat.example/v1", true));
        p.openai = Some(openai_ep("https://openai.example/v1", true));
        assert_eq!(
            resolve_chat_target(&[p], PROVIDER, MODEL).unwrap().base_url,
            "https://chat.example/v1"
        );

        // chat 缺失 → openai。
        let mut p = provider(None);
        p.openai = Some(openai_ep("https://openai.example/v1", true));
        assert_eq!(
            resolve_chat_target(&[p], PROVIDER, MODEL).unwrap().base_url,
            "https://openai.example/v1"
        );

        // chat 停用 → openai。
        let mut p = provider(None);
        p.chat = Some(chat_ep("https://chat.example/v1", false));
        p.openai = Some(openai_ep("https://openai.example/v1", true));
        assert_eq!(
            resolve_chat_target(&[p], PROVIDER, MODEL).unwrap().base_url,
            "https://openai.example/v1"
        );

        // chat trim 后空 → openai。
        let mut p = provider(None);
        p.chat = Some(chat_ep("   ", true));
        p.openai = Some(openai_ep("https://openai.example/v1", true));
        assert_eq!(
            resolve_chat_target(&[p], PROVIDER, MODEL).unwrap().base_url,
            "https://openai.example/v1"
        );

        // 只有 anthropic(启用)→ 不入选。
        let mut p = provider(None);
        p.openai = None;
        p.anthropic = Some(openai_ep("https://anthropic.example/v1", true));
        let err = resolve_chat_target(&[p], PROVIDER, MODEL).unwrap_err();
        assert_eq!(err, format!("{CHAT_NO_ENDPOINT}:{PROVIDER}"));

        // chat + openai 都停用 → 不可用。
        let mut p = provider(None);
        p.chat = Some(chat_ep("https://chat.example/v1", false));
        p.openai = Some(openai_ep("https://openai.example/v1", false));
        let err = resolve_chat_target(&[p], PROVIDER, MODEL).unwrap_err();
        assert_eq!(err, format!("{CHAT_NO_ENDPOINT}:{PROVIDER}"));

        // 端点 base_url 原样 trim(库值是事实,不做 /v1 归一)。
        let mut p = provider(None);
        p.openai = Some(openai_ep("  https://openai.example/v1  ", true));
        assert_eq!(
            resolve_chat_target(&[p], PROVIDER, MODEL).unwrap().base_url,
            "https://openai.example/v1"
        );
    }

    /// 双端点 provider 中,openai-only 模型必须绕过 enabled chat 切片,
    /// 与前端 profile / remote_config 的协议口径一致。
    #[test]
    fn openai_only_model_skips_enabled_chat_endpoint() {
        let mut p = provider(None);
        p.chat = Some(chat_ep("https://chat.example/v1", true));
        p.openai = Some(openai_ep("https://openai.example/v1", true));
        p.models[0].protocols = vec!["openai".to_string()];
        assert_eq!(
            resolve_chat_target(&[p], PROVIDER, MODEL).unwrap().base_url,
            "https://openai.example/v1"
        );
    }

    /// anthropic-only 模型不能因 chat / openai 切片存在而被误发成
    /// OpenAI wire;模型在清单且启用也不代表它覆盖 Chat 消费协议。
    #[test]
    fn anthropic_only_model_has_no_chat_target() {
        let mut p = provider(None);
        p.chat = Some(chat_ep("https://chat.example/v1", true));
        p.openai = Some(openai_ep("https://openai.example/v1", true));
        p.anthropic = Some(openai_ep("https://anthropic.example", true));
        p.models[0].protocols = vec!["anthropic".to_string()];
        let err = resolve_chat_target(&[p], PROVIDER, MODEL).unwrap_err();
        assert_eq!(err, format!("{CHAT_NO_ENDPOINT}:{PROVIDER}"));
    }

    /// 2026-10-27(OpenAI ChatGPT 订阅):`openai-chatgpt` preset **不是**
    /// kaya 内置 Chat 的合法目标 —— kaya 自身说 Chat Completions(rig),
    /// ChatGPT backend 只说 Responses(且强制账号身份头)。故解析直接回
    /// `model_provider_chat_no_endpoint:<id>`(零网络、零凭据读取)。
    #[test]
    fn chatgpt_preset_is_not_an_internal_chat_target() {
        let mut p = provider(None);
        p.preset_id = Some("openai-chatgpt".to_string());
        p.chat = Some(chat_ep("https://chatgpt.com/backend-api/codex", true));
        p.openai = Some(openai_ep("https://chatgpt.com/backend-api/codex", true));
        let err = resolve_chat_target(&[p], PROVIDER, MODEL).unwrap_err();
        assert_eq!(
            err,
            format!("{CHAT_NO_ENDPOINT}:{PROVIDER}"),
            "ChatGPT preset 绝不能作为 kaya 内置 Chat profile"
        );
    }

    /// 2026-10-27:其他 Responses-only / OpenAI provider **不受影响**
    /// (判据只认 ChatGPT preset 的显式上游形态)。
    #[test]
    fn other_responses_only_providers_keep_chat_target() {
        let mut p = provider(None);
        p.preset_id = Some("openai".to_string());
        p.openai = Some(openai_ep("https://api.openai.com/v1", true));
        p.models[0].protocols = vec!["openai".to_string()];
        assert_eq!(
            resolve_chat_target(&[p], PROVIDER, MODEL).unwrap().base_url,
            "https://api.openai.com/v1"
        );
    }

    /// 模型校验:不在清单 / 被停用 → 同一出口哨兵(id + model 都带)。
    #[test]
    fn model_must_exist_and_be_enabled() {
        // 不在清单。
        let p = provider(None);
        let err = resolve_chat_target(&[p], PROVIDER, "ghost").unwrap_err();
        assert_eq!(err, format!("{CHAT_MODEL_UNAVAILABLE}:{PROVIDER}:ghost"));

        // 在清单但停用。
        let mut p = provider(None);
        p.models[0].enabled = false;
        let err = resolve_chat_target(&[p], PROVIDER, MODEL).unwrap_err();
        assert_eq!(err, format!("{CHAT_MODEL_UNAVAILABLE}:{PROVIDER}:{MODEL}"));

        // model 入参带空白 → trim 后命中。
        let p = provider(None);
        assert_eq!(
            resolve_chat_target(&[p], PROVIDER, &format!("  {MODEL}  "))
                .unwrap()
                .model,
            MODEL
        );
    }

    // ─── Step 3:凭据接线(实际请求用哪个 bearer)─────────────────────

    /// api_key provider:实际请求的 bearer = keychain 的 key(trim 后)。
    /// 解析函数不接受 wire 的 api_key / base_url(签名即证明),base_url
    /// 也只来自库切片。
    #[tokio::test]
    async fn api_key_provider_uses_keychain_bearer() {
        let seams = FakeSeams::new();
        seams.set_api_key(PROVIDER, "  sk-keychain  ");
        let mut p = provider(None);
        p.chat = Some(chat_ep("https://library.example/v1", true));
        let providers = vec![p];

        assert_eq!(
            resolve_chat_target(&providers, PROVIDER, MODEL)
                .unwrap()
                .base_url,
            "https://library.example/v1"
        );
        let (bearers, items) = resolve_and_drive(&providers, &seams).await;
        assert_eq!(items.len(), 1);
        assert_eq!(
            bearers,
            vec!["sk-keychain".to_string()],
            "实际请求必须用 keychain 的 key(trim 后)"
        );
        assert_eq!(
            seams
                .refresh_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "api_key 路径零 refresh"
        );
    }

    /// oauth provider:bearer = token 包里的 access_token;未登录 →
    /// `oauth_not_logged_in`(解析期上抛,零网络)。
    #[tokio::test]
    async fn oauth_provider_uses_token_bundle_and_requires_login() {
        let seams = FakeSeams::new();
        let providers = vec![provider(Some("oauth"))];

        // 未登录:解析期直接 Err(不进 stream)。
        let err = match resolve_client_with(&providers, PROVIDER, MODEL, seams.clone(), None).await
        {
            Ok(_) => panic!("未登录必须拒"),
            Err(e) => e,
        };
        assert_eq!(err, "oauth_not_logged_in");

        // 登录后:bearer = access_token。
        seams.seed_bundle(
            PROVIDER,
            &OAuthTokenBundle {
                access_token: "ACCESS-1".to_string(),
                refresh_token: "REFRESH-1".to_string(),
                expires_at: NOW + 3600,
                device_id: "dev-1".to_string(),
                account_id: None,
            },
        );
        let (bearers, items) = resolve_and_drive(&providers, &seams).await;
        assert_eq!(items.len(), 1);
        assert_eq!(bearers, vec!["ACCESS-1".to_string()]);
        assert_eq!(
            seams
                .refresh_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "fresh token 不刷新"
        );
    }

    /// 首跳凭据缺失在解析期拒绝:无 key / 未登录都拿不到 client。
    #[tokio::test]
    async fn resolve_requires_credentials_before_building_client() {
        let seams = FakeSeams::new();
        let providers = vec![provider(None)];
        let err = match resolve_client_with(&providers, PROVIDER, MODEL, seams.clone(), None).await
        {
            Ok(_) => panic!("无 key 必须拒"),
            Err(e) => e,
        };
        assert_eq!(err, format!("model_provider_no_api_key:{PROVIDER}"));
    }

    /// review I:本地端点(Ollama / LM Studio / vLLM)的 api_key provider
    /// 无 key 是正常形态 —— 空 bearer 继续发送,与前端 `hasUsableChatCredential`
    /// 的 isLocalBaseUrl 分支、legacy BYOK 的空 key 行为一致。
    #[tokio::test]
    async fn local_endpoint_without_api_key_uses_empty_bearer() {
        let seams = FakeSeams::new();
        let mut p = provider(None);
        p.openai = Some(openai_ep("http://localhost:11434/v1", true));
        let providers = vec![p];

        let (bearers, items) = resolve_and_drive(&providers, &seams).await;
        assert_eq!(bearers, vec![String::new()], "本地端点免 key:空 bearer");
        assert_eq!(items.len(), 1, "必须真正发出请求");
        assert!(items[0].is_ok());
    }

    /// 非本地端点仍必须拒(免 key 只对 loopback / .localhost / 含 ollama
    /// 的 host 生效)。
    #[tokio::test]
    async fn remote_endpoint_without_api_key_still_rejected() {
        let seams = FakeSeams::new();
        let providers = vec![provider(None)];
        let err = match resolve_client_with(&providers, PROVIDER, MODEL, seams, None).await {
            Ok(_) => panic!("远端无 key 必须拒"),
            Err(e) => e,
        };
        assert_eq!(err, format!("model_provider_no_api_key:{PROVIDER}"));
    }

    /// 临时 HOME(M6 用例读 app_log;Windows 上 USERPROFILE 优先,双钉)。
    struct HomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp = std::env::temp_dir().join(format!(
                "kaya-provider-chat-{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            // SAFETY:Drop 恢复;并行测试靠 HOME_LOCK 串行 + 独立 tempdir。
            std::env::set_var("HOME", &tmp);
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            std::env::set_var("USERPROFILE", &tmp);
            Self {
                previous,
                previous_userprofile,
                tmp,
            }
        }

        /// 今天的 app_log 文件内容(`~/.kaya/logs/app-<date>.jsonl`)。
        fn read_app_log(&self) -> String {
            let path = self.tmp.join(".kaya").join("logs").join(format!(
                "app-{}.jsonl",
                chrono::Local::now().format("%Y-%m-%d")
            ));
            std::fs::read_to_string(path).expect("app_log 必须已写入")
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
            let _ = std::fs::remove_dir_all(&self.tmp);
        }
    }

    /// M6(review round-2)回归:解析**失败**路径的 app_log note 也要落盘
    /// —— 此前两条路径都 `.await?` 直接上抛,note 被丢。
    #[tokio::test]
    async fn resolve_failure_paths_still_log_notes() {
        // 本用例会置全局 AuthRuntime expired;独立 id 避免与正常登录用例竞争。
        const PROVIDER: &str = "p_00000093";
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        let seams = FakeSeams::new();
        seams.set_refresh_error(Some(kaya_core::oauth::OAUTH_REFRESH_REJECTED));
        let mut p = provider(Some("oauth"));
        p.id = PROVIDER.to_string();
        // refresh 前置闸要求目录可启动 preset(否则在 startable 检查处
        // 就返回 oauth_not_startable,走不到 refresh/note 路径)。
        p.preset_id = Some("kimi-code-plan-cn".to_string());
        let providers = vec![p];
        // 临期 token → 触发 refresh → 被拒 → note `oauth_refresh_expired`。
        seams.seed_bundle(
            PROVIDER,
            &OAuthTokenBundle {
                access_token: "ACCESS-1".to_string(),
                refresh_token: "REFRESH-1".to_string(),
                expires_at: NOW + 100,
                device_id: "dev-1".to_string(),
                account_id: None,
            },
        );

        // (a) 解析期(预检)失败路径。
        let err = match resolve_client_with(&providers, PROVIDER, MODEL, seams.clone(), None).await
        {
            Ok(_) => panic!("rejected refresh 必须拒"),
            Err(e) => e,
        };
        assert_eq!(err, "oauth_expired");
        let log = home.read_app_log();
        assert!(
            log.contains("oauth_refresh_expired"),
            "预检失败路径的 note 不得丢: {log}"
        );

        // (b) 运行期 resolver 失败路径(每次 resolve 走同一函数)。
        let target = resolve_chat_target(&providers, PROVIDER, MODEL).unwrap();
        let client = build_provider_client(
            &target,
            Arc::new(ProviderChatResolver {
                providers: providers.clone(),
                seams: Arc::new(seams.clone()),
                provider_id: PROVIDER.to_string(),
                is_oauth: true,
                keyless_ok: false,
                proxy_scope: kaya_core::net::proxy::ProxyScope::Models,
            }),
            None,
            None,
        );
        let items = drive(&client).await;
        assert_eq!(items.len(), 1);
        assert!(
            matches!(&items[0], Err(LlmError::Api(sentinel)) if sentinel == "oauth_expired"),
            "运行期 resolve 失败必须是 Api(哨兵): {:?}",
            items[0]
        );
        let log = home.read_app_log();
        assert!(
            log.contains("oauth_refresh_expired"),
            "运行期 resolver 失败路径的 note 不得丢: {log}"
        );
    }

    /// review M-6:api_key provider 的「重试后仍 401」不得置 OAuth expired
    /// 标记(否则之后切到 oauth 未登录会误显示「已过期」);oauth 才置。
    #[tokio::test]
    async fn mark_rejected_only_marks_oauth_providers() {
        let seams: Arc<dyn BearerSeams> = Arc::new(FakeSeams::new());
        let oauth_id = "p_0a1b2c3d";
        let api_id = "p_0a1b2c3e";

        let oauth_resolver = ProviderChatResolver {
            providers: vec![provider(Some("oauth"))],
            seams: Arc::clone(&seams),
            provider_id: oauth_id.to_string(),
            is_oauth: true,
            keyless_ok: false,
            proxy_scope: kaya_core::net::proxy::ProxyScope::Models,
        };
        provider_auth::auth_runtime().store_bundle(oauth_id, oauth_bundle("REJECTED"));
        oauth_resolver.mark_rejected("REJECTED").await;
        assert!(
            provider_auth::auth_runtime().is_expired(oauth_id),
            "oauth 401 必须置 expired(下次解析零网络短路)"
        );

        let api_resolver = ProviderChatResolver {
            providers: vec![provider(None)],
            seams,
            provider_id: api_id.to_string(),
            is_oauth: false,
            keyless_ok: false,
            proxy_scope: kaya_core::net::proxy::ProxyScope::Models,
        };
        api_resolver.mark_rejected("REJECTED").await;
        assert!(
            !provider_auth::auth_runtime().is_expired(api_id),
            "api_key 401 不得污染 OAuth expired 标记"
        );

        provider_auth::auth_runtime().forget(oauth_id);
        provider_auth::auth_runtime().forget(api_id);
    }

    /// 生产 factory 形态(不注入 override)也能解析出完整产物:断言
    /// target 三字段来自库切片(真网络行为归集成测试,单测不碰网络)。
    /// M7(review round-2):删除了此前恒真的 `Arc::strong_count >= 1` ——
    /// target 是这里唯一有断言力的部分。
    #[tokio::test]
    async fn production_factory_resolves_without_override() {
        let seams = FakeSeams::new();
        seams.set_api_key(PROVIDER, "sk-keychain");
        let providers = vec![provider(None)];
        let resolved =
            resolve_provider_chat_with(&providers, PROVIDER, MODEL, seams.clone(), None, None)
                .await
                .expect("解析必须成功");
        assert_eq!(resolved.target.provider_id, PROVIDER);
        assert_eq!(resolved.target.model, MODEL);
        assert_eq!(
            resolved.target.base_url, "https://api.kimi.com/coding/v1",
            "base_url 必须来自库切片(供 trace / debug capture 展示)"
        );
    }

    /// 401 重放接线(refreshing client 语义的端到端锁):第一跳 401 →
    /// force refresh → 第二跳用新 bearer 成功。用可编程 resolver + 脚本化
    /// inner 直验 `build_provider_client` 的组装形态。
    #[tokio::test]
    async fn oauth_provider_client_replays_with_refreshed_bearer() {
        struct ScriptedResolver {
            calls: Mutex<Vec<Option<String>>>,
        }
        impl ChatCredentialResolver for ScriptedResolver {
            fn refreshable(&self) -> bool {
                true
            }

            fn resolve<'a>(
                &'a self,
                rejected: Option<&'a str>,
            ) -> BoxFuture<'a, Result<String, String>> {
                self.calls
                    .lock()
                    .unwrap()
                    .push(rejected.map(str::to_string));
                let bearer = if rejected.is_some() {
                    "BEARER-2"
                } else {
                    "BEARER-1"
                };
                Box::pin(async move { Ok(bearer.to_string()) })
            }
            fn mark_rejected<'a>(&'a self, _rejected_token: &'a str) -> BoxFuture<'a, ()> {
                Box::pin(async {})
            }
        }

        struct ScriptedInner {
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl LLMClient for ScriptedInner {
            async fn stream_chat(
                &self,
                _request: ChatRequest,
                _abort: tokio::sync::watch::Receiver<bool>,
            ) -> Result<
                std::pin::Pin<
                    Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>,
                >,
                LlmError,
            > {
                if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    return Err(LlmError::InvalidApiKey);
                }
                Ok(Box::pin(futures::stream::iter(vec![Ok(
                    StreamEvent::Finish {
                        message_id: "m_1".to_string(),
                        finish_reason: FinishReason::Stop,
                        usage: None,
                    },
                )])))
            }
        }

        // 调用计数跨 factory 调用共享:重放会**重建** inner,若计数随
        // 实例归零,重放的首跳又回 401(测的是接线不是实现)。
        let bearers = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: InnerClientFactory = {
            let bearers = bearers.clone();
            let calls = calls.clone();
            Arc::new(move |bearer| {
                bearers.lock().unwrap().push(bearer);
                Arc::new(ScriptedInner {
                    calls: calls.clone(),
                }) as Arc<dyn LLMClient>
            })
        };
        let target = resolve_chat_target(&[provider(Some("oauth"))], PROVIDER, MODEL).unwrap();
        let client = build_provider_client(
            &target,
            Arc::new(ScriptedResolver {
                calls: Mutex::new(Vec::new()),
            }),
            Some(factory),
            None,
        );

        let items = drive(&client).await;
        wait_until("重放落定", || bearers.lock().unwrap().len() == 2).await;
        assert_eq!(items.len(), 1, "消费端只见重放成功后的序列");
        assert!(matches!(items[0], Ok(StreamEvent::Finish { .. })));
        assert_eq!(
            bearers.lock().unwrap().clone(),
            vec!["BEARER-1".to_string(), "BEARER-2".to_string()],
            "重放必须用强制刷新后的 bearer"
        );
    }

    struct ObservedResolver {
        inner: ProviderChatResolver,
        reject_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ChatCredentialResolver for ObservedResolver {
        fn refreshable(&self) -> bool {
            self.inner.refreshable()
        }

        fn resolve<'a>(
            &'a self,
            rejected: Option<&'a str>,
        ) -> BoxFuture<'a, Result<String, String>> {
            self.inner.resolve(rejected)
        }

        fn mark_rejected<'a>(&'a self, rejected_token: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.inner.mark_rejected(rejected_token).await;
                self.reject_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        }
    }

    struct Second401Inner {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        provider_id: String,
        concurrent_bundle: Option<OAuthTokenBundle>,
    }

    #[async_trait::async_trait]
    impl LLMClient for Second401Inner {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            _abort: tokio::sync::watch::Receiver<bool>,
        ) -> Result<
            std::pin::Pin<Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>>,
            LlmError,
        > {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 1 {
                if let Some(bundle) = &self.concurrent_bundle {
                    provider_auth::auth_runtime().store_bundle(&self.provider_id, bundle.clone());
                }
            }
            Err(LlmError::InvalidApiKey)
        }
    }

    fn oauth_bundle(access_token: &str) -> OAuthTokenBundle {
        OAuthTokenBundle {
            access_token: access_token.to_string(),
            refresh_token: "REFRESH".to_string(),
            expires_at: NOW + 3600,
            device_id: "dev-race".to_string(),
            account_id: None,
        }
    }

    async fn run_second_401(
        provider_id: &str,
        concurrent_bundle: Option<OAuthTokenBundle>,
    ) -> (Vec<String>, usize) {
        let runtime = provider_auth::auth_runtime();
        runtime.forget(provider_id);
        runtime.store_bundle(provider_id, oauth_bundle("A"));
        let mut provider = provider(Some("oauth"));
        provider.id = provider_id.to_string();
        let providers = vec![provider];
        let seams = FakeSeams::new();
        seams.set_refresh_bundle(oauth_bundle("B"));
        let target = resolve_chat_target(&providers, provider_id, MODEL).unwrap();
        let reject_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let resolver = ObservedResolver {
            inner: ProviderChatResolver {
                providers,
                seams: Arc::new(seams),
                provider_id: provider_id.to_string(),
                is_oauth: true,
                keyless_ok: false,
                proxy_scope: kaya_core::net::proxy::ProxyScope::Models,
            },
            reject_calls: reject_calls.clone(),
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let inner = Second401Inner {
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            provider_id: provider_id.to_string(),
            concurrent_bundle,
        };
        let factory: InnerClientFactory = {
            let seen = seen.clone();
            Arc::new(move |bearer| {
                seen.lock().unwrap().push(bearer);
                Arc::new(inner.clone_for_factory()) as Arc<dyn LLMClient>
            })
        };
        let client = build_provider_client(&target, Arc::new(resolver), Some(factory), None);
        let items = drive(&client).await;
        wait_until("二次 401 标定落定", || {
            reject_calls.load(std::sync::atomic::Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(items.len(), 1);
        assert!(matches!(items[0], Err(LlmError::InvalidApiKey)));
        let seen_bearers = seen.lock().unwrap().clone();
        let reject_calls = reject_calls.load(std::sync::atomic::Ordering::SeqCst);
        (seen_bearers, reject_calls)
    }

    impl Second401Inner {
        fn clone_for_factory(&self) -> Self {
            Self {
                calls: self.calls.clone(),
                provider_id: self.provider_id.clone(),
                concurrent_bundle: self.concurrent_bundle.clone(),
            }
        }
    }

    #[tokio::test]
    async fn late_second_401_does_not_expire_newer_cached_bundle() {
        const RACE_PROVIDER: &str = "p_00000091";
        let (seen_bearers, _) = run_second_401(RACE_PROVIDER, Some(oauth_bundle("C"))).await;
        let runtime = provider_auth::auth_runtime();
        assert_eq!(
            runtime.cached_bundle(RACE_PROVIDER).unwrap().access_token,
            "C"
        );
        assert!(!runtime.is_expired(RACE_PROVIDER));
        assert_eq!(seen_bearers, vec!["A".to_string(), "B".to_string()]);
        runtime.forget(RACE_PROVIDER);
    }

    #[tokio::test]
    async fn second_401_expires_rejected_bearer_when_it_is_still_current() {
        const RACE_PROVIDER: &str = "p_00000092";
        let (seen_bearers, reject_calls) = run_second_401(RACE_PROVIDER, None).await;
        let runtime = provider_auth::auth_runtime();
        assert_eq!(
            runtime.cached_bundle(RACE_PROVIDER).unwrap().access_token,
            "B"
        );
        assert!(runtime.is_expired(RACE_PROVIDER));
        assert_eq!(seen_bearers, vec!["A".to_string(), "B".to_string()]);
        assert_eq!(reject_calls, 1);
        runtime.forget(RACE_PROVIDER);
    }

    #[tokio::test]
    async fn second_401_expires_current_bearer_with_surrounding_whitespace() {
        const PADDED_PROVIDER: &str = "p_00000096";
        let (seen_bearers, reject_calls) =
            run_second_401(PADDED_PROVIDER, Some(oauth_bundle("  B  "))).await;
        let runtime = provider_auth::auth_runtime();
        assert_eq!(
            runtime.cached_bundle(PADDED_PROVIDER).unwrap().access_token,
            "  B  "
        );
        assert!(runtime.is_expired(PADDED_PROVIDER));
        assert_eq!(seen_bearers, vec!["A".to_string(), "B".to_string()]);
        assert_eq!(reject_calls, 1);
        runtime.forget(PADDED_PROVIDER);
    }

    #[derive(Clone)]
    struct Always401Inner {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        requests: Arc<Mutex<Vec<ChatRequest>>>,
    }

    #[async_trait::async_trait]
    impl LLMClient for Always401Inner {
        async fn stream_chat(
            &self,
            request: ChatRequest,
            _abort: tokio::sync::watch::Receiver<bool>,
        ) -> Result<
            std::pin::Pin<Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>>,
            LlmError,
        > {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.requests.lock().unwrap().push(request);
            Err(LlmError::InvalidApiKey)
        }
    }

    #[tokio::test]
    async fn api_key_401_does_not_refresh_replay_or_mark_rejected() {
        const API_PROVIDER: &str = "p_00000095";
        let seams = FakeSeams::new();
        seams.set_api_key(API_PROVIDER, "sk-same");
        let mut provider = provider(None);
        provider.id = API_PROVIDER.to_string();
        let providers = vec![provider];
        let target = resolve_chat_target(&providers, API_PROVIDER, MODEL).unwrap();
        let reject_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let resolver = ObservedResolver {
            inner: ProviderChatResolver {
                providers,
                seams: Arc::new(seams),
                provider_id: API_PROVIDER.to_string(),
                is_oauth: false,
                keyless_ok: false,
                proxy_scope: kaya_core::net::proxy::ProxyScope::Models,
            },
            reject_calls: reject_calls.clone(),
        };
        let inner_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let inner = Always401Inner {
            calls: inner_calls.clone(),
            requests: requests.clone(),
        };
        let seen_bearers = Arc::new(Mutex::new(Vec::new()));
        let factory: InnerClientFactory = {
            let seen_bearers = seen_bearers.clone();
            Arc::new(move |bearer| {
                seen_bearers.lock().unwrap().push(bearer);
                Arc::new(inner.clone()) as Arc<dyn LLMClient>
            })
        };
        let client = build_provider_client(&target, Arc::new(resolver), Some(factory), None);

        let items = drive(&client).await;
        assert_eq!(items.len(), 1);
        assert!(matches!(items[0], Err(LlmError::InvalidApiKey)));
        assert_eq!(inner_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(seen_bearers.lock().unwrap().clone(), vec!["sk-same"]);
        assert_eq!(reject_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model, MODEL);
    }

    #[test]
    fn resolve_chat_target_rejects_responses_only_openai_and_uses_chat_fallback() {
        let mut p_resp = provider(None);
        p_resp.openai.as_mut().unwrap().wire = "responses".to_string();
        let err = resolve_chat_target(&[p_resp.clone()], PROVIDER, MODEL)
            .expect_err("wire=responses 且无 chat 回退时必须拒绝");
        assert_eq!(err, format!("{CHAT_NO_ENDPOINT}:{PROVIDER}"));

        let mut p_with_chat = p_resp.clone();
        p_with_chat.chat = Some(ChatEndpointV2 {
            base_url: "https://chat-fallback.example/v1".to_string(),
            reasoning_model: None,
            thinking: "auto".to_string(),
            max_context_messages: None,
            enabled: true,
        });
        let target = resolve_chat_target(&[p_with_chat], PROVIDER, MODEL)
            .expect("有可用 chat 回退时必须命中 chat 端点");
        assert_eq!(target.base_url, "https://chat-fallback.example/v1");

        let mut p_both = provider(None);
        p_both.openai.as_mut().unwrap().wire = "both".to_string();
        let target_both = resolve_chat_target(&[p_both], PROVIDER, MODEL)
            .expect("wire=both 兼容 Chat Completions 必须放行");
        assert_eq!(target_both.base_url, "https://api.kimi.com/coding/v1");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resolve_provider_chat_for_scope_respects_gateway_direct_scope_when_proxy_unavailable()
    {
        const SCOPE_PROVIDER: &str = "p_00000097";
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::unavailable();
        kaya_core::net::proxy::install_unavailable_with_direct_scopes(
            "proxy down".to_string(),
            vec![kaya_core::net::proxy::ProxyScope::Gateway],
        );

        struct ScopedRefreshSeams {
            kc: MemKeychain,
            scopes: Arc<Mutex<Vec<kaya_core::net::proxy::ProxyScope>>>,
        }
        impl BearerSeams for ScopedRefreshSeams {
            fn now_epoch_secs(&self) -> i64 {
                NOW
            }
            fn oauth_get<'a>(
                &'a self,
                provider_id: &'a str,
            ) -> BoxFuture<'a, Result<Option<OAuthTokenBundle>, String>> {
                Box::pin(async move {
                    oauth_token_get_with(&self.kc, provider_id, OAuthStorageMode::Single)
                })
            }
            fn oauth_set<'a>(
                &'a self,
                provider_id: &'a str,
                bundle: &'a OAuthTokenBundle,
            ) -> BoxFuture<'a, Result<(), String>> {
                Box::pin(async move {
                    oauth_token_set_with(&self.kc, provider_id, OAuthStorageMode::Single, bundle)
                })
            }
            fn api_key_get<'a>(
                &'a self,
                _provider_id: &'a str,
            ) -> BoxFuture<'a, Result<Option<String>, String>> {
                Box::pin(async { Ok(None) })
            }
            fn refresh<'a>(
                &'a self,
                proxy_scope: kaya_core::net::proxy::ProxyScope,
                _preset_id: &'a str,
                meta: &'a DeviceMeta,
                _previous: &'a OAuthTokenBundle,
            ) -> BoxFuture<'a, Result<OAuthTokenBundle, String>> {
                self.scopes.lock().unwrap().push(proxy_scope);
                let device_id = meta.device_id.clone();
                Box::pin(async move {
                    kaya_core::net::proxy::current_resolved_for_scope(proxy_scope)?;
                    Ok(OAuthTokenBundle {
                        access_token: "ACCESS-GW".to_string(),
                        refresh_token: "REFRESH-GW".to_string(),
                        expires_at: NOW + 3600,
                        device_id,
                        account_id: None,
                    })
                })
            }
        }

        let mut p = provider(Some("oauth"));
        p.id = SCOPE_PROVIDER.to_string();
        let providers = vec![p];

        let models_scopes = Arc::new(Mutex::new(Vec::new()));
        let models_seams = ScopedRefreshSeams {
            kc: MemKeychain::default(),
            scopes: models_scopes.clone(),
        };
        oauth_token_set_with(
            &models_seams.kc,
            SCOPE_PROVIDER,
            OAuthStorageMode::Single,
            &OAuthTokenBundle {
                access_token: "ACCESS-OLD".to_string(),
                refresh_token: "REFRESH-OLD".to_string(),
                expires_at: NOW + 100,
                device_id: "dev-1".to_string(),
                account_id: None,
            },
        )
        .unwrap();
        let models_bearers = Arc::new(Mutex::new(Vec::new()));
        let models_bearers_c = models_bearers.clone();
        let models_factory: InnerClientFactory = Arc::new(move |bearer| {
            models_bearers_c.lock().unwrap().push(bearer);
            Arc::new(NoopInner) as Arc<dyn LLMClient>
        });
        struct NoopInner;
        #[async_trait::async_trait]
        impl LLMClient for NoopInner {
            async fn stream_chat(
                &self,
                _request: ChatRequest,
                _abort: tokio::sync::watch::Receiver<bool>,
            ) -> Result<ProviderStream, LlmError> {
                Ok(Box::pin(futures::stream::empty()))
            }
        }

        let models_res = resolve_provider_chat_for_scope_with(
            &providers,
            SCOPE_PROVIDER,
            MODEL,
            models_seams,
            Some(models_factory),
            None,
            kaya_core::net::proxy::ProxyScope::Models,
        )
        .await
        .expect("Automatic 瞬态刷新失败回退旧 token");
        let _ = drive(&models_res.client).await;
        assert_eq!(
            *models_scopes.lock().unwrap(),
            vec![
                kaya_core::net::proxy::ProxyScope::Models,
                kaya_core::net::proxy::ProxyScope::Models
            ]
        );
        assert_eq!(
            *models_bearers.lock().unwrap(),
            vec!["ACCESS-OLD".to_string()],
            "ProxyScope::Models 不在 direct_scopes 时刷新必须失败并停留旧 token"
        );
        provider_auth::auth_runtime().forget(SCOPE_PROVIDER);

        let gw_scopes = Arc::new(Mutex::new(Vec::new()));
        let gw_seams = ScopedRefreshSeams {
            kc: MemKeychain::default(),
            scopes: gw_scopes.clone(),
        };
        oauth_token_set_with(
            &gw_seams.kc,
            SCOPE_PROVIDER,
            OAuthStorageMode::Single,
            &OAuthTokenBundle {
                access_token: "ACCESS-OLD".to_string(),
                refresh_token: "REFRESH-OLD".to_string(),
                expires_at: NOW + 100,
                device_id: "dev-1".to_string(),
                account_id: None,
            },
        )
        .unwrap();
        let gw_bearers = Arc::new(Mutex::new(Vec::new()));
        let gw_bearers_c = gw_bearers.clone();
        let gw_factory: InnerClientFactory = Arc::new(move |bearer| {
            gw_bearers_c.lock().unwrap().push(bearer);
            Arc::new(NoopInner) as Arc<dyn LLMClient>
        });
        let resolved = resolve_provider_chat_for_scope_with(
            &providers,
            SCOPE_PROVIDER,
            MODEL,
            gw_seams,
            Some(gw_factory),
            None,
            kaya_core::net::proxy::ProxyScope::Gateway,
        )
        .await
        .expect("ProxyScope::Gateway 在 direct_scopes 中时应允许直连刷新");
        let _ = drive(&resolved.client).await;
        assert_eq!(resolved.target.provider_id, SCOPE_PROVIDER);
        assert_eq!(
            *gw_scopes.lock().unwrap(),
            vec![kaya_core::net::proxy::ProxyScope::Gateway]
        );
        assert_eq!(
            *gw_bearers.lock().unwrap(),
            vec!["ACCESS-GW".to_string()],
            "ProxyScope::Gateway 在 direct_scopes 中时必须刷新为新 token"
        );
        provider_auth::auth_runtime().forget(SCOPE_PROVIDER);
    }

    #[tokio::test]
    async fn current_provider_client_aborts_before_invoking_resolver() {
        use futures::StreamExt;
        use kaya_core::llm::types::FinishReason;

        let resolve_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_for_closure = resolve_calls.clone();
        let client = CurrentProviderClient {
            session_id: "kaya-aux-aborted".into(),
            resolve: Arc::new(move |_, _| {
                calls_for_closure.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async { Err("should not resolve when aborted".to_string()) })
            }),
            pre_send_check: None,
        };
        let (_tx, abort_rx) = tokio::sync::watch::channel(true);
        let req = ChatRequest {
            model: MODEL.to_string(),
            messages: vec![],
            tools: vec![],
            reasoning_model: None,
            thinking_enabled: false,
        };
        let stream = client
            .stream_chat(req.clone(), abort_rx)
            .await
            .expect("aborted stream_chat must yield FinishReason::Aborted stream");
        let items: Vec<_> = stream.collect().await;
        assert_eq!(items.len(), 1);
        assert!(
            matches!(
                &items[0],
                Ok(StreamEvent::Finish {
                    finish_reason: FinishReason::Aborted,
                    usage: None,
                    ..
                })
            ),
            "expected FinishReason::Aborted, got {:?}",
            items
        );
        assert_eq!(
            resolve_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "已中止时绝不能触发 resolver 读盘/keychain/OAuth 刷新"
        );

        // resolve 过程中发生 abort：不得再调用内层 client.stream_chat
        let inner_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inner = Always401Inner {
            calls: inner_calls.clone(),
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let (abort_tx2, abort_rx2) = tokio::sync::watch::channel(false);
        let client2 = CurrentProviderClient {
            session_id: "kaya-aux-aborted-mid-resolve".into(),
            resolve: Arc::new(move |_, _| {
                let tx = abort_tx2.clone();
                let inner: Arc<dyn LLMClient> = Arc::new(inner.clone());
                Box::pin(async move {
                    let _ = tx.send(true);
                    Ok(inner)
                })
            }),
            pre_send_check: None,
        };
        let stream2 = client2
            .stream_chat(req, abort_rx2)
            .await
            .expect("mid-resolve abort must yield FinishReason::Aborted stream");
        let items2: Vec<_> = stream2.collect().await;
        assert_eq!(items2.len(), 1);
        assert!(matches!(
            &items2[0],
            Ok(StreamEvent::Finish {
                finish_reason: FinishReason::Aborted,
                usage: None,
                ..
            })
        ));
        assert_eq!(
            inner_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "resolve 后已中止绝不能进入内层 stream_chat"
        );
    }

    // ─── Finding #11 回归测试（barrier + wiremock） ───────────────────

    #[tokio::test]
    async fn current_provider_client_abort_during_blocked_resolver_returns_aborted_immediately() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered = Arc::new(Mutex::new(Some(entered_tx)));
        let release = Arc::new(tokio::sync::Notify::new());
        let release_for_resolver = release.clone();
        let uri = server.uri();

        let client = Arc::new(CurrentProviderClient {
            session_id: "kaya-aux-blocked".into(),
            resolve: Arc::new(move |_, pre_send_check| {
                let entered = entered.clone();
                let release = release_for_resolver.clone();
                let uri = uri.clone();
                Box::pin(async move {
                    if let Some(tx) = entered.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    release.notified().await;
                    Ok(Arc::new(
                        OpenAiCompatibleProvider::new("sk-test".into(), uri, MODEL.into())
                            .with_pre_send_check(pre_send_check),
                    ) as Arc<dyn LLMClient>)
                })
            }),
            pre_send_check: None,
        });

        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let req = ChatRequest {
            model: MODEL.to_string(),
            messages: vec![],
            tools: vec![],
            reasoning_model: None,
            thinking_enabled: false,
        };
        let handle = tokio::spawn(async move { client.stream_chat(req, abort_rx).await });

        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
            .await
            .expect("必须进入 CurrentProviderClient resolver")
            .unwrap();
        // 不唤醒 release：abort 必须在 resolver 阻塞期间立刻返回 Aborted。
        abort_tx.send(true).unwrap();

        let stream = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("resolver 阻塞期间 abort 必须立刻返回")
            .unwrap()
            .expect("abort 应返回 Aborted 流");
        let items: Vec<_> = stream.collect().await;
        assert_eq!(items.len(), 1);
        assert!(matches!(
            &items[0],
            Ok(StreamEvent::Finish {
                finish_reason: FinishReason::Aborted,
                usage: None,
                ..
            })
        ));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "resolver 阻塞期间 abort 后 wiremock 必须收到 0 请求"
        );
    }

    #[tokio::test]
    async fn current_provider_client_pre_send_check_rejection_after_resolver_sends_zero_requests() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;

        let allowed = Arc::new(AtomicBool::new(true));
        let allowed_for_check = allowed.clone();
        let check: PreSendCheck = Arc::new(move || {
            if allowed_for_check.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(LlmError::Api("remote_spa_revoked".into()))
            }
        });

        let saw_forwarded_check = Arc::new(AtomicBool::new(false));
        let saw_for_resolver = saw_forwarded_check.clone();
        let allowed_for_resolver = allowed.clone();
        let uri = server.uri();

        let client = CurrentProviderClient {
            session_id: "kaya-aux-pre-send".into(),
            resolve: Arc::new(move |_, pre_send_check| {
                saw_for_resolver.store(pre_send_check.is_some(), Ordering::SeqCst);
                let allowed = allowed_for_resolver.clone();
                let uri = uri.clone();
                Box::pin(async move {
                    // resolver 成功瞬间撤销，测试 resolve 返回后发包前末检拦截。
                    allowed.store(false, Ordering::SeqCst);
                    Ok(Arc::new(
                        OpenAiCompatibleProvider::new("sk-test".into(), uri, MODEL.into())
                            .with_pre_send_check(pre_send_check),
                    ) as Arc<dyn LLMClient>)
                })
            }),
            pre_send_check: None,
        }
        .with_pre_send_check(Some(check));

        let (_abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let req = ChatRequest {
            model: MODEL.to_string(),
            messages: vec![],
            tools: vec![],
            reasoning_model: None,
            thinking_enabled: false,
        };
        let err = match client.stream_chat(req, abort_rx).await {
            Ok(_) => panic!("resolve 后 pre_send_check 失败必须拦截"),
            Err(err) => err,
        };
        assert!(matches!(&err, LlmError::Api(msg) if msg == "remote_spa_revoked"));
        assert!(
            saw_forwarded_check.load(Ordering::SeqCst),
            "CurrentProviderClient 必须把 pre_send_check 透传给 resolver"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "pre_send_check 拒绝后 wiremock 必须收到 0 请求"
        );
    }

    #[tokio::test]
    async fn current_provider_client_threads_pre_send_check_through_refreshing_client() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;

        struct FlipDuringCredentialResolve {
            allowed: Arc<AtomicBool>,
        }
        impl ChatCredentialResolver for FlipDuringCredentialResolve {
            fn refreshable(&self) -> bool {
                true
            }
            fn resolve<'a>(
                &'a self,
                _rejected: Option<&'a str>,
            ) -> BoxFuture<'a, Result<String, String>> {
                let allowed = self.allowed.clone();
                Box::pin(async move {
                    // 模拟 CurrentProviderClient resolve 已通过，但在内层 RefreshingLlmClient
                    // 解析凭据期间撤销，验证 pre_send_check 已透传至内层并阻断发包。
                    allowed.store(false, Ordering::SeqCst);
                    Ok("tok-1".into())
                })
            }
            fn mark_rejected<'a>(&'a self, _token: &'a str) -> BoxFuture<'a, ()> {
                Box::pin(async {})
            }
        }

        let allowed = Arc::new(AtomicBool::new(true));
        let allowed_for_check = allowed.clone();
        let check: PreSendCheck = Arc::new(move || {
            if allowed_for_check.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(LlmError::Api(
                    "remote_byok_config_changed_or_revoked".into(),
                ))
            }
        });

        let uri = server.uri();
        let allowed_for_resolver = allowed.clone();
        let client = CurrentProviderClient {
            session_id: "kaya-aux-thread-check".into(),
            resolve: Arc::new(move |session_id, pre_send_check| {
                let target = ChatTarget {
                    provider_id: PROVIDER.to_string(),
                    model: MODEL.to_string(),
                    base_url: uri.clone(),
                };
                let cred_resolver = Arc::new(FlipDuringCredentialResolve {
                    allowed: allowed_for_resolver.clone(),
                });
                Box::pin(async move {
                    Ok(build_provider_client_with_pre_send_check(
                        &target,
                        cred_resolver,
                        None,
                        Some(&session_id),
                        pre_send_check,
                    ))
                })
            }),
            pre_send_check: None,
        }
        .with_pre_send_check(Some(check));

        let (_abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let req = ChatRequest {
            model: MODEL.to_string(),
            messages: vec![],
            tools: vec![],
            reasoning_model: None,
            thinking_enabled: false,
        };
        let stream = client.stream_chat(req, abort_rx).await.unwrap();
        let items: Vec<_> = stream.collect().await;
        assert_eq!(items.len(), 1);
        assert!(
            matches!(&items[0], Err(LlmError::Api(msg)) if msg == "remote_byok_config_changed_or_revoked"),
            "内层 RefreshingLlmClient 必须收到透传的 pre_send_check 并返回撤销错误: {items:?}"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "内层凭据解析期间撤销后 wiremock 必须收到 0 请求"
        );
    }

    // ─── Fix 1 (P0 #11): OAuth 刷新不自杀 + 刷新后外部撤销拦截 + 跨回合缓存不投毒 ──

    struct RuntimeForgetGuard(String);
    impl Drop for RuntimeForgetGuard {
        fn drop(&mut self) {
            provider_auth::auth_runtime().forget(&self.0);
        }
    }

    /// 模拟真实 Keychain 写入语义的 OAuth/API-Key Seam：每次 `oauth_set` 持久化新包并同时推进
    /// 进程内 `SECRET_CREDENTIAL_VERSION` 与跨进程 `credential.gate-epoch`。
    #[derive(Clone)]
    struct VersionBumpingOAuthSeams {
        kc: Arc<MemKeychain>,
        vault_locks_dir: PathBuf,
        refresh_queue: Arc<Mutex<std::collections::VecDeque<OAuthTokenBundle>>>,
        refresh_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl VersionBumpingOAuthSeams {
        fn new(vault_locks_dir: PathBuf, refreshes: Vec<OAuthTokenBundle>) -> Self {
            Self {
                kc: Arc::new(MemKeychain::default()),
                vault_locks_dir,
                refresh_queue: Arc::new(Mutex::new(refreshes.into())),
                refresh_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }

        fn seed_bundle(&self, provider_id: &str, bundle: &OAuthTokenBundle) {
            oauth_token_set_with(
                self.kc.as_ref(),
                provider_id,
                OAuthStorageMode::Single,
                bundle,
            )
            .expect("seed bundle");
        }
    }

    impl BearerSeams for VersionBumpingOAuthSeams {
        fn now_epoch_secs(&self) -> i64 {
            NOW
        }

        fn oauth_get<'a>(
            &'a self,
            provider_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<OAuthTokenBundle>, String>> {
            Box::pin(async move {
                oauth_token_get_with(self.kc.as_ref(), provider_id, OAuthStorageMode::Single)
            })
        }

        fn oauth_set<'a>(
            &'a self,
            provider_id: &'a str,
            bundle: &'a OAuthTokenBundle,
        ) -> BoxFuture<'a, Result<(), String>> {
            let locks_dir = self.vault_locks_dir.clone();
            Box::pin(async move {
                oauth_token_set_with(
                    self.kc.as_ref(),
                    provider_id,
                    OAuthStorageMode::Single,
                    bundle,
                )?;
                crate::secret_tauri::bump_credential_dir_version_for_test(&locks_dir);
                crate::secret_tauri::bump_credential_gate_epoch_cross_process_at_for_test(
                    &locks_dir,
                )?;
                Ok(())
            })
        }

        fn api_key_get<'a>(
            &'a self,
            _provider_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<String>, String>> {
            Box::pin(async { Ok(None) })
        }

        fn refresh<'a>(
            &'a self,
            _proxy_scope: kaya_core::net::proxy::ProxyScope,
            _preset_id: &'a str,
            _meta: &'a DeviceMeta,
            _previous: &'a OAuthTokenBundle,
        ) -> BoxFuture<'a, Result<OAuthTokenBundle, String>> {
            self.refresh_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let next = self
                .refresh_queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front();
            Box::pin(async move { next.ok_or_else(|| "no scripted refresh bundle".to_string()) })
        }
    }

    struct MemMapKeyStore {
        map: Arc<Mutex<HashMap<String, String>>>,
    }

    impl crate::model_library::KeyStore for MemMapKeyStore {
        fn get(&self, key_name: &str) -> Result<Option<String>, String> {
            Ok(self
                .map
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(key_name)
                .cloned())
        }

        fn set(&mut self, key_name: &str, value: &str) -> Result<(), String> {
            self.map
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key_name.to_string(), value.to_string());
            Ok(())
        }

        fn delete(&mut self, key_name: &str) -> Result<(), String> {
            self.map
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(key_name);
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn task9_r1_prepared_library_and_credential_tickets_fence_real_posts() {
        use kaya_core::coordination::work_store::gate_epoch::GateEpoch;
        use kaya_core::net::proxy::ProxyScope;
        use kaya_core::net::proxy_reqwest::{
            build_reqwest12_with_generation, send_with_authority, GuardedSendError,
        };
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("model-library.json");
        let vault = dir.path().join("vault-locks");
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&upstream)
            .await;
        let mut row = provider(Some("api_key"));
        row.openai.as_mut().unwrap().base_url = format!("{}/v1", upstream.uri());
        let target = resolve_chat_target(std::slice::from_ref(&row), &row.id, MODEL).unwrap();
        let keys = Arc::new(Mutex::new(HashMap::from([(
            crate::model_library::api_key_name(&row.id),
            "fixture-key".to_string(),
        )])));
        std::fs::write(
            &store,
            serde_json::to_vec(&crate::model_library::ModelLibraryV2 {
                version: 2,
                providers: vec![row],
            })
            .unwrap(),
        )
        .unwrap();
        let prepare = build_library_send_check_factory(
            store.clone(),
            target,
            false,
            None,
            Region::Cn,
            false,
            "fixture_revoked",
            None,
            Some(Arc::new(move || {
                Box::new(MemMapKeyStore { map: keys.clone() })
            })),
            None,
        );
        let request = || {
            let (client, generation) =
                build_reqwest12_with_generation(ProxyScope::Models, reqwest::Client::builder())
                    .unwrap();
            (client.post(format!("{}/model", upstream.uri())), generation)
        };
        for revoke_credential in [false, true] {
            let permit = prepare("fixture-key".into(), None).await.unwrap();
            (permit.check)().unwrap();
            let (http, generation) = request();
            if revoke_credential {
                crate::secret_tauri::bump_credential_gate_epoch_cross_process_at_for_test(&vault)
                    .unwrap();
            } else {
                crate::model_library::bump_library_gate_epoch_cross_process_for_test(&store)
                    .unwrap();
            }
            assert!(matches!(
                send_with_authority(http, generation, Some(&permit.with_current)).await,
                Err(GuardedSendError::Authorization)
            ));
        }
        assert!(upstream.received_requests().await.unwrap().is_empty());

        let permit = prepare("fixture-key".into(), None).await.unwrap();
        let library_writer = GateEpoch::for_control_path(&store).unwrap();
        let credential_writer = GateEpoch::for_control_path(&vault.join("credential")).unwrap();
        let (http, generation) = request();
        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let check = observed.clone();
        let authority: kaya_core::net::proxy::SendGate = Arc::new(move |send| {
            (permit.with_current)(&mut || {
                assert!(library_writer.try_lock_control().is_err());
                assert!(credential_writer.try_lock_control().is_err());
                check.store(true, std::sync::atomic::Ordering::SeqCst);
                send();
            })
        });
        assert!(send_with_authority(http, generation, Some(&authority))
            .await
            .unwrap()
            .status()
            .is_success());
        assert!(observed.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_readonly_preparation_does_not_reject_authorized_first_poll() {
        use kaya_core::coordination::work_store::gate_epoch::GateEpoch;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("model-library.json");
        let vault = dir.path().join("vault-locks");
        std::fs::create_dir_all(&vault).unwrap();
        let mut p1 = provider(Some("api_key"));
        p1.id = "p_concurrent_a".into();
        let mut p2 = provider(Some("api_key"));
        p2.id = "p_concurrent_b".into();
        let lib = crate::model_library::ModelLibraryV2 {
            version: 2,
            providers: vec![p1.clone(), p2.clone()],
        };
        std::fs::write(&store, serde_json::to_string(&lib).unwrap()).unwrap();
        let keys = Arc::new(Mutex::new(HashMap::from([
            (
                crate::model_library::api_key_name(&p1.id),
                "key-a".to_string(),
            ),
            (
                crate::model_library::api_key_name(&p2.id),
                "key-b".to_string(),
            ),
        ])));
        let prepare_a = build_library_send_check_factory(
            store.clone(),
            resolve_chat_target(&lib.providers, &p1.id, MODEL).unwrap(),
            false,
            None,
            Region::Cn,
            false,
            "fixture_revoked",
            None,
            Some(Arc::new({
                let keys = Arc::clone(&keys);
                move || Box::new(MemMapKeyStore { map: keys.clone() })
            })),
            None,
        );
        let prepare_b = build_library_send_check_factory(
            store.clone(),
            resolve_chat_target(&lib.providers, &p2.id, MODEL).unwrap(),
            false,
            None,
            Region::Cn,
            false,
            "fixture_revoked",
            None,
            Some(Arc::new({
                let keys = Arc::clone(&keys);
                move || Box::new(MemMapKeyStore { map: keys.clone() })
            })),
            None,
        );
        let permit_a = prepare_a("key-a".into(), None).await.unwrap();
        let permit_b = prepare_b("key-b".into(), None).await.unwrap();
        let library_writer = GateEpoch::for_control_path(&store).unwrap();
        let credential_writer = GateEpoch::for_control_path(&vault.join("credential")).unwrap();

        // 回合 A 在首次 poll 持共享控制锁期间：
        // 1. 回合 B 的首次 poll（不同供应商）必须无争用并发通过；
        // 2. 另一线程上的只读票据捕获必须立即通过，不互相阻塞；
        // 3. 真正的写者独占控制锁仍被可靠栅栏阻挡。
        let mut a_ran = false;
        let mut b_ran = false;
        let a_ok = (permit_a.with_current)(&mut || {
            a_ran = true;
            let b_ok = (permit_b.with_current)(&mut || {
                b_ran = true;
            });
            assert!(
                b_ok,
                "concurrent authorized turn first poll must not fail while another turn holds read-only control lock"
            );
            let store_c = store.clone();
            let vault_c = vault.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let lib_ticket = crate::model_library::capture_library_version_ticket_at(&store_c);
                let cred_ticket =
                    crate::secret_tauri::capture_credential_version_ticket_at(&vault_c);
                let _ = tx.send((lib_ticket.is_version_current(), cred_ticket.is_current()));
            });
            let (lib_ok, cred_ok) = rx
                .recv_timeout(std::time::Duration::from_millis(500))
                .expect("read-only ticket capture must not block on concurrent reader first poll");
            assert!(lib_ok && cred_ok);
            assert!(
                library_writer.try_lock_control().is_err(),
                "exclusive library writer must remain fenced during first poll"
            );
            assert!(
                credential_writer.try_lock_control().is_err(),
                "exclusive credential writer must remain fenced during first poll"
            );
        });
        assert!(a_ok && a_ran && b_ran);
    }

    /// Test 1 (#11): OAuth 第一跳主动刷新 + 第二跳 401 强制刷新写 Keychain（双推进
    /// `SECRET_CREDENTIAL_VERSION` 与 `credential.gate-epoch`）均绝不自杀，第二跳携带新 bearer 成功。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn oauth_proactive_and_401_refresh_with_library_post_resolve_check_succeeds() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();

        const OAUTH_PID: &str = "p_00001101";
        let _forget = RuntimeForgetGuard(OAUTH_PID.into());
        provider_auth::auth_runtime().forget(OAUTH_PID);

        let store_path = crate::model_library::store_path().unwrap();
        let vault_locks_dir = store_path.parent().unwrap().join("vault-locks");
        std::fs::create_dir_all(&vault_locks_dir).unwrap();

        let mut p = provider(Some("oauth"));
        p.id = OAUTH_PID.to_string();
        let providers = vec![p.clone()];
        let lib = crate::model_library::ModelLibraryV2 {
            version: 2,
            providers: providers.clone(),
        };
        std::fs::write(&store_path, serde_json::to_string(&lib).unwrap()).unwrap();

        let server = MockServer::start().await;
        let sse_ok = "data: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"refreshed-ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer ACCESS-PROACTIVE-1"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer ACCESS-REFRESHED-2"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse_ok, "text/event-stream"))
            .mount(&server)
            .await;

        let seams = VersionBumpingOAuthSeams::new(
            vault_locks_dir,
            vec![
                OAuthTokenBundle {
                    access_token: "ACCESS-PROACTIVE-1".into(),
                    refresh_token: "REFRESH-2".into(),
                    expires_at: NOW + 3600,
                    device_id: "dev-11".into(),
                    account_id: None,
                },
                OAuthTokenBundle {
                    access_token: "ACCESS-REFRESHED-2".into(),
                    refresh_token: "REFRESH-3".into(),
                    expires_at: NOW + 7200,
                    device_id: "dev-11".into(),
                    account_id: None,
                },
            ],
        );
        // 临期 token（expires_at - NOW = 100 < 300）→ 第一跳即触发主动刷新并落盘递增凭据 epoch。
        seams.seed_bundle(
            OAUTH_PID,
            &OAuthTokenBundle {
                access_token: "ACCESS-NEAR-EXPIRY".into(),
                refresh_token: "REFRESH-1".into(),
                expires_at: NOW + 100,
                device_id: "dev-11".into(),
                account_id: None,
            },
        );

        let target = resolve_chat_target(&providers, OAUTH_PID, MODEL).unwrap();
        let resolver = Arc::new(ProviderChatResolver {
            providers: providers.clone(),
            seams: Arc::new(seams.clone()),
            provider_id: OAUTH_PID.to_string(),
            is_oauth: true,
            keyless_ok: false,
            proxy_scope: kaya_core::net::proxy::ProxyScope::Models,
        });

        let seams_for_lookup = seams.clone();
        let oauth_lookup: PostResolveOAuthLookup = Arc::new(move |_, _, id| {
            oauth_token_get_with(seams_for_lookup.kc.as_ref(), id, OAuthStorageMode::Single)
        });
        let post_factory = build_library_post_resolve_check_factory(
            store_path,
            target.clone(),
            true,
            None,
            Region::Cn,
            false,
            "remote_byok_config_changed_or_revoked",
            None,
            None,
            Some(oauth_lookup),
        );
        let wiremock_base = format!("{}/v1", server.uri());
        let client: Arc<dyn LLMClient> = Arc::new(
            RefreshingLlmClient::new_with_checked_factory(
                Arc::new(move |bearer, hop_check| {
                    Arc::new(
                        OpenAiCompatibleProvider::new_for_conversation(
                            bearer,
                            wiremock_base.clone(),
                            MODEL.to_string(),
                            "conv-oauth-11",
                        )
                        .with_pre_send_check(hop_check),
                    ) as Arc<dyn LLMClient>
                }),
                resolver,
            )
            .with_pre_send_check(Some(Arc::new(|| Ok(()))))
            .with_post_resolve_check_factory(Some(post_factory)),
        );

        let items = drive(&client).await;
        assert!(
            items.iter().any(
                |it| matches!(it, Ok(StreamEvent::TextDelta { delta, .. }) if delta == "refreshed-ok")
            ),
            "主动刷新与 401 刷新后均不得自杀，必须收到新 bearer 的成功流: {items:?}"
        );
        assert_eq!(
            seams
                .refresh_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            2,
            "应触发 1 次主动刷新 + 1 次 401 强制刷新"
        );
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 2, "wiremock 应恰好收到第一跳 401 + 第二跳 200");
    }

    /// Test 2 (#11): `resolve`（含 OAuth 刷新）完成并捕获新鲜票据后、HTTP 发包前一刻，
    /// 外部推进 `credential.gate-epoch` 或 `library.gate-epoch` 必须拦截该跳发包（0 重放）并触发缓存失效回调。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn post_refresh_external_revocation_blocks_http_send_with_zero_replays() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();

        const OAUTH_PID: &str = "p_00001102";
        let _forget = RuntimeForgetGuard(OAUTH_PID.into());

        let store_path = crate::model_library::store_path().unwrap();
        let vault_locks_dir = store_path.parent().unwrap().join("vault-locks");
        std::fs::create_dir_all(&vault_locks_dir).unwrap();

        let mut p = provider(Some("oauth"));
        p.id = OAUTH_PID.to_string();
        let providers = vec![p];
        let lib = crate::model_library::ModelLibraryV2 {
            version: 2,
            providers: providers.clone(),
        };
        std::fs::write(&store_path, serde_json::to_string(&lib).unwrap()).unwrap();
        let target = resolve_chat_target(&providers, OAUTH_PID, MODEL).unwrap();

        // Case A: 第一跳 401 → 第二跳刷新并捕获新鲜票据 → 发包前外部推进 credential.gate-epoch → 0 重放（总计 1 请求）
        {
            provider_auth::auth_runtime().forget(OAUTH_PID);
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(401))
                .mount(&server)
                .await;

            let seams = VersionBumpingOAuthSeams::new(
                vault_locks_dir.clone(),
                vec![OAuthTokenBundle {
                    access_token: "ACCESS-HOP2".into(),
                    refresh_token: "REFRESH-2".into(),
                    expires_at: NOW + 7200,
                    device_id: "dev-11b".into(),
                    account_id: None,
                }],
            );
            seams.seed_bundle(
                OAUTH_PID,
                &OAuthTokenBundle {
                    access_token: "ACCESS-HOP1".into(),
                    refresh_token: "REFRESH-1".into(),
                    expires_at: NOW + 3600,
                    device_id: "dev-11b".into(),
                    account_id: None,
                },
            );

            let invalidated = Arc::new(AtomicUsize::new(0));
            let inv_cb = invalidated.clone();
            let seams_lookup = seams.clone();
            let post_factory = build_library_post_resolve_check_factory(
                store_path.clone(),
                target.clone(),
                true,
                None,
                Region::Cn,
                false,
                "remote_byok_config_changed_or_revoked",
                Some(Arc::new(move || {
                    inv_cb.fetch_add(1, Ordering::SeqCst);
                })),
                None,
                Some(Arc::new(move |_, _, id| {
                    oauth_token_get_with(seams_lookup.kc.as_ref(), id, OAuthStorageMode::Single)
                })),
            );
            let hop_counter = Arc::new(AtomicUsize::new(0));
            let hop_for_hook = hop_counter.clone();
            let locks_for_hook = vault_locks_dir.clone();
            let pre_send_hook: PreSendHook = Arc::new(move || {
                let hop = hop_for_hook.fetch_add(1, Ordering::SeqCst);
                let locks_dir = locks_for_hook.clone();
                Box::pin(async move {
                    if hop == 1 {
                        crate::secret_tauri::bump_credential_gate_epoch_cross_process_at_for_test(
                            &locks_dir,
                        )
                        .unwrap();
                    }
                })
            });

            let wiremock_base = format!("{}/v1", server.uri());
            let client: Arc<dyn LLMClient> = Arc::new(
                RefreshingLlmClient::new_with_checked_factory(
                    Arc::new(move |bearer, hop_check| {
                        Arc::new(
                            OpenAiCompatibleProvider::new_for_conversation(
                                bearer,
                                wiremock_base.clone(),
                                MODEL.to_string(),
                                "conv-oauth-11a",
                            )
                            .with_pre_send_check(hop_check)
                            .with_pre_send_hook(Some(pre_send_hook.clone())),
                        ) as Arc<dyn LLMClient>
                    }),
                    Arc::new(ProviderChatResolver {
                        providers: providers.clone(),
                        seams: Arc::new(seams),
                        provider_id: OAUTH_PID.to_string(),
                        is_oauth: true,
                        keyless_ok: false,
                        proxy_scope: kaya_core::net::proxy::ProxyScope::Models,
                    }),
                )
                .with_post_resolve_check_factory(Some(post_factory)),
            );

            let items = drive(&client).await;
            assert_eq!(items.len(), 1);
            assert!(
                matches!(&items[0], Err(LlmError::Api(msg)) if msg == "remote_byok_config_changed_or_revoked"),
                "Case A: 401 刷新捕获后外部 credential.gate-epoch 推进必须阻断发包: {items:?}"
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
            assert!(invalidated.load(Ordering::SeqCst) >= 1);
        }

        // Case B: 第一跳主动刷新并捕获新鲜票据 → 发包前外部推进 library.gate-epoch → 0 请求
        {
            provider_auth::auth_runtime().forget(OAUTH_PID);
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw("data: [DONE]\n\n", "text/event-stream"),
                )
                .mount(&server)
                .await;

            let seams = VersionBumpingOAuthSeams::new(
                vault_locks_dir,
                vec![OAuthTokenBundle {
                    access_token: "ACCESS-PROACTIVE-B".into(),
                    refresh_token: "REFRESH-B2".into(),
                    expires_at: NOW + 3600,
                    device_id: "dev-11c".into(),
                    account_id: None,
                }],
            );
            seams.seed_bundle(
                OAUTH_PID,
                &OAuthTokenBundle {
                    access_token: "ACCESS-EXPIRING-B".into(),
                    refresh_token: "REFRESH-B1".into(),
                    expires_at: NOW + 50,
                    device_id: "dev-11c".into(),
                    account_id: None,
                },
            );

            let invalidated = Arc::new(AtomicUsize::new(0));
            let inv_cb = invalidated.clone();
            let seams_lookup = seams.clone();
            let post_factory = build_library_post_resolve_check_factory(
                store_path.clone(),
                target,
                true,
                None,
                Region::Cn,
                false,
                "remote_byok_config_changed_or_revoked",
                Some(Arc::new(move || {
                    inv_cb.fetch_add(1, Ordering::SeqCst);
                })),
                None,
                Some(Arc::new(move |_, _, id| {
                    oauth_token_get_with(seams_lookup.kc.as_ref(), id, OAuthStorageMode::Single)
                })),
            );
            let store_for_hook = store_path.clone();
            let pre_send_hook: PreSendHook = Arc::new(move || {
                let sp = store_for_hook.clone();
                Box::pin(async move {
                    crate::model_library::bump_library_gate_epoch_cross_process_for_test(&sp)
                        .unwrap();
                })
            });

            let wiremock_base = format!("{}/v1", server.uri());
            let client: Arc<dyn LLMClient> = Arc::new(
                RefreshingLlmClient::new_with_checked_factory(
                    Arc::new(move |bearer, hop_check| {
                        Arc::new(
                            OpenAiCompatibleProvider::new_for_conversation(
                                bearer,
                                wiremock_base.clone(),
                                MODEL.to_string(),
                                "conv-oauth-11b",
                            )
                            .with_pre_send_check(hop_check)
                            .with_pre_send_hook(Some(pre_send_hook.clone())),
                        ) as Arc<dyn LLMClient>
                    }),
                    Arc::new(ProviderChatResolver {
                        providers,
                        seams: Arc::new(seams),
                        provider_id: OAUTH_PID.to_string(),
                        is_oauth: true,
                        keyless_ok: false,
                        proxy_scope: kaya_core::net::proxy::ProxyScope::Models,
                    }),
                )
                .with_post_resolve_check_factory(Some(post_factory)),
            );

            let items = drive(&client).await;
            assert_eq!(items.len(), 1);
            assert!(
                matches!(&items[0], Err(LlmError::Api(msg)) if msg == "remote_byok_config_changed_or_revoked"),
                "Case B: 主动刷新捕获后外部 library.gate-epoch 推进必须阻断发包: {items:?}"
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 0);
            assert!(invalidated.load(Ordering::SeqCst) >= 1);
        }
    }

    /// Test 3 (#11): 跨回合复用的缓存 `LibraryProvider` (`CurrentProviderClient`)：
    /// Turn 1 成功 → 回合间无关 Keychain 写入与无关模型库写入推进版本号与跨进程 gate-epoch →
    /// Turn 2 在同一缓存 client 上仍然成功（不永久投毒）→ 目标 provider 被删除后 Turn 3 干净失败且 0 HTTP 请求。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn cached_library_provider_survives_unrelated_writes_and_fails_on_target_revocation() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let server = MockServer::start().await;
        let sse_ok = "data: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"turn-ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer sk-cached-11"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse_ok, "text/event-stream"))
            .mount(&server)
            .await;

        let store_path = crate::model_library::store_path().unwrap();
        let vault_locks_dir = store_path.parent().unwrap().join("vault-locks");
        std::fs::create_dir_all(&vault_locks_dir).unwrap();

        let mut p1 = provider(None);
        p1.id = "p_00001103".into();
        p1.chat = Some(chat_ep(&format!("{}/v1", server.uri()), true));
        p1.openai = None;
        let write_lib = |providers: Vec<ModelProvider>| {
            let lib = crate::model_library::ModelLibraryV2 {
                version: 2,
                providers,
            };
            std::fs::write(&store_path, serde_json::to_string(&lib).unwrap()).unwrap();
        };
        write_lib(vec![p1.clone()]);

        let key_map = Arc::new(Mutex::new(HashMap::<String, String>::new()));
        key_map.lock().unwrap().insert(
            crate::model_library::api_key_name(&p1.id),
            "sk-cached-11".into(),
        );
        let seams = FakeSeams::new();
        seams.set_api_key(&p1.id, "sk-cached-11");

        let store_for_builder = store_path.clone();
        let key_map_for_builder = key_map.clone();
        let post_builder: PostResolveFactoryBuilder = Arc::new(move |target, is_oauth| {
            let km = key_map_for_builder.clone();
            build_library_post_resolve_check_factory(
                store_for_builder.clone(),
                target.clone(),
                is_oauth,
                None,
                Region::Cn,
                false,
                "remote_byok_config_changed_or_revoked",
                None,
                Some(Arc::new(move || {
                    Box::new(MemMapKeyStore { map: km.clone() })
                })),
                None,
            )
        });

        let session_check: PreSendCheck = Arc::new(|| Ok(()));
        let pid = p1.id.clone();
        let seams_for_resolve = seams.clone();
        let store_for_resolve = store_path.clone();
        let cached_client: Arc<dyn LLMClient> = Arc::new(
            CurrentProviderClient {
                session_id: "kaya-cached-lib-11".into(),
                resolve: Arc::new(move |session_id, pre_send_check| {
                    let pid = pid.clone();
                    let seams = seams_for_resolve.clone();
                    let store_path = store_for_resolve.clone();
                    let post_builder = post_builder.clone();
                    Box::pin(async move {
                        let providers = crate::model_library::read_providers(&store_path)?;
                        Ok(resolve_provider_chat_with_options(
                            &providers,
                            &pid,
                            MODEL,
                            seams,
                            None,
                            Some(&session_id),
                            kaya_core::net::proxy::ProxyScope::Models,
                            pre_send_check,
                            Some(post_builder),
                            None,
                        )
                        .await?
                        .client)
                    })
                }),
                pre_send_check: None,
            }
            .with_pre_send_check(Some(session_check)),
        );

        // Turn 1: 基线成功
        let items1 = drive(&cached_client).await;
        assert!(items1.iter().any(
            |it| matches!(it, Ok(StreamEvent::TextDelta { delta, .. }) if delta == "turn-ok")
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        // 回合间：无关 Keychain 写入 + 无关模型库编辑（新增另一条 provider P2 并推进跨进程 gate-epoch）
        crate::secret_tauri::bump_credential_dir_version_for_test(&vault_locks_dir);
        crate::secret_tauri::bump_credential_gate_epoch_cross_process_at_for_test(&vault_locks_dir)
            .unwrap();
        let mut p2 = provider(None);
        p2.id = "p_00001104".into();
        write_lib(vec![p1.clone(), p2.clone()]);
        crate::model_library::bump_library_gate_epoch_cross_process_for_test(&store_path).unwrap();

        // Turn 2: 同一缓存 LibraryProvider 必须正常成功，绝不被无关写入永久投毒
        let items2 = drive(&cached_client).await;
        assert!(
            items2.iter().any(
                |it| matches!(it, Ok(StreamEvent::TextDelta { delta, .. }) if delta == "turn-ok")
            ),
            "无关凭据/库写入后同一缓存 LibraryProvider 的 Turn 2 必须成功: {items2:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);

        // 删除目标 provider P1 → Turn 3 必须干净失败且 0 新增 HTTP 请求
        write_lib(vec![p2]);
        let (_tx, abort_rx) = tokio::sync::watch::channel(false);
        let req = ChatRequest {
            model: MODEL.to_string(),
            messages: vec![],
            tools: vec![],
            reasoning_model: None,
            thinking_enabled: false,
        };
        let err = match cached_client.stream_chat(req, abort_rx).await {
            Ok(_) => panic!("目标 provider 删除后 Turn 3 必须拒绝"),
            Err(err) => err,
        };
        assert!(
            matches!(&err, LlmError::Api(msg) if msg.starts_with("model_provider_not_found:")),
            "expected model_provider_not_found, got {err:?}"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            2,
            "目标 provider 删除后不得发出新的 HTTP 请求"
        );
    }

    /// 回归锁（#11）：进程内 `auth_runtime().cached_bundle` 温热时绝不得绕过权威 Keychain 复核：
    /// 1) 跨进程删除 Keychain（`Ok(None)`）→ 必须拒发且 0 HTTP 请求，且必须显式调用 `oauth_lookup`；
    /// 2) 跨进程替换 Keychain 为另一 token → 必须拒发且 0 HTTP 请求；
    /// 3) 仅在明确命中本进程降级持久化锚点且 Keychain 仍持原旧 token 时才允许使用内存新包；
    ///    一旦 Keychain 被删除或换发为第三方 token，立即 fail-closed 拒发且 0 新增 HTTP 请求。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn warm_oauth_cached_bundle_does_not_bypass_cross_process_keychain_delete_or_replace() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const OAUTH_PID: &str = "p_00001105";
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let _forget = RuntimeForgetGuard(OAUTH_PID.into());

        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("model_library.json");
        let mut p = provider(Some("oauth"));
        p.id = OAUTH_PID.into();
        let providers = vec![p];
        let lib = crate::model_library::ModelLibraryV2 {
            version: 2,
            providers: providers.clone(),
        };
        std::fs::write(&store_path, serde_json::to_string(&lib).unwrap()).unwrap();
        let target = resolve_chat_target(&providers, OAUTH_PID, MODEL).unwrap();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;

        let kc_slot: Arc<Mutex<Option<OAuthTokenBundle>>> = Arc::new(Mutex::new(None));
        let lookup_calls = Arc::new(AtomicUsize::new(0));
        let kc_for_lookup = kc_slot.clone();
        let calls_for_lookup = lookup_calls.clone();
        let invalidated = Arc::new(AtomicUsize::new(0));
        let inv_cb = invalidated.clone();
        let post_factory = build_library_post_resolve_check_factory(
            store_path.clone(),
            target.clone(),
            true,
            None,
            Region::Cn,
            false,
            "remote_byok_config_changed_or_revoked",
            Some(Arc::new(move || {
                inv_cb.fetch_add(1, Ordering::SeqCst);
            })),
            None,
            Some(Arc::new(move |_, _, _| {
                calls_for_lookup.fetch_add(1, Ordering::SeqCst);
                Ok(kc_for_lookup.lock().unwrap().clone())
            })),
        );

        let wiremock_base = format!("{}/v1", server.uri());
        let run_hop_with_bearer = |bearer: &str| {
            let base = wiremock_base.clone();
            let pf = post_factory.clone();
            let bearer_owned = bearer.to_string();
            async move {
                struct FixedResolver(String);
                impl ChatCredentialResolver for FixedResolver {
                    fn refreshable(&self) -> bool {
                        false
                    }
                    fn resolve<'a>(
                        &'a self,
                        _rejected: Option<&'a str>,
                    ) -> BoxFuture<'a, Result<String, String>> {
                        let b = self.0.clone();
                        Box::pin(async move { Ok(b) })
                    }
                    fn mark_rejected<'a>(&'a self, _rejected: &'a str) -> BoxFuture<'a, ()> {
                        Box::pin(async {})
                    }
                }
                let client: Arc<dyn LLMClient> = Arc::new(
                    RefreshingLlmClient::new_with_checked_factory(
                        Arc::new(move |b, hop_check| {
                            Arc::new(
                                OpenAiCompatibleProvider::new_for_conversation(
                                    b,
                                    base.clone(),
                                    MODEL.to_string(),
                                    "conv-oauth-warm-11",
                                )
                                .with_pre_send_check(hop_check),
                            ) as Arc<dyn LLMClient>
                        }),
                        Arc::new(FixedResolver(bearer_owned)),
                    )
                    .with_post_resolve_check_factory(Some(pf)),
                );
                drive(&client).await
            }
        };

        let runtime = provider_auth::auth_runtime();
        runtime.forget(OAUTH_PID);

        // Case 1: 内存 cached_bundle 温热持有 ACCESS-1，但 Keychain 已被跨进程删除 (Ok(None)) → 0 HTTP 请求
        runtime.store_bundle(OAUTH_PID, oauth_bundle("ACCESS-1"));
        *kc_slot.lock().unwrap() = None;
        let items1 = run_hop_with_bearer("ACCESS-1").await;
        assert!(
            matches!(&items1[0], Err(LlmError::Api(msg)) if msg == "remote_byok_config_changed_or_revoked"),
            "Case 1: 跨进程删除 Keychain 即使 cached_bundle 温热也必须阻断发包: {items1:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
        assert_eq!(
            lookup_calls.load(Ordering::SeqCst),
            1,
            "oauth_lookup 必须被实际调用，绝不得被 cached_bundle 短路"
        );

        // Case 2: 内存 cached_bundle 仍持 ACCESS-1，但 Keychain 已被跨进程替换为 ACCESS-OTHER → 0 HTTP 请求
        *kc_slot.lock().unwrap() = Some(oauth_bundle("ACCESS-OTHER"));
        let items2 = run_hop_with_bearer("ACCESS-1").await;
        assert!(
            matches!(&items2[0], Err(LlmError::Api(msg)) if msg == "remote_byok_config_changed_or_revoked"),
            "Case 2: 跨进程替换 Keychain 即使 cached_bundle 温热也必须阻断发包: {items2:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
        assert_eq!(lookup_calls.load(Ordering::SeqCst), 2);

        // Case 3: 合法降级持久化态（Keychain 仍持旧 ACCESS-OLD，本进程刷新后缓存持 ACCESS-DEGRADED）→ 允许发包；
        //         一旦外部删除或替换 Keychain，即使降级态也立刻 fail-closed 拒发。
        runtime.store_bundle(OAUTH_PID, oauth_bundle("ACCESS-DEGRADED"));
        runtime.mark_degraded_persist(OAUTH_PID, "ACCESS-OLD", "ACCESS-DEGRADED");
        *kc_slot.lock().unwrap() = Some(oauth_bundle("ACCESS-OLD"));
        let items3 = run_hop_with_bearer("ACCESS-DEGRADED").await;
        assert!(
            items3.iter().all(|it| it.is_ok()),
            "Case 3a: 命中本进程降级持久化锚点且 Keychain 仍为旧值时应放行: {items3:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert_eq!(lookup_calls.load(Ordering::SeqCst), 3);

        // Case 3b: 降级态期间外部把 Keychain 换发为 ACCESS-THIRD → 立即阻断，0 新增 HTTP 请求
        *kc_slot.lock().unwrap() = Some(oauth_bundle("ACCESS-THIRD"));
        let items3b = run_hop_with_bearer("ACCESS-DEGRADED").await;
        assert!(
            matches!(&items3b[0], Err(LlmError::Api(msg)) if msg == "remote_byok_config_changed_or_revoked"),
            "Case 3b: 降级态下外部替换 Keychain 必须立即阻断: {items3b:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        // Case 3c: 降级态期间外部删除 Keychain (Ok(None)) → 立即阻断，0 新增 HTTP 请求
        *kc_slot.lock().unwrap() = None;
        let items3c = run_hop_with_bearer("ACCESS-DEGRADED").await;
        assert!(
            matches!(&items3c[0], Err(LlmError::Api(msg)) if msg == "remote_byok_config_changed_or_revoked"),
            "Case 3c: 降级态下外部删除 Keychain 必须立即阻断: {items3c:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert!(invalidated.load(Ordering::SeqCst) >= 4);

        runtime.forget(OAUTH_PID);
    }
}
