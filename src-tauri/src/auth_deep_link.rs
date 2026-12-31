//! Round-137: `kaya://auth/wechat-callback` deep link 的 fragment 解析 +
//! 日志脱敏。
//!
//! 安全契约(spec §3.5 原则 6 + §8):
//! - fragment 里的 has_access / user_id 是**不可信输入**,不解析不使用;
//!   唯一 entitlement 权威是 `/auth/refresh` 的服务端响应
//! - **永不 log 完整 URL**(fragment 含 access_token + refresh_token)——
//!   统一走 `redact_deep_link_for_log`,只输出 scheme + host + 参数名/长度
//!
//! 详见 `docs/superpowers/specs/2026-07-30-kaya-yunhou-oauth-integration-design.md` §6.5

use std::collections::HashMap;

/// deep link fragment 的解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FragmentOutcome {
    /// 拿到 token 对(内容仍不可信,必须过 `/auth/refresh` 验证)。
    Tokens {
        access_token: String,
        refresh_token: String,
    },
    /// 账号服务端 错误转发(`redirectWithErrorFragment`):`#error=...&error_description=...`
    /// 或 `#error=auth_failed&reason=...`。
    Error { error: String, description: String },
    /// fragment 缺 token / 为空。
    Invalid(&'static str),
}

/// 只处理 `kaya://auth/wechat-callback`(prod)和 `kaya-dev://auth/wechat-callback`(dev)。
/// spec §6.1:dev/prod scheme 隔离,避免 LaunchServices 把 token 路由到另一个 app。
///
/// spec §8 要求 scheme + host + path **组件级精确匹配**(不是字符串
/// starts_with —— `kaya://auth/wechat-callbackMALICIOUS` 必须拒)。
/// `url::Url::parse` 会 lowercase scheme,但对 kaya 这种非 special
/// scheme **不** lowercase host(opaque host),所以 host 用
/// `eq_ignore_ascii_case` 显式归一(RFC 3986:scheme + host 大小写
/// 不敏感,path 大小写敏感)。query / fragment 不参与判定。
fn is_auth_callback_url(url: &url::Url, schemes: &[&str], path: &str) -> bool {
    schemes.contains(&url.scheme())
        && url
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("auth"))
        && url.path() == path
        && url.port().is_none() // kaya://auth:8080/... 拒
        && url.username().is_empty() // kaya://evil@auth/... 拒
        && url.password().is_none() // kaya://:pass@auth/... 拒
}

pub fn is_wechat_callback_url(url: &url::Url) -> bool {
    is_auth_callback_url(url, &["kaya", "kaya-dev"], "/wechat-callback")
}

/// 只处理 `kaya-intl://auth/github-callback`(intl-prod)和
/// `kaya-intl-dev://auth/github-callback`(intl-staging)。判定规则与
/// wechat callback 完全相同(组件级精确匹配 + 拒 port/userinfo)。
pub fn is_github_callback_url(url: &url::Url) -> bool {
    is_auth_callback_url(url, &["kaya-intl", "kaya-intl-dev"], "/github-callback")
}

/// 只处理 `kaya-intl://auth/google-callback`(intl-prod)和
/// `kaya-intl-dev://auth/google-callback`(intl-staging)。判定规则与
/// github callback 完全相同(组件级精确匹配 + 拒 port/userinfo)。
pub fn is_google_callback_url(url: &url::Url) -> bool {
    is_auth_callback_url(url, &["kaya-intl", "kaya-intl-dev"], "/google-callback")
}

/// 处理全部四个部署维度的 `…://billing/callback`:`kaya`(cn-prod)、
/// `kaya-dev`(cn-staging)、`kaya-intl`(intl-prod)、`kaya-intl-dev`
/// (intl-staging)—— 官网收银台支付完成后的唤起回跳。判定规则与
/// `is_wechat_callback_url` 相同(组件级精确匹配 + 拒 port/userinfo);
/// query(status / order_id)不参与判定,也不可信 —— 只当"该刷新
/// entitlement 了"的信号,权威仍是 `/auth/refresh` 响应。
pub fn is_billing_callback_url(url: &url::Url) -> bool {
    matches!(
        url.scheme(),
        "kaya" | "kaya-dev" | "kaya-intl" | "kaya-intl-dev"
    ) && url
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("billing"))
        && url.path() == "/callback"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

