//! 记忆作用域匹配(2026-10-12 P1,spec §5.3):`MemoryScope::Project(p)`
//! 命中 ⟺ `normalize(cwd) == p || normalize(cwd).starts_with(p + sep)`。
//!
//! 规范化复用 `llm::policy::normalize_path_for`(纯字符串清洗,无 fs
//! 访问);Windows 追加两条:反斜杠 → 正斜杠(策略层惯例:输入已归一)、
//! 大小写不敏感比较(NTFS 语义,`C:\Repo` 与 `c:\repo` 是同一项目)。
//! 测试走 `*_for` 变体显式传 flavor,生产路径走 `OsFlavor::current()`。

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::coordination::model::{Project, ProjectEnrollment};
use crate::coordination::project::ProjectRegistry;
use crate::llm::policy::{normalize_path_for, OsFlavor};
use crate::memory::types::MemoryScope;

/// 规范化作用域/工作目录路径:清洗 `..`/`.`/`//`,Windows 下剥离
/// `std::fs::canonicalize` 产出的 verbatim 前缀(`\\?\C:\...` → `c:/...`,
/// `\\?\UNC\server\share\...` → `//server/share/...`),保留普通 UNC 前缀并
/// 拒绝设备命名空间(`\\?\GLOBALROOT\...` / `\\.\...` fail-closed 为空串),
/// `\` → `/` 且统一小写(NTFS 大小写不敏感)。不匹配 host 形态的路径原样返回
/// (与 policy 层同纪律:清洗是纯字符串操作,不做存在性校验)。
pub fn normalize_scope_path_for(p: &str, flavor: OsFlavor) -> String {
    if !flavor.is_windows() {
        return normalize_path_for(p, flavor);
    }
    let forward = p.trim().replace('\\', "/");
    let (is_unc, stripped) = if let Some(rest) = forward.strip_prefix("//?/") {
        if rest
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC/"))
        {
            (true, &rest[4..])
        } else {
            let b = rest.as_bytes();
            let is_drive = b.len() >= 2
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && (b.len() == 2 || b[2] == b'/');
            if is_drive {
                (false, rest)
            } else {
                // 非盘符/非 UNC 的 verbatim 设备命名空间（如 \\?\GLOBALROOT\...）fail-closed。
                return String::new();
            }
        }
    } else if forward.starts_with("//./") || forward == "//." {
        // Win32 设备命名空间（\\.\...）fail-closed。
        return String::new();
    } else if let Some(rest) = forward.strip_prefix("//").filter(|r| !r.starts_with('/')) {
        (true, rest)
    } else {
        (false, forward.as_str())
    };

    if is_unc {
        let mut parts: Vec<&str> = Vec::new();
        for seg in stripped.split('/') {
            match seg {
                "" | "." => continue,
                ".." => {
                    // 保留 UNC 根 `//server/share`，禁止 `..` 越界弹出。
                    if parts.len() > 2 {
                        parts.pop();
                    }
                }
                s => parts.push(s),
            }
        }
        if parts.len() < 2 {
            return String::new();
        }
        return format!("//{}", parts.join("/")).to_ascii_lowercase();
    }

    let cleaned = normalize_path_for(stripped, flavor);
    cleaned.to_ascii_lowercase()
}

/// `MemoryScope::Project(p)` 是否对 `cwd` 生效:cwd 与 p 规范化后相等,
/// 或 cwd 是 p 的子目录(前缀 + `/` 边界 —— `/foo/bar` 不匹配
/// `/foo/barbaz`)。`Global` 恒命中;cwd 缺失/空白 → Project 恒不命中
/// (fail-closed:cwd 未知时只注入全局规则,§5.3)。
pub fn scope_matches_cwd_for(scope: &MemoryScope, cwd: Option<&str>, flavor: OsFlavor) -> bool {
    match scope {
        MemoryScope::Global => true,
        MemoryScope::Unbound => false,
        MemoryScope::Project(project) => {
            let Some(cwd) = cwd else { return false };
            if cwd.trim().is_empty() {
                return false;
            }
            let cwd = normalize_scope_path_for(cwd, flavor);
            let project = normalize_scope_path_for(project, flavor);
            if !is_absolute_scope_path(&project) || !is_absolute_scope_path(&cwd) {
                return false;
            }
            if cwd == project {
                return true;
            }
            // 前缀必须落在目录边界上,否则 /foo/bar 会误命中 /foo/barbaz。
            let prefix = format!("{project}/");
            cwd.starts_with(&prefix)
        }
    }
}

