use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use crate::coordination::capabilities::{
    CapabilityDefinition, CapabilityInvocation, CapabilityKind, CapabilityRestrictions,
    CapabilityScope, CapabilitySource,
};

use super::common::{
    clean, clean_source, frontmatter, resolve_overrides, resolve_overrides_by_name,
    tool_restrictions, OverrideMode, RootReader, ScanBuilder, ScannedFile,
};

pub fn scan(
    project: &RootReader,
    users: &[RootReader],
    extras: &[RootReader],
    builder: &mut ScanBuilder,
) {
    scan_config(project, users, builder);
    scan_rules(project, users, builder);
    scan_skills(project, users, extras, builder);
    scan_subagents(project, users, extras, builder);
    scan_mcp(project, users, builder);
}

fn scan_config(project: &RootReader, users: &[RootReader], builder: &mut ScanBuilder) {
    for reader in users
        .iter()
        .filter(|reader| reader.root_id() == "kimi-config")
    {
        if let Some(file) = builder.read(reader, "config.toml") {
            match file.toml() {
                Ok(table) => config_fields(builder, &table, &file.source, None),
                Err(error) => diagnostic_at(builder, error.code, file.source),
            }
        }
        if let Some(file) = builder.read(reader, ".kimi-code/config.toml") {
            match file.toml() {
                Ok(table) => config_fields(builder, &table, &file.source, Some("legacy_kaya")),
                Err(error) => diagnostic_at(builder, error.code, file.source),
            }
        }
    }
    if let Some(file) = builder.read(project, ".kimi-code/local.toml") {
        if let Err(error) = file.toml() {
            diagnostic_at(builder, error.code, file.source);
        }
    }
}

fn config_fields(
    builder: &mut ScanBuilder,
    table: &toml::Table,
    source: &CapabilitySource,
    profile: Option<&str>,
) {
    let Some(source) = clean_source(source) else {
        builder.diagnostic("invalid_capability_source");
        return;
    };
    let source = &source;
    for (key, field) in [
        ("default_model", "model"),
        ("default_permission_mode", "permission"),
        ("default_plan_mode", "plan_mode"),
    ] {
        if let Some(value) = table.get(key).and_then(toml::Value::as_str) {
            builder.declared_in_profile(profile, field, value, source);
        }
    }
    if let Some(thinking) = table.get("thinking") {
        match thinking {
            toml::Value::Boolean(value) => {
                builder.declared_in_profile(
                    profile,
                    "thinking",
                    if *value { "true" } else { "false" },
                    source,
                );
            }
            toml::Value::Table(table) => {
                if let Some(value) = table.get("effort").and_then(toml::Value::as_str) {
                    builder.declared_in_profile(profile, "thinking", value, source);
                } else if let Some(value) = table.get("enabled").and_then(toml::Value::as_bool) {
                    builder.declared_in_profile(
                        profile,
                        "thinking",
                        if value { "true" } else { "false" },
                        source,
                    );
                }
            }
            _ => diagnostic_at(builder, "invalid_thinking_declaration", source.clone()),
        }
    } else if let Some(value) = table.get("default_thinking").and_then(toml::Value::as_bool) {
        builder.declared_in_profile(
            profile,
            "thinking",
            if value { "true" } else { "false" },
            source,
        );
    }

    let mut model_capabilities = Vec::new();
    if let Some(models) = table.get("models").and_then(toml::Value::as_table) {
        for (model, definition) in models.iter().take(64) {
            let Some(model) = clean(model, 128) else {
                builder.diagnostic("invalid_model_declaration");
                continue;
            };
            let Some(capabilities) = definition
                .get("capabilities")
                .and_then(toml::Value::as_array)
            else {
                continue;
            };
            let capabilities = capabilities
                .iter()
                .filter_map(toml::Value::as_str)
                .filter_map(|value| clean(value, 32))
                .collect::<Vec<_>>();
            if capabilities.is_empty() {
                continue;
            }
            model_capabilities.push(format!("{model}={}", capabilities.join(",")));
        }
    }
    if !model_capabilities.is_empty() {
        model_capabilities.sort();
        let summary = model_capabilities.join(";");
        builder.declared_in_profile(profile, "models.capabilities", &summary, source);
    }

    for (key, value) in table {
        if !key.starts_with("extra_") || !key.ends_with("_dirs") {
            continue;
        }
        let Some(paths) = value.as_array() else {
            diagnostic_at(builder, "invalid_extra_root_declaration", source.clone());
            continue;
        };
        for path in paths.iter().filter_map(toml::Value::as_str).take(32) {
            let authorized = builder
                .grant
                .extra_roots
                .iter()
                .any(|root| Path::new(path).is_absolute() && root.path == Path::new(path));
            if !authorized {
                builder.diagnostic("extra_root_not_authorized");
            }
        }
    }
}

