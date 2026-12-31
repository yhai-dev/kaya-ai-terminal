//! 改名 agent 命令名覆盖层(2026-09-13,spec:
//! docs/superpowers/specs/2026-09-13-renamed-agent-command-design.md)。
//!
//! 部分用户会把编程 agent 的 CLI 改名/包一层 wrapper(`claude` →
//! `myclaude`、`codex` → `cx`)。agent_id 是 canonical 身份(配置写入、
//! 授权三元组、模型库绑定都按它索引),改名只影响「识别名」。本模块持久化
//! 用户级的 `agent_id → 自定义命令名列表` 映射:
//!
//! `agent-overrides.json`:
//! ```json
//! { "claude-code": { "commands": ["myclaude"] } }
//! ```
//!
//! 安全边界(spec §6):override 只给**已有 catalog 条目**增加识别名,
//! 不扩大 terminal_write 可写目标范围;名字必须是裸命令名(不含路径
//! 分隔符),防注入绝对路径绕过 PATH 语义。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 单个 override 命令名长度上限(spec §6)。
pub const MAX_COMMAND_NAME_LEN: usize = 128;

/// 命令名覆盖表:agent_id → 额外识别名列表。`#[serde(transparent)]`
/// 保证落盘形状恰为 `{ "<agent_id>": { "commands": [...] } }`。
/// BTreeMap:落盘 key 有序,diff/审计可读。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentOverrides {
    pub entries: BTreeMap<String, CommandOverride>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOverride {
    pub commands: Vec<String>,
}

impl AgentOverrides {
    /// 某 agent 的自定义识别名(无覆盖 → None)。
    pub fn commands_for(&self, agent_id: &str) -> Option<&[String]> {
        self.entries
            .get(agent_id)
            .map(|e| e.commands.as_slice())
            // 空壳条目(手编文件可能留下)与无覆盖同义。
            .filter(|cmds| !cmds.is_empty())
    }
}

/// 覆盖表落盘路径:`agent-overrides.json`(home 注入,
/// 测试用 tempdir 隔离,不污染真实 ~/.kaya)。
pub fn overrides_path(home: &Path) -> PathBuf {
    super::agent_host_root(home).join("agent-overrides.json")
}

