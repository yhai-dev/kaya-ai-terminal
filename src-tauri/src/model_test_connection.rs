//! 供应商连通性自检(2026-10-20 批次一,spec §9;语义照 CC Switch
//! `stream_check.rs`:任何 HTTP 响应都算端点可达,**不验证凭据、不验证
//! 模型可用性**;与投影 / 熔断判定完全解耦)。
//!
//! 三段式同 `model_discovery`:blocking 准备(库 + keychain)→ 无锁 HTTP
//! (10s、禁 redirect、body ≤64KiB 读完即弃)→ **直接返回,不写库**。
//! app_log 只记 {provider_id, status, latency_ms} —— URL / key / body
//! 绝不进日志。
//!
//! 与 `model_library_fetch_models` 的分工:后者抓模型清单(要 2xx + 合法
//! body),本命令只问「端点能不能完成一次 HTTP round-trip」—— 401/403
//! 同样算「可达,凭据可能错」(status="auth")。改 base_url / key / 模型
//! 可用性请改用前者。
//!
//! 鉴权面:端点选择(`select_probe_endpoint`)、URL 拼装(`models_url`)
//! 直接复用 `model_discovery` 的既有实现(bare base 补 `/v1`、anthropic
//! 拼 `/v1/models` 去重都在那一处);OAuth bearer 经
//! `resolve_bearer_with_seams` 解析,且**传入本次读到的 provider 快照**
//! —— 白名单判定与即将请求的 base_url 必须同源(同 `model_discovery :628`
//! 纪律,防 TOCTOU 绕过白名单)。

use crate::model_discovery::{models_url, select_probe_endpoint, STATIC_CATALOG_ONLY_SENTINEL};
use crate::model_library::{
    clamp_sentinel_payload, provider_auth_kind, read_providers, ModelProvider,
};
use serde::Serialize;

/// response body 读取硬上限(spec §9:读完即弃、不解析;远小于 fetch 的
/// 2 MiB —— 头信息就够判可达)。
const MAX_TEST_BODY_BYTES: usize = 64 * 1024;

/// 单次探测 10 秒(spec §9;同 `model_discovery` 的 `MODEL_FETCH_TIMEOUT`)。
const TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// `model_provider_test_connection` 的返回(wire snake_case;命令恒
/// resolve 不 reject —— 失败语义全在 status / error 里,与
/// `model_usage_probe` 同契约)。
#[derive(Clone, Debug, Serialize)]
pub struct TestConnectionOutcome {
    /// "ok" | "auth" | "http_status" | "timeout" | "network" | "skipped_oauth"。
    pub status: String,
    /// TTFB 毫秒(ok / auth / http_status 时有值)。
    pub latency_ms: Option<u64>,
    /// 固定哨兵(model_fetch_* 复用族 / http_status:<code>);ok 与
    /// skipped_oauth 时为 None。
    pub error: Option<String>,
}

impl TestConnectionOutcome {
    pub fn ok(latency_ms: u64) -> Self {
        Self {
            status: "ok".to_string(),
            latency_ms: Some(latency_ms),
            error: None,
        }
    }

    /// 端点可达但凭据可能错(401/403)—— CC Switch `stream_check.rs` 语义。
    pub fn auth(latency_ms: u64) -> Self {
        Self {
            status: "auth".to_string(),
            latency_ms: Some(latency_ms),
            error: Some("model_fetch_auth".to_string()),
        }
    }

    /// 其余非 2xx/3xx/401/403 状态:上游 code 拼进 sentinel。
    pub fn http_status(latency_ms: u64, code: u16) -> Self {
        Self {
            status: "http_status".to_string(),
            latency_ms: Some(latency_ms),
            error: Some(format!("http_status:{code}")),
        }
    }

    /// `tokio::time::timeout` 命中。
    pub fn timeout() -> Self {
        Self {
            status: "timeout".to_string(),
            latency_ms: None,
            error: Some("model_fetch_timeout".to_string()),
        }
    }

    /// 传输错误(连接拒绝 / DNS / TLS 等)。超时不走这里 —— 预算由
    /// `tokio::time::timeout_at` 统一承担(见 `timeout`)。
    pub fn network() -> Self {
        Self {
            status: "network".to_string(),
            latency_ms: None,
            error: Some("model_fetch_network".to_string()),
        }
    }

    /// oauth provider 未登录 / 过期 —— 零网络直接返回。
    pub fn skipped_oauth() -> Self {
        Self {
            status: "skipped_oauth".to_string(),
            latency_ms: None,
            error: None,
        }
    }

    /// oauth 预检失败,但**原因不是「没登录」**(2026-10-21 final fix wave ·
    /// review I6):典型是 `oauth_endpoint_not_allowlisted`(端点不在供应商
    /// 官方白名单内)。这类失败**再登录也修不好** —— 若与「未登录」合并成
    /// 同一个空错误,UI 会显示「请先登录」,用户反复登录仍不见好(死循环)。
    /// 这里带上固定哨兵,前端按既有 reason 表显示可行动的文案。
    pub fn skipped_oauth_with_error(sentinel: &str) -> Self {
        Self {
            status: "skipped_oauth".to_string(),
            latency_ms: None,
            error: Some(sentinel.to_string()),
        }
    }

    /// 预检错误(无端点 / 非法 base_url / 远程缺 key / provider 不存在)——
    /// 零网络。`error` 复用 `model_fetch_*` 哨兵族(前端可复用
    /// `localizeFetchError` 的同一份 reason 映射);status 统一落
    /// "network"(语义:端点不可用 / 请求未发出),**不**落 "http_status"
    /// —— 那会让 UI 显示「端点可达,HTTP xxx」,与「根本没发请求」矛盾。
    pub fn preflight(sentinel: &str) -> Self {
        Self {
            status: "network".to_string(),
            latency_ms: None,
            error: Some(sentinel.to_string()),
        }
    }

