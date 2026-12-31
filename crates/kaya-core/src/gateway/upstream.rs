//! 上游转发层(模型网关 Phase 1 Task 6):URL 拼接代数 + 逐跳头剥离 +
//! 认证注入 + 占位符硬断言。
//!
//! 设计:`docs/superpowers/specs/2026-10-13-model-gateway-design.md`
//! §7(占位符 + key 注入)、§16-D4(占位 token `kayagw_<agent_id>_<random>`
//! 升格为路由标识)、§13 安全自查(占位符绝不出网关,对齐 CC Switch 的
//! 「PROXY_MANAGED must not be sent upstream」);
//! 实施依据 `.superpowers/sdd/2026-10-13-model-gateway-phase1/task-6-brief.md`。

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use std::str::FromStr;

use crate::gateway::state::RouteAuth;

/// 认证注入三态:鉴权头形态由路由显式携带的 [`RouteAuth`] 决定(Task 6;
/// 不再按协议族推断);`Passthrough` = 不注入(无凭据)。
///
/// 2026-10-27(OpenAI ChatGPT 订阅)新增 `BearerAccount`:Bearer **加**
/// ChatGPT 账号身份头 `chatgpt-account-id`(上游强制要求;缺了就发不出
/// 可用请求)。
///
/// Debug **手写 redacted**(绝不 derive,2026-10-28 第十轮 review M4):
/// 各 variant 都携带真实凭据(token / account_id),任何 `{:?}` 输出不得含
/// 本体;`Passthrough` 无凭据,照常输出。
#[derive(Clone, PartialEq, Eq)]
pub enum AuthInjection {
    XApiKey(String),
    Bearer(String),
    /// Bearer + `chatgpt-account-id`。
    BearerAccount {
        token: String,
        account_id: String,
    },
    Passthrough,
}

impl std::fmt::Debug for AuthInjection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthInjection::XApiKey(_) => f.write_str("XApiKey(<redacted>)"),
            AuthInjection::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            AuthInjection::BearerAccount { .. } => {
                f.write_str("BearerAccount { token: <redacted>, account_id: <redacted> }")
            }
            AuthInjection::Passthrough => f.write_str("Passthrough"),
        }
    }
}

/// 按路由显式携带的认证 scheme 与可用凭据决定注入形态(Task 6:不再按
/// protocol 推断;oauth 的 Bearer 与 api_key 的 Bearer 在注入层同形,
/// 「可刷新」标记在 `EntryRoute::oauth_bearer`,与本函数无关)。
/// `Passthrough` / 无凭据一律不注入(调用方负责把入站 auth 剥掉,绝不回填
/// 占位符)。
///
/// `account_id`(ChatGPT 订阅的账号身份)只在**有凭据**时随 Bearer 一起
/// 注入;凭据缺失 → `Passthrough`(缺 account id 的 ChatGPT 路由按「无可用
/// 凭据」处理,壳层根本不装配这类路由)。
pub fn auth_injection_for(
    auth: RouteAuth,
    credential: Option<&str>,
    account_id: Option<&str>,
) -> AuthInjection {
    match (auth, credential) {
        (RouteAuth::Passthrough, _) | (_, None) => AuthInjection::Passthrough,
        (RouteAuth::XApiKey, Some(k)) => AuthInjection::XApiKey(k.to_string()),
        (RouteAuth::Bearer, Some(k)) => match account_id.map(str::trim).filter(|a| !a.is_empty()) {
            Some(account_id) => AuthInjection::BearerAccount {
                token: k.to_string(),
                account_id: account_id.to_string(),
            },
            None => AuthInjection::Bearer(k.to_string()),
        },
    }
}

impl AuthInjection {
    /// 把鉴权写进出站头。调用前须先 `strip_request_headers`(原 auth 已剥)。
    /// `Passthrough` 是 no-op:入站原始 auth 头的回填由调用方负责(D1)。
    pub fn apply(&self, h: &mut HeaderMap) -> Result<(), String> {
        match self {
            AuthInjection::XApiKey(k) => {
                let v = HeaderValue::from_str(k).map_err(|e| format!("x-api-key 编码失败: {e}"))?;
                h.insert("x-api-key", v);
            }
            AuthInjection::Bearer(k) => {
                let v = HeaderValue::from_str(&format!("Bearer {k}"))
                    .map_err(|e| format!("authorization 编码失败: {e}"))?;
                h.insert("authorization", v);
            }
            AuthInjection::BearerAccount { token, account_id } => {
                let v = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|e| format!("authorization 编码失败: {e}"))?;
                h.insert("authorization", v);
                let v = HeaderValue::from_str(account_id)
                    .map_err(|e| format!("chatgpt-account-id 编码失败: {e}"))?;
                h.insert(
                    HeaderName::from_static(crate::oauth::openai::CHATGPT_ACCOUNT_ID_HEADER),
                    v,
                );
            }
            AuthInjection::Passthrough => {}
        }
        Ok(())
    }
}

