//! Task 7 覆盖网:应用内所有剩余 HTTP 出口必须经 `net::proxy_reqwest`
//! 构造(禁止继续 `.no_proxy()` 直连),并用录制代理证明请求真的走了
//! 代理 / 回环目标按契约绕过。
//!
//! 两类测试:
//! - source tripwire:锁「真实调用形态」+ 生产区无 `.no_proxy()`;
//! - recording-proxy 集成测试:夹具来自 `net::proxy_test_support`,每个
//!   守卫测试都持 [`ProxyRuntimeTestGuard`] 且必须是 current_thread
//!   (`#[tokio::test]` 默认),详见夹具模块文档。
//!
//! 豁免说明(2026-10-30 复审):以下 **8 个 src-tauri 站点**(7 个文件)
//! 没有 live recording test,只有 source-shape tripwire + `proxy_reqwest`
//! 适配器集成测试:
//! - `auth_tauri` ×2(`fetch_user_via_refresh` / `auth_logout`)
//! - `chat_models_tauri` / `model_discovery` / `model_test_connection`
//! - `usage_tauri`
//! - `channel_tauri`(`probe_feishu_platform`)
//! - `update_check`
//!
//! `remote_tauri`已有401刷新期间切代理的录制测试;
//! `usage_upload_tauri` 已有 src-tauri 侧 live recording test(懒构造 +
//! 代次切换 + worker 启动恢复),不在豁免名单内;
//! `auth_tauri::fetch_intl_provider_from_identities_at` 在 `src-tauri` 侧有
//! 真实录制代理与代理不可用 fail-closed 测试,不在豁免名单内。
//!
//! `updater_install` 的 proxy 解析/应用两段在 src-tauri 侧有 recording
//! proxy 测试(absolute-form + Basic auth + 回环 bypass + fail-closed),
//! 但不驱动 tauri-plugin-updater 的 check/download 全链路(需要真实
//! `AppHandle`),因此仍以函数体 tripwire 锁调用形态。
//!
//! 原因:这些站点依赖 `tauri::AppHandle` / keychain / 全局 AuthState,在
//! kaya-core 的 current_thread recording fixture 里无法低成本隔离;它们
//! 与 kaya-core 内同族出口共用同一个 `build_reqwest12` 适配器,适配器本身
//! 已有录制代理集成测试。tripwire 按函数体切片,锁住每个站点真实调用形态。

use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::net::proxy::{
    install, install_unavailable, ProxyProtocol, ProxyScope, ResolvedProxyConfig,
};
use crate::net::proxy_test_support::{
    authenticated, expected_proxy_authorization, resolved, spawn_http_proxy, spawn_target,
    ProxyAuth, ProxyRuntimeTestGuard,
};

// ─── source tripwire ──────────────────────────────────────────────────────

const KAYA_CORE_CALL: &str = "crate::net::proxy_reqwest::build_reqwest12_for(";
const TAURI_CALL: &str = "kaya_core::net::proxy_reqwest::build_reqwest12_for(";
/// 长连接 WS 出口:IM / relay 的升级握手必须经应用级代理连接器
/// (直连 / HTTP(S) CONNECT / SOCKS5 由其运行态决定;不可用 fail closed)。
const KAYA_CORE_WS_CALL: &str = "crate::net::proxy_ws::connect_proxy_ws_for(";
/// relay 需要透传 tungstenite `WebSocketConfig`(帧上限)的变体。
const KAYA_CORE_WS_CONFIG_CALL: &str = "crate::net::proxy_ws::connect_proxy_ws_for_with_config(";
/// 长连接必须订阅代理代次变化(变化 → 既有 close/reconnect 路径重连)。
const KAYA_CORE_PROXY_SUBSCRIBE: &str = "crate::net::proxy::subscribe_proxy_changes_since(";
/// updater 只能拿到 reqwest 0.13 builder(插件 `configure_client` 钩子),
/// 因此走「解析 proxy」+「应用到 builder」两个 adapter 出口。
const TAURI_13_RESOLVE: &str = "kaya_core::net::proxy_reqwest::reqwest13_proxies(";
const TAURI_13_APPLY: &str = "kaya_core::net::proxy_reqwest::apply_reqwest13_proxies(";
/// feishu 绕过 `LarkClientBuilder` 后,`Config.req_timeout` 不再被消费;
/// 真正的 REST deadline 必须在 reqwest builder 上,且只能出现一次。
const FEISHU_REST_TIMEOUT: &str = "reqwest::Client::builder().timeout(Duration::from_secs(15))";
/// updater 的真实出口 = 解析 proxy + 把钩子挂进插件 builder。只锁 helper
/// 内部调用不够:删掉 `.configure_client(..)` 会静默回退到 env/系统代理。
const UPDATER_INSTALL_RESOLVE: &str = "resolve_updater_proxy()?";
const UPDATER_INSTALL_CONFIGURE: &str = ".configure_client(apply_current_updater_proxy)";

struct Site {
    label: &'static str,
    source: &'static str,
    call: &'static str,
    /// 生产函数/方法签名里的唯一片段 —— 从它起按花括号配对切出完整
    /// 函数体,只在该块内计数(不做全文件计数)。
    item: &'static str,
    /// 该函数体内真实构造器调用点的数量。
    calls: usize,
}