fn scan_rules(project: &RootReader, users: &[RootReader], builder: &mut ScanBuilder) {
    for path in ["AGENTS.md", ".kimi-code/AGENTS.md"] {
        add_rule(project, path, CapabilityScope::Project, builder);
    }
    for reader in users {
        match reader.root_id() {
            "kimi-config" | "shared-agents" => {
                add_rule(reader, "AGENTS.md", CapabilityScope::User, builder)
            }
            _ => {}
        }
    }
}

fn add_rule(reader: &RootReader, path: &str, scope: CapabilityScope, builder: &mut ScanBuilder) {
    if let Some(file) = builder.read(reader, path) {
        let Some(source) = clean_source(&file.source) else {
            builder.diagnostic("invalid_capability_source");
            return;
        };
        builder.definition(
            CapabilityKind::Rule,
            path,
            scope,
            CapabilityInvocation::Automatic,
            true,
            CapabilityRestrictions::default(),
            source,
        );
    }
}

fn scan_skills(
    project: &RootReader,
    users: &[RootReader],
    extras: &[RootReader],
    builder: &mut ScanBuilder,
) {
    let mut definitions = Vec::new();
    for base in [".kimi-code/skills", ".agents/skills"] {
        collect_skills(
            project,
            base,
            CapabilityScope::Project,
            &mut definitions,
            builder,
        );
    }
    for reader in users {
        let base = match reader.root_id() {
            "kimi-config" | "shared-agents" => "skills",
            _ => continue,
        };
        collect_skills(
            reader,
            base,
            CapabilityScope::User,
            &mut definitions,
            builder,
        );
    }
    for reader in extras {
        collect_skills(
            reader,
            "",
            CapabilityScope::Extra,
            &mut definitions,
            builder,
        );
    }
    let definitions = resolve_overrides_by_name(
        definitions,
        OverrideMode::ScopePriority,
        |scope| match scope {
            CapabilityScope::Project => 3,
            CapabilityScope::User => 2,
            CapabilityScope::Extra => 1,
            CapabilityScope::Builtin => 0,
        },
        str::to_lowercase,
    );
    builder.definitions.extend(definitions);
}