/// ChatGPT 订阅上游的固定 Responses 路径(Codex 官方契约)。
///
/// **绝不**拼成 `/backend-api/codex/v1/responses` —— 那是把入站路径
/// 直接拼到 base 上会得到的错误形态。
pub const CHATGPT_RESPONSES_PATH: &str = "/backend-api/codex/responses";

/// ChatGPT 上游 URL:取 `base_url` 的 origin + 固定 Responses 路径。
///
/// `base_url` 是目录声明的 `https://chatgpt.com/backend-api/codex`;
/// 上游契约要求**精确**发到 `https://chatgpt.com/backend-api/codex/responses`
/// —— 故这里取 origin 重拼,绝不让入站路径参与拼接。
pub fn chatgpt_upstream_url(base_url: &str) -> Result<String, String> {
    let parsed =
        url::Url::parse(base_url.trim()).map_err(|_| "chatgpt 上游 base_url 非法".to_string())?;
    if parsed.scheme() != "https" {
        return Err("chatgpt 上游 base_url 必须使用 https".into());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "chatgpt 上游 base_url 缺 host".to_string())?;
    let mut origin = format!("{}://{host}", parsed.scheme());
    if let Some(port) = parsed.port() {
        origin.push_str(&format!(":{port}"));
    }
    Ok(format!("{origin}{CHATGPT_RESPONSES_PATH}"))
}

/// URL 拼接代数:base 自带 path(如 `/v1`)且 inbound 以它开头 → 去重;
/// 否则直接拼。去重按「段对齐的最长后缀」:base path 的任一段边界后缀
/// (如 `/api/v1` 的后缀 `/api/v1`、`/v1`)与 inbound path 前缀相等时截掉,
/// 防 `.../api/v1` + `/v1/models` 拼出 `/api/v1/v1/models`(brief 矩阵第 4 例)。
pub fn join_upstream_url(base: &str, inbound_path_and_query: &str) -> String {
    let base_trim = base.trim_end_matches('/');
    // url 解析失败按空 path 处理(不阻断转发,直连拼接兜底)
    let bpath = url::Url::parse(base_trim)
        .map(|u| u.path().trim_end_matches('/').to_string())
        .unwrap_or_default();
    let bpath = bpath.as_str();
    // inbound 拆 path 与 query/fragment:前缀比对只针对 path 部分
    let (ipath, tail) = match inbound_path_and_query.find(['?', '#']) {
        Some(i) => (&inbound_path_and_query[..i], &inbound_path_and_query[i..]),
        None => (inbound_path_and_query, ""),
    };
    let mut stripped = ipath;
    if !bpath.is_empty() {
        // 段边界后缀,按出现顺序天然是最长优先(索引 0 的 '/' 即整个 bpath)
        for (i, c) in bpath.char_indices() {
            if c != '/' {
                continue;
            }
            let suf = &bpath[i..];
            if stripped == suf {
                stripped = "";
                break;
            }
            if let Some(rest) = stripped.strip_prefix(suf) {
                if rest.starts_with('/') {
                    stripped = rest;
                    break;
                }
            }
        }
    }
    let inbound_joined = format!("{stripped}{tail}");
    if inbound_joined.is_empty() {
        base_trim.to_string()
    } else if inbound_joined.starts_with('/') {
        format!("{base_trim}{inbound_joined}")
    } else {
        format!("{base_trim}/{inbound_joined}")
    }
}

/// Codex 全局接管的内部来源标记:base provider 写启用值 `1`,普通 profile
/// 写禁用值 `0` 以阻断深合并继承;出站前剥离。
pub const CODEX_GLOBAL_TAKEOVER_HEADER: &str = "x-kaya-codex-global-takeover";
pub const CODEX_GLOBAL_TAKEOVER_HEADER_VALUE: &str = "1";
pub const CODEX_GLOBAL_TAKEOVER_HEADER_DISABLED_VALUE: &str = "0";

/// 网关保留头名单(**单一来源**,2026-10-21 final fix wave · review M2):
/// 鉴权两兄弟 + ChatGPT 账号身份头 + 逐跳头 + host + content-length /
/// accept-encoding。
///
/// `chatgpt-account-id`(2026-10-27,OpenAI ChatGPT 订阅)是**上游身份头**:
/// 入站伪造它会让网关把请求当成别的账号(甚至把占位身份带上网),自定义头
/// 注入它则会串账号 —— 两处都必须禁,故进同一张表。
///
/// 两处共用这一张表:
/// - [`is_reserved_extra_header_name`] —— 模型库 upsert 的自定义头名校验
///   (2026-10-20 批次一 Task 1);允许用户注入只会被静默吞掉或串鉴权;
/// - [`strip_request_headers`] —— 出站转发前的剥离面。
///
/// 此前两处各存一份**字面量副本**,却都声称「同一张表 —— 单一来源」——
/// 两份副本必然漂移(加一个名字只改一处 → 用户自定义头被静默吞掉)。
pub const RESERVED_HEADER_NAMES: [&str; 13] = [
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "authorization",
    "x-api-key",
    "chatgpt-account-id",
    CODEX_GLOBAL_TAKEOVER_HEADER,
    "accept-encoding",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
];

