use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::coordination::capabilities::{
    CapabilityInvocation, CapabilityKind, CapabilityRestrictions, CapabilityScope, CapabilitySource,
};

use super::common::{
    clean, frontmatter, resolve_overrides, tool_restrictions, OverrideMode, RootReader,
    ScanBuilder, ScanIssue,
};

pub fn scan(
    project: &RootReader,
    users: &[RootReader],
    extras: &[RootReader],
    builder: &mut ScanBuilder,
) {
    builder
        .declared
        .coverage
        .insert("managed_or_env_unknown".into());
    let permission = scan_config(project, users, builder);
    scan_skills(project, users, extras, builder, &permission);
    scan_agents(project, users, extras, builder, &permission);
    scan_rules(project, users, extras, builder);
}

fn scan_config(
    project: &RootReader,
    users: &[RootReader],
    builder: &mut ScanBuilder,
) -> PermissionContext {
    let mut merged = Value::Object(Map::new());
    let mut sources = BTreeMap::<String, CapabilitySource>::new();
    let mut scopes = BTreeMap::<String, CapabilityScope>::new();
    let mut config_unknown = false;
    for user in users
        .iter()
        .filter(|root| root.root_id() == "opencode-config")
    {
        match read_config(user, "", builder) {
            Ok(Some((value, source))) => apply_layer(
                &mut merged,
                &mut sources,
                &mut scopes,
                value,
                source,
                CapabilityScope::User,
            ),
            Ok(None) => {}
            Err(_) => config_unknown = true,
        }
    }
    match read_config(project, "", builder) {
        Ok(Some((value, source))) => apply_layer(
            &mut merged,
            &mut sources,
            &mut scopes,
            value,
            source,
            CapabilityScope::Project,
        ),
        Ok(None) => {}
        Err(_) => config_unknown = true,
    }
    match read_config(project, ".opencode", builder) {
        Ok(Some((value, source))) => apply_layer(
            &mut merged,
            &mut sources,
            &mut scopes,
            value,
            source,
            CapabilityScope::Project,
        ),
        Ok(None) => {}
        Err(_) => config_unknown = true,
    }
    let Some(object) = merged.as_object() else {
        builder.diagnostic("invalid_opencode_config");
        return PermissionContext {
            rules: None,
            unknown: true,
        };
    };
    if let Some(model) = object.get("model").and_then(Value::as_str) {
        if let Some(source) = sources.get("model") {
            builder.declared("model", model, source);
        }
    }
    if let Some(effort) = object
        .get("options")
        .and_then(Value::as_object)
        .and_then(|options| options.get("reasoningEffort"))
        .and_then(Value::as_str)
    {
        if let Some(source) = sources.get("options") {
            builder.declared("thinking", effort, source);
        }
    }
    if object.contains_key("permission") {
        builder
            .declared
            .coverage
            .insert("permission_rules_declared".into());
    }
    let permission = PermissionContext {
        rules: object.get("permission").cloned(),
        unknown: config_unknown,
    };
    if let Some(agents) = object.get("agent").and_then(Value::as_object) {
        for (name, agent) in agents {
            let Some(agent) = agent.as_object() else {
                builder.diagnostic("invalid_agent_declaration");
                continue;
            };
            let Some(source) = sources.get(&format!("agent.{name}")).cloned() else {
                continue;
            };
            let scope = scopes
                .get(&format!("agent.{name}"))
                .copied()
                .unwrap_or(CapabilityScope::Project);
            let tools = config_tools(agent.get("tools"));
            let mut restrictions = tool_restrictions(tools.allowed, tools.disallowed);
            restrictions.unknown |= tools.unknown;
            if agent.contains_key("permission") {
                restrictions.unknown = true;
            }
            let enabled = agent.get("disable").and_then(Value::as_bool) != Some(true);
            let invalid_flags = ["disable", "hidden"]
                .iter()
                .any(|key| agent.get(*key).is_some_and(|value| !value.is_boolean()));
            let invocation = if !enabled {
                CapabilityInvocation::Disabled
            } else if invalid_flags {
                builder.diagnostic_at("invalid_agent_flags", source.clone());
                CapabilityInvocation::Unknown
            } else if permission.unknown {
                CapabilityInvocation::Unknown
            } else {
                agent_invocation(
                    agent.get("mode").and_then(Value::as_str),
                    agent.get("hidden").and_then(Value::as_bool),
                    permission.for_rule(agent.get("permission"), "task", name),
                )
            };
            builder.definition(
                CapabilityKind::Subagent,
                name,
                scope,
                invocation,
                enabled,
                restrictions,
                source.clone(),
            );
            if let (Some(model), Some(profile)) =
                (agent.get("model").and_then(Value::as_str), clean(name, 128))
            {
                builder.declared_in_profile(
                    Some(&format!("agent:{profile}")),
                    "model",
                    model,
                    &source,
                );
            }
        }
    }
    if let Some(servers) = object.get("mcp").and_then(Value::as_object) {
        for (name, server) in servers {
            let Some(source) = sources.get(&format!("mcp.{name}")).cloned() else {
                continue;
            };
            let enabled = server
                .as_object()
                .and_then(|server| server.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let scope = scopes
                .get(&format!("mcp.{name}"))
                .copied()
                .unwrap_or(CapabilityScope::Project);
            builder.definition(
                CapabilityKind::Mcp,
                name,
                scope,
                CapabilityInvocation::Automatic,
                enabled,
                CapabilityRestrictions::default(),
                source,
            );
        }
    }
    permission
}

fn read_config(
    root: &RootReader,
    base: &str,
    builder: &mut ScanBuilder,
) -> Result<Option<(Value, CapabilitySource)>, ScanIssue> {
    let prefix = if base.is_empty() {
        String::new()
    } else {
        format!("{base}/")
    };
    let json = root.read(&format!("{prefix}opencode.json"));
    let jsonc = root.read(&format!("{prefix}opencode.jsonc"));
    match (json, jsonc) {
        (Err(error), _) | (_, Err(error)) => {
            builder.scan_failure(error.code);
            Err(error)
        }
        (Ok(Some(_)), Ok(Some(_))) => {
            builder.diagnostic("multiple_opencode_configs");
            Err(ScanIssue {
                code: "multiple_opencode_configs",
            })
        }
        (Ok(Some(file)), Ok(None)) => match file.json() {
            Ok(value) if value.is_object() => Ok(Some((value, safe_source(file.source)))),
            Ok(_) => {
                builder.diagnostic_at("invalid_opencode_config", safe_source(file.source));
                Err(ScanIssue {
                    code: "invalid_opencode_config",
                })
            }
            Err(error) => {
                builder.diagnostic_at(error.code, safe_source(file.source));
                Err(error)
            }
        },
        (Ok(None), Ok(Some(file))) => match file.jsonc() {
            Ok(value) if value.is_object() => Ok(Some((value, safe_source(file.source)))),
            Ok(_) => {
                builder.diagnostic_at("invalid_opencode_config", safe_source(file.source));
                Err(ScanIssue {
                    code: "invalid_opencode_config",
                })
            }
            Err(error) => {
                builder.diagnostic_at(error.code, safe_source(file.source));
                Err(error)
            }
        },
        (Ok(None), Ok(None)) => Ok(None),
    }
}

fn apply_layer(
    merged: &mut Value,
    sources: &mut BTreeMap<String, CapabilitySource>,
    scopes: &mut BTreeMap<String, CapabilityScope>,
    layer: Value,
    source: CapabilitySource,
    scope: CapabilityScope,
) {
    if let Some(object) = layer.as_object() {
        for key in object.keys() {
            sources.insert(key.clone(), source.clone());
            scopes.insert(key.clone(), scope);
            if matches!(key.as_str(), "agent" | "mcp") {
                if let Some(children) = object.get(key).and_then(Value::as_object) {
                    for child in children.keys() {
                        sources.insert(format!("{key}.{child}"), source.clone());
                        scopes.insert(format!("{key}.{child}"), scope);
                    }
                }
            }
        }
    }
    deep_merge(merged, layer);
}

fn deep_merge(base: &mut Value, patch: Value) {
    match (base, patch) {
        (Value::Object(base), Value::Object(patch)) => {
            for (key, value) in patch {
                deep_merge(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, patch) => *base = patch,
    }
}

fn safe_source(mut source: CapabilitySource) -> CapabilitySource {
    source.root_id = clean(&source.root_id, 128).unwrap_or_else(|| "redacted".into());
    source.relative_path = clean(&source.relative_path, 1024).unwrap_or_else(|| "redacted".into());
    source
}

struct ConfigTools {
    allowed: Option<Vec<String>>,
    disallowed: Option<Vec<String>>,
    unknown: bool,
}

fn config_tools(value: Option<&Value>) -> ConfigTools {
    let Some(value) = value.and_then(Value::as_object) else {
        return ConfigTools {
            allowed: None,
            disallowed: None,
            unknown: value.is_some(),
        };
    };
    let mut allowed = Vec::new();
    let mut disallowed = Vec::new();
    let mut unknown = false;
    for (name, enabled) in value {
        match enabled.as_bool() {
            Some(true) => allowed.push(name.clone()),
            Some(false) => disallowed.push(name.clone()),
            None => unknown = true,
        }
    }
    ConfigTools {
        allowed: Some(allowed),
        disallowed: Some(disallowed),
        unknown,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Permission {
    Allow,
    Ask,
    Deny,
    Unknown,
}

// 缺配置可采用既有默认；任一已存在层不可读/无效时，不能按“没有规则”回退。
struct PermissionContext {
    rules: Option<Value>,
    unknown: bool,
}

impl PermissionContext {
    fn for_rule(&self, local: Option<&Value>, key: &str, name: &str) -> Permission {
        if self.unknown {
            Permission::Unknown
        } else {
            permission_for(local.or(self.rules.as_ref()), key, name)
        }
    }

    fn is_constrained(&self) -> bool {
        self.unknown || self.rules.is_some()
    }
}

fn permission_for(permission: Option<&Value>, key: &str, name: &str) -> Permission {
    let Some(permission) = permission else {
        return Permission::Unknown;
    };
    if let Some(value) = permission.as_str() {
        return parse_permission(value);
    }
    let Some(object) = permission.as_object() else {
        return Permission::Unknown;
    };
    let Some(rule) = object.get(key) else {
        return Permission::Unknown;
    };
    permission_rule(rule, name)
}

fn permission_rule(rule: &Value, name: &str) -> Permission {
    if let Some(value) = rule.as_str() {
        return parse_permission(value);
    }
    let Some(patterns) = rule.as_object() else {
        return Permission::Unknown;
    };
    let matching = patterns
        .iter()
        .filter(|(pattern, _)| wildcard_matches(pattern, name))
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    if matching.len() == 1 {
        matching[0]
            .as_str()
            .map(parse_permission)
            .unwrap_or(Permission::Unknown)
    } else {
        Permission::Unknown
    }
}

fn parse_permission(value: &str) -> Permission {
    match value {
        "allow" => Permission::Allow,
        "ask" => Permission::Ask,
        "deny" => Permission::Deny,
        _ => Permission::Unknown,
    }
}

fn wildcard_matches(pattern: &str, name: &str) -> bool {
    let pattern = pattern.as_bytes();
    let name = name.as_bytes();
    let (mut pattern_index, mut name_index) = (0usize, 0usize);
    let mut star = None;
    let mut star_name = 0usize;
    while name_index < name.len() {
        if pattern_index < pattern.len() && pattern[pattern_index] == name[name_index] {
            pattern_index += 1;
            name_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
            star = Some(pattern_index);
            pattern_index += 1;
            star_name = name_index;
        } else if let Some(star_index) = star {
            pattern_index = star_index + 1;
            star_name += 1;
            name_index = star_name;
        } else {
            return false;
        }
    }
    while pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

fn agent_invocation(
    mode: Option<&str>,
    hidden: Option<bool>,
    permission: Permission,
) -> CapabilityInvocation {
    if hidden == Some(true) {
        return CapabilityInvocation::Unknown;
    }
    if mode == Some("primary") {
        return CapabilityInvocation::Manual;
    }
    match permission {
        Permission::Allow => CapabilityInvocation::Automatic,
        Permission::Deny => CapabilityInvocation::Manual,
        Permission::Ask | Permission::Unknown => CapabilityInvocation::Unknown,
    }
}

fn scan_skills(
    project: &RootReader,
    users: &[RootReader],
    extras: &[RootReader],
    builder: &mut ScanBuilder,
    permission: &PermissionContext,
) {
    let start = builder.definitions.len();
    for directory in [".opencode/skills", ".claude/skills", ".agents/skills"] {
        collect_skills(
            project,
            directory,
            CapabilityScope::Project,
            builder,
            permission,
        );
    }
    for user in users {
        for directory in [
            "skills",
            ".opencode/skills",
            ".claude/skills",
            ".agents/skills",
        ] {
            collect_skills(user, directory, CapabilityScope::User, builder, permission);
        }
    }
    for extra in extras {
        for directory in [
            "skills",
            ".opencode/skills",
            ".claude/skills",
            ".agents/skills",
        ] {
            collect_skills(
                extra,
                directory,
                CapabilityScope::Extra,
                builder,
                permission,
            );
        }
    }
    let skills = builder.definitions.split_off(start);
    let resolved = resolve_overrides(skills, OverrideMode::Unique, |_| 0);
    builder.definitions.extend(resolved);
}

fn collect_skills(
    root: &RootReader,
    directory: &str,
    scope: CapabilityScope,
    builder: &mut ScanBuilder,
    permission: &PermissionContext,
) {
    for file in root.markdown_files(directory, true, builder) {
        let Some(relative) = file.source.relative_path.strip_prefix(directory) else {
            continue;
        };
        let parts = relative
            .trim_start_matches('/')
            .split('/')
            .collect::<Vec<_>>();
        if parts.len() != 2 || parts[1] != "SKILL.md" {
            continue;
        }
        let directory_name = parts[0];
        let source = safe_source(file.source.clone());
        let metadata = frontmatter(&file.text);
        if !metadata.valid || metadata.string("description").is_none() {
            builder.diagnostic_at("invalid_skill_frontmatter", source);
            continue;
        }
        let Some(name) = metadata.string("name") else {
            builder.diagnostic_at("invalid_skill_frontmatter", source);
            continue;
        };
        if name != directory_name {
            builder.diagnostic_at("skill_name_mismatch", source);
            continue;
        }
        let restrictions = tool_restrictions(metadata.strings("allowed-tools"), None);
        let disabled =
            metadata.bool_aliases(&["disable-model-invocation", "disableModelInvocation"]);
        let enabled = metadata.bool_aliases(&["enabled"]);
        let mut invocation = if disabled.is_err() || enabled.is_err() {
            builder.diagnostic_at("invalid_skill_flags", source.clone());
            CapabilityInvocation::Unknown
        } else if disabled.ok().flatten() == Some(true) {
            CapabilityInvocation::Manual
        } else {
            CapabilityInvocation::Automatic
        };
        if permission.is_constrained() {
            invocation = match permission.for_rule(None, "skill", &name) {
                Permission::Allow => invocation,
                Permission::Deny => CapabilityInvocation::Disabled,
                Permission::Ask | Permission::Unknown => CapabilityInvocation::Unknown,
            };
        }
        builder.definition(
            CapabilityKind::Skill,
            &name,
            scope,
            invocation,
            enabled.ok().flatten().unwrap_or(true),
            restrictions,
            source,
        );
    }
}

fn scan_agents(
    project: &RootReader,
    users: &[RootReader],
    extras: &[RootReader],
    builder: &mut ScanBuilder,
    permission: &PermissionContext,
) {
    collect_agents(
        project,
        ".opencode/agents",
        CapabilityScope::Project,
        builder,
        permission,
    );
    for user in users
        .iter()
        .filter(|root| root.root_id() == "opencode-config")
    {
        collect_agents(user, "agents", CapabilityScope::User, builder, permission);
    }
    for extra in extras {
        collect_agents(extra, "agents", CapabilityScope::Extra, builder, permission);
    }
    let (agents, others): (Vec<_>, Vec<_>) = builder
        .definitions
        .drain(..)
        .partition(|definition| definition.kind == CapabilityKind::Subagent);
    builder.definitions = others;
    let resolved = resolve_overrides(agents, OverrideMode::UnknownOnDuplicate, |_| 0);
    builder.definitions.extend(resolved);
}

fn collect_agents(
    root: &RootReader,
    directory: &str,
    scope: CapabilityScope,
    builder: &mut ScanBuilder,
    permission: &PermissionContext,
) {
    for file in root.markdown_files(directory, false, builder) {
        let source = safe_source(file.source.clone());
        let metadata = frontmatter(&file.text);
        if !metadata.valid || metadata.string("description").is_none() {
            builder.diagnostic_at("invalid_agent_frontmatter", source);
            continue;
        }
        // OpenCode 的 Markdown agent 身份取自文件名，不使用 name frontmatter。
        let Some(name) = std::path::Path::new(&file.source.relative_path)
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| clean(name, 128))
        else {
            builder.diagnostic_at("invalid_agent_frontmatter", source);
            continue;
        };
        let mut restrictions = tool_restrictions(metadata.strings("tools"), None);
        // 当前 frontmatter 读取器不解析嵌套权限或 tools map，不能丢弃限制后放行。
        restrictions.unknown |= metadata.fields.contains_key("permission")
            || metadata
                .fields
                .get("tools")
                .is_some_and(|value| value.trim().is_empty());
        let disabled = metadata.bool_aliases(&["disable"]);
        let hidden = metadata.bool_aliases(&["hidden"]);
        let invalid_flags = disabled.is_err() || hidden.is_err();
        let enabled = disabled.ok().flatten() != Some(true);
        let invocation = if !enabled {
            CapabilityInvocation::Disabled
        } else if invalid_flags {
            builder.diagnostic_at("invalid_agent_flags", source.clone());
            CapabilityInvocation::Unknown
        } else if permission.unknown {
            CapabilityInvocation::Unknown
        } else {
            agent_invocation(
                metadata.string("mode").as_deref(),
                hidden.ok().flatten(),
                permission.for_rule(None, "task", &name),
            )
        };
        builder.definition(
            CapabilityKind::Subagent,
            &name,
            scope,
            invocation,
            enabled,
            restrictions,
            source.clone(),
        );
        if let (Some(model), Some(profile)) = (metadata.string("model"), clean(&name, 128)) {
            builder.declared_in_profile(
                Some(&format!("agent:{profile}")),
                "model",
                &model,
                &source,
            );
        }
    }
}

fn scan_rules(
    project: &RootReader,
    users: &[RootReader],
    extras: &[RootReader],
    builder: &mut ScanBuilder,
) {
    rule_with_fallback(project, CapabilityScope::Project, builder);
    for user in users {
        match user.root_id() {
            "opencode-config" | "shared-agents" => {
                rule_with_fallback(user, CapabilityScope::User, builder)
            }
            "claude-config" => rule_file(user, "CLAUDE.md", CapabilityScope::User, builder),
            _ => {}
        }
    }
    for extra in extras {
        rule_with_fallback(extra, CapabilityScope::Extra, builder);
    }
}

fn rule_with_fallback(root: &RootReader, scope: CapabilityScope, builder: &mut ScanBuilder) {
    match root.read("AGENTS.md") {
        Ok(Some(file)) => add_rule(root, file, scope, builder),
        Ok(None) => rule_file(root, "CLAUDE.md", scope, builder),
        Err(error) => builder.scan_failure(error.code),
    }
}

fn rule_file(root: &RootReader, path: &str, scope: CapabilityScope, builder: &mut ScanBuilder) {
    match root.read(path) {
        Ok(Some(file)) => add_rule(root, file, scope, builder),
        Ok(None) => {}
        Err(error) => builder.scan_failure(error.code),
    }
}

fn add_rule(
    root: &RootReader,
    file: super::common::ScannedFile,
    scope: CapabilityScope,
    builder: &mut ScanBuilder,
) {
    let name = format!("rule:{}:{}", root.root_id(), file.source.relative_path);
    builder.definition(
        CapabilityKind::Rule,
        &name,
        scope,
        CapabilityInvocation::Automatic,
        true,
        CapabilityRestrictions::default(),
        safe_source(file.source),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::capabilities::ProjectAccessGrant;
    use crate::coordination::model::{Project, ProjectEnrollment, ProjectKind};
    use chrono::Utc;
    use tempfile::tempdir;

    fn fixture() -> (tempfile::TempDir, Project, ProjectAccessGrant) {
        let directory = tempdir().expect("tempdir");
        let root = directory.path().join("project");
        std::fs::create_dir(&root).expect("root");
        let project = Project {
            project_id: "prj-opencode".into(),
            device_id: "device-a".into(),
            canonical_root: root.to_string_lossy().into_owned(),
            kind: ProjectKind::Directory,
            parent_id: None,
            aliases: vec!["project".into()],
            enrollment: ProjectEnrollment::MetadataOnly,
            revision: 1,
        };
        let grant = ProjectAccessGrant {
            project_id: project.project_id.clone(),
            agent_id: "opencode".into(),
            include_user_config: false,
            user_roots: vec![],
            extra_roots: vec![],
            granted_at: Utc::now(),
            revision: 1,
        };
        (directory, project, grant)
    }

    fn run(
        project: &Project,
        grant: &ProjectAccessGrant,
    ) -> crate::coordination::capabilities::CapabilitySnapshot {
        let root = RootReader::project(project).expect("reader");
        let mut builder = ScanBuilder::new(project.clone(), grant.clone(), Utc::now());
        scan(&root, &[], &[], &mut builder);
        builder.finish().snapshot
    }

    fn write(project: &Project, path: &str, contents: &str) {
        let path = std::path::Path::new(&project.canonical_root).join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, contents).expect("file");
    }

    #[test]
    fn disabled_inline_agent_is_not_an_automatic_capability() {
        for (disabled, invocation, enabled) in [
            (
                serde_json::json!(true),
                CapabilityInvocation::Disabled,
                false,
            ),
            (
                serde_json::json!(false),
                CapabilityInvocation::Automatic,
                true,
            ),
            (
                serde_json::json!("true"),
                CapabilityInvocation::Unknown,
                true,
            ),
        ] {
            let (_directory, project, grant) = fixture();
            write(
                &project,
                "opencode.json",
                &serde_json::json!({
                    "permission": {"task": "allow"},
                    "agent": {
                        "review": {
                            "mode": "subagent",
                            "disable": disabled
                        }
                    }
                })
                .to_string(),
            );
            let snapshot = run(&project, &grant);
            let agent = snapshot
                .definitions
                .iter()
                .find(|definition| definition.name == "review")
                .unwrap();
            assert_eq!(agent.invocation, invocation, "{disabled}: {agent:?}");
            assert_eq!(agent.enabled, enabled, "{disabled}: {agent:?}");
        }
    }

    #[test]
    fn malformed_inline_hidden_flag_is_not_an_automatic_capability() {
        for hidden in [serde_json::json!("true"), serde_json::Value::Null] {
            let (_directory, project, grant) = fixture();
            write(
                &project,
                "opencode.json",
                &serde_json::json!({
                    "permission": {"task": "allow"},
                    "agent": {
                        "review": {"mode": "subagent", "hidden": hidden}
                    }
                })
                .to_string(),
            );
            let snapshot = run(&project, &grant);
            let agent = snapshot
                .definitions
                .iter()
                .find(|definition| definition.name == "review")
                .unwrap();
            assert_eq!(agent.invocation, CapabilityInvocation::Unknown, "{hidden}");
            assert!(snapshot
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "invalid_agent_flags"));
        }
    }

    #[test]
    fn markdown_agent_name_comes_from_filename_without_name_frontmatter() {
        for extra in ["", "name: misleading\n"] {
            let (_directory, project, grant) = fixture();
            write(
                &project,
                "opencode.json",
                r#"{"permission":{"task":"allow"}}"#,
            );
            write(
                &project,
                ".opencode/agents/review.md",
                &format!("---\ndescription: review code\nmode: subagent\n{extra}---\nbody"),
            );
            let snapshot = run(&project, &grant);
            let agent = snapshot
                .definitions
                .iter()
                .find(|definition| definition.kind == CapabilityKind::Subagent)
                .expect("filename-defined agent");
            assert_eq!(agent.name, "review");
            assert_eq!(agent.invocation, CapabilityInvocation::Automatic);
        }
    }

    #[test]
    fn markdown_agent_task_permission_uses_filename_identity() {
        let (_directory, project, grant) = fixture();
        write(
            &project,
            "opencode.json",
            r#"{"permission":{"task":{"review":"deny","misleading":"allow"}}}"#,
        );
        write(
            &project,
            ".opencode/agents/review.md",
            "---\nname: misleading\ndescription: review code\nmode: subagent\n---\nbody",
        );
        let snapshot = run(&project, &grant);
        let agent = snapshot
            .definitions
            .iter()
            .find(|definition| definition.kind == CapabilityKind::Subagent)
            .unwrap();
        assert_eq!(agent.name, "review");
        assert_eq!(agent.invocation, CapabilityInvocation::Manual);
    }

    #[test]
    fn disabled_markdown_agent_is_not_an_automatic_capability() {
        for (disabled, invocation, enabled) in [
            ("true", CapabilityInvocation::Disabled, false),
            ("false", CapabilityInvocation::Automatic, true),
            ("\"true\"", CapabilityInvocation::Unknown, true),
        ] {
            let (_directory, project, grant) = fixture();
            write(
                &project,
                "opencode.json",
                r#"{"permission":{"task":"allow"}}"#,
            );
            write(
                &project,
                ".opencode/agents/review.md",
                &format!("---\nname: review\ndescription: review code\nmode: subagent\ndisable: {disabled}\n---\nbody"),
            );
            let snapshot = run(&project, &grant);
            let agent = snapshot
                .definitions
                .iter()
                .find(|definition| definition.name == "review")
                .unwrap();
            assert_eq!(agent.invocation, invocation, "{disabled}: {agent:?}");
            assert_eq!(agent.enabled, enabled, "{disabled}: {agent:?}");
        }
    }

    #[test]
    fn markdown_agent_unparsed_restrictions_are_not_treated_as_unrestricted() {
        use crate::coordination::capabilities::{
            effective_capabilities, CapabilityAvailability, EffectiveCapabilityInput,
            ModelCapabilityCatalog,
        };
        use crate::coordination::model::{Activity, AgentInstanceKey, Presence};

        for restrictions in [
            "permission:\n  task: deny\n",
            "tools:\n  bash: false\n  edit: false\n",
        ] {
            let (_directory, project, grant) = fixture();
            write(
                &project,
                "opencode.json",
                r#"{"permission":{"task":"allow"}}"#,
            );
            write(
                &project,
                ".opencode/agents/review.md",
                &format!("---\nname: review\ndescription: review code\nmode: subagent\n{restrictions}---\nbody"),
            );
            let snapshot = run(&project, &grant);
            let agent = snapshot
                .definitions
                .iter()
                .find(|definition| definition.name == "review")
                .unwrap();
            assert!(agent.restrictions.unknown, "{restrictions}: {agent:?}");
            let effective = effective_capabilities(EffectiveCapabilityInput {
                instance: &AgentInstanceKey {
                    device_id: "device-a".into(),
                    pane_id: "pane-1".into(),
                    agent_id: "opencode".into(),
                    generation: "1:1".into(),
                    native_session_id: None,
                },
                presence: Presence::Alive,
                activity: Activity::Idle,
                snapshot: Some(&snapshot),
                actual_model: None,
                actual_permission: None,
                model_catalog: &ModelCapabilityCatalog::default(),
                now: Utc::now(),
            });
            let agent = effective
                .capabilities
                .iter()
                .find(|capability| capability.definition.name == "review")
                .unwrap();
            assert_eq!(agent.availability, CapabilityAvailability::Unknown);
            assert!(agent
                .reason_codes
                .iter()
                .any(|code| code == "restrictions_unknown"));
        }
    }

    #[test]
    fn jsonc_comment_after_trailing_comma_preserves_skill_denial() {
        for config in [
            "{\"permission\":{\"skill\":\"deny\"},\n}",
            "{\"permission\":{\"skill\":\"deny\"}, // preserve denial\n}",
            "{\"permission\":{\"skill\":\"deny\", /* rule */}, /* preserve denial */\n}",
        ] {
            let (_directory, project, grant) = fixture();
            write(
                &project,
                ".opencode/skills/demo/SKILL.md",
                "---\nname: demo\ndescription: review\n---\nbody",
            );
            write(&project, "opencode.jsonc", config);
            let snapshot = run(&project, &grant);
            let skill = snapshot
                .definitions
                .iter()
                .find(|definition| definition.name == "demo")
                .unwrap();
            assert_eq!(skill.invocation, CapabilityInvocation::Disabled, "{config}");
            assert!(snapshot
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != "invalid_jsonc"));
        }
    }

    #[test]
    fn invalid_existing_config_never_restores_default_or_lower_priority_automatic_permissions() {
        for config in [
            "{\"permission\":",
            "null",
            "{\"permission\":\"allow\"} /* unfinished",
        ] {
            let (directory, project, mut grant) = fixture();
            let user_path = directory.path().join("user");
            std::fs::create_dir(&user_path).unwrap();
            std::fs::write(user_path.join("opencode.json"), r#"{"permission":{"skill":"allow","task":"allow"},"agent":{"inline":{"mode":"subagent"}}}"#).unwrap();
            grant
                .user_roots
                .push(crate::coordination::capabilities::AuthorizedRoot {
                    root_id: "opencode-config".into(),
                    path: user_path,
                    kind: crate::coordination::capabilities::AuthorizedRootKind::Directory,
                });
            let users = vec![RootReader::open(&grant.user_roots[0]).unwrap()];
            write(
                &project,
                ".opencode/skills/demo/SKILL.md",
                "---\nname: demo\ndescription: review\n---\nbody",
            );
            write(
                &project,
                ".opencode/agents/worker.md",
                "---\nname: worker\ndescription: review\nmode: subagent\n---\nbody",
            );
            // 更高一层有效空配置不能抹掉已失败层的未知权限。
            write(&project, ".opencode/opencode.json", "{}");
            write(&project, "opencode.jsonc", config);
            let root = RootReader::project(&project).unwrap();
            let mut builder = ScanBuilder::new(project.clone(), grant.clone(), Utc::now());
            scan(&root, &users, &[], &mut builder);
            let snapshot = builder.finish().snapshot;
            for name in ["demo", "worker", "inline"] {
                let capability = snapshot
                    .definitions
                    .iter()
                    .find(|definition| definition.name == name)
                    .unwrap();
                assert_eq!(
                    capability.invocation,
                    CapabilityInvocation::Unknown,
                    "{config}: {name}"
                );
            }
        }
    }

    #[test]
    fn unreadable_or_ambiguous_existing_config_is_unknown_but_absent_config_keeps_default() {
        for ambiguous in [false, true] {
            let (_directory, project, grant) = fixture();
            write(
                &project,
                ".opencode/skills/demo/SKILL.md",
                "---\nname: demo\ndescription: review\n---\nbody",
            );
            let absent = run(&project, &grant);
            assert_eq!(
                absent
                    .definitions
                    .iter()
                    .find(|definition| definition.name == "demo")
                    .unwrap()
                    .invocation,
                CapabilityInvocation::Automatic
            );
            if ambiguous {
                write(&project, "opencode.json", "{}");
                write(&project, "opencode.jsonc", "{}");
            } else {
                std::fs::create_dir(
                    std::path::Path::new(&project.canonical_root).join("opencode.json"),
                )
                .unwrap();
                // 另一种格式恰好可读，也不能掩盖已存在配置的读取失败。
                write(
                    &project,
                    "opencode.jsonc",
                    r#"{"permission":{"skill":"allow"}}"#,
                );
            }
            let failed = run(&project, &grant);
            assert_eq!(
                failed
                    .definitions
                    .iter()
                    .find(|definition| definition.name == "demo")
                    .unwrap()
                    .invocation,
                CapabilityInvocation::Unknown
            );
        }
    }

    #[test]
    fn jsonc_config_keeps_only_whitelisted_model_and_mcp_metadata() {
        let (_directory, project, grant) = fixture();
        write(
            &project,
            "opencode.jsonc",
            r#"{
              // local config
              "model": "provider/model-a",
              "mcp": {
                "private": {
                  "type": "local",
                  "command": ["secret-command", "TOP-SECRET"],
                  "enabled": false,
                  "environment": {"TOKEN": "TOP-SECRET"},
                },
              },
            }"#,
        );
        let snapshot = run(&project, &grant);
        assert_eq!(snapshot.declared.fields["model"].value, "provider/model-a");
        let mcp = snapshot
            .definitions
            .iter()
            .find(|definition| definition.kind == CapabilityKind::Mcp)
            .expect("mcp");
        assert!(!mcp.enabled);
        let serialized = serde_json::to_string(&snapshot).expect("json");
        assert!(!serialized.contains("TOP-SECRET"));
        assert!(!serialized.contains("secret-command"));
        assert!(!serialized.contains("environment"));
    }

    #[test]
    fn duplicate_skills_are_conflicts_not_scope_guesses() {
        let (_directory, project, grant) = fixture();
        for directory in [".opencode/skills", ".claude/skills"] {
            write(
                &project,
                &format!("{directory}/demo/SKILL.md"),
                "---\nname: demo\ndescription: test\n---\nbody",
            );
        }
        let snapshot = run(&project, &grant);
        let skills = snapshot
            .definitions
            .iter()
            .filter(|definition| definition.kind == CapabilityKind::Skill)
            .collect::<Vec<_>>();
        assert_eq!(skills.len(), 2);
        assert!(skills
            .iter()
            .all(|skill| skill.conflict.as_deref() == Some("duplicate_definition")));
    }

    #[test]
    fn exact_permission_with_another_matching_pattern_is_not_a_bypass() {
        let rule = serde_json::json!({"review": "allow", "*": "deny"});
        assert_eq!(permission_rule(&rule, "review"), Permission::Unknown);
        assert_eq!(
            agent_invocation(Some("primary"), None, Permission::Allow),
            CapabilityInvocation::Manual
        );
    }

    #[test]
    fn agents_rule_falls_back_to_claude_md() {
        let (_directory, project, grant) = fixture();
        write(&project, "CLAUDE.md", "private rule body");
        let snapshot = run(&project, &grant);
        let rule = snapshot
            .definitions
            .iter()
            .find(|definition| definition.kind == CapabilityKind::Rule)
            .expect("rule");
        assert_eq!(rule.source.relative_path, "CLAUDE.md");
        assert!(!serde_json::to_string(&snapshot)
            .expect("json")
            .contains("private rule body"));
    }

    #[test]
    fn ambiguous_permission_patterns_are_unknown() {
        let rule = serde_json::json!({"*": "deny", "demo*": "allow"});
        assert_eq!(permission_rule(&rule, "demo"), Permission::Unknown);
        // JSON object 的键序在解析后不可依赖,exact 与通配同时命中时无法
        // 证明“最后匹配项生效”,只能 fail-closed。
        let exact = serde_json::json!({"*": "deny", "demo": "allow"});
        assert_eq!(permission_rule(&exact, "demo"), Permission::Unknown);
        let single = serde_json::json!({"demo": "allow"});
        assert_eq!(permission_rule(&single, "demo"), Permission::Allow);
    }
}