/// 生产包装:`OsFlavor::current()`。
pub fn scope_matches_cwd(scope: &MemoryScope, cwd: Option<&str>) -> bool {
    scope_matches_cwd_for(scope, cwd, OsFlavor::current())
}

/// 写入侧 `~` 展开(2026-10-13 review 修复 C):用户输入 `~/projects/x`
/// 形态的 project scope 若不展开,落库后永远匹配不到绝对路径 cwd,
/// 规则静默永不注入。`~` 单独出现或以 `~/`(Windows 语义下 `~\`)开头
/// 时把 `~` 替换为 home;`~abc/x`、`/x/~` 等非前缀形态不动;home 为
/// None(解析失败)时原样返回(best-effort,不阻断写入)。
fn expand_tilde_with_home(p: &str, home: Option<&str>) -> String {
    let Some(home) = home else {
        return p.to_string();
    };
    if p == "~" {
        return home.to_string();
    }
    match p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        Some(rest) => format!("{home}/{rest}"),
        None => p.to_string(),
    }
}

/// scope 路径的绝对性判定(2026-10-13 发版 review n10 抽出共享):
/// Unix `/` 开头、Windows 盘符(`c:/` / `c:\`,大小写均可)或 UNC
/// 路径必须是单一绝对路径。
pub fn is_absolute_scope_path(p: &str) -> bool {
    let t = p.trim();
    if t.starts_with('/') || t.starts_with("\\\\") {
        return true;
    }
    let b = t.as_bytes();
    b.len() >= 3 && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\') && b[0].is_ascii_alphabetic()
}

/// 写入侧归一化:Project 路径在入库前统一规范化(当前平台语义),
/// 畸形/空/相对路径映射为 `MemoryScope::Unbound`（不再静默升格为 Global）。
pub fn normalize_scope(scope: &MemoryScope) -> MemoryScope {
    match scope {
        MemoryScope::Global => MemoryScope::Global,
        MemoryScope::Unbound => MemoryScope::Unbound,
        MemoryScope::Project(p) => {
            let home = crate::pty::env::get_home_dir();
            let expanded = expand_tilde_with_home(p, home.as_ref().and_then(|h| h.to_str()));
            let normalized = normalize_scope_path_for(&expanded, OsFlavor::current());
            if !is_absolute_scope_path(&normalized) {
                MemoryScope::Unbound
            } else {
                MemoryScope::Project(normalized)
            }
        }
    }
}

/// 确定性隔离目录键常量（零本机绝对路径泄漏）。
pub const GLOBAL_SCOPE_KEY: &str = "explicit-global";
pub const UNBOUND_SCOPE_KEY: &str = "unbound";

/// 确定性隔离目录键（零本机绝对路径泄漏）。
pub fn scope_key_for(scope: &MemoryScope, flavor: OsFlavor) -> String {
    match scope {
        MemoryScope::Global => GLOBAL_SCOPE_KEY.to_string(),
        MemoryScope::Unbound => UNBOUND_SCOPE_KEY.to_string(),
        MemoryScope::Project(p) => {
            let home = crate::pty::env::get_home_dir();
            let expanded = expand_tilde_with_home(p, home.as_ref().and_then(|h| h.to_str()));
            let normalized = normalize_scope_path_for(&expanded, flavor);
            if !is_absolute_scope_path(&normalized) {
                return UNBOUND_SCOPE_KEY.to_string();
            }
            let digest = Sha256::digest(normalized.as_bytes());
            let mut hex16 = String::with_capacity(16);
            for b in &digest[..8] {
                hex16.push_str(&format!("{b:02x}"));
            }
            format!("project-{hex16}")
        }
    }
}

/// 生产包装：`OsFlavor::current()` 作用域键。
pub fn scope_key(scope: &MemoryScope) -> String {
    scope_key_for(scope, OsFlavor::current())
}

/// 项目注册表访问态：严格区分「显式 headless / 纯核单测」与「应具备项目注册表但不可用/故障」，
/// 防止 `coordination` 初始化失败、数据库缺失或文件损坏时静默降级为无注册表的宽松路径放行。
#[derive(Clone)]
pub enum ProjectRegistryAccess {
    ExplicitHeadless,
    Enforced(ProjectRegistry),
    Unavailable(String),
}

impl std::fmt::Debug for ProjectRegistryAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExplicitHeadless => f.write_str("ProjectRegistryAccess::ExplicitHeadless"),
            Self::Enforced(_) => f.write_str("ProjectRegistryAccess::Enforced(<ProjectRegistry>)"),
            Self::Unavailable(reason) => f
                .debug_tuple("ProjectRegistryAccess::Unavailable")
                .field(reason)
                .finish(),
        }
    }
}

