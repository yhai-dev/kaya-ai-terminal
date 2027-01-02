//! 系统 Codex 原生生态配置安全合并与递归清洗模块。

use std::fmt;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};

use toml::Value as Tv;

use crate::chat_runtime::codex_launch::{PROD_GATEWAY_TOKEN_ENV, PROD_PROVIDER_ID};
use crate::chat_runtime::RuntimeError;
use crate::process::verified_exec::sha256_reader;

type Tbl = toml::map::Map<String, Tv>;

const MAX_USER_CONFIG_BYTES: usize = 1024 * 1024;
const EXT_KEYS: [&str; 3] = ["mcp_servers", "plugins", "marketplaces"];
const LOCKED_BASE_KEYS: [&str; 6] = [
    "model",
    "model_provider",
    "approvals_reviewer",
    "model_providers",
    "memories",
    "sandbox_workspace_write",
];
const BASE_ROOT_KEYS: &str = "model,model_provider,approvals_reviewer,model_providers,features,\
    memories,sandbox_workspace_write,personality,web_search,skills,agents";
const FORBIDDEN_AGENT_KEYS: &str = "model,modelprovider,modelproviders,defaultsubagentmodel,\
    profiles,chatgptbaseurl,openaibaseurl,ossprovider,forcedloginmethod,\
    forcedchatgptworkspaceid,auth,configfile,baseurl,apikey,envkey,approvalsreviewer,\
    approvalpolicy,sandbox,sandboxmode,sandboxworkspacewrite,projects,mcpservers,plugins,\
    marketplaces,websearch,shellenvironmentpolicy,reviewmodel,clientsearchprovider,instructions,\
    developerinstructions,features,memories";
const FORBIDDEN_FEATURE_KEYS: &str = "unboundedconnectionretries,memories,guardiansubagent,\
    autoreview,approvalsreviewer,codexhooks,shellsnapshot,remotecompaction,externalsandbox,\
    dangerfullaccess,disablesandbox,nosandbox,apps,browseruse,computeruse";
const TRUSTED_FORBIDDEN_FEATURE_KEYS: &str =
    "unboundedconnectionretries,memories,guardiansubagent,\
    autoreview,approvalsreviewer,codexhooks,remotecompaction,externalsandbox,\
    dangerfullaccess,disablesandbox,nosandbox";
const EXACT_PROTECTED: &str = "/,/Users,/home,/var,/private,/private/var,/tmp,/private/tmp";
const EXACT_FORBIDDEN_WS_ROOTS: &str = "/,/Users,/home,/var,/private,/private/var";
const SUBTREE_PROTECTED: &str = "/System,/Library,/usr,/bin,/sbin,/etc,/private/etc,/dev,\
    /proc,/sys,/root,/private/var/db,/private/var/root";
const USER_PROTECTED_SUBS: &str = ".kaya,.kaya-host,.codex,.ssh,.aws,.gnupg,.kube";
const USER_CREDENTIAL_SUBS: &str = ".ssh,.aws,.gnupg,.kube";
/// 卡雅宿主控制面在 `~/.kaya/` 下的唯一权威受保护子路径清单（含受管 `CODEX_HOME` 即 `~/.kaya/codex`）。
pub const HOST_CONTROL_KAYA_SUBPATHS: &[&str] = &[
    "codex",
    "gateway",
    "auth",
    "vault-locks",
    "agent-runtimes",
    "agents.d",
    "proxy.json",
    "proxy.pending.json",
    "proxy.lock",
    "agent-overrides.json",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EcosystemMergeOptions {
    pub endpoint: SocketAddr,
    pub wire_model: String,
    pub memory_enabled: bool,
    pub kaya_root: PathBuf,
    pub project_root: Option<PathBuf>,
    pub effective_allow_external_ecosystem: bool,
    pub writable_native_mode: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub struct SanitizedEcosystemConfig {
    pub config_toml: String,
    pub user_config_fingerprint: Option<String>,
    pub authorized_writable_roots: Vec<PathBuf>,
}

impl fmt::Debug for SanitizedEcosystemConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SanitizedEcosystemConfig")
            .field("config_toml", &"<redacted>")
            .field("has_fp", &self.user_config_fingerprint.is_some())
            .field("roots", &self.authorized_writable_roots.len())
            .finish()
    }
}

