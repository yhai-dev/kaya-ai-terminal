use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::coordination::capabilities::{ProjectEdge, ProjectEdgeKind};
use crate::coordination::model::{FactConfidence, Project, ProjectKind};
use crate::coordination::project::metadata_only_project;

use super::common::{join_relative, RootReader, ScanBuilder};

pub fn scan(project: &RootReader, builder: &mut ScanBuilder, known_projects: &[Project]) {
    scan_git_identity(project, builder, known_projects);
    if let Some(file) = builder.read(project, "package.json") {
        match file.json() {
            Ok(value) => {
                let patterns = value
                    .get("workspaces")
                    .and_then(|workspaces| {
                        workspaces
                            .as_array()
                            .or_else(|| workspaces.get("packages")?.as_array())
                    })
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                register_workspace_members(
                    project,
                    builder,
                    patterns,
                    "package.json",
                    "package_json_workspace",
                );
            }
            Err(error) => builder.diagnostic_at(error.code, file.source),
        }
    }
    if let Some(file) = builder.read(project, "Cargo.toml") {
        match file.toml() {
            Ok(value) => {
                let patterns = value
                    .get("workspace")
                    .and_then(toml::Value::as_table)
                    .and_then(|workspace| workspace.get("members"))
                    .and_then(toml::Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(toml::Value::as_str)
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                register_workspace_members(
                    project,
                    builder,
                    patterns,
                    "Cargo.toml",
                    "cargo_workspace",
                );
            }
            Err(error) => builder.diagnostic_at(error.code, file.source),
        }
    }
}

fn scan_git_identity(project: &RootReader, builder: &mut ScanBuilder, known_projects: &[Project]) {
    if project.is_dir(".git") {
        builder.root_kind = Some(ProjectKind::Repository);
        return;
    }
    let Some(file) = builder.read(project, ".git") else {
        return;
    };
    let Some(gitdir) = file
        .text
        .trim()
        .strip_prefix("gitdir:")
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        builder.diagnostic_at("invalid_git_file", file.source);
        return;
    };
    builder.root_kind = Some(ProjectKind::Worktree);
    let Some(gitdir) = absolute_lexical(Path::new(&builder.project.canonical_root), gitdir) else {
        builder.diagnostic_at("invalid_git_file", file.source);
        return;
    };
    for candidate in known_projects {
        if candidate.project_id == builder.project.project_id {
            continue;
        }
        let expected = PathBuf::from(&candidate.canonical_root)
            .join(".git")
            .join("worktrees")
            .join(gitdir.file_name().unwrap_or_default());
        if gitdir == expected {
            builder.edges.push(ProjectEdge {
                from_project: candidate.project_id.clone(),
                to_project: builder.project.project_id.clone(),
                kind: ProjectEdgeKind::WorktreeRelated,
                source: "git_metadata".into(),
                confidence: FactConfidence::Observed,
            });
        }
    }
}

fn register_workspace_members(
    project: &RootReader,
    builder: &mut ScanBuilder,
    patterns: Vec<String>,
    marker: &str,
    source: &str,
) {
    for pattern in patterns.into_iter().take(64) {
        match expand_member_pattern(project, &pattern) {
            Ok(members) => {
                for member in members.into_iter().take(64) {
                    register_member(project, builder, &member, marker, source);
                }
            }
            Err("unsupported_workspace_pattern") => {
                builder.diagnostic("unsupported_workspace_pattern")
            }
            Err(code) => builder.scan_failure(code),
        }
    }
}

fn expand_member_pattern(project: &RootReader, pattern: &str) -> Result<Vec<String>, &'static str> {
    if pattern.is_empty() || pattern.contains(['?', '[', ']', '{', '}', '\\', ':']) {
        return Err("unsupported_workspace_pattern");
    }
    let path = Path::new(pattern);
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return Err("unsupported_workspace_pattern");
    }
    if pattern.matches('*').count() > 1 {
        return Err("unsupported_workspace_pattern");
    }
    if let Some((prefix, suffix)) = pattern.split_once('*') {
        // 星号只匹配单个目录名；prefix 的末尾斜线属于父目录，不能被 Path::parent 吞掉。
        if suffix.contains('/') {
            return Err("unsupported_workspace_pattern");
        }
        let (parent, prefix_name) = prefix.rsplit_once('/').unwrap_or(("", prefix));
        let parent = normalize_member(parent).ok_or("unsupported_workspace_pattern")?;
        let directory = if parent.is_empty() { "." } else { &parent };
        return Ok(project
            .directory_names(directory)
            .map_err(|error| error.code)?
            .into_iter()
            .filter(|name| name.starts_with(prefix_name) && name.ends_with(suffix))
            .map(|name| join_relative(&parent, &name))
            .collect());
    }
    Ok(vec![pattern.trim_end_matches('/').to_owned()])
}

fn register_member(
    project: &RootReader,
    builder: &mut ScanBuilder,
    member: &str,
    marker: &str,
    source: &str,
) {
    // cap-std 拒绝以 "./" 开头的相对路径，先做纯词法归一化。归一化后为空串
    // 表示成员就是项目根自身，交由下面的自环检查拦下。
    let Some(member) = normalize_member(member) else {
        builder.diagnostic("unsupported_workspace_pattern");
        return;
    };
    let marker_path = join_relative(&member, marker);
    if builder.read(project, &marker_path).is_none() {
        return;
    }
    let observed = PathBuf::from(&builder.project.canonical_root).join(&member);
    let Ok(mut child) = metadata_only_project(&builder.project.device_id, &observed) else {
        builder.diagnostic("workspace_member_not_authorized");
        return;
    };
    if !Path::new(&child.canonical_root).starts_with(&builder.project.canonical_root) {
        builder.diagnostic("workspace_member_not_authorized");
        return;
    }
    child.kind = ProjectKind::Package;
    child.parent_id = Some(builder.project.project_id.clone());
    if child.project_id == builder.project.project_id {
        builder.diagnostic("workspace_member_self");
        return;
    }
    builder.edges.push(ProjectEdge {
        from_project: builder.project.project_id.clone(),
        to_project: child.project_id.clone(),
        kind: ProjectEdgeKind::Contains,
        source: source.into(),
        confidence: FactConfidence::Observed,
    });
    builder
        .discovered_projects
        .push(crate::coordination::capabilities::DiscoveredProject {
            project: child,
            observed_root: observed.to_string_lossy().into_owned(),
        });
}

