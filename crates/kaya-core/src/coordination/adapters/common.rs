use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use cap_std::{ambient_authority, fs::Dir};
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::coordination::capabilities::{
    stable_hash, AuthorizedRoot, AuthorizedRootKind, CapabilityAction, CapabilityDefinition,
    CapabilityInvocation, CapabilityKind, CapabilityRestrictions, CapabilityScanOutcome,
    CapabilityScope, CapabilitySnapshot, CapabilitySnapshotState, CapabilitySource, DeclaredConfig,
    DiscoveredProject, ModelCapabilityRequirement, ProjectAccessGrant, ProjectEdge, ScanDiagnostic,
};
use crate::coordination::model::{Fact, FactConfidence, Project};

pub const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 256;
const MAX_SCAN_DEPTH: usize = 4;

#[derive(Debug, Clone, Copy)]
pub struct ScanIssue {
    pub code: &'static str,
}

impl ScanIssue {
    fn new(code: &'static str) -> Self {
        Self { code }
    }
}

pub struct RootReader {
    root_id: String,
    dir: Dir,
    file_name: Option<String>,
    identity: RootIdentity,
    // 固定最初对象的寿命，避免 Windows 删除 / 换名后复用文件索引。
    #[cfg(windows)]
    _anchor: std::fs::File,
}

impl std::fmt::Debug for RootReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootReader")
            .field("root_id", &self.root_id)
            .finish_non_exhaustive()
    }
}

/// 通过父目录句柄打开根：cap-std 会拒绝逃出父目录的符号链接；随后再用
/// inode 身份复核，避免“检查后被换成同目录内另一个条目”的窗口。
fn open_beneath(canonical: &Path) -> Result<Dir, ScanIssue> {
    let Some(parent) = canonical.parent() else {
        return Dir::open_ambient_dir(canonical, ambient_authority())
            .map_err(|_| ScanIssue::new("root_not_readable"));
    };
    let Some(name) = canonical.file_name() else {
        return Dir::open_ambient_dir(canonical, ambient_authority())
            .map_err(|_| ScanIssue::new("root_not_readable"));
    };
    let parent = Dir::open_ambient_dir(parent, ambient_authority())
        .map_err(|_| ScanIssue::new("root_not_readable"))?;
    parent
        .open_dir(name)
        .map_err(|_| ScanIssue::new("root_not_readable"))
}

#[derive(Clone, PartialEq, Eq)]
enum RootIdentity {
    #[cfg(unix)]
    DevIno { dev: u64, ino: u64 },
    #[cfg(windows)]
    VolumeFileIndex { volume: u32, index: u64 },
    #[cfg(not(any(unix, windows)))]
    Canonical(PathBuf),
}

impl RootIdentity {
    #[cfg(not(windows))]
    fn from_metadata(metadata: &std::fs::Metadata, canonical: &Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let identity = Self::DevIno {
                dev: metadata.dev(),
                ino: metadata.ino(),
            };
            let _ = canonical;
            identity
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Self::Canonical(canonical.to_path_buf())
        }
    }

    fn matches_dir(&self, dir: &Dir) -> bool {
        match self {
            #[cfg(unix)]
            Self::DevIno { dev, ino } => {
                use std::os::fd::AsRawFd;
                fstat_identity(dir.as_raw_fd()) == Some((*dev, *ino))
            }
            #[cfg(windows)]
            Self::VolumeFileIndex { volume, index } => {
                use std::os::windows::io::AsRawHandle;
                windows_handle_identity(dir.as_raw_handle()) == Some((*volume, *index))
            }
            #[cfg(not(any(unix, windows)))]
            Self::Canonical(path) => dir
                .canonicalize(".")
                .map(|current| current == *path)
                .unwrap_or(false),
        }
    }

    fn matches_file(&self, file: &cap_std::fs::File) -> bool {
        match self {
            #[cfg(unix)]
            Self::DevIno { dev, ino } => {
                use std::os::fd::AsRawFd;
                fstat_identity(file.as_raw_fd()) == Some((*dev, *ino))
            }
            #[cfg(windows)]
            Self::VolumeFileIndex { volume, index } => {
                use std::os::windows::io::AsRawHandle;
                windows_handle_identity(file.as_raw_handle()) == Some((*volume, *index))
            }
            #[cfg(not(any(unix, windows)))]
            Self::Canonical(_) => true,
        }
    }
}

#[cfg(unix)]
fn fstat_identity(fd: std::os::fd::RawFd) -> Option<(u64, u64)> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        None
    } else {
        Some((stat.st_dev as u64, stat.st_ino as u64))
    }
}

#[cfg(windows)]
fn windows_handle_identity(handle: std::os::windows::raw::HANDLE) -> Option<(u32, u64)> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok == 0 || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return None;
    }
    Some((
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

#[cfg(windows)]
fn windows_root_anchor(
    path: &Path,
) -> Result<(std::fs::File, std::fs::Metadata, RootIdentity), ScanIssue> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES,
    };
    // 必须先于 canonicalize / 后续 cap-std open：OPEN_REPARSE_POINT 不跟随
    // 最后一段链接，BACKUP_SEMANTICS 同时支持目录；只请求元数据权限。
    let anchor = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|_| ScanIssue::new("root_not_readable"))?;
    let metadata = anchor
        .metadata()
        .map_err(|_| ScanIssue::new("root_not_readable"))?;
    // junction 等非 symlink reparse point 同样不能成为授权根。
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(ScanIssue::new("root_symlink"));
    }
    let (volume, index) = windows_handle_identity(anchor.as_raw_handle())
        .ok_or_else(|| ScanIssue::new("root_not_readable"))?;
    Ok((
        anchor,
        metadata,
        RootIdentity::VolumeFileIndex { volume, index },
    ))
}

#[cfg(unix)]
fn unix_no_follow_anchor(path: &Path) -> Result<std::fs::File, ScanIssue> {
    use std::os::unix::fs::OpenOptionsExt;
    // 只用于 fstat，不读取正文；NONBLOCK 避免检查后被换成 FIFO 时阻塞。
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| ScanIssue::new("root_not_readable"))
}

fn open_scan_file(dir: &Dir, relative: &str) -> std::io::Result<cap_std::fs::File> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        // 类型检查必须基于已打开句柄；先非阻塞打开，避免 FIFO 在检查前
        // 永久等待 writer，并让同 key 的扫描 / 撤权锁无法收口。
        options.custom_flags(libc::O_NONBLOCK);
    }
    // 仍通过原 Dir 的能力范围解析路径，不退回 ambient / 裸路径 open。
    dir.open_with(relative, &options)
}

