use super::common::{
    clean, frontmatter, relative_file_name, resolve_overrides, tool_restrictions, OverrideMode,
    RootReader, ScanBuilder, ScannedFile,
};
use crate::coordination::capabilities::{
    CapabilityInvocation, CapabilityKind, CapabilityRestrictions, CapabilityScope,
};

pub fn scan(
    project: &RootReader,
    users: &[RootReader],
    _extras: &[RootReader],
    builder: &mut ScanBuilder,
) {
    for user in users
        .iter()
        .filter(|reader| reader.root_id() == "codex-config")
    {
        scan_config(user, "config.toml", None, builder);
        scan_config(user, "kaya.config.toml", Some("kaya"), builder);
    }

    let skill_start = builder.definitions.len();
    scan_skills(project, ".agents/skills", CapabilityScope::Project, builder);
    for user in users
        .iter()
        .filter(|reader| reader.root_id() == "codex-config")
    {
        scan_skills(user, "skills", CapabilityScope::User, builder);
    }
    let skills = resolve_overrides(
        builder.definitions.split_off(skill_start),
        OverrideMode::UnknownOnDuplicate,
        |_| 0,
    );
    builder.definitions.extend(skills);

    match project.read("AGENTS.override.md") {
        Ok(Some(file)) => add_rule(file, builder),
        Ok(None) => match project.read("AGENTS.md") {
            Ok(Some(file)) => add_rule(file, builder),
            Ok(None) => {}
            Err(error) => builder.scan_failure(error.code),
        },
        Err(error) => builder.scan_failure(error.code),
    }
    builder
        .declared
        .coverage
        .insert("cli_managed_session_overrides_unknown".into());
}

fn scan_config(reader: &RootReader, path: &str, profile: Option<&str>, builder: &mut ScanBuilder) {
    let file = match reader.read(path) {
        Ok(Some(file)) => file,
        Ok(None) => return,
        Err(error) => {
            builder.scan_failure(error.code);
            return;
        }
    };
    let config = match file.toml() {
        Ok(config) => config,
        Err(error) => {
            builder.diagnostic_at(error.code, file.source);
            return;
        }
    };
    for (key, field) in [
        ("model", "model"),
        ("model_reasoning_effort", "thinking"),
        ("approval_policy", "approval_policy"),
        ("sandbox_mode", "sandbox_mode"),
    ] {
        if let Some(value) = config.get(key).and_then(toml::Value::as_str) {
            builder.declared_in_profile(profile, field, value, &file.source);
        }
    }
    if let Some(servers) = config.get("mcp_servers").and_then(toml::Value::as_table) {
        for (name, declaration) in servers {
            let enabled = match declaration
                .as_table()
                .and_then(|table| table.get("enabled"))
            {
                Some(value) => match value.as_bool() {
                    Some(value) => value,
                    None => {
                        builder.diagnostic_at("invalid_mcp_declaration", file.source.clone());
                        continue;
                    }
                },
                None => true,
            };
            builder.definition(
                CapabilityKind::Mcp,
                name,
                CapabilityScope::User,
                CapabilityInvocation::Automatic,
                enabled,
                CapabilityRestrictions::default(),
                file.source.clone(),
            );
        }
    }
}

fn scan_skills(reader: &RootReader, path: &str, scope: CapabilityScope, builder: &mut ScanBuilder) {
    for file in reader.markdown_files(path, true, builder) {
        if relative_file_name(&file.source.relative_path) != Some("SKILL.md") {
            continue;
        }
        let metadata = frontmatter(&file.text);
        let name = metadata.string("name").and_then(|value| clean(&value, 256));
        let description = metadata
            .string("description")
            .and_then(|value| clean(&value, 4096));
        if !metadata.valid || name.is_none() || description.is_none() {
            builder.diagnostic_at("invalid_skill_metadata", file.source);
            continue;
        }
        let enabled = match metadata.bool("enabled") {
            Some(enabled) => enabled,
            None if metadata.fields.contains_key("enabled") => {
                builder.diagnostic_at("invalid_skill_flags", file.source.clone());
                // 保留该 scope 的 unknown 定义，不能因解析失败回退到另一份自动能力。
                true
            }
            None => true,
        };
        builder.definition(
            CapabilityKind::Skill,
            &name.expect("validated name"),
            scope,
            CapabilityInvocation::Unknown,
            enabled,
            tool_restrictions(metadata.strings("tools"), None),
            file.source,
        );
    }
}

