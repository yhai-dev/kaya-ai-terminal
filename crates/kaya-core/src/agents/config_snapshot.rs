//! 编程 agent 配置接管前的快照(spec §4 / §8.2):接管时记录 kaya 会触碰的
//! 键(keys)与整节(sections, v2 新增)的原值,撤除 / 崩溃对账时按
//! 「只补缺失、当前优先」合并写回。快照含用户真实 key —— 防护依赖
//! 0o700/0o600 域,日志零内容(§7);`agent-config-snapshots/**` 必须排除出
//! 所有诊断导出(§8.2,debug_tauri 有显式排除闸 + 测试锁死)。
//!
//! v1 → v2(§8.6):v1 快照只有 keys、没有整节原值。只读兼容 —— serde
//! 缺省让无 `sections` / `generation` 的 v1 JSON 照常反序列化,Revoke 永远
//! 可用 v1 快照完成(`snapshot_v1_no_sections:<agent>` 留痕,不阻塞);首次
//! sync 时升级到 v2:非 kaya 整节抓进 sections、keys 保留、原文件留
//! `<agent>.json.v1.bak`。
//!
//! 并发与崩溃(§8.3 / §8.4):每 agent 一把文件锁(`<agent>.lock`,
//! create_new + PID/unix 秒,10 分钟陈旧抢占);快照已存在绝不覆盖;
//! boot 对账枚举快照目录(不写死 agent 列表,ledger R9),对「网关未在
//! 接管」的孤儿快照按同一恢复函数幂等恢复,校验失败保留快照下轮重试。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::config::ConfigFormat;

pub const SNAPSHOT_DIR: &str = "agent-config-snapshots";

/// 当前快照格式版本(v2:keys + sections + generation)。
pub const SNAPSHOT_VERSION_V2: u32 = 2;

/// 锁陈旧阈值(秒):超过即视为残留锁,可抢占(spec §8.3)。
const LOCK_STALE_SECS: u64 = 10 * 60;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigSnapshot {
    pub version: u32,
    pub agent_id: String,
    pub taken_at_unix: u64,
    pub config_path: PathBuf,
    /// true = 存量用户占位:原受管键未知,恢复时摘除;v2 后捕获的 sections 仍按条目合并恢复。
    #[serde(default)]
    pub snapshot_missing: bool,
    /// 单调递增;v1 文件缺省 0。首次捕获 = 1,v1→v2 升级再 +1
    /// (§8.3:已存在的快照绝不覆盖,generation 只在捕获 / 升级时递增)。
    #[serde(default)]
    pub generation: u64,
    /// 点分键路径 → 接管前值;None = 接管前不存在(恢复时删除)。
    #[serde(default)]
    pub keys: BTreeMap<String, Option<serde_json::Value>>,
    /// 整表 / 整节(点分路径)→ 接管前原值(v2 新增;None = 接管前不存在)。
    /// 条目级合并恢复:只补缺失条目,当前已存在的条目一律保留(§8.5)。
    #[serde(default)]
    pub sections: BTreeMap<String, Option<serde_json::Value>>,
    /// 最近一次由 kaya 明确写入并读回通过的端点;仅作所有权证据,
    /// 不参与原配置恢复。缺失时不得猜测任意回环地址属于 kaya。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_applied_base_url: Option<String>,
    /// 最近一次由 kaya 明确写入并读回通过的受管标量键值(路径 → 值)。
    /// 仅作所有权证据:下一轮 sync 只在盘上值与这里逐字相同时才允许覆写,
    /// 不按值的形状猜测。缺失 = 旧快照没有证据,继续 fail-closed。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub last_applied_values: BTreeMap<String, String>,
    /// 接管后才被 kaya 接管的键(路径 → 覆写前盘上的值)。`keys` 记的是
    /// **接管前**状态:接管前缺席的键在被认领覆写后,恢复时按 `keys` 会
    /// 删除;把被覆写的值记在这里,恢复改为写回它 —— 旧版 kaya 写入值 /
    /// 用户接管后手调值都不会在 Revoke 时丢失。缺失 = 没发生过认领覆写。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub displaced_values: BTreeMap<String, serde_json::Value>,
    /// 预留底后计划写入的值；不是所有权证据。写后证据落盘失败时，Revoke
    /// 仅在当前值逐字匹配它时才可安全恢复 displaced 原值。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_values: BTreeMap<String, String>,
}

/// 捕获结果(调用方据此刻 app_log sentinel)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureOutcome {
    /// 新快照已拍;载荷 = 事件名(`agent_config_snapshot_taken` /
    /// `snapshot_missing`)。
    Taken(&'static str),
    /// 快照已存在(v2,或 v1 已升级过)→ 复用,绝不覆盖(§8.3)。
    Reused,
    /// v1 → v2 升级完成:非 kaya 整节已抓进 sections,`.v1.bak` 已留底。
    Upgraded,
    /// v1 升级抓取失败(读 / 解析 / 写盘错误):快照保持 v1,调用方**不得**
    /// 删除非 kaya 条目,只按旧行为写 kaya 命名空间(§8.6 防卡死)。
    V1NoSections,
}

/// 恢复结果(§8.4 / §8.5)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreOutcome {
    /// 本次是否执行了恢复写盘(无快照 = false,调用方按纯摘除语义继续)。
    pub restored: bool,
    /// 读回校验:托管面(managed keys + 快照 sections)已无 kaya 痕迹。
    /// false = 校验不通过,调用方须留痕并保留快照。
    pub kaya_removed: bool,
    /// 留痕 sentinel(零内容,与 Revoke 通道同形状,调用方记 app_log)。
    pub warnings: Vec<String>,
}

/// 单个 agent 的崩溃对账报告([`restore_orphaned_snapshots`] 的元素)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanRestoreReport {
    pub agent_id: String,
    /// 该 agent 的全部 sentinel(含本函数附加的 verify_failed / 恢复失败)。
    pub warnings: Vec<String>,
}

/// per-agent 文件锁守卫(RAII):Drop 删除锁文件(§8.3,释放失败不阻断)。
pub struct SnapshotGuard {
    path: PathBuf,
}

impl std::fmt::Debug for SnapshotGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapshotGuard")
            .field("path", &self.path)
            .finish()
    }
}

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 各 agent 的快照键清单(只含 kaya 会触碰的键)。
///
/// 刻意不含 `env.ANTHROPIC_CUSTOM_MODEL_OPTION`:kaya 从不写它,快照它
/// 会在恢复时覆盖用户接管期间自己的改动(控制器裁决 2026-10-15)。
pub fn managed_key_paths(agent_id: &str) -> &'static [&'static str] {
    match agent_id {
        "claude-code" => &[
            "env.ANTHROPIC_BASE_URL",
            "env.ANTHROPIC_AUTH_TOKEN",
            "env.ANTHROPIC_API_KEY",
            "env.ANTHROPIC_MODEL",
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL",
            "env.ANTHROPIC_DEFAULT_SONNET_MODEL",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
            "env.ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
            "env.ANTHROPIC_SMALL_FAST_MODEL",
            "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
            "env.ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
            "env.CLAUDE_CODE_EFFORT_LEVEL",
            "effortLevel",
            "modelPicker.replaceBuiltInOptions",
            "modelPicker.options",
            "model",
        ],
        "kimi-code" => &["default_model"],
        "opencode" => &["model"],
        // codex 全局接管的 base `~/.codex/config.toml` 托管面(2026-10-19
        // 全量目录 Task 13,spec §8.2):接管覆写顶层三键 + 整
        // `model_providers` 表(sections 见下),恢复时逐键写回用户原值。
        "codex-base" => &["model_provider", "model", "model_catalog_json"],
        _ => &[],
    }
}

/// 接管会**覆写**的受管键(2026-10-20 最终评审 I-1 的受管键面闸用)——
/// 这些键的盘上原值必须能从快照写回,否则覆写 = 不可恢复的数据损失。
///
/// 与 [`managed_key_paths`] 的差别:后者是**快照要抓**的键(含「删键型」
/// 的 `env.ANTHROPIC_API_KEY` —— 它要被删而不是被覆写,由删键闸单独判);
/// 本清单只含**被覆写**的键。
pub fn overwritten_managed_key_paths(agent_id: &str) -> Vec<&'static str> {
    match agent_id {
        // 端点 + 模型指针(接管会把它们换成网关形态)。**不含**:
        // - `env.ANTHROPIC_API_KEY`:「删键」不是「覆写键」,由删键闸
        //   (值级)单独判;
        // - `modelPicker.*` / tier 路由键:这些是 **kaya 自有面**(网关形态
        //   的展示与路由元数据),重写它们不丢用户值 —— 第二维自愈
        //   (库里加模型 / 用户改坏 picker)正依赖「能重写 picker」;
        // - `env.ANTHROPIC_AUTH_TOKEN`:占位 token,同样是 kaya 自有;
        // - 顶层 `model`:那是 **claude-code 自己**在 /model picker 里写的
        //   (用户在 picker 里按 Enter 就落它),**kaya 的 apply 从不写它**
        //   —— 撤除时也只摘「值是 `kaya/` 别名」的(用户自选的顶层 model
        //   原样保留,见 claude un-apply)。它**不是**「被覆写的键」:
        //   把它算进来,用户自选的顶层 model(拍摄之后新增)会让闸判
        //   「快照无此原值」→ **整个接管误降级**,而 kaya 压根没打算改它。
        // 思考 capability / effort 不在上述例外:用户可能自配。旧 v2 快照
        // 缺这些键时,当前盘上有值即判不可恢复并拒绝覆写;快照复用绝不
        // 从已托管磁盘补拍,以免把 kaya 写的值猜成用户原值。
        "claude-code" => vec![
            "env.ANTHROPIC_BASE_URL",
            "env.ANTHROPIC_MODEL",
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
            "env.ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
            "env.CLAUDE_CODE_EFFORT_LEVEL",
            "effortLevel",
        ],
        "kimi-code" => vec!["default_model"],
        "opencode" => vec!["model"],
        "codex-base" => vec!["model_provider", "model", "model_catalog_json"],
        _ => Vec::new(),
    }
}

/// 各 agent 的快照整节清单(v2 `sections`,spec §8.2)。
///
/// 捕获时 kaya 命名空间条目(键以 `kaya` 开头)会被剥离 —— 快照只存用户
/// 原值,kaya 条目由 unapply 负责摘除,恢复不必也不得越权复活它们。
/// codex / codex-base 取整个 `model_providers` 表(Task 13 的全局接管
/// 消费;spec 字面写的 `model_providers.kaya` 是 kaya 自有节,不属于
/// 用户原值,故扩为整表剥 kaya 后快照)。
pub fn managed_sections(agent_id: &str) -> &'static [&'static str] {
    match agent_id {
        "kimi-code" => &["providers", "models"],
        "opencode" => &["provider", "enabled_providers"],
        "codex" | "codex-base" => &["model_providers"],
        _ => &[],
    }
}

pub fn snapshot_path(root: &Path, agent_id: &str) -> PathBuf {
    root.join(SNAPSHOT_DIR).join(format!("{agent_id}.json"))
}

/// per-agent 锁文件路径(spec §8.3)。
pub fn lock_path(root: &Path, agent_id: &str) -> PathBuf {
    root.join(SNAPSHOT_DIR).join(format!("{agent_id}.lock"))
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 取得 per-agent 文件锁(spec §8.3):
/// - `create_new(true)` 原子创建,内容 = `PID unix秒`;
/// - 已存在:时间戳超过 [`LOCK_STALE_SECS`] 视为残留锁,删除后重试一次,
///   仍占线返回 `snapshot_lock_busy:<agent>`;
/// - 时间戳读不出(创建后写内容前崩溃的孤儿锁)按陈旧处理 —— 比起误抢
///   活锁,漏抢一把微秒级窗口的锁更可控(快照「已存在绝不覆盖」+ 代际
///   闸保证后写者不会污染先写者)。
pub fn acquire_agent_lock(root: &Path, agent_id: &str) -> Result<SnapshotGuard, String> {
    crate::data_root::create_dir_all_0700(&root.join(SNAPSHOT_DIR))?;
    let path = lock_path(root, agent_id);
    try_lock(&path, agent_id)?;
    Ok(SnapshotGuard { path })
}

fn try_lock(path: &Path, agent_id: &str) -> Result<(), String> {
    use std::io::Write;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut f) => {
            let _ = f.write_all(format!("{} {}\n", std::process::id(), now_unix()).as_bytes());
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let stale = std::fs::read_to_string(path)
                .ok()
                .and_then(|body| {
                    body.split_whitespace()
                        .nth(1)
                        .and_then(|ts| ts.parse::<u64>().ok())
                })
                .map(|ts| now_unix().saturating_sub(ts) > LOCK_STALE_SECS)
                .unwrap_or(true); // 读不出 = 孤儿锁,按陈旧抢占
            if !stale {
                return Err(format!("snapshot_lock_busy:{agent_id}"));
            }
            let _ = std::fs::remove_file(path);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(mut f) => {
                    let _ =
                        f.write_all(format!("{} {}\n", std::process::id(), now_unix()).as_bytes());
                    Ok(())
                }
                Err(_) => Err(format!("snapshot_lock_busy:{agent_id}")),
            }
        }
        Err(e) => Err(format!("snapshot_lock_open:{agent_id}: {e}")),
    }
}

pub fn write_snapshot(root: &Path, snap: &ConfigSnapshot) -> Result<(), String> {
    let dir = root.join(SNAPSHOT_DIR);
    crate::data_root::create_dir_all_0700(&dir)?;
    let path = snapshot_path(root, &snap.agent_id);
    // 原子写 0o600:复用 write_with_backup 同款 tmp+rename 但不产 .bak ——
    // 恢复写盘不得覆盖「最后一次非 kaya 形态」的 .bak 残值(spec §4.6),
    // 走 config.rs::write_atomic。
    let body = serde_json::to_string_pretty(snap).map_err(|e| e.to_string())?;
    super::config::write_atomic(&path, &body)
}

pub fn load_snapshot(root: &Path, agent_id: &str) -> Option<ConfigSnapshot> {
    let body = std::fs::read_to_string(snapshot_path(root, agent_id)).ok()?;
    serde_json::from_str(&body).ok()
}