/// 授权登记只验证元数据，规范化前后必须仍是同一个 no-follow 根对象。
/// 不能先把换入的链接 canonicalize 成目标，再将目标当作用户原来授权的根。
pub(crate) fn canonical_authorized_root(root: &AuthorizedRoot) -> Result<PathBuf, ScanIssue> {
    canonical_authorized_root_checked(root, || {})
}

fn canonical_authorized_root_checked(
    root: &AuthorizedRoot,
    after_anchor: impl FnOnce(),
) -> Result<PathBuf, ScanIssue> {
    #[cfg(windows)]
    let (_anchor, metadata, identity) = windows_root_anchor(&root.path)?;
    #[cfg(not(windows))]
    let metadata =
        std::fs::symlink_metadata(&root.path).map_err(|_| ScanIssue::new("root_not_readable"))?;
    if metadata.file_type().is_symlink() {
        return Err(ScanIssue::new("root_symlink"));
    }
    match root.kind {
        AuthorizedRootKind::Directory if !metadata.is_dir() => {
            return Err(ScanIssue::new("root_not_directory"));
        }
        AuthorizedRootKind::File if !metadata.is_file() => {
            return Err(ScanIssue::new("root_not_file"));
        }
        _ => {}
    }
    #[cfg(not(windows))]
    let identity = RootIdentity::from_metadata(&metadata, &root.path);
    #[cfg(unix)]
    let _anchor = {
        use std::os::fd::AsRawFd;
        let anchor = unix_no_follow_anchor(&root.path)?;
        let RootIdentity::DevIno { dev, ino } = &identity;
        if fstat_identity(anchor.as_raw_fd()) != Some((*dev, *ino)) {
            return Err(ScanIssue::new("root_changed"));
        }
        anchor
    };
    after_anchor();
    let canonical = root
        .path
        .canonicalize()
        .map_err(|_| ScanIssue::new("root_not_readable"))?;
    #[cfg(windows)]
    let (_canonical_anchor, _, current_identity) = windows_root_anchor(&canonical)?;
    #[cfg(unix)]
    let (_canonical_anchor, current_identity) = {
        let anchor = unix_no_follow_anchor(&canonical)?;
        let current = anchor
            .metadata()
            .map_err(|_| ScanIssue::new("root_not_readable"))?;
        let current_identity = RootIdentity::from_metadata(&current, &canonical);
        (anchor, current_identity)
    };
    #[cfg(not(any(unix, windows)))]
    let current_identity = RootIdentity::Canonical(canonical.clone());
    if identity != current_identity {
        return Err(ScanIssue::new("root_changed"));
    }
    Ok(canonical)
}

impl RootReader {
    pub fn open(root: &AuthorizedRoot) -> Result<Self, ScanIssue> {
        Self::open_checked(root, || {})
    }

    fn open_checked(root: &AuthorizedRoot, after_check: impl FnOnce()) -> Result<Self, ScanIssue> {
        let requested = &root.path;
        // Unix 以最初 lstat 的 dev/ino 为锚；Windows 先持有 no-follow
        // 句柄，文件与目录均不得用随后打开的对象自证为授权根。
        #[cfg(windows)]
        let (anchor, lstat, identity) = windows_root_anchor(requested)?;
        #[cfg(not(windows))]
        let lstat = std::fs::symlink_metadata(requested)
            .map_err(|_| ScanIssue::new("root_not_readable"))?;
        if lstat.file_type().is_symlink() {
            return Err(ScanIssue::new("root_symlink"));
        }
        let canonical = requested
            .canonicalize()
            .map_err(|_| ScanIssue::new("root_not_readable"))?;
        after_check();
        #[cfg(not(windows))]
        let identity = RootIdentity::from_metadata(&lstat, &canonical);
        match root.kind {
            AuthorizedRootKind::Directory => {
                if !lstat.is_dir() {
                    return Err(ScanIssue::new("root_not_directory"));
                }
                let dir = open_beneath(&canonical)?;
                if !identity.matches_dir(&dir) {
                    return Err(ScanIssue::new("root_changed"));
                }
                Ok(Self {
                    root_id: root.root_id.clone(),
                    dir,
                    file_name: None,
                    identity,
                    #[cfg(windows)]
                    _anchor: anchor,
                })
            }
            AuthorizedRootKind::File => {
                if !lstat.is_file() {
                    return Err(ScanIssue::new("root_not_file"));
                }
                let parent = canonical
                    .parent()
                    .ok_or_else(|| ScanIssue::new("root_not_readable"))?;
                let file_name = canonical
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
                    .ok_or_else(|| ScanIssue::new("root_not_readable"))?;
                let dir = Dir::open_ambient_dir(parent, ambient_authority())
                    .map_err(|_| ScanIssue::new("root_not_readable"))?;
                let file = open_scan_file(&dir, &file_name)
                    .map_err(|_| ScanIssue::new("root_not_readable"))?;
                if !identity.matches_file(&file) {
                    return Err(ScanIssue::new("root_changed"));
                }
                Ok(Self {
                    root_id: root.root_id.clone(),
                    dir,
                    file_name: Some(file_name),
                    identity,
                    #[cfg(windows)]
                    _anchor: anchor,
                })
            }
        }
    }

    pub fn project(project: &Project) -> Result<Self, ScanIssue> {
        Self::open(&AuthorizedRoot {
            root_id: "project".into(),
            path: PathBuf::from(&project.canonical_root),
            kind: AuthorizedRootKind::Directory,
        })
    }

    pub fn root_id(&self) -> &str {
        &self.root_id
    }

    pub fn is_dir(&self, relative: &str) -> bool {
        self.file_name.is_none()
            && self
                .dir
                .metadata(relative)
                .map(|metadata| metadata.is_dir())
                .unwrap_or(false)
    }