fn add_rule(file: ScannedFile, builder: &mut ScanBuilder) {
    builder.definition(
        CapabilityKind::Rule,
        "AGENTS",
        CapabilityScope::Project,
        CapabilityInvocation::Automatic,
        true,
        CapabilityRestrictions::default(),
        file.source,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::capabilities::{
        AuthorizedRoot, AuthorizedRootKind, ProjectAccessGrant,
    };
    use crate::coordination::model::{Project, ProjectEnrollment, ProjectKind};
    use chrono::Utc;
    use tempfile::{tempdir, TempDir};

    fn fixture() -> (TempDir, RootReader, RootReader, ScanBuilder) {
        let directory = tempdir().expect("tempdir");
        let project_root = directory.path().join("project");
        let user_root = directory.path().join("codex");
        std::fs::create_dir(&project_root).expect("project");
        std::fs::create_dir(&user_root).expect("user");
        let project = Project {
            project_id: "prj_codex".into(),
            device_id: "device-a".into(),
            canonical_root: project_root
                .canonicalize()
                .expect("canonical")
                .to_string_lossy()
                .into_owned(),
            kind: ProjectKind::Directory,
            parent_id: None,
            aliases: vec!["project".into()],
            enrollment: ProjectEnrollment::Enrolled,
            revision: 2,
        };
        let grant = ProjectAccessGrant {
            project_id: project.project_id.clone(),
            agent_id: "codex".into(),
            include_user_config: true,
            user_roots: vec![AuthorizedRoot {
                root_id: "codex-config".into(),
                path: user_root.clone(),
                kind: AuthorizedRootKind::Directory,
            }],
            extra_roots: vec![],
            granted_at: Utc::now(),
            revision: 1,
        };
        let project_reader = RootReader::project(&project).expect("project reader");
        let user_reader = RootReader::open(&grant.user_roots[0]).expect("user reader");
        let builder = ScanBuilder::new(project, grant, Utc::now());
        (directory, project_reader, user_reader, builder)
    }

    #[test]
    fn base_and_kaya_profile_stay_separate_and_mcp_secrets_never_enter_snapshot() {
        let (_directory, project, user, mut builder) = fixture();
        let user_root = builder.grant.user_roots[0].path.clone();
        std::fs::write(
            user_root.join("config.toml"),
            r#"model = "base-model"
model_reasoning_effort = "low"
approval_policy = "on-request"
sandbox_mode = "read-only"
[mcp_servers.github]
command = "secret-command"
enabled = true
env = { TOKEN = "sk-test-secret" }
headers = { Authorization = "Bearer secret" }
"#,
        )
        .expect("base config");
        std::fs::write(
            user_root.join("kaya.config.toml"),
            "model = \"kaya-model\"\nmodel_reasoning_effort = \"high\"\n",
        )
        .expect("profile");

        scan(&project, &[user], &[], &mut builder);
        let outcome = builder.finish();
        assert_eq!(
            outcome.snapshot.declared.fields["model"].value,
            "base-model"
        );
        assert_eq!(
            outcome.snapshot.declared.profiles["kaya"]["model"].value,
            "kaya-model"
        );
        let mcp: Vec<_> = outcome
            .snapshot
            .definitions
            .iter()
            .filter(|definition| definition.kind == CapabilityKind::Mcp)
            .collect();
        assert_eq!(mcp.len(), 1);
        assert_eq!(mcp[0].name, "github");
        assert!(mcp[0].enabled);
        let serialized = serde_json::to_string(&outcome.snapshot).expect("json");
        for forbidden in [
            "secret-command",
            "sk-test-secret",
            "Bearer secret",
            "Authorization",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
        assert!(outcome
            .snapshot
            .declared
            .coverage
            .contains("cli_managed_session_overrides_unknown"));
    }

    #[test]
    fn override_rule_wins_and_skill_invocation_remains_unknown() {
        let (_directory, project, user, mut builder) = fixture();
        let project_root = std::path::PathBuf::from(&builder.project.canonical_root);
        std::fs::write(project_root.join("AGENTS.md"), "ordinary").expect("rule");
        std::fs::write(project_root.join("AGENTS.override.md"), "override").expect("override");
        let skill = builder.grant.user_roots[0]
            .path
            .join("skills")
            .join("review");
        std::fs::create_dir_all(&skill).expect("skill dir");
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: review\ndescription: review code\ntools: [Read, Bash]\n---\nbody",
        )
        .expect("skill");

        scan(&project, &[user], &[], &mut builder);
        let outcome = builder.finish();
        let rules: Vec<_> = outcome
            .snapshot
            .definitions
            .iter()
            .filter(|definition| definition.kind == CapabilityKind::Rule)
            .collect();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].source.relative_path, "AGENTS.override.md");
        let skill = outcome
            .snapshot
            .definitions
            .iter()
            .find(|definition| definition.kind == CapabilityKind::Skill)
            .expect("skill");
        assert_eq!(skill.invocation, CapabilityInvocation::Unknown);
        assert!(skill
            .restrictions
            .model_capabilities
            .contains(&crate::coordination::capabilities::ModelCapabilityRequirement::ToolUse));
    }
}
