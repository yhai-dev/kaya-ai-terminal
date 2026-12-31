use super::*;
use crate::net::proxy::install_unavailable;
use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn retry_wait_uses_current_proxy_and_unavailable_sends_nothing() {
    let _guard = ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(|_: &wiremock::Request| {
            install_unavailable("changed while waiting".into());
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .set_body_json(json!({"ok":false}))
        })
        .mount(&server)
        .await;
    assert!(slack_api(
        &build_slack_http,
        &server.uri(),
        "token",
        "chat.postMessage",
        json!({})
    )
    .await
    .is_err());
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        1,
        "429等待后的新attempt不可再用旧direct client"
    );
}

#[tokio::test]
async fn auth_test_wait_then_connections_open_uses_new_proxy() {
    use crate::net::proxy::install;
    use crate::net::proxy_test_support::{http_proxy_config, spawn_http_proxy, ProxyAuth};
    use std::sync::atomic::Ordering;
    let _guard = ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let a = spawn_http_proxy(None, ProxyAuth::None).await;
    let b = spawn_http_proxy(None, ProxyAuth::None).await;
    install(http_proxy_config(a.addr.port()));
    let port = b.addr.port();
    Mock::given(wiremock::matchers::path("/api/auth.test"))
        .respond_with(move |_: &wiremock::Request| {
            install(http_proxy_config(port));
            ResponseTemplate::new(200).set_body_json(json!({"ok":true,"user_id":"UBOT"}))
        })
        .mount(&server)
        .await;
    Mock::given(wiremock::matchers::path("/api/apps.connections.open"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"ok":false,"error":"stop_before_ws"})),
        )
        .mount(&server)
        .await;
    let cfg = SlackConfig {
        bot_token: "bot".into(),
        app_token: "app".into(),
        base_url: Some(format!("http://target.test:{}", server.address().port())),
        locale: Locale::default(),
    };
    let (tx, _) = mpsc::unbounded_channel();
    let (_, rx) = watch::channel(false);
    assert!(
        run_slack_connection(&cfg, &build_slack_http, tx, rx, None, None)
            .await
            .unwrap_err()
            .contains("stop_before_ws")
    );
    assert_eq!(a.hits.load(Ordering::SeqCst), 1);
    assert_eq!(b.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn network_retry_wait_cannot_use_old_direct_client() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _guard = ProxyRuntimeTestGuard::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            stream.read(&mut request).await.unwrap();
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                install_unavailable("changed before network retry".into());
            } else {
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}").await.unwrap();
            }
        }
    });
    let result = slack_api(
        &build_slack_http,
        &format!("http://{address}"),
        "token",
        "chat.postMessage",
        json!({}),
    )
    .await;
    server.abort();
    assert!(result.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[test]
fn blocking_client_cache_wait_rechecks_generation_after_lock() {
    let (ready, transport_rx) = std::sync::mpsc::sync_channel(0);
    let (go, run) = std::sync::mpsc::sync_channel(0);
    let task = std::thread::spawn(move || {
        // guard与构造/读取在同一线程,不触发测试夹具跨线程稳定性等待。
        let _guard = ProxyRuntimeTestGuard::new();
        let cfg = SlackConfig {
            bot_token: "bot".into(),
            app_token: "app".into(),
            base_url: None,
            locale: Locale::default(),
        };
        let transport = std::sync::Arc::new(SlackTransport::new(&cfg).unwrap());
        ready.send(transport.clone()).unwrap();
        run.recv().unwrap();
        transport.http()
    });
    let transport = transport_rx.recv().unwrap();
    let held = transport.http.lock();
    go.send(()).unwrap();
    // 竞争线程可进入锁等待;不依据墙钟断言调度。即使极慢runner尚未
    // 调度worker,新状态先于锁释放,正确实现也必须拒绝旧Direct缓存。
    for _ in 0..100_000 {
        std::thread::yield_now();
    }
    install_unavailable("changed while cache locked".into());
    drop(held);
    assert!(
        task.join().unwrap().is_err(),
        "锁等待结束后不可返回旧Direct缓存"
    );
}