    pub fn directory_names(&self, relative: &str) -> Result<Vec<String>, ScanIssue> {
        if self.file_name.is_some() {
            return Err(ScanIssue::new("path_not_authorized"));
        }
        let entries = match self.dir.read_dir(relative) {
            Ok(entries) => entries,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && self.optional_path_is_absent(relative) =>
            {
                return Ok(vec![])
            }
            Err(_) => return Err(ScanIssue::new("directory_read_failed")),
        };
        let mut visited = 0;
        let mut issue = None;
        let names = collect_directory_names(entries, |entry| {
            visited += 1;
            let name = (|| {
                let entry = entry.map_err(|_| ScanIssue::new("directory_entry_failed"))?;
                let kind = entry
                    .file_type()
                    .map_err(|_| ScanIssue::new("directory_entry_failed"))?;
                if !kind.is_dir() && !kind.is_symlink() {
                    return Ok(None);
                }
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| ScanIssue::new("directory_entry_failed"))?;
                // 只通过原授权 Dir 解析链接；根内合法链接可读，逃逸 / 悬空才是失败。
                if kind.is_symlink()
                    && !self
                        .dir
                        .metadata(join_relative(relative, &name))
                        .map_err(|_| ScanIssue::new("directory_entry_failed"))?
                        .is_dir()
                {
                    return Ok(None);
                }
                Ok(Some(name))
            })();
            match name {
                Ok(name) => name,
                Err(error) => {
                    issue = Some(error);
                    None
                }
            }
        });
        if let Some(issue) = issue {
            return Err(issue);
        }
        // 不再读取第 257 项；到达预算时无法证明枚举完整，不能发布 Ready。
        if visited == MAX_DIRECTORY_ENTRIES {
            return Err(ScanIssue::new("scan_limit_exceeded"));
        }
        Ok(names)
    }

    /// NotFound 可能来自悬空的祖先链接；必须确认最近的现存祖先确实是可读目录，
    /// 才能把整条可选路径判为缺省。metadata 仍受原 cap-std 根约束。
    fn optional_path_is_absent(&self, relative: &str) -> bool {
        let relative = Path::new(relative);
        for ancestor in relative.ancestors() {
            if ancestor.as_os_str().is_empty() {
                return true;
            }
            match self.dir.symlink_metadata(ancestor) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Ok(_) if ancestor == relative => return false,
                Ok(_) => {
                    return self
                        .dir
                        .metadata(ancestor)
                        .is_ok_and(|target| target.is_dir());
                }
                Err(_) => return false,
            }
        }
        true
    }

    pub fn read(&self, relative: &str) -> Result<Option<ScannedFile>, ScanIssue> {
        if self.file_name.as_ref().is_some_and(|name| name != relative) {
            return Err(ScanIssue::new("path_not_authorized"));
        }
        let mut file = match open_scan_file(&self.dir, relative) {
            Ok(file) => file,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && self.optional_path_is_absent(relative) =>
            {
                return Ok(None)
            }
            Err(_) => return Err(ScanIssue::new("read_failed")),
        };
        // 文件根（例如 ~/.claude.json）每次按名字重开：cap-std 的沙箱是父目录，
        // 父目录内指向别处的符号链接会被跟随，因此必须逐次复核 inode 身份。
        if self.file_name.is_some() && !self.identity.matches_file(&file) {
            return Err(ScanIssue::new("root_changed"));
        }
        if !file
            .metadata()
            .map_err(|_| ScanIssue::new("read_failed"))?
            .is_file()
        {
            return Err(ScanIssue::new("not_regular_file"));
        }
        let mut bytes = Vec::new();
        file.by_ref()
            .take((MAX_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| ScanIssue::new("read_failed"))?;
        if bytes.len() > MAX_FILE_BYTES {
            return Err(ScanIssue::new("file_too_large"));
        }
        let hash = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let text = String::from_utf8(bytes).map_err(|_| ScanIssue::new("non_utf8_file"))?;
        Ok(Some(ScannedFile {
            text,
            source: CapabilitySource {
                root_id: self.root_id.clone(),
                relative_path: relative.to_owned(),
                content_hash: hash,
            },
        }))
    }

    pub fn markdown_files(
        &self,
        relative: &str,
        recursive: bool,
        builder: &mut ScanBuilder,
    ) -> Vec<ScannedFile> {
        let mut files = Vec::new();
        let mut pending = vec![(relative.to_owned(), 0usize)];
        let mut visited = 0usize;
        while let Some((directory, depth)) = pending.pop() {
            if depth > MAX_SCAN_DEPTH || visited >= MAX_DIRECTORY_ENTRIES {
                builder.scan_failure("scan_limit_exceeded");
                continue;
            }
            let entries = match self.dir.read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // 仅初始可选目录缺省可以忽略；已枚举条目消失属于不完整扫描。
                    if depth > 0 || !self.optional_path_is_absent(&directory) {
                        builder.scan_failure("directory_read_failed");
                    }
                    continue;
                }
                Err(_) => {
                    builder.scan_failure("directory_read_failed");
                    continue;
                }
            };
            for entry in entries.take(MAX_DIRECTORY_ENTRIES.saturating_sub(visited)) {
                visited += 1;
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(_) => {
                        builder.scan_failure("directory_entry_failed");
                        continue;
                    }
                };
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else {
                    builder.scan_failure("directory_entry_failed");
                    continue;
                };
                let path = join_relative(&directory, name);
                let file_type = match entry.file_type() {
                    Ok(kind) => kind,
                    Err(_) => {
                        builder.scan_failure("directory_entry_failed");
                        continue;
                    }
                };
                let file_type = if file_type.is_symlink() {
                    match self.dir.metadata(&path) {
                        Ok(metadata) => metadata.file_type(),
                        Err(_) => {
                            builder.scan_failure("read_failed");
                            continue;
                        }
                    }
                } else {
                    file_type
                };
                if file_type.is_dir() {
                    if recursive {
                        pending.push((path, depth + 1));
                    }
                    continue;
                }
                if !name.to_lowercase().ends_with(".md") {
                    continue;
                }
                // 统一经非阻塞句柄读取并检查类型，特殊文件与超限文件不能被静默跳过。
                match self.read(&path) {
                    Ok(Some(file)) => files.push(file),
                    Ok(None) => builder.scan_failure("read_failed"),
                    Err(error) => builder.scan_failure(error.code),
                }
            }
            if visited == MAX_DIRECTORY_ENTRIES {
                builder.scan_failure("scan_limit_exceeded");
            }
        }
        files.sort_by(|left, right| left.source.relative_path.cmp(&right.source.relative_path));
        files
    }
}

fn collect_directory_names<T>(
    entries: impl IntoIterator<Item = T>,
    name: impl FnMut(T) -> Option<String>,
) -> Vec<String> {
    // 预算计算实际尝试次数，错误和非目录条目也消耗预算；先限流再分配和排序。
    let mut names = entries
        .into_iter()
        .take(MAX_DIRECTORY_ENTRIES)
        .filter_map(name)
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub text: String,
    pub source: CapabilitySource,
}

