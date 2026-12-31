pub mod claude;
pub mod codex;
pub mod common;
pub mod kimi;
pub mod opencode;
pub mod workspace;

use chrono::{DateTime, Utc};

use crate::coordination::capabilities::{CapabilityScanOutcome, ProjectAccessGrant};
use crate::coordination::model::Project;

use common::{RootReader, ScanBuilder, ScanIssue};

pub fn scan_project(
    project: Project,
    grant: ProjectAccessGrant,
    known_projects: Vec<Project>,
    now: DateTime<Utc>,
) -> Result<CapabilityScanOutcome, ScanIssue> {
    let project_reader = RootReader::project(&project)?;
    let mut builder = ScanBuilder::new(project, grant, now);
    let users = grant_readers(
        &mut builder,
        &[
            "claude-config",
            "claude-local",
            "kimi-config",
            "shared-agents",
            "codex-config",
            "opencode-config",
        ],
    )?;
    let extras = grant_readers(&mut builder, &["extra"])?;
    match builder.grant.agent_id.as_str() {
        "claude-code" => claude::scan(&project_reader, &users, &extras, &mut builder),
        "kimi-code" => kimi::scan(&project_reader, &users, &extras, &mut builder),
        "codex" => codex::scan(&project_reader, &users, &extras, &mut builder),
        "opencode" => opencode::scan(&project_reader, &users, &extras, &mut builder),
        _ => {
            builder.diagnostic("unsupported_agent");
        }
    }
    workspace::scan(&project_reader, &mut builder, &known_projects);
    Ok(builder.finish())
}

