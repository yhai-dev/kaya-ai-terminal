//! Git 的本地回环入口只转发获准仓库的一次 smart HTTP 会话。
//! 固定主机、仓库、服务及方法，禁止重定向。凭据只在宿主向获准域发请求时使用。
use super::*;
use crate::net::proxy::ProxyScope;
use axum::body::Body;
use hyper::{Request, Response, StatusCode};
use tokio::net::TcpListener;

fn client() -> Result<reqwest::Client, ToolError> {
    crate::net::proxy_reqwest::build_reqwest12_for(
        ProxyScope::Remote,
        reqwest::Client::builder()
            .user_agent("Kaya-Git")
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(120)),
    )
    .map_err(|_| failed("git_remote_proxy_unavailable"))
}

#[cfg(not(test))]
async fn credential(url: &str) -> Option<(String, String)> {
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let host = &parsed[url::Position::BeforeHost..url::Position::AfterPort];
    let helper = platform::memory_git()?
        .parent()?
        .parent()?
        .join("libexec/git-core/git-credential-osxkeychain");
    let meta = helper.symlink_metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != 0
        || meta.mode() & 0o022 != 0
        || helper.canonicalize().ok()? != helper
    {
        return None;
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut child = Command::new(helper)
            .arg("get")
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        child
            .stdin
            .take()?
            .write_all(format!("protocol=https\nhost={host}\n\n").as_bytes())
            .await
            .ok()?;
        let mut response = String::new();
        child
            .stdout
            .take()?
            .take(8193)
            .read_to_string(&mut response)
            .await
            .ok()?;
        if response.len() > 8192 || !child.wait().await.ok()?.success() {
            return None;
        }
        let user = response.lines().find_map(|s| s.strip_prefix("username="))?;
        let pass = response.lines().find_map(|s| s.strip_prefix("password="))?;
        (!pass.is_empty()).then(|| (user.to_owned(), pass.to_owned()))
    })
    .await
    .ok()
    .flatten()
}
#[cfg(test)]
async fn credential(_: &str) -> Option<(String, String)> {
    None
}

pub(super) struct Relay {
    pub local_url: String,
    listener: TcpListener,
    prefix: String,
    service: &'static str,
    endpoint: String,
    credentials: Option<(String, String)>,
}