impl ScannedFile {
    pub fn json(&self) -> Result<Value, ScanIssue> {
        serde_json::from_str(&self.text).map_err(|_| ScanIssue::new("invalid_json"))
    }

    pub fn jsonc(&self) -> Result<Value, ScanIssue> {
        serde_json::from_str(&strip_jsonc(&self.text)).map_err(|_| ScanIssue::new("invalid_jsonc"))
    }

    pub fn toml(&self) -> Result<toml::Table, ScanIssue> {
        toml::from_str(&self.text).map_err(|_| ScanIssue::new("invalid_toml"))
    }
}

pub struct ScanBuilder {
    pub project: Project,
    pub grant: ProjectAccessGrant,
    pub now: DateTime<Utc>,
    pub stale_after: DateTime<Utc>,
    pub definitions: Vec<CapabilityDefinition>,
    pub declared: DeclaredConfig,
    pub edges: Vec<ProjectEdge>,
    pub diagnostics: Vec<ScanDiagnostic>,
    pub discovered_projects: Vec<DiscoveredProject>,
    pub root_kind: Option<crate::coordination::model::ProjectKind>,
    scan_incomplete: bool,
}

impl ScanBuilder {
    pub fn new(project: Project, grant: ProjectAccessGrant, now: DateTime<Utc>) -> Self {
        Self {
            project,
            grant,
            now,
            stale_after: now + Duration::minutes(15),
            definitions: vec![],
            declared: DeclaredConfig::default(),
            edges: vec![],
            diagnostics: vec![],
            discovered_projects: vec![],
            root_kind: None,
            scan_incomplete: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn definition(
        &mut self,
        kind: CapabilityKind,
        name: &str,
        scope: CapabilityScope,
        invocation: CapabilityInvocation,
        enabled: bool,
        restrictions: CapabilityRestrictions,
        source: CapabilitySource,
    ) {
        let Some(name) = clean(name, 256) else {
            self.diagnostic("invalid_capability_name");
            return;
        };
        let Some(source) = clean_source(&source) else {
            self.diagnostic("invalid_capability_source");
            return;
        };
        let definition_id = stable_hash(&(
            &self.project.project_id,
            &self.grant.agent_id,
            kind,
            &name,
            scope,
            &source.root_id,
            &source.relative_path,
        ));
        self.definitions.push(CapabilityDefinition {
            definition_id: format!("cap_{}", &definition_id[..32]),
            agent_id: self.grant.agent_id.clone(),
            project_id: Some(self.project.project_id.clone()),
            kind,
            name,
            scope,
            invocation,
            enabled,
            restrictions,
            source,
            observed_at: self.now,
            conflict: None,
        });
    }

    pub fn declared(&mut self, field: &str, value: &str, source: &CapabilitySource) {
        self.declared_in_profile(None, field, value, source);
    }

    pub fn declared_in_profile(
        &mut self,
        profile: Option<&str>,
        field: &str,
        value: &str,
        source: &CapabilitySource,
    ) {
        let Some(value) = clean(value, 512) else {
            self.diagnostic("invalid_declared_value");
            return;
        };
        let Some(source) = clean_source(source) else {
            self.diagnostic("invalid_capability_source");
            return;
        };
        let fact = Fact {
            value,
            source: format!("{}:{}", source.root_id, source.relative_path),
            observed_at: self.now,
            generation: None,
            confidence: FactConfidence::Declared,
            stale_after: Some(self.stale_after),
        };
        if let Some(profile) = profile {
            self.declared
                .profiles
                .entry(profile.to_owned())
                .or_default()
                .insert(field.to_owned(), fact);
        } else {
            self.declared.fields.insert(field.to_owned(), fact);
        }
    }

    /// 可选文件确实不存在时正常跳过；读取失败必须保留诊断并撤回可执行状态。
    pub fn read(&mut self, reader: &RootReader, path: &str) -> Option<ScannedFile> {
        match reader.read(path) {
            Ok(file) => file,
            Err(error) => {
                self.scan_failure(error.code);
                None
            }
        }
    }

    pub fn scan_failure(&mut self, code: &str) {
        self.scan_incomplete = true;
        self.diagnostic(code);
    }

    pub fn scan_failure_at(&mut self, code: &str, source: CapabilitySource) {
        self.scan_incomplete = true;
        self.diagnostic_at(code, source);
    }

    pub fn diagnostic(&mut self, code: &str) {
        self.diagnostics.push(ScanDiagnostic {
            code: code.to_owned(),
            source: None,
        });
    }

    pub fn diagnostic_at(&mut self, code: &str, source: CapabilitySource) {
        let source = clean_source(&source);
        self.diagnostics.push(ScanDiagnostic {
            code: code.to_owned(),
            source,
        });
    }

    pub fn finish(mut self) -> CapabilityScanOutcome {
        self.definitions.sort_by(|left, right| {
            (&left.kind, &left.name, &left.scope, &left.definition_id).cmp(&(
                &right.kind,
                &right.name,
                &right.scope,
                &right.definition_id,
            ))
        });
        self.definitions.truncate(256);
        self.edges.sort_by(|left, right| {
            (
                &left.from_project,
                &left.to_project,
                &left.kind,
                &left.source,
            )
                .cmp(&(
                    &right.from_project,
                    &right.to_project,
                    &right.kind,
                    &right.source,
                ))
        });
        self.edges.truncate(256);
        self.diagnostics
            .sort_by(|left, right| left.code.cmp(&right.code));
        self.diagnostics.truncate(64);
        self.discovered_projects
            .sort_by(|left, right| left.project.project_id.cmp(&right.project.project_id));
        self.discovered_projects.truncate(256);
        let mut snapshot = CapabilitySnapshot {
            project_id: self.project.project_id,
            agent_id: self.grant.agent_id,
            revision: 0,
            content_hash: String::new(),
            definitions: self.definitions,
            declared: self.declared,
            edges: self.edges,
            observed_at: self.now,
            stale_after: self.stale_after,
            last_attempt_at: self.now,
            state: if self.scan_incomplete {
                CapabilitySnapshotState::Degraded
            } else {
                CapabilitySnapshotState::Ready
            },
            diagnostics: self.diagnostics,
        };
        snapshot.refresh_content_hash();
        CapabilityScanOutcome {
            snapshot,
            discovered_projects: self.discovered_projects,
            root_kind: self.root_kind,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum OverrideMode {
    UnknownOnDuplicate,
    Unique,
    ScopePriority,
}

pub fn resolve_overrides(
    definitions: Vec<CapabilityDefinition>,
    mode: OverrideMode,
    priority: impl Fn(CapabilityScope) -> u8,
) -> Vec<CapabilityDefinition> {
    resolve_overrides_by_name(definitions, mode, priority, |name| name.to_owned())
}

pub fn resolve_overrides_by_name(
    definitions: Vec<CapabilityDefinition>,
    mode: OverrideMode,
    priority: impl Fn(CapabilityScope) -> u8,
    name_key: impl Fn(&str) -> String,
) -> Vec<CapabilityDefinition> {
    let mut groups = BTreeMap::<(CapabilityKind, String), Vec<CapabilityDefinition>>::new();
    for definition in definitions {
        groups
            .entry((definition.kind, name_key(&definition.name)))
            .or_default()
            .push(definition);
    }
    let mut resolved = Vec::new();
    for (_, mut group) in groups {
        match mode {
            OverrideMode::UnknownOnDuplicate if group.len() > 1 => {
                for definition in &mut group {
                    definition.conflict = Some("scope_precedence_unknown".into());
                }
                resolved.extend(group);
            }
            OverrideMode::Unique if group.len() > 1 => {
                for definition in &mut group {
                    definition.conflict = Some("duplicate_definition".into());
                }
                resolved.extend(group);
            }
            OverrideMode::ScopePriority if group.len() > 1 => {
                let highest = group
                    .iter()
                    .map(|item| priority(item.scope))
                    .max()
                    .unwrap_or(0);
                let mut top: Vec<_> = group
                    .into_iter()
                    .filter(|item| priority(item.scope) == highest)
                    .collect();
                if top.len() == 1 {
                    resolved.extend(top);
                } else {
                    for definition in &mut top {
                        definition.conflict = Some("scope_precedence_unknown".into());
                    }
                    resolved.extend(top);
                }
            }
            _ => resolved.extend(group),
        }
    }
    resolved
}

pub fn tool_restrictions(
    allowed: Option<Vec<String>>,
    disallowed: Option<Vec<String>>,
) -> CapabilityRestrictions {
    let mut restrictions = CapabilityRestrictions::default();
    let denied = disallowed
        .unwrap_or_default()
        .into_iter()
        .collect::<BTreeSet<_>>();
    match allowed {
        Some(tools) => {
            if !tools.is_empty() {
                restrictions
                    .model_capabilities
                    .insert(ModelCapabilityRequirement::ToolUse);
            }
            for tool in tools {
                if denied.contains(&tool) {
                    continue;
                }
                let base = tool.split('(').next().unwrap_or(&tool).trim();
                let action = match base {
                    "Read" | "Glob" | "Grep" | "LS" | "list_dir" | "terminal_read" => {
                        Some(CapabilityAction::Read)
                    }
                    "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "write" | "edit" => {
                        Some(CapabilityAction::Write)
                    }
                    "Bash" | "Shell" | "run_shell" | "execute" => Some(CapabilityAction::Execute),
                    "WebFetch" | "WebSearch" | "web_fetch" | "web_search" => {
                        Some(CapabilityAction::Network)
                    }
                    _ => None,
                };
                if let Some(action) = action {
                    restrictions.actions.insert(action);
                } else {
                    restrictions.unknown = true;
                }
            }
        }
        None if !denied.is_empty() => restrictions.unknown = true,
        None => {}
    }
    restrictions
}

pub fn clean_source(source: &CapabilitySource) -> Option<CapabilitySource> {
    let path = Path::new(&source.relative_path);
    if source.content_hash.len() != 64
        || !source.content_hash.chars().all(|c| c.is_ascii_hexdigit())
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(CapabilitySource {
        root_id: clean(&source.root_id, 128)?,
        relative_path: clean(&source.relative_path, 1024)?,
        content_hash: source.content_hash.clone(),
    })
}

pub fn clean(value: &str, max_bytes: usize) -> Option<String> {
    crate::coordination::model::clean_metadata(value, max_bytes)
}

pub struct Frontmatter {
    pub fields: BTreeMap<String, String>,
    pub valid: bool,
}

impl Frontmatter {
    pub fn string(&self, key: &str) -> Option<String> {
        self.fields.get(key).and_then(|value| scalar_string(value))
    }

    pub fn bool(&self, key: &str) -> Option<bool> {
        let value = self.fields.get(key)?.trim();
        // YAML plain scalar 的注释须由空格或 tab 分隔；引号包围的值仍是字符串。
        let value = match value.split_once('#') {
            Some((scalar, _)) if scalar.ends_with([' ', '\t']) => scalar.trim_end(),
            _ => value,
        };
        match value {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    }

    pub fn strings(&self, key: &str) -> Option<Vec<String>> {
        let value = self.fields.get(key)?;
        if value.starts_with('[') && value.ends_with(']') {
            let inner = &value[1..value.len() - 1];
            if inner.trim().is_empty() {
                return Some(vec![]);
            }
            return Some(inner.split(',').filter_map(scalar_string).collect());
        }
        Some(
            value
                .split(|character: char| character == ',' || character.is_whitespace())
                .filter(|part| !part.is_empty())
                .filter_map(scalar_string)
                .collect(),
        )
    }

    // 缺失可沿用默认值；存在但不可解析或别名相互冲突，调用方只能投影 unknown。
    pub fn bool_aliases(&self, keys: &[&str]) -> Result<Option<bool>, ScanIssue> {
        let mut selected = None;
        for key in keys {
            if self.fields.contains_key(*key) {
                let value = self
                    .bool(key)
                    .ok_or_else(|| ScanIssue::new("invalid_boolean_flag"))?;
                if selected.is_some_and(|previous| previous != value) {
                    return Err(ScanIssue::new("conflicting_boolean_flags"));
                }
                selected = Some(value);
            }
        }
        Ok(selected)
    }
}

pub fn frontmatter(text: &str) -> Frontmatter {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Frontmatter {
            fields: BTreeMap::new(),
            valid: false,
        };
    }
    let mut fields = BTreeMap::new();
    let mut valid = true;
    let mut last_key: Option<String> = None;
    for line in lines {
        if line.trim() == "---" {
            return Frontmatter { fields, valid };
        }
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if let (Some(key), Some(item)) = (&last_key, line.trim().strip_prefix("- ")) {
                let entry = fields.entry(key.clone()).or_default();
                if entry.is_empty() {
                    *entry = "[]".into();
                }
                if entry.starts_with('[') && entry.ends_with(']') {
                    let item = item.trim();
                    entry.truncate(entry.len() - 1);
                    if entry.len() > 1 {
                        entry.push(',');
                    }
                    entry.push_str(item);
                    entry.push(']');
                }
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            valid = false;
            continue;
        };
        let key = key.trim();
        if key.is_empty() || fields.contains_key(key) {
            valid = false;
            continue;
        }
        fields.insert(key.to_owned(), value.trim().to_owned());
        last_key = Some(key.to_owned());
    }
    Frontmatter {
        fields,
        valid: false,
    }
}

fn scalar_string(value: &str) -> Option<String> {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        return serde_json::from_str(value).ok();
    }
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return Some(value[1..value.len() - 1].replace("''", "'"));
    }
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

pub fn strip_jsonc(text: &str) -> String {
    // 先以空白代替注释，避免把 tr/*...*/ue 等非法 token 拼成合法值。
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(character) = chars.next() {
        if in_string {
            output.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        match character {
            '"' => {
                in_string = true;
                output.push(character);
            }
            '/' if chars.peek() == Some(&'/') => {
                chars.next();
                output.push(' ');
                for next in chars.by_ref() {
                    if matches!(next, '\n' | '\r') {
                        output.push(next);
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                output.push(' ');
                let mut closed = false;
                while let Some(next) = chars.next() {
                    if next == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        closed = true;
                        break;
                    }
                    if matches!(next, '\n' | '\r') {
                        output.push(next);
                    }
                }
                if !closed {
                    return text.to_owned();
                }
            }
            _ => output.push(character),
        }
    }
    if in_string {
        return text.to_owned();
    }

    // 注释消除后仅跳过 JSON 空白；借用迭代器向前看，不复制剩余文件。
    let commentless = output;
    let mut output = String::with_capacity(commentless.len());
    let mut chars = commentless.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    let mut previous = None;
    while let Some(character) = chars.next() {
        if in_string {
            output.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
                previous = Some('"');
            }
            continue;
        }
        match character {
            '"' => {
                in_string = true;
                output.push(character);
            }
            ',' => {
                let next = chars
                    .clone()
                    .find(|next| !matches!(next, ' ' | '\t' | '\r' | '\n'));
                let after_value =
                    previous.is_some_and(|value| !matches!(value, '{' | '[' | ':' | ','));
                if !after_value || !matches!(next, Some('}' | ']')) {
                    output.push(character);
                }
                previous = Some(',');
            }
            _ => {
                output.push(character);
                if !matches!(character, ' ' | '\t' | '\r' | '\n') {
                    previous = Some(character);
                }
            }
        }
    }
    output
}

pub fn join_relative(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

pub fn relative_file_name(path: &str) -> Option<&str> {
    Path::new(path).file_name()?.to_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    // RED 时打开救援 writer 使阻塞的 reader 返回；不留下永久阻塞的测试线程。
    #[cfg(unix)]
    fn fifo_operation_returns<T: Send + 'static>(
        fifo: &Path,
        operation: impl FnOnce() -> T + Send + 'static,
    ) -> (bool, T) {
        use std::os::unix::fs::OpenOptionsExt;
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || send.send(operation()).unwrap());
        let result = match receive.recv_timeout(std::time::Duration::from_secs(1)) {
            Ok(result) => (true, result),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                drop(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(fifo)
                        .unwrap(),
                );
                (
                    false,
                    receive
                        .recv_timeout(std::time::Duration::from_secs(1))
                        .unwrap(),
                )
            }
            Err(error) => panic!("FIFO operation failed: {error}"),
        };
        worker.join().unwrap();
        result
    }

    #[cfg(unix)]
    #[test]
    fn project_fifo_is_rejected_without_waiting_for_a_writer() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("AGENTS.md");
        make_fifo(&path);
        let reader = RootReader::open(&AuthorizedRoot {
            root_id: "project".into(),
            path: directory.path().to_path_buf(),
            kind: AuthorizedRootKind::Directory,
        })
        .unwrap();
        let (returned, result) = fifo_operation_returns(&path, move || reader.read("AGENTS.md"));
        assert_eq!(result.unwrap_err().code, "not_regular_file");
        assert!(
            returned,
            "a special file must not wait for an external writer"
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_root_changed_to_fifo_during_open_is_rejected_without_blocking() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("authorized.json");
        std::fs::write(&path, "{}").unwrap();
        let root = AuthorizedRoot {
            root_id: "file".into(),
            path: path.clone(),
            kind: AuthorizedRootKind::File,
        };
        let swap = path.clone();
        let old = directory.path().join("original.json");
        let (returned, result) = fifo_operation_returns(&path, move || {
            RootReader::open_checked(&root, || {
                std::fs::rename(&swap, &old).unwrap();
                make_fifo(&swap);
            })
        });
        assert_eq!(result.unwrap_err().code, "root_changed");
        assert!(
            returned,
            "replacement must not block the initial file-root reopen"
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_root_changed_to_fifo_before_read_is_rejected_without_blocking() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("authorized.json");
        std::fs::write(&path, "{}").unwrap();
        let reader = RootReader::open(&AuthorizedRoot {
            root_id: "file".into(),
            path: path.clone(),
            kind: AuthorizedRootKind::File,
        })
        .unwrap();
        std::fs::rename(&path, directory.path().join("original.json")).unwrap();
        make_fifo(&path);
        let (returned, result) =
            fifo_operation_returns(&path, move || reader.read("authorized.json"));
        assert_eq!(result.unwrap_err().code, "root_changed");
        assert!(returned, "replacement must not block later file-root reads");
    }

    #[test]
    fn directory_budget_bounds_actual_visits_even_when_entries_are_unreadable() {
        let visits = std::cell::Cell::new(0);
        let entries = (0..4096).inspect(|_| visits.set(visits.get() + 1));
        let names = collect_directory_names(entries, |_| None);
        assert!(names.is_empty());
        assert_eq!(
            visits.get(),
            MAX_DIRECTORY_ENTRIES,
            "failed entries must consume the enumeration budget"
        );
    }

    #[test]
    fn directory_budget_bounds_successes_before_sorting() {
        let visits = std::cell::Cell::new(0);
        let entries = (0..4096).inspect(|_| visits.set(visits.get() + 1));
        let names = collect_directory_names(entries, |index| Some(format!("{index:04}")));
        assert_eq!(visits.get(), MAX_DIRECTORY_ENTRIES);
        assert_eq!(names.len(), MAX_DIRECTORY_ENTRIES);
        assert!(names.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(names.last().unwrap(), "0255");
    }

    #[test]
    fn directory_root_replaced_after_initial_check_is_rejected() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("authorized");
        let outside = directory.path().join("private");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("settings.json"), "private-body").unwrap();
        let error = RootReader::open_checked(
            &AuthorizedRoot {
                root_id: "granted".into(),
                path: root.clone(),
                kind: AuthorizedRootKind::Directory,
            },
            || {
                std::fs::rename(&root, directory.path().join("old-authorized")).unwrap();
                std::fs::rename(&outside, &root).unwrap();
            },
        )
        .expect_err("replacement must not become the grant anchor");
        assert_eq!(error.code, "root_changed");
    }

    #[test]
    fn file_root_replaced_after_initial_check_is_rejected() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("authorized.json");
        let outside = directory.path().join("private.json");
        std::fs::write(&root, "{}").unwrap();
        std::fs::write(&outside, "private-body").unwrap();
        let error = RootReader::open_checked(
            &AuthorizedRoot {
                root_id: "granted".into(),
                path: root.clone(),
                kind: AuthorizedRootKind::File,
            },
            || {
                std::fs::rename(&root, directory.path().join("old-authorized.json")).unwrap();
                std::fs::hard_link(&outside, &root).unwrap();
            },
        )
        .expect_err("replacement must not become the grant anchor");
        assert_eq!(error.code, "root_changed");
    }

    #[test]
    fn authorization_canonicalization_rejects_replaced_file() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("authorized.json");
        let outside = directory.path().join("private.json");
        std::fs::write(&root, "{}").unwrap();
        std::fs::write(&outside, "private-body").unwrap();
        let error = canonical_authorized_root_checked(
            &AuthorizedRoot {
                root_id: "granted".into(),
                path: root.clone(),
                kind: AuthorizedRootKind::File,
            },
            || {
                std::fs::rename(&root, directory.path().join("old-authorized.json")).unwrap();
                std::fs::hard_link(&outside, &root).unwrap();
            },
        )
        .expect_err("canonical path must still identify the original object");
        assert_eq!(error.code, "root_changed");
    }