pub(crate) fn validate_endpoint_and_model(
    ep: SocketAddr,
    m: &str,
) -> Result<SocketAddr, RuntimeError> {
    let ok = ep.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)
        && ep.port() > 0
        && !m.is_empty()
        && m.len() <= 256
        && m.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:/".contains(&b));
    ok.then_some(ep).ok_or(RuntimeError::LaunchFailed)
}

fn key_in_csv(key: &str, csv: &str) -> bool {
    let norm: String = key
        .bytes()
        .filter(|b| !matches!(b, b'_' | b'-'))
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    csv.split(',').any(|f| f == norm)
}

/// 递归检测 JSON 配置（如 `config/read` 的 `agents`）是否携带路由/外部配置/越权字段。
pub fn contains_forbidden_agent_keys(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(m) => m
            .iter()
            .any(|(k, v)| key_in_csv(k, FORBIDDEN_AGENT_KEYS) || contains_forbidden_agent_keys(v)),
        serde_json::Value::Array(a) => a.iter().any(contains_forbidden_agent_keys),
        _ => false,
    }
}

fn strip_forbidden_toml(value: &mut Tv, csv: &str) {
    match value {
        Tv::Table(m) => {
            m.retain(|k, _| !key_in_csv(k, csv));
            m.iter_mut().for_each(|(_, v)| strip_forbidden_toml(v, csv));
        }
        Tv::Array(a) => a.iter_mut().for_each(|v| strip_forbidden_toml(v, csv)),
        _ => {}
    }
}

fn toml_any(value: &Tv, pred: &dyn Fn(Option<&str>, &Tv) -> bool) -> bool {
    match value {
        Tv::Table(m) => m.iter().any(|(k, v)| pred(Some(k), v) || toml_any(v, pred)),
        Tv::Array(a) => a.iter().any(|v| pred(None, v) || toml_any(v, pred)),
        _ => pred(None, value),
    }
}

fn refs_gw_token(v: &Tv) -> bool {
    let hit = |s: &str| s.to_ascii_uppercase().contains(PROD_GATEWAY_TOKEN_ENV);
    toml_any(v, &|k, val| {
        k.is_some_and(hit) || val.as_str().is_some_and(hit)
    })
}

fn norm_cmp(p: &Path) -> PathBuf {
    let (mut cur, mut tail) = (p, Vec::new());
    let resolved = loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            break tail.into_iter().rev().fold(c, |acc, seg| acc.join(seg));
        }
        let (Some(parent), Some(name)) = (cur.parent(), cur.file_name()) else {
            break p.to_path_buf();
        };
        tail.push(name);
        cur = parent;
    };
    if cfg!(target_os = "macos") {
        PathBuf::from(resolved.to_string_lossy().to_lowercase())
    } else {
        resolved
    }
}

/// 判定路径是否触碰 `~/.kaya`、敏感配置目录或系统保护目录（双向防包含，macOS 大小写无关）。
pub fn is_protected_host_path(path: &Path, kaya_root: &Path, user_home: Option<&Path>) -> bool {
    let Some(raw) = path.to_str() else {
        return true;
    };
    if !path.is_absolute()
        || raw.is_empty()
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        return true;
    }
    let overlap = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
    let cp = norm_cmp(path);
    let host_from_kaya = kaya_root
        .file_name()
        .is_some_and(|n| n == ".kaya")
        .then(|| kaya_root.parent())
        .flatten();
    overlap(&cp, &norm_cmp(kaya_root))
        || host_from_kaya
            .is_some_and(|h| overlap(&cp, &norm_cmp(&crate::agents::agent_host_root(h))))
        || EXACT_PROTECTED
            .split(',')
            .any(|p| cp == norm_cmp(Path::new(p)))
        || SUBTREE_PROTECTED
            .split(',')
            .any(|p| cp.starts_with(norm_cmp(Path::new(p))))
        || user_home.is_some_and(|h| {
            norm_cmp(h).starts_with(&cp)
                || overlap(&cp, &norm_cmp(&crate::agents::agent_host_root(h)))
                || USER_PROTECTED_SUBS
                    .split(',')
                    .any(|s| overlap(&cp, &norm_cmp(&h.join(s))))
        })
}

fn invalid_path_shape(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return true;
    };
    !path.is_absolute()
        || raw.is_empty()
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
        || path.components().any(|c| matches!(c, Component::ParentDir))
}