    /// static-only provider(2026-10-28,OpenAI ChatGPT 订阅)的**中性跳过**:
    /// 该上游没有可依赖的 `/models` 目录契约,模型清单来自编译期静态目录 ——
    /// 猜路径只会换一个必然 404 的**假失败**(用户刚登录成功就看到红字)。
    ///
    /// 单独一态(不是 `network` / `http_status`):语义是「这条探测对本品不
    /// 适用」,前端显示中性说明而非失败。`error` 复用模型发现族的
    /// `model_fetch_static_catalog_only`(同一份 reason 文案)。
    pub fn skipped_static_catalog() -> Self {
        Self {
            status: "skipped_static_catalog".to_string(),
            latency_ms: None,
            error: Some(STATIC_CATALOG_ONLY_SENTINEL.to_string()),
        }
    }
}

/// HTTP status → (status_label, error_sentinel)。纯函数,便于单测。
/// 2xx/3xx → ok;401/403 → auth;其余 → http_status + `http_status:<code>`。
fn classify_status(code: u16) -> (&'static str, Option<String>) {
    match code {
        200..=399 => ("ok", None),
        401 | 403 => ("auth", None),
        _ => ("http_status", Some(format!("http_status:{code}"))),
    }
}

/// 请求鉴权形态(与 `model_discovery::FetchAuth` 同语义,独立一份以免
/// 把 fetch 内部的枚举暴露到本模块的公开面)。
enum TestAuth {
    /// chat/openai 无 key(本地 Ollama 类端点):不带 Authorization。
    None,
    /// openai/chat api_key,以及所有协议的 OAuth:`Authorization: Bearer`。
    Bearer(String),
    /// api_key + anthropic:`x-api-key` + `anthropic-version`。
    Anthropic(String),
}

/// 一次自检的请求计划(URL + 鉴权形态)。纯函数产物,便于单测。
struct TestPlan {
    url: reqwest::Url,
    auth: TestAuth,
}

/// 端点选择 + URL 拼装 + 凭据判定(**零网络**的预检段)。
///
/// 预检失败一律返回 `Err(TestConnectionOutcome)` —— 失败语义在 status /
/// error 里,命令恒 resolve。
fn plan(
    provider: &ModelProvider,
    api_key: Option<&str>,
    oauth_bearer: Option<&str>,
    oauth_error: Option<&str>,
) -> Result<TestPlan, TestConnectionOutcome> {
    let auth_kind = provider_auth_kind(provider);
    if auth_kind != "api_key" && auth_kind != "oauth" {
        // 未知 auth_kind(future enum)fail-closed:与 model_discovery 同口径。
        return Err(TestConnectionOutcome::preflight(
            "model_fetch_auth_unsupported",
        ));
    }
    // 2026-10-28(复审 Important #2):static-only provider(ChatGPT 订阅)没有
    // 可依赖的 `/models` 目录契约 —— **零网络**跳 probe,不猜路径。判据 =
    // 目录显式声明的上游形态(与 `model_discovery` 的同一道闸同源),与
    // 凭据 / 登录态无关:未登录也不能降级成 `skipped_oauth`(那会让用户以为
    // 「登录后就能测」)。
    //
    // 2026-10-28(第七轮 review M1):正常路径下已经轮不到这里 ——
    // `resolve_test_credential` 在解析 OAuth **之前**就短路了。这道闸保留为
    // 纯函数 `plan()` 的防御(判据同源,零成本)。
    if is_static_catalog_only(provider) {
        return Err(TestConnectionOutcome::skipped_static_catalog());
    }
    // OAuth provider 未登录 / 过期 → skipped_oauth 零网络(与自动抓取
    // 「oauth 未登录就跳过」同口径)。带哨兵的失败(端点未白名单等,
    // 2026-10-21 review I6)把哨兵带上 —— 「再登录也修不好」的原因不能
    // 显示成「请先登录」。
    let credential: Option<String> = match auth_kind {
        "oauth" => oauth_bearer
            .map(str::to_string)
            .filter(|t| !t.trim().is_empty()),
        _ => api_key.map(str::to_string).filter(|k| !k.trim().is_empty()),
    };
    if auth_kind == "oauth" && credential.is_none() {
        return Err(match oauth_error {
            Some(sentinel) => TestConnectionOutcome::skipped_oauth_with_error(sentinel),
            None => TestConnectionOutcome::skipped_oauth(),
        });
    }
    let (protocol, base_url) = select_probe_endpoint(provider)
        .ok_or_else(|| TestConnectionOutcome::preflight("model_fetch_no_endpoint"))?;
    let url = models_url(base_url, protocol)
        .map_err(|sentinel| TestConnectionOutcome::preflight(&sentinel))?;
    if credential.is_none() {
        // anthropic 与远程 chat/openai 缺 key 都在本地报固定错误,零网络;
        // 本地 chat/openai 端点(Ollama / vLLM)允许免 key 探测。
        let keyless_local_probe = matches!(protocol, "chat" | "openai")
            && kaya_core::llm::openai_compatible::is_local_base_url(base_url);
        if !keyless_local_probe {
            return Err(TestConnectionOutcome::preflight("model_fetch_missing_key"));
        }
    }
    let auth = match (auth_kind, protocol, credential) {
        ("api_key", "anthropic", Some(key)) => TestAuth::Anthropic(key),
        (_, _, Some(token)) => TestAuth::Bearer(token),
        (_, _, None) => TestAuth::None,
    };
    Ok(TestPlan { url, auth })
}