fn collect_skills(
    reader: &RootReader,
    base: &str,
    scope: CapabilityScope,
    output: &mut Vec<CapabilityDefinition>,
    builder: &mut ScanBuilder,
) {
    let files = reader.markdown_files(if base.is_empty() { "." } else { base }, true, builder);
    let mut local = BTreeMap::<String, Vec<(bool, CapabilityDefinition)>>::new();
    for mut file in files {
        let relative = if base.is_empty() {
            file.source
                .relative_path
                .strip_prefix("./")
                .unwrap_or(&file.source.relative_path)
                .to_owned()
        } else {
            let Some(relative) = file.source.relative_path.strip_prefix(base) else {
                continue;
            };
            relative.trim_start_matches('/').to_owned()
        };
        if base.is_empty() {
            file.source.relative_path = relative.clone();
        }
        let components = relative.split('/').collect::<Vec<_>>();
        let (file_stem, directory_form) = match components.as_slice() {
            [file] if file.ends_with(".md") && *file != "SKILL.md" => {
                (file.trim_end_matches(".md").to_owned(), false)
            }
            [directory, "SKILL.md"] => ((*directory).to_owned(), true),
            _ => continue,
        };
        let parsed = frontmatter(&file.text);
        let text = file.text.strip_prefix('\u{feff}').unwrap_or(&file.text);
        let has_frontmatter = text.lines().next().map(str::trim) == Some("---");
        if (directory_form || has_frontmatter) && !parsed.valid {
            // Unknown metadata cannot establish which lower-priority skill it shadows.
            builder.scan_failure_at("invalid_skill_metadata", file.source);
            continue;
        }
        let name = parsed
            .string("name")
            .or_else(|| (!directory_form).then_some(file_stem));
        let Some(name) = name.and_then(|value| clean(&value, 256)) else {
            builder.scan_failure_at("invalid_skill_metadata", file.source);
            continue;
        };
        // 扁平技能的 description 可回退正文首个非空行；只验证存在性，不保留正文。
        let description_present = parsed.string("description").is_some()
            || (!directory_form && first_body_line(text, has_frontmatter).is_some());
        if !description_present {
            builder.scan_failure_at("invalid_skill_metadata", file.source);
            continue;
        }
        let disabled = parsed.bool_aliases(&[
            "disableModelInvocation",
            "disable-model-invocation",
            "disable_model_invocation",
        ]);
        let enabled = parsed.bool_aliases(&["enabled"]);
        let flags_known = disabled.is_ok() && enabled.is_ok();
        if !flags_known {
            diagnostic_at(builder, "invalid_skill_flags", file.source.clone());
        }
        let disabled = disabled.ok().flatten().unwrap_or(false)
            || parsed.string("type").as_deref() == Some("flow");
        let enabled = enabled.ok().flatten().unwrap_or(true);
        let restrictions = tool_restrictions(
            parsed
                .strings("allowed-tools")
                .or_else(|| parsed.strings("tools")),
            None,
        );
        if let Some(definition) = make_definition(
            builder,
            CapabilityKind::Skill,
            &name,
            scope,
            if !flags_known {
                CapabilityInvocation::Unknown
            } else if disabled {
                CapabilityInvocation::Manual
            } else {
                CapabilityInvocation::Automatic
            },
            enabled,
            restrictions,
            file.source,
        ) {
            local
                .entry(name.to_lowercase())
                .or_default()
                .push((directory_form, definition));
        }
    }
    for (_, mut candidates) in local {
        if candidates.iter().any(|(directory, _)| *directory) {
            candidates.retain(|(directory, _)| *directory);
        }
        output.extend(candidates.into_iter().map(|(_, definition)| definition));
    }
}

fn first_body_line(text: &str, has_frontmatter: bool) -> Option<&str> {
    let mut lines = text.lines();
    if has_frontmatter {
        lines.next();
        for line in lines.by_ref() {
            if line.trim() == "---" {
                break;
            }
        }
    }
    lines.map(str::trim).find(|line| !line.is_empty())
}

fn scan_subagents(
    project: &RootReader,
    users: &[RootReader],
    extras: &[RootReader],
    builder: &mut ScanBuilder,
) {
    let mut definitions = Vec::new();
    for base in [".kimi-code/agents", ".agents/agents"] {
        collect_subagents(
            project,
            base,
            CapabilityScope::Project,
            &mut definitions,
            builder,
        );
    }
    for reader in users {
        let base = match reader.root_id() {
            "kimi-config" | "shared-agents" => "agents",
            _ => continue,
        };
        collect_subagents(
            reader,
            base,
            CapabilityScope::User,
            &mut definitions,
            builder,
        );
    }
    for reader in extras {
        collect_subagents(
            reader,
            "",
            CapabilityScope::Extra,
            &mut definitions,
            builder,
        );
    }
    let definitions =
        resolve_overrides(
            definitions,
            OverrideMode::ScopePriority,
            |scope| match scope {
                CapabilityScope::Project => 3,
                CapabilityScope::Extra => 2,
                CapabilityScope::User => 1,
                CapabilityScope::Builtin => 0,
            },
        );
    builder.definitions.extend(definitions);
}