pub fn delete_snapshot(root: &Path, agent_id: &str) {
    let _ = std::fs::remove_file(snapshot_path(root, agent_id));
}

/// 删 v1 留底(`<agent>.json.v1.bak`)—— 2026-10-20 最终评审 triage 7:
/// v1 留底的唯一价值是「升级那一刻的用户原值」;v2 快照成功恢复并被删除
/// 后,用户原值已写回配置,留底就只剩一份多余的**明文密钥副本**(虽在
/// 0o600 域内,仍是不必要的暴露面 + 无限期留盘)。恢复失败时**不删** ——
/// 那时它可能是用户原值的最后一份。
fn delete_v1_backup(root: &Path, agent_id: &str) {
    let _ = std::fs::remove_file(snapshot_path(root, agent_id).with_extension("json.v1.bak"));
}

/// 配置文件格式:agent 显式映射优先;未知 agent(如 codex-base)按扩展名
/// 嗅探(.toml → TOML,其余按 JSON —— kaya 写的 agent 配置全是这两类)。
fn format_for_agent(agent_id: &str, config_path: &Path) -> ConfigFormat {
    match super::config::config_format_for(agent_id) {
        Some(f) => f,
        None => match config_path.extension().and_then(|e| e.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("toml") => ConfigFormat::Toml,
            _ => ConfigFormat::Json,
        },
    }
}

/// 从配置文件提取快照键的当前值。JSON(claude/opencode)与 TOML(kimi /
/// codex-base)按 `format_for_agent` 分流(未知 agent 按扩展名嗅探,
/// codex-base 的 base `config.toml` 走 TOML 分支);文件不存在 = 全部 None。
pub fn extract_keys(
    agent_id: &str,
    config_path: &Path,
) -> Result<BTreeMap<String, Option<serde_json::Value>>, String> {
    let paths = managed_key_paths(agent_id);
    let mut out = BTreeMap::new();
    match format_for_agent(agent_id, config_path) {
        ConfigFormat::Toml => {
            // TOML:只取标量键。2026-10-15 发版 review round-2 R2-1:读/
            // 解析错误必须上抛 —— 折叠成全 None 会写成「毒快照」,恢复时把
            // 用户自有键当「接管前不存在」无条件删掉;上抛后 capture 失败走
            // `snapshot_capture_failed` 告警路径,不落毒快照(NotFound 在
            // read_* 里已归一为空表,不受影响)。
            let table = super::config::read_toml_table(config_path)?;
            for p in paths {
                out.insert(
                    (*p).into(),
                    toml_get(&table, p)
                        .and_then(|v| v.as_str())
                        .map(|s| serde_json::json!(s)),
                );
            }
        }
        ConfigFormat::Json => {
            let obj = super::config::read_json_object(config_path)?;
            for p in paths {
                out.insert((*p).into(), json_get_dotted(&obj, p));
            }
        }
    }
    Ok(out)
}

/// 从配置文件提取 v2 `sections` 整节原值。kaya 命名空间条目(键以
/// `kaya` 开头)剥离 —— 快照只存用户原值(§8.5 的合并边界以用户条目
/// 为准);整节剥空后仍记 Some({}) —— 「该节当时存在但全是 kaya 条目」
/// 与「该节不存在」对恢复而言都无需补回,但前者如实记录。
pub fn extract_sections(
    agent_id: &str,
    config_path: &Path,
) -> Result<BTreeMap<String, Option<serde_json::Value>>, String> {
    let paths = managed_sections(agent_id);
    let mut out = BTreeMap::new();
    if paths.is_empty() {
        return Ok(out);
    }
    match format_for_agent(agent_id, config_path) {
        ConfigFormat::Toml => {
            let table = super::config::read_toml_table(config_path)?;
            for p in paths {
                let v = toml_get(&table, p).map(toml_to_json_value);
                out.insert((*p).into(), v.map(strip_kaya_namespace_entries));
            }
        }
        ConfigFormat::Json => {
            let obj = super::config::read_json_object(config_path)?;
            for p in paths {
                let v = json_get_dotted(&obj, p);
                out.insert((*p).into(), v.map(strip_kaya_namespace_entries));
            }
        }
    }
    Ok(out)
}

/// kaya 命名空间判定:键以 `kaya` 开头(kaya / kaya-switch / kaya/… /
/// kayagw_ 占位 token 同族)。
fn is_kaya_key(k: &str) -> bool {
    k == "kaya" || k.starts_with("kaya-") || k.starts_with("kaya/") || k.starts_with("kayagw_")
}

/// 剥掉对象值里的 kaya 命名空间顶层条目(kimi providers / models 的
/// 表键、opencode provider / model_providers 的表键都是条目名)。
fn strip_kaya_namespace_entries(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .filter(|(k, _)| !is_kaya_key(k))
                .collect::<serde_json::Map<_, _>>(),
        ),
        other => other,
    }
}

fn toml_to_json_value(v: &toml::Value) -> serde_json::Value {
    serde_json::to_value(v).unwrap_or(serde_json::Value::Null)
}

/// TOML 点分路径读:`model_providers.kaya` → table["model_providers"]["kaya"]。
fn toml_get<'a>(tbl: &'a toml::Table, path: &str) -> Option<&'a toml::Value> {
    let segs: Vec<&str> = path.split('.').collect();
    let mut cur = tbl;
    for (i, seg) in segs.iter().enumerate() {
        let v = cur.get(*seg)?;
        if i == segs.len() - 1 {
            return Some(v);
        }
        cur = v.as_table()?;
    }
    None
}