impl ProjectRegistryAccess {
    /// 桌面 / IM / 受控本机入口：`None` 一律按故障态 `Unavailable` fail-closed，绝不降级 headless。
    pub fn from_option_strict(
        registry: Option<ProjectRegistry>,
        unavailable_reason: impl Into<String>,
    ) -> Self {
        match registry {
            Some(reg) => Self::Enforced(reg),
            None => Self::Unavailable(unavailable_reason.into()),
        }
    }
}

/// 调用方解析出的受控作用域（硬 ACL 判定依据）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "path")]
pub enum CallerScope {
    Project(String),
    UnverifiedProject(String),
    Unbound,
}

/// 路径相同不保证仍是授权时的目录。系统 Codex 的选择、执行和恢复使用同一份目录身份。
#[cfg(unix)]
pub fn codex_directory_id(root: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = root.symlink_metadata().ok()?;
    meta.is_dir()
        .then(|| format!("{}:{}", meta.dev(), meta.ino()))
}

/// 捕获已授权项目的精确 revision，供交接摘要和 Codex 工作区在发送时复核。
#[derive(Clone)]
pub struct ProjectHandoffPermit {
    registry: ProjectRegistry,
    project: Project,
    directory_id: Option<String>,
    cwd: std::path::PathBuf,
}

impl std::fmt::Debug for ProjectHandoffPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProjectHandoffPermit")
    }
}

impl ProjectHandoffPermit {
    pub fn capture(
        registry: &ProjectRegistry,
        cwd: &str,
        expected_scope: &MemoryScope,
    ) -> Option<Self> {
        let project = registry.enrolled_project_for_cwd(Path::new(cwd))?;
        if &normalize_scope(&MemoryScope::Project(project.canonical_root.clone())) != expected_scope
        {
            return None;
        }
        registry.with_current_enrolled_project(&project, || ())?;
        Some(Self {
            registry: registry.clone(),
            #[cfg(unix)]
            directory_id: codex_directory_id(Path::new(&project.canonical_root)),
            #[cfg(not(unix))]
            directory_id: None,
            project,
            cwd: Path::new(cwd).to_path_buf(),
        })
    }

    pub fn with_current<T>(&self, submit: impl FnOnce() -> T) -> Option<T> {
        self.registry
            .with_current_enrolled_project(&self.project, submit)
    }

    pub(crate) fn directory_id(&self) -> Option<&str> {
        self.directory_id.as_deref()
    }

    pub(crate) fn project_revision(&self) -> (&str, u64) {
        (&self.project.project_id, self.project.revision)
    }

    /// 线程 cwd 只信任本次捕获并复核的项目根。不能把前端透传的原始路径作为授权。
    pub(crate) fn project_root(&self) -> &Path {
        Path::new(&self.project.canonical_root)
    }

    /// 其他应用实例的撤权可能尚未进入本进程缓存。先读取持久授权，再进入本地提交检查。
    pub(crate) fn with_current_system_project<T>(&self, submit: impl FnOnce() -> T) -> Option<T> {
        self.with_codex_project(false, submit)
    }

    pub(crate) fn with_system_project_submission<T>(
        &self,
        submit: impl FnOnce() -> T,
    ) -> Option<T> {
        self.with_codex_project(true, submit)
    }

    fn with_codex_project<T>(&self, submission: bool, submit: impl FnOnce() -> T) -> Option<T> {
        let cwd = self.canonical_cwd()?;
        self.registry
            .with_codex_project_snapshot(&self.project.project_id, submission, |projects| {
                self.with_matching_system_project(projects, Path::new(&cwd), submit)
            })
            .ok()
            .flatten()
    }

    fn canonical_cwd(&self) -> Option<String> {
        let cwd = std::fs::canonicalize(&self.cwd).ok()?;
        if !cwd.is_dir() {
            return None;
        }
        Some(normalize_scope_path_for(
            &cwd.to_string_lossy(),
            OsFlavor::current(),
        ))
    }

    fn with_matching_system_project<T>(
        &self,
        projects: &[Project],
        cwd: &Path,
        submit: impl FnOnce() -> T,
    ) -> Option<T> {
        #[cfg(unix)]
        if self.directory_id()? != codex_directory_id(self.project_root())? {
            return None;
        }
        let (current, _) = closest_memory_project(projects, self.registry.device_id(), cwd)?;
        if current != &self.project || current.enrollment != ProjectEnrollment::Enrolled {
            return None;
        }
        self.with_current(submit)
    }
}

