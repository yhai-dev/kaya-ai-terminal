//! 项目维度的 Git 只读身份探测、URL 脱敏归一化与 worktree 枚举。
//! 复用 `repo_digest::run_git_with_timeout` 的安全隔离参数，单次超时 2s。

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::repo_digest::{
    run_git_with_timeout, run_git_with_timeout_and_limit, MAX_GIT_STDOUT_BYTES,
};

/// 单条 git 探测子命令超时（避免慢磁盘 / 损坏仓库拖慢 UI 或后台补推）。
pub const GIT_PROJECT_TIMEOUT: Duration = Duration::from_secs(2);
/// worktree 列表返回条数硬上限。
pub const GIT_WORKTREE_MAX_ENTRIES: usize = 64;
/// 多 remote 兜底遍历硬上限。
const MAX_FALLBACK_REMOTES: usize = 16;
/// repo_key 与 branch 长度上限（字节，按 UTF-8 字符边界截断）。
const MAX_REPO_KEY_BYTES: usize = 256;
const MAX_BRANCH_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedGitRepo {
    pub repo_key: String,
    pub repo_name: String,
    pub display_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GitDirIdentity {
    GitRepo {
        repo_key: String,
        repo_name: String,
        display_url: String,
        top_level: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    LocalGit {
        top_level: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        canonical_dir: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    Directory {
        canonical_dir: String,
    },
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitWorktreeEntry {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub is_main: bool,
}

fn truncate_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

fn is_valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.starts_with('[') && host.ends_with(']') {
        let inner = &host[1..host.len() - 1];
        return !inner.is_empty()
            && inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.');
    }
    if host.starts_with('.') || host.ends_with('.') || host.starts_with('-') || host.ends_with('-')
    {
        return false;
    }
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

fn is_windows_drive_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn strip_git_suffix(seg: &str) -> &str {
    let bytes = seg.as_bytes();
    if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".git") {
        // 末尾 4 字节已确认是纯 ASCII `.git`，因此 `bytes.len() - 4` 必然落在合法 UTF-8 边界。
        &seg[..seg.len() - 4]
    } else {
        seg
    }
}

fn is_valid_shorthand_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 严格单次 RFC 3986 percent-decode 为 UTF-8 字符串；非法 `%` 序列或非法 UTF-8 一律拒绝。
fn decode_percent_utf8_strict(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 规范化单个逻辑 UTF-8 路径段为无歧义 RFC 3986 编码：仅保留 unreserved ASCII
/// (`A-Za-z0-9-._~`)，其余字节（含非 ASCII UTF-8、`%`、空格与保留字符）统一按大写 `%XX` 编码。
/// 使 HTTPS/SSH URL 与 SCP 对同一非 ASCII 仓库、已有 percent 编码与字面 `%` 得到一致且幂等的 `repo_key`。
fn encode_canonical_path_segment(logical: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(logical.len());
    for &b in logical.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn validate_logical_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg
            .chars()
            .any(|c| matches!(c, '/' | '\\' | '?' | '#') || c.is_control())
}

/// 在 `Url::parse` 静默消解 `.` / `..` / `%2e%2e` 与反斜杠之前，先行检验标准 URL 原始路径段。
fn raw_url_path_is_safe(trimmed: &str, scheme_pos: usize) -> bool {
    let after_scheme = &trimmed[scheme_pos + 3..];
    let before_query = after_scheme.split(['?', '#']).next().unwrap_or("");
    if before_query.contains('\\') {
        return false;
    }
    let Some(path_start) = before_query.find('/') else {
        return false;
    };
    let raw_path = &before_query[path_start..];
    for seg in raw_path.split('/') {
        if seg.is_empty() {
            continue;
        }
        let Some(decoded) = decode_percent_utf8_strict(seg) else {
            return false;
        };
        if !validate_logical_segment(&decoded) {
            return false;
        }
    }
    true
}

fn parse_standard_url_segments(raw_path: &str) -> Option<Vec<String>> {
    let clean_path = raw_path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_matches('/');
    if clean_path.is_empty() {
        return None;
    }
    let mut segments = Vec::new();
    for seg in clean_path.split('/') {
        if seg.is_empty() {
            continue;
        }
        let decoded = decode_percent_utf8_strict(seg)?;
        if !validate_logical_segment(&decoded) {
            return None;
        }
        segments.push(decoded);
    }
    if segments.is_empty() {
        None
    } else {
        Some(segments)
    }
}

fn parse_scp_literal_segments(raw_path: &str) -> Option<Vec<String>> {
    let clean_path = raw_path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_matches('/');
    if clean_path.is_empty() {
        return None;
    }
    let mut segments = Vec::new();
    for seg in clean_path.split('/') {
        if seg.is_empty() {
            continue;
        }
        if !validate_logical_segment(seg) {
            return None;
        }
        segments.push(seg.to_string());
    }
    if segments.is_empty() {
        None
    } else {
        Some(segments)
    }
}

fn finalize_normalized_segments(
    host: &str,
    port: Option<u16>,
    mut segments: Vec<String>,
) -> Option<NormalizedGitRepo> {
    let host_lower = host.to_ascii_lowercase();
    if !is_valid_host(&host_lower) || segments.is_empty() {
        return None;
    }
    if let Some(last) = segments.last_mut() {
        let stripped = strip_git_suffix(last).to_string();
        if !validate_logical_segment(&stripped) {
            return None;
        }
        *last = stripped;
    }
    let is_github = host_lower == "github.com";
    if is_github && segments.len() < 2 {
        return None;
    }
    if is_github {
        for seg in &mut segments {
            *seg = seg.to_ascii_lowercase();
        }
    }
    let host_part = match port {
        Some(p) => format!("{host_lower}:{p}"),
        None => host_lower,
    };
    let repo_name = segments.last()?.clone();
    let encoded_segments: Vec<String> = segments
        .iter()
        .map(|seg| encode_canonical_path_segment(seg))
        .collect();
    let repo_key = format!("{host_part}/{}", encoded_segments.join("/"));
    if repo_key.len() > MAX_REPO_KEY_BYTES {
        return None;
    }
    let display_url = format!("https://{repo_key}");
    let logical_path = format!("{host_part}/{}", segments.join("/"));
    // Strict scrub 门禁：同时校验规范编码态与解码逻辑态，防止用 percent 编码绕过密钥检出。
    let scrubbed_key = scrub_text(&repo_key, ScrubLevel::Strict);
    let scrubbed_url = scrub_text(&display_url, ScrubLevel::Strict);
    let scrubbed_logical = scrub_text(&logical_path, ScrubLevel::Strict);
    if !scrubbed_key.redactions.is_empty()
        || !scrubbed_url.redactions.is_empty()
        || !scrubbed_logical.redactions.is_empty()
        || scrubbed_key.text != repo_key
        || scrubbed_url.text != display_url
        || scrubbed_logical.text != logical_path
    {
        return None;
    }
    Some(NormalizedGitRepo {
        repo_key,
        repo_name,
        display_url,
    })
}

fn contains_disallowed_double_colon(trimmed: &str) -> bool {
    if !trimmed.contains("::") {
        return false;
    }
    let Some(scheme_pos) = trimmed.find("://") else {
        return true;
    };
    let scheme = trimmed[..scheme_pos].to_ascii_lowercase();
    if !matches!(scheme.as_str(), "https" | "http" | "ssh" | "git") {
        return true;
    }
    let after_scheme = &trimmed[scheme_pos + 3..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let rest = &after_scheme[authority_end..];
    if rest.contains("::") {
        return true;
    }
    let host_port = match authority.rsplit_once('@') {
        Some((userinfo, host_port)) => {
            if userinfo.contains("::") {
                return true;
            }
            host_port
        }
        None => authority,
    };
    if !host_port.starts_with('[') {
        return true;
    }
    let Some(close_bracket) = host_port.find(']') else {
        return true;
    };
    let inside_bracket = &host_port[1..close_bracket];
    if inside_bracket.contains(['[', ']']) {
        return true;
    }
    let after_bracket = &host_port[close_bracket + 1..];
    after_bracket.contains("::")
}

/// 归一化并脱敏 Git 仓库 URL。
///
/// - 剥离 `userinfo@`、`?query`、`#fragment` 及默认端口（https:443 / http:80 / ssh:22 / git:9418）；
/// - `host` 转小写；`github.com` 路径亦转小写，其它自建 Git 保留路径大小写；
/// - 标准 URL 路径逐段严格 percent-decode 后与 SCP 逻辑 UTF-8 路径统一按 RFC 3986 规范重编码，
///   消除 HTTPS/SSH 与 SCP 在非 ASCII / 已有 percent 编码上的键分叉，并拒绝编码分隔符与点段穿越；
/// - 拒绝本地路径、`file://`、`ext::`、`fd::` 及经 Strict scrub 检出疑似密钥的输入；
/// - `allow_github_shorthand = true` 仅用于用户输入弹窗，额外接受 `owner/repo` 简写。
pub fn normalize_git_repo_url(
    raw: &str,
    allow_github_shorthand: bool,
) -> Option<NormalizedGitRepo> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    // 明确拒绝本地路径、相对路径与危险 transport 前缀（仅允许标准 URL 的方括号 IPv6 host 内含 `::`）。
    if trimmed.starts_with('/')
        || trimmed.starts_with('.')
        || trimmed.starts_with('~')
        || contains_disallowed_double_colon(trimmed)
    {
        return None;
    }

    // 1. 标准 URL 形态（https:// / http:// / ssh:// / git://）
    if let Some(scheme_pos) = trimmed.find("://") {
        let scheme = trimmed[..scheme_pos].to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "https" => 443u16,
            "http" => 80u16,
            "ssh" => 22u16,
            "git" => 9418u16,
            _ => return None,
        };
        if !raw_url_path_is_safe(trimmed, scheme_pos) {
            return None;
        }
        let parsed = Url::parse(trimmed).ok()?;
        let host = parsed.host_str()?;
        let port = parsed.port().filter(|p| *p != default_port);
        let segments = parse_standard_url_segments(parsed.path())?;
        return finalize_normalized_segments(host, port, segments);
    }

    // 2. Windows 盘符路径（如 C:\repo 或 C:/repo）直接拒绝
    if is_windows_drive_path(trimmed) {
        return None;
    }

    // 3. SCP 简写形态（如 git@github.com:org/repo.git 或 alice:secret@git.corp.local:team/repo.git）
    if trimmed.contains(':') {
        // 先剥离 `[user[:pass]@]host:path` 中的 userinfo：从右往左寻找 `@`，
        // 首个使右侧满足 `<clean-host>:<non-empty-path>` 的 `@` 即为 authority 分隔符。
        let mut parsed_scp: Option<(&str, &str)> = None;
        for (at_pos, _) in trimmed.match_indices('@').rev() {
            let after_at = &trimmed[at_pos + 1..];
            if let Some(colon) = after_at.find(':') {
                let host = &after_at[..colon];
                let path = &after_at[colon + 1..];
                if !host.is_empty()
                    && !path.is_empty()
                    && !host.contains('/')
                    && !host.contains('\\')
                    && !host.contains('@')
                    && !path.starts_with(':')
                {
                    parsed_scp = Some((host, path));
                    break;
                }
            }
        }
        if parsed_scp.is_none() {
            if let Some(colon) = trimmed.find(':') {
                let host = &trimmed[..colon];
                let path = &trimmed[colon + 1..];
                let host_lower = host.to_ascii_lowercase();
                let is_single_colon_scheme = matches!(
                    host_lower.as_str(),
                    "file"
                        | "http"
                        | "https"
                        | "ssh"
                        | "git"
                        | "ftp"
                        | "ftps"
                        | "ext"
                        | "fd"
                        | "data"
                        | "mailto"
                        | "javascript"
                );
                let first_path_seg = path.split(['/', '\\']).next().unwrap_or("");
                if !host.is_empty()
                    && !path.is_empty()
                    && !host.contains('/')
                    && !host.contains('\\')
                    && !host.contains('@')
                    && !path.starts_with(':')
                    && !path.starts_with('/')
                    && !is_single_colon_scheme
                    && !first_path_seg.contains('@')
                {
                    parsed_scp = Some((host, path));
                }
            }
        }
        if let Some((host, after)) = parsed_scp {
            let segments = parse_scp_literal_segments(after)?;
            return finalize_normalized_segments(host, None, segments);
        }
        return None;
    }

    // 4. 用户输入态 GitHub 简写（owner/repo）
    if allow_github_shorthand {
        let mut parts = trimmed.split('/');
        let owner = parts.next()?;
        let repo = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let repo_clean = strip_git_suffix(repo);
        if !is_valid_shorthand_segment(owner) || !is_valid_shorthand_segment(repo_clean) {
            return None;
        }
        return finalize_normalized_segments(
            "github.com",
            None,
            vec![owner.to_string(), repo_clean.to_string()],
        );
    }

    None
}

fn strip_windows_verbatim_prefix(path: String) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        let rest_bytes = rest.as_bytes();
        if rest_bytes.len() >= 4 && rest_bytes[..4].eq_ignore_ascii_case(br"UNC\") {
            return format!(r"\\{}", &rest[4..]);
        }
        if is_windows_drive_path(rest) {
            return rest.to_string();
        }
    }
    path
}

async fn canonicalize_existing_dir(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path_buf = PathBuf::from(trimmed);
    tokio::task::spawn_blocking(move || {
        let meta = std::fs::metadata(&path_buf).ok()?;
        if !meta.is_dir() {
            return None;
        }
        // 严格依赖系统 canonicalize 解析 .. 与符号链接；失败时保守返回 None，不退回原始未规范路径。
        let canonical = std::fs::canonicalize(&path_buf).ok()?;
        canonical
            .into_os_string()
            .into_string()
            .ok()
            .map(strip_windows_verbatim_prefix)
    })
    .await
    .ok()
    .flatten()
}

fn scrub_branch_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let scrubbed = scrub_text(trimmed, ScrubLevel::Strict).text;
    let truncated = truncate_char_boundary(scrubbed.trim(), MAX_BRANCH_BYTES);
    if truncated.is_empty() {
        None
    } else {
        Some(truncated.to_string())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RemoteProbeOutcome {
    /// 成功识别到规范化后的远程 Git 仓库。
    Found(NormalizedGitRepo),
    /// 已完整检查仓库全部 remote（含 0 个 remote），确认不存在可用远程仓库。
    ConfirmedNone,
    /// `git remote` / `git remote get-url` 启动失败、超时、stdout/stderr 超限、非零退出，
    /// 或 remote 数量超出上限未能完整检查 —— 必须保守向上报错（`Unavailable`）。
    Failed,
}

async fn probe_branch_with<F, Fut>(cwd: &str, run_git: &F) -> Option<String>
where
    F: Fn(String, Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Option<std::process::Output>>,
{
    if let Some(out) = run_git(
        cwd.to_string(),
        vec![
            "symbolic-ref".to_string(),
            "--short".to_string(),
            "HEAD".to_string(),
        ],
    )
    .await
    {
        if out.status.success() {
            let b = String::from_utf8_lossy(&out.stdout);
            if let Some(name) = scrub_branch_name(&b) {
                return Some(name);
            }
        }
    }
    let out = run_git(
        cwd.to_string(),
        vec![
            "rev-parse".to_string(),
            "--short".to_string(),
            "HEAD".to_string(),
        ],
    )
    .await?;
    if !out.status.success() {
        return None;
    }
    let hash = String::from_utf8_lossy(&out.stdout);
    let trimmed = hash.trim();
    if trimmed.is_empty() {
        Some("(detached)".to_string())
    } else {
        scrub_branch_name(&format!("(detached {trimmed})"))
    }
}

async fn probe_remote_with<F, Fut>(cwd: &str, run_git: &F) -> RemoteProbeOutcome
where
    F: Fn(String, Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Option<std::process::Output>>,
{
    let Some(list_out) = run_git(cwd.to_string(), vec!["remote".to_string()]).await else {
        return RemoteProbeOutcome::Failed;
    };
    if !list_out.status.success() {
        return RemoteProbeOutcome::Failed;
    }
    let mut remotes: Vec<String> = String::from_utf8_lossy(&list_out.stdout)
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    remotes.sort();
    remotes.dedup();
    if remotes.is_empty() {
        return RemoteProbeOutcome::ConfirmedNone;
    }
    // 优先检测 origin，其余按字典序；若列表被上限截断且未命中有效远程，保守判 Failed。
    if let Some(pos) = remotes.iter().position(|name| name == "origin") {
        let origin = remotes.remove(pos);
        remotes.insert(0, origin);
    }
    let truncated = remotes.len() > MAX_FALLBACK_REMOTES;
    for remote in remotes.into_iter().take(MAX_FALLBACK_REMOTES) {
        let Some(out) = run_git(
            cwd.to_string(),
            vec![
                "remote".to_string(),
                "get-url".to_string(),
                "--".to_string(),
                remote,
            ],
        )
        .await
        else {
            return RemoteProbeOutcome::Failed;
        };
        if !out.status.success() {
            return RemoteProbeOutcome::Failed;
        }
        let url = String::from_utf8_lossy(&out.stdout);
        if let Some(norm) = normalize_git_repo_url(&url, false) {
            return RemoteProbeOutcome::Found(norm);
        }
    }
    if truncated {
        RemoteProbeOutcome::Failed
    } else {
        RemoteProbeOutcome::ConfirmedNone
    }
}

async fn resolve_git_identity_with<F, Fut>(cwd: &str, run_git: F) -> GitDirIdentity
where
    F: Fn(String, Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Option<std::process::Output>>,
{
    let Some(canonical_dir) = canonicalize_existing_dir(cwd).await else {
        return GitDirIdentity::Unavailable;
    };
    let Some(top_out) = run_git(
        canonical_dir.clone(),
        vec!["rev-parse".to_string(), "--show-toplevel".to_string()],
    )
    .await
    else {
        return GitDirIdentity::Unavailable;
    };
    if !top_out.status.success() {
        // 仅当 git 明确报告该路径及其祖先均无 .git 时才确认为普通目录；
        // 配置损坏、dubious ownership、坏 .git 文件或位于 .git 内部一律保守返回 Unavailable。
        let stderr_lower = String::from_utf8_lossy(&top_out.stderr).to_ascii_lowercase();
        if stderr_lower.contains("not a git repository (or any") {
            return GitDirIdentity::Directory { canonical_dir };
        }
        return GitDirIdentity::Unavailable;
    }
    let raw_top = String::from_utf8_lossy(&top_out.stdout).trim().to_string();
    if raw_top.is_empty() {
        return GitDirIdentity::Unavailable;
    }
    let Some(top_level) = canonicalize_existing_dir(&raw_top).await else {
        return GitDirIdentity::Unavailable;
    };

    let (branch, remote) = tokio::join!(
        probe_branch_with(&top_level, &run_git),
        probe_remote_with(&top_level, &run_git),
    );
    match remote {
        RemoteProbeOutcome::Found(norm) => GitDirIdentity::GitRepo {
            repo_key: norm.repo_key,
            repo_name: norm.repo_name,
            display_url: norm.display_url,
            top_level,
            branch,
        },
        RemoteProbeOutcome::ConfirmedNone => GitDirIdentity::LocalGit {
            top_level,
            canonical_dir: Some(canonical_dir),
            branch,
        },
        RemoteProbeOutcome::Failed => GitDirIdentity::Unavailable,
    }
}

async fn resolve_git_identity_with_limits(
    cwd: &str,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> GitDirIdentity {
    resolve_git_identity_with(cwd, |dir, args| async move {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_git_with_timeout_and_limit(&dir, &arg_refs, timeout, max_stdout_bytes).await
    })
    .await
}

/// 严格只读探测目录的 Git 归属身份。
pub async fn resolve_git_identity(cwd: &str) -> GitDirIdentity {
    resolve_git_identity_with_limits(cwd, GIT_PROJECT_TIMEOUT, MAX_GIT_STDOUT_BYTES).await
}

/// 严格只读枚举指定目录所属 Git 仓库的全部非 bare worktree。
pub async fn list_git_worktrees(dir: &str) -> Vec<GitWorktreeEntry> {
    let Some(canonical_dir) = canonicalize_existing_dir(dir).await else {
        return Vec::new();
    };
    let Some(out) = run_git_with_timeout(
        &canonical_dir,
        &["worktree", "list", "--porcelain"],
        GIT_PROJECT_TIMEOUT,
    )
    .await
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_worktree_porcelain(&text)
}

fn parse_worktree_porcelain(text: &str) -> Vec<GitWorktreeEntry> {
    let mut entries = Vec::new();
    let mut block_index = 0usize;
    let mut path: Option<String> = None;
    let mut branch: Option<String> = None;
    let mut detached = false;
    let mut bare = false;

    let flush = |entries: &mut Vec<GitWorktreeEntry>,
                 block_index: &mut usize,
                 path: &mut Option<String>,
                 branch: &mut Option<String>,
                 detached: &mut bool,
                 bare: &mut bool| {
        if let Some(p) = path.take() {
            let is_main = *block_index == 0;
            *block_index += 1;
            if !*bare && entries.len() < GIT_WORKTREE_MAX_ENTRIES {
                let effective_branch = branch.take().or_else(|| {
                    if *detached {
                        Some("(detached)".to_string())
                    } else {
                        None
                    }
                });
                entries.push(GitWorktreeEntry {
                    path: p,
                    branch: effective_branch,
                    is_main,
                });
            }
        }
        *branch = None;
        *detached = false;
        *bare = false;
    };

    for line in text.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            flush(
                &mut entries,
                &mut block_index,
                &mut path,
                &mut branch,
                &mut detached,
                &mut bare,
            );
            continue;
        }
        if let Some(p) = trimmed.strip_prefix("worktree ") {
            if path.is_some() {
                flush(
                    &mut entries,
                    &mut block_index,
                    &mut path,
                    &mut branch,
                    &mut detached,
                    &mut bare,
                );
            }
            path = Some(p.to_string());
        } else if let Some(b) = trimmed.strip_prefix("branch refs/heads/") {
            branch = scrub_branch_name(b);
        } else if let Some(b) = trimmed.strip_prefix("branch ") {
            branch = scrub_branch_name(b);
        } else if trimmed == "detached" {
            detached = true;
        } else if trimmed == "bare" {
            bare = true;
        }
    }
    flush(
        &mut entries,
        &mut block_index,
        &mut path,
        &mut branch,
        &mut detached,
        &mut bare,
    );
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git must be available on dev/CI machines")
    }

    fn init_repo_at(path: &std::path::Path) {
        std::fs::create_dir_all(path).unwrap();
        assert!(git(path, &["init"]).status.success());
        assert!(git(path, &["config", "user.email", "t@t.dev"])
            .status
            .success());
        assert!(git(path, &["config", "user.name", "t"]).status.success());
        std::fs::write(path.join("README.md"), "hello").unwrap();
        assert!(git(path, &["add", "README.md"]).status.success());
        assert!(git(path, &["commit", "-m", "init"]).status.success());
    }

    #[test]
    fn normalize_url_https_ssh_scp_and_github_case() {
        let expected = NormalizedGitRepo {
            repo_key: "github.com/org/kaya".to_string(),
            repo_name: "kaya".to_string(),
            display_url: "https://github.com/org/kaya".to_string(),
        };
        for raw in [
            "https://GitHub.com/Org/Kaya.git",
            "https://github.com:443/org/kaya/",
            "http://github.com:80/ORG/KAYA.GIT",
            "git@github.com:Org/Kaya.git",
            "ssh://git@github.com:22/Org/Kaya.git",
            "git://github.com/Org/Kaya",
        ] {
            assert_eq!(
                normalize_git_repo_url(raw, false),
                Some(expected.clone()),
                "raw={raw}"
            );
        }

        let self_hosted =
            normalize_git_repo_url("ssh://git@Git.Corp.Local:2222/Team/SubGroup/App.git", false)
                .unwrap();
        assert_eq!(
            self_hosted,
            NormalizedGitRepo {
                repo_key: "git.corp.local:2222/Team/SubGroup/App".to_string(),
                repo_name: "App".to_string(),
                display_url: "https://git.corp.local:2222/Team/SubGroup/App".to_string(),
            }
        );
    }

    #[test]
    fn normalize_url_strips_userinfo_and_rejects_local_or_secret() {
        let with_token = normalize_git_repo_url(
            "https://alice:ghp_1234567890abcdef1234567890abcdef1234@github.com/Org/Repo.git?ref=main#top",
            false,
        )
        .unwrap();
        assert_eq!(with_token.repo_key, "github.com/org/repo");
        assert_eq!(with_token.display_url, "https://github.com/org/repo");
        assert!(!with_token.display_url.contains("ghp_"));
        assert!(!with_token.display_url.contains("alice"));

        // SCP 形态含 user:password@ 时必须完整剥离凭据，绝不泄入 repo_key/display_url
        let scp_with_pass =
            normalize_git_repo_url("alice:pass1234@git.corp.local:Team/Repo.git", false).unwrap();
        assert_eq!(scp_with_pass.repo_key, "git.corp.local/Team/Repo");
        assert_eq!(
            scp_with_pass.display_url,
            "https://git.corp.local/Team/Repo"
        );
        assert!(!scp_with_pass.display_url.contains("pass1234"));
        assert!(!scp_with_pass.display_url.contains("alice"));

        let scp_slash_pass =
            normalize_git_repo_url("alice:pa/ss@git.corp.local:Team/Repo.git", false).unwrap();
        assert_eq!(scp_slash_pass.repo_key, "git.corp.local/Team/Repo");

        // 单字母用户名 + 密码的 SCP 链接不得被误判为 Windows 盘符路径
        let scp_single_char_user =
            normalize_git_repo_url("a:pass1234@github.com:Org/Repo.git", false).unwrap();
        assert_eq!(scp_single_char_user.repo_key, "github.com/org/repo");

        for bad in [
            "",
            "   ",
            "/tmp/local/repo",
            "../sibling-repo",
            "C:\\Users\\alice\\repo",
            "https://github.com/org/.git",
            "file:///tmp/repo",
            "file:/tmp/repo",
            "file:local/repo",
            "ssh:github.com/org/repo",
            "alice:pass1234@badhost",
            "foo:/tmp/repo",
            "ext::sh -c evil",
            "fd::1",
            "ext::https://github.com/org/repo.git",
            "ftp://[::1]/org/repo.git",
            "https://[::1]/org/a::b",
            "https://[::1]/org/repo?q=a::b",
            "https://[::1]/org/repo#a::b",
            "https://user::pass@[::1]/org/repo.git",
            "https://[::1]::443/org/repo.git",
            "https://github.com/org/[::1]",
            "https://::1/org/repo.git",
            "git@github.com:org/a::b",
            "git@[::1]:org/repo.git",
            "https://github.com/org/AKIAIOSFODNN7EXAMPLE.git",
            "org/repo",
        ] {
            assert_eq!(
                normalize_git_repo_url(bad, false),
                None,
                "must reject raw={bad:?}"
            );
        }

        let ipv6_https = normalize_git_repo_url("https://[::1]/Org/Repo.git", false).unwrap();
        assert_eq!(ipv6_https.repo_key, "[::1]/Org/Repo");
        assert_eq!(ipv6_https.repo_name, "Repo");
        assert_eq!(ipv6_https.display_url, "https://[::1]/Org/Repo");

        let ipv6_ssh =
            normalize_git_repo_url("ssh://git@[2001:DB8::1]:2222/team/repo.git", false).unwrap();
        assert_eq!(ipv6_ssh.repo_key, "[2001:db8::1]:2222/team/repo");
        assert_eq!(ipv6_ssh.display_url, "https://[2001:db8::1]:2222/team/repo");

        let ipv6_git = normalize_git_repo_url("git://[fe80::1]:9418/org/repo.git", false).unwrap();
        assert_eq!(ipv6_git.repo_key, "[fe80::1]/org/repo");

        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Users\alice\repo".to_string()),
            r"C:\Users\alice\repo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\server\share\repo".to_string()),
            r"\\server\share\repo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix("/Users/alice/repo".to_string()),
            "/Users/alice/repo"
        );

        assert_eq!(
            normalize_git_repo_url("Org/Kaya", true),
            Some(NormalizedGitRepo {
                repo_key: "github.com/org/kaya".to_string(),
                repo_name: "kaya".to_string(),
                display_url: "https://github.com/org/kaya".to_string(),
            })
        );
        assert_eq!(normalize_git_repo_url("only-one-seg", true), None);
        assert_eq!(normalize_git_repo_url("../evil", true), None);
    }

    #[tokio::test]
    async fn resolve_identity_groups_main_and_sibling_worktree() {
        let base = tempfile::tempdir().unwrap();
        let main_dir = base.path().join("kaya");
        let sibling_dir = base.path().join("kaya-project-list");
        init_repo_at(&main_dir);
        assert!(git(
            &main_dir,
            &["remote", "add", "origin", "git@github.com:Yunhou/Kaya.git"]
        )
        .status
        .success());
        assert!(git(
            &main_dir,
            &[
                "worktree",
                "add",
                "-b",
                "feat/project-list",
                sibling_dir.to_str().unwrap(),
            ]
        )
        .status
        .success());

        let main_id = resolve_git_identity(main_dir.to_str().unwrap()).await;
        let sibling_id = resolve_git_identity(sibling_dir.to_str().unwrap()).await;

        match (&main_id, &sibling_id) {
            (
                GitDirIdentity::GitRepo {
                    repo_key: k1,
                    repo_name: n1,
                    top_level: t1,
                    ..
                },
                GitDirIdentity::GitRepo {
                    repo_key: k2,
                    repo_name: n2,
                    top_level: t2,
                    branch: b2,
                    ..
                },
            ) => {
                assert_eq!(k1, "github.com/yunhou/kaya");
                assert_eq!(k2, "github.com/yunhou/kaya");
                assert_eq!(n1, "kaya");
                assert_eq!(n2, "kaya");
                assert_ne!(t1, t2);
                assert_eq!(b2.as_deref(), Some("feat/project-list"));
            }
            _ => panic!("expected both GitRepo, got {main_id:?} and {sibling_id:?}"),
        }
    }

    #[tokio::test]
    async fn resolve_identity_multi_remote_prefers_origin_then_alpha() {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        init_repo_at(&repo);
        assert!(git(
            &repo,
            &[
                "remote",
                "add",
                "upstream",
                "https://github.com/up/repo.git"
            ]
        )
        .status
        .success());
        assert!(git(
            &repo,
            &["remote", "add", "origin", "https://github.com/me/repo.git"]
        )
        .status
        .success());

        let with_origin = resolve_git_identity(repo.to_str().unwrap()).await;
        let GitDirIdentity::GitRepo { repo_key, .. } = with_origin else {
            panic!("expected GitRepo, got {with_origin:?}");
        };
        assert_eq!(repo_key, "github.com/me/repo");

        assert!(git(&repo, &["remote", "remove", "origin"]).status.success());
        assert!(git(&repo, &["remote", "remove", "upstream"])
            .status
            .success());
        assert!(git(&repo, &["remote", "add", "beta", "/tmp/local-mirror"])
            .status
            .success());
        assert!(git(
            &repo,
            &["remote", "add", "zeta", "https://github.com/team/zeta.git"]
        )
        .status
        .success());
        let fallback = resolve_git_identity(repo.to_str().unwrap()).await;
        let GitDirIdentity::GitRepo { repo_key, .. } = fallback else {
            panic!("expected GitRepo, got {fallback:?}");
        };
        assert_eq!(repo_key, "github.com/team/zeta");
    }

    #[tokio::test]
    async fn resolve_identity_local_git_non_git_and_missing() {
        let base = tempfile::tempdir().unwrap();
        let local_repo = base.path().join("local-only");
        init_repo_at(&local_repo);
        let sub = local_repo.join("packages/ui");
        std::fs::create_dir_all(&sub).unwrap();

        let id = resolve_git_identity(sub.to_str().unwrap()).await;
        let expected_top = local_repo
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        match id {
            GitDirIdentity::LocalGit {
                top_level,
                canonical_dir,
                branch,
            } => {
                assert_eq!(
                    std::path::Path::new(&top_level)
                        .canonicalize()
                        .unwrap()
                        .to_string_lossy(),
                    expected_top
                );
                assert_eq!(
                    std::path::Path::new(canonical_dir.as_deref().unwrap())
                        .canonicalize()
                        .unwrap()
                        .to_string_lossy(),
                    sub.canonicalize().unwrap().to_string_lossy()
                );
                assert!(branch.is_some());
            }
            other => panic!("expected LocalGit, got {other:?}"),
        }

        let plain = base.path().join("plain-dir");
        std::fs::create_dir_all(&plain).unwrap();
        let plain_id = resolve_git_identity(plain.to_str().unwrap()).await;
        assert!(matches!(plain_id, GitDirIdentity::Directory { .. }));

        // 非 ASCII 仓库末段（多字节 UTF-8，含 4/5/6 字节边界）绝不得在 strip_git_suffix /
        // strip_windows_verbatim_prefix 触发字符边界 panic，并产出统一规范编码键与可读名称。
        let non_ascii = normalize_git_repo_url("git@git.corp.local:团队/界界", false).unwrap();
        assert_eq!(
            non_ascii.repo_key,
            "git.corp.local/%E5%9B%A2%E9%98%9F/%E7%95%8C%E7%95%8C"
        );
        assert_eq!(non_ascii.repo_name, "界界");
        let non_ascii_git =
            normalize_git_repo_url("git@git.corp.local:团队/界界.git", false).unwrap();
        assert_eq!(non_ascii_git, non_ascii);
        for edge in [
            "git@github.com:org/éé",
            "git@github.com:org/a界",
            "git@github.com:org/aa界",
            "https://git.corp.local/org/中文仓库.git",
        ] {
            assert!(
                normalize_git_repo_url(edge, false).is_some(),
                "non-ASCII URL must normalize without panic: {edge}"
            );
        }
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\界\foo".to_string()),
            r"\\?\界\foo"
        );

        // `..` 路径与指向目录外的符号链接必须按系统 canonicalize 解析到真实目标路径。
        let outside = base.path().join("outside-secret");
        std::fs::create_dir_all(&outside).unwrap();
        let dotdot = plain.join("..").join("outside-secret");
        let dotdot_id = resolve_git_identity(dotdot.to_str().unwrap()).await;
        match dotdot_id {
            GitDirIdentity::Directory { canonical_dir } => {
                assert_eq!(
                    std::path::Path::new(&canonical_dir).canonicalize().unwrap(),
                    outside.canonicalize().unwrap()
                );
            }
            other => panic!("expected canonical Directory for .. path, got {other:?}"),
        }
        #[cfg(unix)]
        {
            let escape_link = plain.join("escape-link");
            std::os::unix::fs::symlink(&outside, &escape_link).unwrap();
            let link_id = resolve_git_identity(escape_link.to_str().unwrap()).await;
            match link_id {
                GitDirIdentity::Directory { canonical_dir } => {
                    assert_eq!(
                        std::path::Path::new(&canonical_dir).canonicalize().unwrap(),
                        outside.canonicalize().unwrap()
                    );
                }
                other => panic!("expected canonical Directory for symlink, got {other:?}"),
            }
        }

        let missing = base.path().join("does-not-exist");
        assert_eq!(
            resolve_git_identity(missing.to_str().unwrap()).await,
            GitDirIdentity::Unavailable
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_identity_does_not_execute_fsmonitor() {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        init_repo_at(&repo);
        let marker = base.path().join("PWNED_GIT_PROJECT");
        let script = base.path().join("fsmonitor.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(git(
            &repo,
            &["config", "core.fsmonitor", script.to_str().unwrap()]
        )
        .status
        .success());
        let id = resolve_git_identity(repo.to_str().unwrap()).await;
        assert!(matches!(id, GitDirIdentity::LocalGit { .. }), "got {id:?}");
        assert!(!marker.exists(), "core.fsmonitor must never execute");
    }

    #[tokio::test]
    async fn list_worktrees_returns_main_sibling_and_detached() {
        let base = tempfile::tempdir().unwrap();
        let main_dir = base.path().join("main-repo");
        let feat_dir = base.path().join("main-repo-feat");
        let detached_dir = base.path().join("main-repo-detached");
        init_repo_at(&main_dir);
        assert!(git(
            &main_dir,
            &[
                "worktree",
                "add",
                "-b",
                "feat/x",
                feat_dir.to_str().unwrap()
            ]
        )
        .status
        .success());
        assert!(git(
            &main_dir,
            &[
                "worktree",
                "add",
                "--detach",
                detached_dir.to_str().unwrap()
            ]
        )
        .status
        .success());

        let entries = list_git_worktrees(feat_dir.to_str().unwrap()).await;
        assert_eq!(entries.len(), 3, "got {entries:?}");
        assert!(entries[0].is_main);
        assert!(!entries[1].is_main);
        assert!(!entries[2].is_main);
        assert!(entries
            .iter()
            .any(|e| e.branch.as_deref() == Some("feat/x")));
        assert!(entries
            .iter()
            .any(|e| e.branch.as_deref() == Some("(detached)")));
    }

    #[tokio::test]
    async fn normalize_url_unifies_non_ascii_and_percent_encoding_and_rejects_encoded_separators() {
        let expected = NormalizedGitRepo {
            repo_key: "git.corp.local/%E5%9B%A2%E9%98%9F/%E7%95%8C%E7%95%8C".to_string(),
            repo_name: "界界".to_string(),
            display_url: "https://git.corp.local/%E5%9B%A2%E9%98%9F/%E7%95%8C%E7%95%8C".to_string(),
        };
        for raw in [
            "https://git.corp.local/团队/界界.git",
            "https://git.corp.local/%E5%9B%A2%E9%98%9F/%E7%95%8C%E7%95%8C.git",
            "https://git.corp.local/%e5%9b%a2%e9%98%9f/%e7%95%8c%e7%95%8c.git",
            "ssh://git@git.corp.local/团队/界界.git",
            "ssh://git@git.corp.local/%E5%9B%A2%E9%98%9F/%E7%95%8C%E7%95%8C.git",
            "git@git.corp.local:团队/界界.git",
            "git@git.corp.local:团队/界界",
        ] {
            let norm = normalize_git_repo_url(raw, false).unwrap_or_else(|| {
                panic!("must normalize raw={raw}");
            });
            assert_eq!(norm, expected, "cross-protocol mismatch for raw={raw}");
            // 幂等性：display_url 回喂必须得到完全一致的结果
            assert_eq!(
                normalize_git_repo_url(&norm.display_url, false),
                Some(expected.clone()),
                "display_url must be idempotent for raw={raw}"
            );
        }

        // 已有 percent 编码（ASCII、.git、空格、字面 % 与双重编码）的统一与无歧义边界
        assert_eq!(
            normalize_git_repo_url("https://github.com/Org/%6baya%2egit", false),
            normalize_git_repo_url("git@github.com:org/kaya.git", false)
        );
        let with_space =
            normalize_git_repo_url("https://git.corp.local/org/my%20repo.git", false).unwrap();
        assert_eq!(with_space.repo_key, "git.corp.local/org/my%20repo");
        assert_eq!(with_space.repo_name, "my repo");
        assert_eq!(
            normalize_git_repo_url(&with_space.display_url, false),
            Some(with_space)
        );

        let literal_pct_https =
            normalize_git_repo_url("https://git.corp.local/org/100%25ok.git", false).unwrap();
        let literal_pct_scp =
            normalize_git_repo_url("git@git.corp.local:org/100%ok.git", false).unwrap();
        assert_eq!(literal_pct_https, literal_pct_scp);
        assert_eq!(literal_pct_https.repo_key, "git.corp.local/org/100%25ok");
        assert_eq!(literal_pct_https.repo_name, "100%ok");
        assert_eq!(
            normalize_git_repo_url(&literal_pct_https.display_url, false),
            Some(literal_pct_https)
        );

        // 字面 "%2F"（HTTPS 为 %252F、SCP 为 %2F）互相等价且幂等，绝不与两段 org/a/b 碰撞
        let literal_slash_code_https =
            normalize_git_repo_url("https://git.corp.local/org/a%252Fb.git", false).unwrap();
        let literal_slash_code_scp =
            normalize_git_repo_url("git@git.corp.local:org/a%2Fb.git", false).unwrap();
        let two_segments =
            normalize_git_repo_url("https://git.corp.local/org/a/b.git", false).unwrap();
        assert_eq!(literal_slash_code_https, literal_slash_code_scp);
        assert_eq!(
            literal_slash_code_https.repo_key,
            "git.corp.local/org/a%252Fb"
        );
        assert_ne!(literal_slash_code_https.repo_key, two_segments.repo_key);
        assert_eq!(
            normalize_git_repo_url(&literal_slash_code_https.display_url, false),
            Some(literal_slash_code_https)
        );

        // 编码分隔符、点段穿越、控制字符、非法 percent、非法 UTF-8、反斜杠与编码密钥一律拒绝
        for bad in [
            "https://git.corp.local/org/a%2Fb.git",
            "https://git.corp.local/org/a%2fb.git",
            "https://git.corp.local/org/a%5Cb.git",
            "https://git.corp.local/org/a%5cb.git",
            "https://git.corp.local/org/%2e%2e/repo.git",
            "https://git.corp.local/org/../repo.git",
            "https://git.corp.local/org/%2e/repo.git",
            "https://git.corp.local/org/%2e.git",
            "https://git.corp.local/org/repo%3Ffoo.git",
            "https://git.corp.local/org/repo%23bar.git",
            "https://git.corp.local/org/repo%00.git",
            "https://git.corp.local/org/repo%0A.git",
            "https://git.corp.local/org/repo%ZZ.git",
            "https://git.corp.local/org/repo%2.git",
            "https://git.corp.local/org/%FF%FE.git",
            r"https://git.corp.local/org\repo.git",
            "https://git.corp.local/org/AKIA%49OSFODNN7EXAMPLE.git",
        ] {
            assert_eq!(
                normalize_git_repo_url(bad, false),
                None,
                "must reject encoded-separator / malformed raw={bad:?}"
            );
        }

        // 真实 Git 仓库：一处配 HTTPS、另一处配 SCP，同属非 ASCII 仓库必须解析出完全相同的 repo_key
        let base = tempfile::tempdir().unwrap();
        let repo_https = base.path().join("repo-https");
        let repo_scp = base.path().join("repo-scp");
        init_repo_at(&repo_https);
        init_repo_at(&repo_scp);
        assert!(git(
            &repo_https,
            &[
                "remote",
                "add",
                "origin",
                "https://git.corp.local/%e5%9b%a2%e9%98%9f/%e7%95%8c%e7%95%8c.git",
            ]
        )
        .status
        .success());
        assert!(git(
            &repo_scp,
            &[
                "remote",
                "add",
                "origin",
                "git@git.corp.local:团队/界界.git"
            ]
        )
        .status
        .success());
        let id_https = resolve_git_identity(repo_https.to_str().unwrap()).await;
        let id_scp = resolve_git_identity(repo_scp.to_str().unwrap()).await;
        match (&id_https, &id_scp) {
            (
                GitDirIdentity::GitRepo {
                    repo_key: k1,
                    repo_name: n1,
                    ..
                },
                GitDirIdentity::GitRepo {
                    repo_key: k2,
                    repo_name: n2,
                    ..
                },
            ) => {
                assert_eq!(k1, "git.corp.local/%E5%9B%A2%E9%98%9F/%E7%95%8C%E7%95%8C");
                assert_eq!(k1, k2);
                assert_eq!(n1, "界界");
                assert_eq!(n1, n2);
            }
            _ => panic!("expected matching GitRepo identities, got {id_https:?} vs {id_scp:?}"),
        }
    }

    #[tokio::test]
    async fn resolve_identity_fails_closed_on_remote_probe_failure_timeout_overflow_and_corrupt_config(
    ) {
        let base = tempfile::tempdir().unwrap();

        // 1) 真实 Git 仓库：origin 的 get-url 超时/返回 None（即使 git remote 与 upstream 均正常），
        //    必须返回 Unavailable，绝不得降级为 LocalGit 或静默切到 upstream。
        let repo = base.path().join("repo-origin-timeout");
        init_repo_at(&repo);
        assert!(git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/org/primary.git"
            ]
        )
        .status
        .success());
        assert!(git(
            &repo,
            &[
                "remote",
                "add",
                "upstream",
                "https://github.com/org/upstream.git"
            ]
        )
        .status
        .success());
        let origin_timed_out =
            resolve_git_identity_with(repo.to_str().unwrap(), |dir, args| async move {
                if args.first().map(String::as_str) == Some("remote")
                    && args.get(1).map(String::as_str) == Some("get-url")
                    && args.last().map(String::as_str) == Some("origin")
                {
                    return None;
                }
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                run_git_with_timeout(&dir, &refs, GIT_PROJECT_TIMEOUT).await
            })
            .await;
        assert_eq!(
            origin_timed_out,
            GitDirIdentity::Unavailable,
            "origin get-url 超时必须保守返回 Unavailable"
        );

        // 2) 真实 Git 仓库：remote get-url 非零退出（例如探测异常失败），必须返回 Unavailable。
        let get_url_failed =
            resolve_git_identity_with(repo.to_str().unwrap(), |dir, args| async move {
                if args.first().map(String::as_str) == Some("remote")
                    && args.get(1).map(String::as_str) == Some("get-url")
                {
                    // 跑一条必然非零退出的真实 git 命令，得到真实非零 ExitStatus
                    return run_git_with_timeout(
                        &dir,
                        &["remote", "get-url", "--", "__nonexistent_remote__"],
                        GIT_PROJECT_TIMEOUT,
                    )
                    .await;
                }
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                run_git_with_timeout(&dir, &refs, GIT_PROJECT_TIMEOUT).await
            })
            .await;
        assert_eq!(
            get_url_failed,
            GitDirIdentity::Unavailable,
            "remote get-url 非零退出必须保守返回 Unavailable"
        );

        // 3) 真实 Git 命令超时（Duration::ZERO）：必须返回 Unavailable。
        let timed_out =
            resolve_git_identity_with_limits(repo.to_str().unwrap(), Duration::ZERO, 64 * 1024)
                .await;
        assert_eq!(
            timed_out,
            GitDirIdentity::Unavailable,
            "真实 git 子命令超时必须返回 Unavailable"
        );

        // 4) 真实 Git 命令 stdout 超限：
        //    (a) 触发 remote get-url 超出预算，同时 rev-parse 在预算内？直接让 remote 输出超过真实 256 KiB！
        let overflow_repo = base.path().join("repo-remote-overflow");
        init_repo_at(&overflow_repo);
        // 写入超长 origin URL（> 260 KiB），使真实 resolve_git_identity 在生产 256 KiB 预算下触发超限
        let huge_url = format!(
            "https://github.com/org/{}.git",
            "a".repeat(MAX_GIT_STDOUT_BYTES + 4096)
        );
        let cfg_path = overflow_repo.join(".git").join("config");
        let mut cfg = std::fs::read_to_string(&cfg_path).unwrap();
        cfg.push_str(&format!("\n[remote \"origin\"]\n\turl = {huge_url}\n"));
        std::fs::write(&cfg_path, cfg).unwrap();
        let overflow_id = resolve_git_identity(overflow_repo.to_str().unwrap()).await;
        assert_eq!(
            overflow_id,
            GitDirIdentity::Unavailable,
            "真实 remote get-url stdout 超过 256 KiB 预算必须返回 Unavailable，绝不得降级为 LocalGit"
        );

        // 5) 真实损坏的 .git/config 与坏 .git 文件：必须返回 Unavailable，绝不得降级为 Directory/LocalGit。
        let bad_cfg_repo = base.path().join("repo-bad-config");
        init_repo_at(&bad_cfg_repo);
        std::fs::write(
            bad_cfg_repo.join(".git").join("config"),
            "[remote \"origin\"\n\turl = https://github.com/org/broken.git\n",
        )
        .unwrap();
        assert_eq!(
            resolve_git_identity(bad_cfg_repo.to_str().unwrap()).await,
            GitDirIdentity::Unavailable,
            "损坏的 .git/config 必须返回 Unavailable"
        );

        let broken_git_file_dir = base.path().join("broken-git-file");
        std::fs::create_dir_all(&broken_git_file_dir).unwrap();
        std::fs::write(
            broken_git_file_dir.join(".git"),
            "gitdir: /nonexistent/kaya-broken-worktree\n",
        )
        .unwrap();
        assert_eq!(
            resolve_git_identity(broken_git_file_dir.to_str().unwrap()).await,
            GitDirIdentity::Unavailable,
            "指向不存在目标的损坏 .git 文件必须返回 Unavailable"
        );

        // 6) 超过 MAX_FALLBACK_REMOTES（16）个仅本地路径 remote 且未命中有效远程时，
        //    因列表被截断无法确认剩余 remote 无有效链接，保守返回 Unavailable。
        let many_remotes_repo = base.path().join("repo-many-remotes");
        init_repo_at(&many_remotes_repo);
        let many_cfg_path = many_remotes_repo.join(".git").join("config");
        let mut many_cfg = std::fs::read_to_string(&many_cfg_path).unwrap();
        for i in 0..=MAX_FALLBACK_REMOTES {
            many_cfg.push_str(&format!(
                "\n[remote \"local-{i:02}\"]\n\turl = /tmp/local-mirror-{i:02}\n"
            ));
        }
        std::fs::write(&many_cfg_path, many_cfg).unwrap();
        assert_eq!(
            resolve_git_identity(many_remotes_repo.to_str().unwrap()).await,
            GitDirIdentity::Unavailable,
            "超过上限截断且未确认无远程时必须返回 Unavailable"
        );
    }
}
