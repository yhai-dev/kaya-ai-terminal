//! BYOK 模型账号用量探测(2026-10-12 设置页重设计 spec §5)。
//! 设计边界:
//! - key 由调用方(src-tauri 壳)从 keychain 注入,本模块不碰 keychain;
//! - 按 provider base_url 的 host 匹配 adapter;不认识的 host 一律 Unsupported(零网络);
//! - HTTP client 走应用级代理感知构造器(未启用代理时显式 Direct,不读
//!   环境变量;运行态不可用 → network 失败,fail closed);
//! - 金额只回前端展示,不进审计 / debug dump / LLM 上下文;
//! - 只提取数值 / 币种字段(数字与 ISO 币种码),不携带任何账号元数据
//!   出门 —— 等价于天然过 scrub(spec §5.1 的闭环);
//! - 失败三分类:auth(401/403)/ network / parse。

use futures::future::BoxFuture;
use serde::Serialize;

/// 凭据解析模式(Task 6):`Initial` = 探测开始;`ForceAfter401` = 上游刚回
/// 401,oauth 凭据强制刷新一次。`rejected_token` = 本次请求实际注入、刚被
/// 拒绝的 bearer —— resolver 据此识别「并发者已刷过」,避免迟到的 401 重复
/// 轮换 refresh token。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeCredentialMode {
    Initial,
    ForceAfter401 { rejected_token: String },
}

/// 凭据解析失败的两分类(Task 6 review M3;对外 wire 契约不变):
/// - `NoCredential`:无凭据类哨兵(`oauth_not_logged_in` / `oauth_expired`
///   等)→ `error_kind = "auth"`;
/// - `Internal`:本地基础设施失败(keychain 读失败 / resolver join 失败 /
///   refresh 瞬态失败等)→ `error_kind = "internal"`(前端不误报「key 失效」)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageCredentialError {
    NoCredential(String),
    Internal(String),
}

/// 探测凭据的可注入面(kaya-core 不碰 keychain / resolver;壳层实现):
/// api_key 路径 `refreshable() == false`(401 不重试);oauth 路径 true
/// (401 → ForceAfter401 重试一次;403 永不刷新)。
pub trait UsageCredentialProvider: Send + Sync {
    fn refreshable(&self) -> bool;
    fn resolve<'a>(
        &'a self,
        mode: ProbeCredentialMode,
    ) -> BoxFuture<'a, Result<String, UsageCredentialError>>;
}

/// 固定 api_key 凭据(既有路径的等价包装)。
struct FixedCredential(String);

impl UsageCredentialProvider for FixedCredential {
    fn refreshable(&self) -> bool {
        false
    }

    fn resolve<'a>(
        &'a self,
        _mode: ProbeCredentialMode,
    ) -> BoxFuture<'a, Result<String, UsageCredentialError>> {
        let token = self.0.clone();
        Box::pin(async move { Ok(token) })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageProbeReport {
    /// "ok" | "unsupported" | "error"
    pub status: &'static str,
    /// "balance"(v1 恒 balance;spec 里的 "credits" 变体未启用)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// "auth" | "network" | "parse"(仅 error;"internal" 由 src-tauri
    /// 命令壳层追加 —— keychain 读取失败等本地故障,见 model_usage.rs)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// 响应 JSON → (balance, used, limit, currency);None = 解析失败。
/// currency 是响应**自声明**的币种(如 DeepSeek `balance_infos[].currency`),
/// None 时调用方回落到 `Adapter.currency` 的静态兜底。
type ParseFn =
    fn(&serde_json::Value) -> Option<(Option<f64>, Option<f64>, Option<f64>, Option<String>)>;

pub struct Adapter {
    pub name: &'static str,
    pub hosts: &'static [&'static str],
    /// 追加在 origin(scheme://host[:port])之后的路径
    pub path: &'static str,
    /// 静态兜底币种 —— 响应自声明币种优先(2026-10-12 F3);仅当接口
    /// 不返回币种字段时生效。
    pub currency: Option<&'static str>,
    /// 响应 JSON → (balance, used, limit, currency);None = 解析失败
    parse: ParseFn,
}

