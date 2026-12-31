use url::Url;

use super::proxy::{
    bypass_entries, current_resolved, current_resolved_for_scope, proxy_authority, ProxyProtocol,
    ProxyScope, ProxyTargetScheme, ResolvedProxyConfig, ResolvedProxyEndpoint,
};

/// 把经过运行时校验的单端点配置转换为不含认证信息的代理 URL。
pub fn proxy_url(resolved: &ResolvedProxyConfig) -> Result<Url, String> {
    resolved.config().validate()?;
    let selected = resolved.single_endpoint()?;
    endpoint_proxy_url(
        selected.protocol,
        &selected.endpoint.host,
        selected.endpoint.port,
    )
}

fn endpoint_proxy_url(protocol: ProxyProtocol, host: &str, port: u16) -> Result<Url, String> {
    let scheme = match protocol {
        ProxyProtocol::Http => "http",
        ProxyProtocol::Https => "https",
        // socks5h 把目标 hostname 交给代理解析，避免本地 DNS 泄漏。
        ProxyProtocol::Socks5 => "socks5h",
    };
    let authority = proxy_authority(host)?;
    let url = Url::parse(&format!("{scheme}://{authority}:{port}"))
        .map_err(|_| "proxy host or port is invalid".to_string())?;
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("proxy host must be an authority only".into());
    }
    Ok(url)
}

fn no_proxy_list(config: &super::proxy::AppProxyConfig) -> String {
    // 隐式回环 / localhost 与用户条目统一来自 `proxy::bypass_entries`,
    // 与 WebSocket 连接器共用同一份 bypass 事实源。
    let mut entries = bypass_entries(config);
    // hyper-util 不会规范目标域名的根尾点，因此给域名补充等价拼写；
    // IP / CIDR 保持原条目，不能把它们扩展成域名规则。
    let fqdn_entries: Vec<_> = entries
        .iter()
        .filter(|entry| !entry.contains('/') && entry.parse::<std::net::IpAddr>().is_err())
        .map(|entry| format!("{entry}."))
        .collect();
    entries.extend(fqdn_entries);
    entries.join(",")
}

pub fn build_reqwest12(builder: reqwest::ClientBuilder) -> Result<reqwest::Client, String> {
    // 测试进程里其他用例可能正持有代理运行态写锁;先等到稳定再读全局状态。
    #[cfg(test)]
    super::proxy_test_support::wait_for_proxy_runtime_stability();
    let resolved = current_resolved()?;
    build_reqwest12_with(&resolved, builder)
}

pub fn build_reqwest12_for(
    scope: ProxyScope,
    builder: reqwest::ClientBuilder,
) -> Result<reqwest::Client, String> {
    #[cfg(test)]
    super::proxy_test_support::wait_for_proxy_runtime_stability();
    let resolved = current_resolved_for_scope(scope)?;
    build_reqwest12_with(&resolved, builder)
}

/// 从同一份运行态读取配置和代次，供实际提交传输时复核。
pub fn build_reqwest12_with_generation(
    scope: ProxyScope,
    builder: reqwest::ClientBuilder,
) -> Result<(reqwest::Client, u64), String> {
    #[cfg(test)]
    super::proxy_test_support::wait_for_proxy_runtime_stability();
    let (resolved, generation) = super::proxy::current_resolved_with_generation(scope)?;
    Ok((build_reqwest12_with(&resolved, builder)?, generation))
}

/// 经核验的本地回环出站构造器：
/// - 仍先校验代理运行态可用性并绑定 `generation`（保持运行态 `Unavailable` 时的 fail-closed 一致性）；
/// - 强制显式 `.no_proxy()` 与禁重定向，绝不将本地/Ollama 请求交给配置代理或环境变量代理；
/// - 对 `localhost` / 命名本地别名，强制核验 `pinned_domain` 全部为回环地址并通过 `resolve_to_addrs`
///   固定连接目标，保持原始 `Host` 头与 TLS 证书校验。
pub fn build_reqwest12_verified_local_with_generation(
    scope: ProxyScope,
    builder: reqwest::ClientBuilder,
    pinned_domain: Option<(&str, &[std::net::SocketAddr])>,
) -> Result<(reqwest::Client, u64), String> {
    #[cfg(test)]
    super::proxy_test_support::wait_for_proxy_runtime_stability();
    let (_resolved, generation) = super::proxy::current_resolved_with_generation(scope)?;
    let mut builder = builder
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    if let Some((domain, addrs)) = pinned_domain {
        if domain.trim().is_empty()
            || addrs.is_empty()
            || !addrs.iter().all(|addr| addr.ip().is_loopback())
        {
            return Err("local_loopback_target_unverified".to_string());
        }
        builder = builder.resolve_to_addrs(domain, addrs);
    }
    let client = builder.build().map_err(|error| error.to_string())?;
    Ok((client, generation))
}

#[derive(Debug)]
pub enum GuardedSendError {
    Authorization,
    ProxyChanged,
    Transport(reqwest::Error),
}

/// 认证 POST 首次交给 reqwest 时同时持有调用方许可与代理代次。后续 poll
/// 只等同一跳的响应，允许已发送的 refresh token 轮换完成。
pub async fn send_with_authority(
    request: reqwest::RequestBuilder,
    generation: u64,
    authority: Option<&super::proxy::SendGate>,
) -> Result<reqwest::Response, GuardedSendError> {
    use std::future::{poll_fn, Future};
    use std::task::Poll;

    let mut send = std::pin::pin!(request.send());
    let mut polled = false;
    poll_fn(|cx| {
        if polled {
            return send.as_mut().poll(cx).map_err(GuardedSendError::Transport);
        }
        match super::proxy::with_send_authority(authority, || {
            super::proxy::with_current_generation(generation, || send.as_mut().poll(cx))
        }) {
            Some(Some(poll)) => {
                polled = true;
                poll.map_err(GuardedSendError::Transport)
            }
            Some(None) => Poll::Ready(Err(GuardedSendError::ProxyChanged)),
            None => Poll::Ready(Err(GuardedSendError::Authorization)),
        }
    })
    .await
}