impl CallerScope {
    /// 用于标记会话消息归属的 `MemoryScope`（永不自动提升为 Global）。
    pub fn to_write_scope(&self) -> MemoryScope {
        match self {
            CallerScope::Project(p) => normalize_scope(&MemoryScope::Project(p.clone())),
            CallerScope::UnverifiedProject(p) => MemoryScope::Project(p.clone()),
            CallerScope::Unbound => MemoryScope::Unbound,
        }
    }

    /// 仅当前有权威的项目、空 `cwd` 的 `Unbound`，或经规范化确认存在的未绑定真实目录可交接显示正文。
    pub fn handoff_scope(&self, cwd: Option<&str>) -> Option<MemoryScope> {
        match self {
            Self::Project(_) => Some(self.to_write_scope()),
            Self::Unbound => match cwd.map(str::trim).filter(|cwd| !cwd.is_empty()) {
                None => Some(MemoryScope::Unbound),
                Some(raw) => {
                    let home = crate::pty::env::get_home_dir();
                    let expanded =
                        expand_tilde_with_home(raw, home.as_ref().and_then(|h| h.to_str()));
                    std::fs::canonicalize(&expanded)
                        .ok()
                        .filter(|canonical| canonical.is_dir())
                        .map(|_| MemoryScope::Unbound)
                }
            },
            Self::UnverifiedProject(_) => None,
        }
    }

    pub fn scope_key(&self) -> String {
        scope_key(&self.to_write_scope())
    }

    /// 无 `ProjectRegistry` 场景（headless CLI / 纯核单测）：有效绝对路径落 `Project`，
    /// 缺失/空白/相对路径一律落 `Unbound`（绝不回落 `Global`）。
    pub fn from_cwd_without_registry(cwd: Option<&str>) -> Self {
        let Some(raw) = cwd.map(str::trim).filter(|s| !s.is_empty()) else {
            return CallerScope::Unbound;
        };
        let home = crate::pty::env::get_home_dir();
        let expanded = expand_tilde_with_home(raw, home.as_ref().and_then(|h| h.to_str()));
        let normalized = normalize_scope_path_for(&expanded, OsFlavor::current());
        if is_absolute_scope_path(&normalized) {
            CallerScope::Project(normalized)
        } else {
            CallerScope::Unbound
        }
    }

    /// 按显式 `ProjectRegistryAccess` 解析调用方作用域：
    /// - `ExplicitHeadless`：纯核/显式 headless，走 `from_cwd_without_registry`；
    /// - `Enforced(reg)`：已授权项目返回 `Project(canonical_root)`，已撤权的最近项目保留为未核验；
    /// - `Unavailable(_)`：缺 cwd 才是 Unbound；指定了 cwd 则保留待核验的项目身份。
    pub fn from_cwd_with_access(cwd: Option<&str>, access: &ProjectRegistryAccess) -> Self {
        match access {
            ProjectRegistryAccess::ExplicitHeadless => Self::from_cwd_without_registry(cwd),
            ProjectRegistryAccess::Unavailable(_) => match cwd.map(str::trim) {
                None | Some("") => CallerScope::Unbound,
                Some(raw) => {
                    let path = match Self::from_cwd_without_registry(Some(raw)) {
                        CallerScope::Project(path) => path,
                        _ => String::new(),
                    };
                    CallerScope::UnverifiedProject(path)
                }
            },
            ProjectRegistryAccess::Enforced(registry) => {
                let Some(raw) = cwd.map(str::trim).filter(|s| !s.is_empty()) else {
                    return CallerScope::Unbound;
                };
                let home = crate::pty::env::get_home_dir();
                let expanded = expand_tilde_with_home(raw, home.as_ref().and_then(|h| h.to_str()));
                let projects = registry.projects();
                let flavor = OsFlavor::current();
                let resolved_phys = match std::fs::canonicalize(&expanded) {
                    Ok(canonical) if canonical.is_dir() => canonical,
                    _ => resolve_path_preserving_symlinks(&expanded),
                };
                let cwd = normalize_scope_path_for(&resolved_phys.to_string_lossy(), flavor);
                let Some((project, root)) =
                    closest_memory_project(&projects, registry.device_id(), Path::new(&cwd))
                else {
                    return CallerScope::Unbound;
                };
                match project.enrollment {
                    ProjectEnrollment::Enrolled => {
                        if std::fs::canonicalize(&expanded)
                            .ok()
                            .is_some_and(|canonical| canonical.is_dir())
                        {
                            CallerScope::Project(root)
                        } else {
                            CallerScope::UnverifiedProject(root)
                        }
                    }
                    ProjectEnrollment::MetadataOnly => CallerScope::UnverifiedProject(root),
                }
            }
        }
    }
}