fn sites() -> Vec<Site> {
    vec![
        Site {
            label: "Codex Git smart HTTP and GitHub API",
            source: include_str!("../chat_runtime/codex_remote/http.rs"),
            call: KAYA_CORE_CALL,
            item: "fn client() -> Result<reqwest::Client, ToolError> {",
            calls: 1,
        },
        Site {
            label: "kaya-core audit judge transport",
            source: include_str!("audit_judge.rs"),
            call: "super::proxy_reqwest::build_reqwest12_for(",
            item: "pub async fn fetch(",
            calls: 1,
        },
        Site {
            label: "kaya-core tavily client",
            source: include_str!("../llm/tools/tavily/client.rs"),
            call: KAYA_CORE_CALL,
            // `new()` / `with_base_url()` / 代次刷新共用 `build_http()`
            // 一个出口;锁定该函数体即可,且不会再误把 cfg(test)
            // 构造器算作生产出口。
            item: "fn build_http() -> Result<reqwest::Client, String> {",
            calls: 1,
        },
        Site {
            label: "kaya-core oauth device_code",
            source: include_str!("../oauth/device_code.rs"),
            call: KAYA_CORE_CALL,
            item: "fn oauth_client(proxy_scope: ProxyScope) -> Result<reqwest::Client, String> {",
            calls: 1,
        },
        Site {
            label: "kaya-core oauth openai",
            source: include_str!("../oauth/openai.rs"),
            call: KAYA_CORE_CALL,
            item: "fn client(proxy_scope: ProxyScope) -> Result<reqwest::Client, String> {",
            calls: 1,
        },
        Site {
            label: "kaya-core OAuth device_code refresh proxy generation",
            source: include_str!("../oauth/device_code.rs"),
            call: "build_reqwest12_with_generation(",
            item: "async fn refresh_attempt(",
            calls: 1,
        },
        Site {
            label: "kaya-core OAuth device_code refresh transmit",
            source: include_str!("../oauth/device_code.rs"),
            call: "send_with_authority(",
            item: "async fn refresh_attempt(",
            calls: 1,
        },
        Site {
            label: "kaya-core OAuth OpenAI refresh proxy generation",
            source: include_str!("../oauth/openai.rs"),
            call: "build_reqwest12_with_generation(",
            item: "async fn post_json_bounded(",
            calls: 1,
        },
        Site {
            label: "kaya-core OAuth OpenAI refresh transmit",
            source: include_str!("../oauth/openai.rs"),
            call: "send_with_authority(",
            item: "async fn post_json_bounded(",
            calls: 1,
        },
        Site {
            label: "kaya-core usage_probe",
            source: include_str!("../usage_probe.rs"),
            call: KAYA_CORE_CALL,
            item: "pub(crate) async fn probe_with_credential(",
            calls: 1,
        },
        Site {
            label: "kaya-core slack",
            source: include_str!("../channels/slack.rs"),
            call: KAYA_CORE_CALL,
            // `new` / 代次刷新共用 `build_slack_http()` 一个出口;锁定
            // 该函数体即可(启动与运行时重建都必须过代理感知构造器)。
            item: "fn build_slack_http() -> Result<reqwest::Client, String> {",
            calls: 1,
        },
        Site {
            label: "kaya-core slack live",
            source: include_str!("../channels/slack.rs"),
            call: "&build_slack_http,",
            // 每轮连接尝试都重建 REST client(代理设置变化后下一轮即
            // 用新配置,不冻结启动时 client);删掉这行会静默复用旧代理。
            item: "pub async fn run_slack_bot_live(",
            calls: 1,
        },
        Site {
            label: "kaya-core feishu client",
            source: include_str!("../channels/feishu.rs"),
            call: KAYA_CORE_CALL,
            // `build_lark_client` 是 open-lark REST / token 的唯一 client
            // 构造点;LarkClient 与 ImService 共用同一 Config。
            item: "pub fn build_lark_client(cfg: &FeishuConfig) -> Result<LarkClient, String> {",
            calls: 1,
        },
        Site {
            label: "kaya-core feishu REST timeout",
            source: include_str!("../channels/feishu.rs"),
            call: FEISHU_REST_TIMEOUT,
            // 绕过 builder 后 `Config.req_timeout` 只是元数据;真正防止
            // TCP 黑洞下 send_update 永久挂起的是 reqwest builder 的超时。
            // 删掉 `.timeout(..)` 必须让本 tripwire 变红。
            item: "pub fn build_lark_client(cfg: &FeishuConfig) -> Result<LarkClient, String> {",
            calls: 1,
        },
        Site {
            label: "kaya-core feishu_ws",
            source: include_str!("../channels/feishu_ws.rs"),
            call: KAYA_CORE_CALL,
            item: "async fn negotiate_endpoint(cfg: &FeishuConfig)",
            calls: 1,
        },
        Site {
            label: "kaya-core feishu_ws connect",
            source: include_str!("../channels/feishu_ws.rs"),
            call: KAYA_CORE_WS_CALL,
            item: "pub async fn run_ws_connection(",
            calls: 1,
        },
        Site {
            label: "kaya-core feishu_ws proxy generation",
            source: include_str!("../channels/feishu_ws.rs"),
            call: KAYA_CORE_PROXY_SUBSCRIBE,
            item: "pub async fn run_ws_connection(",
            calls: 1,
        },
        Site {
            label: "kaya-core wecom connect",
            source: include_str!("../channels/wecom.rs"),
            call: KAYA_CORE_WS_CALL,
            item: "async fn run_connection(",
            calls: 1,
        },
        Site {
            label: "kaya-core wecom proxy generation",
            source: include_str!("../channels/wecom.rs"),
            call: KAYA_CORE_PROXY_SUBSCRIBE,
            item: "async fn run_connection(",
            calls: 1,
        },
        Site {
            label: "kaya-core slack connect",
            source: include_str!("../channels/slack.rs"),
            call: KAYA_CORE_WS_CALL,
            item: "async fn run_slack_connection_inner(",
            calls: 1,
        },
        Site {
            label: "kaya-core slack proxy generation",
            source: include_str!("../channels/slack.rs"),
            call: KAYA_CORE_PROXY_SUBSCRIBE,
            item: "async fn run_slack_connection_inner(",
            calls: 1,
        },
        Site {
            label: "kaya-core relay connect",
            source: include_str!("../remote/relay_client.rs"),
            call: KAYA_CORE_WS_CONFIG_CALL,
            item: "async fn run_connection(",
            calls: 1,
        },
        Site {
            label: "kaya-core relay proxy generation",
            source: include_str!("../remote/relay_client.rs"),
            call: KAYA_CORE_PROXY_SUBSCRIBE,
            item: "async fn run_connection(",
            calls: 1,
        },
        Site {
            label: "kaya-core feishu_provision start",
            source: include_str!("../channels/feishu_provision.rs"),
            call: KAYA_CORE_CALL,
            item: "pub async fn start_device_authorization_at(accounts_base: &str)",
            calls: 1,
        },
        Site {
            label: "kaya-core feishu_provision poll",
            source: include_str!("../channels/feishu_provision.rs"),
            call: KAYA_CORE_CALL,
            item: "async fn poll_once(accounts_base: &str, device_code: &str)",
            calls: 1,
        },
        Site {
            label: "src-tauri auth_tauri refresh dispatch",
            source: include_str!("../../../../src-tauri/src/auth_tauri.rs"),
            call: "fetch_user_via_refresh_at(",
            item: "async fn fetch_user_via_refresh_for_scope(",
            calls: 1,
        },
        Site {
            label: "src-tauri auth_tauri refresh",
            source: include_str!("../../../../src-tauri/src/auth_tauri.rs"),
            call: "post_auth_refresh(",
            item: "async fn fetch_user_via_refresh_at(",
            calls: 1,
        },
        Site {
            label: "src-tauri auth_tauri refresh proxy generation",
            source: include_str!("../../../../src-tauri/src/auth_tauri.rs"),
            call: "build_reqwest12_with_generation(",
            item: "async fn post_auth_refresh(",
            calls: 1,
        },
        Site {
            label: "src-tauri auth_tauri refresh transmit",
            source: include_str!("../../../../src-tauri/src/auth_tauri.rs"),
            call: "send_with_authority(",
            item: "async fn post_auth_refresh(",
            calls: 1,
        },
        Site {
            label: "src-tauri auth_tauri logout",
            source: include_str!("../../../../src-tauri/src/auth_tauri.rs"),
            call: TAURI_CALL,
            item: "pub async fn auth_logout<R: Runtime>(",
            calls: 1,
        },
        Site {
            label: "src-tauri auth_tauri identities dispatch",
            source: include_str!("../../../../src-tauri/src/auth_tauri.rs"),
            call: "fetch_intl_provider_from_identities_at(",
            item: "async fn fetch_intl_provider_from_identities(",
            calls: 1,
        },
        Site {
            label: "src-tauri auth_tauri identities",
            source: include_str!("../../../../src-tauri/src/auth_tauri.rs"),
            call: TAURI_CALL,
            item: "async fn fetch_intl_provider_from_identities_at(",
            calls: 1,
        },
        Site {
            label: "src-tauri chat_models_tauri",
            source: include_str!("../../../../src-tauri/src/chat_models_tauri.rs"),
            call: "kaya_core::net::proxy_reqwest::build_reqwest12_with_generation(",
            item: "fn models_client() -> Result<(reqwest::Client, u64), String> {",
            calls: 1,
        },
        Site {
            label: "src-tauri chat_models_tauri authorized first and replay sends",
            source: include_str!("../../../../src-tauri/src/chat_models_tauri.rs"),
            call: "fetch_chat_models_with_authority(",
            item: "pub async fn chat_models_list<R: tauri::Runtime>(",
            calls: 2,
        },
        Site {
            label: "kaya-core chat models authorized send",
            source: include_str!("../llm/yunhou_models.rs"),
            call: "send_with_authority(",
            item: "pub async fn fetch_chat_models_with_authority(",
            calls: 1,
        },
        Site {
            label: "src-tauri model_discovery",
            source: include_str!("../../../../src-tauri/src/model_discovery.rs"),
            call: TAURI_CALL,
            item: "fn models_client() -> Result<reqwest::Client, String> {",
            calls: 1,
        },
        Site {
            label: "src-tauri model_test_connection",
            source: include_str!("../../../../src-tauri/src/model_test_connection.rs"),
            call: TAURI_CALL,
            item: "fn client() -> Result<reqwest::Client, String> {",
            calls: 1,
        },
        Site {
            label: "src-tauri usage_tauri",
            source: include_str!("../../../../src-tauri/src/usage_tauri.rs"),
            call: TAURI_CALL,
            item: "pub async fn usage_report_beats<R: tauri::Runtime>(",
            calls: 1,
        },
        Site {
            label: "src-tauri usage_upload_tauri",
            source: include_str!("../../../../src-tauri/src/usage_upload_tauri.rs"),
            call: TAURI_CALL,
            // 急构造 / 懒构造 / 代次刷新共用一个 `build_http()` 出口。
            item: "fn build_http(timeout: Option<std::time::Duration>) -> Result<reqwest::Client, String> {",
            calls: 1,
        },
        Site {
            label: "src-tauri channel_tauri",
            source: include_str!("../../../../src-tauri/src/channel_tauri.rs"),
            call: TAURI_CALL,
            item: "async fn probe_feishu_platform_at(base: &str, app_id: &str, app_secret: &str) {",
            calls: 1,
        },
        Site {
            label: "src-tauri remote_tauri",
            source: include_str!("../../../../src-tauri/src/remote_tauri.rs"),
            call: TAURI_CALL,
            item: "fn ticket_http() -> Result<reqwest::Client, String> {",
            calls: 1,
        },
        Site {
            label: "src-tauri update_check",
            source: include_str!("../../../../src-tauri/src/update_check.rs"),
            call: TAURI_CALL,
            item: "pub async fn check_app_update<R: tauri::Runtime>(",
            calls: 1,
        },
        Site {
            label: "src-tauri updater scope",
            source: include_str!("../../../../src-tauri/src/updater_install.rs"),
            call: "kaya_core::net::proxy::current_resolved_for_scope(",
            item: "fn resolve_updater_proxy(",
            calls: 1,
        },
        Site {
            label: "src-tauri updater resolve proxy",
            source: include_str!("../../../../src-tauri/src/updater_install.rs"),
            call: TAURI_13_RESOLVE,
            item: "fn resolve_updater_proxy(",
            calls: 1,
        },
        Site {
            label: "src-tauri updater apply proxy",
            source: include_str!("../../../../src-tauri/src/updater_install.rs"),
            call: TAURI_13_APPLY,
            item: "fn apply_updater_proxy(",
            calls: 1,
        },
        Site {
            label: "src-tauri updater install resolve wiring",
            source: include_str!("../../../../src-tauri/src/updater_install.rs"),
            call: UPDATER_INSTALL_RESOLVE,
            // 真实出口:summary 命令必须在构造 updater **之前**解析代理,
            // 不可用时在 check 之前 fail closed。
            item: "pub async fn install_app_update<R: Runtime>(",
            calls: 1,
        },
        Site {
            label: "src-tauri updater install configure_client wiring",
            source: include_str!("../../../../src-tauri/src/updater_install.rs"),
            call: UPDATER_INSTALL_CONFIGURE,
            // 只锁 helper 不够:删掉这一行插件就回退到 env/系统代理,
            // 所有直接调 helper 的测试仍会绿。
            item: "pub async fn install_app_update<R: Runtime>(",
            calls: 1,
        },
    ]
}