fn normalize_member(value: &str) -> Option<String> {
    let mut parts = Vec::new();
    for component in Path::new(value).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part.to_str()?),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

fn absolute_lexical(base: &Path, value: &str) -> Option<PathBuf> {
    let value = Path::new(value);
    let path = if value.is_absolute() {
        value.to_path_buf()
    } else {
        base.join(value)
    };
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    Some(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_patterns_are_limited_to_direct_paths_and_one_star() {
        assert!(Path::new("packages/*").is_relative());
        assert!(absolute_lexical(Path::new("/repo"), "packages/app").is_some());
        assert!(Path::new("../outside")
            .components()
            .any(|component| { matches!(component, Component::ParentDir) }));
    }

    #[test]
    fn workspace_globs_discover_the_same_members_as_explicit_paths() {
        let directory = tempfile::tempdir().unwrap();
        for path in [
            "packages/app",
            "packages/lib",
            "crates/core",
            "tools/pre-one-post",
            "tools/skip",
        ] {
            std::fs::create_dir_all(directory.path().join(path)).unwrap();
            for marker in ["package.json", "Cargo.toml"] {
                std::fs::write(directory.path().join(path).join(marker), "").unwrap();
            }
        }
        let project = metadata_only_project("device-a", directory.path()).unwrap();
        let reader = RootReader::project(&project).unwrap();
        for (pattern, expected) in [
            ("packages/*", vec!["packages/app", "packages/lib"]),
            ("./packages/*", vec!["packages/app", "packages/lib"]),
            ("crates/*", vec!["crates/core"]),
            ("tools/pre-*-post", vec!["tools/pre-one-post"]),
            ("tools/*-post", vec!["tools/pre-one-post"]),
            ("tools/pre-*", vec!["tools/pre-one-post"]),
        ] {
            assert_eq!(
                expand_member_pattern(&reader, pattern).unwrap(),
                expected,
                "{pattern}"
            );
        }
        for pattern in [
            "../outside/*",
            "/absolute/*",
            "packages/**",
            "packages/*/nested",
            "*/../outside",
            "tools/?",
            "C:/outside/*",
        ] {
            assert!(
                expand_member_pattern(&reader, pattern).is_err(),
                "{pattern}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn workspace_glob_accepts_readable_in_root_directory_links() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("packages")).unwrap();
        std::fs::create_dir_all(directory.path().join("real-package")).unwrap();
        std::fs::write(directory.path().join("real-package/package.json"), "{}").unwrap();
        std::os::unix::fs::symlink("../real-package", directory.path().join("packages/alias"))
            .unwrap();
        let project = metadata_only_project("device-a", directory.path()).unwrap();
        let reader = RootReader::project(&project).unwrap();
        assert_eq!(
            expand_member_pattern(&reader, "packages/*").unwrap(),
            vec!["packages/alias"]
        );
    }

    #[test]
    fn gitdir_normalization_does_not_require_reading_the_target() {
        assert_eq!(
            absolute_lexical(Path::new("/repo/worktree"), "../main/.git/worktrees/demo"),
            Some(PathBuf::from("/repo/main/.git/worktrees/demo"))
        );
    }

    #[test]
    fn workspace_member_equal_to_root_never_creates_a_self_edge() {
        use crate::coordination::capabilities::{
            AuthorizedRoot, AuthorizedRootKind, ProjectAccessGrant,
        };
        use crate::coordination::model::ProjectEnrollment;
        use chrono::Utc;
        use tempfile::tempdir;
        let directory = tempdir().expect("tempdir");
        let root = directory.path().join("project");
        std::fs::create_dir(&root).expect("root");
        std::fs::write(root.join("package.json"), r#"{"workspaces":["."]}"#).expect("package");
        let canonical = root.canonicalize().expect("canonical");
        let mut project =
            crate::coordination::project::metadata_only_project("device-a", &canonical)
                .expect("project");
        project.enrollment = ProjectEnrollment::Enrolled;
        project.revision = 2;
        let grant = ProjectAccessGrant {
            project_id: project.project_id.clone(),
            agent_id: "claude-code".into(),
            include_user_config: false,
            user_roots: vec![],
            extra_roots: vec![],
            granted_at: Utc::now(),
            revision: 1,
        };
        let reader = RootReader::open(&AuthorizedRoot {
            root_id: "project".into(),
            path: canonical,
            kind: AuthorizedRootKind::Directory,
        })
        .expect("reader");
        let mut builder = ScanBuilder::new(project.clone(), grant, Utc::now());
        scan(&reader, &mut builder, &[project.clone()]);
        let outcome = builder.finish();
        assert!(outcome
            .snapshot
            .edges
            .iter()
            .all(|edge| edge.from_project != edge.to_project));
        let codes = outcome
            .snapshot
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.as_str())
            .collect::<Vec<_>>();
        assert!(codes.contains(&"workspace_member_self"), "{codes:?}");
    }
}