fn grant_readers(
    builder: &mut ScanBuilder,
    root_ids: &[&str],
) -> Result<Vec<RootReader>, ScanIssue> {
    let roots = builder
        .grant
        .user_roots
        .iter()
        .chain(&builder.grant.extra_roots)
        .filter(|root| {
            root_ids.iter().any(|id| match *id {
                "extra" => root.root_id.starts_with("extra"),
                id => root.root_id == id,
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    let mut readers = Vec::new();
    for root in roots {
        match RootReader::open(&root) {
            Ok(reader) => readers.push(reader),
            Err(error) => {
                builder.diagnostic(error.code);
                // 已授权根读不到（被删除 / 换成 symlink / 权限变化）时不能
                // 静默生成一个“少扫了一部分”的 Ready 快照。
                return Err(error);
            }
        }
    }
    Ok(readers)
}

#[cfg(test)]
mod restriction_flag_tests {
    use super::*;
    use crate::coordination::capabilities::{
        effective_capabilities, CapabilityAvailability, CapabilityInvocation,
        EffectiveCapabilityInput, ModelCapabilityCatalog,
    };
    use crate::coordination::model::{
        Activity, AgentInstanceKey, Presence, ProjectEnrollment, ProjectKind,
    };

    fn check(
        agent: &str,
        path: &str,
        flags: &str,
        invocation: CapabilityInvocation,
        enabled: bool,
        availability: CapabilityAvailability,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            file,
            format!("---\nname: demo\ndescription: review code\n{flags}\n---\nprivate body"),
        )
        .unwrap();
        // 让 OpenCode subagent 的 hidden 字段成为准入的决定因素。
        if agent == "opencode" {
            std::fs::write(
                directory.path().join("opencode.json"),
                r#"{"permission":{"task":"allow","skill":"allow"}}"#,
            )
            .unwrap();
        }
        let project = Project {
            project_id: "prj-flags".into(),
            device_id: "device-a".into(),
            canonical_root: directory
                .path()
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            kind: ProjectKind::Directory,
            parent_id: None,
            aliases: vec![],
            enrollment: ProjectEnrollment::Enrolled,
            revision: 1,
        };
        let now = Utc::now();
        let grant = ProjectAccessGrant {
            project_id: project.project_id.clone(),
            agent_id: agent.into(),
            include_user_config: false,
            user_roots: vec![],
            extra_roots: vec![],
            granted_at: now,
            revision: 1,
        };
        let snapshot = scan_project(project, grant, vec![], now).unwrap().snapshot;
        let definition = snapshot
            .definitions
            .iter()
            .find(|definition| definition.name == "demo")
            .expect("declared restriction must remain visible");
        assert_eq!(definition.invocation, invocation, "{agent}: {flags}");
        assert_eq!(definition.enabled, enabled, "{agent}: {flags}");
        let instance = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-a".into(),
            agent_id: agent.into(),
            generation: "generation-a".into(),
            native_session_id: None,
        };
        let effective = effective_capabilities(EffectiveCapabilityInput {
            instance: &instance,
            presence: Presence::Alive,
            activity: Activity::Idle,
            snapshot: Some(&snapshot),
            actual_model: None,
            actual_permission: None,
            model_catalog: &ModelCapabilityCatalog::default(),
            now,
        });
        let projected = effective
            .capabilities
            .iter()
            .find(|capability| capability.definition.name == "demo")
            .unwrap();
        assert_eq!(projected.availability, availability, "{agent}: {flags}");
        assert!(!serde_json::to_string(&snapshot)
            .unwrap()
            .contains("private body"));
    }

    #[test]
    fn claude_manual_flags_keep_comments_and_reject_unknown_or_conflicting_aliases() {
        use CapabilityAvailability::*;
        use CapabilityInvocation as I;
        for (flags, invocation, availability) in [
            (
                "disable-model-invocation: true # user only",
                I::Manual,
                ManualOnly,
            ),
            (
                "disable-model-invocation: true # user only\nuser-invocable: false # disabled",
                I::Disabled,
                Unavailable,
            ),
            ("disableModelInvocation: maybe", I::Unknown, Unknown),
            (
                "disable-model-invocation: false\ndisableModelInvocation: true",
                I::Unknown,
                Unknown,
            ),
            (
                "disable-model-invocation: false\ndisableModelInvocation: maybe",
                I::Unknown,
                Unknown,
            ),
            (
                "disable-model-invocation: true#not-comment",
                I::Unknown,
                Unknown,
            ),
            (
                "disable-model-invocation: 'false # not a bool'",
                I::Unknown,
                Unknown,
            ),
            (
                "disable-model-invocation: \"false\" # not a bool",
                I::Unknown,
                Unknown,
            ),
            ("user-invocable: maybe", I::Unknown, Unknown),
        ] {
            check(
                "claude-code",
                ".claude/skills/demo/SKILL.md",
                flags,
                invocation,
                true,
                availability,
            );
        }
    }

    #[test]
    fn kimi_manual_and_enabled_flags_never_default_unknown_to_automatic() {
        use CapabilityAvailability::*;
        use CapabilityInvocation as I;
        for (flags, invocation, enabled, availability) in [
            (
                "disable_model_invocation: true # user only",
                I::Manual,
                true,
                ManualOnly,
            ),
            (
                "enabled: false # disabled",
                I::Automatic,
                false,
                Unavailable,
            ),
            ("enabled: maybe", I::Unknown, true, Unknown),
            ("disableModelInvocation: maybe", I::Unknown, true, Unknown),
            (
                "disableModelInvocation: false\ndisable_model_invocation: true",
                I::Unknown,
                true,
                Unknown,
            ),
            (
                "disableModelInvocation: true\t# user only",
                I::Manual,
                true,
                ManualOnly,
            ),
        ] {
            check(
                "kimi-code",
                ".kimi-code/skills/demo/SKILL.md",
                flags,
                invocation,
                enabled,
                availability,
            );
        }
        check(
            "kimi-code",
            ".kimi-code/agents/demo.md",
            "enabled: false # disabled",
            I::Automatic,
            false,
            Unavailable,
        );
        check(
            "kimi-code",
            ".kimi-code/agents/demo.md",
            "enabled: maybe",
            I::Unknown,
            true,
            Unknown,
        );
    }

    #[test]
    fn opencode_manual_hidden_and_enabled_flags_preserve_restrictions() {
        use CapabilityAvailability::*;
        use CapabilityInvocation as I;
        for (flags, invocation, enabled, availability) in [
            (
                "disable-model-invocation: true # user only",
                I::Manual,
                true,
                ManualOnly,
            ),
            (
                "enabled: false # disabled",
                I::Automatic,
                false,
                Unavailable,
            ),
            ("enabled: maybe", I::Unknown, true, Unknown),
            (
                "disable-model-invocation: false\ndisableModelInvocation: true",
                I::Unknown,
                true,
                Unknown,
            ),
            (
                "disable-model-invocation: false\ndisableModelInvocation: maybe",
                I::Unknown,
                true,
                Unknown,
            ),
        ] {
            check(
                "opencode",
                ".opencode/skills/demo/SKILL.md",
                flags,
                invocation,
                enabled,
                availability,
            );
        }
        check(
            "opencode",
            ".opencode/agents/demo.md",
            "hidden: true # not callable",
            I::Unknown,
            true,
            Unknown,
        );
        check(
            "opencode",
            ".opencode/agents/demo.md",
            "hidden: maybe",
            I::Unknown,
            true,
            Unknown,
        );
    }

    #[test]
    fn codex_enabled_flag_comments_do_not_hide_a_disabled_skill() {
        use CapabilityAvailability::*;
        use CapabilityInvocation as I;
        check(
            "codex",
            ".agents/skills/demo/SKILL.md",
            "enabled: false # disabled",
            I::Unknown,
            false,
            Unavailable,
        );
        check(
            "codex",
            ".agents/skills/demo/SKILL.md",
            "enabled: maybe",
            I::Unknown,
            true,
            Unknown,
        );
    }
}

#[cfg(test)]
mod scan_failure_tests {
    use super::*;
    use crate::coordination::capabilities::{
        effective_capabilities, AuthorizedRoot, AuthorizedRootKind, CapabilityAvailability,
        CapabilitySnapshotState, EffectiveCapabilityInput, ModelCapabilityCatalog,
    };
    use crate::coordination::model::{Activity, AgentInstanceKey, Presence};
    use std::path::Path;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn fixture(agent: &str, root: &Path, user: &Path) -> (Project, ProjectAccessGrant) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::create_dir_all(user).unwrap();
        let project =
            crate::coordination::project::metadata_only_project("device-a", root).unwrap();
        let root_id = match agent {
            "claude-code" => "claude-config",
            "kimi-code" => "kimi-config",
            "opencode" => "opencode-config",
            "codex" => "codex-config",
            _ => unreachable!(),
        };
        let grant = ProjectAccessGrant {
            project_id: project.project_id.clone(),
            agent_id: agent.into(),
            include_user_config: true,
            user_roots: vec![AuthorizedRoot {
                root_id: root_id.into(),
                path: user.into(),
                kind: AuthorizedRootKind::Directory,
            }],
            extra_roots: vec![],
            granted_at: Utc::now(),
            revision: 1,
        };
        (project, grant)
    }

    fn check_failed_higher_priority_skill(agent: &str, fail: impl FnOnce(&Path)) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        let user = directory.path().join("user");
        let (project, grant) = fixture(agent, &root, &user);
        let prefix = match agent {
            "claude-code" => ".claude",
            "kimi-code" => ".kimi-code",
            "opencode" => ".opencode",
            "codex" => ".agents",
            _ => unreachable!(),
        };
        let high = root.join(format!("{prefix}/skills/demo/SKILL.md"));
        std::fs::create_dir_all(high.parent().unwrap()).unwrap();
        fail(&high);
        write(
            &user.join("skills/demo/SKILL.md"),
            "---\nname: demo\ndescription: lower\n---\nbody",
        );
        if agent == "opencode" {
            write(
                &root.join("opencode.json"),
                r#"{"permission":{"skill":"allow"}}"#,
            );
        }
        let now = Utc::now();
        let snapshot = scan_project(project, grant, vec![], now).unwrap().snapshot;
        assert_eq!(snapshot.state, CapabilitySnapshotState::Degraded, "{agent}");
        assert!(!snapshot.diagnostics.is_empty(), "{agent}");
        let instance = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-a".into(),
            agent_id: agent.into(),
            generation: "123:456".into(),
            native_session_id: None,
        };
        let effective = effective_capabilities(EffectiveCapabilityInput {
            instance: &instance,
            presence: Presence::Alive,
            activity: Activity::Idle,
            snapshot: Some(&snapshot),
            actual_model: None,
            actual_permission: None,
            model_catalog: &ModelCapabilityCatalog::default(),
            now,
        });
        assert!(effective
            .capabilities
            .iter()
            .any(|cap| cap.definition.name == "demo"));
        assert!(
            effective
                .capabilities
                .iter()
                .all(|cap| cap.availability != CapabilityAvailability::Available),
            "{agent}"
        );
    }

    #[test]
    fn oversized_higher_priority_skills_never_promote_user_fallback() {
        for agent in ["claude-code", "kimi-code", "opencode", "codex"] {
            check_failed_higher_priority_skill(agent, |path| {
                std::fs::write(path, "x".repeat(common::MAX_FILE_BYTES + 1)).unwrap();
            });
        }
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_higher_priority_skills_never_promote_user_fallback() {
        for agent in ["claude-code", "kimi-code", "opencode", "codex"] {
            check_failed_higher_priority_skill(agent, |path| {
                let outside = tempfile::NamedTempFile::new().unwrap();
                std::os::unix::fs::symlink(outside.path(), path).unwrap();
                // The dangling link still exists; its definition cannot be read.
            });
        }
    }

    #[cfg(unix)]
    #[test]
    fn escaping_skill_file_and_directory_links_remain_degraded() {
        for agent in ["claude-code", "kimi-code", "opencode", "codex"] {
            for directory_link in [false, true] {
                let outside = tempfile::tempdir().unwrap();
                write(&outside.path().join("SKILL.md"), "private outside content");
                check_failed_higher_priority_skill(agent, |path| {
                    if directory_link {
                        std::fs::remove_dir(path.parent().unwrap()).unwrap();
                        std::os::unix::fs::symlink(outside.path(), path.parent().unwrap()).unwrap();
                    } else {
                        std::os::unix::fs::symlink(outside.path().join("SKILL.md"), path).unwrap();
                    }
                });
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn in_root_skill_file_and_directory_symlinks_remain_readable() {
        for agent in ["claude-code", "kimi-code", "opencode", "codex"] {
            for directory_link in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let root = directory.path().join("project");
                let (project, grant) = fixture(agent, &root, &directory.path().join("user"));
                let prefix = match agent {
                    "claude-code" => ".claude",
                    "kimi-code" => ".kimi-code",
                    "opencode" => ".opencode",
                    "codex" => ".agents",
                    _ => unreachable!(),
                };
                write(
                    &root.join("real-skill/SKILL.md"),
                    "---\nname: demo\ndescription: in root\n---\nprivate body",
                );
                let skills = root.join(prefix).join("skills");
                std::fs::create_dir_all(&skills).unwrap();
                if directory_link {
                    std::os::unix::fs::symlink("../../real-skill", skills.join("demo")).unwrap();
                } else {
                    std::fs::create_dir_all(skills.join("demo")).unwrap();
                    std::os::unix::fs::symlink(
                        "../../../real-skill/SKILL.md",
                        skills.join("demo/SKILL.md"),
                    )
                    .unwrap();
                }
                let snapshot = scan_project(project, grant, vec![], Utc::now())
                    .unwrap()
                    .snapshot;
                assert_eq!(
                    snapshot.state,
                    CapabilitySnapshotState::Ready,
                    "{agent} directory_link={directory_link}: {:?}",
                    snapshot.diagnostics
                );
                assert!(
                    snapshot
                        .definitions
                        .iter()
                        .any(|definition| definition.name == "demo"),
                    "{agent}"
                );
                assert!(
                    snapshot.diagnostics.is_empty(),
                    "{agent}: {:?}",
                    snapshot.diagnostics
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn dangling_parent_symlinks_do_not_turn_failed_scans_into_absence() {
        for agent in ["claude-code", "kimi-code", "opencode", "codex"] {
            check_failed_higher_priority_skill(agent, |path| {
                let prefix = path.parent().unwrap().parent().unwrap().parent().unwrap();
                std::fs::remove_dir_all(prefix).unwrap();
                std::os::unix::fs::symlink("missing-agent-config", prefix).unwrap();
            });
        }
    }

    #[test]
    fn absent_and_empty_optional_directories_keep_healthy_scans_ready() {
        for agent in ["claude-code", "kimi-code", "opencode", "codex"] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join("project");
            let (project, grant) = fixture(agent, &root, &directory.path().join("user"));
            for empty in [false, true] {
                if empty {
                    for path in [
                        ".claude/skills",
                        ".kimi-code/skills",
                        ".opencode/skills",
                        ".agents/skills",
                    ] {
                        std::fs::create_dir_all(root.join(path)).unwrap();
                    }
                }
                let snapshot = scan_project(project.clone(), grant.clone(), vec![], Utc::now())
                    .unwrap()
                    .snapshot;
                assert_eq!(
                    snapshot.state,
                    CapabilitySnapshotState::Ready,
                    "{agent} empty={empty}"
                );
                assert!(
                    snapshot.diagnostics.is_empty(),
                    "{agent}: {:?}",
                    snapshot.diagnostics
                );
            }
        }
    }

    #[test]
    fn exhausted_directory_budget_cannot_publish_a_ready_partial_scan() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        let (project, grant) = fixture("kimi-code", &root, &directory.path().join("user"));
        for index in 0..257 {
            write(
                &root.join(format!(".kimi-code/skills/ignored-{index}.txt")),
                "ignored",
            );
        }
        let snapshot = scan_project(project, grant, vec![], Utc::now())
            .unwrap()
            .snapshot;
        assert_eq!(snapshot.state, CapabilitySnapshotState::Degraded);
        assert!(snapshot
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "scan_limit_exceeded"));
    }

    #[test]
    fn unreadable_kimi_config_is_reported_instead_of_being_absent() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        let (project, grant) = fixture("kimi-code", &root, &directory.path().join("user"));
        std::fs::write(
            grant.user_roots[0].path.join("config.toml"),
            "x".repeat(common::MAX_FILE_BYTES + 1),
        )
        .unwrap();
        let snapshot = scan_project(project, grant, vec![], Utc::now())
            .unwrap()
            .snapshot;
        assert_eq!(snapshot.state, CapabilitySnapshotState::Degraded);
        assert!(snapshot
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "file_too_large"));
    }

    #[test]
    fn unreadable_scan_directory_is_not_an_absent_optional_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        let (project, grant) = fixture("kimi-code", &root, &directory.path().join("user"));
        write(&root.join(".kimi-code/skills"), "not a directory");
        let snapshot = scan_project(project, grant, vec![], Utc::now())
            .unwrap()
            .snapshot;
        assert_eq!(snapshot.state, CapabilitySnapshotState::Degraded);
        assert!(snapshot
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "directory_read_failed"));
    }
}