/// HTTP client:每次探测按当前代理运行态构造 + 禁 redirect(3xx 原样返回,
/// 判定为「端点可达」;不跟随 Location —— key 不会被带到第三方 host)。
/// 未启用代理时显式 Direct,运行态不可用 → Err(fail closed)。
fn client() -> Result<reqwest::Client, String> {
    kaya_core::net::proxy_reqwest::build_reqwest12_for(
        kaya_core::net::proxy::ProxyScope::Models,
        reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()),
    )
}

/// 读至多 `MAX_TEST_BODY_BYTES` 字节后丢弃;不等完整 body,任何读取
/// 失败(超时 / 截断)静默(spec §9:只看 status_code,不解析)。
async fn read_bounded_discard(mut response: reqwest::Response) {
    let mut read = 0usize;
    while let Ok(Some(chunk)) = response.chunk().await {
        read = read.saturating_add(chunk.len());
        if read >= MAX_TEST_BODY_BYTES {
            break;
        }
    }
}

/// 无锁 HTTP 段:整体 timeout 包裹;不读 body 内容,只看 status_code。
/// `timeout` 参数化(生产 10s;测试用更短值)。
///
/// **判定在 headers 到达时即刻完成**(CC Switch `stream_check.rs` 语义:
/// 任何 HTTP 响应都算端点可达)—— body 拖死不得把一个已应答的 200 改判
/// 成 `timeout`。body 读完即弃这一步被**剩余预算**兜底,失败 / 超时静默,
/// 判定已定不再改写。
async fn probe_endpoint(plan: TestPlan, timeout: std::time::Duration) -> TestConnectionOutcome {
    // 代理运行态不可用 → 既有 network 分类;不回显本地配置 / 凭据细节。
    let client = match client() {
        Ok(client) => client,
        Err(_) => return TestConnectionOutcome::network(),
    };
    let mut request = client
        .get(plan.url)
        .header(reqwest::header::ACCEPT, "application/json");
    match &plan.auth {
        TestAuth::None => {}
        TestAuth::Bearer(token) => {
            request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
        }
        TestAuth::Anthropic(token) => {
            request = request
                .header("x-api-key", token)
                .header("anthropic-version", "2023-06-01");
        }
    }
    let started = std::time::Instant::now();
    // 总体预算(connect + headers + body 读完即弃 共用这一条 deadline)。
    let deadline = tokio::time::Instant::now() + timeout;
    let sent = tokio::time::timeout_at(deadline, request.send()).await;
    let response = match sent {
        Ok(Ok(response)) => response,
        // 传输错误(连接拒绝 / DNS / TLS 等)→ network。client 不配 reqwest
        // 级超时,超时只可能来自上面那条 deadline(Err 分支)。
        Ok(Err(_e)) => return TestConnectionOutcome::network(),
        // 总超时(连 headers 都没等到)→ timeout。
        Err(_elapsed) => return TestConnectionOutcome::timeout(),
    };
    // headers 到了 → 立即判定(TTFB 即此刻量)。
    let latency_ms = started.elapsed().as_millis() as u64;
    let code = response.status().as_u16();
    let outcome = match classify_status(code) {
        ("ok", _) => TestConnectionOutcome::ok(latency_ms),
        ("auth", _) => TestConnectionOutcome::auth(latency_ms),
        _ => TestConnectionOutcome::http_status(latency_ms, code),
    };
    // body 读完即弃(≤64 KiB,不解析):在**剩余预算**内尽力读,失败 / 超时
    // 静默 —— 判定已定,body 不得改写它(2026-10-21 review Minor #2)。
    let _ = tokio::time::timeout_at(deadline, read_bounded_discard(response)).await;
    outcome
}

/// static-only provider(ChatGPT 订阅)判定 —— 在线发现与连通性自检共用
/// 同一判据(目录显式上游形态,与登录态无关)。
fn is_static_catalog_only(provider: &ModelProvider) -> bool {
    crate::model_library::provider_upstream_flavor(provider)
        == Some(kaya_core::catalog::UpstreamFlavor::ChatgptResponses)
}

/// 自检阶段的 OAuth 凭据解析(命令层阶段 1;`resolve` 是唯一会**联网**的
/// 接缝 —— token 临期时 `resolve_bearer_with_seams` 内部会 refresh)。
///
/// 返回 `(bearer, oauth_error)`:前者给 `plan()` 判凭据,后者只在「再登录
/// 也修不好」的哨兵(端点未白名单)时带上 wire(2026-10-21 review I6)。
///
/// 失败一律折成 `(None, None)`(命令层不冒泡错误):无凭据 / 瞬态失败都由
/// `plan()` 落 `skipped_oauth`,语义同既有。
async fn resolve_test_credential<F, Fut>(
    provider: &ModelProvider,
    resolve: F,
) -> Result<(Option<String>, Option<String>), TestConnectionOutcome>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<crate::provider_auth::ResolvedBearer, String>>,
{
    // 2026-10-28(第七轮 review M1):static-only provider(ChatGPT 订阅)在
    // **任何 OAuth 解析之前**短路 —— `resolve` 在本地 token 临期时会真的
    // refresh(`auth.openai.com`),而该 preset 的自检恒零网络。判定必须在
    // 这里(而不是只靠 `plan()` 的那道闸:那里排在解析之后)。
    if is_static_catalog_only(provider) {
        return Err(TestConnectionOutcome::skipped_static_catalog());
    }
    if provider_auth_kind(provider) != "oauth" {
        return Ok((None, None));
    }
    match resolve().await {
        Ok(resolved) if !resolved.token.trim().is_empty() => Ok((Some(resolved.token), None)),
        // 空 token(理论上不该发生)→ 同未登录处理。
        Ok(_) => Ok((None, None)),
        // 无凭据类(未登录 / 过期 / 端点未白名单)→ 只有「再登录也修不好」
        // 的端点未白名单带哨兵上 wire;其余显示通用「请先登录」。
        Err(sentinel) if crate::provider_auth::is_no_credential_sentinel(&sentinel) => {
            if sentinel == crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED {
                Ok((None, Some(sentinel)))
            } else {
                Ok((None, None))
            }
        }
        // 端点不在白名单 / refresh 瞬态失败(spec §9:自检不区分原因 →
        // 统一 skipped_oauth;凭据修复去 OAuth 卡)。
        Err(_) => Ok((None, None)),
    }
}