/// 单向判定路径是否落入卡雅宿主控制面保护域（`~/.kaya-host/**` 及 `HOST_CONTROL_KAYA_SUBPATHS`）。
pub fn is_protected_host_control_path(
    path: &Path,
    kaya_root: &Path,
    user_home: Option<&Path>,
) -> bool {
    if invalid_path_shape(path) {
        return true;
    }
    let cp = norm_cmp(path);
    let host_from_kaya = kaya_root
        .file_name()
        .is_some_and(|n| n == ".kaya")
        .then(|| kaya_root.parent())
        .flatten();
    let in_host = |h: &Path| cp.starts_with(norm_cmp(&crate::agents::agent_host_root(h)));
    host_from_kaya.is_some_and(in_host)
        || user_home.is_some_and(in_host)
        || HOST_CONTROL_KAYA_SUBPATHS
            .iter()
            .any(|s| cp.starts_with(norm_cmp(&kaya_root.join(s))))
}

/// 单向判定目录是否禁止作为桌面工作区根：拒绝控制面、`~/.kaya` 根、系统与凭证目录，放行 `$HOME` 与 `~/.kaya/work`。
pub fn is_forbidden_workspace_root(
    path: &Path,
    kaya_root: &Path,
    user_home: Option<&Path>,
) -> bool {
    if invalid_path_shape(path) || is_protected_host_control_path(path, kaya_root, user_home) {
        return true;
    }
    let cp = norm_cmp(path);
    cp == norm_cmp(kaya_root)
        || EXACT_FORBIDDEN_WS_ROOTS
            .split(',')
            .any(|p| cp == norm_cmp(Path::new(p)))
        || SUBTREE_PROTECTED
            .split(',')
            .any(|p| cp.starts_with(norm_cmp(Path::new(p))))
        || user_home.is_some_and(|h| {
            USER_CREDENTIAL_SUBS
                .split(',')
                .any(|s| cp.starts_with(norm_cmp(&h.join(s))))
        })
}

/// 核验桌面 Chat 工作区目录（允许 `$HOME` 及任意非禁止本地目录，零 Coordination 授权依赖）。
pub fn resolve_desktop_workspace_root(
    workspace_root: &Path,
    kaya_root: &Path,
    user_home: Option<&Path>,
) -> Result<PathBuf, RuntimeError> {
    if invalid_path_shape(workspace_root) {
        return Err(RuntimeError::PermissionDenied);
    }
    let canon = std::fs::canonicalize(workspace_root).map_err(|_| RuntimeError::RouteRevoked)?;
    if !canon.is_dir() || canon != workspace_root {
        return Err(RuntimeError::RouteRevoked);
    }
    (!is_forbidden_workspace_root(&canon, kaya_root, user_home))
        .then_some(canon)
        .ok_or(RuntimeError::PermissionDenied)
}

/// 核验已绑定的 `project_root` 存在、为规范目录且不触碰任何宿主保护路径。
pub fn resolve_authorized_project_root(
    project_root: &Path,
    kaya_root: &Path,
    user_home: Option<&Path>,
) -> Result<PathBuf, RuntimeError> {
    if !project_root.is_absolute() {
        return Err(RuntimeError::PermissionDenied);
    }
    let canon = std::fs::canonicalize(project_root).map_err(|_| RuntimeError::RouteRevoked)?;
    if !canon.is_dir() || canon != project_root {
        return Err(RuntimeError::RouteRevoked);
    }
    (!is_protected_host_path(&canon, kaya_root, user_home))
        .then_some(canon)
        .ok_or(RuntimeError::PermissionDenied)
}