/// 生产区 = 文件开头到最早的行首 `#[cfg(test)]` + 可选属性 + `mod tests`
/// 之前(LF / CRLF)。该文件若没有内联测试模块,则整份文件都算生产区。
fn production_region(source: &str) -> &str {
    let mut earliest = None;
    for (at, _) in source.match_indices("#[cfg(test)]") {
        if at > 0 && !source[..at].ends_with('\n') {
            continue;
        }
        let mut lines = source[at..].lines();
        if lines.next() != Some("#[cfg(test)]") {
            continue;
        }
        let attribute_lines = lines
            .take_while(|line| line.trim_start().starts_with("#["))
            .count();
        let declaration = source[at..].lines().nth(1 + attribute_lines);
        if !declaration.is_some_and(|line| {
            line.strip_prefix("mod tests").is_some_and(|rest| {
                rest.chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace() || matches!(c, '{' | ';'))
            })
        }) {
            continue;
        }
        let boundary = if source[..at].ends_with("\r\n") {
            at - 2
        } else if at > 0 {
            at - 1
        } else {
            at
        };
        earliest = Some(earliest.map_or(boundary, |old: usize| old.min(boundary)));
    }
    earliest.map_or(source, |at| &source[..at])
}

#[test]
fn production_region_supports_lf_and_crlf_test_boundaries() {
    for eol in ["\n", "\r\n"] {
        for declaration in ["mod tests {", "mod tests;"] {
            let source = format!(
                "fn production() {{}}{eol}#[cfg(test)]{eol}{declaration}{eol}    fn test_only() {{ reqwest::Client::builder().no_proxy(); }}{eol}}}{eol}"
            );
            assert_eq!(
                production_region(&source),
                "fn production() {}",
                "test module boundary must work with {:?} and `{}`",
                eol,
                declaration
            );
        }
    }

    let production = "fn production() { reqwest::Client::builder().no_proxy(); }";
    assert!(code_only(production_region(production)).contains(".no_proxy()"));

    let slack_crlf = include_str!("../channels/slack.rs")
        .replace("\r\n", "\n")
        .replace('\n', "\r\n");
    assert!(
        !slack_crlf.contains("\r\r\n"),
        "CRLF fixture must not contain a doubled carriage return before newline"
    );
    assert!(!code_only(production_region(&slack_crlf)).contains(".no_proxy()"));
}

