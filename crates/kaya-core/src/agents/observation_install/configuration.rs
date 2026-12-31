//! 配置依据（2026-11-04 核对）：Claude hooks 官方 reference、Codex hooks
//! 官方 reference、Kimi @moonshot-ai/kimi-code@2.4.1 hooks.md、OpenCode
//! v1.19.5 packages/web/src/content/docs/plugins.mdx。仅固定实验版本。
use super::*;
use serde_json::{json, Value};

pub(super) fn events(agent: &str) -> &'static [&'static str] {
    match agent {
        "claude-code" => &[
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PostToolUseFailure",
            "PermissionRequest",
            "Stop",
            "StopFailure",
            "SessionEnd",
            "SubagentStart",
            "SubagentStop",
        ],
        "codex" => &[
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PermissionRequest",
            "Stop",
            "Interrupt",
            "SessionEnd",
            "SubagentStart",
            "SubagentStop",
        ],
        "kimi-code" => &[
            "SessionStart",
            "TurnStarted",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PostToolUseFailure",
            "PermissionRequest",
            "PermissionResult",
            "Stop",
            "StopFailure",
            "Interrupt",
            "SessionEnd",
            "SessionHeartbeat",
            "TaskStarted",
            "SubagentStart",
            "SubagentStop",
        ],
        _ => &[],
    }
}
pub(super) fn supported(agent: &str) -> bool {
    compatibility_for(OsFlavor::current(), agent, Some(true))
        == ObservationCompatibility::Experimental
}
pub(super) fn display_capabilities(agent: &str) -> Vec<String> {
    if !supported(agent) {
        return vec![];
    }
    let Ok(caps) = super::super::observation::adapters::capabilities(agent) else {
        return vec![];
    };
    let hooks = events(agent);
    let opencode = agent == "opencode";
    let categories = [
        (
            "start",
            opencode || hooks.contains(&"UserPromptSubmit") || hooks.contains(&"TurnStarted"),
        ),
        ("tools", hooks.contains(&"PreToolUse")),
        (
            "permission_request",
            opencode || hooks.contains(&"PermissionRequest"),
        ),
        ("permission_resolution", caps.permission_resolution),
        ("input_request", caps.input_requests),
        ("interruption", caps.interruption),
        ("turn_failure", opencode || hooks.contains(&"StopFailure")),
        ("stop_candidate", hooks.contains(&"Stop")),
        (
            "background",
            hooks.contains(&"SubagentStart") || hooks.contains(&"TaskStarted"),
        ),
        ("heartbeat", caps.heartbeat),
    ];
    categories
        .into_iter()
        .filter(|(_, enabled)| *enabled)
        .map(|(name, _)| name.to_owned())
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct OwnedEntry {
    pub path: PathBuf,
    pub slot: Vec<String>,
    pub value: Value,
}
pub(super) fn parse(path: &Path, bytes: Option<&[u8]>) -> Result<Value, String> {
    let Some(bytes) = bytes.filter(|b| !b.is_empty()) else {
        return Ok(json!({}));
    };
    if path.extension().is_some_and(|s| s == "toml") {
        let text = std::str::from_utf8(bytes).map_err(|_| "observation_config_invalid")?;
        let table: toml::Table = toml::from_str(text).map_err(|_| "observation_config_invalid")?;
        serde_json::to_value(table).map_err(|_| "observation_config_invalid".into())
    } else {
        let value: Value =
            serde_json::from_slice(bytes).map_err(|_| "observation_config_invalid")?;
        if !value.is_object() {
            return Err("observation_config_invalid".into());
        }
        Ok(value)
    }
}
pub(super) fn encode(path: &Path, doc: &Value) -> Result<Vec<u8>, String> {
    if path.extension().is_some_and(|s| s == "toml") {
        let value: toml::Value =
            serde_json::from_value(doc.clone()).map_err(|_| "observation_config_invalid")?;
        toml::to_string_pretty(&value)
            .map(String::into_bytes)
            .map_err(|_| "observation_config_invalid".into())
    } else {
        serde_json::to_vec_pretty(doc).map_err(|_| "observation_config_invalid".into())
    }
}
fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}
fn args(
    t: &ObservationTarget,
    c: &ObservationConsent,
    endpoint: &Path,
    event: &str,
) -> Vec<String> {
    vec![
        "--agent".into(),
        t.agent_id.clone(),
        "--adapter-schema".into(),
        super::super::observation::adapters::ADAPTER_SCHEMA_V2.to_string(),
        "--installation".into(),
        c.installation_id.clone(),
        "--revision".into(),
        c.revision.to_string(),
        "--endpoint".into(),
        endpoint.display().to_string(),
        "--event".into(),
        event.into(),
    ]
}
pub(super) fn entries(
    t: &ObservationTarget,
    c: &ObservationConsent,
    endpoint: &Path,
) -> Vec<OwnedEntry> {
    events(&t.agent_id)
        .iter()
        .map(|event| {
            let mut argv = vec![c.helper_path.display().to_string()];
            argv.extend(args(t, c, endpoint, event));
            let command = argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ");
            let (slot, value) = if t.agent_id == "kimi-code" {
                (
                    vec!["hooks".into()],
                    json!({"event":event,"command":command,"timeout":1}),
                )
            } else {
                // helper 自有 250ms deadline；不输出权限决定。async 不可用于需要
                // 强祖先采样的所有事件：CLI 仍在 1s 上界内等待这个只读短进程。
                (
                    vec!["hooks".into(), event.to_string()],
                    json!({"hooks":[{"type":"command","command":command,"timeout":1}]}),
                )
            };
            OwnedEntry {
                path: t.config_path.clone(),
                slot,
                value,
            }
        })
        .collect()
}
fn array<'a>(
    doc: &'a mut Value,
    slot: &[String],
    create: bool,
) -> Result<Option<&'a mut Vec<Value>>, String> {
    let mut value = doc;
    for (i, key) in slot.iter().enumerate() {
        let obj = value.as_object_mut().ok_or("observation_config_shape")?;
        if !obj.contains_key(key) {
            if !create {
                return Ok(None);
            }
            obj.insert(
                key.clone(),
                if i + 1 == slot.len() {
                    json!([])
                } else {
                    json!({})
                },
            );
        }
        value = obj.get_mut(key).unwrap();
    }
    value
        .as_array_mut()
        .map(Some)
        .ok_or_else(|| "observation_config_shape".into())
}
pub(super) fn add(doc: &mut Value, entry: &OwnedEntry) -> Result<(), String> {
    let arr = array(doc, &entry.slot, true)?.unwrap();
    if !arr.contains(&entry.value) {
        arr.push(entry.value.clone());
    }
    Ok(())
}
pub(super) fn contains(doc: &Value, entry: &OwnedEntry) -> bool {
    let mut value = doc;
    for key in &entry.slot {
        let Some(next) = value.get(key) else {
            return false;
        };
        value = next;
    }
    value
        .as_array()
        .is_some_and(|a| a.iter().filter(|v| **v == entry.value).count() == 1)
}
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Removal {
    Removed,
    Absent,
    Conflict,
}
fn references(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(value) => value.contains(needle),
        Value::Array(values) => values.iter().any(|value| references(value, needle)),
        Value::Object(values) => values.values().any(|value| references(value, needle)),
        _ => false,
    }
}
pub(super) fn remove(
    doc: &mut Value,
    entry: &OwnedEntry,
    consent: &ObservationConsent,
) -> Result<Removal, String> {
    let Some(arr) = array(doc, &entry.slot, false)? else {
        return Ok(Removal::Absent);
    };
    let exact = arr.iter().filter(|v| **v == entry.value).count();
    let old_command = entry.value.get("command").and_then(Value::as_str);
    // 子串仅用于保守识别冲突，从不取得所有权或删除用户值。Kimi 共用 hooks
    // 数组，按 event 区分；原 command 未变但 wrapper/event 被改也仍是冲突。
    let related_edit = arr.iter().any(|value| {
        if *value == entry.value {
            return false;
        }
        let same_event =
            entry.value.get("event").is_none() || value.get("event") == entry.value.get("event");
        old_command.is_some_and(|command| references(value, command))
            || (same_event
                && (references(value, &consent.installation_id)
                    || references(value, &consent.helper_path.to_string_lossy())))
    });
    if exact > 1 || related_edit {
        return Ok(Removal::Conflict);
    }
    if exact == 0 {
        return Ok(Removal::Absent);
    }
    let pos = arr.iter().position(|v| *v == entry.value).unwrap();
    arr.remove(pos);
    Ok(Removal::Removed)
}
pub(super) fn plugin(
    t: &ObservationTarget,
    c: &ObservationConsent,
    endpoint: &Path,
) -> Result<Vec<u8>, String> {
    let path = serde_json::to_string(&c.helper_path).map_err(|_| "observation_invalid_path")?;
    let argv = serde_json::to_string(&args(t, c, endpoint, "plugin"))
        .map_err(|_| "observation_invalid_path")?;
    Ok(format!(r#"// Kaya observation v2; exact contents are recorded in the installation manifest.
import {{ spawn }} from "node:child_process";
const helper = {path};
const argv = {argv};
const watched = new Set(["session.status", "session.idle", "session.error", "permission.asked", "permission.replied", "question.asked", "question.replied", "question.rejected"]);
const short = value => typeof value === "string" && value.length > 0 && value.length <= 256 ? value : undefined;
export const KayaObservation = async () => ({{
  event: async ({{ event }}) => {{
    try {{
      if (!event || !watched.has(event.type)) return;
      const source = event.properties ?? {{}};
      const properties = {{}};
      for (const key of ["sessionID", "requestID", "permissionID", "id", "reply"]) {{
        const value = short(source[key]); if (value !== undefined) properties[key] = value;
      }}
      if (source.status && ["idle", "busy", "retry"].includes(source.status.type)) properties.status = {{ type: source.status.type }};
      if (source.error && ["MessageAbortedError", "APIError", "ProviderAuthError", "UnknownError"].includes(source.error.name)) properties.error = {{ name: source.error.name }};
      const body = JSON.stringify({{ type: event.type, properties }});
      if (Buffer.byteLength(body) > 16384) return;
      const child = spawn(helper, [...argv.slice(0, -1), event.type], {{ stdio: ["pipe", "ignore", "ignore"], windowsHide: true }});
      child.on("error", () => {{}}); child.stdin.on("error", () => {{}});
      child.stdin.end(body);
      const timer = setTimeout(() => {{ try {{ child.kill(); }} catch {{}} }}, 300);
      timer.unref(); child.on("close", () => clearTimeout(timer)); child.unref();
    }} catch {{}}
  }}
}});
"#).into_bytes())
}