    #[cfg(unix)]
    #[test]
    fn authorization_canonicalization_rejects_swapped_sibling_symlink() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("authorized");
        let outside = directory.path().join("private");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let error = canonical_authorized_root_checked(
            &AuthorizedRoot {
                root_id: "granted".into(),
                path: root.clone(),
                kind: AuthorizedRootKind::Directory,
            },
            || {
                std::fs::rename(&root, directory.path().join("old-authorized")).unwrap();
                std::os::unix::fs::symlink(&outside, &root).unwrap();
            },
        )
        .expect_err("canonicalize must not launder a sibling link into a grant");
        assert_eq!(error.code, "root_changed");
    }

    #[cfg(windows)]
    fn create_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("create test junction");
        assert!(status.status.success(), "test junction creation failed");
    }

    #[cfg(windows)]
    #[test]
    fn windows_junction_root_is_rejected_without_following_it() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("authorized");
        let outside = directory.path().join("private");
        std::fs::create_dir(&outside).unwrap();
        create_junction(&root, &outside);
        let error = RootReader::open(&AuthorizedRoot {
            root_id: "granted".into(),
            path: root,
            kind: AuthorizedRootKind::Directory,
        })
        .expect_err("reparse root must never become authorized");
        assert_eq!(error.code, "root_symlink");
    }

    #[cfg(windows)]
    #[test]
    fn windows_root_swapped_to_sibling_junction_keeps_original_identity() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("authorized");
        let outside = directory.path().join("private");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("settings.json"), "private-body").unwrap();
        let error = RootReader::open_checked(
            &AuthorizedRoot {
                root_id: "granted".into(),
                path: root.clone(),
                kind: AuthorizedRootKind::Directory,
            },
            || {
                std::fs::rename(&root, directory.path().join("old-authorized")).unwrap();
                create_junction(&root, &outside);
            },
        )
        .expect_err("a later handle must not self-authorize the private sibling");
        // cap-std 可在比较原句柄身份前拒绝 junction，两种路径都不能返回可读私有目录的 reader。
        assert!(matches!(error.code, "root_changed" | "root_not_readable"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_authorization_canonicalization_rejects_swapped_sibling_junction() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("authorized");
        let outside = directory.path().join("private");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let error = canonical_authorized_root_checked(
            &AuthorizedRoot {
                root_id: "granted".into(),
                path: root.clone(),
                kind: AuthorizedRootKind::Directory,
            },
            || {
                std::fs::rename(&root, directory.path().join("old-authorized")).unwrap();
                create_junction(&root, &outside);
            },
        )
        .expect_err("canonicalize must not launder a sibling junction into a grant");
        assert_eq!(error.code, "root_changed");
    }

    #[test]
    fn jsonc_preserves_comment_markers_inside_strings() {
        let input = r#"{
            "url": "https://example.invalid/a//b", // comment
            "items": ["a", "b",],
        }"#;
        let value: Value = serde_json::from_str(&strip_jsonc(input)).expect("jsonc");
        assert_eq!(value["url"], "https://example.invalid/a//b");
        assert_eq!(value["items"].as_array().expect("array").len(), 2);
    }

    #[test]
    fn jsonc_trailing_commas_can_be_followed_by_line_or_block_comments() {
        for input in [
            "{\"permission\":{\"skill\":\"deny\"}, // preserve denial\n}",
            "{\"permission\":{\"skill\":\"deny\", /* inner */ }, /* outer */ }",
            "{\"permission\":{\"skill\":\"deny\"}, /* one */ // two\n /* three */ }",
        ] {
            let value: Value = serde_json::from_str(&strip_jsonc(input)).expect("valid JSONC");
            assert_eq!(value, serde_json::json!({"permission":{"skill":"deny"}}));
        }
        let input = "[\"deny\", // line\r\n /* block */ ]";
        let value: Value = serde_json::from_str(&strip_jsonc(input)).expect("array JSONC");
        assert_eq!(value, serde_json::json!(["deny"]));
    }

    #[test]
    fn jsonc_comment_and_comma_processing_preserves_escaped_string_contents() {
        let input = r#"{
            "markers": "/*keep*/ // keep ,} ,] \" \\",
            "items": ["//]", "/* } , */", /* actual comment */ ],
            // actual trailing comment
        }"#;
        let value: Value = serde_json::from_str(&strip_jsonc(input)).expect("escaped JSONC");
        assert_eq!(value["markers"], "/*keep*/ // keep ,} ,] \" \\");
        assert_eq!(value["items"], serde_json::json!(["//]", "/* } , */"]));
    }

    #[test]
    fn jsonc_comments_do_not_join_tokens_or_hide_malformed_input() {
        for input in [
            "{\"permission\":\"deny\"} /* unterminated",
            "{\"permission\":\"deny",
            "{\"allowed\":tr/* gap */ue}",
            "{\"allowed\":nu/* gap */ll}",
            "[1/* gap */2]",
            "{,}",
            "[1,,]",
            "{\"skill\":,}",
        ] {
            assert!(
                serde_json::from_str::<Value>(&strip_jsonc(input)).is_err(),
                "must remain invalid: {input}"
            );
        }
    }

    #[test]
    fn frontmatter_blank_lines_and_comments_preserve_invocation_restrictions() {
        let parsed = frontmatter(
            "---\n# metadata\nname: review\n\n  # restrictions\ndisableModelInvocation: true\nallowed-tools:\n  - Read\n\n# next tool\n  - Write\n---\nSECRET BODY",
        );
        assert!(parsed.valid);
        assert_eq!(
            parsed.bool_aliases(&["disableModelInvocation"]).unwrap(),
            Some(true)
        );
        assert_eq!(
            parsed.strings("allowed-tools"),
            Some(vec!["Read".into(), "Write".into()])
        );
        assert_eq!(parsed.fields.len(), 3);
    }

    #[test]
    fn frontmatter_supports_block_tool_lists_without_retaining_body() {
        let parsed = frontmatter(
            "---\nname: review\ndescription: test\nallowed-tools:\n  - Read\n  - Write\n---\nSECRET BODY",
        );
        assert!(parsed.valid);
        assert_eq!(parsed.string("name").as_deref(), Some("review"));
        assert_eq!(
            parsed.strings("allowed-tools"),
            Some(vec!["Read".into(), "Write".into()])
        );
        assert!(!parsed
            .fields
            .values()
            .any(|value| value.contains("SECRET BODY")));
    }

    #[cfg(unix)]
    #[test]
    fn capability_dir_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;
        let directory = tempdir().expect("tempdir");
        let root = directory.path().join("root");
        let outside = directory.path().join("outside.json");
        std::fs::create_dir(&root).expect("root");
        std::fs::write(&outside, r#"{"model":"outside-secret"}"#).expect("outside");
        symlink(&outside, root.join("config.json")).expect("symlink");
        let reader = RootReader::open(&AuthorizedRoot {
            root_id: "project".into(),
            path: root,
            kind: AuthorizedRootKind::Directory,
        })
        .expect("reader");
        assert!(reader.read("config.json").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn root_replaced_by_symlink_is_rejected_before_scanning() {
        use std::os::unix::fs::symlink;
        let directory = tempdir().expect("tempdir");
        let real = directory.path().join("real");
        let root = directory.path().join("root");
        std::fs::create_dir(&real).expect("real");
        std::fs::write(real.join("settings.json"), "{}").expect("file");
        symlink(&real, &root).expect("symlink");
        let error = RootReader::open(&AuthorizedRoot {
            root_id: "claude-config".into(),
            path: root,
            kind: AuthorizedRootKind::Directory,
        })
        .expect_err("symlink root");
        assert_eq!(error.code, "root_symlink");
    }

    #[cfg(unix)]
    #[test]
    fn file_root_swapped_to_symlink_is_rejected_on_read() {
        use std::os::unix::fs::symlink;
        let directory = tempdir().expect("tempdir");
        let config = directory.path().join("claude.json");
        let other = directory.path().join("other.json");
        std::fs::write(&config, "{}").expect("config");
        std::fs::write(&other, r#"{"secret":"outside-root"}"#).expect("other");
        let reader = RootReader::open(&AuthorizedRoot {
            root_id: "claude-local".into(),
            path: config.clone(),
            kind: AuthorizedRootKind::File,
        })
        .expect("reader");
        assert!(reader.read("claude.json").is_ok());
        std::fs::remove_file(&config).expect("remove");
        // 相对符号链接指向同一父目录内的另一个文件：cap-std 的沙箱允许跟随，
        // 只能靠 inode 身份复核拒绝。
        symlink("other.json", &config).expect("symlink");
        let error = reader.read("claude.json").expect_err("swapped root");
        assert_eq!(error.code, "root_changed");
    }

    #[test]
    fn finish_truncates_edges_within_the_store_limit() {
        use crate::coordination::capabilities::{ProjectAccessGrant, ProjectEdgeKind};
        use crate::coordination::model::FactConfidence;
        let directory = tempdir().expect("tempdir");
        let root = directory.path().join("root");
        std::fs::create_dir(&root).expect("root");
        let project = crate::coordination::project::metadata_only_project("device-a", &root)
            .expect("project");
        let grant = ProjectAccessGrant {
            project_id: project.project_id.clone(),
            agent_id: "claude-code".into(),
            include_user_config: false,
            user_roots: vec![],
            extra_roots: vec![],
            granted_at: Utc::now(),
            revision: 1,
        };
        let mut builder = ScanBuilder::new(project.clone(), grant, Utc::now());
        for index in 0..300 {
            builder.edges.push(ProjectEdge {
                from_project: project.project_id.clone(),
                to_project: format!("prj_{index}"),
                kind: ProjectEdgeKind::Contains,
                source: "test".into(),
                confidence: FactConfidence::Observed,
            });
        }
        let outcome = builder.finish();
        assert_eq!(outcome.snapshot.edges.len(), 256);
    }

    #[test]
    fn capability_source_must_be_relative_and_is_scrubbed() {
        let source = CapabilitySource {
            root_id: "project".into(),
            relative_path: "/etc/passwd".into(),
            content_hash: "a".repeat(64),
        };
        assert!(clean_source(&source).is_none());
        let source = CapabilitySource {
            root_id: "project".into(),
            relative_path: "../outside".into(),
            content_hash: "a".repeat(64),
        };
        assert!(clean_source(&source).is_none());
        let source = CapabilitySource {
            root_id: "project".into(),
            relative_path: ".claude/skills/review/SKILL.md".into(),
            content_hash: "a".repeat(64),
        };
        assert_eq!(
            clean_source(&source).expect("valid").relative_path,
            ".claude/skills/review/SKILL.md"
        );
    }

    #[test]
    fn unknown_tools_do_not_become_unrestricted_capabilities() {
        let restrictions = tool_restrictions(Some(vec!["Read".into(), "Agent".into()]), None);
        assert!(restrictions.unknown);
        assert!(restrictions.actions.contains(&CapabilityAction::Read));
    }
}