#[test]
fn production_region_allows_attributes_and_uses_the_earliest_boundary() {
    let source = concat!(
        "fn production() {}\r\n",
        "#[cfg(test)]\r\n",
        "#[path = \"proxy_tests.rs\"]\r\n",
        "mod tests;\r\n",
        "fn later_production() {}\n",
        "#[cfg(test)]\n",
        "mod tests {\n",
        "}\n",
    );
    assert_eq!(production_region(source), "fn production() {}");
}

#[test]
fn production_region_does_not_match_tests_prefixed_module_names() {
    for declaration in ["mod tests_support;", "mod tests_extra {"] {
        let source = format!("#[cfg(test)]\n{declaration}\nfn production() {{}}");
        assert_eq!(production_region(&source), source);
    }
}

/// 从 `item` 签名起按花括号配对切出完整函数/方法体(包含签名与结尾
/// `}`)。注释、普通字符串、字符字面量里的括号不参与配对 —— 否则块内
/// 注释写个 `}` 就能把切片提前截断。
fn item_block<'a>(source: &'a str, item: &str) -> &'a str {
    let at = source.find(item).unwrap_or_else(|| {
        panic!("tripwire: production item `{item}` not found; keep the signature stable")
    });
    let rest = &source[at..];
    let open = rest
        .find('{')
        .unwrap_or_else(|| panic!("tripwire: item `{item}` has no opening brace"));
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                let mut nesting = 1usize;
                while i < bytes.len() && nesting > 0 {
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        nesting += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        nesting -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'"' => i = skip_quoted(bytes, i, b'"'),
            b'\'' if bytes.get(i + 1) == Some(&b'\\') => {
                i = skip_quoted(bytes, i, b'\'');
            }
            // 字符字面量 `'{'` / `'}'`(lifetime `'a` 不匹配)。
            b'\''
                if matches!(bytes.get(i + 1), Some(b'{') | Some(b'}'))
                    && bytes.get(i + 2) == Some(&b'\'') =>
            {
                i += 3;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return &rest[..i];
                }
            }
            _ => i += 1,
        }
    }
    panic!("tripwire: item `{item}` block is not brace-balanced")
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == quote {
            return i + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

/// 把注释、字符串、字符字面量的内容抹成空格(保留换行),只留下真实
/// 代码。计数前必须先做这一步 —— 复审已证明:真实 builder 改回裸
/// `.no_proxy()`、旁边注释里写着 `build_reqwest12(` 时,旧 tripwire 会
/// 因注释自匹配而误通过。
fn code_only(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    out.push(b' ');
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let start = i;
                i += 2;
                let mut nesting = 1usize;
                while i < bytes.len() && nesting > 0 {
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        nesting += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        nesting -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                out.resize(out.len() + (i - start), b' ');
            }
            b'"' => {
                let end = skip_quoted(bytes, i, b'"');
                out.resize(out.len() + (end - i), b' ');
                i = end;
            }
            b'\'' if bytes.get(i + 1) == Some(&b'\\') => {
                let end = skip_quoted(bytes, i, b'\'');
                out.resize(out.len() + (end - i), b' ');
                i = end;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn every_application_http_exit_goes_through_proxy_adapter() {
    for site in sites() {
        let production = production_region(site.source);
        // 文件级兜底:生产区任何地方都不允许裸 `.no_proxy()`。
        let file_code = code_only(production);
        assert!(
            !file_code.contains(".no_proxy()"),
            "{}: production file still has a direct `.no_proxy()` builder; \
             route it through `net::proxy_reqwest` so proxy settings apply",
            site.label
        );

        // 站点级:只在目标函数体内计数,且必须**恰好**等于期望值。
        // 旧实现做全文件 `>=` 计数,注释里提一句构造器、或测试构造器
        // (`#[cfg(test)] with_base_url`)都会把缺口填平。
        let block = item_block(production, site.item);
        let code = code_only(block);
        let calls = code.matches(site.call).count();
        assert_eq!(
            calls, site.calls,
            "{}: expected exactly {} `{}` call(s) in `{}`, found {}; \
             function body:\n{}",
            site.label, site.calls, site.call, site.item, calls, block
        );
        assert!(
            !code.contains(".no_proxy()"),
            "{}: `{}` still builds a direct `.no_proxy()` client; \
             route it through `net::proxy_reqwest`",
            site.label,
            site.item
        );
    }
}

#[test]
fn usage_reporting_scope_covers_its_token_refresh() {
    for (label, source, item, calls) in [
        (
            "usage heartbeat",
            include_str!("../../../../src-tauri/src/usage_tauri.rs"),
            "pub async fn usage_report_beats<R: tauri::Runtime>(",
            2,
        ),
        (
            "cloud token usage upload",
            include_str!("../../../../src-tauri/src/usage_upload_tauri.rs"),
            "async fn token(&self, force: bool) -> Result<String, UploadError> {",
            1,
        ),
    ] {
        let code = code_only(item_block(production_region(source), item));
        let refresh = "crate::auth_tauri::chat_access_token_";
        assert_eq!(
            code.matches(refresh).count(),
            calls,
            "{label}: 令牌刷新必须按范围路由"
        );
        assert!(
            code.contains("kaya_core::net::proxy::ProxyScope::Usage"),
            "{label}: 令牌刷新必须与上传共用 Usage 范围"
        );
    }
}

#[test]
fn business_token_refresh_never_falls_back_to_account_scope() {
    for (label, source) in [
        (
            "compact",
            include_str!("../../../../src-tauri/src/compact_tauri.rs"),
        ),
        (
            "chat models",
            include_str!("../../../../src-tauri/src/chat_models_tauri.rs"),
        ),
        (
            "chat",
            include_str!("../../../../src-tauri/src/llm_commands.rs"),
        ),
        (
            "channels",
            include_str!("../../../../src-tauri/src/channel_tauri.rs"),
        ),
        (
            "codex memory",
            include_str!("../../../../src-tauri/src/codex_accounts.rs"),
        ),
        (
            "remote",
            include_str!("../../../../src-tauri/src/remote_tauri.rs"),
        ),
        (
            "usage heartbeat",
            include_str!("../../../../src-tauri/src/usage_tauri.rs"),
        ),
        (
            "usage upload",
            include_str!("../../../../src-tauri/src/usage_upload_tauri.rs"),
        ),
    ] {
        let code = code_only(production_region(source));
        for unscoped in ["chat_access_token(", "chat_access_token_typed("] {
            assert!(
                !code.contains(unscoped),
                "{label}: 业务令牌刷新必须显式传 ProxyScope，不得落入默认 Account 范围"
            );
        }
    }
}

#[test]
fn gateway_oauth_refresh_preserves_business_scope() {
    let source = include_str!("../../../../src-tauri/src/gateway_tauri.rs");
    for (label, item, mode) in [
        (
            "route snapshot automatic refresh",
            "async fn stage_route_snapshot_with_policy<",
            "ResolveMode::Automatic",
        ),
        (
            "route 401 forced refresh",
            "fn force_refresh_for_scope<'a>(",
            "ResolveMode::ForceAfter401",
        ),
    ] {
        let code = code_only(item_block(production_region(source), item));
        if mode == "ResolveMode::Automatic" {
            assert!(code.contains("ProxyScope::Gateway") && code.contains("refresh_external"));
        } else {
            assert!(code.contains("scope,") && !code.contains("ProxyScope::Gateway"));
        }
        assert!(code.contains(mode), "{label}: 刷新模式回归");
    }
}

// ─── recording-proxy 集成测试 ─────────────────────────────────────────────

async fn install_recording_proxy() -> (
    crate::net::proxy_test_support::Fixture,
    crate::net::proxy_test_support::Fixture,
) {
    let target = spawn_target(None).await;
    let proxy = spawn_http_proxy(None, ProxyAuth::Require).await;
    install(authenticated(resolved(
        ProxyProtocol::Http,
        proxy.addr.port(),
    )));
    (target, proxy)
}

fn target_base(target: &crate::net::proxy_test_support::Fixture) -> String {
    format!("http://target.test:{}", target.addr.port())
}

#[tokio::test]
async fn tavily_rest_exit_uses_proxy_and_loopback_bypasses() {
    let _guard = ProxyRuntimeTestGuard::new();
    let (mut target, mut proxy) = install_recording_proxy().await;

    let client =
        crate::llm::tools::tavily::client::TavilyClient::with_base_url(target_base(&target))
            .expect("tavily client via proxy adapter");
    let search_url = client.url_for("/search");
    let _ = client
        .post_json::<_, serde_json::Value>(&search_url, &serde_json::json!({"query": "x"}))
        .await;

    let head = proxy.request();
    assert!(
        head.starts_with("POST http://target.test:"),
        "tavily search must use absolute-form proxy request, got: {head}"
    );
    assert!(
        head.contains(&expected_proxy_authorization()),
        "proxy auth header missing: {head}"
    );
    assert!(head.contains("/search"));
    assert!(target.request().starts_with("POST http://target.test:"));

    // 回环目标按契约绕过代理(NoProxy 恒含 localhost/127.0.0.1/::1)。
    let direct = crate::llm::tools::tavily::client::TavilyClient::with_base_url(format!(
        "http://127.0.0.1:{}",
        target.addr.port()
    ))
    .expect("loopback tavily client");
    let direct_url = direct.url_for("/direct");
    let _ = direct
        .post_json::<_, serde_json::Value>(&direct_url, &serde_json::json!({}))
        .await;
    assert!(target.request().starts_with("POST /direct HTTP/1.1"));
    assert_eq!(
        proxy.hits.load(Ordering::SeqCst),
        1,
        "loopback request must not hit the proxy"
    );
}

fn tavily_state() -> crate::llm::state::LLMState {
    crate::llm::state::LLMState::new(
        crate::llm::conversation::ConversationStore::new(),
        crate::llm::tool_registry::ToolRegistry::new(),
        Arc::new(tokio::sync::Mutex::new(
            crate::llm::scrub::ScrubLevel::Balanced,
        )),
        "/tmp/.kaya".to_string(),
        "/tmp".to_string(),
        Arc::new(parking_lot::RwLock::new(
            crate::llm::search_config::SearchProvidersConfig::default(),
        )),
        Some(Arc::new(
            crate::llm::tools::tavily::client::TavilyClient::new().expect("tavily client"),
        )),
        crate::llm::policy::PolicyContext {
            home: "/tmp".into(),
            cwd: "/tmp/.kaya".into(),
            trusted_root: "/tmp/.kaya".into(),
            restrict_sensitive_reads: false,
        },
        "/tmp/.kaya".into(),
        "/bin/zsh".into(),
        8,
        102_400,
        Arc::new(std::collections::HashMap::new()),
        crate::pty::new_terminal_history_store(),
        crate::pty::TerminalWriterStore::new(),
        crate::llm::control_grants::new_control_grant_store(),
        crate::llm::config_edit_grants::new_config_edit_grant_store(),
    )
}

/// `LLMState` 启动时构造的 Tavily client 不能在代理设置变更后“冻结”:
/// 先 Direct 构造,再安装录制代理(generation 变化),下一次取用必须
/// 换成新 generation 的 client,并且真的走代理。
#[tokio::test]
async fn tavily_client_refreshes_when_proxy_generation_changes() {
    let _guard = ProxyRuntimeTestGuard::new();
    let state = tavily_state();
    let startup = state.tavily_http().expect("startup tavily client");
    assert!(startup.is_current_for_proxy());
    let startup_generation = startup.proxy_generation();

    let (target, mut proxy) = install_recording_proxy().await;
    let refreshed = state.tavily_http().expect("refreshed tavily client");
    assert!(refreshed.is_current_for_proxy());
    assert_ne!(
        refreshed.proxy_generation(),
        startup_generation,
        "proxy generation change must invalidate the startup client"
    );
    assert!(
        Arc::ptr_eq(&refreshed, &state.tavily_http().expect("cached refresh")),
        "refreshed client must be cached for the new generation"
    );

    let url = format!("{}/refresh", target_base(&target));
    let _ = refreshed
        .post_json::<_, serde_json::Value>(&url, &serde_json::json!({}))
        .await;
    let head = proxy.request();
    assert!(
        head.starts_with("POST http://target.test:"),
        "tavily request after proxy change must go through the new proxy, got: {head}"
    );
}

#[test]
fn proxy_unavailable_is_fail_closed_and_sanitized() {
    let _guard = ProxyRuntimeTestGuard::new();
    // 运行态错误里可能带本地 config 路径 / keychain 文案;出口必须只回
    // 固定 user-facing 文案。
    install_unavailable("/Users/secret/Library/Application Support/kaya/config.toml denied".into());
    let error = match crate::llm::tools::tavily::client::TavilyClient::new() {
        Ok(_) => panic!("proxy unavailable must fail closed"),
        Err(error) => error,
    };
    assert_eq!(
        error,
        crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE,
        "call site must not leak proxy runtime details"
    );
}

#[tokio::test]
async fn oauth_device_flow_uses_proxy() {
    let _guard = ProxyRuntimeTestGuard::new();
    let (mut target, mut proxy) = install_recording_proxy().await;

    let config = crate::oauth::OAuthConfig {
        flow: crate::oauth::OAuthFlow::DeviceCode,
        client_id: "client-test".into(),
        device_authorization_endpoint: Some(format!("{}/device", target_base(&target))),
        token_endpoint: None,
        verification_url: None,
        authorization_endpoint: None,
        coming: false,
    };
    let meta = crate::oauth::DeviceMeta::new("device-test".into(), "1.0.0".into());
    let _ = crate::oauth::device_code::begin_device_authorization(&config, &meta).await;

    let head = proxy.request();
    assert!(
        head.starts_with("POST http://target.test:"),
        "device authorization must go through the proxy, got: {head}"
    );
    assert!(head.contains("/device"));
    assert!(target.request().starts_with("POST http://target.test:"));
}

#[tokio::test]
async fn openai_oauth_exchange_uses_proxy() {
    let _guard = ProxyRuntimeTestGuard::new();
    let (mut target, mut proxy) = install_recording_proxy().await;

    let config = crate::oauth::OAuthConfig {
        flow: crate::oauth::OAuthFlow::BrowserLoopback,
        client_id: "client-test".into(),
        device_authorization_endpoint: None,
        token_endpoint: Some(format!("{}/token", target_base(&target))),
        verification_url: None,
        authorization_endpoint: None,
        coming: false,
    };
    let _ = crate::oauth::openai::exchange_authorization_code(
        &config,
        "code",
        "code-verifier",
        "http://127.0.0.1/callback",
        "device-test",
    )
    .await;

    let head = proxy.request();
    assert!(
        head.starts_with("POST http://target.test:"),
        "OpenAI OAuth exchange must go through the proxy, got: {head}"
    );
    assert!(head.contains("/token"));
    assert!(target.request().starts_with("POST http://target.test:"));
}

#[tokio::test]
async fn builtin_chat_models_uses_proxy() {
    let _guard = ProxyRuntimeTestGuard::new();
    let (mut target, mut proxy) = install_recording_proxy().await;

    // 与 src-tauri `models_client()` 相同的构造形态。
    let client = crate::net::proxy_reqwest::build_reqwest12(
        reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(10)),
    )
    .expect("chat models client");
    let _ =
        crate::llm::yunhou_models::fetch_chat_models(&client, &target_base(&target), "tok").await;

    let head = proxy.request();
    assert!(
        head.starts_with("GET http://target.test:"),
        "built-in /chat/models must go through the proxy, got: {head}"
    );
    assert!(head.contains("/chat/models"));
    assert!(target.request().starts_with("GET http://target.test:"));
}

#[tokio::test]
async fn usage_probe_uses_usage_scope_in_both_directions() {
    let _guard = ProxyRuntimeTestGuard::new();
    for (direct_scope, expect_proxy) in [(ProxyScope::Models, true), (ProxyScope::Usage, false)] {
        let mut target = spawn_target(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        let mut config = resolved(ProxyProtocol::Http, proxy.addr.port())
            .config()
            .clone();
        config.direct_scopes = vec![direct_scope];
        install(ResolvedProxyConfig::new(config, None).unwrap());

        let report = crate::usage_probe::probe_with_adapter(
            &crate::usage_probe::DEEPSEEK,
            &target_base(&target),
            "key-test",
        )
        .await;
        if expect_proxy {
            let head = proxy.request();
            assert!(
                head.starts_with("GET http://target.test:"),
                "Models direct 时 Usage 仍须走代理, got: {head}"
            );
            assert!(head.contains("/user/balance"));
            assert!(target.request().starts_with("GET http://target.test:"));
        } else {
            assert_eq!(report.status, "error");
            assert_eq!(report.error_kind.as_deref(), Some("network"));
            proxy.assert_no_request();
            target.assert_no_request();
        }
    }
}

#[tokio::test]
async fn feishu_ws_endpoint_negotiation_uses_proxy() {
    let _guard = ProxyRuntimeTestGuard::new();
    let (mut target, mut proxy) = install_recording_proxy().await;

    // 与生产 `negotiate_endpoint` 相同的客户端构造,只把 endpoint URL
    // 换成录制 target;生产 URL 仍是 `ENDPOINT_URL` 常量。
    let client = crate::net::proxy_reqwest::build_reqwest12(
        reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)),
    )
    .expect("feishu ws endpoint client via proxy adapter");
    let endpoint = format!("{}/ws-endpoint", target_base(&target));
    let _ = crate::channels::feishu_ws::negotiate_endpoint_at(
        &client,
        &endpoint,
        "cli-test",
        "secret-test",
    )
    .await;

    let head = proxy.request();
    assert!(
        head.starts_with("POST http://target.test:"),
        "feishu ws endpoint negotiation must go through the proxy, got: {head}"
    );
    assert!(head.contains("/ws-endpoint"));
    assert!(
        head.contains(&expected_proxy_authorization()),
        "proxy auth header missing: {head}"
    );
    assert!(
        has_header(&head, "locale", "zh"),
        "feishu ws endpoint negotiation must send `locale: zh`, got: {head}"
    );
    let target_head = target.request();
    assert!(target_head.starts_with("POST http://target.test:"));
    assert!(
        has_header(&target_head, "locale", "zh"),
        "target must receive `locale: zh`, got: {target_head}"
    );
}

fn has_header(head: &str, name: &str, value: &str) -> bool {
    head.lines().any(|line| {
        line.split_once(':')
            .is_some_and(|(key, actual)| key.eq_ignore_ascii_case(name) && actual.trim() == value)
    })
}

#[tokio::test]
async fn feishu_provision_rest_uses_proxy() {
    let _guard = ProxyRuntimeTestGuard::new();
    let (mut target, mut proxy) = install_recording_proxy().await;

    let _ = crate::channels::feishu_provision::start_device_authorization_at(&target_base(&target))
        .await;

    let head = proxy.request();
    assert!(
        head.starts_with("POST http://target.test:"),
        "feishu provision REST must go through the proxy, got: {head}"
    );
    assert!(target.request().starts_with("POST http://target.test:"));
}

#[tokio::test]
async fn slack_rest_uses_proxy() {
    let _guard = ProxyRuntimeTestGuard::new();
    let (mut target, mut proxy) = install_recording_proxy().await;

    let transport =
        crate::channels::slack::SlackTransport::new(&crate::channels::slack::SlackConfig {
            bot_token: "xoxb-test".into(),
            app_token: "xapp-test".into(),
            base_url: Some(target_base(&target)),
            locale: crate::llm::locale::Locale::ZhCn,
        })
        .expect("slack transport via proxy adapter");
    let _ = crate::channels::outbound::ChannelTransport::send_update(
        &transport,
        "C1",
        &crate::channels::outbound::TaggedUpdate::new(
            1,
            crate::channels::outbound::OutboundUpdate::Start,
        ),
    )
    .await;

    let head = proxy.request();
    assert!(
        head.starts_with("POST http://target.test:"),
        "Slack REST must go through the proxy, got: {head}"
    );
    assert!(head.contains("chat.postMessage"));
    assert!(target.request().starts_with("POST http://target.test:"));
}
