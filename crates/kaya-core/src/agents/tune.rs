//! Agent Tune 只管理状态栏渲染与自动压缩开关，不管理压缩阈值。
//! 生命周期 Hook / notify / 事件插件由 observation_install 独立管理；
//! 旧 Tune API 的 apply / unapply 都不能增删观测条目。
//! 路径由调用方解析；同文件 RMW 与模型同步、优化、观测共用固定 inode 锁。

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::config::{config_path_for, read_json_object, read_toml_table, write_with_backup};

// —— 公共 wire 类型 ——

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TuneItemStatus {
    Applied,
    Missing,
    Conflict,
    Unsupported,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TuneItem {
    /// 稳定标识，例如 "statusline" / "autocompact" / "compaction"。
    pub key: String,
    pub status: TuneItemStatus,
    /// 冲突说明等类别标记(不含敏感内容)。
    pub detail: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TuneStatus {
    pub agent_id: String,
    /// "applied" | "partial" | "conflict" | "none"。无内置条目时为 "none"。
    pub overall: String,
    pub items: Vec<TuneItem>,
}

pub fn tune_supported(agent_id: &str) -> bool {
    matches!(agent_id, "claude-code" | "kimi-code" | "opencode" | "codex")
}

pub fn tune_inspect(
    agent_id: &str,
    config_base: &Path,
    kaya_home: &Path,
) -> Result<TuneStatus, String> {
    tune_with(agent_id, config_base, kaya_home, Op::Inspect, is_windows())
}

pub fn tune_apply(
    agent_id: &str,
    config_base: &Path,
    kaya_home: &Path,
) -> Result<TuneStatus, String> {
    tune_with(agent_id, config_base, kaya_home, Op::Apply, is_windows())
}

pub fn tune_unapply(
    agent_id: &str,
    config_base: &Path,
    kaya_home: &Path,
) -> Result<TuneStatus, String> {
    tune_with(agent_id, config_base, kaya_home, Op::Unapply, is_windows())
}

/// Windows 判定单点(cfg! 只出现在这里;测试经 `tune_with` 显式注入)。
fn is_windows() -> bool {
    cfg!(windows)
}

// —— 脚本模板(include_str! 内嵌,安装到 ~/.kaya/agent-tune/) ——

const STATE_PY_NAME: &str = "kaya_tune_state.py";
const STATE_PY: &str = include_str!("tune_scripts/kaya_tune_state.py");
const CLAUDE_STATUSLINE_SH: &str = include_str!("tune_scripts/claude-statusline.sh");
#[cfg(test)]
const CLAUDE_HOOK_SH: &str = include_str!("tune_scripts/claude-hook.sh");
#[cfg(test)]
const KIMI_HOOK_SH: &str = include_str!("tune_scripts/kimi-hook.sh");
#[cfg(test)]
const CODEX_NOTIFY_SH: &str = include_str!("tune_scripts/codex-notify.sh");
#[cfg(test)]
const OPENCODE_PLUGIN: &str = include_str!("tune_scripts/opencode-kaya-status.js");
/// opencode 插件文件的 kaya 标记注释(inspect / unapply 认这个)。

const CODEX_STATUS_LINE_ITEMS: [&str; 4] = [
    "model-with-reasoning",
    "context-used",
    "context-window-size",
    "current-dir",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Inspect,
    Apply,
    Unapply,
}

use TuneItemStatus::{Applied, Conflict, Missing, Unsupported};

fn item(key: &str, status: TuneItemStatus, detail: Option<&str>) -> TuneItem {
    TuneItem {
        key: key.to_string(),
        status,
        detail: detail.map(|d| d.to_string()),
    }
}

fn overall_of(items: &[TuneItem]) -> String {
    if items.iter().any(|i| i.status == Conflict) {
        "conflict".to_string()
    } else if !items.is_empty() && items.iter().all(|i| i.status == Applied) {
        "applied".to_string()
    } else if items
        .iter()
        .all(|i| matches!(i.status, Missing | Unsupported))
    {
        "none".to_string()
    } else {
        "partial".to_string()
    }
}

/// kaya 标记判定:命令字符串包含 `agent-tune/<脚本名>`(与绝对路径前缀
/// 无关 —— kaya_home 迁移 / dev variant 都不影响识别)。
/// 2026-10-16:Windows 上 `Path::display()` 产出反斜杠路径,只认正斜杠
/// 会让 inspect / unapply 在 Windows 上永远认不出 kaya 条目(CI windows
/// leg 实测 9 连红)—— 两种分隔符都算。
fn is_kaya_command(cmd: &str, script_name: &str) -> bool {
    cmd.contains(&format!("agent-tune/{script_name}"))
        || cmd.contains(&format!("agent-tune\\{script_name}"))
}

/// fill-missing 配置项的统一状态:缺失 → Missing;值与 kaya 推荐值全同 →
/// Applied;已存在但不同(用户自己设的)→ Applied + "user_value"(尊重,
/// apply 不覆盖、unapply 不动)。
fn fill_missing_state<V: PartialEq>(
    cur: Option<&V>,
    recommended: &V,
) -> (TuneItemStatus, Option<&'static str>) {
    match cur {
        None => (Missing, None),
        Some(v) if v == recommended => (Applied, None),
        Some(_) => (Applied, Some("user_value")),
    }
}

// —— 脚本 / 插件文件安装 ——

/// 以指定 mode 写文件(Unix;内容全同由调用方跳过,这里只管原子性不强的
/// 直接写 + 权限收紧 —— 脚本/插件不含敏感内容,0o700/0o600 是执行位与
/// 一致性要求)。truncate 复用既有 inode 时 mode() 不管旧权限,写后显式
/// set_permissions 修正。
#[cfg(unix)]
fn write_file_mode(path: &Path, content: &str, mode: u32) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(mode)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    f.write_all(content.as_bytes())
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    drop(f);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

#[cfg(not(unix))]
fn write_file_mode(path: &Path, content: &str, _mode: u32) -> Result<(), String> {
    std::fs::write(path, content).map_err(|e| format!("write {}: {e}", path.display()))
}

/// 安装脚本到 `kaya_home/agent-tune/`(目录 0o700,文件 0o700;内容全同
/// 则跳过重写,只确保权限)。返回脚本目录。
fn install_scripts(kaya_home: &Path, scripts: &[(&str, &str)]) -> Result<PathBuf, String> {
    let dir = kaya_home.join("agent-tune");
    crate::data_root::create_dir_all_0700(&dir)?;
    for (name, content) in scripts {
        let path = dir.join(name);
        let up_to_date = std::fs::read_to_string(&path)
            .map(|existing| existing == *content)
            .unwrap_or(false);
        if !up_to_date {
            write_file_mode(&path, content, 0o700)?;
        } else {
            // 内容全同跳过重写;权限过宽顺手收紧
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(m) = std::fs::metadata(&path) {
                    if m.permissions().mode() & 0o777 != 0o700 {
                        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                            .map_err(|e| format!("chmod {}: {e}", path.display()))?;
                    }
                }
            }
        }
    }
    Ok(dir)
}

/// opencode 插件文件写入(0o600;进程内 JS,不需要执行位)。

// —— 主流程 ——

fn tune_with(
    agent_id: &str,
    config_base: &Path,
    kaya_home: &Path,
    op: Op,
    windows: bool,
) -> Result<TuneStatus, String> {
    if !tune_supported(agent_id) {
        return Err(format!(
            "不支持的 agent: {agent_id}(支持: claude-code / kimi-code / opencode / codex)"
        ));
    }
    // Kimi 仍可分析配置，但没有需要持锁改写的内置条目。
    let _path_guard = if op != Op::Inspect && agent_id != "kimi-code" {
        let path = config_path_for(agent_id, config_base).ok_or("unsupported_agent")?;
        Some(super::config_lock::acquire(&path)?)
    } else {
        None
    };
    let items = match agent_id {
        "claude-code" => claude_tune(config_base, kaya_home, op, windows)?,
        "kimi-code" => Vec::new(),
        "codex" => codex_tune(config_base, op)?,
        "opencode" => opencode_tune(config_base, kaya_home, op, windows)?,
        _ => unreachable!("tune_supported 已过滤"),
    };
    Ok(TuneStatus {
        agent_id: agent_id.to_string(),
        overall: overall_of(&items),
        items,
    })
}

// —— claude-code(~/.claude/settings.json,JSON) ——

fn claude_statusline_state(
    obj: &serde_json::Map<String, Value>,
) -> (TuneItemStatus, Option<&'static str>) {
    match obj.get("statusLine") {
        None => (Missing, None),
        Some(v) => match v.get("command").and_then(|c| c.as_str()) {
            Some(c) if is_kaya_command(c, "claude-statusline.sh") => (Applied, None),
            Some(_) => (Conflict, Some("user_defined")),
            // 用户自有的非 command 形态 / 缺 command 字段 —— 不覆盖
            None => (Conflict, Some("unexpected_shape")),
        },
    }
}

/// 单个 hook matcher-group 条目里是否含 kaya hook 命令。

fn claude_tune(
    config_base: &Path,
    kaya_home: &Path,
    op: Op,
    windows: bool,
) -> Result<Vec<TuneItem>, String> {
    let path = config_path_for("claude-code", config_base).expect("claude-code 必有配置路径");
    let mut obj = read_json_object(&path)?;
    let script_dir = kaya_home.join("agent-tune");
    let mut changed = false;

    if op == Op::Apply && !windows {
        install_scripts(
            kaya_home,
            &[
                (STATE_PY_NAME, STATE_PY),
                ("claude-statusline.sh", CLAUDE_STATUSLINE_SH),
            ],
        )?;
    }

    // —— statusline(脚本类,Windows 跳过)——
    if !windows {
        let (st, _) = claude_statusline_state(&obj);
        match op {
            Op::Apply if st == Missing => {
                obj.insert(
                    "statusLine".to_string(),
                    json!({
                        "type": "command",
                        "command": format!("\"{}\"", script_dir.join("claude-statusline.sh").display()),
                    }),
                );
                changed = true;
            }
            Op::Unapply if st == Applied => {
                obj.remove("statusLine");
                changed = true;
            }
            _ => {}
        }
    }

    // —— autocompact(fill-missing;unapply 不动)——
    if op == Op::Apply && !obj.contains_key("autoCompactEnabled") {
        obj.insert("autoCompactEnabled".to_string(), json!(true));
        changed = true;
    }

    if changed {
        let text = serde_json::to_string_pretty(&obj).map_err(|e| format!("serialize: {e}"))?;
        write_with_backup(&path, &text)?;
    }

    // 条目由最终状态派生(三方一致)
    let mut items = Vec::new();
    if windows {
        items.push(item("statusline", Unsupported, Some("windows_unsupported")));
    } else {
        let (st, d) = claude_statusline_state(&obj);
        items.push(item("statusline", st, d));
    }
    let (st, d) = fill_missing_state(obj.get("autoCompactEnabled"), &json!(true));
    items.push(item("autocompact", st, d));
    Ok(items)
}

// —— Kimi Code: 历史状态栏迁移（不属于内置推荐） ——

fn kimi_tui_path(config_base: &Path) -> Result<PathBuf, String> {
    let config_path = config_path_for("kimi-code", config_base).expect("kimi-code 必有配置路径");
    Ok(config_path
        .parent()
        .ok_or_else(|| "kimi config path has no parent".to_string())?
        .join("tui.toml"))
}

/// 2026-10-21(kimi statusline 交还官方,方案 A)的**存量迁移**:旧版
/// kaya 曾往 `tui.toml` 的 `[status_line]` 写入指向 `kimi-statusline.sh`
/// 的 `command`(自绘一行遮蔽官方完整 footer);本函数把它摘除,官方
/// 内建 footer 自动恢复。挂点在 boot(壳层
/// `agent_tune_tauri::spawn_kimi_statusline_migration`),只读路径
/// (`tune_inspect`)不调 —— 「只读路径零写副作用」纪律。
///
/// 语义(测试锁死):
/// - 只摘 `is_kaya_command(.., "kimi-statusline.sh")` 的 command;
///   **用户自定义 command 一律不碰**(与 Conflict user_defined 同纪律);
/// - 摘除后表空则连 `[status_line]` 一起删(沿用原 unapply 收敛语义);
///   `items` 与 tui.toml 其它键保留;写入走 `write_with_backup`;
/// - 幂等:无 kaya command 时不写盘、不产 `.bak`;重复执行零差异;
/// - tui.toml 不存在时不新建文件(read_toml_table 对缺失文件返回空表,
///   查无 status_line 即早退);
/// - 路径由调用方注入(config_base 语义同 `agent_home("kimi-code")`,
///   尊重 KIMI_CODE_HOME;本模块不读环境变量)。
///
/// 返回 Ok(true) 表示本次有摘除动作(供壳层记一条 info 日志)。
pub fn migrate_kimi_statusline(config_base: &Path) -> Result<bool, String> {
    let tui_path = kimi_tui_path(config_base)?;
    // 缺文件的只读迁移不能创建目录/锁。
    if !tui_path.exists() {
        return Ok(false);
    }
    let _path_guard = super::config_lock::acquire(&tui_path)?;
    let mut tui = read_toml_table(&tui_path)?;
    let table_empty = match tui.get_mut("status_line") {
        Some(toml::Value::Table(t)) => {
            let is_kaya = t
                .get("command")
                .and_then(|v| v.as_str())
                .is_some_and(|c| is_kaya_command(c, "kimi-statusline.sh"));
            if !is_kaya {
                return Ok(false); // 用户自定义 / 无 command:不碰
            }
            t.remove("command");
            t.is_empty()
        }
        // 无 [status_line] / 形状异常(非表):不碰
        _ => return Ok(false),
    };
    if table_empty {
        tui.remove("status_line");
    }
    let text = toml::to_string_pretty(&tui).map_err(|e| format!("serialize: {e}"))?;
    write_with_backup(&tui_path, &text)?;
    Ok(true)
}

// —— codex($CODEX_HOME/kaya.config.toml,kaya 专属 profile) ——

fn codex_statusline_state(t: &toml::Table) -> (TuneItemStatus, Option<&'static str>) {
    match t.get("tui") {
        None => (Missing, None),
        Some(toml::Value::Table(tui)) => match tui.get("status_line") {
            None => (Missing, None),
            Some(toml::Value::Array(arr)) => {
                let got: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
                if got.len() == arr.len() && got == CODEX_STATUS_LINE_ITEMS {
                    (Applied, None)
                } else {
                    (Conflict, Some("user_modified"))
                }
            }
            // null(官方语义 = 关掉状态栏)或其它形态:用户改过,不覆盖
            Some(_) => (Conflict, Some("user_modified")),
        },
        Some(_) => (Conflict, Some("unexpected_shape")),
    }
}

fn codex_tune(config_base: &Path, op: Op) -> Result<Vec<TuneItem>, String> {
    let path = config_path_for("codex", config_base).expect("codex 必有配置路径");
    let mut t = read_toml_table(&path)?;
    let mut changed = false;

    // —— statusline([tui] status_line,纯配置,Windows 也写)——
    {
        let (st, _) = codex_statusline_state(&t);
        match op {
            Op::Apply if st == Missing => {
                let arr = toml::Value::Array(
                    CODEX_STATUS_LINE_ITEMS
                        .iter()
                        .map(|s| toml::Value::String(s.to_string()))
                        .collect(),
                );
                match t.get_mut("tui") {
                    Some(existing) => {
                        if let Some(tbl) = existing.as_table_mut() {
                            tbl.insert("status_line".to_string(), arr);
                            changed = true;
                        }
                    }
                    None => {
                        let mut tui = toml::Table::new();
                        tui.insert("status_line".to_string(), arr);
                        t.insert("tui".to_string(), toml::Value::Table(tui));
                        changed = true;
                    }
                }
            }
            Op::Unapply if st == Applied => {
                let mut table_empty = false;
                if let Some(tbl) = t.get_mut("tui").and_then(|v| v.as_table_mut()) {
                    tbl.remove("status_line");
                    changed = true;
                    table_empty = tbl.is_empty();
                }
                if table_empty {
                    t.remove("tui");
                }
            }
            _ => {}
        }
    }

    if changed {
        let text = toml::to_string_pretty(&t).map_err(|e| format!("serialize: {e}"))?;
        write_with_backup(&path, &text)?;
    }

    let (st, d) = codex_statusline_state(&t);
    Ok(vec![item("statusline", st, d)])
}

// —— opencode(opencode.json + plugins/kaya-status.js) ——

fn opencode_compaction_state(
    obj: &serde_json::Map<String, Value>,
) -> (TuneItemStatus, Option<&'static str>) {
    match obj.get("compaction") {
        None => (Missing, None),
        Some(Value::Object(c)) => fill_missing_state(c.get("auto"), &json!(true)),
        Some(_) => (Conflict, Some("unexpected_shape")),
    }
}

fn opencode_tune(
    config_base: &Path,
    kaya_home: &Path,
    op: Op,
    windows: bool,
) -> Result<Vec<TuneItem>, String> {
    let path = config_path_for("opencode", config_base).expect("opencode 必有配置路径");
    let mut obj = read_json_object(&path)?;
    let mut changed = false;
    let _ = (kaya_home, windows);

    // —— compaction(fill-missing;对象不存在建对象;unapply 不动)——
    if op == Op::Apply {
        match obj.get("compaction") {
            None => {
                obj.insert("compaction".to_string(), json!({"auto": true}));
                changed = true;
            }
            Some(Value::Object(c)) if !c.contains_key("auto") => {
                obj.get_mut("compaction")
                    .and_then(|v| v.as_object_mut())
                    .expect("已校验对象")
                    .insert("auto".to_string(), json!(true));
                changed = true;
            }
            _ => {}
        }
    }

    if changed {
        let text = serde_json::to_string_pretty(&obj).map_err(|e| format!("serialize: {e}"))?;
        write_with_backup(&path, &text)?;
    }

    let mut items = Vec::new();
    let (st, d) = opencode_compaction_state(&obj);
    items.push(item("compaction", st, d));
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixture {
        _temp: tempfile::TempDir,
        config_base: PathBuf,
        kaya_home: PathBuf,
    }

    fn fixture() -> Fixture {
        // 2026-10-15 发版 review round-2 R2-4:CLAUDE_CONFIG_DIR 环境覆盖
        // 会让 claude fixture 落到用户真实配置目录(测试写盘 = 动用户
        // 文件),直接失败而不是静默跑偏(与 model_library::
        // orchestration_home 同模式;KIMI_CODE_HOME / CODEX_HOME 同理)。
        assert!(
            std::env::var_os("CLAUDE_CONFIG_DIR").is_none()
                && std::env::var_os("KIMI_CODE_HOME").is_none()
                && std::env::var_os("CODEX_HOME").is_none()
                && std::env::var_os("XDG_CONFIG_HOME").is_none(),
            "tune tests inject home; unset agent config overrides (including XDG_CONFIG_HOME) first"
        );
        let temp = tempfile::tempdir().unwrap();
        Fixture {
            config_base: temp.path().join("home"),
            kaya_home: temp.path().join("kaya"),
            _temp: temp,
        }
    }

    fn write_config(f: &Fixture, agent: &str, content: &str) -> PathBuf {
        let path = config_path_for(agent, &f.config_base).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    fn item_of<'a>(status: &'a TuneStatus, key: &str) -> &'a TuneItem {
        status
            .items
            .iter()
            .find(|i| i.key == key)
            .unwrap_or_else(|| panic!("item {key} 应存在: {:?}", status.items))
    }

    fn apply(f: &Fixture, agent: &str) -> TuneStatus {
        tune_with(agent, &f.config_base, &f.kaya_home, Op::Apply, false).unwrap()
    }

    fn inspect(f: &Fixture, agent: &str) -> TuneStatus {
        tune_with(agent, &f.config_base, &f.kaya_home, Op::Inspect, false).unwrap()
    }

    fn unapply(f: &Fixture, agent: &str) -> TuneStatus {
        tune_with(agent, &f.config_base, &f.kaya_home, Op::Unapply, false).unwrap()
    }

    // —— fresh apply:配置内容断言，未知字段保留 ——

    #[test]
    fn fresh_apply_claude_all_applied() {
        let f = fixture();
        let status = apply(&f, "claude-code");
        assert_eq!(status.overall, "applied");
        let path = config_path_for("claude-code", &f.config_base).unwrap();
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(doc.get("statusLine").is_some());
        assert_eq!(doc["autoCompactEnabled"], true);
        assert!(doc.get("hooks").is_none());
        assert!(!f.kaya_home.join("agent-tune/claude-hook.sh").exists());
        assert!(status.items.iter().all(|item| item.key != "hooks"));
    }

    #[test]
    fn fresh_apply_kimi_leaves_compaction_threshold_unset() {
        let f = fixture();
        let path = config_path_for("kimi-code", &f.config_base).unwrap();
        let status = apply(&f, "kimi-code");
        assert!(
            !path.parent().unwrap().exists(),
            "Kimi 内置优化不需要创建配置目录或锁"
        );
        assert!(!path.exists(), "不为 Kimi 新建阈值配置");
        assert_eq!(status.overall, "none");
        assert!(status.items.is_empty());
        assert!(!f.kaya_home.join("agent-tune").exists());
        assert!(!kimi_tui_path(&f.config_base).unwrap().exists());
    }

    #[test]
    fn kimi_leaves_compaction_threshold_unset_in_an_existing_loop_control_table() {
        let f = fixture();
        let original = "# User setting\n[loop_control]\ncompaction_max_attempts = 3\n";
        let path = write_config(&f, "kimi-code", original);
        apply(&f, "kimi-code");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!PathBuf::from(format!("{}.bak", path.display())).exists());
    }

    #[test]
    fn fresh_apply_codex_leaves_compaction_threshold_unset() {
        let f = fixture();
        let status = apply(&f, "codex");
        assert_eq!(status.overall, "applied");
        let table = read_toml_table(&config_path_for("codex", &f.config_base).unwrap()).unwrap();
        assert_eq!(table.get("model_auto_compact_token_limit"), None);
        assert!(table.get("notify").is_none());
        assert!(table["tui"]["status_line"].is_array());
        assert!(!f.kaya_home.join("agent-tune").exists());
    }

    #[test]
    fn fresh_apply_opencode_all_applied() {
        let f = fixture();
        let status = apply(&f, "opencode");
        assert_eq!(status.overall, "applied");
        let path = config_path_for("opencode", &f.config_base).unwrap();
        assert!(!path
            .parent()
            .unwrap()
            .join("plugins/kaya-status.js")
            .exists());
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(doc["compaction"], json!({"auto": true}));
        assert_eq!(status.items.len(), 1);
        assert_eq!(status.items[0].key, "compaction");
    }

    // —— 幂等 ——

    #[test]
    fn apply_is_idempotent() {
        for agent in ["claude-code", "codex", "opencode"] {
            let f = fixture();
            apply(&f, agent);
            let path = config_path_for(agent, &f.config_base).unwrap();
            let first = std::fs::read(&path).unwrap();
            apply(&f, agent);
            assert_eq!(first, std::fs::read(&path).unwrap());
        }
    }

    // —— conflict 语义 ——

    #[test]
    fn claude_user_statusline_conflict_not_overwritten() {
        let f = fixture();
        let path = write_config(
            &f,
            "claude-code",
            r#"{"statusLine":{"type":"command","command":"my-own-statusline"}}"#,
        );
        let status = apply(&f, "claude-code");
        assert_eq!(status.overall, "conflict");
        let it = item_of(&status, "statusline");
        assert_eq!(it.status, Conflict);
        assert_eq!(it.detail.as_deref(), Some("user_defined"));
        // 不覆盖用户配置
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["statusLine"]["command"], "my-own-statusline");
        // unapply 不动用户的 statusLine
        let status = unapply(&f, "claude-code");
        assert_eq!(item_of(&status, "statusline").status, Conflict);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["statusLine"]["command"], "my-own-statusline");
    }

    #[test]
    fn claude_unapply_removes_only_kaya_entries() {
        let f = fixture();
        let source =
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"third-party"}]}]}}"#;
        let path = write_config(&f, "claude-code", source);
        apply(&f, "claude-code");
        unapply(&f, "claude-code");
        let doc: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            doc["hooks"],
            serde_json::from_str::<Value>(source).unwrap()["hooks"]
        );
    }

    #[test]
    fn tune_preserves_user_empty_hook_object() {
        let f = fixture();
        let path = write_config(&f, "claude-code", r#"{"hooks":{}}"#);
        apply(&f, "claude-code");
        unapply(&f, "claude-code");
        let doc: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(doc["hooks"], json!({}));
    }

    /// 2026-10-15 发版 review round-2 R2-3:unapply 只收**本次摘空的**
    /// 结构 —— 用户自有的空事件数组 / 空 hooks 对象不是 kaya 痕迹,
    /// 不得顺走。
    #[test]
    fn unapply_keeps_user_owned_empty_structures() {
        let f = fixture();
        let path = write_config(&f, "claude-code", r#"{"hooks":{"Stop":[]}}"#);
        unapply(&f, "claude-code");
        let doc: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(doc["hooks"]["Stop"], json!([]));
        let path = write_config(&f, "kimi-code", "hooks = []\n");
        unapply(&f, "kimi-code");
        assert!(read_toml_table(&path).unwrap().get("hooks").is_some());
    }

    #[test]
    fn fill_missing_respects_user_value() {
        // claude:autoCompactEnabled 已是 false → apply 后仍 false 且报
        // Applied(user_value);unapply 不动。
        let f = fixture();
        let path = write_config(&f, "claude-code", r#"{"autoCompactEnabled":false}"#);
        let status = apply(&f, "claude-code");
        let it = item_of(&status, "autocompact");
        assert_eq!(it.status, Applied);
        assert_eq!(it.detail.as_deref(), Some("user_value"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["autoCompactEnabled"], false, "用户值不得被覆盖");
        unapply(&f, "claude-code");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["autoCompactEnabled"], false,
            "unapply 不动 fill-missing 键"
        );
    }

    #[test]
    fn tune_preserves_existing_kimi_compaction_settings_byte_for_byte() {
        for reserve in [50_000, 80_000] {
            let f = fixture();
            let original = format!("# Existing config\n[loop_control]\nreserved_context_size = {reserve}\ncompaction_trigger_ratio = 0.85\n");
            let path = write_config(&f, "kimi-code", &original);
            for status in [
                inspect(&f, "kimi-code"),
                apply(&f, "kimi-code"),
                unapply(&f, "kimi-code"),
            ] {
                assert!(status.items.is_empty());
                assert_eq!(status.overall, "none");
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            assert!(!PathBuf::from(format!("{}.bak", path.display())).exists());
        }
    }

    #[test]
    fn codex_statusline_apply_and_unapply_keep_existing_thresholds() {
        for threshold in [110_000, 64_000] {
            let f = fixture();
            let path = write_config(
                &f,
                "codex",
                &format!("model_auto_compact_token_limit = {threshold}\n"),
            );
            let base = path.with_file_name("config.toml");
            let original_base = "model_auto_compact_token_limit = 95000\n";
            std::fs::write(&base, original_base).unwrap();
            let status = apply(&f, "codex");
            assert_eq!(item_of(&status, "statusline").status, Applied);
            assert_eq!(
                read_toml_table(&path).unwrap()["model_auto_compact_token_limit"].as_integer(),
                Some(threshold)
            );
            let status = unapply(&f, "codex");
            assert_eq!(item_of(&status, "statusline").status, Missing);
            let after = read_toml_table(&path).unwrap();
            assert_eq!(
                after["model_auto_compact_token_limit"].as_integer(),
                Some(threshold)
            );
            assert!(after.get("tui").is_none());
            assert_eq!(std::fs::read_to_string(&base).unwrap(), original_base);
        }
    }

    // —— codex ——

    #[test]
    fn tune_preserves_user_notify_argv() {
        let f = fixture();
        let path = write_config(
            &f,
            "codex",
            "notify = [\"/usr/bin/my-notify\", \"argument\"]\n",
        );
        let before = read_toml_table(&path).unwrap()["notify"].clone();
        apply(&f, "codex");
        unapply(&f, "codex");
        assert_eq!(read_toml_table(&path).unwrap()["notify"], before);
    }

    #[test]
    fn tune_preserves_user_empty_notify() {
        let f = fixture();
        let path = write_config(&f, "codex", "notify = []\n");
        apply(&f, "codex");
        unapply(&f, "codex");
        assert_eq!(
            read_toml_table(&path).unwrap()["notify"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn codex_user_modified_status_line_conflict() {
        let f = fixture();
        let path = write_config(&f, "codex", "[tui]\nstatus_line = [\"model\"]\n");
        let status = apply(&f, "codex");
        let it = item_of(&status, "statusline");
        assert_eq!(it.status, Conflict);
        assert_eq!(it.detail.as_deref(), Some("user_modified"));
        let t: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            t["tui"]["status_line"].as_array().unwrap()[0].as_str(),
            Some("model"),
            "用户改过的数组不覆盖"
        );
    }

    // —— opencode ——

    #[test]
    fn opencode_plugin_conflict_and_unapply() {
        let f = fixture();
        let path = config_path_for("opencode", &f.config_base)
            .unwrap()
            .parent()
            .unwrap()
            .join("plugins/kaya-status.js");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, OPENCODE_PLUGIN).unwrap();
        apply(&f, "opencode");
        unapply(&f, "opencode");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), OPENCODE_PLUGIN);
    }

    #[test]
    fn opencode_compaction_fill_missing_into_existing_object() {
        let f = fixture();
        let path = write_config(
            &f,
            "opencode",
            r#"{"compaction":{"prune":true,"reserved":64000}}"#,
        );
        let status = apply(&f, "opencode");
        assert_eq!(item_of(&status, "compaction").status, Applied);
        let v = Value::Object(read_json_object(&path).unwrap());
        assert_eq!(
            v["compaction"],
            json!({"auto": true, "prune": true, "reserved": 64000})
        );
        unapply(&f, "opencode");
        assert_eq!(Value::Object(read_json_object(&path).unwrap()), v);
    }

    // —— Windows 分支 ——

    #[test]
    fn windows_skips_script_items_but_writes_plain_config() {
        for agent in ["claude-code", "codex", "kimi-code", "opencode"] {
            let f = fixture();
            let status = tune_with(agent, &f.config_base, &f.kaya_home, Op::Apply, true).unwrap();
            assert!(status
                .items
                .iter()
                .all(|item| !matches!(item.key.as_str(), "hooks" | "notify" | "plugin")));
            assert!(!f.kaya_home.join("agent-tune").exists());
        }
    }

    // —— 脚本安装细节 ——

    #[test]
    #[cfg(unix)]
    fn installed_scripts_are_0700_and_skip_rewrite_when_identical() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        apply(&f, "claude-code");
        let script = f.kaya_home.join("agent-tune/claude-statusline.sh");
        let mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "脚本应 0o700, got {mode:o}");
        let dir_mode = std::fs::metadata(script.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "agent-tune 目录应 0o700, got {dir_mode:o}");

        // 内容全同跳过重写:mtime 不变(精度内)
        let mtime1 = std::fs::metadata(&script).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        apply(&f, "claude-code");
        let mtime2 = std::fs::metadata(&script).unwrap().modified().unwrap();
        assert_eq!(mtime1, mtime2, "内容全同不得重写脚本");
    }

    // —— 脚本模板契约(review round-1 F4,2026-10-15)——

    #[test]
    fn embedded_sh_scripts_pin_kaya_home_and_ignore_env() {
        // 四个 sh 脚本一律固定 $HOME/.kaya(与 Rust watcher 的解析单点
        // 一致),不读 KAYA_HOME 环境变量 —— 用户 shell 恰好导出同名变量
        // 会把状态写偏,watcher 静默失效。
        // (2026-10-21:kimi-statusline.sh 随「kimi statusline 交还官方」
        // 移除,不再内嵌/安装。)
        for (name, body) in [
            ("claude-statusline.sh", CLAUDE_STATUSLINE_SH),
            ("claude-hook.sh", CLAUDE_HOOK_SH),
            ("kimi-hook.sh", KIMI_HOOK_SH),
            ("codex-notify.sh", CODEX_NOTIFY_SH),
        ] {
            assert!(
                body.contains("KAYA_HOME=\"$HOME/.kaya\""),
                "{name} 必须固定 $HOME/.kaya"
            );
            assert!(
                !body.contains("${KAYA_HOME"),
                "{name} 不得读 KAYA_HOME 环境变量"
            );
        }
        // opencode JS 插件同口径(round-2 补齐):固定 $HOME/.kaya 不读
        // KAYA_HOME;缺 session 固定 "unknown",不按 pid 回落。
        assert!(
            OPENCODE_PLUGIN.contains("os.homedir()"),
            "opencode 插件必须经 os.homedir() 取 $HOME"
        );
        assert!(
            !OPENCODE_PLUGIN.contains("process.env.KAYA_HOME"),
            "opencode 插件不得读 KAYA_HOME 环境变量"
        );
        assert!(OPENCODE_PLUGIN.contains("?? \"unknown\""));
        assert!(
            !OPENCODE_PLUGIN.contains("process.pid"),
            "opencode 插件不得按 pid 回落 session"
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_statusline_renders_project_and_context_metadata() {
        let f = fixture();
        let script_dir = f.kaya_home.join("agent-tune");
        std::fs::create_dir_all(&script_dir).unwrap();
        let script = script_dir.join(STATE_PY_NAME);
        std::fs::write(&script, STATE_PY).unwrap();
        let project = f.config_base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .env("HOME", &f.kaya_home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(&project)
            .status()
            .unwrap();
        assert!(init.success());
        let branch = std::process::Command::new("git")
            .args(["symbolic-ref", "HEAD", "refs/heads/main"])
            .env("HOME", &f.kaya_home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(&project)
            .status()
            .unwrap();
        assert!(branch.success());

        let payload = json!({
            "session_id": "statusline-test",
            "model": {"display_name": "Deepseek官方 (deepseek-flash)"},
            "effort": {"level": "high"},
            "cwd": project,
            "context_window": {
                "used_tokens": 0,
                "context_window_size": 1_048_576
            }
        });
        let output = std::process::Command::new("python3")
            .env("HOME", &f.kaya_home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-I")
            .arg(&script)
            .args(["claude-code", "statusline", "statusline"])
            .env("KAYA_TUNE_JSON", payload.to_string())
            .env("KAYA_TUNE_HOME", &f.kaya_home)
            .output()
            .unwrap();
        assert!(output.status.success());
        let line = String::from_utf8(output.stdout).unwrap();
        assert!(
            line.contains("🤖 Deepseek官方 (deepseek-flash)"),
            "{line:?}"
        );
        assert!(line.contains("effort high"), "{line:?}");
        assert!(line.contains("ctx 0% (0/1M)"), "{line:?}");
        assert!(
            line.contains(&format!("cwd {}", project.display())),
            "{line:?}"
        );
        assert!(!line.contains("worktree project"), "{line:?}");
        assert!(line.contains("branch main"), "{line:?}");
        assert_eq!(line.lines().count(), 1, "{line:?}");

        let idle = std::process::Command::new("python3")
            .env("HOME", &f.kaya_home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-I")
            .arg(&script)
            .args(["claude-code", "statusline", "statusline"])
            .env(
                "KAYA_TUNE_JSON",
                json!({"model": {"display_name": "K3.1 Pro"}}).to_string(),
            )
            .env("KAYA_TUNE_HOME", &f.kaya_home)
            .env("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "1048576")
            .output()
            .unwrap();
        assert!(idle.status.success());
        let idle_line = String::from_utf8(idle.stdout).unwrap();
        assert!(
            idle_line.contains("ctx — (?/1M)"),
            "没有用量证据时显示未知上下文: {idle_line:?}"
        );

        let active = std::process::Command::new("python3")
            .env("HOME", &f.kaya_home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-I")
            .arg(&script)
            .args(["claude-code", "statusline", "statusline"])
            .env(
                "KAYA_TUNE_JSON",
                json!({
                    "model": {"display_name": "K3.1 Pro"},
                    "context_window": {
                        "context_window_size": 1_048_576,
                        "used_percentage": 25,
                        "used_tokens": 999_999,
                        "current_usage": {
                            "input_tokens": 1000,
                            "cache_creation_input_tokens": 2000,
                            "cache_read_input_tokens": 3001,
                            "output_tokens": 999
                        }
                    }
                })
                .to_string(),
            )
            .env("KAYA_TUNE_HOME", &f.kaya_home)
            .output()
            .unwrap();
        assert!(active.status.success());
        let active_line = String::from_utf8(active.stdout).unwrap();
        assert!(
            active_line.contains("ctx 25% (6001/1M)"),
            "已用 token 必须优先按 current_usage 精确求和且不缩写: {active_line:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn statusline_python_behavior_matrix() {
        let f = fixture();
        std::fs::create_dir_all(&f.kaya_home).unwrap();
        let script = f.kaya_home.join(STATE_PY_NAME);
        let tests = f.kaya_home.join("test_kaya_tune_state.py");
        std::fs::write(&script, STATE_PY).unwrap();
        std::fs::write(&tests, include_str!("tune_scripts/test_kaya_tune_state.py")).unwrap();
        let output = std::process::Command::new("python3")
            .env("HOME", &f.kaya_home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-I")
            .arg(&tests)
            .arg(&script)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &f.kaya_home)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_plain_hook_preserves_existing_context_percentage() {
        let f = fixture();
        let script_dir = f.kaya_home.join("agent-tune");
        std::fs::create_dir_all(&script_dir).unwrap();
        let script = script_dir.join(STATE_PY_NAME);
        std::fs::write(&script, STATE_PY).unwrap();
        for (event, payload) in [
            (
                "statusline",
                json!({
                    "session_id": "preserve-context",
                    "context_window": {"used_percentage": 42}
                }),
            ),
            (
                "notification",
                json!({
                    "session_id": "preserve-context",
                    "context_window": {"context_window_size": 1_048_576}
                }),
            ),
        ] {
            let output = std::process::Command::new("python3")
                .env("HOME", &f.kaya_home)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .arg("-I")
                .arg(&script)
                .args(["claude-code", event, "statusline"])
                .env("KAYA_TUNE_JSON", payload.to_string())
                .env("KAYA_TUNE_HOME", &f.kaya_home)
                .output()
                .unwrap();
            assert!(output.status.success());
            if event == "notification" {
                let line = String::from_utf8(output.stdout).unwrap();
                assert!(
                    line.contains("ctx 42% (?/1M)"),
                    "普通 hook 缺少百分比时状态行也要继承同会话旧值: {line:?}"
                );
            }
        }
        let state: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                f.kaya_home
                    .join("agent-state/claude-code-preserve-context.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(state["context_pct"], 42);
    }

    // —— kimi statusline 交还官方:存量迁移(2026-10-21)——

    fn write_tui(f: &Fixture, content: &str) -> PathBuf {
        let path = kimi_tui_path(&f.config_base).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    /// 旧版 apply 写入的 command 形态(带引号的脚本绝对路径)。
    /// 拼进 tui.toml 夹具时必须用 TOML **字面字符串**(`command = '{cmd}'`):
    /// 基本字符串(`"..."`)里 Windows 绝对路径的 `\U` / `\a` 等是非法
    /// 转义,CI windows leg 直接 parse panic(2026-10-21 review 阻塞修复)。
    fn legacy_kimi_command(f: &Fixture) -> String {
        format!(
            "\\\"{}\\\"",
            f.kaya_home.join("agent-tune/kimi-statusline.sh").display()
        )
    }

    #[test]
    fn legacy_command_windows_path_shape_parses_under_literal_string() {
        // Windows CI 红对应的形态回归:含 `\U` / `\a` 反斜杠序列的绝对
        // 路径在字面字符串下不经转义处理,可解析且被 kaya 标记命中
        // (`is_kaya_command` 认正/反斜杠两形态)。
        let win_path = "C:\\Users\\ci-runner\\.kaya\\agent-tune\\kimi-statusline.sh";
        let text = format!("[status_line]\ncommand = '\"{win_path}\"'\n");
        let tui: toml::Table = toml::from_str(&text).unwrap();
        let cmd = tui["status_line"]["command"].as_str().unwrap();
        assert!(is_kaya_command(cmd, "kimi-statusline.sh"));
    }

    #[test]
    fn migrate_removes_legacy_kaya_command_and_collapses_empty_table() {
        let f = fixture();
        let cmd = legacy_kimi_command(&f);
        assert!(
            is_kaya_command(&cmd, "kimi-statusline.sh"),
            "fixture 必须是 kaya 标记: {cmd}"
        );
        let path = write_tui(
            &f,
            &format!("theme = \"dark\"\n\n[status_line]\ncommand = '{cmd}'\n"),
        );
        let migrated = migrate_kimi_statusline(&f.config_base).unwrap();
        assert!(migrated, "有 kaya command 应报已迁移");
        let tui: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            tui.get("status_line").is_none(),
            "摘空后 [status_line] 整表收掉: {tui:?}"
        );
        assert_eq!(tui["theme"].as_str(), Some("dark"), "其它键保留");
        assert!(
            PathBuf::from(format!("{}.bak", path.display())).exists(),
            "迁移写入走 write_with_backup"
        );
    }

    #[test]
    fn migrate_keeps_user_defined_command_untouched() {
        let f = fixture();
        let path = write_tui(&f, "[status_line]\ncommand = \"my-own-statusline\"\n");
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(!migrate_kimi_statusline(&f.config_base).unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "用户自定义 command 一律不碰"
        );
        assert!(
            !PathBuf::from(format!("{}.bak", path.display())).exists(),
            "未迁移不得产 .bak"
        );
    }

    #[test]
    fn migrate_keeps_items_and_other_status_line_keys() {
        let f = fixture();
        let cmd = legacy_kimi_command(&f);
        let path = write_tui(
            &f,
            &format!("[status_line]\ncommand = '{cmd}'\nitems = [\"model\", \"cwd\"]\n"),
        );
        assert!(migrate_kimi_statusline(&f.config_base).unwrap());
        let tui: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let sl = tui["status_line"].as_table().unwrap();
        assert!(sl.get("command").is_none(), "kaya command 摘除: {sl:?}");
        assert_eq!(
            sl["items"].as_array().unwrap().len(),
            2,
            "items 等其它键保留"
        );
    }

    #[test]
    fn migrate_leaves_unexpected_shape_alone() {
        let f = fixture();
        let path = write_tui(&f, "status_line = \"oops\"\n");
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(!migrate_kimi_statusline(&f.config_base).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn migrate_is_idempotent_and_missing_file_creates_nothing() {
        // tui.toml 不存在:不新建文件
        let f = fixture();
        let path = kimi_tui_path(&f.config_base).unwrap();
        assert!(!migrate_kimi_statusline(&f.config_base).unwrap());
        assert!(!path.exists(), "配置不存在时不得新建文件");

        // 二次运行:无可迁移、零差异
        let f = fixture();
        let cmd = legacy_kimi_command(&f);
        let path = write_tui(&f, &format!("[status_line]\ncommand = '{cmd}'\n"));
        assert!(migrate_kimi_statusline(&f.config_base).unwrap());
        let after_first = std::fs::read_to_string(&path).unwrap();
        assert!(
            !migrate_kimi_statusline(&f.config_base).unwrap(),
            "二次运行应无可迁移"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            after_first,
            "二次运行零差异"
        );
    }

    #[test]
    fn inspect_and_apply_do_not_migrate_legacy_statusline() {
        // 「只读路径不得有写副作用」:tune_inspect 不得摘除旧 kaya command
        // (迁移只走 boot);apply 也不再管 statusline(既不重写也不摘除)。
        let f = fixture();
        let cmd = legacy_kimi_command(&f);
        let path = write_tui(&f, &format!("[status_line]\ncommand = '{cmd}'\n"));
        let before = std::fs::read_to_string(&path).unwrap();
        inspect(&f, "kimi-code");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "inspect 不得有写副作用"
        );
        apply(&f, "kimi-code");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "apply 不再触碰 status_line"
        );
        // unapply 同样不再触碰(清理由 boot 迁移负责)
        unapply(&f, "kimi-code");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "unapply 不再触碰 status_line"
        );
    }

    // —— overall 汇总规则 ——

    #[test]
    fn overall_rules() {
        let f = fixture();
        // fresh inspect:全 missing → none
        let status = inspect(&f, "claude-code");
        assert_eq!(status.overall, "none");
        // 部分 applied(preset statusLine 为 kaya 的,其余缺)→ partial
        let f = fixture();
        let script_dir = f.kaya_home.join("agent-tune");
        write_config(
            &f,
            "claude-code",
            &json!({"statusLine":{"type":"command","command":format!("\"{}\"",script_dir.join("claude-statusline.sh").display())}}).to_string(),
        );
        let status = inspect(&f, "claude-code");
        assert_eq!(status.overall, "partial", "{status:?}");
    }

    #[test]
    fn unknown_agent_rejected() {
        let f = fixture();
        let err = tune_with(
            "unknown-agent",
            &f.config_base,
            &f.kaya_home,
            Op::Inspect,
            false,
        )
        .unwrap_err();
        assert!(err.contains("不支持"), "{err}");
        assert!(!tune_supported("unknown-agent"));
        assert!(tune_supported("claude-code"));
        assert!(tune_supported("kimi-code"));
        assert!(tune_supported("opencode"));
        assert!(tune_supported("codex"));
    }

    #[test]
    fn wire_format_is_snake_case() {
        // Tauri wire 契约:状态枚举 snake_case
        let s = serde_json::to_string(&TuneItemStatus::Applied).unwrap();
        assert_eq!(s, "\"applied\"");
        let s = serde_json::to_string(&TuneItemStatus::Unsupported).unwrap();
        assert_eq!(s, "\"unsupported\"");
        let status = TuneStatus {
            agent_id: "codex".into(),
            overall: "none".into(),
            items: vec![item("notify", Missing, None)],
        };
        let v = serde_json::to_value(&status).unwrap();
        assert!(v.get("agent_id").is_some());
        assert!(v["items"][0].get("detail").is_some());
    }
}