fn collect_subagents(
    reader: &RootReader,
    base: &str,
    scope: CapabilityScope,
    output: &mut Vec<CapabilityDefinition>,
    builder: &mut ScanBuilder,
) {
    for mut file in reader.markdown_files(if base.is_empty() { "." } else { base }, true, builder) {
        if base.is_empty() {
            let relative = file
                .source
                .relative_path
                .strip_prefix("./")
                .unwrap_or(&file.source.relative_path)
                .to_owned();
            file.source.relative_path = relative;
        }
        let parsed = frontmatter(&file.text);
        let Some(name) = parsed.string("name").and_then(|value| clean(&value, 256)) else {
            diagnostic_at(builder, "invalid_subagent_metadata", file.source);
            continue;
        };
        if !parsed.valid {
            diagnostic_at(builder, "invalid_subagent_metadata", file.source);
            continue;
        }
        let restrictions =
            tool_restrictions(parsed.strings("tools"), parsed.strings("disallowedTools"));
        let enabled = parsed.bool_aliases(&["enabled"]);
        let invocation = if enabled.is_ok() {
            CapabilityInvocation::Automatic
        } else {
            diagnostic_at(builder, "invalid_subagent_flags", file.source.clone());
            CapabilityInvocation::Unknown
        };
        if let Some(definition) = make_definition(
            builder,
            CapabilityKind::Subagent,
            &name,
            scope,
            invocation,
            enabled.ok().flatten().unwrap_or(true),
            restrictions,
            file.source,
        ) {
            output.push(definition);
        }
    }
}

fn scan_mcp(project: &RootReader, users: &[RootReader], builder: &mut ScanBuilder) {
    let mut definitions = Vec::new();
    for reader in users
        .iter()
        .filter(|reader| reader.root_id() == "kimi-config")
    {
        if let Some(file) = builder.read(reader, "mcp.json") {
            collect_mcp(&file, CapabilityScope::User, &mut definitions, builder);
        }
    }
    if let Some(file) = builder.read(project, ".kimi-code/mcp.json") {
        collect_mcp(&file, CapabilityScope::Project, &mut definitions, builder);
    }
    let definitions =
        resolve_overrides(
            definitions,
            OverrideMode::ScopePriority,
            |scope| match scope {
                CapabilityScope::Project => 2,
                CapabilityScope::User => 1,
                _ => 0,
            },
        );
    builder.definitions.extend(definitions);
}

