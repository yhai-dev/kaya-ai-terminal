//! 审计 judge 的窄 HTTP 出口。只接受 Chat Completions JSON，不提供通用 fetch。
//! API key、转录与响应只活在内存中；错误使用固定类别，不回显 reqwest URL/正文。
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;

pub const JUDGE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

// 不派生 Debug / Serialize，防止请求与凭据被诊断日志意外序列化。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JudgeRequest {
    pub url: String,
    pub api_key: String,
    pub body: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JudgeResponse {
    pub status: u16,
    pub content_type: String,
    pub body: String,
}

pub async fn fetch(args: JudgeRequest) -> Result<JudgeResponse, String> {
    let url = validate_request(&args)?;
    let client = super::proxy_reqwest::build_reqwest12_for(
        super::proxy::ProxyScope::Models,
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(JUDGE_TIMEOUT),
    )
    .map_err(|_| "audit_judge_proxy_unavailable".to_string())?;
    let mut request = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .body(args.body);
    if !args.api_key.is_empty() {
        request = request.bearer_auth(args.api_key);
    }
    let mut response = request.send().await.map_err(transport_error)?;
    let status = response.status();
    if !status.is_success() {
        // 不读取不信任的错误正文，不回传 Location/Set-Cookie/认证相关头。
        return Ok(JudgeResponse {
            status: status.as_u16(),
            content_type: "application/json".into(),
            body: r#"{"error":{"message":"audit_judge_upstream_error","type":"upstream_error"}}"#
                .into(),
        });
    }
    if response
        .content_length()
        .is_some_and(|size| size > MAX_RESPONSE_BYTES as u64)
    {
        return Err("audit_judge_response_too_large".into());
    }
    let content_type = if response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
        }) {
        "text/event-stream"
    } else {
        "application/json"
    };
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
            return Err("audit_judge_response_too_large".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(JudgeResponse {
        status: status.as_u16(),
        content_type: content_type.into(),
        body: String::from_utf8(bytes).map_err(|_| "audit_judge_invalid_response".to_string())?,
    })
}

fn transport_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "audit_judge_timeout"
    } else {
        "audit_judge_transport_failed"
    }
    .into()
}

