//! 远端访问只有这个宿主工具入口。确认的对象是解析完成且不可变的一次操作。
//! 本地仓库只在离线 Seatbelt 内打开，联网 Git 只在宿主新建的临时裸仓库中运行。
use super::codex_launch::codex_launch_macos as platform;
use super::codex_workspace::{sandbox, Captured, Reply, WorkspaceShell};
use crate::llm::locale::Locale;
use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::llm::tool_registry::{DeniedStage, Tool, ToolError, ToolResult};
use crate::llm::turn_lifecycle::TurnIdentity;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::{oneshot, watch};

mod git;
mod http;
#[cfg(test)]
mod tests;

const CONFIRM_TIMEOUT: Duration = Duration::from_secs(90);
fn invalid() -> ToolError {
    ToolError::InvalidArgs("git_remote_invalid_operation_or_target".into())
}
fn failed(code: &str) -> ToolError {
    ToolError::Execution(code.into())
}
fn denied() -> ToolError {
    ToolError::Denied {
        stage: DeniedStage::Other,
        reason: "git_remote_not_approved_no_request_sent".into(),
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RemoteRequest {
    pub identity: TurnIdentity,
    pub directory: String,
    pub endpoint: String,
    pub write: bool,
    pub operation: Operation,
    /// 本机引用快照。tracking_oid 仅表示本地最后所知的远端状态。
    pub source_oid: Option<String>,
    pub tracking_oid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout: Option<Checkout>,
    #[serde(skip)]
    directory_identity: (u64, u64),
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Checkout {
    reference: String,
    oid: Option<String>,
}

#[async_trait::async_trait]
pub trait RemoteApproval: Send + Sync {
    async fn confirm(&self, request: &RemoteRequest) -> bool;
    fn current(&self, identity: &TurnIdentity) -> bool;
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    LsRemote {},
    Clone {
        url: String,
        branch: String,
        destination: String,
    },
    Fetch {
        branch: String,
    },
    Pull {
        branch: String,
    },
    Push {
        branch: String,
        source: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        force_with_lease: Option<String>,
    },
    PushTag {
        tag: String,
    },
    DeleteBranch {
        branch: String,
    },
    DeleteTag {
        tag: String,
    },
    ListIssues {},
    ReadIssue {
        number: u32,
    },
    ListPrs {},
    ReadPr {
        number: u32,
    },
    CreatePr {
        head: String,
        base: String,
        title: String,
        body: String,
    },
    MergePr {
        number: u32,
        sha: String,
    },
}

#[derive(Deserialize)]
struct Input {
    #[serde(default)]
    directory: String,
    #[serde(default = "origin")]
    remote: String,
    #[serde(flatten)]
    operation: Operation,
}
fn origin() -> String {
    "origin".into()
}
fn oid(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && !s.starts_with(['-', '.'])
        && !s.ends_with(['.', '/'])
        && !s.contains("..")
        && !s.ends_with(".lock")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}
fn reference(s: &str) -> bool {
    s.len() <= 512 && s.split('/').all(segment)
}
fn safe_text(s: &str) -> bool {
    s.len() <= 8192
        && s.chars().all(|c| {
            (!c.is_control() || c == '\n')
                && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        && scrub_text(s, ScrubLevel::Strict).text == s
}

impl Operation {
    fn valid(&self) -> bool {
        use Operation::*;
        match self {
            LsRemote {} | ListIssues {} | ListPrs {} => true,
            Clone {
                branch,
                destination,
                ..
            } => reference(branch) && segment(destination),
            Pull { branch } | Fetch { branch } | DeleteBranch { branch } => reference(branch),
            Push {
                branch,
                source,
                force_with_lease,
            } => {
                reference(branch)
                    && reference(source)
                    && force_with_lease
                        .as_deref()
                        .is_none_or(|sha| sha == "tracking" || oid(sha))
            }
            PushTag { tag } | DeleteTag { tag } => reference(tag),
            ReadIssue { number } | ReadPr { number } => *number > 0,
            MergePr { number, sha } => *number > 0 && (sha == "reviewed" || oid(sha)),
            CreatePr {
                head,
                base,
                title,
                body,
            } => {
                reference(head)
                    && reference(base)
                    && !title.trim().is_empty()
                    && title.len() <= 256
                    && safe_text(title)
                    && safe_text(body)
            }
        }
    }
    fn github(&self) -> bool {
        use Operation::*;
        matches!(
            self,
            ListIssues {}
                | ListPrs {}
                | ReadIssue { .. }
                | ReadPr { .. }
                | CreatePr { .. }
                | MergePr { .. }
        )
    }
    fn write(&self) -> bool {
        use Operation::*;
        matches!(
            self,
            Push { .. }
                | PushTag { .. }
                | DeleteBranch { .. }
                | DeleteTag { .. }
                | CreatePr { .. }
                | MergePr { .. }
        )
    }
    fn source(&self) -> Option<String> {
        match self {
            Self::Push { source, .. } if source == "HEAD" => Some("HEAD".into()),
            Self::Push { source, .. } => Some(format!("refs/heads/{source}")),
            Self::PushTag { tag } => Some(format!("refs/tags/{tag}")),
            _ => None,
        }
    }
}

// 仅接收可无歧义展示和转发的 URL。拒绝 userinfo、转义、查询、路径穿越及 remote helper。
fn endpoint(raw: &str, github: bool) -> Result<String, ToolError> {
    if raw.len() > 2048 || !raw.is_ascii() || raw.contains(['#', '?', '%', '\\']) {
        return Err(invalid());
    }
    let scp = raw.starts_with("git@");
    let normalized = if scp {
        let (host, path) = raw.split_once(':').ok_or_else(invalid)?;
        if path.starts_with('/') {
            return Err(invalid());
        }
        format!("ssh://{host}/{path}")
    } else {
        raw.to_owned()
    };
    let parsed = url::Url::parse(&normalized).map_err(|_| invalid())?;
    let host = parsed.host_str().ok_or_else(invalid)?;
    let ssh = parsed.scheme() == "ssh" && parsed.username() == "git";
    let https = parsed.scheme() == "https" && parsed.username().is_empty();
    // 回归只允许进程内的环回测试服务使用明文 HTTP。
    let fixture = cfg!(test)
        && parsed.scheme() == "http"
        && host == "127.0.0.1"
        && parsed.username().is_empty();
    if !(ssh || https || fixture)
        || parsed.password().is_some()
        || !host.split('.').all(segment)
        || parsed.as_str() != normalized
        || (!ssh
            && normalized
                .split('/')
                .nth(2)
                .is_some_and(|a| a.contains('@')))
    {
        return Err(invalid());
    }
    let repo = parsed.path().strip_prefix('/').ok_or_else(invalid)?;
    if !reference(repo) {
        return Err(invalid());
    }
    if github {
        let name = repo.strip_suffix(".git").unwrap_or(repo);
        if host != "github.com"
            || parsed.port().is_some()
            || name.split('/').count() != 2
            || !reference(name)
        {
            return Err(invalid());
        }
        return Ok(format!("https://api.github.com/repos/{name}"));
    }
    Ok(raw.into())
}

#[derive(Clone)]
pub(super) struct GitRemote {
    workspace: WorkspaceShell,
    approval: Arc<dyn RemoteApproval>,
    identity: TurnIdentity,
    // 仅保留本回合最后一次读取的 PR 头。模型无需获得被严格脱敏的完整 SHA。
    reviewed: Arc<parking_lot::Mutex<Option<(String, u32, String)>>>,
    #[cfg(test)]
    api_origin: Option<String>,
}
impl GitRemote {
    pub(super) fn new(
        workspace: WorkspaceShell,
        approval: Arc<dyn RemoteApproval>,
        identity: TurnIdentity,
    ) -> Self {
        let previous = workspace.authorized.clone();
        let holder = approval.clone();
        let turn = identity.clone();
        let workspace = WorkspaceShell {
            authorized: Arc::new(move || previous() && holder.current(&turn)),
            ..workspace
        };
        Self {
            workspace,
            approval,
            identity,
            reviewed: Default::default(),
            #[cfg(test)]
            api_origin: None,
        }
    }
    async fn run(
        &self,
        args: Value,
        mut abort: watch::Receiver<bool>,
        reply: &mut Reply,
    ) -> Result<ToolResult, ToolError> {
        let input: Input = serde_json::from_value(args).map_err(|_| invalid())?;
        if !input.operation.valid()
            || !segment(&input.remote)
            || self.identity.turn_origin != "desktop"
            || self.identity.inline_optimize_attempt_id.is_some()
            || [
                &self.identity.turn_id,
                &self.identity.owner_view_id,
                &self.identity.chat_session_id,
            ]
            .iter()
            .any(|id| id.as_deref().is_none_or(str::is_empty))
        {
            return Err(invalid());
        }
        let mut ctx = Context {
            tool: self,
            abort: abort.clone(),
            reply,
        };
        ctx.check()?;
        let request = ctx.prepare(&input).await?;
        let authorized = async {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if !(self.workspace.authorized)() {
                    return;
                }
            }
        };
        let deadline = tokio::time::Instant::now() + CONFIRM_TIMEOUT;
        let confirmation = tokio::select! {
            biased;
            _=ctx.reply.closed()=>return Err(ToolError::Aborted),
            _=abort.changed()=>return Err(ToolError::Aborted),
            _=authorized=>return Err(ToolError::Aborted),
            _=tokio::time::sleep_until(deadline)=>false,
            choice=self.approval.confirm(&request)=>choice,
        };
        if !confirmation {
            return Err(denied());
        }
        ctx.check()?;
        if request != ctx.prepare(&input).await? || tokio::time::Instant::now() >= deadline {
            return Err(failed("git_remote_target_changed_no_request_sent"));
        }
        ctx.check()?;
        let result = if request.operation.github() {
            ctx.github(&input, &request).await?
        } else {
            ctx.transfer(&input, &request).await?
        };
        let clean = scrub_text(&result, ScrubLevel::Strict);
        Ok(ToolResult {
            output: clean.text,
            metadata: Some(json!({"redactions":clean.redactions})),
        })
    }
}

struct Context<'a> {
    tool: &'a GitRemote,
    abort: watch::Receiver<bool>,
    reply: &'a mut Reply,
}
impl Context<'_> {
    async fn checkout(&mut self, path: &Path) -> Result<Checkout, ToolError> {
        let head = self
            .local(path, &["symbolic-ref", "--quiet", "HEAD"], None, None)
            .await?;
        let reference = if head.status.success() && !head.truncated {
            let name = std::str::from_utf8(&head.out)
                .map_err(|_| invalid())?
                .strip_suffix('\n')
                .ok_or_else(invalid)?;
            if !name.strip_prefix("refs/heads/").is_some_and(reference) {
                return Err(invalid());
            }
            name.to_owned()
        } else if head.status.code() == Some(1) && head.err.is_empty() {
            "HEAD".to_owned()
        } else {
            return Err(invalid());
        };
        let tip = self
            .local(
                path,
                &["rev-parse", "--verify", "--quiet", "HEAD"],
                None,
                None,
            )
            .await?;
        let oid = if tip.status.success() && !tip.truncated {
            let hash = std::str::from_utf8(&tip.out)
                .map_err(|_| invalid())?
                .trim_end();
            if !oid(hash) {
                return Err(invalid());
            }
            Some(hash.to_owned())
        } else if reference != "HEAD"
            && tip.status.code() == Some(1)
            && tip.out.is_empty()
            && tip.err.is_empty()
        {
            // 首次拉取可建立分支。只接受明确的符号引用且引用确实不存在。
            let check = self
                .local(
                    path,
                    &["show-ref", "--verify", "--quiet", &reference],
                    None,
                    None,
                )
                .await?;
            if check.status.code() != Some(1) || !check.err.is_empty() {
                return Err(invalid());
            }
            None
        } else {
            return Err(invalid());
        };
        Ok(Checkout { reference, oid })
    }

    fn check(&self) -> Result<(), ToolError> {
        if *self.abort.borrow()
            || self.abort.has_changed().is_err()
            || self.reply.is_closed()
            || !(self.tool.workspace.authorized)()
        {
            return Err(ToolError::Aborted);
        }
        Ok(())
    }
    async fn prepare(&mut self, input: &Input) -> Result<RemoteRequest, ToolError> {
        let workspace = &self.tool.workspace;
        sandbox(workspace)?;
        let dir = workspace.cwd.join(&input.directory);
        let path = dir.canonicalize().map_err(|_| invalid())?;
        if !path.is_dir()
            || !(path.starts_with(&workspace.cwd) || path.starts_with(&workspace.root))
            || path != dir
            || super::codex_launch::validate_safe_path(&path).is_err()
        {
            return Err(invalid());
        }
        let meta = path.metadata().map_err(|_| invalid())?;
        let op = &input.operation;
        let endpoint = if let Operation::Clone {
            url, destination, ..
        } = op
        {
            if path.join(destination).symlink_metadata().is_ok() {
                return Err(invalid());
            }
            endpoint(url, false)?
        } else {
            let mut args = vec!["remote", "get-url", "--all"];
            if op.write() && !op.github() {
                args.push("--push")
            }
            args.push(&input.remote);
            let raw = self.read_git(&path, &args).await?;
            endpoint(&raw, op.github())?
        };
        let source_oid = if let Some(reference) = op.source() {
            let sha = self
                .read_git(&path, &["rev-parse", "--verify", &reference])
                .await?;
            if !oid(&sha) {
                return Err(invalid());
            }
            Some(sha)
        } else {
            None
        };
        let tracking_oid =
            if let Operation::Push { branch, .. } | Operation::DeleteBranch { branch } = op {
                let tracking = format!("refs/remotes/{}/{branch}", input.remote);
                let data = self
                    .local(
                        &path,
                        &["rev-parse", "--verify", "--quiet", &tracking],
                        None,
                        None,
                    )
                    .await?;
                let value = String::from_utf8_lossy(&data.out).trim_end().to_string();
                (data.status.success() && oid(&value)).then_some(value)
            } else {
                None
            };
        let mut operation = op.clone();
        match &mut operation {
            Operation::MergePr { number, sha } if sha == "reviewed" => {
                let reviewed = self.tool.reviewed.lock();
                let (repo, pr, head) = reviewed.as_ref().ok_or_else(invalid)?;
                if repo != &endpoint || pr != number {
                    return Err(invalid());
                }
                *sha = head.clone();
            }
            Operation::Push {
                force_with_lease: Some(sha),
                ..
            } if sha == "tracking" => {
                *sha = tracking_oid.clone().ok_or_else(invalid)?;
            }
            _ => {}
        }
        Ok(RemoteRequest {
            checkout: if matches!(op, Operation::Pull { .. }) {
                Some(self.checkout(&path).await?)
            } else {
                None
            },
            identity: self.tool.identity.clone(),
            directory: path.to_str().ok_or_else(invalid)?.into(),
            endpoint,
            write: op.write(),
            operation,
            source_oid,
            tracking_oid,
            directory_identity: (meta.dev(), meta.ino()),
        })
    }
}

#[async_trait::async_trait]
impl Tool for GitRemote {
    fn name(&self) -> &str {
        "git_remote"
    }
    fn description(&self, _: Locale) -> Cow<'_, str> {
        "One Git/GitHub remote operation after explicit human confirmation. Use a repository directory (default cwd) and remote name (default origin). clone requires url, branch, destination (new child name). fetch/pull (fast-forward only) require branch. push requires source (local branch or HEAD), branch (destination), optional force_with_lease (expected remote SHA or 'tracking' for the local remote-tracking tip). push_tag/delete_tag require tag. delete_branch requires branch. read_issue/read_pr require number. create_pr requires head, base, title, body. merge_pr requires number and sha ('reviewed' uses the head from the last read_pr in this turn, otherwise supply full SHA). No credentials. Stop if denied or uncertain.".into()
    }
    fn parameters_schema(&self, _: Locale) -> Value {
        let mut properties = json!({"action":{"type":"string","enum":["ls_remote","clone","fetch","pull","push","push_tag","delete_branch","delete_tag","list_issues","read_issue","list_prs","read_pr","create_pr","merge_pr"]},"number":{"type":"integer","minimum":1}});
        for key in [
            "directory",
            "remote",
            "url",
            "destination",
            "branch",
            "source",
            "force_with_lease",
            "tag",
            "head",
            "base",
            "title",
            "body",
            "sha",
        ] {
            properties[key] = json!({"type":"string"});
        }
        json!({"type":"object","properties":properties,"required":["action"],"additionalProperties":false})
    }
    async fn execute(
        &self,
        args: Value,
        abort: watch::Receiver<bool>,
        _: Locale,
    ) -> Result<ToolResult, ToolError> {
        let owned = self.clone();
        let (mut tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let result = owned.run(args, abort, &mut tx).await;
            let _ = tx.send(result);
        });
        rx.await
            .map_err(|_| failed("git_remote_interrupted_verify_result_before_retry"))?
    }
}