/// TOML 点分路径写:中间层缺失创建表;中间层非表则整体覆盖为表
/// (与 JSON 侧 json_set_dotted 同语义)。
fn toml_set(tbl: &mut toml::Table, path: &str, value: toml::Value) {
    let segs: Vec<&str> = path.split('.').collect();
    let mut cur = tbl;
    for seg in &segs[..segs.len() - 1] {
        let entry = cur
            .entry((*seg).to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if !entry.is_table() {
            *entry = toml::Value::Table(toml::Table::new());
        }
        cur = entry.as_table_mut().expect("刚确认为 table");
    }
    cur.insert(segs[segs.len() - 1].to_string(), value);
}

/// 捕获快照(spec §8.3 / §8.6,持 per-agent 锁):
/// - 无快照 → 拍 v2(keys + 非 kaya sections);`snapshot_missing=true` 的
///   存量占位同样抓 sections(升级时刻的真实原值);
/// - v1 → 升级 v2(抓 sections、保留 keys、留 `.v1.bak`);抓取失败返回
///   [`CaptureOutcome::V1NoSections`],调用方不得删除非 kaya 条目;
/// - v2 已存在 → [`CaptureOutcome::Reused`],绝不覆盖(后写者复用先写者
///   的接管前原值)。
pub fn capture_if_needed(
    root: &Path,
    agent_id: &str,
    config_path: &Path,
    currently_kaya_managed: bool,
) -> Result<CaptureOutcome, String> {
    let _path_guard = super::config_lock::acquire(config_path)?;
    let _guard = acquire_agent_lock(root, agent_id)?;
    if let Some(existing) = load_snapshot(root, agent_id) {
        if existing.version >= SNAPSHOT_VERSION_V2 {
            return Ok(CaptureOutcome::Reused);
        }
        return upgrade_v1_to_v2(root, agent_id, config_path, existing);
    }
    // 不可解析不等于不存在:原文件可能仍有可人工抢救的用户原配置。
    // 保留损坏/不可读快照,不能用本轮占位或新拍摄覆盖唯一恢复证据。
    match std::fs::symlink_metadata(snapshot_path(root, agent_id)) {
        Ok(_) => return Err(format!("snapshot_corrupt:{agent_id}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(format!("snapshot_unreadable:{agent_id}")),
    }
    let taken_at_unix = now_unix();
    let (snapshot_missing, keys) = if currently_kaya_managed {
        // 存量用户:接管前状态未知,占位即可(恢复退化为纯摘除);
        // sections 仍抓 —— 这是接管时刻的真实非 kaya 原值(§8.6)。
        (true, BTreeMap::new())
    } else {
        (false, extract_keys(agent_id, config_path)?)
    };
    let sections = extract_sections(agent_id, config_path)?;
    let snap = ConfigSnapshot {
        last_applied_base_url: None,
        last_applied_values: BTreeMap::new(),
        displaced_values: BTreeMap::new(),
        pending_values: BTreeMap::new(),
        version: SNAPSHOT_VERSION_V2,
        agent_id: agent_id.into(),
        taken_at_unix,
        config_path: config_path.to_path_buf(),
        snapshot_missing,
        generation: 1,
        keys,
        sections,
    };
    write_snapshot(root, &snap)?;
    Ok(CaptureOutcome::Taken(if snapshot_missing {
        "snapshot_missing"
    } else {
        "agent_config_snapshot_taken"
    }))
}

fn load_snapshot_for_evidence(root: &Path, agent_id: &str) -> Result<ConfigSnapshot, String> {
    load_snapshot(root, agent_id).ok_or_else(|| {
        let missing = std::fs::symlink_metadata(snapshot_path(root, agent_id))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        format!(
            "{}:{agent_id}",
            if missing {
                "snapshot_missing"
            } else {
                "snapshot_corrupt"
            }
        )
    })
}

/// 更新端点所有权证据。调用方须已验证写后值;此处持 per-agent 快照锁。
/// 保留 keys / sections 原值;快照缺失或损坏时拒绝建立替代快照。
pub fn record_applied_base_url(root: &Path, agent_id: &str, base_url: &str) -> Result<(), String> {
    let _guard = acquire_agent_lock(root, agent_id)?;
    let mut snap = load_snapshot_for_evidence(root, agent_id)?;
    if snap.last_applied_base_url.as_deref() == Some(base_url) {
        return Ok(());
    }
    snap.last_applied_base_url = Some(base_url.to_string());
    write_snapshot(root, &snap)
}

/// 更新受管标量键的「上次明确写入并读回通过」证据。整表替换(空表清除旧
/// 证据),调用方须在写后校验通过后传入完整期望集合;缺失 / 损坏快照拒绝
/// 补建,避免用当前配置冒充用户原值。
pub fn record_applied_values(
    root: &Path,
    agent_id: &str,
    values: BTreeMap<String, String>,
) -> Result<(), String> {
    let _guard = acquire_agent_lock(root, agent_id)?;
    let mut snap = load_snapshot_for_evidence(root, agent_id)?;
    if snap.last_applied_values == values {
        return Ok(());
    }
    snap.last_applied_values = values;
    write_snapshot(root, &snap)
}

/// 记录一次「认领覆写」:同时写入新值的所有权证据与被覆写前盘上的值。
/// 两者必须同一次持锁写盘 —— 分开写会出现「证据已记、原值未存」的崩溃窗口,
/// 此时 Revoke 会按 `keys` 的「接管前不存在」把原值删掉。
///
/// `displaced` 已记录时保留首次值(幂等;后续重试不覆盖更早的原值)。
/// 缺失 / 损坏快照拒绝补建,与 [`record_applied_values`] 同一契约。
pub fn record_adopted_value(
    root: &Path,
    agent_id: &str,
    path: &str,
    value: &str,
    displaced: Option<serde_json::Value>,
) -> Result<(), String> {
    let _guard = acquire_agent_lock(root, agent_id)?;
    let mut snap = load_snapshot_for_evidence(root, agent_id)?;
    let mut dirty = false;
    if snap.last_applied_values.get(path) != Some(&value.to_string()) {
        snap.last_applied_values
            .insert(path.to_string(), value.to_string());
        dirty = true;
    }
    if let Some(displaced) = displaced {
        // 只有接管前缺席的键才需要记录「被覆写值」:接管前存在的键
        // 已经由 keys 保存原值,再记一份只会让恢复顺序变复杂。
        if matches!(snap.keys.get(path), Some(None)) && !snap.displaced_values.contains_key(path) {
            snap.displaced_values.insert(path.to_string(), displaced);
            dirty = true;
        }
    }
    dirty |= snap.pending_values.remove(path).is_some();
    if !dirty {
        return Ok(());
    }
    write_snapshot(root, &snap)
}

/// 推断型覆写的事务边界：先持久化被覆盖的原值，再在同一 per-agent 锁下
/// 写配置、读回；只有读回确认的新值才成为所有权证据。恢复也取这把锁，
/// 因此不会在「留底」与「覆写」之间删除快照。
pub fn write_with_displaced_value<F>(
    root: &Path,
    agent_id: &str,
    path: &str,
    displaced: serde_json::Value,
    intended: &str,
    write_and_read: F,
) -> Result<(), String>
where
    F: FnOnce() -> Result<Option<String>, String>,
{
    let _guard = acquire_agent_lock(root, agent_id)?;
    let mut snap = load_snapshot_for_evidence(root, agent_id)?;
    if !matches!(snap.keys.get(path), Some(None)) {
        return Err(format!("snapshot_displaced_not_restorable:{agent_id}"));
    }
    let mut dirty = false;
    if !snap.displaced_values.contains_key(path) {
        snap.displaced_values.insert(path.to_string(), displaced);
        dirty = true;
    }
    if snap.pending_values.get(path).map(String::as_str) != Some(intended) {
        snap.pending_values
            .insert(path.to_string(), intended.to_string());
        dirty = true;
    }
    if dirty {
        write_snapshot(root, &snap)?;
    }
    if let Some(written) = write_and_read()? {
        snap.last_applied_values.insert(path.to_string(), written);
        snap.pending_values.remove(path);
        write_snapshot(root, &snap)?;
    }
    Ok(())
}

/// 把指定键从 `keys` / `displaced_values` 中摘除并持久化(持 per-agent 锁)。
/// unapply 用它保护「当前值不是 kaya 写的」场景:restore 既不能按接管前
/// 原值覆盖,也不能按 `displaced_values` 写回。返回是否真的改动了快照。
pub fn forget_snapshot_paths(root: &Path, agent_id: &str, paths: &[&str]) -> Result<bool, String> {
    let _guard = acquire_agent_lock(root, agent_id)?;
    let mut snap = load_snapshot_for_evidence(root, agent_id)?;
    let mut dirty = false;
    for path in paths {
        dirty |= snap.keys.remove(*path).is_some();
        dirty |= snap.displaced_values.remove(*path).is_some();
        dirty |= snap.pending_values.remove(*path).is_some();
    }
    if dirty {
        write_snapshot(root, &snap)?;
    }
    Ok(dirty)
}

/// v1 → v2 升级(spec §8.6)。失败不删 v1 文件、不改写任何 agent 配置,
/// 返回 [`CaptureOutcome::V1NoSections`] 让调用方走「不删非 kaya 条目」
/// 的降级旧行为。
fn upgrade_v1_to_v2(
    root: &Path,
    agent_id: &str,
    config_path: &Path,
    old: ConfigSnapshot,
) -> Result<CaptureOutcome, String> {
    let sections = match extract_sections(agent_id, config_path) {
        Ok(s) => s,
        Err(_) => return Ok(CaptureOutcome::V1NoSections),
    };
    // 原 v1 文件留底(0o600):升级写盘后 v1 仍可从 .bak 取证/回滚。
    let v1_path = snapshot_path(root, agent_id);
    let bak_path = v1_path.clone().with_extension("json.v1.bak");
    if let Ok(bytes) = std::fs::read(&v1_path) {
        if crate::memory::store::write_atomic_0600(&bak_path, &bytes).is_err() {
            return Ok(CaptureOutcome::V1NoSections);
        }
    }
    let snap = ConfigSnapshot {
        last_applied_base_url: old.last_applied_base_url,
        last_applied_values: old.last_applied_values,
        displaced_values: old.displaced_values,
        pending_values: old.pending_values,
        version: SNAPSHOT_VERSION_V2,
        agent_id: agent_id.into(),
        // keys 原值的拍摄时刻保持 v1 记录;sections 为升级时刻补抓。
        taken_at_unix: old.taken_at_unix,
        config_path: old.config_path,
        snapshot_missing: old.snapshot_missing,
        generation: old.generation.saturating_add(1),
        keys: old.keys,
        sections,
    };
    match write_snapshot(root, &snap) {
        Ok(()) => Ok(CaptureOutcome::Upgraded),
        Err(_) => Ok(CaptureOutcome::V1NoSections),
    }
}

/// 统一恢复入口(§8.4 / §8.8 四处共用:正常 Revoke / 网关停用 / 退出写回 /
/// boot 对账,防语义漂移)。持 per-agent 锁;成功后读回校验,校验通过才
/// 删快照(失败保留,下轮重试)。
///
/// - v1(无 sections):只恢复 keys,记 `snapshot_v1_no_sections:<agent>`,
///   **永远不得阻塞 Revoke**(§8.6)——keys 写回完成即删快照;
/// - v2:keys 逐键写回(死别名防御保留)+ sections 条目级合并(只补缺失,
///   当前优先,`snapshot_merge_kept_current:<agent>:<count>` 留痕);
/// - 读回:期望条目仍缺失 **或** kaya 痕迹未清零 →
///   `snapshot_restore_mismatch:<agent>:<n>`(只记数量不记名称,§8.5),
///   v2 快照保留待下轮重试;`kaya_removed=false` 由调用方转
///   `verify_failed:<agent>`(boot 对账层)。v1 快照仍删除(Revoke 优先,
///   读回问题在 core 内随 `verify_failed` 一并留痕,见下)。
pub fn restore_snapshot_merged(
    root: &Path,
    agent_id: &str,
    config_path: &Path,
) -> Result<RestoreOutcome, String> {
    restore_snapshot_with_backup(root, agent_id, config_path, preserve_unrestored_values)
}

fn restore_snapshot_with_backup(
    root: &Path,
    agent_id: &str,
    config_path: &Path,
    backup: impl FnOnce(&Path, &str, &BTreeMap<String, serde_json::Value>) -> Result<(), String>,
) -> Result<RestoreOutcome, String> {
    let _path_guard = super::config_lock::acquire(config_path)?;
    let _guard = acquire_agent_lock(root, agent_id)?;
    let Some(mut snap) = load_snapshot(root, agent_id) else {
        // 无快照 = 无事可做:调用方走现行纯摘除,不视为错误。
        return Ok(RestoreOutcome {
            restored: false,
            kaya_removed: false,
            warnings: Vec::new(),
        });
    };
    if snap.snapshot_missing && snap.sections.is_empty() {
        // 占位快照:接管前状态未知,恢复退化为纯摘除(摘除动作在 unapply
        // 一侧);这里只消费占位并回 sentinel。读不回 / kaya 痕迹未清不
        // 阻塞 —— 占位语义就是「不知道原值」,摘除是否干净归 unapply 负责。
        delete_snapshot(root, agent_id);
        let kaya_removed = readback_kaya_free(agent_id, config_path, &snap).unwrap_or(false);
        return Ok(RestoreOutcome {
            restored: true,
            kaya_removed,
            warnings: vec![format!("snapshot_missing:{agent_id}")],
        });
    }
    // 占位只表示接管前 keys 未知。v2 仍捕获了真实的非 kaya sections,
    // 接管侧会据此删除用户 provider/model;这些内容必须照常恢复。
    // 不能因 snapshot_missing 提前删掉它们的唯一备份。
    if snap.snapshot_missing {
        snap.keys.clear();
    }
    let mut unrestored = BTreeMap::new();
    // flag 投影固定为 true；所有入口（含 boot）都在同锁下直接比较恢复。
    // unapply 不先删除。缺席/非投影值既可能来自用户，也可能来自历史
    // 两阶段撤除中断；不猜来源，保留现状并备份未恢复的已知原值。
    const CLAUDE_PICKER_FLAG: &str = "modelPicker.replaceBuiltInOptions";
    if agent_id == "claude-code" {
        if let Some(original) = snap.keys.get(CLAUDE_PICKER_FLAG).cloned() {
            let current = super::config::read_json_object(config_path)?;
            let value = json_get_dotted(&current, CLAUDE_PICKER_FLAG);
            if value != Some(serde_json::Value::Bool(true)) && value != original {
                if let Some(original) = original {
                    unrestored.insert(CLAUDE_PICKER_FLAG.to_string(), original);
                }
                snap.keys.remove(CLAUDE_PICKER_FLAG);
            }
        }
    }

    // displaced 路径必须从撤除开始时仍归 kaya 的值直接恢复，不能先删键。
    // 当前缺席 / 改值保留现状并备份原值；历史二写崩溃缺席不猜测删除来源。
    if !snap.displaced_values.is_empty() {
        let current = super::config::read_json_object(config_path)?;
        for (path, original) in &snap.displaced_values {
            let value = json_get_dotted(&current, path);
            let owned = value.as_ref().and_then(|v| v.as_str()).is_some_and(|v| {
                snap.last_applied_values.get(path).map(String::as_str) == Some(v)
                    || snap.pending_values.get(path).map(String::as_str) == Some(v)
            });
            if owned || value.as_ref() == Some(original) {
                snap.keys.insert(path.clone(), Some(original.clone()));
            } else {
                unrestored.insert(path.clone(), original.clone());
                snap.keys.remove(path);
            }
        }
    }
    let format = format_for_agent(agent_id, config_path);
    let kept_current = match format {
        ConfigFormat::Toml => restore_into_toml(config_path, &snap)?,
        ConfigFormat::Json => restore_into_json(config_path, &snap)?,
    };
    let mut warnings: Vec<String> = Vec::new();
    if snap.snapshot_missing {
        warnings.push(format!("snapshot_missing:{agent_id}"));
    }
    if snap.version < SNAPSHOT_VERSION_V2 {
        // v1:keys 已写回,sections 语义无从恢复 —— 留痕但不阻塞(§8.6)。
        warnings.push(format!("snapshot_v1_no_sections:{agent_id}"));
    } else if kept_current > 0 {
        warnings.push(format!(
            "snapshot_merge_kept_current:{agent_id}:{kept_current}"
        ));
    }
    // 写回成功才删快照;写回失败(Err)保留快照以便重试。
    if snap.version < SNAPSHOT_VERSION_V2 {
        // v1:Revoke 永远不得被 v1 快照卡死 —— keys 写完即删,读回问题
        // 只留痕(kaya 痕迹的摘除是 unapply 职责,重试恢复也不会改变它)。
        if !readback_kaya_free(agent_id, config_path, &snap).unwrap_or(false) {
            warnings.push(format!("verify_failed:{agent_id}"));
        }
        backup(root, agent_id, &unrestored)?;
        delete_snapshot(root, agent_id);
        delete_v1_backup(root, agent_id);
        return Ok(RestoreOutcome {
            restored: true,
            kaya_removed: !warnings.iter().any(|w| w.starts_with("verify_failed")),
            warnings,
        });
    }
    let (missing, kaya_removed) = readback_verify(agent_id, config_path, &snap)?;
    // 读回不一致(§8.5):期望条目缺失或 kaya 痕迹未清零,只记数量不记
    // 名称;校验不通过 → 保留快照,下一 boot 继续尝试(§8.4)。
    if missing > 0 || !kaya_removed {
        warnings.push(format!("snapshot_restore_mismatch:{agent_id}:{missing}"));
    }
    if kaya_removed && missing == 0 {
        backup(root, agent_id, &unrestored)?;
        delete_snapshot(root, agent_id);
        // 恢复成功 = 用户原值已写回 → v1 留底(明文密钥副本)不再需要。
        delete_v1_backup(root, agent_id);
    }
    Ok(RestoreOutcome {
        restored: true,
        kaya_removed,
        warnings,
    })
}

/// 被动备份只含本轮未恢复的已知原值；.bak 不参与 trace/boot。
/// `displaced_values` 为既有备份载荷名，也保存未恢复的逐键 flag 原值。
fn preserve_unrestored_values(
    root: &Path,
    agent_id: &str,
    values: &BTreeMap<String, serde_json::Value>,
) -> Result<(), String> {
    if values.is_empty() {
        return Ok(());
    }
    let path = root.join(SNAPSHOT_DIR).join(format!(
        "{agent_id}.unrestored.{}.bak",
        uuid::Uuid::new_v4()
    ));
    write_unrestored_backup(&path, agent_id, values)
}

fn write_unrestored_backup(
    path: &Path,
    agent_id: &str,
    values: &BTreeMap<String, serde_json::Value>,
) -> Result<(), String> {
    use std::io::Write;
    let fail = || format!("snapshot_restore_failed:{agent_id}");
    let bytes =
        serde_json::to_vec(&serde_json::json!({"agent_id":agent_id,"displaced_values":values}))
            .map_err(|_| fail())?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|_| fail())?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| fail())?;
    #[cfg(unix)]
    std::fs::File::open(path.parent().ok_or_else(fail)?)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| fail())?;
    if std::fs::read(path).map_err(|_| fail())? != bytes {
        return Err(fail());
    }
    Ok(())
}

/// TOML 分支:keys 逐键写回(死别名防御保留)+ sections 条目级合并。
/// 返回 kept_current 计数。
fn restore_into_toml(config_path: &Path, snap: &ConfigSnapshot) -> Result<usize, String> {
    let mut table = super::config::read_toml_table(config_path)?;
    for (key, val) in &snap.keys {
        // spec §4.4 防御(与 JSON 分支同源):快照可能捕获到死别名
        // `default_model = "kaya-switch/..."`(provider 块已缺失),原样
        // 写回会让 kimi 指向不存在的 provider —— 跳过不写,保持缺失即
        // 为干净态(摘除是 unapply 侧的职责)。
        if key == "default_model"
            && val
                .as_ref()
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.starts_with("kaya-switch/"))
        {
            continue;
        }
        match val {
            Some(v) => {
                let toml_val = toml::Value::try_from(v.clone())
                    .map_err(|e| format!("snapshot key {key} 无法转 TOML: {e}"))?;
                table.insert(key.clone(), toml_val);
            }
            None => {
                table.remove(key);
            }
        }
    }
    let mut kept_current = 0usize;
    for (path, val) in &snap.sections {
        let Some(section_val) = val else { continue };
        match toml_get(&table, path) {
            Some(current) => {
                // 借 JSON 值做条目级合并(当前优先、只补缺失),合并后转回
                // TOML 写回 —— 与 JSON 分支同一语义来源(§8.5)。
                let mut cur_json = toml_to_json_value(current);
                kept_current += merge_section_entries(&mut cur_json, section_val);
                let toml_val = toml::Value::try_from(cur_json)
                    .map_err(|e| format!("snapshot section {path} 合并结果无法转 TOML: {e}"))?;
                toml_set(&mut table, path, toml_val);
            }
            None => {
                let toml_val = toml::Value::try_from(section_val.clone())
                    .map_err(|e| format!("snapshot section {path} 无法转 TOML: {e}"))?;
                toml_set(&mut table, path, toml_val);
            }
        }
    }
    let text = toml::to_string(&table).map_err(|e| format!("serialize: {e}"))?;
    super::config::write_atomic(config_path, &text)?;
    Ok(kept_current)
}

/// JSON 分支:keys 点分路径写回 + sections 条目级合并。返回 kept_current 计数。
fn restore_into_json(config_path: &Path, snap: &ConfigSnapshot) -> Result<usize, String> {
    let mut obj = super::config::read_json_object(config_path)?;
    for (key, val) in &snap.keys {
        // spec §4.4 防御:快照可能在盘上已残留历史会话的 kaya/ 顶层
        // model(claude-code picker Enter 写入 + 旧版 unapply 未清的死别名;
        // claude-code / opencode 的顶层 model 都走本分支)时捕获它,原样
        // 写回等于复活死别名 —— 跳过不写,保持缺失即为干净态(摘除是
        // unapply 侧的职责,恢复跑在 unapply 之后)。
        // 2026-10-15 round-3(agent-126 #1):同防御扩到 claude 的
        // `env.ANTHROPIC_*MODEL` 键 —— 同样的部分残留现场可以捕获到
        // `ANTHROPIC_DEFAULT_OPUS_MODEL = "kaya/..."` 等死别名(env 键
        // 在 unapply 侧已被摘,写回同样指向已关停的网关)。仅限 *MODEL
        // 键:BASE_URL 等端点键不跳(用户自有值本来就该写回,且 URL
        // 不会带 kaya/ 前缀)。
        let is_dead_alias = (key == "model"
            || (key.starts_with("env.ANTHROPIC_") && key.ends_with("MODEL")))
            && val
                .as_ref()
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.starts_with("kaya/"));
        if is_dead_alias {
            continue;
        }
        match val {
            Some(v) => json_set_dotted(&mut obj, key, v.clone()),
            None => json_remove_dotted(&mut obj, key),
        }
    }
    let mut kept_current = 0usize;
    for (path, val) in &snap.sections {
        let Some(section_val) = val else { continue };
        match json_get_dotted(&obj, path) {
            Some(current) => {
                let mut current = current;
                kept_current += merge_section_entries(&mut current, section_val);
                json_set_dotted(&mut obj, path, current);
            }
            None => json_set_dotted(&mut obj, path, section_val.clone()),
        }
    }
    let text =
        serde_json::to_string_pretty(&serde_json::Value::Object(obj)).map_err(|e| e.to_string())?;
    super::config::write_atomic(config_path, &text)?;
    Ok(kept_current)
}

