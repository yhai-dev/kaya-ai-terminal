use super::*;
use crate::net::proxy::{install, install_unavailable};
use crate::net::proxy_test_support::{
    http_proxy_config, spawn_http_proxy, ProxyAuth, ProxyRuntimeTestGuard,
};
use std::sync::atomic::Ordering;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn cfg(server: &MockServer) -> FeishuConfig {
    FeishuConfig {
        app_id: "cli_wait".into(),
        app_secret: "secret".into(),
        base_url: Some(format!("http://target.test:{}", server.address().port())),
        ws_endpoint_url: None,
        locale: Locale::default(),
    }
}
fn message_body() -> Value {
    json!({"code":0,"msg":"ok","data":{"message_id":"om_wait","msg_type":"text","create_time":"1","update_time":"1","deleted":false,"updated":false,"chat_id":"oc_wait","sender":{"id":"a","id_type":"app_id","sender_type":"app","tenant_key":"t"},"body":{"content":"{}"}}})
}

#[tokio::test]
async fn token_wait_then_text_card_and_patch_use_current_proxy() {
    let _guard = ProxyRuntimeTestGuard::new();
    for operation in ["text", "card", "patch"] {
        let server = MockServer::start().await;
        let a = spawn_http_proxy(None, ProxyAuth::None).await;
        let b = spawn_http_proxy(None, ProxyAuth::None).await;
        install(http_proxy_config(a.addr.port()));
        let port = b.addr.port();
        Mock::given(path("/open-apis/auth/v3/tenant_access_token/internal"))
            .respond_with(move |_: &wiremock::Request| {
                install(http_proxy_config(port));
                ResponseTemplate::new(200)
                    .insert_header("connection", "close")
                    .set_body_json(
                        json!({"code":0,"msg":"ok","tenant_access_token":"token","expire":7200}),
                    )
            })
            .mount(&server)
            .await;
        Mock::given(method(if operation == "patch" {
            "PATCH"
        } else {
            "POST"
        }))
        .and(path(if operation == "patch" {
            "/open-apis/im/v1/messages/om_wait"
        } else {
            "/open-apis/im/v1/messages"
        }))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("connection", "close")
                .set_body_json(message_body()),
        )
        .mount(&server)
        .await;
        let transport = FeishuTransport::with_config(&cfg(&server), Locale::default()).unwrap();
        match operation {
            "text" => transport.send_text("oc_wait", "hello").await.unwrap(),
            "card" => assert_eq!(
                transport
                    .create_card_message("oc_wait", json!({"elements":[]}))
                    .await
                    .unwrap(),
                "om_wait"
            ),
            _ => transport.patch_card("om_wait", "hello").await.unwrap(),
        }
        assert_eq!(
            a.hits.load(Ordering::SeqCst),
            1,
            "{operation}: A只能收到已发出的token请求"
        );
        assert_eq!(
            b.hits.load(Ordering::SeqCst),
            1,
            "{operation}: token等待后的新请求必须到B"
        );
    }
}