/// 解析 fragment。**不解析 has_access / user_id**(不可信输入,spec §3.5 原则 6)。
///
/// 两个有意语义,勿"修复":
/// - 重复 key 时 `HashMap::collect` 是 **last-wins** —— 攻击者塞两个
///   `token=` 也只会拿到一个;反正 token 在过 `/auth/refresh` 验证前
///   一律不可信,last-wins vs first-wins 不改变安全边界。
/// - `form_urlencoded` 会把 `+` 解码成空格 —— 这是标准 form 语义;
///   若 token 真含空格,`/auth/refresh` 会 401 安全失败,不会误授权。
pub fn parse_oauth_fragment(fragment: &str) -> FragmentOutcome {
    let params: HashMap<String, String> = url::form_urlencoded::parse(fragment.as_bytes())
        .into_owned()
        .collect();
    // error-wins 是有意顺序:fragment 同时含 error + token 时优先报错误
    // (error 是 账号服务端 显式转发的结果;同包的 token 不可信,不能
    // 因为碰巧带了 token 就把明确的错误吞掉)。
    if let Some(err) = params.get("error") {
        let description = params
            .get("error_description")
            .or_else(|| params.get("reason"))
            .cloned()
            .unwrap_or_default();
        return FragmentOutcome::Error {
            error: err.clone(),
            description,
        };
    }
    match (params.get("token"), params.get("refresh_token")) {
        (Some(at), Some(rt)) if !at.is_empty() && !rt.is_empty() => FragmentOutcome::Tokens {
            access_token: at.clone(),
            refresh_token: rt.clone(),
        },
        _ => FragmentOutcome::Invalid("missing token in deep link fragment"),
    }
}

/// 日志脱敏:只输出 scheme://host/path + fragment 参数名和值长度。
/// **永不输出参数值** —— fragment 含 access_token + refresh_token(spec §8)。
///
/// 参数名也可能含控制字符(percent-decode 后的 `%0a` 等)——直接拼进
/// 日志会造成行注入,所以 key 先过 `sanitize_log_key`。
pub fn redact_deep_link_for_log(url: &url::Url) -> String {
    let mut s = format!(
        "{}://{}{}",
        url.scheme(),
        url.host_str().unwrap_or(""),
        url.path()
    );
    if let Some(fragment) = url.fragment() {
        // 空 fragment(URL 以 `#` 结尾)不输出尾 `#`,保持与无 fragment 一致。
        if !fragment.is_empty() {
            let names: Vec<String> = url::form_urlencoded::parse(fragment.as_bytes())
                .map(|(k, v)| format!("{}(len={})", sanitize_log_key(&k), v.len()))
                .collect();
            s.push('#');
            s.push_str(&names.join("&"));
        }
    }
    s
}