/// 网关模型别名前缀(`kaya/<slug>`)—— 占位符硬断言与库侧自定义头值
/// 闸共用的**单一来源**(2026-10-21 review M3:值里带 `kaya/` 会在请求
/// 期触发占位符断言 → 该 provider 的每个请求都 502;必须在**落库**时就
/// 拒掉,而不是等到请求期炸)。
pub const ALIAS_PREFIX: &str = "kaya/";

/// 自定义头保留名判定(大小写不敏感):鉴权两兄弟 + 逐跳头 + host +
/// proxy-* 前缀。与 [`strip_request_headers`] 的剥离面同一张表
/// ([`RESERVED_HEADER_NAMES`])—— 这些头由网关重写或逐跳剥离,允许用户
/// 注入只会被静默吞掉或串鉴权。模型库 upsert 校验(2026-10-20 批次一
/// Task 1)与本剥离逻辑共用,单一来源。
pub fn is_reserved_extra_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    RESERVED_HEADER_NAMES.contains(&lower.as_str()) || lower.starts_with("proxy-")
}

/// 自定义头**值**是否含占位符形态(占位 token `kayagw_` / 生产 consumer
/// 能力前缀 `kayacp_` / 别名 `kaya/`)—— 库侧 upsert 闸与网关请求期硬断言
/// 共用同一判定(单一来源,2026-10-21 review M3)。
pub fn value_has_placeholder_shape(value: &str) -> bool {
    value.contains(crate::gateway::config::PLACEHOLDER_PREFIX)
        || value.contains(crate::gateway::consumer_capability::PROD_CAPABILITY_PREFIX)
        || value.contains(ALIAS_PREFIX)
}

/// 逐跳头 + 由网关重写的头,转发前剥离。
/// auth 两兄弟(authorization / x-api-key)在这里剥掉,再由 `AuthInjection`
/// 或 D1 透传回填 —— 保证出站 auth 只有单一来源。
///
/// RFC 9110 §7.6.1 逐跳头全集:connection / keep-alive / proxy-authenticate /
/// proxy-authorization / te / trailer / transfer-encoding / upgrade,外加
/// `Connection` 头点名的自定义逐跳头(先收 token 再剥)。
///
/// 保留名表与 [`is_reserved_extra_header_name`] 同一组
/// ([`RESERVED_HEADER_NAMES`],模型库自定义头的保留名判定共用,防「注入
/// 被静默吞掉」或串鉴权)。
pub fn strip_request_headers(h: &mut HeaderMap) {
    let connection_named = connection_named_tokens(h);
    for name in RESERVED_HEADER_NAMES {
        h.remove(name);
    }
    for name in connection_named {
        h.remove(name);
    }
    // proxy-* 一族(Proxy-Authorization / Proxy-Authenticate 等)逐跳语义,全剥
    let proxy_keys: Vec<_> = h
        .keys()
        .filter(|k| k.as_str().starts_with("proxy-"))
        .cloned()
        .collect();
    for k in proxy_keys {
        h.remove(k);
    }
}

/// 所有 `Connection` 头点名的逐跳头清单(RFC 9110 §7.6.1:逗号分隔 token,
/// 每个都是逐跳头名)。无法解析的值或 token 跳过(不阻断)。
fn connection_named_tokens(h: &HeaderMap) -> Vec<axum::http::HeaderName> {
    h.get_all("connection")
        .iter()
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
        .filter_map(|token| {
            let non_ows = |&byte: &u8| !matches!(byte, b' ' | b'\t');
            let start = token.iter().position(non_ows).unwrap_or(token.len());
            let end = token.iter().rposition(non_ows).map_or(start, |i| i + 1);
            HeaderName::from_bytes(&token[start..end]).ok()
        })
        .collect()
}

/// 响应侧逐跳头剥离。转发层已限制为未编码正文，可清除残留的 identity 标记。
pub fn strip_response_headers(h: &mut HeaderMap) {
    let connection_named = connection_named_tokens(h);
    const STRIP: [&str; 8] = [
        "connection",
        "content-length",
        "transfer-encoding",
        "content-encoding",
        "keep-alive",
        "te",
        "trailer",
        "upgrade",
    ];
    for name in STRIP {
        h.remove(name);
    }
    for name in connection_named {
        h.remove(name);
    }
}

/// 占位符绝不出网关(§13 安全自查硬断言):注入完成后调用,auth 头值
/// 含占位 token 形态(`config::PLACEHOLDER_PREFIX`)或生产 consumer 能力
/// 前缀(`PROD_CAPABILITY_PREFIX`)即 Err —— 调用方必须 fail-closed
/// (不转发)。字节级子串搜索:非法 UTF-8 头值不得绕过断言。
pub fn assert_no_placeholder_upstream(h: &HeaderMap) -> Result<(), String> {
    let forbidden = [
        crate::gateway::config::PLACEHOLDER_PREFIX.as_bytes(),
        crate::gateway::consumer_capability::PROD_CAPABILITY_PREFIX.as_bytes(),
    ];
    for name in ["authorization", "x-api-key", "chatgpt-account-id"] {
        if let Some(v) = h.get(name) {
            let bytes = v.as_bytes();
            if forbidden
                .iter()
                .any(|prefix| bytes.windows(prefix.len()).any(|w| w == *prefix))
            {
                return Err(format!("占位符 token 泄漏到出站头 {name}(fail-closed)"));
            }
        }
    }
    Ok(())
}

