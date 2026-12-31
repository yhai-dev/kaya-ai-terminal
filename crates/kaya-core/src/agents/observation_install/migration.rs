//! 仅显式启用时迁移已知旧模板。路径片段/marker 不授予删除或覆盖所有权。
use super::*;
use serde_json::{json, Value};
const OLD_STATE: &str = include_str!("legacy/kaya_tune_state.py");
const OLD_STATUS: &str = include_str!("legacy/claude-statusline.sh");
const OLD_CLAUDE: &str = include_str!("../tune_scripts/claude-hook.sh");
const OLD_KIMI: &str = include_str!("../tune_scripts/kimi-hook.sh");
const OLD_CODEX: &str = include_str!("../tune_scripts/codex-notify.sh");
const OLD_PLUGIN: &str = include_str!("../tune_scripts/opencode-kaya-status.js");
fn tune(t: &ObservationTarget) -> PathBuf {
    t.kaya_home.join("agent-tune")
}
pub(super) fn paths(t: &ObservationTarget) -> Vec<PathBuf> {
    match t.agent_id.as_str() {
        "claude-code" => vec![
            tune(t).join("claude-statusline.sh"),
            tune(t).join("kaya_tune_state.py"),
        ],
        "codex" => vec![
            t.config_path.parent().unwrap().join("kaya.config.toml"),
            t.config_path.parent().unwrap().join("config.toml"),
        ],
        "opencode" => vec![t.config_path.with_file_name("kaya-status.js")],
        _ => vec![],
    }
}
fn exact_script(t: &ObservationTarget, name: &str, body: &str) -> Result<(), String> {
    if read(&tune(t).join(name))?.as_deref() != Some(body.as_bytes()) {
        return Err("observation_legacy_modified".into());
    }
    let state = read(&tune(t).join("kaya_tune_state.py"))?;
    if state.as_deref() != Some(OLD_STATE.as_bytes())
        && state.as_deref() != Some(include_bytes!("../tune_scripts/kaya_tune_state.py").as_slice())
    {
        return Err("observation_legacy_modified".into());
    }
    Ok(())
}
fn references_command(value: &Value, path: &Path) -> bool {
    match value {
        Value::Object(object) => object.iter().any(|(key, value)| {
            (key == "command"
                && value
                    .as_str()
                    .is_some_and(|command| command.contains(path.to_string_lossy().as_ref())))
                || references_command(value, path)
        }),
        Value::Array(array) => array.iter().any(|value| references_command(value, path)),
        _ => false,
    }
}
pub(super) fn remove_legacy_entries(t: &ObservationTarget, doc: &mut Value) -> Result<(), String> {
    if t.agent_id == "claude-code" {
        for event in ["SessionStart", "UserPromptSubmit", "Stop", "Notification"] {
            let command = format!("\"{}\" {}", tune(t).join("claude-hook.sh").display(), event);
            let exact = json!({"hooks":[{"type":"command","command":command}]});
            if let Some(arr) = doc
                .get_mut("hooks")
                .and_then(|h| h.get_mut(event))
                .and_then(Value::as_array_mut)
            {
                for entry in arr.iter() {
                    if entry
                        .get("hooks")
                        .and_then(Value::as_array)
                        .is_some_and(|h| {
                            h.iter().any(|h| h.get("command") == Some(&json!(command)))
                        })
                    {
                        if entry != &exact {
                            return Err("observation_legacy_modified".into());
                        }
                        exact_script(t, "claude-hook.sh", OLD_CLAUDE)?;
                    }
                }
                arr.retain(|e| e != &exact);
            }
        }
    } else if t.agent_id == "kimi-code" {
        for event in [
            "UserPromptSubmit",
            "Stop",
            "Notification",
            "SessionHeartbeat",
        ] {
            let command = format!("\"{}\" {}", tune(t).join("kimi-hook.sh").display(), event);
            let exact = json!({"event":event,"command":command,"timeout":5});
            if let Some(arr) = doc.get_mut("hooks").and_then(Value::as_array_mut) {
                for entry in arr
                    .iter()
                    .filter(|e| e.get("command") == Some(&json!(command)))
                {
                    if entry != &exact {
                        return Err("observation_legacy_modified".into());
                    }
                    exact_script(t, "kimi-hook.sh", OLD_KIMI)?;
                }
                arr.retain(|e| e != &exact);
            }
        }
    }
    let old_script = match t.agent_id.as_str() {
        "claude-code" => Some("claude-hook.sh"),
        "kimi-code" => Some("kimi-hook.sh"),
        _ => None,
    };
    if old_script.is_some_and(|name| references_command(doc, &tune(t).join(name))) {
        return Err("observation_legacy_modified".into());
    }
    Ok(())
}
pub(super) fn prepare(t: &ObservationTarget) -> Result<Vec<Change>, String> {
    let mut changes = Vec::new();
    if t.agent_id == "opencode" {
        let path = t.config_path.with_file_name("kaya-status.js");
        let before = read(&path)?;
        if let Some(bytes) = &before {
            if bytes != OLD_PLUGIN.as_bytes() {
                return Err("observation_legacy_modified".into());
            }
            changes.push(Change {
                path,
                before,
                after: None,
            });
        }
    } else if t.agent_id == "codex" {
        for path in paths(t) {
            let before = read(&path)?;
            let mut doc = configuration::parse(&path, before.as_deref())?;
            let command = tune(t).join("codex-notify.sh").display().to_string();
            if let Some(value) = doc.get("notify") {
                if value
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(&command)))
                {
                    if value != &json!([command]) {
                        return Err("observation_legacy_modified".into());
                    }
                    exact_script(t, "codex-notify.sh", OLD_CODEX)?;
                    doc.as_object_mut().unwrap().remove("notify");
                    let after = Some(configuration::encode(&path, &doc)?);
                    changes.push(Change {
                        path,
                        before,
                        after,
                    });
                }
            }
        }
    } else if t.agent_id == "claude-code" {
        let config = read(&t.config_path)?;
        let doc = configuration::parse(&t.config_path, config.as_deref())?;
        let command = format!("\"{}\"", tune(t).join("claude-statusline.sh").display());
        let exact_status = json!({"type":"command","command":command});
        if doc.get("statusLine").is_some_and(|value| {
            references_command(value, &tune(t).join("claude-statusline.sh"))
                && value != &exact_status
        }) {
            return Err("observation_legacy_modified".into());
        }
        if doc.get("statusLine") == Some(&exact_status) {
            for (name, old, new) in [
                (
                    "claude-statusline.sh",
                    OLD_STATUS,
                    include_str!("../tune_scripts/claude-statusline.sh"),
                ),
                (
                    "kaya_tune_state.py",
                    OLD_STATE,
                    include_str!("../tune_scripts/kaya_tune_state.py"),
                ),
            ] {
                let path = tune(t).join(name);
                let before = read(&path)?;
                if before.as_deref() == Some(new.as_bytes()) {
                    continue;
                }
                if before.as_deref() != Some(old.as_bytes()) {
                    return Err("observation_legacy_modified".into());
                }
                changes.push(Change {
                    path,
                    before,
                    after: Some(new.as_bytes().to_vec()),
                });
            }
        }
    }
    Ok(changes)
}
pub(super) fn has_legacy(t: &ObservationTarget) -> Result<bool, String> {
    match t.agent_id.as_str() {
        "opencode" => Ok(read(&t.config_path.with_file_name("kaya-status.js"))?.is_some()),
        "codex" => {
            for p in paths(t) {
                let b = read(&p)?;
                let d = configuration::parse(&p, b.as_deref())?;
                if d.get("notify").and_then(Value::as_array).is_some_and(|a| {
                    a.iter().any(|v| {
                        v.as_str() == Some(&tune(t).join("codex-notify.sh").display().to_string())
                    })
                }) {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => {
            let bytes = read(&t.config_path)?;
            let doc = configuration::parse(&t.config_path, bytes.as_deref())?;
            let mut stripped = doc.clone();
            remove_legacy_entries(t, &mut stripped)?;
            Ok(stripped != doc)
        }
    }
}