/// 解析路径时按组件逐级推进，对每个磁盘存在的路径前缀做 `canonicalize` 防止 symlink 逃逸，
/// 并显式保留/折叠 `..` 与 `.`，禁止越过不存在目录后丢失 `ParentDir` 导致路径穿越回落到根内。
fn resolve_path_preserving_symlinks(raw: &str) -> PathBuf {
    use std::path::Component;

    let p = Path::new(raw);
    if let Ok(canon) = std::fs::canonicalize(p) {
        return canon;
    }
    let mut resolved = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Prefix(pref) => resolved.push(pref.as_os_str()),
            Component::RootDir => resolved.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(seg) => {
                resolved.push(seg);
                if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = canon;
                }
            }
        }
    }
    resolved
}

fn canonical_component_is_prefix(root: &Path, path: &Path) -> bool {
    let mut root_comps = root.components();
    let mut path_comps = path.components();
    loop {
        match (root_comps.next(), path_comps.next()) {
            (None, _) => return true,
            (Some(_), None) => return false,
            (Some(Component::Normal(a)), Some(Component::Normal(b))) if a == b => continue,
            (Some(a), Some(b)) if a == b => continue,
            _ => return false,
        }
    }
}

fn closest_memory_project<'a>(
    projects: &'a [Project],
    device: &str,
    cwd: &Path,
) -> Option<(&'a Project, String)> {
    let flavor = OsFlavor::current();
    projects
        .iter()
        .filter(|project| {
            project.device_id == device
                && (project.enrollment == ProjectEnrollment::Enrolled || project.revision > 1)
        })
        .filter_map(|project| {
            let root = normalize_scope_path_for(&project.canonical_root, flavor);
            (is_absolute_scope_path(&root) && canonical_component_is_prefix(Path::new(&root), cwd))
                .then_some((project, root))
        })
        .max_by_key(|(_, root)| root.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(p: &str) -> MemoryScope {
        MemoryScope::Project(p.to_string())
    }

    #[test]
    fn global_always_matches() {
        for flavor in [OsFlavor::Macos, OsFlavor::Linux, OsFlavor::Windows] {
            assert!(scope_matches_cwd_for(&MemoryScope::Global, None, flavor));
            assert!(scope_matches_cwd_for(
                &MemoryScope::Global,
                Some("/x"),
                flavor
            ));
        }
    }

    #[test]
    fn exact_match_and_subdirectory_match() {
        let s = project("/repo/app");
        assert!(scope_matches_cwd_for(
            &s,
            Some("/repo/app"),
            OsFlavor::Linux
        ));
        assert!(scope_matches_cwd_for(
            &s,
            Some("/repo/app/src/lib"),
            OsFlavor::Linux
        ));
    }

    #[test]
    fn prefix_collision_does_not_match() {
        // 目录边界:repo 是 /foo/bar 的前缀字符串,但不是其子目录。
        let s = project("/foo/bar");
        assert!(!scope_matches_cwd_for(
            &s,
            Some("/foo/barbaz"),
            OsFlavor::Linux
        ));
        assert!(!scope_matches_cwd_for(&s, Some("/foo/ba"), OsFlavor::Linux));
    }

    #[test]
    fn dotdot_and_dot_segments_normalized() {
        // `/a/b/../c` 归一化到 `/a/c`;`./` 与 `//` 折叠。
        let s = project("/a/b/../c");
        assert!(scope_matches_cwd_for(&s, Some("/a/c"), OsFlavor::Linux));
        assert!(scope_matches_cwd_for(
            &s,
            Some("/a//c/./sub"),
            OsFlavor::Linux
        ));
    }

    #[test]
    fn trailing_slash_on_either_side_matches() {
        let s = project("/repo/app/");
        assert!(scope_matches_cwd_for(
            &s,
            Some("/repo/app"),
            OsFlavor::Linux
        ));
        let s2 = project("/repo/app");
        assert!(scope_matches_cwd_for(
            &s2,
            Some("/repo/app/"),
            OsFlavor::Linux
        ));
    }

    #[test]
    fn missing_or_blank_cwd_never_matches_project() {
        let s = project("/repo");
        assert!(!scope_matches_cwd_for(&s, None, OsFlavor::Linux));
        assert!(!scope_matches_cwd_for(&s, Some(""), OsFlavor::Linux));
        assert!(!scope_matches_cwd_for(&s, Some("   "), OsFlavor::Linux));
    }

    #[test]
    fn windows_backslash_and_case_insensitive() {
        let s = project("C:\\Repo\\App");
        assert!(scope_matches_cwd_for(
            &s,
            Some("c:/repo/app"),
            OsFlavor::Windows
        ));
        assert!(scope_matches_cwd_for(
            &s,
            Some("C:\\REPO\\app\\src"),
            OsFlavor::Windows
        ));
        assert!(!scope_matches_cwd_for(
            &s,
            Some("C:/repo/app2"),
            OsFlavor::Windows
        ));
        // 同一路径在 Linux 语义下大小写敏感。
        assert!(!scope_matches_cwd_for(
            &project("/Repo/App"),
            Some("/repo/app"),
            OsFlavor::Linux
        ));
    }

    #[test]
    fn windows_drive_root_cannot_escape() {
        // `C:/../x` 归一化仍落在 `C:/x` —— 盘符根不可被 `..` 弹掉。
        let s = project("C:/../repo");
        assert!(scope_matches_cwd_for(
            &s,
            Some("C:/repo"),
            OsFlavor::Windows
        ));
        let s = project("C:/repo");
        assert!(scope_matches_cwd_for(
            &s,
            Some("C:/../repo"),
            OsFlavor::Windows
        ));
    }

    #[test]
    fn relative_cwd_does_not_match_absolute_project() {
        let s = project("/repo/app");
        assert!(!scope_matches_cwd_for(
            &s,
            Some("repo/app"),
            OsFlavor::Linux
        ));
    }

    #[test]
    fn normalize_scope_maps_blank_or_relative_project_to_unbound() {
        assert_eq!(normalize_scope(&project("")), MemoryScope::Unbound);
        assert_eq!(normalize_scope(&project("   ")), MemoryScope::Unbound);
        assert_eq!(normalize_scope(&project("repo/app")), MemoryScope::Unbound);
        assert_eq!(normalize_scope(&MemoryScope::Unbound), MemoryScope::Unbound);
        // 绝对路径不受影响(Unix 形态;Windows 盘符形态见下)。
        assert_eq!(
            normalize_scope(&project("/repo/app")),
            MemoryScope::Project("/repo/app".to_string())
        );
    }

    #[test]
    fn scope_key_is_deterministic_and_leaks_no_paths() {
        assert_eq!(scope_key(&MemoryScope::Global), "explicit-global");
        assert_eq!(scope_key(&MemoryScope::Unbound), "unbound");
        let k = scope_key_for(&project("/Users/secret/my-repo"), OsFlavor::Linux);
        assert!(k.starts_with("project-"));
        assert!(!k.contains("secret"));
        assert!(!k.contains("my-repo"));
        assert_eq!(k.len(), "project-".len() + 16);
    }

    #[test]
    fn windows_verbatim_drive_unc_and_device_namespace_normalization() {
        assert_eq!(
            normalize_scope_path_for(
                r"\\?\C:\Windows\SystemTemp\.tmpVvOjPT\proj",
                OsFlavor::Windows
            ),
            "c:/windows/systemtemp/.tmpvvojpt/proj"
        );
        assert!(scope_matches_cwd_for(
            &project(r"\\?\C:\Repo\App"),
            Some(r"C:\repo\app\src"),
            OsFlavor::Windows
        ));
        assert_eq!(
            scope_key_for(&project(r"\\?\C:\Repo\App"), OsFlavor::Windows),
            scope_key_for(&project(r"c:/repo/app"), OsFlavor::Windows)
        );
        // UNC verbatim 与普通 UNC 等价，且 `..` 不得弹出 `server/share`。
        assert_eq!(
            normalize_scope_path_for(r"\\?\UNC\Server\Share\Repo\Sub\..\App", OsFlavor::Windows),
            "//server/share/repo/app"
        );
        assert_eq!(
            normalize_scope_path_for(r"\\server\share\..\..\repo", OsFlavor::Windows),
            "//server/share/repo"
        );
        assert_eq!(
            scope_key_for(&project(r"\\?\UNC\Server\Share\Repo"), OsFlavor::Windows),
            scope_key_for(&project(r"\\server\share\repo"), OsFlavor::Windows)
        );
        // 畸形 UNC 与设备命名空间必须 fail-closed（非绝对路径 → Unbound）。
        assert!(!is_absolute_scope_path(&normalize_scope_path_for(
            r"\\server",
            OsFlavor::Windows
        )));
        assert!(!is_absolute_scope_path(&normalize_scope_path_for(
            r"\\?\GLOBALROOT\Device\HarddiskVolume1",
            OsFlavor::Windows
        )));
        assert!(!is_absolute_scope_path(&normalize_scope_path_for(
            r"\\.\pipe\kaya",
            OsFlavor::Windows
        )));
        assert!(!is_absolute_scope_path(&normalize_scope_path_for(
            "  \\\\?\\GLOBALROOT\\Device\\HarddiskVolume1  ",
            OsFlavor::Windows
        )));
        assert!(!is_absolute_scope_path(&normalize_scope_path_for(
            "  \\\\.\\pipe\\kaya  ",
            OsFlavor::Windows
        )));
        assert_eq!(
            scope_key_for(
                &project(r"\\?\GLOBALROOT\Device\HarddiskVolume1"),
                OsFlavor::Windows
            ),
            UNBOUND_SCOPE_KEY
        );
    }

    #[test]
    fn expand_tilde_with_home_expands_only_tilde_prefix() {
        let home = Some("/home/u");
        assert_eq!(expand_tilde_with_home("~", home), "/home/u");
        assert_eq!(expand_tilde_with_home("~/x", home), "/home/u/x");
        // Windows 语义:`~\` 同样算 home 前缀。
        assert_eq!(expand_tilde_with_home("~\\x", home), "/home/u/x");
        assert_eq!(
            expand_tilde_with_home("~/a/b", Some("C:\\Users\\u")),
            "C:\\Users\\u/a/b"
        );
        // 非 `~` 前缀形态不展开。
        assert_eq!(expand_tilde_with_home("/x/~", home), "/x/~");
        assert_eq!(expand_tilde_with_home("~abc/x", home), "~abc/x");
        assert_eq!(expand_tilde_with_home("", home), "");
        // home 解析失败 → 原样返回(best-effort)。
        assert_eq!(expand_tilde_with_home("~/x", None), "~/x");
        assert_eq!(expand_tilde_with_home("~", None), "~");
    }

    #[test]
    fn path_traversal_past_nonexistent_segment_does_not_leak_into_enrolled_root() {
        let tmp = tempfile::tempdir().unwrap();
        let enrolled = tmp.path().join("enrolled");
        std::fs::create_dir_all(&enrolled).unwrap();
        let canon_tmp = std::fs::canonicalize(tmp.path()).unwrap();
        let canon_enrolled = std::fs::canonicalize(&enrolled).unwrap();

        let attack = enrolled
            .join("nonexistent")
            .join("..")
            .join("..")
            .join("etc")
            .join("passwd");
        let resolved_phys = resolve_path_preserving_symlinks(&attack.to_string_lossy());
        let expected_outside = canon_tmp.join("etc").join("passwd");
        assert_eq!(resolved_phys, expected_outside);
        assert!(!canonical_component_is_prefix(
            &canon_enrolled,
            &resolved_phys
        ));
    }

    #[test]
    fn unavailable_project_registry_access_fails_closed_for_project_scopes() {
        let unavailable = ProjectRegistryAccess::Unavailable("coordination_unavailable".into());
        // 指定的项目目录与真正未绑定的会话保持不同归属。
        assert_eq!(
            CallerScope::from_cwd_with_access(Some("/repo/secret"), &unavailable),
            CallerScope::UnverifiedProject("/repo/secret".into())
        );
        assert_eq!(
            CallerScope::from_cwd_with_access(None, &unavailable),
            CallerScope::Unbound
        );

        assert_eq!(
            CallerScope::from_cwd_with_access(
                Some("/repo/headless"),
                &ProjectRegistryAccess::ExplicitHeadless
            ),
            CallerScope::Project("/repo/headless".into())
        );
    }

    #[tokio::test]
    async fn enforced_registry_handoff_scope_and_deleted_project_subdir_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("coord.sqlite");
        let actor = crate::coordination::work_store::WorkStoreActor::spawn(db_path).unwrap();

        let unbound_dir = tmp.path().join("unbound-workspace");
        std::fs::create_dir_all(&unbound_dir).unwrap();
        let revoked_dir = tmp.path().join("revoked-project");
        std::fs::create_dir_all(&revoked_dir).unwrap();
        let mut revoked_proj =
            crate::coordination::project::metadata_only_project("dev-test", &revoked_dir).unwrap();
        revoked_proj.revision = 2;
        let expected_revoked_root =
            normalize_scope_path_for(&revoked_proj.canonical_root, OsFlavor::current());
        let registry = ProjectRegistry::from_snapshot(
            "dev-test".into(),
            actor.handle.clone(),
            vec![revoked_proj],
            Vec::new(),
        );

        let access = ProjectRegistryAccess::Enforced(registry);
        let unbound_caller = CallerScope::from_cwd_with_access(unbound_dir.to_str(), &access);
        assert_eq!(unbound_caller, CallerScope::Unbound);
        assert_eq!(
            unbound_caller.handoff_scope(unbound_dir.to_str()),
            Some(MemoryScope::Unbound),
            "真实存在的非项目目录应允许按 Unbound 交接可见上下文"
        );

        let missing_unbound = tmp.path().join("missing-unbound");
        assert_eq!(
            CallerScope::Unbound.handoff_scope(missing_unbound.to_str()),
            None,
            "不存在的非项目目录必须 fail-closed 拒绝交接"
        );

        let deleted_revoked_subdir = revoked_dir.join("deleted-subdir");
        let revoked_caller =
            CallerScope::from_cwd_with_access(deleted_revoked_subdir.to_str(), &access);
        assert_eq!(
            revoked_caller,
            CallerScope::UnverifiedProject(expected_revoked_root)
        );
        assert_eq!(
            revoked_caller.handoff_scope(deleted_revoked_subdir.to_str()),
            None
        );
        let _ = actor.shutdown().await;
    }

    #[tokio::test]
    async fn codex_permit_tracks_its_own_grant_even_while_another_agent_remains() {
        use crate::coordination::{capabilities::ProjectAccessGrant, work_store::WorkStoreActor};
        let tmp = tempfile::tempdir().unwrap();
        let actor = WorkStoreActor::spawn(tmp.path().join("projects.sqlite")).unwrap();
        let registry = ProjectRegistry::new("dev-test".into(), actor.handle.clone());
        let root = tmp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let meta = registry.ensure_metadata_only(&root).await.unwrap();
        let grant = |agent: &str| ProjectAccessGrant {
            project_id: meta.project_id.clone(),
            agent_id: agent.into(),
            include_user_config: false,
            user_roots: vec![],
            extra_roots: vec![],
            granted_at: chrono::Utc::now(),
            revision: 0,
        };
        let scope = normalize_scope(&MemoryScope::Project(meta.canonical_root.clone()));
        let permit =
            || ProjectHandoffPermit::capture(&registry, root.to_str().unwrap(), &scope).unwrap();
        let (project, _) = actor
            .handle
            .set_project_access(meta.revision, None, grant("claude-code"))
            .await
            .unwrap();
        let (project, codex) = actor
            .handle
            .set_project_access(project.revision, None, grant("codex"))
            .await
            .unwrap();
        registry.apply_project(project.clone(), None);
        let original = permit();
        assert_eq!(original.with_system_project_submission(|| 1), Some(1));
        let revoked = actor
            .handle
            .revoke_project_access(
                project.project_id.clone(),
                "codex".into(),
                project.revision,
                codex.revision,
            )
            .await
            .unwrap();
        assert_eq!(revoked.enrollment, ProjectEnrollment::Enrolled);
        // 另一个实例提交撤权，本进程仍在使用原快照。
        assert!(original.with_current_system_project(|| ()).is_none());
        assert!(original.with_system_project_submission(|| ()).is_none());
        registry.apply_project(revoked.clone(), None);
        assert!(permit().with_current_system_project(|| ()).is_none());
        assert!(permit().with_system_project_submission(|| ()).is_none());
        let (renewed, _) = actor
            .handle
            .set_project_access(revoked.revision, None, grant("codex"))
            .await
            .unwrap();
        registry.apply_project(renewed, None);
        assert!(original.with_current_system_project(|| ()).is_none());
        assert!(original.with_system_project_submission(|| ()).is_none());
        let renewed = permit();
        assert!(renewed.with_system_project_submission(|| ()).is_some());
        #[cfg(unix)]
        {
            std::fs::rename(&root, tmp.path().join("old-repo")).unwrap();
            std::fs::create_dir(&root).unwrap();
            assert!(renewed.with_current_system_project(|| ()).is_none());
            assert!(renewed.with_system_project_submission(|| ()).is_none());
        }
        let _ = actor.shutdown().await;
    }
}