/// 条目级合并(§8.5,JSON 与 TOML 共用语义):两值皆对象 → 逐条目处理 —
/// 双方都有的条目内容不同 → 当前优先,计 kept_current;内容相同 → 天然
/// 一致,不计;仅快照有 → 补回。否则(非对象节)整体当前优先,计
/// kept_current。返回 kept_current 计数。
///
/// JSON 侧把 current 以 clone 传入、合并后由调用方写回;TOML 侧借
/// `&mut toml::Value` 原地合并。
///
/// pub 口径(2026-10-19 全量目录 Task 11):agent 配置侧的删除式接管
/// 恢复(kimi 的 `kimi_restore_merged` 契约测试 / 后续 Task 12-13 的
/// agent 侧 helper)经它复用同一合并语义,不另起实现。
pub fn merge_section_entries(
    current: &mut serde_json::Value,
    snapshot_section: &serde_json::Value,
) -> usize {
    match (current.as_object_mut(), snapshot_section.as_object()) {
        (Some(cur_map), Some(snap_map)) => {
            let mut kept = 0usize;
            let mut merged = cur_map.clone();
            for (k, v) in snap_map {
                match merged.get(k) {
                    Some(existing) if existing == v => {}
                    Some(_) => kept += 1,
                    None => {
                        merged.insert(k.clone(), v.clone());
                    }
                }
            }
            *cur_map = merged;
            kept
        }
        _ => 1,
    }
}

/// 读回校验(仅 kaya 痕迹扫描,不重读磁盘):当前文档值是否含 kaya 痕迹。
/// 快照占位 / v1 / v2 共用;返回 Ok(false) 表示仍有 kaya 痕迹。
fn readback_kaya_free(
    agent_id: &str,
    config_path: &Path,
    snap: &ConfigSnapshot,
) -> Result<bool, String> {
    let (_missing, kaya_removed) = readback_verify(agent_id, config_path, snap)?;
    Ok(kaya_removed)
}

/// 读回校验:重读配置,统计 ① 快照应有的 sections 条目仍缺失的数量;
/// ② 托管面(**全部** managed keys + 快照 sections)是否已无 kaya 痕迹
/// —— 扫描不局限于快照记录的键:占位快照(keys 为空)同样要如实上报
/// 盘上残留的 kaya 值,摘除是否干净由调用方(unapply 侧)负责。
fn readback_verify(
    agent_id: &str,
    config_path: &Path,
    snap: &ConfigSnapshot,
) -> Result<(usize, bool), String> {
    let mut missing = 0usize;
    let mut kaya_hit = false;
    match format_for_agent(agent_id, config_path) {
        ConfigFormat::Toml => {
            let table = super::config::read_toml_table(config_path)?;
            for key in managed_key_paths(agent_id) {
                if let Some(cur) = table.get(*key) {
                    if toml_looks_kaya_owned(cur) {
                        kaya_hit = true;
                    }
                }
            }
            for (path, val) in &snap.sections {
                if val.is_none() {
                    continue;
                }
                match toml_get(&table, path) {
                    Some(cur) => {
                        missing += missing_section_entries(
                            val.as_ref().unwrap(),
                            &serde_json::to_value(cur).map_err(|e| e.to_string())?,
                        );
                        if toml_looks_kaya_owned(cur) {
                            kaya_hit = true;
                        }
                    }
                    None => missing += 1,
                }
            }
        }
        ConfigFormat::Json => {
            let obj = super::config::read_json_object(config_path)?;
            for key in managed_key_paths(agent_id) {
                if let Some(cur) = json_get_dotted(&obj, key) {
                    if json_looks_kaya_owned(&cur) {
                        kaya_hit = true;
                    }
                }
            }
            for (path, val) in &snap.sections {
                if val.is_none() {
                    continue;
                }
                match json_get_dotted(&obj, path) {
                    Some(cur) => {
                        missing += missing_section_entries(val.as_ref().unwrap(), &cur);
                        if json_looks_kaya_owned(&cur) {
                            kaya_hit = true;
                        }
                    }
                    None => missing += 1,
                }
            }
        }
    }
    Ok((missing, !kaya_hit))
}

// 当前优先允许修改条目的值,但不能把整节类型冲突误报为恢复成功。
fn missing_section_entries(expected: &serde_json::Value, current: &serde_json::Value) -> usize {
    match expected.as_object() {
        Some(entries) => entries
            .keys()
            .filter(|key| {
                current
                    .as_object()
                    .is_none_or(|cur| !cur.contains_key(*key))
            })
            .count(),
        None => 0,
    }
}

fn json_looks_kaya_owned(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::String(s) => {
            s.starts_with("kaya/") || s.starts_with("kaya-switch/") || s.starts_with("kayagw_")
        }
        // kaya 痕迹更多以「条目名」形态出现(providers 表里的
        // kaya-switch 键),键和值都要扫。
        serde_json::Value::Object(map) => {
            map.keys().any(|k| is_kaya_key(k)) || map.values().any(json_looks_kaya_owned)
        }
        serde_json::Value::Array(arr) => arr.iter().any(json_looks_kaya_owned),
        _ => false,
    }
}

fn toml_looks_kaya_owned(v: &toml::Value) -> bool {
    json_looks_kaya_owned(&toml_to_json_value(v))
}