fn read_bounded_user_config(path: &Path) -> Option<Vec<u8>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_USER_CONFIG_BYTES {
        return None;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take((MAX_USER_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    (buf.len() <= MAX_USER_CONFIG_BYTES).then_some(buf)
}

/// 计算用户 `~/.codex/config.toml` 的硬件 SHA-256 指纹（缺失/不可读返回 `None`）。
pub fn fingerprint_user_codex_config(path: &Path) -> Option<String> {
    read_bounded_user_config(path).and_then(|b| sha256_reader(&mut &b[..]).ok())
}

fn base_kaya_table(
    opts: &EcosystemMergeOptions,
    roots: &[PathBuf],
    trusted: bool,
) -> Result<Tbl, RuntimeError> {
    let (m, ep, mem) = (&opts.wire_model, opts.endpoint, opts.memory_enabled);
    let (net, ex_tmp) = (trusted, !trusted);
    let src = format!(
        "model = \"{m}\"\nmodel_provider = \"{PROD_PROVIDER_ID}\"\napprovals_reviewer = \"user\"\n\
         [model_providers.{PROD_PROVIDER_ID}]\nname = \"Kaya Local Gateway\"\n\
         base_url = \"http://{ep}/v1\"\nwire_api = \"responses\"\n\
         env_key = \"{PROD_GATEWAY_TOKEN_ENV}\"\nrequires_openai_auth = false\n\
         request_max_retries = 1\nstream_max_retries = 0\n\
         [model_providers.{PROD_PROVIDER_ID}.capabilities]\nremote_compaction = \"unsupported\"\n\
         [features]\nunbounded_connection_retries = false\nmemories = {mem}\n\
         [memories]\nuse_memories = {mem}\ngenerate_memories = {mem}\n\
         extract_model = \"{m}\"\nconsolidation_model = \"{m}\"\n\
         [sandbox_workspace_write]\nnetwork_access = {net}\n\
         exclude_slash_tmp = {ex_tmp}\nexclude_tmpdir_env_var = {ex_tmp}\n"
    );
    let Tv::Table(mut root) = toml::from_str(&src).map_err(|_| RuntimeError::LaunchFailed)? else {
        return Err(RuntimeError::LaunchFailed);
    };
    let arr = roots
        .iter()
        .map(|p| Tv::String(p.to_string_lossy().into_owned()))
        .collect();
    if let Some(Tv::Table(sw)) = root.get_mut("sandbox_workspace_write") {
        sw.insert("writable_roots".into(), Tv::Array(arr));
    }
    if trusted {
        root.insert("web_search".into(), "live".into());
    } else if !opts.writable_native_mode {
        root.insert("web_search".into(), "disabled".into());
    }
    Ok(root)
}

fn merge_user_table(base: &mut Tbl, user: &Tbl, allow_ws: bool, allow_ext: bool, forb_feat: &str) {
    if let Some(p @ ("none" | "friendly" | "pragmatic")) =
        user.get("personality").and_then(Tv::as_str)
    {
        base.insert("personality".into(), p.into());
    }
    if allow_ws {
        if let Some(ws @ ("live" | "cached" | "disabled")) =
            user.get("web_search").and_then(Tv::as_str)
        {
            base.insert("web_search".into(), ws.into());
        }
    }
    for key in ["skills", "agents"] {
        if let Some(Tv::Table(tbl)) = user.get(key) {
            let mut clean = Tv::Table(tbl.clone());
            strip_forbidden_toml(&mut clean, FORBIDDEN_AGENT_KEYS);
            base.insert(key.into(), clean);
        }
    }
    if let (Some(Tv::Table(uf)), Some(Tv::Table(df))) =
        (user.get("features"), base.get_mut("features"))
    {
        for (k, v) in uf {
            if v.is_bool() && !key_in_csv(k, forb_feat) {
                df.insert(k.clone(), v.clone());
            }
        }
    }
    for key in EXT_KEYS.into_iter().filter(|_| allow_ext) {
        if let Some(Tv::Table(tbl)) = user.get(key) {
            let kept: Tbl = tbl
                .iter()
                .filter(|(_, e)| !refs_gw_token(e))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !kept.is_empty() {
                base.insert(key.into(), Tv::Table(kept));
            }
        }
    }
}

fn verify_rendered_toml(
    rendered: &str,
    base: &Tbl,
    allow_ws: bool,
    allow_ext: bool,
    forb_feat: &str,
) -> bool {
    let Ok(Tv::Table(p)) = toml::from_str::<Tv>(rendered) else {
        return false;
    };
    let (Some(feat), Some(bf)) = (
        p.get("features").and_then(Tv::as_table),
        base.get("features").and_then(Tv::as_table),
    ) else {
        return false;
    };
    p.keys().all(|k| {
        BASE_ROOT_KEYS.split(',').any(|a| a == k) || (allow_ext && EXT_KEYS.contains(&k.as_str()))
    }) && LOCKED_BASE_KEYS
        .iter()
        .all(|k| p.get(*k).is_some() && p.get(*k) == base.get(*k))
        && (allow_ws || p.get("web_search") == Some(&Tv::String("disabled".into())))
        && p.get("personality")
            .is_none_or(|v| matches!(v.as_str(), Some("none" | "friendly" | "pragmatic")))
        && p.get("web_search")
            .is_none_or(|v| matches!(v.as_str(), Some("live" | "cached" | "disabled")))
        && bf.iter().all(|(k, v)| feat.get(k) == Some(v))
        && feat
            .iter()
            .all(|(k, v)| v.is_bool() && (bf.contains_key(k) || !key_in_csv(k, forb_feat)))
        && !["agents", "skills"]
            .iter()
            .filter_map(|k| p.get(*k))
            .any(|v| {
                toml_any(v, &|k, _| {
                    k.is_some_and(|k| key_in_csv(k, FORBIDDEN_AGENT_KEYS))
                })
            })
        && !EXT_KEYS.iter().filter_map(|k| p.get(*k)).any(refs_gw_token)
}

fn build_shared_config_inner(
    opts: &EcosystemMergeOptions,
    roots: Vec<PathBuf>,
    trusted: bool,
    allow_ext: bool,
    user_codex_config: Option<&Path>,
) -> Result<SanitizedEcosystemConfig, RuntimeError> {
    let allow_ws = trusted || opts.writable_native_mode;
    let forb_feat = if trusted {
        TRUSTED_FORBIDDEN_FEATURE_KEYS
    } else {
        FORBIDDEN_FEATURE_KEYS
    };
    let raw = user_codex_config.and_then(read_bounded_user_config);
    let user_config_fingerprint = raw.as_deref().and_then(|b| sha256_reader(&mut &b[..]).ok());
    let base = base_kaya_table(opts, &roots, trusted)?;
    let mut merged = base.clone();
    if let Some(Ok(Tv::Table(u))) = raw
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(toml::from_str::<Tv>)
    {
        merge_user_table(&mut merged, &u, allow_ws, allow_ext, forb_feat);
    }
    let config_toml = match toml::to_string(&Tv::Table(merged)).ok() {
        Some(text) if verify_rendered_toml(&text, &base, allow_ws, allow_ext, forb_feat) => text,
        _ => {
            let fb = toml::to_string(&Tv::Table(base.clone()))
                .map_err(|_| RuntimeError::LaunchFailed)?;
            verify_rendered_toml(&fb, &base, allow_ws, false, forb_feat)
                .then_some(fb)
                .ok_or(RuntimeError::LaunchFailed)?
        }
    };
    Ok(SanitizedEcosystemConfig {
        config_toml,
        user_config_fingerprint,
        authorized_writable_roots: roots,
    })
}

/// 生成原生共享主槽 `config.toml`：单次有界读盘并白名单合并，异常或验形失败时纯净回退至基础配置。
pub fn build_native_shared_config(
    opts: &EcosystemMergeOptions,
    user_codex_config: Option<&Path>,
    user_home: Option<&Path>,
) -> Result<SanitizedEcosystemConfig, RuntimeError> {
    validate_endpoint_and_model(opts.endpoint, &opts.wire_model)?;
    let roots = if opts.writable_native_mode {
        let root = opts
            .project_root
            .as_deref()
            .ok_or(RuntimeError::PermissionDenied)?;
        vec![resolve_authorized_project_root(
            root,
            &opts.kaya_root,
            user_home,
        )?]
    } else {
        Vec::new()
    };
    let allow_ext =
        opts.effective_allow_external_ecosystem && opts.writable_native_mode && !roots.is_empty();
    build_shared_config_inner(opts, roots, false, allow_ext, user_codex_config)
}

/// 生成 `TrustedNativeDirect` 桌面全能力共享主槽 `config.toml`（放行 `$HOME` 与任意合法目录，锁死 `kaya_gateway`）。
pub fn build_trusted_native_shared_config(
    opts: &EcosystemMergeOptions,
    user_codex_config: Option<&Path>,
    user_home: Option<&Path>,
) -> Result<SanitizedEcosystemConfig, RuntimeError> {
    validate_endpoint_and_model(opts.endpoint, &opts.wire_model)?;
    let cwd = opts
        .project_root
        .as_deref()
        .ok_or(RuntimeError::PermissionDenied)?;
    let canon = resolve_desktop_workspace_root(cwd, &opts.kaya_root, user_home)?;
    let roots = if opts.writable_native_mode {
        vec![canon]
    } else {
        Vec::new()
    };
    build_shared_config_inner(
        opts,
        roots,
        true,
        opts.effective_allow_external_ecosystem,
        user_codex_config,
    )
}

#[cfg(test)]
#[path = "codex_ecosystem_config_test.rs"]
mod tests;