fn reqwest12_endpoint_proxy(
    selected: &ResolvedProxyEndpoint<'_>,
    target: Option<ProxyTargetScheme>,
    bypass: &super::proxy::AppProxyConfig,
) -> Result<reqwest::Proxy, String> {
    let url = endpoint_proxy_url(
        selected.protocol,
        &selected.endpoint.host,
        selected.endpoint.port,
    )?;
    let mut proxy = match target {
        Some(ProxyTargetScheme::Http) => reqwest::Proxy::http(url),
        Some(ProxyTargetScheme::Https) => reqwest::Proxy::https(url),
        None => reqwest::Proxy::all(url),
    }
    .map_err(|error| error.to_string())?;
    proxy = proxy.no_proxy(reqwest::NoProxy::from_string(&no_proxy_list(bypass)));
    if selected.endpoint.auth_enabled {
        let password = selected
            .password
            .ok_or_else(|| "proxy password is unavailable".to_string())?;
        proxy = proxy.basic_auth(&selected.endpoint.username, password);
    }
    Ok(proxy)
}

/// 用显式 candidate 构造 0.12 client；不读取或发布进程级代理状态。
pub fn build_reqwest12_with(
    resolved: &ResolvedProxyConfig,
    builder: reqwest::ClientBuilder,
) -> Result<reqwest::Client, String> {
    if !resolved.config().enabled {
        // disabled 是显式 direct，不能重新拾取 HTTP(S)_PROXY / ALL_PROXY 环境变量。
        return builder
            .no_proxy()
            .build()
            .map_err(|error| error.to_string());
    }
    if resolved.config().per_protocol {
        let mut builder = builder.no_proxy();
        let http = resolved.endpoint_for_protocol(ProxyProtocol::Http);
        let https = resolved.endpoint_for_protocol(ProxyProtocol::Https);
        let socks5 = resolved.endpoint_for_protocol(ProxyProtocol::Socks5);
        if let Some(selected) = &http {
            builder = builder.proxy(reqwest12_endpoint_proxy(
                selected,
                Some(ProxyTargetScheme::Http),
                resolved.config(),
            )?);
        }
        if let Some(selected) = &https {
            builder = builder.proxy(reqwest12_endpoint_proxy(
                selected,
                Some(ProxyTargetScheme::Https),
                resolved.config(),
            )?);
        }
        // SOCKS5 是通用回退；只有在它缺席时才借用另一类端点。
        if socks5.is_none() {
            if let Some(selected) = &http {
                builder = builder.proxy(reqwest12_endpoint_proxy(
                    selected,
                    Some(ProxyTargetScheme::Https),
                    resolved.config(),
                )?);
            }
            if let Some(selected) = &https {
                builder = builder.proxy(reqwest12_endpoint_proxy(
                    selected,
                    Some(ProxyTargetScheme::Http),
                    resolved.config(),
                )?);
            }
        }
        if let Some(selected) = &socks5 {
            builder = builder.proxy(reqwest12_endpoint_proxy(selected, None, resolved.config())?);
        }
        return builder.build().map_err(|error| error.to_string());
    }
    let selected = resolved.single_endpoint()?;
    let proxy = reqwest12_endpoint_proxy(&selected, None, resolved.config())?;
    builder
        // 清掉调用方已安装的显式/system proxy，避免旧代理优先匹配并收到新凭据。
        .no_proxy()
        .proxy(proxy)
        .build()
        .map_err(|error| error.to_string())
}

pub fn build_reqwest13(builder: reqwest_13::ClientBuilder) -> Result<reqwest_13::Client, String> {
    // 测试进程里其他用例可能正持有代理运行态写锁;先等到稳定再读全局状态。
    #[cfg(test)]
    super::proxy_test_support::wait_for_proxy_runtime_stability();
    let resolved = current_resolved()?;
    build_reqwest13_with(&resolved, builder)
}

pub fn build_reqwest13_for(
    scope: ProxyScope,
    builder: reqwest_13::ClientBuilder,
) -> Result<reqwest_13::Client, String> {
    #[cfg(test)]
    super::proxy_test_support::wait_for_proxy_runtime_stability();
    let resolved = current_resolved_for_scope(scope)?;
    build_reqwest13_with(&resolved, builder)
}

fn reqwest13_endpoint_proxy(
    selected: &ResolvedProxyEndpoint<'_>,
    target: Option<ProxyTargetScheme>,
    bypass: &super::proxy::AppProxyConfig,
) -> Result<reqwest_13::Proxy, String> {
    let url = endpoint_proxy_url(
        selected.protocol,
        &selected.endpoint.host,
        selected.endpoint.port,
    )?;
    let mut proxy = match target {
        Some(ProxyTargetScheme::Http) => reqwest_13::Proxy::http(url),
        Some(ProxyTargetScheme::Https) => reqwest_13::Proxy::https(url),
        None => reqwest_13::Proxy::all(url),
    }
    .map_err(|error| error.to_string())?;
    proxy = proxy.no_proxy(reqwest_13::NoProxy::from_string(&no_proxy_list(bypass)));
    if selected.endpoint.auth_enabled {
        let password = selected
            .password
            .ok_or_else(|| "proxy password is unavailable".to_string())?;
        proxy = proxy.basic_auth(&selected.endpoint.username, password);
    }
    Ok(proxy)
}