/// boot 崩溃对账(spec §8.4 + ledger R9):枚举 `agent-config-snapshots/*.json`
/// (排除 `.bak` / `.lock`),对**未被网关接管**(`keep_managed(agent)` 为
/// false:网关未运行 / via_gateway=false / 配置仍带 kaya 标记)的孤儿快照,
/// 按同一恢复函数幂等恢复;`keep_managed` 为 true 的保持接管、不恢复。
/// 恢复失败 / 校验不通过保留快照,下一 boot 继续(spec:verify_failed 留痕)。
///
/// `config_path_for_agent` 由壳层注入(注入 home / env 覆盖的解析器);
/// 返回 None 时回退快照自身记录的 `config_path`(codex-base 等
/// `config.rs` 不认识的 agent_id 走这条路,R14)。
pub fn restore_orphaned_snapshots(
    root: &Path,
    keep_managed: &dyn Fn(&str) -> bool,
    config_path_for_agent: &dyn Fn(&str) -> Option<PathBuf>,
) -> Vec<OrphanRestoreReport> {
    let dir = root.join(SNAPSHOT_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut snaps: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json"))
        .filter_map(|name| name.strip_suffix(".json").map(str::to_string))
        .collect();
    snaps.sort(); // 确定性顺序,日志可复现
    let mut reports = Vec::new();
    for agent_id in snaps {
        if keep_managed(&agent_id) {
            continue; // 网关接管中:保持,不恢复(§8.4)
        }
        let snap = load_snapshot(root, &agent_id);
        if snap.is_none() && snapshot_path(root, &agent_id).exists() {
            // 快照文件在、但解析失败(损坏 / 手工编辑坏 JSON)—— 此前会
            // 静默跳过,每 boot 重试同一具尸体且不留任何痕迹。留一条
            // warn:文件**保留**(内容仍可人工抢救),不自动删除。
            reports.push(OrphanRestoreReport {
                agent_id: agent_id.clone(),
                warnings: vec![format!("snapshot_corrupt:{agent_id}")],
            });
            continue;
        }
        let cfg = config_path_for_agent(&agent_id)
            .or_else(|| snap.as_ref().map(|s| s.config_path.clone()));
        let Some(cfg) = cfg else {
            reports.push(OrphanRestoreReport {
                agent_id,
                warnings: vec!["snapshot_restore_skipped:no_config_path".to_string()],
            });
            continue;
        };
        if !cfg.exists() {
            // 配置已不存在(用户删了配置 / 卸了 agent):不重建用户配置,
            // 快照保留,下轮再看。
            reports.push(OrphanRestoreReport {
                agent_id,
                warnings: vec!["snapshot_config_absent".to_string()],
            });
            continue;
        }
        match restore_snapshot_merged(root, &agent_id, &cfg) {
            Ok(outcome) => {
                if !outcome.restored {
                    continue; // 对账期间已被并发路径恢复并删除
                }
                let mut warnings = outcome.warnings;
                if !outcome.kaya_removed {
                    warnings.push(format!("verify_failed:{agent_id}"));
                }
                reports.push(OrphanRestoreReport { agent_id, warnings });
            }
            Err(_) => {
                let warnings = vec![format!("snapshot_restore_failed:{agent_id}")];
                reports.push(OrphanRestoreReport { agent_id, warnings });
            }
        }
    }
    reports
}

/// 点分路径读:`env.ANTHROPIC_MODEL` → obj["env"]["ANTHROPIC_MODEL"]。
fn json_get_dotted(
    obj: &serde_json::Map<String, serde_json::Value>,
    path: &str,
) -> Option<serde_json::Value> {
    let mut cur = serde_json::Value::Object(obj.clone());
    for seg in path.split('.') {
        cur = cur.as_object()?.get(seg)?.clone();
    }
    Some(cur)
}

/// 点分路径写:中间层缺失时创建对象;中间层不是对象则整体覆盖为对象。
fn json_set_dotted(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    path: &str,
    value: serde_json::Value,
) {
    let segs: Vec<&str> = path.split('.').collect();
    let mut cur = obj;
    for seg in &segs[..segs.len() - 1] {
        let entry = cur
            .entry((*seg).to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if !entry.is_object() {
            *entry = serde_json::Value::Object(serde_json::Map::new());
        }
        cur = entry.as_object_mut().expect("刚确认为 object");
    }
    cur.insert(segs[segs.len() - 1].to_string(), value);
}

/// 点分路径删:中间层任一缺失即无事可做。
fn json_remove_dotted(obj: &mut serde_json::Map<String, serde_json::Value>, path: &str) {
    let segs: Vec<&str> = path.split('.').collect();
    let mut cur = obj;
    for seg in &segs[..segs.len() - 1] {
        match cur.get_mut(*seg).and_then(|v| v.as_object_mut()) {
            Some(next) => cur = next,
            None => return,
        }
    }
    cur.remove(segs[segs.len() - 1]);
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_evidence_distinguishes_missing_and_corrupt_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(
            record_applied_base_url(root, "claude-code", "http://127.0.0.1:19737").unwrap_err(),
            "snapshot_missing:claude-code"
        );
        let path = snapshot_path(root, "claude-code");
        std::fs::write(&path, b"broken").unwrap();
        assert_eq!(
            record_applied_base_url(root, "claude-code", "http://127.0.0.1:19737").unwrap_err(),
            "snapshot_corrupt:claude-code"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"broken");
    }

    #[test]
    fn restore_keeps_snapshot_when_current_section_has_conflicting_type() {
        for replacement in [
            serde_json::json!("user-value"),
            serde_json::Value::Null,
            serde_json::json!([]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join(".kaya");
            let config = dir.path().join("opencode.json");
            std::fs::write(&config, r#"{"provider":{"original":{"name":"preserve"}}}"#).unwrap();
            capture_if_needed(&root, "opencode", &config, false).unwrap();
            std::fs::write(
                &config,
                serde_json::to_vec(&serde_json::json!({"provider": replacement})).unwrap(),
            )
            .unwrap();
            let result = restore_snapshot_merged(&root, "opencode", &config).unwrap();
            assert!(result
                .warnings
                .iter()
                .any(|w| w.starts_with("snapshot_restore_mismatch:")));
            assert!(snapshot_path(&root, "opencode").exists());
            let current: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
            assert_eq!(current["provider"], replacement);
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kaya");
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[providers.original]\nname = 'preserve'\n").unwrap();
        capture_if_needed(&root, "kimi-code", &config, false).unwrap();
        std::fs::write(&config, "providers = 'user-value'\n").unwrap();
        let result = restore_snapshot_merged(&root, "kimi-code", &config).unwrap();
        assert!(result
            .warnings
            .iter()
            .any(|w| w.starts_with("snapshot_restore_mismatch:")));
        assert!(snapshot_path(&root, "kimi-code").exists());
        assert!(std::fs::read_to_string(&config)
            .unwrap()
            .contains("user-value"));
    }

    #[test]
    fn corrupt_snapshot_is_never_overwritten_by_capture() {
        for managed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("kaya");
            let cfg = dir.path().join("settings.json");
            std::fs::write(&cfg, "{}").unwrap();
            let path = snapshot_path(&root, "claude-code");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let damaged = b"{\"keys\":{\"env.ANTHROPIC_API_KEY\":\"recoverable-value\"},";
            std::fs::write(&path, damaged).unwrap();
            assert_eq!(
                capture_if_needed(&root, "claude-code", &cfg, managed).unwrap_err(),
                "snapshot_corrupt:claude-code"
            );
            assert_eq!(std::fs::read(&path).unwrap(), damaged);
            assert_eq!(std::fs::read_to_string(&cfg).unwrap(), "{}");
        }
    }

    fn write_json(path: &Path, v: serde_json::Value) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    }

    /// 认领覆写(接管前缺席的键)必须留下被覆写原值:Revoke 时 restore
    /// 写回它,而不是按 keys 的「接管前不存在」删掉 —— 推断型认领的数据
    /// 安全前提(2026-10-30 review Critical)。
    #[test]
    fn adopted_value_is_restored_instead_of_removed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("settings.json");
        write_json(
            &cfg,
            serde_json::json!({"env": {"CLAUDE_CODE_MAX_CONTEXT_TOKENS": "1048576"}}),
        );
        let snap = ConfigSnapshot {
            version: SNAPSHOT_VERSION_V2,
            agent_id: "claude-code".into(),
            taken_at_unix: 1_700_000_000,
            config_path: cfg.clone(),
            snapshot_missing: false,
            generation: 1,
            keys: BTreeMap::from([("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(), None)]),
            sections: BTreeMap::new(),
            last_applied_base_url: None,
            last_applied_values: BTreeMap::new(),
            displaced_values: BTreeMap::new(),
            pending_values: BTreeMap::new(),
        };
        write_snapshot(&root, &snap).unwrap();

        record_adopted_value(
            &root,
            "claude-code",
            "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            "1048576",
            Some(serde_json::json!("128000")),
        )
        .unwrap();
        // 幂等:重复记录不覆盖最早的原值。
        record_adopted_value(
            &root,
            "claude-code",
            "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            "1048576",
            Some(serde_json::json!("200000")),
        )
        .unwrap();
        let recorded = load_snapshot(&root, "claude-code").unwrap();
        let mut legacy_shape = serde_json::to_value(&recorded).unwrap();
        legacy_shape
            .as_object_mut()
            .unwrap()
            .remove("pending_values");
        let decoded: ConfigSnapshot = serde_json::from_value(legacy_shape).unwrap();
        assert!(
            decoded.pending_values.is_empty(),
            "旧快照缺字段须按空表读取"
        );
        assert_eq!(
            recorded
                .displaced_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&serde_json::json!("128000"))
        );
        assert_eq!(
            recorded
                .last_applied_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .map(String::as_str),
            Some("1048576")
        );

        // unapply 保留 owned 值，restore 同锁比较后直接写回 displaced。
        let outcome = restore_snapshot_merged(&root, "claude-code", &cfg).unwrap();
        assert!(outcome.kaya_removed, "{outcome:?}");
        let restored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(restored["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "128000");
        assert!(load_snapshot(&root, "claude-code").is_none());
    }

    #[test]
    fn claude_flag_boot_preserves_absence_or_edit_and_backs_up_original() {
        for current in [None, Some(false)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("kaya");
            let cfg = dir.path().join("settings.json");
            write_json(
                &cfg,
                serde_json::json!({"modelPicker":{"replaceBuiltInOptions":true}}),
            );
            capture_if_needed(&root, "claude-code", &cfg, false).unwrap();
            let value = current
                .map(|v| serde_json::json!({"modelPicker":{"replaceBuiltInOptions":v}}))
                .unwrap_or(serde_json::json!({}));
            write_json(&cfg, value.clone());
            let err = restore_snapshot_with_backup(&root, "claude-code", &cfg, |_, _, values| {
                assert_eq!(
                    values.get("modelPicker.replaceBuiltInOptions"),
                    Some(&serde_json::Value::Bool(true))
                );
                Err("snapshot_restore_failed:claude-code".into())
            })
            .unwrap_err();
            assert_eq!(err, "snapshot_restore_failed:claude-code");
            assert!(load_snapshot(&root, "claude-code").is_some());
            let reports = restore_orphaned_snapshots(&root, &|_| false, &|_| Some(cfg.clone()));
            assert_eq!(reports.len(), 1);
            let after: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
            assert_eq!(
                after["modelPicker"].get("replaceBuiltInOptions"),
                value["modelPicker"].get("replaceBuiltInOptions")
            );
            assert!(load_snapshot(&root, "claude-code").is_none());
            let backups: Vec<_> = std::fs::read_dir(root.join(SNAPSHOT_DIR))
                .unwrap()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|v| v == "bak"))
                .collect();
            assert_eq!(backups.len(), 1);
            let saved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(backups[0].path()).unwrap()).unwrap();
            assert_eq!(
                saved["displaced_values"]["modelPicker.replaceBuiltInOptions"],
                true
            );
            assert!(
                restore_orphaned_snapshots(&root, &|_| false, &|_| Some(cfg.clone())).is_empty()
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&cfg).unwrap())
                    .unwrap(),
                after
            );
        }
    }

    #[test]
    fn unrestored_backup_failure_retries_without_overwriting_or_reactivation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("settings.json");
        write_json(&cfg, serde_json::json!({}));
        capture_if_needed(&root, "claude-code", &cfg, false).unwrap();
        record_adopted_value(
            &root,
            "claude-code",
            "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            "1048576",
            Some(serde_json::json!("128000")),
        )
        .unwrap();
        let err = restore_snapshot_with_backup(&root, "claude-code", &cfg, |_, _, values| {
            assert_eq!(values.len(), 1);
            Err("snapshot_restore_failed:claude-code".into())
        })
        .unwrap_err();
        assert_eq!(err, "snapshot_restore_failed:claude-code");
        assert!(load_snapshot(&root, "claude-code").is_some());
        restore_snapshot_merged(&root, "claude-code", &cfg).unwrap();
        assert!(load_snapshot(&root, "claude-code").is_none());
        let backups: Vec<_> = std::fs::read_dir(root.join(SNAPSHOT_DIR))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|v| v == "bak"))
            .collect();
        assert_eq!(backups.len(), 1);
        let path = backups[0].path();
        let bytes = std::fs::read(&path).unwrap();
        assert!(write_unrestored_backup(&path, "claude-code", &BTreeMap::new()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(
            !restore_snapshot_merged(&root, "claude-code", &cfg)
                .unwrap()
                .restored
        );
        assert!(restore_orphaned_snapshots(&root, &|_| false, &|_| Some(cfg.clone())).is_empty());
        assert_eq!(
            super::super::config::read_json_object(&cfg)
                .unwrap()
                .get("env"),
            None
        );
    }

    #[test]
    fn displaced_restore_preserves_user_deletion_and_edits() {
        for pending in [false, true] {
            for current in [None, Some("262144"), Some("1048576"), Some("128000")] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path().join("kaya");
                let cfg = dir.path().join("settings.json");
                write_json(&cfg, serde_json::json!({}));
                capture_if_needed(&root, "claude-code", &cfg, false).unwrap();
                record_adopted_value(
                    &root,
                    "claude-code",
                    "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS",
                    "1048576",
                    Some(serde_json::json!("128000")),
                )
                .unwrap();
                if pending {
                    let mut snap = load_snapshot(&root, "claude-code").unwrap();
                    snap.pending_values = std::mem::take(&mut snap.last_applied_values);
                    write_snapshot(&root, &snap).unwrap();
                }
                let value = current
                    .map(|v| serde_json::json!({"env":{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":v}}))
                    .unwrap_or(serde_json::json!({}));
                write_json(&cfg, value);
                restore_snapshot_merged(&root, "claude-code", &cfg).unwrap();
                let obj = super::super::config::read_json_object(&cfg).unwrap();
                let expected = if current == Some("1048576") {
                    Some("128000")
                } else {
                    current
                };
                assert_eq!(
                    json_get_dotted(&obj, "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                        .and_then(|v| v.as_str().map(str::to_owned)),
                    expected.map(str::to_owned)
                );
            }
        }
    }

    /// `displaced_values` 只对「接管前缺席」的键生效:接管前已有的原值
    /// 由 `keys` 保存,重复记一份会改变恢复顺序。
    #[test]
    fn displaced_value_is_ignored_when_key_existed_at_takeover() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("settings.json");
        write_json(
            &cfg,
            serde_json::json!({"env": {"CLAUDE_CODE_MAX_CONTEXT_TOKENS": "1048576"}}),
        );
        let snap = ConfigSnapshot {
            version: SNAPSHOT_VERSION_V2,
            agent_id: "claude-code".into(),
            taken_at_unix: 1_700_000_000,
            config_path: cfg.clone(),
            snapshot_missing: false,
            generation: 1,
            keys: BTreeMap::from([(
                "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(),
                Some(serde_json::json!("128000")),
            )]),
            sections: BTreeMap::new(),
            last_applied_base_url: None,
            last_applied_values: BTreeMap::new(),
            displaced_values: BTreeMap::new(),
            pending_values: BTreeMap::new(),
        };
        write_snapshot(&root, &snap).unwrap();
        record_adopted_value(
            &root,
            "claude-code",
            "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            "1048576",
            Some(serde_json::json!("128000")),
        )
        .unwrap();
        let recorded = load_snapshot(&root, "claude-code").unwrap();
        assert!(recorded.displaced_values.is_empty());
        assert_eq!(
            recorded
                .last_applied_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .map(String::as_str),
            Some("1048576"),
            "所有权证据仍要记录"
        );
    }

    /// 删除侧保护:unapply 发现当前值不是 kaya 写的,必须同时撤掉
    /// `keys` 与 `displaced_values`,否则 restore 仍会覆盖用户现值。
    #[test]
    fn forget_snapshot_paths_drops_keys_and_displaced() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("settings.json");
        write_json(&cfg, serde_json::json!({"env": {}}));
        let snap = ConfigSnapshot {
            version: SNAPSHOT_VERSION_V2,
            agent_id: "claude-code".into(),
            taken_at_unix: 1_700_000_000,
            config_path: cfg,
            snapshot_missing: false,
            generation: 1,
            keys: BTreeMap::from([
                ("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(), None),
                (
                    "env.ANTHROPIC_MODEL".into(),
                    Some(serde_json::json!("old-model")),
                ),
            ]),
            sections: BTreeMap::new(),
            last_applied_base_url: None,
            last_applied_values: BTreeMap::new(),
            displaced_values: BTreeMap::from([(
                "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(),
                serde_json::json!("128000"),
            )]),
            pending_values: BTreeMap::new(),
        };
        write_snapshot(&root, &snap).unwrap();

        assert!(forget_snapshot_paths(
            &root,
            "claude-code",
            &["env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"]
        )
        .unwrap());
        let recorded = load_snapshot(&root, "claude-code").unwrap();
        assert!(!recorded
            .keys
            .contains_key("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"));
        assert!(recorded.displaced_values.is_empty());
        assert_eq!(
            recorded.keys.get("env.ANTHROPIC_MODEL"),
            Some(&Some(serde_json::json!("old-model"))),
            "其它键不受影响"
        );

        // 已经摘干净 → 不再写盘,返回 false。
        assert!(!forget_snapshot_paths(
            &root,
            "claude-code",
            &["env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"]
        )
        .unwrap());
    }

    #[test]
    fn capture_from_user_config_then_restore() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("settings.json");
        write_json(
            &cfg,
            serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://old-gw.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-user-own",
                    "ANTHROPIC_API_KEY": "sk-ant-own"
                },
                "model": "claude-opus-4-1",
                "permissions": {"allow": ["Bash(ls)"]}
            }),
        );
        let ev = capture_if_needed(&root, "claude-code", &cfg, false).unwrap();
        assert_eq!(ev, CaptureOutcome::Taken("agent_config_snapshot_taken"));
        let snap = load_snapshot(&root, "claude-code").unwrap();
        assert!(!snap.snapshot_missing);
        assert_eq!(snap.version, SNAPSHOT_VERSION_V2);
        assert_eq!(snap.generation, 1);
        assert_eq!(
            snap.keys["env.ANTHROPIC_API_KEY"],
            Some(serde_json::json!("sk-ant-own"))
        );
        assert_eq!(snap.keys["modelPicker.replaceBuiltInOptions"], None);

        // kaya 接管后的形态(模拟 apply 覆写)
        write_json(
            &cfg,
            serde_json::json!({
                "env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:19737", "ANTHROPIC_MODEL": "kaya/m_00000001"},
                "permissions": {"allow": ["Bash(ls)"]}
            }),
        );
        // 已是 kaya 形态且快照已存在 → 复用,绝不覆盖(§8.3)
        assert_eq!(
            capture_if_needed(&root, "claude-code", &cfg, true).unwrap(),
            CaptureOutcome::Reused
        );

        let outcome = restore_snapshot_merged(&root, "claude-code", &cfg).unwrap();
        assert!(outcome.restored);
        assert!(outcome.kaya_removed);
        assert!(
            outcome.warnings.is_empty(),
            "干净恢复零警告: {:?}",
            outcome.warnings
        );
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(v["env"]["ANTHROPIC_BASE_URL"], "https://old-gw.example");
        assert_eq!(v["env"]["ANTHROPIC_API_KEY"], "sk-ant-own");
        assert_eq!(v["model"], "claude-opus-4-1");
        assert!(
            v["env"].get("ANTHROPIC_MODEL").is_none(),
            "接管前没有的键恢复后也不存在"
        );
        assert_eq!(
            v["permissions"]["allow"][0], "Bash(ls)",
            "kaya 未触碰的键原样保留"
        );
        assert!(
            load_snapshot(&root, "claude-code").is_none(),
            "恢复成功删快照"
        );
    }

    /// 2026-10-20(最终评审 I-1 根因的 core 不变量):**占位 ⇒ keys 必为空;
    /// 非占位 ⇒ 必含受管键条目**(每个受管键路径一条,值为 Some/None)——
    /// 这条不变量是「删了能恢复」的地基:占位快照里没有用户原值,消费侧
    /// 的值级闸只能「不删/不覆写」;真拍快照里有原值,才谈得上删得掉、
    /// 恢复得回。既有断言只钉了前半(占位 ⇒ keys 空)。
    #[test]
    fn capture_placeholder_vs_real_capture_key_invariant() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("settings.json");
        write_json(
            &cfg,
            serde_json::json!({
                "env": {"ANTHROPIC_BASE_URL": "https://u.example/v1"},
                "model": "u-model",
            }),
        );

        // 占位(接管前状态未知):keys 必为空。
        let ev = capture_if_needed(&root, "claude-code", &cfg, true).unwrap();
        assert_eq!(ev, CaptureOutcome::Taken("snapshot_missing"));
        let snap = load_snapshot(&root, "claude-code").unwrap();
        assert!(snap.snapshot_missing);
        assert!(
            snap.keys.is_empty(),
            "占位快照的 keys 必为空(没有用户原值 = 不可恢复): {snap:?}"
        );

        // 真拍(用户自有配置):keys 必含**每个**受管键路径(缺席的键记 None)。
        let root2 = dir.path().join("kaya2");
        let ev = capture_if_needed(&root2, "claude-code", &cfg, false).unwrap();
        assert!(matches!(ev, CaptureOutcome::Taken(_)));
        let snap = load_snapshot(&root2, "claude-code").unwrap();
        assert!(!snap.snapshot_missing, "真拍快照不是占位: {snap:?}");
        for path in managed_key_paths("claude-code") {
            assert!(
                snap.keys.contains_key(*path),
                "真拍快照必须含受管键 `{path}`(缺席记 None): {snap:?}"
            );
        }
        assert_eq!(
            snap.keys.get("env.ANTHROPIC_BASE_URL"),
            Some(&Some(serde_json::json!("https://u.example/v1"))),
            "用户原值必须逐字入快照: {snap:?}"
        );
        assert_eq!(
            snap.keys.get("env.ANTHROPIC_API_KEY"),
            Some(&None),
            "盘上缺席的键记 None(不是「键不存在」): {snap:?}"
        );
    }

    #[test]
    fn capture_placeholder_when_already_managed_without_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("settings.json");
        write_json(
            &cfg,
            serde_json::json!({"env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:19737"}}),
        );
        let ev = capture_if_needed(&root, "claude-code", &cfg, true).unwrap();
        assert_eq!(ev, CaptureOutcome::Taken("snapshot_missing"));
        let snap = load_snapshot(&root, "claude-code").unwrap();
        assert!(snap.snapshot_missing);
        assert!(snap.sections.is_empty(), "claude 无整节语义");
        // 占位快照的恢复 = 纯摘除语义 + sentinel(占位不动配置,kaya 痕迹
        // 是否清零归 unapply 侧,读回只如实上报)。
        write_json(
            &cfg,
            serde_json::json!({"env": {"ANTHROPIC_MODEL": "kaya/m_00000001"}}),
        );
        let outcome = restore_snapshot_merged(&root, "claude-code", &cfg).unwrap();
        assert!(outcome.restored);
        assert_eq!(
            outcome.warnings,
            vec!["snapshot_missing:claude-code".to_string()]
        );
        assert!(
            !outcome.kaya_removed,
            "占位恢复不写配置,盘上 kaya 值仍在是预期读回结果"
        );
        assert!(load_snapshot(&root, "claude-code").is_none());
    }

    #[test]
    fn placeholder_v2_restores_captured_user_sections() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kaya");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
