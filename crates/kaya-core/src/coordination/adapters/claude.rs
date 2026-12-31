use std::collections::BTreeMap;

use serde_json::Value;

use crate::coordination::capabilities::{
    CapabilityInvocation, CapabilityKind, CapabilityScope, CapabilitySource,
};

use super::common::{
    frontmatter, relative_file_name, resolve_overrides, tool_restrictions, OverrideMode,
    RootReader, ScanBuilder, ScannedFile,
};

pub fn scan(
    project: &RootReader,
    users: &[RootReader],
    _extras: &[RootReader],
    builder: &mut ScanBuilder,
) {
    for user in users
        .iter()
        .filter(|root| root.root_id() == "claude-config")
    {
        scan_settings(user, "settings.json", CapabilityScope::User, builder);
        scan_single_rule(user, "CLAUDE.md", CapabilityScope::User, builder);
        scan_skills(user, "skills", CapabilityScope::User, builder);
        scan_subagents(user, "agents", CapabilityScope::User, builder);
    }
    scan_settings(
        project,
        ".claude/settings.json",
        CapabilityScope::Project,
        builder,
    );
    scan_settings(
        project,
        ".claude/settings.local.json",
        CapabilityScope::Project,
        builder,
    );
    scan_rules(project, CapabilityScope::Project, builder);
    scan_skills(project, ".claude/skills", CapabilityScope::Project, builder);
    scan_subagents(project, ".claude/agents", CapabilityScope::Project, builder);
    scan_mcp(project, users, builder);
    let mut capabilities = Vec::new();
    let mut other = Vec::new();
    for definition in builder.definitions.drain(..) {
        if matches!(
            definition.kind,
            CapabilityKind::Skill | CapabilityKind::Subagent
        ) {
            capabilities.push(definition);
        } else {
            other.push(definition);
        }
    }
    builder.definitions = other;
    builder.definitions.extend(resolve_overrides(
        capabilities,
        OverrideMode::UnknownOnDuplicate,
        |_| 0,
    ));
}

fn scan_settings(
    root: &RootReader,
    path: &str,
    _scope: CapabilityScope,
    builder: &mut ScanBuilder,
) {
    let Some(file) = read_json(root, path, builder) else {
        return;
    };
    if let Some(model) = file.value.get("model").and_then(Value::as_str) {
        builder.declared("model", model, &file.file.source);
    }
    if let Some(mode) = file
        .value
        .get("permissions")
        .and_then(Value::as_object)
        .and_then(|permissions| permissions.get("defaultMode"))
        .and_then(Value::as_str)
    {
        builder.declared("permission", mode, &file.file.source);
    }
}

struct JsonFile {
    file: ScannedFile,
    value: Value,
}

fn read_json(root: &RootReader, path: &str, builder: &mut ScanBuilder) -> Option<JsonFile> {
    let file = match root.read(path) {
        Ok(Some(file)) => file,
        Ok(None) => return None,
        Err(error) => {
            builder.scan_failure(error.code);
            return None;
        }
    };
    match file.json() {
        Ok(value) => Some(JsonFile { file, value }),
        Err(error) => {
            builder.diagnostic_at(error.code, file.source);
            None
        }
    }
}

fn scan_rules(root: &RootReader, scope: CapabilityScope, builder: &mut ScanBuilder) {
    for path in ["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"] {
        scan_single_rule(root, path, scope, builder);
    }
    for file in root.markdown_files(".claude/rules", false, builder) {
        add_rule(file, scope, builder);
    }
}

fn scan_single_rule(
    root: &RootReader,
    path: &str,
    scope: CapabilityScope,
    builder: &mut ScanBuilder,
) {
    match root.read(path) {
        Ok(Some(file)) => add_rule(file, scope, builder),
        Ok(None) => {}
        Err(error) => builder.scan_failure(error.code),
    }
}

fn add_rule(file: ScannedFile, scope: CapabilityScope, builder: &mut ScanBuilder) {
    builder.definition(
        CapabilityKind::Rule,
        &format!("rule:{}", file.source.relative_path),
        scope,
        CapabilityInvocation::Automatic,
        true,
        Default::default(),
        file.source,
    );
}