/// 把解析结果转换为 updater 也可复用的 0.13 proxy 列表。
/// disabled 返回空列表；高级模式按专用端点、SOCKS5 通用回退、另一类端点兜底排序。
pub fn reqwest13_proxies(resolved: &ResolvedProxyConfig) -> Result<Vec<reqwest_13::Proxy>, String> {
    if !resolved.config().enabled {
        return Ok(Vec::new());
    }
    if resolved.config().per_protocol {
        let mut proxies = Vec::new();
        let http = resolved.endpoint_for_protocol(ProxyProtocol::Http);
        let https = resolved.endpoint_for_protocol(ProxyProtocol::Https);
        let socks5 = resolved.endpoint_for_protocol(ProxyProtocol::Socks5);
        if let Some(selected) = &http {
            proxies.push(reqwest13_endpoint_proxy(
                selected,
                Some(ProxyTargetScheme::Http),
                resolved.config(),
            )?);
        }
        if let Some(selected) = &https {
            proxies.push(reqwest13_endpoint_proxy(
                selected,
                Some(ProxyTargetScheme::Https),
                resolved.config(),
            )?);
        }
        if socks5.is_none() {
            if let Some(selected) = &http {
                proxies.push(reqwest13_endpoint_proxy(
                    selected,
                    Some(ProxyTargetScheme::Https),
                    resolved.config(),
                )?);
            }
            if let Some(selected) = &https {
                proxies.push(reqwest13_endpoint_proxy(
                    selected,
                    Some(ProxyTargetScheme::Http),
                    resolved.config(),
                )?);
            }
        }
        if let Some(selected) = &socks5 {
            proxies.push(reqwest13_endpoint_proxy(selected, None, resolved.config())?);
        }
        return Ok(proxies);
    }
    Ok(vec![reqwest13_endpoint_proxy(
        &resolved.single_endpoint()?,
        None,
        resolved.config(),
    )?])
}

/// 把解析结果应用到 0.13 builder:恒先清掉调用方/环境已安装的旧 proxy,
/// disabled 保持显式 direct,enabled 按顺序安装当前 proxy。
pub fn apply_reqwest13_proxies(
    builder: reqwest_13::ClientBuilder,
    proxies: Vec<reqwest_13::Proxy>,
) -> reqwest_13::ClientBuilder {
    proxies
        .into_iter()
        .fold(builder.no_proxy(), |builder, proxy| builder.proxy(proxy))
}

