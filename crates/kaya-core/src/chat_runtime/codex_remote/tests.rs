use super::*;
use crate::net::proxy::{install, install_unavailable, ProxyProtocol};
use crate::net::proxy_test_support::{
    resolved, spawn_http_proxy, ProxyAuth, ProxyRuntimeTestGuard,
};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use wiremock::{matchers::*, Mock, MockServer, Request, Respond, ResponseTemplate};

#[derive(Default)]
struct Decisions {
    allow: AtomicBool,
    prompts: Mutex<Vec<RemoteRequest>>,
    mutate: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    wait: AtomicBool,
}
#[async_trait::async_trait]
impl RemoteApproval for Decisions {
    fn current(&self, _: &TurnIdentity) -> bool {
        true
    }
    async fn confirm(&self, request: &RemoteRequest) -> bool {
        self.prompts.lock().push(request.clone());
        if let Some(action) = self.mutate.lock().take() {
            action()
        }
        if self.wait.load(Ordering::SeqCst) {
            std::future::pending::<()>().await
        }
        self.allow.load(Ordering::SeqCst)
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let result = std::process::Command::new(platform::memory_git().unwrap())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=kaya@example.test",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().to_string()
}
fn fixture(dir: &Path, url: &str) -> (GitRemote, Arc<Decisions>) {
    let root = dir.canonicalize().unwrap();
    git(&root, &["init", "-b", "main"]);
    git(&root, &["remote", "add", "origin", url]);
    git(&root, &["commit", "--allow-empty", "-m", "fixture"]);
    let choices = Arc::new(Decisions::default());
    let identity = TurnIdentity {
        process_epoch: "epoch".into(),
        runtime_turn_id: "runtime".into(),
        conversation_id: "chat".into(),
        turn_id: Some("turn".into()),
        turn_origin: "desktop".into(),
        inline_optimize_attempt_id: None,
        chat_session_id: Some("session".into()),
        owner_view_id: Some("owner".into()),
    };
    (
        GitRemote::new(
            WorkspaceShell {
                cwd: root.clone(),
                root,
                authorized: Arc::new(|| true),
            },
            choices.clone(),
            identity,
        ),
        choices,
    )
}
async fn run(tool: &GitRemote, args: Value) -> Result<String, ToolError> {
    let (_tx, rx) = watch::channel(false);
    tool.execute(args, rx, Locale::En).await.map(|r| r.output)
}

#[test]
fn remote_targets_are_unambiguous_and_do_not_carry_credentials() {
    for value in [
        "git@github.com:team/project.git",
        "ssh://git@github.com/team/project.git",
        "https://github.com/team/project",
    ] {
        assert_eq!(
            endpoint(value, true).unwrap(),
            "https://api.github.com/repos/team/project"
        );
        assert_eq!(endpoint(value, false).unwrap(), value);
    }
    for value in [
        "file:///etc/passwd",
        "ext::other",
        "https://user:pw@github.com/t/p",
        "https://@github.com/t/p",
        "https://github.com/a/../t/p",
        "https://github.com/t/p?token=a",
        "https://github.com/t/p\nhttps://github.com/another",
        "git@-F:repo",
        "git@github.com:repo;cmd",
        "https://github.com/t/%2e%2e/p",
        "ssh://bob@github.com/p",
    ] {
        assert!(endpoint(value, false).is_err(), "{value}");
    }
    assert!(endpoint("https://example.test/team/project", true).is_err());
    assert!(
        serde_json::from_value::<Input>(json!({"action":"ls_remote","extra":"hidden"})).is_err()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rejection_cancellation_and_rebinding_never_reach_remote() {
    let _guard = ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (tool, choices) = fixture(dir.path(), &format!("{}/test.git", server.uri()));
    let push = json!({"action":"push","source":"HEAD","branch":"main"});
    assert!(matches!(
        run(&tool, push.clone()).await,
        Err(ToolError::Denied { .. })
    ));
    choices.allow.store(true, Ordering::SeqCst);
    let cwd = tool.workspace.cwd.clone();
    *choices.mutate.lock() = Some(Box::new(move || {
        git(
            &cwd,
            &["commit", "--allow-empty", "-m", "after confirmation"],
        );
    }));
    assert!(run(&tool, push.clone())
        .await
        .unwrap_err()
        .to_string()
        .contains("target_changed"));
    let cwd = tool.workspace.cwd.clone();
    let url = format!("{}/different.git", server.uri());
    *choices.mutate.lock() = Some(Box::new(move || {
        git(&cwd, &["remote", "set-url", "origin", &url]);
    }));
    assert!(run(&tool, push.clone())
        .await
        .unwrap_err()
        .to_string()
        .contains("target_changed"));
    choices.wait.store(true, Ordering::SeqCst);
    let (tx, rx) = watch::channel(false);
    let call = tokio::spawn(async move { tool.execute(push, rx, Locale::En).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while choices.prompts.lock().len() < 4 {
            tokio::time::sleep(Duration::from_millis(5)).await
        }
    })
    .await
    .unwrap();
    tx.send(true).unwrap();
    assert!(matches!(call.await.unwrap(), Err(ToolError::Aborted)));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn expired_request_never_connects() {
    let _guard = ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (tool, choices) = fixture(dir.path(), &format!("{}/repo.git", server.uri()));
    choices.wait.store(true, Ordering::SeqCst);
    let call = tokio::spawn(async move { run(&tool, json!({"action":"ls_remote"})).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while choices.prompts.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::pause();
    tokio::time::advance(CONFIRM_TIMEOUT + Duration::from_secs(1)).await;
    assert!(matches!(call.await.unwrap(), Err(ToolError::Denied { .. })));
    tokio::time::resume();
    assert!(server.received_requests().await.unwrap().is_empty());
}

struct Backend(PathBuf);
impl Respond for Backend {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = std::process::Command::new(platform::memory_git().unwrap())
            .arg("http-backend")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.0)
            .env("GIT_PROJECT_ROOT", &self.0)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REQUEST_METHOD", req.method.as_str())
            .env("PATH_INFO", req.url.path())
            .env("QUERY_STRING", req.url.query().unwrap_or(""))
            .env("CONTENT_LENGTH", req.body.len().to_string())
            .env(
                "CONTENT_TYPE",
                req.headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or(""),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&req.body).unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        let end = result
            .stdout
            .windows(4)
            .position(|s| s == b"\r\n\r\n")
            .unwrap();
        let headers = String::from_utf8_lossy(&result.stdout[..end]);
        let content = headers
            .lines()
            .find_map(|s| s.strip_prefix("Content-Type: "))
            .unwrap();
        ResponseTemplate::new(200).set_body_raw(result.stdout[end + 4..].to_vec(), content)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn real_git_uses_one_approval_per_transfer_and_never_runs_network_hooks() {
    let _guard = ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "--bare", "-b", "main", "test.git"]);
    let repo = root.path().join("test.git");
    git(&repo, &["config", "http.receivepack", "true"]);
    Mock::given(any())
        .respond_with(Backend(root.path().to_owned()))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{}/test.git", server.uri());
    let (tool, choices) = fixture(dir.path(), &url);
    choices.allow.store(true, Ordering::SeqCst);
    let hook = dir.path().join(".git/hooks/pre-push");
    std::fs::write(&hook, "#!/bin/sh\ntouch hook-was-run\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(
        dir.path(),
        &["config", "credential.helper", "!touch helper-was-run"],
    );
    let sha = git(dir.path(), &["rev-parse", "HEAD"]);
    run(
        &tool,
        json!({"action":"push","source":"main","branch":"main"}),
    )
    .await
    .unwrap();
    assert_eq!(git(&repo, &["rev-parse", "main"]), sha);
    assert!(!dir.path().join("hook-was-run").exists());
    assert!(!dir.path().join("helper-was-run").exists());
    for _ in 0..2 {
        assert!(run(&tool, json!({"action":"ls_remote"}))
            .await
            .unwrap()
            .contains("refs/heads/main"));
    }
    run(&tool, json!({"action":"fetch","branch":"main"}))
        .await
        .unwrap();
    assert_eq!(git(dir.path(), &["rev-parse", "origin/main"]), sha);
    run(
        &tool,
        json!({"action":"clone","url":url,"destination":"copy","branch":"main"}),
    )
    .await
    .unwrap();
    let copy = dir.path().join("copy");
    assert_eq!(git(&copy, &["remote", "get-url", "origin"]), url);
    git(dir.path(), &["commit", "--allow-empty", "-m", "second"]);
    let second = git(dir.path(), &["rev-parse", "HEAD"]);
    run(
        &tool,
        json!({"action":"push","source":"HEAD","branch":"main","force_with_lease":"tracking"}),
    )
    .await
    .unwrap();
    run(
        &tool,
        json!({"action":"pull","directory":"copy","branch":"main"}),
    )
    .await
    .unwrap();
    assert_eq!(git(&copy, &["rev-parse", "HEAD"]), second);
    git(dir.path(), &["tag", "v1"]);
    run(&tool, json!({"action":"push_tag","tag":"v1"}))
        .await
        .unwrap();
    assert_eq!(git(&repo, &["rev-parse", "v1"]), second);
    run(&tool, json!({"action":"delete_tag","tag":"v1"}))
        .await
        .unwrap();
    assert!(git(&repo, &["tag", "--list"]).is_empty());
    let prompts = choices.prompts.lock();
    assert_eq!(prompts.len(), 9);
    assert_eq!(prompts[0].source_oid.as_ref(), Some(&sha));
    assert_eq!(prompts[5].tracking_oid.as_ref(), Some(&sha));
    assert_eq!(prompts[5].source_oid.as_ref(), Some(&second));
}

#[tokio::test(flavor = "current_thread")]
async fn github_approval_matches_fixed_destination_and_honors_proxy_and_no_redirects() {
    let _guard = ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (mut tool, choices) = fixture(dir.path(), "git@github.com:team/project.git");
    let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
    install(resolved(ProxyProtocol::Http, proxy.addr.port()));
    tool.api_origin = Some(server.uri().replace("127.0.0.1", "target.test"));
    Mock::given(method("GET"))
        .and(path("/repos/team/project/issues/4"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"number":4,"title":"issue fixture"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/team/project/pulls"))
        .respond_with(
            ResponseTemplate::new(201).set_body_json(json!({"number":5,"title":"PR fixture"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/team/project/pulls/5"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("{}/redirect", server.uri())),
        )
        .mount(&server)
        .await;
    let reviewed = "ab".repeat(20);
    Mock::given(method("GET"))
        .and(path("/repos/team/project/pulls/6"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"number":6,"title":"Reviewed","head":{"sha":reviewed}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/repos/team/project/pulls/6/merge"))
        .and(body_json(json!({"sha":reviewed})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"merged":true})))
        .mount(&server)
        .await;
    let read = json!({"action":"read_issue","number":4});
    assert!(matches!(
        run(&tool, read.clone()).await,
        Err(ToolError::Denied { .. })
    ));
    proxy.assert_no_request();
    choices.allow.store(true, Ordering::SeqCst);
    assert!(run(&tool, read.clone())
        .await
        .unwrap()
        .contains("issue fixture"));
    assert!(proxy.request().contains("/repos/team/project/issues/4"));
    let create = json!({"action":"create_pr","title":"Review","body":"Example","head":"feature","base":"main"});
    assert!(run(&tool, create).await.unwrap().contains("PR fixture"));
    assert!(proxy.request().contains("/repos/team/project/pulls"));
    assert!(run(&tool, json!({"action":"read_pr","number":5}))
        .await
        .is_err());
    let merge = json!({"action":"merge_pr","number":6,"sha":"reviewed"});
    assert!(run(&tool, merge.clone()).await.is_err());
    run(&tool, json!({"action":"read_pr","number":6}))
        .await
        .unwrap();
    assert!(run(
        &tool,
        json!({"action":"merge_pr","number":7,"sha":"reviewed"})
    )
    .await
    .is_err());
    assert!(run(&tool, merge).await.unwrap().contains("true"));
    assert!(
        matches!(&choices.prompts.lock().last().unwrap().operation, Operation::MergePr{sha,..} if sha==&reviewed)
    );
    install_unavailable("offline".into());
    assert!(run(&tool, read).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 5);
    assert_eq!(choices.prompts.lock().len(), 7);
}

#[tokio::test(flavor = "current_thread")]
async fn pull_rejects_a_checkout_change_even_when_both_branches_point_to_the_same_commit() {
    let _guard = ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (tool, choices) = fixture(dir.path(), &format!("{}/test.git", server.uri()));
    choices.allow.store(true, Ordering::SeqCst);
    let cwd = tool.workspace.cwd.clone();
    *choices.mutate.lock() = Some(Box::new(move || {
        git(&cwd, &["switch", "-c", "other"]);
    }));
    let result = run(&tool, json!({"action":"pull","branch":"main"})).await;
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "{result:?}"
    );
    assert!(result.unwrap_err().to_string().contains("target_changed"));
}

#[tokio::test(flavor = "current_thread")]
async fn push_larger_than_git_post_buffer_sends_one_pack_after_one_approval() {
    use std::io::Read;
    let _guard = ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "--bare", "-b", "main", "test.git"]);
    let repo = root.path().join("test.git");
    git(&repo, &["config", "http.receivepack", "true"]);
    Mock::given(any())
        .respond_with(Backend(root.path().to_owned()))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let (tool, choices) = fixture(dir.path(), &format!("{}/test.git", server.uri()));
    choices.allow.store(true, Ordering::SeqCst);
    let mut binary = vec![0; 2 * 1024 * 1024];
    std::fs::File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut binary)
        .unwrap();
    std::fs::write(dir.path().join("file.bin"), binary).unwrap();
    git(dir.path(), &["add", "file.bin"]);
    git(dir.path(), &["commit", "-m", "large pack"]);
    let result = run(
        &tool,
        json!({"action":"push","source":"HEAD","branch":"main"}),
    )
    .await;
    let requests = server.received_requests().await.unwrap();
    let sizes: Vec<_> = requests.iter().map(|r| r.body.len()).collect();
    assert!(result.is_ok(), "{result:?}, {sizes:?}");
    assert_eq!(requests.len(), 2);
    assert!(sizes[1] > 1024 * 1024);
    assert_eq!(
        git(&repo, &["rev-parse", "main"]),
        git(dir.path(), &["rev-parse", "HEAD"])
    );
    assert_eq!(choices.prompts.lock().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn pull_can_fast_forward_an_unborn_branch_and_still_binds_its_name() {
    let _guard = ProxyRuntimeTestGuard::new();
    let server = MockServer::start().await;
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("test.git");
    git(root.path(), &["init", "-b", "main", "test.git"]);
    git(&repo, &["commit", "--allow-empty", "-m", "initial"]);
    Mock::given(any())
        .respond_with(Backend(root.path().to_owned()))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let (tool, choices) = fixture(dir.path(), &format!("{}/test.git", server.uri()));
    git(dir.path(), &["switch", "--orphan", "new"]);
    choices.allow.store(true, Ordering::SeqCst);
    let path = tool.workspace.cwd.clone();
    *choices.mutate.lock() = Some(Box::new(move || {
        git(&path, &["symbolic-ref", "HEAD", "refs/heads/another"]);
    }));
    let pull = json!({"action":"pull","branch":"main"});
    let changed = run(&tool, pull.clone()).await.unwrap_err();
    assert!(changed.to_string().contains("target_changed"), "{changed}");
    assert!(server.received_requests().await.unwrap().is_empty());
    run(&tool, pull).await.unwrap();
    assert_eq!(
        git(dir.path(), &["rev-parse", "HEAD"]),
        git(&repo, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        git(dir.path(), &["symbolic-ref", "HEAD"]),
        "refs/heads/another"
    );
    assert_eq!(choices.prompts.lock().len(), 2);
}