/// 连通性自检(spec §9):blocking 准备 → 无锁 HTTP → **直接返回,不写库**
/// (命令恒 resolve;失败语义全在 status / error 里,与 `model_usage_probe`
/// 同契约)。
#[tauri::command]
pub async fn model_provider_test_connection(
    state: tauri::State<'_, crate::auth_tauri::AuthState>,
    provider_id: String, // JS 顶层传 providerId(Tauri 默认 camelCase 映射)
) -> Result<TestConnectionOutcome, String> {
    let staging = state.staging.load(std::sync::atomic::Ordering::Relaxed);
    let region = state.region();

    // 阶段 1:blocking 读库快照;API Key 校验+读 key 在 get_for_provider 内持短锁。
    // 失败一律归**固定哨兵**(原始错误串不进 wire —— 前端按哨兵本地化,
    // 裸错误串会显示成「未知原因」)。
    let store = match crate::model_library::store_path() {
        Ok(store) => store,
        Err(_e) => {
            let outcome = TestConnectionOutcome::preflight("model_fetch_library_read_failed");
            log_outcome(&provider_id, &outcome).await;
            return Ok(outcome);
        }
    };
    let provider_id_for_blocking = provider_id.clone();
    let staging_for_blocking = staging;
    let region_for_blocking = region;
    let blocked = match tauri::async_runtime::spawn_blocking(
        move || -> Result<(ModelProvider, Option<String>), String> {
            let provider = read_providers(&store)
                .map_err(|_| "model_fetch_library_read_failed".to_string())?
                .into_iter()
                .find(|p| p.id == provider_id_for_blocking)
                .ok_or_else(|| {
                    // sentinel 插值钳制(同 model_library 的 M3 口径:IPC
                    // 入参无长度上限,超长串不进 toast / app_log)。
                    format!(
                        "model_provider_not_found:{}",
                        clamp_sentinel_payload(&provider_id_for_blocking)
                    )
                })?;
            let keys =
                crate::model_library::keychain_store(region_for_blocking, staging_for_blocking);
            // keychain 读失败(锁 / 权限 / 条目损坏)是**本地故障**,不是
            // 「没有 key」—— 但六态契约里没有独立槽位,统一归不可达 +
            // 固定哨兵(不把原始错误串透到 wire)。
            // oauth provider 的 `llm_api_key_<p_id>` 键恒不存在(凭据走
            // `resolve_bearer`,见下方),跳过这次 keychain 读(2026-10-21
            // review Minor)。
            let api_key = if provider_auth_kind(&provider) == "api_key" {
                keys.get_for_provider(&provider)
                    .map_err(|_| "model_fetch_keychain_failed".to_string())?
            } else {
                None
            };
            Ok((provider, api_key))
        },
    )
    .await
    {
        Ok(result) => result,
        // join 失败(阻塞段 panic 等)—— 同样恒 resolve,不把内部错误串上 wire。
        Err(_e) => {
            let outcome = TestConnectionOutcome::preflight("model_fetch_library_read_failed");
            log_outcome(&provider_id, &outcome).await;
            return Ok(outcome);
        }
    };
    // provider 不存在 → 「端点不可用」语义(status="network" + not-found
    // 哨兵),命令仍恒 resolve(前端 localizeFetchError 能本地化它)。
    let (provider, api_key) = match blocked {
        Ok(pair) => pair,
        Err(sentinel) => {
            let outcome = TestConnectionOutcome::preflight(&sentinel);
            log_outcome(&provider_id, &outcome).await;
            return Ok(outcome);
        }
    };

    // OAuth bearer 解析(同 model_discovery :628 纪律:用本次读到的
    // provider 实例,不让 resolver 内部再读一次库 —— 白名单判定与本次
    // 请求的 base_url 必须同源)。
    //
    // 失败分两类(2026-10-21 final fix wave · review I6):
    // - **「再登录也修不好」**(端点不在官方白名单)→ 把哨兵带上 wire,
    //   UI 显示精确文案;合并成「请先登录」会让用户陷入登录死循环;
    // - **真的没登录 / 已过期** → 通用「请先登录」(error 不带哨兵)。
    let (oauth_bearer, oauth_error) = match resolve_test_credential(&provider, || {
        crate::provider_auth::resolve_bearer_with_seams(
            region,
            staging,
            std::slice::from_ref(&provider),
            &provider.id,
            kaya_core::net::proxy::ProxyScope::Models,
            crate::provider_auth::ResolveMode::Automatic,
        )
    })
    .await
    {
        Ok(pair) => pair,
        Err(outcome) => {
            log_outcome(&provider_id, &outcome).await;
            return Ok(outcome);
        }
    };

    // 阶段 1.5:预检(端点选择 + URL 拼装 + 凭据判定)—— 零网络。
    let request_plan = match plan(
        &provider,
        api_key.as_deref(),
        oauth_bearer.as_deref(),
        oauth_error.as_deref(),
    ) {
        Ok(request_plan) => request_plan,
        Err(outcome) => {
            log_outcome(&provider_id, &outcome).await;
            return Ok(outcome);
        }
    };

    // 阶段 2:无锁 HTTP。
    let outcome = probe_endpoint(request_plan, TEST_TIMEOUT).await;

    // 阶段 3:app_log 一条 {event, provider_id, status, latency_ms}。
    log_outcome(&provider_id, &outcome).await;
    Ok(outcome)
}