/// 注入 provider 级自定义头(2026-10-20 批次一,spec §4.3)。调用时序:
/// `strip_request_headers` → 鉴权 `apply` → **本函数** → 占位符硬断言。
/// 规则:
/// 1. 出站头已自带同名头(大小写不敏感,HeaderMap 语义)→ 跳过(agent
///    自发的优先,端到端透传语义不变);
/// 2. `resolve` 求值模板值(字面值原样返回 Some;哨兵求值失败 / 未知的
///    `$KAYA_` 哨兵 → None,跳过该头,绝不把哨兵字面量发出网关);
/// 3. 头名在 upsert 已过保留名闸,运行期不再判;注入失败(非法头值)
///    按「跳过该头」降级,不阻断请求(spec §4.5)。
///    返回注入条数(审计计数用;头名/值不进日志)。
pub fn inject_extra_headers(
    h: &mut HeaderMap,
    extra: &[(String, String)],
    resolve: &dyn Fn(&str) -> Option<String>,
) -> usize {
    let mut injected = 0;
    for (name, template) in extra {
        let Ok(header_name) = HeaderName::from_str(name) else {
            continue;
        };
        if h.contains_key(&header_name) {
            continue; // 入站自带同名头优先
        }
        let Some(value) = resolve(template) else {
            continue;
        };
        let Ok(header_value) = HeaderValue::from_str(&value) else {
            continue;
        };
        h.insert(header_name, header_value);
        injected += 1;
    }
    injected
}