default_model = "kaya/model"
[providers.user]
type = "openai_legacy"
base_url = "https://example.com/v1"
[models.user]
provider = "user"
model = "original"
[providers.kaya-switch]
base_url = "http://127.0.0.1:9999"
"#,
        )
        .unwrap();
        capture_if_needed(&root, "kimi-code", &path, true).unwrap();
        let snap = load_snapshot(&root, "kimi-code").unwrap();
        assert!(snap.snapshot_missing);
        assert!(snap.keys.is_empty());
        assert!(snap.sections["providers"]
            .as_ref()
            .unwrap()
            .get("user")
            .is_some());
        // 严格接管删除用户条目,随后 unapply 摘掉 kaya 条目。
        std::fs::write(&path, "").unwrap();
        let result = restore_snapshot_merged(&root, "kimi-code", &path).unwrap();
        let restored = super::super::config::read_toml_table(&path).unwrap();
        assert_eq!(
            restored["providers"]["user"]["base_url"].as_str(),
            Some("https://example.com/v1")
        );
        assert_eq!(
            restored["models"]["user"]["model"].as_str(),
            Some("original")
        );
        assert!(
            restored.get("default_model").is_none(),
            "未知的旧 keys 不恢复"
        );
        assert!(result.kaya_removed);
        assert!(!snapshot_path(&root, "kimi-code").exists());
    }

    #[test]
    fn kimi_toml_default_model_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            "default_model = \"anthropic/claude-opus-4-1\"\n[providers.foo]\n",
        )
        .unwrap();
        capture_if_needed(&root, "kimi-code", &cfg, false).unwrap();
        std::fs::write(
            &cfg,
            "default_model = \"kaya-switch/main\"\n[providers.foo]\n[providers.\"kaya-switch\"]\n",
        )
        .unwrap();
        // 恢复跑在 unapply 之后:kaya-switch 条目已被摘除,只剩用户 provider。
        std::fs::write(&cfg, "[providers.foo]\n").unwrap();
        let outcome = restore_snapshot_merged(&root, "kimi-code", &cfg).unwrap();
        assert!(outcome.kaya_removed);
        assert!(
            outcome.warnings.is_empty(),
            "同内容条目合并零留痕: {:?}",
            outcome.warnings
        );
        assert!(
            load_snapshot(&root, "kimi-code").is_none(),
            "校验通过删快照"
        );
        let body = std::fs::read_to_string(&cfg).unwrap();
        assert!(body.contains("default_model = \"anthropic/claude-opus-4-1\""));
        assert!(body.contains("[providers.foo]"), "用户自有 provider 不动");
    }

    /// 思考能力 / 默认档既是快照捕获面,也是会覆写用户值的受管面;
    /// 后者让旧快照缺键时 sync 的逐键闸 fail-closed。
    #[test]
    fn claude_thinking_effort_keys_have_capture_and_overwrite_coverage() {
        for path in [
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
            "env.ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
            "env.CLAUDE_CODE_EFFORT_LEVEL",
            "effortLevel",
        ] {
            assert!(
                managed_key_paths("claude-code").contains(&path),
                "新快照必须捕获 {path}"
            );
            assert!(
                overwritten_managed_key_paths("claude-code").contains(&path),
                "覆写闸必须保护 {path}"
            );
        }
    }

    /// 旧 v2 快照没有思考键时,复用仍绝不补拍当前已托管磁盘:那些值可能
    /// 是 kaya 写的,不能猜成用户原值。sync 看到「当前有值 + 快照缺键」
    /// 会拒绝继续覆写;这里钉住其前提与快照不可覆盖不变量。
    #[test]
    fn legacy_v2_claude_snapshot_reuse_never_backfills_thinking_effort_keys() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("settings.json");
        let legacy_paths = [
            "env.ANTHROPIC_BASE_URL",
            "env.ANTHROPIC_AUTH_TOKEN",
            "env.ANTHROPIC_API_KEY",
            "env.ANTHROPIC_MODEL",
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL",
            "env.ANTHROPIC_DEFAULT_SONNET_MODEL",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
            "env.ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
            "env.ANTHROPIC_SMALL_FAST_MODEL",
            "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            "modelPicker.replaceBuiltInOptions",
            "modelPicker.options",
            "model",
        ];
        let snap = ConfigSnapshot {
            version: SNAPSHOT_VERSION_V2,
            agent_id: "claude-code".into(),
            taken_at_unix: 1_700_000_000,
            config_path: cfg.clone(),
            snapshot_missing: false,
            generation: 1,
            keys: legacy_paths
                .iter()
                .map(|path| ((*path).into(), None))
                .collect(),
            sections: BTreeMap::new(),
            last_applied_base_url: Some("http://127.0.0.1:19737".into()),
            last_applied_values: BTreeMap::new(),
            displaced_values: BTreeMap::new(),
            pending_values: BTreeMap::new(),
        };
        write_snapshot(&root, &snap).unwrap();
        write_json(
            &cfg,
            serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:19737",
                    "ANTHROPIC_MODEL": "kaya/deepseek-chat",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES": "effort,thinking",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES": "effort,thinking",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES": "effort,thinking",
                    "CLAUDE_CODE_EFFORT_LEVEL": "high"
                }
            }),
        );
        let before = std::fs::read_to_string(&cfg).unwrap();
        assert_eq!(
            capture_if_needed(&root, "claude-code", &cfg, true).unwrap(),
            CaptureOutcome::Reused
        );
        assert_eq!(
            load_snapshot(&root, "claude-code").unwrap(),
            snap,
            "旧 v2 快照必须逐字复用,不得从当前磁盘补键"
        );
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);
    }

    #[test]
    fn managed_keys_cover_claude_kimi_opencode() {
        let claude = managed_key_paths("claude-code");
        assert!(claude.contains(&"env.ANTHROPIC_BASE_URL"));
        assert!(claude.contains(&"env.ANTHROPIC_AUTH_TOKEN"));
        assert!(claude.contains(&"env.ANTHROPIC_API_KEY"));
        assert!(claude.contains(&"env.ANTHROPIC_MODEL"));
        assert!(claude.contains(&"modelPicker.replaceBuiltInOptions"));
        assert!(claude.contains(&"modelPicker.options"));
        assert!(claude.contains(&"model"));
        assert!(!claude.contains(&"env.ANTHROPIC_CUSTOM_MODEL_OPTION"));
        assert_eq!(managed_key_paths("kimi-code"), &["default_model"]);
        assert_eq!(managed_key_paths("opencode"), &["model"]);
        assert!(managed_key_paths("codex").is_empty());
        // v2 整节清单(spec §8.2;kimi/opencode/codex 消费方是 Task 11-13)。
        assert_eq!(managed_sections("kimi-code"), &["providers", "models"]);
        assert_eq!(
            managed_sections("opencode"),
            &["provider", "enabled_providers"]
        );
        assert_eq!(managed_sections("codex-base"), &["model_providers"]);
        assert!(managed_sections("claude-code").is_empty());
    }

    #[test]
    fn restore_skips_dead_kaya_model_alias() {
        // spec §4.4 配套防御:快照捕获时盘上可能已残留历史会话写入的
        // kaya/ 顶层 model(picker Enter 写入 + 旧版 unapply 未清),原样
        // 写回等于复活死别名,让 claude-code / opencode 打已关停的网关
        // —— 恢复跳过不写。
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("settings.json");
        write_json(
            &cfg,
            serde_json::json!({
                "env": {"ANTHROPIC_BASE_URL": "https://old-gw.example"},
                "model": "kaya/m_0000d001"
            }),
        );
        capture_if_needed(&root, "claude-code", &cfg, false).unwrap();
        // unapply 摘掉死别名后的盘上形态
        write_json(
            &cfg,
            serde_json::json!({"permissions": {"allow": ["Bash(ls)"]}}),
        );
        let outcome = restore_snapshot_merged(&root, "claude-code", &cfg).unwrap();
        assert!(outcome.kaya_removed);
        assert!(outcome.warnings.is_empty());
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert!(v.get("model").is_none(), "快照里的 kaya/ 死别名不得写回");
        assert_eq!(v["env"]["ANTHROPIC_BASE_URL"], "https://old-gw.example");

        // 用户自选的顶层 model 照常写回,不受防御影响
        let root2 = dir.path().join("kaya2");
        write_json(&cfg, serde_json::json!({"model": "claude-opus-4-1"}));
        capture_if_needed(&root2, "claude-code", &cfg, false).unwrap();
        write_json(&cfg, serde_json::json!({}));
        let outcome = restore_snapshot_merged(&root2, "claude-code", &cfg).unwrap();
        assert!(outcome.kaya_removed);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(v["model"], "claude-opus-4-1", "用户自选 model 照常写回");
    }

    /// 2026-10-15 发版 review round-3(agent-126 #1):env.ANTHROPIC_*MODEL
    /// 键与顶层 model 同源防御 —— 快照捕获到 `kaya/` 死别名时恢复跳过不写;
    /// BASE_URL 不跳(用户自有端点照常写回)。
    #[test]
    fn restore_skips_dead_kaya_env_model_alias() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("settings.json");
        write_json(
            &cfg,
            serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://old-gw.example",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "kaya/m_0000d001",
                    "ANTHROPIC_SMALL_FAST_MODEL": "claude-haiku-4-5"
                }
            }),
        );
        capture_if_needed(&root, "claude-code", &cfg, false).unwrap();
        // unapply 摘掉 kaya 痕迹后的盘上形态
        write_json(&cfg, serde_json::json!({"env": {}}));
        let outcome = restore_snapshot_merged(&root, "claude-code", &cfg).unwrap();
        assert!(outcome.kaya_removed);
        assert!(outcome.warnings.is_empty());
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert!(
            v["env"].get("ANTHROPIC_DEFAULT_OPUS_MODEL").is_none(),
            "env 里的 kaya/ 死别名不得写回"
        );
        assert_eq!(
            v["env"]["ANTHROPIC_SMALL_FAST_MODEL"], "claude-haiku-4-5",
            "用户自选 *MODEL 值照常写回"
        );
        assert_eq!(
            v["env"]["ANTHROPIC_BASE_URL"], "https://old-gw.example",
            "BASE_URL 不受防御影响"
        );
    }

    /// 2026-10-15 发版 review round-2 R2-2:与 JSON 分支同源的死别名防御
    /// —— 快照捕获到 `default_model = "kaya-switch/..."`(provider 块已
    /// 缺失的部分残留现场)时,恢复跳过不写,不把 kimi 指回不存在的
    /// provider。
    #[test]
    fn kimi_restore_skips_dead_kaya_switch_alias() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, "default_model = \"kaya-switch/main\"\n").unwrap();
        capture_if_needed(&root, "kimi-code", &cfg, false).unwrap();
        // unapply 摘掉死别名后的盘上形态(无 default_model)
        std::fs::write(&cfg, "[providers.foo]\n").unwrap();
        let outcome = restore_snapshot_merged(&root, "kimi-code", &cfg).unwrap();
        assert!(outcome.kaya_removed);
        assert!(outcome.warnings.is_empty());
        let body = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            !body.contains("default_model"),
            "快照里的 kaya-switch/ 死别名不得写回: {body}"
        );
        assert!(body.contains("[providers.foo]"), "用户自有 provider 不动");

        // 用户自选的 default_model 照常写回,不受防御影响
        let root2 = dir.path().join("kaya2");
        std::fs::write(&cfg, "default_model = \"anthropic/claude-opus-4-1\"\n").unwrap();
        capture_if_needed(&root2, "kimi-code", &cfg, false).unwrap();
        std::fs::write(&cfg, "").unwrap();
        let outcome = restore_snapshot_merged(&root2, "kimi-code", &cfg).unwrap();
        assert!(outcome.kaya_removed);
        let body = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            body.contains("default_model = \"anthropic/claude-opus-4-1\""),
            "用户自选 default_model 照常写回: {body}"
        );
    }

    /// 2026-10-15 发版 review round-2 R2-1:读/解析失败必须上抛,不得
    /// 折叠成全 None「毒快照」(恢复时会把用户自有键当「接管前不存在」
    /// 无条件删掉)。capture 失败 → Err,盘上不留快照。
    #[test]
    fn capture_propagates_parse_error_instead_of_poison_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("settings.json");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(&cfg, "{ not json").unwrap();
        let err =
            capture_if_needed(&root, "claude-code", &cfg, false).expect_err("解析失败必须上抛");
        assert!(err.contains("parse"), "{err}");
        assert!(
            !snapshot_path(&root, "claude-code").exists(),
            "失败不得落毒快照"
        );
        // kimi TOML 同口径
        let kcfg = dir.path().join("config.toml");
        std::fs::write(&kcfg, "default_model = [unclosed").unwrap();
        assert!(
            capture_if_needed(&root, "kimi-code", &kcfg, false).is_err(),
            "TOML 解析失败同样上抛"
        );
        assert!(!snapshot_path(&root, "kimi-code").exists());
    }

    #[test]
    fn snapshot_roundtrip_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let snap = ConfigSnapshot {
            last_applied_base_url: None,
            last_applied_values: BTreeMap::new(),
            displaced_values: BTreeMap::new(),
            pending_values: BTreeMap::new(),
            version: SNAPSHOT_VERSION_V2,
            agent_id: "claude-code".into(),
            taken_at_unix: 1_760_000_000,
            config_path: root.join("settings.json"),
            snapshot_missing: false,
            generation: 1,
            keys: BTreeMap::from([
                (
                    "env.ANTHROPIC_API_KEY".into(),
                    Some(serde_json::json!("sk-ant-own")),
                ),
                ("model".into(), None),
            ]),
            sections: BTreeMap::new(),
        };
        write_snapshot(root, &snap).unwrap();
        let loaded = load_snapshot(root, "claude-code").unwrap();
        assert_eq!(loaded, snap);
        // 0o600 权限(unix)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(snapshot_path(root, "claude-code"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        delete_snapshot(root, "claude-code");
        assert!(load_snapshot(root, "claude-code").is_none());
    }

    /// v1 现场兼容(§8.6):字段里的 v1 快照(无 sections / generation)必须
    /// 照常反序列化 —— v1 用户永远可以 Revoke,绝不因格式升级被卡死。
    #[test]
    fn v1_snapshot_json_still_deserializes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_v1_snapshot(
            root,
            "kimi-code",
            BTreeMap::from([("default_model".into(), None)]),
        );
        let snap = load_snapshot(root, "kimi-code").expect("v1 必须可读");
        assert_eq!(snap.version, 1);
        assert_eq!(snap.generation, 0, "v1 无 generation,serde 缺省 0");
        assert!(snap.sections.is_empty(), "v1 无 sections,serde 缺省空表");
        assert!(!snap.snapshot_missing);
    }

    // ─── Task 14:快照 v2 / 文件锁 / v1→v2 升级 / 崩溃对账 ─────────────

    fn write_v1_snapshot(
        root: &Path,
        agent_id: &str,
        keys: BTreeMap<String, Option<serde_json::Value>>,
    ) {
        let snap = serde_json::json!({
            "version": 1,
            "agent_id": agent_id,
            "taken_at_unix": 1_700_000_000u64,
            "config_path": root.join("config.toml"),
            "snapshot_missing": false,
            "keys": keys,
        });
        let dir = root.join(SNAPSHOT_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            snapshot_path(root, agent_id),
            serde_json::to_string_pretty(&snap).unwrap(),
        )
        .unwrap();
    }

    /// spec §8.6:v1 快照(无 sections)永远不得阻塞 Revoke —— 只恢复 keys,
    /// 记 info 型 `snapshot_v1_no_sections:<agent>`,恢复照常完成、快照删除。
    #[test]
    fn v1_snapshot_restore_never_blocks_revoke() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("config.toml");
        // 盘上仍是 kaya 接管形态(default_model 指着网关别名)。
        std::fs::write(&cfg, "default_model = \"kaya-switch/main\"\n").unwrap();
        write_v1_snapshot(
            &root,
            "kimi-code",
            BTreeMap::from([(
                "default_model".to_string(),
                Some(serde_json::json!("anthropic/claude-opus-4-1")),
            )]),
        );
        let restored = restore_snapshot_merged(&root, "kimi-code", &cfg).unwrap();
        assert!(restored.restored);
        assert!(restored.kaya_removed, "死别名被用户值覆盖后 kaya 痕迹清零");
        assert_eq!(restored.warnings, vec!["snapshot_v1_no_sections:kimi-code"]);
        // 恢复完成:用户原值写回、快照删除(下次 boot 不再重跑)。
        let body = std::fs::read_to_string(&cfg).unwrap();
        assert!(body.contains("default_model = \"anthropic/claude-opus-4-1\""));
        assert!(
            load_snapshot(&root, "kimi-code").is_none(),
            "v1 恢复完成即删快照"
        );
    }

    /// spec §8.6:首次 sync 时 v1 → v2 升级 —— 非 kaya 整节抓进 sections
    /// (kaya 命名空间条目剥离:kaya 条目由 unapply 摘除,不属于用户原值),
    /// v1 的 keys 保留,原文件留 `<agent>.json.v1.bak`;升级后绝不覆盖。
    #[test]
    fn v1_to_v2_upgrade_captures_foreign_sections() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("config.toml");
        write_v1_snapshot(
            &root,
            "kimi-code",
            BTreeMap::from([(
                "default_model".to_string(),
                Some(serde_json::json!("anthropic/claude-opus-4-1")),
            )]),
        );
        // 升级时刻的当前配置:kaya 已写入 kaya-switch,用户 provider 还在。
        std::fs::write(
            &cfg,
            "default_model = \"kaya-switch/main\"\n\
             [providers.\"kaya-switch\"]\ntype = \"openai\"\nbase_url = \"http://127.0.0.1:19737\"\n\
             [providers.user]\ntype = \"openai\"\nbase_url = \"https://user.example/v1\"\n",
        )
        .unwrap();

        let outcome = capture_if_needed(&root, "kimi-code", &cfg, false).unwrap();
        assert_eq!(outcome, CaptureOutcome::Upgraded);

        let snap = load_snapshot(&root, "kimi-code").unwrap();
        assert_eq!(snap.version, 2);
        assert_eq!(snap.generation, 1, "v1(缺省 generation=0)→ v2 递增为 1");
        assert_eq!(
            snap.keys["default_model"],
            Some(serde_json::json!("anthropic/claude-opus-4-1")),
            "v1 的 keys 原样保留"
        );
        let providers = snap.sections["providers"]
            .as_ref()
            .expect("providers 整节入快照");
        assert!(
            providers.get("user").is_some(),
            "用户 provider 必须进 sections: {providers}"
        );
        assert!(
            providers.get("kaya-switch").is_none(),
            "kaya 命名空间条目不得进 sections: {providers}"
        );
        // v1 留底:0o600。
        let bak = snapshot_path(&root, "kimi-code").with_extension("json.v1.bak");
        let bak_body = std::fs::read_to_string(&bak).unwrap();
        assert!(
            bak_body.contains("\"version\": 1"),
            "v1 原文件留底: {bak_body}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&bak).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, ".v1.bak 含用户原值,必须 0o600");
        }
        // 升级后再次 capture:复用,绝不覆盖。
        assert_eq!(
            capture_if_needed(&root, "kimi-code", &cfg, false).unwrap(),
            CaptureOutcome::Reused
        );
        assert_eq!(load_snapshot(&root, "kimi-code").unwrap().generation, 1);
    }

    /// spec §8.3:两个实例同时接入,后写者必须复用先写者的快照 —— 最终
    /// 快照的 taken_at / generation 只来自一次捕获。
    ///
    /// 确定性三阶段(不赌调度时序,全 suite 并行下无 flake):阶段 1 主
    /// 线程持锁、并发线程经屏障同一时刻起跑,必吃 `snapshot_lock_busy`;
    /// 阶段 2 首次捕获落盘(generation=1 / taken_at=T);阶段 3 后到的
    /// 并发实例只复用、绝不覆盖。
    #[test]
    fn concurrent_capture_keeps_first_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, "default_model = \"user/own\"\n").unwrap();

        // 阶段 1:持锁期间的并发 capture 必须 busy(屏障 = 真并发起跑)。
        let guard = acquire_agent_lock(&root, "kimi-code").unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let root_b = root.clone();
        let cfg_b = cfg.clone();
        let barrier_b = barrier.clone();
        let contender = std::thread::spawn(move || {
            barrier_b.wait();
            capture_if_needed(&root_b, "kimi-code", &cfg_b, true)
        });
        barrier.wait();
        let busy = contender.join().unwrap();
        drop(guard);
        assert_eq!(
            busy.expect_err("持锁期间并发 capture 必须 busy"),
            "snapshot_lock_busy:kimi-code"
        );

        // 阶段 2:首次捕获落盘。
        let taken = capture_if_needed(&root, "kimi-code", &cfg, false).unwrap();
        assert_eq!(taken, CaptureOutcome::Taken("agent_config_snapshot_taken"));
        let first = load_snapshot(&root, "kimi-code").unwrap();
        assert_eq!(first.generation, 1);

        // 阶段 3:后到的并发实例复用,绝不覆盖 —— taken_at / generation
        // 仍只来自首次捕获。
        let reused = capture_if_needed(&root, "kimi-code", &cfg, true).unwrap();
        assert_eq!(reused, CaptureOutcome::Reused);
        let after = load_snapshot(&root, "kimi-code").unwrap();
        assert_eq!(after.taken_at_unix, first.taken_at_unix);
        assert_eq!(after.generation, 1);
        assert!(!after.snapshot_missing, "首次捕获是真实 keys 形态");
        assert!(
            !lock_path(&root, "kimi-code").exists(),
            "锁文件必须随 Drop 清理"
        );
    }

    /// spec §8.5:条目级合并 —— 快照里接管时已存在的条目当前缺失 → 补回;
    /// 当前已有(用户接管期间改过)→ 当前优先,记 kept_current;读回不一致
    /// (kaya 命名空间仍在)→ 记 snapshot_restore_mismatch 并保留快照。
    #[test]
    fn restore_merge_only_fills_missing_and_reports_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("config.toml");
        // 快照:接管时 providers 有 old-provider 与 user-added 两个条目。
        let snap = ConfigSnapshot {
            last_applied_base_url: None,
            last_applied_values: BTreeMap::new(),
            displaced_values: BTreeMap::new(),
            pending_values: BTreeMap::new(),
            version: 2,
            agent_id: "kimi-code".into(),
            taken_at_unix: 1_700_000_000,
            config_path: cfg.clone(),
            snapshot_missing: false,
            generation: 1,
            keys: BTreeMap::from([(
                "default_model".into(),
                Some(serde_json::json!("old-provider/old-model")),
            )]),
            sections: BTreeMap::from([(
                "providers".into(),
                Some(serde_json::json!({
                    "old-provider": {"type": "openai", "base_url": "https://old.example/v1"},
                    "user-added": {"type": "openai", "base_url": "https://original.example/v1"}
                })),
            )]),
        };
        write_snapshot(&root, &snap).unwrap();
        // 当前:default_model 已被 kaya 覆写;providers 里 old-provider 被
        // (未来的)接管删除、user-added 被用户改了内容;kaya-switch 仍在。
        std::fs::write(
            &cfg,
            "default_model = \"kaya-switch/main\"\n\
             [providers.\"kaya-switch\"]\ntype = \"openai\"\nbase_url = \"http://127.0.0.1:19737\"\n\
             [providers.user-added]\ntype = \"openai\"\nbase_url = \"https://modified.example/v1\"\n",
        )
        .unwrap();

        let restored = restore_snapshot_merged(&root, "kimi-code", &cfg).unwrap();
        assert!(restored.restored);
        // 当前优先:kept_current=1(user-added 冲突保留当前值)。
        assert!(
            restored
                .warnings
                .iter()
                .any(|w| w == "snapshot_merge_kept_current:kimi-code:1"),
            "kept_current=1: {:?}",
            restored.warnings
        );
        // 读回不一致:kaya-switch 仍在(providers 内的 kaya 命名空间)。
        assert!(
            restored
                .warnings
                .iter()
                .any(|w| w.starts_with("snapshot_restore_mismatch:kimi-code")),
            "kaya 痕迹残留必须报 mismatch: {:?}",
            restored.warnings
        );
        assert!(!restored.kaya_removed);
        assert!(
            load_snapshot(&root, "kimi-code").is_some(),
            "校验不通过 → 快照保留,下轮 boot 重试"
        );

        let table: toml::Table = toml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        let providers = table["providers"].as_table().unwrap();
        assert!(
            providers.get("old-provider").is_some(),
            "缺失条目补回: {providers:?}"
        );
        assert_eq!(
            providers["user-added"]["base_url"].as_str().unwrap(),
            "https://modified.example/v1",
            "当前优先:用户改过的内容不得被快照覆盖"
        );
        assert_eq!(
            table["default_model"].as_str().unwrap(),
            "old-provider/old-model"
        );
    }

    /// 配套(v2 干净路径):unapply 已摘掉 kaya 命名空间后,恢复一次完成 ——
    /// 补回缺失条目、无 mismatch、无 kept_current、快照删除。
    #[test]
    fn restore_v2_completes_and_deletes_snapshot_when_kaya_free() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("config.toml");
        let snap = ConfigSnapshot {
            last_applied_base_url: None,
            last_applied_values: BTreeMap::new(),
            displaced_values: BTreeMap::new(),
            pending_values: BTreeMap::new(),
            version: 2,
            agent_id: "kimi-code".into(),
            taken_at_unix: 1_700_000_000,
            config_path: cfg.clone(),
            snapshot_missing: false,
            generation: 1,
            keys: BTreeMap::from([(
                "default_model".into(),
                Some(serde_json::json!("old-provider/old-model")),
            )]),
            sections: BTreeMap::from([(
                "providers".into(),
                Some(serde_json::json!({
                    "old-provider": {"type": "openai", "base_url": "https://old.example/v1"}
                })),
            )]),
        };
        write_snapshot(&root, &snap).unwrap();
        // unapply 后的干净形态:user-added 是用户接管期间自添的,必须保留。
        std::fs::write(
            &cfg,
            "[providers.user-added]\ntype = \"openai\"\nbase_url = \"https://user.example/v1\"\n",
        )
        .unwrap();

        let restored = restore_snapshot_merged(&root, "kimi-code", &cfg).unwrap();
        assert!(restored.kaya_removed);
        assert!(
            restored.warnings.is_empty(),
            "干净恢复零警告: {:?}",
            restored.warnings
        );
        assert!(
            load_snapshot(&root, "kimi-code").is_none(),
            "校验通过 → 删快照"
        );

        let body = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            body.contains("[providers.old-provider]"),
            "缺失条目补回: {body}"
        );
        assert!(
            body.contains("[providers.user-added]"),
            "用户新增保留: {body}"
        );
        assert!(body.contains("default_model = \"old-provider/old-model\""));
    }

    /// Task 11(kimi 删除式接管)经 pub `merge_section_entries` 复用的合并
    /// 语义契约:缺失补回 / 内容不同当前优先计 kept / 内容相同不计 /
    /// 非对象节整体当前优先计 1。
    #[test]
    fn merge_section_entries_contract_for_agent_side_restore() {
        let mut current = serde_json::json!({
            "same": {"type": "openai"},
            "modified": {"base_url": "https://user.example/v1"}
        });
        let snap = serde_json::json!({
            "same": {"type": "openai"},
            "modified": {"base_url": "https://old.example/v1"},
            "missing": {"base_url": "https://gone.example/v1"}
        });
        let kept = merge_section_entries(&mut current, &snap);
        assert_eq!(kept, 1, "只有 modified 冲突计 kept;same 相同不计");
        assert_eq!(current["same"], serde_json::json!({"type": "openai"}));
        assert_eq!(
            current["modified"],
            serde_json::json!({"base_url": "https://user.example/v1"}),
            "当前优先:用户改过的内容不被快照覆盖"
        );
        assert_eq!(
            current["missing"],
            serde_json::json!({"base_url": "https://gone.example/v1"}),
            "缺失条目补回"
        );
        // 非对象节(标量 / 数组):整体当前优先,计 1。
        let mut scalar = serde_json::json!("user-value");
        assert_eq!(
            merge_section_entries(&mut scalar, &serde_json::json!("snap")),
            1
        );
        assert_eq!(scalar, serde_json::json!("user-value"));
    }

    /// Task 12(opencode `enabled_providers`)依赖的数组节契约(Task 14
    /// review 指出的无测试形态):数组整节经 capture **原样入快照**(Revoke
    /// 显式恢复的凭据);合并对数组节是整体当前优先的 no-op —— 恢复必须由
    /// 消费方在 unapply 侧显式写回原值,generic 节合并永不逐元素补回。
    /// 2026-10-20(最终评审 triage 7):v1 留底(`.v1.bak`,含用户明文
    /// 密钥)的清理策略 —— **恢复成功后随快照一并删除**(用户原值已写回
    /// 配置,留底只是多余的明文副本);**恢复失败时保留**(那可能是用户
    /// 原值的最后一份)。
    #[test]
    fn v1_backup_is_removed_only_after_successful_restore() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("config.toml");
        write_v1_snapshot(
            &root,
            "kimi-code",
            BTreeMap::from([(
                "default_model".to_string(),
                Some(serde_json::json!("anthropic/claude-opus-4-1")),
            )]),
        );
        std::fs::write(
            &cfg,
            "default_model = \"kaya-switch/main\"\n\
             [providers.\"kaya-switch\"]\ntype = \"openai\"\nbase_url = \"http://127.0.0.1:19737\"\n\
             [providers.user]\ntype = \"openai\"\nbase_url = \"https://user.example/v1\"\n",
        )
        .unwrap();
        assert_eq!(
            capture_if_needed(&root, "kimi-code", &cfg, false).unwrap(),
            CaptureOutcome::Upgraded
        );
        let bak = snapshot_path(&root, "kimi-code").with_extension("json.v1.bak");
        assert!(bak.exists(), "升级留底必须存在");

        // 读回不通过(盘上仍有 kaya 痕迹 —— 摘除是 unapply 侧的职责)→
        // 快照与留底都保留,留痕 mismatch。
        std::fs::write(
            &cfg,
            "default_model = \"kaya-switch/main\"\n\
             [providers.\"kaya-switch\"]\ntype = \"openai\"\nbase_url = \"http://127.0.0.1:19737\"\n\
             [providers.user]\ntype = \"openai\"\nbase_url = \"https://user.example/v1\"\n",
        )
        .unwrap();
        let outcome = restore_snapshot_merged(&root, "kimi-code", &cfg).unwrap();
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w.starts_with("snapshot_restore_mismatch")),
            "读回不一致必须留痕: {:?}",
            outcome.warnings
        );
        assert!(bak.exists(), "恢复未成功 → v1 留底必须保留");
        assert!(
            load_snapshot(&root, "kimi-code").is_some(),
            "快照保留待下轮重试"
        );

        // 读回通过(盘上已无 kaya 痕迹 —— unapply 已摘除)→ 快照与留底
        // 一并删除(留底是多余的明文密钥副本)。
        std::fs::write(
            &cfg,
            "default_model = \"anthropic/claude-opus-4-1\"\n\
             [providers.user]\ntype = \"openai\"\nbase_url = \"https://user.example/v1\"\n",
        )
        .unwrap();
        let outcome = restore_snapshot_merged(&root, "kimi-code", &cfg).unwrap();
        assert!(
            outcome.kaya_removed,
            "读回通过才算恢复成功: {:?}",
            outcome.warnings
        );
        assert!(
            load_snapshot(&root, "kimi-code").is_none(),
            "恢复成功 → 快照删除"
        );
        assert!(!bak.exists(), "恢复成功 → v1 留底(明文副本)一并删除");
    }

    #[test]
    fn array_section_roundtrips_through_capture_and_restore_fills_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let cfg = dir.path().join("opencode.json");
        write_json(
            &cfg,
            serde_json::json!({
                "enabled_providers": ["openai"],
                "provider": {"openrouter": {"options": {"baseURL": "https://openrouter.ai/api/v1"}}}
            }),
        );
        capture_if_needed(&root, "opencode", &cfg, false).unwrap();
        let snap = load_snapshot(&root, "opencode").unwrap();
        assert_eq!(
            snap.sections["enabled_providers"],
            Some(serde_json::json!(["openai"])),
            "数组整节原值必须原样入快照"
        );

        // 数组节的合并语义:当前已存在(哪怕就是被 kaya 覆写后的值)→ 整体
        // 当前优先,一个元素都不补回。这就是 opencode_unapply 必须显式
        // 读本键写回、不得依赖 generic 节合并的原因。
        let mut current = serde_json::json!(["kaya"]);
        assert_eq!(
            merge_section_entries(&mut current, &serde_json::json!(["openai"])),
            1
        );
        assert_eq!(current, serde_json::json!(["kaya"]));

        // 对侧契约:键当前缺失时,generic 恢复路径整节补回(非对象节只有
        // 「当前存在 → no-op」一种特殊形态,缺失补回与其它节一致)。
        write_json(&cfg, serde_json::json!({}));
        let outcome = restore_snapshot_merged(&root, "opencode", &cfg).unwrap();
        assert!(outcome.kaya_removed);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(
            v["enabled_providers"],
            serde_json::json!(["openai"]),
            "键缺失时整节补回"
        );
        assert!(
            v["provider"]["openrouter"].is_object(),
            "对象节条目级补回不受影响: {v}"
        );
    }

    /// spec §8.3:per-agent 文件锁 —— 第二把锁返回 snapshot_lock_busy;
    /// 时间戳超过 10 分钟视为陈旧,删除后重试一次;Drop 清理锁文件。
    #[test]
    fn agent_lock_busy_then_stale_steal_and_drop_cleans() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let g1 = acquire_agent_lock(&root, "kimi-code").unwrap();
        let busy = acquire_agent_lock(&root, "kimi-code").expect_err("第二把锁必须 busy");
        assert_eq!(busy, "snapshot_lock_busy:kimi-code");

        // 伪造陈旧锁(时间戳直接写进文件,不依赖墙钟等待)。
        drop(g1);
        let stale = acquire_agent_lock(&root, "kimi-code").unwrap();
        drop(stale);
        let path = lock_path(&root, "kimi-code");
        let pid = std::process::id();
        std::fs::write(&path, format!("{pid} 1\n")).unwrap(); // unix 秒 = 1,远超 10 分钟
        let g2 = acquire_agent_lock(&root, "kimi-code").expect("陈旧锁必须可被抢占");
        assert!(path.exists());
        drop(g2);
        assert!(!path.exists(), "Drop 必须清理锁文件");
        // 锁目录 0o700(unix)。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(root.join(SNAPSHOT_DIR))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    /// 2026-10-20(最终评审 triage 3):快照文件在但解析失败(损坏)此前
    /// 静默跳过 —— 每 boot 重试同一具尸体且零痕迹。必须留一条 warn,
    /// 且**保留**文件(内容仍可人工抢救)。
    #[test]
    fn restore_orphaned_snapshots_reports_corrupt_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        let snap_dir = root.join(SNAPSHOT_DIR);
        std::fs::create_dir_all(&snap_dir).unwrap();
        std::fs::write(snapshot_path(&root, "kimi-code"), "{ this is not json").unwrap();

        let reports = restore_orphaned_snapshots(&root, &|_| false, &|_| None);
        assert_eq!(reports.len(), 1, "损坏快照也要有报告: {reports:?}");
        assert_eq!(reports[0].agent_id, "kimi-code");
        assert!(
            reports[0]
                .warnings
                .iter()
                .any(|w| w == "snapshot_corrupt:kimi-code"),
            "损坏快照必须留 warn: {:?}",
            reports[0].warnings
        );
        assert!(
            snapshot_path(&root, "kimi-code").exists(),
            "损坏的快照文件必须保留(可人工抢救),不自动删除"
        );
    }

    /// spec §8.4 + ledger R9:boot 对账枚举快照目录(不写死 agent 列表)——
    /// 未知 agent_id(如 Task 13 的 codex-base)同样被发现并按快照恢复;
    /// keep_managed=true 的 agent 保持接管不恢复。
    #[test]
    fn restore_orphaned_snapshots_enumerates_and_restores() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kaya");
        // codex-base:config.rs 不认识的 agent_id,配置路径只能来自快照自身。
        let base_cfg = dir.path().join(".codex").join("config.toml");
        std::fs::create_dir_all(base_cfg.parent().unwrap()).unwrap();
        // unapply 已摘掉 kaya 键的干净形态:user provider 整节被接管删掉了,
        // 对账按快照补回。
        std::fs::write(
            &base_cfg,
            "model_provider = \"user-provider\"\nmodel = \"user-provider/user-model\"\n",
        )
        .unwrap();
        let snap = ConfigSnapshot {
            last_applied_base_url: None,
            last_applied_values: BTreeMap::new(),
            displaced_values: BTreeMap::new(),
            pending_values: BTreeMap::new(),
            version: 2,
            agent_id: "codex-base".into(),
            taken_at_unix: 1_700_000_000,
            config_path: base_cfg.clone(),
            snapshot_missing: false,
            generation: 1,
            keys: BTreeMap::from([
                (
                    "model_provider".into(),
                    Some(serde_json::json!("user-provider")),
                ),
                (
                    "model".into(),
                    Some(serde_json::json!("user-provider/user-model")),
                ),
            ]),
            sections: BTreeMap::from([(
                "model_providers".into(),
                Some(serde_json::json!({"user-provider": {"base_url": "https://user.example/v1"}})),
            )]),
        };
        write_snapshot(&root, &snap).unwrap();
        // 干扰文件:.bak / .lock 不参与枚举。
        std::fs::write(
            snapshot_path(&root, "codex-base").with_extension("json.v1.bak"),
            "{}",
        )
        .unwrap();
        std::fs::write(lock_path(&root, "codex-base"), "1 1\n").unwrap();

        let reports = restore_orphaned_snapshots(
            &root,
            &|_| false, // 无 agent 在被接管
            &|_| None,  // 壳层解析器不认识 codex-base → 回退快照路径
        );
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].agent_id, "codex-base");
        assert!(
            reports[0].warnings.is_empty(),
            "干净恢复零 sentinel: {:?}",
            reports[0].warnings
        );
        let table: toml::Table =
            toml::from_str(&std::fs::read_to_string(&base_cfg).unwrap()).unwrap();
        assert_eq!(table["model_provider"].as_str().unwrap(), "user-provider");
        assert!(
            table["model_providers"].get("user-provider").is_some(),
            "整节缺失条目补回: {table:?}"
        );
        assert!(
            load_snapshot(&root, "codex-base").is_none(),
            "校验通过 → 删快照"
        );

        // 崩溃现场还原:kaya 命名空间仍在(unapply 没跑完)→ 恢复按快照收敛
        // 但读回不一致,快照保留 + mismatch/verify 留痕(幂等,下轮重试)。
        std::fs::write(
            &base_cfg,
            "model_provider = \"kaya\"\n\
             [model_providers.kaya]\nbase_url = \"http://127.0.0.1:19737\"\n",
        )
        .unwrap();
        write_snapshot(&root, &snap).unwrap();
        let reports = restore_orphaned_snapshots(&root, &|_| false, &|_| None);
        assert_eq!(reports.len(), 1);
        assert!(
            reports[0]
                .warnings
                .iter()
                .any(|w| w.starts_with("snapshot_restore_mismatch")),
            "kaya 痕迹残留必须报 mismatch: {:?}",
            reports[0].warnings
        );
        assert!(
            load_snapshot(&root, "codex-base").is_some(),
            "校验不通过 → 快照保留待重试"
        );

        // keep_managed=true → 保持接管,配置与快照都不动。
        let reports = restore_orphaned_snapshots(&root, &|_| true, &|_| None);
        assert!(reports.is_empty(), "接管中的 agent 不得恢复: {reports:?}");
        assert!(
            load_snapshot(&root, "codex-base").is_some(),
            "接管中快照保留"
        );
    }
}
