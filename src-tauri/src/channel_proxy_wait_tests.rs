use super::*;
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test(flavor = "current_thread")]
async fn feishu_probe_reselects_proxy_after_token_and_each_probe_wait() {
    let guard = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _home_lock = crate::HOME_LOCK.lock();
    let _home = crate::app_log_tauri::HomeGuard::new();
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    let third =
        crate::test_support::spawn_recording_http_proxy(r#"{"code":0,"msg":"ok"}"#.into()).await;
    let route = |port| {
        kaya_core::net::proxy::ResolvedProxyConfig::new(
            kaya_core::net::proxy::AppProxyConfig {
                enabled: true,
                host: "127.0.0.1".into(),
                port,
                ..Default::default()
            },
            None,
        )
        .unwrap()
    };
    guard.install(route(first.address().port()));
    let port = second.address().port();
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            kaya_core::net::proxy::install(
                kaya_core::net::proxy::ResolvedProxyConfig::new(
                    kaya_core::net::proxy::AppProxyConfig {
                        enabled: true,
                        host: "127.0.0.1".into(),
                        port,
                        ..Default::default()
                    },
                    None,
                )
                .unwrap(),
            );
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"code":0,"tenant_access_token":"token"}))
        })
        .mount(&first)
        .await;
    let port = third.addr.port();
    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            kaya_core::net::proxy::install(
                kaya_core::net::proxy::ResolvedProxyConfig::new(
                    kaya_core::net::proxy::AppProxyConfig {
                        enabled: true,
                        host: "127.0.0.1".into(),
                        port,
                        ..Default::default()
                    },
                    None,
                )
                .unwrap(),
            );
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"code":0,"msg":"ok"}))
        })
        .mount(&second)
        .await;
    probe_feishu_platform_at("http://probe.invalid/open-apis", "app", "secret").await;
    assert_eq!(first.received_requests().await.unwrap().len(), 1);
    let requests = second.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/open-apis/bot/v3/info");
    assert_eq!(third.hits(), 1);
    assert!(third.requests()[0].starts_with("GET http://probe.invalid/open-apis/im/v1/chats"));
}

#[tokio::test(flavor = "current_thread")]
async fn feishu_probe_unavailable_after_token_has_no_followup_requests() {
    let guard = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _home_lock = crate::HOME_LOCK.lock();
    let _home = crate::app_log_tauri::HomeGuard::new();
    let proxy = MockServer::start().await;
    guard.install(
        kaya_core::net::proxy::ResolvedProxyConfig::new(
            kaya_core::net::proxy::AppProxyConfig {
                enabled: true,
                host: "127.0.0.1".into(),
                port: proxy.address().port(),
                ..Default::default()
            },
            None,
        )
        .unwrap(),
    );
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(|_: &wiremock::Request| {
            kaya_core::net::proxy::install_unavailable("test".into());
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"code":0,"tenant_access_token":"token"}))
        })
        .mount(&proxy)
        .await;
    probe_feishu_platform_at("http://probe.invalid/open-apis", "app", "secret").await;
    assert_eq!(proxy.received_requests().await.unwrap().len(), 1);
}