/// app_log 落盘:只记 provider_id(钳制)+ status + latency_ms + 固定哨兵;
/// **URL / key / body 绝不进日志**。
async fn log_outcome(provider_id: &str, outcome: &TestConnectionOutcome) {
    let level = if outcome.status == "ok" || outcome.status == "auth" {
        "info"
    } else {
        "warn"
    };
    let payload = serde_json::json!({
        "event": "model_provider_test_connection",
        "provider_id": clamp_sentinel_payload(provider_id),
        "status": outcome.status,
        "latency_ms": outcome.latency_ms,
        "error": outcome.error,
    });
    let _ = kaya_core::app_log::io::append_line("model_provider_test", level, payload).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_library::{ChatEndpointV2, ProviderEndpointV2};

    /// 出口 client 在测试进程里默认读到 `Loading`(fail closed),这里在
    /// 独占锁下固定为 Direct,并与其他 mutator 测试串行。
    async fn probe_for_test(plan: TestPlan, timeout: std::time::Duration) -> TestConnectionOutcome {
        let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        probe_endpoint(plan, timeout).await
    }

    #[test]
    fn classify_status_maps_well_known_codes() {
        // 200/302 → ok(可达);401/403 → auth;500 → http_status:500。
        assert_eq!(classify_status(200), ("ok", None));
        assert_eq!(classify_status(204), ("ok", None));
        assert_eq!(classify_status(299), ("ok", None));
        // CC Switch `stream_check.rs` 语义:任何 HTTP 响应都算可达,3xx
        // 视为 ok(端点活着;redirect 是配置层问题,不是可达性问题)。
        assert_eq!(classify_status(301), ("ok", None));
        assert_eq!(classify_status(302), ("ok", None));
        assert_eq!(classify_status(304), ("ok", None));
        assert_eq!(classify_status(308), ("ok", None));
        // 401/403 → auth(端点可达,凭据可能错)。
        assert_eq!(classify_status(401), ("auth", None));
        assert_eq!(classify_status(403), ("auth", None));
        // 其他 → http_status:<code>。
        assert_eq!(
            classify_status(500),
            ("http_status", Some("http_status:500".to_string()))
        );
        assert_eq!(
            classify_status(429),
            ("http_status", Some("http_status:429".to_string()))
        );
    }

    #[test]
    fn test_connection_outcome_serde_uses_snake_case_keys() {
        // wire 形状 = status / latency_ms / error 三个 snake_case 字段
        // (与 model_usage_probe / model_library_fetch_models 同款)。
        let outcome = TestConnectionOutcome::ok(123);
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(json["status"], "ok");
        assert_eq!(json["latency_ms"], 123);
        assert!(json["error"].is_null(), "ok 时 error 为 null");

        let outcome = TestConnectionOutcome::skipped_oauth();
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(json["status"], "skipped_oauth");
        assert!(json["latency_ms"].is_null());
        assert!(json["error"].is_null());

        let outcome = TestConnectionOutcome::http_status(456, 503);
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(json["status"], "http_status");
        assert_eq!(json["latency_ms"], 456);
        assert_eq!(json["error"], "http_status:503");
    }

    #[test]
    fn select_probe_endpoint_prefers_chat_then_openai_then_anthropic() {
        let mut provider = make_provider(
            "https://example.com/v1",
            "https://anthropic.example.com",
            "https://openai.example.com/v1",
        );
        let (proto, base) = select_probe_endpoint(&provider).unwrap();
        assert_eq!(proto, "chat");
        assert_eq!(base, "https://example.com/v1");

        provider.chat.as_mut().unwrap().enabled = false;
        let (proto, _) = select_probe_endpoint(&provider).unwrap();
        assert_eq!(proto, "openai");

        provider.openai.as_mut().unwrap().enabled = false;
        let (proto, base) = select_probe_endpoint(&provider).unwrap();
        assert_eq!(proto, "anthropic");
        assert_eq!(base, "https://anthropic.example.com");
    }

    /// 2026-10-28(复审 Important #2):**static-only provider(ChatGPT 订阅)
    /// 的连通性自检必须零网络** —— 该上游没有可依赖的 `/models` 目录契约,
    /// 猜路径只会换一个必然 404 的假失败(且在用户刚登录成功时显示)。
    /// 返回中性的 `skipped_static_catalog`(不是 network / http_status)。
    #[test]
    fn static_only_provider_test_connection_is_zero_network() {
        let mut provider = make_provider(
            "https://chatgpt.com/backend-api/codex",
            "https://chatgpt.com/backend-api/codex",
            "https://chatgpt.com/backend-api/codex",
        );
        provider.preset_id = Some("openai-chatgpt".to_string());
        provider.auth_kind = Some("oauth".to_string());
        // 已登录(有 bearer):仍然跳过 —— 判据是上游形态,不是凭据。
        let err = plan(&provider, None, Some("bearer-token"), None)
            .err()
            .expect("static-only provider 不得构造探测请求");
        assert_eq!(err.status, "skipped_static_catalog");
        assert_eq!(
            err.error.as_deref(),
            Some("model_fetch_static_catalog_only"),
            "错误码复用模型发现族,前端同一份 reason 映射"
        );
        assert!(err.latency_ms.is_none(), "零网络 → 无延迟");
        // 未登录时同样是 static-only(优先于 skipped_oauth:与凭据无关)。
        let err = plan(&provider, None, None, Some("oauth_not_logged_in"))
            .err()
            .expect("未登录也不得降级成 skipped_oauth");
        assert_eq!(err.status, "skipped_static_catalog");
        // 普通 provider(同端点但不是该 preset)不受影响 —— 仍按端点探测。
        let mut plain = provider.clone();
        plain.preset_id = Some("openai".to_string());
        plain.auth_kind = Some("api_key".to_string());
        let planned = plan(&plain, Some("sk-key"), None, None).expect("普通 provider 必须可探测");
        assert!(planned.url.as_str().contains("/models"));
    }

    /// 2026-10-28(第七轮 review M1):static-only provider(ChatGPT 订阅)的
    /// 连通性自检**恒零网络** —— 判定必须在**任何 OAuth 解析之前**。
    /// `plan()` 里的同一道闸排在 `resolve_bearer_with_seams` 之后,而那次
    /// 解析在本地 token 临期时会真的换一次 `auth.openai.com` 的 refresh。
    /// 这里用注入的 resolver 计数证明「没进去」。
    #[tokio::test]
    async fn static_only_never_enters_oauth_resolver() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        fn counting_resolver(
            calls: Arc<AtomicUsize>,
        ) -> impl FnOnce() -> std::future::Ready<Result<crate::provider_auth::ResolvedBearer, String>>
        {
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(crate::provider_auth::ResolvedBearer {
                    token: "refreshed-token".to_string(),
                    account_id: Some("acct-1".to_string()),
                }))
            }
        }

        let mut chatgpt = make_provider(
            "https://chatgpt.com/backend-api/codex",
            "https://chatgpt.com/backend-api/codex",
            "https://chatgpt.com/backend-api/codex",
        );
        chatgpt.preset_id = Some("openai-chatgpt".to_string());
        chatgpt.auth_kind = Some("oauth".to_string());
        let calls = Arc::new(AtomicUsize::new(0));
        let outcome = resolve_test_credential(&chatgpt, counting_resolver(Arc::clone(&calls)))
            .await
            .err()
            .expect("static-only 必须直接交卷(skipped_static_catalog)");
        assert_eq!(outcome.status, "skipped_static_catalog");
        assert_eq!(
            outcome.error.as_deref(),
            Some("model_fetch_static_catalog_only")
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "static-only 不得进入 bearer resolver(临期 token 会 refresh 打网络)"
        );

        // 其它 OAuth provider:照常解析(行为不变)。
        let mut kimi = make_provider(
            "https://api.kimi.com/coding/v1",
            "https://api.kimi.com/coding",
            "https://api.kimi.com/coding/v1",
        );
        kimi.preset_id = Some("kimi-code-plan-cn".to_string());
        kimi.auth_kind = Some("oauth".to_string());
        let calls = Arc::new(AtomicUsize::new(0));
        let (bearer, error) = resolve_test_credential(&kimi, counting_resolver(Arc::clone(&calls)))
            .await
            .expect("非 static-only 必须解析");
        assert_eq!(bearer.as_deref(), Some("refreshed-token"));
        assert!(error.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 端点未白名单(「再登录也修不好」)→ 哨兵上 wire(review I6 语义)。
        let (bearer, error) = resolve_test_credential(&kimi, || {
            std::future::ready(Err(
                crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED.to_string()
            ))
        })
        .await
        .expect("哨兵映射不算预检失败");
        assert!(bearer.is_none());
        assert_eq!(
            error.as_deref(),
            Some(crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED)
        );
        // 未登录 / 瞬态失败 → (None, None),交 plan() 落 skipped_oauth。
        for sentinel in ["oauth_not_logged_in", "oauth_refresh_failed"] {
            let (bearer, error) = resolve_test_credential(&kimi, move || {
                std::future::ready(Err(sentinel.to_string()))
            })
            .await
            .expect("无凭据 / 瞬态失败都不冒泡");
            assert!(bearer.is_none() && error.is_none(), "{sentinel}");
        }

        // api_key provider:不进 resolver(恒 (None, None))。
        let mut api_key = make_provider(
            "https://api.deepseek.com",
            "https://api.deepseek.com/anthropic",
            "https://api.deepseek.com/v1",
        );
        api_key.auth_kind = Some("api_key".to_string());
        let calls = Arc::new(AtomicUsize::new(0));
        let (bearer, error) =
            resolve_test_credential(&api_key, counting_resolver(Arc::clone(&calls)))
                .await
                .expect("api_key 路径恒成功");
        assert!(bearer.is_none() && error.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn models_url_for_anthropic_appends_v1_models_only_once() {
        // bare base → /v1/models;已 /v1 结尾不再加。
        assert_eq!(
            models_url("https://api.example.com", "anthropic")
                .unwrap()
                .as_str(),
            "https://api.example.com/v1/models"
        );
        assert_eq!(
            models_url("https://api.example.com/v1", "anthropic")
                .unwrap()
                .as_str(),
            "https://api.example.com/v1/models"
        );
    }

    #[test]
    fn plan_rejects_missing_endpoint_and_missing_key_without_network() {
        // 无启用端点 → model_fetch_no_endpoint 哨兵,零网络。
        let mut provider = make_provider("", "", "");
        provider.chat = None;
        provider.openai = None;
        provider.anthropic = None;
        let err = plan(&provider, Some("sk-x"), None, None).err().unwrap();
        assert_eq!(err.status, "network");
        assert_eq!(err.error.as_deref(), Some("model_fetch_no_endpoint"));

        // 远程端点缺 key → model_fetch_missing_key 哨兵,零网络。
        let provider = make_provider("https://remote.example.com/v1", "", "");
        let err = plan(&provider, None, None, None).err().unwrap();
        assert_eq!(err.status, "network");
        assert_eq!(err.error.as_deref(), Some("model_fetch_missing_key"));
    }

    #[test]
    fn plan_allows_keyless_local_endpoint_and_uses_bearer_for_remote() {
        // 本地端点(Ollama)免 key → 无 Authorization 头。
        let provider = make_provider("http://127.0.0.1:11434/v1", "", "");
        let local_plan = plan(&provider, None, None, None).unwrap();
        assert_eq!(local_plan.url.as_str(), "http://127.0.0.1:11434/v1/models");
        assert!(matches!(local_plan.auth, TestAuth::None));

        // 远程 + key → Bearer。
        let provider = make_provider("https://remote.example.com/v1", "", "");
        let remote_plan = plan(&provider, Some("sk-x"), None, None).unwrap();
        assert!(matches!(remote_plan.auth, TestAuth::Bearer(ref t) if t == "sk-x"));
    }

    #[test]
    fn plan_uses_anthropic_headers_for_api_key_and_bearer_for_oauth() {
        // api_key + anthropic → x-api-key + anthropic-version。
        let mut provider = make_provider("", "https://api.example.com", "");
        provider.chat = None;
        provider.openai = None;
        let anthropic_plan = plan(&provider, Some("sk-a"), None, None).unwrap();
        assert_eq!(
            anthropic_plan.url.as_str(),
            "https://api.example.com/v1/models"
        );
        assert!(matches!(anthropic_plan.auth, TestAuth::Anthropic(ref t) if t == "sk-a"));

        // oauth + anthropic → 仍是 Bearer(不得把 access token 塞进
        // x-api-key)。
        let mut provider = make_provider("", "https://api.example.com", "");
        provider.chat = None;
        provider.openai = None;
        provider.auth_kind = Some("oauth".to_string());
        let oauth_plan = plan(&provider, None, Some("oauth-token"), None).unwrap();
        assert!(matches!(oauth_plan.auth, TestAuth::Bearer(ref t) if t == "oauth-token"));
    }

    #[test]
    fn plan_returns_skipped_oauth_when_oauth_credential_missing() {
        // oauth provider 未登录 → skipped_oauth 零网络。
        let mut provider = make_provider("https://api.kimi.com/coding/v1", "", "");
        provider.auth_kind = Some("oauth".to_string());
        let err = plan(&provider, None, None, None).err().unwrap();
        assert_eq!(err.status, "skipped_oauth");
        assert!(err.error.is_none());
        assert!(err.latency_ms.is_none());
    }

    /// 2026-10-21(final fix wave · review I6):「端点不在白名单」必须**带
    /// 哨兵**上 wire —— 再登录也修不好,显示成「请先登录」会让用户陷入
    /// 登录死循环。
    #[test]
    fn plan_carries_oauth_allowlist_sentinel_on_skipped_oauth() {
        let mut provider = make_provider("https://api.kimi.com/coding/v1", "", "");
        provider.auth_kind = Some("oauth".to_string());
        let err = plan(
            &provider,
            None,
            None,
            Some(crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED),
        )
        .err()
        .unwrap();
        assert_eq!(err.status, "skipped_oauth");
        assert_eq!(
            err.error.as_deref(),
            Some(crate::provider_auth::OAUTH_ENDPOINT_NOT_ALLOWLISTED),
            "端点未白名单的哨兵必须上 wire(前端按既有 reason 表本地化)"
        );
        assert!(err.latency_ms.is_none());
    }

    #[test]
    fn preflight_outcome_uses_model_fetch_sentinel_family() {
        // 无端点 / 远程缺 key → 零网络,复用 model_fetch_* 哨兵(前端映射
        // 到 i18n noEndpoint / missingKey)。
        let outcome = TestConnectionOutcome::preflight("model_fetch_no_endpoint");
        assert_eq!(outcome.status, "network");
        assert_eq!(outcome.error.as_deref(), Some("model_fetch_no_endpoint"));
        assert!(outcome.latency_ms.is_none());

        let outcome = TestConnectionOutcome::preflight("model_fetch_missing_key");
        assert_eq!(outcome.status, "network");
        assert_eq!(outcome.error.as_deref(), Some("model_fetch_missing_key"));

        let outcome = TestConnectionOutcome::preflight("model_fetch_invalid_base_url");
        assert_eq!(outcome.status, "network");
        assert_eq!(
            outcome.error.as_deref(),
            Some("model_fetch_invalid_base_url")
        );
    }

    fn make_provider(chat: &str, anthropic: &str, openai: &str) -> ModelProvider {
        ModelProvider {
            id: "p_t1".to_string(),
            name: "test".to_string(),
            preset_id: None,
            chat: Some(ChatEndpointV2 {
                base_url: chat.to_string(),
                reasoning_model: None,
                thinking: "auto".to_string(),
                max_context_messages: None,
                enabled: true,
            }),
            anthropic: Some(ProviderEndpointV2 {
                base_url: anthropic.to_string(),
                wire: "anthropic".to_string(),
                enabled: true,
            }),
            openai: Some(ProviderEndpointV2 {
                base_url: openai.to_string(),
                wire: "openai".to_string(),
                enabled: true,
            }),
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: std::collections::BTreeMap::new(),
        }
    }

    // ── HTTP 段(wiremock)───────────────────────────────────────────────
    //
    // 判定表锁死:2xx/3xx → ok;401/403 → auth;其余 → http_status:<code>;
    // 超时 → timeout;传输失败 → network。**任何 HTTP 响应都算端点可达**
    // (CC Switch `stream_check.rs` 语义)—— 本命令不验证凭据 / 模型。

    fn local_provider(base_url: &str) -> ModelProvider {
        let mut provider = make_provider(base_url, "", "");
        provider.chat.as_mut().unwrap().base_url = base_url.to_string();
        provider
    }

    #[tokio::test]
    async fn http_2xx_is_ok_with_latency() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"data":[]}"#))
            .expect(1)
            .mount(&server)
            .await;
        let provider = local_provider(&format!("{}/v1", server.uri()));
        let request_plan = plan(&provider, None, None, None).unwrap();
        let outcome = probe_for_test(request_plan, std::time::Duration::from_secs(5)).await;

        assert_eq!(outcome.status, "ok");
        assert!(outcome.error.is_none());
        assert!(outcome.latency_ms.is_some());
        server.verify().await;
    }

    #[tokio::test]
    async fn http_401_and_403_are_auth_but_still_reachable() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for code in [401, 403] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .respond_with(ResponseTemplate::new(code).set_body_string("denied"))
                .expect(1)
                .mount(&server)
                .await;
            let provider = local_provider(&format!("{}/v1", server.uri()));
            let request_plan = plan(&provider, Some("sk-test"), None, None).unwrap();
            let outcome = probe_for_test(request_plan, std::time::Duration::from_secs(5)).await;

            // 端点可达(请求确实发出)但凭据可能错。
            assert_eq!(outcome.status, "auth", "HTTP {code}");
            assert_eq!(outcome.error.as_deref(), Some("model_fetch_auth"));
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1, "HTTP {code}: 必须真发请求");
            server.verify().await;
        }
    }

    /// 2026-10-22(台账 #121 Windows flake):localhost wiremock 在本机偶发
    /// 传输错误(PR #121 的 Windows test-rust leg 中过一次,rerun 即绿)——
    /// 那是 loopback 建连抖动,不是分类结果。这里只对「传输层没拿到任何
    /// HTTP 响应」(status = network)做**有限重试**,断言本身不放宽:
    /// 最终仍必须落在 `http_status` + `http_status:503`。
    #[tokio::test]
    async fn http_5xx_is_http_status_with_code_in_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // 不钉请求次数(重试会多发请求);「请求真的到达」由末尾断言。
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
            .mount(&server)
            .await;
        let provider = local_provider(&format!("{}/v1", server.uri()));

        let mut last = None;
        for _ in 0..4 {
            let request_plan = plan(&provider, None, None, None).unwrap();
            let attempt = probe_for_test(request_plan, std::time::Duration::from_secs(5)).await;
            let transport_flake = attempt.status == "network";
            last = Some(attempt);
            if !transport_flake {
                break;
            }
        }
        let outcome = last.expect("至少探测一次");

        assert_eq!(
            outcome.status, "http_status",
            "重试后仍必须是 HTTP 状态分类,不得停在传输错误"
        );
        assert_eq!(outcome.error.as_deref(), Some("http_status:503"));
        assert!(outcome.latency_ms.is_some());
        let requests = server.received_requests().await.unwrap();
        assert!(!requests.is_empty(), "请求必须真的到达 mock server");
        server.verify().await;
    }

    #[tokio::test]
    async fn http_3xx_is_ok_and_redirect_is_not_followed() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/elsewhere"))
            .expect(1)
            .mount(&server)
            .await;
        let provider = local_provider(&format!("{}/v1", server.uri()));
        let request_plan = plan(&provider, None, None, None).unwrap();
        let outcome = probe_for_test(request_plan, std::time::Duration::from_secs(5)).await;

        // 3xx = 端点可达(CC Switch 语义)。
        assert_eq!(outcome.status, "ok");
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "禁 redirect:不得跟随 Location 再发请求");
        server.verify().await;
    }

    #[tokio::test]
    async fn slow_response_is_timeout() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("late")
                    .set_delay(std::time::Duration::from_millis(500)),
            )
            .mount(&server)
            .await;
        let provider = local_provider(&format!("{}/v1", server.uri()));
        let request_plan = plan(&provider, None, None, None).unwrap();
        let outcome = probe_for_test(request_plan, std::time::Duration::from_millis(50)).await;

        assert_eq!(outcome.status, "timeout");
        assert_eq!(outcome.error.as_deref(), Some("model_fetch_timeout"));
    }

    /// 2026-10-21 review Minor #2:headers 到了就是「可达」—— body 卡死
    /// 不得把一个已应答的 200 改判成 timeout(CC Switch `stream_check.rs`
    /// 语义:任何 HTTP 响应都算端点可达)。裸 TCP 服务器只写 status line +
    /// headers,body 永不发。
    #[tokio::test]
    async fn stalled_body_after_200_headers_is_still_ok() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request).await;
            // 只发 headers(声明 1 MB body 但永不发 body)→ headers 到达,
            // body 永久卡住。
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nContent-Type: application/json\r\n\r\n",
                )
                .await;
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        });
        let provider = local_provider(&format!("http://{address}/v1"));
        let request_plan = plan(&provider, None, None, None).unwrap();

        let outcome = probe_for_test(request_plan, std::time::Duration::from_millis(300)).await;

        // 端点确实应答了(200 headers 到了)→ 判定必须是 ok,不是 timeout。
        assert_eq!(outcome.status, "ok");
        assert!(outcome.latency_ms.is_some());
        assert!(outcome.error.is_none());
        server.abort();
    }

    #[tokio::test]
    async fn connection_refused_is_network() {
        let provider = local_provider("http://127.0.0.1:1/v1");
        let request_plan = plan(&provider, None, None, None).unwrap();
        let outcome = probe_for_test(request_plan, std::time::Duration::from_secs(5)).await;

        assert_eq!(outcome.status, "network");
        assert_eq!(outcome.error.as_deref(), Some("model_fetch_network"));
    }

    #[tokio::test]
    async fn bearer_header_is_sent_for_remote_key_endpoints() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer sk-wiremock"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        // 远程端点(非 loopback → 需 key)。用 wiremock 的 host(127.0.0.1)
        // 会命中「本地免 key」,这里只断言 header 注入路径:直接构造
        // TestPlan 绕过本地判定。
        let request_plan = TestPlan {
            url: models_url(&format!("{}/v1", server.uri()), "openai").unwrap(),
            auth: TestAuth::Bearer("sk-wiremock".to_string()),
        };
        let outcome = probe_for_test(request_plan, std::time::Duration::from_secs(5)).await;
        assert_eq!(outcome.status, "ok");
        server.verify().await;
    }
}