fn collect_mcp(
    file: &ScannedFile,
    scope: CapabilityScope,
    output: &mut Vec<CapabilityDefinition>,
    builder: &mut ScanBuilder,
) {
    let Ok(value) = file.json() else {
        diagnostic_at(builder, "invalid_mcp_configuration", file.source.clone());
        return;
    };
    let Some(servers) = value.get("mcpServers").and_then(Value::as_object) else {
        diagnostic_at(builder, "invalid_mcp_configuration", file.source.clone());
        return;
    };
    for (name, server) in servers.iter().take(128) {
        let enabled = server
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if let Some(definition) = make_definition(
            builder,
            CapabilityKind::Mcp,
            name,
            scope,
            CapabilityInvocation::Unknown,
            enabled,
            CapabilityRestrictions::default(),
            file.source.clone(),
        ) {
            output.push(definition);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn make_definition(
    builder: &mut ScanBuilder,
    kind: CapabilityKind,
    name: &str,
    scope: CapabilityScope,
    invocation: CapabilityInvocation,
    enabled: bool,
    restrictions: CapabilityRestrictions,
    source: CapabilitySource,
) -> Option<CapabilityDefinition> {
    let name = clean(name, 256)?;
    let source = clean_source(&source)?;
    let id = crate::coordination::capabilities::stable_hash(&(
        &builder.project.project_id,
        &builder.grant.agent_id,
        kind,
        &name,
        scope,
        &source.root_id,
        &source.relative_path,
    ));
    Some(CapabilityDefinition {
        definition_id: format!("cap_{}", &id[..32]),
        agent_id: builder.grant.agent_id.clone(),
        project_id: Some(builder.project.project_id.clone()),
        kind,
        name,
        scope,
        invocation,
        enabled,
        restrictions,
        source,
        observed_at: builder.now,
        conflict: None,
    })
}

fn diagnostic_at(builder: &mut ScanBuilder, code: &str, source: CapabilitySource) {
    if let Some(source) = clean_source(&source) {
        builder.diagnostic_at(code, source);
    } else {
        builder.diagnostic(code);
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

    struct Fixture {
        _directory: tempfile::TempDir,
        project: RootReader,
        users: Vec<RootReader>,
        extras: Vec<RootReader>,
        builder: ScanBuilder,
    }

    fn fixture() -> Fixture {
        let directory = tempdir().expect("tempdir");
        let root = directory.path().join("project");
        let user = directory.path().join("kimi-home");
        let extra = directory.path().join("extra");
        std::fs::create_dir_all(&root).expect("project");
        std::fs::create_dir_all(&user).expect("user");
        std::fs::create_dir_all(&extra).expect("extra");
        let project_model = Project {
            project_id: "prj-kimi".into(),
            device_id: "device-a".into(),
            canonical_root: root.to_string_lossy().into_owned(),
            kind: ProjectKind::Directory,
            parent_id: None,
            aliases: vec![],
            enrollment: ProjectEnrollment::Enrolled,
            revision: 2,
        };
        let grant = ProjectAccessGrant {
            project_id: "prj-kimi".into(),
            agent_id: "kimi-code".into(),
            include_user_config: true,
            user_roots: vec![AuthorizedRoot {
                root_id: "kimi-config".into(),
                path: user.clone(),
                kind: AuthorizedRootKind::Directory,
            }],
            extra_roots: vec![AuthorizedRoot {
                root_id: "extra".into(),
                path: extra.clone(),
                kind: AuthorizedRootKind::Directory,
            }],
            granted_at: Utc::now(),
            revision: 1,
        };
        let project = RootReader::project(&project_model).expect("project reader");
        let users = vec![RootReader::open(&grant.user_roots[0]).expect("user reader")];
        let extras = vec![RootReader::open(&grant.extra_roots[0]).expect("extra reader")];
        let builder = ScanBuilder::new(project_model, grant, Utc::now());
        Fixture {
            _directory: directory,
            project,
            users,
            extras,
            builder,
        }
    }

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(path, text).expect("fixture");
    }

    #[test]
    fn skill_names_merge_case_insensitively_with_project_priority() {
        let fixture = fixture();
        let root = Path::new(&fixture.builder.project.canonical_root);
        write(
            &root.join(".kimi-code/skills/demo/SKILL.md"),
            "---\nname: Demo\ndescription: project\ndisable-model-invocation: true\n---\nbody",
        );
        write(
            &fixture.builder.grant.user_roots[0]
                .path
                .join("skills/demo/SKILL.md"),
            "---\nname: demo\ndescription: user\n---\nbody",
        );
        let mut builder = fixture.builder;
        scan(
            &fixture.project,
            &fixture.users,
            &fixture.extras,
            &mut builder,
        );
        let snapshot = builder.finish().snapshot;
        let skills = snapshot
            .definitions
            .iter()
            .filter(|definition| definition.kind == CapabilityKind::Skill)
            .collect::<Vec<_>>();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].scope, CapabilityScope::Project);
        assert_eq!(skills[0].invocation, CapabilityInvocation::Manual);
    }

    #[test]
    fn flat_skills_use_filename_and_first_body_line_but_directory_skills_require_metadata() {
        let fixture = fixture();
        let root = Path::new(&fixture.builder.project.canonical_root);
        for (path, text) in [
            ("review.md", "---\n---\nReview source code\nprivate body"),
            ("plain.md", "Review plain markdown\nprivate body"),
            (
                "named.md",
                "---\nname: explicit\n---\nReview with explicit name\nprivate body",
            ),
            (
                "directory/SKILL.md",
                "---\n---\nCannot infer directory metadata\nprivate body",
            ),
        ] {
            write(&root.join(".kimi-code/skills").join(path), text);
        }
        let mut builder = fixture.builder;
        scan(
            &fixture.project,
            &fixture.users,
            &fixture.extras,
            &mut builder,
        );
        let snapshot = builder.finish().snapshot;
        let names = snapshot
            .definitions
            .iter()
            .filter(|definition| definition.kind == CapabilityKind::Skill)
            .map(|definition| definition.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["explicit", "plain", "review"]);
        assert!(snapshot
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "invalid_skill_metadata"));
        let serialized = serde_json::to_string(&snapshot).unwrap();
        assert!(!serialized.contains("private body"));
        assert!(!serialized.contains("Review source code"));
    }

    #[test]
    fn malformed_high_priority_skill_degrades_scan() {
        use crate::coordination::capabilities::CapabilitySnapshotState;
        for path in [
            ".kimi-code/skills/demo.md",
            ".kimi-code/skills/demo/SKILL.md",
        ] {
            let fixture = fixture();
            let root = Path::new(&fixture.builder.project.canonical_root);
            write(&root.join(path),
                "---\nname: demo\ndescription: project\ninvalid metadata\ndisableModelInvocation: true\n---\nbody");
            write(
                &fixture.builder.grant.user_roots[0]
                    .path
                    .join("skills/demo/SKILL.md"),
                "---\nname: demo\ndescription: user\n---\nbody",
            );
            let mut builder = fixture.builder;
            scan(
                &fixture.project,
                &fixture.users,
                &fixture.extras,
                &mut builder,
            );
            let snapshot = builder.finish().snapshot;
            assert_eq!(snapshot.state, CapabilitySnapshotState::Degraded, "{path}");
            assert!(snapshot
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "invalid_skill_metadata"
                    && diagnostic.source.is_some()));
        }
    }

    #[test]
    fn invalid_project_skill_flag_does_not_fall_back_to_user_automatic() {
        let fixture = fixture();
        let root = Path::new(&fixture.builder.project.canonical_root);
        let user = &fixture.builder.grant.user_roots[0].path;
        write(
            &root.join(".kimi-code/skills/demo/SKILL.md"),
            "---\nname: demo\ndescription: project\ndisableModelInvocation: maybe\n---\nbody",
        );
        write(
            &user.join("skills/demo/SKILL.md"),
            "---\nname: demo\ndescription: user\n---\nbody",
        );
        let mut builder = fixture.builder;
        scan(
            &fixture.project,
            &fixture.users,
            &fixture.extras,
            &mut builder,
        );
        let snapshot = builder.finish().snapshot;
        let skill = snapshot
            .definitions
            .iter()
            .find(|definition| definition.name == "demo")
            .unwrap();
        assert_eq!(skill.scope, CapabilityScope::Project);
        assert_eq!(skill.invocation, CapabilityInvocation::Unknown);
        assert!(snapshot
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "invalid_skill_flags"));
    }

    #[test]
    fn project_skill_wins_and_disable_model_invocation_is_manual() {
        let fixture = fixture();
        let root = Path::new(&fixture.builder.project.canonical_root);
        let user = &fixture.builder.grant.user_roots[0].path;
        write(
            &root.join(".kimi-code/skills/review/SKILL.md"),
            "---\nname: review\ndescription: project\ndisableModelInvocation: true\n---\nbody",
        );
        write(
            &user.join("skills/review/SKILL.md"),
            "---\nname: review\ndescription: user\n---\nbody",
        );
        write(
            &user.join("config.toml"),
            "default_model = \"official-model\"\n",
        );
        write(
            &user.join(".kimi-code/config.toml"),
            "default_model = \"legacy-model\"\n",
        );
        let mut builder = fixture.builder;
        scan(
            &fixture.project,
            &fixture.users,
            &fixture.extras,
            &mut builder,
        );
        let outcome = builder.finish();
        let skill = outcome
            .snapshot
            .definitions
            .iter()
            .find(|definition| {
                definition.name == "review" && definition.kind == CapabilityKind::Skill
            })
            .expect("skill");
        assert_eq!(skill.scope, CapabilityScope::Project);
        assert_eq!(skill.invocation, CapabilityInvocation::Manual);
        assert_eq!(
            outcome.snapshot.declared.fields["model"].value,
            "official-model"
        );
        assert_eq!(
            outcome.snapshot.declared.profiles["legacy_kaya"]["model"].value,
            "legacy-model"
        );
    }

    #[test]
    fn directory_skill_beats_flat_file_and_same_scope_conflicts_stay_unknown() {
        let fixture = fixture();
        let root = Path::new(&fixture.builder.project.canonical_root);
        write(
            &root.join(".kimi-code/skills/review.md"),
            "---\nname: review\ndescription: flat\n---\nbody",
        );
        write(
            &root.join(".kimi-code/skills/review/SKILL.md"),
            "---\nname: review\ndescription: directory\n---\nbody",
        );
        write(
            &root.join(".agents/skills/review/SKILL.md"),
            "---\nname: review\ndescription: other scope\n---\nbody",
        );
        let mut builder = fixture.builder;
        scan(
            &fixture.project,
            &fixture.users,
            &fixture.extras,
            &mut builder,
        );
        let outcome = builder.finish();
        let skills = outcome
            .snapshot
            .definitions
            .iter()
            .filter(|definition| {
                definition.kind == CapabilityKind::Skill && definition.name == "review"
            })
            .collect::<Vec<_>>();
        assert_eq!(skills.len(), 2);
        assert!(skills.iter().all(|skill| skill.conflict.is_some()));
        assert!(!outcome
            .snapshot
            .definitions
            .iter()
            .any(|definition| { definition.source.relative_path.ends_with("review.md") }));
    }

    #[test]
    fn explicitly_granted_extra_root_is_scanned_with_normalized_source() {
        let fixture = fixture();
        let extra = &fixture.builder.grant.extra_roots[0].path;
        write(
            &extra.join("extra-skill/SKILL.md"),
            "---\nname: extra-skill\ndescription: extra\n---\nbody",
        );
        let mut builder = fixture.builder;
        scan(
            &fixture.project,
            &fixture.users,
            &fixture.extras,
            &mut builder,
        );
        let outcome = builder.finish();
        let skill = outcome
            .snapshot
            .definitions
            .iter()
            .find(|definition| definition.name == "extra-skill")
            .expect("extra skill");
        assert_eq!(skill.scope, CapabilityScope::Extra);
        assert_eq!(skill.source.relative_path, "extra-skill/SKILL.md");
    }

    #[test]
    fn mcp_and_provider_values_never_enter_snapshot() {
        let fixture = fixture();
        let root = Path::new(&fixture.builder.project.canonical_root);
        let user = &fixture.builder.grant.user_roots[0].path;
        write(
            &root.join(".kimi-code/mcp.json"),
            r#"{"mcpServers":{"local":{"command":"secret-command","env":{"API_KEY":"secret-key"},"enabled":false}}}"#,
        );
        write(
            &user.join("config.toml"),
            "default_model = \"model-a\"\nextra_skill_dirs = [\"/not-authorized\"]\n[providers.secret]\napi_key = \"secret-provider-key\"\n",
        );
        let mut builder = fixture.builder;
        scan(
            &fixture.project,
            &fixture.users,
            &fixture.extras,
            &mut builder,
        );
        let outcome = builder.finish();
        let serialized = serde_json::to_string(&outcome.snapshot).expect("json");
        assert!(!serialized.contains("secret-command"));
        assert!(!serialized.contains("secret-key"));
        assert!(!serialized.contains("secret-provider-key"));
        assert!(!serialized.contains("/not-authorized"));
        let mcp = outcome
            .snapshot
            .definitions
            .iter()
            .find(|definition| definition.kind == CapabilityKind::Mcp)
            .expect("mcp");
        assert!(!mcp.enabled);
        assert!(outcome
            .snapshot
            .diagnostics
            .iter()
            .any(|diagnostic| { diagnostic.code == "extra_root_not_authorized" }));
    }
}