impl Relay {
    pub async fn new(request: &RemoteRequest) -> Result<Self, ToolError> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|_| failed("git_remote_loopback_unavailable"))?;
        let addr = listener.local_addr().map_err(|_| invalid())?;
        let prefix = format!("/{}", uuid::Uuid::new_v4().simple());
        Ok(Self {
            local_url: format!("http://{addr}{prefix}"),
            listener,
            prefix,
            service: if request.write {
                "git-receive-pack"
            } else {
                "git-upload-pack"
            },
            endpoint: request.endpoint.clone(),
            credentials: credential(&request.endpoint).await,
        })
    }
    async fn forward(
        &self,
        req: Request<hyper::body::Incoming>,
        step: &std::sync::atomic::AtomicUsize,
        ws: &WorkspaceShell,
    ) -> Result<Response<Body>, ()> {
        use std::sync::atomic::Ordering;
        let path = req
            .uri()
            .path_and_query()
            .and_then(|v| v.as_str().strip_prefix(&self.prefix))
            .ok_or(())?;
        let discovery = path == format!("/info/refs?service={}", self.service)
            && req.method() == hyper::Method::GET;
        let rpc = path == format!("/{}", self.service) && req.method() == hyper::Method::POST;
        if (!rpc && !discovery) || !(ws.authorized)() {
            return Err(());
        }
        // Git 在大包切换到流式 POST 前用单个 flush-pkt 探测认证。认证由宿主
        // 在上游完成，本地只应答这个空包，保留唯一一次上传实际 pack 的机会。
        if rpc
            && self.service == "git-receive-pack"
            && step.load(Ordering::SeqCst) == 1
            && req
                .headers()
                .get("content-length")
                .is_some_and(|v| v == "4")
        {
            let body = axum::body::to_bytes(Body::new(req.into_body()), 4)
                .await
                .map_err(|_| ())?;
            if body.as_ref() != b"0000" {
                return Err(());
            }
            return Response::builder()
                .header("content-type", "application/x-git-receive-pack-result")
                .body(Body::empty())
                .map_err(|_| ());
        }
        let expected = usize::from(rpc);
        step.compare_exchange(expected, expected + 1, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| ())?;
        let target = format!("{}{path}", self.endpoint);
        let http = client().map_err(|_| ())?;
        let mut request = if discovery {
            http.get(target)
        } else {
            let mut post = http.post(target).header(
                "content-type",
                format!("application/x-{}-request", self.service),
            );
            if let Some(encoding) = req.headers().get("content-encoding") {
                if encoding != "gzip" {
                    return Err(());
                }
                post = post.header("content-encoding", "gzip");
            }
            post.body(reqwest::Body::wrap_stream(
                Body::new(req.into_body()).into_data_stream(),
            ))
        };
        if let Some((user, pass)) = &self.credentials {
            request = request.basic_auth(user, Some(pass));
        }
        if !(ws.authorized)() {
            return Err(());
        }
        let result = request.send().await.map_err(|_| ())?;
        let expected_type = format!(
            "application/x-{}-{}",
            self.service,
            if discovery { "advertisement" } else { "result" }
        );
        if !result.status().is_success()
            || result
                .headers()
                .get("content-type")
                .is_none_or(|v| v != expected_type.as_str())
        {
            return Err(());
        }
        Response::builder()
            .header("content-type", expected_type)
            .body(Body::from_stream(result.bytes_stream()))
            .map_err(|_| ())
    }
    pub async fn serve(&self, ws: &WorkspaceShell) -> ToolError {
        let step = std::sync::atomic::AtomicUsize::new(0);
        // 生命周期与该条命令相同，不派生脱离作用域的服务任务。
        while let Ok((stream, _)) = self.listener.accept().await {
            let service = hyper::service::service_fn(|req| async {
                let response = self.forward(req, &step, ws).await.unwrap_or_else(|_| {
                    let mut res = Response::new(Body::empty());
                    *res.status_mut() = StatusCode::BAD_GATEWAY;
                    res
                });
                Ok::<_, std::convert::Infallible>(response)
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .await;
        }
        // 监听错误时关闭转发，仍等待 Git 子进程被监督器回收。
        std::future::pending().await
    }
}

impl Context<'_> {
    pub(super) async fn github(
        &mut self,
        input: &Input,
        request: &RemoteRequest,
    ) -> Result<String, ToolError> {
        use Operation::*;
        let creds = credential("https://github.com").await;
        if self.prepare(input).await? != *request {
            return Err(failed("git_remote_target_changed_no_request_sent"));
        }
        if matches!(request.operation, ReadPr { .. }) {
            self.tool.reviewed.lock().take();
        }
        self.check()?;
        let http = client()?;
        let base = &request.endpoint;
        #[cfg(test)]
        let base = &self
            .tool
            .api_origin
            .as_ref()
            .map(|s| base.replace("https://api.github.com", s))
            .unwrap_or_else(|| base.clone());
        let mut call = match &request.operation {
            ListIssues {} => http.get(format!("{base}/issues")),
            ReadIssue { number } => http.get(format!("{base}/issues/{number}")),
            ListPrs {} => http.get(format!("{base}/pulls")),
            ReadPr { number } => http.get(format!("{base}/pulls/{number}")),
            CreatePr {
                head,
                base: target,
                title,
                body,
            } => http
                .post(format!("{base}/pulls"))
                .json(&json!({"head":head,"base":target,"title":title,"body":body})),
            MergePr { number, sha } => http
                .put(format!("{base}/pulls/{number}/merge"))
                .json(&json!({"sha":sha})),
            _ => return Err(invalid()),
        };
        if let Some((_, token)) = creds {
            call = call.bearer_auth(token);
        }
        let incomplete = || {
            if request.write {
                failed("github_write_unconfirmed_check_before_retry")
            } else {
                failed("github_read_incomplete")
            }
        };
        let operation = async {
            let mut response = call
                .header("accept", "application/vnd.github+json")
                .send()
                .await
                .map_err(|_| incomplete())?;
            if !response.status().is_success() {
                if response.status().is_server_error() {
                    return Err(incomplete());
                }
                return Err(failed(&format!(
                    "github_request_rejected_http_{}",
                    response.status().as_u16()
                )));
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| incomplete())? {
                if body.len() + chunk.len() > 4 * 1024 * 1024 {
                    return Err(incomplete());
                }
                body.extend_from_slice(&chunk);
            }
            let data: Value = serde_json::from_slice(&body).map_err(|_| incomplete())?;
            if matches!(request.operation, MergePr { .. }) && data["merged"] != true {
                return Err(incomplete());
            }
            if let ReadPr { number } = &request.operation {
                if let Some(head) = data["head"]["sha"].as_str().filter(|sha| oid(sha)) {
                    if data["number"] == *number {
                        *self.tool.reviewed.lock() =
                            Some((request.endpoint.clone(), *number, head.into()));
                    }
                }
            }
            let project = |item: &Value| json!({"number":item["number"],"title":item["title"],"state":item["state"],"url":item["html_url"],"head":item["head"]["sha"],"base":item["base"]["ref"]});
            let selected = if let Some(items) = data.as_array() {
                Value::Array(items.iter().take(30).map(project).collect())
            } else {
                let mut fields = project(&data);
                for key in ["body", "merged", "sha", "message"] {
                    fields[key] = data[key].clone();
                }
                fields
            };
            Ok(format!("GitHub response (untrusted content)\n{selected}"))
        };
        let ws = &self.tool.workspace;
        let revoked = async {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if !(ws.authorized)() {
                    return;
                }
            }
        };
        self.check()?;
        tokio::select! {
            biased;
            _=self.abort.changed()=>Err(incomplete()),
            _=self.reply.closed()=>Err(incomplete()),
            _=revoked=>Err(incomplete()),
            result=operation=>result,
        }
    }
}