pub static DEEPSEEK: Adapter = Adapter {
    name: "deepseek",
    hosts: &["api.deepseek.com"],
    path: "/user/balance",
    currency: Some("CNY"), // 兜底;响应 balance_infos[].currency 优先(F3)
    parse: |v| {
        let info = &v["balance_infos"][0];
        let s = info["total_balance"].as_str()?;
        // 金额字符串存在但不可解析同样视为 parse 失败,不吞成 ok + None(I1)。
        // F3(2026-10-12):币种读响应自声明字段,USD 账户不再被错标 CNY。
        // 已知边界:多币种账户只取 balance_infos[0] 一个桶,不聚合。
        let currency = info["currency"].as_str().map(str::to_string);
        Some((Some(s.parse::<f64>().ok()?), None, None, currency))
    },
};

pub static MOONSHOT: Adapter = Adapter {
    name: "moonshot",
    hosts: &["api.moonshot.cn", "api.moonshot.ai"],
    path: "/v1/users/me/balance",
    currency: None, // 接口不返回币种,不猜
    // 缺字段必须 None → 上层报 parse,不能退成 ok + balance:None(I1)。
    parse: |v| {
        Some((
            Some(v["data"]["available_balance"].as_f64()?),
            None,
            None,
            None,
        ))
    },
};

pub static SILICONFLOW: Adapter = Adapter {
    name: "siliconflow",
    hosts: &["api.siliconflow.cn"],
    path: "/v1/user/info",
    currency: Some("CNY"),
    parse: |v| {
        let s = v["data"]["balance"].as_str()?;
        Some((Some(s.parse::<f64>().ok()?), None, None, None))
    },
};

pub static OPENROUTER: Adapter = Adapter {
    name: "openrouter",
    hosts: &["openrouter.ai"],
    path: "/api/v1/credits",
    currency: Some("USD"),
    parse: |v| {
        let total = v["data"]["total_credits"].as_f64()?;
        let used = v["data"]["total_usage"].as_f64()?;
        Some((Some(total - used), Some(used), Some(total), None))
    },
};

static ADAPTERS: &[&Adapter] = &[&DEEPSEEK, &MOONSHOT, &SILICONFLOW, &OPENROUTER];

/// base_url → (adapter, 请求根 origin)。解析一律走 `reqwest::Url::parse`
/// (reqwest 对 url::Url 的重导出)—— 手写字符串拆分会误判 userinfo:
/// `https://api.deepseek.com:443@evil.com/` 的真实 host 是 evil.com,
/// 拼回的 origin 会把 Authorization: Bearer <key> 发到攻击者主机
/// (2026-10-12 终审 Critical)。以下形态一律不命中(零网络):
/// - 解析失败 / 无 host;
/// - 带 userinfo(username 非空或含 password);
/// - scheme 非 https(明文 http 发 Bearer 同属降级泄露;`http://localhost`
///   等本地形态本就不在 adapter 表内,不受影响)。
fn parse_and_match(base_url: &str) -> Option<(&'static Adapter, String)> {
    let url = reqwest::Url::parse(base_url.trim()).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.scheme() != "https" {
        return None;
    }
    // host_str 已小写化;去 www. 前缀保持既有归一化口径。
    let host = url.host_str()?;
    let host = host.strip_prefix("www.").unwrap_or(host);
    let adapter = ADAPTERS.iter().copied().find(|a| a.hosts.contains(&host))?;
    // origin() = scheme://host[:port](无结尾 /),探测路径(以 / 开头)直接拼接
    // (provider base_url 常带 /v1 后缀,用量接口路径与推理前缀无关)。
    Some((adapter, url.origin().ascii_serialization()))
}

pub fn adapter_for(base_url: &str) -> Option<&'static Adapter> {
    parse_and_match(base_url).map(|(a, _)| a)
}

pub async fn probe_usage(base_url: &str, api_key: &str) -> UsageProbeReport {
    let credential = FixedCredential(api_key.to_string());
    probe_usage_with(base_url, &credential).await
}

/// 可注入凭据版本(Phase 3 Task 6):adapter miss **先于任何凭据动作**
/// (Unsupported 时凭据一次都不 resolve)。
pub async fn probe_usage_with(
    base_url: &str,
    credential: &dyn UsageCredentialProvider,
) -> UsageProbeReport {
    match parse_and_match(base_url) {
        Some((a, origin)) => probe_with_credential(a, &origin, credential).await,
        None => UsageProbeReport {
            status: "unsupported",
            ..empty()
        },
    }
}

