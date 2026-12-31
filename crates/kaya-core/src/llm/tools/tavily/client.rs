// crates/kaya-core/src/llm/tools/tavily/client.rs

use std::time::Duration;

use reqwest::StatusCode;
use serde::{de::DeserializeOwned, Serialize};

use super::error::TavilyError;

pub const TAVILY_BASE_URL: &str = "https://api.tavily.com";

/// 429 退避的下限/上限(review W3,2026-08-31):retry-after 缺失时等 2s;
/// 服务端给再长也封顶 30s —— 工具调用挂在 agent loop 里,无限等待会把
/// 整轮对话卡死,封顶后仍失败就把 RateLimited 原样还给模型。
const RATE_LIMIT_DEFAULT_WAIT: Duration = Duration::from_secs(2);
const RATE_LIMIT_MAX_WAIT: Duration = Duration::from_secs(30);

/// 429 重试前的实际等待时长:缺省 2s,封顶 30s。纯函数便于单测。
fn retry_after_wait(retry_after: Option<Duration>) -> Duration {
    retry_after
        .unwrap_or(RATE_LIMIT_DEFAULT_WAIT)
        .min(RATE_LIMIT_MAX_WAIT)
}

/// 等 abort 信号落地(review R2 W3,2026-08-31;agent.rs `wait_for_abort`
/// 的 tavily 本地副本 —— agent.rs 那个是私有的,跨模块复用会把它拽进
/// 公开 API,这里按同模式写一个小 helper,不改 agent.rs)。
/// fast-path:进入 select 前 abort 已按下(`borrow()` 是松弛读,无 await);
/// slow-path:`changed()` cancel-safe,select 另一臂胜出 drop 本 future
/// 不丢通知。配合 biased select 使用,abort 臂优先于退避 sleep。
///
/// 2026-09-01 修复:sender 全部 drop(测试 `dummy_abort_rx` 即此形态)
/// 时 `changed()` 立即返回 Err —— 若把它当 abort 落定,biased select
/// 会让所有正常调用恒返回 Aborted。drop ≠ abort,改为永久挂起,
/// 把执行权还给 select 另一臂。
pub(crate) async fn wait_for_abort(mut abort_rx: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *abort_rx.borrow_and_update() {
            return;
        }
        if abort_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

pub struct TavilyClient {
    http: reqwest::Client,
    base_url: String,
    /// 构造时应用级代理运行态的 generation。代理设置变更会提升全局
    /// generation;持有旧 client 的调用方据此重建,避免继续走已失效的
    /// 代理(或继续直连)。
    proxy_generation: u64,
}

/// 代理感知 HTTP client —— 所有 Tavily client(生产 `new()` / 测试
/// `with_base_url()` / 代理代次刷新)共用这一个出口,禁止旁路构造。
fn build_http() -> Result<reqwest::Client, String> {
    // 应用级代理(2026-10-30):统一交给代理感知构造器。
    // - 未启用代理:显式 Direct(不读 HTTP(S)_PROXY 环境变量);
    // - 已启用:全部出口经用户配置的代理;
    // - 运行态不可用 / 配置损坏:Err,fail closed,绝不静默直连。
    crate::net::proxy_reqwest::build_reqwest12_for(
        crate::net::proxy::ProxyScope::Search,
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .user_agent(concat!("kaya/", env!("CARGO_PKG_VERSION"))),
    )
    .map_err(|_| crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string())
}

impl TavilyClient {
    pub fn new() -> Result<Self, String> {
        Self::with_base_url_and_generation(TAVILY_BASE_URL, crate::net::proxy::generation())
    }

    /// 测试专用构造器 —— 允许把 Tavily 客户端指向任意 base URL(wiremock 等)。
    /// 生产代码全部走 `new()`(锁定 `TAVILY_BASE_URL` 常量);只在 cfg(test)
    /// 暴露,避免污染公开 API 表面。
    #[cfg(test)]
    pub fn with_base_url(base_url: impl Into<String>) -> Result<Self, String> {
        Self::with_base_url_and_generation(base_url, crate::net::proxy::generation())
    }

    fn with_base_url_and_generation(
        base_url: impl Into<String>,
        proxy_generation: u64,
    ) -> Result<Self, String> {
        Ok(Self {
            http: build_http()?,
            base_url: base_url.into(),
            proxy_generation,
        })
    }

    /// 当前 client 构造时记录的应用级代理代次。
    pub fn proxy_generation(&self) -> u64 {
        self.proxy_generation
    }

    /// 当前 client 是否对应当前代理运行态(代次一致)。
    pub fn is_current_for_proxy(&self) -> bool {
        self.proxy_generation == crate::net::proxy::generation()
    }

    /// 以当前代理运行态重建同一 base URL 的 client。
    pub fn refreshed_for_proxy(&self) -> Result<Self, String> {
        Self::with_base_url_and_generation(self.base_url.clone(), crate::net::proxy::generation())
    }

    /// 把相对路径("/search" 等)拼成完整 URL。production 锁定 TAVILY_BASE_URL;
    /// 测试用 `with_base_url` 后返回的 client 自带任意 base,这条用来给
    /// `TavilySearchTool::execute` / `TavilyExtractTool::execute` 算 URL 时使用。
    pub fn url_for(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// 单次 POST（不重试）— 公开给测试 + 内部使用
    pub async fn post_json<Req, Resp>(&self, url: &str, body: &Req) -> Result<Resp, TavilyError>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
    {
        // 工具表可以整回合持旧Arc;每个实际attempt(包括退避后重试)都
        // 复验代次。只有已发出的HTTP响应可以沿旧client继续完成。
        let http = if self.is_current_for_proxy() {
            self.http.clone()
        } else {
            build_http().map_err(TavilyError::Network)?
        };
        let resp = http
            .post(url)
            .json(body)
            .send()
            .await
            .map_err(|e| TavilyError::Network(e.to_string()))?;
        self.parse_response(resp).await
    }

    /// POST + 可恢复错误重试一次(429 按 retry-after 退避;5xx / 网络类 500ms)
    ///
    /// 退避期间的 abort 不在本层挂(review R2 W3,2026-08-31):由 tool 层
    /// (search.rs / extract.rs 的 `execute`)用 biased `tokio::select!` 把
    /// 本方法整体与 abort 通道 race —— abort 胜出时 drop 本 future,退避
    /// sleep 与在途 reqwest 请求随之一起取消(与 agent.rs 握手期的
    /// "drop the future" 取消策略同款),工具立即落定 `ToolError::Aborted`。
    /// 本层签名保持不变。
    pub async fn post_json_with_retry<Req, Resp>(
        &self,
        url: &str,
        body: &Req,
    ) -> Result<Resp, TavilyError>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
    {
        let result = self.post_json::<Req, Resp>(url, body).await;
        match &result {
            // 429(review W3,2026-08-31):此前只解析 retry-after 不等待,
            // 退避形同虚设。现在自动重试恰好一次,sleep 用服务端给的
            // retry-after(封顶/缺省见 retry_after_wait)。重试发生在单次
            // 工具调用内部,**不占用**每-turn 6 次的本地限流计数 ——
            // 该计数在 agent loop 的工具调用层,HTTP 层重试对 LLM 不可见。
            // 这里的裸 sleep 不挂 abort:abort 由 tool 层 select 以
            // drop-future 方式覆盖(见 post_json_with_retry 文档注释)。
            Err(TavilyError::RateLimited { retry_after }) => {
                tokio::time::sleep(retry_after_wait(*retry_after)).await;
                self.post_json::<Req, Resp>(url, body).await
            }
            // 5xx 与网络类错误(connect / timeout)各重试一次 500ms。
            // 注意 json decode / unexpected status 也归在 Network 变体里,
            // 会被一并重试 —— 多发一次请求,无害,不为它细分变体。
            Err(TavilyError::ServiceUnavailable) | Err(TavilyError::Network(_)) => {
                tokio::time::sleep(Duration::from_millis(500)).await;
                self.post_json::<Req, Resp>(url, body).await
            }
            _ => result,
        }
    }

    async fn parse_response<Resp: DeserializeOwned>(
        &self,
        resp: reqwest::Response,
    ) -> Result<Resp, TavilyError> {
        let status = resp.status();
        match status {
            s if s.is_success() => resp
                .json::<Resp>()
                .await
                .map_err(|e| TavilyError::Network(format!("json decode: {}", e))),
            StatusCode::UNAUTHORIZED => Err(TavilyError::InvalidKey),
            StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(Duration::from_secs);
                Err(TavilyError::RateLimited { retry_after })
            }
            StatusCode::PAYMENT_REQUIRED => Err(TavilyError::QuotaExceeded),
            s if s.as_u16() == 432 => Err(TavilyError::QuotaExceeded),
            StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::BAD_GATEWAY
            | StatusCode::GATEWAY_TIMEOUT
            | StatusCode::INTERNAL_SERVER_ERROR => Err(TavilyError::ServiceUnavailable),
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                let text = resp.text().await.unwrap_or_default();
                Err(TavilyError::BadRequest(text))
            }
            other => Err(TavilyError::Network(format!("unexpected status {}", other))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::types::{SearchRequest, SearchResponse};

    fn ok_body() -> serde_json::Value {
        serde_json::json!({
            "query": "rust",
            "results": [{"title": "t", "url": "https://x", "content": "c", "score": 0.9}],
            "answer": null
        })
    }

    fn sample_req() -> SearchRequest {
        SearchRequest {
            api_key: "k".into(),
            query: "q".into(),
            max_results: None,
            topic: None,
            time_range: None,
            include_domains: None,
            include_answer: false,
            include_raw_content: false,
            search_depth: "basic".into(),
        }
    }

    #[tokio::test]
    async fn old_tavily_arc_uses_current_proxy_for_new_attempts() {
        use crate::net::proxy_test_support::{
            http_proxy_config, spawn_http_proxy, spawn_target, ProxyAuth, ProxyRuntimeTestGuard,
        };
        let _guard = ProxyRuntimeTestGuard::new();
        let client = std::sync::Arc::new(TavilyClient::new().unwrap());
        let target = spawn_target(None).await;
        let proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        crate::net::proxy::install(http_proxy_config(proxy.addr.port()));
        let _: Result<serde_json::Value, _> = client
            .post_json(
                &format!("http://target.test:{}/search", target.addr.port()),
                &sample_req(),
            )
            .await;
        assert_eq!(proxy.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        crate::net::proxy::install_unavailable("test unavailable".into());
        let result: Result<serde_json::Value, _> = client
            .post_json(
                &format!("http://127.0.0.1:{}/search", target.addr.port()),
                &sample_req(),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(
            target.hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "Unavailable零新请求"
        );
    }

    #[tokio::test]
    async fn retry_after_proxy_change_does_not_reuse_old_direct_client() {
        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(|_: &wiremock::Request| {
                crate::net::proxy::install_unavailable("changed during 429".into());
                ResponseTemplate::new(429).insert_header("retry-after", "0")
            })
            .mount(&server)
            .await;
        let client = TavilyClient::new().unwrap();
        let _: Result<SearchResponse, _> = client
            .post_json_with_retry(&server.uri(), &sample_req())
            .await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "重试必须重新读代理,不可继续直连"
        );
    }

    #[tokio::test]
    async fn post_succeeds() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ok_body()))
            .mount(&server)
            .await;
        let client = TavilyClient::new().unwrap();
        let url = format!("{}/search", server.uri());
        let resp: SearchResponse = client.post_json(&url, &sample_req()).await.unwrap();
        assert_eq!(resp.results.len(), 1);
    }

    #[tokio::test]
    async fn post_401_is_invalid_key() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let client = TavilyClient::new().unwrap();
        let url = format!("{}/x", server.uri());
        let err = client
            .post_json::<SearchRequest, SearchResponse>(&url, &sample_req())
            .await
            .unwrap_err();
        assert!(matches!(err, TavilyError::InvalidKey));
    }

    #[tokio::test]
    async fn post_429_parses_retry_after() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "5"))
            .mount(&server)
            .await;
        let client = TavilyClient::new().unwrap();
        let url = format!("{}/x", server.uri());
        let err = client
            .post_json::<SearchRequest, SearchResponse>(&url, &sample_req())
            .await
            .unwrap_err();
        match err {
            TavilyError::RateLimited {
                retry_after: Some(d),
            } => assert_eq!(d, Duration::from_secs(5)),
            other => panic!("expected RateLimited, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn post_432_is_quota_exceeded() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(432))
            .mount(&server)
            .await;
        let client = TavilyClient::new().unwrap();
        let url = format!("{}/x", server.uri());
        let err = client
            .post_json::<SearchRequest, SearchResponse>(&url, &sample_req())
            .await
            .unwrap_err();
        assert!(matches!(err, TavilyError::QuotaExceeded));
    }

    #[tokio::test]
    async fn post_500_retries_once_then_succeeds() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        // Mount 200 first (LIFO: checked second) — serves the retry
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ok_body()))
            .mount(&server)
            .await;
        // Mount 500 second (LIFO: checked first) — serves the first POST only
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let client = TavilyClient::new().unwrap();
        let url = format!("{}/search", server.uri());
        let resp: SearchResponse = client
            .post_json_with_retry(&url, &sample_req())
            .await
            .unwrap();
        assert_eq!(resp.results.len(), 1);
    }

    #[tokio::test]
    async fn post_500_gives_up_after_retry() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let client = TavilyClient::new().unwrap();
        let url = format!("{}/x", server.uri());
        let err = client
            .post_json_with_retry::<SearchRequest, SearchResponse>(&url, &sample_req())
            .await
            .unwrap_err();
        assert!(matches!(err, TavilyError::ServiceUnavailable));
    }

    #[tokio::test]
    async fn post_400_is_bad_request() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_string("malformed query"))
            .mount(&server)
            .await;
        let client = TavilyClient::new().unwrap();
        let url = format!("{}/x", server.uri());
        let err = client
            .post_json::<SearchRequest, SearchResponse>(&url, &sample_req())
            .await
            .unwrap_err();
        match err {
            TavilyError::BadRequest(m) => assert!(m.contains("malformed")),
            other => panic!("expected BadRequest, got {:?}", other),
        }
    }

    // ─── review W3(2026-08-31):429 退避 / 网络类重试 ─────────────────

    #[test]
    fn retry_after_wait_defaults_2s_and_caps_30s() {
        assert_eq!(retry_after_wait(None), Duration::from_secs(2));
        assert_eq!(
            retry_after_wait(Some(Duration::from_secs(5))),
            Duration::from_secs(5)
        );
        // 服务端给再长也封顶 30s —— 工具调用挂在 agent loop 里,不能无限等。
        assert_eq!(
            retry_after_wait(Some(Duration::from_secs(120))),
            Duration::from_secs(30)
        );
    }

    #[tokio::test]
    async fn post_429_retries_once_with_retry_after_then_succeeds() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 不用 start_paused:reqwest/hyper 内部的 IO 定时器在虚拟时钟下
        // 会瞬时到期,请求本身先挂掉。retry-after=1s 的真实 sleep 可接受。
        let server = MockServer::start().await;
        // 200 先 mount(LIFO 后匹配)—— 服务重试那次
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ok_body()))
            .mount(&server)
            .await;
        // 429 后 mount(LIFO 先匹配)—— 只服务首个 POST
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "1"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let client = TavilyClient::new().unwrap();
        let url = format!("{}/search", server.uri());
        let resp: SearchResponse = client
            .post_json_with_retry(&url, &sample_req())
            .await
            .unwrap();
        assert_eq!(resp.results.len(), 1);
    }

    #[tokio::test]
    async fn post_429_gives_up_after_one_retry() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        // 持续 429(恰好 2 次请求:首发 + 重试一次,不更多);
        // 无 retry-after → 缺省 2s sleep。
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429))
            .expect(2)
            .mount(&server)
            .await;
        let client = TavilyClient::new().unwrap();
        let url = format!("{}/x", server.uri());
        let err = client
            .post_json_with_retry::<SearchRequest, SearchResponse>(&url, &sample_req())
            .await
            .unwrap_err();
        assert!(matches!(err, TavilyError::RateLimited { .. }));
        server.verify().await;
    }

    #[tokio::test]
    async fn post_network_class_error_retries_once() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // Network 变体里最容易用 wiremock 复现的是 "unexpected status"
        // (connect/timeout 无法计数)。锁的是「恰好重试一次」这一行为。
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(418))
            .expect(2)
            .mount(&server)
            .await;
        let client = TavilyClient::new().unwrap();
        let url = format!("{}/x", server.uri());
        let err = client
            .post_json_with_retry::<SearchRequest, SearchResponse>(&url, &sample_req())
            .await
            .unwrap_err();
        assert!(matches!(err, TavilyError::Network(_)));
        server.verify().await;
    }

    // ─── review R2 W3(2026-08-31):退避挂 abort 的竞速语义 ─────────────
    // tool 层 select 的两臂就是 `wait_for_abort` vs 退避 sleep/HTTP future,
    // 这里用 start_paused 虚拟时钟直接锁 select 语义(不带 wiremock:
    // reqwest/hyper 的 IO 定时器在虚拟时钟下会瞬时到期,干扰断言)。

    #[tokio::test(start_paused = true)]
    async fn abort_wins_over_pending_backoff_sleep() {
        // 30s 退避 sleep vs 退避期间按下的 ⏹ —— biased select 中 abort 臂
        // 必须立即胜出,不等 sleep 到期(若等 sleep 到期,paused 时钟下也
        // 会返回 false,测试同样能抓到回归)。
        let (tx, rx) = tokio::sync::watch::channel(false);
        let raced = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = wait_for_abort(rx) => true,
                _ = tokio::time::sleep(RATE_LIMIT_MAX_WAIT) => false,
            }
        });
        // 让 spawned task 先进入 select(两臂都 pending)。
        tokio::task::yield_now().await;
        tx.send(true).unwrap();
        assert!(
            raced.await.unwrap(),
            "abort must win over pending backoff sleep"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_sleep_completes_when_no_abort() {
        // 无 abort:runtime 空闲时 paused 时钟自动推进到 deadline,sleep
        // 正常到期 → false(继续重试)。若将来 select 臂顺序/极性被改反,
        // 这里会抓到。
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let aborted = tokio::select! {
            biased;
            _ = wait_for_abort(rx) => true,
            _ = tokio::time::sleep(RATE_LIMIT_MAX_WAIT) => false,
        };
        assert!(!aborted, "backoff must elapse normally without abort");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_abort_fast_path_when_already_signaled() {
        // abort 在进入 select 之前已按下:borrow() fast-path 立即返回,
        // 不依赖任何 timer 或 changed() 通知。
        let (tx, rx) = tokio::sync::watch::channel(true);
        drop(tx);
        tokio::time::timeout(Duration::from_millis(10), wait_for_abort(rx))
            .await
            .expect("fast-path must return immediately when abort already signaled");
    }
}
