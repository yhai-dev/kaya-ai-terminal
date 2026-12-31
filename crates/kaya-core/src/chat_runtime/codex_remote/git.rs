//! 本地阶段与联网阶段不共享 Git 配置、工作树、钩子或凭据。
use super::*;
use crate::net::proxy::{current_resolved_for_scope, host_bypasses_proxy, ProxyScope};

fn apple_git() -> Result<&'static Path, ToolError> {
    platform::memory_git().ok_or_else(|| failed("git_remote_apple_git_missing"))
}
fn clean_git(cmd: &mut Command, dir: &Path, home: &Path) -> Result<(), ToolError> {
    let bin = apple_git()?.parent().ok_or_else(invalid)?;
    cmd.env_clear()
        .current_dir(dir)
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("LC_ALL", "C")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "fetch.recurseSubmodules=false",
            "-c",
            "submodule.recurse=false",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "gc.auto=0",
        ]);
    Ok(())
}

impl Context<'_> {
    pub(super) async fn local(
        &mut self,
        dir: &Path,
        args: &[&str],
        stage: Option<&Path>,
        bundle: Option<tokio::fs::File>,
    ) -> Result<Captured, ToolError> {
        let ws = &self.tool.workspace;
        let mut profile = sandbox(ws)?;
        if let Some(stage) = stage {
            // 仅在导入阶段向离线命令附加只读临时对象库。
            super::super::codex_launch::validate_safe_path(stage).map_err(|_| invalid())?;
            profile.push_str(&format!("(allow file-read-metadata (literal \"/private/tmp\"))\n(allow file-read* (subpath \"{}\"))\n",stage.display()));
        }
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-p").arg(profile).arg("--").arg(apple_git()?);
        clean_git(&mut cmd, dir, &ws.root)?;
        cmd.env("GIT_ALLOW_PROTOCOL", "file").args(args);
        ws.supervise(cmd, self.abort.clone(), self.reply, bundle)
            .await
    }
    pub(super) async fn read_git(
        &mut self,
        dir: &Path,
        args: &[&str],
    ) -> Result<String, ToolError> {
        let data = self.local(dir, args, None, None).await?;
        if !data.status.success() || data.truncated {
            return Err(failed("git_remote_check_local_repository_and_ref"));
        }
        let text = std::str::from_utf8(&data.out).map_err(|_| invalid())?;
        let line = text.strip_suffix('\n').ok_or_else(invalid)?;
        if line.is_empty() || line.chars().any(char::is_control) {
            return Err(invalid());
        }
        Ok(line.to_string())
    }
    async fn staged(
        &mut self,
        dir: &Path,
        args: &[&str],
        ssh: bool,
    ) -> Result<Captured, ToolError> {
        let mut cmd = Command::new(apple_git()?);
        clean_git(&mut cmd, dir, dir)?;
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ALLOW_PROTOCOL", if ssh { "ssh" } else { "http" })
            .args([
                "-c",
                "http.followRedirects=false",
                "-c",
                "transfer.fsckObjects=true",
                "-c",
                "protocol.version=0",
                "-c",
                "push.followTags=false",
                "-c",
                "credential.helper=",
            ]);
        if ssh {
            cmd.env("GIT_SSH_COMMAND","/usr/bin/ssh -F /dev/null -o BatchMode=yes -o StrictHostKeyChecking=yes -o UpdateHostKeys=no -o ForwardAgent=no -o ClearAllForwardings=yes -o ProxyCommand=none -o ConnectTimeout=15")
                .env("GIT_SSH_VARIANT","ssh");
            if let Some(sock) = std::env::var_os("SSH_AUTH_SOCK") {
                cmd.env("SSH_AUTH_SOCK", sock);
            }
        }
        cmd.args(args);
        self.tool
            .workspace
            .supervise(cmd, self.abort.clone(), self.reply, None)
            .await
    }

    pub(super) async fn transfer(
        &mut self,
        input: &Input,
        request: &RemoteRequest,
    ) -> Result<String, ToolError> {
        use Operation::*;
        let temp = tempfile::Builder::new()
            .prefix(".kaya-git-")
            .tempdir_in("/private/tmp")
            .map_err(|_| failed("git_remote_temp_unavailable"))?;
        let stage = temp.path();
        let ws = &self.tool.workspace;
        if stage.starts_with(&ws.root) || stage.starts_with(&ws.cwd) {
            return Err(invalid());
        }
        let dir = Path::new(&request.directory);
        if !self
            .staged(stage, &["init", "--bare", "--template=", "--quiet"], false)
            .await?
            .status
            .success()
        {
            return Err(failed("git_remote_init_failed"));
        }
        if let Some(source) = request.operation.source() {
            // 预先打开文件。工作区进程只拿到 stdout 管道，无权写宿主临时目录。
            let bundle = tokio::fs::File::create_new(stage.join("source.bundle"))
                .await
                .map_err(|_| failed("git_remote_bundle_failed"))?;
            let captured = self
                .local(dir, &["bundle", "create", "-", &source], None, Some(bundle))
                .await?;
            if !captured.status.success()
                || captured.truncated
                || !self
                    .staged(stage, &["bundle", "unbundle", "source.bundle"], false)
                    .await?
                    .status
                    .success()
            {
                return Err(failed("git_remote_bundle_failed"));
            }
            let sha = request.source_oid.as_deref().ok_or_else(invalid)?;
            if !self
                .staged(stage, &["cat-file", "-e", sha], false)
                .await?
                .status
                .success()
            {
                return Err(failed("git_remote_source_changed_no_request_sent"));
            }
        }
        let ssh = request.endpoint.starts_with("git@") || request.endpoint.starts_with("ssh://");
        let relay = if ssh {
            let resolved = current_resolved_for_scope(ProxyScope::Remote)
                .map_err(|_| failed("git_remote_proxy_unavailable"))?;
            let host = if let Some(raw) = request.endpoint.strip_prefix("git@") {
                raw.split(':').next().ok_or_else(invalid)?.to_owned()
            } else {
                url::Url::parse(&request.endpoint)
                    .map_err(|_| invalid())?
                    .host_str()
                    .ok_or_else(invalid)?
                    .into()
            };
            if resolved.config().enabled && !host_bypasses_proxy(&host, resolved.config()) {
                return Err(failed("git_remote_ssh_needs_https_for_app_proxy"));
            }
            None
        } else {
            Some(http::Relay::new(request).await?)
        };
        let url = relay
            .as_ref()
            .map(|r| r.local_url.as_str())
            .unwrap_or(&request.endpoint);
        let mut spec = String::new();
        let mut lease = String::new();
        let mut args = match &request.operation {
            LsRemote {} => vec!["ls-remote", url],
            Clone { branch, .. } | Fetch { branch } | Pull { branch } => {
                spec = format!("refs/heads/{branch}:refs/heads/{branch}");
                vec![
                    "fetch",
                    "--quiet",
                    "--no-tags",
                    "--no-recurse-submodules",
                    url,
                ]
            }
            Push { branch, .. } | DeleteBranch { branch } => {
                if let Push {
                    force_with_lease: Some(expected),
                    ..
                } = &request.operation
                {
                    lease = format!("--force-with-lease=refs/heads/{branch}:{expected}");
                }
                spec = format!(
                    "{}:refs/heads/{branch}",
                    request.source_oid.as_deref().unwrap_or_default()
                );
                vec!["push", "--porcelain", "--no-verify"]
            }
            PushTag { tag } | DeleteTag { tag } => {
                spec = format!(
                    "{}:refs/tags/{tag}",
                    request.source_oid.as_deref().unwrap_or_default()
                );
                vec!["push", "--porcelain", "--no-verify"]
            }
            _ => return Err(invalid()),
        };
        if !lease.is_empty() {
            args.push(&lease);
        }
        if request.write {
            args.push(url);
        }
        if !spec.is_empty() {
            args.push(&spec);
        }
        // bundle 生成和用户鉴权可能耗时。再次确认磁盘上的映射，传输只使用已固定的 URL 和 OID。
        if self.prepare(input).await? != *request {
            return Err(failed("git_remote_target_changed_no_request_sent"));
        }
        self.check()?;
        let mut cancel = self.abort.clone();
        let transfer = self.staged(stage, &args, ssh);
        let result = if let Some(relay) = relay.as_ref() {
            // 中止先停止转发，再等待监督器回收子进程，禁止回收期间发出新请求。
            tokio::pin!(transfer);
            let result = tokio::select! {
                biased;
                _=cancel.changed()=>None,
                result=&mut transfer=>Some(result),
                _=relay.serve(ws)=>None,
            };
            match result {
                Some(done) => done,
                None => transfer.await,
            }
        } else {
            transfer.await
        };
        let incomplete = || {
            if request.write {
                failed("git_remote_write_unconfirmed_check_before_retry")
            } else {
                failed("git_remote_read_failed_check_access")
            }
        };
        let data = result.map_err(|_| incomplete())?;
        if !data.status.success() {
            return Err(incomplete());
        }
        if matches!(request.operation, LsRemote {}) {
            return Ok(format!(
                "{}\n{}{}",
                request.endpoint,
                String::from_utf8_lossy(&data.out),
                if data.truncated { "[truncated]" } else { "" }
            ));
        }
        if request.write {
            return Ok(format!(
                "Git push completed to {}\n{}",
                request.endpoint,
                String::from_utf8_lossy(&data.out).replace(url, &request.endpoint)
            ));
        }
        if self.prepare(input).await? != *request {
            return Err(failed("git_remote_read_complete_local_target_changed"));
        }
        let local = stage.to_str().ok_or_else(invalid)?;
        let import_failed = || failed("git_remote_read_complete_local_import_failed");
        match &request.operation {
            Clone {
                branch,
                destination,
                ..
            } => {
                let data = self
                    .local(
                        dir,
                        &[
                            "clone",
                            "--no-local",
                            "--template=",
                            "--single-branch",
                            "--branch",
                            branch,
                            local,
                            destination,
                        ],
                        Some(stage),
                        None,
                    )
                    .await?;
                if !data.status.success()
                    || !self
                        .local(
                            dir,
                            &[
                                "-C",
                                destination,
                                "remote",
                                "set-url",
                                "origin",
                                &request.endpoint,
                            ],
                            None,
                            None,
                        )
                        .await?
                        .status
                        .success()
                {
                    return Err(import_failed());
                }
                Ok(format!(
                    "Cloned {} {branch} into {destination}",
                    request.endpoint
                ))
            }
            Fetch { branch } | Pull { branch } => {
                let tracking = format!("refs/remotes/{}/{branch}", input.remote);
                let spec = format!("+refs/heads/{branch}:{tracking}");
                let data = self
                    .local(
                        dir,
                        &[
                            "fetch",
                            "--no-tags",
                            "--no-recurse-submodules",
                            local,
                            &spec,
                        ],
                        Some(stage),
                        None,
                    )
                    .await?;
                if !data.status.success() {
                    return Err(import_failed());
                }
                let hash = self
                    .read_git(dir, &["rev-parse", "--verify", &tracking])
                    .await?;
                if !oid(&hash) {
                    return Err(import_failed());
                }
                if matches!(request.operation, Pull { .. }) {
                    // 导入期间用户也可能切换分支。已取得的对象和跟踪引用可以保留。
                    if self.checkout(dir).await?
                        != *request.checkout.as_ref().ok_or_else(invalid)?
                    {
                        return Err(failed("git_remote_fetch_complete_local_target_changed"));
                    }
                    if !self
                        .local(dir, &["merge", "--ff-only", &hash], None, None)
                        .await?
                        .status
                        .success()
                    {
                        return Err(failed("git_remote_fetch_complete_fast_forward_failed"));
                    }
                    Ok(format!("Pulled {tracking} {hash} (fast-forward only)"))
                } else {
                    Ok(format!("Fetched {tracking} {hash}"))
                }
            }
            _ => Err(invalid()),
        }
    }
}