/// 测试注入入口:绕过 host 匹配直接指定 adapter 与 origin(api_key 固定
/// 凭据;生产 api_key 路径走 `probe_usage`)。
/// `#[cfg(test)]`:仅 crate 内测试使用(F3 收尾);生产入口是
/// `probe_usage` / `probe_usage_with`。
#[cfg(test)]
pub(crate) async fn probe_with_adapter(
    a: &Adapter,
    origin: &str,
    api_key: &str,
) -> UsageProbeReport {
    let credential = FixedCredential(api_key.to_string());
    probe_with_credential(a, origin, &credential).await
}

/// 探测编排(Task 6):401 与 403 内部分流 —— oauth(可刷新)401 →
/// ForceAfter401 重试**一次**;二次 401 / 403 / api_key 401 一律报 auth
/// (error_kind 对外仍 "auth";不做 mark_expired —— usage 是只读路径,
/// 保持保守)。
pub(crate) async fn probe_with_credential(
    a: &Adapter,
    origin: &str,
    credential: &dyn UsageCredentialProvider,
) -> UsageProbeReport {
    let mut token = match credential.resolve(ProbeCredentialMode::Initial).await {
        Ok(t) => t,
        // 固定哨兵 / 本地故障按类型分流;零上游请求。
        Err(e) => return credential_error_report(e),
    };
    let mut forced = false;
    loop {
        let client = match crate::net::proxy_reqwest::build_reqwest12_for(
            crate::net::proxy::ProxyScope::Usage,
            reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)),
        ) {
            Ok(c) => c,
            // 代理运行态不可用 → 既有 network 失败路径;固定文案,绝不回显
            // 本地配置 / 代理凭据细节。
            Err(_) => {
                return err(
                    "network",
                    crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string(),
                )
            }
        };
        let resp = match client
            .get(format!("{}{}", origin, a.path))
            .header("authorization", format!("Bearer {}", token))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => return err("network", e.to_string()),
        };
        let status = resp.status();
        if status.as_u16() == 401 {
            if credential.refreshable() && !forced {
                match credential
                    .resolve(ProbeCredentialMode::ForceAfter401 {
                        rejected_token: token.clone(),
                    })
                    .await
                {
                    Ok(t) => {
                        token = t;
                        forced = true;
                        continue;
                    }
                    Err(e) => return credential_error_report(e),
                }
            }
            return err("auth", format!("http {}", status.as_u16()));
        }
        // 403 明确不刷新(权限/额度类,刷新无意义)。
        if status.as_u16() == 403 {
            return err("auth", format!("http {}", status.as_u16()));
        }
        if !status.is_success() {
            return err("network", format!("http {}", status.as_u16()));
        }
        let body: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => return err("parse", e.to_string()),
        };
        return match (a.parse)(&body) {
            Some((balance, used, limit, currency)) => UsageProbeReport {
                status: "ok",
                kind: Some("balance"),
                balance,
                used,
                limit,
                // F3:响应自声明币种优先,Adapter.currency 只作兜底。
                currency: currency.or_else(|| a.currency.map(str::to_string)),
                ..empty()
            },
            None => err("parse", "unrecognized response shape".to_string()),
        };
    }
}

/// 凭据解析失败 → 对外 report(契约:无凭据 auth / 本地故障 internal)。
fn credential_error_report(error: UsageCredentialError) -> UsageProbeReport {
    match error {
        UsageCredentialError::NoCredential(message) => err("auth", message),
        UsageCredentialError::Internal(message) => err("internal", message),
    }
}

fn empty() -> UsageProbeReport {
    UsageProbeReport {
        status: "",
        kind: None,
        balance: None,
        used: None,
        limit: None,
        currency: None,
        error_kind: None,
        message: None,
    }
}