/// 把日志 key 里的控制字符替换成 `?`,防日志行注入。
pub fn sanitize_log_key(key: &str) -> String {
    key.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_url_accepts_kaya_and_kaya_dev() {
        assert!(is_wechat_callback_url(
            &url::Url::parse("kaya://auth/wechat-callback#token=a&refresh_token=b").unwrap()
        ));
        assert!(is_wechat_callback_url(
            &url::Url::parse("kaya-dev://auth/wechat-callback#token=a&refresh_token=b").unwrap()
        ));
    }

    #[test]
    fn callback_url_rejects_others() {
        assert!(!is_wechat_callback_url(
            &url::Url::parse("https://www.yunhouai.com/auth/kaya-bridge").unwrap()
        ));
        assert!(!is_wechat_callback_url(
            &url::Url::parse("kaya://other/path#token=a").unwrap()
        ));
        assert!(!is_wechat_callback_url(
            &url::Url::parse("notkaya://auth/wechat-callback#token=a").unwrap()
        ));
    }

    #[test]
    fn callback_url_rejects_port_and_userinfo() {
        let with_port =
            url::Url::parse("kaya://auth:8080/wechat-callback#token=a&refresh_token=b").unwrap();
        assert!(!is_wechat_callback_url(&with_port));
        let with_user =
            url::Url::parse("kaya://evil@auth/wechat-callback#token=a&refresh_token=b").unwrap();
        assert!(!is_wechat_callback_url(&with_user));
    }

    #[test]
    fn callback_url_rejects_password_only_userinfo() {
        // username 为空但 password 存在 —— `username().is_empty()` 单独不够。
        let with_pass =
            url::Url::parse("kaya://:pass@auth/wechat-callback#token=a&refresh_token=b").unwrap();
        assert!(!is_wechat_callback_url(&with_pass));
    }

    #[test]
    fn callback_url_rejects_path_suffix_attack() {
        // starts_with 时代的漏洞:`wechat-callback` 后面拼任意后缀也会通过。
        assert!(!is_wechat_callback_url(
            &url::Url::parse("kaya://auth/wechat-callbackMALICIOUS#token=a").unwrap()
        ));
    }

    #[test]
    fn callback_url_accepts_case_variant_scheme_and_host() {
        // url::Url::parse lowercase scheme + host → 大小写变体应收。
        let url = url::Url::parse("KAYA://AUTH/wechat-callback#token=a&refresh_token=b").unwrap();
        assert!(is_wechat_callback_url(&url));
    }

    #[test]
    fn callback_url_ignores_query() {
        // query 不影响判定(只匹配 scheme + host + path 组件)。
        let url =
            url::Url::parse("kaya://auth/wechat-callback?x=1#token=a&refresh_token=b").unwrap();
        assert!(is_wechat_callback_url(&url));
    }

    #[test]
    fn billing_callback_url_accepts_kaya_and_kaya_dev() {
        assert!(is_billing_callback_url(
            &url::Url::parse("kaya://billing/callback?status=paid&order_id=o1").unwrap()
        ));
        assert!(is_billing_callback_url(
            &url::Url::parse("kaya-dev://billing/callback?status=paid").unwrap()
        ));
        // 无 query 也收(唤起本身就是信号)。
        assert!(is_billing_callback_url(
            &url::Url::parse("kaya://billing/callback").unwrap()
        ));
    }

    #[test]
    fn billing_callback_url_rejects_others() {
        // auth host / 其他 path / 其他 scheme 都拒。
        assert!(!is_billing_callback_url(
            &url::Url::parse("kaya://auth/wechat-callback#token=a&refresh_token=b").unwrap()
        ));
        assert!(!is_billing_callback_url(
            &url::Url::parse("kaya://billing/callbackMALICIOUS?status=paid").unwrap()
        ));
        assert!(!is_billing_callback_url(
            &url::Url::parse("https://www.yunhouai.com/billing/callback?status=paid").unwrap()
        ));
        // port / userinfo 拒(与 wechat callback 同一规则)。
        assert!(!is_billing_callback_url(
            &url::Url::parse("kaya://billing:8080/callback?status=paid").unwrap()
        ));
        assert!(!is_billing_callback_url(
            &url::Url::parse("kaya://evil@billing/callback?status=paid").unwrap()
        ));
    }

    #[test]
    fn github_callback_url_accepts_kaya_intl_schemes() {
        assert!(is_github_callback_url(
            &url::Url::parse("kaya-intl://auth/github-callback#token=a&refresh_token=b").unwrap()
        ));
        assert!(is_github_callback_url(
            &url::Url::parse("kaya-intl-dev://auth/github-callback#token=a&refresh_token=b")
                .unwrap()
        ));
    }

    #[test]
    fn github_callback_url_rejects_cn_schemes_and_bad_paths() {
        assert!(!is_github_callback_url(
            &url::Url::parse("kaya://auth/github-callback#token=a").unwrap()
        ));
        assert!(!is_github_callback_url(
            &url::Url::parse("kaya-intl://auth/wechat-callback#token=a").unwrap()
        ));
        assert!(!is_github_callback_url(
            &url::Url::parse("kaya-intl://auth/github-callbackMALICIOUS#token=a").unwrap()
        ));
    }

    #[test]
    fn google_callback_url_accepts_kaya_intl_schemes() {
        assert!(is_google_callback_url(
            &url::Url::parse("kaya-intl://auth/google-callback#token=a&refresh_token=b").unwrap()
        ));
        assert!(is_google_callback_url(
            &url::Url::parse("kaya-intl-dev://auth/google-callback#token=a&refresh_token=b")
                .unwrap()
        ));
        assert!(is_google_callback_url(
            &url::Url::parse("KAYA-INTL://AUTH/google-callback?x=1#token=a&refresh_token=b")
                .unwrap()
        ));
    }

    #[test]
    fn google_callback_url_rejects_cn_schemes_bad_paths_port_and_userinfo() {
        assert!(!is_google_callback_url(
            &url::Url::parse("kaya://auth/google-callback#token=a").unwrap()
        ));
        assert!(!is_google_callback_url(
            &url::Url::parse("kaya-dev://auth/google-callback#token=a").unwrap()
        ));
        assert!(!is_google_callback_url(
            &url::Url::parse("kaya-intl://auth/github-callback#token=a").unwrap()
        ));
        assert!(!is_google_callback_url(
            &url::Url::parse("kaya-intl://auth/wechat-callback#token=a").unwrap()
        ));
        assert!(!is_google_callback_url(
            &url::Url::parse("kaya-intl://auth/google-callbackMALICIOUS#token=a").unwrap()
        ));
        assert!(!is_google_callback_url(
            &url::Url::parse("kaya-intl://auth:8080/google-callback#token=a").unwrap()
        ));
        assert!(!is_google_callback_url(
            &url::Url::parse("kaya-intl://evil@auth/google-callback#token=a").unwrap()
        ));
        assert!(!is_google_callback_url(
            &url::Url::parse("kaya-intl://:pass@auth/google-callback#token=a").unwrap()
        ));
    }

    #[test]
    fn billing_callback_url_accepts_intl_schemes() {
        assert!(is_billing_callback_url(
            &url::Url::parse("kaya-intl://billing/callback?status=paid").unwrap()
        ));
        assert!(is_billing_callback_url(
            &url::Url::parse("kaya-intl-dev://billing/callback").unwrap()
        ));
    }

    #[test]
    fn parse_tokens_happy_path_any_order() {
        match parse_oauth_fragment("refresh_token=rt123&token=at456&user_id=u&has_access=true") {
            FragmentOutcome::Tokens {
                access_token,
                refresh_token,
            } => {
                assert_eq!(access_token, "at456");
                assert_eq!(refresh_token, "rt123");
            }
            other => panic!("expected Tokens, got {other:?}"),
        }
    }

    #[test]
    fn parse_missing_refresh_token_is_invalid() {
        assert!(matches!(
            parse_oauth_fragment("token=at456"),
            FragmentOutcome::Invalid(_)
        ));
    }

    #[test]
    fn parse_empty_fragment_is_invalid() {
        assert!(matches!(
            parse_oauth_fragment(""),
            FragmentOutcome::Invalid(_)
        ));
    }

    #[test]
    fn parse_empty_token_is_invalid() {
        assert!(matches!(
            parse_oauth_fragment("token=&refresh_token=rt"),
            FragmentOutcome::Invalid(_)
        ));
    }

    #[test]
    fn parse_error_wins_over_token() {
        // error + token 同时出现 → Error(error-wins 是有意顺序:不能因
        // 碰巧带 token 就吞掉 账号服务端 显式转发的错误)。
        match parse_oauth_fragment("error=auth_failed&reason=x&token=at&refresh_token=rt") {
            FragmentOutcome::Error { error, description } => {
                assert_eq!(error, "auth_failed");
                assert_eq!(description, "x");
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn parse_error_path_with_description() {
        match parse_oauth_fragment("error=access_denied&error_description=user%20refused") {
            FragmentOutcome::Error { error, description } => {
                assert_eq!(error, "access_denied");
                assert_eq!(description, "user refused");
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn parse_error_path_with_reason() {
        match parse_oauth_fragment("error=auth_failed&reason=wechat_upstream") {
            FragmentOutcome::Error { error, description } => {
                assert_eq!(error, "auth_failed");
                assert_eq!(description, "wechat_upstream");
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn parse_url_encoded_token_roundtrip() {
        // JWT 里可能出现的 base64url 字符 + percent 编码
        match parse_oauth_fragment("token=eyJ%2Babc&refresh_token=rt") {
            FragmentOutcome::Tokens { access_token, .. } => {
                assert_eq!(access_token, "eyJ+abc");
            }
            other => panic!("expected Tokens, got {other:?}"),
        }
    }

    #[test]
    fn redact_never_leaks_token_values() {
        let url = url::Url::parse(
            "kaya://auth/wechat-callback#token=SECRET_AT_123&refresh_token=SECRET_RT_456&user_id=u1&has_access=true",
        )
        .unwrap();
        let out = redact_deep_link_for_log(&url);
        assert!(!out.contains("SECRET_AT_123"), "leaked access token: {out}");
        assert!(
            !out.contains("SECRET_RT_456"),
            "leaked refresh token: {out}"
        );
        assert!(out.starts_with("kaya://auth/wechat-callback"), "out: {out}");
        assert!(out.contains("token(len=13)"), "out: {out}");
        assert!(out.contains("refresh_token(len=13)"), "out: {out}");
    }

    #[test]
    fn redact_sanitizes_control_chars_in_key_names() {
        // percent-decode 后的 key 可能含 \n 等控制字符 → 日志行注入。
        // key 里的控制字符必须替换成 `?`,且值永不出现。
        let url =
            url::Url::parse("kaya://auth/wechat-callback#tok%0aen=SECRET&refresh_token=r").unwrap();
        let out = redact_deep_link_for_log(&url);
        assert!(!out.contains('\n'), "log line injection via key: {out:?}");
        assert!(out.contains("tok?en(len=6)"), "out: {out}");
        assert!(!out.contains("SECRET"), "leaked value: {out}");
    }

    #[test]
    fn redact_handles_missing_fragment() {
        let url = url::Url::parse("kaya://auth/wechat-callback").unwrap();
        assert_eq!(
            redact_deep_link_for_log(&url),
            "kaya://auth/wechat-callback"
        );
    }

    #[test]
    fn redact_handles_empty_fragment_no_trailing_hash() {
        // URL 以 `#` 结尾(fragment == Some("")) → 不输出尾 `#`。
        let url = url::Url::parse("kaya://auth/wechat-callback#").unwrap();
        assert_eq!(url.fragment(), Some(""));
        assert_eq!(
            redact_deep_link_for_log(&url),
            "kaya://auth/wechat-callback"
        );
    }
}