fn scan_skills(
    root: &RootReader,
    directory: &str,
    scope: CapabilityScope,
    builder: &mut ScanBuilder,
) {
    for file in root.markdown_files(directory, true, builder) {
        if relative_file_name(&file.source.relative_path) != Some("SKILL.md")
            || !direct_skill_path(&file.source.relative_path, directory)
        {
            continue;
        }
        let metadata = frontmatter(&file.text);
        let valid = metadata.valid
            && metadata.string("name").is_some()
            && metadata.string("description").is_some();
        if !valid {
            builder.diagnostic_at("invalid_skill_frontmatter", file.source);
            continue;
        }
        let Some(name) = metadata.string("name") else {
            continue;
        };
        let disable_model =
            metadata.bool_aliases(&["disable-model-invocation", "disableModelInvocation"]);
        let user_invocable = metadata.bool_aliases(&["user-invocable"]);
        let invocation = match (disable_model, user_invocable) {
            (Ok(disable_model), Ok(user_invocable)) => {
                match (
                    disable_model.unwrap_or(false),
                    user_invocable.unwrap_or(true),
                ) {
                    (true, false) => CapabilityInvocation::Disabled,
                    (true, true) => CapabilityInvocation::Manual,
                    (false, _) => CapabilityInvocation::Automatic,
                }
            }
            _ => {
                builder.diagnostic_at("invalid_skill_flags", file.source.clone());
                CapabilityInvocation::Unknown
            }
        };
        let restrictions = tool_restrictions(metadata.strings("allowed-tools"), None);
        builder.definition(
            CapabilityKind::Skill,
            &name,
            scope,
            invocation,
            true,
            restrictions,
            file.source,
        );
    }
}

fn direct_skill_path(path: &str, directory: &str) -> bool {
    path.strip_prefix(directory)
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.strip_suffix("/SKILL.md"))
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

fn scan_subagents(
    root: &RootReader,
    directory: &str,
    scope: CapabilityScope,
    builder: &mut ScanBuilder,
) {
    for file in root.markdown_files(directory, false, builder) {
        let metadata = frontmatter(&file.text);
        if !metadata.valid
            || metadata.string("name").is_none()
            || metadata.string("description").is_none()
        {
            builder.diagnostic_at("invalid_subagent_frontmatter", file.source);
            continue;
        }
        let Some(name) = metadata.string("name") else {
            continue;
        };
        let restrictions = tool_restrictions(
            metadata.strings("tools"),
            metadata.strings("disallowedTools"),
        );
        builder.definition(
            CapabilityKind::Subagent,
            &name,
            scope,
            CapabilityInvocation::Automatic,
            true,
            restrictions,
            file.source,
        );
    }
}

#[derive(Clone)]
struct McpDeclaration {
    name: String,
    enabled: bool,
    scope: CapabilityScope,
    source: CapabilitySource,
    rank: u8,
}

fn scan_mcp(project: &RootReader, users: &[RootReader], builder: &mut ScanBuilder) {
    let mut declarations = BTreeMap::<String, McpDeclaration>::new();
    if let Some(file) = read_json(project, ".mcp.json", builder) {
        collect_mcp(
            &file.value,
            CapabilityScope::Project,
            &file.file.source,
            1,
            &mut declarations,
            builder,
        );
    }
    for user in users.iter().filter(|root| root.root_id() == "claude-local") {
        let Some(file) = read_json(user, ".claude.json", builder) else {
            continue;
        };
        collect_mcp(
            &file.value,
            CapabilityScope::User,
            &file.file.source,
            0,
            &mut declarations,
            builder,
        );
        if let Some(local) = file
            .value
            .get("projects")
            .and_then(Value::as_object)
            .and_then(|projects| projects.get(&builder.project.canonical_root))
        {
            collect_mcp(
                local,
                CapabilityScope::Project,
                &file.file.source,
                2,
                &mut declarations,
                builder,
            );
        }
    }
    for declaration in declarations.into_values() {
        builder.definition(
            CapabilityKind::Mcp,
            &declaration.name,
            declaration.scope,
            CapabilityInvocation::Unknown,
            declaration.enabled,
            Default::default(),
            declaration.source,
        );
    }
}