fn err(kind: &'static str, message: String) -> UsageProbeReport {
    UsageProbeReport {
        status: "error",
        error_kind: Some(kind),
        message: Some(message),
        ..empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn adapter_host_matching_normalizes_case_and_www() {
        assert!(adapter_for("https://api.deepseek.com").is_some());
        assert!(adapter_for("https://api.deepseek.com/v1").is_some());
        assert!(adapter_for("HTTPS://WWW.API.DEEPSEEK.COM/v1/").is_some());
        assert!(adapter_for("https://api.moonshot.cn/v1").is_some());
        assert!(adapter_for("https://openrouter.ai/api/v1").is_some());
        assert!(adapter_for("https://api.anthropic.com").is_none());
        assert!(adapter_for("http://localhost:11434").is_none());
        assert!(adapter_for("not a url").is_none());
    }

    #[test]
    fn userinfo_bypass_is_rejected() {
        // 终审 Critical 回归:手写 `split(':')` 解析把 `api.deepseek.com:443`
        // 当成 host:port,实际它是 userinfo,真实 host 是 evil.com ——
        // adapter 命中后拼回的 origin 会让 reqwest 把 Bearer key 发到
        // 攻击者主机。带 userinfo 的 URL 必须 adapter 不命中。
        assert!(adapter_for("https://api.deepseek.com:443@evil.com/").is_none());
        assert!(adapter_for("https://user:pass@api.deepseek.com/").is_none());
        assert!(adapter_for("https://api.deepseek.com@evil.com/v1").is_none());
    }

    #[test]
    fn plain_http_is_rejected() {
        // 明文 http 上发 Authorization: Bearer 是降级泄露;adapter 表内
        // host 走 http 同样必须不命中(本地 http://localhost 本就不在表内,
        // 不受影响)。
        assert!(adapter_for("http://api.deepseek.com").is_none());
        assert!(adapter_for("http://api.deepseek.com/v1").is_none());
    }

    #[tokio::test]
    async fn userinfo_url_never_probes() {
        // 同上,走完整 probe_usage 入口确认零网络直接 Unsupported。
        let r = probe_usage("https://api.deepseek.com:443@evil.com/", "sk-secret").await;
        assert_eq!(r.status, "unsupported");
        let r = probe_usage("http://api.deepseek.com/v1", "sk-secret").await;
        assert_eq!(r.status, "unsupported");
    }

    #[tokio::test]
    async fn deepseek_balance_parses_string_amount() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .and(header("authorization", "Bearer sk-test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "is_available": true,
                "balance_infos": [{"currency": "CNY", "total_balance": "18.30"}]
            })))
            .mount(&server)
            .await;
        // brief 原文此处用 probe_usage(&server.uri(), ..),但 wiremock 的 host 是
        // 127.0.0.1,不在 adapter 表内会返回 Unsupported;与 moonshot/openrouter
        // 用例同口径改走 probe_with_adapter 注入入口。
        let r = probe_with_adapter(&DEEPSEEK, &server.uri(), "sk-test").await;
        assert_eq!(r.status, "ok");
        assert_eq!(r.kind, Some("balance"));
        assert_eq!(r.balance, Some(18.30));
        assert_eq!(r.currency.as_deref(), Some("CNY"));
    }

    #[tokio::test]
    async fn deepseek_currency_follows_response_field() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // F3(2026-10-12 发版 review round-1):币种读响应自声明的
        // balance_infos[].currency,USD 账户不再被 Adapter 静态兜底错标
        // CNY;字段缺失时才回落兜底。
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "is_available": true,
                "balance_infos": [{"currency": "USD", "total_balance": "5.00"}]
            })))
            .mount(&server)
            .await;
        let r = probe_with_adapter(&DEEPSEEK, &server.uri(), "k").await;
        assert_eq!(r.status, "ok");
        assert_eq!(r.balance, Some(5.00));
        assert_eq!(r.currency.as_deref(), Some("USD"));

        // 缺 currency 字段 → 回落 Adapter 兜底(CNY),不报 parse
        let server2 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "is_available": true,
                "balance_infos": [{"total_balance": "7.25"}]
            })))
            .mount(&server2)
            .await;
        let r = probe_with_adapter(&DEEPSEEK, &server2.uri(), "k").await;
        assert_eq!(r.status, "ok");
        assert_eq!(r.balance, Some(7.25));
        assert_eq!(r.currency.as_deref(), Some("CNY"));
    }

    #[tokio::test]
    async fn moonshot_balance_parses_numeric_amount() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/users/me/balance"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {"available_balance": 42.5, "voucher_balance": 0.0, "cash_balance": 42.5}
            })))
            .mount(&server)
            .await;
        // wiremock 的 uri host 是 127.0.0.1,不在 adapter 表内 —— probe_usage 需要
        // 注入入口;测试改用 probe_with_adapter(adapter, origin, key)(见实现注)。
        let r = probe_with_adapter(&MOONSHOT, &server.uri(), "k").await;
        assert_eq!(r.balance, Some(42.5));
    }

    #[tokio::test]
    async fn openrouter_credits_become_balance() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/credits"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {"total_credits": 20.0, "total_usage": 3.25}
            })))
            .mount(&server)
            .await;
        let r = probe_with_adapter(&OPENROUTER, &server.uri(), "k").await;
        assert_eq!(r.kind, Some("balance"));
        assert_eq!(r.balance, Some(16.75));
        assert_eq!(r.used, Some(3.25));
        assert_eq!(r.limit, Some(20.0));
    }

    #[tokio::test]
    async fn auth_error_401_maps_to_error_auth() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let r = probe_with_adapter(&DEEPSEEK, &server.uri(), "bad-key").await;
        assert_eq!(r.status, "error");
        assert_eq!(r.error_kind, Some("auth"));
    }

    #[tokio::test]
    async fn non_json_body_maps_to_error_parse() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>oops</html>"))
            .mount(&server)
            .await;
        let r = probe_with_adapter(&DEEPSEEK, &server.uri(), "k").await;
        assert_eq!(r.status, "error");
        assert_eq!(r.error_kind, Some("parse"));
    }

    #[test]
    fn unsupported_host_returns_unsupported_without_network() {
        // 纯同步判定:probe_usage 对未识别 host 必须不发请求直接 Unsupported
        let rt = tokio::runtime::Runtime::new().unwrap();
        let r = rt.block_on(probe_usage("https://api.anthropic.com", "k"));
        assert_eq!(r.status, "unsupported");
    }

    #[tokio::test]
    async fn moonshot_missing_balance_field_maps_to_error_parse() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // I1 回归:moonshot parse 曾恒返回 Some(缺字段只是 balance=None),
        // 缺 data.available_balance 必须报 parse 而不是 ok + None。
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/users/me/balance"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {"voucher_balance": 0.0}
            })))
            .mount(&server)
            .await;
        let r = probe_with_adapter(&MOONSHOT, &server.uri(), "k").await;
        assert_eq!(r.status, "error");
        assert_eq!(r.error_kind, Some("parse"));
    }

    #[tokio::test]
    async fn deepseek_unparseable_amount_maps_to_error_parse() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // I1 回归:金额字符串存在但不可解析时,曾 .ok() 吞成 ok + balance:None。
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "is_available": true,
                "balance_infos": [{"currency": "CNY", "total_balance": "abc"}]
            })))
            .mount(&server)
            .await;
        let r = probe_with_adapter(&DEEPSEEK, &server.uri(), "k").await;
        assert_eq!(r.status, "error");
        assert_eq!(r.error_kind, Some("parse"));
    }

    #[tokio::test]
    async fn unrecognized_json_shape_maps_to_error_parse() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // I1 回归:JSON 合法但形状完全不识(无 balance_infos)也必须报 parse。
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "unexpected": true
            })))
            .mount(&server)
            .await;
        let r = probe_with_adapter(&DEEPSEEK, &server.uri(), "k").await;
        assert_eq!(r.status, "error");
        assert_eq!(r.error_kind, Some("parse"));
    }

    // ── Task 6:OAuth 凭据面 + 401/403 区分 ─────────────────────────────

    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Mutex;

    /// 可编程凭据:按调用顺序返回预设结果;记录 resolve 次数。
    struct FakeCredential {
        refreshable: bool,
        plan: Mutex<VecDeque<Result<String, UsageCredentialError>>>,
        calls: AtomicUsize,
    }

    impl FakeCredential {
        fn new(refreshable: bool, plan: Vec<Result<String, UsageCredentialError>>) -> Self {
            Self {
                refreshable,
                plan: Mutex::new(plan.into_iter().collect()),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(AtomicOrdering::SeqCst)
        }
    }

    impl UsageCredentialProvider for FakeCredential {
        fn refreshable(&self) -> bool {
            self.refreshable
        }
        fn resolve<'a>(
            &'a self,
            _mode: ProbeCredentialMode,
        ) -> BoxFuture<'a, Result<String, UsageCredentialError>> {
            self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            let next = self
                .plan
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front()
                .unwrap_or_else(|| {
                    Err(UsageCredentialError::Internal(
                        "unexpected_resolve".to_string(),
                    ))
                });
            Box::pin(async move { next })
        }
    }

    /// 按 authorization 头决定 200 / 401 的假上游。
    struct AuthGate {
        good: &'static str,
        ok_body: serde_json::Value,
    }

    impl wiremock::Respond for AuthGate {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let auth = request
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth == format!("Bearer {}", self.good) {
                ResponseTemplate::new(200).set_body_json(self.ok_body.clone())
            } else {
                ResponseTemplate::new(401)
            }
        }
    }

    async fn gate_server(good: &'static str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(AuthGate {
                good,
                ok_body: serde_json::json!({
                    "is_available": true,
                    "balance_infos": [{"currency": "CNY", "total_balance": "1.00"}]
                }),
            })
            .mount(&server)
            .await;
        server
    }

    /// adapter miss → Unsupported,**零 resolver / 零网络**(凭据一次都不解析)。
    #[tokio::test]
    async fn unsupported_host_never_resolves_credential() {
        let cred = FakeCredential::new(true, vec![Ok("ACCESS".to_string())]);
        for url in [
            "https://api.anthropic.com",
            "https://api.kimi.com/coding/v1",
            "http://api.deepseek.com/v1",
            "not a url",
        ] {
            let r = probe_usage_with(url, &cred).await;
            assert_eq!(r.status, "unsupported", "{url}");
        }
        assert_eq!(cred.calls(), 0, "adapter miss 必须零 resolver 调用");
    }

    /// Kimi 无 adapter 是既定口径(不加 kimi adapter):恒 unsupported。
    #[test]
    fn kimi_host_has_no_adapter() {
        assert!(adapter_for("https://api.kimi.com/coding/v1").is_none());
        assert!(adapter_for("https://api.kimi.com").is_none());
    }

    /// oauth 401 → ForceAfter401 重试一次,成功;上游见新 bearer。
    #[tokio::test]
    async fn proxy_changes_during_oauth_refresh_apply_to_replay() {
        use crate::net::proxy_test_support::{
            http_proxy_config, spawn_http_proxy, ProxyAuth, ProxyRuntimeTestGuard,
        };
        let _guard = ProxyRuntimeTestGuard::new();
        let server = gate_server("NEW-ACCESS").await;
        let a = spawn_http_proxy(None, ProxyAuth::None).await;
        let b = spawn_http_proxy(None, ProxyAuth::None).await;
        crate::net::proxy::install(http_proxy_config(a.addr.port()));
        struct SwitchCredential(u16);
        impl UsageCredentialProvider for SwitchCredential {
            fn refreshable(&self) -> bool {
                true
            }
            fn resolve<'a>(
                &'a self,
                mode: ProbeCredentialMode,
            ) -> BoxFuture<'a, Result<String, UsageCredentialError>> {
                Box::pin(async move {
                    if matches!(mode, ProbeCredentialMode::ForceAfter401 { .. }) {
                        crate::net::proxy::install(http_proxy_config(self.0));
                        Ok("NEW-ACCESS".into())
                    } else {
                        Ok("OLD-ACCESS".into())
                    }
                })
            }
        }
        let report = probe_with_credential(
            &DEEPSEEK,
            &format!("http://target.test:{}", server.address().port()),
            &SwitchCredential(b.addr.port()),
        )
        .await;
        assert_eq!(report.status, "ok", "{report:?}");
        assert_eq!(a.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn oauth_401_refreshes_once_then_succeeds() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = gate_server("NEW-ACCESS").await;
        let cred = FakeCredential::new(
            true,
            vec![Ok("OLD-ACCESS".to_string()), Ok("NEW-ACCESS".to_string())],
        );
        let r = probe_with_credential(&DEEPSEEK, &server.uri(), &cred).await;
        assert_eq!(r.status, "ok", "{r:?}");
        assert_eq!(r.balance, Some(1.0));
        assert_eq!(cred.calls(), 2, "首解析 + 401 后 ForceAfter401 各一次");
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(
            reqs[0].headers.get("authorization").unwrap(),
            "Bearer OLD-ACCESS"
        );
        assert_eq!(
            reqs[1].headers.get("authorization").unwrap(),
            "Bearer NEW-ACCESS"
        );
    }

    /// 二次 401:报 auth(对外 error_kind 仍 "auth"),不再重试第三次。
    #[tokio::test]
    async fn oauth_second_401_maps_to_auth_without_third_attempt() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = gate_server("NEVER").await;
        let cred = FakeCredential::new(
            true,
            vec![Ok("OLD-ACCESS".to_string()), Ok("NEW-ACCESS".to_string())],
        );
        let r = probe_with_credential(&DEEPSEEK, &server.uri(), &cred).await;
        assert_eq!(r.status, "error");
        assert_eq!(r.error_kind, Some("auth"));
        assert_eq!(cred.calls(), 2);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    /// 403 不刷新(即使凭据可刷新):一次请求、一次解析、auth 错误。
    #[tokio::test]
    async fn oauth_403_does_not_refresh() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let cred = FakeCredential::new(
            true,
            vec![Ok("OLD-ACCESS".to_string()), Ok("NEW-ACCESS".to_string())],
        );
        let r = probe_with_credential(&DEEPSEEK, &server.uri(), &cred).await;
        assert_eq!(r.status, "error");
        assert_eq!(r.error_kind, Some("auth"));
        assert_eq!(cred.calls(), 1, "403 绝不触发强制刷新");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    /// api_key 路径 401 不重试(凭据不可刷新):一次请求。
    #[tokio::test]
    async fn api_key_401_never_retries() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let r = probe_with_adapter(&DEEPSEEK, &server.uri(), "bad-key").await;
        assert_eq!(r.status, "error");
        assert_eq!(r.error_kind, Some("auth"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    /// 凭据解析失败(如 oauth_not_logged_in)→ auth 错误,零网络。
    #[tokio::test]
    async fn credential_resolution_failure_is_auth_error_without_network() {
        let server = gate_server("NEW-ACCESS").await;
        let cred = FakeCredential::new(
            true,
            vec![Err(UsageCredentialError::NoCredential(
                "oauth_not_logged_in".to_string(),
            ))],
        );
        let r = probe_with_credential(&DEEPSEEK, &server.uri(), &cred).await;
        assert_eq!(r.status, "error");
        assert_eq!(r.error_kind, Some("auth"));
        assert_eq!(r.message.as_deref(), Some("oauth_not_logged_in"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// review M3:基础设施失败(keychain 读失败等)不走 auth(前端不误报
    /// 「key 失效」),对外 error_kind = "internal";同样零网络。
    #[tokio::test]
    async fn credential_internal_failure_maps_to_internal() {
        let server = gate_server("NEW-ACCESS").await;
        let cred = FakeCredential::new(
            true,
            vec![Err(UsageCredentialError::Internal(
                "keychain read failed".to_string(),
            ))],
        );
        let r = probe_with_credential(&DEEPSEEK, &server.uri(), &cred).await;
        assert_eq!(r.status, "error");
        assert_eq!(r.error_kind, Some("internal"));
        assert_eq!(r.message.as_deref(), Some("keychain read failed"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// 401 后强制刷新失败同样是类型化错误:NoCredential → auth。
    #[tokio::test]
    async fn force_refresh_no_credential_maps_to_auth() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = gate_server("NEVER").await;
        let cred = FakeCredential::new(
            true,
            vec![
                Ok("OLD-ACCESS".to_string()),
                Err(UsageCredentialError::NoCredential(
                    "oauth_expired".to_string(),
                )),
            ],
        );
        let r = probe_with_credential(&DEEPSEEK, &server.uri(), &cred).await;
        assert_eq!(r.status, "error");
        assert_eq!(r.error_kind, Some("auth"));
        assert_eq!(r.message.as_deref(), Some("oauth_expired"));
        assert_eq!(cred.calls(), 2);
    }
}