/// 用显式 candidate 构造 0.13 client；不读取或发布进程级代理状态。
pub fn build_reqwest13_with(
    resolved: &ResolvedProxyConfig,
    builder: reqwest_13::ClientBuilder,
) -> Result<reqwest_13::Client, String> {
    apply_reqwest13_proxies(builder, reqwest13_proxies(resolved)?)
        .build()
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::{build_reqwest12, build_reqwest13, no_proxy_list, proxy_url};
    use crate::net::proxy::{
        install, install_loading, install_unavailable, AppProxyConfig, ProxyEndpointConfig,
        ProxyProtocol, ResolvedProxyConfig,
    };
    use crate::net::proxy_test_support::{
        authenticated, expected_proxy_authorization, resolved, spawn_http_proxy,
        spawn_socks5_proxy, spawn_target, test_certificate, ProxyAuth, ProxyRuntimeTestGuard,
        PASSWORD, USERNAME,
    };

    #[test]
    fn candidate_builders_bypass_global_state_without_publishing_it() {
        let _guard = ProxyRuntimeTestGuard::new();
        install_unavailable("global proxy must not be read".into());
        let before = crate::net::proxy::generation();
        let candidate = ResolvedProxyConfig::new(
            AppProxyConfig {
                enabled: true,
                protocol: ProxyProtocol::Http,
                host: "candidate.internal".into(),
                port: 8080,
                auth_enabled: false,
                username: String::new(),
                bypass: vec!["localhost".into()],
                direct_scopes: Vec::new(),
                ..AppProxyConfig::default()
            },
            None,
        )
        .unwrap();

        super::build_reqwest12_with(&candidate, reqwest::Client::builder()).unwrap();
        super::build_reqwest13_with(&candidate, reqwest_13::Client::builder()).unwrap();

        assert_eq!(crate::net::proxy::generation(), before);
        assert_eq!(
            crate::net::proxy::current_resolved().unwrap_err(),
            "global proxy must not be read"
        );
    }

    fn trusted_builder12(target: SocketAddr) -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .add_root_certificate(test_certificate().reqwest12_cert())
            .resolve("target.test", target)
            .timeout(Duration::from_secs(5))
    }

    fn trusted_builder13(target: SocketAddr) -> reqwest_13::ClientBuilder {
        reqwest_13::Client::builder()
            .add_root_certificate(test_certificate().reqwest13_cert())
            .resolve("target.test", target)
            .timeout(Duration::from_secs(5))
    }

    fn advanced_resolved(
        http: Option<u16>,
        https: Option<u16>,
        socks5: Option<u16>,
    ) -> ResolvedProxyConfig {
        let endpoint =
            |protocol: ProxyProtocol, port: Option<u16>, auth: bool| ProxyEndpointConfig {
                enabled: port.is_some(),
                host: if protocol == ProxyProtocol::Https {
                    "localhost".into()
                } else {
                    "127.0.0.1".into()
                },
                port: port.unwrap_or(8080),
                auth_enabled: auth,
                username: if auth { USERNAME.into() } else { String::new() },
            };
        let mut passwords = BTreeMap::new();
        if socks5.is_some() {
            passwords.insert(ProxyProtocol::Socks5, PASSWORD.into());
        }
        ResolvedProxyConfig::new_with_passwords(
            AppProxyConfig {
                enabled: true,
                per_protocol: true,
                http: endpoint(ProxyProtocol::Http, http, false),
                https: endpoint(ProxyProtocol::Https, https, false),
                socks5: endpoint(ProxyProtocol::Socks5, socks5, true),
                ..AppProxyConfig::default()
            },
            None,
            passwords,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn reqwest12_advanced_specific_endpoints_precede_socks5_fallback() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let mut plain = spawn_target(None).await;
        let mut secure = spawn_target(Some(certificate.clone())).await;
        let mut http_proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        let mut https_proxy = spawn_http_proxy(Some(certificate), ProxyAuth::None).await;
        let mut socks_proxy = spawn_socks5_proxy().await;
        let resolved = advanced_resolved(
            Some(http_proxy.addr.port()),
            Some(https_proxy.addr.port()),
            Some(socks_proxy.addr.port()),
        );
        let client = super::build_reqwest12_with(
            &resolved,
            reqwest::Client::builder()
                .add_root_certificate(test_certificate().reqwest12_cert())
                .resolve("plain.test", plain.addr)
                .resolve("target.test", secure.addr)
                .timeout(Duration::from_secs(5)),
        )
        .unwrap();

        client
            .get(format!(
                "http://plain.test:{}/advanced-http",
                plain.addr.port()
            ))
            .send()
            .await
            .unwrap();
        client
            .get(format!(
                "https://target.test:{}/advanced-https",
                secure.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert!(http_proxy.request().starts_with("GET http://plain.test:"));
        assert!(https_proxy.request().starts_with("CONNECT target.test:"));
        socks_proxy.assert_no_request();
        assert!(plain.request().starts_with("GET http://plain.test:"));
        assert!(secure.request().starts_with("GET /advanced-https"));

        // HTTP + SOCKS5：HTTPS 目标优先通用 SOCKS5，而不是借用 HTTP 端点。
        let socks_over_http = advanced_resolved(
            Some(http_proxy.addr.port()),
            None,
            Some(socks_proxy.addr.port()),
        );
        let client = super::build_reqwest12_with(
            &socks_over_http,
            reqwest::Client::builder()
                .add_root_certificate(test_certificate().reqwest12_cert())
                .resolve("target.test", secure.addr)
                .timeout(Duration::from_secs(5)),
        )
        .unwrap();
        client
            .get(format!(
                "https://target.test:{}/advanced-socks-precedence",
                secure.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(socks_proxy.request(), "target.test");
        assert!(secure
            .request()
            .starts_with("GET /advanced-socks-precedence"));

        let http_fallback = advanced_resolved(Some(http_proxy.addr.port()), None, None);
        let client = super::build_reqwest12_with(
            &http_fallback,
            reqwest::Client::builder()
                .add_root_certificate(test_certificate().reqwest12_cert())
                .resolve("target.test", secure.addr)
                .timeout(Duration::from_secs(5)),
        )
        .unwrap();
        client
            .get(format!(
                "https://target.test:{}/advanced-http-connect",
                secure.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert!(http_proxy.request().starts_with("CONNECT target.test:"));
        assert!(secure.request().starts_with("GET /advanced-http-connect"));
        assert!(socks_proxy.requests.is_empty());

        let socks_fallback = advanced_resolved(None, None, Some(socks_proxy.addr.port()));
        let client = super::build_reqwest12_with(
            &socks_fallback,
            reqwest::Client::builder()
                .add_root_certificate(test_certificate().reqwest12_cert())
                .resolve("target.test", secure.addr)
                .timeout(Duration::from_secs(5)),
        )
        .unwrap();
        client
            .get(format!(
                "https://target.test:{}/advanced-socks",
                secure.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(socks_proxy.request(), "target.test");
        assert!(secure.request().starts_with("GET /advanced-socks"));
        assert_eq!(https_proxy.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn reqwest13_advanced_specific_endpoints_precede_socks5_fallback() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let mut plain = spawn_target(None).await;
        let mut secure = spawn_target(Some(certificate.clone())).await;
        let mut http_proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        let mut https_proxy = spawn_http_proxy(Some(certificate), ProxyAuth::None).await;
        let mut socks_proxy = spawn_socks5_proxy().await;
        let resolved = advanced_resolved(
            Some(http_proxy.addr.port()),
            Some(https_proxy.addr.port()),
            Some(socks_proxy.addr.port()),
        );
        let client = super::build_reqwest13_with(
            &resolved,
            reqwest_13::Client::builder()
                .add_root_certificate(test_certificate().reqwest13_cert())
                .resolve("plain.test", plain.addr)
                .resolve("target.test", secure.addr)
                .timeout(Duration::from_secs(5)),
        )
        .unwrap();

        client
            .get(format!(
                "http://plain.test:{}/advanced-http-v13",
                plain.addr.port()
            ))
            .send()
            .await
            .unwrap();
        client
            .get(format!(
                "https://target.test:{}/advanced-https-v13",
                secure.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert!(http_proxy.request().starts_with("GET http://plain.test:"));
        assert!(https_proxy.request().starts_with("CONNECT target.test:"));
        socks_proxy.assert_no_request();
        assert!(plain.request().starts_with("GET http://plain.test:"));
        assert!(secure.request().starts_with("GET /advanced-https-v13"));

        // HTTP + SOCKS5：HTTPS 目标优先通用 SOCKS5，而不是借用 HTTP 端点。
        let socks_over_http = advanced_resolved(
            Some(http_proxy.addr.port()),
            None,
            Some(socks_proxy.addr.port()),
        );
        let client = super::build_reqwest13_with(
            &socks_over_http,
            reqwest_13::Client::builder()
                .add_root_certificate(test_certificate().reqwest13_cert())
                .resolve("target.test", secure.addr)
                .timeout(Duration::from_secs(5)),
        )
        .unwrap();
        client
            .get(format!(
                "https://target.test:{}/advanced-socks-precedence-v13",
                secure.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(socks_proxy.request(), "target.test");
        assert!(secure
            .request()
            .starts_with("GET /advanced-socks-precedence-v13"));

        let http_fallback = advanced_resolved(Some(http_proxy.addr.port()), None, None);
        let client = super::build_reqwest13_with(
            &http_fallback,
            reqwest_13::Client::builder()
                .add_root_certificate(test_certificate().reqwest13_cert())
                .resolve("target.test", secure.addr)
                .timeout(Duration::from_secs(5)),
        )
        .unwrap();
        client
            .get(format!(
                "https://target.test:{}/advanced-http-connect-v13",
                secure.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert!(http_proxy.request().starts_with("CONNECT target.test:"));
        assert!(secure
            .request()
            .starts_with("GET /advanced-http-connect-v13"));
        assert!(socks_proxy.requests.is_empty());

        let socks_fallback = advanced_resolved(None, None, Some(socks_proxy.addr.port()));
        let client = super::build_reqwest13_with(
            &socks_fallback,
            reqwest_13::Client::builder()
                .add_root_certificate(test_certificate().reqwest13_cert())
                .resolve("target.test", secure.addr)
                .timeout(Duration::from_secs(5)),
        )
        .unwrap();
        client
            .get(format!(
                "https://target.test:{}/advanced-socks-v13",
                secure.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(socks_proxy.request(), "target.test");
        assert!(secure.request().starts_with("GET /advanced-socks-v13"));
        assert_eq!(https_proxy.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn https_only_advanced_config_carries_http_targets_through_proxy_tls() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let mut target = spawn_target(None).await;
        let mut proxy = spawn_http_proxy(Some(certificate.clone()), ProxyAuth::None).await;
        let resolved = advanced_resolved(None, Some(proxy.addr.port()), None);

        let client12 =
            super::build_reqwest12_with(&resolved, trusted_builder12(target.addr)).unwrap();
        let response = client12
            .get(format!(
                "http://target.test:{}/https-only-v12",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert!(proxy.request().starts_with("GET http://target.test:"));
        assert!(target.request().starts_with("GET http://target.test:"));

        let client13 =
            super::build_reqwest13_with(&resolved, trusted_builder13(target.addr)).unwrap();
        let response = client13
            .get(format!(
                "http://target.test:{}/https-only-v13",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest_13::StatusCode::OK);
        assert!(proxy.request().starts_with("GET http://target.test:"));
        assert!(target.request().starts_with("GET http://target.test:"));
    }

    #[test]
    fn proxy_url_formats_schemes_ipv6_and_never_embeds_credentials() {
        for (protocol, host, expected) in [
            (
                ProxyProtocol::Http,
                "proxy.internal",
                "http://proxy.internal:8080/",
            ),
            (
                ProxyProtocol::Https,
                "proxy.internal",
                "https://proxy.internal:8080/",
            ),
            (
                ProxyProtocol::Socks5,
                "proxy.internal",
                "socks5h://proxy.internal:8080",
            ),
            (ProxyProtocol::Http, "127.0.0.1", "http://127.0.0.1:8080/"),
            (ProxyProtocol::Http, "::1", "http://[::1]:8080/"),
            (ProxyProtocol::Http, "[::1]", "http://[::1]:8080/"),
            (
                ProxyProtocol::Http,
                "2001:db8::1",
                "http://[2001:db8::1]:8080/",
            ),
        ] {
            let mut config = resolved(protocol, 8080).config().clone();
            config.host = host.into();
            config.auth_enabled = true;
            config.username = USERNAME.into();
            let resolved = ResolvedProxyConfig::new(config, Some(PASSWORD.into())).unwrap();
            let url = proxy_url(&resolved).unwrap();
            assert_eq!(url.as_str(), expected);
            assert_eq!(url.username(), "");
            assert!(url.password().is_none());
            assert!(!url.as_str().contains(USERNAME));
            assert!(!url.as_str().contains(PASSWORD));
        }
    }

    #[test]
    fn proxy_url_rejects_every_malformed_host_without_leaking_password() {
        for host in [
            "proxy internal",
            "proxy\tinternal",
            "proxy\ninternal",
            "proxy\0internal",
            "proxy\\internal",
            "proxy.internal:8080",
            "http://proxy.internal",
            "https://proxy.internal",
            "proxy.internal/path",
            "proxy.internal?query=1",
            "proxy.internal#fragment",
            "user@proxy.internal",
            "user:password@proxy.internal",
            "[::1",
            "::1]",
            "[::1]:8080",
            "[not-an-ip]",
        ] {
            let mut config = resolved(ProxyProtocol::Http, 8080).config().clone();
            config.host = host.into();
            config.auth_enabled = true;
            config.username = USERNAME.into();
            let error = match ResolvedProxyConfig::new(config, Some(PASSWORD.into())) {
                Ok(resolved) => proxy_url(&resolved).expect_err(host),
                // Task 1 已拒绝的 URL/path/userinfo 形态同样必须保持 fail-closed。
                Err(error) => error,
            };
            assert!(!error.contains(PASSWORD), "错误不得含密码: {error}");
        }
    }

    #[test]
    fn no_proxy_entries_include_loopback_and_normalize_bracketed_ipv6() {
        let mut config = resolved(ProxyProtocol::Http, 8080).config().clone();
        config.bypass = vec![
            "target.test".into(),
            ".internal".into(),
            "[2001:db8::1]".into(),
            "192.0.2.4".into(),
            "198.51.100.0/24".into(),
            "2001:db8::/32".into(),
        ];
        let resolved = ResolvedProxyConfig::new(config, None).unwrap();
        assert_eq!(
            no_proxy_list(resolved.config()),
            "localhost,127.0.0.0/8,::1,target.test,.internal,2001:db8::1,192.0.2.4,198.51.100.0/24,2001:db8::/32,localhost.,target.test.,.internal."
        );
    }

    #[test]
    fn loading_and_unavailable_fail_closed_for_both_reqwest_versions() {
        let _runtime = ProxyRuntimeTestGuard::new();
        install_loading();
        assert!(build_reqwest12(reqwest::Client::builder()).is_err());
        assert!(build_reqwest13(reqwest_13::Client::builder()).is_err());

        install_unavailable("proxy unavailable for test".into());
        assert!(build_reqwest12(reqwest::Client::builder()).is_err());
        assert!(build_reqwest13(reqwest_13::Client::builder()).is_err());
    }

    #[test]
    fn both_reqwest_versions_build_disabled_and_enabled_clients() {
        let _runtime = ProxyRuntimeTestGuard::new();
        build_reqwest12(reqwest::Client::builder()).unwrap();
        build_reqwest13(reqwest_13::Client::builder()).unwrap();

        install(resolved(ProxyProtocol::Http, 8080));
        build_reqwest12(reqwest::Client::builder()).unwrap();
        build_reqwest13(reqwest_13::Client::builder()).unwrap();
    }

    #[tokio::test]
    async fn reqwest12_enabled_replaces_old_proxy_and_keeps_loopback_direct() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let mut target = spawn_target(None).await;
        let old_proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        let mut new_proxy = spawn_http_proxy(None, ProxyAuth::Require).await;
        install(authenticated(resolved(
            ProxyProtocol::Http,
            new_proxy.addr.port(),
        )));

        let old = reqwest::Proxy::all(format!("http://{}", old_proxy.addr)).unwrap();
        let client = build_reqwest12(trusted_builder12(target.addr).proxy(old)).unwrap();
        let response = client
            .get(format!(
                "http://target.test:{}/new-proxy",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        old_proxy.assert_no_request();
        assert!(new_proxy
            .request()
            .contains(&expected_proxy_authorization()));
        assert!(target.request().starts_with("GET http://target.test:"));

        let response = client
            .get(format!("http://127.0.0.1:{}/direct", target.addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert!(target.request().starts_with("GET /direct HTTP/1.1"));
        old_proxy.assert_no_request();
        assert_eq!(new_proxy.hits.load(Ordering::SeqCst), 1);
        assert!(new_proxy.requests.is_empty());
    }

    #[tokio::test]
    async fn reqwest13_enabled_replaces_old_proxy_and_keeps_loopback_direct() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let mut target = spawn_target(None).await;
        let old_proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        let mut new_proxy = spawn_http_proxy(None, ProxyAuth::Require).await;
        install(authenticated(resolved(
            ProxyProtocol::Http,
            new_proxy.addr.port(),
        )));

        let old = reqwest_13::Proxy::all(format!("http://{}", old_proxy.addr)).unwrap();
        let client = build_reqwest13(trusted_builder13(target.addr).proxy(old)).unwrap();
        let response = client
            .get(format!(
                "http://target.test:{}/new-proxy",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest_13::StatusCode::OK);
        old_proxy.assert_no_request();
        assert!(new_proxy
            .request()
            .contains(&expected_proxy_authorization()));
        assert!(target.request().starts_with("GET http://target.test:"));

        let response = client
            .get(format!("http://127.0.0.1:{}/direct", target.addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest_13::StatusCode::OK);
        assert!(target.request().starts_with("GET /direct HTTP/1.1"));
        old_proxy.assert_no_request();
        assert_eq!(new_proxy.hits.load(Ordering::SeqCst), 1);
        assert!(new_proxy.requests.is_empty());
    }

    #[tokio::test]
    async fn http_proxy_forwards_absolute_form_and_proxy_authorization() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let mut target = spawn_target(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::Require).await;
        install(authenticated(resolved(
            ProxyProtocol::Http,
            proxy.addr.port(),
        )));

        let client = build_reqwest12(trusted_builder12(target.addr)).unwrap();
        let response = client
            .get(format!(
                "http://target.test:{}/absolute",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "target-ok");

        let proxy_request = proxy.request();
        assert!(
            proxy_request.starts_with(&format!(
                "GET http://target.test:{}/absolute HTTP/1.1",
                target.addr.port()
            )),
            "代理必须收到 absolute-form: {proxy_request}"
        );
        assert!(proxy_request.contains(&expected_proxy_authorization()));
        assert!(target.request().starts_with("GET http://target.test:"));
    }

    #[tokio::test]
    async fn reqwest13_uses_the_same_http_proxy_adapter() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let mut target = spawn_target(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        install(resolved(ProxyProtocol::Http, proxy.addr.port()));

        let certificate = reqwest_13::Certificate::from_der(&test_certificate().cert_der).unwrap();
        let client = build_reqwest13(
            reqwest_13::Client::builder()
                .add_root_certificate(certificate)
                .resolve("target.test", target.addr)
                .timeout(Duration::from_secs(5)),
        )
        .unwrap();
        let response = client
            .get(format!("http://target.test:{}/v13", target.addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest_13::StatusCode::OK);
        assert!(proxy.request().starts_with("GET http://target.test:"));
        assert!(target.request().starts_with("GET http://target.test:"));
    }

    #[tokio::test]
    async fn disabled_proxy_explicitly_connects_directly() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let mut target = spawn_target(None).await;
        let proxy = spawn_http_proxy(None, ProxyAuth::None).await;

        let client = build_reqwest12(trusted_builder12(target.addr)).unwrap();
        let response = client
            .get(format!("http://target.test:{}/direct", target.addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert!(target.request().starts_with("GET /direct HTTP/1.1"));
        proxy.assert_no_request();
    }

    #[tokio::test]
    async fn direct_scope_bypasses_proxy_and_proxy_unavailable_state() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let mut target = spawn_target(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        let mut config = resolved(ProxyProtocol::Http, proxy.addr.port())
            .config()
            .clone();
        config.direct_scopes = vec![crate::net::proxy::ProxyScope::Usage];
        install(ResolvedProxyConfig::new(config, None).unwrap());

        let direct = super::build_reqwest12_for(
            crate::net::proxy::ProxyScope::Usage,
            trusted_builder12(target.addr),
        )
        .unwrap();
        direct
            .get(format!(
                "http://target.test:{}/scope-direct",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert!(target.request().starts_with("GET /scope-direct HTTP/1.1"));
        proxy.assert_no_request();

        let proxied = super::build_reqwest12_for(
            crate::net::proxy::ProxyScope::Gateway,
            trusted_builder12(target.addr),
        )
        .unwrap();
        proxied
            .get(format!(
                "http://target.test:{}/scope-proxy",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert!(proxy.request().starts_with("GET http://target.test:"));
        assert!(target.request().starts_with("GET http://target.test:"));

        crate::net::proxy::install_unavailable_with_direct_scopes(
            "proxy credentials unavailable".into(),
            vec![crate::net::proxy::ProxyScope::Usage],
        );
        let direct = super::build_reqwest12_for(
            crate::net::proxy::ProxyScope::Usage,
            trusted_builder12(target.addr),
        )
        .unwrap();
        direct
            .get(format!(
                "http://target.test:{}/unavailable-direct",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert!(target
            .request()
            .starts_with("GET /unavailable-direct HTTP/1.1"));
        assert!(super::build_reqwest12_for(
            crate::net::proxy::ProxyScope::Gateway,
            trusted_builder12(target.addr),
        )
        .is_err());
        assert!(super::build_reqwest13_for(
            crate::net::proxy::ProxyScope::Usage,
            reqwest_13::Client::builder(),
        )
        .is_ok());
        assert!(super::build_reqwest13_for(
            crate::net::proxy::ProxyScope::Gateway,
            reqwest_13::Client::builder(),
        )
        .is_err());
    }

    #[tokio::test]
    async fn custom_bypass_and_mandatory_loopback_skip_proxy() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let mut target = spawn_target(None).await;
        let proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        let mut config = resolved(ProxyProtocol::Http, proxy.addr.port())
            .config()
            .clone();
        config.bypass = vec!["target.test".into()];
        install(ResolvedProxyConfig::new(config, None).unwrap());

        let client = build_reqwest12(trusted_builder12(target.addr)).unwrap();
        client
            .get(format!("http://target.test:{}/bypass", target.addr.port()))
            .send()
            .await
            .unwrap();
        assert!(target.request().starts_with("GET /bypass HTTP/1.1"));

        client
            .get(format!("http://127.0.0.1:{}/loopback", target.addr.port()))
            .send()
            .await
            .unwrap();
        assert!(target.request().starts_with("GET /loopback HTTP/1.1"));
        proxy.assert_no_request();
    }

    // 两版 reqwest 都必须把 FQDN 根尾点视为等价域名，并保留真实子域边界。
    macro_rules! reqwest_bypass_root_dot_test {
        ($name:ident, $build:ident, $trusted_builder:ident) => {
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                let _runtime = ProxyRuntimeTestGuard::new();
                for per_protocol in [false, true] {
                    for bypass in [
                        "target.test",
                        "target.test.",
                        ".target.test",
                        ".target.test.",
                    ] {
                        let mut target = spawn_target(None).await;
                        let mut proxy = spawn_http_proxy(None, ProxyAuth::Reject).await;
                        let mut config = if per_protocol {
                            advanced_resolved(Some(proxy.addr.port()), None, None)
                        } else {
                            resolved(ProxyProtocol::Http, proxy.addr.port())
                        }
                        .config()
                        .clone();
                        config.bypass = vec![bypass.into()];
                        let candidate = ResolvedProxyConfig::new(config, None).unwrap();
                        let mut builder = $trusted_builder(target.addr);
                        for host in [
                            "target.test.",
                            "sub.target.test",
                            "sub.target.test.",
                            "nottarget.test",
                            "nottarget.test.",
                            "target.test.evil",
                            "target.test.evil.",
                            "localhost",
                            "localhost.",
                        ] {
                            builder = builder.resolve(host, target.addr);
                        }
                        let client = super::$build(&candidate, builder).unwrap();

                        for host in [
                            "target.test",
                            "target.test.",
                            "sub.target.test",
                            "sub.target.test.",
                            "127.0.0.1",
                            "localhost",
                            "localhost.",
                        ] {
                            let response = client
                                .get(format!(
                                    "http://{host}:{}/bypass-root-dot",
                                    target.addr.port()
                                ))
                                .send()
                                .await
                                .unwrap();
                            assert_eq!(
                                response.status().as_u16(),
                                200,
                                "per_protocol={per_protocol}, bypass={bypass}, host={host}"
                            );
                            assert!(target
                                .request()
                                .starts_with("GET /bypass-root-dot HTTP/1.1"));
                        }
                        proxy.assert_no_request();

                        let direct_hits = target.hits.load(Ordering::SeqCst);
                        for host in [
                            "nottarget.test",
                            "nottarget.test.",
                            "target.test.evil",
                            "target.test.evil.",
                        ] {
                            let response = client
                                .get(format!(
                                    "http://{host}:{}/must-use-proxy",
                                    target.addr.port()
                                ))
                                .send()
                                .await
                                .unwrap();
                            assert_eq!(
                                response.status().as_u16(),
                                407,
                                "per_protocol={per_protocol}, bypass={bypass}, host={host}"
                            );
                            assert!(proxy.request().starts_with(&format!("GET http://{host}:")));
                        }
                        assert_eq!(target.hits.load(Ordering::SeqCst), direct_hits);
                    }
                }
            }
        };
    }

    reqwest_bypass_root_dot_test!(
        reqwest12_bypass_matches_domains_with_or_without_root_dot,
        build_reqwest12_with,
        trusted_builder12
    );
    reqwest_bypass_root_dot_test!(
        reqwest13_bypass_matches_domains_with_or_without_root_dot,
        build_reqwest13_with,
        trusted_builder13
    );

    #[tokio::test]
    async fn proxy_407_does_not_fall_back_to_direct_target() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let target = spawn_target(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::Reject).await;
        install(authenticated(resolved(
            ProxyProtocol::Http,
            proxy.addr.port(),
        )));

        let client = build_reqwest12(trusted_builder12(target.addr)).unwrap();
        let response = client
            .get(format!(
                "http://target.test:{}/must-not-leak",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::PROXY_AUTHENTICATION_REQUIRED
        );
        assert!(proxy.request().contains("must-not-leak"));
        target.assert_no_request();
    }

    #[tokio::test]
    async fn http_proxy_connect_carries_https_target() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let mut target = spawn_target(Some(certificate)).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        install(resolved(ProxyProtocol::Http, proxy.addr.port()));

        let client = build_reqwest12(trusted_builder12(target.addr)).unwrap();
        let response = client
            .get(format!(
                "https://target.test:{}/connect",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "target-ok");
        assert!(proxy.request().starts_with(&format!(
            "CONNECT target.test:{} HTTP/1.1",
            target.addr.port()
        )));
        assert!(target.request().starts_with("GET /connect HTTP/1.1"));
    }

    #[tokio::test]
    async fn https_proxy_terminates_tls_then_connects_to_https_target() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let mut target = spawn_target(Some(certificate.clone())).await;
        let mut proxy = spawn_http_proxy(Some(certificate), ProxyAuth::None).await;
        let mut config = resolved(ProxyProtocol::Https, proxy.addr.port())
            .config()
            .clone();
        // 测试证书包含 localhost；生产仍严格校验到代理自身的 TLS。
        config.host = "localhost".into();
        install(ResolvedProxyConfig::new(config, None).unwrap());

        let client = build_reqwest12(trusted_builder12(target.addr)).unwrap();
        let response = client
            .get(format!(
                "https://target.test:{}/tls-proxy",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "target-ok");
        assert!(proxy.request().starts_with("CONNECT target.test:"));
        assert!(target.request().starts_with("GET /tls-proxy HTTP/1.1"));
    }

    #[tokio::test]
    async fn socks5h_sends_unresolvable_domain_to_proxy_with_authentication() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let mut target = spawn_target(None).await;
        let mut proxy = spawn_socks5_proxy().await;
        install(authenticated(resolved(
            ProxyProtocol::Socks5,
            proxy.addr.port(),
        )));

        // 故意不使用 ClientBuilder::resolve：若在本机解析 .invalid，请求会在连接代理前失败。
        let client =
            build_reqwest12(reqwest::Client::builder().timeout(Duration::from_secs(5))).unwrap();
        let response = client
            .get(format!(
                "http://unresolvable.invalid:{}/remote-dns",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "target-ok");
        assert_eq!(proxy.request(), "unresolvable.invalid");
        assert!(target.request().starts_with("GET /remote-dns HTTP/1.1"));
    }

    #[tokio::test]
    async fn reqwest13_socks5h_sends_unresolvable_domain_to_proxy_with_authentication() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let mut target = spawn_target(None).await;
        let mut proxy = spawn_socks5_proxy().await;
        install(authenticated(resolved(
            ProxyProtocol::Socks5,
            proxy.addr.port(),
        )));

        let client =
            build_reqwest13(reqwest_13::Client::builder().timeout(Duration::from_secs(5))).unwrap();
        let response = client
            .get(format!(
                "http://unresolvable.invalid:{}/remote-dns-v13",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest_13::StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "target-ok");
        assert_eq!(proxy.request(), "unresolvable.invalid");
        assert!(target.request().starts_with("GET /remote-dns-v13 HTTP/1.1"));
    }

    #[tokio::test]
    async fn reqwest13_https_proxy_terminates_tls_then_connects_to_https_target() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let certificate = test_certificate();
        let mut target = spawn_target(Some(certificate.clone())).await;
        let mut proxy = spawn_http_proxy(Some(certificate), ProxyAuth::None).await;
        let mut config = resolved(ProxyProtocol::Https, proxy.addr.port())
            .config()
            .clone();
        config.host = "localhost".into();
        install(ResolvedProxyConfig::new(config, None).unwrap());

        let client = build_reqwest13(trusted_builder13(target.addr)).unwrap();
        let response = client
            .get(format!(
                "https://target.test:{}/tls-proxy-v13",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest_13::StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "target-ok");
        assert!(proxy.request().starts_with("CONNECT target.test:"));
        assert!(target.request().starts_with("GET /tls-proxy-v13 HTTP/1.1"));
    }

    #[tokio::test]
    async fn reqwest13_disabled_proxy_explicitly_connects_directly() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let mut target = spawn_target(None).await;
        let old_proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        let old = reqwest_13::Proxy::all(format!("http://{}", old_proxy.addr)).unwrap();

        let client = build_reqwest13(trusted_builder13(target.addr).proxy(old)).unwrap();
        let response = client
            .get(format!(
                "http://target.test:{}/direct-v13",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest_13::StatusCode::OK);
        assert!(target.request().starts_with("GET /direct-v13 HTTP/1.1"));
        old_proxy.assert_no_request();
    }

    #[tokio::test]
    async fn reqwest13_mandatory_loopback_bypass_skips_proxy() {
        let _runtime = ProxyRuntimeTestGuard::new();
        let mut target = spawn_target(None).await;
        let proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        install(resolved(ProxyProtocol::Http, proxy.addr.port()));

        let client = build_reqwest13(trusted_builder13(target.addr)).unwrap();
        let response = client
            .get(format!(
                "http://127.0.0.1:{}/loopback-v13",
                target.addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest_13::StatusCode::OK);
        assert!(target.request().starts_with("GET /loopback-v13 HTTP/1.1"));
        proxy.assert_no_request();
    }
}