/// 读覆盖表:文件不存在 = 空表;读/解析失败降级为空表,不 panic
/// (与 catalog 的 agents.d 坏文件降级风格一致 —— detect / 前台识别
/// 链路不该被一份坏 JSON 卡死)。
pub fn load_overrides(home: &Path) -> AgentOverrides {
    let path = overrides_path(home);
    if super::check_agent_host_path(home, &path).is_err() {
        return AgentOverrides::default();
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return AgentOverrides::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// 原子落盘(0o600):先写 `<path>.tmp` 再 rename,崩溃不留半截 JSON。
/// 照 `channels/session_map.rs::flush` 的 round-119 惯例(同步版本,
/// 调用方自行决定要不要 spawn_blocking)。
pub fn save_overrides(home: &Path, overrides: &AgentOverrides) -> std::io::Result<()> {
    let path = overrides_path(home);
    super::check_agent_host_path(home, &path)?;
    if let Some(parent) = path.parent() {
        crate::data_root::create_dir_all_0700(parent).map_err(std::io::Error::other)?;
    }
    let json = serde_json::to_string_pretty(&overrides.entries)?;
    let tmp = path.with_extension("json.tmp");
    super::check_agent_host_path(home, &tmp)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    // 隐私惯例(round-119):~/.kaya 下的持久化文件创建即 0o600,
    // umask 默认 0644 会让同机其它用户可读。rename 保留 inode,
    // tmp 的 mode 即最终 mode。
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    // mode() 只管新建;崩溃残留的同名旧 tmp 可能是 0644,truncate
    // 复用前顺手收紧既有 inode 权限。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = f.metadata()?;
        if m.permissions().mode() & 0o777 != 0o600 {
            let mut perms = m.permissions();
            perms.set_mode(0o600);
            std::fs::set_permissions(&tmp, perms)?;
        }
    }
    use std::io::Write;
    f.write_all(json.as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// 设置某 agent 的自定义识别名(整体替换)。每个名字:trim 后非空、
/// 不含 `/` / `\` 路径分隔符(必须是裸命令名)、长度 ≤ 128,保序去重。
/// 任一校验失败即报错(指明是哪个名字),不静默丢弃、不部分生效。
/// 空列表 = 删除该 agent 的覆盖条目(不写空壳)。
/// 2026-10-06 错误码化:错误是 sentinel(`agent_override_name_*`),
/// 用户可见措辞由前端 localizeAgentError 按 locale 映射(此前中文
/// 硬编码在英文界面原样上屏)。
pub fn set_commands(
    overrides: &mut AgentOverrides,
    agent_id: &str,
    commands: Vec<String>,
) -> Result<(), String> {
    let mut cleaned: Vec<String> = Vec::with_capacity(commands.len());
    for raw in &commands {
        let name = raw.trim();
        if name.is_empty() {
            return Err("agent_override_name_empty".to_string());
        }
        if name.contains('/') || name.contains('\\') {
            return Err(format!("agent_override_name_separator:{name}"));
        }
        if name.len() > MAX_COMMAND_NAME_LEN {
            return Err(format!("agent_override_name_too_long:{name}"));
        }
        if !cleaned.iter().any(|c| c == name) {
            cleaned.push(name.to_string());
        }
    }
    if cleaned.is_empty() {
        overrides.entries.remove(agent_id);
    } else {
        overrides
            .entries
            .insert(agent_id.to_string(), CommandOverride { commands: cleaned });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_save_and_load() {
        let home = tempfile::tempdir().unwrap();
        let mut ov = AgentOverrides::default();
        set_commands(&mut ov, "claude-code", vec!["myclaude".into()]).unwrap();
        set_commands(&mut ov, "codex", vec!["cx".into(), "cx2".into()]).unwrap();
        save_overrides(home.path(), &ov).unwrap();
        let loaded = load_overrides(home.path());
        assert_eq!(loaded, ov);
        // 落盘形状锁死:{ "<id>": { "commands": [...] } }
        let text = std::fs::read_to_string(overrides_path(home.path())).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            v["claude-code"]["commands"][0],
            serde_json::Value::String("myclaude".into())
        );
    }

    #[test]
    fn load_missing_file_and_broken_json_degrade_to_empty() {
        let home = tempfile::tempdir().unwrap();
        // 缺文件 → 空表
        assert_eq!(load_overrides(home.path()), AgentOverrides::default());
        // 坏 JSON → 空表,不 panic
        std::fs::create_dir_all(overrides_path(home.path()).parent().unwrap()).unwrap();
        std::fs::write(overrides_path(home.path()), "not json{").unwrap();
        assert_eq!(load_overrides(home.path()), AgentOverrides::default());
    }

    #[test]
    fn set_commands_validates_names() {
        let mut ov = AgentOverrides::default();
        // 空名 / 全空白
        assert!(set_commands(&mut ov, "a", vec!["".into()]).is_err());
        assert!(set_commands(&mut ov, "a", vec!["   ".into()]).is_err());
        // 路径分隔符(两种)
        assert!(set_commands(&mut ov, "a", vec!["/usr/bin/claude".into()]).is_err());
        assert!(set_commands(&mut ov, "a", vec![r"C:\Tools\claude".into()]).is_err());
        assert!(set_commands(&mut ov, "a", vec!["dir/claude".into()]).is_err());
        // 超长
        let long = "x".repeat(MAX_COMMAND_NAME_LEN + 1);
        assert!(set_commands(&mut ov, "a", vec![long]).is_err());
        // 校验失败不部分生效:前面有好名字,后面一个坏的 → 整体拒绝
        assert!(
            set_commands(&mut ov, "a", vec!["good".into(), "bad/name".into()]).is_err(),
            "任一名字非法则整体报错"
        );
        assert!(ov.commands_for("a").is_none(), "失败不得留下部分写入");
    }

    #[test]
    fn set_commands_trims_dedupes_and_empty_list_removes_entry() {
        let mut ov = AgentOverrides::default();
        // trim + 保序去重(重复只留首次出现)
        set_commands(
            &mut ov,
            "claude-code",
            vec![" myclaude ".into(), "cl".into(), "myclaude".into()],
        )
        .unwrap();
        assert_eq!(
            ov.commands_for("claude-code"),
            Some(&["myclaude".to_string(), "cl".to_string()][..])
        );
        // 空列表 = 删条目(不写空壳)
        set_commands(&mut ov, "claude-code", Vec::new()).unwrap();
        assert!(ov.commands_for("claude-code").is_none());
        assert!(!ov.entries.contains_key("claude-code"), "不得残留空壳条目");
        // 删不存在的条目 = 幂等成功
        set_commands(&mut ov, "nope", Vec::new()).unwrap();
    }

    #[test]
    fn commands_for_treats_empty_entry_as_absent() {
        // 手编文件留下的空壳("commands": [])与无覆盖同义。
        let mut ov = AgentOverrides::default();
        ov.entries.insert(
            "a".into(),
            CommandOverride {
                commands: Vec::new(),
            },
        );
        assert!(ov.commands_for("a").is_none());
    }

    /// 隐私回归锁(0o600):agent-overrides.json 创建即必须 owner-only。
    /// unix-only:权限位语义是 unix 的(同 session_map 测试惯例)。
    #[cfg(unix)]
    #[test]
    fn saved_file_is_owner_only_0600() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let mut ov = AgentOverrides::default();
        set_commands(&mut ov, "a", vec!["x".into()]).unwrap();
        save_overrides(home.path(), &ov).unwrap();
        let mode = std::fs::metadata(overrides_path(home.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "agent-overrides.json 必须 0o600,got {mode:o}");
    }
}