fn validate_request(args: &JudgeRequest) -> Result<Url, String> {
    let invalid = || "audit_judge_invalid_request".to_string();
    if args.body.len() > MAX_REQUEST_BYTES || args.api_key.len() > 16 * 1024 {
        return Err(invalid());
    }
    let url = Url::parse(&args.url).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !url.path().ends_with("/chat/completions")
    {
        return Err(invalid());
    }
    let body: serde_json::Value = serde_json::from_str(&args.body).map_err(|_| invalid())?;
    if !body.is_object()
        || body["stream"].as_bool() != Some(true)
        || !body["model"]
            .as_str()
            .is_some_and(|model| !model.is_empty())
        || !body["messages"].is_array()
    {
        return Err(invalid());
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::proxy::{install, install_unavailable, ProxyProtocol};
    use crate::net::proxy_test_support::{
        authenticated, expected_proxy_authorization, resolved, spawn_http_proxy, ProxyAuth,
        ProxyRuntimeTestGuard,
    };
    use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

    fn wire() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../../../../tests/fixtures/audit-judge-wire.json"
        ))
        .unwrap()
    }

    fn args(url: String) -> JudgeRequest {
        let wire = wire();
        JudgeRequest {
            url,
            api_key: wire["request"]["api_key"].as_str().unwrap().into(),
            body: wire["request"]["body"].as_str().unwrap().into(),
        }
    }

    async fn target() -> MockServer {
        let target = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/v1/chat/completions"))
            .and(matchers::header("authorization", "Bearer sk-judge-fixture"))
            .and(matchers::body_json(
                serde_json::from_str::<serde_json::Value>(
                    wire()["request"]["body"].as_str().unwrap(),
                )
                .unwrap(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                wire()["response"]["body"].as_str().unwrap(),
                "text/event-stream",
            ))
            .mount(&target)
            .await;
        target
    }

    #[tokio::test]
    async fn recording_proxy_carries_judge_wire_and_new_requests_use_current_proxy() {
        let _guard = ProxyRuntimeTestGuard::new();
        let target = target().await;
        let mut first = spawn_http_proxy(None, ProxyAuth::Require).await;
        install(authenticated(resolved(
            ProxyProtocol::Http,
            first.addr.port(),
        )));
        let url = format!(
            "http://judge.test:{}/v1/chat/completions",
            target.address().port()
        );
        let response = fetch(args(url.clone())).await.unwrap();
        assert_eq!(serde_json::to_value(response).unwrap(), wire()["response"]);
        let recorded = first.request();
        assert!(recorded.starts_with("POST http://judge.test:"));
        assert!(recorded.contains(&expected_proxy_authorization()));

        let mut second = spawn_http_proxy(None, ProxyAuth::Require).await;
        install(authenticated(resolved(
            ProxyProtocol::Http,
            second.addr.port(),
        )));
        fetch(args(url)).await.unwrap();
        assert!(second.request().contains(&expected_proxy_authorization()));
        assert!(first.requests.is_empty());
        assert_eq!(target.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn loopback_is_direct_but_unavailable_has_zero_outbound() {
        let _guard = ProxyRuntimeTestGuard::new();
        let target = target().await;
        let proxy = spawn_http_proxy(None, ProxyAuth::Reject).await;
        install(resolved(ProxyProtocol::Http, proxy.addr.port()));
        let url = format!("{}/v1/chat/completions", target.uri());
        fetch(args(url.clone())).await.unwrap();
        proxy.assert_no_request();
        target.reset().await;
        install_unavailable("unsafe error with secret".into());
        assert_eq!(
            fetch(args(url)).await.err().unwrap(),
            "audit_judge_proxy_unavailable"
        );
        assert!(target.received_requests().await.unwrap().is_empty());
        proxy.assert_no_request();
    }

    #[tokio::test]
    async fn rejects_invalid_requests_before_outbound() {
        let _guard = ProxyRuntimeTestGuard::new();
        let target = target().await;
        for url in [
            format!("{}/arbitrary", target.uri()),
            "file:///chat/completions".into(),
            "https://user:secret@judge.test/chat/completions".into(),
        ] {
            assert_eq!(
                fetch(args(url)).await.err().unwrap(),
                "audit_judge_invalid_request"
            );
        }
        for body in [
            "[]".into(),
            "{}".into(),
            "{\"stream\":false}".into(),
            "x".repeat(MAX_REQUEST_BYTES + 1),
        ] {
            let mut request = args(format!("{}/v1/chat/completions", target.uri()));
            request.body = body;
            assert_eq!(
                fetch(request).await.err().unwrap(),
                "audit_judge_invalid_request"
            );
        }
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn upstream_errors_and_redirects_never_echo_body_or_forward_credentials() {
        let _guard = ProxyRuntimeTestGuard::new();
        let target = MockServer::start().await;
        let destination = MockServer::start().await;
        for status in [302, 401, 429, 500] {
            target.reset().await;
            Mock::given(matchers::any())
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("location", format!("{}/stolen", destination.uri()))
                        .insert_header("set-cookie", "secret-cookie")
                        .set_body_string("sk-judge-fixture audit private body"),
                )
                .mount(&target)
                .await;
            let response = fetch(args(format!("{}/v1/chat/completions", target.uri())))
                .await
                .unwrap();
            assert_eq!(response.status, status);
            assert_eq!(response.content_type, "application/json");
            assert!(!response.body.contains("sk-judge-fixture"));
            assert!(!response.body.contains("private"));
            assert!(response.body.contains("audit_judge_upstream_error"));
        }
        assert!(destination.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn response_size_is_bounded() {
        let _guard = ProxyRuntimeTestGuard::new();
        let target = MockServer::start().await;
        Mock::given(matchers::any())
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(vec![b'x'; MAX_RESPONSE_BYTES + 1]),
            )
            .mount(&target)
            .await;
        assert_eq!(
            fetch(args(format!("{}/v1/chat/completions", target.uri())))
                .await
                .err()
                .unwrap(),
            "audit_judge_response_too_large"
        );
    }
    #[tokio::test]
    async fn cancelling_buffered_sse_closes_the_actual_outbound_socket() {
        use futures::future::{AbortHandle, Abortable};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _guard = ProxyRuntimeTestGuard::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            loop {
                head.push(socket.read_u8().await.unwrap());
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let head = String::from_utf8(head).unwrap();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            socket.read_exact(&mut vec![0; length]).await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n").await.unwrap();
            ready_tx.send(()).unwrap();
            // 半开 SSE：没有终止 chunk，取消必须关闭连接，而不是只丢掉 UI promise。
            let mut remaining = Vec::new();
            socket.read_to_end(&mut remaining).await
        });
        let (abort, registration) = AbortHandle::new_pair();
        {
            let request = Abortable::new(
                fetch(args(format!("http://{addr}/v1/chat/completions"))),
                registration,
            );
            tokio::pin!(request);
            tokio::select! {
                result = &mut request => panic!("request completed unexpectedly: {}", result.is_ok()),
                _ = ready_rx => {}
            }
            abort.abort();
            assert!(request.await.is_err());
        } // 和 IPC run 一样，在返回时 drop Abortable 及其内部 reqwest future。
        let closed = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert!(
            closed.is_ok()
                || closed
                    .as_ref()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset)
        );
    }

    #[tokio::test]
    async fn chunked_response_limit_does_not_depend_on_content_length() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _guard = ProxyRuntimeTestGuard::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            socket.read_exact(&mut vec![0; length]).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..=MAX_RESPONSE_BYTES / chunk.len() {
                if socket.write_all(b"10000\r\n").await.is_err() {
                    break;
                }
                if socket.write_all(&chunk).await.is_err() {
                    break;
                }
                if socket.write_all(b"\r\n").await.is_err() {
                    break;
                }
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
        });
        assert_eq!(
            fetch(args(format!("http://{addr}/v1/chat/completions")))
                .await
                .err()
                .unwrap(),
            "audit_judge_response_too_large"
        );
        server.abort();
    }
}