/// 自定义头注入后的占位符硬断言(2026-10-20 批次一,§4.3 第 3 条 / §13):
/// 与 [`assert_no_placeholder_upstream`] 同口径。**作用面刻意是「配置里声明
/// 的每个自定义头」而非「本次真正注入的那几个」**:入站自带同名头时
/// [`inject_extra_headers`] 会跳过注入(规则 1「入站自带优先」),但那个
/// 头此刻仍在出站头表里 —— 本断言照样检查它。这是**有意的 fail-closed
/// 加严**:agent 自发送来一个值里含 `kayagw_` / `kaya/` 的头同样是「占位符
/// 出网关」事故面(它同样会把 kaya 的内部标识透给上游),宁可 502 也不
/// 放行。与 spec §4.3 规则 1 的「优先」口径不冲突:优先指的是**谁的值
/// 生效**,不是**谁免检**。
///
/// 占位 token(`kayagw_`)、生产 consumer 能力前缀(`kayacp_`)与别名
/// (`kaya/`)三种形态都绝不出网关。字节级子串搜索:非法 UTF-8 头值不得
/// 绕过断言。头名/值不写进错误文本之外的任何地方(错误体只给固定文案)。
pub fn assert_extra_headers_no_placeholder(
    h: &HeaderMap,
    extra: &[(String, String)],
) -> Result<(), String> {
    let forbidden = [
        crate::gateway::config::PLACEHOLDER_PREFIX,
        crate::gateway::consumer_capability::PROD_CAPABILITY_PREFIX,
        ALIAS_PREFIX,
    ];
    for (name, _) in extra {
        let Ok(header_name) = HeaderName::from_str(name) else {
            continue;
        };
        let Some(v) = h.get(&header_name) else {
            continue;
        };
        let bytes = v.as_bytes();
        for needle in forbidden {
            let needle = needle.as_bytes();
            if bytes.windows(needle.len()).any(|w| w == needle) {
                return Err("自定义头值含占位符形态(fail-closed)".to_string());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_matrix() {
        assert_eq!(
            join_upstream_url("https://api.anthropic.com", "/v1/messages"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            join_upstream_url("https://api.deepseek.com/v1", "/v1/chat/completions"),
            "https://api.deepseek.com/v1/chat/completions"
        ); // 去重
        assert_eq!(
            join_upstream_url("https://api.deepseek.com/v1", "/chat/completions"),
            "https://api.deepseek.com/v1/chat/completions"
        ); // base 无 /v1 形态 inbound
        assert_eq!(
            join_upstream_url("https://openrouter.ai/api/v1/", "/v1/models?x=1"),
            "https://openrouter.ai/api/v1/models?x=1"
        );
        assert_eq!(
            join_upstream_url("http://127.0.0.1:15721", "/v1/messages"),
            "http://127.0.0.1:15721/v1/messages"
        ); // CC Switch 上游(§8)
    }

    #[test]
    fn join_dedup_requires_segment_boundary() {
        // /v1 前缀不得误吃 /v10/...(段对齐,非纯字符串前缀)
        assert_eq!(
            join_upstream_url("https://api.deepseek.com/v1", "/v10/chat"),
            "https://api.deepseek.com/v1/v10/chat"
        );
        // inbound 恰好等于 base path:截空,不拼出双份
        assert_eq!(
            join_upstream_url("https://api.deepseek.com/v1", "/v1"),
            "https://api.deepseek.com/v1"
        );
    }

    /// Task 7(2026-10-19):适配改写后的上游路径(`/v1/chat/completions`)
    /// 走同一去重规则 —— base 已含 `/v1` 时绝不拼出 `/v1/v1/...`。
    #[test]
    fn join_adapter_path_dedups_v1_base() {
        for base in [
            "https://api.deepseek.com/v1",
            "https://api.deepseek.com/v1/",
        ] {
            assert_eq!(
                join_upstream_url(base, "/v1/chat/completions"),
                "https://api.deepseek.com/v1/chat/completions",
                "base={base}"
            );
        }
        assert_eq!(
            join_upstream_url("https://api.deepseek.com", "/v1/chat/completions"),
            "https://api.deepseek.com/v1/chat/completions"
        );
    }

    #[test]
    fn auth_injection_per_scheme() {
        // Task 6:认证形态由路由**显式**携带,不再按 protocol 推断。
        assert!(matches!(
            auth_injection_for(RouteAuth::XApiKey, Some("k"), None),
            AuthInjection::XApiKey(_)
        ));
        assert!(matches!(
            auth_injection_for(RouteAuth::Bearer, Some("k"), None),
            AuthInjection::Bearer(_)
        ));
        // 无凭据 / 显式 Passthrough 一律不注入(OAuth 透传,D1)。
        assert!(matches!(
            auth_injection_for(RouteAuth::Bearer, None, None),
            AuthInjection::Passthrough
        ));
        assert!(matches!(
            auth_injection_for(RouteAuth::XApiKey, None, None),
            AuthInjection::Passthrough
        ));
        // 显式 Passthrough 即使带凭据也不注入(占位符绝不回填)。
        assert!(matches!(
            auth_injection_for(RouteAuth::Passthrough, Some("k"), None),
            AuthInjection::Passthrough
        ));
    }

    /// 2026-10-28(第十轮 review M4):`AuthInjection` 携带真实凭据(token /
    /// ChatGPT 账号身份)—— Debug 必须**手写 redacted**,任何 `{:?}` 都不得
    /// 含本体(误日志 / panic 携带)。
    #[test]
    fn auth_injection_debug_is_redacted() {
        for injection in [
            AuthInjection::XApiKey("SECRET-API-KEY".to_string()),
            AuthInjection::Bearer("SECRET-BEARER".to_string()),
            AuthInjection::BearerAccount {
                token: "SECRET-BEARER".to_string(),
                account_id: "SECRET-ACCOUNT".to_string(),
            },
        ] {
            let dbg = format!("{injection:?}");
            for secret in ["SECRET-API-KEY", "SECRET-BEARER", "SECRET-ACCOUNT"] {
                assert!(!dbg.contains(secret), "Debug 不得含 {secret}: {dbg}");
            }
            assert!(dbg.contains("<redacted>"), "必须标注已脱敏: {dbg}");
        }
        // Passthrough 无凭据,照常输出(便于诊断)。
        assert_eq!(format!("{:?}", AuthInjection::Passthrough), "Passthrough");
    }

    /// 2026-10-27(OpenAI ChatGPT 订阅):Bearer + `chatgpt-account-id`
    /// 同时注入;无账号身份时退回纯 Bearer(壳层根本不装配这种路由 ——
    /// 缺 account id 的 ChatGPT 路由按「无可用凭据」处理)。
    #[test]
    fn chatgpt_bearer_carries_account_id_header() {
        let injection = auth_injection_for(RouteAuth::Bearer, Some("tok"), Some("acct-1"));
        assert!(matches!(injection, AuthInjection::BearerAccount { .. }));
        let mut h = HeaderMap::new();
        injection.apply(&mut h).unwrap();
        assert_eq!(h.get("authorization").unwrap(), "Bearer tok");
        assert_eq!(h.get("chatgpt-account-id").unwrap(), "acct-1");

        // 空账号身份 → 纯 Bearer(不写空身份头)。
        let plain = auth_injection_for(RouteAuth::Bearer, Some("tok"), Some("  "));
        let mut h2 = HeaderMap::new();
        plain.apply(&mut h2).unwrap();
        assert_eq!(h2.get("authorization").unwrap(), "Bearer tok");
        assert!(h2.get("chatgpt-account-id").is_none());
    }

    /// `chatgpt-account-id` 必须在保留名表里(入站伪造被剥离 + 自定义头
    /// 注入被拒)。
    #[test]
    fn chatgpt_account_id_is_reserved_header() {
        assert!(is_reserved_extra_header_name("chatgpt-account-id"));
        assert!(is_reserved_extra_header_name("ChatGPT-Account-Id"));
        let mut headers = HeaderMap::new();
        headers.insert(
            "chatgpt-account-id",
            HeaderValue::from_static("forged-account"),
        );
        strip_request_headers(&mut headers);
        assert!(
            headers.get("chatgpt-account-id").is_none(),
            "入站伪造的账号身份头必须被剥掉"
        );
    }

    #[test]
    fn minor_task6_chatgpt_url_rejects_non_https() {
        for base in [
            "http://chatgpt.com",
            "ftp://chatgpt.com",
            "ws://chatgpt.com",
            "file:///tmp/test",
        ] {
            assert!(chatgpt_upstream_url(base).is_err(), "must reject {base}");
        }
    }

    /// ChatGPT 上游 URL:精确 `/backend-api/codex/responses`,绝不
    /// `/backend-api/codex/v1/responses`。
    #[test]
    fn chatgpt_upstream_url_is_exact_responses_path() {
        assert_eq!(
            chatgpt_upstream_url("https://chatgpt.com/backend-api/codex").unwrap(),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        // base 带尾斜杠 / 多余路径段都不影响(origin 重拼)。
        assert_eq!(
            chatgpt_upstream_url("https://chatgpt.com/backend-api/codex/").unwrap(),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        // 非法 base → Err(fail-closed,不猜)。
        assert!(chatgpt_upstream_url("not a url").is_err());
    }

    #[test]
    fn apply_writes_expected_header() {
        let mut h = HeaderMap::new();
        AuthInjection::XApiKey("sk-real".into())
            .apply(&mut h)
            .unwrap();
        assert_eq!(h.get("x-api-key").unwrap(), "sk-real");
        assert!(h.get("authorization").is_none());

        let mut h2 = HeaderMap::new();
        AuthInjection::Bearer("tok".into()).apply(&mut h2).unwrap();
        assert_eq!(h2.get("authorization").unwrap(), "Bearer tok");

        let mut h3 = HeaderMap::new();
        AuthInjection::Passthrough.apply(&mut h3).unwrap();
        assert!(h3.is_empty()); // no-op,回填是调用方职责
    }
    #[test]
    fn placeholder_never_passes_assert() {
        let mut h = HeaderMap::new();
        h.insert(
            "authorization",
            HeaderValue::from_static("Bearer kayagw_kimi-code_ab12"),
        );
        assert!(assert_no_placeholder_upstream(&h).is_err());
        let mut h2 = HeaderMap::new();
        h2.insert("x-api-key", HeaderValue::from_static("sk-real"));
        assert!(assert_no_placeholder_upstream(&h2).is_ok());
        // x-api-key 携带占位形态同样拦
        let mut h3 = HeaderMap::new();
        h3.insert("x-api-key", HeaderValue::from_static("kayagw_codex_x9"));
        assert!(assert_no_placeholder_upstream(&h3).is_err());
        // 非法 UTF-8 头值不得绕过断言(字节级 fail-closed)
        let mut h4 = HeaderMap::new();
        h4.insert(
            "authorization",
            HeaderValue::from_bytes(b"Bearer \xff\xfekayagw_evil").unwrap(),
        );
        assert!(assert_no_placeholder_upstream(&h4).is_err());
    }

    #[test]
    fn extra_headers_inject_skip_and_resolve() {
        let mut h = HeaderMap::new();
        // 入站自带同名头(大小写不敏感)→ 跳过
        h.insert("X-Custom-Auth", HeaderValue::from_static("agent-value"));
        let extra = vec![
            ("x-custom-auth".to_string(), "provider-value".to_string()),
            ("x-trace".to_string(), "lit".to_string()),
            (
                "x-opencode-session".to_string(),
                "$KAYA_SESSION_FINGERPRINT".to_string(),
            ),
        ];
        let n = inject_extra_headers(&mut h, &extra, &|t| {
            if t.starts_with("$KAYA_") {
                None
            } else {
                Some(t.to_string())
            }
        });
        assert_eq!(n, 1, "只注入字面值 x-trace");
        assert_eq!(
            h.get("x-custom-auth").unwrap(),
            "agent-value",
            "入站自带优先"
        );
        assert_eq!(h.get("x-trace").unwrap(), "lit");
        assert!(
            h.get("x-opencode-session").is_none(),
            "哨兵未求值 → 跳过,不漏字面量"
        );
    }

    /// 非法头值按「跳过该头」降级(spec §4.5),不阻断请求。
    #[test]
    fn extra_headers_invalid_value_fail_open() {
        let mut h = HeaderMap::new();
        let extra = vec![
            ("bad name".to_string(), "v".to_string()),
            ("x-bad-value".to_string(), "ok".to_string()),
        ];
        let n = inject_extra_headers(&mut h, &extra, &|t| {
            if t == "ok" {
                // 控制字符:HeaderValue 拒绝
                Some("a\u{7}b".to_string())
            } else {
                Some(t.to_string())
            }
        });
        assert_eq!(n, 0, "非法头名 + 非法头值都跳过");
        assert!(h.is_empty());
    }

    #[test]
    fn reserved_name_table_matches_strip_set() {
        for name in [
            "authorization",
            "x-api-key",
            "host",
            "content-length",
            "proxy-authorization",
        ] {
            assert!(is_reserved_extra_header_name(name), "{name}");
        }
        assert!(!is_reserved_extra_header_name("x-opencode-session"));
    }

    #[test]
    fn request_strips_headers_named_by_every_connection_field() {
        let mut headers = HeaderMap::new();
        headers.append(
            "connection",
            HeaderValue::from_static("keep-alive, X-First"),
        );
        headers.append("connection", HeaderValue::from_static("X-Second, x-third"));
        for name in ["x-first", "x-second", "x-third", "x-end-to-end"] {
            headers.insert(name, HeaderValue::from_static("fixture"));
        }

        strip_request_headers(&mut headers);

        for name in ["connection", "x-first", "x-second", "x-third"] {
            assert!(!headers.contains_key(name), "{name} must be stripped");
        }
        assert_eq!(headers["x-end-to-end"], "fixture");
    }

    #[test]
    fn response_strips_headers_named_by_every_connection_field() {
        let mut headers = HeaderMap::new();
        headers.append(
            "connection",
            HeaderValue::from_static("keep-alive, X-First"),
        );
        headers.append("connection", HeaderValue::from_static("X-Second, x-third"));
        for name in ["x-first", "x-second", "x-third", "x-end-to-end"] {
            headers.insert(name, HeaderValue::from_static("fixture"));
        }

        strip_response_headers(&mut headers);

        for name in ["connection", "x-first", "x-second", "x-third"] {
            assert!(!headers.contains_key(name), "{name} must be stripped");
        }
        assert_eq!(headers["x-end-to-end"], "fixture");
    }

    #[test]
    fn connection_invalid_segment_does_not_hide_valid_neighbors() {
        let mut headers = HeaderMap::new();
        headers.append(
            "connection",
            HeaderValue::from_bytes(b" X-First\t, \xff,\tX-Second ").unwrap(),
        );
        for name in ["x-first", "x-second", "x-end-to-end"] {
            headers.insert(name, HeaderValue::from_static("fixture"));
        }

        for strip in [strip_request_headers, strip_response_headers] {
            let mut stripped = headers.clone();
            strip(&mut stripped);
            assert!(!stripped.contains_key("x-first"));
            assert!(!stripped.contains_key("x-second"));
            assert_eq!(stripped["x-end-to-end"], "fixture");
        }
    }

    /// 2026-10-21(final fix wave · review M2):保留名表与剥离表必须**集合
    /// 相等** —— 旧断言只抽查 5 个名字,两份字面量副本漂移了也不会红。
    /// 现在做**行为级**集合相等:表里每个名字都必须既被保留名判定命中、
    /// 又确实被出站剥离;表外名字(除 proxy-* 前缀族)两者都不碰。
    #[test]
    fn reserved_name_set_equals_stripped_set() {
        let mut headers = HeaderMap::new();
        for name in RESERVED_HEADER_NAMES {
            headers.insert(
                HeaderName::from_str(name).unwrap(),
                HeaderValue::from_static("v"),
            );
        }
        // 表外的普通头 + proxy-* 前缀族(proxy-* 逐跳剥离,不在表里)。
        for name in ["x-opencode-session", "x-trace", "proxy-authorization"] {
            headers.insert(
                HeaderName::from_str(name).unwrap(),
                HeaderValue::from_static("v"),
            );
        }
        strip_request_headers(&mut headers);
        let left: Vec<String> = headers
            .keys()
            .map(|k| k.as_str().to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        // 表里的 11 个名字全被剥掉;proxy-* 族也被剥掉;表外的两个留下。
        for name in RESERVED_HEADER_NAMES {
            assert!(!headers.contains_key(name), "{name} 必须被剥离");
            assert!(is_reserved_extra_header_name(name), "{name} 必须是保留名");
        }
        assert!(
            !headers.contains_key("proxy-authorization"),
            "proxy-* 族被剥"
        );
        assert!(headers.contains_key("x-opencode-session"));
        assert!(headers.contains_key("x-trace"));
        assert_eq!(
            left,
            vec!["x-opencode-session".to_string(), "x-trace".to_string()]
        );
    }

    /// 2026-10-21(review M3):自定义头**值**的占位符形态判定(库侧 upsert
    /// 闸与网关请求期硬断言共用)。
    #[test]
    fn value_placeholder_shape_detects_alias_and_token() {
        assert!(value_has_placeholder_shape("kaya/m_1a2b3c4d"));
        assert!(value_has_placeholder_shape("kayagw_kimi-code_0123"));
        assert!(value_has_placeholder_shape("prefix-kaya/x"));
        assert!(!value_has_placeholder_shape("plain-value"));
        assert!(!value_has_placeholder_shape(""));
    }

    /// 注入头同样过占位符硬断言:占位 token(`kayagw_`)与别名(`kaya/`)
    /// 两种形态都绝不出网关。
    #[test]
    fn extra_headers_placeholder_assert_covers_injected() {
        let extra = vec![("x-trace".to_string(), "lit".to_string())];
        let mut ok = HeaderMap::new();
        ok.insert("x-trace", HeaderValue::from_static("lit"));
        assert!(assert_extra_headers_no_placeholder(&ok, &extra).is_ok());

        let mut tok = HeaderMap::new();
        tok.insert("x-trace", HeaderValue::from_static("kayagw_a_b"));
        assert!(assert_extra_headers_no_placeholder(&tok, &extra).is_err());

        let mut alias = HeaderMap::new();
        alias.insert("x-trace", HeaderValue::from_static("kaya/m_1a2b3c4d"));
        assert!(assert_extra_headers_no_placeholder(&alias, &extra).is_err());
    }

    #[test]
    fn production_consumer_token_prefix_never_passes_outbound_assertions() {
        let token = format!(
            "{}{}",
            crate::gateway::consumer_capability::PROD_CAPABILITY_PREFIX,
            "a".repeat(64)
        );
        for (name, val) in [
            ("authorization", format!("Bearer {token}")),
            ("x-api-key", token.clone()),
            ("chatgpt-account-id", token.clone()),
        ] {
            let mut h = HeaderMap::new();
            h.insert(
                HeaderName::from_str(name).unwrap(),
                HeaderValue::from_str(&val).unwrap(),
            );
            assert!(
                assert_no_placeholder_upstream(&h).is_err(),
                "{name} 携带 kayacp_ 必须被出站断言拦截"
            );
        }

        // 非法 UTF-8 头值同样不能绕过 kayacp_ 字节级扫描。
        let mut raw = HeaderMap::new();
        raw.insert(
            "authorization",
            HeaderValue::from_bytes(b"Bearer \xff\xfekayacp_deadbeef").unwrap(),
        );
        assert!(assert_no_placeholder_upstream(&raw).is_err());

        // 自定义头硬断言与值形态判定同步拦 kayacp_。
        let extra = vec![("x-trace".to_string(), "lit".to_string())];
        let mut extra_tok = HeaderMap::new();
        extra_tok.insert("x-trace", HeaderValue::from_str(&token).unwrap());
        assert!(assert_extra_headers_no_placeholder(&extra_tok, &extra).is_err());
        let mut extra_raw = HeaderMap::new();
        extra_raw.insert(
            "x-trace",
            HeaderValue::from_bytes(b"\xff\xfekayacp_deadbeef").unwrap(),
        );
        assert!(assert_extra_headers_no_placeholder(&extra_raw, &extra).is_err());
        assert!(value_has_placeholder_shape(&token));
    }

    #[test]
    fn strip_hop_by_hop() {
        let mut h = HeaderMap::new();
        for (k, v) in [
            ("host", "127.0.0.1:15721"),
            ("connection", "keep-alive, x-hop-custom"),
            ("content-length", "123"),
            ("transfer-encoding", "chunked"),
            ("authorization", "Bearer kayagw_a_b"),
            ("x-api-key", "kayagw_a_b"),
            ("accept-encoding", "gzip"),
            ("proxy-authorization", "Basic x"),
            ("proxy-authenticate", "Basic y"),
            // RFC 9110 §7.6.1 逐跳头全集(T7 收口 T6 Minor defer)
            ("keep-alive", "timeout=5"),
            ("te", "trailers"),
            ("trailer", "X-Checksum"),
            ("upgrade", "h2c"),
            // Connection 点名的自定义逐跳头
            ("x-hop-custom", "must-go"),
        ] {
            h.insert(k, HeaderValue::from_static(v));
        }
        h.insert("content-type", HeaderValue::from_static("application/json"));
        h.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        strip_request_headers(&mut h);
        for gone in [
            "host",
            "connection",
            "content-length",
            "transfer-encoding",
            "authorization",
            "x-api-key",
            "accept-encoding",
            "proxy-authorization",
            "proxy-authenticate",
            "keep-alive",
            "te",
            "trailer",
            "upgrade",
            "x-hop-custom",
        ] {
            assert!(h.get(gone).is_none(), "{gone} 应被剥");
        }
        // 端到端头保留
        assert!(h.get("content-type").is_some());
        assert!(h.get("anthropic-version").is_some());
    }

    #[test]
    fn strip_response_hop_by_hop() {
        let mut h = HeaderMap::new();
        for (k, v) in [
            ("connection", "keep-alive, x-resp-hop"),
            ("content-length", "42"),
            ("transfer-encoding", "chunked"),
            ("content-encoding", "gzip"),
            ("keep-alive", "timeout=5"),
            ("te", "trailers"),
            ("trailer", "X-Checksum"),
            ("upgrade", "h2c"),
            ("x-resp-hop", "must-go"),
        ] {
            h.insert(k, HeaderValue::from_static(v));
        }
        h.insert("content-type", HeaderValue::from_static("application/json"));
        strip_response_headers(&mut h);
        for gone in [
            "connection",
            "content-length",
            "transfer-encoding",
            "content-encoding",
            "keep-alive",
            "te",
            "trailer",
            "upgrade",
            "x-resp-hop",
        ] {
            assert!(h.get(gone).is_none(), "{gone} 应被剥");
        }
        assert!(h.get("content-type").is_some());
    }
}