fn collect_mcp(
    value: &Value,
    scope: CapabilityScope,
    source: &CapabilitySource,
    rank: u8,
    declarations: &mut BTreeMap<String, McpDeclaration>,
    builder: &mut ScanBuilder,
) {
    let Some(servers) = value.get("mcpServers").and_then(Value::as_object) else {
        return;
    };
    for (name, server) in servers {
        let enabled = server.get("enabled").and_then(Value::as_bool).unwrap_or(
            !server
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
        let declaration = McpDeclaration {
            name: name.clone(),
            enabled,
            scope,
            source: source.clone(),
            rank,
        };
        if declarations
            .get(name)
            .is_none_or(|current| declaration.rank >= current.rank)
        {
            declarations.insert(name.clone(), declaration);
        } else {
            builder.diagnostic("mcp_scope_conflict");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::capabilities::{
        AuthorizedRoot, AuthorizedRootKind, ProjectAccessGrant,
    };
    use crate::coordination::model::{Project, ProjectEnrollment, ProjectKind};
    use chrono::Utc;
    use tempfile::tempdir;

    fn write(path: &std::path::Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    fn fixture() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::path::PathBuf,
        RootReader,
        Vec<RootReader>,
        ScanBuilder,
    ) {
        let directory = tempdir().expect("tempdir");
        let project_root = directory.path().join("project");
        let user_root = directory.path().join("claude");
        std::fs::create_dir(&project_root).expect("project");
        std::fs::create_dir(&user_root).expect("user");
        let project = Project {
            project_id: "prj-claude".into(),
            device_id: "device".into(),
            canonical_root: project_root.to_string_lossy().into_owned(),
            kind: ProjectKind::Directory,
            parent_id: None,
            aliases: vec![],
            enrollment: ProjectEnrollment::Enrolled,
            revision: 1,
        };
        let grant = ProjectAccessGrant {
            project_id: project.project_id.clone(),
            agent_id: "claude-code".into(),
            include_user_config: true,
            user_roots: vec![],
            extra_roots: vec![],
            granted_at: Utc::now(),
            revision: 1,
        };
        let project_reader = RootReader::project(&project).expect("project reader");
        let users = vec![RootReader::open(&AuthorizedRoot {
            root_id: "claude-config".into(),
            path: user_root.clone(),
            kind: AuthorizedRootKind::Directory,
        })
        .expect("user reader")];
        let builder = ScanBuilder::new(project, grant, Utc::now());
        (
            directory,
            project_root,
            user_root,
            project_reader,
            users,
            builder,
        )
    }

    #[test]
    fn settings_local_overrides_project_and_user() {
        let (_directory, project_root, user_root, project, users, mut builder) = fixture();
        write(
            &user_root.join("settings.json"),
            r#"{"model":"user","permissions":{"defaultMode":"manual"}}"#,
        );
        write(
            &project_root.join(".claude/settings.json"),
            r#"{"model":"project"}"#,
        );
        write(
            &project_root.join(".claude/settings.local.json"),
            r#"{"model":"local"}"#,
        );
        scan(&project, &users, &[], &mut builder);
        let snapshot = builder.finish().snapshot;
        assert_eq!(snapshot.declared.fields["model"].value, "local");
        assert_eq!(snapshot.declared.fields["permission"].value, "manual");
    }

    #[test]
    fn disable_model_invocation_is_manual_and_duplicate_scope_is_unknown() {
        let (_directory, project_root, user_root, project, users, mut builder) = fixture();
        let skill = "---\nname: review\ndescription: review code\ndisable-model-invocation: true\nallowed-tools: Read\n---\nbody";
        write(&project_root.join(".claude/skills/review/SKILL.md"), skill);
        write(&user_root.join("skills/review/SKILL.md"), skill);
        scan(&project, &users, &[], &mut builder);
        let snapshot = builder.finish().snapshot;
        let skills: Vec<_> = snapshot
            .definitions
            .iter()
            .filter(|definition| definition.kind == CapabilityKind::Skill)
            .collect();
        assert_eq!(skills.len(), 2);
        assert!(skills
            .iter()
            .all(|skill| skill.invocation == CapabilityInvocation::Manual));
        assert!(skills
            .iter()
            .all(|skill| skill.conflict.as_deref() == Some("scope_precedence_unknown")));
    }

    #[test]
    fn user_rules_do_not_include_project_only_files() {
        let (_directory, _project_root, user_root, project, users, mut builder) = fixture();
        write(&user_root.join("CLAUDE.md"), "user rule");
        write(&user_root.join("CLAUDE.local.md"), "not a user-scope rule");
        write(
            &user_root.join(".claude/CLAUDE.md"),
            "not a user-scope rule",
        );
        scan(&project, &users, &[], &mut builder);
        let snapshot = builder.finish().snapshot;
        let rules: Vec<_> = snapshot
            .definitions
            .iter()
            .filter(|definition| definition.kind == CapabilityKind::Rule)
            .collect();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].source.relative_path, "CLAUDE.md");
    }

    #[test]
    fn mcp_snapshot_contains_no_server_parameters_or_secrets() {
        let (_directory, project_root, _user_root, project, users, mut builder) = fixture();
        write(
            &project_root.join(".mcp.json"),
            r#"{"mcpServers":{"private":{"command":"secret-command","args":["token"],"env":{"API_KEY":"secret"},"url":"https://private.invalid","enabled":true}}}"#,
        );
        scan(&project, &users, &[], &mut builder);
        let snapshot = builder.finish().snapshot;
        assert_eq!(snapshot.definitions.len(), 1);
        assert_eq!(snapshot.definitions[0].name, "private");
        let serialized = serde_json::to_string(&snapshot).expect("json");
        for forbidden in [
            "secret-command",
            "API_KEY",
            "private.invalid",
            "args",
            "env",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
    }
}