#[tokio::test]
async fn token_wait_then_unavailable_has_no_message_request() {
    let _guard = ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let proxy = spawn_http_proxy(None, ProxyAuth::None).await;
    install(http_proxy_config(proxy.addr.port()));
    Mock::given(path("/open-apis/auth/v3/tenant_access_token/internal"))
        .respond_with(|_: &wiremock::Request| {
            install_unavailable("test".into());
            ResponseTemplate::new(200)
                .insert_header("connection", "close")
                .set_body_json(
                    json!({"code":0,"msg":"ok","tenant_access_token":"token","expire":7200}),
                )
        })
        .mount(&server)
        .await;
    let transport = FeishuTransport::with_config(&cfg(&server), Locale::default()).unwrap();
    let error = transport.send_text("oc_wait", "hello").await.unwrap_err();
    assert!(error.contains("proxy unavailable"), "{error}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn self_build_10012_is_business_error_without_implicit_app_ticket_request() {
    let _guard = ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let proxy = spawn_http_proxy(None, ProxyAuth::None).await;
    install(http_proxy_config(proxy.addr.port()));
    Mock::given(path("/open-apis/auth/v3/tenant_access_token/internal"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("connection", "close")
                .set_body_json(
                    json!({"code":0,"msg":"ok","tenant_access_token":"token","expire":7200}),
                ),
        )
        .mount(&server)
        .await;
    Mock::given(path("/open-apis/im/v1/messages"))
        .respond_with(|_: &wiremock::Request| {
            install_unavailable("test".into());
            ResponseTemplate::new(200)
                .insert_header("connection", "close")
                .set_body_json(json!({"code":10012,"msg":"app ticket invalid"}))
        })
        .mount(&server)
        .await;
    let transport = FeishuTransport::with_config(&cfg(&server), Locale::default()).unwrap();
    assert!(transport
        .send_text("oc_wait", "hello")
        .await
        .unwrap_err()
        .contains("10012"));
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        2,
        "自建应用不支持商店app_ticket流程,不得暗发额外app_secret请求"
    );
}

#[tokio::test]
async fn token_manager_and_cache_lock_waits_select_proxy_after_release() {
    let _guard = ProxyRuntimeTestGuard::new();
    for gate in ["manager", "cache"] {
        let server = MockServer::start().await;
        let a = spawn_http_proxy(None, ProxyAuth::None).await;
        let b = spawn_http_proxy(None, ProxyAuth::None).await;
        install(http_proxy_config(a.addr.port()));
        Mock::given(path("/open-apis/auth/v3/tenant_access_token/internal"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("connection", "close")
                    .set_body_json(
                        json!({"code":0,"msg":"ok","tenant_access_token":"token","expire":7200}),
                    ),
            )
            .mount(&server)
            .await;
        Mock::given(path("/open-apis/im/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("connection", "close")
                    .set_body_json(message_body()),
            )
            .mount(&server)
            .await;
        let transport = FeishuTransport::with_config(&cfg(&server), Locale::default()).unwrap();
        let initial = transport.client().await.unwrap();
        if gate == "manager" {
            let held = initial.config.token_manager.lock().await;
            let mut waiting = Box::pin(transport.send_text("oc_wait", "hi"));
            assert!(futures::poll!(&mut waiting).is_pending());
            install(http_proxy_config(b.addr.port()));
            drop(held);
            waiting.await.unwrap();
        } else {
            let cache = initial.config.token_manager.lock().await.get_cache();
            let held = cache.write().await;
            let mut waiting = Box::pin(transport.send_text("oc_wait", "hi"));
            assert!(futures::poll!(&mut waiting).is_pending());
            install(http_proxy_config(b.addr.port()));
            drop(held);
            waiting.await.unwrap();
        }
        assert_eq!(
            a.hits.load(Ordering::SeqCst),
            0,
            "{gate}: 锁等待期间未发HTTP,不可沿旧A"
        );
        assert_eq!(
            b.hits.load(Ordering::SeqCst),
            2,
            "{gate}: token与正文均应走B"
        );
    }
}

#[tokio::test]
async fn client_cache_lock_wait_does_not_freeze_generation() {
    let _guard = ProxyRuntimeTestGuard::new();
    let target = crate::net::proxy_test_support::spawn_target(None).await;
    let a = spawn_http_proxy(None, ProxyAuth::None).await;
    let b = spawn_http_proxy(None, ProxyAuth::None).await;
    install(http_proxy_config(a.addr.port()));
    let mut config = cfg(&MockServer::start().await);
    config.base_url = Some(format!("http://target.test:{}", target.addr.port()));
    let transport = FeishuTransport::with_config(&config, Locale::default()).unwrap();
    let held = transport.client.lock().await;
    let mut waiting = Box::pin(transport.client());
    assert!(futures::poll!(&mut waiting).is_pending());
    install(http_proxy_config(b.addr.port()));
    drop(held);
    waiting
        .await
        .unwrap()
        .config
        .http_client
        .get(config.base_url.unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(a.hits.load(Ordering::SeqCst), 0);
    assert_eq!(b.hits.load(Ordering::SeqCst), 1);
}
